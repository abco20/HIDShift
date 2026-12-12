use std::error::Error;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

use crate::device_update;
use crate::espflash::{FLASH_SETTINGS, espflash_command, run_command};

#[derive(Clone, Copy)]
enum EspflashReset {
    Default,
    UsbJtag,
}

#[derive(Clone, Copy)]
pub(super) struct EspflashTarget<'a> {
    port: &'a Path,
    reset: EspflashReset,
}

impl<'a> EspflashTarget<'a> {
    fn uart(port: &'a Path) -> Self {
        Self {
            port,
            reset: EspflashReset::Default,
        }
    }

    pub(super) fn device(port: &'a Path, usb_jtag: bool) -> Self {
        Self {
            port,
            reset: if usb_jtag {
                EspflashReset::UsbJtag
            } else {
                EspflashReset::Default
            },
        }
    }

    pub(super) fn has_runtime_uart(self) -> bool {
        matches!(self.reset, EspflashReset::Default)
    }

    fn command(self, operation: &str) -> Command {
        let mut command = espflash_command(operation, self.port);
        if matches!(self.reset, EspflashReset::UsbJtag) {
            command.args(["--before", "usb-reset"]);
        }
        command
    }
}

pub(super) fn flash_firmware(
    host_port: &Path,
    device_target: EspflashTarget<'_>,
    linux_controller_address: Option<&str>,
) -> Result<(), Box<dyn Error>> {
    if linux_controller_address.is_some_and(|address| !valid_bluetooth_address(address)) {
        return Err("invalid --linux-controller-address".into());
    }
    let root = repository_root()?;
    let controller = linux_controller_address.unwrap_or("");
    build_e2e_host(root, controller, HostImage::Mirror)?;
    build_e2e_device(root)?;
    let mut erase_device = device_target.command("erase-region");
    erase_device.args(["0x324000", "0x10000"]).current_dir(root);
    run_command(
        &mut erase_device,
        "erase Device S3 Mirror profile partition",
    )?;
    flash_e2e_device(root, device_target)?;
    flash_e2e_host(root, host_port, true)
}

const DEVICE_IMAGE: &str = "device-firmware/target/xtensa-esp32s3-none-elf/release/hidshift-device";

fn flash_e2e_device(root: &Path, target: EspflashTarget<'_>) -> Result<(), Box<dyn Error>> {
    flash_device_image(root, target, Path::new(DEVICE_IMAGE))
}

pub(super) fn flash_device_image(
    root: &Path,
    target: EspflashTarget<'_>,
    image: &Path,
) -> Result<(), Box<dyn Error>> {
    let mut command = target.command("flash");
    if matches!(target.reset, EspflashReset::UsbJtag) {
        command.args(["--after", "watchdog-reset"]);
    }
    command
        .args(FLASH_SETTINGS)
        .args([
            "--partition-table",
            "partitions/bridge.csv",
            "--target-app-partition",
            "ota_0",
        ])
        .arg(image)
        .current_dir(root);
    run_command(&mut command, "flash Device S3")
}

pub(super) fn flash_wired_performance(
    host_port: &Path,
    device_port: Option<&Path>,
    device_uart: bool,
    update_mode: device_update::UpdateMethod,
    boot_timeout: Duration,
) -> Result<(), Box<dyn Error>> {
    let root = repository_root()?;
    build_e2e_host(root, "", HostImage::WiredPerformance)?;
    build_e2e_device(root)?;
    if device_uart {
        flash_e2e_device(
            root,
            EspflashTarget::uart(device_port.ok_or("missing Device UART port")?),
        )?;
    } else {
        device_update::flash_native_device(
            root,
            Path::new(DEVICE_IMAGE),
            Some(host_port),
            device_port,
            update_mode,
            boot_timeout,
        )?;
    }
    flash_e2e_host(root, host_port, false)
}

/// Updates only Host S3; Device S3 keeps its current image and Wired link.
pub(super) fn flash_host_only(
    host_port: &Path,
    linux_controller_address: &str,
) -> Result<(), Box<dyn Error>> {
    if !valid_bluetooth_address(linux_controller_address) {
        return Err(format!("invalid Linux controller address {linux_controller_address}").into());
    }
    let root = repository_root()?;
    build_e2e_host(root, linux_controller_address, HostImage::Mirror)?;
    flash_e2e_host(root, host_port, false)
}

