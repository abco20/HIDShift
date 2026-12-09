use super::connection::{BleConnectionTaskSlot, disconnect_connection_slot};
use super::gatt::{GattPublications, Server};
use super::{BLE_CONNECTIONS_MAX, MANAGEMENT_NOTIFY_TIMEOUT_MS};
use crate::{notification_queue, telemetry};
use embassy_futures::select::select;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::channel::Receiver;
use embassy_time::{Duration, with_timeout};
use hidshift::ble::notify::hid_notify_timeout_ms;
use hidshift::ble::runtime::BleManagementRequests;
use hidshift::ids::HostId;
use hidshift::reports::{BleHidReport, CONSUMER_REPORT_LEN, KEYBOARD_REPORT_LEN, MOUSE_REPORT_LEN};
use hidshift::runtime::message::ControlMessage;
use hidshift::runtime::{
    BleTaskCommand, RUNTIME_BLE_CONTROL_COMMAND_QUEUE_CAPACITY, RuntimeDiagnosticsEvent,
};
use hidshift::{BleConnectionSlots, BleNotifyFailureAction};
use trouble_host::prelude::*;

pub(super) type BleControlReceiver = Receiver<
    'static,
    CriticalSectionRawMutex,
    BleTaskCommand,
    RUNTIME_BLE_CONTROL_COMMAND_QUEUE_CAPACITY,
>;

pub(super) fn try_receive_ble_command(control: BleControlReceiver) -> Option<BleTaskCommand> {
    // The producer publishes activation before its first notification. The
    // two dequeues share a critical section so a cross-core enqueue cannot
    // slip in between a check for activation and receipt of that notification.
    critical_section::with(|_| {
        control
            .try_receive()
            .ok()
            .or_else(notification_queue::try_receive)
    })
}

pub(super) async fn receive_ble_command(control: BleControlReceiver) -> BleTaskCommand {
    loop {
        select(control.ready_to_receive(), notification_queue::ready()).await;
        if let Some(command) = try_receive_ble_command(control) {
            return command;
        }
    }
}

