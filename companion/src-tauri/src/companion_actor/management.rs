use btleplug::api::{Peripheral as _, WriteType};
use hidshift::management::{MANAGEMENT_EVENT_UUID, MANAGEMENT_RESPONSE_UUID, ManagementHostInfo};
use uuid::Uuid;

use super::*;

impl HostNames {
    fn clear(&mut self, index: usize) {
        self.values[index] = None;
        self.loaded[index] = false;
    }

    fn observe(&mut self, info: ManagementHostInfo) -> bool {
        let Some(index) = info.host_id.slot_index() else {
            return false;
        };
        let name = core::str::from_utf8(info.name.as_bytes())
            .ok()
            .map(str::to_owned);
        let changed = self.values[index] != name;
        self.values[index] = name;
        self.loaded[index] = true;
        changed
    }
}

impl QueuedRequest {
    fn internal(command: ManagementCommand, automatic_route: Option<AutomaticRouteSwitch>) -> Self {
        Self {
            command,
            fresh: true,
            computer_sync: false,
            reply: None,
            automatic_route,
        }
    }

    pub(super) fn reply(self, result: Result<ManagementResponse, String>) {
        if let Some(reply) = self.reply {
            let _ = reply.send(result);
        } else if let Err(error) = result {
            eprintln!("management request {:?}: {error}", self.command);
        }
    }
}

impl CompanionActor {
    pub(super) fn push_internal(&mut self, command: ManagementCommand) {
        self.push_internal_request(command, None);
    }

    pub(super) fn push_internal_request(
        &mut self,
        command: ManagementCommand,
        automatic_route: Option<AutomaticRouteSwitch>,
    ) {
        if self
            .queued
            .iter()
            .any(|request| request.fresh && request.command == command)
        {
            return;
        }
        self.queued
            .push_back(QueuedRequest::internal(command, automatic_route));
    }

    pub(super) async fn queue_internal(&mut self, command: ManagementCommand) {
        self.cancel_queued_automatic_selection(command);
        self.push_internal(command);
        self.start_next().await;
    }

    pub(super) async fn queue_summary(&mut self) {
        self.push_internal(ManagementCommand::GetStatus);
        self.push_internal(ManagementCommand::GetOutputTargetStatus);
        self.start_next().await;
    }

    pub(super) async fn start_next(&mut self) {
        if self.current_request.is_some() || self.pending_usb.is_some() {
            return;
        }
        loop {
            let request = if let Some(request) = self.queued.pop_front() {
                request
            } else if self.connection.is_some() {
                let wired = self.usb_connected() && self.local_wired_present;
                let Some(command) = self.computer_sync.next(tokio::time::Instant::now(), wired)
                else {
                    return;
                };
                QueuedRequest {
                    computer_sync: true,
                    ..QueuedRequest::internal(command, None)
                }
            } else {
                return;
            };
            let command = request.command;
            if request
                .reply
                .as_ref()
                .is_some_and(|reply| reply.is_closed())
            {
                continue;
            }
            if matches!(command, ManagementCommand::GetSettingsBatch { .. })
                && !self.cache.settings_schema_matches()
            {
                self.reply_to_request(request, Err("firmware settings schema mismatch".into()));
                continue;
            }
            if !request.fresh
                && let Some(response) = self.cache.get(command)
            {
                request.reply(Ok(response));
                continue;
            }
            let Some(connection) = self.connection.as_ref() else {
                request.reply(Err("disconnected".into()));
                reject_requests(&mut self.queued, "disconnected");
                return;
            };
            let pending = match self.client.begin(command) {
                Ok(pending) => pending,
                Err(error) => {
                    self.reply_to_request(request, Err(format!("{error:?}")));
                    continue;
                }
            };
            let deadline = tokio::time::Instant::now()
                + match connection {
                    Connection::Usb(_) => USB_REQUEST_TIMEOUT,
                    Connection::Bluetooth(_) => REQUEST_TIMEOUT,
                };
            match connection {
                Connection::Usb(connection) => {
                    if let Err(error) = connection.send(pending) {
                        self.client.cancel();
                        self.reply_to_request(request, Err(error));
                        self.disconnect();
                        return;
                    }
                }
                Connection::Bluetooth(connection) => {
                    let peripheral = connection.peripheral.clone();
                    let characteristic = connection.request.clone();
                    self.request_write = Some(tokio::spawn(async move {
                        peripheral
                            .write(&characteristic, &pending.encode(), WriteType::WithResponse)
                            .await
                            .map_err(|error| error.to_string())
                    }));
                }
            }
            self.current_request = Some(request);
            self.request_deadline = Some(deadline);
            return;
        }
    }

