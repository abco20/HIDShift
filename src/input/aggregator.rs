use heapless::Vec;

use crate::ids::{DeviceId, InterfaceId, ReportId};

use super::{
    ConsumerState, InputError, MouseButtons, PhysicalInputState, PhysicalKeyboardState,
    StandardInputFrame,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ReportInputState {
    device_id: DeviceId,
    interface_id: InterfaceId,
    report_id: Option<ReportId>,
    keyboard: PhysicalKeyboardState,
    mouse_buttons: MouseButtons,
    consumer: ConsumerState,
    consumer_suppressed: bool,
    consumer_generation: u64,
}

impl ReportInputState {
    const fn new(frame: &StandardInputFrame, report_id: Option<ReportId>) -> Self {
        Self {
            device_id: frame.device_id,
            interface_id: frame.interface_id,
            report_id,
            keyboard: PhysicalKeyboardState::new(),
            mouse_buttons: MouseButtons::empty(),
            consumer: ConsumerState::new(),
            consumer_suppressed: false,
            consumer_generation: 0,
        }
    }

    fn is_neutral(&self) -> bool {
        self.keyboard.modifiers.is_empty()
            && self.keyboard.keys().is_empty()
            && self.mouse_buttons == MouseButtons::empty()
            && self.consumer.active.is_none()
    }

    fn visible_consumer(&self) -> ConsumerState {
        if self.consumer_suppressed {
            ConsumerState::new()
        } else {
            self.consumer
        }
    }
}

/// Tracks one report per interface and a shared pool for additional held reports.
/// The default pool keeps the embedded data plane within its state size budget.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InputAggregator<const DEVICES: usize, const ADDITIONAL_REPORTS: usize = 1> {
    interfaces: [Option<ReportInputState>; DEVICES],
    additional_reports: Vec<ReportInputState, ADDITIONAL_REPORTS>,
    aggregate: PhysicalInputState,
    active_sources: usize,
    next_consumer_generation: u64,
}

pub(crate) struct PreparedInputFrame<const DEVICES: usize, const ADDITIONAL_REPORTS: usize = 1> {
    index: Option<usize>,
    entry: Option<ReportInputState>,
    aggregate: Option<PhysicalInputState>,
    active_sources: usize,
    next_consumer_generation: u64,
}

impl<const DEVICES: usize, const ADDITIONAL_REPORTS: usize>
    PreparedInputFrame<DEVICES, ADDITIONAL_REPORTS>
{
    pub(crate) fn aggregate<'a>(
        &'a self,
        current: &'a InputAggregator<DEVICES, ADDITIONAL_REPORTS>,
    ) -> &'a PhysicalInputState {
        self.aggregate.as_ref().unwrap_or(&current.aggregate)
    }
}

