use super::advertising::{
    ConnectionRejection, admit_ble_connection, advertise, reject_ble_connection,
};
use super::controller_lists::{ControllerLists, PrivacyController};
use super::gatt::{
    ConnectionProgress, GattPublications, Server, process_gatt_event, restore_hid_subscriptions,
};
use super::notify::try_receive_ble_command;
use super::notify::{dispatch_ble_command_to_connected_slot, receive_ble_command};
use super::{
    BLE_ACTIVE_CONNECTIONS, BLE_CONNECTION_PARAMETER_REQUEST_TIMEOUT_MS, BLE_CONNECTIONS_MAX,
    BLE_CONTROLLER_READY,
};
use crate::{notification_queue, platform::ble_bonds, telemetry};
use core::fmt::Write;
use core::future::{pending, poll_fn};
use core::sync::atomic::Ordering;
use embassy_futures::select::{Either, Either4, select, select4};
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::channel::{Receiver, TrySendError};
use embassy_time::{Duration, Instant, with_timeout};
use hidshift::ble::connection::{
    BleConnectionSlots, BleConnectionTimingGate, BleInputGate, BleNotifyHealth, BlePairingBackoff,
    BlePeerIdentity,
};
use hidshift::ble::connection::{BleDisconnectSource, BleDisconnectTx};
use hidshift::ble::reconnect::{BleConnectionPolicy, BleReconnectPolicy};
use hidshift::ble::runtime::{
    BleHidReadback, BleManagementReadback, BleManagementRequests, connected_message,
    disconnected_message,
};
use hidshift::ids::HostId;
use hidshift::runtime::message::ControlMessage;
use hidshift::runtime::{
    BleTaskCommand, RUNTIME_BLE_CONTROL_COMMAND_QUEUE_CAPACITY, RUNTIME_HOSTS_MAX,
};
use hidshift::storage::{FixedName, StorageState, StoredBond, StoredHostProfile};
use trouble_host::prelude::*;

pub(super) struct BleControlState {
    pairing_host: Option<HostId>,
    request_deadline: Option<Instant>,
    profiles: [StoredHostProfile; RUNTIME_HOSTS_MAX],
    reconnect: BleReconnectPolicy<RUNTIME_HOSTS_MAX>,
    input_gate: BleInputGate<RUNTIME_HOSTS_MAX>,
    pairing_backoff: BlePairingBackoff<RUNTIME_HOSTS_MAX>,
}

impl BleControlState {
    fn new(restored_state: Option<&StorageState>) -> Self {
        let mut state = Self {
            pairing_host: None,
            request_deadline: None,
            profiles: [StoredHostProfile::empty(); RUNTIME_HOSTS_MAX],
            // Storage delivers the same boot snapshot to the runtime owner and BLE task.
            reconnect: BleReconnectPolicy::from_storage(restored_state),
            input_gate: BleInputGate::new(),
            pairing_backoff: BlePairingBackoff::new(),
        };
        if let Some(storage) = restored_state {
            for host in storage.hosts() {
                if let Some(profile) = state.profile_mut(host.host_id) {
                    *profile = *host;
                }
            }
        }
        state
    }

    fn restart_advertising(
        &self,
        command: BleTaskCommand,
        slots: &BleConnectionSlots<BLE_CONNECTIONS_MAX>,
    ) -> bool {
        command.changes_advertising_policy()
            || matches!(command, BleTaskCommand::ActivateInput { host_id }
            if self.reconnect.has_request() || slots.dispatch_slot_for_host(host_id).is_none())
    }

    fn request_link(
        &mut self,
        command: BleTaskCommand,
        slots: &BleConnectionSlots<BLE_CONNECTIONS_MAX>,
    ) -> Option<usize> {
        let host = match command {
            BleTaskCommand::ActivateInput { host_id }
                if self
                    .profiles
                    .iter()
                    .any(|p| p.host_id == host_id && p.bond.is_some()) =>
            {
                host_id
            }
            BleTaskCommand::SetHostReconnectPaused {
                host_id,
                paused: false,
            }
            | BleTaskCommand::AllowPairing { host_id } => host_id,
            _ => return None,
        };
        let victim = self.reconnect.request_link(slots, host);
        if matches!(command, BleTaskCommand::AllowPairing { .. }) {
            // Pairing owns its own deadline, including cancellation.
            self.reconnect.cancel_request();
        }
        self.request_deadline = self
            .reconnect
            .has_request()
            .then(|| Instant::now() + Duration::from_secs(30));
        victim
    }

