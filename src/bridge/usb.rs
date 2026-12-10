use super::{
    Bridge, BridgeAction, BridgeError, BridgeEvent, BridgeState, NotifyReason, push_action,
};
use crate::ids::{DeviceId, HostId, InterfaceId};
use crate::input::{KeyboardLedState, MouseMovement, PhysicalInputState};
use crate::input_profile::InputProfileId;
use crate::output_target::OutputTarget;
use crate::reports::{
    BleKeyboardLedOutputReport, BleKeyboardOutputError, ConsumerReport, Keyboard6KroReport,
    MouseReport, ReportKind, StandardHidReport,
};
use crate::storage::FixedName;
use crate::usb_hid::output::KeyboardLedOutputReport;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct UsbHidInterfaceState {
    pub interface_id: InterfaceId,
    pub device_id: DeviceId,
    pub led_output: Option<KeyboardLedOutputReport>,
    pub vendor_id: u16,
    pub product_id: u16,
    pub name: FixedName,
    pub flags: u8,
    pub input_profile_id: Option<InputProfileId>,
}

impl<const HOSTS: usize, const USB: usize> Bridge<HOSTS, USB> {
    pub(crate) fn usb_interfaces_mut(&mut self) -> &mut [Option<UsbHidInterfaceState>; USB] {
        &mut self.state.usb_hid_interfaces
    }

    pub(super) fn usb_device_removed<const ACTIONS: usize>(
        &mut self,
        interface_id: InterfaceId,
        out: &mut heapless::Vec<BridgeAction, ACTIONS>,
    ) -> Result<(), BridgeError> {
        let previous_input = self.state.data_plane.input;
        self.state.remove_usb_hid_interface(interface_id);
        self.state
            .data_plane
            .input_devices
            .remove_interface(interface_id);
        self.state.data_plane.input = *self.state.data_plane.input_devices.aggregate();

        self.emit_input_removal_updates(&previous_input, out)?;
        self.push_status(out)
    }

    pub(crate) fn reset_input_devices<const ACTIONS: usize>(
        &mut self,
        device_ids: &[DeviceId],
        out: &mut heapless::Vec<BridgeAction, ACTIONS>,
    ) -> Result<(), BridgeError> {
        let previous_input = self.state.data_plane.input;
        if !self
            .state
            .data_plane
            .input_devices
            .remove_devices(device_ids)
        {
            return Ok(());
        }
        self.state.data_plane.input = *self.state.data_plane.input_devices.aggregate();
        self.emit_input_removal_updates(&previous_input, out)
    }

    pub(super) fn uses_wired_leds(&self) -> bool {
        self.state.output_target.selected == OutputTarget::Wired
            && self.state.hosts.active_target().is_none()
    }

    pub(super) fn apply_active_host_leds<const ACTIONS: usize>(
        &self,
        out: &mut heapless::Vec<BridgeAction, ACTIONS>,
    ) -> Result<(), BridgeError> {
        if self.uses_wired_leds() {
            return self.push_usb_keyboard_leds(self.state.wired_keyboard_leds, out);
        }
        let Some(active_target) = self.state.hosts.active_target() else {
            return Ok(());
        };
        let leds = self
            .state
            .hosts
            .host(active_target)
            .and_then(|host| host.keyboard_leds)
            .unwrap_or_else(KeyboardLedState::empty);
        self.push_usb_keyboard_leds(leds, out)
    }

    pub(super) fn push_usb_keyboard_leds<const ACTIONS: usize>(
        &self,
        leds: KeyboardLedState,
        out: &mut heapless::Vec<BridgeAction, ACTIONS>,
    ) -> Result<(), BridgeError> {
        for sink in self.state.usb_hid_interfaces.iter().flatten() {
            let Some(led_output) = sink.led_output else {
                continue;
            };
            push_action(
                out,
                BridgeAction::UsbSetKeyboardLeds {
                    interface_id: sink.interface_id,
                    device_id: sink.device_id,
                    led_output,
                    leds,
                },
            )?;
        }
        Ok(())
    }

