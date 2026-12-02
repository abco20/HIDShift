mod control;
mod link;
mod profile;
mod usb;

#[cfg(test)]
mod tests;

pub use control::{
    CONTROL_DATA_MAX_LEN, CONTROL_REQUEST_HEADER_LEN, CONTROL_REQUEST_MAX_WIRE_LEN,
    CONTROL_RESPONSE_HEADER_LEN, CONTROL_RESPONSE_MAX_WIRE_LEN, ControlStatus,
    MirrorControlRequest, MirrorControlResponse,
};
pub use link::{
    CAPABILITY_CONTROL_FORWARDING, CAPABILITY_DYNAMIC_PROFILE, CAPABILITY_ENDPOINT_IN,
    CAPABILITY_ENDPOINT_OUT, CAPABILITY_FALLBACK_PROFILE, CAPABILITY_HID_MANAGEMENT,
    CAPABILITY_PROFILE_FLASH_CACHE, CAPABILITY_STANDARD_WIRED_HID, CAPABILITY_USB_STATE_REPORTING,
    CAPABILITY_USB_UPDATE, DeviceUpdateMode, HELLO_WIRE_LEN, Hello, InterchipRole,
    USB_STATE_WIRE_LEN, UsbState,
};
pub use profile::{
    ACTIVATE_PROFILE_WIRE_LEN, ActivateProfile, PROFILE_BEGIN_WIRE_LEN, PROFILE_CHUNK_HEADER_LEN,
    PROFILE_CHUNK_MAX_DATA_LEN, PROFILE_RESULT_WIRE_LEN, ProfileBegin, ProfileChunk,
    ProfileChunkData, ProfileResult, ProfileResultStatus,
};
pub use usb::{
    RAW_ENDPOINT_HEADER_LEN, RAW_ENDPOINT_MAX_DATA_LEN, RAW_ENDPOINT_MAX_WIRE_LEN,
    RawEndpointReport, STANDARD_INPUT_HEADER_LEN, STANDARD_INPUT_MAX_LEN,
    STANDARD_OUTPUT_MAX_DATA_LEN, STANDARD_OUTPUT_WIRE_LEN, StandardInputReport,
    StandardInputReportError, StandardOutputReport, StandardOutputReportError,
};

pub const RECORD_HELLO: u8 = 0x01;
pub const RECORD_HELLO_ACK: u8 = 0x02;
pub const RECORD_HEARTBEAT: u8 = 0x03;
pub const RECORD_LINK_RESET: u8 = 0x04;
pub const RECORD_PROFILE_BEGIN: u8 = 0x10;
pub const RECORD_PROFILE_CHUNK: u8 = 0x11;
pub const RECORD_PROFILE_COMMIT: u8 = 0x12;
pub const RECORD_PROFILE_RESULT: u8 = 0x13;
pub const RECORD_ACTIVATE_PROFILE: u8 = 0x14;
pub const RECORD_FORCE_FALLBACK: u8 = 0x15;
pub const RECORD_USB_STATE: u8 = 0x20;
pub const RECORD_CONTROL_REQUEST: u8 = 0x21;
pub const RECORD_CONTROL_RESPONSE: u8 = 0x22;
pub const RECORD_CONTROL_CANCEL: u8 = 0x23;
pub const RECORD_RAW_ENDPOINT_IN: u8 = 0x24;
pub const RECORD_RAW_ENDPOINT_OUT: u8 = 0x25;
pub const RECORD_STANDARD_INPUT_REPORT: u8 = 0x26;
pub const RECORD_STANDARD_OUTPUT_REPORT: u8 = 0x27;
pub const RECORD_STANDARD_RELEASE_ALL: u8 = 0x28;
pub const RECORD_MANAGEMENT_REQUEST: u8 = 0x29;
pub const RECORD_MANAGEMENT_RESPONSE: u8 = 0x2a;
pub const RECORD_MANAGEMENT_EVENT: u8 = 0x2b;
pub const RECORD_GET_DIAGNOSTICS: u8 = 0x30;
pub const RECORD_DIAGNOSTICS: u8 = 0x31;
pub const RECORD_TEST_FAULT: u8 = 0x32;
pub const RECORD_USB_INPUT_COMPLETE: u8 = 0x33;
pub const RECORD_ENTER_UPDATE_MODE: u8 = 0x34;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MessageError {
    InvalidLength,
    InvalidRole,
    InvalidFlags,
    InvalidStatus,
}

fn read_u32(bytes: &[u8]) -> u32 {
    u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
}

fn read_u16(bytes: &[u8]) -> u16 {
    u16::from_le_bytes([bytes[0], bytes[1]])
}