    pub(super) async fn notification(&mut self, notification: btleplug::api::ValueNotification) {
        let event_uuid = match parse_uuid(MANAGEMENT_EVENT_UUID) {
            Ok(uuid) => uuid,
            Err(_) => return,
        };
        if notification.uuid == event_uuid {
            self.management_event(&notification.value).await;
            return;
        }
        let response_uuid = match parse_uuid(MANAGEMENT_RESPONSE_UUID) {
            Ok(uuid) => uuid,
            Err(_) => return,
        };
        if notification.uuid == response_uuid {
            self.accept_response(&notification.value).await;
        }
    }

    async fn accept_response(&mut self, bytes: &[u8]) {
        if self.current_request.is_none() {
            return;
        }
        match self.client.accept_notification(bytes) {
            Ok(Some(response)) => self.complete_request(Ok(response)).await,
            Ok(None) => {}
            Err(error) => {
                self.complete_request(Err(format!("firmware response rejected: {error:?}")))
                    .await
            }
        }
    }

    pub(super) async fn hid_event(&mut self, event: NativeHidEvent) {
        match event {
            NativeHidEvent::Management(bytes) => self.management_event(&bytes).await,
            NativeHidEvent::Response(bytes) => self.accept_response(&bytes).await,
            NativeHidEvent::Disconnected(error) => {
                eprintln!("USB HID management connection closed: {error}");
                self.disconnect();
            }
        }
    }

    async fn management_event(&mut self, bytes: &[u8]) {
        if !self.session.accept_event(bytes).unwrap_or(false) {
            return;
        }
        self.management_revision = self.management_revision.wrapping_add(1);
        self.cache.invalidate_inventory();
        self.computer_sync.refresh(tokio::time::Instant::now());
        self.host_names.loaded = [false; hidshift::ids::HOST_SLOT_COUNT];
        self.publish_snapshot();
        self.queue_summary().await;
    }

    pub(super) async fn finish_request_write(
        &mut self,
        result: Result<Result<(), String>, tokio::task::JoinError>,
    ) {
        match result {
            Ok(Ok(())) => {
                self.response_read_deadline =
                    Some(tokio::time::Instant::now() + RESPONSE_READ_FALLBACK_DELAY);
            }
            Ok(Err(error)) => self.complete_request(Err(error)).await,
            Err(error) => self.complete_request(Err(error.to_string())).await,
        }
    }

    pub(super) fn start_response_read(&mut self) {
        self.response_read_deadline = None;
        let Some(Connection::Bluetooth(connection)) = self.connection.as_ref() else {
            return;
        };
        let peripheral = connection.peripheral.clone();
        let response = connection.response.clone();
        self.response_read = Some(tokio::spawn(async move {
            peripheral
                .read(&response)
                .await
                .map_err(|error| error.to_string())
        }));
    }

    pub(super) async fn finish_response_read(&mut self, result: Option<Result<Vec<u8>, String>>) {
        if self.current_request.is_none() {
            return;
        }
        self.response_read_deadline =
            Some(tokio::time::Instant::now() + RESPONSE_READ_FALLBACK_DELAY);
        if let Some(Ok(bytes)) = result
            && self.client.has_readback(&bytes)
        {
            // The client ignores older request IDs and reports invalid current replies.
            self.accept_response(&bytes).await;
        }
    }

    pub(super) fn cancel_exchange_io(&mut self) {
        if let Some(write) = self.request_write.take() {
            write.abort();
        }
        self.response_read_deadline = None;
        if let Some(read) = self.response_read.take() {
            read.abort();
        }
    }

