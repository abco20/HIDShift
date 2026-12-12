use super::{
    ActiveUsbInterfaceSlot, FirmwareBusHandle, MAX_ACTIVE_USB_INTERFACES, USB_LED_WRITE_TIMEOUT_MS,
};
use crate::platform::usb_output_transport::UsbKeyboardLedWriter;
use crate::platform::usb_transport::{UsbHidControl, UsbRawOutWriter};
use embassy_time::{Duration, with_timeout};
use embassy_usb_driver::host::PipeError;
use embassy_usb_host::class::hid::HidError;
use embassy_usb_synopsys_otg::host::OtgHostPortControl;
use hidshift::interchip::{CONTROL_DATA_MAX_LEN, ControlStatus, MirrorControlResponse};
use hidshift::runtime::message::ControlMessage;
use hidshift::runtime::{RuntimeDiagnosticsEvent, UsbHostTaskCommand};

pub(super) async fn handle_usb_command<'d>(
    sender: &crate::runtime_task::ControlSender,
    bus_handle: &FirmwareBusHandle<'d>,
    port_control: &OtgHostPortControl<'d>,
    active_slots: &mut [Option<ActiveUsbInterfaceSlot<'d>>; MAX_ACTIVE_USB_INTERFACES],
    command: UsbHostTaskCommand,
) {
    match command {
        UsbHostTaskCommand::SetBusState(state) => match state {
            hidshift::usb_hid::power::UsbHostBusState::Running => {
                log::info!("firmware: resuming USB input bus");
                port_control.resume().await;
            }
            hidshift::usb_hid::power::UsbHostBusState::Suspended => {
                log::info!("firmware: suspending USB input bus");
                port_control.suspend().await;
            }
        },
        UsbHostTaskCommand::KeyboardLedWrite {
            interface_id,
            device_id,
            bytes,
        } => {
            let Some(slot) = active_slots.iter_mut().find_map(|slot| {
                slot.as_mut().filter(|slot| {
                    slot.interface_id == interface_id && slot.session.device_id() == device_id
                })
            }) else {
                log::warn!(
                    "firmware: usb LED target missing device={} interface={}",
                    device_id.0,
                    interface_id.0
                );
                return;
            };
            if slot.last_led_bytes == Some(bytes) {
                return;
            }
            if !slot.led_output {
                log::debug!(
                    "firmware: usb LED ignored interface={} no_led_output",
                    slot.interface_id.0
                );
                return;
            }
            match UsbKeyboardLedWriter::new_for_interface(
                bus_handle,
                slot.hid_info,
                &slot.enum_info,
            ) {
                Ok(mut led_writer) => match with_timeout(
                    Duration::from_millis(USB_LED_WRITE_TIMEOUT_MS),
                    led_writer.write_leds(bytes),
                )
                .await
                {
                    Ok(Ok(())) => slot.last_led_bytes = Some(bytes),
                    Ok(Err(error)) => log::warn!(
                        "firmware: usb LED write failed interface={} err={:?}",
                        slot.interface_id.0,
                        error
                    ),
                    Err(_) => {
                        log::warn!(
                            "firmware: usb LED write timeout interface={}",
                            slot.interface_id.0
                        );
                        let _ = sender.try_send(ControlMessage::DiagnosticsEvent(
                            RuntimeDiagnosticsEvent::UsbLedWriteTimedOut,
                        ));
                    }
                },
                Err(error) => log::warn!(
                    "firmware: usb LED writer unsupported interface={} err={:?}",
                    slot.interface_id.0,
                    error
                ),
            }
        }
        UsbHostTaskCommand::MirrorEndpointOut { device_id, report } => {
            let Some(slot) = active_slots.iter().find_map(|slot| {
                slot.as_ref().filter(|slot| {
                    slot.session.device_id() == device_id
                        && slot.hid_info.interrupt_out_ep == report.endpoint_address
                })
            }) else {
                log::warn!(
                    "firmware: mirror OUT target missing device={} endpoint=0x{:02x}",
                    device_id.0,
                    report.endpoint_address
                );
                return;
            };
            let mut writer = match UsbRawOutWriter::new(bus_handle, slot.hid_info, &slot.enum_info)
            {
                Ok(Some(writer)) => writer,
                Ok(None) | Err(_) => {
                    log::warn!(
                        "firmware: mirror OUT pipe unavailable endpoint=0x{:02x}",
                        report.endpoint_address
                    );
                    return;
                }
            };
            match with_timeout(Duration::from_millis(250), writer.write(report.data())).await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => log::warn!(
                    "firmware: mirror OUT failed endpoint=0x{:02x} err={:?}",
                    report.endpoint_address,
                    error
                ),
                Err(_) => log::warn!(
                    "firmware: mirror OUT timeout endpoint=0x{:02x}",
                    report.endpoint_address
                ),
            }
        }
        UsbHostTaskCommand::MirrorControlRequest { device_id, request } => {
            let Some(slot) = active_slots
                .iter()
                .flatten()
                .find(|slot| slot.session.device_id() == device_id)
            else {
                send_mirror_control_response(
                    sender,
                    MirrorControlResponse::new(
                        request.request_id,
                        ControlStatus::Disconnected,
                        &[],
                    ),
                )
                .await;
                return;
            };
            let mut response_data = [0u8; CONTROL_DATA_MAX_LEN];
            let mut control = match UsbHidControl::new(bus_handle, slot.hid_info, &slot.enum_info) {
                Ok(control) => control,
                Err(_) => {
                    send_mirror_control_response(
                        sender,
                        MirrorControlResponse::new(
                            request.request_id,
                            ControlStatus::Disconnected,
                            &[],
                        ),
                    )
                    .await;
                    return;
                }
            };
            let result = with_timeout(
                Duration::from_millis(250),
                control.forward(request.setup_packet, request.data(), &mut response_data),
            )
            .await;
            let response = match result {
                Ok(Ok(length)) => MirrorControlResponse::new(
                    request.request_id,
                    ControlStatus::Success,
                    &response_data[..length],
                ),
                Ok(Err(HidError::Transfer(PipeError::Stall))) => {
                    MirrorControlResponse::new(request.request_id, ControlStatus::Stall, &[])
                }
                Ok(Err(HidError::Transfer(PipeError::Disconnected))) => {
                    MirrorControlResponse::new(request.request_id, ControlStatus::Disconnected, &[])
                }
                Ok(Err(_)) | Err(_) => {
                    MirrorControlResponse::new(request.request_id, ControlStatus::Timeout, &[])
                }
            };
            send_mirror_control_response(sender, response).await;
        }
    }
}

async fn send_mirror_control_response(
    sender: &crate::runtime_task::ControlSender,
    response: Result<MirrorControlResponse, hidshift::interchip::MessageError>,
) {
    if let Ok(response) = response {
        sender
            .send(ControlMessage::MirrorControlCompleted(response))
            .await;
    }
}
