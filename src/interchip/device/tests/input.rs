use super::*;
use crate::reports::{Keyboard6KroReport, StandardHidReport};

#[test]
fn duplicate_standard_input_is_delivered_once() {
    let mut device = link_after_startup(2, fallback_state());
    let mut host = ReliableSender::new(1);
    let hello = Hello {
        role: InterchipRole::Host,
        protocol_version: LINK_PROTOCOL_VERSION,
        firmware_major: 0,
        firmware_minor: 2,
        capabilities: DEVICE_CAPABILITIES,
        active_profile_hash: 0,
    }
    .encode();
    let mut events = Vec::<_, 4>::new();
    device.handle_frame(&host_frame(&mut host, RECORD_HELLO, &hello), 0, &mut events);
    let report = StandardInputReport {
        flags: 0,
        sequence: 7,
        report: StandardHidReport::Keyboard(Keyboard6KroReport::from_bytes([
            0, 0, 4, 0, 0, 0, 0, 0,
        ])),
    };
    let (wire, length) = report.encode();
    let frame = host_frame(
        &mut host,
        RECORD_STANDARD_INPUT_REPORT,
        &wire[..length as usize],
    );
    device.handle_frame(&frame, 1, &mut events);
    device.handle_frame(&frame, 2, &mut events);

    assert_eq!(events.as_slice(), &[DeviceLinkEvent::StandardInput(report)]);
    assert_eq!(device.diagnostics().standard_reports_received, 1);
    assert_eq!(device.diagnostics().duplicate_frames, 1);
}

#[test]
fn standard_input_is_retried_without_losing_a_release_when_usb_queue_is_full() {
    let mut device = link_after_startup(2, fallback_state());
    let mut host = ReliableSender::new(9);
    let hello = Hello {
        role: InterchipRole::Host,
        protocol_version: LINK_PROTOCOL_VERSION,
        firmware_major: 0,
        firmware_minor: 2,
        capabilities: DEVICE_CAPABILITIES,
        active_profile_hash: 0,
    }
    .encode();
    let mut events = Vec::<_, 1>::new();
    device.handle_frame(&host_frame(&mut host, RECORD_HELLO, &hello), 0, &mut events);
    let response = device.next_frame(0).unwrap();
    assert_eq!(response.header.cumulative_ack, 1);

    let release = host_frame(&mut host, RECORD_STANDARD_RELEASE_ALL, &[]);
    device.handle_frame_with_capacity(&release, 1, &mut events, 2);
    assert!(events.is_empty());
    assert_eq!(device.receiver.cumulative_ack(), 1);
    device.handle_frame_with_capacity(&release, 2, &mut events, 3);
    assert_eq!(events.as_slice(), &[DeviceLinkEvent::ReleaseAll]);
    assert_eq!(device.next_frame(2).unwrap().header.cumulative_ack, 2);

    events.clear();
    device.handle_frame_with_capacity(&release, 3, &mut events, 3);
    assert!(events.is_empty());
    assert_eq!(device.next_frame(3).unwrap().header.cumulative_ack, 2);
}

#[test]
fn standard_release_is_retried_when_the_event_buffer_is_full() {
    let mut device = link_after_startup(2, fallback_state());
    let mut host = ReliableSender::new(1);
    let hello = Hello {
        role: InterchipRole::Host,
        protocol_version: LINK_PROTOCOL_VERSION,
        firmware_major: 0,
        firmware_minor: 2,
        capabilities: 0,
        active_profile_hash: 0,
    }
    .encode();
    let mut events = Vec::<_, 1>::new();
    device.handle_frame(&host_frame(&mut host, RECORD_HELLO, &hello), 0, &mut events);
    assert_eq!(device.next_frame(0).unwrap().header.cumulative_ack, 1);

    let release = host_frame(&mut host, RECORD_STANDARD_RELEASE_ALL, &[]);
    events
        .push(DeviceLinkEvent::ForceFallback { operation_id: 1 })
        .unwrap();
    device.handle_frame(&release, 1, &mut events);
    assert_eq!(device.receiver.cumulative_ack(), 1);
    assert_eq!(device.diagnostics().releases_received, 0);

    events.clear();
    device.handle_frame(&release, 2, &mut events);
    assert_eq!(events.as_slice(), &[DeviceLinkEvent::ReleaseAll]);
    assert_eq!(device.next_frame(2).unwrap().header.cumulative_ack, 2);
}

#[test]
fn standard_output_is_sent_only_after_compatible_hello() {
    let mut device = link_after_startup(2, fallback_state());
    let output = StandardOutputReport::new(1, &[0x02]).unwrap();
    assert!(!device.queue_standard_output(output, 0));

    let mut host = ReliableSender::new(1);
    let hello = Hello {
        role: InterchipRole::Host,
        protocol_version: LINK_PROTOCOL_VERSION,
        firmware_major: 0,
        firmware_minor: 2,
        capabilities: DEVICE_CAPABILITIES,
        active_profile_hash: 0,
    }
    .encode();
    let mut events = Vec::<_, 1>::new();
    device.handle_frame(&host_frame(&mut host, RECORD_HELLO, &hello), 0, &mut events);
    // Send the mandatory HELLO_ACK/USB_STATE response first.
    let _ = device.next_frame(1);
    assert!(device.queue_standard_output(output, 2));
    let frame = device.next_frame(2).unwrap();
    let record = RecordIter::new(frame.payload(), frame.header.record_count)
        .next()
        .unwrap()
        .unwrap();
    assert_eq!(record.record_type, RECORD_STANDARD_OUTPUT_REPORT);
    assert_eq!(StandardOutputReport::decode(record.data), Ok(output));
}

#[test]
fn raw_endpoint_input_is_delivered_without_rewriting_report_bytes() {
    let mut device = link_after_startup_with_storage(2, fallback_state(), 0);
    let mut host = ReliableSender::new(1);
    let hello = Hello {
        role: InterchipRole::Host,
        protocol_version: LINK_PROTOCOL_VERSION,
        firmware_major: 0,
        firmware_minor: 2,
        capabilities: CAPABILITY_ENDPOINT_IN,
        active_profile_hash: 0,
    }
    .encode();
    let mut events = Vec::<_, 2>::new();
    device.handle_frame(&host_frame(&mut host, RECORD_HELLO, &hello), 0, &mut events);
    let report = RawEndpointReport::new(0x82, 9, &[0x10, 0xaa, 0xbb]).unwrap();
    let mut encoded = [0; RAW_ENDPOINT_MAX_WIRE_LEN];
    let length = report.encode(&mut encoded).unwrap();
    device.handle_frame(
        &host_frame(&mut host, RECORD_RAW_ENDPOINT_IN, &encoded[..length]),
        1,
        &mut events,
    );
    assert_eq!(events.as_slice(), &[DeviceLinkEvent::RawEndpointIn(report)]);
}
