//! BLE task policy. The adapter owns the controller, timers and live GATT handles.

use super::connection::{BleConnectionSlots, BleInputGate, BlePairingBackoff, BlePeerIdentity};
use super::reconnect::{BleConnectionPolicy, BleReconnectPolicy};
use super::{BleHidAttribute, cccd_notify_enabled};
use crate::ids::{HOST_SLOT_COUNT, HostId};
use crate::runtime::BleTaskCommand;
use crate::storage::{StorageState, StoredBond, StoredHostProfile};

#[derive(Debug, Default, Eq, PartialEq)]
#[must_use]
pub struct BleControlEffects {
    pub restart_advertising: bool,
    pub disconnect_slot: Option<usize>,
    pub forget_peer: Option<BlePeerIdentity>,
    pub drop_notification: bool,
}

pub struct BleControlState {
    pairing_host: Option<HostId>,
    profiles: [StoredHostProfile; HOST_SLOT_COUNT],
    reconnect: BleReconnectPolicy<HOST_SLOT_COUNT>,
    input_gate: BleInputGate<HOST_SLOT_COUNT>,
    pairing_backoff: BlePairingBackoff<HOST_SLOT_COUNT>,
}

impl BleControlState {
    pub fn new(storage: Option<&StorageState>) -> Self {
        let mut profiles = [StoredHostProfile::empty(); HOST_SLOT_COUNT];
        if let Some(storage) = storage {
            for host in storage.hosts() {
                if let Some(index) = host.host_id.slot_index() {
                    profiles[index] = *host;
                }
            }
        }
        Self {
            pairing_host: None,
            profiles,
            reconnect: BleReconnectPolicy::from_storage(storage),
            input_gate: BleInputGate::new(),
            pairing_backoff: BlePairingBackoff::new(),
        }
    }

    pub fn request_deadline_ms(&self) -> Option<u64> {
        self.reconnect.request_deadline_ms()
    }

    pub fn connected(&mut self, host_id: HostId) {
        self.reconnect.connected(host_id);
    }

    pub fn connection_policy<const SLOTS: usize>(
        &mut self,
        slots: &BleConnectionSlots<SLOTS>,
        now_ms: u64,
    ) -> BleConnectionPolicy {
        self.reconnect.expire_request(now_ms);
        self.reconnect
            .evaluate(&self.profiles, slots, self.pairing_host)
    }

    /// Only a link request reads the clock. Ordinary input never restarts advertising.
    pub fn apply_command<const SLOTS: usize>(
        &mut self,
        command: BleTaskCommand,
        slots: &BleConnectionSlots<SLOTS>,
        now_ms: impl FnOnce() -> u64,
    ) -> BleControlEffects {
        let mut effects = BleControlEffects {
            restart_advertising: command.changes_advertising_policy(),
            ..Default::default()
        };
        match command {
            BleTaskCommand::Notify {
                host_id, reason, ..
            } => {
                effects.drop_notification = !self.input_gate.admit_notification(host_id, reason);
            }
            BleTaskCommand::ManagementResponse { .. } | BleTaskCommand::ManagementEvent { .. } => {}
            BleTaskCommand::ActivateInput { host_id } => {
                effects.restart_advertising = self.request_deadline_ms().is_some()
                    || slots.dispatch_slot_for_host(host_id).is_none();
                // Choose the idle link to evict while the previous active host is still protected.
                if self
                    .profile(host_id)
                    .is_some_and(|profile| profile.bond.is_some())
                {
                    effects.disconnect_slot = self.reconnect.request_link(slots, host_id, now_ms());
                }
                self.reconnect.activate(host_id);
                self.input_gate.activate(host_id);
            }
            BleTaskCommand::AllowPairing { host_id } => {
                effects.disconnect_slot = self.reconnect.prepare_pairing(slots, host_id);
                self.pairing_backoff.clear();
                self.pairing_host = Some(host_id);
            }
            BleTaskCommand::RejectPairing { host_id } => self.close_pairing(host_id),
            BleTaskCommand::ClearBond { host_id, bond } => {
                self.close_pairing(host_id);
                self.reconnect.reset_host(host_id);
                effects.forget_peer = self
                    .profile_mut(host_id)
                    .and_then(|profile| {
                        core::mem::replace(profile, StoredHostProfile::empty()).bond
                    })
                    .or(bond)
                    .map(BlePeerIdentity::from_bond);
            }
            BleTaskCommand::SetHostReconnectPaused { host_id, paused } => {
                if paused {
                    self.input_gate.block(host_id);
                } else {
                    effects.disconnect_slot = self.reconnect.request_link(slots, host_id, now_ms());
                }
                self.reconnect.set_paused(host_id, paused);
            }
            BleTaskCommand::SetAutoReconnect { enabled } => {
                self.reconnect.set_auto_reconnect(enabled)
            }
        }
        effects
    }

    fn close_pairing(&mut self, host_id: HostId) {
        if self.pairing_host == Some(host_id) {
            self.pairing_host = None;
            self.pairing_backoff.clear();
        }
    }

    pub fn pairing_host(&self) -> Option<HostId> {
        self.pairing_host
    }

    pub fn profiles(&self) -> &[StoredHostProfile] {
        &self.profiles
    }

    pub fn profile(&self, host_id: HostId) -> Option<&StoredHostProfile> {
        let profile = &self.profiles[host_id.slot_index()?];
        (profile.host_id == host_id).then_some(profile)
    }

    fn profile_mut(&mut self, host_id: HostId) -> Option<&mut StoredHostProfile> {
        self.profiles.get_mut(host_id.slot_index()?)
    }

    pub fn record_bond(&mut self, host_id: HostId, bond: StoredBond) -> bool {
        let Some(profile) = self.profile_mut(host_id) else {
            return false;
        };
        let changed = profile.bond != Some(bond);
        profile.host_id = host_id;
        profile.bond = Some(bond);
        profile.bonded = true;
        changed
    }

    pub fn update_subscription(
        &mut self,
        host_id: HostId,
        attribute: BleHidAttribute,
        data: &[u8],
    ) {
        let (Some(profile), Ok(enabled)) = (self.profile_mut(host_id), cccd_notify_enabled(data))
        else {
            return;
        };
        match attribute {
            BleHidAttribute::KeyboardInputCccd => profile.keyboard_cccd_enabled = enabled,
            BleHidAttribute::MouseInputCccd => profile.mouse_cccd_enabled = enabled,
            BleHidAttribute::ConsumerInputCccd => profile.consumer_cccd_enabled = enabled,
            BleHidAttribute::KeyboardOutputCccd => profile.keyboard_output_cccd_enabled = enabled,
            _ => {}
        }
    }

    pub fn pairing_backoff_remaining_ms(&self, peer: BlePeerIdentity, now_ms: u64) -> Option<u64> {
        self.pairing_backoff.blocked_remaining_ms(peer, now_ms)
    }

    pub fn record_pairing_failure(&mut self, peer: BlePeerIdentity, now_ms: u64) -> u64 {
        self.pairing_backoff.record_failure(peer, now_ms)
    }

    pub fn clear_pairing_failure(&mut self, peer: BlePeerIdentity) {
        self.pairing_backoff.clear_peer(peer);
    }

    pub fn record_pairing_rejection(&mut self, peer: BlePeerIdentity, now_ms: u64) -> bool {
        self.pairing_backoff.record_rejection(peer, now_ms)
    }
}

#[cfg(test)]
mod tests;
