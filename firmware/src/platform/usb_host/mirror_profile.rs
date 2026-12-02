use super::{
    ActiveUsbInterfaceSlot, FirmwareBusHandle, MAX_ACTIVE_USB_INTERFACES,
    USB_CONTROL_REQUEST_TIMEOUT_MS,
};
use crate::platform::mirror_uart::{
    DeviceCommandSender, device_link_session, send_in_device_session,
};
use embassy_time::{Duration, with_timeout};
use embassy_usb_driver::host::{UsbHostAllocator, UsbPipe, pipe};
use embassy_usb_driver::{Direction, EndpointAddress, EndpointInfo, EndpointType, Speed};
use embassy_usb_host::class::hid::ReportDescriptor;
use embassy_usb_host::control::{ControlType, Recipient, RequestType, SetupPacket};
use hidshift::ids::DeviceId;
use hidshift::interchip::ProfileTransferEncoder;
use hidshift::mirror::{HSMI_MAX_SIZE, HidReportRecord, MirrorCaptureSource, StringRecord};
use hidshift::runtime::message::ControlMessage;
use hidshift::storage::FixedName;
use hidshift::usb_hid::topology::{DefaultUsbTopologyManager, UsbDeviceRoute};
use hidshift::{MirrorCandidateId, MirrorCaptureError, capture_mirror_profile};
use static_cell::ConstStaticCell;

const MIRROR_BOS_MAX_LEN: usize = 256;
const MIRROR_STRING_RECORDS_MAX: usize = 16;
const MIRROR_STRING_DESCRIPTOR_MAX_LEN: usize = 256;

