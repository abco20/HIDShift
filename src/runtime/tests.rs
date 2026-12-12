mod routing;

use super::*;
use crate::ble::connection::{BleConnectionSlots, BlePeerIdentity};
use crate::ble::reconnect::{
    BleAdvertisingMode, BleListCapacity, BlePeerAdmission, BleReconnectPolicy,
};
use crate::ble::{BleHidAttribute, BleHostAdapterEvent};
use crate::bridge::NotifyReason;
use crate::ids::InterfaceId;
use crate::input::{KeyUsage, KeyboardFrame, KeyboardLedState, ModifierState};
use crate::management::{
    ManagementCommand, ManagementHostInfo, ManagementHostName, ManagementHostStatus,
    ManagementResponse, ManagementResponsePayload, ManagementResult, ManagementSetting,
    ManagementStatus, ManagementUsbStatus,
};
use crate::management::{ManagementOutputTarget, ManagementUsbPresentationKind};
use crate::output_target::StoredMirrorTarget;
use crate::reports::{BleHidReport, BleKeyboard6KroReport, ReportKind};
use crate::settings::{SettingId, SettingTarget};
use crate::storage::{
    FixedName, StoragePersistPriority, StoragePersistence, StorageTaskAction, StorageTaskPolicy,
    StoredAddressKind, StoredBond, StoredHostProfile, StoredSecurityLevel, decode_storage_image,
    encode_storage_image,
};
use crate::usb_hid::output::KeyboardLedOutputReport;

fn management_request(command: ManagementCommand, request_id: u8) -> RuntimeInput<'static> {
    RuntimeInput::ManagementRequest {
        destination: ManagementDestination::WiredHid,
        request: ManagementRequest {
            request_id,
            command,
        },
        now_ms: 1_000,
    }
}

fn management_response(commands: &[RuntimeCommand]) -> ManagementResponse {
    commands
        .iter()
        .find_map(|command| match command {
            RuntimeCommand::ManagementResponse { response, .. } => Some(*response),
            _ => None,
        })
        .expect("management response")
}

fn management_status(commands: &[RuntimeCommand]) -> ManagementStatus {
    match management_response(commands).payload {
        ManagementResponsePayload::Status(status) => status,
        payload => panic!("expected management status, got {payload:?}"),
    }
}

#[test]
fn management_status_reports_all_slots_and_live_state() {
    let mut runtime = BridgeRuntime::<4, 1>::new(0);
    let mut commands = heapless::Vec::<RuntimeCommand, 12>::new();
    runtime
        .handle_event::<12, 12>(
            BridgeEvent::HostConnected { host_id: HostId(2) },
            &mut commands,
        )
        .unwrap();
    runtime
        .handle_event::<12, 12>(
            BridgeEvent::HostSecurityChanged {
                host_id: HostId(2),
                encrypted: true,
                bonded: true,
                bond: None,
            },
            &mut commands,
        )
        .unwrap();
    runtime
        .handle_input::<12, 12, 2>(
            management_request(ManagementCommand::GetStatus, 7),
            &mut commands,
        )
        .unwrap();

    let response = management_response(&commands);
    assert_eq!(response.request_id, 7);
    assert_eq!(response.result, ManagementResult::Ok);
    let status = match response.payload {
        ManagementResponsePayload::Status(status) => status,
        _ => panic!("expected status"),
    };
    assert_eq!(status.host_count, 4);
    assert_eq!(
        status.storage_health,
        crate::storage::StorageHealth::Persistent
    );
    assert_eq!(
        status.hosts[1],
        ManagementHostStatus {
            known: true,
            connected: true,
            encrypted: true,
            bonded: true,
            reconnect_paused: false,
        }
    );
}

#[test]
fn manual_disconnect_and_connect_restore_reconnect_policy_and_cycling_after_reboot() {
    let mut storage = StorageState::new(3);
    let hosts = [HostId(1), HostId(2), HostId(3)];
    let tablet = hosts[0];
    let peer = BlePeerIdentity {
        peer_address: [1, 2, 3, 4, 5, 6],
        peer_address_kind: StoredAddressKind::Public,
        peer_irk: None,
    };
    storage.last_active_host = Some(tablet);
    for host_id in hosts {
        storage
            .push_host(StoredHostProfile {
                host_id,
                bonded: true,
                keyboard_cccd_enabled: true,
                mouse_cccd_enabled: true,
                consumer_cccd_enabled: true,
                bond: (host_id == tablet).then_some(StoredBond {
                    peer_address: peer.peer_address,
                    peer_address_kind: peer.peer_address_kind,
                    peer_irk: peer.peer_irk,
                    ltk: [1; 16],
                    is_bonded: true,
                    security_level: StoredSecurityLevel::Encrypted,
                }),
                ..StoredHostProfile::empty()
            })
            .unwrap();
    }
    let mut runtime = BridgeRuntime::<4, 1>::new(0);
    let mut commands = heapless::Vec::<RuntimeCommand, 16>::new();
    runtime
        .restore_storage_state(&storage, &mut commands)
        .unwrap();
    let connect_events = |host_id| {
        [
            BridgeEvent::HostConnected { host_id },
            BridgeEvent::HostSecurityChanged {
                host_id,
                encrypted: true,
                bonded: true,
                bond: None,
            },
        ]
    };
    for host_id in hosts {
        for event in connect_events(host_id) {
            runtime
                .handle_event::<16, 16>(event, &mut commands)
                .unwrap();
        }
    }
    assert_eq!(
        runtime.management_output_target_status().active,
        Some(ManagementOutputTarget::Ble(tablet))
    );

    runtime
        .handle_input::<16, 16, 2>(
            management_request(ManagementCommand::DisconnectHost(tablet), 1),
            &mut commands,
        )
        .unwrap();
    let mut ble = commands.iter().filter_map(|command| match command {
        RuntimeCommand::BleCommand(command) => Some(*command),
        _ => None,
    });
    for kind in [
        ReportKind::Keyboard,
        ReportKind::Mouse,
        ReportKind::Consumer,
    ] {
        assert!(
            matches!(ble.next(), Some(BleTaskCommand::Notify { host_id, report, reason: NotifyReason::TargetSwitchRelease }) if host_id == tablet && report.kind() == kind)
        );
    }
    assert_eq!(
        ble.next(),
        Some(BleTaskCommand::ActivateInput { host_id: hosts[1] })
    );
    assert_eq!(
        ble.next(),
        Some(BleTaskCommand::SetHostReconnectPaused {
            host_id: tablet,
            paused: true
        })
    );
    assert_eq!(ble.next(), None);
    assert_eq!(management_response(&commands).result, ManagementResult::Ok);
    let host = management_status(&commands).hosts[0];
    assert!(host.bonded && host.reconnect_paused && !host.connected);
    assert!(commands.contains(&RuntimeCommand::PersistStorage {
        priority: StoragePersistPriority::Critical
    }));
    assert_eq!(runtime.storage_generation(), 4);

    runtime
        .handle_input::<16, 16, 2>(
            management_request(ManagementCommand::DisconnectHost(tablet), 2),
            &mut commands,
        )
        .unwrap();
    assert_eq!(management_response(&commands).result, ManagementResult::Ok);
    assert!(
        !commands
            .iter()
            .any(|command| matches!(command, RuntimeCommand::BleCommand(_)))
    );
    assert_eq!(runtime.storage_generation(), 4);
    assert!(
        !commands
            .iter()
            .any(|command| matches!(command, RuntimeCommand::PersistStorage { .. }))
    );

    let saved_state = |runtime: &BridgeRuntime<4, 1>| {
        decode_storage_image(&encode_storage_image(&runtime.storage_state().unwrap()).unwrap())
            .unwrap()
    };
    let paused = saved_state(&runtime);
    assert_eq!(
        paused.hosts()[0],
        StoredHostProfile {
            reconnect_paused: true,
            ..storage.hosts()[0]
        }
    );
    let policy = BleReconnectPolicy::<4>::from_storage(Some(&paused));
    let slots = BleConnectionSlots::<4>::new();
    let capacity = BleListCapacity {
        accept: 4,
        resolving: 4,
    };
    let admission = policy.evaluate(paused.hosts(), &slots, None);
    assert_eq!(
        admission
            .advertising_plan(paused.hosts(), capacity, None)
            .mode,
        BleAdvertisingMode::Off
    );
    assert_eq!(
        policy
            .evaluate(paused.hosts(), &slots, Some(hosts[1]))
            .admit(paused.hosts(), peer),
        BlePeerAdmission::RejectBonded(&paused.hosts()[0])
    );

    runtime = BridgeRuntime::new(0);
    runtime
        .restore_storage_state(&paused, &mut commands)
        .unwrap();
    assert!(runtime.management_status().hosts[0].reconnect_paused);
    for event in hosts.into_iter().flat_map(connect_events) {
        runtime
            .handle_event::<16, 16>(event, &mut commands)
            .unwrap();
    }
    assert_eq!(
        runtime.management_output_target_status().ready_ble_mask,
        0b0110
    );
    let cycle = RuntimeInput::ButtonIntent {
        intent: ButtonIntent::NextConnectedTarget,
        now_ms: 2_000,
    };
    for host_id in [hosts[2], hosts[1], hosts[2]] {
        runtime
            .handle_input::<16, 16, 2>(cycle.clone(), &mut commands)
            .unwrap();
        assert_eq!(
            runtime.management_output_target_status().active,
            Some(ManagementOutputTarget::Ble(host_id))
        );
    }

    runtime
        .handle_input::<16, 16, 2>(
            management_request(ManagementCommand::ConnectHost(tablet), 3),
            &mut commands,
        )
        .unwrap();
    assert!(commands.contains(&RuntimeCommand::BleCommand(
        BleTaskCommand::SetHostReconnectPaused {
            host_id: tablet,
            paused: false
        }
    )));
    assert!(!management_status(&commands).hosts[0].reconnect_paused);
    assert!(commands.contains(&RuntimeCommand::PersistStorage {
        priority: StoragePersistPriority::Critical
    }));
    assert_eq!(
        runtime.management_output_target_status().active,
        Some(ManagementOutputTarget::Ble(hosts[2]))
    );
    let generation = runtime.storage_generation();
    runtime
        .handle_input::<16, 16, 2>(
            management_request(ManagementCommand::ConnectHost(tablet), 4),
            &mut commands,
        )
        .unwrap();
    assert_eq!(management_response(&commands).result, ManagementResult::Ok);
    assert_eq!(runtime.storage_generation(), generation);
    assert!(
        !commands
            .iter()
            .any(|command| matches!(command, RuntimeCommand::PersistStorage { .. }))
    );

    let resumed = saved_state(&runtime);
    assert_eq!(resumed.hosts()[0], storage.hosts()[0]);
    let policy = BleReconnectPolicy::<4>::from_storage(Some(&resumed));
    let admission = policy.evaluate(resumed.hosts(), &slots, None);
    assert_eq!(
        admission
            .advertising_plan(resumed.hosts(), capacity, None)
            .mode,
        BleAdvertisingMode::Filtered
    );
    assert_eq!(
        admission.admit(resumed.hosts(), peer),
        BlePeerAdmission::Reconnect(&resumed.hosts()[0])
    );

    runtime = BridgeRuntime::new(0);
    runtime
        .restore_storage_state(&resumed, &mut commands)
        .unwrap();
    assert!(!runtime.management_status().hosts[0].reconnect_paused);
    for event in hosts.into_iter().flat_map(connect_events) {
        runtime
            .handle_event::<16, 16>(event, &mut commands)
            .unwrap();
    }
    for host_id in [tablet, hosts[1], hosts[2], tablet] {
        runtime
            .handle_input::<16, 16, 2>(cycle.clone(), &mut commands)
            .unwrap();
        assert_eq!(
            runtime.management_output_target_status().active,
            Some(ManagementOutputTarget::Ble(host_id))
        );
        assert!(runtime.management_status().hosts[0].connected);
        assert!(!commands.iter().any(|command| matches!(
            command,
            RuntimeCommand::BleCommand(BleTaskCommand::SetHostReconnectPaused { .. })
        )));
    }
}

#[test]
fn pairing_and_forgetting_reset_persisted_reconnect_pause() {
    let host_id = HostId(1);
    let unbonded = HostId(2);
    let mut storage = StorageState::new(0);
    storage.global_settings.boot_target = host_id.0;
    for (host_id, bonded) in [(host_id, true), (unbonded, false)] {
        storage
            .push_host(StoredHostProfile {
                host_id,
                bonded,
                reconnect_paused: true,
                ..StoredHostProfile::empty()
            })
            .unwrap();
    }
    let mut runtime = BridgeRuntime::<4, 1>::new(0);
    let mut commands = heapless::Vec::<RuntimeCommand, 16>::new();
    runtime
        .restore_storage_state(&storage, &mut commands)
        .unwrap();
    assert!(runtime.management_status().hosts[0].reconnect_paused);
    assert!(runtime.management_status().hosts[1].reconnect_paused);
    assert_eq!(
        runtime.management_output_target_status().selected,
        ManagementOutputTarget::Wired
    );

    runtime
        .handle_input::<16, 16, 2>(
            management_request(ManagementCommand::ForgetHost(host_id), 1),
            &mut commands,
        )
        .unwrap();
    assert_eq!(management_response(&commands).result, ManagementResult::Ok);
    let persist = RuntimeCommand::PersistStorage {
        priority: StoragePersistPriority::Critical,
    };
    assert!(commands.contains(&persist));
    assert_eq!(
        runtime.management_status().hosts[0],
        ManagementHostStatus::empty()
    );
    assert_eq!(
        runtime.storage_state().unwrap().hosts(),
        &storage.hosts()[1..]
    );

    runtime
        .handle_input::<16, 16, 2>(
            management_request(ManagementCommand::StartPairing(unbonded), 2),
            &mut commands,
        )
        .unwrap();
    assert_eq!(management_response(&commands).result, ManagementResult::Ok);
    assert!(commands.contains(&persist));
    assert!(!runtime.storage_state().unwrap().hosts()[0].reconnect_paused);

    runtime
        .handle_event::<16, 16>(
            BridgeEvent::SetHostReconnectPaused {
                host_id: unbonded,
                paused: true,
            },
            &mut commands,
        )
        .unwrap();
    runtime
        .handle_event::<16, 16>(
            BridgeEvent::HostSecurityChanged {
                host_id: unbonded,
                encrypted: true,
                bonded: true,
                bond: None,
            },
            &mut commands,
        )
        .unwrap();
    assert!(commands.contains(&persist));
    assert!(!runtime.management_status().hosts[1].reconnect_paused);
    assert!(!runtime.storage_state().unwrap().hosts()[0].reconnect_paused);
}

#[test]
fn manual_host_commands_reject_invalid_and_unbonded_slots() {
    let mut runtime = BridgeRuntime::<4, 1>::new(0);
    let mut commands = heapless::Vec::<RuntimeCommand, 16>::new();
    runtime
        .handle_event::<16, 16>(
            BridgeEvent::HostConnected { host_id: HostId(1) },
            &mut commands,
        )
        .unwrap();
    for (host, expected) in [
        (HostId(0), ManagementResult::InvalidHost),
        (HostId(5), ManagementResult::InvalidHost),
        (HostId(1), ManagementResult::HostNotFound),
        (HostId(2), ManagementResult::HostNotFound),
    ] {
        for command in [
            ManagementCommand::DisconnectHost(host),
            ManagementCommand::ConnectHost(host),
        ] {
            runtime
                .handle_input::<16, 16, 2>(management_request(command, 1), &mut commands)
                .unwrap();
            assert_eq!(management_response(&commands).result, expected);
            assert_eq!(commands.len(), 1);
        }
    }
}

#[test]
fn ble_self_disconnect_replies_after_release_and_waits_for_linked_wired() {
    let host_id = HostId(1);
    let mut owner = crate::runtime::owner::DefaultRuntimeOwner::new(0);
    let wired_ready = || {
        RuntimeInput::DeviceUsbState(crate::interchip::UsbState {
            attached: true,
            configured: true,
            fallback_active: true,
            healthy: true,
            active_profile_hash: 0,
            error_code: 0,
        })
    };
    owner.process_input(wired_ready()).unwrap();
    for event in [
        BridgeEvent::HostConnected { host_id },
        BridgeEvent::HostSecurityChanged {
            host_id,
            encrypted: true,
            bonded: true,
            bond: None,
        },
        BridgeEvent::CccdChanged {
            host_id,
            report: ReportKind::Keyboard,
            enabled: true,
        },
        BridgeEvent::SelectOutputTarget {
            target: OutputTarget::Ble(host_id),
        },
    ] {
        owner
            .process_input(RuntimeInput::BridgeEvent(event))
            .unwrap();
    }
    owner
        .process_input(management_request(
            ManagementCommand::SetWiredHostLink {
                expected_generation: None,
                ble_host: Some(host_id),
            },
            1,
        ))
        .unwrap();
    assert_eq!(
        owner.runtime().management_output_target_status().active,
        Some(ManagementOutputTarget::Wired)
    );
    owner
        .process_input(RuntimeInput::BridgeEvent(
            BridgeEvent::WiredAvailabilityChanged {
                availability: OutputTargetAvailability::Unavailable,
            },
        ))
        .unwrap();
    assert_eq!(
        owner.runtime().management_output_target_status().active,
        Some(ManagementOutputTarget::Ble(host_id))
    );
    owner
        .process_input(RuntimeInput::StorageHealthChanged(
            crate::storage::StorageHealth::Unavailable,
        ))
        .unwrap();

    let disconnect = || RuntimeInput::ManagementRequest {
        destination: ManagementDestination::Ble(host_id),
        request: ManagementRequest {
            request_id: 2,
            command: ManagementCommand::DisconnectHost(host_id),
        },
        now_ms: 1_000,
    };
    owner.process_input(disconnect()).unwrap();
    assert!(matches!(
        owner.queues().ble.as_slice(),
        [BleTaskCommand::ManagementResponse {
            response: ManagementResponse {
                result: ManagementResult::Unavailable,
                ..
            },
            ..
        },]
    ));
    assert!(owner.pending_storage_snapshot().unwrap().is_none());
    assert!(!owner.runtime().management_status().hosts[0].reconnect_paused);
    owner
        .process_input(RuntimeInput::StorageHealthChanged(
            crate::storage::StorageHealth::Persistent,
        ))
        .unwrap();
    owner.process_input(disconnect()).unwrap();
    assert!(matches!(owner.queues().ble.as_slice(), [
        BleTaskCommand::Notify { report: BleHidReport::Keyboard(report), reason: NotifyReason::TargetSwitchRelease, .. },
        BleTaskCommand::ManagementResponse { response: ManagementResponse { result: ManagementResult::Ok, request_id: 2, .. }, .. },
        BleTaskCommand::SetHostReconnectPaused { paused: true, .. },
    ] if *report == BleKeyboard6KroReport::release()));
    let (snapshot, priority) = owner.pending_storage_snapshot().unwrap().unwrap();
    assert_eq!(priority, StoragePersistPriority::Critical);
    assert!(snapshot.hosts()[0].reconnect_paused);
    assert_eq!(
        owner.runtime().management_output_target_status().selected,
        ManagementOutputTarget::Wired
    );
    owner.process_input(wired_ready()).unwrap();
    assert_eq!(
        owner.runtime().management_output_target_status().active,
        Some(ManagementOutputTarget::Wired)
    );
}

#[test]
fn unavailable_storage_rejects_persistent_management_mutations() {
    let mut runtime = BridgeRuntime::<4, 1>::new(0);
    let profile = runtime
        .input_profiles
        .observe(InputIdentity::from_port_path(1, 2, &[1]), 0)
        .unwrap();
    let mut commands = heapless::Vec::<RuntimeCommand, 12>::new();
    runtime
        .handle_input::<12, 12, 2>(
            RuntimeInput::StorageHealthChanged(crate::storage::StorageHealth::Unavailable),
            &mut commands,
        )
        .unwrap();

    runtime
        .handle_input::<12, 12, 2>(
            management_request(
                ManagementCommand::SetSetting {
                    expected_generation: None,
                    id: SettingId::MouseSensitivityPercent,
                    target: SettingTarget::Input(profile),
                    value: 175,
                },
                1,
            ),
            &mut commands,
        )
        .unwrap();

    assert_eq!(
        management_response(&commands).result,
        ManagementResult::Unavailable
    );
    assert!(
        !commands
            .iter()
            .any(|command| matches!(command, RuntimeCommand::PersistStorage { .. }))
    );
    assert_eq!(
        runtime.setting_value(
            SettingId::MouseSensitivityPercent,
            SettingTarget::Input(profile)
        ),
        Some(100)
    );

    runtime
        .handle_input::<12, 12, 2>(
            management_request(ManagementCommand::GetStatus, 2),
            &mut commands,
        )
        .unwrap();
    assert_eq!(
        management_status(&commands).storage_health,
        crate::storage::StorageHealth::Unavailable
    );
}

#[test]
fn auto_reconnect_setting_updates_the_live_ble_task() {
    let mut runtime = BridgeRuntime::<4, 1>::new(0);
    let mut commands = heapless::Vec::<RuntimeCommand, 12>::new();
    let mut storage = StorageState::new(1);
    runtime
        .restore_storage_state(&storage, &mut commands)
        .unwrap();

    for enabled in [false, false, true] {
        let changed = storage.global_settings.auto_reconnect != enabled;
        runtime
            .handle_input::<12, 12, 2>(
                management_request(
                    ManagementCommand::SetSetting {
                        expected_generation: None,
                        id: SettingId::AutoReconnect,
                        target: SettingTarget::Global,
                        value: i32::from(enabled),
                    },
                    1,
                ),
                &mut commands,
            )
            .unwrap();
        assert_eq!(management_response(&commands).result, ManagementResult::Ok);
        assert_eq!(
            commands.contains(&RuntimeCommand::BleCommand(
                BleTaskCommand::SetAutoReconnect { enabled }
            )),
            changed
        );
        storage.global_settings.auto_reconnect = enabled;
    }
}

