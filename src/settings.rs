//! Management settings schema shared by firmware, CLI, and Web UI.
//!
//! `settings_schema!` is the single source of truth. Adding an entry generates
//! the stable wire ID, descriptor table, defaults, validation, and lookup code.

use crate::input::{KeyUsage, ModifierState};
use crate::input_profile::InputProfileId;
use crate::key_mapping::{
    ConsumerRemap, DestinationMappingSettings, KeyRemap, PhysicalKeyboardLayout,
};
use crate::output_target::OutputTarget;

pub const SETTINGS_SCHEMA_VERSION: u16 = 2;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum SettingValueKind {
    Bool = 0,
    Integer = 1,
    Choice = 2,
    HidUsage = 3,
    KeyboardShortcut = 4,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct KeyboardShortcut {
    pub modifiers: ModifierState,
    pub key: KeyUsage,
}

impl Default for KeyboardShortcut {
    fn default() -> Self {
        Self::DISABLED
    }
}

impl KeyboardShortcut {
    pub const DISABLED: Self = Self {
        modifiers: ModifierState::empty(),
        key: KeyUsage(0),
    };

    pub const fn new(modifiers: ModifierState, key: KeyUsage) -> Option<Self> {
        if key.0 == 0 || (key.0 >= 0xe0 && key.0 <= 0xe7) {
            None
        } else {
            Some(Self { modifiers, key })
        }
    }

    pub const fn from_packed(value: u16) -> Option<Self> {
        let key = KeyUsage(value as u8);
        if key.0 == 0 {
            Some(Self::DISABLED)
        } else {
            Self::new(ModifierState::from_bits_retain((value >> 8) as u8), key)
        }
    }

    pub const fn packed(self) -> u16 {
        u16::from_le_bytes([self.key.0, self.modifiers.bits()])
    }

    pub const fn is_enabled(self) -> bool {
        self.key.0 != 0
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum SettingScope {
    Global = 0,
    Input = 1,
    Destination = 2,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SettingChoice {
    pub value: i32,
    pub label: &'static str,
}

const NO_CHOICES: &[SettingChoice] = &[];
const TARGET_CHOICES: &[SettingChoice] = &[
    SettingChoice {
        value: 0,
        label: "最後に使用した接続先",
    },
    SettingChoice {
        value: 1,
        label: "スロット 1",
    },
    SettingChoice {
        value: 2,
        label: "スロット 2",
    },
    SettingChoice {
        value: 3,
        label: "スロット 3",
    },
    SettingChoice {
        value: 4,
        label: "スロット 4",
    },
    SettingChoice {
        value: 5,
        label: "スロット 5",
    },
    SettingChoice {
        value: 6,
        label: "スロット 6",
    },
    SettingChoice {
        value: 7,
        label: "スロット 7",
    },
    SettingChoice {
        value: 8,
        label: "スロット 8",
    },
];
const BUTTON_ACTION_CHOICES: &[SettingChoice] = &[
    SettingChoice {
        value: 0,
        label: "何もしない",
    },
    SettingChoice {
        value: 1,
        label: "次の接続先へ切り替え",
    },
    SettingChoice {
        value: 2,
        label: "ペアリングを開始",
    },
    SettingChoice {
        value: 3,
        label: "現在の機器を登録解除",
    },
];
const KEYBOARD_LAYOUT_CHOICES: &[SettingChoice] = &[
    SettingChoice {
        value: 0,
        label: "未指定・そのまま",
    },
    SettingChoice {
        value: 1,
        label: "US ANSI",
    },
    SettingChoice {
        value: 2,
        label: "日本語 JIS",
    },
    SettingChoice {
        value: 3,
        label: "ISO",
    },
];
const HOST_LAYOUT_CHOICES: &[SettingChoice] = &[
    SettingChoice {
        value: 0,
        label: "変換しない",
    },
    SettingChoice {
        value: 1,
        label: "US",
    },
    SettingChoice {
        value: 2,
        label: "日本語 JIS",
    },
];
const HOST_PLATFORM_CHOICES: &[SettingChoice] = &[
    SettingChoice {
        value: 0,
        label: "汎用",
    },
    SettingChoice {
        value: 1,
        label: "Windows",
    },
    SettingChoice {
        value: 2,
        label: "macOS",
    },
    SettingChoice {
        value: 3,
        label: "Linux",
    },
];
const MODIFIER_PRESET_CHOICES: &[SettingChoice] = &[
    SettingChoice {
        value: 0,
        label: "変更しない",
    },
    SettingChoice {
        value: 1,
        label: "Macの物理位置",
    },
];
const LOG_LEVEL_CHOICES: &[SettingChoice] = &[
    SettingChoice {
        value: 0,
        label: "エラーのみ",
    },
    SettingChoice {
        value: 1,
        label: "警告以上",
    },
    SettingChoice {
        value: 2,
        label: "通常（推奨）",
    },
];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SettingDescriptor {
    pub id: SettingId,
    pub key: &'static str,
    pub label: &'static str,
    pub description: &'static str,
    pub kind: SettingValueKind,
    pub scope: SettingScope,
    pub default: i32,
    pub min: i32,
    pub max: i32,
    pub step: u16,
    pub unit: &'static str,
    pub choices: &'static [SettingChoice],
    pub restart_required: bool,
}

impl SettingDescriptor {
    pub fn applies_to(&self, target: SettingTarget) -> bool {
        self.scope == target.scope()
    }
}

macro_rules! settings_schema {
    ($(
        $variant:ident = $id:literal => {
            key: $key:literal, label: $label:literal, description: $description:literal,
            kind: $kind:ident, scope: $scope:ident, default: $default:literal,
            min: $min:literal, max: $max:literal, step: $step:literal,
            unit: $unit:literal, choices: $choices:ident,
            restart: $restart:literal, batch_bits: $bits:literal
        }
    ),+ $(,)?) => {
        #[derive(Clone, Copy, Debug, Eq, PartialEq)]
        #[repr(u16)]
        pub enum SettingId { $($variant = $id),+ }

        pub const SETTING_DESCRIPTORS: &[SettingDescriptor] = &[$(
            SettingDescriptor {
                id: SettingId::$variant,
                key: $key,
                label: $label,
                description: $description,
                kind: SettingValueKind::$kind,
                scope: SettingScope::$scope,
                default: $default,
                min: $min,
                max: $max,
                step: $step,
                unit: $unit,
                choices: $choices,
                restart_required: $restart,
            }
        ),+];

        const _: () = { $(assert!($bits >= 1 && $bits <= 16);)+ };

        impl SettingId {
            pub(crate) const fn batch_bits(self) -> u8 {
                match self { $(Self::$variant => $bits,)+ }
            }

            pub const fn from_u16(value: u16) -> Option<Self> {
                match value { $($id => Some(Self::$variant),)+ _ => None }
            }
        }
    };
}

settings_schema! {
    BootTarget = 1 => {
        key: "boot_target", label: "起動時の接続先", description: "0は最後の接続先、1〜8は固定スロットです",
        kind: Choice, scope: Global, default: 0, min: 0, max: 8, step: 1, unit: "", choices: TARGET_CHOICES, restart: false, batch_bits: 8
    },
    RestoreLastTarget = 2 => {
        key: "restore_last_target", label: "最後の接続先を復元", description: "再起動時に最後に選択した接続先を復元します",
        kind: Bool, scope: Global, default: 1, min: 0, max: 1, step: 1, unit: "", choices: NO_CHOICES, restart: false, batch_bits: 1
    },
    AutoReconnect = 3 => {
        key: "auto_reconnect", label: "自動再接続", description: "保存済み接続先からの接続を起動時から受け付けます",
        kind: Bool, scope: Global, default: 1, min: 0, max: 1, step: 1, unit: "", choices: NO_CHOICES, restart: true, batch_bits: 1
    },
    ButtonShortAction = 5 => {
        key: "button_short_action", label: "短押し操作", description: "0:なし 1:次の接続先 2:ペアリング 3:bond削除",
        kind: Choice, scope: Global, default: 1, min: 0, max: 3, step: 1, unit: "", choices: BUTTON_ACTION_CHOICES, restart: false, batch_bits: 8
    },
    ButtonLongAction = 6 => {
        key: "button_long_action", label: "長押し操作", description: "0:なし 1:次の接続先 2:ペアリング 3:bond削除",
        kind: Choice, scope: Global, default: 2, min: 0, max: 3, step: 1, unit: "", choices: BUTTON_ACTION_CHOICES, restart: false, batch_bits: 8
    },
    ButtonVeryLongAction = 7 => {
        key: "button_very_long_action", label: "超長押し操作", description: "0:なし 1:次の接続先 2:ペアリング 3:bond削除",
        kind: Choice, scope: Global, default: 3, min: 0, max: 3, step: 1, unit: "", choices: BUTTON_ACTION_CHOICES, restart: false, batch_bits: 8
    },
    PhysicalKeyboardLayout = 8 => {
        key: "physical_keyboard_layout", label: "物理キーボード配列", description: "このUSBキーボードの物理配列です",
        kind: Choice, scope: Input, default: 0, min: 0, max: 3, step: 1, unit: "", choices: KEYBOARD_LAYOUT_CHOICES, restart: false, batch_bits: 2
    },
    RemapFromUsage = 9 => {
        key: "remap_from_usage", label: "変更元キー", description: "USB HID Usage ID。0でリマップ無効です",
        kind: HidUsage, scope: Input, default: 0, min: 0, max: 255, step: 1, unit: "", choices: NO_CHOICES, restart: false, batch_bits: 8
    },
    RemapToUsage = 10 => {
        key: "remap_to_usage", label: "変更先キー", description: "送信するUSB HID Usage IDです",
        kind: HidUsage, scope: Input, default: 0, min: 0, max: 255, step: 1, unit: "", choices: NO_CHOICES, restart: false, batch_bits: 8
    },
    MouseSensitivityPercent = 11 => {
        key: "mouse_sensitivity_percent", label: "マウス感度", description: "移動量の倍率を百分率で指定します",
        kind: Integer, scope: Input, default: 100, min: 10, max: 400, step: 5, unit: "%", choices: NO_CHOICES, restart: false, batch_bits: 16
    },
    ScrollMultiplierPercent = 12 => {
        key: "scroll_multiplier_percent", label: "スクロール倍率", description: "ホイール移動量の倍率を百分率で指定します",
        kind: Integer, scope: Input, default: 100, min: 10, max: 400, step: 5, unit: "%", choices: NO_CHOICES, restart: false, batch_bits: 16
    },
    ConsumerFromUsage = 13 => {
        key: "consumer_from_usage", label: "Consumer変更元", description: "Consumer Control Usage ID。0で無効です",
        kind: HidUsage, scope: Input, default: 0, min: 0, max: 1023, step: 1, unit: "", choices: NO_CHOICES, restart: false, batch_bits: 16
    },
    ConsumerToUsage = 14 => {
        key: "consumer_to_usage", label: "Consumer変更先", description: "送信するConsumer Control Usage IDです",
        kind: HidUsage, scope: Input, default: 0, min: 0, max: 1023, step: 1, unit: "", choices: NO_CHOICES, restart: false, batch_bits: 16
    },
    LogLevel = 15 => {
        key: "log_level", label: "ログレベル", description: "0:error 1:warn 2:info",
        kind: Choice, scope: Global, default: 2, min: 0, max: 2, step: 1, unit: "", choices: LOG_LEVEL_CHOICES, restart: false, batch_bits: 8
    },
    TargetSwitchShortcut = 16 => {
        key: "target_switch_shortcut", label: "接続先切替ショートカット", description: "物理キーボードごとに次の接続先へ切り替えます",
        kind: KeyboardShortcut, scope: Input, default: 0, min: 0, max: 65535, step: 1, unit: "", choices: NO_CHOICES, restart: false, batch_bits: 16
    },
    DestinationPlatform = 17 => {
        key: "destination_platform", label: "接続先OS", description: "Companionが動作しているPCでは自動認識します。キー変換は自動変更しません",
        kind: Choice, scope: Destination, default: 0, min: 0, max: 3, step: 1, unit: "", choices: HOST_PLATFORM_CHOICES, restart: false, batch_bits: 2
    },
    DestinationKeyboardLayout = 18 => {
        key: "destination_keyboard_layout", label: "接続先のキーボード配列", description: "接続先OSで選択している配列です",
        kind: Choice, scope: Destination, default: 0, min: 0, max: 2, step: 1, unit: "", choices: HOST_LAYOUT_CHOICES, restart: false, batch_bits: 2
    },
    DestinationModifierPreset = 19 => {
        key: "destination_modifier_preset", label: "修飾キー配置", description: "Macの物理位置ではAltとGUIを左右それぞれ交換します",
        kind: Choice, scope: Destination, default: 0, min: 0, max: 1, step: 1, unit: "", choices: MODIFIER_PRESET_CHOICES, restart: false, batch_bits: 1
    },
    DestinationRemapFromUsage = 20 => {
        key: "destination_remap_from_usage", label: "接続先の変更元キー", description: "接続先だけで置き換えるUSB HID Usage ID。0で無効です",
        kind: HidUsage, scope: Destination, default: 0, min: 0, max: 255, step: 1, unit: "", choices: NO_CHOICES, restart: false, batch_bits: 8
    },
    DestinationRemapToUsage = 21 => {
        key: "destination_remap_to_usage", label: "接続先の変更先キー", description: "0にするとキーを無効化します",
        kind: HidUsage, scope: Destination, default: 0, min: 0, max: 255, step: 1, unit: "", choices: NO_CHOICES, restart: false, batch_bits: 8
    },
    DestinationConsumerFromUsage = 22 => {
        key: "destination_consumer_from_usage", label: "接続先のConsumer変更元", description: "Consumer Control Usage ID。0で無効です",
        kind: HidUsage, scope: Destination, default: 0, min: 0, max: 1023, step: 1, unit: "", choices: NO_CHOICES, restart: false, batch_bits: 16
    },
    DestinationConsumerToUsage = 23 => {
        key: "destination_consumer_to_usage", label: "接続先のConsumer変更先", description: "0にすると操作を無効化します",
        kind: HidUsage, scope: Destination, default: 0, min: 0, max: 1023, step: 1, unit: "", choices: NO_CHOICES, restart: false, batch_bits: 16
    },
    DestinationChord1From = 24 => {
        key: "destination_chord_1_from", label: "ショートカット1・変換元", description: "修飾キーとキーが完全一致した場合だけ変換します",
        kind: KeyboardShortcut, scope: Destination, default: 0, min: 0, max: 65535, step: 1, unit: "", choices: NO_CHOICES, restart: false, batch_bits: 16
    },
    DestinationChord1To = 25 => {
        key: "destination_chord_1_to", label: "ショートカット1・変換先", description: "変換後の修飾キーとキーです",
        kind: KeyboardShortcut, scope: Destination, default: 0, min: 0, max: 65535, step: 1, unit: "", choices: NO_CHOICES, restart: false, batch_bits: 16
    },
    DestinationChord2From = 26 => {
        key: "destination_chord_2_from", label: "ショートカット2・変換元", description: "修飾キーとキーが完全一致した場合だけ変換します",
        kind: KeyboardShortcut, scope: Destination, default: 0, min: 0, max: 65535, step: 1, unit: "", choices: NO_CHOICES, restart: false, batch_bits: 16
    },
    DestinationChord2To = 27 => {
        key: "destination_chord_2_to", label: "ショートカット2・変換先", description: "変換後の修飾キーとキーです",
        kind: KeyboardShortcut, scope: Destination, default: 0, min: 0, max: 65535, step: 1, unit: "", choices: NO_CHOICES, restart: false, batch_bits: 16
    },
    Remap2FromUsage = 28 => { key: "remap_2_from_usage", label: "補正キー2・変更元", description: "入力機器固有の補正。0で無効です", kind: HidUsage, scope: Input, default: 0, min: 0, max: 255, step: 1, unit: "", choices: NO_CHOICES, restart: false, batch_bits: 8 },
    Remap2ToUsage = 29 => { key: "remap_2_to_usage", label: "補正キー2・変更先", description: "0にするとキーを無効化します", kind: HidUsage, scope: Input, default: 0, min: 0, max: 255, step: 1, unit: "", choices: NO_CHOICES, restart: false, batch_bits: 8 },
    Remap3FromUsage = 30 => { key: "remap_3_from_usage", label: "補正キー3・変更元", description: "入力機器固有の補正。0で無効です", kind: HidUsage, scope: Input, default: 0, min: 0, max: 255, step: 1, unit: "", choices: NO_CHOICES, restart: false, batch_bits: 8 },
    Remap3ToUsage = 31 => { key: "remap_3_to_usage", label: "補正キー3・変更先", description: "0にするとキーを無効化します", kind: HidUsage, scope: Input, default: 0, min: 0, max: 255, step: 1, unit: "", choices: NO_CHOICES, restart: false, batch_bits: 8 },
    Remap4FromUsage = 32 => { key: "remap_4_from_usage", label: "補正キー4・変更元", description: "入力機器固有の補正。0で無効です", kind: HidUsage, scope: Input, default: 0, min: 0, max: 255, step: 1, unit: "", choices: NO_CHOICES, restart: false, batch_bits: 8 },
    Remap4ToUsage = 33 => { key: "remap_4_to_usage", label: "補正キー4・変更先", description: "0にするとキーを無効化します", kind: HidUsage, scope: Input, default: 0, min: 0, max: 255, step: 1, unit: "", choices: NO_CHOICES, restart: false, batch_bits: 8 },
    Consumer2FromUsage = 34 => { key: "consumer_2_from_usage", label: "Consumer補正2・変更元", description: "入力機器固有のConsumer補正。0で無効です", kind: HidUsage, scope: Input, default: 0, min: 0, max: 1023, step: 1, unit: "", choices: NO_CHOICES, restart: false, batch_bits: 16 },
    Consumer2ToUsage = 35 => { key: "consumer_2_to_usage", label: "Consumer補正2・変更先", description: "0にすると操作を無効化します", kind: HidUsage, scope: Input, default: 0, min: 0, max: 1023, step: 1, unit: "", choices: NO_CHOICES, restart: false, batch_bits: 16 },
    DestinationRemap2FromUsage = 36 => { key: "destination_remap_2_from_usage", label: "接続先キー2・変更元", description: "接続先固有の変換。0で無効です", kind: HidUsage, scope: Destination, default: 0, min: 0, max: 255, step: 1, unit: "", choices: NO_CHOICES, restart: false, batch_bits: 8 },
    DestinationRemap2ToUsage = 37 => { key: "destination_remap_2_to_usage", label: "接続先キー2・変更先", description: "0にするとキーを無効化します", kind: HidUsage, scope: Destination, default: 0, min: 0, max: 255, step: 1, unit: "", choices: NO_CHOICES, restart: false, batch_bits: 8 },
    DestinationRemap3FromUsage = 38 => { key: "destination_remap_3_from_usage", label: "接続先キー3・変更元", description: "接続先固有の変換。0で無効です", kind: HidUsage, scope: Destination, default: 0, min: 0, max: 255, step: 1, unit: "", choices: NO_CHOICES, restart: false, batch_bits: 8 },
    DestinationRemap3ToUsage = 39 => { key: "destination_remap_3_to_usage", label: "接続先キー3・変更先", description: "0にするとキーを無効化します", kind: HidUsage, scope: Destination, default: 0, min: 0, max: 255, step: 1, unit: "", choices: NO_CHOICES, restart: false, batch_bits: 8 },
    DestinationRemap4FromUsage = 40 => { key: "destination_remap_4_from_usage", label: "接続先キー4・変更元", description: "接続先固有の変換。0で無効です", kind: HidUsage, scope: Destination, default: 0, min: 0, max: 255, step: 1, unit: "", choices: NO_CHOICES, restart: false, batch_bits: 8 },
    DestinationRemap4ToUsage = 41 => { key: "destination_remap_4_to_usage", label: "接続先キー4・変更先", description: "0にするとキーを無効化します", kind: HidUsage, scope: Destination, default: 0, min: 0, max: 255, step: 1, unit: "", choices: NO_CHOICES, restart: false, batch_bits: 8 },
    DestinationConsumer2FromUsage = 42 => { key: "destination_consumer_2_from_usage", label: "接続先Consumer2・変更元", description: "接続先固有のConsumer変換。0で無効です", kind: HidUsage, scope: Destination, default: 0, min: 0, max: 1023, step: 1, unit: "", choices: NO_CHOICES, restart: false, batch_bits: 16 },
    DestinationConsumer2ToUsage = 43 => { key: "destination_consumer_2_to_usage", label: "接続先Consumer2・変更先", description: "0にすると操作を無効化します", kind: HidUsage, scope: Destination, default: 0, min: 0, max: 1023, step: 1, unit: "", choices: NO_CHOICES, restart: false, batch_bits: 16 },
}

pub const SETTING_COUNT: usize = SETTING_DESCRIPTORS.len();
pub const SETTINGS_SCHEMA_HASH: u32 =
    settings_schema_hash(SETTINGS_SCHEMA_VERSION, SETTING_DESCRIPTORS);

/// FNV-1a over fields that affect setting wire compatibility. Human-facing
/// labels/descriptions are intentionally excluded so translations do not
/// invalidate clients.
pub const fn settings_schema_hash(version: u16, descriptors: &[SettingDescriptor]) -> u32 {
    let mut hash = 0x811c_9dc5u32;
    hash = hash_u16(hash, version);
    hash = hash_u16(hash, descriptors.len() as u16);
    let mut index = 0;
    while index < descriptors.len() {
        let descriptor = &descriptors[index];
        hash = hash_u16(hash, descriptor.id as u16);
        hash = hash_bytes(hash, descriptor.key.as_bytes());
        hash = hash_byte(hash, 0);
        hash = hash_byte(hash, descriptor.kind as u8);
        hash = hash_byte(hash, descriptor.scope as u8);
        hash = hash_byte(hash, descriptor.id.batch_bits());
        hash = hash_i32(hash, descriptor.default);
        hash = hash_i32(hash, descriptor.min);
        hash = hash_i32(hash, descriptor.max);
        hash = hash_u16(hash, descriptor.step);
        hash = hash_byte(hash, descriptor.restart_required as u8);
        hash = hash_u16(hash, descriptor.choices.len() as u16);
        let mut choice = 0;
        while choice < descriptor.choices.len() {
            hash = hash_i32(hash, descriptor.choices[choice].value);
            choice += 1;
        }
        index += 1;
    }
    hash
}

const fn hash_bytes(mut hash: u32, bytes: &[u8]) -> u32 {
    let mut index = 0;
    while index < bytes.len() {
        hash = hash_byte(hash, bytes[index]);
        index += 1;
    }
    hash
}

const fn hash_byte(hash: u32, byte: u8) -> u32 {
    (hash ^ byte as u32).wrapping_mul(0x0100_0193)
}

const fn hash_u16(hash: u32, value: u16) -> u32 {
    hash_bytes(hash, &value.to_le_bytes())
}

const fn hash_i32(hash: u32, value: i32) -> u32 {
    hash_bytes(hash, &value.to_le_bytes())
}

pub const fn setting_descriptor(id: SettingId) -> &'static SettingDescriptor {
    let mut index = 0;
    while index < SETTING_DESCRIPTORS.len() {
        if SETTING_DESCRIPTORS[index].id as u16 == id as u16 {
            return &SETTING_DESCRIPTORS[index];
        }
        index += 1;
    }
    &SETTING_DESCRIPTORS[0]
}

pub fn setting_by_key(key: &str) -> Option<&'static SettingDescriptor> {
    SETTING_DESCRIPTORS
        .iter()
        .find(|setting| setting.key == key)
}

pub const fn validate_setting_value(id: SettingId, value: i32) -> bool {
    let descriptor = setting_descriptor(id);
    value >= descriptor.min && value <= descriptor.max
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GlobalSettings {
    pub boot_target: u8,
    pub restore_last_target: bool,
    pub auto_reconnect: bool,
    // Retained for the persisted settings layout.
    pub switch_release_delay_ms: u16,
    pub button_short_action: u8,
    pub button_long_action: u8,
    pub button_very_long_action: u8,
    pub log_level: u8,
}

impl Default for GlobalSettings {
    fn default() -> Self {
        Self {
            boot_target: 0,
            restore_last_target: true,
            auto_reconnect: true,
            switch_release_delay_ms: 20,
            button_short_action: 1,
            button_long_action: 2,
            button_very_long_action: 3,
            log_level: 2,
        }
    }
}

impl GlobalSettings {
    pub const DEFAULT: Self = Self {
        boot_target: 0,
        restore_last_target: true,
        auto_reconnect: true,
        switch_release_delay_ms: 20,
        button_short_action: 1,
        button_long_action: 2,
        button_very_long_action: 3,
        log_level: 2,
    };
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct InputSettings {
    pub physical_layout: PhysicalKeyboardLayout,
    pub key_corrections: [KeyRemap; crate::key_mapping::KEY_REMAP_CAPACITY],
    pub mouse_sensitivity_percent: u16,
    pub scroll_multiplier_percent: u16,
    pub consumer_corrections: [ConsumerRemap; crate::key_mapping::CONSUMER_REMAP_CAPACITY],
    pub target_switch_shortcut: KeyboardShortcut,
}

impl Default for InputSettings {
    fn default() -> Self {
        Self::DEFAULT
    }
}

impl InputSettings {
    pub const DEFAULT: Self = Self {
        physical_layout: PhysicalKeyboardLayout::Unspecified,
        key_corrections: [KeyRemap::DISABLED; crate::key_mapping::KEY_REMAP_CAPACITY],
        mouse_sensitivity_percent: 100,
        scroll_multiplier_percent: 100,
        consumer_corrections: [ConsumerRemap::DISABLED;
            crate::key_mapping::CONSUMER_REMAP_CAPACITY],
        target_switch_shortcut: KeyboardShortcut::DISABLED,
    };
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SettingTarget {
    Global,
    Input(InputProfileId),
    Destination(OutputTarget),
}

impl SettingTarget {
    pub const fn scope(self) -> SettingScope {
        match self {
            Self::Global => SettingScope::Global,
            Self::Input(_) => SettingScope::Input,
            Self::Destination(_) => SettingScope::Destination,
        }
    }
}

pub const fn destination_setting_value(
    settings: DestinationMappingSettings,
    id: SettingId,
) -> Option<i32> {
    Some(match id {
        SettingId::DestinationPlatform => settings.platform as i32,
        SettingId::DestinationKeyboardLayout => settings.keyboard_layout as i32,
        SettingId::DestinationModifierPreset => settings.modifier_preset as i32,
        SettingId::DestinationRemapFromUsage => settings.key_remaps[0].from.0 as i32,
        SettingId::DestinationRemapToUsage => settings.key_remaps[0].to.0 as i32,
        SettingId::DestinationConsumerFromUsage => settings.consumer_remaps[0].from.0 as i32,
        SettingId::DestinationConsumerToUsage => settings.consumer_remaps[0].to.0 as i32,
        SettingId::DestinationChord1From => settings.chord_remaps[0].from.packed() as i32,
        SettingId::DestinationChord1To => settings.chord_remaps[0].to.packed() as i32,
        SettingId::DestinationChord2From => settings.chord_remaps[1].from.packed() as i32,
        SettingId::DestinationChord2To => settings.chord_remaps[1].to.packed() as i32,
        SettingId::DestinationRemap2FromUsage => settings.key_remaps[1].from.0 as i32,
        SettingId::DestinationRemap2ToUsage => settings.key_remaps[1].to.0 as i32,
        SettingId::DestinationRemap3FromUsage => settings.key_remaps[2].from.0 as i32,
        SettingId::DestinationRemap3ToUsage => settings.key_remaps[2].to.0 as i32,
        SettingId::DestinationRemap4FromUsage => settings.key_remaps[3].from.0 as i32,
        SettingId::DestinationRemap4ToUsage => settings.key_remaps[3].to.0 as i32,
        SettingId::DestinationConsumer2FromUsage => settings.consumer_remaps[1].from.0 as i32,
        SettingId::DestinationConsumer2ToUsage => settings.consumer_remaps[1].to.0 as i32,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_schema_has_stable_unique_ids_and_keys() {
        assert_eq!(SETTING_COUNT, 42);
        for (index, left) in SETTING_DESCRIPTORS.iter().enumerate() {
            assert_eq!(SettingId::from_u16(left.id as u16), Some(left.id));
            assert!(!left.key.is_empty());
            assert!(!left.label.is_empty());
            assert!(left.default >= left.min && left.default <= left.max);
            for right in &SETTING_DESCRIPTORS[index + 1..] {
                assert_ne!(left.id, right.id);
                assert_ne!(left.key, right.key);
            }
        }
    }

    #[test]
    fn every_choice_setting_has_complete_human_readable_options() {
        for descriptor in SETTING_DESCRIPTORS {
            if descriptor.kind != SettingValueKind::Choice {
                assert!(descriptor.choices.is_empty());
                continue;
            }

            assert!(!descriptor.choices.is_empty(), "{}", descriptor.key);
            for value in descriptor.min..=descriptor.max {
                assert!(
                    descriptor
                        .choices
                        .iter()
                        .any(|choice| choice.value == value),
                    "{} has no label for {value}",
                    descriptor.key
                );
            }
            assert!(
                descriptor
                    .choices
                    .iter()
                    .all(|choice| !choice.label.is_empty())
            );
        }
    }

    #[test]
    fn generated_validation_uses_declared_ranges() {
        assert!(validate_setting_value(
            SettingId::MouseSensitivityPercent,
            400
        ));
        assert!(!validate_setting_value(
            SettingId::MouseSensitivityPercent,
            401
        ));
        assert_eq!(
            setting_by_key("auto_reconnect").unwrap().id,
            SettingId::AutoReconnect
        );
    }

    #[test]
    fn consumer_validation_matches_ble_descriptor_limit() {
        for id in [SettingId::ConsumerFromUsage, SettingId::ConsumerToUsage] {
            let descriptor = setting_descriptor(id);
            assert_eq!(
                descriptor.max,
                i32::from(crate::reports::ble_hid::BLE_CONSUMER_USAGE_MAX)
            );
            assert!(validate_setting_value(id, descriptor.max));
            assert!(!validate_setting_value(id, descriptor.max + 1));
        }
    }

    #[test]
    fn schema_hash_covers_wire_compatible_descriptor_fields() {
        let original = [*setting_descriptor(SettingId::MouseSensitivityPercent)];
        let stable = settings_schema_hash(SETTINGS_SCHEMA_VERSION, &original);
        assert_eq!(
            stable,
            settings_schema_hash(SETTINGS_SCHEMA_VERSION, &original)
        );

        let mut changed = original;
        changed[0].min += 1;
        assert_ne!(
            stable,
            settings_schema_hash(SETTINGS_SCHEMA_VERSION, &changed)
        );
        changed = original;
        changed[0].max -= 1;
        assert_ne!(
            stable,
            settings_schema_hash(SETTINGS_SCHEMA_VERSION, &changed)
        );
        changed = original;
        changed[0].default += 1;
        assert_ne!(
            stable,
            settings_schema_hash(SETTINGS_SCHEMA_VERSION, &changed)
        );
        changed = original;
        changed[0].id = SettingId::ScrollMultiplierPercent;
        assert_ne!(
            stable,
            settings_schema_hash(SETTINGS_SCHEMA_VERSION, &changed)
        );
    }

    #[test]
    fn keyboard_shortcut_codec_rejects_modifier_usages_and_preserves_modifier_mask() {
        let shortcut = KeyboardShortcut::new(
            ModifierState::LEFT_CTRL | ModifierState::RIGHT_SHIFT,
            KeyUsage(0x0e),
        )
        .unwrap();
        assert_eq!(
            KeyboardShortcut::from_packed(shortcut.packed()),
            Some(shortcut)
        );
        assert_eq!(
            KeyboardShortcut::from_packed(0),
            Some(KeyboardShortcut::DISABLED)
        );
        assert_eq!(KeyboardShortcut::from_packed(0x00e0), None);
    }
}
