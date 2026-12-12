//! Keep one advertiser alive across commands, GATT work and ordinary HID input.

use super::advertising::{ConnectionRejection, advertise, reject_ble_connection};
use super::controller_lists::{ControllerLists, PrivacyController};
use super::gatt::{GattPublications, Server};
use super::notify::{receive_ble_command, try_receive_ble_command};
use super::session::BleSessions;
use crate::channels::BLE_CONTROLLER_READY;
use crate::notification_queue;
use core::future::poll_fn;
use embassy_futures::select::{Either, Either4, select, select4};
use embassy_sync::channel::TrySendError;
use hidshift::storage::StorageState;
use trouble_host::prelude::*;

pub(super) async fn accept_ble_connections<'values, 'server, C: PrivacyController>(
    stack: &Stack<'values, C, DefaultPacketPool>,
    peripheral: &mut Peripheral<'values, C, DefaultPacketPool>,
    server: &'server Server<'server>,
    sender: crate::channels::ControlSender,
    control_receiver: crate::channels::BleControlReceiver,
    restored_state: Option<&StorageState>,
) {
    let mut controller_lists = ControllerLists::read(stack).await;
    // A completed synchronous HCI command proves the controller runner has
    // finished Reset and RF initialization before the second core starts.
    BLE_CONTROLLER_READY.signal(());
    let mut sessions = BleSessions::new(restored_state);
    let mut publications = GattPublications::new();
    let mut pairing_retry = false;

    'connections: loop {
        // Canceling the previous accept future only schedules HCI Disable.
        // Wait for acknowledgment, then drain links that raced cancellation;
        // they belong to the old advertising policy.
        peripheral.wait_for_advertising_idle().await;
        while let Some(conn) = peripheral.try_accept() {
            reject_ble_connection(&conn);
        }
        let policy = sessions.connection_policy();
        let mode = match controller_lists
            .synchronize(stack, policy, sessions.profiles())
            .await
        {
            Ok(mode) => Some(mode),
            Err(error) => {
                log::warn!("firmware: BLE controller list update failed: {:?}", error);
                None
            }
        };

        let advertising = advertise(peripheral, mode, core::mem::take(&mut pairing_retry));
        let deadline = sessions.request_deadline();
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
            // Drain publications before accepting another GATT event. Commands
            // can still progress when the runtime is blocked on outbound BLE work.
            let command = if !publications.is_empty() {
                match select(
                    flush_gatt_publications(&mut publications, sender),
                    receive_ble_command(control_receiver),
                )
                .await
                {
                    Either::First(()) => continue,
                    Either::Second(command) => command,
                }
            } else {
                // Selection is biased. Control and releases take priority. GATT
                // precedes ordinary input so a mouse stream cannot starve ATT.
                match select4(
                    control_receiver.ready_to_receive(),
                    sessions.next_event(),
                    advertising.as_mut(),
                    notification_queue::ready(),
                )
                .await
                {
                    Either4::First(()) | Either4::Fourth(()) => {
                        let Some(command) = try_receive_ble_command(control_receiver) else {
                            continue;
                        };
                        command
                    }
                    Either4::Second((slot, event)) => {
                        // ATT replies must run to completion outside select.
                        if sessions
                            .process_event(
                                slot,
                                event,
                                stack,
                                server,
                                &mut publications,
                                &mut controller_lists,
                            )
                            .await
                        {
                            continue 'connections;
                        }
                        continue;
                    }
                    Either4::Third(result) => {
                        match result {
                            Ok(Some(conn)) => {
                                pairing_retry =
                                    sessions.accept(conn, server, policy, &mut publications)
                                        == Err(ConnectionRejection::PairingBackoff);
                            }
                            Ok(None) => {}
                            Err(err) => log::warn!("firmware: ble advertising failed: {:?}", err),
                        }
                        continue 'connections;
                    }
                }
            };
            if sessions.dispatch(stack, server, command, sender).await {
                continue 'connections;
            }
        }
    }
}

async fn flush_gatt_publications(
    publications: &mut GattPublications,
    sender: crate::channels::ControlSender,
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
