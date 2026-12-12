use std::error::Error;
use std::io::{self, Write};

use hidshift::{
    ids::HostId,
    management::{
        ManagementCommand, ManagementHostStatus, ManagementOutputTarget, ManagementResponse,
        ManagementResponsePayload, ManagementResult, ManagementSetting, ManagementUsbDevice,
    },
    output_target::MirrorCandidateId,
    settings::{SettingTarget, SettingValueKind, setting_by_key},
};

use crate::settings::{
    choice_cli_name, list_settings, setting_target_help, unknown_setting_message,
};
use crate::transport::{ManagementTransport, ensure_ok, request};

pub(super) fn write_stdout_line(arguments: std::fmt::Arguments<'_>) {
    let mut stdout = io::stdout().lock();
    let result = writeln!(stdout, "{arguments}");
    if let Err(error) = normalize_stdout_result(result) {
        eprintln!("error: failed writing output: {error}");
        std::process::exit(1);
    }
}

fn normalize_stdout_result(result: io::Result<()>) -> io::Result<()> {
    match result {
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        result => result,
    }
}

pub(super) async fn print_destinations(
    transport: &mut ManagementTransport,
) -> Result<(), Box<dyn Error>> {
    let response = request(transport, ManagementCommand::GetStatus).await?;
    ensure_ok(response)?;
    let ManagementResponsePayload::Status(status) = response.payload else {
        return Err("status payload missing".into());
    };
    println!(
        "selected: {}",
        display_host(status.active_host.map(|host| host.0))
    );
    println!("destinations:");
    for index in 0..status.host_count.min(hidshift::ids::HOST_SLOT_MAX) as usize {
        let flags = status.hosts[index];
        if !flags.known {
            continue;
        }
        let response = request(
            transport,
            ManagementCommand::GetHostInfo(HostId((index + 1) as u8)),
        )
        .await?;
        ensure_ok(response)?;
        if let ManagementResponsePayload::HostInfo(info) = response.payload {
            let name = std::str::from_utf8(info.name.as_bytes()).unwrap_or("?");
            println!(
                "  {}: {} [{}]",
                info.host_id.0,
                if name.is_empty() { "(unnamed)" } else { name },
                display_slot(flags)
            );
        }
    }
    Ok(())
}

