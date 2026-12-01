use crate::ble::{BleHostAdapterError, BleHostAdapterEvent, bridge_events_from_ble_host_event};
use crate::bridge::{Bridge, BridgeAction, BridgeError, BridgeEvent, BridgeStatus};
use crate::ids::{DeviceId, HostId, InterfaceId};
use crate::input_profile::{InputIdentity, InputProfileId, InputProfileRegistry};
#[cfg(feature = "dual-s3-wired")]
use crate::interchip::{
    ActivateProfile, MirrorControlRequest, MirrorControlResponse, ProfileResult,
    ProfileResultStatus, RawEndpointReport,
};
use crate::key_mapping::DestinationMappingSettings;
use crate::management::{
    ManagementDestination, ManagementDiagnostics, ManagementHistoryEvent, ManagementRequest,
};
#[cfg(feature = "dual-s3-wired")]
use crate::mirror::{MirrorCandidateMetadata, MirrorCandidateRegistry};
use crate::output_target::OutputTarget;
#[cfg(feature = "dual-s3-wired")]
use crate::output_target::{MirrorCandidateId, MirrorStableId, OutputTargetAvailability};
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
pub mod diagnostics;
pub mod driver;
mod management_handler;
pub mod message;
pub mod owner;
mod queues;

#[cfg(feature = "dual-s3-wired")]
pub use command::DeviceTaskCommand;
pub use command::{
    BleCommandLane, BleTaskCommand, CommandClass, ManagementTaskResponse, RuntimeCommand,
    RuntimeEffect, StatusTaskCommand, StorageTaskCommand, UsbHostTaskCommand,
};
use diagnostics::saturating_depth;
pub use diagnostics::{RuntimeCounters, RuntimeDiagnosticsEvent, RuntimeTransportMetrics};
pub use queues::{RuntimeCommandQueues, RuntimeDispatchError};

