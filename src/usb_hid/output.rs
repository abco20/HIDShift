use crate::input::KeyboardLedState;
use crate::usb_hid::report::{
    FIELD_FLAG_CONSTANT, FIELD_FLAG_VARIABLE, USAGE_PAGE_GENERIC_DESKTOP, USAGE_PAGE_LED,
};

pub const MAX_KEYBOARD_LED_OUTPUT_REPORT_LEN: usize = 8;

pub const LED_USAGE_NUM_LOCK: u16 = 0x01;
pub const LED_USAGE_CAPS_LOCK: u16 = 0x02;
pub const LED_USAGE_SCROLL_LOCK: u16 = 0x03;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum KeyboardLedOutputError {
    ReportTooLong,
    MissingLedUsages,
    InvalidDescriptor,
    InvalidLayout,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct KeyboardLedOutputReport {
    pub report_id: Option<u8>,
    pub byte_len: usize,
    pub num_lock_bit: Option<BitPos>,
    pub caps_lock_bit: Option<BitPos>,
    pub scroll_lock_bit: Option<BitPos>,
}

impl KeyboardLedOutputReport {
    pub const fn boot_keyboard() -> Self {
        Self {
            report_id: None,
            byte_len: 1,
            num_lock_bit: Some(BitPos::new(0, 0)),
            caps_lock_bit: Some(BitPos::new(0, 1)),
            scroll_lock_bit: Some(BitPos::new(0, 2)),
        }
    }

    pub fn from_report_descriptor(descriptor: &[u8]) -> Result<Self, KeyboardLedOutputError> {
        let mut parser = OutputReportParser::new();
        parser.parse(descriptor)?;
        parser.keyboard_led_report()
    }

    pub fn build(
        self,
        leds: KeyboardLedState,
    ) -> Result<KeyboardLedOutputBytes, KeyboardLedOutputError> {
        if self.byte_len > MAX_KEYBOARD_LED_OUTPUT_REPORT_LEN {
            return Err(KeyboardLedOutputError::ReportTooLong);
        }

        let mut bytes = KeyboardLedOutputBytes {
            len: self.byte_len,
            report_id: self.report_id,
            bytes: [0; MAX_KEYBOARD_LED_OUTPUT_REPORT_LEN],
        };

        let data_offset = usize::from(self.report_id.is_some());
        if self.byte_len <= data_offset || self.report_id == Some(0) {
            return Err(KeyboardLedOutputError::InvalidLayout);
        }
        if let Some(report_id) = self.report_id {
            bytes.bytes[0] = report_id;
        }
        let payload = &mut bytes.bytes[data_offset..self.byte_len];
        for (position, led) in [
            (self.num_lock_bit, KeyboardLedState::NUM_LOCK),
            (self.caps_lock_bit, KeyboardLedState::CAPS_LOCK),
            (self.scroll_lock_bit, KeyboardLedState::SCROLL_LOCK),
        ] {
            if let Some(position) = position {
                let byte = payload
                    .get_mut(position.byte_index)
                    .ok_or(KeyboardLedOutputError::InvalidLayout)?;
                let mask = 1u8
                    .checked_shl(u32::from(position.bit_index))
                    .ok_or(KeyboardLedOutputError::InvalidLayout)?;
                if leds.contains(led) {
                    *byte |= mask;
                }
            }
        }

        Ok(bytes)
    }
}

const MAX_OUTPUT_BITS: u8 = (MAX_KEYBOARD_LED_OUTPUT_REPORT_LEN * 8) as u8;
const MAX_LOCAL_USAGES: usize = MAX_OUTPUT_BITS as usize;
const MAX_GLOBAL_STACK_DEPTH: usize = 16;

#[derive(Clone, Copy, Default)]
struct GlobalState {
    usage_page: u16,
    report_size: u32,
    report_count: u32,
    report_id: u8,
}

struct LocalState {
    usages: heapless::Vec<u32, MAX_LOCAL_USAGES>,
    usage_min: Option<u32>,
}

impl LocalState {
    const EMPTY: Self = Self {
        usages: heapless::Vec::new(),
        usage_min: None,
    };

    fn push_range(&mut self, max: u32) -> Result<(), KeyboardLedOutputError> {
        let min = self
            .usage_min
            .take()
            .ok_or(KeyboardLedOutputError::InvalidDescriptor)?;
        if min > max || min >> 16 != max >> 16 {
            return Err(KeyboardLedOutputError::InvalidDescriptor);
        }
        let remaining = MAX_LOCAL_USAGES - self.usages.len();
        for usage in (min..=max).take(remaining) {
            let _ = self.usages.push(usage);
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Default)]
struct OutputReportState {
    bit_len: u8,
    order: u8,
    led_bits: [Option<u8>; 3],
}

struct OutputReportParser {
    global: GlobalState,
    local: LocalState,
    global_stack: heapless::Vec<GlobalState, MAX_GLOBAL_STACK_DEPTH>,
    reports: [OutputReportState; 256],
    report_count: u16,
    has_report_ids: bool,
    has_unnumbered_reports: bool,
    collection_depth: usize,
    keyboard_application_depth: Option<usize>,
}

impl OutputReportParser {
    fn new() -> Self {
        Self {
            global: GlobalState::default(),
            local: LocalState::EMPTY,
            global_stack: heapless::Vec::new(),
            reports: [OutputReportState::default(); 256],
            report_count: 0,
            has_report_ids: false,
            has_unnumbered_reports: false,
            collection_depth: 0,
            keyboard_application_depth: None,
        }
    }

    fn parse(&mut self, mut descriptor: &[u8]) -> Result<(), KeyboardLedOutputError> {
        use KeyboardLedOutputError::InvalidDescriptor;

        // HID descriptors encode their report descriptor length in two bytes.
        if descriptor.len() > usize::from(u16::MAX) {
            return Err(InvalidDescriptor);
        }
        while let Some((&prefix, rest)) = descriptor.split_first() {
            if prefix == 0xfe {
                let &[length, _, ..] = rest else {
                    return Err(InvalidDescriptor);
                };
                descriptor = rest
                    .get(2 + usize::from(length)..)
                    .ok_or(InvalidDescriptor)?;
                continue;
            }

            let size = match prefix & 3 {
                3 => 4,
                size => usize::from(size),
            };
            let (item, rest) = rest.split_at_checked(size).ok_or(InvalidDescriptor)?;
            descriptor = rest;
            let mut data = [0; 4];
            data[..size].copy_from_slice(item);
            let data = u32::from_le_bytes(data);
            let usage = if size == 4 {
                data
            } else {
                (u32::from(self.global.usage_page) << 16) | data
            };
            let item_type = (prefix >> 2) & 3;
            let tag = prefix >> 4;
            match (item_type, tag) {
                (1, 0) => {
                    self.global.usage_page = u16::try_from(data).map_err(|_| InvalidDescriptor)?
                }
                (1, 7) => self.global.report_size = data,
                (1, 8) => {
                    self.global.report_id = u8::try_from(data)
                        .ok()
                        .filter(|id| *id != 0)
                        .ok_or(InvalidDescriptor)?;
                    self.has_report_ids = true;
                }
                (1, 9) => self.global.report_count = data,
                (1, 10) => self
                    .global_stack
                    .push(self.global)
                    .map_err(|_| InvalidDescriptor)?,
                (1, 11) => self.global = self.global_stack.pop().ok_or(InvalidDescriptor)?,
                (2, 0) => {
                    let _ = self.local.usages.push(usage);
                }
                (2, 1) => self.local.usage_min = Some(usage),
                (2, 2) => self.local.push_range(usage)?,
                (0, _) => {
                    if self.local.usage_min.is_some() {
                        return Err(InvalidDescriptor);
                    }
                    match tag {
                        8 | 9 | 11 => {
                            if self.global.report_size == 0 || self.global.report_count == 0 {
                                return Err(InvalidDescriptor);
                            }
                            self.has_unnumbered_reports |= self.global.report_id == 0;
                            if tag == 9 {
                                self.parse_output(data as u8);
                            }
                        }
                        10 => self.begin_collection(data),
                        12 => self.end_collection()?,
                        _ => {}
                    }
                    self.local = LocalState::EMPTY;
                }
                _ => {}
            }
        }
        if self.collection_depth != 0
            || !self.global_stack.is_empty()
            || self.local.usage_min.is_some()
            || self.has_report_ids && self.has_unnumbered_reports
        {
            return Err(InvalidDescriptor);
        }
        Ok(())
    }

    fn parse_output(&mut self, flags: u8) {
        let report = &mut self.reports[usize::from(self.global.report_id)];
        let bit_offset = report.bit_len;
        if bit_offset == 0 {
            report.order = self.report_count as u8;
            self.report_count += 1;
        }

        // An oversized report only needs to remain distinguishable from a report that fits.
        report.bit_len = u32::from(bit_offset)
            .saturating_add(
                self.global
                    .report_size
                    .saturating_mul(self.global.report_count),
            )
            .min(u32::from(MAX_OUTPUT_BITS) + 1) as u8;

        if flags & (FIELD_FLAG_CONSTANT | FIELD_FLAG_VARIABLE) == FIELD_FLAG_VARIABLE
            && self.global.report_size == 1
            && self.keyboard_application_depth.is_some()
        {
            for (index, &usage) in self.local.usages.iter().enumerate() {
                if index as u32 >= self.global.report_count {
                    break;
                }
                let page = (usage >> 16) as u16;
                let id = usage as u16;
                if page == USAGE_PAGE_LED
                    && (LED_USAGE_NUM_LOCK..=LED_USAGE_SCROLL_LOCK).contains(&id)
                {
                    report.led_bits[usize::from(id - LED_USAGE_NUM_LOCK)]
                        .get_or_insert(bit_offset + index as u8);
                }
            }
        }
    }

    fn begin_collection(&mut self, collection_type: u32) {
        self.collection_depth += 1;
        if collection_type == 1
            && let Some(&usage) = self.local.usages.first()
            && (usage >> 16) as u16 == USAGE_PAGE_GENERIC_DESKTOP
            && matches!(usage as u16, 0x06 | 0x07)
        {
            self.keyboard_application_depth
                .get_or_insert(self.collection_depth);
        }
    }

    fn end_collection(&mut self) -> Result<(), KeyboardLedOutputError> {
        if self.keyboard_application_depth == Some(self.collection_depth) {
            self.keyboard_application_depth = None;
        }
        self.collection_depth = self
            .collection_depth
            .checked_sub(1)
            .ok_or(KeyboardLedOutputError::InvalidDescriptor)?;
        Ok(())
    }

    fn keyboard_led_report(&self) -> Result<KeyboardLedOutputReport, KeyboardLedOutputError> {
        let id_len = usize::from(self.has_report_ids);
        let byte_len =
            |report: &OutputReportState| usize::from(report.bit_len).div_ceil(8) + id_len;
        let (report_id, report) = self
            .reports
            .iter()
            .enumerate()
            .filter(|(_, report)| report.led_bits.iter().any(Option::is_some))
            .min_by_key(|(_, report)| {
                (
                    byte_len(report) > MAX_KEYBOARD_LED_OUTPUT_REPORT_LEN,
                    report.order,
                )
            })
            .ok_or(KeyboardLedOutputError::MissingLedUsages)?;

        let byte_len = byte_len(report);
        if byte_len > MAX_KEYBOARD_LED_OUTPUT_REPORT_LEN {
            return Err(KeyboardLedOutputError::ReportTooLong);
        }

        let [num_lock_bit, caps_lock_bit, scroll_lock_bit] = report
            .led_bits
            .map(|offset| offset.map(|offset| BitPos::from_bit_offset(usize::from(offset))));
        Ok(KeyboardLedOutputReport {
            report_id: self.has_report_ids.then_some(report_id as u8),
            byte_len,
            num_lock_bit,
            caps_lock_bit,
            scroll_lock_bit,
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct KeyboardLedOutputBytes {
    len: usize,
    report_id: Option<u8>,
    bytes: [u8; MAX_KEYBOARD_LED_OUTPUT_REPORT_LEN],
}

impl KeyboardLedOutputBytes {
    pub fn as_slice(&self) -> &[u8] {
        &self.bytes[..self.len]
    }

    pub fn control_set_report(&self) -> (u8, &[u8]) {
        match self.report_id {
            Some(report_id) => (report_id, &self.bytes[..self.len]),
            None => (0, &self.bytes[..self.len]),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BitPos {
    pub byte_index: usize,
    pub bit_index: u8,
}

impl BitPos {
    pub const fn new(byte_index: usize, bit_index: u8) -> Self {
        Self {
            byte_index,
            bit_index,
        }
    }

    pub const fn from_bit_offset(bit_offset: usize) -> Self {
        Self {
            byte_index: bit_offset / 8,
            bit_index: (bit_offset % 8) as u8,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_usage_list_with_large_report_count_stays_in_bounds() {
        let descriptor = [
            0x05, 1, 0x09, 6, 0xa1, 1, 0x05, 8, 0x09, 2, 0x75, 1, 0x95, 17, 0x91, 2, 0xc0,
        ];
        let layout = KeyboardLedOutputReport::from_report_descriptor(&descriptor).unwrap();
        assert_eq!(
            layout
                .build(KeyboardLedState::CAPS_LOCK)
                .unwrap()
                .as_slice(),
            &[1, 0, 0]
        );
    }

    #[test]
    fn malformed_descriptors_cannot_return_a_partial_led_layout() {
        let descriptor = [
            0x05, 1, 0x09, 6, 0xa1, 1, 0x05, 8, 0x19, 1, 0x29, 3, 0x75, 1, 0x95, 3, 0x91, 2, 0xc0,
        ];
        for tail in [
            &[0x75][..],
            &[0xfe, 2, 0xff, 0],
            &[0xb4],
            &[0xa4; MAX_GLOBAL_STACK_DEPTH + 1],
            &[0x85, 0],
        ] {
            let mut bytes = descriptor.to_vec();
            bytes.extend_from_slice(tail);
            assert!(
                KeyboardLedOutputReport::from_report_descriptor(&bytes).is_err(),
                "{tail:?}"
            );
        }
    }

    #[test]
    fn manual_led_layout_rejects_out_of_bounds_bit_positions() {
        for bit in [
            BitPos::new(1, 0),
            BitPos::new(0, 8),
            BitPos::new(usize::MAX, 0),
        ] {
            let report = KeyboardLedOutputReport {
                caps_lock_bit: Some(bit),
                ..KeyboardLedOutputReport::boot_keyboard()
            };
            assert!(report.build(KeyboardLedState::CAPS_LOCK).is_err());
        }
    }

    #[test]
    fn extended_led_usage_resolves_its_own_page() {
        let descriptor = [
            0x05, 1, 0x09, 6, 0xa1, 1, 0x0b, 2, 0, 8, 0, 0x75, 1, 0x95, 1, 0x91, 2, 0xc0,
        ];
        let layout = KeyboardLedOutputReport::from_report_descriptor(&descriptor).unwrap();
        assert_eq!(
            layout
                .build(KeyboardLedState::CAPS_LOCK)
                .unwrap()
                .as_slice(),
            &[1]
        );
    }

    #[test]
    fn output_offsets_are_independent_of_input_features_and_other_report_ids() {
        let mut descriptor = vec![0x05, 1, 0x09, 6, 0xa1, 1, 0x75, 1, 0x95, 1];
        for id in 1..=17 {
            descriptor.extend_from_slice(&[0x85, id, 0x91, 1]);
        }
        descriptor.extend_from_slice(&[
            0x85, 0xff, 0x91, 1, // One output padding bit.
            0xa4, 0x75, 32, 0x95, 50, 0xb1, 1, 0x81, 1, 0xb4, // Feature and Input.
            0x05, 8, 0x09, 2, 0x91, 2, 0xc0,
        ]);
        let layout = KeyboardLedOutputReport::from_report_descriptor(&descriptor).unwrap();
        let bytes = layout.build(KeyboardLedState::CAPS_LOCK).unwrap();
        assert_eq!(bytes.control_set_report(), (0xff, &[0xff, 2][..]));
    }

    #[test]
    fn huge_sizes_and_counts_cannot_wrap_back_into_a_short_led_report() {
        for global in [[0x77, 1, 0xff, 0xff, 0xff], [0x97, 1, 0xff, 0xff, 0xff]] {
            let mut descriptor = vec![0x05, 1, 0x09, 6, 0xa1, 1, 0x75, 1, 0x95, 1];
            descriptor.extend_from_slice(&global);
            descriptor
                .extend_from_slice(&[0x91, 1, 0x75, 1, 0x95, 1, 0x05, 8, 0x09, 2, 0x91, 2, 0xc0]);
            assert_eq!(
                KeyboardLedOutputReport::from_report_descriptor(&descriptor),
                Err(KeyboardLedOutputError::ReportTooLong)
            );
        }
    }

    #[test]
    fn rejects_zero_dimensions_and_mixed_numbered_main_items() {
        let base = [
            0x05, 1, 0x09, 6, 0xa1, 1, 0x75, 1, 0x95, 1, 0x05, 8, 0x09, 2,
        ];
        for tail in [
            &[0x75, 0, 0x91, 2, 0xc0][..],
            &[0x95, 0, 0x91, 2, 0xc0],
            &[0x91, 2, 0x85, 7, 0xb1, 1, 0xc0],
            &[0x86, 1, 1, 0x91, 2, 0xc0],
        ] {
            let mut descriptor = base.to_vec();
            descriptor.extend_from_slice(tail);
            assert_eq!(
                KeyboardLedOutputReport::from_report_descriptor(&descriptor),
                Err(KeyboardLedOutputError::InvalidDescriptor)
            );
        }
    }

    #[test]
    fn a_supported_led_report_remains_usable_after_an_oversized_one() {
        let descriptor = [
            0x05, 1, 0x09, 6, 0xa1, 1, 0x85, 4, 0x05, 8, 0x09, 2, 0x75, 1, 0x95, 1, 0x91, 2, 0x75,
            8, 0x95, 8, 0x91, 1, 0x85, 5, 0x09, 2, 0x75, 1, 0x95, 1, 0x91, 2, 0xc0,
        ];
        let report = KeyboardLedOutputReport::from_report_descriptor(&descriptor).unwrap();
        assert_eq!(
            report
                .build(KeyboardLedState::CAPS_LOCK)
                .unwrap()
                .control_set_report(),
            (5, &[5, 1][..])
        );
    }

    #[test]
    fn boot_keyboard_led_output_uses_expected_byte_layout() {
        let report = KeyboardLedOutputReport::boot_keyboard();

        let bytes = report
            .build(KeyboardLedState::NUM_LOCK | KeyboardLedState::SCROLL_LOCK)
            .unwrap();

        assert_eq!(bytes.as_slice(), &[0b0000_0101]);
    }

    #[test]
    fn descriptor_led_output_uses_declared_bit_positions() {
        let descriptor = [
            0x05, 0x01, 0x09, 0x06, 0xa1, 0x01, // Keyboard application.
            0x75, 0x01, 0x95, 0x01, 0x91, 0x01, // One constant output bit.
            0x05, 0x08, 0x19, 0x01, 0x29, 0x03, 0x95, 0x03, 0x91, 0x02, 0xc0,
        ];

        let report = KeyboardLedOutputReport::from_report_descriptor(&descriptor).unwrap();
        let bytes = report.build(KeyboardLedState::CAPS_LOCK).unwrap();

        assert_eq!(
            report,
            KeyboardLedOutputReport {
                report_id: None,
                byte_len: 1,
                num_lock_bit: Some(BitPos::new(0, 1)),
                caps_lock_bit: Some(BitPos::new(0, 2)),
                scroll_lock_bit: Some(BitPos::new(0, 3)),
            }
        );
        assert_eq!(bytes.as_slice(), &[0b0000_0100]);
    }

    #[test]
    fn descriptor_led_output_with_report_id_prefixes_report_id_byte() {
        let descriptor = [
            0x05, 0x01, 0x09, 0x06, 0xa1, 0x01, // Keyboard application.
            0x85, 0x04, 0x05, 0x08, 0x19, 0x01, 0x29, 0x03, 0x75, 0x01, 0x95, 0x03, 0x91, 0x02,
            0xc0,
        ];

        let report = KeyboardLedOutputReport::from_report_descriptor(&descriptor).unwrap();
        let bytes = report
            .build(KeyboardLedState::NUM_LOCK | KeyboardLedState::CAPS_LOCK)
            .unwrap();

        assert_eq!(bytes.as_slice(), &[4, 0b0000_0011]);
        assert_eq!(bytes.control_set_report().0, 4);
        assert_eq!(bytes.control_set_report().1, &[4, 0b0000_0011]);
    }

    #[test]
    fn boot_keyboard_control_set_report_uses_report_id_zero() {
        let bytes = KeyboardLedOutputReport::boot_keyboard()
            .build(KeyboardLedState::CAPS_LOCK)
            .unwrap();

        assert_eq!(bytes.control_set_report().0, 0);
        assert_eq!(bytes.control_set_report().1, &[0b0000_0010]);
    }

    #[test]
    fn descriptor_without_standard_led_usages_is_rejected() {
        assert_eq!(
            KeyboardLedOutputReport::from_report_descriptor(&[]),
            Err(KeyboardLedOutputError::MissingLedUsages)
        );
    }

    #[test]
    fn input_led_usages_are_not_treated_as_keyboard_led_output() {
        let descriptor = [
            0x05, 0x08, // Usage Page (LED)
            0x19, 0x01, // Usage Minimum (Num Lock)
            0x29, 0x03, // Usage Maximum (Scroll Lock)
            0x15, 0x00, // Logical Minimum (0)
            0x25, 0x01, // Logical Maximum (1)
            0x75, 0x01, // Report Size (1)
            0x95, 0x03, // Report Count (3)
            0x81, 0x02, // Input (Data, Variable, Absolute)
        ];

        assert_eq!(
            KeyboardLedOutputReport::from_report_descriptor(&descriptor),
            Err(KeyboardLedOutputError::MissingLedUsages)
        );
    }

    #[test]
    fn mouse_application_led_output_is_not_treated_as_keyboard_lock_leds() {
        let descriptor = [
            0x05, 0x01, // Usage Page (Generic Desktop)
            0x09, 0x02, // Usage (Mouse)
            0xa1, 0x01, // Collection (Application)
            0x85, 0x04, // Report ID (4)
            0x05, 0x08, // Usage Page (LED)
            0x19, 0x01, // Usage Minimum (Num Lock)
            0x29, 0x03, // Usage Maximum (Scroll Lock)
            0x75, 0x01, // Report Size (1)
            0x95, 0x03, // Report Count (3)
            0x91, 0x02, // Output (Data, Variable, Absolute)
            0xc0, // End Collection
        ];

        assert_eq!(
            KeyboardLedOutputReport::from_report_descriptor(&descriptor),
            Err(KeyboardLedOutputError::MissingLedUsages)
        );
    }

    #[test]
    fn output_parser_preserves_report_id_and_full_output_report_length() {
        let descriptor = [
            0x05, 0x01, // Usage Page (Generic Desktop)
            0x09, 0x06, // Usage (Keyboard)
            0xa1, 0x01, // Collection (Application)
            0x85, 0x04, // Report ID (4)
            0x05, 0x08, // Usage Page (LED)
            0x19, 0x01, // Usage Minimum (Num Lock)
            0x29, 0x03, // Usage Maximum (Scroll Lock)
            0x15, 0x00, // Logical Minimum (0)
            0x25, 0x01, // Logical Maximum (1)
            0x75, 0x01, // Report Size (1)
            0x95, 0x03, // Report Count (3)
            0x91, 0x02, // Output (Data, Variable, Absolute)
            0x75, 0x01, // Report Size (1)
            0x95, 0x05, // Report Count (5)
            0x91, 0x01, // Output (Constant)
            0xc0, // End Collection
        ];

        let report = KeyboardLedOutputReport::from_report_descriptor(&descriptor).unwrap();

        assert_eq!(
            report,
            KeyboardLedOutputReport {
                report_id: Some(4),
                byte_len: 2,
                num_lock_bit: Some(BitPos::new(0, 0)),
                caps_lock_bit: Some(BitPos::new(0, 1)),
                scroll_lock_bit: Some(BitPos::new(0, 2)),
            }
        );
        assert_eq!(
            report
                .build(KeyboardLedState::CAPS_LOCK)
                .unwrap()
                .as_slice(),
            &[4, 0b0000_0010]
        );
    }
}