pub(super) fn print_response(response: ManagementResponse) {
    match response.payload {
        ManagementResponsePayload::HostInfo(info) => {
            let name = std::str::from_utf8(info.name.as_bytes()).unwrap_or("?");
            println!(
                "slot {}: {} [{}] ({})",
                info.host_id.0,
                name,
                match info.name_source {
                    1 => "auto",
                    2 => "manual",
                    _ => "unknown",
                },
                display_slot(info.status)
            );
        }
        ManagementResponsePayload::Status(status) => {
            println!(
                "active:  {}",
                display_host(status.active_host.map(|host| host.0))
            );
            println!(
                "pairing: {}",
                display_host(status.pairing_host.map(|host| host.0))
            );
            println!(
                "usb:     {} device(s), {} HID interface(s), {} keyboard(s)",
                status.usb.device_count, status.usb.interface_count, status.usb.keyboard_count
            );
            println!("storage: {:?}", status.storage_health);
            println!("slots:");
            for (index, host_status) in status
                .hosts
                .iter()
                .take(status.host_count as usize)
                .enumerate()
            {
                println!("  {}: {}", index + 1, display_slot(*host_status));
            }
        }
        ManagementResponsePayload::Diagnostics(value) => println!(
            "firmware: {}s uptime, reset=0x{:02x}, brownouts(this boot)={}, BLE disconnects={}, notify failures={}, USB errors={}, flash writes(this boot)={}, flash failures(this boot)={}",
            value.uptime_seconds,
            value.reset_reason,
            value.brownout_count,
            value.ble_disconnect_count,
            value.ble_notify_failure_count,
            value.usb_error_count,
            value.flash_write_count,
            value.flash_failure_count
        ),
        ManagementResponsePayload::History(event) if let Some(tx) = event.ble_disconnect_tx() => {
            println!(
                "#{:04} +{}s BLE disconnected host={} reason=0x{:02x} {}",
                event.sequence, event.timestamp_seconds, event.subject, event.detail, tx
            )
        }
        ManagementResponsePayload::History(event) => println!(
            "#{:04} +{}s {} subject={} detail=0x{:02x} {:04x}:{:04x}",
            event.sequence,
            event.timestamp_seconds,
            history_kind(event.kind),
            event.subject,
            event.detail,
            event.vendor_id,
            event.product_id
        ),
        ManagementResponsePayload::Schema(schema) => println!(
            "firmware {}.{}.{} schema v{} settings={} history={} usb={} hash={:08x}",
            schema.firmware_major,
            schema.firmware_minor,
            schema.firmware_patch,
            schema.version,
            schema.setting_count,
            schema.history_capacity,
            schema.usb_capacity,
            schema.hash
        ),
        ManagementResponsePayload::Setting(setting) => print_setting(setting),
        ManagementResponsePayload::SettingsBatch(page) => page.settings().for_each(print_setting),
        ManagementResponsePayload::HostTiming(timing) => println!(
            "slot {}: last connected +{}s, last disconnected +{}s, reason=0x{:02x}",
            timing.host_id.0,
            timing.last_connected_seconds,
            timing.last_disconnected_seconds,
            timing.last_disconnect_reason
        ),
        ManagementResponsePayload::UsbDevice(device) => println!(
            "usb[{}] device={} {:04x}:{:04x} flags=0x{:02x} name-part={}",
            device.index,
            device.device_id,
            device.vendor_id,
            device.product_id,
            device.flags,
            String::from_utf8_lossy(device.name_chunk())
        ),
        ManagementResponsePayload::OutputTargetStatus(status) => {
            println!("selected: {}", display_output_target(status.selected));
            println!(
                "active:   {}",
                status
                    .active
                    .map(display_output_target)
                    .unwrap_or_else(|| "none".to_owned())
            );
            println!("state:    {:?}", status.availability);
            println!(
                "wired:   {}",
                if status.wired_ready {
                    "ready"
                } else {
                    "not ready"
                }
            );
            println!("ble ready mask: 0x{:02x}", status.ready_ble_mask);
            println!("presentation: {:?}", status.effective_presentation);
            println!("mirror configured: {}", status.mirror_configured);
            println!("operation: {}", status.operation_id);
        }
        ManagementResponsePayload::MirrorCandidate(candidate) => {
            println!(
                "mirror[{}] {:04x}:{:04x} profile={:08x} descriptor={:08x} source={}{}{}{}",
                candidate.candidate.0,
                candidate.vendor_id,
                candidate.product_id,
                candidate.profile_hash,
                candidate.descriptor_hash,
                candidate
                    .source_device
                    .map(|device| device.to_string())
                    .unwrap_or_else(|| "synthetic".to_owned()),
                if candidate.selected() {
                    " selected"
                } else {
                    ""
                },
                if candidate.active() { " active" } else { "" },
                if candidate.synthetic() {
                    " synthetic"
                } else {
                    ""
                },
            );
        }
        ManagementResponsePayload::ClientSession(session) => {
            println!(
                "client session: {} (device {:02X?}, bond generation {:?})",
                session
                    .host_id
                    .map(|host| host.0.to_string())
                    .unwrap_or_else(|| "wired".into()),
                session.device_id,
                session
                    .bond_generation
                    .map(hidshift::ids::BondGeneration::get),
            );
        }
        ManagementResponsePayload::BondState(state) => {
            println!(
                "Wired linked slot: {}",
                state
                    .wired_host
                    .map_or_else(|| "none".into(), |host| host.0.to_string())
            );
            for (index, generation) in state.generations.iter().enumerate() {
                if let Some(generation) = generation {
                    println!("Slot {} bond generation: {}", index + 1, generation.get());
                }
            }
        }
        ManagementResponsePayload::UpperBondState(page) => {
            for (i, generation) in page.iter().enumerate() {
                if let Some(g) = generation {
                    println!("Slot {} bond generation: {}", i + 5, g.get());
                }
            }
        }
        ManagementResponsePayload::None => {}
    }
}

