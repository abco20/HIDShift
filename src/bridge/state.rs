use super::{BleHostStateMachine, Bridge, BridgeAction, BridgeError, UsbHidInterfaceRegistration};
use crate::dataplane::DataPlane;
use crate::ids::HostId;
use crate::input::KeyboardLedState;
use crate::output_target::{
    OutputTarget, OutputTargetAvailability, OutputTargetState, StoredOutputTarget,
    StoredPresentationConfig,
};
use crate::storage::{StorageError, StorageState};

pub const BRIDGE_USB_HID_INTERFACES_MAX: usize = 8;
pub const BRIDGE_INPUT_INTERFACES_MAX: usize = BRIDGE_USB_HID_INTERFACES_MAX;

#[cfg_attr(test, derive(Clone))]
#[derive(Debug, Eq, PartialEq)]
pub struct BridgeState<const HOSTS: usize> {
    pub data_plane: DataPlane,
    pub usb_hid_interfaces:
        heapless::Vec<UsbHidInterfaceRegistration, BRIDGE_USB_HID_INTERFACES_MAX>,
    pub hosts: BleHostStateMachine<HOSTS>,
    pub pairable_host: Option<HostId>,
    pub output_target: OutputTargetState,
    pub wired_availability: OutputTargetAvailability,
    pub wired_keyboard_leds: KeyboardLedState,
    pub wired_ble_host: Option<HostId>,
    pub mirror_target: Option<crate::output_target::StoredMirrorTarget>,
}

impl<const HOSTS: usize> BridgeState<HOSTS> {
    pub const fn new() -> Self {
        Self {
            data_plane: DataPlane::new(),
            usb_hid_interfaces: heapless::Vec::new(),
            hosts: BleHostStateMachine::new(),
            pairable_host: None,
            output_target: OutputTargetState::new(),
            wired_availability: OutputTargetAvailability::Unavailable,
            wired_keyboard_leds: KeyboardLedState::empty(),
            wired_ble_host: None,
            mirror_target: None,
        }
    }
}

impl<const HOSTS: usize> Default for BridgeState<HOSTS> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const HOSTS: usize> Bridge<HOSTS> {
    pub fn storage_state(&self, generation: u32) -> Result<StorageState, StorageError> {
        let mut storage = self.state.hosts.storage_state(generation)?;
        storage.presentation = StoredPresentationConfig {
            output_target: match self.state.output_target.selected {
                OutputTarget::Wired => StoredOutputTarget::Wired,
                OutputTarget::Ble(host_id) => StoredOutputTarget::Ble(
                    host_id
                        .validated()
                        .map_err(|_| StorageError::InvalidHostId)?,
                ),
            },
            wired_ble_host: self
                .state
                .wired_ble_host
                .map(|host| host.validated())
                .transpose()
                .map_err(|_| StorageError::InvalidHostId)?,
            mirror_target: self.state.mirror_target,
        };
        Ok(storage)
    }

    pub fn restore_storage_state<const ACTIONS: usize>(
        &mut self,
        storage: &StorageState,
        out: &mut heapless::Vec<BridgeAction, ACTIONS>,
    ) -> Result<(), BridgeError> {
        let selected = match (storage.presentation.output_target, storage.last_active_host) {
            (StoredOutputTarget::Wired, Some(host_id)) => OutputTarget::Ble(host_id),
            (stored, _) => stored.as_output_target(),
        };
        self.restore_storage_with_target(storage, storage.last_active_host, selected)?;
        out.clear();
        Ok(())
    }

    pub(crate) fn restore_storage_with_target(
        &mut self,
        storage: &StorageState,
        last_active_host: Option<HostId>,
        selected: OutputTarget,
    ) -> Result<(), BridgeError> {
        storage.validate()?;
        self.state
            .hosts
            .restore_with_active(storage, last_active_host)?;
        self.state.output_target = OutputTargetState::new();
        self.state.output_target.selected = selected;
        self.state.mirror_target = storage.presentation.mirror_target;
        self.state.wired_ble_host = storage
            .presentation
            .wired_ble_host
            .map(|slot| HostId(slot.get()));
        if self.state.output_target.selected == OutputTarget::Wired {
            self.state.hosts.clear_active_target();
        }
        self.state.pairable_host = None;
        self.refresh_data_route();
        Ok(())
    }
}
