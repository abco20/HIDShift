#[cfg(feature = "hardware-e2e")]
use embassy_futures::select::{Either, select};
use embassy_futures::select::{Either3, select3, select4};
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::channel::{Receiver, Sender};
use embassy_time::{Duration, Instant, Timer};
use esp_hal::uart::{Config, RxConfig, TxConfig, Uart, UartTx};
use hidshift::bridge::{BridgeEvent, NotifyReason};
use hidshift::input::KeyboardLedState;
use hidshift::interchip::DeviceUpdateMode;
use hidshift::interchip::message::{
    CAPABILITY_CONTROL_FORWARDING, CAPABILITY_DYNAMIC_PROFILE, CAPABILITY_FALLBACK_PROFILE,
    CAPABILITY_HID_MANAGEMENT, CAPABILITY_STANDARD_WIRED_HID, CAPABILITY_USB_STATE_REPORTING,
    RECORD_ACTIVATE_PROFILE, RECORD_CONTROL_REQUEST, RECORD_CONTROL_RESPONSE,
    RECORD_FORCE_FALLBACK, RECORD_HELLO, RECORD_HELLO_ACK, RECORD_LINK_RESET,
    RECORD_MANAGEMENT_EVENT, RECORD_MANAGEMENT_REQUEST, RECORD_MANAGEMENT_RESPONSE,
    RECORD_PROFILE_BEGIN, RECORD_PROFILE_CHUNK, RECORD_PROFILE_COMMIT, RECORD_PROFILE_RESULT,
    RECORD_RAW_ENDPOINT_IN, RECORD_RAW_ENDPOINT_OUT, RECORD_STANDARD_INPUT_REPORT,
    RECORD_STANDARD_OUTPUT_REPORT, RECORD_STANDARD_RELEASE_ALL, RECORD_USB_STATE,
};
use hidshift::interchip::message::{CAPABILITY_USB_UPDATE, RECORD_ENTER_UPDATE_MODE};
use hidshift::interchip::{
    CONTROL_FRAGMENT_LAST, ControlRequestAssembler, ControlRequestFragment,
    ControlResponseFragment, HEARTBEAT_INTERVAL_MS, Hello, InterchipRole, LINK_BAUD,
    LINK_FRAME_CAPACITY, LINK_LOSS_TIMEOUT_MS, LINK_PAYLOAD_CAPACITY, LINK_PROTOCOL_VERSION,
    LINK_TX_WINDOW, LinkFrame, LinkFrameParser, MirrorControlRequest, MirrorControlResponse,
    ProfileResult, RawEndpointReport, ReceiveDisposition, Record, RecordIter,
    ReliableDeliveryQueue, ReliableReceiver, ReliableSender, RetransmitAction, StandardInputReport,
    StandardOutputReport, UsbState, encode_records,
};
use hidshift::management::ManagementResult;
use hidshift::output_target::OutputTargetAvailability;
use hidshift::reports::StandardHidReport;
use hidshift::runtime::message::RuntimeInputMessage;
use hidshift::runtime::{
    DeviceTaskCommand, RUNTIME_DEVICE_COMMAND_QUEUE_CAPACITY, RUNTIME_INPUT_QUEUE_CAPACITY,
};
use hidshift::{ManagementDestination, ManagementRequest};

#[cfg(feature = "hardware-e2e")]
use super::wired_e2e::PendingTraces;
#[cfg(feature = "hardware-e2e")]
use hidshift::e2e::WiredInputTrace;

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
pub(super) type RuntimeSender =
    Sender<'static, CriticalSectionRawMutex, RuntimeInputMessage, RUNTIME_INPUT_QUEUE_CAPACITY>;

#[derive(Clone, Copy)]
pub struct WiredInput {
    report: WiredInputReport,
    #[cfg(feature = "hardware-e2e")]
    trace: Option<WiredInputTrace>,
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
    pub fn standard(report: hidshift::runtime::WiredStandardReport) -> Self {
        Self {
            report: WiredInputReport::Standard {
                report: report.report,
                reason: report.reason,
            },
            #[cfg(feature = "hardware-e2e")]
            trace: None,
        }
    }

    #[cfg(feature = "hardware-e2e")]
    pub fn with_trace(mut self, trace: Option<WiredInputTrace>) -> Self {
        self.trace = trace;
        self
    }

    pub fn from_command(command: DeviceTaskCommand) -> Result<Self, DeviceTaskCommand> {
        let report = match command {
            DeviceTaskCommand::StandardReport { report, reason } => {
                WiredInputReport::Standard { report, reason }
            }
            DeviceTaskCommand::ReleaseAll => WiredInputReport::ReleaseAll,
            DeviceTaskCommand::RawEndpointIn(report) => WiredInputReport::Raw(report),
            command => return Err(command),
        };
        Ok(Self {
            report,
            #[cfg(feature = "hardware-e2e")]
            trace: None,
        })
    }
}

