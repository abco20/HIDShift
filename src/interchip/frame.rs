use heapless::Vec;

use crate::checksum::crc16_ccitt_false;

pub const LINK_BAUD: u32 = 5_000_000;
pub const LINK_PROTOCOL_VERSION: u8 = 2;
pub const LINK_LOSS_TIMEOUT_MS: u64 = 1_500;
pub const HEARTBEAT_INTERVAL_MS: u64 = 500;
pub const LINK_PAYLOAD_CAPACITY: usize = 108;
const HEADER_LEN: usize = 15;
const BODY_CAPACITY: usize = HEADER_LEN + LINK_PAYLOAD_CAPACITY + 2;
// COBS adds one byte for these lengths. A delimiter at both ends lets the
// next frame recover even when a preceding frame lost its last delimiter.
pub const LINK_FRAME_CAPACITY: usize = BODY_CAPACITY + 3;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LinkFrameHeader {
    pub version: u8,
    pub session_id: u32,
    pub ack_session: u32,
    pub tx_sequence: u16,
    pub cumulative_ack: u16,
    payload_len: u8,
    pub record_count: u8,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LinkFrame {
    pub header: LinkFrameHeader,
    payload: [u8; LINK_PAYLOAD_CAPACITY],
}

impl LinkFrame {
    pub const fn empty(session_id: u32) -> Self {
        Self {
            header: LinkFrameHeader {
                version: LINK_PROTOCOL_VERSION,
                session_id,
                ack_session: 0,
                tx_sequence: 0,
                cumulative_ack: 0,
                payload_len: 0,
                record_count: 0,
            },
            payload: [0; LINK_PAYLOAD_CAPACITY],
        }
    }

    pub(crate) fn set_payload(
        &mut self,
        payload: &[u8],
        record_count: u8,
    ) -> Result<(), LinkFrameError> {
        let slot = self
            .payload
            .get_mut(..payload.len())
            .ok_or(LinkFrameError::InvalidLength)?;
        slot.copy_from_slice(payload);
        self.header.payload_len = payload.len() as u8;
        self.header.record_count = record_count;
        Ok(())
    }

    pub fn encode(&self) -> Result<Vec<u8, LINK_FRAME_CAPACITY>, LinkFrameError> {
        let payload_len = self.header.payload_len as usize;
        if payload_len > LINK_PAYLOAD_CAPACITY {
            return Err(LinkFrameError::InvalidLength);
        }
        if self.header.tx_sequence == 0 && (payload_len != 0 || self.header.record_count != 0) {
            return Err(LinkFrameError::SequenceZeroHasPayload);
        }
        let mut body = [0; BODY_CAPACITY];
        body[0] = self.header.version;
        body[1..5].copy_from_slice(&self.header.session_id.to_le_bytes());
        body[5..9].copy_from_slice(&self.header.ack_session.to_le_bytes());
        body[9..11].copy_from_slice(&self.header.tx_sequence.to_le_bytes());
        body[11..13].copy_from_slice(&self.header.cumulative_ack.to_le_bytes());
        body[13] = self.header.payload_len;
        body[14] = self.header.record_count;
        let end = HEADER_LEN + payload_len;
        body[HEADER_LEN..end].copy_from_slice(self.payload());
        let crc = crc16_ccitt_false(&body[..end]).to_le_bytes();
        body[end..end + 2].copy_from_slice(&crc);
        let encoded = crate::cobs::encode::<LINK_FRAME_CAPACITY>(&body[..end + 2])
            .map_err(|_| LinkFrameError::InvalidLength)?;
        let mut wire = Vec::new();
        wire.push(0).map_err(|_| LinkFrameError::InvalidLength)?;
        wire.extend_from_slice(&encoded)
            .map_err(|_| LinkFrameError::InvalidLength)?;
        wire.push(0).map_err(|_| LinkFrameError::InvalidLength)?;
        Ok(wire)
    }

    fn decode(encoded: &[u8]) -> Result<Self, LinkFrameError> {
        let body = crate::cobs::decode::<BODY_CAPACITY>(encoded)
            .map_err(|_| LinkFrameError::MalformedEncoding)?;
        if body.len() < HEADER_LEN + 2 || body.len() != HEADER_LEN + usize::from(body[13]) + 2 {
            return Err(LinkFrameError::InvalidLength);
        }
        let end = body.len() - 2;
        if crc16_ccitt_false(&body[..end]) != u16::from_le_bytes([body[end], body[end + 1]]) {
            return Err(LinkFrameError::CrcMismatch);
        }
        if body[0] != LINK_PROTOCOL_VERSION {
            return Err(LinkFrameError::UnsupportedVersion);
        }
        let mut frame = Self::empty(u32::from_le_bytes([body[1], body[2], body[3], body[4]]));
        frame.header.ack_session = u32::from_le_bytes([body[5], body[6], body[7], body[8]]);
        frame.header.tx_sequence = u16::from_le_bytes([body[9], body[10]]);
        frame.header.cumulative_ack = u16::from_le_bytes([body[11], body[12]]);
        frame.header.payload_len = body[13];
        frame.header.record_count = body[14];
        if frame.header.tx_sequence == 0 && (body[13] != 0 || body[14] != 0) {
            return Err(LinkFrameError::SequenceZeroHasPayload);
        }
        frame.payload[..usize::from(body[13])].copy_from_slice(&body[HEADER_LEN..end]);
        Ok(frame)
    }

    pub fn payload(&self) -> &[u8] {
        &self.payload[..self.header.payload_len as usize]
    }

    pub fn set_ack(&mut self, session: Option<u32>, sequence: u16) {
        self.header.ack_session = session.unwrap_or(0);
        self.header.cumulative_ack = sequence;
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LinkFrameError {
    InvalidLength,
    MalformedEncoding,
    CrcMismatch,
    UnsupportedVersion,
    SequenceZeroHasPayload,
}

#[derive(Default)]
pub struct LinkFrameParser {
    encoded: Vec<u8, { BODY_CAPACITY + 1 }>,
    discarding: bool,
}

impl LinkFrameParser {
    pub fn push(&mut self, byte: u8) -> Option<Result<LinkFrame, LinkFrameError>> {
        if byte == 0 {
            let frame = (!self.discarding && !self.encoded.is_empty())
                .then(|| LinkFrame::decode(&self.encoded));
            self.encoded.clear();
            self.discarding = false;
            return frame;
        }
        if !self.discarding && self.encoded.push(byte).is_err() {
            self.discard_until_delimiter();
            return Some(Err(LinkFrameError::InvalidLength));
        }
        None
    }

    pub fn discard_until_delimiter(&mut self) {
        self.encoded.clear();
        self.discarding = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(payload: &[u8]) -> LinkFrame {
        let mut frame = LinkFrame::empty(0x1234_5678);
        frame.header.tx_sequence = 7;
        frame.header.cumulative_ack = 5;
        frame.header.ack_session = 0x11223344;
        frame.set_payload(payload, 1).unwrap();
        frame
    }

    #[test]
    fn variable_length_frames_fit_uart_fifo_and_round_trip_in_fragments() {
        let mut parser = LinkFrameParser::default();
        for payload in [&[0, 1, 0][..], &[0xaa; LINK_PAYLOAD_CAPACITY]] {
            let frame = sample(payload);
            let wire = frame.encode().unwrap();
            assert_eq!(wire.len(), HEADER_LEN + payload.len() + 5);
            assert!(wire.len() <= 128);
            assert_eq!(
                wire.chunks(3)
                    .flatten()
                    .filter_map(|&byte| parser.push(byte))
                    .last(),
                Some(Ok(frame))
            );
        }
    }

    #[test]
    fn parser_recovers_after_corruption_truncation_and_oversized_noise() {
        let frame = sample(&[1, 2, 3]);
        let good = frame.encode().unwrap();
        let mut damaged = good.clone();
        let index = damaged.len() - 3;
        damaged[index] ^= 0x40;
        let mut parser = LinkFrameParser::default();
        let mut decoded = damaged
            .iter()
            .chain(&good[..7])
            .chain(core::iter::repeat_n(&0xff, LINK_FRAME_CAPACITY + 1))
            .chain(&good)
            .filter_map(|&byte| parser.push(byte));
        assert_eq!(decoded.next(), Some(Err(LinkFrameError::CrcMismatch)));
        assert_eq!(decoded.next(), Some(Err(LinkFrameError::InvalidLength)));
        assert_eq!(decoded.next(), Some(Ok(frame)));
        assert_eq!(decoded.next(), None);
    }

    #[test]
    fn dropped_byte_recovers_at_the_next_start_delimiter() {
        let frame = sample(&[4, 0, 5]);
        let wire = frame.encode().unwrap();
        let mut parser = LinkFrameParser::default();
        for (index, &byte) in wire[..wire.len() - 1].iter().enumerate() {
            if index != 7 {
                assert!(parser.push(byte).is_none());
            }
        }
        assert!(parser.push(0).is_some_and(|result| result.is_err()));
        assert_eq!(
            wire.iter().filter_map(|&byte| parser.push(byte)).next(),
            Some(Ok(frame))
        );
    }

    #[test]
    fn unsupported_version_and_sequence_zero_payload_are_rejected() {
        let mut frame = sample(&[1]);
        frame.header.version = LINK_PROTOCOL_VERSION - 1;
        let wire = frame.encode().unwrap();
        assert_eq!(
            LinkFrame::decode(&wire[1..wire.len() - 1]),
            Err(LinkFrameError::UnsupportedVersion)
        );
        frame.header.tx_sequence = 0;
        assert_eq!(frame.encode(), Err(LinkFrameError::SequenceZeroHasPayload));
    }
}
