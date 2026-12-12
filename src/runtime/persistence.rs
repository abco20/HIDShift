use super::{BridgeRuntime, RuntimeCommand, RuntimeEffect, RuntimeError, push_command};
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
        let selected = storage.boot_target();
        let change = self.bridge.restored_suppression_change(storage, selected);
        if COMMANDS < 1 + usize::from(change.is_some()) {
            return Err(RuntimeError::CommandCapacity);
        }
        self.bridge.restore_storage_with_target(storage, selected)?;
        if let Some(host) = change {
            push_command(
                commands,
                RuntimeCommand::BleCommand(super::BleTaskCommand::SetWiredSuppression { host }),
            )?;
        }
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
