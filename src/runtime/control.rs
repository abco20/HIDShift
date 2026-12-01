//! Validation and dispatch for control-plane inputs.

use super::*;
use crate::ble::bridge_events_from_ble_host_event;
use crate::management::ManagementCommand;
use crate::settings::{SettingId, SettingTarget, validate_setting_value};

impl DataPlaneOutput {
    pub(crate) fn report_demand(&self) -> ControlDemand {
        let mut demand = ControlDemand::default();
        match self {
            Self::Standard {
                route: ActiveRoute::Ble(_),
                reports,
                ..
            } => demand.ble = reports.len(),
            Self::Standard {
                route: ActiveRoute::Wired,
                reports,
                ..
            } => demand.device = reports.len(),
            Self::MirrorRaw(_) => demand.device = 1,
            _ => {}
        }
        demand
    }
}

impl<const HOSTS: usize, const USB_INTERFACES: usize> BridgeRuntime<HOSTS, USB_INTERFACES> {
    pub(super) fn control_demand<const ACTIONS: usize, const EVENTS: usize>(
        &self,
        input: &RuntimeInput<'_>,
    ) -> Result<ControlDemand, RuntimeError> {
        let event = |event: &BridgeEvent| {
            self.bridge
                .validate_event(event, ACTIONS)
                .map_err(RuntimeError::from)
        };
        let mut demand = ControlDemand::default();
        match input {
            RuntimeInput::BridgeEvent(BridgeEvent::WiredAvailabilityChanged {
                availability: OutputTargetAvailability::Ready,
            }) if self.mirror.presentation_transition_pending => {
                demand = event(&BridgeEvent::WiredAvailabilityChanged {
                    availability: OutputTargetAvailability::ConnectedNotReady,
                })?;
            }
            RuntimeInput::BridgeEvent(event_ref) => demand = event(event_ref)?,
            RuntimeInput::BleHostEvent {
                host_id,
                event: message,
            } => {
                let mut events = heapless::Vec::<BridgeEvent, EVENTS>::new();
                bridge_events_from_ble_host_event(*host_id, *message, &mut events)?;
                for bridge_event in &events {
                    demand.append(event(bridge_event)?);
                }
            }
            RuntimeInput::ManagementRequest {
                request,
                destination,
                ..
            } => {
                demand = self.management_demand::<ACTIONS>(request.command)?;
                if matches!(destination, ManagementDestination::WiredHid) {
                    demand.device += 1;
                } else {
                    demand.status += 1;
                }
            }
            RuntimeInput::ButtonIntent { intent, .. } => {
                if let Some(intent) = self.configured_button_intent(*intent) {
                    let bridge_event = match intent {
                        ButtonIntent::NextConnectedTarget => self
                            .bridge
                            .next_ready_output_target()
                            .map(|target| BridgeEvent::SelectOutputTarget { target }),
                        ButtonIntent::EnterPairingMode => self
                            .bridge
                            .state()
                            .hosts
                            .pairing_candidate()
                            .map(|host_id| BridgeEvent::EnterPairingMode { host_id }),
                        ButtonIntent::ClearActiveHostBond => self
                            .bridge
                            .state()
                            .hosts
                            .active_target()
                            .map(|host_id| BridgeEvent::ClearHost { host_id }),
                    };
                    if let Some(bridge_event) = bridge_event {
                        demand = event(&bridge_event)?;
                    }
                }
            }
            RuntimeInput::Tick { now_ms } => {
                if let Some(pending) = self
                    .pending_target_switch
                    .filter(|pending| *now_ms >= pending.deadline_ms)
                {
                    demand.append(event(&BridgeEvent::SwitchTarget {
                        target: pending.target,
                    })?);
                }
                if let Some(pairing) = self
                    .pairing_mode
                    .filter(|pairing| *now_ms >= pairing.deadline_ms)
                {
                    demand.append(event(&BridgeEvent::PairingModeExpired {
                        host_id: pairing.host_id,
                    })?);
                }
                let mut power = self.usb_host_power;
                demand.usb += usize::from(
                    power
                        .update(
                            *now_ms,
                            self.usb_interfaces.iter().any(Option::is_some),
                            self.bridge.has_connected_computer(),
                        )
                        .is_some(),
                );
            }
            RuntimeInput::UsbHidInterfaceConnected {
                interface_id,
                device_id,
                led_output,
            } => {
                if self.usb_hid_interface_index(*interface_id).is_none()
                    && self.usb_interfaces.iter().all(Option::is_some)
                {
                    return Err(RuntimeError::UsbHidInterfaceCapacity);
                }
                if let Some(led_output) = led_output {
                    led_output.build(crate::input::KeyboardLedState::empty())?;
                }
                demand = event(&BridgeEvent::UsbHidInterfaceConnected {
                    interface_id: *interface_id,
                    device_id: *device_id,
                    keyboard_led_sink: led_output.is_some(),
                })?;
                // A second physical device can make the active Mirror candidate ineligible.
                if self.bridge.state().output_target.selected == OutputTarget::Wired
                    && self.effective_mirror_candidate().is_some()
                {
                    demand.device += 2;
                }
            }
            RuntimeInput::UsbHidInterfaceDisconnected { interface_id } => {
                demand = event(&BridgeEvent::UsbDeviceRemoved {
                    interface_id: *interface_id,
                })?;
                if let Some(interface) = self.usb_hid_interface(*interface_id) {
                    demand.storage = usize::from(
                        interface.input_profile_id.is_some()
                            && self.storage_health.allows_persistent_mutation(),
                    );
                    if self.bridge.state().output_target.selected == OutputTarget::Wired
                        && self.bridge.state().mirror_target.is_some()
                    {
                        demand.device += 2;
                    }
                }
            }
            RuntimeInput::UsbDeviceMetadataUpdated {
                vendor_id,
                product_id,
                instance_hash,
                ..
            } => {
                let identity = InputIdentity {
                    vendor_id: *vendor_id,
                    product_id: *product_id,
                    instance_hash: *instance_hash,
                };
                if self
                    .input_profiles
                    .profiles()
                    .iter()
                    .all(|profile| profile.identity != identity)
                {
                    if self.input_profiles.profiles().len()
                        == crate::input_profile::INPUT_PROFILE_CAPACITY
                        && self
                            .input_profiles
                            .profiles()
                            .iter()
                            .all(|profile| profile.connected)
                    {
                        return Err(RuntimeError::InputProfileCapacity);
                    }
                    demand.storage = usize::from(self.storage_health.allows_persistent_mutation());
                }
            }
            RuntimeInput::DeviceUsbState(state) => {
                let available = state.healthy && state.attached && state.configured;
                let selected = self.bridge.state().output_target.selected;
                let expected = if self.mirror.presentation_transition_pending {
                    self.mirror.transition_mirror_target
                } else if selected == OutputTarget::Wired {
                    self.effective_mirror_candidate()
                } else {
                    None
                };
                let matches =
                    match expected.and_then(|candidate| self.mirror_profile_hash(candidate)) {
                        Some(hash) => !state.fallback_active && state.active_profile_hash == hash,
                        None => state.fallback_active,
                    };
                let availability = if available && matches {
                    OutputTargetAvailability::Ready
                } else if state.healthy && state.attached {
                    OutputTargetAvailability::ConnectedNotReady
                } else {
                    OutputTargetAvailability::Unavailable
                };
                demand = event(&BridgeEvent::WiredAvailabilityChanged { availability })?;
                demand.device += usize::from(available && !matches);
            }
            RuntimeInput::DeviceProfileResult(_)
            | RuntimeInput::MirrorCandidateRegistered { .. } => {
                if self.bridge.state().output_target.selected == OutputTarget::Wired
                    && self.bridge.state().mirror_target.is_some()
                {
                    demand.device = 4;
                }
            }
            RuntimeInput::MirrorSourceDisconnected { .. } => {
                if self.bridge.state().output_target.selected == OutputTarget::Wired
                    && self.bridge.state().mirror_target.is_some()
                {
                    demand.device = 2;
                }
            }
            RuntimeInput::MirrorEndpointOut(_) => {
                demand.usb = usize::from(self.active_physical_mirror_source().is_some());
            }
            RuntimeInput::MirrorControlRequest(_) => {
                demand.usb = usize::from(self.active_physical_mirror_source().is_some());
                #[cfg(feature = "hardware-e2e")]
                {
                    demand.device = usize::from(
                        self.active_synthetic_mirror()
                            && self.mirror.synthetic_control_response.is_some(),
                    );
                }
            }
            RuntimeInput::DeviceCommandRequested(_) | RuntimeInput::MirrorControlCompleted(_) => {
                demand.device = 1;
            }
            RuntimeInput::RestoreStorage(storage) => {
                storage.validate()?;
                demand.effects = 1;
            }
            RuntimeInput::Realtime(_)
            | RuntimeInput::HostNameDiscovered { .. }
            | RuntimeInput::DiagnosticsEvent(_)
            | RuntimeInput::StorageHealthChanged(_) => {}
            #[cfg(feature = "hardware-e2e")]
            RuntimeInput::SyntheticMirrorControlResponse(_) => {}
        }
        use crate::usb_hid::power::UsbHostBusState;
        if self.usb_host_power.state() == UsbHostBusState::Suspended
            && matches!(
                input,
                RuntimeInput::BridgeEvent(
                    BridgeEvent::HostConnected { .. }
                        | BridgeEvent::WiredAvailabilityChanged { .. }
                ) | RuntimeInput::BleHostEvent {
                    event: BleHostAdapterEvent::Connected,
                    ..
                } | RuntimeInput::UsbHidInterfaceDisconnected { .. }
                    | RuntimeInput::DeviceUsbState(_)
            )
        {
            demand.usb += 1;
        }
        self.validate_persistence(demand)?;
        Ok(demand)
    }