pub(super) async fn dispatch_ble_command_to_connected_slot<C>(
    stack: &Stack<'_, C, DefaultPacketPool>,
    server: &Server<'_>,
    slots: &mut BleConnectionSlots<BLE_CONNECTIONS_MAX>,
    connection_slots: &mut [BleConnectionTaskSlot<'_, '_>; BLE_CONNECTIONS_MAX],
    command: BleTaskCommand,
    sender: crate::runtime_task::ControlSender,
    management_requests: &mut BleManagementRequests,
    publications: &mut GattPublications,
) where
    C: Controller,
{
    let host_id = ble_command_host_id(command);
    let Some(slot_index) = slots
        .dispatch_slot_for_host(host_id)
        .map(|slot| slot.index())
    else {
        log_missing_ble_slot(host_id);
        return;
    };
    let Some(conn) = connection_slots[slot_index].conn.as_ref() else {
        log_missing_ble_slot(host_id);
        return;
    };
    if matches!(
        command,
        BleTaskCommand::Notify { .. }
            | BleTaskCommand::ManagementResponse { .. }
            | BleTaskCommand::ManagementEvent { .. }
    ) && !conn
        .raw()
        .security_level()
        .is_ok_and(|level| level.encrypted())
    {
        return;
    }
    match command {
        BleTaskCommand::RejectPairing { .. } | BleTaskCommand::ClearBond { .. } => {
            if let Err(err) = conn.raw().set_bondable(false) {
                log::warn!("firmware: ble set_bondable(false) failed: {:?}", err);
            }
            // SMP snapshots the bondable flag when it starts. Closing the
            // pairing window must also end an unfinished pairing exchange.
            if connection_slots[slot_index].pairing_candidate
                || matches!(command, BleTaskCommand::ClearBond { .. })
            {
                disconnect_connection_slot(
                    slots,
                    connection_slots,
                    slot_index,
                    host_id,
                    management_requests,
                    publications,
                );
            }
        }
        BleTaskCommand::AllowPairing { .. } => {
            if let Err(err) = conn.raw().set_bondable(true) {
                log::warn!("firmware: ble set_bondable(true) failed: {:?}", err);
            }
        }
        BleTaskCommand::ActivateInput { .. } => {}
        BleTaskCommand::SetHostReconnectPaused { paused: false, .. } => {}
        BleTaskCommand::SetHostReconnectPaused { paused: true, .. } => {
            // Give the controller a chance to transmit the preceding releases
            // and a possible self-disconnect response before terminating the link.
            if with_timeout(
                ble_notify_timeout(conn),
                conn.raw().wait_for_transmitted_packets(),
            )
            .await
            .is_err()
            {
                log::debug!(
                    "firmware: timed out draining BLE packets for host={}",
                    host_id.0
                );
            }
            disconnect_connection_slot(
                slots,
                connection_slots,
                slot_index,
                host_id,
                management_requests,
                publications,
            );
        }
        BleTaskCommand::Notify { report, reason, .. } => {
            let critical_release = reason != hidshift::NotifyReason::Input;
            let max_attempts = if critical_release {
                usize::from(hidshift::BLE_NOTIFY_FAILURE_DISCONNECT_THRESHOLD)
            } else {
                1
            };
            let mut failed = true;
            for attempt in 0..max_attempts {
                let notify_result = with_timeout(
                    ble_notify_timeout(conn),
                    send_ble_hid_report(stack, server, conn, report),
                )
                .await;
                // The direct-send API also writes the shared GATT attribute.
                // Clear it before processing another ATT request, even on timeout.
                clear_shared_hid_value(server, report);
                match notify_result {
                    Ok(Ok(())) => {
                        failed = false;
                        break;
                    }
                    Ok(Err(error)) => {
                        log::warn!(
                            "firmware: ble notify failed host={} reason={:?} attempt={}/{} err={:?}",
                            host_id.0,
                            reason,
                            attempt + 1,
                            max_attempts,
                            error
                        );
                        if attempt + 1 == max_attempts {
                            let _ = sender.try_send(ControlMessage::DiagnosticsEvent(
                                RuntimeDiagnosticsEvent::BleNotifyFailed,
                            ));
                        }
                    }
                    Err(_) => {
                        log::warn!(
                            "firmware: ble notify timeout host={} attempt={}/{}",
                            host_id.0,
                            attempt + 1,
                            max_attempts
                        );
                        if attempt + 1 == max_attempts {
                            let _ = sender.try_send(ControlMessage::DiagnosticsEvent(
                                RuntimeDiagnosticsEvent::BleNotifyTimedOut { critical_release },
                            ));
                        }
                    }
                }
            }
            let connection_slot = &mut connection_slots[slot_index];
            if !failed {
                connection_slot.hid_readback.store(report);
                connection_slot.notify_health.record_success();
                return;
            }
            let action = connection_slot.notify_health.record_report_failure(reason);
            let consecutive_failures = connection_slot.notify_health.consecutive_failures();
            if action == BleNotifyFailureAction::Disconnect {
                log::warn!(
                    "firmware: disconnecting unhealthy BLE link host={} consecutive_notify_failures={}",
                    host_id.0,
                    consecutive_failures
                );
                disconnect_connection_slot(
                    slots,
                    connection_slots,
                    slot_index,
                    host_id,
                    management_requests,
                    publications,
                );
            }
        }
        BleTaskCommand::ManagementResponse { response, .. } => {
            let bytes = connection_slots[slot_index]
                .management_response
                .store(response);
            match with_timeout(
                Duration::from_millis(MANAGEMENT_NOTIFY_TIMEOUT_MS),
                server
                    .management
                    .response
                    .notify_value_immediate(stack, conn, bytes, |_, _| {}),
            )
            .await
            {
                Ok(Ok(())) => {}
                Ok(Err(error)) => log::warn!(
                    "firmware: management response notify failed host={} err={:?}",
                    host_id.0,
                    error
                ),
                Err(_) => {
                    log::warn!(
                        "firmware: management response notify timeout host={}",
                        host_id.0
                    );
                    let _ = sender.try_send(ControlMessage::DiagnosticsEvent(
                        RuntimeDiagnosticsEvent::BleManagementNotifyTimedOut,
                    ));
                }
            }
        }
        BleTaskCommand::ManagementEvent { event, .. } => {
            let _ = with_timeout(
                Duration::from_millis(MANAGEMENT_NOTIFY_TIMEOUT_MS),
                server.management.event.notify_value(conn, &event.encode()),
            )
            .await;
        }
    }
}

fn ble_notify_timeout(conn: &GattConnection<'_, '_, DefaultPacketPool>) -> Duration {
    let params = conn.raw().params();
    Duration::from_millis(hid_notify_timeout_ms(
        params.conn_interval.as_micros() as u32,
        params.peripheral_latency,
    ))
}

