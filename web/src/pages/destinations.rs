use hidshift::{
    HostId, ManagementCommand, ManagementHostName, ManagementHostStatus, ManagementOutputTarget,
    ManagementStatus, OutputTarget, OutputTargetAvailability, SettingTarget,
};
use hidshift_client::host_index;
use hidshift_manager_ui::{
    DestinationRoute, ready_routes, select_destination_command as select_route_command,
};
use leptos::prelude::*;

use super::host_connection::{ConnectionState, connection_button, ready_output, unready_hosts};
use crate::app::{
    BluetoothRouteIcon, CommandSender, DestinationIcon, UsbRouteIcon, host_name, local_computer,
    text, this_computer_title,
};
use crate::settings_ui::SettingsDisclosure;
use crate::state::{AppState, Locale};

pub(crate) fn destinations_page(state: AppState, send: CommandSender) -> impl IntoView {
    let locale = state.locale.get();
    let cancel_send = send.clone();
    let wired_state = state.clone();
    let route_state = state.clone();
    let route_send = send.clone();
    let registered_state = state.clone();
    let registered_send = send.clone();
    view! {
        <div class="page-header">
            <div><h1>{text(locale, "接続先", "Destinations")}</h1><p>{text(locale, "入力を送るPCやスマートフォンを選択・登録します。切断しても登録は保持されます。", "Select and register computers or phones. Registration remains after disconnecting.")}</p></div>
            <div class="page-actions">
                <button disabled=move || state.busy.get() || state.status.get().and_then(|status| status.pairing_host).is_some() on:click={
                    let send = send.clone();
                    move |_| {
                        let next = state.status.get_untracked().and_then(first_empty_host).unwrap_or(HostId(1));
                        send(ManagementCommand::StartPairing(next));
                    }
                }>{text(locale, "接続先を追加", "Add destination")}</button>
                <button class="secondary" disabled=move || state.busy.get() || state.status.get().and_then(|status| status.pairing_host).is_none() on:click=move |_| cancel_send(ManagementCommand::CancelPairing)>{text(locale, "中止", "Cancel")}</button>
            </div>
        </div>
        {move || wired_destination_section(wired_state.clone(), locale)}
        <section class="section">
            <div class="section-heading"><h2>{text(locale, "送信可能な経路", "Ready routes")}</h2></div>
            <div class="row-list">{move || destination_route_rows(route_state.clone(), route_send.clone(), locale)}</div>
        </section>
        <section class="section">
            <div class="section-heading"><h2>{text(locale, "登録済み", "Registered")}</h2></div>
            <div class="row-list">{move || registered_destination_rows(registered_state.clone(), registered_send.clone(), locale)}</div>
        </section>
        {destination_settings(state, locale)}
    }
}

