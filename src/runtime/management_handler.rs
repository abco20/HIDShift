//! Management command execution and protocol response projection.

mod settings;
mod status;

use super::control::start_pairing_event;
use super::{BleTaskCommand, BridgeRuntime, RuntimeCommand, RuntimeError, push_command};
use crate::bridge::BridgeEvent;
use crate::ids::{BondGeneration, HostId};
use crate::management::{
    ManagementCommand, ManagementDestination, ManagementRequest, ManagementResponse,
    ManagementResponsePayload, ManagementResult, ManagementSettingsBatch,
};
use crate::output_target::{OutputTarget, StoredMirrorTarget};
use crate::settings::SettingTarget;
use crate::storage::{FixedName, StoragePersistPriority};

impl<const HOSTS: usize, const USB_INTERFACES: usize> BridgeRuntime<HOSTS, USB_INTERFACES> {
    pub(super) fn handle_management_request<const COMMANDS: usize, const ACTIONS: usize>(
        &mut self,
        destination: ManagementDestination,
        request: ManagementRequest,
        now_ms: u64,
        commands: &mut heapless::Vec<RuntimeCommand, COMMANDS>,
    ) -> Result<(), RuntimeError> {
        let (result, payload) = self.execute_management_command::<COMMANDS, ACTIONS>(
            destination,
            request.command,
            now_ms,
            commands,
        )?;
        let response = ManagementResponse {
            request_id: request.request_id,
            result,
            payload,
        };
        if let Some(host_id) = self_disconnect_host(
            destination,
            request.command,
            self.bridge.state().wired_ble_host,
        ) {
            // Keep the reply in the release FIFO ahead of any local disconnect.
            let index = commands.iter().position(|command| matches!(command,
                RuntimeCommand::BleCommand(BleTaskCommand::SetHostReconnectPaused { host_id: host, paused: true }
                    | BleTaskCommand::SetWiredSuppression { host: Some(host) }) if *host == host_id
            )).unwrap_or(commands.len());
            return commands
                .insert(
                    index,
                    RuntimeCommand::BleCommand(BleTaskCommand::ManagementResponse {
                        host_id,
                        response,
                    }),
                )
                .map_err(|_| RuntimeError::CommandCapacity);
        }
        push_command(
            commands,
            RuntimeCommand::ManagementResponse {
                destination,
                response,
            },
        )
    }

