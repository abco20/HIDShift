use std::error::Error;
use std::fs;
use std::io::Write;
use std::time::Duration;

use hidshift::checksum::{crc16_ccitt_false, crc32_ieee};
use hidshift::fallback::{FALLBACK_USB_PRODUCT_ID, FALLBACK_USB_VENDOR_ID};
use hidshift::ids::HostId;
use hidshift::management::{ManagementCommand, ManagementOutputTarget};
use hidshift::mirror::validate_mirror_image;
use hidshift_client::ManagementClient;
use serialport::SerialPort;

use crate::bluetooth::{run_ble_management, verify_ble_management_switching};
use crate::cli::Arguments;
use crate::fallback_tests::{prepare_wired_fallback, verify_fallback_input, verify_link_loss};
use crate::flash::{EspflashTarget, reset_device_s3};
use crate::host::{send_management_command, wait_for_text, wait_for_wired_ready};
use crate::input::{
    hidraw_get_feature, hidraw_set_feature, open_hidraw, open_input_events, set_keyboard_led,
    wait_for_hidraw_report, wait_for_key_event,
};
use crate::mirror_protocol::{
    activate_candidate_zero, arm_link_crc_failure, assert_link_crc_retry, inject_endpoint,
    nonzero_hash, register_profile, reset_mock_status, set_control_response,
    wait_for_mirror_candidate,
};
use crate::usb_verify::{
    find_usb_device_matching_plan, plan_identity, usb_identity_present, verify_usb_plan,
    wait_for_usb_identity, wait_for_usb_plan,
};

