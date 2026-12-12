//! Shared policy for controller advertising and host-side BLE admission.

use super::connection::{BleConnectionSlots, BlePeerIdentity, resolve_bonded_peer};
use crate::ids::HostId;
use crate::storage::{StorageState, StoredHostProfile};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ReconnectMode {
    Automatic,
    Paused,
    Resumed,
}

const LINK_REQUEST_TIMEOUT_MS: u64 = 30_000;

#[derive(Clone, Copy)]
struct LinkRequest {
    host: HostId,
    deadline_ms: u64,
}

/// Retained bonds outnumber live links. A requested handoff never changes persisted pause flags.
pub struct BleReconnectPolicy<const HOSTS: usize> {
    modes: [ReconnectMode; HOSTS],
    auto_reconnect: bool,
    recent: [HostId; HOSTS],
    active: Option<HostId>,
    requested: Option<LinkRequest>,
}

impl<const HOSTS: usize> BleReconnectPolicy<HOSTS> {
    pub fn from_storage(storage: Option<&StorageState>) -> Self {
        let mut policy = Self {
            modes: [ReconnectMode::Automatic; HOSTS],
            recent: core::array::from_fn(|i| HostId(i as u8 + 1)),
            active: storage.and_then(|s| match s.boot_target() {
                crate::output_target::OutputTarget::Ble(id) => Some(id),
                crate::output_target::OutputTarget::Wired => {
                    s.presentation.wired_ble_host.map(Into::into)
                }
            }),
            requested: None,
            auto_reconnect: storage.is_none_or(|state| state.global_settings.auto_reconnect),
        };
        if let Some(storage) = storage {
            for host in storage.hosts().iter().filter(|host| host.reconnect_paused) {
                policy.set_paused(host.host_id, true);
            }
        }
        policy
    }

    fn touch(&mut self, host: HostId) {
        if let Some(i) = self.recent.iter().position(|h| *h == host) {
            self.recent[i..].rotate_left(1);
        }
    }

    pub fn connected(&mut self, host: HostId) {
        self.touch(host);
        if self.requested_host() == Some(host) {
            self.cancel_request();
        }
    }

    pub fn activate(&mut self, host: HostId) {
        self.active = Some(host);
        self.touch(host);
    }

    pub fn cancel_request(&mut self) {
        self.requested = None;
    }

    fn requested_host(&self) -> Option<HostId> {
        self.requested.map(|request| request.host)
    }

    pub(super) fn request_deadline_ms(&self) -> Option<u64> {
        self.requested.map(|request| request.deadline_ms)
    }

    pub(super) fn expire_request(&mut self, now_ms: u64) {
        if self
            .request_deadline_ms()
            .is_some_and(|deadline| now_ms >= deadline)
        {
            self.cancel_request();
        }
    }

    /// Return the least recently used idle link to close. The caller waits
    /// for its disconnect event before admitting the replacement.
    pub fn request_link<const SLOTS: usize>(
        &mut self,
        slots: &BleConnectionSlots<SLOTS>,
        host: HostId,
        now_ms: u64,
    ) -> Option<usize> {
        self.requested = slots
            .dispatch_slot_for_host(host)
            .is_none()
            .then_some(LinkRequest {
                host,
                deadline_ms: now_ms.saturating_add(LINK_REQUEST_TIMEOUT_MS),
            });
        self.requested?;
        self.idle_slot_to_release(slots)
    }

    /// The pairing window reserves its own slot and owns its deadline.
    pub(super) fn prepare_pairing<const SLOTS: usize>(
        &mut self,
        slots: &BleConnectionSlots<SLOTS>,
        host: HostId,
    ) -> Option<usize> {
        self.cancel_request();
        self.reset_host(host);
        if slots.dispatch_slot_for_host(host).is_some() {
            return None;
        }
        self.idle_slot_to_release(slots)
    }

    fn idle_slot_to_release<const SLOTS: usize>(
        &self,
        slots: &BleConnectionSlots<SLOTS>,
    ) -> Option<usize> {
        if slots.has_free_slot() {
            return None;
        }
        self.recent
            .iter()
            .filter(|id| Some(**id) != self.active)
            .find_map(|id| slots.dispatch_slot_for_host(*id).map(|slot| slot.index()))
    }