impl<const DEVICES: usize, const ADDITIONAL_REPORTS: usize>
    InputAggregator<DEVICES, ADDITIONAL_REPORTS>
{
    pub const fn new() -> Self {
        Self {
            interfaces: [None; DEVICES],
            additional_reports: Vec::new(),
            aggregate: PhysicalInputState::new(),
            active_sources: 0,
            next_consumer_generation: 1,
        }
    }

    pub const fn aggregate(&self) -> &PhysicalInputState {
        &self.aggregate
    }

    pub(crate) fn suppress_held_consumer(&mut self) {
        for entry in self
            .interfaces
            .iter_mut()
            .flatten()
            .chain(&mut self.additional_reports)
        {
            entry.consumer_suppressed = entry.consumer.active.is_some();
        }
        self.aggregate.consumer = ConsumerState::new();
    }

    pub fn apply_frame(&mut self, frame: &StandardInputFrame) -> Result<(), InputError> {
        let prepared = self.prepare_frame(None, frame)?;
        self.commit_frame(prepared);
        Ok(())
    }

    /// Applies a numbered HID report. Each report ID owns its held inputs
    /// independently within the interface. Returns `DeviceCapacity` if the
    /// interface slots or shared pool for additional held reports are full.
    pub fn apply_report_frame(
        &mut self,
        report_id: ReportId,
        frame: &StandardInputFrame,
    ) -> Result<(), InputError> {
        let prepared = self.prepare_frame(Some(report_id), frame)?;
        self.commit_frame(prepared);
        Ok(())
    }

    pub(crate) fn prepare_frame(
        &self,
        report_id: Option<ReportId>,
        frame: &StandardInputFrame,
    ) -> Result<PreparedInputFrame<DEVICES, ADDITIONAL_REPORTS>, InputError> {
        let same_interface = |entry: &ReportInputState| {
            entry.device_id == frame.device_id && entry.interface_id == frame.interface_id
        };
        let interface_index = self
            .interfaces
            .iter()
            .position(|entry| entry.as_ref().is_some_and(same_interface));
        let existing_index = interface_index.and_then(|index| {
            if self.interfaces[index].is_some_and(|entry| entry.report_id == report_id) {
                Some(index)
            } else {
                self.additional_reports
                    .iter()
                    .position(|entry| same_interface(entry) && entry.report_id == report_id)
                    .map(|index| DEVICES + index)
            }
        });
        let existing = existing_index.and_then(|index| self.entry(index));
        let existing_buttons =
            existing.map_or_else(MouseButtons::empty, |entry| entry.mouse_buttons);
        let buttons_changed = frame
            .mouse
            .is_some_and(|mouse| mouse.buttons != existing_buttons);
        // Relative movement alone does not need a persistent slot.
        if frame.keyboard.is_none() && frame.consumer.is_none() && !buttons_changed {
            return Ok(self.unchanged_frame());
        }

        let mut next_entry = existing
            .copied()
            .unwrap_or_else(|| ReportInputState::new(frame, report_id));
        if let Some(keyboard) = &frame.keyboard {
            next_entry.keyboard.replace_with_frame(keyboard)?;
        }
        if let Some(mouse) = frame.mouse {
            next_entry.mouse_buttons = mouse.buttons;
        }
        if let Some(consumer) = frame.consumer {
            next_entry.consumer_suppressed &= next_entry.consumer.active == consumer.active;
            next_entry.consumer.active = consumer.active;
            next_entry.consumer_generation = self.next_consumer_generation;
        }

        let neutral = report_id.is_some() && next_entry.is_neutral();
        if neutral && existing_index.is_none() {
            return Ok(self.unchanged_frame());
        }
        let index = match (existing_index, interface_index) {
            (Some(index), _) => index,
            (None, Some(index))
                if self.interfaces[index]
                    .is_some_and(|entry| entry.report_id.is_some() && entry.is_neutral()) =>
            {
                index
            }
            (None, Some(_)) if !self.additional_reports.is_full() => {
                DEVICES + self.additional_reports.len()
            }
            (None, Some(_)) => return Err(InputError::DeviceCapacity),
            (None, None) => self
                .interfaces
                .iter()
                .position(Option::is_none)
                .ok_or(InputError::DeviceCapacity)?,
        };
        // Retain the interface slot until detach, and recycle released report slots.
        let replacement = (index < DEVICES || !neutral).then_some(next_entry);
        let occupied = self.entry(index).is_some();

        let mut aggregate = self.aggregate;
        let only_source = self.active_sources == usize::from(occupied);
        if frame.keyboard.is_some() {
            aggregate.keyboard = if only_source {
                next_entry.keyboard
            } else {
                rebuild_keyboard(self.entries_replacing(index, replacement.as_ref()))?
            };
        }
        if buttons_changed {
            aggregate.mouse.buttons = if only_source {
                next_entry.mouse_buttons
            } else {
                self.entries_replacing(index, replacement.as_ref())
                    .fold(MouseButtons::empty(), |buttons, entry| {
                        merge_buttons(buttons, entry.mouse_buttons)
                    })
            };
        }
        if frame.consumer.is_some() {
            aggregate.consumer = if only_source {
                next_entry.visible_consumer()
            } else {
                rebuild_consumer(self.entries_replacing(index, replacement.as_ref()))
            };
        }
        Ok(PreparedInputFrame {
            index: Some(index),
            entry: replacement,
            aggregate: Some(aggregate),
            active_sources: self.active_sources + usize::from(replacement.is_some())
                - usize::from(occupied),
            next_consumer_generation: if frame.consumer.is_some() {
                self.next_consumer_generation.wrapping_add(1)
            } else {
                self.next_consumer_generation
            },
        })
    }

    fn unchanged_frame(&self) -> PreparedInputFrame<DEVICES, ADDITIONAL_REPORTS> {
        PreparedInputFrame {
            index: None,
            entry: None,
            aggregate: None,
            active_sources: self.active_sources,
            next_consumer_generation: self.next_consumer_generation,
        }
    }

    pub(crate) fn commit_frame(
        &mut self,
        prepared: PreparedInputFrame<DEVICES, ADDITIONAL_REPORTS>,
    ) {
        if let Some(index) = prepared.index {
            if let Some(slot) = self.interfaces.get_mut(index) {
                *slot = prepared.entry;
            } else {
                let index = index - DEVICES;
                match prepared.entry {
                    Some(entry) if index == self.additional_reports.len() => {
                        self.additional_reports
                            .push(entry)
                            .expect("prepared report fits in the pool");
                    }
                    Some(entry) => self.additional_reports[index] = entry,
                    None => {
                        self.additional_reports.remove(index);
                    }
                }
            }
        }
        if let Some(aggregate) = prepared.aggregate {
            self.aggregate = aggregate;
        }
        self.active_sources = prepared.active_sources;
        self.next_consumer_generation = prepared.next_consumer_generation;
    }

    pub fn remove_device(&mut self, device_id: DeviceId) -> bool {
        self.remove_devices(core::slice::from_ref(&device_id))
    }

    pub(crate) fn remove_devices(&mut self, device_ids: &[DeviceId]) -> bool {
        self.remove_matching(|entry| device_ids.contains(&entry.device_id))
    }

    pub fn remove_interface(&mut self, interface_id: InterfaceId) -> bool {
        self.remove_matching(|entry| entry.interface_id == interface_id)
    }

    fn remove_matching(&mut self, matches: impl Fn(&ReportInputState) -> bool) -> bool {
        let remaining = self.entries().flatten().filter(|entry| !matches(entry));
        let active_sources = remaining.clone().count();
        if active_sources == self.active_sources {
            return false;
        }
        let Ok(keyboard) = rebuild_keyboard(remaining.clone()) else {
            return false;
        };
        let buttons = remaining
            .clone()
            .fold(MouseButtons::empty(), |buttons, entry| {
                merge_buttons(buttons, entry.mouse_buttons)
            });
        let consumer = rebuild_consumer(remaining);

        for entry in &mut self.interfaces {
            if entry.as_ref().is_some_and(&matches) {
                *entry = None;
            }
        }
        self.additional_reports.retain(|entry| !matches(entry));
        self.aggregate = PhysicalInputState::new();
        self.aggregate.keyboard = keyboard;
        self.aggregate.mouse.buttons = buttons;
        self.aggregate.consumer = consumer;
        self.active_sources = active_sources;
        true
    }

    fn entry(&self, index: usize) -> Option<&ReportInputState> {
        match self.interfaces.get(index) {
            Some(entry) => entry.as_ref(),
            None => self.additional_reports.get(index - DEVICES),
        }
    }

    fn entries(&self) -> impl Iterator<Item = Option<&ReportInputState>> + Clone {
        self.interfaces
            .iter()
            .map(Option::as_ref)
            .chain(self.additional_reports.iter().map(Some))
    }

    fn entries_replacing<'a>(
        &'a self,
        index: usize,
        replacement: Option<&'a ReportInputState>,
    ) -> impl Iterator<Item = &'a ReportInputState> {
        // A new additional report is staged at the end of the pool.
        self.entries()
            .chain(core::iter::once(None))
            .enumerate()
            .filter_map(move |(i, entry)| if i == index { replacement } else { entry })
    }
}

