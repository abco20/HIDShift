mod protocol;
mod tx_hot;

use embassy_futures::select::{Either, select};
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::channel::{Receiver, Sender};
use embassy_sync::watch::Watch;
use embassy_time::{Duration, Instant};
use esp_hal::uart::{Config, RxConfig, TxConfig, Uart};
use hidshift::bridge::NotifyReason;
use hidshift::interchip::message::{
    CAPABILITY_CONTROL_FORWARDING, CAPABILITY_DYNAMIC_PROFILE, CAPABILITY_FALLBACK_PROFILE,
    CAPABILITY_HID_MANAGEMENT, CAPABILITY_STANDARD_WIRED_HID, CAPABILITY_USB_STATE_REPORTING,
};
use hidshift::interchip::{DeviceUpdateMode, LINK_BAUD, RawEndpointReport};
use hidshift::management::ManagementResult;
use hidshift::reports::StandardHidReport;
use hidshift::runtime::{DeviceTaskCommand, RUNTIME_DEVICE_COMMAND_QUEUE_CAPACITY};
use protocol::HostLink;

pub(crate) use tx_hot::mirror_uart_task;

const RETRANSMIT_TIMEOUT_MS: u64 = 5;
const MAX_RETRANSMIT_ATTEMPTS: u8 = 32;
const HOST_CAPABILITIES: u32 = CAPABILITY_DYNAMIC_PROFILE
    | CAPABILITY_FALLBACK_PROFILE
    | CAPABILITY_STANDARD_WIRED_HID
    | CAPABILITY_USB_STATE_REPORTING
    | CAPABILITY_CONTROL_FORWARDING
    | CAPABILITY_HID_MANAGEMENT;
const REQUIRED_DEVICE_CAPABILITIES: u32 = CAPABILITY_FALLBACK_PROFILE
    | CAPABILITY_STANDARD_WIRED_HID
    | CAPABILITY_USB_STATE_REPORTING
    | CAPABILITY_HID_MANAGEMENT;

pub struct MirrorUartResources {
    pub uart: esp_hal::peripherals::UART1<'static>,
    pub tx: esp_hal::peripherals::GPIO40<'static>,
    pub rx: esp_hal::peripherals::GPIO42<'static>,
}

pub const WIRED_INPUT_QUEUE_CAPACITY: usize = 32;
pub type WiredInputSender =
    Sender<'static, CriticalSectionRawMutex, WiredInput, WIRED_INPUT_QUEUE_CAPACITY>;
type WiredInputReceiver =
    Receiver<'static, CriticalSectionRawMutex, WiredInput, WIRED_INPUT_QUEUE_CAPACITY>;
pub type DeviceCommandSender = Sender<
    'static,
    CriticalSectionRawMutex,
    DeviceTaskCommand,
    RUNTIME_DEVICE_COMMAND_QUEUE_CAPACITY,
>;
type DeviceCommandReceiver = Receiver<
    'static,
    CriticalSectionRawMutex,
    DeviceTaskCommand,
    RUNTIME_DEVICE_COMMAND_QUEUE_CAPACITY,
>;

// USB watches for new sessions. The USB upload and runtime dispatch each
// use a receiver to cancel a blocked send when their session ends.
pub(super) static DEVICE_LINK_SESSION: Watch<CriticalSectionRawMutex, Option<u32>, 3> =
    Watch::new_with(None);

pub(crate) fn device_link_session() -> Option<u32> {
    DEVICE_LINK_SESSION.try_get().flatten()
}

pub(crate) async fn send_in_device_session<T, const N: usize>(
    sender: &Sender<'_, CriticalSectionRawMutex, T, N>,
    session: u32,
    message: T,
) -> bool {
    let Some(mut link) = DEVICE_LINK_SESSION.receiver() else {
        return false;
    };
    matches!(
        select(
            link.get_and(|current| *current != Some(session)),
            sender.send(message)
        )
        .await,
        Either::Second(())
    )
}

struct UpdateRequest {
    mode: DeviceUpdateMode,
    deadline: Instant,
}

static UPDATE_REQUEST: embassy_sync::channel::Channel<CriticalSectionRawMutex, UpdateRequest, 1> =
    embassy_sync::channel::Channel::new();
static UPDATE_RESULT: embassy_sync::signal::Signal<
    CriticalSectionRawMutex,
    (Instant, ManagementResult),
> = embassy_sync::signal::Signal::new();

pub async fn request_device_update(mode: DeviceUpdateMode) -> ManagementResult {
    let deadline = Instant::now() + Duration::from_secs(1);
    if UPDATE_REQUEST
        .try_send(UpdateRequest { mode, deadline })
        .is_err()
    {
        return ManagementResult::Unavailable;
    }
    embassy_time::with_timeout(Duration::from_secs(2), async {
        loop {
            let (request_deadline, result) = UPDATE_RESULT.wait().await;
            if request_deadline == deadline {
                return result;
            }
        }
    })
    .await
    .unwrap_or(ManagementResult::Unavailable)
}
pub(super) type RuntimeSender = crate::runtime_task::ControlSender;

#[derive(Clone, Copy)]
pub struct WiredInput {
    report: WiredInputReport,
    session: u32,
    pub(crate) trace: crate::telemetry::InputTrace,
}

#[derive(Clone, Copy)]
enum WiredInputReport {
    Standard {
        report: StandardHidReport,
        reason: NotifyReason,
    },
    ReleaseAll,
    Raw(RawEndpointReport),
}

impl WiredInput {
    pub fn from_command(
        command: &DeviceTaskCommand,
        session: u32,
        trace: crate::telemetry::InputTrace,
    ) -> Option<Self> {
        let report = match *command {
            DeviceTaskCommand::StandardReport { report, reason } => {
                WiredInputReport::Standard { report, reason }
            }
            DeviceTaskCommand::ReleaseAll => WiredInputReport::ReleaseAll,
            DeviceTaskCommand::RawEndpointIn(report) => WiredInputReport::Raw(report),
            _ => return None,
        };
        Some(Self {
            report,
            session,
            trace,
        })
    }
}

pub struct MirrorUart {
    resources: MirrorUartResources,
    link: &'static mut HostLink,
}

#[unsafe(link_section = ".wired_work_ram.link")]
static mut HOST_LINK: core::mem::MaybeUninit<HostLink> = core::mem::MaybeUninit::uninit();

#[inline(never)]
pub fn init(resources: MirrorUartResources, session_id: u32) -> MirrorUart {
    MirrorUart {
        resources,
        // SAFETY: AppCpu startup initializes the link once after cache setup,
        // then transfers exclusive ownership to the UART task.
        link: unsafe {
            (&mut *core::ptr::addr_of_mut!(HOST_LINK)).write(HostLink::new(session_id))
        },
    }
}

#[inline(never)]
fn open_uart(resources: MirrorUartResources) -> Uart<'static, esp_hal::Async> {
    let config = Config::default()
        .with_baudrate(LINK_BAUD)
        .with_rx(
            RxConfig::default()
                .with_fifo_full_threshold(16)
                .with_timeout(2),
        )
        // Wake a partial writer after half the FIFO drains (about 128 µs).
        .with_tx(TxConfig::default().with_fifo_empty_threshold(64));
    match Uart::new(resources.uart, config) {
        Ok(uart) => uart
            .with_tx(resources.tx)
            .with_rx(resources.rx)
            .into_async(),
        Err(error) => {
            log::error!("mirror-uart: UART1 setup failed {:?}", error);
            esp_hal::system::software_reset();
        }
    }
}
