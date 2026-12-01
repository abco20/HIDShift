//! Fixed-size, allocation-free protocol used by the hardware E2E harness.
//!
//! This protocol deliberately enters at the normalized input-frame boundary. It
//! does not pretend to test USB enumeration or HID descriptor parsing.

use crate::ids::{DeviceId, InterfaceId};
use crate::input::{
    ConsumerFrame, ConsumerUsage, InputFrame, KeyUsage, KeyboardFrame, ModifierState, MouseButtons,
    MouseFrame, MouseMovement, StandardInputFrame,
};
pub const E2E_PROTOCOL_VERSION: u8 = 1;
pub const E2E_PACKET_LEN: usize = 20;
pub const E2E_LINE_PREFIX: &[u8] = b"@HIDSHIFT-E2E:";
pub const E2E_LINE_LEN: usize = E2E_LINE_PREFIX.len() + E2E_PACKET_LEN * 2;
/// Raw little-endian HCI address used by the dedicated test probe.
pub const E2E_PROBE_BLE_ADDRESS_RAW: [u8; 6] = [0x01, 0xe2, 0xe2, 0xe2, 0xe2, 0xc2];

/// Restricts fresh host-1 pairing to the receiver selected by the E2E image.
/// Production firmware never calls this policy.
pub fn primary_pairing_peer_allowed(
    linux_only: bool,
    peer_address: [u8; 6],
    linux_address: Option<[u8; 6]>,
) -> bool {
    if linux_only {
        matches!(linux_address, Some(address) if address == peer_address)
    } else {
        peer_address == E2E_PROBE_BLE_ADDRESS_RAW
    }
}

/// Compact identity for correlating the stages of one measured outbound PDU.
/// Zero is reserved for the unarmed state used by firmware telemetry.
pub fn tx_pdu_fingerprint(pdu: &[u8]) -> u32 {
    let att_opcode = pdu.get(4).copied().unwrap_or(0);
    let handle_low = pdu.get(5).copied().unwrap_or(0);
    let handle_high = pdu.get(6).copied().unwrap_or(0);
    let fingerprint = ((pdu.len() as u32) << 24)
        | (u32::from(att_opcode) << 16)
        | (u32::from(handle_high) << 8)
        | u32::from(handle_low);
    if fingerprint == 0 { 1 } else { fingerprint }
}

const OP_HELLO: u8 = 0x01;
const OP_RELEASE_ALL: u8 = 0x02;
const OP_READ_TIMESTAMP: u8 = 0x03;
#[cfg(feature = "dual-s3-wired")]
const OP_READ_WIRED_LATENCY: u8 = 0x04;
#[cfg(feature = "dual-s3-wired")]
const OP_SET_WIRED_RUNTIME_PATH: u8 = 0x05;
#[cfg(feature = "dual-s3-wired")]
const OP_SET_WIRED_ASYNC_UART: u8 = 0x07;
#[cfg(feature = "dual-s3-wired")]
pub const WIRED_LATENCY_REPORTS_MAX: u16 = 1_000;
#[cfg(feature = "dual-s3-wired")]
pub const WIRED_STAGE_SATURATED: u16 = u16::MAX;

#[cfg(feature = "dual-s3-wired")]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WiredInputTrace {
    pub sequence: u32,
    pub index: u16,
    pub ingress_us: u64,
    pub input_wait_us: u16,
    pub input_processing_us: u16,
    pub runtime_depth: u8,
    pub uart_depth: u8,
    pub fast_path: bool,
}

#[cfg(feature = "dual-s3-wired")]
impl WiredInputTrace {
    pub const fn new(sequence: u32, index: u16, ingress_us: u64, runtime_depth: u8) -> Self {
        Self {
            sequence,
            index,
            ingress_us,
            input_wait_us: 0,
            input_processing_us: 0,
            runtime_depth,
            uart_depth: 0,
            fast_path: false,
        }
    }

    pub fn input_processed(
        &mut self,
        start_us: u64,
        done_us: u64,
        uart_depth: u8,
        fast_path: bool,
    ) {
        self.input_wait_us = wired_delta(self.ingress_us, start_us);
        self.input_processing_us = wired_delta(start_us, done_us);
        self.uart_depth = uart_depth;
        self.fast_path = fast_path;
    }

