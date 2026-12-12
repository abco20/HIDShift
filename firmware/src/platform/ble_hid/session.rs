//! Own the live GATT handles and their matching core link entries together.

use super::advertising::{ConnectionRejection, admit_ble_connection, reject_ble_connection};
use super::controller_lists::ControllerLists;
use super::gatt::{
    ConnectionProgress, GattPublications, GattState, Server, process_gatt_event,
    restore_hid_subscriptions,
};
use super::notify::dispatch_ble_command_to_connected_slot;
use super::{BLE_CONNECTION_PARAMETER_REQUEST_TIMEOUT_MS, BLE_CONNECTIONS_MAX};
use crate::{notification_queue, platform::ble_bonds, telemetry};
use core::fmt::Write;
use core::future::pending;
use embassy_futures::select::select_array;
use embassy_time::{Duration, Instant, with_timeout};
use hidshift::ble::connection::{
    BleConnectionEntry, BleConnectionSlot, BleConnectionSlots, BleConnectionTimingGate,
    BleDisconnectSource, BleDisconnectTx, BleNotifyHealth, BlePeerIdentity,
};
use hidshift::ble::control::BleControlState;
use hidshift::ble::reconnect::BleConnectionPolicy;
use hidshift::ble::runtime::{BleManagementRequests, connected_message, disconnected_message};
use hidshift::runtime::BleTaskCommand;
use hidshift::runtime::message::ControlMessage;
use hidshift::storage::{FixedName, StorageState, StoredHostProfile};
use trouble_host::prelude::*;

pub(super) struct BleSessions<'values, 'server> {
    control: BleControlState,
    slots: BleConnectionSlots<BLE_CONNECTIONS_MAX>,
    links: [BleConnectionTaskSlot<'values, 'server>; BLE_CONNECTIONS_MAX],
    management_requests: BleManagementRequests,
}

impl<'values, 'server> BleSessions<'values, 'server> {
    pub(super) fn new(storage: Option<&StorageState>) -> Self {
        Self {
            control: BleControlState::new(storage),
            slots: BleConnectionSlots::new(),
            links: Default::default(),
            management_requests: BleManagementRequests::new(),
        }
    }

    pub(super) fn connection_policy(&mut self) -> BleConnectionPolicy {
        self.control
            .connection_policy(&self.slots, Instant::now().as_millis())
    }

    pub(super) fn profiles(&self) -> &[StoredHostProfile] {
        self.control.profiles()
    }

    pub(super) fn request_deadline(&self) -> Option<Instant> {
        self.control.request_deadline_ms().map(Instant::from_millis)
    }

    pub(super) async fn next_event(
        &self,
    ) -> (
        usize,
        GattConnectionEvent<'values, 'server, DefaultPacketPool>,
    ) {
        let (event, index) = select_array(self.links.each_ref().map(next_connection_event)).await;
        (index, event)
    }

    pub(super) fn accept(
        &mut self,
        conn: Connection<'values, DefaultPacketPool>,
        server: &'server Server<'server>,
        policy: BleConnectionPolicy,
        publications: &mut GattPublications,
    ) -> Result<(), ConnectionRejection> {
        let (host_id, peer, pairing_candidate) =
            match admit_ble_connection(&conn, &mut self.control, policy) {
                Ok(admitted) => admitted,
                Err(reason) => {
                    reject_ble_connection(&conn);
                    return Err(reason);
                }
            };
        // trouble-host's CCCD table keys by identity without the address kind.
        if self
            .links
            .iter()
            .filter_map(|link| link.conn.as_ref())
            .any(|other| {
                other
                    .raw()
                    .peer_identity()
                    .match_identity(&conn.peer_identity())
            })
        {
            reject_ble_connection(&conn);
            return Err(ConnectionRejection::Immediate);
        }
        let slot = match self.slots.connect_first_free(host_id, peer) {
            Ok(slot) => slot,
            Err(err) => {
                log::warn!(
                    "firmware: rejecting duplicate or excess BLE connection: {:?}",
                    err
                );
                reject_ble_connection(&conn);
                return Err(ConnectionRejection::Immediate);
            }
        };
        let Ok(conn) = conn.with_attribute_server(server) else {
            let _ = self.slots.set_disconnected(slot.index());
            return Err(ConnectionRejection::Immediate);
        };
        self.control.connected(host_id);
        let restored = if pairing_candidate {
            None
        } else {
            self.control.profile(host_id)
        };
        configure_ble_connection(
            slot,
            &conn,
            server,
            publications,
            peer,
            restored,
            self.slots.connected_count(),
        );
        self.links[slot.index()] = BleConnectionTaskSlot {
            conn: Some(conn),
            gatt: GattState::new(pairing_candidate),
            ..Default::default()
        };
        Ok(())
    }

