use super::tx_hot::queue_record;
use super::{
    DEVICE_LINK_SESSION, DeviceCommandReceiver, HOST_CAPABILITIES, REQUIRED_DEVICE_CAPABILITIES,
    RETRANSMIT_TIMEOUT_MS, RuntimeSender, UPDATE_REQUEST, UPDATE_RESULT,
};
use crate::telemetry::{self, LinkTrace};
use embassy_time::Instant;
use hidshift::bridge::BridgeEvent;
use hidshift::input::KeyboardLedState;
use hidshift::interchip::message::{
    CAPABILITY_USB_UPDATE, RECORD_ACTIVATE_PROFILE, RECORD_CONTROL_REQUEST,
    RECORD_CONTROL_RESPONSE, RECORD_ENTER_UPDATE_MODE, RECORD_FORCE_FALLBACK, RECORD_HELLO,
    RECORD_HELLO_ACK, RECORD_LINK_RESET, RECORD_MANAGEMENT_EVENT, RECORD_MANAGEMENT_REQUEST,
    RECORD_MANAGEMENT_RESPONSE, RECORD_PROFILE_BEGIN, RECORD_PROFILE_CHUNK, RECORD_PROFILE_COMMIT,
    RECORD_PROFILE_RESULT, RECORD_RAW_ENDPOINT_OUT, RECORD_STANDARD_OUTPUT_REPORT,
    RECORD_USB_STATE,
};
use hidshift::interchip::{
    CONTROL_FRAGMENT_LAST, ControlRequestAssembler, ControlRequestFragment,
    ControlResponseFragment, HEARTBEAT_INTERVAL_MS, Hello, InterchipRole, LINK_LOSS_TIMEOUT_MS,
    LINK_PROTOCOL_VERSION, LinkFrame, MirrorControlRequest, MirrorControlResponse, ProfileResult,
    RawEndpointReport, ReceiveDisposition, RecordIter, ReliableDeliveryQueue, ReliableReceiver,
    ReliableSender, StandardOutputReport, UsbState,
};
use hidshift::management::ManagementResult;
use hidshift::output_target::OutputTargetAvailability;
use hidshift::runtime::DeviceTaskCommand;
use hidshift::runtime::message::ControlMessage;
use hidshift::{ManagementDestination, ManagementRequest};

pub(super) struct HostLink {
    pub(super) sender: ReliableSender,
    pub(super) receiver: ReliableReceiver,
    pub(super) delivery: ReliableDeliveryQueue<LinkFrame>,
    control_request_assembler: ControlRequestAssembler,
    pub(super) expanding_control_response: Option<(MirrorControlResponse, usize)>,
    pub(super) hello_confirmed: bool,
    hello_inflight: bool,
    device_update_supported: bool,
    pub(super) update_inflight: Option<(u16, Instant)>,
    pub(super) ack_pending: bool,
    usb_state: Option<UsbState>,
    last_peer_ms: Option<u64>,
    pub(super) last_sent_ms: u64,
    reported_availability: Option<OutputTargetAvailability>,
    pending: ProcessedRecords,
    pub(super) traces: LinkTrace,
}

