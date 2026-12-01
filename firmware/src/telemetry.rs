//! Hardware E2E observation points. Production hooks compile away.
use hidshift::runtime::BleTaskCommand;

#[cfg(feature = "hardware-e2e")]
mod stamps;

#[derive(Clone, Copy)]
pub(crate) struct InputTrace {
    #[cfg(feature = "hardware-e2e")]
    pub(crate) wired: Option<hidshift::e2e::WiredInputTrace>,
}

impl InputTrace {
    pub(crate) const fn empty() -> Self {
        Self {
            #[cfg(feature = "hardware-e2e")]
            wired: None,
        }
    }

    #[inline(always)]
    pub(crate) fn queued(&mut self, _depth: usize) {
        #[cfg(feature = "hardware-e2e")]
        if let Some(trace) = &mut self.wired {
            trace.uart_depth = _depth as u8;
        }
    }
}

#[inline(always)]
pub(crate) fn runtime_received() -> u64 {
    #[cfg(feature = "hardware-e2e")]
    {
        let now = embassy_time::Instant::now().as_micros();
        stamps::record_runtime(now);
        now
    }
    #[cfg(not(feature = "hardware-e2e"))]
    0
}

#[inline(always)]
pub(crate) fn runtime_dispatched(_started: u64, _trace: &mut InputTrace) {
    #[cfg(feature = "hardware-e2e")]
    {
        let now = embassy_time::Instant::now().as_micros();
        stamps::record_runtime_dispatch(now);
        if let Some(trace) = &mut _trace.wired {
            trace.input_processed(_started, now, 0, false);
        }
    }
}

#[inline(always)]
pub(crate) fn ble_queued(_command: BleTaskCommand) {
    #[cfg(feature = "hardware-e2e")]
    if matches!(_command, BleTaskCommand::Notify { .. }) {
        stamps::record_ble_queued(embassy_time::Instant::now().as_micros());
    }
}

#[cfg(feature = "hardware-e2e")]
mod mirror_fault;
#[cfg(feature = "hardware-e2e")]
mod serial;
#[cfg(feature = "hardware-e2e")]
mod wired;

pub(crate) const ENABLED: bool = cfg!(feature = "hardware-e2e");
pub(crate) const WIRED_TEST_MODE: bool = ENABLED && option_env!("HIDSHIFT_E2E_WIRED").is_some();
pub(crate) const SERIAL_LINE_CAPACITY: usize = if ENABLED { 160 } else { 64 };

#[inline(always)]
pub(crate) fn boot(_session: u32, _reset_reason: u8, _brownout: bool) {
    #[cfg(feature = "hardware-e2e")]
    log::info!(
        "@HIDSHIFT-BRIDGE:BOOT,{},{},{}",
        _session,
        _reset_reason,
        u8::from(_brownout)
    );
}

#[inline(always)]
pub(crate) fn serial_ready() {
    #[cfg(feature = "hardware-e2e")]
    log::info!("@HIDSHIFT-E2E:READY,1");
}

#[inline(always)]
pub(crate) async fn serial_line(_line: &[u8], _session: u32) {
    #[cfg(feature = "hardware-e2e")]
    serial::serial_line(_line, _session).await;
}

#[inline(always)]
pub(crate) fn spawn_wired() {
    #[cfg(feature = "hardware-e2e")]
    crate::spawn_wired_io(wired::injection_task(), "wired-injection");
}

#[inline(always)]
pub(crate) fn spawn_serial(
    _spawner: &embassy_executor::Spawner,
    _device: crate::platform::mirror_uart::DeviceCommandSender,
) {
    #[cfg(feature = "hardware-e2e")]
    serial::spawn(_spawner, _device);
}

mod ble;
pub(crate) use ble::*;

mod link;
pub(crate) use link::*;
