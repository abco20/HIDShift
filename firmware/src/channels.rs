//! Host task wiring. Only endpoints passed as arguments or stored in a task need aliases.
use crate::platform::mirror_uart::{UpdateRequest, WiredInput};
use crate::platform::usb_host::{
    MAX_ACTIVE_USB_INTERFACES, enumeration::UsbRootTaskEvent, reader::UsbReaderFailure,
};
use crate::runtime_task::Input;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::channel::{Channel, Receiver, Sender};
use embassy_sync::signal::Signal;
use hidshift::runtime::message::ControlMessage;
use hidshift::runtime::{
    BleTaskCommand, DeviceTaskCommand, ManagementTaskResponse,
    RUNTIME_BLE_CONTROL_COMMAND_QUEUE_CAPACITY, RUNTIME_DEVICE_COMMAND_QUEUE_CAPACITY,
    RUNTIME_INPUT_QUEUE_CAPACITY, RUNTIME_STATUS_COMMAND_QUEUE_CAPACITY,
    RUNTIME_USB_COMMAND_QUEUE_CAPACITY, StatusSnapshot, UsbHostTaskCommand,
};
use hidshift::storage::StorageState;

type Queue<T, const N: usize> = Channel<CriticalSectionRawMutex, T, N>;
type Tx<T, const N: usize> = Sender<'static, CriticalSectionRawMutex, T, N>;
type Rx<T, const N: usize> = Receiver<'static, CriticalSectionRawMutex, T, N>;
type TaskSignal<T> = Signal<CriticalSectionRawMutex, T>;

// Startup, platform tasks and E2E → runtime
const CONTROL_CAPACITY: usize = 16;
pub(crate) static CONTROL: Queue<ControlMessage, CONTROL_CAPACITY> = Channel::new();
pub(crate) type ControlSender = Tx<ControlMessage, CONTROL_CAPACITY>;

// USB readers and E2E → runtime
pub(crate) static REALTIME: Queue<Input, RUNTIME_INPUT_QUEUE_CAPACITY> = Channel::new();

// Runtime and status → BLE HID
pub(crate) static BLE_CONTROL_COMMAND_CHANNEL: Queue<
    BleTaskCommand,
    RUNTIME_BLE_CONTROL_COMMAND_QUEUE_CAPACITY,
> = Channel::new();
pub(crate) type BleControlSender = Tx<BleTaskCommand, RUNTIME_BLE_CONTROL_COMMAND_QUEUE_CAPACITY>;
pub(crate) type BleControlReceiver = Rx<BleTaskCommand, RUNTIME_BLE_CONTROL_COMMAND_QUEUE_CAPACITY>;

// Runtime → USB host
pub(crate) static USB_COMMAND_CHANNEL: Queue<
    UsbHostTaskCommand,
    RUNTIME_USB_COMMAND_QUEUE_CAPACITY,
> = Channel::new();
pub(crate) type UsbCommandSender = Tx<UsbHostTaskCommand, RUNTIME_USB_COMMAND_QUEUE_CAPACITY>;
pub(crate) type UsbCommandReceiver = Rx<UsbHostTaskCommand, RUNTIME_USB_COMMAND_QUEUE_CAPACITY>;

// Runtime → mirror UART
const WIRED_INPUT_QUEUE_CAPACITY: usize = 32;
pub(crate) static WIRED_INPUT_CHANNEL: Queue<WiredInput, WIRED_INPUT_QUEUE_CAPACITY> =
    Channel::new();
pub(crate) type WiredInputSender = Tx<WiredInput, WIRED_INPUT_QUEUE_CAPACITY>;
pub(crate) type WiredInputReceiver = Rx<WiredInput, WIRED_INPUT_QUEUE_CAPACITY>;

// Runtime, status, USB host and E2E → mirror UART
pub(crate) static DEVICE_COMMAND_CHANNEL: Queue<
    DeviceTaskCommand,
    RUNTIME_DEVICE_COMMAND_QUEUE_CAPACITY,
