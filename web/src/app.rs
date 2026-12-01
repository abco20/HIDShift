use std::rc::Rc;

use hidshift::{
    HostId, ManagementCommand, ManagementOutputTarget, ManagementOutputTargetStatus,
    ManagementStatus,
};
use hidshift_manager_ui::LocalComputer;
use leptos::prelude::*;
use send_wrapper::SendWrapper;

use crate::pages::{
    destinations::destinations_page, home::home_page, inputs::inputs_page, settings::settings_page,
    support::support_page,
};
use crate::state::{AppState, Locale, Page, SectionState};

pub(crate) type CommandSender = SendWrapper<Rc<dyn Fn(ManagementCommand)>>;

#[component]
pub fn App() -> impl IntoView {
    let state = AppState::new();
    state.set_theme(state.theme.get_untracked());
    let command_state = state.clone();
    let send: CommandSender = SendWrapper::new(Rc::new(move |command| {
        command_state.send(command);
    }));
    let connect_ble_state = state.clone();
    let connect_ble: SendWrapper<Rc<dyn Fn()>> =
        SendWrapper::new(Rc::new(move || connect_ble_state.connect(true)));
    let connect_hid_state = state.clone();
    let connect_hid: SendWrapper<Rc<dyn Fn()>> =
        SendWrapper::new(Rc::new(move || connect_hid_state.connect(false)));
    let notice_message = state.message;
    let notice_error = state.is_error;
    let notice_undo = state.clone();
    let notice_locale = state.locale;
    let undo_state = state.clone();
    let connect_connected = state.connected;
    let connect_busy = state.busy;
    let connect_locale = state.locale;
    let page_state = state.clone();
    let page_send = send.clone();
    let onboarding_native = state.native;
    let onboarding_decline = state.clone();
    let onboarding_enable = state.clone();
    if crate::transport::is_tauri() {
        state.start_native();
    }

    view! {
        <div class="app-shell">
            {move || onboarding_native.get().is_some_and(|snapshot| !snapshot.notification_prompt_seen).then(|| view! {
                <div class="notice" role="dialog" aria-label="Companion setup">
                    <span>"入力先の切替をOS通知で受け取りますか？"</span>
                    <span>
                        <button class="quiet compact" on:click={
                            let state = onboarding_decline.clone();
                            move |_| state.set_native_notifications(false)
                        }>"後で"</button>
                        <button class="compact" on:click={
                            let state = onboarding_enable.clone();
                            move |_| state.set_native_notifications(true)
                        }>"有効にする"</button>
                    </span>
                </div>
            })}
            <aside class="sidebar">
                <div class="brand">
                    <span class="brand-mark" aria-hidden="true">"H"</span>
                    <span><strong>"HIDShift"</strong><small>{move || text(state.locale.get(), "デバイス設定", "Device settings")}</small></span>
                </div>
                <nav class="nav-list" aria-label="Primary">
                    <NavButton state=state.clone() page=Page::Home label_ja="ホーム" label_en="Home" icon="home"/>
                    <NavButton state=state.clone() page=Page::Destinations label_ja="接続先" label_en="Destinations" icon="screen"/>
                    <NavButton state=state.clone() page=Page::Inputs label_ja="入力機器" label_en="Inputs" icon="keyboard"/>
                    <NavButton state=state.clone() page=Page::Settings label_ja="設定" label_en="Settings" icon="settings"/>
                </nav>
                <nav class="nav-support">
                    <NavButton state=state.clone() page=Page::Support label_ja="サポート" label_en="Support" icon="support"/>
                </nav>
            </aside>

            <div class="workspace">
                <header class="topbar">
                    <div class="connection-state">
                        <span class:online=move || state.connected.get() class="status-dot"></span>
                        <span>
                            <strong>{move || if state.connected.get() {
                                let label = state.connection.get();
                                if label.is_empty() { "HIDShift".into() } else { label }
                            } else if crate::transport::is_tauri() {
                                text(state.locale.get(), "HIDShiftを検索中", "Searching for HIDShift").into()
                            } else {
                                text(state.locale.get(), "未接続", "Not connected").into()
                            }}</strong>
                            <small>{move || current_target(state.status.get(), state.output_status.get(), &state.names.get(), state.native.get().as_ref(), state.locale.get())}</small>
                        </span>
                    </div>
                    <div class="top-actions">
                        <button class="quiet compact" on:click={
                            let state = state.clone();
                            move |_| state.navigate(Page::Support)
                        }>{move || text(state.locale.get(), "ヘルプ", "Help")}</button>
                        <button class="secondary icon-button" aria-label="Refresh" disabled=move || !state.connected.get() on:click={
                            let state = state.clone();
                            move |_| state.refresh()
                        }><RefreshIcon/></button>
                    </div>
                </header>

                <main class="content">
                    {move || {
                        let undo_state = undo_state.clone();
                        let notice_undo = notice_undo.clone();
                        (!notice_message.get().is_empty()).then(|| view! {
                        <div class:error=move || notice_error.get() class="notice" role="status">
                            <span>{move || notice_message.get()}</span>
                            <span>
                                {move || notice_undo.can_undo().then(|| view! {
                                    <button class="quiet compact" on:click={
                                        let state = undo_state.clone();
                                        move |_| state.undo()
                                    }>{move || text(notice_locale.get(), "元に戻す", "Undo")}</button>
                                })}
                                <button class="quiet compact" aria-label="Dismiss" on:click={
                                    move |_| notice_message.set(String::new())
                                }>"×"</button>
                            </span>
                        </div>
                        })
                    }}

                    {move || (!connect_connected.get() && !crate::transport::is_tauri()).then(|| view! {
                        <section class="connect-panel">
                            <h2>{move || text(connect_locale.get(), "HIDShiftへ接続", "Connect to HIDShift")}</h2>
                            <p>{move || text(connect_locale.get(), "BluetoothまたはUSB HIDで接続できます。接続後は必要なページのデータだけを取得します。", "Connect over Bluetooth or USB HID. Only the current page is loaded after connecting.")}</p>
                            <div class="connect-actions">
                                <button disabled=move || connect_busy.get() on:click={
                                    let action = connect_ble.clone();
                                    move |_| action()
                                }>{move || text(connect_locale.get(), "Bluetoothで接続", "Connect with Bluetooth")}</button>
                                <button class="secondary" disabled=move || connect_busy.get() on:click={
                                    let action = connect_hid.clone();
                                    move |_| action()
                                }>{move || text(connect_locale.get(), "USB HIDで接続", "Connect with USB HID")}</button>
                            </div>
                        </section>
                    })}

                    {move || match page_state.page.get() {
                        Page::Home => home_page(page_state.clone(), page_send.clone()).into_any(),
                        Page::Destinations => destinations_page(page_state.clone(), page_send.clone()).into_any(),
                        Page::Inputs => inputs_page(page_state.clone(), page_send.clone()).into_any(),
                        Page::Settings => settings_page(page_state.clone()).into_any(),
                        Page::Support => support_page(page_state.clone()).into_any(),
                    }}
                </main>
            </div>

            <nav class="mobile-nav" aria-label="Primary">
                <NavButton state=state.clone() page=Page::Home label_ja="ホーム" label_en="Home" icon="home"/>
                <NavButton state=state.clone() page=Page::Destinations label_ja="接続先" label_en="Destinations" icon="screen"/>
                <NavButton state=state.clone() page=Page::Inputs label_ja="入力" label_en="Inputs" icon="keyboard"/>
                <NavButton state=state.clone() page=Page::Settings label_ja="設定" label_en="Settings" icon="settings"/>
            </nav>
        </div>
    }
}

