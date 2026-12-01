#[cfg(feature = "dual-s3-wired")]
use crate::ids::HostSlot;
use crate::ids::{HOST_SLOT_COUNT, HostId};
use crate::input_profile::{
    INPUT_PROFILE_CAPACITY, InputIdentity, InputProfile, InputProfileId, InputProfileRegistry,
};
use crate::key_mapping::{
    ChordRemap, ConsumerRemap, DestinationMappingSettings, HostKeyboardLayout, HostPlatform,
    KeyChord, KeyRemap, ModifierPreset, PhysicalKeyboardLayout,
};
#[cfg(feature = "dual-s3-wired")]
use crate::output_target::{
    MIRROR_PORT_PATH_MAX_LEN, MirrorStableId, StoredMirrorTarget, StoredOutputTarget,
    StoredPresentationConfig,
};
use crate::settings::{GlobalSettings, InputSettings};

pub const MAX_HOST_NAME_LEN: usize = 32;
pub const STORED_HOSTS_MAX: usize = HOST_SLOT_COUNT;
pub const STORAGE_MAGIC: [u8; 4] = *b"E32B";
pub const STORAGE_SCHEMA_VERSION: u16 = 1;
pub const STORAGE_IMAGE_LEN: usize = 1024;
pub const STORAGE_HEADER_LEN: usize = 16;
pub const STORAGE_BODY_PREFIX_LEN: usize = 480;
pub const STORED_INPUT_PROFILE_LEN: usize = 48;
pub const STORED_HOST_RECORD_LEN: usize = 120;
pub const STORED_BOND_LEN: usize = 48;
pub const STORAGE_FLASH_SLOT_SIZE: usize = 4096;
pub const STORAGE_FLASH_SLOT_COUNT: usize = 2;
pub const STORAGE_FLASH_LEN: usize = STORAGE_FLASH_SLOT_SIZE * STORAGE_FLASH_SLOT_COUNT;
pub const STORAGE_PARTITION_REQUIRED_LEN: usize = STORAGE_FLASH_LEN;
pub const STORAGE_FLASH_RECORDS_PER_SLOT: usize = STORAGE_FLASH_SLOT_SIZE / STORAGE_IMAGE_LEN;
pub const STORAGE_RETRY_BASE_MS: u64 = 1_000;
pub const STORAGE_RETRY_MAX_MS: u64 = 60_000;
pub const STORAGE_RETRY_FAILURE_LIMIT: u8 = 6;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StoredHostProfile {
    pub host_id: HostId,
    pub bonded: bool,
    pub keyboard_cccd_enabled: bool,
    pub mouse_cccd_enabled: bool,
    pub consumer_cccd_enabled: bool,
    pub keyboard_output_cccd_enabled: bool,
    pub name: FixedName,
    pub bond: Option<StoredBond>,
    pub mapping: DestinationMappingSettings,
}

