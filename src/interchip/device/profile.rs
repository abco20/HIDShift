use heapless::Vec;

use super::super::{
    RecordRef,
    message::{
        ActivateProfile, MessageError, ProfileBegin, ProfileChunk, ProfileChunkData, ProfileResult,
        RECORD_ACTIVATE_PROFILE, RECORD_PROFILE_BEGIN, RECORD_PROFILE_CHUNK, RECORD_PROFILE_COMMIT,
        RECORD_PROFILE_RESULT,
    },
};
use super::{DeviceLink, DeviceLinkEvent};

impl DeviceLink {
    pub fn queue_profile_result(&mut self, result: ProfileResult, now_ms: u64) -> bool {
        if !self.can_queue_record() {
            return false;
        }
        self.queued_frame = self.queue_record(RECORD_PROFILE_RESULT, &result.encode(), now_ms);
        self.queued_frame.is_some()
    }

    pub(super) fn handle_profile_record<const EVENTS: usize>(
        &mut self,
        record: RecordRef<'_>,
        events: &mut Vec<DeviceLinkEvent, EVENTS>,
    ) {
        let event = match record.record_type {
            RECORD_ACTIVATE_PROFILE => {
                ActivateProfile::decode(record.data).map(DeviceLinkEvent::ActivateProfile)
            }
            RECORD_PROFILE_BEGIN => {
                ProfileBegin::decode(record.data).map(DeviceLinkEvent::ProfileBegin)
            }
            RECORD_PROFILE_CHUNK => ProfileChunk::decode(record.data)
                .and_then(ProfileChunkData::from_borrowed)
                .map(DeviceLinkEvent::ProfileChunk),
            RECORD_PROFILE_COMMIT => <[u8; 4]>::try_from(record.data)
                .map(|bytes| DeviceLinkEvent::ProfileCommit {
                    transfer_id: u32::from_le_bytes(bytes),
                })
                .map_err(|_| MessageError::InvalidLength),
            _ => return,
        };
        self.push_decoded_event(events, event);
    }

    pub(super) fn handle_force_fallback<const EVENTS: usize>(
        &mut self,
        data: &[u8],
        now_ms: u64,
        events: &mut Vec<DeviceLinkEvent, EVENTS>,
    ) {
        let Ok(raw_operation_id) = <[u8; 4]>::try_from(data) else {
            self.mark_malformed();
            return;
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
}