#[component]
fn NavButton(
    state: AppState,
    page: Page,
    label_ja: &'static str,
    label_en: &'static str,
    icon: &'static str,
) -> impl IntoView {
    let nav_state = state.clone();
    view! {
        <button class:active=move || state.page.get() == page class="nav-button" on:click=move |_| nav_state.navigate(page)>
            <NavIcon name=icon/>
            <span>{move || text(state.locale.get(), label_ja, label_en)}</span>
        </button>
    }
}

#[component]
fn NavIcon(name: &'static str) -> impl IntoView {
    let path = match name {
        "home" => "M3 10.5 12 3l9 7.5M5 9.5V21h14V9.5M9 21v-7h6v7",
        "screen" => "M4 5h16v11H4zM8 20h8M12 16v4",
        "keyboard" => "M3 6h18v12H3zM6 10h.01M9 10h.01M12 10h.01M15 10h.01M18 10h.01M7 14h10",
        "settings" => {
            "M12 15.5a3.5 3.5 0 1 0 0-7 3.5 3.5 0 0 0 0 7ZM19 12l2-1-2-3-2 .2-1.5-1.1-.3-2.1H9l-.4 2.1-1.5 1.1L5 8l-2 3 2 1-2 1 2 3 2.1-.2 1.5 1.1L9 19h6l.3-2.1 1.6-1.1 2.1.2 2-3-2-1Z"
        }
        _ => {
            "M12 22a10 10 0 1 0 0-20 10 10 0 0 0 0 20ZM9.5 9a2.5 2.5 0 1 1 4.2 1.8c-1.2 1-1.7 1.4-1.7 2.7M12 17h.01"
        }
    };
    view! { <svg class="nav-icon" viewBox="0 0 24 24" aria-hidden="true"><path d=path stroke-linecap="round" stroke-linejoin="round"/></svg> }
}

