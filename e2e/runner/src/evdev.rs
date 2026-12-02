use std::collections::VecDeque;
use std::fs::{self, File, OpenOptions};
use std::io::Read;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};

pub(super) const EV_REL: u16 = 2;

fn find_bluetooth_evdevs(name: &str, timeout: Duration) -> Result<Vec<PathBuf>> {
    let deadline = Instant::now() + timeout;
    loop {
        let mut devices = Vec::new();
        for entry in fs::read_dir("/sys/class/input")? {
            let entry = entry?;
            let filename = entry.file_name();
            let filename = filename.to_string_lossy();
            if !filename.starts_with("event") {
                continue;
            }
            let device_name =
                fs::read_to_string(entry.path().join("device/name")).unwrap_or_default();
            let bus_matches = fs::read_to_string(entry.path().join("device/id/bustype"))
                .is_ok_and(|actual| actual.trim() == "0005");
            if device_name.contains(name) && bus_matches {
                devices.push(Path::new("/dev/input").join(filename.as_ref()));
            }
        }
        if !devices.is_empty() {
            devices.sort();
            return Ok(devices);
        }
        if Instant::now() >= deadline {
            bail!("no evdev device containing {name} on the Bluetooth bus")
        }
        thread::sleep(Duration::from_millis(100));
    }
}

fn open_nonblocking(path: &Path) -> Result<File> {
    let file = OpenOptions::new().read(true).open(path)?;
    let flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFL) };
    ensure!(flags >= 0, "F_GETFL failed");
    ensure!(
        unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) } >= 0,
        "F_SETFL failed"
    );
    Ok(file)
}

fn drain_file(file: &mut File) {
    let mut buffer = [0; 256];
    while file.read(&mut buffer).is_ok_and(|count| count > 0) {}
}

pub(super) struct ObservedInputEvent {
    pub(super) event_type: u16,
    pub(super) code: u16,
    pub(super) value: i32,
    pub(super) received: Instant,
    pub(super) kernel_time_us: i64,
}

struct LinuxInputFile {
    file: File,
    pending: Vec<u8>,
}

pub(super) struct LinuxInputObserver {
    inputs: Vec<LinuxInputFile>,
    events: VecDeque<ObservedInputEvent>,
}

impl LinuxInputObserver {
    pub(super) fn open_bluetooth(name: &str, timeout: Duration) -> Result<Self> {
        let paths = find_bluetooth_evdevs(name, timeout)?;
        let inputs = paths
            .iter()
            .map(|path| {
                Ok(LinuxInputFile {
                    file: open_nonblocking(path)?,
                    pending: Vec::new(),
                })
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(Self {
            inputs,
            events: VecDeque::new(),
        })
    }

    pub(super) fn device_count(&self) -> usize {
        self.inputs.len()
    }

    pub(super) fn drain(&mut self) {
        self.events.clear();
        for input in &mut self.inputs {
            input.pending.clear();
            drain_file(&mut input.file);
        }
    }

    pub(super) fn wait_for(
        &mut self,
        event_type: u16,
        code: u16,
        value: i32,
        timeout: Duration,
    ) -> Result<ObservedInputEvent> {
        let deadline = Instant::now() + timeout;
        loop {
            while let Some(event) = self.events.pop_front() {
                if (event.event_type, event.code, event.value) == (event_type, code, value) {
                    return Ok(event);
                }
            }
            if Instant::now() >= deadline {
                bail!(
                    "timed out waiting for Linux input type={event_type} code={code} value={value}"
                );
            }
            self.read_available()?;
            if self.events.is_empty() {
                thread::sleep(Duration::from_millis(1));
            }
        }
    }

    pub(super) fn wait_for_all(
        &mut self,
        expected: &[(u16, u16, i32)],
        timeout: Duration,
    ) -> Result<()> {
        let deadline = Instant::now() + timeout;
        let mut remaining = expected.to_vec();
        while !remaining.is_empty() {
            let duration = deadline
                .checked_duration_since(Instant::now())
                .context("timed out waiting for Linux input event set")?;
            let event = self.wait_for_any(duration)?;
            if let Some(index) = remaining
                .iter()
                .position(|candidate| *candidate == (event.event_type, event.code, event.value))
            {
                remaining.swap_remove(index);
            }
        }
        Ok(())
    }

    fn wait_for_any(&mut self, timeout: Duration) -> Result<ObservedInputEvent> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(event) = self.events.pop_front() {
                return Ok(event);
            }
            if Instant::now() >= deadline {
                bail!("timed out waiting for Linux input event");
            }
            self.read_available()?;
            if self.events.is_empty() {
                thread::sleep(Duration::from_millis(1));
            }
        }
    }

