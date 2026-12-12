use super::target_projection::TargetProjection;
use super::{
    Bridge, BridgeAction, BridgeError, BridgeEvent, BridgeState, ControlDemand, HostRuntimeState,
    NotifyReason, push_action,
};
use crate::dataplane::StandardReportReady;
use crate::ids::HostId;
use crate::input::KeyboardLedState;
use crate::output_target::routing::{
    ResolvedRoute, RoutingInputs, TransitionReason, computer_selection,
};
use crate::output_target::{
    BLE_TARGET_READINESS_POLICY, OutputTarget, OutputTargetAvailability, StoredMirrorTarget,
};
use crate::reports::{
    ConsumerReport, Keyboard6KroReport, MouseReport, ReportKind, StandardHidReport,
};

use OutputTarget::{Ble, Wired};
use OutputTargetAvailability::{ConnectedNotReady, Ready, Unavailable};

#[derive(Clone, Copy)]
struct Release {
    target: OutputTarget,
    ready: StandardReportReady,
    reason: NotifyReason,
}

#[derive(Clone, Copy)]
enum Activation {
    Wired,
    Ble(HostId),
    LinkedBle(HostId),
}

enum LedUpdate {
    ActiveTarget,
    Clear,
}

pub(crate) struct TargetUpdate {
    wired_availability: OutputTargetAvailability,
    wired_unconfigured_timed_out: bool,
    wired_ble_host: Option<HostId>,
    route: ResolvedRoute,
    suppression_change: Option<Option<HostId>>,
    suppress_held_input: bool,
    release: Option<Release>,
    activation: Option<Activation>,
    wired_safety: bool,
    leds: Option<LedUpdate>,
    persist_selection: bool,
}

impl TargetUpdate {
    fn from_transition<const HOSTS: usize, const USB: usize>(
        state: &BridgeState<HOSTS, USB>,
        projection: &TargetProjection,
        route: ResolvedRoute,
    ) -> Self {
        let inputs = projection.inputs;
        let previous = state.output_target;
        // Adding a link can normalize the selection without switching computers.
        let computer_changed =
            route.selected != computer_selection(previous.selected, inputs.linked);
        let active_changed = route.active != previous.active;
        let activation = match (computer_changed, route.selected, route.active) {
            (_, Wired, Some(Ble(host))) if active_changed => Some(Activation::LinkedBle(host)),
            (true, target, _)
                if !matches!(projection.reason, TransitionReason::Forget(_))
                    || route.active.is_some() =>
            {
                Some(match target {
                    Wired => Activation::Wired,
                    Ble(host) => Activation::Ble(host),
                })
            }
            // An existing BLE selection may still have a Fallback USB presentation.
            (false, Wired, Some(Wired))
                if previous.selected != Wired && state.mirror_target.is_some() =>
            {
                Some(Activation::Wired)
            }
            _ => None,
        };

        // A handoff releases the old endpoint and suppresses held input.
        // A linked computer can hand off even when its selection stays Wired.
        let handoff = computer_changed
            || (active_changed
                && route.selected == Wired
                && (inputs.linked.is_some() || state.wired_ble_host.is_some()));
        let release = if handoff {
            previous
                .active
                .and_then(|target| Release::for_target(state, projection, target))
        } else {
            None
        };

        // Neutralize a newly active Wired endpoint before sending live input.
        let wired_safety = route.active == Some(Wired) && (active_changed || computer_changed);
        let led_host = route.tracked_ble_host();
        let leds = if wired_safety
            || matches!(
                activation,
                Some(Activation::Ble(_) | Activation::LinkedBle(_))
            ) {
            Some(LedUpdate::ActiveTarget)
        } else if state.hosts.active_target().is_some() && led_host.is_none() {
            Some(if route.active.is_some() {
                LedUpdate::ActiveTarget
            } else {
                LedUpdate::Clear
            })
        } else {
            None
        };

        Self {
            suppression_change: inputs.suppression_change(route.selected, state.wired_suppression),
            wired_availability: inputs.wired,
            wired_unconfigured_timed_out: inputs.unconfigured_timed_out,
            wired_ble_host: inputs.linked,
            route,
            suppress_held_input: handoff,
            release,
            activation,
            wired_safety,
            leds,
            // Pause, forget and link changes persist via their control event.
            persist_selection: computer_changed
                && !matches!(
                    projection.reason,
                    TransitionReason::Pause(_)
                        | TransitionReason::Forget(_)
                        | TransitionReason::LinkChanged
                ),
        }
    }

