//! Allocation and lookup of live BLE links. Host IDs survive slot reuse.

mod backoff;
mod delivery;
mod peer;
mod timing;

pub use backoff::{BLE_PAIRING_BACKOFF_STEPS_MS, BlePairingBackoff};
pub use delivery::{
    BLE_NOTIFY_FAILURE_DISCONNECT_THRESHOLD, BleInputGate, BleNotifyFailureAction, BleNotifyHealth,
};
pub use peer::{BlePeerIdentity, resolve_bonded_host, resolve_bonded_peer, resolve_host_id};
pub use timing::{
    BleConnectionParameters, BleConnectionTiming, BleConnectionTimingGate,
    connection_timing_update_required, low_latency_ble_connection_timing,
};

use crate::ids::HostId;

/// What the peripheral was doing when the link ended. The HCI reason is
/// recorded separately, including for locally requested disconnects.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BleDisconnectSource {
    Controller,
    DuringNotify,
    LocalRequest,
    NotifyTimeout,
    NotifyOutOfMemory,
    NotifyError,
}

impl BleDisconnectSource {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Controller => "controller",
            Self::DuringNotify => "during_notify",
            Self::LocalRequest => "local_request",
            Self::NotifyTimeout => "notify_timeout",
            Self::NotifyOutOfMemory => "notify_out_of_memory",
            Self::NotifyError => "notify_error",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BleDisconnectTx {
    pub source: BleDisconnectSource,
    pub free: u8,
    pub pending: u8,
    pub other_pending: u8,
}

impl core::fmt::Display for BleDisconnectTx {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            f,
            "source={} acl_free={} acl_pending={} acl_other_pending={}",
            self.source.as_str(),
            self.free,
            self.pending,
            self.other_pending
        )
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BleConnectionSlotError {
    InvalidSlot,
    InvalidHost,
    NoFreeSlot,
    DuplicateHost,
    DuplicatePeer,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BleConnectionEntry {
    pub host_id: HostId,
    pub peer_identity: BlePeerIdentity,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BleConnectionSlots<const SLOTS: usize> {
    entries: [Option<BleConnectionEntry>; SLOTS],
}

impl<const SLOTS: usize> BleConnectionSlots<SLOTS> {
    pub const fn new() -> Self {
        Self {
            entries: [None; SLOTS],
        }
    }

    #[cfg(test)]
    const fn with_entries(entries: [Option<BleConnectionEntry>; SLOTS]) -> Self {
        Self { entries }
    }

    pub fn connect_first_free(
        &mut self,
        host_id: HostId,
        peer_identity: BlePeerIdentity,
    ) -> Result<BleConnectionSlot, BleConnectionSlotError> {
        self.connect(None, host_id, peer_identity)
    }

    pub fn set_connected(
        &mut self,
        slot: usize,
        host_id: HostId,
        peer_identity: BlePeerIdentity,
    ) -> Result<BleConnectionSlot, BleConnectionSlotError> {
        if slot >= SLOTS {
            return Err(BleConnectionSlotError::InvalidSlot);
        }
        self.connect(Some(slot), host_id, peer_identity)
    }

    fn connect(
        &mut self,
        replacing_slot: Option<usize>,
        host_id: HostId,
        peer_identity: BlePeerIdentity,
    ) -> Result<BleConnectionSlot, BleConnectionSlotError> {
        host_id
            .validated()
            .map_err(|_| BleConnectionSlotError::InvalidHost)?;
        let mut available = replacing_slot;
        for (slot, entry) in self.entries.iter().enumerate() {
            if replacing_slot == Some(slot) {
                continue;
            }
            let Some(entry) = entry else {
                available.get_or_insert(slot);
                continue;
            };
            if entry.host_id == host_id {
                return Err(BleConnectionSlotError::DuplicateHost);
            }
            if entry.peer_identity.matches_peer(peer_identity) {
                return Err(BleConnectionSlotError::DuplicatePeer);
            }
        }
        let slot = available.ok_or(BleConnectionSlotError::NoFreeSlot)?;
        self.entries[slot] = Some(BleConnectionEntry {
            host_id,
            peer_identity,
        });
        Ok(BleConnectionSlot::new(slot, host_id))
    }

    pub fn set_disconnected(
        &mut self,
        slot: usize,
    ) -> Result<Option<BleConnectionSlot>, BleConnectionSlotError> {
        let entry = self
            .entries
            .get_mut(slot)
            .ok_or(BleConnectionSlotError::InvalidSlot)?
            .take();
        Ok(entry.map(|entry| BleConnectionSlot::new(slot, entry.host_id)))
    }

    pub fn dispatch_slot_for_host(&self, host_id: HostId) -> Option<BleConnectionSlot> {
        self.entries
            .iter()
            .enumerate()
            .find_map(|(slot, entry)| match entry {
                Some(entry) if entry.host_id == host_id => {
                    Some(BleConnectionSlot::new(slot, entry.host_id))
                }
                _ => None,
            })
    }

    pub fn host_for_slot(&self, slot: usize) -> Option<HostId> {
        self.entry_for_slot(slot).map(|entry| entry.host_id)
    }

    pub fn entry_for_slot(&self, slot: usize) -> Option<BleConnectionEntry> {
        self.entries.get(slot).copied().flatten()
    }

    pub(super) fn contains_peer(&self, peer: BlePeerIdentity) -> bool {
        self.entries
            .iter()
            .flatten()
            .any(|entry| entry.peer_identity.matches_peer(peer))
    }

    pub fn has_free_slot(&self) -> bool {
        self.entries.iter().any(Option::is_none)
    }

    pub fn is_connected(&self, slot: usize) -> bool {
        self.entry_for_slot(slot).is_some()
    }

    pub fn connected_count(&self) -> usize {
        self.entries.iter().flatten().count()
    }
}

impl<const SLOTS: usize> Default for BleConnectionSlots<SLOTS> {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BleConnectionSlot {
    index: usize,
    host_id: HostId,
}

impl BleConnectionSlot {
    const fn new(index: usize, host_id: HostId) -> Self {
        Self { index, host_id }
    }

    pub const fn index(self) -> usize {
        self.index
    }

    pub const fn host_id(self) -> HostId {
        self.host_id
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ble::test_fixtures::{address_peer, peer, stored_host};
    use crate::storage::StoredAddressKind;

    #[test]
    fn connections_fill_free_slots_and_stop_advertising_when_full() {
        let mut slots = BleConnectionSlots::<2>::new();

        let first = slots.connect_first_free(HostId(3), peer(3)).unwrap();
        let second = slots.connect_first_free(HostId(1), peer(1)).unwrap();

        assert_eq!(first.index(), 0);
        assert_eq!(first.host_id(), HostId(3));
        assert_eq!(second.index(), 1);
        assert_eq!(second.host_id(), HostId(1));
        assert_eq!(slots.connected_count(), 2);
        assert!(!slots.has_free_slot());
        assert_eq!(
            slots.connect_first_free(HostId(2), peer(2)),
            Err(BleConnectionSlotError::NoFreeSlot)
        );
    }

    #[test]
    fn disconnected_slot_is_reused_for_next_connection() {
        let mut slots = BleConnectionSlots::<2>::with_entries([
            Some(BleConnectionEntry {
                host_id: HostId(3),
                peer_identity: peer(3),
            }),
            Some(BleConnectionEntry {
                host_id: HostId(1),
                peer_identity: peer(1),
            }),
        ]);

        assert_eq!(
            slots.set_disconnected(0).unwrap(),
            Some(BleConnectionSlot::new(0, HostId(3)))
        );
        assert!(slots.has_free_slot());

        let reconnected = slots.connect_first_free(HostId(2), peer(2)).unwrap();

        assert_eq!(reconnected.index(), 0);
        assert_eq!(reconnected.host_id(), HostId(2));
        assert!(slots.is_connected(0));
        assert!(slots.is_connected(1));
    }

    #[test]
    fn commands_dispatch_only_to_matching_connected_host() {
        let slots = BleConnectionSlots::<2>::with_entries([
            None,
            Some(BleConnectionEntry {
                host_id: HostId(3),
                peer_identity: peer(3),
            }),
        ]);

        assert_eq!(slots.dispatch_slot_for_host(HostId(1)), None);
        assert_eq!(
            slots.dispatch_slot_for_host(HostId(3)),
            Some(BleConnectionSlot::new(1, HostId(3)))
        );
    }

    #[test]
    fn four_host_slots_dispatch_last_connected_host() {
        let mut slots = BleConnectionSlots::<4>::new();

        let slot0 = slots.connect_first_free(HostId(1), peer(1)).unwrap();
        let slot1 = slots.connect_first_free(HostId(2), peer(2)).unwrap();
        let slot2 = slots.connect_first_free(HostId(3), peer(3)).unwrap();
        let slot3 = slots.connect_first_free(HostId(4), peer(4)).unwrap();

        assert_eq!(slot0.index(), 0);
        assert_eq!(slot1.index(), 1);
        assert_eq!(slot2.index(), 2);
        assert_eq!(slot3.index(), 3);
        assert_eq!(slots.connected_count(), 4);
        assert_eq!(
            slots.dispatch_slot_for_host(HostId(4)),
            Some(BleConnectionSlot::new(3, HostId(4)))
        );
        assert!(!slots.has_free_slot());
    }

    #[test]
    fn invalid_slot_is_an_explicit_error_without_mutation() {
        let mut slots = BleConnectionSlots::<2>::with_entries([
            Some(BleConnectionEntry {
                host_id: HostId(2),
                peer_identity: peer(2),
            }),
            None,
        ]);

        assert_eq!(
            slots.set_connected(2, HostId(1), peer(1)),
            Err(BleConnectionSlotError::InvalidSlot)
        );
        assert_eq!(
            slots.set_disconnected(2),
            Err(BleConnectionSlotError::InvalidSlot)
        );
        assert_eq!(
            slots,
            BleConnectionSlots::with_entries([
                Some(BleConnectionEntry {
                    host_id: HostId(2),
                    peer_identity: peer(2),
                }),
                None,
            ])
        );
    }

    #[test]
    fn public_and_random_addresses_with_identical_bytes_do_not_share_a_bond_or_slot() {
        let public = address_peer(2);
        let random = BlePeerIdentity {
            peer_address_kind: StoredAddressKind::Random,
            ..public
        };
        assert!(!random.matches_bond(stored_host(1, public).bond.unwrap()));
        let mut slots = BleConnectionSlots::<2>::new();
        slots.connect_first_free(HostId(1), public).unwrap();
        assert!(slots.connect_first_free(HostId(2), random).is_ok());
    }

    #[test]
    fn duplicate_host_and_peer_are_rejected_without_mutation() {
        let existing = BleConnectionEntry {
            host_id: HostId(1),
            peer_identity: peer(1),
        };
        let mut slots = BleConnectionSlots::<2>::with_entries([Some(existing), None]);

        assert_eq!(
            slots.connect_first_free(HostId(1), peer(2)),
            Err(BleConnectionSlotError::DuplicateHost)
        );
        assert_eq!(
            slots.connect_first_free(HostId(2), peer(1)),
            Err(BleConnectionSlotError::DuplicatePeer)
        );
        assert_eq!(
            slots,
            BleConnectionSlots::with_entries([Some(existing), None])
        );
    }

    #[test]
    fn duplicate_peer_irk_is_rejected_even_when_address_rotates() {
        let irk = [7; 16];
        let mut existing_peer = peer(1);
        existing_peer.peer_irk = Some(irk);
        let mut rotated_peer = peer(2);
        rotated_peer.peer_irk = Some(irk);
        let mut slots = BleConnectionSlots::<2>::with_entries([
            Some(BleConnectionEntry {
                host_id: HostId(1),
                peer_identity: existing_peer,
            }),
            None,
        ]);

        assert_eq!(
            slots.connect_first_free(HostId(2), rotated_peer),
            Err(BleConnectionSlotError::DuplicatePeer)
        );
    }

    #[test]
    fn full_slot_table_preserves_validation_errors_and_allows_explicit_replacement() {
        let mut slots = BleConnectionSlots::<1>::new();
        slots.connect_first_free(HostId(8), peer(8)).unwrap();
        let before = slots.clone();
        for (id, identity, error) in [
            (0, peer(7), BleConnectionSlotError::InvalidHost),
            (8, peer(7), BleConnectionSlotError::DuplicateHost),
            (7, peer(8), BleConnectionSlotError::DuplicatePeer),
            (7, peer(7), BleConnectionSlotError::NoFreeSlot),
        ] {
            assert_eq!(slots.connect_first_free(HostId(id), identity), Err(error));
            assert_eq!(slots, before);
        }
        slots.set_connected(0, HostId(7), peer(8)).unwrap();
        assert_eq!(slots.host_for_slot(0), Some(HostId(7)));
        assert!(slots.dispatch_slot_for_host(HostId(8)).is_none());
    }
}