    /// Returns whether the current advertiser must be replaced.
    pub(super) async fn process_event<C: Controller>(
        &mut self,
        slot: usize,
        event: GattConnectionEvent<'values, 'server, DefaultPacketPool>,
        stack: &Stack<'values, C, DefaultPacketPool>,
        server: &Server<'server>,
        publications: &mut GattPublications,
        controller_lists: &mut ControllerLists,
    ) -> bool {
        let Some(entry) = self.slots.entry_for_slot(slot) else {
            return false;
        };
        let host_id = entry.host_id;
        let link = &mut self.links[slot];
        let Some(conn) = link.conn.as_ref() else {
            return false;
        };
        // Ignore queued pairing completions after cancellation until the final disconnect.
        if link.disconnect_tx.is_some()
            && !matches!(event, GattConnectionEvent::Disconnected { .. })
        {
            return false;
        }
        let progress = process_gatt_event(
            event,
            slot,
            host_id,
            conn,
            server,
            publications,
            &mut link.gatt,
            &mut self.management_requests,
            &mut self.control,
        )
        .await;
        match progress {
            ConnectionProgress::Stay => false,
            ConnectionProgress::SecurityEstablished { bond } => {
                if let Some(bond) = bond {
                    if self.control.record_bond(host_id, bond) {
                        controller_lists.bond_changed(host_id);
                    }
                    link.gatt.pairing_candidate = false;
                }
                if !link.gatt.pairing_candidate {
                    self.control.clear_pairing_failure(entry.peer_identity);
                }
                link.pairing_failure_recorded = false;
                if link
                    .connection_timing
                    .on_security_established(link.gatt.pairing_candidate, bond.is_some())
                {
                    request_low_latency_ble_connection_parameters(slot, stack, conn).await;
                }
                bond.is_some()
            }
            ConnectionProgress::SecurityFailed => {
                let _ = conn.raw().set_bondable(false);
                link.record_pairing_failure(entry, &mut self.control);
                link.request_disconnect(BleDisconnectSource::LocalRequest);
                false
            }
            ConnectionProgress::Disconnected { reason } => {
                let tx = link
                    .disconnect_tx
                    .unwrap_or_else(|| disconnect_snapshot(conn, BleDisconnectSource::Controller));
                notification_queue::invalidate(host_id);
                telemetry::ble_disconnected();
                let _ = publications.push_back(disconnected_message(host_id, reason, tx));
                if is_stale_bond_disconnect_reason(reason) {
                    link.record_pairing_failure(entry, &mut self.control);
                }
                if link.gatt.pairing_candidate {
                    ble_bonds::forget(stack, entry.peer_identity).await;
                }
                let _ = self.slots.set_disconnected(slot);
                self.management_requests.invalidate(host_id);
                *link = BleConnectionTaskSlot::default();
                log::info!(
                    "firmware: ble slot {} disconnected reason=0x{:02x} active_ble={} host={} {}",
                    slot,
                    reason,
                    self.slots.connected_count(),
                    host_id.0,
                    tx
                );
                true
            }
        }
    }

    pub(super) async fn dispatch<C: Controller>(
        &mut self,
        stack: &Stack<'_, C, DefaultPacketPool>,
        server: &Server<'_>,
        mut command: BleTaskCommand,
        sender: crate::channels::ControlSender,
    ) -> bool {
        telemetry::ble_received(command);
        let effects = self
            .control
            .apply_command(command, &self.slots, || Instant::now().as_millis());
        if let Some(victim) = effects.disconnect_slot
            && !self.links.iter().any(|link| link.disconnect_tx.is_some())
        {
            self.links[victim].request_disconnect(BleDisconnectSource::LocalRequest);
        }
        if effects.drop_notification {
            log::debug!("firmware: dropping stale notify after target release");
            return false;
        }
        if let BleTaskCommand::ManagementResponse { host_id, response } = &mut command {
            let Some(current) = self.management_requests.complete(*host_id, *response) else {
                return false;
            };
            *response = current;
        }
        let forgotten_peer = effects.forget_peer.or_else(|| {
            let (BleTaskCommand::ClearBond { host_id, .. }
            | BleTaskCommand::RejectPairing { host_id }) = command
            else {
                return None;
            };
            // SMP may install a key before publishing PairingComplete.
            let slot = self.slots.dispatch_slot_for_host(host_id)?.index();
            self.slots
                .entry_for_slot(slot)
                .filter(|_| self.links[slot].gatt.pairing_candidate)
                .map(|entry| entry.peer_identity)
        });
        dispatch_ble_command_to_connected_slot(
            stack,
            server,
            &self.slots,
            &mut self.links,
            command,
            sender,
        )
        .await;
        if let Some(peer) = forgotten_peer {
            ble_bonds::forget(stack, peer).await;
        }
        effects.restart_advertising
    }
}

