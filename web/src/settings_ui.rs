use std::rc::Rc;

use hidshift::settings::{
    SettingDescriptor, SettingId, SettingTarget, SettingValueKind, setting_descriptor,
};
use leptos::prelude::*;
use send_wrapper::SendWrapper;

use crate::app::{section_status, text};
use crate::setting_catalog::{
    DESTINATION_CHORDS, DESTINATION_KEYS, DESTINATION_MEDIA, INPUT_KEYS, INPUT_MEDIA,
};
use crate::state::{AppState, Locale, SectionState, SettingEdit};

mod controls;
use controls::{choice_label, setting_copy, shortcut_control, usage_control};

type EditValue = SendWrapper<Rc<dyn Fn(i32)>>;

#[component]
pub(crate) fn TargetSettings(
    #[prop(optional)] device_button: bool,
    state: AppState,
    target: SettingTarget,
    flags: u8,
    locale: Locale,
) -> impl IntoView {
    let status_state = state.clone();
    let status = Memo::new(move |_| status_state.setting_section(target, flags));
    let notice_state = state.clone();
    view! {
        {move || {
            if notice_state.connected.get() && notice_state.settings_schema_mismatched() {
                return view! { <p class="hint">{text(locale,
                    "本体とアプリの設定形式が異なります。対応するバージョンに更新してください。",
                    "The device and app use different settings schemas. Update them to compatible versions.",
                )}</p> }.into_any();
            }
            section_status(notice_state.connected.get(), status.get(), locale).into_any()
        }}
        <Show when=move || status.get() == SectionState::Loaded>
            {setting_groups(state.clone(), target, flags, locale,device_button)}
        </Show>
    }
}

fn setting_groups(
    state: AppState,
    target: SettingTarget,
    flags: u8,
    locale: Locale,
    device_button: bool,
) -> impl IntoView {
    use SettingId::*;
    let basics: &[SettingId] = &[BootTarget, RestoreLastTarget, AutoReconnect, LogLevel];
    let buttons: &[SettingId] = &[ButtonShortAction, ButtonLongAction, ButtonVeryLongAction];
    let layout: &[SettingId] = &[PhysicalKeyboardLayout];
    let platform: &[SettingId] = &[
        DestinationPlatform,
        DestinationKeyboardLayout,
        DestinationModifierPreset,
    ];
    let mouse: &[SettingId] = &[MouseSensitivityPercent, ScrollMultiplierPercent];
    let shortcut: &[SettingId] = &[TargetSwitchShortcut];
    let group = |title, ids: &[SettingId]| {
        view! {
            <section class="setting-group">
                <div class="setting-group-title"><h3>{title}</h3></div>
                <div class="settings-list">
                    {ids.iter().map(|&id| view! { <SettingControl state=state.clone() target id locale/> }).collect_view()}
                </div>
            </section>
        }
    };
    let keys = text(locale, "キーの割り当て", "Key remaps");
    let media = text(locale, "メディアキー", "Media remaps");
    let shortcuts = text(locale, "ショートカット", "Shortcuts");
    let platform_title = text(locale, "OSと配列", "Platform & layout");
    view! {
        <div class="settings-panel">
            {match target {
                SettingTarget::Global if device_button => group(text(locale,"本体ボタン","Device button"),buttons).into_any(),
                SettingTarget::Global => group(text(locale,"基本","Basic"),basics).into_any(),
                SettingTarget::Input(_) => view! {
                    {(flags & 0x02 != 0).then(|| view! {
                        {group(platform_title, layout)}
                        <RemapGroup state=state.clone() target pairs=INPUT_KEYS title=keys locale/>
                        {group(shortcuts, shortcut)}
                    })}
                    {(flags & 0x04 != 0).then(|| group(text(locale, "マウスとスクロール", "Mouse & scroll"), mouse))}
                    {(flags & 0x08 != 0).then(|| view! {
                        <RemapGroup state=state.clone() target pairs=INPUT_MEDIA title=media locale/>
                    })}
                }.into_any(),
                SettingTarget::Destination(_) => view! {
                    {group(platform_title, platform)}
                    <RemapGroup state=state.clone() target pairs=DESTINATION_KEYS title=keys locale/>
                    <RemapGroup state=state.clone() target pairs=DESTINATION_MEDIA title=media locale/>
                    <RemapGroup state=state.clone() target pairs=DESTINATION_CHORDS title=shortcuts locale/>
                }.into_any(),
            }}
        </div>
    }
}

fn edit_value(state: AppState, id: SettingId, target: SettingTarget) -> EditValue {
    SendWrapper::new(Rc::new(move |value| {
        state.edit_settings(&[SettingEdit { id, target, value }]);
    }))
}