pub const RUNTIME_HOSTS_MAX: usize = STORED_HOSTS_MAX;
pub const RUNTIME_USB_INTERFACES_MAX: usize = 8;
pub const RUNTIME_HISTORY_CAPACITY: usize = 16;
#[cfg(feature = "dual-s3-wired")]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WiredStandardReport {
    pub report: crate::reports::StandardHidReport,
    pub reason: crate::bridge::NotifyReason,
}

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
#[cfg(feature = "dual-s3-wired")]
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
    #[cfg(feature = "dual-s3-wired")]
    DeviceCommandRequested(DeviceTaskCommand),
    #[cfg(feature = "dual-s3-wired")]
    DeviceProfileResult(ProfileResult),
    #[cfg(feature = "dual-s3-wired")]
    MirrorEndpointOut(RawEndpointReport),
    #[cfg(feature = "dual-s3-wired")]
    UsbEndpointIn {
        device_id: DeviceId,
        report: RawEndpointReport,
        standard: Option<crate::input::InputFrame>,
    },
    #[cfg(feature = "dual-s3-wired")]
    MirrorControlRequest(MirrorControlRequest),
    #[cfg(feature = "dual-s3-wired")]
    MirrorControlCompleted(MirrorControlResponse),
    #[cfg(all(feature = "dual-s3-wired", feature = "hardware-e2e"))]
    SyntheticMirrorControlResponse(MirrorControlResponse),
    #[cfg(feature = "dual-s3-wired")]
    DeviceUsbState(crate::interchip::UsbState),
    #[cfg(feature = "dual-s3-wired")]
    MirrorCandidateRegistered {
        candidate: MirrorCandidateId,
        stable_id: MirrorStableId,
        profile_hash: Option<u32>,
        synthetic: bool,
        source_device: Option<DeviceId>,
    },
    #[cfg(feature = "dual-s3-wired")]
    MirrorSourceDisconnected {
        device_id: DeviceId,
    },
    RestoreStorage(&'a StorageState),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BridgeRuntime<const HOSTS: usize, const USB_INTERFACES: usize> {
    bridge: Bridge<HOSTS>,
    usb_interfaces: [Option<UsbHidInterfaceRuntimeState>; USB_INTERFACES],
    storage_generation: u32,
    pairing_mode: Option<PairingModeState>,
    global_settings: GlobalSettings,
    input_profiles: InputProfileRegistry,
    wired_mapping: DestinationMappingSettings,
    mapping_keyboard_suppressed_devices: [Option<DeviceId>; USB_INTERFACES],
    mapping_consumer_suppressed_devices: [Option<DeviceId>; USB_INTERFACES],
    now_ms: u64,
    diagnostics: ManagementDiagnostics,
    history: heapless::Deque<ManagementHistoryEvent, RUNTIME_HISTORY_CAPACITY>,
    next_history_sequence: u16,
    host_last_connected_seconds: [u32; HOSTS],
    host_last_disconnected_seconds: [u32; HOSTS],
    host_last_disconnect_reason: [u8; HOSTS],
    pending_target_switch: Option<PendingTargetSwitch>,
    status_sequence: u64,
    counters: RuntimeCounters,
    storage_health: StorageHealth,
    usb_host_power: UsbHostPowerPolicy,
    #[cfg(feature = "dual-s3-wired")]
    last_profile_result: Option<ProfileResult>,
    #[cfg(feature = "dual-s3-wired")]
    mirror_candidates: MirrorCandidateRegistry<4>,
    #[cfg(feature = "dual-s3-wired")]
    pending_mirror_candidate: Option<(
        MirrorCandidateId,
        MirrorStableId,
        u32,
        bool,
        Option<DeviceId>,
    )>,
    #[cfg(feature = "dual-s3-wired")]
    last_mirror_endpoint_out: Option<RawEndpointReport>,
    #[cfg(feature = "dual-s3-wired")]
    last_mirror_control_request: Option<MirrorControlRequest>,
    #[cfg(feature = "dual-s3-wired")]
    presentation_transition_pending: bool,
    #[cfg(feature = "dual-s3-wired")]
    transition_mirror_target: Option<MirrorCandidateId>,
    #[cfg(feature = "dual-s3-wired")]
    active_mirror_target: Option<MirrorCandidateId>,
    #[cfg(all(feature = "dual-s3-wired", feature = "hardware-e2e"))]
    synthetic_control_response: Option<MirrorControlResponse>,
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
            mapping_keyboard_suppressed_devices: [None; USB_INTERFACES],
            mapping_consumer_suppressed_devices: [None; USB_INTERFACES],
            now_ms: 0,
            diagnostics: ManagementDiagnostics {
                uptime_seconds: 0,
                reset_reason: 0,
                brownout_count: 0,
                ble_disconnect_count: 0,
                ble_notify_failure_count: 0,
                usb_error_count: 0,
                flash_write_count: 0,
                flash_failure_count: 0,
            },
            history: heapless::Deque::new(),
            next_history_sequence: 0,
            host_last_connected_seconds: [0; HOSTS],
            host_last_disconnected_seconds: [0; HOSTS],
            host_last_disconnect_reason: [0; HOSTS],
            pending_target_switch: None,
            status_sequence: 0,
            counters: RuntimeCounters::new(),
            storage_health: StorageHealth::Persistent,
            usb_host_power: UsbHostPowerPolicy::new(),
            #[cfg(feature = "dual-s3-wired")]
            last_profile_result: None,
            #[cfg(feature = "dual-s3-wired")]
            mirror_candidates: MirrorCandidateRegistry::new(),
            #[cfg(feature = "dual-s3-wired")]
            pending_mirror_candidate: None,
            #[cfg(feature = "dual-s3-wired")]
            last_mirror_endpoint_out: None,
            #[cfg(feature = "dual-s3-wired")]
            last_mirror_control_request: None,
            #[cfg(feature = "dual-s3-wired")]
            presentation_transition_pending: false,
            #[cfg(feature = "dual-s3-wired")]
            transition_mirror_target: None,
            #[cfg(feature = "dual-s3-wired")]
            active_mirror_target: None,
            #[cfg(all(feature = "dual-s3-wired", feature = "hardware-e2e"))]
            synthetic_control_response: None,
        }
    }

    pub const fn bridge(&self) -> &Bridge<HOSTS> {
        &self.bridge
    }

    #[cfg(feature = "dual-s3-wired")]
    pub const fn last_profile_result(&self) -> Option<ProfileResult> {
        self.last_profile_result
    }

    #[cfg(feature = "dual-s3-wired")]
    pub const fn last_mirror_endpoint_out(&self) -> Option<RawEndpointReport> {
        self.last_mirror_endpoint_out
    }

    #[cfg(feature = "dual-s3-wired")]
    pub const fn last_mirror_control_request(&self) -> Option<MirrorControlRequest> {
        self.last_mirror_control_request
    }

    #[cfg(feature = "dual-s3-wired")]
    fn mirror_profile_hash(&self, candidate: MirrorCandidateId) -> Option<u32> {
        self.mirror_candidates
            .get(candidate)
            .map(|metadata| metadata.profile_hash)
    }

    #[cfg(feature = "dual-s3-wired")]
    fn mirror_stable_id(&self, candidate: MirrorCandidateId) -> Option<MirrorStableId> {
        self.mirror_candidates
            .get(candidate)
            .map(|metadata| metadata.stable_id)
    }

    #[cfg(feature = "dual-s3-wired")]
    fn selected_mirror_candidate(&self) -> Option<MirrorCandidateId> {
        let selected = self.bridge.state().mirror_target?;
        self.mirror_candidates.resolve(selected.0).ok().flatten()
    }

    #[cfg(feature = "dual-s3-wired")]
    fn physical_usb_device_count(&self) -> usize {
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

    #[cfg(feature = "dual-s3-wired")]
    fn effective_mirror_candidate(&self) -> Option<MirrorCandidateId> {
        let candidate = self.selected_mirror_candidate()?;
        let physical_source = self
            .mirror_candidates
            .get(candidate)
            .is_some_and(|metadata| metadata.source_device.is_some());
        (!physical_source || self.physical_usb_device_count() <= 1).then_some(candidate)
    }

    #[cfg(feature = "dual-s3-wired")]
    fn reconcile_wired_presentation<const COMMANDS: usize>(
        &mut self,
        commands: &mut heapless::Vec<RuntimeCommand, COMMANDS>,
    ) -> Result<(), RuntimeError> {
        if self.bridge.state().output_target.selected != OutputTarget::Wired {
            return Ok(());
        }
        let desired = self.effective_mirror_candidate();
        let current = if self.presentation_transition_pending {
            self.transition_mirror_target
        } else {
            self.active_mirror_target
        };
        if current != desired {
            self.begin_presentation_transition(desired, commands)?;
        }
        Ok(())
    }

    #[cfg(feature = "dual-s3-wired")]
    fn active_physical_mirror_source(&self) -> Option<DeviceId> {
        if self.presentation_transition_pending
            || self.bridge.state().output_target.active != Some(OutputTarget::Wired)
        {
            return None;
        }
        let candidate = self.active_mirror_target?;
        self.mirror_candidates
            .get(candidate)
            .and_then(|metadata| metadata.source_device)
    }

    #[cfg(all(feature = "dual-s3-wired", feature = "hardware-e2e"))]
    fn active_synthetic_mirror(&self) -> bool {
        if self.presentation_transition_pending
            || self.bridge.state().output_target.active != Some(OutputTarget::Wired)
        {
            return false;
        }
        self.active_mirror_target
            .and_then(|candidate| self.mirror_candidates.get(candidate))
            .is_some_and(|metadata| metadata.synthetic)
    }

    #[cfg(feature = "dual-s3-wired")]
    fn begin_presentation_transition<const COMMANDS: usize>(
        &mut self,
        target: Option<MirrorCandidateId>,
        commands: &mut heapless::Vec<RuntimeCommand, COMMANDS>,
    ) -> Result<(), RuntimeError> {
        let operation_id = self.bridge.begin_wired_presentation_transition()?;
        self.presentation_transition_pending = true;
        self.transition_mirror_target = target;
        push_command(
            commands,
            RuntimeCommand::DeviceCommand(DeviceTaskCommand::ReleaseAll),
        )?;
        let command = match target {
            Some(candidate) => {
                let profile_hash = self
                    .mirror_profile_hash(candidate)
                    .ok_or(RuntimeError::MirrorCandidateUnavailable)?;
                DeviceTaskCommand::ActivateMirror(ActivateProfile {
                    operation_id,
                    profile_hash,
                })
            }
            None => DeviceTaskCommand::ActivateFallback { operation_id },
        };
        push_command(commands, RuntimeCommand::DeviceCommand(command))
    }

    #[cfg(feature = "dual-s3-wired")]
    fn activate_selected_mirror_candidate<const COMMANDS: usize>(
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
        self.counters
    }

    pub const fn storage_health(&self) -> StorageHealth {
        self.storage_health
    }

    pub fn observe_transport_metrics(&mut self, metrics: RuntimeTransportMetrics) {
        self.counters.runtime_input_queue_high_watermark = self
            .counters
            .runtime_input_queue_high_watermark
            .max(saturating_depth(metrics.runtime_input_depth));
        self.counters.ble_control_queue_high_watermark = self
            .counters
            .ble_control_queue_high_watermark
            .max(saturating_depth(metrics.ble_control_depth));
        self.counters.ble_notify_queue_high_watermark = self
            .counters
            .ble_notify_queue_high_watermark
            .max(saturating_depth(metrics.ble_notify_depth));
        self.counters.usb_command_queue_high_watermark = self
            .counters
            .usb_command_queue_high_watermark
            .max(saturating_depth(metrics.usb_depth));
        self.counters.storage_queue_high_watermark = self
            .counters
            .storage_queue_high_watermark
            .max(saturating_depth(metrics.storage_depth));
        self.counters.status_queue_high_watermark = self
            .counters
            .status_queue_high_watermark
            .max(saturating_depth(metrics.status_depth));
        self.counters.mouse_reports_coalesced = metrics.mouse.reports_coalesced;
        self.counters.mouse_movement_saturated = metrics.mouse.movement_saturated;
        self.counters.status_updates_dropped = metrics.status_updates_dropped;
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
        commands.clear();
        let mut actions = heapless::Vec::<BridgeAction, 1>::new();
        let mut restored = storage.clone();
        restored.last_active_host = if restored.global_settings.boot_target != 0 {
            let requested = HostId(restored.global_settings.boot_target);
            restored
                .hosts()
                .iter()
                .any(|host| host.host_id == requested)
                .then_some(requested)
        } else if restored.global_settings.restore_last_target {
            restored.last_active_host
        } else {
            None
        };
        self.bridge.restore_storage_state(&restored, &mut actions)?;
        self.storage_generation = storage.generation;
        self.global_settings = storage.global_settings;
        self.input_profiles = storage.input_profiles.clone();
        self.wired_mapping = storage.wired_mapping;
        self.mapping_keyboard_suppressed_devices = [None; USB_INTERFACES];
        self.mapping_consumer_suppressed_devices = [None; USB_INTERFACES];
        self.pairing_mode = None;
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
        let mut next = self.clone();
        let mut next_commands = heapless::Vec::new();
        next.handle_input_in_place::<COMMANDS, ACTIONS, EVENTS>(input, &mut next_commands)?;
        *self = next;
        *commands = next_commands;
        Ok(())
    }

    pub(crate) fn handle_input_in_place<
        const COMMANDS: usize,
        const ACTIONS: usize,
        const EVENTS: usize,
    >(
        &mut self,
        input: RuntimeInput<'_>,
        commands: &mut heapless::Vec<RuntimeCommand, COMMANDS>,
    ) -> Result<(), RuntimeError> {
        self.handle_input_core_in_place::<COMMANDS, ACTIONS, EVENTS>(input, commands)?;
        self.reconcile_usb_host_power(commands)
    }

    fn handle_input_core_in_place<
        const COMMANDS: usize,
        const ACTIONS: usize,
        const EVENTS: usize,
    >(
        &mut self,
        input: RuntimeInput<'_>,
        commands: &mut heapless::Vec<RuntimeCommand, COMMANDS>,
    ) -> Result<(), RuntimeError> {
        match input {
            RuntimeInput::BridgeEvent(mut event) => {
                let mut shortcut_triggered = false;
                if let BridgeEvent::InputFrame(frame) = &mut event {
                    shortcut_triggered = self.transform_input_frame(frame);
                }
                #[cfg(feature = "dual-s3-wired")]
                let event = match event {
                    BridgeEvent::WiredAvailabilityChanged {
                        availability: OutputTargetAvailability::Ready,
                    } if self.presentation_transition_pending => {
                        BridgeEvent::WiredAvailabilityChanged {
                            availability: OutputTargetAvailability::ConnectedNotReady,
                        }
                    }
                    event => event,
                };
                self.handle_bridge_event::<COMMANDS, ACTIONS>(event, commands)?;
                if shortcut_triggered {
                    self.handle_shortcut_target_switch::<COMMANDS, ACTIONS>(self.now_ms, commands)?;
                }
                Ok(())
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
                self.diagnostics.uptime_seconds =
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
                for interface in self.usb_interfaces.iter_mut().flatten() {
                    if interface.device_id == device_id {
                        interface.vendor_id = vendor_id;
                        interface.product_id = product_id;
                        interface.name = name;
                        interface.flags |= flags;
                        interface.input_profile_id = Some(profile_id);
                    }
                }
                if let Some(last) = self.history.back_mut()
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
            #[cfg(feature = "dual-s3-wired")]
            RuntimeInput::DeviceCommandRequested(command) => {
                commands.clear();
                push_command(commands, RuntimeCommand::DeviceCommand(command))
            }
            #[cfg(feature = "dual-s3-wired")]
            RuntimeInput::DeviceProfileResult(result) => {
                commands.clear();
                self.last_profile_result = Some(result);
                let mut accepted_candidate = None;
                let mut selected_candidate_replaced = false;
                if self
                    .pending_mirror_candidate
                    .is_some_and(|(_, _, profile_hash, _, _)| profile_hash == result.profile_hash)
                {
                    if matches!(
                        result.status,
                        ProfileResultStatus::Accepted | ProfileResultStatus::AlreadyStored
                    ) && let Some((candidate, stable_id, profile_hash, synthetic, source_device)) =
                        self.pending_mirror_candidate
                    {
                        selected_candidate_replaced = self.selected_mirror_candidate()
                            == Some(candidate)
                            && self.mirror_stable_id(candidate) != Some(stable_id);
                        let _ = self.mirror_candidates.register(MirrorCandidateMetadata {
                            candidate,
                            stable_id,
                            profile_hash,
                            synthetic,
                            source_device,
                        });
                        accepted_candidate = Some((candidate, profile_hash));
                    }
                    self.pending_mirror_candidate = None;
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
            #[cfg(feature = "dual-s3-wired")]
            RuntimeInput::MirrorEndpointOut(report) => {
                commands.clear();
                self.last_mirror_endpoint_out = Some(report);
                if let Some(device_id) = self.active_physical_mirror_source() {
                    push_command(
                        commands,
                        RuntimeCommand::UsbMirrorEndpointOut { device_id, report },
                    )?;
                }
                Ok(())
            }
            #[cfg(feature = "dual-s3-wired")]
            RuntimeInput::UsbEndpointIn {
                device_id,
                report,
                standard,
            } => {
                commands.clear();
                if self.active_physical_mirror_source() == Some(device_id) {
                    push_command(
                        commands,
                        RuntimeCommand::DeviceCommand(DeviceTaskCommand::RawEndpointIn(report)),
                    )
                } else if let Some(frame) = standard {
                    self.handle_input_core_in_place::<COMMANDS, ACTIONS, EVENTS>(
                        RuntimeInput::BridgeEvent(BridgeEvent::InputFrame(frame)),
                        commands,
                    )
                } else {
                    Ok(())
                }
            }
            #[cfg(feature = "dual-s3-wired")]
            RuntimeInput::MirrorControlRequest(request) => {
                commands.clear();
                self.last_mirror_control_request = Some(request);
                if let Some(device_id) = self.active_physical_mirror_source() {
                    push_command(
                        commands,
                        RuntimeCommand::UsbMirrorControlRequest { device_id, request },
                    )?;
                } else {
                    #[cfg(feature = "hardware-e2e")]
                    if self.active_synthetic_mirror()
                        && let Some(template) = self.synthetic_control_response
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
            #[cfg(feature = "dual-s3-wired")]
            RuntimeInput::MirrorControlCompleted(response) => {
                commands.clear();
                push_command(
                    commands,
                    RuntimeCommand::DeviceCommand(DeviceTaskCommand::ControlResponse(response)),
                )?;
                Ok(())
            }
            #[cfg(all(feature = "dual-s3-wired", feature = "hardware-e2e"))]
            RuntimeInput::SyntheticMirrorControlResponse(response) => {
                commands.clear();
                self.synthetic_control_response = Some(response);
                Ok(())
            }
            #[cfg(feature = "dual-s3-wired")]
            RuntimeInput::DeviceUsbState(state) => {
                commands.clear();
                let available = state.healthy && state.attached && state.configured;
                if !available {
                    self.active_mirror_target = None;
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
                let expected_target = if self.presentation_transition_pending {
                    self.transition_mirror_target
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
                    self.presentation_transition_pending = false;
                    self.transition_mirror_target = None;
                    self.active_mirror_target = (selected == OutputTarget::Wired)
                        .then_some(expected_target)
                        .flatten();
                    return self.handle_bridge_event_append::<COMMANDS, ACTIONS>(
                        BridgeEvent::WiredAvailabilityChanged {
                            availability: OutputTargetAvailability::Ready,
                        },
                        commands,
                    );
                }

                self.presentation_transition_pending = true;
                self.transition_mirror_target = expected_target;
                self.active_mirror_target = None;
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
            #[cfg(feature = "dual-s3-wired")]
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
                    if self.last_profile_result.is_some_and(|result| {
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
                        self.pending_mirror_candidate = None;
                        accepted_profile_hash = Some(profile_hash);
                    } else {
                        self.pending_mirror_candidate =
                            Some((candidate, stable_id, profile_hash, synthetic, source_device));
                    }
                } else {
                    let selected_candidate = self.selected_mirror_candidate();
                    let _ = self.mirror_candidates.clear(candidate);
                    self.pending_mirror_candidate = None;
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
            #[cfg(feature = "dual-s3-wired")]
            RuntimeInput::MirrorSourceDisconnected { device_id } => {
                commands.clear();
                self.mirror_candidates.clear_source(device_id);
                if self
                    .pending_mirror_candidate
                    .is_some_and(|(_, _, _, _, source)| source == Some(device_id))
                {
                    self.pending_mirror_candidate = None;
                }
                self.reconcile_wired_presentation(commands)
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

    #[cfg(feature = "dual-s3-wired")]
    pub fn wired_fast_input_ready(&self) -> bool {
        self.bridge.state().output_target.active == Some(OutputTarget::Wired)
            && self.active_mirror_target.is_none()
            && !self.presentation_transition_pending
            && self.pending_target_switch.is_none()
    }

    /// Apply a standard input to the authoritative runtime state and return
    /// the small Wired outbox. Shortcut edges, mapping suppression, and
    /// presentation transitions go through the normal runtime path.
    #[cfg(feature = "dual-s3-wired")]
    pub fn try_wired_fast_input(
        &mut self,
        frame: &crate::input::InputFrame,
    ) -> Result<Option<heapless::Vec<WiredStandardReport, 3>>, RuntimeError> {
        let crate::input::InputFrame::Standard(frame) = frame else {
            return Ok(None);
        };
        if !self.wired_fast_input_ready() {
            return Ok(None);
        }
        if (frame.keyboard.is_some()
            && contains_device(&self.mapping_keyboard_suppressed_devices, frame.device_id))
            || (frame.consumer.is_some()
                && contains_device(&self.mapping_consumer_suppressed_devices, frame.device_id))
        {
            return Ok(None);
        }
        let mut next_profile = self
            .input_profile_for_device(frame.device_id)
            .and_then(|id| self.input_profiles.get(id))
            .cloned();
        if next_profile
            .as_ref()
            .is_some_and(|profile| profile.target_switch_shortcut_would_trigger(frame))
        {
            return Ok(None);
        }

        let mut frame = frame.clone();
        if let Some(profile) = next_profile.as_mut() {
            profile.apply_input(&mut frame, &self.wired_mapping);
        }
        let mut actions = heapless::Vec::<BridgeAction, 3>::new();
        self.bridge
            .handle_standard_input_frame(frame, &mut actions)?;
        // Input aggregation is transactional. Commit its profile remainders
        // and shortcut latch only after it accepts this frame.
        if let Some(profile) = next_profile
            && let Some(current) = self.input_profiles.get_mut(profile.id)
        {
            *current = profile;
        }
        let mut reports = heapless::Vec::new();
        for action in actions {
            let BridgeAction::Notify {
                target: OutputTarget::Wired,
                report,
                reason,
            } = action
            else {
                return Err(RuntimeError::UnexpectedRealtimeAction);
            };
            reports
                .push(WiredStandardReport { report, reason })
                .map_err(|_| RuntimeError::CommandCapacity)?;
        }
        Ok(Some(reports))
    }

    #[cfg(not(feature = "dual-s3-wired"))]
    pub(crate) fn handle_realtime_input_frame_in_place<const BLE: usize>(
        &mut self,
        mut frame: crate::input::InputFrame,
        ble: &mut heapless::Vec<BleTaskCommand, BLE>,
    ) -> Result<(), RuntimeError> {
        self.transform_input_frame(&mut frame);
        let maximum_notifications = match &frame {
            crate::input::InputFrame::Standard(frame) => {
                usize::from(frame.keyboard.is_some())
                    + usize::from(frame.mouse.is_some())
                    + usize::from(frame.consumer.is_some())
            }
            crate::input::InputFrame::Vendor(_) => 0,
        };
        if BLE.saturating_sub(ble.len()) < maximum_notifications {
            return Err(RuntimeError::CommandCapacity);
        }

        // One input frame can emit at most keyboard, mouse and consumer
        // notifications. Route those typed actions directly so the hot path
        // avoids building a general runtime command batch.
        let mut actions = heapless::Vec::<BridgeAction, 3>::new();
        self.bridge
            .handle_event_in_place(BridgeEvent::InputFrame(frame), &mut actions)?;
        for action in actions {
            let BridgeAction::Notify {
                target: OutputTarget::Ble(host_id),
                report,
                reason,
            } = action
            else {
                return Err(RuntimeError::UnexpectedRealtimeAction);
            };
            ble.push(BleTaskCommand::Notify {
                host_id,
                report: report.into(),
                reason,
            })
            .map_err(|_| RuntimeError::CommandCapacity)?;
        }
        Ok(())
    }

    #[cfg(feature = "dual-s3-wired")]
    pub(crate) fn handle_realtime_input_frame_in_place<const BLE: usize, const DEVICE: usize>(
        &mut self,
        mut frame: crate::input::InputFrame,
        ble: &mut heapless::Vec<BleTaskCommand, BLE>,
        device: &mut heapless::Vec<DeviceTaskCommand, DEVICE>,
    ) -> Result<(), RuntimeError> {
        self.transform_input_frame(&mut frame);
        if (self.presentation_transition_pending
            && self.bridge.state().output_target.selected == OutputTarget::Wired)
            || (self.bridge.state().output_target.active == Some(OutputTarget::Wired)
                && self.active_mirror_target.is_some())
        {
            self.counters.mirror_non_target_input_dropped = self
                .counters
                .mirror_non_target_input_dropped
                .saturating_add(1);
            return Ok(());
        }
        let maximum_reports = match &frame {
            crate::input::InputFrame::Standard(frame) => {
                usize::from(frame.keyboard.is_some())
                    + usize::from(frame.mouse.is_some())
                    + usize::from(frame.consumer.is_some())
            }
            crate::input::InputFrame::Vendor(_) => 0,
        };
        match self.bridge.state().output_target.active {
            Some(OutputTarget::Ble(_)) if BLE.saturating_sub(ble.len()) < maximum_reports => {
                return Err(RuntimeError::CommandCapacity);
            }
            Some(OutputTarget::Wired) if DEVICE.saturating_sub(device.len()) < maximum_reports => {
                return Err(RuntimeError::CommandCapacity);
            }
            _ => {}
        }

        let mut actions = heapless::Vec::<BridgeAction, 3>::new();
        self.bridge
            .handle_event_in_place(BridgeEvent::InputFrame(frame), &mut actions)?;

        let ble_required = actions
            .iter()
            .filter(|action| {
                matches!(
                    action,
                    BridgeAction::Notify {
                        target: OutputTarget::Ble(_),
                        ..
                    }
                )
            })
            .count();
        let device_required = actions
            .iter()
            .filter(|action| {
                matches!(
                    action,
                    BridgeAction::Notify {
                        target: OutputTarget::Wired,
                        ..
                    }
                )
            })
            .count();
        if BLE.saturating_sub(ble.len()) < ble_required
            || DEVICE.saturating_sub(device.len()) < device_required
        {
            return Err(RuntimeError::CommandCapacity);
        }

        for action in actions {
            let BridgeAction::Notify {
                target,
                report,
                reason,
            } = action
            else {
                return Err(RuntimeError::UnexpectedRealtimeAction);
            };
            match target {
                OutputTarget::Ble(host_id) => {
                    ble.push(BleTaskCommand::Notify {
                        host_id,
                        report: report.into(),
                        reason,
                    })
                    .map_err(|_| RuntimeError::CommandCapacity)?;
                }
                OutputTarget::Wired => device
                    .push(DeviceTaskCommand::StandardReport { report, reason })
                    .map_err(|_| RuntimeError::CommandCapacity)?,
            }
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
        #[cfg(feature = "dual-s3-wired")]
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
            remove_device(&mut self.mapping_keyboard_suppressed_devices, device_id);
            remove_device(&mut self.mapping_consumer_suppressed_devices, device_id);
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
            #[cfg(feature = "dual-s3-wired")]
            {
                self.mirror_candidates.clear_source(device_id);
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
        commands.clear();
        self.handle_bridge_event_append::<COMMANDS, ACTIONS>(event, commands)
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

    fn handle_button_intent<const COMMANDS: usize, const ACTIONS: usize>(
        &mut self,
        intent: ButtonIntent,
        now_ms: u64,
        commands: &mut heapless::Vec<RuntimeCommand, COMMANDS>,
    ) -> Result<(), RuntimeError> {
        let configured_action = match intent {
            ButtonIntent::NextConnectedTarget => self.global_settings.button_short_action,
            ButtonIntent::EnterPairingMode => self.global_settings.button_long_action,
            ButtonIntent::ClearActiveHostBond => self.global_settings.button_very_long_action,
        };
        let intent = match configured_action {
            0 => {
                commands.clear();
                return Ok(());
            }
            1 => ButtonIntent::NextConnectedTarget,
            2 => ButtonIntent::EnterPairingMode,
            3 => ButtonIntent::ClearActiveHostBond,
            _ => {
                commands.clear();
                return Ok(());
            }
        };
        match intent {
            ButtonIntent::NextConnectedTarget => {
                #[cfg(feature = "dual-s3-wired")]
                {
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
                #[cfg(not(feature = "dual-s3-wired"))]
                let Some(target) = self.bridge.state().hosts.next_connected_target() else {
                    commands.clear();
                    return Ok(());
                };
                #[cfg(not(feature = "dual-s3-wired"))]
                self.request_target_switch::<COMMANDS, ACTIONS>(target, now_ms, commands)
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
        now_ms: u64,
        commands: &mut heapless::Vec<RuntimeCommand, COMMANDS>,
    ) -> Result<(), RuntimeError> {
        #[cfg(feature = "dual-s3-wired")]
        {
            let _ = now_ms;
            let Some(target) = self.bridge.next_ready_output_target() else {
                return Ok(());
            };
            self.pending_target_switch = None;
            self.handle_bridge_event_append::<COMMANDS, ACTIONS>(
                BridgeEvent::SelectOutputTarget { target },
                commands,
            )
        }
        #[cfg(not(feature = "dual-s3-wired"))]
        {
            let Some(target) = self.bridge.state().hosts.next_connected_target() else {
                return Ok(());
            };
            self.request_target_switch::<COMMANDS, ACTIONS>(target, now_ms, commands)
        }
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

    #[cfg(not(feature = "dual-s3-wired"))]
    fn request_target_switch<const COMMANDS: usize, const ACTIONS: usize>(
        &mut self,
        target: HostId,
        now_ms: u64,
        commands: &mut heapless::Vec<RuntimeCommand, COMMANDS>,
    ) -> Result<(), RuntimeError> {
        commands.clear();
        self.request_target_switch_append::<COMMANDS, ACTIONS>(target, now_ms, commands)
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
        self.observe_bridge_event(&event);
        let persist_priority = storage_persist_priority_for_event(&event);
        let mut actions = heapless::Vec::<BridgeAction, ACTIONS>::new();
        self.bridge.handle_event_in_place(event, &mut actions)?;

        for action in actions {
            self.dispatch_bridge_action(action, persist_priority, commands)?;
        }

        Ok(())
    }

    fn observe_bridge_event(&mut self, event: &BridgeEvent) {
        match event {
            BridgeEvent::HostConnected { host_id } => {
                if let Some(value) = host_id
                    .0
                    .checked_sub(1)
                    .and_then(|index| self.host_last_connected_seconds.get_mut(index as usize))
                {
                    *value = self.now_ms.saturating_div(1000).min(u32::MAX as u64) as u32;
                }
                self.record_history(1, host_id.0, 0, 0, 0)
            }
            BridgeEvent::HostDisconnected { host_id } => {
                if let Some(value) = host_id
                    .0
                    .checked_sub(1)
                    .and_then(|index| self.host_last_disconnected_seconds.get_mut(index as usize))
                {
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

    fn record_history(
        &mut self,
        kind: u8,
        subject: u8,
        detail: u8,
        vendor_id: u16,
        product_id: u16,
    ) {
        if self.history.is_full() {
            let _ = self.history.pop_front();
        }
        let event = ManagementHistoryEvent {
            kind,
            sequence: self.next_history_sequence,
            timestamp_seconds: self.now_ms.saturating_div(1000).min(u32::MAX as u64) as u32,
            subject,
            detail,
            vendor_id,
            product_id,
        };
        self.next_history_sequence = self.next_history_sequence.wrapping_add(1);
        let _ = self.history.push_back(event);
    }

    fn apply_diagnostics_event(&mut self, event: RuntimeDiagnosticsEvent) {
        match event {
            RuntimeDiagnosticsEvent::ResetReason(reason) => self.diagnostics.reset_reason = reason,
            RuntimeDiagnosticsEvent::Brownout => {
                self.diagnostics.brownout_count = self.diagnostics.brownout_count.saturating_add(1)
            }
            RuntimeDiagnosticsEvent::BleDisconnected { host_id, reason } => {
                self.diagnostics.ble_disconnect_count =
                    self.diagnostics.ble_disconnect_count.saturating_add(1);
                if let Some(last) = self.history.back_mut()
                    && last.kind == 2
                    && last.subject == host_id.0
                {
                    last.detail = reason;
                } else {
                    self.record_history(2, host_id.0, reason, 0, 0);
                }
                if let Some(value) = host_id
                    .0
                    .checked_sub(1)
                    .and_then(|index| self.host_last_disconnect_reason.get_mut(index as usize))
                {
                    *value = reason;
                }
            }
            RuntimeDiagnosticsEvent::BleNotifyFailed => {
                self.diagnostics.ble_notify_failure_count =
                    self.diagnostics.ble_notify_failure_count.saturating_add(1);
                self.counters.ble_notify_dropped =
                    self.counters.ble_notify_dropped.saturating_add(1);
            }
            RuntimeDiagnosticsEvent::BleNotifyTimedOut { critical_release } => {
                self.diagnostics.ble_notify_failure_count =
                    self.diagnostics.ble_notify_failure_count.saturating_add(1);
                self.counters.ble_notify_timeouts =
                    self.counters.ble_notify_timeouts.saturating_add(1);
                if critical_release {
                    self.counters.critical_release_failures =
                        self.counters.critical_release_failures.saturating_add(1);
                }
            }
            RuntimeDiagnosticsEvent::BleManagementNotifyTimedOut => {
                self.diagnostics.ble_notify_failure_count =
                    self.diagnostics.ble_notify_failure_count.saturating_add(1);
                self.counters.ble_notify_timeouts =
                    self.counters.ble_notify_timeouts.saturating_add(1);
            }
            RuntimeDiagnosticsEvent::UsbLedWriteTimedOut => {
                self.counters.usb_led_write_timeouts =
                    self.counters.usb_led_write_timeouts.saturating_add(1);
            }
            RuntimeDiagnosticsEvent::UsbError => {
                self.diagnostics.usb_error_count =
                    self.diagnostics.usb_error_count.saturating_add(1)
            }
            RuntimeDiagnosticsEvent::FlashWrite { success: true } => {
                self.diagnostics.flash_write_count =
                    self.diagnostics.flash_write_count.saturating_add(1)
            }
            RuntimeDiagnosticsEvent::FlashWrite { success: false } => {
                self.diagnostics.flash_failure_count =
                    self.diagnostics.flash_failure_count.saturating_add(1)
            }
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
                    #[cfg(feature = "dual-s3-wired")]
                    {
                        if self.presentation_transition_pending {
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
                    #[cfg(not(feature = "dual-s3-wired"))]
                    {
                        let _ = (report, reason);
                        Err(RuntimeError::WiredFeatureDisabled)
                    }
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
            #[cfg(feature = "dual-s3-wired")]
            BridgeAction::ActivateWired { operation_id } => {
                let target = self.effective_mirror_candidate();
                let mirror = target.and_then(|candidate| self.mirror_profile_hash(candidate));
                self.presentation_transition_pending = true;
                self.transition_mirror_target = target;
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
            #[cfg(feature = "dual-s3-wired")]
            BridgeAction::EnsureFallback { operation_id } => {
                self.presentation_transition_pending = true;
                self.transition_mirror_target = None;
                self.active_mirror_target = None;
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

    fn next_status_snapshot(&mut self, status: BridgeStatus) -> StatusSnapshot {
        self.status_sequence = self.status_sequence.wrapping_add(1);
        let mut connected_hosts = 0u8;
        for host in self.bridge.state().hosts.hosts().iter().flatten() {
            if host.connected && (1..=8).contains(&host.host_id.0) {
                connected_hosts |= 1 << (host.host_id.0 - 1);
            }
        }
        StatusSnapshot {
            sequence: self.status_sequence,
            active_host: status.active_target,
            connected_hosts,
            pairing_host: status.pairable_host,
            usb_interface_count: self.usb_interfaces.iter().flatten().count() as u8,
            quiescing: false,
            bridge_stats: self.bridge.state().stats,
            runtime_counters: self.counters,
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
        if let Some(profile) = self.input_profiles.get_mut(profile_id) {
            profile.reset_transform_state();
        }
        let mut devices = heapless::Vec::<DeviceId, USB_INTERFACES>::new();
        for interface in self.usb_interfaces.iter().flatten() {
            if interface.input_profile_id == Some(profile_id)
                && !devices.contains(&interface.device_id)
            {
                let _ = devices.push(interface.device_id);
            }
        }
        for device_id in devices {
            self.handle_bridge_event_append::<COMMANDS, ACTIONS>(
                BridgeEvent::ResetInputDevice { device_id },
                commands,
            )?;
        }
        Ok(())
    }

    fn reset_all_input_devices<const COMMANDS: usize, const ACTIONS: usize>(
        &mut self,
        commands: &mut heapless::Vec<RuntimeCommand, COMMANDS>,
    ) -> Result<(), RuntimeError> {
        for value in 1..=crate::input_profile::INPUT_PROFILE_CAPACITY as u8 {
            if let Some(id) = InputProfileId::new(value)
                && let Some(profile) = self.input_profiles.get_mut(id)
            {
                profile.reset_transform_state();
            }
        }
        let mut devices = heapless::Vec::<DeviceId, USB_INTERFACES>::new();
        for interface in self.usb_interfaces.iter().flatten() {
            if !devices.contains(&interface.device_id) {
                let _ = devices.push(interface.device_id);
            }
        }
        for device_id in devices {
            self.handle_bridge_event_append::<COMMANDS, ACTIONS>(
                BridgeEvent::ResetInputDevice { device_id },
                commands,
            )?;
        }
        Ok(())
    }

    fn suppress_mapping_for_connected_inputs(&mut self) {
        self.mapping_keyboard_suppressed_devices = [None; USB_INTERFACES];
        self.mapping_consumer_suppressed_devices = [None; USB_INTERFACES];
        for interface in self.usb_interfaces.iter().flatten() {
            if interface.flags & 0x02 != 0 {
                insert_unique_device(
                    &mut self.mapping_keyboard_suppressed_devices,
                    interface.device_id,
                );
            }
            if interface.flags & 0x08 != 0 {
                insert_unique_device(
                    &mut self.mapping_consumer_suppressed_devices,
                    interface.device_id,
                );
            }
        }
    }

    fn apply_mapping_change_suppression(&mut self, frame: &mut crate::input::StandardInputFrame) {
        if contains_device(&self.mapping_keyboard_suppressed_devices, frame.device_id)
            && let Some(keyboard) = frame.keyboard.as_mut()
        {
            if keyboard.modifiers.is_empty() && keyboard.keys_down().is_empty() {
                remove_device(
                    &mut self.mapping_keyboard_suppressed_devices,
                    frame.device_id,
                );
            } else {
                *keyboard = crate::input::KeyboardFrame::new(crate::input::ModifierState::empty());
            }
        }
        if contains_device(&self.mapping_consumer_suppressed_devices, frame.device_id)
            && let Some(consumer) = frame.consumer.as_mut()
        {
            if consumer.active.is_none() {
                remove_device(
                    &mut self.mapping_consumer_suppressed_devices,
                    frame.device_id,
                );
            } else {
                consumer.active = None;
            }
        }
    }

    fn transform_input_frame(&mut self, frame: &mut crate::input::InputFrame) -> bool {
        let crate::input::InputFrame::Standard(frame) = frame else {
            return false;
        };
        let Some(profile_id) = self.input_profile_for_device(frame.device_id) else {
            return false;
        };
        self.apply_mapping_change_suppression(frame);
        let destination = self.active_destination_mapping();
        if let Some(profile) = self.input_profiles.get_mut(profile_id) {
            return profile.apply_input(frame, &destination);
        }
        false
    }

    fn active_destination_mapping(&self) -> DestinationMappingSettings {
        #[cfg(feature = "dual-s3-wired")]
        let target = self.bridge.state().output_target.active;
        #[cfg(not(feature = "dual-s3-wired"))]
        let target = self
            .bridge
            .state()
            .hosts
            .active_target()
            .map(OutputTarget::Ble);

        target
            .and_then(|target| self.destination_mapping(target))
            .unwrap_or(DestinationMappingSettings::DEFAULT)
    }

    fn destination_mapping(&self, target: OutputTarget) -> Option<DestinationMappingSettings> {
        match target {
            #[cfg(feature = "dual-s3-wired")]
            OutputTarget::Wired => Some(self.wired_mapping),
            #[cfg(not(feature = "dual-s3-wired"))]
            OutputTarget::Wired => None,
            OutputTarget::Ble(host_id) => self
                .bridge
                .state()
                .hosts
                .host(host_id)
                .map(|host| host.mapping),
        }
    }

    pub(crate) fn input_frame_would_trigger_shortcut(
        &self,
        frame: &crate::input::InputFrame,
    ) -> bool {
        let crate::input::InputFrame::Standard(frame) = frame else {
            return false;
        };
        self.input_profile_for_device(frame.device_id)
            .and_then(|id| self.input_profiles.get(id))
            .is_some_and(|profile| profile.target_switch_shortcut_would_trigger(frame))
    }
}

fn contains_device<const N: usize>(devices: &[Option<DeviceId>; N], device_id: DeviceId) -> bool {
    devices.contains(&Some(device_id))
}

fn insert_unique_device<const N: usize>(devices: &mut [Option<DeviceId>; N], device_id: DeviceId) {
    if contains_device(devices, device_id) {
        return;
    }
    if let Some(slot) = devices.iter_mut().find(|slot| slot.is_none()) {
        *slot = Some(device_id);
    }
}

fn remove_device<const N: usize>(devices: &mut [Option<DeviceId>; N], device_id: DeviceId) {
    if let Some(slot) = devices.iter_mut().find(|slot| **slot == Some(device_id)) {
        *slot = None;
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
    UsbHidInterfaceNotRegistered {
        interface_id: InterfaceId,
    },
    CommandCapacity,
    StorageUnavailable,
    UnexpectedRealtimeAction,
    WiredFeatureDisabled,
    #[cfg(feature = "dual-s3-wired")]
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
mod tests {
    use super::*;
    use crate::ble::{BleHidAttribute, BleHostAdapterEvent};
    use crate::bridge::NotifyReason;
    use crate::input::{KeyUsage, KeyboardFrame, KeyboardLedState, ModifierState};
    use crate::management::{
        ManagementCommand, ManagementHostInfo, ManagementHostName, ManagementHostStatus,
        ManagementResponse, ManagementResponsePayload, ManagementResult, ManagementSetting,
        ManagementStatus, ManagementUsbStatus,
    };
    #[cfg(feature = "dual-s3-wired")]
    use crate::management::{ManagementOutputTarget, ManagementUsbPresentationKind};
    #[cfg(feature = "dual-s3-wired")]
    use crate::output_target::StoredMirrorTarget;
    use crate::reports::{BleHidReport, BleKeyboard6KroReport, ReportKind};
    use crate::settings::{SettingId, SettingTarget};
    use crate::storage::{FixedName, StoredHostProfile};

    fn management_request(command: ManagementCommand, request_id: u8) -> RuntimeInput<'static> {
        RuntimeInput::ManagementRequest {
            destination: ManagementDestination::WiredHid,
            request: ManagementRequest {
                request_id,
                command,
            },
            now_ms: 1_000,
        }
    }

    fn management_response(commands: &[RuntimeCommand]) -> ManagementResponse {
        commands
            .iter()
            .find_map(|command| match command {
                RuntimeCommand::ManagementResponse { response, .. } => Some(*response),
                _ => None,
            })
            .expect("management response")
    }

    fn management_status(commands: &[RuntimeCommand]) -> ManagementStatus {
        match management_response(commands).payload {
            ManagementResponsePayload::Status(status) => status,
            payload => panic!("expected management status, got {payload:?}"),
        }
    }

    #[test]
    fn management_status_reports_all_slots_and_live_state() {
        let mut runtime = BridgeRuntime::<4, 1>::new(0);
        let mut commands = heapless::Vec::<RuntimeCommand, 12>::new();
        runtime
            .handle_event::<12, 12>(
                BridgeEvent::HostConnected { host_id: HostId(2) },
                &mut commands,
            )
            .unwrap();
        runtime
            .handle_event::<12, 12>(
                BridgeEvent::HostSecurityChanged {
                    host_id: HostId(2),
                    encrypted: true,
                    bonded: true,
                    bond: None,
                },
                &mut commands,
            )
            .unwrap();
        runtime
            .handle_input::<12, 12, 2>(
                management_request(ManagementCommand::GetStatus, 7),
                &mut commands,
            )
            .unwrap();

        let response = management_response(&commands);
        assert_eq!(response.request_id, 7);
        assert_eq!(response.result, ManagementResult::Ok);
        let status = match response.payload {
            ManagementResponsePayload::Status(status) => status,
            _ => panic!("expected status"),
        };
        assert_eq!(status.host_count, 4);
        assert_eq!(
            status.storage_health,
            crate::storage::StorageHealth::Persistent
        );
        assert_eq!(
            status.hosts[1],
            ManagementHostStatus {
                known: true,
                connected: true,
                encrypted: true,
                bonded: true,
            }
        );
    }

    #[test]
    fn unavailable_storage_rejects_persistent_management_mutations() {
        let mut runtime = BridgeRuntime::<4, 1>::new(0);
        let profile = runtime
            .input_profiles
            .observe(InputIdentity::from_port_path(1, 2, &[1]), 0)
            .unwrap();
        let mut commands = heapless::Vec::<RuntimeCommand, 12>::new();
        runtime
            .handle_input::<12, 12, 2>(
                RuntimeInput::StorageHealthChanged(crate::storage::StorageHealth::Unavailable),
                &mut commands,
            )
            .unwrap();

        runtime
            .handle_input::<12, 12, 2>(
                management_request(
                    ManagementCommand::SetSetting {
                        id: SettingId::MouseSensitivityPercent,
                        target: SettingTarget::Input(profile),
                        value: 175,
                    },
                    1,
                ),
                &mut commands,
            )
            .unwrap();

        assert_eq!(
            management_response(&commands).result,
            ManagementResult::Unavailable
        );
        assert!(
            !commands
                .iter()
                .any(|command| matches!(command, RuntimeCommand::PersistStorage { .. }))
        );
        assert_eq!(
            runtime.setting_value(
                SettingId::MouseSensitivityPercent,
                SettingTarget::Input(profile)
            ),
            Some(100)
        );

        runtime
            .handle_input::<12, 12, 2>(
                management_request(ManagementCommand::GetStatus, 2),
                &mut commands,
            )
            .unwrap();
        assert_eq!(
            management_status(&commands).storage_health,
            crate::storage::StorageHealth::Unavailable
        );
    }

    #[test]
    fn degraded_storage_rejects_new_mutations_until_retry_recovers() {
        let mut runtime = BridgeRuntime::<4, 1>::new(0);
        let mut commands = heapless::Vec::<RuntimeCommand, 12>::new();
        runtime
            .handle_input::<12, 12, 2>(
                RuntimeInput::StorageHealthChanged(crate::storage::StorageHealth::Degraded),
                &mut commands,
            )
            .unwrap();

        runtime
            .handle_input::<12, 12, 2>(
                management_request(
                    ManagementCommand::SetSetting {
                        id: SettingId::AutoReconnect,
                        target: SettingTarget::Global,
                        value: 0,
                    },
                    1,
                ),
                &mut commands,
            )
            .unwrap();

        assert_eq!(
            management_response(&commands).result,
            ManagementResult::Unavailable
        );
        assert_eq!(
            runtime.storage_health(),
            crate::storage::StorageHealth::Degraded
        );
        assert_eq!(
            runtime.setting_value(SettingId::AutoReconnect, SettingTarget::Global),
            Some(1)
        );
    }

    #[test]
    fn restoring_storage_does_not_invent_flash_write_count() {
        let mut runtime = BridgeRuntime::<4, 1>::new(0);
        let mut commands = heapless::Vec::<RuntimeCommand, 4>::new();
        runtime
            .restore_storage_state(&StorageState::new(77), &mut commands)
            .unwrap();

        assert_eq!(runtime.diagnostics.flash_write_count, 0);
    }

    #[test]
    fn transport_metrics_keep_ble_lanes_and_actual_channels_distinct() {
        let mut runtime = BridgeRuntime::<4, 1>::new(0);
        runtime.observe_transport_metrics(RuntimeTransportMetrics {
            runtime_input_depth: 1,
            ble_control_depth: 2,
            ble_notify_depth: 3,
            usb_depth: 4,
            storage_depth: 5,
            status_depth: 6,
            mouse: crate::mouse_accumulator::MouseAccumulatorStats {
                reports_coalesced: 7,
                movement_saturated: 8,
            },
            status_updates_dropped: 9,
        });

        assert_eq!(runtime.counters.runtime_input_queue_high_watermark, 1);
        assert_eq!(runtime.counters.ble_control_queue_high_watermark, 2);
        assert_eq!(runtime.counters.ble_notify_queue_high_watermark, 3);
        assert_eq!(runtime.counters.usb_command_queue_high_watermark, 4);
        assert_eq!(runtime.counters.storage_queue_high_watermark, 5);
        assert_eq!(runtime.counters.status_queue_high_watermark, 6);
        assert_eq!(runtime.counters.mouse_reports_coalesced, 7);
        assert_eq!(runtime.counters.mouse_movement_saturated, 8);
        assert_eq!(runtime.counters.status_updates_dropped, 9);
    }

    #[test]
    fn management_generated_settings_validate_persist_and_restore() {
        let mut runtime = BridgeRuntime::<4, 1>::new(0);
        let mut commands = heapless::Vec::<RuntimeCommand, 12>::new();
        let profile = runtime
            .input_profiles
            .observe(InputIdentity::from_port_path(1, 2, &[1]), 0)
            .unwrap();
        let target = SettingTarget::Input(profile);
        runtime
            .handle_input::<12, 12, 2>(
                management_request(
                    ManagementCommand::SetSetting {
                        id: SettingId::MouseSensitivityPercent,
                        target,
                        value: 175,
                    },
                    1,
                ),
                &mut commands,
            )
            .unwrap();
        assert!(matches!(
            management_response(&commands).payload,
            ManagementResponsePayload::Setting(ManagementSetting { value: 175, .. })
        ));
        assert!(
            commands
                .iter()
                .any(|command| matches!(command, RuntimeCommand::PersistStorage { .. }))
        );
        let snapshot = runtime.storage_state().unwrap();
        assert_eq!(
            snapshot
                .input_profiles
                .get(profile)
                .unwrap()
                .settings
                .mouse_sensitivity_percent,
            175
        );

        runtime
            .handle_input::<12, 12, 2>(
                management_request(
                    ManagementCommand::SetSetting {
                        id: SettingId::MouseSensitivityPercent,
                        target,
                        value: 401,
                    },
                    2,
                ),
                &mut commands,
            )
            .unwrap();
        assert_eq!(
            management_response(&commands).result,
            ManagementResult::InvalidSetting
        );

        let mut restored = BridgeRuntime::<4, 1>::new(0);
        restored
            .restore_storage_state(&snapshot, &mut commands)
            .unwrap();
        restored
            .handle_input::<12, 12, 2>(
                management_request(
                    ManagementCommand::GetSetting {
                        id: SettingId::MouseSensitivityPercent,
                        target,
                    },
                    3,
                ),
                &mut commands,
            )
            .unwrap();
        assert!(matches!(
            management_response(&commands).payload,
            ManagementResponsePayload::Setting(ManagementSetting { value: 175, .. })
        ));
    }

    #[test]
    fn management_reports_usb_product_name_diagnostics_and_history() {
        let mut runtime = BridgeRuntime::<4, 2>::new(0);
        let mut commands = heapless::Vec::<RuntimeCommand, 12>::new();
        runtime
            .handle_input::<12, 12, 2>(
                RuntimeInput::UsbHidInterfaceConnected {
                    interface_id: InterfaceId(1),
                    device_id: DeviceId(9),
                    led_output: None,
                },
                &mut commands,
            )
            .unwrap();
        runtime
            .handle_input::<12, 12, 2>(
                RuntimeInput::UsbDeviceMetadataUpdated {
                    device_id: DeviceId(9),
                    vendor_id: 0x1234,
                    product_id: 0xabcd,
                    instance_hash: 7,
                    name: FixedName::from_ascii("Mechanical Keyboard").unwrap(),
                    flags: 0x02,
                },
                &mut commands,
            )
            .unwrap();
        runtime
            .handle_input::<12, 12, 2>(
                RuntimeInput::UsbHidInterfaceConnected {
                    interface_id: InterfaceId(2),
                    device_id: DeviceId(9),
                    led_output: None,
                },
                &mut commands,
            )
            .unwrap();
        runtime
            .handle_input::<12, 12, 2>(RuntimeInput::Tick { now_ms: 12_345 }, &mut commands)
            .unwrap();
        runtime
            .handle_input::<12, 12, 2>(
                RuntimeInput::DiagnosticsEvent(RuntimeDiagnosticsEvent::UsbError),
                &mut commands,
            )
            .unwrap();

        runtime
            .handle_input::<12, 12, 2>(
                management_request(
                    ManagementCommand::GetUsbDevice {
                        index: 0,
                        name_offset: 5,
                    },
                    4,
                ),
                &mut commands,
            )
            .unwrap();
        let ManagementResponsePayload::UsbDevice(device) = management_response(&commands).payload
        else {
            panic!()
        };
        assert_eq!(device.vendor_id, 0x1234);
        assert_eq!(device.product_id, 0xabcd);
        assert_eq!(device.name_chunk(), b"nica");

        runtime
            .handle_input::<12, 12, 2>(
                management_request(ManagementCommand::GetDiagnostics, 5),
                &mut commands,
            )
            .unwrap();
        let ManagementResponsePayload::Diagnostics(diagnostics) =
            management_response(&commands).payload
        else {
            panic!()
        };
        assert_eq!(diagnostics.uptime_seconds, 12);
        assert_eq!(diagnostics.usb_error_count, 1);

        runtime
            .handle_input::<12, 12, 2>(
                management_request(ManagementCommand::GetHistory { index: 0 }, 6),
                &mut commands,
            )
            .unwrap();
        let ManagementResponsePayload::History(event) = management_response(&commands).payload
        else {
            panic!()
        };
        assert_eq!(
            (event.kind, event.vendor_id, event.product_id),
            (3, 0x1234, 0xabcd)
        );
        runtime
            .handle_input::<12, 12, 2>(
                management_request(ManagementCommand::GetHistory { index: 1 }, 7),
                &mut commands,
            )
            .unwrap();
        assert_eq!(
            management_response(&commands).payload,
            ManagementResponsePayload::None
        );
    }

    #[test]
    fn automatically_discovered_ble_name_is_used_until_manually_overridden() {
        let mut runtime = BridgeRuntime::<4, 0>::new(0);
        let mut commands = heapless::Vec::<RuntimeCommand, 12>::new();
        runtime
            .handle_input::<12, 12, 2>(
                RuntimeInput::BridgeEvent(BridgeEvent::HostConnected { host_id: HostId(1) }),
                &mut commands,
            )
            .unwrap();
        runtime
            .handle_input::<12, 12, 2>(
                RuntimeInput::HostNameDiscovered {
                    host_id: HostId(1),
                    name: FixedName::from_ascii("BLE-AABBCC").unwrap(),
                },
                &mut commands,
            )
            .unwrap();
        runtime
            .handle_input::<12, 12, 2>(
                management_request(ManagementCommand::GetHostInfo(HostId(1)), 1),
                &mut commands,
            )
            .unwrap();
        let ManagementResponsePayload::HostInfo(info) = management_response(&commands).payload
        else {
            panic!()
        };
        assert_eq!(info.name.as_bytes(), b"BLE-AABBCC");
        assert_eq!(info.name_source, 1);

        runtime
            .handle_input::<12, 12, 2>(
                management_request(
                    ManagementCommand::SetHostName {
                        host_id: HostId(1),
                        name: ManagementHostName::from_ascii("Work PC").unwrap(),
                    },
                    2,
                ),
                &mut commands,
            )
            .unwrap();
        let ManagementResponsePayload::HostInfo(info) = management_response(&commands).payload
        else {
            panic!()
        };
        assert_eq!(info.name.as_bytes(), b"Work PC");
        assert_eq!(info.name_source, 2);
    }

    #[test]
    fn management_can_pair_select_and_forget_a_host() {
        let mut runtime = BridgeRuntime::<4, 1>::new(0);
        let mut commands = heapless::Vec::<RuntimeCommand, 12>::new();

        runtime
            .handle_input::<12, 12, 2>(
                management_request(ManagementCommand::StartPairing(HostId(3)), 1),
                &mut commands,
            )
            .unwrap();
        assert!(
            commands.contains(&RuntimeCommand::BleCommand(BleTaskCommand::AllowPairing {
                host_id: HostId(3)
            }))
        );
        assert_eq!(management_status(&commands).pairing_host, Some(HostId(3)));

        runtime
            .handle_event::<12, 12>(
                BridgeEvent::HostConnected { host_id: HostId(3) },
                &mut commands,
            )
            .unwrap();
        runtime
            .handle_event::<12, 12>(
                BridgeEvent::HostSecurityChanged {
                    host_id: HostId(3),
                    encrypted: true,
                    bonded: true,
                    bond: None,
                },
                &mut commands,
            )
            .unwrap();

        runtime
            .handle_input::<12, 12, 2>(
                management_request(ManagementCommand::SelectHost(HostId(3)), 2),
                &mut commands,
            )
            .unwrap();
        assert_eq!(management_status(&commands).active_host, None);
        assert_eq!(
            runtime.pending_target_switch,
            Some(PendingTargetSwitch {
                target: HostId(3),
                deadline_ms: 1_020,
            })
        );

        runtime
            .handle_input::<12, 12, 2>(RuntimeInput::Tick { now_ms: 1_100 }, &mut commands)
            .unwrap();
        assert_eq!(
            runtime.bridge.state().hosts.active_target(),
            Some(HostId(3))
        );

        runtime
            .handle_input::<12, 12, 2>(
                management_request(ManagementCommand::ForgetHost(HostId(3)), 3),
                &mut commands,
            )
            .unwrap();
        let response = management_response(&commands);
        assert_eq!(response.result, ManagementResult::Ok);
        let status = management_status(&commands);
        assert_eq!(status.active_host, None);
        assert_eq!(status.pairing_host, None);
        assert!(!status.hosts[2].known);
    }

    #[cfg(feature = "dual-s3-wired")]
    #[test]
    fn management_selects_unavailable_wired_without_failing_over() {
        let mut runtime = BridgeRuntime::<4, 1>::new(0);
        let mut commands = heapless::Vec::<RuntimeCommand, 16>::new();
        runtime
            .handle_input::<16, 16, 2>(
                RuntimeInput::BridgeEvent(BridgeEvent::HostConnected { host_id: HostId(1) }),
                &mut commands,
            )
            .unwrap();
        runtime
            .handle_input::<16, 16, 2>(
                management_request(
                    ManagementCommand::SelectOutputTarget(ManagementOutputTarget::Ble(HostId(1))),
                    20,
                ),
                &mut commands,
            )
            .unwrap();
        runtime
            .handle_input::<16, 16, 2>(
                management_request(
                    ManagementCommand::SelectOutputTarget(ManagementOutputTarget::Wired),
                    21,
                ),
                &mut commands,
            )
            .unwrap();
        let ManagementResponsePayload::OutputTargetStatus(status) =
            management_response(&commands).payload
        else {
            panic!()
        };
        assert_eq!(status.selected, ManagementOutputTarget::Wired);
        assert_eq!(status.active, None);
        assert_eq!(
            status.availability,
            crate::output_target::OutputTargetAvailability::Unavailable
        );

        runtime
            .handle_input::<16, 16, 2>(
                RuntimeInput::DeviceUsbState(crate::interchip::UsbState {
                    attached: true,
                    configured: true,
                    fallback_active: true,
                    healthy: true,
                    active_profile_hash: 0,
                    error_code: 0,
                }),
                &mut commands,
            )
            .unwrap();
        runtime
            .handle_input::<16, 16, 2>(
                management_request(ManagementCommand::GetOutputTargetStatus, 22),
                &mut commands,
            )
            .unwrap();
        let ManagementResponsePayload::OutputTargetStatus(status) =
            management_response(&commands).payload
        else {
            panic!()
        };
        assert_eq!(status.active, Some(ManagementOutputTarget::Wired));
        assert!(status.wired_ready);
    }

    #[cfg(feature = "dual-s3-wired")]
    #[test]
    fn restored_missing_mirror_target_accepts_ready_fallback_device() {
        let mut runtime = BridgeRuntime::<4, 1>::new(0);
        let mut commands = heapless::Vec::<RuntimeCommand, 16>::new();
        let mut storage = StorageState::new(1);
        storage.presentation = crate::output_target::StoredPresentationConfig {
            output_target: crate::output_target::StoredOutputTarget::Wired,
            wired_ble_host: None,
            mirror_target: Some(StoredMirrorTarget(
                MirrorStableId::new(0x046d, 0xc547, None, 0x1122_3344, &[1]).unwrap(),
            )),
        };
        runtime
            .restore_storage_state(&storage, &mut commands)
            .unwrap();

        runtime
            .handle_input::<16, 16, 2>(
                RuntimeInput::BridgeEvent(BridgeEvent::WiredAvailabilityChanged {
                    availability: OutputTargetAvailability::Ready,
                }),
                &mut commands,
            )
            .unwrap();
        runtime
            .handle_input::<16, 16, 2>(
                RuntimeInput::DeviceUsbState(crate::interchip::UsbState {
                    attached: true,
                    configured: true,
                    fallback_active: true,
                    healthy: true,
                    active_profile_hash: 0,
                    error_code: 0,
                }),
                &mut commands,
            )
            .unwrap();

        let status = runtime.management_output_target_status();
        assert_eq!(status.active, Some(ManagementOutputTarget::Wired));
        assert!(status.wired_ready);
        assert_eq!(
            status.effective_presentation,
            ManagementUsbPresentationKind::Fallback
        );
    }

    #[cfg(feature = "dual-s3-wired")]
    #[test]
    fn disconnected_mirror_source_transitions_to_ready_fallback() {
        let mut runtime = BridgeRuntime::<4, 1>::new(0);
        let mut commands = heapless::Vec::<RuntimeCommand, 16>::new();
        let candidate = MirrorCandidateId(0);
        let source_device = DeviceId(7);
        let profile_hash = 0x4455_6677;
        runtime
            .handle_input::<16, 16, 2>(
                RuntimeInput::MirrorCandidateRegistered {
                    candidate,
                    stable_id: MirrorStableId::new(0x046d, 0xc547, None, profile_hash, &[1])
                        .unwrap(),
                    profile_hash: Some(profile_hash),
                    synthetic: false,
                    source_device: Some(source_device),
                },
                &mut commands,
            )
            .unwrap();
        runtime
            .handle_input::<16, 16, 2>(
                RuntimeInput::DeviceProfileResult(ProfileResult {
                    transfer_id: 1,
                    profile_hash,
                    status: ProfileResultStatus::Accepted,
                    reject_reason: 0,
                    detail: 0,
                }),
                &mut commands,
            )
            .unwrap();
        runtime
            .handle_input::<16, 16, 2>(
                management_request(ManagementCommand::SetMirrorTarget(candidate), 1),
                &mut commands,
            )
            .unwrap();
        runtime
            .handle_input::<16, 16, 2>(
                RuntimeInput::DeviceUsbState(crate::interchip::UsbState {
                    attached: true,
                    configured: true,
                    fallback_active: false,
                    healthy: true,
                    active_profile_hash: profile_hash,
                    error_code: 0,
                }),
                &mut commands,
            )
            .unwrap();

        runtime
            .handle_input::<16, 16, 2>(
                RuntimeInput::MirrorSourceDisconnected {
                    device_id: source_device,
                },
                &mut commands,
            )
            .unwrap();
        assert!(commands.iter().any(|command| matches!(
            command,
            RuntimeCommand::DeviceCommand(DeviceTaskCommand::ActivateFallback { .. })
        )));
        assert!(runtime.presentation_transition_pending);
        assert_eq!(runtime.transition_mirror_target, None);

        runtime
            .handle_input::<16, 16, 2>(
                RuntimeInput::DeviceUsbState(crate::interchip::UsbState {
                    attached: true,
                    configured: true,
                    fallback_active: true,
                    healthy: true,
                    active_profile_hash: 0,
                    error_code: 0,
                }),
                &mut commands,
            )
            .unwrap();
        assert!(runtime.management_output_target_status().wired_ready);
        assert!(!runtime.presentation_transition_pending);
    }

    #[cfg(feature = "dual-s3-wired")]
    #[test]
    fn mirror_selection_requires_registered_candidate_and_activates_asynchronously() {
        let mut runtime = BridgeRuntime::<4, 1>::new(0);
        let mut commands = heapless::Vec::<RuntimeCommand, 16>::new();
        let candidate = MirrorCandidateId(0);

        runtime
            .handle_input::<16, 16, 2>(
                management_request(ManagementCommand::SetMirrorTarget(candidate), 30),
                &mut commands,
            )
            .unwrap();
        assert_eq!(
            management_response(&commands).result,
            ManagementResult::NotFound
        );

        runtime
            .handle_input::<16, 16, 2>(
                RuntimeInput::MirrorCandidateRegistered {
                    candidate,
                    stable_id: MirrorStableId::synthetic(0x1122_3344),
                    profile_hash: Some(0x1122_3344),
                    synthetic: true,
                    source_device: None,
                },
                &mut commands,
            )
            .unwrap();
        runtime
            .handle_input::<16, 16, 2>(
                RuntimeInput::DeviceProfileResult(ProfileResult {
                    transfer_id: 1,
                    profile_hash: 0x1122_3344,
                    status: ProfileResultStatus::Accepted,
                    reject_reason: 0,
                    detail: 0,
                }),
                &mut commands,
            )
            .unwrap();
        runtime
            .handle_input::<16, 16, 2>(
                management_request(ManagementCommand::SetMirrorTarget(candidate), 31),
                &mut commands,
            )
            .unwrap();
        assert!(commands.contains(&RuntimeCommand::DeviceCommand(
            DeviceTaskCommand::ReleaseAll
        )));
        assert!(commands.contains(&RuntimeCommand::DeviceCommand(
            DeviceTaskCommand::ActivateMirror(ActivateProfile {
                operation_id: 1,
                profile_hash: 0x1122_3344,
            })
        )));
        assert_eq!(
            runtime.bridge.state().mirror_target,
            Some(StoredMirrorTarget(MirrorStableId::synthetic(0x1122_3344)))
        );

        #[cfg(feature = "hardware-e2e")]
        {
            runtime
                .handle_input::<16, 16, 2>(
                    RuntimeInput::DeviceUsbState(crate::interchip::UsbState {
                        attached: true,
                        configured: true,
                        fallback_active: false,
                        healthy: true,
                        active_profile_hash: 0x1122_3344,
                        error_code: 0,
                    }),
                    &mut commands,
                )
                .unwrap();
            let template = MirrorControlResponse::new(
                0,
                crate::interchip::ControlStatus::Success,
                &[0x10, 1, 2, 3],
            )
            .unwrap();
            runtime
                .handle_input::<16, 16, 2>(
                    RuntimeInput::SyntheticMirrorControlResponse(template),
                    &mut commands,
                )
                .unwrap();
            let request =
                MirrorControlRequest::new(77, [0xa1, 1, 0x10, 3, 1, 0, 17, 0], &[]).unwrap();
            runtime
                .handle_input::<16, 16, 2>(
                    RuntimeInput::MirrorControlRequest(request),
                    &mut commands,
                )
                .unwrap();
            assert_eq!(
                commands.as_slice(),
                &[RuntimeCommand::DeviceCommand(
                    DeviceTaskCommand::ControlResponse(template.with_request_id(77))
                )]
            );
        }

        runtime
            .handle_input::<16, 16, 2>(
                management_request(ManagementCommand::ClearMirrorTarget, 32),
                &mut commands,
            )
            .unwrap();
        assert!(commands.iter().any(|command| matches!(
            command,
            RuntimeCommand::DeviceCommand(DeviceTaskCommand::ActivateFallback { .. })
        )));
        assert_eq!(runtime.bridge.state().mirror_target, None);
    }

    #[cfg(feature = "dual-s3-wired")]
    #[test]
    fn rejected_profile_does_not_replace_registered_mirror_candidate() {
        let mut runtime = BridgeRuntime::<4, 1>::new(0);
        let mut commands = heapless::Vec::<RuntimeCommand, 16>::new();
        let candidate = MirrorCandidateId(0);

        for (transfer_id, profile_hash, status) in [
            (1, 0x1111_1111, ProfileResultStatus::Accepted),
            (2, 0x2222_2222, ProfileResultStatus::InvalidImage),
        ] {
            runtime
                .handle_input::<16, 16, 2>(
                    RuntimeInput::MirrorCandidateRegistered {
                        candidate,
                        stable_id: MirrorStableId::synthetic(profile_hash),
                        profile_hash: Some(profile_hash),
                        synthetic: true,
                        source_device: None,
                    },
                    &mut commands,
                )
                .unwrap();
            runtime
                .handle_input::<16, 16, 2>(
                    RuntimeInput::DeviceProfileResult(ProfileResult {
                        transfer_id,
                        profile_hash,
                        status,
                        reject_reason: 8,
                        detail: 0,
                    }),
                    &mut commands,
                )
                .unwrap();
        }

        runtime
            .handle_input::<16, 16, 2>(
                management_request(ManagementCommand::SetMirrorTarget(candidate), 33),
                &mut commands,
            )
            .unwrap();
        assert!(commands.iter().any(|command| matches!(
            command,
            RuntimeCommand::DeviceCommand(DeviceTaskCommand::ActivateMirror(ActivateProfile {
                profile_hash: 0x1111_1111,
                ..
            }))
        )));
    }

    #[cfg(feature = "dual-s3-wired")]
    #[test]
    fn candidate_registration_accepts_profile_result_that_arrived_first() {
        let mut runtime = BridgeRuntime::<4, 1>::new(0);
        let mut commands = heapless::Vec::<RuntimeCommand, 16>::new();
        let candidate = MirrorCandidateId(0);
        runtime
            .handle_input::<16, 16, 2>(
                RuntimeInput::DeviceProfileResult(ProfileResult {
                    transfer_id: 7,
                    profile_hash: 0x3344_5566,
                    status: ProfileResultStatus::AlreadyStored,
                    reject_reason: 0,
                    detail: 0,
                }),
                &mut commands,
            )
            .unwrap();
        runtime
            .handle_input::<16, 16, 2>(
                RuntimeInput::MirrorCandidateRegistered {
                    candidate,
                    stable_id: MirrorStableId::synthetic(0x3344_5566),
                    profile_hash: Some(0x3344_5566),
                    synthetic: true,
                    source_device: None,
                },
                &mut commands,
            )
            .unwrap();

        runtime
            .handle_input::<16, 16, 2>(
                management_request(ManagementCommand::SetMirrorTarget(candidate), 34),
                &mut commands,
            )
            .unwrap();
        assert_eq!(management_response(&commands).result, ManagementResult::Ok);
        assert!(commands.iter().any(|command| matches!(
            command,
            RuntimeCommand::DeviceCommand(DeviceTaskCommand::ActivateMirror(ActivateProfile {
                profile_hash: 0x3344_5566,
                ..
            }))
        )));
    }

    #[cfg(feature = "dual-s3-wired")]
    #[test]
    fn changed_candidate_fingerprint_requires_explicit_reselection() {
        let mut runtime = BridgeRuntime::<4, 1>::new(0);
        let mut commands = heapless::Vec::<RuntimeCommand, 16>::new();
        let candidate = MirrorCandidateId(0);

        runtime
            .handle_input::<16, 16, 2>(
                RuntimeInput::MirrorCandidateRegistered {
                    candidate,
                    stable_id: MirrorStableId::synthetic(0x1111_1111),
                    profile_hash: Some(0x1111_1111),
                    synthetic: true,
                    source_device: None,
                },
                &mut commands,
            )
            .unwrap();
        runtime
            .handle_input::<16, 16, 2>(
                RuntimeInput::DeviceProfileResult(ProfileResult {
                    transfer_id: 1,
                    profile_hash: 0x1111_1111,
                    status: ProfileResultStatus::Accepted,
                    reject_reason: 0,
                    detail: 0,
                }),
                &mut commands,
            )
            .unwrap();
        runtime
            .handle_input::<16, 16, 2>(
                management_request(ManagementCommand::SetMirrorTarget(candidate), 35),
                &mut commands,
            )
            .unwrap();

        runtime
            .handle_input::<16, 16, 2>(
                RuntimeInput::MirrorCandidateRegistered {
                    candidate,
                    stable_id: MirrorStableId::synthetic(0x2222_2222),
                    profile_hash: Some(0x2222_2222),
                    synthetic: true,
                    source_device: None,
                },
                &mut commands,
            )
            .unwrap();
        runtime
            .handle_input::<16, 16, 2>(
                RuntimeInput::DeviceProfileResult(ProfileResult {
                    transfer_id: 2,
                    profile_hash: 0x2222_2222,
                    status: ProfileResultStatus::Accepted,
                    reject_reason: 0,
                    detail: 0,
                }),
                &mut commands,
            )
            .unwrap();

        assert!(!commands.iter().any(|command| matches!(
            command,
            RuntimeCommand::DeviceCommand(DeviceTaskCommand::ActivateMirror(ActivateProfile {
                profile_hash: 0x2222_2222,
                ..
            }))
        )));
        runtime
            .handle_input::<16, 16, 2>(
                management_request(ManagementCommand::SetMirrorTarget(candidate), 36),
                &mut commands,
            )
            .unwrap();
        assert!(commands.iter().any(|command| matches!(
            command,
            RuntimeCommand::DeviceCommand(DeviceTaskCommand::ActivateMirror(ActivateProfile {
                profile_hash: 0x2222_2222,
                ..
            }))
        )));

        runtime
            .handle_input::<16, 16, 2>(
                RuntimeInput::DeviceProfileResult(ProfileResult {
                    transfer_id: 3,
                    profile_hash: 0x3333_3333,
                    status: ProfileResultStatus::AlreadyStored,
                    reject_reason: 0,
                    detail: 0,
                }),
                &mut commands,
            )
            .unwrap();
        runtime
            .handle_input::<16, 16, 2>(
                RuntimeInput::MirrorCandidateRegistered {
                    candidate,
                    stable_id: MirrorStableId::synthetic(0x3333_3333),
                    profile_hash: Some(0x3333_3333),
                    synthetic: true,
                    source_device: None,
                },
                &mut commands,
            )
            .unwrap();
        assert!(!commands.contains(&RuntimeCommand::DeviceCommand(
            DeviceTaskCommand::ActivateMirror(ActivateProfile {
                operation_id: 0,
                profile_hash: 0x3333_3333,
            })
        )));
    }

    #[cfg(feature = "dual-s3-wired")]
    #[test]
    fn mirrored_endpoint_output_preserves_endpoint_sequence_and_payload() {
        let mut runtime = BridgeRuntime::<4, 1>::new(0);
        let mut commands = heapless::Vec::<RuntimeCommand, 4>::new();
        let report = RawEndpointReport::new(0x02, 17, &[0x10, 0xaa, 0xbb]).unwrap();

        runtime
            .handle_input::<4, 4, 2>(RuntimeInput::MirrorEndpointOut(report), &mut commands)
            .unwrap();

        assert!(commands.is_empty());
        assert_eq!(runtime.last_mirror_endpoint_out(), Some(report));
    }

    #[cfg(feature = "dual-s3-wired")]
    #[test]
    fn mirrored_control_request_preserves_request_identity_and_setup_packet() {
        let mut runtime = BridgeRuntime::<4, 1>::new(0);
        let mut commands = heapless::Vec::<RuntimeCommand, 4>::new();
        let request = MirrorControlRequest::new(42, [0xa1, 1, 0x10, 3, 1, 0, 17, 0], &[]).unwrap();

        runtime
            .handle_input::<4, 4, 2>(RuntimeInput::MirrorControlRequest(request), &mut commands)
            .unwrap();

        assert!(commands.is_empty());
        assert_eq!(runtime.last_mirror_control_request(), Some(request));
    }

    #[cfg(feature = "dual-s3-wired")]
    #[test]
    fn active_physical_mirror_routes_raw_and_control_to_original_device() {
        let mut runtime = BridgeRuntime::<4, 1>::new(0);
        let mut commands = heapless::Vec::<RuntimeCommand, 16>::new();
        let candidate = MirrorCandidateId(1);
        let stable_id = MirrorStableId::new(0x046d, 0xc547, None, 0x1234, &[2]).unwrap();
        let profile_hash = 0x5566_7788;
        runtime
            .handle_input::<16, 16, 2>(
                RuntimeInput::MirrorCandidateRegistered {
                    candidate,
                    stable_id,
                    profile_hash: Some(profile_hash),
                    synthetic: false,
                    source_device: Some(DeviceId(7)),
                },
                &mut commands,
            )
            .unwrap();
        runtime
            .handle_input::<16, 16, 2>(
                RuntimeInput::DeviceProfileResult(ProfileResult {
                    transfer_id: 1,
                    profile_hash,
                    status: ProfileResultStatus::Accepted,
                    reject_reason: 0,
                    detail: 0,
                }),
                &mut commands,
            )
            .unwrap();
        runtime
            .handle_input::<16, 16, 2>(
                management_request(ManagementCommand::SetMirrorTarget(candidate), 40),
                &mut commands,
            )
            .unwrap();
        runtime
            .handle_input::<16, 16, 2>(
                RuntimeInput::DeviceUsbState(crate::interchip::UsbState {
                    attached: true,
                    configured: true,
                    fallback_active: false,
                    healthy: true,
                    active_profile_hash: profile_hash,
                    error_code: 0,
                }),
                &mut commands,
            )
            .unwrap();
        runtime
            .handle_input::<16, 16, 2>(
                management_request(ManagementCommand::GetMirrorCandidate(candidate), 41),
                &mut commands,
            )
            .unwrap();
        let ManagementResponsePayload::MirrorCandidate(managed) =
            management_response(&commands).payload
        else {
            panic!()
        };
        assert_eq!(managed.source_device, Some(7));
        assert_eq!(managed.vendor_id, 0x046d);
        assert_eq!(managed.product_id, 0xc547);
        assert!(managed.selected());
        assert!(managed.active());
        assert!(!managed.synthetic());

        let report = RawEndpointReport::new(0x02, 17, &[0x10, 0xaa, 0xbb]).unwrap();
        runtime
            .handle_input::<16, 16, 2>(RuntimeInput::MirrorEndpointOut(report), &mut commands)
            .unwrap();
        assert_eq!(
            commands.as_slice(),
            &[RuntimeCommand::UsbMirrorEndpointOut {
                device_id: DeviceId(7),
                report,
            }]
        );

        let request = MirrorControlRequest::new(42, [0xa1, 1, 0x10, 3, 1, 0, 17, 0], &[]).unwrap();
        runtime
            .handle_input::<16, 16, 2>(RuntimeInput::MirrorControlRequest(request), &mut commands)
            .unwrap();
        assert_eq!(
            commands.as_slice(),
            &[RuntimeCommand::UsbMirrorControlRequest {
                device_id: DeviceId(7),
                request,
            }]
        );

        let input = RawEndpointReport::new(0x81, 18, &[1, 2, 3, 4]).unwrap();
        runtime
            .handle_input::<16, 16, 2>(
                RuntimeInput::UsbEndpointIn {
                    device_id: DeviceId(7),
                    report: input,
                    standard: None,
                },
                &mut commands,
            )
            .unwrap();
        assert_eq!(
            commands.as_slice(),
            &[RuntimeCommand::DeviceCommand(
                DeviceTaskCommand::RawEndpointIn(input)
            )]
        );

        runtime
            .handle_input::<16, 16, 2>(
                RuntimeInput::UsbEndpointIn {
                    device_id: DeviceId(8),
                    report: input,
                    standard: None,
                },
                &mut commands,
            )
            .unwrap();
        assert!(commands.is_empty());

        let mut ble = heapless::Vec::<BleTaskCommand, 4>::new();
        let mut device = heapless::Vec::<DeviceTaskCommand, 4>::new();
        runtime
            .handle_realtime_input_frame_in_place(
                crate::input::InputFrame::Standard(keyboard_input(KeyUsage(4))),
                &mut ble,
                &mut device,
            )
            .unwrap();
        assert!(ble.is_empty());
        assert!(device.is_empty());
        assert_eq!(runtime.counters().mirror_non_target_input_dropped, 1);
    }

    #[cfg(feature = "dual-s3-wired")]
    #[test]
    fn mirror_target_change_routes_only_after_new_profile_is_configured() {
        let mut runtime = BridgeRuntime::<4, 1>::new(0);
        let mut commands = heapless::Vec::<RuntimeCommand, 16>::new();
        let candidates = [
            (MirrorCandidateId(0), 0x1111_1111, DeviceId(7), 1),
            (MirrorCandidateId(1), 0x2222_2222, DeviceId(8), 2),
        ];
        for (candidate, profile_hash, source_device, port) in candidates {
            runtime
                .handle_input::<16, 16, 2>(
                    RuntimeInput::MirrorCandidateRegistered {
                        candidate,
                        stable_id: MirrorStableId::new(0x046d, 0xc547, None, profile_hash, &[port])
                            .unwrap(),
                        profile_hash: Some(profile_hash),
                        synthetic: false,
                        source_device: Some(source_device),
                    },
                    &mut commands,
                )
                .unwrap();
            runtime
                .handle_input::<16, 16, 2>(
                    RuntimeInput::DeviceProfileResult(ProfileResult {
                        transfer_id: u32::from(port),
                        profile_hash,
                        status: ProfileResultStatus::Accepted,
                        reject_reason: 0,
                        detail: 0,
                    }),
                    &mut commands,
                )
                .unwrap();
        }

        runtime
            .handle_input::<16, 16, 2>(
                management_request(ManagementCommand::SetMirrorTarget(MirrorCandidateId(0)), 50),
                &mut commands,
            )
            .unwrap();
        runtime
            .handle_input::<16, 16, 2>(
                RuntimeInput::DeviceUsbState(crate::interchip::UsbState {
                    attached: true,
                    configured: true,
                    fallback_active: false,
                    healthy: true,
                    active_profile_hash: 0x1111_1111,
                    error_code: 0,
                }),
                &mut commands,
            )
            .unwrap();
        assert_eq!(
            runtime.bridge.state().output_target.active,
            Some(OutputTarget::Wired)
        );

        runtime
            .handle_input::<16, 16, 2>(
                management_request(ManagementCommand::SetMirrorTarget(MirrorCandidateId(1)), 51),
                &mut commands,
            )
            .unwrap();
        assert_eq!(runtime.bridge.state().output_target.active, None);
        assert!(runtime.presentation_transition_pending);
        assert_eq!(runtime.transition_mirror_target, Some(MirrorCandidateId(1)));
        assert_eq!(runtime.active_mirror_target, Some(MirrorCandidateId(0)));

        let input = RawEndpointReport::new(0x81, 1, &[1, 2, 3]).unwrap();
        for device_id in [DeviceId(7), DeviceId(8)] {
            runtime
                .handle_input::<16, 16, 2>(
                    RuntimeInput::UsbEndpointIn {
                        device_id,
                        report: input,
                        standard: None,
                    },
                    &mut commands,
                )
                .unwrap();
            assert!(commands.is_empty());
        }

        let mut ble = heapless::Vec::<BleTaskCommand, 4>::new();
        let mut device = heapless::Vec::<DeviceTaskCommand, 4>::new();
        runtime
            .handle_realtime_input_frame_in_place(
                crate::input::InputFrame::Standard(keyboard_input(KeyUsage(4))),
                &mut ble,
                &mut device,
            )
            .unwrap();
        assert!(ble.is_empty());
        assert!(device.is_empty());

        runtime
            .handle_input::<16, 16, 2>(
                RuntimeInput::DeviceUsbState(crate::interchip::UsbState {
                    attached: true,
                    configured: true,
                    fallback_active: false,
                    healthy: true,
                    active_profile_hash: 0x1111_1111,
                    error_code: 0,
                }),
                &mut commands,
            )
            .unwrap();
        assert!(runtime.presentation_transition_pending);
        assert_eq!(runtime.active_mirror_target, None);
        assert_eq!(runtime.bridge.state().output_target.active, None);

        runtime
            .handle_input::<16, 16, 2>(
                RuntimeInput::DeviceUsbState(crate::interchip::UsbState {
                    attached: true,
                    configured: true,
                    fallback_active: false,
                    healthy: true,
                    active_profile_hash: 0x2222_2222,
                    error_code: 0,
                }),
                &mut commands,
            )
            .unwrap();
        assert!(!runtime.presentation_transition_pending);
        assert_eq!(runtime.active_mirror_target, Some(MirrorCandidateId(1)));
        assert_eq!(
            runtime.bridge.state().output_target.active,
            Some(OutputTarget::Wired)
        );

        runtime
            .handle_input::<16, 16, 2>(
                RuntimeInput::UsbEndpointIn {
                    device_id: DeviceId(7),
                    report: input,
                    standard: None,
                },
                &mut commands,
            )
            .unwrap();
        assert!(commands.is_empty());
        runtime
            .handle_input::<16, 16, 2>(
                RuntimeInput::UsbEndpointIn {
                    device_id: DeviceId(8),
                    report: input,
                    standard: None,
                },
                &mut commands,
            )
            .unwrap();
        assert_eq!(
            commands.as_slice(),
            &[RuntimeCommand::DeviceCommand(
                DeviceTaskCommand::RawEndpointIn(input)
            )]
        );
    }

    #[cfg(feature = "dual-s3-wired")]
    #[test]
    fn completed_physical_control_request_returns_to_device_s3() {
        let mut runtime = BridgeRuntime::<4, 1>::new(0);
        let mut commands = heapless::Vec::<RuntimeCommand, 4>::new();
        let response =
            MirrorControlResponse::new(42, crate::interchip::ControlStatus::Success, &[1, 2, 3])
                .unwrap();

        runtime
            .handle_input::<4, 4, 2>(
                RuntimeInput::MirrorControlCompleted(response),
                &mut commands,
            )
            .unwrap();

        assert_eq!(
            commands.as_slice(),
            &[RuntimeCommand::DeviceCommand(
                DeviceTaskCommand::ControlResponse(response)
            )]
        );
    }

    #[cfg(feature = "dual-s3-wired")]
    #[test]
    fn removing_physical_mirror_source_keeps_selection_and_activates_fallback() {
        let mut runtime = BridgeRuntime::<4, 2>::new(0);
        let mut commands = heapless::Vec::<RuntimeCommand, 16>::new();
        let candidate = MirrorCandidateId(1);
        let stable_id = MirrorStableId::new(0x046d, 0xc547, None, 0x1234, &[2]).unwrap();
        let profile_hash = 0x5566_7788;
        runtime
            .handle_input::<16, 16, 2>(
                RuntimeInput::UsbHidInterfaceConnected {
                    interface_id: InterfaceId(4),
                    device_id: DeviceId(7),
                    led_output: None,
                },
                &mut commands,
            )
            .unwrap();
        runtime
            .handle_input::<16, 16, 2>(
                RuntimeInput::MirrorCandidateRegistered {
                    candidate,
                    stable_id,
                    profile_hash: Some(profile_hash),
                    synthetic: false,
                    source_device: Some(DeviceId(7)),
                },
                &mut commands,
            )
            .unwrap();
        runtime
            .handle_input::<16, 16, 2>(
                RuntimeInput::DeviceProfileResult(ProfileResult {
                    transfer_id: 1,
                    profile_hash,
                    status: ProfileResultStatus::Accepted,
                    reject_reason: 0,
                    detail: 0,
                }),
                &mut commands,
            )
            .unwrap();
        runtime
            .handle_input::<16, 16, 2>(
                management_request(ManagementCommand::SetMirrorTarget(candidate), 1),
                &mut commands,
            )
            .unwrap();

        runtime
            .handle_input::<16, 16, 2>(
                RuntimeInput::UsbHidInterfaceDisconnected {
                    interface_id: InterfaceId(4),
                },
                &mut commands,
            )
            .unwrap();

        assert_eq!(
            runtime.bridge.state().mirror_target,
            Some(StoredMirrorTarget(stable_id))
        );
        assert!(commands.contains(&RuntimeCommand::DeviceCommand(
            DeviceTaskCommand::ReleaseAll
        )));
        assert!(commands.iter().any(|command| matches!(
            command,
            RuntimeCommand::DeviceCommand(DeviceTaskCommand::ActivateFallback { .. })
        )));
    }

    #[cfg(feature = "dual-s3-wired")]
    #[test]
    fn second_physical_input_switches_mirror_to_composite_fallback() {
        let mut runtime = BridgeRuntime::<4, 3>::new(0);
        let mut commands = heapless::Vec::<RuntimeCommand, 16>::new();
        let candidate = MirrorCandidateId(0);
        let profile_hash = 0x5566_7788;

        runtime
            .handle_input::<16, 16, 2>(
                RuntimeInput::UsbHidInterfaceConnected {
                    interface_id: InterfaceId(1),
                    device_id: DeviceId(1),
                    led_output: None,
                },
                &mut commands,
            )
            .unwrap();
        runtime
            .handle_input::<16, 16, 2>(
                RuntimeInput::MirrorCandidateRegistered {
                    candidate,
                    stable_id: MirrorStableId::new(0x046d, 0xc547, None, profile_hash, &[1])
                        .unwrap(),
                    profile_hash: Some(profile_hash),
                    synthetic: false,
                    source_device: Some(DeviceId(1)),
                },
                &mut commands,
            )
            .unwrap();
        runtime
            .handle_input::<16, 16, 2>(
                RuntimeInput::DeviceProfileResult(ProfileResult {
                    transfer_id: 1,
                    profile_hash,
                    status: ProfileResultStatus::Accepted,
                    reject_reason: 0,
                    detail: 0,
                }),
                &mut commands,
            )
            .unwrap();
        runtime
            .handle_input::<16, 16, 2>(
                management_request(ManagementCommand::SetMirrorTarget(candidate), 1),
                &mut commands,
            )
            .unwrap();
        runtime
            .handle_input::<16, 16, 2>(
                RuntimeInput::DeviceUsbState(crate::interchip::UsbState {
                    attached: true,
                    configured: true,
                    fallback_active: false,
                    healthy: true,
                    active_profile_hash: profile_hash,
                    error_code: 0,
                }),
                &mut commands,
            )
            .unwrap();

        runtime
            .handle_input::<16, 16, 2>(
                RuntimeInput::UsbHidInterfaceConnected {
                    interface_id: InterfaceId(2),
                    device_id: DeviceId(2),
                    led_output: Some(KeyboardLedOutputReport::boot_keyboard()),
                },
                &mut commands,
            )
            .unwrap();

        assert!(commands.contains(&RuntimeCommand::DeviceCommand(
            DeviceTaskCommand::ReleaseAll
        )));
        assert!(commands.iter().any(|command| matches!(
            command,
            RuntimeCommand::DeviceCommand(DeviceTaskCommand::ActivateFallback { .. })
        )));

        runtime
            .handle_input::<16, 16, 2>(
                RuntimeInput::DeviceUsbState(crate::interchip::UsbState {
                    attached: true,
                    configured: true,
                    fallback_active: true,
                    healthy: true,
                    active_profile_hash: 0,
                    error_code: 0,
                }),
                &mut commands,
            )
            .unwrap();
        runtime
            .handle_input::<16, 16, 2>(
                RuntimeInput::UsbEndpointIn {
                    device_id: DeviceId(1),
                    report: RawEndpointReport::new(0x81, 1, &[4]).unwrap(),
                    standard: Some(crate::input::InputFrame::Standard(keyboard_input(
                        KeyUsage(4),
                    ))),
                },
                &mut commands,
            )
            .unwrap();
        assert!(matches!(
            commands.as_slice(),
            [RuntimeCommand::DeviceCommand(
                DeviceTaskCommand::StandardReport { .. }
            )]
        ));

        runtime
            .handle_input::<16, 16, 2>(
                RuntimeInput::UsbHidInterfaceDisconnected {
                    interface_id: InterfaceId(2),
                },
                &mut commands,
            )
            .unwrap();
        assert!(commands.iter().any(|command| matches!(
            command,
            RuntimeCommand::DeviceCommand(DeviceTaskCommand::ActivateMirror(ActivateProfile {
                profile_hash: value,
                ..
            })) if *value == profile_hash
        )));
    }

    #[cfg(feature = "dual-s3-wired")]
    #[test]
    fn device_reboot_keeps_wired_inactive_until_saved_mirror_is_restored() {
        let mut runtime = BridgeRuntime::<4, 1>::new(0);
        let mut commands = heapless::Vec::<RuntimeCommand, 16>::new();
        let candidate = MirrorCandidateId(0);
        let profile_hash = 0x4455_6677;
        runtime
            .handle_input::<16, 16, 2>(
                RuntimeInput::MirrorCandidateRegistered {
                    candidate,
                    stable_id: MirrorStableId::synthetic(profile_hash),
                    profile_hash: Some(profile_hash),
                    synthetic: true,
                    source_device: None,
                },
                &mut commands,
            )
            .unwrap();
        runtime
            .handle_input::<16, 16, 2>(
                RuntimeInput::DeviceProfileResult(ProfileResult {
                    transfer_id: 1,
                    profile_hash,
                    status: ProfileResultStatus::Accepted,
                    reject_reason: 0,
                    detail: 0,
                }),
                &mut commands,
            )
            .unwrap();
        runtime
            .handle_input::<16, 16, 2>(
                management_request(ManagementCommand::SetMirrorTarget(candidate), 1),
                &mut commands,
            )
            .unwrap();

        runtime
            .handle_input::<16, 16, 2>(
                RuntimeInput::DeviceUsbState(crate::interchip::UsbState {
                    attached: true,
                    configured: true,
                    fallback_active: true,
                    healthy: true,
                    active_profile_hash: 0,
                    error_code: 0,
                }),
                &mut commands,
            )
            .unwrap();
        assert_eq!(runtime.bridge.state().output_target.active, None);
        assert!(commands.iter().any(|command| matches!(
            command,
            RuntimeCommand::DeviceCommand(DeviceTaskCommand::ActivateMirror(ActivateProfile {
                profile_hash: value,
                ..
            })) if *value == profile_hash
        )));

        runtime
            .handle_input::<16, 16, 2>(
                RuntimeInput::BridgeEvent(BridgeEvent::WiredAvailabilityChanged {
                    availability: OutputTargetAvailability::Ready,
                }),
                &mut commands,
            )
            .unwrap();
        assert_eq!(runtime.bridge.state().output_target.active, None);

        runtime
            .handle_input::<16, 16, 2>(
                RuntimeInput::DeviceUsbState(crate::interchip::UsbState {
                    attached: true,
                    configured: true,
                    fallback_active: false,
                    healthy: true,
                    active_profile_hash: profile_hash,
                    error_code: 0,
                }),
                &mut commands,
            )
            .unwrap();
        assert_eq!(
            runtime.bridge.state().output_target.active,
            Some(OutputTarget::Wired)
        );
    }

    #[test]
    fn management_rejects_invalid_or_destructive_slot_requests() {
        let mut runtime = BridgeRuntime::<4, 1>::new(0);
        let mut commands = heapless::Vec::<RuntimeCommand, 12>::new();

        runtime
            .handle_input::<12, 12, 2>(
                management_request(ManagementCommand::SelectHost(HostId(0)), 1),
                &mut commands,
            )
            .unwrap();
        assert_eq!(
            management_response(&commands).result,
            ManagementResult::InvalidHost
        );

        runtime
            .handle_event::<12, 12>(
                BridgeEvent::HostSecurityChanged {
                    host_id: HostId(1),
                    encrypted: true,
                    bonded: true,
                    bond: None,
                },
                &mut commands,
            )
            .unwrap();
        runtime
            .handle_input::<12, 12, 2>(
                management_request(ManagementCommand::StartPairing(HostId(1)), 2),
                &mut commands,
            )
            .unwrap();
        assert_eq!(
            management_response(&commands).result,
            ManagementResult::HostAlreadyBonded
        );
    }

    #[test]
    fn management_reports_usb_devices_interfaces_and_keyboards() {
        let mut runtime = BridgeRuntime::<4, 4>::new(0);
        let mut commands = heapless::Vec::<RuntimeCommand, 12>::new();
        runtime
            .register_usb_hid_interface::<12, 12>(
                InterfaceId(1),
                DeviceId(1),
                Some(KeyboardLedOutputReport::boot_keyboard()),
                &mut commands,
            )
            .unwrap();
        runtime
            .register_usb_hid_interface::<12, 12>(InterfaceId(2), DeviceId(1), None, &mut commands)
            .unwrap();
        runtime
            .register_usb_hid_interface::<12, 12>(InterfaceId(3), DeviceId(2), None, &mut commands)
            .unwrap();
        runtime
            .handle_input::<12, 12, 2>(
                management_request(ManagementCommand::GetStatus, 8),
                &mut commands,
            )
            .unwrap();

        assert_eq!(
            management_status(&commands).usb,
            ManagementUsbStatus {
                device_count: 2,
                interface_count: 3,
                keyboard_count: 1,
            }
        );
    }

    #[test]
    fn management_host_name_is_returned_and_persisted() {
        let mut runtime = BridgeRuntime::<4, 1>::new(4);
        let mut commands = heapless::Vec::<RuntimeCommand, 12>::new();
        runtime
            .handle_event::<12, 12>(
                BridgeEvent::HostConnected { host_id: HostId(2) },
                &mut commands,
            )
            .unwrap();
        let name = ManagementHostName::from_ascii("Work laptop").unwrap();
        runtime
            .handle_input::<12, 12, 2>(
                management_request(
                    ManagementCommand::SetHostName {
                        host_id: HostId(2),
                        name,
                    },
                    9,
                ),
                &mut commands,
            )
            .unwrap();
        assert!(commands.iter().any(|command| matches!(
            command,
            RuntimeCommand::PersistStorage {
                priority: StoragePersistPriority::Critical
            }
        )));
        let snapshot = runtime.storage_state().unwrap();
        assert_eq!(
            snapshot
                .hosts()
                .iter()
                .find(|host| host.host_id == HostId(2))
                .map(|host| host.name.as_bytes()),
            Some(b"Work laptop".as_slice())
        );

        runtime
            .handle_input::<12, 12, 2>(
                management_request(ManagementCommand::GetHostInfo(HostId(2)), 10),
                &mut commands,
            )
            .unwrap();
        assert_eq!(
            management_response(&commands).payload,
            ManagementResponsePayload::HostInfo(ManagementHostInfo {
                host_id: HostId(2),
                status: ManagementHostStatus {
                    known: true,
                    connected: true,
                    encrypted: false,
                    bonded: false,
                },
                name,
                name_source: 2,
            })
        );
    }

    #[test]
    fn input_event_becomes_ble_notify_command() {
        let mut runtime = ready_runtime();
        let mut commands = heapless::Vec::<RuntimeCommand, 8>::new();

        runtime
            .handle_event::<8, 8>(
                BridgeEvent::InputFrame(crate::input::InputFrame::Standard(keyboard_input(
                    KeyUsage(0x04),
                ))),
                &mut commands,
            )
            .unwrap();

        assert_eq!(
            commands.as_slice(),
            &[RuntimeCommand::BleCommand(BleTaskCommand::Notify {
                host_id: HostId(1),
                report: BleHidReport::Keyboard(
                    BleKeyboard6KroReport::from_visible_state(
                        &runtime
                            .bridge()
                            .state()
                            .input
                            .keyboard
                            .visible_against(&runtime.bridge().state().suppression.keyboard)
                    )
                    .report
                ),
                reason: NotifyReason::Input,
            })]
        );
    }

    #[test]
    fn host_led_change_becomes_usb_keyboard_led_write_command() {
        let mut runtime = ready_runtime();
        let mut commands = heapless::Vec::<RuntimeCommand, 8>::new();
        runtime
            .register_usb_hid_interface::<8, 8>(
                InterfaceId(1),
                DeviceId(7),
                Some(KeyboardLedOutputReport::boot_keyboard()),
                &mut commands,
            )
            .unwrap();
        commands.clear();

        runtime
            .handle_event::<8, 8>(
                BridgeEvent::HostKeyboardLedChanged {
                    host_id: HostId(1),
                    leds: KeyboardLedState::CAPS_LOCK | KeyboardLedState::SCROLL_LOCK,
                },
                &mut commands,
            )
            .unwrap();

        let RuntimeCommand::UsbKeyboardLedWrite {
            interface_id,
            device_id,
            bytes,
        } = &commands[0]
        else {
            panic!("expected USB LED write command");
        };
        assert_eq!(*interface_id, InterfaceId(1));
        assert_eq!(*device_id, DeviceId(7));
        assert_eq!(bytes.as_slice(), &[0b0000_0110]);
    }

    #[test]
    fn disconnected_usb_input_bus_suspends_after_the_idle_delay_and_resumes_on_connect() {
        let mut runtime = BridgeRuntime::<2, 1>::new(0);
        let mut commands = heapless::Vec::<RuntimeCommand, 8>::new();

        runtime
            .handle_input::<8, 8, 2>(
                RuntimeInput::UsbHidInterfaceConnected {
                    interface_id: InterfaceId(1),
                    device_id: DeviceId(7),
                    led_output: None,
                },
                &mut commands,
            )
            .unwrap();
        assert!(
            !commands
                .iter()
                .any(|command| matches!(command, RuntimeCommand::SetUsbHostBusState(_)))
        );

        runtime
            .handle_input::<8, 8, 2>(
                RuntimeInput::Tick {
                    now_ms: crate::usb_hid::power::USB_HOST_SUSPEND_DELAY_MS - 1,
                },
                &mut commands,
            )
            .unwrap();
        assert!(commands.is_empty());

        runtime
            .handle_input::<8, 8, 2>(
                RuntimeInput::Tick {
                    now_ms: crate::usb_hid::power::USB_HOST_SUSPEND_DELAY_MS,
                },
                &mut commands,
            )
            .unwrap();
        assert_eq!(
            commands.as_slice(),
            &[RuntimeCommand::SetUsbHostBusState(
                crate::usb_hid::power::UsbHostBusState::Suspended
            )]
        );
        let mut queues = RuntimeCommandQueues::<1, 1, 1, 1>::new();
        queues.dispatch_from(commands.as_slice()).unwrap();
        assert_eq!(
            queues.usb_host.as_slice(),
            &[UsbHostTaskCommand::SetBusState(
                crate::usb_hid::power::UsbHostBusState::Suspended
            )]
        );

        runtime
            .handle_input::<8, 8, 2>(
                RuntimeInput::BridgeEvent(BridgeEvent::HostConnected { host_id: HostId(1) }),
                &mut commands,
            )
            .unwrap();
        assert!(commands.contains(&RuntimeCommand::SetUsbHostBusState(
            crate::usb_hid::power::UsbHostBusState::Running
        )));
    }

    #[cfg(feature = "dual-s3-wired")]
    #[test]
    fn a_wired_transport_in_session_setup_resumes_the_usb_input_bus() {
        let mut runtime = BridgeRuntime::<2, 1>::new(0);
        let mut commands = heapless::Vec::<RuntimeCommand, 8>::new();
        runtime
            .handle_input::<8, 8, 2>(
                RuntimeInput::UsbHidInterfaceConnected {
                    interface_id: InterfaceId(1),
                    device_id: DeviceId(7),
                    led_output: None,
                },
                &mut commands,
            )
            .unwrap();
        runtime
            .handle_input::<8, 8, 2>(
                RuntimeInput::Tick {
                    now_ms: crate::usb_hid::power::USB_HOST_SUSPEND_DELAY_MS,
                },
                &mut commands,
            )
            .unwrap();

        runtime
            .handle_input::<8, 8, 2>(
                RuntimeInput::BridgeEvent(BridgeEvent::WiredAvailabilityChanged {
                    availability: OutputTargetAvailability::ConnectedNotReady,
                }),
                &mut commands,
            )
            .unwrap();

        assert!(commands.contains(&RuntimeCommand::SetUsbHostBusState(
            crate::usb_hid::power::UsbHostBusState::Running
        )));
    }

    #[test]
    fn host_led_change_fans_out_to_all_registered_usb_interfaces() {
        let mut runtime = BridgeRuntime::<2, 4>::new(0);
        let mut commands = heapless::Vec::<RuntimeCommand, 16>::new();

        runtime
            .handle_event::<16, 16>(
                BridgeEvent::SwitchTarget { target: HostId(1) },
                &mut commands,
            )
            .unwrap();
        runtime
            .handle_event::<16, 16>(
                BridgeEvent::HostConnected { host_id: HostId(1) },
                &mut commands,
            )
            .unwrap();
        runtime
            .handle_event::<16, 16>(
                BridgeEvent::HostSecurityChanged {
                    host_id: HostId(1),
                    encrypted: true,
                    bonded: true,
                    bond: None,
                },
                &mut commands,
            )
            .unwrap();

        for device_id in 1..=4 {
            runtime
                .register_usb_hid_interface::<16, 16>(
                    InterfaceId(device_id),
                    DeviceId(device_id),
                    Some(KeyboardLedOutputReport::boot_keyboard()),
                    &mut commands,
                )
                .unwrap();
        }
        commands.clear();

        runtime
            .handle_event::<16, 16>(
                BridgeEvent::HostKeyboardLedChanged {
                    host_id: HostId(1),
                    leds: KeyboardLedState::CAPS_LOCK,
                },
                &mut commands,
            )
            .unwrap();

        let usb_commands = commands
            .iter()
            .filter(|command| matches!(command, RuntimeCommand::UsbKeyboardLedWrite { .. }))
            .count();
        assert_eq!(usb_commands, 4);
    }

    #[test]
    fn target_switch_persists_snapshot_with_incremented_generation() {
        let mut runtime = BridgeRuntime::<2, 1>::new(41);
        let mut commands = heapless::Vec::<RuntimeCommand, 8>::new();

        runtime
            .handle_event::<8, 8>(
                BridgeEvent::SwitchTarget { target: HostId(2) },
                &mut commands,
            )
            .unwrap();

        assert_eq!(runtime.storage_generation(), 42);
        assert_eq!(
            runtime.storage_state().unwrap().last_active_host,
            Some(HostId(2))
        );
        assert!(commands.iter().any(|command| {
            matches!(
                command,
                RuntimeCommand::PersistStorage {
                    priority: StoragePersistPriority::Lazy
                }
            )
        }));
    }

    #[test]
    fn missing_usb_keyboard_registration_is_an_explicit_error() {
        let mut runtime = ready_runtime();
        let mut commands = heapless::Vec::<RuntimeCommand, 8>::new();

        let err = runtime
            .handle_event::<8, 8>(
                BridgeEvent::UsbHidInterfaceConnected {
                    interface_id: InterfaceId(9),
                    device_id: DeviceId(99),
                    keyboard_led_sink: true,
                },
                &mut commands,
            )
            .unwrap_err();

        assert_eq!(
            err,
            RuntimeError::UsbHidInterfaceNotRegistered {
                interface_id: InterfaceId(9)
            }
        );
    }

    #[test]
    fn ble_cccd_write_event_is_applied_through_runtime_and_persisted() {
        let mut runtime = BridgeRuntime::<2, 1>::new(10);
        let mut commands = heapless::Vec::<RuntimeCommand, 8>::new();

        runtime
            .handle_ble_host_event::<8, 8, 2>(
                HostId(1),
                BleHostAdapterEvent::GattWrite {
                    encrypted: true,
                    attribute: BleHidAttribute::KeyboardInputCccd,
                    data: &[0x01, 0x00],
                },
                &mut commands,
            )
            .unwrap();

        assert!(!runtime.bridge().can_send(HostId(1), ReportKind::Keyboard));
        assert_eq!(runtime.storage_generation(), 11);
        assert!(runtime.storage_state().unwrap().hosts()[0].keyboard_cccd_enabled);
        assert!(commands.iter().any(|command| {
            matches!(
                command,
                RuntimeCommand::PersistStorage {
                    priority: StoragePersistPriority::Normal
                }
            )
        }));
    }

    #[test]
    fn clearing_host_persists_snapshot_as_critical() {
        let mut runtime = ready_runtime();
        let mut commands = heapless::Vec::<RuntimeCommand, 8>::new();
        let next_generation = runtime.storage_generation().wrapping_add(1);

        runtime
            .handle_event::<8, 8>(BridgeEvent::ClearHost { host_id: HostId(1) }, &mut commands)
            .unwrap();

        assert_eq!(runtime.storage_state().unwrap().generation, next_generation);
        assert!(commands.iter().any(|command| {
            matches!(
                command,
                RuntimeCommand::PersistStorage {
                    priority: StoragePersistPriority::Critical
                }
            )
        }));
    }

    #[test]
    fn ble_keyboard_output_write_event_drives_usb_led_command_through_runtime() {
        let mut runtime = ready_runtime();
        let mut commands = heapless::Vec::<RuntimeCommand, 8>::new();
        runtime
            .register_usb_hid_interface::<8, 8>(
                InterfaceId(1),
                DeviceId(7),
                Some(KeyboardLedOutputReport::boot_keyboard()),
                &mut commands,
            )
            .unwrap();
        commands.clear();

        runtime
            .handle_ble_host_event::<8, 8, 2>(
                HostId(1),
                BleHostAdapterEvent::GattWrite {
                    encrypted: true,
                    attribute: BleHidAttribute::BootKeyboardOutputReport,
                    data: &[0b0000_0011],
                },
                &mut commands,
            )
            .unwrap();

        assert_eq!(
            commands.as_slice(),
            &[RuntimeCommand::UsbKeyboardLedWrite {
                interface_id: InterfaceId(1),
                device_id: DeviceId(7),
                bytes: KeyboardLedOutputReport::boot_keyboard()
                    .build(KeyboardLedState::NUM_LOCK | KeyboardLedState::CAPS_LOCK)
                    .unwrap(),
            }]
        );
    }

    #[test]
    fn runtime_input_handles_usb_registration_ble_write_and_storage_restore() {
        let mut runtime = ready_runtime();
        let mut commands = heapless::Vec::<RuntimeCommand, 8>::new();

        runtime
            .handle_input::<8, 8, 2>(
                RuntimeInput::UsbHidInterfaceConnected {
                    interface_id: InterfaceId(1),
                    device_id: DeviceId(7),
                    led_output: Some(KeyboardLedOutputReport::boot_keyboard()),
                },
                &mut commands,
            )
            .unwrap();
        assert_eq!(
            commands.as_slice(),
            &[RuntimeCommand::UsbKeyboardLedWrite {
                interface_id: InterfaceId(1),
                device_id: DeviceId(7),
                bytes: KeyboardLedOutputReport::boot_keyboard()
                    .build(KeyboardLedState::empty())
                    .unwrap(),
            }]
        );

        runtime
            .handle_input::<8, 8, 2>(
                RuntimeInput::BleHostEvent {
                    host_id: HostId(1),
                    event: BleHostAdapterEvent::GattWrite {
                        encrypted: true,
                        attribute: BleHidAttribute::BootKeyboardOutputReport,
                        data: &[0b0000_0010],
                    },
                },
                &mut commands,
            )
            .unwrap();
        assert!(matches!(
            commands.as_slice(),
            [RuntimeCommand::UsbKeyboardLedWrite {
                interface_id: InterfaceId(1),
                device_id: DeviceId(7),
                ..
            }]
        ));

        let mut storage = StorageState::new(77);
        storage.last_active_host = Some(HostId(1));
        runtime
            .handle_input::<8, 8, 2>(RuntimeInput::RestoreStorage(&storage), &mut commands)
            .unwrap();
        assert_eq!(runtime.storage_generation(), 77);
        assert_eq!(
            commands.as_slice(),
            &[RuntimeCommand::ApplyEffect(RuntimeEffect::SetLogLevel(2))]
        );
    }

    #[test]
    fn runtime_input_handles_plain_bridge_control_event() {
        let mut runtime = BridgeRuntime::<2, 1>::new(0);
        let mut commands = heapless::Vec::<RuntimeCommand, 8>::new();

        runtime
            .handle_input::<8, 8, 2>(
                RuntimeInput::BridgeEvent(BridgeEvent::SwitchTarget { target: HostId(2) }),
                &mut commands,
            )
            .unwrap();

        assert!(commands.iter().any(|command| {
            matches!(
                command,
                RuntimeCommand::StatusChanged(StatusSnapshot {
                    active_host: Some(HostId(2)),
                    pairing_host: None,
                    ..
                })
            )
        }));
    }

    #[test]
    fn empty_device_can_persist_global_settings_without_a_phantom_active_host() {
        let mut runtime = BridgeRuntime::<2, 1>::new(0);
        let mut commands = heapless::Vec::<RuntimeCommand, 8>::new();
        let restored = crate::runtime::bootstrap::storage_with_default_target(
            &StorageState::new(0),
            HostId(1),
        );

        runtime
            .restore_storage_state::<8>(&restored, &mut commands)
            .unwrap();
        runtime.global_settings.auto_reconnect = false;

        let snapshot = runtime.storage_state().unwrap();
        assert!(!snapshot.global_settings.auto_reconnect);
        assert_eq!(snapshot.last_active_host, None);
        assert!(snapshot.hosts().is_empty());
        snapshot.validate().unwrap();
    }

    #[test]
    fn pairing_mode_event_becomes_ble_control_command() {
        let mut runtime = BridgeRuntime::<2, 1>::new(0);
        let mut commands = heapless::Vec::<RuntimeCommand, 8>::new();

        runtime
            .handle_input::<8, 8, 2>(
                RuntimeInput::BridgeEvent(BridgeEvent::EnterPairingMode { host_id: HostId(2) }),
                &mut commands,
            )
            .unwrap();

        assert!(commands.iter().any(|command| matches!(
            command,
            RuntimeCommand::BleCommand(BleTaskCommand::AllowPairing { host_id: HostId(2) })
        )));
    }

    #[cfg(not(feature = "dual-s3-wired"))]
    #[test]
    fn button_intent_cycles_to_next_connected_target_in_runtime() {
        let mut runtime = BridgeRuntime::<3, 1>::new(0);
        let mut commands = heapless::Vec::<RuntimeCommand, 8>::new();

        runtime
            .handle_input::<8, 8, 2>(
                RuntimeInput::BridgeEvent(BridgeEvent::HostConnected { host_id: HostId(1) }),
                &mut commands,
            )
            .unwrap();
        runtime
            .handle_input::<8, 8, 2>(
                RuntimeInput::BridgeEvent(BridgeEvent::HostConnected { host_id: HostId(3) }),
                &mut commands,
            )
            .unwrap();
        runtime
            .handle_input::<8, 8, 2>(
                RuntimeInput::BridgeEvent(BridgeEvent::SwitchTarget { target: HostId(1) }),
                &mut commands,
            )
            .unwrap();

        runtime
            .handle_input::<8, 8, 2>(
                RuntimeInput::ButtonIntent {
                    intent: ButtonIntent::NextConnectedTarget,
                    now_ms: 100,
                },
                &mut commands,
            )
            .unwrap();

        assert!(commands.is_empty());
        runtime
            .handle_input::<8, 8, 2>(RuntimeInput::Tick { now_ms: 119 }, &mut commands)
            .unwrap();
        assert!(commands.is_empty());
        runtime
            .handle_input::<8, 8, 2>(RuntimeInput::Tick { now_ms: 120 }, &mut commands)
            .unwrap();

        assert!(commands.iter().any(|command| {
            matches!(
                command,
                RuntimeCommand::StatusChanged(StatusSnapshot {
                    active_host: Some(HostId(3)),
                    ..
                })
            )
        }));
    }

    #[cfg(feature = "dual-s3-wired")]
    #[test]
    fn button_intent_cycles_wired_and_only_ready_ble_targets() {
        let mut runtime = BridgeRuntime::<4, 1>::new(0);
        let mut commands = heapless::Vec::<RuntimeCommand, 16>::new();
        runtime
            .handle_event::<16, 16>(
                BridgeEvent::WiredAvailabilityChanged {
                    availability: crate::output_target::OutputTargetAvailability::Ready,
                },
                &mut commands,
            )
            .unwrap();
        for host_id in [HostId(1), HostId(3)] {
            for event in [
                BridgeEvent::HostConnected { host_id },
                BridgeEvent::HostSecurityChanged {
                    host_id,
                    encrypted: true,
                    bonded: true,
                    bond: None,
                },
                BridgeEvent::CccdChanged {
                    host_id,
                    report: ReportKind::Keyboard,
                    enabled: true,
                },
            ] {
                runtime
                    .handle_event::<16, 16>(event, &mut commands)
                    .unwrap();
            }
        }

        for expected in [
            OutputTarget::Ble(HostId(1)),
            OutputTarget::Ble(HostId(3)),
            OutputTarget::Wired,
        ] {
            runtime
                .handle_input::<16, 16, 2>(
                    RuntimeInput::ButtonIntent {
                        intent: ButtonIntent::NextConnectedTarget,
                        now_ms: 100,
                    },
                    &mut commands,
                )
                .unwrap();
            assert_eq!(runtime.bridge().state().output_target.selected, expected);
        }
    }

    #[cfg(feature = "dual-s3-wired")]
    #[test]
    fn button_intent_cycles_linked_wired_and_ble_routes_as_one_computer() {
        let mut runtime = BridgeRuntime::<4, 1>::new(0);
        let mut commands = heapless::Vec::<RuntimeCommand, 16>::new();
        runtime
            .handle_event::<16, 16>(
                BridgeEvent::WiredAvailabilityChanged {
                    availability: crate::output_target::OutputTargetAvailability::Ready,
                },
                &mut commands,
            )
            .unwrap();
        for host_id in [HostId(1), HostId(2)] {
            for event in [
                BridgeEvent::HostConnected { host_id },
                BridgeEvent::HostSecurityChanged {
                    host_id,
                    encrypted: true,
                    bonded: true,
                    bond: None,
                },
                BridgeEvent::CccdChanged {
                    host_id,
                    report: ReportKind::Keyboard,
                    enabled: true,
                },
            ] {
                runtime
                    .handle_event::<16, 16>(event, &mut commands)
                    .unwrap();
            }
        }
        runtime
            .handle_input::<16, 16, 2>(
                management_request(
                    ManagementCommand::SetWiredHostLink {
                        ble_host: Some(HostId(1)),
                    },
                    1,
                ),
                &mut commands,
            )
            .unwrap();
        assert!(
            commands
                .iter()
                .any(|command| matches!(command, RuntimeCommand::PersistStorage { .. }))
        );
        assert_eq!(
            runtime
                .storage_state()
                .unwrap()
                .presentation
                .wired_ble_host
                .map(|slot| slot.get()),
            Some(1),
        );

        for expected in [OutputTarget::Ble(HostId(2)), OutputTarget::Wired] {
            runtime
                .handle_input::<16, 16, 2>(
                    RuntimeInput::ButtonIntent {
                        intent: ButtonIntent::NextConnectedTarget,
                        now_ms: 100,
                    },
                    &mut commands,
                )
                .unwrap();
            assert_eq!(runtime.bridge().state().output_target.selected, expected);
        }
    }

    fn attach_input_profile(
        runtime: &mut BridgeRuntime<2, 2>,
        device_id: DeviceId,
        interface_id: InterfaceId,
        instance_hash: u64,
        flags: u8,
    ) -> InputProfileId {
        let mut commands = heapless::Vec::<RuntimeCommand, 16>::new();
        runtime
            .handle_input::<16, 16, 2>(
                RuntimeInput::UsbHidInterfaceConnected {
                    interface_id,
                    device_id,
                    led_output: None,
                },
                &mut commands,
            )
            .unwrap();
        runtime
            .handle_input::<16, 16, 2>(
                RuntimeInput::UsbDeviceMetadataUpdated {
                    device_id,
                    vendor_id: 0x1234,
                    product_id: 0xabcd,
                    instance_hash,
                    name: FixedName::empty(),
                    flags,
                },
                &mut commands,
            )
            .unwrap();
        runtime.input_profile_for_device(device_id).unwrap()
    }

    #[test]
    fn composite_interfaces_share_one_input_profile_and_transform_before_aggregation() {
        let mut runtime = BridgeRuntime::<2, 2>::new(0);
        let first = attach_input_profile(&mut runtime, DeviceId(1), InterfaceId(1), 7, 0x02);
        let second = attach_input_profile(&mut runtime, DeviceId(1), InterfaceId(2), 7, 0x02);
        assert_eq!(first, second);
        let settings = &mut runtime.input_profiles.get_mut(first).unwrap().settings;
        settings.key_corrections[0] = crate::key_mapping::KeyRemap {
            from: KeyUsage(4),
            to: KeyUsage(5),
        };

        let mut frame = keyboard_input(KeyUsage(4));
        frame.interface_id = InterfaceId(2);
        let mut input = crate::input::InputFrame::Standard(frame);
        runtime.transform_input_frame(&mut input);
        let crate::input::InputFrame::Standard(frame) = input else {
            panic!()
        };
        assert_eq!(frame.keyboard.unwrap().keys_down(), &[KeyUsage(5)]);
    }

    #[cfg(feature = "dual-s3-wired")]
    #[test]
    fn wired_fast_input_matches_runtime_transforms_and_commits_the_same_state() {
        let mut fast = BridgeRuntime::<2, 2>::new(0);
        let mut commands = heapless::Vec::<RuntimeCommand, 16>::new();
        fast.handle_input::<16, 16, 2>(
            management_request(
                ManagementCommand::SelectOutputTarget(ManagementOutputTarget::Wired),
                0,
            ),
            &mut commands,
        )
        .unwrap();
        fast.handle_input::<16, 16, 2>(
            RuntimeInput::DeviceUsbState(crate::interchip::UsbState {
                attached: true,
                configured: true,
                fallback_active: true,
                healthy: true,
                active_profile_hash: 0,
                error_code: 0,
            }),
            &mut commands,
        )
        .unwrap();
        fast.handle_event::<16, 16>(
            BridgeEvent::WiredAvailabilityChanged {
                availability: OutputTargetAvailability::Ready,
            },
            &mut commands,
        )
        .unwrap();
        let profile = attach_input_profile(&mut fast, DeviceId(1), InterfaceId(1), 9, 0x02);
        let settings = &mut fast.input_profiles.get_mut(profile).unwrap().settings;
        settings.key_corrections[0] = crate::key_mapping::KeyRemap {
            from: KeyUsage(4),
            to: KeyUsage(5),
        };
        settings.target_switch_shortcut = crate::settings::KeyboardShortcut::new(
            crate::input::ModifierState::LEFT_CTRL,
            KeyUsage(0x0e),
        )
        .unwrap();
        fast.wired_mapping.key_remaps[0] = crate::key_mapping::KeyRemap {
            from: KeyUsage(5),
            to: KeyUsage(6),
        };

        let mut ordinary = fast.clone();
        let mut frame = keyboard_input(KeyUsage(4));
        let pressed = frame.clone();
        frame.keyboard = Some(crate::input::KeyboardFrame::new(
            crate::input::ModifierState::empty(),
        ));
        for (standard, expected_keys) in [(pressed, &[KeyUsage(6)][..]), (frame, &[][..])] {
            let input = crate::input::InputFrame::Standard(standard);
            let actual = fast.try_wired_fast_input(&input).unwrap().unwrap();
            let mut ble = heapless::Vec::<_, 3>::new();
            let mut device = heapless::Vec::<_, 3>::new();
            ordinary
                .handle_realtime_input_frame_in_place(input, &mut ble, &mut device)
                .unwrap();
            assert_eq!(ble.len(), 0);
            assert_eq!(actual.len(), device.len());
            for (report, command) in actual.iter().zip(device) {
                assert_eq!(
                    command,
                    DeviceTaskCommand::StandardReport {
                        report: report.report,
                        reason: report.reason
                    }
                );
            }
            assert_eq!(fast, ordinary);
            assert_eq!(fast.bridge.state().input.keyboard.keys(), expected_keys);
        }

        let mut shortcut = keyboard_input(KeyUsage(0x0e));
        let mut keyboard = crate::input::KeyboardFrame::new(crate::input::ModifierState::LEFT_CTRL);
        keyboard.push_key(KeyUsage(0x0e)).unwrap();
        shortcut.keyboard = Some(keyboard);
        assert_eq!(
            fast.try_wired_fast_input(&crate::input::InputFrame::Standard(shortcut))
                .unwrap(),
            None
        );
        assert_eq!(fast, ordinary);

        let input = crate::input::InputFrame::Standard(keyboard_input(KeyUsage(4)));
        assert!(fast.try_wired_fast_input(&input).unwrap().is_some());
        assert_eq!(fast.bridge.state().input.keyboard.keys(), &[KeyUsage(6)]);

        fast.handle_input::<16, 16, 2>(
            management_request(
                ManagementCommand::SetSetting {
                    id: SettingId::DestinationKeyboardLayout,
                    target: SettingTarget::Destination(OutputTarget::Wired),
                    value: crate::key_mapping::HostKeyboardLayout::Us as i32,
                },
                10,
            ),
            &mut commands,
        )
        .unwrap();
        assert!(commands.iter().any(|command| matches!(
            command,
            RuntimeCommand::DeviceCommand(DeviceTaskCommand::StandardReport {
                report: crate::reports::StandardHidReport::Keyboard(report),
                reason: NotifyReason::UsbDeviceRemovedRelease,
            }) if report.as_bytes() == &[0; 8]
        )));
        assert_eq!(
            fast.storage_state().unwrap().wired_mapping.keyboard_layout,
            crate::key_mapping::HostKeyboardLayout::Us
        );
        assert_eq!(fast.try_wired_fast_input(&input).unwrap(), None);
        fast.handle_realtime_input_frame_in_place(
            input.clone(),
            &mut heapless::Vec::<_, 3>::new(),
            &mut heapless::Vec::<_, 3>::new(),
        )
        .unwrap();
        assert!(fast.bridge.state().input.keyboard.keys().is_empty());

        fast.unregister_usb_device::<16, 16>(InterfaceId(1), &mut commands)
            .unwrap();
        attach_input_profile(&mut fast, DeviceId(1), InterfaceId(1), 9, 0x02);
        assert!(fast.try_wired_fast_input(&input).unwrap().is_some());
        assert_eq!(fast.bridge.state().input.keyboard.keys(), &[KeyUsage(6)]);

        fast.presentation_transition_pending = true;
        assert!(!fast.wired_fast_input_ready());
    }

    #[test]
    fn keyboard_mapping_combines_physical_layout_with_active_destination() {
        let mut runtime = BridgeRuntime::<2, 2>::new(0);
        let mut commands = heapless::Vec::<RuntimeCommand, 16>::new();
        for event in [
            BridgeEvent::HostConnected { host_id: HostId(1) },
            BridgeEvent::HostSecurityChanged {
                host_id: HostId(1),
                encrypted: true,
                bonded: true,
                bond: None,
            },
            BridgeEvent::CccdChanged {
                host_id: HostId(1),
                report: ReportKind::Keyboard,
                enabled: true,
            },
            BridgeEvent::SwitchTarget { target: HostId(1) },
        ] {
            runtime
                .handle_event::<16, 16>(event, &mut commands)
                .unwrap();
        }
        #[cfg(feature = "dual-s3-wired")]
        runtime
            .handle_event::<16, 16>(
                BridgeEvent::SelectOutputTarget {
                    target: OutputTarget::Ble(HostId(1)),
                },
                &mut commands,
            )
            .unwrap();
        let profile = attach_input_profile(&mut runtime, DeviceId(1), InterfaceId(1), 7, 0x02);
        runtime
            .input_profiles
            .get_mut(profile)
            .unwrap()
            .settings
            .physical_layout = crate::key_mapping::PhysicalKeyboardLayout::JapaneseJis;
        runtime
            .bridge
            .host_mapping_mut(HostId(1))
            .unwrap()
            .keyboard_layout = crate::key_mapping::HostKeyboardLayout::Us;

        let mut input = crate::input::InputFrame::Standard(keyboard_input(KeyUsage(0x89)));
        runtime.transform_input_frame(&mut input);
        let crate::input::InputFrame::Standard(frame) = input else {
            panic!()
        };
        assert_eq!(frame.keyboard.unwrap().keys_down(), &[KeyUsage(0x35)]);
    }

    #[test]
    fn destination_setting_is_persisted_and_releases_current_input() {
        let mut runtime = BridgeRuntime::<2, 2>::new(0);
        let mut commands = heapless::Vec::<RuntimeCommand, 16>::new();
        for event in [
            BridgeEvent::HostConnected { host_id: HostId(1) },
            BridgeEvent::HostSecurityChanged {
                host_id: HostId(1),
                encrypted: true,
                bonded: true,
                bond: None,
            },
            BridgeEvent::CccdChanged {
                host_id: HostId(1),
                report: ReportKind::Keyboard,
                enabled: true,
            },
            BridgeEvent::SwitchTarget { target: HostId(1) },
        ] {
            runtime
                .handle_event::<16, 16>(event, &mut commands)
                .unwrap();
        }
        attach_input_profile(&mut runtime, DeviceId(1), InterfaceId(1), 8, 0x02);
        runtime
            .handle_input::<16, 16, 2>(
                RuntimeInput::BridgeEvent(BridgeEvent::InputFrame(
                    crate::input::InputFrame::Standard(keyboard_input(KeyUsage(4))),
                )),
                &mut commands,
            )
            .unwrap();

        runtime
            .handle_input::<16, 16, 2>(
                management_request(
                    ManagementCommand::SetSetting {
                        id: SettingId::DestinationKeyboardLayout,
                        target: SettingTarget::Destination(OutputTarget::Ble(HostId(1))),
                        value: 1,
                    },
                    10,
                ),
                &mut commands,
            )
            .unwrap();

        assert!(runtime.bridge.state().input.keyboard.keys().is_empty());
        assert!(commands.iter().any(|command| matches!(
            command,
            RuntimeCommand::PersistStorage {
                priority: StoragePersistPriority::Critical
            }
        )));
        let snapshot = runtime.storage_state().unwrap();
        assert_eq!(
            snapshot.hosts()[0].mapping.keyboard_layout,
            crate::key_mapping::HostKeyboardLayout::Us
        );

        runtime
            .handle_input::<16, 16, 2>(
                RuntimeInput::BridgeEvent(BridgeEvent::InputFrame(
                    crate::input::InputFrame::Standard(keyboard_input(KeyUsage(4))),
                )),
                &mut commands,
            )
            .unwrap();
        assert!(runtime.bridge.state().input.keyboard.keys().is_empty());

        let mut released = keyboard_input(KeyUsage(4));
        released.keyboard = Some(KeyboardFrame::new(ModifierState::empty()));
        runtime
            .handle_input::<16, 16, 2>(
                RuntimeInput::BridgeEvent(BridgeEvent::InputFrame(
                    crate::input::InputFrame::Standard(released),
                )),
                &mut commands,
            )
            .unwrap();
        runtime
            .handle_input::<16, 16, 2>(
                RuntimeInput::BridgeEvent(BridgeEvent::InputFrame(
                    crate::input::InputFrame::Standard(keyboard_input(KeyUsage(4))),
                )),
                &mut commands,
            )
            .unwrap();
        assert_eq!(runtime.bridge.state().input.keyboard.keys(), &[KeyUsage(4)]);
    }

    #[test]
    fn unchanged_destination_metadata_does_not_write_flash() {
        let mut runtime = BridgeRuntime::<2, 2>::new(0);
        let mut commands = heapless::Vec::<RuntimeCommand, 8>::new();
        runtime
            .handle_event::<8, 8>(
                BridgeEvent::HostConnected { host_id: HostId(1) },
                &mut commands,
            )
            .unwrap();
        commands.clear();

        runtime
            .handle_input::<8, 8, 2>(
                management_request(
                    ManagementCommand::SetSetting {
                        id: SettingId::DestinationPlatform,
                        target: SettingTarget::Destination(OutputTarget::Ble(HostId(1))),
                        value: crate::key_mapping::HostPlatform::Generic as i32,
                    },
                    11,
                ),
                &mut commands,
            )
            .unwrap();

        assert_eq!(management_response(&commands).result, ManagementResult::Ok);
        assert!(
            !commands
                .iter()
                .any(|command| matches!(command, RuntimeCommand::PersistStorage { .. }))
        );
    }

    #[test]
    fn destination_platform_metadata_does_not_interrupt_current_input() {
        let mut runtime = BridgeRuntime::<2, 2>::new(0);
        let mut commands = heapless::Vec::<RuntimeCommand, 16>::new();
        for event in [
            BridgeEvent::HostConnected { host_id: HostId(1) },
            BridgeEvent::HostSecurityChanged {
                host_id: HostId(1),
                encrypted: true,
                bonded: true,
                bond: None,
            },
            BridgeEvent::CccdChanged {
                host_id: HostId(1),
                report: ReportKind::Keyboard,
                enabled: true,
            },
            BridgeEvent::SwitchTarget { target: HostId(1) },
        ] {
            runtime
                .handle_event::<16, 16>(event, &mut commands)
                .unwrap();
        }
        attach_input_profile(&mut runtime, DeviceId(1), InterfaceId(1), 9, 0x02);
        runtime
            .handle_input::<16, 16, 2>(
                RuntimeInput::BridgeEvent(BridgeEvent::InputFrame(
                    crate::input::InputFrame::Standard(keyboard_input(KeyUsage(4))),
                )),
                &mut commands,
            )
            .unwrap();
        commands.clear();

        runtime
            .handle_input::<16, 16, 2>(
                management_request(
                    ManagementCommand::SetSetting {
                        id: SettingId::DestinationPlatform,
                        target: SettingTarget::Destination(OutputTarget::Ble(HostId(1))),
                        value: crate::key_mapping::HostPlatform::MacOs as i32,
                    },
                    12,
                ),
                &mut commands,
            )
            .unwrap();

        assert_eq!(runtime.bridge.state().input.keyboard.keys(), &[KeyUsage(4)]);
        assert!(
            commands
                .iter()
                .any(|command| matches!(command, RuntimeCommand::PersistStorage { .. }))
        );
    }

    #[cfg(not(feature = "dual-s3-wired"))]
    #[test]
    fn keyboard_shortcut_releases_old_target_and_never_forwards_trigger_chord() {
        let mut runtime = BridgeRuntime::<2, 2>::new(0);
        let mut commands = heapless::Vec::<RuntimeCommand, 16>::new();
        for host_id in [HostId(1), HostId(2)] {
            for event in [
                BridgeEvent::HostConnected { host_id },
                BridgeEvent::HostSecurityChanged {
                    host_id,
                    encrypted: true,
                    bonded: true,
                    bond: None,
                },
                BridgeEvent::CccdChanged {
                    host_id,
                    report: ReportKind::Keyboard,
                    enabled: true,
                },
            ] {
                runtime
                    .handle_event::<16, 16>(event, &mut commands)
                    .unwrap();
            }
        }
        runtime
            .handle_event::<16, 16>(
                BridgeEvent::SwitchTarget { target: HostId(1) },
                &mut commands,
            )
            .unwrap();
        let profile = attach_input_profile(&mut runtime, DeviceId(1), InterfaceId(1), 9, 0x02);
        runtime
            .input_profiles
            .get_mut(profile)
            .unwrap()
            .settings
            .target_switch_shortcut = crate::settings::KeyboardShortcut::new(
            crate::input::ModifierState::LEFT_CTRL,
            KeyUsage(0x0e),
        )
        .unwrap();

        let mut keyboard = crate::input::KeyboardFrame::new(crate::input::ModifierState::LEFT_CTRL);
        keyboard.push_key(KeyUsage(0x0e)).unwrap();
        let mut frame = keyboard_input(KeyUsage(0x0e));
        frame.keyboard = Some(keyboard);
        runtime
            .handle_input::<16, 16, 2>(
                RuntimeInput::BridgeEvent(BridgeEvent::InputFrame(
                    crate::input::InputFrame::Standard(frame),
                )),
                &mut commands,
            )
            .unwrap();

        assert!(commands.iter().all(|command| !matches!(
            command,
            RuntimeCommand::BleCommand(BleTaskCommand::Notify {
                report: BleHidReport::Keyboard(report),
                ..
            }) if *report != BleKeyboard6KroReport::release()
        )));
        runtime
            .handle_input::<16, 16, 2>(RuntimeInput::Tick { now_ms: 20 }, &mut commands)
            .unwrap();
        assert_eq!(
            runtime.bridge.state().hosts.active_target(),
            Some(HostId(2))
        );
        assert!(runtime.bridge.state().input.keyboard.keys().is_empty());
    }

    #[test]
    fn management_status_events_fan_out_to_every_connected_host() {
        let mut snapshot = StatusSnapshot::empty();
        snapshot.connected_hosts = 0b1011;
        let mut hosts = heapless::Vec::<HostId, 4>::new();
        snapshot.for_each_connected_host(|host| hosts.push(host).unwrap());
        assert_eq!(hosts.as_slice(), &[HostId(1), HostId(2), HostId(4)]);
    }

    #[test]
    fn input_setting_change_releases_held_state_and_resets_the_device() {
        let mut runtime = BridgeRuntime::<2, 2>::new(0);
        let mut commands = heapless::Vec::<RuntimeCommand, 16>::new();
        for event in [
            BridgeEvent::HostConnected { host_id: HostId(1) },
            BridgeEvent::HostSecurityChanged {
                host_id: HostId(1),
                encrypted: true,
                bonded: true,
                bond: None,
            },
            BridgeEvent::CccdChanged {
                host_id: HostId(1),
                report: ReportKind::Keyboard,
                enabled: true,
            },
            BridgeEvent::SwitchTarget { target: HostId(1) },
        ] {
            runtime
                .handle_event::<16, 16>(event, &mut commands)
                .unwrap();
        }
        let profile = attach_input_profile(&mut runtime, DeviceId(1), InterfaceId(1), 8, 0x02);
        runtime
            .handle_input::<16, 16, 2>(
                RuntimeInput::BridgeEvent(BridgeEvent::InputFrame(
                    crate::input::InputFrame::Standard(keyboard_input(KeyUsage(4))),
                )),
                &mut commands,
            )
            .unwrap();
        assert_eq!(runtime.bridge.state().input.keyboard.keys(), &[KeyUsage(4)]);

        runtime
            .handle_input::<16, 16, 2>(
                management_request(
                    ManagementCommand::SetSetting {
                        id: SettingId::PhysicalKeyboardLayout,
                        target: SettingTarget::Input(profile),
                        value: 1,
                    },
                    9,
                ),
                &mut commands,
            )
            .unwrap();

        assert!(runtime.bridge.state().input.keyboard.keys().is_empty());
        assert!(commands.iter().any(|command| matches!(
            command,
            RuntimeCommand::BleCommand(BleTaskCommand::Notify {
                report: BleHidReport::Keyboard(report),
                reason: NotifyReason::UsbDeviceRemovedRelease,
                ..
            }) if report == &BleKeyboard6KroReport::release()
        )));
    }

    #[test]
    fn notify_timeout_is_counted_once_in_each_applicable_counter() {
        let mut runtime = BridgeRuntime::<1, 0>::new(0);
        runtime.apply_diagnostics_event(RuntimeDiagnosticsEvent::BleNotifyTimedOut {
            critical_release: true,
        });

        assert_eq!(runtime.diagnostics.ble_notify_failure_count, 1);
        assert_eq!(runtime.counters.ble_notify_timeouts, 1);
        assert_eq!(runtime.counters.critical_release_failures, 1);
        assert_eq!(runtime.counters.ble_notify_dropped, 0);

        runtime.apply_diagnostics_event(RuntimeDiagnosticsEvent::BleNotifyFailed);
        assert_eq!(runtime.diagnostics.ble_notify_failure_count, 2);
        assert_eq!(runtime.counters.ble_notify_dropped, 1);
    }

    #[test]
    fn tick_pending_coalesces_duplicates_and_rearms_after_processing() {
        let pending = RuntimeTickPending::new();
        assert!(pending.try_mark_pending());
        assert!(pending.is_pending());
        for _ in 0..100 {
            assert!(!pending.try_mark_pending());
        }
        pending.mark_processed();
        assert!(pending.try_mark_pending());
    }

    #[test]
    fn runtime_owns_pairing_timeout_from_button_intent() {
        let mut runtime = BridgeRuntime::<2, 1>::new(0);
        let mut commands = heapless::Vec::<RuntimeCommand, 8>::new();

        runtime
            .handle_input::<8, 8, 2>(
                RuntimeInput::BridgeEvent(BridgeEvent::SwitchTarget { target: HostId(2) }),
                &mut commands,
            )
            .unwrap();

        runtime
            .handle_input::<8, 8, 2>(
                RuntimeInput::ButtonIntent {
                    intent: ButtonIntent::EnterPairingMode,
                    now_ms: 1_000,
                },
                &mut commands,
            )
            .unwrap();
        assert_eq!(
            runtime.pairing_mode(),
            Some(PairingModeState {
                host_id: HostId(2),
                deadline_ms: 61_000,
            })
        );
        assert!(commands.iter().any(|command| matches!(
            command,
            RuntimeCommand::BleCommand(BleTaskCommand::AllowPairing { host_id: HostId(2) })
        )));

        runtime
            .handle_input::<8, 8, 2>(RuntimeInput::Tick { now_ms: 60_999 }, &mut commands)
            .unwrap();
        assert!(commands.is_empty());
        assert!(runtime.pairing_mode().is_some());

        runtime
            .handle_input::<8, 8, 2>(RuntimeInput::Tick { now_ms: 61_000 }, &mut commands)
            .unwrap();
        assert!(commands.iter().any(|command| matches!(
            command,
            RuntimeCommand::BleCommand(BleTaskCommand::RejectPairing { host_id: HostId(2) })
        )));
        assert_eq!(runtime.pairing_mode(), None);
    }

    #[test]
    fn successful_bond_closes_runtime_pairing_window() {
        let mut runtime = BridgeRuntime::<2, 1>::new(0);
        let mut commands = heapless::Vec::<RuntimeCommand, 8>::new();
        runtime
            .handle_input::<8, 8, 2>(
                RuntimeInput::BridgeEvent(BridgeEvent::EnterPairingMode { host_id: HostId(1) }),
                &mut commands,
            )
            .unwrap();

        runtime
            .handle_input::<8, 8, 2>(
                RuntimeInput::BridgeEvent(BridgeEvent::HostSecurityChanged {
                    host_id: HostId(1),
                    encrypted: true,
                    bonded: true,
                    bond: None,
                }),
                &mut commands,
            )
            .unwrap();

        assert_eq!(runtime.pairing_mode(), None);
        assert!(commands.iter().any(|command| matches!(
            command,
            RuntimeCommand::BleCommand(BleTaskCommand::RejectPairing { host_id: HostId(1) })
        )));
    }

    #[test]
    fn long_press_pairs_first_unregistered_host_without_replacing_active_bond() {
        let mut runtime = BridgeRuntime::<4, 1>::new(0);
        let mut commands = heapless::Vec::<RuntimeCommand, 8>::new();
        let mut storage = StorageState::new(2);
        storage.last_active_host = Some(HostId(1));
        storage
            .push_host(StoredHostProfile {
                host_id: HostId(1),
                bonded: true,
                keyboard_cccd_enabled: true,
                mouse_cccd_enabled: false,
                consumer_cccd_enabled: false,
                keyboard_output_cccd_enabled: false,
                name: FixedName::empty(),
                bond: None,
                mapping: DestinationMappingSettings::DEFAULT,
            })
            .unwrap();
        runtime
            .restore_storage_state::<8>(&storage, &mut commands)
            .unwrap();

        runtime
            .handle_input::<8, 8, 2>(
                RuntimeInput::ButtonIntent {
                    intent: ButtonIntent::EnterPairingMode,
                    now_ms: 1_000,
                },
                &mut commands,
            )
            .unwrap();

        assert_eq!(
            runtime.pairing_mode(),
            Some(PairingModeState {
                host_id: HostId(2),
                deadline_ms: 61_000,
            })
        );
        assert!(commands.iter().any(|command| matches!(
            command,
            RuntimeCommand::BleCommand(BleTaskCommand::AllowPairing { host_id: HostId(2) })
        )));
    }

    #[cfg(feature = "dual-s3-wired")]
    #[test]
    fn default_runtime_capacities_cover_worst_case_target_switch_commands() {
        assert_eq!(
            DEFAULT_RUNTIME_CAPACITIES,
            RuntimeCapacities {
                hosts: STORED_HOSTS_MAX,
                usb_interfaces: 8,
                bridge_actions: RUNTIME_BRIDGE_ACTION_CAPACITY,
                commands: RUNTIME_COMMAND_CAPACITY,
                ble_events: 2,
                input_queue: 16,
                ble_command_queue: RUNTIME_BLE_COMMAND_QUEUE_CAPACITY,
                usb_command_queue: RUNTIME_USB_COMMAND_QUEUE_CAPACITY,
                storage_command_queue: RUNTIME_STORAGE_COMMAND_QUEUE_CAPACITY,
                status_command_queue: RUNTIME_STATUS_COMMAND_QUEUE_CAPACITY,
            }
        );

        let mut runtime = DefaultBridgeRuntime::new(0);
        let mut commands = RuntimeCommandVec::new();

        runtime
            .handle_default_input(
                RuntimeInput::BridgeEvent(BridgeEvent::SwitchTarget { target: HostId(1) }),
                &mut commands,
            )
            .unwrap();
        runtime
            .handle_default_input(
                RuntimeInput::BridgeEvent(BridgeEvent::HostConnected { host_id: HostId(1) }),
                &mut commands,
            )
            .unwrap();
        runtime
            .handle_default_input(
                RuntimeInput::BridgeEvent(BridgeEvent::HostSecurityChanged {
                    host_id: HostId(1),
                    encrypted: true,
                    bonded: true,
                    bond: None,
                }),
                &mut commands,
            )
            .unwrap();
        for report in [
            ReportKind::Keyboard,
            ReportKind::Mouse,
            ReportKind::Consumer,
            ReportKind::KeyboardOutput,
        ] {
            runtime
                .handle_default_input(
                    RuntimeInput::BridgeEvent(BridgeEvent::CccdChanged {
                        host_id: HostId(1),
                        report,
                        enabled: true,
                    }),
                    &mut commands,
                )
                .unwrap();
        }
        for id in 1..=RUNTIME_USB_INTERFACES_MAX as u8 {
            runtime
                .handle_default_input(
                    RuntimeInput::UsbHidInterfaceConnected {
                        interface_id: InterfaceId(id),
                        device_id: DeviceId(id),
                        led_output: Some(KeyboardLedOutputReport::boot_keyboard()),
                    },
                    &mut commands,
                )
                .unwrap();
        }
        commands.clear();

        runtime
            .handle_default_input(
                RuntimeInput::BridgeEvent(BridgeEvent::SwitchTarget { target: HostId(2) }),
                &mut commands,
            )
            .unwrap();

        assert_eq!(commands.len(), 15);
        assert!(matches!(
            commands[0],
            RuntimeCommand::BleCommand(BleTaskCommand::Notify {
                reason: NotifyReason::TargetSwitchRelease,
                ..
            })
        ));
        assert!(matches!(
            commands[1],
            RuntimeCommand::BleCommand(BleTaskCommand::Notify {
                reason: NotifyReason::TargetSwitchRelease,
                ..
            })
        ));
        assert!(matches!(
            commands[2],
            RuntimeCommand::BleCommand(BleTaskCommand::Notify {
                reason: NotifyReason::TargetSwitchRelease,
                ..
            })
        ));
        assert!(matches!(
            commands[3],
            RuntimeCommand::DeviceCommand(DeviceTaskCommand::ActivateFallback { .. })
        ));
        assert!(matches!(
            commands[4],
            RuntimeCommand::BleCommand(BleTaskCommand::ActivateInput { host_id: HostId(2) })
        ));
        assert!(matches!(
            commands[5],
            RuntimeCommand::UsbKeyboardLedWrite { .. }
        ));
        assert!(
            commands[5..13]
                .iter()
                .all(|command| matches!(command, RuntimeCommand::UsbKeyboardLedWrite { .. }))
        );
        assert!(matches!(
            commands[13],
            RuntimeCommand::PersistStorage {
                priority: StoragePersistPriority::Lazy,
                ..
            }
        ));
        assert!(matches!(commands[14], RuntimeCommand::StatusChanged(_)));

        let mut queues = DefaultRuntimeCommandQueues::new();
        queues.dispatch_from(commands.as_slice()).unwrap();

        assert_eq!(queues.ble.len(), 4);
        assert_eq!(queues.device.len(), 1);
        assert_eq!(queues.usb_host.len(), RUNTIME_USB_INTERFACES_MAX);
        assert_eq!(queues.storage.len(), 1);
        assert_eq!(queues.status.len(), 1);
        assert_eq!(queues.usb_host[0].target_device_id(), Some(DeviceId(1)));

        runtime
            .handle_default_input(
                RuntimeInput::BridgeEvent(BridgeEvent::SwitchTarget { target: HostId(1) }),
                &mut commands,
            )
            .unwrap();
        runtime
            .handle_default_input(
                RuntimeInput::BridgeEvent(BridgeEvent::EnterPairingMode { host_id: HostId(1) }),
                &mut commands,
            )
            .unwrap();
        runtime
            .handle_default_input(
                RuntimeInput::BridgeEvent(BridgeEvent::ClearHost { host_id: HostId(1) }),
                &mut commands,
            )
            .unwrap();
        assert_eq!(commands.len(), 15);
        let mut queues = DefaultRuntimeCommandQueues::new();
        queues.dispatch_from(commands.as_slice()).unwrap();
        assert_eq!(queues.ble.len(), 5);
        assert_eq!(queues.usb_host.len(), RUNTIME_USB_INTERFACES_MAX);
        assert_eq!(queues.storage.len(), 1);
        assert_eq!(queues.status.len(), 1);
    }

    #[test]
    fn status_snapshots_are_monotonic_latest_state_values() {
        let mut runtime = BridgeRuntime::<2, 2>::new(0);
        let mut commands = heapless::Vec::<RuntimeCommand, 8>::new();
        runtime
            .handle_input::<8, 8, 2>(
                RuntimeInput::BridgeEvent(BridgeEvent::HostConnected { host_id: HostId(1) }),
                &mut commands,
            )
            .unwrap();
        let connected = commands
            .iter()
            .find_map(|command| match command {
                RuntimeCommand::StatusChanged(snapshot) => Some(*snapshot),
                _ => None,
            })
            .unwrap();
        assert_eq!(connected.connected_hosts, 1);

        runtime
            .handle_input::<8, 8, 2>(
                RuntimeInput::BridgeEvent(BridgeEvent::HostDisconnected { host_id: HostId(1) }),
                &mut commands,
            )
            .unwrap();
        let disconnected = commands
            .iter()
            .find_map(|command| match command {
                RuntimeCommand::StatusChanged(snapshot) => Some(*snapshot),
                _ => None,
            })
            .unwrap();
        assert!(disconnected.sequence > connected.sequence);
        assert_eq!(disconnected.connected_hosts, 0);
    }

    #[cfg(feature = "dual-s3-wired")]
    #[test]
    fn wired_hid_response_precedes_a_usb_presentation_change_on_the_device_lane() {
        let response = ManagementResponse {
            request_id: 7,
            result: ManagementResult::Ok,
            payload: ManagementResponsePayload::Status(ManagementStatus::empty(4)),
        };
        let commands = [
            RuntimeCommand::DeviceCommand(DeviceTaskCommand::ActivateFallback { operation_id: 9 }),
            RuntimeCommand::ManagementResponse {
                destination: ManagementDestination::WiredHid,
                response,
            },
        ];
        let mut queues = DefaultRuntimeCommandQueues::new();
        queues.dispatch_from(&commands).unwrap();

        assert_eq!(
            queues.device.as_slice(),
            &[
                DeviceTaskCommand::ManagementResponse(response),
                DeviceTaskCommand::ActivateFallback { operation_id: 9 },
            ]
        );
        assert!(queues.status.is_empty());
    }

    #[test]
    fn storage_queue_covers_real_host_pairing_and_cccd_burst() {
        let mut commands = RuntimeCommandVec::new();
        for priority in [
            StoragePersistPriority::Normal,
            StoragePersistPriority::Critical,
            StoragePersistPriority::Lazy,
            StoragePersistPriority::Normal,
        ] {
            commands
                .push(RuntimeCommand::PersistStorage { priority })
                .unwrap();
        }

        let mut queues = DefaultRuntimeCommandQueues::new();
        queues.dispatch_from(commands.as_slice()).unwrap();

        assert_eq!(queues.storage.len(), 4);
        assert_eq!(
            queues.storage_priority(),
            Some(StoragePersistPriority::Critical)
        );
        assert_eq!(
            queues.storage[3],
            StorageTaskCommand {
                priority: StoragePersistPriority::Normal,
            }
        );
    }

    #[test]
    fn default_runtime_accepts_eight_usb_interfaces() {
        let mut runtime = DefaultBridgeRuntime::new(0);
        let mut commands = RuntimeCommandVec::new();

        for interface in 1..=RUNTIME_USB_INTERFACES_MAX as u8 {
            runtime
                .handle_default_input(
                    RuntimeInput::UsbHidInterfaceConnected {
                        interface_id: InterfaceId(interface),
                        device_id: DeviceId(interface),
                        led_output: Some(KeyboardLedOutputReport::boot_keyboard()),
                    },
                    &mut commands,
                )
                .unwrap();
        }

        assert_eq!(
            runtime.handle_default_input(
                RuntimeInput::UsbHidInterfaceConnected {
                    interface_id: InterfaceId(99),
                    device_id: DeviceId(99),
                    led_output: Some(KeyboardLedOutputReport::boot_keyboard()),
                },
                &mut commands,
            ),
            Err(RuntimeError::UsbHidInterfaceCapacity)
        );
    }

    #[test]
    fn runtime_command_dispatch_reports_target_queue_capacity_errors() {
        let commands = [
            RuntimeCommand::BleCommand(BleTaskCommand::Notify {
                host_id: HostId(1),
                report: BleHidReport::Keyboard(BleKeyboard6KroReport::release()),
                reason: NotifyReason::Input,
            }),
            RuntimeCommand::BleCommand(BleTaskCommand::Notify {
                host_id: HostId(1),
                report: BleHidReport::Keyboard(BleKeyboard6KroReport::release()),
                reason: NotifyReason::Input,
            }),
        ];
        let mut queues = RuntimeCommandQueues::<1, 1, 1, 1>::new();
        queues.dispatch_from(&commands[..1]).unwrap();
        let before = queues.clone();

        assert_eq!(
            queues.dispatch_from(&commands),
            Err(RuntimeDispatchError::BleQueueCapacity)
        );
        assert_eq!(queues, before);
    }

    #[test]
    fn usb_led_command_rejects_reused_interface_for_a_different_device() {
        let command = UsbHostTaskCommand::KeyboardLedWrite {
            interface_id: InterfaceId(3),
            device_id: DeviceId(7),
            bytes: KeyboardLedOutputReport::boot_keyboard()
                .build(crate::input::KeyboardLedState::empty())
                .unwrap(),
        };
        assert_eq!(command.led_target(), Some((InterfaceId(3), DeviceId(7))));
        assert_eq!(command.target_device_id(), Some(DeviceId(7)));
    }

    fn ready_runtime() -> BridgeRuntime<2, 1> {
        let mut runtime = BridgeRuntime::new(0);
        let mut commands = heapless::Vec::<RuntimeCommand, 8>::new();
        runtime
            .handle_event::<8, 8>(
                BridgeEvent::SwitchTarget { target: HostId(1) },
                &mut commands,
            )
            .unwrap();
        runtime
            .handle_event::<8, 8>(
                BridgeEvent::HostConnected { host_id: HostId(1) },
                &mut commands,
            )
            .unwrap();
        runtime
            .handle_event::<8, 8>(
                BridgeEvent::HostSecurityChanged {
                    host_id: HostId(1),
                    encrypted: true,
                    bonded: true,
                    bond: None,
                },
                &mut commands,
            )
            .unwrap();
        for report in [
            ReportKind::Keyboard,
            ReportKind::Mouse,
            ReportKind::Consumer,
            ReportKind::KeyboardOutput,
        ] {
            runtime
                .handle_event::<8, 8>(
                    BridgeEvent::CccdChanged {
                        host_id: HostId(1),
                        report,
                        enabled: true,
                    },
                    &mut commands,
                )
                .unwrap();
        }
        runtime
    }

    fn keyboard_input(key: KeyUsage) -> crate::input::StandardInputFrame {
        let mut frame = KeyboardFrame::new(ModifierState::empty());
        frame.push_key(key).unwrap();
        crate::input::StandardInputFrame {
            device_id: DeviceId(1),
            interface_id: InterfaceId(1),
            keyboard: Some(frame),
            mouse: None,
            consumer: None,
        }
    }
}
