use btleplug::api::{Peripheral as _, WriteType};
use hidshift::{MANAGEMENT_EVENT_UUID, MANAGEMENT_RESPONSE_UUID, ManagementClientSession};
use uuid::Uuid;

use super::*;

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
        let (reply, _) = oneshot::channel();
        self.queued.push_back(QueuedRequest {
            command,
            fresh: true,
            reply,
            automatic_route,
        });
    }

    pub(super) async fn queue_internal(&mut self, command: ManagementCommand) {
        self.observe_requested_selection(command);
        self.push_internal(command);
        self.start_next().await;
    }

    pub(super) async fn queue_summary(&mut self) {
        self.push_internal(ManagementCommand::GetStatus);
        if self.dual_s3 {
            self.push_internal(ManagementCommand::GetOutputTargetStatus);
        }
        self.start_next().await;
    }

    pub(super) async fn start_next(&mut self) {
        if self.current_request.is_some() {
            return;
        }
        while let Some(request) = self.queued.pop_front() {
            let command = request.command;
            if !request.fresh
                && let Some(response) = self.cache.get(command)
            {
                let _ = request.reply.send(Ok(response));
                continue;
            }
            let Some(connection) = self.connection.as_ref() else {
                let _ = request.reply.send(Err("disconnected".into()));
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
            let result = match connection {
                Connection::Usb(connection) => connection.send(pending),
                Connection::Bluetooth(connection) => {
                    let result = tokio::time::timeout_at(
                        deadline,
                        connection.peripheral.write(
                            &connection.request,
                            &pending.encode(),
                            WriteType::WithResponse,
                        ),
                    )
                    .await;
                    match result {
                        Ok(result) => result.map_err(|error| error.to_string()),
                        Err(_) => Err("Bluetooth management write timed out".into()),
                    }
                }
            };
            match result {
                Ok(()) => {
                    self.current_request = Some(request);
                    self.request_deadline = Some(deadline);
                    if matches!(connection, Connection::Bluetooth(_)) {
                        self.response_read_deadline =
                            Some(tokio::time::Instant::now() + RESPONSE_READ_FALLBACK_DELAY);
                    }
                    return;
                }
                Err(error) => {
                    self.client.cancel();
                    self.reply_to_request(request, Err(error));
                    if self.usb_connected() {
                        self.disconnect();
                        return;
                    }
                }
            }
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
        self.queue_summary().await;
    }

    pub(super) async fn read_response_fallback(&mut self) {
        self.response_read_deadline = None;
        let Some(Connection::Bluetooth(connection)) = self.connection.as_ref() else {
            return;
        };
        let Some(deadline) = self.request_deadline else {
            return;
        };
        // The value may still be empty or belong to an older request.
        let response =
            tokio::time::timeout_at(deadline, connection.peripheral.read(&connection.response))
                .await;
        if let Ok(Ok(bytes)) = response
            && let Ok(Some(response)) = self.client.accept_notification(&bytes)
        {
            self.complete_request(Ok(response)).await;
        }
    }

    pub(super) async fn complete_request(&mut self, result: Result<ManagementResponse, String>) {
        self.client.cancel();
        self.request_deadline = None;
        self.response_read_deadline = None;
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
        if let Ok(response) = result {
            self.cache.observe(request.command, response);
            if response.result == ManagementResult::Ok {
                if matches!(request.command, ManagementCommand::SelectOutputTarget(_)) {
                    self.auto_notification = request.automatic_route;
                }
                self.observe_response(response);
            }
        }
        if let Err(Err(error)) = request.reply.send(result) {
            eprintln!("management request {:?}: {error}", request.command);
        }
    }

    fn observe_response(&mut self, response: ManagementResponse) {
        match response.payload {
            ManagementResponsePayload::ClientSession(ManagementClientSession {
                host_id: Some(host),
            }) => self.set_local_ble_host(host),
            ManagementResponsePayload::ClientSession(ManagementClientSession { host_id: None }) => {
            }
            ManagementResponsePayload::Status(status) => {
                self.reconnect_backoff.reset();
                let changed = self.status != Some(status);
                for (index, host) in status.hosts.iter().enumerate() {
                    if !host.known {
                        self.host_names[index] = None;
                        self.host_info_loaded[index] = false;
                        self.host_name_sources[index] = 0;
                    } else if !self.host_info_loaded[index] {
                        let command = ManagementCommand::GetHostInfo(HostId(index as u8 + 1));
                        // A WebView request already queued for this slot can supply the name.
                        if !self.queued.iter().any(|request| request.command == command) {
                            self.push_internal(command);
                        }
                    }
                }
                self.observe_local_host_registration(status);
                self.status = Some(status);
                if !self.dual_s3 {
                    let change = self.session.observe_status(status);
                    self.notify_target_change(change, None);
                }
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
                self.maybe_sync_local_computer_metadata();
                if changed {
                    self.publish_snapshot();
                }
            }
            ManagementResponsePayload::Schema(schema) => {
                let was_dual_s3 = self.dual_s3;
                self.dual_s3 =
                    schema.capabilities & hidshift::MANAGEMENT_CAPABILITY_DUAL_S3_WIRED != 0;
                self.computer_target_links = schema.capabilities
                    & hidshift::MANAGEMENT_CAPABILITY_COMPUTER_TARGET_LINKS
                    != 0;
                if self.dual_s3 && !was_dual_s3 {
                    self.push_internal(ManagementCommand::GetOutputTargetStatus);
                }
                self.maybe_register_wired_host_link();
                self.maybe_sync_local_computer_metadata();
            }
            ManagementResponsePayload::HostInfo(info) => {
                if let Some(index) = info
                    .host_id
                    .0
                    .checked_sub(1)
                    .map(usize::from)
                    .filter(|index| *index < 4)
                {
                    let name = core::str::from_utf8(info.name.as_bytes())
                        .ok()
                        .map(str::to_owned);
                    let changed = self.host_names[index] != name;
                    self.host_names[index] = name;
                    self.host_name_sources[index] = info.name_source;
                    self.host_info_loaded[index] = true;
                    self.maybe_write_local_host_name();
                    if changed {
                        self.publish_snapshot();
                    }
                }
            }
            _ => {}
        }
    }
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
    use hidshift::{ManagementUsbPresentationKind, OutputTargetAvailability};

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
