use std::collections::{BTreeMap, BTreeSet};

use embassy_usb_host::class::hid::ReportDescriptor as EmbassyReportDescriptor;
use hidreport::{Field, Report, ReportDescriptor};
use hidshift::usb_hid::frame::decode_standard_input_frame;
use hidshift::usb_hid::host_interface::{find_hid_interfaces, select_hid_reader_slot};
use hidshift::usb_hid::host_runtime::UsbHidInterfaceRuntimeSession;
use hidshift::usb_hid::output::{KeyboardLedOutputError, KeyboardLedOutputReport};
use hidshift::usb_hid::report::{HidReportDescriptor, HidReportError};
use hidshift::{
    ids::{DeviceId, InterfaceId},
    input::{ConsumerUsage, KeyUsage, ModifierState, MouseButtons},
    key_mapping::{DestinationMappingSettings, KeyRemap, transform_for_destination},
    settings::InputSettings,
};

#[path = "../firmware/src/platform/usb_host/report_descriptor.rs"]
mod report_descriptor;

// Keep fixture coverage aligned with the fixed capacities used by production firmware.
const EMBASSY_FIELDS_MAX: usize = 48;
const CORE_FIELDS_MAX: usize = 48;

struct PublicFixture {
    name: &'static str,
    bytes: &'static [u8],
}

const FIXTURES: &[PublicFixture] = &[
    PublicFixture {
        name: "0003-045E-00DB.0003.hid.bin",
        bytes: include_bytes!(
            "../third_party/hidreport-fixtures/tests/data/0003-045E-00DB.0003.hid.bin"
        ),
    },
    PublicFixture {
        name: "0003-045E-00DB.0004.hid.bin",
        bytes: include_bytes!(
            "../third_party/hidreport-fixtures/tests/data/0003-045E-00DB.0004.hid.bin"
        ),
    },
    PublicFixture {
        name: "0003-045E-0024.0004.hid.bin",
        bytes: include_bytes!(
            "../third_party/hidreport-fixtures/tests/data/0003-045E-0024.0004.hid.bin"
        ),
    },
    PublicFixture {
        name: "0003-045E-0745.0002.hid.bin",
        bytes: include_bytes!(
            "../third_party/hidreport-fixtures/tests/data/0003-045E-0745.0002.hid.bin"
        ),
    },
    PublicFixture {
        name: "0003-045E-07A9.000E.hid.bin",
        bytes: include_bytes!(
            "../third_party/hidreport-fixtures/tests/data/0003-045E-07A9.000E.hid.bin"
        ),
    },
    PublicFixture {
        name: "libinput-issue510-0005-057E-0306-0.rdesc",
        bytes: include_bytes!(
            "../third_party/hidreport-fixtures/tests/data/libinput-issue510-0005-057E-0306-0.rdesc"
        ),
    },
];

#[derive(Debug, Default, Eq, PartialEq)]
struct DescriptorSummary {
    input_report_lens: BTreeMap<u8, usize>,
    output_report_lens: BTreeMap<u8, usize>,
    supported_report_ids: BTreeSet<u8>,
    keyboard: bool,
    mouse: bool,
    consumer: bool,
    led_output: bool,
    wheel: bool,
    pan: bool,
}

impl DescriptorSummary {
    fn has_supported_domain(&self) -> bool {
        self.keyboard || self.mouse || self.consumer
    }
}

