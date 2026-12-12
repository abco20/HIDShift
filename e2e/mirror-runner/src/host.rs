use std::error::Error;
use std::time::{Duration, Instant};

use hidshift::e2e::E2ePacket;
use hidshift::e2e_mirror::{MirrorE2ePacket, OPCODE_HELLO};
use hidshift::management::{
    ManagementCommand, ManagementOutputTarget, ManagementResponsePayload, ManagementResult,
};
use hidshift_client::{
    ManagementClient,
    debug_serial::{SerialResponseDecoder, encode_serial_request},
};
use serialport::SerialPort;

pub(super) fn send_management_command(
    serial: &mut dyn SerialPort,
    client: &mut ManagementClient,
    command: ManagementCommand,
    name: &str,
) -> Result<(), Box<dyn Error>> {
    let pending = client
        .begin(command)
        .map_err(|error| format!("{name} request: {error:?}"))?;
    serial.write_all(&encode_serial_request(pending))?;
    let response = wait_management_response(serial, client, Duration::from_secs(5))?;
    if response.result != ManagementResult::Ok {
        return Err(format!("{name} failed: {:?}", response.result).into());
    }
    Ok(())
}

pub(super) fn wait_for_management_ready(
    serial: &mut dyn SerialPort,
    client: &mut ManagementClient,
    timeout: Duration,
) -> Result<(), Box<dyn Error>> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        let pending = client
            .begin(ManagementCommand::GetOutputTargetStatus)
            .map_err(|error| format!("management readiness request: {error:?}"))?;
        serial.write_all(&encode_serial_request(pending))?;
        match wait_management_response(serial, client, Duration::from_secs(1)) {
            Ok(response) if response.result == ManagementResult::Ok => return Ok(()),
            Ok(_) | Err(_) => {
                client.cancel();
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }
    Err("Host S3 management runtime did not become ready".into())
}

pub(super) fn output_target_status(
    serial: &mut dyn SerialPort,
    client: &mut ManagementClient,
) -> Result<hidshift::management::ManagementOutputTargetStatus, Box<dyn Error>> {
    let pending = client
        .begin(ManagementCommand::GetOutputTargetStatus)
        .map_err(|error| format!("GET_OUTPUT_TARGET_STATUS request: {error:?}"))?;
    serial.write_all(&encode_serial_request(pending))?;
    let response = wait_management_response(serial, client, Duration::from_secs(2))?;
    match (response.result, response.payload) {
        (ManagementResult::Ok, ManagementResponsePayload::OutputTargetStatus(status)) => Ok(status),
        (result, payload) => Err(format!(
            "GET_OUTPUT_TARGET_STATUS failed: result={result:?} payload={payload:?}"
        )
        .into()),
    }
}

pub(super) fn wait_for_wired_ready(
    serial: &mut dyn SerialPort,
    client: &mut ManagementClient,
    timeout: Duration,
) -> Result<(), Box<dyn Error>> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(status) = output_target_status(serial, client)
            && status.selected == ManagementOutputTarget::Wired
            && status.active == Some(ManagementOutputTarget::Wired)
            && status.wired_ready
        {
            return Ok(());
        }
        client.cancel();
        std::thread::sleep(Duration::from_millis(100));
    }
    Err("Wired target did not recover after Device S3 reset".into())
}

pub(super) fn send_mirror(
    serial: &mut dyn SerialPort,
    packet: MirrorE2ePacket,
) -> Result<(), Box<dyn Error>> {
    // Hardware-E2E packets can be much longer than ordinary management
    // requests. Pace them below the ESP32-S3 UART FIFO size so simultaneous
    // USB and log traffic cannot turn one burst into FifoOverflowed.
    for chunk in packet.encode_line().chunks(8) {
        serial.write_all(chunk)?;
        std::thread::sleep(Duration::from_millis(2));
    }
    serial.write_all(b"\n")?;
    Ok(())
}

pub(super) fn wait_for_mirror_ready(serial: &mut dyn SerialPort) -> Result<(), Box<dyn Error>> {
    let hello = MirrorE2ePacket::new(OPCODE_HELLO, 1, 0, 0, &[])
        .map_err(|error| format!("HELLO packet: {error:?}"))?;
    for _ in 0..8 {
        send_mirror(serial, hello)?;
        if wait_for_text(
            serial,
            b"@HIDSHIFT-MIRROR:READY,1,1",
            Duration::from_secs(1),
        )
        .is_ok()
        {
            return Ok(());
        }
    }
    Err("Host S3 did not answer Mirror E2E HELLO".into())
}

