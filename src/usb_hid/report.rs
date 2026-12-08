use core::num::NonZeroU32;

use crate::input::{MouseButton, MouseMovement};

pub const USAGE_PAGE_GENERIC_DESKTOP: u16 = 0x01;
pub const USAGE_PAGE_KEYBOARD: u16 = 0x07;
pub const USAGE_PAGE_LED: u16 = 0x08;
pub const USAGE_PAGE_BUTTON: u16 = 0x09;
pub const USAGE_PAGE_CONSUMER: u16 = 0x0c;

pub const USAGE_X: u16 = 0x30;
pub const USAGE_Y: u16 = 0x31;
pub const USAGE_WHEEL: u16 = 0x38;
pub const USAGE_AC_PAN: u16 = 0x0238;

pub const FIELD_FLAG_CONSTANT: u8 = 0x01;
pub const FIELD_FLAG_VARIABLE: u8 = 0x02;
pub const FIELD_FLAG_RELATIVE: u8 = 0x04;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HidReportError {
    ReportIdMissing,
    UnknownReportId,
    TruncatedReport,
    InvalidField,
    KeyboardArrayError,
    TooManyFields,
    TooManyEvents,
    OutputBufferTooSmall,
    MotionFieldMissing,
}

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

    fn index_of_usage(self, usage: u16) -> Option<usize> {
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

    fn extract_value(self, payload: &[u8], index: usize) -> Option<i64> {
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

    fn encode_motion(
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
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct HidReportDescriptor<const N: usize> {
    len: usize,
    fields: [Option<InputField>; N],
    pub has_report_ids: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct InputField {
    field: ReportField,
    report_bits: u32,
}

impl<const N: usize> HidReportDescriptor<N> {
    pub const fn new(has_report_ids: bool) -> Self {
        Self {
            len: 0,
            fields: [None; N],
            has_report_ids,
        }
    }

    pub const fn len(&self) -> usize {
        self.len
    }

    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Adds a parsed Input field to the report layout.
    pub fn push(&mut self, field: ReportField) -> Result<(), HidReportError> {
        self.push_with_report_bits(field, 0)
    }

    /// Adds a field and its declared Input payload length, including padding.
    /// A length of zero lets packet validation use the fields' end offsets.
    pub fn push_with_report_bits(
        &mut self,
        mut field: ReportField,
        report_bits: u32,
    ) -> Result<(), HidReportError> {
        if self.len == N {
            return Err(HidReportError::TooManyFields);
        }

        // Some keyboards declare a one-bit-per-usage bitmap as an Array.
        if field.usage_page == USAGE_PAGE_KEYBOARD
            && field.count > 2
            && !field.is_constant()
            && field.bit_size == 1
            && field.logical_min == 0
            && field.logical_max == 1
            && !field.is_variable()
            && field.array_usage_index.is_none()
            && field.usage_max >= field.usage_min
            && u32::from(field.count) == u32::from(field.usage_max) - u32::from(field.usage_min) + 1
        {
            field.flags |= FIELD_FLAG_VARIABLE;
        }

        self.fields[self.len] = Some(InputField { field, report_bits });
        self.len += 1;
        Ok(())
    }

    pub fn fields(&self) -> impl Iterator<Item = ReportField> + '_ {
        self.fields[..self.len]
            .iter()
            .flatten()
            .map(|input| input.field)
    }

    pub fn report_id_for<'a>(&self, report: &'a [u8]) -> Result<(u8, &'a [u8]), HidReportError> {
        let (report_id, payload) = if self.has_report_ids {
            let (&id, payload) = report
                .split_first()
                .ok_or(HidReportError::ReportIdMissing)?;
            (id, payload)
        } else {
            (0, report)
        };

        let bit_len = self.input_report_bits(report_id)?;
        if usize::try_from(bit_len.div_ceil(8)).map_or(true, |len| len > payload.len()) {
            return Err(HidReportError::TruncatedReport);
        }
        Ok((report_id, payload))
    }

    /// Returns the Input payload length in bits, including padding when declared.
    pub fn input_report_bits(&self, report_id: u8) -> Result<u32, HidReportError> {
        let mut bit_len = 0;
        for input in self.fields[..self.len]
            .iter()
            .flatten()
            .filter(|input| input.field.report_id == report_id)
        {
            let field = input.field;
            if field.bit_size == 0
                || field.count == 0
                || (!field.is_constant() && field.bit_size > 32)
            {
                return Err(HidReportError::InvalidField);
            }
            let end = field
                .bit_offset
                .checked_add(u32::from(field.bit_size) * u32::from(field.count))
                .ok_or(HidReportError::InvalidField)?;
            bit_len = bit_len.max(end).max(input.report_bits);
        }
        if bit_len == 0 {
            return Err(HidReportError::UnknownReportId);
        }
        Ok(bit_len)
    }

    pub fn report_domains(&self, report_id: u8) -> HidReportDomains {
        let mut domains = HidReportDomains::empty();
        for field in self.fields().filter(|field| field.report_id == report_id) {
            domains.include(field);
        }
        domains
    }

    pub(crate) fn input_domains(&self) -> HidReportDomains {
        let mut domains = HidReportDomains::empty();
        for field in self.fields() {
            domains.include(field);
        }
        domains
    }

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
        let axes = [
            (USAGE_PAGE_GENERIC_DESKTOP, USAGE_X, i32::from(movement.x)),
            (USAGE_PAGE_GENERIC_DESKTOP, USAGE_Y, i32::from(movement.y)),
            (
                USAGE_PAGE_GENERIC_DESKTOP,
                USAGE_WHEEL,
                i32::from(movement.wheel),
            ),
            (USAGE_PAGE_CONSUMER, USAGE_AC_PAN, i32::from(movement.pan)),
        ];
        let mut writes = [const { None }; 4];
        for (write, (page, usage, value)) in writes.iter_mut().zip(axes) {
            *write = self
                .fields()
                .filter(|field| {
                    field.report_id == report_id
                        && !field.is_constant()
                        && field.is_variable()
                        && field.flags & FIELD_FLAG_RELATIVE != 0
                        && field.usage_page == page
                })
                .find_map(|field| field.index_of_usage(usage).map(|index| (field, index)))
                .map(|(field, index)| field.encode_motion(payload.len(), index, value))
                .transpose()?;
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

    fn extract_i32(
        &self,
        payload: &[u8],
        report_id: u8,
        usage_page: u16,
        usage: u16,
    ) -> Option<i32> {
        for field in self.fields() {
            if field.report_id != report_id
                || field.is_constant()
                || !field.is_variable()
                || field.usage_page != usage_page
            {
                continue;
            }

            let Some(index) = field.index_of_usage(usage) else {
                continue;
            };
            return field
                .extract_value(payload, index)
                .map(|value| value.min(i64::from(i32::MAX)) as i32);
        }

        None
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct HidReportDomains {
    pub keyboard: bool,
    pub mouse: bool,
    pub consumer: bool,
}

impl HidReportDomains {
    pub const fn empty() -> Self {
        Self {
            keyboard: false,
            mouse: false,
            consumer: false,
        }
    }

    #[inline]
    fn include(&mut self, field: ReportField) {
        if field.is_constant() {
            return;
        }
        match field.usage_page {
            USAGE_PAGE_KEYBOARD => self.keyboard = true,
            USAGE_PAGE_BUTTON => self.mouse = true,
            USAGE_PAGE_GENERIC_DESKTOP
                if field.is_variable()
                    && [USAGE_X, USAGE_Y, USAGE_WHEEL]
                        .into_iter()
                        .any(|usage| field.index_of_usage(usage).is_some()) =>
            {
                self.mouse = true;
            }
            USAGE_PAGE_CONSUMER => {
                let pan = field.is_variable() && field.index_of_usage(USAGE_AC_PAN).is_some();
                self.mouse |= pan;
                self.consumer |= !pan || field.count > 1 && field.usage_min != field.usage_max;
            }
            _ => {}
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HidReportEvent {
    KeyboardUsageDown(u8),
    MouseButtonDown(MouseButton),
    MouseX(i32),
    MouseY(i32),
    MouseWheel(i32),
    MousePan(i32),
    ConsumerUsageDown(u16),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct HidReportEvents<const N: usize> {
    len: usize,
    events: [Option<HidReportEvent>; N],
}

impl<const N: usize> HidReportEvents<N> {
    pub const fn new() -> Self {
        Self {
            len: 0,
            events: [None; N],
        }
    }

    pub const fn len(&self) -> usize {
        self.len
    }

    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn iter(&self) -> impl Iterator<Item = HidReportEvent> + '_ {
        self.events[..self.len].iter().filter_map(|event| *event)
    }

    pub fn clear(&mut self) {
        let mut index = 0;
        while index < self.len {
            self.events[index] = None;
            index += 1;
        }
        self.len = 0;
    }

    fn push(&mut self, event: HidReportEvent) -> Result<(), HidReportError> {
        if self.iter().any(|existing| existing == event) {
            return Ok(());
        }
        if self.len == N {
            return Err(HidReportError::TooManyEvents);
        }

        self.events[self.len] = Some(event);
        self.len += 1;
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn push_for_test(&mut self, event: HidReportEvent) {
        self.push(event).unwrap();
    }
}

impl<const N: usize> Default for HidReportEvents<N> {
    fn default() -> Self {
        Self::new()
    }
}

pub fn decode_report<const FIELDS: usize, const EVENTS: usize>(
    descriptor: &HidReportDescriptor<FIELDS>,
    report: &[u8],
    events: &mut HidReportEvents<EVENTS>,
) -> Result<(), HidReportError> {
    decode_report_with_id(descriptor, report, events).map(|_| ())
}

pub(super) fn decode_report_with_id<const FIELDS: usize, const EVENTS: usize>(
    descriptor: &HidReportDescriptor<FIELDS>,
    report: &[u8],
    events: &mut HidReportEvents<EVENTS>,
) -> Result<u8, HidReportError> {
    events.clear();
    let (report_id, payload) = descriptor.report_id_for(report)?;
    let result = decode_keyboard(descriptor, report_id, payload, events)
        .and_then(|()| decode_mouse(descriptor, report_id, payload, events))
        .and_then(|()| decode_consumer(descriptor, report_id, payload, events));
    if result.is_err() {
        events.clear();
    }
    result.map(|()| report_id)
}

fn active_usages(field: ReportField, payload: &[u8]) -> impl Iterator<Item = u16> + '_ {
    (0..usize::from(field.count)).filter_map(move |index| {
        if field.is_variable() {
            field.usage_at(index).filter(|_| {
                field
                    .extract_u32(payload, index)
                    .is_some_and(|value| value != 0)
            })
        } else {
            field.array_usage(payload, index)
        }
    })
}

fn decode_keyboard<const FIELDS: usize, const EVENTS: usize>(
    descriptor: &HidReportDescriptor<FIELDS>,
    report_id: u8,
    payload: &[u8],
    events: &mut HidReportEvents<EVENTS>,
) -> Result<(), HidReportError> {
    for field in descriptor.fields().filter(|field| {
        field.report_id == report_id
            && !field.is_constant()
            && field.usage_page == USAGE_PAGE_KEYBOARD
    }) {
        for usage in active_usages(field, payload) {
            match usage {
                1..=3 if !field.is_variable() => return Err(HidReportError::KeyboardArrayError),
                4..=255 => events.push(HidReportEvent::KeyboardUsageDown(usage as u8))?,
                _ => {}
            }
        }
    }
    Ok(())
}

fn decode_mouse<const FIELDS: usize, const EVENTS: usize>(
    descriptor: &HidReportDescriptor<FIELDS>,
    report_id: u8,
    payload: &[u8],
    events: &mut HidReportEvents<EVENTS>,
) -> Result<(), HidReportError> {
    if let Some(x) = descriptor.extract_i32(payload, report_id, USAGE_PAGE_GENERIC_DESKTOP, USAGE_X)
        && x != 0
    {
        events.push(HidReportEvent::MouseX(x))?;
    }
    if let Some(y) = descriptor.extract_i32(payload, report_id, USAGE_PAGE_GENERIC_DESKTOP, USAGE_Y)
        && y != 0
    {
        events.push(HidReportEvent::MouseY(y))?;
    }
    if let Some(wheel) =
        descriptor.extract_i32(payload, report_id, USAGE_PAGE_GENERIC_DESKTOP, USAGE_WHEEL)
        && wheel != 0
    {
        events.push(HidReportEvent::MouseWheel(wheel))?;
    }
    if let Some(pan) = descriptor.extract_i32(payload, report_id, USAGE_PAGE_CONSUMER, USAGE_AC_PAN)
        && pan != 0
    {
        events.push(HidReportEvent::MousePan(pan))?;
    }

    let mut buttons = 0u8;
    for field in descriptor.fields().filter(|field| {
        field.report_id == report_id
            && !field.is_constant()
            && field.usage_page == USAGE_PAGE_BUTTON
    }) {
        for usage in active_usages(field, payload).filter(|usage| (1..=5).contains(usage)) {
            buttons |= 1 << (usage - 1);
        }
    }
    for (index, button) in [
        MouseButton::Left,
        MouseButton::Right,
        MouseButton::Middle,
        MouseButton::Back,
        MouseButton::Forward,
    ]
    .into_iter()
    .enumerate()
    {
        if buttons & (1 << index) != 0 {
            events.push(HidReportEvent::MouseButtonDown(button))?;
        }
    }

    Ok(())
}

fn decode_consumer<const FIELDS: usize, const EVENTS: usize>(
    descriptor: &HidReportDescriptor<FIELDS>,
    report_id: u8,
    payload: &[u8],
    events: &mut HidReportEvents<EVENTS>,
) -> Result<(), HidReportError> {
    for field in descriptor.fields() {
        if field.report_id != report_id
            || field.is_constant()
            || field.usage_page != USAGE_PAGE_CONSUMER
        {
            continue;
        }

        for usage in active_usages(field, payload) {
            if usage != 0 && !(field.is_variable() && usage == USAGE_AC_PAN) {
                events.push(HidReportEvent::ConsumerUsageDown(usage))?;
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::usb_hid::test_fixtures;

    #[test]
    fn rejects_missing_unknown_and_truncated_reports_before_emitting_events() {
        let descriptor = test_fixtures::composite_report_id_descriptor();
        let mut events = HidReportEvents::<8>::new();
        for packet in [&[][..], &[0, 0], &[0xff, 0], &[1], &[1, 2], &[2, 1, 1]] {
            assert!(
                decode_report(&descriptor, packet, &mut events).is_err(),
                "{packet:?}"
            );
            assert!(events.is_empty());
        }

        let descriptor = test_fixtures::consumer_array_descriptor();
        assert!(decode_report(&descriptor, &[3, 0xe9], &mut events).is_err());
    }

    #[test]
    fn selects_array_usages_by_logical_index_and_deduplicates_selectors() {
        let mut descriptor = HidReportDescriptor::<3>::new(false);
        for (usage_page, usage_min, bit_offset) in [
            (USAGE_PAGE_KEYBOARD, 4, 0),
            (USAGE_PAGE_BUTTON, 1, 2),
            (USAGE_PAGE_CONSUMER, 0xe9, 4),
        ] {
            descriptor
                .push(ReportField {
                    report_id: 0,
                    usage_page,
                    usage_min,
                    usage_max: usage_min + 1,
                    array_usage_index: None,
                    bit_offset,
                    bit_size: 1,
                    count: 2,
                    flags: 0,
                    logical_min: 0,
                    logical_max: 1,
                })
                .unwrap();
        }
        let mut events = HidReportEvents::<3>::new();
        decode_report(&descriptor, &[0b01_11_00], &mut events).unwrap_err();
        assert!(events.is_empty());
        decode_report(&descriptor, &[0b11_11_00], &mut events).unwrap();
        assert_eq!(
            events.iter().collect::<Vec<_>>(),
            [
                HidReportEvent::KeyboardUsageDown(4),
                HidReportEvent::MouseButtonDown(MouseButton::Right),
                HidReportEvent::ConsumerUsageDown(0xea),
            ]
        );
    }

    #[test]
    fn unsigned_32_bit_axis_keeps_positive_direction() {
        let mut descriptor = HidReportDescriptor::<1>::new(false);
        descriptor
            .push(ReportField {
                report_id: 0,
                usage_page: USAGE_PAGE_GENERIC_DESKTOP,
                usage_min: USAGE_X,
                usage_max: USAGE_X,
                array_usage_index: None,
                bit_offset: 0,
                bit_size: 32,
                count: 1,
                flags: FIELD_FLAG_VARIABLE,
                logical_min: 0,
                logical_max: -1,
            })
            .unwrap();
        let mut events = HidReportEvents::<1>::new();
        decode_report(&descriptor, &u32::MAX.to_le_bytes(), &mut events).unwrap();
        assert_eq!(events.iter().next(), Some(HidReportEvent::MouseX(i32::MAX)));
    }

    #[test]
    fn mixed_consumer_variables_keep_pan_and_consumer_domains() {
        let mut descriptor = HidReportDescriptor::<1>::new(false);
        descriptor
            .push(ReportField {
                report_id: 0,
                usage_page: USAGE_PAGE_CONSUMER,
                usage_min: USAGE_AC_PAN - 1,
                usage_max: USAGE_AC_PAN,
                array_usage_index: None,
                bit_offset: 0,
                bit_size: 8,
                count: 2,
                flags: FIELD_FLAG_VARIABLE,
                logical_min: -127,
                logical_max: 127,
            })
            .unwrap();
        let frame = crate::usb_hid::frame::decode_standard_input_frame::<1, 2>(
            crate::ids::DeviceId(1),
            crate::ids::InterfaceId(1),
            &descriptor,
            &[0, 0],
        )
        .unwrap();
        assert!(frame.mouse.is_some());
        assert!(frame.consumer.is_some());
    }

    #[test]
    fn motion_rewrite_rejects_inverted_signed_bounds() {
        let mut descriptor = HidReportDescriptor::<1>::new(false);
        descriptor
            .push(ReportField {
                report_id: 0,
                usage_page: USAGE_PAGE_GENERIC_DESKTOP,
                usage_min: USAGE_X,
                usage_max: USAGE_X,
                array_usage_index: None,
                bit_offset: 0,
                bit_size: 8,
                count: 1,
                flags: FIELD_FLAG_VARIABLE | FIELD_FLAG_RELATIVE,
                logical_min: -1,
                logical_max: -2,
            })
            .unwrap();
        let mut output = [0x55];
        assert_eq!(
            descriptor.rewrite_relative_motion(&[0], MouseMovement::neutral(), &mut output),
            Err(HidReportError::InvalidField)
        );
        assert_eq!(output, [0x55]);
    }

    #[test]
    fn explicitly_described_zero_id_uses_the_layout_framing() {
        let field = ReportField {
            report_id: 0,
            usage_page: USAGE_PAGE_KEYBOARD,
            usage_min: 4,
            usage_max: 4,
            array_usage_index: None,
            bit_offset: 0,
            bit_size: 1,
            count: 1,
            flags: FIELD_FLAG_VARIABLE,
            logical_min: 0,
            logical_max: 1,
        };
        let mut unnumbered = HidReportDescriptor::<1>::new(false);
        unnumbered.push(field).unwrap();
        let mut mixed = HidReportDescriptor::<2>::new(true);
        mixed.push(field).unwrap();
        mixed
            .push(ReportField {
                report_id: 7,
                usage_min: 5,
                usage_max: 5,
                ..field
            })
            .unwrap();

        let mut events = HidReportEvents::<1>::new();
        for (event, packet) in [(4, &[0, 1][..]), (5, &[7, 1][..])] {
            decode_report(&mixed, packet, &mut events).unwrap();
            assert_eq!(
                events.iter().next(),
                Some(HidReportEvent::KeyboardUsageDown(event))
            );
        }
        assert_eq!(
            decode_report(&mixed, &[0], &mut events),
            Err(HidReportError::TruncatedReport)
        );
        assert_eq!(
            decode_report(&mixed, &[1, 1], &mut events),
            Err(HidReportError::UnknownReportId)
        );
        decode_report(&unnumbered, &[1], &mut events).unwrap();
        assert_eq!(
            events.iter().next(),
            Some(HidReportEvent::KeyboardUsageDown(4))
        );
        assert_eq!(
            decode_report(&unnumbered, &[], &mut events),
            Err(HidReportError::TruncatedReport)
        );
    }

    #[test]
    fn malformed_field_dimensions_and_offsets_fail_cleanly() {
        let field = ReportField {
            report_id: 0,
            usage_page: USAGE_PAGE_GENERIC_DESKTOP,
            usage_min: USAGE_X,
            usage_max: USAGE_X,
            array_usage_index: None,
            bit_offset: 0,
            bit_size: 32,
            count: 1,
            flags: FIELD_FLAG_VARIABLE,
            logical_min: 0,
            logical_max: -1,
        };
        let mut events = HidReportEvents::<1>::new();
        for invalid in [
            ReportField {
                bit_size: 0,
                ..field
            },
            ReportField {
                bit_size: 33,
                ..field
            },
            ReportField { count: 0, ..field },
            ReportField {
                bit_offset: u32::MAX - 31,
                count: u16::MAX,
                ..field
            },
        ] {
            let mut descriptor = HidReportDescriptor::<1>::new(false);
            descriptor.push(invalid).unwrap();
            assert_eq!(
                decode_report(&descriptor, &[0; 8], &mut events),
                Err(HidReportError::InvalidField)
            );
            assert!(events.is_empty());
        }
    }

    #[test]
    fn decodes_unaligned_signed_and_unsigned_motion_at_nonstandard_widths() {
        for (page, usage, event) in [
            (
                USAGE_PAGE_GENERIC_DESKTOP,
                USAGE_X,
                HidReportEvent::MouseX as fn(i32) -> _,
            ),
            (USAGE_PAGE_GENERIC_DESKTOP, USAGE_Y, HidReportEvent::MouseY),
            (
                USAGE_PAGE_GENERIC_DESKTOP,
                USAGE_WHEEL,
                HidReportEvent::MouseWheel,
            ),
            (USAGE_PAGE_CONSUMER, USAGE_AC_PAN, HidReportEvent::MousePan),
        ] {
            for width in [12, 16, 24, 32] {
                let sign_bit = 1u32 << (width - 1);
                let mask = sign_bit | (sign_bit - 1);
                let field = ReportField {
                    report_id: 0,
                    usage_page: page,
                    usage_min: usage,
                    usage_max: usage,
                    array_usage_index: None,
                    bit_offset: 3,
                    bit_size: width,
                    count: 1,
                    flags: FIELD_FLAG_VARIABLE,
                    logical_min: 0,
                    logical_max: mask as i32,
                };
                for (field, raw, expected) in [
                    (field, mask, mask.min(i32::MAX as u32) as i32),
                    (
                        ReportField {
                            logical_min: -(i64::from(sign_bit)) as i32,
                            logical_max: (sign_bit - 1) as i32,
                            ..field
                        },
                        sign_bit,
                        -(i64::from(sign_bit)) as i32,
                    ),
                ] {
                    let mut descriptor = HidReportDescriptor::<1>::new(false);
                    descriptor.push(field).unwrap();
                    let payload = ((u64::from(raw) << 3) | 7).to_le_bytes();
                    let mut events = HidReportEvents::<1>::new();
                    decode_report(
                        &descriptor,
                        &payload[..(3 + usize::from(width)).div_ceil(8)],
                        &mut events,
                    )
                    .unwrap();
                    assert_eq!(events.iter().next(), Some(event(expected)));
                }
            }
        }
    }

    #[test]
    fn array_error_rollover_does_not_turn_into_a_keyboard_release() {
        let descriptor = test_fixtures::composite_report_id_descriptor();
        let mut events = HidReportEvents::<4>::new();
        for status in 1..=3 {
            let packet = test_fixtures::keyboard_report(2, 4, status);
            assert_eq!(
                decode_report(&descriptor, &packet, &mut events),
                Err(HidReportError::KeyboardArrayError)
            );
            assert!(events.is_empty());
        }
    }

    #[test]
    fn signed_selectors_index_from_the_logical_minimum() {
        let mut descriptor = HidReportDescriptor::<1>::new(false);
        descriptor
            .push(ReportField {
                report_id: 0,
                usage_page: USAGE_PAGE_CONSUMER,
                usage_min: 0xe9,
                usage_max: 0xea,
                array_usage_index: None,
                bit_offset: 0,
                bit_size: 2,
                count: 1,
                flags: 0,
                logical_min: -1,
                logical_max: 0,
            })
            .unwrap();
        let mut events = HidReportEvents::<1>::new();
        for (report, expected) in [
            (0b11, Some(HidReportEvent::ConsumerUsageDown(0xe9))),
            (0b00, Some(HidReportEvent::ConsumerUsageDown(0xea))),
            (0b01, None),
            (0b10, None),
        ] {
            decode_report(&descriptor, &[report], &mut events).unwrap();
            assert_eq!(events.iter().next(), expected);
        }
    }

    #[test]
    fn motion_rewrite_preserves_absolute_axes_and_unrelated_bits() {
        let field = ReportField {
            report_id: 0,
            usage_page: USAGE_PAGE_GENERIC_DESKTOP,
            usage_min: USAGE_X,
            usage_max: USAGE_X,
            array_usage_index: None,
            bit_offset: 1,
            bit_size: 3,
            count: 1,
            flags: FIELD_FLAG_VARIABLE,
            logical_min: -8,
            logical_max: 7,
        };
        let mut descriptor = HidReportDescriptor::<2>::new(false);
        descriptor.push(field).unwrap();
        descriptor
            .push(ReportField {
                usage_min: USAGE_Y,
                usage_max: USAGE_Y,
                array_usage_index: None,
                bit_offset: 4,
                flags: FIELD_FLAG_VARIABLE | FIELD_FLAG_RELATIVE,
                ..field
            })
            .unwrap();
        let mut output = [0];
        let movement = MouseMovement {
            x: 0,
            y: -10,
            ..MouseMovement::neutral()
        };
        descriptor
            .rewrite_relative_motion(&[0b1011_0111], movement, &mut output)
            .unwrap();
        assert_eq!(output, [0b1100_0111]);
    }

    #[test]
    fn normalizes_only_matching_keyboard_array_fields() {
        let bitmap = ReportField {
            report_id: 3,
            usage_page: USAGE_PAGE_KEYBOARD,
            usage_min: 0x04,
            usage_max: 0x0b,
            array_usage_index: None,
            bit_offset: 0,
            bit_size: 1,
            count: 8,
            flags: 0x40,
            logical_min: 0,
            logical_max: 1,
        };
        let mut descriptor = HidReportDescriptor::<1>::new(true);
        descriptor.push(bitmap).unwrap();
        assert_eq!(
            descriptor.fields().next().unwrap().flags,
            bitmap.flags | FIELD_FLAG_VARIABLE
        );

        for array in [
            ReportField {
                usage_page: USAGE_PAGE_BUTTON,
                ..bitmap
            },
            ReportField {
                bit_size: 8,
                ..bitmap
            },
            ReportField {
                logical_min: -1,
                ..bitmap
            },
            ReportField {
                logical_max: 2,
                ..bitmap
            },
            ReportField { count: 7, ..bitmap },
            ReportField {
                usage_min: 0x0c,
                count: 0,
                ..bitmap
            },
            ReportField {
                usage_min: 0,
                usage_max: u16::MAX,
                count: u16::MAX,
                ..bitmap
            },
        ] {
            let mut descriptor = HidReportDescriptor::<1>::new(true);
            descriptor.push(array).unwrap();
            assert_eq!(descriptor.fields().next(), Some(array));
        }
    }

    #[test]
    fn decodes_boot_keyboard_array_report() {
        let mut descriptor = HidReportDescriptor::<4>::new(false);
        descriptor
            .push(ReportField {
                report_id: 0,
                usage_page: USAGE_PAGE_KEYBOARD,
                usage_min: 0,
                usage_max: 0xff,
                array_usage_index: None,
                bit_offset: 16,
                bit_size: 8,
                count: 6,
                flags: 0,
                logical_min: 0,
                logical_max: 255,
            })
            .unwrap();
        let mut events = HidReportEvents::<8>::new();

        decode_report(
            &descriptor,
            &[0x02, 0x00, 0x04, 0x05, 0x00, 0x00, 0x00, 0x00],
            &mut events,
        )
        .unwrap();

        assert_eq!(
            events.iter().collect::<Vec<_>>(),
            vec![
                HidReportEvent::KeyboardUsageDown(0x04),
                HidReportEvent::KeyboardUsageDown(0x05),
            ]
        );
    }

    #[test]
    fn decodes_nkro_keyboard_variable_bits() {
        let mut descriptor = HidReportDescriptor::<2>::new(false);
        descriptor
            .push(ReportField {
                report_id: 0,
                usage_page: USAGE_PAGE_KEYBOARD,
                usage_min: 0x04,
                usage_max: 0x0b,
                array_usage_index: None,
                bit_offset: 0,
                bit_size: 1,
                count: 8,
                flags: FIELD_FLAG_VARIABLE,
                logical_min: 0,
                logical_max: 1,
            })
            .unwrap();
        let mut events = HidReportEvents::<8>::new();

        decode_report(&descriptor, &[0b1000_0011], &mut events).unwrap();

        assert_eq!(
            events.iter().collect::<Vec<_>>(),
            vec![
                HidReportEvent::KeyboardUsageDown(0x04),
                HidReportEvent::KeyboardUsageDown(0x05),
                HidReportEvent::KeyboardUsageDown(0x0b),
            ]
        );
    }

    #[test]
    fn rewrites_relative_motion_in_a_numbered_report() {
        let mut descriptor = HidReportDescriptor::<3>::new(true);
        descriptor
            .push(ReportField {
                report_id: 1,
                usage_page: USAGE_PAGE_BUTTON,
                usage_min: 1,
                usage_max: 3,
                array_usage_index: None,
                bit_offset: 0,
                bit_size: 1,
                count: 3,
                flags: FIELD_FLAG_VARIABLE,
                logical_min: 0,
                logical_max: 1,
            })
            .unwrap();
        descriptor
            .push(ReportField {
                report_id: 1,
                usage_page: USAGE_PAGE_GENERIC_DESKTOP,
                usage_min: USAGE_X,
                usage_max: USAGE_X,
                array_usage_index: None,
                bit_offset: 8,
                bit_size: 8,
                count: 1,
                flags: FIELD_FLAG_VARIABLE | FIELD_FLAG_RELATIVE,
                logical_min: -127,
                logical_max: 127,
            })
            .unwrap();
        descriptor
            .push(ReportField {
                report_id: 1,
                usage_page: USAGE_PAGE_GENERIC_DESKTOP,
                usage_min: USAGE_Y,
                usage_max: USAGE_Y,
                array_usage_index: None,
                bit_offset: 16,
                bit_size: 8,
                count: 1,
                flags: FIELD_FLAG_VARIABLE | FIELD_FLAG_RELATIVE,
                logical_min: -127,
                logical_max: 127,
            })
            .unwrap();

        let mut rewritten = [0; 4];
        assert_eq!(
            descriptor
                .rewrite_relative_motion(
                    &[1, 0, 0, 0],
                    MouseMovement {
                        x: 5,
                        y: -6,
                        wheel: 0,
                        pan: 0,
                    },
                    &mut rewritten,
                )
                .unwrap(),
            4
        );
        let mut events = HidReportEvents::<8>::new();
        decode_report(&descriptor, &rewritten, &mut events).unwrap();
        assert_eq!(
            events.iter().collect::<Vec<_>>(),
            vec![HidReportEvent::MouseX(5), HidReportEvent::MouseY(-6)]
        );
    }

    #[test]
    fn decodes_report_id_mouse_report() {
        let mut descriptor = HidReportDescriptor::<4>::new(true);
        descriptor
            .push(ReportField {
                report_id: 2,
                usage_page: USAGE_PAGE_BUTTON,
                usage_min: 1,
                usage_max: 3,
                array_usage_index: None,
                bit_offset: 0,
                bit_size: 1,
                count: 3,
                flags: FIELD_FLAG_VARIABLE,
                logical_min: 0,
                logical_max: 1,
            })
            .unwrap();
        descriptor
            .push(ReportField {
                report_id: 2,
                usage_page: USAGE_PAGE_GENERIC_DESKTOP,
                usage_min: USAGE_X,
                usage_max: USAGE_Y,
                array_usage_index: None,
                bit_offset: 8,
                bit_size: 8,
                count: 2,
                flags: FIELD_FLAG_VARIABLE,
                logical_min: -127,
                logical_max: 127,
            })
            .unwrap();
        let mut events = HidReportEvents::<8>::new();

        decode_report(&descriptor, &[2, 0b0000_0101, 0x05, 0xfe], &mut events).unwrap();

        assert_eq!(
            events.iter().collect::<Vec<_>>(),
            vec![
                HidReportEvent::MouseX(5),
                HidReportEvent::MouseY(-2),
                HidReportEvent::MouseButtonDown(MouseButton::Left),
                HidReportEvent::MouseButtonDown(MouseButton::Middle),
            ]
        );
    }

    #[test]
    fn decodes_consumer_array_report() {
        let descriptor = test_fixtures::consumer_array_descriptor();
        let mut events = HidReportEvents::<4>::new();

        decode_report(&descriptor, &[3, 0xe9, 0x00], &mut events).unwrap();

        assert_eq!(
            events.iter().collect::<Vec<_>>(),
            vec![HidReportEvent::ConsumerUsageDown(0x00e9)]
        );
    }

    #[test]
    fn consumer_array_with_ac_pan_range_stays_out_of_mouse_domain() {
        let mut descriptor = HidReportDescriptor::<1>::new(true);
        descriptor
            .push(ReportField {
                report_id: 3,
                usage_page: USAGE_PAGE_CONSUMER,
                usage_min: USAGE_AC_PAN,
                usage_max: USAGE_AC_PAN + 1,
                array_usage_index: None,
                bit_offset: 0,
                bit_size: 16,
                count: 2,
                flags: 0,
                logical_min: 0,
                logical_max: i32::from(USAGE_AC_PAN + 1),
            })
            .unwrap();

        assert_eq!(
            descriptor.report_domains(3),
            HidReportDomains {
                keyboard: false,
                mouse: false,
                consumer: true,
            }
        );
    }

    #[test]
    fn golden_composite_descriptor_decodes_keyboard_mouse_pan_and_consumer_reports() {
        let descriptor = test_fixtures::composite_report_id_descriptor();
        let mut events = HidReportEvents::<8>::new();

        decode_report(
            &descriptor,
            &test_fixtures::keyboard_report(0b0000_0010, 0x04, 0x05),
            &mut events,
        )
        .unwrap();
        assert_eq!(
            events.iter().collect::<Vec<_>>(),
            vec![
                HidReportEvent::KeyboardUsageDown(0xe1),
                HidReportEvent::KeyboardUsageDown(0x04),
                HidReportEvent::KeyboardUsageDown(0x05),
            ]
        );

        decode_report(
            &descriptor,
            &test_fixtures::mouse_report(0b0001_0001, 12, -3, 1, -2),
            &mut events,
        )
        .unwrap();
        assert_eq!(
            events.iter().collect::<Vec<_>>(),
            vec![
                HidReportEvent::MouseX(12),
                HidReportEvent::MouseY(-3),
                HidReportEvent::MouseWheel(1),
                HidReportEvent::MousePan(-2),
                HidReportEvent::MouseButtonDown(MouseButton::Left),
                HidReportEvent::MouseButtonDown(MouseButton::Forward),
            ]
        );

        decode_report(
            &descriptor,
            &test_fixtures::consumer_report(0x00e9),
            &mut events,
        )
        .unwrap();
        assert_eq!(
            events.iter().collect::<Vec<_>>(),
            vec![HidReportEvent::ConsumerUsageDown(0x00e9)]
        );
    }
}