#[test]
fn lightspeed_style_receiver_keeps_standard_input_alongside_realforce_and_hidpp() {
    // Receiver-style split: boot mouse, boot keyboard with extra report IDs,
    // and a vendor endpoint for HID++ short and long reports.
    let mouse = [
        0x05, 1, 0x09, 2, 0xa1, 1, 0x05, 9, 0x19, 1, 0x29, 8, 0x15, 0, 0x25, 1, 0x75, 1, 0x95, 8,
        0x81, 2, 0x05, 1, 0x09, 0x30, 0x09, 0x31, 0x15, 0x81, 0x25, 0x7f, 0x75, 8, 0x95, 2, 0x81,
        6, 0xc0,
    ];
    let mut keyboard = vec![
        0x05, 1, 0x09, 6, 0xa1, 1, 0x85, 1, 0x05, 7, 0x19, 0xe0, 0x29, 0xe7, 0x15, 0, 0x25, 1,
        0x75, 1, 0x95, 8, 0x81, 2, // Modifiers
        0x75, 8, 0x95, 1, 0x81, 1, // Reserved byte
        0x19, 0, 0x29, 0x65, 0x25, 0x65, 0x95, 6, 0x81, 0, // Boot key array
        0x05, 8, 0x19, 1, 0x29, 5, 0x25, 1, 0x75, 1, 0x95, 5, 0x91, 2, 0x95, 3, 0x91, 1,
        0xc0, // LED output and padding
        0x05, 0x0c, 0x09, 1, 0xa1, 1, 0x85, 3, 0x95, 1,
    ];
    for _ in 0..40 {
        keyboard.extend([0x81, 1]); // Five bytes of Consumer report padding
    }
    keyboard.extend([
        0x75, 8, 0x25, 3, 0x09, 0, 0x09, 0xcd, 0x19, 0xe9, 0x29, 0xea, 0x81, 0x40, 0x81, 1,
        0xc0, // Trailing byte of padding
        0x05, 1, 0x09, 0x80, 0xa1, 1, 0x85, 4, 0x15, 1, 0x25, 3, 0x09, 0x81, 0x09, 0x82, 0x09,
        0x85, 0x81, 0x40, 0xc0, // Sparse System Array
    ]);
    let hidpp = [
        0x06, 0, 0xff, 0x09, 1, 0xa1, 1, 0x85, 0x10, 0x75, 8, 0x95, 6, 0x81, 0, 0x91, 0, 0xc0,
        0x09, 2, 0xa1, 1, 0x85, 0x11, 0x95, 19, 0x81, 0, 0x91, 0, 0xb1, 0, 0xc0,
    ];
    let descriptors = [&mouse[..], &keyboard[..], &hidpp[..]];
    let mut config = vec![9, 2, 84, 0, 3, 1, 0, 0x80, 50];
    for (index, (bytes, subclass, protocol)) in [
        (&mouse[..], 1, 2),
        (&keyboard[..], 1, 1),
        (&hidpp[..], 0, 0),
    ]
    .into_iter()
    .enumerate()
    {
        let index = index as u8;
        let [length_low, length_high] = (bytes.len() as u16).to_le_bytes();
        config.extend([9, 4, index, 0, 1, 3, subclass, protocol, 0]);
        config.extend([9, 0x21, 0x11, 1, 0, 1, 0x22, length_low, length_high]);
        config.extend([7, 5, 0x81 + index, 3, 32, 0, 1]);
    }
    let interfaces = find_hid_interfaces::<8>(&config).unwrap();
    assert_eq!(interfaces.len(), 3);
    let mut slots = [Some(true), Some(true), None, None, None]; // REALFORCE's two readers
    let mut sessions = Vec::new();
    for (index, (interface, bytes)) in interfaces.iter().zip(descriptors).enumerate() {
        assert_eq!(usize::from(interface.report_descriptor_len), bytes.len());
        let parsed = EmbassyReportDescriptor::<32>::try_parse(bytes).unwrap();
        let descriptor = to_core_descriptor::<32, CORE_FIELDS_MAX>(&parsed);
        let id = InterfaceId(index as u8);
        let source = hidshift::usb_hid::source::UsbHidInterfaceSnapshot::new(
            DeviceId(2),
            id,
            interface.interface_number,
            0,
            interface.interface_subclass,
            interface.interface_protocol,
            bytes,
        )
        .unwrap();
        let session = UsbHidInterfaceRuntimeSession::<CORE_FIELDS_MAX, 32>::from_source_snapshot(
            source,
            descriptor,
            interface.boot_keyboard_led_fallback_allowed(),
        );
        assert_eq!(session.source_snapshot().report_descriptor(), bytes);
        let standard = session.device_kind_flags() != 0;
        let slot = select_hid_reader_slot(slots, standard).unwrap();
        slots[slot] = Some(standard);
        sessions.push(session);
    }
    assert_eq!(
        slots,
        [Some(true), Some(true), Some(true), Some(true), Some(false)]
    );
    assert_eq!(
        sessions
            .iter()
            .map(|session| session.device_kind_flags())
            .collect::<Vec<_>>(),
        [4, 10, 0]
    );

    let input_frame = |index: usize, packet: &[u8]| {
        let session = &sessions[index];
        session
            .input_frame(session.capture_input_report(packet).unwrap())
            .unwrap()
    };
    let mouse = input_frame(0, &[0x18, 5, 0xfe]).mouse.unwrap();
    assert_eq!(mouse.buttons.bits(), 0x18);
    assert_eq!((mouse.movement.x, mouse.movement.y), (5, -2));
    assert_eq!(
        input_frame(0, &[0; 3]).mouse.unwrap().buttons,
        MouseButtons::empty()
    );

    let keyboard = &sessions[1];
    assert_eq!(keyboard.led_output().unwrap().report_id, Some(1));
    // Keyboard-mapped extra buttons can use extended usages beyond the boot maximum.
    assert_eq!(
        input_frame(1, &[1, 0, 0, 0x68, 0x69, 0, 0, 0, 0])
            .keyboard
            .unwrap()
            .keys_down(),
        &[KeyUsage(0x68), KeyUsage(0x69)]
    );
    assert!(
        input_frame(1, &[1, 0, 0, 0, 0, 0, 0, 0, 0])
            .keyboard
            .unwrap()
            .keys_down()
            .is_empty()
    );
    for (selector, usage) in [
        (0, None),
        (1, Some(0xcd)),
        (2, Some(0xe9)),
        (3, Some(0xea)),
        (4, None),
    ] {
        let frame = input_frame(1, &[3, 0, 0, 0, 0, 0, selector, 0]);
        assert_eq!(frame.consumer.unwrap().active, usage.map(ConsumerUsage));
        assert!(frame.keyboard.is_none());
    }
    let system = input_frame(1, &[4, 3]);
    assert!(system.consumer.is_none() && system.keyboard.is_none() && system.mouse.is_none());
    assert_eq!(
        keyboard.descriptor().report_id_for(&[3, 0, 0, 0, 0, 0, 1]),
        Err(HidReportError::TruncatedReport)
    );
    assert_eq!(
        keyboard.descriptor().report_id_for(&[0x10]),
        Err(HidReportError::UnknownReportId)
    );
    assert!(input_frame(2, &[0x10, 1, 2, 3, 4, 5, 6]).keyboard.is_none());
}

