use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};

use crate::bluetooth::{bluetoothctl, linux_controller_address, remove_cached_hidshift_devices};
use crate::board::{parse_chip_type, parse_mac_address, serial_by_path_candidates};
use crate::cli::{Args, ProbeChip};
use crate::serial::read_dut_ble_address;

pub(super) const DUT_CHIP: &str = "esp32s3";
/// Matches the production flash tasks in `mise.toml`; QIO does not boot on the DUT.
const DUT_FLASH_SETTINGS: [&str; 4] = ["--flash-mode", "dio", "--flash-freq", "80mhz"];
const DUT_MAC: &str = "68:ee:8f:63:94:a0";
const S3_PROBE_MAC: &str = "e0:72:a1:e8:b0:98";

impl ProbeChip {
    fn from_espflash(value: &str) -> Option<Self> {
        match value {
            "esp32" => Some(Self::Esp32),
            "esp32s3" => Some(Self::Esp32S3),
            _ => None,
        }
    }

    pub(super) const fn espflash_name(self) -> &'static str {
        match self {
            Self::Esp32 => "esp32",
            Self::Esp32S3 => "esp32s3",
        }
    }

    const fn cargo_target(self) -> &'static str {
        match self {
            Self::Esp32 => "xtensa-esp32-none-elf",
            Self::Esp32S3 => "xtensa-esp32s3-none-elf",
        }
    }

    const fn cargo_feature(self) -> &'static str {
        match self {
            Self::Esp32 => "esp32",
            Self::Esp32S3 => "esp32s3",
        }
    }
}

pub(super) fn resolve_ports(args: &Args, repo: &Path) -> Result<(PathBuf, PathBuf, ProbeChip)> {
    if let (Some(dut), Some(probe)) = (&args.dut_port, &args.probe_port) {
        ensure!(
            fs::canonicalize(dut)? != fs::canonicalize(probe)?,
            "DUT and probe resolve to the same device"
        );
        if args.skip_flash {
            let probe_chip = args
                .probe_chip
                .context("--reuse-firmware requires --probe-chip with explicit ports")?;
            return Ok((dut.clone(), probe.clone(), probe_chip));
        }
        verify_chip(repo, dut, DUT_CHIP)?;
        let probe_info = board_info(repo, probe)?;
        let probe_chip = parse_chip_type(&probe_info)
            .as_deref()
            .and_then(ProbeChip::from_espflash)
            .context("probe must be an ESP32 or ESP32-S3")?;
        return Ok((dut.clone(), probe.clone(), probe_chip));
    }
    ensure!(
        args.dut_port.is_none() && args.probe_port.is_none(),
        "provide both --dut-port and --probe-port, or neither"
    );
    ensure!(
        !args.skip_flash,
        "--reuse-firmware requires --dut-port, --probe-port, and --probe-chip to avoid resetting boards during discovery"
    );

    let candidates = serial_by_path_candidates(Path::new("/dev/serial/by-path"))?;
    let mut boards = BTreeMap::<(String, String), PathBuf>::new();
    for path in candidates {
        if let Ok(info) = board_info(repo, &path)
            && let Some(chip) = parse_chip_type(&info)
            && let Some(mac) = parse_mac_address(&info)
            && ProbeChip::from_espflash(&chip).is_some()
        {
            // One ESP32-S3 may be visible through both an external UART
            // bridge and native USB-JTAG. Keep the first stable by-path
            // candidate for each hardware MAC instead of flashing it as
            // two different boards.
            boards.entry((chip, mac)).or_insert(path);
        }
    }
    let mut esp32 = Vec::new();
    let mut esp32s3 = Vec::new();
    for ((chip, mac), path) in boards {
        match ProbeChip::from_espflash(&chip) {
            Some(ProbeChip::Esp32) => esp32.push((mac, path)),
            Some(ProbeChip::Esp32S3) => esp32s3.push((mac, path)),
            None => {}
        }
    }
    let dut = esp32s3
        .iter()
        .find(|(mac, _)| mac.eq_ignore_ascii_case(DUT_MAC))
        .map(|(_, path)| path.clone())
        .context("the configured ESP32-S3 DUT MAC was not found")?;
    if let Some((_, probe)) = esp32.into_iter().next() {
        return Ok((dut, probe, ProbeChip::Esp32));
    }
    let (_, s3_probe) = select_s3_roles(&esp32s3)?;
    Ok((dut, s3_probe, ProbeChip::Esp32S3))
}