    pub(super) fn validate_persistence(&self, demand: ControlDemand) -> Result<(), RuntimeError> {
        if demand.storage != 0 && !self.storage_health.allows_persistent_mutation() {
            return Err(RuntimeError::StorageUnavailable);
        }
        Ok(())
    }

    fn management_demand<const ACTIONS: usize>(
        &self,
        command: ManagementCommand,
    ) -> Result<ControlDemand, RuntimeError> {
        use super::management_handler::{
            management_command_requires_storage, valid_management_host,
        };
        if management_command_requires_storage(&command)
            && !self.storage_health.allows_persistent_mutation()
        {
            return Ok(ControlDemand::default());
        }
        let hosts = &self.bridge.state().hosts;
        let selected = self.bridge.state().output_target.selected;
        let event = match command {
            ManagementCommand::SelectHost(host)
                if valid_management_host::<HOSTS>(host)
                    && hosts.host(host).is_some()
                    && self.global_settings.switch_release_delay_ms == 0 =>
            {
                Some(BridgeEvent::SwitchTarget { target: host })
            }
            ManagementCommand::SelectOutputTarget(target) => {
                let target = target.to_output_target();
                (target.validate().is_ok() && !matches!(target, OutputTarget::Ble(host) if !valid_management_host::<HOSTS>(host)))
                    .then_some(BridgeEvent::SelectOutputTarget { target })
            }
            ManagementCommand::StartPairing(host_id)
                if valid_management_host::<HOSTS>(host_id)
                    && !hosts
                        .host(host_id)
                        .is_some_and(|host| host.bonded || host.bond.is_some()) =>
            {
                Some(BridgeEvent::EnterPairingMode { host_id })
            }
            ManagementCommand::CancelPairing => {
                self.pairing_mode
                    .map(|pairing| BridgeEvent::PairingModeExpired {
                        host_id: pairing.host_id,
                    })
            }
            ManagementCommand::ForgetHost(host_id)
                if valid_management_host::<HOSTS>(host_id) && hosts.host(host_id).is_some() =>
            {
                Some(BridgeEvent::ClearHost { host_id })
            }
            ManagementCommand::SetHostName { host_id, name }
                if valid_management_host::<HOSTS>(host_id) && hosts.host(host_id).is_some() =>
            {
                core::str::from_utf8(name.as_bytes())
                    .ok()
                    .and_then(FixedName::from_ascii)
                    .map(|name| BridgeEvent::SetHostName { host_id, name })
            }
            _ => None,
        };
        if let Some(event) = event {
            return Ok(self.bridge.validate_event(&event, ACTIONS)?);
        }
        let mut demand = ControlDemand::default();
        match command {
            ManagementCommand::SetSetting { id, target, value }
                if validate_setting_value(id, value)
                    && self
                        .setting_value(id, target)
                        .is_some_and(|previous| previous != value) =>
            {
                demand.storage = 1;
                demand.effects = usize::from(id == SettingId::LogLevel);
                let reset = self
                    .usb_interfaces
                    .iter()
                    .flatten()
                    .any(|interface| match target {
                        SettingTarget::Input(profile) => {
                            interface.input_profile_id == Some(profile)
                        }
                        SettingTarget::Destination(_) => id != SettingId::DestinationPlatform,
                        SettingTarget::Global => false,
                    });
                if reset {
                    let releases = self.bridge.input_removal_demand();
                    if releases.total() > ACTIONS {
                        return Err(BridgeError::ActionCapacity.into());
                    }
                    demand.append(releases);
                }
            }
            ManagementCommand::SetMirrorTarget(candidate)
                if self.mirror_profile_hash(candidate).is_some() =>
            {
                demand.storage = 1;
                demand.device = if selected == OutputTarget::Wired {
                    2
                } else {
                    0
                };
            }
            ManagementCommand::ClearMirrorTarget => {
                demand.storage = 1;
                demand.device = if selected == OutputTarget::Wired {
                    2
                } else {
                    0
                };
            }
            ManagementCommand::SetWiredHostLink { ble_host }
                if self.bridge.state().wired_ble_host != ble_host
                    && ble_host.is_none_or(|host| {
                        valid_management_host::<HOSTS>(host) && hosts.host(host).is_some()
                    }) =>
            {
                demand.storage = 1;
            }
            _ => {}
        }
        Ok(demand)
    }
}