#[test]
fn realforce_nkro_descriptor_decodes_f14_and_supports_modifier_remaps() {
    // Captured from USB interface 1 on a REALFORCE 91 JP (0853:0151).
    let bytes = [
        0x05, 0x01, 0x05, 0x0c, 0x09, 0x01, 0xa1, 0x01, 0x85, 0x01, 0x15, 0x00, 0x25, 0x01, 0x75,
        0x01, 0x95, 0x07, 0x09, 0xcd, 0x09, 0xb7, 0x09, 0xb6, 0x09, 0xb5, 0x09, 0xe2, 0x09, 0xea,
        0x09, 0xe9, 0x81, 0x02, 0x95, 0x01, 0x75, 0x01, 0x81, 0x01, 0xc0, 0x05, 0x01, 0x09, 0x06,
        0xa1, 0x01, 0x85, 0x02, 0x05, 0x07, 0x95, 0x01, 0x75, 0x08, 0x81, 0x03, 0x95, 0xe8, 0x75,
        0x01, 0x15, 0x00, 0x25, 0x01, 0x05, 0x07, 0x19, 0x00, 0x29, 0xe7, 0x81, 0x00, 0xc0, 0x05,
        0x01, 0x05, 0x0c, 0x09, 0x01, 0xa1, 0x01, 0x85, 0x03, 0x15, 0x00, 0x25, 0x01, 0x95, 0x06,
        0x75, 0x01, 0x0a, 0x23, 0x02, 0x0a, 0x8a, 0x01, 0x0a, 0x92, 0x01, 0x0a, 0x83, 0x01, 0x0a,
        0x94, 0x01, 0x0a, 0x2a, 0x02, 0x81, 0x02, 0x95, 0x02, 0x75, 0x01, 0x81, 0x01, 0xc0,
    ];
    let descriptor =
        report_descriptor::parse_core_descriptor::<EMBASSY_FIELDS_MAX, CORE_FIELDS_MAX>(&bytes)
            .unwrap();

    let mut report = [0; 31];
    report[0] = 2;
    for usage in [0x04, 0x39, 0x69, 0xe7] {
        report[2 + usage / 8] |= 1 << (usage % 8);
    }
    let mut frame = decode_standard_input_frame::<CORE_FIELDS_MAX, 8>(
        DeviceId(2),
        InterfaceId(2),
        &descriptor,
        &report,
    )
    .unwrap();
    let keyboard = frame.keyboard.unwrap();
    assert_eq!(
        keyboard.keys_down(),
        &[KeyUsage(0x04), KeyUsage(0x39), KeyUsage(0x69)]
    );
    assert_eq!(keyboard.modifiers, ModifierState::RIGHT_GUI);

    let mut source = InputSettings::DEFAULT;
    source.key_corrections[0] = KeyRemap {
        from: KeyUsage(0x39),
        to: KeyUsage(0xe0),
    };
    transform_for_destination(&source, &DestinationMappingSettings::DEFAULT, &mut frame);
    let keyboard = frame.keyboard.unwrap();
    assert_eq!(keyboard.keys_down(), &[KeyUsage(0x04), KeyUsage(0x69)]);
    assert_eq!(
        keyboard.modifiers,
        ModifierState::LEFT_CTRL | ModifierState::RIGHT_GUI
    );

    report[2..].fill(0);
    let keyboard = decode_standard_input_frame::<CORE_FIELDS_MAX, 8>(
        DeviceId(2),
        InterfaceId(2),
        &descriptor,
        &report,
    )
    .unwrap()
    .keyboard
    .unwrap();
    assert!(keyboard.keys_down().is_empty());
    assert!(keyboard.modifiers.is_empty());
}

