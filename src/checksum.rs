#[cfg_attr(target_arch = "xtensa", unsafe(link_section = ".data.wired_crc16"))]
static CRC16_TABLE: [u16; 256] = {
    let mut table = [0; 256];
    let mut index = 0;
    while index < table.len() {
        let mut crc = (index as u16) << 8;
        let mut bit = 0;
        while bit < 8 {
            let polynomial = if crc & 0x8000 != 0 { 0x1021 } else { 0 };
            crc = (crc << 1) ^ polynomial;
            bit += 1;
        }
        table[index] = crc;
        index += 1;
    }
    table
};

pub fn crc16_ccitt_false(bytes: &[u8]) -> u16 {
    let mut crc = 0xffffu16;
    for byte in bytes {
        let index = ((crc >> 8) as u8) ^ byte;
        crc = (crc << 8) ^ CRC16_TABLE[usize::from(index)];
    }
    crc
}

pub fn crc32_ieee(bytes: &[u8]) -> u32 {
    let mut crc = Crc32::new();
    crc.update(bytes);
    crc.finalize()
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Crc32 {
    state: u32,
}

impl Crc32 {
    pub const fn new() -> Self {
        Self { state: 0xffff_ffff }
    }

    pub fn update(&mut self, bytes: &[u8]) {
        for byte in bytes {
            self.state ^= u32::from(*byte);
            for _ in 0..8 {
                let mask = (self.state & 1).wrapping_neg();
                self.state = (self.state >> 1) ^ (0xedb8_8320 & mask);
            }
        }
    }

    pub const fn finalize(self) -> u32 {
        !self.state
    }
}

impl Default for Crc32 {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ccitt_false_matches_standard_check_value() {
        assert_eq!(crc16_ccitt_false(b"123456789"), 0x29b1);
    }

    #[test]
    fn ccitt_false_matches_bitwise_crc_for_every_byte_and_frame_length() {
        let bytes: [u8; 256] = core::array::from_fn(|index| index as u8);
        let mut expected = 0xffffu16;
        for (index, byte) in bytes.into_iter().enumerate() {
            expected ^= u16::from(byte) << 8;
            for _ in 0..8 {
                let polynomial = if expected & 0x8000 != 0 { 0x1021 } else { 0 };
                expected = (expected << 1) ^ polynomial;
            }
            assert_eq!(crc16_ccitt_false(&bytes[..=index]), expected);
        }
    }

    #[test]
    fn ieee_crc32_matches_standard_check_value() {
        assert_eq!(crc32_ieee(b"123456789"), 0xcbf4_3926);
    }
}
