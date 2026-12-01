use hidshift_manager_ui::{
    DestinationRoute, ready_destinations, select_destination_command as select_route_command,
};
use leptos::prelude::*;

use crate::app::{
    BluetoothRouteIcon, CommandSender, DestinationIcon, InputIcon, RouteIcon, UsbRouteIcon,
    current_target, local_computer, page_header, route_state, section_status, text,
    this_computer_title,
};
use crate::state::{AppState, Locale, Page, SectionState};

pub(crate) fn home_page(state: AppState, send: CommandSender) -> impl IntoView {
    let locale = state.locale.get();
    view! {
        {page_header(locale, "ホーム", "Home", "現在の送信先と接続中の機器を確認します。", "See the current route and connected devices.")}
        {move || if state.connected.get() && state.status.get().is_none() {
            if state.summary_failed.get() {
                section_status(true, SectionState::Failed, locale).into_any()
            } else {
                view! { <div class="row-list"><div class="skeleton" role="status" aria-label=text(locale, "読み込み中", "Loading")></div></div> }.into_any()
            }
        } else {
            let status = state.status.get();
            view! {
                <section>
                    <div class="hero-route">
                        <span class="row-icon active"><RouteIcon/></span>
                        <div class="row-copy">
                            <small>{text(locale, "現在の送信先", "Current destination")}</small>
                            <strong>{current_target(status, state.output_status.get(), &state.names.get(), state.native.get().as_ref(), locale)}</strong>
                        </div>
                        <div class="row-meta">{route_state(status, state.output_status.get(), locale)}</div>
                    </div>
                </section>
                <section class="section">
                    <div class="section-heading"><div><h2>{text(locale, "接続中の接続先", "Connected destinations")}</h2></div><button class="quiet compact" on:click={
                        let state = state.clone();
                        move |_| state.navigate(Page::Destinations)
                    }>{text(locale, "すべて表示", "View all")}</button></div>
                    <div class="row-list">{home_destination_rows(state.clone(), send.clone(), locale)}</div>
                </section>
                <section class="section">
                    <div class="section-heading"><div><h2>{text(locale, "USB入力", "USB inputs")}</h2></div><button class="quiet compact" on:click={
                        let state = state.clone();
                        move |_| state.navigate(Page::Inputs)
                    }>{text(locale, "詳細", "Details")}</button></div>
                    <div class="row-list">
                        <div class="row">
                            <span class="row-icon"><InputIcon/></span>
                            <div class="row-copy"><strong>{status.map(|value| format!("{} {}", value.usb.device_count, text(locale, "台", "devices"))).unwrap_or_else(|| "—".into())}</strong><small>{status.map(|value| format!("{} HID interfaces", value.usb.interface_count)).unwrap_or_default()}</small></div>
                            <span class=move || if status.is_some_and(|value| value.usb.device_count > 0) { "state connected" } else { "state" }>{if status.is_some_and(|value| value.usb.device_count > 0) { text(locale, "接続中", "Connected") } else { text(locale, "未接続", "None") }}</span>
                        </div>
                    </div>
                </section>
            }.into_any()
        }}
    }
}

fn home_destination_rows(state: AppState, send: CommandSender, locale: Locale) -> impl IntoView {
    let Some(status) = state.status.get() else {
        return view! { <div class="empty-row">{text(locale, "HIDShiftへ接続してください", "Connect to HIDShift")}</div> }.into_any();
    };
    let local = local_computer(&state);
    let dual_s3 = state.output_status.get().is_some();
    let destinations = ready_destinations(
        status,
        state.output_status.get(),
        &state.names.get(),
        local.as_ref(),
    );
    if destinations.is_empty() {
        return view! { <div class="empty-row">{text(locale, "接続中の接続先はありません", "No connected destinations")}</div> }.into_any();
    }
    destinations
        .into_iter()
        .filter_map(|destination| {
            let route = destination.preferred_route()?;
            let command = select_route_command(route, dual_s3);
            let title = if destination.this_computer {
                this_computer_title(&destination.name, locale)
            } else if destination.wired {
                text(locale, "有線USB", "Wired USB").into()
            } else if destination.name.is_empty() {
                match destination.ble_host {
                    Some(host) => format!("{} {}", text(locale, "接続先", "Destination"), host.0),
                    None => return None,
                }
            } else {
                destination.name.clone()
            };
            let active = destination.active_route.is_some();
            let selected = destination.selected;
            let busy = state.busy;
            let send = send.clone();
            Some(view! {
                <div class="row has-actions">
                    <span class:active=active class="row-icon"><DestinationIcon/></span>
                    <div class="row-copy">
                        <strong>{title}</strong>
                        <small class="route-icons">
                            {destination.wired.then(|| view! {
                                <span class:active=destination.active_route == Some(DestinationRoute::Wired) class="route-kind"><UsbRouteIcon/>{text(locale, "有線", "USB")}</span>
                            })}
                            {destination.ble_host.map(|host| view! {
                                <span class:active=destination.active_route == Some(DestinationRoute::Ble(host)) class="route-kind"><BluetoothRouteIcon/>"Bluetooth"</span>
                            })}
                        </small>
                    </div>
                    <div class="row-meta"><span class="state connected">{text(locale, "準備完了", "Ready")}</span>{selected.then(|| view! { <span>{text(locale, "選択中", "Selected")}</span> })}</div>
                    <div class="row-actions"><button class="secondary compact" disabled=move || busy.get() || selected on:click=move |_| send(command)>{if selected { text(locale, "選択中", "Selected") } else { text(locale, "選択", "Select") }}</button></div>
                </div>
            })
        })
        .collect_view()
        .into_any()
}
