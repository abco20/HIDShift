use crate::ble::{BleHostAdapterError, BleHostAdapterEvent};
use crate::bridge::{Bridge, BridgeError, BridgeEvent, BridgeStatus, ControlDemand};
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
    MirrorCandidateId, MirrorStableId, OutputTarget, OutputTargetAvailability,
};
use crate::runtime::message::RealtimeInput;
use crate::settings::GlobalSettings;
use crate::storage::{FixedName, STORED_HOSTS_MAX, StorageError, StorageHealth, StorageState};
use crate::target_control::ButtonIntent;
use crate::usb_hid::output::{KeyboardLedOutputError, KeyboardLedOutputReport};
use crate::usb_hid::power::UsbHostPowerPolicy;
use core::sync::atomic::{AtomicBool, Ordering};

pub mod bootstrap;
mod bridge_events;
mod command;
mod control;
pub mod diagnostics;
pub mod driver;
mod management_handler;
mod mirror;
use mirror::MirrorRuntimeState;
pub mod message;
pub mod owner;
mod persistence;
mod queues;
mod usb;

pub use command::DeviceTaskCommand;
pub use command::{
    BleCommandLane, BleTaskCommand, CommandClass, ManagementTaskResponse, RuntimeCommand,
    RuntimeEffect, StatusTaskCommand, StorageTaskCommand, UsbHostTaskCommand,
};
use diagnostics::RuntimeDiagnosticsState;
pub use diagnostics::{RuntimeCounters, RuntimeDiagnosticsEvent, RuntimeTransportMetrics};
pub use queues::{RuntimeCommandQueues, RuntimeDispatchError};
pub use usb::UsbHidInterfaceRuntimeState;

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

    fn input_profile_for_device(&self, device_id: DeviceId) -> Option<InputProfileId> {
        self.usb_interfaces
            .iter()
            .flatten()
            .find(|interface| interface.device_id == device_id)
            .and_then(|interface| interface.input_profile_id)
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

#[cfg(test)]
mod tests;
