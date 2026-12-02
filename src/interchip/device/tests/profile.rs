use super::*;

#[test]
fn profile_records_preserve_chunk_offsets_and_payloads() {
    let mut device = link_after_startup_with_storage(2, fallback_state(), 0x1122_3344);
    let mut host = ReliableSender::new(1);
    let hello = Hello {
        role: InterchipRole::Host,
        protocol_version: LINK_PROTOCOL_VERSION,
        firmware_major: 0,
        firmware_minor: 2,
        capabilities: CAPABILITY_DYNAMIC_PROFILE,
        active_profile_hash: 0,
    }
    .encode();
    let mut events = Vec::<_, 4>::new();
    device.handle_frame(&host_frame(&mut host, RECORD_HELLO, &hello), 0, &mut events);

    let chunk = ProfileChunk {
        transfer_id: 9,
        offset: 96,
        data: &[1, 2, 3, 4],
    };
    let mut encoded = [0; 104];
    let length = chunk.encode(&mut encoded).unwrap();
    device.handle_frame(
        &host_frame(&mut host, RECORD_PROFILE_CHUNK, &encoded[..length]),
        1,
        &mut events,
    );

    let received = events
        .iter()
        .find_map(|event| match event {
            DeviceLinkEvent::ProfileChunk(chunk) => Some(chunk.as_borrowed()),
            _ => None,
        })
        .unwrap();
    assert_eq!(received, chunk);
}

#[test]
fn host_session_changes_are_observable_for_external_transfer_state() {
    let mut device = link_after_startup_with_storage(2, fallback_state(), 0);
    let mut host = ReliableSender::new(1);
    let hello = Hello {
        role: InterchipRole::Host,
        protocol_version: LINK_PROTOCOL_VERSION,
        firmware_major: 0,
        firmware_minor: 2,
        capabilities: CAPABILITY_DYNAMIC_PROFILE,
        active_profile_hash: 0,
    }
    .encode();
    let mut events = Vec::<_, 1>::new();
    device.handle_frame(&host_frame(&mut host, RECORD_HELLO, &hello), 0, &mut events);
    assert_eq!(device.host_session(), Some(host.session_id()));

    host.reset_session(2);
    device.handle_frame(&host_frame(&mut host, RECORD_HELLO, &hello), 1, &mut events);
    assert_eq!(device.host_session(), Some(host.session_id()));
}

#[test]
fn activation_is_delivered_only_after_a_compatible_hello() {
    let mut device = link_after_startup_with_storage(2, fallback_state(), 0);
    let mut host = ReliableSender::new(1);
    let activate = ActivateProfile {
        operation_id: 12,
        profile_hash: 0x1122_3344,
    };
    let mut events = Vec::<_, 2>::new();
    device.handle_frame(
        &host_frame(&mut host, RECORD_ACTIVATE_PROFILE, &activate.encode()),
        0,
        &mut events,
    );
    assert!(events.is_empty());

    let hello = Hello {
        role: InterchipRole::Host,
        protocol_version: LINK_PROTOCOL_VERSION,
        firmware_major: 0,
        firmware_minor: 2,
        capabilities: CAPABILITY_DYNAMIC_PROFILE,
        active_profile_hash: 0,
    }
    .encode();
    // The unacknowledged pre-HELLO record remains sender-pending. A real
    // Host link starts a fresh session before its handshake.
    host.reset_session(1);
    device.handle_frame(&host_frame(&mut host, RECORD_HELLO, &hello), 1, &mut events);
    device.handle_frame(
        &host_frame(&mut host, RECORD_ACTIVATE_PROFILE, &activate.encode()),
        2,
        &mut events,
    );
    assert_eq!(
        events.as_slice(),
        &[DeviceLinkEvent::ActivateProfile(activate)]
    );
}
