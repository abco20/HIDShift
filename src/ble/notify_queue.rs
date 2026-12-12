use crate::input::MouseMovement;
use crate::reports::{BleHidReport, BleMouseReport};
use crate::{bridge::NotifyReason, ids::HostId};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BleInputNotification {
    pub host_id: HostId,
    pub report: BleHidReport,
    pub reason: NotifyReason,
}

pub struct BleNotificationQueue<const N: usize> {
    entries: heapless::Deque<QueueEntry, N>,
    stats: MouseAccumulatorStats,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct MouseAccumulatorStats {
    pub reports_coalesced: u32,
    pub movement_saturated: u32,
}

struct QueueEntry {
    host_id: HostId,
    reason: NotifyReason,
    report: QueuedReport,
}

enum QueuedReport {
    Mouse(PendingMouse),
    Other(BleHidReport),
}

struct PendingMouse {
    buttons: u8,
    x: i32,
    y: i32,
    wheel: i32,
    pan: i32,
}

impl PendingMouse {
    fn new(report: BleMouseReport) -> Self {
        let movement = report.movement();
        Self {
            buttons: report.buttons(),
            x: movement.x.into(),
            y: movement.y.into(),
            wheel: movement.wheel.into(),
            pan: movement.pan.into(),
        }
    }

    fn accumulate(&mut self, movement: MouseMovement, stats: &mut MouseAccumulatorStats) {
        add_axis(&mut self.x, movement.x.into(), stats);
        add_axis(&mut self.y, movement.y.into(), stats);
        add_axis(&mut self.wheel, movement.wheel.into(), stats);
        add_axis(&mut self.pan, movement.pan.into(), stats);
        stats.reports_coalesced = stats.reports_coalesced.saturating_add(1);
    }

    fn take_report(&mut self) -> BleMouseReport {
        BleMouseReport::from_movement(
            self.buttons,
            MouseMovement {
                x: take_axis(&mut self.x, i16::MIN.into(), i16::MAX.into()) as i16,
                y: take_axis(&mut self.y, i16::MIN.into(), i16::MAX.into()) as i16,
                // Wheel and AC Pan in the existing BLE Report Map use -127..=127.
                wheel: take_axis(&mut self.wheel, -127, 127) as i8,
                pan: take_axis(&mut self.pan, -127, 127) as i8,
            },
        )
    }

    fn is_empty(&self) -> bool {
        self.x == 0 && self.y == 0 && self.wheel == 0 && self.pan == 0
    }
}

fn add_axis(axis: &mut i32, delta: i32, stats: &mut MouseAccumulatorStats) {
    *axis = axis.checked_add(delta).unwrap_or_else(|| {
        stats.movement_saturated = stats.movement_saturated.saturating_add(1);
        axis.saturating_add(delta)
    });
}

fn take_axis(axis: &mut i32, min: i32, max: i32) -> i32 {
    let part = (*axis).clamp(min, max);
    *axis -= part;
    part
}

impl<const N: usize> BleNotificationQueue<N> {
    pub const fn new() -> Self {
        Self {
            entries: heapless::Deque::new(),
            stats: MouseAccumulatorStats {
                reports_coalesced: 0,
                movement_saturated: 0,
            },
        }
    }

    pub fn push(&mut self, notification: BleInputNotification) -> Result<(), BleInputNotification> {
        let BleInputNotification {
            host_id,
            report,
            reason,
        } = notification;
        // An ordered report ends the run. Merging anywhere else could move
        // pointer input across a press, release, or a destination boundary.
        let report = match report {
            BleHidReport::Mouse(mouse) => {
                if reason == NotifyReason::Input
                    && let Some(last) = self.entries.back_mut()
                    && last.host_id == host_id
                    && last.reason == NotifyReason::Input
                    && let QueuedReport::Mouse(pending) = &mut last.report
                    && pending.buttons == mouse.buttons()
                {
                    pending.accumulate(mouse.movement(), &mut self.stats);
                    return Ok(());
                }
                QueuedReport::Mouse(PendingMouse::new(mouse))
            }
            other => QueuedReport::Other(other),
        };
        self.entries
            .push_back(QueueEntry {
                host_id,
                reason,
                report,
            })
            .map_err(|_| notification)
    }

    pub fn pop(&mut self) -> Option<BleInputNotification> {
        let first = self.entries.front_mut()?;
        let (report, drained) = match &mut first.report {
            QueuedReport::Mouse(mouse) => {
                let report = mouse.take_report();
                (BleHidReport::Mouse(report), mouse.is_empty())
            }
            QueuedReport::Other(report) => (*report, true),
        };
        let notification = BleInputNotification {
            host_id: first.host_id,
            reason: first.reason,
            report,
        };
        if drained {
            self.entries.pop_front();
        }
        Some(notification)
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn discard(&mut self, host_id: HostId) {
        self.entries.retain(|entry| entry.host_id != host_id);
    }

    pub const fn stats(&self) -> MouseAccumulatorStats {
        self.stats
    }
}

impl<const N: usize> Default for BleNotificationQueue<N> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::MouseButtons;

