use hidshift::{ManagementHostInfo, ManagementUsbDevice, MirrorCandidateId, OutputTarget};

use super::*;

#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
pub(super) enum RefreshMode {
    Cached,
    Event,
    Manual,
}

impl AppState {
    pub(super) fn queue_refresh(&self, mode: RefreshMode) {
        if !self.connected.get_untracked() {
            return;
        }
        self.pending_refresh
            .update(|pending| *pending = Some(pending.map_or(mode, |old| old.max(mode))));
        if self.refreshing.get_untracked() {
            return;
        }
        self.refreshing.set(true);
        let state = self.clone();
        let connection = self.client.connection_id();
        spawn_local(async move {
            while state.client.connection_id() == connection {
                let Some(mode) = state.pending_refresh.get_untracked() else {
                    state.refreshing.set(false);
                    return;
                };
                state.pending_refresh.set(None);
                let page = state.page.get_untracked();
                let result = state.refresh_page(connection, page, mode).await;
                if state.client.connection_id() != connection {
                    return;
                }
                if result.is_err() {
                    state.finish(result, None);
                }
            }
        });
    }

    async fn refresh_page(
        &self,
        connection: u64,
        page: Page,
        mode: RefreshMode,
    ) -> Result<(), BrowserClientError> {
        let previous_output = self.output_status.get_untracked();
        let summary = self.load_summary(connection, mode).await;
        if summary.is_err() && self.client.connection_id() == connection {
            self.summary_failed.set(
                self.status.with_untracked(Option::is_none)
                    || self.output_status.with_untracked(Option::is_none),
            );
            self.schema_failed
                .set(self.schema.with_untracked(Option::is_none));
            if self.page.get_untracked() == Page::Inputs
                && self.usb_state.get_untracked() != SectionState::Loaded
            {
                self.usb_state.set(SectionState::Failed);
            }
            if self.page.get_untracked() == Page::Support
                && self.support_state.get_untracked() != SectionState::Loaded
            {
                self.support_state.set(SectionState::Failed);
            }
        }
        summary?;
        let output = self.output_status.get_untracked();
        if mode == RefreshMode::Event
            && let Some(previous) = previous_output
            && let Some(active) = output.and_then(|value| value.active)
            && previous.active != Some(active)
        {
            let locale = self.locale.get_untracked();
            let target = crate::app::current_target(
                output,
                &self.names.get_untracked(),
                self.native.get_untracked().as_ref(),
                locale,
            );
            self.is_error.set(false);
            self.message.set(match locale {
                Locale::Ja => format!("入力先を「{target}」へ切り替えました"),
                Locale::En => format!("Input switched to {target}"),
            });
        }
        if self.page.get_untracked() != page {
            return Ok(());
        }
        let manual = mode == RefreshMode::Manual;
        match page {
            Page::Destinations => self.load_timings(connection, manual).await?,
            Page::Inputs => self.load_input_overview(connection, mode).await?,
            Page::Support
                if manual || self.support_state.get_untracked() != SectionState::Loaded =>
            {
                if self.support_state.get_untracked() == SectionState::Failed {
                    self.support_state.set(SectionState::Loading);
                }
                let result = self.load_support(connection).await;
                if self.client.connection_id() == connection
                    && result.is_err()
                    && self.support_state.get_untracked() != SectionState::Loaded
                {
                    self.support_state.set(SectionState::Failed);
                }
                result?;
            }
            _ => {}
        }
        if self.page.get_untracked() == page {
            self.load_visible_settings(manual);
        }
        Ok(())
    }

