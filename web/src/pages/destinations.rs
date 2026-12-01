use hidshift::{
    HostId, ManagementCommand, ManagementHostName, ManagementHostStatus, ManagementOutputTarget,
    ManagementOutputTargetStatus, ManagementStatus, OutputTarget, SettingTarget,
};
use hidshift_manager_ui::{
    DestinationRoute, ready_routes, select_destination_command as select_route_command,
};
use leptos::prelude::*;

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
    let wired_send = send.clone();
    let route_send = send.clone();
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
        {move || wired_destination_section(wired_state.clone(), wired_send.clone(), locale)}
        <section class="section">
            <div class="section-heading"><h2>{text(locale, "接続中", "Connected")}</h2></div>
            <div class="row-list">{move || destination_route_rows(route_state.clone(), route_send.clone(), locale)}</div>
        </section>
        {destination_keyboard_settings(state.clone(), locale)}
        <section class="section">
            <div class="section-heading"><h2>{text(locale, "登録済み", "Registered")}</h2></div>
            <div class="row-list">{move || registered_destination_rows(state.clone(), registered_send.clone(), locale)}</div>
        </section>
    }
}

fn destination_route_rows(state: AppState, send: CommandSender, locale: Locale) -> impl IntoView {
    let Some(status) = state.status.get() else {
        return view! { <div class="empty-row">{text(locale, "HIDShiftへ接続してください", "Connect to HIDShift")}</div> }.into_any();
    };
    let local = local_computer(&state);
    let dual_s3 = state.output_status.get().is_some();
    let routes = ready_routes(
        status,
        state.output_status.get(),
        &state.names.get(),
        local.as_ref(),
    );
    if routes.is_empty() {
        return view! { <div class="empty-row">{text(locale, "接続中の経路はありません", "No connected routes")}</div> }.into_any();
    }

    routes
        .into_iter()
        .map(|route_view| {
            let route = route_view.route;
            let command = select_route_command(route, dual_s3);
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
                        <span class="state connected">{if active { text(locale, "使用中", "Active") } else { text(locale, "準備完了", "Ready") }}</span>
                        {selected.then(|| view! { <span>{text(locale, "選択中", "Selected")}</span> })}
                    </div>
                    <div class="row-actions"><button class="secondary compact" disabled=move || busy.get() || selected on:click=move |_| send(command)>{if selected { text(locale, "選択中", "Selected") } else { text(locale, "選択", "Select") }}</button></div>
                </div>
            }
        })
        .collect_view()
        .into_any()
}

