use heapless::Vec;

use crate::management::{ManagementEvent, ManagementRequest, ManagementResponse};

use super::message::{
    ActivateProfile, CAPABILITY_CONTROL_FORWARDING, CAPABILITY_DYNAMIC_PROFILE,
    CAPABILITY_ENDPOINT_IN, CAPABILITY_ENDPOINT_OUT, CAPABILITY_FALLBACK_PROFILE,
    CAPABILITY_HID_MANAGEMENT, CAPABILITY_PROFILE_FLASH_CACHE, CAPABILITY_STANDARD_WIRED_HID,
    CAPABILITY_USB_STATE_REPORTING, MirrorControlRequest, MirrorControlResponse, ProfileBegin,
    ProfileChunk, ProfileChunkData, ProfileResult, RECORD_ACTIVATE_PROFILE, RECORD_CONTROL_REQUEST,
    RECORD_CONTROL_RESPONSE, RECORD_FORCE_FALLBACK, RECORD_HEARTBEAT, RECORD_HELLO,
    RECORD_HELLO_ACK, RECORD_LINK_RESET, RECORD_MANAGEMENT_EVENT, RECORD_MANAGEMENT_REQUEST,
    RECORD_MANAGEMENT_RESPONSE, RECORD_PROFILE_BEGIN, RECORD_PROFILE_CHUNK, RECORD_PROFILE_COMMIT,
    RECORD_PROFILE_RESULT, RECORD_RAW_ENDPOINT_IN, RECORD_RAW_ENDPOINT_OUT,
    RECORD_STANDARD_INPUT_REPORT, RECORD_STANDARD_OUTPUT_REPORT, RECORD_STANDARD_RELEASE_ALL,
    RECORD_USB_STATE,
};
use super::message::{CAPABILITY_USB_UPDATE, DeviceUpdateMode, RECORD_ENTER_UPDATE_MODE};
use super::{
    ControlRequestFragment, ControlResponseAssembler, ControlResponseFragment,
    HEARTBEAT_INTERVAL_MS, Hello, InterchipRole, LINK_PAYLOAD_CAPACITY, LINK_PROTOCOL_VERSION,
    LinkFrame, RawEndpointReport, ReceiveDisposition, Record, RecordIter, ReliableReceiver,
    ReliableSender, RetransmitAction, StandardInputReport, StandardOutputReport, UsbState,
    encode_records,
};

const DEVICE_CAPABILITIES: u32 = CAPABILITY_FALLBACK_PROFILE
    | CAPABILITY_STANDARD_WIRED_HID
    | CAPABILITY_USB_STATE_REPORTING
    | CAPABILITY_HID_MANAGEMENT
    | CAPABILITY_USB_UPDATE;
