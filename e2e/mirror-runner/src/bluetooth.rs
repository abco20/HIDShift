use std::error::Error;
use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use hidshift::e2e::{E2eCommand, E2ePacket};
use hidshift::fallback::{FALLBACK_USB_PRODUCT_ID, FALLBACK_USB_VENDOR_ID};
use hidshift::ids::HostId;
use hidshift::management::ManagementCommand;
use hidshift_client::ManagementClient;
use serialport::SerialPort;

use crate::host::{send_management_command, send_normalized};
use crate::input::{
    assert_no_input_event, drain_input_events, open_named_input_events, wait_for_key_event,
};
use crate::usb_verify::wait_for_usb_identity;

pub(super) fn run_ble_management(
    hidshiftctl: &Path,
    address: &str,
    arguments: &[&str],
) -> Result<(), Box<dyn Error>> {
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut last_failure = String::new();
    while Instant::now() < deadline {
        let output = Command::new(hidshiftctl)
            .args(["--ble", "--address", address])
            .args(arguments)
            .output()?;
        if output.status.success() {
            return Ok(());
        }
        last_failure = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        std::thread::sleep(Duration::from_millis(250));
    }
    Err(format!(
        "BLE Management command {:?} failed after reconnect retries: {last_failure}",
        arguments
    )
    .into())
}

pub(super) fn verify_ble_management_switching(
    serial: &mut dyn SerialPort,
    hidshiftctl: &Path,
    address: &str,
    host_slot: u8,
    fallback_events: &mut [fs::File],
    usb_timeout_seconds: u64,
) -> Result<(), Box<dyn Error>> {
    if !(1..=4).contains(&host_slot) {
        return Err(format!("--ble-host-slot must be 1..=4, got {host_slot}").into());
    }
    if !hidshiftctl.is_file() {
        return Err(format!(
            "{} does not exist; build hidshiftctl --release first",
            hidshiftctl.display()
        )
        .into());
    }
    drain_input_events(fallback_events)?;
    send_normalized(
        serial,
        E2ePacket {
            sequence: 1_100,
            command: E2eCommand::Keyboard {
                modifiers: 0,
                keys: [0x04, 0, 0, 0, 0, 0],
            },
        },
    )?;
    wait_for_key_event(fallback_events, 30, 1, Duration::from_secs(3))?;

    let host_slot_text = host_slot.to_string();
    run_ble_management(hidshiftctl, address, &["target", "ble", &host_slot_text])?;
    wait_for_key_event(fallback_events, 30, 0, Duration::from_secs(3))?;
    let mut ble_events = open_named_input_events("HIDShift Keyboard", Duration::from_secs(8))?;
    drain_input_events(&mut ble_events)?;
    send_normalized(
        serial,
        E2ePacket {
            sequence: 1_101,
            command: E2eCommand::Keyboard {
                modifiers: 0,
                keys: [0x04, 0, 0, 0, 0, 0],
            },
        },
    )?;
    assert_no_input_event(&mut ble_events, 1, 30, 1, Duration::from_millis(500))?;
    send_normalized(
        serial,
        E2ePacket {
            sequence: 1_102,
            command: E2eCommand::ReleaseAll,
        },
    )?;
    send_normalized(
        serial,
        E2ePacket {
            sequence: 1_103,
            command: E2eCommand::Keyboard {
                modifiers: 0,
                keys: [0x05, 0, 0, 0, 0, 0],
            },
        },
    )?;
    wait_for_key_event(&mut ble_events, 48, 1, Duration::from_secs(3))?;

    run_ble_management(hidshiftctl, address, &["target", "usb"])?;
    wait_for_key_event(&mut ble_events, 48, 0, Duration::from_secs(3))?;
    wait_for_usb_identity(
        serial,
        FALLBACK_USB_VENDOR_ID,
        FALLBACK_USB_PRODUCT_ID,
        Duration::from_secs(usb_timeout_seconds),
    )?;
    drain_input_events(fallback_events)?;
    send_normalized(
        serial,
        E2ePacket {
            sequence: 1_104,
            command: E2eCommand::Keyboard {
                modifiers: 0,
                keys: [0x05, 0, 0, 0, 0, 0],
            },
        },
    )?;
    assert_no_input_event(fallback_events, 1, 48, 1, Duration::from_millis(500))?;
    send_normalized(
        serial,
        E2ePacket {
            sequence: 1_105,
            command: E2eCommand::ReleaseAll,
        },
    )?;
    drain_input_events(&mut ble_events)?;
    send_normalized(
        serial,
        E2ePacket {
            sequence: 1_106,
            command: E2eCommand::Keyboard {
                modifiers: 0,
                keys: [0x04, 0, 0, 0, 0, 0],
            },
        },
    )?;
    wait_for_key_event(fallback_events, 30, 1, Duration::from_secs(3))?;
    assert_no_input_event(&mut ble_events, 1, 30, 1, Duration::from_millis(500))?;
    send_normalized(
        serial,
        E2ePacket {
            sequence: 1_107,
            command: E2eCommand::ReleaseAll,
        },
    )?;
    wait_for_key_event(fallback_events, 30, 0, Duration::from_secs(3))?;
    run_ble_management(hidshiftctl, address, &["target", "status"])?;
    println!(
        "T06-T08 passed: BLE GATT Management switched both directions with release, suppression and no broadcast"
    );
    Ok(())
}

