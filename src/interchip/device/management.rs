use heapless::Vec;

use crate::management::{ManagementEvent, ManagementRequest, ManagementResponse};

use super::super::{
    LinkFrame, RecordRef,
    message::{RECORD_MANAGEMENT_EVENT, RECORD_MANAGEMENT_REQUEST, RECORD_MANAGEMENT_RESPONSE},
};
use super::{DeviceLink, DeviceLinkEvent};

impl DeviceLink {
    pub fn queue_management_request(&mut self, request: ManagementRequest, now_ms: u64) -> bool {
        if !self.can_queue_record() || self.management_request_tx.is_some() {
            return false;
        }
        self.management_request_tx = Some(request);
        self.queued_frame = self.queue_pending_management_request(now_ms);
        true
    }

    pub(super) fn queue_pending_management_request(&mut self, now_ms: u64) -> Option<LinkFrame> {
        let request = self.management_request_tx?;
        let frame = self.queue_record(RECORD_MANAGEMENT_REQUEST, &request.encode(), now_ms)?;
        self.management_request_tx = None;
        Some(frame)
    }

    pub(super) fn handle_management_record<const EVENTS: usize>(
        &mut self,
        record: RecordRef<'_>,
        events: &mut Vec<DeviceLinkEvent, EVENTS>,
    ) {
        let event = match record.record_type {
            RECORD_MANAGEMENT_RESPONSE => {
                ManagementResponse::decode(record.data).map(DeviceLinkEvent::ManagementResponse)
            }
            RECORD_MANAGEMENT_EVENT => {
                ManagementEvent::decode(record.data).map(DeviceLinkEvent::ManagementEvent)
            }
            _ => return,
        };
        self.push_decoded_event(events, event);
    }
}
