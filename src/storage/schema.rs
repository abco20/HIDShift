use crate::ids::{BondGeneration, HOST_SLOT_COUNT, HostId};
use crate::input_profile::InputProfileRegistry;
use crate::key_mapping::DestinationMappingSettings;
use crate::output_target::StoredPresentationConfig;
use crate::settings::GlobalSettings;

pub const MAX_HOST_NAME_LEN: usize = 32;
pub const STORED_HOSTS_MAX: usize = HOST_SLOT_COUNT;
pub const STORAGE_MAGIC: [u8; 4] = *b"E32B";
pub const STORAGE_SCHEMA_VERSION: u16 = 3;
pub(super) const LEGACY_IMAGE_LEN: usize = 1024;
pub const STORAGE_IMAGE_LEN: usize = 2048;
pub const STORAGE_HEADER_LEN: usize = 16;
pub const STORAGE_BODY_PREFIX_LEN: usize = 480;
pub const STORED_INPUT_PROFILE_LEN: usize = 48;
pub const STORED_HOST_RECORD_LEN: usize = 120;
pub const STORED_BOND_LEN: usize = 48;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StoredHostProfile {
    pub host_id: HostId,
    pub bonded: bool,
    pub reconnect_paused: bool,
    pub keyboard_cccd_enabled: bool,
    pub mouse_cccd_enabled: bool,
    pub consumer_cccd_enabled: bool,
    pub keyboard_output_cccd_enabled: bool,
    pub name: FixedName,
    pub bond: Option<StoredBond>,
    pub bond_generation: Option<BondGeneration>,
    pub automatic_name: bool,
    pub mapping: DestinationMappingSettings,
}

impl StoredHostProfile {
    pub const fn empty() -> Self {
        Self {
            host_id: HostId(0),
            bonded: false,
            reconnect_paused: false,
            keyboard_cccd_enabled: false,
            mouse_cccd_enabled: false,
            consumer_cccd_enabled: false,
            keyboard_output_cccd_enabled: false,
            name: FixedName::empty(),
            bond: None,
            bond_generation: None,
            automatic_name: false,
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

    pub(super) fn from_storage_bytes(
        len: usize,
        bytes: [u8; MAX_HOST_NAME_LEN],
    ) -> Result<Self, StorageError> {
        if len > bytes.len() {
            return Err(StorageError::InvalidName);
        }
        Ok(Self {
            len: len as u8,
            bytes,
        })
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes[..self.len as usize]
    }

    pub(super) const fn storage_bytes(&self) -> &[u8; MAX_HOST_NAME_LEN] {
        &self.bytes
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StorageState {
    pub generation: u32,
    pub(crate) last_bond_generation: u32,
    pub last_active_host: Option<HostId>,
    pub global_settings: GlobalSettings,
    pub input_profiles: InputProfileRegistry,
    pub wired_mapping: DestinationMappingSettings,
    pub presentation: StoredPresentationConfig,
    hosts: heapless::Vec<StoredHostProfile, STORED_HOSTS_MAX>,
}

impl StorageState {
    pub fn boot_target(&self) -> crate::output_target::OutputTarget {
        use crate::output_target::OutputTarget;
        if self.global_settings.boot_target != 0 {
            OutputTarget::Ble(HostId(self.global_settings.boot_target))
        } else if self.global_settings.restore_last_target {
            self.presentation.restored_target(self.last_active_host)
        } else {
            OutputTarget::Wired
        }
    }

    pub const fn new(generation: u32) -> Self {
        Self {
            generation,
            last_bond_generation: 0,
            last_active_host: None,
            global_settings: GlobalSettings::DEFAULT,
            input_profiles: InputProfileRegistry::new(),
            wired_mapping: DestinationMappingSettings::DEFAULT,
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

        for (record, host) in self.hosts.iter().copied().enumerate() {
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
            if let Some(generation) = host.bond_generation
                && (generation.get() > self.last_bond_generation
                    || !(host.bonded || host.bond.is_some())
                    || self.hosts[..record]
                        .iter()
                        .any(|previous| previous.bond_generation == Some(generation)))
            {
                return Err(StorageError::InvalidBondGeneration);
            }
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
    InvalidHostFlags,
    InvalidBondGeneration,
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
    StaleGeneration,
    Unavailable,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StorageHeader {
    pub version: u16,
    pub body_len: u16,
    pub generation: u32,
    pub crc32: u32,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::flash::tests::TestBackend;
    use crate::storage::{encode_storage_image, persist_storage_state};

    #[test]
    fn fixed_name_rejects_names_that_do_not_fit() {
        let too_long = "012345678901234567890123456789012";

        assert!(FixedName::from_ascii(too_long).is_none());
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
}
