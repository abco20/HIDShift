use std::error::Error;

use clap::{ArgGroup, Parser, Subcommand};
use hidshift::{
    ids::HostId,
    management::{ManagementCommand, ManagementOutputTarget},
    output_target::MirrorCandidateId,
    settings::setting_by_key,
};

use crate::settings::{parse_cli_setting_value, unknown_setting_message};
use crate::transport::Transport;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct Arguments {
    pub(super) transport: Transport,
    pub(super) command: CliCommand,
    pub(super) json: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum CliCommand {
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
    /// Bluetooth接続先を一覧・選択・登録・接続管理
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
        #[arg(value_parser = clap::value_parser!(u8).range(1..=hidshift::ids::HOST_SLOT_MAX as i64))]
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
        #[arg(value_parser = clap::value_parser!(u8).range(1..=hidshift::ids::HOST_SLOT_MAX as i64))]
        slot: u8,
    },
    #[command(hide = true)]
    /// 実行中のペアリングを中止
    PairCancel,
    #[command(hide = true)]
    /// スロットに登録された機器を削除
    Forget {
        #[arg(value_parser = clap::value_parser!(u8).range(1..=hidshift::ids::HOST_SLOT_MAX as i64))]
        slot: u8,
    },
    #[command(hide = true)]
    /// 接続を切断し、再接続を一時停止
    Disconnect {
        #[arg(value_parser = clap::value_parser!(u8).range(1..=hidshift::ids::HOST_SLOT_MAX as i64))]
        slot: u8,
    },
    #[command(hide = true)]
    /// 再接続の一時停止を解除して接続を開始
    Connect {
        #[arg(value_parser = clap::value_parser!(u8).range(1..=hidshift::ids::HOST_SLOT_MAX as i64))]
        slot: u8,
    },
    #[command(hide = true)]
    /// スロットの機器名と状態を表示
    Info {
        #[arg(value_parser = clap::value_parser!(u8).range(1..=hidshift::ids::HOST_SLOT_MAX as i64))]
        slot: u8,
    },
    #[command(hide = true)]
    /// スロットの最終接続情報を表示
    Timing {
        #[arg(value_parser = clap::value_parser!(u8).range(1..=hidshift::ids::HOST_SLOT_MAX as i64))]
        slot: u8,
    },
    #[command(hide = true)]
    /// スロットの表示名を変更（空文字列で自動名に戻す）
    Name {
        #[arg(value_parser = clap::value_parser!(u8).range(1..=hidshift::ids::HOST_SLOT_MAX as i64))]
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
        #[arg(value_parser = clap::value_parser!(u8).range(1..=hidshift::ids::HOST_SLOT_MAX as i64))]
        id: u8,
    },
    /// 新しい接続先のペアリングを開始
    Add {
        #[arg(value_parser = clap::value_parser!(u8).range(1..=hidshift::ids::HOST_SLOT_MAX as i64))]
        id: u8,
    },
    /// ペアリングを中止
    Cancel,
    /// 登録を解除
    Forget {
        #[arg(value_parser = clap::value_parser!(u8).range(1..=hidshift::ids::HOST_SLOT_MAX as i64))]
        id: u8,
    },
    /// 接続を切断し、再接続を一時停止
    Disconnect {
        #[arg(value_parser = clap::value_parser!(u8).range(1..=hidshift::ids::HOST_SLOT_MAX as i64))]
        id: u8,
    },
    /// 再接続の一時停止を解除して接続を開始
    Connect {
        #[arg(value_parser = clap::value_parser!(u8).range(1..=hidshift::ids::HOST_SLOT_MAX as i64))]
        id: u8,
    },
    /// 表示名を変更
    Rename {
        #[arg(value_parser = clap::value_parser!(u8).range(1..=hidshift::ids::HOST_SLOT_MAX as i64))]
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
    /// BLEスロットを有線USBと紐づける。スロット省略時は現在の紐づけを表示
    Link {
        #[arg(value_parser = clap::value_parser!(u8).range(1..=hidshift::ids::HOST_SLOT_MAX as i64))]
        slot: Option<u8>,
    },
    /// 有線USBとBLEスロットの紐づけを解除
    Unlink,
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
        #[arg(value_parser = clap::value_parser!(u8).range(1..=hidshift::ids::HOST_SLOT_MAX as i64))]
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
        /// `input list` の profile 番号
        #[arg(long, value_name = "PROFILE_ID", value_parser = clap::value_parser!(u8).range(1..=8))]
        input: Option<u8>,
        #[arg(long, conflicts_with = "input", value_name = "wired|1..8")]
        destination: Option<String>,
    },
    /// 設定値を変更（例: on, slot-2, jis, 125%）
    Set {
        key: String,
        value: String,
        /// `input list` の profile 番号
        #[arg(long, value_name = "PROFILE_ID", value_parser = clap::value_parser!(u8).range(1..=8))]
        input: Option<u8>,
        #[arg(long, conflicts_with = "input", value_name = "wired|1..8")]
        destination: Option<String>,
    },
}

