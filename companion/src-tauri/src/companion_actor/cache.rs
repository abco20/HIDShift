use hidshift::{
    HostId, ManagementCommand, ManagementOutputTargetStatus, ManagementResponse,
    ManagementResponsePayload, ManagementResult, ManagementSettingsBatch, ManagementStatus,
    ManagementUsbDevice, OutputTarget, SettingTarget,
};

/// Successful reads for the current physical connection. The actor owns
/// invalidation so tray actions and WebView writes share the same cache.
#[derive(Default)]
pub(super) struct ManagementCache {
    entries: Vec<(ManagementCommand, ManagementResponse)>,
}

impl ManagementCache {
    pub(super) fn get(&self, command: ManagementCommand) -> Option<ManagementResponse> {
        if let ManagementCommand::GetSettingsBatch {
            target,
            start_index,
        } = command
        {
            let page = ManagementSettingsBatch::from_values(target, start_index, |id| {
                let response = self.get(ManagementCommand::GetSetting { id, target })?;
                match response.payload {
                    ManagementResponsePayload::Setting(setting) => Some(setting.value),
                    _ => None,
                }
            })?;
            return Some(ManagementResponse {
                request_id: 0,
                result: ManagementResult::Ok,
                payload: ManagementResponsePayload::SettingsBatch(page),
            });
        }
        self.entries
            .iter()
            .find(|(key, _)| *key == command)
            .map(|(_, response)| *response)
    }

    fn insert(&mut self, command: ManagementCommand, response: ManagementResponse) {
        if let Some((_, entry)) = self.entries.iter_mut().find(|(key, _)| *key == command) {
            *entry = response;
        } else {
            self.entries.push((command, response));
        }
    }

    pub(super) fn observe(&mut self, command: ManagementCommand, response: ManagementResponse) {
        use ManagementCommand::*;
        if response.result != ManagementResult::Ok {
            if matches!(command, GetMirrorCandidate(_))
                && response.result == ManagementResult::NotFound
            {
                self.insert(command, response);
            } else if let GetSettingsBatch { target, .. } = command {
                self.entries.retain(|(key, _)| {
                    !matches!(key, GetSetting { target: cached, .. } if *cached == target)
                });
            } else {
                self.entries.retain(|(key, _)| *key != command);
            }
            return;
        }
        let key = match response.payload {
            ManagementResponsePayload::Status(status) => {
                self.observe_status(status);
                GetStatus
            }
            ManagementResponsePayload::OutputTargetStatus(status) => {
                self.observe_output(status);
                if matches!(command, SetMirrorTarget(_) | ClearMirrorTarget) {
                    self.invalidate_mirror();
                }
                GetOutputTargetStatus
            }
            ManagementResponsePayload::HostInfo(info) => GetHostInfo(info.host_id),
            ManagementResponsePayload::HostTiming(timing) => GetHostTiming(timing.host_id),
            ManagementResponsePayload::Setting(setting) => GetSetting {
                id: setting.id,
                target: setting.target,
            },
            ManagementResponsePayload::SettingsBatch(page) => {
                for setting in page.settings() {
                    self.insert(
                        GetSetting {
                            id: setting.id,
                            target: setting.target,
                        },
                        ManagementResponse {
                            payload: ManagementResponsePayload::Setting(setting),
                            ..response
                        },
                    );
                }
                return;
            }
            ManagementResponsePayload::Schema(_) => GetSchema,
            ManagementResponsePayload::UsbDevice(device)
                if matches!(command, GetUsbDevice { .. }) =>
            {
                self.observe_usb_device(command, device);
                command
            }
            ManagementResponsePayload::MirrorCandidate(_)
                if matches!(command, GetMirrorCandidate(_)) =>
            {
                command
            }
            _ => return,
        };
        self.insert(key, response);
    }

    fn observe_status(&mut self, status: ManagementStatus) {
        let Some(ManagementResponse {
            payload: ManagementResponsePayload::Status(previous),
            ..
        }) = self.get(ManagementCommand::GetStatus)
        else {
            return;
        };
        if previous.usb != status.usb {
            self.entries.retain(|(key, _)| {
                !matches!(
                    key,
                    ManagementCommand::GetUsbDevice { .. }
                        | ManagementCommand::GetSetting {
                            target: SettingTarget::Input(_),
                            ..
                        }
                )
            });
            self.invalidate_mirror();
        }
        for (index, (old, new)) in previous.hosts.iter().zip(status.hosts).enumerate() {
            let host = HostId(index as u8 + 1);
            if old.connected != new.connected || old.known != new.known {
                self.entries
                    .retain(|(key, _)| *key != ManagementCommand::GetHostTiming(host));
            }
            if old.known != new.known {
                self.entries.retain(|(key, _)| !matches!(key,
                    ManagementCommand::GetHostInfo(slot) |
                    ManagementCommand::GetSetting { target: SettingTarget::Destination(OutputTarget::Ble(slot)), .. }
                    if *slot == host
                ));
            }
        }
    }

