//! Runtime settings, input resets, and persistence effects.

use crate::key_mapping::{HostKeyboardLayout, HostPlatform, ModifierPreset};
use crate::management::ManagementResult;
use crate::output_target::OutputTarget;
use crate::runtime::{
    BleTaskCommand, BridgeRuntime, RuntimeCommand, RuntimeEffect, RuntimeError, push_command,
};
use crate::settings::{
    SettingId, SettingTarget, destination_setting_value, validate_setting_value,
};
use crate::storage::StoragePersistPriority;

impl<const HOSTS: usize, const USB_INTERFACES: usize> BridgeRuntime<HOSTS, USB_INTERFACES> {
    pub(super) fn apply_management_setting<const COMMANDS: usize, const ACTIONS: usize>(
        &mut self,
        id: SettingId,
        target: SettingTarget,
        value: i32,
        commands: &mut heapless::Vec<RuntimeCommand, COMMANDS>,
    ) -> Result<ManagementResult, RuntimeError> {
        let changed = self.setting_value(id, target) != Some(value);
        if !self.set_setting(id, target, value) {
            return Ok(ManagementResult::InvalidSetting);
        }
        if changed {
            match target {
                SettingTarget::Input(profile_id) => {
                    self.reset_profile_inputs::<COMMANDS, ACTIONS>(profile_id, commands)?;
                }
                SettingTarget::Destination(_) if id != SettingId::DestinationPlatform => {
                    self.suppress_mapping_for_connected_inputs();
                    self.reset_all_input_devices::<COMMANDS, ACTIONS>(commands)?;
                }
                _ => {}
            }
            self.push_storage_snapshot(commands, StoragePersistPriority::Critical)?;
            let runtime_command = match id {
                SettingId::LogLevel => {
                    RuntimeCommand::ApplyEffect(RuntimeEffect::SetLogLevel(value as u8))
                }
                SettingId::AutoReconnect => {
                    RuntimeCommand::BleCommand(BleTaskCommand::SetAutoReconnect {
                        enabled: value != 0,
                    })
                }
                _ => return Ok(ManagementResult::Ok),
            };
            push_command(commands, runtime_command)?;
        }
        Ok(ManagementResult::Ok)
    }

    pub(in crate::runtime) fn setting_value(
        &self,
        id: SettingId,
        target: SettingTarget,
    ) -> Option<i32> {
        Some(match (id, target) {
            (SettingId::BootTarget, SettingTarget::Global) => {
                self.global_settings.boot_target as i32
            }
            (SettingId::RestoreLastTarget, SettingTarget::Global) => {
                self.global_settings.restore_last_target as i32
            }
            (SettingId::AutoReconnect, SettingTarget::Global) => {
                self.global_settings.auto_reconnect as i32
            }
            (SettingId::ButtonShortAction, SettingTarget::Global) => {
                self.global_settings.button_short_action as i32
            }
            (SettingId::ButtonLongAction, SettingTarget::Global) => {
                self.global_settings.button_long_action as i32
            }
            (SettingId::ButtonVeryLongAction, SettingTarget::Global) => {
                self.global_settings.button_very_long_action as i32
            }
            (SettingId::LogLevel, SettingTarget::Global) => self.global_settings.log_level as i32,
            (id, SettingTarget::Input(profile_id)) => {
                let settings = self.input_profiles.get(profile_id)?.settings;
                match id {
                    SettingId::PhysicalKeyboardLayout => settings.physical_layout as i32,
                    SettingId::RemapFromUsage => settings.key_corrections[0].from.0 as i32,
                    SettingId::RemapToUsage => settings.key_corrections[0].to.0 as i32,
                    SettingId::MouseSensitivityPercent => settings.mouse_sensitivity_percent as i32,
                    SettingId::ScrollMultiplierPercent => settings.scroll_multiplier_percent as i32,
                    SettingId::ConsumerFromUsage => settings.consumer_corrections[0].from.0 as i32,
                    SettingId::ConsumerToUsage => settings.consumer_corrections[0].to.0 as i32,
                    SettingId::Remap2FromUsage => settings.key_corrections[1].from.0 as i32,
                    SettingId::Remap2ToUsage => settings.key_corrections[1].to.0 as i32,
                    SettingId::Remap3FromUsage => settings.key_corrections[2].from.0 as i32,
                    SettingId::Remap3ToUsage => settings.key_corrections[2].to.0 as i32,
                    SettingId::Remap4FromUsage => settings.key_corrections[3].from.0 as i32,
                    SettingId::Remap4ToUsage => settings.key_corrections[3].to.0 as i32,
                    SettingId::Consumer2FromUsage => settings.consumer_corrections[1].from.0 as i32,
                    SettingId::Consumer2ToUsage => settings.consumer_corrections[1].to.0 as i32,
                    SettingId::TargetSwitchShortcut => {
                        settings.target_switch_shortcut.packed() as i32
                    }
                    _ => return None,
                }
            }
            (id, SettingTarget::Destination(target)) => {
                destination_setting_value(self.destination_mapping(target)?, id)?
            }
            _ => return None,
        })
    }

