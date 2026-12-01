use crate::ble::{BleHostAdapterError, BleHostAdapterEvent, bridge_events_from_ble_host_event};
use crate::bridge::{Bridge, BridgeAction, BridgeError, BridgeEvent, BridgeStatus, ControlDemand};
use crate::dataplane::{ActiveRoute, DataPlaneOutput, PreparedInput, StandardReportReady};
use crate::ids::{DeviceId, HostId, InterfaceId};
use crate::input_profile::{InputIdentity, InputProfileId, InputProfileRegistry};
use crate::interchip::{
    ActivateProfile, MirrorControlRequest, MirrorControlResponse, ProfileResult,
    ProfileResultStatus, RawEndpointReport,
};
use crate::key_mapping::DestinationMappingSettings;
use crate::management::{
    ManagementDestination, ManagementDiagnostics, ManagementHistoryEvent, ManagementRequest,
};
use crate::mirror::{MirrorCandidateMetadata, MirrorCandidateRegistry};
use crate::output_target::{
    MirrorCandidateId, MirrorStableId, OutputTarget, OutputTargetAvailability, StoredOutputTarget,
};
use crate::runtime::message::RealtimeInput;
use crate::settings::GlobalSettings;
use crate::storage::{
    FixedName, STORED_HOSTS_MAX, StorageError, StorageHealth, StoragePersistPriority, StorageState,
};
use crate::target_control::ButtonIntent;
use crate::usb_hid::output::{KeyboardLedOutputError, KeyboardLedOutputReport};
use crate::usb_hid::power::UsbHostPowerPolicy;
use core::sync::atomic::{AtomicBool, Ordering};

pub mod bootstrap;
mod command;
mod control;
pub mod diagnostics;
pub mod driver;
mod management_handler;
mod mirror;
use mirror::MirrorRuntimeState;
pub mod message;
pub mod owner;
mod queues;

pub use command::DeviceTaskCommand;
pub use command::{
    BleCommandLane, BleTaskCommand, CommandClass, ManagementTaskResponse, RuntimeCommand,
    RuntimeEffect, StatusTaskCommand, StorageTaskCommand, UsbHostTaskCommand,
};
use diagnostics::RuntimeDiagnosticsState;
pub use diagnostics::{RuntimeCounters, RuntimeDiagnosticsEvent, RuntimeTransportMetrics};
pub use queues::{RuntimeCommandQueues, RuntimeDispatchError};

pub const RUNTIME_HOSTS_MAX: usize = STORED_HOSTS_MAX;
pub const RUNTIME_USB_INTERFACES_MAX: usize = 8;
pub const RUNTIME_HISTORY_CAPACITY: usize = 16;
pub const RELEASE_REPORTS_MAX: usize = 3;
pub const USB_LED_ACTIONS_MAX: usize = RUNTIME_USB_INTERFACES_MAX;
pub const TARGET_CONTROL_ACTIONS_MAX: usize = 4;
pub const RUNTIME_BRIDGE_ACTION_CAPACITY: usize =
    RELEASE_REPORTS_MAX + USB_LED_ACTIONS_MAX + TARGET_CONTROL_ACTIONS_MAX + 1;
pub const RUNTIME_COMMAND_CAPACITY: usize = RUNTIME_BRIDGE_ACTION_CAPACITY + 1;
pub const RUNTIME_BLE_EVENT_CAPACITY: usize = 2;
pub const RUNTIME_INPUT_QUEUE_CAPACITY: usize = 16;
pub const RUNTIME_BLE_GATT_WRITE_MAX_LEN: usize = 2;
pub const RUNTIME_BLE_COMMAND_QUEUE_CAPACITY: usize = RUNTIME_COMMAND_CAPACITY;
pub const RUNTIME_BLE_CONTROL_COMMAND_QUEUE_CAPACITY: usize = RUNTIME_COMMAND_CAPACITY;
pub const RUNTIME_BLE_NOTIFY_COMMAND_QUEUE_CAPACITY: usize = RUNTIME_COMMAND_CAPACITY;
pub const RUNTIME_USB_COMMAND_QUEUE_CAPACITY: usize = RUNTIME_COMMAND_CAPACITY;
pub const RUNTIME_DEVICE_COMMAND_QUEUE_CAPACITY: usize = RUNTIME_COMMAND_CAPACITY;
pub const RUNTIME_STORAGE_COMMAND_QUEUE_CAPACITY: usize = RUNTIME_COMMAND_CAPACITY;
pub const RUNTIME_STATUS_COMMAND_QUEUE_CAPACITY: usize = RUNTIME_COMMAND_CAPACITY;

pub type DefaultBridgeRuntime = BridgeRuntime<RUNTIME_HOSTS_MAX, RUNTIME_USB_INTERFACES_MAX>;
pub type RuntimeCommandVec = heapless::Vec<RuntimeCommand, RUNTIME_COMMAND_CAPACITY>;
pub type BleTaskCommandVec = heapless::Vec<BleTaskCommand, RUNTIME_BLE_COMMAND_QUEUE_CAPACITY>;
pub type UsbHostTaskCommandVec =
    heapless::Vec<UsbHostTaskCommand, RUNTIME_USB_COMMAND_QUEUE_CAPACITY>;
pub type StorageTaskCommandVec =
    heapless::Vec<StorageTaskCommand, RUNTIME_STORAGE_COMMAND_QUEUE_CAPACITY>;
