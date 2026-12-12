use core::num::NonZeroU32;

use super::{FIELD_FLAG_CONSTANT, FIELD_FLAG_VARIABLE, HidReportError, USAGE_PAGE_KEYBOARD};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ReportField {
    pub report_id: u8,
    pub usage_page: u16,
    pub usage_min: u16,
    pub usage_max: u16,
    /// One-based position of `usage_min` in a sparse Array's usage list.
    pub array_usage_index: Option<NonZeroU32>,
    pub bit_offset: u32,
    pub bit_size: u8,
    pub count: u16,
    pub flags: u8,
    pub logical_min: i32,
    /// Unsigned maxima use the same 32 bits when the logical minimum is nonnegative.
    pub logical_max: i32,
}

impl ReportField {
    pub(super) fn normalize_keyboard_bitmap(&mut self) {
        // Some keyboards declare a one-bit-per-usage bitmap as an Array.
        if self.usage_page == USAGE_PAGE_KEYBOARD
            && self.count > 2
            && !self.is_constant()
            && self.bit_size == 1
            && self.logical_min == 0
            && self.logical_max == 1
            && !self.is_variable()
            && self.array_usage_index.is_none()
            && self.usage_max >= self.usage_min
            && u32::from(self.count) == u32::from(self.usage_max) - u32::from(self.usage_min) + 1
        {
            self.flags |= FIELD_FLAG_VARIABLE;
        }
    }

    pub const fn is_constant(self) -> bool {
        self.flags & FIELD_FLAG_CONSTANT != 0
    }

    pub const fn is_variable(self) -> bool {
        self.flags & FIELD_FLAG_VARIABLE != 0
    }

    fn usage_at(self, index: usize) -> Option<u16> {
        if index >= self.count as usize {
            return None;
        }

        self.usage_min
            .checked_add(index as u16)
            .filter(|&usage| usage <= self.usage_max)
    }

    pub(super) fn index_of_usage(self, usage: u16) -> Option<usize> {
        if usage < self.usage_min || usage > self.usage_max {
            return None;
        }

        let index = (usage - self.usage_min) as usize;
        if index < self.count as usize {
            Some(index)
        } else {
            None
        }
    }

    fn bit_range(self, payload_len: usize, index: usize) -> Option<core::ops::Range<usize>> {
        if !(1..=32).contains(&self.bit_size) || index >= usize::from(self.count) {
            return None;
        }
        let width = usize::from(self.bit_size);
        let start = usize::try_from(self.bit_offset)
            .ok()?
            .checked_add(index.checked_mul(width)?)?;
        let end = start.checked_add(width)?;
        (end.div_ceil(8) <= payload_len).then_some(start..end)
    }

    fn extract_u32(self, payload: &[u8], index: usize) -> Option<u32> {
        let bits = self.bit_range(payload.len(), index)?;
        let mut value = 0;
        for (bit, source_bit) in bits.enumerate() {
            let bit_value = (payload[source_bit / 8] >> (source_bit % 8)) & 1;
            value |= u32::from(bit_value) << bit;
        }
        Some(value)
    }

    pub(super) fn extract_value(self, payload: &[u8], index: usize) -> Option<i64> {
        let raw = self.extract_u32(payload, index)?;
        if self.logical_min < 0 {
            let shift = 32 - self.bit_size;
            return Some(i64::from(((raw << shift) as i32) >> shift));
        }
        Some(i64::from(raw))
    }

    fn logical_max_value(self) -> i64 {
        if self.logical_min < 0 {
            i64::from(self.logical_max)
        } else {
            // The field stores the original bits of a potentially unsigned maximum.
            i64::from(self.logical_max as u32)
        }
    }

    fn array_usage(self, payload: &[u8], index: usize) -> Option<u16> {
        let selector = self.extract_value(payload, index)?;
        // Some 6KRO keyboards send extended key codes above their advertised boot range.
        if self.array_usage_index.is_none()
            && self.usage_page == USAGE_PAGE_KEYBOARD
            && self.usage_min == 0
            && self.logical_min == 0
        {
            return u16::try_from(selector).ok();
        }
        if selector > self.logical_max_value() {
            return None;
        }
        let usage_index = self.array_usage_index.map_or(0, |index| index.get() - 1);
        let index =
            u16::try_from(selector - i64::from(self.logical_min) - i64::from(usage_index)).ok()?;
        self.usage_min
            .checked_add(index)
            .filter(|usage| *usage <= self.usage_max)
    }

    pub(super) fn encode_motion(
        self,
        payload_len: usize,
        index: usize,
        value: i32,
    ) -> Result<(core::ops::Range<usize>, u32), HidReportError> {
        let bits = self
            .bit_range(payload_len, index)
            .ok_or(HidReportError::InvalidField)?;
        let signed = self.logical_min < 0;
        let magnitude_bits = self.bit_size - u8::from(signed);
        let magnitude = 1i64 << magnitude_bits;
        let minimum = i64::from(self.logical_min).max(if signed { -magnitude } else { 0 });
        let maximum = self.logical_max_value().min(magnitude - 1);
        if minimum > maximum {
            return Err(HidReportError::InvalidField);
        }
        Ok((bits, i64::from(value).clamp(minimum, maximum) as u32))
    }

    pub(super) fn active_usages(self, payload: &[u8]) -> impl Iterator<Item = u16> + '_ {
        (0..usize::from(self.count)).filter_map(move |index| {
            if self.is_variable() {
                self.usage_at(index).filter(|_| {
                    self.extract_u32(payload, index)
                        .is_some_and(|value| value != 0)
                })
            } else {
                self.array_usage(payload, index)
            }
        })
    }
}