    pub(super) async fn complete_request(&mut self, result: Result<ManagementResponse, String>) {
        self.client.cancel();
        self.request_deadline = None;
        self.cancel_exchange_io();
        if let Some(request) = self.current_request.take() {
            self.reply_to_request(request, result);
        }
        self.start_next().await;
    }

    fn reply_to_request(
        &mut self,
        request: QueuedRequest,
        result: Result<ManagementResponse, String>,
    ) {
        if request.computer_sync {
            let previous = self.computer_sync.identity();
            let context = self.computer_sync_context();
            self.computer_sync.complete(
                request.command,
                result.as_ref().ok().copied(),
                context,
                tokio::time::Instant::now(),
            );
            self.observe_computer_identity_change(previous != self.computer_sync.identity());
        }
        if let Ok(response) = result {
            let previous_bonds = self.cache.bond_state();
            self.cache.observe(request.command, response);
            if response.result == ManagementResult::Ok {
                if matches!(request.command, ManagementCommand::SelectOutputTarget(_)) {
                    if request.automatic_route.is_none() {
                        self.observe_successful_selection(request.command);
                    }
                    self.auto_notification = request.automatic_route.filter(|_| {
                        !self.queued.iter().any(|queued| {
                            queued.automatic_route.is_none()
                                && matches!(
                                    queued.command,
                                    ManagementCommand::SelectOutputTarget(_)
                                )
                        })
                    });
                }
                self.observe_response(response);
                if let Some(bonds) = self.cache.bond_state()
                    && Some(bonds) != previous_bonds
                {
                    if let Some(previous) = previous_bonds {
                        for (index, generation) in bonds.generations.iter().enumerate() {
                            if *generation != previous.generations[index] {
                                self.host_names.clear(index);
                                if generation.is_some() {
                                    self.push_internal(ManagementCommand::GetHostInfo(HostId(
                                        index as u8 + 1,
                                    )));
                                }
                            }
                        }
                    }
                    self.publish_snapshot();
                }
                if request.computer_sync
                    && matches!(request.command, ManagementCommand::SetSetting { .. })
                {
                    self.management_revision = self.management_revision.wrapping_add(1);
                    self.publish_snapshot();
                }
                queue_host_connection_readback(&mut self.queued, request.command);
                if !request.computer_sync
                    && matches!(
                        request.command,
                        ManagementCommand::ForgetHost(_)
                            | ManagementCommand::SetWiredHostLink { .. }
                            | ManagementCommand::SetHostName { .. }
                            | ManagementCommand::SetSetting { .. }
                    )
                {
                    self.computer_sync.refresh(tokio::time::Instant::now());
                }
            } else if request.reply.is_none() {
                eprintln!(
                    "management request {:?}: {:?}",
                    request.command, response.result
                );
            }
        } else {
            self.cache.invalidate_unconfirmed_write(request.command);
        }
        request.reply(result);
    }

    fn observe_response(&mut self, response: ManagementResponse) {
        match response.payload {
            ManagementResponsePayload::Status(status) => {
                self.reconnect_backoff.reset();
                let changed = self.status != Some(status);
                for (index, host) in status.hosts.iter().enumerate() {
                    if !host.known {
                        self.host_names.clear(index);
                    } else if !self.host_names.loaded[index] {
                        let command = ManagementCommand::GetHostInfo(HostId(index as u8 + 1));
                        // A WebView request already queued for this slot can supply the name.
                        if !self.queued.iter().any(|request| request.command == command) {
                            self.push_internal(command);
                        }
                    }
                }
                self.status = Some(status);
                let previous = self.computer_sync.identity();
                self.computer_sync
                    .observe_registration(status, tokio::time::Instant::now());
                self.observe_computer_identity_change(previous != self.computer_sync.identity());
                if changed {
                    self.publish_snapshot();
                }
            }
            ManagementResponsePayload::OutputTargetStatus(status) => {
                let changed = self.output_status != Some(status);
                self.output_status = Some(status);
                let change = self.session.observe_output_status(status);
                let automatic = take_activated_automatic_route(&mut self.auto_notification, status);
                self.notify_target_change(change, automatic);
                self.reconcile_local_route();
                if changed {
                    self.publish_snapshot();
                }
            }
            ManagementResponsePayload::HostInfo(info) => {
                // SetHostName returns the saved HostInfo before the command reply goes to the caller.
                let changed = self.host_names.observe(info);
                if changed {
                    self.publish_snapshot();
                }
            }
            _ => {}
        }
    }
}

