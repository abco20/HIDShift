mod control;
pub mod dispatch;
mod input;
mod link;
mod management;
mod profile;

#[cfg(test)]
mod tests;

use heapless::Vec;

use crate::management::{MANAGEMENT_EVENT_LEN, MANAGEMENT_REQUEST_LEN, MANAGEMENT_RESPONSE_LEN};

use super::control_fragment::ControlResponseAssembler;
use super::message::{
    ActivateProfile, DeviceUpdateMode, MirrorControlRequest, MirrorControlResponse, ProfileBegin,
    ProfileChunkData, RawEndpointReport, StandardInputReport, UsbState,
};
use super::{
    LINK_PAYLOAD_CAPACITY, LinkFrame, Record, ReliableReceiver, ReliableSender, encode_records,
};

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
    ManagementResponse([u8; MANAGEMENT_RESPONSE_LEN]),
    ManagementEvent([u8; MANAGEMENT_EVENT_LEN]),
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
    management_request_tx: Option<[u8; MANAGEMENT_REQUEST_LEN]>,
}

impl DeviceLink {
    fn can_queue_record(&self) -> bool {
        self.host_compatible && !self.hello_ack_pending && self.queued_frame.is_none()
    }

    fn reset_peer_state(&mut self) {
        self.host_compatible = false;
        self.hello_ack_pending = false;
        self.control_request_tx = None;
        self.control_response_assembler.reset();
        self.management_request_tx = None;
    }

    fn push_decoded_event<const EVENTS: usize, E>(
        &mut self,
        events: &mut Vec<DeviceLinkEvent, EVENTS>,
        event: Result<DeviceLinkEvent, E>,
    ) {
        match event {
            Ok(event) => self.push_event(events, event),
            Err(_) => self.mark_malformed(),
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
}
