use super::connection::BlePeerIdentity;
use crate::ids::HostId;
use crate::storage::{StoredAddressKind, StoredBond, StoredHostProfile, StoredSecurityLevel};

pub(super) fn peer(index: u8) -> BlePeerIdentity {
    BlePeerIdentity {
        peer_address: [index, 2, 3, 4, 5, 6],
        peer_address_kind: StoredAddressKind::Public,
        peer_irk: Some([index; 16]),
    }
}

pub(super) fn address_peer(index: u8) -> BlePeerIdentity {
    BlePeerIdentity {
        peer_address: [index, 2, 3, 4, 5, 6],
        peer_address_kind: StoredAddressKind::Public,
        peer_irk: None,
    }
}

pub(super) fn stored_host(host_id: u8, identity: BlePeerIdentity) -> StoredHostProfile {
    StoredHostProfile {
        host_id: HostId(host_id),
        bonded: true,
        bond: Some(StoredBond {
            peer_address: identity.peer_address,
            peer_address_kind: identity.peer_address_kind,
            peer_irk: identity.peer_irk,
            ltk: [host_id; 16],
            is_bonded: true,
            security_level: StoredSecurityLevel::Encrypted,
        }),
        ..StoredHostProfile::empty()
    }
}