    fn apply_command(&mut self, command: BleTaskCommand) -> Option<BlePeerIdentity> {
        match command {
            BleTaskCommand::Notify {
                host_id,
                reason:
                    hidshift::bridge::NotifyReason::TargetSwitchRelease
                    | hidshift::bridge::NotifyReason::SafetyRelease,
                ..
            } => self.input_gate.block(host_id),
            BleTaskCommand::Notify { .. }
            | BleTaskCommand::ManagementResponse { .. }
            | BleTaskCommand::ManagementEvent { .. } => {}
            BleTaskCommand::ActivateInput { host_id } => {
                self.reconnect.activate(host_id);
                self.input_gate.activate(host_id)
            }
            BleTaskCommand::AllowPairing { host_id } => {
                self.pairing_backoff.clear();
                self.reconnect.reset_host(host_id);
                self.pairing_host = Some(host_id);
            }
            BleTaskCommand::RejectPairing { host_id } => self.close_pairing(host_id),
            BleTaskCommand::ClearBond { host_id, bond } => {
                self.close_pairing(host_id);
                self.reconnect.reset_host(host_id);
                return self
                    .profile_mut(host_id)
                    .and_then(|profile| {
                        core::mem::replace(profile, StoredHostProfile::empty()).bond
                    })
                    .or(bond)
                    .map(BlePeerIdentity::from_bond);
            }
            BleTaskCommand::SetHostReconnectPaused { host_id, paused } => {
                self.reconnect.set_paused(host_id, paused);
                if paused {
                    self.input_gate.block(host_id);
                }
            }
            BleTaskCommand::SetWiredSuppression { host } => {
                self.reconnect.set_wired_suppression(host);
                if let Some(host) = host {
                    self.input_gate.block(host);
                }
            }
            BleTaskCommand::SetAutoReconnect { enabled } => {
                self.reconnect.set_auto_reconnect(enabled)
            }
        }
        None
    }

    fn close_pairing(&mut self, host_id: HostId) {
        if self.pairing_allowed(host_id) {
            self.pairing_host = None;
            self.pairing_backoff.clear();
        }
    }

    fn pairing_allowed(&self, host_id: HostId) -> bool {
        self.pairing_host == Some(host_id)
    }

    pub(super) fn pairing_backoff_remaining_ms(
        &self,
        peer: BlePeerIdentity,
        now_ms: u64,
    ) -> Option<u64> {
        self.pairing_backoff.blocked_remaining_ms(peer, now_ms)
    }

    pub(super) fn record_pairing_failure(&mut self, peer: BlePeerIdentity, now_ms: u64) -> u64 {
        self.pairing_backoff.record_failure(peer, now_ms)
    }

    pub(super) fn clear_pairing_failure(&mut self, peer: BlePeerIdentity) {
        self.pairing_backoff.clear_peer(peer);
    }

    pub(super) fn record_pairing_rejection(&mut self, peer: BlePeerIdentity, now_ms: u64) -> bool {
        self.pairing_backoff.record_rejection(peer, now_ms)
    }

    pub(super) fn should_drop(&self, command: BleTaskCommand) -> bool {
        match command {
            BleTaskCommand::Notify {
                host_id, reason, ..
            } => self.input_gate.should_drop_notification(host_id, reason),
            _ => false,
        }
    }

    pub(super) fn pairing_host(&self) -> Option<HostId> {
        self.pairing_host
    }

    pub(super) fn profiles(&self) -> &[StoredHostProfile] {
        &self.profiles
    }

    fn connection_policy(
        &self,
        slots: &BleConnectionSlots<BLE_CONNECTIONS_MAX>,
    ) -> BleConnectionPolicy {
        self.reconnect
            .evaluate(&self.profiles, slots, self.pairing_host)
    }

    fn profile_mut(&mut self, host_id: HostId) -> Option<&mut StoredHostProfile> {
        self.profiles.get_mut(host_id_index(host_id)?)
    }

    fn record_bond(&mut self, host_id: HostId, bond: StoredBond) -> bool {
        let Some(profile) = self.profile_mut(host_id) else {
            return false;
        };
        let changed = profile.bond != Some(bond);
        profile.host_id = host_id;
        profile.bond = Some(bond);
        changed
    }
}

