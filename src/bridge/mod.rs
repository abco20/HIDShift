mod capacity;
mod control;
mod events;
mod host_state;
mod pairing;
mod state;
mod target;
mod usb;

use crate::dataplane::{ActiveRoute, DataPlane, StandardReportReady};
use crate::ids::HostId;
use crate::input::{InputFrame, StandardInputFrame};
use crate::output_target::OutputTarget;
use crate::reports::ReportKind;
use events::push_action;

pub use crate::dataplane::{BridgeStats, SuppressionState};
pub use capacity::ControlDemand;
pub use events::{BridgeAction, BridgeError, BridgeEvent, BridgeStatus, NotifyReason};
pub use host_state::{BleHostStateMachine, HostRuntimeState, HostStateError, ReportReady};
pub use pairing::{PairingMode, PairingSession};
pub use state::{BRIDGE_INPUT_INTERFACES_MAX, BRIDGE_USB_HID_INTERFACES_MAX, BridgeState};
pub use usb::{UsbHidInterfaceRegistration, keyboard_led_event_from_ble_output};

#[cfg_attr(test, derive(Clone))]
#[derive(Debug, Eq, PartialEq)]
pub struct Bridge<const HOSTS: usize> {
    state: BridgeState<HOSTS>,
}

impl<const HOSTS: usize> Bridge<HOSTS> {
    pub const fn new() -> Self {
        Self {
            state: BridgeState::new(),
        }
    }

    pub const fn state(&self) -> &BridgeState<HOSTS> {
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

    /// Quiesce is the one path that intentionally changes only BLE session
    /// state. Normal runtime inputs must continue through `handle_event` so
    /// their actions cannot be discarded.
    pub fn mark_host_disconnected_for_quiesce(&mut self, host_id: HostId) {
        self.state.hosts.on_disconnected(host_id);
    }

    pub fn prepare_for_quiesce(&mut self) -> Result<(), BridgeError> {
        self.state
            .data_plane
            .suppression
            .keyboard
            .capture_from(&self.state.data_plane.input.keyboard)?;
        self.state.data_plane.suppression.mouse_buttons = self.state.data_plane.input.mouse.buttons;
        self.state.data_plane.suppression.consumer = self.state.data_plane.input.consumer;
        Ok(())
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
        self.validate_event(&event, ACTIONS)?;
        let mut next_actions = heapless::Vec::new();
        self.handle_event_in_place(event, &mut next_actions)?;
        *out = next_actions;
        Ok(())
    }

    pub(crate) fn handle_event_in_place<const ACTIONS: usize>(
        &mut self,
        event: BridgeEvent,
        out: &mut heapless::Vec<BridgeAction, ACTIONS>,
    ) -> Result<(), BridgeError> {
        if let BridgeEvent::InputFrame(frame) = event {
            return self.handle_input_frame(frame, out);
        }
        let result = self.handle_control_event(event, out);
        if result.is_ok() {
            self.refresh_data_route();
        }
        result
    }

    fn handle_input_frame<const ACTIONS: usize>(
        &mut self,
        frame: InputFrame,
        out: &mut heapless::Vec<BridgeAction, ACTIONS>,
    ) -> Result<(), BridgeError> {
        let InputFrame::Standard(frame) = frame else {
            self.state.data_plane.stats.vendor_frames_ignored = self
                .state
                .data_plane
                .stats
                .vendor_frames_ignored
                .saturating_add(1);
            return Ok(());
        };

        self.handle_standard_input_frame(frame, out)
    }

    pub(crate) fn handle_standard_input_frame<const ACTIONS: usize>(
        &mut self,
        frame: StandardInputFrame,
        out: &mut heapless::Vec<BridgeAction, ACTIONS>,
    ) -> Result<(), BridgeError> {
        let target = self.state.data_plane.route().output_target();
        let prepared =
            self.state
                .data_plane
                .prepare_standard_frame(frame, None, ACTIONS - out.len())?;
        let batch = self.state.data_plane.commit_input(prepared);
        if let (Some(target), crate::dataplane::DataPlaneOutput::Standard { reports, .. }) =
            (target, batch)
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

    pub(crate) fn data_plane_mut(&mut self) -> &mut DataPlane {
        &mut self.state.data_plane
    }

    pub(crate) fn refresh_data_route(&mut self) {
        let (route, ready, mapping) = match self.state.output_target.active {
            Some(OutputTarget::Wired) => (ActiveRoute::Wired, StandardReportReady::ALL, None),
            Some(OutputTarget::Ble(host)) => (
                ActiveRoute::Ble(host),
                StandardReportReady::new(
                    self.can_send(host, ReportKind::Keyboard),
                    self.can_send(host, ReportKind::Mouse),
                    self.can_send(host, ReportKind::Consumer),
                ),
                self.state.hosts.host(host).map(|host| host.mapping),
            ),
            None => (ActiveRoute::None, StandardReportReady::NONE, None),
        };
        self.state.data_plane.set_route(
            route,
            ready,
            mapping.unwrap_or(crate::key_mapping::DestinationMappingSettings::DEFAULT),
        );
    }

    pub fn can_send(&self, host_id: HostId, kind: ReportKind) -> bool {
        self.state.hosts.can_send(host_id, kind)
    }
}

impl<const HOSTS: usize> Default for Bridge<HOSTS> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests;