pub(super) fn repository_root() -> Result<&'static Path, Box<dyn Error>> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .ok_or("mirror-runner is not below the repository root")?;
    if !root.join(".mise/esp/export-esp.sh").is_file() {
        return Err("ESP toolchain is not installed; run `mise run esp:install`".into());
    }
    Ok(root)
}

enum HostImage {
    Mirror,
    WiredPerformance,
}

fn build_e2e_host(
    root: &Path,
    linux_controller_address: &str,
    image: HostImage,
) -> Result<(), Box<dyn Error>> {
    let feature = match image {
        HostImage::Mirror => "hardware-e2e",
        HostImage::WiredPerformance => "wired-performance",
    };
    let build_script = format!(
        "source '{}' && \
         export HIDSHIFT_E2E_WIRED=1 HIDSHIFT_E2E_LINUX_ADDRESS='{}' && \
         cargo +esp build --locked -Zbuild-std=core,alloc --release \
           --manifest-path firmware/Cargo.toml --bin firmware \
           --features {feature} \
           --target xtensa-esp32s3-none-elf",
        root.join(".mise/esp/export-esp.sh").display(),
        linux_controller_address
    );
    run_command(
        Command::new("bash")
            .args(["-lc", &build_script])
            .current_dir(root),
        "build Host S3 firmware",
    )
}

fn build_e2e_device(root: &Path) -> Result<(), Box<dyn Error>> {
    let build_script = format!(
        "source '{}' && \
         cargo +esp build --locked -Zbuild-std=core --release \
           --manifest-path device-firmware/Cargo.toml --bin hidshift-device \
           --features hardware-e2e \
           --target xtensa-esp32s3-none-elf",
        root.join(".mise/esp/export-esp.sh").display()
    );
    run_command(
        Command::new("bash")
            .args(["-lc", &build_script])
            .current_dir(root),
        "build Device S3 firmware",
    )
}

fn flash_e2e_host(
    root: &Path,
    host_port: &Path,
    erase_settings: bool,
) -> Result<(), Box<dyn Error>> {
    let host_target = EspflashTarget::uart(host_port);
    if erase_settings {
        let mut erase_host = host_target.command("erase-region");
        erase_host.args(["0x320000", "0x4000"]).current_dir(root);
        run_command(&mut erase_host, "erase Host S3 settings partition")?;
    }
    let mut flash_host = host_target.command("flash");
    flash_host
        .args(FLASH_SETTINGS)
        .args([
            "--partition-table",
            "partitions/bridge.csv",
            "--target-app-partition",
            "ota_0",
            "firmware/target/xtensa-esp32s3-none-elf/release/firmware",
        ])
        .current_dir(root);
    run_command(&mut flash_host, "flash Host S3")?;
    Ok(())
}

fn valid_bluetooth_address(address: &str) -> bool {
    let bytes = address.as_bytes();
    bytes.len() == 17
        && bytes.iter().enumerate().all(|(index, byte)| {
            if matches!(index, 2 | 5 | 8 | 11 | 14) {
                *byte == b':'
            } else {
                byte.is_ascii_hexdigit()
            }
        })
}

pub(super) fn reset_device_s3(target: EspflashTarget<'_>) -> Result<(), Box<dyn Error>> {
    let mut command = target.command("board-info");
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let status = command.status()?;
    if !status.success() {
        return Err(format!(
            "espflash failed to reset Device S3 on {}",
            target.port.display()
        )
        .into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bluetooth_build_address_accepts_only_canonical_mac_text() {
        assert!(valid_bluetooth_address("02:00:00:00:00:01"));
        assert!(!valid_bluetooth_address("02:00:00:00:00"));
        assert!(!valid_bluetooth_address("02:00:00:00:00:'"));
    }

    #[test]
    fn device_usb_jtag_reset_is_scoped_to_its_espflash_target() {
        let native_port = EspflashTarget::device(Path::new("/dev/device"), true);
        let uart_port = EspflashTarget::uart(Path::new("/dev/host"));
        assert!(!native_port.has_runtime_uart());
        assert!(uart_port.has_runtime_uart());

        let usb_jtag = native_port
            .command("board-info")
            .get_args()
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        let uart = uart_port
            .command("board-info")
            .get_args()
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect::<Vec<_>>();

        assert_eq!(
            usb_jtag,
            [
                "board-info",
                "--chip",
                "esp32s3",
                "--port",
                "/dev/device",
                "--before",
                "usb-reset",
            ]
        );
        assert_eq!(
            uart,
            ["board-info", "--chip", "esp32s3", "--port", "/dev/host"]
        );
    }
}
