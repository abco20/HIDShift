use std::error::Error;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::time::{Duration, Instant};

use crate::usb_verify::read_hex;

pub(super) fn hidraw_get_feature(
    file: &fs::File,
    data: &mut [u8],
) -> Result<usize, Box<dyn Error>> {
    hidraw_feature_ioctl(file, data.as_mut_ptr(), data.len(), 0x07)
}

pub(super) fn hidraw_set_feature(file: &fs::File, data: &[u8]) -> Result<usize, Box<dyn Error>> {
    hidraw_feature_ioctl(file, data.as_ptr().cast_mut(), data.len(), 0x06)
}

fn hidraw_feature_ioctl(
    file: &fs::File,
    data: *mut u8,
    length: usize,
    number: u8,
) -> Result<usize, Box<dyn Error>> {
    if length > 0x3fff {
        return Err("hidraw ioctl payload exceeds Linux _IOC size field".into());
    }
    let request = hidraw_feature_request(length, number);
    // SAFETY: `data` points to `length` readable/writable bytes for the
    // duration of the ioctl, and `file` is an open hidraw descriptor.
    let result = unsafe { libc::ioctl(file.as_raw_fd(), request, data) };
    if result < 0 {
        Err(std::io::Error::last_os_error().into())
    } else {
        Ok(result as usize)
    }
}

const fn hidraw_feature_request(length: usize, number: u8) -> u64 {
    const IOC_READ_WRITE: u64 = 3;
    (IOC_READ_WRITE << 30) | ((length as u64) << 16) | ((b'H' as u64) << 8) | number as u64
}