#[component]
fn RefreshIcon() -> impl IntoView {
    view! { <svg class="nav-icon" viewBox="0 0 24 24" aria-hidden="true"><path d="M20 7v5h-5M4 17v-5h5M6.1 8a7 7 0 0 1 11.6-2.2L20 8M4 16l2.3 2.2A7 7 0 0 0 18 16" stroke-linecap="round" stroke-linejoin="round"/></svg> }
}

pub(crate) fn page_header(
    locale: Locale,
    title_ja: &'static str,
    title_en: &'static str,
    description_ja: &'static str,
    description_en: &'static str,
) -> impl IntoView {
    view! {
        <div class="page-header">
            <div><h1>{text(locale, title_ja, title_en)}</h1><p>{text(locale, description_ja, description_en)}</p></div>
        </div>
    }
}

pub(crate) fn section_status(
    connected: bool,
    status: SectionState,
    locale: Locale,
) -> impl IntoView {
    let label = if !connected {
        Some(text(
            locale,
            "HIDShiftへ接続してください",
            "Connect to HIDShift",
        ))
    } else {
        match status {
            SectionState::Loading => Some(text(locale, "読み込み中…", "Loading…")),
            SectionState::Failed => Some(text(
                locale,
                "読み込みに失敗しました。更新してください。",
                "Could not load. Use Refresh to retry.",
            )),
            SectionState::Loaded => None,
        }
    };
    label.map(|label| view! { <div class="empty-row" role="status">{label}</div> })
}

pub(crate) fn local_computer(state: &AppState) -> Option<LocalComputer> {
    state.native.get().map(|snapshot| snapshot.computer)
}

pub(crate) fn this_computer_title(name: &str, locale: Locale) -> String {
    if name.is_empty() {
        text(locale, "このPC", "This computer").into()
    } else {
        format!("{} · {name}", text(locale, "このPC", "This computer"))
    }
}

pub(crate) fn current_target(
    status: Option<ManagementStatus>,
    output: Option<ManagementOutputTargetStatus>,
    names: &[String; 4],
    native: Option<&crate::transport::NativeCompanionSnapshot>,
    locale: Locale,
) -> String {
    match output.and_then(|output| output.active) {
        Some(ManagementOutputTarget::Wired)
            if native.is_some_and(|value| value.computer.identity.wired) =>
        {
            this_computer_name(native.expect("guarded"), locale)
        }
        Some(ManagementOutputTarget::Wired) => text(locale, "有線USB", "Wired USB").into(),
        Some(ManagementOutputTarget::Ble(host))
            if native.and_then(|value| value.computer.identity.ble_host) == Some(host) =>
        {
            this_computer_name(native.expect("guarded"), locale)
        }
        Some(ManagementOutputTarget::Ble(host)) => host_name(host, names, locale),
        None if output.is_some() => text(locale, "準備待ち", "Waiting").into(),
        None => status
            .and_then(|status| status.active_host)
            .map(|host| {
                if native.and_then(|value| value.computer.identity.ble_host) == Some(host) {
                    this_computer_name(native.expect("guarded"), locale)
                } else {
                    host_name(host, names, locale)
                }
            })
            .unwrap_or_else(|| text(locale, "送信先なし", "No destination").into()),
    }
}

