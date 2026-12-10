use super::target::TargetUpdate;
use super::{Bridge, BridgeError, BridgeEvent};
use crate::output_target::OutputTarget;

#[derive(Clone, Copy, Debug, Default)]
pub struct ControlDemand {
    pub ble: usize,
    pub device: usize,
    pub usb: usize,
    pub storage: usize,
    pub status: usize,
    pub effects: usize,
}

impl ControlDemand {
    pub(crate) const fn total(self) -> usize {
        self.ble + self.device + self.usb + self.storage + self.status + self.effects
    }

    pub(crate) fn append(&mut self, other: Self) {
        self.ble += other.ble;
        self.device += other.device;
        self.usb += other.usb;
        self.storage += other.storage;
        self.status += other.status;
        self.effects += other.effects;
    }
}

impl<const HOSTS: usize, const USB: usize> Bridge<HOSTS, USB> {
    pub(crate) fn validate_event(
        &self,
        event: &BridgeEvent,
        capacity: usize,
    ) -> Result<ControlDemand, BridgeError> {
        Ok(self.prepare_control_event(event, capacity)?.0)
    }

    pub(crate) fn prepare_control_event(
        &self,
        event: &BridgeEvent,
        capacity: usize,
    ) -> Result<(ControlDemand, Option<TargetUpdate>), BridgeError> {
        let mut demand = ControlDemand::default();
        let led_sinks = self
            .state
            .usb_hid_interfaces
            .iter()
            .flatten()
            .filter(|sink| sink.led_output.is_some())
            .count();
        let active_host = self.state.hosts.active_target();
        let pairable = self.state.pairable_host();
        match *event {
            BridgeEvent::InputFrame(_) => {}
            BridgeEvent::HostConnected { host_id } => {
                self.state.hosts.validate_upsert(host_id)?;
                demand.status = 1;
            }
            BridgeEvent::HostDisconnected { .. } => demand.status = 1,
            BridgeEvent::HostSecurityChanged {
                host_id,
                bonded,
                bond,
                ..
            } => {
                self.state.hosts.validate_upsert(host_id)?;
                let current = self.state.hosts.host(host_id);
                let current_bond = current.and_then(|host| host.bond);
                let was_bonded = current.is_some_and(|host| host.bonded);
                let pairing_completed = bonded && pairable == Some(host_id);
                demand.storage = usize::from(
                    was_bonded != (bonded || current_bond.is_some())
                        || (bond.is_some() && bond != current_bond)
                        || (pairing_completed && current.is_some_and(|host| host.reconnect_paused)),
                );
                demand.ble = usize::from(pairing_completed);
                demand.status = 1;
            }
            BridgeEvent::CccdChanged {
                host_id,
                report,
                enabled,
            } => {
                self.state.hosts.validate_upsert(host_id)?;
                let was_enabled = self
                    .state
                    .hosts
                    .host(host_id)
                    .is_some_and(|host| host.stored_report_ready.get(report));
                demand.storage = usize::from(was_enabled != enabled);
                demand.status = 1;
            }
            BridgeEvent::UsbHidInterfaceConnected {
                interface_id,
                led_output,
                ..
            } => {
                let existing = self.state.usb_hid_interface(interface_id);
                if existing.is_none() && self.state.usb_hid_interfaces.iter().all(Option::is_some) {
                    return Err(BridgeError::UsbHidInterfaceCapacity);
                }
                if self.uses_wired_leds() || active_host.is_some() {
                    demand.usb = led_sinks + usize::from(led_output.is_some())
                        - usize::from(existing.is_some_and(|sink| sink.led_output.is_some()));
                }
            }
            BridgeEvent::HostKeyboardLedChanged { host_id, .. } => {
                self.state.hosts.validate_upsert(host_id)?;
                if active_host == Some(host_id) {
                    demand.usb = led_sinks;
                }
            }
            BridgeEvent::WiredKeyboardLedChanged { .. } => {
                if self.uses_wired_leds() {
                    demand.usb = led_sinks;
                }
            }
            BridgeEvent::SetHostName {
                host_id,
                name,
                automatic,
            } => {
                self.state.hosts.validate_upsert(host_id)?;
                let previous = self.state.hosts.host(host_id);
                demand.storage = usize::from(
                    previous
                        .is_some_and(|host| host.name != name || host.automatic_name != automatic)
                        || (previous.is_none() && (automatic || !name.as_bytes().is_empty())),
                );
                demand.status = 1;
            }
            BridgeEvent::EnterPairingMode { session } => {
                demand.ble = 1 + usize::from(pairable.is_some_and(|host| host != session.host_id));
                demand.storage = usize::from(
                    self.state
                        .hosts
                        .host(session.host_id)
                        .is_some_and(|host| host.reconnect_paused),
                );
                demand.status = 1;
            }
            BridgeEvent::PairingModeExpired { host_id } => {
                if pairable == Some(host_id) {
                    demand.ble = 1;
                    demand.status = 1;
                }
            }
            BridgeEvent::ClearHost { host_id } => {
                let known = self.state.hosts.host(host_id).is_some();
                demand.ble = usize::from(known) + usize::from(pairable == Some(host_id));
                demand.storage = usize::from(known);
                demand.status = usize::from(known || pairable == Some(host_id));
            }
            BridgeEvent::SetHostReconnectPaused { host_id, paused } => {
                if let Some(host) = self.state.hosts.host(host_id) {
                    let changed = host.reconnect_paused != paused;
                    demand.status = 1;
                    demand.ble = usize::from(!paused || changed);
                    demand.storage = usize::from(changed);
                }
            }
            BridgeEvent::SetWiredHostLink { host } => {
                if let Some(host) = host {
                    host.validated()
                        .map_err(|_| BridgeError::InvalidOutputTarget)?;
                }
                demand.storage = usize::from(self.state.wired_ble_host != host);
                demand.status = demand.storage;
            }
            BridgeEvent::SelectOutputTarget { .. }
            | BridgeEvent::WiredAvailabilityChanged { .. }
            | BridgeEvent::WiredUnconfiguredTimedOut
            | BridgeEvent::WiredPresentationChanging => demand.status = 1,
            BridgeEvent::UsbDeviceRemoved { .. } | BridgeEvent::ResetInputDevice { .. } => {
                demand = self.input_removal_demand();
                demand.status = usize::from(matches!(event, BridgeEvent::UsbDeviceRemoved { .. }));
            }
        }
        let update = self.plan_target_update(event)?;
        if let Some(update) = &update {
            let routing = update.demand(led_sinks);
            demand.append(ControlDemand {
                storage: routing.storage.saturating_sub(demand.storage),
                ..routing
            });
        }
        if demand.total() > capacity {
            return Err(BridgeError::ActionCapacity);
        }
        Ok((demand, update))
    }

    pub(crate) fn input_removal_demand(&self) -> ControlDemand {
        let mut demand = ControlDemand::default();
        match self.state.output_target.active {
            Some(OutputTarget::Wired) => demand.device = 3,
            Some(target @ OutputTarget::Ble(_)) => demand.ble = self.report_readiness(target).len(),
            None => {}
        }
        demand
    }
}