#[test]
fn numbered_keyboard_descriptor_decodes_bitmap_and_6kro_array() {
    #[rustfmt::skip]
    let bytes = [
        0x05, 0x01, 0x09, 0x06, 0xa1, 0x01, // Keyboard application
        0x05, 0x07,                         // Keyboard usage page
        0x85, 0x05,                         // Report ID 5: one bit per usage 0x30..=0x37
        0x19, 0x30, 0x29, 0x37, 0x15, 0x00, 0x25, 0x01,
        0x75, 0x01, 0x95, 0x08, 0x81, 0x00, // Input (Data, Array)
        0x85, 0x06,                         // Report ID 6: six 8-bit usage values
        0x19, 0x00, 0x29, 0x65, 0x15, 0x00, 0x25, 0x65,
        0x75, 0x08, 0x95, 0x06, 0x81, 0x00, // Input (Data, Array)
        0xc0,
    ];
    let embassy = EmbassyReportDescriptor::<EMBASSY_FIELDS_MAX>::parse(&bytes);
    let descriptor = to_core_descriptor::<EMBASSY_FIELDS_MAX, CORE_FIELDS_MAX>(&embassy);
    assert!(
        descriptor
            .fields()
            .find(|field| field.report_id == 5)
            .unwrap()
            .is_variable()
    );
    assert!(
        !descriptor
            .fields()
            .find(|field| field.report_id == 6)
            .unwrap()
            .is_variable()
    );

    for (report, expected_keys) in [
        (
            &[5, 0b1000_0101][..],
            [KeyUsage(0x30), KeyUsage(0x32), KeyUsage(0x37)],
        ),
        (
            &[6, 0x04, 0x05, 0x06, 0, 0, 0][..],
            [KeyUsage(0x04), KeyUsage(0x05), KeyUsage(0x06)],
        ),
    ] {
        let keyboard = decode_standard_input_frame::<CORE_FIELDS_MAX, 8>(
            DeviceId(2),
            InterfaceId(2),
            &descriptor,
            report,
        )
        .unwrap()
        .keyboard
        .unwrap();
        assert_eq!(keyboard.keys_down(), &expected_keys);
    }
}

