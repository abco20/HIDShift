use std::error::Error;

use hidshift::{
    ids::HostId,
    management::{
        ManagementCommand, ManagementOutputTarget, ManagementResponse, ManagementResponsePayload,
        ManagementResult, ManagementSetting,
    },
    output_target::MirrorCandidateId,
    settings::{SettingTarget, setting_by_key},
};

use crate::cli::{Arguments, CliCommand};
use crate::settings::{list_settings, setting_command, unknown_setting_message};
use crate::transport::{ManagementTransport, ensure_ok, request};

pub(super) async fn run_json(arguments: Arguments) -> Result<(), Box<dyn Error>> {
    let mut transport = ManagementTransport::new(arguments.transport);
    let data = match arguments.command {
        CliCommand::Request(command) => {
            let response = request(&mut transport, command).await?;
            ensure_ok(response)?;
            response_json(response)
        }
        CliCommand::Diagnostics => {
            let response = request(&mut transport, ManagementCommand::GetDiagnostics).await?;
            ensure_ok(response)?;
            response_json(response)
        }
        CliCommand::Devices => devices_json(&mut transport).await?,
        CliCommand::History => history_json(&mut transport).await?,
        CliCommand::MirrorList => mirror_json(&mut transport).await?,
        CliCommand::SettingsList => settings_json(&mut transport).await?,
        CliCommand::SettingDescribe { key } => {
            let descriptor = setting_by_key(&key).ok_or_else(|| unknown_setting_message(&key))?;
            serde_json::json!({
                "key": descriptor.key,
                "id": descriptor.id as u16,
                "scope": format!("{:?}", descriptor.scope).to_lowercase(),
                "kind": format!("{:?}", descriptor.kind).to_lowercase(),
                "default": descriptor.default,
                "min": descriptor.min,
                "max": descriptor.max,
                "step": descriptor.step,
                "restart_required": descriptor.restart_required,
            })
        }
        CliCommand::SettingGet {
            key,
            input,
            destination,
        } => {
            let response = request(
                &mut transport,
                setting_command(&key, input, destination.as_deref(), None)?,
            )
            .await?;
            ensure_ok(response)?;
            response_json(response)
        }
        CliCommand::SettingSet {
            key,
            input,
            destination,
            value,
        } => {
            let response = request(
                &mut transport,
                setting_command(&key, input, destination.as_deref(), Some(value))?,
            )
            .await?;
            ensure_ok(response)?;
            response_json(response)
        }
        CliCommand::Destinations => destinations_json(&mut transport).await?,
        CliCommand::Overview => serde_json::json!({
            "status": response_json(request(&mut transport, ManagementCommand::GetStatus).await?),
            "inputs": devices_json(&mut transport).await?,
            "diagnostics": response_json(request(&mut transport, ManagementCommand::GetDiagnostics).await?),
            "events": history_json(&mut transport).await?,
        }),
    };
    println!(
        "{}",
        serde_json::to_string_pretty(&serde_json::json!({
            "schema_version": 1,
            "data": data,
        }))?
    );
    Ok(())
}

async fn destinations_json(
    transport: &mut ManagementTransport,
) -> Result<serde_json::Value, Box<dyn Error>> {
    let response = request(transport, ManagementCommand::GetStatus).await?;
    ensure_ok(response)?;
    let ManagementResponsePayload::Status(status) = response.payload else {
        return Err("status payload missing".into());
    };
    let mut destinations = Vec::new();
    for index in 0..status.host_count.min(hidshift::ids::HOST_SLOT_MAX) as usize {
        if !status.hosts[index].known {
            continue;
        }
        let response = request(
            transport,
            ManagementCommand::GetHostInfo(HostId((index + 1) as u8)),
        )
        .await?;
        ensure_ok(response)?;
        destinations.push(response_json(response));
    }
    Ok(serde_json::json!({
        "selected_id": status.active_host.map(|host| host.0),
        "pairing_id": status.pairing_host.map(|host| host.0),
        "destinations": destinations,
    }))
}

async fn devices_json(
    transport: &mut ManagementTransport,
) -> Result<serde_json::Value, Box<dyn Error>> {
    let response = request(transport, ManagementCommand::GetStatus).await?;
    ensure_ok(response)?;
    let ManagementResponsePayload::Status(status) = response.payload else {
        return Err("status payload missing".into());
    };
    let mut devices = Vec::new();
    for index in 0..status.usb.device_count {
        let response = request(
            transport,
            ManagementCommand::GetUsbDevice {
                index,
                name_offset: 0,
            },
        )
        .await?;
        ensure_ok(response)?;
        devices.push(response_json(response));
    }
    Ok(serde_json::Value::Array(devices))
}

async fn history_json(
    transport: &mut ManagementTransport,
) -> Result<serde_json::Value, Box<dyn Error>> {
    let mut events = Vec::new();
    for index in 0..16 {
        let response = request(transport, ManagementCommand::GetHistory { index }).await?;
        if response.result == ManagementResult::NotFound {
            break;
        }
        ensure_ok(response)?;
        events.push(response_json(response));
    }
    Ok(serde_json::Value::Array(events))
}

