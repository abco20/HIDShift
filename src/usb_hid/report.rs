//! Input report layout, framing and domain classification.

mod decode;
mod field;
mod motion;

pub(super) use decode::decode_report_with_domains;
pub use decode::{HidReportEvent, HidReportEvents, decode_report};
pub use field::ReportField;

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

        field.normalize_keyboard_bitmap();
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

    fn data_fields(&self, report_id: u8) -> impl Iterator<Item = ReportField> + '_ {
        self.fields()
            .filter(move |field| field.report_id == report_id && !field.is_constant())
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
            USAGE_PAGE_GENERIC_DESKTOP if field.axes().next().is_some() => {
                self.mouse = true;
            }
            USAGE_PAGE_CONSUMER => {
                let pan = field.axes().next().is_some();
                self.mouse |= pan;
                self.consumer |= !pan || field.count > 1 && field.usage_min != field.usage_max;
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests;
