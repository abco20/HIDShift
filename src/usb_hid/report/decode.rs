//! Convert validated input fields to ordered, deduplicated HID events.

use super::motion::Axis;
use super::{
    HidReportDescriptor, HidReportDomains, HidReportError, USAGE_AC_PAN, USAGE_PAGE_BUTTON,
    USAGE_PAGE_CONSUMER, USAGE_PAGE_GENERIC_DESKTOP, USAGE_PAGE_KEYBOARD,
};
use crate::input::MouseButton;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HidReportEvent {
    KeyboardUsageDown(u8),
    MouseButtonDown(MouseButton),
    MouseX(i32),
    MouseY(i32),
    MouseWheel(i32),
    MousePan(i32),
    ConsumerUsageDown(u16),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HidReportEvents<const N: usize>(heapless::Vec<HidReportEvent, N>);

impl<const N: usize> HidReportEvents<N> {
    pub const fn new() -> Self {
        Self(heapless::Vec::new())
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = HidReportEvent> + '_ {
        self.0.iter().copied()
    }

    pub fn clear(&mut self) {
        self.0.clear();
    }

    fn push(&mut self, event: HidReportEvent) -> Result<(), HidReportError> {
        if self.0.contains(&event) {
            return Ok(());
        }
        self.0
            .push(event)
            .map_err(|_| HidReportError::TooManyEvents)
    }

    #[cfg(test)]
    pub(crate) fn push_for_test(&mut self, event: HidReportEvent) {
        self.push(event).unwrap();
    }
}

impl<const N: usize> Default for HidReportEvents<N> {
    fn default() -> Self {
        Self::new()
    }
}

pub fn decode_report<const FIELDS: usize, const EVENTS: usize>(
    descriptor: &HidReportDescriptor<FIELDS>,
    report: &[u8],
    events: &mut HidReportEvents<EVENTS>,
) -> Result<(), HidReportError> {
    decode_report_with_domains(descriptor, report, events).map(|_| ())
}

pub(in crate::usb_hid) fn decode_report_with_domains<const FIELDS: usize, const EVENTS: usize>(
    descriptor: &HidReportDescriptor<FIELDS>,
    report: &[u8],
    events: &mut HidReportEvents<EVENTS>,
) -> Result<HidReportDomains, HidReportError> {
    events.clear();
    let (report_id, payload) = descriptor.report_id_for(report)?;
    let result = decode_payload(descriptor, report_id, payload, events);
    if result.is_err() {
        events.clear();
    }
    result
}

fn decode_payload<const FIELDS: usize, const EVENTS: usize>(
    descriptor: &HidReportDescriptor<FIELDS>,
    report_id: u8,
    payload: &[u8],
    events: &mut HidReportEvents<EVENTS>,
) -> Result<HidReportDomains, HidReportError> {
    // Preserve keyboard, axes, buttons, consumer ordering regardless of descriptor order.
    let mut domains = HidReportDomains::empty();
    let mut axes = [None; Axis::ALL.len()];
    let mut buttons = 0u8;
    for field in descriptor.data_fields(report_id) {
        domains.include(field);
        match field.usage_page {
            USAGE_PAGE_KEYBOARD => {
                for usage in field.active_usages(payload) {
                    match usage {
                        1..=3 if !field.is_variable() => {
                            return Err(HidReportError::KeyboardArrayError);
                        }
                        4..=255 => events.push(HidReportEvent::KeyboardUsageDown(usage as u8))?,
                        _ => {}
                    }
                }
            }
            USAGE_PAGE_BUTTON => {
                for usage in field
                    .active_usages(payload)
                    .filter(|usage| (1..=5).contains(usage))
                {
                    buttons |= 1 << (usage - 1);
                }
            }
            USAGE_PAGE_GENERIC_DESKTOP | USAGE_PAGE_CONSUMER => {
                for (axis, index) in field.axes() {
                    let value = &mut axes[axis as usize];
                    if value.is_none() {
                        let raw = field
                            .extract_value(payload, index)
                            .ok_or(HidReportError::InvalidField)?;
                        *value = Some(raw.min(i64::from(i32::MAX)) as i32);
                    }
                }
            }
            _ => {}
        }
    }
    for axis in Axis::ALL {
        if let Some(value) = axes[axis as usize].filter(|v| *v != 0) {
            events.push(axis.event(value))?;
        }
    }
    for (index, button) in [
        MouseButton::Left,
        MouseButton::Right,
        MouseButton::Middle,
        MouseButton::Back,
        MouseButton::Forward,
    ]
    .into_iter()
    .enumerate()
    {
        if buttons & (1 << index) != 0 {
            events.push(HidReportEvent::MouseButtonDown(button))?;
        }
    }

    if domains.consumer {
        for field in descriptor
            .data_fields(report_id)
            .filter(|field| field.usage_page == USAGE_PAGE_CONSUMER)
        {
            for usage in field.active_usages(payload) {
                if usage != 0 && !(field.is_variable() && usage == USAGE_AC_PAN) {
                    events.push(HidReportEvent::ConsumerUsageDown(usage))?;
                }
            }
        }
    }
    Ok(domains)
}