    async fn load_summary(
        &self,
        connection: u64,
        mode: RefreshMode,
    ) -> Result<(), BrowserClientError> {
        let fresh = mode >= RefreshMode::Event;
        if mode != RefreshMode::Cached || self.status.get_untracked().is_none() {
            let payload = self
                .read(connection, ManagementCommand::GetStatus, fresh)
                .await?;
            let ManagementResponsePayload::Status(status) = payload else {
                return Err(missing_payload("status"));
            };
            self.update_status(status);
        }
        if mode != RefreshMode::Cached || self.output_status.get_untracked().is_none() {
            let payload = self
                .read(connection, ManagementCommand::GetOutputTargetStatus, fresh)
                .await?;
            let ManagementResponsePayload::OutputTargetStatus(output) = payload else {
                return Err(missing_payload("output status"));
            };
            self.update_output(output);
        }
        if let Err(error) = self
            .load_schema(connection, mode == RefreshMode::Manual)
            .await
        {
            if self.client.connection_id() != connection {
                return Err(error);
            }
            self.schema_failed
                .set(self.schema.with_untracked(Option::is_none));
            if self.page.get_untracked() == Page::Settings {
                return Err(error);
            }
        }
        if let Some(status) = self.status.get_untracked() {
            for (index, slot) in status
                .hosts
                .iter()
                .enumerate()
                .take(status.host_count as usize)
            {
                if slot.known
                    && (mode == RefreshMode::Manual
                        || (!crate::transport::is_tauri()
                            && (mode == RefreshMode::Event
                                || !self.hosts_loaded.get_untracked()[index])))
                {
                    let host = HostId(index as u8 + 1);
                    let payload = self
                        .read(connection, ManagementCommand::GetHostInfo(host), fresh)
                        .await?;
                    match payload {
                        ManagementResponsePayload::HostInfo(info) if info.host_id == host => {
                            self.update_host_info(info)
                        }
                        _ => return Err(missing_payload("host info")),
                    }
                }
            }
        }
        Ok(())
    }

    pub(super) fn update_status(&self, status: ManagementStatus) {
        if let Some(previous) = self.status.get_untracked() {
            if previous == status {
                return;
            }
            if previous.usb != status.usb {
                self.usb_stale.set(true);
                self.mirror_stale.set(true);
            }
            for (index, (old, new)) in previous.hosts.iter().zip(status.hosts).enumerate() {
                if old.connected != new.connected || old.known != new.known {
                    self.timings.update(|timings| timings[index] = None);
                }
                if old.known != new.known {
                    self.hosts_loaded.update(|loaded| loaded[index] = false);
                    self.names.update(|names| names[index].clear());
                    self.clear_target(SettingTarget::Destination(OutputTarget::Ble(HostId(
                        index as u8 + 1,
                    ))));
                }
            }
        }
        self.summary_failed.set(false);
        self.status.set(Some(status));
    }

    pub(super) fn update_output(&self, output: ManagementOutputTargetStatus) {
        let previous = self.output_status.get_untracked();
        if previous == Some(output) {
            return;
        }
        if previous.is_some_and(|old| {
            old.mirror_configured != output.mirror_configured
                || old.effective_presentation != output.effective_presentation
                || (output.mirror_configured && old.operation_id != output.operation_id)
        }) {
            self.mirror_stale.set(true);
        }
        self.summary_failed.set(false);
        self.output_status.set(Some(output));
    }

    pub(super) fn update_host_info(&self, info: ManagementHostInfo) {
        if let Some(index) = info
            .host_id
            .0
            .checked_sub(1)
            .map(usize::from)
            .filter(|&index| index < 4)
        {
            let name = String::from_utf8_lossy(info.name.as_bytes());
            if self.names.with_untracked(|names| names[index] != name) {
                self.names.update(|names| names[index] = name.into_owned());
            }
            self.hosts_loaded.update(|loaded| loaded[index] = true);
        }
    }

    async fn load_timings(&self, connection: u64, fresh: bool) -> Result<(), BrowserClientError> {
        if let Some(status) = self.status.get_untracked() {
            for (index, slot) in status
                .hosts
                .iter()
                .enumerate()
                .take(status.host_count as usize)
            {
                if self.page.get_untracked() != Page::Destinations {
                    break;
                }
                if slot.known
                    && !slot.connected
                    && (fresh || self.timings.get_untracked()[index].is_none())
                {
                    let host = HostId(index as u8 + 1);
                    let payload = self
                        .read(connection, ManagementCommand::GetHostTiming(host), fresh)
                        .await?;
                    match payload {
                        ManagementResponsePayload::HostTiming(timing) if timing.host_id == host => {
                            self.timings.update(|timings| timings[index] = Some(timing));
                        }
                        _ => return Err(missing_payload("host timing")),
                    }
                }
            }
        }
        Ok(())
    }