fn destination_route_rows(state: AppState, send: CommandSender, locale: Locale) -> impl IntoView {
    let Some(status) = state.status.get() else {
        return view! { <div class="empty-row">{text(locale, "HIDShiftへ接続してください", "Connect to HIDShift")}</div> }.into_any();
    };
    let Some(output) = state.output_status.get() else {
        return view! { <div class="empty-row">{text(locale, "出力状態を確認中", "Waiting for output status")}</div> }.into_any();
    };
    let local = local_computer(&state);
    let routes = ready_routes(
        status,
        ready_output(status, output),
        &state.names.get(),
        local.as_ref(),
    );
    if routes.is_empty() {
        return view! { <div class="empty-row">{text(locale, "送信可能な経路はありません", "No ready routes")}</div> }.into_any();
    }

    routes
        .into_iter()
        .map(|route_view| {
            let route = route_view.route;
            let command = select_route_command(route);
            let title = if route_view.this_computer {
                this_computer_title(&route_view.name, locale)
            } else {
                match route {
                    DestinationRoute::Wired => text(locale, "有線USB", "Wired USB").into(),
                    DestinationRoute::Ble(host) if route_view.name.is_empty() => {
                        format!("{} {}", text(locale, "接続先", "Destination"), host.0)
                    }
                    DestinationRoute::Ble(_) => route_view.name,
                }
            };
            let route_label = match route {
                DestinationRoute::Wired => text(locale, "有線USB", "Wired USB").into(),
                DestinationRoute::Ble(host) => format!("Bluetooth · ID {}", host.0),
            };
            let active = route_view.active;
            let selected = route_view.selected;
            let busy = state.busy;
            let send = send.clone();
            let connection = match route {
                DestinationRoute::Ble(host) => host_index(host)
                    .map(|index| connection_button(host, status.hosts[index], busy, send.clone(), locale)),
                DestinationRoute::Wired => None,
            };
            view! {
                <div class="row has-actions">
                    <span class:active=active class="row-icon"><DestinationIcon/></span>
                    <div class="row-copy">
                        <strong>{title}</strong>
                        <small class="route-icons">
                            <span class:active=active class="route-kind">
                                {match route {
                                    DestinationRoute::Wired => view! { <UsbRouteIcon/> }.into_any(),
                                    DestinationRoute::Ble(_) => view! { <BluetoothRouteIcon/> }.into_any(),
                                }}
                                {route_label}
                            </span>
                        </small>
                    </div>
                    <div class="row-meta">
                        {ConnectionState::ready(active).badge(locale)}
                        {selected.then(|| view! { <span>{text(locale, "選択中", "Selected")}</span> })}
                    </div>
                    <div class="row-actions">
                        <button class="secondary compact" disabled=move || busy.get() || selected on:click=move |_| send(command)>{if selected { text(locale, "選択中", "Selected") } else { text(locale, "選択", "Select") }}</button>
                        {connection}
                    </div>
                </div>
            }
        })
        .collect_view()
        .into_any()
}

fn destination_settings(state: AppState, locale: Locale) -> impl IntoView {
    let targets = Memo::new(move |_| {
        if !state.connected.get() {
            return Vec::new();
        }
        let mut targets = vec![(
            text(locale, "有線USB", "Wired USB").to_string(),
            OutputTarget::Wired,
        )];
        if let Some(status) = state.status.get() {
            let names = state.names.get();
            for (index, slot) in status
                .hosts
                .iter()
                .enumerate()
                .take(status.host_count as usize)
            {
                if slot.known {
                    let host = HostId(index as u8 + 1);
                    targets.push((host_name(host, &names, locale), OutputTarget::Ble(host)));
                }
            }
        }
        targets
    });
    view! {
        <Show when=move || !targets.with(Vec::is_empty)>{
            let state = state.clone();
            view! {
            <section class="section">
                <div class="section-heading"><div><h2>{text(locale, "接続先ごとの設定", "Per-destination settings")}</h2><p>{text(locale, "OSと配列は別々に指定します。未指定なら標準HIDのまま送信します。", "Platform and layout are independent. Defaults preserve standard HID input.")}</p></div></div>
                <For each=move || targets.get() key=|(name, target)| {
                    let slot = match target { OutputTarget::Wired => 0, OutputTarget::Ble(host) => host.0 };
                    (slot, name.clone())
                } children=move |(name, target)| view! {
                    <SettingsDisclosure state=state.clone() target=SettingTarget::Destination(target) flags=0 label=name locale/>
                }/>
            </section>
            }
        }</Show>
    }
}

fn registered_destination_rows(
    state: AppState,
    send: CommandSender,
    locale: Locale,
) -> impl IntoView {
    let Some(status) = state.status.get() else {
        return view! { <div class="empty-row">{text(locale, "HIDShiftへ接続してください", "Connect to HIDShift")}</div> }.into_any();
    };
    let names = state.names.get();
    let timings = state.timings.get();
    let output = state
        .output_status
        .get()
        .map(|output| ready_output(status, output));
    let rows = unready_hosts(status, output.map_or(0, |value| value.ready_ble_mask))
        .map(|(index, host)| {
            destination_row(
                index,
                host,
                output.is_some_and(|value| {
                    value.selected == ManagementOutputTarget::Ble(HostId((index + 1) as u8))
                }),
                names[index].clone(),
                timings[index],
                state.busy,
                send.clone(),
                locale,
            )
        })
        .collect::<Vec<_>>();
    if rows.is_empty() {
        view! { <div class="empty-row">{text(locale, "ほかに登録済みの接続先はありません", "No other registered destinations")}</div> }.into_any()
    } else {
        rows.into_iter().collect_view().into_any()
    }
}