#[test]
fn degraded_storage_rejects_new_mutations_until_retry_recovers() {
    let mut runtime = BridgeRuntime::<4, 1>::new(0);
    let mut commands = heapless::Vec::<RuntimeCommand, 12>::new();
    runtime
        .handle_input::<12, 12, 2>(
            RuntimeInput::StorageHealthChanged(crate::storage::StorageHealth::Degraded),
            &mut commands,
        )
        .unwrap();

    runtime
        .handle_input::<12, 12, 2>(
            management_request(
                ManagementCommand::SetSetting {
                    expected_generation: None,
                    id: SettingId::AutoReconnect,
                    target: SettingTarget::Global,
                    value: 0,
                },
                1,
            ),
            &mut commands,
        )
        .unwrap();

    assert_eq!(
        management_response(&commands).result,
        ManagementResult::Unavailable
    );
    assert_eq!(
        runtime.storage_health(),
        crate::storage::StorageHealth::Degraded
    );
    assert_eq!(
        runtime.setting_value(SettingId::AutoReconnect, SettingTarget::Global),
        Some(1)
    );
}

#[test]
fn restoring_storage_does_not_invent_flash_write_count() {
    let mut runtime = BridgeRuntime::<4, 1>::new(0);
    let mut commands = heapless::Vec::<RuntimeCommand, 4>::new();
    runtime
        .restore_storage_state(&StorageState::new(77), &mut commands)
        .unwrap();

    assert_eq!(runtime.diagnostics_state.diagnostics.flash_write_count, 0);
}

#[test]
fn transport_metrics_keep_ble_lanes_and_actual_channels_distinct() {
    let mut runtime = BridgeRuntime::<4, 1>::new(0);
    runtime.observe_transport_metrics(RuntimeTransportMetrics {
        runtime_input_depth: 1,
        ble_control_depth: 2,
        ble_notify_depth: 3,
        usb_depth: 4,
        storage_depth: 5,
        status_depth: 6,
        mouse: crate::ble::notify_queue::MouseAccumulatorStats {
            reports_coalesced: 7,
            movement_saturated: 8,
        },
        status_updates_dropped: 9,
    });

    assert_eq!(
        runtime
            .diagnostics_state
            .counters
            .runtime_input_queue_high_watermark,
        1
    );
    assert_eq!(
        runtime
            .diagnostics_state
            .counters
            .ble_control_queue_high_watermark,
        2
    );
    assert_eq!(
        runtime
            .diagnostics_state
            .counters
            .ble_notify_queue_high_watermark,
        3
    );
    assert_eq!(
        runtime
            .diagnostics_state
            .counters
            .usb_command_queue_high_watermark,
        4
    );
    assert_eq!(
        runtime
            .diagnostics_state
            .counters
            .storage_queue_high_watermark,
        5
    );
    assert_eq!(
        runtime
            .diagnostics_state
            .counters
            .status_queue_high_watermark,
        6
    );
    assert_eq!(
        runtime.diagnostics_state.counters.mouse_reports_coalesced,
        7
    );
    assert_eq!(
        runtime.diagnostics_state.counters.mouse_movement_saturated,
        8
    );
    assert_eq!(runtime.diagnostics_state.counters.status_updates_dropped, 9);
}

#[test]
fn management_generated_settings_validate_persist_and_restore() {
    let mut runtime = BridgeRuntime::<4, 1>::new(0);
    let mut commands = heapless::Vec::<RuntimeCommand, 12>::new();
    let profile = runtime
        .input_profiles
        .observe(InputIdentity::from_port_path(1, 2, &[1]), 0)
        .unwrap();
    let target = SettingTarget::Input(profile);
    runtime
        .handle_input::<12, 12, 2>(
            management_request(
                ManagementCommand::SetSetting {
                    expected_generation: None,
                    id: SettingId::MouseSensitivityPercent,
                    target,
                    value: 175,
                },
                1,
            ),
            &mut commands,
        )
        .unwrap();
    assert!(matches!(
        management_response(&commands).payload,
        ManagementResponsePayload::Setting(ManagementSetting { value: 175, .. })
    ));
    assert!(
        commands
            .iter()
            .any(|command| matches!(command, RuntimeCommand::PersistStorage { .. }))
    );
    let snapshot = runtime.storage_state().unwrap();
    assert_eq!(
        snapshot
            .input_profiles
            .get(profile)
            .unwrap()
            .settings
            .mouse_sensitivity_percent,
        175
    );

    runtime
        .handle_input::<12, 12, 2>(
            management_request(
                ManagementCommand::SetSetting {
                    expected_generation: None,
                    id: SettingId::MouseSensitivityPercent,
                    target,
                    value: 401,
                },
                2,
            ),
            &mut commands,
        )
        .unwrap();
    assert_eq!(
        management_response(&commands).result,
        ManagementResult::InvalidSetting
    );

    let mut restored = BridgeRuntime::<4, 1>::new(0);
    restored
        .restore_storage_state(&snapshot, &mut commands)
        .unwrap();
    restored
        .handle_input::<12, 12, 2>(
            management_request(
                ManagementCommand::GetSetting {
                    id: SettingId::MouseSensitivityPercent,
                    target,
                },
                3,
            ),
            &mut commands,
        )
        .unwrap();
    assert!(matches!(
        management_response(&commands).payload,
        ManagementResponsePayload::Setting(ManagementSetting { value: 175, .. })
    ));
}

#[test]
fn settings_batches_match_individual_reads_in_at_most_two_pages() {
    let mut runtime = BridgeRuntime::<4, 1>::new(0);
    let mut commands = heapless::Vec::<RuntimeCommand, 12>::new();
    let profile = runtime
        .input_profiles
        .observe(InputIdentity::from_port_path(1, 2, &[1]), 0)
        .unwrap();
    runtime
        .handle_event::<12, 12>(
            BridgeEvent::HostConnected { host_id: HostId(2) },
            &mut commands,
        )
        .unwrap();
    // Flash can contain legacy values outside the writable settings range.
    runtime.global_settings.log_level = 4;
    runtime.wired_mapping.consumer_remaps[0].from.0 = u16::MAX;
    let mut request = |command| {
        runtime
            .handle_input::<12, 12, 2>(management_request(command, 42), &mut commands)
            .unwrap();
        assert_eq!(commands.len(), 1);
        let response = management_response(&commands);
        ManagementResponse::decode(&response.encode()).unwrap()
    };
    for (target, page_count) in [
        (SettingTarget::Global, 1),
        (SettingTarget::Input(profile), 2),
        (SettingTarget::Destination(OutputTarget::Wired), 2),
        (SettingTarget::Destination(OutputTarget::Ble(HostId(2))), 2),
    ] {
        let mut descriptors = crate::settings::SETTING_DESCRIPTORS
            .iter()
            .filter(|descriptor| descriptor.applies_to(target));
        let mut next_index = Some(0);
        for _ in 0..page_count {
            let start_index = next_index.unwrap();
            let response = request(ManagementCommand::GetSettingsBatch {
                target,
                start_index,
            });
            assert_eq!(response.result, ManagementResult::Ok);
            let ManagementResponsePayload::SettingsBatch(batch) = response.payload else {
                panic!("expected settings batch");
            };
            assert_eq!(batch.target(), target);
            assert_eq!(batch.start_index(), start_index);
            for setting in batch.settings() {
                assert_eq!(setting.id, descriptors.next().unwrap().id);
                assert_eq!(
                    request(ManagementCommand::GetSetting {
                        id: setting.id,
                        target
                    })
                    .payload,
                    ManagementResponsePayload::Setting(setting)
                );
            }
            next_index = batch.next_index();
        }
        assert_eq!(next_index, None);
        assert_eq!(descriptors.next(), None);
    }
    for (target, start_index) in [
        (SettingTarget::Global, 8),
        (
            SettingTarget::Input(crate::input_profile::InputProfileId::new(8).unwrap()),
            0,
        ),
        (SettingTarget::Destination(OutputTarget::Ble(HostId(1))), 0),
        (SettingTarget::Destination(OutputTarget::Ble(HostId(0))), 0),
    ] {
        let response = request(ManagementCommand::GetSettingsBatch {
            target,
            start_index,
        });
        assert_eq!(response.result, ManagementResult::InvalidSetting);
        assert_eq!(response.payload, ManagementResponsePayload::None);
    }
}

#[test]
fn management_reports_usb_product_name_diagnostics_and_history() {
    let mut runtime = BridgeRuntime::<4, 2>::new(0);
    let mut commands = heapless::Vec::<RuntimeCommand, 12>::new();
    runtime
        .handle_input::<12, 12, 2>(
            RuntimeInput::BridgeEvent(BridgeEvent::UsbHidInterfaceConnected {
                interface_id: InterfaceId(1),
                device_id: DeviceId(9),
                led_output: None,
            }),
            &mut commands,
        )
        .unwrap();
    runtime
        .handle_input::<12, 12, 2>(
            RuntimeInput::UsbDeviceMetadataUpdated {
                device_id: DeviceId(9),
                vendor_id: 0x1234,
                product_id: 0xabcd,
                instance_hash: 7,
                name: FixedName::from_ascii("Mechanical Keyboard").unwrap(),
                flags: 0x02,
            },
            &mut commands,
        )
        .unwrap();
    runtime
        .handle_input::<12, 12, 2>(
            RuntimeInput::BridgeEvent(BridgeEvent::UsbHidInterfaceConnected {
                interface_id: InterfaceId(2),
                device_id: DeviceId(9),
                led_output: None,
            }),
            &mut commands,
        )
        .unwrap();
    runtime
        .handle_input::<12, 12, 2>(RuntimeInput::Tick { now_ms: 12_345 }, &mut commands)
        .unwrap();
    runtime
        .handle_input::<12, 12, 2>(
            RuntimeInput::DiagnosticsEvent(RuntimeDiagnosticsEvent::UsbError),
            &mut commands,
        )
        .unwrap();

    runtime
        .handle_input::<12, 12, 2>(
            management_request(
                ManagementCommand::GetUsbDevice {
                    index: 0,
                    name_offset: 5,
                },
                4,
            ),
            &mut commands,
        )
        .unwrap();
    let ManagementResponsePayload::UsbDevice(device) = management_response(&commands).payload
    else {
        panic!()
    };
    assert_eq!(device.vendor_id, 0x1234);
    assert_eq!(device.product_id, 0xabcd);
    assert_eq!(device.name_chunk(), b"nica");

    runtime
        .handle_input::<12, 12, 2>(
            management_request(ManagementCommand::GetDiagnostics, 5),
            &mut commands,
        )
        .unwrap();
    let ManagementResponsePayload::Diagnostics(diagnostics) =
        management_response(&commands).payload
    else {
        panic!()
    };
    assert_eq!(diagnostics.uptime_seconds, 12);
    assert_eq!(diagnostics.usb_error_count, 1);

    runtime
        .handle_input::<12, 12, 2>(
            management_request(ManagementCommand::GetHistory { index: 0 }, 6),
            &mut commands,
        )
        .unwrap();
    let ManagementResponsePayload::History(event) = management_response(&commands).payload else {
        panic!()
    };
    assert_eq!(
        (event.kind, event.vendor_id, event.product_id),
        (3, 0x1234, 0xabcd)
    );
    runtime
        .handle_input::<12, 12, 2>(
            management_request(ManagementCommand::GetHistory { index: 1 }, 7),
            &mut commands,
        )
        .unwrap();
    assert_eq!(
        management_response(&commands).payload,
        ManagementResponsePayload::None
    );
}

#[test]
fn automatically_discovered_ble_name_is_used_until_manually_overridden() {
    let mut runtime = BridgeRuntime::<4, 0>::new(0);
    let mut commands = heapless::Vec::<RuntimeCommand, 12>::new();
    runtime
        .handle_input::<12, 12, 2>(
            RuntimeInput::BridgeEvent(BridgeEvent::HostConnected { host_id: HostId(1) }),
            &mut commands,
        )
        .unwrap();
    runtime
        .handle_input::<12, 12, 2>(
            RuntimeInput::HostNameDiscovered {
                host_id: HostId(1),
                name: FixedName::from_ascii("BLE-AABBCC").unwrap(),
            },
            &mut commands,
        )
        .unwrap();
    runtime
        .handle_input::<12, 12, 2>(
            management_request(ManagementCommand::GetHostInfo(HostId(1)), 1),
            &mut commands,
        )
        .unwrap();
    let ManagementResponsePayload::HostInfo(info) = management_response(&commands).payload else {
        panic!()
    };
    assert_eq!(info.name.as_bytes(), b"BLE-AABBCC");
    assert_eq!(info.name_source, 1);

    runtime
        .handle_input::<12, 12, 2>(
            management_request(
                ManagementCommand::SetHostName {
                    host_id: HostId(1),
                    name: ManagementHostName::from_ascii("Work PC").unwrap(),
                },
                2,
            ),
            &mut commands,
        )
        .unwrap();
    let ManagementResponsePayload::HostInfo(info) = management_response(&commands).payload else {
        panic!()
    };
    assert_eq!(info.name.as_bytes(), b"Work PC");
    assert_eq!(info.name_source, 2);
}

#[test]
fn management_can_pair_select_and_forget_a_host() {
    let mut runtime = BridgeRuntime::<4, 1>::new(0);
    let mut commands = heapless::Vec::<RuntimeCommand, 12>::new();

    runtime
        .handle_input::<12, 12, 2>(
            management_request(ManagementCommand::StartPairing(HostId(3)), 1),
            &mut commands,
        )
        .unwrap();
    assert!(
        commands.contains(&RuntimeCommand::BleCommand(BleTaskCommand::AllowPairing {
            host_id: HostId(3)
        }))
    );
    assert_eq!(management_status(&commands).pairing_host, Some(HostId(3)));

    runtime
        .handle_event::<12, 12>(
            BridgeEvent::HostConnected { host_id: HostId(3) },
            &mut commands,
        )
        .unwrap();
    runtime
        .handle_event::<12, 12>(
            BridgeEvent::HostSecurityChanged {
                host_id: HostId(3),
                encrypted: true,
                bonded: true,
                bond: None,
            },
            &mut commands,
        )
        .unwrap();

    runtime
        .handle_input::<12, 12, 2>(
            management_request(
                ManagementCommand::SelectOutputTarget(ManagementOutputTarget::Ble(HostId(3))),
                2,
            ),
            &mut commands,
        )
        .unwrap();
    let response = management_response(&commands);
    assert_eq!(response.result, ManagementResult::Ok);
    let ManagementResponsePayload::OutputTargetStatus(output) = response.payload else {
        panic!()
    };
    assert_eq!(output.selected, ManagementOutputTarget::Ble(HostId(3)));
    assert_eq!(output.active, None);
    assert_eq!(
        output.availability,
        OutputTargetAvailability::ConnectedNotReady
    );
    assert_eq!(
        runtime.bridge.state().hosts.active_target(),
        Some(HostId(3))
    );

    runtime
        .handle_input::<12, 12, 2>(
            management_request(ManagementCommand::ForgetHost(HostId(3)), 3),
            &mut commands,
        )
        .unwrap();
    let response = management_response(&commands);
    assert_eq!(response.result, ManagementResult::Ok);
    let status = management_status(&commands);
    assert_eq!(status.active_host, None);
    assert_eq!(status.pairing_host, None);
    assert!(!status.hosts[2].known);
}

#[test]
fn management_selects_unavailable_wired_without_failing_over() {
    let mut runtime = BridgeRuntime::<4, 1>::new(0);
    let mut commands = heapless::Vec::<RuntimeCommand, 16>::new();
    runtime
        .handle_input::<16, 16, 2>(
            RuntimeInput::BridgeEvent(BridgeEvent::HostConnected { host_id: HostId(1) }),
            &mut commands,
        )
        .unwrap();
    runtime
        .handle_input::<16, 16, 2>(
            management_request(
                ManagementCommand::SelectOutputTarget(ManagementOutputTarget::Ble(HostId(1))),
                20,
            ),
            &mut commands,
        )
        .unwrap();
    runtime
        .handle_input::<16, 16, 2>(
            management_request(
                ManagementCommand::SelectOutputTarget(ManagementOutputTarget::Wired),
                21,
            ),
            &mut commands,
        )
        .unwrap();
    let ManagementResponsePayload::OutputTargetStatus(status) =
        management_response(&commands).payload
    else {
        panic!()
    };
    assert_eq!(status.selected, ManagementOutputTarget::Wired);
    assert_eq!(status.active, None);
    assert_eq!(
        status.availability,
        crate::output_target::OutputTargetAvailability::Unavailable
    );

    runtime
        .handle_input::<16, 16, 2>(
            RuntimeInput::DeviceUsbState(crate::interchip::UsbState {
                attached: true,
                configured: true,
                fallback_active: true,
                healthy: true,
                active_profile_hash: 0,
                error_code: 0,
            }),
            &mut commands,
        )
        .unwrap();
    runtime
        .handle_input::<16, 16, 2>(
            management_request(ManagementCommand::GetOutputTargetStatus, 22),
            &mut commands,
        )
        .unwrap();
    let ManagementResponsePayload::OutputTargetStatus(status) =
        management_response(&commands).payload
    else {
        panic!()
    };
    assert_eq!(status.active, Some(ManagementOutputTarget::Wired));
    assert!(status.wired_ready);
}

#[test]
fn restored_missing_mirror_target_accepts_ready_fallback_device() {
    let mut runtime = BridgeRuntime::<4, 1>::new(0);
    let mut commands = heapless::Vec::<RuntimeCommand, 16>::new();
    let mut storage = StorageState::new(1);
    storage.presentation = crate::output_target::StoredPresentationConfig {
        output_target: crate::output_target::StoredOutputTarget::Wired,
        wired_ble_host: None,
        mirror_target: Some(StoredMirrorTarget(
            MirrorStableId::new(0x046d, 0xc547, None, 0x1122_3344, &[1]).unwrap(),
        )),
    };
    runtime
        .restore_storage_state(&storage, &mut commands)
        .unwrap();

    runtime
        .handle_input::<16, 16, 2>(
            RuntimeInput::BridgeEvent(BridgeEvent::WiredAvailabilityChanged {
                availability: OutputTargetAvailability::Ready,
            }),
            &mut commands,
        )
        .unwrap();
    runtime
        .handle_input::<16, 16, 2>(
            RuntimeInput::DeviceUsbState(crate::interchip::UsbState {
                attached: true,
                configured: true,
                fallback_active: true,
                healthy: true,
                active_profile_hash: 0,
                error_code: 0,
            }),
            &mut commands,
        )
        .unwrap();

    let status = runtime.management_output_target_status();
    assert_eq!(status.active, Some(ManagementOutputTarget::Wired));
    assert!(status.wired_ready);
    assert_eq!(
        status.effective_presentation,
        ManagementUsbPresentationKind::Fallback
    );
}

#[test]
fn disconnected_mirror_source_transitions_to_ready_fallback() {
    let mut runtime = BridgeRuntime::<4, 1>::new(0);
    let mut commands = heapless::Vec::<RuntimeCommand, 16>::new();
    let candidate = MirrorCandidateId(0);
    let source_device = DeviceId(7);
    let profile_hash = 0x4455_6677;
    runtime
        .handle_input::<16, 16, 2>(
            RuntimeInput::MirrorCandidateRegistered {
                candidate,
                stable_id: MirrorStableId::new(0x046d, 0xc547, None, profile_hash, &[1]).unwrap(),
                profile_hash: Some(profile_hash),
                synthetic: false,
                source_device: Some(source_device),
            },
            &mut commands,
        )
        .unwrap();
    runtime
        .handle_input::<16, 16, 2>(
            RuntimeInput::DeviceProfileResult(ProfileResult {
                transfer_id: 1,
                profile_hash,
                status: ProfileResultStatus::Accepted,
                reject_reason: 0,
                detail: 0,
            }),
            &mut commands,
        )
        .unwrap();
    runtime
        .handle_input::<16, 16, 2>(
            management_request(ManagementCommand::SetMirrorTarget(candidate), 1),
            &mut commands,
        )
        .unwrap();
    runtime
        .handle_input::<16, 16, 2>(
            RuntimeInput::DeviceUsbState(crate::interchip::UsbState {
                attached: true,
                configured: true,
                fallback_active: false,
                healthy: true,
                active_profile_hash: profile_hash,
                error_code: 0,
            }),
            &mut commands,
        )
        .unwrap();

    runtime
        .handle_input::<16, 16, 2>(
            RuntimeInput::MirrorSourceDisconnected {
                device_id: source_device,
            },
            &mut commands,
        )
        .unwrap();
    assert!(commands.iter().any(|command| matches!(
        command,
        RuntimeCommand::DeviceCommand(DeviceTaskCommand::ActivateFallback { .. })
    )));
    assert!(runtime.mirror.presentation_transition_pending);
    assert_eq!(runtime.mirror.transition_mirror_target, None);

    runtime
        .handle_input::<16, 16, 2>(
            RuntimeInput::DeviceUsbState(crate::interchip::UsbState {
                attached: true,
                configured: true,
                fallback_active: true,
                healthy: true,
                active_profile_hash: 0,
                error_code: 0,
            }),
            &mut commands,
        )
        .unwrap();
    assert!(runtime.management_output_target_status().wired_ready);
    assert!(!runtime.mirror.presentation_transition_pending);
}

