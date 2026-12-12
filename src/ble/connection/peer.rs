//! Peer matching for live connections and stored bonds.

use aes::Aes128;
use aes::cipher::{Block, BlockEncrypt, KeyInit};

use crate::ids::HostId;
use crate::storage::{StorageState, StoredAddressKind, StoredBond, StoredHostProfile};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BlePeerIdentity {
    pub peer_address: [u8; 6],
    pub peer_address_kind: StoredAddressKind,
    pub peer_irk: Option<[u8; 16]>,
}

impl BlePeerIdentity {
    pub fn from_bond(bond: StoredBond) -> Self {
        Self {
            peer_address: bond.peer_address,
            peer_address_kind: bond.peer_address_kind,
            peer_irk: bond.peer_irk.filter(|irk| *irk != [0; 16]),
        }
    }

    pub fn matches_bond(self, bond: StoredBond) -> bool {
        self.matches_peer(Self::from_bond(bond))
    }

    pub fn matches_peer(self, other: Self) -> bool {
        match (self.peer_irk, other.peer_irk) {
            (Some(irk), Some(other_irk)) if irk != [0; 16] && other_irk != [0; 16] => {
                irk == other_irk
            }
            _ => {
                (self.peer_address_kind == other.peer_address_kind
                    && self.peer_address == other.peer_address)
                    || other
                        .peer_irk
                        .is_some_and(|irk| self.matches_private_address(irk))
                    || self
                        .peer_irk
                        .is_some_and(|irk| other.matches_private_address(irk))
            }
        }
    }

    fn matches_private_address(self, mut irk: [u8; 16]) -> bool {
        let [hash0, hash1, hash2, rand0, rand1, rand2] = self.peer_address;
        if self.peer_address_kind != StoredAddressKind::Random
            || rand2 & 0xc0 != 0x40
            || irk == [0; 16]
        {
            return false;
        }
        // SMP keys and HCI addresses arrive least-significant octet first.
        // Bluetooth ah encrypts the padded prand and takes the low 24 bits.
        irk.reverse();
        let mut block = Block::<Aes128>::default();
        block[13..].copy_from_slice(&[rand2, rand1, rand0]);
        Aes128::new(&irk.into()).encrypt_block(&mut block);
        block[13..] == [hash2, hash1, hash0]
    }
}

pub fn resolve_host_id(
    storage: Option<&StorageState>,
    peer_identity: BlePeerIdentity,
    pairing_host: Option<HostId>,
) -> Option<HostId> {
    resolve_bonded_host(storage, peer_identity)
        .map(|host| host.host_id)
        .or(pairing_host)
}

pub fn resolve_bonded_host(
    storage: Option<&StorageState>,
    peer: BlePeerIdentity,
) -> Option<&StoredHostProfile> {
    resolve_bonded_peer(storage?.hosts().iter(), peer)
}