fn log_missing_ble_slot(host_id: HostId) {
    log::debug!("firmware: no ble slot for host_id={}", host_id.0);
}

fn ble_command_host_id(command: BleTaskCommand) -> HostId {
    match command {
        BleTaskCommand::Notify { host_id, .. }
        | BleTaskCommand::AllowPairing { host_id }
        | BleTaskCommand::RejectPairing { host_id }
        | BleTaskCommand::ClearBond { host_id, .. }
        | BleTaskCommand::SetHostReconnectPaused { host_id, .. }
        | BleTaskCommand::ActivateInput { host_id }
        | BleTaskCommand::ManagementResponse { host_id, .. }
        | BleTaskCommand::ManagementEvent { host_id, .. } => host_id,
    }
}

pub(super) fn log_ble_command_without_connection(command: BleTaskCommand) {
    match command {
        BleTaskCommand::SetHostReconnectPaused { .. } => {}
        BleTaskCommand::Notify {
            host_id, reason, ..
        } => {
            log::debug!(
                "firmware: dropping ble notify without connection host={} reason={:?}",
                host_id.0,
                reason
            );
        }
        BleTaskCommand::AllowPairing { host_id } => {
            log::info!(
                "firmware: pairing enabled for host={} without active connection",
                host_id.0
            );
        }
        BleTaskCommand::RejectPairing { host_id } => {
            log::info!(
                "firmware: pairing disabled for host={} without active connection",
                host_id.0
            );
        }
        BleTaskCommand::ClearBond { host_id, .. } => {
            log::info!("firmware: clear bond requested for host={}", host_id.0);
        }
        BleTaskCommand::ActivateInput { host_id } => {
            log::debug!("firmware: input activated for host={}", host_id.0);
        }
        BleTaskCommand::ManagementResponse { host_id, .. } => {
            log::debug!(
                "firmware: dropping management response without connection host={}",
                host_id.0
            );
        }
        BleTaskCommand::ManagementEvent { .. } => {}
    }
}

fn clear_shared_hid_value(server: &Server<'_>, report: BleHidReport) {
    let _ = match report {
        BleHidReport::Keyboard(_) => server
            .hid
            .keyboard_input_report
            .set(server, &[0; KEYBOARD_REPORT_LEN]),
        BleHidReport::Mouse(_) => server
            .hid
            .mouse_input_report
            .set(server, &[0; MOUSE_REPORT_LEN]),
        BleHidReport::Consumer(_) => server
            .hid
            .consumer_input_report
            .set(server, &[0; CONSUMER_REPORT_LEN]),
    };
}

async fn send_ble_hid_report<C, P>(
    stack: &Stack<'_, C, P>,
    server: &Server<'_>,
    conn: &GattConnection<'_, '_, P>,
    report: BleHidReport,
) -> Result<(), BleHostError<C::Error>>
where
    C: Controller,
    P: PacketPool,
{
    let mut notification = core::pin::pin!(async {
        telemetry::notify_started();
        // The runtime already carries a typed report with the exact GATT payload
        // width. Avoid rebuilding a generic notification vector and validating it
        // a second time on this latency-sensitive path.
        match report {
            BleHidReport::Keyboard(report) => {
                server
                    .hid
                    .keyboard_input_report
                    .notify_immediate(
                        stack,
                        conn,
                        report.as_bytes(),
                        telemetry::observe_ble_hci_tx,
                    )
                    .await
            }
            BleHidReport::Mouse(report) => {
                server
                    .hid
                    .mouse_input_report
                    .notify_immediate(
                        stack,
                        conn,
                        report.as_bytes(),
                        telemetry::observe_ble_hci_tx,
                    )
                    .await
            }
            BleHidReport::Consumer(report) => {
                server
                    .hid
                    .consumer_input_report
                    .notify_immediate(
                        stack,
                        conn,
                        report.as_bytes(),
                        telemetry::observe_ble_hci_tx,
                    )
                    .await
            }
        }
    });
    core::future::poll_fn(|context| poll_hid_notify(notification.as_mut(), context)).await
}

// The async function's constructor and poll code are placed independently by
// LTO. Keep the actual GATT/ATT poll identifiable for the IRAM linker hook.
#[inline(never)]
fn poll_hid_notify<F: core::future::Future>(
    notification: core::pin::Pin<&mut F>,
    context: &mut core::task::Context<'_>,
) -> core::task::Poll<F::Output> {
    notification.poll(context)
}