#[test]
fn mirror_selection_requires_registered_candidate_and_activates_asynchronously() {
    let mut runtime = BridgeRuntime::<4, 1>::new(0);
    let mut commands = heapless::Vec::<RuntimeCommand, 16>::new();
    let candidate = MirrorCandidateId(0);

    runtime
        .handle_input::<16, 16, 2>(
            management_request(ManagementCommand::SetMirrorTarget(candidate), 30),
            &mut commands,
        )
        .unwrap();
    assert_eq!(
        management_response(&commands).result,
        ManagementResult::NotFound
    );

    runtime
        .handle_input::<16, 16, 2>(
            RuntimeInput::MirrorCandidateRegistered {
                candidate,
                stable_id: MirrorStableId::synthetic(0x1122_3344),
                profile_hash: Some(0x1122_3344),
                synthetic: true,
                source_device: None,
            },
            &mut commands,
        )
        .unwrap();
    runtime
        .handle_input::<16, 16, 2>(
            RuntimeInput::DeviceProfileResult(ProfileResult {
                transfer_id: 1,
                profile_hash: 0x1122_3344,
                status: ProfileResultStatus::Accepted,
                reject_reason: 0,
                detail: 0,
            }),
            &mut commands,
        )
        .unwrap();
    runtime
        .handle_input::<16, 16, 2>(
            management_request(ManagementCommand::SetMirrorTarget(candidate), 31),
            &mut commands,
        )
        .unwrap();
    assert!(commands.contains(&RuntimeCommand::DeviceCommand(
        DeviceTaskCommand::ReleaseAll
    )));
    assert!(commands.contains(&RuntimeCommand::DeviceCommand(
        DeviceTaskCommand::ActivateMirror(ActivateProfile {
            operation_id: 1,
            profile_hash: 0x1122_3344,
        })
    )));
    assert_eq!(
        runtime.bridge.state().mirror_target,
        Some(StoredMirrorTarget(MirrorStableId::synthetic(0x1122_3344)))
    );

    #[cfg(feature = "hardware-e2e")]
    {
        runtime
            .handle_input::<16, 16, 2>(
                RuntimeInput::DeviceUsbState(crate::interchip::UsbState {
                    attached: true,
                    configured: true,
                    fallback_active: false,
                    healthy: true,
                    active_profile_hash: 0x1122_3344,
                    error_code: 0,
                }),
                &mut commands,
            )
            .unwrap();
        let template = MirrorControlResponse::new(
            0,
            crate::interchip::ControlStatus::Success,
            &[0x10, 1, 2, 3],
        )
        .unwrap();
        runtime
            .handle_input::<16, 16, 2>(
                RuntimeInput::SyntheticMirrorControlResponse(template),
                &mut commands,
            )
            .unwrap();
        let request = MirrorControlRequest::new(77, [0xa1, 1, 0x10, 3, 1, 0, 17, 0], &[]).unwrap();
        runtime
            .handle_input::<16, 16, 2>(RuntimeInput::MirrorControlRequest(request), &mut commands)
            .unwrap();
        assert_eq!(
            commands.as_slice(),
            &[RuntimeCommand::DeviceCommand(
                DeviceTaskCommand::ControlResponse(template.with_request_id(77))
            )]
        );
    }

    runtime
        .handle_input::<16, 16, 2>(
            management_request(ManagementCommand::ClearMirrorTarget, 32),
            &mut commands,
        )
        .unwrap();
    assert!(commands.iter().any(|command| matches!(
        command,
        RuntimeCommand::DeviceCommand(DeviceTaskCommand::ActivateFallback { .. })
    )));
    assert_eq!(runtime.bridge.state().mirror_target, None);
}

#[test]
fn rejected_profile_does_not_replace_registered_mirror_candidate() {
    let mut runtime = BridgeRuntime::<4, 1>::new(0);
    let mut commands = heapless::Vec::<RuntimeCommand, 16>::new();
    let candidate = MirrorCandidateId(0);

    for (transfer_id, profile_hash, status) in [
        (1, 0x1111_1111, ProfileResultStatus::Accepted),
        (2, 0x2222_2222, ProfileResultStatus::InvalidImage),
    ] {
        runtime
            .handle_input::<16, 16, 2>(
                RuntimeInput::MirrorCandidateRegistered {
                    candidate,
                    stable_id: MirrorStableId::synthetic(profile_hash),
                    profile_hash: Some(profile_hash),
                    synthetic: true,
                    source_device: None,
                },
                &mut commands,
            )
            .unwrap();
        runtime
            .handle_input::<16, 16, 2>(
                RuntimeInput::DeviceProfileResult(ProfileResult {
                    transfer_id,
                    profile_hash,
                    status,
                    reject_reason: 8,
                    detail: 0,
                }),
                &mut commands,
            )
            .unwrap();
    }

    runtime
        .handle_input::<16, 16, 2>(
            management_request(ManagementCommand::SetMirrorTarget(candidate), 33),
            &mut commands,
        )
        .unwrap();
    assert!(commands.iter().any(|command| matches!(
        command,
        RuntimeCommand::DeviceCommand(DeviceTaskCommand::ActivateMirror(ActivateProfile {
            profile_hash: 0x1111_1111,
            ..
        }))
    )));
}

#[test]
fn candidate_registration_accepts_profile_result_that_arrived_first() {
    let mut runtime = BridgeRuntime::<4, 1>::new(0);
    let mut commands = heapless::Vec::<RuntimeCommand, 16>::new();
    let candidate = MirrorCandidateId(0);
    runtime
        .handle_input::<16, 16, 2>(
            RuntimeInput::DeviceProfileResult(ProfileResult {
                transfer_id: 7,
                profile_hash: 0x3344_5566,
                status: ProfileResultStatus::AlreadyStored,
                reject_reason: 0,
                detail: 0,
            }),
            &mut commands,
        )
        .unwrap();
    runtime
        .handle_input::<16, 16, 2>(
            RuntimeInput::MirrorCandidateRegistered {
                candidate,
                stable_id: MirrorStableId::synthetic(0x3344_5566),
                profile_hash: Some(0x3344_5566),
                synthetic: true,
                source_device: None,
            },
            &mut commands,
        )
        .unwrap();

    runtime
        .handle_input::<16, 16, 2>(
            management_request(ManagementCommand::SetMirrorTarget(candidate), 34),
            &mut commands,
        )
        .unwrap();
    assert_eq!(management_response(&commands).result, ManagementResult::Ok);
    assert!(commands.iter().any(|command| matches!(
        command,
        RuntimeCommand::DeviceCommand(DeviceTaskCommand::ActivateMirror(ActivateProfile {
            profile_hash: 0x3344_5566,
            ..
        }))
    )));
}

#[test]
fn changed_candidate_fingerprint_requires_explicit_reselection() {
    let mut runtime = BridgeRuntime::<4, 1>::new(0);
    let mut commands = heapless::Vec::<RuntimeCommand, 16>::new();
    let candidate = MirrorCandidateId(0);

    runtime
        .handle_input::<16, 16, 2>(
            RuntimeInput::MirrorCandidateRegistered {
                candidate,
                stable_id: MirrorStableId::synthetic(0x1111_1111),
                profile_hash: Some(0x1111_1111),
                synthetic: true,
                source_device: None,
            },
            &mut commands,
        )
        .unwrap();
    runtime
        .handle_input::<16, 16, 2>(
            RuntimeInput::DeviceProfileResult(ProfileResult {
                transfer_id: 1,
                profile_hash: 0x1111_1111,
                status: ProfileResultStatus::Accepted,
                reject_reason: 0,
                detail: 0,
            }),
            &mut commands,
        )
        .unwrap();
    runtime
        .handle_input::<16, 16, 2>(
            management_request(ManagementCommand::SetMirrorTarget(candidate), 35),
            &mut commands,
        )
        .unwrap();

    runtime
        .handle_input::<16, 16, 2>(
            RuntimeInput::MirrorCandidateRegistered {
                candidate,
                stable_id: MirrorStableId::synthetic(0x2222_2222),
                profile_hash: Some(0x2222_2222),
                synthetic: true,
                source_device: None,
            },
            &mut commands,
        )
        .unwrap();
    runtime
        .handle_input::<16, 16, 2>(
            RuntimeInput::DeviceProfileResult(ProfileResult {
                transfer_id: 2,
                profile_hash: 0x2222_2222,
                status: ProfileResultStatus::Accepted,
                reject_reason: 0,
                detail: 0,
            }),
            &mut commands,
        )
        .unwrap();

    assert!(!commands.iter().any(|command| matches!(
        command,
        RuntimeCommand::DeviceCommand(DeviceTaskCommand::ActivateMirror(ActivateProfile {
            profile_hash: 0x2222_2222,
            ..
        }))
    )));
    runtime
        .handle_input::<16, 16, 2>(
            management_request(ManagementCommand::SetMirrorTarget(candidate), 36),
            &mut commands,
        )
        .unwrap();
    assert!(commands.iter().any(|command| matches!(
        command,
        RuntimeCommand::DeviceCommand(DeviceTaskCommand::ActivateMirror(ActivateProfile {
            profile_hash: 0x2222_2222,
            ..
        }))
    )));

    runtime
        .handle_input::<16, 16, 2>(
            RuntimeInput::DeviceProfileResult(ProfileResult {
                transfer_id: 3,
                profile_hash: 0x3333_3333,
                status: ProfileResultStatus::AlreadyStored,
                reject_reason: 0,
                detail: 0,
            }),
            &mut commands,
        )
        .unwrap();
    runtime
        .handle_input::<16, 16, 2>(
            RuntimeInput::MirrorCandidateRegistered {
                candidate,
                stable_id: MirrorStableId::synthetic(0x3333_3333),
                profile_hash: Some(0x3333_3333),
                synthetic: true,
                source_device: None,
            },
            &mut commands,
        )
        .unwrap();
    assert!(!commands.contains(&RuntimeCommand::DeviceCommand(
        DeviceTaskCommand::ActivateMirror(ActivateProfile {
            operation_id: 0,
            profile_hash: 0x3333_3333,
        })
    )));
}

#[test]
fn mirrored_endpoint_output_preserves_endpoint_sequence_and_payload() {
    let mut runtime = BridgeRuntime::<4, 1>::new(0);
    let mut commands = heapless::Vec::<RuntimeCommand, 4>::new();
    let report = RawEndpointReport::new(0x02, 17, &[0x10, 0xaa, 0xbb]).unwrap();

    runtime
        .handle_input::<4, 4, 2>(RuntimeInput::MirrorEndpointOut(report), &mut commands)
        .unwrap();

    assert!(commands.is_empty());
}

#[test]
fn mirrored_control_request_preserves_request_identity_and_setup_packet() {
    let mut runtime = BridgeRuntime::<4, 1>::new(0);
    let mut commands = heapless::Vec::<RuntimeCommand, 4>::new();
    let request = MirrorControlRequest::new(42, [0xa1, 1, 0x10, 3, 1, 0, 17, 0], &[]).unwrap();

    runtime
        .handle_input::<4, 4, 2>(RuntimeInput::MirrorControlRequest(request), &mut commands)
        .unwrap();

    assert!(commands.is_empty());
}

#[test]
fn active_physical_mirror_routes_raw_and_control_to_original_device() {
    let mut runtime = BridgeRuntime::<4, 1>::new(0);
    let mut commands = heapless::Vec::<RuntimeCommand, 16>::new();
    let candidate = MirrorCandidateId(1);
    let stable_id = MirrorStableId::new(0x046d, 0xc547, None, 0x1234, &[2]).unwrap();
    let profile_hash = 0x5566_7788;
    runtime
        .handle_input::<16, 16, 2>(
            RuntimeInput::MirrorCandidateRegistered {
                candidate,
                stable_id,
                profile_hash: Some(profile_hash),
                synthetic: false,
                source_device: Some(DeviceId(7)),
            },
            &mut commands,
        )
        .unwrap();
    runtime
        .handle_input::<16, 16, 2>(
            RuntimeInput::DeviceProfileResult(ProfileResult {
                transfer_id: 1,
                profile_hash,
                status: ProfileResultStatus::Accepted,
                reject_reason: 0,
                detail: 0,
            }),
            &mut commands,
        )
        .unwrap();
    runtime
        .handle_input::<16, 16, 2>(
            management_request(ManagementCommand::SetMirrorTarget(candidate), 40),
            &mut commands,
        )
        .unwrap();
    runtime
        .handle_input::<16, 16, 2>(
            RuntimeInput::DeviceUsbState(crate::interchip::UsbState {
                attached: true,
                configured: true,
                fallback_active: false,
                healthy: true,
                active_profile_hash: profile_hash,
                error_code: 0,
            }),
            &mut commands,
        )
        .unwrap();
    runtime
        .handle_input::<16, 16, 2>(
            management_request(ManagementCommand::GetMirrorCandidate(candidate), 41),
            &mut commands,
        )
        .unwrap();
    let ManagementResponsePayload::MirrorCandidate(managed) =
        management_response(&commands).payload
    else {
        panic!()
    };
    assert_eq!(managed.source_device, Some(7));
    assert_eq!(managed.vendor_id, 0x046d);
    assert_eq!(managed.product_id, 0xc547);
    assert!(managed.selected());
    assert!(managed.active());
    assert!(!managed.synthetic());

    let report = RawEndpointReport::new(0x02, 17, &[0x10, 0xaa, 0xbb]).unwrap();
    runtime
        .handle_input::<16, 16, 2>(RuntimeInput::MirrorEndpointOut(report), &mut commands)
        .unwrap();
    assert_eq!(
        commands.as_slice(),
        &[RuntimeCommand::UsbMirrorEndpointOut {
            device_id: DeviceId(7),
            report,
        }]
    );

    let request = MirrorControlRequest::new(42, [0xa1, 1, 0x10, 3, 1, 0, 17, 0], &[]).unwrap();
    runtime
        .handle_input::<16, 16, 2>(RuntimeInput::MirrorControlRequest(request), &mut commands)
        .unwrap();
    assert_eq!(
        commands.as_slice(),
        &[RuntimeCommand::UsbMirrorControlRequest {
            device_id: DeviceId(7),
            request,
        }]
    );

    let input = RawEndpointReport::new(0x81, 18, &[1, 2, 3, 4]).unwrap();
    runtime
        .handle_input::<16, 16, 2>(
            RuntimeInput::Realtime(RealtimeInput::RawEndpoint {
                device_id: DeviceId(7),
                interface_id: InterfaceId(1),
                report_id: None,
                report: input,
                standard: None,
            }),
            &mut commands,
        )
        .unwrap();
    assert_eq!(
        commands.as_slice(),
        &[RuntimeCommand::DeviceCommand(
            DeviceTaskCommand::RawEndpointIn(input)
        )]
    );

    runtime
        .handle_input::<16, 16, 2>(
            RuntimeInput::Realtime(RealtimeInput::RawEndpoint {
                device_id: DeviceId(8),
                interface_id: InterfaceId(1),
                report_id: None,
                report: input,
                standard: None,
            }),
            &mut commands,
        )
        .unwrap();
    assert!(commands.is_empty());

    assert!(matches!(
        runtime
            .process_data_plane(RealtimeInput::Standard(keyboard_input(KeyUsage(4))), 4, 4,)
            .unwrap(),
        DataPlaneOutput::Dropped { .. }
    ));
    assert_eq!(runtime.counters().mirror_non_target_input_dropped, 1);
}

#[test]
fn mirror_target_change_routes_only_after_new_profile_is_configured() {
    let mut runtime = BridgeRuntime::<4, 1>::new(0);
    let mut commands = heapless::Vec::<RuntimeCommand, 16>::new();
    let candidates = [
        (MirrorCandidateId(0), 0x1111_1111, DeviceId(7), 1),
        (MirrorCandidateId(1), 0x2222_2222, DeviceId(8), 2),
    ];
    for (candidate, profile_hash, source_device, port) in candidates {
        runtime
            .handle_input::<16, 16, 2>(
                RuntimeInput::MirrorCandidateRegistered {
                    candidate,
                    stable_id: MirrorStableId::new(0x046d, 0xc547, None, profile_hash, &[port])
                        .unwrap(),
                    profile_hash: Some(profile_hash),
                    synthetic: false,
                    source_device: Some(source_device),
                },
                &mut commands,
            )
            .unwrap();
        runtime
            .handle_input::<16, 16, 2>(
                RuntimeInput::DeviceProfileResult(ProfileResult {
                    transfer_id: u32::from(port),
                    profile_hash,
                    status: ProfileResultStatus::Accepted,
                    reject_reason: 0,
                    detail: 0,
                }),
                &mut commands,
            )
            .unwrap();
    }

    runtime
        .handle_input::<16, 16, 2>(
            management_request(ManagementCommand::SetMirrorTarget(MirrorCandidateId(0)), 50),
            &mut commands,
        )
        .unwrap();
    runtime
        .handle_input::<16, 16, 2>(
            RuntimeInput::DeviceUsbState(crate::interchip::UsbState {
                attached: true,
                configured: true,
                fallback_active: false,
                healthy: true,
                active_profile_hash: 0x1111_1111,
                error_code: 0,
            }),
            &mut commands,
        )
        .unwrap();
    assert_eq!(
        runtime.bridge.state().output_target.active,
        Some(OutputTarget::Wired)
    );

    runtime
        .handle_input::<16, 16, 2>(
            management_request(ManagementCommand::SetMirrorTarget(MirrorCandidateId(1)), 51),
            &mut commands,
        )
        .unwrap();
    assert_eq!(runtime.bridge.state().output_target.active, None);
    assert!(runtime.mirror.presentation_transition_pending);
    assert_eq!(
        runtime.mirror.transition_mirror_target,
        Some(MirrorCandidateId(1))
    );
    assert_eq!(
        runtime.mirror.active_mirror_target,
        Some(MirrorCandidateId(0))
    );

    let input = RawEndpointReport::new(0x81, 1, &[1, 2, 3]).unwrap();
    for device_id in [DeviceId(7), DeviceId(8)] {
        runtime
            .handle_input::<16, 16, 2>(
                RuntimeInput::Realtime(RealtimeInput::RawEndpoint {
                    device_id,
                    interface_id: InterfaceId(1),
                    report_id: None,
                    report: input,
                    standard: None,
                }),
                &mut commands,
            )
            .unwrap();
        assert!(commands.is_empty());
    }

    assert!(matches!(
        runtime
            .process_data_plane(RealtimeInput::Standard(keyboard_input(KeyUsage(4))), 4, 4,)
            .unwrap(),
        DataPlaneOutput::Dropped { .. }
    ));

    runtime
        .handle_input::<16, 16, 2>(
            RuntimeInput::DeviceUsbState(crate::interchip::UsbState {
                attached: true,
                configured: true,
                fallback_active: false,
                healthy: true,
                active_profile_hash: 0x1111_1111,
                error_code: 0,
            }),
            &mut commands,
        )
        .unwrap();
    assert!(runtime.mirror.presentation_transition_pending);
    assert_eq!(runtime.mirror.active_mirror_target, None);
    assert_eq!(runtime.bridge.state().output_target.active, None);

    runtime
        .handle_input::<16, 16, 2>(
            RuntimeInput::DeviceUsbState(crate::interchip::UsbState {
                attached: true,
                configured: true,
                fallback_active: false,
                healthy: true,
                active_profile_hash: 0x2222_2222,
                error_code: 0,
            }),
            &mut commands,
        )
        .unwrap();
    assert!(!runtime.mirror.presentation_transition_pending);
    assert_eq!(
        runtime.mirror.active_mirror_target,
        Some(MirrorCandidateId(1))
    );
    assert_eq!(
        runtime.bridge.state().output_target.active,
        Some(OutputTarget::Wired)
    );

    runtime
        .handle_input::<16, 16, 2>(
            RuntimeInput::Realtime(RealtimeInput::RawEndpoint {
                device_id: DeviceId(7),
                interface_id: InterfaceId(1),
                report_id: None,
                report: input,
                standard: None,
            }),
            &mut commands,
        )
        .unwrap();
    assert!(commands.is_empty());
    runtime
        .handle_input::<16, 16, 2>(
            RuntimeInput::Realtime(RealtimeInput::RawEndpoint {
                device_id: DeviceId(8),
                interface_id: InterfaceId(1),
                report_id: None,
                report: input,
                standard: None,
            }),
            &mut commands,
        )
        .unwrap();
    assert_eq!(
        commands.as_slice(),
        &[RuntimeCommand::DeviceCommand(
            DeviceTaskCommand::RawEndpointIn(input)
        )]
    );
}

#[test]
fn completed_physical_control_request_returns_to_device_s3() {
    let mut runtime = BridgeRuntime::<4, 1>::new(0);
    let mut commands = heapless::Vec::<RuntimeCommand, 4>::new();
    let response =
        MirrorControlResponse::new(42, crate::interchip::ControlStatus::Success, &[1, 2, 3])
            .unwrap();

    runtime
        .handle_input::<4, 4, 2>(
            RuntimeInput::MirrorControlCompleted(response),
            &mut commands,
        )
        .unwrap();

    assert_eq!(
        commands.as_slice(),
        &[RuntimeCommand::DeviceCommand(
            DeviceTaskCommand::ControlResponse(response)
        )]
    );
}

