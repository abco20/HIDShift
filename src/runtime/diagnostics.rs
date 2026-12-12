use super::{
    BridgeRuntime, BridgeStatus, ManagementDiagnostics, ManagementHistoryEvent,
    RUNTIME_HISTORY_CAPACITY, StatusSnapshot,
};
use crate::ble::connection::BleDisconnectTx;
use crate::ble::notify_queue::MouseAccumulatorStats;
use crate::bridge::BridgeEvent;
use crate::ids::HostId;
use crate::management::ManagementHostTiming;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RuntimeDiagnosticsEvent {
    ResetReason(u8),
    Brownout,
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

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct RuntimeDiagnosticsState<const HOSTS: usize> {
    pub(super) diagnostics: ManagementDiagnostics,
    pub(super) history: heapless::Deque<ManagementHistoryEvent, RUNTIME_HISTORY_CAPACITY>,
    next_history_sequence: u16,
    host_last_connected_seconds: [u32; HOSTS],
    host_last_disconnected_seconds: [u32; HOSTS],
    host_last_disconnect_reason: [u8; HOSTS],
    status_sequence: u64,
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

    pub(super) fn host_timing(&self, host_id: HostId) -> Option<ManagementHostTiming> {
        let index = host_id.slot_index_in(HOSTS)?;
        Some(ManagementHostTiming {
            host_id,
            last_connected_seconds: self.host_last_connected_seconds[index],
            last_disconnected_seconds: self.host_last_disconnected_seconds[index],
            last_disconnect_reason: self.host_last_disconnect_reason[index],
        })
    }

    pub(super) fn observe_bridge_event(&mut self, event: &BridgeEvent) {
        let (kind, subject) = match *event {
            BridgeEvent::HostConnected { host_id } => {
                if let Some(index) = host_id.slot_index_in(HOSTS) {
                    self.host_last_connected_seconds[index] = self.diagnostics.uptime_seconds;
                }
                (1, host_id.0)
            }
            BridgeEvent::HostDisconnected { host_id } => {
                if let Some(index) = host_id.slot_index_in(HOSTS) {
                    self.host_last_disconnected_seconds[index] = self.diagnostics.uptime_seconds;
                }
                (2, host_id.0)
            }
            BridgeEvent::EnterPairingMode { session } => (6, session.host_id.0),
            _ => return,
        };
        self.record_history(kind, subject);
    }

    pub(super) fn record_history(&mut self, kind: u8, subject: u8) {
        if self.history.is_full() {
            let _ = self.history.pop_front();
        }
        let event = ManagementHistoryEvent {
            kind,
            sequence: self.next_history_sequence,
            timestamp_seconds: self.diagnostics.uptime_seconds,
            subject,
            detail: 0,
            vendor_id: 0,
            product_id: 0,
        };
        self.next_history_sequence = self.next_history_sequence.wrapping_add(1);
        let _ = self.history.push_back(event);
    }

    pub(super) fn record_ble_disconnect(
        &mut self,
        host_id: HostId,
        reason: u8,
        tx: BleDisconnectTx,
    ) {
        let count = &mut self.diagnostics.ble_disconnect_count;
        *count = count.saturating_add(1);
        if let Some(index) = host_id.slot_index_in(HOSTS) {
            self.host_last_disconnect_reason[index] = reason;
        }
        // The bridge transition and its diagnostics share a single control
        // message. No other input can interleave before the history is updated.
        if let Some(entry) = self.history.back_mut()
            && entry.kind == 2
            && entry.subject == host_id.0
        {
            entry.detail = reason;
            entry.set_ble_disconnect_tx(tx);
        }
    }

    pub(super) fn apply_event(&mut self, event: RuntimeDiagnosticsEvent) {
        use RuntimeDiagnosticsEvent::*;
        let diagnostics = &mut self.diagnostics;
        let counters = &mut self.counters;
        match event {
            ResetReason(reason) => diagnostics.reset_reason = reason,
            Brownout => diagnostics.brownout_count = diagnostics.brownout_count.saturating_add(1),
            BleNotifyFailed => {
                diagnostics.ble_notify_failure_count =
                    diagnostics.ble_notify_failure_count.saturating_add(1);
                counters.ble_notify_dropped = counters.ble_notify_dropped.saturating_add(1);
            }
            BleNotifyTimedOut { .. } | BleManagementNotifyTimedOut => {
                diagnostics.ble_notify_failure_count =
                    diagnostics.ble_notify_failure_count.saturating_add(1);
                counters.ble_notify_timeouts = counters.ble_notify_timeouts.saturating_add(1);
                if matches!(
                    event,
                    BleNotifyTimedOut {
                        critical_release: true
                    }
                ) {
                    counters.critical_release_failures =
                        counters.critical_release_failures.saturating_add(1);
                }
            }
            UsbLedWriteTimedOut => {
                counters.usb_led_write_timeouts = counters.usb_led_write_timeouts.saturating_add(1);
            }
            UsbError => diagnostics.usb_error_count = diagnostics.usb_error_count.saturating_add(1),
            FlashWrite { success: true } => {
                diagnostics.flash_write_count = diagnostics.flash_write_count.saturating_add(1);
            }
            FlashWrite { success: false } => {
                diagnostics.flash_failure_count = diagnostics.flash_failure_count.saturating_add(1);
            }
        }
    }
}

impl<const HOSTS: usize, const USB_INTERFACES: usize> BridgeRuntime<HOSTS, USB_INTERFACES> {
    pub fn observe_transport_metrics(&mut self, metrics: RuntimeTransportMetrics) {
        fn observe_depth(peak: &mut u16, depth: usize) {
            *peak = (*peak).max(depth.min(u16::MAX as usize) as u16);
        }

        let counters = &mut self.diagnostics_state.counters;
        observe_depth(
            &mut counters.runtime_input_queue_high_watermark,
            metrics.runtime_input_depth,
        );
        observe_depth(
            &mut counters.ble_control_queue_high_watermark,
            metrics.ble_control_depth,
        );
        observe_depth(
            &mut counters.ble_notify_queue_high_watermark,
            metrics.ble_notify_depth,
        );
        observe_depth(
            &mut counters.usb_command_queue_high_watermark,
            metrics.usb_depth,
        );
        observe_depth(
            &mut counters.storage_queue_high_watermark,
            metrics.storage_depth,
        );
        observe_depth(
            &mut counters.status_queue_high_watermark,
            metrics.status_depth,
        );
        counters.mouse_reports_coalesced = metrics.mouse.reports_coalesced;
        counters.mouse_movement_saturated = metrics.mouse.movement_saturated;
        counters.status_updates_dropped = metrics.status_updates_dropped;
    }

    pub(super) fn next_status_snapshot(&mut self, status: BridgeStatus) -> StatusSnapshot {
        self.diagnostics_state.status_sequence =
            self.diagnostics_state.status_sequence.wrapping_add(1);
        let mut connected_hosts = 0u8;
        for host in self.bridge.state().hosts.hosts().iter().flatten() {
            if host.connected {
                connected_hosts |= host.host_id.slot_mask();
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