fn queue_host_connection_readback(
    queued: &mut VecDeque<QueuedRequest>,
    command: ManagementCommand,
) {
    if !matches!(
        command,
        ManagementCommand::DisconnectHost(_) | ManagementCommand::ConnectHost(_)
    ) {
        return;
    }
    // The write acknowledges host status. Read the firmware's chosen output
    // before serving cached reads, and recompute automatic switches from it.
    let readback = ManagementCommand::GetOutputTargetStatus;
    queued.retain(|request| {
        request.automatic_route.is_none()
            && !(request.reply.is_none() && request.command == readback)
    });
    queued.push_front(QueuedRequest::internal(readback, None));
}

fn take_activated_automatic_route(
    pending: &mut Option<AutomaticRouteSwitch>,
    status: ManagementOutputTargetStatus,
) -> Option<AutomaticRouteSwitch> {
    let target = pending.as_ref()?.route.target();
    if status.selected != target {
        *pending = None;
        return None;
    }
    if status.active == Some(target) {
        return pending.take();
    }
    None
}

pub(super) fn parse_uuid(value: &str) -> Result<Uuid, String> {
    Uuid::parse_str(value).map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use hidshift::{
        management::{ManagementHostName, ManagementUsbPresentationKind},
        output_target::OutputTargetAvailability,
    };

    #[test]
    fn rename_acknowledgement_updates_tray_names() {
        let host = HostId(2);
        let mut status = ManagementStatus::empty(4);
        status.hosts[1].known = true;
        status.hosts[1].bonded = true;
        status.hosts[1].connected = true;
        let mut names = HostNames::default();
        let name = ManagementHostName::from_ascii("Work PC").unwrap();
        let mut paused = status.hosts[1];
        paused.connected = false;
        paused.reconnect_paused = true;
        let response = ManagementResponse {
            request_id: 1,
            result: ManagementResult::Ok,
            payload: ManagementResponsePayload::HostInfo(ManagementHostInfo {
                host_id: host,
                status: paused,
                name,
                name_source: 2,
            }),
        };
        let decoded = ManagementResponse::decode(&response.encode()).unwrap();
        let ManagementResponsePayload::HostInfo(info) = decoded.payload else {
            unreachable!();
        };
        assert!(names.observe(info));

        assert_eq!(
            names.values,
            [
                None,
                Some("Work PC".into()),
                None,
                None,
                None,
                None,
                None,
                None
            ]
        );
        let mut computer = LocalComputer {
            identity: LocalComputerIdentity {
                ble_host: Some(host),
                wired: false,
            },
            metadata: local_computer_metadata(),
        };
        computer.metadata.name = "OS hostname".into();
        let output = ManagementOutputTargetStatus {
            selected: ManagementOutputTarget::Ble(host),
            active: Some(ManagementOutputTarget::Ble(host)),
            availability: OutputTargetAvailability::Ready,
            wired_ready: false,
            ready_ble_mask: 0b10,
            effective_presentation: ManagementUsbPresentationKind::Fallback,
            mirror_configured: false,
            operation_id: 0,
        };
        assert_eq!(
            crate::native_tray::ready_destination_items(status, output, &names.values, &computer)
                .collect::<Vec<_>>(),
            [(
                "target-this-computer".into(),
                "✓ このPC · Work PC (Bluetooth)".into(),
                false
            )]
        );
        assert_eq!(
            crate::native_tray::host_connection_items(status, &names.values, 5),
            [(
                "host-disconnect-2-5".into(),
                "Work PC (接続済み) · 切断".into()
            )]
        );
        status.hosts[1] = paused;
        assert_eq!(
            crate::native_tray::host_connection_items(status, &names.values, 5),
            [(
                "host-connect-2-5".into(),
                "Work PC (再接続停止中) · 接続".into()
            )]
        );
    }

    #[test]
    fn host_connection_writes_prioritize_output_readback() {
        let local_host = HostId(1);
        let readback = ManagementCommand::GetOutputTargetStatus;
        let switch = AutomaticRouteSwitch {
            route: DestinationRoute::Ble(local_host),
            notify_fallback: true,
        };
        for command in [
            ManagementCommand::DisconnectHost(local_host),
            ManagementCommand::ConnectHost(local_host),
        ] {
            let (reply, _receive) = oneshot::channel();
            let mut queued = VecDeque::from([
                QueuedRequest {
                    command: readback,
                    fresh: false,
                    computer_sync: false,
                    reply: Some(reply),
                    automatic_route: None,
                },
                QueuedRequest::internal(select_destination_command(switch.route), Some(switch)),
                QueuedRequest::internal(ManagementCommand::GetStatus, None),
                QueuedRequest::internal(readback, None),
            ]);

            queue_host_connection_readback(&mut queued, command);

            assert_eq!(
                queued
                    .iter()
                    .map(|request| (request.command, request.fresh))
                    .collect::<Vec<_>>(),
                [
                    (readback, true),
                    (readback, false),
                    (ManagementCommand::GetStatus, true)
                ]
            );
        }
    }

    #[test]
    fn disconnect_fallback_notifies_once_across_output_readbacks() {
        let previous = ManagementOutputTarget::Ble(HostId(1));
        let fallback = ManagementOutputTarget::Ble(HostId(2));
        let mut session = ClientSessionTracker::default();
        let mut output = ManagementOutputTargetStatus {
            selected: previous,
            active: Some(previous),
            availability: OutputTargetAvailability::Ready,
            wired_ready: false,
            ready_ble_mask: 0b11,
            effective_presentation: ManagementUsbPresentationKind::Fallback,
            mirror_configured: false,
            operation_id: 0,
        };
        assert_eq!(session.observe_output_status(output), None);

        output.selected = fallback;
        output.active = None;
        output.availability = OutputTargetAvailability::ConnectedNotReady;
        output.ready_ble_mask = 0;
        assert_eq!(session.observe_output_status(output), None);

        output.active = Some(fallback);
        output.availability = OutputTargetAvailability::Ready;
        output.ready_ble_mask = 0b10;
        assert_eq!(
            session.observe_output_status(output),
            Some(ActiveTargetChange {
                previous,
                current: fallback
            })
        );
        assert_eq!(session.observe_output_status(output), None);

        // With the paused host reconnected, the firmware keeps the fallback selected.
        output.ready_ble_mask = 0b11;
        assert_eq!(session.observe_output_status(output), None);
    }

    #[test]
    fn automatic_route_notification_waits_for_the_requested_active_route() {
        let route = DestinationRoute::Ble(HostId(1));
        let switch = AutomaticRouteSwitch {
            route,
            notify_fallback: true,
        };
        let mut pending = Some(switch);
        let mut status = ManagementOutputTargetStatus {
            selected: route.target(),
            active: None,
            availability: OutputTargetAvailability::ConnectedNotReady,
            wired_ready: false,
            ready_ble_mask: 0,
            effective_presentation: ManagementUsbPresentationKind::Fallback,
            mirror_configured: false,
            operation_id: 0,
        };
        assert_eq!(take_activated_automatic_route(&mut pending, status), None);
        assert_eq!(pending, Some(switch));

        status.active = Some(route.target());
        status.availability = OutputTargetAvailability::Ready;
        assert_eq!(
            take_activated_automatic_route(&mut pending, status),
            Some(switch)
        );
        assert_eq!(take_activated_automatic_route(&mut pending, status), None);

        pending = Some(switch);
        status.selected = ManagementOutputTarget::Wired;
        status.active = Some(ManagementOutputTarget::Wired);
        assert_eq!(take_activated_automatic_route(&mut pending, status), None);
        assert_eq!(pending, None);
    }
}
