use crate::input::{ConsumerUsage, KeyUsage, KeyboardFrame, ModifierState, StandardInputFrame};

pub const KEY_REMAP_CAPACITY: usize = 4;
pub const CONSUMER_REMAP_CAPACITY: usize = 2;
pub const CHORD_REMAP_CAPACITY: usize = 2;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[repr(u8)]
pub enum PhysicalKeyboardLayout {
    #[default]
    Unspecified = 0,
    UsAnsi = 1,
    JapaneseJis = 2,
    Iso = 3,
}

impl PhysicalKeyboardLayout {
    pub const fn from_u8(value: u8) -> Option<Self> {
        match value {
            0 => Some(Self::Unspecified),
            1 => Some(Self::UsAnsi),
            2 => Some(Self::JapaneseJis),
            3 => Some(Self::Iso),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[repr(u8)]
pub enum HostKeyboardLayout {
    #[default]
    Passthrough = 0,
    Us = 1,
    JapaneseJis = 2,
}

impl HostKeyboardLayout {
    pub const fn from_u8(value: u8) -> Option<Self> {
        match value {
            0 => Some(Self::Passthrough),
            1 => Some(Self::Us),
            2 => Some(Self::JapaneseJis),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[repr(u8)]
pub enum HostPlatform {
    #[default]
    Generic = 0,
    Windows = 1,
    MacOs = 2,
    Linux = 3,
}

impl HostPlatform {
    pub const fn from_u8(value: u8) -> Option<Self> {
        match value {
            0 => Some(Self::Generic),
            1 => Some(Self::Windows),
            2 => Some(Self::MacOs),
            3 => Some(Self::Linux),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[repr(u8)]
pub enum ModifierPreset {
    #[default]
    Passthrough = 0,
    MacPhysicalPositions = 1,
}

impl ModifierPreset {
    pub const fn from_u8(value: u8) -> Option<Self> {
        match value {
            0 => Some(Self::Passthrough),
            1 => Some(Self::MacPhysicalPositions),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct KeyRemap {
    pub from: KeyUsage,
    pub to: KeyUsage,
}

impl KeyRemap {
    pub const DISABLED: Self = Self {
        from: KeyUsage(0),
        to: KeyUsage(0),
    };
}
impl Default for KeyRemap {
    fn default() -> Self {
        Self::DISABLED
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ConsumerRemap {
    pub from: ConsumerUsage,
    pub to: ConsumerUsage,
}

impl ConsumerRemap {
    pub const DISABLED: Self = Self {
        from: ConsumerUsage(0),
        to: ConsumerUsage(0),
    };
}
impl Default for ConsumerRemap {
    fn default() -> Self {
        Self::DISABLED
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct KeyChord {
    pub modifiers: ModifierState,
    pub key: KeyUsage,
}

impl KeyChord {
    pub const DISABLED: Self = Self {
        modifiers: ModifierState::empty(),
        key: KeyUsage(0),
    };
    pub const fn packed(self) -> u16 {
        u16::from_le_bytes([self.key.0, self.modifiers.bits()])
    }
    pub const fn from_packed(value: u16) -> Self {
        let bytes = value.to_le_bytes();
        Self {
            modifiers: ModifierState::from_bits_retain(bytes[1]),
            key: KeyUsage(bytes[0]),
        }
    }
    pub const fn try_from_packed(value: u16) -> Option<Self> {
        let chord = Self::from_packed(value);
        if chord.key.0 == 0 {
            if chord.modifiers.is_empty() {
                Some(Self::DISABLED)
            } else {
                None
            }
        } else if chord.key.0 >= 0xe0 && chord.key.0 <= 0xe7 {
            None
        } else {
            Some(chord)
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ChordRemap {
    pub from: KeyChord,
    pub to: KeyChord,
}

impl ChordRemap {
    pub const DISABLED: Self = Self {
        from: KeyChord::DISABLED,
        to: KeyChord::DISABLED,
    };
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SourceMappingSettings {
    pub physical_layout: PhysicalKeyboardLayout,
    pub key_corrections: [KeyRemap; KEY_REMAP_CAPACITY],
    pub consumer_corrections: [ConsumerRemap; CONSUMER_REMAP_CAPACITY],
}

impl SourceMappingSettings {
    pub const DEFAULT: Self = Self {
        physical_layout: PhysicalKeyboardLayout::Unspecified,
        key_corrections: [KeyRemap::DISABLED; KEY_REMAP_CAPACITY],
        consumer_corrections: [ConsumerRemap::DISABLED; CONSUMER_REMAP_CAPACITY],
    };
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DestinationMappingSettings {
    /// Informational and used for UI presets. Mapping never guesses from it.
    pub platform: HostPlatform,
    pub keyboard_layout: HostKeyboardLayout,
    pub modifier_preset: ModifierPreset,
    pub key_remaps: [KeyRemap; KEY_REMAP_CAPACITY],
    pub consumer_remaps: [ConsumerRemap; CONSUMER_REMAP_CAPACITY],
    pub chord_remaps: [ChordRemap; CHORD_REMAP_CAPACITY],
}

impl DestinationMappingSettings {
    pub const DEFAULT: Self = Self {
        platform: HostPlatform::Generic,
        keyboard_layout: HostKeyboardLayout::Passthrough,
        modifier_preset: ModifierPreset::Passthrough,
        key_remaps: [KeyRemap::DISABLED; KEY_REMAP_CAPACITY],
        consumer_remaps: [ConsumerRemap::DISABLED; CONSUMER_REMAP_CAPACITY],
        chord_remaps: [ChordRemap::DISABLED; CHORD_REMAP_CAPACITY],
    };
}

pub fn transform_for_destination(
    source: &SourceMappingSettings,
    destination: &DestinationMappingSettings,
    frame: &mut StandardInputFrame,
) {
    if let Some(keyboard) = frame.keyboard.take() {
        let mut keys =
            heapless::Vec::<KeyUsage, { crate::input::PHYSICAL_KEYBOARD_KEY_CAPACITY }>::new();
        for key in keyboard.keys_down().iter().copied() {
            let corrected = map_key(key, &source.key_corrections);
            if corrected.0 == 0 {
                continue;
            }
            let adapted = adapt_layout(
                corrected,
                source.physical_layout,
                destination.keyboard_layout,
            );
            let _ = keys.push(adapted);
        }
        let (modifiers, chord_key) = if keys.len() == 1 {
            destination
                .chord_remaps
                .iter()
                .find(|mapping| {
                    mapping.from.key.0 != 0
                        && mapping.from.modifiers == keyboard.modifiers
                        && mapping.from.key == keys[0]
                })
                .map_or((keyboard.modifiers, None), |mapping| {
                    (mapping.to.modifiers, Some(mapping.to.key))
                })
        } else {
            (keyboard.modifiers, None)
        };
        if let Some(key) = chord_key {
            keys[0] = key;
        }
        let mut transformed =
            KeyboardFrame::new(map_modifiers(modifiers, destination.modifier_preset));
        for key in keys {
            let mapped = map_key(key, &destination.key_remaps);
            if mapped.0 != 0 {
                let _ = transformed.push_key(mapped);
            }
        }
        frame.keyboard = Some(transformed);
    }
    if let Some(consumer) = frame.consumer.as_mut()
        && let Some(active) = consumer.active
    {
        let corrected = map_consumer(active, &source.consumer_corrections);
        let mapped = map_consumer(corrected, &destination.consumer_remaps);
        consumer.active = (mapped.0 != 0).then_some(mapped);
    }
}

fn map_key(key: KeyUsage, mappings: &[KeyRemap]) -> KeyUsage {
    mappings
        .iter()
        .find(|mapping| mapping.from.0 != 0 && mapping.from == key)
        .map_or(key, |mapping| mapping.to)
}

fn map_consumer(usage: ConsumerUsage, mappings: &[ConsumerRemap]) -> ConsumerUsage {
    mappings
        .iter()
        .find(|mapping| mapping.from.0 != 0 && mapping.from == usage)
        .map_or(usage, |mapping| mapping.to)
}

fn adapt_layout(
    key: KeyUsage,
    source: PhysicalKeyboardLayout,
    destination: HostKeyboardLayout,
) -> KeyUsage {
    match (source, destination, key.0) {
        (PhysicalKeyboardLayout::JapaneseJis, HostKeyboardLayout::Us, 0x89) => KeyUsage(0x35),
        (PhysicalKeyboardLayout::UsAnsi, HostKeyboardLayout::JapaneseJis, 0x35) => KeyUsage(0x89),
        _ => key,
    }
}

fn map_modifiers(modifiers: ModifierState, preset: ModifierPreset) -> ModifierState {
    if preset != ModifierPreset::MacPhysicalPositions {
        return modifiers;
    }
    let bits = modifiers.bits();
    ModifierState::from_bits_retain(
        bits & !(0x44 | 0x88) | ((bits & 0x44) << 1) | ((bits & 0x88) >> 1),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ids::DeviceId;
    use crate::input::ConsumerFrame;

    fn keyboard(usage: u8, modifiers: ModifierState) -> StandardInputFrame {
        let mut keyboard = KeyboardFrame::new(modifiers);
        keyboard.push_key(KeyUsage(usage)).unwrap();
        StandardInputFrame {
            device_id: DeviceId(1),
            interface_id: crate::ids::InterfaceId(1),
            keyboard: Some(keyboard),
            mouse: None,
            consumer: None,
        }
    }

    #[test]
    fn defaults_are_a_strict_passthrough() {
        let mut frame = keyboard(0x89, ModifierState::LEFT_ALT);
        transform_for_destination(
            &SourceMappingSettings::DEFAULT,
            &DestinationMappingSettings::DEFAULT,
            &mut frame,
        );
        let keyboard = frame.keyboard.unwrap();
        assert_eq!(keyboard.keys_down(), &[KeyUsage(0x89)]);
        assert_eq!(keyboard.modifiers, ModifierState::LEFT_ALT);
    }

    #[test]
    fn layout_adaptation_depends_on_both_source_and_destination() {
        let mut source = SourceMappingSettings::DEFAULT;
        source.physical_layout = PhysicalKeyboardLayout::JapaneseJis;
        let mut destination = DestinationMappingSettings::DEFAULT;
        destination.keyboard_layout = HostKeyboardLayout::Us;
        let mut frame = keyboard(0x89, ModifierState::empty());
        transform_for_destination(&source, &destination, &mut frame);
        assert_eq!(frame.keyboard.unwrap().keys_down(), &[KeyUsage(0x35)]);
    }

    #[test]
    fn correction_layout_and_destination_remap_have_stable_order() {
        let mut source = SourceMappingSettings::DEFAULT;
        source.physical_layout = PhysicalKeyboardLayout::JapaneseJis;
        source.key_corrections[0] = KeyRemap {
            from: KeyUsage(0x04),
            to: KeyUsage(0x89),
        };
        let mut destination = DestinationMappingSettings::DEFAULT;
        destination.keyboard_layout = HostKeyboardLayout::Us;
        destination.key_remaps[0] = KeyRemap {
            from: KeyUsage(0x35),
            to: KeyUsage(0x05),
        };
        let mut frame = keyboard(0x04, ModifierState::empty());
        transform_for_destination(&source, &destination, &mut frame);
        assert_eq!(frame.keyboard.unwrap().keys_down(), &[KeyUsage(0x05)]);
    }

    #[test]
    fn zero_destination_disables_keys_and_consumers() {
        let mut destination = DestinationMappingSettings::DEFAULT;
        destination.key_remaps[0] = KeyRemap {
            from: KeyUsage(0x04),
            to: KeyUsage(0),
        };
        destination.consumer_remaps[0] = ConsumerRemap {
            from: ConsumerUsage(0xe9),
            to: ConsumerUsage(0),
        };
        let mut frame = keyboard(0x04, ModifierState::empty());
        frame.consumer = Some(ConsumerFrame {
            active: Some(ConsumerUsage(0xe9)),
        });
        transform_for_destination(&SourceMappingSettings::DEFAULT, &destination, &mut frame);
        assert!(frame.keyboard.unwrap().keys_down().is_empty());
        assert_eq!(frame.consumer.unwrap().active, None);
    }

    #[test]
    fn mac_physical_positions_swap_alt_and_gui_on_both_sides() {
        let mut destination = DestinationMappingSettings::DEFAULT;
        destination.modifier_preset = ModifierPreset::MacPhysicalPositions;
        let mut frame = keyboard(0x04, ModifierState::LEFT_ALT | ModifierState::RIGHT_GUI);
        transform_for_destination(&SourceMappingSettings::DEFAULT, &destination, &mut frame);
        assert_eq!(
            frame.keyboard.unwrap().modifiers,
            ModifierState::LEFT_GUI | ModifierState::RIGHT_ALT
        );
    }

    #[test]
    fn chord_mapping_requires_exact_modifiers_and_one_key() {
        let mut destination = DestinationMappingSettings::DEFAULT;
        destination.chord_remaps[0] = ChordRemap {
            from: KeyChord {
                modifiers: ModifierState::LEFT_CTRL,
                key: KeyUsage(0x06),
            },
            to: KeyChord {
                modifiers: ModifierState::LEFT_GUI,
                key: KeyUsage(0x06),
            },
        };
        let mut exact = keyboard(0x06, ModifierState::LEFT_CTRL);
        transform_for_destination(&SourceMappingSettings::DEFAULT, &destination, &mut exact);
        assert_eq!(exact.keyboard.unwrap().modifiers, ModifierState::LEFT_GUI);

        let mut shifted = keyboard(0x06, ModifierState::LEFT_CTRL | ModifierState::LEFT_SHIFT);
        transform_for_destination(&SourceMappingSettings::DEFAULT, &destination, &mut shifted);
        assert_eq!(
            shifted.keyboard.unwrap().modifiers,
            ModifierState::LEFT_CTRL | ModifierState::LEFT_SHIFT
        );
    }
}
