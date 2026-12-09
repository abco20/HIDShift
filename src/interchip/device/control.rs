use heapless::Vec;

use super::super::{
    CONTROL_FRAGMENT_LAST, CONTROL_REQUEST_FRAGMENT_MAX_WIRE_LEN, ControlRequestFragment,
    ControlResponseFragment, LinkFrame,
    message::{MirrorControlRequest, RECORD_CONTROL_REQUEST},
};
use super::{DeviceLink, DeviceLinkEvent};

impl DeviceLink {
    pub fn queue_control_request(&mut self, request: MirrorControlRequest, now_ms: u64) -> bool {
        if !self.can_queue_record() || self.control_request_tx.is_some() {
            return false;
        }
        self.control_request_tx = Some((request, 0));
        self.queued_frame = self.queue_next_control_request_fragment(now_ms);
        true
    }

    pub(super) fn queue_next_control_request_fragment(&mut self, now_ms: u64) -> Option<LinkFrame> {
        let (request, offset) = self.control_request_tx?;
        let fragment = ControlRequestFragment::from_request(request, usize::from(offset)).ok()?;
        let mut data = [0; CONTROL_REQUEST_FRAGMENT_MAX_WIRE_LEN];
        let length = fragment.encode(&mut data).ok()?;
        let frame = self.queue_record(RECORD_CONTROL_REQUEST, &data[..length], now_ms)?;
        let next_offset = usize::from(offset) + fragment.data().len();
        if fragment.flags & CONTROL_FRAGMENT_LAST != 0 {
            self.control_request_tx = None;
        } else {
            self.control_request_tx = Some((request, next_offset as u16));
        }
        Some(frame)
    }

    pub(super) fn handle_control_response<const EVENTS: usize>(
        &mut self,
        data: &[u8],
        events: &mut Vec<DeviceLinkEvent, EVENTS>,
    ) {
        match ControlResponseFragment::decode(data)
            .and_then(|fragment| self.control_response_assembler.push(fragment))
        {
            Ok(Some(response)) => {
                self.push_event(events, DeviceLinkEvent::ControlResponse(response))
            }
            Ok(None) => {}
            Err(_) => self.mark_malformed(),
        }
    }
}
