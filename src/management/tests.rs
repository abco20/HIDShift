use super::*;
use crate::ids::{BondGeneration, HostId};
use crate::input_profile::InputProfileId;
use crate::output_target::{OutputTarget, OutputTargetAvailability};
use crate::settings::{SettingId, SettingTarget};

#[test]
fn device_update_request_requires_one_valid_mode_byte() {
    use crate::interchip::DeviceUpdateMode;
    for mode in [DeviceUpdateMode::UsbJtag, DeviceUpdateMode::ForceDownload] {
        let request = ManagementRequest {
            request_id: 42,
            command: ManagementCommand::EnterDeviceUpdateMode(mode),
        };
        let mut bytes = request.encode();
        assert_eq!(bytes[2..5], [0x16, 1, mode as u8]);
        assert_eq!(ManagementRequest::decode(&bytes), Ok(request));
        bytes[4] = 0xff;
        assert!(ManagementRequest::decode(&bytes).is_err());
        bytes[3] = 0;
        assert!(ManagementRequest::decode(&bytes).is_err());
    }
}

#[test]
fn protocol_stays_at_initial_version_during_early_development() {
    assert_eq!(MANAGEMENT_PROTOCOL_VERSION, 1);
}

#[test]
fn retired_host_selection_and_setting_ids_are_rejected() {
    let mut request = ManagementRequest {
        request_id: 1,
        command: ManagementCommand::GetStatus,
    }
    .encode();
    request[2..5].copy_from_slice(&[0x02, 1, 2]);
    assert_eq!(
        ManagementRequest::decode(&request),
        Err(ManagementProtocolError::UnknownCommand)
    );
    assert_eq!(SettingId::from_u16(4), None);
    assert_eq!(SettingId::from_u16(44), None);
}

#[test]
fn every_request_round_trips_in_one_att_packet() {
    let name = ManagementHostName::from_ascii("Work laptop").unwrap();
    for command in [
        ManagementCommand::GetStatus,
        ManagementCommand::SelectOutputTarget(ManagementOutputTarget::Ble(HostId(2))),
        ManagementCommand::SelectOutputTarget(ManagementOutputTarget::Wired),
        ManagementCommand::StartPairing(HostId(3)),
        ManagementCommand::ForgetHost(HostId(4)),
        ManagementCommand::DisconnectHost(HostId(3)),
        ManagementCommand::ConnectHost(HostId(4)),
        ManagementCommand::GetHostInfo(HostId(1)),
        ManagementCommand::SetHostName {
            host_id: HostId(2),
            name,
        },
        ManagementCommand::CancelPairing,
        ManagementCommand::GetUsbDevice {
            index: 1,
            name_offset: 5,
        },
        ManagementCommand::GetDiagnostics,
        ManagementCommand::GetHostTiming(HostId(4)),
        ManagementCommand::GetClientSession,
        ManagementCommand::GetHistory { index: 3 },
        ManagementCommand::GetSchema,
        ManagementCommand::GetSetting {
            id: SettingId::AutoReconnect,
            target: SettingTarget::Global,
        },
        ManagementCommand::GetSettingsBatch {
            target: SettingTarget::Input(InputProfileId::new(2).unwrap()),
            start_index: 10,
        },
        ManagementCommand::SetSetting {
            expected_generation: None,
            id: SettingId::MouseSensitivityPercent,
            target: SettingTarget::Input(InputProfileId::new(2).unwrap()),
            value: 175,
        },
        ManagementCommand::SetSetting {
            expected_generation: None,
            id: SettingId::DestinationKeyboardLayout,
            target: SettingTarget::Destination(OutputTarget::Ble(HostId(2))),
            value: 1,
        },
    ] {
        let request = ManagementRequest {
            request_id: 7,
            command,
        };
        assert_eq!(ManagementRequest::decode(&request.encode()), Ok(request));
    }
    assert_eq!(MANAGEMENT_REQUEST_LEN, 20);
    assert_eq!(MANAGEMENT_RESPONSE_LEN, 20);
}