#[test]
fn removing_physical_mirror_source_keeps_selection_and_activates_fallback() {
    let mut runtime = BridgeRuntime::<4, 2>::new(0);
    let mut commands = heapless::Vec::<RuntimeCommand, 16>::new();
    let candidate = MirrorCandidateId(1);
    let stable_id = MirrorStableId::new(0x046d, 0xc547, None, 0x1234, &[2]).unwrap();
    let profile_hash = 0x5566_7788;
    runtime
        .handle_input::<16, 16, 2>(
            RuntimeInput::BridgeEvent(BridgeEvent::UsbHidInterfaceConnected {
                interface_id: InterfaceId(4),
                device_id: DeviceId(7),
                led_output: None,
            }),
            &mut commands,
        )
        .unwrap();
    runtime
        .handle_input::<16, 16, 2>(
            RuntimeInput::MirrorCandidateRegistered {
                candidate,
                stable_id,
                profile_hash: Some(profile_hash),
                synthetic: false,
                source_device: Some(DeviceId(7)),
            },
            &mut commands,
        )
        .unwrap();
    runtime
        .handle_input::<16, 16, 2>(
            RuntimeInput::DeviceProfileResult(ProfileResult {
                transfer_id: 1,
                profile_hash,
                status: ProfileResultStatus::Accepted,
                reject_reason: 0,
                detail: 0,
            }),
            &mut commands,
        )
        .unwrap();
    runtime
        .handle_input::<16, 16, 2>(
            management_request(ManagementCommand::SetMirrorTarget(candidate), 1),
            &mut commands,
        )
        .unwrap();

    runtime
        .handle_input::<16, 16, 2>(
            RuntimeInput::BridgeEvent(BridgeEvent::UsbDeviceRemoved {
                interface_id: InterfaceId(4),
            }),
            &mut commands,
        )
        .unwrap();

    assert_eq!(
        runtime.bridge.state().mirror_target,
        Some(StoredMirrorTarget(stable_id))
    );
    assert!(commands.contains(&RuntimeCommand::DeviceCommand(
        DeviceTaskCommand::ReleaseAll
    )));
    assert!(commands.iter().any(|command| matches!(
        command,
        RuntimeCommand::DeviceCommand(DeviceTaskCommand::ActivateFallback { .. })
    )));
}

#[test]
fn second_physical_input_switches_mirror_to_composite_fallback() {
    let mut runtime = BridgeRuntime::<4, 3>::new(0);
    let mut commands = heapless::Vec::<RuntimeCommand, 16>::new();
    let candidate = MirrorCandidateId(0);
    let profile_hash = 0x5566_7788;

    runtime
        .handle_input::<16, 16, 2>(
            RuntimeInput::BridgeEvent(BridgeEvent::UsbHidInterfaceConnected {
                interface_id: InterfaceId(1),
                device_id: DeviceId(1),
                led_output: None,
            }),
            &mut commands,
        )
        .unwrap();
    runtime
        .handle_input::<16, 16, 2>(
            RuntimeInput::MirrorCandidateRegistered {
                candidate,
                stable_id: MirrorStableId::new(0x046d, 0xc547, None, profile_hash, &[1]).unwrap(),
                profile_hash: Some(profile_hash),
                synthetic: false,
                source_device: Some(DeviceId(1)),
            },
            &mut commands,
        )
        .unwrap();
    runtime
        .handle_input::<16, 16, 2>(
            RuntimeInput::DeviceProfileResult(ProfileResult {
                transfer_id: 1,
                profile_hash,
                status: ProfileResultStatus::Accepted,
                reject_reason: 0,
                detail: 0,
            }),
            &mut commands,
        )
        .unwrap();
    runtime
        .handle_input::<16, 16, 2>(
            management_request(ManagementCommand::SetMirrorTarget(candidate), 1),
            &mut commands,
        )
        .unwrap();
    runtime
        .handle_input::<16, 16, 2>(
            RuntimeInput::DeviceUsbState(crate::interchip::UsbState {
                attached: true,
                configured: true,
                fallback_active: false,
                healthy: true,
                active_profile_hash: profile_hash,
                error_code: 0,
            }),
            &mut commands,
        )
        .unwrap();

    runtime
        .handle_input::<16, 16, 2>(
            RuntimeInput::BridgeEvent(BridgeEvent::UsbHidInterfaceConnected {
                interface_id: InterfaceId(2),
                device_id: DeviceId(2),
                led_output: Some(KeyboardLedOutputReport::boot_keyboard()),
            }),
            &mut commands,
        )
        .unwrap();

    assert!(commands.contains(&RuntimeCommand::DeviceCommand(
        DeviceTaskCommand::ReleaseAll
    )));
    assert!(commands.iter().any(|command| matches!(
        command,
        RuntimeCommand::DeviceCommand(DeviceTaskCommand::ActivateFallback { .. })
    )));

    runtime
        .handle_input::<16, 16, 2>(
            RuntimeInput::DeviceUsbState(crate::interchip::UsbState {
                attached: true,
                configured: true,
                fallback_active: true,
                healthy: true,
                active_profile_hash: 0,
                error_code: 0,
            }),
            &mut commands,
        )
        .unwrap();
    runtime
        .handle_input::<16, 16, 2>(
            RuntimeInput::Realtime(RealtimeInput::RawEndpoint {
                device_id: DeviceId(1),
                interface_id: InterfaceId(1),
                report_id: None,
                report: RawEndpointReport::new(0x81, 1, &[4]).unwrap(),
                standard: Some(keyboard_input(KeyUsage(4))),
            }),
            &mut commands,
        )
        .unwrap();
    assert!(matches!(
        commands.as_slice(),
        [RuntimeCommand::DeviceCommand(
            DeviceTaskCommand::StandardReport { .. }
        )]
    ));

    runtime
        .handle_input::<16, 16, 2>(
            RuntimeInput::BridgeEvent(BridgeEvent::UsbDeviceRemoved {
                interface_id: InterfaceId(2),
            }),
            &mut commands,
        )
        .unwrap();
    assert!(commands.iter().any(|command| matches!(
        command,
        RuntimeCommand::DeviceCommand(DeviceTaskCommand::ActivateMirror(ActivateProfile {
            profile_hash: value,
            ..
        })) if *value == profile_hash
    )));
}

#[test]
fn device_reboot_keeps_wired_inactive_until_saved_mirror_is_restored() {
    let mut runtime = BridgeRuntime::<4, 1>::new(0);
    let mut commands = heapless::Vec::<RuntimeCommand, 16>::new();
    let candidate = MirrorCandidateId(0);
    let profile_hash = 0x4455_6677;
    runtime
        .handle_input::<16, 16, 2>(
            RuntimeInput::MirrorCandidateRegistered {
                candidate,
                stable_id: MirrorStableId::synthetic(profile_hash),
                profile_hash: Some(profile_hash),
                synthetic: true,
                source_device: None,
            },
            &mut commands,
        )
        .unwrap();
    runtime
        .handle_input::<16, 16, 2>(
            RuntimeInput::DeviceProfileResult(ProfileResult {
                transfer_id: 1,
                profile_hash,
                status: ProfileResultStatus::Accepted,
                reject_reason: 0,
                detail: 0,
            }),
            &mut commands,
        )
        .unwrap();
    runtime
        .handle_input::<16, 16, 2>(
            management_request(ManagementCommand::SetMirrorTarget(candidate), 1),
            &mut commands,
        )
        .unwrap();

    runtime
        .handle_input::<16, 16, 2>(
            RuntimeInput::DeviceUsbState(crate::interchip::UsbState {
                attached: true,
                configured: true,
                fallback_active: true,
                healthy: true,
                active_profile_hash: 0,
                error_code: 0,
            }),
            &mut commands,
        )
        .unwrap();
    assert_eq!(runtime.bridge.state().output_target.active, None);
    assert!(commands.iter().any(|command| matches!(
        command,
        RuntimeCommand::DeviceCommand(DeviceTaskCommand::ActivateMirror(ActivateProfile {
            profile_hash: value,
            ..
        })) if *value == profile_hash
    )));

    runtime
        .handle_input::<16, 16, 2>(
            RuntimeInput::BridgeEvent(BridgeEvent::WiredAvailabilityChanged {
                availability: OutputTargetAvailability::Ready,
            }),
            &mut commands,
        )
        .unwrap();
    assert_eq!(runtime.bridge.state().output_target.active, None);

    runtime
        .handle_input::<16, 16, 2>(
            RuntimeInput::DeviceUsbState(crate::interchip::UsbState {
                attached: true,
                configured: true,
                fallback_active: false,
                healthy: true,
                active_profile_hash: profile_hash,
                error_code: 0,
            }),
            &mut commands,
        )
        .unwrap();
    assert_eq!(
        runtime.bridge.state().output_target.active,
        Some(OutputTarget::Wired)
    );
}

#[test]
fn management_rejects_invalid_or_destructive_slot_requests() {
    let mut runtime = BridgeRuntime::<4, 1>::new(0);
    let mut commands = heapless::Vec::<RuntimeCommand, 12>::new();

    runtime
        .handle_input::<12, 12, 2>(
            management_request(
                ManagementCommand::SelectOutputTarget(ManagementOutputTarget::Ble(HostId(0))),
                1,
            ),
            &mut commands,
        )
        .unwrap();
    assert_eq!(
        management_response(&commands).result,
        ManagementResult::InvalidHost
    );

    runtime
        .handle_event::<12, 12>(
            BridgeEvent::HostSecurityChanged {
                host_id: HostId(1),
                encrypted: true,
                bonded: true,
                bond: None,
            },
            &mut commands,
        )
        .unwrap();
    runtime
        .handle_input::<12, 12, 2>(
            management_request(ManagementCommand::StartPairing(HostId(1)), 2),
            &mut commands,
        )
        .unwrap();
    assert_eq!(
        management_response(&commands).result,
        ManagementResult::HostAlreadyBonded
    );
}

#[test]
fn management_reports_usb_devices_interfaces_and_keyboards() {
    let mut runtime = BridgeRuntime::<4, 4>::new(0);
    let mut commands = heapless::Vec::<RuntimeCommand, 12>::new();
    runtime
        .handle_event::<12, 12>(
            BridgeEvent::UsbHidInterfaceConnected {
                interface_id: InterfaceId(1),
                device_id: DeviceId(1),
                led_output: Some(KeyboardLedOutputReport::boot_keyboard()),
            },
            &mut commands,
        )
        .unwrap();
    runtime
        .handle_event::<12, 12>(
            BridgeEvent::UsbHidInterfaceConnected {
                interface_id: InterfaceId(2),
                device_id: DeviceId(1),
                led_output: None,
            },
            &mut commands,
        )
        .unwrap();
    runtime
        .handle_event::<12, 12>(
            BridgeEvent::UsbHidInterfaceConnected {
                interface_id: InterfaceId(3),
                device_id: DeviceId(2),
                led_output: None,
            },
            &mut commands,
        )
        .unwrap();
    runtime
        .handle_input::<12, 12, 2>(
            management_request(ManagementCommand::GetStatus, 8),
            &mut commands,
        )
        .unwrap();

    assert_eq!(
        management_status(&commands).usb,
        ManagementUsbStatus {
            device_count: 2,
            interface_count: 3,
            keyboard_count: 1,
        }
    );
}

#[test]
fn management_host_name_is_returned_and_persisted() {
    let mut runtime = BridgeRuntime::<4, 1>::new(4);
    let mut commands = heapless::Vec::<RuntimeCommand, 12>::new();
    runtime
        .handle_event::<12, 12>(
            BridgeEvent::HostConnected { host_id: HostId(2) },
            &mut commands,
        )
        .unwrap();
    let name = ManagementHostName::from_ascii("Work laptop").unwrap();
    runtime
        .handle_input::<12, 12, 2>(
            management_request(
                ManagementCommand::SetHostName {
                    host_id: HostId(2),
                    name,
                },
                9,
            ),
            &mut commands,
        )
        .unwrap();
    assert!(commands.iter().any(|command| matches!(
        command,
        RuntimeCommand::PersistStorage {
            priority: StoragePersistPriority::Critical
        }
    )));
    let snapshot = runtime.storage_state().unwrap();
    assert_eq!(
        snapshot
            .hosts()
            .iter()
            .find(|host| host.host_id == HostId(2))
            .map(|host| host.name.as_bytes()),
        Some(b"Work laptop".as_slice())
    );

    runtime
        .handle_input::<12, 12, 2>(
            management_request(ManagementCommand::GetHostInfo(HostId(2)), 10),
            &mut commands,
        )
        .unwrap();
    assert_eq!(
        management_response(&commands).payload,
        ManagementResponsePayload::HostInfo(ManagementHostInfo {
            host_id: HostId(2),
            status: ManagementHostStatus {
                known: true,
                connected: true,
                encrypted: false,
                bonded: false,
                reconnect_paused: false,
            },
            name,
            name_source: 2,
        })
    );
}

#[test]
fn input_event_becomes_ble_notify_command() {
    let mut runtime = ready_runtime();
    let mut commands = heapless::Vec::<RuntimeCommand, 8>::new();

    runtime
        .handle_event::<8, 8>(
            BridgeEvent::InputFrame(crate::input::InputFrame::Standard(keyboard_input(
                KeyUsage(0x04),
            ))),
            &mut commands,
        )
        .unwrap();

    assert_eq!(
        commands.as_slice(),
        &[RuntimeCommand::BleCommand(BleTaskCommand::Notify {
            host_id: HostId(1),
            report: BleHidReport::Keyboard(
                BleKeyboard6KroReport::from_visible_state(
                    &runtime
                        .bridge()
                        .state()
                        .data_plane
                        .input
                        .keyboard
                        .visible_against(&runtime.bridge().state().data_plane.suppression.keyboard)
                )
                .report
            ),
            reason: NotifyReason::Input,
        })]
    );
}

#[test]
fn host_led_change_becomes_usb_keyboard_led_write_command() {
    let mut runtime = ready_runtime();
    let mut commands = heapless::Vec::<RuntimeCommand, 8>::new();
    runtime
        .handle_event::<8, 8>(
            BridgeEvent::UsbHidInterfaceConnected {
                interface_id: InterfaceId(1),
                device_id: DeviceId(7),
                led_output: Some(KeyboardLedOutputReport::boot_keyboard()),
            },
            &mut commands,
        )
        .unwrap();
    commands.clear();

    runtime
        .handle_event::<8, 8>(
            BridgeEvent::HostKeyboardLedChanged {
                host_id: HostId(1),
                leds: KeyboardLedState::CAPS_LOCK | KeyboardLedState::SCROLL_LOCK,
            },
            &mut commands,
        )
        .unwrap();

    let RuntimeCommand::UsbKeyboardLedWrite {
        interface_id,
        device_id,
        bytes,
    } = &commands[0]
    else {
        panic!("expected USB LED write command");
    };
    assert_eq!(*interface_id, InterfaceId(1));
    assert_eq!(*device_id, DeviceId(7));
    assert_eq!(bytes.as_slice(), &[0b0000_0110]);
}

#[test]
fn disconnected_usb_input_bus_suspends_after_the_idle_delay_and_resumes_on_connect() {
    let mut runtime = BridgeRuntime::<2, 1>::new(0);
    let mut commands = heapless::Vec::<RuntimeCommand, 8>::new();

    runtime
        .handle_input::<8, 8, 2>(
            RuntimeInput::BridgeEvent(BridgeEvent::UsbHidInterfaceConnected {
                interface_id: InterfaceId(1),
                device_id: DeviceId(7),
                led_output: None,
            }),
            &mut commands,
        )
        .unwrap();
    assert!(
        !commands
            .iter()
            .any(|command| matches!(command, RuntimeCommand::SetUsbHostBusState(_)))
    );

    runtime
        .handle_input::<8, 8, 2>(
            RuntimeInput::Tick {
                now_ms: crate::usb_hid::power::USB_HOST_SUSPEND_DELAY_MS - 1,
            },
            &mut commands,
        )
        .unwrap();
    assert!(commands.is_empty());

    runtime
        .handle_input::<8, 8, 2>(
            RuntimeInput::Tick {
                now_ms: crate::usb_hid::power::USB_HOST_SUSPEND_DELAY_MS,
            },
            &mut commands,
        )
        .unwrap();
    assert_eq!(
        commands.as_slice(),
        &[RuntimeCommand::SetUsbHostBusState(
            crate::usb_hid::power::UsbHostBusState::Suspended
        )]
    );
    let mut queues = RuntimeCommandQueues::<1, 1, 1, 1>::new();
    queues.dispatch_from(commands.as_slice()).unwrap();
    assert_eq!(
        queues.usb_host.as_slice(),
        &[UsbHostTaskCommand::SetBusState(
            crate::usb_hid::power::UsbHostBusState::Suspended
        )]
    );

    runtime
        .handle_input::<8, 8, 2>(
            RuntimeInput::BridgeEvent(BridgeEvent::HostConnected { host_id: HostId(1) }),
            &mut commands,
        )
        .unwrap();
    assert!(commands.contains(&RuntimeCommand::SetUsbHostBusState(
        crate::usb_hid::power::UsbHostBusState::Running
    )));
}

#[test]
fn a_wired_transport_in_session_setup_resumes_the_usb_input_bus() {
    let mut runtime = BridgeRuntime::<2, 1>::new(0);
    let mut commands = heapless::Vec::<RuntimeCommand, 8>::new();
    runtime
        .handle_input::<8, 8, 2>(
            RuntimeInput::BridgeEvent(BridgeEvent::UsbHidInterfaceConnected {
                interface_id: InterfaceId(1),
                device_id: DeviceId(7),
                led_output: None,
            }),
            &mut commands,
        )
        .unwrap();
    runtime
        .handle_input::<8, 8, 2>(
            RuntimeInput::Tick {
                now_ms: crate::usb_hid::power::USB_HOST_SUSPEND_DELAY_MS,
            },
            &mut commands,
        )
        .unwrap();

    runtime
        .handle_input::<8, 8, 2>(
            RuntimeInput::BridgeEvent(BridgeEvent::WiredAvailabilityChanged {
                availability: OutputTargetAvailability::ConnectedNotReady,
            }),
            &mut commands,
        )
        .unwrap();

    assert!(commands.contains(&RuntimeCommand::SetUsbHostBusState(
        crate::usb_hid::power::UsbHostBusState::Running
    )));
}

#[test]
fn host_led_change_fans_out_to_all_registered_usb_interfaces() {
    let mut runtime = BridgeRuntime::<2, 4>::new(0);
    let mut commands = heapless::Vec::<RuntimeCommand, 16>::new();

    runtime
        .handle_event::<16, 16>(
            BridgeEvent::SelectOutputTarget {
                target: crate::output_target::OutputTarget::Ble(HostId(1)),
            },
            &mut commands,
        )
        .unwrap();
    runtime
        .handle_event::<16, 16>(
            BridgeEvent::HostConnected { host_id: HostId(1) },
            &mut commands,
        )
        .unwrap();
    runtime
        .handle_event::<16, 16>(
            BridgeEvent::HostSecurityChanged {
                host_id: HostId(1),
                encrypted: true,
                bonded: true,
                bond: None,
            },
            &mut commands,
        )
        .unwrap();

    for device_id in 1..=4 {
        runtime
            .handle_event::<16, 16>(
                BridgeEvent::UsbHidInterfaceConnected {
                    interface_id: InterfaceId(device_id),
                    device_id: DeviceId(device_id),
                    led_output: Some(KeyboardLedOutputReport::boot_keyboard()),
                },
                &mut commands,
            )
            .unwrap();
    }
    commands.clear();

    runtime
        .handle_event::<16, 16>(
            BridgeEvent::HostKeyboardLedChanged {
                host_id: HostId(1),
                leds: KeyboardLedState::CAPS_LOCK,
            },
            &mut commands,
        )
        .unwrap();

    let usb_commands = commands
        .iter()
        .filter(|command| matches!(command, RuntimeCommand::UsbKeyboardLedWrite { .. }))
        .count();
    assert_eq!(usb_commands, 4);
}

#[test]
fn target_switch_persists_snapshot_with_incremented_generation() {
    let mut runtime = BridgeRuntime::<2, 1>::new(41);
    let mut commands = heapless::Vec::<RuntimeCommand, 8>::new();

    runtime
        .handle_event::<8, 8>(
            BridgeEvent::SelectOutputTarget {
                target: crate::output_target::OutputTarget::Ble(HostId(2)),
            },
            &mut commands,
        )
        .unwrap();

    assert_eq!(runtime.storage_generation(), 42);
    assert_eq!(
        runtime.storage_state().unwrap().last_active_host,
        Some(HostId(2))
    );
    assert!(commands.iter().any(|command| {
        matches!(
            command,
            RuntimeCommand::PersistStorage {
                priority: StoragePersistPriority::Normal
            }
        )
    }));
}

#[test]
fn usb_interface_event_registers_its_led_layout_and_removal_clears_it() {
    let mut runtime = ready_runtime();
    let mut commands = heapless::Vec::<RuntimeCommand, 8>::new();
    let interface_id = InterfaceId(9);
    let device_id = DeviceId(99);
    let led_output = KeyboardLedOutputReport::boot_keyboard();

    runtime
        .handle_input::<8, 8, 2>(
            RuntimeInput::BridgeEvent(BridgeEvent::UsbHidInterfaceConnected {
                interface_id,
                device_id,
                led_output: Some(led_output),
            }),
            &mut commands,
        )
        .unwrap();
    assert!(commands.contains(&RuntimeCommand::UsbKeyboardLedWrite {
        interface_id,
        device_id,
        bytes: led_output.build(KeyboardLedState::empty()).unwrap(),
    }));

    runtime
        .handle_input::<8, 8, 2>(
            RuntimeInput::BridgeEvent(BridgeEvent::UsbDeviceRemoved { interface_id }),
            &mut commands,
        )
        .unwrap();
    assert!(
        runtime
            .bridge
            .state()
            .usb_hid_interface(interface_id)
            .is_none()
    );
}