#[component]
fn SettingControl(
    state: AppState,
    target: SettingTarget,
    id: SettingId,
    locale: Locale,
) -> impl IntoView {
    let value_state = state.clone();
    let value = Memo::new(move |_| value_state.setting_value(id, target));
    let pending_state = state.clone();
    let disabled = Signal::derive(move || pending_state.setting_pending(id, target));
    let update = edit_value(state, id, target);
    let descriptor = setting_descriptor(id);
    let (label, description) = setting_copy(descriptor, locale);
    view! {
        <article class="setting-row">
            <div class="setting-copy"><h4>{label}{descriptor.restart_required.then(|| view! { <span class="restart-badge">{text(locale, "再起動後に反映", "Restart required")}</span> })}</h4><p>{description}</p></div>
            <div class="setting-control">
                {move || value.get().map(|value| {
                    let update = update.clone();
                    match descriptor.kind {
                        SettingValueKind::Bool => view! {
                            <label class="switch"><input type="checkbox" aria-label=label prop:checked=value != 0 disabled=move || disabled.get() on:change=move |event| update(i32::from(event_target_checked(&event)))/><span></span><strong>{if value != 0 { text(locale, "オン", "On") } else { text(locale, "オフ", "Off") }}</strong></label>
                        }.into_any(),
                        SettingValueKind::Choice => view! {
                            <select aria-label=label disabled=move || disabled.get() on:change=move |event| {
                                if let Ok(value) = event_target_value(&event).parse() { update(value); }
                            }>{descriptor.choices.iter().map(|choice| view! {
                                <option value=choice.value selected=choice.value == value>{choice_label(descriptor.id, *choice, locale)}</option>
                            }).collect_view()}</select>
                        }.into_any(),
                        SettingValueKind::Integer => controls::range_control(descriptor, value, disabled, update, locale, label).into_any(),
                        SettingValueKind::HidUsage => usage_control(descriptor, Some(value), disabled, update, locale, label, "—").into_any(),
                        SettingValueKind::KeyboardShortcut => shortcut_control(Some(value), disabled, update, locale, label, true).into_any(),
                    }
                })}
            </div>
        </article>
    }
}

type RulePair = (SettingId, SettingId);

fn rule_configured(source: Option<i32>, destination: Option<i32>) -> bool {
    source.is_some_and(|value| value != 0) || destination.is_some_and(|value| value != 0)
}

fn available_slot(
    state: &AppState,
    target: SettingTarget,
    pairs: &[RulePair],
    drafts: &[SettingId],
) -> Option<SettingId> {
    pairs.iter().find_map(|&(source, destination)| {
        (!drafts.contains(&source)
            && !rule_configured(
                state.setting_value(source, target),
                state.setting_value(destination, target),
            )
            && !state.setting_pending(source, target)
            && !state.setting_pending(destination, target))
        .then_some(source)
    })
}

#[component]
fn RemapGroup(
    state: AppState,
    target: SettingTarget,
    pairs: &'static [RulePair],
    title: &'static str,
    locale: Locale,
) -> impl IntoView {
    let drafts = RwSignal::new(Vec::new());
    let add_state = state.clone();
    let available =
        Memo::new(move |_| drafts.with(|drafts| available_slot(&add_state, target, pairs, drafts)));
    view! {
        <section class="setting-group">
            <div class="setting-group-title"><h3>{title}</h3></div>
            <div class="remap-list">
                {pairs.iter().map(|&pair| view! { <RuleSlot state=state.clone() target pair pairs drafts locale/> }).collect_view()}
            </div>
            <button type="button" class="secondary compact" disabled=move || available.get().is_none()
                on:click=move |_| {
                    if let Some(source) = available.get_untracked() { drafts.update(|drafts| drafts.push(source)); }
                }>{text(locale, "+ ルールを追加", "+ Add rule")}</button>
        </section>
    }
}

#[component]
fn RuleSlot(
    state: AppState,
    target: SettingTarget,
    pair: RulePair,
    pairs: &'static [RulePair],
    drafts: RwSignal<Vec<SettingId>>,
    locale: Locale,
) -> impl IntoView {
    let (source, destination) = pair;
    let view_state = state.clone();
    let configured = Memo::new(move |_| {
        rule_configured(
            view_state.setting_value(source, target),
            view_state.setting_value(destination, target),
        )
    });
    let row_state = state.clone();
    let draft = Memo::new(move |_| drafts.with(|drafts| drafts.contains(&source)));
    view! {
        <Show when=move || configured.get() || draft.get()>
            <RuleRow state=row_state.clone() target pair pairs drafts draft locale/>
        </Show>
    }
}