pub type StatusTaskCommandVec =
    heapless::Vec<StatusTaskCommand, RUNTIME_STATUS_COMMAND_QUEUE_CAPACITY>;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RuntimeCapacities {
    pub hosts: usize,
    pub usb_interfaces: usize,
    pub bridge_actions: usize,
    pub commands: usize,
    pub ble_events: usize,
    pub input_queue: usize,
    pub ble_command_queue: usize,
    pub usb_command_queue: usize,
    pub storage_command_queue: usize,
    pub status_command_queue: usize,
}

pub const DEFAULT_RUNTIME_CAPACITIES: RuntimeCapacities = RuntimeCapacities {
    hosts: RUNTIME_HOSTS_MAX,
    usb_interfaces: RUNTIME_USB_INTERFACES_MAX,
    bridge_actions: RUNTIME_BRIDGE_ACTION_CAPACITY,
    commands: RUNTIME_COMMAND_CAPACITY,
    ble_events: RUNTIME_BLE_EVENT_CAPACITY,
    input_queue: RUNTIME_INPUT_QUEUE_CAPACITY,
    ble_command_queue: RUNTIME_BLE_COMMAND_QUEUE_CAPACITY,
    usb_command_queue: RUNTIME_USB_COMMAND_QUEUE_CAPACITY,
    storage_command_queue: RUNTIME_STORAGE_COMMAND_QUEUE_CAPACITY,
    status_command_queue: RUNTIME_STATUS_COMMAND_QUEUE_CAPACITY,
};

/// Coalesces periodic ticks without making their delivery depend on the input
/// queue becoming completely empty.
#[derive(Debug)]
pub struct RuntimeTickPending {
    pending: AtomicBool,
}

impl RuntimeTickPending {
    pub const fn new() -> Self {
        Self {
            pending: AtomicBool::new(false),
        }
    }

    pub fn try_mark_pending(&self) -> bool {
        self.pending
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    pub fn mark_processed(&self) {
        self.pending.store(false, Ordering::Release);
    }

    pub fn is_pending(&self) -> bool {
        self.pending.load(Ordering::Acquire)
    }
}

impl Default for RuntimeTickPending {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RuntimeInput<'a> {
    BridgeEvent(BridgeEvent),
    ButtonIntent {
        intent: ButtonIntent,
        now_ms: u64,
    },
    ManagementRequest {
        destination: ManagementDestination,
        request: ManagementRequest,
        now_ms: u64,
    },
    Tick {
        now_ms: u64,
    },
    BleHostEvent {
        host_id: HostId,
        event: BleHostAdapterEvent<'a>,
    },
    UsbHidInterfaceConnected {
        interface_id: InterfaceId,
        device_id: DeviceId,
        led_output: Option<KeyboardLedOutputReport>,
    },
    UsbHidInterfaceDisconnected {
        interface_id: InterfaceId,
    },
    UsbDeviceMetadataUpdated {
        device_id: DeviceId,
        vendor_id: u16,
        product_id: u16,
        instance_hash: u64,
        name: FixedName,
        flags: u8,
    },
    HostNameDiscovered {
        host_id: HostId,
        name: FixedName,
    },
    DiagnosticsEvent(RuntimeDiagnosticsEvent),
    StorageHealthChanged(StorageHealth),
    DeviceCommandRequested(DeviceTaskCommand),
    DeviceProfileResult(ProfileResult),
    MirrorEndpointOut(RawEndpointReport),
    Realtime(RealtimeInput),
    MirrorControlRequest(MirrorControlRequest),
    MirrorControlCompleted(MirrorControlResponse),
    #[cfg(feature = "hardware-e2e")]
    SyntheticMirrorControlResponse(MirrorControlResponse),
    DeviceUsbState(crate::interchip::UsbState),
    MirrorCandidateRegistered {
        candidate: MirrorCandidateId,
        stable_id: MirrorStableId,
        profile_hash: Option<u32>,
        synthetic: bool,
        source_device: Option<DeviceId>,
    },
    MirrorSourceDisconnected {
        device_id: DeviceId,
    },
    RestoreStorage(&'a StorageState),
}

impl RuntimeInput<'_> {
    fn realtime(&self) -> Option<RealtimeInput> {
        match self {
            Self::Realtime(input) => Some(*input),
            Self::BridgeEvent(BridgeEvent::InputFrame(crate::input::InputFrame::Standard(
                frame,
            ))) => Some(RealtimeInput::Standard(*frame)),
            _ => None,
        }
    }
}

#[cfg_attr(test, derive(Clone))]
#[derive(Debug, Eq, PartialEq)]
pub struct BridgeRuntime<const HOSTS: usize, const USB_INTERFACES: usize> {
    bridge: Bridge<HOSTS>,
    usb_interfaces: [Option<UsbHidInterfaceRuntimeState>; USB_INTERFACES],
    storage_generation: u32,
    pairing_mode: Option<PairingModeState>,
    global_settings: GlobalSettings,
    input_profiles: InputProfileRegistry,
    wired_mapping: DestinationMappingSettings,
    now_ms: u64,
    diagnostics_state: RuntimeDiagnosticsState<HOSTS>,
    pending_target_switch: Option<PendingTargetSwitch>,
    storage_health: StorageHealth,
    usb_host_power: UsbHostPowerPolicy,
    mirror: MirrorRuntimeState,
}

impl<const HOSTS: usize, const USB_INTERFACES: usize> BridgeRuntime<HOSTS, USB_INTERFACES> {
    pub const fn new(storage_generation: u32) -> Self {
        Self {
            bridge: Bridge::new(),
            usb_interfaces: [None; USB_INTERFACES],
            storage_generation,
            pairing_mode: None,
            global_settings: GlobalSettings::DEFAULT,
            input_profiles: InputProfileRegistry::new(),
            wired_mapping: DestinationMappingSettings::DEFAULT,
            now_ms: 0,
            diagnostics_state: RuntimeDiagnosticsState::new(),
            pending_target_switch: None,
            storage_health: StorageHealth::Persistent,
            usb_host_power: UsbHostPowerPolicy::new(),
            mirror: MirrorRuntimeState::new(),
        }
    }

