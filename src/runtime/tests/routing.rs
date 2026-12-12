use super::*;
use crate::output_target::StoredOutputTarget;

const LINKED_PC: HostId = HostId(1);
const OTHER_PC: HostId = HostId(2);

fn storage(linked: bool) -> StorageState {
    let mut storage = StorageState::new(0);
    for host_id in [LINKED_PC, OTHER_PC] {
        storage
            .push_host(StoredHostProfile {
                host_id,
                bonded: true,
                keyboard_cccd_enabled: true,
                ..StoredHostProfile::empty()
            })
            .unwrap();
    }
    storage.presentation.wired_ble_host = linked.then(|| LINKED_PC.validated().unwrap());
    storage
}

pub(super) fn usb(configured: bool) -> RuntimeInput<'static> {
    usb_with_profile(configured, None)
}

fn usb_with_profile(configured: bool, profile_hash: Option<u32>) -> RuntimeInput<'static> {
    RuntimeInput::DeviceUsbState(crate::interchip::UsbState {
        attached: true,
        configured,
        fallback_active: profile_hash.is_none(),
        healthy: true,
        active_profile_hash: profile_hash.unwrap_or_default(),
        error_code: 0,
    })
}

const WIRED_LOST: RuntimeInput<'static> =
    RuntimeInput::BridgeEvent(BridgeEvent::WiredAvailabilityChanged {
        availability: OutputTargetAvailability::Unavailable,
    });

type RoutingRuntime = BridgeRuntime<2, 1>;
type RoutingCommands = heapless::Vec<RuntimeCommand, 16>;

fn restore(storage: StorageState) -> (RoutingRuntime, RoutingCommands) {
    let mut runtime = RoutingRuntime::new(0);
    let mut commands = RoutingCommands::new();
    runtime
        .restore_storage_state(&storage, &mut commands)
        .unwrap();
    (runtime, commands)
}

fn send(runtime: &mut RoutingRuntime, commands: &mut RoutingCommands, input: RuntimeInput<'_>) {
    runtime.handle_input::<16, 16, 2>(input, commands).unwrap();
}

fn connect_ble(runtime: &mut RoutingRuntime, commands: &mut RoutingCommands, host_id: HostId) {
    for event in [
        BridgeEvent::HostConnected { host_id },
        BridgeEvent::HostSecurityChanged {
            host_id,
            encrypted: true,
            bonded: true,
            bond: None,
        },
    ] {
        send(runtime, commands, RuntimeInput::BridgeEvent(event));
    }
}

fn assert_wired_computer(runtime: &RoutingRuntime, active: Option<OutputTarget>) {
    let state = runtime.bridge().state();
    assert_eq!(state.output_target.selected, OutputTarget::Wired);
    assert_eq!(state.output_target.active, active);
    assert_eq!(
        runtime.management_status().active_host,
        active.and_then(|target| match target {
            OutputTarget::Ble(host) => Some(host),
            OutputTarget::Wired => None,
        })
    );
    let saved = runtime.storage_state().unwrap();
    assert_eq!(saved.presentation.output_target, StoredOutputTarget::Wired);
    assert_eq!(saved.last_active_host, None);
}

fn assert_no_route_persist(commands: &RoutingCommands) {
    assert!(
        !commands
            .iter()
            .any(|command| matches!(command, RuntimeCommand::PersistStorage { .. }))
    );
}

#[test]
fn wired_computer_restores_and_routes_over_linked_ble_without_usb() {
    let mut saved = storage(true);
    saved.last_active_host = Some(LINKED_PC);
    let (mut runtime, mut commands) = restore(saved);
    assert_wired_computer(&runtime, None);

    connect_ble(&mut runtime, &mut commands, LINKED_PC);
    assert_wired_computer(&runtime, Some(OutputTarget::Ble(LINKED_PC)));
    assert_no_route_persist(&commands);
    assert!(
        commands.contains(&RuntimeCommand::BleCommand(BleTaskCommand::ActivateInput {
            host_id: LINKED_PC,
        }))
    );
    send(
        &mut runtime,
        &mut commands,
        RuntimeInput::Realtime(RealtimeInput::Standard(keyboard_input(KeyUsage(4)))),
    );
    assert!(matches!(
        commands.as_slice(),
        [RuntimeCommand::BleCommand(BleTaskCommand::Notify {
            host_id: LINKED_PC, report: BleHidReport::Keyboard(report), reason: NotifyReason::Input,
        })] if report.as_bytes()[2] == 4
    ));
}

