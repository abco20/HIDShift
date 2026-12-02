use heapless::Vec;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct HidInterfaceInfo {
    pub interface_number: u8,
    pub interface_subclass: u8,
    pub interface_protocol: u8,
    pub interrupt_in_ep: u8,
    pub interrupt_in_mps: u16,
    pub interrupt_in_interval_ms: u8,
    pub interrupt_out_ep: u8,
    pub interrupt_out_mps: u16,
    pub interrupt_out_interval_ms: u8,
    pub report_descriptor_len: u16,
}

impl HidInterfaceInfo {
    pub const fn supports_set_protocol(self) -> bool {
        self.interface_subclass == 0x01
            && (self.interface_protocol == 0x01 || self.interface_protocol == 0x02)
    }

    pub const fn boot_keyboard_led_fallback_allowed(self) -> bool {
        self.interface_subclass == 0x01 && self.interface_protocol == 0x01
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HidInterfaceLookupError {
    InvalidDescriptor,
    TooManyInterfaces,
}

/// Uses a vacant interrupt IN slot first. An occupied slot records whether
/// its reader supplies standard input.
pub fn select_hid_reader_slot(
    slots: impl IntoIterator<Item = Option<bool>>,
    standard_input: bool,
) -> Option<usize> {
    let mut raw_only = None;
    for (index, slot) in slots.into_iter().enumerate() {
        match slot {
            None => return Some(index),
            Some(false) if standard_input && raw_only.is_none() => raw_only = Some(index),
            _ => {}
        }
    }
    raw_only
}

fn config_body(config: &[u8]) -> Result<&[u8], HidInterfaceLookupError> {
    let &[header_len @ 9..=u8::MAX, 0x02, total_low, total_high, ..] = config else {
        return Err(HidInterfaceLookupError::InvalidDescriptor);
    };
    let total_len = usize::from(u16::from_le_bytes([total_low, total_high]));
    config
        .get(usize::from(header_len)..total_len)
        .ok_or(HidInterfaceLookupError::InvalidDescriptor)
}

fn next_descriptor<'a>(body: &mut &'a [u8]) -> Result<&'a [u8], HidInterfaceLookupError> {
    let &[length @ 2..=u8::MAX, ..] = *body else {
        return Err(HidInterfaceLookupError::InvalidDescriptor);
    };
    let (descriptor, rest) = body
        .split_at_checked(usize::from(length))
        .ok_or(HidInterfaceLookupError::InvalidDescriptor)?;
    *body = rest;
    Ok(descriptor)
}

pub fn config_descriptor_has_interface_class(config_desc: &[u8], interface_class: u8) -> bool {
    let Ok(mut body) = config_body(config_desc) else {
        return false;
    };
    let mut found = false;
    while !body.is_empty() {
        let Ok(desc) = next_descriptor(&mut body) else {
            return false;
        };
        found |= desc[1] == 0x04 && desc.len() >= 9 && desc[5] == interface_class;
    }
    found
}

