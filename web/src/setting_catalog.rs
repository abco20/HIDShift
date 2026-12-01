use hidshift::{SETTING_DESCRIPTORS, SettingDescriptor, SettingId, SettingScope, SettingTarget};

use SettingId::*;

pub(crate) const INPUT_KEYS: &[(SettingId, SettingId)] = &[
    (RemapFromUsage, RemapToUsage),
    (Remap2FromUsage, Remap2ToUsage),
    (Remap3FromUsage, Remap3ToUsage),
    (Remap4FromUsage, Remap4ToUsage),
];
pub(crate) const INPUT_MEDIA: &[(SettingId, SettingId)] = &[
    (ConsumerFromUsage, ConsumerToUsage),
    (Consumer2FromUsage, Consumer2ToUsage),
];
pub(crate) const DESTINATION_KEYS: &[(SettingId, SettingId)] = &[
    (DestinationRemapFromUsage, DestinationRemapToUsage),
    (DestinationRemap2FromUsage, DestinationRemap2ToUsage),
    (DestinationRemap3FromUsage, DestinationRemap3ToUsage),
    (DestinationRemap4FromUsage, DestinationRemap4ToUsage),
];
pub(crate) const DESTINATION_MEDIA: &[(SettingId, SettingId)] = &[
    (DestinationConsumerFromUsage, DestinationConsumerToUsage),
    (DestinationConsumer2FromUsage, DestinationConsumer2ToUsage),
];
pub(crate) const DESTINATION_CHORDS: &[(SettingId, SettingId)] = &[
    (DestinationChord1From, DestinationChord1To),
    (DestinationChord2From, DestinationChord2To),
];

pub(crate) fn descriptors(
    target: SettingTarget,
    flags: u8,
) -> impl Iterator<Item = &'static SettingDescriptor> {
    SETTING_DESCRIPTORS
        .iter()
        .filter(move |descriptor| match target {
            SettingTarget::Global => descriptor.scope == SettingScope::Global,
            SettingTarget::Destination(_) => descriptor.scope == SettingScope::Destination,
            SettingTarget::Input(_) => setting_matches_device(descriptor.id, flags),
        })
}

fn setting_matches_device(id: SettingId, flags: u8) -> bool {
    let in_pairs = |pairs: &[(SettingId, SettingId)]| {
        pairs
            .iter()
            .any(|&(source, target)| id == source || id == target)
    };
    (flags & 0x02 != 0
        && (matches!(id, PhysicalKeyboardLayout | TargetSwitchShortcut) || in_pairs(INPUT_KEYS)))
        || (flags & 0x04 != 0 && matches!(id, MouseSensitivityPercent | ScrollMultiplierPercent))
        || (flags & 0x08 != 0 && in_pairs(INPUT_MEDIA))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn input_queries_request_only_applicable_settings() {
        assert!(setting_matches_device(PhysicalKeyboardLayout, 0x02));
        assert!(!setting_matches_device(MouseSensitivityPercent, 0x02));
        assert!(setting_matches_device(MouseSensitivityPercent, 0x04));
        assert!(setting_matches_device(ConsumerFromUsage, 0x08));
        assert!(!setting_matches_device(PhysicalKeyboardLayout, 0x08));
        assert!(setting_matches_device(Remap4ToUsage, 0x0e));
    }
}
