use super::{MessageError, read_u16};
use crate::reports::{
    CONSUMER_REPORT_LEN, ConsumerReport, KEYBOARD_REPORT_LEN, Keyboard6KroReport, MOUSE_REPORT_LEN,
    MouseReport, StandardHidReport,
};

pub const STANDARD_INPUT_HEADER_LEN: usize = 5;
pub const STANDARD_INPUT_MAX_LEN: usize = STANDARD_INPUT_HEADER_LEN + KEYBOARD_REPORT_LEN;
pub const STANDARD_OUTPUT_MAX_DATA_LEN: usize = 8;
pub const STANDARD_OUTPUT_WIRE_LEN: usize = 2 + STANDARD_OUTPUT_MAX_DATA_LEN;
pub const RAW_ENDPOINT_HEADER_LEN: usize = 6;
pub const RAW_ENDPOINT_MAX_DATA_LEN: usize = 64;
pub const RAW_ENDPOINT_MAX_WIRE_LEN: usize = RAW_ENDPOINT_HEADER_LEN + RAW_ENDPOINT_MAX_DATA_LEN;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RawEndpointReport {
    pub endpoint_address: u8,
    pub packet_sequence: u16,
    length: u8,
    data: [u8; RAW_ENDPOINT_MAX_DATA_LEN],
}

impl RawEndpointReport {
    pub fn new(
        endpoint_address: u8,
        packet_sequence: u16,
        data: &[u8],
    ) -> Result<Self, MessageError> {
        if data.len() > RAW_ENDPOINT_MAX_DATA_LEN {
            return Err(MessageError::InvalidLength);
        }
        let mut report = Self {
            endpoint_address,
            packet_sequence,
            length: data.len() as u8,
            data: [0; RAW_ENDPOINT_MAX_DATA_LEN],
        };
        report.data[..data.len()].copy_from_slice(data);
        Ok(report)
    }

    pub const fn data(&self) -> &[u8] {
        self.data.split_at(self.length as usize).0
    }

