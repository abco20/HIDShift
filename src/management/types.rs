use super::{MANAGEMENT_HOST_NAME_LEN, ManagementClientSession, ManagementSettingsBatch};
use crate::ble::connection::{BleDisconnectSource, BleDisconnectTx};
use crate::ids::{BondGeneration, HostId};
use crate::input_profile::InputProfileId;
use crate::output_target::{OutputTarget, OutputTargetAvailability, UsbPresentation};
use crate::settings::{
    SETTING_COUNT, SETTINGS_SCHEMA_HASH, SETTINGS_SCHEMA_VERSION, SettingId, SettingTarget,
};
use crate::storage::StorageHealth;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ManagementRequest {
    pub request_id: u8,
    pub command: ManagementCommand,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ManagementCommand {
    GetStatus,
    StartPairing(HostId),
    ForgetHost(HostId),
    DisconnectHost(HostId),
    ConnectHost(HostId),
    GetHostInfo(HostId),
    SetHostName {
        host_id: HostId,
        name: ManagementHostName,
    },
    SetBondHostName(ManagementBondHostName),
    CancelPairing,
    GetUsbDevice {
        index: u8,
        name_offset: u8,
    },
    GetDiagnostics,
    GetHostTiming(HostId),
    GetClientSession,
    GetBondState,
    GetUpperBondState,
    GetHistory {
        index: u8,
    },
    GetSchema,
    GetSetting {
        id: SettingId,
        target: SettingTarget,
    },
    GetSettingsBatch {
        target: SettingTarget,
        start_index: u8,
    },
    SetSetting {
        id: SettingId,
        target: SettingTarget,
        value: i32,
        expected_generation: Option<BondGeneration>,
    },
    SelectOutputTarget(ManagementOutputTarget),
    GetOutputTargetStatus,
    GetMirrorCandidate(crate::output_target::MirrorCandidateId),
    SetMirrorTarget(crate::output_target::MirrorCandidateId),
    ClearMirrorTarget,
    SetWiredHostLink {
        ble_host: Option<HostId>,
        expected_generation: Option<BondGeneration>,
    },
    EnterDeviceUpdateMode(crate::interchip::DeviceUpdateMode),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ManagementOutputTarget {
    Wired,
    Ble(HostId),
}

impl ManagementOutputTarget {
    pub const fn to_output_target(self) -> OutputTarget {
        match self {
            Self::Wired => OutputTarget::Wired,
            Self::Ble(host_id) => OutputTarget::Ble(host_id),
        }
    }
}

impl From<OutputTarget> for ManagementOutputTarget {
    fn from(value: OutputTarget) -> Self {
        match value {
            OutputTarget::Wired => Self::Wired,
            OutputTarget::Ble(host_id) => Self::Ble(host_id),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ManagementResponse {
    pub request_id: u8,
    pub result: ManagementResult,
    pub payload: ManagementResponsePayload,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ManagementResponsePayload {
    None,
    Status(ManagementStatus),
    HostInfo(ManagementHostInfo),
    UsbDevice(ManagementUsbDevice),
    Diagnostics(ManagementDiagnostics),
    History(ManagementHistoryEvent),
    Schema(ManagementSchema),
    Setting(ManagementSetting),
    SettingsBatch(ManagementSettingsBatch),
    HostTiming(ManagementHostTiming),
    ClientSession(ManagementClientSession),
    BondState(super::ManagementBondState),
    UpperBondState([Option<BondGeneration>; 4]),
    OutputTargetStatus(ManagementOutputTargetStatus),
    MirrorCandidate(ManagementMirrorCandidate),
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ManagementResult {
    Ok = 0,
    InvalidHost = 1,
    HostNotFound = 2,
    HostAlreadyBonded = 3,
    InternalError = 4,
    InvalidName = 5,
    InvalidSetting = 6,
    NotFound = 7,
    Unavailable = 8,
    BondChanged = 9,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ManagementStatus {
    pub active_host: Option<HostId>,
    pub pairing_host: Option<HostId>,
    pub host_count: u8,
    pub usb: ManagementUsbStatus,
    pub hosts: [ManagementHostStatus; crate::ids::HOST_SLOT_COUNT],
    pub storage_health: StorageHealth,
}

impl ManagementStatus {
    pub const fn empty(host_count: u8) -> Self {
        Self {
            active_host: None,
            pairing_host: None,
            host_count,
            usb: ManagementUsbStatus::empty(),
            hosts: [ManagementHostStatus::empty(); crate::ids::HOST_SLOT_COUNT],
            storage_health: StorageHealth::Persistent,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ManagementOutputTargetStatus {
    pub selected: ManagementOutputTarget,
    pub active: Option<ManagementOutputTarget>,
    pub availability: OutputTargetAvailability,
    pub wired_ready: bool,
    pub ready_ble_mask: u8,
    pub effective_presentation: ManagementUsbPresentationKind,
    pub mirror_configured: bool,
    pub operation_id: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ManagementMirrorCandidate {
    pub candidate: crate::output_target::MirrorCandidateId,
    /// bit 0 registered, bit 1 selected, bit 2 active, bit 3 synthetic.
    pub flags: u8,
    pub source_device: Option<u8>,
    pub vendor_id: u16,
    pub product_id: u16,
    pub profile_hash: u32,
    pub descriptor_hash: u32,
}

impl ManagementMirrorCandidate {
    pub const fn selected(self) -> bool {
        self.flags & (1 << 1) != 0
    }

    pub const fn active(self) -> bool {
        self.flags & (1 << 2) != 0
    }

    pub const fn synthetic(self) -> bool {
        self.flags & (1 << 3) != 0
    }
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ManagementUsbPresentationKind {
    Fallback = 0,
    Mirror = 1,
}

impl From<UsbPresentation> for ManagementUsbPresentationKind {
    fn from(value: UsbPresentation) -> Self {
        match value {
            UsbPresentation::Fallback => Self::Fallback,
            UsbPresentation::Mirror(_) => Self::Mirror,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ManagementUsbStatus {
    pub device_count: u8,
    pub interface_count: u8,
    pub keyboard_count: u8,
}

pub const MANAGEMENT_USB_NAME_CHUNK_LEN: usize = 4;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ManagementUsbDevice {
    pub index: u8,
    pub device_id: u8,
    /// bit 0 connected, bit 1 keyboard, bit 2 mouse, bit 3 consumer control.
    pub flags: u8,
    pub vendor_id: u16,
    pub product_id: u16,
    pub input_profile_id: InputProfileId,
    pub name_len: u8,
    pub name_offset: u8,
    pub name_chunk_len: u8,
    pub name_chunk: [u8; MANAGEMENT_USB_NAME_CHUNK_LEN],
}

impl ManagementUsbDevice {
    pub fn name_chunk(&self) -> &[u8] {
        &self.name_chunk[..self.name_chunk_len as usize]
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Default)]
pub struct ManagementDiagnostics {
    pub uptime_seconds: u32,
    pub reset_reason: u8,
    pub brownout_count: u16,
    pub ble_disconnect_count: u16,
    pub ble_notify_failure_count: u16,
    pub usb_error_count: u16,
    pub flash_write_count: u8,
    pub flash_failure_count: u8,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ManagementHistoryEvent {
    pub kind: u8,
    pub sequence: u16,
    pub timestamp_seconds: u32,
    pub subject: u8,
    pub detail: u8,
    pub vendor_id: u16,
    pub product_id: u16,
}

impl ManagementHistoryEvent {
    // Disconnects use the four bytes occupied by VID/PID on USB events.
    // Source zero is reserved for older firmware without a TX snapshot.
    pub(crate) fn set_ble_disconnect_tx(&mut self, tx: BleDisconnectTx) {
        let source = match tx.source {
            BleDisconnectSource::Controller => 1,
            BleDisconnectSource::DuringNotify => 2,
            BleDisconnectSource::LocalRequest => 3,
            BleDisconnectSource::NotifyTimeout => 4,
            BleDisconnectSource::NotifyOutOfMemory => 5,
            BleDisconnectSource::NotifyError => 6,
        };
        self.vendor_id = u16::from_le_bytes([source, tx.free]);
        self.product_id = u16::from_le_bytes([tx.pending, tx.other_pending]);
    }

    pub fn ble_disconnect_tx(&self) -> Option<BleDisconnectTx> {
        if self.kind != 2 {
            return None;
        }
        let [source, free] = self.vendor_id.to_le_bytes();
        let [pending, other_pending] = self.product_id.to_le_bytes();
        let source = match source {
            1 => BleDisconnectSource::Controller,
            2 => BleDisconnectSource::DuringNotify,
            3 => BleDisconnectSource::LocalRequest,
            4 => BleDisconnectSource::NotifyTimeout,
            5 => BleDisconnectSource::NotifyOutOfMemory,
            6 => BleDisconnectSource::NotifyError,
            _ => return None,
        };
        Some(BleDisconnectTx {
            source,
            free,
            pending,
            other_pending,
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ManagementSchema {
    pub version: u16,
    pub setting_count: u8,
    pub history_capacity: u8,
    pub usb_capacity: u8,
    pub hash: u32,
    pub firmware_major: u8,
    pub firmware_minor: u8,
    pub firmware_patch: u8,
    pub capabilities: u8,
}

impl ManagementSchema {
    pub const fn has_upper_bond_page(self) -> bool {
        self.capabilities & super::MANAGEMENT_CAPABILITY_EIGHT_HOSTS != 0
    }

    pub const fn matches_settings_schema(self) -> bool {
        self.version == SETTINGS_SCHEMA_VERSION
            && self.setting_count as usize == SETTING_COUNT
            && self.hash == SETTINGS_SCHEMA_HASH
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ManagementSetting {
    pub id: SettingId,
    pub target: SettingTarget,
    pub value: i32,
}

impl ManagementUsbStatus {
    pub const fn empty() -> Self {
        Self {
            device_count: 0,
            interface_count: 0,
            keyboard_count: 0,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ManagementHostInfo {
    pub host_id: HostId,
    pub status: ManagementHostStatus,
    pub name: ManagementHostName,
    /// 0 unknown, 1 automatically discovered, 2 manually overridden.
    pub name_source: u8,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ManagementHostTiming {
    pub host_id: HostId,
    pub last_connected_seconds: u32,
    pub last_disconnected_seconds: u32,
    pub last_disconnect_reason: u8,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ManagementHostName {
    pub(super) len: u8,
    pub(super) bytes: [u8; MANAGEMENT_HOST_NAME_LEN],
}

/// Automatic rename carries a unique bond generation and a NUL-padded ASCII name.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ManagementBondHostName {
    generation: [u8; 3],
    name: [u8; MANAGEMENT_HOST_NAME_LEN],
}

impl ManagementBondHostName {
    pub fn new(generation: BondGeneration, name: ManagementHostName) -> Self {
        let mut update = Self {
            generation: [0; 3],
            name: [0; MANAGEMENT_HOST_NAME_LEN],
        };
        BondGeneration::encode(Some(generation), &mut update.generation);
        update.name[..name.as_bytes().len()].copy_from_slice(name.as_bytes());
        update
    }

    pub fn generation(self) -> Option<BondGeneration> {
        BondGeneration::decode(&self.generation)
    }

    pub fn name(self) -> ManagementHostName {
        let len = self
            .name
            .iter()
            .position(|&byte| byte == 0)
            .unwrap_or(self.name.len());
        ManagementHostName {
            len: len as u8,
            bytes: self.name,
        }
    }

    pub(super) fn decode(
        generation: [u8; 3],
        name: [u8; MANAGEMENT_HOST_NAME_LEN],
    ) -> Result<Self, ManagementProtocolError> {
        let update = Self { generation, name };
        let len = update.name().len;
        if update.generation().is_none() || name[len as usize..].iter().any(|&byte| byte != 0) {
            return Err(ManagementProtocolError::InvalidArgument);
        }
        ManagementHostName::from_parts(len, name)?;
        Ok(update)
    }

    pub(super) fn encode(self, generation: &mut [u8], name: &mut [u8]) {
        generation.copy_from_slice(&self.generation);
        name.copy_from_slice(&self.name);
    }
}

impl ManagementHostName {
    pub const fn empty() -> Self {
        Self {
            len: 0,
            bytes: [0; MANAGEMENT_HOST_NAME_LEN],
        }
    }

    pub fn from_ascii(name: &str) -> Result<Self, ManagementProtocolError> {
        if name.len() > MANAGEMENT_HOST_NAME_LEN
            || !name
                .bytes()
                .all(|byte| byte == b' ' || byte.is_ascii_graphic())
        {
            return Err(ManagementProtocolError::InvalidArgument);
        }
        let mut bytes = [0; MANAGEMENT_HOST_NAME_LEN];
        bytes[..name.len()].copy_from_slice(name.as_bytes());
        Ok(Self {
            len: name.len() as u8,
            bytes,
        })
    }

    pub(super) fn from_parts(
        len: u8,
        bytes: [u8; MANAGEMENT_HOST_NAME_LEN],
    ) -> Result<Self, ManagementProtocolError> {
        if len as usize > MANAGEMENT_HOST_NAME_LEN
            || !bytes[..len as usize]
                .iter()
                .all(|byte| *byte == b' ' || byte.is_ascii_graphic())
        {
            return Err(ManagementProtocolError::InvalidArgument);
        }
        Ok(Self { len, bytes })
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes[..self.len as usize]
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ManagementHostStatus {
    pub known: bool,
    pub connected: bool,
    pub encrypted: bool,
    pub bonded: bool,
    pub reconnect_paused: bool,
}

impl ManagementHostStatus {
    pub const fn empty() -> Self {
        Self {
            known: false,
            connected: false,
            encrypted: false,
            bonded: false,
            reconnect_paused: false,
        }
    }

    pub const fn bits(self) -> u8 {
        (self.known as u8)
            | ((self.connected as u8) << 1)
            | ((self.encrypted as u8) << 2)
            | ((self.bonded as u8) << 3)
            | ((self.reconnect_paused as u8) << 4)
    }

    pub const fn from_bits(bits: u8) -> Self {
        Self {
            known: bits & 0x01 != 0,
            connected: bits & 0x02 != 0,
            encrypted: bits & 0x04 != 0,
            bonded: bits & 0x08 != 0,
            reconnect_paused: bits & 0x10 != 0,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ManagementProtocolError {
    InvalidLength,
    UnsupportedVersion,
    UnknownCommand,
    InvalidArgument,
}