fn select_s3_roles(boards: &[(String, PathBuf)]) -> Result<(PathBuf, PathBuf)> {
    let dut = boards
        .iter()
        .find(|(mac, _)| mac.eq_ignore_ascii_case(DUT_MAC))
        .map(|(_, path)| path.clone())
        .context("the configured ESP32-S3 DUT MAC was not found")?;
    let probe = boards
        .iter()
        .find(|(mac, _)| mac.eq_ignore_ascii_case(S3_PROBE_MAC))
        .map(|(_, path)| path.clone())
        .context("the configured ESP32-S3 Probe MAC was not found")?;
    Ok((dut, probe))
}

fn verify_chip(repo: &Path, port: &Path, expected: &str) -> Result<()> {
    let info = board_info(repo, port)?;
    let actual = parse_chip_type(&info).context("espflash did not report a chip type")?;
    ensure!(
        actual == expected,
        "{} is {actual}, expected {expected}",
        port.display()
    );
    Ok(())
}

fn board_info(repo: &Path, port: &Path) -> Result<String> {
    let output = run(
        Command::new("espflash")
            .arg("board-info")
            .arg("--port")
            .arg(port),
        repo,
    )?;
    Ok(format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    ))
}

pub(super) fn build_and_flash(
    repo: &Path,
    dut: &Path,
    probe: &Path,
    probe_chip: ProbeChip,
) -> Result<()> {
    let export = esp_export_path()?;
    remove_cached_hidshift_devices();
    let linux_address = linux_controller_address()?;
    let _ = bluetoothctl(&["power", "off"], 10);
    let build_dut = format!(
        ". '{}' && HIDSHIFT_E2E_LINUX_ADDRESS='{}' cargo +esp build -Zbuild-std=core,alloc --release --manifest-path firmware/Cargo.toml --bin firmware --features hardware-e2e --target xtensa-esp32s3-none-elf",
        export.display(),
        linux_address
    );
    run(Command::new("sh").arg("-c").arg(build_dut), repo)?;
    // Stop any probe firmware from a previous run before erasing the DUT.
    // Pairing is opened explicitly through the wired management channel after
    // both fresh images are running.
    run(
        Command::new("espflash")
            .args([
                "erase-flash",
                "--chip",
                probe_chip.espflash_name(),
                "--port",
            ])
            .arg(probe),
        repo,
    )?;
    run(
        Command::new("espflash")
            .args(["erase-flash", "--chip", DUT_CHIP, "--port"])
            .arg(dut),
        repo,
    )?;
    run(
        Command::new("espflash")
            .args(["flash", "--chip", DUT_CHIP, "--port"])
            .arg(dut)
            .args(DUT_FLASH_SETTINGS)
            .args([
                "--partition-table",
                "partitions/bridge.csv",
                "--target-app-partition",
                "ota_0",
                "firmware/target/xtensa-esp32s3-none-elf/release/firmware",
            ]),
        repo,
    )?;
    let address = read_dut_ble_address(dut, Duration::from_secs(15))?;
    // Remove the exact controller-visible identity even when BlueZ cached it
    // without the HIDShift name (for example after an interrupted prior run).
    // Name-only cleanup above is insufficient in that state and leaves Linux
    // attempting to reuse a bond that the freshly erased DUT no longer has.
    let _ = bluetoothctl(&["remove", &address], 10);
    let build_probe = format!(
        ". '{}' && HIDSHIFT_DUT_ADDRESS='{}' cargo +esp build -Zbuild-std=core,alloc --release --manifest-path e2e/probe-firmware/Cargo.toml --no-default-features --features {} --target {}",
        export.display(),
        address,
        probe_chip.cargo_feature(),
        probe_chip.cargo_target()
    );
    run(Command::new("sh").arg("-c").arg(build_probe), repo)?;
    run(
        Command::new("espflash")
            .args(["flash", "--chip", probe_chip.espflash_name(), "--port"])
            .arg(probe)
            .arg(
                repo.join("e2e/probe-firmware/target")
                    .join(probe_chip.cargo_target())
                    .join("release/hidshift-e2e-probe"),
            ),
        repo,
    )?;
    // Reset the DUT storage only after the Probe image is ready. Returning to
    // the harness immediately after this reset lets it open host-1 pairing
    // before physical USB profile persistence reaches its five-second flash
    // deadline or the scanning Probe repeatedly connects as an unknown peer.
    run(
        Command::new("espflash")
            .args(["erase-parts", "--chip", DUT_CHIP, "--port"])
            .arg(dut)
            .args(["--partition-table", "partitions/bridge.csv", "bridge"]),
        repo,
    )?;
    Ok(())
}