> = Channel::new();
pub(crate) type DeviceCommandSender = Tx<DeviceTaskCommand, RUNTIME_DEVICE_COMMAND_QUEUE_CAPACITY>;
pub(crate) type DeviceCommandReceiver =
    Rx<DeviceTaskCommand, RUNTIME_DEVICE_COMMAND_QUEUE_CAPACITY>;

// Runtime → status (latest snapshot)
pub(crate) static STATUS: TaskSignal<StatusSnapshot> = Signal::new();

// Runtime → status (ordered management replies)
pub(crate) static REPLIES: Queue<ManagementTaskResponse, RUNTIME_STATUS_COMMAND_QUEUE_CAPACITY> =
    Channel::new();

// Button → storage
const FACTORY_RESET_CAPACITY: usize = 1;
pub(crate) static FACTORY_RESET_CHANNEL: Queue<(), FACTORY_RESET_CAPACITY> = Channel::new();
pub(crate) type FactoryResetSender = Tx<(), FACTORY_RESET_CAPACITY>;
pub(crate) type FactoryResetReceiver = Rx<(), FACTORY_RESET_CAPACITY>;

// Runtime → storage
pub(crate) static PERSIST_READY: TaskSignal<()> = Signal::new();

// Storage → BLE HID
const BLE_RESTORE_CAPACITY: usize = 1;
pub(crate) static BLE_RESTORE_CHANNEL: Queue<Option<&'static StorageState>, BLE_RESTORE_CAPACITY> =
    Channel::new();
pub(crate) type BleRestoreSender = Tx<Option<&'static StorageState>, BLE_RESTORE_CAPACITY>;
pub(crate) type BleRestoreReceiver = Rx<Option<&'static StorageState>, BLE_RESTORE_CAPACITY>;

// BLE controller → startup
pub(crate) static BLE_CONTROLLER_READY: TaskSignal<()> = Signal::new();

// USB root monitor → USB host
const USB_ROOT_EVENT_CAPACITY: usize = 4;
pub(crate) static USB_ROOT_EVENT_QUEUE: Queue<UsbRootTaskEvent, USB_ROOT_EVENT_CAPACITY> =
    Channel::new();
pub(crate) type UsbRootEventSender = Tx<UsbRootTaskEvent, USB_ROOT_EVENT_CAPACITY>;

// USB readers → USB host
pub(crate) static USB_READER_FAILURES: Queue<UsbReaderFailure, MAX_ACTIVE_USB_INTERFACES> =
    Channel::new();

// Management → mirror UART
const UPDATE_REQUEST_CAPACITY: usize = 1;
pub(crate) static UPDATE_REQUEST: Queue<UpdateRequest, UPDATE_REQUEST_CAPACITY> = Channel::new();

// Mirror UART → management
pub(crate) static UPDATE_RESULT: TaskSignal<(
    embassy_time::Instant,
    hidshift::management::ManagementResult,
)> = Signal::new();

#[cfg(feature = "hardware-e2e")]
pub(crate) mod e2e {
    use super::{Channel, Queue, Signal, TaskSignal};
    use crate::telemetry::wired::{Injection, SourceTiming};

    // Serial management → mirror E2E
    const MIRROR_REQUEST_CAPACITY: usize = 1;
    pub(crate) static MIRROR_REQUESTS: Queue<
        hidshift::e2e_mirror::MirrorE2ePacket,
        MIRROR_REQUEST_CAPACITY,
    > = Channel::new();

    // Mirror E2E → mirror UART
    pub(crate) static LINK_MUTE_CHANGED: TaskSignal<()> = Signal::new();

    // Serial E2E → wired injector
    pub(crate) static INJECTION: TaskSignal<Injection> = Signal::new();

    // Wired injector → serial E2E
    pub(crate) static INJECTION_DONE: TaskSignal<SourceTiming> = Signal::new();
}
