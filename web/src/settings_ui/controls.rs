use super::*;

const EXTENDED_FUNCTION_KEY_CHOICES: &[(u8, &str)] = &[
    (0x68, "F13"),
    (0x69, "F14"),
    (0x6a, "F15"),
    (0x6b, "F16"),
    (0x6c, "F17"),
    (0x6d, "F18"),
    (0x6e, "F19"),
    (0x6f, "F20"),
    (0x70, "F21"),
    (0x71, "F22"),
    (0x72, "F23"),
    (0x73, "F24"),
];

fn shortcut_label(packed: u16, locale: Locale) -> String {
    let Some(shortcut) = hidshift::settings::KeyboardShortcut::from_packed(packed) else {
        return text(locale, "未設定", "Unassigned").into();
    };
    if !shortcut.is_enabled() {
        return text(locale, "未設定", "Unassigned").into();
    }
    let mut parts = Vec::new();
    let bits = shortcut.modifiers;
    if bits.intersects(
        hidshift::input::ModifierState::LEFT_CTRL | hidshift::input::ModifierState::RIGHT_CTRL,
    ) {
        parts.push("Ctrl".to_string());
    }
    if bits.intersects(
        hidshift::input::ModifierState::LEFT_SHIFT | hidshift::input::ModifierState::RIGHT_SHIFT,
    ) {
        parts.push("Shift".to_string());
    }
    if bits.intersects(
        hidshift::input::ModifierState::LEFT_ALT | hidshift::input::ModifierState::RIGHT_ALT,
    ) {
        parts.push("Alt".to_string());
    }
    if bits.intersects(
        hidshift::input::ModifierState::LEFT_GUI | hidshift::input::ModifierState::RIGHT_GUI,
    ) {
        parts.push("Meta".to_string());
    }
    parts.push(hidshift_manager_ui::keyboard_usage_label(shortcut.key));
    parts.join(" + ")
}

fn usage_choices(descriptor: &SettingDescriptor, locale: Locale) -> Vec<(i32, &'static str)> {
    if descriptor.max <= 255 {
        let mut choices = vec![
            (0, "変更しない"),
            (4, "A"),
            (5, "B"),
            (6, "C"),
            (7, "D"),
            (8, "E"),
            (9, "F"),
            (10, "G"),
            (11, "H"),
            (12, "I"),
            (13, "J"),
            (14, "K"),
            (15, "L"),
            (16, "M"),
            (17, "N"),
            (18, "O"),
            (19, "P"),
            (20, "Q"),
            (21, "R"),
            (22, "S"),
            (23, "T"),
            (24, "U"),
            (25, "V"),
            (26, "W"),
            (27, "X"),
            (28, "Y"),
            (29, "Z"),
            (30, "1"),
            (31, "2"),
            (32, "3"),
            (33, "4"),
            (34, "5"),
            (35, "6"),
            (36, "7"),
            (37, "8"),
            (38, "9"),
            (39, "0"),
            (40, "Enter"),
            (41, "Escape"),
            (42, "Backspace"),
            (43, "Tab"),
            (44, "Space"),
            (0x39, "Caps Lock"),
            (58, "F1"),
            (59, "F2"),
            (60, "F3"),
            (61, "F4"),
            (62, "F5"),
            (63, "F6"),
            (64, "F7"),
            (65, "F8"),
            (66, "F9"),
            (67, "F10"),
            (68, "F11"),
            (69, "F12"),
        ];
        choices.extend(
            EXTENDED_FUNCTION_KEY_CHOICES
                .iter()
                .map(|(usage, label)| (i32::from(*usage), *label)),
        );
        choices.extend([
            (0xe0, text(locale, "左 Ctrl", "Left Ctrl")),
            (0xe1, text(locale, "左 Shift", "Left Shift")),
            (0xe2, text(locale, "左 Alt", "Left Alt")),
            (0xe3, text(locale, "左 GUI", "Left GUI")),
            (0xe4, text(locale, "右 Ctrl", "Right Ctrl")),
            (0xe5, text(locale, "右 Shift", "Right Shift")),
            (0xe6, text(locale, "右 Alt", "Right Alt")),
            (0xe7, text(locale, "右 GUI", "Right GUI")),
        ]);
        choices
    } else {
        vec![
            (0, "変更しない"),
            (0x00b0, text(locale, "再生", "Play")),
            (0x00b1, text(locale, "一時停止", "Pause")),
            (0x00b5, text(locale, "次の曲", "Next track")),
            (0x00b6, text(locale, "前の曲", "Previous track")),
            (0x00b7, text(locale, "停止", "Stop")),
            (0x00cd, text(locale, "再生 / 一時停止", "Play / pause")),
            (0x00e2, text(locale, "ミュート", "Mute")),
            (0x00e9, text(locale, "音量を上げる", "Volume up")),
            (0x00ea, text(locale, "音量を下げる", "Volume down")),
        ]
    }
}