    pub const fn bridge(&self) -> &Bridge<HOSTS> {
        &self.bridge
    }

    pub const fn storage_generation(&self) -> u32 {
        self.storage_generation
    }

    pub const fn pairing_mode(&self) -> Option<PairingModeState> {
        self.pairing_mode
    }

    pub fn mark_host_disconnected_for_quiesce(&mut self, host_id: HostId) {
        self.bridge.mark_host_disconnected_for_quiesce(host_id);
    }

    pub fn prepare_for_quiesce(&mut self) -> Result<(), RuntimeError> {
        self.bridge.prepare_for_quiesce()?;
        Ok(())
    }

    pub const fn counters(&self) -> RuntimeCounters {
        self.diagnostics_state.counters
    }

    pub const fn storage_health(&self) -> StorageHealth {
        self.storage_health
    }

    pub fn storage_state(&self) -> Result<StorageState, StorageError> {
        let mut state = self.bridge.storage_state(self.storage_generation)?;
        state.global_settings = self.global_settings;
        state.input_profiles = self.input_profiles.clone();
        state.wired_mapping = self.wired_mapping;
        Ok(state)
    }

    pub fn restore_storage_state<const COMMANDS: usize>(
        &mut self,
        storage: &StorageState,
        commands: &mut heapless::Vec<RuntimeCommand, COMMANDS>,
    ) -> Result<(), RuntimeError> {
        storage.validate()?;
        if COMMANDS == 0 {
            return Err(RuntimeError::CommandCapacity);
        }
        let boot_host = if storage.global_settings.boot_target != 0 {
            Some(HostId(storage.global_settings.boot_target))
        } else if storage.global_settings.restore_last_target {
            match storage.presentation.output_target {
                // Older images stored BLE selection only in last_active_host.
                StoredOutputTarget::Wired => storage.last_active_host,
                StoredOutputTarget::Ble(slot) => Some(slot.into()),
            }
        } else {
            None
        };
        let boot_slot = boot_host
            .filter(|selected| storage.hosts().iter().any(|host| host.host_id == *selected))
            .and_then(|host| host.validated().ok());
        self.bridge.restore_storage_with_target(
            storage,
            boot_slot.map(HostId::from),
            boot_slot.map_or(OutputTarget::Wired, |slot| OutputTarget::Ble(slot.into())),
        )?;
        commands.clear();
        self.storage_generation = storage.generation;
        self.global_settings = storage.global_settings;
        self.input_profiles = storage.input_profiles.clone();
        self.wired_mapping = storage.wired_mapping;
        self.bridge.data_plane_mut().clear_device_transforms();
        self.pairing_mode = None;
        self.sync_data_plane();
        push_command(
            commands,
            RuntimeCommand::ApplyEffect(RuntimeEffect::SetLogLevel(self.global_settings.log_level)),
        )?;
        Ok(())
    }

    pub fn handle_input<const COMMANDS: usize, const ACTIONS: usize, const EVENTS: usize>(
        &mut self,
        input: RuntimeInput<'_>,
        commands: &mut heapless::Vec<RuntimeCommand, COMMANDS>,
    ) -> Result<(), RuntimeError> {
        if let Some(input) = input.realtime() {
            return self.handle_realtime_input::<COMMANDS, ACTIONS>(input, commands);
        }
        let demand = self.control_demand::<ACTIONS, EVENTS>(&input)?;
        if demand.total() > COMMANDS {
            return Err(RuntimeError::CommandCapacity);
        }
        self.handle_validated_input::<COMMANDS, ACTIONS, EVENTS>(input, commands)
    }

    fn handle_validated_input<const COMMANDS: usize, const ACTIONS: usize, const EVENTS: usize>(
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
            } => {
                commands.clear();
                let identity = InputIdentity {
                    vendor_id,
                    product_id,
                    instance_hash,
                };
                let is_new_profile = !self
                    .input_profiles
                    .profiles()
                    .iter()
                    .any(|profile| profile.identity == identity);
                let profile_id = self
                    .input_profiles
                    .observe(identity, self.now_ms)
                    .map_err(|_| RuntimeError::InputProfileCapacity)?;
                if self.input_profile_for_device(device_id) != Some(profile_id) {
                    self.bridge
                        .data_plane_mut()
                        .reset_device_transforms(&[device_id]);
                }
                for interface in self.usb_interfaces.iter_mut().flatten() {
                    if interface.device_id == device_id {
                        interface.vendor_id = vendor_id;
                        interface.product_id = product_id;
                        interface.name = name;
                        interface.flags |= flags;
                        interface.input_profile_id = Some(profile_id);
                    }
                }
                if let Some(last) = self.diagnostics_state.history.back_mut()
                    && last.kind == 3
                    && last.subject == device_id.0
                {
                    last.vendor_id = vendor_id;
                    last.product_id = product_id;
                }
                if is_new_profile && self.storage_health.allows_persistent_mutation() {
                    self.push_storage_snapshot(commands, StoragePersistPriority::Lazy)?;
                }
                Ok(())
            }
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

    fn reconcile_usb_host_power<const COMMANDS: usize>(
        &mut self,
        commands: &mut heapless::Vec<RuntimeCommand, COMMANDS>,
    ) -> Result<(), RuntimeError> {
        let usb_device_present = self.usb_interfaces.iter().any(Option::is_some);
        let computer_connected = self.bridge.has_connected_computer();
        if let Some(state) =
            self.usb_host_power
                .update(self.now_ms, usb_device_present, computer_connected)
        {
            push_command(commands, RuntimeCommand::SetUsbHostBusState(state))?;
        }
        Ok(())
    }

