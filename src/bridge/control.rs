use super::target::TargetTransition;
use super::{
    Bridge, BridgeAction, BridgeError, BridgeEvent, BridgeStatus, NotifyReason, PairingSession,
    push_action,
};
use crate::ids::HostId;
use crate::input::KeyboardLedState;
use crate::output_target::OutputTarget;

impl<const HOSTS: usize, const USB: usize> Bridge<HOSTS, USB> {
    pub(crate) fn handle_control_event<const ACTIONS: usize>(
        &mut self,
        event: BridgeEvent,
        out: &mut heapless::Vec<BridgeAction, ACTIONS>,
    ) -> Result<(), BridgeError> {
        match event {
            BridgeEvent::InputFrame(_) => unreachable!("input frames use the data plane"),
            BridgeEvent::HostConnected { host_id } => {
                if self
                    .state
                    .hosts
                    .host(host_id)
                    .is_some_and(|host| host.reconnect_paused)
                {
                    return Ok(());
                }
                self.state.hosts.on_connected(host_id)?;
                self.refresh_selected_target_availability();
                self.push_status(out)
            }
            BridgeEvent::HostDisconnected { host_id } => {
                let should_fallback =
                    self.state.output_target.active == Some(OutputTarget::Ble(host_id));
                self.state.hosts.on_disconnected(host_id);
                self.refresh_selected_target_availability();
                if should_fallback && let Some(target) = self.next_ready_output_target() {
                    self.transition_output_target(target, TargetTransition::LinkLost, out)?;
                }
                self.push_status(out)
            }
            BridgeEvent::HostSecurityChanged {
                host_id,
                encrypted,
                bonded,
                bond,
            } => {
                let bond_changed = self
                    .state
                    .hosts
                    .on_security_changed(host_id, encrypted, bonded, bond)?;
                let pairing_completed = bonded && self.state.pairable_host() == Some(host_id);
                let pause_cleared =
                    pairing_completed && self.state.hosts.set_reconnect_paused(host_id, false);
                if bond_changed || pause_cleared {
                    push_action(out, BridgeAction::PersistProfiles)?;
                }
                if pairing_completed {
                    self.state.pairing = None;
                    push_action(out, BridgeAction::RejectPairing { host_id })?;
                }
                self.refresh_selected_target_availability();
                self.push_status(out)
            }
            BridgeEvent::CccdChanged {
                host_id,
                report,
                enabled,
            } => {
                let persist = self.state.hosts.on_cccd_changed(host_id, report, enabled)?;
                if persist {
                    push_action(out, BridgeAction::PersistProfiles)?;
                }
                self.refresh_selected_target_availability();
                self.push_status(out)
            }
            BridgeEvent::UsbHidInterfaceConnected {
                interface_id,
                device_id,
                led_output,
            } => {
                self.state
                    .upsert_usb_hid_interface(interface_id, device_id, led_output)?;
                self.apply_active_host_leds(out)
            }
            BridgeEvent::HostKeyboardLedChanged { host_id, leds } => {
                self.state.hosts.on_keyboard_led_changed(host_id, leds)?;
                if self.state.hosts.active_target() == Some(host_id) {
                    self.push_usb_keyboard_leds(leds, out)
                } else {
                    Ok(())
                }
            }
            BridgeEvent::WiredKeyboardLedChanged { leds } => {
                self.state.wired_keyboard_leds = leds;
                if self.state.output_target.selected == OutputTarget::Wired {
                    self.push_usb_keyboard_leds(leds, out)
                } else {
                    Ok(())
                }
            }
            BridgeEvent::SetHostName { host_id, name } => {
                if self.state.hosts.set_name(host_id, name)? {
                    push_action(out, BridgeAction::PersistProfiles)?;
                }
                self.push_status(out)
            }
            BridgeEvent::EnterPairingMode { session } => self.enter_pairing_mode(session, out),
            BridgeEvent::PairingModeExpired { host_id } => self.expire_pairing_mode(host_id, out),
            BridgeEvent::ClearHost { host_id } => self.clear_host(host_id, out),
            BridgeEvent::SetHostReconnectPaused { host_id, paused } => {
                self.set_host_reconnect_paused(host_id, paused, out)
            }
            BridgeEvent::SelectOutputTarget { target } => self.select_output_target(target, out),
            BridgeEvent::WiredAvailabilityChanged { availability } => {
                self.wired_availability_changed(availability, out)
            }
            BridgeEvent::UsbDeviceRemoved { interface_id } => {
                self.usb_device_removed(interface_id, out)
            }
            BridgeEvent::ResetInputDevice { device_id } => {
                self.reset_input_devices(core::slice::from_ref(&device_id), out)
            }
        }
    }

