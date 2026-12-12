use std::error::Error;

use hidshift::{
    ids::HostId,
    management::{
        ManagementCommand, ManagementResponsePayload, ManagementSchema, ManagementSetting,
    },
    output_target::OutputTarget,
    settings::{
        SETTING_DESCRIPTORS, SettingDescriptor, SettingScope, SettingTarget, setting_by_key,
    },
};

use crate::transport::{ManagementTransport, ensure_ok, request};

pub(super) fn parse_cli_setting_value(
    descriptor: &hidshift::settings::SettingDescriptor,
    input: &str,
) -> Result<i32, Box<dyn Error>> {
    let normalized = input.trim();
    let value = if descriptor.kind == hidshift::settings::SettingValueKind::Bool {
        match normalized.to_ascii_lowercase().as_str() {
            "on" | "true" | "yes" | "enable" => Some(1),
            "off" | "false" | "no" | "disable" => Some(0),
            _ => normalized.parse().ok(),
        }
    } else if descriptor.kind == hidshift::settings::SettingValueKind::Choice {
        choice_alias(descriptor.id, normalized).or_else(|| normalized.parse().ok())
    } else {
        normalized
            .strip_suffix(descriptor.unit)
            .unwrap_or(normalized)
            .trim()
            .parse()
            .ok()
    };
    value.filter(|value| (descriptor.min..=descriptor.max).contains(value)).ok_or_else(|| {
        format!("'{}' は {} の有効な値ではありません。`settings describe {}` で候補を確認してください", input, descriptor.label, descriptor.key).into()
    })
}

fn choice_alias(id: hidshift::settings::SettingId, input: &str) -> Option<i32> {
    use hidshift::settings::SettingId;
    let input = input.to_ascii_lowercase();
    Some(match (id, input.as_str()) {
        (SettingId::BootTarget, "last") => 0,
        (SettingId::BootTarget, "slot-1" | "slot1") => 1,
        (SettingId::BootTarget, "slot-2" | "slot2") => 2,
        (SettingId::BootTarget, "slot-3" | "slot3") => 3,
        (SettingId::BootTarget, "slot-4" | "slot4") => 4,
        (SettingId::BootTarget, "slot-5" | "slot5") => 5,
        (SettingId::BootTarget, "slot-6" | "slot6") => 6,
        (SettingId::BootTarget, "slot-7" | "slot7") => 7,
        (SettingId::BootTarget, "slot-8" | "slot8") => 8,
        (
            SettingId::ButtonShortAction
            | SettingId::ButtonLongAction
            | SettingId::ButtonVeryLongAction,
            "none",
        ) => 0,
        (
            SettingId::ButtonShortAction
            | SettingId::ButtonLongAction
            | SettingId::ButtonVeryLongAction,
            "next",
        ) => 1,
        (
            SettingId::ButtonShortAction
            | SettingId::ButtonLongAction
            | SettingId::ButtonVeryLongAction,
            "pair",
        ) => 2,
        (
            SettingId::ButtonShortAction
            | SettingId::ButtonLongAction
            | SettingId::ButtonVeryLongAction,
            "forget",
        ) => 3,
        (SettingId::PhysicalKeyboardLayout, "raw" | "none" | "unspecified") => 0,
        (SettingId::PhysicalKeyboardLayout, "us") => 1,
        (SettingId::PhysicalKeyboardLayout, "jis" | "jp") => 2,
        (SettingId::PhysicalKeyboardLayout, "iso") => 3,
        (SettingId::DestinationPlatform, "generic") => 0,
        (SettingId::DestinationPlatform, "windows") => 1,
        (SettingId::DestinationPlatform, "macos" | "mac") => 2,
        (SettingId::DestinationPlatform, "linux") => 3,
        (SettingId::DestinationKeyboardLayout, "raw" | "none") => 0,
        (SettingId::DestinationKeyboardLayout, "us") => 1,
        (SettingId::DestinationKeyboardLayout, "jis" | "jp") => 2,
        (SettingId::DestinationModifierPreset, "raw" | "none") => 0,
        (SettingId::DestinationModifierPreset, "mac-physical") => 1,
        (SettingId::LogLevel, "error") => 0,
        (SettingId::LogLevel, "warn") => 1,
        (SettingId::LogLevel, "info") => 2,
        (SettingId::LogLevel, "debug") => 3,
        (SettingId::LogLevel, "trace") => 4,
        _ => return None,
    })
}

