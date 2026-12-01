use std::env;
use std::error::Error;
use std::io::{self, Write};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use btleplug::api::{Central, CharPropFlags, Manager as _, Peripheral as _, ScanFilter, WriteType};
use btleplug::platform::{Adapter, Manager, Peripheral};
use clap::{ArgGroup, Parser, Subcommand};
use futures_util::StreamExt;
use hidapi::{BusType, HidApi, HidDevice};
use hidshift::{
    HostId, MANAGEMENT_REQUEST_UUID, MANAGEMENT_RESPONSE_LEN, MANAGEMENT_RESPONSE_UUID,
    MANAGEMENT_SERVICE_UUID, ManagementCommand, ManagementHostStatus, ManagementOutputTarget,
    ManagementResponse, ManagementResponsePayload, ManagementResult, MirrorCandidateId,
    SETTING_DESCRIPTORS, SettingScope, SettingTarget, setting_by_key,
};
use hidshift_client::{
    HidManagementFrame, ManagementClient, PendingRequest, decode_hid_input_packet,
    encode_hid_request, is_management_hid_identity,
};
use uuid::Uuid;

macro_rules! println {
    ($($argument:tt)*) => {
        write_stdout_line(format_args!($($argument)*))
    };
}

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);

fn write_stdout_line(arguments: std::fmt::Arguments<'_>) {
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

#[derive(Clone, Debug, Eq, PartialEq)]
enum Transport {
    Auto,
    Hid,
    Ble(Option<String>),
}

struct ManagementTransport {
    configured: Transport,
    resolved: Option<Transport>,
    hid: Option<HidManagementSession>,
}

impl ManagementTransport {
    const fn new(configured: Transport) -> Self {
        Self {
            configured,
            resolved: None,
            hid: None,
        }
    }

    fn resolve(&mut self) -> Result<Transport, Box<dyn Error>> {
        if self.resolved.is_none() {
            self.resolved = Some(if self.configured == Transport::Auto {
                resolve_auto_transport()?
            } else {
                self.configured.clone()
            });
        }
        self.resolved
            .clone()
            .ok_or_else(|| "management transport resolution produced no result".into())
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct Arguments {
    transport: Transport,
    command: CliCommand,
    json: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum CliCommand {
    Request(ManagementCommand),
    Devices,
    Diagnostics,
    History,
    MirrorList,
    SettingsList,
    SettingDescribe {
        key: String,
    },
    SettingGet {
        key: String,
        input: Option<u8>,
        destination: Option<String>,
    },
    SettingSet {
        key: String,
        input: Option<u8>,
        destination: Option<String>,
        value: i32,
    },
    Overview,
    Destinations,
}

#[derive(Debug, Parser)]
#[command(name = "hidshiftctl", version, about = "HIDShiftをUSBまたはBluetooth経由で管理します", long_about = None)]
#[command(group(ArgGroup::new("transport").multiple(false).args(["hid", "ble"])))]
struct CliArgs {
    /// USB HIDでHIDShiftを自動検出
    #[arg(long)]
    hid: bool,
    /// BluetoothでHIDShiftを自動検出
    #[arg(long)]
    ble: bool,
    /// 接続するBluetoothアドレス（省略時はHIDShiftを自動検出）
    #[arg(long, requires = "ble", value_name = "ADDRESS")]
    address: Option<String>,
    /// 安定したversion付きJSONとして出力
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: CommandArgs,
}

#[derive(Debug, Subcommand)]
enum CommandArgs {
    /// 日常利用に必要な現在状態を表示
    Status,
    /// Bluetooth接続先を一覧・選択・登録
    Destination {
        #[command(subcommand)]
        command: DestinationArgs,
    },
    /// USB入力機器を一覧
    Input {
        #[command(subcommand)]
        command: InputArgs,
    },
    /// 本体設定を確認・変更
    System {
        #[command(subcommand)]
        command: SystemArgs,
    },
    /// 診断とイベント履歴
    Support {
        #[command(subcommand)]
        command: SupportArgs,
    },
    /// 有線出力の互換モード
    Wired {
        #[command(subcommand)]
        command: WiredArgs,
    },
    #[command(hide = true)]
    Overview,
    #[command(hide = true)]
    /// 接続中のUSB入力機器を表示
    Devices,
    #[command(hide = true)]
    /// 再起動や通信エラーの診断情報を表示
    Diagnostics,
    #[command(hide = true)]
    /// 接続イベントの履歴を表示
    History,
    #[command(hide = true)]
    /// 入力の送信先を切り替え
    Select {
        #[arg(value_parser = clap::value_parser!(u8).range(1..=4))]
        slot: u8,
    },
    #[command(hide = true)]
    /// USBまたはBLEの出力先を選択・確認
    Target {
        #[command(subcommand)]
        command: TargetArgs,
    },
    #[command(hide = true)]
    /// Dynamic USB Mirrorの対象を選択・解除
    Mirror {
        #[command(subcommand)]
        command: MirrorArgs,
    },
    #[command(hide = true)]
    /// 新しいPCやスマートフォンのペアリングを開始
    Pair {
        #[arg(value_parser = clap::value_parser!(u8).range(1..=4))]
        slot: u8,
    },
    #[command(hide = true)]
    /// 実行中のペアリングを中止
    PairCancel,
    #[command(hide = true)]
    /// スロットに登録された機器を削除
    Forget {
        #[arg(value_parser = clap::value_parser!(u8).range(1..=4))]
        slot: u8,
    },
    #[command(hide = true)]
    /// スロットの機器名と状態を表示
    Info {
        #[arg(value_parser = clap::value_parser!(u8).range(1..=4))]
        slot: u8,
    },
    #[command(hide = true)]
    /// スロットの最終接続情報を表示
    Timing {
        #[arg(value_parser = clap::value_parser!(u8).range(1..=4))]
        slot: u8,
    },
    #[command(hide = true)]
    /// スロットの表示名を変更（空文字列で自動名に戻す）
    Name {
        #[arg(value_parser = clap::value_parser!(u8).range(1..=4))]
        slot: u8,
        name: String,
    },
    #[command(hide = true)]
    /// 動作設定を確認・変更
    Settings {
        #[command(subcommand)]
        command: SettingsArgs,
    },
}

#[derive(Debug, Subcommand)]
enum DestinationArgs {
    /// 登録済み・接続中の接続先を一覧
    List,
    /// 入力の送信先を選択
    Select {
        #[arg(value_parser = clap::value_parser!(u8).range(1..=4))]
        id: u8,
    },
    /// 新しい接続先のペアリングを開始
    Add {
        #[arg(value_parser = clap::value_parser!(u8).range(1..=4))]
        id: u8,
    },
    /// ペアリングを中止
    Cancel,
    /// 登録を解除
    Forget {
        #[arg(value_parser = clap::value_parser!(u8).range(1..=4))]
        id: u8,
    },
    /// 表示名を変更
    Rename {
        #[arg(value_parser = clap::value_parser!(u8).range(1..=4))]
        id: u8,
        name: String,
    },
}

#[derive(Debug, Subcommand)]
enum InputArgs {
    /// 接続中のUSB入力機器を一覧
    List,
}

#[derive(Debug, Subcommand)]
enum SystemArgs {
    /// firmwareと現在状態を表示
    Status,
    /// 本体設定を一覧
    Settings,
}

#[derive(Debug, Subcommand)]
enum SupportArgs {
    /// 診断情報を表示
    Status,
    /// RAM内イベント履歴を表示
    Events,
}

#[derive(Debug, Subcommand)]
enum WiredArgs {
    /// 有線出力状態を表示
    Status,
    /// Standard HID modeへ戻す
    Standard,
    /// 元のUSB機器候補を一覧
    OriginalList,
    /// 元のUSB機器として提示
    Original { id: u8 },
}

#[derive(Debug, Subcommand)]
enum TargetArgs {
    /// Device S3経由のWired USBを選択
    Usb,
    /// BLE Host slotを選択
    Ble {
        #[arg(value_parser = clap::value_parser!(u8).range(1..=4))]
        slot: u8,
    },
    /// 選択中・稼働中の出力先とReady状態を表示
    Status,
}

#[derive(Debug, Subcommand)]
enum MirrorArgs {
    /// 登録済みMirror candidateを一覧表示
    List,
    /// 登録済みMirror candidateを選択
    Select { candidate: u8 },
    /// Mirror設定を解除
    Clear,
    /// Mirror設定と現在のUSB presentationを表示
    Status,
}

#[derive(Debug, Subcommand)]
enum SettingsArgs {
    /// 現在値を説明付きで一覧表示
    List,
    /// 設定の用途・範囲・選択肢を表示
    Describe { key: String },
    /// 設定値を表示
    Get {
        key: String,
        #[arg(long, value_parser = clap::value_parser!(u8).range(1..=8))]
        input: Option<u8>,
        #[arg(long, conflicts_with = "input", value_name = "wired|1..4")]
        destination: Option<String>,
    },
    /// 設定値を変更（例: on, slot-2, jis, 125%）
    Set {
        key: String,
        value: String,
        #[arg(long, value_parser = clap::value_parser!(u8).range(1..=8))]
        input: Option<u8>,
        #[arg(long, conflicts_with = "input", value_name = "wired|1..4")]
        destination: Option<String>,
    },
}

#[tokio::main]
async fn main() {
    if let Err(error) = run().await {
        match error.downcast::<clap::Error>() {
            Ok(error) => error.exit(),
            Err(error) => {
                eprintln!("error: {error}");
                std::process::exit(1);
            }
        }
    }
}

async fn run() -> Result<(), Box<dyn Error>> {
    let arguments = parse_arguments(env::args().skip(1))?;
    if arguments.json {
        return run_json(arguments).await;
    }
    let mut transport = ManagementTransport::new(arguments.transport);
    match arguments.command {
        CliCommand::Request(command) => {
            let response = request(&mut transport, command).await?;
            print_response(response);
            ensure_ok(response)
        }
        CliCommand::Diagnostics => {
            let response = request(&mut transport, ManagementCommand::GetDiagnostics).await?;
            print_response(response);
            ensure_ok(response)
        }
        CliCommand::History => print_history(&mut transport).await,
        CliCommand::MirrorList => print_mirror_candidates(&mut transport).await,
        CliCommand::SettingsList => print_settings(&mut transport).await,
        CliCommand::SettingDescribe { key } => {
            print_setting_description(&key)?;
            Ok(())
        }
        CliCommand::SettingGet {
            key,
            input,
            destination,
        } => {
            let command = setting_command(&key, input, destination.as_deref(), None)?;
            let response = request(&mut transport, command).await?;
            print_response(response);
            ensure_ok(response)
        }
        CliCommand::SettingSet {
            key,
            input,
            destination,
            value,
        } => {
            let command = setting_command(&key, input, destination.as_deref(), Some(value))?;
            let response = request(&mut transport, command).await?;
            print_response(response);
            ensure_ok(response)
        }
        CliCommand::Overview => {
            for command in [
                ManagementCommand::GetStatus,
                ManagementCommand::GetDiagnostics,
            ] {
                print_response(request(&mut transport, command).await?);
            }
            print_devices(&mut transport).await?;
            print_history(&mut transport).await
        }
        CliCommand::Devices => print_devices(&mut transport).await,
        CliCommand::Destinations => print_destinations(&mut transport).await,
    }
}

async fn run_json(arguments: Arguments) -> Result<(), Box<dyn Error>> {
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
    for index in 0..status.host_count.min(4) as usize {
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

async fn connected_input_profiles(
    transport: &mut ManagementTransport,
) -> Result<Vec<hidshift::InputProfileId>, Box<dyn Error>> {
    let response = request(transport, ManagementCommand::GetStatus).await?;
    ensure_ok(response)?;
    let ManagementResponsePayload::Status(status) = response.payload else {
        return Err("status payload missing".into());
    };
    let mut profiles = Vec::new();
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
        if let ManagementResponsePayload::UsbDevice(device) = response.payload
            && !profiles.contains(&device.input_profile_id)
        {
            profiles.push(device.input_profile_id);
        }
    }
    Ok(profiles)
}

async fn setting_destination_targets(
    transport: &mut ManagementTransport,
) -> Result<Vec<SettingTarget>, Box<dyn Error>> {
    let schema = request(transport, ManagementCommand::GetSchema).await?;
    ensure_ok(schema)?;
    let ManagementResponsePayload::Schema(schema) = schema.payload else {
        return Err("schema payload missing".into());
    };
    let status = request(transport, ManagementCommand::GetStatus).await?;
    ensure_ok(status)?;
    let ManagementResponsePayload::Status(status) = status.payload else {
        return Err("status payload missing".into());
    };
    let mut targets = Vec::new();
    if schema.capabilities & hidshift::MANAGEMENT_CAPABILITY_DUAL_S3_WIRED != 0 {
        targets.push(SettingTarget::Destination(hidshift::OutputTarget::Wired));
    }
    for (index, host) in status.hosts[..status.host_count.min(4) as usize]
        .iter()
        .enumerate()
    {
        if host.known {
            targets.push(SettingTarget::Destination(hidshift::OutputTarget::Ble(
                hidshift::HostId((index + 1) as u8),
            )));
        }
    }
    Ok(targets)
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
    let mut settings = Vec::new();
    let input_profiles = connected_input_profiles(transport).await?;
    let destination_targets = setting_destination_targets(transport).await?;
    for descriptor in SETTING_DESCRIPTORS {
        let targets: Vec<_> = match descriptor.scope {
            SettingScope::Global => vec![SettingTarget::Global],
            SettingScope::Input => input_profiles
                .iter()
                .copied()
                .map(SettingTarget::Input)
                .collect(),
            SettingScope::Destination => destination_targets.clone(),
        };
        for target in targets {
            let response = request(
                transport,
                ManagementCommand::GetSetting {
                    id: descriptor.id,
                    target,
                },
            )
            .await?;
            ensure_ok(response)?;
            settings.push(response_json(response));
        }
    }
    Ok(serde_json::Value::Array(settings))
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
            "destinations": status.hosts[..status.host_count.min(4) as usize]
                .iter()
                .enumerate()
                .map(|(index, host)| serde_json::json!({
                    "id": index + 1,
                    "known": host.known,
                    "connected": host.connected,
                    "encrypted": host.encrypted,
                    "bonded": host.bonded,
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
        ManagementResponsePayload::History(event) => serde_json::json!({
            "sequence": event.sequence,
            "timestamp_seconds": event.timestamp_seconds,
            "kind": event.kind,
            "subject": event.subject,
            "detail": event.detail,
            "vendor_id": event.vendor_id,
            "product_id": event.product_id,
        }),
        ManagementResponsePayload::Schema(schema) => serde_json::json!({
            "firmware": [schema.firmware_major, schema.firmware_minor, schema.firmware_patch],
            "protocol_version": hidshift::MANAGEMENT_PROTOCOL_VERSION,
            "settings_schema_version": schema.version,
            "settings_schema_hash": schema.hash,
            "capabilities": schema.capabilities,
        }),
        ManagementResponsePayload::Setting(setting) => serde_json::json!({
            "id": setting.id as u16,
            "key": hidshift::setting_descriptor(setting.id).key,
            "target": match setting.target {
                SettingTarget::Global => serde_json::json!({"kind": "system"}),
                SettingTarget::Input(profile) => serde_json::json!({"kind": "input", "id": profile.get()}),
                SettingTarget::Destination(hidshift::OutputTarget::Wired) => serde_json::json!({"kind": "destination", "route": "wired"}),
                SettingTarget::Destination(hidshift::OutputTarget::Ble(host)) => serde_json::json!({"kind": "destination", "route": "ble", "id": host.0}),
            },
            "value": setting.value,
        }),
        ManagementResponsePayload::HostTiming(value) => serde_json::json!({
            "id": value.host_id.0,
            "last_connected_seconds": value.last_connected_seconds,
            "last_disconnected_seconds": value.last_disconnected_seconds,
            "last_disconnect_reason": value.last_disconnect_reason,
        }),
        ManagementResponsePayload::ClientSession(value) => serde_json::json!({
            "host_id": value.host_id.map(|host| host.0),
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

fn output_target_json(target: ManagementOutputTarget) -> serde_json::Value {
    match target {
        ManagementOutputTarget::Wired => serde_json::json!({ "kind": "wired" }),
        ManagementOutputTarget::Ble(host) => {
            serde_json::json!({ "kind": "destination", "id": host.0 })
        }
    }
}

async fn print_destinations(transport: &mut ManagementTransport) -> Result<(), Box<dyn Error>> {
    let response = request(transport, ManagementCommand::GetStatus).await?;
    ensure_ok(response)?;
    let ManagementResponsePayload::Status(status) = response.payload else {
        return Err("status payload missing".into());
    };
    println!(
        "selected: {}",
        display_host(status.active_host.map(|host| host.0))
    );
    println!("connected:");
    for index in 0..status.host_count.min(4) as usize {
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

async fn request(
    transport: &mut ManagementTransport,
    command: ManagementCommand,
) -> Result<ManagementResponse, Box<dyn Error>> {
    let request_id = SystemTime::now().duration_since(UNIX_EPOCH)?.subsec_nanos() as u8;
    let mut client = ManagementClient::new(request_id);
    let request = client
        .begin(command)
        .map_err(|error| format!("could not start request: {error:?}"))?;

    let resolved = transport.resolve()?;
    let bytes = match resolved {
        Transport::Auto => return Err("automatic transport was not resolved".into()),
        Transport::Hid => {
            if transport.hid.is_none() {
                transport.hid = Some(HidManagementSession::open()?);
            }
            transport
                .hid
                .as_mut()
                .ok_or("HID session initialization produced no session")?
                .exchange(request, DEFAULT_TIMEOUT)?
        }
        Transport::Ble(address) => {
            ble_request(address.as_deref(), request, DEFAULT_TIMEOUT).await?
        }
    };
    let response = client
        .accept(&bytes)
        .map_err(|error| format!("invalid firmware response: {error:?}"))?;
    Ok(response)
}

fn resolve_auto_transport() -> Result<Transport, Box<dyn Error>> {
    let api = HidApi::new()?;
    choose_auto_transport(
        api.device_list()
            .filter(|device| is_management_hid(device))
            .count(),
    )
}

fn choose_auto_transport(hid_count: usize) -> Result<Transport, Box<dyn Error>> {
    match hid_count {
        0 => Ok(Transport::Ble(None)),
        1 => Ok(Transport::Hid),
        _ => Err("multiple HIDShift management HID interfaces found; specify --ble or disconnect all but one".into()),
    }
}

fn ensure_ok(response: ManagementResponse) -> Result<(), Box<dyn Error>> {
    (response.result == ManagementResult::Ok)
        .then_some(())
        .ok_or_else(|| result_message(response.result).into())
}

struct HidManagementSession {
    _api: HidApi,
    device: HidDevice,
}

impl HidManagementSession {
    fn open() -> Result<Self, Box<dyn Error>> {
        let api = HidApi::new()?;
        let candidates = api
            .device_list()
            .filter(|device| is_management_hid(device))
            .collect::<Vec<_>>();
        let info = match candidates.as_slice() {
            [] => return Err("HIDShift management HID interface not found".into()),
            [info] => *info,
            _ => return Err("multiple HIDShift management HID interfaces found".into()),
        };
        let device = info.open_device(&api)?;
        Ok(Self { _api: api, device })
    }

    fn exchange(
        &mut self,
        request: PendingRequest,
        timeout: Duration,
    ) -> Result<[u8; MANAGEMENT_RESPONSE_LEN], Box<dyn Error>> {
        self.device.write(&encode_hid_request(request))?;
        let deadline = Instant::now() + timeout;
        let mut packet = [0u8; 64];
        while Instant::now() < deadline {
            let length = self.device.read_timeout(&mut packet, 100)?;
            if let Some(HidManagementFrame::Response(response)) =
                decode_hid_input_packet(&packet[..length])
                && response[1] == request.request().request_id
            {
                return Ok(response);
            }
        }
        Err("timed out waiting for HIDShift on USB HID".into())
    }
}

fn is_management_hid(device: &hidapi::DeviceInfo) -> bool {
    matches!(device.bus_type(), BusType::Usb)
        && is_management_hid_identity(
            device.vendor_id(),
            device.product_id(),
            device.usage_page(),
            device.usage(),
        )
}

async fn ble_request(
    requested_address: Option<&str>,
    request: PendingRequest,
    timeout_duration: Duration,
) -> Result<[u8; MANAGEMENT_RESPONSE_LEN], Box<dyn Error>> {
    let manager = Manager::new().await?;
    let adapters = manager.adapters().await?;
    let adapter = adapters
        .into_iter()
        .next()
        .ok_or("no Bluetooth adapter found")?;
    let service_uuid = Uuid::parse_str(MANAGEMENT_SERVICE_UUID)?;
    adapter
        .start_scan(ScanFilter {
            services: vec![service_uuid],
        })
        .await?;

    let peripheral = tokio::time::timeout(
        timeout_duration,
        find_peripheral(&adapter, requested_address),
    )
    .await
    .map_err(|_| "timed out scanning for HIDShift")??;
    adapter.stop_scan().await?;

    if !peripheral.is_connected().await? {
        peripheral.connect().await?;
    }
    peripheral.discover_services().await?;
    let request_uuid = Uuid::parse_str(MANAGEMENT_REQUEST_UUID)?;
    let response_uuid = Uuid::parse_str(MANAGEMENT_RESPONSE_UUID)?;
    let characteristics = peripheral.characteristics();
    let request_characteristic = characteristics
        .iter()
        .find(|characteristic| characteristic.uuid == request_uuid)
        .ok_or("management request characteristic not found")?;
    let response_characteristic = characteristics
        .iter()
        .find(|characteristic| characteristic.uuid == response_uuid)
        .ok_or("management response characteristic not found")?;
    if !response_characteristic
        .properties
        .contains(CharPropFlags::NOTIFY)
    {
        return Err("management response characteristic cannot notify".into());
    }

    let mut notifications = peripheral.notifications().await?;
    peripheral.subscribe(response_characteristic).await?;
    peripheral
        .write(
            request_characteristic,
            &request.encode(),
            WriteType::WithResponse,
        )
        .await?;

    let response = tokio::time::timeout(timeout_duration, async {
        while let Some(notification) = notifications.next().await {
            if notification.uuid != response_uuid
                || notification.value.len() != MANAGEMENT_RESPONSE_LEN
            {
                continue;
            }
            let mut response = [0u8; MANAGEMENT_RESPONSE_LEN];
            response.copy_from_slice(&notification.value);
            if response[1] == request.request().request_id {
                return Ok::<[u8; MANAGEMENT_RESPONSE_LEN], Box<dyn Error>>(response);
            }
        }
        Err::<[u8; MANAGEMENT_RESPONSE_LEN], Box<dyn Error>>(
            "Bluetooth notification stream ended".into(),
        )
    })
    .await
    .map_err(|_| "timed out waiting for the Bluetooth response")??;

    // bluez-async removes several D-Bus match rules asynchronously when its
    // notification stream is dropped. Let those removals finish while the
    // session connection is still alive; otherwise short-lived CLI commands
    // can race session teardown and panic in bluez-async's Drop task.
    let _ = peripheral.unsubscribe(response_characteristic).await;
    drop(notifications);
    tokio::time::sleep(Duration::from_millis(25)).await;
    Ok(response)
}

async fn find_peripheral(
    adapter: &Adapter,
    requested_address: Option<&str>,
) -> Result<Peripheral, Box<dyn Error>> {
    loop {
        for peripheral in adapter.peripherals().await? {
            let properties = peripheral.properties().await?;
            let address_matches = requested_address.is_some_and(|address| {
                peripheral
                    .address()
                    .to_string()
                    .eq_ignore_ascii_case(address)
            });
            let name_matches = requested_address.is_none()
                && properties
                    .as_ref()
                    .and_then(|properties| properties.local_name.as_deref())
                    == Some("HIDShift");
            if address_matches || name_matches {
                return Ok(peripheral);
            }
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

fn print_response(response: ManagementResponse) {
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
        ManagementResponsePayload::Setting(setting) => {
            let descriptor = hidshift::setting_descriptor(setting.id);
            println!(
                "{:<20} {}  ({}, {})",
                descriptor.label,
                display_setting_value(descriptor, setting.value),
                descriptor.key,
                display_target(setting.target)
            );
        }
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
                "client session: {}",
                session
                    .host_id
                    .map(|host| host.0.to_string())
                    .unwrap_or_else(|| "wired".into())
            );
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

async fn print_devices(transport: &mut ManagementTransport) -> Result<(), Box<dyn Error>> {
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
        println!(
            "usb[{}]: {} ({:04x}:{:04x}) device={}{}{}{}",
            index,
            if name.is_empty() {
                "unknown".into()
            } else {
                String::from_utf8_lossy(&name).into_owned()
            },
            device.vendor_id,
            device.product_id,
            device.device_id,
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
        );
    }
    Ok(())
}

async fn print_mirror_candidates(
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

async fn print_history(transport: &mut ManagementTransport) -> Result<(), Box<dyn Error>> {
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

async fn print_settings(transport: &mut ManagementTransport) -> Result<(), Box<dyn Error>> {
    let schema = request(transport, ManagementCommand::GetSchema).await?;
    ensure_ok(schema)?;
    let ManagementResponsePayload::Schema(schema_info) = schema.payload else {
        return Err("schema payload missing".into());
    };
    if schema_info.version != hidshift::SETTINGS_SCHEMA_VERSION
        || schema_info.setting_count as usize != hidshift::SETTING_COUNT
        || schema_info.hash != hidshift::SETTINGS_SCHEMA_HASH
    {
        return Err("firmware settings schema does not match this CLI".into());
    }
    println!(
        "HIDShift settings (firmware {}.{}.{})",
        schema_info.firmware_major, schema_info.firmware_minor, schema_info.firmware_patch
    );
    let input_profiles = connected_input_profiles(transport).await?;
    let destination_targets = setting_destination_targets(transport).await?;
    for descriptor in SETTING_DESCRIPTORS {
        match descriptor.scope {
            SettingScope::Global => print_response(
                request(
                    transport,
                    ManagementCommand::GetSetting {
                        id: descriptor.id,
                        target: SettingTarget::Global,
                    },
                )
                .await?,
            ),
            SettingScope::Input => {
                for profile in input_profiles.iter().copied() {
                    print_response(
                        request(
                            transport,
                            ManagementCommand::GetSetting {
                                id: descriptor.id,
                                target: SettingTarget::Input(profile),
                            },
                        )
                        .await?,
                    );
                }
            }
            SettingScope::Destination => {
                for target in destination_targets.iter().copied() {
                    print_response(
                        request(
                            transport,
                            ManagementCommand::GetSetting {
                                id: descriptor.id,
                                target,
                            },
                        )
                        .await?,
                    );
                }
            }
        }
    }
    Ok(())
}

fn print_setting_description(key: &str) -> Result<(), Box<dyn Error>> {
    let descriptor = setting_by_key(key).ok_or_else(|| unknown_setting_message(key))?;
    println!("{} ({})", descriptor.label, descriptor.key);
    println!("  {}", descriptor.description);
    println!(
        "  対象: {}",
        match descriptor.scope {
            SettingScope::Global => "本体全体",
            SettingScope::Input => "USB入力プロファイル（--inputが必要）",
            SettingScope::Destination => "接続先（--destination wired|1..4が必要）",
        }
    );
    if descriptor.choices.is_empty() {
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

fn display_setting_value(descriptor: &hidshift::SettingDescriptor, value: i32) -> String {
    if descriptor.kind == hidshift::SettingValueKind::Bool {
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

fn parse_cli_setting_value(
    descriptor: &hidshift::SettingDescriptor,
    input: &str,
) -> Result<i32, Box<dyn Error>> {
    let normalized = input.trim();
    let value = if descriptor.kind == hidshift::SettingValueKind::Bool {
        match normalized.to_ascii_lowercase().as_str() {
            "on" | "true" | "yes" | "enable" => Some(1),
            "off" | "false" | "no" | "disable" => Some(0),
            _ => normalized.parse().ok(),
        }
    } else if descriptor.kind == hidshift::SettingValueKind::Choice {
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

fn choice_alias(id: hidshift::SettingId, input: &str) -> Option<i32> {
    use hidshift::SettingId;
    let input = input.to_ascii_lowercase();
    Some(match (id, input.as_str()) {
        (SettingId::BootTarget, "last") => 0,
        (SettingId::BootTarget, "slot-1" | "slot1") => 1,
        (SettingId::BootTarget, "slot-2" | "slot2") => 2,
        (SettingId::BootTarget, "slot-3" | "slot3") => 3,
        (SettingId::BootTarget, "slot-4" | "slot4") => 4,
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

fn choice_cli_name(id: hidshift::SettingId, value: i32) -> &'static str {
    use hidshift::SettingId;
    match (id, value) {
        (SettingId::BootTarget, 0) => "last",
        (SettingId::BootTarget, 1) => "slot-1",
        (SettingId::BootTarget, 2) => "slot-2",
        (SettingId::BootTarget, 3) => "slot-3",
        (SettingId::BootTarget, 4) => "slot-4",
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

fn unknown_setting_message(key: &str) -> String {
    let available = SETTING_DESCRIPTORS
        .iter()
        .map(|item| item.key)
        .collect::<Vec<_>>()
        .join(", ");
    format!("設定 '{key}' はありません。利用可能: {available}")
}

fn setting_command(
    key: &str,
    input: Option<u8>,
    destination: Option<&str>,
    value: Option<i32>,
) -> Result<ManagementCommand, Box<dyn Error>> {
    let descriptor = setting_by_key(key).ok_or("unknown setting key")?;
    let target = match (descriptor.scope, input, destination) {
        (SettingScope::Global, None, None) => SettingTarget::Global,
        (SettingScope::Input, Some(id @ 1..=8), None) => {
            SettingTarget::Input(hidshift::InputProfileId::new(id).ok_or("invalid input profile")?)
        }
        (SettingScope::Destination, None, Some("wired" | "usb")) => {
            SettingTarget::Destination(hidshift::OutputTarget::Wired)
        }
        (SettingScope::Destination, None, Some(value)) => {
            let id: u8 = value
                .parse()
                .map_err(|_| "destination must be wired or 1..4")?;
            if !(1..=4).contains(&id) {
                return Err("destination must be wired or 1..4".into());
            }
            SettingTarget::Destination(hidshift::OutputTarget::Ble(hidshift::HostId(id)))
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

fn display_target(target: SettingTarget) -> String {
    match target {
        SettingTarget::Global => "global".into(),
        SettingTarget::Input(profile) => format!("input {}", profile.get()),
        SettingTarget::Destination(hidshift::OutputTarget::Wired) => "destination wired".into(),
        SettingTarget::Destination(hidshift::OutputTarget::Ble(host)) => {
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
    if states.is_empty() {
        "empty".to_owned()
    } else {
        states.join(", ")
    }
}

const fn result_message(result: ManagementResult) -> &'static str {
    match result {
        ManagementResult::Ok => "ok",
        ManagementResult::InvalidHost => "invalid host slot",
        ManagementResult::HostNotFound => "host slot is not registered",
        ManagementResult::HostAlreadyBonded => "host slot is already bonded; forget it first",
        ManagementResult::InternalError => "firmware internal error",
        ManagementResult::InvalidName => "invalid host name",
        ManagementResult::InvalidSetting => "invalid setting, target, or value",
        ManagementResult::NotFound => "requested item was not found",
        ManagementResult::Unavailable => "requested feature is unavailable in this firmware",
    }
}

fn parse_arguments<I>(arguments: I) -> Result<Arguments, Box<dyn Error>>
where
    I: IntoIterator<Item = String>,
{
    let parsed =
        CliArgs::try_parse_from(std::iter::once("hidshiftctl".to_owned()).chain(arguments))?;
    let transport = if parsed.hid {
        Transport::Hid
    } else if parsed.ble {
        Transport::Ble(parsed.address)
    } else {
        Transport::Auto
    };
    let command = match parsed.command {
        CommandArgs::Destination { command } => match command {
            DestinationArgs::List => CliCommand::Destinations,
            DestinationArgs::Select { id } => {
                CliCommand::Request(ManagementCommand::SelectHost(HostId(id)))
            }
            DestinationArgs::Add { id } => {
                CliCommand::Request(ManagementCommand::StartPairing(HostId(id)))
            }
            DestinationArgs::Cancel => CliCommand::Request(ManagementCommand::CancelPairing),
            DestinationArgs::Forget { id } => {
                CliCommand::Request(ManagementCommand::ForgetHost(HostId(id)))
            }
            DestinationArgs::Rename { id, name } => {
                CliCommand::Request(ManagementCommand::SetHostName {
                    host_id: HostId(id),
                    name: hidshift::ManagementHostName::from_ascii(&name)
                        .map_err(|_| "name must be at most 12 printable ASCII characters")?,
                })
            }
        },
        CommandArgs::Input {
            command: InputArgs::List,
        } => CliCommand::Devices,
        CommandArgs::System { command } => match command {
            SystemArgs::Status => CliCommand::Request(ManagementCommand::GetSchema),
            SystemArgs::Settings => CliCommand::SettingsList,
        },
        CommandArgs::Support { command } => match command {
            SupportArgs::Status => CliCommand::Diagnostics,
            SupportArgs::Events => CliCommand::History,
        },
        CommandArgs::Wired { command } => match command {
            WiredArgs::Status => CliCommand::Request(ManagementCommand::GetOutputTargetStatus),
            WiredArgs::Standard => CliCommand::Request(ManagementCommand::ClearMirrorTarget),
            WiredArgs::OriginalList => CliCommand::MirrorList,
            WiredArgs::Original { id } => {
                CliCommand::Request(ManagementCommand::SetMirrorTarget(MirrorCandidateId(id)))
            }
        },
        CommandArgs::Overview => CliCommand::Overview,
        CommandArgs::Status => CliCommand::Request(ManagementCommand::GetStatus),
        CommandArgs::Devices => CliCommand::Devices,
        CommandArgs::Diagnostics => CliCommand::Diagnostics,
        CommandArgs::History => CliCommand::History,
        CommandArgs::Select { slot } => {
            CliCommand::Request(ManagementCommand::SelectHost(hidshift::HostId(slot)))
        }
        CommandArgs::Target { command } => match command {
            TargetArgs::Usb => CliCommand::Request(ManagementCommand::SelectOutputTarget(
                ManagementOutputTarget::Wired,
            )),
            TargetArgs::Ble { slot } => CliCommand::Request(ManagementCommand::SelectOutputTarget(
                ManagementOutputTarget::Ble(hidshift::HostId(slot)),
            )),
            TargetArgs::Status => CliCommand::Request(ManagementCommand::GetOutputTargetStatus),
        },
        CommandArgs::Mirror { command } => match command {
            MirrorArgs::List => CliCommand::MirrorList,
            MirrorArgs::Select { candidate } => CliCommand::Request(
                ManagementCommand::SetMirrorTarget(MirrorCandidateId(candidate)),
            ),
            MirrorArgs::Clear => CliCommand::Request(ManagementCommand::ClearMirrorTarget),
            MirrorArgs::Status => CliCommand::Request(ManagementCommand::GetOutputTargetStatus),
        },
        CommandArgs::Pair { slot } => {
            CliCommand::Request(ManagementCommand::StartPairing(hidshift::HostId(slot)))
        }
        CommandArgs::PairCancel => CliCommand::Request(ManagementCommand::CancelPairing),
        CommandArgs::Forget { slot } => {
            CliCommand::Request(ManagementCommand::ForgetHost(hidshift::HostId(slot)))
        }
        CommandArgs::Info { slot } => {
            CliCommand::Request(ManagementCommand::GetHostInfo(hidshift::HostId(slot)))
        }
        CommandArgs::Timing { slot } => {
            CliCommand::Request(ManagementCommand::GetHostTiming(hidshift::HostId(slot)))
        }
        CommandArgs::Name { slot, name } => CliCommand::Request(ManagementCommand::SetHostName {
            host_id: hidshift::HostId(slot),
            name: hidshift::ManagementHostName::from_ascii(&name)
                .map_err(|_| "名前は半角12文字以内で入力してください")?,
        }),
        CommandArgs::Settings { command } => match command {
            SettingsArgs::List => CliCommand::SettingsList,
            SettingsArgs::Describe { key } => CliCommand::SettingDescribe { key },
            SettingsArgs::Get {
                key,
                input,
                destination,
            } => CliCommand::SettingGet {
                key,
                input,
                destination,
            },
            SettingsArgs::Set {
                key,
                value,
                input,
                destination,
            } => {
                let descriptor =
                    setting_by_key(&key).ok_or_else(|| unknown_setting_message(&key))?;
                CliCommand::SettingSet {
                    key,
                    input,
                    destination,
                    value: parse_cli_setting_value(descriptor, &value)?,
                }
            }
        },
    };
    Ok(Arguments {
        transport,
        command,
        json: parsed.json,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_hid_and_ble_commands() {
        assert_eq!(
            parse_arguments(["--hid", "select", "3"].map(str::to_owned)).unwrap(),
            Arguments {
                transport: Transport::Hid,
                command: CliCommand::Request(ManagementCommand::SelectHost(hidshift::HostId(3))),
                json: false,
            }
        );
        assert_eq!(
            parse_arguments(["--ble", "status"].map(str::to_owned)).unwrap(),
            Arguments {
                transport: Transport::Ble(None),
                command: CliCommand::Request(ManagementCommand::GetStatus),
                json: false,
            }
        );
        assert_eq!(
            parse_arguments(["--ble", "name", "2", "Work PC"].map(str::to_owned)).unwrap(),
            Arguments {
                transport: Transport::Ble(None),
                command: CliCommand::Request(ManagementCommand::SetHostName {
                    host_id: hidshift::HostId(2),
                    name: hidshift::ManagementHostName::from_ascii("Work PC").unwrap(),
                }),
                json: false,
            }
        );
    }

    #[test]
    fn new_command_families_default_to_auto_transport_and_versioned_json() {
        assert_eq!(
            parse_arguments(["destination", "list", "--json"].map(str::to_owned)).unwrap(),
            Arguments {
                transport: Transport::Auto,
                command: CliCommand::Destinations,
                json: true,
            }
        );
        assert_eq!(
            parse_arguments(["input", "list"].map(str::to_owned))
                .unwrap()
                .command,
            CliCommand::Devices
        );
        assert_eq!(
            parse_arguments(["support", "events"].map(str::to_owned))
                .unwrap()
                .command,
            CliCommand::History
        );
        assert_eq!(
            parse_arguments(["wired", "standard"].map(str::to_owned))
                .unwrap()
                .command,
            CliCommand::Request(ManagementCommand::ClearMirrorTarget)
        );
    }

    #[test]
    fn auto_transport_never_guesses_between_multiple_usb_devices() {
        assert_eq!(choose_auto_transport(1).unwrap(), Transport::Hid);
        assert_eq!(choose_auto_transport(0).unwrap(), Transport::Ble(None));
        assert!(choose_auto_transport(2).is_err());
    }

    #[test]
    fn parses_wired_and_ble_output_target_commands() {
        assert_eq!(
            parse_arguments(["--hid", "target", "usb"].map(str::to_owned))
                .unwrap()
                .command,
            CliCommand::Request(ManagementCommand::SelectOutputTarget(
                ManagementOutputTarget::Wired
            ))
        );
        assert_eq!(
            parse_arguments(["--ble", "target", "ble", "4"].map(str::to_owned))
                .unwrap()
                .command,
            CliCommand::Request(ManagementCommand::SelectOutputTarget(
                ManagementOutputTarget::Ble(hidshift::HostId(4))
            ))
        );
        assert_eq!(
            parse_arguments(["--ble", "target", "status"].map(str::to_owned))
                .unwrap()
                .command,
            CliCommand::Request(ManagementCommand::GetOutputTargetStatus)
        );
        assert_eq!(
            parse_arguments(["--ble", "mirror", "list"].map(str::to_owned))
                .unwrap()
                .command,
            CliCommand::MirrorList
        );
    }

    #[test]
    fn rejects_invalid_cli_slots_and_extra_arguments() {
        assert!(parse_arguments(["--hid", "select", "0"].map(str::to_owned)).is_err());
        assert!(parse_arguments(["--ble", "pair", "5"].map(str::to_owned)).is_err());
        assert!(parse_arguments(["--ble", "status", "extra"].map(str::to_owned)).is_err());
    }

    #[test]
    fn parses_named_setting_values_and_input_profile_option() {
        assert_eq!(
            parse_arguments(
                [
                    "--hid",
                    "settings",
                    "set",
                    "physical_keyboard_layout",
                    "jis",
                    "--input",
                    "2",
                ]
                .map(str::to_owned)
            )
            .unwrap()
            .command,
            CliCommand::SettingSet {
                key: "physical_keyboard_layout".into(),
                input: Some(2),
                destination: None,
                value: 2,
            }
        );
        assert_eq!(
            parse_cli_setting_value(setting_by_key("auto_reconnect").unwrap(), "off").unwrap(),
            0
        );
        assert_eq!(
            parse_cli_setting_value(setting_by_key("mouse_sensitivity_percent").unwrap(), "125%")
                .unwrap(),
            125
        );
        assert_eq!(
            parse_arguments(
                [
                    "--hid",
                    "settings",
                    "set",
                    "destination_platform",
                    "macos",
                    "--destination",
                    "2"
                ]
                .map(str::to_owned)
            )
            .unwrap()
            .command,
            CliCommand::SettingSet {
                key: "destination_platform".into(),
                input: None,
                destination: Some("2".into()),
                value: 2,
            }
        );
    }

    #[test]
    fn setting_value_errors_point_to_describe_command() {
        let error =
            parse_cli_setting_value(setting_by_key("mouse_sensitivity_percent").unwrap(), "500%")
                .unwrap_err()
                .to_string();
        assert!(error.contains("settings describe mouse_sensitivity_percent"));
    }

    #[test]
    fn setting_description_does_not_require_a_device_transport() {
        assert_eq!(
            parse_arguments(
                ["settings", "describe", "physical_keyboard_layout"].map(str::to_owned),
            )
            .unwrap(),
            Arguments {
                transport: Transport::Auto,
                command: CliCommand::SettingDescribe {
                    key: "physical_keyboard_layout".into(),
                },
                json: false,
            }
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