    fn set_setting(&mut self, id: SettingId, target: SettingTarget, value: i32) -> bool {
        if !validate_setting_value(id, value) || self.setting_value(id, target).is_none() {
            return false;
        }
        match (id, target) {
            (SettingId::BootTarget, SettingTarget::Global) => {
                self.global_settings.boot_target = value as u8
            }
            (SettingId::RestoreLastTarget, SettingTarget::Global) => {
                self.global_settings.restore_last_target = value != 0
            }
            (SettingId::AutoReconnect, SettingTarget::Global) => {
                self.global_settings.auto_reconnect = value != 0
            }
            (SettingId::ButtonShortAction, SettingTarget::Global) => {
                self.global_settings.button_short_action = value as u8
            }
            (SettingId::ButtonLongAction, SettingTarget::Global) => {
                self.global_settings.button_long_action = value as u8
            }
            (SettingId::ButtonVeryLongAction, SettingTarget::Global) => {
                self.global_settings.button_very_long_action = value as u8
            }
            (SettingId::LogLevel, SettingTarget::Global) => {
                self.global_settings.log_level = value as u8;
            }
            (id, SettingTarget::Input(profile_id)) => {
                let Some(profile) = self.input_profiles.get_mut(profile_id) else {
                    return false;
                };
                let settings = &mut profile.settings;
                match id {
                    SettingId::PhysicalKeyboardLayout => {
                        let Some(layout) =
                            crate::key_mapping::PhysicalKeyboardLayout::from_u8(value as u8)
                        else {
                            return false;
                        };
                        settings.physical_layout = layout;
                    }
                    SettingId::RemapFromUsage => settings.key_corrections[0].from.0 = value as u8,
                    SettingId::RemapToUsage => settings.key_corrections[0].to.0 = value as u8,
                    SettingId::MouseSensitivityPercent => {
                        settings.mouse_sensitivity_percent = value as u16
                    }
                    SettingId::ScrollMultiplierPercent => {
                        settings.scroll_multiplier_percent = value as u16
                    }
                    SettingId::ConsumerFromUsage => {
                        settings.consumer_corrections[0].from.0 = value as u16
                    }
                    SettingId::ConsumerToUsage => {
                        settings.consumer_corrections[0].to.0 = value as u16
                    }
                    SettingId::Remap2FromUsage => settings.key_corrections[1].from.0 = value as u8,
                    SettingId::Remap2ToUsage => settings.key_corrections[1].to.0 = value as u8,
                    SettingId::Remap3FromUsage => settings.key_corrections[2].from.0 = value as u8,
                    SettingId::Remap3ToUsage => settings.key_corrections[2].to.0 = value as u8,
                    SettingId::Remap4FromUsage => settings.key_corrections[3].from.0 = value as u8,
                    SettingId::Remap4ToUsage => settings.key_corrections[3].to.0 = value as u8,
                    SettingId::Consumer2FromUsage => {
                        settings.consumer_corrections[1].from.0 = value as u16
                    }
                    SettingId::Consumer2ToUsage => {
                        settings.consumer_corrections[1].to.0 = value as u16
                    }
                    SettingId::TargetSwitchShortcut => {
                        let Some(shortcut) =
                            crate::settings::KeyboardShortcut::from_packed(value as u16)
                        else {
                            return false;
                        };
                        settings.target_switch_shortcut = shortcut;
                    }
                    _ => return false,
                }
            }
            (id, SettingTarget::Destination(target)) => {
                let Some(settings) = self.destination_mapping_mut(target) else {
                    return false;
                };
                match id {
                    SettingId::DestinationPlatform => {
                        let Some(platform) = HostPlatform::from_u8(value as u8) else {
                            return false;
                        };
                        settings.platform = platform;
                    }
                    SettingId::DestinationKeyboardLayout => {
                        let Some(layout) = HostKeyboardLayout::from_u8(value as u8) else {
                            return false;
                        };
                        settings.keyboard_layout = layout;
                    }
                    SettingId::DestinationModifierPreset => {
                        let Some(preset) = ModifierPreset::from_u8(value as u8) else {
                            return false;
                        };
                        settings.modifier_preset = preset;
                    }
                    SettingId::DestinationRemapFromUsage => {
                        settings.key_remaps[0].from.0 = value as u8
                    }
                    SettingId::DestinationRemapToUsage => settings.key_remaps[0].to.0 = value as u8,
                    SettingId::DestinationConsumerFromUsage => {
                        settings.consumer_remaps[0].from.0 = value as u16
                    }
                    SettingId::DestinationConsumerToUsage => {
                        settings.consumer_remaps[0].to.0 = value as u16
                    }
                    SettingId::DestinationRemap2FromUsage => {
                        settings.key_remaps[1].from.0 = value as u8
                    }
                    SettingId::DestinationRemap2ToUsage => {
                        settings.key_remaps[1].to.0 = value as u8
                    }
                    SettingId::DestinationRemap3FromUsage => {
                        settings.key_remaps[2].from.0 = value as u8
                    }
                    SettingId::DestinationRemap3ToUsage => {
                        settings.key_remaps[2].to.0 = value as u8
                    }
                    SettingId::DestinationRemap4FromUsage => {
                        settings.key_remaps[3].from.0 = value as u8
                    }
                    SettingId::DestinationRemap4ToUsage => {
                        settings.key_remaps[3].to.0 = value as u8
                    }
                    SettingId::DestinationConsumer2FromUsage => {
                        settings.consumer_remaps[1].from.0 = value as u16
                    }
                    SettingId::DestinationConsumer2ToUsage => {
                        settings.consumer_remaps[1].to.0 = value as u16
                    }
                    SettingId::DestinationChord1From => {
                        let Some(chord) =
                            crate::key_mapping::KeyChord::try_from_packed(value as u16)
                        else {
                            return false;
                        };
                        settings.chord_remaps[0].from = chord;
                    }
                    SettingId::DestinationChord1To => {
                        let Some(chord) =
                            crate::key_mapping::KeyChord::try_from_packed(value as u16)
                        else {
                            return false;
                        };
                        settings.chord_remaps[0].to = chord;
                    }
                    SettingId::DestinationChord2From => {
                        let Some(chord) =
                            crate::key_mapping::KeyChord::try_from_packed(value as u16)
                        else {
                            return false;
                        };
                        settings.chord_remaps[1].from = chord;
                    }
                    SettingId::DestinationChord2To => {
                        let Some(chord) =
                            crate::key_mapping::KeyChord::try_from_packed(value as u16)
                        else {
                            return false;
                        };
                        settings.chord_remaps[1].to = chord;
                    }
                    _ => return false,
                }
            }
            _ => return false,
        }
        true
    }

    fn destination_mapping_mut(
        &mut self,
        target: OutputTarget,
    ) -> Option<&mut crate::key_mapping::DestinationMappingSettings> {
        match target {
            OutputTarget::Wired => Some(&mut self.wired_mapping),
            OutputTarget::Ble(host_id) => self.bridge.host_mapping_mut(host_id),
        }
    }
}
