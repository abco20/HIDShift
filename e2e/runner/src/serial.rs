use std::io::{BufRead, BufReader};
use std::path::Path;
use std::sync::Mutex;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use hidshift::e2e::{E2eCommand, E2ePacket};
use hidshift::management::{ManagementCommand, ManagementRequest, ManagementResponse};
use hidshift_client::debug_serial::decode_serial_response_line;
use serialport::{FlowControl, SerialPort};

use crate::probe::{ProbeNotification, parse_probe_notification};

const DUT_BAUD_RATE: u32 = 115_200;
const PROBE_BAUD_RATE: u32 = 115_200;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Source {
    Dut,
    Probe,
}

#[derive(Debug)]
pub(super) struct SerialLine {
    pub(super) source: Source,
    pub(super) received: Instant,
    pub(super) text: String,
}

pub(super) struct Harness {
    writer: Box<dyn SerialPort>,
    pub(super) probe_writer: Option<Box<dyn SerialPort>>,
    pub(super) lines: Receiver<SerialLine>,
    pub(super) sequence: u32,
    probe_diagnostics: Mutex<ProbeDiagnostics>,
}

#[derive(Default)]
struct ProbeDiagnostics {
    last_sequence: Option<u32>,
    gaps: u64,
}

pub(super) fn read_dut_ble_address(port: &Path, timeout: Duration) -> Result<String> {
    let port = open_serial(port, DUT_BAUD_RATE)?;
    let mut reader = BufReader::new(port);
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        let mut line = Vec::new();
        match reader.read_until(b'\n', &mut line) {
            Ok(0) => {}
            Ok(_) => {
                if let Some(address) = device_address_from_log(&serial_line_text(&line)) {
                    return Ok(address);
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::TimedOut => {}
            Err(error) => return Err(error.into()),
        }
    }
    bail!("DUT did not report its BLE controller address")
}

fn device_address_from_log(line: &str) -> Option<String> {
    let address = line.split_once("[host] Device Address ")?.1.trim();
    (address.len() == 17
        && address.as_bytes().iter().enumerate().all(|(index, byte)| {
            if matches!(index, 2 | 5 | 8 | 11 | 14) {
                *byte == b':'
            } else {
                byte.is_ascii_hexdigit()
            }
        }))
    .then(|| address.to_owned())
}

fn serial_line_text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).trim().to_owned()
}

pub(super) fn open_harness(dut: &Path, probe: &Path) -> Result<Harness> {
    let dut_port = open_serial(dut, DUT_BAUD_RATE)?;
    let writer = dut_port.try_clone()?;
    let probe_port = open_serial(probe, PROBE_BAUD_RATE)?;
    let probe_writer = probe_port.try_clone()?;
    let (sender, receiver) = mpsc::channel();
    spawn_line_reader(Source::Dut, dut_port, sender.clone());
    spawn_line_reader(Source::Probe, probe_port, sender);
    Ok(Harness {
        writer,
        probe_writer: Some(probe_writer),
        lines: receiver,
        sequence: 1,
        probe_diagnostics: Mutex::new(ProbeDiagnostics::default()),
    })
}

pub(super) fn open_dut_harness(dut: &Path) -> Result<Harness> {
    let dut_port = open_serial(dut, DUT_BAUD_RATE)?;
    let writer = dut_port.try_clone()?;
    let (sender, receiver) = mpsc::channel();
    spawn_line_reader(Source::Dut, dut_port, sender);
    Ok(Harness {
        writer,
        probe_writer: None,
        lines: receiver,
        sequence: 1,
        probe_diagnostics: Mutex::new(ProbeDiagnostics::default()),
    })
}

fn open_serial(path: &Path, baud_rate: u32) -> Result<Box<dyn SerialPort>> {
    let mut port = serialport::new(path.to_string_lossy(), baud_rate)
        .timeout(Duration::from_millis(500))
        .open()
        .with_context(|| format!("open serial port {}", path.display()))?;
    // CH340 modem-control state can leave the transmitter waiting after a
    // flash/reset sequence. Explicitly disable hardware flow control so the
    // provisioning state machine can continue using its bounded send retries.
    let _ = port.set_flow_control(FlowControl::None);
    // Keep the USB-UART auto-reset controls inactive after opening the port.
    // Some CH340 boards otherwise remain in reset until the host application
    // changes the modem-control state.
    let _ = port.write_data_terminal_ready(false);
    let _ = port.write_request_to_send(false);
    Ok(port)
}

