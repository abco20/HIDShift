use hidshift::{
    ids::HostId,
    management::{
        ManagementBondState, ManagementCommand, ManagementCommand::*, ManagementResponse,
        ManagementResponsePayload as Payload, ManagementResult, ManagementSchema,
        ManagementSetting, ManagementSettingsBatch, ManagementStatus, ManagementUsbDevice,
    },
    output_target::OutputTarget,
    settings::{SettingId, SettingTarget},
};

use crate::inventory::{
    changed_host_slots, mirror_inventory_changed, same_usb_name_source, usb_name_page_end,
};

/// Confirmed management values for one connection. Callers own request
/// scheduling and decide when to bypass the cache for a fresh read.
#[derive(Default)]
pub struct ManagementCache {
    entries: Vec<(ManagementCommand, ManagementResponse)>,
    bond_state: Option<ManagementBondState>,
}

impl ManagementCache {
    pub fn get(&self, command: ManagementCommand) -> Option<ManagementResponse> {
        if let GetSettingsBatch {
            target,
            start_index,
        } = command
        {
            let page = ManagementSettingsBatch::from_values(target, start_index, |id| {
                self.setting(id, target)
            })?;
            return Some(ok(0, Payload::SettingsBatch(page)));
        }
        self.entries
            .iter()
            .find(|(key, _)| *key == command)
            .map(|(_, response)| *response)
    }

    fn payload(&self, command: ManagementCommand) -> Option<Payload> {
        self.get(command).map(|response| response.payload)
    }

    pub fn schema(&self) -> Option<ManagementSchema> {
        match self.payload(GetSchema)? {
            Payload::Schema(schema) => Some(schema),
            _ => None,
        }
    }

    pub fn bond_state(&self) -> Option<ManagementBondState> {
        self.bond_state
    }

    pub fn store_bond_state(
        &mut self,
        state: ManagementBondState,
    ) -> [bool; hidshift::ids::HOST_SLOT_COUNT] {
        let Some(previous) = self.bond_state.replace(state) else {
            return [false; hidshift::ids::HOST_SLOT_COUNT];
        };
        if previous.wired_host != state.wired_host {
            self.remove(GetOutputTargetStatus);
        }
        core::array::from_fn(|index| {
            let changed = previous.generations[index] != state.generations[index];
            if changed {
                self.invalidate_host(HostId(index as u8 + 1));
            }
            changed
        })
    }

    pub fn settings_schema_matches(&self) -> bool {
        self.schema()
            .is_some_and(ManagementSchema::matches_settings_schema)
    }

    pub fn setting(&self, id: SettingId, target: SettingTarget) -> Option<i32> {
        setting_from_payload(self.payload(GetSetting { id, target })?, id, target)
            .map(|setting| setting.value)
    }

    pub fn store_setting(&mut self, setting: ManagementSetting) {
        self.insert_setting(setting, 0);
    }

    /// Returns whether a schema change invalidated settings and any work based on them.
    pub fn store_schema(&mut self, schema: ManagementSchema, request_id: u8) -> bool {
        let invalidated = !schema.matches_settings_schema()
            || self
                .schema()
                .is_some_and(|old| !old.matches_settings_schema());
        if invalidated {
            self.entries
                .retain(|(key, _)| !matches!(key, GetSetting { .. }));
        }
        self.insert(GetSchema, ok(request_id, Payload::Schema(schema)));
        invalidated
    }

    fn insert_setting(&mut self, setting: ManagementSetting, request_id: u8) {
        self.insert(
            GetSetting {
                id: setting.id,
                target: setting.target,
            },
            ok(request_id, Payload::Setting(setting)),
        );
    }

    pub fn invalidate_setting_target(&mut self, target: SettingTarget) {
        self.entries.retain(
            |(key, _)| !matches!(key, GetSetting { target: cached, .. } if *cached == target),
        );
    }

