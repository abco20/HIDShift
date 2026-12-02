use std::io::Write;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};

pub(super) fn linux_controller_address() -> Result<String> {
    let output = bluetoothctl(&["show"], 10)?;
    output
        .lines()
        .find_map(|line| {
            line.trim()
                .strip_prefix("Controller ")
                .and_then(|rest| rest.split_whitespace().next())
                .filter(|address| address.len() == 17)
                .map(str::to_owned)
        })
        .context("bluetoothctl did not report a Linux controller address")
}

pub(super) fn pair_linux_host<F>(address: &str, mut reopen_pairing: F) -> Result<()>
where
    F: FnMut() -> Result<()>,
{
    let mut last_failure = String::from("no pairing attempt was made");
    for attempt in 1..=3 {
        reopen_pairing()?;
        println!("provisioning: LinuxPair attempt {attempt}/3 ({address})");
        // Explicitly select the interactive agent for this attempt. A stale
        // agent from a previous failed run is otherwise a common source of
        // org.bluez.Error.AuthenticationCanceled.
        let _ = bluetoothctl(&["agent", "on"], 5);
        let _ = bluetoothctl(&["default-agent"], 5);
        let mut agent = Command::new("bluetoothctl")
            .args(["--agent", "DisplayYesNo"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .context("start BlueZ confirmation agent")?;
        let mut agent_input = agent.stdin.take().context("open BlueZ agent stdin")?;
        let agent_responder = thread::spawn(move || {
            for _ in 0..160 {
                if agent_input.write_all(b"yes\n").is_err() || agent_input.flush().is_err() {
                    break;
                }
                thread::sleep(Duration::from_millis(250));
            }
        });
        thread::sleep(Duration::from_millis(750));
        let pairing = bluetoothctl(&["--timeout", "25", "pair", address], 30);
        let _ = agent.kill();
        let _ = agent.wait();
        let _ = agent_responder.join();
        match pairing {
            Ok(output)
                if output.contains("Pairing successful") || output.contains("already paired") =>
            {
                return Ok(());
            }
            Ok(output) => last_failure = output,
            Err(error) => last_failure = error.to_string(),
        }
        thread::sleep(Duration::from_secs(1));
    }
    bail!("BlueZ did not complete pairing after 3 attempts: {last_failure}")
}

pub(super) fn discover_hidshift_address() -> Result<String> {
    for attempt in 1..=5 {
        let scan = bluetoothctl(&["--timeout", "8", "scan", "on"], 12).unwrap_or_default();
        let devices = bluetoothctl(&["devices"], 10).unwrap_or_default();
        if let Some(address) = hidshift_address_from_scan(&scan, &devices) {
            return Ok(address);
        }
        if let Some(address) = hidshift_address_from_bluetoothctl(&devices)
            && let Ok(info) = bluetoothctl(&["info", &address], 10)
            && cached_hidshift_bond_is_usable(&info)
        {
            // A cached, bonded device can be restored without a fresh scan.
            // An unbonded cache entry is not an advertisement and must not be
            // handed to `pair`, otherwise BlueZ reports "not available".
            return Ok(address);
        }
        println!("provisioning: LinuxAdvertising retry {attempt}/5");
        thread::sleep(Duration::from_millis(500));
    }
    bail!("bluetoothctl did not discover HIDShift")
}

fn cached_hidshift_bond_is_usable(info: &str) -> bool {
    info.contains("Paired: yes") && info.contains("Bonded: yes")
}

pub(super) fn wait_linux_link(address: &str, timeout: Duration) -> Result<()> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(info) = bluetoothctl(&["info", address], 10)
            && cached_hidshift_bond_is_usable(&info)
            && info.contains("Connected: yes")
        {
            return Ok(());
        }
        let _ = bluetoothctl(&["connect", address], 10);
        thread::sleep(Duration::from_millis(500));
    }
    bail!("BlueZ did not restore the encrypted HIDShift link")
}