struct HostLink {
    sender: ReliableSender,
    receiver: ReliableReceiver,
    delivery: ReliableDeliveryQueue<LinkFrame>,
    control_request_assembler: ControlRequestAssembler,
    expanding_control_response: Option<(MirrorControlResponse, usize)>,
    hello_confirmed: bool,
    hello_inflight: bool,
    device_update_supported: bool,
    update_inflight: Option<(u16, Instant)>,
    ack_pending: bool,
    usb_state: Option<UsbState>,
    last_peer_ms: Option<u64>,
    last_sent_ms: u64,
    reported_availability: Option<OutputTargetAvailability>,
    pending: ProcessedRecords,
    #[cfg(feature = "hardware-e2e")]
    traces: PendingTraces,
}

impl HostLink {
    fn new(session_id: u32) -> Self {
        Self {
            sender: ReliableSender::new(nonzero_session(session_id)),
            receiver: ReliableReceiver::new(),
            delivery: ReliableDeliveryQueue::new(),
            control_request_assembler: ControlRequestAssembler::new(),
            expanding_control_response: None,
            hello_confirmed: false,
            hello_inflight: false,
            device_update_supported: false,
            update_inflight: None,
            ack_pending: false,
            usb_state: None,
            last_peer_ms: None,
            last_sent_ms: 0,
            reported_availability: None,
            pending: ProcessedRecords::default(),
            #[cfg(feature = "hardware-e2e")]
            traces: PendingTraces::new(),
        }
    }

    fn reset_outbound(&mut self) {
        if let Some((_, deadline)) = self.update_inflight.take() {
            UPDATE_RESULT.signal((deadline, ManagementResult::Unavailable));
        }
        let session = nonzero_session(self.sender.session_id().wrapping_add(1));
        self.sender.reset_session(session);
        self.delivery.retry_after_session_reset();
        self.control_request_assembler.reset();
        self.hello_confirmed = false;
        self.hello_inflight = false;
        self.device_update_supported = false;
        self.usb_state = None;
    }

    fn expire_peer(&mut self, now_ms: u64) {
        if self
            .last_peer_ms
            .is_some_and(|last| now_ms.saturating_sub(last) >= LINK_LOSS_TIMEOUT_MS)
        {
            self.last_peer_ms = None;
            self.receiver = ReliableReceiver::new();
            self.pending = ProcessedRecords::default();
            self.reset_outbound();
        }
    }

    fn receive(&mut self, frame: &LinkFrame, now: Instant) {
        if self.receiver.session_id() != Some(frame.header.session_id) {
            if frame.header.tx_sequence != 1 || !is_device_hello(frame) {
                return;
            }
            if self.hello_confirmed {
                self.reset_outbound();
                self.pending = ProcessedRecords::default();
            }
        }

        let disposition = self.receiver.receive(frame);
        let ack_matches = frame.header.ack_session == self.sender.session_id();
        if ack_matches {
            self.last_peer_ms = Some(now.as_millis());
            let mut acknowledged = self.sender.acknowledge(frame.header.cumulative_ack);
            if self.hello_inflight && acknowledged > 0 {
                self.hello_inflight = false;
                acknowledged -= 1;
            }
            self.delivery.acknowledge(acknowledged);
            if let Some((sequence, deadline)) = self.update_inflight
                && acknowledged != 0
                && frame.header.cumulative_ack == sequence
            {
                self.update_inflight = None;
                UPDATE_RESULT.signal((deadline, ManagementResult::Ok));
            }
        }
        self.ack_pending |= frame.header.tx_sequence != 0;

        if !matches!(disposition, ReceiveDisposition::Accepted { .. }) {
            return;
        }
        if !ack_matches {
            // An unsolicited Device HELLO can announce a reboot. Results
            // and USB state belong to the current Host session.
            return;
        }

        if let Ok(processed) = process_records(
            frame,
            &mut self.hello_confirmed,
            &mut self.device_update_supported,
            &mut self.usb_state,
            &mut self.control_request_assembler,
            #[cfg(feature = "hardware-e2e")]
            (&mut self.traces, now.as_micros()),
        ) {
            self.pending.wired_leds = processed.wired_leds.or(self.pending.wired_leds);
            self.pending.profile_result = processed.profile_result.or(self.pending.profile_result);
            self.pending.raw_endpoint_out =
                processed.raw_endpoint_out.or(self.pending.raw_endpoint_out);
            self.pending.control_request =
                processed.control_request.or(self.pending.control_request);
            self.pending.management_request = processed
                .management_request
                .or(self.pending.management_request);
            self.pending.usb_state = processed.usb_state.or(self.pending.usb_state);
        }
        if !self.hello_confirmed && self.delivery.has_inflight() {
            self.reset_outbound();
        }
    }