pub(super) fn open_input_events(
    vid: u16,
    pid: u16,
    minimum_nodes: usize,
    timeout: Duration,
) -> Result<Vec<fs::File>, Box<dyn Error>> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        let mut files = Vec::new();
        for entry in fs::read_dir("/sys/class/input")? {
            let path = entry?.path();
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            if !name.starts_with("event")
                || read_hex(path.join("device/id/vendor")) != Some(vid)
                || read_hex(path.join("device/id/product")) != Some(pid)
            {
                continue;
            }
            if let Ok(file) = OpenOptions::new()
                .read(true)
                .write(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(Path::new("/dev/input").join(name))
            {
                files.push(file);
            }
        }
        if files.len() >= minimum_nodes {
            return Ok(files);
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    Err(format!("fewer than {minimum_nodes} evdev nodes found for {vid:04x}:{pid:04x}").into())
}

pub(super) fn open_named_input_events(
    name: &str,
    timeout: Duration,
) -> Result<Vec<fs::File>, Box<dyn Error>> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        let mut files = Vec::new();
        for entry in fs::read_dir("/sys/class/input")? {
            let path = entry?.path();
            let Some(event_name) = path.file_name().and_then(|value| value.to_str()) else {
                continue;
            };
            if !event_name.starts_with("event")
                || fs::read_to_string(path.join("device/name"))
                    .ok()
                    .is_none_or(|value| value.trim() != name)
            {
                continue;
            }
            if let Ok(file) = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(Path::new("/dev/input").join(event_name))
            {
                files.push(file);
            }
        }
        if !files.is_empty() {
            return Ok(files);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Err(format!("no readable evdev node named {name:?}").into())
}

pub(super) fn drain_input_events(files: &mut [fs::File]) -> Result<(), Box<dyn Error>> {
    let mut buffer = [0; 24 * 16];
    for file in files {
        loop {
            match file.read(&mut buffer) {
                Ok(0) => break,
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(error) => return Err(error.into()),
            }
        }
    }
    Ok(())
}

pub(super) fn assert_no_input_event(
    files: &mut [fs::File],
    event_type: u16,
    event_code: u16,
    value: i32,
    timeout: Duration,
) -> Result<(), Box<dyn Error>> {
    const INPUT_EVENT_LEN: usize = 24;
    let deadline = Instant::now() + timeout;
    let mut bytes = [0; INPUT_EVENT_LEN * 8];
    while Instant::now() < deadline {
        for file in files.iter_mut() {
            match file.read(&mut bytes) {
                Ok(length) => {
                    for event in bytes[..length].chunks_exact(INPUT_EVENT_LEN) {
                        if u16::from_ne_bytes([event[16], event[17]]) == event_type
                            && u16::from_ne_bytes([event[18], event[19]]) == event_code
                            && i32::from_ne_bytes([event[20], event[21], event[22], event[23]])
                                == value
                        {
                            return Err(format!(
                                "unexpected evdev type {event_type} code {event_code} value {value}"
                            )
                            .into());
                        }
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(error) => return Err(error.into()),
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    Ok(())
}

pub(super) fn set_keyboard_led(
    files: &mut [fs::File],
    led_code: u16,
    enabled: bool,
) -> Result<(), Box<dyn Error>> {
    const INPUT_EVENT_LEN: usize = 24;
    const EV_SYN: u16 = 0;
    const EV_LED: u16 = 0x11;
    let mut events = [0u8; INPUT_EVENT_LEN * 2];
    events[16..18].copy_from_slice(&EV_LED.to_ne_bytes());
    events[18..20].copy_from_slice(&led_code.to_ne_bytes());
    events[20..24].copy_from_slice(&i32::from(enabled).to_ne_bytes());
    events[INPUT_EVENT_LEN + 16..INPUT_EVENT_LEN + 18].copy_from_slice(&EV_SYN.to_ne_bytes());
    let mut last_error = None;
    let mut sent = false;
    for file in files {
        match file.write_all(&events) {
            Ok(()) => sent = true,
            Err(error) => last_error = Some(error),
        }
    }
    if sent {
        return Ok(());
    }
    Err(last_error.map_or_else(|| "no keyboard evdev node".into(), |error| error.into()))
}

pub(super) fn open_hidraw(
    vid: u16,
    pid: u16,
    interface_number: u8,
    timeout: Duration,
) -> Result<fs::File, Box<dyn Error>> {
    let deadline = Instant::now() + timeout;
    let mut inaccessible = None;
    while Instant::now() < deadline {
        for entry in fs::read_dir("/sys/class/hidraw")? {
            let path = entry?.path();
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            let Ok(device_path) = fs::canonicalize(path.join("device")) else {
                continue;
            };
            if ancestor_hex(&device_path, "idVendor") != Some(vid)
                || ancestor_hex(&device_path, "idProduct") != Some(pid)
                || ancestor_hex(&device_path, "bInterfaceNumber")
                    != Some(u16::from(interface_number))
            {
                continue;
            }
            match OpenOptions::new()
                .read(true)
                .write(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(Path::new("/dev").join(name))
            {
                Ok(file) => return Ok(file),
                Err(error) => inaccessible = Some((name.to_owned(), error)),
            }
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    if let Some((name, error)) = inaccessible {
        return Err(format!(
            "/dev/{name} matches {vid:04x}:{pid:04x} interface {interface_number} but cannot be opened read/write ({error}); configure hidraw udev permissions or pass --skip-hidraw"
        )
        .into());
    }
    Err(format!("no hidraw node found for {vid:04x}:{pid:04x} interface {interface_number}").into())
}

fn ancestor_hex(path: &Path, file_name: &str) -> Option<u16> {
    path.ancestors()
        .find_map(|ancestor| read_hex(ancestor.join(file_name)))
}

pub(super) fn wait_for_hidraw_report(
    file: &mut fs::File,
    expected: &[u8],
    timeout: Duration,
) -> Result<(), Box<dyn Error>> {
    let deadline = Instant::now() + timeout;
    let mut report = [0; 64];
    while Instant::now() < deadline {
        match file.read(&mut report) {
            Ok(length) if &report[..length] == expected => return Ok(()),
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(error) => return Err(error.into()),
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    Err("timeout waiting for expected hidraw report".into())
}

pub(super) fn wait_for_key_event(
    files: &mut [fs::File],
    key_code: u16,
    value: i32,
    timeout: Duration,
) -> Result<(), Box<dyn Error>> {
    wait_for_input_event(files, 1, key_code, value, timeout)
}

pub(super) fn wait_for_input_event(
    files: &mut [fs::File],
    event_type: u16,
    event_code: u16,
    value: i32,
    timeout: Duration,
) -> Result<(), Box<dyn Error>> {
    const INPUT_EVENT_LEN: usize = 24;
    let deadline = Instant::now() + timeout;
    let mut bytes = [0; INPUT_EVENT_LEN * 8];
    let mut observed = Vec::new();
    while Instant::now() < deadline {
        for file in files.iter_mut() {
            match file.read(&mut bytes) {
                Ok(length) => {
                    for event in bytes[..length].chunks_exact(INPUT_EVENT_LEN) {
                        let observed_type = u16::from_ne_bytes([event[16], event[17]]);
                        let code = u16::from_ne_bytes([event[18], event[19]]);
                        let event_value =
                            i32::from_ne_bytes([event[20], event[21], event[22], event[23]]);
                        if observed_type != 0 {
                            if observed.len() == 16 {
                                observed.remove(0);
                            }
                            observed.push((observed_type, code, event_value));
                        }
                        if observed_type == event_type && code == event_code && event_value == value
                        {
                            return Ok(());
                        }
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(error) => return Err(error.into()),
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    Err(format!(
        "timeout waiting for evdev type {event_type} code {event_code} value {value}; observed {observed:?}"
    )
    .into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linux_hidraw_feature_requests_match_uapi_values() {
        assert_eq!(hidraw_feature_request(17, 0x07), 0xc011_4807);
        assert_eq!(hidraw_feature_request(17, 0x06), 0xc011_4806);
    }
}
