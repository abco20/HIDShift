//! Allocation-free input transformation and routing.

use crate::bridge::{BRIDGE_INPUT_INTERFACES_MAX, BridgeError, NotifyReason};
use crate::ids::{DeviceId, HostId, ReportId};
use crate::input::aggregator::PreparedInputFrame;
use crate::input::{
    ConsumerState, InputAggregator, KeyboardFrame, KeyboardSuppression, ModifierState,
    MouseButtons, MouseMovement, PhysicalInputState, StandardInputFrame,
};
use crate::input_profile::InputDynamicState;
use crate::interchip::RawEndpointReport;
use crate::key_mapping::{DestinationMappingSettings, transform_for_destination};
use crate::output_target::OutputTarget;
use crate::reports::{
    ConsumerReport, KEYBOARD_6KRO_KEY_CAPACITY, Keyboard6KroReport, MouseReport, ReportKind,
    StandardHidReport,
};
use crate::settings::InputSettings;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ActiveRoute {
    Wired,
    Ble(HostId),
    Mirror(DeviceId),
    Transitioning,
    None,
}

impl ActiveRoute {
    pub const fn output_target(self) -> Option<OutputTarget> {
        match self {
            Self::Wired => Some(OutputTarget::Wired),
            Self::Ble(host) => Some(OutputTarget::Ble(host)),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct StandardReportReady(u8);

impl StandardReportReady {
    pub const NONE: Self = Self(0);
    pub const ALL: Self = Self(7);

    pub const fn new(keyboard: bool, mouse: bool, consumer: bool) -> Self {
        Self(keyboard as u8 | (mouse as u8) << 1 | (consumer as u8) << 2)
    }

    pub(crate) const fn len(self) -> usize {
        self.0.count_ones() as usize
    }

    pub(crate) const fn contains(self, kind: ReportKind) -> bool {
        self.0
            & match kind {
                ReportKind::Keyboard => 1,
                ReportKind::Mouse => 2,
                ReportKind::Consumer => 4,
                ReportKind::KeyboardOutput => 0,
            }
            != 0
    }
}

pub type StandardReports = heapless::Vec<(StandardHidReport, NotifyReason), 3>;

#[derive(Default)]
pub(crate) struct StandardInputContext<'a> {
    pub(crate) report_id: Option<ReportId>,
    pub(crate) profile: Option<&'a InputSettings>,
}

#[derive(Debug, Eq, PartialEq)]
pub enum DataPlaneOutput {
    Standard {
        route: ActiveRoute,
        reports: StandardReports,
        shortcut_triggered: bool,
    },
    MirrorRaw(RawEndpointReport),
    Dropped {
        shortcut_triggered: bool,
    },
    Empty,
}

// Only the affected input state is staged until the caller validates output capacity.
pub(crate) struct PreparedInput {
    pub(crate) output: DataPlaneOutput,
    transforms: Option<(usize, DeviceTransforms)>,
    standard: Option<StandardStateUpdate>,
}

impl PreparedInput {
    const fn new(output: DataPlaneOutput) -> Self {
        Self {
            output,
            transforms: None,
            standard: None,
        }
    }
}

struct StandardStateUpdate {
    devices: PreparedInputFrame<BRIDGE_INPUT_INTERFACES_MAX>,
    input: PhysicalInputState,
    suppression: SuppressionState,
    stats: BridgeStats,
}

#[cfg_attr(test, derive(Clone))]
#[derive(Debug, Eq, PartialEq)]
pub struct DataPlane {
    pub input: PhysicalInputState,
    pub input_devices: InputAggregator<BRIDGE_INPUT_INTERFACES_MAX>,
    pub suppression: SuppressionState,
    pub stats: BridgeStats,
    route: ActiveRoute,
    ready: StandardReportReady,
    destination: DestinationMappingSettings,
    transforms: [DeviceTransforms; BRIDGE_INPUT_INTERFACES_MAX],
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct DeviceTransforms {
    device: Option<DeviceId>,
    suppress_keyboard: bool,
    suppress_consumer: bool,
    dynamic: InputDynamicState,
}

impl DeviceTransforms {
    const EMPTY: Self = Self {
        device: None,
        suppress_keyboard: false,
        suppress_consumer: false,
        dynamic: InputDynamicState::NEW,
    };
}

impl Default for DataPlane {
    fn default() -> Self {
        Self::new()
    }
}

impl DataPlane {
    pub const fn new() -> Self {
        Self {
            input: PhysicalInputState::new(),
            input_devices: InputAggregator::new(),
            suppression: SuppressionState::new(),
            stats: BridgeStats::new(),
            route: ActiveRoute::None,
            ready: StandardReportReady::NONE,
            destination: DestinationMappingSettings::DEFAULT,
            transforms: [DeviceTransforms::EMPTY; BRIDGE_INPUT_INTERFACES_MAX],
        }
    }

    pub const fn route(&self) -> ActiveRoute {
        self.route
    }

    pub(crate) fn set_route(
        &mut self,
        route: ActiveRoute,
        ready: StandardReportReady,
        destination: DestinationMappingSettings,
    ) {
        self.route = route;
        self.ready = ready;
        self.destination = destination;
    }

    pub(crate) fn suppress_held_input(&mut self) -> Result<(), BridgeError> {
        self.suppression
            .keyboard
            .capture_from(&self.input.keyboard)?;
        self.suppression.mouse_buttons = self.input.mouse.buttons;
        self.suppression.consumer = self.input.consumer;
        // Suppress every held consumer report so an older usage cannot become
        // visible on the new target when the most recent usage is released.
        self.input_devices.suppress_held_consumer();
        self.input.consumer = self.input_devices.aggregate().consumer;
        Ok(())
    }

    fn transform_slot(&self, device: DeviceId) -> Option<usize> {
        self.transforms
            .iter()
            .position(|entry| entry.device == Some(device))
    }

    fn available_transform_slot(&self, device: DeviceId) -> Option<usize> {
        self.transform_slot(device).or_else(|| {
            self.transforms
                .iter()
                .position(|entry| entry.device.is_none())
        })
    }

    pub(crate) fn clear_device_transforms(&mut self) {
        self.transforms.fill(DeviceTransforms::EMPTY);
    }

    pub(crate) fn reset_device_transforms(&mut self, devices: &[DeviceId]) {
        for entry in &mut self.transforms {
            if entry.device.is_some_and(|device| devices.contains(&device)) {
                entry.dynamic = InputDynamicState::NEW;
            }
        }
    }

    pub(crate) fn clear_mapping_suppression(&mut self) {
        for entry in &mut self.transforms {
            entry.suppress_keyboard = false;
            entry.suppress_consumer = false;
        }
    }

    pub(crate) fn suppress_mapping(&mut self, device: DeviceId, keyboard: bool, consumer: bool) {
        if let Some(slot) = self.available_transform_slot(device) {
            let entry = &mut self.transforms[slot];
            entry.device = Some(device);
            entry.suppress_keyboard |= keyboard;
            entry.suppress_consumer |= consumer;
        }
    }

    pub(crate) fn remove_device(&mut self, device: DeviceId) {
        if let Some(slot) = self.transform_slot(device) {
            self.transforms[slot] = DeviceTransforms::EMPTY;
        }
    }

    pub(crate) fn ignore_vendor_frame(&mut self) {
        self.stats.vendor_frames_ignored = self.stats.vendor_frames_ignored.saturating_add(1);
    }

    pub(crate) fn prepare_raw_endpoint_in(
        &self,
        device: DeviceId,
        report: RawEndpointReport,
        standard: Option<StandardInputFrame>,
        context: StandardInputContext<'_>,
        capacity: usize,
    ) -> Result<PreparedInput, BridgeError> {
        if self.route == ActiveRoute::Mirror(device) {
            if capacity == 0 {
                return Err(BridgeError::ActionCapacity);
            }
            return Ok(PreparedInput::new(DataPlaneOutput::MirrorRaw(report)));
        }
        match standard {
            Some(frame) => self.prepare_standard_frame(frame, Some(context), capacity),
            None => Ok(PreparedInput::new(DataPlaneOutput::Empty)),
        }
    }

    pub(crate) fn prepare_standard_frame(
        &self,
        mut frame: StandardInputFrame,
        context: Option<StandardInputContext<'_>>,
        capacity: usize,
    ) -> Result<PreparedInput, BridgeError> {
        let StandardInputContext { report_id, profile } = context.unwrap_or_default();
        let mut shortcut_triggered = false;
        let mut transforms = None;
        if let Some(settings) = profile {
            let slot = self
                .available_transform_slot(frame.device_id)
                .ok_or(crate::input::InputError::DeviceCapacity)?;
            let mut state = self.transforms[slot];
            state.device = Some(frame.device_id);
            if state.suppress_keyboard
                && let Some(keyboard) = &frame.keyboard
            {
                state.suppress_keyboard =
                    !keyboard.modifiers.is_empty() || !keyboard.keys_down().is_empty();
            }
            // Observe the physical chord before suppressing reports for the destination.
            shortcut_triggered = state
                .dynamic
                .capture_target_switch_shortcut(settings, &mut frame);
            if state.suppress_keyboard
                && let Some(keyboard) = &mut frame.keyboard
            {
                *keyboard = KeyboardFrame::new(ModifierState::empty());
            }
            if state.suppress_consumer
                && let Some(consumer) = &mut frame.consumer
            {
                if consumer.active.is_none() {
                    state.suppress_consumer = false;
                } else {
                    consumer.active = None;
                }
            }
            state.dynamic.transform(settings, &mut frame);
            if frame.keyboard.is_some() || frame.consumer.is_some() {
                transform_for_destination(settings, &self.destination, &mut frame);
            }
            transforms = Some((slot, state));
        }

        let (output, standard) = match self.route {
            ActiveRoute::Mirror(_) | ActiveRoute::Transitioning => {
                (DataPlaneOutput::Dropped { shortcut_triggered }, None)
            }
            route => {
                let (reports, update) =
                    self.prepare_standard_reports(&frame, report_id, capacity)?;
                (
                    DataPlaneOutput::Standard {
                        route,
                        reports,
                        shortcut_triggered,
                    },
                    Some(update),
                )
            }
        };
        Ok(PreparedInput {
            output,
            transforms,
            standard,
        })
    }

    pub(crate) fn commit_input(&mut self, prepared: PreparedInput) -> DataPlaneOutput {
        if let Some(update) = prepared.standard {
            self.input_devices.commit_frame(update.devices);
            self.input = update.input;
            self.suppression = update.suppression;
            self.stats = update.stats;
        }
        if let Some((slot, transforms)) = prepared.transforms {
            self.transforms[slot] = transforms;
        }
        prepared.output
    }

    fn prepare_standard_reports(
        &self,
        frame: &StandardInputFrame,
        report_id: Option<ReportId>,
        capacity: usize,
    ) -> Result<(StandardReports, StandardStateUpdate), BridgeError> {
        let devices = self.input_devices.prepare_frame(report_id, frame)?;
        let aggregate = devices.aggregate(&self.input_devices);
        let mut input = self.input;
        let mut suppression = self.suppression;
        let mut stats = self.stats;
        let mut reports = StandardReports::new();

        if frame.keyboard.is_some() {
            let mut keyboard_state = self.input.keyboard;
            let mut keyboard_suppression = self.suppression.keyboard;
            keyboard_state.apply_state(&aggregate.keyboard, &mut keyboard_suppression)?;

            let suppressed = keyboard_suppression
                .suppress_visible_after(&keyboard_state, KEYBOARD_6KRO_KEY_CAPACITY)?;
            if suppressed != 0 {
                stats.keyboard_reports_truncated =
                    stats.keyboard_reports_truncated.saturating_add(1);
            }

            if self.ready.contains(ReportKind::Keyboard) {
                let build =
                    Keyboard6KroReport::from_physical_state(&keyboard_state, &keyboard_suppression);
                debug_assert!(!build.truncated);
                reports
                    .push((
                        StandardHidReport::Keyboard(build.report),
                        if keyboard_contains_release(&self.input.keyboard, &keyboard_state) {
                            NotifyReason::InputRelease
                        } else {
                            NotifyReason::Input
                        },
                    ))
                    .map_err(|_| BridgeError::ActionCapacity)?;
            } else {
                stats.input_reports_dropped_no_ready_target = stats
                    .input_reports_dropped_no_ready_target
                    .saturating_add(1);
            }
            input.keyboard = keyboard_state;
            suppression.keyboard = keyboard_suppression;
        }

        if let Some(mouse) = frame.mouse {
            let mouse_state = aggregate.mouse;
            let mouse_suppression = self
                .suppression
                .mouse_buttons
                .intersection(mouse_state.buttons);
            let visible_buttons = mouse_state.buttons.without(mouse_suppression);
            let buttons_changed = self.input.mouse.buttons != mouse_state.buttons;
            if buttons_changed || mouse.movement != MouseMovement::neutral() {
                if self.ready.contains(ReportKind::Mouse) {
                    reports
                        .push((
                            StandardHidReport::Mouse(MouseReport::from_frame(
                                visible_buttons,
                                mouse.movement,
                            )),
                            if buttons_changed {
                                NotifyReason::InputEdge
                            } else {
                                NotifyReason::Input
                            },
                        ))
                        .map_err(|_| BridgeError::ActionCapacity)?;
                } else if mouse.movement != MouseMovement::neutral() {
                    stats.mouse_movements_dropped = stats.mouse_movements_dropped.saturating_add(1);
                }
            }
            input.mouse = mouse_state;
            suppression.mouse_buttons = mouse_suppression;
        }

        if frame.consumer.is_some() {
            let consumer_state = aggregate.consumer;
            let mut consumer_suppression = self.suppression.consumer;
            if consumer_state.active != consumer_suppression.active {
                consumer_suppression.active = None;
            }
            if self.ready.contains(ReportKind::Consumer) {
                let report = match consumer_state.active {
                    Some(usage) => ConsumerReport::from_usage(usage),
                    None => ConsumerReport::release(),
                };
                reports
                    .push((
                        StandardHidReport::Consumer(report),
                        if self.input.consumer.active.is_some() && consumer_state.active.is_none() {
                            NotifyReason::InputRelease
                        } else {
                            NotifyReason::Input
                        },
                    ))
                    .map_err(|_| BridgeError::ActionCapacity)?;
            }
            input.consumer = consumer_state;
            suppression.consumer = consumer_suppression;
        }

        if reports.len() > capacity {
            return Err(BridgeError::ActionCapacity);
        }
        Ok((
            reports,
            StandardStateUpdate {
                devices,
                input,
                suppression,
                stats,
            },
        ))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SuppressionState {
    pub keyboard: KeyboardSuppression,
    pub mouse_buttons: MouseButtons,
    pub consumer: ConsumerState,
}

impl SuppressionState {
    pub const fn new() -> Self {
        Self {
            keyboard: KeyboardSuppression::new(),
            mouse_buttons: MouseButtons::empty(),
            consumer: ConsumerState::new(),
        }
    }
}

impl Default for SuppressionState {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BridgeStats {
    pub input_reports_dropped_no_ready_target: u32,
    pub mouse_movements_dropped: u32,
    pub keyboard_reports_truncated: u32,
    pub vendor_frames_ignored: u32,
}

impl BridgeStats {
    pub const fn new() -> Self {
        Self {
            input_reports_dropped_no_ready_target: 0,
            mouse_movements_dropped: 0,
            keyboard_reports_truncated: 0,
            vendor_frames_ignored: 0,
        }
    }
}

impl Default for BridgeStats {
    fn default() -> Self {
        Self::new()
    }
}

fn keyboard_contains_release(
    previous: &crate::input::PhysicalKeyboardState,
    current: &crate::input::PhysicalKeyboardState,
) -> bool {
    previous
        .keys()
        .iter()
        .any(|key| !current.keys().contains(key))
        || !(previous.modifiers & !current.modifiers).is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ids::InterfaceId;
    use crate::input::{ConsumerFrame, ConsumerUsage, MouseFrame};

    #[test]
    fn numbered_usb_mouse_reports_keep_other_buttons_held() {
        let mut data_plane = DataPlane::new();
        data_plane.set_route(
            ActiveRoute::Wired,
            StandardReportReady::ALL,
            DestinationMappingSettings::DEFAULT,
        );
        let device_id = DeviceId(1);
        let interface_id = InterfaceId(1);
        for (id, buttons, expected) in [
            (1, MouseButtons::LEFT, 1),
            (2, MouseButtons::RIGHT, 3),
            (1, MouseButtons::empty(), 2),
            (2, MouseButtons::empty(), 0),
        ] {
            let report = RawEndpointReport::new(0x81, 1, &[id, buttons.bits()]).unwrap();
            let movement = MouseMovement {
                x: 1,
                ..MouseMovement::neutral()
            };
            let standard = StandardInputFrame {
                device_id,
                interface_id,
                keyboard: None,
                mouse: Some(MouseFrame { buttons, movement }),
                consumer: None,
            };
            let prepared = data_plane
                .prepare_raw_endpoint_in(
                    device_id,
                    report,
                    Some(standard),
                    StandardInputContext {
                        report_id: Some(ReportId(id)),
                        profile: None,
                    },
                    1,
                )
                .unwrap();
            let DataPlaneOutput::Standard { reports, .. } = data_plane.commit_input(prepared)
            else {
                panic!("expected one routed mouse report");
            };
            let expected_buttons = MouseButtons::from_bits_truncate(expected);
            assert_eq!(data_plane.input.mouse.buttons, expected_buttons);
            assert_eq!(
                reports.as_slice(),
                &[(
                    StandardHidReport::Mouse(MouseReport::from_frame(expected_buttons, movement)),
                    NotifyReason::InputEdge,
                )],
            );
        }
    }

    #[test]
    fn target_switch_suppresses_older_held_consumer_report_after_newer_one_releases() {
        let mut data_plane = DataPlane::new();
        let device_id = DeviceId(1);
        let interface_id = InterfaceId(1);
        let volume_up = ConsumerUsage(0x00e9);
        let play_pause = ConsumerUsage(0x00cd);
        let apply = |data_plane: &mut DataPlane, id, active: Option<ConsumerUsage>| {
            let [lo, hi] = active.map_or(0, |usage| usage.0).to_le_bytes();
            let report = RawEndpointReport::new(0x81, 1, &[id, lo, hi]).unwrap();
            let frame = StandardInputFrame {
                device_id,
                interface_id,
                keyboard: None,
                mouse: None,
                consumer: Some(ConsumerFrame { active }),
            };
            let prepared = data_plane
                .prepare_raw_endpoint_in(
                    device_id,
                    report,
                    Some(frame),
                    StandardInputContext {
                        report_id: Some(ReportId(id)),
                        profile: None,
                    },
                    1,
                )
                .unwrap();
            let DataPlaneOutput::Standard { reports, .. } = data_plane.commit_input(prepared)
            else {
                panic!("expected one routed consumer report");
            };
            reports[0].0
        };
        data_plane.set_route(
            ActiveRoute::Wired,
            StandardReportReady::ALL,
            DestinationMappingSettings::DEFAULT,
        );
        let volume_up_report = StandardHidReport::Consumer(ConsumerReport::from_usage(volume_up));
        assert_eq!(apply(&mut data_plane, 1, Some(volume_up)), volume_up_report);
        apply(&mut data_plane, 2, Some(play_pause));
        assert_eq!(apply(&mut data_plane, 2, None), volume_up_report);
        apply(&mut data_plane, 2, Some(play_pause));
        data_plane.suppress_held_input().unwrap();
        data_plane.set_route(
            ActiveRoute::Ble(HostId(1)),
            StandardReportReady::ALL,
            DestinationMappingSettings::DEFAULT,
        );

        let release = StandardHidReport::Consumer(ConsumerReport::release());
        assert_eq!(apply(&mut data_plane, 2, None), release);
        assert_eq!(apply(&mut data_plane, 1, Some(volume_up)), release);
        assert_eq!(apply(&mut data_plane, 1, None), release);
        assert_eq!(apply(&mut data_plane, 1, Some(volume_up)), volume_up_report);
    }

    #[test]
    fn hot_state_stays_bounded() {
        let dynamic = core::mem::size_of::<InputDynamicState>();
        let data_plane = core::mem::size_of::<DataPlane>();
        std::println!("InputDynamicState={dynamic}, DataPlane={data_plane}");
        assert!(dynamic <= 20);
        assert!(data_plane <= 896);
    }
}