    pub fn set_paused(&mut self, host_id: HostId, paused: bool) {
        if let Some(index) = host_id.slot_index_in(HOSTS) {
            if paused && self.requested_host() == Some(host_id) {
                self.cancel_request();
            }
            self.modes[index] = if paused {
                ReconnectMode::Paused
            } else {
                ReconnectMode::Resumed
            };
        }
    }

    pub fn reset_host(&mut self, host_id: HostId) {
        if let Some(index) = host_id.slot_index_in(HOSTS) {
            if self.requested_host() == Some(host_id) {
                self.cancel_request();
            }
            self.modes[index] = ReconnectMode::Automatic;
        }
    }

    fn allows_reconnect(&self, host_id: HostId, pairing: bool) -> bool {
        match host_id.slot_index().and_then(|i| self.modes.get(i)) {
            Some(ReconnectMode::Automatic) => self.auto_reconnect || pairing,
            Some(ReconnectMode::Resumed) => true,
            Some(ReconnectMode::Paused) | None => false,
        }
    }

    pub fn set_auto_reconnect(&mut self, enabled: bool) {
        self.auto_reconnect = enabled;
    }

    pub fn evaluate<const SLOTS: usize>(
        &self,
        profiles: &[StoredHostProfile],
        slots: &BleConnectionSlots<SLOTS>,
        pairing_host: Option<HostId>,
    ) -> BleConnectionPolicy {
        let mut peers = BleReconnectPeers::default();
        if !slots.has_free_slot() {
            return BleConnectionPolicy {
                peers,
                pairing_host: None,
            };
        }
        let pairing_host =
            pairing_host.filter(|host| slots.dispatch_slot_for_host(*host).is_none());
        let reserved = pairing_host
            .or(self.requested_host())
            .filter(|_| slots.connected_count() + 1 == SLOTS);
        for host in profiles {
            if let Some(bond) = host.bond
                && reserved.is_none_or(|id| id == host.host_id)
                && self.allows_reconnect(
                    host.host_id,
                    pairing_host == Some(host.host_id)
                        || self.requested_host() == Some(host.host_id),
                )
                && slots.dispatch_slot_for_host(host.host_id).is_none()
                && !slots.contains_peer(BlePeerIdentity::from_bond(bond))
            {
                peers.0 |= host.host_id.slot_mask();
            }
        }
        BleConnectionPolicy {
            peers,
            pairing_host,
        }
    }
}

/// Host slots represented in the controller lists. Invalidate the applied
/// set when replacing the identity or IRK of any slot it contains.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct BleReconnectPeers(u8);

impl BleReconnectPeers {
    pub fn contains(self, host: HostId) -> bool {
        self.0 & host.slot_mask() != 0
    }