#[test]
fn invalid_usb_led_layout_keeps_the_previous_interface_and_outbox() {
    let mut owner = crate::runtime::owner::DefaultRuntimeOwner::new(0);
    let interface_id = InterfaceId(1);
    let led_output = KeyboardLedOutputReport::boot_keyboard();
    let input = |led_output| {
        RuntimeInput::BridgeEvent(BridgeEvent::UsbHidInterfaceConnected {
            interface_id,
            device_id: DeviceId(1),
            led_output: Some(led_output),
        })
    };
    owner.process_input(input(led_output)).unwrap();

    let previous = owner.clone();
    let invalid = KeyboardLedOutputReport {
        byte_len: 0,
        ..led_output
    };
    assert_eq!(
        owner.process_input(input(invalid)),
        Err(crate::runtime::owner::RuntimeOwnerError::Runtime(
            RuntimeError::UsbLed(KeyboardLedOutputError::InvalidLayout,)
        )),
    );
    assert_eq!(owner, previous);
}

#[test]
fn ble_cccd_write_event_is_applied_through_runtime_and_persisted() {
    let mut runtime = BridgeRuntime::<2, 1>::new(10);
    let mut commands = heapless::Vec::<RuntimeCommand, 8>::new();

    runtime
        .handle_input::<8, 8, 2>(
            RuntimeInput::BleHostEvent {
                host_id: HostId(1),
                event: BleHostAdapterEvent::GattWrite {
                    encrypted: true,
                    attribute: BleHidAttribute::KeyboardInputCccd,
                    data: &[0x01, 0x00],
                },
            },
            &mut commands,
        )
        .unwrap();

    assert!(!runtime.bridge().can_send(HostId(1), ReportKind::Keyboard));
    assert_eq!(runtime.storage_generation(), 11);
    assert!(runtime.storage_state().unwrap().hosts()[0].keyboard_cccd_enabled);
    assert!(commands.iter().any(|command| {
        matches!(
            command,
            RuntimeCommand::PersistStorage {
                priority: StoragePersistPriority::Normal
            }
        )
    }));
}

#[test]
fn clearing_host_persists_snapshot_as_critical() {
    let mut runtime = ready_runtime();
    let mut commands = heapless::Vec::<RuntimeCommand, 8>::new();
    let next_generation = runtime.storage_generation().wrapping_add(1);

    runtime
        .handle_event::<8, 8>(BridgeEvent::ClearHost { host_id: HostId(1) }, &mut commands)
        .unwrap();

    assert_eq!(runtime.storage_state().unwrap().generation, next_generation);
    assert!(commands.iter().any(|command| {
        matches!(
            command,
            RuntimeCommand::PersistStorage {
                priority: StoragePersistPriority::Critical
            }
        )
    }));
}

#[test]
fn ble_keyboard_output_write_event_drives_usb_led_command_through_runtime() {
    let mut runtime = ready_runtime();
    let mut commands = heapless::Vec::<RuntimeCommand, 8>::new();
    runtime
        .handle_event::<8, 8>(
            BridgeEvent::UsbHidInterfaceConnected {
                interface_id: InterfaceId(1),
                device_id: DeviceId(7),
                led_output: Some(KeyboardLedOutputReport::boot_keyboard()),
            },
            &mut commands,
        )
        .unwrap();
    commands.clear();

    runtime
        .handle_input::<8, 8, 2>(
            RuntimeInput::BleHostEvent {
                host_id: HostId(1),
                event: BleHostAdapterEvent::GattWrite {
                    encrypted: true,
                    attribute: BleHidAttribute::BootKeyboardOutputReport,
                    data: &[0b0000_0011],
                },
            },
            &mut commands,
        )
        .unwrap();

    assert_eq!(
        commands.as_slice(),
        &[RuntimeCommand::UsbKeyboardLedWrite {
            interface_id: InterfaceId(1),
            device_id: DeviceId(7),
            bytes: KeyboardLedOutputReport::boot_keyboard()
                .build(KeyboardLedState::NUM_LOCK | KeyboardLedState::CAPS_LOCK)
                .unwrap(),
        }]
    );
}

#[test]
fn runtime_input_handles_usb_registration_ble_write_and_storage_restore() {
    let mut runtime = ready_runtime();
    let mut commands = heapless::Vec::<RuntimeCommand, 8>::new();

    runtime
        .handle_input::<8, 8, 2>(
            RuntimeInput::BridgeEvent(BridgeEvent::UsbHidInterfaceConnected {
                interface_id: InterfaceId(1),
                device_id: DeviceId(7),
                led_output: Some(KeyboardLedOutputReport::boot_keyboard()),
            }),
            &mut commands,
        )
        .unwrap();
    assert_eq!(
        commands.as_slice(),
        &[RuntimeCommand::UsbKeyboardLedWrite {
            interface_id: InterfaceId(1),
            device_id: DeviceId(7),
            bytes: KeyboardLedOutputReport::boot_keyboard()
                .build(KeyboardLedState::empty())
                .unwrap(),
        }]
    );

    runtime
        .handle_input::<8, 8, 2>(
            RuntimeInput::BleHostEvent {
                host_id: HostId(1),
                event: BleHostAdapterEvent::GattWrite {
                    encrypted: true,
                    attribute: BleHidAttribute::BootKeyboardOutputReport,
                    data: &[0b0000_0010],
                },
            },
            &mut commands,
        )
        .unwrap();
    assert!(matches!(
        commands.as_slice(),
        [RuntimeCommand::UsbKeyboardLedWrite {
            interface_id: InterfaceId(1),
            device_id: DeviceId(7),
            ..
        }]
    ));

    let mut storage = StorageState::new(77);
    storage.last_active_host = Some(HostId(1));
    storage
        .push_host(StoredHostProfile {
            host_id: HostId(1),
            ..StoredHostProfile::empty()
        })
        .unwrap();
    runtime
        .handle_input::<8, 8, 2>(RuntimeInput::RestoreStorage(&storage), &mut commands)
        .unwrap();
    assert_eq!(runtime.storage_generation(), 77);
    assert_eq!(
        commands.as_slice(),
        &[RuntimeCommand::ApplyEffect(RuntimeEffect::SetLogLevel(2))]
    );
}

#[test]
fn runtime_input_handles_plain_bridge_control_event() {
    let mut runtime = BridgeRuntime::<2, 1>::new(0);
    let mut commands = heapless::Vec::<RuntimeCommand, 8>::new();

    runtime
        .handle_input::<8, 8, 2>(
            RuntimeInput::BridgeEvent(BridgeEvent::SelectOutputTarget {
                target: crate::output_target::OutputTarget::Ble(HostId(2)),
            }),
            &mut commands,
        )
        .unwrap();

    assert!(commands.iter().any(|command| {
        matches!(
            command,
            RuntimeCommand::StatusChanged(StatusSnapshot {
                active_host: Some(HostId(2)),
                pairing_host: None,
                ..
            })
        )
    }));
}

#[test]
fn empty_device_can_persist_global_settings_without_a_phantom_active_host() {
    let mut runtime = BridgeRuntime::<2, 1>::new(0);
    let mut commands = heapless::Vec::<RuntimeCommand, 8>::new();
    runtime
        .restore_storage_state::<8>(&StorageState::new(0), &mut commands)
        .unwrap();
    assert_eq!(
        runtime.bridge.state().output_target.selected,
        OutputTarget::Wired
    );
    runtime.global_settings.auto_reconnect = false;

    let snapshot = runtime.storage_state().unwrap();
    assert!(!snapshot.global_settings.auto_reconnect);
    assert_eq!(snapshot.last_active_host, None);
    assert!(snapshot.hosts().is_empty());
    snapshot.validate().unwrap();
}

#[test]
fn boot_settings_override_a_previously_selected_ble_target() {
    let mut storage = StorageState::new(0);
    for host_id in [HostId(1), HostId(2)] {
        let mut host = StoredHostProfile::empty();
        host.host_id = host_id;
        storage.push_host(host).unwrap();
    }
    storage.last_active_host = Some(HostId(1));
    storage.presentation.output_target =
        crate::output_target::StoredOutputTarget::Ble(crate::ids::HostSlot::try_from(1).unwrap());
    let mut runtime = BridgeRuntime::<2, 1>::new(0);
    let mut commands = heapless::Vec::<RuntimeCommand, 8>::new();

    storage.global_settings.boot_target = 2;
    runtime
        .restore_storage_state(&storage, &mut commands)
        .unwrap();
    assert_eq!(
        runtime.bridge.state().output_target.selected,
        OutputTarget::Ble(HostId(2))
    );
    assert_eq!(
        runtime.bridge.state().hosts.active_target(),
        Some(HostId(2))
    );

    storage.global_settings.boot_target = 0;
    storage.global_settings.restore_last_target = false;
    runtime
        .restore_storage_state(&storage, &mut commands)
        .unwrap();
    assert_eq!(
        runtime.bridge.state().output_target.selected,
        OutputTarget::Wired
    );
    assert_eq!(runtime.bridge.state().hosts.active_target(), None);
}

#[test]
fn pairing_mode_event_becomes_ble_control_command() {
    let mut runtime = BridgeRuntime::<2, 1>::new(0);
    let mut commands = heapless::Vec::<RuntimeCommand, 8>::new();

    runtime
        .handle_input::<8, 8, 2>(
            RuntimeInput::BridgeEvent(control::start_pairing_event(HostId(2), 0)),
            &mut commands,
        )
        .unwrap();

    assert!(commands.iter().any(|command| matches!(
        command,
        RuntimeCommand::BleCommand(BleTaskCommand::AllowPairing { host_id: HostId(2) })
    )));
}

#[test]
fn host_without_device_switches_from_unavailable_wired_to_ble() {
    let mut runtime = BridgeRuntime::<3, 1>::new(0);
    let mut commands = heapless::Vec::<RuntimeCommand, 16>::new();
    let host_id = HostId(1);

    for event in [
        BridgeEvent::HostConnected { host_id },
        BridgeEvent::HostSecurityChanged {
            host_id,
            encrypted: true,
            bonded: true,
            bond: None,
        },
        BridgeEvent::CccdChanged {
            host_id,
            report: ReportKind::Keyboard,
            enabled: true,
        },
    ] {
        runtime
            .handle_event::<16, 16>(event, &mut commands)
            .unwrap();
    }
    let target = runtime.bridge.state().output_target;
    assert_eq!(target.selected, OutputTarget::Wired);
    assert_eq!(target.availability, OutputTargetAvailability::Unavailable);
    assert_eq!(target.active, None);

    runtime
        .handle_input::<16, 16, 2>(
            RuntimeInput::ButtonIntent {
                intent: ButtonIntent::NextConnectedTarget,
                now_ms: 100,
            },
            &mut commands,
        )
        .unwrap();

    assert!(commands.iter().any(|command| {
        matches!(
            command,
            RuntimeCommand::StatusChanged(StatusSnapshot {
                active_host: Some(HostId(1)),
                ..
            })
        )
    }));
    assert_eq!(
        runtime.bridge.state().output_target.active,
        Some(OutputTarget::Ble(host_id))
    );
    assert_eq!(
        runtime.bridge.state().wired_availability,
        OutputTargetAvailability::Unavailable
    );

    runtime
        .handle_input::<16, 16, 2>(
            RuntimeInput::Realtime(RealtimeInput::RawEndpoint {
                device_id: DeviceId(1),
                interface_id: InterfaceId(1),
                report_id: None,
                report: RawEndpointReport::new(0x81, 1, &[0, 0, 4, 0, 0, 0, 0, 0]).unwrap(),
                standard: Some(keyboard_input(KeyUsage(4))),
            }),
            &mut commands,
        )
        .unwrap();
    assert!(matches!(
        commands.as_slice(),
        [RuntimeCommand::BleCommand(BleTaskCommand::Notify {
            host_id: HostId(1),
            report: BleHidReport::Keyboard(_),
            reason: NotifyReason::Input,
        })]
    ));
}

#[test]
fn button_intent_cycles_wired_and_only_ready_ble_targets() {
    let mut runtime = BridgeRuntime::<4, 1>::new(0);
    let mut commands = heapless::Vec::<RuntimeCommand, 16>::new();
    runtime
        .handle_event::<16, 16>(
            BridgeEvent::WiredAvailabilityChanged {
                availability: crate::output_target::OutputTargetAvailability::Ready,
            },
            &mut commands,
        )
        .unwrap();
    for host_id in [HostId(1), HostId(3)] {
        for event in [
            BridgeEvent::HostConnected { host_id },
            BridgeEvent::HostSecurityChanged {
                host_id,
                encrypted: true,
                bonded: true,
                bond: None,
            },
            BridgeEvent::CccdChanged {
                host_id,
                report: ReportKind::Keyboard,
                enabled: true,
            },
        ] {
            runtime
                .handle_event::<16, 16>(event, &mut commands)
                .unwrap();
        }
    }

    for expected in [
        OutputTarget::Ble(HostId(1)),
        OutputTarget::Ble(HostId(3)),
        OutputTarget::Wired,
    ] {
        runtime
            .handle_input::<16, 16, 2>(
                RuntimeInput::ButtonIntent {
                    intent: ButtonIntent::NextConnectedTarget,
                    now_ms: 100,
                },
                &mut commands,
            )
            .unwrap();
        assert_eq!(runtime.bridge().state().output_target.selected, expected);
    }
}

#[test]
fn button_intent_cycles_linked_wired_and_ble_routes_as_one_computer() {
    let mut runtime = BridgeRuntime::<4, 1>::new(0);
    let mut commands = heapless::Vec::<RuntimeCommand, 16>::new();
    runtime
        .handle_event::<16, 16>(
            BridgeEvent::WiredAvailabilityChanged {
                availability: crate::output_target::OutputTargetAvailability::Ready,
            },
            &mut commands,
        )
        .unwrap();
    for host_id in [HostId(1), HostId(2)] {
        for event in [
            BridgeEvent::HostConnected { host_id },
            BridgeEvent::HostSecurityChanged {
                host_id,
                encrypted: true,
                bonded: true,
                bond: None,
            },
            BridgeEvent::CccdChanged {
                host_id,
                report: ReportKind::Keyboard,
                enabled: true,
            },
        ] {
            runtime
                .handle_event::<16, 16>(event, &mut commands)
                .unwrap();
        }
    }
    runtime
        .handle_input::<16, 16, 2>(
            management_request(
                ManagementCommand::SetWiredHostLink {
                    expected_generation: None,
                    ble_host: Some(HostId(1)),
                },
                1,
            ),
            &mut commands,
        )
        .unwrap();
    assert!(
        commands
            .iter()
            .any(|command| matches!(command, RuntimeCommand::PersistStorage { .. }))
    );
    assert_eq!(
        runtime
            .storage_state()
            .unwrap()
            .presentation
            .wired_ble_host
            .map(|slot| slot.get()),
        Some(1),
    );

    for expected in [OutputTarget::Ble(HostId(2)), OutputTarget::Wired] {
        runtime
            .handle_input::<16, 16, 2>(
                RuntimeInput::ButtonIntent {
                    intent: ButtonIntent::NextConnectedTarget,
                    now_ms: 100,
                },
                &mut commands,
            )
            .unwrap();
        assert_eq!(runtime.bridge().state().output_target.selected, expected);
    }
}

fn attach_input_profile<const HOSTS: usize, const INTERFACES: usize>(
    runtime: &mut BridgeRuntime<HOSTS, INTERFACES>,
    device_id: DeviceId,
    interface_id: InterfaceId,
    instance_hash: u64,
    flags: u8,
) -> InputProfileId {
    let mut commands = heapless::Vec::<RuntimeCommand, 16>::new();
    runtime
        .handle_input::<16, 16, 2>(
            RuntimeInput::BridgeEvent(BridgeEvent::UsbHidInterfaceConnected {
                interface_id,
                device_id,
                led_output: None,
            }),
            &mut commands,
        )
        .unwrap();
    runtime
        .handle_input::<16, 16, 2>(
            RuntimeInput::UsbDeviceMetadataUpdated {
                device_id,
                vendor_id: 0x1234,
                product_id: 0xabcd,
                instance_hash,
                name: FixedName::empty(),
                flags,
            },
            &mut commands,
        )
        .unwrap();
    runtime.input_profile_for_device(device_id).unwrap()
}

#[test]
fn usb_mouse_replug_keeps_connected_hosts_and_defers_profile_persistence() {
    let mut runtime = BridgeRuntime::<2, 2>::new(0);
    let mut commands = heapless::Vec::<RuntimeCommand, 16>::new();
    for host_id in [HostId(1), HostId(2)] {
        runtime
            .handle_event::<16, 16>(BridgeEvent::HostConnected { host_id }, &mut commands)
            .unwrap();
    }
    let mut persistence = StoragePersistence::new(1_000, 5_000);
    let policy = StorageTaskPolicy {
        active_ble_retry_ms: 1_000,
        critical_force_quiesce_ms: 5_000,
    };

    let attach_mouse = |device_id, interface_id| {
        [
            RuntimeInput::BridgeEvent(BridgeEvent::UsbHidInterfaceConnected {
                interface_id,
                device_id,
                led_output: None,
            }),
            RuntimeInput::UsbDeviceMetadataUpdated {
                device_id,
                vendor_id: 0x275d,
                product_id: 0x0a29,
                instance_hash: 7,
                name: FixedName::empty(),
                flags: 0x04,
            },
        ]
    };
    let [attach, identify] = attach_mouse(DeviceId(2), InterfaceId(1));
    let [reattach, reidentify] = attach_mouse(DeviceId(3), InterfaceId(2));
    let detach = RuntimeInput::BridgeEvent(BridgeEvent::UsbDeviceRemoved {
        interface_id: InterfaceId(1),
    });
    for (input, expected_priority) in [
        (attach, None),
        (identify, Some(StoragePersistPriority::Lazy)),
        (detach, Some(StoragePersistPriority::Lazy)),
        (reattach, None),
        (reidentify, None),
    ] {
        runtime
            .handle_input::<16, 16, 2>(input, &mut commands)
            .unwrap();
        let mut staged = commands.iter().filter_map(|command| match command {
            RuntimeCommand::PersistStorage { priority } => Some(*priority),
            _ => None,
        });
        let priority = staged.next();
        assert_eq!(priority, expected_priority);
        assert!(staged.next().is_none());
        if let Some(priority) = priority {
            persistence.stage(runtime.storage_state().unwrap(), priority, 0);
        }
    }

    let host_count = runtime
        .bridge()
        .state()
        .hosts
        .hosts()
        .iter()
        .flatten()
        .filter(|host| host.connected)
        .count();
    assert_eq!(host_count, 2);
    assert_eq!(runtime.input_profiles.profiles().len(), 1);
    assert_eq!(
        policy.evaluate(&persistence, 15_000, host_count),
        StorageTaskAction::DeferForActiveBle { delay_ms: 1_000 }
    );
    assert_eq!(
        policy.evaluate(&persistence, 15_000, 0),
        StorageTaskAction::QuiesceAndPersist { forced: false }
    );
}

#[test]
fn composite_interfaces_share_one_input_profile_and_transform_before_aggregation() {
    let mut runtime = BridgeRuntime::<2, 2>::new(0);
    let first = attach_input_profile(&mut runtime, DeviceId(1), InterfaceId(1), 7, 0x02);
    let second = attach_input_profile(&mut runtime, DeviceId(1), InterfaceId(2), 7, 0x02);
    assert_eq!(first, second);
    let settings = &mut runtime.input_profiles.get_mut(first).unwrap().settings;
    settings.key_corrections[0] = crate::key_mapping::KeyRemap {
        from: KeyUsage(4),
        to: KeyUsage(5),
    };

    let mut frame = keyboard_input(KeyUsage(4));
    frame.interface_id = InterfaceId(2);
    runtime.sync_data_plane();
    runtime
        .process_data_plane(RealtimeInput::Standard(frame), 3, 3)
        .unwrap();
    assert_eq!(
        runtime.bridge.state().data_plane.input.keyboard.keys(),
        &[KeyUsage(5)]
    );
}

fn numbered_usb_keyboard_input(bytes: [u8; 2]) -> RealtimeInput {
    use crate::usb_hid::frame::decode_standard_input_frame;
    use crate::usb_hid::report::{HidReportDescriptor, ReportField, USAGE_PAGE_KEYBOARD};

    let mut descriptor = HidReportDescriptor::<2>::new(true);
    for report_id in [1, 2] {
        descriptor
            .push(ReportField {
                report_id,
                usage_page: USAGE_PAGE_KEYBOARD,
                usage_min: 0,
                usage_max: 0x65,
                array_usage_index: None,
                bit_offset: 0,
                bit_size: 8,
                count: 1,
                flags: 0,
                logical_min: 0,
                logical_max: 0x65,
            })
            .unwrap();
    }
    let device_id = DeviceId(1);
    let interface_id = InterfaceId(1);
    let standard =
        decode_standard_input_frame::<2, 1>(device_id, interface_id, &descriptor, &bytes).unwrap();
    RealtimeInput::RawEndpoint {
        device_id,
        interface_id,
        report_id: Some(crate::ids::ReportId(bytes[0])),
        report: RawEndpointReport::new(0x81, 1, &bytes).unwrap(),
        standard: Some(standard),
    }
}