pub fn resolve_bonded_peer<'a>(
    mut hosts: impl Iterator<Item = &'a StoredHostProfile>,
    peer: BlePeerIdentity,
) -> Option<&'a StoredHostProfile> {
    hosts.find(|host| host.bond.is_some_and(|bond| peer.matches_bond(bond)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ble::connection::BleConnectionSlots;
    use crate::ble::reconnect::{BlePeerAdmission, BleReconnectPolicy};
    use crate::ble::test_fixtures::{address_peer, peer, stored_host};

    #[test]
    fn restored_host_identity_does_not_depend_on_connection_order() {
        let mut storage = StorageState::new(1);
        storage.push_host(stored_host(1, peer(1))).unwrap();
        storage.push_host(stored_host(2, peer(2))).unwrap();
        storage.push_host(stored_host(3, peer(3))).unwrap();

        assert_eq!(
            resolve_host_id(Some(&storage), peer(3), None),
            Some(HostId(3))
        );
        assert_eq!(
            resolve_host_id(Some(&storage), peer(1), None),
            Some(HostId(1))
        );
    }

    #[test]
    fn rotating_private_addresses_reconnect_to_the_same_stored_host() {
        // Bluetooth Core sample IRK and RPA, followed by a second RPA for the same IRK.
        let identity = BlePeerIdentity {
            peer_address: [1, 2, 3, 4, 5, 6],
            peer_address_kind: StoredAddressKind::Public,
            peer_irk: Some(0xec0234a357c8ad05341010a60a397d9bu128.to_le_bytes()),
        };
        let mut storage = StorageState::new(3);
        storage.push_host(stored_host(1, peer(1))).unwrap();
        storage.push_host(stored_host(3, identity)).unwrap();
        let slots = BleConnectionSlots::<4>::new();
        let mut reconnect = BleReconnectPolicy::<4>::from_storage(Some(&storage));

        for peer_address in [
            [0xaa, 0xfb, 0x0d, 0x94, 0x81, 0x70],
            [0x4a, 0xfd, 0x98, 0x10, 0x32, 0x41],
        ] {
            let peer = BlePeerIdentity {
                peer_address,
                peer_address_kind: StoredAddressKind::Random,
                peer_irk: None,
            };
            assert_eq!(resolve_host_id(Some(&storage), peer, None), Some(HostId(3)));
            assert_eq!(
                resolve_host_id(Some(&storage), peer, Some(HostId(2))),
                Some(HostId(3))
            );

            reconnect.set_paused(HostId(3), true);
            assert_eq!(
                reconnect
                    .evaluate(storage.hosts(), &slots, Some(HostId(2)))
                    .admit(storage.hosts(), peer),
                BlePeerAdmission::RejectBonded(&storage.hosts()[1])
            );
            reconnect.set_paused(HostId(3), false);
            assert_eq!(
                reconnect
                    .evaluate(storage.hosts(), &slots, None)
                    .admit(storage.hosts(), peer),
                BlePeerAdmission::Reconnect(&storage.hosts()[1])
            );

            let mut unknown = peer;
            unknown.peer_address[0] ^= 1;
            assert_eq!(resolve_host_id(Some(&storage), unknown, None), None);

            let public = BlePeerIdentity {
                peer_address_kind: StoredAddressKind::Public,
                ..peer
            };
            assert_eq!(resolve_host_id(Some(&storage), public, None), None);
        }
    }

    #[test]
    fn pairing_host_is_used_for_unknown_peer() {
        let mut storage = StorageState::new(1);
        storage.push_host(stored_host(1, peer(1))).unwrap();

        assert_eq!(
            resolve_host_id(Some(&storage), peer(9), Some(HostId(4))),
            Some(HostId(4))
        );
    }

    #[test]
    fn unknown_peer_outside_pairing_does_not_fallback_to_host1() {
        let mut storage = StorageState::new(1);
        storage.push_host(stored_host(1, peer(1))).unwrap();
        storage.push_host(stored_host(3, peer(3))).unwrap();

        assert_eq!(resolve_host_id(Some(&storage), peer(9), None), None);
    }

    #[test]
    fn unknown_peer_inside_pairing_uses_pairing_target_host() {
        let mut storage = StorageState::new(1);
        storage.push_host(stored_host(1, peer(1))).unwrap();

        assert_eq!(
            resolve_host_id(Some(&storage), peer(9), Some(HostId(2))),
            Some(HostId(2))
        );
    }

    #[test]
    fn conflicting_irks_do_not_match_even_at_the_same_address() {
        let first = peer(2);
        let second = BlePeerIdentity {
            peer_irk: Some([3; 16]),
            ..first
        };
        assert!(!second.matches_bond(stored_host(1, first).bond.unwrap()));
        assert!(!first.matches_peer(second));
    }

    #[test]
    fn a_new_live_bond_matches_its_rotated_address_before_restart() {
        let address = BlePeerIdentity {
            peer_address: [0xaa, 0xfb, 0x0d, 0x94, 0x81, 0x70],
            peer_address_kind: StoredAddressKind::Random,
            peer_irk: None,
        };
        let bond = BlePeerIdentity {
            peer_irk: Some([
                0x9b, 0x7d, 0x39, 0x0a, 0xa6, 0x10, 0x10, 0x34, 0x05, 0xad, 0xc8, 0x57, 0xa3, 0x34,
                0x02, 0xec,
            ]),
            ..address_peer(2)
        };
        let mut live = [StoredHostProfile::empty(); 2];
        assert!(resolve_bonded_peer(live.iter(), address).is_none());
        live[1] = stored_host(2, bond);
        assert_eq!(resolve_bonded_peer(live.iter(), address), Some(&live[1]));
        assert!(bond.matches_peer(address));
    }
}