    /// A write with no trustworthy acknowledgement may already have applied.
    pub fn invalidate_unconfirmed_write(&mut self, command: ManagementCommand) {
        match command {
            SetSetting { id, target, .. } => self.remove(GetSetting { id, target }),
            SetHostName { host_id, .. } => self.remove(GetHostInfo(host_id)),
            SetBondHostName(update) => {
                if let Some(state) = self.bond_state
                    && let Some(index) = state.generations.iter().position(|&generation| {
                        generation.is_some() && generation == update.generation()
                    })
                {
                    self.remove(GetHostInfo(HostId(index as u8 + 1)));
                }
            }
            SetWiredHostLink { .. } => self.remove(GetOutputTargetStatus),
            _ => {}
        }
    }

    pub fn invalidate_inventory(&mut self) {
        self.entries.retain(|(key, _)| {
            !is_input_inventory_read(*key) && !matches!(key, GetHostInfo(_) | GetHostTiming(_))
        });
    }

    fn remove(&mut self, command: ManagementCommand) {
        self.entries.retain(|(key, _)| *key != command);
    }

    fn insert(&mut self, command: ManagementCommand, response: ManagementResponse) {
        if let Some((_, entry)) = self.entries.iter_mut().find(|(key, _)| *key == command) {
            *entry = response;
        } else {
            self.entries.push((command, response));
        }
    }

    pub fn observe(&mut self, command: ManagementCommand, response: ManagementResponse) {
        if response.result != ManagementResult::Ok {
            match command {
                GetUsbDevice { index, name_offset }
                    if name_offset == 0 || response.result == ManagementResult::NotFound =>
                {
                    self.invalidate_usb_device(index);
                }
                GetMirrorCandidate(_) if response.result == ManagementResult::NotFound => {
                    self.insert(command, response);
                }
                GetSettingsBatch { target, .. } => self.invalidate_setting_target(target),
                _ => self.remove(command),
            }
            return;
        }
        let key = match (command, response.payload) {
            (GetBondState, Payload::BondState(mut state)) => {
                if let Some(previous) = self.bond_state {
                    state.set_upper_page(previous.upper_page());
                }
                self.store_bond_state(state);
                return;
            }
            (GetUpperBondState, Payload::UpperBondState(page)) => {
                if let Some(mut state) = self.bond_state {
                    state.set_upper_page(page);
                    self.store_bond_state(state);
                }
                return;
            }
            (GetSetting { id, target } | SetSetting { id, target, .. }, payload) => {
                let read = GetSetting { id, target };
                if setting_from_payload(payload, id, target).is_none() {
                    self.remove(read);
                    return;
                }
                read
            }
            (_, Payload::Status(status)) => {
                if let ForgetHost(host) = command {
                    self.invalidate_host(host);
                }
                self.observe_status(status);
                GetStatus
            }
            (_, Payload::OutputTargetStatus(status)) => {
                if matches!(command, SetMirrorTarget(_) | ClearMirrorTarget)
                    || matches!(self.payload(GetOutputTargetStatus), Some(Payload::OutputTargetStatus(old))
                        if mirror_inventory_changed(old, status))
                {
                    self.invalidate_mirror();
                }
                GetOutputTargetStatus
            }
            (_, Payload::HostInfo(info)) => GetHostInfo(info.host_id),
            (_, Payload::HostTiming(timing)) => GetHostTiming(timing.host_id),
            (
                GetSettingsBatch {
                    target,
                    start_index,
                },
                Payload::SettingsBatch(page),
            ) if target == page.target() && start_index == page.start_index() => {
                for setting in page.settings() {
                    self.insert_setting(setting, response.request_id);
                }
                return;
            }
            (GetSchema, Payload::Schema(schema)) => {
                self.store_schema(schema, response.request_id);
                return;
            }
            (GetUsbDevice { index, name_offset }, Payload::UsbDevice(device))
                if usb_name_page_end(None, device, index, name_offset).is_ok()
                    && self.observe_usb_device(command, device) =>
            {
                command
            }
            (GetMirrorCandidate(_), Payload::MirrorCandidate(_)) => command,
            _ => return,
        };
        self.insert(key, response);
    }