    fn enter_pairing_mode<const ACTIONS: usize>(
        &mut self,
        session: PairingSession,
        out: &mut heapless::Vec<BridgeAction, ACTIONS>,
    ) -> Result<(), BridgeError> {
        if self
            .state
            .hosts
            .set_reconnect_paused(session.host_id, false)
        {
            push_action(out, BridgeAction::PersistProfiles)?;
        }
        if let Some(previous) = self.state.pairing.replace(session)
            && previous.host_id != session.host_id
        {
            push_action(
                out,
                BridgeAction::RejectPairing {
                    host_id: previous.host_id,
                },
            )?;
        }
        push_action(
            out,
            BridgeAction::AllowPairing {
                host_id: session.host_id,
            },
        )?;
        self.push_status(out)
    }

    fn set_host_reconnect_paused<const ACTIONS: usize>(
        &mut self,
        host_id: HostId,
        paused: bool,
        out: &mut heapless::Vec<BridgeAction, ACTIONS>,
    ) -> Result<(), BridgeError> {
        let Some(host) = self.state.hosts.host(host_id) else {
            return Ok(());
        };
        if paused {
            if host.reconnect_paused {
                return self.push_status(out);
            }
            if let Some(target) = self.manual_disconnect_fallback(host_id) {
                self.transition_output_target(target, TargetTransition::ManualDisconnect, out)?;
            }
            self.state.hosts.on_disconnected(host_id);
        }
        if self.state.hosts.set_reconnect_paused(host_id, paused) {
            push_action(out, BridgeAction::PersistProfiles)?;
        }
        // Connect can also explicitly resume a host when global auto-reconnect is disabled.
        push_action(
            out,
            BridgeAction::SetHostReconnectPaused { host_id, paused },
        )?;
        self.push_status(out)
    }

    fn expire_pairing_mode<const ACTIONS: usize>(
        &mut self,
        host_id: HostId,
        out: &mut heapless::Vec<BridgeAction, ACTIONS>,
    ) -> Result<(), BridgeError> {
        if self.state.pairable_host() == Some(host_id) {
            self.state.pairing = None;
            push_action(out, BridgeAction::RejectPairing { host_id })?;
            self.push_status(out)?;
        }
        Ok(())
    }

    fn clear_host<const ACTIONS: usize>(
        &mut self,
        host_id: HostId,
        out: &mut heapless::Vec<BridgeAction, ACTIONS>,
    ) -> Result<(), BridgeError> {
        let was_active = self.state.hosts.active_target() == Some(host_id);
        let bond = self.state.hosts.host(host_id).and_then(|host| host.bond);
        if was_active {
            self.push_neutral_reports(
                OutputTarget::Ble(host_id),
                NotifyReason::SafetyRelease,
                out,
            )?;
        }
        if self.state.pairable_host() == Some(host_id) {
            self.state.pairing = None;
            push_action(out, BridgeAction::RejectPairing { host_id })?;
        }
        let removed = self.state.hosts.clear_host(host_id);
        if removed {
            if self.state.wired_ble_host == Some(host_id) {
                self.state.wired_ble_host = None;
            }
            push_action(out, BridgeAction::ClearBond { host_id, bond })?;
            push_action(out, BridgeAction::PersistProfiles)?;
            if was_active {
                self.push_usb_keyboard_leds(KeyboardLedState::empty(), out)?;
            }
            self.push_status(out)?;
        }
        Ok(())
    }

    pub(super) fn push_status<const ACTIONS: usize>(
        &self,
        out: &mut heapless::Vec<BridgeAction, ACTIONS>,
    ) -> Result<(), BridgeError> {
        push_action(out, BridgeAction::StatusChanged(self.status()))
    }

    pub(super) fn status(&self) -> BridgeStatus {
        BridgeStatus {
            active_target: self.state.hosts.active_target(),
            pairable_host: self.state.pairable_host(),
        }
    }
}
