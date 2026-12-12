use hidshift::{ids::HostId, management::ManagementOutputTarget};
use hidshift_client::host_index;
use hidshift_manager_ui::{
    DestinationRoute, ready_destinations, select_destination_command as select_route_command,
};
use leptos::prelude::*;

use super::host_connection::{ConnectionState, connection_button, ready_output, unready_hosts};
use crate::app::{
    BluetoothRouteIcon, CommandSender, DestinationIcon, InputIcon, RouteIcon, UsbRouteIcon,
    current_target, host_name, local_computer, page_header, route_state, section_status, text,
    this_computer_title,
};
use crate::state::{AppState, Locale, Page, SectionState};

pub(crate) fn home_page(state: AppState, send: CommandSender) -> impl IntoView {
    let locale = state.locale.get();
    view! {
        {page_header(locale, "ホーム", "Home", "現在の送信先と各接続先の状態を確認します。", "See the current route and the status of your destinations.")}
        {move || if state.connected.get() && (state.status.get().is_none() || state.output_status.get().is_none()) {
            if state.summary_failed.get() {
                section_status(true, SectionState::Failed, locale).into_any()
            } else {
                view! { <div class="row-list"><div class="skeleton" role="status" aria-label=text(locale, "読み込み中", "Loading")></div></div> }.into_any()
            }
        } else {
            let status = state.status.get();
            let output = state.output_status.get().map(|output| {
                status.map_or(output, |status| ready_output(status, output))
            });
            view! {
                <section>
                    <div class="hero-route">
                        <span class="row-icon active"><RouteIcon/></span>
                        <div class="row-copy">
                            <small>{text(locale, "現在の送信先", "Current destination")}</small>
                            <strong>{current_target(output, &state.names.get(), state.native.get().as_ref(), locale)}</strong>
                        </div>
                        <div class="row-meta">{route_state(output, locale)}</div>
                    </div>
                </section>
                <section class="section">
                    <div class="section-heading"><div><h2>{text(locale, "接続先", "Destinations")}</h2></div><button class="quiet compact" on:click={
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
    let Some((status, output)) = state.status.get().zip(state.output_status.get()) else {
        return view! { <div class="empty-row">{text(locale, "HIDShiftへ接続してください", "Connect to HIDShift")}</div> }.into_any();
    };
    let local = local_computer(&state);
    let names = state.names.get();
    let output = ready_output(status, output);
    let destinations = ready_destinations(status, output, &names, local.as_ref());
    let mut unready = unready_hosts(status, output.ready_ble_mask).peekable();
    if destinations.is_empty() && unready.peek().is_none() {
        return view! { <div class="empty-row">{text(locale, "接続先はありません", "No destinations")}</div> }.into_any();
    }
    let ready_rows = destinations
        .into_iter()
        .filter_map(|destination| {
            let route = destination.preferred_route()?;
            let command = select_route_command(route);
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
            let connection = destination.ble_host.and_then(|host| {
                host_index(host).map(|index| connection_button(host, status.hosts[index], busy, send.clone(), locale))
            });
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
                    <div class="row-meta">{ConnectionState::ready(active).badge(locale)}{selected.then(|| view! { <span>{text(locale, "選択中", "Selected")}</span> })}</div>
                    <div class="row-actions">
                        <button class="secondary compact" disabled=move || busy.get() || selected on:click=move |_| send(command)>{if selected { text(locale, "選択中", "Selected") } else { text(locale, "選択", "Select") }}</button>
                        {connection}
                    </div>
                </div>
            })
        })
        .collect_view();
    let unready_rows = unready.map(|(index, flags)| {
        let host = HostId((index + 1) as u8);
        let selected = output.selected == ManagementOutputTarget::Ble(host);
        let title = host_name(host, &names, locale);
        view! {
            <div class="row has-actions">
                <span class="row-icon"><DestinationIcon/></span>
                <div class="row-copy">
                    <strong>{title}</strong>
                    <small class="route-icons"><span class="route-kind"><BluetoothRouteIcon/>"Bluetooth"</span></small>
                </div>
                <div class="row-meta">{ConnectionState::for_unready_host(flags).badge(locale)}{selected.then(|| view! { <span>{text(locale, "選択中", "Selected")}</span> })}</div>
                {flags.bonded.then(|| view! {
                    <div class="row-actions">{connection_button(host, flags, state.busy, send.clone(), locale)}</div>
                })}
            </div>
        }
    }).collect_view();
    view! { {ready_rows}{unready_rows} }.into_any()
}
