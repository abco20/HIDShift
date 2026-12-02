mod control;
mod input;
mod link;
mod profile;

use heapless::Vec;

use super::link::DEVICE_CAPABILITIES;
use super::{DeviceLink, DeviceLinkEvent};
use crate::interchip::message::*;
use crate::interchip::{
    LINK_PAYLOAD_CAPACITY, LINK_PROTOCOL_VERSION, LinkFrame, Record, RecordIter, ReliableSender,
    encode_records,
};

impl DeviceLink {
    fn handle_frame<const EVENTS: usize>(
        &mut self,
        frame: &LinkFrame,
        now_ms: u64,
        events: &mut Vec<DeviceLinkEvent, EVENTS>,
    ) {
        self.handle_frame_with_capacity(frame, now_ms, events, usize::MAX);
    }
}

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
