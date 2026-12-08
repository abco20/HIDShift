use aes::Aes128;
use aes::cipher::{Block, BlockEncrypt, KeyInit};

use crate::NotifyReason;
use crate::ids::HostId;
use crate::storage::{StorageState, StoredAddressKind, StoredBond, StoredHostProfile};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BleInputGate<const HOSTS: usize> {
    blocked: [bool; HOSTS],
}

impl<const HOSTS: usize> BleInputGate<HOSTS> {
    pub const fn new() -> Self {
        Self {
            blocked: [false; HOSTS],
        }
    }

    pub fn block(&mut self, host_id: HostId) {
        if let Some(index) = host_index::<HOSTS>(host_id) {
            self.blocked[index] = true;
        }
    }

    pub fn activate(&mut self, host_id: HostId) {
        if let Some(index) = host_index::<HOSTS>(host_id) {
            self.blocked[index] = false;
        }
    }

    pub fn should_drop_input(&self, host_id: HostId) -> bool {
        host_index::<HOSTS>(host_id)
            .and_then(|index| self.blocked.get(index))
            .copied()
            .unwrap_or(true)
    }

    pub fn should_drop_notification(&self, host_id: HostId, reason: NotifyReason) -> bool {
        !matches!(
            reason,
            NotifyReason::TargetSwitchRelease | NotifyReason::SafetyRelease
        ) && self.should_drop_input(host_id)
    }
}

impl<const HOSTS: usize> Default for BleInputGate<HOSTS> {
    fn default() -> Self {
        Self::new()
    }
}