    pub fn identities(
        self,
        profiles: &[StoredHostProfile],
    ) -> impl Iterator<Item = BlePeerIdentity> {
        profiles.iter().filter_map(move |host| {
            host.bond
                .filter(|_| self.contains(host.host_id))
                .map(BlePeerIdentity::from_bond)
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BleListCapacity {
    pub accept: u8,
    pub resolving: u8,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BleAdvertisingMode {
    Off,
    Filtered,
    Pairing,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BleAdvertisingPlan {
    pub mode: BleAdvertisingMode,
    pub peers: BleReconnectPeers,
    pub rebuild: bool,
    pub over_capacity: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BlePeerAdmission<'a> {
    Reconnect(&'a StoredHostProfile),
    Pair(HostId),
    RejectBonded(&'a StoredHostProfile),
    RejectUnknown,
}

#[derive(Clone, Copy)]
pub struct BleConnectionPolicy {
    peers: BleReconnectPeers,
    pairing_host: Option<HostId>,
}

impl BleConnectionPolicy {
    pub fn admit(
        self,
        profiles: &[StoredHostProfile],
        peer: BlePeerIdentity,
    ) -> BlePeerAdmission<'_> {
        // Recognize ineligible bonds before offering the open slot to an unknown peer.
        match resolve_bonded_peer(profiles.iter(), peer) {
            Some(host) if self.peers.contains(host.host_id) => BlePeerAdmission::Reconnect(host),
            Some(host) => BlePeerAdmission::RejectBonded(host),
            None => self
                .pairing_host
                .map_or(BlePeerAdmission::RejectUnknown, BlePeerAdmission::Pair),
        }
    }

    pub fn advertising_plan(
        self,
        profiles: &[StoredHostProfile],
        capacity: BleListCapacity,
        applied: Option<BleReconnectPeers>,
    ) -> BleAdvertisingPlan {
        let (accept, resolving) =
            self.peers
                .identities(profiles)
                .fold((0, 0), |(accept, resolving), peer| {
                    (accept + 1, resolving + usize::from(peer.peer_irk.is_some()))
                });
        let over_capacity =
            accept > capacity.accept as usize || resolving > capacity.resolving as usize;
        // Drop the entire controller set on overflow. Reconnect-only
        // advertising stays off until the complete eligible set fits again.
        let peers = if over_capacity {
            BleReconnectPeers::default()
        } else {
            self.peers
        };
        let mode = if self.pairing_host.is_some() {
            BleAdvertisingMode::Pairing
        } else if peers.0 == 0 {
            BleAdvertisingMode::Off
        } else {
            BleAdvertisingMode::Filtered
        };
        BleAdvertisingPlan {
            mode,
            peers,
            rebuild: applied != Some(peers),
            over_capacity,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ble::test_fixtures::{address_peer, peer, stored_host};

    #[test]
    fn explicit_switch_reserves_the_last_link_without_pausing_the_evicted_host() {
        let profiles: [_; 8] =
            core::array::from_fn(|i| stored_host(i as u8 + 1, peer(i as u8 + 1)));
        let mut policy = BleReconnectPolicy::<8>::from_storage(None);
        let mut slots = BleConnectionSlots::<4>::new();
        for id in [1, 2, 3, 4] {
            slots.connect_first_free(HostId(id), peer(id)).unwrap();
            policy.connected(HostId(id));
        }
        policy.activate(HostId(1));
        assert_eq!(policy.request_link(&slots, HostId(1), 0), None);
        assert_eq!(policy.request_link(&slots, HostId(8), 0), Some(1));
        slots.set_disconnected(1).unwrap();
        let reserved = policy.evaluate(&profiles, &slots, None);
        assert!(matches!(
            reserved.admit(&profiles, peer(8)),
            BlePeerAdmission::Reconnect(_)
        ));
        assert!(matches!(
            reserved.admit(&profiles, peer(2)),
            BlePeerAdmission::RejectBonded(_)
        ));
        policy.cancel_request();
        assert!(matches!(
            policy
                .evaluate(&profiles, &slots, None)
                .admit(&profiles, peer(2)),
            BlePeerAdmission::Reconnect(_)
        ));
        let pairing = policy.evaluate(&profiles[..7], &slots, Some(HostId(8)));
        assert_eq!(
            pairing.admit(&profiles[..7], peer(8)),
            BlePeerAdmission::Pair(HostId(8))
        );
        assert!(matches!(
            pairing.admit(&profiles[..7], peer(2)),
            BlePeerAdmission::RejectBonded(_)
        ));
        slots.connect_first_free(HostId(8), peer(8)).unwrap();
        policy.connected(HostId(8));
        assert_eq!(policy.request_link(&slots, HostId(5), 0), Some(2));
    }

    #[test]
    fn reconnect_plan_fits_mixed_identities_and_rebuilds_only_when_membership_changes() {
        let profiles = [stored_host(1, address_peer(1)), stored_host(2, peer(2))];
        let mut policy = BleReconnectPolicy::<4>::from_storage(None);
        let mut slots = BleConnectionSlots::<4>::new();
        let capacity = BleListCapacity {
            accept: 2,
            resolving: 1,
        };
        let available = policy.evaluate(&profiles, &slots, None);
        let plan = available.advertising_plan(&profiles, capacity, None);
        assert_eq!(plan.mode, BleAdvertisingMode::Filtered);
        assert!(plan.rebuild);
        assert_eq!(plan.peers.identities(&profiles).count(), 2);
        assert!(plan.peers.contains(HostId(2)));
        assert!(
            !available
                .advertising_plan(&profiles, capacity, Some(plan.peers))
                .rebuild
        );

        policy.set_paused(HostId(2), true);
        let paused = policy.evaluate(&profiles, &slots, Some(HostId(3)));
        let update = paused.advertising_plan(&profiles, capacity, Some(plan.peers));
        assert_eq!(update.mode, BleAdvertisingMode::Pairing);
        assert!(update.rebuild);
        assert_eq!(update.peers.identities(&profiles).count(), 1);
        assert_eq!(
            paused.admit(&profiles, peer(2)),
            BlePeerAdmission::RejectBonded(&profiles[1])
        );
        assert_eq!(
            paused.admit(&profiles, peer(3)),
            BlePeerAdmission::Pair(HostId(3))
        );

        slots
            .connect_first_free(HostId(1), address_peer(1))
            .unwrap();
        let active = policy.evaluate(&profiles, &slots, None);
        let empty = active.advertising_plan(&profiles, capacity, Some(update.peers));
        assert_eq!(empty.mode, BleAdvertisingMode::Off);
        assert!(empty.rebuild);
        assert_eq!(
            active.admit(&profiles, address_peer(1)),
            BlePeerAdmission::RejectBonded(&profiles[0])
        );

        slots.set_disconnected(0).unwrap();
        let restored = policy.evaluate(&profiles, &slots, None);
        assert_eq!(
            restored
                .advertising_plan(&profiles, capacity, Some(empty.peers))
                .mode,
            BleAdvertisingMode::Filtered
        );
    }

    #[test]
    fn capacity_overflow_clears_lists_and_only_an_open_pairing_window_can_advertise() {
        let profiles = [stored_host(1, address_peer(1)), stored_host(2, peer(2))];
        let policy = BleReconnectPolicy::<4>::from_storage(None);
        let slots = BleConnectionSlots::<4>::new();
        let available = policy.evaluate(&profiles, &slots, None);
        for capacity in [
            BleListCapacity {
                accept: 1,
                resolving: 1,
            },
            BleListCapacity {
                accept: 2,
                resolving: 0,
            },
        ] {
            let closed = available.advertising_plan(&profiles, capacity, Some(available.peers));
            assert!(closed.over_capacity);
            assert!(closed.rebuild);
            assert_eq!(closed.peers.identities(&profiles).count(), 0);
            assert_eq!(closed.mode, BleAdvertisingMode::Off);
            let open = policy.evaluate(&profiles, &slots, Some(HostId(3)));
            let open_plan = open.advertising_plan(&profiles, capacity, Some(closed.peers));
            assert_eq!(open_plan.mode, BleAdvertisingMode::Pairing);
            assert!(!open_plan.rebuild);
            assert_eq!(
                open.admit(&profiles, peer(3)),
                BlePeerAdmission::Pair(HostId(3))
            );
        }
    }

    #[test]
    fn auto_reconnect_changes_live_and_forget_allows_pairing_without_reboot() {
        let profiles = [stored_host(1, peer(1)), stored_host(2, peer(2))];
        let mut policy = BleReconnectPolicy::<4>::from_storage(None);
        let slots = BleConnectionSlots::<4>::new();
        let capacity = BleListCapacity {
            accept: 4,
            resolving: 4,
        };
        policy.set_auto_reconnect(false);
        let disabled = policy.evaluate(&profiles, &slots, Some(HostId(3)));
        assert_eq!(disabled.peers.identities(&profiles).count(), 0);
        assert_eq!(
            disabled.admit(&profiles, peer(1)),
            BlePeerAdmission::RejectBonded(&profiles[0])
        );
        policy.set_paused(HostId(2), false);
        let resumed = policy.evaluate(&profiles, &slots, None);
        assert_eq!(
            resumed.admit(&profiles, peer(2)),
            BlePeerAdmission::Reconnect(&profiles[1])
        );
        policy.set_auto_reconnect(true);
        let enabled = policy.evaluate(&profiles, &slots, None);
        assert_eq!(enabled.peers.identities(&profiles).count(), 2);

        let remaining = &profiles[..1];
        let forgotten = policy.evaluate(remaining, &slots, None);
        let plan = forgotten.advertising_plan(remaining, capacity, Some(enabled.peers));
        assert!(plan.rebuild);
        assert_eq!(plan.peers.identities(remaining).count(), 1);
        assert_eq!(
            forgotten.admit(remaining, peer(2)),
            BlePeerAdmission::RejectUnknown
        );
        let pairing = policy.evaluate(remaining, &slots, Some(HostId(2)));
        assert_eq!(
            pairing.admit(remaining, peer(2)),
            BlePeerAdmission::Pair(HostId(2))
        );
        assert!(
            !pairing
                .advertising_plan(remaining, capacity, Some(plan.peers))
                .rebuild
        );
    }

    #[test]
    fn occupied_pairing_slot_filters_other_bonds_until_it_frees_up() {
        let profiles = [stored_host(1, address_peer(1))];
        let policy = BleReconnectPolicy::<4>::from_storage(None);
        let mut slots = BleConnectionSlots::<4>::new();
        slots.connect_first_free(HostId(2), peer(2)).unwrap();
        let occupied = policy.evaluate(&profiles, &slots, Some(HostId(2)));
        let capacity = BleListCapacity {
            accept: 4,
            resolving: 4,
        };
        assert_eq!(
            occupied.advertising_plan(&profiles, capacity, None).mode,
            BleAdvertisingMode::Filtered
        );
        assert_eq!(
            occupied.admit(&profiles, peer(3)),
            BlePeerAdmission::RejectUnknown
        );
        slots.set_disconnected(0).unwrap();
        let free = policy.evaluate(&profiles, &slots, Some(HostId(2)));
        assert_eq!(
            free.advertising_plan(&profiles, capacity, None).mode,
            BleAdvertisingMode::Pairing
        );
    }

    #[test]
    fn additional_connection_advertising_restores_retained_sessions() {
        let mut storage = StorageState::new(1);
        storage.push_host(stored_host(1, peer(1))).unwrap();
        let mut second = stored_host(2, peer(2));
        second.reconnect_paused = true;
        storage.push_host(second).unwrap();
        let mut policy = BleReconnectPolicy::<4>::from_storage(Some(&storage));
        let mut slots = BleConnectionSlots::<2>::new();
        let advertise =
            |policy: &BleReconnectPolicy<4>, slots: &BleConnectionSlots<2>, pairing: bool| {
                policy
                    .evaluate(storage.hosts(), slots, pairing.then_some(HostId(2)))
                    .advertising_plan(
                        storage.hosts(),
                        BleListCapacity {
                            accept: 4,
                            resolving: 4,
                        },
                        None,
                    )
                    .mode
                    != BleAdvertisingMode::Off
            };
        assert!(advertise(&policy, &slots, false));
        slots.connect_first_free(HostId(1), peer(1)).unwrap();
        assert!(!advertise(&policy, &slots, false));
        assert!(advertise(&policy, &slots, true));

        policy.set_paused(HostId(2), false);
        assert!(advertise(&policy, &slots, false));
        let second_slot = slots.connect_first_free(HostId(2), peer(2)).unwrap();
        assert!(!advertise(&policy, &slots, true));

        policy.set_paused(HostId(2), true);
        slots.set_disconnected(second_slot.index()).unwrap();
        assert!(!advertise(&policy, &slots, false));
        policy.set_paused(HostId(1), true);
        slots.set_disconnected(0).unwrap();
        assert!(!advertise(&policy, &slots, false));
        assert!(advertise(&policy, &slots, true));
    }

    #[test]
    fn explicit_resume_allows_reconnect_when_global_auto_reconnect_is_disabled() {
        let mut storage = StorageState::new(1);
        storage.global_settings.auto_reconnect = false;
        storage.push_host(stored_host(1, peer(1))).unwrap();
        let host = HostId(1);
        let mut policy = BleReconnectPolicy::<4>::from_storage(Some(&storage));
        let mut slots = BleConnectionSlots::<2>::new();
        let mode = |policy: &BleReconnectPolicy<4>, slots: &BleConnectionSlots<2>| {
            policy
                .evaluate(storage.hosts(), slots, None)
                .advertising_plan(
                    storage.hosts(),
                    BleListCapacity {
                        accept: 4,
                        resolving: 4,
                    },
                    None,
                )
                .mode
        };
        assert_eq!(mode(&policy, &slots), BleAdvertisingMode::Off);
        policy.set_paused(host, false);
        assert_eq!(mode(&policy, &slots), BleAdvertisingMode::Filtered);
        let slot = slots.connect_first_free(host, peer(1)).unwrap();
        assert_eq!(mode(&policy, &slots), BleAdvertisingMode::Off);
        slots.set_disconnected(slot.index()).unwrap();
        assert_eq!(mode(&policy, &slots), BleAdvertisingMode::Filtered);
        policy.reset_host(host);
        assert_eq!(mode(&policy, &slots), BleAdvertisingMode::Off);
    }
}
