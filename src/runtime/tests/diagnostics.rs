use super::*;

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

    let counters = runtime.counters();
    assert_eq!(counters.runtime_input_queue_high_watermark, 1);
    assert_eq!(counters.ble_control_queue_high_watermark, 2);
    assert_eq!(counters.ble_notify_queue_high_watermark, 3);
    assert_eq!(counters.usb_command_queue_high_watermark, 4);
    assert_eq!(counters.storage_queue_high_watermark, 5);
    assert_eq!(counters.status_queue_high_watermark, 6);
    assert_eq!(counters.mouse_reports_coalesced, 7);
    assert_eq!(counters.mouse_movement_saturated, 8);
    assert_eq!(counters.status_updates_dropped, 9);

    runtime.observe_transport_metrics(RuntimeTransportMetrics {
        runtime_input_depth: usize::MAX,
        ble_control_depth: 0,
        ble_notify_depth: 0,
        usb_depth: 0,
        storage_depth: 0,
        status_depth: 0,
        mouse: Default::default(),
        status_updates_dropped: 0,
    });
    assert_eq!(
        runtime.counters(),
        RuntimeCounters {
            runtime_input_queue_high_watermark: u16::MAX,
            mouse_reports_coalesced: 0,
            mouse_movement_saturated: 0,
            status_updates_dropped: 0,
            ..counters
        }
    );
}

#[test]
fn notify_timeout_is_counted_once_in_each_applicable_counter() {
    let mut state = RuntimeDiagnosticsState::<1>::new();
    state.apply_event(RuntimeDiagnosticsEvent::BleNotifyTimedOut {
        critical_release: true,
    });
    assert_eq!(state.diagnostics.ble_notify_failure_count, 1);
    assert_eq!(state.counters.ble_notify_timeouts, 1);
    assert_eq!(state.counters.critical_release_failures, 1);
    assert_eq!(state.counters.ble_notify_dropped, 0);

    state.apply_event(RuntimeDiagnosticsEvent::BleNotifyFailed);
    assert_eq!(state.diagnostics.ble_notify_failure_count, 2);
    assert_eq!(state.counters.ble_notify_dropped, 1);

    state.apply_event(RuntimeDiagnosticsEvent::BleManagementNotifyTimedOut);
    assert_eq!(state.diagnostics.ble_notify_failure_count, 3);
    assert_eq!(state.counters.ble_notify_timeouts, 2);
    assert_eq!(state.counters.critical_release_failures, 1);
    assert_eq!(state.counters.ble_notify_dropped, 1);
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
fn host_timing_uses_the_requested_slot_and_rejects_unknown_indices() {
    let mut owner = owner::DefaultRuntimeOwner::new(0);
    let host_id = HostId(8);
    for input in [
        RuntimeInput::Tick { now_ms: 2_500 },
        RuntimeInput::BridgeEvent(BridgeEvent::HostConnected { host_id }),
        RuntimeInput::Tick { now_ms: 5_700 },
        RuntimeInput::BridgeEvent(BridgeEvent::HostDisconnected { host_id }),
    ] {
        owner.process_input(input).unwrap();
    }
    for (id, connected, disconnected) in [(1, 0, 0), (8, 2, 5)] {
        let host_id = HostId(id);
        let response =
            wired_management_reply(&mut owner, ManagementCommand::GetHostTiming(host_id));
        assert_eq!(
            response.payload,
            ManagementResponsePayload::HostTiming(crate::management::ManagementHostTiming {
                host_id,
                last_connected_seconds: connected,
                last_disconnected_seconds: disconnected,
                last_disconnect_reason: 0,
            })
        );
    }
    for id in [0, 9] {
        let response =
            wired_management_reply(&mut owner, ManagementCommand::GetHostTiming(HostId(id)));
        assert_eq!(response.result, ManagementResult::InvalidHost);
    }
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
    runtime
        .handle_input::<16, 16, 2>(
            management_request(ManagementCommand::GetHostTiming(host_id), 41),
            &mut commands,
        )
        .unwrap();
    let ManagementResponsePayload::HostTiming(timing) = management_response(&commands).payload
    else {
        panic!("expected host timing");
    };
    assert_eq!(timing.last_disconnect_reason, 0x08);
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