    fn sync_data_plane(&mut self) {
        self.bridge.refresh_data_route();
        let active = self.bridge.state().output_target.active;
        let selected = self.bridge.state().output_target.selected;
        let route = if let Some(device) = self.active_physical_mirror_source() {
            Some(ActiveRoute::Mirror(device))
        } else if (self.mirror.presentation_transition_pending && selected == OutputTarget::Wired)
            || (active == Some(OutputTarget::Wired) && self.mirror.active_mirror_target.is_some())
        {
            Some(ActiveRoute::Transitioning)
        } else {
            None
        };
        let mapping = self.active_destination_mapping();
        let data_plane = self.bridge.data_plane_mut();
        if let Some(route) = route {
            data_plane.set_route(route, StandardReportReady::NONE, mapping);
        } else {
            data_plane.set_destination(mapping);
        }
    }

    #[cfg(test)]
    pub(crate) fn process_data_plane(
        &mut self,
        input: RealtimeInput,
        ble_capacity: usize,
        device_capacity: usize,
    ) -> Result<DataPlaneOutput, RuntimeError> {
        let prepared = self.prepare_data_plane(input, ble_capacity, device_capacity)?;
        Ok(self.commit_data_plane(prepared))
    }

    fn prepare_data_plane(
        &self,
        input: RealtimeInput,
        ble_capacity: usize,
        device_capacity: usize,
    ) -> Result<PreparedInput, RuntimeError> {
        let device = input.device_id();
        let profile = self
            .input_profile_for_device(device)
            .and_then(|id| self.input_profiles.get(id))
            .map(|profile| &profile.settings);
        let data_plane = &self.bridge.state().data_plane;
        let capacity = match data_plane.route() {
            ActiveRoute::Ble(_) => ble_capacity,
            _ => device_capacity,
        };
        match input {
            RealtimeInput::Standard(frame) => {
                data_plane.prepare_standard_frame(frame, profile, capacity)
            }
            RealtimeInput::RawEndpoint {
                device_id,
                report,
                standard,
                ..
            } => data_plane.prepare_raw_endpoint_in(device_id, report, standard, profile, capacity),
        }
        .map_err(|error| match error {
            BridgeError::ActionCapacity => RuntimeError::CommandCapacity,
            error => RuntimeError::Bridge(error),
        })
    }

    fn commit_data_plane(&mut self, prepared: PreparedInput) -> DataPlaneOutput {
        let output = self.bridge.data_plane_mut().commit_input(prepared);
        if matches!(output, DataPlaneOutput::Dropped { .. }) {
            self.diagnostics_state
                .counters
                .mirror_non_target_input_dropped = self
                .diagnostics_state
                .counters
                .mirror_non_target_input_dropped
                .saturating_add(1);
        }
        output
    }

    fn shortcut_demand<const ACTIONS: usize>(
        &self,
        output: &DataPlaneOutput,
    ) -> Result<(Option<OutputTarget>, ControlDemand), RuntimeError> {
        if matches!(
            output,
            DataPlaneOutput::Standard {
                shortcut_triggered: true,
                ..
            } | DataPlaneOutput::Dropped {
                shortcut_triggered: true
            }
        ) {
            return self.plan_shortcut_switch::<ACTIONS>();
        }
        Ok((None, ControlDemand::default()))
    }

    #[cold]
    #[inline(never)]
    fn plan_shortcut_switch<const ACTIONS: usize>(
        &self,
    ) -> Result<(Option<OutputTarget>, ControlDemand), RuntimeError> {
        let Some(target) = self.bridge.next_ready_output_target() else {
            return Ok((None, ControlDemand::default()));
        };
        let demand = self
            .bridge
            .validate_event(&BridgeEvent::SelectOutputTarget { target }, ACTIONS)?;
        self.validate_persistence(demand)?;
        Ok((Some(target), demand))
    }

    pub(crate) fn handle_realtime_input<const COMMANDS: usize, const ACTIONS: usize>(
        &mut self,
        input: RealtimeInput,
        commands: &mut heapless::Vec<RuntimeCommand, COMMANDS>,
    ) -> Result<(), RuntimeError> {
        let prepared = self.prepare_data_plane(input, COMMANDS, COMMANDS)?;
        let (target, demand) = self.shortcut_demand::<ACTIONS>(&prepared.output)?;
        if demand.total() + prepared.output.report_demand().total() > COMMANDS {
            return Err(RuntimeError::CommandCapacity);
        }
        let output = self.commit_data_plane(prepared);
        commands.clear();
        match output {
            DataPlaneOutput::Standard { route, reports, .. } => {
                for (report, reason) in reports {
                    if let Some(command) = route.output_target().map(|target| match target {
                        OutputTarget::Ble(host_id) => {
                            RuntimeCommand::BleCommand(BleTaskCommand::Notify {
                                host_id,
                                report: report.into(),
                                reason,
                            })
                        }
                        OutputTarget::Wired => {
                            RuntimeCommand::DeviceCommand(DeviceTaskCommand::StandardReport {
                                report,
                                reason,
                            })
                        }
                    }) {
                        push_command(commands, command)?;
                    }
                }
            }
            DataPlaneOutput::MirrorRaw(report) => {
                push_command(
                    commands,
                    RuntimeCommand::DeviceCommand(DeviceTaskCommand::RawEndpointIn(report)),
                )?;
            }
            _ => {}
        }
        if let Some(target) = target {
            self.handle_shortcut_target_switch::<COMMANDS, ACTIONS>(target, commands)?;
        }
        Ok(())
    }