fn esp_export_path() -> Result<PathBuf> {
    if let Some(explicit) = std::env::var_os("HIDSHIFT_ESP_EXPORT") {
        let explicit = PathBuf::from(explicit);
        ensure!(explicit.exists(), "{} not found", explicit.display());
        return Ok(explicit);
    }
    let home = std::env::var_os("HOME").context("HOME is unset")?;
    let candidate = PathBuf::from(home).join("export-esp.sh");
    ensure!(
        candidate.exists(),
        "{} not found; set HIDSHIFT_ESP_EXPORT",
        candidate.display()
    );
    Ok(candidate)
}

fn run(command: &mut Command, directory: &Path) -> Result<Output> {
    let debug = format!("{command:?}");
    let output = command.current_dir(directory).output()?;
    if !output.status.success() {
        bail!(
            "command failed: {debug}\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
    Ok(output)
}

pub(super) fn resolve_linux_dut(args: &Args, repo: &Path) -> Result<PathBuf> {
    if let Some(dut) = &args.dut_port {
        if !args.skip_flash {
            verify_chip(repo, dut, DUT_CHIP)?;
        }
        return Ok(dut.clone());
    }
    ensure!(
        !args.skip_flash,
        "--reuse-firmware --linux-only requires --dut-port to avoid resetting boards during discovery"
    );
    for path in serial_by_path_candidates(Path::new("/dev/serial/by-path"))? {
        if let Ok(info) = board_info(repo, &path)
            && parse_chip_type(&info).as_deref() == Some(DUT_CHIP)
            && parse_mac_address(&info).is_some_and(|mac| mac.eq_ignore_ascii_case(DUT_MAC))
        {
            return Ok(path);
        }
    }
    bail!("the configured ESP32-S3 DUT MAC was not found")
}

pub(super) fn build_and_flash_linux(repo: &Path, dut: &Path) -> Result<()> {
    let export = esp_export_path()?;
    remove_cached_hidshift_devices();
    let linux_address = linux_controller_address()?;
    let _ = bluetoothctl(&["power", "off"], 10);
    let build = format!(
        ". '{}' && HIDSHIFT_E2E_LINUX_ADDRESS='{}' HIDSHIFT_E2E_LINUX_ONLY=1 cargo +esp build --locked -Zbuild-std=core,alloc --release --manifest-path firmware/Cargo.toml --bin firmware --features hardware-e2e --target xtensa-esp32s3-none-elf",
        export.display(),
        linux_address
    );
    run(Command::new("sh").arg("-c").arg(build), repo)?;
    run(
        Command::new("espflash")
            .args(["flash", "--chip", DUT_CHIP, "--port"])
            .arg(dut)
            .args(DUT_FLASH_SETTINGS)
            .args([
                "--partition-table",
                "partitions/bridge.csv",
                "--target-app-partition",
                "ota_0",
                "firmware/target/xtensa-esp32s3-none-elf/release/firmware",
            ]),
        repo,
    )?;
    run(
        Command::new("espflash")
            .args(["erase-parts", "--chip", DUT_CHIP, "--port"])
            .arg(dut)
            .args(["--partition-table", "partitions/bridge.csv", "bridge"]),
        repo,
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dut_flash_settings_match_production_flash_task() {
        let tasks = include_str!("../../../mise.toml");
        let settings = DUT_FLASH_SETTINGS.join(" ");
        let body = tasks
            .split_once("[tasks.\"firmware:flash\"]")
            .and_then(|(_, rest)| rest.split("[tasks.").next())
            .unwrap();
        assert!(
            body.contains(&settings),
            "firmware:flash does not use {settings}"
        );
    }

    #[test]
    fn s3_roles_follow_hardware_identity_not_enumeration_order() {
        let probe = (S3_PROBE_MAC.to_owned(), PathBuf::from("/dev/probe"));
        let dut = (DUT_MAC.to_owned(), PathBuf::from("/dev/dut"));
        let expected = (dut.1.clone(), probe.1.clone());

        assert_eq!(
            select_s3_roles(&[probe.clone(), dut.clone()]).unwrap(),
            expected
        );
        assert_eq!(select_s3_roles(&[dut, probe]).unwrap(), expected);
    }
}