pub(super) fn choice_cli_name(id: hidshift::settings::SettingId, value: i32) -> &'static str {
    use hidshift::settings::SettingId;
    match (id, value) {
        (SettingId::BootTarget, 0) => "last",
        (SettingId::BootTarget, 1) => "slot-1",
        (SettingId::BootTarget, 2) => "slot-2",
        (SettingId::BootTarget, 3) => "slot-3",
        (SettingId::BootTarget, 4) => "slot-4",
        (SettingId::BootTarget, 5) => "slot-5",
        (SettingId::BootTarget, 6) => "slot-6",
        (SettingId::BootTarget, 7) => "slot-7",
        (SettingId::BootTarget, 8) => "slot-8",
        (
            SettingId::ButtonShortAction
            | SettingId::ButtonLongAction
            | SettingId::ButtonVeryLongAction,
            0,
        ) => "none",
        (
            SettingId::ButtonShortAction
            | SettingId::ButtonLongAction
            | SettingId::ButtonVeryLongAction,
            1,
        ) => "next",
        (
            SettingId::ButtonShortAction
            | SettingId::ButtonLongAction
            | SettingId::ButtonVeryLongAction,
            2,
        ) => "pair",
        (
            SettingId::ButtonShortAction
            | SettingId::ButtonLongAction
            | SettingId::ButtonVeryLongAction,
            3,
        ) => "forget",
        (SettingId::PhysicalKeyboardLayout, 0) => "unspecified",
        (SettingId::PhysicalKeyboardLayout, 1) => "us",
        (SettingId::PhysicalKeyboardLayout, 2) => "jis",
        (SettingId::PhysicalKeyboardLayout, 3) => "iso",
        (SettingId::DestinationPlatform, 0) => "generic",
        (SettingId::DestinationPlatform, 1) => "windows",
        (SettingId::DestinationPlatform, 2) => "macos",
        (SettingId::DestinationPlatform, 3) => "linux",
        (SettingId::DestinationKeyboardLayout, 0) => "raw",
        (SettingId::DestinationKeyboardLayout, 1) => "us",
        (SettingId::DestinationKeyboardLayout, 2) => "jis",
        (SettingId::DestinationModifierPreset, 0) => "raw",
        (SettingId::DestinationModifierPreset, 1) => "mac-physical",
        (SettingId::LogLevel, 0) => "error",
        (SettingId::LogLevel, 1) => "warn",
        (SettingId::LogLevel, 2) => "info",
        (SettingId::LogLevel, 3) => "debug",
        (SettingId::LogLevel, 4) => "trace",
        _ => "?",
    }
}

pub(super) fn unknown_setting_message(key: &str) -> String {
    let available = SETTING_DESCRIPTORS
        .iter()
        .map(|item| item.key)
        .collect::<Vec<_>>()
        .join(", ");
    format!("設定 '{key}' はありません。利用可能: {available}")
}

pub(super) fn setting_target_help(descriptor: &SettingDescriptor) -> &'static str {
    match descriptor.scope {
        SettingScope::Global => "本体全体",
        SettingScope::Input => "USB入力プロファイル（--inputが必要）",
        SettingScope::Destination => "接続先（--destination wired|1..8が必要）",
    }
}

