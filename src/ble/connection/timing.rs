//! Connection parameters and the one-shot gate for requesting an update.

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BleConnectionTiming {
    pub interval_min_us: u32,
    pub interval_max_us: u32,
    pub peripheral_latency: u16,
    pub supervision_timeout_ms: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BleConnectionParameters {
    pub interval_us: u32,
    pub peripheral_latency: u16,
    pub supervision_timeout_ms: u32,
}

/// Defers latency tuning until the security outcome has been delivered.
///
/// Pairing completion carries the bond material needed for reconnects. BLE
/// controller events use a small fixed queue, so an awaited parameter update
/// must never run ahead of that event.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BleConnectionTimingGate {
    requested: bool,
}

impl BleConnectionTimingGate {
    pub const fn new() -> Self {
        Self { requested: false }
    }

    pub fn on_security_established(&mut self, pairing_candidate: bool, bond_ready: bool) -> bool {
        if self.requested || (pairing_candidate && !bond_ready) {
            false
        } else {
            self.requested = true;
            true
        }
    }
}

impl Default for BleConnectionTimingGate {
    fn default() -> Self {
        Self::new()
    }
}

pub const fn low_latency_ble_connection_timing() -> BleConnectionTiming {
    BleConnectionTiming {
        // Peripheral latency permits skipping idle events only. As soon as an
        // input notification is pending, the peripheral can use the next
        // 7.5-ms connection event without a parameter change on target switch.
        interval_min_us: 7_500,
        interval_max_us: 7_500,
        peripheral_latency: 19,
        supervision_timeout_ms: 4_000,
    }
}

/// Returns whether an established link needs a connection-parameter update.
///
/// The policy values are upper bounds, not exact values. A central that
/// already selected the desired interval with a lower peripheral latency or a
/// shorter but protocol-safe supervision timeout has a more responsive link;
/// renegotiating it only adds control traffic and can disturb the active HID
/// connection.
pub const fn connection_timing_update_required(
    current: BleConnectionParameters,
    desired: BleConnectionTiming,
) -> bool {
    let timeout_us = current.supervision_timeout_ms as u64 * 1_000;
    let minimum_timeout_us =
        2 * (current.peripheral_latency as u64 + 1) * current.interval_us as u64;
    current.interval_us < desired.interval_min_us
        || current.interval_us > desired.interval_max_us
        || current.peripheral_latency > desired.peripheral_latency
        || timeout_us <= minimum_timeout_us
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn low_latency_policy_skips_only_idle_connection_events() {
        let timing = low_latency_ble_connection_timing();

        assert_eq!(timing.interval_min_us, 7_500);
        assert_eq!(timing.interval_max_us, 7_500);
        assert_eq!(timing.peripheral_latency, 19);
        assert!(
            timing.supervision_timeout_ms * 1_000
                > 2 * u32::from(timing.peripheral_latency + 1) * timing.interval_max_us
        );
    }

    #[test]
    fn lower_latency_current_link_does_not_need_a_parameter_update() {
        let desired = low_latency_ble_connection_timing();
        let current = BleConnectionParameters {
            interval_us: 7_500,
            peripheral_latency: 0,
            supervision_timeout_ms: 2_000,
        };

        assert!(!connection_timing_update_required(current, desired));
        assert!(connection_timing_update_required(
            BleConnectionParameters {
                interval_us: 15_000,
                ..current
            },
            desired
        ));
        assert!(connection_timing_update_required(
            BleConnectionParameters {
                peripheral_latency: 20,
                ..current
            },
            desired
        ));
    }

    #[test]
    fn new_pairing_defers_connection_timing_until_pairing_completes() {
        let mut gate = BleConnectionTimingGate::new();

        assert!(!gate.on_security_established(true, false));
        assert!(gate.on_security_established(true, true));
        assert!(!gate.on_security_established(true, true));
    }

    #[test]
    fn restored_connection_requests_timing_when_encryption_is_observed() {
        let mut gate = BleConnectionTimingGate::new();

        assert!(gate.on_security_established(false, false));
        assert!(!gate.on_security_established(false, false));
    }
}
