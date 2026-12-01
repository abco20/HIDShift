use std::error::Error;
use std::fs;
use std::time::Duration;

use hidshift::e2e::{E2eCommand, E2ePacket};
use hidshift::fallback::{FALLBACK_USB_PRODUCT_ID, FALLBACK_USB_VENDOR_ID};
use hidshift::management::{ManagementCommand, ManagementOutputTarget};
use hidshift::output_target::OutputTargetAvailability;
use hidshift_client::ManagementClient;
use serialport::SerialPort;

use crate::host::{
    output_target_status, send_management_command, send_normalized, wait_for_text,
    wait_for_wired_ready,
};
use crate::input::{
    drain_input_events, open_input_events, set_keyboard_led, wait_for_input_event,
    wait_for_key_event,
};
use crate::mirror_protocol::mute_link;
use crate::usb_verify::wait_for_usb_identity;

pub(super) fn prepare_wired_fallback(
    serial: &mut dyn SerialPort,
    client: &mut ManagementClient,
    timeout: Duration,
) -> Result<(), Box<dyn Error>> {
    send_management_command(
        serial,
        client,
        ManagementCommand::ClearMirrorTarget,
        "CLEAR_MIRROR_TARGET",
    )?;
    send_management_command(
        serial,
        client,
        ManagementCommand::SelectOutputTarget(ManagementOutputTarget::Wired),
        "SELECT_OUTPUT_TARGET(Wired)",
    )?;
    wait_for_usb_identity(
        serial,
        FALLBACK_USB_VENDOR_ID,
        FALLBACK_USB_PRODUCT_ID,
        timeout,
    )?;
    wait_for_wired_ready(serial, client, timeout)?;
    Ok(())
}

pub(super) fn verify_fallback_input(
    serial: &mut dyn SerialPort,
) -> Result<Vec<fs::File>, Box<dyn Error>> {
    let mut fallback_events = open_input_events(
        FALLBACK_USB_VENDOR_ID,
        FALLBACK_USB_PRODUCT_ID,
        3,
        Duration::from_secs(3),
    )?;
    // A previous interrupted E2E run may leave the injected physical state
    // pressed. Reset that source boundary before asserting a fresh edge so
    // suppression state cannot make a rerun order-dependent.
    send_normalized(
        serial,
        E2ePacket {
            sequence: 999,
            command: E2eCommand::ReleaseAll,
        },
    )?;
    std::thread::sleep(Duration::from_millis(50));
    drain_input_events(&mut fallback_events)?;
    send_normalized(
        serial,
        E2ePacket {
            sequence: 1_000,
            command: E2eCommand::Keyboard {
                modifiers: 0,
                keys: [0x04, 0, 0, 0, 0, 0],
            },
        },
    )?;
    wait_for_key_event(&mut fallback_events, 30, 1, Duration::from_secs(3))?;
    send_normalized(
        serial,
        E2ePacket {
            sequence: 1_001,
            command: E2eCommand::ReleaseAll,
        },
    )?;
    wait_for_key_event(&mut fallback_events, 30, 0, Duration::from_secs(3))?;
    println!("T03 passed: normalized keyboard injection reached fallback evdev");

    for (sequence, command, event_type, code, value) in [
        (
            1_002,
            E2eCommand::Mouse {
                buttons: 0,
                x: 12,
                y: 0,
                wheel: 0,
                pan: 0,
            },
            2,
            0,
            12,
        ),
        (
            1_003,
            E2eCommand::Mouse {
                buttons: 0,
                x: 0,
                y: -7,
                wheel: 0,
                pan: 0,
            },
            2,
            1,
            -7,
        ),
        (
            1_004,
            E2eCommand::Mouse {
                buttons: 0,
                x: 0,
                y: 0,
                wheel: 1,
                pan: 0,
            },
            2,
            8,
            1,
        ),
        (
            1_005,
            E2eCommand::Mouse {
                buttons: 0,
                x: 0,
                y: 0,
                wheel: 0,
                pan: 1,
            },
            2,
            6,
            1,
        ),
        (
            1_006,
            E2eCommand::Mouse {
                buttons: 1,
                x: 0,
                y: 0,
                wheel: 0,
                pan: 0,
            },
            1,
            0x110,
            1,
        ),
    ] {
        send_normalized(serial, E2ePacket { sequence, command })?;
        wait_for_input_event(
            &mut fallback_events,
            event_type,
            code,
            value,
            Duration::from_secs(3),
        )?;
    }
    send_normalized(
        serial,
        E2ePacket {
            sequence: 1_007,
            command: E2eCommand::ReleaseAll,
        },
    )?;
    wait_for_key_event(&mut fallback_events, 0x110, 0, Duration::from_secs(3))?;
    println!("T04 passed: fallback mouse X/Y/wheel/pan/button reached evdev");

    send_normalized(
        serial,
        E2ePacket {
            sequence: 1_008,
            command: E2eCommand::Consumer { usage: 0x00e9 },
        },
    )?;
    wait_for_key_event(&mut fallback_events, 115, 1, Duration::from_secs(3))?;
    send_normalized(
        serial,
        E2ePacket {
            sequence: 1_009,
            command: E2eCommand::ReleaseAll,
        },
    )?;
    wait_for_key_event(&mut fallback_events, 115, 0, Duration::from_secs(3))?;
    println!("T05 passed: fallback Consumer Volume Up reached evdev");

    set_keyboard_led(&mut fallback_events, 1, false)?;
    set_keyboard_led(&mut fallback_events, 1, true)?;
    wait_for_text(
        serial,
        b"@HIDSHIFT-MIRROR:WIRED_LEDS,02",
        Duration::from_secs(3),
    )?;
    println!("T23 passed: fallback Caps Lock output crossed UART to Host S3");

    Ok(fallback_events)
}

pub(super) fn verify_link_loss(
    serial: &mut dyn SerialPort,
    sequence: &mut u32,
    client: &mut ManagementClient,
    usb_timeout_seconds: u64,
) -> Result<(), Box<dyn Error>> {
    mute_link(serial, sequence, 5_000)?;
    std::thread::sleep(Duration::from_millis(1_650));
    let status = output_target_status(serial, client)?;
    if status.selected != ManagementOutputTarget::Wired
        || status.active.is_some()
        || status.availability != OutputTargetAvailability::Unavailable
    {
        return Err(format!(
            "UART link loss unexpectedly changed/routed the target: selected={:?} active={:?} availability={:?}",
            status.selected, status.active, status.availability
        )
        .into());
    }
    println!("T26 passed: UART link loss kept Wired selected with no active failover target");

    wait_for_wired_ready(serial, client, Duration::from_secs(10))?;
    wait_for_usb_identity(
        serial,
        FALLBACK_USB_VENDOR_ID,
        FALLBACK_USB_PRODUCT_ID,
        Duration::from_secs(usb_timeout_seconds + 5),
    )?;
    println!("T26 passed: UART link recovered in Wired fallback");
    Ok(())
}