    fn emit_input_removal_updates<const ACTIONS: usize>(
        &mut self,
        previous_input: &PhysicalInputState,
        out: &mut heapless::Vec<BridgeAction, ACTIONS>,
    ) -> Result<(), BridgeError> {
        let reason = NotifyReason::UsbDeviceRemovedRelease;
        let keyboard = self.state.data_plane.input.keyboard.to_frame()?;
        self.state
            .data_plane
            .input
            .keyboard
            .apply_frame(&keyboard, &mut self.state.data_plane.suppression.keyboard)?;

        if previous_input.keyboard != self.state.data_plane.input.keyboard
            && let Some(target) = self.ready_active_target(ReportKind::Keyboard)
        {
            let visible = self
                .state
                .data_plane
                .input
                .keyboard
                .visible_against(&self.state.data_plane.suppression.keyboard);
            push_action(
                out,
                BridgeAction::Notify {
                    target,
                    report: StandardHidReport::Keyboard(
                        Keyboard6KroReport::from_visible_state(&visible).report,
                    ),
                    reason,
                },
            )?;
        }

        self.state.data_plane.suppression.mouse_buttons = self
            .state
            .data_plane
            .suppression
            .mouse_buttons
            .intersection(self.state.data_plane.input.mouse.buttons);
        if previous_input.mouse.buttons != self.state.data_plane.input.mouse.buttons
            && let Some(target) = self.ready_active_target(ReportKind::Mouse)
        {
            let visible_buttons = self
                .state
                .data_plane
                .input
                .mouse
                .buttons
                .without(self.state.data_plane.suppression.mouse_buttons);
            push_action(
                out,
                BridgeAction::Notify {
                    target,
                    report: StandardHidReport::Mouse(MouseReport::from_frame(
                        visible_buttons,
                        MouseMovement::neutral(),
                    )),
                    reason,
                },
            )?;
        }

        if self.state.data_plane.input.consumer.active
            != self.state.data_plane.suppression.consumer.active
        {
            self.state.data_plane.suppression.consumer.active = None;
        }
        if previous_input.consumer.active != self.state.data_plane.input.consumer.active
            && let Some(target) = self.ready_active_target(ReportKind::Consumer)
        {
            let report = match self.state.data_plane.input.consumer.active {
                Some(usage) => ConsumerReport::from_usage(usage),
                None => ConsumerReport::release(),
            };
            push_action(
                out,
                BridgeAction::Notify {
                    target,
                    report: StandardHidReport::Consumer(report),
                    reason,
                },
            )?;
        }

        Ok(())
    }
}

impl<const HOSTS: usize, const USB: usize> BridgeState<HOSTS, USB> {
    pub(crate) fn usb_hid_interface(
        &self,
        interface_id: InterfaceId,
    ) -> Option<&UsbHidInterfaceState> {
        self.usb_hid_interfaces
            .iter()
            .flatten()
            .find(|interface| interface.interface_id == interface_id)
    }

    pub(super) fn upsert_usb_hid_interface(
        &mut self,
        interface_id: InterfaceId,
        device_id: DeviceId,
        led_output: Option<KeyboardLedOutputReport>,
    ) -> Result<(), BridgeError> {
        let index = self
            .usb_interface_index(interface_id)
            .or_else(|| self.usb_hid_interfaces.iter().position(Option::is_none))
            .ok_or(BridgeError::UsbHidInterfaceCapacity)?;
        self.usb_hid_interfaces[index] = Some(UsbHidInterfaceState {
            interface_id,
            device_id,
            led_output,
            vendor_id: 0,
            product_id: 0,
            name: FixedName::empty(),
            flags: if led_output.is_some() { 0x02 } else { 0 },
            input_profile_id: None,
        });
        Ok(())
    }

    fn usb_interface_index(&self, interface_id: InterfaceId) -> Option<usize> {
        self.usb_hid_interfaces
            .iter()
            .position(|entry| entry.is_some_and(|interface| interface.interface_id == interface_id))
    }

    fn remove_usb_hid_interface(&mut self, interface_id: InterfaceId) {
        if let Some(index) = self.usb_interface_index(interface_id) {
            self.usb_hid_interfaces[index] = None;
        }
    }
}

pub fn keyboard_led_event_from_ble_output(
    host_id: HostId,
    bytes: &[u8],
) -> Result<BridgeEvent, BleKeyboardOutputError> {
    let report = BleKeyboardLedOutputReport::from_bytes(bytes)?;
    Ok(BridgeEvent::HostKeyboardLedChanged {
        host_id,
        leds: report.leds(),
    })
}