    pub fn complete(
        self,
        dequeued_us: u64,
        fifo_us: u64,
        echo_us: u64,
        device: crate::interchip::usb_input::UsbCompletionTiming,
        uart_write_async_us: Option<u16>,
    ) -> WiredLatencySample {
        let processed_us =
            self.ingress_us + u64::from(self.input_wait_us) + u64::from(self.input_processing_us);
        WiredLatencySample {
            stages_us: [
                self.input_wait_us,
                self.input_processing_us,
                wired_delta(processed_us, dequeued_us),
                wired_delta(dequeued_us, fifo_us),
                wired_delta(fifo_us, echo_us),
            ],
            depths: [self.runtime_depth, self.uart_depth, device.pending],
            path: if self.fast_path { 2 } else { 1 },
            uart_write_async_us: uart_write_async_us.unwrap_or(WIRED_STAGE_SATURATED),
            device_queue_to_write_us: device.queue_to_write_us,
            device_write_to_xfrc_us: device.write_to_xfrc_us,
        }
    }
}

#[cfg(feature = "dual-s3-wired")]
fn wired_delta(from: u64, to: u64) -> u16 {
    to.checked_sub(from)
        .and_then(|delta| u16::try_from(delta).ok())
        .unwrap_or(WIRED_STAGE_SATURATED)
}

#[cfg(feature = "dual-s3-wired")]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct WiredLatencySample {
    pub stages_us: [u16; 5],
    pub depths: [u8; 3],
    // 0 is an unfilled sample, 1 is the runtime path, 2 is the fast path.
    pub path: u8,
    // Saturation sentinel indicates that no asynchronous write was needed.
    pub uart_write_async_us: u16,
    pub device_queue_to_write_us: u16,
    pub device_write_to_xfrc_us: u16,
}

#[cfg(feature = "dual-s3-wired")]
impl WiredLatencySample {
    pub const SERIAL_LEN: usize = 25;

    // Fixed-width ASCII85 blocks keep UART0 output short while preserving
    // every sample, including missing completions and saturated deltas.
    pub fn encode_serial(self) -> [u8; Self::SERIAL_LEN] {
        let mut words = [0; 20];
        let timings = [
            self.stages_us[0],
            self.stages_us[1],
            self.stages_us[2],
            self.stages_us[3],
            self.stages_us[4],
            self.uart_write_async_us,
            self.device_queue_to_write_us,
            self.device_write_to_xfrc_us,
        ];
        for (word, value) in words.chunks_exact_mut(2).zip(timings) {
            word.copy_from_slice(&value.to_le_bytes());
        }
        words[16..19].copy_from_slice(&self.depths);
        words[19] = self.path;
        let mut encoded = [0; Self::SERIAL_LEN];
        for (word, digits) in words
            .as_chunks::<4>()
            .0
            .iter()
            .zip(encoded.chunks_exact_mut(5))
        {
            let mut value = u32::from_be_bytes(*word);
            for digit in digits.iter_mut().rev() {
                *digit = b'!' + (value % 85) as u8;
                value /= 85;
            }
        }
        encoded
    }

    pub fn decode_serial(encoded: &[u8]) -> Option<Self> {
        if encoded.len() != Self::SERIAL_LEN {
            return None;
        }
        let mut words = [0u8; 20];
        for (digits, word) in encoded.chunks_exact(5).zip(words.chunks_exact_mut(4)) {
            let mut value = 0u32;
            for &digit in digits {
                if !(b'!'..=b'u').contains(&digit) {
                    return None;
                }
                value = value
                    .checked_mul(85)?
                    .checked_add(u32::from(digit - b'!'))?;
            }
            word.copy_from_slice(&value.to_be_bytes());
        }
        let timing = |index: usize| u16::from_le_bytes(words.as_chunks::<2>().0[index]);
        (words[19] <= 2).then(|| Self {
            stages_us: core::array::from_fn(timing),
            depths: [words[16], words[17], words[18]],
            path: words[19],
            uart_write_async_us: timing(5),
            device_queue_to_write_us: timing(6),
            device_write_to_xfrc_us: timing(7),
        })
    }
}
const OP_KEYBOARD: u8 = 0x10;
const OP_MOUSE: u8 = 0x11;
const OP_CONSUMER: u8 = 0x12;
const OP_MOUSE_STREAM: u8 = 0x13;