fn rebuild_keyboard<'a>(
    entries: impl Iterator<Item = &'a ReportInputState>,
) -> Result<PhysicalKeyboardState, InputError> {
    let mut keyboard = PhysicalKeyboardState::new();
    for entry in entries {
        keyboard.modifiers |= entry.keyboard.modifiers;
        for key in entry.keyboard.keys().iter().copied() {
            keyboard.press_key(key)?;
        }
    }
    Ok(keyboard)
}

fn merge_buttons(left: MouseButtons, right: MouseButtons) -> MouseButtons {
    MouseButtons::from_bits_truncate(left.bits() | right.bits())
}

fn rebuild_consumer<'a>(entries: impl Iterator<Item = &'a ReportInputState>) -> ConsumerState {
    let mut consumer = ConsumerState::new();
    let mut newest_generation = None;
    for entry in entries {
        let visible = entry.visible_consumer();
        if visible.active.is_some()
            && newest_generation.is_none_or(|generation| {
                generation_is_newer_or_equal(entry.consumer_generation, generation)
            })
        {
            consumer = visible;
            newest_generation = Some(entry.consumer_generation);
        }
    }
    consumer
}

const fn generation_is_newer_or_equal(left: u64, right: u64) -> bool {
    left.wrapping_sub(right) < (1u64 << 63)
}

