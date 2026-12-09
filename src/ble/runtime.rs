use crate::ble::BleHidAttribute;
use crate::ids::HostId;
use crate::management::{MANAGEMENT_RESPONSE_LEN, ManagementRequest, ManagementResponse};
use crate::reports::{
    BleHidCharacteristic, BleHidReport, CONSUMER_REPORT_LEN, KEYBOARD_REPORT_LEN, MOUSE_REPORT_LEN,
};
use crate::runtime::message::ControlMessage;
use crate::runtime::message::{RuntimeBleGattWrite, RuntimeBleHostEvent, RuntimeInputMessageError};
use crate::storage::StoredBond;

/// Correlates host-addressed runtime replies with the ATT writes that issued them.
/// Keep a token reserved after disconnect until its reply has been drained.
pub struct BleManagementRequests {
    pending: [Option<PendingManagementRequest>; 16],
}

struct PendingManagementRequest {
    host: HostId,
    wire_id: u8,
    current: bool,
}

impl BleManagementRequests {
    pub const fn new() -> Self {
        Self {
            pending: [const { None }; 16],
        }
    }

    pub fn begin(&mut self, host: HostId, request: ManagementRequest) -> Option<ManagementRequest> {
        let token = self.pending.iter().position(Option::is_none)?;
        self.invalidate(host);
        self.pending[token] = Some(PendingManagementRequest {
            host,
            wire_id: request.request_id,
            current: true,
        });
        Some(ManagementRequest {
            request_id: token as u8,
            ..request
        })
    }

    pub fn invalidate(&mut self, host: HostId) {
        for pending in self.pending.iter_mut().flatten() {
            if pending.host == host {
                pending.current = false;
            }
        }
    }

    pub fn complete(
        &mut self,
        host: HostId,
        mut response: ManagementResponse,
    ) -> Option<ManagementResponse> {
        let entry = self.pending.get_mut(usize::from(response.request_id))?;
        if entry.as_ref()?.host != host {
            return None;
        }
        let pending = entry.take()?;
        response.request_id = pending.wire_id;
        pending.current.then_some(response)
    }
}

impl Default for BleManagementRequests {
    fn default() -> Self {
        Self::new()
    }
}

/// The last state sent to one HID peer. Relative motion is delivered once,
/// through the notification, and is neutral when the characteristic is read.
#[derive(Default)]
pub struct BleHidReadback {
    keyboard: [u8; KEYBOARD_REPORT_LEN],
    mouse: [u8; MOUSE_REPORT_LEN],
    consumer: [u8; CONSUMER_REPORT_LEN],
}

impl BleHidReadback {
    pub const fn new() -> Self {
        Self {
            keyboard: [0; KEYBOARD_REPORT_LEN],
            mouse: [0; MOUSE_REPORT_LEN],
            consumer: [0; CONSUMER_REPORT_LEN],
        }
    }

    pub fn store(&mut self, report: BleHidReport) {
        match report {
            BleHidReport::Keyboard(report) => self.keyboard = *report.as_bytes(),
            BleHidReport::Mouse(report) => self.mouse[0] = report.buttons(),
            BleHidReport::Consumer(report) => self.consumer = *report.as_bytes(),
        }
    }

    pub fn value(&self, characteristic: BleHidCharacteristic) -> &[u8] {
        match characteristic {
            BleHidCharacteristic::KeyboardInputReport => &self.keyboard,
            BleHidCharacteristic::MouseInputReport => &self.mouse,
            BleHidCharacteristic::ConsumerInputReport => &self.consumer,
        }
    }
}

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
    fn hid_readback_is_peer_local_and_does_not_replay_relative_motion() {
        let mut first = BleHidReadback::new();
        let second = BleHidReadback::new();
        first.store(BleHidReport::Mouse(
            crate::reports::BleMouseReport::from_movement(
                1,
                crate::input::MouseMovement {
                    x: 123,
                    ..crate::input::MouseMovement::neutral()
                },
            ),
        ));
        first.store(BleHidReport::Consumer(
            crate::reports::BleConsumerReport::from_usage_id(0xe9),
        ));
        let mouse = BleHidCharacteristic::MouseInputReport;
        let consumer = BleHidCharacteristic::ConsumerInputReport;
        assert_eq!(first.value(mouse), [1, 0, 0, 0, 0, 0, 0]);
        assert_eq!(first.value(consumer), [0xe9, 0]);
        assert_eq!(second.value(mouse), [0; MOUSE_REPORT_LEN]);
        assert_eq!(second.value(consumer), [0; CONSUMER_REPORT_LEN]);
    }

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
    use crate::management::{ManagementCommand, ManagementResponsePayload, ManagementResult};

    fn request(request_id: u8) -> ManagementRequest {
        ManagementRequest {
            request_id,
            command: ManagementCommand::GetStatus,
        }
    }

    fn response(request_id: u8) -> ManagementResponse {
        ManagementResponse {
            request_id,
            result: ManagementResult::Ok,
            payload: ManagementResponsePayload::None,
        }
    }

    #[test]
    fn a_late_reply_cannot_reach_a_replacement_connection_using_the_same_request_id() {
        let mut requests = BleManagementRequests::new();
        let host = HostId(1);
        let old = requests.begin(host, request(0)).unwrap();
        requests.invalidate(host);
        let new = requests.begin(host, request(0)).unwrap();

        assert_ne!(old.request_id, new.request_id);
        assert_eq!(requests.complete(host, response(old.request_id)), None);
        assert_eq!(
            requests.complete(host, response(new.request_id)),
            Some(response(0))
        );
    }

    #[test]
    fn a_superseded_reply_cannot_replace_the_current_readback_or_cross_hosts() {
        let mut requests = BleManagementRequests::new();
        let first = HostId(1);
        let second = HostId(2);
        let old = requests.begin(first, request(7)).unwrap();
        let other = requests.begin(second, request(7)).unwrap();
        let retry = requests.begin(first, request(8)).unwrap();

        assert_eq!(requests.complete(first, response(other.request_id)), None);
        assert_eq!(requests.complete(first, response(old.request_id)), None);
        assert_eq!(
            requests.complete(first, response(retry.request_id)),
            Some(response(8))
        );
        assert_eq!(
            requests.complete(second, response(other.request_id)),
            Some(response(7))
        );
    }

    #[test]
    fn a_full_request_table_keeps_the_current_exchange_valid() {
        let mut requests = BleManagementRequests::new();
        let host = HostId(1);
        let mut current = request(0);
        for id in 0..16 {
            current = requests.begin(host, request(id)).unwrap();
        }

        assert_eq!(requests.begin(host, request(16)), None);
        assert_eq!(
            requests.complete(host, response(current.request_id)),
            Some(response(15))
        );
        assert!(requests.begin(host, request(16)).is_some());
    }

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