impl<const HOSTS: usize, const USB_INTERFACES: usize> BridgeRuntime<HOSTS, USB_INTERFACES> {
    pub(super) fn handle_validated_input<
        const COMMANDS: usize,
        const ACTIONS: usize,
        const EVENTS: usize,
    >(
        &mut self,
        input: RuntimeInput<'_>,
        commands: &mut heapless::Vec<RuntimeCommand, COMMANDS>,
    ) -> Result<(), RuntimeError> {
        let result = self.apply_control::<COMMANDS, ACTIONS, EVENTS>(input, commands);
        self.sync_data_plane();
        result?;
        self.reconcile_usb_host_power(commands)
    }

    fn apply_control<const COMMANDS: usize, const ACTIONS: usize, const EVENTS: usize>(
        &mut self,
        input: RuntimeInput<'_>,
        commands: &mut heapless::Vec<RuntimeCommand, COMMANDS>,
    ) -> Result<(), RuntimeError> {
        match input {
            RuntimeInput::Realtime(_)
            | RuntimeInput::BridgeEvent(BridgeEvent::InputFrame(
                crate::input::InputFrame::Standard(_),
            )) => {
                unreachable!("realtime input uses the data plane")
            }
            RuntimeInput::BridgeEvent(BridgeEvent::InputFrame(
                crate::input::InputFrame::Vendor(_),
            )) => {
                commands.clear();
                self.bridge.data_plane_mut().ignore_vendor_frame();
                Ok(())
            }
            RuntimeInput::BridgeEvent(event) => {
                let event = match event {
                    BridgeEvent::WiredAvailabilityChanged {
                        availability: OutputTargetAvailability::Ready,
                    } if self.mirror.presentation_transition_pending => {
                        BridgeEvent::WiredAvailabilityChanged {
                            availability: OutputTargetAvailability::ConnectedNotReady,
                        }
                    }
                    event => event,
                };
                self.handle_bridge_event::<COMMANDS, ACTIONS>(event, commands)
            }
            RuntimeInput::ButtonIntent { intent, now_ms } => {
                self.handle_button_intent::<COMMANDS, ACTIONS>(intent, now_ms, commands)
            }
            RuntimeInput::ManagementRequest {
                destination,
                request,
                now_ms,
            } => self.handle_management_request::<COMMANDS, ACTIONS>(
                destination,
                request,
                now_ms,
                commands,
            ),
            RuntimeInput::Tick { now_ms } => {
                self.now_ms = now_ms;
                self.diagnostics_state.diagnostics.uptime_seconds =
                    now_ms.saturating_div(1000).min(u32::MAX as u64) as u32;
                self.handle_tick::<COMMANDS, ACTIONS>(now_ms, commands)
            }
            RuntimeInput::BleHostEvent { host_id, event } => {
                self.handle_ble_host_event::<COMMANDS, ACTIONS, EVENTS>(host_id, event, commands)
            }
            RuntimeInput::UsbHidInterfaceConnected {
                interface_id,
                device_id,
                led_output,
            } => self.register_usb_hid_interface::<COMMANDS, ACTIONS>(
                interface_id,
                device_id,
                led_output,
                commands,
            ),
            RuntimeInput::UsbHidInterfaceDisconnected { interface_id } => {
                self.unregister_usb_device::<COMMANDS, ACTIONS>(interface_id, commands)
            }
            RuntimeInput::UsbDeviceMetadataUpdated {
                device_id,
                vendor_id,
                product_id,
                instance_hash,
                name,
                flags,
            } => self.update_usb_device_metadata(
                device_id,
                InputIdentity {
                    vendor_id,
                    product_id,
                    instance_hash,
                },
                name,
                flags,
                commands,
            ),
            RuntimeInput::HostNameDiscovered { host_id, name } => {
                commands.clear();
                self.bridge
                    .set_discovered_host_name(host_id, name)
                    .map_err(BridgeError::HostState)?;
                Ok(())
            }
            RuntimeInput::DiagnosticsEvent(event) => {
                commands.clear();
                self.apply_diagnostics_event(event);
                Ok(())
            }
            RuntimeInput::StorageHealthChanged(health) => {
                commands.clear();
                self.storage_health = health;
                Ok(())
            }
            RuntimeInput::DeviceCommandRequested(command) => {
                commands.clear();
                push_command(commands, RuntimeCommand::DeviceCommand(command))
            }
            RuntimeInput::DeviceProfileResult(_)
            | RuntimeInput::MirrorEndpointOut(_)
            | RuntimeInput::MirrorControlRequest(_)
            | RuntimeInput::MirrorControlCompleted(_)
            | RuntimeInput::DeviceUsbState(_)
            | RuntimeInput::MirrorCandidateRegistered { .. }
            | RuntimeInput::MirrorSourceDisconnected { .. } => {
                self.handle_mirror_input::<COMMANDS, ACTIONS>(input, commands)
            }
            #[cfg(feature = "hardware-e2e")]
            RuntimeInput::SyntheticMirrorControlResponse(_) => {
                self.handle_mirror_input::<COMMANDS, ACTIONS>(input, commands)
            }
            RuntimeInput::RestoreStorage(storage) => {
                self.restore_storage_state::<COMMANDS>(storage, commands)
            }
        }
    }

