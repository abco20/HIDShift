//! Non-blocking timing capture for the hardware E2E feature.
//!
//! Values are read only after the corresponding BLE notification arrives, so
//! instrumentation does not write to UART on the measured input path. Timing
//! storage uses the native 32-bit atomic width: a hardware E2E run completes
//! well inside the 2^32-microsecond (about 71-minute) wrap interval, and the
//! snapshot widens values back to the stable u64 UART protocol.

use portable_atomic::{AtomicU32, Ordering};

static INPUT_SEQUENCE: AtomicU32 = AtomicU32::new(0);
static INGRESS_US: AtomicU32 = AtomicU32::new(0);
static RUNTIME_US: AtomicU32 = AtomicU32::new(0);
static RUNTIME_DISPATCH_US: AtomicU32 = AtomicU32::new(0);
static BLE_QUEUED_US: AtomicU32 = AtomicU32::new(0);
static BLE_RECEIVE_US: AtomicU32 = AtomicU32::new(0);
static NOTIFY_START_US: AtomicU32 = AtomicU32::new(0);
static NOTIFY_DONE_US: AtomicU32 = AtomicU32::new(0);
static HCI_SUBMIT_US: AtomicU32 = AtomicU32::new(0);
static HCI_DEQUEUE_US: AtomicU32 = AtomicU32::new(0);
static HCI_CREDIT_US: AtomicU32 = AtomicU32::new(0);
static MEASURED_TX_FINGERPRINT: AtomicU32 = AtomicU32::new(0);
static INPUT_COUNT: AtomicU32 = AtomicU32::new(0);
static BLE_QUEUED_COUNT: AtomicU32 = AtomicU32::new(0);
static NOTIFY_DONE_COUNT: AtomicU32 = AtomicU32::new(0);
static BLE_CONNECTED: AtomicU32 = AtomicU32::new(0);
static BLE_CONNECTION_INTERVAL_US: AtomicU32 = AtomicU32::new(0);
static BLE_PERIPHERAL_LATENCY: AtomicU32 = AtomicU32::new(0);
static BLE_SUPERVISION_TIMEOUT_MS: AtomicU32 = AtomicU32::new(0);
static BLE_TX_PHY: AtomicU32 = AtomicU32::new(0);
static BLE_RX_PHY: AtomicU32 = AtomicU32::new(0);
static BLE_PARAMETER_UPDATES: AtomicU32 = AtomicU32::new(0);
static BLE_PHY_UPDATES: AtomicU32 = AtomicU32::new(0);

#[derive(Clone, Copy)]
pub struct Snapshot {
    pub sequence: u32,
    pub ingress_us: u64,
    pub runtime_us: u64,
    pub runtime_dispatch_us: u64,
    pub ble_queued_us: u64,
    pub ble_receive_us: u64,
    pub notify_start_us: u64,
    pub notify_done_us: u64,
    pub hci_submit_us: u64,
    pub hci_dequeue_us: u64,
    pub hci_credit_us: u64,
    pub input_count: u32,
    pub ble_queued_count: u32,
    pub notify_done_count: u32,
    pub ble_connected: bool,
    pub ble_connection_interval_us: u32,
    pub ble_peripheral_latency: u16,
    pub ble_supervision_timeout_ms: u32,
    pub ble_tx_phy: u8,
    pub ble_rx_phy: u8,
    pub ble_parameter_updates: u32,
    pub ble_phy_updates: u32,
}

pub fn record_ingress(sequence: u32, now_us: u64) {
    INPUT_COUNT.fetch_add(1, Ordering::Relaxed);
    INGRESS_US.store(timestamp32(now_us), Ordering::Relaxed);
    RUNTIME_US.store(0, Ordering::Relaxed);
    RUNTIME_DISPATCH_US.store(0, Ordering::Relaxed);
    BLE_QUEUED_US.store(0, Ordering::Relaxed);
    BLE_RECEIVE_US.store(0, Ordering::Relaxed);
    NOTIFY_START_US.store(0, Ordering::Relaxed);
    NOTIFY_DONE_US.store(0, Ordering::Relaxed);
    HCI_SUBMIT_US.store(0, Ordering::Relaxed);
    HCI_DEQUEUE_US.store(0, Ordering::Relaxed);
    HCI_CREDIT_US.store(0, Ordering::Relaxed);
    MEASURED_TX_FINGERPRINT.store(0, Ordering::Release);
    INPUT_SEQUENCE.store(sequence, Ordering::Release);
}

pub fn record_runtime(now_us: u64) {
    RUNTIME_US.store(timestamp32(now_us), Ordering::Relaxed);
}

pub fn record_runtime_dispatch(now_us: u64) {
    RUNTIME_DISPATCH_US.store(timestamp32(now_us), Ordering::Relaxed);
}

pub fn record_ble_queued(now_us: u64) {
    count_ble_report();
    BLE_QUEUED_US.store(timestamp32(now_us), Ordering::Relaxed);
}

pub(super) fn count_ble_report() {
    BLE_QUEUED_COUNT.fetch_add(1, Ordering::Relaxed);
}

pub fn record_ble_receive(now_us: u64) {
    BLE_RECEIVE_US.store(timestamp32(now_us), Ordering::Relaxed);
}

pub fn record_notify_start(now_us: u64) {
    NOTIFY_START_US.store(timestamp32(now_us), Ordering::Relaxed);
}

pub fn record_tx_prepared(pdu: &[u8], now_us: u64) {
    MEASURED_TX_FINGERPRINT.store(hidshift::e2e::tx_pdu_fingerprint(pdu), Ordering::Release);
    NOTIFY_DONE_COUNT.fetch_add(1, Ordering::Relaxed);
    NOTIFY_DONE_US.store(timestamp32(now_us), Ordering::Relaxed);
}

