use crate::ble::{BleHidAttribute, BleHostAdapterEvent};
use crate::bridge::BridgeEvent;
use crate::ids::{DeviceId, HostId, InterfaceId, ReportId};
use crate::input::{InputFrame, StandardInputFrame};
use crate::interchip::RawEndpointReport;
use crate::management::{ManagementDestination, ManagementRequest};
use crate::storage::{StorageHealth, StorageState, StoredBond};
use crate::target_control::ButtonIntent;
use crate::usb_hid::output::KeyboardLedOutputReport;

use super::{RUNTIME_BLE_GATT_WRITE_MAX_LEN, RuntimeDiagnosticsEvent, RuntimeInput};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RealtimeInput {
    Standard(StandardInputFrame),
    RawEndpoint {
        device_id: DeviceId,
        interface_id: InterfaceId,
        report_id: Option<ReportId>,
        report: RawEndpointReport,
        standard: Option<StandardInputFrame>,
    },
}

impl RealtimeInput {
    pub const fn device_id(self) -> DeviceId {
        match self {
            Self::Standard(frame) => frame.device_id,
            Self::RawEndpoint { device_id, .. } => device_id,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RuntimeInputMessage {
    Realtime(RealtimeInput),
    Control(ControlMessage),
}

impl RuntimeInputMessage {
    pub fn as_runtime_input(&self) -> RuntimeInput<'_> {
        match self {
            Self::Realtime(input) => RuntimeInput::Realtime(*input),
            Self::Control(control) => control.as_runtime_input(),
        }
    }

    #[cfg(test)]
    pub(super) fn realtime(&self) -> Option<RealtimeInput> {
        match self {
            Self::Realtime(input) => Some(*input),
            Self::Control(ControlMessage::BridgeEvent(BridgeEvent::InputFrame(
                InputFrame::Standard(frame),
            ))) => Some(RealtimeInput::Standard(*frame)),
            Self::Control(_) => None,
        }
    }
}

impl TryFrom<RuntimeInput<'_>> for RuntimeInputMessage {
    type Error = RuntimeInputMessageError;

    fn try_from(input: RuntimeInput<'_>) -> Result<Self, Self::Error> {
        match input {
            RuntimeInput::BridgeEvent(BridgeEvent::InputFrame(InputFrame::Standard(frame))) => {
                Ok(Self::Realtime(RealtimeInput::Standard(frame)))
            }
            RuntimeInput::Realtime(input) => Ok(Self::Realtime(input)),
            input => ControlMessage::try_from(input).map(Self::Control),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ControlMessage {
    BridgeEvent(BridgeEvent),
    ButtonIntent {
        intent: ButtonIntent,
        now_ms: u64,
    },
    ManagementRequest {
        destination: ManagementDestination,
        request: ManagementRequest,
        now_ms: u64,
    },
    Tick {
        now_ms: u64,
    },
    BleHostEvent {
        host_id: HostId,
        event: RuntimeBleHostEvent,
    },
    UsbHidInterfaceConnected {
        interface_id: InterfaceId,
        device_id: DeviceId,
        led_output: Option<KeyboardLedOutputReport>,
    },
    UsbHidInterfaceDisconnected {
        interface_id: InterfaceId,
    },
    UsbDeviceMetadataUpdated {
        device_id: DeviceId,
        vendor_id: u16,
        product_id: u16,
        instance_hash: u64,
        name: crate::storage::FixedName,
        flags: u8,
    },
    HostNameDiscovered {
        host_id: HostId,
        name: crate::storage::FixedName,
    },
    DiagnosticsEvent(RuntimeDiagnosticsEvent),
    StorageHealthChanged(StorageHealth),
    DeviceCommandRequested(crate::runtime::DeviceTaskCommand),
    DeviceProfileResult(crate::interchip::ProfileResult),
    MirrorEndpointOut(crate::interchip::RawEndpointReport),
    MirrorControlRequest(crate::interchip::MirrorControlRequest),
    MirrorControlCompleted(crate::interchip::MirrorControlResponse),
    #[cfg(feature = "hardware-e2e")]
    SyntheticMirrorControlResponse(crate::interchip::MirrorControlResponse),
    DeviceUsbState(crate::interchip::UsbState),
    MirrorCandidateRegistered {
        candidate: crate::output_target::MirrorCandidateId,
        stable_id: crate::output_target::MirrorStableId,
        profile_hash: Option<u32>,
        synthetic: bool,
        source_device: Option<DeviceId>,
    },
    MirrorSourceDisconnected {
        device_id: DeviceId,
    },
    RestoreStorage(&'static StorageState),
}

impl ControlMessage {
    pub fn as_runtime_input(&self) -> RuntimeInput<'_> {
        match self {
            Self::BridgeEvent(event) => RuntimeInput::BridgeEvent(event.clone()),
            Self::ButtonIntent { intent, now_ms } => RuntimeInput::ButtonIntent {
                intent: *intent,
                now_ms: *now_ms,
            },
            Self::ManagementRequest {
                destination,
                request,
                now_ms,
            } => RuntimeInput::ManagementRequest {
                destination: *destination,
                request: *request,
                now_ms: *now_ms,
            },
            Self::Tick { now_ms } => RuntimeInput::Tick { now_ms: *now_ms },
            Self::BleHostEvent { host_id, event } => RuntimeInput::BleHostEvent {
                host_id: *host_id,
                event: event.as_borrowed(),
            },
            Self::UsbHidInterfaceConnected {
                interface_id,
                device_id,
                led_output,
            } => RuntimeInput::BridgeEvent(BridgeEvent::UsbHidInterfaceConnected {
                interface_id: *interface_id,
                device_id: *device_id,
                led_output: *led_output,
            }),
            Self::UsbHidInterfaceDisconnected { interface_id } => {
                RuntimeInput::BridgeEvent(BridgeEvent::UsbDeviceRemoved {
                    interface_id: *interface_id,
                })
            }
            Self::UsbDeviceMetadataUpdated {
                device_id,
                vendor_id,
                product_id,
                instance_hash,
                name,
                flags,
            } => RuntimeInput::UsbDeviceMetadataUpdated {
                device_id: *device_id,
                vendor_id: *vendor_id,
                product_id: *product_id,
                instance_hash: *instance_hash,
                name: *name,
                flags: *flags,
            },
            Self::HostNameDiscovered { host_id, name } => RuntimeInput::HostNameDiscovered {
                host_id: *host_id,
                name: *name,
            },
            Self::DiagnosticsEvent(event) => RuntimeInput::DiagnosticsEvent(*event),
            Self::StorageHealthChanged(health) => RuntimeInput::StorageHealthChanged(*health),
            Self::DeviceCommandRequested(command) => RuntimeInput::DeviceCommandRequested(*command),
            Self::DeviceProfileResult(result) => RuntimeInput::DeviceProfileResult(*result),
            Self::MirrorEndpointOut(report) => RuntimeInput::MirrorEndpointOut(*report),
            Self::MirrorControlRequest(request) => RuntimeInput::MirrorControlRequest(*request),
            Self::MirrorControlCompleted(response) => {
                RuntimeInput::MirrorControlCompleted(*response)
            }
            #[cfg(feature = "hardware-e2e")]
            Self::SyntheticMirrorControlResponse(response) => {
                RuntimeInput::SyntheticMirrorControlResponse(*response)
            }
            Self::DeviceUsbState(state) => RuntimeInput::DeviceUsbState(*state),
            Self::MirrorCandidateRegistered {
                candidate,
                stable_id,
                profile_hash,
                synthetic,
                source_device,
            } => RuntimeInput::MirrorCandidateRegistered {
                candidate: *candidate,
                stable_id: *stable_id,
                profile_hash: *profile_hash,
                synthetic: *synthetic,
                source_device: *source_device,
            },
            Self::MirrorSourceDisconnected { device_id } => {
                RuntimeInput::MirrorSourceDisconnected {
                    device_id: *device_id,
                }
            }
            Self::RestoreStorage(storage) => RuntimeInput::RestoreStorage(storage),
        }
    }
}

impl TryFrom<RuntimeInput<'_>> for ControlMessage {
    type Error = RuntimeInputMessageError;

    fn try_from(input: RuntimeInput<'_>) -> Result<Self, Self::Error> {
        match input {
            RuntimeInput::BridgeEvent(BridgeEvent::InputFrame(InputFrame::Standard(_))) => {
                Err(RuntimeInputMessageError::RealtimeInput)
            }
            RuntimeInput::BridgeEvent(BridgeEvent::UsbHidInterfaceConnected {
                interface_id,
                device_id,
                led_output,
            }) => Ok(Self::UsbHidInterfaceConnected {
                interface_id,
                device_id,
                led_output,
            }),
            RuntimeInput::BridgeEvent(BridgeEvent::UsbDeviceRemoved { interface_id }) => {
                Ok(Self::UsbHidInterfaceDisconnected { interface_id })
            }
            RuntimeInput::BridgeEvent(event) => Ok(Self::BridgeEvent(event)),
            RuntimeInput::ButtonIntent { intent, now_ms } => {
                Ok(Self::ButtonIntent { intent, now_ms })
            }
            RuntimeInput::ManagementRequest {
                destination,
                request,
                now_ms,
            } => Ok(Self::ManagementRequest {
                destination,
                request,
                now_ms,
            }),
            RuntimeInput::Tick { now_ms } => Ok(Self::Tick { now_ms }),
            RuntimeInput::BleHostEvent { host_id, event } => Ok(Self::BleHostEvent {
                host_id,
                event: RuntimeBleHostEvent::try_from(event)?,
            }),
            RuntimeInput::UsbDeviceMetadataUpdated {
                device_id,
                vendor_id,
                product_id,
                instance_hash,
                name,
                flags,
            } => Ok(Self::UsbDeviceMetadataUpdated {
                device_id,
                vendor_id,
                product_id,
                instance_hash,
                name,
                flags,
            }),
            RuntimeInput::HostNameDiscovered { host_id, name } => {
                Ok(Self::HostNameDiscovered { host_id, name })
            }
            RuntimeInput::DiagnosticsEvent(event) => Ok(Self::DiagnosticsEvent(event)),
            RuntimeInput::StorageHealthChanged(health) => Ok(Self::StorageHealthChanged(health)),
            RuntimeInput::DeviceCommandRequested(command) => {
                Ok(Self::DeviceCommandRequested(command))
            }
            RuntimeInput::DeviceProfileResult(result) => Ok(Self::DeviceProfileResult(result)),
            RuntimeInput::MirrorEndpointOut(report) => Ok(Self::MirrorEndpointOut(report)),
            RuntimeInput::Realtime(_) => Err(RuntimeInputMessageError::RealtimeInput),
            RuntimeInput::MirrorControlRequest(request) => Ok(Self::MirrorControlRequest(request)),
            RuntimeInput::MirrorControlCompleted(response) => {
                Ok(Self::MirrorControlCompleted(response))
            }
            #[cfg(feature = "hardware-e2e")]
            RuntimeInput::SyntheticMirrorControlResponse(response) => {
                Ok(Self::SyntheticMirrorControlResponse(response))
            }
            RuntimeInput::DeviceUsbState(state) => Ok(Self::DeviceUsbState(state)),
            RuntimeInput::MirrorCandidateRegistered {
                candidate,
                stable_id,
                profile_hash,
                synthetic,
                source_device,
            } => Ok(Self::MirrorCandidateRegistered {
                candidate,
                stable_id,
                profile_hash,
                synthetic,
                source_device,
            }),
            RuntimeInput::MirrorSourceDisconnected { device_id } => {
                Ok(Self::MirrorSourceDisconnected { device_id })
            }
            RuntimeInput::RestoreStorage(_) => Err(RuntimeInputMessageError::BorrowedStorage),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RuntimeBleHostEvent {
    Connected,
    Disconnected {
        reason: u8,
        tx: crate::ble::connection::BleDisconnectTx,
    },
    SecurityChanged {
        encrypted: bool,
        bonded: bool,
        bond: Option<StoredBond>,
    },
    GattWrite {
        encrypted: bool,
        attribute: BleHidAttribute,
        data: RuntimeBleGattWrite,
    },
}

impl RuntimeBleHostEvent {
    pub fn as_borrowed(&self) -> BleHostAdapterEvent<'_> {
        match self {
            Self::Connected => BleHostAdapterEvent::Connected,
            Self::Disconnected { reason, tx } => BleHostAdapterEvent::Disconnected {
                reason: *reason,
                tx: *tx,
            },
            Self::SecurityChanged {
                encrypted,
                bonded,
                bond,
            } => BleHostAdapterEvent::SecurityChanged {
                encrypted: *encrypted,
                bonded: *bonded,
                bond: *bond,
            },
            Self::GattWrite {
                encrypted,
                attribute,
                data,
            } => BleHostAdapterEvent::GattWrite {
                encrypted: *encrypted,
                attribute: *attribute,
                data: data.as_slice(),
            },
        }
    }
}

impl TryFrom<BleHostAdapterEvent<'_>> for RuntimeBleHostEvent {
    type Error = RuntimeInputMessageError;

    fn try_from(event: BleHostAdapterEvent<'_>) -> Result<Self, Self::Error> {
        match event {
            BleHostAdapterEvent::Connected => Ok(Self::Connected),
            BleHostAdapterEvent::Disconnected { reason, tx } => {
                Ok(Self::Disconnected { reason, tx })
            }
            BleHostAdapterEvent::SecurityChanged {
                encrypted,
                bonded,
                bond,
            } => Ok(Self::SecurityChanged {
                encrypted,
                bonded,
                bond,
            }),
            BleHostAdapterEvent::GattWrite {
                encrypted,
                attribute,
                data,
            } => Ok(Self::GattWrite {
                encrypted,
                attribute,
                data: RuntimeBleGattWrite::from_slice(data)?,
            }),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RuntimeBleGattWrite {
    len: u8,
    bytes: [u8; RUNTIME_BLE_GATT_WRITE_MAX_LEN],
}

impl RuntimeBleGattWrite {
    pub fn from_slice(data: &[u8]) -> Result<Self, RuntimeInputMessageError> {
        if data.len() > RUNTIME_BLE_GATT_WRITE_MAX_LEN {
            return Err(RuntimeInputMessageError::BleGattWriteTooLong);
        }

        let mut bytes = [0u8; RUNTIME_BLE_GATT_WRITE_MAX_LEN];
        bytes[..data.len()].copy_from_slice(data);
        Ok(Self {
            len: data.len() as u8,
            bytes,
        })
    }

    pub fn as_slice(&self) -> &[u8] {
        &self.bytes[..self.len as usize]
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RuntimeInputMessageError {
    BleGattWriteTooLong,
    BorrowedStorage,
    RealtimeInput,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ble::BleHidAttribute;
    use crate::ids::{InterfaceId, ReportId};
    use crate::input::{HidDirection, InputFrame, KeyboardLedState, VendorHidFrame};

    #[test]
    fn borrowed_ble_gatt_write_becomes_owned_runtime_message() {
        let message = RuntimeInputMessage::try_from(RuntimeInput::BleHostEvent {
            host_id: HostId(2),
            event: BleHostAdapterEvent::GattWrite {
                encrypted: true,
                attribute: BleHidAttribute::KeyboardOutputReport,
                data: &[1, 2],
            },
        })
        .unwrap();

        assert_eq!(
            message,
            RuntimeInputMessage::Control(ControlMessage::BleHostEvent {
                host_id: HostId(2),
                event: RuntimeBleHostEvent::GattWrite {
                    encrypted: true,
                    attribute: BleHidAttribute::KeyboardOutputReport,
                    data: RuntimeBleGattWrite::from_slice(&[1, 2]).unwrap(),
                },
            })
        );
    }

    #[test]
    fn raw_input_round_trips_through_the_borrowed_runtime_boundary() {
        let message = RuntimeInputMessage::Realtime(RealtimeInput::RawEndpoint {
            device_id: DeviceId(2),
            interface_id: InterfaceId(3),
            report_id: Some(ReportId(4)),
            report: RawEndpointReport::new(0x81, 1, &[4, 0xab]).unwrap(),
            standard: None,
        });

        assert_eq!(
            RuntimeInputMessage::try_from(message.as_runtime_input()),
            Ok(message)
        );
    }

    #[test]
    fn boot_restore_message_borrows_static_storage() {
        static STORAGE: StorageState = StorageState::new(12);
        let message = RuntimeInputMessage::Control(ControlMessage::RestoreStorage(&STORAGE));

        let RuntimeInput::RestoreStorage(restored) = message.as_runtime_input() else {
            panic!("expected storage restore input");
        };

        assert!(core::ptr::eq(restored, &STORAGE));
        assert_eq!(
            RuntimeInputMessage::try_from(RuntimeInput::RestoreStorage(restored)),
            Err(RuntimeInputMessageError::BorrowedStorage)
        );
    }

    #[test]
    fn owned_gatt_write_rejects_payloads_longer_than_runtime_boundary() {
        assert_eq!(
            RuntimeBleGattWrite::from_slice(&[0, 1, 2]),
            Err(RuntimeInputMessageError::BleGattWriteTooLong)
        );
    }

    #[test]
    fn bridge_event_message_keeps_full_owned_event() {
        let vendor = VendorHidFrame::new(
            DeviceId(9),
            InterfaceId(3),
            0xff00,
            Some(ReportId(1)),
            HidDirection::Input,
            &[0xaa, 0xbb],
        )
        .unwrap();
        let message = RuntimeInputMessage::try_from(RuntimeInput::BridgeEvent(
            BridgeEvent::InputFrame(InputFrame::Vendor(vendor)),
        ))
        .unwrap();

        let RuntimeInputMessage::Control(ControlMessage::BridgeEvent(BridgeEvent::InputFrame(
            InputFrame::Vendor(frame),
        ))) = message
        else {
            panic!("expected owned bridge event");
        };

        assert_eq!(frame.device_id, DeviceId(9));
        assert_eq!(frame.interface_id, InterfaceId(3));
        assert_eq!(frame.usage_page, 0xff00);
        assert_eq!(frame.report_id, Some(ReportId(1)));
        assert_eq!(frame.direction, HidDirection::Input);
        assert_eq!(frame.payload(), &[0xaa, 0xbb]);
    }

    #[test]
    fn profile_result_message_reaches_runtime_without_transport_borrowing() {
        let result = crate::interchip::ProfileResult {
            transfer_id: 7,
            profile_hash: 9,
            status: crate::interchip::ProfileResultStatus::Accepted,
            reject_reason: 0,
            detail: 0,
        };
        let message = RuntimeInputMessage::Control(ControlMessage::DeviceProfileResult(result));
        assert_eq!(
            message.as_runtime_input(),
            RuntimeInput::DeviceProfileResult(result)
        );

        let command =
            crate::runtime::DeviceTaskCommand::ProfileBegin(crate::interchip::ProfileBegin {
                transfer_id: 1,
                total_length: 32,
                crc32: 2,
                profile_hash: 3,
            });
        let message = RuntimeInputMessage::Control(ControlMessage::DeviceCommandRequested(command));
        assert_eq!(
            message.as_runtime_input(),
            RuntimeInput::DeviceCommandRequested(command)
        );
    }

    #[test]
    fn owned_ble_event_borrows_payload_without_reallocation() {
        let message = RuntimeInputMessage::Control(ControlMessage::BleHostEvent {
            host_id: HostId(1),
            event: RuntimeBleHostEvent::GattWrite {
                encrypted: true,
                attribute: BleHidAttribute::BootKeyboardOutputReport,
                data: RuntimeBleGattWrite::from_slice(&[KeyboardLedState::CAPS_LOCK.bits()])
                    .unwrap(),
            },
        });

        let RuntimeInput::BleHostEvent { host_id, event } = message.as_runtime_input() else {
            panic!("expected ble host input");
        };
        let BleHostAdapterEvent::GattWrite {
            encrypted,
            attribute,
            data,
        } = event
        else {
            panic!("expected gatt write event");
        };

        assert_eq!(host_id, HostId(1));
        assert!(encrypted);
        assert_eq!(attribute, BleHidAttribute::BootKeyboardOutputReport);
        assert_eq!(data, &[KeyboardLedState::CAPS_LOCK.bits()]);
    }
}