    fn configured_button_intent(&self, intent: ButtonIntent) -> Option<ButtonIntent> {
        match match intent {
            ButtonIntent::NextConnectedTarget => self.global_settings.button_short_action,
            ButtonIntent::EnterPairingMode => self.global_settings.button_long_action,
            ButtonIntent::ClearActiveHostBond => self.global_settings.button_very_long_action,
        } {
            1 => Some(ButtonIntent::NextConnectedTarget),
            2 => Some(ButtonIntent::EnterPairingMode),
            3 => Some(ButtonIntent::ClearActiveHostBond),
            _ => None,
        }
    }

    fn handle_button_intent<const COMMANDS: usize, const ACTIONS: usize>(
        &mut self,
        intent: ButtonIntent,
        now_ms: u64,
        commands: &mut heapless::Vec<RuntimeCommand, COMMANDS>,
    ) -> Result<(), RuntimeError> {
        let Some(intent) = self.configured_button_intent(intent) else {
            commands.clear();
            return Ok(());
        };
        match intent {
            ButtonIntent::NextConnectedTarget => {
                let Some(target) = self.bridge.next_ready_output_target() else {
                    commands.clear();
                    return Ok(());
                };
                self.pending_target_switch = None;
                self.handle_bridge_event::<COMMANDS, ACTIONS>(
                    BridgeEvent::SelectOutputTarget { target },
                    commands,
                )
            }
            ButtonIntent::EnterPairingMode => {
                let Some(host_id) = self.bridge.state().hosts.pairing_candidate() else {
                    commands.clear();
                    return Ok(());
                };
                self.pairing_mode = Some(PairingModeState {
                    host_id,
                    deadline_ms: now_ms.saturating_add(PAIRING_MODE_TIMEOUT_MS),
                });
                self.handle_bridge_event::<COMMANDS, ACTIONS>(
                    BridgeEvent::EnterPairingMode { host_id },
                    commands,
                )
            }
            ButtonIntent::ClearActiveHostBond => {
                let Some(host_id) = self.bridge.state().hosts.active_target() else {
                    commands.clear();
                    return Ok(());
                };
                if self.pairing_mode.map(|state| state.host_id) == Some(host_id) {
                    self.pairing_mode = None;
                }
                self.handle_bridge_event::<COMMANDS, ACTIONS>(
                    BridgeEvent::ClearHost { host_id },
                    commands,
                )
            }
        }
    }