#[test]
fn settings_batch_wire_layout_and_invalid_arguments() {
    let target = SettingTarget::Destination(OutputTarget::Ble(HostId(4)));
    let request = ManagementRequest {
        request_id: 42,
        command: ManagementCommand::GetSettingsBatch {
            target,
            start_index: 0,
        },
    };
    let mut request_bytes = request.encode();
    assert_eq!(request_bytes[..7], [1, 42, 0x17, 3, 2, 4, 0]);
    request_bytes[5] = 9;
    assert_eq!(
        ManagementRequest::decode(&request_bytes),
        Err(ManagementProtocolError::InvalidArgument)
    );

    let batch = ManagementSettingsBatch::from_values(target, 0, |id| {
        Some(match id {
            SettingId::DestinationPlatform => 3,
            SettingId::DestinationKeyboardLayout => 2,
            SettingId::DestinationModifierPreset => 1,
            SettingId::DestinationRemapFromUsage => 0xab,
            SettingId::DestinationRemapToUsage => 0xcd,
            SettingId::DestinationConsumerFromUsage => 0xbeef,
            _ => 0,
        })
    })
    .unwrap();
    assert_eq!(batch.next_index(), Some(10));
    let response = ManagementResponse {
        request_id: 42,
        result: ManagementResult::Ok,
        payload: ManagementResponsePayload::SettingsBatch(batch),
    };
    let mut bytes = response.encode();
    assert_eq!(
        bytes[..12],
        [1, 42, 0, 12, 15, 0x24, 0, 0x7b, 0xb5, 0xf9, 0xdd, 0x17]
    );
    assert_eq!(ManagementResponse::decode(&bytes), Ok(response));
    bytes[6] = 20;
    assert_eq!(
        ManagementResponse::decode(&bytes),
        Err(ManagementProtocolError::InvalidArgument)
    );
    bytes[6] = 0;
    bytes[5] = 0x29;
    assert_eq!(
        ManagementResponse::decode(&bytes),
        Err(ManagementProtocolError::InvalidArgument)
    );
}

#[test]
fn settings_batch_preserves_all_value_bits_without_growing_messages() {
    use crate::settings::SETTING_DESCRIPTORS;

    for target in [
        SettingTarget::Global,
        SettingTarget::Input(InputProfileId::new(8).unwrap()),
        SettingTarget::Destination(OutputTarget::Wired),
        SettingTarget::Destination(OutputTarget::Ble(HostId(1))),
    ] {
        let max_value = |id: SettingId| (1 << id.batch_bits()) - 1;
        let mut next_index = Some(0);
        let mut settings = Vec::new();
        while let Some(start_index) = next_index {
            let page =
                ManagementSettingsBatch::from_values(target, start_index, |id| Some(max_value(id)))
                    .unwrap();
            settings.extend(page.settings().map(|item| (item.id, item.value)));
            next_index = page.next_index();
        }
        let expected: Vec<_> = SETTING_DESCRIPTORS
            .iter()
            .filter(|descriptor| descriptor.applies_to(target))
            .map(|descriptor| {
                let max = max_value(descriptor.id);
                assert!((0..=max).contains(&descriptor.min));
                assert!((0..=max).contains(&descriptor.max));
                (descriptor.id, max)
            })
            .collect();
        assert_eq!(settings, expected);
    }
    assert!(core::mem::size_of::<ManagementCommand>() <= 16);
    assert!(core::mem::size_of::<ManagementResponse>() <= 56);
}

#[test]
fn companion_event_and_client_session_round_trip() {
    for sequence in [0, 1, u16::MAX] {
        let event = ManagementEvent::StatusChanged { sequence };
        assert_eq!(ManagementEvent::decode(&event.encode()), Ok(event));
    }
    let response = ManagementResponse {
        request_id: 3,
        result: ManagementResult::Ok,
        payload: ManagementResponsePayload::ClientSession(ManagementClientSession {
            device_id: [1, 2, 3, 4, 5, 6],
            bond_generation: BondGeneration::new(0x123456),
            host_id: Some(HostId(2)),
        }),
    };
    assert_eq!(ManagementResponse::decode(&response.encode()), Ok(response));
    assert_eq!(MANAGEMENT_EVENT_LEN, 4);
}

#[test]
fn status_response_round_trips_usb_and_host_state() {
    let mut status = ManagementStatus::empty(8);
    status.active_host = Some(HostId(8));
    status.usb = ManagementUsbStatus {
        device_count: 2,
        interface_count: 3,
        keyboard_count: 1,
    };
    status.hosts[7] = ManagementHostStatus {
        known: true,
        connected: true,
        encrypted: true,
        bonded: true,
        reconnect_paused: true,
    };
    let response = ManagementResponse {
        request_id: 9,
        result: ManagementResult::Ok,
        payload: ManagementResponsePayload::Status(status),
    };
    let bytes = response.encode();
    assert_eq!(bytes[18], 0x1f);
    assert_eq!(ManagementResponse::decode(&bytes), Ok(response));
}

