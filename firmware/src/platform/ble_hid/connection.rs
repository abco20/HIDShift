use super::advertising::{
    BleConnectionAdmission, admit_ble_connection, advertise_ble, advertise_if_slot_available,
    configure_ble_accept_list, reject_ble_connection,
};
use super::gatt::{
    ConnectionProgress, GattPublications, Server, process_gatt_event, restore_hid_subscriptions,
};
use super::notify::try_receive_ble_command;
use super::notify::{
    dispatch_ble_command_to_connected_slot, log_ble_command_without_connection, receive_ble_command,
};
use super::{
    BLE_ACTIVE_CONNECTIONS, BLE_ACTIVE_HOST_MASK, BLE_CONNECTION_PARAMETER_REQUEST_TIMEOUT_MS,
    BLE_CONNECTIONS_MAX, BLE_CONTROLLER_READY, HCI_CONNECTION_TERMINATED_BY_LOCAL_HOST,
};
use crate::{notification_queue, telemetry};
use bt_hci::cmd::le::{LeAddDeviceToFilterAcceptList, LeClearFilterAcceptList};
use bt_hci::controller::ControllerCmdSync;
use core::fmt::Write;
use core::future::{pending, poll_fn};
use core::sync::atomic::Ordering;
use embassy_futures::select::{Either, Either4, select, select4};
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::channel::{Receiver, TrySendError};
use embassy_time::{Duration, Instant, with_timeout};
use hidshift::ble::connection::restrict_advertising_to_bonded_peers;
use hidshift::ble::runtime::{BleManagementReadback, connected_message, disconnected_message};
use hidshift::ids::HostId;
use hidshift::runtime::message::ControlMessage;
use hidshift::runtime::{
    BleTaskCommand, RUNTIME_BLE_CONTROL_COMMAND_QUEUE_CAPACITY, RUNTIME_HOSTS_MAX,
    RuntimeDiagnosticsEvent,
};
use hidshift::storage::{FixedName, StorageState, StoredHostProfile};
use hidshift::{
    BleBondRevocations, BleConnectionSlots, BleConnectionTimingGate, BleInputGate, BleNotifyHealth,
    BlePairingBackoff, BlePeerIdentity,
};
use trouble_host::prelude::*;

pub(super) struct BleControlState<'backoff> {
    pairing_allowed: [bool; RUNTIME_HOSTS_MAX],
    restored_bond: [bool; RUNTIME_HOSTS_MAX],
    accept_list_ready: bool,
    revoked_bonds: BleBondRevocations<RUNTIME_HOSTS_MAX>,
    input_gate: BleInputGate<RUNTIME_HOSTS_MAX>,
    pairing_backoff: &'backoff mut BlePairingBackoff<RUNTIME_HOSTS_MAX>,
}

impl<'backoff> BleControlState<'backoff> {
    pub(super) fn new(
        restored_state: Option<&StorageState>,
        pairable_host: Option<HostId>,
        pairing_backoff: &'backoff mut BlePairingBackoff<RUNTIME_HOSTS_MAX>,
        accept_list_ready: bool,
    ) -> Self {
        let mut state = Self {
            pairing_allowed: [false; RUNTIME_HOSTS_MAX],
            restored_bond: [false; RUNTIME_HOSTS_MAX],
            accept_list_ready,
            revoked_bonds: BleBondRevocations::new(),
            input_gate: BleInputGate::new(),
            pairing_backoff,
        };
        if let Some(storage) = restored_state {
            for host in storage.hosts() {
                if host.bond.is_some() {
                    state.set_restored_bond(host.host_id, true);
                }
            }
        }
        if let Some(host_id) = pairable_host {
            state.set_pairing_allowed(host_id, true);
        }
        state
    }

    fn apply_command(&mut self, command: BleTaskCommand) {
        match command {
            BleTaskCommand::Notify {
                host_id,
                reason:
                    hidshift::NotifyReason::TargetSwitchRelease | hidshift::NotifyReason::SafetyRelease,
                ..
            } => self.input_gate.block(host_id),
            BleTaskCommand::Notify { .. }
            | BleTaskCommand::ManagementResponse { .. }
            | BleTaskCommand::ManagementEvent { .. } => {}
            BleTaskCommand::ActivateInput { host_id } => self.input_gate.activate(host_id),
            BleTaskCommand::AllowPairing { host_id } => {
                self.pairing_backoff.clear();
                self.set_pairing_allowed(host_id, true);
            }
            BleTaskCommand::RejectPairing { host_id } => {
                self.set_pairing_allowed(host_id, false);
                if self.pairing_host().is_none() {
                    self.pairing_backoff.clear();
                }
            }
            BleTaskCommand::ClearBond { host_id, bond } => {
                self.set_pairing_allowed(host_id, false);
                self.set_restored_bond(host_id, false);
                self.revoked_bonds.revoke(host_id, bond);
            }
        }
    }

