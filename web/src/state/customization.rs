use super::{AppState, Page, UsbDeviceView};
use hidshift::{
    input_profile::InputProfileId, output_target::OutputTarget, settings::SettingTarget,
};
use leptos::prelude::*;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum Category {
    #[default]
    Keyboard,
    Mouse,
    Button,
}

impl Category {
    pub fn flags(self) -> u8 {
        match self {
            Self::Keyboard => 0x02 | 0x08,
            Self::Mouse => 0x04,
            Self::Button => 0,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct Customization {
    pub category: Category,
    pub profile: Option<InputProfileId>,
    pub destination: Option<OutputTarget>,
}

impl Customization {
    pub fn input(device: &UsbDeviceView) -> Self {
        Self {
            category: if device.flags & Category::Mouse.flags() != 0 {
                Category::Mouse
            } else {
                Category::Keyboard
            },
            profile: Some(device.identity.profile),
            destination: None,
        }
    }

    pub fn supports(self, device: &UsbDeviceView) -> bool {
        // Destination settings only need an input to preview keyboard conversions.
        let flags = if self.output().is_some() {
            0x02
        } else {
            self.category.flags()
        };
        device.flags & flags != 0
    }

    pub fn device(self, devices: &[UsbDeviceView]) -> Option<&UsbDeviceView> {
        let mut compatible = devices.iter().filter(|d| self.supports(d));
        compatible
            .clone()
            .find(|d| Some(d.identity.profile) == self.profile)
            .or_else(|| compatible.next())
    }

    pub fn output(self) -> Option<OutputTarget> {
        self.destination
            .filter(|_| self.category == Category::Keyboard)
    }

    // A destination rule applies to every keyboard. The input profile is only
    // needed alongside it to simulate the two stages of mapping.
    pub fn targets(self, devices: &[UsbDeviceView]) -> [Option<SettingTarget>; 2] {
        if self.category == Category::Button {
            return [Some(SettingTarget::Global), None];
        }
        let device = self.device(devices);
        let input = device.map(|d| SettingTarget::Input(d.identity.profile));
        if let Some(output) = self.output() {
            [Some(SettingTarget::Destination(output)), input]
        } else {
            [input, None]
        }
    }
}

impl AppState {
    pub fn customize(&self, selection: Customization) {
        self.customization.set(selection);
        if self.page.get_untracked() == Page::Customize {
            self.load_visible_settings(false);
        } else {
            self.navigate(Page::Customize);
        }
    }

    pub(super) fn visible_settings(&self) -> [Option<SettingTarget>; 2] {
        match self.page.get_untracked() {
            Page::Settings => [Some(SettingTarget::Global), None],
            Page::Customize => self
                .usb_devices
                .with_untracked(|devices| self.customization.get_untracked().targets(devices)),
            _ => [None, None],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hidshift_client::UsbInputIdentity;

    #[test]
    fn composite_input_and_destination_have_separate_edit_targets() {
        let profile = InputProfileId::new(2).unwrap();
        let devices = [UsbDeviceView {
            index: 0,
            name: String::new(),
            flags: 6,
            identity: UsbInputIdentity {
                profile,
                device_id: 1,
                vendor_id: 1,
                product_id: 1,
            },
        }];
        let mut choice = Customization::input(&devices[0]);
        assert_eq!(choice.category, Category::Mouse);
        choice.destination = Some(OutputTarget::Wired);
        assert_eq!(
            choice.targets(&devices),
            [Some(SettingTarget::Input(profile)), None]
        );
        choice.category = Category::Keyboard;
        let wired = Some(SettingTarget::Destination(OutputTarget::Wired));
        assert_eq!(
            choice.targets(&devices),
            [wired, Some(SettingTarget::Input(profile))]
        );
        assert_eq!(choice.targets(&[]), [wired, None]);
        choice.category = Category::Button;
        assert_eq!(
            choice.targets(&devices),
            [Some(SettingTarget::Global), None]
        );
    }
}
