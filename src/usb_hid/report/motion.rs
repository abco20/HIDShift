//! Shared axis selection for decoding and in-place motion replacement.

use super::{
    FIELD_FLAG_RELATIVE, HidReportDescriptor, HidReportError, HidReportEvent, ReportField,
    USAGE_AC_PAN, USAGE_PAGE_CONSUMER, USAGE_PAGE_GENERIC_DESKTOP, USAGE_WHEEL, USAGE_X, USAGE_Y,
};
use crate::input::MouseMovement;

#[derive(Clone, Copy)]
pub(super) enum Axis {
    X,
    Y,
    Wheel,
    Pan,
}

impl Axis {
    pub(super) const ALL: [Self; 4] = [Self::X, Self::Y, Self::Wheel, Self::Pan];

    pub(super) fn event(self, value: i32) -> HidReportEvent {
        match self {
            Self::X => HidReportEvent::MouseX(value),
            Self::Y => HidReportEvent::MouseY(value),
            Self::Wheel => HidReportEvent::MouseWheel(value),
            Self::Pan => HidReportEvent::MousePan(value),
        }
    }

    fn value(self, movement: MouseMovement) -> i32 {
        match self {
            Self::X => movement.x.into(),
            Self::Y => movement.y.into(),
            Self::Wheel => movement.wheel.into(),
            Self::Pan => movement.pan.into(),
        }
    }
}

// Named tables let rwdata_hook.x keep these lookups beside the wired input path.
static DESKTOP_AXES: [(Axis, u16); 3] = [
    (Axis::X, USAGE_X),
    (Axis::Y, USAGE_Y),
    (Axis::Wheel, USAGE_WHEEL),
];
static CONSUMER_AXES: [(Axis, u16); 1] = [(Axis::Pan, USAGE_AC_PAN)];

impl ReportField {
    #[inline]
    pub(super) fn axes(self) -> impl Iterator<Item = (Axis, usize)> {
        let usages: &[_] = match self.usage_page {
            USAGE_PAGE_GENERIC_DESKTOP if self.is_variable() => &DESKTOP_AXES,
            USAGE_PAGE_CONSUMER if self.is_variable() => &CONSUMER_AXES,
            _ => &[],
        };
        usages
            .iter()
            .filter_map(move |&(axis, usage)| self.index_of_usage(usage).map(|index| (axis, index)))
    }
}

impl<const N: usize> HidReportDescriptor<N> {
    /// Rewrites relative mouse axes in an already encoded report. The
    /// transport uses this with cumulative motion totals: the Device computes
    /// the delta since the last accepted packet and writes that delta into the
    /// composite HID report before sending it to the PC.
    pub fn rewrite_relative_motion(
        &self,
        report: &[u8],
        movement: MouseMovement,
        out: &mut [u8],
    ) -> Result<usize, HidReportError> {
        if out.len() < report.len() {
            return Err(HidReportError::OutputBufferTooSmall);
        }
        let (report_id, payload) = self.report_id_for(report)?;
        // Validate every write before touching the caller's buffer.
        let mut writes = [const { None }; Axis::ALL.len()];
        for field in self
            .data_fields(report_id)
            .filter(|field| field.flags & FIELD_FLAG_RELATIVE != 0)
        {
            for (axis, index) in field.axes() {
                let write = &mut writes[axis as usize];
                if write.is_none() {
                    *write =
                        Some(field.encode_motion(payload.len(), index, axis.value(movement))?);
                }
            }
        }
        if writes.iter().all(Option::is_none) {
            return Err(HidReportError::MotionFieldMissing);
        }

        out[..report.len()].copy_from_slice(report);
        let payload = &mut out[usize::from(self.has_report_ids)..report.len()];
        for (bits, raw) in writes.into_iter().flatten() {
            for (bit, destination_bit) in bits.enumerate() {
                let byte = &mut payload[destination_bit / 8];
                let shift = destination_bit % 8;
                *byte = (*byte & !(1u8 << shift)) | ((((raw >> bit) & 1) as u8) << shift);
            }
        }
        Ok(report.len())
    }
}
