use std::rc::Rc;

use hidshift::{
    ids::HostId,
    management::{ManagementCommand, ManagementOutputTarget, ManagementOutputTargetStatus},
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
    let saving = Memo::new({
        let state = state.clone();
        move |_| state.saving()
    });
    let notice_message = state.message;
    let notice_error = state.is_error;
    let notice_undo = state.clone();
    let notice_locale = state.locale;
    let undo_state = state.clone();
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
            <aside class="sidebar">
                <div class="brand">
                    <svg width="36" height="36" viewBox="0 0 512 512" aria-hidden="true">
                        <rect width="512" height="512" rx="112" fill="#172554"/>
                        <path d="M112 152h72v72h144v-72h72v208h-72v-72H184v72h-72z" fill="#f8fafc"/>
                        <circle cx="256" cy="256" r="28" fill="#38bdf8"/>
                    </svg>
                    <strong>"HIDShift"</strong>
                </div>
                <Navigation state=state.clone() mobile=false/>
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
                            <small>{move || state.connected.get().then(|| current_target(state.output_status.get(), &state.names.get(), state.native.get().as_ref(), state.locale.get()))}</small>
                        </span>
                    </div>
                    <div class="top-actions">
                        <button class="quiet compact" on:click={
                            let state = state.clone();
                            move |_| state.navigate(Page::Support)
                        }>{move || text(state.locale.get(), "ヘルプ", "Help")}</button>
                        <button class="secondary icon-button" aria-label=move || text(state.locale.get(),"更新","Refresh") hidden=move || !state.connected.get() on:click={
                            let state = state.clone();
                            move |_| state.refresh()
                        }><RefreshIcon/></button>
                    </div>
                </header>

                <main class="content">
                    {move || {
                        let undo_state = undo_state.clone();
                        let notice_undo = notice_undo.clone();
                        if saving.get() {
                            return Some(view! {<div class="notice" role="status">{move || text(notice_locale.get(),"保存中…","Saving…")}</div>}.into_any());
                        }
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
                                <button class="quiet compact" aria-label=move || text(notice_locale.get(),"閉じる","Dismiss") on:click={
                                    move |_| notice_message.set(String::new())
                                }>"×"</button>
                            </span>
                        </div>
                        }.into_any())
                    }}

                    {move || (onboarding_native.get().is_some_and(|snapshot| snapshot.connected && !snapshot.notification_prompt_seen)).then(|| view! {
                        <div class="notice">
                            <span>{move || text(state.locale.get(), "切り替え時に送信先を通知しますか？","Show notifications when the destination changes?")}</span>
                            <span>
                                <button class="quiet compact" on:click={
                                    let state = onboarding_decline.clone();
                                    move |_| state.set_native_notifications(false)
                                }>{move || text(state.locale.get(),"オフ","Off")}</button>
                                <button class="compact" on:click={
                                    let state = onboarding_enable.clone();
                                    move |_| state.set_native_notifications(true)
                                }>{move || text(state.locale.get(),"有効にする","Enable")}</button>
                            </span>
                        </div>
                    })}
                    {move || match page_state.page.get() {
                        page if !page_state.connected.get() && !matches!(page, Page::Settings | Page::Support) => crate::pages::setup::setup_page(page_state.clone(),page).into_any(),
                        Page::Customize => crate::pages::customize::customize_page(page_state.clone()).into_any(),
                        Page::Home => home_page(page_state.clone(), page_send.clone()).into_any(),
                        Page::Destinations => destinations_page(page_state.clone(), page_send.clone()).into_any(),
                        Page::Inputs => inputs_page(page_state.clone(), page_send.clone()).into_any(),
                        Page::Settings => settings_page(page_state.clone()).into_any(),
                        Page::Support => support_page(page_state.clone()).into_any(),
                    }}
                </main>
            </div>

            <Navigation state=state.clone() mobile=true/>
        </div>
    }
}