async fn mirror_json(
    transport: &mut ManagementTransport,
) -> Result<serde_json::Value, Box<dyn Error>> {
    let mut candidates = Vec::new();
    for id in 0..4 {
        let response = request(
            transport,
            ManagementCommand::GetMirrorCandidate(MirrorCandidateId(id)),
        )
        .await?;
        if response.result == ManagementResult::NotFound {
            continue;
        }
        ensure_ok(response)?;
        candidates.push(response_json(response));
    }
    Ok(serde_json::Value::Array(candidates))
}

async fn settings_json(
    transport: &mut ManagementTransport,
) -> Result<serde_json::Value, Box<dyn Error>> {
    let (_, settings) = list_settings(transport).await?;
    Ok(settings.into_iter().map(setting_json).collect())
}

fn response_json(response: ManagementResponse) -> serde_json::Value {
    match response.payload {
        ManagementResponsePayload::None => serde_json::json!({ "ok": true }),
        ManagementResponsePayload::Status(status) => serde_json::json!({
            "selected_id": status.active_host.map(|host| host.0),
            "pairing_id": status.pairing_host.map(|host| host.0),
            "usb": {
                "devices": status.usb.device_count,
                "interfaces": status.usb.interface_count,
                "keyboards": status.usb.keyboard_count,
            },
            "storage": format!("{:?}", status.storage_health),
            "destinations": status.hosts[..status.host_count.min(hidshift::ids::HOST_SLOT_MAX) as usize]
                .iter()
                .enumerate()
                .map(|(index, host)| serde_json::json!({
                    "id": index + 1,
                    "known": host.known,
                    "connected": host.connected,
                    "encrypted": host.encrypted,
                    "bonded": host.bonded,
                    "reconnect_paused": host.reconnect_paused,
                }))
                .collect::<Vec<_>>(),
        }),
        ManagementResponsePayload::HostInfo(info) => serde_json::json!({
            "id": info.host_id.0,
            "name": String::from_utf8_lossy(info.name.as_bytes()),
            "name_source": info.name_source,
            "connected": info.status.connected,
            "encrypted": info.status.encrypted,
            "bonded": info.status.bonded,
            "reconnect_paused": info.status.reconnect_paused,
        }),
        ManagementResponsePayload::UsbDevice(device) => serde_json::json!({
            "index": device.index,
            "id": device.device_id,
            "vendor_id": device.vendor_id,
            "product_id": device.product_id,
            "connected": device.flags & 1 != 0,
            "keyboard": device.flags & 2 != 0,
            "mouse": device.flags & 4 != 0,
            "consumer": device.flags & 8 != 0,
            "input_profile_id": device.input_profile_id.get(),
            "name_chunk": String::from_utf8_lossy(device.name_chunk()),
        }),
        ManagementResponsePayload::Diagnostics(value) => serde_json::json!({
            "uptime_seconds": value.uptime_seconds,
            "reset_reason": value.reset_reason,
            "brownouts_this_boot": value.brownout_count,
            "ble_disconnects": value.ble_disconnect_count,
            "ble_notify_failures": value.ble_notify_failure_count,
            "usb_errors": value.usb_error_count,
            "flash_writes_this_boot": value.flash_write_count,
            "flash_failures_this_boot": value.flash_failure_count,
        }),
        ManagementResponsePayload::History(event) => {
            let tx = event.ble_disconnect_tx();
            let mut data = serde_json::json!({
                "sequence": event.sequence,
                "timestamp_seconds": event.timestamp_seconds,
                "kind": event.kind,
                "subject": event.subject,
                "detail": event.detail,
                "vendor_id": if tx.is_some() {0} else {event.vendor_id},
                "product_id": if tx.is_some() {0} else {event.product_id},
            });
            if let Some(tx) = tx {
                data["ble_tx"] = serde_json::json!({
                    "source": tx.source.as_str(),
                    "acl_free": tx.free,
                    "acl_pending": tx.pending,
                    "acl_other_pending": tx.other_pending,
                });
            }
            data
        }
        ManagementResponsePayload::Schema(schema) => serde_json::json!({
            "firmware": [schema.firmware_major, schema.firmware_minor, schema.firmware_patch],
            "protocol_version": hidshift::management::MANAGEMENT_PROTOCOL_VERSION,
            "settings_schema_version": schema.version,
            "settings_schema_hash": schema.hash,
            "capabilities": schema.capabilities,
        }),
        ManagementResponsePayload::Setting(setting) => setting_json(setting),
        ManagementResponsePayload::SettingsBatch(page) => {
            page.settings().map(setting_json).collect()
        }
        ManagementResponsePayload::HostTiming(value) => serde_json::json!({
            "id": value.host_id.0,
            "last_connected_seconds": value.last_connected_seconds,
            "last_disconnected_seconds": value.last_disconnected_seconds,
            "last_disconnect_reason": value.last_disconnect_reason,
        }),
        ManagementResponsePayload::ClientSession(value) => serde_json::json!({
            "host_id": value.host_id.map(|host| host.0),
            "device_id": value.device_id,
            "bond_generation": value.bond_generation.map(hidshift::ids::BondGeneration::get),
        }),
        ManagementResponsePayload::UpperBondState(page) => {
            serde_json::json!({"upper_bonds":page.map(|g|g.map(hidshift::ids::BondGeneration::get))})
        }
        ManagementResponsePayload::BondState(value) => serde_json::json!({
            "wired_host_id": value.wired_host.map(|host| host.0),
            "slot_bond_generations": value.generations.map(|generation| generation.map(hidshift::ids::BondGeneration::get)),
        }),
        ManagementResponsePayload::OutputTargetStatus(value) => serde_json::json!({
            "selected": output_target_json(value.selected),
            "active": value.active.map(output_target_json),
            "wired_ready": value.wired_ready,
            "ready_ble_mask": value.ready_ble_mask,
            "compatibility_mode": if value.mirror_configured { "original" } else { "standard" },
            "operation_id": value.operation_id,
        }),
        ManagementResponsePayload::MirrorCandidate(value) => serde_json::json!({
            "id": value.candidate.0,
            "source_device_id": value.source_device,
            "vendor_id": value.vendor_id,
            "product_id": value.product_id,
            "profile_hash": value.profile_hash,
            "descriptor_hash": value.descriptor_hash,
            "selected": value.selected(),
            "active": value.active(),
        }),
    }
}