    pub(super) fn demand(&self, led_sinks: usize) -> ControlDemand {
        let mut demand = ControlDemand {
            ble: usize::from(self.suppression_change.is_some()),
            storage: usize::from(self.persist_selection),
            usb: if self.leds.is_some() { led_sinks } else { 0 },
            ..ControlDemand::default()
        };
        if let Some(release) = self.release {
            match release.target {
                Wired => demand.device += release.ready.len(),
                Ble(_) => demand.ble += release.ready.len(),
            }
        }
        match self.activation {
            Some(Activation::Wired) => demand.device += 1,
            Some(Activation::Ble(_)) => {
                demand.device += 1;
                demand.ble += 1;
            }
            Some(Activation::LinkedBle(_)) => demand.ble += 1,
            None => {}
        }
        if self.wired_safety {
            demand.device += StandardReportReady::ALL.len();
        }
        demand
    }
}

impl Release {
    fn for_target<const HOSTS: usize, const USB: usize>(
        state: &BridgeState<HOSTS, USB>,
        projection: &TargetProjection,
        target: OutputTarget,
    ) -> Option<Self> {
        use NotifyReason::{SafetyRelease, TargetSwitchRelease};
        use TransitionReason::{Forget, Pause};

        let (ready, reason) = match target {
            Wired if projection.inputs.wired == Ready => {
                (StandardReportReady::ALL, TargetSwitchRelease)
            }
            Wired => return None,
            // Pause and forget release before their trailing BLE command closes the session.
            Ble(host) if projection.reason == Forget(host) => {
                (ble_report_readiness(state.hosts.host(host)), SafetyRelease)
            }
            Ble(host) if projection.reason == Pause(host) => (
                ble_report_readiness(state.hosts.host(host)),
                TargetSwitchRelease,
            ),
            Ble(host) => (
                ble_report_readiness(projection.host_after(&state.hosts, host)),
                TargetSwitchRelease,
            ),
        };
        Some(Self {
            target,
            ready,
            reason,
        })
    }
}

impl<const HOSTS: usize, const USB: usize> Bridge<HOSTS, USB> {
    /// Use post-event readiness so capacity preflight and execution share the same plan.
    pub(super) fn plan_target_update(
        &self,
        event: &BridgeEvent,
    ) -> Result<Option<TargetUpdate>, BridgeError> {
        let Some(projection) = TargetProjection::from_event(&self.state, event)? else {
            return Ok(None);
        };
        let route = projection.inputs.after_event(
            self.state.output_target.active,
            projection.reason,
            |host| ble_availability(projection.host_after(&self.state.hosts, host)),
        );
        let update = TargetUpdate::from_transition(&self.state, &projection, route);
        if let Some(Activation::Ble(host) | Activation::LinkedBle(host)) = update.activation {
            self.state.hosts.validate_upsert(host)?;
        }
        Ok(Some(update))
    }

    pub(super) fn apply_target_update<const ACTIONS: usize>(
        &mut self,
        update: TargetUpdate,
        out: &mut heapless::Vec<BridgeAction, ACTIONS>,
    ) -> Result<(), BridgeError> {
        self.state.wired_ble_host = update.wired_ble_host;
        self.state.wired_availability = update.wired_availability;
        self.state.wired_unconfigured_timed_out = update.wired_unconfigured_timed_out;
        if let Some(Release {
            target,
            ready,
            reason,
        }) = update.release
        {
            push_neutral_reports(target, ready, reason, out)?;
        }
        if let Some(host) = update.suppression_change {
            self.state.wired_suppression = host;
            push_action(out, BridgeAction::SetWiredSuppression { host })?;
        }
        if update.suppress_held_input {
            self.state.data_plane.suppress_held_input()?;
        }
        self.set_resolved_target(update.route)?;
        if let Some(activation) = update.activation {
            let output = &mut self.state.output_target;
            output.transition_operation_id = output.transition_operation_id.wrapping_add(1);
            let operation_id = output.transition_operation_id;
            match activation {
                Activation::Wired => {
                    push_action(out, BridgeAction::ActivateWired { operation_id })?
                }
                Activation::Ble(host_id) => {
                    push_action(out, BridgeAction::EnsureFallback { operation_id })?;
                    push_action(out, BridgeAction::ActivateInput { host_id })?;
                }
                Activation::LinkedBle(host_id) => {
                    // The selected Wired computer keeps its USB presentation.
                    push_action(out, BridgeAction::ActivateInput { host_id })?;
                }
            }
        }
        if update.wired_safety {
            self.push_neutral_reports(Wired, NotifyReason::SafetyRelease, out)?;
        }
        match update.leds {
            Some(LedUpdate::ActiveTarget) => self.apply_active_host_leds(out)?,
            Some(LedUpdate::Clear) => {
                self.push_usb_keyboard_leds(KeyboardLedState::empty(), out)?
            }
            None => {}
        }
        if update.persist_selection && !out.contains(&BridgeAction::PersistProfiles) {
            push_action(out, BridgeAction::PersistProfiles)?;
        }
        Ok(())
    }

