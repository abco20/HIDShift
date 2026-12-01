use hidshift::{ManagementCommand, SettingTarget};
use leptos::prelude::*;

use crate::app::{CommandSender, InputIcon, RouteIcon, page_header, section_status, text};
use crate::settings_ui::SettingsDisclosure;
use crate::state::{AppState, Locale, SectionState};

pub(crate) fn inputs_page(state: AppState, send: CommandSender) -> impl IntoView {
    let locale = state.locale.get();
    let input_state = state.clone();
    view! {
        {page_header(locale, "入力機器", "Inputs", "USBキーボード、マウス、メディア操作機器を管理します。設定は入力機器に紐づきます。", "Manage USB keyboards, mice, and media controls. Settings belong to each input device.")}
        <section class="section">
            <div class="section-heading"><h2>{text(locale, "接続中", "Connected")}</h2><span class="count">{move || state.usb_state.with(|status| (*status == SectionState::Loaded).then(|| state.usb_devices.with(|devices| devices.len().to_string())))}</span></div>
            <div class="row-list">{input_rows(input_state, locale)}</div>
        </section>
        {move || (state.connected.get() && state.schema.get().is_some_and(|schema| schema.capabilities & hidshift::MANAGEMENT_CAPABILITY_DUAL_S3_WIRED != 0))
            .then(|| section_status(state.connected.get(), state.mirror_state.get(), locale))}
        {move || (!state.mirror_candidates.get().is_empty()).then(|| view! {
            <section class="section">
                <div class="section-heading"><div><h2>{text(locale, "有線互換モード", "Wired compatibility mode")}</h2><p>{text(locale, "Standardまたは元のUSB機器として提示します。", "Present Standard HID or the original USB device.")}</p></div></div>
                <div class="row-list">
                    <div class="row has-actions">
                        <span class="row-icon"><RouteIcon/></span>
                        <div class="row-copy"><strong>"Standard"</strong><small>{text(locale, "Keyboard / Mouse / Consumer + 管理CDC", "Keyboard / Mouse / Consumer + management CDC")}</small></div>
                        <div class="row-actions"><button class="secondary compact" disabled=move || state.busy.get() on:click={
                            let send = send.clone();
                            move |_| send(ManagementCommand::ClearMirrorTarget)
                        }>{text(locale, "選択", "Select")}</button></div>
                    </div>
                    {state.mirror_candidates.get().into_iter().map(|candidate| {
                        let candidate_send = send.clone();
                        view! {
                            <div class="row has-actions">
                                <span class:active=candidate.active() class="row-icon"><InputIcon/></span>
                                <div class="row-copy"><strong>{text(locale, "元のUSB機器", "Original USB device")}</strong><small>{format!("{:04x}:{:04x} · {:08x}", candidate.vendor_id, candidate.product_id, candidate.descriptor_hash)}</small></div>
                                <div class="row-meta">{candidate.active().then(|| view! { <span class="state connected">{text(locale, "提示中", "Active")}</span> })}</div>
                                <div class="row-actions"><button class="secondary compact" disabled=move || state.busy.get() || candidate.selected() on:click=move |_| candidate_send(ManagementCommand::SetMirrorTarget(candidate.candidate))>{if candidate.selected() { text(locale, "選択中", "Selected") } else { text(locale, "選択", "Select") }}</button></div>
                            </div>
                        }
                    }).collect_view()}
                </div>
            </section>
        })}
    }
}

fn input_rows(state: AppState, locale: Locale) -> impl IntoView {
    let list_state = state.clone();
    let children_state = state.clone();
    let empty_state = state.clone();
    view! {
        {move || section_status(state.connected.get(), state.usb_state.get(), locale)}
        {move || (empty_state.usb_state.get() == SectionState::Loaded && empty_state.usb_devices.with(Vec::is_empty))
            .then(|| view! { <div class="empty-row">{text(locale, "接続中のUSB入力機器はありません", "No connected USB input devices")}</div> })}
        <For each=move || list_state.usb_devices.get()
            key=|device| (device.index, device.device_id, device.vendor_id, device.product_id, device.flags, device.input_profile_id.get(), device.name.clone())
            children=move |device| {
                let name = if device.name.is_empty() { format!("USB {}", device.index + 1) } else { device.name };
                let mut kinds = Vec::new();
                if device.flags & 0x02 != 0 { kinds.push(text(locale, "キーボード", "Keyboard")); }
                if device.flags & 0x04 != 0 { kinds.push(text(locale, "マウス", "Mouse")); }
                if device.flags & 0x08 != 0 { kinds.push(text(locale, "メディア操作", "Media control")); }
                view! {
                    <div class="input-device-card">
                        <div class="row">
                            <span class="row-icon active"><InputIcon/></span>
                            <div class="row-copy"><strong>{name}</strong><small>{format!("{} · {:04x}:{:04x} · ID {}", kinds.join(" / "), device.vendor_id, device.product_id, device.device_id)}</small></div>
                            <span class="state connected">{text(locale, "接続中", "Connected")}</span>
                        </div>
                        <SettingsDisclosure state=children_state.clone() target=SettingTarget::Input(device.input_profile_id) flags=device.flags label=text(locale, "機器の設定", "Device settings").to_string() locale/>
                    </div>
                }
            }
        />
    }
}