    fn observe_status(&mut self, status: ManagementStatus) {
        let Some(Payload::Status(previous)) = self.payload(GetStatus) else {
            return;
        };
        if previous.usb != status.usb {
            self.entries
                .retain(|(key, _)| !is_input_inventory_read(*key));
        }
        for (index, registration_changed) in changed_host_slots(&previous, &status) {
            let host = HostId(index as u8 + 1);
            if registration_changed {
                self.invalidate_host(host);
            } else {
                self.remove(GetHostTiming(host));
            }
        }
    }

    fn invalidate_host(&mut self, host: HostId) {
        self.entries.retain(|(key, _)| {
            !matches!(key,
                GetHostInfo(slot) |
                GetHostTiming(slot) |
                GetSetting { target: SettingTarget::Destination(OutputTarget::Ble(slot)), .. }
                if *slot == host
            )
        });
    }

    fn usb_first_page(&self, index: u8) -> Option<ManagementUsbDevice> {
        match self.payload(GetUsbDevice {
            index,
            name_offset: 0,
        })? {
            Payload::UsbDevice(device) => Some(device),
            _ => None,
        }
    }

    fn invalidate_usb_device(&mut self, index: u8) {
        let previous = self
            .usb_first_page(index)
            .map(|device| device.input_profile_id);
        self.entries.retain(|(command, _)| match command {
            GetUsbDevice { index: cached, .. } => *cached != index,
            GetSetting {
                target: SettingTarget::Input(profile),
                ..
            } => Some(*profile) != previous,
            _ => true,
        });
        self.invalidate_mirror();
    }

    fn observe_usb_device(
        &mut self,
        command: ManagementCommand,
        device: ManagementUsbDevice,
    ) -> bool {
        let first = self.usb_first_page(device.index);
        let changed_identity = first.is_some_and(|old| !same_usb_name_source(old, device));
        let changed_page =
            matches!(self.payload(command), Some(Payload::UsbDevice(old)) if old != device);
        if changed_identity || changed_page {
            self.invalidate_usb_device(device.index);
            self.invalidate_setting_target(SettingTarget::Input(device.input_profile_id));
        }
        // A continuation without its first page cannot establish an identity.
        device.name_offset == 0 || (first.is_some() && !changed_identity && !changed_page)
    }

    fn invalidate_mirror(&mut self) {
        self.entries
            .retain(|(key, _)| !matches!(key, GetMirrorCandidate(_)));
    }
}

fn is_input_inventory_read(command: ManagementCommand) -> bool {
    matches!(
        command,
        GetUsbDevice { .. }
            | GetMirrorCandidate(_)
            | GetSetting {
                target: SettingTarget::Input(_),
                ..
            }
    )
}

fn ok(request_id: u8, payload: Payload) -> ManagementResponse {
    ManagementResponse {
        request_id,
        result: ManagementResult::Ok,
        payload,
    }
}

