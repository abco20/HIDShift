//! Wired presentation selection and exact USB forwarding control.

use super::*;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct MirrorRuntimeState {
    pub(super) last_profile_result: Option<ProfileResult>,
    pub(super) mirror_candidates: MirrorCandidateRegistry<4>,
    pub(super) pending_mirror_candidate: Option<(
        MirrorCandidateId,
        MirrorStableId,
        u32,
        bool,
        Option<DeviceId>,
    )>,
    pub(super) last_mirror_endpoint_out: Option<RawEndpointReport>,
    pub(super) last_mirror_control_request: Option<MirrorControlRequest>,
    pub(super) presentation_transition_pending: bool,
    pub(super) transition_mirror_target: Option<MirrorCandidateId>,
    pub(super) active_mirror_target: Option<MirrorCandidateId>,
    #[cfg(feature = "hardware-e2e")]
    pub(super) synthetic_control_response: Option<MirrorControlResponse>,
}

impl MirrorRuntimeState {
    pub(super) const fn new() -> Self {
        Self {
            last_profile_result: None,
            mirror_candidates: MirrorCandidateRegistry::new(),
            pending_mirror_candidate: None,
            last_mirror_endpoint_out: None,
            last_mirror_control_request: None,
            presentation_transition_pending: false,
            transition_mirror_target: None,
            active_mirror_target: None,
            #[cfg(feature = "hardware-e2e")]
            synthetic_control_response: None,
        }
    }
}

impl<const HOSTS: usize, const USB_INTERFACES: usize> BridgeRuntime<HOSTS, USB_INTERFACES> {
    pub const fn last_profile_result(&self) -> Option<ProfileResult> {
        self.mirror.last_profile_result
    }

    pub const fn last_mirror_endpoint_out(&self) -> Option<RawEndpointReport> {
        self.mirror.last_mirror_endpoint_out
    }

    pub const fn last_mirror_control_request(&self) -> Option<MirrorControlRequest> {
        self.mirror.last_mirror_control_request
    }

    pub(super) fn mirror_profile_hash(&self, candidate: MirrorCandidateId) -> Option<u32> {
        self.mirror
            .mirror_candidates
            .get(candidate)
            .map(|metadata| metadata.profile_hash)
    }

    pub(super) fn mirror_stable_id(&self, candidate: MirrorCandidateId) -> Option<MirrorStableId> {
        self.mirror
            .mirror_candidates
            .get(candidate)
            .map(|metadata| metadata.stable_id)
    }

    pub(super) fn selected_mirror_candidate(&self) -> Option<MirrorCandidateId> {
        let selected = self.bridge.state().mirror_target?;
        self.mirror
            .mirror_candidates
            .resolve(selected.0)
            .ok()
            .flatten()
    }

    pub(super) fn physical_usb_device_count(&self) -> usize {
        self.usb_interfaces
            .iter()
            .enumerate()
            .filter_map(|(index, interface)| {
                let device_id = interface.as_ref()?.device_id;
                (!self.usb_interfaces[..index]
                    .iter()
                    .flatten()
                    .any(|previous| previous.device_id == device_id))
                .then_some(())
            })
            .count()
    }