pub(super) fn parse_arguments<I>(arguments: I) -> Result<Arguments, Box<dyn Error>>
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
            DestinationArgs::Select { id } => CliCommand::Request(
                ManagementCommand::SelectOutputTarget(ManagementOutputTarget::Ble(HostId(id))),
            ),
            DestinationArgs::Add { id } => {
                CliCommand::Request(ManagementCommand::StartPairing(HostId(id)))
            }
            DestinationArgs::Cancel => CliCommand::Request(ManagementCommand::CancelPairing),
            DestinationArgs::Forget { id } => {
                CliCommand::Request(ManagementCommand::ForgetHost(HostId(id)))
            }
            DestinationArgs::Disconnect { id } => {
                CliCommand::Request(ManagementCommand::DisconnectHost(HostId(id)))
            }
            DestinationArgs::Connect { id } => {
                CliCommand::Request(ManagementCommand::ConnectHost(HostId(id)))
            }
            DestinationArgs::Rename { id, name } => {
                CliCommand::Request(ManagementCommand::SetHostName {
                    host_id: HostId(id),
                    name: hidshift::management::ManagementHostName::from_ascii(&name)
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
            WiredArgs::Link { slot: None } => CliCommand::Request(ManagementCommand::GetBondState),
            WiredArgs::Link { slot: Some(slot) } => {
                CliCommand::Request(ManagementCommand::SetWiredHostLink {
                    ble_host: Some(HostId(slot)),
                    expected_generation: None,
                })
            }
            WiredArgs::Unlink => CliCommand::Request(ManagementCommand::SetWiredHostLink {
                ble_host: None,
                expected_generation: None,
            }),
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
        CommandArgs::Select { slot } => CliCommand::Request(ManagementCommand::SelectOutputTarget(
            ManagementOutputTarget::Ble(HostId(slot)),
        )),
        CommandArgs::Target { command } => match command {
            TargetArgs::Usb => CliCommand::Request(ManagementCommand::SelectOutputTarget(
                ManagementOutputTarget::Wired,
            )),
            TargetArgs::Ble { slot } => CliCommand::Request(ManagementCommand::SelectOutputTarget(
                ManagementOutputTarget::Ble(hidshift::ids::HostId(slot)),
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
            CliCommand::Request(ManagementCommand::StartPairing(hidshift::ids::HostId(slot)))
        }
        CommandArgs::PairCancel => CliCommand::Request(ManagementCommand::CancelPairing),
        CommandArgs::Forget { slot } => {
            CliCommand::Request(ManagementCommand::ForgetHost(hidshift::ids::HostId(slot)))
        }
        CommandArgs::Disconnect { slot } => {
            CliCommand::Request(ManagementCommand::DisconnectHost(HostId(slot)))
        }
        CommandArgs::Connect { slot } => {
            CliCommand::Request(ManagementCommand::ConnectHost(HostId(slot)))
        }
        CommandArgs::Info { slot } => {
            CliCommand::Request(ManagementCommand::GetHostInfo(hidshift::ids::HostId(slot)))
        }
        CommandArgs::Timing { slot } => CliCommand::Request(ManagementCommand::GetHostTiming(
            hidshift::ids::HostId(slot),
        )),
        CommandArgs::Name { slot, name } => CliCommand::Request(ManagementCommand::SetHostName {
            host_id: hidshift::ids::HostId(slot),
            name: hidshift::management::ManagementHostName::from_ascii(&name)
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
                command: CliCommand::Request(ManagementCommand::SelectOutputTarget(
                    ManagementOutputTarget::Ble(HostId(3))
                )),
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
                    host_id: hidshift::ids::HostId(2),
                    name: hidshift::management::ManagementHostName::from_ascii("Work PC").unwrap(),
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
    fn wired_links_can_be_managed_without_companion() {
        for (args, command) in [
            (&["wired", "link"][..], ManagementCommand::GetBondState),
            (
                &["wired", "link", "2"][..],
                ManagementCommand::SetWiredHostLink {
                    ble_host: Some(HostId(2)),
                    expected_generation: None,
                },
            ),
            (
                &["wired", "unlink"][..],
                ManagementCommand::SetWiredHostLink {
                    ble_host: None,
                    expected_generation: None,
                },
            ),
        ] {
            assert_eq!(
                parse_arguments(args.iter().map(|arg| (*arg).to_owned()))
                    .unwrap()
                    .command,
                CliCommand::Request(command)
            );
        }
    }

    #[test]
    fn parses_wired_and_ble_output_target_commands() {
        assert_eq!(
            parse_arguments(["destination", "select", "3"].map(str::to_owned))
                .unwrap()
                .command,
            CliCommand::Request(ManagementCommand::SelectOutputTarget(
                ManagementOutputTarget::Ble(HostId(3))
            ))
        );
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
                ManagementOutputTarget::Ble(hidshift::ids::HostId(4))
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
        assert!(parse_arguments(["--ble", "pair", "9"].map(str::to_owned)).is_err());
        assert!(parse_arguments(["--ble", "status", "extra"].map(str::to_owned)).is_err());
    }

    #[test]
    fn parses_manual_host_connection_commands_and_rejects_invalid_slots() {
        for (name, slot, command) in [
            (
                "disconnect",
                "1",
                ManagementCommand::DisconnectHost(HostId(1)),
            ),
            ("connect", "4", ManagementCommand::ConnectHost(HostId(4))),
        ] {
            assert_eq!(
                parse_arguments(["destination", name, slot, "--json"].map(str::to_owned)).unwrap(),
                Arguments {
                    transport: Transport::Auto,
                    command: CliCommand::Request(command),
                    json: true,
                }
            );
            assert_eq!(
                parse_arguments([name, slot].map(str::to_owned))
                    .unwrap()
                    .command,
                CliCommand::Request(command)
            );
            for invalid_slot in ["0", "9"] {
                assert!(
                    parse_arguments(["destination", name, invalid_slot].map(str::to_owned))
                        .is_err()
                );
                assert!(parse_arguments([name, invalid_slot].map(str::to_owned)).is_err());
            }
        }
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
}
