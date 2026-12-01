use super::{Bridge, BridgeError, BridgeEvent};
use crate::output_target::{OutputTarget, OutputTargetAvailability};
use crate::reports::ReportKind;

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

impl<const HOSTS: usize> Bridge<HOSTS> {
    pub(crate) fn validate_event(
        &self,
        event: &BridgeEvent,
        capacity: usize,
    ) -> Result<ControlDemand, BridgeError> {
        let mut demand = ControlDemand::default();
        let led_sinks = self
            .state
            .usb_hid_interfaces
            .iter()
            .filter(|sink| sink.keyboard_led_sink)
            .count();
        let selected = self.state.output_target.selected;
        let active_host = self.state.hosts.active_target();
        let pairable = self.state.pairable_host;
        match *event {
            BridgeEvent::InputFrame(_) => {}
            BridgeEvent::HostConnected { host_id } => {
                self.state.hosts.validate_upsert(host_id)?;
                demand.status = 1;
            }
            BridgeEvent::HostDisconnected { host_id } => {
                demand = if self.state.output_target.active == Some(OutputTarget::Ble(host_id))
                    && let Some(target) = self.next_ready_output_target()
                {
                    self.transition_demand(target, false, led_sinks)?
                } else {
                    ControlDemand {
                        status: 1,
                        ..ControlDemand::default()
                    }
                };
            }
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
                demand.storage = usize::from(
                    was_bonded != (bonded || current_bond.is_some())
                        || (bond.is_some() && bond != current_bond),
                );
                demand.ble = usize::from(bonded && pairable == Some(host_id));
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
                keyboard_led_sink,
                ..
            } => {
                let existing = self
                    .state
                    .usb_hid_interfaces
                    .iter()
                    .find(|sink| sink.interface_id == interface_id);
                if existing.is_none() && self.state.usb_hid_interfaces.is_full() {
                    return Err(BridgeError::UsbHidInterfaceCapacity);
                }
                if selected == OutputTarget::Wired || active_host.is_some() {
                    demand.usb = led_sinks + usize::from(keyboard_led_sink)
                        - usize::from(existing.is_some_and(|sink| sink.keyboard_led_sink));
                }
            }
            BridgeEvent::HostKeyboardLedChanged { host_id, .. } => {
                self.state.hosts.validate_upsert(host_id)?;
                if active_host == Some(host_id) {
                    demand.usb = led_sinks;
                }
            }
            BridgeEvent::WiredKeyboardLedChanged { .. } => {
                if selected == OutputTarget::Wired {
                    demand.usb = led_sinks;
                }
            }
            BridgeEvent::SetHostName { host_id, name } => {
                self.state.hosts.validate_upsert(host_id)?;
                let previous = self
                    .state
                    .hosts
                    .host(host_id)
                    .map_or(crate::storage::FixedName::empty(), |host| host.name);
                demand.storage = usize::from(name != previous);
                demand.status = 1;
            }
            BridgeEvent::EnterPairingMode { host_id } => {
                demand.ble = 1 + usize::from(pairable.is_some_and(|host| host != host_id));
                demand.status = 1;
            }
            BridgeEvent::PairingModeExpired { host_id } => {
                if pairable == Some(host_id) {
                    demand.ble = 1;
                    demand.status = 1;
                }
            }
            BridgeEvent::ClearHost { host_id } => {
                demand.ble = usize::from(pairable == Some(host_id));
                if active_host == Some(host_id) {
                    demand.ble += self.ready_report_count(OutputTarget::Ble(host_id));
                    demand.usb = led_sinks;
                }
                if self.state.hosts.host(host_id).is_some() {
                    demand.ble += 1;
                    demand.storage = 1;
                    demand.status = 1;
                }
            }
            BridgeEvent::SwitchTarget { target } => {
                demand = self.transition_demand(OutputTarget::Ble(target), true, led_sinks)?;
            }
            BridgeEvent::SelectOutputTarget { target } => {
                demand = self.transition_demand(target, true, led_sinks)?;
            }
            BridgeEvent::WiredAvailabilityChanged { availability } => {
                if selected == OutputTarget::Wired
                    && availability == OutputTargetAvailability::Ready
                {
                    demand.device = 3;
                    demand.usb = led_sinks;
                }
                demand.status = 1;
            }
            BridgeEvent::UsbDeviceRemoved { .. } | BridgeEvent::ResetInputDevice { .. } => {
                demand = self.input_removal_demand();
                demand.status = usize::from(matches!(event, BridgeEvent::UsbDeviceRemoved { .. }));
            }
        }
        if demand.total() > capacity {
            return Err(BridgeError::ActionCapacity);
        }
        Ok(demand)
    }

    pub(crate) fn input_removal_demand(&self) -> ControlDemand {
        let mut demand = ControlDemand::default();
        match self.state.output_target.active {
            Some(OutputTarget::Wired) => demand.device = 3,
            Some(target @ OutputTarget::Ble(_)) => demand.ble = self.ready_report_count(target),
            None => {}
        }
        demand
    }

    fn transition_demand(
        &self,
        target: OutputTarget,
        release: bool,
        led_sinks: usize,
    ) -> Result<ControlDemand, BridgeError> {
        target
            .validate()
            .map_err(|_| BridgeError::InvalidOutputTarget)?;
        let mut demand = ControlDemand {
            status: 1,
            ..ControlDemand::default()
        };
        if self.state.output_target.selected == target {
            return Ok(demand);
        }
        if let OutputTarget::Ble(host) = target {
            self.state.hosts.validate_upsert(host)?;
        }
        if release && let Some(active) = self.state.output_target.active {
            match active {
                OutputTarget::Wired => demand.device = 3,
                OutputTarget::Ble(_) => demand.ble = self.ready_report_count(active),
            }
        }
        demand.storage = 1;
        demand.device += 1;
        match target {
            OutputTarget::Ble(_) => {
                demand.ble += 1;
                demand.usb = led_sinks;
            }
            OutputTarget::Wired
                if self.state.wired_availability == OutputTargetAvailability::Ready =>
            {
                demand.device += 3;
                demand.usb = led_sinks;
            }
            OutputTarget::Wired => {}
        }
        Ok(demand)
    }

    fn ready_report_count(&self, target: OutputTarget) -> usize {
        [
            ReportKind::Keyboard,
            ReportKind::Mouse,
            ReportKind::Consumer,
        ]
        .into_iter()
        .filter(|&kind| match target {
            OutputTarget::Wired => true,
            OutputTarget::Ble(host) => self.can_send(host, kind),
        })
        .count()
    }
}