    fn execute_management_command<const COMMANDS: usize, const ACTIONS: usize>(
        &mut self,
        destination: ManagementDestination,
        command: ManagementCommand,
        now_ms: u64,
        commands: &mut heapless::Vec<RuntimeCommand, COMMANDS>,
    ) -> Result<(ManagementResult, ManagementResponsePayload), RuntimeError> {
        let result = if management_command_requires_storage(&command)
            && !self.storage_health.allows_persistent_mutation()
        {
            ManagementResult::Unavailable
        } else if let Err(result) = self.check_management_bond(command) {
            result
        } else if let Some(event) = self.management_bridge_event(command, now_ms) {
            match event {
                Ok(event) => {
                    self.apply_bridge_event::<COMMANDS, ACTIONS>(event, commands)?;
                    ManagementResult::Ok
                }
                Err(result) => result,
            }
        } else {
            match command {
                ManagementCommand::GetStatus => ManagementResult::Ok,
                ManagementCommand::GetHostInfo(host_id) => self.management_host_result(host_id),
                ManagementCommand::GetUsbDevice { index, name_offset } => {
                    if let Some(device) = self.management_usb_device(index, name_offset) {
                        return Ok((
                            ManagementResult::Ok,
                            ManagementResponsePayload::UsbDevice(device),
                        ));
                    }
                    ManagementResult::NotFound
                }
                ManagementCommand::GetDiagnostics
                | ManagementCommand::GetHistory { .. }
                | ManagementCommand::GetSchema
                | ManagementCommand::GetClientSession
                | ManagementCommand::GetBondState
                | ManagementCommand::GetUpperBondState => ManagementResult::Ok,
                ManagementCommand::GetHostTiming(host_id) => {
                    if valid_management_host::<HOSTS>(host_id) {
                        ManagementResult::Ok
                    } else {
                        ManagementResult::InvalidHost
                    }
                }
                ManagementCommand::GetSetting { id, target } => {
                    if self.setting_value(id, target).is_some() {
                        ManagementResult::Ok
                    } else {
                        ManagementResult::InvalidSetting
                    }
                }
                ManagementCommand::GetSettingsBatch {
                    target,
                    start_index,
                } => {
                    return Ok(
                        match ManagementSettingsBatch::from_values(target, start_index, |id| {
                            self.setting_value(id, target)
                        }) {
                            Some(batch) => (
                                ManagementResult::Ok,
                                ManagementResponsePayload::SettingsBatch(batch),
                            ),
                            None => (
                                ManagementResult::InvalidSetting,
                                ManagementResponsePayload::None,
                            ),
                        },
                    );
                }
                ManagementCommand::SetSetting {
                    id, target, value, ..
                } => {
                    self.apply_management_setting::<COMMANDS, ACTIONS>(id, target, value, commands)?
                }
                ManagementCommand::StartPairing(_)
                | ManagementCommand::ForgetHost(_)
                | ManagementCommand::DisconnectHost(_)
                | ManagementCommand::ConnectHost(_)
                | ManagementCommand::SetHostName { .. }
                | ManagementCommand::SetBondHostName(_)
                | ManagementCommand::CancelPairing
                | ManagementCommand::SelectOutputTarget(_) => {
                    unreachable!("handled by management_bridge_event")
                }
                ManagementCommand::GetOutputTargetStatus => ManagementResult::Ok,
                // Update mode is handled exclusively by the local Host UART.
                ManagementCommand::EnterDeviceUpdateMode(_) => ManagementResult::Unavailable,
                ManagementCommand::GetMirrorCandidate(candidate) => {
                    if self.mirror.mirror_candidates.get(candidate).is_some() {
                        ManagementResult::Ok
                    } else {
                        ManagementResult::NotFound
                    }
                }
                ManagementCommand::SetMirrorTarget(candidate) => {
                    if let Some(metadata) = self.mirror.mirror_candidates.get(candidate) {
                        self.bridge
                            .set_mirror_target(Some(StoredMirrorTarget(metadata.stable_id)));
                        self.push_storage_snapshot(commands, StoragePersistPriority::Critical)?;
                        if self.bridge.state().output_target.selected == OutputTarget::Wired {
                            self.begin_presentation_transition(
                                self.effective_mirror_candidate(),
                                commands,
                            )?;
                        }
                        ManagementResult::Ok
                    } else {
                        ManagementResult::NotFound
                    }
                }
                ManagementCommand::ClearMirrorTarget => {
                    self.bridge.set_mirror_target(None);
                    self.push_storage_snapshot(commands, StoragePersistPriority::Critical)?;
                    if self.bridge.state().output_target.selected == OutputTarget::Wired {
                        self.begin_presentation_transition(None, commands)?;
                    }
                    ManagementResult::Ok
                }
                ManagementCommand::SetWiredHostLink { .. } => {
                    unreachable!("handled by management_bridge_event")
                }
            }
        };
        Ok((
            result,
            self.management_response_payload(destination, command, result),
        ))
    }

    /// Resolve policy shared by management preflight and execution.
    pub(super) fn management_bridge_event(
        &self,
        command: ManagementCommand,
        now_ms: u64,
    ) -> Option<Result<BridgeEvent, ManagementResult>> {
        let hosts = &self.bridge.state().hosts;
        Some(match command {
            ManagementCommand::SelectOutputTarget(target) => {
                let target = target.to_output_target();
                if target.validate().is_err()
                    || matches!(target, OutputTarget::Ble(host) if !valid_management_host::<HOSTS>(host))
                {
                    Err(ManagementResult::InvalidHost)
                } else if matches!(target, OutputTarget::Ble(host_id)
                    if self.bridge.state().wired_ble_host != Some(host_id)
                        && hosts.host(host_id).is_some_and(|host| host.reconnect_paused))
                {
                    Err(ManagementResult::Unavailable)
                } else {
                    Ok(BridgeEvent::SelectOutputTarget { target })
                }
            }
            ManagementCommand::SetWiredHostLink { ble_host, .. } => {
                if ble_host.is_some_and(|host| {
                    !valid_management_host::<HOSTS>(host) || hosts.host(host).is_none()
                }) {
                    Err(ManagementResult::HostNotFound)
                } else {
                    Ok(BridgeEvent::SetWiredHostLink { host: ble_host })
                }
            }
            ManagementCommand::StartPairing(host_id) => {
                if !valid_management_host::<HOSTS>(host_id) {
                    Err(ManagementResult::InvalidHost)
                } else if hosts.host(host_id).is_some_and(|host| host.has_bond()) {
                    Err(ManagementResult::HostAlreadyBonded)
                } else {
                    Ok(start_pairing_event(host_id, now_ms))
                }
            }
            ManagementCommand::CancelPairing => self
                .pairing_mode()
                .map(|session| BridgeEvent::PairingModeExpired {
                    host_id: session.host_id,
                })
                .ok_or(ManagementResult::NotFound),
            ManagementCommand::ForgetHost(host_id) => match self.management_host_result(host_id) {
                ManagementResult::Ok => Ok(BridgeEvent::ClearHost { host_id }),
                error => Err(error),
            },
            ManagementCommand::DisconnectHost(host_id)
            | ManagementCommand::ConnectHost(host_id) => {
                match self.management_host_result(host_id) {
                    ManagementResult::Ok
                        if hosts.host(host_id).is_some_and(|host| host.has_bond()) =>
                    {
                        Ok(BridgeEvent::SetHostReconnectPaused {
                            host_id,
                            paused: matches!(command, ManagementCommand::DisconnectHost(_)),
                        })
                    }
                    ManagementResult::Ok => Err(ManagementResult::HostNotFound),
                    error => Err(error),
                }
            }
            ManagementCommand::SetHostName { host_id, name } => {
                self.host_name_event(host_id, name, false)
            }
            ManagementCommand::SetBondHostName(update) => self
                .host_for_generation(update.generation())
                .ok_or(ManagementResult::BondChanged)
                .and_then(|host_id| self.host_name_event(host_id, update.name(), true)),
            _ => return None,
        })
    }