pub(super) fn host_id_index(host_id: HostId) -> Option<usize> {
    host_id.0.checked_sub(1).map(|index| index as usize)
}

pub(super) async fn accept_ble_connections<'values, 'server, C: PrivacyController>(
    stack: &Stack<'values, C, DefaultPacketPool>,
    peripheral: &mut Peripheral<'values, C, DefaultPacketPool>,
    server: &'server Server<'server>,
    sender: crate::runtime_task::ControlSender,
    control_receiver: Receiver<
        'static,
        CriticalSectionRawMutex,
        BleTaskCommand,
        RUNTIME_BLE_CONTROL_COMMAND_QUEUE_CAPACITY,
    >,
    restored_state: Option<&StorageState>,
) {
    let mut controller_lists = ControllerLists::read(stack).await;
    // A completed synchronous HCI command proves the controller runner has
    // finished Reset and RF initialization before the second core starts.
    BLE_CONTROLLER_READY.signal(());
    let mut control = BleControlState::new(restored_state);
    let mut slots = BleConnectionSlots::<BLE_CONNECTIONS_MAX>::new();
    let mut connection_slots = core::array::from_fn(|_| BleConnectionTaskSlot::new());
    let mut publications = GattPublications::new();
    let mut management_requests = BleManagementRequests::new();
    let mut pairing_retry = false;

    'connections: loop {
        // Canceling the previous accept future only schedules HCI Disable.
        // Wait for acknowledgment, then drain links that raced cancellation;
        // they belong to the old advertising policy.
        peripheral.wait_for_advertising_idle().await;
        while let Some(conn) = peripheral.try_accept() {
            reject_ble_connection(&conn);
        }
        if control
            .request_deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
        {
            control.reconnect.cancel_request();
        }
        if !control.reconnect.has_request() {
            control.request_deadline = None;
        }
        let policy = control.connection_policy(&slots);
        let mode = match controller_lists
            .synchronize(stack, policy, control.profiles())
            .await
        {
            Ok(mode) => Some(mode),
            Err(error) => {
                log::warn!("firmware: BLE controller list update failed: {:?}", error);
                None
            }
        };

        // Keep one advertiser alive across ordinary HCI, GATT and input work.
        let advertising = advertise(peripheral, mode, core::mem::take(&mut pairing_retry));
        let deadline = control.request_deadline;
        let advertising = async move {
            if let Some(deadline) = deadline {
                embassy_time::with_deadline(deadline, advertising)
                    .await
                    .unwrap_or(Ok(None))
            } else {
                advertising.await
            }
        };
        let mut advertising = core::pin::pin!(advertising);

        loop {
            while !publications.is_empty() {
                if let Either::Second(command) = select(
                    flush_gatt_publications(&mut publications, sender),
                    receive_ble_command(control_receiver),
                )
                .await
                {
                    let restart = control.restart_advertising(command, &slots);
                    handle_ble_command(
                        stack,
                        server,
                        &slots,
                        &mut connection_slots,
                        &mut control,
                        &mut management_requests,
                        command,
                        sender,
                    )
                    .await;
                    if restart {
                        continue 'connections;
                    }
                }
            }
            match select4(
                control_receiver.ready_to_receive(),
                next_slot_event(&connection_slots),
                advertising.as_mut(),
                notification_queue::ready(),
            )
            .await
            {
                // embassy-futures selection is biased by argument order.
                // Critical control/release commands stay first, but GATT
                // processing must precede ordinary HID notifications so a
                // sustained mouse stream cannot starve ATT requests.
                Either4::Third(Ok(Some(conn))) => {
                    let (host_id, peer, pairing_candidate) =
                        match admit_ble_connection(&conn, &mut control, policy) {
                            Ok(admitted) => admitted,
                            Err(rejection) => {
                                pairing_retry = rejection == ConnectionRejection::PairingBackoff;
                                reject_ble_connection(&conn);
                                continue 'connections;
                            }
                        };
                    // trouble-host's CCCD table keys by identity without the
                    // address kind. Keep two physical links from sharing a row.
                    if connection_slots
                        .iter()
                        .filter_map(|slot| slot.conn.as_ref())
                        .any(|other| {
                            other
                                .raw()
                                .peer_identity()
                                .match_identity(&conn.peer_identity())
                        })
                    {
                        reject_ble_connection(&conn);
                        continue 'connections;
                    }
                    match slots.connect_first_free(host_id, peer) {
                        Ok(assigned_slot) => {
                            let index = assigned_slot.index();
                            if let Ok(conn) = conn.with_attribute_server(server) {
                                control.reconnect.connected(host_id);
                                let restored_host = if pairing_candidate {
                                    None
                                } else {
                                    control.profile_mut(host_id).map(|host| &*host)
                                };
                                configure_ble_connection(
                                    index,
                                    host_id,
                                    &conn,
                                    server,
                                    &mut publications,
                                    peer,
                                    restored_host,
                                );
                                connection_slots[index] = BleConnectionTaskSlot {
                                    conn: Some(conn),
                                    pairing_candidate,
                                    ..BleConnectionTaskSlot::new()
                                };
                            } else {
                                let _ = slots.set_disconnected(index);
                            }
                        }
                        Err(err) => {
                            log::warn!(
                                "firmware: rejecting duplicate or excess BLE connection: {:?}",
                                err
                            );
                            reject_ble_connection(&conn);
                        }
                    }
                    continue 'connections;
                }
                Either4::Third(Ok(None)) => continue 'connections,
                Either4::Third(Err(err)) => {
                    log::warn!("firmware: ble advertising failed: {:?}", err);
                    continue 'connections;
                }
                Either4::Second(slot_event) => {
                    let (slot, event) = slot_event;
                    let (Some(host_id), Some(entry)) =
                        (slots.host_for_slot(slot), connection_slots.get_mut(slot))
                    else {
                        continue;
                    };
                    let Some(conn) = entry.conn.as_ref() else {
                        continue;
                    };
                    // A queued pairing completion must not restore a bond after
                    // cancellation while we await the controller's final reason.
                    if entry.disconnect_tx.is_some()
                        && !matches!(event, GattConnectionEvent::Disconnected { .. })
                    {
                        continue;
                    }
                    // Only waiting for an event participates in select. ATT replies
                    // and processing must survive other slots or commands waking.
                    let progress = process_gatt_event(
                        event,
                        slot,
                        host_id,
                        conn,
                        server,
                        &mut publications,
                        &mut entry.encryption_reported,
                        &mut entry.management_response,
                        &entry.hid_readback,
                        &mut management_requests,
                        control.profile_mut(host_id),
                        entry.pairing_candidate,
                    )
                    .await;
                    match progress {
                        ConnectionProgress::Stay => {}
                        ConnectionProgress::SecurityEstablished { bond } => {
                            let bond_ready = bond.is_some();
                            if let Some(bond) = bond {
                                if control.record_bond(host_id, bond) {
                                    controller_lists.bond_changed(host_id);
                                }
                                connection_slots[slot].pairing_candidate = false;
                            }
                            let pairing_candidate = connection_slots
                                .get(slot)
                                .is_some_and(|connection_slot| connection_slot.pairing_candidate);
                            if (!pairing_candidate || bond_ready)
                                && let Some(entry) = slots.entry_for_slot(slot)
                            {
                                control.clear_pairing_failure(entry.peer_identity);
                            }
                            let request_connection_timing = connection_slots
                                .get_mut(slot)
                                .is_some_and(|connection_slot| {
                                    connection_slot.pairing_failure_recorded = false;
                                    connection_slot
                                        .connection_timing
                                        .on_security_established(pairing_candidate, bond_ready)
                                });
                            if request_connection_timing
                                && let Some(conn) = connection_slots
                                    .get(slot)
                                    .and_then(|connection_slot| connection_slot.conn.as_ref())
                            {
                                request_low_latency_ble_connection_parameters(slot, stack, conn)
                                    .await;
                            }
                            if bond_ready {
                                continue 'connections;
                            }
                        }
                        ConnectionProgress::SecurityFailed => {
                            record_pairing_failure_for_slot(
                                slot,
                                &slots,
                                &mut connection_slots,
                                &mut control,
                            );
                            if let Some(conn) = connection_slots[slot].conn.as_ref() {
                                let _ = conn.raw().set_bondable(false);
                            }
                            connection_slots[slot]
                                .request_disconnect(BleDisconnectSource::LocalRequest);
                        }
                        ConnectionProgress::Disconnected { reason } => {
                            let tx = entry.disconnect_tx.unwrap_or_else(|| {
                                disconnect_snapshot(conn, BleDisconnectSource::Controller)
                            });
                            let active =
                                publish_ble_disconnected(host_id, reason, tx, &mut publications);
                            log::info!(
                                "firmware: ble slot {} disconnected reason=0x{:02x} active_ble={} host={} {}",
                                slot,
                                reason,
                                active,
                                host_id.0,
                                tx
                            );
                            if is_stale_bond_disconnect_reason(reason)
                                && !connection_slots
                                    .get(slot)
                                    .map(|connection_slot| connection_slot.pairing_failure_recorded)
                                    .unwrap_or(false)
                            {
                                record_pairing_failure_for_slot(
                                    slot,
                                    &slots,
                                    &mut connection_slots,
                                    &mut control,
                                );
                            }
                            if connection_slots[slot].pairing_candidate
                                && let Some(entry) = slots.entry_for_slot(slot)
                            {
                                ble_bonds::forget(stack, entry.peer_identity).await;
                            }
                            if let Err(err) = slots.set_disconnected(slot) {
                                log::error!("firmware: ble slot state error {:?}", err);
                            }
                            management_requests.invalidate(host_id);
                            connection_slots[slot] = BleConnectionTaskSlot::new();
                            continue 'connections;
                        }
                    }
                }
                Either4::First(()) | Either4::Fourth(()) => {
                    let Some(command) = try_receive_ble_command(control_receiver) else {
                        continue;
                    };
                    let restart_advertising = control.restart_advertising(command, &slots);
                    handle_ble_command(
                        stack,
                        server,
                        &slots,
                        &mut connection_slots,
                        &mut control,
                        &mut management_requests,
                        command,
                        sender,
                    )
                    .await;
                    if restart_advertising {
                        continue 'connections;
                    }
                }
            }
        }
    }
}

