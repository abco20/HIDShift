use std::collections::VecDeque;

use futures_util::StreamExt;
use hidshift::{
    HostId, ManagementCommand, ManagementOutputTarget, ManagementOutputTargetStatus,
    ManagementResponse, ManagementResponsePayload, ManagementResult, ManagementStatus, SettingId,
    SettingTarget,
};
use hidshift_client::{
    ActiveTargetChange, ClientSessionTracker, ManagementCache, ManagementClient, host_index,
};
use hidshift_manager_ui::{
    DestinationRoute, LocalComputer, LocalComputerIdentity, LocalComputerMetadata,
    select_destination_command, target_belongs_to_local_computer,
};
use tauri::Emitter;
use tauri_plugin_autostart::ManagerExt;
use tokio::sync::{mpsc, oneshot};

use crate::native_bluetooth::{BluetoothManager, NativeBluetooth, NotificationStream};
use crate::native_hid::{NativeHid, NativeHidEvent};
use crate::native_notification::DesktopNotifier;
use crate::native_state::{
    AutomaticRouteSwitch, CompanionSnapshot, ComputerMetadataRegistration, LocalRoutePolicy,
    NativeConnectionKind, NativePreferences, WiredHostLinkRegistration, exclude_paused_ble_routes,
    firmware_host_name, load_preferences, local_computer_metadata, retain_registered_local_host,
    save_preferences, standard_wired_present, standard_wired_ready,
};

mod management;

pub enum ActorCommand {
    Connect(oneshot::Sender<Result<ConnectedTransport, String>>),
    Snapshot(oneshot::Sender<CompanionSnapshot>),
    SetNotifications {
        enabled: bool,
        reply: oneshot::Sender<Result<CompanionSnapshot, String>>,
    },
    SetAutostartState(bool),
    SelectThisComputer,
    SelectDestination(DestinationRoute),
    Request {
        command: ManagementCommand,
        fresh: bool,
        connection_revision: u64,
        reply: Reply,
    },
    Shutdown,
}

#[derive(serde::Serialize)]
pub struct ConnectedTransport {
    label: String,
    revision: u64,
}

enum Connection {
    Usb(NativeHid),
    Bluetooth(NativeBluetooth),
}

impl Connection {
    fn label(&self) -> String {
        match self {
            Self::Usb(connection) => connection.label().into(),
            Self::Bluetooth(_) => "Bluetooth · HIDShift".into(),
        }
    }
}

type Reply = oneshot::Sender<Result<ManagementResponse, String>>;

struct QueuedRequest {
    command: ManagementCommand,
    fresh: bool,
    internal: bool,
    reply: Reply,
    automatic_route: Option<AutomaticRouteSwitch>,
}

/// Fails every queued request; callers hold their replies until answered.
fn reject_requests(queued: &mut VecDeque<QueuedRequest>, error: &str) {
    for QueuedRequest { reply, .. } in queued.drain(..) {
        let _ = reply.send(Err(error.into()));
    }
}

