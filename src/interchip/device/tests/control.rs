use super::*;
use crate::interchip::{
    CONTROL_RESPONSE_FRAGMENT_MAX_WIRE_LEN, ControlRequestAssembler, ControlRequestFragment,
    ControlResponseFragment,
};
use crate::management::{
    ManagementEvent, ManagementRequest, ManagementResponse, ManagementResponsePayload,
    ManagementResult, ManagementStatus,
};

#[test]
fn management_request_response_and_event_cross_the_device_link_without_serial_framing() {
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
    let _ = device.next_frame(1);

    let request = ManagementRequest {
        request_id: 7,
        command: crate::management::ManagementCommand::GetStatus,
    };
    assert!(device.queue_management_request(request, 2));
    let request_frame = device.next_frame(2).unwrap();
    let mut records = RecordIter::new(request_frame.payload(), request_frame.header.record_count);
    let record = records.next().unwrap().unwrap();
    assert_eq!(record.record_type, RECORD_MANAGEMENT_REQUEST);
    assert_eq!(ManagementRequest::decode(record.data), Ok(request));
    assert!(records.finish().is_ok());

    let response = ManagementResponse {
        request_id: 7,
        result: ManagementResult::Ok,
        payload: ManagementResponsePayload::Status(ManagementStatus::empty(4)),
    };
    device.handle_frame(
        &host_frame(&mut host, RECORD_MANAGEMENT_RESPONSE, &response.encode()),
        3,
        &mut events,
    );
    let event = ManagementEvent::StatusChanged { sequence: 11 };
    device.handle_frame(
        &host_frame(&mut host, RECORD_MANAGEMENT_EVENT, &event.encode()),
        4,
        &mut events,
    );
    assert_eq!(
        events.as_slice(),
        &[
            DeviceLinkEvent::ManagementResponse(response),
            DeviceLinkEvent::ManagementEvent(event),
        ]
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
