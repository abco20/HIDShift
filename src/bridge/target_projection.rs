use super::{BleHostStateMachine, BridgeError, BridgeEvent, BridgeState, HostRuntimeState};
use crate::ids::HostId;
use crate::output_target::OutputTarget::{Ble, Wired};
use crate::output_target::OutputTargetAvailability::{ConnectedNotReady, Unavailable};
use crate::output_target::routing::{RoutingInputs, TransitionReason};

pub(super) struct TargetProjection {
    pub(super) inputs: RoutingInputs,
    pub(super) reason: TransitionReason,
    host_override: Option<(HostId, Option<HostRuntimeState>)>,
}

impl TargetProjection {
    pub(super) fn from_event<const HOSTS: usize, const USB: usize>(
        state: &BridgeState<HOSTS, USB>,
        event: &BridgeEvent,
    ) -> Result<Option<Self>, BridgeError> {
        use TransitionReason::*;

        let mut inputs = state.routing_inputs();
        let mut reason = ReadinessChanged;
        let mut host_override = None;
        let current_host = |host_id| state.hosts.host(host_id).copied();

        match *event {
            BridgeEvent::SelectOutputTarget { target } => {
                inputs.selected = target
                    .validate()
                    .map_err(|_| BridgeError::InvalidOutputTarget)?;
                reason = Select;
            }
            BridgeEvent::SetWiredHostLink { host } => {
                inputs.linked = host;
                reason = LinkChanged;
            }
            BridgeEvent::WiredAvailabilityChanged { availability } => {
                if availability == Unavailable && inputs.wired != Unavailable {
                    reason = WiredLost;
                }
                inputs.wired = availability;
                inputs.unconfigured_timed_out &= availability == ConnectedNotReady;
            }
            BridgeEvent::WiredPresentationChanging => {
                inputs.wired = ConnectedNotReady;
                inputs.unconfigured_timed_out = false;
            }
            BridgeEvent::WiredUnconfiguredTimedOut => {
                if inputs.wired == ConnectedNotReady && !inputs.unconfigured_timed_out {
                    inputs.unconfigured_timed_out = true;
                    reason = WiredLost;
                }
            }
            BridgeEvent::HostConnected { host_id } => {
                let mut host = current_host(host_id).unwrap_or_default();
                if !host.reconnect_paused {
                    host.on_connected();
                    host_override = Some((host_id, Some(host)));
                }
            }
            BridgeEvent::HostDisconnected { host_id } => {
                host_override = Some((host_id, None));
                reason = BleDisconnected(host_id);
            }
            BridgeEvent::HostSecurityChanged {
                host_id,
                encrypted,
                bonded,
                bond,
            } => {
                let mut host = current_host(host_id).unwrap_or_default();
                let replacing_link =
                    host.bond_generation.is_some() && inputs.linked == Some(host_id);
                if host.on_security_changed(encrypted, bonded, bond) && replacing_link {
                    inputs.linked = None;
                    reason = LinkChanged;
                }
                if bonded && state.pairable_host() == Some(host_id) {
                    host.reconnect_paused = false;
                }
                host_override = Some((host_id, Some(host)));
            }
            BridgeEvent::CccdChanged {
                host_id,
                report,
                enabled,
            } => {
                let mut host = current_host(host_id).unwrap_or_default();
                host.on_cccd_changed(report, enabled);
                host_override = Some((host_id, Some(host)));
            }
            BridgeEvent::EnterPairingMode { session } => {
                if let Some(mut host) = current_host(session.host_id) {
                    host.reconnect_paused = false;
                    host_override = Some((session.host_id, Some(host)));
                }
            }
            BridgeEvent::SetHostReconnectPaused { host_id, paused } => {
                let Some(mut host) = current_host(host_id) else {
                    return Ok(None);
                };
                if paused && !host.reconnect_paused {
                    reason = Pause(host_id);
                    host.on_disconnected();
                }
                host.reconnect_paused = paused;
                host_override = Some((host_id, Some(host)));
            }
            BridgeEvent::ClearHost { host_id } => {
                if state.hosts.host(host_id).is_none() {
                    return Ok(None);
                }
                host_override = Some((host_id, None));
                reason = Forget(host_id);
                if inputs.linked == Some(host_id) {
                    inputs.linked = None;
                }
                if inputs.selected == Ble(host_id) {
                    inputs.selected = Wired;
                }
            }
            _ => return Ok(None),
        }

        Ok(Some(Self {
            inputs,
            reason,
            host_override,
        }))
    }

    pub(super) fn host_after<'a, const HOSTS: usize>(
        &'a self,
        hosts: &'a BleHostStateMachine<HOSTS>,
        host: HostId,
    ) -> Option<&'a HostRuntimeState> {
        match &self.host_override {
            Some((changed, state)) if *changed == host => state.as_ref(),
            _ => hosts.host(host),
        }
    }
}