#[derive(Default)]
pub(super) struct BleConnectionTaskSlot<'values, 'server> {
    pub(super) conn: Option<GattConnection<'values, 'server, DefaultPacketPool>>,
    pub(super) gatt: GattState,
    pairing_failure_recorded: bool,
    connection_timing: BleConnectionTimingGate,
    pub(super) notify_health: BleNotifyHealth,
    disconnect_tx: Option<BleDisconnectTx>,
}

impl<'values, 'server> BleConnectionTaskSlot<'values, 'server> {
    // Only the controller's Disconnection Complete event ends a slot. In
    // particular, an in-flight send can fail because that event already arrived.
    pub(super) fn request_disconnect(&mut self, source: BleDisconnectSource) {
        if let Some(conn) = self.conn.as_ref().filter(|conn| conn.raw().is_connected()) {
            self.disconnect_tx = Some(disconnect_snapshot(conn, source));
            conn.raw().disconnect();
        }
    }

    pub(super) fn notify_interrupted(&mut self) {
        if let Some(conn) = self.conn.as_ref() {
            self.disconnect_tx.get_or_insert_with(|| {
                disconnect_snapshot(conn, BleDisconnectSource::DuringNotify)
            });
        }
    }

    fn record_pairing_failure(&mut self, entry: BleConnectionEntry, control: &mut BleControlState) {
        // Only a candidate from the currently open pairing window counts.
        if !self.gatt.pairing_candidate
            || control.pairing_host() != Some(entry.host_id)
            || self.pairing_failure_recorded
        {
            return;
        }
        let backoff_ms =
            control.record_pairing_failure(entry.peer_identity, Instant::now().as_millis());
        self.pairing_failure_recorded = true;
        log::warn!(
            "firmware: pairing peer temporarily blocked host={} backoff_ms={}",
            entry.host_id.0,
            backoff_ms
        );
    }
}

async fn next_connection_event<'values, 'server>(
    slot: &BleConnectionTaskSlot<'values, 'server>,
) -> GattConnectionEvent<'values, 'server, DefaultPacketPool> {
    match slot.conn.as_ref() {
        Some(conn) => conn.next().await,
        None => pending().await,
    }
}

fn disconnect_snapshot(
    conn: &GattConnection<'_, '_, DefaultPacketPool>,
    source: BleDisconnectSource,
) -> BleDisconnectTx {
    let state = conn.raw().acl_tx_state();
    BleDisconnectTx {
        source,
        free: state.free,
        pending: state.pending,
        other_pending: state.other_pending,
    }
}