    fn report_to_runtime(&mut self, runtime: &RuntimeSender, now_ms: u64) -> bool {
        let desired = availability(
            self.hello_confirmed,
            self.usb_state,
            self.last_peer_ms,
            now_ms,
        );
        if self.reported_availability == Some(desired) && self.pending.is_empty() {
            return false;
        }
        self.send_runtime_reports(runtime, desired, now_ms);
        self.reported_availability != Some(desired) || !self.pending.is_empty()
    }

    #[inline(never)]
    fn send_runtime_reports(
        &mut self,
        runtime: &RuntimeSender,
        desired: OutputTargetAvailability,
        now_ms: u64,
    ) {
        report_availability(runtime, desired, &mut self.reported_availability);
        report_wired_leds(runtime, &mut self.pending.wired_leds);
        report_profile_result(runtime, &mut self.pending.profile_result);
        report_raw_endpoint_out(runtime, &mut self.pending.raw_endpoint_out);
        report_control_request(runtime, &mut self.pending.control_request);
        report_management_request(runtime, &mut self.pending.management_request, now_ms);
        report_device_usb_state(runtime, &mut self.pending.usb_state);
    }

    fn next_frame(
        &mut self,
        inputs: &WiredInputReceiver,
        commands: &DeviceCommandReceiver,
        now_ms: u64,
    ) -> Option<LinkFrame> {
        if self
            .update_inflight
            .is_some_and(|(_, deadline)| Instant::now() >= deadline)
        {
            self.reset_outbound();
        }
        let update = if self.can_receive_update() {
            self.queue_device_update(now_ms)
        } else {
            None
        };
        let frame = match self.sender.poll_retransmit(
            now_ms,
            RETRANSMIT_TIMEOUT_MS,
            MAX_RETRANSMIT_ATTEMPTS,
        ) {
            RetransmitAction::Send(frame) => {
                #[cfg(feature = "hardware-e2e")]
                if super::mirror_e2e_fault::observe_retransmission(frame.header.tx_sequence) {
                    log::info!(
                        "@HIDSHIFT-MIRROR:LINK_CRC_RETRIED,{}",
                        frame.header.tx_sequence
                    );
                }
                Some(frame)
            }
            RetransmitAction::LinkResetRequired => {
                self.reset_outbound();
                self.queue_hello(now_ms)
            }
            RetransmitAction::Idle if !self.hello_confirmed && self.sender.pending_len() == 0 => {
                self.queue_hello(now_ms)
            }
            RetransmitAction::Idle
                if self.hello_confirmed
                    && self.update_inflight.is_none()
                    && UPDATE_REQUEST.is_empty()
                    && self.sender.pending_len() < LINK_TX_WINDOW =>
            {
                self.queue_next_command(inputs, commands, now_ms)
            }
            RetransmitAction::Idle => None,
        };
        let mut frame = update.or(frame).or_else(|| {
            (self.ack_pending || now_ms.saturating_sub(self.last_sent_ms) >= HEARTBEAT_INTERVAL_MS)
                .then(|| LinkFrame::empty(self.sender.session_id()))
        })?;
        frame.set_ack(self.receiver.session_id(), self.receiver.cumulative_ack());
        self.last_sent_ms = now_ms;
        self.ack_pending = false;
        Some(frame)
    }

    fn can_receive_update(&self) -> bool {
        self.update_inflight.is_none()
            && (!self.hello_confirmed
                || !self.device_update_supported
                || self.sender.pending_len() == 0)
    }

    fn queue_device_update(&mut self, now_ms: u64) -> Option<LinkFrame> {
        let request = UPDATE_REQUEST.try_receive().ok()?;
        if self.hello_confirmed
            && self.device_update_supported
            && Instant::now() < request.deadline
            && let Ok(frame) = queue_record(
                &mut self.sender,
                RECORD_ENTER_UPDATE_MODE,
                &request.mode.encode(),
                now_ms,
            )
        {
            // Keep this operation out of the replay journal. It must never
            // run in the new session after the Device has rebooted.
            self.update_inflight = Some((frame.header.tx_sequence, request.deadline));
            return Some(frame);
        }
        UPDATE_RESULT.signal((request.deadline, ManagementResult::Unavailable));
        None
    }

    fn queue_hello(&mut self, now_ms: u64) -> Option<LinkFrame> {
        let frame = queue_hello(&mut self.sender, now_ms)?;
        self.hello_inflight = true;
        Some(frame)
    }