    fn host_name_event(
        &self,
        host_id: HostId,
        name: crate::management::ManagementHostName,
        automatic: bool,
    ) -> Result<BridgeEvent, ManagementResult> {
        let status = self.management_host_result(host_id);
        if status != ManagementResult::Ok {
            return Err(status);
        }
        if automatic
            && self
                .bridge
                .state()
                .hosts
                .host(host_id)
                .is_some_and(|host| !host.automatic_name && !host.name.as_bytes().is_empty())
        {
            return Err(ManagementResult::Unavailable);
        }
        let name = core::str::from_utf8(name.as_bytes())
            .ok()
            .and_then(FixedName::from_ascii)
            .ok_or(ManagementResult::InvalidName)?;
        Ok(BridgeEvent::SetHostName {
            host_id,
            name,
            automatic,
        })
    }

    fn host_for_generation(&self, generation: Option<BondGeneration>) -> Option<HostId> {
        let generation = generation?;
        self.bridge
            .state()
            .hosts
            .hosts()
            .iter()
            .flatten()
            .find(|host| host.bond_generation == Some(generation))
            .map(|host| host.host_id)
    }

    pub(super) fn check_management_bond(
        &self,
        command: ManagementCommand,
    ) -> Result<(), ManagementResult> {
        let (host, generation) = match command {
            ManagementCommand::SetWiredHostLink {
                ble_host,
                expected_generation: Some(generation),
            } => (ble_host.ok_or(ManagementResult::InvalidHost)?, generation),
            ManagementCommand::SetSetting {
                target,
                expected_generation: Some(generation),
                ..
            } => {
                let SettingTarget::Destination(OutputTarget::Ble(host)) = target else {
                    return Err(ManagementResult::InvalidSetting);
                };
                (host, generation)
            }
            _ => return Ok(()),
        };
        if self.bond_generation(host) == Some(generation) {
            Ok(())
        } else {
            Err(ManagementResult::BondChanged)
        }
    }

    fn management_host_result(&self, host_id: HostId) -> ManagementResult {
        if !valid_management_host::<HOSTS>(host_id) {
            ManagementResult::InvalidHost
        } else if self.bridge.state().hosts.host(host_id).is_none() {
            ManagementResult::HostNotFound
        } else {
            ManagementResult::Ok
        }
    }
}

pub(super) fn self_disconnect_host(
    destination: ManagementDestination,
    command: ManagementCommand,
    linked: Option<HostId>,
) -> Option<HostId> {
    let ManagementDestination::Ble(source) = destination else {
        return None;
    };
    let closing = match command {
        ManagementCommand::DisconnectHost(host) => Some(host),
        ManagementCommand::SetWiredHostLink { ble_host, .. } => ble_host,
        ManagementCommand::SelectOutputTarget(target) => match target.to_output_target() {
            OutputTarget::Wired => linked,
            OutputTarget::Ble(host) => linked.filter(|id| *id == host),
        },
        _ => None,
    };
    closing.filter(|host| *host == source)
}

pub(super) const fn valid_management_host<const HOSTS: usize>(host_id: HostId) -> bool {
    host_id.0 != 0 && (host_id.0 as usize) <= HOSTS && host_id.0 <= crate::ids::HOST_SLOT_MAX
}

pub(super) const fn management_command_requires_storage(command: &ManagementCommand) -> bool {
    matches!(
        command,
        ManagementCommand::StartPairing(_)
            | ManagementCommand::ForgetHost(_)
            | ManagementCommand::DisconnectHost(_)
            | ManagementCommand::ConnectHost(_)
            | ManagementCommand::SetHostName { .. }
            | ManagementCommand::SetBondHostName(_)
            | ManagementCommand::SetSetting { .. }
            | ManagementCommand::SelectOutputTarget(_)
            | ManagementCommand::SetMirrorTarget(_)
            | ManagementCommand::ClearMirrorTarget
            | ManagementCommand::SetWiredHostLink { .. }
    )
}