/// Consecutive HID notification failures tolerated before rebuilding a BLE
/// connection. A successful notification proves forward progress and resets
/// the streak.
pub const BLE_NOTIFY_FAILURE_DISCONNECT_THRESHOLD: u8 = 3;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BleNotifyFailureAction {
    KeepConnection,
    Disconnect,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BleNotifyHealth {
    consecutive_failures: u8,
}

impl BleNotifyHealth {
    pub const fn new() -> Self {
        Self {
            consecutive_failures: 0,
        }
    }

    pub const fn consecutive_failures(self) -> u8 {
        self.consecutive_failures
    }

    pub fn record_success(&mut self) {
        self.consecutive_failures = 0;
    }

    pub fn record_failure(&mut self) -> BleNotifyFailureAction {
        self.record_report_failure(NotifyReason::Input)
    }

    pub fn record_report_failure(&mut self, reason: NotifyReason) -> BleNotifyFailureAction {
        self.consecutive_failures = self
            .consecutive_failures
            .saturating_add(1)
            .min(BLE_NOTIFY_FAILURE_DISCONNECT_THRESHOLD);
        // An ordered press or release may be the last report of its kind.
        // Progress on another characteristic cannot repair a dropped edge.
        if reason != NotifyReason::Input
            || self.consecutive_failures == BLE_NOTIFY_FAILURE_DISCONNECT_THRESHOLD
        {
            BleNotifyFailureAction::Disconnect
        } else {
            BleNotifyFailureAction::KeepConnection
        }
    }
}

impl Default for BleNotifyHealth {
    fn default() -> Self {
        Self::new()
    }
}

/// An address-only controller accept list can cover every bond only when
/// there is at least one bond and none of the peers can reconnect with an RPA.
pub fn bonded_peers_fit_accept_list(bonds: impl IntoIterator<Item = StoredBond>) -> bool {
    let mut bonds = bonds.into_iter().peekable();
    bonds.peek().is_some() && bonds.all(|bond| bond.peer_irk.is_none())
}

pub const fn restrict_advertising_to_bonded_peers(
    accept_list_ready: bool,
    bonded_peer_count: usize,
    pairing_open: bool,
) -> bool {
    accept_list_ready && bonded_peer_count != 0 && !pairing_open
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ReconnectMode {
    Automatic,
    Paused,
    Resumed,
}

/// Session policy for retained bonds, independent of the selected input route.
pub struct BleReconnectPolicy<const HOSTS: usize> {
    modes: [ReconnectMode; HOSTS],
    auto_reconnect: bool,
}

impl<const HOSTS: usize> BleReconnectPolicy<HOSTS> {
    pub fn from_storage(storage: Option<&StorageState>) -> Self {
        let mut policy = Self {
            modes: [ReconnectMode::Automatic; HOSTS],
            auto_reconnect: storage.is_none_or(|state| state.global_settings.auto_reconnect),
        };
        if let Some(storage) = storage {
            for host in storage.hosts().iter().filter(|host| host.reconnect_paused) {
                policy.set_paused(host.host_id, true);
            }
        }
        policy
    }

    pub fn set_paused(&mut self, host_id: HostId, paused: bool) {
        if let Some(index) = host_index::<HOSTS>(host_id) {
            self.modes[index] = if paused {
                ReconnectMode::Paused
            } else {
                ReconnectMode::Resumed
            };
        }
    }

    pub fn reset_host(&mut self, host_id: HostId) {
        if let Some(index) = host_index::<HOSTS>(host_id) {
            self.modes[index] = ReconnectMode::Automatic;
        }
    }

    fn allows_reconnect(&self, host_id: HostId, pairing: bool) -> bool {
        match host_index::<HOSTS>(host_id).map(|index| self.modes[index]) {
            Some(ReconnectMode::Automatic) => self.auto_reconnect || pairing,
            Some(ReconnectMode::Resumed) => true,
            Some(ReconnectMode::Paused) | None => false,
        }
    }

    /// Resolve the peer against all bonds, including paused ones, before
    /// considering an open pairing slot for an unknown peer.
    pub fn admit_bonded_peer<'a>(
        &self,
        profiles: &'a [StoredHostProfile],
        peer: BlePeerIdentity,
        pairing_host: Option<HostId>,
    ) -> Result<Option<&'a StoredHostProfile>, HostId> {
        let host = resolve_bonded_peer(profiles.iter(), peer);
        if let Some(host) = host
            && !self.allows_reconnect(host.host_id, pairing_host == Some(host.host_id))
        {
            return Err(host.host_id);
        }
        Ok(host)
    }

    pub fn should_advertise<const SLOTS: usize>(
        &self,
        profiles: &[StoredHostProfile],
        slots: &BleConnectionSlots<SLOTS>,
        pairing_open: bool,
    ) -> bool {
        slots.should_advertise()
            && (pairing_open
                || profiles.iter().any(|host| {
                    host.bond.is_some()
                        && self.allows_reconnect(host.host_id, false)
                        && slots.dispatch_slot_for_host(host.host_id).is_none()
                }))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BleConnectionTiming {
    pub interval_min_us: u32,
    pub interval_max_us: u32,
    pub peripheral_latency: u16,
    pub supervision_timeout_ms: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BleConnectionParameters {
    pub interval_us: u32,
    pub peripheral_latency: u16,
    pub supervision_timeout_ms: u32,
}

/// Defers latency tuning until the security outcome has been delivered.
///
/// Pairing completion carries the bond material needed for reconnects. BLE
/// controller events use a small fixed queue, so an awaited parameter update
/// must never run ahead of that event.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BleConnectionTimingGate {
    requested: bool,
}

impl BleConnectionTimingGate {
    pub const fn new() -> Self {
        Self { requested: false }
    }

    pub fn on_security_established(&mut self, pairing_candidate: bool, bond_ready: bool) -> bool {
        if self.requested || (pairing_candidate && !bond_ready) {
            false
        } else {
            self.requested = true;
            true
        }
    }
}

impl Default for BleConnectionTimingGate {
    fn default() -> Self {
        Self::new()
    }
}

pub const fn low_latency_ble_connection_timing() -> BleConnectionTiming {
    BleConnectionTiming {
        // Peripheral latency permits skipping idle events only. As soon as an
        // input notification is pending, the peripheral can use the next
        // 7.5-ms connection event without a parameter change on target switch.
        interval_min_us: 7_500,
        interval_max_us: 7_500,
        peripheral_latency: 19,
        supervision_timeout_ms: 4_000,
    }
}

/// Returns whether an established link needs a connection-parameter update.
///
/// The policy values are upper bounds, not exact values. A central that
/// already selected the desired interval with a lower peripheral latency or a
/// shorter but protocol-safe supervision timeout has a more responsive link;
/// renegotiating it only adds control traffic and can disturb the active HID
/// connection.
pub const fn connection_timing_update_required(
    current: BleConnectionParameters,
    desired: BleConnectionTiming,
) -> bool {
    let timeout_us = current.supervision_timeout_ms as u64 * 1_000;
    let minimum_timeout_us =
        2 * (current.peripheral_latency as u64 + 1) * current.interval_us as u64;
    current.interval_us < desired.interval_min_us
        || current.interval_us > desired.interval_max_us
        || current.peripheral_latency > desired.peripheral_latency
        || timeout_us <= minimum_timeout_us
}

fn host_index<const HOSTS: usize>(host_id: HostId) -> Option<usize> {
    let index = host_id.validated().ok()?.get().checked_sub(1)? as usize;
    (index < HOSTS).then_some(index)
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
pub struct BlePeerIdentity {
    pub peer_address: [u8; 6],
    pub peer_address_kind: StoredAddressKind,
    pub peer_irk: Option<[u8; 16]>,
}

impl BlePeerIdentity {
    pub fn matches_bond(self, bond: StoredBond) -> bool {
        self.matches_peer(Self {
            peer_address: bond.peer_address,
            peer_address_kind: bond.peer_address_kind,
            peer_irk: bond.peer_irk,
        })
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

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BleBondRevocations<const HOSTS: usize> {
    bonds: [Option<StoredBond>; HOSTS],
}

impl<const HOSTS: usize> BleBondRevocations<HOSTS> {
    pub const fn new() -> Self {
        Self {
            bonds: [None; HOSTS],
        }
    }

    /// Blocks a removed bond until the live BLE stack is rebuilt from the
    /// updated storage snapshot. Mutating trouble-host's bond table while its
    /// runner is active can overlap an internal `RefCell` borrow and panic.
    pub fn revoke(&mut self, host_id: HostId, bond: Option<StoredBond>) {
        if let Some(index) = host_index::<HOSTS>(host_id) {
            self.bonds[index] = bond;
        }
    }

    pub fn blocks(&self, peer: BlePeerIdentity) -> bool {
        self.bonds
            .iter()
            .flatten()
            .any(|bond| peer.matches_bond(*bond))
    }

    pub fn contains_host(&self, host_id: HostId) -> bool {
        host_index::<HOSTS>(host_id)
            .and_then(|index| self.bonds.get(index))
            .is_some_and(Option::is_some)
    }

    pub fn clear_host(&mut self, host_id: HostId) {
        if let Some(index) = host_index::<HOSTS>(host_id) {
            self.bonds[index] = None;
        }
    }
}

impl<const HOSTS: usize> Default for BleBondRevocations<HOSTS> {
    fn default() -> Self {
        Self::new()
    }
}

pub const BLE_PAIRING_BACKOFF_STEPS_MS: [u64; 4] = [2_000, 5_000, 15_000, 30_000];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BlePairingBackoffEntry {
    peer: BlePeerIdentity,
    failure_count: u8,
    blocked_until_ms: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BlePairingBackoff<const CAPACITY: usize> {
    entries: [Option<BlePairingBackoffEntry>; CAPACITY],
}

impl<const CAPACITY: usize> BlePairingBackoff<CAPACITY> {
    pub const fn new() -> Self {
        Self {
            entries: [None; CAPACITY],
        }
    }

    pub fn blocked_remaining_ms(&self, peer: BlePeerIdentity, now_ms: u64) -> Option<u64> {
        self.entries.iter().flatten().find_map(|entry| {
            (entry.peer.matches_peer(peer) && entry.blocked_until_ms > now_ms)
                .then(|| entry.blocked_until_ms - now_ms)
        })
    }

    pub fn record_failure(&mut self, peer: BlePeerIdentity, now_ms: u64) -> u64 {
        if let Some(entry) = self
            .entries
            .iter_mut()
            .flatten()
            .find(|entry| entry.peer.matches_peer(peer))
        {
            entry.failure_count = entry.failure_count.saturating_add(1);
            let backoff_ms = backoff_for_failure_count(entry.failure_count);
            entry.blocked_until_ms = now_ms.saturating_add(backoff_ms);
            return backoff_ms;
        }

        let replacement = self
            .entries
            .iter()
            .position(|entry| entry.is_none())
            .or_else(|| {
                self.entries
                    .iter()
                    .position(|entry| entry.is_some_and(|entry| entry.blocked_until_ms <= now_ms))
            })
            .or_else(|| {
                self.entries
                    .iter()
                    .enumerate()
                    .min_by_key(|(_, entry)| {
                        entry
                            .map(|entry| entry.blocked_until_ms)
                            .unwrap_or(u64::MAX)
                    })
                    .map(|(index, _)| index)
            });

        let Some(index) = replacement else {
            return 0;
        };
        let backoff_ms = BLE_PAIRING_BACKOFF_STEPS_MS[0];
        self.entries[index] = Some(BlePairingBackoffEntry {
            peer,
            failure_count: 1,
            blocked_until_ms: now_ms.saturating_add(backoff_ms),
        });
        backoff_ms
    }

    pub fn clear_peer(&mut self, peer: BlePeerIdentity) {
        for entry in &mut self.entries {
            if entry.is_some_and(|entry| entry.peer.matches_peer(peer)) {
                *entry = None;
            }
        }
    }

    pub fn clear(&mut self) {
        self.entries.fill(None);
    }
}

impl<const CAPACITY: usize> Default for BlePairingBackoff<CAPACITY> {
    fn default() -> Self {
        Self::new()
    }
}

const fn backoff_for_failure_count(failure_count: u8) -> u64 {
    let mut index = failure_count.saturating_sub(1) as usize;
    if index >= BLE_PAIRING_BACKOFF_STEPS_MS.len() {
        index = BLE_PAIRING_BACKOFF_STEPS_MS.len() - 1;
    }
    BLE_PAIRING_BACKOFF_STEPS_MS[index]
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

    pub const fn with_entries(entries: [Option<BleConnectionEntry>; SLOTS]) -> Self {
        Self { entries }
    }

    pub fn connect_first_free(
        &mut self,
        host_id: HostId,
        peer_identity: BlePeerIdentity,
    ) -> Result<BleConnectionSlot, BleConnectionSlotError> {
        host_id
            .validated()
            .map_err(|_| BleConnectionSlotError::InvalidHost)?;
        self.ensure_unique(host_id, peer_identity, None)?;
        for slot in 0..SLOTS {
            if self.entries[slot].is_none() {
                self.entries[slot] = Some(BleConnectionEntry {
                    host_id,
                    peer_identity,
                });
                return Ok(BleConnectionSlot::new(slot, host_id));
            }
        }
        Err(BleConnectionSlotError::NoFreeSlot)
    }

    pub fn set_connected(
        &mut self,
        slot: usize,
        host_id: HostId,
        peer_identity: BlePeerIdentity,
    ) -> Result<BleConnectionSlot, BleConnectionSlotError> {
        self.slot(slot)?;
        host_id
            .validated()
            .map_err(|_| BleConnectionSlotError::InvalidHost)?;
        self.ensure_unique(host_id, peer_identity, Some(slot))?;
        self.entries[slot] = Some(BleConnectionEntry {
            host_id,
            peer_identity,
        });
        Ok(BleConnectionSlot::new(slot, host_id))
    }

    fn ensure_unique(
        &self,
        host_id: HostId,
        peer_identity: BlePeerIdentity,
        replacing_slot: Option<usize>,
    ) -> Result<(), BleConnectionSlotError> {
        for (slot, entry) in self.entries.iter().enumerate() {
            if replacing_slot == Some(slot) {
                continue;
            }
            let Some(entry) = entry else {
                continue;
            };
            if entry.host_id == host_id {
                return Err(BleConnectionSlotError::DuplicateHost);
            }
            if entry.peer_identity.matches_peer(peer_identity) {
                return Err(BleConnectionSlotError::DuplicatePeer);
            }
        }
        Ok(())
    }

    pub fn set_disconnected(
        &mut self,
        slot: usize,
    ) -> Result<Option<BleConnectionSlot>, BleConnectionSlotError> {
        self.slot(slot)?;
        let entry = self.entries[slot].take();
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
        self.entries
            .get(slot)
            .and_then(|entry| entry.as_ref().map(|entry| entry.host_id))
    }

    pub fn entry_for_slot(&self, slot: usize) -> Option<BleConnectionEntry> {
        self.entries.get(slot).copied().flatten()
    }

    pub fn should_advertise(&self) -> bool {
        self.entries.iter().any(Option::is_none)
    }

    pub fn is_connected(&self, slot: usize) -> bool {
        self.entries.get(slot).map(Option::is_some).unwrap_or(false)
    }

    pub fn connected_count(&self) -> usize {
        self.entries.iter().flatten().count()
    }

    fn slot(&self, slot: usize) -> Result<(), BleConnectionSlotError> {
        if slot < SLOTS {
            Ok(())
        } else {
            Err(BleConnectionSlotError::InvalidSlot)
        }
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

    #[test]
    fn address_only_filter_requires_a_bond_and_must_cover_every_peer() {
        let public = stored_host(1, address_peer(1)).bond.unwrap();
        let private = stored_host(2, peer(2)).bond.unwrap();
        assert!(!bonded_peers_fit_accept_list([]));
        assert!(bonded_peers_fit_accept_list([public]));
        assert!(!bonded_peers_fit_accept_list([private]));
        let mixed_list_eligible = bonded_peers_fit_accept_list([public, private]);
        assert!(!restrict_advertising_to_bonded_peers(
            mixed_list_eligible,
            2,
            false
        ));
        assert!(restrict_advertising_to_bonded_peers(true, 1, false));
        assert!(!restrict_advertising_to_bonded_peers(true, 1, true));
        assert!(!restrict_advertising_to_bonded_peers(true, 0, false));
    }

    #[test]
    fn low_latency_policy_skips_only_idle_connection_events() {
        let timing = low_latency_ble_connection_timing();

        assert_eq!(timing.interval_min_us, 7_500);
        assert_eq!(timing.interval_max_us, 7_500);
        assert_eq!(timing.peripheral_latency, 19);
        assert!(
            timing.supervision_timeout_ms * 1_000
                > 2 * u32::from(timing.peripheral_latency + 1) * timing.interval_max_us
        );
    }

    #[test]
    fn lower_latency_current_link_does_not_need_a_parameter_update() {
        let desired = low_latency_ble_connection_timing();
        let current = BleConnectionParameters {
            interval_us: 7_500,
            peripheral_latency: 0,
            supervision_timeout_ms: 2_000,
        };

        assert!(!connection_timing_update_required(current, desired));
        assert!(connection_timing_update_required(
            BleConnectionParameters {
                interval_us: 15_000,
                ..current
            },
            desired
        ));
        assert!(connection_timing_update_required(
            BleConnectionParameters {
                peripheral_latency: 20,
                ..current
            },
            desired
        ));
    }

    #[test]
    fn new_pairing_defers_connection_timing_until_pairing_completes() {
        let mut gate = BleConnectionTimingGate::new();

        assert!(!gate.on_security_established(true, false));
        assert!(gate.on_security_established(true, true));
        assert!(!gate.on_security_established(true, true));
    }

    #[test]
    fn restored_connection_requests_timing_when_encryption_is_observed() {
        let mut gate = BleConnectionTimingGate::new();

        assert!(gate.on_security_established(false, false));
        assert!(!gate.on_security_established(false, false));
    }

    use crate::storage::{FixedName, StoredHostProfile, StoredSecurityLevel};

    fn peer(index: u8) -> BlePeerIdentity {
        BlePeerIdentity {
            peer_address: [index, 2, 3, 4, 5, 6],
            peer_address_kind: StoredAddressKind::Public,
            peer_irk: Some([index; 16]),
        }
    }

    fn address_peer(index: u8) -> BlePeerIdentity {
        BlePeerIdentity {
            peer_address: [index, 2, 3, 4, 5, 6],
            peer_address_kind: StoredAddressKind::Public,
            peer_irk: None,
        }
    }

    fn stored_host(host_id: u8, identity: BlePeerIdentity) -> StoredHostProfile {
        StoredHostProfile {
            host_id: HostId(host_id),
            bonded: true,
            reconnect_paused: false,
            keyboard_cccd_enabled: false,
            mouse_cccd_enabled: false,
            consumer_cccd_enabled: false,
            keyboard_output_cccd_enabled: false,
            name: FixedName::empty(),
            bond: Some(StoredBond {
                peer_address: identity.peer_address,
                peer_address_kind: identity.peer_address_kind,
                peer_irk: identity.peer_irk,
                ltk: [host_id; 16],
                is_bonded: true,
                security_level: StoredSecurityLevel::Encrypted,
            }),
            mapping: crate::key_mapping::DestinationMappingSettings::DEFAULT,
        }
    }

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
        assert!(!slots.should_advertise());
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
        assert!(slots.should_advertise());

        let reconnected = slots.connect_first_free(HostId(2), peer(2)).unwrap();

        assert_eq!(reconnected.index(), 0);
        assert_eq!(reconnected.host_id(), HostId(2));
        assert!(slots.is_connected(0));
        assert!(slots.is_connected(1));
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
        let advertise = |policy: &BleReconnectPolicy<4>, slots: &BleConnectionSlots<2>, pairing| {
            policy.should_advertise(storage.hosts(), slots, pairing)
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
        assert!(!policy.should_advertise(storage.hosts(), &slots, false));
        policy.set_paused(host, false);
        assert!(policy.should_advertise(storage.hosts(), &slots, false));
        let slot = slots.connect_first_free(host, peer(1)).unwrap();
        assert!(!policy.should_advertise(storage.hosts(), &slots, false));
        slots.set_disconnected(slot.index()).unwrap();
        assert!(policy.should_advertise(storage.hosts(), &slots, false));
        policy.reset_host(host);
        assert!(!policy.should_advertise(storage.hosts(), &slots, false));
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
        assert!(!slots.should_advertise());
    }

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
        let mut revocations = BleBondRevocations::<4>::new();
        revocations.revoke(HostId(3), storage.hosts()[1].bond);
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
            assert!(revocations.blocks(peer));

            reconnect.set_paused(HostId(3), true);
            assert_eq!(
                reconnect.admit_bonded_peer(storage.hosts(), peer, Some(HostId(2))),
                Err(HostId(3))
            );
            reconnect.set_paused(HostId(3), false);
            assert_eq!(
                reconnect.admit_bonded_peer(storage.hosts(), peer, None),
                Ok(Some(&storage.hosts()[1]))
            );

            let mut unknown = peer;
            unknown.peer_address[0] ^= 1;
            assert_eq!(resolve_host_id(Some(&storage), unknown, None), None);
            assert!(!revocations.blocks(unknown));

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
    fn revoked_bond_blocks_reconnect_until_the_stack_is_rebuilt() {
        let identity = peer(2);
        let bond = stored_host(2, identity).bond.unwrap();
        let mut revocations = BleBondRevocations::<4>::new();

        assert!(!revocations.blocks(identity));

        revocations.revoke(HostId(2), Some(bond));

        assert!(revocations.blocks(identity));
        assert!(revocations.contains_host(HostId(2)));
    }

    #[test]
    fn revoked_bond_matches_a_rotated_private_address_by_irk() {
        let identity = peer(2);
        let bond = stored_host(2, identity).bond.unwrap();
        let mut revocations = BleBondRevocations::<4>::new();
        revocations.revoke(HostId(2), Some(bond));
        let rotated = BlePeerIdentity {
            peer_address: [9, 8, 7, 6, 5, 4],
            peer_address_kind: StoredAddressKind::Random,
            peer_irk: identity.peer_irk,
        };

        assert!(revocations.blocks(rotated));
    }

    #[test]
    fn successful_repair_clears_the_runtime_revocation() {
        let identity = peer(2);
        let bond = stored_host(2, identity).bond.unwrap();
        let mut revocations = BleBondRevocations::<4>::new();
        revocations.revoke(HostId(2), Some(bond));

        revocations.clear_host(HostId(2));

        assert!(!revocations.blocks(identity));
        assert!(!revocations.contains_host(HostId(2)));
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
    fn target_release_blocks_stale_input_until_explicit_reactivation() {
        let mut gate = BleInputGate::<4>::new();
        gate.block(HostId(1));
        gate.activate(HostId(2));

        assert!(gate.should_drop_input(HostId(1)));
        assert!(!gate.should_drop_input(HostId(2)));

        gate.activate(HostId(1));
        assert!(!gate.should_drop_input(HostId(1)));
        assert!(gate.should_drop_input(HostId(0)));
    }

    #[test]
    fn route_release_blocks_old_edges_without_blocking_the_release_itself() {
        let old = HostId(1);
        let new = HostId(2);
        let mut gate = BleInputGate::<2>::new();
        gate.block(old);
        for reason in [
            NotifyReason::Input,
            NotifyReason::InputEdge,
            NotifyReason::InputRelease,
            NotifyReason::UsbDeviceRemovedRelease,
        ] {
            assert!(gate.should_drop_notification(old, reason));
            assert!(!gate.should_drop_notification(new, reason));
        }
        assert!(!gate.should_drop_notification(old, NotifyReason::TargetSwitchRelease));
        assert!(!gate.should_drop_notification(old, NotifyReason::SafetyRelease));
        gate.activate(old);
        assert!(!gate.should_drop_notification(old, NotifyReason::InputEdge));
    }

    #[test]
    fn a_single_failed_ordered_report_disconnects_before_other_reports_can_mask_it() {
        for reason in [
            NotifyReason::InputEdge,
            NotifyReason::InputRelease,
            NotifyReason::TargetSwitchRelease,
            NotifyReason::UsbDeviceRemovedRelease,
            NotifyReason::SafetyRelease,
        ] {
            let mut health = BleNotifyHealth::new();
            health.record_success();
            assert_eq!(
                health.record_report_failure(reason),
                BleNotifyFailureAction::Disconnect
            );
        }
    }

    #[test]
    fn notify_health_disconnects_after_consecutive_failures() {
        let mut health = BleNotifyHealth::new();

        assert_eq!(
            health.record_failure(),
            BleNotifyFailureAction::KeepConnection
        );
        assert_eq!(
            health.record_failure(),
            BleNotifyFailureAction::KeepConnection
        );
        assert_eq!(health.record_failure(), BleNotifyFailureAction::Disconnect);
        assert_eq!(
            health.consecutive_failures(),
            BLE_NOTIFY_FAILURE_DISCONNECT_THRESHOLD
        );
    }

    #[test]
    fn successful_notify_resets_failure_streak() {
        let mut health = BleNotifyHealth::new();
        assert_eq!(
            health.record_failure(),
            BleNotifyFailureAction::KeepConnection
        );
        assert_eq!(
            health.record_failure(),
            BleNotifyFailureAction::KeepConnection
        );

        health.record_success();

        assert_eq!(health.consecutive_failures(), 0);
        assert_eq!(
            health.record_failure(),
            BleNotifyFailureAction::KeepConnection
        );
    }

    #[test]
    fn pairing_backoff_blocks_same_address_but_not_another_peer() {
        let mut backoff = BlePairingBackoff::<4>::new();
        let first = address_peer(1);
        let second = address_peer(2);

        assert_eq!(backoff.record_failure(first, 100), 2_000);
        assert_eq!(backoff.blocked_remaining_ms(first, 100), Some(2_000));
        assert_eq!(backoff.blocked_remaining_ms(second, 100), None);
    }

    #[test]
    fn pairing_backoff_escalates_and_caps_at_thirty_seconds() {
        let mut backoff = BlePairingBackoff::<4>::new();
        let peer = address_peer(1);

        assert_eq!(backoff.record_failure(peer, 0), 2_000);
        assert_eq!(backoff.record_failure(peer, 2_000), 5_000);
        assert_eq!(backoff.record_failure(peer, 7_000), 15_000);
        assert_eq!(backoff.record_failure(peer, 22_000), 30_000);
        assert_eq!(backoff.record_failure(peer, 52_000), 30_000);
        assert_eq!(backoff.blocked_remaining_ms(peer, 52_000), Some(30_000));
    }

    #[test]
    fn pairing_backoff_expires_and_can_be_cleared() {
        let mut backoff = BlePairingBackoff::<4>::new();
        let peer = address_peer(1);

        backoff.record_failure(peer, 100);
        assert_eq!(backoff.blocked_remaining_ms(peer, 2_099), Some(1));
        assert_eq!(backoff.blocked_remaining_ms(peer, 2_100), None);
        assert_eq!(backoff.blocked_remaining_ms(peer, 2_101), None);

        backoff.clear_peer(peer);
        assert_eq!(backoff.blocked_remaining_ms(peer, 2_100), None);
        backoff.record_failure(peer, 2_100);
        backoff.clear();
        assert_eq!(backoff.blocked_remaining_ms(peer, 2_100), None);
    }

    #[test]
    fn pairing_backoff_matches_rotating_address_by_irk() {
        let mut backoff = BlePairingBackoff::<4>::new();
        let first = peer(1);
        let mut rotated = first;
        rotated.peer_address = [9, 8, 7, 6, 5, 4];

        backoff.record_failure(first, 0);

        assert_eq!(backoff.blocked_remaining_ms(rotated, 0), Some(2_000));
    }

    #[test]
    fn pairing_backoff_uses_address_when_irk_is_missing() {
        let mut backoff = BlePairingBackoff::<4>::new();
        let first = address_peer(1);
        let same_address = address_peer(1);
        let other_address = address_peer(2);

        backoff.record_failure(first, 0);

        assert_eq!(backoff.blocked_remaining_ms(same_address, 0), Some(2_000));
        assert_eq!(backoff.blocked_remaining_ms(other_address, 0), None);
    }

    #[test]
    fn pairing_backoff_replaces_earliest_entry_when_capacity_is_full() {
        let mut backoff = BlePairingBackoff::<2>::new();
        let first = address_peer(1);
        let second = address_peer(2);
        let third = address_peer(3);

        backoff.record_failure(first, 0);
        backoff.record_failure(second, 1_000);
        backoff.record_failure(third, 1_500);

        assert_eq!(backoff.blocked_remaining_ms(first, 1_500), None);
        assert_eq!(backoff.blocked_remaining_ms(second, 1_500), Some(1_500));
        assert_eq!(backoff.blocked_remaining_ms(third, 1_500), Some(2_000));
    }
}