pub(super) fn send_normalized(
    serial: &mut dyn SerialPort,
    packet: E2ePacket,
) -> Result<(), Box<dyn Error>> {
    serial.write_all(&packet.encode_line())?;
    serial.write_all(b"\n")?;
    Ok(())
}

pub(super) fn wait_for_text(
    serial: &mut dyn SerialPort,
    expected: &[u8],
    timeout: Duration,
) -> Result<(), Box<dyn Error>> {
    wait_for_line_containing(serial, expected, timeout).map(|_| ())
}

fn wait_for_line_containing(
    serial: &mut dyn SerialPort,
    expected: &[u8],
    timeout: Duration,
) -> Result<String, Box<dyn Error>> {
    wait_serial_line(serial, expected, timeout, false)
}

pub(super) fn wait_for_measurement_line(
    serial: &mut dyn SerialPort,
    expected: &[u8],
    timeout: Duration,
) -> Result<String, Box<dyn Error>> {
    wait_serial_line(serial, expected, timeout, true)
}

fn is_host_reset_line(line: &[u8]) -> bool {
    [
        b"ESP-ROM:esp32s3".as_slice(),
        b"rst:0x",
        b"@HIDSHIFT-BRIDGE:BOOT,",
    ]
    .iter()
    .any(|marker| line.windows(marker.len()).any(|window| window == *marker))
}

fn wait_serial_line(
    serial: &mut dyn SerialPort,
    expected: &[u8],
    timeout: Duration,
    fail_on_reset: bool,
) -> Result<String, Box<dyn Error>> {
    let deadline = Instant::now() + timeout;
    let mut line = Vec::new();
    let mut byte = [0; 1];
    while Instant::now() < deadline {
        match serial.read(&mut byte) {
            Ok(1) if byte[0] == b'\n' || byte[0] == b'\r' => {
                if !line.is_empty() {
                    eprintln!("host: {}", String::from_utf8_lossy(&line));
                }
                if fail_on_reset && is_host_reset_line(&line) {
                    return Err(format!(
                        "Host S3 reset during Wired E2E while waiting for {} ({})",
                        String::from_utf8_lossy(expected),
                        String::from_utf8_lossy(&line),
                    )
                    .into());
                }
                if line
                    .windows(expected.len())
                    .any(|window| window == expected)
                {
                    return Ok(String::from_utf8_lossy(&line).into_owned());
                }
                line.clear();
            }
            Ok(1) if line.len() < 512 => line.push(byte[0]),
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::TimedOut => {}
            Err(error) => return Err(error.into()),
        }
    }
    Err(format!("timeout waiting for {}", String::from_utf8_lossy(expected)).into())
}

pub(super) fn wait_management_response(
    serial: &mut dyn SerialPort,
    client: &mut ManagementClient,
    timeout: Duration,
) -> Result<hidshift::management::ManagementResponse, Box<dyn Error>> {
    let deadline = Instant::now() + timeout;
    let mut decoder = SerialResponseDecoder::default();
    let mut bytes = [0; 128];
    while Instant::now() < deadline {
        match serial.read(&mut bytes) {
            Ok(length) => {
                eprint!("{}", String::from_utf8_lossy(&bytes[..length]));
                for response in decoder.push(&bytes[..length]) {
                    if let Some(response) = client
                        .accept_notification(&response)
                        .map_err(|error| format!("management response: {error:?}"))?
                    {
                        return Ok(response);
                    }
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::TimedOut => {}
            Err(error) => return Err(error.into()),
        }
    }
    Err("management response timeout".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn measurement_serial_detects_rom_reset_even_after_partial_sample() {
        let line = b"INFO @HIDSHIFT-E2E:WIRED_STAGES,7,6,808,abc\xffESP-ROM:esp32s3-20210327";
        assert!(is_host_reset_line(line));
        assert!(is_host_reset_line(b"host: rst:0x7 (TG0WDT_SYS_RST)"));
        assert!(!is_host_reset_line(
            b"INFO @HIDSHIFT-E2E:WIRED_STAGES,7,6,0,abcdef"
        ));
    }
}
