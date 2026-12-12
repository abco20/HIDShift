use std::rc::Rc;

use hidshift::{
    ids::HostId,
    management::{
        ManagementCommand, ManagementDiagnostics, ManagementHistoryEvent, ManagementHostTiming,
        ManagementMirrorCandidate, ManagementOutputTargetStatus, ManagementResponse,
        ManagementResponsePayload, ManagementResult, ManagementSchema, ManagementStatus,
    },
    settings::{SettingId, SettingTarget},
};
use hidshift_client::{ManagementCache, ManagementEventTracker, UsbInputIdentity};
use leptos::prelude::*;
use send_wrapper::SendWrapper;
use wasm_bindgen_futures::spawn_local;

use crate::browser_client::{BrowserClient, BrowserClientError};
use crate::transport::{BrowserTransport, NativeCompanionSnapshot};

mod customization;
pub(crate) use customization::{Category, Customization};
mod refresh;
mod settings;

use refresh::RefreshMode;
pub(crate) use settings::SettingEdit;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SectionState {
    Loading,
    Loaded,
    Failed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Page {
    Home,
    Destinations,
    Inputs,
    Customize,
    Settings,
    Support,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Locale {
    Ja,
    En,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Theme {
    System,
    Light,
    Dark,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct UsbDeviceView {
    pub index: u8,
    pub flags: u8,
    pub identity: UsbInputIdentity,
    pub name: String,
}

impl UsbDeviceView {
    pub fn display_name(&self) -> String {
        if self.name.is_empty() {
            format!("USB {}", self.index + 1)
        } else {
            self.name.clone()
        }
    }
}

#[derive(Clone)]
pub(crate) struct AppState {
    client: SendWrapper<Rc<BrowserClient>>,
    pub page: RwSignal<Page>,
    pub locale: RwSignal<Locale>,
    pub theme: RwSignal<Theme>,
    pub status: RwSignal<Option<ManagementStatus>>,
    pub summary_failed: RwSignal<bool>,
    schema_failed: RwSignal<bool>,
    pub names: RwSignal<[String; hidshift::ids::HOST_SLOT_COUNT]>,
    hosts_loaded: RwSignal<[bool; hidshift::ids::HOST_SLOT_COUNT]>,
    pub timings: RwSignal<[Option<ManagementHostTiming>; hidshift::ids::HOST_SLOT_COUNT]>,
    pub usb_devices: RwSignal<Vec<UsbDeviceView>>,
    pub diagnostics: RwSignal<Option<ManagementDiagnostics>>,
    pub history: RwSignal<Vec<ManagementHistoryEvent>>,
    cache: RwSignal<ManagementCache>,
    setting_edits: RwSignal<Vec<(u64, SettingEdit)>>,
    setting_jobs: RwSignal<Vec<(u64, SettingTarget)>>,
    setting_job_id: RwSignal<u64>,
    setting_errors: RwSignal<Vec<SettingTarget>>,
    pub customization: RwSignal<Customization>,
    pub usb_state: RwSignal<SectionState>,
    pub mirror_state: RwSignal<SectionState>,
    pub support_state: RwSignal<SectionState>,
    usb_stale: RwSignal<bool>,
    mirror_stale: RwSignal<bool>,
    refreshing: RwSignal<bool>,
    pending_refresh: RwSignal<Option<RefreshMode>>,
    pub output_status: RwSignal<Option<ManagementOutputTargetStatus>>,
    pub mirror_candidates: RwSignal<Vec<ManagementMirrorCandidate>>,
    pub connection: RwSignal<String>,
    pub last_output: RwSignal<Option<String>>,
    pub connected: RwSignal<bool>,
    pub busy: RwSignal<bool>,
    pub message: RwSignal<String>,
    pub is_error: RwSignal<bool>,
    undo: RwSignal<Option<Vec<SettingEdit>>>,
    events: RwSignal<ManagementEventTracker>,
    pub native: RwSignal<Option<NativeCompanionSnapshot>>,
}

impl AppState {
    pub fn new() -> Self {
        Self::with_preferences(initial_locale(), initial_theme())
    }

    fn with_preferences(locale: Locale, theme: Theme) -> Self {
        Self {
            client: SendWrapper::new(BrowserClient::new()),
            page: RwSignal::new(Page::Home),
            locale: RwSignal::new(locale),
            theme: RwSignal::new(theme),
            status: RwSignal::new(None),
            summary_failed: RwSignal::new(false),
            schema_failed: RwSignal::new(false),
            names: RwSignal::new(core::array::from_fn(|_| String::new())),
            hosts_loaded: RwSignal::new([false; hidshift::ids::HOST_SLOT_COUNT]),
            timings: RwSignal::new([None; hidshift::ids::HOST_SLOT_COUNT]),
            usb_devices: RwSignal::new(Vec::new()),
            diagnostics: RwSignal::new(None),
            history: RwSignal::new(Vec::new()),
            cache: RwSignal::new(ManagementCache::default()),
            setting_edits: RwSignal::new(Vec::new()),
            setting_jobs: RwSignal::new(Vec::new()),
            setting_job_id: RwSignal::new(0),
            setting_errors: RwSignal::new(Vec::new()),
            customization: RwSignal::new(Customization::default()),
            usb_state: RwSignal::new(SectionState::Loading),
            mirror_state: RwSignal::new(SectionState::Loading),
            support_state: RwSignal::new(SectionState::Loading),
            usb_stale: RwSignal::new(true),
            mirror_stale: RwSignal::new(true),
            refreshing: RwSignal::new(false),
            pending_refresh: RwSignal::new(None),
            output_status: RwSignal::new(None),
            mirror_candidates: RwSignal::new(Vec::new()),
            connection: RwSignal::new(String::new()),
            last_output: RwSignal::new(None),
            connected: RwSignal::new(false),
            busy: RwSignal::new(false),
            message: RwSignal::new(String::new()),
            is_error: RwSignal::new(false),
            undo: RwSignal::new(None),
            events: RwSignal::new(ManagementEventTracker::default()),
            native: RwSignal::new(None),
        }
    }

    pub fn schema(&self) -> Option<ManagementSchema> {
        self.cache.with(ManagementCache::schema)
    }

    pub fn navigate(&self, page: Page) {
        if self.page.get_untracked() == page {
            return;
        }
        self.page.set(page);
        if let Some(window) = web_sys::window() {
            window.scroll_to_with_x_and_y(0., 0.);
        }
        self.queue_refresh(RefreshMode::Cached);
        self.load_visible_settings(false);
    }

    pub fn refresh(&self) {
        self.queue_refresh(RefreshMode::Manual);
    }

    pub fn send(&self, command: ManagementCommand) {
        if !self.connected.get_untracked() || self.busy.get_untracked() {
            return;
        }
        self.busy.set(true);
        let state = self.clone();
        let connection = self.client.connection_id();
        spawn_local(async move {
            let result = async {
                let response = state.client.request(connection, command, false).await?;
                if response.result == ManagementResult::HostAlreadyBonded
                    && let ManagementResponsePayload::Status(status) = response.payload
                {
                    state.update_status(status);
                }
                ensure_ok(response)?;
                match response.payload {
                    ManagementResponsePayload::Status(status) => state.update_status(status),
                    ManagementResponsePayload::OutputTargetStatus(status) => {
                        state.update_output(status)
                    }
                    ManagementResponsePayload::HostInfo(info) => state.update_host_info(info),
                    _ => {}
                }
                match command {
                    ManagementCommand::ForgetHost(host) => {
                        state.clear_target(SettingTarget::Destination(
                            hidshift::output_target::OutputTarget::Ble(host),
                        ));
                    }
                    ManagementCommand::SetMirrorTarget(_)
                    | ManagementCommand::ClearMirrorTarget => {
                        state.mirror_stale.set(true);
                        state.queue_refresh(RefreshMode::Cached);
                    }
                    _ => {}
                }
                Ok(())
            }
            .await;
            if state.client.connection_id() == connection {
                let success = match command {
                    ManagementCommand::StartPairing(_) => {
                        ("ペアリングを開始しました", "Pairing started")
                    }
                    ManagementCommand::CancelPairing => {
                        ("ペアリングを中止しました", "Pairing cancelled")
                    }
                    ManagementCommand::SelectOutputTarget(_) => {
                        ("送信先を選択しました", "Destination selected")
                    }
                    ManagementCommand::DisconnectHost(_) => {
                        ("接続先を一時停止しました", "Destination paused")
                    }
                    ManagementCommand::ConnectHost(_) => {
                        ("接続の待ち受けを再開しました", "Reconnection resumed")
                    }
                    _ => ("変更を保存しました", "Saved"),
                };
                state.finish(result, Some(success));
                state.busy.set(false);
            }
        });
    }

    fn reset_connection(&self) {
        self.last_output.set(
            self.output_status
                .get_untracked()
                .filter(|o| o.active.is_some())
                .map(|output| {
                    crate::app::current_target(
                        Some(output),
                        &self.names.get_untracked(),
                        self.native.get_untracked().as_ref(),
                        self.locale.get_untracked(),
                    )
                }),
        );
        self.client.detach();
        self.connected.set(false);
        self.connection.set(String::new());
        self.busy.set(false);
        self.status.set(None);
        self.summary_failed.set(false);
        self.schema_failed.set(false);
        self.output_status.set(None);
        self.cache.set(ManagementCache::default());
        self.names.set(Default::default());
        self.hosts_loaded
            .set([false; hidshift::ids::HOST_SLOT_COUNT]);
        self.timings.set([None; hidshift::ids::HOST_SLOT_COUNT]);
        self.usb_devices.set(Vec::new());
        self.mirror_candidates.set(Vec::new());
        self.diagnostics.set(None);
        self.history.set(Vec::new());
        self.usb_state.set(SectionState::Loading);
        self.mirror_state.set(SectionState::Loading);
        self.support_state.set(SectionState::Loading);
        self.invalidate_input_inventory();
        self.invalidate_setting_jobs();
        self.customization.set(Customization::default());
        self.events.set(ManagementEventTracker::default());
        self.pending_refresh.set(None);
        self.refreshing.set(false);
    }

    pub fn connect(&self, bluetooth: bool) {
        if self.connected.get_untracked() || self.busy.get_untracked() {
            return;
        }
        self.busy.set(true);
        self.is_error.set(false);
        self.message.set(match self.locale.get_untracked() {
            Locale::Ja => "接続しています…".into(),
            Locale::En => "Connecting…".into(),
        });
        let state = self.clone();
        let bytes_client = self.client.clone();
        let disconnect_state = self.clone();
        let connection_id = self.client.connection_id();
        spawn_local(async move {
            let on_bytes = Rc::new(move |bytes: &[u8]| {
                if bytes_client.connection_id() == connection_id {
                    bytes_client.receive(bytes);
                }
            });
            let event_state = state.clone();
            let on_event = Rc::new(move |bytes: &[u8]| {
                if event_state.client.connection_id() == connection_id {
                    event_state.handle_management_event(bytes);
                }
            });
            let on_disconnect = Rc::new(move || {
                if disconnect_state.client.connection_id() != connection_id {
                    return;
                }
                disconnect_state.reset_connection();
                let transport = if bluetooth { "Bluetooth" } else { "USB HID" };
                disconnect_state
                    .message
                    .set(match disconnect_state.locale.get_untracked() {
                        Locale::Ja => {
                            format!("本体との{transport}接続が切れました。再接続してください。")
                        }
                        Locale::En => format!(
                            "Lost the {transport} management connection. Reconnect to HIDShift."
                        ),
                    });
                disconnect_state.is_error.set(true);
            });
            let transport = if bluetooth {
                BrowserTransport::connect_bluetooth(on_bytes, on_disconnect, on_event).await
            } else {
                BrowserTransport::connect_hid(on_bytes, on_disconnect, on_event).await
            };
            if state.client.connection_id() != connection_id {
                return;
            }
            match transport {
                Ok(transport) => {
                    state.connection.set(transport.label());
                    state.client.attach(transport);
                    state.last_output.set(None);
                    state.connected.set(true);
                    state.busy.set(false);
                    state.message.set(String::new());
                    state.queue_refresh(RefreshMode::Cached);
                }
                Err(error) => {
                    state.busy.set(false);
                    state.finish(Err(BrowserClientError::Transport(error)), None);
                }
            }
        });
    }

    pub fn start_native(&self) {
        let listener_state = self.clone();
        let snapshot_state = self.clone();
        spawn_local(async move {
            let callback_state = listener_state.clone();
            let callback = Rc::new(move |snapshot| {
                callback_state.apply_native_snapshot(snapshot);
            });
            if let Err(error) = crate::transport::listen_native_snapshots(callback).await {
                listener_state.message.set(error);
                listener_state.is_error.set(true);
            }
            match crate::transport::native_snapshot().await {
                Ok(snapshot) => snapshot_state.apply_native_snapshot(snapshot),
                Err(error) => {
                    snapshot_state.message.set(error);
                    snapshot_state.is_error.set(true);
                }
            }
        });
    }

    pub fn set_native_notifications(&self, enabled: bool) {
        let state = self.clone();
        spawn_local(async move {
            match crate::transport::set_native_notifications(enabled).await {
                Ok(snapshot) => state.apply_native_snapshot(snapshot),
                Err(error) => {
                    state.message.set(error);
                    state.is_error.set(true);
                }
            }
        });
    }

    pub fn set_native_autostart(&self, enabled: bool) {
        let state = self.clone();
        spawn_local(async move {
            match crate::transport::set_native_autostart(enabled).await {
                Ok(()) => state.native.update(|snapshot| {
                    if let Some(snapshot) = snapshot {
                        snapshot.autostart_enabled = enabled;
                    }
                }),
                Err(error) => {
                    state.message.set(error);
                    state.is_error.set(true);
                }
            }
        });
    }

    fn apply_native_snapshot(&self, snapshot: NativeCompanionSnapshot) {
        let previous = self.native.get_untracked();
        if previous
            .as_ref()
            .is_some_and(|previous| previous.revision >= snapshot.revision)
        {
            return;
        }
        let transport_changed = previous
            .as_ref()
            .is_some_and(|old| old.connection_revision != snapshot.connection_revision);
        let was_connected = previous.as_ref().is_some_and(|old| old.connected);
        let connected = self.connected.get_untracked();
        if (transport_changed || !snapshot.connected) && (was_connected || connected) {
            self.reset_connection();
            self.message.set(String::new());
        }
        if snapshot.connected {
            self.connection.set(snapshot.connection_label.clone());
            if let Some(status) = snapshot.status {
                self.update_status(status);
            }
            if let Some(bonds) = snapshot.bond_state {
                self.update_bond_state(bonds);
            }
            if let Some(output) = snapshot.output_status {
                self.update_output(output);
            }
            let names = snapshot.host_names.clone().map(Option::unwrap_or_default);
            if self.names.with_untracked(|old| *old != names) {
                self.names.set(names);
            }
        }
        let inventory_changed = previous
            .as_ref()
            .is_some_and(|old| old.management_revision != snapshot.management_revision);
        if inventory_changed {
            self.invalidate_input_inventory();
        }
        let connected = snapshot.connected;
        self.native.set(Some(snapshot));
        if connected {
            if !self.connected.get_untracked() && !self.busy.get_untracked() {
                self.connect(true);
            } else {
                self.queue_refresh(if inventory_changed {
                    RefreshMode::Event
                } else {
                    RefreshMode::Cached
                });
            }
        }
    }

    fn handle_management_event(&self, bytes: &[u8]) {
        if self.connected.get_untracked()
            && self
                .events
                .try_update(|events| events.accept(bytes))
                .is_some_and(|result| result == Ok(true))
        {
            self.invalidate_input_inventory();
            self.queue_refresh(RefreshMode::Event);
        }
    }

    pub fn set_locale(&self, locale: Locale) {
        self.locale.set(locale);
        if let Some(storage) = local_storage() {
            let _ = storage.set_item(
                "hidshift-language",
                match locale {
                    Locale::Ja => "ja",
                    Locale::En => "en",
                },
            );
        }
    }

    pub fn set_theme(&self, theme: Theme) {
        self.theme.set(theme);
        let value = match theme {
            Theme::System => None,
            Theme::Light => Some("light"),
            Theme::Dark => Some("dark"),
        };
        if let Some(document) = web_sys::window().and_then(|window| window.document())
            && let Some(root) = document.document_element()
        {
            match value {
                Some(value) => {
                    let _ = root.set_attribute("data-theme", value);
                }
                None => {
                    let _ = root.remove_attribute("data-theme");
                }
            }
        }
        if let Some(storage) = local_storage() {
            match value {
                Some(value) => {
                    let _ = storage.set_item("hidshift-theme", value);
                }
                None => {
                    let _ = storage.remove_item("hidshift-theme");
                }
            }
        }
    }

    fn finish(&self, result: Result<(), BrowserClientError>, success: Option<(&str, &str)>) {
        match result {
            Ok(()) => {
                self.is_error.set(false);
                if let Some((ja, en)) = success {
                    self.message.set(match self.locale.get_untracked() {
                        Locale::Ja => ja.into(),
                        Locale::En => en.into(),
                    });
                } else {
                    self.message.set(String::new());
                }
            }
            Err(error) => {
                self.is_error.set(true);
                self.message
                    .set(client_error_message(error, self.locale.get_untracked()));
            }
        }
    }
}

pub(crate) fn ensure_ok(response: ManagementResponse) -> Result<(), BrowserClientError> {
    if response.result == ManagementResult::Ok {
        Ok(())
    } else {
        Err(BrowserClientError::Rejected(response.result))
    }
}

fn initial_locale() -> Locale {
    if let Some(storage) = local_storage()
        && let Ok(Some(value)) = storage.get_item("hidshift-language")
    {
        return if value == "en" {
            Locale::En
        } else {
            Locale::Ja
        };
    }
    let language = web_sys::window()
        .and_then(|window| window.navigator().language())
        .unwrap_or_default();
    if language.starts_with("ja") {
        Locale::Ja
    } else {
        Locale::En
    }
}

fn initial_theme() -> Theme {
    let value = local_storage()
        .and_then(|storage| storage.get_item("hidshift-theme").ok().flatten())
        .unwrap_or_default();
    match value.as_str() {
        "light" => Theme::Light,
        "dark" => Theme::Dark,
        _ => Theme::System,
    }
}

fn local_storage() -> Option<web_sys::Storage> {
    web_sys::window()?.local_storage().ok().flatten()
}

fn client_error_message(error: BrowserClientError, locale: Locale) -> String {
    use crate::app::text;
    match error {
        BrowserClientError::Busy => text(
            locale,
            "処理が完了してからもう一度お試しください。",
            "Wait for the current request to finish and try again.",
        )
        .into(),
        BrowserClientError::Disconnected => text(
            locale,
            "本体に再接続してください。",
            "Reconnect to HIDShift.",
        )
        .into(),
        BrowserClientError::Transport(error) => error,
        BrowserClientError::Protocol(error) => format!(
            "{} ({error})",
            text(
                locale,
                "応答を読み取れません。更新してください。",
                "Invalid response. Refresh to retry."
            )
        ),
        BrowserClientError::Rejected(ManagementResult::HostAlreadyBonded) => match locale {
            Locale::Ja => {
                "この接続先はすでに登録されています。接続先一覧を確認してください。".into()
            }
            Locale::En => "This destination is already paired. Check the destination list.".into(),
        },
        BrowserClientError::Rejected(result) => format!(
            "{} ({result:?})",
            text(
                locale,
                "変更できません。設定や接続状態を確認してください。",
                "Check the settings and connection, then retry."
            )
        ),
        BrowserClientError::Timeout => text(
            locale,
            "本体が応答しません。電源を確認して更新してください。",
            "No response. Check power and refresh.",
        )
        .into(),
    }
}
