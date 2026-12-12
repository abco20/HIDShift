use hidshift::{
    management::{ManagementDiagnostics, ManagementHistoryEvent},
    storage::StorageHealth,
};
use leptos::prelude::*;
use wasm_bindgen_futures::{JsFuture, spawn_local};

use crate::app::{SupportIcon, page_header, section_status, text};
use crate::state::{AppState, Locale};

pub(crate) fn support_page(state: AppState) -> impl IntoView {
    let locale = state.locale.get();
    if !state.connected.get() {
        return view! {
            {page_header(locale,"サポート","Support","診断情報を取得するには本体に接続してください。","Connect to HIDShift to view diagnostics.")}
            <button on:click=move |_| state.navigate(crate::state::Page::Home)>{text(locale,"接続手順を確認","View connection steps")}</button>
        }.into_any();
    }
    let status_state = state.clone();
    let copy_history = {
        let state = state.clone();
        move |_| {
            let text = state
                .history
                .get_untracked()
                .iter()
                .map(format_history)
                .collect::<Vec<_>>()
                .join("\n");
            spawn_local(async move {
                if let Some(window) = web_sys::window() {
                    let _ = JsFuture::from(window.navigator().clipboard().write_text(&text)).await;
                }
            });
        }
    };
    view! {
        {page_header(locale, "サポート", "Support", "診断、イベント履歴、firmware情報をまとめて確認します。", "Review diagnostics, event history, and firmware details.")}
        <section class="section">
            <div class="section-heading"><h2>{text(locale, "システム状態", "System status")}</h2></div>
            {move || section_status(status_state.connected.get(), status_state.support_state.get(), locale)}
            {move || state.diagnostics.get().map(diagnostics_view)}
            <div class="row-list"><div class="row"><span class="row-icon"><SupportIcon/></span><div class="row-copy"><strong>{text(locale, "保存領域", "Storage")}</strong><small>{move || storage_health_label(state.status.get().map(|status| status.storage_health), locale)}</small></div></div></div>
        </section>
        <section class="section">
            <div class="section-heading"><div><h2>{text(locale, "イベント履歴", "Event history")}</h2><p>{text(locale, "再起動で消去されるRAM内の履歴です。", "RAM-only history, cleared on reboot.")}</p></div><button class="secondary compact" on:click=copy_history>{text(locale, "コピー", "Copy")}</button></div>
            <pre class="logs">{move || state.history.get().iter().map(format_history).collect::<Vec<_>>().join("\n")}</pre>
        </section>
        <section class="section">
            <div class="section-heading"><h2>{text(locale, "バージョン", "Version")}</h2></div>
            <div class="row-list"><div class="row"><span class="row-icon"><SupportIcon/></span><div class="row-copy"><strong>"HIDShift firmware"</strong><small>{move || state.schema().map(|schema| format!("{}.{}.{} · protocol v{} · schema {}", schema.firmware_major, schema.firmware_minor, schema.firmware_patch, hidshift::management::MANAGEMENT_PROTOCOL_VERSION, schema.version)).unwrap_or_else(|| "—".into())}</small></div></div></div>
        </section>
        <section class="section danger-zone">
            <h2>{text(locale, "復旧操作", "Recovery actions")}</h2>
            <p>{text(locale, "工場出荷状態へ戻すには、GPIO0を離した状態で電源投入またはresetし、firmware起動後3秒以内にGPIO0を押し始めて5秒以上保持してから離してください。GPIO0はROM download modeのstrapでもあるため、reset中は押さないでください。保存済みのbond、設定、active targetを消去して自動的に再起動します。", "To factory-reset the device, power or reset it with GPIO0 released, then press GPIO0 within the first three seconds of firmware startup, hold it for at least five seconds, and release it. GPIO0 is also the ROM download-mode strap, so do not hold it during reset. Saved bonds, settings, and the active target are erased before an automatic reboot.")}</p>
        </section>
    }.into_any()
}

fn diagnostics_view(value: ManagementDiagnostics) -> impl IntoView {
    view! {
        <div class="diagnostics-grid">
            <article><span>"Uptime"</span><strong>{format_duration(value.uptime_seconds)}</strong></article>
            <article><span>"Reset reason"</span><strong>{format!("0x{:02x}", value.reset_reason)}</strong></article>
            <article><span>"Brownout (this boot)"</span><strong>{value.brownout_count}</strong></article>
            <article><span>"BLE disconnect"</span><strong>{value.ble_disconnect_count}</strong></article>
            <article><span>"Notify failure"</span><strong>{value.ble_notify_failure_count}</strong></article>
            <article><span>"USB / Flash error"</span><strong>{format!("{} / {}", value.usb_error_count, value.flash_failure_count)}</strong></article>
        </div>
    }
}

fn storage_health_label(health: Option<StorageHealth>, locale: Locale) -> &'static str {
    match health {
        Some(StorageHealth::Persistent) => text(locale, "正常（flash）", "Healthy (flash)"),
        Some(StorageHealth::VolatileTest) => {
            text(locale, "テスト用揮発storage", "Volatile test storage")
        }
        Some(StorageHealth::Degraded) => {
            text(locale, "書き込み失敗・再試行中", "Write failure; retrying")
        }
        Some(StorageHealth::Unavailable) => text(locale, "利用不可", "Unavailable"),
        Some(StorageHealth::Initializing) => text(locale, "初期化中", "Initializing"),
        None => "—",
    }
}

fn format_duration(seconds: u32) -> String {
    format!(
        "{}d {:02}:{:02}:{:02}",
        seconds / 86_400,
        seconds / 3_600 % 24,
        seconds / 60 % 60,
        seconds % 60
    )
}

fn format_history(event: &ManagementHistoryEvent) -> String {
    if let Some(tx) = event.ble_disconnect_tx() {
        return format!(
            "#{:04} +{}s BLE disconnected host={} reason=0x{:02x} {}",
            event.sequence, event.timestamp_seconds, event.subject, event.detail, tx
        );
    }
    format!(
        "#{:04} +{}s kind={} subject={} detail=0x{:02x} {:04x}:{:04x}",
        event.sequence,
        event.timestamp_seconds,
        event.kind,
        event.subject,
        event.detail,
        event.vendor_id,
        event.product_id
    )
}
