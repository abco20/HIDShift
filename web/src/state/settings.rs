use super::refresh::missing_payload;
use super::*;
use crate::setting_catalog::descriptors;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct SettingEdit {
    pub id: SettingId,
    pub target: SettingTarget,
    pub value: i32,
}

impl SettingEdit {
    fn command(self) -> ManagementCommand {
        ManagementCommand::SetSetting {
            id: self.id,
            target: self.target,
            value: self.value,
        }
    }

    fn matches(self, id: SettingId, target: SettingTarget) -> bool {
        self.id == id && self.target == target
    }
}

impl AppState {
    pub fn setting_value(&self, id: SettingId, target: SettingTarget) -> Option<i32> {
        self.setting_edits
            .with(|edits| {
                edits
                    .iter()
                    .find(|(_, edit)| edit.matches(id, target))
                    .map(|(_, edit)| edit.value)
            })
            .or_else(|| {
                self.settings
                    .with(|settings| find_setting(settings, id, target))
            })
    }

    pub fn setting_pending(&self, id: SettingId, target: SettingTarget) -> bool {
        self.setting_edits
            .with(|edits| edits.iter().any(|(_, edit)| edit.matches(id, target)))
    }

    pub fn setting_section(&self, target: SettingTarget, flags: u8) -> SectionState {
        if self.settings_schema_mismatched() {
            return SectionState::Failed;
        }
        if self.settings.with(|values| {
            descriptors(target, flags)
                .all(|descriptor| find_setting(values, descriptor.id, target).is_some())
        }) {
            SectionState::Loaded
        } else if self.schema_failed.get()
            || self.setting_errors.with(|errors| errors.contains(&target))
        {
            SectionState::Failed
        } else {
            SectionState::Loading
        }
    }

    pub fn settings_schema_mismatched(&self) -> bool {
        self.schema
            .with(|schema| schema.is_some_and(|schema| !schema.matches_settings_schema()))
    }

    pub fn target_expanded(&self, target: SettingTarget) -> bool {
        self.expanded.with(|targets| targets.contains(&target))
    }

    pub fn toggle_target(&self, target: SettingTarget) {
        self.expanded.update(|targets| {
            if targets.contains(&target) {
                targets.retain(|item| *item != target);
            } else {
                targets.push(target);
            }
        });
        self.load_visible_settings(false);
    }

    fn visible_target(&self, target: SettingTarget) -> bool {
        let expanded = || {
            self.expanded
                .with_untracked(|targets| targets.contains(&target))
        };
        match (self.page.get_untracked(), target) {
            (Page::Settings, SettingTarget::Global) => true,
            (Page::Inputs, SettingTarget::Input(profile)) => {
                expanded()
                    && self.usb_devices.with_untracked(|devices| {
                        devices
                            .iter()
                            .any(|device| device.input_profile_id == profile)
                    })
            }
            (Page::Destinations, SettingTarget::Destination(_)) => expanded(),
            _ => false,
        }
    }

    pub(super) fn clear_target(&self, target: SettingTarget) {
        self.expanded
            .update(|targets| targets.retain(|item| *item != target));
        self.settings
            .update(|settings| settings.retain(|entry| entry.target != target));
        self.setting_edits
            .update(|edits| edits.retain(|(_, edit)| edit.target != target));
        self.setting_jobs
            .update(|jobs| jobs.retain(|(_, item)| *item != target));
        self.setting_errors
            .update(|errors| errors.retain(|item| *item != target));
        if self.undo.with_untracked(|undo| {
            undo.as_ref()
                .is_some_and(|edits| edits.iter().any(|edit| edit.target == target))
        }) {
            self.undo.set(None);
        }
    }

    pub(super) fn invalidate_settings(&self) {
        self.settings.set(Vec::new());
        self.setting_edits.set(Vec::new());
        self.setting_jobs.set(Vec::new());
        self.setting_errors.set(Vec::new());
        self.undo.set(None);
    }

    fn next_setting_job(&self) -> u64 {
        let id = self.setting_job_id.get_untracked().wrapping_add(1);
        self.setting_job_id.set(id);
        id
    }