#[test]
fn linked_ble_waits_for_keyboard_cccd_and_persists_only_the_cccd_change() {
    let (mut runtime, mut commands) = restore(storage(true));
    let keyboard_subscription = |enabled| {
        RuntimeInput::BridgeEvent(BridgeEvent::CccdChanged {
            host_id: LINKED_PC,
            report: ReportKind::Keyboard,
            enabled,
        })
    };
    send(&mut runtime, &mut commands, keyboard_subscription(false));
    connect_ble(&mut runtime, &mut commands, LINKED_PC);
    assert_wired_computer(&runtime, None);

    send(&mut runtime, &mut commands, keyboard_subscription(true));
    assert_wired_computer(&runtime, Some(OutputTarget::Ble(LINKED_PC)));
    assert_eq!(
        commands
            .iter()
            .filter(|command| matches!(command, RuntimeCommand::PersistStorage { .. }))
            .count(),
        1
    );
    send(&mut runtime, &mut commands, keyboard_subscription(true));
    assert_no_route_persist(&commands);
}

#[test]
fn wired_computer_restores_legacy_linked_ble_selection_with_usb_only() {
    let mut runtime = RoutingRuntime::new(0);
    let mut commands = RoutingCommands::new();
    send(&mut runtime, &mut commands, usb(true));
    let mut saved = storage(true);
    saved.presentation.output_target = StoredOutputTarget::Ble(LINKED_PC.validated().unwrap());
    runtime
        .restore_storage_state(&saved, &mut commands)
        .unwrap();
    assert_wired_computer(&runtime, Some(OutputTarget::Wired));
    assert!(runtime.management_output_target_status().wired_ready);
    assert!(commands.contains(&suppression(Some(LINKED_PC))));
    assert_no_route_persist(&commands);
}

#[test]
fn wired_computer_prefers_usb_in_either_readiness_order() {
    for usb_first in [true, false] {
        let (mut runtime, mut commands) = restore(storage(true));

        if usb_first {
            send(&mut runtime, &mut commands, usb(true));
        }
        connect_ble(&mut runtime, &mut commands, LINKED_PC);
        assert_wired_computer(
            &runtime,
            Some(if usb_first {
                OutputTarget::Wired
            } else {
                OutputTarget::Ble(LINKED_PC)
            }),
        );
        assert_no_route_persist(&commands);
        if !usb_first {
            send(&mut runtime, &mut commands, usb(true));
        }
        assert_wired_computer(&runtime, Some(OutputTarget::Wired));
        assert_no_route_persist(&commands);
    }
}

#[test]
fn wired_computer_releases_live_ble_on_usb_return_and_suppresses_held_keys() {
    let (mut runtime, mut commands) = restore(storage(true));
    send(&mut runtime, &mut commands, usb(true));
    connect_ble(&mut runtime, &mut commands, LINKED_PC);
    let key_down = || RuntimeInput::Realtime(RealtimeInput::Standard(keyboard_input(KeyUsage(4))));
    send(&mut runtime, &mut commands, key_down());
    send(&mut runtime, &mut commands, WIRED_LOST);
    assert_wired_computer(&runtime, Some(OutputTarget::Ble(LINKED_PC)));
    assert_no_route_persist(&commands);
    assert!(!commands.iter().any(|command| matches!(
        command,
        RuntimeCommand::DeviceCommand(DeviceTaskCommand::StandardReport { .. })
    )));
    send(&mut runtime, &mut commands, key_down());
    assert!(!commands.iter().any(|command| matches!(command, RuntimeCommand::BleCommand(BleTaskCommand::Notify { report: BleHidReport::Keyboard(report), .. }) if *report != BleKeyboard6KroReport::release())));

    send(&mut runtime, &mut commands, usb(true));
    assert_wired_computer(&runtime, Some(OutputTarget::Wired));
    assert_no_route_persist(&commands);
    let release_ble = commands.iter().position(|command| matches!(command, RuntimeCommand::BleCommand(BleTaskCommand::Notify {
        host_id: LINKED_PC, reason: NotifyReason::TargetSwitchRelease, report: BleHidReport::Keyboard(report),
    }) if *report == BleKeyboard6KroReport::release())).unwrap();
    let release_wired = commands
        .iter()
        .position(|command| {
            matches!(
                command,
                RuntimeCommand::DeviceCommand(DeviceTaskCommand::StandardReport {
                    reason: NotifyReason::SafetyRelease,
                    ..
                })
            )
        })
        .unwrap();
    assert!(release_ble < release_wired);
    assert!(commands[release_ble + 1..].contains(&suppression(Some(LINKED_PC))));
}

