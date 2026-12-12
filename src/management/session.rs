use super::{MANAGEMENT_EVENT_LEN, MANAGEMENT_PROTOCOL_VERSION, ManagementProtocolError};
use crate::ids::{BondGeneration, HOST_SLOT_COUNT, HostId};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ManagementDestination {
    WiredHid,
    DebugSerial,
    Ble(HostId),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ManagementClientSession {
    pub host_id: Option<HostId>,
    pub device_id: [u8; 6],
    pub bond_generation: Option<BondGeneration>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ManagementBondState {
    pub generations: [Option<BondGeneration>; HOST_SLOT_COUNT],
    pub wired_host: Option<HostId>,
}

impl ManagementBondState {
    pub fn upper_page(&self) -> [Option<BondGeneration>; 4] {
        core::array::from_fn(|i| self.generations[i + 4])
    }

    pub fn set_upper_page(&mut self, page: [Option<BondGeneration>; 4]) {
        self.generations[4..].copy_from_slice(&page);
    }

    pub fn generation(self, host_id: HostId) -> Option<BondGeneration> {
        let slot = host_id.validated().ok()?;
        self.generations[usize::from(slot.get() - 1)]
    }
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
