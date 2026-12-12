use super::{BridgeRuntime, RuntimeCommand, RuntimeError, push_command};
use crate::bridge::{BridgeAction, BridgeEvent};
use crate::ids::{DeviceId, InterfaceId};
use crate::input_profile::{InputIdentity, InputProfileId};
use crate::storage::{FixedName, StoragePersistPriority};
use crate::usb_hid::output::KeyboardLedOutputReport;

impl<const HOSTS: usize, const USB_INTERFACES: usize> BridgeRuntime<HOSTS, USB_INTERFACES> {
    pub(super) fn usb_devices(&self) -> impl Iterator<Item = &super::UsbHidInterfaceState> {
        let interfaces = &self.bridge.state().usb_hid_interfaces;
        interfaces.iter().enumerate().filter_map(|(index, entry)| {
            let interface = entry.as_ref()?;
            (!interfaces[..index]
                .iter()
                .flatten()
                .any(|other| other.device_id == interface.device_id))
            .then_some(interface)
        })
    }

    pub(super) fn register_usb_hid_interface<const COMMANDS: usize, const ACTIONS: usize>(
        &mut self,
        interface_id: InterfaceId,
        device_id: DeviceId,
        led_output: Option<KeyboardLedOutputReport>,
        commands: &mut heapless::Vec<RuntimeCommand, COMMANDS>,
    ) -> Result<(), RuntimeError> {
        let first_interface_for_device = !self
            .bridge
            .state()
            .usb_hid_interfaces
            .iter()
            .flatten()
            .any(|interface| interface.device_id == device_id);
        self.apply_bridge_event::<COMMANDS, ACTIONS>(
            BridgeEvent::UsbHidInterfaceConnected {
                interface_id,
                device_id,
                led_output,
            },
            commands,
        )?;
        if first_interface_for_device {
            self.diagnostics_state.record_history(3, device_id.0);
            self.reconcile_wired_presentation(commands)?;
        }
        Ok(())
    }

    pub(super) fn unregister_usb_device<const COMMANDS: usize, const ACTIONS: usize>(
        &mut self,
        interface_id: InterfaceId,
        commands: &mut heapless::Vec<RuntimeCommand, COMMANDS>,
    ) -> Result<(), RuntimeError> {
        let removed = self.bridge.state().usb_hid_interface(interface_id).copied();
        self.apply_bridge_event::<COMMANDS, ACTIONS>(
            BridgeEvent::UsbDeviceRemoved { interface_id },
            commands,
        )?;
        if let Some(removed) = removed
            && !self
                .bridge
                .state()
                .usb_hid_interfaces
                .iter()
                .flatten()
                .any(|interface| interface.device_id == removed.device_id)
        {
            self.bridge
                .data_plane_mut()
                .remove_device(removed.device_id);
            if let Some(profile_id) = removed.input_profile_id
                && !self
                    .bridge
                    .state()
                    .usb_hid_interfaces
                    .iter()
                    .flatten()
                    .any(|interface| interface.input_profile_id == Some(profile_id))
            {
                let _ = self.input_profiles.disconnect(profile_id, self.now_ms);
                if self.storage_health.allows_persistent_mutation() {
                    self.push_storage_snapshot(commands, StoragePersistPriority::Lazy)?;
                }
            }
            self.diagnostics_state
                .record_history(4, removed.device_id.0);
            self.mirror
                .mirror_candidates
                .clear_source(removed.device_id);
            self.reconcile_wired_presentation(commands)?;
        }
        Ok(())
    }

