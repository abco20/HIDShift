//! Management wire payloads derived from runtime state.

use crate::bridge::HostRuntimeState;
use crate::ids::{BondGeneration, HostId};
use crate::management::{
    ManagementBondState, ManagementCommand, ManagementDestination, ManagementHostInfo,
    ManagementHostName, ManagementHostStatus, ManagementHostTiming, ManagementMirrorCandidate,
    ManagementOutputTarget, ManagementOutputTargetStatus, ManagementResponsePayload,
    ManagementResult, ManagementSchema, ManagementSetting, ManagementStatus, ManagementUsbDevice,
    ManagementUsbPresentationKind, ManagementUsbStatus,
};
use crate::output_target::MirrorCandidateId;
use crate::runtime::{BridgeRuntime, RUNTIME_HISTORY_CAPACITY};
use crate::settings::{SETTING_COUNT, SETTINGS_SCHEMA_HASH, SETTINGS_SCHEMA_VERSION};

fn host_status(host: &HostRuntimeState) -> ManagementHostStatus {
    ManagementHostStatus {
        known: true,
        connected: host.connected,
        encrypted: host.encrypted,
        bonded: host.has_bond(),
        reconnect_paused: host.reconnect_paused,
    }
}

impl<const HOSTS: usize, const USB_INTERFACES: usize> BridgeRuntime<HOSTS, USB_INTERFACES> {
    pub(super) fn management_response_payload(
        &self,
        destination: ManagementDestination,
        command: ManagementCommand,
        result: ManagementResult,
    ) -> ManagementResponsePayload {
        match command {
            ManagementCommand::GetHostInfo(host_id)
            | ManagementCommand::SetHostName { host_id, .. }
                if result == ManagementResult::Ok =>
            {
                self.management_host_info(host_id)
                    .map(ManagementResponsePayload::HostInfo)
                    .unwrap_or(ManagementResponsePayload::None)
            }
            ManagementCommand::SetBondHostName(update) if result == ManagementResult::Ok => self
                .host_for_generation(update.generation())
                .and_then(|host_id| self.management_host_info(host_id))
                .map_or(
                    ManagementResponsePayload::None,
                    ManagementResponsePayload::HostInfo,
                ),
            ManagementCommand::GetDiagnostics => {
                ManagementResponsePayload::Diagnostics(self.diagnostics_state.diagnostics)
            }
            ManagementCommand::GetHostTiming(host_id) if result == ManagementResult::Ok => {
                let index = host_id.0.saturating_sub(1) as usize;
                ManagementResponsePayload::HostTiming(ManagementHostTiming {
                    host_id,
                    last_connected_seconds: self.diagnostics_state.host_last_connected_seconds
                        [index],
                    last_disconnected_seconds: self
                        .diagnostics_state
                        .host_last_disconnected_seconds[index],
                    last_disconnect_reason: self.diagnostics_state.host_last_disconnect_reason
                        [index],
                })
            }
            ManagementCommand::GetHistory { index } => self
                .diagnostics_state
                .history
                .iter()
                .rev()
                .nth(index as usize)
                .copied()
                .map(ManagementResponsePayload::History)
                .unwrap_or(ManagementResponsePayload::None),
            ManagementCommand::GetSchema => ManagementResponsePayload::Schema(ManagementSchema {
                version: SETTINGS_SCHEMA_VERSION,
                setting_count: SETTING_COUNT as u8,
                history_capacity: RUNTIME_HISTORY_CAPACITY as u8,
                usb_capacity: USB_INTERFACES.min(u8::MAX as usize) as u8,
                hash: SETTINGS_SCHEMA_HASH,
                firmware_major: crate::FIRMWARE_VERSION_MAJOR,
                firmware_minor: crate::FIRMWARE_VERSION_MINOR,
                firmware_patch: crate::FIRMWARE_VERSION_PATCH,
                capabilities: crate::management::MANAGEMENT_CAPABILITY_EIGHT_HOSTS
                    | crate::management::MANAGEMENT_CAPABILITY_COMPANION_EVENTS
                    | crate::management::MANAGEMENT_CAPABILITY_COMPUTER_TARGET_LINKS
                    | crate::management::MANAGEMENT_CAPABILITY_GUARDED_COMPUTER_SYNC,
            }),
            ManagementCommand::GetClientSession => {
                let host_id = match destination {
                    ManagementDestination::Ble(host_id) => Some(host_id),
                    ManagementDestination::WiredHid | ManagementDestination::DebugSerial => None,
                };
                ManagementResponsePayload::ClientSession(
                    crate::management::ManagementClientSession {
                        host_id,
                        device_id: self.device_id,
                        bond_generation: host_id.and_then(|host| self.bond_generation(host)),
                    },
                )
            }
            ManagementCommand::GetUpperBondState => {
                ManagementResponsePayload::UpperBondState(core::array::from_fn(|i| {
                    self.bond_generation(HostId(i as u8 + 5))
                }))
            }
            ManagementCommand::GetBondState => {
                ManagementResponsePayload::BondState(ManagementBondState {
                    generations: core::array::from_fn(|index| {
                        if index < 4 {
                            self.bond_generation(HostId(index as u8 + 1))
                        } else {
                            None
                        }
                    }),
                    wired_host: self.bridge.state().wired_ble_host,
                })
            }
            ManagementCommand::GetSetting { id, target }
            | ManagementCommand::SetSetting { id, target, .. }
                if result == ManagementResult::Ok =>
            {
                ManagementResponsePayload::Setting(ManagementSetting {
                    id,
                    target,
                    value: self.setting_value(id, target).unwrap_or_default(),
                })
            }
            ManagementCommand::SelectOutputTarget(_)
            | ManagementCommand::GetOutputTargetStatus
            | ManagementCommand::SetMirrorTarget(_)
            | ManagementCommand::ClearMirrorTarget
            | ManagementCommand::SetWiredHostLink { .. } => {
                ManagementResponsePayload::OutputTargetStatus(
                    self.management_output_target_status(),
                )
            }
            ManagementCommand::GetMirrorCandidate(candidate) if result == ManagementResult::Ok => {
                self.management_mirror_candidate(candidate)
                    .map(ManagementResponsePayload::MirrorCandidate)
                    .unwrap_or(ManagementResponsePayload::None)
            }
            _ => ManagementResponsePayload::Status(self.management_status()),
        }
    }

