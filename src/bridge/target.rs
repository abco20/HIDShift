use super::{Bridge, BridgeAction, BridgeError, NotifyReason, push_action};
use crate::ids::HostId;
use crate::output_target::{
    BLE_TARGET_READINESS_POLICY, OutputTarget, OutputTargetAvailability, next_ready_computer_target,
};
use crate::reports::{
    ConsumerReport, Keyboard6KroReport, MouseReport, ReportKind, StandardHidReport,
};

impl<const HOSTS: usize> Bridge<HOSTS> {
    pub(super) fn switch_target<const ACTIONS: usize>(
        &mut self,
        target: HostId,
        out: &mut heapless::Vec<BridgeAction, ACTIONS>,
    ) -> Result<(), BridgeError> {
        self.select_output_target(OutputTarget::Ble(target), out)
    }

    pub(super) fn select_output_target<const ACTIONS: usize>(
        &mut self,
        target: OutputTarget,
        out: &mut heapless::Vec<BridgeAction, ACTIONS>,
    ) -> Result<(), BridgeError> {
        self.transition_output_target(target, Some(NotifyReason::TargetSwitchRelease), out)
    }

    pub(super) fn transition_output_target<const ACTIONS: usize>(
        &mut self,
        target: OutputTarget,
        release_previous: Option<NotifyReason>,
        out: &mut heapless::Vec<BridgeAction, ACTIONS>,
    ) -> Result<(), BridgeError> {
        target
            .validate()
            .map_err(|_| BridgeError::InvalidOutputTarget)?;
        if self.state.output_target.selected == target {
            return self.push_status(out);
        }

        if let Some(active) = self.state.output_target.active
            && let Some(reason) = release_previous
        {
            self.push_release_target(active, reason, out)?;
        }
        self.state
            .data_plane
            .suppression
            .keyboard
            .capture_from(&self.state.data_plane.input.keyboard)?;
        self.state.data_plane.suppression.mouse_buttons = self.state.data_plane.input.mouse.buttons;
        self.state.data_plane.suppression.consumer = self.state.data_plane.input.consumer;

        let operation_id = self
            .state
            .output_target
            .select(target)
            .map_err(|_| BridgeError::InvalidOutputTarget)?;
        match target {
            OutputTarget::Wired => {
                self.state.hosts.clear_active_target();
                push_action(out, BridgeAction::ActivateWired { operation_id })?;
                self.state
                    .output_target
                    .set_availability(self.state.wired_availability);
                if self.state.wired_availability == OutputTargetAvailability::Ready {
                    self.push_neutral_reports(
                        OutputTarget::Wired,
                        NotifyReason::SafetyRelease,
                        out,
                    )?;
                    self.push_usb_keyboard_leds(self.state.wired_keyboard_leds, out)?;
                }
            }
            OutputTarget::Ble(host_id) => {
                self.state.hosts.set_active_target(host_id)?;
                push_action(out, BridgeAction::EnsureFallback { operation_id })?;
                push_action(out, BridgeAction::ActivateInput { host_id })?;
                self.apply_active_host_leds(out)?;
                self.refresh_selected_target_availability();
            }
        }
        push_action(out, BridgeAction::PersistProfiles)?;
        self.push_status(out)
    }

    pub(super) fn wired_availability_changed<const ACTIONS: usize>(
        &mut self,
        availability: OutputTargetAvailability,
        out: &mut heapless::Vec<BridgeAction, ACTIONS>,
    ) -> Result<(), BridgeError> {
        self.state.wired_availability = availability;
        if self.state.output_target.selected == OutputTarget::Wired {
            self.state.output_target.set_availability(availability);
            if availability == OutputTargetAvailability::Ready {
                self.push_neutral_reports(OutputTarget::Wired, NotifyReason::SafetyRelease, out)?;
                self.push_usb_keyboard_leds(self.state.wired_keyboard_leds, out)?;
            }
        }
        self.push_status(out)
    }

    pub(super) fn push_release_reports<const ACTIONS: usize>(
        &self,
        host_id: HostId,
        reason: NotifyReason,
        out: &mut heapless::Vec<BridgeAction, ACTIONS>,
    ) -> Result<(), BridgeError> {
        if self.can_send(host_id, ReportKind::Keyboard) {
            push_action(
                out,
                BridgeAction::Notify {
                    target: OutputTarget::Ble(host_id),
                    report: StandardHidReport::Keyboard(Keyboard6KroReport::release()),
                    reason,
                },
            )?;
        }
        if self.can_send(host_id, ReportKind::Mouse) {
            push_action(
                out,
                BridgeAction::Notify {
                    target: OutputTarget::Ble(host_id),
                    report: StandardHidReport::Mouse(MouseReport::release_buttons()),
                    reason,
                },
            )?;
        }
        if self.can_send(host_id, ReportKind::Consumer) {
            push_action(
                out,
                BridgeAction::Notify {
                    target: OutputTarget::Ble(host_id),
                    report: StandardHidReport::Consumer(ConsumerReport::release()),
                    reason,
                },
            )?;
        }
        Ok(())
    }

