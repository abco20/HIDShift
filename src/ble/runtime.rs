use crate::ble::BleHidAttribute;
use crate::ids::HostId;
use crate::management::{MANAGEMENT_RESPONSE_LEN, ManagementResponse};
use crate::runtime::message::ControlMessage;
use crate::runtime::message::{RuntimeBleGattWrite, RuntimeBleHostEvent, RuntimeInputMessageError};
use crate::storage::StoredBond;

/// The ATT readback value for one physical connection.
#[derive(Default)]
pub struct BleManagementReadback([u8; MANAGEMENT_RESPONSE_LEN]);

impl BleManagementReadback {
    pub const fn new() -> Self {
        Self([0; MANAGEMENT_RESPONSE_LEN])
    }

    pub fn clear(&mut self) {
        *self = Self::new();
    }

    pub fn store(&mut self, response: ManagementResponse) -> &[u8; MANAGEMENT_RESPONSE_LEN] {
        self.0 = response.encode();
        &self.0
    }

    pub fn value(&self, offset: u16) -> Option<&[u8]> {
        self.0.get(usize::from(offset)..)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BleHidAttributeHandles {
    pub keyboard_input_cccd: Option<u16>,
    pub mouse_input_cccd: Option<u16>,
    pub consumer_input_cccd: Option<u16>,
    pub keyboard_output_cccd: Option<u16>,
    pub keyboard_output_report: u16,
    pub boot_keyboard_output_report: Option<u16>,
}

impl BleHidAttributeHandles {
    pub fn resolve(self, handle: u16) -> BleHidAttribute {
        if self.keyboard_output_report == handle {
            return BleHidAttribute::KeyboardOutputReport;
        }
        if self.boot_keyboard_output_report == Some(handle) {
            return BleHidAttribute::BootKeyboardOutputReport;
        }
        if self.keyboard_input_cccd == Some(handle) {
            return BleHidAttribute::KeyboardInputCccd;
        }
        if self.mouse_input_cccd == Some(handle) {
            return BleHidAttribute::MouseInputCccd;
        }
        if self.consumer_input_cccd == Some(handle) {
            return BleHidAttribute::ConsumerInputCccd;
        }
        if self.keyboard_output_cccd == Some(handle) {
            return BleHidAttribute::KeyboardOutputCccd;
        }
        BleHidAttribute::Unknown
    }
}

pub fn connected_message(host_id: HostId) -> ControlMessage {
    ControlMessage::BleHostEvent {
        host_id,
        event: RuntimeBleHostEvent::Connected,
    }
}

pub fn disconnected_message(host_id: HostId) -> ControlMessage {
    ControlMessage::BleHostEvent {
        host_id,
        event: RuntimeBleHostEvent::Disconnected,
    }
}

pub fn security_changed_message(
    host_id: HostId,
    encrypted: bool,
    bonded: bool,
    bond: Option<StoredBond>,
) -> ControlMessage {
    ControlMessage::BleHostEvent {
        host_id,
        event: RuntimeBleHostEvent::SecurityChanged {
            encrypted,
            bonded,
            bond,
        },
    }
}

pub fn gatt_write_message(
    host_id: HostId,
    encrypted: bool,
    handles: BleHidAttributeHandles,
    handle: u16,
    data: &[u8],
) -> Result<ControlMessage, RuntimeInputMessageError> {
    Ok(ControlMessage::BleHostEvent {
        host_id,
        event: RuntimeBleHostEvent::GattWrite {
            encrypted,
            attribute: handles.resolve(handle),
            data: RuntimeBleGattWrite::from_slice(data)?,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const HANDLES: BleHidAttributeHandles = BleHidAttributeHandles {
        keyboard_input_cccd: Some(10),
        mouse_input_cccd: Some(11),
        consumer_input_cccd: Some(12),
        keyboard_output_cccd: Some(13),
        keyboard_output_report: 20,
        boot_keyboard_output_report: Some(21),
    };

    #[test]
    fn handle_table_resolves_known_hid_attributes() {
        assert_eq!(HANDLES.resolve(10), BleHidAttribute::KeyboardInputCccd);
        assert_eq!(HANDLES.resolve(11), BleHidAttribute::MouseInputCccd);
        assert_eq!(HANDLES.resolve(12), BleHidAttribute::ConsumerInputCccd);
        assert_eq!(HANDLES.resolve(13), BleHidAttribute::KeyboardOutputCccd);
        assert_eq!(HANDLES.resolve(20), BleHidAttribute::KeyboardOutputReport);
        assert_eq!(
            HANDLES.resolve(21),
            BleHidAttribute::BootKeyboardOutputReport
        );
        assert_eq!(HANDLES.resolve(99), BleHidAttribute::Unknown);
    }

    #[test]
    fn connection_state_messages_become_owned_runtime_inputs() {
        assert_eq!(
            connected_message(HostId(1)),
            ControlMessage::BleHostEvent {
                host_id: HostId(1),
                event: RuntimeBleHostEvent::Connected,
            }
        );
        assert_eq!(
            disconnected_message(HostId(2)),
            ControlMessage::BleHostEvent {
                host_id: HostId(2),
                event: RuntimeBleHostEvent::Disconnected,
            }
        );
        assert_eq!(
            security_changed_message(HostId(3), true, false, None),
            ControlMessage::BleHostEvent {
                host_id: HostId(3),
                event: RuntimeBleHostEvent::SecurityChanged {
                    encrypted: true,
                    bonded: false,
                    bond: None,
                },
            }
        );
    }

    #[test]
    fn gatt_write_message_resolves_attribute_and_owns_payload() {
        assert_eq!(
            gatt_write_message(HostId(1), true, HANDLES, 20, &[1, 2]).unwrap(),
            ControlMessage::BleHostEvent {
                host_id: HostId(1),
                event: RuntimeBleHostEvent::GattWrite {
                    encrypted: true,
                    attribute: BleHidAttribute::KeyboardOutputReport,
                    data: RuntimeBleGattWrite::from_slice(&[1, 2]).unwrap(),
                },
            }
        );
    }

    #[test]
    fn gatt_write_message_rejects_payloads_beyond_runtime_boundary() {
        assert_eq!(
            gatt_write_message(HostId(1), true, HANDLES, 20, &[0, 1, 2]),
            Err(RuntimeInputMessageError::BleGattWriteTooLong)
        );
    }
}

#[cfg(test)]
mod management_readback_tests {
    use super::*;
    use crate::management::{ManagementResponsePayload, ManagementResult};

    #[test]
    fn management_readback_is_connection_local_and_cleared_for_the_next_write() {
        let mut first = BleManagementReadback::new();
        let mut second = BleManagementReadback::new();
        let response = |request_id| ManagementResponse {
            request_id,
            result: ManagementResult::Ok,
            payload: ManagementResponsePayload::None,
        };
        first.store(response(7));
        second.store(response(9));

        assert_eq!(first.value(0), Some(response(7).encode().as_slice()));
        assert_eq!(second.value(0), Some(response(9).encode().as_slice()));
        assert_eq!(first.value(1), Some(&response(7).encode()[1..]));
        assert_eq!(first.value(21), None);

        first.clear();
        assert_eq!(first.value(0), Some(&[0; MANAGEMENT_RESPONSE_LEN][..]));
        assert_eq!(second.value(0), Some(response(9).encode().as_slice()));
    }
}