impl<const DEVICES: usize, const ADDITIONAL_REPORTS: usize> Default
    for InputAggregator<DEVICES, ADDITIONAL_REPORTS>
{
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::{
        ConsumerFrame, ConsumerUsage, KeyUsage, KeyboardFrame, ModifierState, MouseFrame,
        MouseMovement,
    };

    #[test]
    fn keyboard_union_survives_multiple_devices() {
        let mut aggregator = InputAggregator::<4>::new();
        let mut keyboard_a = KeyboardFrame::new(ModifierState::LEFT_SHIFT);
        keyboard_a.push_key(KeyUsage(0x04)).unwrap();
        aggregator
            .apply_frame(&StandardInputFrame {
                device_id: DeviceId(1),
                interface_id: InterfaceId(1),
                keyboard: Some(keyboard_a),
                mouse: None,
                consumer: None,
            })
            .unwrap();

        let mut keyboard_b = KeyboardFrame::new(ModifierState::RIGHT_ALT);
        keyboard_b.push_key(KeyUsage(0x05)).unwrap();
        aggregator
            .apply_frame(&StandardInputFrame {
                device_id: DeviceId(2),
                interface_id: InterfaceId(2),
                keyboard: Some(keyboard_b),
                mouse: None,
                consumer: None,
            })
            .unwrap();

        assert_eq!(
            aggregator.aggregate().keyboard.modifiers,
            ModifierState::LEFT_SHIFT | ModifierState::RIGHT_ALT
        );
        assert_eq!(
            aggregator.aggregate().keyboard.keys(),
            &[KeyUsage(0x04), KeyUsage(0x05)]
        );
    }

    #[test]
    fn removing_device_keeps_other_device_state() {
        let mut aggregator = InputAggregator::<4>::new();
        aggregator
            .apply_frame(&StandardInputFrame {
                device_id: DeviceId(1),
                interface_id: InterfaceId(1),
                keyboard: Some({
                    let mut frame = KeyboardFrame::new(ModifierState::empty());
                    frame.push_key(KeyUsage(0x04)).unwrap();
                    frame
                }),
                mouse: Some(MouseFrame {
                    buttons: MouseButtons::LEFT,
                    movement: MouseMovement::neutral(),
                }),
                consumer: None,
            })
            .unwrap();
        aggregator
            .apply_frame(&StandardInputFrame {
                device_id: DeviceId(2),
                interface_id: InterfaceId(2),
                keyboard: Some({
                    let mut frame = KeyboardFrame::new(ModifierState::empty());
                    frame.push_key(KeyUsage(0x05)).unwrap();
                    frame
                }),
                mouse: None,
                consumer: Some(ConsumerFrame {
                    active: Some(ConsumerUsage(0x00e9)),
                }),
            })
            .unwrap();

        assert!(aggregator.remove_device(DeviceId(1)));

        assert_eq!(aggregator.aggregate().keyboard.keys(), &[KeyUsage(0x05)]);
        assert_eq!(aggregator.aggregate().mouse.buttons, MouseButtons::empty());
        assert_eq!(
            aggregator.aggregate().consumer.active,
            Some(ConsumerUsage(0x00e9))
        );
    }

    #[test]
    fn newest_active_consumer_wins_and_falls_back_when_removed() {
        let mut aggregator = InputAggregator::<4>::new();
        aggregator
            .apply_frame(&StandardInputFrame {
                device_id: DeviceId(1),
                interface_id: InterfaceId(1),
                keyboard: None,
                mouse: None,
                consumer: Some(ConsumerFrame {
                    active: Some(ConsumerUsage(0x00e9)),
                }),
            })
            .unwrap();
        aggregator
            .apply_frame(&StandardInputFrame {
                device_id: DeviceId(2),
                interface_id: InterfaceId(2),
                keyboard: None,
                mouse: None,
                consumer: Some(ConsumerFrame {
                    active: Some(ConsumerUsage(0x00cd)),
                }),
            })
            .unwrap();

        assert_eq!(
            aggregator.aggregate().consumer.active,
            Some(ConsumerUsage(0x00cd))
        );

        aggregator.remove_device(DeviceId(2));
        assert_eq!(
            aggregator.aggregate().consumer.active,
            Some(ConsumerUsage(0x00e9))
        );
    }

    #[test]
    fn keyboard_and_mouse_frames_do_not_change_consumer_priority() {
        let mut aggregator = InputAggregator::<4>::new();
        for (device_id, usage) in [(1, 0x00e9), (2, 0x00cd)] {
            aggregator
                .apply_frame(&StandardInputFrame {
                    device_id: DeviceId(device_id),
                    interface_id: InterfaceId(device_id),
                    keyboard: None,
                    mouse: None,
                    consumer: Some(ConsumerFrame {
                        active: Some(ConsumerUsage(usage)),
                    }),
                })
                .unwrap();
        }

        aggregator
            .apply_frame(&StandardInputFrame {
                device_id: DeviceId(1),
                interface_id: InterfaceId(1),
                keyboard: Some(KeyboardFrame::new(ModifierState::empty())),
                mouse: Some(MouseFrame {
                    buttons: MouseButtons::LEFT,
                    movement: MouseMovement {
                        x: 1,
                        y: 0,
                        wheel: 0,
                        pan: 0,
                    },
                }),
                consumer: None,
            })
            .unwrap();

        assert_eq!(
            aggregator.aggregate().consumer.active,
            Some(ConsumerUsage(0x00cd))
        );
    }

    #[test]
    fn movement_only_frames_do_not_consume_device_capacity() {
        let mut aggregator = InputAggregator::<1>::new();
        for device_id in 1..=8 {
            aggregator
                .apply_frame(&StandardInputFrame {
                    device_id: DeviceId(device_id),
                    interface_id: InterfaceId(device_id),
                    keyboard: None,
                    mouse: Some(MouseFrame {
                        buttons: MouseButtons::empty(),
                        movement: MouseMovement {
                            x: 1,
                            y: -1,
                            wheel: 0,
                            pan: 0,
                        },
                    }),
                    consumer: None,
                })
                .unwrap();
        }
        assert!(aggregator.interfaces.iter().all(Option::is_none));
    }

    #[test]
    fn movement_only_prepare_reuses_current_aggregate_without_staging_a_copy() {
        let aggregator = InputAggregator::<2>::new();
        let prepared = aggregator
            .prepare_frame(
                None,
                &StandardInputFrame {
                    device_id: DeviceId(1),
                    interface_id: InterfaceId(1),
                    keyboard: None,
                    mouse: Some(MouseFrame {
                        buttons: MouseButtons::empty(),
                        movement: MouseMovement {
                            x: 1,
                            y: -1,
                            wheel: 0,
                            pan: 0,
                        },
                    }),
                    consumer: None,
                },
            )
            .unwrap();

        assert!(prepared.aggregate.is_none());
        assert!(core::ptr::eq(
            prepared.aggregate(&aggregator),
            aggregator.aggregate()
        ));
    }

    #[test]
    fn consumer_generation_comparison_survives_wrap() {
        let mut aggregator = InputAggregator::<2>::new();
        aggregator.next_consumer_generation = u64::MAX;
        for (device_id, usage) in [(1, 0x00e9), (2, 0x00cd)] {
            aggregator
                .apply_frame(&StandardInputFrame {
                    device_id: DeviceId(device_id),
                    interface_id: InterfaceId(device_id),
                    keyboard: None,
                    mouse: None,
                    consumer: Some(ConsumerFrame {
                        active: Some(ConsumerUsage(usage)),
                    }),
                })
                .unwrap();
        }
        assert_eq!(
            aggregator.aggregate().consumer.active,
            Some(ConsumerUsage(0x00cd))
        );
    }

    #[test]
    fn capacity_error_does_not_partially_update_device_or_aggregate_state() {
        let mut aggregator = InputAggregator::<2>::new();
        let mut first = KeyboardFrame::new(ModifierState::empty());
        for usage in 4..=23 {
            first.push_key(KeyUsage(usage)).unwrap();
        }
        aggregator
            .apply_frame(&StandardInputFrame {
                device_id: DeviceId(1),
                interface_id: InterfaceId(1),
                keyboard: Some(first),
                mouse: None,
                consumer: None,
            })
            .unwrap();
        let before = aggregator.clone();
        let mut second = KeyboardFrame::new(ModifierState::empty());
        for usage in 24..=43 {
            second.push_key(KeyUsage(usage)).unwrap();
        }

        assert_eq!(
            aggregator.apply_frame(&StandardInputFrame {
                device_id: DeviceId(2),
                interface_id: InterfaceId(2),
                keyboard: Some(second),
                mouse: None,
                consumer: None,
            }),
            Err(InputError::KeyCapacity)
        );
        assert_eq!(aggregator, before);
    }

    #[test]
    fn same_device_keyboard_interfaces_are_aggregated_independently() {
        let mut aggregator = InputAggregator::<2>::new();
        for (interface, usage) in [(1, 0x04), (2, 0x05)] {
            let mut keyboard = KeyboardFrame::new(ModifierState::empty());
            keyboard.push_key(KeyUsage(usage)).unwrap();
            aggregator
                .apply_frame(&StandardInputFrame {
                    device_id: DeviceId(7),
                    interface_id: InterfaceId(interface),
                    keyboard: Some(keyboard),
                    mouse: None,
                    consumer: None,
                })
                .unwrap();
        }
        assert_eq!(
            aggregator.aggregate().keyboard.keys(),
            &[KeyUsage(0x04), KeyUsage(0x05)]
        );

        aggregator
            .apply_frame(&StandardInputFrame {
                device_id: DeviceId(7),
                interface_id: InterfaceId(1),
                keyboard: Some(KeyboardFrame::new(ModifierState::empty())),
                mouse: None,
                consumer: None,
            })
            .unwrap();
        assert_eq!(aggregator.aggregate().keyboard.keys(), &[KeyUsage(0x05)]);

        assert!(aggregator.remove_interface(InterfaceId(1)));
        assert_eq!(aggregator.aggregate().keyboard.keys(), &[KeyUsage(0x05)]);
        assert!(aggregator.remove_device(DeviceId(7)));
        assert!(aggregator.aggregate().keyboard.keys().is_empty());
    }

    #[test]
    fn numbered_keyboard_reports_sharing_an_interface_release_independently() {
        let mut aggregator = InputAggregator::<1>::new();
        let mut frame = StandardInputFrame {
            device_id: DeviceId(7),
            interface_id: InterfaceId(1),
            keyboard: None,
            mouse: None,
            consumer: None,
        };
        for (id, key, modifiers) in [
            (1, 4, ModifierState::LEFT_SHIFT),
            (2, 5, ModifierState::RIGHT_ALT),
        ] {
            let mut keyboard = KeyboardFrame::new(modifiers);
            keyboard.push_key(KeyUsage(key)).unwrap();
            frame.keyboard = Some(keyboard);
            aggregator.apply_report_frame(ReportId(id), &frame).unwrap();
        }
        assert_eq!(
            aggregator.aggregate().keyboard.keys(),
            &[KeyUsage(4), KeyUsage(5)]
        );
        assert_eq!(
            aggregator.aggregate().keyboard.modifiers,
            ModifierState::LEFT_SHIFT | ModifierState::RIGHT_ALT
        );

        frame.keyboard = Some(KeyboardFrame::new(ModifierState::empty()));
        aggregator.apply_report_frame(ReportId(1), &frame).unwrap();
        assert_eq!(aggregator.aggregate().keyboard.keys(), &[KeyUsage(5)]);
        assert_eq!(
            aggregator.aggregate().keyboard.modifiers,
            ModifierState::RIGHT_ALT
        );
        assert!(aggregator.remove_interface(frame.interface_id));
        assert_eq!(*aggregator.aggregate(), PhysicalInputState::new());
    }

    #[test]
    fn numbered_mouse_reports_preserve_buttons_during_other_reports_and_release() {
        let mut aggregator = InputAggregator::<1>::new();
        let mut frame = StandardInputFrame {
            device_id: DeviceId(7),
            interface_id: InterfaceId(1),
            keyboard: None,
            mouse: None,
            consumer: None,
        };
        for (id, buttons, expected) in [
            (1, MouseButtons::LEFT, MouseButtons::LEFT),
            (2, MouseButtons::empty(), MouseButtons::LEFT),
            (
                2,
                MouseButtons::RIGHT,
                MouseButtons::from_bits_truncate(
                    MouseButtons::LEFT.bits() | MouseButtons::RIGHT.bits(),
                ),
            ),
            (1, MouseButtons::empty(), MouseButtons::RIGHT),
        ] {
            frame.mouse = Some(MouseFrame {
                buttons,
                movement: MouseMovement {
                    x: 1,
                    ..MouseMovement::neutral()
                },
            });
            aggregator.apply_report_frame(ReportId(id), &frame).unwrap();
            assert_eq!(aggregator.aggregate().mouse.buttons, expected);
        }
        assert!(aggregator.remove_device(frame.device_id));
        assert_eq!(*aggregator.aggregate(), PhysicalInputState::new());
    }

    #[test]
    fn numbered_consumer_report_release_falls_back_to_another_held_report() {
        let mut aggregator = InputAggregator::<1>::new();
        let mut frame = StandardInputFrame {
            device_id: DeviceId(7),
            interface_id: InterfaceId(1),
            keyboard: None,
            mouse: None,
            consumer: None,
        };
        let older = Some(ConsumerUsage(0x00e9));
        let newer = Some(ConsumerUsage(0x00cd));
        for (id, active, expected) in [(1, older, older), (2, newer, newer), (2, None, older)] {
            frame.consumer = Some(ConsumerFrame { active });
            aggregator.apply_report_frame(ReportId(id), &frame).unwrap();
            assert_eq!(aggregator.aggregate().consumer.active, expected);
        }
    }

    #[test]
    fn additional_report_capacity_is_reusable_and_keeps_interface_slots_available() {
        const EXTRA_REPORTS: usize = 4;
        let mut aggregator = InputAggregator::<2, EXTRA_REPORTS>::new();
        let mut frame = StandardInputFrame {
            device_id: DeviceId(7),
            interface_id: InterfaceId(1),
            keyboard: None,
            mouse: None,
            consumer: Some(ConsumerFrame {
                active: Some(ConsumerUsage(0x00e9)),
            }),
        };
        let last_id = u8::try_from(EXTRA_REPORTS + 1).unwrap();
        for id in 1..=last_id {
            aggregator.apply_report_frame(ReportId(id), &frame).unwrap();
        }
        let another_report = ReportId(last_id + 1);
        assert_eq!(
            aggregator.apply_report_frame(another_report, &frame),
            Err(InputError::DeviceCapacity)
        );
        let held = frame;
        frame.consumer = Some(ConsumerFrame { active: None });
        aggregator.apply_report_frame(ReportId(2), &frame).unwrap();
        aggregator
            .apply_report_frame(another_report, &held)
            .unwrap();

        frame.interface_id = InterfaceId(2);
        frame.consumer = Some(ConsumerFrame {
            active: Some(ConsumerUsage(0x00cd)),
        });
        aggregator.apply_report_frame(ReportId(1), &frame).unwrap();
        assert!(aggregator.remove_interface(held.interface_id));
        assert_eq!(
            aggregator.aggregate().consumer.active,
            Some(ConsumerUsage(0x00cd))
        );
        assert!(aggregator.additional_reports.is_empty());
    }
}