fn destination_keyboard_settings(state: AppState, locale: Locale) -> impl IntoView {
    let targets = Memo::new(move |_| {
        let mut targets = Vec::new();
        if state.output_status.with(|output| output.is_some()) {
            targets.push((
                text(locale, "有線USB", "Wired USB").to_string(),
                OutputTarget::Wired,
            ));
        }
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
                <div class="section-heading"><div><h2>{text(locale, "接続先ごとのキー設定", "Per-destination keyboard")}</h2><p>{text(locale, "OSと配列は別々に指定します。未指定なら標準HIDのまま送信します。", "Platform and layout are independent. Defaults preserve standard HID input.")}</p></div></div>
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
    let output = state.output_status.get();
    let rows = status.hosts[..status.host_count.min(4) as usize]
        .iter()
        .enumerate()
        .filter(|(_, host)| host.known && !host.connected)
        .map(|(index, host)| {
            destination_row(
                index,
                *host,
                status,
                output,
                names[index].clone(),
                timings[index],
                state.busy,
                send.clone(),
                locale,
            )
        })
        .collect::<Vec<_>>();
    if rows.is_empty() {
        view! { <div class="empty-row">{text(locale, "切断中の登録済み接続先はありません", "No disconnected registered destinations")}</div> }.into_any()
    } else {
        rows.into_iter().collect_view().into_any()
    }
}

#[allow(clippy::too_many_arguments)]
fn destination_row(
    index: usize,
    flags: ManagementHostStatus,
    status: ManagementStatus,
    output: Option<ManagementOutputTargetStatus>,
    name: String,
    timing: Option<hidshift::ManagementHostTiming>,
    busy: RwSignal<bool>,
    send: CommandSender,
    locale: Locale,
) -> impl IntoView {
    let host = HostId((index + 1) as u8);
    let selected = output.map_or(status.active_host == Some(host), |output| {
        output.selected == ManagementOutputTarget::Ble(host)
    });
    let active = output.map_or(status.active_host == Some(host), |output| {
        output.active == Some(ManagementOutputTarget::Ble(host))
    });
    let ready = output.map_or(flags.connected, |output| {
        output.ready_ble_mask & (1 << index) != 0
    });
    let dual_s3 = output.is_some();
    let title = if name.is_empty() {
        format!("{} {}", text(locale, "接続先", "Destination"), host.0)
    } else {
        name
    };
    let select_send = send.clone();
    let rename_send = send.clone();
    let forget_send = send.clone();
    view! {
        <div class="row has-actions">
            <span class:active=active class="row-icon"><DestinationIcon/></span>
            <div class="row-copy"><strong>{title.clone()}</strong><small>{timing.map(|value| format!("{}s · 0x{:02x}", value.last_connected_seconds, value.last_disconnect_reason)).unwrap_or_else(|| format!("ID {}", host.0))}</small></div>
            <div class="row-meta"><span class=if ready { "state connected" } else if flags.connected { "state waiting" } else { "state" }>{if ready { text(locale, "準備完了", "Ready") } else if flags.connected { text(locale, "準備中", "Waiting") } else { text(locale, "切断中", "Disconnected") }}</span>{selected.then(|| view! { <span>{text(locale, "選択中", "Selected")}</span> })}</div>
            <div class="row-actions">
                <button class="secondary compact" disabled=move || busy.get() || !ready || selected on:click=move |_| select_send(select_route_command(DestinationRoute::Ble(host), dual_s3))>{if selected { text(locale, "選択中", "Selected") } else { text(locale, "選択", "Select") }}</button>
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

fn wired_destination_section(
    state: AppState,
    send: CommandSender,
    locale: Locale,
) -> impl IntoView {
    view! {
        {move || state.output_status.get().filter(|output| !output.wired_ready).map(|output| {
            let selected = output.selected == ManagementOutputTarget::Wired;
            let active = output.active == Some(ManagementOutputTarget::Wired);
            let ready = output.wired_ready;
            let select_send = send.clone();
            view! {
                <section class="section">
                    <div class="section-heading"><h2>{text(locale, "有線USB", "Wired USB")}</h2></div>
                    <div class="row-list">
                        <div class="row has-actions">
                            <span class:active=active class="row-icon"><DestinationIcon/></span>
                            <div class="row-copy"><strong>{text(locale, "有線USB", "Wired USB")}</strong><small>{text(locale, "Device S3からPCへUSB HIDとして出力", "USB HID output to the PC through Device S3")}</small></div>
                            <div class="row-meta"><span class=if ready { "state connected" } else { "state" }>{if ready { text(locale, "準備完了", "Ready") } else { text(locale, "未接続", "Unavailable") }}</span>{selected.then(|| view! { <span>{text(locale, "選択中", "Selected")}</span> })}</div>
                            <div class="row-actions"><button class="secondary compact" disabled=move || state.busy.get() || !ready || selected on:click=move |_| select_send(select_route_command(DestinationRoute::Wired, true))>{if selected { text(locale, "選択中", "Selected") } else { text(locale, "選択", "Select") }}</button></div>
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

    #[test]
    fn dual_destinations_use_output_target_commands() {
        assert_eq!(
            select_route_command(DestinationRoute::Wired, true),
            ManagementCommand::SelectOutputTarget(ManagementOutputTarget::Wired)
        );
        assert_eq!(
            select_route_command(DestinationRoute::Ble(HostId(2)), true),
            ManagementCommand::SelectOutputTarget(ManagementOutputTarget::Ble(HostId(2)))
        );
    }

    #[test]
    fn single_s3_ble_destination_keeps_legacy_select_command() {
        assert_eq!(
            select_route_command(DestinationRoute::Ble(HostId(3)), false),
            ManagementCommand::SelectHost(HostId(3))
        );
    }
}
