use super::settings_batch::SETTINGS_BATCH_PAYLOAD_LEN;
use super::{
    MANAGEMENT_HOST_NAME_LEN, MANAGEMENT_PROTOCOL_VERSION, MANAGEMENT_REQUEST_LEN,
    MANAGEMENT_RESPONSE_LEN, ManagementBondHostName, ManagementBondState, ManagementClientSession,
    ManagementCommand, ManagementDiagnostics, ManagementHistoryEvent, ManagementHostInfo,
    ManagementHostName, ManagementHostStatus, ManagementHostTiming, ManagementMirrorCandidate,
    ManagementOutputTarget, ManagementOutputTargetStatus, ManagementProtocolError,
    ManagementRequest, ManagementResponse, ManagementResponsePayload, ManagementResult,
    ManagementSchema, ManagementSetting, ManagementSettingsBatch, ManagementStatus,
    ManagementUsbDevice, ManagementUsbPresentationKind, ManagementUsbStatus,
};
use crate::ids::{BondGeneration, HostId};
use crate::input_profile::InputProfileId;
use crate::output_target::{OutputTarget, OutputTargetAvailability};
use crate::settings::{SettingId, SettingTarget};
use crate::storage::StorageHealth;

const OP_GET_STATUS: u8 = 0x01;
const OP_START_PAIRING: u8 = 0x03;
const OP_FORGET_HOST: u8 = 0x04;
const OP_GET_HOST_INFO: u8 = 0x05;
const OP_SET_HOST_NAME: u8 = 0x06;
const OP_CANCEL_PAIRING: u8 = 0x07;
const OP_GET_USB_DEVICE: u8 = 0x08;
const OP_GET_DIAGNOSTICS: u8 = 0x09;
const OP_GET_HISTORY: u8 = 0x0a;
const OP_GET_SCHEMA: u8 = 0x0b;
const OP_GET_SETTING: u8 = 0x0c;
const OP_SET_SETTING: u8 = 0x0d;
const OP_GET_HOST_TIMING: u8 = 0x0e;
const OP_GET_CLIENT_SESSION: u8 = 0x12;
const OP_SELECT_OUTPUT_TARGET: u8 = 0x0f;
const OP_GET_OUTPUT_TARGET_STATUS: u8 = 0x10;
const OP_GET_MIRROR_CANDIDATE: u8 = 0x11;
const OP_SET_MIRROR_TARGET: u8 = 0x13;
const OP_CLEAR_MIRROR_TARGET: u8 = 0x14;
const OP_SET_WIRED_HOST_LINK: u8 = 0x15;
const OP_ENTER_DEVICE_UPDATE_MODE: u8 = 0x16;
const OP_GET_SETTINGS_BATCH: u8 = 0x17;
const OP_DISCONNECT_HOST: u8 = 0x18;
const OP_CONNECT_HOST: u8 = 0x19;
const OP_GET_BOND_STATE: u8 = 0x1a;

const PAYLOAD_NONE: u8 = 0;
const PAYLOAD_STATUS: u8 = 1;
const PAYLOAD_HOST_INFO: u8 = 2;
const PAYLOAD_USB_DEVICE: u8 = 3;
const PAYLOAD_DIAGNOSTICS: u8 = 4;
const PAYLOAD_HISTORY: u8 = 5;
const PAYLOAD_SCHEMA: u8 = 6;
const PAYLOAD_SETTING: u8 = 7;
const PAYLOAD_HOST_TIMING: u8 = 8;
const PAYLOAD_CLIENT_SESSION: u8 = 11;
const PAYLOAD_OUTPUT_TARGET_STATUS: u8 = 9;
const PAYLOAD_MIRROR_CANDIDATE: u8 = 10;
const PAYLOAD_SETTINGS_BATCH: u8 = 12;
const STATUS_PAYLOAD_LEN: u8 = 15;
const PAYLOAD_UPPER_BONDS: u8 = 14;
const HOST_INFO_PAYLOAD_LEN: u8 = 15;
const USB_DEVICE_PAYLOAD_LEN: u8 = 15;
const DIAGNOSTICS_PAYLOAD_LEN: u8 = 15;
const HISTORY_PAYLOAD_LEN: u8 = 15;
const SCHEMA_PAYLOAD_LEN: u8 = 8;
const SETTING_PAYLOAD_LEN: u8 = 8;
const HOST_TIMING_PAYLOAD_LEN: u8 = 10;
const CLIENT_SESSION_PAYLOAD_LEN: u8 = 10;
const PAYLOAD_BOND_STATE: u8 = 13;
const BOND_STATE_PAYLOAD_LEN: u8 = 13;
const OUTPUT_TARGET_STATUS_PAYLOAD_LEN: u8 = 14;
const MIRROR_CANDIDATE_PAYLOAD_LEN: u8 = 15;

fn decode_generation_guard(
    bytes: &[u8],
) -> Result<Option<BondGeneration>, ManagementProtocolError> {
    match bytes {
        [] => Ok(None),
        [_, _, _] => BondGeneration::decode(bytes)
            .map(Some)
            .ok_or(ManagementProtocolError::InvalidArgument),
        _ => Err(ManagementProtocolError::InvalidArgument),
    }
}

