use super::connection::{BleConnectionTaskSlot, disconnect_connection_slot};
use super::gatt::Server;
use super::{BLE_CONNECTIONS_MAX, BLE_NOTIFY_TIMEOUT_MS, MANAGEMENT_NOTIFY_TIMEOUT_MS};
use crate::{notification_queue, telemetry};
use embassy_futures::select::select;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::channel::Receiver;
use embassy_time::{Duration, with_timeout};
use hidshift::ids::HostId;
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
    if connection_slots
        .get(slot_index)
        .and_then(|slot| slot.conn.as_ref())
        .is_none()
    {
        log_missing_ble_slot(host_id);
        return;
    }
    match command {
        BleTaskCommand::RejectPairing { .. } => {
            let Some(conn) = connection_slots
                .get(slot_index)
                .and_then(|slot| slot.conn.as_ref())
            else {
                return;
            };
            if let Err(err) = conn.raw().set_bondable(false) {
                log::warn!("firmware: ble set_bondable(false) failed: {:?}", err);
            }
        }
        BleTaskCommand::ClearBond { .. } => {
            if let Some(conn) = connection_slots
                .get(slot_index)
                .and_then(|slot| slot.conn.as_ref())
            {
                let _ = conn.raw().set_bondable(false);
            }
            disconnect_connection_slot(slots, connection_slots, slot_index, host_id, sender).await;
        }
        BleTaskCommand::AllowPairing { .. } => {
            let Some(conn) = connection_slots
                .get(slot_index)
                .and_then(|slot| slot.conn.as_ref())
            else {
                return;
            };
            if let Err(err) = conn.raw().set_bondable(true) {
                log::warn!("firmware: ble set_bondable(true) failed: {:?}", err);
            }
        }
        BleTaskCommand::ActivateInput { .. } => {}
        BleTaskCommand::Notify { .. } => {
            let critical_release = !matches!(
                command,
                BleTaskCommand::Notify {
                    reason: hidshift::NotifyReason::Input,
                    ..
                }
            );
            let notify_result = {
                let Some(conn) = connection_slots
                    .get(slot_index)
                    .and_then(|slot| slot.conn.as_ref())
                else {
                    return;
                };
                with_timeout(
                    Duration::from_millis(BLE_NOTIFY_TIMEOUT_MS),
                    dispatch_ble_command_to_slot(stack, server, conn, command),
                )
                .await
            };
            let failed = match notify_result {
                Ok(true) => false,
                Ok(false) => {
                    let _ = sender.try_send(ControlMessage::DiagnosticsEvent(
                        RuntimeDiagnosticsEvent::BleNotifyFailed,
                    ));
                    true
                }
                Err(_) => {
                    log::warn!("firmware: ble notify timeout host={}", host_id.0);
                    let _ = sender.try_send(ControlMessage::DiagnosticsEvent(
                        RuntimeDiagnosticsEvent::BleNotifyTimedOut { critical_release },
                    ));
                    true
                }
            };
            let Some(connection_slot) = connection_slots.get_mut(slot_index) else {
                return;
            };
            if !failed {
                connection_slot.notify_health.record_success();
                return;
            }
            let action = connection_slot.notify_health.record_failure();
            let consecutive_failures = connection_slot.notify_health.consecutive_failures();
            if action == BleNotifyFailureAction::Disconnect {
                log::warn!(
                    "firmware: disconnecting unhealthy BLE link host={} consecutive_notify_failures={}",
                    host_id.0,
                    consecutive_failures
                );
                disconnect_connection_slot(slots, connection_slots, slot_index, host_id, sender)
                    .await;
            }
        }
        BleTaskCommand::ManagementResponse { .. } => {
            let Some(conn) = connection_slots
                .get(slot_index)
                .and_then(|slot| slot.conn.as_ref())
            else {
                return;
            };
            if with_timeout(
                Duration::from_millis(MANAGEMENT_NOTIFY_TIMEOUT_MS),
                dispatch_ble_command_to_slot(stack, server, conn, command),
            )
            .await
            .is_err()
            {
                log::warn!(
                    "firmware: management response notify timeout host={}",
                    host_id.0
                );
                let _ = sender.try_send(ControlMessage::DiagnosticsEvent(
                    RuntimeDiagnosticsEvent::BleManagementNotifyTimedOut,
                ));
            }
        }
        BleTaskCommand::ManagementEvent { .. } => {
            let Some(conn) = connection_slots
                .get(slot_index)
                .and_then(|slot| slot.conn.as_ref())
            else {
                return;
            };
            let _ = dispatch_ble_command_to_slot(stack, server, conn, command).await;
        }
    }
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
        | BleTaskCommand::ActivateInput { host_id }
        | BleTaskCommand::ManagementResponse { host_id, .. }
        | BleTaskCommand::ManagementEvent { host_id, .. } => host_id,
    }
}

pub(super) fn log_ble_command_without_connection(command: BleTaskCommand) {
    match command {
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

async fn dispatch_ble_command_to_slot<C, P>(
    stack: &Stack<'_, C, P>,
    server: &Server<'_>,
    conn: &GattConnection<'_, '_, P>,
    command: BleTaskCommand,
) -> bool
where
    C: Controller,
    P: PacketPool,
{
    match command {
        BleTaskCommand::Notify {
            host_id,
            report,
            reason,
        } => {
            if !send_ble_hid_report(stack, server, conn, report).await {
                log::warn!(
                    "firmware: ble notify failed host={} reason={:?}",
                    host_id.0,
                    reason
                );
                return false;
            }
            true
        }
        BleTaskCommand::AllowPairing { host_id } => {
            log::info!("firmware: pairing enabled for host={}", host_id.0);
            true
        }
        BleTaskCommand::RejectPairing { host_id } => {
            log::info!("firmware: pairing disabled for host={}", host_id.0);
            true
        }
        BleTaskCommand::ClearBond { host_id, .. } => {
            log::info!("firmware: clear bond requested for host={}", host_id.0);
            true
        }
        BleTaskCommand::ActivateInput { host_id } => {
            log::debug!("firmware: input activated for host={}", host_id.0);
            true
        }
        BleTaskCommand::ManagementResponse { host_id, response } => {
            let success = server
                .management
                .response
                .notify(conn, &response.encode())
                .await
                .is_ok();
            if !success {
                log::warn!(
                    "firmware: management response notify failed host={}",
                    host_id.0
                );
            }
            success
        }
        BleTaskCommand::ManagementEvent { event, .. } => server
            .management
            .event
            .notify(conn, &event.encode())
            .await
            .is_ok(),
    }
}

async fn send_ble_hid_report<C, P>(
    stack: &Stack<'_, C, P>,
    server: &Server<'_>,
    conn: &GattConnection<'_, '_, P>,
    report: hidshift::reports::BleHidReport,
) -> bool
where
    C: Controller,
    P: PacketPool,
{
    let mut notification = core::pin::pin!(async {
        telemetry::notify_started();
        // The runtime already carries a typed report with the exact GATT payload
        // width. Avoid rebuilding a generic notification vector and validating it
        // a second time on this latency-sensitive path.
        let result = match report {
            hidshift::reports::BleHidReport::Keyboard(report) => {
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
            hidshift::reports::BleHidReport::Mouse(report) => {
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
            hidshift::reports::BleHidReport::Consumer(report) => {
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
        };
        result.is_ok()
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
