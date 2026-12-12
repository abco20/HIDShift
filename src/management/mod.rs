mod codec;
pub mod frame;
pub mod hid;
mod session;
mod settings_batch;
mod types;

pub use session::{
    ManagementBondState, ManagementClientSession, ManagementDestination, ManagementEvent,
};
pub use settings_batch::ManagementSettingsBatch;
pub use types::{
    MANAGEMENT_USB_NAME_CHUNK_LEN, ManagementBondHostName, ManagementCommand,
    ManagementDiagnostics, ManagementHistoryEvent, ManagementHostInfo, ManagementHostName,
    ManagementHostStatus, ManagementHostTiming, ManagementMirrorCandidate, ManagementOutputTarget,
    ManagementOutputTargetStatus, ManagementProtocolError, ManagementRequest, ManagementResponse,
    ManagementResponsePayload, ManagementResult, ManagementSchema, ManagementSetting,
    ManagementStatus, ManagementUsbDevice, ManagementUsbPresentationKind, ManagementUsbStatus,
};

pub const MANAGEMENT_PROTOCOL_VERSION: u8 = 1;
pub const MANAGEMENT_REQUEST_LEN: usize = 20;
pub const MANAGEMENT_RESPONSE_LEN: usize = 20;
pub const MANAGEMENT_EVENT_LEN: usize = 4;
pub const MANAGEMENT_SERIAL_EVENT_PREFIX: &str = "@HIDSHIFT-EVENT:";
pub const MANAGEMENT_HID_USAGE_PAGE: u16 = 0xff60;
pub const MANAGEMENT_HID_USAGE: u16 = 0x0061;
pub const MANAGEMENT_HID_REQUEST_REPORT_ID: u8 = 0x10;
pub const MANAGEMENT_HID_RESPONSE_REPORT_ID: u8 = 0x11;
pub const MANAGEMENT_HID_EVENT_REPORT_ID: u8 = 0x12;
pub const MANAGEMENT_HID_REQUEST_PACKET_LEN: usize = MANAGEMENT_REQUEST_LEN + 1;
pub const MANAGEMENT_HID_RESPONSE_PACKET_LEN: usize = MANAGEMENT_RESPONSE_LEN + 1;
pub const MANAGEMENT_HID_EVENT_PACKET_LEN: usize = MANAGEMENT_EVENT_LEN + 1;
pub const MANAGEMENT_HOST_NAME_LEN: usize = 12;
pub const MANAGEMENT_CAPABILITY_EIGHT_HOSTS: u8 = 1 << 4;
pub const MANAGEMENT_CAPABILITY_COMPANION_EVENTS: u8 = 1 << 1;
pub const MANAGEMENT_CAPABILITY_COMPUTER_TARGET_LINKS: u8 = 1 << 2;
pub const MANAGEMENT_CAPABILITY_GUARDED_COMPUTER_SYNC: u8 = 1 << 3;

pub const MANAGEMENT_SERVICE_UUID: &str = "7f510000-1b15-4f0d-9f4b-5b6d4f3a0001";
pub const MANAGEMENT_REQUEST_UUID: &str = "7f510001-1b15-4f0d-9f4b-5b6d4f3a0001";
pub const MANAGEMENT_RESPONSE_UUID: &str = "7f510002-1b15-4f0d-9f4b-5b6d4f3a0001";
pub const MANAGEMENT_EVENT_UUID: &str = "7f510003-1b15-4f0d-9f4b-5b6d4f3a0001";

#[cfg(test)]
mod tests;
