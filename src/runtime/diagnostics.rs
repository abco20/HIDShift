use crate::ble::notify_queue::MouseAccumulatorStats;
use crate::ids::HostId;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RuntimeDiagnosticsEvent {
    ResetReason(u8),
    Brownout,
    BleDisconnected { host_id: HostId, reason: u8 },
    BleNotifyFailed,
    BleNotifyTimedOut { critical_release: bool },
    BleManagementNotifyTimedOut,
    UsbLedWriteTimedOut,
    UsbError,
    FlashWrite { success: bool },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RuntimeCounters {
    pub runtime_input_queue_high_watermark: u16,
    pub ble_control_queue_high_watermark: u16,
    pub ble_notify_queue_high_watermark: u16,
    pub usb_command_queue_high_watermark: u16,
    pub storage_queue_high_watermark: u16,
    pub status_queue_high_watermark: u16,
    pub ble_notify_dropped: u32,
    pub ble_notify_timeouts: u32,
    pub critical_release_failures: u32,
    pub mouse_reports_coalesced: u32,
    pub mouse_movement_saturated: u32,
    pub mirror_non_target_input_dropped: u32,
    pub status_updates_dropped: u32,
    pub usb_led_write_timeouts: u32,
}

impl RuntimeCounters {
    pub const fn new() -> Self {
        Self {
            runtime_input_queue_high_watermark: 0,
            ble_control_queue_high_watermark: 0,
            ble_notify_queue_high_watermark: 0,
            usb_command_queue_high_watermark: 0,
            storage_queue_high_watermark: 0,
            status_queue_high_watermark: 0,
            ble_notify_dropped: 0,
            ble_notify_timeouts: 0,
            critical_release_failures: 0,
            mouse_reports_coalesced: 0,
            mouse_movement_saturated: 0,
            mirror_non_target_input_dropped: 0,
            status_updates_dropped: 0,
            usb_led_write_timeouts: 0,
        }
    }
}

impl Default for RuntimeCounters {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RuntimeTransportMetrics {
    pub runtime_input_depth: usize,
    pub ble_control_depth: usize,
    pub ble_notify_depth: usize,
    pub usb_depth: usize,
    pub storage_depth: usize,
    pub status_depth: usize,
    pub mouse: MouseAccumulatorStats,
    pub status_updates_dropped: u32,
}

pub(super) fn saturating_depth(depth: usize) -> u16 {
    depth.min(u16::MAX as usize) as u16
}

use super::{
    BridgeRuntime, BridgeStatus, ManagementDiagnostics, ManagementHistoryEvent,
    RUNTIME_HISTORY_CAPACITY, StatusSnapshot,
};

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct RuntimeDiagnosticsState<const HOSTS: usize> {
    pub(super) diagnostics: ManagementDiagnostics,
    pub(super) history: heapless::Deque<ManagementHistoryEvent, RUNTIME_HISTORY_CAPACITY>,
    pub(super) next_history_sequence: u16,
    pub(super) host_last_connected_seconds: [u32; HOSTS],
    pub(super) host_last_disconnected_seconds: [u32; HOSTS],
    pub(super) host_last_disconnect_reason: [u8; HOSTS],
    pub(super) status_sequence: u64,
    pub(super) counters: RuntimeCounters,
}

impl<const HOSTS: usize> RuntimeDiagnosticsState<HOSTS> {
    pub(super) const fn new() -> Self {
        Self {
            diagnostics: ManagementDiagnostics {
                uptime_seconds: 0,
                reset_reason: 0,
                brownout_count: 0,
                ble_disconnect_count: 0,
                ble_notify_failure_count: 0,
                usb_error_count: 0,
                flash_write_count: 0,
                flash_failure_count: 0,
            },
            history: heapless::Deque::new(),
            next_history_sequence: 0,
            host_last_connected_seconds: [0; HOSTS],
            host_last_disconnected_seconds: [0; HOSTS],
            host_last_disconnect_reason: [0; HOSTS],
            status_sequence: 0,
            counters: RuntimeCounters::new(),
        }
    }
}

impl<const HOSTS: usize, const USB_INTERFACES: usize> BridgeRuntime<HOSTS, USB_INTERFACES> {
    pub fn observe_transport_metrics(&mut self, metrics: RuntimeTransportMetrics) {
        self.diagnostics_state
            .counters
            .runtime_input_queue_high_watermark = self
            .diagnostics_state
            .counters
            .runtime_input_queue_high_watermark
            .max(saturating_depth(metrics.runtime_input_depth));
        self.diagnostics_state
            .counters
            .ble_control_queue_high_watermark = self
            .diagnostics_state
            .counters
            .ble_control_queue_high_watermark
            .max(saturating_depth(metrics.ble_control_depth));
        self.diagnostics_state
            .counters
            .ble_notify_queue_high_watermark = self
            .diagnostics_state
            .counters
            .ble_notify_queue_high_watermark
            .max(saturating_depth(metrics.ble_notify_depth));
        self.diagnostics_state
            .counters
            .usb_command_queue_high_watermark = self
            .diagnostics_state
            .counters
            .usb_command_queue_high_watermark
            .max(saturating_depth(metrics.usb_depth));
        self.diagnostics_state.counters.storage_queue_high_watermark = self
            .diagnostics_state
            .counters
            .storage_queue_high_watermark
            .max(saturating_depth(metrics.storage_depth));
        self.diagnostics_state.counters.status_queue_high_watermark = self
            .diagnostics_state
            .counters
            .status_queue_high_watermark
            .max(saturating_depth(metrics.status_depth));
        self.diagnostics_state.counters.mouse_reports_coalesced = metrics.mouse.reports_coalesced;
        self.diagnostics_state.counters.mouse_movement_saturated = metrics.mouse.movement_saturated;
        self.diagnostics_state.counters.status_updates_dropped = metrics.status_updates_dropped;
    }

    pub(super) fn record_history(
        &mut self,
        kind: u8,
        subject: u8,
        detail: u8,
        vendor_id: u16,
        product_id: u16,
    ) {
        if self.diagnostics_state.history.is_full() {
            let _ = self.diagnostics_state.history.pop_front();
        }
        let event = ManagementHistoryEvent {
            kind,
            sequence: self.diagnostics_state.next_history_sequence,
            timestamp_seconds: self.now_ms.saturating_div(1000).min(u32::MAX as u64) as u32,
            subject,
            detail,
            vendor_id,
            product_id,
        };
        self.diagnostics_state.next_history_sequence =
            self.diagnostics_state.next_history_sequence.wrapping_add(1);
        let _ = self.diagnostics_state.history.push_back(event);
    }

    pub(super) fn apply_diagnostics_event(&mut self, event: RuntimeDiagnosticsEvent) {
        match event {
            RuntimeDiagnosticsEvent::ResetReason(reason) => {
                self.diagnostics_state.diagnostics.reset_reason = reason
            }
            RuntimeDiagnosticsEvent::Brownout => {
                self.diagnostics_state.diagnostics.brownout_count = self
                    .diagnostics_state
                    .diagnostics
                    .brownout_count
                    .saturating_add(1)
            }
            RuntimeDiagnosticsEvent::BleDisconnected { host_id, reason } => {
                self.diagnostics_state.diagnostics.ble_disconnect_count = self
                    .diagnostics_state
                    .diagnostics
                    .ble_disconnect_count
                    .saturating_add(1);
                if let Some(last) = self.diagnostics_state.history.back_mut()
                    && last.kind == 2
                    && last.subject == host_id.0
                {
                    last.detail = reason;
                } else {
                    self.record_history(2, host_id.0, reason, 0, 0);
                }
                if let Some(value) = host_id.0.checked_sub(1).and_then(|index| {
                    self.diagnostics_state
                        .host_last_disconnect_reason
                        .get_mut(index as usize)
                }) {
                    *value = reason;
                }
            }
            RuntimeDiagnosticsEvent::BleNotifyFailed => {
                self.diagnostics_state.diagnostics.ble_notify_failure_count = self
                    .diagnostics_state
                    .diagnostics
                    .ble_notify_failure_count
                    .saturating_add(1);
                self.diagnostics_state.counters.ble_notify_dropped = self
                    .diagnostics_state
                    .counters
                    .ble_notify_dropped
                    .saturating_add(1);
            }
            RuntimeDiagnosticsEvent::BleNotifyTimedOut { critical_release } => {
                self.diagnostics_state.diagnostics.ble_notify_failure_count = self
                    .diagnostics_state
                    .diagnostics
                    .ble_notify_failure_count
                    .saturating_add(1);
                self.diagnostics_state.counters.ble_notify_timeouts = self
                    .diagnostics_state
                    .counters
                    .ble_notify_timeouts
                    .saturating_add(1);
                if critical_release {
                    self.diagnostics_state.counters.critical_release_failures = self
                        .diagnostics_state
                        .counters
                        .critical_release_failures
                        .saturating_add(1);
                }
            }
            RuntimeDiagnosticsEvent::BleManagementNotifyTimedOut => {
                self.diagnostics_state.diagnostics.ble_notify_failure_count = self
                    .diagnostics_state
                    .diagnostics
                    .ble_notify_failure_count
                    .saturating_add(1);
                self.diagnostics_state.counters.ble_notify_timeouts = self
                    .diagnostics_state
                    .counters
                    .ble_notify_timeouts
                    .saturating_add(1);
            }
            RuntimeDiagnosticsEvent::UsbLedWriteTimedOut => {
                self.diagnostics_state.counters.usb_led_write_timeouts = self
                    .diagnostics_state
                    .counters
                    .usb_led_write_timeouts
                    .saturating_add(1);
            }
            RuntimeDiagnosticsEvent::UsbError => {
                self.diagnostics_state.diagnostics.usb_error_count = self
                    .diagnostics_state
                    .diagnostics
                    .usb_error_count
                    .saturating_add(1)
            }
            RuntimeDiagnosticsEvent::FlashWrite { success: true } => {
                self.diagnostics_state.diagnostics.flash_write_count = self
                    .diagnostics_state
                    .diagnostics
                    .flash_write_count
                    .saturating_add(1)
            }
            RuntimeDiagnosticsEvent::FlashWrite { success: false } => {
                self.diagnostics_state.diagnostics.flash_failure_count = self
                    .diagnostics_state
                    .diagnostics
                    .flash_failure_count
                    .saturating_add(1)
            }
        }
    }

    pub(super) fn next_status_snapshot(&mut self, status: BridgeStatus) -> StatusSnapshot {
        self.diagnostics_state.status_sequence =
            self.diagnostics_state.status_sequence.wrapping_add(1);
        let mut connected_hosts = 0u8;
        for host in self.bridge.state().hosts.hosts().iter().flatten() {
            if host.connected && (1..=8).contains(&host.host_id.0) {
                connected_hosts |= 1 << (host.host_id.0 - 1);
            }
        }
        StatusSnapshot {
            sequence: self.diagnostics_state.status_sequence,
            active_host: status.active_target,
            connected_hosts,
            pairing_host: status.pairable_host,
            usb_interface_count: self
                .bridge
                .state()
                .usb_hid_interfaces
                .iter()
                .flatten()
                .count() as u8,
            quiescing: false,
            bridge_stats: self.bridge.state().data_plane.stats,
            runtime_counters: self.diagnostics_state.counters,
        }
    }
}