impl ManagementRequest {
    pub fn decode(bytes: &[u8]) -> Result<Self, ManagementProtocolError> {
        if bytes.len() != MANAGEMENT_REQUEST_LEN {
            return Err(ManagementProtocolError::InvalidLength);
        }
        if bytes[0] != MANAGEMENT_PROTOCOL_VERSION {
            return Err(ManagementProtocolError::UnsupportedVersion);
        }
        let payload_len = bytes[3] as usize;
        if payload_len > MANAGEMENT_REQUEST_LEN - 4 {
            return Err(ManagementProtocolError::InvalidLength);
        }
        let payload = &bytes[4..4 + payload_len];
        let command = match (bytes[2], payload) {
            (OP_GET_STATUS, []) => ManagementCommand::GetStatus,
            (OP_START_PAIRING, [host]) => ManagementCommand::StartPairing(HostId(*host)),
            (OP_FORGET_HOST, [host]) => ManagementCommand::ForgetHost(HostId(*host)),
            (OP_DISCONNECT_HOST, [host]) => ManagementCommand::DisconnectHost(HostId(*host)),
            (OP_CONNECT_HOST, [host]) => ManagementCommand::ConnectHost(HostId(*host)),
            (OP_GET_HOST_INFO, [host]) => ManagementCommand::GetHostInfo(HostId(*host)),
            (OP_CANCEL_PAIRING, []) => ManagementCommand::CancelPairing,
            (OP_GET_USB_DEVICE, [index, name_offset]) => ManagementCommand::GetUsbDevice {
                index: *index,
                name_offset: *name_offset,
            },
            (OP_GET_DIAGNOSTICS, []) => ManagementCommand::GetDiagnostics,
            (OP_GET_HOST_TIMING, [host]) => ManagementCommand::GetHostTiming(HostId(*host)),
            (OP_GET_CLIENT_SESSION, []) => ManagementCommand::GetClientSession,
            (OP_GET_BOND_STATE, [1]) => ManagementCommand::GetUpperBondState,
            (OP_GET_BOND_STATE, []) => ManagementCommand::GetBondState,
            (OP_SELECT_OUTPUT_TARGET, [kind, id]) => {
                ManagementCommand::SelectOutputTarget(ManagementOutputTarget::decode(*kind, *id)?)
            }
            (OP_GET_OUTPUT_TARGET_STATUS, []) => ManagementCommand::GetOutputTargetStatus,
            (OP_GET_MIRROR_CANDIDATE, [candidate]) => ManagementCommand::GetMirrorCandidate(
                crate::output_target::MirrorCandidateId(*candidate),
            ),
            (OP_SET_MIRROR_TARGET, [candidate]) => ManagementCommand::SetMirrorTarget(
                crate::output_target::MirrorCandidateId(*candidate),
            ),
            (OP_CLEAR_MIRROR_TARGET, []) => ManagementCommand::ClearMirrorTarget,
            (OP_ENTER_DEVICE_UPDATE_MODE, _) => ManagementCommand::EnterDeviceUpdateMode(
                crate::interchip::DeviceUpdateMode::decode(payload)
                    .map_err(|_| ManagementProtocolError::InvalidArgument)?,
            ),
            (OP_SET_WIRED_HOST_LINK, [host, guard @ ..]) => {
                let ble_host = match *host {
                    0 => None,
                    id @ 1..=crate::ids::HOST_SLOT_MAX => Some(HostId(id)),
                    _ => return Err(ManagementProtocolError::InvalidArgument),
                };
                let expected_generation = decode_generation_guard(guard)?;
                if expected_generation.is_some() && ble_host.is_none() {
                    return Err(ManagementProtocolError::InvalidArgument);
                }
                ManagementCommand::SetWiredHostLink {
                    ble_host,
                    expected_generation,
                }
            }
            (OP_GET_HISTORY, [index]) => ManagementCommand::GetHistory { index: *index },
            (OP_GET_SCHEMA, []) => ManagementCommand::GetSchema,
            (OP_GET_SETTING, [id_low, id_high, scope, target]) => ManagementCommand::GetSetting {
                id: SettingId::from_u16(u16::from_le_bytes([*id_low, *id_high]))
                    .ok_or(ManagementProtocolError::InvalidArgument)?,
                target: decode_setting_target(*scope, *target)?,
            },
            (OP_GET_SETTINGS_BATCH, [scope, target, start_index]) => {
                ManagementCommand::GetSettingsBatch {
                    target: decode_setting_target(*scope, *target)?,
                    start_index: *start_index,
                }
            }
            (OP_SET_SETTING, [id_low, id_high, scope, target, a, b, c, d, guard @ ..]) => {
                let target = decode_setting_target(*scope, *target)?;
                let expected_generation = decode_generation_guard(guard)?;
                if expected_generation.is_some()
                    && !matches!(target, SettingTarget::Destination(OutputTarget::Ble(_)))
                {
                    return Err(ManagementProtocolError::InvalidArgument);
                }
                ManagementCommand::SetSetting {
                    id: SettingId::from_u16(u16::from_le_bytes([*id_low, *id_high]))
                        .ok_or(ManagementProtocolError::InvalidArgument)?,
                    target,
                    value: i32::from_le_bytes([*a, *b, *c, *d]),
                    expected_generation,
                }
            }
            (OP_SET_HOST_NAME, payload) if payload.len() == 2 + MANAGEMENT_HOST_NAME_LEN => {
                let length = payload[1] as usize;
                if length > MANAGEMENT_HOST_NAME_LEN {
                    return Err(ManagementProtocolError::InvalidArgument);
                }
                let mut bytes = [0; MANAGEMENT_HOST_NAME_LEN];
                bytes.copy_from_slice(&payload[2..]);
                let name = ManagementHostName::from_parts(length as u8, bytes)?;
                ManagementCommand::SetHostName {
                    host_id: HostId(payload[0]),
                    name,
                }
            }
            (OP_SET_HOST_NAME, [g0, g1, g2, text @ ..])
                if text.len() == MANAGEMENT_HOST_NAME_LEN =>
            {
                let mut bytes = [0; MANAGEMENT_HOST_NAME_LEN];
                bytes.copy_from_slice(text);
                ManagementCommand::SetBondHostName(ManagementBondHostName::decode(
                    [*g0, *g1, *g2],
                    bytes,
                )?)
            }
            (
                OP_GET_STATUS
                | OP_START_PAIRING
                | OP_FORGET_HOST
                | OP_GET_HOST_INFO
                | OP_SET_HOST_NAME
                | OP_CANCEL_PAIRING
                | OP_GET_USB_DEVICE
                | OP_GET_DIAGNOSTICS
                | OP_GET_HISTORY
                | OP_GET_SCHEMA
                | OP_GET_SETTING
                | OP_GET_SETTINGS_BATCH
                | OP_SET_SETTING
                | OP_GET_HOST_TIMING
                | OP_GET_CLIENT_SESSION
                | OP_GET_BOND_STATE,
                _,
            ) => {
                return Err(ManagementProtocolError::InvalidArgument);
            }
            (
                OP_SELECT_OUTPUT_TARGET
                | OP_GET_OUTPUT_TARGET_STATUS
                | OP_GET_MIRROR_CANDIDATE
                | OP_SET_MIRROR_TARGET
                | OP_SET_WIRED_HOST_LINK
                | OP_CLEAR_MIRROR_TARGET,
                _,
            ) => {
                return Err(ManagementProtocolError::InvalidArgument);
            }
            _ => return Err(ManagementProtocolError::UnknownCommand),
        };
        Ok(Self {
            request_id: bytes[1],
            command,
        })
    }