pub(super) fn run(
    arguments: &Arguments,
    serial: &mut dyn SerialPort,
    client: &mut ManagementClient,
    device_target: Option<EspflashTarget<'_>>,
) -> Result<(), Box<dyn Error>> {
    let mut sequence = 2;
    let profile_a = fs::read(&arguments.profile_a)?;
    let plan_a = validate_mirror_image(&profile_a)
        .map_err(|reason| format!("Profile A validation failed: {reason:?}"))?;
    let (vid_a, pid_a) = plan_identity(&plan_a.device_descriptor);
    let profile_b = fs::read(&arguments.profile_b)?;
    let plan_b = validate_mirror_image(&profile_b)
        .map_err(|reason| format!("Profile B validation failed: {reason:?}"))?;
    let (vid_b, pid_b) = plan_identity(&plan_b.device_descriptor);
    let invalid_profile = fs::read(&arguments.invalid_profile)?;

    prepare_wired_fallback(
        serial,
        client,
        Duration::from_secs(arguments.usb_timeout_seconds),
    )?;
    println!("T02 passed: HIDShift Wired fallback enumerated");
    let mut fallback_events = verify_fallback_input(serial)?;

    if let Some(address) = arguments.ble_address.as_deref() {
        verify_ble_management_switching(
            serial,
            &arguments.hidshiftctl,
            address,
            arguments.ble_host_slot,
            &mut fallback_events,
            arguments.usb_timeout_seconds,
        )?;
    } else {
        println!("T06-T08 skipped: pass --ble-address for bonded BlueZ Management E2E");
    }

    verify_link_loss(serial, &mut sequence, client, arguments.usb_timeout_seconds)?;

    register_profile(serial, &profile_a, 1, &mut sequence, true)?;
    wait_for_text(
        serial,
        b"profile result transfer=1",
        Duration::from_secs(10),
    )?;
    wait_for_mirror_candidate(
        serial,
        client,
        nonzero_hash(crc32_ieee(&profile_a)),
        Duration::from_secs(5),
    )?;

    activate_candidate_zero(serial, client)?;
    wait_for_usb_plan(
        serial,
        &plan_a,
        Duration::from_secs(arguments.usb_timeout_seconds),
    )?;
    wait_for_wired_ready(
        serial,
        client,
        Duration::from_secs(arguments.usb_timeout_seconds),
    )?;
    verify_usb_plan(&plan_a)?;
    println!("T10-T12 passed: registered and enumerated {vid_a:04x}:{pid_a:04x}");

    let mut keyboard_events = open_input_events(vid_a, pid_a, 1, Duration::from_secs(3))?;
    inject_endpoint(serial, &mut sequence, 0x81, &[0, 0, 0x04, 0, 0, 0, 0, 0])?;
    wait_for_key_event(&mut keyboard_events, 30, 1, Duration::from_secs(3))?;
    inject_endpoint(serial, &mut sequence, 0x81, &[0; 8])?;
    wait_for_key_event(&mut keyboard_events, 30, 0, Duration::from_secs(3))?;
    println!("T13 passed: raw endpoint 0x81 produced KEY_A press/release in evdev");

    reset_mock_status(serial, &mut sequence)?;
    arm_link_crc_failure(serial, &mut sequence)?;
    inject_endpoint(serial, &mut sequence, 0x81, &[0, 0, 0x05, 0, 0, 0, 0, 0])?;
    wait_for_key_event(&mut keyboard_events, 48, 1, Duration::from_secs(3))?;
    inject_endpoint(serial, &mut sequence, 0x81, &[0; 8])?;
    wait_for_key_event(&mut keyboard_events, 48, 0, Duration::from_secs(3))?;
    assert_link_crc_retry(serial, &mut sequence)?;
    println!("T25 passed: corrupted UART frame was retried and delivered once");

    // Force an edge even when Caps Lock was already enabled by an earlier run.
    set_keyboard_led(&mut keyboard_events, 1, false)?;
    set_keyboard_led(&mut keyboard_events, 1, true)?;
    wait_for_text(
        serial,
        b"@HIDSHIFT-MIRROR:RAW_OUT,01,1,[02]",
        Duration::from_secs(3),
    )?;
    println!("T14 passed: Caps Lock LED reached raw endpoint 0x01 unchanged");

    if let Some(address) = arguments.ble_address.as_deref() {
        let host_slot = arguments.ble_host_slot.to_string();
        run_ble_management(
            &arguments.hidshiftctl,
            address,
            &["target", "ble", &host_slot],
        )?;
        run_ble_management(&arguments.hidshiftctl, address, &["mirror", "status"])?;
    } else {
        send_management_command(
            serial,
            client,
            ManagementCommand::SelectOutputTarget(ManagementOutputTarget::Ble(HostId(1))),
            "SELECT_OUTPUT_TARGET(BLE 1)",
        )?;
    }
    wait_for_usb_identity(
        serial,
        FALLBACK_USB_VENDOR_ID,
        FALLBACK_USB_PRODUCT_ID,
        Duration::from_secs(arguments.usb_timeout_seconds),
    )?;
    println!("T20/T22 passed: BLE selection forced fallback while retaining Mirror A");
    if let Some(address) = arguments.ble_address.as_deref() {
        run_ble_management(&arguments.hidshiftctl, address, &["target", "usb"])?;
    } else {
        send_management_command(
            serial,
            client,
            ManagementCommand::SelectOutputTarget(ManagementOutputTarget::Wired),
            "SELECT_OUTPUT_TARGET(Wired)",
        )?;
    }
    wait_for_usb_plan(
        serial,
        &plan_a,
        Duration::from_secs(arguments.usb_timeout_seconds),
    )?;
    wait_for_wired_ready(
        serial,
        client,
        Duration::from_secs(arguments.usb_timeout_seconds),
    )?;
    println!("T21 passed: Wired selection restored saved Mirror A");

    if arguments.skip_hidraw {
        println!("T15 skipped explicitly: Linux hidraw access was not requested");
    } else {
        verify_vendor_reports(serial, &mut sequence, vid_a, pid_a)?;
    }

    register_profile(serial, &profile_b, 2, &mut sequence, true)?;
    wait_for_text(
        serial,
        b"profile result transfer=2",
        Duration::from_secs(10),
    )?;
    wait_for_mirror_candidate(
        serial,
        client,
        nonzero_hash(crc32_ieee(&profile_b)),
        Duration::from_secs(5),
    )?;
    activate_candidate_zero(serial, client)?;
    wait_for_usb_plan(
        serial,
        &plan_b,
        Duration::from_secs(arguments.usb_timeout_seconds),
    )?;
    wait_for_wired_ready(
        serial,
        client,
        Duration::from_secs(arguments.usb_timeout_seconds),
    )?;
    if usb_identity_present(vid_a, pid_a)? {
        return Err("Profile A remained enumerated after activating Profile B".into());
    }
    verify_usb_plan(&plan_b)?;
    println!("T18 passed: switched without reflashing to {vid_b:04x}:{pid_b:04x}");

    register_profile(serial, &invalid_profile, 3, &mut sequence, false)?;
    if find_usb_device_matching_plan(&plan_b)?.is_none() {
        return Err("invalid Profile replaced the active presentation".into());
    }
    println!("T19 passed: invalid Profile rejected and Profile B preserved");

    match device_target {
        Some(target) if target.has_runtime_uart() => {
            reset_device_s3(target)?;
            wait_for_usb_plan(
                serial,
                &plan_b,
                Duration::from_secs(arguments.usb_timeout_seconds),
            )?;
            wait_for_wired_ready(
                serial,
                client,
                Duration::from_secs(arguments.usb_timeout_seconds),
            )?;
            println!("T24 passed: Device S3 reboot restored saved Profile B");
        }
        Some(_) => println!("T24 skipped: native USB-JTAG is unavailable during HID presentation"),
        None => println!("T24 skipped: --device-flash-port was not provided"),
    }
    Ok(())
}

