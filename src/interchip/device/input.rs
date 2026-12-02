use heapless::Vec;

use super::super::{
    LinkFrame, RecordIter, RecordRef,
    message::{
        RAW_ENDPOINT_MAX_WIRE_LEN, RECORD_RAW_ENDPOINT_IN, RECORD_RAW_ENDPOINT_OUT,
        RECORD_STANDARD_INPUT_REPORT, RECORD_STANDARD_OUTPUT_REPORT, RECORD_STANDARD_RELEASE_ALL,
        RawEndpointReport, StandardInputReport, StandardOutputReport,
    },
};
#[cfg(feature = "hardware-e2e")]
use super::super::{
    message::RECORD_USB_INPUT_COMPLETE,
    usb_input::{COMPLETION_SEQUENCES_MAX, UsbCompletionTiming},
};
use super::{DeviceLink, DeviceLinkEvent};

impl DeviceLink {
    pub fn queue_standard_output(&mut self, report: StandardOutputReport, now_ms: u64) -> bool {
        if !self.can_queue_record() {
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
        timing: UsbCompletionTiming,
        now_ms: u64,
    ) -> bool {
        if !self.can_queue_record()
            || sequences.is_empty()
            || sequences.len() > COMPLETION_SEQUENCES_MAX
        {
            return false;
        }
        const PREFIX: usize = UsbCompletionTiming::PREFIX_LEN;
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

    pub fn queue_raw_endpoint_out(&mut self, report: RawEndpointReport, now_ms: u64) -> bool {
        if !self.can_queue_record() {
            return false;
        }
        let mut data = [0; RAW_ENDPOINT_MAX_WIRE_LEN];
        let Ok(length) = report.encode(&mut data) else {
            return false;
        };
        self.queued_frame = self.queue_record(RECORD_RAW_ENDPOINT_OUT, &data[..length], now_ms);
        self.queued_frame.is_some()
    }

    pub(super) fn handle_input_record<const EVENTS: usize>(
        &mut self,
        record: RecordRef<'_>,
        events: &mut Vec<DeviceLinkEvent, EVENTS>,
    ) {
        match record.record_type {
            RECORD_STANDARD_INPUT_REPORT => {
                let report = StandardInputReport::decode(record.data);
                if report.is_ok() {
                    self.diagnostics.standard_reports_received =
                        self.diagnostics.standard_reports_received.saturating_add(1);
                }
                self.push_decoded_event(events, report.map(DeviceLinkEvent::StandardInput));
            }
            RECORD_STANDARD_RELEASE_ALL => {
                if record.data.is_empty() {
                    self.diagnostics.releases_received =
                        self.diagnostics.releases_received.saturating_add(1);
                    self.push_event(events, DeviceLinkEvent::ReleaseAll);
                } else {
                    self.mark_malformed();
                }
            }
            RECORD_RAW_ENDPOINT_IN => self.push_decoded_event(
                events,
                RawEndpointReport::decode(record.data).map(DeviceLinkEvent::RawEndpointIn),
            ),
            _ => {}
        }
    }
}

pub(super) fn has_standard_input_capacity(frame: &LinkFrame, capacity: usize) -> bool {
    capacity >= usize::from(frame.header.record_count) * 3
        || capacity >= standard_input_slots(frame)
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
