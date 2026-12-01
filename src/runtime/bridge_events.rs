use super::{
    BleTaskCommand, BridgeRuntime, DeviceTaskCommand, PAIRING_MODE_TIMEOUT_MS, PairingModeState,
    RuntimeCommand, RuntimeError, push_command,
};
use crate::ble::{BleHostAdapterEvent, bridge_events_from_ble_host_event};
use crate::bridge::{BridgeAction, BridgeEvent};
use crate::ids::HostId;
use crate::interchip::ActivateProfile;
use crate::output_target::OutputTarget;
use crate::storage::StoragePersistPriority;

impl<const HOSTS: usize, const USB_INTERFACES: usize> BridgeRuntime<HOSTS, USB_INTERFACES> {
    pub fn handle_ble_host_event<
        const COMMANDS: usize,
        const ACTIONS: usize,
        const EVENTS: usize,
    >(
        &mut self,
        host_id: HostId,
        event: BleHostAdapterEvent<'_>,
        commands: &mut heapless::Vec<RuntimeCommand, COMMANDS>,
    ) -> Result<(), RuntimeError> {
        commands.clear();
        let mut events = heapless::Vec::<BridgeEvent, EVENTS>::new();
        bridge_events_from_ble_host_event(host_id, event, &mut events)?;

        for event in events {
            self.handle_bridge_event_append::<COMMANDS, ACTIONS>(event, commands)?;
        }

        Ok(())
    }

    pub(super) fn handle_bridge_event<const COMMANDS: usize, const ACTIONS: usize>(
        &mut self,
        event: BridgeEvent,
        commands: &mut heapless::Vec<RuntimeCommand, COMMANDS>,
    ) -> Result<(), RuntimeError> {
        commands.clear();
        self.handle_bridge_event_append::<COMMANDS, ACTIONS>(event, commands)
    }

    pub(super) fn handle_bridge_event_append<const COMMANDS: usize, const ACTIONS: usize>(
        &mut self,
        event: BridgeEvent,
        commands: &mut heapless::Vec<RuntimeCommand, COMMANDS>,
    ) -> Result<(), RuntimeError> {
        let persist_priority = storage_persist_priority_for_event(&event);
        let mut actions = heapless::Vec::<BridgeAction, ACTIONS>::new();
        let demand = self.bridge.validate_event(&event, ACTIONS)?;
        self.validate_persistence(demand)?;
        if demand.total() > COMMANDS - commands.len() {
            return Err(RuntimeError::CommandCapacity);
        }
        self.observe_bridge_event(&event);
        self.bridge.handle_event_in_place(event, &mut actions)?;

        for action in actions {
            self.dispatch_bridge_action(action, persist_priority, commands)?;
        }

        Ok(())
    }

    fn observe_bridge_event(&mut self, event: &BridgeEvent) {
        match event {
            BridgeEvent::HostConnected { host_id } => {
                if let Some(value) = host_id.0.checked_sub(1).and_then(|index| {
                    self.diagnostics_state
                        .host_last_connected_seconds
                        .get_mut(index as usize)
                }) {
                    *value = self.now_ms.saturating_div(1000).min(u32::MAX as u64) as u32;
                }
                self.record_history(1, host_id.0, 0, 0, 0)
            }
            BridgeEvent::HostDisconnected { host_id } => {
                if let Some(value) = host_id.0.checked_sub(1).and_then(|index| {
                    self.diagnostics_state
                        .host_last_disconnected_seconds
                        .get_mut(index as usize)
                }) {
                    *value = self.now_ms.saturating_div(1000).min(u32::MAX as u64) as u32;
                }
                self.record_history(2, host_id.0, 0, 0, 0);
            }
            BridgeEvent::SwitchTarget { target } => self.record_history(5, target.0, 0, 0, 0),
            BridgeEvent::EnterPairingMode { host_id } => self.record_history(6, host_id.0, 0, 0, 0),
            _ => {}
        }
        match event {
            BridgeEvent::EnterPairingMode { host_id }
                if self.pairing_mode.map(|state| state.host_id) != Some(*host_id) =>
            {
                self.pairing_mode = Some(PairingModeState {
                    host_id: *host_id,
                    deadline_ms: self
                        .pairing_mode
                        .map(|state| state.deadline_ms)
                        .unwrap_or(PAIRING_MODE_TIMEOUT_MS),
                });
            }
            BridgeEvent::EnterPairingMode { .. } => {}
            BridgeEvent::PairingModeExpired { host_id } | BridgeEvent::ClearHost { host_id }
                if self.pairing_mode.map(|state| state.host_id) == Some(*host_id) =>
            {
                self.pairing_mode = None;
            }
            BridgeEvent::HostSecurityChanged {
                host_id,
                bonded: true,
                ..
            } if self.pairing_mode.map(|state| state.host_id) == Some(*host_id) => {
                self.pairing_mode = None;
            }
            _ => {}
        }
    }

