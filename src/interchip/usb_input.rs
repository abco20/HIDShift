use heapless::Deque;

use crate::input::MouseMovement;
use crate::reports::{MouseReport, StandardHidReport};

use super::RawEndpointReport;

pub const RAW_INPUT_QUEUE_CAPACITY: usize = 16;
pub const STANDARD_INPUT_QUEUE_CAPACITY: usize = 32;
pub type RawInputQueue = Deque<RawEndpointReport, RAW_INPUT_QUEUE_CAPACITY>;

#[cfg(feature = "hardware-e2e")]
pub const COMPLETION_SEQUENCES_MAX: usize = 16;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct UsbCompletionTiming {
    pub pending: u8,
    pub queue_to_write_us: u16,
    pub write_to_xfrc_us: u16,
}

#[cfg(feature = "hardware-e2e")]
impl UsbCompletionTiming {
    pub const PREFIX_LEN: usize = 5;

    pub fn encode(self) -> [u8; Self::PREFIX_LEN] {
        let [queue_lo, queue_hi] = self.queue_to_write_us.to_le_bytes();
        let [usb_lo, usb_hi] = self.write_to_xfrc_us.to_le_bytes();
        [self.pending, queue_lo, queue_hi, usb_lo, usb_hi]
    }

    pub fn decode(payload: &[u8]) -> Option<(Self, impl Iterator<Item = u16> + '_)> {
        let (&[pending, queue_lo, queue_hi, usb_lo, usb_hi], sequence) =
            payload.split_first_chunk::<{ Self::PREFIX_LEN }>()?;
        if sequence.is_empty()
            || !sequence.len().is_multiple_of(2)
            || sequence.len() > COMPLETION_SEQUENCES_MAX * 2
        {
            return None;
        }
        Some((
            Self {
                pending,
                queue_to_write_us: u16::from_le_bytes([queue_lo, queue_hi]),
                write_to_xfrc_us: u16::from_le_bytes([usb_lo, usb_hi]),
            },
            sequence
                .as_chunks::<2>()
                .0
                .iter()
                .copied()
                .map(u16::from_le_bytes),
        ))
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct InputSequences {
    #[cfg(feature = "hardware-e2e")]
    items: heapless::Vec<u16, COMPLETION_SEQUENCES_MAX>,
    #[cfg(feature = "hardware-e2e")]
    oldest_ingress_us: Option<u32>,
}

impl InputSequences {
    fn push(&mut self, sequence: u16, ingress_us: u32) -> bool {
        #[cfg(feature = "hardware-e2e")]
        if sequence != 0 {
            if self.items.push(sequence).is_err() {
                return false;
            }
            self.oldest_ingress_us.get_or_insert(ingress_us);
        }
        let _ = (sequence, ingress_us);
        true
    }

    #[cfg(feature = "hardware-e2e")]
    pub fn as_slice(&self) -> &[u16] {
        self.items.as_slice()
    }

    #[cfg(feature = "hardware-e2e")]
    pub const fn oldest_ingress_us(&self) -> Option<u32> {
        self.oldest_ingress_us
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PendingReport {
    State(StandardHidReport),
    Mouse { buttons: u8, delta: [i32; 4] },
}

impl PendingReport {
    fn take(&mut self, boot_mouse: bool) -> (StandardHidReport, bool) {
        match self {
            Self::State(report) => (*report, true),
            Self::Mouse { buttons, delta } => {
                let xy = if boot_mouse {
                    (i8::MIN as i32, i8::MAX as i32)
                } else {
                    (i16::MIN as i32, i16::MAX as i32)
                };
                let x = take_axis(&mut delta[0], xy) as i16;
                let y = take_axis(&mut delta[1], xy) as i16;
                // The fallback descriptor declares -127..=127 for wheel/pan.
                // Boot mouse reports have no fields for either scroll axis.
                let (wheel, pan) = if boot_mouse {
                    delta[2..].fill(0);
                    (0, 0)
                } else {
                    let scroll = (-127, 127);
                    (
                        take_axis(&mut delta[2], scroll) as i8,
                        take_axis(&mut delta[3], scroll) as i8,
                    )
                };
                let report =
                    MouseReport::from_movement(*buttons, MouseMovement { x, y, wheel, pan });
                (StandardHidReport::Mouse(report), *delta == [0; 4])
            }
        }
    }
}

fn take_axis(value: &mut i32, (min, max): (i32, i32)) -> i32 {
    let part = (*value).clamp(min, max);
    *value -= part;
    part
}

#[derive(Clone, Debug)]
struct PendingInput {
    report: PendingReport,
    sequences: InputSequences,
}

pub struct StandardInputQueue {
    pending: Deque<PendingInput, STANDARD_INPUT_QUEUE_CAPACITY>,
}

impl StandardInputQueue {
    pub const fn new() -> Self {
        Self {
            pending: Deque::new(),
        }
    }

    pub fn free_capacity(&self) -> usize {
        STANDARD_INPUT_QUEUE_CAPACITY - self.pending.len()
    }

    #[cfg(feature = "hardware-e2e")]
    pub fn pending_sequences(&self) -> u8 {
        self.pending.iter().fold(0u8, |depth, item| {
            depth.saturating_add(item.sequences.as_slice().len() as u8)
        })
    }

    pub fn clear(&mut self) {
        self.pending.clear();
    }

    pub fn push(
        &mut self,
        report: StandardHidReport,
        sequence: u16,
    ) -> Result<(), StandardHidReport> {
        self.push_at(report, sequence, 0)
    }

    pub fn push_at(
        &mut self,
        report: StandardHidReport,
        sequence: u16,
        ingress_us: u32,
    ) -> Result<(), StandardHidReport> {
        let pending_report = match report {
            StandardHidReport::Mouse(mouse) => {
                let MouseMovement { x, y, wheel, pan } = mouse.movement();
                let buttons = mouse.buttons();
                let delta = [i32::from(x), i32::from(y), i32::from(wheel), i32::from(pan)];
                if let Some(PendingInput {
                    report:
                        PendingReport::Mouse {
                            buttons: previous,
                            delta: accumulated,
                        },
                    sequences,
                }) = self.pending.back_mut()
                    && *previous == buttons
                    && let [Some(x), Some(y), Some(wheel), Some(pan)] =
                        core::array::from_fn(|axis| accumulated[axis].checked_add(delta[axis]))
                    && sequences.push(sequence, ingress_us)
                {
                    *accumulated = [x, y, wheel, pan];
                    return Ok(());
                }
                PendingReport::Mouse { buttons, delta }
            }
            _ => PendingReport::State(report),
        };
        let mut sequences = InputSequences::default();
        sequences.push(sequence, ingress_us);
        self.pending
            .push_back(PendingInput {
                report: pending_report,
                sequences,
            })
            .map_err(|_| report)
    }

    pub fn prepare(&self, boot_mouse: bool) -> Option<StandardHidReport> {
        let mut pending = self.pending.front()?.report;
        Some(pending.take(boot_mouse).0)
    }

    /// Advances the queue only after the endpoint accepts the prepared report.
    pub fn commit(&mut self, boot_mouse: bool) -> InputSequences {
        if let Some(front) = self.pending.front_mut()
            && front.report.take(boot_mouse).1
            && let Some(done) = self.pending.pop_front()
        {
            return done.sequences;
        }
        InputSequences::default()
    }

    pub fn discard_front(&mut self) {
        self.pending.pop_front();
    }
}

impl Default for StandardInputQueue {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::{MouseButtons, MouseMovement};
    use crate::reports::{ConsumerReport, Keyboard6KroReport, MouseReport};

    #[cfg(feature = "hardware-e2e")]
    #[test]
    fn completion_carries_device_clock_deltas_and_correlated_sequences() {
        let timing = UsbCompletionTiming {
            pending: 3,
            queue_to_write_us: 1_234,
            write_to_xfrc_us: 567,
        };
        let mut payload = timing.encode().to_vec();
        payload.extend_from_slice(&12u16.to_le_bytes());
        payload.extend_from_slice(&14u16.to_le_bytes());
        let (decoded, sequences) = UsbCompletionTiming::decode(&payload).unwrap();
        assert_eq!(decoded, timing);
        assert_eq!(sequences.collect::<std::vec::Vec<_>>(), [12, 14]);
        assert!(UsbCompletionTiming::decode(&payload[..payload.len() - 1]).is_none());
        assert!(UsbCompletionTiming::decode(&payload[..UsbCompletionTiming::PREFIX_LEN]).is_none());
    }

    #[cfg(feature = "hardware-e2e")]
    #[test]
    fn coalesced_transfer_keeps_oldest_measured_input_timestamp() {
        let movement = mouse(MouseButtons::empty(), 5, 0, 0, 0);
        let mut queue = StandardInputQueue::new();
        for (sequence, at) in [(0, 10), (8, 20), (9, 30)] {
            queue.push_at(movement, sequence, at).unwrap();
        }
        let done = queue.commit(false);
        assert_eq!(done.as_slice(), &[8, 9]);
        assert_eq!(done.oldest_ingress_us(), Some(20));
    }

    fn mouse(buttons: MouseButtons, x: i16, y: i16, wheel: i8, pan: i8) -> StandardHidReport {
        StandardHidReport::Mouse(MouseReport::from_frame(
            buttons,
            MouseMovement { x, y, wheel, pan },
        ))
    }

    #[test]
    fn pending_mouse_reports_coalesce_and_carry_each_axis_overflow() {
        let mut queue = StandardInputQueue::new();
        let first = mouse(MouseButtons::empty(), 30_000, -30_000, 100, -100);
        let second = mouse(MouseButtons::empty(), 10_000, -10_000, 100, -100);
        queue.push(first, 0).unwrap();
        queue.push(second, 0).unwrap();
        assert_eq!(
            queue.prepare(false).unwrap(),
            mouse(MouseButtons::empty(), i16::MAX, i16::MIN, 127, -127)
        );
        // USB WouldBlock leaves the prepared report in the queue.
        assert_eq!(queue.prepare(false), queue.prepare(false));
        queue.commit(false);
        assert_eq!(
            queue.prepare(false).unwrap(),
            mouse(MouseButtons::empty(), 7_233, -7_232, 73, -73)
        );
        queue.commit(false);
        assert!(queue.prepare(false).is_none());
    }

    #[test]
    fn button_key_and_consumer_transitions_stay_ordered() {
        let mut queue = StandardInputQueue::new();
        let expected = [
            mouse(MouseButtons::empty(), 1, 0, 0, 0),
            mouse(MouseButtons::LEFT, 6, 0, 0, 0),
            mouse(MouseButtons::empty(), 0, 0, 0, 0),
            StandardHidReport::Keyboard(Keyboard6KroReport::from_bytes([0, 0, 4, 0, 0, 0, 0, 0])),
            StandardHidReport::Keyboard(Keyboard6KroReport::release()),
            StandardHidReport::Consumer(ConsumerReport::from_usage_id(0xe9)),
            StandardHidReport::Consumer(ConsumerReport::release()),
        ];
        for (index, report) in expected.into_iter().enumerate() {
            queue
                .push(
                    if index == 1 {
                        mouse(MouseButtons::LEFT, 2, 0, 0, 0)
                    } else {
                        report
                    },
                    0,
                )
                .unwrap();
            if index == 1 {
                queue
                    .push(mouse(MouseButtons::LEFT, 4, 0, 0, 0), 0)
                    .unwrap();
            }
        }
        for report in expected {
            assert_eq!(queue.prepare(false).unwrap(), report);
            queue.commit(false);
        }
        assert!(queue.prepare(false).is_none());
    }

    #[test]
    fn boot_mouse_carries_xy_overflow_across_usb_polls() {
        let mut queue = StandardInputQueue::new();
        let report = mouse(MouseButtons::LEFT, 200, -200, 127, -127);
        queue.push(report, 0).unwrap();
        assert_eq!(
            queue.prepare(true),
            Some(mouse(MouseButtons::LEFT, 127, -128, 0, 0))
        );
        queue.commit(true);
        assert_eq!(
            queue.prepare(true),
            Some(mouse(MouseButtons::LEFT, 73, -72, 0, 0))
        );
        queue.commit(true);
        assert!(queue.prepare(true).is_none());
    }

    #[test]
    fn all_eight_button_bits_survive_coalescing() {
        let mut queue = StandardInputQueue::new();
        let report = StandardHidReport::Mouse(MouseReport::from_bytes([0x80, 1, 0, 0, 0, 0, 0]));
        queue.push(report, 0).unwrap();
        queue.push(report, 0).unwrap();
        assert_eq!(
            queue.prepare(false).unwrap(),
            StandardHidReport::Mouse(MouseReport::from_bytes([0x80, 2, 0, 0, 0, 0, 0]))
        );
    }

    #[test]
    fn opaque_endpoint_reports_keep_duplicate_bytes_and_fifo_order() {
        let mut queue = RawInputQueue::new();
        let first = RawEndpointReport::new(0x84, 1, &[0, 0xa5, 0xff]).unwrap();
        let second = RawEndpointReport::new(0x81, 2, first.data()).unwrap();
        queue.push_back(first).unwrap();
        queue.push_back(second).unwrap();
        for _ in 2..RAW_INPUT_QUEUE_CAPACITY {
            queue.push_back(first).unwrap();
        }
        assert_eq!(queue.push_back(second), Err(second));
        assert_eq!(queue.pop_front(), Some(first));
        assert_eq!(queue.pop_front(), Some(second));
        assert_eq!(queue.len(), RAW_INPUT_QUEUE_CAPACITY - 2);
    }

    #[cfg(feature = "hardware-e2e")]
    #[test]
    fn measured_sequences_follow_the_last_movement_chunk() {
        let mut queue = StandardInputQueue::new();
        let report = mouse(MouseButtons::empty(), 30_000, 0, 0, 0);
        queue.push(report, 17).unwrap();
        queue.push(report, 19).unwrap();
        assert!(queue.commit(false).as_slice().is_empty());
        assert_eq!(queue.commit(false).as_slice(), &[17, 19]);
    }
}
