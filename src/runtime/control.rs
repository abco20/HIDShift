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
                .map(|demand| self.bridge_demand_with_storage(event, demand))
                .map_err(RuntimeError::from)
        };
        let mut demand = ControlDemand::default();
        match input {
            RuntimeInput::BridgeEvent(BridgeEvent::WiredAvailabilityChanged { availability }) => {
                demand = event(&self.mirror.wired_availability_event(*availability))?;
            }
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
                now_ms,
            } => {
                demand = self.management_demand::<ACTIONS>(request.command, *now_ms)?;
                if super::management_handler::self_disconnect_host(
                    *destination,
                    request.command,
                    self.bridge.state().wired_ble_host,
                )
                .is_some()
                {
                    demand.ble += 1;
                } else if matches!(destination, ManagementDestination::WiredHid) {
                    demand.device += 1;
                } else {
                    demand.status += 1;
                }
            }
            RuntimeInput::ButtonIntent { intent, now_ms } => {
                if let Some(bridge_event) = self.button_event(*intent, *now_ms) {
                    demand = event(&bridge_event)?;
                }
            }
            RuntimeInput::Tick { now_ms } => {
                if let Some(expiry) = self.pairing_expiry(*now_ms) {
                    demand = event(&expiry)?;
                }
                if let Some(expiry) = self.mirror.unconfigured_expiry(*now_ms) {
                    demand.append(event(&expiry)?);
                }
                let mut power = self.usb_host_power;
                demand.usb += usize::from(
                    power
                        .update(
                            *now_ms,
                            self.bridge
                                .state()
                                .usb_hid_interfaces
                                .iter()
                                .any(Option::is_some),
                            self.bridge.has_connected_computer(),
                        )
                        .is_some(),
                );
            }
            RuntimeInput::BridgeEvent(
                bridge_event @ BridgeEvent::UsbHidInterfaceConnected { led_output, .. },
            ) => {
                if let Some(led_output) = led_output {
                    led_output.build(crate::input::KeyboardLedState::empty())?;
                }
                demand = event(bridge_event)?;
                // A second physical device can make the active Mirror candidate ineligible.
                if self.bridge.state().output_target.selected == OutputTarget::Wired
                    && self.effective_mirror_candidate().is_some()
                {
                    demand.device += 2;
                }
            }
            RuntimeInput::BridgeEvent(
                bridge_event @ BridgeEvent::UsbDeviceRemoved { interface_id },
            ) => {
                demand = event(bridge_event)?;
                if let Some(interface) = self.bridge.state().usb_hid_interface(*interface_id) {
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
            RuntimeInput::BridgeEvent(event_ref) => demand = event(event_ref)?,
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
                let update = self.device_usb_update(state);
                demand = event(&update.bridge_event())?;
                demand.device +=
                    usize::from(matches!(update, mirror::DeviceUsbUpdate::Activate { .. }));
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
                demand.ble = usize::from(
                    self.bridge
                        .restored_suppression_change(storage, storage.boot_target())
                        .is_some(),
                );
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
                } | RuntimeInput::BridgeEvent(BridgeEvent::UsbDeviceRemoved { .. })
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
        now_ms: u64,
    ) -> Result<ControlDemand, RuntimeError> {
        use super::management_handler::management_command_requires_storage;
        if management_command_requires_storage(&command)
            && !self.storage_health.allows_persistent_mutation()
        {
            return Ok(ControlDemand::default());
        }
        if self.check_management_bond(command).is_err() {
            return Ok(ControlDemand::default());
        }
        let selected = self.bridge.state().output_target.selected;
        if let Some(event) = self.management_bridge_event(command, now_ms) {
            return match event {
                Ok(event) => Ok(self.bridge.validate_event(&event, ACTIONS)?),
                Err(_) => Ok(ControlDemand::default()),
            };
        }
        let mut demand = ControlDemand::default();
        match command {
            ManagementCommand::SetSetting {
                id, target, value, ..
            } if validate_setting_value(id, value)
                && self
                    .setting_value(id, target)
                    .is_some_and(|previous| previous != value) =>
            {
                demand.storage = 1;
                demand.effects = usize::from(id == SettingId::LogLevel);
                let reset =
                    self.bridge
                        .state()
                        .usb_hid_interfaces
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
        commands.clear();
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
                self.bridge.data_plane_mut().ignore_vendor_frame();
                Ok(())
            }
            RuntimeInput::BridgeEvent(BridgeEvent::UsbHidInterfaceConnected {
                interface_id,
                device_id,
                led_output,
            }) => self.register_usb_hid_interface::<COMMANDS, ACTIONS>(
                interface_id,
                device_id,
                led_output,
                commands,
            ),
            RuntimeInput::BridgeEvent(BridgeEvent::UsbDeviceRemoved { interface_id }) => {
                self.unregister_usb_device::<COMMANDS, ACTIONS>(interface_id, commands)
            }
            RuntimeInput::BridgeEvent(event) => {
                let event = match event {
                    BridgeEvent::WiredAvailabilityChanged { availability } => {
                        self.mirror.wired_availability_event(availability)
                    }
                    event => event,
                };
                self.apply_bridge_event::<COMMANDS, ACTIONS>(event, commands)
            }
            RuntimeInput::ButtonIntent { intent, now_ms } => {
                if let Some(event) = self.button_event(intent, now_ms) {
                    self.apply_bridge_event::<COMMANDS, ACTIONS>(event, commands)?;
                }
                Ok(())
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
                if let Some(event) = self.pairing_expiry(now_ms) {
                    self.apply_bridge_event::<COMMANDS, ACTIONS>(event, commands)?;
                }
                if let Some(event) = self.mirror.unconfigured_expiry(now_ms) {
                    self.apply_bridge_event::<COMMANDS, ACTIONS>(event, commands)?;
                    self.mirror.finish_unconfigured_grace();
                }
                self.mirror.start_unconfigured_grace(now_ms);
                Ok(())
            }
            RuntimeInput::BleHostEvent { host_id, event } => {
                self.handle_ble_host_event::<COMMANDS, ACTIONS, EVENTS>(host_id, event, commands)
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
                self.bridge
                    .set_discovered_host_name(host_id, name)
                    .map_err(BridgeError::HostState)?;
                Ok(())
            }
            RuntimeInput::DiagnosticsEvent(event) => {
                self.apply_diagnostics_event(event);
                Ok(())
            }
            RuntimeInput::StorageHealthChanged(health) => {
                self.storage_health = health;
                Ok(())
            }
            RuntimeInput::DeviceCommandRequested(command) => {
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
                self.apply_storage_state::<COMMANDS>(storage, commands)
            }
        }
    }

    fn button_event(&self, intent: ButtonIntent, now_ms: u64) -> Option<BridgeEvent> {
        let action = match intent {
            ButtonIntent::NextConnectedTarget => self.global_settings.button_short_action,
            ButtonIntent::EnterPairingMode => self.global_settings.button_long_action,
            ButtonIntent::ClearActiveHostBond => self.global_settings.button_very_long_action,
        };
        match action {
            1 => self
                .bridge
                .next_ready_output_target()
                .map(|target| BridgeEvent::SelectOutputTarget { target }),
            2 => self
                .bridge
                .state()
                .hosts
                .pairing_candidate()
                .map(|host_id| start_pairing_event(host_id, now_ms)),
            3 => self
                .bridge
                .state()
                .hosts
                .active_target()
                .map(|host_id| BridgeEvent::ClearHost { host_id }),
            _ => None,
        }
    }

    fn pairing_expiry(&self, now_ms: u64) -> Option<BridgeEvent> {
        self.pairing_mode()
            .filter(|session| now_ms >= session.deadline_ms)
            .map(|session| BridgeEvent::PairingModeExpired {
                host_id: session.host_id,
            })
    }
}

pub(super) fn start_pairing_event(host_id: HostId, now_ms: u64) -> BridgeEvent {
    BridgeEvent::EnterPairingMode {
        session: PairingSession {
            host_id,
            deadline_ms: now_ms.saturating_add(PAIRING_MODE_TIMEOUT_MS),
        },
    }
}