#[test]
fn output_target_commands_and_status_round_trip() {
    for command in [
        ManagementCommand::SelectOutputTarget(ManagementOutputTarget::Wired),
        ManagementCommand::SelectOutputTarget(ManagementOutputTarget::Ble(HostId(4))),
        ManagementCommand::GetOutputTargetStatus,
        ManagementCommand::GetMirrorCandidate(crate::output_target::MirrorCandidateId(3)),
        ManagementCommand::SetMirrorTarget(crate::output_target::MirrorCandidateId(0)),
        ManagementCommand::ClearMirrorTarget,
        ManagementCommand::SetWiredHostLink {
            expected_generation: None,
            ble_host: Some(HostId(1)),
        },
        ManagementCommand::SetWiredHostLink {
            expected_generation: None,
            ble_host: None,
        },
    ] {
        let request = ManagementRequest {
            request_id: 19,
            command,
        };
        assert_eq!(ManagementRequest::decode(&request.encode()), Ok(request));
    }

    for ready_ble_mask in 0..=u8::MAX {
        let status = ManagementOutputTargetStatus {
            selected: ManagementOutputTarget::Wired,
            active: Some(ManagementOutputTarget::Wired),
            availability: OutputTargetAvailability::Ready,
            wired_ready: true,
            ready_ble_mask,
            effective_presentation: ManagementUsbPresentationKind::Fallback,
            mirror_configured: false,
            operation_id: 0x1234_5678,
        };
        let response = ManagementResponse {
            request_id: 19,
            result: ManagementResult::Ok,
            payload: ManagementResponsePayload::OutputTargetStatus(status),
        };
        let bytes = response.encode();
        assert_eq!(bytes[11], ready_ble_mask);
        assert_eq!(ManagementResponse::decode(&bytes), Ok(response));
    }

    let candidate = ManagementMirrorCandidate {
        candidate: crate::output_target::MirrorCandidateId(3),
        flags: 0b1111,
        source_device: Some(7),
        vendor_id: 0x046d,
        product_id: 0xc547,
        profile_hash: 0x1234_5678,
        descriptor_hash: 0x8765_4321,
    };
    let response = ManagementResponse {
        request_id: 20,
        result: ManagementResult::Ok,
        payload: ManagementResponsePayload::MirrorCandidate(candidate),
    };
    assert_eq!(ManagementResponse::decode(&response.encode()), Ok(response));
    assert!(candidate.selected());
    assert!(candidate.active());
    assert!(candidate.synthetic());

    let mut invalid = ManagementRequest {
        request_id: 1,
        command: ManagementCommand::SelectOutputTarget(ManagementOutputTarget::Wired),
    }
    .encode();
    invalid[5] = 1;
    assert_eq!(
        ManagementRequest::decode(&invalid),
        Err(ManagementProtocolError::InvalidArgument)
    );
}

#[test]
fn host_info_response_round_trips_name() {
    let response = ManagementResponse {
        request_id: 3,
        result: ManagementResult::Ok,
        payload: ManagementResponsePayload::HostInfo(ManagementHostInfo {
            host_id: HostId(3),
            status: ManagementHostStatus::empty(),
            name: ManagementHostName::from_ascii("Gaming PC").unwrap(),
            name_source: 2,
        }),
    };
    assert_eq!(ManagementResponse::decode(&response.encode()), Ok(response));
}

#[test]
fn malformed_lengths_versions_and_names_are_rejected() {
    assert_eq!(
        ManagementRequest::decode(&[0; 19]),
        Err(ManagementProtocolError::InvalidLength)
    );
    let mut request = ManagementRequest {
        request_id: 1,
        command: ManagementCommand::GetStatus,
    }
    .encode();
    request[0] = MANAGEMENT_PROTOCOL_VERSION.wrapping_add(1);
    assert_eq!(
        ManagementRequest::decode(&request),
        Err(ManagementProtocolError::UnsupportedVersion)
    );
    assert!(ManagementHostName::from_ascii("name that is too long").is_err());
    assert!(ManagementHostName::from_ascii("bad\nname").is_err());
}

