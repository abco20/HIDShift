use crate::input::{MouseButtons, MouseInputReport, MouseMovement};

pub const MOUSE_REPORT_ID: u8 = 2;
pub const MOUSE_REPORT_LEN: usize = 7;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MouseReport {
    bytes: [u8; MOUSE_REPORT_LEN],
}

impl MouseReport {
    pub const fn from_bytes(bytes: [u8; MOUSE_REPORT_LEN]) -> Self {
        Self { bytes }
    }
    pub const fn from_mouse(report: MouseInputReport) -> Self {
        Self::from_movement(
            report.buttons.bits(),
            MouseMovement {
                x: report.x,
                y: report.y,
                wheel: report.wheel,
                pan: report.pan,
            },
        )
    }

    pub const fn from_frame(buttons: MouseButtons, movement: MouseMovement) -> Self {
        Self::from_movement(buttons.bits(), movement)
    }

    pub(crate) const fn from_movement(buttons: u8, movement: MouseMovement) -> Self {
        let x = movement.x.to_le_bytes();
        let y = movement.y.to_le_bytes();
        Self {
            bytes: [
                buttons,
                x[0],
                x[1],
                y[0],
                y[1],
                movement.wheel as u8,
                movement.pan as u8,
            ],
        }
    }

    pub const fn release_buttons() -> Self {
        Self {
            bytes: [0; MOUSE_REPORT_LEN],
        }
    }

    pub const fn as_bytes(&self) -> &[u8; MOUSE_REPORT_LEN] {
        &self.bytes
    }

    pub const fn buttons(self) -> u8 {
        self.bytes[0]
    }

    pub const fn movement(self) -> MouseMovement {
        MouseMovement {
            x: i16::from_le_bytes([self.bytes[1], self.bytes[2]]),
            y: i16::from_le_bytes([self.bytes[3], self.bytes[4]]),
            wheel: self.bytes[5] as i8,
            pan: self.bytes[6] as i8,
        }
    }

    pub const fn boot_bytes(self) -> [u8; 3] {
        let movement = self.movement();
        [
            self.buttons(),
            clamp_i16_to_i8(movement.x) as u8,
            clamp_i16_to_i8(movement.y) as u8,
        ]
    }
}

pub type BleMouseReport = MouseReport;

const fn clamp_i16_to_i8(value: i16) -> i8 {
    if value > i8::MAX as i16 {
        i8::MAX
    } else if value < i8::MIN as i16 {
        i8::MIN
    } else {
        value as i8
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::MouseButton;

    #[test]
    fn mouse_report_uses_expected_ble_byte_layout() {
        let mut buttons = MouseButtons::empty();
        buttons.set(MouseButton::Left, true);
        buttons.set(MouseButton::Forward, true);

        let report = BleMouseReport::from_mouse(MouseInputReport {
            buttons,
            x: -3,
            y: 4,
            wheel: 1,
            pan: -1,
        });

        assert_eq!(report.as_bytes(), &[0b0001_0001, 253, 255, 4, 0, 1, 255]);
    }

    #[test]
    fn mouse_frame_preserves_large_relative_movement() {
        let report = BleMouseReport::from_frame(
            MouseButtons::LEFT,
            MouseMovement {
                x: 500,
                y: -500,
                wheel: 2,
                pan: -2,
            },
        );

        assert_eq!(report.as_bytes().as_slice(), &[1, 244, 1, 12, 254, 2, 254]);
        assert_eq!(report.boot_bytes(), [1, 127, 128]);
    }
}