    pub(super) fn bond_generation(&self, host: HostId) -> Option<BondGeneration> {
        self.bridge.state().hosts.host(host)?.bond_generation
    }

    pub fn management_status(&self) -> ManagementStatus {
        let mut status = ManagementStatus::empty(
            u8::try_from(HOSTS.min(crate::ids::HOST_SLOT_COUNT))
                .unwrap_or(crate::ids::HOST_SLOT_MAX),
        );
        status.active_host = self.bridge.state().hosts.active_target();
        status.pairing_host = self.bridge.state().pairable_host();
        status.usb = self.management_usb_status();
        status.storage_health = self.storage_health;
        for index in 0..HOSTS.min(crate::ids::HOST_SLOT_COUNT) {
            let host_id = HostId((index + 1) as u8);
            if let Some(host) = self.bridge.state().hosts.host(host_id) {
                status.hosts[index] = host_status(host);
            }
        }
        status
    }

    fn management_mirror_candidate(
        &self,
        candidate: MirrorCandidateId,
    ) -> Option<ManagementMirrorCandidate> {
        let metadata = self.mirror.mirror_candidates.get(candidate)?;
        let selected = self.selected_mirror_candidate() == Some(candidate);
        let active = self.active_mirror_candidate() == Some(candidate);
        Some(ManagementMirrorCandidate {
            candidate,
            flags: 1
                | (u8::from(selected) << 1)
                | (u8::from(active) << 2)
                | (u8::from(metadata.synthetic) << 3),
            source_device: metadata.source_device.map(|device| device.0),
            vendor_id: metadata.stable_id.vendor_id,
            product_id: metadata.stable_id.product_id,
            profile_hash: metadata.profile_hash,
            descriptor_hash: metadata.stable_id.descriptor_hash,
        })
    }

