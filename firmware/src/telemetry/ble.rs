use bt_hci::cmd::le::LeAddDeviceToFilterAcceptList;
use bt_hci::controller::ControllerCmdSync;
#[cfg(feature = "hardware-e2e")]
use embassy_time::Instant;
use trouble_host::prelude::*;

#[inline(always)]
pub(crate) fn primary_pairing_peer_allowed(_peer: impl FnOnce() -> [u8; 6]) -> bool {
    #[cfg(feature = "hardware-e2e")]
    return hidshift::e2e::primary_pairing_peer_allowed(
        option_env!("HIDSHIFT_E2E_LINUX_ONLY") == Some("1"),
        _peer(),
        e2e_linux_address().map(|address| address.into_inner()),
    );
    #[cfg(not(feature = "hardware-e2e"))]
    true
}

#[inline(always)]
pub(crate) async fn configure_e2e_accept_list<C, P>(_stack: &Stack<'_, C, P>)
where
    C: Controller + ControllerCmdSync<LeAddDeviceToFilterAcceptList>,
    P: PacketPool,
{
    #[cfg(feature = "hardware-e2e")]
    {
        let address = BdAddr::new(hidshift::e2e::E2E_PROBE_BLE_ADDRESS_RAW);
        if let Err(error) = _stack
            .command(LeAddDeviceToFilterAcceptList::new(
                AddrKind::RANDOM,
                address,
            ))
            .await
        {
            log::error!("firmware: E2E accept-list add failed: {:?}", error);
        }
        match e2e_linux_address() {
            Some(address) => {
                if let Err(error) = _stack
                    .command(LeAddDeviceToFilterAcceptList::new(
                        AddrKind::PUBLIC,
                        address,
                    ))
                    .await
                {
                    log::error!("firmware: E2E Linux accept-list add failed: {:?}", error);
                }
            }
            None => log::error!("firmware: E2E Linux controller address is missing"),
        }
    }
}

#[inline(always)]
pub(crate) async fn run_ble<C, P>(
    runner: &mut Runner<'_, C, P>,
) -> Result<(), BleHostError<C::Error>>
where
    C: Controller,
    P: PacketPool,
{
    #[cfg(feature = "hardware-e2e")]
    return runner.run_with_tx_observer(observe_ble_hci_tx).await;
    #[cfg(not(feature = "hardware-e2e"))]
    runner.run().await
}

#[cfg(feature = "hardware-e2e")]
fn e2e_linux_address() -> Option<BdAddr> {
    let value = option_env!("HIDSHIFT_E2E_LINUX_ADDRESS")?;
    let mut visible = [0u8; 6];
    let mut parts = value.split(':');
    for byte in &mut visible {
        *byte = u8::from_str_radix(parts.next()?, 16).ok()?;
    }
    if parts.next().is_some() {
        return None;
    }
    visible.reverse();
    Some(BdAddr::new(visible))
}

#[inline(always)]
pub(crate) fn observe_ble_hci_tx(_stage: TxObserverStage, _pdu: &[u8]) {
    #[cfg(feature = "hardware-e2e")]
    {
        let now_us = Instant::now().as_micros();
        match _stage {
            TxObserverStage::Prepared => super::stamps::record_tx_prepared(_pdu, now_us),
            TxObserverStage::Dequeued => super::stamps::record_hci_dequeue(_pdu, now_us),
            TxObserverStage::CreditGranted => super::stamps::record_hci_credit(_pdu, now_us),
            TxObserverStage::Submitted => super::stamps::record_hci_submit(_pdu, now_us),
        }
    }
}

#[cfg(feature = "hardware-e2e")]
const fn phy_telemetry_value(phy: PhyKind) -> u8 {
    match phy {
        PhyKind::Le1M => 1,
        PhyKind::Le2M => 2,
        PhyKind::LeCoded => 3,
        PhyKind::LeCodedS2 => 4,
    }
}

#[inline(always)]
pub(crate) fn ble_received(_command: hidshift::runtime::BleTaskCommand) {
    #[cfg(feature = "hardware-e2e")]
    if matches!(_command, hidshift::runtime::BleTaskCommand::Notify { .. }) {
        super::stamps::record_ble_receive(Instant::now().as_micros());
    }
}

#[inline(always)]
pub(crate) fn ble_connected(_params: impl FnOnce() -> trouble_host::connection::ConnParams) {
    #[cfg(feature = "hardware-e2e")]
    {
        let params = _params();
        super::stamps::record_ble_connected(
            params.conn_interval.as_micros() as u32,
            params.peripheral_latency,
            params.supervision_timeout.as_millis() as u32,
        );
    }
}

#[inline(always)]
pub(crate) fn ble_connection_parameters(_interval_us: u32, _latency: u16, _timeout_ms: u32) {
    #[cfg(feature = "hardware-e2e")]
    super::stamps::record_ble_connection_parameters(_interval_us, _latency, _timeout_ms);
}

#[inline(always)]
pub(crate) fn ble_phy(_tx: PhyKind, _rx: PhyKind) {
    #[cfg(feature = "hardware-e2e")]
    super::stamps::record_ble_phy(phy_telemetry_value(_tx), phy_telemetry_value(_rx));
}

#[inline(always)]
pub(crate) fn notify_started() {
    #[cfg(feature = "hardware-e2e")]
    super::stamps::record_notify_start(Instant::now().as_micros());
}

#[inline(always)]
pub(crate) fn ble_disconnected() {
    #[cfg(feature = "hardware-e2e")]
    super::stamps::record_ble_disconnected();
}