pub fn find_hid_interfaces<const N: usize>(
    config_desc: &[u8],
) -> Result<Vec<HidInterfaceInfo, N>, HidInterfaceLookupError> {
    let mut infos = Vec::new();
    let mut body = config_body(config_desc)?;
    let mut current: Option<HidInterfaceInfo> = None;

    while !body.is_empty() {
        let desc = next_descriptor(&mut body)?;
        let len = desc.len();
        let dtype = desc[1];

        match dtype {
            0x04 => {
                if let Some(info) = current.take().filter(|info| info.interrupt_in_ep != 0) {
                    infos
                        .push(info)
                        .map_err(|_| HidInterfaceLookupError::TooManyInterfaces)?;
                }
                if len < 9 {
                    return Err(HidInterfaceLookupError::InvalidDescriptor);
                }
                // SET_CONFIGURATION selects alternate setting zero.
                if desc[3] == 0 && desc[5] == 0x03 {
                    current = Some(HidInterfaceInfo {
                        interface_number: desc[2],
                        interface_subclass: desc[6],
                        interface_protocol: desc[7],
                        interrupt_in_ep: 0,
                        interrupt_in_mps: 0,
                        interrupt_in_interval_ms: 0,
                        interrupt_out_ep: 0,
                        interrupt_out_mps: 0,
                        interrupt_out_interval_ms: 0,
                        report_descriptor_len: 0,
                    });
                } else {
                    current = None;
                }
            }
            0x21 => {
                if let Some(info) = current.as_mut() {
                    let count = *desc
                        .get(5)
                        .ok_or(HidInterfaceLookupError::InvalidDescriptor)?;
                    let entries = desc
                        .get(6..6 + usize::from(count) * 3)
                        .ok_or(HidInterfaceLookupError::InvalidDescriptor)?;
                    info.report_descriptor_len = entries
                        .chunks_exact(3)
                        .find(|entry| entry[0] == 0x22)
                        .map_or(0, |entry| u16::from_le_bytes([entry[1], entry[2]]));
                }
            }
            0x05 => {
                if let Some(info) = current.as_mut()
                    && len >= 7
                {
                    let endpoint_address = desc[2];
                    let attributes = desc[3] & 0x03;
                    if attributes == 0x03 {
                        if endpoint_address & 0x80 != 0 {
                            info.interrupt_in_ep = endpoint_address;
                            info.interrupt_in_mps = u16::from_le_bytes([desc[4], desc[5]]);
                            info.interrupt_in_interval_ms = desc[6];
                        } else {
                            info.interrupt_out_ep = endpoint_address;
                            info.interrupt_out_mps = u16::from_le_bytes([desc[4], desc[5]]);
                            info.interrupt_out_interval_ms = desc[6];
                        }
                    }
                }
            }
            _ => {}
        }
    }

    if let Some(info) = current.filter(|info| info.interrupt_in_ep != 0) {
        infos
            .push(info)
            .map_err(|_| HidInterfaceLookupError::TooManyInterfaces)?;
    }

    Ok(infos)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_report_descriptor_after_a_physical_descriptor_entry() {
        let config = [
            9, 2, 37, 0, 1, 1, 0, 0x80, 50, 9, 4, 0, 0, 1, 3, 1, 2, 0, 12, 0x21, 0x11, 1, 0, 2,
            0x23, 13, 0, 0x22, 91, 0, 7, 5, 0x81, 3, 8, 0, 1,
        ];
        let interfaces = find_hid_interfaces::<1>(&config).unwrap();
        assert_eq!(interfaces[0].report_descriptor_len, 91);
    }

    #[test]
    fn inactive_alternates_and_output_only_interfaces_do_not_consume_reader_capacity() {
        let config = [
            9, 2, 57, 0, 2, 1, 0, 0x80, 50, 9, 4, 0, 0, 1, 3, 0, 0, 0, 7, 5, 0x01, 3, 8, 0, 1, 9,
            4, 1, 0, 1, 3, 1, 1, 0, 7, 5, 0x81, 3, 8, 0, 1, 9, 4, 1, 1, 1, 3, 1, 1, 0, 7, 5, 0x82,
            3, 16, 0, 1,
        ];
        let interfaces = find_hid_interfaces::<1>(&config).unwrap();
        assert_eq!(interfaces.len(), 1);
        assert_eq!(interfaces[0].interrupt_in_ep, 0x81);
    }

    #[test]
    fn malformed_configuration_headers_and_partial_descriptors_are_rejected() {
        for config in [
            &[0, 2, 9, 0, 0, 1, 0, 0x80, 50][..],
            &[9, 2, 8, 0, 0, 1, 0, 0x80, 50],
            &[9, 2, 10, 0, 0, 1, 0, 0x80, 50, 7],
            &[
                9, 2, 25, 0, 1, 1, 0, 0x80, 50, 9, 4, 0, 0, 0, 3, 1, 1, 0, 7, 0x21, 0x11, 1, 0, 1,
                0x22,
            ],
        ] {
            assert_eq!(
                find_hid_interfaces::<1>(config),
                Err(HidInterfaceLookupError::InvalidDescriptor)
            );
            assert!(!config_descriptor_has_interface_class(config, 0x09));
        }
    }

    #[test]
    fn hid_readers_prefer_a_free_slot_and_reclaim_raw_only_slots_for_standard_input() {
        let with_free_slot = [Some(true), Some(false), None, Some(true), Some(true)];
        assert_eq!(select_hid_reader_slot(with_free_slot, true), Some(2));
        assert_eq!(select_hid_reader_slot(with_free_slot, false), Some(2));

        // REALFORCE has four interfaces. The receiver's mouse used the
        // last free slot before its keyboard interface was discovered.
        let full = [Some(true), Some(true), Some(false), Some(true), Some(true)];
        assert_eq!(select_hid_reader_slot(full, true), Some(2));
        assert_eq!(select_hid_reader_slot(full, false), None);
        assert_eq!(select_hid_reader_slot([Some(true); 5], true), None);
    }

    #[test]
    fn finds_multiple_hid_interfaces_in_composite_configuration() {
        let desc_bytes = [
            9, 2, 66, 0, 2, 1, 0, 160, 101, 9, 4, 0, 0, 1, 3, 1, 1, 0, 9, 33, 16, 1, 0, 1, 34, 63,
            0, 7, 5, 129, 3, 8, 0, 1, 9, 4, 1, 0, 2, 3, 1, 0, 0, 9, 33, 16, 1, 0, 1, 34, 39, 0, 7,
            5, 131, 3, 64, 0, 1, 7, 5, 3, 3, 64, 0, 1,
        ];

        let interfaces = find_hid_interfaces::<4>(&desc_bytes).unwrap();

        assert_eq!(interfaces.len(), 2);
        assert_eq!(interfaces[0].interrupt_in_interval_ms, 1);
        assert_eq!(interfaces[1].interrupt_in_interval_ms, 1);
        assert_eq!(
            interfaces[0],
            HidInterfaceInfo {
                interface_number: 0,
                interface_subclass: 1,
                interface_protocol: 1,
                interrupt_in_ep: 0x81,
                interrupt_in_mps: 8,
                interrupt_in_interval_ms: 1,
                interrupt_out_ep: 0,
                interrupt_out_mps: 0,
                interrupt_out_interval_ms: 0,
                report_descriptor_len: 63,
            }
        );
        assert_eq!(
            interfaces[1],
            HidInterfaceInfo {
                interface_number: 1,
                interface_subclass: 1,
                interface_protocol: 0,
                interrupt_in_ep: 0x83,
                interrupt_in_mps: 64,
                interrupt_in_interval_ms: 1,
                interrupt_out_ep: 0x03,
                interrupt_out_mps: 64,
                interrupt_out_interval_ms: 1,
                report_descriptor_len: 39,
            }
        );
    }

    #[test]
    fn detects_interface_class_without_class_control_requests() {
        let hid_mouse_config = [
            9, 2, 34, 0, 1, 1, 0, 160, 50, 9, 4, 0, 0, 1, 3, 1, 2, 0, 9, 33, 17, 1, 0, 1, 34, 52,
            0, 7, 5, 129, 3, 4, 0, 10,
        ];
        let hub_config = [
            9, 2, 25, 0, 1, 1, 0, 224, 0, 9, 4, 0, 0, 1, 9, 0, 0, 0, 7, 5, 129, 3, 1, 0, 12,
        ];

        assert!(config_descriptor_has_interface_class(
            &hid_mouse_config,
            0x03
        ));
        assert!(!config_descriptor_has_interface_class(
            &hid_mouse_config,
            0x09
        ));
        assert!(config_descriptor_has_interface_class(&hub_config, 0x09));
    }

    #[test]
    fn rejects_more_hid_interfaces_than_capacity() {
        let desc_bytes = [
            9, 2, 66, 0, 2, 1, 0, 160, 101, 9, 4, 0, 0, 1, 3, 1, 1, 0, 9, 33, 16, 1, 0, 1, 34, 63,
            0, 7, 5, 129, 3, 8, 0, 1, 9, 4, 1, 0, 2, 3, 1, 0, 0, 9, 33, 16, 1, 0, 1, 34, 39, 0, 7,
            5, 131, 3, 64, 0, 1, 7, 5, 3, 3, 64, 0, 1,
        ];

        assert_eq!(
            find_hid_interfaces::<1>(&desc_bytes),
            Err(HidInterfaceLookupError::TooManyInterfaces)
        );
    }

    #[test]
    fn set_protocol_is_only_supported_by_boot_interfaces() {
        let mut interface = HidInterfaceInfo {
            interface_number: 0,
            interface_subclass: 0,
            interface_protocol: 0,
            interrupt_in_ep: 0x81,
            interrupt_in_mps: 8,
            interrupt_in_interval_ms: 1,
            interrupt_out_ep: 0,
            interrupt_out_mps: 0,
            interrupt_out_interval_ms: 0,
            report_descriptor_len: 32,
        };

        assert!(!interface.supports_set_protocol());
        interface.interface_subclass = 1;
        assert!(!interface.supports_set_protocol());
        interface.interface_protocol = 1;
        assert!(interface.supports_set_protocol());
        interface.interface_protocol = 2;
        assert!(interface.supports_set_protocol());
    }
}
