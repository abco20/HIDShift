use crate::input::{
    ConsumerUsage, KeyUsage, KeyboardFrame, ModifierState, PHYSICAL_KEYBOARD_KEY_CAPACITY,
    StandardInputFrame,
};
use crate::settings::InputSettings;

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
    source: &InputSettings,
    destination: &DestinationMappingSettings,
    frame: &mut StandardInputFrame,
) {
    if let Some(keyboard) = frame.keyboard.as_mut()
        && (source.key_corrections != InputSettings::DEFAULT.key_corrections
            || destination.keyboard_layout != HostKeyboardLayout::Passthrough
            || destination.chord_remaps != DestinationMappingSettings::DEFAULT.chord_remaps
            || destination.modifier_preset != ModifierPreset::Passthrough
            || destination.key_remaps != DestinationMappingSettings::DEFAULT.key_remaps)
    {
        *keyboard = transform_keyboard(keyboard, source, destination);
    }
    if let Some(consumer) = frame.consumer.as_mut()
        && let Some(active) = consumer.active
    {
        let corrected = map_consumer(active, &source.consumer_corrections);
        let mapped = map_consumer(corrected, &destination.consumer_remaps);
        consumer.active = (mapped.0 != 0).then_some(mapped);
    }
}

#[inline]
fn transform_keyboard(
    keyboard: &KeyboardFrame,
    source: &InputSettings,
    destination: &DestinationMappingSettings,
) -> KeyboardFrame {
    // Each correction can add at most one key from a modifier. Apply the frame
    // capacity at the end so destination remaps can still free up slots.
    let mut keys =
        heapless::Vec::<KeyUsage, { PHYSICAL_KEYBOARD_KEY_CAPACITY + KEY_REMAP_CAPACITY }>::new();
    let mut modifiers = remap_keys(
        keyboard.keys_down(),
        keyboard.modifiers,
        &source.key_corrections,
        |key| {
            let _ = keys.push(adapt_layout(
                key,
                source.physical_layout,
                destination.keyboard_layout,
            ));
        },
    );

    if let [key] = keys.as_mut_slice()
        && let Some(chord) = destination
            .chord_remaps
            .iter()
            .find(|mapping| mapping.from.modifiers == modifiers && mapping.from.key == *key)
    {
        modifiers = chord.to.modifiers;
        *key = chord.to.key;
    }

    let mut transformed = KeyboardFrame::new(ModifierState::empty());
    transformed.modifiers = remap_keys(
        &keys,
        map_modifiers(modifiers, destination.modifier_preset),
        &destination.key_remaps,
        |key| {
            let _ = transformed.push_key(key);
        },
    );
    transformed
}

