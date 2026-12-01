use super::{MANAGEMENT_RESPONSE_LEN, ManagementSetting};
use crate::settings::{SETTING_DESCRIPTORS, SettingId, SettingTarget};

pub(super) const SETTINGS_BATCH_PAYLOAD_LEN: u8 = (MANAGEMENT_RESPONSE_LEN - 5) as u8;
const VALUE_BYTES: usize = SETTINGS_BATCH_PAYLOAD_LEN as usize - 2;

/// A page of consecutive settings in schema order within the target's scope.
/// The schema supplies IDs and bit widths. Values are packed least-significant
/// bit first, using widths that also preserve values accepted from storage.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ManagementSettingsBatch {
    target: SettingTarget,
    start_index: u8,
    pub(super) values: [u8; VALUE_BYTES],
}

impl ManagementSettingsBatch {
    pub fn from_values(
        target: SettingTarget,
        start_index: u8,
        mut read: impl FnMut(SettingId) -> Option<i32>,
    ) -> Option<Self> {
        let mut page = Self::from_bytes(target, start_index, [0; VALUE_BYTES])?;
        for (id, offset, width) in layout(target, start_index) {
            let value = u16::try_from(read(id)?).ok()?;
            if u32::from(value) >= 1 << width {
                return None;
            }
            for (byte, shift, mask, consumed) in bit_chunks(offset, width) {
                page.values[byte] |= ((value >> consumed) as u8 & mask) << shift;
            }
        }
        Some(page)
    }

    pub(super) fn from_bytes(
        target: SettingTarget,
        start_index: u8,
        values: [u8; VALUE_BYTES],
    ) -> Option<Self> {
        if let SettingTarget::Destination(output) = target
            && output.validate().is_err()
        {
            return None;
        }
        scoped_ids(target).nth(start_index as usize)?;
        Some(Self {
            target,
            start_index,
            values,
        })
    }

    pub const fn target(&self) -> SettingTarget {
        self.target
    }

    pub const fn start_index(&self) -> u8 {
        self.start_index
    }

    /// The cursor for the next page, or `None` when the target is complete.
    pub fn next_index(&self) -> Option<u8> {
        let next = self.start_index as usize + layout(self.target, self.start_index).count();
        scoped_ids(self.target).nth(next).map(|_| next as u8)
    }

    pub fn settings(&self) -> impl Iterator<Item = ManagementSetting> + '_ {
        layout(self.target, self.start_index).map(|(id, offset, width)| {
            let mut value = 0;
            for (byte, shift, mask, consumed) in bit_chunks(offset, width) {
                value |= i32::from((self.values[byte] >> shift) & mask) << consumed;
            }
            ManagementSetting {
                id,
                target: self.target,
                value,
            }
        })
    }
}

fn scoped_ids(target: SettingTarget) -> impl Iterator<Item = SettingId> {
    let scope = target.scope();
    SETTING_DESCRIPTORS
        .iter()
        .filter(move |descriptor| descriptor.scope == scope)
        .map(|descriptor| descriptor.id)
}

fn layout(target: SettingTarget, start_index: u8) -> impl Iterator<Item = (SettingId, usize, u8)> {
    scoped_ids(target)
        .skip(start_index as usize)
        .scan(0, |offset, id| {
            let width = id.batch_bits();
            let start = *offset;
            *offset += usize::from(width);
            (*offset <= VALUE_BYTES * 8).then_some((id, start, width))
        })
}

fn bit_chunks(offset: usize, width: u8) -> impl Iterator<Item = (usize, usize, u8, usize)> {
    let mut consumed = 0;
    core::iter::from_fn(move || {
        if consumed == usize::from(width) {
            return None;
        }
        let bit = offset + consumed;
        let shift = bit % 8;
        let len = (8 - shift).min(usize::from(width) - consumed);
        let chunk = (bit / 8, shift, ((1u16 << len) - 1) as u8, consumed);
        consumed += len;
        Some(chunk)
    })
}
