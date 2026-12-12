use hidshift::{
    ids::HostId,
    management::{
        MANAGEMENT_HOST_NAME_LEN, ManagementCommand, ManagementHostName, ManagementHostStatus,
        ManagementOutputTarget, ManagementProtocolError, ManagementStatus,
    },
    output_target::{OutputTarget, OutputTargetAvailability},
    settings::SettingTarget,
};
use hidshift_client::host_index;
use hidshift_manager_ui::{
    DestinationRoute, ready_routes, select_destination_command as select_route_command,
};
use leptos::prelude::*;
use leptos::{ev, html};

use super::host_connection::{ConnectionState, connection_button, ready_output, unready_hosts};
use crate::app::{
    BluetoothRouteIcon, CommandSender, DestinationIcon, UsbRouteIcon, host_name, local_computer,
    text, this_computer_title,
};
use crate::settings_ui::SettingsDisclosure;
use crate::state::{AppState, Locale};

pub(crate) fn destinations_page(state: AppState, send: CommandSender) -> impl IntoView {
    let locale = state.locale.get();
    let rename = HostRename {
        draft: RwSignal::new(None),
        names: state.names,
        busy: state.busy,
        locale,
    };
    let status = state.status;
    Effect::new(move |_| {
        let status = status.get();
        let slot = rename
            .draft
            .with_untracked(|draft| draft.as_ref().and_then(|draft| host_index(draft.host)));
        if let Some(index) = slot
            && !status.is_some_and(|status| status.hosts[index].known)
        {
            rename.draft.set(None);
        }
    });
    let pairing = Memo::new(move |_| pairing_availability(status.get()));
    let cancel_send = send.clone();
    let wired_state = state.clone();
    let route_state = state.clone();
    let route_send = send.clone();
    let registered_state = state.clone();
    let registered_send = send.clone();
    view! {
        <div class="page-header">
            <div><h1>{text(locale, "接続先", "Destinations")}</h1><p>{text(locale, "入力を送るPCやスマートフォンを選択・登録します。切断しても登録は保持されます。", "Select and register computers or phones. Registration remains after disconnecting.")}</p>
                {move || (pairing.get() == PairingAvailability::Full).then(|| view! {
                    <p role="status">{text(locale, "登録数が上限に達しました。追加するには、不要な接続先の登録を解除してください。", "All slots are full. Forget an unused destination to add another.")}</p>
                })}
            </div>
            <div class="page-actions">
                <button disabled=move || state.busy.get() || !matches!(pairing.get(), PairingAvailability::Available(_)) on:click={
                    let send = send.clone();
                    move |_| {
                        if let PairingAvailability::Available(host) = pairing.get_untracked() {
                            send(ManagementCommand::StartPairing(host));
                        }
                    }
                }>{text(locale, "接続先を追加", "Add destination")}</button>
                <button class="secondary" disabled=move || state.busy.get() || state.status.get().and_then(|status| status.pairing_host).is_none() on:click=move |_| cancel_send(ManagementCommand::CancelPairing)>{text(locale, "中止", "Cancel")}</button>
            </div>
        </div>
        {move || wired_destination_section(wired_state.clone(), locale)}
        <section class="section">
            <div class="section-heading"><h2>{text(locale, "送信可能な経路", "Ready routes")}</h2></div>
            <div class="row-list">{move || destination_route_rows(route_state.clone(), route_send.clone(), rename, locale)}</div>
        </section>
        <section class="section">
            <div class="section-heading"><h2>{text(locale, "登録済み", "Registered")}</h2></div>
            <div class="row-list">{move || registered_destination_rows(registered_state.clone(), registered_send.clone(), rename, locale)}</div>
        </section>
        {destination_settings(state, locale)}
    }
}