    pub(super) fn pairing_allowed(&self, host_id: HostId) -> bool {
        host_id_index(host_id)
            .and_then(|index| self.pairing_allowed.get(index))
            .copied()
            .unwrap_or(false)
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

    pub(super) fn peer_is_revoked(&self, peer: BlePeerIdentity) -> bool {
        self.revoked_bonds.blocks(peer)
    }

    pub(super) fn confirm_security(&mut self, host_id: HostId) {
        self.revoked_bonds.clear_host(host_id);
    }

    pub(super) fn should_drop(&self, command: BleTaskCommand) -> bool {
        let BleTaskCommand::Notify {
            host_id,
            reason: hidshift::NotifyReason::Input,
            ..
        } = command
        else {
            return false;
        };
        self.input_gate.should_drop_input(host_id)
    }

    pub(super) fn pairing_host(&self) -> Option<HostId> {
        self.pairing_allowed
            .iter()
            .position(|allowed| *allowed)
            .map(|index| HostId((index + 1) as u8))
    }

    pub(super) fn bonded_peer_count(&self) -> usize {
        self.restored_bond.iter().filter(|bonded| **bonded).count()
    }

    pub(super) fn restrict_advertising_to_bonds(&self) -> bool {
        telemetry::ENABLED
            || restrict_advertising_to_bonded_peers(
                self.accept_list_ready,
                self.bonded_peer_count(),
                self.pairing_host().is_some(),
            )
    }

    fn set_pairing_allowed(&mut self, host_id: HostId, allowed: bool) {
        if let Some(index) = host_id_index(host_id) {
            if index < self.pairing_allowed.len() {
                self.pairing_allowed[index] = allowed;
            }
        }
    }

    pub(super) fn set_restored_bond(&mut self, host_id: HostId, restored: bool) {
        if let Some(index) = host_id_index(host_id) {
            if index < self.restored_bond.len() {
                self.restored_bond[index] = restored;
            }
        }
    }
}

pub(super) fn host_id_index(host_id: HostId) -> Option<usize> {
    host_id.0.checked_sub(1).map(|index| index as usize)
}

pub(super) async fn accept_ble_connections<'values, 'server, C>(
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
    pairable_host: Option<HostId>,
    pairing_backoff: &mut BlePairingBackoff<RUNTIME_HOSTS_MAX>,
) where
    C: Controller
        + ControllerCmdSync<LeClearFilterAcceptList>
        + ControllerCmdSync<LeAddDeviceToFilterAcceptList>,
{
    let accept_list_ready = configure_ble_accept_list(stack, restored_state).await;
    let mut control = BleControlState::new(
        restored_state,
        pairable_host,
        pairing_backoff,
        accept_list_ready,
    );
    // A completed synchronous HCI command proves that the controller runner
    // has finished Reset/event-mask setup and RF initialization. Starting the
    // second core any earlier can expose a pending level-6 radio interrupt to
    // the ProCpu default handler.
    BLE_CONTROLLER_READY.signal(());
    telemetry::configure_e2e_accept_list(stack).await;
    loop {
        match select(
            advertise_ble(peripheral, server, control.restrict_advertising_to_bonds()),
            receive_ble_command(control_receiver),
        )
        .await
        {
            Either::First(Ok(conn)) => {
                let admission = admit_ble_connection(
                    &conn,
                    restored_state,
                    &control,
                    Instant::now().as_millis(),
                );
                let (host_id, peer, restored_host) = match admission {
                    BleConnectionAdmission::Accept {
                        host_id,
                        peer,
                        restored_host,
                    } => (host_id, peer, restored_host),
                    BleConnectionAdmission::RejectUnknown => {
                        log::warn!(
                            "firmware: rejecting unknown BLE peer peer_address={:02X?}",
                            conn.raw().peer_address().into_inner()
                        );
                        reject_ble_connection(&conn);
                        continue;
                    }
                    BleConnectionAdmission::RejectBackoff { remaining_ms } => {
                        log::warn!(
                            "firmware: rejecting temporarily blocked pairing peer remaining_ms={} peer_address={:02X?}",
                            remaining_ms,
                            conn.raw().peer_address().into_inner()
                        );
                        reject_ble_connection(&conn);
                        continue;
                    }
                };
                let pairing_candidate = restored_host.is_none();
                configure_ble_connection(0, host_id, &conn, server, sender, peer, restored_host)
                    .await;
                manage_ble_connections(
                    stack,
                    peripheral,
                    server,
                    sender,
                    control_receiver,
                    conn,
                    host_id,
                    peer,
                    pairing_candidate,
                    restored_state,
                    &mut control,
                )
                .await;
            }
            Either::First(Err(err)) => {
                log::warn!("firmware: ble advertising failed: {:?}", err);
            }
            Either::Second(command) => {
                control.apply_command(command);
                log_ble_command_without_connection(command);
            }
        }
    }
}

async fn manage_ble_connections<'values, 'server, C>(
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
    first_conn: GattConnection<'values, 'server, DefaultPacketPool>,
    first_host: HostId,
    first_peer: BlePeerIdentity,
    first_pairing_candidate: bool,
    restored_state: Option<&StorageState>,
    control: &mut BleControlState<'_>,
) where
    C: Controller,
{
    let mut slots = BleConnectionSlots::<BLE_CONNECTIONS_MAX>::new();
    let mut connection_slots = core::array::from_fn(|_| BleConnectionTaskSlot::new());
    // Reuse the admission decision. Resolving again against the boot storage
    // can map a revoked peer back to its old host slot.
    if let Err(err) = slots.set_connected(0, first_host, first_peer) {
        log::error!("firmware: ble slot state error {:?}", err);
        first_conn.raw().disconnect();
        report_ble_disconnected(first_host, HCI_CONNECTION_TERMINATED_BY_LOCAL_HOST, sender).await;
        return;
    }
    assign_connection_to_slot(
        &mut connection_slots,
        0,
        first_conn,
        first_pairing_candidate,
    );

    let mut publications = GattPublications::new();
    'connections: loop {
        if slots.connected_count() == 0 {
            while !publications.is_empty() {
                if let Either::Second(command) = select(
                    flush_gatt_publications(&mut publications, sender),
                    receive_ble_command(control_receiver),
                )
                .await
                {
                    control.apply_command(command);
                    log_ble_command_without_connection(command);
                }
            }
            break;
        }

        // Keep one advertiser alive across report and GATT processing. The
        // previous loop rebuilt this future after every report; dropping its
        // Advertiser issued HCI Disable Advertising and the next iteration
        // immediately configured/enabled it again. Those control commands and
        // the first advertising event could preempt the following 7.5-ms BLE
        // connection event. Only connection/pairing-policy changes need to
        // rebuild the advertiser.
        let advertising = advertise_if_slot_available(
            peripheral,
            server,
            slots.should_advertise_additional_connection(
                control.pairing_host().is_some(),
                control.bonded_peer_count(),
            ),
            control.restrict_advertising_to_bonds(),
        );
        let mut advertising = core::pin::pin!(advertising);

        loop {
            match select4(
                control_receiver.ready_to_receive(),
                next_slot_event(&connection_slots, &mut publications, sender),
                notification_queue::ready(),
                advertising.as_mut(),
            )
            .await
            {
                // embassy-futures selection is biased by argument order.
                // Critical control/release commands stay first, but GATT
                // processing must precede ordinary HID notifications so a
                // sustained mouse stream cannot starve ATT requests.
                Either4::Fourth(Ok(conn)) => {
                    let admission = admit_ble_connection(
                        &conn,
                        restored_state,
                        control,
                        Instant::now().as_millis(),
                    );
                    let (host_id, peer_identity, restored_host) = match admission {
                        BleConnectionAdmission::Accept {
                            host_id,
                            peer,
                            restored_host,
                        } => (host_id, peer, restored_host),
                        BleConnectionAdmission::RejectUnknown => {
                            log::warn!(
                                "firmware: rejecting unknown BLE peer peer_address={:02X?}",
                                conn.raw().peer_address().into_inner()
                            );
                            reject_ble_connection(&conn);
                            continue 'connections;
                        }
                        BleConnectionAdmission::RejectBackoff { remaining_ms } => {
                            log::warn!(
                                "firmware: rejecting temporarily blocked pairing peer remaining_ms={} peer_address={:02X?}",
                                remaining_ms,
                                conn.raw().peer_address().into_inner()
                            );
                            reject_ble_connection(&conn);
                            continue 'connections;
                        }
                    };
                    let pairing_candidate = restored_host.is_none();
                    match slots.connect_first_free(host_id, peer_identity) {
                        Ok(assigned_slot) => {
                            configure_ble_connection(
                                assigned_slot.index(),
                                host_id,
                                &conn,
                                server,
                                sender,
                                peer_identity,
                                restored_host,
                            )
                            .await;
                            assign_connection_to_slot(
                                &mut connection_slots,
                                assigned_slot.index(),
                                conn,
                                pairing_candidate,
                            );
                        }
                        Err(err) => {
                            log::error!("firmware: ble slot state error {:?}", err);
                            conn.raw().disconnect();
                        }
                    }
                    continue 'connections;
                }
                Either4::Fourth(Err(err)) => {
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
                    )
                    .await;
                    match progress {
                        ConnectionProgress::Stay => {}
                        ConnectionProgress::SecurityEstablished { bond_ready } => {
                            let pairing_candidate = connection_slots
                                .get(slot)
                                .is_some_and(|connection_slot| connection_slot.pairing_candidate);
                            if (!pairing_candidate || bond_ready)
                                && let Some(entry) = slots.entry_for_slot(slot)
                            {
                                control.clear_pairing_failure(entry.peer_identity);
                                control.confirm_security(entry.host_id);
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
                        }
                        ConnectionProgress::SecurityFailed => {
                            record_pairing_failure_for_slot(
                                slot,
                                &slots,
                                &mut connection_slots,
                                control,
                            );
                            if let Some(conn) = connection_slots
                                .get(slot)
                                .and_then(|connection_slot| connection_slot.conn.as_ref())
                            {
                                let _ = conn.raw().set_bondable(false);
                                conn.raw().disconnect();
                            }
                        }
                        ConnectionProgress::Disconnected { reason } => {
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
                                    control,
                                );
                            }
                            if let Err(err) = slots.set_disconnected(slot) {
                                log::error!("firmware: ble slot state error {:?}", err);
                            }
                            clear_connection_slot(&mut connection_slots, slot);
                            continue 'connections;
                        }
                    }
                }
                Either4::First(()) | Either4::Third(()) => {
                    let Some(command) = try_receive_ble_command(control_receiver) else {
                        continue;
                    };
                    telemetry::ble_received(command);
                    let restart_advertising = command.changes_advertising_policy();
                    control.apply_command(command);
                    if control.should_drop(command) {
                        log::debug!("firmware: dropping stale notify after target release");
                        continue;
                    }
                    let connected_count = slots.connected_count();
                    dispatch_ble_command_to_connected_slot(
                        stack,
                        server,
                        &mut slots,
                        &mut connection_slots,
                        command,
                        sender,
                    )
                    .await;
                    if restart_advertising || slots.connected_count() != connected_count {
                        continue 'connections;
                    }
                }
            }
        }
    }
}