#[component]
fn RuleRow(
    state: AppState,
    target: SettingTarget,
    pair: RulePair,
    pairs: &'static [RulePair],
    drafts: RwSignal<Vec<SettingId>>,
    draft: Memo<bool>,
    locale: Locale,
) -> impl IntoView {
    let (source, destination) = pair;
    let source_draft = RwSignal::new(None);
    let destination_draft = RwSignal::new(None);
    let source_state = state.clone();
    let destination_state = state.clone();
    let pending = {
        let state = state.clone();
        Signal::derive(move || {
            state.setting_pending(source, target) || state.setting_pending(destination, target)
        })
    };
    let conflict_state = state.clone();
    let conflict = Memo::new(move |_| {
        draft.get()
            && source_draft.get().is_some_and(|value| {
                value != 0
                    && pairs.iter().any(|&(other, _)| {
                        other != source
                            && conflict_state.setting_value(other, target) == Some(value)
                    })
            })
    });
    let save = {
        let state = state.clone();
        move |_| {
            if conflict.get_untracked() {
                return;
            }
            if let (Some(source_value), Some(destination_value)) = (
                source_draft.get_untracked(),
                destination_draft.get_untracked(),
            ) && source_value != 0
            {
                // Write the destination first so a new rule never briefly
                // suppresses its source before the destination is assigned.
                state.edit_settings(&[
                    SettingEdit {
                        id: destination,
                        target,
                        value: destination_value,
                    },
                    SettingEdit {
                        id: source,
                        target,
                        value: source_value,
                    },
                ]);
                drafts.update(|drafts| drafts.retain(|&id| id != source));
            }
        }
    };
    let clear = move |_| {
        if draft.get_untracked() {
            drafts.update(|drafts| drafts.retain(|&id| id != source));
        } else {
            state.edit_settings(&[
                SettingEdit {
                    id: source,
                    target,
                    value: 0,
                },
                SettingEdit {
                    id: destination,
                    target,
                    value: 0,
                },
            ]);
        }
    };
    view! {
        <div class="remap-row">
            <RuleField state=source_state target id=source draft local=source_draft pending locale source=true/>
            <span class="remap-arrow" aria-hidden="true">"→"</span>
            <RuleField state=destination_state target id=destination draft local=destination_draft pending locale source=false/>
            <div class="remap-actions">
                <Show when=move || draft.get()>
                    <button type="button" class="compact" disabled=move || conflict.get() || source_draft.get().is_none_or(|value| value == 0) || destination_draft.get().is_none()
                        on:click=save.clone()>{text(locale, "保存", "Save")}</button>
                </Show>
                <button type="button" class="quiet compact" disabled=move || pending.get() on:click=clear>
                    {move || if draft.get() { text(locale, "取り消す", "Cancel") } else { text(locale, "削除", "Delete") }}
                </button>
            </div>
            {move || conflict.get().then(||view!{
                <small class="rule-error" role="alert">{text(locale,"変更元が別のルールと重複しています。","This source is already assigned to another rule.")}</small>
            })}
        </div>
    }
}

#[component]
fn RuleField(
    state: AppState,
    target: SettingTarget,
    id: SettingId,
    draft: Memo<bool>,
    local: RwSignal<Option<i32>>,
    pending: Signal<bool>,
    locale: Locale,
    source: bool,
) -> impl IntoView {
    let value_state = state.clone();
    let value = Memo::new(move |_| {
        if draft.get() {
            local.get()
        } else {
            value_state.setting_value(id, target)
        }
    });
    let edit = edit_value(state, id, target);
    let update: EditValue = SendWrapper::new(Rc::new(move |value| {
        if draft.get_untracked() {
            local.set(Some(value));
        } else {
            edit(value);
        }
    }));
    let label = if source {
        text(locale, "変更元キー", "Source key")
    } else {
        text(locale, "変更先キー", "Target key")
    };
    let zero = if source {
        text(locale, "未設定", "Unassigned")
    } else {
        text(locale, "入力を無効化", "Suppress input")
    };
    let descriptor = setting_descriptor(id);
    view! {
        <div class="setting-control remap-field">
            <span>{label}</span>
            {(descriptor.kind == SettingValueKind::HidUsage && descriptor.max <= 255).then(|| {
                controls::record_key(update.clone(),pending,locale,source)
            })}
            {move || if descriptor.kind == SettingValueKind::KeyboardShortcut {
                shortcut_control(value.get(), pending, update.clone(), locale, label, !source).into_any()
            } else {
                usage_control(descriptor, value.get(), pending, update.clone(), locale, label, zero).into_any()
            }}
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_rule_that_suppresses_input_or_has_a_legacy_target_remains_visible() {
        assert!(rule_configured(Some(4), Some(0)));
        assert!(rule_configured(Some(0), Some(4)));
        assert!(!rule_configured(Some(0), Some(0)));
    }
}