    pub(super) fn effective_mirror_candidate(&self) -> Option<MirrorCandidateId> {
        let candidate = self.selected_mirror_candidate()?;
        let physical_source = self
            .mirror
            .mirror_candidates
            .get(candidate)
            .is_some_and(|metadata| metadata.source_device.is_some());
        (!physical_source || self.physical_usb_device_count() <= 1).then_some(candidate)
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

    pub(super) fn active_physical_mirror_source(&self) -> Option<DeviceId> {
        if self.mirror.presentation_transition_pending
            || self.bridge.state().output_target.active != Some(OutputTarget::Wired)
        {
            return None;
        }
        let candidate = self.mirror.active_mirror_target?;
        self.mirror
            .mirror_candidates
            .get(candidate)
            .and_then(|metadata| metadata.source_device)
    }

    #[cfg(feature = "hardware-e2e")]
    pub(super) fn active_synthetic_mirror(&self) -> bool {
        if self.mirror.presentation_transition_pending
            || self.bridge.state().output_target.active != Some(OutputTarget::Wired)
        {
            return false;
        }
        self.mirror
            .active_mirror_target
            .and_then(|candidate| self.mirror.mirror_candidates.get(candidate))
            .is_some_and(|metadata| metadata.synthetic)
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
        if COMMANDS - commands.len() < 2 {
            return Err(RuntimeError::CommandCapacity);
        }
        let operation_id = self.bridge.begin_wired_presentation_transition()?;
        self.mirror.presentation_transition_pending = true;
        self.mirror.transition_mirror_target = target;
        push_command(
            commands,
            RuntimeCommand::DeviceCommand(DeviceTaskCommand::ReleaseAll),
        )?;
        let command = match profile_hash {
            Some(profile_hash) => DeviceTaskCommand::ActivateMirror(ActivateProfile {
                operation_id,
                profile_hash,
            }),
            None => DeviceTaskCommand::ActivateFallback { operation_id },
        };
        push_command(commands, RuntimeCommand::DeviceCommand(command))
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
                commands.clear();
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
                        selected_candidate_replaced = self.selected_mirror_candidate()
                            == Some(candidate)
                            && self.mirror_stable_id(candidate) != Some(stable_id);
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
                commands.clear();
                self.mirror.last_mirror_endpoint_out = Some(report);
                if let Some(device_id) = self.active_physical_mirror_source() {
                    push_command(
                        commands,
                        RuntimeCommand::UsbMirrorEndpointOut { device_id, report },
                    )?;
                }
                Ok(())
            }
            RuntimeInput::MirrorControlRequest(request) => {
                commands.clear();
                self.mirror.last_mirror_control_request = Some(request);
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
                commands.clear();
                push_command(
                    commands,
                    RuntimeCommand::DeviceCommand(DeviceTaskCommand::ControlResponse(response)),
                )?;
                Ok(())
            }
            #[cfg(feature = "hardware-e2e")]
            RuntimeInput::SyntheticMirrorControlResponse(response) => {
                commands.clear();
                self.mirror.synthetic_control_response = Some(response);
                Ok(())
            }
            RuntimeInput::DeviceUsbState(state) => {
                commands.clear();
                let available = state.healthy && state.attached && state.configured;
                if !available {
                    self.mirror.active_mirror_target = None;
                    return self.handle_bridge_event_append::<COMMANDS, ACTIONS>(
                        BridgeEvent::WiredAvailabilityChanged {
                            availability: if state.healthy && state.attached {
                                OutputTargetAvailability::ConnectedNotReady
                            } else {
                                OutputTargetAvailability::Unavailable
                            },
                        },
                        commands,
                    );
                }

                let selected = self.bridge.state().output_target.selected;
                let expected_target = if self.mirror.presentation_transition_pending {
                    self.mirror.transition_mirror_target
                } else if selected == OutputTarget::Wired {
                    self.effective_mirror_candidate()
                } else {
                    None
                };
                let expected_profile_hash =
                    expected_target.and_then(|candidate| self.mirror_profile_hash(candidate));
                let presentation_matches = match expected_profile_hash {
                    Some(hash) => !state.fallback_active && state.active_profile_hash == hash,
                    None => state.fallback_active,
                };
                if presentation_matches {
                    self.mirror.presentation_transition_pending = false;
                    self.mirror.transition_mirror_target = None;
                    self.mirror.active_mirror_target = (selected == OutputTarget::Wired)
                        .then_some(expected_target)
                        .flatten();
                    return self.handle_bridge_event_append::<COMMANDS, ACTIONS>(
                        BridgeEvent::WiredAvailabilityChanged {
                            availability: OutputTargetAvailability::Ready,
                        },
                        commands,
                    );
                }

                self.mirror.presentation_transition_pending = true;
                self.mirror.transition_mirror_target = expected_target;
                self.mirror.active_mirror_target = None;
                self.handle_bridge_event_append::<COMMANDS, ACTIONS>(
                    BridgeEvent::WiredAvailabilityChanged {
                        availability: OutputTargetAvailability::ConnectedNotReady,
                    },
                    commands,
                )?;
                let operation_id = self.bridge.state().output_target.transition_operation_id;
                push_command(
                    commands,
                    RuntimeCommand::DeviceCommand(match expected_profile_hash {
                        Some(profile_hash) => DeviceTaskCommand::ActivateMirror(ActivateProfile {
                            operation_id,
                            profile_hash,
                        }),
                        None => DeviceTaskCommand::ActivateFallback { operation_id },
                    }),
                )
            }
            RuntimeInput::MirrorCandidateRegistered {
                candidate,
                stable_id,
                profile_hash,
                synthetic,
                source_device,
            } => {
                commands.clear();
                let mut accepted_profile_hash = None;
                let mut selected_candidate_replaced = false;
                if let Some(profile_hash) = profile_hash {
                    if let Some(device_id) = source_device {
                        for interface in self.usb_interfaces.iter_mut().flatten() {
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
                        selected_candidate_replaced = self.selected_mirror_candidate()
                            == Some(candidate)
                            && self.mirror_stable_id(candidate) != Some(stable_id);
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
                commands.clear();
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
