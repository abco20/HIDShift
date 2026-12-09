use super::*;
use crate::interchip::{
    CONTROL_RESPONSE_FRAGMENT_MAX_WIRE_LEN, ControlRequestAssembler, ControlRequestFragment,
    ControlResponseFragment, LinkFrameParser,
};
use crate::management::{
    MANAGEMENT_EVENT_LEN, MANAGEMENT_HID_EVENT_REPORT_ID, MANAGEMENT_HID_REQUEST_REPORT_ID,
    MANAGEMENT_HID_RESPONSE_REPORT_ID, MANAGEMENT_PROTOCOL_VERSION, MANAGEMENT_REQUEST_LEN,
    MANAGEMENT_RESPONSE_LEN, ManagementResponse, ManagementResponsePayload, ManagementResult,
    ManagementStatus, hid,
};

fn management_link() -> (DeviceLink, ReliableSender) {
    let mut device = link_after_startup(2, fallback_state());
    let mut host = ReliableSender::new(9);
    let hello = Hello {
        role: InterchipRole::Host,
        protocol_version: LINK_PROTOCOL_VERSION,
        firmware_major: 0,
        firmware_minor: 2,
        capabilities: CAPABILITY_HID_MANAGEMENT,
        active_profile_hash: 0,
    };
    let mut events = Vec::<DeviceLinkEvent, 4>::new();
    device.handle_frame(
        &host_frame(&mut host, RECORD_HELLO, &hello.encode()),
        1,
        &mut events,
    );
    let ack = device.next_frame(1).unwrap();
    host.acknowledge(ack.header.cumulative_ack);
    assert!(events.is_empty());
    (device, host)
}

#[test]
fn future_management_request_reaches_the_uart_wire_unchanged() {
    let (mut device, _) = management_link();
    let mut bytes = [0xa5; MANAGEMENT_REQUEST_LEN];
    bytes[..5].copy_from_slice(&[MANAGEMENT_PROTOCOL_VERSION, 7, 0xfe, 1, 0]);
    let request = hid::request_payload(MANAGEMENT_HID_REQUEST_REPORT_ID, &bytes).unwrap();
    assert!(device.queue_management_request(request, 2));

    let wire = device.next_frame(2).unwrap().encode().unwrap();
    let mut parser = LinkFrameParser::default();
    let frame = wire
        .into_iter()
        .find_map(|byte| parser.push(byte))
        .unwrap()
        .unwrap();
    let mut records = RecordIter::new(frame.payload(), frame.header.record_count);
    let record = records.next().unwrap().unwrap();
    assert_eq!(record.record_type, RECORD_MANAGEMENT_REQUEST);
    assert_eq!(record.data, bytes);
    assert!(records.finish().is_ok());
}

#[test]
fn management_responses_preserve_future_flags_and_payloads_over_usb_hid() {
    let (mut device, mut host) = management_link();
    let mut events = Vec::<_, 1>::new();
    let mut status = ManagementResponse {
        request_id: 7,
        result: ManagementResult::Ok,
        payload: ManagementResponsePayload::Status(ManagementStatus::empty(4)),
    }
    .encode();
    status[11] = 0xff; // First host's status flags, including reserved bits.
    status[16..].copy_from_slice(&[0x80, 0x00, 0x81, 0xff]);
    let mut future_payload = [0xa5; MANAGEMENT_RESPONSE_LEN];
    future_payload[..5].copy_from_slice(&[MANAGEMENT_PROTOCOL_VERSION, 7, 0, 0xfe, 15]);

    for bytes in [status, future_payload] {
        device.handle_frame(
            &host_frame(&mut host, RECORD_MANAGEMENT_RESPONSE, &bytes),
            2,
            &mut events,
        );
        let Some(DeviceLinkEvent::ManagementResponse(payload)) = events.pop() else {
            panic!("missing management response");
        };
        let packet = hid::response_packet(payload);
        assert_eq!(packet[0], MANAGEMENT_HID_RESPONSE_REPORT_ID);
        assert_eq!(packet[1..], bytes);
    }
    assert_eq!(device.diagnostics().malformed_frames, 0);
}

#[test]
fn future_management_event_reaches_usb_hid_unchanged() {
    let (mut device, mut host) = management_link();
    let mut events = Vec::<_, 1>::new();
    let bytes = [0xfe, 0xfd, 0x00, 0xff];
    device.handle_frame(
        &host_frame(&mut host, RECORD_MANAGEMENT_EVENT, &bytes),
        2,
        &mut events,
    );
    let Some(DeviceLinkEvent::ManagementEvent(payload)) = events.pop() else {
        panic!("missing management event");
    };
    let packet = hid::event_packet(payload);
    assert_eq!(packet[0], MANAGEMENT_HID_EVENT_REPORT_ID);
    assert_eq!(packet[1..], bytes);
    assert_eq!(device.diagnostics().malformed_frames, 0);
}