pub(super) fn record_key(
    record: EditValue,
    disabled: Signal<bool>,
    locale: Locale,
    source: bool,
) -> impl IntoView {
    let capturing = RwSignal::new(false);
    let name = if source {
        text(locale, "変更元キーを記録", "Record source key")
    } else {
        text(locale, "変更先キーを記録", "Record target key")
    };
    view! {
        <button type="button" class="text-button record-key" aria-label=name disabled=move || disabled.get()
            aria-pressed=move || capturing.get().to_string()
            on:blur=move |_| capturing.set(false)
            on:click=move |_| capturing.update(|active| *active = !*active)
            on:keydown=move |event: web_sys::KeyboardEvent| {
                if !capturing.get_untracked() || event.repeat() { return; }
                event.prevent_default();
                if event.code()=="Escape" { capturing.set(false); }
                else if let Some(key)=hidshift_manager_ui::code_to_usage(&event.code()) {
                    capturing.set(false);
                    record(i32::from(key));
                }
            }>
            {move || if capturing.get(){text(locale,"入力待ち · Escで中止","Press key · Esc cancels")}else{text(locale,"キーを入力","Record key")}}
        </button>
    }
}

pub(super) fn shortcut_control(
    value: Option<i32>,
    disabled: Signal<bool>,
    update: EditValue,
    locale: Locale,
    label: &'static str,
    allow_clear: bool,
) -> impl IntoView {
    let capturing = RwSignal::new(false);
    let clear = update.clone();
    let keydown = move |event: web_sys::KeyboardEvent| {
        if !capturing.get_untracked() || disabled.get_untracked() {
            return;
        }
        event.prevent_default();
        if event.code() == "Escape" {
            capturing.set(false);
            return;
        }
        if let Some(shortcut) = hidshift_manager_ui::shortcut_from_code(
            &event.code(),
            event.ctrl_key(),
            event.shift_key(),
            event.alt_key(),
            event.meta_key(),
        ) {
            capturing.set(false);
            update(i32::from(shortcut.packed()));
        }
    };
    view! {
        <div class="shortcut-control" on:keydown=keydown>
            <button type="button" aria-label=label disabled=move || disabled.get() on:blur=move |_| capturing.set(false) on:click=move |_| capturing.set(true)>
                {move || if capturing.get() {
                    text(locale, "キーを入力… (Escで中止)", "Press keys… (Esc to cancel)").into()
                } else if value.is_none() {
                    text(locale, "ショートカットを入力", "Record shortcut").into()
                } else if allow_clear && value == Some(0) {
                    text(locale, "未設定", "Unassigned").into()
                } else {
                    shortcut_label(value.unwrap_or_default() as u16, locale)
                }}
            </button>
            {allow_clear.then(|| view! {
                <button type="button" class="text-button" disabled=move || disabled.get() || value == Some(0)
                    on:click=move |_| clear(0)>{text(locale, "クリア", "Clear")}</button>
            })}
        </div>
    }
}

