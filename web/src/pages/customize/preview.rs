use crate::{
    app::{host_name, text},
    setting_catalog::{DESTINATION_CHORDS, DESTINATION_KEYS, INPUT_KEYS},
    state::{AppState, Customization, Locale},
};
use hidshift::{
    ids::{DeviceId, InterfaceId},
    input::{KeyUsage, KeyboardFrame, ModifierState, StandardInputFrame},
    key_mapping::{
        DestinationMappingSettings, HostKeyboardLayout, KeyChord, ModifierPreset,
        PhysicalKeyboardLayout as Layout, transform_for_destination,
    },
    output_target::OutputTarget,
    settings::{InputSettings, SettingId, SettingTarget},
};
use hidshift_manager_ui::{code_to_usage, keyboard_usage_label};
use leptos::prelude::*;

pub(super) fn key_preview(state: AppState, choice: Customization, locale: Locale) -> impl IntoView {
    let key = RwSignal::new(KeyUsage(4));
    view! {
        <details class="key-preview">
            <summary>{text(locale,"キー変換をプレビュー","Preview key mapping")}</summary>
            <p>{text(locale,"キーを選ぶと、選択中の設定での変換結果を確認できます。実際の入力は送りません。","Choose a key to simulate the selected settings. No input is sent.")}</p>
            {["1234567890","QWERTYUIOP","ASDFGHJKL","ZXCVBNM"].into_iter().map(|row| view! {
                <div class="key-row">{row.chars().filter_map(|c|{
                    let code = if c.is_ascii_digit(){format!("Digit{c}")}else{format!("Key{c}")};
                    let usage=KeyUsage(code_to_usage(&code)?);
                    Some(view!{<button type="button" aria-pressed=move || (key.get()==usage).to_string() on:click=move |_| key.set(usage)>{c}</button>})
                }).collect_view()}</div>
            }).collect_view()}
            {move || match mapping(&state,choice,locale) {
                Some((input,dest,label))=>view! {
                    <p>{label}</p>
                    <output>{preview(key.get(),&input,choice.output().map(|_|&dest),locale)}</output>
                }.into_any(),
                None=>view!{<p>{text(locale,"変換設定を確認できません。","Mapping settings unavailable.")}</p>}.into_any()
            }}
        </details>
    }
}

fn mapping(
    state: &AppState,
    choice: Customization,
    locale: Locale,
) -> Option<(InputSettings, DestinationMappingSettings, String)> {
    use SettingId::*;
    let devices = state.usb_devices.get();
    let device = choice.device(&devices)?;
    let keyboard = device.display_name();
    let source = |id| state.setting_value(id, SettingTarget::Input(device.identity.profile));
    let mut input = InputSettings {
        physical_layout: Layout::from_u8(source(SettingId::PhysicalKeyboardLayout)? as u8)?,
        target_switch_shortcut: hidshift::settings::KeyboardShortcut::from_packed(source(
            TargetSwitchShortcut,
        )?
            as u16)?,
        ..InputSettings::DEFAULT
    };
    for (rule, &(from, to)) in input.key_corrections.iter_mut().zip(INPUT_KEYS) {
        rule.from = KeyUsage(source(from)? as u8);
        rule.to = KeyUsage(source(to)? as u8);
    }
    let Some(target) = choice.output() else {
        return Some((
            input,
            DestinationMappingSettings::DEFAULT,
            format!("{} → {keyboard}", text(locale, "キー", "Key")),
        ));
    };
    let destination = |id| state.setting_value(id, SettingTarget::Destination(target));
    let mut dest = DestinationMappingSettings {
        keyboard_layout: HostKeyboardLayout::from_u8(destination(DestinationKeyboardLayout)? as u8)?,
        modifier_preset: ModifierPreset::from_u8(destination(DestinationModifierPreset)? as u8)?,
        ..DestinationMappingSettings::DEFAULT
    };
    for (rule, &(from, to)) in dest.key_remaps.iter_mut().zip(DESTINATION_KEYS) {
        rule.from = KeyUsage(destination(from)? as u8);
        rule.to = KeyUsage(destination(to)? as u8);
    }
    for (rule, &(from, to)) in dest.chord_remaps.iter_mut().zip(DESTINATION_CHORDS) {
        rule.from = KeyChord::try_from_packed(destination(from)? as u16)?;
        rule.to = KeyChord::try_from_packed(destination(to)? as u16)?;
    }
    let name = match target {
        OutputTarget::Wired => text(locale, "有線USB", "Wired USB").into(),
        OutputTarget::Ble(host) => host_name(host, &state.names.get(), locale),
    };
    Some((
        input,
        dest,
        format!("{} → {keyboard} → {name}", text(locale, "キー", "Key")),
    ))
}

fn preview(
    key: KeyUsage,
    input: &InputSettings,
    dest: Option<&DestinationMappingSettings>,
    locale: Locale,
) -> String {
    let label = keyboard_usage_label(key);
    if input.target_switch_shortcut.key == key && input.target_switch_shortcut.modifiers.is_empty()
    {
        return format!(
            "{label} → {}",
            text(locale, "送信先の切り替え", "Switch destination")
        );
    }
    let mapped = |settings: &DestinationMappingSettings| {
        let mut keyboard = KeyboardFrame::new(ModifierState::empty());
        let _ = keyboard.push_key(key);
        let mut frame = StandardInputFrame {
            device_id: DeviceId(0),
            interface_id: InterfaceId(0),
            keyboard: Some(keyboard),
            mouse: None,
            consumer: None,
        };
        transform_for_destination(input, settings, &mut frame);
        let result = frame.keyboard.unwrap_or(keyboard);
        let mut keys = Vec::new();
        for (index, name) in [
            "Ctrl",
            "Shift",
            "Alt",
            "Meta",
            "Right Ctrl",
            "Right Shift",
            "Right Alt",
            "Right Meta",
        ]
        .iter()
        .enumerate()
        {
            if result.modifiers.bits() & (1 << index) != 0 {
                keys.push(name.to_string());
            }
        }
        keys.extend(
            result
                .keys_down()
                .iter()
                .copied()
                .filter(|key| key.0 != 0)
                .map(keyboard_usage_label),
        );
        if keys.is_empty() {
            text(locale, "無効", "Suppressed").into()
        } else {
            keys.join(" + ")
        }
    };
    let corrected = mapped(&DestinationMappingSettings::DEFAULT);
    match dest {
        Some(dest) => format!("{label} → {corrected} → {}", mapped(dest)),
        None => format!("{label} → {corrected}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hidshift::key_mapping::KeyRemap;
    #[test]
    fn preview_composes_corrections_and_destination_rules() {
        let mut input = InputSettings::DEFAULT;
        input.key_corrections[0] = KeyRemap {
            from: KeyUsage(4),
            to: KeyUsage(5),
        };
        let mut dest = DestinationMappingSettings::DEFAULT;
        dest.key_remaps[0] = KeyRemap {
            from: KeyUsage(5),
            to: KeyUsage(0),
        };
        assert_eq!(
            preview(KeyUsage(4), &input, Some(&dest), Locale::En),
            "A → B → Suppressed"
        );
    }
}
