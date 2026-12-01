use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use hidshift::mirror::UsbDevicePlan;
use serialport::SerialPort;

pub(super) fn wait_for_usb_identity(
    serial: &mut dyn SerialPort,
    vid: u16,
    pid: u16,
    timeout: Duration,
) -> Result<(), Box<dyn Error>> {
    let deadline = Instant::now() + timeout;
    let mut uart = [0; 256];
    while Instant::now() < deadline {
        match serial.read(&mut uart) {
            Ok(length) => eprint!("{}", String::from_utf8_lossy(&uart[..length])),
            Err(error) if error.kind() == std::io::ErrorKind::TimedOut => {}
            Err(error) => return Err(error.into()),
        }
        if usb_identity_present(vid, pid)? {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Err(format!("USB identity {vid:04x}:{pid:04x} did not enumerate").into())
}

pub(super) fn wait_for_usb_plan(
    serial: &mut dyn SerialPort,
    plan: &UsbDevicePlan<'_>,
    timeout: Duration,
) -> Result<(), Box<dyn Error>> {
    let deadline = Instant::now() + timeout;
    let mut uart = [0; 256];
    while Instant::now() < deadline {
        match serial.read(&mut uart) {
            Ok(length) => eprint!("{}", String::from_utf8_lossy(&uart[..length])),
            Err(error) if error.kind() == std::io::ErrorKind::TimedOut => {}
            Err(error) => return Err(error.into()),
        }
        if find_usb_device_matching_plan(plan)?.is_some() {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let (vid, pid) = plan_identity(&plan.device_descriptor);
    Err(
        format!("USB presentation {vid:04x}:{pid:04x} did not enumerate with matching descriptors")
            .into(),
    )
}

pub(super) fn verify_usb_plan(plan: &UsbDevicePlan<'_>) -> Result<(), Box<dyn Error>> {
    let (vid, pid) = plan_identity(&plan.device_descriptor);
    let path = find_usb_device_matching_plan(plan)?.ok_or_else(|| {
        format!("USB presentation {vid:04x}:{pid:04x} disappeared before descriptor verification")
    })?;
    if !plan.bos_descriptor.is_empty() {
        let actual_bos = read_usb_bos_descriptor(&path)?;
        match actual_bos {
            Some(actual) if actual == plan.bos_descriptor => {}
            None => {
                return Err("USB device did not expose the MirrorImage BOS Descriptor".into());
            }
            Some(_) => {
                return Err("raw USB BOS Descriptor does not match MirrorImage".into());
            }
        }
    }
    verify_usb_strings(plan, &path)?;
    for interface in &plan.interfaces {
        let interface_path = PathBuf::from(format!(
            "{}:1.{}",
            path.to_string_lossy(),
            interface.interface_number
        ));
        let report_path =
            find_named_file(&interface_path, "report_descriptor", 3)?.ok_or_else(|| {
                format!(
                    "no Linux HID report_descriptor for USB interface {}",
                    interface.interface_number
                )
            })?;
        let actual = fs::read(&report_path)?;
        if actual != interface.report_descriptor {
            return Err(format!(
                "HID Report Descriptor mismatch for interface {} at {}",
                interface.interface_number,
                report_path.display()
            )
            .into());
        }
    }
    Ok(())
}

fn verify_raw_descriptors(plan: &UsbDevicePlan<'_>, raw: &[u8]) -> Result<(), Box<dyn Error>> {
    if raw.get(..18) != Some(plan.device_descriptor.as_slice()) {
        return Err("raw USB Device Descriptor does not match MirrorImage".into());
    }
    let configuration_length = plan.configuration_descriptor.len();
    if raw.get(18..18 + configuration_length) != Some(plan.configuration_descriptor) {
        return Err("raw USB Configuration Descriptor does not match MirrorImage".into());
    }
    Ok(())
}

fn read_usb_bos_descriptor(path: &Path) -> Result<Option<Vec<u8>>, Box<dyn Error>> {
    const GET_DESCRIPTOR: u8 = 0x06;
    const BOS_DESCRIPTOR: u16 = 0x0f00;
    const DEVICE_TO_HOST_STANDARD_DEVICE: u8 = 0x80;

    let bus = read_decimal(path.join("busnum")).ok_or("USB sysfs bus number is missing")?;
    let address = read_decimal(path.join("devnum")).ok_or("USB sysfs device number is missing")?;
    let devices = rusb::devices()?;
    let device = devices
        .iter()
        .find(|device| device.bus_number() == bus && device.address() == address)
        .ok_or_else(|| format!("libusb could not find USB bus {bus} address {address}"))?;
    let handle = device.open()?;
    let mut header = [0u8; 5];
    let header_length = match handle.read_control(
        DEVICE_TO_HOST_STANDARD_DEVICE,
        GET_DESCRIPTOR,
        BOS_DESCRIPTOR,
        0,
        &mut header,
        Duration::from_secs(1),
    ) {
        Ok(length) => length,
        Err(rusb::Error::Pipe) => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    if header_length != header.len() || header[0] != 5 || header[1] != 0x0f {
        return Err(format!("malformed USB BOS header: {header:02x?}").into());
    }
    let total_length = usize::from(u16::from_le_bytes([header[2], header[3]]));
    if total_length < header.len() {
        return Err(format!("invalid USB BOS total length {total_length}").into());
    }
    let mut descriptor = vec![0; total_length];
    let actual_length = handle.read_control(
        DEVICE_TO_HOST_STANDARD_DEVICE,
        GET_DESCRIPTOR,
        BOS_DESCRIPTOR,
        0,
        &mut descriptor,
        Duration::from_secs(1),
    )?;
    if actual_length != total_length {
        return Err(format!(
            "short USB BOS Descriptor: expected {total_length}, received {actual_length}"
        )
        .into());
    }
    Ok(Some(descriptor))
}

fn verify_usb_strings(plan: &UsbDevicePlan<'_>, path: &Path) -> Result<(), Box<dyn Error>> {
    for (descriptor_index, sysfs_name) in [
        (plan.device_descriptor[14], "manufacturer"),
        (plan.device_descriptor[15], "product"),
        (plan.device_descriptor[16], "serial"),
    ] {
        if descriptor_index == 0 {
            continue;
        }
        let expected = plan
            .strings
            .get(descriptor_index, 0x0409)
            .and_then(decode_usb_string)
            .ok_or_else(|| format!("missing String Descriptor index {descriptor_index}"))?;
        let actual = fs::read_to_string(path.join(sysfs_name))?;
        if actual.trim_end() != expected {
            return Err(format!(
                "USB {sysfs_name} mismatch: expected {expected:?}, got {:?}",
                actual.trim_end()
            )
            .into());
        }
    }
    Ok(())
}

fn decode_usb_string(descriptor: &[u8]) -> Option<String> {
    if descriptor.len() < 2
        || !descriptor.len().is_multiple_of(2)
        || usize::from(descriptor[0]) != descriptor.len()
        || descriptor[1] != 0x03
    {
        return None;
    }
    let utf16 = descriptor[2..]
        .chunks_exact(2)
        .map(|unit| u16::from_le_bytes([unit[0], unit[1]]));
    char::decode_utf16(utf16)
        .collect::<Result<String, _>>()
        .ok()
}

pub(super) fn find_usb_device_matching_plan(
    plan: &UsbDevicePlan<'_>,
) -> Result<Option<PathBuf>, Box<dyn Error>> {
    let (vid, pid) = plan_identity(&plan.device_descriptor);
    for entry in fs::read_dir("/sys/bus/usb/devices")? {
        let path = entry?.path();
        if read_hex(path.join("idVendor")) != Some(vid)
            || read_hex(path.join("idProduct")) != Some(pid)
        {
            continue;
        }
        let Ok(raw) = fs::read(path.join("descriptors")) else {
            continue;
        };
        if verify_raw_descriptors(plan, &raw).is_ok() {
            return Ok(Some(path));
        }
    }
    Ok(None)
}

fn find_named_file(
    root: &Path,
    name: &str,
    remaining_depth: usize,
) -> Result<Option<PathBuf>, Box<dyn Error>> {
    if remaining_depth == 0 || !root.is_dir() {
        return Ok(None);
    }
    for entry in fs::read_dir(root)? {
        let path = entry?.path();
        if path.file_name().and_then(|value| value.to_str()) == Some(name) && path.is_file() {
            return Ok(Some(path));
        }
        if path.is_dir()
            && let Some(found) = find_named_file(&path, name, remaining_depth - 1)?
        {
            return Ok(Some(found));
        }
    }
    Ok(None)
}

pub(super) fn read_hex(path: impl AsRef<Path>) -> Option<u16> {
    u16::from_str_radix(fs::read_to_string(path).ok()?.trim(), 16).ok()
}

pub(super) fn read_decimal(path: impl AsRef<Path>) -> Option<u8> {
    fs::read_to_string(path).ok()?.trim().parse().ok()
}

pub(super) fn usb_identity_present(vid: u16, pid: u16) -> Result<bool, Box<dyn Error>> {
    for entry in fs::read_dir("/sys/bus/usb/devices")? {
        let path = entry?.path();
        if read_hex(path.join("idVendor")) == Some(vid)
            && read_hex(path.join("idProduct")) == Some(pid)
        {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(super) fn plan_identity(device_descriptor: &[u8; 18]) -> (u16, u16) {
    (
        u16::from_le_bytes([device_descriptor[8], device_descriptor[9]]),
        u16::from_le_bytes([device_descriptor[10], device_descriptor[11]]),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    use hidshift::mirror::validate_mirror_image;

    #[test]
    fn descriptor_verifier_requires_exact_device_and_configuration_bytes() {
        let image = include_bytes!("../../fixtures/mirror/composite-a.hsmi");
        let plan = validate_mirror_image(image).unwrap();
        let mut raw = Vec::from(plan.device_descriptor);
        raw.extend_from_slice(plan.configuration_descriptor);
        verify_raw_descriptors(&plan, &raw).unwrap();

        raw[12] ^= 1;
        assert!(verify_raw_descriptors(&plan, &raw).is_err());
        raw[12] ^= 1;
        raw[18 + 20] ^= 1;
        assert!(verify_raw_descriptors(&plan, &raw).is_err());
    }

    #[test]
    fn usb_string_decoder_preserves_utf16_content() {
        assert_eq!(
            decode_usb_string(&[8, 3, b'E', 0, b'2', 0, b'E', 0]),
            Some("E2E".into())
        );
        assert_eq!(decode_usb_string(&[3, 3, b'E']), None);
    }
}
