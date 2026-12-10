use super::target::TargetUpdate;
use super::{
    Bridge, BridgeAction, BridgeError, BridgeEvent, BridgeStatus, PairingSession, push_action,
};
use crate::ids::HostId;

impl<const HOSTS: usize, const USB: usize> Bridge<HOSTS, USB> {
    pub(crate) fn handle_control_event<const ACTIONS: usize>(
        &mut self,
        event: BridgeEvent,
        target_update: Option<TargetUpdate>,
        out: &mut heapless::Vec<BridgeAction, ACTIONS>,
    ) -> Result<(), BridgeError> {
        let mut trailing_action = None;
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
            }
            BridgeEvent::HostDisconnected { host_id } => {
                self.state.hosts.on_disconnected(host_id);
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
            }
            BridgeEvent::UsbHidInterfaceConnected {
                interface_id,
                device_id,
                led_output,
            } => {
                self.state
                    .upsert_usb_hid_interface(interface_id, device_id, led_output)?;
                return self.apply_active_host_leds(out);
            }
            BridgeEvent::HostKeyboardLedChanged { host_id, leds } => {
                self.state.hosts.on_keyboard_led_changed(host_id, leds)?;
                return if self.state.hosts.active_target() == Some(host_id) {
                    self.push_usb_keyboard_leds(leds, out)
                } else {
                    Ok(())
                };
            }
            BridgeEvent::WiredKeyboardLedChanged { leds } => {
                self.state.wired_keyboard_leds = leds;
                return if self.uses_wired_leds() {
                    self.push_usb_keyboard_leds(leds, out)
                } else {
                    Ok(())
                };
            }
            BridgeEvent::SetHostName {
                host_id,
                name,
                automatic,
            } => {
                if self.state.hosts.set_host_name(host_id, name, automatic)? {
                    push_action(out, BridgeAction::PersistProfiles)?;
                }
                return self.push_status(out);
            }
            BridgeEvent::EnterPairingMode { session } => self.enter_pairing_mode(session, out)?,
            BridgeEvent::PairingModeExpired { host_id } => {
                return self.expire_pairing_mode(host_id, out);
            }
            BridgeEvent::ClearHost { host_id } => {
                let was_pairable = self.state.pairable_host() == Some(host_id);
                if was_pairable {
                    self.state.pairing = None;
                    push_action(out, BridgeAction::RejectPairing { host_id })?;
                }
                let Some(host) = self.state.hosts.host(host_id) else {
                    return if was_pairable {
                        self.push_status(out)
                    } else {
                        Ok(())
                    };
                };
                trailing_action = Some(BridgeAction::ClearBond {
                    host_id,
                    bond: host.bond,
                });
                self.state.hosts.clear_host(host_id);
                push_action(out, BridgeAction::PersistProfiles)?;
            }
            BridgeEvent::SetHostReconnectPaused { host_id, paused } => {
                let Some(host) = self.state.hosts.host(host_id) else {
                    return Ok(());
                };
                if paused && host.reconnect_paused {
                    return self.push_status(out);
                }
                if paused {
                    self.state.hosts.on_disconnected(host_id);
                }
                if self.state.hosts.set_reconnect_paused(host_id, paused) {
                    push_action(out, BridgeAction::PersistProfiles)?;
                }
                // Connect can explicitly resume a host when global auto-reconnect is disabled.
                trailing_action = Some(BridgeAction::SetHostReconnectPaused { host_id, paused });
            }
            BridgeEvent::SetWiredHostLink { host } => {
                if self.state.wired_ble_host == host {
                    return Ok(());
                }
                push_action(out, BridgeAction::PersistProfiles)?;
            }
            BridgeEvent::SelectOutputTarget { .. }
            | BridgeEvent::WiredAvailabilityChanged { .. }
            | BridgeEvent::WiredPresentationChanging
            | BridgeEvent::WiredUnconfiguredTimedOut => {}
            BridgeEvent::UsbDeviceRemoved { interface_id } => {
                return self.usb_device_removed(interface_id, out);
            }
            BridgeEvent::ResetInputDevice { device_id } => {
                return self.reset_input_devices(core::slice::from_ref(&device_id), out);
            }
        }
        if let Some(update) = target_update {
            self.apply_target_update(update, out)?;
        }
        if let Some(action) = trailing_action {
            push_action(out, action)?;
        }
        self.push_status(out)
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
        )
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