    fn push_release_target<const ACTIONS: usize>(
        &self,
        target: OutputTarget,
        reason: NotifyReason,
        out: &mut heapless::Vec<BridgeAction, ACTIONS>,
    ) -> Result<(), BridgeError> {
        match target {
            OutputTarget::Ble(host_id) => self.push_release_reports(host_id, reason, out),
            OutputTarget::Wired => self.push_neutral_reports(target, reason, out),
        }
    }

    fn push_neutral_reports<const ACTIONS: usize>(
        &self,
        target: OutputTarget,
        reason: NotifyReason,
        out: &mut heapless::Vec<BridgeAction, ACTIONS>,
    ) -> Result<(), BridgeError> {
        for report in [
            StandardHidReport::Keyboard(Keyboard6KroReport::release()),
            StandardHidReport::Mouse(MouseReport::release_buttons()),
            StandardHidReport::Consumer(ConsumerReport::release()),
        ] {
            push_action(
                out,
                BridgeAction::Notify {
                    target,
                    report,
                    reason,
                },
            )?;
        }
        Ok(())
    }

    pub(super) fn ready_active_target(&self, kind: ReportKind) -> Option<OutputTarget> {
        let target = self.state.output_target.active?;
        match target {
            OutputTarget::Wired => Some(target),
            OutputTarget::Ble(host_id) => self.can_send(host_id, kind).then_some(target),
        }
    }

    pub(super) fn refresh_selected_target_availability(&mut self) {
        let availability = match self.state.output_target.selected {
            OutputTarget::Wired => self.state.wired_availability,
            OutputTarget::Ble(host_id) => {
                if self.ble_target_ready(host_id) {
                    OutputTargetAvailability::Ready
                } else if self
                    .state
                    .hosts
                    .host(host_id)
                    .is_some_and(|host| host.connected)
                {
                    OutputTargetAvailability::ConnectedNotReady
                } else {
                    OutputTargetAvailability::Unavailable
                }
            }
        };
        self.state.output_target.set_availability(availability);
    }

    /// Returns whether any computer transport is currently connected.
    ///
    /// This intentionally does not require encryption or report readiness:
    /// the physical USB input bus should already be awake while a newly
    /// connected computer is completing its session setup.
    pub fn has_connected_computer(&self) -> bool {
        if self
            .state
            .hosts
            .hosts()
            .iter()
            .flatten()
            .any(|host| host.connected)
        {
            return true;
        }
        self.state.wired_availability != OutputTargetAvailability::Unavailable
    }

    pub fn next_ready_output_target(&self) -> Option<OutputTarget> {
        let selected = self.state.output_target.selected;
        let wired_ready = self.state.wired_availability == OutputTargetAvailability::Ready;
        let mut ready_ble_mask = 0;
        for index in 0..HOSTS.min(crate::ids::HOST_SLOT_COUNT) {
            if self.ble_target_ready(HostId((index + 1) as u8)) {
                ready_ble_mask |= 1 << index;
            }
        }
        next_ready_computer_target(
            selected,
            wired_ready,
            ready_ble_mask,
            self.state.wired_ble_host,
        )
    }

    pub fn ble_target_ready(&self, host_id: HostId) -> bool {
        BLE_TARGET_READINESS_POLICY.is_ready(
            self.can_send(host_id, ReportKind::Keyboard),
            self.can_send(host_id, ReportKind::Mouse),
            self.can_send(host_id, ReportKind::Consumer),
        )
    }

    pub fn set_mirror_target(&mut self, target: Option<crate::output_target::StoredMirrorTarget>) {
        self.state.mirror_target = target;
    }

    pub fn set_wired_host_link(&mut self, host: Option<HostId>) {
        self.state.wired_ble_host = host;
    }

    pub fn begin_wired_presentation_transition(&mut self) -> Result<u32, BridgeError> {
        self.state
            .data_plane
            .suppression
            .keyboard
            .capture_from(&self.state.data_plane.input.keyboard)?;
        self.state.data_plane.suppression.mouse_buttons = self.state.data_plane.input.mouse.buttons;
        self.state.data_plane.suppression.consumer = self.state.data_plane.input.consumer;
        self.state.wired_availability = OutputTargetAvailability::ConnectedNotReady;
        Ok(self.state.output_target.begin_transition())
    }

    pub fn hold_wired_presentation_transition(&mut self) {
        if self.state.wired_availability != OutputTargetAvailability::Unavailable {
            self.state.wired_availability = OutputTargetAvailability::ConnectedNotReady;
            self.state
                .output_target
                .set_availability(OutputTargetAvailability::ConnectedNotReady);
        }
    }
}
