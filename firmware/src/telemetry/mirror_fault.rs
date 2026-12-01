use core::cell::Cell;

use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::signal::Signal;
use portable_atomic::{AtomicU32, Ordering};

static TX_CRC_FAILURES_REMAINING: AtomicU32 = AtomicU32::new(0);
static LAST_CORRUPTED_SEQUENCE: AtomicU32 = AtomicU32::new(0);
static TX_CRC_FAILURES_INJECTED: AtomicU32 = AtomicU32::new(0);
static TX_CRC_RETRANSMISSIONS_OBSERVED: AtomicU32 = AtomicU32::new(0);
// Xtensa's emulated 64-bit atomics pull in a shared 4 KiB lock table.
static LINK_MUTE_UNTIL_MS: critical_section::Mutex<Cell<u64>> =
    critical_section::Mutex::new(Cell::new(0));
static LINK_MUTE_CHANGED: Signal<CriticalSectionRawMutex, ()> = Signal::new();

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LinkFaultSnapshot {
    pub crc_failures_remaining: u32,
    pub crc_failures_injected: u32,
    pub crc_retransmissions_observed: u32,
}

pub fn request_tx_crc_failures(count: u32) {
    TX_CRC_FAILURES_REMAINING.fetch_add(count, Ordering::Relaxed);
}

pub fn request_link_mute(now_ms: u64, duration_ms: u32) {
    set_mute_deadline(now_ms + u64::from(duration_ms));
    LINK_MUTE_CHANGED.signal(());
}

pub fn mute_until(now_ms: u64) -> Option<u64> {
    let deadline = critical_section::with(|cs| LINK_MUTE_UNTIL_MS.borrow(cs).get());
    (deadline > now_ms).then_some(deadline)
}

pub async fn wait_for_mute_request() {
    LINK_MUTE_CHANGED.wait().await;
}

pub fn corrupt_tx_if_requested(sequence: u16, encoded_frame: &mut [u8]) -> bool {
    if sequence == 0 || encoded_frame.len() < 3 || !consume_one(&TX_CRC_FAILURES_REMAINING) {
        return false;
    }
    let corrupted = encoded_frame.len() - 3;
    encoded_frame[corrupted] = if encoded_frame[corrupted] == 1 {
        2
    } else {
        encoded_frame[corrupted] ^ 1
    };
    LAST_CORRUPTED_SEQUENCE.store(u32::from(sequence), Ordering::Relaxed);
    TX_CRC_FAILURES_INJECTED.fetch_add(1, Ordering::Relaxed);
    true
}

pub fn observe_retransmission(sequence: u16) -> bool {
    if LAST_CORRUPTED_SEQUENCE
        .compare_exchange(u32::from(sequence), 0, Ordering::Relaxed, Ordering::Relaxed)
        .is_err()
    {
        return false;
    }
    TX_CRC_RETRANSMISSIONS_OBSERVED.fetch_add(1, Ordering::Relaxed);
    true
}

pub fn snapshot() -> LinkFaultSnapshot {
    LinkFaultSnapshot {
        crc_failures_remaining: TX_CRC_FAILURES_REMAINING.load(Ordering::Relaxed),
        crc_failures_injected: TX_CRC_FAILURES_INJECTED.load(Ordering::Relaxed),
        crc_retransmissions_observed: TX_CRC_RETRANSMISSIONS_OBSERVED.load(Ordering::Relaxed),
    }
}

pub fn reset() {
    TX_CRC_FAILURES_REMAINING.store(0, Ordering::Relaxed);
    LAST_CORRUPTED_SEQUENCE.store(0, Ordering::Relaxed);
    TX_CRC_FAILURES_INJECTED.store(0, Ordering::Relaxed);
    TX_CRC_RETRANSMISSIONS_OBSERVED.store(0, Ordering::Relaxed);
    set_mute_deadline(0);
    LINK_MUTE_CHANGED.signal(());
}

fn set_mute_deadline(deadline: u64) {
    critical_section::with(|cs| LINK_MUTE_UNTIL_MS.borrow(cs).set(deadline));
}

fn consume_one(counter: &AtomicU32) -> bool {
    counter
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
            value.checked_sub(1)
        })
        .is_ok()
}
