//! Minimal ESP32-S3 ROM exchange for the verified Super Mini update port.
use std::io::{self, Read};
use std::path::Path;
use std::time::{Duration, Instant};

use serialport::{ClearBuffer, SerialPort};

const SYNC: u8 = 0x08;
const WRITE_REG: u8 = 0x09;
const READ_REG: u8 = 0x0a;
const OPTION1: u32 = 0x6000_812c;
const FORCE_DOWNLOAD_BOOT: u32 = 1;

const SLIP_END: u8 = 0xc0;
const SLIP_ESC: u8 = 0xdb;

fn open(port: &Path) -> Result<Box<dyn SerialPort>, serialport::Error> {
    serialport::new(port.to_string_lossy(), 115_200)
        .timeout(Duration::from_millis(100))
        .preserve_dtr_on_open()
        .open()
}

pub(super) fn is_in_rom(port: &Path) -> bool {
    open(port).is_ok_and(|mut serial| sync(&mut *serial).is_ok())
}

pub(super) fn clear_force_download(port: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let mut serial = open(port)?;
    sync(&mut *serial)?;
    exchange(
        &mut *serial,
        WRITE_REG,
        &clear_command(),
        Duration::from_secs(2),
    )?;
    let value = exchange(
        &mut *serial,
        READ_REG,
        &OPTION1.to_le_bytes(),
        Duration::from_secs(2),
    )?;
    if value & FORCE_DOWNLOAD_BOOT != 0 {
        return Err("FORCE_DOWNLOAD_BOOT remained set after ROM WRITE_REG".into());
    }
    Ok(())
}

fn sync(serial: &mut dyn SerialPort) -> io::Result<()> {
    let _ = serial.clear(ClearBuffer::Input);
    let mut data = [0x55; 36];
    data[..4].copy_from_slice(&[0x07, 0x07, 0x12, 0x20]);
    exchange(serial, SYNC, &data, Duration::from_millis(700)).map(|_| ())
}

fn clear_command() -> [u8; 16] {
    let mut data = [0; 16];
    data[..4].copy_from_slice(&OPTION1.to_le_bytes());
    data[8..12].copy_from_slice(&FORCE_DOWNLOAD_BOOT.to_le_bytes());
    data
}

fn encode(command: u8, data: &[u8]) -> Vec<u8> {
    let [lo, hi] = (data.len() as u16).to_le_bytes();
    let header = [0, command, lo, hi, 0, 0, 0, 0];
    let mut packet = Vec::with_capacity(2 + header.len() + data.len());
    packet.push(SLIP_END);
    for &byte in header.iter().chain(data) {
        match byte {
            SLIP_END => packet.extend_from_slice(&[SLIP_ESC, 0xdc]),
            SLIP_ESC => packet.extend_from_slice(&[SLIP_ESC, 0xdd]),
            _ => packet.push(byte),
        }
    }
    packet.push(SLIP_END);
    packet
}

fn exchange(
    serial: &mut dyn SerialPort,
    command: u8,
    data: &[u8],
    timeout: Duration,
) -> io::Result<u32> {
    serial.write_all(&encode(command, data))?;
    serial.flush()?;
    receive(serial, command, timeout)
}

fn receive(serial: &mut (impl Read + ?Sized), command: u8, timeout: Duration) -> io::Result<u32> {
    let deadline = Instant::now() + timeout;
    let mut packet = Vec::new();
    let mut active = false;
    let mut escaped = false;
    while Instant::now() < deadline {
        let mut byte = [0];
        match serial.read(&mut byte) {
            Ok(0) => continue,
            Ok(_) => {}
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::TimedOut | io::ErrorKind::Interrupted
                ) =>
            {
                continue;
            }
            Err(error) => return Err(error),
        }
        if byte[0] == SLIP_END {
            if active
                && !escaped
                && let Some(result) = decode_response(&packet, command)
            {
                return result;
            }
            packet.clear();
            active = true;
            escaped = false;
        } else if active {
            match (escaped, byte[0]) {
                (true, 0xdc) => packet.push(SLIP_END),
                (true, 0xdd) => packet.push(SLIP_ESC),
                (true, _) => active = false,
                (false, SLIP_ESC) => {
                    escaped = true;
                    continue;
                }
                (false, value) => packet.push(value),
            }
            escaped = false;
            if packet.len() >= 128 {
                active = false;
            }
        }
    }
    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        format!("no ESP32-S3 ROM reply for command {command:#04x}"),
    ))
}

fn decode_response(packet: &[u8], command: u8) -> Option<io::Result<u32>> {
    let (&[1, reply, len_lo, len_hi, a, b, c, d], payload) = packet.split_first_chunk::<8>()?
    else {
        return None;
    };
    if reply != command || payload.len() != usize::from(u16::from_le_bytes([len_lo, len_hi])) {
        return None;
    }
    let (_, &[status, detail, _, _]) = payload.split_last_chunk::<4>()?;
    Some(if status == 0 {
        Ok(u32::from_le_bytes([a, b, c, d]))
    } else {
        Err(io::Error::other(format!(
            "ROM command {command:#04x} failed ({status:#04x}, {detail:#04x})"
        )))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_reg_masks_only_force_download_bit_and_slip_escapes() {
        assert_eq!(
            encode(WRITE_REG, &clear_command()),
            [
                0xc0, 0, 9, 16, 0, 0, 0, 0, 0, 0x2c, 0x81, 0, 0x60, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0,
                0, 0, 0xc0,
            ]
        );
        assert_eq!(
            &encode(SYNC, &[0xc0, 0xdb])[9..],
            &[0xdb, 0xdc, 0xdb, 0xdd, 0xc0]
        );
    }

    #[test]
    fn response_ignores_other_commands_and_checks_rom_status() {
        let response = [
            0xc0, 1, SYNC, 4, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xc0, 0xc0, 1, READ_REG, 4, 0, 0xdb, 0xdc,
            0xdb, 0xdd, 0, 0, 0, 0, 0, 0, 0xc0,
        ];
        assert_eq!(
            receive(&mut &response[..], READ_REG, Duration::from_secs(1)).unwrap(),
            0xdbc0
        );
        assert!(
            decode_response(&[1, WRITE_REG, 4, 0, 0, 0, 0, 0, 1, 5, 0, 0], WRITE_REG)
                .unwrap()
                .is_err()
        );
        assert!(decode_response(&[1, WRITE_REG, 2, 0, 0, 0, 0, 0, 0, 0], WRITE_REG).is_none());
    }
}