    pub fn register_usb_hid_interface<const COMMANDS: usize, const ACTIONS: usize>(
        &mut self,
        interface_id: InterfaceId,
        device_id: DeviceId,
        led_output: Option<KeyboardLedOutputReport>,
        commands: &mut heapless::Vec<RuntimeCommand, COMMANDS>,
    ) -> Result<(), RuntimeError> {
        let first_interface_for_device = !self
            .usb_interfaces
            .iter()
            .flatten()
            .any(|interface| interface.device_id == device_id);
        self.upsert_usb_hid_interface(interface_id, device_id, led_output)?;
        let result = self.handle_event::<COMMANDS, ACTIONS>(
            BridgeEvent::UsbHidInterfaceConnected {
                interface_id,
                device_id,
                keyboard_led_sink: led_output.is_some(),
            },
            commands,
        );
        if first_interface_for_device {
            self.record_history(3, device_id.0, 0, 0, 0);
        }
        result?;
        if first_interface_for_device {
            self.reconcile_wired_presentation(commands)?;
        }
        Ok(())
    }

    pub fn unregister_usb_device<const COMMANDS: usize, const ACTIONS: usize>(
        &mut self,
        interface_id: InterfaceId,
        commands: &mut heapless::Vec<RuntimeCommand, COMMANDS>,
    ) -> Result<(), RuntimeError> {
        let removed = self
            .usb_hid_interface_index(interface_id)
            .and_then(|index| self.usb_interfaces[index]);
        if let Some(index) = self.usb_hid_interface_index(interface_id) {
            self.usb_interfaces[index] = None;
        }
        self.handle_event::<COMMANDS, ACTIONS>(
            BridgeEvent::UsbDeviceRemoved { interface_id },
            commands,
        )?;
        if let Some(device_id) = removed.map(|interface| interface.device_id)
            && !self
                .usb_interfaces
                .iter()
                .flatten()
                .any(|interface| interface.device_id == device_id)
        {
            self.bridge.data_plane_mut().remove_device(device_id);
            let disconnected_profile = removed.and_then(|interface| interface.input_profile_id);
            if let Some(profile_id) = disconnected_profile
                && !self
                    .usb_interfaces
                    .iter()
                    .flatten()
                    .any(|interface| interface.input_profile_id == Some(profile_id))
            {
                let _ = self.input_profiles.disconnect(profile_id, self.now_ms);
                if self.storage_health.allows_persistent_mutation() {
                    self.push_storage_snapshot(commands, StoragePersistPriority::Lazy)?;
                }
            }
            self.record_history(4, device_id.0, 0, 0, 0);
            {
                self.mirror.mirror_candidates.clear_source(device_id);
                self.reconcile_wired_presentation(commands)?;
            }
        }
        Ok(())
    }

    pub fn handle_event<const COMMANDS: usize, const ACTIONS: usize>(
        &mut self,
        event: BridgeEvent,
        commands: &mut heapless::Vec<RuntimeCommand, COMMANDS>,
    ) -> Result<(), RuntimeError> {
        if let BridgeEvent::InputFrame(crate::input::InputFrame::Standard(frame)) = event {
            return self.handle_realtime_input::<COMMANDS, ACTIONS>(
                RealtimeInput::Standard(frame),
                commands,
            );
        }
        commands.clear();
        let result = self.handle_bridge_event_append::<COMMANDS, ACTIONS>(event, commands);
        self.sync_data_plane();
        result
    }