    fn queue_next_command(
        &mut self,
        inputs: &WiredInputReceiver,
        commands: &DeviceCommandReceiver,
        now_ms: u64,
    ) -> Option<LinkFrame> {
        let queued = if let Some(frame) = self.delivery.next_retry() {
            self.sender.queue_replay(&frame, now_ms).map_err(|_| ())
        } else if let Ok(input) = inputs.try_receive() {
            #[cfg(feature = "hardware-e2e")]
            let sequence = match input.report {
                WiredInputReport::Standard { .. } => self
                    .traces
                    .register(input.trace, Instant::now().as_micros()),
                _ => 0,
            };
            #[cfg(not(feature = "hardware-e2e"))]
            let sequence = 0;
            queue_input(&mut self.sender, input.report, sequence, now_ms)
        } else if self.sender.pending_len() == 0
            && (self.expanding_control_response.is_some() || !commands.is_empty())
        {
            // Queue one bulk fragment at a time so input can use the next slot.
            self.queue_bulk_command(commands, now_ms)?
        } else {
            return None;
        };

        match queued {
            Ok(frame) => {
                let _ = self.delivery.record_queued(frame);
                Some(frame)
            }
            Err(()) => {
                log::warn!("mirror-uart: failed to encode command");
                None
            }
        }
    }

    #[inline(never)]
    fn queue_bulk_command(
        &mut self,
        commands: &DeviceCommandReceiver,
        now_ms: u64,
    ) -> Option<Result<LinkFrame, ()>> {
        let (response, offset) = match self.expanding_control_response {
            Some(pending) => pending,
            None => match commands.try_receive().ok()? {
                DeviceTaskCommand::ControlResponse(response) => (response, 0),
                command => return Some(queue_command(&mut self.sender, command, now_ms)),
            },
        };
        Some(
            queue_control_response_fragment(&mut self.sender, response, offset, now_ms).map(
                |(frame, next_offset, last)| {
                    self.expanding_control_response = (!last).then_some((response, next_offset));
                    frame
                },
            ),
        )
    }

