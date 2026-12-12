use hidshift::settings::SettingTarget;
use leptos::prelude::*;

use crate::app::{page_header, text};
use crate::settings_ui::TargetSettings;
use crate::state::{AppState, Locale, Theme};

pub(crate) fn settings_page(state: AppState) -> impl IntoView {
    let locale = state.locale.get();
    view! {
        {page_header(locale, "設定", "Settings", "表示と本体の操作を調整します。入力固有の設定は入力機器ページから管理します。", "Adjust appearance and device controls. Input-specific settings belong on the Inputs page.")}
        <section class="section">
            <div class="section-heading"><h2>{text(locale, "表示", "Appearance")}</h2></div>
            <div class="setting-list">
                <div class="setting-row">
                    <div class="setting-copy"><h4>{text(locale, "言語", "Language")}</h4><p>{text(locale, "ブラウザの言語を初期値として使用します。", "Browser language is used initially.")}</p></div>
                    <div class="setting-control"><select on:change={
                        let state = state.clone();
                        move |event| state.set_locale(if event_target_value(&event) == "en" { Locale::En } else { Locale::Ja })
                    }><option value="ja" selected=locale == Locale::Ja>"日本語"</option><option value="en" selected=locale == Locale::En>"English"</option></select></div>
                </div>
                <div class="setting-row">
                    <div class="setting-copy"><h4>{text(locale, "外観", "Theme")}</h4><p>{text(locale, "OS設定に追従するか、明るさを固定します。", "Follow the operating system or choose a fixed appearance.")}</p></div>
                    <div class="setting-control"><select on:change={
                        let state = state.clone();
                        move |event| state.set_theme(match event_target_value(&event).as_str() { "light" => Theme::Light, "dark" => Theme::Dark, _ => Theme::System })
                    }><option value="system" selected=state.theme.get() == Theme::System>{text(locale, "システム", "System")}</option><option value="light" selected=state.theme.get() == Theme::Light>{text(locale, "ライト", "Light")}</option><option value="dark" selected=state.theme.get() == Theme::Dark>{text(locale, "ダーク", "Dark")}</option></select></div>
                </div>
            </div>
        </section>
        {crate::transport::is_tauri().then(|| view! {
            <section class="section">
                <div class="section-heading"><div><h2>{text(locale, "Local app", "Local app")}</h2><p>{text(locale, "OS統合とバックグラウンド動作を設定します。", "Configure operating-system integration and background behavior.")}</p></div></div>
                <div class="setting-list">
                    <div class="setting-row">
                        <div class="setting-copy"><h4>{text(locale, "送信先切替通知", "Destination notifications")}</h4><p>{text(locale, "入力先が別のPCへ変わった時と、有線断でBluetoothへ退避した時に通知します。", "Notify when input moves to another computer or falls back from USB to Bluetooth.")}</p></div>
                        <div class="setting-control"><input type="checkbox" checked=move || state.native.get().is_some_and(|value| value.notifications_enabled) on:change={
                            let state = state.clone();
                            move |event| state.set_native_notifications(event_target_checked(&event))
                        }/></div>
                    </div>
                    <div class="setting-row">
                        <div class="setting-copy"><h4>{text(locale, "ログイン時に起動", "Start at login")}</h4><p>{text(locale, "ウィンドウを閉じてもTrayで接続と切替を維持します。", "Keep connection and switching available from the tray after closing the window.")}</p></div>
                        <div class="setting-control"><input type="checkbox" checked=move || state.native.get().is_some_and(|value| value.autostart_enabled) on:change={
                            let state = state.clone();
                            move |event| state.set_native_autostart(event_target_checked(&event))
                        }/></div>
                    </div>
                </div>
            </section>
        })}
        <section class="section">
            <div class="section-heading"><div><h2>{text(locale, "詳細設定", "Advanced device settings")}</h2><p>{text(locale, "現在のfirmwareが提供する設定です。", "Settings exposed by the current firmware.")}</p></div></div>
            <TargetSettings state=state.clone() target=SettingTarget::Global flags=0 locale/>
        </section>
    }
}