#[test]
fn wired_readiness_keeps_other_pc_selected_and_does_not_link_unassociated_ble() {
    for linked in [true, false] {
        let (mut runtime, mut commands) = restore(storage(linked));
        connect_ble(&mut runtime, &mut commands, OTHER_PC);
        assert_wired_computer(&runtime, None);
        send(
            &mut runtime,
            &mut commands,
            RuntimeInput::BridgeEvent(BridgeEvent::SelectOutputTarget {
                target: OutputTarget::Ble(OTHER_PC),
            }),
        );
        send(&mut runtime, &mut commands, usb(true));
        let target = runtime.bridge().state().output_target;
        assert_eq!(target.selected, OutputTarget::Ble(OTHER_PC));
        assert_eq!(target.active, Some(OutputTarget::Ble(OTHER_PC)));
        assert!(runtime.management_output_target_status().wired_ready);
        assert_no_route_persist(&commands);
    }
}

#[test]
fn wired_computer_falls_back_to_the_next_pc_when_its_last_route_is_lost() {
    for via_ble in [false, true] {
        let (mut runtime, mut commands) = restore(storage(true));
        if via_ble {
            connect_ble(&mut runtime, &mut commands, LINKED_PC);
        } else {
            send(&mut runtime, &mut commands, usb(true));
        }
        connect_ble(&mut runtime, &mut commands, OTHER_PC);
        let loss = if via_ble {
            RuntimeInput::BridgeEvent(BridgeEvent::HostDisconnected { host_id: LINKED_PC })
        } else {
            WIRED_LOST
        };
        send(&mut runtime, &mut commands, loss);

        let target = runtime.bridge().state().output_target;
        assert_eq!(target.selected, OutputTarget::Ble(OTHER_PC));
        assert_eq!(target.active, Some(OutputTarget::Ble(OTHER_PC)));
        assert!(
            commands
                .iter()
                .any(|command| matches!(command, RuntimeCommand::PersistStorage { .. }))
        );
        assert!(!commands.iter().any(|command| matches!(
            command,
            RuntimeCommand::DeviceCommand(DeviceTaskCommand::StandardReport { .. })
                | RuntimeCommand::BleCommand(BleTaskCommand::Notify {
                    host_id: LINKED_PC,
                    ..
                })
        )));
    }
}

#[test]
fn wired_link_loss_still_falls_back_if_storage_is_unavailable() {
    let (mut runtime, mut commands) = restore(storage(true));
    send(&mut runtime, &mut commands, usb(true));
    connect_ble(&mut runtime, &mut commands, OTHER_PC);
    send(
        &mut runtime,
        &mut commands,
        RuntimeInput::StorageHealthChanged(crate::storage::StorageHealth::Unavailable),
    );
    send(&mut runtime, &mut commands, WIRED_LOST);
    assert_eq!(
        runtime.bridge().state().output_target.active,
        Some(OutputTarget::Ble(OTHER_PC))
    );
    assert_no_route_persist(&commands);
}

