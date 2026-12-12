#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod companion_actor;
mod native_bluetooth;
mod native_hid;
mod native_notification;
mod native_state;
mod native_tray;

use companion_actor::{ActorCommand, CompanionActor, ConnectedTransport};
use hidshift::{
    ids::HostId,
    management::{ManagementCommand, ManagementResponse, ManagementResult},
};
use hidshift_manager_ui::DestinationRoute;
use native_state::CompanionSnapshot;
use tauri::menu::{Menu, MenuItem};
use tauri::tray::TrayIconBuilder;
use tauri::{Manager, RunEvent, WindowEvent};
use tauri_plugin_autostart::ManagerExt;
use tauri_plugin_notification::NotificationExt;

#[derive(Clone)]
struct CompanionHandle(tokio::sync::mpsc::Sender<ActorCommand>);

impl CompanionHandle {
    async fn request(
        &self,
        command: ManagementCommand,
        fresh: bool,
        connection_revision: u64,
    ) -> Result<ManagementResponse, String> {
        let (reply, receive) = tokio::sync::oneshot::channel();
        self.0
            .send(ActorCommand::Request {
                command,
                fresh,
                connection_revision,
                reply,
            })
            .await
            .map_err(|_| "companion stopped".to_string())?;
        receive.await.map_err(|_| "companion stopped".to_string())?
    }

    async fn request_host_connection(
        &self,
        command: ManagementCommand,
        connection_revision: u64,
    ) -> Result<(), String> {
        let response = self.request(command, true, connection_revision).await?;
        match response.result {
            ManagementResult::Ok => Ok(()),
            result => Err(format!("{result:?}")),
        }
    }
}

#[tauri::command]
async fn connect_hidshift(
    state: tauri::State<'_, CompanionHandle>,
) -> Result<ConnectedTransport, String> {
    let (send, receive) = tokio::sync::oneshot::channel();
    state
        .0
        .send(ActorCommand::Connect(send))
        .await
        .map_err(|_| "companion stopped".to_string())?;
    receive.await.map_err(|_| "companion stopped".to_string())?
}

#[tauri::command]
async fn management_request(
    state: tauri::State<'_, CompanionHandle>,
    request: Vec<u8>,
    fresh: Option<bool>,
    connection_revision: u64,
) -> Result<Vec<u8>, String> {
    let request = hidshift::management::ManagementRequest::decode(&request)
        .map_err(|error| format!("{error:?}"))?;
    let mut response = state
        .request(request.command, fresh.unwrap_or(true), connection_revision)
        .await?;
    response.request_id = request.request_id;
    Ok(response.encode().to_vec())
}

#[tauri::command]
async fn connect_host(
    state: tauri::State<'_, CompanionHandle>,
    host_id: u8,
    connection_revision: u64,
) -> Result<(), String> {
    state
        .request_host_connection(
            ManagementCommand::ConnectHost(HostId(host_id)),
            connection_revision,
        )
        .await
}

#[tauri::command]
async fn disconnect_host(
    state: tauri::State<'_, CompanionHandle>,
    host_id: u8,
    connection_revision: u64,
) -> Result<(), String> {
    state
        .request_host_connection(
            ManagementCommand::DisconnectHost(HostId(host_id)),
            connection_revision,
        )
        .await
}

#[tauri::command]
async fn companion_snapshot(
    state: tauri::State<'_, CompanionHandle>,
) -> Result<CompanionSnapshot, String> {
    let (send, receive) = tokio::sync::oneshot::channel();
    state
        .0
        .send(ActorCommand::Snapshot(send))
        .await
        .map_err(|_| "companion stopped".to_string())?;
    receive.await.map_err(|_| "companion stopped".to_string())
}

#[tauri::command]
async fn set_notifications_enabled(
    app: tauri::AppHandle,
    state: tauri::State<'_, CompanionHandle>,
    enabled: bool,
) -> Result<CompanionSnapshot, String> {
    if enabled {
        let permission = app
            .notification()
            .request_permission()
            .map_err(|error| error.to_string())?;
        if permission != tauri::plugin::PermissionState::Granted {
            return Err("notification permission was not granted".into());
        }
    }
    let (send, receive) = tokio::sync::oneshot::channel();
    state
        .0
        .send(ActorCommand::SetNotifications {
            enabled,
            reply: send,
        })
        .await
        .map_err(|_| "companion stopped".to_string())?;
    receive.await.map_err(|_| "companion stopped".to_string())?
}

#[tauri::command]
fn set_autostart(
    app: tauri::AppHandle,
    state: tauri::State<'_, CompanionHandle>,
    enabled: bool,
) -> Result<(), String> {
    let autostart = app.autolaunch();
    if enabled {
        autostart.enable()
    } else {
        autostart.disable()
    }
    .map_err(|error| error.to_string())?;
    state
        .0
        .try_send(ActorCommand::SetAutostartState(enabled))
        .map_err(|_| "companion stopped".to_string())
}

