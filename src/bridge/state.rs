use super::{
    BleHostStateMachine, Bridge, BridgeAction, BridgeError, PairingSession, UsbHidInterfaceState,
};
use crate::dataplane::DataPlane;
use crate::ids::HostId;
use crate::input::KeyboardLedState;
use crate::output_target::routing::{RoutingInputs, computer_selection};
use crate::output_target::{
    OutputTarget, OutputTargetAvailability, OutputTargetState, StoredOutputTarget,
    StoredPresentationConfig,
};
use crate::storage::{StorageError, StorageState};

pub const BRIDGE_USB_HID_INTERFACES_MAX: usize = 8;
pub const BRIDGE_INPUT_INTERFACES_MAX: usize = BRIDGE_USB_HID_INTERFACES_MAX;

#[cfg_attr(test, derive(Clone))]
#[derive(Debug, Eq, PartialEq)]
pub struct BridgeState<const HOSTS: usize, const USB: usize = BRIDGE_USB_HID_INTERFACES_MAX> {
    pub data_plane: DataPlane,
    pub usb_hid_interfaces: [Option<UsbHidInterfaceState>; USB],
    pub hosts: BleHostStateMachine<HOSTS>,
    pub pairing: Option<PairingSession>,
    pub output_target: OutputTargetState,
    pub wired_availability: OutputTargetAvailability,
    pub(super) wired_suppression: Option<HostId>,
    pub(super) wired_unconfigured_timed_out: bool,
    pub wired_keyboard_leds: KeyboardLedState,
    pub wired_ble_host: Option<HostId>,
    pub mirror_target: Option<crate::output_target::StoredMirrorTarget>,
}

impl<const HOSTS: usize, const USB: usize> BridgeState<HOSTS, USB> {
    pub const fn new() -> Self {
        Self {
            data_plane: DataPlane::new(),
            usb_hid_interfaces: [None; USB],
            hosts: BleHostStateMachine::new(),
            pairing: None,
            output_target: OutputTargetState::new(),
            wired_availability: OutputTargetAvailability::Unavailable,
            wired_unconfigured_timed_out: false,
            wired_keyboard_leds: KeyboardLedState::empty(),
            wired_ble_host: None,
            wired_suppression: None,
            mirror_target: None,
        }
    }

    pub(super) fn routing_inputs(&self) -> RoutingInputs {
        RoutingInputs {
            selected: self.output_target.selected,
            linked: self.wired_ble_host,
            wired: self.wired_availability,
            unconfigured_timed_out: self.wired_unconfigured_timed_out,
        }
    }

    pub const fn pairable_host(&self) -> Option<HostId> {
        match self.pairing {
            Some(session) => Some(session.host_id),
            None => None,
        }
    }
}

impl<const HOSTS: usize, const USB: usize> Default for BridgeState<HOSTS, USB> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const HOSTS: usize, const USB: usize> Bridge<HOSTS, USB> {
    pub fn storage_state(&self, generation: u32) -> Result<StorageState, StorageError> {
        let mut storage = self.state.hosts.storage_state(generation)?;
        storage.last_active_host = match self.state.output_target.selected {
            OutputTarget::Wired => None,
            OutputTarget::Ble(host) => {
                Some(host).filter(|host| self.state.hosts.host(*host).is_some())
            }
        };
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
        let selected = storage
            .presentation
            .restored_target(storage.last_active_host);
        let change = self.restored_suppression_change(storage, selected);
        out.clear();
        if let Some(host) = change {
            super::push_action(out, BridgeAction::SetWiredSuppression { host })?;
        }
        self.restore_storage_with_target(storage, selected)?;
        self.configure_data_route(
            crate::key_mapping::DestinationMappingSettings::DEFAULT,
            None,
        );
        Ok(())
    }

    pub(crate) fn restored_suppression_change(
        &self,
        storage: &StorageState,
        selected: OutputTarget,
    ) -> Option<Option<HostId>> {
        RoutingInputs {
            linked: storage.presentation.wired_ble_host.map(HostId::from),
            ..self.state.routing_inputs()
        }
        .suppression_change(
            restored_selection(storage, selected),
            self.state.wired_suppression,
        )
    }

    pub(crate) fn restore_storage_with_target(
        &mut self,
        storage: &StorageState,
        selected: OutputTarget,
    ) -> Result<(), BridgeError> {
        storage.validate()?;
        self.state.hosts.restore_with_active(storage, None)?;
        self.state.output_target = OutputTargetState::new();
        self.state.mirror_target = storage.presentation.mirror_target;
        self.state.wired_ble_host = storage.presentation.wired_ble_host.map(HostId::from);
        if let Some(host) = self.restored_suppression_change(storage, selected) {
            self.state.wired_suppression = host;
        }
        self.state.pairing = None;
        self.resolve_restored_target(restored_selection(storage, selected))
    }
}

fn restored_selection(storage: &StorageState, selected: OutputTarget) -> OutputTarget {
    let linked = storage.presentation.wired_ble_host.map(HostId::from);
    match computer_selection(selected, linked) {
        OutputTarget::Ble(host)
            if !storage
                .hosts()
                .iter()
                .any(|p| p.host_id == host && !p.reconnect_paused) =>
        {
            OutputTarget::Wired
        }
        target => target,
    }
}
