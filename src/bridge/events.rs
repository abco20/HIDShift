use super::HostStateError;
use crate::ids::{DeviceId, HostId, InterfaceId};
use crate::input::{InputFrame, KeyboardLedState};
use crate::output_target::{OutputTarget, OutputTargetAvailability};
use crate::reports::{ReportKind, StandardHidReport};
use crate::storage::{StorageError, StoredBond};
use crate::usb_hid::output::KeyboardLedOutputReport;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum BridgeEvent {
    InputFrame(InputFrame),
    UsbDeviceRemoved {
        interface_id: InterfaceId,
    },
    ResetInputDevice {
        device_id: DeviceId,
    },
    UsbHidInterfaceConnected {
        interface_id: InterfaceId,
        device_id: DeviceId,
        led_output: Option<KeyboardLedOutputReport>,
    },
    HostConnected {
        host_id: HostId,
    },
    HostDisconnected {
        host_id: HostId,
    },
    HostSecurityChanged {
        host_id: HostId,
        encrypted: bool,
        bonded: bool,
        bond: Option<StoredBond>,
    },
    CccdChanged {
        host_id: HostId,
        report: ReportKind,
        enabled: bool,
    },
    HostKeyboardLedChanged {
        host_id: HostId,
        leds: KeyboardLedState,
    },
    SetHostName {
        host_id: HostId,
        name: crate::storage::FixedName,
        automatic: bool,
    },
    EnterPairingMode {
        session: super::PairingSession,
    },
    PairingModeExpired {
        host_id: HostId,
    },
    ClearHost {
        host_id: HostId,
    },
    SetHostReconnectPaused {
        host_id: HostId,
        paused: bool,
    },
    SelectOutputTarget {
        target: OutputTarget,
    },
    WiredAvailabilityChanged {
        availability: OutputTargetAvailability,
    },
    WiredUnconfiguredTimedOut,
    WiredPresentationChanging,
    SetWiredHostLink {
        host: Option<HostId>,
    },
    WiredKeyboardLedChanged {
        leds: KeyboardLedState,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BridgeAction {
    Notify {
        target: OutputTarget,
        report: StandardHidReport,
        reason: NotifyReason,
    },
    UsbSetKeyboardLeds {
        interface_id: InterfaceId,
        device_id: DeviceId,
        led_output: KeyboardLedOutputReport,
        leds: KeyboardLedState,
    },
    AllowPairing {
        host_id: HostId,
    },
    RejectPairing {
        host_id: HostId,
    },
    ClearBond {
        host_id: HostId,
        bond: Option<StoredBond>,
    },
    SetHostReconnectPaused {
        host_id: HostId,
        paused: bool,
    },
    SetWiredSuppression {
        host: Option<HostId>,
    },
    ActivateInput {
        host_id: HostId,
    },
    ActivateWired {
        operation_id: u32,
    },
    EnsureFallback {
        operation_id: u32,
    },
    PersistProfiles,
    StatusChanged(BridgeStatus),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NotifyReason {
    Input,
    /// An ordered mouse button transition. Both press and release edges use
    /// the critical lane so movement and click ordering cannot be lost.
    InputEdge,
    InputRelease,
    TargetSwitchRelease,
    UsbDeviceRemovedRelease,
    SafetyRelease,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BridgeStatus {
    pub active_target: Option<HostId>,
    pub pairable_host: Option<HostId>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BridgeError {
    ActionCapacity,
    UsbHidInterfaceCapacity,
    HostState(HostStateError),
    Input(crate::input::InputError),
    Storage(StorageError),
    InvalidOutputTarget,
}

impl From<crate::input::InputError> for BridgeError {
    fn from(error: crate::input::InputError) -> Self {
        Self::Input(error)
    }
}

impl From<StorageError> for BridgeError {
    fn from(error: StorageError) -> Self {
        Self::Storage(error)
    }
}

impl From<HostStateError> for BridgeError {
    fn from(error: HostStateError) -> Self {
        Self::HostState(error)
    }
}

pub(super) fn push_action<const ACTIONS: usize>(
    out: &mut heapless::Vec<BridgeAction, ACTIONS>,
    action: BridgeAction,
) -> Result<(), BridgeError> {
    out.push(action).map_err(|_| BridgeError::ActionCapacity)
}