async fn handle_ble_command<C: Controller>(
    stack: &Stack<'_, C, DefaultPacketPool>,
    server: &Server<'_>,
    slots: &BleConnectionSlots<BLE_CONNECTIONS_MAX>,
    connection_slots: &mut [BleConnectionTaskSlot<'_, '_>; BLE_CONNECTIONS_MAX],
    control: &mut BleControlState,
    management_requests: &mut BleManagementRequests,
    mut command: BleTaskCommand,
    sender: crate::runtime_task::ControlSender,
) {
    telemetry::ble_received(command);
    if let Some(victim) = control.request_link(command, slots)
        && !connection_slots.iter().any(|s| s.disconnect_tx.is_some())
    {
        connection_slots[victim].request_disconnect(BleDisconnectSource::LocalRequest);
    }
    let forgotten_peer =
        control.apply_command(command).or_else(|| {
            let (BleTaskCommand::ClearBond { host_id, .. }
            | BleTaskCommand::RejectPairing { host_id }) = command
            else {
                return None;
            };
            // SMP can install the encryption key before PairingComplete arrives.
            // Clear it when aborting the candidate before its bond is published.
            let slot = slots.dispatch_slot_for_host(host_id)?.index();
            slots
                .entry_for_slot(slot)
                .filter(|_| connection_slots[slot].pairing_candidate)
                .map(|entry| entry.peer_identity)
        });
    if control.should_drop(command) {
        log::debug!("firmware: dropping stale notify after target release");
        return;
    }
    if let BleTaskCommand::ManagementResponse { host_id, response } = &mut command {
        let Some(current) = management_requests.complete(*host_id, *response) else {
            return;
        };
        *response = current;
    }
    dispatch_ble_command_to_connected_slot(stack, server, slots, connection_slots, command, sender)
        .await;
    if let Some(peer) = forgotten_peer {
        ble_bonds::forget(stack, peer).await;
    }
}