fn spawn_line_reader(source: Source, port: Box<dyn SerialPort>, sender: mpsc::Sender<SerialLine>) {
    thread::spawn(move || {
        let mut reader = BufReader::new(port);
        loop {
            let mut line = Vec::new();
            match reader.read_until(b'\n', &mut line) {
                Ok(0) => thread::sleep(Duration::from_millis(5)),
                Ok(_) => {
                    let _ = sender.send(SerialLine {
                        source,
                        received: Instant::now(),
                        text: serial_line_text(&line),
                    });
                }
                Err(error) if error.kind() == std::io::ErrorKind::TimedOut => {}
                Err(error) => {
                    // A CH340 can briefly return EIO while the ESP32 resets
                    // as the port is opened. Keep the reader alive so the
                    // post-boot E2E handshake is not lost.
                    let _ = error.kind();
                    thread::sleep(Duration::from_millis(20));
                }
            }
        }
    });
}

impl Harness {
    pub(super) fn drain_for(&self, duration: Duration) {
        let deadline = Instant::now() + duration;
        while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
            if self.lines.recv_timeout(remaining).is_err() {
                break;
            }
        }
    }

    pub(super) fn reset_probe_diagnostics(&self) {
        if let Ok(mut diagnostics) = self.probe_diagnostics.lock() {
            *diagnostics = ProbeDiagnostics::default();
        }
    }

    fn observe_probe_notification(&self, notification: &ProbeNotification) {
        let Some(sequence) = notification.sequence else {
            return;
        };
        if let Ok(mut diagnostics) = self.probe_diagnostics.lock() {
            if let Some(previous) = diagnostics.last_sequence {
                diagnostics.gaps += sequence.wrapping_sub(previous).saturating_sub(1) as u64;
            }
            diagnostics.last_sequence = Some(sequence);
        }
    }

    pub(super) fn probe_sequence_gaps(&self) -> u64 {
        self.probe_diagnostics.lock().map(|d| d.gaps).unwrap_or(0)
    }

    pub(super) fn wait_marker(
        &self,
        source: Source,
        marker: &str,
        timeout: Duration,
    ) -> Result<SerialLine> {
        let deadline = Instant::now() + timeout;
        while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
            let line = match self.lines.recv_timeout(remaining) {
                Ok(line) => line,
                Err(RecvTimeoutError::Timeout) => break,
                Err(RecvTimeoutError::Disconnected) => {
                    bail!("serial readers disconnected while waiting for {marker}")
                }
            };
            println!("{:?}: {}", line.source, line.text);
            if line.source == Source::Probe
                && let Some(notification) = parse_probe_notification(&line.text)
            {
                self.observe_probe_notification(&notification);
            }
            if line.source == source && line.text.contains(marker) {
                return Ok(line);
            }
        }
        bail!("timed out waiting for {marker}")
    }

    pub(super) fn send(&mut self, command: E2eCommand) -> Result<(u32, Instant)> {
        let sequence = self.sequence;
        self.sequence = self.sequence.wrapping_add(1);
        let line = E2ePacket { sequence, command }.encode_line();
        let started = Instant::now();
        self.writer.write_all(&line)?;
        self.writer.write_all(b"\n")?;
        Ok((sequence, started))
    }

    pub(super) fn send_management(&mut self, command: ManagementCommand) -> Result<u8> {
        let request_id = self.sequence as u8;
        let request = ManagementRequest {
            request_id,
            command,
        };
        self.sequence = self.sequence.wrapping_add(1);
        self.writer.write_all(b"@HIDSHIFT:")?;
        for byte in request.encode() {
            write!(self.writer, "{byte:02X}")?;
        }
        self.writer.write_all(b"\n")?;
        Ok(request_id)
    }

    pub(super) fn wait_management_response(
        &self,
        request_id: u8,
        timeout: Duration,
    ) -> Result<ManagementResponse> {
        let deadline = Instant::now() + timeout;
        while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
            let line = self.lines.recv_timeout(remaining)?;
            let response = (line.source == Source::Dut)
                .then(|| parse_management_response(&line.text))
                .flatten();
            if let Some(response) = response {
                if response.request_id == request_id {
                    return Ok(response);
                }
            } else {
                println!("{:?}: {}", line.source, line.text);
                if line.source == Source::Probe
                    && let Some(notification) = parse_probe_notification(&line.text)
                {
                    self.observe_probe_notification(&notification);
                }
            }
        }
        bail!("timed out waiting for management response {request_id}")
    }

    pub(super) fn wait_dut_sequence(
        &self,
        event: &str,
        sequence: u32,
        timeout: Duration,
    ) -> Result<SerialLine> {
        let marker = format!("@HIDSHIFT-E2E:{event},{sequence},");
        let deadline = Instant::now() + timeout;
        while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
            match self.lines.recv_timeout(remaining) {
                Ok(line) => {
                    if line.source == Source::Probe
                        && let Some(notification) = parse_probe_notification(&line.text)
                    {
                        self.observe_probe_notification(&notification);
                    }
                    if line.source == Source::Dut && line.text.contains(&marker) {
                        return Ok(line);
                    }
                }
                Err(RecvTimeoutError::Timeout) => break,
                Err(RecvTimeoutError::Disconnected) => {
                    bail!("serial readers disconnected while waiting for {marker}")
                }
            }
        }
        bail!("timed out waiting for {marker}")
    }

    pub(super) fn wait_transport_ready(&mut self, timeout: Duration) -> Result<()> {
        let deadline = Instant::now() + timeout;
        let mut attempt = 0u8;
        let mut last_error = None;
        while Instant::now() < deadline {
            // Change the key on every retry so a buffered notification from a
            // pre-persist connection cannot be mistaken for current transport.
            let key = 4 + attempt % 100;
            attempt = attempt.wrapping_add(1);
            self.send(E2eCommand::Keyboard {
                modifiers: 0,
                keys: [key, 0, 0, 0, 0, 0],
            })?;
            match self.await_notification_matching(
                "keyboard",
                &[0, 0, key, 0, 0, 0, 0, 0],
                Duration::from_secs(3),
            ) {
                Ok(_) => {
                    self.send(E2eCommand::Keyboard {
                        modifiers: 0,
                        keys: [0; 6],
                    })?;
                    match self.await_notification_matching(
                        "keyboard",
                        &[0; 8],
                        Duration::from_secs(3),
                    ) {
                        Ok(_) => return Ok(()),
                        Err(error) => last_error = Some(error.to_string()),
                    }
                }
                Err(error) => last_error = Some(error.to_string()),
            }
            thread::sleep(Duration::from_millis(250));
        }
        bail!(
            "BLE transport did not become ready: {}",
            last_error.as_deref().unwrap_or("no notification attempt")
        )
    }

    pub(super) fn await_notification(
        &self,
        kind: &str,
        expected: &[u8],
        timeout: Duration,
    ) -> Result<SerialLine> {
        self.await_notification_impl(kind, expected, timeout, true)
    }

    fn await_notification_matching(
        &self,
        kind: &str,
        expected: &[u8],
        timeout: Duration,
    ) -> Result<SerialLine> {
        self.await_notification_impl(kind, expected, timeout, false)
    }

    fn await_notification_impl(
        &self,
        kind: &str,
        expected: &[u8],
        timeout: Duration,
        fail_on_mismatch: bool,
    ) -> Result<SerialLine> {
        let deadline = Instant::now() + timeout;
        let mut last_probe_line = None;
        while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
            let line = match self.lines.recv_timeout(remaining) {
                Ok(line) => line,
                Err(RecvTimeoutError::Timeout) => break,
                Err(RecvTimeoutError::Disconnected) => {
                    bail!("serial readers disconnected while waiting for {kind} {expected:02x?}")
                }
            };
            if line.source == Source::Dut
                && (line.text.contains("runtime owner error")
                    || line.text.contains("runtime drive error")
                    || line.text.contains("notify failed")
                    || line.text.contains("@HIDSHIFT-E2E:ERROR")
                    || line.text.contains("@HIDSHIFT-E2E:NOTIFY"))
            {
                println!("Dut: {}", line.text);
            }
            if line.source != Source::Probe {
                continue;
            }
            last_probe_line = Some(line.text.clone());
            if let Some(notification) = parse_probe_notification(&line.text) {
                self.observe_probe_notification(&notification);
                if notification.kind == kind {
                    if notification.bytes == expected {
                        return Ok(line);
                    }
                    if fail_on_mismatch {
                        bail!(
                            "received unexpected {kind} report {:02x?}, expected {:02x?}",
                            notification.bytes,
                            expected
                        );
                    }
                }
            }
        }
        bail!(
            "timed out waiting for {kind} {expected:02x?}; last probe line: {}",
            last_probe_line.as_deref().unwrap_or("<none>")
        )
    }
}