fn display_output_target(target: ManagementOutputTarget) -> String {
    match target {
        ManagementOutputTarget::Wired => "usb".to_owned(),
        ManagementOutputTarget::Ble(host_id) => format!("ble {}", host_id.0),
    }
}

pub(super) async fn print_devices(
    transport: &mut ManagementTransport,
) -> Result<(), Box<dyn Error>> {
    let status = request(transport, ManagementCommand::GetStatus).await?;
    ensure_ok(status)?;
    let ManagementResponsePayload::Status(status) = status.payload else {
        return Err("status payload missing".into());
    };
    if status.usb.device_count == 0 {
        println!("no USB HID devices");
    }
    for index in 0..status.usb.device_count {
        let mut offset = 0u8;
        let mut name = Vec::new();
        let mut first = None;
        loop {
            let response = request(
                transport,
                ManagementCommand::GetUsbDevice {
                    index,
                    name_offset: offset,
                },
            )
            .await?;
            ensure_ok(response)?;
            let ManagementResponsePayload::UsbDevice(device) = response.payload else {
                return Err("USB device payload missing".into());
            };
            first.get_or_insert(device);
            name.extend_from_slice(device.name_chunk());
            offset = offset.saturating_add(device.name_chunk_len);
            if offset >= device.name_len || device.name_chunk_len == 0 {
                break;
            }
        }
        let device = first.ok_or("USB device response did not include metadata")?;
        println!("{}", format_input_device(device, &name));
    }
    Ok(())
}

fn format_input_device(device: ManagementUsbDevice, name: &[u8]) -> String {
    let name = String::from_utf8_lossy(if name.is_empty() { b"unknown" } else { name });
    format!(
        "usb[{}]: {} ({:04x}:{:04x}) device={} profile={}{}{}{}",
        device.index,
        name,
        device.vendor_id,
        device.product_id,
        device.device_id,
        device.input_profile_id.get(),
        if device.flags & 0x02 != 0 {
            " keyboard"
        } else {
            ""
        },
        if device.flags & 0x04 != 0 {
            " mouse"
        } else {
            ""
        },
        if device.flags & 0x08 != 0 {
            " consumer"
        } else {
            ""
        },
    )
}

pub(super) async fn print_mirror_candidates(
    transport: &mut ManagementTransport,
) -> Result<(), Box<dyn Error>> {
    let mut found = 0usize;
    for candidate in 0..4 {
        let response = request(
            transport,
            ManagementCommand::GetMirrorCandidate(MirrorCandidateId(candidate)),
        )
        .await?;
        if response.result == ManagementResult::NotFound {
            continue;
        }
        ensure_ok(response)?;
        print_response(response);
        found += 1;
    }
    if found == 0 {
        println!("no mirror candidates");
    }
    Ok(())
}

pub(super) async fn print_history(
    transport: &mut ManagementTransport,
) -> Result<(), Box<dyn Error>> {
    for index in 0..16 {
        let response = request(transport, ManagementCommand::GetHistory { index }).await?;
        ensure_ok(response)?;
        if matches!(response.payload, ManagementResponsePayload::None) {
            break;
        }
        print_response(response);
    }
    Ok(())
}

pub(super) async fn print_settings(
    transport: &mut ManagementTransport,
) -> Result<(), Box<dyn Error>> {
    let (schema, settings) = list_settings(transport).await?;
    println!(
        "HIDShift settings (firmware {}.{}.{})",
        schema.firmware_major, schema.firmware_minor, schema.firmware_patch
    );
    settings.into_iter().for_each(print_setting);
    Ok(())
}

fn print_setting(setting: ManagementSetting) {
    let descriptor = hidshift::settings::setting_descriptor(setting.id);
    println!(
        "{:<20} {}  ({}, {})",
        descriptor.label,
        display_setting_value(descriptor, setting.value),
        descriptor.key,
        display_target(setting.target)
    );
}

