use embassy_usb_host::class::hid::ReportDescriptor;
use hidshift::usb_hid::report::{HidReportDescriptor, HidReportError, ReportField};

#[inline(never)]
pub(super) fn parse_core_descriptor<const SRC: usize, const DST: usize>(
    bytes: &[u8],
) -> Result<HidReportDescriptor<DST>, HidReportError> {
    let parsed = ReportDescriptor::<SRC>::parse(bytes);
    to_core_descriptor(&parsed)
}

pub(super) fn to_core_descriptor<const SRC: usize, const DST: usize>(
    descriptor: &ReportDescriptor<SRC>,
) -> Result<HidReportDescriptor<DST>, HidReportError> {
    let mut result = HidReportDescriptor::new(descriptor.has_report_ids);
    for field in descriptor.fields() {
        result.push_with_report_bits(
            ReportField {
                report_id: field.report_id,
                usage_page: field.usage_page,
                usage_min: field.usage_min,
                usage_max: field.usage_max,
                array_usage_index: field.array_usage_index,
                bit_offset: field.bit_offset,
                bit_size: field.bit_size,
                count: field.count,
                flags: field.flags,
                logical_min: field.logical_min,
                logical_max: field.logical_max,
            },
            descriptor.input_report_bits(field.report_id).unwrap_or(0),
        )?;
    }
    Ok(result)
}
