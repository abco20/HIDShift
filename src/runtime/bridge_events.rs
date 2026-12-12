use super::mirror::presentation_activation;
use super::{
    BleTaskCommand, BridgeRuntime, ControlDemand, DeviceTaskCommand, RuntimeCommand, RuntimeError,
    push_command,
};
use crate::ble::{BleHostAdapterEvent, bridge_events_from_ble_host_event};
use crate::bridge::{BridgeAction, BridgeEvent};
use crate::ids::HostId;
use crate::output_target::OutputTarget;
use crate::storage::StoragePersistPriority;

impl<const HOSTS: usize, const USB_INTERFACES: usize> BridgeRuntime<HOSTS, USB_INTERFACES> {
    pub(super) fn handle_ble_host_event<
        const COMMANDS: usize,
        const ACTIONS: usize,
        const EVENTS: usize,
    >(
        &mut self,
        host_id: HostId,
        event: BleHostAdapterEvent<'_>,
        commands: &mut heapless::Vec<RuntimeCommand, COMMANDS>,
    ) -> Result<(), RuntimeError> {
        let mut events = heapless::Vec::<BridgeEvent, EVENTS>::new();
        bridge_events_from_ble_host_event(host_id, event, &mut events)?;

        for bridge_event in events {
            self.apply_bridge_event::<COMMANDS, ACTIONS>(bridge_event, commands)?;
        }
        if let BleHostAdapterEvent::Disconnected { reason, tx } = event {
            self.record_ble_disconnect(host_id, reason, tx);
        }

        Ok(())
    }

    pub(super) fn apply_bridge_event<const COMMANDS: usize, const ACTIONS: usize>(
        &mut self,
        event: BridgeEvent,
        commands: &mut heapless::Vec<RuntimeCommand, COMMANDS>,
    ) -> Result<(), RuntimeError> {
        let persist_priority = storage_persist_priority_for_event(&event);
        let mut actions = heapless::Vec::<BridgeAction, ACTIONS>::new();
        let (demand, target_update) = self.bridge.prepare_control_event(&event, ACTIONS)?;
        let demand = self.bridge_demand_with_storage(&event, demand);
        self.validate_persistence(demand)?;
        if demand.total() > COMMANDS - commands.len() {
            return Err(RuntimeError::CommandCapacity);
        }
        if let BridgeEvent::WiredAvailabilityChanged { availability } = event {
            self.mirror.observe_wired_availability(availability);
        }
        self.observe_bridge_event(&event);
        self.bridge
            .handle_control_event(event, target_update, &mut actions)?;

        let can_persist = self.storage_health.allows_persistent_mutation();
        for action in actions {
            if action != BridgeAction::PersistProfiles || can_persist {
                self.dispatch_bridge_action(action, persist_priority, commands)?;
            }
        }

        Ok(())
    }

    pub(super) fn bridge_demand_with_storage(
        &self,
        event: &BridgeEvent,
        mut demand: ControlDemand,
    ) -> ControlDemand {
        // A lost route must stop receiving input even when its replacement
        // selection cannot be saved. These events only persist PC selection.
        if !self.storage_health.allows_persistent_mutation()
            && storage_persist_priority_for_event(event) == Some(StoragePersistPriority::Lazy)
        {
            demand.storage = 0;
        }
        demand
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
            BridgeEvent::EnterPairingMode { session } => {
                self.record_history(6, session.host_id.0, 0, 0, 0)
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
            BridgeAction::SetHostReconnectPaused { host_id, paused } => push_command(
                commands,
                RuntimeCommand::BleCommand(BleTaskCommand::SetHostReconnectPaused {
                    host_id,
                    paused,
                }),
            ),
            BridgeAction::SetWiredSuppression { host } => push_command(
                commands,
                RuntimeCommand::BleCommand(BleTaskCommand::SetWiredSuppression { host }),
            ),
            BridgeAction::ActivateInput { host_id } => push_command(
                commands,
                RuntimeCommand::BleCommand(BleTaskCommand::ActivateInput { host_id }),
            ),
            BridgeAction::ActivateWired { operation_id } => {
                let target = self.effective_mirror_candidate();
                let mirror = target.and_then(|candidate| self.mirror_profile_hash(candidate));
                self.prepare_wired_activation(target, mirror);
                push_command(
                    commands,
                    RuntimeCommand::DeviceCommand(presentation_activation(operation_id, mirror)),
                )
            }
            BridgeAction::EnsureFallback { operation_id } => {
                self.prepare_wired_activation(None, None);
                push_command(
                    commands,
                    RuntimeCommand::DeviceCommand(presentation_activation(operation_id, None)),
                )
            }
            BridgeAction::UsbSetKeyboardLeds {
                interface_id,
                device_id,
                led_output,
                leds,
            } => {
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
        | BridgeEvent::EnterPairingMode { .. }
        | BridgeEvent::SetHostReconnectPaused { .. }
        | BridgeEvent::SetHostName { .. }
        | BridgeEvent::SetWiredHostLink { .. } => Some(StoragePersistPriority::Critical),
        BridgeEvent::CccdChanged { .. } => Some(StoragePersistPriority::Normal),
        BridgeEvent::HostDisconnected { .. }
        | BridgeEvent::WiredAvailabilityChanged { .. }
        | BridgeEvent::WiredUnconfiguredTimedOut => Some(StoragePersistPriority::Lazy),
        _ => None,
    }
}