fn verify_vendor_reports(
    serial: &mut dyn SerialPort,
    sequence: &mut u32,
    vid_a: u16,
    pid_a: u16,
) -> Result<(), Box<dyn Error>> {
    let mut vendor_hidraw = open_hidraw(vid_a, pid_a, 1, Duration::from_secs(3))?;
    let vendor_report =
        core::array::from_fn::<_, 64, _>(|index| if index == 0 { 0x10 } else { index as u8 });
    inject_endpoint(serial, sequence, 0x82, &vendor_report)?;
    wait_for_hidraw_report(&mut vendor_hidraw, &vendor_report, Duration::from_secs(3))?;
    vendor_hidraw.write_all(&vendor_report)?;
    let expected_crc = format!(
        "@HIDSHIFT-MIRROR:RAW_OUT_CRC,02,64,{:04X}",
        crc16_ccitt_false(&vendor_report)
    );
    wait_for_text(serial, expected_crc.as_bytes(), Duration::from_secs(3))?;
    println!("T15 passed: 64-byte Vendor IN/OUT report preserved through hidraw");

    let expected_feature =
        core::array::from_fn::<_, 17, _>(
            |index| {
                if index == 0 { 0x10 } else { 0xa0 + index as u8 }
            },
        );
    set_control_response(serial, sequence, 0, &expected_feature)?;
    let mut feature = [0u8; 17];
    feature[0] = 0x10;
    let length = hidraw_get_feature(&vendor_hidraw, &mut feature)?;
    if length != feature.len() || feature != expected_feature {
        return Err(format!(
            "GET_REPORT mismatch: length={length} actual={feature:02x?} expected={expected_feature:02x?}"
        )
        .into());
    }
    wait_for_text(
        serial,
        b"[A1, 01, 10, 03, 01, 00, 11, 00],0",
        Duration::from_secs(3),
    )?;
    println!("T16 passed: HIDIOCGFEATURE crossed deferred EP0 and preserved Report ID");

    set_control_response(serial, sequence, 0, &[])?;
    let feature_set =
        core::array::from_fn::<_, 17, _>(
            |index| {
                if index == 0 { 0x10 } else { 0x50 + index as u8 }
            },
        );
    let length = hidraw_set_feature(&vendor_hidraw, &feature_set)?;
    if length != feature_set.len() {
        return Err(format!(
            "SET_REPORT length mismatch: {length} != {}",
            feature_set.len()
        )
        .into());
    }
    let expected_request = format!(
        "[21, 09, 10, 03, 01, 00, 11, 00],17,{:04X}",
        crc16_ccitt_false(&feature_set)
    );
    wait_for_text(serial, expected_request.as_bytes(), Duration::from_secs(3))?;
    println!("T17 passed: HIDIOCSFEATURE payload and Report ID reached synthetic Host");
    Ok(())
}