    pub fn encode(self) -> [u8; MANAGEMENT_REQUEST_LEN] {
        let mut bytes = [0; MANAGEMENT_REQUEST_LEN];
        bytes[0] = MANAGEMENT_PROTOCOL_VERSION;
        bytes[1] = self.request_id;
        match self.command {
            ManagementCommand::GetStatus => bytes[2] = OP_GET_STATUS,
            ManagementCommand::StartPairing(host_id) => {
                encode_host_command(&mut bytes, OP_START_PAIRING, host_id)
            }
            ManagementCommand::ForgetHost(host_id) => {
                encode_host_command(&mut bytes, OP_FORGET_HOST, host_id)
            }
            ManagementCommand::DisconnectHost(host_id) => {
                encode_host_command(&mut bytes, OP_DISCONNECT_HOST, host_id)
            }
            ManagementCommand::ConnectHost(host_id) => {
                encode_host_command(&mut bytes, OP_CONNECT_HOST, host_id)
            }
            ManagementCommand::GetHostInfo(host_id) => {
                encode_host_command(&mut bytes, OP_GET_HOST_INFO, host_id)
            }
            ManagementCommand::CancelPairing => bytes[2] = OP_CANCEL_PAIRING,
            ManagementCommand::GetUsbDevice { index, name_offset } => {
                bytes[2] = OP_GET_USB_DEVICE;
                bytes[3] = 2;
                bytes[4] = index;
                bytes[5] = name_offset;
            }
            ManagementCommand::GetDiagnostics => bytes[2] = OP_GET_DIAGNOSTICS,
            ManagementCommand::GetHostTiming(host_id) => {
                encode_host_command(&mut bytes, OP_GET_HOST_TIMING, host_id)
            }
            ManagementCommand::GetClientSession => bytes[2] = OP_GET_CLIENT_SESSION,
            ManagementCommand::GetUpperBondState => {
                bytes[2] = OP_GET_BOND_STATE;
                bytes[3] = 1;
                bytes[4] = 1;
            }
            ManagementCommand::GetBondState => bytes[2] = OP_GET_BOND_STATE,
            ManagementCommand::SelectOutputTarget(target) => {
                bytes[2] = OP_SELECT_OUTPUT_TARGET;
                bytes[3] = 2;
                let (kind, id) = target.encode();
                bytes[4] = kind;
                bytes[5] = id;
            }
            ManagementCommand::GetOutputTargetStatus => bytes[2] = OP_GET_OUTPUT_TARGET_STATUS,
            ManagementCommand::GetMirrorCandidate(candidate) => {
                bytes[2] = OP_GET_MIRROR_CANDIDATE;
                bytes[3] = 1;
                bytes[4] = candidate.0;
            }
            ManagementCommand::SetMirrorTarget(candidate) => {
                bytes[2] = OP_SET_MIRROR_TARGET;
                bytes[3] = 1;
                bytes[4] = candidate.0;
            }
            ManagementCommand::ClearMirrorTarget => bytes[2] = OP_CLEAR_MIRROR_TARGET,
            ManagementCommand::SetWiredHostLink {
                ble_host,
                expected_generation,
            } => {
                bytes[2] = OP_SET_WIRED_HOST_LINK;
                bytes[3] = 1;
                bytes[4] = ble_host.map_or(0, |host| host.0);
                if expected_generation.is_some() {
                    bytes[3] += 3;
                    BondGeneration::encode(expected_generation, &mut bytes[5..8]);
                }
            }
            ManagementCommand::EnterDeviceUpdateMode(mode) => {
                bytes[2] = OP_ENTER_DEVICE_UPDATE_MODE;
                bytes[3] = 1;
                bytes[4] = mode as u8;
            }
            ManagementCommand::GetHistory { index } => {
                bytes[2] = OP_GET_HISTORY;
                bytes[3] = 1;
                bytes[4] = index;
            }
            ManagementCommand::GetSchema => bytes[2] = OP_GET_SCHEMA,
            ManagementCommand::GetSetting { id, target } => {
                bytes[2] = OP_GET_SETTING;
                bytes[3] = 4;
                bytes[4..6].copy_from_slice(&(id as u16).to_le_bytes());
                encode_setting_target(&mut bytes[6..8], target);
            }
            ManagementCommand::GetSettingsBatch {
                target,
                start_index,
            } => {
                bytes[2] = OP_GET_SETTINGS_BATCH;
                bytes[3] = 3;
                encode_setting_target(&mut bytes[4..6], target);
                bytes[6] = start_index;
            }
            ManagementCommand::SetSetting {
                id,
                target,
                value,
                expected_generation,
            } => {
                bytes[2] = OP_SET_SETTING;
                bytes[3] = 8;
                bytes[4..6].copy_from_slice(&(id as u16).to_le_bytes());
                encode_setting_target(&mut bytes[6..8], target);
                bytes[8..12].copy_from_slice(&value.to_le_bytes());
                if expected_generation.is_some() {
                    bytes[3] += 3;
                    BondGeneration::encode(expected_generation, &mut bytes[12..15]);
                }
            }
            ManagementCommand::SetHostName { host_id, name } => {
                bytes[2] = OP_SET_HOST_NAME;
                bytes[3] = (2 + MANAGEMENT_HOST_NAME_LEN) as u8;
                bytes[4] = host_id.0;
                bytes[5] = name.len;
                bytes[6..6 + MANAGEMENT_HOST_NAME_LEN].copy_from_slice(&name.bytes);
            }
            ManagementCommand::SetBondHostName(update) => {
                bytes[2] = OP_SET_HOST_NAME;
                bytes[3] = (3 + MANAGEMENT_HOST_NAME_LEN) as u8;
                let (generation, name) = bytes[4..19].split_at_mut(3);
                update.encode(generation, name);
            }
        }
        bytes
    }
}