fn configure_ble_connection(
    slot: BleConnectionSlot,
    conn: &GattConnection<'_, '_, DefaultPacketPool>,
    server: &Server<'_>,
    publications: &mut GattPublications,
    peer: BlePeerIdentity,
    restored_host: Option<&StoredHostProfile>,
    active: usize,
) {
    let host_id = slot.host_id();
    let slot = slot.index();
    let restored_bond = restored_host.is_some();
    let pairing_allowed = !restored_bond;
    // trouble-host snapshots the bondable flag when pairing starts. A central
    // may initiate pairing immediately after connecting, so this must happen
    // before connection-parameter negotiation or any other await point.
    if let Err(err) = conn.raw().set_bondable(pairing_allowed) {
        log::warn!("firmware: ble set_bondable failed: {:?}", err);
    }
    restore_hid_subscriptions(server, conn, restored_host);
    telemetry::ble_connected(|| conn.raw().params());
    // Do not initiate a PHY LLCP from the ESP32-S3 peripheral. The controller
    // asserts when it overlaps encryption or a central-initiated PHY update.
    // Central-initiated PHY changes remain supported and are recorded below.
    let _ = publications.push_back(connected_message(host_id));
    if let Some(name) = fallback_ble_peer_name(peer.peer_address) {
        let _ = publications.push_back(ControlMessage::HostNameDiscovered { host_id, name });
    }
    log::info!(
        "firmware: ble slot {} connected host={} active_ble={} pairing_allowed={} restored_bond={}",
        slot,
        host_id.0,
        active,
        pairing_allowed,
        restored_bond
    );
    log::debug!(
        "firmware: ble slot {} peer_address={:02X?}",
        slot,
        conn.raw().peer_address().into_inner()
    );
    match conn.raw().security_level() {
        Ok(level) => log::debug!(
            "firmware: ble slot {} security before request={:?}",
            slot,
            level
        ),
        Err(err) => log::debug!(
            "firmware: ble slot {} security level read failed before request: {:?}",
            slot,
            err
        ),
    }
    if restored_bond {
        log::info!(
            "firmware: ble slot {} waiting for central encryption from restored bond",
            slot
        );
    } else if let Err(err) = conn.raw().request_security() {
        log::warn!("firmware: ble request_security failed: {:?}", err);
    } else {
        log::debug!("firmware: ble slot {} security requested", slot);
    }
}

async fn request_low_latency_ble_connection_parameters<C, P>(
    slot: usize,
    stack: &Stack<'_, C, P>,
    conn: &GattConnection<'_, '_, P>,
) where
    P: PacketPool,
    C: Controller,
{
    let current_params = conn.raw().params();
    let timing = hidshift::ble::connection::low_latency_ble_connection_timing();
    let current = hidshift::ble::connection::BleConnectionParameters {
        interval_us: current_params.conn_interval.as_micros() as u32,
        peripheral_latency: current_params.peripheral_latency,
        supervision_timeout_ms: current_params.supervision_timeout.as_millis() as u32,
    };
    if !hidshift::ble::connection::connection_timing_update_required(current, timing) {
        log::info!(
            "firmware: ble slot {} keeping responsive interval={}us latency={} timeout={}ms",
            slot,
            current.interval_us,
            current.peripheral_latency,
            current.supervision_timeout_ms
        );
        return;
    }

    let requested = RequestedConnParams {
        min_connection_interval: Duration::from_micros(u64::from(timing.interval_min_us)),
        max_connection_interval: Duration::from_micros(u64::from(timing.interval_max_us)),
        max_latency: timing.peripheral_latency,
        min_event_length: Duration::from_micros(0),
        max_event_length: Duration::from_micros(0),
        supervision_timeout: Duration::from_millis(u64::from(timing.supervision_timeout_ms)),
    };
    match with_timeout(
        Duration::from_millis(BLE_CONNECTION_PARAMETER_REQUEST_TIMEOUT_MS),
        conn.raw().update_connection_params_l2cap(stack, &requested),
    )
    .await
    {
        Ok(Ok(())) => log::info!(
            "firmware: ble slot {} requested interval={}..{}us latency={} timeout={}ms",
            slot,
            timing.interval_min_us,
            timing.interval_max_us,
            timing.peripheral_latency,
            timing.supervision_timeout_ms
        ),
        Ok(Err(err)) => log::warn!(
            "firmware: ble slot {} connection parameter request failed: {:?}",
            slot,
            err
        ),
        Err(_) => log::warn!(
            "firmware: ble slot {} connection parameter request timed out after {}ms",
            slot,
            BLE_CONNECTION_PARAMETER_REQUEST_TIMEOUT_MS
        ),
    }
}

fn fallback_ble_peer_name(address: [u8; 6]) -> Option<FixedName> {
    let mut name = heapless::String::<16>::new();
    write!(
        name,
        "BLE-{:02X}{:02X}{:02X}",
        address[3], address[4], address[5]
    )
    .ok()?;
    FixedName::from_ascii(name.as_str())
}

const HCI_AUTHENTICATION_FAILURE: u8 = 0x05;
const HCI_PIN_OR_KEY_MISSING: u8 = 0x06;

const fn is_stale_bond_disconnect_reason(reason: u8) -> bool {
    matches!(reason, HCI_AUTHENTICATION_FAILURE | HCI_PIN_OR_KEY_MISSING)
}