    fn deadline(&self) -> Instant {
        let mut next_ms = self.last_sent_ms + HEARTBEAT_INTERVAL_MS;
        if let Some(retry) = self.sender.retransmit_at(RETRANSMIT_TIMEOUT_MS) {
            next_ms = next_ms.min(retry);
        }
        if let Some(last) = self.last_peer_ms {
            next_ms = next_ms.min(last + LINK_LOSS_TIMEOUT_MS);
        }
        if let Some((_, deadline)) = self.update_inflight {
            return Instant::from_millis(next_ms).min(deadline);
        }
        Instant::from_millis(next_ms)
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

#[embassy_executor::task]
pub async fn mirror_uart_task(
    inputs: WiredInputReceiver,
    commands: DeviceCommandReceiver,
    runtime: RuntimeSender,
    uart: MirrorUart,
) {
    let MirrorUart { resources, link } = uart;
    let (mut rx, mut tx) = open_uart(resources).split();
    let mut parser = LinkFrameParser::default();
    let mut read = [0; LINK_FRAME_CAPACITY];

    loop {
        let now = Instant::now();
        let now_ms = now.as_millis();
        link.expire_peer(now_ms);
        let runtime_pending = link.report_to_runtime(&runtime, now_ms);
        #[cfg(feature = "hardware-e2e")]
        if let Some(until_ms) = super::mirror_e2e_fault::mute_until(now_ms) {
            if matches!(
                select(
                    Timer::at(Instant::from_millis(until_ms.min(now_ms + 10))),
                    rx.read_async(&mut read)
                )
                .await,
                Either::Second(_)
            ) {
                parser.discard_until_delimiter();
            }
            continue;
        }

        if let Some(frame) = link.next_frame(&inputs, &commands, now_ms) {
            if let Ok(bytes) = frame.encode() {
                #[cfg(feature = "hardware-e2e")]
                let mut bytes = bytes;
                #[cfg(feature = "hardware-e2e")]
                if is_e2e_faultable_input(&frame)
                    && super::mirror_e2e_fault::corrupt_tx_if_requested(
                        frame.header.tx_sequence,
                        &mut bytes,
                    )
                {
                    log::info!(
                        "@HIDSHIFT-MIRROR:LINK_CRC_INJECTED,{}",
                        frame.header.tx_sequence
                    );
                }
                #[cfg(feature = "hardware-e2e")]
                let mut async_us = None;
                match write_frame(
                    &mut tx,
                    &bytes,
                    #[cfg(feature = "hardware-e2e")]
                    &mut async_us,
                )
                .await
                {
                    Ok(()) =>
                    {
                        #[cfg(feature = "hardware-e2e")]
                        if let Some(id) = measured_input_sequence(&frame) {
                            link.traces
                                .fifo_written(id, Instant::now().as_micros(), async_us);
                        }
                    }
                    result => log::warn!("mirror-uart: UART write incomplete {:?}", result),
                }
            }
        }

        let can_input = link.hello_confirmed
            && link.update_inflight.is_none()
            && UPDATE_REQUEST.is_empty()
            && link.sender.pending_len() < LINK_TX_WINDOW;
        let can_command = can_input && link.sender.pending_len() == 0;
        let can_update = link.can_receive_update();
        let mut deadline = link.deadline();
        if runtime_pending {
            deadline = deadline.min(now + Duration::from_millis(1));
        }
        let ready = async {
            select4(
                async {
                    if can_input {
                        inputs.ready_to_receive().await
                    } else {
                        core::future::pending().await
                    }
                },
                async {
                    if can_command {
                        commands.ready_to_receive().await
                    } else {
                        core::future::pending().await
                    }
                },
                async {
                    #[cfg(feature = "hardware-e2e")]
                    super::mirror_e2e_fault::wait_for_mute_request().await;
                    #[cfg(not(feature = "hardware-e2e"))]
                    core::future::pending::<()>().await
                },
                async {
                    if can_update {
                        UPDATE_REQUEST.ready_to_receive().await;
                    } else {
                        core::future::pending().await
                    }
                },
            )
            .await;
        };
        if let Either3::First(result) =
            select3(rx.read_async(&mut read), Timer::at(deadline), ready).await
        {
            match result {
                Ok(length) => {
                    let received = Instant::now();
                    for frame in read[..length]
                        .iter()
                        .filter_map(|&byte| parser.push(byte))
                        .flatten()
                    {
                        link.receive(&frame, received);
                        link.report_to_runtime(&runtime, received.as_millis());
                    }
                }
                Err(_) => parser.discard_until_delimiter(),
            }
        }
    }
}

async fn write_frame(
    tx: &mut UartTx<'_, esp_hal::Async>,
    mut bytes: &[u8],
    #[cfg(feature = "hardware-e2e")] async_us: &mut Option<u64>,
) -> Result<(), esp_hal::uart::TxError> {
    #[cfg(feature = "hardware-e2e")]
    let force_async =
        super::wired_e2e::FORCE_ASYNC_WRITE.load(core::sync::atomic::Ordering::Relaxed);
    #[cfg(not(feature = "hardware-e2e"))]
    let force_async = false;
    while !bytes.is_empty() {
        let written = if !force_async && tx.write_ready() {
            tx.write(bytes)?
        } else {
            // A single writer owns the FIFO. Once it is full the HAL arms
            // TX_FIFO_EMPTY and resumes this frame without waiting for TX_DONE.
            #[cfg(feature = "hardware-e2e")]
            let started = Instant::now();
            let count = tx.write_async(bytes).await?;
            #[cfg(feature = "hardware-e2e")]
            {
                *async_us = Some(async_us.unwrap_or(0) + started.elapsed().as_micros());
            }
            count
        };
        bytes = &bytes[written..];
    }
    Ok(())
}

#[cfg(feature = "hardware-e2e")]
fn measured_input_sequence(frame: &LinkFrame) -> Option<u16> {
    let record = RecordIter::new(frame.payload(), frame.header.record_count)
        .next()?
        .ok()?;
    if record.record_type != RECORD_STANDARD_INPUT_REPORT {
        return None;
    }
    let report = StandardInputReport::decode(record.data).ok()?;
    (report.sequence != 0).then_some(report.sequence)
}

fn is_device_hello(frame: &LinkFrame) -> bool {
    RecordIter::new(frame.payload(), frame.header.record_count).any(|record| {
        record.is_ok_and(|record| {
            matches!(record.record_type, RECORD_HELLO | RECORD_HELLO_ACK)
                && Hello::decode(record.data).is_ok_and(|hello| {
                    hello.role == InterchipRole::Device
                        && hello.protocol_version == LINK_PROTOCOL_VERSION
                })
        })
    })
}

#[cfg(feature = "hardware-e2e")]
fn is_e2e_faultable_input(frame: &LinkFrame) -> bool {
    RecordIter::new(frame.payload(), frame.header.record_count).any(|record| {
        record.is_ok_and(|record| {
            matches!(
                record.record_type,
                RECORD_RAW_ENDPOINT_IN | RECORD_STANDARD_INPUT_REPORT
            )
        })
    })
}

fn queue_hello(sender: &mut ReliableSender, now_ms: u64) -> Option<LinkFrame> {
    let hello = Hello {
        role: InterchipRole::Host,
        protocol_version: LINK_PROTOCOL_VERSION,
        firmware_major: 0,
        firmware_minor: 2,
        capabilities: HOST_CAPABILITIES,
        active_profile_hash: 0,
    }
    .encode();
    queue_record(sender, RECORD_HELLO, &hello, now_ms).ok()
}

fn queue_input(
    sender: &mut ReliableSender,
    input: WiredInputReport,
    sequence: u16,
    now_ms: u64,
) -> Result<LinkFrame, ()> {
    match input {
        WiredInputReport::Standard { report, reason } => {
            let report = StandardInputReport {
                flags: notify_reason_flags(reason),
                sequence,
                report,
            };
            let (bytes, length) = report.encode();
            queue_record(
                sender,
                RECORD_STANDARD_INPUT_REPORT,
                &bytes[..usize::from(length)],
                now_ms,
            )
        }
        WiredInputReport::ReleaseAll => {
            queue_record(sender, RECORD_STANDARD_RELEASE_ALL, &[], now_ms)
        }
        WiredInputReport::Raw(report) => {
            let mut bytes = [0; hidshift::interchip::message::RAW_ENDPOINT_MAX_WIRE_LEN];
            let length = report.encode(&mut bytes).map_err(|_| ())?;
            queue_record(sender, RECORD_RAW_ENDPOINT_IN, &bytes[..length], now_ms)
        }
    }
}

fn queue_command(
    sender: &mut ReliableSender,
    command: DeviceTaskCommand,
    now_ms: u64,
) -> Result<LinkFrame, ()> {
    match command {
        DeviceTaskCommand::StandardReport { .. }
        | DeviceTaskCommand::RawEndpointIn(_)
        | DeviceTaskCommand::ReleaseAll => Err(()),
        DeviceTaskCommand::ActivateFallback { operation_id } => queue_record(
            sender,
            RECORD_FORCE_FALLBACK,
            &operation_id.to_le_bytes(),
            now_ms,
        )
        .map_err(|_| ()),
        DeviceTaskCommand::ActivateMirror(activate) => {
            let frame = queue_record(sender, RECORD_ACTIVATE_PROFILE, &activate.encode(), now_ms)
                .map_err(|_| ())?;
            log::info!(
                "mirror-uart: activate op={} hash={:08x}",
                activate.operation_id,
                activate.profile_hash
            );
            Ok(frame)
        }
        DeviceTaskCommand::ProfileBegin(begin) => {
            queue_record(sender, RECORD_PROFILE_BEGIN, &begin.encode(), now_ms).map_err(|_| ())
        }
        DeviceTaskCommand::ProfileChunk(chunk) => {
            let mut data = [0; 104];
            let length = chunk.as_borrowed().encode(&mut data).map_err(|_| ())?;
            queue_record(sender, RECORD_PROFILE_CHUNK, &data[..length], now_ms).map_err(|_| ())
        }
        DeviceTaskCommand::ProfileCommit { transfer_id } => queue_record(
            sender,
            RECORD_PROFILE_COMMIT,
            &transfer_id.to_le_bytes(),
            now_ms,
        )
        .map_err(|_| ()),
        DeviceTaskCommand::ControlResponse(_) => Err(()),
        DeviceTaskCommand::ManagementResponse(response) => queue_record(
            sender,
            RECORD_MANAGEMENT_RESPONSE,
            &response.encode(),
            now_ms,
        )
        .map_err(|_| ()),
        DeviceTaskCommand::ManagementEvent(event) => {
            queue_record(sender, RECORD_MANAGEMENT_EVENT, &event.encode(), now_ms).map_err(|_| ())
        }
    }
}

fn queue_control_response_fragment(
    sender: &mut ReliableSender,
    response: hidshift::interchip::MirrorControlResponse,
    offset: usize,
    now_ms: u64,
) -> Result<(LinkFrame, usize, bool), ()> {
    let fragment = ControlResponseFragment::from_response(response, offset).map_err(|_| ())?;
    let mut data = [0; hidshift::interchip::CONTROL_RESPONSE_FRAGMENT_MAX_WIRE_LEN];
    let length = fragment.encode(&mut data).map_err(|_| ())?;
    let frame =
        queue_record(sender, RECORD_CONTROL_RESPONSE, &data[..length], now_ms).map_err(|_| ())?;
    Ok((
        frame,
        offset + fragment.data().len(),
        fragment.flags & CONTROL_FRAGMENT_LAST != 0,
    ))
}

fn queue_record(
    sender: &mut ReliableSender,
    record_type: u8,
    data: &[u8],
    now_ms: u64,
) -> Result<LinkFrame, ()> {
    let mut payload = [0u8; LINK_PAYLOAD_CAPACITY];
    let (length, count) = encode_records(
        &[Record {
            record_type,
            flags: 0,
            data,
        }],
        &mut payload,
    )
    .map_err(|_| ())?;
    sender
        .queue(&payload[..length as usize], count, now_ms)
        .map_err(|_| ())
}

#[derive(Default)]
struct ProcessedRecords {
    wired_leds: Option<KeyboardLedState>,
    profile_result: Option<ProfileResult>,
    raw_endpoint_out: Option<RawEndpointReport>,
    control_request: Option<MirrorControlRequest>,
    management_request: Option<ManagementRequest>,
    usb_state: Option<UsbState>,
}

impl ProcessedRecords {
    fn is_empty(&self) -> bool {
        let Self {
            wired_leds,
            profile_result,
            raw_endpoint_out,
            control_request,
            management_request,
            usb_state,
        } = self;
        wired_leds.is_none()
            && profile_result.is_none()
            && raw_endpoint_out.is_none()
            && control_request.is_none()
            && management_request.is_none()
            && usb_state.is_none()
    }
}

fn process_records(
    frame: &LinkFrame,
    hello_confirmed: &mut bool,
    device_update_supported: &mut bool,
    usb_state: &mut Option<UsbState>,
    control_request_assembler: &mut ControlRequestAssembler,
    #[cfg(feature = "hardware-e2e")] trace_context: (&mut PendingTraces, u64),
) -> Result<ProcessedRecords, ()> {
    let mut processed = ProcessedRecords::default();
    let mut records = RecordIter::new(frame.payload(), frame.header.record_count);
    for record in records.by_ref() {
        let record = record.map_err(|_| ())?;
        match record.record_type {
            RECORD_HELLO => {
                let hello = Hello::decode(record.data).map_err(|_| ())?;
                if hello.role != InterchipRole::Device
                    || hello.protocol_version != LINK_PROTOCOL_VERSION
                {
                    return Err(());
                }
                *hello_confirmed = false;
                *device_update_supported = false;
                *usb_state = None;
            }
            RECORD_HELLO_ACK => {
                let hello = Hello::decode(record.data).map_err(|_| ())?;
                *hello_confirmed = hello.role == InterchipRole::Device
                    && hello.protocol_version == LINK_PROTOCOL_VERSION
                    && hello.capabilities & REQUIRED_DEVICE_CAPABILITIES
                        == REQUIRED_DEVICE_CAPABILITIES;
                *device_update_supported =
                    *hello_confirmed && hello.capabilities & CAPABILITY_USB_UPDATE != 0;
                if !*hello_confirmed {
                    *usb_state = None;
                }
            }
            RECORD_USB_STATE => {
                let state = UsbState::decode(record.data).map_err(|_| ())?;
                *usb_state = Some(state);
                processed.usb_state = Some(state);
            }
            RECORD_LINK_RESET => {
                *hello_confirmed = false;
                *device_update_supported = false;
                *usb_state = None;
                control_request_assembler.reset();
            }
            RECORD_STANDARD_OUTPUT_REPORT => {
                let report = StandardOutputReport::decode(record.data).map_err(|_| ())?;
                if report.kind != 1 {
                    return Err(());
                }
                let [bits] = report.data() else {
                    return Err(());
                };
                processed.wired_leds = Some(KeyboardLedState::from_bits_truncate(*bits));
            }
            #[cfg(feature = "hardware-e2e")]
            hidshift::interchip::message::RECORD_USB_INPUT_COMPLETE => {
                let (timing, sequences) =
                    hidshift::interchip::usb_input::UsbCompletionTiming::decode(record.data)
                        .ok_or(())?;
                for sequence in sequences {
                    trace_context.0.complete(sequence, trace_context.1, timing);
                }
            }
            RECORD_PROFILE_RESULT => {
                let result = ProfileResult::decode(record.data).map_err(|_| ())?;
                log::info!(
                    "mirror-uart: profile result transfer={} hash={:08x} status={} reason={} detail={}",
                    result.transfer_id,
                    result.profile_hash,
                    result.status as u8,
                    result.reject_reason,
                    result.detail
                );
                processed.profile_result = Some(result);
            }
            RECORD_RAW_ENDPOINT_OUT => {
                processed.raw_endpoint_out =
                    Some(RawEndpointReport::decode(record.data).map_err(|_| ())?);
            }
            RECORD_CONTROL_REQUEST => {
                processed.control_request = control_request_assembler
                    .push(ControlRequestFragment::decode(record.data).map_err(|_| ())?)
                    .map_err(|_| ())?;
            }
            RECORD_MANAGEMENT_REQUEST => {
                processed.management_request =
                    Some(ManagementRequest::decode(record.data).map_err(|_| ())?);
            }
            _ => {}
        }
    }
    records.finish().map_err(|_| ())?;
    Ok(processed)
}

fn availability(
    hello_confirmed: bool,
    usb_state: Option<UsbState>,
    last_peer_ms: Option<u64>,
    now_ms: u64,
) -> OutputTargetAvailability {
    if last_peer_ms.is_none_or(|last| now_ms.saturating_sub(last) >= LINK_LOSS_TIMEOUT_MS)
        || !hello_confirmed
    {
        return OutputTargetAvailability::Unavailable;
    }
    match usb_state {
        Some(state) if state.healthy && state.attached && state.configured => {
            OutputTargetAvailability::Ready
        }
        Some(state) if !state.healthy => OutputTargetAvailability::Unavailable,
        _ => OutputTargetAvailability::ConnectedNotReady,
    }
}

fn report_availability(
    sender: &Sender<
        'static,
        CriticalSectionRawMutex,
        RuntimeInputMessage,
        RUNTIME_INPUT_QUEUE_CAPACITY,
    >,
    desired: OutputTargetAvailability,
    reported: &mut Option<OutputTargetAvailability>,
) {
    if *reported == Some(desired) {
        return;
    }
    if sender
        .try_send(RuntimeInputMessage::BridgeEvent(
            BridgeEvent::WiredAvailabilityChanged {
                availability: desired,
            },
        ))
        .is_ok()
    {
        *reported = Some(desired);
    }
}

fn report_wired_leds(
    sender: &Sender<
        'static,
        CriticalSectionRawMutex,
        RuntimeInputMessage,
        RUNTIME_INPUT_QUEUE_CAPACITY,
    >,
    pending: &mut Option<KeyboardLedState>,
) {
    let Some(leds) = *pending else {
        return;
    };
    if sender
        .try_send(RuntimeInputMessage::BridgeEvent(
            BridgeEvent::WiredKeyboardLedChanged { leds },
        ))
        .is_ok()
    {
        #[cfg(feature = "hardware-e2e")]
        log::info!("@HIDSHIFT-MIRROR:WIRED_LEDS,{:02X}", leds.bits());
        *pending = None;
    }
}

fn report_profile_result(
    sender: &Sender<
        'static,
        CriticalSectionRawMutex,
        RuntimeInputMessage,
        RUNTIME_INPUT_QUEUE_CAPACITY,
    >,
    pending: &mut Option<ProfileResult>,
) {
    let Some(result) = *pending else {
        return;
    };
    if sender
        .try_send(RuntimeInputMessage::DeviceProfileResult(result))
        .is_ok()
    {
        *pending = None;
    }
}

fn report_raw_endpoint_out(
    sender: &Sender<
        'static,
        CriticalSectionRawMutex,
        RuntimeInputMessage,
        RUNTIME_INPUT_QUEUE_CAPACITY,
    >,
    pending: &mut Option<RawEndpointReport>,
) {
    let Some(report) = *pending else {
        return;
    };
    if sender
        .try_send(RuntimeInputMessage::MirrorEndpointOut(report))
        .is_ok()
    {
        #[cfg(feature = "hardware-e2e")]
        log::info!(
            "@HIDSHIFT-MIRROR:RAW_OUT,{:02X},{},{:02X?}",
            report.endpoint_address,
            report.data().len(),
            report.data()
        );
        #[cfg(feature = "hardware-e2e")]
        log::info!(
            "@HIDSHIFT-MIRROR:RAW_OUT_CRC,{:02X},{},{:04X}",
            report.endpoint_address,
            report.data().len(),
            hidshift::checksum::crc16_ccitt_false(report.data())
        );
        *pending = None;
    }
}

fn report_control_request(
    sender: &Sender<
        'static,
        CriticalSectionRawMutex,
        RuntimeInputMessage,
        RUNTIME_INPUT_QUEUE_CAPACITY,
    >,
    pending: &mut Option<MirrorControlRequest>,
) {
    let Some(request) = *pending else {
        return;
    };
    if sender
        .try_send(RuntimeInputMessage::MirrorControlRequest(request))
        .is_ok()
    {
        #[cfg(feature = "hardware-e2e")]
        log::info!(
            "@HIDSHIFT-MIRROR:CONTROL_REQUEST,{},{:02X?},{},{:04X}",
            request.request_id,
            request.setup_packet,
            request.data().len(),
            hidshift::checksum::crc16_ccitt_false(request.data())
        );
        *pending = None;
    }
}

fn report_management_request(
    sender: &Sender<
        'static,
        CriticalSectionRawMutex,
        RuntimeInputMessage,
        RUNTIME_INPUT_QUEUE_CAPACITY,
    >,
    pending: &mut Option<ManagementRequest>,
    now_ms: u64,
) {
    let Some(request) = *pending else {
        return;
    };
    if sender
        .try_send(RuntimeInputMessage::ManagementRequest {
            destination: ManagementDestination::WiredHid,
            request,
            now_ms,
        })
        .is_ok()
    {
        *pending = None;
    }
}

fn report_device_usb_state(
    sender: &Sender<
        'static,
        CriticalSectionRawMutex,
        RuntimeInputMessage,
        RUNTIME_INPUT_QUEUE_CAPACITY,
    >,
    pending: &mut Option<UsbState>,
) {
    let Some(state) = *pending else {
        return;
    };
    if sender
        .try_send(RuntimeInputMessage::DeviceUsbState(state))
        .is_ok()
    {
        *pending = None;
    }
}

const fn notify_reason_flags(reason: NotifyReason) -> u8 {
    match reason {
        NotifyReason::Input => 0,
        NotifyReason::InputEdge => 1 << 0,
        NotifyReason::InputRelease => 1 << 1,
        NotifyReason::TargetSwitchRelease => 1 << 2,
        NotifyReason::UsbDeviceRemovedRelease => 1 << 3,
        NotifyReason::SafetyRelease => 1 << 4,
    }
}

const fn nonzero_session(value: u32) -> u32 {
    if value == 0 { 1 } else { value }
}
