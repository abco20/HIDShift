use super::*;
use crate::interchip::LINK_TX_WINDOW;
use crate::reports::{Keyboard6KroReport, StandardHidReport};

#[test]
fn update_requires_established_session_and_is_applied_once() {
    let mut device = link_after_startup(2, fallback_state());
    let mut host = ReliableSender::new(9);
    let mut events = Vec::<DeviceLinkEvent, 4>::new();
    let mode = DeviceUpdateMode::UsbJtag;
    device.handle_frame(
        &host_frame(&mut host, RECORD_ENTER_UPDATE_MODE, &mode.encode()),
        0,
        &mut events,
    );
    assert!(events.is_empty());
    host.reset_session(9);
    let hello = Hello {
        role: InterchipRole::Host,
        protocol_version: LINK_PROTOCOL_VERSION,
        firmware_major: 0,
        firmware_minor: 2,
        capabilities: 0,
        active_profile_hash: 0,
    };
    device.handle_frame(
        &host_frame(&mut host, RECORD_HELLO, &hello.encode()),
        1,
        &mut events,
    );
    device.handle_frame(
        &host_frame(&mut host, RECORD_ENTER_UPDATE_MODE, &mode.encode()),
        2,
        &mut events,
    );
    assert!(events.is_empty());
    assert!(device.next_frame(2).is_some());
    let mut unrelated = host_frame(&mut host, RECORD_ENTER_UPDATE_MODE, &mode.encode());
    unrelated.header.ack_session = 42;
    device.handle_frame(&unrelated, 3, &mut events);
    assert!(events.is_empty());
    let update = host_frame(&mut host, RECORD_ENTER_UPDATE_MODE, &mode.encode());
    device.handle_frame(&update, 4, &mut events);
    device.handle_frame(&update, 5, &mut events);
    assert_eq!(events.as_slice(), &[DeviceLinkEvent::EnterUpdateMode(mode)]);
}

#[test]
fn hello_ack_includes_current_usb_state() {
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
    let frame = host_frame(&mut host, RECORD_HELLO, &hello);
    let mut events = Vec::<_, 2>::new();
    device.handle_frame(&frame, 0, &mut events);
    assert!(device.host_compatible());

    let response = device.next_frame(1).unwrap();
    let records: Vec<_, 2> = RecordIter::new(response.payload(), response.header.record_count)
        .map(Result::unwrap)
        .collect();
    assert_eq!(records.len(), 2);
    assert_eq!(records[0].record_type, RECORD_HELLO_ACK);
    assert_eq!(UsbState::decode(records[1].data), Ok(fallback_state()));
}

#[test]
fn hello_followed_by_heartbeat_is_accepted_from_a_new_session() {
    let mut device = link_after_startup(10, fallback_state());
    let mut host = ReliableSender::new(20);
    let hello = Hello {
        role: InterchipRole::Host,
        protocol_version: LINK_PROTOCOL_VERSION,
        firmware_major: 0,
        firmware_minor: 2,
        capabilities: 0,
        active_profile_hash: 0,
    }
    .encode();
    let mut payload = [0; LINK_PAYLOAD_CAPACITY];
    let (len, count) = encode_records(
        &[
            Record {
                record_type: RECORD_HELLO,
                flags: 0,
                data: &hello,
            },
            Record {
                record_type: RECORD_HEARTBEAT,
                flags: 0,
                data: &[],
            },
        ],
        &mut payload,
    )
    .unwrap();
    let frame = host.queue(&payload[..usize::from(len)], count, 0).unwrap();

    device.handle_frame(&frame, 0, &mut Vec::<_, 2>::new());
    assert!(device.host_compatible());
    assert_eq!(device.host_session(), Some(20));
    assert_eq!(device.next_frame(0).unwrap().header.cumulative_ack, 1);
}

#[test]
fn hello_received_before_startup_transmit_does_not_skip_device_sequence_one() {
    let mut device = DeviceLink::new(2, fallback_state());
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
    let startup = device.next_frame(0).unwrap();
    let reply = device.next_frame(1).unwrap();
    assert_eq!(startup.header.tx_sequence, 1);
    assert_eq!(reply.header.tx_sequence, 2);
    assert_eq!(reply.header.ack_session, 9);
    let mut ack = LinkFrame::empty(9);
    ack.set_ack(Some(0xfeed), 2);
    device.handle_frame(&ack, 2, &mut events);
    assert_eq!(device.sender.pending_len(), 2);

    ack.set_ack(Some(2), 2);
    device.handle_frame(&ack, 2, &mut events);
    assert_eq!(device.sender.pending_len(), 0);
    assert!(device.next_frame(2).is_none());
    let heartbeat = device.next_frame(501).unwrap();
    assert_eq!(heartbeat.header.tx_sequence, 0);
    assert_eq!(heartbeat.header.cumulative_ack, 1);
}

