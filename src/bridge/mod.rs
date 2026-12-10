mod capacity;
mod control;
mod events;
mod host_state;
mod pairing;
mod state;
mod target;
mod target_projection;
mod usb;

use crate::dataplane::{ActiveRoute, DataPlane, StandardReportReady};
use crate::ids::HostId;
use crate::input::{InputFrame, StandardInputFrame};
use crate::key_mapping::DestinationMappingSettings;
use crate::output_target::OutputTarget;
use crate::reports::ReportKind;
use events::push_action;

pub use crate::dataplane::{BridgeStats, SuppressionState};
pub use capacity::ControlDemand;
pub use events::{BridgeAction, BridgeError, BridgeEvent, BridgeStatus, NotifyReason};
pub use host_state::{BleHostStateMachine, HostRuntimeState, HostStateError, ReportReady};
pub use pairing::PairingSession;
pub use state::{BRIDGE_INPUT_INTERFACES_MAX, BRIDGE_USB_HID_INTERFACES_MAX, BridgeState};
pub use usb::{UsbHidInterfaceState, keyboard_led_event_from_ble_output};

#[cfg_attr(test, derive(Clone))]
#[derive(Debug, Eq, PartialEq)]
pub struct Bridge<const HOSTS: usize, const USB: usize = BRIDGE_USB_HID_INTERFACES_MAX> {
    state: BridgeState<HOSTS, USB>,
}

impl<const HOSTS: usize, const USB: usize> Bridge<HOSTS, USB> {
    pub const fn new() -> Self {
        Self {
            state: BridgeState::new(),
        }
    }

    pub const fn state(&self) -> &BridgeState<HOSTS, USB> {
        &self.state
    }

    pub(crate) fn host_mapping_mut(
        &mut self,
        host_id: HostId,
    ) -> Option<&mut crate::key_mapping::DestinationMappingSettings> {
        self.state
            .hosts
            .host_mut(host_id)
            .map(|host| &mut host.mapping)
    }

    pub fn set_discovered_host_name(
        &mut self,
        host_id: HostId,
        name: crate::storage::FixedName,
    ) -> Result<bool, HostStateError> {
        self.state.hosts.set_discovered_name(host_id, name)
    }

    pub fn handle_event<const ACTIONS: usize>(
        &mut self,
        event: BridgeEvent,
        out: &mut heapless::Vec<BridgeAction, ACTIONS>,
    ) -> Result<(), BridgeError> {
        let (_, target_update) = self.prepare_control_event(&event, ACTIONS)?;
        let mut next_actions = heapless::Vec::new();
        match event {
            BridgeEvent::InputFrame(frame) => self.handle_input_frame(frame, &mut next_actions)?,
            event => {
                self.handle_control_event(event, target_update, &mut next_actions)?;
                self.configure_data_route(DestinationMappingSettings::DEFAULT, None);
            }
        }
        *out = next_actions;
        Ok(())
    }

    fn handle_input_frame<const ACTIONS: usize>(
        &mut self,
        frame: InputFrame,
        out: &mut heapless::Vec<BridgeAction, ACTIONS>,
    ) -> Result<(), BridgeError> {
        let InputFrame::Standard(frame) = frame else {
            self.state.data_plane.ignore_vendor_frame();
            return Ok(());
        };

        self.handle_standard_input_frame(frame, out)
    }

    fn handle_standard_input_frame<const ACTIONS: usize>(
        &mut self,
        frame: StandardInputFrame,
        out: &mut heapless::Vec<BridgeAction, ACTIONS>,
    ) -> Result<(), BridgeError> {
        let prepared =
            self.state
                .data_plane
                .prepare_standard_frame(frame, None, ACTIONS - out.len())?;
        let batch = self.state.data_plane.commit_input(prepared);
        if let crate::dataplane::DataPlaneOutput::Standard { route, reports, .. } = batch
            && let Some(target) = route.output_target()
        {
            for (report, reason) in reports {
                push_action(
                    out,
                    BridgeAction::Notify {
                        target,
                        report,
                        reason,
                    },
                )?;
            }
        }
        Ok(())
    }

    pub(crate) fn input_and_usb_interfaces(
        &mut self,
    ) -> (&mut DataPlane, &[Option<UsbHidInterfaceState>; USB]) {
        (&mut self.state.data_plane, &self.state.usb_hid_interfaces)
    }

    pub(crate) fn data_plane_mut(&mut self) -> &mut DataPlane {
        &mut self.state.data_plane
    }

    pub(crate) fn configure_data_route(
        &mut self,
        wired_mapping: DestinationMappingSettings,
        presentation_route: Option<ActiveRoute>,
    ) {
        let (route, ready, mapping) = match self.state.output_target.active {
            Some(target @ OutputTarget::Wired) => (
                ActiveRoute::Wired,
                self.report_readiness(target),
                wired_mapping,
            ),
            Some(target @ OutputTarget::Ble(host)) => (
                ActiveRoute::Ble(host),
                self.report_readiness(target),
                self.state
                    .hosts
                    .host(host)
                    .map_or(DestinationMappingSettings::DEFAULT, |host| host.mapping),
            ),
            None => (
                ActiveRoute::None,
                StandardReportReady::NONE,
                DestinationMappingSettings::DEFAULT,
            ),
        };
        let (route, ready) =
            presentation_route.map_or((route, ready), |route| (route, StandardReportReady::NONE));
        self.state.data_plane.set_route(route, ready, mapping);
    }

    pub fn can_send(&self, host_id: HostId, kind: ReportKind) -> bool {
        self.state.hosts.can_send(host_id, kind)
    }
}

impl<const HOSTS: usize, const USB: usize> Default for Bridge<HOSTS, USB> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests;