pub fn setting_from_payload(
    payload: Payload,
    id: SettingId,
    target: SettingTarget,
) -> Option<ManagementSetting> {
    match payload {
        Payload::Setting(setting) if setting.id == id && setting.target == target => Some(setting),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hidshift::output_target::MirrorCandidateId;

    fn response(payload: Payload) -> ManagementResponse {
        ok(0, payload)
    }

    #[test]
    fn a_replaced_bond_invalidates_that_slots_cached_settings_and_name() {
        let mut cache = ManagementCache::default();
        let host = HostId(2);
        let target = SettingTarget::Destination(OutputTarget::Ble(host));
        let wired = SettingTarget::Destination(OutputTarget::Wired);
        let id = SettingId::DestinationPlatform;
        let state = |generation| ManagementBondState {
            generations: [
                None,
                hidshift::ids::BondGeneration::new(generation),
                None,
                None,
                None,
                None,
                None,
                None,
            ],
            wired_host: Some(host),
        };

        cache.observe(GetBondState, response(Payload::BondState(state(1))));
        for (target, value) in [(target, 3), (wired, 2)] {
            cache.store_setting(ManagementSetting { id, target, value });
        }
        cache.observe(
            GetHostInfo(host),
            response(Payload::HostInfo(
                hidshift::management::ManagementHostInfo {
                    host_id: host,
                    status: hidshift::management::ManagementHostStatus::empty(),
                    name: hidshift::management::ManagementHostName::from_ascii("Previous PC")
                        .unwrap(),
                    name_source: 1,
                },
            )),
        );

        cache.observe(GetBondState, response(Payload::BondState(state(2))));
        assert_eq!(cache.bond_state(), Some(state(2)));
        assert_eq!(cache.setting(id, target), None);
        assert_eq!(cache.get(GetHostInfo(host)), None);
        assert_eq!(cache.setting(id, wired), Some(2));
    }

    #[test]
    fn settings_are_cached_by_target_and_follow_confirmed_writes() {
        let mut cache = ManagementCache::default();
        let id = SettingId::DestinationPlatform;
        let target = SettingTarget::Destination(OutputTarget::Wired);
        let other = SettingTarget::Destination(OutputTarget::Ble(HostId(1)));
        let read = GetSetting { id, target };
        let write = SetSetting {
            expected_generation: None,
            id,
            target,
            value: 2,
        };
        let setting =
            |target, value| response(Payload::Setting(ManagementSetting { id, target, value }));

        cache.observe(read, setting(target, 0));
        cache.observe(GetSetting { id, target: other }, setting(other, 1));
        cache.observe(write, setting(target, 2));
        assert_eq!(cache.setting(id, target), Some(2));

        cache.observe(
            write,
            ManagementResponse {
                result: ManagementResult::InvalidSetting,
                ..response(Payload::None)
            },
        );
        assert_eq!(cache.setting(id, target), Some(2));

        cache.observe(write, setting(other, 3));
        assert_eq!(cache.setting(id, target), None);
        assert_eq!(cache.setting(id, other), Some(1));

        cache.observe(read, setting(target, 2));
        cache.invalidate_unconfirmed_write(write);
        assert_eq!(cache.setting(id, target), None);
    }

    #[test]
    fn cached_batches_follow_writes_and_profile_invalidation() {
        let mut cache = ManagementCache::default();
        let profile = hidshift::input_profile::InputProfileId::new(1).unwrap();
        let target = SettingTarget::Input(profile);
        let read = GetSettingsBatch {
            target,
            start_index: 0,
        };
        let id = SettingId::RemapFromUsage;
        let single = GetSetting { id, target };
        let mut status = ManagementStatus::empty(4);
        status.usb.device_count = 1;
        cache.observe(GetStatus, response(Payload::Status(status)));

        let page = ManagementSettingsBatch::from_values(target, 0, |_| Some(0)).unwrap();
        let initial = response(Payload::SettingsBatch(page));
        cache.observe(read, initial);
        assert_eq!(cache.get(read), Some(initial));
        assert!(cache.get(single).is_some());
        assert!(
            cache
                .get(GetSettingsBatch {
                    target,
                    start_index: page.next_index().unwrap()
                })
                .is_none()
        );

        let updated = response(Payload::Setting(ManagementSetting {
            id,
            target,
            value: 42,
        }));
        cache.observe(
            SetSetting {
                expected_generation: None,
                id,
                target,
                value: 42,
            },
            updated,
        );
        assert_eq!(cache.get(single), Some(updated));
        let Payload::SettingsBatch(page) = cache.get(read).unwrap().payload else {
            panic!("expected cached settings batch");
        };
        assert_eq!(
            page.settings().find(|entry| entry.id == id).unwrap().value,
            42
        );

        status.usb.device_count = 0;
        cache.observe(GetStatus, response(Payload::Status(status)));
        assert!(cache.get(read).is_none());
        assert!(cache.get(single).is_none());
    }

    fn usb_device(device_id: u8, name_offset: u8) -> ManagementUsbDevice {
        ManagementUsbDevice {
            index: 0,
            device_id,
            flags: 1,
            vendor_id: 1,
            product_id: 2,
            input_profile_id: hidshift::input_profile::InputProfileId::new(1).unwrap(),
            name_len: 8,
            name_offset,
            name_chunk_len: 4,
            name_chunk: [b'a'; 4],
        }
    }

    #[test]
    fn replacing_a_usb_device_invalidates_cached_name_pages_at_the_same_index() {
        let mut cache = ManagementCache::default();
        let page = |name_offset| GetUsbDevice {
            index: 0,
            name_offset,
        };
        let usb_response = |device_id, name_offset| {
            response(Payload::UsbDevice(usb_device(device_id, name_offset)))
        };
        cache.observe(page(0), usb_response(1, 0));
        cache.observe(page(4), usb_response(1, 4));
        cache.observe(page(0), usb_response(2, 0));

        assert_eq!(cache.get(page(0)), Some(usb_response(2, 0)));
        assert_eq!(cache.get(page(4)), None);

        cache.observe(page(4), usb_response(1, 4));
        assert_eq!(cache.get(page(0)), None);
        cache.observe(page(0), usb_response(2, 0));
        assert_eq!(cache.get(page(4)), None);
    }

    #[test]
    fn inventory_notification_invalidates_same_count_usb_and_host_details() {
        let mut cache = ManagementCache::default();
        let summary = response(Payload::Status(ManagementStatus::empty(4)));
        cache.observe(GetStatus, summary);
        let usb = GetUsbDevice {
            index: 0,
            name_offset: 0,
        };
        cache.observe(usb, response(Payload::UsbDevice(usb_device(1, 0))));
        let timing = GetHostTiming(HostId(1));
        cache.observe(
            timing,
            response(Payload::HostTiming(
                hidshift::management::ManagementHostTiming {
                    host_id: HostId(1),
                    last_connected_seconds: 1,
                    last_disconnected_seconds: 2,
                    last_disconnect_reason: 0,
                },
            )),
        );
        cache.invalidate_inventory();
        assert_eq!(cache.get(usb), None);
        assert_eq!(cache.get(timing), None);
        assert_eq!(cache.get(GetStatus), Some(summary));
    }

    #[test]
    fn an_incompatible_schema_invalidates_previously_cached_settings() {
        let mut cache = ManagementCache::default();
        let mut schema = hidshift::management::ManagementSchema {
            version: hidshift::settings::SETTINGS_SCHEMA_VERSION,
            setting_count: hidshift::settings::SETTING_COUNT as u8,
            history_capacity: 16,
            usb_capacity: 4,
            hash: hidshift::settings::SETTINGS_SCHEMA_HASH,
            firmware_major: 1,
            firmware_minor: 0,
            firmware_patch: 0,
            capabilities: 0,
        };
        let schema_response = |schema| response(Payload::Schema(schema));
        cache.observe(GetSchema, schema_response(schema));
        assert!(cache.settings_schema_matches());
        let id = SettingId::DestinationPlatform;
        let target = SettingTarget::Destination(OutputTarget::Wired);
        let read = GetSetting { id, target };
        cache.observe(
            read,
            response(Payload::Setting(ManagementSetting {
                id,
                target,
                value: 2,
            })),
        );
        schema.firmware_patch += 1;
        assert!(!cache.store_schema(schema, 0));
        assert!(cache.get(read).is_some());

        schema.hash ^= 1;
        assert!(cache.store_schema(schema, 0));
        assert!(!cache.settings_schema_matches());
        assert!(cache.get(read).is_none());

        schema.hash ^= 1;
        assert!(cache.store_schema(schema, 0));
        assert!(cache.settings_schema_matches());
    }

    #[test]
    fn usb_changes_invalidate_cached_absent_mirror_candidates() {
        let mut cache = ManagementCache::default();
        let mut status = ManagementStatus::empty(4);
        cache.observe(GetStatus, response(Payload::Status(status)));
        let candidate = GetMirrorCandidate(MirrorCandidateId(0));
        let missing = ManagementResponse {
            result: ManagementResult::NotFound,
            ..response(Payload::None)
        };
        cache.observe(candidate, missing);
        assert_eq!(cache.get(candidate), Some(missing));
        status.usb.device_count += 1;
        cache.observe(GetStatus, response(Payload::Status(status)));
        assert!(cache.get(candidate).is_none());
    }
}