pub fn record_hci_submit(pdu: &[u8], now_us: u64) {
    let fingerprint = hidshift::e2e::tx_pdu_fingerprint(pdu);
    if measured_tx_matches(fingerprint) {
        HCI_SUBMIT_US.store(timestamp32(now_us), Ordering::Release);
        let _ = MEASURED_TX_FINGERPRINT.compare_exchange(
            fingerprint,
            0,
            Ordering::AcqRel,
            Ordering::Relaxed,
        );
    }
}

pub fn record_hci_dequeue(pdu: &[u8], now_us: u64) {
    if measured_tx_matches(hidshift::e2e::tx_pdu_fingerprint(pdu)) {
        HCI_DEQUEUE_US.store(timestamp32(now_us), Ordering::Relaxed);
    }
}

pub fn record_hci_credit(pdu: &[u8], now_us: u64) {
    if measured_tx_matches(hidshift::e2e::tx_pdu_fingerprint(pdu)) {
        HCI_CREDIT_US.store(timestamp32(now_us), Ordering::Relaxed);
    }
}

fn measured_tx_matches(fingerprint: u32) -> bool {
    MEASURED_TX_FINGERPRINT.load(Ordering::Acquire) == fingerprint
}

pub fn record_ble_connected(
    connection_interval_us: u32,
    peripheral_latency: u16,
    supervision_timeout_ms: u32,
) {
    BLE_CONNECTION_INTERVAL_US.store(connection_interval_us, Ordering::Relaxed);
    BLE_PERIPHERAL_LATENCY.store(u32::from(peripheral_latency), Ordering::Relaxed);
    BLE_SUPERVISION_TIMEOUT_MS.store(supervision_timeout_ms, Ordering::Relaxed);
    BLE_TX_PHY.store(1, Ordering::Relaxed);
    BLE_RX_PHY.store(1, Ordering::Relaxed);
    BLE_CONNECTED.store(1, Ordering::Release);
}

pub fn record_ble_connection_parameters(
    connection_interval_us: u32,
    peripheral_latency: u16,
    supervision_timeout_ms: u32,
) {
    BLE_CONNECTION_INTERVAL_US.store(connection_interval_us, Ordering::Relaxed);
    BLE_PERIPHERAL_LATENCY.store(u32::from(peripheral_latency), Ordering::Relaxed);
    BLE_SUPERVISION_TIMEOUT_MS.store(supervision_timeout_ms, Ordering::Relaxed);
    BLE_PARAMETER_UPDATES.fetch_add(1, Ordering::Relaxed);
}

pub fn record_ble_phy(tx_phy: u8, rx_phy: u8) {
    BLE_TX_PHY.store(u32::from(tx_phy), Ordering::Relaxed);
    BLE_RX_PHY.store(u32::from(rx_phy), Ordering::Relaxed);
    BLE_PHY_UPDATES.fetch_add(1, Ordering::Relaxed);
}

pub fn record_ble_disconnected() {
    BLE_CONNECTED.store(0, Ordering::Release);
}

pub fn snapshot() -> Snapshot {
    Snapshot {
        sequence: INPUT_SEQUENCE.load(Ordering::Acquire),
        ingress_us: load_timestamp(&INGRESS_US, Ordering::Relaxed),
        runtime_us: load_timestamp(&RUNTIME_US, Ordering::Relaxed),
        runtime_dispatch_us: load_timestamp(&RUNTIME_DISPATCH_US, Ordering::Relaxed),
        ble_queued_us: load_timestamp(&BLE_QUEUED_US, Ordering::Relaxed),
        ble_receive_us: load_timestamp(&BLE_RECEIVE_US, Ordering::Relaxed),
        notify_start_us: load_timestamp(&NOTIFY_START_US, Ordering::Relaxed),
        notify_done_us: load_timestamp(&NOTIFY_DONE_US, Ordering::Relaxed),
        hci_submit_us: load_timestamp(&HCI_SUBMIT_US, Ordering::Acquire),
        hci_dequeue_us: load_timestamp(&HCI_DEQUEUE_US, Ordering::Relaxed),
        hci_credit_us: load_timestamp(&HCI_CREDIT_US, Ordering::Relaxed),
        input_count: INPUT_COUNT.load(Ordering::Relaxed),
        ble_queued_count: BLE_QUEUED_COUNT.load(Ordering::Relaxed),
        notify_done_count: NOTIFY_DONE_COUNT.load(Ordering::Relaxed),
        ble_connected: BLE_CONNECTED.load(Ordering::Acquire) != 0,
        ble_connection_interval_us: BLE_CONNECTION_INTERVAL_US.load(Ordering::Relaxed),
        ble_peripheral_latency: BLE_PERIPHERAL_LATENCY.load(Ordering::Relaxed) as u16,
        ble_supervision_timeout_ms: BLE_SUPERVISION_TIMEOUT_MS.load(Ordering::Relaxed),
        ble_tx_phy: BLE_TX_PHY.load(Ordering::Relaxed) as u8,
        ble_rx_phy: BLE_RX_PHY.load(Ordering::Relaxed) as u8,
        ble_parameter_updates: BLE_PARAMETER_UPDATES.load(Ordering::Relaxed),
        ble_phy_updates: BLE_PHY_UPDATES.load(Ordering::Relaxed),
    }
}

const fn timestamp32(now_us: u64) -> u32 {
    now_us as u32
}

fn load_timestamp(value: &AtomicU32, ordering: Ordering) -> u64 {
    u64::from(value.load(ordering))
}