pub(super) fn pair_linux_ble_peer(
    serial: &mut dyn SerialPort,
    client: &mut ManagementClient,
    address: &str,
    host_slot: u8,
) -> Result<(), Box<dyn Error>> {
    // The Mirror test image uses volatile Host state, so flashing always
    // requires a fresh pairing. Remove a stale BlueZ bond before opening the
    // firmware pairing window; otherwise each side can retain different keys.
    let _ = Command::new("bluetoothctl")
        .args(["remove", address])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    send_management_command(
        serial,
        client,
        ManagementCommand::StartPairing(HostId(host_slot)),
        "START_PAIRING",
    )?;

    let mut bluez = Command::new("bluetoothctl")
        .args(["--agent", "NoInputNoOutput"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("start bluetoothctl: {error}"))?;
    let mut bluez_stdin = bluez
        .stdin
        .take()
        .ok_or("bluetoothctl stdin was not available")?;
    std::thread::sleep(Duration::from_secs(1));
    bluez_stdin.write_all(b"default-agent\nscan on\n")?;
    bluez_stdin.flush()?;
    let discovery_deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < discovery_deadline {
        let devices = Command::new("bluetoothctl").arg("devices").output()?;
        if String::from_utf8_lossy(&devices.stdout).contains(address) {
            break;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    let devices = Command::new("bluetoothctl").arg("devices").output()?;
    if !String::from_utf8_lossy(&devices.stdout).contains(address) {
        let _ = bluez.kill();
        let _ = bluez.wait();
        return Err(format!("BlueZ did not discover HIDShift peer {address}").into());
    }
    writeln!(bluez_stdin, "pair {address}")?;
    bluez_stdin.flush()?;
    std::thread::sleep(Duration::from_secs(12));
    writeln!(bluez_stdin, "trust {address}\nscan off\nquit")?;
    drop(bluez_stdin);
    let bluez_output = bluez
        .wait_with_output()
        .map_err(|error| format!("wait for bluetoothctl pairing: {error}"))?;
    if !bluez_output.status.success() {
        return Err(format!(
            "BlueZ pairing failed for {address}: {}{}",
            String::from_utf8_lossy(&bluez_output.stdout),
            String::from_utf8_lossy(&bluez_output.stderr)
        )
        .into());
    }
    let info = Command::new("bluetoothctl")
        .args(["info", address])
        .output()
        .map_err(|error| format!("inspect BLE peer {address}: {error}"))?;
    let info_text = String::from_utf8_lossy(&info.stdout);
    if !info.status.success()
        || !info_text.contains("Paired: yes")
        || !info_text.contains("Bonded: yes")
    {
        return Err(format!(
            "BlueZ did not retain a bond for {address}: {info_text}\npair session: {}{}",
            String::from_utf8_lossy(&bluez_output.stdout),
            String::from_utf8_lossy(&bluez_output.stderr)
        )
        .into());
    }
    println!("BLE setup: paired Linux with HIDShift Host slot {host_slot}");
    Ok(())
}
