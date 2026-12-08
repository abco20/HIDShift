use hidshift::{
    HOST_SLOT_MIN, HostId, ManagementCommand, ManagementOutputTargetStatus, ManagementStatus,
};
use hidshift_manager_ui::{DestinationId, DestinationRoute, LocalComputer, ready_destinations};
use tauri::menu::{Menu, MenuItem, Submenu};

use crate::native_state::exclude_paused_ble_routes;

pub struct TraySnapshot<'a> {
    pub connection_label: Option<&'a str>,
    pub connection_revision: u64,
    pub status: Option<ManagementStatus>,
    pub output: Option<ManagementOutputTargetStatus>,
    pub host_names: &'a [Option<String>; 4],
    pub computer: &'a LocalComputer,
}

pub fn update(app: &tauri::AppHandle, state: TraySnapshot<'_>) {
    let Some(tray) = app.tray_by_id("main") else {
        return;
    };
    let Ok(menu) = Menu::new(app) else { return };
    let status_text = state
        .connection_label
        .map(|label| format!("接続済み · {label}"))
        .unwrap_or_else(|| "HIDShiftを検索中".into());
    append_item(app, &menu, "connection-status", status_text, false);

    if let Some((status, output)) = state.status.zip(state.output) {
        let names =
            core::array::from_fn(|index| state.host_names[index].clone().unwrap_or_default());
        let output = exclude_paused_ble_routes(output, status);
        for destination in ready_destinations(status, output, &names, Some(state.computer)) {
            let (id, route) = match destination.id {
                DestinationId::ThisComputer => {
                    ("target-this-computer".into(), destination.preferred_route())
                }
                DestinationId::Wired => ("target-wired".into(), Some(DestinationRoute::Wired)),
                DestinationId::Ble(host) => (
                    format!("target-ble-{}", host.0),
                    Some(DestinationRoute::Ble(host)),
                ),
            };
            let Some(route) = route else { continue };
            let route_text = match destination.active_route {
                Some(DestinationRoute::Wired) => "USB",
                Some(DestinationRoute::Ble(_)) => "Bluetooth",
                None if destination.wired => "USB",
                None => "Bluetooth",
            };
            let selected = if destination.selected { "✓ " } else { "" };
            let text = if destination.this_computer {
                format!("{selected}このPC · {} ({route_text})", destination.name)
            } else if matches!(route, DestinationRoute::Wired) {
                format!("{selected}有線USB")
            } else {
                let label = if destination.name.is_empty() {
                    "接続先"
                } else {
                    &destination.name
                };
                format!("{selected}{label} ({route_text})")
            };
            append_item(app, &menu, id, text, !destination.selected);
        }
    }
    if let Some(status) = state.status {
        let items = host_connection_items(status, state.host_names, state.connection_revision);
        if !items.is_empty()
            && let Ok(submenu) = Submenu::new(app, "Bluetooth接続", true)
        {
            for (id, text) in items {
                if let Ok(item) = MenuItem::with_id(app, id, text, true, None::<&str>) {
                    let _ = submenu.append(&item);
                }
            }
            let _ = menu.append(&submenu);
        }
    }
    append_item(app, &menu, "show", "HIDShiftを開く", true);
    append_item(app, &menu, "quit", "終了", true);
    let _ = tray.set_menu(Some(menu));
}

fn host_connection_items(
    status: ManagementStatus,
    names: &[Option<String>; 4],
    connection_revision: u64,
) -> Vec<(String, String)> {
    status
        .hosts
        .iter()
        .take(usize::from(status.host_count))
        .zip(names)
        .enumerate()
        .filter(|(_, (host, _))| host.bonded)
        .map(|(index, (host, name))| {
            let slot = index as u8 + HOST_SLOT_MIN;
            let (action, label, state) = if host.reconnect_paused {
                ("connect", "接続", "再接続停止中")
            } else if host.connected {
                ("disconnect", "切断", "接続済み")
            } else {
                ("disconnect", "再接続を停止", "待機中")
            };
            let fallback = format!("スロット {slot}");
            let name = name
                .as_deref()
                .filter(|name| !name.is_empty())
                .unwrap_or(&fallback);
            (
                format!("host-{action}-{slot}-{connection_revision}"),
                format!("{name} ({state}) · {label}"),
            )
        })
        .collect()
}

pub fn host_connection_command(id: &str) -> Option<(ManagementCommand, u64)> {
    let (action, host_and_revision) = id.strip_prefix("host-")?.split_once('-')?;
    let (slot, revision) = host_and_revision.split_once('-')?;
    let host = HostId(slot.parse().ok()?);
    host.validated().ok()?;
    let command = match action {
        "connect" => ManagementCommand::ConnectHost(host),
        "disconnect" => ManagementCommand::DisconnectHost(host),
        _ => return None,
    };
    Some((command, revision.parse().ok()?))
}

fn append_item(
    app: &tauri::AppHandle,
    menu: &Menu<tauri::Wry>,
    id: impl Into<tauri::menu::MenuId>,
    text: impl AsRef<str>,
    enabled: bool,
) {
    if let Ok(item) = MenuItem::with_id(app, id, text.as_ref(), enabled, None::<&str>) {
        let _ = menu.append(&item);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bonded_hosts_show_their_state_and_dispatch_the_matching_action() {
        let mut status = ManagementStatus::empty(4);
        for host in &mut status.hosts[..3] {
            host.known = true;
            host.bonded = true;
        }
        status.hosts[0].connected = true;
        status.hosts[1].reconnect_paused = true;
        status.hosts[3].known = true;
        let names = [
            Some("Laptop".into()),
            Some("Tablet".into()),
            Some(String::new()),
            None,
        ];
        let items = host_connection_items(status, &names, 12);

        assert_eq!(items.len(), 3);
        for ((id, label), (expected_label, expected_command)) in items.iter().zip([
            (
                "Laptop (接続済み) · 切断",
                ManagementCommand::DisconnectHost(HostId(1)),
            ),
            (
                "Tablet (再接続停止中) · 接続",
                ManagementCommand::ConnectHost(HostId(2)),
            ),
            (
                "スロット 3 (待機中) · 再接続を停止",
                ManagementCommand::DisconnectHost(HostId(3)),
            ),
        ]) {
            assert_eq!(label, expected_label);
            assert_eq!(host_connection_command(id), Some((expected_command, 12)));
        }

        status.host_count = 2;
        assert_eq!(host_connection_items(status, &names, 12), items[..2]);
    }

    #[test]
    fn host_actions_reject_invalid_ids() {
        for id in [
            "target-ble-1",
            "host-forget-1-12",
            "host-connect-0-12",
            "host-disconnect-5-12",
            "host-connect-1-x",
        ] {
            assert_eq!(host_connection_command(id), None);
        }
    }
}
