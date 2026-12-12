use bt_hci::param::{AddrKind, BdAddr};
use hidshift::ble::connection::BlePeerIdentity;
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

pub(super) async fn forget<C: Controller, P: PacketPool>(
    stack: &Stack<'_, C, P>,
    peer: BlePeerIdentity,
) {
    // The runner and application are polled on the same executor task and
    // security-manager bond borrows never span an await.
    loop {
        match stack.remove_bond_information(bond_identity(peer)) {
            Ok(()) | Err(trouble_host::Error::NotFound) => return,
            Err(trouble_host::Error::Busy) => embassy_time::Timer::after_millis(1).await,
            Err(error) => {
                log::error!("firmware: live bond removal failed: {:?}", error);
                return;
            }
        }
    }
}

pub(super) fn from_trouble(bond: BondInformation) -> StoredBond {
    StoredBond {
        peer_address: bond.identity.bd_addr.into_inner(),
        peer_address_kind: stored_address_kind(bond.identity_address_kind),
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
    BondInformation::new(
        bond_identity(BlePeerIdentity::from_bond(bond)),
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

fn bond_identity(peer: BlePeerIdentity) -> Identity {
    Identity {
        bd_addr: BdAddr::new(peer.peer_address),
        irk: peer.peer_irk.map(IdentityResolvingKey::from_le_bytes),
    }
}

pub(super) fn stored_address_kind(kind: AddrKind) -> StoredAddressKind {
    match kind {
        AddrKind::RANDOM | AddrKind::RESOLVABLE_PRIVATE_OR_RANDOM => StoredAddressKind::Random,
        _ => StoredAddressKind::Public,
    }
}