#[test]
fn wrong_length_management_frames_are_rejected() {
    let (mut device, mut host) = management_link();
    let mut events = Vec::<_, 1>::new();
    let request = [0; MANAGEMENT_REQUEST_LEN + 1];
    for len in [MANAGEMENT_REQUEST_LEN - 1, MANAGEMENT_REQUEST_LEN + 1] {
        assert_eq!(
            hid::request_payload(MANAGEMENT_HID_REQUEST_REPORT_ID, &request[..len]),
            None
        );
    }

    for (record_type, len) in [
        (RECORD_MANAGEMENT_RESPONSE, MANAGEMENT_RESPONSE_LEN),
        (RECORD_MANAGEMENT_EVENT, MANAGEMENT_EVENT_LEN),
    ] {
        let bytes = [0; MANAGEMENT_RESPONSE_LEN + 1];
        for wrong_len in [len - 1, len + 1] {
            let frame = host_frame(&mut host, record_type, &bytes[..wrong_len]);
            device.handle_frame(&frame, 2, &mut events);
            assert!(events.is_empty());
            host.acknowledge(frame.header.tx_sequence);
        }
    }
    assert_eq!(device.diagnostics().malformed_frames, 4);

    let event = [0; MANAGEMENT_EVENT_LEN];
    device.handle_frame(
        &host_frame(&mut host, RECORD_MANAGEMENT_EVENT, &event),
        3,
        &mut events,
    );
    assert_eq!(
        events.as_slice(),
        &[DeviceLinkEvent::ManagementEvent(event)]
    );
}

#[test]
fn control_request_and_response_preserve_request_id_and_payload() {
    let mut device = link_after_startup_with_storage(2, fallback_state(), 0);
    let mut host = ReliableSender::new(1);
    let hello = Hello {
        role: InterchipRole::Host,
        protocol_version: LINK_PROTOCOL_VERSION,
        firmware_major: 0,
        firmware_minor: 2,
        capabilities: CAPABILITY_CONTROL_FORWARDING,
        active_profile_hash: 0,
    }
    .encode();
    let mut events = Vec::<_, 2>::new();
    device.handle_frame(&host_frame(&mut host, RECORD_HELLO, &hello), 0, &mut events);
    let _ = device.next_frame(1);

    let request =
        MirrorControlRequest::new(23, [0xa1, 1, 0x10, 3, 1, 0, 17, 0], &[0x5a; 256]).unwrap();
    assert!(device.queue_control_request(request, 2));
    let mut request_assembler = ControlRequestAssembler::new();
    let mut decoded_request = None;
    let mut last_device_sequence = 0;
    for now_ms in 2..4 {
        let frame = device.next_frame(now_ms).unwrap();
        last_device_sequence = frame.header.tx_sequence;
        let record = RecordIter::new(frame.payload(), frame.header.record_count)
            .next()
            .unwrap()
            .unwrap();
        assert_eq!(record.record_type, RECORD_CONTROL_REQUEST);
        decoded_request = request_assembler
            .push(ControlRequestFragment::decode(record.data).unwrap())
            .unwrap()
            .or(decoded_request);
    }
    let mut heartbeat = host_frame(&mut host, RECORD_HEARTBEAT, &[]);
    heartbeat.set_ack(Some(2), last_device_sequence);
    device.handle_frame(&heartbeat, 4, &mut events);
    host.acknowledge(2);
    let frame = device.next_frame(5).unwrap();
    let record = RecordIter::new(frame.payload(), frame.header.record_count)
        .next()
        .unwrap()
        .unwrap();
    decoded_request = request_assembler
        .push(ControlRequestFragment::decode(record.data).unwrap())
        .unwrap()
        .or(decoded_request);
    assert_eq!(decoded_request, Some(request));

    let response = MirrorControlResponse::new(
        request.request_id,
        crate::interchip::ControlStatus::Success,
        &[0x10; 256],
    )
    .unwrap();
    let mut offset = 0usize;
    while offset < response.data().len() {
        let fragment = ControlResponseFragment::from_response(response, offset).unwrap();
        let mut encoded = [0; CONTROL_RESPONSE_FRAGMENT_MAX_WIRE_LEN];
        let length = fragment.encode(&mut encoded).unwrap();
        device.handle_frame(
            &host_frame(&mut host, RECORD_CONTROL_RESPONSE, &encoded[..length]),
            6 + offset as u64,
            &mut events,
        );
        offset += fragment.data().len();
    }
    assert_eq!(
        events.as_slice(),
        &[DeviceLinkEvent::ControlResponse(response)]
    );
}