    pub(super) fn load_visible_settings(&self, fresh: bool) {
        if !self.connected.get_untracked()
            || !self.schema.with_untracked(|schema| {
                schema.is_some_and(|schema| schema.matches_settings_schema())
            })
        {
            return;
        }
        if self.page.get_untracked() == Page::Settings {
            self.load_setting_target(SettingTarget::Global, fresh);
            return;
        }
        for target in self.expanded.get_untracked() {
            if !self.visible_target(target) {
                continue;
            }
            self.load_setting_target(target, fresh);
        }
    }

    fn load_setting_target(&self, target: SettingTarget, fresh: bool) {
        let loaded = || {
            self.settings.with_untracked(|values| {
                hidshift::SETTING_DESCRIPTORS
                    .iter()
                    .filter(|descriptor| descriptor.scope == target.scope())
                    .all(|descriptor| find_setting(values, descriptor.id, target).is_some())
            })
        };
        if (!fresh && loaded())
            || self
                .setting_jobs
                .with_untracked(|jobs| jobs.iter().any(|(_, item)| *item == target))
        {
            return;
        }
        let job = (self.next_setting_job(), target);
        self.setting_jobs.update(|jobs| jobs.push(job));
        self.setting_errors
            .update(|errors| errors.retain(|item| *item != target));
        let state = self.clone();
        let connection = self.client.connection_id();
        spawn_local(async move {
            let result = state.fetch_setting_target(connection, job, fresh).await;
            if state.client.connection_id() == connection && state.has_setting_job(job) {
                state
                    .setting_jobs
                    .update(|jobs| jobs.retain(|item| *item != job));
                if result.is_err() && state.visible_target(target) {
                    state.setting_errors.update(|errors| errors.push(target));
                    state.finish(result, None);
                }
            }
        });
    }

    fn has_setting_job(&self, job: (u64, SettingTarget)) -> bool {
        self.setting_jobs.with_untracked(|jobs| jobs.contains(&job))
    }

    async fn fetch_setting_target(
        &self,
        connection: u64,
        job: (u64, SettingTarget),
        fresh: bool,
    ) -> Result<(), BrowserClientError> {
        let (_, target) = job;
        let mut next_index = Some(0);
        while let Some(start_index) = next_index {
            let Some(response) = self
                .client
                .request_if(
                    connection,
                    ManagementCommand::GetSettingsBatch {
                        target,
                        start_index,
                    },
                    fresh,
                    || self.has_setting_job(job) && self.visible_target(target),
                )
                .await?
            else {
                break;
            };
            if !self.has_setting_job(job) || !self.visible_target(target) {
                break;
            }
            ensure_ok(response)?;
            let ManagementResponsePayload::SettingsBatch(page) = response.payload else {
                return Err(missing_payload("settings batch"));
            };
            self.settings.update(|settings| {
                for value in page.settings() {
                    upsert_setting(
                        settings,
                        SettingEdit {
                            id: value.id,
                            target,
                            value: value.value,
                        },
                    );
                }
            });
            next_index = page.next_index();
        }
        Ok(())
    }

    fn store_setting(&self, edit: SettingEdit) {
        if self
            .settings
            .with_untracked(|settings| find_setting(settings, edit.id, edit.target))
            == Some(edit.value)
        {
            return;
        }
        self.settings
            .update(|settings| upsert_setting(settings, edit));
    }

    pub fn edit_settings(&self, edits: &[SettingEdit]) {
        self.apply_setting_edits(edits, false);
    }

    pub fn can_undo(&self) -> bool {
        self.undo.with(|undo| {
            undo.as_ref().is_some_and(|edits| {
                edits
                    .iter()
                    .all(|edit| !self.setting_pending(edit.id, edit.target))
            })
        })
    }

    pub fn undo(&self) {
        if let Some(edits) = self.undo.get_untracked() {
            self.apply_setting_edits(&edits, true);
        }
    }