pub(super) struct BleConnectionTaskSlot<'values, 'server> {
    pub(super) conn: Option<GattConnection<'values, 'server, DefaultPacketPool>>,
    encryption_reported: bool,
    pairing_candidate: bool,
    pairing_failure_recorded: bool,
    connection_timing: BleConnectionTimingGate,
    pub(super) notify_health: BleNotifyHealth,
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
            management_response: BleManagementReadback::new(),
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
    publications: &mut GattPublications,
    sender: crate::runtime_task::ControlSender,
) -> (
    usize,
    GattConnectionEvent<'values, 'server, DefaultPacketPool>,
) {
    flush_gatt_publications(publications, sender).await;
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

fn assign_connection_to_slot<'values, 'server>(
    connection_slots: &mut [BleConnectionTaskSlot<'values, 'server>; BLE_CONNECTIONS_MAX],
    slot: usize,
    conn: GattConnection<'values, 'server, DefaultPacketPool>,
    pairing_candidate: bool,
) {
    if let Some(entry) = connection_slots.get_mut(slot) {
        entry.conn = Some(conn);
        entry.encryption_reported = false;
        entry.pairing_candidate = pairing_candidate;
        entry.pairing_failure_recorded = false;
        entry.connection_timing = BleConnectionTimingGate::new();
        entry.notify_health = BleNotifyHealth::new();
        entry.management_response.clear();
    }
}

fn clear_connection_slot<'values, 'server>(
    connection_slots: &mut [BleConnectionTaskSlot<'values, 'server>; BLE_CONNECTIONS_MAX],
    slot: usize,
) {
    if let Some(entry) = connection_slots.get_mut(slot) {
        entry.conn = None;
        entry.encryption_reported = false;
        entry.pairing_candidate = false;
        entry.pairing_failure_recorded = false;
        entry.connection_timing = BleConnectionTimingGate::new();
        entry.notify_health = BleNotifyHealth::new();
        entry.management_response.clear();
    }
}

pub(super) async fn disconnect_connection_slot(
    slots: &mut BleConnectionSlots<BLE_CONNECTIONS_MAX>,
    connection_slots: &mut [BleConnectionTaskSlot<'_, '_>; BLE_CONNECTIONS_MAX],
    slot_index: usize,
    host_id: HostId,
    sender: crate::runtime_task::ControlSender,
) {
    if let Some(conn) = connection_slots
        .get(slot_index)
        .and_then(|slot| slot.conn.as_ref())
    {
        conn.raw().disconnect();
    }
    let disconnected = match slots.set_disconnected(slot_index) {
        Ok(disconnected) => disconnected.is_some(),
        Err(err) => {
            log::error!("firmware: ble slot state error {:?}", err);
            false
        }
    };
    clear_connection_slot(connection_slots, slot_index);
    if disconnected {
        let active =
            report_ble_disconnected(host_id, HCI_CONNECTION_TERMINATED_BY_LOCAL_HOST, sender).await;
        log::info!(
            "firmware: locally disconnected BLE slot {} host={} active_ble={}",
            slot_index,
            host_id.0,
            active
        );
    }
}

async fn configure_ble_connection(
    slot: usize,
    host_id: HostId,
    conn: &GattConnection<'_, '_, DefaultPacketPool>,
    server: &Server<'_>,
    sender: crate::runtime_task::ControlSender,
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
    sender.send(connected_message(host_id)).await;
    if let Some(name) = fallback_ble_peer_name(peer.peer_address) {
        sender
            .send(ControlMessage::HostNameDiscovered { host_id, name })
            .await;
    }
    mark_host_connected(host_id);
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
    let timing = hidshift::low_latency_ble_connection_timing();
    let current = hidshift::BleConnectionParameters {
        interval_us: current_params.conn_interval.as_micros() as u32,
        peripheral_latency: current_params.peripheral_latency,
        supervision_timeout_ms: current_params.supervision_timeout.as_millis() as u32,
    };
    if !hidshift::connection_timing_update_required(current, timing) {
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
    control: &mut BleControlState<'_>,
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

pub(super) fn record_ble_disconnected(host_id: HostId) -> usize {
    notification_queue::invalidate(host_id);
    telemetry::ble_disconnected();
    let active = decrement_active_ble_connections();
    mark_host_disconnected(host_id);
    active
}

pub(super) async fn report_ble_disconnected(
    host_id: HostId,
    reason: u8,
    sender: crate::runtime_task::ControlSender,
) -> usize {
    let active = record_ble_disconnected(host_id);
    sender.send(disconnected_message(host_id)).await;
    sender
        .send(ControlMessage::DiagnosticsEvent(
            RuntimeDiagnosticsEvent::BleDisconnected { host_id, reason },
        ))
        .await;
    active
}

fn host_mask(host_id: HostId) -> usize {
    host_id
        .0
        .checked_sub(1)
        .filter(|index| (*index as usize) < usize::BITS as usize)
        .map(|index| 1usize << index)
        .unwrap_or(0)
}

fn mark_host_connected(host_id: HostId) {
    BLE_ACTIVE_HOST_MASK.fetch_or(host_mask(host_id), Ordering::AcqRel);
}

fn mark_host_disconnected(host_id: HostId) {
    BLE_ACTIVE_HOST_MASK.fetch_and(!host_mask(host_id), Ordering::AcqRel);
}
