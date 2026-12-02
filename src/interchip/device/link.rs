use heapless::Vec;

use super::super::{
    HEARTBEAT_INTERVAL_MS, LINK_PROTOCOL_VERSION, LinkFrame, ReceiveDisposition, Record,
    RecordIter, ReliableReceiver, ReliableSender, RetransmitAction,
    control_fragment::ControlResponseAssembler,
    message::{
        CAPABILITY_CONTROL_FORWARDING, CAPABILITY_DYNAMIC_PROFILE, CAPABILITY_ENDPOINT_IN,
        CAPABILITY_ENDPOINT_OUT, CAPABILITY_FALLBACK_PROFILE, CAPABILITY_HID_MANAGEMENT,
        CAPABILITY_PROFILE_FLASH_CACHE, CAPABILITY_STANDARD_WIRED_HID,
        CAPABILITY_USB_STATE_REPORTING, CAPABILITY_USB_UPDATE, DeviceUpdateMode, Hello,
        InterchipRole, RECORD_ACTIVATE_PROFILE, RECORD_CONTROL_RESPONSE, RECORD_ENTER_UPDATE_MODE,
        RECORD_FORCE_FALLBACK, RECORD_HELLO, RECORD_HELLO_ACK, RECORD_LINK_RESET,
        RECORD_MANAGEMENT_EVENT, RECORD_MANAGEMENT_RESPONSE, RECORD_PROFILE_BEGIN,
        RECORD_PROFILE_CHUNK, RECORD_PROFILE_COMMIT, RECORD_RAW_ENDPOINT_IN,
        RECORD_STANDARD_INPUT_REPORT, RECORD_STANDARD_RELEASE_ALL, RECORD_USB_STATE, UsbState,
    },
};
use super::input::has_standard_input_capacity;
use super::{DeviceLink, DeviceLinkDiagnostics, DeviceLinkEvent};

pub(super) const DEVICE_CAPABILITIES: u32 = CAPABILITY_FALLBACK_PROFILE
    | CAPABILITY_STANDARD_WIRED_HID
    | CAPABILITY_USB_STATE_REPORTING
    | CAPABILITY_HID_MANAGEMENT
    | CAPABILITY_USB_UPDATE;
const RETRANSMIT_TIMEOUT_MS: u64 = 5;
const MAX_RETRANSMIT_ATTEMPTS: u8 = 8;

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
            .or_else(|| self.queue_next_control_request_fragment(now_ms))
            .or_else(|| self.queue_pending_management_request(now_ms))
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
        self.reset_peer_state();
        self.usb_state_dirty = true;
        self.queue_hello(now_ms)
    }

    pub fn is_peer_frame(&self, frame: &LinkFrame) -> bool {
        self.host_compatible
            && self.receiver.session_id() == Some(frame.header.session_id)
            && frame.header.ack_session == self.sender.session_id()
    }

    pub fn handle_frame_with_capacity<const EVENTS: usize>(
        &mut self,
        frame: &LinkFrame,
        now_ms: u64,
        events: &mut Vec<DeviceLinkEvent, EVENTS>,
        standard_capacity: usize,
    ) {
        let record_count = usize::from(frame.header.record_count);
        if record_count > EVENTS {
            self.mark_malformed();
            return;
        }
        let previous_session = self.host_session();
        let session_changed = previous_session != Some(frame.header.session_id);
        if session_changed
            && (frame.header.tx_sequence != 1 || !contains_compatible_host_hello(frame))
        {
            return;
        }
        if frame.header.ack_session == self.sender.session_id() {
            self.sender.acknowledge(frame.header.cumulative_ack);
        }
        if !session_changed && !self.host_compatible && !contains_compatible_host_hello(frame) {
            return;
        }

        let mut receiver = self.receiver;
        let disposition = receiver.receive(frame);
        if matches!(disposition, ReceiveDisposition::Accepted { .. })
            && (record_count > EVENTS - events.len()
                || !has_standard_input_capacity(frame, standard_capacity))
        {
            // Keep the cumulative ACK at the last committed sequence. The peer
            // will retry this frame after the consumer has made room.
            return;
        }
        if session_changed {
            if previous_session.is_some() && frame.header.ack_session != self.sender.session_id() {
                self.queued_frame = self.restart_session(now_ms);
            } else {
                self.reset_peer_state();
            }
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
                    self.push_decoded_event(
                        events,
                        DeviceUpdateMode::decode(record.data).map(DeviceLinkEvent::EnterUpdateMode),
                    );
                }
                RECORD_LINK_RESET => {
                    self.reset_peer_state();
                    self.usb_state_dirty = true;
                    self.queued_frame = self.queue_hello(now_ms);
                }
                RECORD_FORCE_FALLBACK => self.handle_force_fallback(record.data, now_ms, events),
                _ if !self.host_compatible => {}
                RECORD_STANDARD_INPUT_REPORT
                | RECORD_STANDARD_RELEASE_ALL
                | RECORD_RAW_ENDPOINT_IN => {
                    self.handle_input_record(record, events);
                }
                RECORD_ACTIVATE_PROFILE
                | RECORD_PROFILE_BEGIN
                | RECORD_PROFILE_CHUNK
                | RECORD_PROFILE_COMMIT => self.handle_profile_record(record, events),
                RECORD_CONTROL_RESPONSE => self.handle_control_response(record.data, events),
                RECORD_MANAGEMENT_RESPONSE | RECORD_MANAGEMENT_EVENT => {
                    self.handle_management_record(record, events);
                }
                _ => {}
            }
        }
        if records.finish().is_err() {
            self.mark_malformed();
        }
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

    pub(super) fn queue_dirty_usb_state(&mut self, now_ms: u64) -> Option<LinkFrame> {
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

fn contains_compatible_host_hello(frame: &LinkFrame) -> bool {
    let mut records = RecordIter::new(frame.payload(), frame.header.record_count);
    let mut found = false;
    for record in records.by_ref() {
        let Ok(record) = record else {
            return false;
        };
        found |= record.record_type == RECORD_HELLO
            && Hello::decode(record.data).is_ok_and(|hello| {
                hello.role == InterchipRole::Host && hello.protocol_version == LINK_PROTOCOL_VERSION
            });
    }
    found && records.finish().is_ok()
}

const fn nonzero_session(value: u32) -> u32 {
    if value == 0 { 1 } else { value }
}