fn destination_route_rows(
    state: AppState,
    send: CommandSender,
    rename: HostRename,
    locale: Locale,
) -> impl IntoView {
    let Some(status) = state.status.get() else {
        return view! { <div class="empty-row">{text(locale, "HIDShiftへ接続してください", "Connect to HIDShift")}</div> }.into_any();
    };
    let Some(output) = state.output_status.get() else {
        return view! { <div class="empty-row">{text(locale, "出力状態を確認中", "Waiting for output status")}</div> }.into_any();
    };
    let local = local_computer(&state);
    let names = state.names.get();
    let routes = ready_routes(status, ready_output(status, output), &names, local.as_ref());
    if routes.is_empty() {
        return view! { <div class="empty-row">{text(locale, "送信可能な経路はありません", "No ready routes")}</div> }.into_any();
    }

    routes
        .into_iter()
        .map(|route_view| {
            let route = route_view.route;
            let command = select_route_command(route);
            let ble_slot = match route {
                DestinationRoute::Ble(host) => host_index(host).map(|index| (host, index)),
                DestinationRoute::Wired => None,
            };
            let title = if route_view.this_computer {
                let name = ble_slot
                    .map(|(_, index)| names[index].as_str())
                    .filter(|name| !name.is_empty())
                    .unwrap_or(&route_view.name);
                this_computer_title(name, locale)
            } else {
                match route {
                    DestinationRoute::Wired => text(locale, "有線USB", "Wired USB").into(),
                    DestinationRoute::Ble(host) => host_name(host, &names, locale),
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
            let connection = ble_slot.map(|(host, index)| {
                connection_button(host, status.hosts[index], busy, send.clone(), locale)
            });
            let rename_host = ble_slot
                .filter(|&(_, index)| status.hosts[index].known)
                .map(|(host, _)| host);
            let editor = rename_host.map(|host| rename.editor(host, send.clone()));
            view! {
                <div class="row has-actions" class:editing-name=move || rename_host.is_some_and(|host| rename.is_editing(host))>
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
                        {rename_host.map(|host| rename.button(host))}
                    </div>
                    {editor}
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
    rename: HostRename,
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
    let served_by_wire = state.wired_host().filter(|_| {
        output.is_some_and(|value| value.active == Some(ManagementOutputTarget::Wired))
    });
    let rows = unready_hosts(status, output.map_or(0, |value| value.ready_ble_mask))
        .map(|(index, flags)| {
            let host = HostId((index + 1) as u8);
            destination_row(
                host,
                flags,
                output.is_some_and(|value| value.selected == ManagementOutputTarget::Ble(host)),
                served_by_wire == Some(host),
                host_name(host, &names, locale),
                timings[index],
                send.clone(),
                rename,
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
    host: HostId,
    flags: ManagementHostStatus,
    selected: bool,
    served_by_wire: bool,
    title: String,
    timing: Option<hidshift::management::ManagementHostTiming>,
    send: CommandSender,
    rename: HostRename,
    locale: Locale,
) -> impl IntoView {
    let forget_send = send.clone();
    let editor = rename.editor(host, send.clone());
    let busy = rename.busy;
    view! {
        <div class="row has-actions" class:editing-name=move || rename.is_editing(host)>
            <span class="row-icon"><DestinationIcon/></span>
            <div class="row-copy"><strong>{title}</strong><small>{timing.map(|value| format!("{}s · 0x{:02x}", value.last_connected_seconds, value.last_disconnect_reason)).unwrap_or_else(|| format!("ID {}", host.0))}</small></div>
            <div class="row-meta">{ConnectionState::for_unready_host(flags).badge(locale)}{selected.then(|| view! { <span>{text(locale, "選択中", "Selected")}</span> })}</div>
            <div class="row-actions">
                {(!served_by_wire && flags.bonded && !flags.connected && !flags.reconnect_paused).then(|| {
                    let select=send.clone();
                    view! { <button class="secondary compact" disabled=move || busy.get() on:click=move |_| {
                        select(if selected {ManagementCommand::ConnectHost(host)} else {select_route_command(DestinationRoute::Ble(host))});
                    }>{if selected {text(locale,"接続","Connect")} else {text(locale,"選択","Select")}}</button> }
                })}
                {served_by_wire.then(|| view! { <span>{text(locale, "有線を使用中", "Using Wired")}</span> })}
                {connection_button(host, flags, busy, send, locale)}
                {rename.button(host)}
                <button class="danger compact" disabled=move || busy.get() on:click=move |_| {
                    let confirmed = web_sys::window().and_then(|window| window.confirm_with_message(text(locale, "この接続先の登録を解除しますか？", "Forget this destination?")).ok()).unwrap_or(false);
                    if confirmed { forget_send(ManagementCommand::ForgetHost(host)); }
                }>{text(locale, "登録解除", "Forget")}</button>
            </div>
            {editor}
        </div>
    }
}

#[derive(Clone, Copy)]
struct HostRename {
    draft: RwSignal<Option<RenameDraft>>,
    names: RwSignal<[String; hidshift::ids::HOST_SLOT_COUNT]>,
    busy: RwSignal<bool>,
    locale: Locale,
}

struct RenameDraft {
    host: HostId,
    value: String,
    invalid: bool,
}

impl HostRename {
    fn is_editing(self, host: HostId) -> bool {
        self.draft
            .with(|draft| draft.as_ref().is_some_and(|draft| draft.host == host))
    }

    fn button(self, host: HostId) -> impl IntoView {
        let input_id = rename_input_id(host);
        view! {
            <button type="button" class="quiet compact"
                aria-expanded=move || self.is_editing(host).to_string()
                aria-controls=input_id
                disabled=move || self.busy.get() || self.is_editing(host)
                on:click=move |_| {
                    let Some(index) = host_index(host) else { return; };
                    let value = self.names.with_untracked(|names| names[index].clone());
                    self.draft.set(Some(RenameDraft { host, value, invalid: false }));
                }>{text(self.locale, "名前", "Rename")}</button>
        }
    }

    fn editor(self, host: HostId, send: CommandSender) -> impl IntoView {
        view! {
            <Show when=move || self.is_editing(host)>
                {
                    let send = send.clone();
                    let input = NodeRef::<html::Input>::new();
                    input.on_load(|input| { let _ = input.focus(); });
                    let input_id = rename_input_id(host);
                    let error_id = format!("{input_id}-error");
                    let invalid = move || self.draft.with(|draft| draft.as_ref().is_some_and(|draft| draft.invalid));
                    let error_description = error_id.clone();
                    view! {
                        <form class="rename-form" on:submit=move |event: ev::SubmitEvent| {
                            event.prevent_default();
                            if self.busy.get_untracked() { return; }
                            let Some(input) = input.get_untracked() else { return; };
                            match rename_command(host, &input.value()) {
                                Ok(command) => {
                                    self.draft.set(None);
                                    send(command);
                                }
                                Err(_) => {
                                    self.draft.update(|draft| {
                                        if let Some(draft) = draft { draft.invalid = true; }
                                    });
                                    let _ = input.focus();
                                }
                            }
                        } on:keydown=move |event: ev::KeyboardEvent| {
                            if event.key() == "Escape" && !event.is_composing() {
                                event.prevent_default();
                                self.draft.set(None);
                            }
                        }>
                            <input type="text" id=input_id node_ref=input maxlength=MANAGEMENT_HOST_NAME_LEN
                                aria-label=text(self.locale, "表示名", "Display name")
                                aria-invalid=move || invalid().to_string()
                                aria-describedby=move || invalid().then(|| error_description.clone())
                                prop:value=self.draft.with_untracked(|draft| draft.as_ref().map(|draft| draft.value.clone()).unwrap_or_default())
                                on:input=move |event| self.draft.update(|draft| {
                                    if let Some(draft) = draft {
                                        draft.value = event_target_value(&event);
                                        draft.invalid = false;
                                    }
                                })/>
                            <button type="submit" class="compact" disabled=move || self.busy.get()>{text(self.locale, "保存", "Save")}</button>
                            <button type="button" class="secondary compact" on:click=move |_| self.draft.set(None)>{text(self.locale, "キャンセル", "Cancel")}</button>
                            {move || invalid().then(|| view! {
                                <p class="rename-error" id=error_id.clone() role="alert">{text(self.locale, "半角英数字・記号12文字以内で入力してください", "Use up to 12 printable ASCII characters")}</p>
                            })}
                        </form>
                    }
                }
            </Show>
        }
    }
}

fn rename_input_id(host: HostId) -> String {
    format!("destination-name-{}", host.0)
}

fn rename_command(
    host_id: HostId,
    value: &str,
) -> Result<ManagementCommand, ManagementProtocolError> {
    let value = value.trim();
    if value.is_empty() {
        return Err(ManagementProtocolError::InvalidArgument);
    }
    let name = ManagementHostName::from_ascii(value)?;
    Ok(ManagementCommand::SetHostName { host_id, name })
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PairingAvailability {
    Unavailable,
    Full,
    Available(HostId),
}

fn pairing_availability(status: Option<ManagementStatus>) -> PairingAvailability {
    let Some(status) = status else {
        return PairingAvailability::Unavailable;
    };
    if status.pairing_host.is_some() || status.host_count == 0 {
        return PairingAvailability::Unavailable;
    }
    status
        .hosts
        .iter()
        .take(usize::from(status.host_count))
        .position(|host| !host.bonded)
        .map_or(PairingAvailability::Full, |index| {
            PairingAvailability::Available(HostId(index as u8 + 1))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rename_command_preserves_printable_ascii_and_trims_edges() {
        for (input, expected) in [
            ("Desk PC #12!", "Desk PC #12!"),
            (" \tDesk PC\n", "Desk PC"),
        ] {
            assert_eq!(
                rename_command(HostId(2), input),
                Ok(ManagementCommand::SetHostName {
                    host_id: HostId(2),
                    name: ManagementHostName::from_ascii(expected).unwrap(),
                })
            );
        }
    }

    #[test]
    fn rename_command_rejects_invalid_names() {
        for input in ["1234567890123", "作業PC", "Desk\tPC", "", " \t "] {
            assert!(rename_command(HostId(1), input).is_err(), "{input:?}");
        }
    }

    #[test]
    fn pairing_requires_status_and_no_active_pairing() {
        assert_eq!(pairing_availability(None), PairingAvailability::Unavailable);
        let mut status = ManagementStatus::empty(4);
        status.pairing_host = Some(HostId(2));
        assert_eq!(
            pairing_availability(Some(status)),
            PairingAvailability::Unavailable
        );
    }

    #[test]
    fn empty_slot_selection_uses_first_available_slot() {
        let mut status = ManagementStatus::empty(4);
        status.hosts[0].bonded = true;
        status.hosts[1].bonded = true;
        assert_eq!(
            pairing_availability(Some(status)),
            PairingAvailability::Available(HostId(3))
        );
    }

    #[test]
    fn pairing_can_reuse_a_known_slot_without_a_bond() {
        let mut status = ManagementStatus::empty(2);
        for slot in &mut status.hosts[..2] {
            slot.known = true;
            slot.bonded = true;
        }
        assert_eq!(
            pairing_availability(Some(status)),
            PairingAvailability::Full
        );
        status.hosts[1].bonded = false;
        assert_eq!(
            pairing_availability(Some(status)),
            PairingAvailability::Available(HostId(2))
        );
    }
}