    fn apply_setting_edits(&self, edits: &[SettingEdit], undoing: bool) {
        if !self.connected.get_untracked()
            || !self.schema.with_untracked(|schema| {
                schema.is_some_and(|schema| schema.matches_settings_schema())
            })
            || edits
                .iter()
                .any(|edit| untrack(|| self.setting_pending(edit.id, edit.target)))
        {
            return;
        }
        let (edits, mut previous): (Vec<_>, Vec<_>) = self.settings.with_untracked(|values| {
            edits
                .iter()
                .filter_map(|&edit| {
                    let value = find_setting(values, edit.id, edit.target)?;
                    (edit.value != value).then_some((edit, SettingEdit { value, ..edit }))
                })
                .unzip()
        });
        if edits.is_empty() {
            return;
        }
        if undoing {
            self.undo.set(None);
        }
        let job = self.next_setting_job();
        self.setting_edits
            .update(|pending| pending.extend(edits.iter().map(|edit| (job, *edit))));
        let state = self.clone();
        let connection = self.client.connection_id();
        spawn_local(async move {
            let result = state
                .write_settings(connection, job, &edits, &previous)
                .await;
            if state.client.connection_id() != connection {
                return;
            }
            let current = edits.iter().all(|edit| state.has_edit(job, *edit));
            state
                .setting_edits
                .update(|pending| pending.retain(|(id, _)| *id != job));
            if !current {
                return;
            }
            if result.is_ok() {
                previous.reverse();
                state.undo.set(Some(previous));
            } else if undoing && state.undo.with_untracked(Option::is_none) {
                state.undo.set(Some(edits));
            }
            state.finish(result, Some(("変更を保存しました", "Saved")));
        });
    }

    fn has_edit(&self, job: u64, edit: SettingEdit) -> bool {
        self.setting_edits
            .with_untracked(|pending| pending.contains(&(job, edit)))
    }

    async fn write_settings(
        &self,
        connection: u64,
        job: u64,
        edits: &[SettingEdit],
        previous: &[SettingEdit],
    ) -> Result<(), BrowserClientError> {
        for (index, &edit) in edits.iter().enumerate() {
            if !self.has_edit(job, edit) {
                return Err(BrowserClientError::Disconnected);
            }
            let response = self
                .client
                .request_if(connection, edit.command(), false, || {
                    self.has_edit(job, edit)
                })
                .await;
            if !self.has_edit(job, edit) || self.client.connection_id() != connection {
                return Err(BrowserClientError::Disconnected);
            }
            let response =
                response.and_then(|response| response.ok_or(BrowserClientError::Disconnected));
            match response {
                Ok(response) if response.result != ManagementResult::Ok => {
                    // The protocol writes fields individually. Restore any field
                    // already acknowledged when its partner is rejected.
                    for (&restore, &original) in previous[..index].iter().zip(edits).rev() {
                        let result = self
                            .client
                            .request_if(connection, restore.command(), false, || {
                                self.has_edit(job, original)
                            })
                            .await;
                        if self.client.connection_id() != connection
                            || !self.has_edit(job, original)
                        {
                            continue;
                        }
                        if let Ok(Some(response)) = result
                            && response.result == ManagementResult::Ok
                            && let Ok(value) =
                                setting_value(response.payload, restore.id, restore.target)
                        {
                            self.store_setting(SettingEdit { value, ..restore });
                        } else {
                            self.reconcile_setting(connection, job, original).await;
                        }
                    }
                    return ensure_ok(response);
                }
                Ok(response) => match setting_value(response.payload, edit.id, edit.target) {
                    Ok(value) => self.store_setting(SettingEdit { value, ..edit }),
                    Err(error) => self.confirm_setting(connection, job, edit, error).await?,
                },
                Err(error) => self.confirm_setting(connection, job, edit, error).await?,
            }
        }
        Ok(())
    }

    async fn confirm_setting(
        &self,
        connection: u64,
        job: u64,
        edit: SettingEdit,
        error: BrowserClientError,
    ) -> Result<(), BrowserClientError> {
        // A lost acknowledgement leaves the result unknown. Check only the
        // affected value and continue a paired edit if the write was applied.
        if self.reconcile_setting(connection, job, edit).await == Some(edit.value) {
            Ok(())
        } else {
            Err(error)
        }
    }