    pub fn management_output_target_status(&self) -> ManagementOutputTargetStatus {
        let target = self.bridge.state().output_target;
        ManagementOutputTargetStatus {
            selected: ManagementOutputTarget::from(target.selected),
            active: target.active.map(ManagementOutputTarget::from),
            availability: target.availability,
            wired_ready: self.bridge.state().wired_availability
                == crate::output_target::OutputTargetAvailability::Ready,
            ready_ble_mask: self.bridge.ready_ble_mask(),
            effective_presentation: if self.active_mirror_candidate().is_some() {
                ManagementUsbPresentationKind::Mirror
            } else {
                ManagementUsbPresentationKind::Fallback
            },
            mirror_configured: self.bridge.state().mirror_target.is_some(),
            operation_id: target.transition_operation_id,
        }
    }

    fn management_host_info(&self, host_id: HostId) -> Option<ManagementHostInfo> {
        let host = self.bridge.state().hosts.host(host_id)?;
        let (selected_name, name_source) = if host.name.as_bytes().is_empty() {
            (host.discovered_name, 1)
        } else {
            (host.name, if host.automatic_name { 1 } else { 2 })
        };
        let name = core::str::from_utf8(selected_name.as_bytes())
            .ok()
            .and_then(|name| ManagementHostName::from_ascii(name).ok())
            .unwrap_or_else(ManagementHostName::empty);
        Some(ManagementHostInfo {
            host_id,
            status: host_status(host),
            name,
            name_source,
        })
    }

    fn management_usb_status(&self) -> ManagementUsbStatus {
        let interfaces = &self.bridge.state().usb_hid_interfaces;
        let mut device_count = 0usize;
        let mut keyboard_count = 0usize;
        for device in self.usb_devices() {
            device_count += 1;
            keyboard_count += usize::from(interfaces.iter().flatten().any(|interface| {
                interface.device_id == device.device_id
                    && (interface.flags & 0x02 != 0 || interface.led_output.is_some())
            }));
        }
        ManagementUsbStatus {
            device_count: device_count.min(u8::MAX as usize) as u8,
            interface_count: interfaces.iter().flatten().count().min(u8::MAX as usize) as u8,
            keyboard_count: keyboard_count.min(u8::MAX as usize) as u8,
        }
    }

    pub(super) fn management_usb_device(
        &self,
        requested_index: u8,
        name_offset: u8,
    ) -> Option<ManagementUsbDevice> {
        let selected = self.usb_devices().nth(requested_index as usize)?;
        let name = selected.name.as_bytes();
        let offset = (name_offset as usize).min(name.len());
        let chunk_len = (name.len() - offset).min(4);
        let mut name_chunk = [0; 4];
        name_chunk[..chunk_len].copy_from_slice(&name[offset..offset + chunk_len]);
        let mut flags = selected.flags | 0x01;
        for interface in self.bridge.state().usb_hid_interfaces.iter().flatten() {
            if interface.device_id == selected.device_id {
                flags |= interface.flags;
            }
        }
        Some(ManagementUsbDevice {
            index: requested_index,
            device_id: selected.device_id.0,
            flags,
            vendor_id: selected.vendor_id,
            product_id: selected.product_id,
            input_profile_id: selected.input_profile_id?,
            name_len: name.len().min(u8::MAX as usize) as u8,
            name_offset,
            name_chunk_len: chunk_len as u8,
            name_chunk,
        })
    }
}
