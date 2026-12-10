use bt_hci::cmd::le::{
    LeAddDeviceToFilterAcceptList, LeAddDeviceToResolvingList, LeClearFilterAcceptList,
    LeClearResolvingList, LeReadFilterAcceptListSize, LeReadResolvingListSize,
    LeSetAddrResolutionEnable, LeSetPrivacyMode,
};
use bt_hci::controller::ControllerCmdSync;
use bt_hci::param::PrivacyMode;
use hidshift::ble::reconnect::{
    BleAdvertisingMode, BleConnectionPolicy, BleListCapacity, BleReconnectPeers,
};
use hidshift::ids::HostId;
use hidshift::storage::{StoredAddressKind, StoredHostProfile};
use trouble_host::prelude::*;

pub(super) trait PrivacyController:
    Controller
    + ControllerCmdSync<LeReadResolvingListSize>
    + ControllerCmdSync<LeSetAddrResolutionEnable>
    + ControllerCmdSync<LeClearResolvingList>
    + ControllerCmdSync<LeAddDeviceToResolvingList>
    + ControllerCmdSync<LeSetPrivacyMode>
{
}

impl<C> PrivacyController for C where
    C: Controller
        + ControllerCmdSync<LeReadResolvingListSize>
        + ControllerCmdSync<LeSetAddrResolutionEnable>
        + ControllerCmdSync<LeClearResolvingList>
        + ControllerCmdSync<LeAddDeviceToResolvingList>
        + ControllerCmdSync<LeSetPrivacyMode>
{
}

pub(super) struct ControllerLists {
    capacity: BleListCapacity,
    applied: Option<BleReconnectPeers>,
}

impl ControllerLists {
    pub(super) async fn read<C: PrivacyController, P: PacketPool>(stack: &Stack<'_, C, P>) -> Self {
        let accept = stack.command(LeReadFilterAcceptListSize::new()).await;
        let resolving = stack.command(LeReadResolvingListSize::new()).await;
        log::info!(
            "firmware: BLE list capacities accept={:?} resolving={:?}",
            accept,
            resolving
        );
        Self {
            capacity: BleListCapacity {
                accept: accept.unwrap_or_default(),
                resolving: resolving.unwrap_or_default(),
            },
            // The runner has just reset the controller. Both lists start empty.
            applied: Some(BleReconnectPeers::default()),
        }
    }

    pub(super) fn bond_changed(&mut self, host: HostId) {
        if self.applied.is_some_and(|peers| peers.contains(host)) {
            self.applied = None;
        }
    }

    pub(super) async fn synchronize<C: PrivacyController, P: PacketPool>(
        &mut self,
        stack: &Stack<'_, C, P>,
        policy: BleConnectionPolicy,
        profiles: &[StoredHostProfile],
    ) -> Result<BleAdvertisingMode, BleHostError<C::Error>> {
        let plan = policy.advertising_plan(profiles, self.capacity, self.applied);
        if plan.over_capacity {
            log::warn!("firmware: BLE reconnect set exceeds controller list capacity");
        }
        if plan.rebuild {
            self.applied = None;
            program_lists(stack, plan.peers, profiles).await?;
            self.applied = Some(plan.peers);
        }
        Ok(plan.mode)
    }
}

async fn program_lists<C: PrivacyController, P: PacketPool>(
    stack: &Stack<'_, C, P>,
    peers: BleReconnectPeers,
    profiles: &[StoredHostProfile],
) -> Result<(), BleHostError<C::Error>> {
    // The peripheral task has awaited advertising disable. It never initiates
    // connections or scans, so both HCI lists can now be modified.
    stack.command(LeSetAddrResolutionEnable::new(false)).await?;
    stack.command(LeClearResolvingList::new()).await?;
    stack.command(LeClearFilterAcceptList::new()).await?;
    let mut has_irk = false;
    for peer in peers.identities(profiles) {
        let kind = match peer.peer_address_kind {
            StoredAddressKind::Public => AddrKind::PUBLIC,
            StoredAddressKind::Random => AddrKind::RANDOM,
        };
        let address = BdAddr::new(peer.peer_address);
        if let Some(irk) = peer.peer_irk {
            // HIDShift advertises its own identity and distributes no local IRK.
            stack
                .command(LeAddDeviceToResolvingList::new(kind, address, irk, [0; 16]))
                .await?;
            // Allow this peer's identity address as well as its resolved RPA.
            stack
                .command(LeSetPrivacyMode::new(kind, address, PrivacyMode::Device))
                .await?;
            has_irk = true;
        }
        stack
            .command(LeAddDeviceToFilterAcceptList::new(kind, address))
            .await?;
    }
    if has_irk {
        stack.command(LeSetAddrResolutionEnable::new(true)).await?;
    }
    Ok(())
}
