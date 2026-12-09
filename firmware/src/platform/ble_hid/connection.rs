use super::advertising::{
    BleConnectionAdmission, admit_ble_connection, advertise_if_slot_available,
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
    BLE_ACTIVE_CONNECTIONS, BLE_CONNECTION_PARAMETER_REQUEST_TIMEOUT_MS, BLE_CONNECTIONS_MAX,
    BLE_CONTROLLER_READY, HCI_CONNECTION_TERMINATED_BY_LOCAL_HOST,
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
use hidshift::ble::connection::{BleReconnectPolicy, restrict_advertising_to_bonded_peers};
use hidshift::ble::runtime::{
    BleHidReadback, BleManagementReadback, BleManagementRequests, connected_message,
    disconnected_message,
};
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
    profiles: [StoredHostProfile; RUNTIME_HOSTS_MAX],
    reconnect: BleReconnectPolicy<RUNTIME_HOSTS_MAX>,
    accept_list_ready: bool,
    revoked_bonds: BleBondRevocations<RUNTIME_HOSTS_MAX>,
    input_gate: BleInputGate<RUNTIME_HOSTS_MAX>,
    pairing_backoff: &'backoff mut BlePairingBackoff<RUNTIME_HOSTS_MAX>,
}

impl<'backoff> BleControlState<'backoff> {
    pub(super) fn new(
        restored_state: Option<&StorageState>,
        pairing_backoff: &'backoff mut BlePairingBackoff<RUNTIME_HOSTS_MAX>,
        accept_list_ready: bool,
    ) -> Self {
        let mut state = Self {
            pairing_allowed: [false; RUNTIME_HOSTS_MAX],
            profiles: [StoredHostProfile::empty(); RUNTIME_HOSTS_MAX],
            // Storage delivers the same boot snapshot to the runtime owner and BLE task.
            reconnect: BleReconnectPolicy::from_storage(restored_state),
            accept_list_ready,
            revoked_bonds: BleBondRevocations::new(),
            input_gate: BleInputGate::new(),
            pairing_backoff,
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
                self.reconnect.reset_host(host_id);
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
                self.reconnect.reset_host(host_id);
                let bond = self
                    .profile_mut(host_id)
                    .and_then(|profile| {
                        let previous = profile.bond;
                        *profile = StoredHostProfile::empty();
                        previous
                    })
                    .or(bond);
                if bond.is_some() {
                    self.accept_list_ready = false;
                    self.revoked_bonds.revoke(host_id, bond);
                }
            }
            BleTaskCommand::SetHostReconnectPaused { host_id, paused } => {
                self.reconnect.set_paused(host_id, paused);
                if paused {
                    self.input_gate.block(host_id);
                }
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

    pub(super) fn should_drop(&self, command: BleTaskCommand) -> bool {
        match command {
            BleTaskCommand::Notify {
                host_id, reason, ..
            } => self.input_gate.should_drop_notification(host_id, reason),
            _ => false,
        }
    }

    pub(super) fn pairing_host(&self) -> Option<HostId> {
        self.pairing_allowed
            .iter()
            .position(|allowed| *allowed)
            .map(|index| HostId((index + 1) as u8))
    }

    pub(super) fn bonded_peer_count(&self) -> usize {
        self.profiles
            .iter()
            .filter(|host| host.bond.is_some())
            .count()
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

    fn should_advertise(&self, slots: &BleConnectionSlots<BLE_CONNECTIONS_MAX>) -> bool {
        self.reconnect
            .should_advertise(&self.profiles, slots, self.pairing_host().is_some())
    }

    pub(super) fn admit_bonded_peer(
        &self,
        peer: BlePeerIdentity,
    ) -> Result<Option<StoredHostProfile>, HostId> {
        self.reconnect
            .admit_bonded_peer(&self.profiles, peer, self.pairing_host())
            .map(|host| host.copied())
    }

    fn profile_mut(&mut self, host_id: HostId) -> Option<&mut StoredHostProfile> {
        self.profiles.get_mut(host_id_index(host_id)?)
    }

    fn record_bond(&mut self, host_id: HostId, bond: hidshift::storage::StoredBond) {
        self.reconnect.reset_host(host_id);
        if let Some(profile) = self.profile_mut(host_id) {
            let changed = profile.bond != Some(bond);
            profile.host_id = host_id;
            profile.bond = Some(bond);
            if changed {
                // The address-only list was programmed from the boot bonds.
                self.accept_list_ready = false;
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
    pairing_backoff: &mut BlePairingBackoff<RUNTIME_HOSTS_MAX>,
) where
    C: Controller
        + ControllerCmdSync<LeClearFilterAcceptList>
        + ControllerCmdSync<LeAddDeviceToFilterAcceptList>,
{
    let accept_list_ready = configure_ble_accept_list(stack, restored_state).await;
    let mut control = BleControlState::new(restored_state, pairing_backoff, accept_list_ready);
    // A completed synchronous HCI command proves that the controller runner
    // has finished Reset/event-mask setup and RF initialization. Starting the
    // second core any earlier can expose a pending level-6 radio interrupt to
    // the ProCpu default handler.
    BLE_CONTROLLER_READY.signal(());
    telemetry::configure_e2e_accept_list(stack).await;
    let mut management_requests = BleManagementRequests::new();
    loop {
        let result = {
            let advertising = advertise_if_slot_available(
                peripheral,
                control.should_advertise(&BleConnectionSlots::new()),
                control.restrict_advertising_to_bonds(),
            );
            let mut advertising = core::pin::pin!(advertising);
            loop {
                match select(receive_ble_command(control_receiver), advertising.as_mut()).await {
                    Either::First(command) => {
                        let restart = command.changes_advertising_policy();
                        control.apply_command(command);
                        if let BleTaskCommand::ManagementResponse { host_id, response } = command {
                            management_requests.complete(host_id, response);
                        }
                        log_ble_command_without_connection(command);
                        if restart {
                            break None;
                        }
                    }
                    Either::Second(result) => break Some(result),
                }
            }
        };
        let Some(result) = result else { continue };
        let conn = match result {
            Ok(conn) => conn,
            Err(error) => {
                log::warn!("firmware: ble advertising failed: {:?}", error);
                continue;
            }
        };
        let Some((host_id, peer, restored_host)) = admit_or_disconnect(&conn, &control) else {
            continue;
        };
        let Ok(conn) = conn.with_attribute_server(server) else {
            continue;
        };
        manage_ble_connections(
            stack,
            peripheral,
            server,
            sender,
            control_receiver,
            conn,
            host_id,
            peer,
            restored_host.as_ref(),
            &mut control,
            &mut management_requests,
        )
        .await;
    }
}

fn admit_or_disconnect<P: PacketPool>(
    conn: &Connection<'_, P>,
    control: &BleControlState<'_>,
) -> Option<(HostId, BlePeerIdentity, Option<StoredHostProfile>)> {
    match admit_ble_connection(conn, control, Instant::now().as_millis()) {
        BleConnectionAdmission::Accept {
            host_id,
            peer,
            restored_host,
        } => {
            return Some((host_id, peer, restored_host));
        }
        BleConnectionAdmission::RejectUnknown => log::warn!(
            "firmware: rejecting unknown BLE peer peer_address={:02X?}",
            conn.peer_address().into_inner()
        ),
        BleConnectionAdmission::RejectBonded { host_id } => {
            log::debug!("firmware: reconnect disabled for BLE host={}", host_id.0)
        }
        BleConnectionAdmission::RejectBackoff { remaining_ms } => log::warn!(
            "firmware: rejecting temporarily blocked pairing peer remaining_ms={} peer_address={:02X?}",
            remaining_ms,
            conn.peer_address().into_inner()
        ),
    }
    reject_ble_connection(conn);
    None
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
    first_restored_host: Option<&StoredHostProfile>,
    control: &mut BleControlState<'_>,
    management_requests: &mut BleManagementRequests,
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
        return;
    }
    let mut publications = GattPublications::new();
    configure_ble_connection(
        0,
        first_host,
        &first_conn,
        server,
        &mut publications,
        first_peer,
        first_restored_host,
    );
    assign_connection_to_slot(
        &mut connection_slots,
        0,
        first_conn,
        first_restored_host.is_none(),
    );

    'connections: loop {
        while !publications.is_empty() {
            if let Either::Second(command) = select(
                flush_gatt_publications(&mut publications, sender),
                receive_ble_command(control_receiver),
            )
            .await
            {
                handle_ble_command(
                    stack,
                    server,
                    &mut slots,
                    &mut connection_slots,
                    control,
                    management_requests,
                    &mut publications,
                    command,
                    sender,
                )
                .await;
            }
        }
        if slots.connected_count() == 0 {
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
            control.should_advertise(&slots),
            control.restrict_advertising_to_bonds(),
        );
        let mut advertising = core::pin::pin!(advertising);

        loop {
            while !publications.is_empty() {
                if let Either::Second(command) = select(
                    flush_gatt_publications(&mut publications, sender),
                    receive_ble_command(control_receiver),
                )
                .await
                {
                    let restart = command.changes_advertising_policy();
                    let connected_count = slots.connected_count();
                    handle_ble_command(
                        stack,
                        server,
                        &mut slots,
                        &mut connection_slots,
                        control,
                        management_requests,
                        &mut publications,
                        command,
                        sender,
                    )
                    .await;
                    if restart || slots.connected_count() != connected_count {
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
                Either4::Third(Ok(conn)) => {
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
                    if let Some((host_id, peer, restored_host)) =
                        admit_or_disconnect(&conn, control)
                    {
                        match slots.connect_first_free(host_id, peer) {
                            Ok(assigned_slot) => {
                                let index = assigned_slot.index();
                                if let Ok(conn) = conn.with_attribute_server(server) {
                                    configure_ble_connection(
                                        index,
                                        host_id,
                                        &conn,
                                        server,
                                        &mut publications,
                                        peer,
                                        restored_host.as_ref(),
                                    );
                                    assign_connection_to_slot(
                                        &mut connection_slots,
                                        index,
                                        conn,
                                        restored_host.is_none(),
                                    );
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
                    }
                    continue 'connections;
                }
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
                        management_requests,
                        control.profile_mut(host_id),
                        entry.pairing_candidate,
                    )
                    .await;
                    match progress {
                        ConnectionProgress::Stay => {}
                        ConnectionProgress::SecurityEstablished { bond } => {
                            let bond_ready = bond.is_some();
                            if let Some(bond) = bond {
                                control.record_bond(host_id, bond);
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
                            management_requests.invalidate(host_id);
                            clear_connection_slot(&mut connection_slots, slot);
                            continue 'connections;
                        }
                    }
                }
                Either4::First(()) | Either4::Fourth(()) => {
                    let Some(command) = try_receive_ble_command(control_receiver) else {
                        continue;
                    };
                    let restart_advertising = command.changes_advertising_policy();
                    let connected_count = slots.connected_count();
                    handle_ble_command(
                        stack,
                        server,
                        &mut slots,
                        &mut connection_slots,
                        control,
                        management_requests,
                        &mut publications,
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

async fn handle_ble_command<C: Controller>(
    stack: &Stack<'_, C, DefaultPacketPool>,
    server: &Server<'_>,
    slots: &mut BleConnectionSlots<BLE_CONNECTIONS_MAX>,
    connection_slots: &mut [BleConnectionTaskSlot<'_, '_>; BLE_CONNECTIONS_MAX],
    control: &mut BleControlState<'_>,
    management_requests: &mut BleManagementRequests,
    publications: &mut GattPublications,
    mut command: BleTaskCommand,
    sender: crate::runtime_task::ControlSender,
) {
    telemetry::ble_received(command);
    control.apply_command(command);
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
    dispatch_ble_command_to_connected_slot(
        stack,
        server,
        slots,
        connection_slots,
        command,
        sender,
        management_requests,
        publications,
    )
    .await;
}

pub(super) struct BleConnectionTaskSlot<'values, 'server> {
    pub(super) conn: Option<GattConnection<'values, 'server, DefaultPacketPool>>,
    encryption_reported: bool,
    pub(super) pairing_candidate: bool,
    pairing_failure_recorded: bool,
    connection_timing: BleConnectionTimingGate,
    pub(super) notify_health: BleNotifyHealth,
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
            hid_readback: BleHidReadback::new(),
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
        entry.hid_readback = BleHidReadback::new();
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
        entry.hid_readback = BleHidReadback::new();
        entry.management_response.clear();
    }
}

pub(super) fn disconnect_connection_slot(
    slots: &mut BleConnectionSlots<BLE_CONNECTIONS_MAX>,
    connection_slots: &mut [BleConnectionTaskSlot<'_, '_>; BLE_CONNECTIONS_MAX],
    slot_index: usize,
    host_id: HostId,
    management_requests: &mut BleManagementRequests,
    publications: &mut GattPublications,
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
    management_requests.invalidate(host_id);
    clear_connection_slot(connection_slots, slot_index);
    if disconnected {
        let active = publish_ble_disconnected(
            host_id,
            HCI_CONNECTION_TERMINATED_BY_LOCAL_HOST,
            publications,
        );
        log::info!(
            "firmware: locally disconnected BLE slot {} host={} active_ble={}",
            slot_index,
            host_id.0,
            active
        );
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

pub(super) fn publish_ble_disconnected(
    host_id: HostId,
    reason: u8,
    publications: &mut GattPublications,
) -> usize {
    notification_queue::invalidate(host_id);
    telemetry::ble_disconnected();
    let _ = publications.push_back(disconnected_message(host_id));
    let _ = publications.push_back(ControlMessage::DiagnosticsEvent(
        RuntimeDiagnosticsEvent::BleDisconnected { host_id, reason },
    ));
    decrement_active_ble_connections()
}