pub(super) fn range_control(
    descriptor: &'static SettingDescriptor,
    value: i32,
    disabled: Signal<bool>,
    update: EditValue,
    locale: Locale,
    label: &'static str,
) -> impl IntoView {
    let display = RwSignal::new(value);
    let reset = update.clone();
    view! {
        <div class="range-control">
            <output>{move || format!("{}{}", display.get(), descriptor.unit)}</output>
            <input type="range" aria-label=label min=descriptor.min max=descriptor.max step=descriptor.step value disabled=move || disabled.get()
                on:input=move |event| {
                    if let Ok(value) = event_target_value(&event).parse() { display.set(value); }
                }
                on:change=move |event| {
                    if let Ok(value) = event_target_value(&event).parse() { update(value); }
                }/>
            <div class="range-labels">
                <span>{format!("{}{}", descriptor.min, descriptor.unit)}</span>
                <button type="button" class="text-button" disabled=move || disabled.get()
                    on:click=move |_| reset(descriptor.default)>{text(locale, "標準に戻す", "Reset to default")}</button>
                <span>{format!("{}{}", descriptor.max, descriptor.unit)}</span>
            </div>
        </div>
    }
}

pub(super) fn usage_control(
    descriptor: &'static SettingDescriptor,
    value: Option<i32>,
    disabled: Signal<bool>,
    update: EditValue,
    locale: Locale,
    label: &'static str,
    zero_label: &'static str,
) -> impl IntoView {
    let choices = usage_choices(descriptor, locale);
    let custom = value.filter(|value| !choices.iter().any(|(known, _)| known == value));
    let advanced = update.clone();
    view! {
        <div class="usage-control">
            <select aria-label=label disabled=move || disabled.get() on:change=move |event| {
                if let Ok(value) = event_target_value(&event).parse() { update(value); }
            }>
                {value.is_none().then(|| view! { <option value="" selected=true disabled=true>{text(locale, "キーを選択", "Choose a key")}</option> })}
                {custom.map(|custom| view! { <option value=custom selected=true>{format!("Usage {custom}")}</option> })}
                {choices.into_iter().map(|(usage, name)| view! {
                    <option value=usage selected=Some(usage) == value>{if usage == 0 { zero_label } else { name }}</option>
                }).collect_view()}
            </select>
            <details class="advanced-usage">
                <summary>{text(locale, "Usage ID を指定", "Enter usage ID")}</summary>
                <label>"Usage ID"<input type="number" min=descriptor.min max=descriptor.max value=value.map(|value| value.to_string())
                    disabled=move || disabled.get() on:change=move |event| {
                        if let Ok(value) = event_target_value(&event).parse::<i32>()
                            && (descriptor.min..=descriptor.max).contains(&value) { advanced(value); }
                    }/></label>
            </details>
        </div>
    }
}

pub(super) fn setting_copy(
    descriptor: &SettingDescriptor,
    locale: Locale,
) -> (&'static str, &'static str) {
    if locale == Locale::Ja {
        return (descriptor.label, descriptor.description);
    }
    use SettingId::*;
    match descriptor.id {
        BootTarget => (
            "Startup destination",
            "Choose the destination used when HIDShift powers on.",
        ),
        RestoreLastTarget => (
            "Restore last destination",
            "Restore the last selected destination after a restart.",
        ),
        AutoReconnect => (
            "Reconnect automatically",
            "Accept connections from registered destinations at startup.",
        ),
        ButtonShortAction => (
            "Short press",
            "Choose what the device button does on a short press.",
        ),
        ButtonLongAction => (
            "Long press",
            "Choose what the device button does on a long press.",
        ),
        ButtonVeryLongAction => (
            "Very long press",
            "Choose what the device button does on a very long press.",
        ),
        LogLevel => (
            "Log level",
            "Choose the minimum severity recorded in the device log.",
        ),
        PhysicalKeyboardLayout => (
            "Physical layout",
            "Choose the layout printed on this USB keyboard.",
        ),
        MouseSensitivityPercent => ("Pointer speed", "100% keeps the original pointer speed."),
        ScrollMultiplierPercent => ("Scroll speed", "100% keeps the original scrolling speed."),
        TargetSwitchShortcut => (
            "Switch destination",
            "Use this keyboard shortcut to select the next available destination.",
        ),
        DestinationPlatform => (
            "Operating system",
            "Companion can detect this computer's OS without changing key remaps.",
        ),
        DestinationKeyboardLayout => (
            "Destination layout",
            "Choose the keyboard layout used by the destination.",
        ),
        DestinationModifierPreset => (
            "Modifier key layout",
            "The Mac-style preset swaps Alt and GUI on both sides.",
        ),
        _ => (descriptor.label, descriptor.description),
    }
}