impl HostLink {
    pub(super) fn new(session_id: u32) -> Self {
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
            traces: LinkTrace::new(),
        }
    }

    pub(super) fn reset_outbound(&mut self) {
        if let Some((_, deadline)) = self.update_inflight.take() {
            UPDATE_RESULT.signal((deadline, ManagementResult::Unavailable));
        }
        let session = nonzero_session(self.sender.session_id().wrapping_add(1));
        self.sender.reset_session(session);
        self.delivery.retry_after_session_reset();
        self.control_request_assembler.reset();
        if self.hello_confirmed {
            DEVICE_LINK_SESSION.sender().send(None);
        }
        self.hello_confirmed = false;
        self.hello_inflight = false;
        self.device_update_supported = false;
        self.usb_state = None;
    }

    pub(super) fn expire_peer(&mut self, now_ms: u64) {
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

    pub(super) fn receive(&mut self, frame: &LinkFrame, now: Instant) {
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
            &mut self.traces,
            now,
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

    pub(super) fn report_to_runtime(&mut self, runtime: &RuntimeSender, now_ms: u64) -> bool {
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

    pub(super) fn can_receive_update(&self) -> bool {
        self.update_inflight.is_none()
            && (!self.hello_confirmed
                || !self.device_update_supported
                || self.sender.pending_len() == 0)
    }

    #[cold]
    #[inline(never)]
    pub(super) fn queue_device_update(&mut self, now_ms: u64) -> Option<LinkFrame> {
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

    pub(super) fn queue_hello(&mut self, now_ms: u64) -> Option<LinkFrame> {
        let frame = queue_hello(&mut self.sender, now_ms)?;
        self.hello_inflight = true;
        Some(frame)
    }

    #[inline(never)]
    pub(super) fn queue_bulk_command(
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

    pub(super) fn deadline(&self) -> Instant {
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

#[inline(never)]
fn process_records(
    frame: &LinkFrame,
    hello_confirmed: &mut bool,
    device_update_supported: &mut bool,
    usb_state: &mut Option<UsbState>,
    control_request_assembler: &mut ControlRequestAssembler,
    traces: &mut LinkTrace,
    now: Instant,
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
            hidshift::interchip::message::RECORD_USB_INPUT_COMPLETE => {
                traces.complete(record.data, now)?;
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
    sender: &crate::runtime_task::ControlSender,
    desired: OutputTargetAvailability,
    reported: &mut Option<OutputTargetAvailability>,
) {
    if *reported == Some(desired) {
        return;
    }
    if sender
        .try_send(ControlMessage::BridgeEvent(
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
    sender: &crate::runtime_task::ControlSender,
    pending: &mut Option<KeyboardLedState>,
) {
    let Some(leds) = *pending else {
        return;
    };
    if sender
        .try_send(ControlMessage::BridgeEvent(
            BridgeEvent::WiredKeyboardLedChanged { leds },
        ))
        .is_ok()
    {
        telemetry::wired_leds(leds);
        *pending = None;
    }
}

fn report_profile_result(
    sender: &crate::runtime_task::ControlSender,
    pending: &mut Option<ProfileResult>,
) {
    let Some(result) = *pending else {
        return;
    };
    if sender
        .try_send(ControlMessage::DeviceProfileResult(result))
        .is_ok()
    {
        *pending = None;
    }
}

fn report_raw_endpoint_out(
    sender: &crate::runtime_task::ControlSender,
    pending: &mut Option<RawEndpointReport>,
) {
    let Some(report) = *pending else {
        return;
    };
    if sender
        .try_send(ControlMessage::MirrorEndpointOut(report))
        .is_ok()
    {
        telemetry::raw_out(report);
        *pending = None;
    }
}

fn report_control_request(
    sender: &crate::runtime_task::ControlSender,
    pending: &mut Option<MirrorControlRequest>,
) {
    let Some(request) = *pending else {
        return;
    };
    if sender
        .try_send(ControlMessage::MirrorControlRequest(request))
        .is_ok()
    {
        telemetry::mirror_control_request(request);
        *pending = None;
    }
}

fn report_management_request(
    sender: &crate::runtime_task::ControlSender,
    pending: &mut Option<ManagementRequest>,
    now_ms: u64,
) {
    let Some(request) = *pending else {
        return;
    };
    if sender
        .try_send(ControlMessage::ManagementRequest {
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
    sender: &crate::runtime_task::ControlSender,
    pending: &mut Option<UsbState>,
) {
    let Some(state) = *pending else {
        return;
    };
    if sender
        .try_send(ControlMessage::DeviceUsbState(state))
        .is_ok()
    {
        *pending = None;
    }
}

const fn nonzero_session(value: u32) -> u32 {
    if value == 0 { 1 } else { value }
}
