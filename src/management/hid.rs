//! USB HID report framing for opaque management payloads.

use super::{
    MANAGEMENT_EVENT_LEN, MANAGEMENT_HID_EVENT_PACKET_LEN, MANAGEMENT_HID_EVENT_REPORT_ID,
    MANAGEMENT_HID_REQUEST_REPORT_ID, MANAGEMENT_HID_RESPONSE_PACKET_LEN,
    MANAGEMENT_HID_RESPONSE_REPORT_ID, MANAGEMENT_REQUEST_LEN, MANAGEMENT_RESPONSE_LEN,
};

pub fn request_payload(report_id: u8, data: &[u8]) -> Option<[u8; MANAGEMENT_REQUEST_LEN]> {
    if report_id != MANAGEMENT_HID_REQUEST_REPORT_ID {
        return None;
    }
    data.try_into().ok()
}

pub fn response_packet(
    payload: [u8; MANAGEMENT_RESPONSE_LEN],
) -> [u8; MANAGEMENT_HID_RESPONSE_PACKET_LEN] {
    let mut packet = [0; MANAGEMENT_HID_RESPONSE_PACKET_LEN];
    packet[0] = MANAGEMENT_HID_RESPONSE_REPORT_ID;
    packet[1..].copy_from_slice(&payload);
    packet
}

pub fn event_packet(payload: [u8; MANAGEMENT_EVENT_LEN]) -> [u8; MANAGEMENT_HID_EVENT_PACKET_LEN] {
    let mut packet = [0; MANAGEMENT_HID_EVENT_PACKET_LEN];
    packet[0] = MANAGEMENT_HID_EVENT_REPORT_ID;
    packet[1..].copy_from_slice(&payload);
    packet
}
