use btleplug::api::{Peripheral as _, WriteType};
use hidshift::{MANAGEMENT_EVENT_UUID, MANAGEMENT_RESPONSE_UUID, ManagementClientSession};
use hidshift_client::ClientError;
use uuid::Uuid;

use super::*;

impl CompanionActor {
    pub(super) fn push_internal(&mut self, command: ManagementCommand) {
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
            if let Some(Connection::Usb(connection)) = self.connection.as_mut() {
                let result = connection.request(&mut self.client, command);
                match result {
                    Ok(response) => {
                        self.observe_response(command, response);
                        let _ = request.reply.send(Ok(response));
                    }
                    Err(error) => {
                        let _ = request.reply.send(Err(error));
                        self.disconnect();
                        return;
                    }
                }
                continue;
            }

            let Some(Connection::Bluetooth(connection)) = self.connection.as_ref() else {
                // Reject everything: a request left queued here blocks
                // `promote_usb`, so the actor could never reconnect.
                let _ = request.reply.send(Err("disconnected".into()));
                reject_requests(&mut self.queued, "disconnected");
                return;
            };
            match self.client.begin(command) {
                Ok(pending) => match connection
                    .peripheral
                    .write(
                        &connection.request,
                        &pending.encode(),
                        WriteType::WithResponse,
                    )
                    .await
                {
                    Ok(()) => {
                        self.current_request = Some(request);
                        self.request_deadline = Some(tokio::time::Instant::now() + REQUEST_TIMEOUT);
                        self.response_read_deadline =
                            Some(tokio::time::Instant::now() + RESPONSE_READ_FALLBACK_DELAY);
                        return;
                    }
                    Err(error) => {
                        let _ = self.client.cancel();
                        let _ = request.reply.send(Err(error.to_string()));
                    }
                },
                Err(error) => {
                    let _ = request.reply.send(Err(format!("{error:?}")));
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
        let Ok(Some(response)) = accept_response_notification(
            &mut self.client,
            notification.uuid,
            response_uuid,
            &notification.value,
        ) else {
            return;
        };
        self.complete_response(response).await;
    }

    pub(super) async fn hid_event(&mut self, event: NativeHidEvent) {
        match event {
            NativeHidEvent::Management(bytes) => self.management_event(&bytes).await,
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
        let response = connection.peripheral.read(&connection.response).await;
        if let Ok(bytes) = response
            && let Ok(Some(response)) = self.client.accept_notification(&bytes)
        {
            self.complete_response(response).await;
        }
        // A read is only a one-shot fallback for a notification lost around
        // subscription setup. Repeated ATT reads keep an otherwise idle host
        // connection active and can steal radio events from the HID target.
    }

    async fn complete_response(&mut self, response: ManagementResponse) {
        self.request_deadline = None;
        self.response_read_deadline = None;
        if let Some(request) = self.current_request.take() {
            self.observe_response(request.command, response);
            let _ = request.reply.send(Ok(response));
        }
        self.start_next().await;
    }

    fn observe_response(&mut self, command: ManagementCommand, response: ManagementResponse) {
        self.cache.observe(command, response);
        match response.payload {
            ManagementResponsePayload::ClientSession(ManagementClientSession {
                host_id: Some(host),
            }) => self.set_local_ble_host(host),
            ManagementResponsePayload::ClientSession(ManagementClientSession { host_id: None }) => {
            }
            ManagementResponsePayload::Status(status) => {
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
                    let notification = self.session.observe_status(status);
                    self.notify_target_change(notification);
                }
                if changed {
                    self.publish_snapshot();
                }
            }
            ManagementResponsePayload::OutputTargetStatus(status) => {
                let changed = self.output_status != Some(status);
                self.output_status = Some(status);
                self.route_switch_pending = false;
                let notification = self.session.observe_output_status(status);
                self.notify_target_change(notification);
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

pub(super) fn parse_uuid(value: &str) -> Result<Uuid, String> {
    Uuid::parse_str(value).map_err(|error| error.to_string())
}

pub(super) fn accept_response_notification(
    client: &mut ManagementClient,
    notification_uuid: Uuid,
    response_uuid: Uuid,
    bytes: &[u8],
) -> Result<Option<ManagementResponse>, ClientError> {
    if notification_uuid != response_uuid {
        return Ok(None);
    }
    client.accept_notification(bytes)
}