fn encode_host_command(bytes: &mut [u8; MANAGEMENT_REQUEST_LEN], opcode: u8, host_id: HostId) {
    bytes[2] = opcode;
    bytes[3] = 1;
    bytes[4] = host_id.0;
}

impl ManagementResponse {
    pub fn encode(self) -> [u8; MANAGEMENT_RESPONSE_LEN] {
        let mut bytes = [0; MANAGEMENT_RESPONSE_LEN];
        bytes[0] = MANAGEMENT_PROTOCOL_VERSION;
        bytes[1] = self.request_id;
        bytes[2] = self.result as u8;
        match self.payload {
            ManagementResponsePayload::None => bytes[3] = PAYLOAD_NONE,
            ManagementResponsePayload::Status(status) => {
                bytes[3] = PAYLOAD_STATUS;
                bytes[4] = STATUS_PAYLOAD_LEN;
                bytes[5] = option_host_id(status.active_host);
                bytes[6] = option_host_id(status.pairing_host);
                bytes[7] = status.host_count;
                bytes[8] = status.usb.device_count;
                bytes[9] = status.usb.interface_count;
                bytes[10] = status.usb.keyboard_count;
                for (index, host) in status.hosts.iter().enumerate() {
                    bytes[11 + index] = host.bits();
                }
                bytes[19] = status.storage_health as u8;
            }
            ManagementResponsePayload::HostInfo(info) => {
                bytes[3] = PAYLOAD_HOST_INFO;
                bytes[4] = HOST_INFO_PAYLOAD_LEN;
                bytes[5] = info.host_id.0;
                let source = match info.name_source {
                    1 => 0x40,
                    2 => 0x20,
                    _ => 0,
                };
                bytes[6] = info.status.bits() | source;
                bytes[7] = info.name.len;
                bytes[8..20].copy_from_slice(&info.name.bytes);
            }
            ManagementResponsePayload::UsbDevice(device) => {
                bytes[3] = PAYLOAD_USB_DEVICE;
                bytes[4] = USB_DEVICE_PAYLOAD_LEN;
                bytes[5] = device.index;
                bytes[6] = device.device_id;
                bytes[7] = device.flags;
                bytes[8..10].copy_from_slice(&device.vendor_id.to_le_bytes());
                bytes[10..12].copy_from_slice(&device.product_id.to_le_bytes());
                bytes[12] = device.name_len;
                bytes[13] = device.name_offset;
                bytes[14] = device.name_chunk_len;
                bytes[15] = device.input_profile_id.get();
                bytes[16..20].copy_from_slice(&device.name_chunk);
            }
            ManagementResponsePayload::Diagnostics(diagnostics) => {
                bytes[3] = PAYLOAD_DIAGNOSTICS;
                bytes[4] = DIAGNOSTICS_PAYLOAD_LEN;
                bytes[5..9].copy_from_slice(&diagnostics.uptime_seconds.to_le_bytes());
                bytes[9] = diagnostics.reset_reason;
                bytes[10..12].copy_from_slice(&diagnostics.brownout_count.to_le_bytes());
                bytes[12..14].copy_from_slice(&diagnostics.ble_disconnect_count.to_le_bytes());
                bytes[14..16].copy_from_slice(&diagnostics.ble_notify_failure_count.to_le_bytes());
                bytes[16..18].copy_from_slice(&diagnostics.usb_error_count.to_le_bytes());
                bytes[18] = diagnostics.flash_write_count;
                bytes[19] = diagnostics.flash_failure_count;
            }
            ManagementResponsePayload::History(event) => {
                bytes[3] = PAYLOAD_HISTORY;
                bytes[4] = HISTORY_PAYLOAD_LEN;
                bytes[5] = event.kind;
                bytes[6..8].copy_from_slice(&event.sequence.to_le_bytes());
                bytes[8..12].copy_from_slice(&event.timestamp_seconds.to_le_bytes());
                bytes[12] = event.subject;
                bytes[13] = event.detail;
                bytes[14..16].copy_from_slice(&event.vendor_id.to_le_bytes());
                bytes[16..18].copy_from_slice(&event.product_id.to_le_bytes());
            }
            ManagementResponsePayload::Schema(schema) => {
                bytes[3] = PAYLOAD_SCHEMA;
                bytes[4] = SCHEMA_PAYLOAD_LEN;
                bytes[5..7].copy_from_slice(&schema.version.to_le_bytes());
                bytes[7] = schema.setting_count;
                bytes[8] = schema.history_capacity;
                bytes[9] = schema.usb_capacity;
                bytes[10..14].copy_from_slice(&schema.hash.to_le_bytes());
                bytes[14] = schema.firmware_major;
                bytes[15] = schema.firmware_minor;
                bytes[16] = schema.firmware_patch;
                bytes[17] = schema.capabilities;
            }
            ManagementResponsePayload::Setting(setting) => {
                bytes[3] = PAYLOAD_SETTING;
                bytes[4] = SETTING_PAYLOAD_LEN;
                bytes[5..7].copy_from_slice(&(setting.id as u16).to_le_bytes());
                encode_setting_target(&mut bytes[7..9], setting.target);
                bytes[9..13].copy_from_slice(&setting.value.to_le_bytes());
            }
            ManagementResponsePayload::SettingsBatch(batch) => {
                bytes[3] = PAYLOAD_SETTINGS_BATCH;
                bytes[4] = SETTINGS_BATCH_PAYLOAD_LEN;
                let mut target = [0; 2];
                encode_setting_target(&mut target, batch.target());
                bytes[5] = (target[0] << 4) | target[1];
                bytes[6] = batch.start_index();
                bytes[7..].copy_from_slice(&batch.values);
            }
            ManagementResponsePayload::HostTiming(timing) => {
                bytes[3] = PAYLOAD_HOST_TIMING;
                bytes[4] = HOST_TIMING_PAYLOAD_LEN;
                bytes[5] = timing.host_id.0;
                bytes[6..10].copy_from_slice(&timing.last_connected_seconds.to_le_bytes());
                bytes[10..14].copy_from_slice(&timing.last_disconnected_seconds.to_le_bytes());
                bytes[14] = timing.last_disconnect_reason;
            }
            ManagementResponsePayload::ClientSession(session) => {
                bytes[3] = PAYLOAD_CLIENT_SESSION;
                bytes[4] = CLIENT_SESSION_PAYLOAD_LEN;
                bytes[5] = option_host_id(session.host_id);
                bytes[6..12].copy_from_slice(&session.device_id);
                BondGeneration::encode(session.bond_generation, &mut bytes[12..15]);
            }
            ManagementResponsePayload::UpperBondState(generations) => {
                bytes[3] = PAYLOAD_UPPER_BONDS;
                bytes[4] = 12;
                for (generation, chunk) in generations
                    .into_iter()
                    .zip(bytes[5..17].chunks_exact_mut(3))
                {
                    BondGeneration::encode(generation, chunk);
                }
            }
            ManagementResponsePayload::BondState(state) => {
                bytes[3] = PAYLOAD_BOND_STATE;
                bytes[4] = BOND_STATE_PAYLOAD_LEN;
                bytes[5] = option_host_id(state.wired_host);
                for (generation, chunk) in state
                    .generations
                    .into_iter()
                    .zip(bytes[6..18].chunks_exact_mut(3))
                {
                    BondGeneration::encode(generation, chunk);
                }
            }
            ManagementResponsePayload::OutputTargetStatus(status) => {
                bytes[3] = PAYLOAD_OUTPUT_TARGET_STATUS;
                bytes[4] = OUTPUT_TARGET_STATUS_PAYLOAD_LEN;
                let (selected_kind, selected_id) = status.selected.encode();
                bytes[5] = selected_kind;
                bytes[6] = selected_id;
                if let Some(active) = status.active {
                    let (active_kind, active_id) = active.encode();
                    bytes[7] = active_kind;
                    bytes[8] = active_id;
                } else {
                    bytes[7] = 0xff;
                }
                bytes[9] = availability_byte(status.availability);
                bytes[10] = u8::from(status.wired_ready);
                bytes[11] = status.ready_ble_mask;
                bytes[12] = status.effective_presentation as u8;
                bytes[13] = u8::from(status.mirror_configured);
                bytes[14..18].copy_from_slice(&status.operation_id.to_le_bytes());
            }
            ManagementResponsePayload::MirrorCandidate(candidate) => {
                bytes[3] = PAYLOAD_MIRROR_CANDIDATE;
                bytes[4] = MIRROR_CANDIDATE_PAYLOAD_LEN;
                bytes[5] = candidate.candidate.0;
                bytes[6] = candidate.flags;
                bytes[7] = candidate.source_device.unwrap_or(0xff);
                bytes[8..10].copy_from_slice(&candidate.vendor_id.to_le_bytes());
                bytes[10..12].copy_from_slice(&candidate.product_id.to_le_bytes());
                bytes[12..16].copy_from_slice(&candidate.profile_hash.to_le_bytes());
                bytes[16..20].copy_from_slice(&candidate.descriptor_hash.to_le_bytes());
            }
        }
        bytes
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, ManagementProtocolError> {
        if bytes.len() != MANAGEMENT_RESPONSE_LEN {
            return Err(ManagementProtocolError::InvalidLength);
        }
        if bytes[0] != MANAGEMENT_PROTOCOL_VERSION {
            return Err(ManagementProtocolError::UnsupportedVersion);
        }
        let result = ManagementResult::from_byte(bytes[2])?;
        let payload = match (bytes[3], bytes[4]) {
            (PAYLOAD_NONE, 0) => ManagementResponsePayload::None,
            (PAYLOAD_STATUS, len @ (11 | STATUS_PAYLOAD_LEN)) => {
                let count = usize::from(len - 7);
                if usize::from(bytes[7]) > count {
                    return Err(ManagementProtocolError::InvalidArgument);
                }
                ManagementResponsePayload::Status(ManagementStatus {
                    active_host: decode_optional_host(bytes[5]),
                    pairing_host: decode_optional_host(bytes[6]),
                    host_count: bytes[7],
                    usb: ManagementUsbStatus {
                        device_count: bytes[8],
                        interface_count: bytes[9],
                        keyboard_count: bytes[10],
                    },
                    hosts: core::array::from_fn(|i| {
                        ManagementHostStatus::from_bits(if i < count { bytes[11 + i] } else { 0 })
                    }),
                    storage_health: StorageHealth::from_byte(bytes[11 + count])
                        .ok_or(ManagementProtocolError::InvalidArgument)?,
                })
            }
            (PAYLOAD_HOST_INFO, HOST_INFO_PAYLOAD_LEN) => {
                let mut name = [0; MANAGEMENT_HOST_NAME_LEN];
                name.copy_from_slice(&bytes[8..20]);
                ManagementResponsePayload::HostInfo(ManagementHostInfo {
                    host_id: HostId(bytes[5]),
                    status: ManagementHostStatus::from_bits(bytes[6]),
                    name_source: if bytes[6] & 0x20 != 0 {
                        2
                    } else {
                        u8::from(bytes[6] & 0x40 != 0)
                    },
                    name: ManagementHostName::from_parts(bytes[7], name)?,
                })
            }
            (PAYLOAD_USB_DEVICE, USB_DEVICE_PAYLOAD_LEN) => {
                let mut name_chunk = [0; 4];
                name_chunk.copy_from_slice(&bytes[16..20]);
                if bytes[14] > 4 || bytes[13].saturating_add(bytes[14]) > bytes[12] {
                    return Err(ManagementProtocolError::InvalidArgument);
                }
                ManagementResponsePayload::UsbDevice(ManagementUsbDevice {
                    index: bytes[5],
                    device_id: bytes[6],
                    flags: bytes[7],
                    vendor_id: u16::from_le_bytes([bytes[8], bytes[9]]),
                    product_id: u16::from_le_bytes([bytes[10], bytes[11]]),
                    input_profile_id: InputProfileId::new(bytes[15])
                        .ok_or(ManagementProtocolError::InvalidArgument)?,
                    name_len: bytes[12],
                    name_offset: bytes[13],
                    name_chunk_len: bytes[14],
                    name_chunk,
                })
            }
            (PAYLOAD_DIAGNOSTICS, DIAGNOSTICS_PAYLOAD_LEN) => {
                ManagementResponsePayload::Diagnostics(ManagementDiagnostics {
                    uptime_seconds: u32::from_le_bytes([bytes[5], bytes[6], bytes[7], bytes[8]]),
                    reset_reason: bytes[9],
                    brownout_count: u16::from_le_bytes([bytes[10], bytes[11]]),
                    ble_disconnect_count: u16::from_le_bytes([bytes[12], bytes[13]]),
                    ble_notify_failure_count: u16::from_le_bytes([bytes[14], bytes[15]]),
                    usb_error_count: u16::from_le_bytes([bytes[16], bytes[17]]),
                    flash_write_count: bytes[18],
                    flash_failure_count: bytes[19],
                })
            }
            (PAYLOAD_HISTORY, HISTORY_PAYLOAD_LEN) => {
                ManagementResponsePayload::History(ManagementHistoryEvent {
                    kind: bytes[5],
                    sequence: u16::from_le_bytes([bytes[6], bytes[7]]),
                    timestamp_seconds: u32::from_le_bytes([
                        bytes[8], bytes[9], bytes[10], bytes[11],
                    ]),
                    subject: bytes[12],
                    detail: bytes[13],
                    vendor_id: u16::from_le_bytes([bytes[14], bytes[15]]),
                    product_id: u16::from_le_bytes([bytes[16], bytes[17]]),
                })
            }
            (PAYLOAD_SCHEMA, SCHEMA_PAYLOAD_LEN) => {
                ManagementResponsePayload::Schema(ManagementSchema {
                    version: u16::from_le_bytes([bytes[5], bytes[6]]),
                    setting_count: bytes[7],
                    history_capacity: bytes[8],
                    usb_capacity: bytes[9],
                    hash: u32::from_le_bytes([bytes[10], bytes[11], bytes[12], bytes[13]]),
                    firmware_major: bytes[14],
                    firmware_minor: bytes[15],
                    firmware_patch: bytes[16],
                    capabilities: bytes[17],
                })
            }
            (PAYLOAD_SETTING, SETTING_PAYLOAD_LEN) => {
                let id = SettingId::from_u16(u16::from_le_bytes([bytes[5], bytes[6]]))
                    .ok_or(ManagementProtocolError::InvalidArgument)?;
                ManagementResponsePayload::Setting(ManagementSetting {
                    id,
                    target: decode_setting_target(bytes[7], bytes[8])?,
                    value: i32::from_le_bytes([bytes[9], bytes[10], bytes[11], bytes[12]]),
                })
            }
            (PAYLOAD_SETTINGS_BATCH, SETTINGS_BATCH_PAYLOAD_LEN) => {
                let target = decode_setting_target(bytes[5] >> 4, bytes[5] & 0x0f)?;
                ManagementResponsePayload::SettingsBatch(
                    ManagementSettingsBatch::from_bytes(
                        target,
                        bytes[6],
                        bytes[7..]
                            .try_into()
                            .map_err(|_| ManagementProtocolError::InvalidLength)?,
                    )
                    .ok_or(ManagementProtocolError::InvalidArgument)?,
                )
            }
            (PAYLOAD_HOST_TIMING, HOST_TIMING_PAYLOAD_LEN) => {
                ManagementResponsePayload::HostTiming(ManagementHostTiming {
                    host_id: HostId(bytes[5]),
                    last_connected_seconds: u32::from_le_bytes([
                        bytes[6], bytes[7], bytes[8], bytes[9],
                    ]),
                    last_disconnected_seconds: u32::from_le_bytes([
                        bytes[10], bytes[11], bytes[12], bytes[13],
                    ]),
                    last_disconnect_reason: bytes[14],
                })
            }
            (PAYLOAD_CLIENT_SESSION, CLIENT_SESSION_PAYLOAD_LEN) => {
                ManagementResponsePayload::ClientSession(ManagementClientSession {
                    host_id: decode_optional_host(bytes[5]),
                    device_id: bytes[6..12]
                        .try_into()
                        .map_err(|_| ManagementProtocolError::InvalidLength)?,
                    bond_generation: BondGeneration::decode(&bytes[12..15]),
                })
            }
            (PAYLOAD_CLIENT_SESSION, 1) => {
                ManagementResponsePayload::ClientSession(ManagementClientSession {
                    host_id: decode_optional_host(bytes[5]),
                    device_id: [0; 6],
                    bond_generation: None,
                })
            }
            (PAYLOAD_UPPER_BONDS, 12) => {
                ManagementResponsePayload::UpperBondState(core::array::from_fn(|i| {
                    BondGeneration::decode(&bytes[5 + 3 * i..])
                }))
            }
            (PAYLOAD_BOND_STATE, BOND_STATE_PAYLOAD_LEN) => {
                ManagementResponsePayload::BondState(ManagementBondState {
                    wired_host: decode_optional_host(bytes[5]),
                    generations: core::array::from_fn(|index| {
                        if index < 4 {
                            BondGeneration::decode(&bytes[6 + index * 3..])
                        } else {
                            None
                        }
                    }),
                })
            }
            (PAYLOAD_OUTPUT_TARGET_STATUS, OUTPUT_TARGET_STATUS_PAYLOAD_LEN) => {
                let selected = ManagementOutputTarget::decode(bytes[5], bytes[6])?;
                let active = if bytes[7] == 0xff {
                    if bytes[8] != 0 {
                        return Err(ManagementProtocolError::InvalidArgument);
                    }
                    None
                } else {
                    Some(ManagementOutputTarget::decode(bytes[7], bytes[8])?)
                };
                ManagementResponsePayload::OutputTargetStatus(ManagementOutputTargetStatus {
                    selected,
                    active,
                    availability: availability_from_byte(bytes[9])?,
                    wired_ready: decode_bool(bytes[10])?,
                    ready_ble_mask: bytes[11] & 0x0f,
                    effective_presentation: ManagementUsbPresentationKind::from_byte(bytes[12])?,
                    mirror_configured: decode_bool(bytes[13])?,
                    operation_id: u32::from_le_bytes([bytes[14], bytes[15], bytes[16], bytes[17]]),
                })
            }
            (PAYLOAD_MIRROR_CANDIDATE, MIRROR_CANDIDATE_PAYLOAD_LEN) => {
                ManagementResponsePayload::MirrorCandidate(ManagementMirrorCandidate {
                    candidate: crate::output_target::MirrorCandidateId(bytes[5]),
                    flags: bytes[6],
                    source_device: (bytes[7] != 0xff).then_some(bytes[7]),
                    vendor_id: u16::from_le_bytes([bytes[8], bytes[9]]),
                    product_id: u16::from_le_bytes([bytes[10], bytes[11]]),
                    profile_hash: u32::from_le_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]),
                    descriptor_hash: u32::from_le_bytes([
                        bytes[16], bytes[17], bytes[18], bytes[19],
                    ]),
                })
            }
            _ => return Err(ManagementProtocolError::InvalidArgument),
        };
        Ok(Self {
            request_id: bytes[1],
            result,
            payload,
        })
    }
}

