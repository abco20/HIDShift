use super::MessageError;

pub const HELLO_WIRE_LEN: usize = 12;
pub const USB_STATE_WIRE_LEN: usize = 8;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum InterchipRole {
    Host = 1,
    Device = 2,
}

pub const CAPABILITY_DYNAMIC_PROFILE: u32 = 1 << 0;
pub const CAPABILITY_FALLBACK_PROFILE: u32 = 1 << 1;
pub const CAPABILITY_CONTROL_FORWARDING: u32 = 1 << 2;
pub const CAPABILITY_ENDPOINT_IN: u32 = 1 << 3;
pub const CAPABILITY_ENDPOINT_OUT: u32 = 1 << 4;
pub const CAPABILITY_PROFILE_FLASH_CACHE: u32 = 1 << 5;
pub const CAPABILITY_STANDARD_WIRED_HID: u32 = 1 << 6;
pub const CAPABILITY_USB_STATE_REPORTING: u32 = 1 << 7;
pub const CAPABILITY_HID_MANAGEMENT: u32 = 1 << 8;
pub const CAPABILITY_USB_UPDATE: u32 = 1 << 9;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum DeviceUpdateMode {
    UsbJtag = 0,
    ForceDownload = 1,
}

impl DeviceUpdateMode {
    pub const fn encode(self) -> [u8; 1] {
        [self as u8]
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, MessageError> {
        match bytes {
            [0] => Ok(Self::UsbJtag),
            [1] => Ok(Self::ForceDownload),
            [_] => Err(MessageError::InvalidFlags),
            _ => Err(MessageError::InvalidLength),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Hello {
    pub role: InterchipRole,
    pub protocol_version: u8,
    pub firmware_major: u8,
    pub firmware_minor: u8,
    pub capabilities: u32,
    pub active_profile_hash: u32,
}

impl Hello {
    pub const fn encode(self) -> [u8; HELLO_WIRE_LEN] {
        let mut bytes = [0; HELLO_WIRE_LEN];
        bytes[0] = self.role as u8;
        bytes[1] = self.protocol_version;
        bytes[2] = self.firmware_major;
        bytes[3] = self.firmware_minor;
        let capabilities = self.capabilities.to_le_bytes();
        bytes[4] = capabilities[0];
        bytes[5] = capabilities[1];
        bytes[6] = capabilities[2];
        bytes[7] = capabilities[3];
        let profile = self.active_profile_hash.to_le_bytes();
        bytes[8] = profile[0];
        bytes[9] = profile[1];
        bytes[10] = profile[2];
        bytes[11] = profile[3];
        bytes
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, MessageError> {
        let [
            role,
            protocol_version,
            firmware_major,
            firmware_minor,
            c0,
            c1,
            c2,
            c3,
            h0,
            h1,
            h2,
            h3,
        ] = bytes
        else {
            return Err(MessageError::InvalidLength);
        };
        let role = match *role {
            1 => InterchipRole::Host,
            2 => InterchipRole::Device,
            _ => return Err(MessageError::InvalidRole),
        };
        Ok(Self {
            role,
            protocol_version: *protocol_version,
            firmware_major: *firmware_major,
            firmware_minor: *firmware_minor,
            capabilities: u32::from_le_bytes([*c0, *c1, *c2, *c3]),
            active_profile_hash: u32::from_le_bytes([*h0, *h1, *h2, *h3]),
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct UsbState {
    pub attached: bool,
    pub configured: bool,
    pub fallback_active: bool,
    pub healthy: bool,
    pub active_profile_hash: u32,
    pub error_code: u16,
}

impl UsbState {
    pub const fn encode(self) -> [u8; USB_STATE_WIRE_LEN] {
        let mut flags = 0u8;
        if self.attached {
            flags |= 1 << 0;
        }
        if self.configured {
            flags |= 1 << 1;
        }
        if self.fallback_active {
            flags |= 1 << 2;
        }
        if self.healthy {
            flags |= 1 << 3;
        }
        let hash = self.active_profile_hash.to_le_bytes();
        let error = self.error_code.to_le_bytes();
        [
            flags, 0, hash[0], hash[1], hash[2], hash[3], error[0], error[1],
        ]
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, MessageError> {
        let [flags, reserved, h0, h1, h2, h3, e0, e1] = bytes else {
            return Err(MessageError::InvalidLength);
        };
        if *reserved != 0 || *flags & !0x0f != 0 {
            return Err(MessageError::InvalidFlags);
        }
        Ok(Self {
            attached: *flags & (1 << 0) != 0,
            configured: *flags & (1 << 1) != 0,
            fallback_active: *flags & (1 << 2) != 0,
            healthy: *flags & (1 << 3) != 0,
            active_profile_hash: u32::from_le_bytes([*h0, *h1, *h2, *h3]),
            error_code: u16::from_le_bytes([*e0, *e1]),
        })
    }
}