pub(super) struct BleConnectionTaskSlot<'values, 'server> {
    pub(super) conn: Option<GattConnection<'values, 'server, DefaultPacketPool>>,
    encryption_reported: bool,
    pub(super) pairing_candidate: bool,
    pairing_failure_recorded: bool,
    connection_timing: BleConnectionTimingGate,
    pub(super) notify_health: BleNotifyHealth,
    disconnect_tx: Option<BleDisconnectTx>,
    pub(super) hid_readback: BleHidReadback,
    pub(super) management_response: BleManagementReadback,
}

impl<'values, 'server> BleConnectionTaskSlot<'values, 'server> {
    const fn new() -> Self {
        Self {
            conn: None,
            encryption_reported: false,
            pairing_candidate: false,
            pairing_failure_recorded: false,
            connection_timing: BleConnectionTimingGate::new(),
            notify_health: BleNotifyHealth::new(),
            disconnect_tx: None,
            hid_readback: BleHidReadback::new(),
            management_response: BleManagementReadback::new(),
        }
    }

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
}

async fn flush_gatt_publications(
    publications: &mut GattPublications,
    sender: crate::runtime_task::ControlSender,
) {
    // Keep the head until the send completes. If the runtime is blocked on
    // outbound BLE work, command dispatch can still drain that work.
    while !publications.is_empty() {
        poll_fn(|cx| sender.poll_ready_to_send(cx)).await;
        if let Some(message) = publications.pop_front()
            && let Err(TrySendError::Full(message)) = sender.try_send(message)
        {
            let _ = publications.push_front(message);
        }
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

async fn next_slot_event<'values, 'server>(
    slots: &[BleConnectionTaskSlot<'values, 'server>; BLE_CONNECTIONS_MAX],
) -> (
    usize,
    GattConnectionEvent<'values, 'server, DefaultPacketPool>,
) {
    match select4(
        next_connection_event(&slots[0]),
        next_connection_event(&slots[1]),
        next_connection_event(&slots[2]),
        next_connection_event(&slots[3]),
    )
    .await
    {
        Either4::First(event) => (0, event),
        Either4::Second(event) => (1, event),
        Either4::Third(event) => (2, event),
        Either4::Fourth(event) => (3, event),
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
    slot: usize,
    host_id: HostId,
    conn: &GattConnection<'_, '_, DefaultPacketPool>,
    server: &Server<'_>,
    publications: &mut GattPublications,
    peer: BlePeerIdentity,
    restored_host: Option<&StoredHostProfile>,
) {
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
    let active = BLE_ACTIVE_CONNECTIONS.fetch_add(1, Ordering::Relaxed) + 1;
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
    if restored_bond && !pairing_allowed {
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

fn record_pairing_failure_for_slot(
    slot: usize,
    slots: &BleConnectionSlots<BLE_CONNECTIONS_MAX>,
    connection_slots: &mut [BleConnectionTaskSlot<'_, '_>; BLE_CONNECTIONS_MAX],
    control: &mut BleControlState,
) {
    let Some(entry) = slots.entry_for_slot(slot) else {
        return;
    };
    let Some(connection_slot) = connection_slots.get_mut(slot) else {
        return;
    };

    // Only a peer admitted as an unknown pairing candidate may enter this
    // quarantine. A restored bond failing to reconnect is not a pairing
    // failure for the currently open pairing window.
    if !connection_slot.pairing_candidate
        || !control.pairing_allowed(entry.host_id)
        || connection_slot.pairing_failure_recorded
    {
        return;
    }

    let backoff_ms =
        control.record_pairing_failure(entry.peer_identity, Instant::now().as_millis());
    connection_slot.pairing_failure_recorded = true;
    log::warn!(
        "firmware: pairing peer temporarily blocked host={} backoff_ms={}",
        entry.host_id.0,
        backoff_ms,
    );
}

fn decrement_active_ble_connections() -> usize {
    let mut current = BLE_ACTIVE_CONNECTIONS.load(Ordering::Relaxed);
    loop {
        if current == 0 {
            return 0;
        }
        match BLE_ACTIVE_CONNECTIONS.compare_exchange(
            current,
            current - 1,
            Ordering::Relaxed,
            Ordering::Relaxed,
        ) {
            Ok(_) => return current - 1,
            Err(next) => current = next,
        }
    }
}

fn publish_ble_disconnected(
    host_id: HostId,
    reason: u8,
    tx: BleDisconnectTx,
    publications: &mut GattPublications,
) -> usize {
    notification_queue::invalidate(host_id);
    telemetry::ble_disconnected();
    let _ = publications.push_back(disconnected_message(host_id, reason, tx));
    decrement_active_ble_connections()
}