impl ManagementOutputTarget {
    const fn encode(self) -> (u8, u8) {
        match self {
            Self::Wired => (0, 0),
            Self::Ble(host_id) => (1, host_id.0),
        }
    }

    fn decode(kind: u8, id: u8) -> Result<Self, ManagementProtocolError> {
        match (kind, id) {
            (0, 0) => Ok(Self::Wired),
            (1, 1..=crate::ids::HOST_SLOT_MAX) => Ok(Self::Ble(HostId(id))),
            _ => Err(ManagementProtocolError::InvalidArgument),
        }
    }
}

impl ManagementResult {
    fn from_byte(value: u8) -> Result<Self, ManagementProtocolError> {
        match value {
            0 => Ok(Self::Ok),
            1 => Ok(Self::InvalidHost),
            2 => Ok(Self::HostNotFound),
            3 => Ok(Self::HostAlreadyBonded),
            4 => Ok(Self::InternalError),
            5 => Ok(Self::InvalidName),
            6 => Ok(Self::InvalidSetting),
            7 => Ok(Self::NotFound),
            8 => Ok(Self::Unavailable),
            9 => Ok(Self::BondChanged),
            _ => Err(ManagementProtocolError::InvalidArgument),
        }
    }
}

impl ManagementUsbPresentationKind {
    fn from_byte(value: u8) -> Result<Self, ManagementProtocolError> {
        match value {
            0 => Ok(Self::Fallback),
            1 => Ok(Self::Mirror),
            _ => Err(ManagementProtocolError::InvalidArgument),
        }
    }
}