#[test]
fn new_host_session_must_repeat_hello_before_commands_are_acked() {
    let mut device = link_after_startup(2, fallback_state());
    let mut original_host = ReliableSender::new(1);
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
    device.handle_frame(
        &host_frame(&mut original_host, RECORD_HELLO, &hello),
        0,
        &mut events,
    );
    assert!(device.host_compatible());

    let mut restarted_host = ReliableSender::new(9);
    let report = StandardInputReport {
        flags: 0,
        sequence: 1,
        report: StandardHidReport::Keyboard(Keyboard6KroReport::from_bytes([
            0, 0, 4, 0, 0, 0, 0, 0,
        ])),
    };
    let (wire, length) = report.encode();
    device.handle_frame(
        &host_frame(
            &mut restarted_host,
            RECORD_STANDARD_INPUT_REPORT,
            &wire[..length as usize],
        ),
        1,
        &mut events,
    );

    assert!(device.host_compatible());
    assert!(events.is_empty());
    assert_eq!(device.receiver.session_id(), Some(1));

    restarted_host.reset_session(9);
    device.handle_frame(
        &host_frame(&mut restarted_host, RECORD_HELLO, &hello),
        2,
        &mut events,
    );
    assert!(device.host_compatible());
}

#[test]
fn link_reset_requires_a_new_hello_before_more_commands_are_acked() {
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
    device.handle_frame(
        &host_frame(&mut host, RECORD_LINK_RESET, &[]),
        1,
        &mut events,
    );
    assert!(!device.host_compatible());
    let ack_before = device.receiver.cumulative_ack();

    device.handle_frame(
        &host_frame(&mut host, RECORD_STANDARD_RELEASE_ALL, &[]),
        2,
        &mut events,
    );

    assert!(events.is_empty());
    assert_eq!(device.receiver.cumulative_ack(), ack_before);
}

#[test]
fn retransmit_exhaustion_starts_the_new_device_session_with_hello() {
    let mut device = DeviceLink::new(2, fallback_state());

    // Never acknowledge the boot HELLO. Exhausting its retransmit budget
    // must still produce a peer-authenticating HELLO as sequence 1 of the
    // replacement session, rather than an unacknowledgeable LINK_RESET.
    let first = device.next_frame(0).unwrap();
    let first_session = first.header.session_id;
    for now_ms in (5..40).step_by(5) {
        let retransmit = device.next_frame(now_ms).unwrap();
        assert_eq!(retransmit.header.session_id, first_session);
    }
    let restarted = device.next_frame(40).unwrap();
    assert_ne!(restarted.header.session_id, first_session);
    assert_eq!(restarted.header.tx_sequence, 1);
    let record = RecordIter::new(restarted.payload(), restarted.header.record_count)
        .next()
        .unwrap()
        .unwrap();
    assert_eq!(record.record_type, RECORD_HELLO);
}

#[test]
fn latest_usb_state_is_retried_after_sender_window_reopens() {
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
    let mut events = Vec::<_, 1>::new();
    device.handle_frame(&host_frame(&mut host, RECORD_HELLO, &hello), 0, &mut events);
    let _ = device.next_frame(1);

    let output = StandardOutputReport::new(1, &[0x02]).unwrap();
    assert!(device.queue_standard_output(output, 2));
    let _ = device.next_frame(2);
    assert!(device.queue_standard_output(output, 3));
    let _ = device.next_frame(3);
    assert_eq!(device.sender.pending_len(), LINK_TX_WINDOW);

    let configured = UsbState {
        configured: true,
        ..fallback_state()
    };
    device.update_usb_state(configured, 4);
    assert!(device.queued_frame.is_none());

    let mut heartbeat = host_frame(&mut host, RECORD_HEARTBEAT, &[]);
    heartbeat.set_ack(Some(2), 4);
    device.handle_frame(&heartbeat, 5, &mut events);
    let frame = device.next_frame(5).unwrap();
    let record = RecordIter::new(frame.payload(), frame.header.record_count)
        .next()
        .unwrap()
        .unwrap();
    assert_eq!(record.record_type, RECORD_USB_STATE);
    assert_eq!(UsbState::decode(record.data), Ok(configured));
}