pub struct CompanionActor {
    app: tauri::AppHandle,
    notifier: DesktopNotifier,
    commands: mpsc::Receiver<ActorCommand>,
    client: ManagementClient,
    session: ClientSessionTracker,
    bluetooth: BluetoothManager,
    connection: Option<Connection>,
    notifications: Option<NotificationStream>,
    hid_events: Option<mpsc::UnboundedReceiver<NativeHidEvent>>,
    current_request: Option<QueuedRequest>,
    queued: VecDeque<QueuedRequest>,
    cache: ManagementCache,
    host_names: [Option<String>; 4],
    computer_target_links: bool,
    reconnect_deadline: Option<tokio::time::Instant>,
    reconnect_backoff: ReconnectBackoff,
    request_deadline: Option<tokio::time::Instant>,
    request_write: Option<tokio::task::JoinHandle<Result<(), String>>>,
    response_read_deadline: Option<tokio::time::Instant>,
    response_read: Option<tokio::task::JoinHandle<Result<Vec<u8>, String>>>,
    status: Option<ManagementStatus>,
    output_status: Option<ManagementOutputTargetStatus>,
    host_name_sources: [u8; 4],
    host_info_loaded: [bool; 4],
    computer_metadata: LocalComputerMetadata,
    local_ble_host: Option<HostId>,
    local_wired_present: bool,
    host_name_write_attempted: Option<HostId>,
    wired_host_link: WiredHostLinkRegistration,
    computer_metadata_registration: ComputerMetadataRegistration,
    route_policy: LocalRoutePolicy,
    auto_notification: Option<AutomaticRouteSwitch>,
    preferences: NativePreferences,
    autostart_enabled: bool,
    snapshot_revision: u64,
    management_revision: u64,
    connection_revision: u64,
    usb_probe: Option<tokio::task::JoinHandle<Result<NativeHid, String>>>,
    pending_usb: Option<NativeHid>,
    wired_probe: Option<tokio::task::JoinHandle<Result<bool, hidapi::HidError>>>,
    ble_identity_probe: Option<tokio::task::JoinHandle<Result<Option<HostId>, String>>>,
    identity_probe_due: tokio::time::Instant,
}

const USB_REQUEST_TIMEOUT: core::time::Duration = core::time::Duration::from_secs(3);
const REQUEST_TIMEOUT: core::time::Duration = core::time::Duration::from_secs(10);
const RESPONSE_READ_FALLBACK_DELAY: core::time::Duration = core::time::Duration::from_millis(250);
const RECONNECT_BACKOFF_STEPS: [core::time::Duration; 5] = [
    core::time::Duration::from_secs(2),
    core::time::Duration::from_secs(5),
    core::time::Duration::from_secs(15),
    core::time::Duration::from_secs(30),
    core::time::Duration::from_secs(60),
];

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct ReconnectBackoff {
    failures: usize,
}

impl ReconnectBackoff {
    const fn new() -> Self {
        Self { failures: 0 }
    }

    fn record_failure(&mut self) -> core::time::Duration {
        let index = self.failures.min(RECONNECT_BACKOFF_STEPS.len() - 1);
        self.failures = self.failures.saturating_add(1);
        RECONNECT_BACKOFF_STEPS[index]
    }

    fn reset(&mut self) {
        self.failures = 0;
    }
}

impl CompanionActor {
    pub fn new(app: tauri::AppHandle, commands: mpsc::Receiver<ActorCommand>) -> Self {
        let preferences = load_preferences(&app);
        let autostart_enabled = app.autolaunch().is_enabled().unwrap_or(false);
        let notifier = DesktopNotifier::new(app.clone());
        Self {
            app,
            notifier,
            commands,
            client: ManagementClient::new(0),
            session: ClientSessionTracker::default(),
            bluetooth: BluetoothManager::default(),
            connection: None,
            notifications: None,
            hid_events: None,
            current_request: None,
            queued: VecDeque::new(),
            cache: ManagementCache::default(),
            host_names: core::array::from_fn(|_| None),
            computer_target_links: false,
            reconnect_deadline: None,
            reconnect_backoff: ReconnectBackoff::new(),
            request_deadline: None,
            request_write: None,
            response_read_deadline: None,
            response_read: None,
            status: None,
            output_status: None,
            host_name_sources: [0; 4],
            host_info_loaded: [false; 4],
            computer_metadata: local_computer_metadata(),
            local_ble_host: None,
            local_wired_present: false,
            host_name_write_attempted: None,
            wired_host_link: WiredHostLinkRegistration::default(),
            computer_metadata_registration: ComputerMetadataRegistration::default(),
            route_policy: LocalRoutePolicy::default(),
            auto_notification: None,
            preferences,
            autostart_enabled,
            snapshot_revision: 0,
            management_revision: 0,
            connection_revision: 0,
            usb_probe: None,
            pending_usb: None,
            wired_probe: None,
            ble_identity_probe: None,
            identity_probe_due: tokio::time::Instant::now(),
        }
    }