    pub fn encode(self, out: &mut [u8]) -> Result<usize, MessageError> {
        let length = RAW_ENDPOINT_HEADER_LEN + self.data().len();
        if out.len() < length {
            return Err(MessageError::InvalidLength);
        }
        out[0] = self.endpoint_address;
        out[1] = 0;
        out[2..4].copy_from_slice(&self.packet_sequence.to_le_bytes());
        out[4..6].copy_from_slice(&(self.data().len() as u16).to_le_bytes());
        out[6..length].copy_from_slice(self.data());
        Ok(length)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, MessageError> {
        if bytes.len() < RAW_ENDPOINT_HEADER_LEN
            || bytes[1] != 0
            || usize::from(read_u16(&bytes[4..6])) != bytes.len() - RAW_ENDPOINT_HEADER_LEN
        {
            return Err(MessageError::InvalidLength);
        }
        Self::new(bytes[0], read_u16(&bytes[2..4]), &bytes[6..])
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StandardInputReport {
    pub flags: u8,
    pub sequence: u16,
    pub report: StandardHidReport,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StandardOutputReport {
    pub kind: u8,
    pub length: u8,
    pub data: [u8; STANDARD_OUTPUT_MAX_DATA_LEN],
}

impl StandardOutputReport {
    pub fn new(kind: u8, data: &[u8]) -> Result<Self, StandardOutputReportError> {
        if data.len() > STANDARD_OUTPUT_MAX_DATA_LEN {
            return Err(StandardOutputReportError::DataTooLong);
        }
        let mut report = Self {
            kind,
            length: data.len() as u8,
            data: [0; STANDARD_OUTPUT_MAX_DATA_LEN],
        };
        report.data[..data.len()].copy_from_slice(data);
        Ok(report)
    }

    pub const fn data(&self) -> &[u8] {
        self.data.split_at(self.length as usize).0
    }

    pub const fn encode(self) -> [u8; STANDARD_OUTPUT_WIRE_LEN] {
        let mut bytes = [0; STANDARD_OUTPUT_WIRE_LEN];
        bytes[0] = self.kind;
        bytes[1] = self.length;
        let mut index = 0;
        while index < STANDARD_OUTPUT_MAX_DATA_LEN {
            bytes[index + 2] = self.data[index];
            index += 1;
        }
        bytes
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, StandardOutputReportError> {
        if bytes.len() != STANDARD_OUTPUT_WIRE_LEN {
            return Err(StandardOutputReportError::InvalidLength);
        }
        let length = bytes[1] as usize;
        if length > STANDARD_OUTPUT_MAX_DATA_LEN
            || bytes[2 + length..].iter().any(|byte| *byte != 0)
        {
            return Err(StandardOutputReportError::InvalidLength);
        }
        let mut data = [0; STANDARD_OUTPUT_MAX_DATA_LEN];
        data.copy_from_slice(&bytes[2..]);
        Ok(Self {
            kind: bytes[0],
            length: length as u8,
            data,
        })
    }
}

impl StandardInputReport {
    pub fn encode(self) -> ([u8; STANDARD_INPUT_MAX_LEN], u8) {
        let mut bytes = [0; STANDARD_INPUT_MAX_LEN];
        bytes[1] = self.flags;
        bytes[2..4].copy_from_slice(&self.sequence.to_le_bytes());
        let data: &[u8] = match &self.report {
            StandardHidReport::Keyboard(report) => {
                bytes[0] = 1;
                report.as_bytes()
            }
            StandardHidReport::Mouse(report) => {
                bytes[0] = 2;
                report.as_bytes()
            }
            StandardHidReport::Consumer(report) => {
                bytes[0] = 3;
                report.as_bytes()
            }
        };
        bytes[4] = data.len() as u8;
        bytes[STANDARD_INPUT_HEADER_LEN..STANDARD_INPUT_HEADER_LEN + data.len()]
            .copy_from_slice(data);
        (bytes, (STANDARD_INPUT_HEADER_LEN + data.len()) as u8)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, StandardInputReportError> {
        if bytes.len() < STANDARD_INPUT_HEADER_LEN {
            return Err(StandardInputReportError::InvalidLength);
        }
        let data_len = bytes[4] as usize;
        if bytes.len() != STANDARD_INPUT_HEADER_LEN + data_len {
            return Err(StandardInputReportError::InvalidLength);
        }
        let data = &bytes[STANDARD_INPUT_HEADER_LEN..];
        let report = match bytes[0] {
            1 if data_len == KEYBOARD_REPORT_LEN => {
                let mut raw = [0; KEYBOARD_REPORT_LEN];
                raw.copy_from_slice(data);
                StandardHidReport::Keyboard(Keyboard6KroReport::from_bytes(raw))
            }
            2 if data_len == MOUSE_REPORT_LEN => {
                let mut raw = [0; MOUSE_REPORT_LEN];
                raw.copy_from_slice(data);
                StandardHidReport::Mouse(MouseReport::from_bytes(raw))
            }
            3 if data_len == CONSUMER_REPORT_LEN => {
                let mut raw = [0; CONSUMER_REPORT_LEN];
                raw.copy_from_slice(data);
                StandardHidReport::Consumer(ConsumerReport::from_usage_id(u16::from_le_bytes(raw)))
            }
            1..=3 => return Err(StandardInputReportError::InvalidReportLength),
            _ => return Err(StandardInputReportError::InvalidKind),
        };
        Ok(Self {
            flags: bytes[1],
            sequence: u16::from_le_bytes([bytes[2], bytes[3]]),
            report,
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StandardInputReportError {
    InvalidLength,
    InvalidKind,
    InvalidReportLength,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StandardOutputReportError {
    DataTooLong,
    InvalidLength,
}
