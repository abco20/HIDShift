//! Live input gating and notification failure policy for a BLE link.

use crate::bridge::NotifyReason;
use crate::ids::HostId;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BleInputGate<const HOSTS: usize> {
    blocked: [bool; HOSTS],
}

impl<const HOSTS: usize> BleInputGate<HOSTS> {
    pub const fn new() -> Self {
        Self {
            blocked: [false; HOSTS],
        }
    }

    pub fn block(&mut self, host_id: HostId) {
        if let Some(index) = host_id.slot_index_in(HOSTS) {
            self.blocked[index] = true;
        }
    }

    pub fn activate(&mut self, host_id: HostId) {
        if let Some(index) = host_id.slot_index_in(HOSTS) {
            self.blocked[index] = false;
        }
    }

    pub fn should_drop_input(&self, host_id: HostId) -> bool {
        host_id
            .slot_index_in(HOSTS)
            .is_none_or(|index| self.blocked[index])
    }

    /// Always deliver every report of a target release, then suppress stale input.
    pub fn admit_notification(&mut self, host_id: HostId, reason: NotifyReason) -> bool {
        match reason {
            NotifyReason::TargetSwitchRelease | NotifyReason::SafetyRelease => {
                self.block(host_id);
                true
            }
            _ => !self.should_drop_input(host_id),
        }
    }
}

impl<const HOSTS: usize> Default for BleInputGate<HOSTS> {
    fn default() -> Self {
        Self::new()
    }
}

/// Consecutive HID notification failures tolerated before rebuilding a BLE
/// connection. A successful notification proves forward progress and resets
/// the streak.
pub const BLE_NOTIFY_FAILURE_DISCONNECT_THRESHOLD: u8 = 8;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BleNotifyFailureAction {
    KeepConnection,
    Disconnect,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BleNotifyHealth {
    consecutive_failures: u8,
}

impl BleNotifyHealth {
    pub const fn new() -> Self {
        Self {
            consecutive_failures: 0,
        }
    }

    pub const fn consecutive_failures(self) -> u8 {
        self.consecutive_failures
    }

    pub fn record_success(&mut self) {
        self.consecutive_failures = 0;
    }

    pub fn record_failure(&mut self) -> BleNotifyFailureAction {
        self.record_report_failure(NotifyReason::Input)
    }

    pub fn record_report_failure(&mut self, reason: NotifyReason) -> BleNotifyFailureAction {
        self.consecutive_failures = self
            .consecutive_failures
            .saturating_add(1)
            .min(BLE_NOTIFY_FAILURE_DISCONNECT_THRESHOLD);
        // An ordered press or release may be the last report of its kind.
        // Progress on another characteristic cannot repair a dropped edge.
        if reason != NotifyReason::Input
            || self.consecutive_failures == BLE_NOTIFY_FAILURE_DISCONNECT_THRESHOLD
        {
            BleNotifyFailureAction::Disconnect
        } else {
            BleNotifyFailureAction::KeepConnection
        }
    }
}

impl Default for BleNotifyHealth {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_release_blocks_stale_input_until_explicit_reactivation() {
        let mut gate = BleInputGate::<4>::new();
        gate.block(HostId(1));
        gate.activate(HostId(2));

        assert!(gate.should_drop_input(HostId(1)));
        assert!(!gate.should_drop_input(HostId(2)));

        gate.activate(HostId(1));
        assert!(!gate.should_drop_input(HostId(1)));
        assert!(gate.should_drop_input(HostId(0)));
    }

    #[test]
    fn route_release_blocks_old_edges_without_blocking_the_release_itself() {
        let old = HostId(1);
        let new = HostId(2);
        let mut gate = BleInputGate::<2>::new();
        assert!(gate.admit_notification(old, NotifyReason::TargetSwitchRelease));
        for reason in [
            NotifyReason::Input,
            NotifyReason::InputEdge,
            NotifyReason::InputRelease,
            NotifyReason::UsbDeviceRemovedRelease,
        ] {
            assert!(!gate.admit_notification(old, reason));
            assert!(gate.admit_notification(new, reason));
        }
        assert!(gate.admit_notification(old, NotifyReason::TargetSwitchRelease));
        assert!(gate.admit_notification(old, NotifyReason::SafetyRelease));
        gate.activate(old);
        assert!(gate.admit_notification(old, NotifyReason::InputEdge));
    }

    #[test]
    fn a_single_failed_ordered_report_disconnects_before_other_reports_can_mask_it() {
        for reason in [
            NotifyReason::InputEdge,
            NotifyReason::InputRelease,
            NotifyReason::TargetSwitchRelease,
            NotifyReason::UsbDeviceRemovedRelease,
            NotifyReason::SafetyRelease,
        ] {
            let mut health = BleNotifyHealth::new();
            health.record_success();
            assert_eq!(
                health.record_report_failure(reason),
                BleNotifyFailureAction::Disconnect
            );
        }
    }

    #[test]
    fn notify_health_disconnects_after_consecutive_failures() {
        let mut health = BleNotifyHealth::new();

        for _ in 1..BLE_NOTIFY_FAILURE_DISCONNECT_THRESHOLD {
            assert_eq!(
                health.record_failure(),
                BleNotifyFailureAction::KeepConnection
            );
        }
        assert_eq!(health.record_failure(), BleNotifyFailureAction::Disconnect);
        assert_eq!(
            health.consecutive_failures(),
            BLE_NOTIFY_FAILURE_DISCONNECT_THRESHOLD
        );
    }

    #[test]
    fn successful_notify_resets_failure_streak() {
        let mut health = BleNotifyHealth::new();
        assert_eq!(
            health.record_failure(),
            BleNotifyFailureAction::KeepConnection
        );
        assert_eq!(
            health.record_failure(),
            BleNotifyFailureAction::KeepConnection
        );

        health.record_success();

        assert_eq!(health.consecutive_failures(), 0);
        assert_eq!(
            health.record_failure(),
            BleNotifyFailureAction::KeepConnection
        );
    }
}