#[test]
fn wired_computer_keyboard_leds_follow_the_active_transport() {
    let (mut runtime, mut commands) = restore(storage(true));
    let led_output = KeyboardLedOutputReport::boot_keyboard();
    let wired_leds = KeyboardLedState::NUM_LOCK;
    let ble_leds = KeyboardLedState::CAPS_LOCK;
    let assert_led_write = |commands: &RoutingCommands, leds| {
        assert!(commands.contains(&RuntimeCommand::UsbKeyboardLedWrite {
            interface_id: InterfaceId(1),
            device_id: DeviceId(1),
            bytes: led_output.build(leds).unwrap(),
        }));
    };
    send(&mut runtime, &mut commands, usb(true));
    connect_ble(&mut runtime, &mut commands, LINKED_PC);
    for event in [
        BridgeEvent::UsbHidInterfaceConnected {
            interface_id: InterfaceId(1),
            device_id: DeviceId(1),
            led_output: Some(led_output),
        },
        BridgeEvent::HostKeyboardLedChanged {
            host_id: LINKED_PC,
            leds: ble_leds,
        },
        BridgeEvent::WiredKeyboardLedChanged { leds: wired_leds },
    ] {
        send(
            &mut runtime,
            &mut commands,
            RuntimeInput::BridgeEvent(event),
        );
    }
    assert_led_write(&commands, wired_leds);
    send(&mut runtime, &mut commands, WIRED_LOST);
    assert_led_write(&commands, ble_leds);
    send(
        &mut runtime,
        &mut commands,
        RuntimeInput::BridgeEvent(BridgeEvent::WiredKeyboardLedChanged { leds: wired_leds }),
    );
    assert!(commands.is_empty());
    send(&mut runtime, &mut commands, usb(true));
    assert_led_write(&commands, wired_leds);
}

#[test]
fn wired_computer_waits_out_usb_unconfigured_grace_but_not_during_presentation_transition() {
    let (mut runtime, mut commands) = restore(storage(true));
    send(&mut runtime, &mut commands, usb(true));
    connect_ble(&mut runtime, &mut commands, LINKED_PC);

    let candidate = MirrorCandidateId(0);
    let profile_hash = 0x1111_1111;
    for event in [
        RuntimeInput::DeviceProfileResult(ProfileResult {
            transfer_id: 1,
            profile_hash,
            status: ProfileResultStatus::Accepted,
            reject_reason: 0,
            detail: 0,
        }),
        RuntimeInput::MirrorCandidateRegistered {
            candidate,
            stable_id: MirrorStableId::synthetic(profile_hash),
            profile_hash: Some(profile_hash),
            synthetic: true,
            source_device: None,
        },
        management_request(ManagementCommand::SetMirrorTarget(candidate), 1),
    ] {
        send(&mut runtime, &mut commands, event);
    }
    send(
        &mut runtime,
        &mut commands,
        RuntimeInput::BridgeEvent(BridgeEvent::WiredAvailabilityChanged {
            availability: OutputTargetAvailability::ConnectedNotReady,
        }),
    );
    send(&mut runtime, &mut commands, usb(false));
    send(
        &mut runtime,
        &mut commands,
        RuntimeInput::Tick { now_ms: 5_000 },
    );
    assert_wired_computer(&runtime, None);

    send(
        &mut runtime,
        &mut commands,
        usb_with_profile(true, Some(profile_hash)),
    );
    send(
        &mut runtime,
        &mut commands,
        usb_with_profile(false, Some(profile_hash)),
    );
    for now_ms in [10_000, 10_999] {
        send(&mut runtime, &mut commands, RuntimeInput::Tick { now_ms });
        assert_wired_computer(&runtime, None);
    }
    send(
        &mut runtime,
        &mut commands,
        RuntimeInput::Tick { now_ms: 11_000 },
    );
    assert_wired_computer(&runtime, Some(OutputTarget::Ble(LINKED_PC)));
    assert!(!runtime.management_output_target_status().wired_ready);
    assert_no_route_persist(&commands);
    assert!(!commands.iter().any(|command| matches!(
        command,
        RuntimeCommand::DeviceCommand(DeviceTaskCommand::ActivateFallback { .. })
    )));
    send(
        &mut runtime,
        &mut commands,
        usb_with_profile(true, Some(profile_hash)),
    );
    assert_wired_computer(&runtime, Some(OutputTarget::Wired));
    assert_eq!(runtime.active_mirror_candidate(), Some(candidate));
}

