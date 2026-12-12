//! Linked Wired/BLE computer routing on real hardware.
//!
//! One Linux PC is reachable through Device S3 USB and through the bonded BLE
//! slot. Once linked, Wired is preferred, a UART link loss falls back to the
//! linked BLE slot, and the link's return switches input back to Wired.

use std::error::Error;
use std::fs;
use std::time::{Duration, Instant};

use hidshift::e2e::{E2eCommand, E2ePacket};
use hidshift::fallback::{FALLBACK_USB_PRODUCT_ID, FALLBACK_USB_VENDOR_ID};
use hidshift::ids::HostId;
use hidshift::management::ManagementOutputTargetStatus;
use hidshift::management::{ManagementCommand, ManagementOutputTarget};
use hidshift_client::ManagementClient;
use serialport::SerialPort;

use crate::fallback_tests::prepare_wired_fallback;
use crate::host::{output_target_status, send_management_command, send_normalized};
use crate::input::{
    assert_no_input_event, drain_input_events, open_input_events, open_named_input_events,
    wait_for_key_event,
};
use crate::mirror_protocol::mute_link;

const KEY_A_USAGE: u8 = 0x04;
const KEY_A_EVDEV: u16 = 30;
const LINK_MUTE_MS: u32 = 5_000;

pub(super) fn verify_linked_auto_route(
    serial: &mut dyn SerialPort,
    client: &mut ManagementClient,
    host_slot: u8,
    usb_timeout_seconds: u64,
) -> Result<(), Box<dyn Error>> {
    if !(1..=4).contains(&host_slot) {
        return Err(format!("--ble-host-slot must be 1..=4, got {host_slot}").into());
    }
    let host = HostId(host_slot);
    let ble_target = ManagementOutputTarget::Ble(host);
    let timeout = Duration::from_secs(usb_timeout_seconds);

    prepare_wired_fallback(serial, client, timeout)?;
    wait_for_status(serial, client, "linked BLE slot ready", timeout, |status| {
        status.ready_ble_mask & (1 << (host_slot - 1)) != 0
    })?;
    let result = run_linked_scenario(serial, client, host, ble_target, timeout);
    // Leave the board unlinked so later suites keep the unlinked T26 contract.
    let cleanup = send_management_command(
        serial,
        client,
        ManagementCommand::SetWiredHostLink {
            expected_generation: None,
            ble_host: None,
        },
        "SET_WIRED_HOST_LINK(None)",
    );
    result.and(cleanup)
}

fn run_linked_scenario(
    serial: &mut dyn SerialPort,
    client: &mut ManagementClient,
    host: HostId,
    ble_target: ManagementOutputTarget,
    timeout: Duration,
) -> Result<(), Box<dyn Error>> {
    let mut wired_events = open_input_events(
        FALLBACK_USB_VENDOR_ID,
        FALLBACK_USB_PRODUCT_ID,
        3,
        Duration::from_secs(3),
    )?;
    let mut ble_events = open_named_input_events("HIDShift Keyboard", Duration::from_secs(8))?;
    let mut sequence = 2_000;

    // Selecting the linked BLE slot selects the same computer, so Wired wins.
    send_management_command(
        serial,
        client,
        ManagementCommand::SetWiredHostLink {
            expected_generation: None,
            ble_host: Some(host),
        },
        "SET_WIRED_HOST_LINK",
    )?;
    send_management_command(
        serial,
        client,
        ManagementCommand::SelectOutputTarget(ble_target),
        "SELECT_OUTPUT_TARGET(linked BLE)",
    )?;
    wait_for_route(serial, client, ManagementOutputTarget::Wired, timeout)?;
    tap_key_on(serial, &mut sequence, &mut wired_events, &mut ble_events)?;
    println!("T27 passed: selecting the linked BLE slot keeps the computer on ready Wired");

    // UART link loss falls back to linked BLE without changing the selection.
    let muted_at = Instant::now();
    let mut mirror_sequence = 2;
    mute_link(serial, &mut mirror_sequence, LINK_MUTE_MS)?;
    wait_for_route(serial, client, ble_target, Duration::from_secs(4))?;
    let fallback_ms = muted_at.elapsed().as_millis();
    // Device S3 re-enumerates its Fallback USB on link loss, so the old Wired
    // evdev nodes are gone and cannot observe stray input here.
    drop(wired_events);
    tap_key_on(serial, &mut sequence, &mut ble_events, &mut [])?;
    println!("T28 passed: UART link loss routed the linked computer over BLE in {fallback_ms} ms");

    // The link's return prefers Wired again.
    wait_for_route(
        serial,
        client,
        ManagementOutputTarget::Wired,
        Duration::from_millis(u64::from(LINK_MUTE_MS)) + timeout,
    )?;
    let recovered_ms = muted_at.elapsed().as_millis();
    let mut wired_events =
        open_input_events(FALLBACK_USB_VENDOR_ID, FALLBACK_USB_PRODUCT_ID, 3, timeout)?;
    tap_key_on(serial, &mut sequence, &mut wired_events, &mut ble_events)?;
    println!(
        "T29 passed: UART link recovery switched the linked computer back to Wired at {recovered_ms} ms"
    );
    Ok(())
}

/// Taps `A` and requires it on `expected` only.
fn tap_key_on(
    serial: &mut dyn SerialPort,
    sequence: &mut u32,
    expected: &mut [fs::File],
    other: &mut [fs::File],
) -> Result<(), Box<dyn Error>> {
    drain_input_events(expected)?;
    drain_input_events(other)?;
    // Wait between press and release: one evdev read can return both events.
    for (command, value) in [
        (
            E2eCommand::Keyboard {
                modifiers: 0,
                keys: [KEY_A_USAGE, 0, 0, 0, 0, 0],
            },
            1,
        ),
        (E2eCommand::ReleaseAll, 0),
    ] {
        send_normalized(
            serial,
            E2ePacket {
                sequence: *sequence,
                command,
            },
        )?;
        *sequence = sequence.wrapping_add(1);
        wait_for_key_event(expected, KEY_A_EVDEV, value, Duration::from_secs(3))?;
    }
    assert_no_input_event(other, 1, KEY_A_EVDEV, 1, Duration::from_millis(300))
}

fn wait_for_route(
    serial: &mut dyn SerialPort,
    client: &mut ManagementClient,
    active: ManagementOutputTarget,
    timeout: Duration,
) -> Result<(), Box<dyn Error>> {
    wait_for_status(
        serial,
        client,
        &format!("selected=Wired active={active:?}"),
        timeout,
        |status| status.selected == ManagementOutputTarget::Wired && status.active == Some(active),
    )
}

fn wait_for_status(
    serial: &mut dyn SerialPort,
    client: &mut ManagementClient,
    description: &str,
    timeout: Duration,
    accept: impl Fn(&ManagementOutputTargetStatus) -> bool,
) -> Result<(), Box<dyn Error>> {
    let deadline = Instant::now() + timeout;
    let mut last = None;
    while Instant::now() < deadline {
        // The serial management channel stays up while the UART link is muted.
        match output_target_status(serial, client) {
            Ok(status) if accept(&status) => return Ok(()),
            Ok(status) => last = Some(status),
            Err(_) => {
                client.cancel();
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Err(format!("timeout waiting for {description}; last status {last:?}").into())
}