    async fn load_input_overview(
        &self,
        connection: u64,
        mode: RefreshMode,
    ) -> Result<(), BrowserClientError> {
        let manual = mode == RefreshMode::Manual;
        let fresh = mode >= RefreshMode::Event;
        let mut result = Ok(());
        if manual || self.usb_stale.get_untracked() {
            self.usb_stale.set(false);
            if self.usb_state.get_untracked() == SectionState::Failed {
                self.usb_state.set(SectionState::Loading);
            }
            result = self.load_usb_devices(connection, fresh).await;
            if self.client.connection_id() == connection && result.is_err() {
                self.usb_stale.set(true);
            }
            if self.client.connection_id() == connection
                && result.is_err()
                && self.usb_state.get_untracked() != SectionState::Loaded
            {
                self.usb_state.set(SectionState::Failed);
            }
        }
        if self.client.connection_id() == connection
            && self.page.get_untracked() == Page::Inputs
            && (manual || self.mirror_stale.get_untracked())
        {
            self.mirror_stale.set(false);
            if self.mirror_state.get_untracked() == SectionState::Failed {
                self.mirror_state.set(SectionState::Loading);
            }
            let mirror = self.load_mirror_candidates(connection, fresh).await;
            if self.client.connection_id() == connection && mirror.is_err() {
                self.mirror_stale.set(true);
            }
            if self.client.connection_id() == connection
                && mirror.is_err()
                && self.mirror_state.get_untracked() != SectionState::Loaded
            {
                self.mirror_state.set(SectionState::Failed);
            }
            result = result.and(mirror);
        }
        result
    }

    async fn load_usb_devices(
        &self,
        connection: u64,
        fresh: bool,
    ) -> Result<(), BrowserClientError> {
        let count = self
            .status
            .get_untracked()
            .map_or(0, |status| status.usb.device_count);
        let mut devices = Vec::new();
        for index in 0..count {
            let mut offset = 0;
            let mut name = Vec::new();
            let mut metadata = None;
            loop {
                if self.page.get_untracked() != Page::Inputs {
                    self.usb_stale.set(true);
                    return Ok(());
                }
                let payload = self
                    .read(
                        connection,
                        ManagementCommand::GetUsbDevice {
                            index,
                            name_offset: offset,
                        },
                        fresh,
                    )
                    .await?;
                let ManagementResponsePayload::UsbDevice(device) = payload else {
                    return Err(missing_payload("USB device"));
                };
                offset = next_usb_name_offset(metadata, device, index, offset)?;
                metadata.get_or_insert(device);
                name.extend_from_slice(device.name_chunk());
                if offset == device.name_len {
                    break;
                }
            }
            if let Some(device) = metadata {
                devices.push(UsbDeviceView {
                    index,
                    device_id: device.device_id,
                    vendor_id: device.vendor_id,
                    product_id: device.product_id,
                    flags: device.flags,
                    input_profile_id: device.input_profile_id,
                    name: String::from_utf8_lossy(&name).into_owned(),
                });
            }
        }
        if self
            .usb_devices
            .with_untracked(|current| *current != devices)
        {
            for previous in self.usb_devices.get_untracked() {
                if !devices
                    .iter()
                    .any(|device| same_input_profile(&previous, device))
                {
                    self.clear_target(SettingTarget::Input(previous.input_profile_id));
                }
            }
            self.usb_devices.set(devices);
        }
        self.usb_state.set(SectionState::Loaded);
        Ok(())
    }

    async fn load_mirror_candidates(
        &self,
        connection: u64,
        fresh: bool,
    ) -> Result<(), BrowserClientError> {
        let mut candidates = Vec::new();
        for index in 0..4 {
            if self.page.get_untracked() != Page::Inputs {
                self.mirror_stale.set(true);
                return Ok(());
            }
            let response = self
                .client
                .request(
                    connection,
                    ManagementCommand::GetMirrorCandidate(MirrorCandidateId(index)),
                    fresh,
                )
                .await?;
            if response.result == ManagementResult::NotFound {
                continue;
            }
            ensure_ok(response)?;
            let ManagementResponsePayload::MirrorCandidate(candidate) = response.payload else {
                return Err(missing_payload("mirror candidate"));
            };
            candidates.push(candidate);
        }
        if self
            .mirror_candidates
            .with_untracked(|current| *current != candidates)
        {
            self.mirror_candidates.set(candidates);
        }
        self.mirror_state.set(SectionState::Loaded);
        Ok(())
    }

