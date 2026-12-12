use super::{BLE_DEVICE_NAME, MANAGEMENT_SERVICE_UUID_LE};
use crate::{platform::ble_bonds, telemetry};
use core::future::pending;
use embassy_time::{Instant, Timer};
use hidshift::ble::connection::BlePeerIdentity;
use hidshift::ble::control::BleControlState;
use hidshift::ble::reconnect::{BleAdvertisingMode, BleConnectionPolicy, BlePeerAdmission};
use hidshift::ids::HostId;
use trouble_host::prelude::*;

fn connection_peer_identity<P>(conn: &Connection<'_, P>) -> BlePeerIdentity
where
    P: PacketPool,
{
    let identity = conn.peer_identity();
    BlePeerIdentity {
        peer_address: identity.bd_addr.into_inner(),
        peer_address_kind: ble_bonds::stored_address_kind(conn.peer_addr_kind()),
        peer_irk: identity.irk.map(|irk| irk.to_le_bytes()),
    }
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum ConnectionRejection {
    Immediate,
    PairingBackoff,
}

pub(super) fn admit_ble_connection<P: PacketPool>(
    conn: &Connection<'_, P>,
    control: &mut BleControlState,
    policy: BleConnectionPolicy,
) -> Result<(HostId, BlePeerIdentity, bool), ConnectionRejection> {
    let peer = connection_peer_identity(conn);
    let now_ms = Instant::now().as_millis();
    match policy.admit(control.profiles(), peer) {
        BlePeerAdmission::Reconnect(host) => Ok((
            host.host_id,
            host.bond.map_or(peer, BlePeerIdentity::from_bond),
            false,
        )),
        BlePeerAdmission::Pair(host) if telemetry::pairing_peer_allowed(host, peer) => {
            if control.pairing_backoff_remaining_ms(peer, now_ms).is_some() {
                return Err(ConnectionRejection::PairingBackoff);
            }
            Ok((host, peer, true))
        }
        BlePeerAdmission::RejectBonded(host) => {
            let host_id = host.host_id;
            let identity = host.bond.map_or(peer, BlePeerIdentity::from_bond);
            if control.pairing_host().is_none() {
                return Err(ConnectionRejection::Immediate);
            }
            if control.record_pairing_rejection(identity, now_ms) {
                log::debug!("firmware: reconnect disabled for BLE host={}", host_id.0);
                Err(ConnectionRejection::Immediate)
            } else {
                Err(ConnectionRejection::PairingBackoff)
            }
        }
        BlePeerAdmission::Pair(_) => Err(if control.record_pairing_rejection(peer, now_ms) {
            ConnectionRejection::Immediate
        } else {
            ConnectionRejection::PairingBackoff
        }),
        BlePeerAdmission::RejectUnknown => Err(ConnectionRejection::Immediate),
    }
}

pub(super) fn reject_ble_connection<P>(conn: &Connection<'_, P>)
where
    P: PacketPool,
{
    let _ = conn.set_bondable(false);
    conn.disconnect();
}

pub(super) async fn advertise<'values, C: Controller>(
    peripheral: &mut Peripheral<'values, C, DefaultPacketPool>,
    mode: Option<BleAdvertisingMode>,
    pairing_retry: bool,
) -> Result<Option<Connection<'values, DefaultPacketPool>>, BleHostError<C::Error>> {
    let filter_policy = match mode {
        Some(BleAdvertisingMode::Off) => return pending().await,
        Some(BleAdvertisingMode::Filtered) => AdvFilterPolicy::FilterConn,
        Some(BleAdvertisingMode::Pairing) => {
            // An open pairing window must admit unknown addresses at the
            // controller. Repeated rejects get a short radio cooldown without
            // blocking GATT, extending the window, or stalling other input.
            if pairing_retry {
                Timer::after_millis(250).await;
            }
            AdvFilterPolicy::Unfiltered
        }
        None => {
            // List programming failed. Retry with advertising stopped.
            Timer::after_millis(250).await;
            return Ok(None);
        }
    };
    let mut adv_data = [0; 31];
    let len = AdStructure::encode_slice(
        &[
            AdStructure::Flags(LE_GENERAL_DISCOVERABLE | BR_EDR_NOT_SUPPORTED),
            AdStructure::ServiceUuids16(&[[0x12, 0x18]]),
            AdStructure::CompleteLocalName(BLE_DEVICE_NAME.as_bytes()),
        ],
        &mut adv_data,
    )?;
    let mut scan_data = [0; 31];
    let scan_len = AdStructure::encode_slice(
        &[AdStructure::ServiceUuids128(&[MANAGEMENT_SERVICE_UUID_LE])],
        &mut scan_data,
    )?;

    let parameters = AdvertisementParameters {
        filter_policy,
        ..Default::default()
    };
    let advertiser = peripheral
        .advertise(
            &parameters,
            Advertisement::ConnectableScannableUndirected {
                adv_data: &adv_data[..len],
                scan_data: &scan_data[..scan_len],
            },
        )
        .await?;

    log::debug!("firmware: waiting for BLE connection");
    Ok(Some(advertiser.accept().await?))
}
