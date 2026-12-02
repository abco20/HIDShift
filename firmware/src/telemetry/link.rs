use embassy_time::Instant;
use hidshift::input::KeyboardLedState;
use hidshift::interchip::{LinkFrame, MirrorControlRequest, RawEndpointReport};

use super::InputTrace;

#[cfg(feature = "hardware-e2e")]
use hidshift::interchip::{
    RecordIter, StandardInputReport,
    message::{RECORD_RAW_ENDPOINT_IN, RECORD_STANDARD_INPUT_REPORT},
    usb_input::UsbCompletionTiming,
};

pub(crate) struct LinkTrace {
    #[cfg(feature = "hardware-e2e")]
    pending: super::wired::PendingTraces,
}

impl LinkTrace {
    pub(crate) const fn new() -> Self {
        Self {
            #[cfg(feature = "hardware-e2e")]
            pending: super::wired::PendingTraces::new(),
        }
    }

    #[inline(always)]
    pub(crate) fn dequeue(&mut self, _trace: InputTrace) -> u16 {
        #[cfg(feature = "hardware-e2e")]
        return self
            .pending
            .register(_trace.wired, Instant::now().as_micros());
        #[cfg(not(feature = "hardware-e2e"))]
        0
    }

    #[inline(always)]
    pub(crate) fn fifo_written(&mut self, _frame: &LinkFrame, _timing: UartWriteTrace) {
        #[cfg(feature = "hardware-e2e")]
        if let Some(id) = measured_input_sequence(_frame) {
            self.pending
                .fifo_written(id, Instant::now().as_micros(), _timing.async_us);
        }
    }

    #[inline(always)]
    pub(crate) fn complete(&mut self, _data: &[u8], _now: Instant) -> Result<(), ()> {
        #[cfg(feature = "hardware-e2e")]
        {
            let (timing, sequences) = UsbCompletionTiming::decode(_data).ok_or(())?;
            for sequence in sequences {
                self.pending.complete(sequence, _now.as_micros(), timing);
            }
        }
        Ok(())
    }
}

#[derive(Default)]
pub(crate) struct UartWriteTrace {
    #[cfg(feature = "hardware-e2e")]
    async_us: Option<u64>,
}

impl UartWriteTrace {
    #[inline(always)]
    pub(crate) fn begin_async(&self) -> Option<Instant> {
        #[cfg(feature = "hardware-e2e")]
        return Some(Instant::now());
        #[cfg(not(feature = "hardware-e2e"))]
        None
    }

    #[inline(always)]
    pub(crate) fn end_async(&mut self, _started: Option<Instant>) {
        #[cfg(feature = "hardware-e2e")]
        if let Some(started) = _started {
            self.async_us = Some(self.async_us.unwrap_or(0) + started.elapsed().as_micros());
        }
    }
}

#[inline(always)]
pub(crate) fn force_async_uart_write() -> bool {
    #[cfg(feature = "hardware-e2e")]
    return super::wired::FORCE_ASYNC_WRITE.load(core::sync::atomic::Ordering::Relaxed);
    #[cfg(not(feature = "hardware-e2e"))]
    false
}

#[inline(always)]
pub(crate) fn link_mute_until(_now_ms: u64) -> Option<u64> {
    #[cfg(feature = "hardware-e2e")]
    return super::mirror_fault::mute_until(_now_ms);
    #[cfg(not(feature = "hardware-e2e"))]
    None
}

#[inline(always)]
pub(crate) async fn wait_for_link_mute() {
    #[cfg(feature = "hardware-e2e")]
    super::mirror_fault::wait_for_mute_request().await;
    #[cfg(not(feature = "hardware-e2e"))]
    core::future::pending::<()>().await;
}

#[inline(always)]
pub(crate) fn link_retransmitted(_sequence: u16) {
    #[cfg(feature = "hardware-e2e")]
    if super::mirror_fault::observe_retransmission(_sequence) {
        log::info!("@HIDSHIFT-MIRROR:LINK_CRC_RETRIED,{}", _sequence);
    }
}

#[inline(always)]
pub(crate) fn before_link_write(_frame: &LinkFrame, _bytes: &mut [u8]) {
    #[cfg(feature = "hardware-e2e")]
    if is_e2e_faultable_input(_frame)
        && super::mirror_fault::corrupt_tx_if_requested(_frame.header.tx_sequence, _bytes)
    {
        log::info!(
            "@HIDSHIFT-MIRROR:LINK_CRC_INJECTED,{}",
            _frame.header.tx_sequence
        );
    }
}

#[cfg(feature = "hardware-e2e")]
fn measured_input_sequence(frame: &LinkFrame) -> Option<u16> {
    let record = RecordIter::new(frame.payload(), frame.header.record_count)
        .next()?
        .ok()?;
    if record.record_type != RECORD_STANDARD_INPUT_REPORT {
        return None;
    }
    let report = StandardInputReport::decode(record.data).ok()?;
    (report.sequence != 0).then_some(report.sequence)
}

#[cfg(feature = "hardware-e2e")]
fn is_e2e_faultable_input(frame: &LinkFrame) -> bool {
    RecordIter::new(frame.payload(), frame.header.record_count).any(|record| {
        record.is_ok_and(|record| {
            matches!(
                record.record_type,
                RECORD_RAW_ENDPOINT_IN | RECORD_STANDARD_INPUT_REPORT
            )
        })
    })
}

#[inline(always)]
pub(crate) fn wired_leds(_leds: KeyboardLedState) {
    #[cfg(feature = "hardware-e2e")]
    log::info!("@HIDSHIFT-MIRROR:WIRED_LEDS,{:02X}", _leds.bits());
}

#[inline(always)]
pub(crate) fn raw_out(_report: RawEndpointReport) {
    #[cfg(feature = "hardware-e2e")]
    log::info!(
        "@HIDSHIFT-MIRROR:RAW_OUT,{:02X},{},{:02X?}",
        _report.endpoint_address,
        _report.data().len(),
        _report.data()
    );
    #[cfg(feature = "hardware-e2e")]
    log::info!(
        "@HIDSHIFT-MIRROR:RAW_OUT_CRC,{:02X},{},{:04X}",
        _report.endpoint_address,
        _report.data().len(),
        hidshift::checksum::crc16_ccitt_false(_report.data())
    );
}

#[inline(always)]
pub(crate) fn mirror_control_request(_request: MirrorControlRequest) {
    #[cfg(feature = "hardware-e2e")]
    log::info!(
        "@HIDSHIFT-MIRROR:CONTROL_REQUEST,{},{:02X?},{},{:04X}",
        _request.request_id,
        _request.setup_packet,
        _request.data().len(),
        hidshift::checksum::crc16_ccitt_false(_request.data())
    );
}