#[test]
fn extended_payloads_round_trip_in_default_att_packet() {
    let payloads = [
        ManagementResponsePayload::UsbDevice(ManagementUsbDevice {
            index: 1,
            device_id: 7,
            flags: 3,
            vendor_id: 0x1234,
            product_id: 0xabcd,
            input_profile_id: InputProfileId::new(2).unwrap(),
            name_len: 8,
            name_offset: 5,
            name_chunk_len: 3,
            name_chunk: *b"KBD\0",
        }),
        ManagementResponsePayload::Diagnostics(ManagementDiagnostics {
            uptime_seconds: 123,
            reset_reason: 15,
            brownout_count: 1,
            ble_disconnect_count: 2,
            ble_notify_failure_count: 3,
            usb_error_count: 4,
            flash_write_count: 5,
            flash_failure_count: 6,
        }),
        ManagementResponsePayload::History(ManagementHistoryEvent {
            kind: 2,
            sequence: 9,
            timestamp_seconds: 50,
            subject: 3,
            detail: 0x13,
            vendor_id: 0x1111,
            product_id: 0x2222,
        }),
        ManagementResponsePayload::Schema(ManagementSchema {
            version: 1,
            setting_count: 15,
            history_capacity: 16,
            usb_capacity: 8,
            hash: 0x12345678,
            firmware_major: 0,
            firmware_minor: 1,
            firmware_patch: 0,
            capabilities: MANAGEMENT_CAPABILITY_COMPANION_EVENTS,
        }),
        ManagementResponsePayload::Setting(ManagementSetting {
            id: SettingId::AutoReconnect,
            target: SettingTarget::Global,
            value: 1,
        }),
        ManagementResponsePayload::HostTiming(ManagementHostTiming {
            host_id: HostId(2),
            last_connected_seconds: 11,
            last_disconnected_seconds: 22,
            last_disconnect_reason: 0x13,
        }),
    ];
    for payload in payloads {
        let response = ManagementResponse {
            request_id: 42,
            result: ManagementResult::Ok,
            payload,
        };
        assert_eq!(ManagementResponse::decode(&response.encode()), Ok(response));
    }
}

#[test]
fn guarded_computer_commands_and_bond_state_fit_one_att_packet() {
    let generation = BondGeneration::new(0x123456).unwrap();
    let host_id = HostId(8);
    for command in [
        ManagementCommand::GetBondState,
        ManagementCommand::GetUpperBondState,
        ManagementCommand::StartPairing(HostId(8)),
        ManagementCommand::SetWiredHostLink {
            ble_host: Some(host_id),
            expected_generation: Some(generation),
        },
        ManagementCommand::SetBondHostName(crate::management::ManagementBondHostName::new(
            generation,
            ManagementHostName::from_ascii("0123456789ab").unwrap(),
        )),
        ManagementCommand::SetSetting {
            id: SettingId::DestinationPlatform,
            target: SettingTarget::Destination(OutputTarget::Ble(host_id)),
            value: 3,
            expected_generation: Some(generation),
        },
    ] {
        let request = ManagementRequest {
            request_id: 7,
            command,
        };
        assert_eq!(ManagementRequest::decode(&request.encode()), Ok(request));
    }
    let response = ManagementResponse {
        request_id: 7,
        result: ManagementResult::Ok,
        payload: ManagementResponsePayload::BondState(ManagementBondState {
            generations: [None, None, None, Some(generation), None, None, None, None],
            wired_host: Some(host_id),
        }),
    };
    assert_eq!(ManagementResponse::decode(&response.encode()), Ok(response));
}

#[test]
fn guarded_wire_forms_reject_zero_generation_and_bad_name_padding() {
    let generation = BondGeneration::new(1).unwrap();
    let command = ManagementCommand::SetBondHostName(ManagementBondHostName::new(
        generation,
        ManagementHostName::from_ascii("PC").unwrap(),
    ));
    let request = ManagementRequest {
        request_id: 3,
        command,
    };
    let mut bytes = request.encode();
    bytes[4] = 0;
    assert_eq!(
        ManagementRequest::decode(&bytes),
        Err(ManagementProtocolError::InvalidArgument)
    );
    bytes[4] = 1;
    bytes[10] = b'X';
    assert_eq!(
        ManagementRequest::decode(&bytes),
        Err(ManagementProtocolError::InvalidArgument)
    );
}