    async fn load_support(&self, connection: u64) -> Result<(), BrowserClientError> {
        let payload = self
            .read(connection, ManagementCommand::GetDiagnostics, true)
            .await?;
        let ManagementResponsePayload::Diagnostics(value) = payload else {
            return Err(missing_payload("diagnostics"));
        };
        self.diagnostics.set(Some(value));
        let mut events = Vec::new();
        for index in 0..16 {
            if self.page.get_untracked() != Page::Support {
                return Ok(());
            }
            let response = self
                .client
                .request(connection, ManagementCommand::GetHistory { index }, true)
                .await?;
            if response.result == ManagementResult::NotFound {
                break;
            }
            ensure_ok(response)?;
            let ManagementResponsePayload::History(event) = response.payload else {
                return Err(missing_payload("history event"));
            };
            events.push(event);
        }
        self.history.set(events);
        self.support_state.set(SectionState::Loaded);
        Ok(())
    }

    pub(super) async fn load_schema(
        &self,
        connection: u64,
        fresh: bool,
    ) -> Result<ManagementSchema, BrowserClientError> {
        if !fresh && let Some(schema) = self.schema.get_untracked() {
            return Ok(schema);
        }
        let payload = self
            .read(connection, ManagementCommand::GetSchema, fresh)
            .await?;
        let ManagementResponsePayload::Schema(schema) = payload else {
            return Err(missing_payload("schema"));
        };
        if self.schema.get_untracked().is_some_and(|previous| {
            previous.hash != schema.hash
                || previous.version != schema.version
                || previous.setting_count != schema.setting_count
        }) || !schema.matches_settings_schema()
        {
            self.invalidate_settings();
        }
        self.schema_failed.set(false);
        self.schema.set(Some(schema));
        Ok(schema)
    }

    pub(super) async fn read(
        &self,
        connection: u64,
        command: ManagementCommand,
        fresh: bool,
    ) -> Result<ManagementResponsePayload, BrowserClientError> {
        let response = self.client.request(connection, command, fresh).await?;
        ensure_ok(response)?;
        Ok(response.payload)
    }
}

pub(super) fn missing_payload(name: &str) -> BrowserClientError {
    BrowserClientError::Protocol(format!("{name} payload missing"))
}

fn same_input_profile(a: &UsbDeviceView, b: &UsbDeviceView) -> bool {
    // Firmware can recycle the ID of an unplugged profile.
    a.input_profile_id == b.input_profile_id
        && a.device_id == b.device_id
        && a.vendor_id == b.vendor_id
        && a.product_id == b.product_id
}

fn next_usb_name_offset(
    first: Option<ManagementUsbDevice>,
    page: ManagementUsbDevice,
    index: u8,
    offset: u8,
) -> Result<u8, BrowserClientError> {
    let end = offset.checked_add(page.name_chunk_len);
    if page.index != index
        || page.name_offset != offset
        || first.is_some_and(|first| {
            first.device_id != page.device_id
                || first.input_profile_id != page.input_profile_id
                || first.vendor_id != page.vendor_id
                || first.product_id != page.product_id
                || first.name_len != page.name_len
        })
        || (page.name_chunk_len == 0 && offset != page.name_len)
    {
        return Err(missing_payload("consistent USB device page"));
    }
    end.filter(|end| *end <= page.name_len)
        .ok_or_else(|| missing_payload("USB name chunk"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usb_name_chunks_cannot_mix_devices_after_index_reuse() {
        let device = ManagementUsbDevice {
            index: 1,
            device_id: 2,
            flags: 1,
            vendor_id: 4,
            product_id: 5,
            input_profile_id: InputProfileId::new(1).unwrap(),
            name_len: 4,
            name_offset: 0,
            name_chunk_len: 2,
            name_chunk: Default::default(),
        };
        assert_eq!(next_usb_name_offset(None, device, 1, 0), Ok(2));
        let second = ManagementUsbDevice {
            name_offset: 2,
            ..device
        };
        assert_eq!(next_usb_name_offset(Some(device), second, 1, 2), Ok(4));
        assert!(next_usb_name_offset(Some(device), second, 1, 0).is_err());
        let replacement = ManagementUsbDevice {
            device_id: 3,
            ..second
        };
        assert!(next_usb_name_offset(Some(device), replacement, 1, 2).is_err());
    }
}