    pub(super) fn update_usb_device_metadata<const COMMANDS: usize>(
        &mut self,
        device_id: DeviceId,
        identity: InputIdentity,
        name: FixedName,
        flags: u8,
        commands: &mut heapless::Vec<RuntimeCommand, COMMANDS>,
    ) -> Result<(), RuntimeError> {
        let is_new_profile = !self
            .input_profiles
            .profiles()
            .iter()
            .any(|profile| profile.identity == identity);
        let profile_id = self
            .input_profiles
            .observe(identity, self.now_ms)
            .map_err(|_| RuntimeError::InputProfileCapacity)?;
        if self.input_profile_for_device(device_id) != Some(profile_id) {
            self.bridge
                .data_plane_mut()
                .reset_device_transforms(&[device_id]);
        }
        for interface in self.bridge.usb_interfaces_mut().iter_mut().flatten() {
            if interface.device_id == device_id {
                interface.vendor_id = identity.vendor_id;
                interface.product_id = identity.product_id;
                interface.name = name;
                interface.flags |= flags;
                interface.input_profile_id = Some(profile_id);
            }
        }
        if let Some(last) = self.diagnostics_state.history.back_mut()
            && last.kind == 3
            && last.subject == device_id.0
        {
            last.vendor_id = identity.vendor_id;
            last.product_id = identity.product_id;
        }
        if is_new_profile && self.storage_health.allows_persistent_mutation() {
            self.push_storage_snapshot(commands, StoragePersistPriority::Lazy)?;
        }
        Ok(())
    }

    pub(super) fn reconcile_usb_host_power<const COMMANDS: usize>(
        &mut self,
        commands: &mut heapless::Vec<RuntimeCommand, COMMANDS>,
    ) -> Result<(), RuntimeError> {
        let usb_device_present = self
            .bridge
            .state()
            .usb_hid_interfaces
            .iter()
            .any(Option::is_some);
        let computer_connected = self.bridge.has_connected_computer();
        if let Some(state) =
            self.usb_host_power
                .update(self.now_ms, usb_device_present, computer_connected)
        {
            push_command(commands, RuntimeCommand::SetUsbHostBusState(state))?;
        }
        Ok(())
    }

    pub(super) fn reset_profile_inputs<const COMMANDS: usize, const ACTIONS: usize>(
        &mut self,
        profile_id: InputProfileId,
        commands: &mut heapless::Vec<RuntimeCommand, COMMANDS>,
    ) -> Result<(), RuntimeError> {
        let mut devices = heapless::Vec::<DeviceId, USB_INTERFACES>::new();
        for interface in self.bridge.state().usb_hid_interfaces.iter().flatten() {
            if interface.input_profile_id == Some(profile_id)
                && !devices.contains(&interface.device_id)
            {
                let _ = devices.push(interface.device_id);
            }
        }
        self.bridge
            .data_plane_mut()
            .reset_device_transforms(&devices);
        self.reset_input_devices::<COMMANDS, ACTIONS>(&devices, commands)
    }

    pub(super) fn reset_all_input_devices<const COMMANDS: usize, const ACTIONS: usize>(
        &mut self,
        commands: &mut heapless::Vec<RuntimeCommand, COMMANDS>,
    ) -> Result<(), RuntimeError> {
        let mut devices = heapless::Vec::<DeviceId, USB_INTERFACES>::new();
        for interface in self.bridge.state().usb_hid_interfaces.iter().flatten() {
            if !devices.contains(&interface.device_id) {
                let _ = devices.push(interface.device_id);
            }
        }
        self.reset_input_devices::<COMMANDS, ACTIONS>(&devices, commands)
    }

    fn reset_input_devices<const COMMANDS: usize, const ACTIONS: usize>(
        &mut self,
        devices: &[DeviceId],
        commands: &mut heapless::Vec<RuntimeCommand, COMMANDS>,
    ) -> Result<(), RuntimeError> {
        let mut actions = heapless::Vec::<BridgeAction, ACTIONS>::new();
        self.bridge.reset_input_devices(devices, &mut actions)?;
        for action in actions {
            self.dispatch_bridge_action(action, None, commands)?;
        }
        Ok(())
    }

    pub(super) fn suppress_mapping_for_connected_inputs(&mut self) {
        let (data_plane, interfaces) = self.bridge.input_and_usb_interfaces();
        data_plane.clear_mapping_suppression();
        for interface in interfaces.iter().flatten() {
            let keyboard = interface.flags & 0x02 != 0;
            let consumer = interface.flags & 0x08 != 0;
            if keyboard || consumer {
                data_plane.suppress_mapping(interface.device_id, keyboard, consumer);
            }
        }
    }
}
