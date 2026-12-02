use super::{BridgeRuntime, RuntimeCommand, RuntimeEffect, RuntimeError, push_command};
use crate::ids::HostId;
use crate::output_target::{OutputTarget, StoredOutputTarget};
use crate::storage::{STORED_HOSTS_MAX, StorageError, StoragePersistPriority, StorageState};

impl<const HOSTS: usize, const USB_INTERFACES: usize> BridgeRuntime<HOSTS, USB_INTERFACES> {
    pub fn storage_state(&self) -> Result<StorageState, StorageError> {
        let mut state = self.bridge.storage_state(self.storage_generation)?;
        state.global_settings = self.global_settings;
        state.input_profiles = self.input_profiles.clone();
        state.wired_mapping = self.wired_mapping;
        Ok(state)
    }

    #[cfg(test)]
    pub(super) fn restore_storage_state<const COMMANDS: usize>(
        &mut self,
        storage: &StorageState,
        commands: &mut heapless::Vec<RuntimeCommand, COMMANDS>,
    ) -> Result<(), RuntimeError> {
        self.handle_input::<COMMANDS, { super::RUNTIME_BRIDGE_ACTION_CAPACITY }, { super::RUNTIME_BLE_EVENT_CAPACITY }>(
            super::RuntimeInput::RestoreStorage(storage),
            commands,
        )
    }

    pub(super) fn apply_storage_state<const COMMANDS: usize>(
        &mut self,
        storage: &StorageState,
        commands: &mut heapless::Vec<RuntimeCommand, COMMANDS>,
    ) -> Result<(), RuntimeError> {
        storage.validate()?;
        if COMMANDS == 0 {
            return Err(RuntimeError::CommandCapacity);
        }
        let boot_host = if storage.global_settings.boot_target != 0 {
            Some(HostId(storage.global_settings.boot_target))
        } else if storage.global_settings.restore_last_target {
            match storage.presentation.output_target {
                // Older images stored BLE selection only in last_active_host.
                StoredOutputTarget::Wired => storage.last_active_host,
                StoredOutputTarget::Ble(slot) => Some(slot.into()),
            }
        } else {
            None
        };
        let boot_slot = boot_host
            .filter(|selected| storage.hosts().iter().any(|host| host.host_id == *selected))
            .and_then(|host| host.validated().ok());
        self.bridge.restore_storage_with_target(
            storage,
            boot_slot.map(HostId::from),
            boot_slot.map_or(OutputTarget::Wired, |slot| OutputTarget::Ble(slot.into())),
        )?;
        self.storage_generation = storage.generation;
        self.global_settings = storage.global_settings;
        self.input_profiles = storage.input_profiles.clone();
        self.wired_mapping = storage.wired_mapping;
        self.bridge.data_plane_mut().clear_device_transforms();
        push_command(
            commands,
            RuntimeCommand::ApplyEffect(RuntimeEffect::SetLogLevel(self.global_settings.log_level)),
        )?;
        Ok(())
    }

    pub(super) fn push_storage_snapshot<const COMMANDS: usize>(
        &mut self,
        commands: &mut heapless::Vec<RuntimeCommand, COMMANDS>,
        priority: StoragePersistPriority,
    ) -> Result<(), RuntimeError> {
        if !self.storage_health.allows_persistent_mutation() {
            return Err(RuntimeError::StorageUnavailable);
        }
        self.storage_generation = self.storage_generation.wrapping_add(1);
        if HOSTS > STORED_HOSTS_MAX {
            self.bridge.storage_state(self.storage_generation)?;
        }
        push_command(commands, RuntimeCommand::PersistStorage { priority })
    }
}