    pub(super) fn collect_relative_sum(
        &mut self,
        code: u16,
        expected: i64,
        timeout: Duration,
    ) -> Result<Vec<ObservedInputEvent>> {
        let deadline = Instant::now() + timeout;
        let mut total = 0i64;
        let mut events = Vec::new();
        while total != expected {
            let remaining = deadline
                .checked_duration_since(Instant::now())
                .context("timed out waiting for Linux relative movement sum")?;
            let event = self.wait_for_any(remaining)?;
            if (event.event_type, event.code) != (EV_REL, code) {
                continue;
            }
            total += i64::from(event.value);
            events.push(event);
            let exceeded = if expected >= 0 {
                total > expected
            } else {
                total < expected
            };
            ensure!(
                !exceeded,
                "Linux relative movement passed expected sum: {total} vs {expected}"
            );
        }
        Ok(events)
    }

    fn read_available(&mut self) -> Result<()> {
        for input in &mut self.inputs {
            let mut buffer = [0; 256];
            loop {
                match input.file.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(count) => {
                        input.pending.extend_from_slice(&buffer[..count]);
                        let received = Instant::now();
                        self.events
                            .extend(parse_input_events(&mut input.pending, received));
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(error) => return Err(error.into()),
                }
            }
        }
        Ok(())
    }
}

fn parse_input_events(pending: &mut Vec<u8>, received: Instant) -> Vec<ObservedInputEvent> {
    let event_len = std::mem::size_of::<libc::timeval>() + 8;
    let complete = pending.len() / event_len;
    let mut events = Vec::with_capacity(complete);
    for event in pending[..complete * event_len].chunks_exact(event_len) {
        let offset = std::mem::size_of::<libc::timeval>();
        events.push(ObservedInputEvent {
            event_type: u16::from_ne_bytes([event[offset], event[offset + 1]]),
            code: u16::from_ne_bytes([event[offset + 2], event[offset + 3]]),
            value: i32::from_ne_bytes([
                event[offset + 4],
                event[offset + 5],
                event[offset + 6],
                event[offset + 7],
            ]),
            received,
            kernel_time_us: input_event_time_us(event),
        });
    }
    pending.drain(..complete * event_len);
    events
}

fn input_event_time_us(event: &[u8]) -> i64 {
    // SAFETY: parse_input_events calls this only with one complete Linux
    // input_event, whose first bytes are an initialized timeval. Unaligned
    // access is required because the bytes came from a compact read buffer.
    let timestamp = unsafe { std::ptr::read_unaligned(event.as_ptr().cast::<libc::timeval>()) };
    timestamp.tv_sec.saturating_mul(1_000_000) + timestamp.tv_usec
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn input_parser_preserves_complete_events_and_partial_tail() {
        let event_len = std::mem::size_of::<libc::timeval>() + 8;
        let mut bytes = vec![0; event_len * 2 + 3];
        let offset = std::mem::size_of::<libc::timeval>();
        bytes[offset..offset + 2].copy_from_slice(&1u16.to_ne_bytes());
        bytes[offset + 2..offset + 4].copy_from_slice(&30u16.to_ne_bytes());
        bytes[offset + 4..offset + 8].copy_from_slice(&1i32.to_ne_bytes());
        let second = event_len + offset;
        bytes[second..second + 2].copy_from_slice(&2u16.to_ne_bytes());
        bytes[second + 2..second + 4].copy_from_slice(&0u16.to_ne_bytes());
        bytes[second + 4..second + 8].copy_from_slice(&(-1i32).to_ne_bytes());
        let received = Instant::now();

        let events = parse_input_events(&mut bytes, received);

        assert_eq!(events.len(), 2);
        assert_eq!(
            (events[0].event_type, events[0].code, events[0].value),
            (1, 30, 1)
        );
        assert_eq!(
            (events[1].event_type, events[1].code, events[1].value),
            (2, 0, -1)
        );
        assert!(events.iter().all(|event| event.received == received));
        assert_eq!(bytes, vec![0; 3]);
    }
}