    async fn reconcile_setting(&self, connection: u64, job: u64, edit: SettingEdit) -> Option<i32> {
        let response = self
            .client
            .request_if(
                connection,
                ManagementCommand::GetSetting {
                    id: edit.id,
                    target: edit.target,
                },
                true,
                || self.has_edit(job, edit),
            )
            .await;
        if self.client.connection_id() != connection || !self.has_edit(job, edit) {
            return None;
        }
        let value = match response {
            Ok(Some(response)) if response.result == ManagementResult::Ok => {
                setting_value(response.payload, edit.id, edit.target).ok()
            }
            _ => None,
        };
        if let Some(value) = value {
            self.store_setting(SettingEdit { value, ..edit });
        } else {
            self.settings
                .update(|settings| settings.retain(|entry| !entry.matches(edit.id, edit.target)));
            self.setting_errors.update(|errors| {
                if !errors.contains(&edit.target) {
                    errors.push(edit.target);
                }
            });
        }
        value
    }
}

fn find_setting(settings: &[SettingEdit], id: SettingId, target: SettingTarget) -> Option<i32> {
    settings
        .iter()
        .find(|entry| entry.matches(id, target))
        .map(|entry| entry.value)
}

fn upsert_setting(settings: &mut Vec<SettingEdit>, edit: SettingEdit) {
    if let Some(entry) = settings
        .iter_mut()
        .find(|entry| edit.matches(entry.id, entry.target))
    {
        entry.value = edit.value;
    } else {
        settings.push(edit);
    }
}

fn setting_value(
    payload: ManagementResponsePayload,
    id: SettingId,
    target: SettingTarget,
) -> Result<i32, BrowserClientError> {
    if let ManagementResponsePayload::Setting(value) = payload
        && value.id == id
        && value.target == target
    {
        return Ok(value.value);
    }
    Err(missing_payload("setting"))
}

#[cfg(test)]
mod tests {
    use futures_util::FutureExt;

    use super::*;

    fn edit() -> SettingEdit {
        SettingEdit {
            id: SettingId::DestinationPlatform,
            target: SettingTarget::Destination(hidshift::OutputTarget::Ble(HostId(1))),
            value: 2,
        }
    }

    #[test]
    fn a_reused_target_does_not_revive_an_invalidated_setting_job() {
        Owner::new().with(|| {
            let state = AppState::with_preferences(Locale::En, Theme::System);
            let edit = edit();
            let old_job = state.next_setting_job();
            state.setting_jobs.set(vec![(old_job, edit.target)]);
            state.setting_edits.set(vec![(old_job, edit)]);
            state.clear_target(edit.target);
            let new_job = state.next_setting_job();
            state.setting_jobs.set(vec![(new_job, edit.target)]);
            state.setting_edits.set(vec![(new_job, edit)]);

            assert!(!state.has_setting_job((old_job, edit.target)));
            assert!(!state.has_edit(old_job, edit));
            assert!(state.has_setting_job((new_job, edit.target)));
            assert!(state.has_edit(new_job, edit));
        });
    }

    #[test]
    fn an_unconfirmed_write_invalidates_the_value_for_reload() {
        Owner::new().with(|| {
            let state = AppState::with_preferences(Locale::En, Theme::System);
            let edit = edit();
            let job = state.next_setting_job();
            state.store_setting(SettingEdit { value: 1, ..edit });
            state.setting_edits.set(vec![(job, edit)]);
            let result = state
                .confirm_setting(
                    state.client.connection_id(),
                    job,
                    edit,
                    BrowserClientError::Timeout,
                )
                .now_or_never();

            assert_eq!(result, Some(Err(BrowserClientError::Timeout)));
            assert!(state.settings.with_untracked(Vec::is_empty));
            assert!(
                state
                    .setting_errors
                    .with_untracked(|errors| errors.contains(&edit.target))
            );
        });
    }
}
