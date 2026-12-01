use super::{MANAGEMENT_EVENT_LEN, MANAGEMENT_PROTOCOL_VERSION, ManagementProtocolError};
use crate::ids::HostId;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ManagementDestination {
    WiredHid,
    DebugSerial,
    Ble(HostId),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ManagementClientSession {
    pub host_id: Option<HostId>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ManagementEvent {
    StatusChanged { sequence: u16 },
}

impl ManagementEvent {
    pub const fn encode(self) -> [u8; MANAGEMENT_EVENT_LEN] {
        match self {
            Self::StatusChanged { sequence } => {
                let [low, high] = sequence.to_le_bytes();
                [MANAGEMENT_PROTOCOL_VERSION, 1, low, high]
            }
        }
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, ManagementProtocolError> {
        if bytes.len() != MANAGEMENT_EVENT_LEN {
            return Err(ManagementProtocolError::InvalidLength);
        }
        if bytes[0] != MANAGEMENT_PROTOCOL_VERSION {
            return Err(ManagementProtocolError::UnsupportedVersion);
        }
        match bytes[1] {
            1 => Ok(Self::StatusChanged {
                sequence: u16::from_le_bytes([bytes[2], bytes[3]]),
            }),
            _ => Err(ManagementProtocolError::UnknownCommand),
        }
    }
}