const RETRANSMIT_TIMEOUT_MS: u64 = 5;
const MAX_RETRANSMIT_ATTEMPTS: u8 = 8;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DeviceLinkEvent {
    StandardInput(StandardInputReport),
    ReleaseAll,
    ForceFallback { operation_id: u32 },
    ActivateProfile(ActivateProfile),
    ProfileBegin(ProfileBegin),
    ProfileChunk(ProfileChunkData),
    ProfileCommit { transfer_id: u32 },
    RawEndpointIn(RawEndpointReport),
    ControlResponse(MirrorControlResponse),
    ManagementResponse(ManagementResponse),
    ManagementEvent(ManagementEvent),
    EnterUpdateMode(DeviceUpdateMode),
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct DeviceLinkDiagnostics {
    pub standard_reports_received: u32,
    pub releases_received: u32,
    pub malformed_frames: u32,
    pub duplicate_frames: u32,
    pub sequence_gaps: u32,
    pub event_overflows: u32,
}

pub struct DeviceLink {
    sender: ReliableSender,
    receiver: ReliableReceiver,
    queued_frame: Option<LinkFrame>,
    host_compatible: bool,
    hello_ack_pending: bool,
    ack_pending: bool,
    last_sent_ms: u64,
    usb_state: UsbState,
    usb_state_dirty: bool,
    diagnostics: DeviceLinkDiagnostics,
    capabilities: u32,
    active_profile_hash: u32,
    control_request_tx: Option<(MirrorControlRequest, u16)>,
    control_response_assembler: ControlResponseAssembler,
    management_request_tx: Option<ManagementRequest>,
}

impl DeviceLink {
    pub fn new(session_id: u32, usb_state: UsbState) -> Self {
        Self::with_capabilities(session_id, usb_state, DEVICE_CAPABILITIES, 0)
    }

    pub fn new_with_profile_storage(
        session_id: u32,
        usb_state: UsbState,
        active_profile_hash: u32,
    ) -> Self {
        Self::with_capabilities(
            session_id,
            usb_state,
            DEVICE_CAPABILITIES
                | CAPABILITY_DYNAMIC_PROFILE
                | CAPABILITY_PROFILE_FLASH_CACHE
                | CAPABILITY_ENDPOINT_IN
                | CAPABILITY_ENDPOINT_OUT
                | CAPABILITY_CONTROL_FORWARDING,
            active_profile_hash,
        )
    }

    fn with_capabilities(
        session_id: u32,
        usb_state: UsbState,
        capabilities: u32,
        active_profile_hash: u32,
    ) -> Self {
        let mut link = Self {
            sender: ReliableSender::new(nonzero_session(session_id)),
            receiver: ReliableReceiver::new(),
            queued_frame: None,
            host_compatible: false,
            hello_ack_pending: false,
            ack_pending: false,
            last_sent_ms: 0,
            usb_state,
            usb_state_dirty: true,
            diagnostics: DeviceLinkDiagnostics::default(),
            capabilities,
            active_profile_hash,
            control_request_tx: None,
            control_response_assembler: ControlResponseAssembler::new(),
            management_request_tx: None,
        };
        link.queued_frame = link.queue_hello(0);
        link
    }

    pub const fn host_compatible(&self) -> bool {
        self.host_compatible
    }

    pub const fn host_session(&self) -> Option<u32> {
        self.receiver.session_id()
    }

    pub const fn diagnostics(&self) -> DeviceLinkDiagnostics {
        self.diagnostics
    }

    pub fn update_usb_state(&mut self, state: UsbState, now_ms: u64) {
        self.usb_state = state;
        self.usb_state_dirty = true;
        if self.host_compatible && !self.hello_ack_pending && self.queued_frame.is_none() {
            self.queued_frame = self.queue_dirty_usb_state(now_ms);
        }
    }

    pub fn queue_standard_output(&mut self, report: StandardOutputReport, now_ms: u64) -> bool {
        if !self.host_compatible || self.hello_ack_pending || self.queued_frame.is_some() {
            return false;
        }
        let data = report.encode();
        self.queued_frame = self.queue_record(RECORD_STANDARD_OUTPUT_REPORT, &data, now_ms);
        self.queued_frame.is_some()
    }

    #[cfg(feature = "hardware-e2e")]
    pub fn queue_usb_input_complete(
        &mut self,
        sequences: &[u16],
        timing: super::usb_input::UsbCompletionTiming,
        now_ms: u64,
    ) -> bool {
        use super::{message::RECORD_USB_INPUT_COMPLETE, usb_input::COMPLETION_SEQUENCES_MAX};

        if !self.host_compatible
            || self.hello_ack_pending
            || self.queued_frame.is_some()
            || sequences.is_empty()
            || sequences.len() > COMPLETION_SEQUENCES_MAX
        {
            return false;
        }
        const PREFIX: usize = super::usb_input::UsbCompletionTiming::PREFIX_LEN;
        let mut bytes = [0; PREFIX + COMPLETION_SEQUENCES_MAX * 2];
        bytes[..PREFIX].copy_from_slice(&timing.encode());
        for (sequence, pair) in sequences.iter().zip(bytes[PREFIX..].chunks_exact_mut(2)) {
            pair.copy_from_slice(&sequence.to_le_bytes());
        }
        self.queued_frame = self.queue_record(
            RECORD_USB_INPUT_COMPLETE,
            &bytes[..PREFIX + sequences.len() * 2],
            now_ms,
        );
        self.queued_frame.is_some()
    }

    pub fn queue_profile_result(&mut self, result: ProfileResult, now_ms: u64) -> bool {
        if !self.host_compatible || self.hello_ack_pending || self.queued_frame.is_some() {
            return false;
        }
        self.queued_frame = self.queue_record(RECORD_PROFILE_RESULT, &result.encode(), now_ms);
        self.queued_frame.is_some()
    }

    pub fn queue_raw_endpoint_out(&mut self, report: RawEndpointReport, now_ms: u64) -> bool {
        if !self.host_compatible || self.hello_ack_pending || self.queued_frame.is_some() {
            return false;
        }
        let mut data = [0; super::message::RAW_ENDPOINT_MAX_WIRE_LEN];
        let Ok(length) = report.encode(&mut data) else {
            return false;
        };
        self.queued_frame = self.queue_record(RECORD_RAW_ENDPOINT_OUT, &data[..length], now_ms);
        self.queued_frame.is_some()
    }

    pub fn queue_control_request(&mut self, request: MirrorControlRequest, now_ms: u64) -> bool {
        if !self.host_compatible
            || self.hello_ack_pending
            || self.queued_frame.is_some()
            || self.control_request_tx.is_some()
        {
            return false;
        }
        self.control_request_tx = Some((request, 0));
        self.queued_frame = self.queue_next_control_request_fragment(now_ms);
        true
    }

    pub fn queue_management_request(&mut self, request: ManagementRequest, now_ms: u64) -> bool {
        if !self.host_compatible
            || self.hello_ack_pending
            || self.queued_frame.is_some()
            || self.management_request_tx.is_some()
        {
            return false;
        }
        self.management_request_tx = Some(request);
        self.queued_frame = self.queue_pending_management_request(now_ms);
        true
    }

    pub fn next_frame(&mut self, now_ms: u64) -> Option<LinkFrame> {
        let mut frame = self
            .queued_frame
            .take()
            .or_else(|| {
                if self.hello_ack_pending {
                    let frame = self.queue_hello_ack_and_usb_state(now_ms)?;
                    self.hello_ack_pending = false;
                    Some(frame)
                } else {
                    None
                }
            })
            .or_else(|| {
                match self.sender.poll_retransmit(
                    now_ms,
                    RETRANSMIT_TIMEOUT_MS,
                    MAX_RETRANSMIT_ATTEMPTS,
                ) {
                    RetransmitAction::Send(frame) => Some(frame),
                    RetransmitAction::LinkResetRequired => self.restart_session(now_ms),
                    RetransmitAction::Idle => None,
                }
            })
            .or_else(|| {
                self.control_request_tx
                    .is_some()
                    .then(|| self.queue_next_control_request_fragment(now_ms))
                    .flatten()
            })
            .or_else(|| {
                self.management_request_tx
                    .is_some()
                    .then(|| self.queue_pending_management_request(now_ms))
                    .flatten()
            })
            .or_else(|| self.queue_dirty_usb_state(now_ms))
            .or_else(|| {
                (self.ack_pending
                    || now_ms.saturating_sub(self.last_sent_ms) >= HEARTBEAT_INTERVAL_MS)
                    .then(|| LinkFrame::empty(self.sender.session_id()))
            })?;
        frame.set_ack(self.receiver.session_id(), self.receiver.cumulative_ack());
        self.ack_pending = false;
        self.last_sent_ms = now_ms;
        Some(frame)
    }

    fn restart_session(&mut self, now_ms: u64) -> Option<LinkFrame> {
        let session = nonzero_session(self.sender.session_id().wrapping_add(1));
        self.sender.reset_session(session);
        self.host_compatible = false;
        self.hello_ack_pending = false;
        self.usb_state_dirty = true;
        self.control_request_tx = None;
        self.control_response_assembler.reset();
        self.management_request_tx = None;
        self.queue_hello(now_ms)
    }

    pub fn is_peer_frame(&self, frame: &LinkFrame) -> bool {
        self.host_compatible
            && self.receiver.session_id() == Some(frame.header.session_id)
            && frame.header.ack_session == self.sender.session_id()
    }

    #[cfg(test)]
    fn handle_frame<const EVENTS: usize>(
        &mut self,
        frame: &LinkFrame,
        now_ms: u64,
        events: &mut Vec<DeviceLinkEvent, EVENTS>,
    ) {
        self.handle_frame_with_capacity(frame, now_ms, events, usize::MAX);
    }

    pub fn handle_frame_with_capacity<const EVENTS: usize>(
        &mut self,
        frame: &LinkFrame,
        now_ms: u64,
        events: &mut Vec<DeviceLinkEvent, EVENTS>,
        standard_capacity: usize,
    ) {
        if usize::from(frame.header.record_count) > EVENTS {
            self.mark_malformed();
            return;
        }
        let previous_session = self.host_session();
        if previous_session != Some(frame.header.session_id) {
            if !contains_compatible_host_hello(frame) || frame.header.tx_sequence != 1 {
                return;
            }
            self.host_compatible = false;
            self.hello_ack_pending = false;
            self.control_request_tx = None;
            self.control_response_assembler.reset();
            self.management_request_tx = None;
            if previous_session.is_some() && frame.header.ack_session != self.sender.session_id() {
                self.queued_frame = self.restart_session(now_ms);
            }
        } else if !self.host_compatible && !contains_compatible_host_hello(frame) {
            if frame.header.ack_session == self.sender.session_id() {
                self.sender.acknowledge(frame.header.cumulative_ack);
            }
            return;
        }
        if frame.header.ack_session == self.sender.session_id() {
            self.sender.acknowledge(frame.header.cumulative_ack);
        }

        let mut receiver = self.receiver;
        let disposition = receiver.receive(frame);
        if matches!(disposition, ReceiveDisposition::Accepted { .. })
            && standard_capacity < usize::from(frame.header.record_count) * 3
            && standard_capacity < standard_input_slots(frame)
        {
            // Keep the cumulative ACK at the last committed sequence. The peer
            // will retry this frame after USB has made room.
            return;
        }
        self.ack_pending |= frame.header.tx_sequence != 0;
        self.receiver = receiver;
        match disposition {
            ReceiveDisposition::Accepted { .. } => {}
            ReceiveDisposition::Duplicate { .. } => {
                self.diagnostics.duplicate_frames =
                    self.diagnostics.duplicate_frames.saturating_add(1);
                return;
            }
            ReceiveDisposition::Gap { .. } => {
                self.diagnostics.sequence_gaps = self.diagnostics.sequence_gaps.saturating_add(1);
                return;
            }
            ReceiveDisposition::Empty | ReceiveDisposition::SessionChanged => return,
        }

        let mut records = RecordIter::new(frame.payload(), frame.header.record_count);
        for record in records.by_ref() {
            let Ok(record) = record else {
                self.mark_malformed();
                return;
            };
            match record.record_type {
                RECORD_HELLO => {
                    let Ok(hello) = Hello::decode(record.data) else {
                        self.mark_malformed();
                        continue;
                    };
                    self.host_compatible = hello.role == InterchipRole::Host
                        && hello.protocol_version == LINK_PROTOCOL_VERSION;
                    if self.host_compatible {
                        self.hello_ack_pending = true;
                    }
                }
                RECORD_HEARTBEAT => {}
                RECORD_ENTER_UPDATE_MODE => {
                    if !self.host_compatible
                        || self.hello_ack_pending
                        || previous_session != Some(frame.header.session_id)
                        || frame.header.ack_session != self.sender.session_id()
                        || frame.header.record_count != 1
                    {
                        self.mark_malformed();
                        continue;
                    }
                    match DeviceUpdateMode::decode(record.data) {
                        Ok(mode) => self.push_event(events, DeviceLinkEvent::EnterUpdateMode(mode)),
                        Err(_) => self.mark_malformed(),
                    }
                }
                RECORD_LINK_RESET => {
                    self.host_compatible = false;
                    self.hello_ack_pending = false;
                    self.usb_state_dirty = true;
                    self.control_request_tx = None;
                    self.control_response_assembler.reset();
                    self.management_request_tx = None;
                    self.queued_frame = self.queue_hello(now_ms);
                }
                RECORD_FORCE_FALLBACK => {
                    let Ok(raw_operation_id) = <[u8; 4]>::try_from(record.data) else {
                        self.mark_malformed();
                        continue;
                    };
                    self.push_event(
                        events,
                        DeviceLinkEvent::ForceFallback {
                            operation_id: u32::from_le_bytes(raw_operation_id),
                        },
                    );
                    self.usb_state_dirty = true;
                    if self.queued_frame.is_none() {
                        self.queued_frame = self.queue_dirty_usb_state(now_ms);
                    }
                }
                RECORD_ACTIVATE_PROFILE if self.host_compatible => {
                    match ActivateProfile::decode(record.data) {
                        Ok(activate) => {
                            self.push_event(events, DeviceLinkEvent::ActivateProfile(activate))
                        }
                        Err(_) => self.mark_malformed(),
                    }
                }
                RECORD_PROFILE_BEGIN if self.host_compatible => {
                    match ProfileBegin::decode(record.data) {
                        Ok(begin) => self.push_event(events, DeviceLinkEvent::ProfileBegin(begin)),
                        Err(_) => self.mark_malformed(),
                    }
                }
                RECORD_PROFILE_CHUNK if self.host_compatible => {
                    match ProfileChunk::decode(record.data) {
                        Ok(chunk) => match ProfileChunkData::from_borrowed(chunk) {
                            Ok(chunk) => {
                                self.push_event(events, DeviceLinkEvent::ProfileChunk(chunk))
                            }
                            Err(_) => self.mark_malformed(),
                        },
                        Err(_) => self.mark_malformed(),
                    }
                }
                RECORD_PROFILE_COMMIT if self.host_compatible => {
                    let Ok(bytes) = <[u8; 4]>::try_from(record.data) else {
                        self.mark_malformed();
                        continue;
                    };
                    self.push_event(
                        events,
                        DeviceLinkEvent::ProfileCommit {
                            transfer_id: u32::from_le_bytes(bytes),
                        },
                    );
                }
                RECORD_RAW_ENDPOINT_IN if self.host_compatible => {
                    match RawEndpointReport::decode(record.data) {
                        Ok(report) => {
                            self.push_event(events, DeviceLinkEvent::RawEndpointIn(report))
                        }
                        Err(_) => self.mark_malformed(),
                    }
                }
                RECORD_CONTROL_RESPONSE if self.host_compatible => {
                    match ControlResponseFragment::decode(record.data)
                        .and_then(|fragment| self.control_response_assembler.push(fragment))
                    {
                        Ok(Some(response)) => {
                            self.push_event(events, DeviceLinkEvent::ControlResponse(response));
                        }
                        Ok(None) => {}
                        Err(_) => self.mark_malformed(),
                    }
                }
                RECORD_STANDARD_INPUT_REPORT if self.host_compatible => {
                    match StandardInputReport::decode(record.data) {
                        Ok(report) => {
                            self.diagnostics.standard_reports_received =
                                self.diagnostics.standard_reports_received.saturating_add(1);
                            self.push_event(events, DeviceLinkEvent::StandardInput(report));
                        }
                        Err(_) => self.mark_malformed(),
                    }
                }
                RECORD_STANDARD_RELEASE_ALL if self.host_compatible => {
                    if record.data.is_empty() {
                        self.diagnostics.releases_received =
                            self.diagnostics.releases_received.saturating_add(1);
                        self.push_event(events, DeviceLinkEvent::ReleaseAll);
                    } else {
                        self.mark_malformed();
                    }
                }
                RECORD_MANAGEMENT_RESPONSE if self.host_compatible => {
                    match ManagementResponse::decode(record.data) {
                        Ok(response) => {
                            self.push_event(events, DeviceLinkEvent::ManagementResponse(response))
                        }
                        Err(_) => self.mark_malformed(),
                    }
                }
                RECORD_MANAGEMENT_EVENT if self.host_compatible => {
                    match ManagementEvent::decode(record.data) {
                        Ok(event) => {
                            self.push_event(events, DeviceLinkEvent::ManagementEvent(event))
                        }
                        Err(_) => self.mark_malformed(),
                    }
                }
                _ => {}
            }
        }
        if records.finish().is_err() {
            self.mark_malformed();
        }
    }

    fn push_event<const EVENTS: usize>(
        &mut self,
        events: &mut Vec<DeviceLinkEvent, EVENTS>,
        event: DeviceLinkEvent,
    ) {
        if events.push(event).is_err() {
            self.diagnostics.event_overflows = self.diagnostics.event_overflows.saturating_add(1);
        }
    }

    fn mark_malformed(&mut self) {
        self.diagnostics.malformed_frames = self.diagnostics.malformed_frames.saturating_add(1);
    }

    fn queue_hello(&mut self, now_ms: u64) -> Option<LinkFrame> {
        let hello = self.device_hello().encode();
        self.queue_record(RECORD_HELLO, &hello, now_ms)
    }

    fn queue_hello_ack_and_usb_state(&mut self, now_ms: u64) -> Option<LinkFrame> {
        let hello = self.device_hello().encode();
        let state = self.usb_state.encode();
        let frame = self.queue_records(
            &[
                Record {
                    record_type: RECORD_HELLO_ACK,
                    flags: 0,
                    data: &hello,
                },
                Record {
                    record_type: RECORD_USB_STATE,
                    flags: 0,
                    data: &state,
                },
            ],
            now_ms,
        );
        if frame.is_some() {
            self.usb_state_dirty = false;
        }
        frame
    }

    fn queue_dirty_usb_state(&mut self, now_ms: u64) -> Option<LinkFrame> {
        if !self.host_compatible || !self.usb_state_dirty {
            return None;
        }
        let state = self.usb_state.encode();
        let frame = self.queue_record(RECORD_USB_STATE, &state, now_ms);
        if frame.is_some() {
            self.usb_state_dirty = false;
        }
        frame
    }

    fn queue_next_control_request_fragment(&mut self, now_ms: u64) -> Option<LinkFrame> {
        let (request, offset) = self.control_request_tx?;
        let fragment = ControlRequestFragment::from_request(request, usize::from(offset)).ok()?;
        let mut data = [0; super::CONTROL_REQUEST_FRAGMENT_MAX_WIRE_LEN];
        let length = fragment.encode(&mut data).ok()?;
        let frame = self.queue_record(RECORD_CONTROL_REQUEST, &data[..length], now_ms)?;
        let next_offset = usize::from(offset) + fragment.data().len();
        if fragment.flags & super::CONTROL_FRAGMENT_LAST != 0 {
            self.control_request_tx = None;
        } else {
            self.control_request_tx = Some((request, next_offset as u16));
        }
        Some(frame)
    }

    fn queue_pending_management_request(&mut self, now_ms: u64) -> Option<LinkFrame> {
        let request = self.management_request_tx?;
        let frame = self.queue_record(RECORD_MANAGEMENT_REQUEST, &request.encode(), now_ms)?;
        self.management_request_tx = None;
        Some(frame)
    }

    fn queue_record(&mut self, record_type: u8, data: &[u8], now_ms: u64) -> Option<LinkFrame> {
        self.queue_records(
            &[Record {
                record_type,
                flags: 0,
                data,
            }],
            now_ms,
        )
    }

    fn queue_records(&mut self, records: &[Record<'_>], now_ms: u64) -> Option<LinkFrame> {
        let mut payload = [0u8; LINK_PAYLOAD_CAPACITY];
        let (length, count) = encode_records(records, &mut payload).ok()?;
        self.sender
            .queue(&payload[..length as usize], count, now_ms)
            .ok()
    }

    const fn device_hello(&self) -> Hello {
        Hello {
            role: InterchipRole::Device,
            protocol_version: LINK_PROTOCOL_VERSION,
            firmware_major: 0,
            firmware_minor: 2,
            capabilities: self.capabilities,
            active_profile_hash: self.active_profile_hash,
        }
    }
}

fn standard_input_slots(frame: &LinkFrame) -> usize {
    RecordIter::new(frame.payload(), frame.header.record_count)
        .filter_map(Result::ok)
        .map(|record| match record.record_type {
            RECORD_STANDARD_INPUT_REPORT => 1,
            RECORD_STANDARD_RELEASE_ALL => 3,
            _ => 0,
        })
        .sum()
}

fn contains_compatible_host_hello(frame: &LinkFrame) -> bool {
    let mut records = RecordIter::new(frame.payload(), frame.header.record_count);
    let found = records.by_ref().any(|record| {
        let Ok(record) = record else {
            return false;
        };
        record.record_type == RECORD_HELLO
            && Hello::decode(record.data).is_ok_and(|hello| {
                hello.role == InterchipRole::Host && hello.protocol_version == LINK_PROTOCOL_VERSION
            })
    });
    found && records.finish().is_ok()
}

const fn nonzero_session(value: u32) -> u32 {
    if value == 0 { 1 } else { value }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::interchip::LINK_TX_WINDOW;
    use crate::management::{ManagementResponsePayload, ManagementResult, ManagementStatus};
    use crate::reports::{Keyboard6KroReport, StandardHidReport};

    fn fallback_state() -> UsbState {
        UsbState {
            attached: true,
            configured: false,
            fallback_active: true,
            healthy: true,
            active_profile_hash: 0,
            error_code: 0,
        }
    }

    fn link_after_startup(id: u32, state: UsbState) -> DeviceLink {
        let mut link = DeviceLink::new(id, state);
        assert!(link.next_frame(0).is_some());
        link
    }

    fn link_after_startup_with_storage(id: u32, state: UsbState, hash: u32) -> DeviceLink {
        let mut link = DeviceLink::new_with_profile_storage(id, state, hash);
        assert!(link.next_frame(0).is_some());
        link
    }

    fn host_frame(sender: &mut ReliableSender, record_type: u8, data: &[u8]) -> LinkFrame {
        let mut payload = [0; LINK_PAYLOAD_CAPACITY];
        let (length, count) = encode_records(
            &[Record {
                record_type,
                flags: 0,
                data,
            }],
            &mut payload,
        )
        .unwrap();
        let mut frame = sender.queue(&payload[..length as usize], count, 0).unwrap();
        frame.header.ack_session = 2;
        frame
    }

    #[test]
    fn update_requires_established_session_and_is_applied_once() {
        let mut device = link_after_startup(2, fallback_state());
        let mut host = ReliableSender::new(9);
        let mut events = Vec::<DeviceLinkEvent, 4>::new();
        let mode = DeviceUpdateMode::UsbJtag;
        device.handle_frame(
            &host_frame(&mut host, RECORD_ENTER_UPDATE_MODE, &mode.encode()),
            0,
            &mut events,
        );
        assert!(events.is_empty());
        host.reset_session(9);
        let hello = Hello {
            role: InterchipRole::Host,
            protocol_version: LINK_PROTOCOL_VERSION,
            firmware_major: 0,
            firmware_minor: 2,
            capabilities: 0,
            active_profile_hash: 0,
        };
        device.handle_frame(
            &host_frame(&mut host, RECORD_HELLO, &hello.encode()),
            1,
            &mut events,
        );
        device.handle_frame(
            &host_frame(&mut host, RECORD_ENTER_UPDATE_MODE, &mode.encode()),
            2,
            &mut events,
        );
        assert!(events.is_empty());
        assert!(device.next_frame(2).is_some());
        let mut unrelated = host_frame(&mut host, RECORD_ENTER_UPDATE_MODE, &mode.encode());
        unrelated.header.ack_session = 42;
        device.handle_frame(&unrelated, 3, &mut events);
        assert!(events.is_empty());
        let update = host_frame(&mut host, RECORD_ENTER_UPDATE_MODE, &mode.encode());
        device.handle_frame(&update, 4, &mut events);
        device.handle_frame(&update, 5, &mut events);
        assert_eq!(events.as_slice(), &[DeviceLinkEvent::EnterUpdateMode(mode)]);
    }

    #[test]
    fn management_request_response_and_event_cross_the_device_link_without_serial_framing() {
        let mut device = link_after_startup(2, fallback_state());
        let mut host = ReliableSender::new(9);
        let hello = Hello {
            role: InterchipRole::Host,
            protocol_version: LINK_PROTOCOL_VERSION,
            firmware_major: 0,
            firmware_minor: 2,
            capabilities: CAPABILITY_HID_MANAGEMENT,
            active_profile_hash: 0,
        };
        let mut events = Vec::<DeviceLinkEvent, 4>::new();
        device.handle_frame(
            &host_frame(&mut host, RECORD_HELLO, &hello.encode()),
            1,
            &mut events,
        );
        let _ = device.next_frame(1);

        let request = ManagementRequest {
            request_id: 7,
            command: crate::management::ManagementCommand::GetStatus,
        };
        assert!(device.queue_management_request(request, 2));
        let request_frame = device.next_frame(2).unwrap();
        let mut records =
            RecordIter::new(request_frame.payload(), request_frame.header.record_count);
        let record = records.next().unwrap().unwrap();
        assert_eq!(record.record_type, RECORD_MANAGEMENT_REQUEST);
        assert_eq!(ManagementRequest::decode(record.data), Ok(request));
        assert!(records.finish().is_ok());

        let response = ManagementResponse {
            request_id: 7,
            result: ManagementResult::Ok,
            payload: ManagementResponsePayload::Status(ManagementStatus::empty(4)),
        };
        device.handle_frame(
            &host_frame(&mut host, RECORD_MANAGEMENT_RESPONSE, &response.encode()),
            3,
            &mut events,
        );
        let event = ManagementEvent::StatusChanged { sequence: 11 };
        device.handle_frame(
            &host_frame(&mut host, RECORD_MANAGEMENT_EVENT, &event.encode()),
            4,
            &mut events,
        );
        assert_eq!(
            events.as_slice(),
            &[
                DeviceLinkEvent::ManagementResponse(response),
                DeviceLinkEvent::ManagementEvent(event),
            ]
        );
    }

    #[test]
    fn hello_ack_includes_current_usb_state() {
        let mut device = link_after_startup(2, fallback_state());
        let mut host = ReliableSender::new(1);
        let hello = Hello {
            role: InterchipRole::Host,
            protocol_version: LINK_PROTOCOL_VERSION,
            firmware_major: 0,
            firmware_minor: 2,
            capabilities: DEVICE_CAPABILITIES,
            active_profile_hash: 0,
        }
        .encode();
        let frame = host_frame(&mut host, RECORD_HELLO, &hello);
        let mut events = Vec::<_, 2>::new();
        device.handle_frame(&frame, 0, &mut events);
        assert!(device.host_compatible());

        let response = device.next_frame(1).unwrap();
        let records: Vec<_, 2> = RecordIter::new(response.payload(), response.header.record_count)
            .map(Result::unwrap)
            .collect();
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].record_type, RECORD_HELLO_ACK);
        assert_eq!(UsbState::decode(records[1].data), Ok(fallback_state()));
    }

    #[test]
    fn duplicate_standard_input_is_delivered_once() {
        let mut device = link_after_startup(2, fallback_state());
        let mut host = ReliableSender::new(1);
        let hello = Hello {
            role: InterchipRole::Host,
            protocol_version: LINK_PROTOCOL_VERSION,
            firmware_major: 0,
            firmware_minor: 2,
            capabilities: DEVICE_CAPABILITIES,
            active_profile_hash: 0,
        }
        .encode();
        let mut events = Vec::<_, 4>::new();
        device.handle_frame(&host_frame(&mut host, RECORD_HELLO, &hello), 0, &mut events);
        let report = StandardInputReport {
            flags: 0,
            sequence: 7,
            report: StandardHidReport::Keyboard(Keyboard6KroReport::from_bytes([
                0, 0, 4, 0, 0, 0, 0, 0,
            ])),
        };
        let (wire, length) = report.encode();
        let frame = host_frame(
            &mut host,
            RECORD_STANDARD_INPUT_REPORT,
            &wire[..length as usize],
        );
        device.handle_frame(&frame, 1, &mut events);
        device.handle_frame(&frame, 2, &mut events);

        assert_eq!(events.as_slice(), &[DeviceLinkEvent::StandardInput(report)]);
        assert_eq!(device.diagnostics().standard_reports_received, 1);
        assert_eq!(device.diagnostics().duplicate_frames, 1);
    }

    #[test]
    fn standard_input_is_retried_without_losing_a_release_when_usb_queue_is_full() {
        let mut device = link_after_startup(2, fallback_state());
        let mut host = ReliableSender::new(9);
        let hello = Hello {
            role: InterchipRole::Host,
            protocol_version: LINK_PROTOCOL_VERSION,
            firmware_major: 0,
            firmware_minor: 2,
            capabilities: DEVICE_CAPABILITIES,
            active_profile_hash: 0,
        }
        .encode();
        let mut events = Vec::<_, 1>::new();
        device.handle_frame(&host_frame(&mut host, RECORD_HELLO, &hello), 0, &mut events);
        let response = device.next_frame(0).unwrap();
        assert_eq!(response.header.cumulative_ack, 1);

        let release = host_frame(&mut host, RECORD_STANDARD_RELEASE_ALL, &[]);
        device.handle_frame_with_capacity(&release, 1, &mut events, 2);
        assert!(events.is_empty());
        assert_eq!(device.receiver.cumulative_ack(), 1);
        device.handle_frame_with_capacity(&release, 2, &mut events, 3);
        assert_eq!(events.as_slice(), &[DeviceLinkEvent::ReleaseAll]);
        assert_eq!(device.next_frame(2).unwrap().header.cumulative_ack, 2);

        events.clear();
        device.handle_frame_with_capacity(&release, 3, &mut events, 3);
        assert!(events.is_empty());
        assert_eq!(device.next_frame(3).unwrap().header.cumulative_ack, 2);
    }

    #[test]
    fn hello_received_before_startup_transmit_does_not_skip_device_sequence_one() {
        let mut device = DeviceLink::new(2, fallback_state());
        let mut host = ReliableSender::new(9);
        let hello = Hello {
            role: InterchipRole::Host,
            protocol_version: LINK_PROTOCOL_VERSION,
            firmware_major: 0,
            firmware_minor: 2,
            capabilities: DEVICE_CAPABILITIES,
            active_profile_hash: 0,
        }
        .encode();
        let mut events = Vec::<_, 1>::new();
        device.handle_frame(&host_frame(&mut host, RECORD_HELLO, &hello), 0, &mut events);
        let startup = device.next_frame(0).unwrap();
        let reply = device.next_frame(1).unwrap();
        assert_eq!(startup.header.tx_sequence, 1);
        assert_eq!(reply.header.tx_sequence, 2);
        assert_eq!(reply.header.ack_session, 9);
        let mut ack = LinkFrame::empty(9);
        ack.set_ack(Some(0xfeed), 2);
        device.handle_frame(&ack, 2, &mut events);
        assert_eq!(device.sender.pending_len(), 2);

        ack.set_ack(Some(2), 2);
        device.handle_frame(&ack, 2, &mut events);
        assert_eq!(device.sender.pending_len(), 0);
        assert!(device.next_frame(2).is_none());
        let heartbeat = device.next_frame(501).unwrap();
        assert_eq!(heartbeat.header.tx_sequence, 0);
        assert_eq!(heartbeat.header.cumulative_ack, 1);
    }

    #[test]
    fn new_host_session_must_repeat_hello_before_commands_are_acked() {
        let mut device = link_after_startup(2, fallback_state());
        let mut original_host = ReliableSender::new(1);
        let hello = Hello {
            role: InterchipRole::Host,
            protocol_version: LINK_PROTOCOL_VERSION,
            firmware_major: 0,
            firmware_minor: 2,
            capabilities: DEVICE_CAPABILITIES,
            active_profile_hash: 0,
        }
        .encode();
        let mut events = Vec::<_, 4>::new();
        device.handle_frame(
            &host_frame(&mut original_host, RECORD_HELLO, &hello),
            0,
            &mut events,
        );
        assert!(device.host_compatible());

        let mut restarted_host = ReliableSender::new(9);
        let report = StandardInputReport {
            flags: 0,
            sequence: 1,
            report: StandardHidReport::Keyboard(Keyboard6KroReport::from_bytes([
                0, 0, 4, 0, 0, 0, 0, 0,
            ])),
        };
        let (wire, length) = report.encode();
        device.handle_frame(
            &host_frame(
                &mut restarted_host,
                RECORD_STANDARD_INPUT_REPORT,
                &wire[..length as usize],
            ),
            1,
            &mut events,
        );

        assert!(device.host_compatible());
        assert!(events.is_empty());
        assert_eq!(device.receiver.session_id(), Some(1));

        restarted_host.reset_session(9);
        device.handle_frame(
            &host_frame(&mut restarted_host, RECORD_HELLO, &hello),
            2,
            &mut events,
        );
        assert!(device.host_compatible());
    }

    #[test]
    fn link_reset_requires_a_new_hello_before_more_commands_are_acked() {
        let mut device = link_after_startup(2, fallback_state());
        let mut host = ReliableSender::new(1);
        let hello = Hello {
            role: InterchipRole::Host,
            protocol_version: LINK_PROTOCOL_VERSION,
            firmware_major: 0,
            firmware_minor: 2,
            capabilities: DEVICE_CAPABILITIES,
            active_profile_hash: 0,
        }
        .encode();
        let mut events = Vec::<_, 4>::new();
        device.handle_frame(&host_frame(&mut host, RECORD_HELLO, &hello), 0, &mut events);
        device.handle_frame(
            &host_frame(&mut host, RECORD_LINK_RESET, &[]),
            1,
            &mut events,
        );
        assert!(!device.host_compatible());
        let ack_before = device.receiver.cumulative_ack();

        device.handle_frame(
            &host_frame(&mut host, RECORD_STANDARD_RELEASE_ALL, &[]),
            2,
            &mut events,
        );

        assert!(events.is_empty());
        assert_eq!(device.receiver.cumulative_ack(), ack_before);
    }

    #[test]
    fn retransmit_exhaustion_starts_the_new_device_session_with_hello() {
        let mut device = DeviceLink::new(2, fallback_state());

        // Never acknowledge the boot HELLO. Exhausting its retransmit budget
        // must still produce a peer-authenticating HELLO as sequence 1 of the
        // replacement session, rather than an unacknowledgeable LINK_RESET.
        let first = device.next_frame(0).unwrap();
        let first_session = first.header.session_id;
        for now_ms in (5..40).step_by(5) {
            let retransmit = device.next_frame(now_ms).unwrap();
            assert_eq!(retransmit.header.session_id, first_session);
        }
        let restarted = device.next_frame(40).unwrap();
        assert_ne!(restarted.header.session_id, first_session);
        assert_eq!(restarted.header.tx_sequence, 1);
        let record = RecordIter::new(restarted.payload(), restarted.header.record_count)
            .next()
            .unwrap()
            .unwrap();
        assert_eq!(record.record_type, RECORD_HELLO);
    }

    #[test]
    fn standard_output_is_sent_only_after_compatible_hello() {
        let mut device = link_after_startup(2, fallback_state());
        let output = StandardOutputReport::new(1, &[0x02]).unwrap();
        assert!(!device.queue_standard_output(output, 0));

        let mut host = ReliableSender::new(1);
        let hello = Hello {
            role: InterchipRole::Host,
            protocol_version: LINK_PROTOCOL_VERSION,
            firmware_major: 0,
            firmware_minor: 2,
            capabilities: DEVICE_CAPABILITIES,
            active_profile_hash: 0,
        }
        .encode();
        let mut events = Vec::<_, 1>::new();
        device.handle_frame(&host_frame(&mut host, RECORD_HELLO, &hello), 0, &mut events);
        // Send the mandatory HELLO_ACK/USB_STATE response first.
        let _ = device.next_frame(1);
        assert!(device.queue_standard_output(output, 2));
        let frame = device.next_frame(2).unwrap();
        let record = RecordIter::new(frame.payload(), frame.header.record_count)
            .next()
            .unwrap()
            .unwrap();
        assert_eq!(record.record_type, RECORD_STANDARD_OUTPUT_REPORT);
        assert_eq!(StandardOutputReport::decode(record.data), Ok(output));
    }

    #[test]
    fn latest_usb_state_is_retried_after_sender_window_reopens() {
        let mut device = link_after_startup(2, fallback_state());
        let mut host = ReliableSender::new(1);
        let hello = Hello {
            role: InterchipRole::Host,
            protocol_version: LINK_PROTOCOL_VERSION,
            firmware_major: 0,
            firmware_minor: 2,
            capabilities: DEVICE_CAPABILITIES,
            active_profile_hash: 0,
        }
        .encode();
        let mut events = Vec::<_, 1>::new();
        device.handle_frame(&host_frame(&mut host, RECORD_HELLO, &hello), 0, &mut events);
        let _ = device.next_frame(1);

        let output = StandardOutputReport::new(1, &[0x02]).unwrap();
        assert!(device.queue_standard_output(output, 2));
        let _ = device.next_frame(2);
        assert!(device.queue_standard_output(output, 3));
        let _ = device.next_frame(3);
        assert_eq!(device.sender.pending_len(), LINK_TX_WINDOW);

        let configured = UsbState {
            configured: true,
            ..fallback_state()
        };
        device.update_usb_state(configured, 4);
        assert!(device.queued_frame.is_none());

        let mut heartbeat = host_frame(&mut host, RECORD_HEARTBEAT, &[]);
        heartbeat.set_ack(Some(2), 4);
        device.handle_frame(&heartbeat, 5, &mut events);
        let frame = device.next_frame(5).unwrap();
        let record = RecordIter::new(frame.payload(), frame.header.record_count)
            .next()
            .unwrap()
            .unwrap();
        assert_eq!(record.record_type, RECORD_USB_STATE);
        assert_eq!(UsbState::decode(record.data), Ok(configured));
    }

    #[test]
    fn profile_records_preserve_chunk_offsets_and_payloads() {
        let mut device = link_after_startup_with_storage(2, fallback_state(), 0x1122_3344);
        let mut host = ReliableSender::new(1);
        let hello = Hello {
            role: InterchipRole::Host,
            protocol_version: LINK_PROTOCOL_VERSION,
            firmware_major: 0,
            firmware_minor: 2,
            capabilities: CAPABILITY_DYNAMIC_PROFILE,
            active_profile_hash: 0,
        }
        .encode();
        let mut events = Vec::<_, 4>::new();
        device.handle_frame(&host_frame(&mut host, RECORD_HELLO, &hello), 0, &mut events);

        let chunk = ProfileChunk {
            transfer_id: 9,
            offset: 96,
            data: &[1, 2, 3, 4],
        };
        let mut encoded = [0; 104];
        let length = chunk.encode(&mut encoded).unwrap();
        device.handle_frame(
            &host_frame(&mut host, RECORD_PROFILE_CHUNK, &encoded[..length]),
            1,
            &mut events,
        );

        let received = events
            .iter()
            .find_map(|event| match event {
                DeviceLinkEvent::ProfileChunk(chunk) => Some(chunk.as_borrowed()),
                _ => None,
            })
            .unwrap();
        assert_eq!(received, chunk);
    }

    #[test]
    fn host_session_changes_are_observable_for_external_transfer_state() {
        let mut device = link_after_startup_with_storage(2, fallback_state(), 0);
        let mut host = ReliableSender::new(1);
        let hello = Hello {
            role: InterchipRole::Host,
            protocol_version: LINK_PROTOCOL_VERSION,
            firmware_major: 0,
            firmware_minor: 2,
            capabilities: CAPABILITY_DYNAMIC_PROFILE,
            active_profile_hash: 0,
        }
        .encode();
        let mut events = Vec::<_, 1>::new();
        device.handle_frame(&host_frame(&mut host, RECORD_HELLO, &hello), 0, &mut events);
        assert_eq!(device.host_session(), Some(host.session_id()));

        host.reset_session(2);
        device.handle_frame(&host_frame(&mut host, RECORD_HELLO, &hello), 1, &mut events);
        assert_eq!(device.host_session(), Some(host.session_id()));
    }

    #[test]
    fn activation_is_delivered_only_after_a_compatible_hello() {
        let mut device = link_after_startup_with_storage(2, fallback_state(), 0);
        let mut host = ReliableSender::new(1);
        let activate = ActivateProfile {
            operation_id: 12,
            profile_hash: 0x1122_3344,
        };
        let mut events = Vec::<_, 2>::new();
        device.handle_frame(
            &host_frame(&mut host, RECORD_ACTIVATE_PROFILE, &activate.encode()),
            0,
            &mut events,
        );
        assert!(events.is_empty());

        let hello = Hello {
            role: InterchipRole::Host,
            protocol_version: LINK_PROTOCOL_VERSION,
            firmware_major: 0,
            firmware_minor: 2,
            capabilities: CAPABILITY_DYNAMIC_PROFILE,
            active_profile_hash: 0,
        }
        .encode();
        // The unacknowledged pre-HELLO record remains sender-pending. A real
        // Host link starts a fresh session before its handshake.
        host.reset_session(1);
        device.handle_frame(&host_frame(&mut host, RECORD_HELLO, &hello), 1, &mut events);
        device.handle_frame(
            &host_frame(&mut host, RECORD_ACTIVATE_PROFILE, &activate.encode()),
            2,
            &mut events,
        );
        assert_eq!(
            events.as_slice(),
            &[DeviceLinkEvent::ActivateProfile(activate)]
        );
    }

    #[test]
    fn raw_endpoint_input_is_delivered_without_rewriting_report_bytes() {
        let mut device = link_after_startup_with_storage(2, fallback_state(), 0);
        let mut host = ReliableSender::new(1);
        let hello = Hello {
            role: InterchipRole::Host,
            protocol_version: LINK_PROTOCOL_VERSION,
            firmware_major: 0,
            firmware_minor: 2,
            capabilities: CAPABILITY_ENDPOINT_IN,
            active_profile_hash: 0,
        }
        .encode();
        let mut events = Vec::<_, 2>::new();
        device.handle_frame(&host_frame(&mut host, RECORD_HELLO, &hello), 0, &mut events);
        let report = RawEndpointReport::new(0x82, 9, &[0x10, 0xaa, 0xbb]).unwrap();
        let mut encoded = [0; super::super::message::RAW_ENDPOINT_MAX_WIRE_LEN];
        let length = report.encode(&mut encoded).unwrap();
        device.handle_frame(
            &host_frame(&mut host, RECORD_RAW_ENDPOINT_IN, &encoded[..length]),
            1,
            &mut events,
        );
        assert_eq!(events.as_slice(), &[DeviceLinkEvent::RawEndpointIn(report)]);
    }

    #[test]
    fn control_request_and_response_preserve_request_id_and_payload() {
        let mut device = link_after_startup_with_storage(2, fallback_state(), 0);
        let mut host = ReliableSender::new(1);
        let hello = Hello {
            role: InterchipRole::Host,
            protocol_version: LINK_PROTOCOL_VERSION,
            firmware_major: 0,
            firmware_minor: 2,
            capabilities: CAPABILITY_CONTROL_FORWARDING,
            active_profile_hash: 0,
        }
        .encode();
        let mut events = Vec::<_, 2>::new();
        device.handle_frame(&host_frame(&mut host, RECORD_HELLO, &hello), 0, &mut events);
        let _ = device.next_frame(1);

        let request =
            MirrorControlRequest::new(23, [0xa1, 1, 0x10, 3, 1, 0, 17, 0], &[0x5a; 256]).unwrap();
        assert!(device.queue_control_request(request, 2));
        let mut request_assembler = super::super::ControlRequestAssembler::new();
        let mut decoded_request = None;
        let mut last_device_sequence = 0;
        for now_ms in 2..4 {
            let frame = device.next_frame(now_ms).unwrap();
            last_device_sequence = frame.header.tx_sequence;
            let record = RecordIter::new(frame.payload(), frame.header.record_count)
                .next()
                .unwrap()
                .unwrap();
            assert_eq!(record.record_type, RECORD_CONTROL_REQUEST);
            decoded_request = request_assembler
                .push(ControlRequestFragment::decode(record.data).unwrap())
                .unwrap()
                .or(decoded_request);
        }
        let mut heartbeat = host_frame(&mut host, RECORD_HEARTBEAT, &[]);
        heartbeat.set_ack(Some(2), last_device_sequence);
        device.handle_frame(&heartbeat, 4, &mut events);
        host.acknowledge(2);
        let frame = device.next_frame(5).unwrap();
        let record = RecordIter::new(frame.payload(), frame.header.record_count)
            .next()
            .unwrap()
            .unwrap();
        decoded_request = request_assembler
            .push(ControlRequestFragment::decode(record.data).unwrap())
            .unwrap()
            .or(decoded_request);
        assert_eq!(decoded_request, Some(request));

        let response = MirrorControlResponse::new(
            request.request_id,
            crate::interchip::ControlStatus::Success,
            &[0x10; 256],
        )
        .unwrap();
        let mut offset = 0usize;
        while offset < response.data().len() {
            let fragment = ControlResponseFragment::from_response(response, offset).unwrap();
            let mut encoded = [0; super::super::CONTROL_RESPONSE_FRAGMENT_MAX_WIRE_LEN];
            let length = fragment.encode(&mut encoded).unwrap();
            device.handle_frame(
                &host_frame(&mut host, RECORD_CONTROL_RESPONSE, &encoded[..length]),
                6 + offset as u64,
                &mut events,
            );
            offset += fragment.data().len();
        }
        assert_eq!(
            events.as_slice(),
            &[DeviceLinkEvent::ControlResponse(response)]
        );
    }
}