fn parse_management_response(line: &str) -> Option<ManagementResponse> {
    let frame = &line[line.find("@HIDSHIFT:")?..];
    let bytes = decode_serial_response_line(frame.as_bytes())?;
    ManagementResponse::decode(&bytes).ok()
}

pub(super) trait DutReadinessHarness {
    fn send_hello(&mut self) -> Result<u32>;
    fn wait_hello_ack(&self, sequence: u32, timeout: Duration) -> Result<()>;
}

impl DutReadinessHarness for Harness {
    fn send_hello(&mut self) -> Result<u32> {
        self.send(E2eCommand::Hello).map(|(sequence, _)| sequence)
    }

    fn wait_hello_ack(&self, sequence: u32, timeout: Duration) -> Result<()> {
        self.wait_dut_sequence("QUEUED", sequence, timeout)
            .map(|_| ())
    }
}

pub(super) fn wait_for_dut_readiness<H: DutReadinessHarness>(
    harness: &mut H,
    timeout: Duration,
) -> Result<()> {
    let deadline = Instant::now() + timeout;
    let mut last_error = None;
    while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
        let sequence = harness.send_hello()?;
        match harness.wait_hello_ack(sequence, remaining.min(Duration::from_secs(1))) {
            Ok(()) => return Ok(()),
            Err(error) => last_error = Some(error.to_string()),
        }
        thread::sleep(Duration::from_millis(100));
    }
    bail!(
        "DUT serial management did not become ready: {}",
        last_error
            .as_deref()
            .unwrap_or("no Hello attempt completed")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    use hidshift::management::{ManagementResponsePayload, ManagementResult};

    struct ResettingDut {
        attempts: usize,
        failures_remaining: usize,
    }

    impl DutReadinessHarness for ResettingDut {
        fn send_hello(&mut self) -> Result<u32> {
            self.attempts += 1;
            Ok(self.attempts as u32)
        }

        fn wait_hello_ack(&self, _sequence: u32, _timeout: Duration) -> Result<()> {
            if self.attempts <= self.failures_remaining {
                bail!("DUT is still rebooting")
            }
            Ok(())
        }
    }

    #[test]
    fn dut_readiness_retries_only_idempotent_hello_after_serial_reset() {
        let mut dut = ResettingDut {
            attempts: 0,
            failures_remaining: 2,
        };

        wait_for_dut_readiness(&mut dut, Duration::from_secs(1)).unwrap();

        assert_eq!(dut.attempts, 3);
    }

    #[test]
    fn wired_management_response_parser_checks_protocol_bytes() {
        let expected = ManagementResponse {
            request_id: 9,
            result: ManagementResult::Ok,
            payload: ManagementResponsePayload::None,
        };
        let encoded = expected
            .encode()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        assert_eq!(
            parse_management_response(&format!("INFO - @HIDSHIFT:{encoded}")),
            Some(expected)
        );
    }

    #[test]
    fn dut_log_parser_extracts_controller_address() {
        assert_eq!(
            device_address_from_log("INFO - [host] Device Address 02:00:00:00:00:01\r\n"),
            Some("02:00:00:00:00:01".into())
        );
    }

    #[test]
    fn serial_log_boundary_tolerates_boot_noise_that_is_not_utf8() {
        assert_eq!(
            serial_line_text(b"\xffINFO - @HIDSHIFT-PROBE:READY,1\r\n"),
            "\u{fffd}INFO - @HIDSHIFT-PROBE:READY,1"
        );
    }
}