#[inline]
fn remap_keys(
    keys: &[KeyUsage],
    modifiers: ModifierState,
    mappings: &[KeyRemap],
    mut push_key: impl FnMut(KeyUsage),
) -> ModifierState {
    let modifier_usages = (0..8)
        .filter(|bit| modifiers.bits() & (1 << bit) != 0)
        .map(|bit| KeyUsage(0xe0 + bit));
    let mut mapped_modifiers = ModifierState::empty();
    for key in keys.iter().copied().chain(modifier_usages) {
        match map_key(key, mappings).0 {
            0 => (),
            usage @ 0xe0..=0xe7 => {
                mapped_modifiers.insert(ModifierState::from_bits_retain(1 << (usage - 0xe0)));
            }
            usage => push_key(KeyUsage(usage)),
        }
    }
    mapped_modifiers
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
        keyboard_with_keys(&[usage], modifiers)
    }

    fn keyboard_with_keys(usages: &[u8], modifiers: ModifierState) -> StandardInputFrame {
        let mut keyboard = KeyboardFrame::new(modifiers);
        for &usage in usages {
            keyboard.push_key(KeyUsage(usage)).unwrap();
        }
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
            &InputSettings::DEFAULT,
            &DestinationMappingSettings::DEFAULT,
            &mut frame,
        );
        let keyboard = frame.keyboard.unwrap();
        assert_eq!(keyboard.keys_down(), &[KeyUsage(0x89)]);
        assert_eq!(keyboard.modifiers, ModifierState::LEFT_ALT);
    }

    #[test]
    fn layout_adaptation_depends_on_both_source_and_destination() {
        let mut source = InputSettings::DEFAULT;
        source.physical_layout = PhysicalKeyboardLayout::JapaneseJis;
        let mut destination = DestinationMappingSettings::DEFAULT;
        destination.keyboard_layout = HostKeyboardLayout::Us;
        let mut frame = keyboard(0x89, ModifierState::empty());
        transform_for_destination(&source, &destination, &mut frame);
        assert_eq!(frame.keyboard.unwrap().keys_down(), &[KeyUsage(0x35)]);
    }

    #[test]
    fn correction_layout_and_destination_remap_have_stable_order() {
        let mut source = InputSettings::DEFAULT;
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
        transform_for_destination(&InputSettings::DEFAULT, &destination, &mut frame);
        assert!(frame.keyboard.unwrap().keys_down().is_empty());
        assert_eq!(frame.consumer.unwrap().active, None);
    }

    #[test]
    fn mac_physical_positions_swap_alt_and_gui_on_both_sides() {
        let mut destination = DestinationMappingSettings::DEFAULT;
        destination.modifier_preset = ModifierPreset::MacPhysicalPositions;
        let mut frame = keyboard(0x04, ModifierState::LEFT_ALT | ModifierState::RIGHT_GUI);
        transform_for_destination(&InputSettings::DEFAULT, &destination, &mut frame);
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
        transform_for_destination(&InputSettings::DEFAULT, &destination, &mut exact);
        assert_eq!(exact.keyboard.unwrap().modifiers, ModifierState::LEFT_GUI);

        let mut shifted = keyboard(0x06, ModifierState::LEFT_CTRL | ModifierState::LEFT_SHIFT);
        transform_for_destination(&InputSettings::DEFAULT, &destination, &mut shifted);
        assert_eq!(
            shifted.keyboard.unwrap().modifiers,
            ModifierState::LEFT_CTRL | ModifierState::LEFT_SHIFT
        );
    }

    #[test]
    fn source_caps_lock_becomes_left_ctrl_alone_and_with_c() {
        let mut source = InputSettings::DEFAULT;
        source.key_corrections[0] = KeyRemap {
            from: KeyUsage(0x39),
            to: KeyUsage(0xe0),
        };

        for (pressed, expected) in [(&[0x39][..], &[][..]), (&[0x39, 0x06], &[KeyUsage(0x06)])] {
            let mut frame = keyboard_with_keys(pressed, ModifierState::empty());
            transform_for_destination(&source, &DestinationMappingSettings::DEFAULT, &mut frame);
            let keyboard = frame.keyboard.unwrap();
            assert_eq!(keyboard.modifiers, ModifierState::LEFT_CTRL);
            assert_eq!(keyboard.keys_down(), expected);
        }
    }

    #[test]
    fn source_can_turn_left_ctrl_into_caps_lock_and_disable_right_gui() {
        let mut source = InputSettings::DEFAULT;
        source.key_corrections[0] = KeyRemap {
            from: KeyUsage(0xe0),
            to: KeyUsage(0x39),
        };
        source.key_corrections[1] = KeyRemap {
            from: KeyUsage(0xe7),
            to: KeyUsage(0),
        };
        let mut frame = keyboard_with_keys(
            &[],
            ModifierState::LEFT_CTRL | ModifierState::LEFT_SHIFT | ModifierState::RIGHT_GUI,
        );
        transform_for_destination(&source, &DestinationMappingSettings::DEFAULT, &mut frame);

        let keyboard = frame.keyboard.unwrap();
        assert_eq!(keyboard.modifiers, ModifierState::LEFT_SHIFT);
        assert_eq!(keyboard.keys_down(), &[KeyUsage(0x39)]);
    }

    #[test]
    fn corrected_ctrl_feeds_chord_then_mac_preset_then_destination_remaps() {
        let mut source = InputSettings::DEFAULT;
        source.key_corrections[0] = KeyRemap {
            from: KeyUsage(0x39),
            to: KeyUsage(0xe0),
        };
        let mut destination = DestinationMappingSettings::DEFAULT;
        destination.chord_remaps[0] = ChordRemap {
            from: KeyChord {
                modifiers: ModifierState::LEFT_CTRL,
                key: KeyUsage(0x06),
            },
            to: KeyChord {
                modifiers: ModifierState::LEFT_ALT,
                key: KeyUsage(0x06),
            },
        };
        destination.modifier_preset = ModifierPreset::MacPhysicalPositions;
        destination.key_remaps[0] = KeyRemap {
            from: KeyUsage(0xe3),
            to: KeyUsage(0xe7),
        };
        let mut frame = keyboard_with_keys(&[0x39, 0x06], ModifierState::empty());
        transform_for_destination(&source, &destination, &mut frame);

        let keyboard = frame.keyboard.unwrap();
        assert_eq!(keyboard.modifiers, ModifierState::RIGHT_GUI);
        assert_eq!(keyboard.keys_down(), &[KeyUsage(0x06)]);
    }

    #[test]
    fn destination_swaps_caps_lock_and_left_ctrl_without_chaining() {
        let mut destination = DestinationMappingSettings::DEFAULT;
        destination.key_remaps[0] = KeyRemap {
            from: KeyUsage(0x39),
            to: KeyUsage(0xe0),
        };
        destination.key_remaps[1] = KeyRemap {
            from: KeyUsage(0xe0),
            to: KeyUsage(0x39),
        };
        destination.key_remaps[2] = KeyRemap {
            from: KeyUsage(0xe7),
            to: KeyUsage(0),
        };

        let mut caps_lock = keyboard(0x39, ModifierState::RIGHT_GUI);
        transform_for_destination(&InputSettings::DEFAULT, &destination, &mut caps_lock);
        let caps_lock = caps_lock.keyboard.unwrap();
        assert_eq!(caps_lock.modifiers, ModifierState::LEFT_CTRL);
        assert!(caps_lock.keys_down().is_empty());

        let mut left_ctrl = keyboard_with_keys(&[], ModifierState::LEFT_CTRL);
        transform_for_destination(&InputSettings::DEFAULT, &destination, &mut left_ctrl);
        let left_ctrl = left_ctrl.keyboard.unwrap();
        assert!(left_ctrl.modifiers.is_empty());
        assert_eq!(left_ctrl.keys_down(), &[KeyUsage(0x39)]);
    }

    #[test]
    fn modifier_corrected_into_key_can_use_capacity_freed_by_destination() {
        let usages: [u8; PHYSICAL_KEYBOARD_KEY_CAPACITY] =
            core::array::from_fn(|index| 0x04 + index as u8);
        let mut source = InputSettings::DEFAULT;
        source.key_corrections[0] = KeyRemap {
            from: KeyUsage(0xe0),
            to: KeyUsage(0x39),
        };
        let mut destination = DestinationMappingSettings::DEFAULT;
        destination.key_remaps[0] = KeyRemap {
            from: KeyUsage(0x04),
            to: KeyUsage(0),
        };
        let mut frame = keyboard_with_keys(&usages, ModifierState::LEFT_CTRL);
        transform_for_destination(&source, &destination, &mut frame);

        let keyboard = frame.keyboard.unwrap();
        assert!(keyboard.modifiers.is_empty());
        assert!(
            keyboard.keys_down().iter().copied().eq(usages[1..]
                .iter()
                .copied()
                .chain([0x39])
                .map(KeyUsage))
        );
    }
}
