use hidshift::management::ManagementCommand;
use leptos::prelude::*;

use crate::app::{CommandSender, InputIcon, RouteIcon, page_header, section_status, text};
use crate::state::Customization;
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
        {input_test(locale)}
        {move || state.connected.get()
            .then(|| section_status(true, state.mirror_state.get(), locale))}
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
            .then(|| view! { <div class="empty-row">{text(locale, "本体のUSB端子にキーボードやマウスを接続してください。", "Connect a keyboard or mouse to the bridge’s USB host port.")}</div> })}
        <For each=move || list_state.usb_devices.get()
            key=|device| (device.index, device.identity, device.flags, device.name.clone())
            children=move |device| {
                let name = device.display_name();
                let selection = Customization::input(&device);
                let edit = children_state.clone();
                let mut kinds = Vec::new();
                if device.flags & 0x02 != 0 { kinds.push(text(locale, "キーボード", "Keyboard")); }
                if device.flags & 0x04 != 0 { kinds.push(text(locale, "マウス", "Mouse")); }
                if device.flags & 0x08 != 0 { kinds.push(text(locale, "メディア操作", "Media control")); }
                view! {
                    <div class="input-device-card">
                        <div class="row">
                            <span class="row-icon active">{if device.flags & 4 != 0 {
                                view! {<svg viewBox="0 0 24 24" aria-hidden="true"><rect x="5" y="2" width="14" height="20" rx="7"/><path d="M12 2v7M5 10h14"/></svg>}.into_any()
                            } else {view! {<InputIcon/>}.into_any()}}</span>
                            <div class="row-copy"><strong>{name}</strong><small>{kinds.join(" / ")}</small>
                                <details class="usb-info"><summary>{text(locale,"機器情報","Device info")}</summary>
                                    {format!("USB {:04x}:{:04x} · ID {}",device.identity.vendor_id,device.identity.product_id,device.identity.device_id)}
                                </details></div>
                            <span class="state connected">{text(locale, "接続中", "Connected")}</span>
                            {(!kinds.is_empty()).then(||view!{
                                <button class="secondary compact" on:click=move |_| edit.customize(selection)>{text(locale,"カスタマイズ","Customize")}</button>
                            })}
                        </div>
                    </div>
                }
            }
        />
    }
}

fn input_test(locale: Locale) -> impl IntoView {
    let label = text(locale, "入力テスト領域", "Input test area");
    let idle = text(
        locale,
        "ここをクリックしてキーを押すか、マウスを動かしてください。",
        "Click here and press a key or move the mouse.",
    );
    let event_label = RwSignal::new(idle.to_owned());
    view! {
        <details class="input-test">
            <summary>{text(locale,"この端末で入力をテスト","Test input on this computer")}</summary>
            <p>{text(locale,"この画面に届いた入力を表示します。他のキーボードやマウスの入力も含みます。Escで終了します。","Shows events received here, including other keyboards and mice. Press Esc to finish.")}</p>
            <button type="button" class="secondary" aria-label=label
                on:blur=move |_| event_label.set(idle.into())
                on:keydown=move |e:web_sys::KeyboardEvent| {
                    if e.code()=="Tab" { return; }
                    e.prevent_default();
                    if e.code()=="Escape" {
                        let _=event_target::<web_sys::HtmlElement>(&e).blur();
                        event_label.set(idle.into());
                    }else{event_label.set(e.code());}
                }
                on:mousemove=move |e:web_sys::MouseEvent| {
                    event_label.set(format!("X {} · Y {}",e.offset_x(),e.offset_y()));
                }
                on:mousedown=move |e:web_sys::MouseEvent| event_label.set(format!("{} {}",text(locale,"ボタン","Button"),e.button()+1))>
                {move || event_label.get()}
            </button>
        </details>
    }
}
