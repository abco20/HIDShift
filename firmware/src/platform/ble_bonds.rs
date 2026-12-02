use bt_hci::param::{AddrKind, BdAddr};
use hidshift::storage::{StorageState, StoredAddressKind, StoredBond, StoredSecurityLevel};
use trouble_host::prelude::{
    BondInformation, Controller, Identity, IdentityResolvingKey, LongTermKey, PacketPool,
    SecurityLevel, Stack,
};

pub(super) fn restore<C, P>(stack: &Stack<'_, C, P>, storage: &StorageState)
where
    C: Controller,
    P: PacketPool,
{
    let mut restored = 0usize;
    for host in storage.hosts().iter() {
        let Some(bond) = host.bond else {
            continue;
        };
        log::debug!(
            "firmware: restoring bond host={} has_irk={} level={:?}",
            host.host_id.0,
            bond.peer_irk.is_some(),
            bond.security_level
        );
        if let Err(err) = stack.add_bond_information(to_trouble(bond)) {
            log::error!(
                "firmware: failed to restore bond for host={} err={:?}",
                host.host_id.0,
                err
            );
        } else {
            restored += 1;
        }
    }
    log::info!(
        "firmware: restored {} bond(s); stack now has {} bond(s)",
        restored,
        stack.get_bond_information().len()
    );
}

pub(super) fn from_trouble(bond: BondInformation) -> StoredBond {
    StoredBond {
        peer_address: bond.identity.bd_addr.into_inner(),
        peer_address_kind: if bond.identity_address_kind == AddrKind::RANDOM {
            StoredAddressKind::Random
        } else {
            StoredAddressKind::Public
        },
        peer_irk: bond.identity.irk.map(|irk| irk.to_le_bytes()),
        ltk: bond.ltk.to_le_bytes(),
        is_bonded: bond.is_bonded,
        security_level: match bond.security_level {
            SecurityLevel::NoEncryption => StoredSecurityLevel::NoEncryption,
            SecurityLevel::Encrypted => StoredSecurityLevel::Encrypted,
            SecurityLevel::EncryptedAuthenticated => StoredSecurityLevel::EncryptedAuthenticated,
        },
    }
}

fn to_trouble(bond: StoredBond) -> BondInformation {
    let identity = Identity {
        bd_addr: BdAddr::new(bond.peer_address),
        irk: bond.peer_irk.map(IdentityResolvingKey::from_le_bytes),
    };
    BondInformation::new(
        identity,
        match bond.peer_address_kind {
            StoredAddressKind::Public => AddrKind::PUBLIC,
            StoredAddressKind::Random => AddrKind::RANDOM,
        },
        LongTermKey::from_le_bytes(bond.ltk),
        match bond.security_level {
            StoredSecurityLevel::NoEncryption => SecurityLevel::NoEncryption,
            StoredSecurityLevel::Encrypted => SecurityLevel::Encrypted,
            StoredSecurityLevel::EncryptedAuthenticated => SecurityLevel::EncryptedAuthenticated,
        },
        bond.is_bonded,
    )
}