const fn option_host_id(host_id: Option<HostId>) -> u8 {
    match host_id {
        Some(host_id) => host_id.0,
        None => 0,
    }
}

const fn decode_optional_host(value: u8) -> Option<HostId> {
    if value == 0 {
        None
    } else {
        Some(HostId(value))
    }
}

fn encode_setting_target(bytes: &mut [u8], target: SettingTarget) {
    match target {
        SettingTarget::Global => {
            bytes[0] = 0;
            bytes[1] = 0;
        }
        SettingTarget::Input(profile) => {
            bytes[0] = 1;
            bytes[1] = profile.get();
        }
        SettingTarget::Destination(OutputTarget::Wired) => {
            bytes[0] = 2;
            bytes[1] = 0;
        }
        SettingTarget::Destination(OutputTarget::Ble(host)) => {
            bytes[0] = 2;
            bytes[1] = host.0;
        }
    }
}

fn decode_setting_target(scope: u8, target: u8) -> Result<SettingTarget, ManagementProtocolError> {
    match (scope, target) {
        (0, 0) => Ok(SettingTarget::Global),
        (1, 1..=8) => Ok(SettingTarget::Input(
            InputProfileId::new(target).ok_or(ManagementProtocolError::InvalidArgument)?,
        )),
        (2, 0) => Ok(SettingTarget::Destination(OutputTarget::Wired)),
        (2, 1..=crate::ids::HOST_SLOT_MAX) => Ok(SettingTarget::Destination(OutputTarget::Ble(
            HostId(target),
        ))),
        _ => Err(ManagementProtocolError::InvalidArgument),
    }
}

const fn availability_byte(value: OutputTargetAvailability) -> u8 {
    match value {
        OutputTargetAvailability::Ready => 0,
        OutputTargetAvailability::ConnectedNotReady => 1,
        OutputTargetAvailability::Unavailable => 2,
    }
}

fn availability_from_byte(value: u8) -> Result<OutputTargetAvailability, ManagementProtocolError> {
    match value {
        0 => Ok(OutputTargetAvailability::Ready),
        1 => Ok(OutputTargetAvailability::ConnectedNotReady),
        2 => Ok(OutputTargetAvailability::Unavailable),
        _ => Err(ManagementProtocolError::InvalidArgument),
    }
}

fn decode_bool(value: u8) -> Result<bool, ManagementProtocolError> {
    match value {
        0 => Ok(false),
        1 => Ok(true),
        _ => Err(ManagementProtocolError::InvalidArgument),
    }
}