    pub(super) fn dispatch_bridge_action<const COMMANDS: usize>(
        &mut self,
        action: BridgeAction,
        persist_priority: Option<StoragePersistPriority>,
        commands: &mut heapless::Vec<RuntimeCommand, COMMANDS>,
    ) -> Result<(), RuntimeError> {
        match action {
            BridgeAction::Notify {
                target,
                report,
                reason,
            } => match target {
                OutputTarget::Ble(host_id) => push_command(
                    commands,
                    RuntimeCommand::BleCommand(BleTaskCommand::Notify {
                        host_id,
                        report: report.into(),
                        reason,
                    }),
                ),
                OutputTarget::Wired => {
                    if self.mirror.presentation_transition_pending {
                        return Ok(());
                    }
                    push_command(
                        commands,
                        RuntimeCommand::DeviceCommand(DeviceTaskCommand::StandardReport {
                            report,
                            reason,
                        }),
                    )
                }
            },
            BridgeAction::AllowPairing { host_id } => push_command(
                commands,
                RuntimeCommand::BleCommand(BleTaskCommand::AllowPairing { host_id }),
            ),
            BridgeAction::RejectPairing { host_id } => push_command(
                commands,
                RuntimeCommand::BleCommand(BleTaskCommand::RejectPairing { host_id }),
            ),
            BridgeAction::ClearBond { host_id, bond } => push_command(
                commands,
                RuntimeCommand::BleCommand(BleTaskCommand::ClearBond { host_id, bond }),
            ),
            BridgeAction::ActivateInput { host_id } => push_command(
                commands,
                RuntimeCommand::BleCommand(BleTaskCommand::ActivateInput { host_id }),
            ),
            BridgeAction::ActivateWired { operation_id } => {
                let target = self.effective_mirror_candidate();
                let mirror = target.and_then(|candidate| self.mirror_profile_hash(candidate));
                self.mirror.presentation_transition_pending = true;
                self.mirror.transition_mirror_target = target;
                self.bridge.hold_wired_presentation_transition();
                push_command(
                    commands,
                    RuntimeCommand::DeviceCommand(match mirror {
                        Some(profile_hash) => DeviceTaskCommand::ActivateMirror(ActivateProfile {
                            operation_id,
                            profile_hash,
                        }),
                        None => DeviceTaskCommand::ActivateFallback { operation_id },
                    }),
                )
            }
            BridgeAction::EnsureFallback { operation_id } => {
                self.mirror.presentation_transition_pending = true;
                self.mirror.transition_mirror_target = None;
                self.mirror.active_mirror_target = None;
                push_command(
                    commands,
                    RuntimeCommand::DeviceCommand(DeviceTaskCommand::ActivateFallback {
                        operation_id,
                    }),
                )
            }
            BridgeAction::UsbSetKeyboardLeds {
                interface_id,
                device_id,
                leds,
            } => {
                let keyboard = self
                    .usb_hid_interface(interface_id)
                    .ok_or(RuntimeError::UsbHidInterfaceNotRegistered { interface_id })?;
                let led_output = keyboard
                    .led_output
                    .ok_or(RuntimeError::UsbHidInterfaceNotRegistered { interface_id })?;
                let bytes = led_output.build(leds)?;
                push_command(
                    commands,
                    RuntimeCommand::UsbKeyboardLedWrite {
                        interface_id,
                        device_id,
                        bytes,
                    },
                )
            }
            BridgeAction::PersistProfiles => self.push_storage_snapshot(
                commands,
                persist_priority.unwrap_or(StoragePersistPriority::Normal),
            ),
            BridgeAction::StatusChanged(status) => {
                if status.pairable_host.is_none() {
                    self.pairing_mode = None;
                }
                let snapshot = self.next_status_snapshot(status);
                push_command(commands, RuntimeCommand::StatusChanged(snapshot))
            }
        }
    }
}

const fn storage_persist_priority_for_event(event: &BridgeEvent) -> Option<StoragePersistPriority> {
    match event {
        BridgeEvent::HostSecurityChanged { .. }
        | BridgeEvent::ClearHost { .. }
        | BridgeEvent::SetHostName { .. } => Some(StoragePersistPriority::Critical),
        BridgeEvent::CccdChanged { .. } => Some(StoragePersistPriority::Normal),
        BridgeEvent::HostDisconnected { .. } | BridgeEvent::SwitchTarget { .. } => {
            Some(StoragePersistPriority::Lazy)
        }
        _ => None,
    }
}
