use super::*;
use crate::input::{MouseButton, MouseMovement};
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

#[test]
fn motion_uses_first_matching_axis_and_rewrites_only_the_first_relative_one() {
    let mut descriptor = HidReportDescriptor::<6>::new(true);
    let relative = FIELD_FLAG_VARIABLE | FIELD_FLAG_RELATIVE;
    for (offset, page, usage, flags) in [
        (0, USAGE_PAGE_CONSUMER, USAGE_AC_PAN, relative),
        (8, USAGE_PAGE_GENERIC_DESKTOP, USAGE_WHEEL, relative),
        (16, USAGE_PAGE_GENERIC_DESKTOP, USAGE_Y, relative),
        (24, USAGE_PAGE_GENERIC_DESKTOP, USAGE_X, FIELD_FLAG_VARIABLE),
        (32, USAGE_PAGE_GENERIC_DESKTOP, USAGE_X, relative),
        (40, USAGE_PAGE_GENERIC_DESKTOP, USAGE_X, relative),
    ] {
        descriptor
            .push(ReportField {
                report_id: 5,
                usage_page: page,
                usage_min: usage,
                usage_max: usage,
                array_usage_index: None,
                bit_offset: offset,
                bit_size: 8,
                count: 1,
                flags,
                logical_min: -127,
                logical_max: 127,
            })
            .unwrap();
    }
    let mut events = HidReportEvents::<4>::new();
    let bytes = [5, 4, 3, 2, 1, 9, 10];
    decode_report(&descriptor, &bytes, &mut events).unwrap();
    assert_eq!(
        events.iter().collect::<Vec<_>>(),
        [
            HidReportEvent::MouseX(1),
            HidReportEvent::MouseY(2),
            HidReportEvent::MouseWheel(3),
            HidReportEvent::MousePan(4),
        ]
    );
    decode_report(&descriptor, &[5, 0, 0, 0, 0, 9, 10], &mut events).unwrap();
    assert!(events.is_empty());

    let mut out = [0; 7];
    descriptor
        .rewrite_relative_motion(
            &bytes,
            MouseMovement {
                x: 250,
                y: -2,
                wheel: 5,
                pan: 6,
            },
            &mut out,
        )
        .unwrap();
    assert_eq!(out, [5, 6, 5, 254, 1, 127, 10]);
}

#[test]
fn late_axis_error_never_partially_rewrites_the_report() {
    let mut descriptor = HidReportDescriptor::<2>::new(false);
    for (usage, offset, max) in [(USAGE_X, 0, 127), (USAGE_Y, 8, -128)] {
        descriptor
            .push(ReportField {
                report_id: 0,
                usage_page: USAGE_PAGE_GENERIC_DESKTOP,
                usage_min: usage,
                usage_max: usage,
                array_usage_index: None,
                bit_offset: offset,
                bit_size: 8,
                count: 1,
                flags: FIELD_FLAG_VARIABLE | FIELD_FLAG_RELATIVE,
                logical_min: -127,
                logical_max: max,
            })
            .unwrap();
    }
    let mut out = [0xaa; 2];
    assert_eq!(
        descriptor.rewrite_relative_motion(&[1, 2], MouseMovement::neutral(), &mut out),
        Err(HidReportError::InvalidField)
    );
    assert_eq!(out, [0xaa; 2]);
}
