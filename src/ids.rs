#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct HostId(pub u8);

/// A nonzero, persisted pairing sequence number. The wire format uses three bytes.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct BondGeneration(core::num::NonZeroU32);

impl BondGeneration {
    pub const fn new(value: u32) -> Option<Self> {
        match core::num::NonZeroU32::new(value) {
            Some(value) if value.get() <= 0x00ff_ffff => Some(Self(value)),
            _ => None,
        }
    }

    pub const fn get(self) -> u32 {
        self.0.get()
    }

    pub(crate) fn encode(value: Option<Self>, bytes: &mut [u8]) {
        bytes.copy_from_slice(&value.map_or(0, Self::get).to_le_bytes()[..3]);
    }

    pub(crate) fn decode(bytes: &[u8]) -> Option<Self> {
        Self::new(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], 0]))
    }
}

pub const HOST_SLOT_MIN: u8 = 1;
pub const HOST_SLOT_MAX: u8 = 8;
pub const HOST_SLOT_COUNT: usize = (HOST_SLOT_MAX - HOST_SLOT_MIN + 1) as usize;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct InvalidHostSlot(pub u8);

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct HostSlot(u8);

impl HostSlot {
    pub const fn get(self) -> u8 {
        self.0
    }
}

impl TryFrom<u8> for HostSlot {
    type Error = InvalidHostSlot;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        if (HOST_SLOT_MIN..=HOST_SLOT_MAX).contains(&value) {
            Ok(Self(value))
        } else {
            Err(InvalidHostSlot(value))
        }
    }
}

impl From<HostSlot> for HostId {
    fn from(slot: HostSlot) -> Self {
        Self(slot.get())
    }
}

impl TryFrom<HostId> for HostSlot {
    type Error = InvalidHostSlot;

    fn try_from(host_id: HostId) -> Result<Self, Self::Error> {
        Self::try_from(host_id.0)
    }
}

impl HostId {
    pub fn validated(self) -> Result<HostSlot, InvalidHostSlot> {
        self.try_into()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct DeviceId(pub u8);

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct SlotId(pub u8);

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct InterfaceId(pub u8);

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct ReportId(pub u8);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_slot_rejects_zero_and_out_of_range_values() {
        assert_eq!(HOST_SLOT_COUNT, 8);
        assert_eq!(HostSlot::try_from(0), Err(InvalidHostSlot(0)));
        assert_eq!(HostSlot::try_from(9), Err(InvalidHostSlot(9)));
        assert_eq!(HostSlot::try_from(8).unwrap().get(), 8);
    }
}