#[allow(clippy::too_many_arguments)]
fn destination_row(
    index: usize,
    flags: ManagementHostStatus,
    selected: bool,
    name: String,
    timing: Option<hidshift::ManagementHostTiming>,
    busy: RwSignal<bool>,
    send: CommandSender,
    locale: Locale,
) -> impl IntoView {
    let host = HostId((index + 1) as u8);
    let title = if name.is_empty() {
        format!("{} {}", text(locale, "接続先", "Destination"), host.0)
    } else {
        name
    };
    let rename_send = send.clone();
    let forget_send = send.clone();
    view! {
        <div class="row has-actions">
            <span class="row-icon"><DestinationIcon/></span>
            <div class="row-copy"><strong>{title.clone()}</strong><small>{timing.map(|value| format!("{}s · 0x{:02x}", value.last_connected_seconds, value.last_disconnect_reason)).unwrap_or_else(|| format!("ID {}", host.0))}</small></div>
            <div class="row-meta">{ConnectionState::for_unready_host(flags).badge(locale)}{selected.then(|| view! { <span>{text(locale, "選択中", "Selected")}</span> })}</div>
            <div class="row-actions">
                {connection_button(host, flags, busy, send, locale)}
                <button class="quiet compact" disabled=move || busy.get() on:click=move |_| {
                    let Some(window) = web_sys::window() else { return; };
                    if let Ok(Some(value)) = window.prompt_with_message_and_default(text(locale, "表示名", "Display name"), &title)
                        && let Ok(name) = ManagementHostName::from_ascii(value.trim())
                    {
                        rename_send(ManagementCommand::SetHostName { host_id: host, name });
                    }
                }>{text(locale, "名前", "Rename")}</button>
                <button class="danger compact" disabled=move || busy.get() on:click=move |_| {
                    let confirmed = web_sys::window().and_then(|window| window.confirm_with_message(text(locale, "この接続先の登録を解除しますか？", "Forget this destination?")).ok()).unwrap_or(false);
                    if confirmed { forget_send(ManagementCommand::ForgetHost(host)); }
                }>{text(locale, "登録解除", "Forget")}</button>
            </div>
        </div>
    }
}

fn wired_destination_section(state: AppState, locale: Locale) -> impl IntoView {
    view! {
        {move || state.output_status.get().filter(|output| !output.wired_ready).map(|output| {
            let selected = output.selected == ManagementOutputTarget::Wired;
            let waiting = selected && output.availability == OutputTargetAvailability::ConnectedNotReady;
            view! {
                <section class="section">
                    <div class="section-heading"><h2>{text(locale, "有線USB", "Wired USB")}</h2></div>
                    <div class="row-list">
                        <div class="row has-actions">
                            <span class="row-icon"><UsbRouteIcon/></span>
                            <div class="row-copy"><strong>{text(locale, "有線USB", "Wired USB")}</strong><small>{text(locale, "Device S3からPCへUSB HIDとして出力", "USB HID output to the PC through Device S3")}</small></div>
                            <div class="row-meta"><span class=if waiting { "state waiting" } else { "state" }>{if waiting { text(locale, "準備中", "Waiting") } else { text(locale, "未接続", "Unavailable") }}</span>{selected.then(|| view! { <span>{text(locale, "選択中", "Selected")}</span> })}</div>
                        </div>
                    </div>
                </section>
            }
        })}
    }
}

fn first_empty_host(status: ManagementStatus) -> Option<HostId> {
    status.hosts[..status.host_count.min(4) as usize]
        .iter()
        .position(|host| !host.known)
        .map(|index| HostId((index + 1) as u8))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn empty_slot_selection_uses_first_available_slot() {
        let mut status = ManagementStatus::empty(4);
        status.hosts[0].known = true;
        status.hosts[1].known = true;
        assert_eq!(first_empty_host(status), Some(HostId(3)));
    }
}