fn main() {
    let app = tauri::Builder::default()
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_autostart::Builder::new().build())
        .setup(|app| {
            let (sender, receiver) = tokio::sync::mpsc::channel(32);
            app.manage(CompanionHandle(sender.clone()));
            tauri::async_runtime::spawn(CompanionActor::new(app.handle().clone(), receiver).run());
            tauri::async_runtime::spawn(async move {
                let (reply, _result) = tokio::sync::oneshot::channel();
                let _ = sender.send(ActorCommand::Connect(reply)).await;
            });

            let searching = MenuItem::with_id(
                app,
                "connection-status",
                "HIDShiftを検索中",
                false,
                None::<&str>,
            )?;
            let show = MenuItem::with_id(app, "show", "HIDShiftを開く", true, None::<&str>)?;
            let quit = MenuItem::with_id(app, "quit", "終了", true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&searching, &show, &quit])?;
            let tray = TrayIconBuilder::with_id("main");
            let tray = if let Some(icon) = app.default_window_icon() {
                tray.icon(icon.clone())
            } else {
                tray
            };
            tray.menu(&menu)
                .on_menu_event(|app, event| match event.id.as_ref() {
                    "show" => {
                        if let Some(window) = app.get_webview_window("main") {
                            let _ = window.show();
                            let _ = window.set_focus();
                        }
                    }
                    "quit" => app.exit(0),
                    "target-this-computer" => {
                        if let Some(state) = app.try_state::<CompanionHandle>() {
                            let _ = state.0.try_send(ActorCommand::SelectThisComputer);
                        }
                    }
                    "target-wired" => {
                        if let Some(state) = app.try_state::<CompanionHandle>() {
                            let _ = state
                                .0
                                .try_send(ActorCommand::SelectDestination(DestinationRoute::Wired));
                        }
                    }
                    id if id.starts_with("target-ble-") => {
                        if let Ok(slot) = id["target-ble-".len()..].parse::<u8>()
                            && let Some(state) = app.try_state::<CompanionHandle>()
                        {
                            let _ = state.0.try_send(ActorCommand::SelectDestination(
                                DestinationRoute::Ble(HostId(slot)),
                            ));
                        }
                    }
                    id => {
                        if let Some((command, revision)) = native_tray::host_connection_command(id)
                            && let Some(state) = app.try_state::<CompanionHandle>()
                        {
                            let handle = state.inner().clone();
                            tauri::async_runtime::spawn(async move {
                                if let Err(error) =
                                    handle.request_host_connection(command, revision).await
                                {
                                    eprintln!("management request {command:?}: {error}");
                                }
                            });
                        }
                    }
                })
                .build(app)?;
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            connect_hidshift,
            connect_host,
            disconnect_host,
            management_request,
            companion_snapshot,
            set_notifications_enabled,
            set_autostart,
        ])
        .build(tauri::generate_context!())
        .expect("failed to build HIDShift Companion");

    app.run(|handle, event| match event {
        RunEvent::WindowEvent {
            label,
            event: WindowEvent::CloseRequested { api, .. },
            ..
        } if label == "main" => {
            api.prevent_close();
            if let Some(window) = handle.get_webview_window("main") {
                let _ = window.hide();
            }
        }
        RunEvent::ExitRequested { .. } => {
            if let Some(state) = handle.try_state::<CompanionHandle>() {
                let _ = state.0.try_send(ActorCommand::Shutdown);
            }
        }
        _ => {}
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn host_connection_actions_dispatch_fresh_requests_and_report_firmware_errors() {
        let (sender, mut receiver) = tokio::sync::mpsc::channel(1);
        let handle = CompanionHandle(sender);
        for (command, result) in [
            (
                ManagementCommand::DisconnectHost(HostId(2)),
                ManagementResult::Ok,
            ),
            (
                ManagementCommand::ConnectHost(HostId(2)),
                ManagementResult::HostNotFound,
            ),
        ] {
            let (requested, ()) =
                tokio::join!(handle.request_host_connection(command, 12), async {
                    let Some(ActorCommand::Request {
                        command: sent,
                        fresh,
                        connection_revision,
                        reply,
                    }) = receiver.recv().await
                    else {
                        panic!("expected a management request");
                    };
                    assert_eq!(sent, command);
                    assert!(fresh);
                    assert_eq!(connection_revision, 12);
                    reply
                        .send(Ok(ManagementResponse {
                            request_id: 0,
                            result,
                            payload: hidshift::management::ManagementResponsePayload::None,
                        }))
                        .unwrap();
                });
            if result == ManagementResult::Ok {
                assert_eq!(requested, Ok(()));
            } else {
                assert_eq!(requested, Err("HostNotFound".into()));
            }
        }
    }
}