#[test]
fn public_hid_fixtures_do_not_panic() {
    for fixture in FIXTURES {
        let _ = ReportDescriptor::try_from(fixture.bytes).unwrap_or_else(|error| {
            panic!("hidreport parse failed for {}: {:?}", fixture.name, error)
        });
        let embassy = EmbassyReportDescriptor::<EMBASSY_FIELDS_MAX>::parse(fixture.bytes);
        let _ = to_core_descriptor::<EMBASSY_FIELDS_MAX, CORE_FIELDS_MAX>(&embassy);
    }
}

#[test]
fn unsupported_public_fixtures_are_safely_ignored() {
    for fixture in FIXTURES {
        let oracle = summary_from_hidreport(fixture.name, fixture.bytes);
        if oracle.has_supported_domain() {
            continue;
        }

        let embassy = EmbassyReportDescriptor::<EMBASSY_FIELDS_MAX>::parse(fixture.bytes);
        let core = summary_from_core_descriptor(
            &to_core_descriptor::<EMBASSY_FIELDS_MAX, CORE_FIELDS_MAX>(&embassy),
            fixture.bytes,
        );

        assert!(
            !core.has_supported_domain(),
            "unsupported fixture {} should remain ignored, got {:?}",
            fixture.name,
            core
        );
    }
}

#[test]
fn usb_descriptor_capabilities_match_hidreport_for_supported_fixtures() {
    for fixture in FIXTURES {
        let oracle = summary_from_hidreport(fixture.name, fixture.bytes);
        if !oracle.has_supported_domain() {
            continue;
        }

        let embassy = EmbassyReportDescriptor::<EMBASSY_FIELDS_MAX>::parse(fixture.bytes);
        let core = summary_from_core_descriptor(
            &to_core_descriptor::<EMBASSY_FIELDS_MAX, CORE_FIELDS_MAX>(&embassy),
            fixture.bytes,
        );

        assert_eq!(
            core.keyboard, oracle.keyboard,
            "keyboard mismatch for {}",
            fixture.name
        );
        assert_eq!(
            core.mouse, oracle.mouse,
            "mouse mismatch for {}",
            fixture.name
        );
        assert_eq!(
            core.consumer, oracle.consumer,
            "consumer mismatch for {}",
            fixture.name
        );
        assert_eq!(
            core.wheel, oracle.wheel,
            "wheel mismatch for {}",
            fixture.name
        );
        assert_eq!(core.pan, oracle.pan, "pan mismatch for {}", fixture.name);
        assert_eq!(
            core.supported_report_ids, oracle.supported_report_ids,
            "report ids mismatch for {}",
            fixture.name
        );
        assert_eq!(
            core.input_report_lens, oracle.input_report_lens,
            "input report lengths mismatch for {}",
            fixture.name
        );
        assert_eq!(
            core.led_output, oracle.led_output,
            "LED output mismatch for {}",
            fixture.name
        );
        assert_eq!(
            core.output_report_lens, oracle.output_report_lens,
            "output report lengths mismatch for {}",
            fixture.name
        );
    }
}