pub(super) fn setting_command(
    key: &str,
    input: Option<u8>,
    destination: Option<&str>,
    value: Option<i32>,
) -> Result<ManagementCommand, Box<dyn Error>> {
    let descriptor = setting_by_key(key).ok_or("unknown setting key")?;
    let target = match (descriptor.scope, input, destination) {
        (SettingScope::Global, None, None) => SettingTarget::Global,
        (SettingScope::Input, Some(id @ 1..=8), None) => SettingTarget::Input(
            hidshift::input_profile::InputProfileId::new(id).ok_or("invalid input profile")?,
        ),
        (SettingScope::Destination, None, Some("wired" | "usb")) => {
            SettingTarget::Destination(hidshift::output_target::OutputTarget::Wired)
        }
        (SettingScope::Destination, None, Some(value)) => {
            let id: u8 = value
                .parse()
                .map_err(|_| "destination must be wired or 1..8")?;
            if !(1..=hidshift::ids::HOST_SLOT_MAX).contains(&id) {
                return Err("destination must be wired or 1..8".into());
            }
            SettingTarget::Destination(hidshift::output_target::OutputTarget::Ble(
                hidshift::ids::HostId(id),
            ))
        }
        (SettingScope::Global, _, _) => return Err("global setting does not take a target".into()),
        (SettingScope::Input, None, None) => return Err("input setting requires --input".into()),
        (SettingScope::Destination, None, None) => {
            return Err("destination setting requires --destination".into());
        }
        _ => return Err("setting target does not match its scope".into()),
    };
    Ok(match value {
        Some(value) => ManagementCommand::SetSetting {
            expected_generation: None,
            id: descriptor.id,
            target,
            value,
        },
        None => ManagementCommand::GetSetting {
            id: descriptor.id,
            target,
        },
    })
}

pub(super) async fn list_settings(
    transport: &mut ManagementTransport,
) -> Result<(ManagementSchema, Vec<ManagementSetting>), Box<dyn Error>> {
    let response = request(transport, ManagementCommand::GetSchema).await?;
    ensure_ok(response)?;
    let ManagementResponsePayload::Schema(schema) = response.payload else {
        return Err("schema payload missing".into());
    };
    if !schema.matches_settings_schema() {
        return Err("firmware settings schema does not match this CLI".into());
    }

    let response = request(transport, ManagementCommand::GetStatus).await?;
    ensure_ok(response)?;
    let ManagementResponsePayload::Status(status) = response.payload else {
        return Err("status payload missing".into());
    };
    let mut targets = vec![SettingTarget::Global];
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
        let ManagementResponsePayload::UsbDevice(device) = response.payload else {
            return Err("USB device payload missing".into());
        };
        let target = SettingTarget::Input(device.input_profile_id);
        if !targets.contains(&target) {
            targets.push(target);
        }
    }
    targets.push(SettingTarget::Destination(OutputTarget::Wired));
    for (index, host) in status.hosts
        [..status.host_count.min(hidshift::ids::HOST_SLOT_MAX) as usize]
        .iter()
        .enumerate()
    {
        if host.known {
            targets.push(SettingTarget::Destination(OutputTarget::Ble(HostId(
                (index + 1) as u8,
            ))));
        }
    }
    let mut settings = Vec::new();
    for target in targets {
        let mut next_index = Some(0);
        while let Some(start_index) = next_index {
            let response = request(
                transport,
                ManagementCommand::GetSettingsBatch {
                    target,
                    start_index,
                },
            )
            .await?;
            ensure_ok(response)?;
            let ManagementResponsePayload::SettingsBatch(page) = response.payload else {
                return Err("settings batch payload missing".into());
            };
            settings.extend(page.settings());
            next_index = page.next_index();
        }
    }
    // Preserve the descriptor-major ordering of the CLI listing.
    settings.sort_by_key(|setting| setting.id as u16);
    Ok((schema, settings))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn setting_value_errors_point_to_describe_command() {
        let error =
            parse_cli_setting_value(setting_by_key("mouse_sensitivity_percent").unwrap(), "500%")
                .unwrap_err()
                .to_string();
        assert!(error.contains("settings describe mouse_sensitivity_percent"));
    }
}