fn setting_json(setting: ManagementSetting) -> serde_json::Value {
    serde_json::json!({
        "id": setting.id as u16,
        "key": hidshift::settings::setting_descriptor(setting.id).key,
        "target": match setting.target {
            SettingTarget::Global => serde_json::json!({"kind": "system"}),
            SettingTarget::Input(profile) => serde_json::json!({"kind": "input", "id": profile.get()}),
            SettingTarget::Destination(hidshift::output_target::OutputTarget::Wired) => serde_json::json!({"kind": "destination", "route": "wired"}),
            SettingTarget::Destination(hidshift::output_target::OutputTarget::Ble(host)) => serde_json::json!({"kind": "destination", "route": "ble", "id": host.0}),
        },
        "value": setting.value,
    })
}

fn output_target_json(target: ManagementOutputTarget) -> serde_json::Value {
    match target {
        ManagementOutputTarget::Wired => serde_json::json!({ "kind": "wired" }),
        ManagementOutputTarget::Ble(host) => {
            serde_json::json!({ "kind": "destination", "id": host.0 })
        }
    }
}

#[cfg(test)]
mod tests {
    use hidshift::management::{
        ManagementHostInfo, ManagementHostName, ManagementHostStatus, ManagementStatus,
    };

    use super::*;

    #[test]
    fn disconnect_reports_acl_pressure_separately_from_usb_ids() {
        let mut event = hidshift::management::ManagementHistoryEvent {
            kind: 2,
            sequence: 4,
            timestamp_seconds: 22,
            subject: 3,
            detail: 8,
            vendor_id: u16::from_le_bytes([2, 1]),
            product_id: u16::from_le_bytes([9, 2]),
        };
        let history = |event| {
            response_json(ManagementResponse {
                request_id: 0,
                result: ManagementResult::Ok,
                payload: ManagementResponsePayload::History(event),
            })
        };
        let data = history(event);
        assert_eq!(data["detail"], 8);
        assert_eq!(data["ble_tx"]["source"], "during_notify");
        assert_eq!(data["ble_tx"]["acl_free"], 1);
        assert_eq!(data["ble_tx"]["acl_pending"], 9);
        assert_eq!(data["ble_tx"]["acl_other_pending"], 2);
        assert_eq!(data["vendor_id"], 0);
        event.kind = 3;
        let usb = history(event);
        assert_eq!(usb["vendor_id"], event.vendor_id);
        assert!(usb.get("ble_tx").is_none());
    }

    #[test]
    fn status_and_host_info_include_reconnect_paused_as_a_boolean() {
        let host = ManagementHostStatus {
            known: true,
            bonded: true,
            ..ManagementHostStatus::empty()
        };
        let mut status = ManagementStatus::empty(2);
        status.hosts[0] = ManagementHostStatus {
            reconnect_paused: true,
            ..host
        };
        status.hosts[1] = host;
        let response = ManagementResponse {
            request_id: 0,
            result: ManagementResult::Ok,
            payload: ManagementResponsePayload::Status(status),
        };
        let data = response_json(response);
        for (index, paused) in [true, false].into_iter().enumerate() {
            assert_eq!(data["destinations"][index]["reconnect_paused"], paused);
            let info = response_json(ManagementResponse {
                payload: ManagementResponsePayload::HostInfo(ManagementHostInfo {
                    host_id: HostId((index + 1) as u8),
                    status: status.hosts[index],
                    name: ManagementHostName::from_ascii("Work PC").unwrap(),
                    name_source: 2,
                }),
                ..response
            });
            assert_eq!(info["reconnect_paused"], paused);
        }
    }
}