    fn handle_tick<const COMMANDS: usize, const ACTIONS: usize>(
        &mut self,
        now_ms: u64,
        commands: &mut heapless::Vec<RuntimeCommand, COMMANDS>,
    ) -> Result<(), RuntimeError> {
        commands.clear();
        if let Some(pending) = self.pending_target_switch
            && now_ms >= pending.deadline_ms
        {
            self.pending_target_switch = None;
            self.handle_bridge_event_append::<COMMANDS, ACTIONS>(
                BridgeEvent::SwitchTarget {
                    target: pending.target,
                },
                commands,
            )?;
        }
        if let Some(pairing_mode) = self.pairing_mode
            && now_ms >= pairing_mode.deadline_ms
        {
            self.pairing_mode = None;
            self.handle_bridge_event_append::<COMMANDS, ACTIONS>(
                BridgeEvent::PairingModeExpired {
                    host_id: pairing_mode.host_id,
                },
                commands,
            )?;
        }
        Ok(())
    }

    pub(super) fn request_target_switch_append<const COMMANDS: usize, const ACTIONS: usize>(
        &mut self,
        target: HostId,
        now_ms: u64,
        commands: &mut heapless::Vec<RuntimeCommand, COMMANDS>,
    ) -> Result<(), RuntimeError> {
        let delay_ms = self.global_settings.switch_release_delay_ms as u64;
        if delay_ms == 0 {
            self.pending_target_switch = None;
            return self.handle_bridge_event_append::<COMMANDS, ACTIONS>(
                BridgeEvent::SwitchTarget { target },
                commands,
            );
        }
        self.pending_target_switch = Some(PendingTargetSwitch {
            target,
            deadline_ms: now_ms.saturating_add(delay_ms),
        });
        Ok(())
    }
}