    fn mouse(
        host_id: HostId,
        reason: NotifyReason,
        buttons: MouseButtons,
        x: i16,
        wheel: i8,
    ) -> BleInputNotification {
        BleInputNotification {
            host_id,
            report: BleHidReport::Mouse(BleMouseReport::from_frame(
                buttons,
                MouseMovement {
                    x,
                    wheel,
                    ..MouseMovement::neutral()
                },
            )),
            reason,
        }
    }

    #[test]
    fn one_pending_mouse_report_per_burst_even_with_free_fifo_space() {
        let mut queue = BleNotificationQueue::<16>::new();
        let host = HostId(2);
        let input = |x| mouse(host, NotifyReason::Input, MouseButtons::empty(), x, 0);
        queue.push(input(80)).unwrap();
        assert_eq!(queue.pop(), Some(input(80))); // In flight waiting on the controller.

        for _ in 0..15 {
            queue.push(input(80)).unwrap(); // 1 kHz during one 15 ms interval.
        }
        assert_eq!(queue.len(), 1);
        assert_eq!(queue.pop(), Some(input(1200)));
        assert!(queue.is_empty());
        assert_eq!(queue.stats().reports_coalesced, 14);
    }

    #[test]
    fn consumer_drains_remaining_movement_without_a_producer_or_a_tick() {
        let mut queue = BleNotificationQueue::<1>::new();
        let input = |x, wheel| mouse(HostId(2), NotifyReason::Input, MouseButtons::LEFT, x, wheel);
        queue.push(input(-25_000, -128)).unwrap();
        queue.push(input(-25_000, -100)).unwrap();

        assert_eq!(queue.pop(), Some(input(i16::MIN, -127)));
        assert!(!queue.is_empty());
        assert_eq!(queue.pop(), Some(input(-17_232, -101)));
        assert!(queue.is_empty());
    }

    #[test]
    fn movement_stays_on_its_side_of_button_edges_even_when_the_fifo_fills() {
        let mut queue = BleNotificationQueue::<3>::new();
        let host = HostId(2);
        let motion = |buttons, x| mouse(host, NotifyReason::Input, buttons, x, 0);
        let press = mouse(host, NotifyReason::InputEdge, MouseButtons::LEFT, 4, 0);
        let release = mouse(host, NotifyReason::InputEdge, MouseButtons::empty(), 0, 0);
        queue.push(motion(MouseButtons::empty(), 10)).unwrap();
        queue.push(press).unwrap();
        queue.push(motion(MouseButtons::LEFT, 20)).unwrap();
        queue.push(motion(MouseButtons::LEFT, 30)).unwrap();
        assert_eq!(queue.push(release), Err(release));

        assert_eq!(queue.pop(), Some(motion(MouseButtons::empty(), 10)));
        queue.push(release).unwrap();
        assert_eq!(queue.pop(), Some(press));
        assert_eq!(queue.pop(), Some(motion(MouseButtons::LEFT, 50)));
        assert_eq!(queue.pop(), Some(release));
    }

    #[test]
    fn invalidation_discards_a_partially_sent_mouse_burst_without_losing_the_next_hosts_edge() {
        let old = HostId(1);
        let new = HostId(2);
        let mut queue = BleNotificationQueue::<2>::new();
        let motion = mouse(old, NotifyReason::Input, MouseButtons::LEFT, i16::MAX, 0);
        let edge = mouse(new, NotifyReason::InputEdge, MouseButtons::empty(), 0, 0);
        queue.push(motion).unwrap();
        queue.push(motion).unwrap();
        queue.push(edge).unwrap();

        assert_eq!(queue.pop(), Some(motion));
        assert_eq!(queue.len(), 2);
        queue.discard(old);

        assert_eq!(queue.pop(), Some(edge));
        assert!(queue.is_empty());
    }

    #[test]
    fn invalidation_discards_only_the_affected_hosts_entries() {
        let mut queue = BleNotificationQueue::<3>::new();
        let input = |host| mouse(host, NotifyReason::Input, MouseButtons::empty(), 30, 0);
        queue.push(input(HostId(1))).unwrap();
        queue.push(input(HostId(2))).unwrap();
        queue.push(input(HostId(1))).unwrap();

        queue.discard(HostId(1));
        assert_eq!(queue.pop(), Some(input(HostId(2))));
        assert!(queue.is_empty());
    }
}