    pub fn handle_ble_host_event<
        const COMMANDS: usize,
        const ACTIONS: usize,
        const EVENTS: usize,
    >(
        &mut self,
        host_id: HostId,
        event: BleHostAdapterEvent<'_>,
        commands: &mut heapless::Vec<RuntimeCommand, COMMANDS>,
    ) -> Result<(), RuntimeError> {
        commands.clear();
        let mut events = heapless::Vec::<BridgeEvent, EVENTS>::new();
        bridge_events_from_ble_host_event(host_id, event, &mut events)?;

        for event in events {
            self.handle_bridge_event_append::<COMMANDS, ACTIONS>(event, commands)?;
        }

        Ok(())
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

    fn handle_shortcut_target_switch<const COMMANDS: usize, const ACTIONS: usize>(
        &mut self,
        target: OutputTarget,
        commands: &mut heapless::Vec<RuntimeCommand, COMMANDS>,
    ) -> Result<(), RuntimeError> {
        self.pending_target_switch = None;
        self.handle_bridge_event_append::<COMMANDS, ACTIONS>(
            BridgeEvent::SelectOutputTarget { target },
            commands,
        )?;
        self.sync_data_plane();
        Ok(())
    }

    fn push_storage_snapshot<const COMMANDS: usize>(
        &mut self,
        commands: &mut heapless::Vec<RuntimeCommand, COMMANDS>,
        priority: StoragePersistPriority,
    ) -> Result<(), RuntimeError> {
        if !self.storage_health.allows_persistent_mutation() {
            return Err(RuntimeError::StorageUnavailable);
        }
        self.storage_generation = self.storage_generation.wrapping_add(1);
        if HOSTS > STORED_HOSTS_MAX {
            self.bridge.storage_state(self.storage_generation)?;
        }
        push_command(commands, RuntimeCommand::PersistStorage { priority })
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

    fn request_target_switch_append<const COMMANDS: usize, const ACTIONS: usize>(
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

    fn handle_bridge_event<const COMMANDS: usize, const ACTIONS: usize>(
        &mut self,
        event: BridgeEvent,
        commands: &mut heapless::Vec<RuntimeCommand, COMMANDS>,
    ) -> Result<(), RuntimeError> {
        commands.clear();
        self.handle_bridge_event_append::<COMMANDS, ACTIONS>(event, commands)
    }

    fn handle_bridge_event_append<const COMMANDS: usize, const ACTIONS: usize>(
        &mut self,
        event: BridgeEvent,
        commands: &mut heapless::Vec<RuntimeCommand, COMMANDS>,
    ) -> Result<(), RuntimeError> {
        let persist_priority = storage_persist_priority_for_event(&event);
        let mut actions = heapless::Vec::<BridgeAction, ACTIONS>::new();
        let demand = self.bridge.validate_event(&event, ACTIONS)?;
        self.validate_persistence(demand)?;
        if demand.total() > COMMANDS - commands.len() {
            return Err(RuntimeError::CommandCapacity);
        }
        self.observe_bridge_event(&event);
        self.bridge.handle_event_in_place(event, &mut actions)?;

        for action in actions {
            self.dispatch_bridge_action(action, persist_priority, commands)?;
        }

        Ok(())
    }

    fn observe_bridge_event(&mut self, event: &BridgeEvent) {
        match event {
            BridgeEvent::HostConnected { host_id } => {
                if let Some(value) = host_id.0.checked_sub(1).and_then(|index| {
                    self.diagnostics_state
                        .host_last_connected_seconds
                        .get_mut(index as usize)
                }) {
                    *value = self.now_ms.saturating_div(1000).min(u32::MAX as u64) as u32;
                }
                self.record_history(1, host_id.0, 0, 0, 0)
            }
            BridgeEvent::HostDisconnected { host_id } => {
                if let Some(value) = host_id.0.checked_sub(1).and_then(|index| {
                    self.diagnostics_state
                        .host_last_disconnected_seconds
                        .get_mut(index as usize)
                }) {
                    *value = self.now_ms.saturating_div(1000).min(u32::MAX as u64) as u32;
                }
                self.record_history(2, host_id.0, 0, 0, 0);
            }
            BridgeEvent::SwitchTarget { target } => self.record_history(5, target.0, 0, 0, 0),
            BridgeEvent::EnterPairingMode { host_id } => self.record_history(6, host_id.0, 0, 0, 0),
            _ => {}
        }
        match event {
            BridgeEvent::EnterPairingMode { host_id }
                if self.pairing_mode.map(|state| state.host_id) != Some(*host_id) =>
            {
                self.pairing_mode = Some(PairingModeState {
                    host_id: *host_id,
                    deadline_ms: self
                        .pairing_mode
                        .map(|state| state.deadline_ms)
                        .unwrap_or(PAIRING_MODE_TIMEOUT_MS),
                });
            }
            BridgeEvent::EnterPairingMode { .. } => {}
            BridgeEvent::PairingModeExpired { host_id } | BridgeEvent::ClearHost { host_id }
                if self.pairing_mode.map(|state| state.host_id) == Some(*host_id) =>
            {
                self.pairing_mode = None;
            }
            BridgeEvent::HostSecurityChanged {
                host_id,
                bonded: true,
                ..
            } if self.pairing_mode.map(|state| state.host_id) == Some(*host_id) => {
                self.pairing_mode = None;
            }
            _ => {}
        }
    }

    fn dispatch_bridge_action<const COMMANDS: usize>(
        &mut self,
        action: BridgeAction,
        persist_priority: Option<StoragePersistPriority>,
        commands: &mut heapless::Vec<RuntimeCommand, COMMANDS>,
    ) -> Result<(), RuntimeError> {
        match action {
            BridgeAction::Notify {
                target,
                report,
                reason,
            } => match target {
                OutputTarget::Ble(host_id) => push_command(
                    commands,
                    RuntimeCommand::BleCommand(BleTaskCommand::Notify {
                        host_id,
                        report: report.into(),
                        reason,
                    }),
                ),
                OutputTarget::Wired => {
                    if self.mirror.presentation_transition_pending {
                        return Ok(());
                    }
                    push_command(
                        commands,
                        RuntimeCommand::DeviceCommand(DeviceTaskCommand::StandardReport {
                            report,
                            reason,
                        }),
                    )
                }
            },
            BridgeAction::AllowPairing { host_id } => push_command(
                commands,
                RuntimeCommand::BleCommand(BleTaskCommand::AllowPairing { host_id }),
            ),
            BridgeAction::RejectPairing { host_id } => push_command(
                commands,
                RuntimeCommand::BleCommand(BleTaskCommand::RejectPairing { host_id }),
            ),
            BridgeAction::ClearBond { host_id, bond } => push_command(
                commands,
                RuntimeCommand::BleCommand(BleTaskCommand::ClearBond { host_id, bond }),
            ),
            BridgeAction::ActivateInput { host_id } => push_command(
                commands,
                RuntimeCommand::BleCommand(BleTaskCommand::ActivateInput { host_id }),
            ),
            BridgeAction::ActivateWired { operation_id } => {
                let target = self.effective_mirror_candidate();
                let mirror = target.and_then(|candidate| self.mirror_profile_hash(candidate));
                self.mirror.presentation_transition_pending = true;
                self.mirror.transition_mirror_target = target;
                self.bridge.hold_wired_presentation_transition();
                push_command(
                    commands,
                    RuntimeCommand::DeviceCommand(match mirror {
                        Some(profile_hash) => DeviceTaskCommand::ActivateMirror(ActivateProfile {
                            operation_id,
                            profile_hash,
                        }),
                        None => DeviceTaskCommand::ActivateFallback { operation_id },
                    }),
                )
            }
            BridgeAction::EnsureFallback { operation_id } => {
                self.mirror.presentation_transition_pending = true;
                self.mirror.transition_mirror_target = None;
                self.mirror.active_mirror_target = None;
                push_command(
                    commands,
                    RuntimeCommand::DeviceCommand(DeviceTaskCommand::ActivateFallback {
                        operation_id,
                    }),
                )
            }
            BridgeAction::UsbSetKeyboardLeds {
                interface_id,
                device_id,
                leds,
            } => {
                let keyboard = self
                    .usb_hid_interface(interface_id)
                    .ok_or(RuntimeError::UsbHidInterfaceNotRegistered { interface_id })?;
                let led_output = keyboard
                    .led_output
                    .ok_or(RuntimeError::UsbHidInterfaceNotRegistered { interface_id })?;
                let bytes = led_output.build(leds)?;
                push_command(
                    commands,
                    RuntimeCommand::UsbKeyboardLedWrite {
                        interface_id,
                        device_id,
                        bytes,
                    },
                )
            }
            BridgeAction::PersistProfiles => self.push_storage_snapshot(
                commands,
                persist_priority.unwrap_or(StoragePersistPriority::Normal),
            ),
            BridgeAction::StatusChanged(status) => {
                if status.pairable_host.is_none() {
                    self.pairing_mode = None;
                }
                let snapshot = self.next_status_snapshot(status);
                push_command(commands, RuntimeCommand::StatusChanged(snapshot))
            }
        }
    }

    fn upsert_usb_hid_interface(
        &mut self,
        interface_id: InterfaceId,
        device_id: DeviceId,
        led_output: Option<KeyboardLedOutputReport>,
    ) -> Result<(), RuntimeError> {
        if let Some(index) = self.usb_hid_interface_index(interface_id) {
            self.usb_interfaces[index] = Some(UsbHidInterfaceRuntimeState {
                interface_id,
                device_id,
                led_output,
                vendor_id: 0,
                product_id: 0,
                name: FixedName::empty(),
                flags: if led_output.is_some() { 0x02 } else { 0 },
                input_profile_id: None,
            });
            return Ok(());
        }

        let Some(index) = self.usb_interfaces.iter().position(Option::is_none) else {
            return Err(RuntimeError::UsbHidInterfaceCapacity);
        };
        self.usb_interfaces[index] = Some(UsbHidInterfaceRuntimeState {
            interface_id,
            device_id,
            led_output,
            vendor_id: 0,
            product_id: 0,
            name: FixedName::empty(),
            flags: if led_output.is_some() { 0x02 } else { 0 },
            input_profile_id: None,
        });
        Ok(())
    }

    fn usb_hid_interface(&self, interface_id: InterfaceId) -> Option<UsbHidInterfaceRuntimeState> {
        self.usb_hid_interface_index(interface_id)
            .and_then(|index| self.usb_interfaces[index])
    }

    fn usb_hid_interface_index(&self, interface_id: InterfaceId) -> Option<usize> {
        self.usb_interfaces
            .iter()
            .position(|state| matches!(state, Some(state) if state.interface_id == interface_id))
    }

    fn input_profile_for_device(&self, device_id: DeviceId) -> Option<InputProfileId> {
        self.usb_interfaces
            .iter()
            .flatten()
            .find(|interface| interface.device_id == device_id)
            .and_then(|interface| interface.input_profile_id)
    }

    fn reset_profile_inputs<const COMMANDS: usize, const ACTIONS: usize>(
        &mut self,
        profile_id: InputProfileId,
        commands: &mut heapless::Vec<RuntimeCommand, COMMANDS>,
    ) -> Result<(), RuntimeError> {
        let mut devices = heapless::Vec::<DeviceId, USB_INTERFACES>::new();
        for interface in self.usb_interfaces.iter().flatten() {
            if interface.input_profile_id == Some(profile_id)
                && !devices.contains(&interface.device_id)
            {
                let _ = devices.push(interface.device_id);
            }
        }
        self.reset_input_devices::<COMMANDS, ACTIONS>(&devices, commands)
    }

    fn reset_all_input_devices<const COMMANDS: usize, const ACTIONS: usize>(
        &mut self,
        commands: &mut heapless::Vec<RuntimeCommand, COMMANDS>,
    ) -> Result<(), RuntimeError> {
        let mut devices = heapless::Vec::<DeviceId, USB_INTERFACES>::new();
        for interface in self.usb_interfaces.iter().flatten() {
            if !devices.contains(&interface.device_id) {
                let _ = devices.push(interface.device_id);
            }
        }
        self.reset_input_devices::<COMMANDS, ACTIONS>(&devices, commands)
    }

    fn reset_input_devices<const COMMANDS: usize, const ACTIONS: usize>(
        &mut self,
        devices: &[DeviceId],
        commands: &mut heapless::Vec<RuntimeCommand, COMMANDS>,
    ) -> Result<(), RuntimeError> {
        self.bridge
            .data_plane_mut()
            .reset_device_transforms(devices);
        let mut actions = heapless::Vec::<BridgeAction, ACTIONS>::new();
        self.bridge.reset_input_devices(devices, &mut actions)?;
        for action in actions {
            self.dispatch_bridge_action(action, None, commands)?;
        }
        Ok(())
    }

    fn suppress_mapping_for_connected_inputs(&mut self) {
        let data_plane = self.bridge.data_plane_mut();
        data_plane.clear_mapping_suppression();
        for interface in self.usb_interfaces.iter().flatten() {
            let keyboard = interface.flags & 0x02 != 0;
            let consumer = interface.flags & 0x08 != 0;
            if keyboard || consumer {
                data_plane.suppress_mapping(interface.device_id, keyboard, consumer);
            }
        }
    }

    fn active_destination_mapping(&self) -> DestinationMappingSettings {
        let target = self.bridge.state().output_target.active;

        target
            .and_then(|target| self.destination_mapping(target))
            .unwrap_or(DestinationMappingSettings::DEFAULT)
    }

    fn destination_mapping(&self, target: OutputTarget) -> Option<DestinationMappingSettings> {
        match target {
            OutputTarget::Wired => Some(self.wired_mapping),
            OutputTarget::Ble(host_id) => self
                .bridge
                .state()
                .hosts
                .host(host_id)
                .map(|host| host.mapping),
        }
    }
}

impl DefaultBridgeRuntime {
    pub fn handle_default_input(
        &mut self,
        input: RuntimeInput<'_>,
        commands: &mut RuntimeCommandVec,
    ) -> Result<(), RuntimeError> {
        self.handle_input::<
            RUNTIME_COMMAND_CAPACITY,
            RUNTIME_BRIDGE_ACTION_CAPACITY,
            RUNTIME_BLE_EVENT_CAPACITY,
        >(input, commands)
    }
}

impl<const HOSTS: usize, const USB_INTERFACES: usize> Default
    for BridgeRuntime<HOSTS, USB_INTERFACES>
{
    fn default() -> Self {
        Self::new(0)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct UsbHidInterfaceRuntimeState {
    pub interface_id: InterfaceId,
    pub device_id: DeviceId,
    pub led_output: Option<KeyboardLedOutputReport>,
    pub vendor_id: u16,
    pub product_id: u16,
    pub name: FixedName,
    pub flags: u8,
    pub input_profile_id: Option<InputProfileId>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StatusSnapshot {
    pub sequence: u64,
    pub active_host: Option<HostId>,
    pub connected_hosts: u8,
    pub pairing_host: Option<HostId>,
    pub usb_interface_count: u8,
    pub quiescing: bool,
    pub bridge_stats: crate::bridge::BridgeStats,
    pub runtime_counters: RuntimeCounters,
}

impl StatusSnapshot {
    pub const fn empty() -> Self {
        Self {
            sequence: 0,
            active_host: None,
            connected_hosts: 0,
            pairing_host: None,
            usb_interface_count: 0,
            quiescing: false,
            bridge_stats: crate::bridge::BridgeStats::new(),
            runtime_counters: RuntimeCounters::new(),
        }
    }

    pub const fn bridge_status(self) -> BridgeStatus {
        BridgeStatus {
            active_target: self.active_host,
            pairable_host: self.pairing_host,
        }
    }

    pub fn for_each_connected_host(self, mut visit: impl FnMut(HostId)) {
        for slot in 0..RUNTIME_HOSTS_MAX {
            if self.connected_hosts & (1 << slot) != 0 {
                visit(HostId((slot + 1) as u8));
            }
        }
    }
}

pub const PAIRING_MODE_TIMEOUT_MS: u64 = 60_000;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PairingModeState {
    pub host_id: HostId,
    pub deadline_ms: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct PendingTargetSwitch {
    target: HostId,
    deadline_ms: u64,
}

pub type DefaultRuntimeCommandQueues = RuntimeCommandQueues<
    RUNTIME_BLE_COMMAND_QUEUE_CAPACITY,
    RUNTIME_USB_COMMAND_QUEUE_CAPACITY,
    RUNTIME_STORAGE_COMMAND_QUEUE_CAPACITY,
    RUNTIME_STATUS_COMMAND_QUEUE_CAPACITY,
>;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RuntimeError {
    InputProfileCapacity,
    Bridge(BridgeError),
    Storage(StorageError),
    UsbLed(KeyboardLedOutputError),
    BleHostAdapter(BleHostAdapterError),
    UsbHidInterfaceCapacity,
    UsbHidInterfaceNotRegistered { interface_id: InterfaceId },
    CommandCapacity,
    StorageUnavailable,
    MirrorCandidateUnavailable,
}

impl From<BridgeError> for RuntimeError {
    fn from(error: BridgeError) -> Self {
        Self::Bridge(error)
    }
}

impl From<StorageError> for RuntimeError {
    fn from(error: StorageError) -> Self {
        Self::Storage(error)
    }
}

impl From<KeyboardLedOutputError> for RuntimeError {
    fn from(error: KeyboardLedOutputError) -> Self {
        Self::UsbLed(error)
    }
}

impl From<BleHostAdapterError> for RuntimeError {
    fn from(error: BleHostAdapterError) -> Self {
        Self::BleHostAdapter(error)
    }
}

fn push_command<const COMMANDS: usize>(
    commands: &mut heapless::Vec<RuntimeCommand, COMMANDS>,
    command: RuntimeCommand,
) -> Result<(), RuntimeError> {
    commands
        .push(command)
        .map_err(|_| RuntimeError::CommandCapacity)
}

const fn storage_persist_priority_for_event(event: &BridgeEvent) -> Option<StoragePersistPriority> {
    match event {
        BridgeEvent::HostSecurityChanged { .. }
        | BridgeEvent::ClearHost { .. }
        | BridgeEvent::SetHostName { .. } => Some(StoragePersistPriority::Critical),
        BridgeEvent::CccdChanged { .. } => Some(StoragePersistPriority::Normal),
        BridgeEvent::HostDisconnected { .. } | BridgeEvent::SwitchTarget { .. } => {
            Some(StoragePersistPriority::Lazy)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests;