pub(super) struct MirrorCaptureScratch {
    image: [u8; HSMI_MAX_SIZE],
    bos: [u8; MIRROR_BOS_MAX_LEN],
    strings: [[u8; MIRROR_STRING_DESCRIPTOR_MAX_LEN]; MIRROR_STRING_RECORDS_MAX],
    string_indices: [u8; MIRROR_STRING_RECORDS_MAX],
    string_lang_ids: [u16; MIRROR_STRING_RECORDS_MAX],
    string_lengths: [usize; MIRROR_STRING_RECORDS_MAX],
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum MirrorProfileCaptureError {
    UnsupportedUsbSpeed,
    ControlPipeUnavailable,
    TooManyStrings,
    TooManyHidInterfaces,
    Capture(MirrorCaptureError),
    ProfileTransferRejected,
    DeviceDisconnected,
}

impl MirrorCaptureScratch {
    const fn new() -> Self {
        Self {
            image: [0; HSMI_MAX_SIZE],
            bos: [0; MIRROR_BOS_MAX_LEN],
            strings: [[0; MIRROR_STRING_DESCRIPTOR_MAX_LEN]; MIRROR_STRING_RECORDS_MAX],
            string_indices: [0; MIRROR_STRING_RECORDS_MAX],
            string_lang_ids: [0; MIRROR_STRING_RECORDS_MAX],
            string_lengths: [0; MIRROR_STRING_RECORDS_MAX],
        }
    }
}

pub(super) static MIRROR_CAPTURE_STORAGE: ConstStaticCell<MirrorCaptureScratch> =
    ConstStaticCell::new(MirrorCaptureScratch::new());

// A Device can connect after the Host has already enumerated its input
// devices. Reuse the active HID sessions and fetch the configuration again.
#[allow(clippy::too_many_arguments)]
pub(super) async fn refresh_mirror_profiles<'d>(
    sender: &crate::runtime_task::ControlSender,
    bus_handle: &FirmwareBusHandle<'d>,
    topology: &DefaultUsbTopologyManager,
    active_slots: &mut [Option<ActiveUsbInterfaceSlot<'d>>; MAX_ACTIVE_USB_INTERFACES],
    config_buf: &mut [u8],
    scratch: &mut MirrorCaptureScratch,
    device_commands: DeviceCommandSender,
    session: Option<u32>,
) {
    let Some(session) = session else { return };
    for device in topology.devices() {
        if device_link_session() != Some(session) {
            break;
        }
        let Some(slot) = active_slots
            .iter()
            .flatten()
            .find(|slot| slot.session.device_id() == device.device_id)
        else {
            continue;
        };
        let info = slot.enum_info;
        if slot.mirror_session == Some(session)
            || info.speed() != Speed::Full
            || info.device_desc.num_configurations != 1
        {
            continue;
        }
        let endpoint = EndpointInfo {
            addr: EndpointAddress::from_parts(0, Direction::In),
            ep_type: EndpointType::Control,
            max_packet_size: info.device_desc.max_packet_size0 as u16,
            interval_ms: 0,
        };
        let Ok(mut control) = bus_handle.alloc_pipe::<pipe::Control, pipe::InOut>(
            info.device_address,
            &endpoint,
            info.split(),
        ) else {
            continue;
        };
        let Ok(Ok(configuration)) = with_timeout(
            Duration::from_millis(USB_CONTROL_REQUEST_TIMEOUT_MS),
            info.get_configuration(0, &mut control, config_buf),
        )
        .await
        else {
            continue;
        };
        let config_len = usize::from(configuration.total_len);
        drop(control);
        let (candidate, port_path) = match device.route {
            UsbDeviceRoute::Direct => (MirrorCandidateId(0), [0]),
            UsbDeviceRoute::Downstream { port, .. } => (MirrorCandidateId(port), [port + 1]),
        };
        publish_mirror_profile(
            sender,
            bus_handle,
            active_slots,
            device.device_id,
            &info,
            &config_buf[..config_len],
            candidate,
            &port_path,
            scratch,
            device_commands,
            session,
        )
        .await;
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn publish_mirror_profile<'d>(
    sender: &crate::runtime_task::ControlSender,
    bus_handle: &FirmwareBusHandle<'d>,
    active_slots: &mut [Option<ActiveUsbInterfaceSlot<'d>>; MAX_ACTIVE_USB_INTERFACES],
    device_id: DeviceId,
    enum_info: &embassy_usb_host::handler::EnumerationInfo,
    config_desc: &[u8],
    candidate: MirrorCandidateId,
    port_path: &[u8],
    scratch: &mut MirrorCaptureScratch,
    device_commands: DeviceCommandSender,
    session: u32,
) {
    match capture_and_forward_mirror_profile(
        sender,
        bus_handle,
        active_slots,
        device_id,
        enum_info,
        config_desc,
        candidate,
        port_path,
        scratch,
        device_commands,
        session,
    )
    .await
    {
        Ok(()) => {
            for slot in active_slots.iter_mut().flatten() {
                if slot.session.device_id() == device_id {
                    slot.mirror_session = Some(session);
                }
            }
        }
        Err(MirrorProfileCaptureError::DeviceDisconnected) => {}
        Err(error) => log::warn!(
            "firmware: usb device is not mirrorable device={} err={:?}",
            device_id.0,
            error,
        ),
    }
}

#[allow(clippy::too_many_arguments)]
async fn capture_and_forward_mirror_profile<'d>(
    sender: &crate::runtime_task::ControlSender,
    bus_handle: &FirmwareBusHandle<'d>,
    active_slots: &[Option<ActiveUsbInterfaceSlot<'d>>; MAX_ACTIVE_USB_INTERFACES],
    device_id: DeviceId,
    enum_info: &embassy_usb_host::handler::EnumerationInfo,
    config_desc: &[u8],
    candidate: MirrorCandidateId,
    port_path: &[u8],
    scratch: &mut MirrorCaptureScratch,
    device_commands: DeviceCommandSender,
    session: u32,
) -> Result<(), MirrorProfileCaptureError> {
    if enum_info.speed() != embassy_usb_driver::Speed::Full {
        return Err(MirrorProfileCaptureError::UnsupportedUsbSpeed);
    }

    let endpoint = EndpointInfo {
        addr: EndpointAddress::from_parts(0, Direction::In),
        ep_type: EndpointType::Control,
        max_packet_size: enum_info.device_desc.max_packet_size0 as u16,
        interval_ms: 0,
    };
    let mut control = bus_handle
        .alloc_pipe::<pipe::Control, pipe::InOut>(
            enum_info.device_address,
            &endpoint,
            enum_info.split(),
        )
        .map_err(|_| MirrorProfileCaptureError::ControlPipeUnavailable)?;

    let mut bos_len = 0usize;
    if enum_info.device_desc.bcd_usb >= 0x0201 {
        let setup = get_descriptor_setup(15, 0, 0, 5);
        if let Ok(Ok(length)) = with_timeout(
            Duration::from_millis(USB_CONTROL_REQUEST_TIMEOUT_MS),
            control.control_in(&setup.to_bytes(), &mut scratch.bos[..5]),
        )
        .await
            && length >= 5
            && scratch.bos[1] == 15
        {
            let total = usize::from(u16::from_le_bytes([scratch.bos[2], scratch.bos[3]]))
                .min(scratch.bos.len());
            let setup = get_descriptor_setup(15, 0, 0, total as u16);
            if let Ok(Ok(length)) = with_timeout(
                Duration::from_millis(USB_CONTROL_REQUEST_TIMEOUT_MS),
                control.control_in(&setup.to_bytes(), &mut scratch.bos[..total]),
            )
            .await
            {
                bos_len = length.min(total);
            }
        }
    }

    scratch.string_lengths.fill(0);
    let language_setup = get_descriptor_setup(3, 0, 0, MIRROR_STRING_DESCRIPTOR_MAX_LEN as u16);
    let mut string_count = 0usize;
    let language_id = match with_timeout(
        Duration::from_millis(USB_CONTROL_REQUEST_TIMEOUT_MS),
        control.control_in(&language_setup.to_bytes(), &mut scratch.strings[0]),
    )
    .await
    {
        Ok(Ok(length)) if length >= 4 && scratch.strings[0][1] == 3 => {
            let length = usize::from(scratch.strings[0][0])
                .min(length)
                .min(MIRROR_STRING_DESCRIPTOR_MAX_LEN);
            scratch.string_indices[0] = 0;
            scratch.string_lang_ids[0] = 0;
            scratch.string_lengths[0] = length;
            string_count = 1;
            u16::from_le_bytes([scratch.strings[0][2], scratch.strings[0][3]])
        }
        _ => 0x0409,
    };

    let mut indices = [0u8; MIRROR_STRING_RECORDS_MAX - 1];
    let index_count = collect_string_indices(
        enum_info.device_desc.manufacturer,
        enum_info.device_desc.product,
        enum_info.device_desc.serial_number,
        config_desc,
        &mut indices,
    );
    for index in indices[..index_count].iter().copied() {
        if string_count == MIRROR_STRING_RECORDS_MAX {
            break;
        }
        let setup = get_descriptor_setup(
            3,
            index,
            language_id,
            MIRROR_STRING_DESCRIPTOR_MAX_LEN as u16,
        );
        if let Ok(Ok(length)) = with_timeout(
            Duration::from_millis(USB_CONTROL_REQUEST_TIMEOUT_MS),
            control.control_in(&setup.to_bytes(), &mut scratch.strings[string_count][..]),
        )
        .await
            && length >= 2
            && scratch.strings[string_count][1] == 3
        {
            let length = usize::from(scratch.strings[string_count][0])
                .min(length)
                .min(MIRROR_STRING_DESCRIPTOR_MAX_LEN);
            scratch.string_indices[string_count] = index;
            scratch.string_lang_ids[string_count] = language_id;
            scratch.string_lengths[string_count] = length;
            string_count += 1;
        }
    }
    drop(control);

    let mut strings = heapless::Vec::<StringRecord<'_>, MIRROR_STRING_RECORDS_MAX>::new();
    for index in 0..string_count {
        strings
            .push(StringRecord {
                index: scratch.string_indices[index],
                lang_id: scratch.string_lang_ids[index],
                descriptor: &scratch.strings[index][..scratch.string_lengths[index]],
            })
            .map_err(|_| MirrorProfileCaptureError::TooManyStrings)?;
    }
    let mut reports = heapless::Vec::<HidReportRecord<'_>, 4>::new();
    for slot in active_slots
        .iter()
        .flatten()
        .filter(|slot| slot.session.device_id() == device_id)
    {
        reports
            .push(HidReportRecord {
                interface_number: slot.hid_info.interface_number,
                descriptor: slot.session.source_snapshot().report_descriptor(),
            })
            .map_err(|_| MirrorProfileCaptureError::TooManyHidInterfaces)?;
    }

    let device_descriptor = raw_device_descriptor(enum_info.device_desc);
    let captured = capture_mirror_profile(
        MirrorCaptureSource {
            flags: 0,
            device_descriptor: &device_descriptor,
            configuration_descriptor: config_desc,
            bos_descriptor: &scratch.bos[..bos_len],
            strings: strings.as_slice(),
            hid_reports: reports.as_slice(),
            port_path,
        },
        &mut scratch.image,
    )
    .map_err(MirrorProfileCaptureError::Capture)?;

    let transfer = ProfileTransferEncoder::new(
        captured.profile_hash,
        captured.profile_hash,
        &scratch.image[..captured.image_length],
    )
    .map_err(|_| MirrorProfileCaptureError::ProfileTransferRejected)?;
    for command in transfer {
        if !send_in_device_session(&device_commands, session, command.into()).await {
            return Err(MirrorProfileCaptureError::DeviceDisconnected);
        }
    }
    sender
        .send(ControlMessage::MirrorCandidateRegistered {
            candidate,
            stable_id: captured.stable_id,
            profile_hash: Some(captured.profile_hash),
            synthetic: false,
            source_device: Some(device_id),
        })
        .await;
    Ok(())
}

fn get_descriptor_setup(
    descriptor_type: u8,
    index: u8,
    language_id: u16,
    length: u16,
) -> SetupPacket {
    SetupPacket {
        request_type: RequestType {
            direction: Direction::In,
            control_type: ControlType::Standard,
            recipient: Recipient::Device,
        },
        request: 6,
        value: u16::from(descriptor_type) << 8 | u16::from(index),
        index: language_id,
        length,
    }
}

fn raw_device_descriptor(descriptor: embassy_usb_host::descriptor::DeviceDescriptor) -> [u8; 18] {
    let mut raw = [0u8; 18];
    raw[0] = descriptor.len;
    raw[1] = descriptor.descriptor_type;
    raw[2..4].copy_from_slice(&descriptor.bcd_usb.to_le_bytes());
    raw[4] = descriptor.device_class;
    raw[5] = descriptor.device_subclass;
    raw[6] = descriptor.device_protocol;
    raw[7] = descriptor.max_packet_size0;
    raw[8..10].copy_from_slice(&descriptor.vendor_id.to_le_bytes());
    raw[10..12].copy_from_slice(&descriptor.product_id.to_le_bytes());
    raw[12..14].copy_from_slice(&descriptor.bcd_device.to_le_bytes());
    raw[14] = descriptor.manufacturer;
    raw[15] = descriptor.product;
    raw[16] = descriptor.serial_number;
    raw[17] = descriptor.num_configurations;
    raw
}

fn collect_string_indices(
    manufacturer: u8,
    product: u8,
    serial: u8,
    config_desc: &[u8],
    output: &mut [u8],
) -> usize {
    let mut count = 0usize;
    for index in [manufacturer, product, serial] {
        push_unique_string_index(index, output, &mut count);
    }
    let mut offset = 0usize;
    while offset + 2 <= config_desc.len() {
        let length = usize::from(config_desc[offset]);
        if length < 2 || offset + length > config_desc.len() {
            break;
        }
        let descriptor = &config_desc[offset..offset + length];
        match descriptor[1] {
            2 if length >= 7 => push_unique_string_index(descriptor[6], output, &mut count),
            4 if length >= 9 => push_unique_string_index(descriptor[8], output, &mut count),
            _ => {}
        }
        offset += length;
    }
    count
}

fn push_unique_string_index(index: u8, output: &mut [u8], count: &mut usize) {
    if index == 0 || output[..*count].contains(&index) || *count == output.len() {
        return;
    }
    output[*count] = index;
    *count += 1;
}

pub(super) fn to_core_descriptor<const SRC: usize, const DST: usize>(
    descriptor: &ReportDescriptor<SRC>,
) -> Result<
    hidshift::usb_hid::report::HidReportDescriptor<DST>,
    hidshift::usb_hid::report::HidReportError,
> {
    let mut result = hidshift::usb_hid::report::HidReportDescriptor::new(descriptor.has_report_ids);
    for field in descriptor.fields() {
        result.push(hidshift::usb_hid::report::ReportField {
            report_id: field.report_id,
            usage_page: field.usage_page,
            usage_min: field.usage_min,
            usage_max: field.usage_max,
            bit_offset: field.bit_offset,
            bit_size: field.bit_size,
            count: field.count,
            flags: field.flags,
            logical_min: field.logical_min,
            logical_max: field.logical_max,
        })?;
    }
    Ok(result)
}

pub(super) async fn read_usb_product_name<'d>(
    bus_handle: &FirmwareBusHandle<'d>,
    enum_info: &embassy_usb_host::handler::EnumerationInfo,
) -> Option<FixedName> {
    let units = read_usb_string_units(bus_handle, enum_info, enum_info.device_desc.product).await?;
    let mut ascii = heapless::Vec::<u8, 32>::new();
    for code in units {
        ascii
            .push(if (0x20..=0x7e).contains(&code) {
                code as u8
            } else {
                b'?'
            })
            .ok()?;
    }
    core::str::from_utf8(&ascii)
        .ok()
        .and_then(FixedName::from_ascii)
}

pub(super) async fn read_usb_string_units<'d>(
    bus_handle: &FirmwareBusHandle<'d>,
    enum_info: &embassy_usb_host::handler::EnumerationInfo,
    string_index: u8,
) -> Option<heapless::Vec<u16, 32>> {
    if string_index == 0 {
        return None;
    }
    let endpoint = EndpointInfo {
        addr: EndpointAddress::from_parts(0, embassy_usb_driver::Direction::In),
        ep_type: EndpointType::Control,
        max_packet_size: enum_info.device_desc.max_packet_size0 as u16,
        interval_ms: 0,
    };
    let mut control = bus_handle
        .alloc_pipe::<pipe::Control, pipe::InOut>(
            enum_info.device_address,
            &endpoint,
            enum_info.split(),
        )
        .ok()?;
    let language_request = SetupPacket {
        request_type: RequestType {
            direction: Direction::In,
            control_type: ControlType::Standard,
            recipient: Recipient::Device,
        },
        request: 6,
        value: 0x0300,
        index: 0,
        length: 4,
    };
    let mut language = [0u8; 4];
    let language_id = match with_timeout(
        Duration::from_millis(USB_CONTROL_REQUEST_TIMEOUT_MS),
        control.control_in(&language_request.to_bytes(), &mut language),
    )
    .await
    {
        Ok(Ok(length)) if length >= 4 && language[1] == 3 => {
            u16::from_le_bytes([language[2], language[3]])
        }
        _ => 0x0409,
    };
    let request = SetupPacket {
        request_type: RequestType {
            direction: Direction::In,
            control_type: ControlType::Standard,
            recipient: Recipient::Device,
        },
        request: 6,
        value: 0x0300 | string_index as u16,
        index: language_id,
        length: 66,
    };
    let mut descriptor = [0u8; 66];
    let length = with_timeout(
        Duration::from_millis(USB_CONTROL_REQUEST_TIMEOUT_MS),
        control.control_in(&request.to_bytes(), &mut descriptor),
    )
    .await
    .ok()?
    .ok()?;
    if length < 2 || descriptor[1] != 3 {
        return None;
    }
    let descriptor_len = usize::from(descriptor[0]).min(length).min(descriptor.len());
    let mut units = heapless::Vec::<u16, 32>::new();
    for unit in descriptor[2..descriptor_len].chunks_exact(2) {
        let code = u16::from_le_bytes([unit[0], unit[1]]);
        if code == 0 {
            break;
        }
        units.push(code).ok()?;
    }
    Some(units)
}