const TEST_DEVICE_ID: DeviceId = DeviceId(0xfe);
const TEST_INTERFACE_ID: InterfaceId = InterfaceId(0xfe);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct E2ePacket {
    pub sequence: u32,
    pub command: E2eCommand,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum E2eCommand {
    Hello,
    ReadTimestamp {
        target_sequence: u32,
    },
    #[cfg(feature = "dual-s3-wired")]
    ReadWiredLatency {
        input_sequence: u32,
        reports: u16,
    },
    #[cfg(feature = "dual-s3-wired")]
    SetWiredRuntimePath {
        enabled: bool,
    },
    #[cfg(feature = "dual-s3-wired")]
    SetWiredAsyncUart {
        enabled: bool,
    },
    ReleaseAll,
    Keyboard {
        modifiers: u8,
        keys: [u8; 6],
    },
    Mouse {
        buttons: u8,
        x: i16,
        y: i16,
        wheel: i8,
        pan: i8,
    },
    MouseStream {
        reports: u16,
        interval_us: u16,
        x: i16,
        y: i16,
    },
    Consumer {
        usage: u16,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum E2eProtocolError {
    InvalidLength,
    InvalidPrefix,
    InvalidHex,
    UnsupportedVersion,
    UnknownCommand,
    InvalidPayload,
    InvalidChecksum,
}

impl E2ePacket {
    /// Only handshake packets need a UART acknowledgement from the DUT.
    ///
    /// Input packets deliberately avoid synchronous logging because UART log
    /// output is slow enough to perturb the latency being measured.
    pub const fn requests_acknowledgement(self) -> bool {
        matches!(self.command, E2eCommand::Hello)
    }

    pub const fn carries_input(self) -> bool {
        matches!(
            self.command,
            E2eCommand::ReleaseAll
                | E2eCommand::Keyboard { .. }
                | E2eCommand::Mouse { .. }
                | E2eCommand::MouseStream { .. }
                | E2eCommand::Consumer { .. }
        )
    }

    pub fn encode(self) -> [u8; E2E_PACKET_LEN] {
        let mut bytes = [0; E2E_PACKET_LEN];
        bytes[0] = E2E_PROTOCOL_VERSION;
        bytes[2..6].copy_from_slice(&self.sequence.to_le_bytes());
        match self.command {
            E2eCommand::Hello => bytes[1] = OP_HELLO,
            E2eCommand::ReadTimestamp { target_sequence } => {
                bytes[1] = OP_READ_TIMESTAMP;
                bytes[6..10].copy_from_slice(&target_sequence.to_le_bytes());
            }
            #[cfg(feature = "dual-s3-wired")]
            E2eCommand::ReadWiredLatency {
                input_sequence,
                reports,
            } => {
                bytes[1] = OP_READ_WIRED_LATENCY;
                bytes[6..10].copy_from_slice(&input_sequence.to_le_bytes());
                bytes[10..12].copy_from_slice(&reports.to_le_bytes());
            }
            #[cfg(feature = "dual-s3-wired")]
            E2eCommand::SetWiredRuntimePath { enabled } => {
                bytes[1] = OP_SET_WIRED_RUNTIME_PATH;
                bytes[6] = u8::from(enabled);
            }
            #[cfg(feature = "dual-s3-wired")]
            E2eCommand::SetWiredAsyncUart { enabled } => {
                bytes[1] = OP_SET_WIRED_ASYNC_UART;
                bytes[6] = u8::from(enabled);
            }
            E2eCommand::ReleaseAll => bytes[1] = OP_RELEASE_ALL,
            E2eCommand::Keyboard { modifiers, keys } => {
                bytes[1] = OP_KEYBOARD;
                bytes[6] = modifiers;
                bytes[7..13].copy_from_slice(&keys);
            }
            E2eCommand::Mouse {
                buttons,
                x,
                y,
                wheel,
                pan,
            } => {
                bytes[1] = OP_MOUSE;
                bytes[6] = buttons;
                bytes[7..9].copy_from_slice(&x.to_le_bytes());
                bytes[9..11].copy_from_slice(&y.to_le_bytes());
                bytes[11] = wheel as u8;
                bytes[12] = pan as u8;
            }
            E2eCommand::Consumer { usage } => {
                bytes[1] = OP_CONSUMER;
                bytes[6..8].copy_from_slice(&usage.to_le_bytes());
            }
            E2eCommand::MouseStream {
                reports,
                interval_us,
                x,
                y,
            } => {
                bytes[1] = OP_MOUSE_STREAM;
                bytes[6..8].copy_from_slice(&reports.to_le_bytes());
                bytes[8..10].copy_from_slice(&interval_us.to_le_bytes());
                bytes[10..12].copy_from_slice(&x.to_le_bytes());
                bytes[12..14].copy_from_slice(&y.to_le_bytes());
            }
        }
        let checksum = crc16_ccitt_false(&bytes[..E2E_PACKET_LEN - 2]);
        bytes[E2E_PACKET_LEN - 2..].copy_from_slice(&checksum.to_le_bytes());
        bytes
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, E2eProtocolError> {
        if bytes.len() != E2E_PACKET_LEN {
            return Err(E2eProtocolError::InvalidLength);
        }
        let expected = u16::from_le_bytes([bytes[E2E_PACKET_LEN - 2], bytes[E2E_PACKET_LEN - 1]]);
        if crc16_ccitt_false(&bytes[..E2E_PACKET_LEN - 2]) != expected {
            return Err(E2eProtocolError::InvalidChecksum);
        }
        if bytes[0] != E2E_PROTOCOL_VERSION {
            return Err(E2eProtocolError::UnsupportedVersion);
        }
        let sequence = u32::from_le_bytes([bytes[2], bytes[3], bytes[4], bytes[5]]);
        let command = match bytes[1] {
            OP_HELLO => E2eCommand::Hello,
            OP_READ_TIMESTAMP => E2eCommand::ReadTimestamp {
                target_sequence: u32::from_le_bytes([bytes[6], bytes[7], bytes[8], bytes[9]]),
            },
            #[cfg(feature = "dual-s3-wired")]
            OP_READ_WIRED_LATENCY => E2eCommand::ReadWiredLatency {
                input_sequence: u32::from_le_bytes([bytes[6], bytes[7], bytes[8], bytes[9]]),
                reports: u16::from_le_bytes([bytes[10], bytes[11]]),
            },
            #[cfg(feature = "dual-s3-wired")]
            OP_SET_WIRED_RUNTIME_PATH if bytes[6] <= 1 => E2eCommand::SetWiredRuntimePath {
                enabled: bytes[6] != 0,
            },
            #[cfg(feature = "dual-s3-wired")]
            OP_SET_WIRED_ASYNC_UART if bytes[6] <= 1 => E2eCommand::SetWiredAsyncUart {
                enabled: bytes[6] != 0,
            },
            OP_RELEASE_ALL => E2eCommand::ReleaseAll,
            OP_KEYBOARD => E2eCommand::Keyboard {
                modifiers: bytes[6],
                keys: [
                    bytes[7], bytes[8], bytes[9], bytes[10], bytes[11], bytes[12],
                ],
            },
            OP_MOUSE => E2eCommand::Mouse {
                buttons: bytes[6],
                x: i16::from_le_bytes([bytes[7], bytes[8]]),
                y: i16::from_le_bytes([bytes[9], bytes[10]]),
                wheel: bytes[11] as i8,
                pan: bytes[12] as i8,
            },
            OP_CONSUMER => E2eCommand::Consumer {
                usage: u16::from_le_bytes([bytes[6], bytes[7]]),
            },
            OP_MOUSE_STREAM => E2eCommand::MouseStream {
                reports: u16::from_le_bytes([bytes[6], bytes[7]]),
                interval_us: u16::from_le_bytes([bytes[8], bytes[9]]),
                x: i16::from_le_bytes([bytes[10], bytes[11]]),
                y: i16::from_le_bytes([bytes[12], bytes[13]]),
            },
            _ => return Err(E2eProtocolError::UnknownCommand),
        };
        Ok(Self { sequence, command })
    }

    pub fn decode_line(line: &[u8]) -> Result<Self, E2eProtocolError> {
        if line.len() != E2E_LINE_LEN {
            return Err(E2eProtocolError::InvalidLength);
        }
        if !line.starts_with(E2E_LINE_PREFIX) {
            return Err(E2eProtocolError::InvalidPrefix);
        }
        let encoded = &line[E2E_LINE_PREFIX.len()..];
        let mut bytes = [0; E2E_PACKET_LEN];
        for (index, output) in bytes.iter_mut().enumerate() {
            let high = hex_nibble(encoded[index * 2]).ok_or(E2eProtocolError::InvalidHex)?;
            let low = hex_nibble(encoded[index * 2 + 1]).ok_or(E2eProtocolError::InvalidHex)?;
            *output = (high << 4) | low;
        }
        Self::decode(&bytes)
    }

    pub fn encode_line(self) -> [u8; E2E_LINE_LEN] {
        let mut line = [0; E2E_LINE_LEN];
        line[..E2E_LINE_PREFIX.len()].copy_from_slice(E2E_LINE_PREFIX);
        for (index, byte) in self.encode().iter().copied().enumerate() {
            line[E2E_LINE_PREFIX.len() + index * 2] = hex_digit(byte >> 4);
            line[E2E_LINE_PREFIX.len() + index * 2 + 1] = hex_digit(byte & 0x0f);
        }
        line
    }

    pub fn input_frames(self) -> Result<[Option<InputFrame>; 3], E2eProtocolError> {
        let standard = |keyboard, mouse, consumer| {
            InputFrame::Standard(StandardInputFrame {
                device_id: TEST_DEVICE_ID,
                interface_id: TEST_INTERFACE_ID,
                keyboard,
                mouse,
                consumer,
            })
        };
        match self.command {
            E2eCommand::Hello | E2eCommand::ReadTimestamp { .. } => Ok([None, None, None]),
            #[cfg(feature = "dual-s3-wired")]
            E2eCommand::ReadWiredLatency { .. }
            | E2eCommand::SetWiredRuntimePath { .. }
            | E2eCommand::SetWiredAsyncUart { .. } => Ok([None, None, None]),
            E2eCommand::ReleaseAll => Ok([
                Some(standard(
                    Some(KeyboardFrame::new(ModifierState::empty())),
                    None,
                    None,
                )),
                Some(standard(
                    None,
                    Some(MouseFrame {
                        buttons: MouseButtons::empty(),
                        movement: MouseMovement::neutral(),
                    }),
                    None,
                )),
                Some(standard(None, None, Some(ConsumerFrame { active: None }))),
            ]),
            E2eCommand::Keyboard { modifiers, keys } => {
                let mut frame = KeyboardFrame::new(ModifierState::from_bits_truncate(modifiers));
                for key in keys.into_iter().filter(|key| *key != 0) {
                    frame
                        .push_key(KeyUsage(key))
                        .map_err(|_| E2eProtocolError::InvalidPayload)?;
                }
                Ok([Some(standard(Some(frame), None, None)), None, None])
            }
            E2eCommand::Mouse {
                buttons,
                x,
                y,
                wheel,
                pan,
            } => Ok([
                Some(standard(
                    None,
                    Some(MouseFrame {
                        buttons: MouseButtons::from_bits_truncate(buttons),
                        movement: MouseMovement { x, y, wheel, pan },
                    }),
                    None,
                )),
                None,
                None,
            ]),
            E2eCommand::MouseStream { x, y, .. } => Ok([
                Some(standard(
                    None,
                    Some(MouseFrame {
                        buttons: MouseButtons::empty(),
                        movement: MouseMovement {
                            x,
                            y,
                            wheel: 0,
                            pan: 0,
                        },
                    }),
                    None,
                )),
                None,
                None,
            ]),
            E2eCommand::Consumer { usage } => Ok([
                Some(standard(
                    None,
                    None,
                    Some(ConsumerFrame {
                        active: (usage != 0).then_some(ConsumerUsage(usage)),
                    }),
                )),
                None,
                None,
            ]),
        }
    }
}

const fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

const fn hex_digit(value: u8) -> u8 {
    if value < 10 {
        b'0' + value
    } else {
        b'A' + value - 10
    }
}

pub fn crc16_ccitt_false(bytes: &[u8]) -> u16 {
    crate::checksum::crc16_ccitt_false(bytes)
}

#[cfg(test)]
mod tests {
    #[cfg(feature = "dual-s3-wired")]
    #[test]
    fn wired_sample_serial_codec_preserves_all_fields_and_rejects_malformed_values() {
        let sample = WiredLatencySample {
            stages_us: [1, 3, 7, 16000, 20_000],
            depths: [16, 32, 4],
            path: 2,
            uart_write_async_us: WIRED_STAGE_SATURATED,
            device_queue_to_write_us: 7,
            device_write_to_xfrc_us: 998,
        };
        let mut encoded = sample.encode_serial();
        assert_eq!(WiredLatencySample::decode_serial(&encoded), Some(sample));
        encoded[3] = b'z';
        assert_eq!(WiredLatencySample::decode_serial(&encoded), None);
        encoded[..5].fill(b'u'); // Would overflow a 32-bit ASCII85 word.
        assert_eq!(WiredLatencySample::decode_serial(&encoded), None);
        assert_eq!(
            WiredLatencySample::decode_serial(
                &WiredLatencySample { path: 3, ..sample }.encode_serial()
            ),
            None
        );
        assert_eq!(WiredLatencySample::decode_serial(&encoded[..12]), None);
    }
    use super::*;

    #[test]
    fn protocol_stays_at_initial_version_during_early_development() {
        assert_eq!(E2E_PROTOCOL_VERSION, 1);
    }

    fn commands() -> [E2eCommand; 7] {
        [
            E2eCommand::Hello,
            E2eCommand::ReadTimestamp {
                target_sequence: 0x1234_5678,
            },
            E2eCommand::ReleaseAll,
            E2eCommand::Keyboard {
                modifiers: 0x22,
                keys: [4, 5, 6, 0, 0, 0],
            },
            E2eCommand::Mouse {
                buttons: 3,
                x: -1234,
                y: 2048,
                wheel: -2,
                pan: 3,
            },
            E2eCommand::Consumer { usage: 0x00e9 },
            E2eCommand::MouseStream {
                reports: 1_000,
                interval_us: 1_000,
                x: 200,
                y: -200,
            },
        ]
    }

    #[test]
    fn only_hello_requests_a_synchronous_acknowledgement() {
        for command in commands() {
            let packet = E2ePacket {
                sequence: 7,
                command,
            };
            assert_eq!(
                packet.requests_acknowledgement(),
                matches!(command, E2eCommand::Hello)
            );
        }
    }

    #[test]
    fn timestamp_query_is_not_an_input_event() {
        for command in commands() {
            let packet = E2ePacket {
                sequence: 7,
                command,
            };
            assert_eq!(
                packet.carries_input(),
                !matches!(
                    command,
                    E2eCommand::Hello | E2eCommand::ReadTimestamp { .. }
                )
            );
        }
    }

    #[test]
    fn every_command_round_trips_binary_and_uart_line() {
        for (index, command) in commands().into_iter().enumerate() {
            let packet = E2ePacket {
                sequence: 0x1020_3040 + index as u32,
                command,
            };
            assert_eq!(E2ePacket::decode(&packet.encode()), Ok(packet));
            assert_eq!(E2ePacket::decode_line(&packet.encode_line()), Ok(packet));
        }
    }

    #[cfg(feature = "dual-s3-wired")]
    #[test]
    fn wired_latency_query_round_trips_without_injecting_a_report() {
        let packet = E2ePacket {
            sequence: 11,
            command: E2eCommand::ReadWiredLatency {
                input_sequence: 10,
                reports: WIRED_LATENCY_REPORTS_MAX,
            },
        };
        assert_eq!(E2ePacket::decode_line(&packet.encode_line()), Ok(packet));
        assert_eq!(packet.input_frames(), Ok([None, None, None]));
    }

    #[cfg(feature = "dual-s3-wired")]
    #[test]
    fn wired_stages_are_deltas_from_one_clock_and_keep_queue_depths() {
        let device = crate::interchip::usb_input::UsbCompletionTiming {
            pending: 6,
            queue_to_write_us: 14,
            write_to_xfrc_us: 471,
        };
        let mut trace = WiredInputTrace::new(1, 7, 1_000, 4);
        trace.input_processed(1_030, 1_080, 5, true);
        let sample = trace.complete(1_100, 1_115, 1_700, device, Some(3));
        assert_eq!(sample.stages_us, [30, 50, 20, 15, 585]);
        assert_eq!(sample.depths, [4, 5, 6]);
        assert_eq!(sample.path, 2);
        assert_eq!(sample.device_queue_to_write_us, 14);
        assert_eq!(sample.device_write_to_xfrc_us, 471);
        assert_eq!(
            trace.complete(1_100, 1_115, 80_000, device, None).stages_us[4],
            WIRED_STAGE_SATURATED
        );
    }

    #[test]
    fn corruption_and_non_e2e_logs_are_rejected() {
        let packet = E2ePacket {
            sequence: 1,
            command: E2eCommand::Hello,
        };
        let mut encoded = packet.encode();
        encoded[6] ^= 1;
        assert_eq!(
            E2ePacket::decode(&encoded),
            Err(E2eProtocolError::InvalidChecksum)
        );
        assert_eq!(
            E2ePacket::decode_line(b"firmware: unrelated log"),
            Err(E2eProtocolError::InvalidLength)
        );
    }

    #[test]
    fn packets_convert_at_the_normalized_input_boundary() {
        let packet = E2ePacket {
            sequence: 9,
            command: E2eCommand::Keyboard {
                modifiers: ModifierState::LEFT_SHIFT.bits(),
                keys: [4, 5, 0, 0, 0, 0],
            },
        };
        let frames = packet.input_frames().unwrap();
        let Some(InputFrame::Standard(frame)) = &frames[0] else {
            panic!("keyboard frame missing")
        };
        let keyboard = frame.keyboard.as_ref().unwrap();
        assert_eq!(keyboard.modifiers, ModifierState::LEFT_SHIFT);
        assert_eq!(keyboard.keys_down(), &[KeyUsage(4), KeyUsage(5)]);
    }

    #[test]
    fn release_all_clears_keyboard_mouse_and_consumer_domains() {
        let frames = E2ePacket {
            sequence: 10,
            command: E2eCommand::ReleaseAll,
        }
        .input_frames()
        .unwrap();
        assert!(frames.iter().all(Option::is_some));
    }

    #[test]
    fn tx_fingerprint_correlates_one_pdu_without_using_zero_sentinel() {
        let keyboard = [11, 0, 4, 0, 0x1b, 0x12, 0, 0, 0, 4, 0, 0, 0, 0, 0];
        let management = [7, 0, 4, 0, 0x1b, 0x20, 0, 3, 0, 0, 0];

        assert_ne!(tx_pdu_fingerprint(&keyboard), 0);
        assert_ne!(
            tx_pdu_fingerprint(&keyboard),
            tx_pdu_fingerprint(&management)
        );
        assert_eq!(tx_pdu_fingerprint(&keyboard), tx_pdu_fingerprint(&keyboard));
    }

    #[test]
    fn primary_pairing_selects_probe_or_linux_without_accepting_another_peer() {
        let linux = [1, 0, 0, 0, 0, 2];
        let other = [1, 2, 3, 4, 5, 6];

        assert!(primary_pairing_peer_allowed(
            false,
            E2E_PROBE_BLE_ADDRESS_RAW,
            Some(linux)
        ));
        assert!(!primary_pairing_peer_allowed(false, linux, Some(linux)));
        assert!(primary_pairing_peer_allowed(true, linux, Some(linux)));
        assert!(!primary_pairing_peer_allowed(true, other, Some(linux)));
        assert!(!primary_pairing_peer_allowed(true, linux, None));
    }
}
