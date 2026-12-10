//! Wired presentation selection and exact USB forwarding control.

use super::*;
use crate::interchip::UsbState;

const WIRED_UNCONFIGURED_GRACE_MS: u64 = 1_000;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum WiredUnconfiguredGrace {
    Idle,
    AwaitingTick,
    WaitingUntil(u64),
    Elapsed,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct MirrorRuntimeState {
    usb_state: Option<UsbState>,
    last_profile_result: Option<ProfileResult>,
    pub(super) mirror_candidates: MirrorCandidateRegistry<4>,
    pending_mirror_candidate: Option<(
        MirrorCandidateId,
        MirrorStableId,
        u32,
        bool,
        Option<DeviceId>,
    )>,
    pub(super) presentation_transition_pending: bool,
    wired_unconfigured_grace: WiredUnconfiguredGrace,
    pub(super) transition_mirror_target: Option<MirrorCandidateId>,
    pub(super) active_mirror_target: Option<MirrorCandidateId>,
    #[cfg(feature = "hardware-e2e")]
    pub(super) synthetic_control_response: Option<MirrorControlResponse>,
}

impl MirrorRuntimeState {
    pub(super) const fn new() -> Self {
        Self {
            usb_state: None,
            last_profile_result: None,
            mirror_candidates: MirrorCandidateRegistry::new(),
            pending_mirror_candidate: None,
            presentation_transition_pending: false,
            wired_unconfigured_grace: WiredUnconfiguredGrace::Idle,
            transition_mirror_target: None,
            active_mirror_target: None,
            #[cfg(feature = "hardware-e2e")]
            synthetic_control_response: None,
        }
    }

    pub(super) fn wired_availability_event(
        &self,
        availability: OutputTargetAvailability,
    ) -> BridgeEvent {
        let availability = if self.presentation_transition_pending
            && availability == OutputTargetAvailability::Ready
        {
            OutputTargetAvailability::ConnectedNotReady
        } else {
            availability
        };
        BridgeEvent::WiredAvailabilityChanged { availability }
    }

    pub(super) fn observe_wired_availability(&mut self, availability: OutputTargetAvailability) {
        match availability {
            OutputTargetAvailability::Unavailable => self.device_disconnected(),
            OutputTargetAvailability::Ready => self.clear_unconfigured_grace(),
            OutputTargetAvailability::ConnectedNotReady => {}
        }
    }

    pub(super) fn unconfigured_expiry(&self, now_ms: u64) -> Option<BridgeEvent> {
        match self.wired_unconfigured_grace {
            WiredUnconfiguredGrace::WaitingUntil(deadline) if now_ms >= deadline => {
                Some(BridgeEvent::WiredUnconfiguredTimedOut)
            }
            _ => None,
        }
    }

    pub(super) fn start_unconfigured_grace(&mut self, now_ms: u64) {
        if self.wired_unconfigured_grace == WiredUnconfiguredGrace::AwaitingTick {
            // Measure from the first tick after the observation. A delayed
            // runtime tick must not age an observation that just arrived.
            self.wired_unconfigured_grace = WiredUnconfiguredGrace::WaitingUntil(
                now_ms.saturating_add(WIRED_UNCONFIGURED_GRACE_MS),
            );
        }
    }

    pub(super) fn finish_unconfigured_grace(&mut self) {
        self.wired_unconfigured_grace = WiredUnconfiguredGrace::Elapsed;
    }

    fn clear_unconfigured_grace(&mut self) {
        self.wired_unconfigured_grace = WiredUnconfiguredGrace::Idle;
    }

    fn update_presentation(&mut self, state: UsbState, update: &DeviceUsbUpdate) {
        self.usb_state = Some(state);
        match *update {
            DeviceUsbUpdate::Disconnected => {}
            DeviceUsbUpdate::Unconfigured => {
                self.active_mirror_target = None;
                if !self.presentation_transition_pending
                    && self.wired_unconfigured_grace == WiredUnconfiguredGrace::Idle
                {
                    self.wired_unconfigured_grace = WiredUnconfiguredGrace::AwaitingTick;
                }
            }
            DeviceUsbUpdate::Ready(target) => {
                self.clear_unconfigured_grace();
                self.presentation_transition_pending = false;
                self.transition_mirror_target = None;
                self.active_mirror_target = target;
            }
            DeviceUsbUpdate::Activate { target, .. } => {
                self.start_presentation_transition(target);
                self.active_mirror_target = None;
            }
        }
    }

    fn start_presentation_transition(&mut self, target: Option<MirrorCandidateId>) {
        self.clear_unconfigured_grace();
        self.presentation_transition_pending = true;
        self.transition_mirror_target = target;
    }

    fn device_disconnected(&mut self) {
        self.usb_state = None;
        self.clear_unconfigured_grace();
        self.presentation_transition_pending = false;
        self.transition_mirror_target = None;
        self.active_mirror_target = None;
    }
}

pub(super) enum DeviceUsbUpdate {
    Disconnected,
    Unconfigured,
    Ready(Option<MirrorCandidateId>),
    Activate {
        target: Option<MirrorCandidateId>,
        profile_hash: Option<u32>,
    },
}

impl DeviceUsbUpdate {
    pub(super) fn bridge_event(&self) -> BridgeEvent {
        let availability = match self {
            Self::Disconnected => OutputTargetAvailability::Unavailable,
            Self::Unconfigured => OutputTargetAvailability::ConnectedNotReady,
            Self::Activate { .. } => return BridgeEvent::WiredPresentationChanging,
            Self::Ready(_) => OutputTargetAvailability::Ready,
        };
        BridgeEvent::WiredAvailabilityChanged { availability }
    }
}

fn usb_presentation_matches(state: UsbState, profile_hash: Option<u32>) -> bool {
    match profile_hash {
        Some(hash) => !state.fallback_active && state.active_profile_hash == hash,
        None => state.fallback_active,
    }
}

pub(super) fn presentation_activation(
    operation_id: u32,
    profile_hash: Option<u32>,
) -> DeviceTaskCommand {
    match profile_hash {
        Some(profile_hash) => DeviceTaskCommand::ActivateMirror(ActivateProfile {
            operation_id,
            profile_hash,
        }),
        None => DeviceTaskCommand::ActivateFallback { operation_id },
    }
}

impl<const HOSTS: usize, const USB_INTERFACES: usize> BridgeRuntime<HOSTS, USB_INTERFACES> {
    pub(super) fn mirror_profile_hash(&self, candidate: MirrorCandidateId) -> Option<u32> {
        self.mirror
            .mirror_candidates
            .get(candidate)
            .map(|metadata| metadata.profile_hash)
    }

    pub(super) fn selected_mirror_candidate(&self) -> Option<MirrorCandidateId> {
        let selected = self.bridge.state().mirror_target?;
        self.mirror
            .mirror_candidates
            .resolve(selected.0)
            .ok()
            .flatten()
    }

    fn replaces_selected_mirror(
        &self,
        candidate: MirrorCandidateId,
        stable_id: MirrorStableId,
    ) -> bool {
        self.selected_mirror_candidate() == Some(candidate)
            && self.bridge.state().mirror_target
                != Some(crate::output_target::StoredMirrorTarget(stable_id))
    }

    pub(super) fn effective_mirror_candidate(&self) -> Option<MirrorCandidateId> {
        let candidate = self.selected_mirror_candidate()?;
        let physical_source = self
            .mirror
            .mirror_candidates
            .get(candidate)
            .is_some_and(|metadata| metadata.source_device.is_some());
        (!physical_source || self.usb_devices().take(2).count() <= 1).then_some(candidate)
    }

    pub(super) fn reconcile_wired_presentation<const COMMANDS: usize>(
        &mut self,
        commands: &mut heapless::Vec<RuntimeCommand, COMMANDS>,
    ) -> Result<(), RuntimeError> {
        if self.bridge.state().output_target.selected != OutputTarget::Wired {
            return Ok(());
        }
        let desired = self.effective_mirror_candidate();
        let current = if self.mirror.presentation_transition_pending {
            self.mirror.transition_mirror_target
        } else {
            self.mirror.active_mirror_target
        };
        if current != desired {
            self.begin_presentation_transition(desired, commands)?;
        }
        Ok(())
    }

    pub(super) fn active_mirror_candidate(&self) -> Option<MirrorCandidateId> {
        if self.mirror.presentation_transition_pending
            || self.bridge.state().output_target.active != Some(OutputTarget::Wired)
        {
            return None;
        }
        self.mirror.active_mirror_target
    }

    pub(super) fn active_physical_mirror_source(&self) -> Option<DeviceId> {
        self.mirror
            .mirror_candidates
            .get(self.active_mirror_candidate()?)?
            .source_device
    }

    #[cfg(feature = "hardware-e2e")]
    pub(super) fn active_synthetic_mirror(&self) -> bool {
        self.active_mirror_candidate()
            .and_then(|candidate| self.mirror.mirror_candidates.get(candidate))
            .is_some_and(|metadata| metadata.synthetic)
    }

    pub(super) fn device_usb_update(&self, state: &UsbState) -> DeviceUsbUpdate {
        if !state.healthy {
            return DeviceUsbUpdate::Disconnected;
        }
        if !state.attached || !state.configured {
            return DeviceUsbUpdate::Unconfigured;
        }

        let output = self.bridge.state().output_target;
        let wired = output.selected == OutputTarget::Wired;
        let target = if self.mirror.presentation_transition_pending {
            self.mirror.transition_mirror_target
        } else if wired {
            self.effective_mirror_candidate()
        } else {
            None
        };
        let profile_hash = target.and_then(|candidate| self.mirror_profile_hash(candidate));
        if usb_presentation_matches(*state, profile_hash) {
            DeviceUsbUpdate::Ready(target.filter(|_| wired))
        } else {
            DeviceUsbUpdate::Activate {
                target,
                profile_hash,
            }
        }
    }

    pub(super) fn prepare_wired_activation(
        &mut self,
        target: Option<MirrorCandidateId>,
        profile_hash: Option<u32>,
    ) {
        let already_presented = self.mirror.usb_state.map_or_else(
            || {
                self.bridge.state().wired_availability == OutputTargetAvailability::Ready
                    && self.mirror.active_mirror_target == target
            },
            |state| usb_presentation_matches(state, profile_hash),
        );
        if self.mirror.presentation_transition_pending || !already_presented {
            self.mirror.start_presentation_transition(target);
            self.bridge.hold_wired_presentation_transition();
        }
    }

    pub(super) fn begin_presentation_transition<const COMMANDS: usize>(
        &mut self,
        target: Option<MirrorCandidateId>,
        commands: &mut heapless::Vec<RuntimeCommand, COMMANDS>,
    ) -> Result<(), RuntimeError> {
        let profile_hash = match target {
            Some(candidate) => Some(
                self.mirror_profile_hash(candidate)
                    .ok_or(RuntimeError::MirrorCandidateUnavailable)?,
            ),
            None => None,
        };
        if !self.mirror.presentation_transition_pending
            && self.mirror.active_mirror_target == target
            && self
                .mirror
                .usb_state
                .is_some_and(|state| usb_presentation_matches(state, profile_hash))
        {
            return Ok(());
        }
        if COMMANDS - commands.len() < 2 {
            return Err(RuntimeError::CommandCapacity);
        }
        let operation_id = self.bridge.begin_wired_presentation_transition()?;
        self.mirror.start_presentation_transition(target);
        push_command(
            commands,
            RuntimeCommand::DeviceCommand(DeviceTaskCommand::ReleaseAll),
        )?;
        push_command(
            commands,
            RuntimeCommand::DeviceCommand(presentation_activation(operation_id, profile_hash)),
        )
    }

    pub(super) fn activate_selected_mirror_candidate<const COMMANDS: usize>(
        &mut self,
        candidate: MirrorCandidateId,
        profile_hash: u32,
        commands: &mut heapless::Vec<RuntimeCommand, COMMANDS>,
    ) -> Result<(), RuntimeError> {
        if self.effective_mirror_candidate() == Some(candidate)
            && self.bridge.state().output_target.selected == OutputTarget::Wired
        {
            debug_assert_eq!(self.mirror_profile_hash(candidate), Some(profile_hash));
            self.begin_presentation_transition(Some(candidate), commands)?;
        }
        Ok(())
    }

    pub(super) fn handle_mirror_input<const COMMANDS: usize, const ACTIONS: usize>(
        &mut self,
        input: RuntimeInput<'_>,
        commands: &mut heapless::Vec<RuntimeCommand, COMMANDS>,
    ) -> Result<(), RuntimeError> {
        match input {
            RuntimeInput::DeviceProfileResult(result) => {
                self.mirror.last_profile_result = Some(result);
                let mut accepted_candidate = None;
                let mut selected_candidate_replaced = false;
                if self
                    .mirror
                    .pending_mirror_candidate
                    .is_some_and(|(_, _, profile_hash, _, _)| profile_hash == result.profile_hash)
                {
                    if matches!(
                        result.status,
                        ProfileResultStatus::Accepted | ProfileResultStatus::AlreadyStored
                    ) && let Some((candidate, stable_id, profile_hash, synthetic, source_device)) =
                        self.mirror.pending_mirror_candidate
                    {
                        selected_candidate_replaced =
                            self.replaces_selected_mirror(candidate, stable_id);
                        let _ = self
                            .mirror
                            .mirror_candidates
                            .register(MirrorCandidateMetadata {
                                candidate,
                                stable_id,
                                profile_hash,
                                synthetic,
                                source_device,
                            });
                        accepted_candidate = Some((candidate, profile_hash));
                    }
                    self.mirror.pending_mirror_candidate = None;
                }
                if let Some((candidate, profile_hash)) = accepted_candidate {
                    self.activate_selected_mirror_candidate(candidate, profile_hash, commands)?;
                }
                if selected_candidate_replaced
                    && self.bridge.state().output_target.selected == OutputTarget::Wired
                {
                    self.begin_presentation_transition(None, commands)?;
                }
                Ok(())
            }
            RuntimeInput::MirrorEndpointOut(report) => {
                if let Some(device_id) = self.active_physical_mirror_source() {
                    push_command(
                        commands,
                        RuntimeCommand::UsbMirrorEndpointOut { device_id, report },
                    )?;
                }
                Ok(())
            }
            RuntimeInput::MirrorControlRequest(request) => {
                if let Some(device_id) = self.active_physical_mirror_source() {
                    push_command(
                        commands,
                        RuntimeCommand::UsbMirrorControlRequest { device_id, request },
                    )?;
                } else {
                    #[cfg(feature = "hardware-e2e")]
                    if self.active_synthetic_mirror()
                        && let Some(template) = self.mirror.synthetic_control_response
                    {
                        let response = template.with_request_id(request.request_id);
                        push_command(
                            commands,
                            RuntimeCommand::DeviceCommand(DeviceTaskCommand::ControlResponse(
                                response,
                            )),
                        )?;
                    }
                }
                Ok(())
            }
            RuntimeInput::MirrorControlCompleted(response) => {
                push_command(
                    commands,
                    RuntimeCommand::DeviceCommand(DeviceTaskCommand::ControlResponse(response)),
                )?;
                Ok(())
            }
            #[cfg(feature = "hardware-e2e")]
            RuntimeInput::SyntheticMirrorControlResponse(response) => {
                self.mirror.synthetic_control_response = Some(response);
                Ok(())
            }
            RuntimeInput::DeviceUsbState(state) => {
                let update = self.device_usb_update(&state);
                let event = update.bridge_event();
                self.mirror.update_presentation(state, &update);
                self.apply_bridge_event::<COMMANDS, ACTIONS>(event, commands)?;
                if let DeviceUsbUpdate::Activate { profile_hash, .. } = update {
                    let operation_id = self.bridge.state().output_target.transition_operation_id;
                    push_command(
                        commands,
                        RuntimeCommand::DeviceCommand(presentation_activation(
                            operation_id,
                            profile_hash,
                        )),
                    )?;
                }
                Ok(())
            }
            RuntimeInput::MirrorCandidateRegistered {
                candidate,
                stable_id,
                profile_hash,
                synthetic,
                source_device,
            } => {
                let mut accepted_profile_hash = None;
                let mut selected_candidate_replaced = false;
                if let Some(profile_hash) = profile_hash {
                    if let Some(device_id) = source_device {
                        for interface in self.bridge.usb_interfaces_mut().iter_mut().flatten() {
                            if interface.device_id == device_id {
                                interface.flags |= 0x10;
                            }
                        }
                    }
                    if self.mirror.last_profile_result.is_some_and(|result| {
                        result.profile_hash == profile_hash
                            && matches!(
                                result.status,
                                ProfileResultStatus::Accepted | ProfileResultStatus::AlreadyStored
                            )
                    }) {
                        selected_candidate_replaced =
                            self.replaces_selected_mirror(candidate, stable_id);
                        if self
                            .mirror
                            .mirror_candidates
                            .register(MirrorCandidateMetadata {
                                candidate,
                                stable_id,
                                profile_hash,
                                synthetic,
                                source_device,
                            })
                            .is_err()
                        {
                            return Ok(());
                        }
                        self.mirror.pending_mirror_candidate = None;
                        accepted_profile_hash = Some(profile_hash);
                    } else {
                        self.mirror.pending_mirror_candidate =
                            Some((candidate, stable_id, profile_hash, synthetic, source_device));
                    }
                } else {
                    let selected_candidate = self.selected_mirror_candidate();
                    let _ = self.mirror.mirror_candidates.clear(candidate);
                    self.mirror.pending_mirror_candidate = None;
                    if selected_candidate == Some(candidate)
                        && self.bridge.state().output_target.selected == OutputTarget::Wired
                    {
                        self.begin_presentation_transition(None, commands)?;
                    }
                }
                if let Some(profile_hash) = accepted_profile_hash {
                    self.activate_selected_mirror_candidate(candidate, profile_hash, commands)?;
                }
                if selected_candidate_replaced
                    && self.bridge.state().output_target.selected == OutputTarget::Wired
                {
                    self.begin_presentation_transition(None, commands)?;
                }
                Ok(())
            }
            RuntimeInput::MirrorSourceDisconnected { device_id } => {
                self.mirror.mirror_candidates.clear_source(device_id);
                if self
                    .mirror
                    .pending_mirror_candidate
                    .is_some_and(|(_, _, _, _, source)| source == Some(device_id))
                {
                    self.mirror.pending_mirror_candidate = None;
                }
                self.reconcile_wired_presentation(commands)
            }
            _ => unreachable!("only mirror control inputs use this handler"),
        }
    }
}