#[test]
fn numbered_usb_keyboard_reports_release_independently_and_on_disconnect() {
    let mut owner = crate::runtime::owner::DefaultRuntimeOwner::new(0);
    for event in [
        BridgeEvent::WiredAvailabilityChanged {
            availability: OutputTargetAvailability::Ready,
        },
        BridgeEvent::UsbHidInterfaceConnected {
            interface_id: InterfaceId(1),
            device_id: DeviceId(1),
            led_output: None,
        },
    ] {
        owner
            .process_input(RuntimeInput::BridgeEvent(event))
            .unwrap();
    }

    for (bytes, keys, reason) in [
        ([1, 4], [4, 0], NotifyReason::Input),
        ([2, 5], [4, 5], NotifyReason::Input),
        ([1, 0], [5, 0], NotifyReason::InputRelease),
        ([1, 4], [5, 4], NotifyReason::Input),
    ] {
        owner
            .process_realtime(numbered_usb_keyboard_input(bytes))
            .unwrap();
        let [
            DeviceTaskCommand::StandardReport {
                report: crate::reports::StandardHidReport::Keyboard(report),
                reason: actual_reason,
            },
        ] = owner.queues().device.as_slice()
        else {
            panic!("expected one wired keyboard report");
        };
        assert_eq!(report.as_bytes(), &[0, 0, keys[0], keys[1], 0, 0, 0, 0]);
        assert_eq!(*actual_reason, reason);
    }

    let queues = owner
        .process_message(&message::RuntimeInputMessage::Control(
            message::ControlMessage::UsbHidInterfaceDisconnected {
                interface_id: InterfaceId(1),
            },
        ))
        .unwrap();
    assert!(queues.device.iter().any(|command| matches!(
        command,
        DeviceTaskCommand::StandardReport {
            report: crate::reports::StandardHidReport::Keyboard(report),
            reason: NotifyReason::UsbDeviceRemovedRelease,
        } if *report == crate::reports::Keyboard6KroReport::release()
    )));
    let data_plane = &owner.runtime().bridge().state().data_plane;
    assert!(data_plane.input.keyboard.keys().is_empty());
    assert!(
        data_plane
            .input_devices
            .aggregate()
            .keyboard
            .keys()
            .is_empty()
    );
}

#[test]
fn target_switch_releases_and_suppresses_both_numbered_usb_keyboard_reports() {
    let mut runtime = ready_runtime();
    attach_input_profile(&mut runtime, DeviceId(1), InterfaceId(1), 7, 0x02);
    let mut owner = owner::RuntimeOwner::<2, 1, 16, 16, 2, 8, 8, 2, 8>::from_runtime(runtime);
    owner
        .process_input(RuntimeInput::BridgeEvent(BridgeEvent::SelectOutputTarget {
            target: OutputTarget::Wired,
        }))
        .unwrap();
    owner
        .process_input(RuntimeInput::DeviceUsbState(crate::interchip::UsbState {
            attached: true,
            configured: true,
            fallback_active: true,
            healthy: true,
            active_profile_hash: 0,
            error_code: 0,
        }))
        .unwrap();
    for bytes in [[1, 4], [2, 5]] {
        owner
            .process_realtime(numbered_usb_keyboard_input(bytes))
            .unwrap();
    }
    let queues = owner
        .process_input(RuntimeInput::BridgeEvent(BridgeEvent::SelectOutputTarget {
            target: OutputTarget::Ble(HostId(1)),
        }))
        .unwrap();
    assert!(queues.device.iter().any(|command| matches!(
        command,
        DeviceTaskCommand::StandardReport {
            report: crate::reports::StandardHidReport::Keyboard(report),
            reason: NotifyReason::TargetSwitchRelease,
        } if *report == crate::reports::Keyboard6KroReport::release()
    )));

    for (bytes, key) in [
        ([1, 4], 0),
        ([2, 5], 0),
        ([1, 0], 0),
        ([1, 4], 4),
        ([2, 0], 4),
    ] {
        owner
            .process_realtime(numbered_usb_keyboard_input(bytes))
            .unwrap();
        let [
            BleTaskCommand::Notify {
                host_id: HostId(1),
                report: BleHidReport::Keyboard(report),
                ..
            },
        ] = owner.queues().ble.as_slice()
        else {
            panic!("expected one BLE keyboard report");
        };
        assert_eq!(report.as_bytes(), &[0, 0, key, 0, 0, 0, 0, 0]);
    }
}

#[test]
fn devices_with_the_same_profile_keep_separate_mouse_remainders() {
    let mut runtime = BridgeRuntime::<2, 2>::new(0);
    let mut commands = heapless::Vec::<RuntimeCommand, 8>::new();
    runtime
        .handle_event::<8, 8>(
            BridgeEvent::WiredAvailabilityChanged {
                availability: OutputTargetAvailability::Ready,
            },
            &mut commands,
        )
        .unwrap();
    let profile = attach_input_profile(&mut runtime, DeviceId(1), InterfaceId(1), 7, 0x04);
    assert_eq!(
        attach_input_profile(&mut runtime, DeviceId(2), InterfaceId(2), 7, 0x04),
        profile
    );
    runtime
        .input_profiles
        .get_mut(profile)
        .unwrap()
        .settings
        .mouse_sensitivity_percent = 50;

    for (id, report_count) in [(1, 0), (2, 0), (1, 1), (2, 1)] {
        let frame = crate::input::StandardInputFrame {
            device_id: DeviceId(id),
            interface_id: InterfaceId(id),
            keyboard: None,
            mouse: Some(crate::input::MouseFrame {
                buttons: crate::input::MouseButtons::empty(),
                movement: crate::input::MouseMovement {
                    x: 1,
                    y: 0,
                    wheel: 0,
                    pan: 0,
                },
            }),
            consumer: None,
        };
        let DataPlaneOutput::Standard { reports, .. } = runtime
            .process_data_plane(RealtimeInput::Standard(frame), 3, 3)
            .unwrap()
        else {
            panic!("expected wired reports");
        };
        assert_eq!(reports.len(), report_count);
    }
}

#[test]
fn wired_raw_and_normalized_input_share_mapping_and_suppression() {
    let mut runtime = BridgeRuntime::<2, 2>::new(0);
    let mut commands = heapless::Vec::<RuntimeCommand, 16>::new();
    runtime
        .handle_input::<16, 16, 2>(
            management_request(
                ManagementCommand::SelectOutputTarget(ManagementOutputTarget::Wired),
                0,
            ),
            &mut commands,
        )
        .unwrap();
    runtime
        .handle_input::<16, 16, 2>(
            RuntimeInput::DeviceUsbState(crate::interchip::UsbState {
                attached: true,
                configured: true,
                fallback_active: true,
                healthy: true,
                active_profile_hash: 0,
                error_code: 0,
            }),
            &mut commands,
        )
        .unwrap();
    runtime
        .handle_event::<16, 16>(
            BridgeEvent::WiredAvailabilityChanged {
                availability: OutputTargetAvailability::Ready,
            },
            &mut commands,
        )
        .unwrap();
    let profile = attach_input_profile(&mut runtime, DeviceId(1), InterfaceId(1), 9, 0x02);
    let settings = &mut runtime.input_profiles.get_mut(profile).unwrap().settings;
    settings.key_corrections[0] = crate::key_mapping::KeyRemap {
        from: KeyUsage(4),
        to: KeyUsage(5),
    };
    runtime.wired_mapping.key_remaps[0] = crate::key_mapping::KeyRemap {
        from: KeyUsage(5),
        to: KeyUsage(6),
    };

    runtime.sync_data_plane();
    let mut injected = runtime.clone();
    let mut frame = keyboard_input(KeyUsage(4));
    let pressed = frame;
    frame.keyboard = Some(crate::input::KeyboardFrame::new(
        crate::input::ModifierState::empty(),
    ));
    for (standard, expected_keys) in [(pressed, &[KeyUsage(6)][..]), (frame, &[][..])] {
        let raw = RealtimeInput::RawEndpoint {
            device_id: standard.device_id,
            interface_id: standard.interface_id,
            report_id: None,
            report: crate::interchip::RawEndpointReport::new(0x81, 1, &[0]).unwrap(),
            standard: Some(standard),
        };
        let actual = runtime.process_data_plane(raw, 3, 3).unwrap();
        assert!(matches!(
            actual,
            DataPlaneOutput::Standard {
                route: ActiveRoute::Wired,
                ..
            }
        ));
        assert_eq!(
            actual,
            injected
                .process_data_plane(RealtimeInput::Standard(standard), 3, 3)
                .unwrap(),
        );
        assert_eq!(runtime, injected);
        assert_eq!(
            runtime.bridge.state().data_plane.input.keyboard.keys(),
            expected_keys
        );
    }

    let input = keyboard_input(KeyUsage(4));
    runtime
        .process_data_plane(RealtimeInput::Standard(input), 3, 3)
        .unwrap();
    assert_eq!(
        runtime.bridge.state().data_plane.input.keyboard.keys(),
        &[KeyUsage(6)]
    );

    runtime
        .handle_input::<16, 16, 2>(
            management_request(
                ManagementCommand::SetSetting {
                    expected_generation: None,
                    id: SettingId::DestinationKeyboardLayout,
                    target: SettingTarget::Destination(OutputTarget::Wired),
                    value: crate::key_mapping::HostKeyboardLayout::Us as i32,
                },
                10,
            ),
            &mut commands,
        )
        .unwrap();
    assert!(commands.iter().any(|command| matches!(
        command,
        RuntimeCommand::DeviceCommand(DeviceTaskCommand::StandardReport {
            report: crate::reports::StandardHidReport::Keyboard(report),
            reason: NotifyReason::UsbDeviceRemovedRelease,
        }) if report.as_bytes() == &[0; 8]
    )));
    assert_eq!(
        runtime
            .storage_state()
            .unwrap()
            .wired_mapping
            .keyboard_layout,
        crate::key_mapping::HostKeyboardLayout::Us
    );
    runtime
        .process_data_plane(RealtimeInput::Standard(input), 3, 3)
        .unwrap();
    assert!(
        runtime
            .bridge
            .state()
            .data_plane
            .input
            .keyboard
            .keys()
            .is_empty()
    );

    runtime
        .handle_event::<16, 16>(
            BridgeEvent::UsbDeviceRemoved {
                interface_id: InterfaceId(1),
            },
            &mut commands,
        )
        .unwrap();
    attach_input_profile(&mut runtime, DeviceId(1), InterfaceId(1), 9, 0x02);
    runtime
        .process_data_plane(RealtimeInput::Standard(input), 3, 3)
        .unwrap();
    assert_eq!(
        runtime.bridge.state().data_plane.input.keyboard.keys(),
        &[KeyUsage(6)]
    );

    runtime.mirror.presentation_transition_pending = true;
    runtime.sync_data_plane();
    assert_eq!(
        runtime.bridge.state().data_plane.route(),
        ActiveRoute::Transitioning
    );
}

#[test]
fn keyboard_mapping_combines_physical_layout_with_active_destination() {
    let mut runtime = BridgeRuntime::<2, 2>::new(0);
    let mut commands = heapless::Vec::<RuntimeCommand, 16>::new();
    for event in [
        BridgeEvent::HostConnected { host_id: HostId(1) },
        BridgeEvent::HostSecurityChanged {
            host_id: HostId(1),
            encrypted: true,
            bonded: true,
            bond: None,
        },
        BridgeEvent::CccdChanged {
            host_id: HostId(1),
            report: ReportKind::Keyboard,
            enabled: true,
        },
        BridgeEvent::SelectOutputTarget {
            target: crate::output_target::OutputTarget::Ble(HostId(1)),
        },
    ] {
        runtime
            .handle_event::<16, 16>(event, &mut commands)
            .unwrap();
    }
    runtime
        .handle_event::<16, 16>(
            BridgeEvent::SelectOutputTarget {
                target: OutputTarget::Ble(HostId(1)),
            },
            &mut commands,
        )
        .unwrap();
    let profile = attach_input_profile(&mut runtime, DeviceId(1), InterfaceId(1), 7, 0x02);
    runtime
        .input_profiles
        .get_mut(profile)
        .unwrap()
        .settings
        .physical_layout = crate::key_mapping::PhysicalKeyboardLayout::JapaneseJis;
    runtime
        .bridge
        .host_mapping_mut(HostId(1))
        .unwrap()
        .keyboard_layout = crate::key_mapping::HostKeyboardLayout::Us;

    runtime.sync_data_plane();
    runtime
        .process_data_plane(
            RealtimeInput::Standard(keyboard_input(KeyUsage(0x89))),
            3,
            3,
        )
        .unwrap();
    assert_eq!(
        runtime.bridge.state().data_plane.input.keyboard.keys(),
        &[KeyUsage(0x35)]
    );
}

#[test]
fn destination_setting_is_persisted_and_releases_current_input() {
    let mut runtime = BridgeRuntime::<2, 2>::new(0);
    let mut commands = heapless::Vec::<RuntimeCommand, 16>::new();
    for event in [
        BridgeEvent::HostConnected { host_id: HostId(1) },
        BridgeEvent::HostSecurityChanged {
            host_id: HostId(1),
            encrypted: true,
            bonded: true,
            bond: None,
        },
        BridgeEvent::CccdChanged {
            host_id: HostId(1),
            report: ReportKind::Keyboard,
            enabled: true,
        },
        BridgeEvent::SelectOutputTarget {
            target: crate::output_target::OutputTarget::Ble(HostId(1)),
        },
    ] {
        runtime
            .handle_event::<16, 16>(event, &mut commands)
            .unwrap();
    }
    attach_input_profile(&mut runtime, DeviceId(1), InterfaceId(1), 8, 0x02);
    runtime
        .handle_input::<16, 16, 2>(
            RuntimeInput::BridgeEvent(BridgeEvent::InputFrame(crate::input::InputFrame::Standard(
                keyboard_input(KeyUsage(4)),
            ))),
            &mut commands,
        )
        .unwrap();

    runtime
        .handle_input::<16, 16, 2>(
            management_request(
                ManagementCommand::SetSetting {
                    expected_generation: None,
                    id: SettingId::DestinationKeyboardLayout,
                    target: SettingTarget::Destination(OutputTarget::Ble(HostId(1))),
                    value: 1,
                },
                10,
            ),
            &mut commands,
        )
        .unwrap();

    assert!(
        runtime
            .bridge
            .state()
            .data_plane
            .input
            .keyboard
            .keys()
            .is_empty()
    );
    assert!(commands.iter().any(|command| matches!(
        command,
        RuntimeCommand::PersistStorage {
            priority: StoragePersistPriority::Critical
        }
    )));
    let snapshot = runtime.storage_state().unwrap();
    assert_eq!(
        snapshot.hosts()[0].mapping.keyboard_layout,
        crate::key_mapping::HostKeyboardLayout::Us
    );

    runtime
        .handle_input::<16, 16, 2>(
            RuntimeInput::BridgeEvent(BridgeEvent::InputFrame(crate::input::InputFrame::Standard(
                keyboard_input(KeyUsage(4)),
            ))),
            &mut commands,
        )
        .unwrap();
    assert!(
        runtime
            .bridge
            .state()
            .data_plane
            .input
            .keyboard
            .keys()
            .is_empty()
    );

    let mut released = keyboard_input(KeyUsage(4));
    released.keyboard = Some(KeyboardFrame::new(ModifierState::empty()));
    runtime
        .handle_input::<16, 16, 2>(
            RuntimeInput::BridgeEvent(BridgeEvent::InputFrame(crate::input::InputFrame::Standard(
                released,
            ))),
            &mut commands,
        )
        .unwrap();
    runtime
        .handle_input::<16, 16, 2>(
            RuntimeInput::BridgeEvent(BridgeEvent::InputFrame(crate::input::InputFrame::Standard(
                keyboard_input(KeyUsage(4)),
            ))),
            &mut commands,
        )
        .unwrap();
    assert_eq!(
        runtime.bridge.state().data_plane.input.keyboard.keys(),
        &[KeyUsage(4)]
    );
}

#[test]
fn destination_remap_releases_multiple_keyboards_in_one_report() {
    let mut runtime = BridgeRuntime::<2, 2>::new(0);
    let mut setup = heapless::Vec::<RuntimeCommand, 8>::new();
    for event in [
        BridgeEvent::HostConnected { host_id: HostId(1) },
        BridgeEvent::HostSecurityChanged {
            host_id: HostId(1),
            encrypted: true,
            bonded: true,
            bond: None,
        },
        BridgeEvent::CccdChanged {
            host_id: HostId(1),
            report: ReportKind::Keyboard,
            enabled: true,
        },
        BridgeEvent::SelectOutputTarget {
            target: crate::output_target::OutputTarget::Ble(HostId(1)),
        },
    ] {
        runtime.handle_event::<8, 8>(event, &mut setup).unwrap();
    }
    for id in [1, 2] {
        attach_input_profile(
            &mut runtime,
            DeviceId(id),
            InterfaceId(id),
            u64::from(id),
            0x02,
        );
        let mut frame = keyboard_input(KeyUsage(3 + id));
        frame.device_id = DeviceId(id);
        frame.interface_id = InterfaceId(id);
        runtime
            .handle_realtime_input::<8, 8>(RealtimeInput::Standard(frame), &mut setup)
            .unwrap();
    }

    let mut commands = heapless::Vec::<RuntimeCommand, 3>::new();
    runtime
        .handle_input::<3, 8, 2>(
            management_request(
                ManagementCommand::SetSetting {
                    expected_generation: None,
                    id: SettingId::DestinationKeyboardLayout,
                    target: SettingTarget::Destination(OutputTarget::Ble(HostId(1))),
                    value: crate::key_mapping::HostKeyboardLayout::Us as i32,
                },
                1,
            ),
            &mut commands,
        )
        .unwrap();

    assert!(matches!(commands.as_slice(), [
        RuntimeCommand::BleCommand(BleTaskCommand::Notify { report: BleHidReport::Keyboard(report), .. }),
        RuntimeCommand::PersistStorage { .. },
        RuntimeCommand::ManagementResponse { .. },
    ] if *report == BleKeyboard6KroReport::release()));
}

#[test]
fn unchanged_destination_metadata_does_not_write_flash() {
    let mut runtime = BridgeRuntime::<2, 2>::new(0);
    let mut commands = heapless::Vec::<RuntimeCommand, 8>::new();
    runtime
        .handle_event::<8, 8>(
            BridgeEvent::HostConnected { host_id: HostId(1) },
            &mut commands,
        )
        .unwrap();
    commands.clear();

    runtime
        .handle_input::<8, 8, 2>(
            management_request(
                ManagementCommand::SetSetting {
                    expected_generation: None,
                    id: SettingId::DestinationPlatform,
                    target: SettingTarget::Destination(OutputTarget::Ble(HostId(1))),
                    value: crate::key_mapping::HostPlatform::Generic as i32,
                },
                11,
            ),
            &mut commands,
        )
        .unwrap();

    assert_eq!(management_response(&commands).result, ManagementResult::Ok);
    assert!(
        !commands
            .iter()
            .any(|command| matches!(command, RuntimeCommand::PersistStorage { .. }))
    );
}

#[test]
fn destination_platform_metadata_does_not_interrupt_current_input() {
    let mut runtime = BridgeRuntime::<2, 2>::new(0);
    let mut commands = heapless::Vec::<RuntimeCommand, 16>::new();
    for event in [
        BridgeEvent::HostConnected { host_id: HostId(1) },
        BridgeEvent::HostSecurityChanged {
            host_id: HostId(1),
            encrypted: true,
            bonded: true,
            bond: None,
        },
        BridgeEvent::CccdChanged {
            host_id: HostId(1),
            report: ReportKind::Keyboard,
            enabled: true,
        },
        BridgeEvent::SelectOutputTarget {
            target: crate::output_target::OutputTarget::Ble(HostId(1)),
        },
    ] {
        runtime
            .handle_event::<16, 16>(event, &mut commands)
            .unwrap();
    }
    attach_input_profile(&mut runtime, DeviceId(1), InterfaceId(1), 9, 0x02);
    runtime
        .handle_input::<16, 16, 2>(
            RuntimeInput::BridgeEvent(BridgeEvent::InputFrame(crate::input::InputFrame::Standard(
                keyboard_input(KeyUsage(4)),
            ))),
            &mut commands,
        )
        .unwrap();
    commands.clear();

    runtime
        .handle_input::<16, 16, 2>(
            management_request(
                ManagementCommand::SetSetting {
                    expected_generation: None,
                    id: SettingId::DestinationPlatform,
                    target: SettingTarget::Destination(OutputTarget::Ble(HostId(1))),
                    value: crate::key_mapping::HostPlatform::MacOs as i32,
                },
                12,
            ),
            &mut commands,
        )
        .unwrap();

    assert_eq!(
        runtime.bridge.state().data_plane.input.keyboard.keys(),
        &[KeyUsage(4)]
    );
    assert!(
        commands
            .iter()
            .any(|command| matches!(command, RuntimeCommand::PersistStorage { .. }))
    );
}

#[test]
fn f14_shortcut_cycles_ready_targets_from_a_composite_usb_device() {
    for (linked, paused, targets) in [
        (
            None,
            None,
            &[
                OutputTarget::Ble(HostId(1)),
                OutputTarget::Ble(HostId(2)),
                OutputTarget::Wired,
            ][..],
        ),
        (
            Some(HostId(1)),
            None,
            &[OutputTarget::Ble(HostId(2)), OutputTarget::Wired][..],
        ),
        (
            None,
            Some(HostId(2)),
            &[OutputTarget::Ble(HostId(1)), OutputTarget::Wired][..],
        ),
    ] {
        exercise_usb_f14_shortcut(linked, paused, targets, false);
    }
}