    fn observe_usb_device(&mut self, command: ManagementCommand, device: ManagementUsbDevice) {
        if let Some(ManagementResponse {
            payload: ManagementResponsePayload::UsbDevice(old),
            ..
        }) = self.get(command)
            && old != device
        {
            self.entries.retain(|(key, _)| {
                !matches!(key,
                    ManagementCommand::GetSetting { target: SettingTarget::Input(profile), .. }
                        if *profile == old.input_profile_id || *profile == device.input_profile_id
                )
            });
        }
    }

    fn observe_output(&mut self, status: ManagementOutputTargetStatus) {
        if let Some(ManagementResponse {
            payload: ManagementResponsePayload::OutputTargetStatus(old),
            ..
        }) = self.get(ManagementCommand::GetOutputTargetStatus)
            && (old.mirror_configured != status.mirror_configured
                || old.effective_presentation != status.effective_presentation
                || (status.mirror_configured && old.operation_id != status.operation_id))
        {
            self.invalidate_mirror();
        }
    }

    fn invalidate_mirror(&mut self) {
        self.entries
            .retain(|(key, _)| !matches!(key, ManagementCommand::GetMirrorCandidate(_)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hidshift::{ManagementSetting, MirrorCandidateId, SettingId};

    fn response(payload: ManagementResponsePayload) -> ManagementResponse {
        ManagementResponse {
            request_id: 0,
            result: ManagementResult::Ok,
            payload,
        }
    }

    #[test]
    fn settings_are_cached_by_target_and_write_acknowledgements_update_them() {
        let mut cache = ManagementCache::default();
        let id = SettingId::DestinationPlatform;
        let target = SettingTarget::Destination(OutputTarget::Wired);
        let read = ManagementCommand::GetSetting { id, target };
        let initial = response(ManagementResponsePayload::Setting(ManagementSetting {
            id,
            target,
            value: 0,
        }));
        cache.observe(read, initial);
        let updated = response(ManagementResponsePayload::Setting(ManagementSetting {
            id,
            target,
            value: 2,
        }));
        cache.observe(
            ManagementCommand::SetSetting {
                id,
                target,
                value: 2,
            },
            updated,
        );
        assert_eq!(cache.get(read), Some(updated));
        assert!(
            cache
                .get(ManagementCommand::GetSetting {
                    id,
                    target: SettingTarget::Destination(OutputTarget::Ble(HostId(1)))
                })
                .is_none()
        );
    }

    #[test]
    fn cached_batches_follow_writes_and_profile_invalidation() {
        let mut cache = ManagementCache::default();
        let profile = hidshift::InputProfileId::new(1).unwrap();
        let target = SettingTarget::Input(profile);
        let read = ManagementCommand::GetSettingsBatch {
            target,
            start_index: 0,
        };
        let id = SettingId::RemapFromUsage;
        let single = ManagementCommand::GetSetting { id, target };
        let mut status = ManagementStatus::empty(4);
        status.usb.device_count = 1;
        cache.observe(
            ManagementCommand::GetStatus,
            response(ManagementResponsePayload::Status(status)),
        );

        let page = ManagementSettingsBatch::from_values(target, 0, |_| Some(0)).unwrap();
        let initial = response(ManagementResponsePayload::SettingsBatch(page));
        cache.observe(read, initial);
        assert_eq!(cache.get(read), Some(initial));
        assert!(cache.get(single).is_some());
        assert!(
            cache
                .get(ManagementCommand::GetSettingsBatch {
                    target,
                    start_index: page.next_index().unwrap()
                })
                .is_none()
        );

        let updated = response(ManagementResponsePayload::Setting(ManagementSetting {
            id,
            target,
            value: 42,
        }));
        cache.observe(
            ManagementCommand::SetSetting {
                id,
                target,
                value: 42,
            },
            updated,
        );
        assert_eq!(cache.get(single), Some(updated));
        let ManagementResponsePayload::SettingsBatch(page) = cache.get(read).unwrap().payload
        else {
            panic!("expected cached settings batch");
        };
        assert_eq!(
            page.settings().find(|entry| entry.id == id).unwrap().value,
            42
        );

        status.usb.device_count = 0;
        cache.observe(
            ManagementCommand::GetStatus,
            response(ManagementResponsePayload::Status(status)),
        );
        assert!(cache.get(read).is_none());
        assert!(cache.get(single).is_none());
    }

    #[test]
    fn usb_changes_invalidate_cached_absent_mirror_candidates() {
        let mut cache = ManagementCache::default();
        let mut status = ManagementStatus::empty(4);
        cache.observe(
            ManagementCommand::GetStatus,
            response(ManagementResponsePayload::Status(status)),
        );
        let candidate = ManagementCommand::GetMirrorCandidate(MirrorCandidateId(0));
        let missing = ManagementResponse {
            result: ManagementResult::NotFound,
            ..response(ManagementResponsePayload::None)
        };
        cache.observe(candidate, missing);
        assert_eq!(cache.get(candidate), Some(missing));
        status.usb.device_count += 1;
        cache.observe(
            ManagementCommand::GetStatus,
            response(ManagementResponsePayload::Status(status)),
        );
        assert!(cache.get(candidate).is_none());
    }
}