pub(super) fn choice_label(
    id: SettingId,
    choice: hidshift::settings::SettingChoice,
    locale: Locale,
) -> &'static str {
    if locale == Locale::Ja {
        return choice.label;
    }
    use SettingId::*;
    match (id, choice.value) {
        (BootTarget, value @ 0..=8) => [
            "Last used destination",
            "Slot 1",
            "Slot 2",
            "Slot 3",
            "Slot 4",
            "Slot 5",
            "Slot 6",
            "Slot 7",
            "Slot 8",
        ][value as usize],
        (ButtonShortAction | ButtonLongAction | ButtonVeryLongAction, value @ 0..=3) => [
            "Do nothing",
            "Next destination",
            "Start pairing",
            "Remove pairing",
        ][value as usize],
        (PhysicalKeyboardLayout, 0) => "Unspecified",
        (PhysicalKeyboardLayout | DestinationKeyboardLayout, 2) => "Japanese JIS",
        (DestinationKeyboardLayout | DestinationModifierPreset, 0) => "Keep unchanged",
        (DestinationPlatform, 0) => "Generic",
        (DestinationModifierPreset, 1) => "Mac-style positions",
        (LogLevel, value @ 0..=2) => {
            ["Errors only", "Warnings and errors", "Info (recommended)"][value as usize]
        }
        _ => choice.label,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usage_choices_have_friendly_labels_and_unique_values() {
        for descriptor in hidshift::settings::SETTING_DESCRIPTORS
            .iter()
            .filter(|item| item.kind == SettingValueKind::HidUsage)
        {
            let choices = usage_choices(descriptor, Locale::Ja);
            assert!(
                choices
                    .iter()
                    .any(|(value, label)| *value == 0 && *label == "変更しない")
            );
            for (index, (value, label)) in choices.iter().enumerate() {
                assert!(!label.is_empty());
                assert!((descriptor.min..=descriptor.max).contains(value));
                assert!(!choices[index + 1..].iter().any(|(other, _)| other == value));
            }
        }
    }

    #[test]
    fn keyboard_usage_choices_include_extended_function_keys() {
        let descriptor = hidshift::settings::SETTING_DESCRIPTORS
            .iter()
            .find(|item| item.id == SettingId::RemapFromUsage)
            .unwrap();
        let choices = usage_choices(descriptor, Locale::Ja);

        assert!(choices.contains(&(104, "F13")));
        assert!(choices.contains(&(105, "F14")));
        assert!(choices.contains(&(115, "F24")));
    }

    #[test]
    fn keyboard_usage_choices_include_caps_lock_and_modifiers_in_both_locales() {
        let descriptor = hidshift::settings::setting_descriptor(SettingId::RemapFromUsage);
        let japanese = usage_choices(descriptor, Locale::Ja);
        let english = usage_choices(descriptor, Locale::En);

        for (usage, ja, en) in [
            (0x39, "Caps Lock", "Caps Lock"),
            (0xe0, "左 Ctrl", "Left Ctrl"),
            (0xe1, "左 Shift", "Left Shift"),
            (0xe2, "左 Alt", "Left Alt"),
            (0xe3, "左 GUI", "Left GUI"),
            (0xe4, "右 Ctrl", "Right Ctrl"),
            (0xe5, "右 Shift", "Right Shift"),
            (0xe6, "右 Alt", "Right Alt"),
            (0xe7, "右 GUI", "Right GUI"),
        ] {
            assert!(japanese.contains(&(usage, ja)));
            assert!(english.contains(&(usage, en)));
        }
    }
}
