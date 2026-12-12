use std::path::PathBuf;

use hidshift::{
    key_mapping::HostPlatform,
    management::{
        ManagementOutputTarget, ManagementOutputTargetStatus, ManagementStatus,
        ManagementUsbPresentationKind,
    },
    output_target::OutputTargetAvailability,
};
use hidshift_manager_ui::{
    DestinationRoute, LocalComputer, LocalComputerIdentity, LocalComputerMetadata,
};
use serde::{Deserialize, Serialize};
use tauri::Manager;

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NativeConnectionKind {
    #[default]
    Searching,
    Usb,
    Bluetooth,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct NativePreferences {
    pub notifications_enabled: bool,
    pub notification_prompt_seen: bool,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct LocalComputerSnapshot {
    pub name: String,
    pub platform: u8,
    pub ble_host: Option<u8>,
    pub wired: bool,
}

impl From<&LocalComputer> for LocalComputerSnapshot {
    fn from(computer: &LocalComputer) -> Self {
        Self {
            name: computer.metadata.name.clone(),
            platform: computer.metadata.platform as u8,
            ble_host: computer.identity.ble_host.map(|host| host.0),
            wired: computer.identity.wired,
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct CompanionSnapshot {
    pub revision: u64,
    pub management_revision: u64,
    pub connection_revision: u64,
    pub status: Option<[u8; hidshift::management::MANAGEMENT_RESPONSE_LEN]>,
    pub upper_bonds: Option<[u8; hidshift::management::MANAGEMENT_RESPONSE_LEN]>,
    pub bond_state: Option<[u8; hidshift::management::MANAGEMENT_RESPONSE_LEN]>,
    pub output_status: Option<[u8; hidshift::management::MANAGEMENT_RESPONSE_LEN]>,
    pub host_names: [Option<String>; hidshift::ids::HOST_SLOT_COUNT],
    pub connection_kind: NativeConnectionKind,
    pub connection_label: String,
    pub computer: LocalComputerSnapshot,
    pub notifications_enabled: bool,
    pub notification_prompt_seen: bool,
    pub autostart_enabled: bool,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct LocalRoutePolicy {
    follows_this_computer: bool,
    last_active_wired_operation: Option<u32>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AutomaticRouteSwitch {
    pub route: DestinationRoute,
    pub notify_fallback: bool,
}

pub fn exclude_paused_ble_routes(
    mut output: ManagementOutputTargetStatus,
    status: ManagementStatus,
) -> ManagementOutputTargetStatus {
    for (index, host) in status.hosts.iter().enumerate() {
        if host.reconnect_paused {
            output.ready_ble_mask &= !(1 << index);
        }
    }
    output
}

impl LocalRoutePolicy {
    pub fn select_this_computer(&mut self) {
        self.follows_this_computer = true;
    }

    pub fn select_other(&mut self) {
        self.follows_this_computer = false;
    }

    pub fn reconcile(
        &mut self,
        output: ManagementOutputTargetStatus,
        local: LocalComputerIdentity,
    ) -> Option<AutomaticRouteSwitch> {
        if let Some(active) = output.active {
            if active != ManagementOutputTarget::Wired
                || output.effective_presentation != ManagementUsbPresentationKind::Fallback
            {
                self.last_active_wired_operation = None;
            } else if local.wired {
                self.last_active_wired_operation = Some(output.operation_id);
            }
        }
        if !self.follows_this_computer {
            return None;
        }
        match output.selected {
            ManagementOutputTarget::Wired => {
                // The Device S3 reports ConnectedNotReady while activating USB.
                // A missing local HID confirms loss if this same presentation
                // was already active before USB became unready.
                let usb_lost = output.availability == OutputTargetAvailability::ConnectedNotReady
                    && !local.wired
                    && self.last_active_wired_operation == Some(output.operation_id);
                if output.availability != OutputTargetAvailability::Unavailable && !usb_lost {
                    return None;
                }
                let host = local.ble_host?;
                let slot = host.validated().ok()?.get();
                let ready = output.ready_ble_mask & (1 << (slot - 1)) != 0;
                ready.then_some(AutomaticRouteSwitch {
                    route: DestinationRoute::Ble(host),
                    notify_fallback: self.last_active_wired_operation.is_some(),
                })
            }
            ManagementOutputTarget::Ble(host) if Some(host) == local.ble_host => {
                standard_wired_ready(output, local.wired).then_some(AutomaticRouteSwitch {
                    route: DestinationRoute::Wired,
                    notify_fallback: false,
                })
            }
            ManagementOutputTarget::Ble(_) => {
                if local.ble_host.is_some() {
                    self.select_other();
                }
                None
            }
        }
    }
}

pub fn standard_wired_ready(output: ManagementOutputTargetStatus, present: bool) -> bool {
    present
        && output.wired_ready
        && output.effective_presentation == ManagementUsbPresentationKind::Fallback
}

pub fn local_computer_metadata() -> LocalComputerMetadata {
    LocalComputerMetadata {
        name: hostname::get()
            .ok()
            .map(|value| value.to_string_lossy().trim().to_owned())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| "This computer".into()),
        platform: host_platform_for_target_os(std::env::consts::OS),
    }
}

pub const fn host_platform_for_target_os(target_os: &str) -> HostPlatform {
    match target_os.as_bytes() {
        b"windows" => HostPlatform::Windows,
        b"macos" => HostPlatform::MacOs,
        b"linux" => HostPlatform::Linux,
        _ => HostPlatform::Generic,
    }
}

pub fn firmware_host_name(name: &str) -> Option<hidshift::management::ManagementHostName> {
    let mut normalized = String::new();
    let mut replacing = false;
    for character in name.trim().chars() {
        if character.is_ascii_graphic() || character == ' ' {
            if normalized.len() >= hidshift::management::MANAGEMENT_HOST_NAME_LEN {
                break;
            }
            normalized.push(character);
            replacing = false;
        } else if !replacing && normalized.len() < hidshift::management::MANAGEMENT_HOST_NAME_LEN {
            normalized.push('-');
            replacing = true;
        }
    }
    let normalized = normalized.trim_matches([' ', '-']);
    if normalized.is_empty() {
        None
    } else {
        hidshift::management::ManagementHostName::from_ascii(normalized).ok()
    }
}

pub fn standard_wired_present() -> Result<bool, hidapi::HidError> {
    let api = hidapi::HidApi::new()?;
    Ok(api.device_list().any(|device| {
        matches!(device.bus_type(), hidapi::BusType::Usb)
            && device.vendor_id() == hidshift::fallback::FALLBACK_USB_VENDOR_ID
            && device.product_id() == hidshift::fallback::FALLBACK_USB_PRODUCT_ID
    }))
}

pub fn load_preferences(app: &tauri::AppHandle) -> NativePreferences {
    let Some(path) = preference_path(app) else {
        return NativePreferences::default();
    };
    std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

pub fn save_preferences(
    app: &tauri::AppHandle,
    preferences: &NativePreferences,
) -> Result<(), String> {
    let path = preference_path(app).ok_or("app config directory is unavailable")?;
    let parent = path.parent().ok_or("invalid app config path")?;
    std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    let bytes = serde_json::to_vec(preferences).map_err(|error| error.to_string())?;
    std::fs::write(path, bytes).map_err(|error| error.to_string())
}

fn preference_path(app: &tauri::AppHandle) -> Option<PathBuf> {
    app.path()
        .app_config_dir()
        .ok()
        .map(|directory| directory.join("companion-preferences.json"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use hidshift::ids::HostId;

    fn output_status(
        selected: ManagementOutputTarget,
        availability: OutputTargetAvailability,
        wired_ready: bool,
    ) -> ManagementOutputTargetStatus {
        ManagementOutputTargetStatus {
            selected,
            active: (availability == OutputTargetAvailability::Ready).then_some(selected),
            availability,
            wired_ready,
            ready_ble_mask: 1,
            effective_presentation: ManagementUsbPresentationKind::Fallback,
            mirror_configured: false,
            operation_id: 0,
        }
    }

    #[test]
    fn paused_host_cannot_be_selected_by_wired_fallback_with_stale_output_status() {
        let mut status = ManagementStatus::empty(4);
        let local = LocalComputerIdentity {
            ble_host: Some(HostId(1)),
            wired: false,
        };
        let stale_output = output_status(
            ManagementOutputTarget::Wired,
            OutputTargetAvailability::Unavailable,
            false,
        );
        let mut policy = LocalRoutePolicy::default();
        policy.select_this_computer();

        status.hosts[0].reconnect_paused = true;
        let output = exclude_paused_ble_routes(stale_output, status);
        assert_eq!(policy.reconcile(output, local), None);

        status.hosts[0].reconnect_paused = false;
        status.hosts[0].connected = true;
        let output = exclude_paused_ble_routes(stale_output, status);
        assert_eq!(
            policy.reconcile(output, local),
            Some(AutomaticRouteSwitch {
                route: DestinationRoute::Ble(HostId(1)),
                notify_fallback: false,
            })
        );
    }

    #[test]
    fn wired_activation_does_not_bounce_to_bluetooth_while_usb_is_enumerating() {
        use OutputTargetAvailability::{ConnectedNotReady, Ready};

        let host = HostId(1);
        let bluetooth = ManagementOutputTarget::Ble(host);
        let wired = ManagementOutputTarget::Wired;
        let mut local = LocalComputerIdentity {
            ble_host: Some(host),
            wired: true,
        };
        let mut policy = LocalRoutePolicy::default();
        policy.select_this_computer();

        assert_eq!(
            policy.reconcile(output_status(bluetooth, Ready, true), local),
            Some(AutomaticRouteSwitch {
                route: DestinationRoute::Wired,
                notify_fallback: false,
            })
        );
        // The Wired selection acknowledgement has no active route and
        // wired_ready is false until the Device S3 confirms its USB presentation.
        for _ in 0..3 {
            assert_eq!(
                policy.reconcile(output_status(wired, ConnectedNotReady, false), local),
                None
            );
        }
        local.wired = false;
        let mut pending = output_status(wired, ConnectedNotReady, false);
        pending.operation_id = 1;
        assert_eq!(policy.reconcile(pending, local), None);
        local.wired = true;
        assert_eq!(
            policy.reconcile(output_status(wired, Ready, true), local),
            None
        );
    }

    #[test]
    fn confirmed_wired_loss_falls_back_to_ready_local_bluetooth() {
        use OutputTargetAvailability::{ConnectedNotReady, Ready, Unavailable};

        let host = HostId(1);
        let wired = ManagementOutputTarget::Wired;
        let mut local = LocalComputerIdentity {
            ble_host: Some(host),
            wired: true,
        };
        let mut policy = LocalRoutePolicy::default();
        policy.select_this_computer();

        assert_eq!(
            policy.reconcile(output_status(wired, Ready, true), local),
            None
        );
        assert_eq!(
            policy.reconcile(output_status(wired, ConnectedNotReady, false), local),
            None
        );
        local.wired = false;
        let mut pending = output_status(wired, ConnectedNotReady, false);
        pending.operation_id = 1;
        assert_eq!(policy.reconcile(pending, local), None);

        pending.operation_id = 0;
        assert_eq!(
            policy.reconcile(pending, local),
            Some(AutomaticRouteSwitch {
                route: DestinationRoute::Ble(host),
                notify_fallback: true,
            })
        );
        let mut unavailable = output_status(wired, Unavailable, false);
        unavailable.ready_ble_mask = 0;
        assert_eq!(policy.reconcile(unavailable, local), None);
        unavailable.ready_ble_mask = 1;
        assert_eq!(
            policy.reconcile(unavailable, local),
            Some(AutomaticRouteSwitch {
                route: DestinationRoute::Ble(host),
                notify_fallback: true,
            })
        );
        assert_eq!(
            policy.reconcile(
                output_status(ManagementOutputTarget::Ble(host), Ready, false),
                local
            ),
            None
        );
    }

    #[test]
    fn reconnect_with_unknown_ble_identity_preserves_local_route_preference() {
        let mut policy = LocalRoutePolicy::default();
        policy.select_this_computer();
        let host = HostId(1);
        let output = output_status(
            ManagementOutputTarget::Ble(host),
            OutputTargetAvailability::Ready,
            true,
        );
        let mut local = LocalComputerIdentity {
            ble_host: None,
            wired: true,
        };
        assert_eq!(policy.reconcile(output, local), None);
        local.ble_host = Some(host);
        assert_eq!(
            policy.reconcile(output, local),
            Some(AutomaticRouteSwitch {
                route: DestinationRoute::Wired,
                notify_fallback: false,
            })
        );
    }

    #[test]
    fn selecting_another_computer_stops_automatic_routing() {
        let mut policy = LocalRoutePolicy::default();
        policy.select_this_computer();
        policy.select_other();
        assert_eq!(
            policy.reconcile(
                output_status(
                    ManagementOutputTarget::Ble(HostId(1)),
                    OutputTargetAvailability::Ready,
                    true
                ),
                LocalComputerIdentity {
                    ble_host: Some(HostId(1)),
                    wired: true
                },
            ),
            None
        );
    }

    #[test]
    fn firmware_selection_of_another_computer_overrides_follow_mode() {
        let mut policy = LocalRoutePolicy::default();
        policy.select_this_computer();
        let local = LocalComputerIdentity {
            ble_host: Some(HostId(1)),
            wired: true,
        };

        assert_eq!(
            policy.reconcile(
                output_status(
                    ManagementOutputTarget::Ble(HostId(3)),
                    OutputTargetAvailability::Ready,
                    true
                ),
                local,
            ),
            None
        );
        assert_eq!(
            policy.reconcile(
                output_status(
                    ManagementOutputTarget::Ble(HostId(1)),
                    OutputTargetAvailability::Ready,
                    true
                ),
                local,
            ),
            None
        );
    }

    #[test]
    fn target_os_is_normalized_to_firmware_platform() {
        assert_eq!(host_platform_for_target_os("macos"), HostPlatform::MacOs);
        assert_eq!(
            host_platform_for_target_os("windows"),
            HostPlatform::Windows
        );
        assert_eq!(host_platform_for_target_os("linux"), HostPlatform::Linux);
        assert_eq!(
            host_platform_for_target_os("freebsd"),
            HostPlatform::Generic
        );
    }

    #[test]
    fn firmware_name_is_bounded_ascii_without_erasing_manual_intent() {
        assert_eq!(
            firmware_host_name("desktop-long-name").unwrap().as_bytes(),
            b"desktop-long"
        );
        assert_eq!(firmware_host_name("PC-日本").unwrap().as_bytes(), b"PC");
        assert!(firmware_host_name("日本").is_none());
    }
}

mod computer_sync;
pub use computer_sync::{ComputerSync, ComputerSyncContext};