pub(crate) fn this_computer_name(
    native: &crate::transport::NativeCompanionSnapshot,
    locale: Locale,
) -> String {
    format!(
        "{} · {}",
        text(locale, "このPC", "This computer"),
        native.computer.metadata.name
    )
}

pub(crate) fn route_state(
    status: Option<ManagementStatus>,
    output: Option<ManagementOutputTargetStatus>,
    locale: Locale,
) -> &'static str {
    if output.is_some_and(|output| output.active.is_some())
        || output.is_none() && status.and_then(|status| status.active_host).is_some()
    {
        text(locale, "送信可能", "Ready")
    } else {
        text(locale, "接続待ち", "Waiting")
    }
}

pub(crate) fn host_name(host: HostId, names: &[String; 4], locale: Locale) -> String {
    let index = host.0.saturating_sub(1) as usize;
    names
        .get(index)
        .filter(|name| !name.is_empty())
        .cloned()
        .unwrap_or_else(|| format!("{} {}", text(locale, "接続先", "Destination"), host.0))
}

pub(crate) fn text(locale: Locale, ja: &'static str, en: &'static str) -> &'static str {
    match locale {
        Locale::Ja => ja,
        Locale::En => en,
    }
}

#[component]
pub(crate) fn RouteIcon() -> impl IntoView {
    view! { <svg viewBox="0 0 24 24" aria-hidden="true"><path d="M5 5h8a4 4 0 0 1 4 4v10M13 15l4 4 4-4M3 5h2" stroke-linecap="round" stroke-linejoin="round"/></svg> }
}

#[component]
pub(crate) fn DestinationIcon() -> impl IntoView {
    view! { <svg viewBox="0 0 24 24" aria-hidden="true"><path d="M4 5h16v11H4zM8 20h8M12 16v4" stroke-linecap="round" stroke-linejoin="round"/></svg> }
}

#[component]
pub(crate) fn UsbRouteIcon() -> impl IntoView {
    view! { <svg viewBox="0 0 24 24" aria-hidden="true"><path d="M12 3v13M9 6l3-3 3 3M12 11l-4 3M8 14v3M12 13l4 2M16 15v2M6 17h4v4H6zM14 17h4v4h-4z" stroke-linecap="round" stroke-linejoin="round"/></svg> }
}

#[component]
pub(crate) fn BluetoothRouteIcon() -> impl IntoView {
    view! { <svg viewBox="0 0 24 24" aria-hidden="true"><path d="m8 7 8 10V7L8 17l8-10-4-4v18l4-4" stroke-linecap="round" stroke-linejoin="round"/></svg> }
}

#[component]
pub(crate) fn InputIcon() -> impl IntoView {
    view! { <svg viewBox="0 0 24 24" aria-hidden="true"><path d="M3 6h18v12H3zM6 10h.01M9 10h.01M12 10h.01M15 10h.01M18 10h.01M7 14h10" stroke-linecap="round" stroke-linejoin="round"/></svg> }
}

#[component]
pub(crate) fn SupportIcon() -> impl IntoView {
    view! { <svg viewBox="0 0 24 24" aria-hidden="true"><path d="M12 22a10 10 0 1 0 0-20 10 10 0 0 0 0 20ZM9.5 9a2.5 2.5 0 1 1 4.2 1.8c-1.2 1-1.7 1.4-1.7 2.7M12 17h.01" stroke-linecap="round" stroke-linejoin="round"/></svg> }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn navigation_and_core_labels_are_available_in_both_languages() {
        for (ja, en) in [
            ("ホーム", "Home"),
            ("接続先", "Destinations"),
            ("入力機器", "Inputs"),
            ("設定", "Settings"),
            ("サポート", "Support"),
        ] {
            assert_eq!(text(Locale::Ja, ja, en), ja);
            assert_eq!(text(Locale::En, ja, en), en);
        }
    }
}