#[test]
fn selecting_another_pc_preserves_expired_usb_grace_when_usb_is_already_in_fallback() {
    let (mut runtime, mut commands) = restore(storage(true));
    send(&mut runtime, &mut commands, usb(false));
    send(
        &mut runtime,
        &mut commands,
        RuntimeInput::Tick { now_ms: 0 },
    );
    connect_ble(&mut runtime, &mut commands, LINKED_PC);
    connect_ble(&mut runtime, &mut commands, OTHER_PC);
    send(
        &mut runtime,
        &mut commands,
        RuntimeInput::Tick { now_ms: 1_000 },
    );
    assert_wired_computer(&runtime, Some(OutputTarget::Ble(LINKED_PC)));

    for host in [OTHER_PC, LINKED_PC] {
        send(
            &mut runtime,
            &mut commands,
            RuntimeInput::BridgeEvent(BridgeEvent::SelectOutputTarget {
                target: OutputTarget::Ble(host),
            }),
        );
        assert_eq!(
            runtime.bridge().state().output_target.active,
            Some(OutputTarget::Ble(host))
        );
    }
    assert_wired_computer(&runtime, Some(OutputTarget::Ble(LINKED_PC)));
}

fn suppression(host: Option<HostId>) -> RuntimeCommand {
    RuntimeCommand::BleCommand(BleTaskCommand::SetWiredSuppression { host })
}

#[test]
fn wired_suppression_tracks_ready_link_and_survives_short_usb_interruptions() {
    let (mut runtime, mut commands) = restore(storage(false));
    send(&mut runtime, &mut commands, usb(true));
    assert!(!commands.contains(&suppression(Some(LINKED_PC))));
    for loss in [
        WIRED_LOST,
        RuntimeInput::BridgeEvent(BridgeEvent::SetWiredHostLink { host: None }),
        RuntimeInput::BridgeEvent(BridgeEvent::SelectOutputTarget {
            target: OutputTarget::Ble(OTHER_PC),
        }),
    ] {
        let (mut runtime, mut commands) = restore(storage(true));
        send(&mut runtime, &mut commands, usb(false));
        assert!(!commands.contains(&suppression(Some(LINKED_PC))));
        send(&mut runtime, &mut commands, usb(true));
        assert!(commands.contains(&suppression(Some(LINKED_PC))));
        assert!(!runtime.storage_state().unwrap().hosts()[0].reconnect_paused);
        send(&mut runtime, &mut commands, usb(false));
        assert!(!commands.contains(&suppression(None)));
        send(&mut runtime, &mut commands, usb(true));
        assert!(!commands.contains(&suppression(Some(LINKED_PC))));
        send(&mut runtime, &mut commands, loss);
        assert!(commands.contains(&suppression(None)));
    }
}

#[test]
fn linking_over_ble_replies_before_draining_and_reconnects_after_usb_grace() {
    let (mut runtime, mut commands) = restore(storage(false));
    send(&mut runtime, &mut commands, usb(true));
    connect_ble(&mut runtime, &mut commands, LINKED_PC);
    send(
        &mut runtime,
        &mut commands,
        RuntimeInput::ManagementRequest {
            destination: ManagementDestination::Ble(LINKED_PC),
            request: ManagementRequest {
                request_id: 3,
                command: ManagementCommand::SetWiredHostLink {
                    ble_host: Some(LINKED_PC),
                    expected_generation: None,
                },
            },
            now_ms: 0,
        },
    );
    assert!(commands.windows(2).any(|pair| matches!(
        pair[0],
        RuntimeCommand::BleCommand(BleTaskCommand::ManagementResponse {
            host_id: LINKED_PC,
            ..
        })
    ) && pair[1] == suppression(Some(LINKED_PC))));
    send(
        &mut runtime,
        &mut commands,
        RuntimeInput::BridgeEvent(BridgeEvent::HostDisconnected { host_id: LINKED_PC }),
    );
    let host = runtime.management_status().hosts[0];
    assert!(host.bonded && !host.connected && !host.reconnect_paused);
    send(&mut runtime, &mut commands, usb(false));
    for now_ms in [0, 999] {
        send(&mut runtime, &mut commands, RuntimeInput::Tick { now_ms });
        assert!(!commands.contains(&suppression(None)));
    }
    send(
        &mut runtime,
        &mut commands,
        RuntimeInput::Tick { now_ms: 1000 },
    );
    assert!(commands.contains(&suppression(None)));
    connect_ble(&mut runtime, &mut commands, LINKED_PC);
    assert_wired_computer(&runtime, Some(OutputTarget::Ble(LINKED_PC)));
}
