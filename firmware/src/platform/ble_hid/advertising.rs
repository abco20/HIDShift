use super::connection::BleControlState;
use super::gatt::Server;
use super::{BLE_DEVICE_NAME, MANAGEMENT_SERVICE_UUID_LE};
use crate::telemetry;
use bt_hci::cmd::le::{LeAddDeviceToFilterAcceptList, LeClearFilterAcceptList};
use bt_hci::controller::ControllerCmdSync;
use core::future::pending;
use hidshift::ble::connection::resolve_bonded_host;
use hidshift::ids::HostId;
use hidshift::storage::{StorageState, StoredAddressKind, StoredHostProfile};
use hidshift::{BlePeerIdentity, bonded_peers_fit_accept_list};
use trouble_host::prelude::*;

fn connection_peer_identity<P>(conn: &GattConnection<'_, '_, P>) -> BlePeerIdentity
where
    P: PacketPool,
{
    let identity = conn.raw().peer_identity();
    BlePeerIdentity {
        peer_address: identity.bd_addr.into_inner(),
        peer_address_kind: if conn.raw().peer_addr_kind() == AddrKind::RANDOM {
            StoredAddressKind::Random
        } else {
            StoredAddressKind::Public
        },
        peer_irk: identity.irk.map(|irk| irk.to_le_bytes()),
    }
}

pub(super) enum BleConnectionAdmission<'storage> {
    Accept {
        host_id: HostId,
        peer: BlePeerIdentity,
        restored_host: Option<&'storage StoredHostProfile>,
    },
    RejectUnknown,
    RejectBackoff {
        remaining_ms: u64,
    },
}

pub(super) fn admit_ble_connection<'storage, P>(
    conn: &GattConnection<'_, '_, P>,
    restored_state: Option<&'storage StorageState>,
    control: &BleControlState<'_>,
    now_ms: u64,
) -> BleConnectionAdmission<'storage>
where
    P: PacketPool,
{
    let peer = connection_peer_identity(conn);
    if control.pairing_host() == Some(HostId(1))
        && !telemetry::primary_pairing_peer_allowed(|| conn.raw().peer_address().into_inner())
    {
        return BleConnectionAdmission::RejectUnknown;
    }

    // A live trouble-host runner owns its security-manager `RefCell`. Removing
    // a bond from that table concurrently can panic. Wait for the updated
    // storage snapshot to rebuild the stack before admitting a revoked peer.
    if control.peer_is_revoked(peer) {
        return BleConnectionAdmission::RejectUnknown;
    }
    let restored_host = resolve_bonded_host(restored_state, peer);
    if control.pairing_host().is_some()
        && restored_host.is_none()
        && let Some(remaining_ms) = control.pairing_backoff_remaining_ms(peer, now_ms)
    {
        return BleConnectionAdmission::RejectBackoff { remaining_ms };
    }

    let resolved_host = restored_host
        .map(|host| host.host_id)
        .or(control.pairing_host());
    let Some(host_id) = resolved_host else {
        return BleConnectionAdmission::RejectUnknown;
    };
    let reconnect_enabled = restored_state
        .map(|state| state.global_settings.auto_reconnect)
        .unwrap_or(true);
    if control.pairing_allowed(host_id) || reconnect_enabled {
        let peer = restored_host
            .and_then(|host| host.bond)
            .map_or(peer, |bond| BlePeerIdentity {
                peer_address: bond.peer_address,
                peer_address_kind: bond.peer_address_kind,
                peer_irk: bond.peer_irk,
            });
        BleConnectionAdmission::Accept {
            host_id,
            peer,
            restored_host,
        }
    } else {
        BleConnectionAdmission::RejectUnknown
    }
}

pub(super) fn reject_ble_connection<P>(conn: &GattConnection<'_, '_, P>)
where
    P: PacketPool,
{
    let _ = conn.raw().set_bondable(false);
    conn.raw().disconnect();
}

pub(super) async fn configure_ble_accept_list<C, P>(
    stack: &Stack<'_, C, P>,
    restored_state: Option<&StorageState>,
) -> bool
where
    C: Controller
        + ControllerCmdSync<LeClearFilterAcceptList>
        + ControllerCmdSync<LeAddDeviceToFilterAcceptList>,
    P: PacketPool,
{
    if let Err(error) = stack.command(LeClearFilterAcceptList::new()).await {
        log::error!("firmware: accept-list clear failed: {:?}", error);
        return false;
    }

    let Some(storage) = restored_state.filter(|_| !telemetry::ENABLED) else {
        return false;
    };
    if !bonded_peers_fit_accept_list(storage.hosts().iter().filter_map(|host| host.bond)) {
        return false;
    }

    for host in storage.hosts() {
        let Some(bond) = host.bond else {
            continue;
        };
        let address_kind = match bond.peer_address_kind {
            StoredAddressKind::Public => AddrKind::PUBLIC,
            StoredAddressKind::Random => AddrKind::RANDOM,
        };
        if let Err(error) = stack
            .command(LeAddDeviceToFilterAcceptList::new(
                address_kind,
                BdAddr::new(bond.peer_address),
            ))
            .await
        {
            log::error!(
                "firmware: accept-list add failed host={} err={:?}",
                host.host_id.0,
                error
            );
            return false;
        }
    }
    log::info!("firmware: programmed bonded accept list");
    true
}

pub(super) async fn advertise_if_slot_available<'values, 'server, C>(
    peripheral: &mut Peripheral<'values, C, DefaultPacketPool>,
    server: &'server Server<'server>,
    should_advertise: bool,
    restrict_to_accept_list: bool,
) -> Result<GattConnection<'values, 'server, DefaultPacketPool>, BleHostError<C::Error>>
where
    C: Controller,
{
    if should_advertise {
        advertise_ble(peripheral, server, restrict_to_accept_list).await
    } else {
        pending().await
    }
}

pub(super) async fn advertise_ble<'values, 'server, C>(
    peripheral: &mut Peripheral<'values, C, DefaultPacketPool>,
    server: &'server Server<'server>,
    restrict_to_accept_list: bool,
) -> Result<GattConnection<'values, 'server, DefaultPacketPool>, BleHostError<C::Error>>
where
    C: Controller,
{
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
        filter_policy: if restrict_to_accept_list {
            AdvFilterPolicy::FilterConn
        } else {
            AdvFilterPolicy::Unfiltered
        },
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
    Ok(advertiser.accept().await?.with_attribute_server(server)?)
}