    fn set_resolved_target(&mut self, route: ResolvedRoute) -> Result<(), BridgeError> {
        let output = &mut self.state.output_target;
        output.selected = route.selected;
        output.active = route.active;
        output.availability = route.availability;
        if let Some(host) = route.tracked_ble_host() {
            if self.state.hosts.active_target() != Some(host) {
                self.state.hosts.set_active_target(host)?;
            }
        } else {
            self.state.hosts.clear_active_target();
        }
        Ok(())
    }

    pub(super) fn resolve_restored_target(
        &mut self,
        selected: OutputTarget,
    ) -> Result<(), BridgeError> {
        let inputs = RoutingInputs {
            selected,
            unconfigured_timed_out: false,
            ..self.state.routing_inputs()
        };
        let route = inputs.resolve(|host| ble_availability(self.state.hosts.host(host)));
        self.set_resolved_target(route)
    }

    pub(super) fn push_neutral_reports<const ACTIONS: usize>(
        &self,
        target: OutputTarget,
        reason: NotifyReason,
        out: &mut heapless::Vec<BridgeAction, ACTIONS>,
    ) -> Result<(), BridgeError> {
        push_neutral_reports(target, self.report_readiness(target), reason, out)
    }

    pub(super) fn report_readiness(&self, target: OutputTarget) -> StandardReportReady {
        match target {
            Wired => StandardReportReady::ALL,
            Ble(host) => ble_report_readiness(self.state.hosts.host(host)),
        }
    }

    pub(super) fn ready_active_target(&self, kind: ReportKind) -> Option<OutputTarget> {
        let target = self.state.output_target.active?;
        self.report_readiness(target)
            .contains(kind)
            .then_some(target)
    }

    /// A connected computer may still be completing its HID session setup.
    pub(crate) fn has_connected_computer(&self) -> bool {
        self.state.wired_availability != Unavailable
            || self
                .state
                .hosts
                .hosts()
                .iter()
                .flatten()
                .any(|host| host.connected)
    }

    pub(crate) fn next_ready_output_target(&self) -> Option<OutputTarget> {
        let state = &self.state;
        state
            .routing_inputs()
            .next_ready_target(|host| ble_availability(state.hosts.host(host)))
    }

    pub(crate) fn ready_ble_mask(&self) -> u8 {
        let mut mask = 0;
        for index in 0..crate::ids::HOST_SLOT_COUNT {
            if ble_availability(self.state.hosts.host(HostId((index + 1) as u8))) == Ready {
                mask |= 1 << index;
            }
        }
        mask
    }

    pub(crate) fn set_mirror_target(&mut self, target: Option<StoredMirrorTarget>) {
        self.state.mirror_target = target;
    }

    pub(crate) fn begin_wired_presentation_transition(&mut self) -> Result<u32, BridgeError> {
        if !matches!(self.state.output_target.active, Some(Ble(_))) {
            self.state.data_plane.suppress_held_input()?;
        }
        self.hold_wired_presentation_transition();
        let output = &mut self.state.output_target;
        output.transition_operation_id = output.transition_operation_id.wrapping_add(1);
        Ok(output.transition_operation_id)
    }

    pub(crate) fn hold_wired_presentation_transition(&mut self) {
        self.state.wired_unconfigured_timed_out = false;
        if self.state.wired_availability != Unavailable {
            self.state.wired_availability = ConnectedNotReady;
            let output = &mut self.state.output_target;
            if output.selected == Wired && !matches!(output.active, Some(Ble(_))) {
                output.active = None;
                output.availability = ConnectedNotReady;
            }
        }
    }
}

fn ble_availability(host: Option<&HostRuntimeState>) -> OutputTargetAvailability {
    let Some(host) = host else {
        return Unavailable;
    };
    if BLE_TARGET_READINESS_POLICY.is_ready(
        host.can_send(ReportKind::Keyboard),
        host.can_send(ReportKind::Mouse),
        host.can_send(ReportKind::Consumer),
    ) {
        Ready
    } else if host.connected {
        ConnectedNotReady
    } else {
        Unavailable
    }
}

fn ble_report_readiness(host: Option<&HostRuntimeState>) -> StandardReportReady {
    let can_send = |kind| host.is_some_and(|host| host.can_send(kind));
    StandardReportReady::new(
        can_send(ReportKind::Keyboard),
        can_send(ReportKind::Mouse),
        can_send(ReportKind::Consumer),
    )
}

fn push_neutral_reports<const ACTIONS: usize>(
    target: OutputTarget,
    ready: StandardReportReady,
    reason: NotifyReason,
    out: &mut heapless::Vec<BridgeAction, ACTIONS>,
) -> Result<(), BridgeError> {
    for report in [
        StandardHidReport::Keyboard(Keyboard6KroReport::release()),
        StandardHidReport::Mouse(MouseReport::release_buttons()),
        StandardHidReport::Consumer(ConsumerReport::release()),
    ] {
        if ready.contains(report.kind()) {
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