    pub async fn run(mut self) {
        let mut maintenance = tokio::time::interval(core::time::Duration::from_secs(2));
        maintenance.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut reconciliation = tokio::time::interval_at(
            tokio::time::Instant::now() + core::time::Duration::from_secs(30),
            core::time::Duration::from_secs(30),
        );
        reconciliation.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            if self.current_request.is_none()
                && let Some(connection) = self.pending_usb.take()
            {
                self.promote_usb(connection).await;
            }
            tokio::select! {
                command = self.commands.recv() => match command {
                    Some(ActorCommand::Connect(reply)) => { let _ = reply.send(self.connect().await); }
                    Some(ActorCommand::Snapshot(reply)) => { let _ = reply.send(self.snapshot()); }
                    Some(ActorCommand::SetNotifications { enabled, reply }) => {
                        self.preferences.notifications_enabled = enabled;
                        self.preferences.notification_prompt_seen = true;
                        let result = save_preferences(&self.app, &self.preferences)
                            .map(|()| {
                                self.publish_snapshot();
                                self.snapshot()
                            });
                        let _ = reply.send(result);
                    }
                    Some(ActorCommand::SetAutostartState(enabled)) => {
                        self.autostart_enabled = enabled;
                        self.publish_snapshot();
                    }
                    Some(ActorCommand::SelectThisComputer) => self.select_this_computer().await,
                    Some(ActorCommand::SelectDestination(route)) => self.select_destination(route).await,
                    Some(ActorCommand::Request { command, fresh, connection_revision, reply }) => {
                        if self.connection.is_none() || self.connection_revision != connection_revision {
                            let _ = reply.send(Err("management transport changed".into()));
                            continue;
                        }
                        self.cancel_queued_automatic_selection(command);
                        self.queued.push_back(QueuedRequest { command, fresh, internal: false, reply, automatic_route: None });
                        self.start_next().await;
                    }
                    Some(ActorCommand::Shutdown) | None => break,
                },
                notification = async { self.notifications.as_mut().expect("guarded").next().await }, if self.notifications.is_some() => {
                    if let Some(notification) = notification { self.notification(notification).await; }
                    else { self.disconnect(); }
                },
                hid_event = async { self.hid_events.as_mut().expect("guarded").recv().await }, if self.hid_events.is_some() => {
                    if let Some(event) = hid_event { self.hid_event(event).await; }
                    else { self.disconnect(); }
                },
                _ = async { tokio::time::sleep_until(self.reconnect_deadline.expect("guarded")).await }, if self.reconnect_deadline.is_some() => {
                    self.reconnect_deadline = None;
                    let _ = self.connect().await;
                },
                _ = async { tokio::time::sleep_until(self.request_deadline.expect("guarded")).await }, if self.request_deadline.is_some() => {
                    if let Some(request) = self.current_request.take() {
                        let _ = request.reply.send(Err("management request timed out".into()));
                    }
                    self.disconnect();
                }
                result = async { self.request_write.as_mut().expect("guarded").await }, if self.request_write.is_some() => {
                    self.request_write = None;
                    self.finish_request_write(result).await;
                }
                _ = async { tokio::time::sleep_until(self.response_read_deadline.expect("guarded")).await }, if self.response_read_deadline.is_some() => {
                    self.start_response_read();
                }
                result = async { self.response_read.as_mut().expect("guarded").await }, if self.response_read.is_some() => {
                    self.response_read = None;
                    self.finish_response_read(result.ok()).await;
                }
                _ = reconciliation.tick(), if self.connection.is_some() && self.current_request.is_none() => {
                    self.queue_summary().await;
                }
                _ = maintenance.tick() => {
                    if let Some(Connection::Bluetooth(connection)) = self.connection.as_ref()
                        && connection.link_lost().await
                    {
                        self.disconnect();
                    }
                    self.start_maintenance_probes();
                },
                result = async { self.usb_probe.as_mut().expect("guarded").await }, if self.usb_probe.is_some() => {
                    self.usb_probe = None;
                    if let Ok(Ok(connection)) = result {
                        self.pending_usb = Some(connection);
                    }
                }
                result = async { self.wired_probe.as_mut().expect("guarded").await }, if self.wired_probe.is_some() => {
                    self.wired_probe = None;
                    if let Ok(Ok(present)) = result && self.local_wired_present != present {
                        self.local_wired_present = present;
                        self.maybe_register_wired_host_link();
                        self.maybe_sync_local_computer_metadata();
                        self.reconcile_local_route();
                        self.publish_snapshot();
                        self.start_next().await;
                    }
                }
                result = async { self.ble_identity_probe.as_mut().expect("guarded").await }, if self.ble_identity_probe.is_some() => {
                    self.ble_identity_probe = None;
                    match result {
                        Ok(Ok(Some(host))) => {
                            self.set_local_ble_host(host);
                            self.start_next().await;
                        }
                        _ => self.identity_probe_due = tokio::time::Instant::now() + core::time::Duration::from_secs(30),
                    }
                }
            }
        }
    }

    fn connected_transport(&self) -> Option<ConnectedTransport> {
        self.connection
            .as_ref()
            .map(|connection| ConnectedTransport {
                label: connection.label(),
                revision: self.connection_revision,
            })
    }

    async fn connect(&mut self) -> Result<ConnectedTransport, String> {
        if let Some(connection) = self.connected_transport() {
            return Ok(connection);
        }
        self.reconnect_deadline = None;
        let usb_result = match tokio::task::spawn_blocking(NativeHid::connect).await {
            Ok(result) => result,
            Err(error) => {
                let error = format!("USB discovery task failed: {error}");
                self.schedule_reconnect();
                return Err(error);
            }
        };
        let usb_error = match usb_result {
            Ok(mut connection) => {
                self.hid_events = connection.take_events();
                self.connection = Some(Connection::Usb(connection));
                self.connection_established();
                self.initialize_connection().await;
                self.publish_snapshot();
                return self
                    .connected_transport()
                    .ok_or_else(|| "USB management disconnected".into());
            }
            Err(error) => error,
        };
        if let Err(error) = self.connect_bluetooth().await {
            self.schedule_reconnect();
            self.publish_snapshot();
            return Err(format!("USB: {usb_error}; Bluetooth: {error}"));
        }
        self.initialize_connection().await;
        self.publish_snapshot();
        self.connected_transport()
            .ok_or_else(|| "Bluetooth management disconnected".into())
    }

    async fn connect_bluetooth(&mut self) -> Result<(), String> {
        // Let the identity read finish before starting another management
        // exchange on the same peripheral.
        if let Some(probe) = self.ble_identity_probe.take() {
            let _ = probe.await;
        }
        let (connection, notifications) = NativeBluetooth::connect(&self.bluetooth).await?;
        self.notifications = Some(notifications);
        self.connection = Some(Connection::Bluetooth(connection));
        self.connection_established();
        Ok(())
    }

    fn connection_established(&mut self) {
        self.reconnect_deadline = None;
    }

    fn schedule_reconnect(&mut self) {
        if self.reconnect_deadline.is_none() {
            self.reconnect_deadline =
                Some(tokio::time::Instant::now() + self.reconnect_backoff.record_failure());
        }
    }

    async fn initialize_connection(&mut self) {
        self.connection_revision = self.connection_revision.wrapping_add(1);
        self.wired_host_link.reset();
        self.computer_metadata_registration.reset();
        self.computer_target_links = false;
        self.cache = ManagementCache::default();
        self.status = None;
        self.output_status = None;
        self.auto_notification = None;
        self.host_names = Default::default();
        self.host_name_sources = [0; 4];
        self.host_info_loaded = [false; 4];
        self.host_name_write_attempted = None;
        self.push_internal(ManagementCommand::GetClientSession);
        self.push_internal(ManagementCommand::GetSchema);
        self.queue_summary().await;
    }

    fn usb_connected(&self) -> bool {
        matches!(self.connection, Some(Connection::Usb(_)))
    }

    fn snapshot(&self) -> CompanionSnapshot {
        let (connection_kind, connection_label) = match self.connection.as_ref() {
            Some(Connection::Usb(connection)) => {
                (NativeConnectionKind::Usb, connection.label().to_owned())
            }
            Some(Connection::Bluetooth(_)) => (
                NativeConnectionKind::Bluetooth,
                "Bluetooth · HIDShift".into(),
            ),
            None => (NativeConnectionKind::Searching, String::new()),
        };
        CompanionSnapshot {
            revision: self.snapshot_revision,
            management_revision: self.management_revision,
            connection_revision: self.connection_revision,
            status: self
                .status
                .map(|value| snapshot_response(ManagementResponsePayload::Status(value))),
            output_status: self.output_status.map(|value| {
                snapshot_response(ManagementResponsePayload::OutputTargetStatus(value))
            }),
            host_names: self.host_names.clone(),
            connection_kind,
            connection_label,
            computer: (&self.local_computer()).into(),
            notifications_enabled: self.preferences.notifications_enabled,
            notification_prompt_seen: self.preferences.notification_prompt_seen,
            autostart_enabled: self.autostart_enabled,
        }
    }

    fn publish_snapshot(&mut self) {
        self.snapshot_revision = self.snapshot_revision.wrapping_add(1);
        let snapshot = self.snapshot();
        let _ = self.app.emit("hidshift://companion-state", &snapshot);
        crate::native_tray::update(
            &self.app,
            crate::native_tray::TraySnapshot {
                connection_label: self.connection.as_ref().map(Connection::label).as_deref(),
                connection_revision: self.connection_revision,
                status: self.status,
                output: self.output_status,
                host_names: &self.host_names,
                computer: &self.local_computer(),
            },
        );
    }

    fn local_wired(&self) -> bool {
        self.output_status
            .is_some_and(|status| standard_wired_ready(status, self.local_wired_present))
    }

    fn local_computer_identity(&self) -> LocalComputerIdentity {
        LocalComputerIdentity {
            ble_host: self.local_ble_host,
            wired: self.local_wired(),
        }
    }

    fn local_computer(&self) -> LocalComputer {
        LocalComputer {
            metadata: self.computer_metadata.clone(),
            identity: self.local_computer_identity(),
        }
    }

    fn start_maintenance_probes(&mut self) {
        if matches!(self.connection, Some(Connection::Bluetooth(_)))
            && self.usb_probe.is_none()
            && self.pending_usb.is_none()
        {
            self.usb_probe = Some(tokio::task::spawn_blocking(NativeHid::connect));
        }
        if self.wired_probe.is_none() {
            self.wired_probe = Some(tokio::task::spawn_blocking(standard_wired_present));
        }
        if self.usb_connected()
            && self.local_ble_host.is_none()
            && self.ble_identity_probe.is_none()
            && tokio::time::Instant::now() >= self.identity_probe_due
        {
            self.identity_probe_due =
                tokio::time::Instant::now() + core::time::Duration::from_secs(30);
            self.ble_identity_probe = Some(tokio::spawn(NativeBluetooth::probe_local_host(
                self.bluetooth.clone(),
            )));
        }
    }

    async fn promote_usb(&mut self, mut connection: NativeHid) {
        if self.usb_connected() {
            return;
        }
        reject_requests(&mut self.queued, "management transport changed");
        self.hid_events = connection.take_events();
        self.connection = Some(Connection::Usb(connection));
        self.notifications = None;
        self.session.disconnected();
        self.connection_established();
        self.initialize_connection().await;
        self.publish_snapshot();
    }

    fn set_local_ble_host(&mut self, host: HostId) {
        if self.local_ble_host == Some(host) {
            return;
        }
        self.local_ble_host = Some(host);
        self.host_name_write_attempted = None;
        self.maybe_write_local_host_name();
        self.maybe_register_wired_host_link();
        self.maybe_sync_local_computer_metadata();
        self.reconcile_local_route();
        self.publish_snapshot();
    }

    fn observe_local_host_registration(&mut self, status: ManagementStatus) {
        let previous = self.local_ble_host;
        self.local_ble_host = retain_registered_local_host(status, self.local_ble_host);
        let Some(forgotten) = previous.filter(|_| self.local_ble_host.is_none()) else {
            return;
        };
        self.host_name_write_attempted = None;
        self.wired_host_link.reset();
        self.computer_metadata_registration.reset();
        if let Some(index) = host_index(forgotten) {
            self.host_names[index] = None;
            self.host_name_sources[index] = 0;
            self.host_info_loaded[index] = false;
        }
        self.identity_probe_due = tokio::time::Instant::now();
    }

    fn cancel_queued_automatic_selection(&mut self, command: ManagementCommand) {
        if matches!(command, ManagementCommand::SelectOutputTarget(_)) {
            self.queued
                .retain(|request| request.automatic_route.is_none());
            self.auto_notification = None;
        }
    }

    fn observe_successful_selection(&mut self, command: ManagementCommand) {
        let ManagementCommand::SelectOutputTarget(target) = command else {
            return;
        };
        let belongs_here =
            target_belongs_to_local_computer(target, Some(self.local_computer_identity()));
        if belongs_here {
            self.route_policy.select_this_computer();
        } else {
            self.route_policy.select_other();
        }
    }

    async fn select_this_computer(&mut self) {
        let route = if self.local_wired() {
            Some(DestinationRoute::Wired)
        } else {
            self.local_ble_host.map(DestinationRoute::Ble)
        };
        let Some(route) = route else { return };
        self.queue_internal(select_destination_command(route)).await;
    }

    async fn select_destination(&mut self, route: DestinationRoute) {
        self.queue_internal(select_destination_command(route)).await;
    }

    fn maybe_write_local_host_name(&mut self) {
        let Some(host) = self.local_ble_host else {
            return;
        };
        let Some(index) = host_index(host) else {
            return;
        };
        if !self.host_info_loaded[index]
            || self.host_name_sources[index] == 2
            || self.host_name_write_attempted == Some(host)
        {
            return;
        }
        self.host_name_write_attempted = Some(host);
        if let Some(name) = firmware_host_name(&self.computer_metadata.name) {
            self.push_internal(ManagementCommand::SetHostName {
                host_id: host,
                name,
            });
        }
    }

    fn maybe_register_wired_host_link(&mut self) {
        let Some(host) = self.wired_host_link.next(
            self.computer_target_links,
            self.local_wired_present,
            self.local_ble_host,
        ) else {
            return;
        };
        self.push_internal(ManagementCommand::SetWiredHostLink {
            ble_host: Some(host),
        });
    }

    fn maybe_sync_local_computer_metadata(&mut self) {
        if !self.cache.settings_schema_matches() {
            return;
        }
        let computer = self.local_computer();
        for target in self
            .computer_metadata_registration
            .pending_platform_targets(&computer)
            .into_iter()
            .flatten()
        {
            self.push_internal(ManagementCommand::SetSetting {
                id: SettingId::DestinationPlatform,
                target: SettingTarget::Destination(target),
                value: computer.metadata.platform as i32,
            });
        }
    }

    fn reconcile_local_route(&mut self) {
        let reading_output = self
            .current_request
            .as_ref()
            .is_some_and(|request| request.command == ManagementCommand::GetOutputTargetStatus);
        if reading_output
            || self
                .current_request
                .iter()
                .chain(&self.queued)
                .any(|request| matches!(request.command, ManagementCommand::SelectOutputTarget(_)))
        {
            return;
        }
        let Some(output) = self.output_status else {
            return;
        };
        let output = self
            .status
            .map_or(output, |status| exclude_paused_ble_routes(output, status));
        let local = LocalComputerIdentity {
            ble_host: self.local_ble_host,
            wired: self.local_wired_present,
        };
        let Some(switch) = self.route_policy.reconcile(output, local) else {
            return;
        };
        let command = select_destination_command(switch.route);
        self.push_internal_request(command, Some(switch));
    }

    fn notify_target_change(
        &self,
        change: Option<ActiveTargetChange>,
        automatic: Option<AutomaticRouteSwitch>,
    ) {
        if let Some(body) = target_change_notification_body(
            change,
            self.local_computer_identity(),
            automatic,
            &self.computer_metadata.name,
            |host| self.host_label(host),
        ) {
            self.show_notification(body);
        }
    }

    fn show_notification(&self, body: String) {
        if !self.preferences.notifications_enabled {
            return;
        }
        self.notifier.show(body.clone());
        let _ = self.app.emit("hidshift://target-changed", body);
    }

    fn host_label(&self, host: HostId) -> String {
        host_index(host)
            .and_then(|index| self.host_names[index].clone())
            .unwrap_or_else(|| format!("スロット {}", host.0))
    }

    fn disconnect(&mut self) {
        let was_connected = self.connection.is_some();
        self.connection = None;
        self.notifications = None;
        self.hid_events = None;
        self.session.disconnected();
        self.client.cancel();
        self.request_deadline = None;
        self.cancel_exchange_io();
        if let Some(request) = self.current_request.take() {
            let _ = request.reply.send(Err("disconnected".into()));
        }
        reject_requests(&mut self.queued, "disconnected");
        if was_connected {
            self.schedule_reconnect();
        }
        self.cache = ManagementCache::default();
        self.status = None;
        self.output_status = None;
        self.host_names = Default::default();
        self.auto_notification = None;
        self.wired_host_link.reset();
        self.computer_metadata_registration.reset();
        self.publish_snapshot();
    }
}