pub(super) fn power_on_linux_bluetooth() -> Result<()> {
    // Some BlueZ/kernel combinations expose `bluetoothctl power off` as an
    // rfkill soft block. Clear it before asking BlueZ to power the controller
    // again, then tolerate the short org.bluez.Error.Busy transition.
    let _ = Command::new("rfkill")
        .args(["unblock", "bluetooth"])
        .status();
    let mut last_error = None;
    for _ in 0..3 {
        match bluetoothctl(&["power", "on"], 10) {
            Ok(_) => return Ok(()),
            Err(error) => last_error = Some(error),
        }
        thread::sleep(Duration::from_secs(1));
    }
    match last_error {
        Some(error) => Err(error.context("could not power on the Linux Bluetooth controller")),
        None => bail!("could not power on the Linux Bluetooth controller"),
    }
}

fn hidshift_address_from_bluetoothctl(output: &str) -> Option<String> {
    output.lines().find_map(|line| {
        if !line.contains("HIDShift") {
            return None;
        }
        line.split_whitespace()
            .find(|field| {
                field.len() == 17
                    && field.as_bytes().iter().enumerate().all(|(index, byte)| {
                        if matches!(index, 2 | 5 | 8 | 11 | 14) {
                            *byte == b':'
                        } else {
                            byte.is_ascii_hexdigit()
                        }
                    })
            })
            .map(str::to_owned)
    })
}

fn hidshift_address_from_scan(scan: &str, devices: &str) -> Option<String> {
    scan.lines().find_map(|line| {
        let (event, device) = line.split_once(" Device ")?;
        // bluetoothctl colors the event name even when stdout is piped.
        let event = event.trim().strip_prefix('[')?.strip_suffix(']')?;
        let event = event.trim_end_matches("\x1b[0m").rsplit('m').next()?;
        match event {
            "NEW" => hidshift_address_from_bluetoothctl(device),
            "CHG" => {
                let mut fields = device.split_whitespace();
                let address = fields.next()?;
                // BlueZ can already know the name from an earlier scan or
                // connection. A fresh RSSI ties that cache entry to this scan.
                if fields.next()? == "RSSI:"
                    && fields.next().is_some_and(|value| {
                        value.starts_with("0x") || value.parse::<i16>().is_ok()
                    })
                {
                    devices.lines().find_map(|line| {
                        hidshift_address_from_bluetoothctl(line)
                            .filter(|cached| cached.eq_ignore_ascii_case(address))
                    })
                } else {
                    None
                }
            }
            _ => None,
        }
    })
}

pub(super) fn remove_cached_hidshift_devices() {
    if let Ok(output) = bluetoothctl(&["devices"], 10) {
        for line in output.lines().filter(|line| line.contains("HIDShift")) {
            if let Some(address) = line.split_whitespace().nth(1) {
                let _ = bluetoothctl(&["remove", address], 10);
            }
        }
    }
}

pub(super) fn bluetoothctl(args: &[&str], timeout_seconds: u64) -> Result<String> {
    let output = Command::new("timeout")
        .arg(format!("{timeout_seconds}s"))
        .arg("bluetoothctl")
        .args(args)
        .output()?;
    ensure!(
        output.status.success(),
        "bluetoothctl {:?} failed:\nstdout:\n{}\nstderr:\n{}",
        args,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bluetoothctl_scan_parser_accepts_colored_event_prefixes() {
        assert_eq!(
            hidshift_address_from_scan(
                "[\x1b[0;92mNEW\x1b[0m] Device 02:00:00:00:00:01 HIDShift",
                "",
            ),
            Some("02:00:00:00:00:01".into())
        );
    }

    #[test]
    fn bluetoothctl_scan_recognizes_a_cached_hidshift_by_its_live_rssi() {
        let address = "6A:EE:8F:63:94:A1";
        let devices = format!("Device {address} HIDShift");
        let scan = format!("[\x1b[0;93mCHG\x1b[0m] Device {address} RSSI: 0xffffffca (-54)");
        assert_eq!(
            hidshift_address_from_scan(&scan, &devices).as_deref(),
            Some(address)
        );
        assert_eq!(hidshift_address_from_scan(&scan, ""), None);
        assert_eq!(hidshift_address_from_scan("", &devices), None);
        assert_eq!(
            hidshift_address_from_scan(&format!("[CHG] Device {address} RSSI: nil"), &devices,),
            None
        );
        assert_eq!(
            hidshift_address_from_scan(&format!("[DEL] Device {address} HIDShift"), &devices),
            None
        );
    }
}