#[test]
fn f14_shortcut_works_on_the_first_press_after_a_destination_mapping_change() {
    exercise_usb_f14_shortcut(None, None, &[OutputTarget::Ble(HostId(1))], true);
}

fn exercise_usb_f14_shortcut(
    linked: Option<HostId>,
    paused: Option<HostId>,
    targets: &[OutputTarget],
    change_mapping: bool,
) {
    use crate::usb_hid::{frame::decode_standard_input_frame, test_fixtures};

    let mut runtime = DefaultBridgeRuntime::new(0);
    let device_id = DeviceId(2);
    let interface_id = InterfaceId(2);
    attach_input_profile(&mut runtime, device_id, InterfaceId(1), 9, 0x04);
    let profile = attach_input_profile(&mut runtime, device_id, interface_id, 9, 0x02);
    attach_input_profile(&mut runtime, device_id, InterfaceId(3), 9, 0x08);
    let other_profile = attach_input_profile(&mut runtime, DeviceId(3), InterfaceId(4), 10, 0x02);
    let mut owner = crate::runtime::owner::DefaultRuntimeOwner::from_runtime(runtime);
    let wired_ready = || {
        RuntimeInput::DeviceUsbState(crate::interchip::UsbState {
            attached: true,
            configured: true,
            fallback_active: true,
            healthy: true,
            active_profile_hash: 0,
            error_code: 0,
        })
    };
    owner.process_input(wired_ready()).unwrap();
    for host_id in [HostId(1), HostId(2)] {
        for event in [
            BridgeEvent::HostConnected { host_id },
            BridgeEvent::HostSecurityChanged {
                host_id,
                encrypted: true,
                bonded: true,
                bond: None,
            },
            BridgeEvent::CccdChanged {
                host_id,
                report: ReportKind::Keyboard,
                enabled: true,
            },
        ] {
            owner
                .process_input(RuntimeInput::BridgeEvent(event))
                .unwrap();
        }
    }
    owner
        .process_input(management_request(
            ManagementCommand::SetWiredHostLink {
                expected_generation: None,
                ble_host: linked,
            },
            1,
        ))
        .unwrap();
    if let Some(host_id) = paused {
        owner
            .process_input(management_request(
                ManagementCommand::DisconnectHost(host_id),
                6,
            ))
            .unwrap();
    }
    let set_f14 = |profile, request_id| {
        management_request(
            ManagementCommand::SetSetting {
                expected_generation: None,
                id: SettingId::TargetSwitchShortcut,
                target: SettingTarget::Input(profile),
                value: 0x69,
            },
            request_id,
        )
    };
    let descriptor = test_fixtures::composite_report_id_descriptor();
    let input = |key| {
        let bytes = test_fixtures::keyboard_report(0, key, 0);
        let standard =
            decode_standard_input_frame::<8, 8>(device_id, interface_id, &descriptor, &bytes)
                .unwrap();
        RealtimeInput::RawEndpoint {
            device_id,
            interface_id,
            report_id: Some(crate::ids::ReportId(1)),
            report: crate::interchip::RawEndpointReport::new(0x81, 1, &bytes).unwrap(),
            standard: Some(standard),
        }
    };
    owner.process_input(set_f14(other_profile, 2)).unwrap();
    assert_eq!(
        owner
            .queues()
            .device
            .iter()
            .find_map(|command| match command {
                DeviceTaskCommand::ManagementResponse(response) => Some(response.result),
                _ => None,
            })
            .unwrap(),
        ManagementResult::Ok
    );
    owner.process_realtime(input(0x69)).unwrap();
    assert_eq!(
        owner.runtime().bridge.state().output_target.selected,
        OutputTarget::Wired
    );
    owner.process_realtime(input(0)).unwrap();
    owner.process_input(set_f14(profile, 3)).unwrap();
    assert_eq!(
        owner
            .queues()
            .device
            .iter()
            .find_map(|command| match command {
                DeviceTaskCommand::ManagementResponse(response) => Some(response.result),
                _ => None,
            })
            .unwrap(),
        ManagementResult::Ok
    );
    if change_mapping {
        owner
            .process_input(management_request(
                ManagementCommand::SetSetting {
                    expected_generation: None,
                    id: SettingId::DestinationKeyboardLayout,
                    target: SettingTarget::Destination(OutputTarget::Wired),
                    value: crate::key_mapping::HostKeyboardLayout::Us as i32,
                },
                4,
            ))
            .unwrap();
    }

    let mut previous = OutputTarget::Wired;
    for &target in targets {
        assert_eq!(
            owner.runtime().bridge.state().output_target.active,
            Some(previous)
        );
        owner.process_realtime(input(0x69)).unwrap();
        assert_eq!(
            owner.runtime().bridge.state().output_target.selected,
            target
        );
        let queues = owner.queues();
        match previous {
            OutputTarget::Wired => assert!(queues.device.iter().any(|command| matches!(
                command,
                DeviceTaskCommand::StandardReport { reason: NotifyReason::TargetSwitchRelease, .. }
            ))),
            OutputTarget::Ble(host_id) => assert!(queues.ble.iter().any(|command| matches!(
                command,
                BleTaskCommand::Notify { host_id: old_host, reason: NotifyReason::TargetSwitchRelease, .. }
                if *old_host == host_id
            ))),
        }
        assert!(queues.ble.iter().all(|command| !matches!(
            command,
            BleTaskCommand::Notify { report: BleHidReport::Keyboard(report), .. }
            if *report != BleKeyboard6KroReport::release()
        )));
        assert!(!queues.status.is_empty());
        assert!(owner.pending_storage_snapshot().unwrap().is_some());
        owner.process_input(wired_ready()).unwrap();
        if change_mapping {
            owner
                .process_input(management_request(
                    ManagementCommand::SetSetting {
                        expected_generation: None,
                        id: SettingId::DestinationKeyboardLayout,
                        target: SettingTarget::Destination(OutputTarget::Wired),
                        value: crate::key_mapping::HostKeyboardLayout::Passthrough as i32,
                    },
                    5,
                ))
                .unwrap();
        }
        owner.process_realtime(input(0x69)).unwrap();
        assert_eq!(
            owner.runtime().bridge.state().output_target.active,
            Some(target)
        );
        assert!(owner.pending_storage_snapshot().unwrap().is_none());
        owner.process_realtime(input(0)).unwrap();
        previous = target;
    }
}

#[test]
fn keyboard_shortcut_releases_old_target_and_never_forwards_trigger_chord() {
    let mut runtime = BridgeRuntime::<2, 2>::new(0);
    let mut commands = heapless::Vec::<RuntimeCommand, 16>::new();
    for host_id in [HostId(1), HostId(2)] {
        for event in [
            BridgeEvent::HostConnected { host_id },
            BridgeEvent::HostSecurityChanged {
                host_id,
                encrypted: true,
                bonded: true,
                bond: None,
            },
            BridgeEvent::CccdChanged {
                host_id,
                report: ReportKind::Keyboard,
                enabled: true,
            },
        ] {
            runtime
                .handle_event::<16, 16>(event, &mut commands)
                .unwrap();
        }
    }
    runtime
        .handle_event::<16, 16>(
            BridgeEvent::SelectOutputTarget {
                target: crate::output_target::OutputTarget::Ble(HostId(1)),
            },
            &mut commands,
        )
        .unwrap();
    let profile = attach_input_profile(&mut runtime, DeviceId(1), InterfaceId(1), 9, 0x02);
    runtime
        .input_profiles
        .get_mut(profile)
        .unwrap()
        .settings
        .target_switch_shortcut = crate::settings::KeyboardShortcut::new(
        crate::input::ModifierState::LEFT_CTRL,
        KeyUsage(0x0e),
    )
    .unwrap();

    let mut keyboard = crate::input::KeyboardFrame::new(crate::input::ModifierState::LEFT_CTRL);
    keyboard.push_key(KeyUsage(0x0e)).unwrap();
    let mut frame = keyboard_input(KeyUsage(0x0e));
    frame.keyboard = Some(keyboard);
    runtime
        .handle_input::<16, 16, 2>(
            RuntimeInput::BridgeEvent(BridgeEvent::InputFrame(crate::input::InputFrame::Standard(
                frame,
            ))),
            &mut commands,
        )
        .unwrap();

    assert!(commands.iter().all(|command| !matches!(
        command,
        RuntimeCommand::BleCommand(BleTaskCommand::Notify {
            report: BleHidReport::Keyboard(report),
            ..
        }) if *report != BleKeyboard6KroReport::release()
    )));
    runtime
        .handle_input::<16, 16, 2>(RuntimeInput::Tick { now_ms: 20 }, &mut commands)
        .unwrap();
    assert_eq!(
        runtime.bridge.state().hosts.active_target(),
        Some(HostId(2))
    );
    assert!(
        runtime
            .bridge
            .state()
            .data_plane
            .input
            .keyboard
            .keys()
            .is_empty()
    );
}

#[test]
fn management_status_events_fan_out_to_every_connected_host() {
    let mut snapshot = StatusSnapshot::empty();
    snapshot.connected_hosts = 0b1011;
    let mut hosts = heapless::Vec::<HostId, 4>::new();
    snapshot.for_each_connected_host(|host| hosts.push(host).unwrap());
    assert_eq!(hosts.as_slice(), &[HostId(1), HostId(2), HostId(4)]);
}

#[test]
fn input_setting_change_releases_held_state_and_resets_the_device() {
    let mut runtime = BridgeRuntime::<2, 2>::new(0);
    let mut commands = heapless::Vec::<RuntimeCommand, 16>::new();
    for event in [
        BridgeEvent::HostConnected { host_id: HostId(1) },
        BridgeEvent::HostSecurityChanged {
            host_id: HostId(1),
            encrypted: true,
            bonded: true,
            bond: None,
        },
        BridgeEvent::CccdChanged {
            host_id: HostId(1),
            report: ReportKind::Keyboard,
            enabled: true,
        },
        BridgeEvent::SelectOutputTarget {
            target: crate::output_target::OutputTarget::Ble(HostId(1)),
        },
    ] {
        runtime
            .handle_event::<16, 16>(event, &mut commands)
            .unwrap();
    }
    let profile = attach_input_profile(&mut runtime, DeviceId(1), InterfaceId(1), 8, 0x02);
    runtime
        .handle_input::<16, 16, 2>(
            RuntimeInput::BridgeEvent(BridgeEvent::InputFrame(crate::input::InputFrame::Standard(
                keyboard_input(KeyUsage(4)),
            ))),
            &mut commands,
        )
        .unwrap();
    assert_eq!(
        runtime.bridge.state().data_plane.input.keyboard.keys(),
        &[KeyUsage(4)]
    );

    runtime
        .handle_input::<16, 16, 2>(
            management_request(
                ManagementCommand::SetSetting {
                    expected_generation: None,
                    id: SettingId::PhysicalKeyboardLayout,
                    target: SettingTarget::Input(profile),
                    value: 1,
                },
                9,
            ),
            &mut commands,
        )
        .unwrap();

    assert!(
        runtime
            .bridge
            .state()
            .data_plane
            .input
            .keyboard
            .keys()
            .is_empty()
    );
    assert!(commands.iter().any(|command| matches!(
        command,
        RuntimeCommand::BleCommand(BleTaskCommand::Notify {
            report: BleHidReport::Keyboard(report),
            reason: NotifyReason::UsbDeviceRemovedRelease,
            ..
        }) if report == &BleKeyboard6KroReport::release()
    )));
}

#[test]
fn notify_timeout_is_counted_once_in_each_applicable_counter() {
    let mut runtime = BridgeRuntime::<1, 0>::new(0);
    runtime.apply_diagnostics_event(RuntimeDiagnosticsEvent::BleNotifyTimedOut {
        critical_release: true,
    });

    assert_eq!(
        runtime
            .diagnostics_state
            .diagnostics
            .ble_notify_failure_count,
        1
    );
    assert_eq!(runtime.diagnostics_state.counters.ble_notify_timeouts, 1);
    assert_eq!(
        runtime.diagnostics_state.counters.critical_release_failures,
        1
    );
    assert_eq!(runtime.diagnostics_state.counters.ble_notify_dropped, 0);

    runtime.apply_diagnostics_event(RuntimeDiagnosticsEvent::BleNotifyFailed);
    assert_eq!(
        runtime
            .diagnostics_state
            .diagnostics
            .ble_notify_failure_count,
        2
    );
    assert_eq!(runtime.diagnostics_state.counters.ble_notify_dropped, 1);
}

#[test]
fn tick_pending_coalesces_duplicates_and_rearms_after_processing() {
    let pending = RuntimeTickPending::new();
    assert!(pending.try_mark_pending());
    assert!(pending.is_pending());
    for _ in 0..100 {
        assert!(!pending.try_mark_pending());
    }
    pending.mark_processed();
    assert!(pending.try_mark_pending());
}

#[test]
fn runtime_owns_pairing_timeout_from_button_intent() {
    let mut runtime = BridgeRuntime::<2, 1>::new(0);
    let mut commands = heapless::Vec::<RuntimeCommand, 8>::new();

    runtime
        .handle_input::<8, 8, 2>(
            RuntimeInput::BridgeEvent(BridgeEvent::SelectOutputTarget {
                target: crate::output_target::OutputTarget::Ble(HostId(2)),
            }),
            &mut commands,
        )
        .unwrap();

    runtime
        .handle_input::<8, 8, 2>(
            RuntimeInput::ButtonIntent {
                intent: ButtonIntent::EnterPairingMode,
                now_ms: 1_000,
            },
            &mut commands,
        )
        .unwrap();
    assert_eq!(
        runtime.pairing_mode(),
        Some(PairingSession {
            host_id: HostId(2),
            deadline_ms: 61_000,
        })
    );
    assert!(commands.iter().any(|command| matches!(
        command,
        RuntimeCommand::BleCommand(BleTaskCommand::AllowPairing { host_id: HostId(2) })
    )));

    runtime
        .handle_input::<8, 8, 2>(RuntimeInput::Tick { now_ms: 60_999 }, &mut commands)
        .unwrap();
    assert!(commands.is_empty());
    assert!(runtime.pairing_mode().is_some());

    runtime
        .handle_input::<8, 8, 2>(RuntimeInput::Tick { now_ms: 61_000 }, &mut commands)
        .unwrap();
    assert!(commands.iter().any(|command| matches!(
        command,
        RuntimeCommand::BleCommand(BleTaskCommand::RejectPairing { host_id: HostId(2) })
    )));
    assert_eq!(runtime.pairing_mode(), None);
}

#[test]
fn replacing_pairing_session_uses_the_new_hosts_deadline() {
    let mut owner = crate::runtime::owner::DefaultRuntimeOwner::new(0);
    let request = |host, now_ms| RuntimeInput::ManagementRequest {
        destination: ManagementDestination::DebugSerial,
        request: ManagementRequest {
            request_id: 1,
            command: ManagementCommand::StartPairing(host),
        },
        now_ms,
    };
    owner.process_input(request(HostId(1), 1_000)).unwrap();
    let queues = owner.process_input(request(HostId(2), 2_000)).unwrap();
    assert_eq!(
        queues.ble.as_slice(),
        &[
            BleTaskCommand::RejectPairing { host_id: HostId(1) },
            BleTaskCommand::AllowPairing { host_id: HostId(2) },
        ],
    );
    assert!(
        owner
            .process_input(RuntimeInput::Tick { now_ms: 61_000 })
            .unwrap()
            .ble
            .is_empty()
    );
    assert_eq!(
        owner.runtime().bridge().state().pairing,
        Some(PairingSession {
            host_id: HostId(2),
            deadline_ms: 62_000
        }),
    );
    assert_eq!(
        owner
            .process_input(RuntimeInput::Tick { now_ms: 62_000 })
            .unwrap()
            .ble
            .as_slice(),
        &[BleTaskCommand::RejectPairing { host_id: HostId(2) }],
    );
    assert_eq!(owner.runtime().bridge().state().pairing, None);
}

#[test]
fn successful_bond_closes_runtime_pairing_window() {
    let mut runtime = BridgeRuntime::<2, 1>::new(0);
    let mut commands = heapless::Vec::<RuntimeCommand, 8>::new();
    runtime
        .handle_input::<8, 8, 2>(
            RuntimeInput::BridgeEvent(control::start_pairing_event(HostId(1), 0)),
            &mut commands,
        )
        .unwrap();

    runtime
        .handle_input::<8, 8, 2>(
            RuntimeInput::BridgeEvent(BridgeEvent::HostSecurityChanged {
                host_id: HostId(1),
                encrypted: true,
                bonded: true,
                bond: None,
            }),
            &mut commands,
        )
        .unwrap();

    assert_eq!(runtime.pairing_mode(), None);
    assert!(commands.iter().any(|command| matches!(
        command,
        RuntimeCommand::BleCommand(BleTaskCommand::RejectPairing { host_id: HostId(1) })
    )));
}

#[test]
fn long_press_pairs_first_unregistered_host_without_replacing_active_bond() {
    let mut runtime = BridgeRuntime::<4, 1>::new(0);
    let mut commands = heapless::Vec::<RuntimeCommand, 8>::new();
    let mut storage = StorageState::new(2);
    storage.last_active_host = Some(HostId(1));
    storage
        .push_host(StoredHostProfile {
            bond_generation: None,
            automatic_name: false,
            host_id: HostId(1),
            bonded: true,
            reconnect_paused: false,
            keyboard_cccd_enabled: true,
            mouse_cccd_enabled: false,
            consumer_cccd_enabled: false,
            keyboard_output_cccd_enabled: false,
            name: FixedName::empty(),
            bond: None,
            mapping: DestinationMappingSettings::DEFAULT,
        })
        .unwrap();
    runtime
        .restore_storage_state::<8>(&storage, &mut commands)
        .unwrap();

    runtime
        .handle_input::<8, 8, 2>(
            RuntimeInput::ButtonIntent {
                intent: ButtonIntent::EnterPairingMode,
                now_ms: 1_000,
            },
            &mut commands,
        )
        .unwrap();

    assert_eq!(
        runtime.pairing_mode(),
        Some(PairingSession {
            host_id: HostId(2),
            deadline_ms: 61_000,
        })
    );
    assert!(commands.iter().any(|command| matches!(
        command,
        RuntimeCommand::BleCommand(BleTaskCommand::AllowPairing { host_id: HostId(2) })
    )));
}