impl Page {
    pub(crate) fn title(self, locale: Locale) -> &'static str {
        match self {
            Self::Home => text(locale, "ホーム", "Home"),
            Self::Destinations => text(locale, "接続先", "Destinations"),
            Self::Inputs => text(locale, "入力機器", "Inputs"),
            Self::Customize => text(locale, "カスタマイズ", "Customize"),
            Self::Settings => text(locale, "設定", "Settings"),
            Self::Support => text(locale, "サポート", "Support"),
        }
    }
}

#[component]
fn Navigation(state: AppState, mobile: bool) -> impl IntoView {
    view! {
        <nav class=if mobile {"mobile-nav"} else {"nav-list"} aria-label="Primary">
            {[(Page::Home,"home"),(Page::Destinations,"screen"),(Page::Inputs,"keyboard"),(Page::Customize,"sliders"),(Page::Settings,"settings")].into_iter().map(|(page,icon)| {
                let nav = state.clone();
                let active = move || state.page.get() == page || (page == Page::Settings && state.page.get() == Page::Support);
                view! {
                    <button class="nav-button" class:active=active aria-current=move || active().then_some("page") on:click=move |_| nav.navigate(page)>
                        <NavIcon name=icon/>
                        <span>{move || page.title(state.locale.get())}</span>
                    </button>
                }
            }).collect_view()}
        </nav>
    }
}

#[component]
fn NavIcon(name: &'static str) -> impl IntoView {
    let path = match name {
        "sliders" => {
            "M3 6h4m4 0h10M3 12h10m4 0h4M3 18h4m4 0h10M7 4h4v4H7zM13 10h4v4h-4zM7 16h4v4H7z"
        }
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
    output: Option<ManagementOutputTargetStatus>,
    names: &[String; hidshift::ids::HOST_SLOT_COUNT],
    native: Option<&crate::transport::NativeCompanionSnapshot>,
    locale: Locale,
) -> String {
    let Some(output) = output else {
        return text(locale, "確認中", "Checking").into();
    };
    let Some(active) = output.active else {
        return text(locale, "準備待ち", "Waiting").into();
    };
    if let Some(native) = native
        && hidshift_manager_ui::target_belongs_to_local_computer(
            active,
            Some(native.computer.identity),
        )
        && (active != ManagementOutputTarget::Wired
            || output.effective_presentation
                == hidshift::management::ManagementUsbPresentationKind::Fallback)
    {
        return this_computer_title(&native.computer.metadata.name, locale);
    }
    match active {
        ManagementOutputTarget::Wired => text(locale, "有線USB", "Wired USB").into(),
        ManagementOutputTarget::Ble(host) => host_name(host, names, locale),
    }
}

pub(crate) fn host_name(
    host: HostId,
    names: &[String; hidshift::ids::HOST_SLOT_COUNT],
    locale: Locale,
) -> String {
    host.slot_index()
        .map(|index| &names[index])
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
    view! { <svg viewBox="0 0 24 24" aria-hidden="true"><path d="M6 6l12 11-6 5V2l6 5L6 18" stroke-linecap="round" stroke-linejoin="round"/></svg> }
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
    fn invalid_host_ids_fall_back_to_a_numeric_label() {
        let mut names = [const { String::new() }; hidshift::ids::HOST_SLOT_COUNT];
        names[0] = "Office".into();
        names[7] = "Laptop".into();
        for (id, expected) in [
            (0, "Destination 0"),
            (1, "Office"),
            (8, "Laptop"),
            (9, "Destination 9"),
        ] {
            assert_eq!(host_name(HostId(id), &names, Locale::En), expected);
        }
    }

    #[test]
    fn navigation_and_core_labels_are_available_in_both_languages() {
        for (ja, en) in [
            ("ホーム", "Home"),
            ("接続先", "Destinations"),
            ("入力機器", "Inputs"),
            ("カスタマイズ", "Customize"),
            ("設定", "Settings"),
            ("サポート", "Support"),
        ] {
            assert_eq!(text(Locale::Ja, ja, en), ja);
            assert_eq!(text(Locale::En, ja, en), en);
        }
    }
}
