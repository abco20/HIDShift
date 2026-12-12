use hidshift::management::{ManagementOutputTargetStatus, ManagementStatus};
use hidshift_manager_ui::{ready_destinations, select_destination_command};
use leptos::prelude::*;

use super::host_connection::ready_output;
use crate::app::{
    BluetoothRouteIcon, CommandSender, DestinationIcon, InputIcon, UsbRouteIcon, host_name,
    local_computer, section_status, text, this_computer_title,
};
use crate::state::{AppState, Locale, Page, SectionState};

pub(crate) fn home_page(state: AppState, send: CommandSender) -> impl IntoView {
    let locale = state.locale.get();
    view! {
        <div class="page-header"><h1>{Page::Home.title(locale)}</h1></div>
        {move || {
            let Some((status, output)) = state.status.get().zip(state.output_status.get()) else {
                return if state.summary_failed.get() {
                    section_status(true, SectionState::Failed, locale).into_any()
                } else {
                    view! { <div class="skeleton" role="status" aria-label=text(locale,"読み込み中","Loading")></div> }.into_any()
                };
            };
            let output = ready_output(status,output);
            let count = status.usb.device_count;
            let input_label = match (locale,count) {
                (Locale::Ja,0) => "入力機器を接続してください".to_string(),
                (Locale::Ja,n) => format!("USB入力 · {n}台"),
                (Locale::En,0) => "Connect a USB input".to_string(),
                (Locale::En,1) => "1 USB input".to_string(),
                (Locale::En,n) => format!("{n} USB inputs"),
            };
            view! {
                <section>
                    <div class="section-heading">
                        <h2>{text(locale,"送信先を切り替え","Switch destination")}</h2>
                        <button class="quiet compact" on:click={
                            let state=state.clone();
                            move |_| state.navigate(Page::Destinations)
                        }>{text(locale,"接続先を管理","Manage destinations")}</button>
                    </div>
                    {destination_list(&state,send.clone(),status,output,locale)}
                </section>
                <div class="input-summary">
                    <InputIcon/>
                    <span>{input_label}</span>
                    <button class="quiet compact" on:click={
                        let state=state.clone();
                        move |_| state.navigate(Page::Inputs)
                    }>{text(locale,"詳細","Details")}</button>
                </div>
            }.into_any()
        }}
    }
}

fn destination_list(
    state: &AppState,
    send: CommandSender,
    status: ManagementStatus,
    output: ManagementOutputTargetStatus,
    locale: Locale,
) -> impl IntoView {
    let names = state.names.get();
    let destinations = ready_destinations(status, output, &names, local_computer(state).as_ref());
    if destinations.is_empty() {
        let state = state.clone();
        let registered = status.hosts.iter().any(|host| host.known);
        return view! {
            <div class="row-list empty-row">
                <p>{if registered {text(locale,"送信できる接続先がありません。接続先の電源やBluetoothを確認してください。","No destination is ready. Check power and Bluetooth on the receiving device.")}else{text(locale,"入力を送るPCやタブレットを登録してください。","Register a computer or tablet to receive input.")}}</p>
                <button on:click=move |_| state.navigate(Page::Destinations)>{if registered {text(locale,"接続を確認","Check connections")}else{text(locale,"接続先の追加へ","Set up a destination")}}</button>
            </div>
        }.into_any();
    }
    let busy = state.busy;
    view! {
        <div class="row-list" aria-live="polite">
            {destinations.into_iter().filter_map(|device| {
                let command = select_destination_command(device.preferred_route()?);
                let title = if device.this_computer {
                    this_computer_title(&device.name,locale)
                } else if let Some(host) = device.ble_host {
                    host_name(host,&names,locale)
                } else {
                    text(locale,"有線USB","Wired USB").into()
                };
                let active = device.active_route.is_some();
                let send = send.clone();
                Some(view! {
                    <button class="row destination-choice" aria-pressed=active.to_string()
                        disabled=move || busy.get() || device.selected on:click=move |_| send(command)>
                        <span class="row-icon"><DestinationIcon/></span>
                        <span class="row-copy">
                            <strong>{title}</strong>
                            <small class="route-icons">
                                {device.wired.then(||view!{<span class="route-kind"><UsbRouteIcon/>"USB"</span>})}
                                {device.ble_host.map(|_| view!{<span class="route-kind"><BluetoothRouteIcon/>"Bluetooth"</span>})}
                            </small>
                        </span>
                        <span class="choice-action">{if active {text(locale,"送信中","Active")} else if device.selected {text(locale,"接続待ち","Waiting")} else {text(locale,"切り替え","Switch")}}</span>
                    </button>
                })
            }).collect_view()}
        </div>
    }.into_any()
}