pub(super) fn print_setting_description(key: &str) -> Result<(), Box<dyn Error>> {
    let descriptor = setting_by_key(key).ok_or_else(|| unknown_setting_message(key))?;
    println!("{} ({})", descriptor.label, descriptor.key);
    println!("  {}", descriptor.description);
    println!("  対象: {}", setting_target_help(descriptor));
    if descriptor.kind == SettingValueKind::Bool {
        println!("  値: off (0), on (1)");
    } else if descriptor.choices.is_empty() {
        println!(
            "  値: {}{}〜{}{}（刻み {}{}）",
            descriptor.min,
            descriptor.unit,
            descriptor.max,
            descriptor.unit,
            descriptor.step,
            descriptor.unit
        );
    } else {
        println!("  選択肢:");
        for choice in descriptor.choices {
            println!(
                "    {:<10} {}",
                choice_cli_name(descriptor.id, choice.value),
                choice.label
            );
        }
    }
    println!(
        "  初期値: {}",
        display_setting_value(descriptor, descriptor.default)
    );
    if descriptor.restart_required {
        println!("  注意: 変更はHIDShiftの再起動後に反映されます");
    }
    Ok(())
}

fn display_setting_value(descriptor: &hidshift::settings::SettingDescriptor, value: i32) -> String {
    if descriptor.kind == SettingValueKind::Bool {
        return if value == 0 { "オフ" } else { "オン" }.into();
    }
    if let Some(choice) = descriptor
        .choices
        .iter()
        .find(|choice| choice.value == value)
    {
        return format!("{} ({})", choice.label, value);
    }
    format!("{}{}", value, descriptor.unit)
}

fn display_target(target: SettingTarget) -> String {
    match target {
        SettingTarget::Global => "global".into(),
        SettingTarget::Input(profile) => format!("input {}", profile.get()),
        SettingTarget::Destination(hidshift::output_target::OutputTarget::Wired) => {
            "destination wired".into()
        }
        SettingTarget::Destination(hidshift::output_target::OutputTarget::Ble(host)) => {
            format!("destination ble {}", host.0)
        }
    }
}

fn history_kind(kind: u8) -> &'static str {
    match kind {
        1 => "BLE connected",
        2 => "BLE disconnected",
        3 => "USB connected",
        4 => "USB disconnected",
        5 => "target selected",
        6 => "pairing started",
        _ => "event",
    }
}

fn display_host(host: Option<u8>) -> String {
    host.map(|host| host.to_string())
        .unwrap_or_else(|| "-".to_owned())
}

fn display_slot(status: ManagementHostStatus) -> String {
    let mut states = Vec::new();
    if status.known {
        states.push("registered");
    }
    if status.connected {
        states.push("connected");
    }
    if status.encrypted {
        states.push("encrypted");
    }
    if status.bonded {
        states.push("bonded");
    }
    if status.reconnect_paused {
        states.push("paused");
    }
    if states.is_empty() {
        "empty".to_owned()
    } else {
        states.join(", ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn displays_reconnect_pause_alongside_other_host_flags() {
        let host = ManagementHostStatus {
            known: true,
            bonded: true,
            ..ManagementHostStatus::empty()
        };
        assert_eq!(display_slot(host), "registered, bonded");
        assert_eq!(
            display_slot(ManagementHostStatus {
                reconnect_paused: true,
                ..host
            }),
            "registered, bonded, paused"
        );
    }

    #[test]
    fn input_list_identifies_the_settings_profile_for_each_device() {
        let device = ManagementUsbDevice {
            index: 0,
            device_id: 2,
            flags: 0x0b,
            vendor_id: 0x0853,
            product_id: 0x0151,
            input_profile_id: hidshift::input_profile::InputProfileId::new(5).unwrap(),
            name_len: 4,
            name_offset: 0,
            name_chunk_len: 4,
            name_chunk: *b"REAL",
        };
        assert_eq!(
            format_input_device(device, b"REALFORCE 91 JP"),
            "usb[0]: REALFORCE 91 JP (0853:0151) device=2 profile=5 keyboard consumer"
        );
    }

    #[test]
    fn broken_stdout_pipe_is_a_normal_cli_termination() {
        assert!(
            normalize_stdout_result(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "reader closed the pipe",
            )))
            .is_ok()
        );
        assert_eq!(
            normalize_stdout_result(Err(io::Error::other("device failed")))
                .unwrap_err()
                .kind(),
            io::ErrorKind::Other
        );
    }
}
