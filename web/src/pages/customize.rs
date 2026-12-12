mod preview;

use crate::{
    app::{host_name, section_status, text},
    settings_ui::TargetSettings,
    state::{AppState, Category, Customization, Locale, Page, SectionState, UsbDeviceView},
};
use hidshift::{
    ids::HostId, input_profile::InputProfileId, output_target::OutputTarget,
    settings::SettingTarget,
};
use leptos::prelude::*;

pub(crate) fn customize_page(state: AppState) -> impl IntoView {
    let locale = state.locale.get();
    let selection = state.customization;
    let categories = [
        (Category::Keyboard, text(locale, "キーボード", "Keyboard")),
        (Category::Mouse, text(locale, "マウス", "Mouse")),
        (
            Category::Button,
            text(locale, "本体ボタン", "Device button"),
        ),
    ];
    view! {
        <div class="page-header"><h1>{Page::Customize.title(locale)}</h1></div>
        <div class="customize-tabs" role="group" aria-label=text(locale,"設定項目","Category")>
            {categories.into_iter().map(|(category,label)|{
                let state=state.clone();
                view!{
                    <button aria-pressed=move || (selection.get().category==category).to_string()
                        on:click=move |_| {
                            let current=selection.get_untracked();
                            if category!=current.category {
                                state.customize(Customization{category,..current});
                            }
                        }>{label}</button>
                }
            }).collect_view()}
        </div>
        {move || editor(state.clone(),selection.get(),locale)}
    }
}

fn editor(state: AppState, choice: Customization, locale: Locale) -> impl IntoView {
    if choice.category == Category::Button {
        return view! {<TargetSettings device_button=true state target=SettingTarget::Global flags=0 locale/>}
            .into_any();
    }
    let devices = state.usb_devices.get();
    let device = choice.device(&devices);
    let output = choice.output();
    let flags = device.map_or(0, |d| d.flags & choice.category.flags());
    let target = choice.targets(&devices)[0];
    let keyboard = choice.category == Category::Keyboard;
    let description = if output.is_some() {
        text(
            locale,
            "この送信先に送るすべてのキーボードとメディアキーに適用します。",
            "Applies to all keyboards and media keys sent to this destination.",
        )
    } else {
        text(
            locale,
            "この入力機器の設定は、すべての送信先で使われます。",
            "Changes follow this input device across all destinations.",
        )
    };
    view!{
        <div class="customize-scope">
            {device.map(|device|input_selector(state.clone(),choice,&devices,device,locale))}
            {keyboard.then(||destination_selector(state.clone(),choice,locale))}
        </div>
        {if let Some(target)=target {
            view!{
                <p class="scope-note">{description}</p>
                {(flags & 2 != 0).then(||preview::key_preview(state.clone(),choice,locale))}
                <TargetSettings state target flags locale/>
            }.into_any()
        } else if state.usb_state.get()!=SectionState::Loaded {
            section_status(true,state.usb_state.get(),locale).into_any()
        } else {
            view!{<p class="empty-row">{if keyboard {
                text(locale,"キーボードを接続するか、設定する送信先を選んでください。","Connect a keyboard or select a destination to configure.")
            }else{
                text(locale,"本体にマウスを接続してください。","Connect a mouse to HIDShift.")
            }}</p>}.into_any()
        }}
    }.into_any()
}

fn input_selector(
    state: AppState,
    choice: Customization,
    devices: &[UsbDeviceView],
    device: &UsbDeviceView,
    locale: Locale,
) -> impl IntoView {
    let label = if choice.output().is_some() {
        text(locale, "プレビュー用の入力機器", "Preview input")
    } else {
        text(locale, "対象の入力機器", "Input device")
    };
    view! {
        <label class="setting-control">{label}
            <select on:change=move |event|{
                if let Some(profile)=event_target_value(&event).parse().ok().and_then(InputProfileId::new){
                    state.customize(Customization{profile:Some(profile),..choice});
                }
            }>
                {devices.iter().filter(|d| choice.supports(d)).map(|d|view!{
                    <option value=d.identity.profile.get() selected=d.identity.profile==device.identity.profile>{d.display_name()}</option>
                }).collect_view()}
            </select>
        </label>
    }
}

fn destination_selector(state: AppState, choice: Customization, locale: Locale) -> impl IntoView {
    let status = state.status;
    let names = state.names;
    view! {
        <label class="setting-control">{text(locale,"適用する接続先","Apply to")}
            <select on:change=move |event|{
                let destination=match event_target_value(&event).as_str(){
                    "all"=>None,
                    "0"=>Some(OutputTarget::Wired),
                    value=>value.parse().ok().map(|slot|OutputTarget::Ble(HostId(slot))),
                };
                state.customize(Customization{destination,..choice});
            }>
                <option value="all" selected=choice.destination.is_none()>{text(locale,"すべての接続先","All destinations")}</option>
                <option value="0" selected=choice.destination==Some(OutputTarget::Wired)>{text(locale,"有線USB","Wired USB")}</option>
                {move || status.get().map(|status|{
                    let names=names.get();
                    status.hosts.iter().take(status.host_count as usize).enumerate().filter(|(_,slot)|slot.known).map(|(index,_)|{
                        let host=HostId(index as u8+1);
                        view!{
                            <option value=host.0 selected=choice.destination==Some(OutputTarget::Ble(host))>{host_name(host,&names,locale)}</option>
                        }
                    }).collect_view()
                })}
            </select>
        </label>
    }
}