#[test]
fn default_runtime_capacities_cover_worst_case_target_switch_commands() {
    assert_eq!(
        DEFAULT_RUNTIME_CAPACITIES,
        RuntimeCapacities {
            hosts: STORED_HOSTS_MAX,
            usb_interfaces: 8,
            bridge_actions: RUNTIME_BRIDGE_ACTION_CAPACITY,
            commands: RUNTIME_COMMAND_CAPACITY,
            ble_events: 2,
            input_queue: 16,
            ble_command_queue: RUNTIME_BLE_COMMAND_QUEUE_CAPACITY,
            usb_command_queue: RUNTIME_USB_COMMAND_QUEUE_CAPACITY,
            storage_command_queue: RUNTIME_STORAGE_COMMAND_QUEUE_CAPACITY,
            status_command_queue: RUNTIME_STATUS_COMMAND_QUEUE_CAPACITY,
        }
    );

    let mut runtime = DefaultBridgeRuntime::new(0);
    let mut commands = RuntimeCommandVec::new();

    runtime
        .handle_default_input(
            RuntimeInput::BridgeEvent(BridgeEvent::SelectOutputTarget {
                target: crate::output_target::OutputTarget::Ble(HostId(1)),
            }),
            &mut commands,
        )
        .unwrap();
    runtime
        .handle_default_input(
            RuntimeInput::BridgeEvent(BridgeEvent::HostConnected { host_id: HostId(1) }),
            &mut commands,
        )
        .unwrap();
    runtime
        .handle_default_input(
            RuntimeInput::BridgeEvent(BridgeEvent::HostSecurityChanged {
                host_id: HostId(1),
                encrypted: true,
                bonded: true,
                bond: None,
            }),
            &mut commands,
        )
        .unwrap();
    for report in [
        ReportKind::Keyboard,
        ReportKind::Mouse,
        ReportKind::Consumer,
        ReportKind::KeyboardOutput,
    ] {
        runtime
            .handle_default_input(
                RuntimeInput::BridgeEvent(BridgeEvent::CccdChanged {
                    host_id: HostId(1),
                    report,
                    enabled: true,
                }),
                &mut commands,
            )
            .unwrap();
    }
    for id in 1..=RUNTIME_USB_INTERFACES_MAX as u8 {
        runtime
            .handle_default_input(
                RuntimeInput::BridgeEvent(BridgeEvent::UsbHidInterfaceConnected {
                    interface_id: InterfaceId(id),
                    device_id: DeviceId(id),
                    led_output: Some(KeyboardLedOutputReport::boot_keyboard()),
                }),
                &mut commands,
            )
            .unwrap();
    }
    commands.clear();

    runtime
        .handle_default_input(
            RuntimeInput::BridgeEvent(BridgeEvent::SelectOutputTarget {
                target: crate::output_target::OutputTarget::Ble(HostId(2)),
            }),
            &mut commands,
        )
        .unwrap();

    assert_eq!(commands.len(), 15);
    assert!(matches!(
        commands[0],
        RuntimeCommand::BleCommand(BleTaskCommand::Notify {
            reason: NotifyReason::TargetSwitchRelease,
            ..
        })
    ));
    assert!(matches!(
        commands[1],
        RuntimeCommand::BleCommand(BleTaskCommand::Notify {
            reason: NotifyReason::TargetSwitchRelease,
            ..
        })
    ));
    assert!(matches!(
        commands[2],
        RuntimeCommand::BleCommand(BleTaskCommand::Notify {
            reason: NotifyReason::TargetSwitchRelease,
            ..
        })
    ));
    assert!(matches!(
        commands[3],
        RuntimeCommand::DeviceCommand(DeviceTaskCommand::ActivateFallback { .. })
    ));
    assert!(matches!(
        commands[4],
        RuntimeCommand::BleCommand(BleTaskCommand::ActivateInput { host_id: HostId(2) })
    ));
    assert!(matches!(
        commands[5],
        RuntimeCommand::UsbKeyboardLedWrite { .. }
    ));
    assert!(
        commands[5..13]
            .iter()
            .all(|command| matches!(command, RuntimeCommand::UsbKeyboardLedWrite { .. }))
    );
    assert!(matches!(
        commands[13],
        RuntimeCommand::PersistStorage {
            priority: StoragePersistPriority::Normal,
            ..
        }
    ));
    assert!(matches!(commands[14], RuntimeCommand::StatusChanged(_)));

    let mut queues = DefaultRuntimeCommandQueues::new();
    queues.dispatch_from(commands.as_slice()).unwrap();

    assert_eq!(queues.ble.len(), 4);
    assert_eq!(queues.device.len(), 1);
    assert_eq!(queues.usb_host.len(), RUNTIME_USB_INTERFACES_MAX);
    assert_eq!(queues.storage.len(), 1);
    assert_eq!(queues.status.len(), 1);
    assert_eq!(queues.usb_host[0].target_device_id(), Some(DeviceId(1)));

    runtime
        .handle_default_input(
            RuntimeInput::BridgeEvent(BridgeEvent::SelectOutputTarget {
                target: crate::output_target::OutputTarget::Ble(HostId(1)),
            }),
            &mut commands,
        )
        .unwrap();
    runtime
        .handle_default_input(
            RuntimeInput::BridgeEvent(control::start_pairing_event(HostId(1), 0)),
            &mut commands,
        )
        .unwrap();
    // Forgetting a pairing host can also activate Wired and close its linked BLE slot.
    let mut linked = runtime.clone();
    for input in [
        RuntimeInput::BridgeEvent(BridgeEvent::SetWiredHostLink {
            host: Some(HostId(2)),
        }),
        routing::usb(true),
        RuntimeInput::BridgeEvent(BridgeEvent::ClearHost { host_id: HostId(1) }),
    ] {
        linked.handle_default_input(input, &mut commands).unwrap();
    }
    assert!(commands.contains(&RuntimeCommand::BleCommand(
        BleTaskCommand::SetWiredSuppression {
            host: Some(HostId(2))
        }
    )));
    assert_eq!(commands.len(), 20);
    DefaultRuntimeCommandQueues::new()
        .dispatch_from(&commands)
        .unwrap();

    runtime
        .handle_default_input(
            RuntimeInput::BridgeEvent(BridgeEvent::ClearHost { host_id: HostId(1) }),
            &mut commands,
        )
        .unwrap();
    assert_eq!(commands.len(), 15);
    let mut queues = DefaultRuntimeCommandQueues::new();
    queues.dispatch_from(commands.as_slice()).unwrap();
    assert_eq!(queues.ble.len(), 5);
    assert_eq!(queues.usb_host.len(), RUNTIME_USB_INTERFACES_MAX);
    assert_eq!(queues.storage.len(), 1);
    assert_eq!(queues.status.len(), 1);
}

#[test]
fn status_snapshots_are_monotonic_latest_state_values() {
    let mut runtime = BridgeRuntime::<2, 2>::new(0);
    let mut commands = heapless::Vec::<RuntimeCommand, 8>::new();
    runtime
        .handle_input::<8, 8, 2>(
            RuntimeInput::BridgeEvent(BridgeEvent::HostConnected { host_id: HostId(1) }),
            &mut commands,
        )
        .unwrap();
    let connected = commands
        .iter()
        .find_map(|command| match command {
            RuntimeCommand::StatusChanged(snapshot) => Some(*snapshot),
            _ => None,
        })
        .unwrap();
    assert_eq!(connected.connected_hosts, 1);

    runtime
        .handle_input::<8, 8, 2>(
            RuntimeInput::BridgeEvent(BridgeEvent::HostDisconnected { host_id: HostId(1) }),
            &mut commands,
        )
        .unwrap();
    let disconnected = commands
        .iter()
        .find_map(|command| match command {
            RuntimeCommand::StatusChanged(snapshot) => Some(*snapshot),
            _ => None,
        })
        .unwrap();
    assert!(disconnected.sequence > connected.sequence);
    assert_eq!(disconnected.connected_hosts, 0);
}

#[test]
fn wired_hid_response_precedes_a_usb_presentation_change_on_the_device_lane() {
    let response = ManagementResponse {
        request_id: 7,
        result: ManagementResult::Ok,
        payload: ManagementResponsePayload::Status(ManagementStatus::empty(4)),
    };
    let commands = [
        RuntimeCommand::DeviceCommand(DeviceTaskCommand::ActivateFallback { operation_id: 9 }),
        RuntimeCommand::ManagementResponse {
            destination: ManagementDestination::WiredHid,
            response,
        },
    ];
    let mut queues = DefaultRuntimeCommandQueues::new();
    queues.dispatch_from(&commands).unwrap();

    assert_eq!(
        queues.device.as_slice(),
        &[
            DeviceTaskCommand::ManagementResponse(response),
            DeviceTaskCommand::ActivateFallback { operation_id: 9 },
        ]
    );
    assert!(queues.status.is_empty());
}

#[test]
fn storage_queue_covers_real_host_pairing_and_cccd_burst() {
    let mut commands = RuntimeCommandVec::new();
    for priority in [
        StoragePersistPriority::Normal,
        StoragePersistPriority::Critical,
        StoragePersistPriority::Lazy,
        StoragePersistPriority::Normal,
    ] {
        commands
            .push(RuntimeCommand::PersistStorage { priority })
            .unwrap();
    }

    let mut queues = DefaultRuntimeCommandQueues::new();
    queues.dispatch_from(commands.as_slice()).unwrap();

    assert_eq!(queues.storage.len(), 4);
    assert_eq!(
        queues.storage_priority(),
        Some(StoragePersistPriority::Critical)
    );
    assert_eq!(
        queues.storage[3],
        StorageTaskCommand {
            priority: StoragePersistPriority::Normal,
        }
    );
}

#[test]
fn default_runtime_accepts_eight_usb_interfaces() {
    let mut runtime = DefaultBridgeRuntime::new(0);
    let mut commands = RuntimeCommandVec::new();

    for interface in 1..=RUNTIME_USB_INTERFACES_MAX as u8 {
        runtime
            .handle_default_input(
                RuntimeInput::BridgeEvent(BridgeEvent::UsbHidInterfaceConnected {
                    interface_id: InterfaceId(interface),
                    device_id: DeviceId(interface),
                    led_output: Some(KeyboardLedOutputReport::boot_keyboard()),
                }),
                &mut commands,
            )
            .unwrap();
    }

    assert_eq!(
        runtime.handle_default_input(
            RuntimeInput::BridgeEvent(BridgeEvent::UsbHidInterfaceConnected {
                interface_id: InterfaceId(99),
                device_id: DeviceId(99),
                led_output: Some(KeyboardLedOutputReport::boot_keyboard()),
            }),
            &mut commands,
        ),
        Err(RuntimeError::Bridge(BridgeError::UsbHidInterfaceCapacity))
    );
}

#[test]
fn runtime_command_dispatch_reports_target_queue_capacity_errors() {
    let commands = [
        RuntimeCommand::BleCommand(BleTaskCommand::Notify {
            host_id: HostId(1),
            report: BleHidReport::Keyboard(BleKeyboard6KroReport::release()),
            reason: NotifyReason::Input,
        }),
        RuntimeCommand::BleCommand(BleTaskCommand::Notify {
            host_id: HostId(1),
            report: BleHidReport::Keyboard(BleKeyboard6KroReport::release()),
            reason: NotifyReason::Input,
        }),
    ];
    let mut queues = RuntimeCommandQueues::<1, 1, 1, 1>::new();
    queues.dispatch_from(&commands[..1]).unwrap();
    let before = queues.clone();

    assert_eq!(
        queues.dispatch_from(&commands),
        Err(RuntimeDispatchError::BleQueueCapacity)
    );
    assert_eq!(queues, before);
}

#[test]
fn usb_led_command_rejects_reused_interface_for_a_different_device() {
    let command = UsbHostTaskCommand::KeyboardLedWrite {
        interface_id: InterfaceId(3),
        device_id: DeviceId(7),
        bytes: KeyboardLedOutputReport::boot_keyboard()
            .build(crate::input::KeyboardLedState::empty())
            .unwrap(),
    };
    assert_eq!(command.led_target(), Some((InterfaceId(3), DeviceId(7))));
    assert_eq!(command.target_device_id(), Some(DeviceId(7)));
}

fn ready_runtime() -> BridgeRuntime<2, 1> {
    let mut runtime = BridgeRuntime::new(0);
    let mut commands = heapless::Vec::<RuntimeCommand, 8>::new();
    runtime
        .handle_event::<8, 8>(
            BridgeEvent::SelectOutputTarget {
                target: crate::output_target::OutputTarget::Ble(HostId(1)),
            },
            &mut commands,
        )
        .unwrap();
    runtime
        .handle_event::<8, 8>(
            BridgeEvent::HostConnected { host_id: HostId(1) },
            &mut commands,
        )
        .unwrap();
    runtime
        .handle_event::<8, 8>(
            BridgeEvent::HostSecurityChanged {
                host_id: HostId(1),
                encrypted: true,
                bonded: true,
                bond: None,
            },
            &mut commands,
        )
        .unwrap();
    for report in [
        ReportKind::Keyboard,
        ReportKind::Mouse,
        ReportKind::Consumer,
        ReportKind::KeyboardOutput,
    ] {
        runtime
            .handle_event::<8, 8>(
                BridgeEvent::CccdChanged {
                    host_id: HostId(1),
                    report,
                    enabled: true,
                },
                &mut commands,
            )
            .unwrap();
    }
    runtime
}

fn keyboard_input(key: KeyUsage) -> crate::input::StandardInputFrame {
    let mut frame = KeyboardFrame::new(ModifierState::empty());
    frame.push_key(key).unwrap();
    crate::input::StandardInputFrame {
        device_id: DeviceId(1),
        interface_id: InterfaceId(1),
        keyboard: Some(frame),
        mouse: None,
        consumer: None,
    }
}

fn wired_management_reply(
    owner: &mut crate::runtime::owner::DefaultRuntimeOwner,
    command: ManagementCommand,
) -> ManagementResponse {
    owner
        .process_input(management_request(command, 1))
        .unwrap()
        .device
        .iter()
        .find_map(|command| {
            if let DeviceTaskCommand::ManagementResponse(response) = command {
                Some(*response)
            } else {
                None
            }
        })
        .expect("wired management response")
}

#[test]
fn eighth_host_round_trips_through_management_and_storage() {
    let mut owner = crate::runtime::owner::DefaultRuntimeOwner::new(0);
    let host_id = HostId(8);
    owner
        .process_input(RuntimeInput::BridgeEvent(
            BridgeEvent::HostSecurityChanged {
                host_id,
                encrypted: true,
                bonded: true,
                bond: None,
            },
        ))
        .unwrap();
    let mut saved = owner.runtime().storage_state().unwrap();
    saved.global_settings.boot_target = 8;
    let saved = decode_storage_image(&encode_storage_image(&saved).unwrap()).unwrap();
    let mut owner = crate::runtime::owner::DefaultRuntimeOwner::new(0);
    owner
        .process_input(RuntimeInput::RestoreStorage(&saved))
        .unwrap();
    let status = owner.runtime().management_status();
    assert!(status.hosts[7].bonded);
    assert_eq!(status.host_count, 8);
    assert_eq!(status.active_host, Some(host_id));
    let upper = wired_management_reply(&mut owner, ManagementCommand::GetUpperBondState);
    let ManagementResponsePayload::UpperBondState(page) =
        crate::management::ManagementResponse::decode(&upper.encode())
            .unwrap()
            .payload
    else {
        panic!("missing slot 8");
    };
    assert!(page[3].is_some());
    assert_eq!(
        wired_management_reply(
            &mut owner,
            ManagementCommand::SetWiredHostLink {
                ble_host: Some(host_id),
                expected_generation: page[3]
            }
        )
        .result,
        ManagementResult::Ok
    );
    assert_eq!(
        wired_management_reply(&mut owner, ManagementCommand::StartPairing(host_id)).result,
        ManagementResult::HostAlreadyBonded
    );
}

#[test]
fn automatic_slot_writes_reject_a_replaced_bond_even_after_storage_restore() {
    let host_id = HostId(2);
    let mut owner = crate::runtime::owner::DefaultRuntimeOwner::new(0);
    let pair = || {
        RuntimeInput::BridgeEvent(BridgeEvent::HostSecurityChanged {
            host_id,
            encrypted: true,
            bonded: true,
            bond: None,
        })
    };
    let generation = |owner: &mut crate::runtime::owner::DefaultRuntimeOwner| {
        let response = wired_management_reply(owner, ManagementCommand::GetBondState);
        let ManagementResponsePayload::BondState(state) = response.payload else {
            panic!("expected bond state");
        };
        state.generation(host_id)
    };

    owner.process_input(pair()).unwrap();
    let first = generation(&mut owner).unwrap();
    owner.process_input(pair()).unwrap();
    assert_eq!(generation(&mut owner), Some(first));

    let saved = owner.runtime().storage_state().unwrap();
    let saved = decode_storage_image(&encode_storage_image(&saved).unwrap()).unwrap();
    let mut owner = crate::runtime::owner::DefaultRuntimeOwner::new(0);
    owner
        .process_input(RuntimeInput::RestoreStorage(&saved))
        .unwrap();
    assert_eq!(generation(&mut owner), Some(first));

    owner
        .process_input(management_request(
            ManagementCommand::ForgetHost(host_id),
            1,
        ))
        .unwrap();
    assert_eq!(generation(&mut owner), None);
    let saved = owner.runtime().storage_state().unwrap();
    let mut owner = crate::runtime::owner::DefaultRuntimeOwner::new(0);
    owner
        .process_input(RuntimeInput::RestoreStorage(&saved))
        .unwrap();
    owner.process_input(pair()).unwrap();
    let second = generation(&mut owner).unwrap();
    assert_ne!(first, second);

    for command in [
        ManagementCommand::SetWiredHostLink {
            ble_host: Some(host_id),
            expected_generation: Some(first),
        },
        ManagementCommand::SetBondHostName(crate::management::ManagementBondHostName::new(
            first,
            ManagementHostName::from_ascii("Stale").unwrap(),
        )),
        ManagementCommand::SetSetting {
            id: SettingId::DestinationPlatform,
            target: SettingTarget::Destination(OutputTarget::Ble(host_id)),
            value: 3,
            expected_generation: Some(first),
        },
    ] {
        let response = wired_management_reply(&mut owner, command);
        assert_eq!(response.result, ManagementResult::BondChanged);
        assert_eq!(owner.queues().storage_priority(), None);
    }

    let response = wired_management_reply(
        &mut owner,
        ManagementCommand::SetWiredHostLink {
            ble_host: Some(host_id),
            expected_generation: Some(second),
        },
    );
    assert_eq!(response.result, ManagementResult::Ok);
    let ManagementResponsePayload::BondState(state) =
        wired_management_reply(&mut owner, ManagementCommand::GetBondState).payload
    else {
        panic!("expected bond state");
    };
    assert_eq!(state.wired_host, Some(host_id));
    assert_eq!(state.generation(host_id), Some(second));
}

#[test]
fn client_session_identifies_the_same_firmware_over_wired_and_bluetooth() {
    let device_id = [1, 2, 3, 4, 5, 6];
    let host = HostId(2);
    let mut owner = crate::runtime::owner::DefaultRuntimeOwner::new(0);
    owner.set_device_id(device_id);
    owner
        .process_input(RuntimeInput::BridgeEvent(
            BridgeEvent::HostSecurityChanged {
                host_id: host,
                encrypted: true,
                bonded: true,
                bond: None,
            },
        ))
        .unwrap();
    let ManagementResponsePayload::ClientSession(wired) =
        wired_management_reply(&mut owner, ManagementCommand::GetClientSession).payload
    else {
        panic!("expected wired session");
    };
    let command = ManagementCommand::GetClientSession;
    let queues = owner
        .process_input(RuntimeInput::ManagementRequest {
            destination: ManagementDestination::Ble(host),
            request: ManagementRequest {
                command,
                request_id: 2,
            },
            now_ms: 1_000,
        })
        .unwrap();
    let ble = queues
        .status
        .iter()
        .find_map(|entry| match entry.management?.response.payload {
            ManagementResponsePayload::ClientSession(session) => Some(session),
            _ => None,
        })
        .expect("Bluetooth session");
    assert_eq!(wired.device_id, device_id);
    assert_eq!(wired.host_id, None);
    assert_eq!(wired.bond_generation, None);
    assert_eq!(ble.device_id, device_id);
    assert_eq!(ble.host_id, Some(host));
    assert_eq!(ble.bond_generation, crate::ids::BondGeneration::new(1));
}

#[test]
fn automatic_host_names_are_refreshable_and_preserve_a_manual_rename() {
    let mut owner = crate::runtime::owner::DefaultRuntimeOwner::new(0);
    let host_id = HostId(1);
    owner
        .process_input(RuntimeInput::BridgeEvent(
            BridgeEvent::HostSecurityChanged {
                host_id,
                encrypted: true,
                bonded: true,
                bond: None,
            },
        ))
        .unwrap();
    let read_name = |owner: &mut crate::runtime::owner::DefaultRuntimeOwner| {
        let ManagementResponsePayload::HostInfo(info) =
            wired_management_reply(owner, ManagementCommand::GetHostInfo(host_id)).payload
        else {
            panic!("expected host info");
        };
        info
    };
    let automatic = |name| {
        ManagementCommand::SetBondHostName(crate::management::ManagementBondHostName::new(
            crate::ids::BondGeneration::new(1).unwrap(),
            ManagementHostName::from_ascii(name).unwrap(),
        ))
    };
    assert_eq!(
        wired_management_reply(&mut owner, automatic("desktop")).result,
        ManagementResult::Ok
    );
    let saved = owner.runtime().storage_state().unwrap();
    let saved = decode_storage_image(&encode_storage_image(&saved).unwrap()).unwrap();
    owner
        .process_input(RuntimeInput::RestoreStorage(&saved))
        .unwrap();
    assert_eq!(read_name(&mut owner).name_source, 1);
    assert_eq!(
        wired_management_reply(&mut owner, automatic("new hostname")).result,
        ManagementResult::Ok
    );
    assert_eq!(read_name(&mut owner).name.as_bytes(), b"new hostname");

    let command = ManagementCommand::SetHostName {
        host_id,
        name: ManagementHostName::from_ascii("Work PC").unwrap(),
    };
    assert_eq!(
        wired_management_reply(&mut owner, command).result,
        ManagementResult::Ok
    );
    assert_eq!(
        wired_management_reply(&mut owner, automatic("desktop")).result,
        ManagementResult::Unavailable
    );
    let manual = read_name(&mut owner);
    assert_eq!(manual.name.as_bytes(), b"Work PC");
    assert_eq!(manual.name_source, 2);
}

#[test]
fn disconnect_history_retains_controller_reason_and_tx_after_reconnect() {
    use crate::ble::connection::{BleDisconnectSource, BleDisconnectTx};
    let mut runtime = BridgeRuntime::<4, 0>::new(0);
    let mut commands = heapless::Vec::<RuntimeCommand, 16>::new();
    let host_id = HostId(3);
    let tx = BleDisconnectTx {
        source: BleDisconnectSource::DuringNotify,
        free: 0,
        pending: 10,
        other_pending: 2,
    };
    runtime
        .handle_event::<16, 16>(BridgeEvent::HostConnected { host_id }, &mut commands)
        .unwrap();
    let message = crate::ble::runtime::disconnected_message(host_id, 0x08, tx);
    runtime
        .handle_input::<16, 16, 2>(message.as_runtime_input(), &mut commands)
        .unwrap();
    runtime
        .handle_event::<16, 16>(BridgeEvent::HostConnected { host_id }, &mut commands)
        .unwrap();
    assert_eq!(runtime.diagnostics_state.history.len(), 3);
    assert_eq!(
        runtime.diagnostics_state.host_last_disconnect_reason[2],
        0x08
    );
    assert_eq!(
        runtime.diagnostics_state.diagnostics.ble_disconnect_count,
        1
    );
    commands.clear();
    runtime
        .handle_input::<16, 16, 2>(
            management_request(ManagementCommand::GetHistory { index: 1 }, 42),
            &mut commands,
        )
        .unwrap();
    let response = ManagementResponse::decode(&management_response(&commands).encode()).unwrap();
    let ManagementResponsePayload::History(mut event) = response.payload else {
        panic!()
    };
    assert_eq!((event.kind, event.subject, event.detail), (2, 3, 0x08));
    assert_eq!(event.ble_disconnect_tx(), Some(tx));
    event.kind = 3;
    assert_eq!(event.ble_disconnect_tx(), None);
    event.kind = 2;
    event.vendor_id = 0;
    event.product_id = 0;
    assert_eq!(event.ble_disconnect_tx(), None);
}