impl StoredHostProfile {
    pub const fn empty() -> Self {
        Self {
            host_id: HostId(0),
            bonded: false,
            keyboard_cccd_enabled: false,
            mouse_cccd_enabled: false,
            consumer_cccd_enabled: false,
            keyboard_output_cccd_enabled: false,
            name: FixedName::empty(),
            bond: None,
            mapping: DestinationMappingSettings::DEFAULT,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StoredBond {
    pub peer_address: [u8; 6],
    pub peer_address_kind: StoredAddressKind,
    pub peer_irk: Option<[u8; 16]>,
    pub ltk: [u8; 16],
    pub is_bonded: bool,
    pub security_level: StoredSecurityLevel,
}

/// Address type used when programming a controller accept list.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum StoredAddressKind {
    Public = 0,
    Random = 1,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum StoredSecurityLevel {
    NoEncryption = 0,
    Encrypted = 1,
    EncryptedAuthenticated = 2,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FixedName {
    len: u8,
    bytes: [u8; MAX_HOST_NAME_LEN],
}

impl FixedName {
    pub const fn empty() -> Self {
        Self {
            len: 0,
            bytes: [0; MAX_HOST_NAME_LEN],
        }
    }

    pub fn from_ascii(name: &str) -> Option<Self> {
        let bytes = name.as_bytes();
        if bytes.len() > MAX_HOST_NAME_LEN || !bytes.is_ascii() {
            return None;
        }

        let mut fixed = Self::empty();
        fixed.len = bytes.len() as u8;
        fixed.bytes[..bytes.len()].copy_from_slice(bytes);
        Some(fixed)
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes[..self.len as usize]
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StorageState {
    pub generation: u32,
    pub last_active_host: Option<HostId>,
    pub global_settings: GlobalSettings,
    pub input_profiles: InputProfileRegistry,
    pub wired_mapping: DestinationMappingSettings,
    #[cfg(feature = "dual-s3-wired")]
    pub presentation: StoredPresentationConfig,
    hosts: heapless::Vec<StoredHostProfile, STORED_HOSTS_MAX>,
}

impl StorageState {
    pub const fn new(generation: u32) -> Self {
        Self {
            generation,
            last_active_host: None,
            global_settings: GlobalSettings::DEFAULT,
            input_profiles: InputProfileRegistry::new(),
            wired_mapping: DestinationMappingSettings::DEFAULT,
            #[cfg(feature = "dual-s3-wired")]
            presentation: StoredPresentationConfig::DEFAULT,
            hosts: heapless::Vec::new(),
        }
    }

    pub fn push_host(&mut self, host: StoredHostProfile) -> Result<(), StorageError> {
        self.hosts
            .push(host)
            .map_err(|_| StorageError::HostCapacity)
    }

    pub fn hosts(&self) -> &[StoredHostProfile] {
        &self.hosts
    }

    pub fn validate(&self) -> Result<(), StorageError> {
        let mut seen = [false; STORED_HOSTS_MAX];

        for host in self.hosts.iter().copied() {
            let Some(index) = host.host_id.0.checked_sub(1).map(|index| index as usize) else {
                return Err(StorageError::InvalidHostId);
            };
            if index >= STORED_HOSTS_MAX {
                return Err(StorageError::InvalidHostId);
            }
            if seen[index] {
                return Err(StorageError::DuplicateHostId);
            }
            seen[index] = true;
        }

        if let Some(active_host) = self.last_active_host
            && !self.hosts.iter().any(|host| host.host_id == active_host)
        {
            return Err(StorageError::ActiveHostMissing);
        }

        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StorageError {
    HostCapacity,
    InvalidHostId,
    #[cfg(feature = "dual-s3-wired")]
    InvalidOutputTarget,
    DuplicateHostId,
    ActiveHostMissing,
    ImageTooShort,
    InvalidMagic,
    UnsupportedVersion,
    InvalidLength,
    CrcMismatch,
    HostCountTooLarge,
    InvalidName,
    FlashLayout,
    FlashRead,
    FlashErase,
    FlashWrite,
    FlashVerify,
    Unavailable,
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StorageHealth {
    Initializing = 0,
    Persistent = 1,
    VolatileTest = 2,
    Unavailable = 3,
    Degraded = 4,
}

impl StorageHealth {
    pub const fn allows_persistent_mutation(self) -> bool {
        matches!(self, Self::Persistent | Self::VolatileTest)
    }

    pub const fn from_byte(value: u8) -> Option<Self> {
        match value {
            0 => Some(Self::Initializing),
            1 => Some(Self::Persistent),
            2 => Some(Self::VolatileTest),
            3 => Some(Self::Unavailable),
            4 => Some(Self::Degraded),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StorageHeader {
    pub version: u16,
    pub body_len: u16,
    pub generation: u32,
    pub crc32: u32,
}

pub trait StorageSlotBackend {
    fn slot(&self, index: StorageSlotIndex) -> &[u8; STORAGE_IMAGE_LEN];
    fn write_slot(
        &mut self,
        index: StorageSlotIndex,
        image: [u8; STORAGE_IMAGE_LEN],
    ) -> Result<(), StorageError>;
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StorageWriteResult {
    pub index: StorageSlotIndex,
    pub state: StorageState,
    pub image: [u8; STORAGE_IMAGE_LEN],
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StoragePersistence {
    normal_delay_ms: u64,
    lazy_delay_ms: u64,
    pending_state: Option<StorageState>,
    pending_priority: Option<StoragePersistPriority>,
    deadline_ms: Option<u64>,
    consecutive_failures: u8,
    retry_suspended: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum StoragePersistPriority {
    Lazy,
    Normal,
    Critical,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StorageTaskPolicy {
    pub active_ble_retry_ms: u64,
    pub critical_force_quiesce_ms: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StorageTaskAction {
    AwaitCommand,
    WaitForDeadline { delay_ms: u64 },
    DeferForActiveBle { delay_ms: u64 },
    QuiesceAndPersist { forced: bool },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum QuiescedPersistCompletionAction {
    /// Let the runtime consume input again before sending anything to its
    /// bounded queue. Otherwise a full queue creates a circular wait between
    /// storage, the quiesced runtime, and the transport owner.
    ReleaseQuiesce,
    ReportStorageHealth(StorageHealth),
    ReportFlashWrite {
        success: bool,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct QuiescedPersistCompletion {
    next_health: Option<StorageHealth>,
    write_succeeded: bool,
    phase: u8,
}

impl QuiescedPersistCompletion {
    pub const fn new(next_health: Option<StorageHealth>, write_succeeded: bool) -> Self {
        Self {
            next_health,
            write_succeeded,
            phase: 0,
        }
    }
}

impl Iterator for QuiescedPersistCompletion {
    type Item = QuiescedPersistCompletionAction;

    fn next(&mut self) -> Option<Self::Item> {
        let action = match self.phase {
            0 => QuiescedPersistCompletionAction::ReleaseQuiesce,
            1 => match self.next_health {
                Some(health) => QuiescedPersistCompletionAction::ReportStorageHealth(health),
                None => QuiescedPersistCompletionAction::ReportFlashWrite {
                    success: self.write_succeeded,
                },
            },
            2 if self.next_health.is_some() => QuiescedPersistCompletionAction::ReportFlashWrite {
                success: self.write_succeeded,
            },
            _ => return None,
        };
        self.phase = self.phase.saturating_add(1);
        if self.phase == 2 && self.next_health.is_none() {
            self.phase = 3;
        }
        Some(action)
    }
}

impl StoragePersistence {
    pub const fn new(normal_delay_ms: u64, lazy_delay_ms: u64) -> Self {
        Self {
            normal_delay_ms,
            lazy_delay_ms,
            pending_state: None,
            pending_priority: None,
            deadline_ms: None,
            consecutive_failures: 0,
            retry_suspended: false,
        }
    }

    pub fn stage(&mut self, state: StorageState, priority: StoragePersistPriority, now_ms: u64) {
        let is_new_snapshot = self
            .pending_state
            .as_ref()
            .is_none_or(|pending| pending.generation != state.generation);
        if is_new_snapshot {
            self.consecutive_failures = 0;
            self.retry_suspended = false;
        }
        let merged_priority = self
            .pending_priority
            .map(|current| current.max(priority))
            .unwrap_or(priority);
        let new_deadline = now_ms.saturating_add(self.delay_for(merged_priority));

        self.pending_state = Some(state);
        self.pending_priority = Some(merged_priority);
        self.deadline_ms = Some(match self.deadline_ms {
            Some(current_deadline) if merged_priority != priority => {
                current_deadline.min(new_deadline)
            }
            _ => new_deadline,
        });
    }

    pub fn stage_quiesce_snapshot(&mut self, state: StorageState, now_ms: u64) {
        if self
            .pending_state
            .as_ref()
            .is_some_and(|pending| pending.generation == state.generation)
        {
            self.pending_state = Some(state);
            return;
        }
        self.stage(state, StoragePersistPriority::Critical, now_ms);
    }

    pub fn is_pending(&self) -> bool {
        self.pending_state.is_some()
    }

    pub fn remaining_ms(&self, now_ms: u64) -> Option<u64> {
        self.deadline_ms
            .map(|deadline| deadline.saturating_sub(now_ms))
    }

    pub fn persist_due<B: StorageSlotBackend>(
        &mut self,
        backend: &mut B,
        now_ms: u64,
    ) -> Result<Option<StorageWriteResult>, StorageError> {
        let Some(deadline_ms) = self.deadline_ms else {
            return Ok(None);
        };
        if now_ms < deadline_ms {
            return Ok(None);
        }
        let Some(state) = self.pending_state.clone() else {
            return Ok(None);
        };
        match persist_storage_state(backend, &state) {
            Ok(result) => {
                self.clear_pending();
                Ok(Some(result))
            }
            Err(error) => {
                self.record_failure(now_ms);
                Err(error)
            }
        }
    }

    pub fn flush<B: StorageSlotBackend>(
        &mut self,
        backend: &mut B,
    ) -> Result<Option<StorageWriteResult>, StorageError> {
        let Some(state) = self.pending_state.clone() else {
            return Ok(None);
        };
        let result = persist_storage_state(backend, &state)?;
        self.clear_pending();
        Ok(Some(result))
    }

    pub fn pending_priority(&self) -> Option<StoragePersistPriority> {
        self.pending_priority
    }

    pub fn overdue_ms(&self, now_ms: u64) -> Option<u64> {
        let deadline_ms = self.deadline_ms?;
        Some(now_ms.saturating_sub(deadline_ms))
    }

    pub const fn consecutive_failures(&self) -> u8 {
        self.consecutive_failures
    }

    pub const fn retry_suspended(&self) -> bool {
        self.retry_suspended
    }

    pub const fn effective_health(&self, backend_health: StorageHealth) -> StorageHealth {
        if matches!(backend_health, StorageHealth::Persistent) && self.consecutive_failures > 0 {
            StorageHealth::Degraded
        } else {
            backend_health
        }
    }

    fn record_failure(&mut self, now_ms: u64) {
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        if self.consecutive_failures >= STORAGE_RETRY_FAILURE_LIMIT {
            self.retry_suspended = true;
            self.deadline_ms = None;
            return;
        }
        let shift = u32::from(self.consecutive_failures.saturating_sub(1));
        let delay = STORAGE_RETRY_BASE_MS
            .saturating_mul(1u64.checked_shl(shift).unwrap_or(u64::MAX))
            .min(STORAGE_RETRY_MAX_MS);
        self.deadline_ms = Some(now_ms.saturating_add(delay));
    }

    fn take_pending(&mut self) -> Option<StorageState> {
        self.deadline_ms = None;
        self.pending_priority = None;
        self.pending_state.take()
    }

    fn clear_pending(&mut self) {
        let _ = self.take_pending();
        self.consecutive_failures = 0;
        self.retry_suspended = false;
    }

    const fn delay_for(&self, priority: StoragePersistPriority) -> u64 {
        match priority {
            StoragePersistPriority::Critical => 0,
            StoragePersistPriority::Normal => self.normal_delay_ms,
            StoragePersistPriority::Lazy => self.lazy_delay_ms,
        }
    }
}

impl StorageTaskPolicy {
    pub fn evaluate(
        &self,
        persistence: &StoragePersistence,
        now_ms: u64,
        active_ble_connections: usize,
    ) -> StorageTaskAction {
        if !persistence.is_pending() {
            return StorageTaskAction::AwaitCommand;
        }
        if persistence.retry_suspended() {
            return StorageTaskAction::AwaitCommand;
        }

        match persistence.remaining_ms(now_ms) {
            Some(delay_ms) if delay_ms > 0 => {
                return StorageTaskAction::WaitForDeadline { delay_ms };
            }
            _ => {}
        }

        if active_ble_connections == 0 {
            return StorageTaskAction::QuiesceAndPersist { forced: false };
        }

        if persistence.pending_priority() == Some(StoragePersistPriority::Critical)
            && persistence.overdue_ms(now_ms).unwrap_or(0) >= self.critical_force_quiesce_ms
        {
            return StorageTaskAction::QuiesceAndPersist { forced: true };
        }

        StorageTaskAction::DeferForActiveBle {
            delay_ms: self.active_ble_retry_ms,
        }
    }
}

pub fn encode_storage_image(state: &StorageState) -> Result<[u8; STORAGE_IMAGE_LEN], StorageError> {
    state.validate()?;
    let mut image = [0u8; STORAGE_IMAGE_LEN];
    image[0..4].copy_from_slice(&STORAGE_MAGIC);
    write_u16(&mut image[4..6], STORAGE_SCHEMA_VERSION);
    let body_len = storage_body_len(state.hosts.len());
    write_u16(&mut image[6..8], body_len as u16);
    write_u32(&mut image[8..12], state.generation);
    image[16] = state.hosts.len() as u8;
    image[17] = state.last_active_host.map_or(0xff, |host| host.0);
    encode_global_settings(state.global_settings, &mut image[18..30]);
    image[30] = state.input_profiles.profiles().len() as u8;
    encode_destination_mapping(state.wired_mapping, &mut image[448..480]);
    #[cfg(feature = "dual-s3-wired")]
    {
        encode_output_target(state.presentation.output_target, &mut image[32..33]);
        encode_wired_ble_host(state.presentation.wired_ble_host, &mut image[33..34]);
        encode_mirror_target(state.presentation.mirror_target, &mut image[40..64]);
    }
    for (index, profile) in state.input_profiles.profiles().iter().enumerate() {
        let offset = 64 + index * STORED_INPUT_PROFILE_LEN;
        encode_input_profile(
            profile,
            &mut image[offset..offset + STORED_INPUT_PROFILE_LEN],
        );
    }

    for (index, host) in state.hosts.iter().copied().enumerate() {
        let offset = STORAGE_HEADER_LEN + STORAGE_BODY_PREFIX_LEN + index * STORED_HOST_RECORD_LEN;
        encode_host_record(host, &mut image[offset..offset + STORED_HOST_RECORD_LEN])?;
    }

    let crc32 = crc32_without_header_crc(&image[..STORAGE_HEADER_LEN + body_len]);
    write_u32(&mut image[12..16], crc32);
    Ok(image)
}

pub fn decode_storage_image(image: &[u8]) -> Result<StorageState, StorageError> {
    if image.len() < STORAGE_IMAGE_LEN {
        return Err(StorageError::ImageTooShort);
    }
    if image[0..4] != STORAGE_MAGIC {
        return Err(StorageError::InvalidMagic);
    }

    let version = read_u16(&image[4..6]);
    if version != STORAGE_SCHEMA_VERSION {
        return Err(StorageError::UnsupportedVersion);
    }

    let body_len = read_u16(&image[6..8]) as usize;
    if !body_len_is_valid(body_len) {
        return Err(StorageError::InvalidLength);
    }

    let total_len = STORAGE_HEADER_LEN + body_len;
    let expected_crc32 = read_u32(&image[12..16]);
    let actual_crc32 = crc32_without_header_crc(&image[..total_len]);
    if expected_crc32 != actual_crc32 {
        return Err(StorageError::CrcMismatch);
    }

    let host_count = image[16] as usize;
    if host_count > STORED_HOSTS_MAX {
        return Err(StorageError::HostCountTooLarge);
    }
    if storage_body_len(host_count) != body_len {
        return Err(StorageError::InvalidLength);
    }

    let mut state = StorageState::new(read_u32(&image[8..12]));
    state.last_active_host = match image[17] {
        0xff => None,
        id => Some(HostId(id)),
    };
    state.global_settings = decode_global_settings(&image[18..30])?;
    state.wired_mapping = decode_destination_mapping(&image[448..480])?;
    let input_profile_count = image[30] as usize;
    if input_profile_count > INPUT_PROFILE_CAPACITY {
        return Err(StorageError::InvalidLength);
    }
    #[cfg(feature = "dual-s3-wired")]
    {
        state.presentation = StoredPresentationConfig {
            output_target: decode_output_target(&image[32..33])?,
            wired_ble_host: decode_wired_ble_host(&image[33..34])?,
            mirror_target: decode_mirror_target(&image[40..64])?,
        };
    }
    for index in 0..input_profile_count {
        let offset = 64 + index * STORED_INPUT_PROFILE_LEN;
        let profile = decode_input_profile(&image[offset..offset + STORED_INPUT_PROFILE_LEN])?;
        state
            .input_profiles
            .restore(profile)
            .map_err(|_| StorageError::InvalidLength)?;
    }

    for index in 0..host_count {
        let offset = STORAGE_HEADER_LEN + STORAGE_BODY_PREFIX_LEN + index * STORED_HOST_RECORD_LEN;
        state.push_host(decode_host_record(
            &image[offset..offset + STORED_HOST_RECORD_LEN],
        )?)?;
    }

    state.validate()?;

    Ok(state)
}

#[cfg(feature = "dual-s3-wired")]
fn encode_output_target(target: StoredOutputTarget, out: &mut [u8]) {
    out[0] = match target {
        StoredOutputTarget::Wired => 0,
        StoredOutputTarget::Ble(slot) => slot.get(),
    };
}

#[cfg(feature = "dual-s3-wired")]
fn decode_output_target(bytes: &[u8]) -> Result<StoredOutputTarget, StorageError> {
    Ok(match bytes[0] {
        0 => StoredOutputTarget::Wired,
        slot @ 1..=4 => StoredOutputTarget::Ble(
            HostSlot::try_from(slot).map_err(|_| StorageError::InvalidOutputTarget)?,
        ),
        _ => return Err(StorageError::InvalidOutputTarget),
    })
}

#[cfg(feature = "dual-s3-wired")]
fn encode_wired_ble_host(host: Option<HostSlot>, out: &mut [u8]) {
    out[0] = host.map_or(0, HostSlot::get);
}

#[cfg(feature = "dual-s3-wired")]
fn decode_wired_ble_host(bytes: &[u8]) -> Result<Option<HostSlot>, StorageError> {
    match bytes[0] {
        0 => Ok(None),
        slot @ 1..=4 => HostSlot::try_from(slot)
            .map(Some)
            .map_err(|_| StorageError::InvalidOutputTarget),
        _ => Err(StorageError::InvalidOutputTarget),
    }
}

#[cfg(feature = "dual-s3-wired")]
fn encode_mirror_target(target: Option<StoredMirrorTarget>, out: &mut [u8]) {
    out.fill(0);
    let Some(StoredMirrorTarget(identity)) = target else {
        return;
    };
    out[0] = 1 | u8::from(identity.serial_hash.is_some()) << 1;
    out[1] = identity.port_path_len();
    write_u16(&mut out[2..4], identity.vendor_id);
    write_u16(&mut out[4..6], identity.product_id);
    write_u32(&mut out[6..10], identity.serial_hash.unwrap_or(0));
    write_u32(&mut out[10..14], identity.descriptor_hash);
    out[14..14 + MIRROR_PORT_PATH_MAX_LEN].copy_from_slice(identity.port_path_bytes());
}

#[cfg(feature = "dual-s3-wired")]
fn decode_mirror_target(bytes: &[u8]) -> Result<Option<StoredMirrorTarget>, StorageError> {
    if bytes[0] & 1 == 0 {
        return Ok(None);
    }
    let path_len = usize::from(bytes[1]);
    if path_len > MIRROR_PORT_PATH_MAX_LEN {
        return Err(StorageError::InvalidOutputTarget);
    }
    let serial_hash = (bytes[0] & 2 != 0).then(|| read_u32(&bytes[6..10]));
    let identity = MirrorStableId::new(
        read_u16(&bytes[2..4]),
        read_u16(&bytes[4..6]),
        serial_hash,
        read_u32(&bytes[10..14]),
        &bytes[14..14 + path_len],
    )
    .map_err(|_| StorageError::InvalidOutputTarget)?;
    Ok(Some(StoredMirrorTarget(identity)))
}

pub fn select_newest_valid_storage_image<'a>(
    slot_a: &'a [u8],
    slot_b: &'a [u8],
) -> Option<StorageSlot<'a>> {
    let decoded_a = decode_storage_image(slot_a).ok();
    let decoded_b = decode_storage_image(slot_b).ok();

    match (decoded_a, decoded_b) {
        (Some(a), Some(b)) => {
            if generation_is_newer_or_equal(a.generation, b.generation) {
                Some(StorageSlot {
                    index: StorageSlotIndex::A,
                    image: slot_a,
                    state: a,
                })
            } else {
                Some(StorageSlot {
                    index: StorageSlotIndex::B,
                    image: slot_b,
                    state: b,
                })
            }
        }
        (Some(state), None) => Some(StorageSlot {
            index: StorageSlotIndex::A,
            image: slot_a,
            state,
        }),
        (None, Some(state)) => Some(StorageSlot {
            index: StorageSlotIndex::B,
            image: slot_b,
            state,
        }),
        (None, None) => None,
    }
}

pub fn restore_latest_storage_state<B: StorageSlotBackend>(backend: &B) -> Option<StorageState> {
    select_newest_valid_storage_image(
        backend.slot(StorageSlotIndex::A),
        backend.slot(StorageSlotIndex::B),
    )
    .map(|slot| slot.state)
}

pub fn persist_storage_state<B: StorageSlotBackend>(
    backend: &mut B,
    state: &StorageState,
) -> Result<StorageWriteResult, StorageError> {
    state.validate()?;
    let target = match select_newest_valid_storage_image(
        backend.slot(StorageSlotIndex::A),
        backend.slot(StorageSlotIndex::B),
    ) {
        Some(slot) => slot.index.other(),
        None => StorageSlotIndex::A,
    };

    let image = encode_storage_image(state)?;
    backend.write_slot(target, image)?;
    let verified = backend.slot(target);
    // Runtime-only profile state (for example connection and transform state)
    // is intentionally normalized by the storage codec. Verify the durable
    // representation rather than requiring the decoded projection to equal
    // the live runtime snapshot.
    if verified != &image || decode_storage_image(verified).is_err() {
        return Err(StorageError::FlashVerify);
    }

    Ok(StorageWriteResult {
        index: target,
        state: state.clone(),
        image,
    })
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StorageSlot<'a> {
    pub index: StorageSlotIndex,
    pub image: &'a [u8],
    pub state: StorageState,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StorageSlotIndex {
    A,
    B,
}

impl StorageSlotIndex {
    pub const fn other(self) -> Self {
        match self {
            Self::A => Self::B,
            Self::B => Self::A,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StorageFlashLayout {
    pub base_offset: u32,
    pub slot_size: u32,
}

impl StorageFlashLayout {
    pub const fn new(base_offset: u32) -> Self {
        Self {
            base_offset,
            slot_size: STORAGE_FLASH_SLOT_SIZE as u32,
        }
    }

    pub const fn len(&self) -> u32 {
        self.slot_size * STORAGE_FLASH_SLOT_COUNT as u32
    }

    pub const fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub const fn records_per_slot(&self) -> u32 {
        self.slot_size / STORAGE_IMAGE_LEN as u32
    }

    pub const fn slot_offset(&self, index: StorageSlotIndex) -> u32 {
        self.base_offset
            + match index {
                StorageSlotIndex::A => 0,
                StorageSlotIndex::B => self.slot_size,
            }
    }

    pub const fn record_offset(&self, index: StorageSlotIndex, record_index: u32) -> u32 {
        self.slot_offset(index) + record_index * STORAGE_IMAGE_LEN as u32
    }

    pub fn validate_for_flash<F>(&self, flash: &F) -> Result<(), StorageError>
    where
        F: embedded_storage::nor_flash::NorFlash,
    {
        let capacity = flash.capacity() as u32;
        if self.slot_size < STORAGE_IMAGE_LEN as u32
            || self.base_offset.checked_add(self.len()).is_none()
            || self.base_offset + self.len() > capacity
            || !is_aligned(self.base_offset as usize, F::ERASE_SIZE)
            || !is_aligned(self.slot_size as usize, F::ERASE_SIZE)
            || !self.slot_size.is_multiple_of(STORAGE_IMAGE_LEN as u32)
            || !is_aligned(self.base_offset as usize, F::WRITE_SIZE)
            || !is_aligned(STORAGE_IMAGE_LEN, F::WRITE_SIZE)
            || !is_aligned(self.base_offset as usize, F::READ_SIZE)
            || !is_aligned(STORAGE_IMAGE_LEN, F::READ_SIZE)
        {
            return Err(StorageError::FlashLayout);
        }

        Ok(())
    }
}

pub struct NorFlashStorageBackend<F> {
    flash: F,
    layout: StorageFlashLayout,
    slots: [[u8; STORAGE_IMAGE_LEN]; STORAGE_FLASH_SLOT_COUNT],
    next_record: [u32; STORAGE_FLASH_SLOT_COUNT],
}

impl<F> NorFlashStorageBackend<F>
where
    F: embedded_storage::nor_flash::NorFlash,
{
    pub fn new(mut flash: F, layout: StorageFlashLayout) -> Result<Self, StorageError> {
        layout.validate_for_flash(&flash)?;

        let mut slots = [[0xffu8; STORAGE_IMAGE_LEN]; STORAGE_FLASH_SLOT_COUNT];
        let mut next_record = [0u32; STORAGE_FLASH_SLOT_COUNT];
        scan_flash_slot(
            &mut flash,
            &layout,
            StorageSlotIndex::A,
            &mut slots[0],
            &mut next_record[0],
        )?;
        scan_flash_slot(
            &mut flash,
            &layout,
            StorageSlotIndex::B,
            &mut slots[1],
            &mut next_record[1],
        )?;

        Ok(Self {
            flash,
            layout,
            slots,
            next_record,
        })
    }

    pub fn release(self) -> F {
        self.flash
    }

    pub fn erase_all(&mut self) -> Result<(), StorageError> {
        self.flash
            .erase(
                self.layout.base_offset,
                self.layout.base_offset + self.layout.len(),
            )
            .map_err(|_| StorageError::FlashErase)?;
        self.slots = [[0xff; STORAGE_IMAGE_LEN]; STORAGE_FLASH_SLOT_COUNT];
        self.next_record = [0; STORAGE_FLASH_SLOT_COUNT];
        Ok(())
    }
}

impl<F> StorageSlotBackend for NorFlashStorageBackend<F>
where
    F: embedded_storage::nor_flash::NorFlash,
{
    fn slot(&self, index: StorageSlotIndex) -> &[u8; STORAGE_IMAGE_LEN] {
        &self.slots[storage_slot_number(index)]
    }

    fn write_slot(
        &mut self,
        index: StorageSlotIndex,
        image: [u8; STORAGE_IMAGE_LEN],
    ) -> Result<(), StorageError> {
        let slot_number = storage_slot_number(index);
        let mut record_index = self.next_record[slot_number];
        let records_per_slot = self.layout.records_per_slot();
        let slot_offset = self.layout.slot_offset(index);
        if record_index >= records_per_slot {
            self.flash
                .erase(slot_offset, slot_offset + self.layout.slot_size)
                .map_err(|_| StorageError::FlashErase)?;
            record_index = 0;
        }
        let offset = slot_offset + record_index * STORAGE_IMAGE_LEN as u32;
        if self.flash.write(offset, &image).is_err() {
            self.next_record[slot_number] = record_index + 1;
            return Err(StorageError::FlashWrite);
        }
        let mut verified = [0u8; STORAGE_IMAGE_LEN];
        if self.flash.read(offset, &mut verified).is_err() {
            self.next_record[slot_number] = record_index + 1;
            return Err(StorageError::FlashRead);
        }
        if verified != image || decode_storage_image(&verified).is_err() {
            self.next_record[slot_number] = record_index + 1;
            return Err(StorageError::FlashVerify);
        }
        self.slots[slot_number] = image;
        self.next_record[slot_number] = record_index + 1;
        Ok(())
    }
}

const fn storage_slot_number(index: StorageSlotIndex) -> usize {
    match index {
        StorageSlotIndex::A => 0,
        StorageSlotIndex::B => 1,
    }
}

fn scan_flash_slot<F>(
    flash: &mut F,
    layout: &StorageFlashLayout,
    index: StorageSlotIndex,
    latest_image: &mut [u8; STORAGE_IMAGE_LEN],
    next_record: &mut u32,
) -> Result<(), StorageError>
where
    F: embedded_storage::nor_flash::NorFlash,
{
    let mut image = [0xffu8; STORAGE_IMAGE_LEN];
    let records_per_slot = layout.records_per_slot();
    *next_record = 0;

    for record_index in 0..records_per_slot {
        let offset = layout.record_offset(index, record_index);
        flash
            .read(offset, &mut image)
            .map_err(|_| StorageError::FlashRead)?;

        if image_is_erased(&image) {
            *next_record = record_index;
            return Ok(());
        }

        if decode_storage_image(&image).is_ok() {
            *latest_image = image;
            *next_record = record_index + 1;
        } else {
            *next_record = records_per_slot;
            return Ok(());
        }
    }

    Ok(())
}

const fn image_is_erased(image: &[u8; STORAGE_IMAGE_LEN]) -> bool {
    let mut index = 0;
    while index < STORAGE_IMAGE_LEN {
        if image[index] != 0xff {
            return false;
        }
        index += 1;
    }
    true
}

fn encode_host_record(host: StoredHostProfile, out: &mut [u8]) -> Result<(), StorageError> {
    out[0] = host.host_id.0;
    out[1] = bool_byte(host.bonded);
    out[2] = bool_byte(host.keyboard_cccd_enabled);
    out[3] = bool_byte(host.mouse_cccd_enabled);
    out[4] = bool_byte(host.consumer_cccd_enabled);
    out[5] = bool_byte(host.keyboard_output_cccd_enabled);
    out[6] = host.name.len;
    out[7] = 0;
    out[8..8 + MAX_HOST_NAME_LEN].copy_from_slice(&host.name.bytes);
    encode_bond(host.bond, &mut out[40..40 + STORED_BOND_LEN])?;
    encode_destination_mapping(host.mapping, &mut out[88..120]);
    Ok(())
}

fn encode_destination_mapping(settings: DestinationMappingSettings, out: &mut [u8]) {
    out.fill(0);
    out[0] = settings.platform as u8;
    out[1] = settings.keyboard_layout as u8;
    out[2] = settings.modifier_preset as u8;
    let mut offset = 3;
    for mapping in settings.key_remaps {
        out[offset] = mapping.from.0;
        out[offset + 1] = mapping.to.0;
        offset += 2;
    }
    for mapping in settings.consumer_remaps {
        write_u16(&mut out[offset..offset + 2], mapping.from.0);
        write_u16(&mut out[offset + 2..offset + 4], mapping.to.0);
        offset += 4;
    }
    for mapping in settings.chord_remaps {
        write_u16(&mut out[offset..offset + 2], mapping.from.packed());
        write_u16(&mut out[offset + 2..offset + 4], mapping.to.packed());
        offset += 4;
    }
}

fn decode_destination_mapping(bytes: &[u8]) -> Result<DestinationMappingSettings, StorageError> {
    let mut settings = DestinationMappingSettings::DEFAULT;
    settings.platform = HostPlatform::from_u8(bytes[0]).ok_or(StorageError::InvalidLength)?;
    settings.keyboard_layout =
        HostKeyboardLayout::from_u8(bytes[1]).ok_or(StorageError::InvalidLength)?;
    settings.modifier_preset =
        ModifierPreset::from_u8(bytes[2]).ok_or(StorageError::InvalidLength)?;
    let mut offset = 3;
    for mapping in &mut settings.key_remaps {
        *mapping = KeyRemap {
            from: crate::input::KeyUsage(bytes[offset]),
            to: crate::input::KeyUsage(bytes[offset + 1]),
        };
        offset += 2;
    }
    for mapping in &mut settings.consumer_remaps {
        *mapping = ConsumerRemap {
            from: crate::input::ConsumerUsage(read_u16(&bytes[offset..offset + 2])),
            to: crate::input::ConsumerUsage(read_u16(&bytes[offset + 2..offset + 4])),
        };
        offset += 4;
    }
    for mapping in &mut settings.chord_remaps {
        *mapping = ChordRemap {
            from: KeyChord::try_from_packed(read_u16(&bytes[offset..offset + 2]))
                .ok_or(StorageError::InvalidLength)?,
            to: KeyChord::try_from_packed(read_u16(&bytes[offset + 2..offset + 4]))
                .ok_or(StorageError::InvalidLength)?,
        };
        offset += 4;
    }
    Ok(settings)
}

fn encode_global_settings(settings: GlobalSettings, out: &mut [u8]) {
    out.fill(0);
    out[0] = settings.boot_target;
    out[1] = bool_byte(settings.restore_last_target);
    out[2] = bool_byte(settings.auto_reconnect);
    write_u16(&mut out[3..5], settings.switch_release_delay_ms);
    out[5] = settings.button_short_action;
    out[6] = settings.button_long_action;
    out[7] = settings.button_very_long_action;
    out[8] = settings.log_level;
}

fn decode_global_settings(bytes: &[u8]) -> Result<GlobalSettings, StorageError> {
    let settings = GlobalSettings {
        boot_target: bytes[0],
        restore_last_target: bytes[1] != 0,
        auto_reconnect: bytes[2] != 0,
        switch_release_delay_ms: read_u16(&bytes[3..5]),
        button_short_action: bytes[5],
        button_long_action: bytes[6],
        button_very_long_action: bytes[7],
        log_level: bytes[8],
    };
    if settings.boot_target > 4
        || settings.switch_release_delay_ms > 1000
        || settings.button_short_action > 3
        || settings.button_long_action > 3
        || settings.button_very_long_action > 3
        || settings.log_level > 4
    {
        return Err(StorageError::InvalidLength);
    }
    Ok(settings)
}

fn encode_input_settings(settings: InputSettings, out: &mut [u8]) {
    out.fill(0);
    out[0] = settings.physical_layout as u8;
    write_u16(&mut out[2..4], settings.mouse_sensitivity_percent);
    write_u16(&mut out[4..6], settings.scroll_multiplier_percent);
    let mut offset = 6;
    for mapping in settings.key_corrections {
        out[offset] = mapping.from.0;
        out[offset + 1] = mapping.to.0;
        offset += 2;
    }
    for mapping in settings.consumer_corrections {
        write_u16(&mut out[offset..offset + 2], mapping.from.0);
        write_u16(&mut out[offset + 2..offset + 4], mapping.to.0);
        offset += 4;
    }
}

fn decode_input_settings(bytes: &[u8]) -> Result<InputSettings, StorageError> {
    let mut settings = InputSettings {
        physical_layout: PhysicalKeyboardLayout::from_u8(bytes[0])
            .ok_or(StorageError::InvalidLength)?,
        key_corrections: [KeyRemap::DISABLED; crate::key_mapping::KEY_REMAP_CAPACITY],
        mouse_sensitivity_percent: read_u16(&bytes[2..4]),
        scroll_multiplier_percent: read_u16(&bytes[4..6]),
        consumer_corrections: [ConsumerRemap::DISABLED;
            crate::key_mapping::CONSUMER_REMAP_CAPACITY],
        target_switch_shortcut: crate::settings::KeyboardShortcut::DISABLED,
    };
    let mut offset = 6;
    for mapping in &mut settings.key_corrections {
        *mapping = KeyRemap {
            from: crate::input::KeyUsage(bytes[offset]),
            to: crate::input::KeyUsage(bytes[offset + 1]),
        };
        offset += 2;
    }
    for mapping in &mut settings.consumer_corrections {
        *mapping = ConsumerRemap {
            from: crate::input::ConsumerUsage(read_u16(&bytes[offset..offset + 2])),
            to: crate::input::ConsumerUsage(read_u16(&bytes[offset + 2..offset + 4])),
        };
        offset += 4;
    }
    if !(10..=400).contains(&settings.mouse_sensitivity_percent)
        || !(10..=400).contains(&settings.scroll_multiplier_percent)
        || settings
            .consumer_corrections
            .iter()
            .any(|mapping| mapping.from.0 > 1023 || mapping.to.0 > 1023)
    {
        return Err(StorageError::InvalidLength);
    }
    Ok(settings)
}

fn encode_input_profile(profile: &InputProfile, out: &mut [u8]) {
    out.fill(0);
    out[0] = profile.id.get();
    write_u16(&mut out[2..4], profile.identity.vendor_id);
    write_u16(&mut out[4..6], profile.identity.product_id);
    write_u64(&mut out[6..14], profile.identity.instance_hash);
    write_u64(&mut out[14..22], profile.last_seen);
    write_u16(
        &mut out[22..24],
        profile.settings.target_switch_shortcut.packed(),
    );
    encode_input_settings(profile.settings, &mut out[24..48]);
}

fn decode_input_profile(bytes: &[u8]) -> Result<InputProfile, StorageError> {
    let id = InputProfileId::new(bytes[0]).ok_or(StorageError::InvalidLength)?;
    Ok(InputProfile::restored(
        id,
        InputIdentity {
            vendor_id: read_u16(&bytes[2..4]),
            product_id: read_u16(&bytes[4..6]),
            instance_hash: read_u64(&bytes[6..14]),
        },
        read_u64(&bytes[14..22]),
        {
            let mut settings = decode_input_settings(&bytes[24..48])?;
            settings.target_switch_shortcut =
                crate::settings::KeyboardShortcut::from_packed(read_u16(&bytes[22..24]))
                    .ok_or(StorageError::InvalidLength)?;
            settings
        },
    ))
}

fn decode_host_record(record: &[u8]) -> Result<StoredHostProfile, StorageError> {
    let name_len = record[6] as usize;
    if name_len > MAX_HOST_NAME_LEN {
        return Err(StorageError::InvalidName);
    }

    let mut name = FixedName::empty();
    name.len = name_len as u8;
    name.bytes
        .copy_from_slice(&record[8..8 + MAX_HOST_NAME_LEN]);

    Ok(StoredHostProfile {
        host_id: HostId(record[0]),
        bonded: record[1] != 0,
        keyboard_cccd_enabled: record[2] != 0,
        mouse_cccd_enabled: record[3] != 0,
        consumer_cccd_enabled: record[4] != 0,
        keyboard_output_cccd_enabled: record[5] != 0,
        name,
        bond: decode_bond(&record[40..40 + STORED_BOND_LEN])?,
        mapping: decode_destination_mapping(&record[88..120])?,
    })
}

fn encode_bond(bond: Option<StoredBond>, out: &mut [u8]) -> Result<(), StorageError> {
    out.fill(0);
    let Some(bond) = bond else {
        return Ok(());
    };
    out[0] = 1;
    out[1..7].copy_from_slice(&bond.peer_address);
    out[7] = bool_byte(bond.peer_irk.is_some());
    if let Some(irk) = bond.peer_irk {
        out[8..24].copy_from_slice(&irk);
    }
    out[24..40].copy_from_slice(&bond.ltk);
    out[40] = bool_byte(bond.is_bonded);
    out[41] = bond.security_level as u8;
    out[42] = bond.peer_address_kind as u8;
    Ok(())
}

fn decode_bond(record: &[u8]) -> Result<Option<StoredBond>, StorageError> {
    if record.first().copied().unwrap_or(0) == 0 {
        return Ok(None);
    }

    let security_level = match record[41] {
        0 => StoredSecurityLevel::NoEncryption,
        1 => StoredSecurityLevel::Encrypted,
        2 => StoredSecurityLevel::EncryptedAuthenticated,
        _ => return Err(StorageError::InvalidLength),
    };
    let peer_address_kind = match record[42] {
        0 => StoredAddressKind::Public,
        1 => StoredAddressKind::Random,
        _ => return Err(StorageError::InvalidLength),
    };

    let mut peer_address = [0u8; 6];
    peer_address.copy_from_slice(&record[1..7]);
    let peer_irk = if record[7] == 0 {
        None
    } else {
        let mut irk = [0u8; 16];
        irk.copy_from_slice(&record[8..24]);
        Some(irk)
    };
    let mut ltk = [0u8; 16];
    ltk.copy_from_slice(&record[24..40]);

    Ok(Some(StoredBond {
        peer_address,
        peer_address_kind,
        peer_irk,
        ltk,
        is_bonded: record[40] != 0,
        security_level,
    }))
}

const fn storage_body_len(host_count: usize) -> usize {
    STORAGE_BODY_PREFIX_LEN + host_count * STORED_HOST_RECORD_LEN
}

const fn body_len_is_valid(body_len: usize) -> bool {
    body_len >= STORAGE_BODY_PREFIX_LEN
        && body_len <= storage_body_len(STORED_HOSTS_MAX)
        && STORAGE_HEADER_LEN + body_len <= STORAGE_IMAGE_LEN
}

fn crc32_without_header_crc(image: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for (index, byte) in image.iter().copied().enumerate() {
        if (12..16).contains(&index) {
            continue;
        }
        crc ^= byte as u32;
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xedb8_8320 & mask);
        }
    }
    !crc
}

const fn bool_byte(value: bool) -> u8 {
    if value { 1 } else { 0 }
}

const fn is_aligned(value: usize, align: usize) -> bool {
    align != 0 && value.is_multiple_of(align)
}

fn write_u16(out: &mut [u8], value: u16) {
    out.copy_from_slice(&value.to_le_bytes());
}

fn write_u32(out: &mut [u8], value: u32) {
    out.copy_from_slice(&value.to_le_bytes());
}

fn read_u16(bytes: &[u8]) -> u16 {
    u16::from_le_bytes([bytes[0], bytes[1]])
}

fn read_u32(bytes: &[u8]) -> u32 {
    u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
}

fn write_u64(out: &mut [u8], value: u64) {
    out.copy_from_slice(&value.to_le_bytes());
}

fn read_u64(bytes: &[u8]) -> u64 {
    u64::from_le_bytes([
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
    ])
}

fn generation_is_newer_or_equal(left: u32, right: u32) -> bool {
    left.wrapping_sub(right) < 0x8000_0000
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::convert::Infallible;
    use embedded_storage::nor_flash::{
        ErrorType, NorFlash, NorFlashErrorKind, ReadNorFlash, check_erase, check_read, check_write,
    };

    #[derive(Clone)]
    struct TestBackend {
        slot_a: [u8; STORAGE_IMAGE_LEN],
        slot_b: [u8; STORAGE_IMAGE_LEN],
    }

    impl TestBackend {
        fn empty() -> Self {
            Self {
                slot_a: [0; STORAGE_IMAGE_LEN],
                slot_b: [0; STORAGE_IMAGE_LEN],
            }
        }
    }

    impl StorageSlotBackend for TestBackend {
        fn slot(&self, index: StorageSlotIndex) -> &[u8; STORAGE_IMAGE_LEN] {
            match index {
                StorageSlotIndex::A => &self.slot_a,
                StorageSlotIndex::B => &self.slot_b,
            }
        }

        fn write_slot(
            &mut self,
            index: StorageSlotIndex,
            image: [u8; STORAGE_IMAGE_LEN],
        ) -> Result<(), StorageError> {
            match index {
                StorageSlotIndex::A => self.slot_a = image,
                StorageSlotIndex::B => self.slot_b = image,
            }
            Ok(())
        }
    }

    #[test]
    fn fixed_name_rejects_names_that_do_not_fit() {
        let too_long = "012345678901234567890123456789012";

        assert!(FixedName::from_ascii(too_long).is_none());
    }

    #[test]
    fn storage_image_round_trips_profiles_cccd_and_last_active_host() {
        let mut state = StorageState::new(42);
        state.last_active_host = Some(HostId(1));
        state
            .push_host(StoredHostProfile {
                host_id: HostId(1),
                bonded: true,
                keyboard_cccd_enabled: true,
                mouse_cccd_enabled: false,
                consumer_cccd_enabled: true,
                keyboard_output_cccd_enabled: true,
                name: FixedName::from_ascii("laptop").unwrap(),
                bond: None,
                mapping: DestinationMappingSettings::DEFAULT,
            })
            .unwrap();

        let image = encode_storage_image(&state).unwrap();
        let decoded = decode_storage_image(&image).unwrap();

        assert_eq!(decoded, state);
        assert_eq!(&image[0..4], &STORAGE_MAGIC);
    }

    #[test]
    fn persistence_verifies_durable_profile_projection_not_live_connection_state() {
        let mut backend = TestBackend::empty();
        let mut state = StorageState::new(1);
        let profile_id = state
            .input_profiles
            .observe(InputIdentity::from_port_path(1, 2, &[3]), 10)
            .unwrap();
        assert!(state.input_profiles.get(profile_id).unwrap().connected);

        persist_storage_state(&mut backend, &state).unwrap();

        let restored = restore_latest_storage_state(&backend).unwrap();
        assert!(!restored.input_profiles.get(profile_id).unwrap().connected);
    }

    #[cfg(feature = "dual-s3-wired")]
    #[test]
    fn storage_image_round_trips_output_and_mirror_independently() {
        let mut state = StorageState::new(43);
        state.presentation = StoredPresentationConfig {
            output_target: StoredOutputTarget::Ble(HostSlot::try_from(3).unwrap()),
            wired_ble_host: Some(HostSlot::try_from(1).unwrap()),
            mirror_target: Some(StoredMirrorTarget(
                crate::output_target::MirrorStableId::new(
                    0x046d,
                    0xc547,
                    Some(0x1122_3344),
                    0x5566_7788,
                    &[1, 3],
                )
                .unwrap(),
            )),
        };

        let decoded = decode_storage_image(&encode_storage_image(&state).unwrap()).unwrap();

        assert_eq!(decoded.presentation, state.presentation);
        assert_eq!(
            decoded.presentation.output_target.as_output_target(),
            crate::output_target::OutputTarget::Ble(HostId(3))
        );
    }

    #[test]
    fn storage_image_round_trips_global_and_input_settings() {
        let mut state = StorageState::new(8);
        state.global_settings.auto_reconnect = false;
        state.global_settings.switch_release_delay_ms = 125;
        state.global_settings.log_level = 3;
        let id = state
            .input_profiles
            .observe(InputIdentity::from_port_path(0x1234, 0xabcd, &[2]), 42)
            .unwrap();
        let settings = &mut state.input_profiles.get_mut(id).unwrap().settings;
        settings.physical_layout = PhysicalKeyboardLayout::JapaneseJis;
        settings.mouse_sensitivity_percent = 175;
        settings.consumer_corrections[0] = ConsumerRemap {
            from: crate::input::ConsumerUsage(0x0e9),
            to: crate::input::ConsumerUsage(0x0ea),
        };
        settings.target_switch_shortcut = crate::settings::KeyboardShortcut::new(
            crate::input::ModifierState::LEFT_CTRL,
            crate::input::KeyUsage(0x0e),
        )
        .unwrap();
        state.input_profiles.disconnect(id, 43).unwrap();

        assert_eq!(
            decode_storage_image(&encode_storage_image(&state).unwrap()),
            Ok(state)
        );
    }

    #[test]
    fn disabled_shortcut_round_trips_as_disabled() {
        let mut state = StorageState::new(1);
        let id = state
            .input_profiles
            .observe(InputIdentity::from_port_path(1, 2, &[3]), 1)
            .unwrap();
        state.input_profiles.disconnect(id, 2).unwrap();
        let image = encode_storage_image(&state).unwrap();
        let decoded = decode_storage_image(&image).unwrap();
        assert_eq!(
            decoded
                .input_profiles
                .get(id)
                .unwrap()
                .settings
                .target_switch_shortcut,
            crate::settings::KeyboardShortcut::DISABLED
        );
    }

    #[test]
    fn storage_image_round_trips_bond_payload() {
        let mut state = StorageState::new(7);
        state.wired_mapping.platform = HostPlatform::Linux;
        state
            .push_host(StoredHostProfile {
                host_id: HostId(1),
                bonded: true,
                keyboard_cccd_enabled: true,
                mouse_cccd_enabled: true,
                consumer_cccd_enabled: false,
                keyboard_output_cccd_enabled: false,
                name: FixedName::from_ascii("desktop").unwrap(),
                bond: Some(StoredBond {
                    peer_address: [1, 2, 3, 4, 5, 6],
                    peer_address_kind: StoredAddressKind::Random,
                    peer_irk: Some([0x11; 16]),
                    ltk: [0x22; 16],
                    is_bonded: true,
                    security_level: StoredSecurityLevel::EncryptedAuthenticated,
                }),
                mapping: DestinationMappingSettings {
                    platform: HostPlatform::MacOs,
                    keyboard_layout: HostKeyboardLayout::Us,
                    modifier_preset: ModifierPreset::MacPhysicalPositions,
                    key_remaps: [
                        KeyRemap {
                            from: crate::input::KeyUsage(4),
                            to: crate::input::KeyUsage(5),
                        },
                        KeyRemap::DISABLED,
                        KeyRemap::DISABLED,
                        KeyRemap::DISABLED,
                    ],
                    consumer_remaps: [
                        ConsumerRemap {
                            from: crate::input::ConsumerUsage(0xe9),
                            to: crate::input::ConsumerUsage(0xea),
                        },
                        ConsumerRemap::DISABLED,
                    ],
                    chord_remaps: [
                        ChordRemap {
                            from: KeyChord {
                                modifiers: crate::input::ModifierState::LEFT_CTRL,
                                key: crate::input::KeyUsage(0x06),
                            },
                            to: KeyChord {
                                modifiers: crate::input::ModifierState::LEFT_GUI,
                                key: crate::input::KeyUsage(0x06),
                            },
                        },
                        ChordRemap::DISABLED,
                    ],
                },
            })
            .unwrap();

        let image = encode_storage_image(&state).unwrap();
        let decoded = decode_storage_image(&image).unwrap();

        assert_eq!(decoded, state);
    }

    #[test]
    fn storage_image_rejects_bad_crc32() {
        let state = StorageState::new(1);
        let mut image = encode_storage_image(&state).unwrap();
        image[17] ^= 0x55;

        assert_eq!(decode_storage_image(&image), Err(StorageError::CrcMismatch));
    }

    #[test]
    fn storage_image_rejects_unsupported_version() {
        let state = StorageState::new(1);
        let mut image = encode_storage_image(&state).unwrap();
        image[4] = 0xff;

        assert_eq!(
            decode_storage_image(&image),
            Err(StorageError::UnsupportedVersion)
        );
    }

    #[test]
    fn storage_slot_selection_chooses_newest_valid_generation() {
        let old = encode_storage_image(&StorageState::new(1)).unwrap();
        let new = encode_storage_image(&StorageState::new(2)).unwrap();

        let selected = select_newest_valid_storage_image(&old, &new).unwrap();

        assert_eq!(selected.index, StorageSlotIndex::B);
        assert_eq!(selected.state.generation, 2);
    }

    #[test]
    fn storage_slot_generation_order_survives_wrap() {
        let before_wrap = encode_storage_image(&StorageState::new(u32::MAX)).unwrap();
        let after_wrap = encode_storage_image(&StorageState::new(0)).unwrap();
        let selected = select_newest_valid_storage_image(&before_wrap, &after_wrap).unwrap();
        assert_eq!(selected.index, StorageSlotIndex::B);
        assert_eq!(selected.state.generation, 0);
    }

    #[test]
    fn storage_slot_selection_ignores_invalid_newer_slot() {
        let old = encode_storage_image(&StorageState::new(1)).unwrap();
        let mut new = encode_storage_image(&StorageState::new(2)).unwrap();
        new[17] ^= 0xaa;

        let selected = select_newest_valid_storage_image(&old, &new).unwrap();

        assert_eq!(selected.index, StorageSlotIndex::A);
        assert_eq!(selected.state.generation, 1);
    }

    #[test]
    fn storage_state_enforces_host_capacity() {
        let mut state = StorageState::new(1);
        for index in 0..STORED_HOSTS_MAX {
            let mut host = StoredHostProfile::empty();
            host.host_id = HostId((index + 1) as u8);
            state.push_host(host).unwrap();
        }

        assert_eq!(
            state.push_host(StoredHostProfile::empty()),
            Err(StorageError::HostCapacity)
        );
    }

    #[test]
    fn storage_state_rejects_duplicate_host_id() {
        let mut state = StorageState::new(1);
        let mut first = StoredHostProfile::empty();
        first.host_id = HostId(1);
        let mut second = StoredHostProfile::empty();
        second.host_id = HostId(1);
        state.push_host(first).unwrap();
        state.push_host(second).unwrap();

        assert_eq!(state.validate(), Err(StorageError::DuplicateHostId));
        assert_eq!(
            encode_storage_image(&state),
            Err(StorageError::DuplicateHostId)
        );
    }

    #[test]
    fn storage_state_rejects_active_host_that_is_not_saved() {
        let mut state = StorageState::new(1);
        let mut host = StoredHostProfile::empty();
        host.host_id = HostId(1);
        state.push_host(host).unwrap();
        state.last_active_host = Some(HostId(2));

        assert_eq!(state.validate(), Err(StorageError::ActiveHostMissing));
        assert_eq!(
            persist_storage_state(&mut TestBackend::empty(), &state),
            Err(StorageError::ActiveHostMissing)
        );
    }

    #[test]
    fn storage_state_rejects_invalid_zero_host_id() {
        let mut state = StorageState::new(1);
        state.push_host(StoredHostProfile::empty()).unwrap();

        assert_eq!(state.validate(), Err(StorageError::InvalidHostId));
    }

    #[test]
    fn decode_rejects_duplicate_host_id_records() {
        let mut state = StorageState::new(2);
        let mut first = StoredHostProfile::empty();
        first.host_id = HostId(1);
        state.push_host(first).unwrap();
        let mut image = encode_storage_image(&state).unwrap();

        let duplicate = first;
        let offset = STORAGE_HEADER_LEN + STORAGE_BODY_PREFIX_LEN + STORED_HOST_RECORD_LEN;
        encode_host_record(
            duplicate,
            &mut image[offset..offset + STORED_HOST_RECORD_LEN],
        )
        .unwrap();
        image[16] = 2;
        write_u16(&mut image[6..8], storage_body_len(2) as u16);
        let crc32 = crc32_without_header_crc(&image[..STORAGE_HEADER_LEN + storage_body_len(2)]);
        write_u32(&mut image[12..16], crc32);

        assert_eq!(
            decode_storage_image(&image),
            Err(StorageError::DuplicateHostId)
        );
    }

    #[test]
    fn storage_image_rejects_invalid_body_length() {
        let state = StorageState::new(1);
        let mut image = encode_storage_image(&state).unwrap();
        write_u16(&mut image[6..8], 7);

        assert_eq!(
            decode_storage_image(&image),
            Err(StorageError::InvalidLength)
        );
    }

    #[test]
    fn storage_image_rejects_host_count_body_length_mismatch() {
        let mut state = StorageState::new(1);
        let mut host = StoredHostProfile::empty();
        host.host_id = HostId(1);
        state.push_host(host).unwrap();
        let mut image = encode_storage_image(&state).unwrap();
        write_u16(&mut image[6..8], storage_body_len(0) as u16);
        let crc32 = crc32_without_header_crc(&image[..STORAGE_HEADER_LEN + storage_body_len(0)]);
        write_u32(&mut image[12..16], crc32);

        assert_eq!(
            decode_storage_image(&image),
            Err(StorageError::InvalidLength)
        );
    }

    #[test]
    fn storage_slot_selection_ignores_partially_written_newer_slot() {
        let old = encode_storage_image(&StorageState::new(1)).unwrap();
        let mut new = encode_storage_image(&StorageState::new(2)).unwrap();
        let body_len = read_u16(&new[6..8]) as usize;
        new[STORAGE_HEADER_LEN + body_len - 1] ^= 0x5a;

        let selected = select_newest_valid_storage_image(&old, &new).unwrap();

        assert_eq!(selected.index, StorageSlotIndex::A);
        assert_eq!(selected.state.generation, 1);
    }

    #[test]
    fn persist_storage_state_writes_slot_a_first_when_both_slots_are_invalid() {
        let mut backend = TestBackend::empty();
        let state = StorageState::new(7);

        let result = persist_storage_state(&mut backend, &state).unwrap();

        assert_eq!(result.index, StorageSlotIndex::A);
        assert_eq!(
            decode_storage_image(backend.slot(StorageSlotIndex::A)).unwrap(),
            state
        );
        assert_eq!(
            decode_storage_image(backend.slot(StorageSlotIndex::B)),
            Err(StorageError::InvalidMagic)
        );
    }

    #[test]
    fn persist_storage_state_alternates_away_from_newest_valid_slot() {
        let mut backend = TestBackend::empty();
        persist_storage_state(&mut backend, &StorageState::new(1)).unwrap();

        let result = persist_storage_state(&mut backend, &StorageState::new(2)).unwrap();

        assert_eq!(result.index, StorageSlotIndex::B);
        assert_eq!(
            decode_storage_image(backend.slot(StorageSlotIndex::A))
                .unwrap()
                .generation,
            1
        );
        assert_eq!(
            decode_storage_image(backend.slot(StorageSlotIndex::B))
                .unwrap()
                .generation,
            2
        );
    }

    #[test]
    fn restore_latest_storage_state_returns_newest_valid_generation() {
        let mut backend = TestBackend::empty();
        persist_storage_state(&mut backend, &StorageState::new(11)).unwrap();
        persist_storage_state(&mut backend, &StorageState::new(12)).unwrap();

        let restored = restore_latest_storage_state(&backend).unwrap();

        assert_eq!(restored.generation, 12);
    }

    #[test]
    fn storage_persistence_writes_only_after_debounce_deadline() {
        let mut backend = CountingBackend::empty();
        let mut persistence = StoragePersistence::new(100, 1_000);
        persistence.stage(StorageState::new(1), StoragePersistPriority::Normal, 1_000);

        assert_eq!(persistence.persist_due(&mut backend, 1_099), Ok(None));
        assert_eq!(backend.write_count, 0);

        let result = persistence
            .persist_due(&mut backend, 1_100)
            .unwrap()
            .unwrap();

        assert_eq!(result.index, StorageSlotIndex::A);
        assert_eq!(result.state.generation, 1);
        assert_eq!(backend.write_count, 1);
    }

    #[test]
    fn storage_persistence_coalesces_multiple_snapshots_before_write() {
        let mut backend = CountingBackend::empty();
        let mut persistence = StoragePersistence::new(100, 1_000);
        persistence.stage(StorageState::new(1), StoragePersistPriority::Normal, 1_000);
        persistence.stage(StorageState::new(2), StoragePersistPriority::Normal, 1_050);
        persistence.stage(StorageState::new(3), StoragePersistPriority::Normal, 1_075);

        assert_eq!(persistence.persist_due(&mut backend, 1_174), Ok(None));
        let result = persistence
            .persist_due(&mut backend, 1_175)
            .unwrap()
            .unwrap();

        assert_eq!(result.state.generation, 3);
        assert_eq!(backend.write_count, 1);
        assert_eq!(
            restore_latest_storage_state(&backend).unwrap().generation,
            3
        );
    }

    #[test]
    fn quiesce_snapshot_replaces_pending_state_and_is_due_immediately() {
        let mut persistence = StoragePersistence::new(1_000, 5_000);
        persistence.stage(StorageState::new(1), StoragePersistPriority::Normal, 0);

        persistence.stage_quiesce_snapshot(StorageState::new(2), 100);

        assert_eq!(
            persistence.pending_priority(),
            Some(StoragePersistPriority::Critical)
        );
        let mut backend = CountingBackend::empty();
        let result = persistence.persist_due(&mut backend, 100).unwrap().unwrap();
        assert_eq!(result.state.generation, 2);
    }

    #[test]
    fn storage_persistence_flush_writes_pending_snapshot_immediately() {
        let mut backend = CountingBackend::empty();
        let mut persistence = StoragePersistence::new(10_000, 60_000);
        persistence.stage(StorageState::new(7), StoragePersistPriority::Lazy, 1);

        let result = persistence.flush(&mut backend).unwrap().unwrap();

        assert_eq!(result.state.generation, 7);
        assert_eq!(backend.write_count, 1);
        assert_eq!(persistence.flush(&mut backend), Ok(None));
    }

    #[test]
    fn critical_persistence_is_due_immediately() {
        let mut backend = CountingBackend::empty();
        let mut persistence = StoragePersistence::new(100, 1_000);
        persistence.stage(
            StorageState::new(5),
            StoragePersistPriority::Critical,
            1_000,
        );

        let result = persistence
            .persist_due(&mut backend, 1_000)
            .unwrap()
            .unwrap();

        assert_eq!(result.state.generation, 5);
        assert_eq!(backend.write_count, 1);
    }

    #[test]
    fn newer_lazy_snapshot_keeps_older_critical_urgency() {
        let mut backend = CountingBackend::empty();
        let mut persistence = StoragePersistence::new(100, 1_000);
        persistence.stage(
            StorageState::new(5),
            StoragePersistPriority::Critical,
            1_000,
        );
        persistence.stage(StorageState::new(6), StoragePersistPriority::Lazy, 1_010);

        assert_eq!(
            persistence.pending_priority(),
            Some(StoragePersistPriority::Critical)
        );

        let result = persistence
            .persist_due(&mut backend, 1_010)
            .unwrap()
            .unwrap();

        assert_eq!(result.state.generation, 6);
        assert_eq!(backend.write_count, 1);
    }

    #[test]
    fn flash_write_failure_keeps_critical_pending() {
        let mut backend = FailOnceBackend::new();
        let mut persistence = StoragePersistence::new(100, 1_000);
        persistence.stage(
            StorageState::new(9),
            StoragePersistPriority::Critical,
            1_000,
        );

        let first = persistence.persist_due(&mut backend, 1_000);
        assert_eq!(first, Err(StorageError::FlashWrite));
        assert!(persistence.is_pending());
        assert_eq!(
            persistence.pending_priority(),
            Some(StoragePersistPriority::Critical)
        );
        assert_eq!(
            persistence.effective_health(StorageHealth::Persistent),
            StorageHealth::Degraded
        );

        let retried = persistence
            .persist_due(&mut backend, 2_000)
            .unwrap()
            .unwrap();
        assert_eq!(retried.state.generation, 9);
        assert_eq!(backend.write_count, 2);
        assert!(!persistence.is_pending());
        assert_eq!(
            persistence.effective_health(StorageHealth::Persistent),
            StorageHealth::Persistent
        );
    }

    #[test]
    fn persistent_failure_uses_backoff_then_suspends_until_new_snapshot() {
        let mut backend = AlwaysFailBackend::new();
        let mut persistence = StoragePersistence::new(100, 1_000);
        persistence.stage(
            StorageState::new(9),
            StoragePersistPriority::Critical,
            1_000,
        );

        let mut now = 1_000;
        for failure in 1..=STORAGE_RETRY_FAILURE_LIMIT {
            assert_eq!(
                persistence.persist_due(&mut backend, now),
                Err(StorageError::FlashWrite)
            );
            assert_eq!(persistence.consecutive_failures(), failure);
            if failure < STORAGE_RETRY_FAILURE_LIMIT {
                let delay = STORAGE_RETRY_BASE_MS
                    .saturating_mul(1 << u32::from(failure - 1))
                    .min(STORAGE_RETRY_MAX_MS);
                assert_eq!(persistence.remaining_ms(now), Some(delay));
                assert_eq!(persistence.persist_due(&mut backend, now), Ok(None));
                now = now.saturating_add(delay);
            }
        }
        assert!(persistence.retry_suspended());
        let policy = StorageTaskPolicy {
            active_ble_retry_ms: 250,
            critical_force_quiesce_ms: 2_000,
        };
        assert_eq!(
            policy.evaluate(&persistence, now.saturating_add(1_000_000), 0),
            StorageTaskAction::AwaitCommand
        );

        persistence.stage(StorageState::new(10), StoragePersistPriority::Critical, now);
        assert!(!persistence.retry_suspended());
        assert_eq!(persistence.consecutive_failures(), 0);
    }

    #[test]
    fn read_back_mismatch_is_rejected_and_previous_slot_remains_selected() {
        let mut backend = CorruptingBackend::new();
        let old = StorageState::new(1);
        backend
            .inner
            .write_slot(StorageSlotIndex::A, encode_storage_image(&old).unwrap())
            .unwrap();

        assert_eq!(
            persist_storage_state(&mut backend, &StorageState::new(2)),
            Err(StorageError::FlashVerify)
        );
        assert_eq!(restore_latest_storage_state(&backend), Some(old));
    }

    #[test]
    fn storage_task_policy_waits_for_command_without_pending_snapshot() {
        let persistence = StoragePersistence::new(100, 1_000);
        let policy = StorageTaskPolicy {
            active_ble_retry_ms: 250,
            critical_force_quiesce_ms: 2_000,
        };

        assert_eq!(
            policy.evaluate(&persistence, 1_000, 0),
            StorageTaskAction::AwaitCommand
        );
    }

    #[test]
    fn storage_task_policy_waits_for_pending_deadline() {
        let mut persistence = StoragePersistence::new(100, 1_000);
        let policy = StorageTaskPolicy {
            active_ble_retry_ms: 250,
            critical_force_quiesce_ms: 2_000,
        };
        persistence.stage(StorageState::new(1), StoragePersistPriority::Normal, 1_000);

        assert_eq!(
            policy.evaluate(&persistence, 1_050, 0),
            StorageTaskAction::WaitForDeadline { delay_ms: 50 }
        );
    }

    #[test]
    fn storage_task_policy_quiesces_due_snapshot_when_ble_is_idle() {
        let mut persistence = StoragePersistence::new(100, 1_000);
        let policy = StorageTaskPolicy {
            active_ble_retry_ms: 250,
            critical_force_quiesce_ms: 2_000,
        };
        persistence.stage(StorageState::new(1), StoragePersistPriority::Normal, 1_000);

        assert_eq!(
            policy.evaluate(&persistence, 1_100, 0),
            StorageTaskAction::QuiesceAndPersist { forced: false }
        );
    }

    #[test]
    fn storage_task_policy_defers_noncritical_due_snapshot_while_ble_is_active() {
        let mut persistence = StoragePersistence::new(100, 1_000);
        let policy = StorageTaskPolicy {
            active_ble_retry_ms: 250,
            critical_force_quiesce_ms: 2_000,
        };
        persistence.stage(StorageState::new(1), StoragePersistPriority::Normal, 1_000);

        assert_eq!(
            policy.evaluate(&persistence, 1_100, 1),
            StorageTaskAction::DeferForActiveBle { delay_ms: 250 }
        );
    }

    #[test]
    fn storage_task_policy_forces_quiesce_for_overdue_critical_snapshot() {
        let mut persistence = StoragePersistence::new(100, 1_000);
        let policy = StorageTaskPolicy {
            active_ble_retry_ms: 250,
            critical_force_quiesce_ms: 2_000,
        };
        persistence.stage(
            StorageState::new(1),
            StoragePersistPriority::Critical,
            1_000,
        );

        assert_eq!(
            policy.evaluate(&persistence, 3_000, 1),
            StorageTaskAction::QuiesceAndPersist { forced: true }
        );
    }

    #[test]
    fn quiesced_persist_completion_releases_runtime_before_reporting_success() {
        let actions = QuiescedPersistCompletion::new(None, true).collect::<heapless::Vec<_, 3>>();

        assert_eq!(
            actions.as_slice(),
            [
                QuiescedPersistCompletionAction::ReleaseQuiesce,
                QuiescedPersistCompletionAction::ReportFlashWrite { success: true },
            ]
        );
    }

    #[test]
    fn quiesced_persist_completion_reports_health_only_after_release() {
        let actions = QuiescedPersistCompletion::new(Some(StorageHealth::Degraded), false)
            .collect::<heapless::Vec<_, 3>>();

        assert_eq!(
            actions.as_slice(),
            [
                QuiescedPersistCompletionAction::ReleaseQuiesce,
                QuiescedPersistCompletionAction::ReportStorageHealth(StorageHealth::Degraded),
                QuiescedPersistCompletionAction::ReportFlashWrite { success: false },
            ]
        );
    }

    #[test]
    fn flash_layout_places_two_erase_aligned_storage_slots() {
        let layout = StorageFlashLayout::new(0x10000);

        assert_eq!(layout.len(), STORAGE_FLASH_LEN as u32);
        assert_eq!(
            layout.records_per_slot(),
            STORAGE_FLASH_RECORDS_PER_SLOT as u32
        );
        assert_eq!(layout.slot_offset(StorageSlotIndex::A), 0x10000);
        assert_eq!(
            layout.slot_offset(StorageSlotIndex::B),
            0x10000 + STORAGE_FLASH_SLOT_SIZE as u32
        );
    }

    #[test]
    fn nor_flash_backend_restores_latest_slot_and_persists_to_other_slot() {
        let layout = StorageFlashLayout::new(0);
        let mut flash = TestNorFlash::<{ STORAGE_FLASH_LEN }>::new();
        let old = encode_storage_image(&StorageState::new(1)).unwrap();
        let new = encode_storage_image(&StorageState::new(2)).unwrap();
        flash.seed(layout.slot_offset(StorageSlotIndex::A), &old);
        flash.seed(layout.slot_offset(StorageSlotIndex::B), &new);

        let mut backend = NorFlashStorageBackend::new(flash, layout).unwrap();
        assert_eq!(
            restore_latest_storage_state(&backend).unwrap().generation,
            2
        );

        let result = persist_storage_state(&mut backend, &StorageState::new(3)).unwrap();
        assert_eq!(result.index, StorageSlotIndex::A);
        assert_eq!(
            decode_storage_image(backend.slot(StorageSlotIndex::A))
                .unwrap()
                .generation,
            3
        );

        let flash = backend.release();
        assert_eq!(flash.erase_calls, 0);
        assert_eq!(flash.write_calls, 1);
        assert_eq!(flash.last_erased, None);
        assert_eq!(
            flash.last_written,
            Some((STORAGE_IMAGE_LEN as u32, STORAGE_IMAGE_LEN))
        );
    }

    #[test]
    fn nor_flash_backend_restores_latest_record_within_each_sector() {
        let layout = StorageFlashLayout::new(0);
        let mut flash = TestNorFlash::<{ STORAGE_FLASH_LEN }>::new();
        let a1 = encode_storage_image(&StorageState::new(1)).unwrap();
        let a3 = encode_storage_image(&StorageState::new(3)).unwrap();
        let b2 = encode_storage_image(&StorageState::new(2)).unwrap();
        flash.seed(layout.record_offset(StorageSlotIndex::A, 0), &a1);
        flash.seed(layout.record_offset(StorageSlotIndex::A, 1), &a3);
        flash.seed(layout.record_offset(StorageSlotIndex::B, 0), &b2);

        let backend = NorFlashStorageBackend::new(flash, layout).unwrap();
        assert_eq!(
            decode_storage_image(backend.slot(StorageSlotIndex::A))
                .unwrap()
                .generation,
            3
        );
        assert_eq!(
            restore_latest_storage_state(&backend).unwrap().generation,
            3
        );
    }

    #[test]
    fn nor_flash_backend_erases_sector_only_when_journal_slot_is_full() {
        let layout = StorageFlashLayout::new(0);
        let mut flash = TestNorFlash::<{ STORAGE_FLASH_LEN }>::new();
        for record_index in 0..STORAGE_FLASH_RECORDS_PER_SLOT as u32 {
            let generation = record_index + 1;
            let image = encode_storage_image(&StorageState::new(generation)).unwrap();
            flash.seed(
                layout.record_offset(StorageSlotIndex::A, record_index),
                &image,
            );
        }
        let b_latest = encode_storage_image(&StorageState::new(100)).unwrap();
        flash.seed(layout.record_offset(StorageSlotIndex::B, 0), &b_latest);

        let mut backend = NorFlashStorageBackend::new(flash, layout).unwrap();
        let result = persist_storage_state(&mut backend, &StorageState::new(101)).unwrap();
        assert_eq!(result.index, StorageSlotIndex::A);
        assert_eq!(
            decode_storage_image(backend.slot(StorageSlotIndex::A))
                .unwrap()
                .generation,
            101
        );

        let flash = backend.release();
        assert_eq!(flash.erase_calls, 1);
        assert_eq!(flash.write_calls, 1);
        assert_eq!(flash.last_erased, Some((0, STORAGE_FLASH_SLOT_SIZE as u32)));
        assert_eq!(flash.last_written, Some((0, STORAGE_IMAGE_LEN)));
    }

    #[test]
    fn nor_flash_backend_factory_reset_erases_both_journal_slots() {
        let layout = StorageFlashLayout::new(0);
        let flash = TestNorFlash::<{ STORAGE_FLASH_LEN }>::new();
        let mut backend = NorFlashStorageBackend::new(flash, layout).unwrap();
        persist_storage_state(&mut backend, &StorageState::new(1)).unwrap();

        backend.erase_all().unwrap();

        assert_eq!(restore_latest_storage_state(&backend), None);
        assert_eq!(
            backend.slot(StorageSlotIndex::A),
            &[0xff; STORAGE_IMAGE_LEN]
        );
        assert_eq!(
            backend.slot(StorageSlotIndex::B),
            &[0xff; STORAGE_IMAGE_LEN]
        );
        let flash = backend.release();
        assert_eq!(flash.last_erased, Some((0, STORAGE_FLASH_LEN as u32)));
    }

    #[test]
    fn nor_flash_backend_skips_a_record_that_failed_verification() {
        let layout = StorageFlashLayout::new(0);
        let mut flash = TestNorFlash::<{ STORAGE_FLASH_LEN }>::new();
        flash.corrupt_next_write = true;
        let mut backend = NorFlashStorageBackend::new(flash, layout).unwrap();
        let state = StorageState::new(1);

        assert_eq!(
            persist_storage_state(&mut backend, &state),
            Err(StorageError::FlashVerify)
        );
        persist_storage_state(&mut backend, &state).unwrap();

        let flash = backend.release();
        assert_eq!(
            flash.last_written,
            Some((STORAGE_IMAGE_LEN as u32, STORAGE_IMAGE_LEN))
        );
    }

    #[test]
    fn storage_health_distinguishes_retrying_flash_from_healthy_flash() {
        assert!(StorageHealth::Persistent.allows_persistent_mutation());
        assert!(StorageHealth::VolatileTest.allows_persistent_mutation());
        assert!(!StorageHealth::Degraded.allows_persistent_mutation());
        assert!(!StorageHealth::Unavailable.allows_persistent_mutation());
        assert_eq!(StorageHealth::from_byte(4), Some(StorageHealth::Degraded));
    }

    #[test]
    fn nor_flash_backend_rejects_layout_that_does_not_fit_flash() {
        let layout = StorageFlashLayout::new(0);
        let flash = TestNorFlash::<{ STORAGE_FLASH_LEN - 1 }>::new();

        assert!(matches!(
            NorFlashStorageBackend::new(flash, layout),
            Err(StorageError::FlashLayout)
        ));
    }

    #[derive(Clone)]
    struct TestNorFlash<const SIZE: usize> {
        bytes: [u8; SIZE],
        erase_calls: usize,
        write_calls: usize,
        last_erased: Option<(u32, u32)>,
        last_written: Option<(u32, usize)>,
        corrupt_next_write: bool,
    }

    impl<const SIZE: usize> TestNorFlash<SIZE> {
        fn new() -> Self {
            Self {
                bytes: [0xff; SIZE],
                erase_calls: 0,
                write_calls: 0,
                last_erased: None,
                last_written: None,
                corrupt_next_write: false,
            }
        }

        fn seed(&mut self, offset: u32, bytes: &[u8]) {
            let offset = offset as usize;
            self.bytes[offset..offset + bytes.len()].copy_from_slice(bytes);
        }
    }

    impl<const SIZE: usize> ErrorType for TestNorFlash<SIZE> {
        type Error = Infallible;
    }

    impl<const SIZE: usize> ReadNorFlash for TestNorFlash<SIZE> {
        const READ_SIZE: usize = 1;

        fn read(&mut self, offset: u32, bytes: &mut [u8]) -> Result<(), Self::Error> {
            check_read(self, offset, bytes.len()).map_err(infallible_flash_error)?;
            let offset = offset as usize;
            bytes.copy_from_slice(&self.bytes[offset..offset + bytes.len()]);
            Ok(())
        }

        fn capacity(&self) -> usize {
            SIZE
        }
    }

    impl<const SIZE: usize> NorFlash for TestNorFlash<SIZE> {
        const WRITE_SIZE: usize = 4;
        const ERASE_SIZE: usize = STORAGE_FLASH_SLOT_SIZE;

        fn erase(&mut self, from: u32, to: u32) -> Result<(), Self::Error> {
            check_erase(self, from, to).map_err(infallible_flash_error)?;
            self.erase_calls += 1;
            self.last_erased = Some((from, to));
            self.bytes[from as usize..to as usize].fill(0xff);
            Ok(())
        }

        fn write(&mut self, offset: u32, bytes: &[u8]) -> Result<(), Self::Error> {
            check_write(self, offset, bytes.len()).map_err(infallible_flash_error)?;
            self.write_calls += 1;
            self.last_written = Some((offset, bytes.len()));
            let offset = offset as usize;
            self.bytes[offset..offset + bytes.len()].copy_from_slice(bytes);
            if self.corrupt_next_write {
                self.corrupt_next_write = false;
                self.bytes[offset] ^= 0x01;
            }
            Ok(())
        }
    }

    fn infallible_flash_error(_: NorFlashErrorKind) -> Infallible {
        unreachable!("test flash layout should be valid")
    }

    #[derive(Clone)]
    struct CountingBackend {
        inner: TestBackend,
        write_count: usize,
    }

    impl CountingBackend {
        fn empty() -> Self {
            Self {
                inner: TestBackend::empty(),
                write_count: 0,
            }
        }
    }

    impl StorageSlotBackend for CountingBackend {
        fn slot(&self, index: StorageSlotIndex) -> &[u8; STORAGE_IMAGE_LEN] {
            self.inner.slot(index)
        }

        fn write_slot(
            &mut self,
            index: StorageSlotIndex,
            image: [u8; STORAGE_IMAGE_LEN],
        ) -> Result<(), StorageError> {
            self.write_count += 1;
            self.inner.write_slot(index, image)
        }
    }

    #[derive(Clone)]
    struct FailOnceBackend {
        inner: TestBackend,
        fail_next_write: bool,
        write_count: usize,
    }

    #[derive(Clone)]
    struct AlwaysFailBackend {
        inner: TestBackend,
    }

    impl AlwaysFailBackend {
        fn new() -> Self {
            Self {
                inner: TestBackend::empty(),
            }
        }
    }

    impl StorageSlotBackend for AlwaysFailBackend {
        fn slot(&self, index: StorageSlotIndex) -> &[u8; STORAGE_IMAGE_LEN] {
            self.inner.slot(index)
        }

        fn write_slot(
            &mut self,
            _index: StorageSlotIndex,
            _image: [u8; STORAGE_IMAGE_LEN],
        ) -> Result<(), StorageError> {
            Err(StorageError::FlashWrite)
        }
    }

    #[derive(Clone)]
    struct CorruptingBackend {
        inner: TestBackend,
    }

    impl CorruptingBackend {
        fn new() -> Self {
            Self {
                inner: TestBackend::empty(),
            }
        }
    }

    impl StorageSlotBackend for CorruptingBackend {
        fn slot(&self, index: StorageSlotIndex) -> &[u8; STORAGE_IMAGE_LEN] {
            self.inner.slot(index)
        }

        fn write_slot(
            &mut self,
            index: StorageSlotIndex,
            mut image: [u8; STORAGE_IMAGE_LEN],
        ) -> Result<(), StorageError> {
            image[20] ^= 1;
            self.inner.write_slot(index, image)
        }
    }

    impl FailOnceBackend {
        fn new() -> Self {
            Self {
                inner: TestBackend::empty(),
                fail_next_write: true,
                write_count: 0,
            }
        }
    }

    impl StorageSlotBackend for FailOnceBackend {
        fn slot(&self, index: StorageSlotIndex) -> &[u8; STORAGE_IMAGE_LEN] {
            self.inner.slot(index)
        }

        fn write_slot(
            &mut self,
            index: StorageSlotIndex,
            image: [u8; STORAGE_IMAGE_LEN],
        ) -> Result<(), StorageError> {
            self.write_count += 1;
            if self.fail_next_write {
                self.fail_next_write = false;
                return Err(StorageError::FlashWrite);
            }
            self.inner.write_slot(index, image)
        }
    }
}