fn summary_from_hidreport(name: &str, bytes: &[u8]) -> DescriptorSummary {
    let descriptor = ReportDescriptor::try_from(bytes)
        .unwrap_or_else(|error| panic!("hidreport parse failed for {}: {:?}", name, error));
    let mut summary = DescriptorSummary::default();

    for report in descriptor.input_reports() {
        let report_id = report.report_id().map(u8::from).unwrap_or(0);
        let mut report_supported = false;
        for field in report.fields() {
            match field {
                Field::Variable(field) => {
                    let page = u16::from(field.usage.usage_page);
                    let usage = u16::from(field.usage.usage_id);
                    if page == 0x07 {
                        summary.keyboard = true;
                        report_supported = true;
                    }
                    if page == 0x09 {
                        summary.mouse = true;
                        report_supported = true;
                    }
                    if page == 0x01 && (usage == 0x30 || usage == 0x31 || usage == 0x38) {
                        summary.mouse = true;
                        summary.wheel |= usage == 0x38;
                        report_supported = true;
                    }
                    if page == 0x0c {
                        if usage == 0x0238 {
                            summary.mouse = true;
                            summary.pan = true;
                        } else {
                            summary.consumer = true;
                        }
                        report_supported = true;
                    }
                }
                Field::Array(field) => {
                    if let Some(range) = field.usage_range() {
                        let page = u16::from(range.minimum().usage_page());
                        if page == 0x07 {
                            summary.keyboard = true;
                            report_supported = true;
                        }
                        if page == 0x0c {
                            summary.consumer = true;
                            report_supported = true;
                        }
                    }
                }
                Field::Constant(_) => {}
            }
        }

        if report_supported {
            summary.supported_report_ids.insert(report_id);
            summary
                .input_report_lens
                .insert(report_id, report.size_in_bytes());
        }
    }

    for report in descriptor.output_reports() {
        let report_id = report.report_id().map(u8::from).unwrap_or(0);
        let mut has_led = false;
        for field in report.fields() {
            if let Field::Variable(field) = field
                && u16::from(field.usage.usage_page) == 0x08
            {
                summary.led_output = true;
                has_led = true;
            }
        }
        if has_led {
            summary
                .output_report_lens
                .insert(report_id, report.size_in_bytes());
        }
    }

    summary
}

fn summary_from_core_descriptor<const N: usize>(
    descriptor: &HidReportDescriptor<N>,
    report_descriptor: &[u8],
) -> DescriptorSummary {
    let mut summary = DescriptorSummary::default();
    let report_ids = descriptor
        .fields()
        .map(|field| field.report_id)
        .collect::<BTreeSet<_>>();

    for report_id in report_ids {
        let domains = descriptor.report_domains(report_id);
        let mut supported = false;
        if domains.keyboard {
            summary.keyboard = true;
            supported = true;
        }
        if domains.mouse {
            summary.mouse = true;
            supported = true;
        }
        if domains.consumer {
            summary.consumer = true;
            supported = true;
        }
        for field in descriptor
            .fields()
            .filter(|field| field.report_id == report_id)
        {
            if field.usage_page == 0x01 && field.usage_min <= 0x38 && 0x38 <= field.usage_max {
                summary.wheel = true;
            }
            if field.usage_page == 0x0c
                && field.flags & 0x02 != 0
                && field.usage_min == 0x0238
                && field.usage_max == 0x0238
                && field.count == 1
            {
                summary.pan = true;
                summary.mouse = true;
                supported = true;
            }
        }
        if supported {
            summary.supported_report_ids.insert(report_id);
            summary.input_report_lens.insert(
                report_id,
                report_len_for_core_descriptor(descriptor, report_id),
            );
        }
    }

    match KeyboardLedOutputReport::from_report_descriptor(report_descriptor) {
        Ok(report) => {
            summary.led_output = true;
            summary
                .output_report_lens
                .insert(report.report_id.unwrap_or(0), report.byte_len);
        }
        Err(KeyboardLedOutputError::MissingLedUsages) => {}
        Err(error) => panic!("unexpected led output parse error: {:?}", error),
    }

    summary
}

fn report_len_for_core_descriptor<const N: usize>(
    descriptor: &HidReportDescriptor<N>,
    report_id: u8,
) -> usize {
    let payload_len = descriptor.input_report_bits(report_id).unwrap().div_ceil(8) as usize;
    if descriptor.has_report_ids {
        1 + payload_len
    } else {
        payload_len
    }
}

fn to_core_descriptor<const SRC: usize, const DST: usize>(
    descriptor: &EmbassyReportDescriptor<SRC>,
) -> HidReportDescriptor<DST> {
    report_descriptor::to_core_descriptor(descriptor).unwrap()
}
