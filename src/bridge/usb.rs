use super::{
    Bridge, BridgeAction, BridgeError, BridgeEvent, BridgeState, NotifyReason, push_action,
};
use crate::ids::{DeviceId, HostId, InterfaceId};
use crate::input::{KeyboardLedState, MouseMovement, PhysicalInputState};
use crate::output_target::OutputTarget;
use crate::reports::{
    BleKeyboardLedOutputReport, BleKeyboardOutputError, ConsumerReport, Keyboard6KroReport,
    MouseReport, ReportKind, StandardHidReport,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct UsbHidInterfaceRegistration {
    pub interface_id: InterfaceId,
    pub device_id: DeviceId,
    pub keyboard_led_sink: bool,
}

impl<const HOSTS: usize> Bridge<HOSTS> {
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

    pub(super) fn apply_active_host_leds<const ACTIONS: usize>(
        &self,
        out: &mut heapless::Vec<BridgeAction, ACTIONS>,
    ) -> Result<(), BridgeError> {
        if self.state.output_target.selected == OutputTarget::Wired {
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
        for sink in self
            .state
            .usb_hid_interfaces
            .iter()
            .copied()
            .filter(|sink| sink.keyboard_led_sink)
        {
            push_action(
                out,
                BridgeAction::UsbSetKeyboardLeds {
                    interface_id: sink.interface_id,
                    device_id: sink.device_id,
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

impl<const HOSTS: usize> BridgeState<HOSTS> {
    pub(super) fn upsert_usb_hid_interface(
        &mut self,
        interface_id: InterfaceId,
        device_id: DeviceId,
        keyboard_led_sink: bool,
    ) -> Result<(), BridgeError> {
        if let Some(index) = self
            .usb_hid_interfaces
            .iter()
            .position(|sink| sink.interface_id == interface_id)
        {
            self.usb_hid_interfaces[index] = UsbHidInterfaceRegistration {
                interface_id,
                device_id,
                keyboard_led_sink,
            };
            return Ok(());
        }
        self.usb_hid_interfaces
            .push(UsbHidInterfaceRegistration {
                interface_id,
                device_id,
                keyboard_led_sink,
            })
            .map_err(|_| BridgeError::UsbHidInterfaceCapacity)
    }

    fn remove_usb_hid_interface(&mut self, interface_id: InterfaceId) {
        if let Some(index) = self
            .usb_hid_interfaces
            .iter()
            .position(|sink| sink.interface_id == interface_id)
        {
            self.usb_hid_interfaces.swap_remove(index);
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