fn snapshot_response(
    payload: ManagementResponsePayload,
) -> [u8; hidshift::MANAGEMENT_RESPONSE_LEN] {
    ManagementResponse {
        request_id: 0,
        result: ManagementResult::Ok,
        payload,
    }
    .encode()
}

fn target_change_notification_body(
    change: Option<ActiveTargetChange>,
    local: LocalComputerIdentity,
    automatic: Option<AutomaticRouteSwitch>,
    computer_name: &str,
    host_label: impl FnOnce(HostId) -> String,
) -> Option<String> {
    if automatic.is_some_and(|switch| switch.notify_fallback) {
        return Some("有線接続が切れたため、このPCへBluetoothで切り替えました".into());
    }
    let change = change?;
    let current_is_local =
        automatic.is_some() || target_belongs_to_local_computer(change.current, Some(local));
    let destination = if current_is_local {
        if target_belongs_to_local_computer(change.previous, Some(local)) {
            return None;
        }
        if computer_name.is_empty() {
            "このPC".to_owned()
        } else {
            format!("このPC · {computer_name}")
        }
    } else {
        match change.current {
            ManagementOutputTarget::Ble(host) => host_label(host),
            ManagementOutputTarget::Wired => "有線USB".to_owned(),
        }
    };
    Some(format!("入力先を「{destination}」へ切り替えました"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejecting_pending_requests_answers_every_queued_reply() {
        // Internal commands queued while disconnected used to stay behind
        // after the first one was rejected, which blocked USB reconnection
        // and left later UI requests waiting forever.
        let mut queued = VecDeque::new();
        let mut receivers = Vec::new();
        for command in [ManagementCommand::GetStatus, ManagementCommand::GetSchema] {
            let (reply, receiver) = oneshot::channel();
            queued.push_back(QueuedRequest {
                command,
                fresh: false,
                internal: false,
                reply,
                automatic_route: None,
            });
            receivers.push(receiver);
        }

        reject_requests(&mut queued, "disconnected");

        assert!(queued.is_empty());
        for mut receiver in receivers {
            assert_eq!(receiver.try_recv().unwrap(), Err("disconnected".into()));
        }
    }

    #[test]
    fn switching_between_local_transports_does_not_notify() {
        let local = LocalComputerIdentity {
            ble_host: Some(HostId(1)),
            wired: true,
        };
        let wired = ManagementOutputTarget::Wired;
        let bluetooth = ManagementOutputTarget::Ble(HostId(1));
        for (previous, current) in [(wired, bluetooth), (bluetooth, wired)] {
            assert_eq!(
                target_change_notification_body(
                    Some(ActiveTargetChange { previous, current }),
                    local,
                    None,
                    "example-desktop",
                    |_| unreachable!(),
                ),
                None
            );
        }
    }

    #[test]
    fn switching_from_another_computer_to_the_local_computer_notifies() {
        let local = LocalComputerIdentity {
            ble_host: Some(HostId(1)),
            wired: true,
        };
        assert_eq!(
            target_change_notification_body(
                Some(ActiveTargetChange {
                    previous: ManagementOutputTarget::Ble(HostId(2)),
                    current: ManagementOutputTarget::Wired,
                }),
                local,
                None,
                "example-desktop",
                |_| unreachable!(),
            ),
            Some("入力先を「このPC · example-desktop」へ切り替えました".into())
        );
    }

    #[test]
    fn automatic_bluetooth_fallback_can_notify_after_management_reconnect() {
        let local = LocalComputerIdentity {
            ble_host: Some(HostId(1)),
            wired: false,
        };
        assert_eq!(
            target_change_notification_body(
                None,
                local,
                Some(AutomaticRouteSwitch {
                    route: DestinationRoute::Ble(HostId(1)),
                    notify_fallback: true,
                }),
                "example-desktop",
                |_| unreachable!(),
            ),
            Some("有線接続が切れたため、このPCへBluetoothで切り替えました".into())
        );
    }

    #[test]
    fn remote_wired_route_is_not_mislabeled_as_this_computer() {
        assert_eq!(
            target_change_notification_body(
                Some(ActiveTargetChange {
                    previous: ManagementOutputTarget::Ble(HostId(2)),
                    current: ManagementOutputTarget::Wired,
                }),
                LocalComputerIdentity {
                    ble_host: Some(HostId(2)),
                    wired: false,
                },
                None,
                "remote-pc",
                |_| unreachable!(),
            ),
            Some("入力先を「有線USB」へ切り替えました".into())
        );
    }

    #[test]
    fn reconnect_backoff_escalates_caps_and_resets_after_progress() {
        let mut backoff = ReconnectBackoff::new();

        assert_eq!(backoff.record_failure(), core::time::Duration::from_secs(2));
        assert_eq!(backoff.record_failure(), core::time::Duration::from_secs(5));
        assert_eq!(
            backoff.record_failure(),
            core::time::Duration::from_secs(15)
        );
        assert_eq!(
            backoff.record_failure(),
            core::time::Duration::from_secs(30)
        );
        assert_eq!(
            backoff.record_failure(),
            core::time::Duration::from_secs(60)
        );
        assert_eq!(
            backoff.record_failure(),
            core::time::Duration::from_secs(60)
        );

        backoff.reset();

        assert_eq!(backoff.record_failure(), core::time::Duration::from_secs(2));
    }
}
