use super::mirror_profile::{
    MirrorCaptureScratch, publish_mirror_profile, read_usb_product_name, read_usb_string_units,
    to_core_descriptor,
};
use super::reader::{
    ReaderGeneration, UsbInputDecoder, UsbReaderFailure, usb_interface_reader_task,
};
use super::{
    ActiveUsbInterfaceSlot, BLE_QUIESCE_HANDSHAKE_TIMEOUT_MS, CONFIG_DESCRIPTOR_BUF_LEN,
    FirmwareBusHandle, HID_REPORT_DESCRIPTOR_TIMEOUT_MS, HUB_CHILD_ENUMERATION_TIMEOUT_MS,
    MAX_ACTIVE_USB_INTERFACES, MAX_HUB_PORTS, MAX_REPORT_EVENTS, MAX_REPORT_FIELDS,
    REPORT_DESCRIPTOR_BUF_LEN,
};
use crate::platform::mirror_uart::{DeviceCommandSender, device_link_session};
use crate::platform::usb_output_transport::UsbKeyboardLedWriter;
use crate::platform::usb_transport::{UsbHidControl, UsbHidReader};
use core::marker::PhantomData;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::channel::{Channel, Receiver, Sender};
use embassy_time::{Duration, Timer, with_timeout};
use embassy_usb_driver::Speed;
use embassy_usb_driver::host::{DeviceEvent, PipeError};
use embassy_usb_host::class::hid::{HidError, PROTOCOL_REPORT, ReportDescriptor};
use embassy_usb_host::class::hub::{HubEvent, HubHandler};
use embassy_usb_host::handler::HandlerEvent;
use embassy_usb_synopsys_otg::host::{OtgHost, OtgHostAllocator};
use hidshift::MirrorCandidateId;
use hidshift::ids::{DeviceId, InterfaceId};
use hidshift::input::KeyboardLedState;
use hidshift::runtime::RuntimeDiagnosticsEvent;
use hidshift::runtime::message::ControlMessage;
use hidshift::storage::FixedName;
use hidshift::usb_hid::host_interface::find_hid_interfaces;
use hidshift::usb_hid::host_runtime::UsbHidInterfaceRuntimeSession;
use hidshift::usb_hid::topology::{DefaultUsbTopologyManager, UsbDeviceRoute};

pub(super) enum UsbHubTaskEvent {
    DeviceEnumerated {
        port: u8,
        enum_info: embassy_usb_host::handler::EnumerationInfo,
        config_len: usize,
        config: [u8; CONFIG_DESCRIPTOR_BUF_LEN],
    },
    DeviceRemoved {
        port: u8,
    },
    Failed,
}

pub(super) static USB_HUB_EVENT_QUEUE: Channel<CriticalSectionRawMutex, UsbHubTaskEvent, 2> =
    Channel::new();

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum UsbRootTaskEvent {
    Connected(Speed),
    Disconnected,
}

pub(super) static USB_ROOT_EVENT_QUEUE: Channel<CriticalSectionRawMutex, UsbRootTaskEvent, 4> =
    Channel::new();

#[embassy_executor::task]
pub(super) async fn usb_root_event_task(
    mut controller: embassy_usb_host::BusController<'static, OtgHost<'static>>,
    events: Sender<'static, CriticalSectionRawMutex, UsbRootTaskEvent, 4>,
) {
    loop {
        match controller.wait_for_device_event().await {
            DeviceEvent::Connected(speed) => {
                events.send(UsbRootTaskEvent::Connected(speed)).await;
            }
            DeviceEvent::Disconnected => {
                events.send(UsbRootTaskEvent::Disconnected).await;
            }
            DeviceEvent::Overcurrent => {
                log::warn!("firmware: USB root port overcurrent");
                events.send(UsbRootTaskEvent::Disconnected).await;
            }
            _ => {}
        }
    }
}

#[embassy_executor::task]
pub(super) async fn usb_hub_task(
    mut hub: HubHandler<'static, OtgHostAllocator<'static>, MAX_HUB_PORTS>,
    events: Sender<'static, CriticalSectionRawMutex, UsbHubTaskEvent, 2>,
    ble_quiesce_request: Sender<'static, CriticalSectionRawMutex, (), 1>,
    ble_quiesce_ready: Receiver<'static, CriticalSectionRawMutex, (), 1>,
    ble_quiesce_done: Sender<'static, CriticalSectionRawMutex, (), 1>,
) {
    let mut config = [0; CONFIG_DESCRIPTOR_BUF_LEN];
    loop {
        match hub.wait_for_event().await {
            Ok(HandlerEvent::HandlerEvent(HubEvent::DeviceDetected { port, speed })) => {
                log::info!(
                    "firmware: hub device detected port={} speed={:?}",
                    port,
                    speed
                );
                quiesce_ble_for_usb_enumeration(ble_quiesce_request, ble_quiesce_ready).await;
                let result =
                    enumerate_hub_port_with_retries(&mut hub, &mut config, port, speed).await;
                resume_ble_after_usb_enumeration(ble_quiesce_done).await;
                match result {
                    Ok((enum_info, config_len)) => {
                        events
                            .send(UsbHubTaskEvent::DeviceEnumerated {
                                port,
                                enum_info,
                                config_len,
                                config,
                            })
                            .await;
                    }
                    Err(error) => log::warn!(
                        "firmware: hub child enumerate failed port={} err={:?}",
                        port,
                        error
                    ),
                }
            }
            Ok(HandlerEvent::HandlerEvent(HubEvent::DeviceRemoved { port, .. })) => {
                events.send(UsbHubTaskEvent::DeviceRemoved { port }).await;
            }
            Ok(_) => {}
            Err(error) => {
                log::warn!("firmware: hub event task failed: {:?}", error);
                events.send(UsbHubTaskEvent::Failed).await;
                return;
            }
        }
    }
}

pub(super) async fn handle_hub_device_enumerated<'d>(
    sender: &crate::runtime_task::ControlSender,
    bus_handle: &FirmwareBusHandle<'d>,
    topology: &mut DefaultUsbTopologyManager,
    active_slots: &mut [Option<ActiveUsbInterfaceSlot<'d>>; MAX_ACTIVE_USB_INTERFACES],
    hub_port_devices: &mut [Option<DeviceId>; MAX_HUB_PORTS],
    hub_device_id: DeviceId,
    port: u8,
    child_info: embassy_usb_host::handler::EnumerationInfo,
    child_config_desc: &[u8],
    mirror_capture: &mut MirrorCaptureScratch,
    device_commands: DeviceCommandSender,
) where
    'd: 'static,
{
    let Some(port_index) =
        hidshift::usb_hid::topology::tracked_hub_port_index::<MAX_HUB_PORTS>(port)
    else {
        log::warn!(
            "firmware: rejecting hub child outside tracked port range port={} max={}",
            port,
            MAX_HUB_PORTS
        );
        return;
    };
    let child_device_id = match topology.connect_device(
        child_info.device_address,
        UsbDeviceRoute::Downstream {
            hub_device_id,
            port,
        },
    ) {
        Ok(device_id) => device_id,
        Err(error) => {
            log::warn!(
                "firmware: usb topology downstream device register failed: {:?}",
                error
            );
            bus_handle.free_address(child_info.device_address);
            return;
        }
    };
    if attach_hid_interfaces_for_device(
        sender,
        bus_handle,
        topology,
        active_slots,
        child_device_id,
        &child_info,
        child_config_desc,
        &[port + 1],
        MirrorCandidateId(port_index as u8),
        mirror_capture,
        device_commands,
    )
    .await
    .is_ok()
    {
        hub_port_devices[port_index] = Some(child_device_id);
        return;
    }

    let _ =
        remove_device_and_notify(sender, bus_handle, topology, active_slots, child_device_id).await;
}

pub(super) async fn handle_hub_device_removed<'d>(
    sender: &crate::runtime_task::ControlSender,
    bus_handle: &FirmwareBusHandle<'d>,
    topology: &mut DefaultUsbTopologyManager,
    active_slots: &mut [Option<ActiveUsbInterfaceSlot<'d>>; MAX_ACTIVE_USB_INTERFACES],
    hub_port_devices: &mut [Option<DeviceId>; MAX_HUB_PORTS],
    port: u8,
) {
    log::info!("firmware: hub device removed port={}", port);
    if let Some(port_index) =
        hidshift::usb_hid::topology::tracked_hub_port_index::<MAX_HUB_PORTS>(port)
    {
        if let Some(child_device_id) = hub_port_devices[port_index].take() {
            let _ = remove_device_and_notify(
                sender,
                bus_handle,
                topology,
                active_slots,
                child_device_id,
            )
            .await;
        }
    }
}

pub(super) async fn handle_usb_reader_failure<'d>(
    sender: &crate::runtime_task::ControlSender,
    topology: &mut DefaultUsbTopologyManager,
    active_slots: &mut [Option<ActiveUsbInterfaceSlot<'d>>; MAX_ACTIVE_USB_INTERFACES],
    UsbReaderFailure {
        device_id,
        interface_id,
        error,
    }: UsbReaderFailure,
) -> Option<DeviceId> {
    if !active_slots
        .iter()
        .flatten()
        .any(|slot| slot.interface_id == interface_id && slot.session.device_id() == device_id)
    {
        return None;
    }
    log::warn!(
        "firmware: usb read failed device={} interface={} err={:?}",
        device_id.0,
        interface_id.0,
        error
    );
    remove_interface_and_notify(sender, topology, active_slots, interface_id).await;
    sender
        .send(ControlMessage::DiagnosticsEvent(
            RuntimeDiagnosticsEvent::UsbError,
        ))
        .await;
    (!active_slots
        .iter()
        .flatten()
        .any(|slot| slot.session.device_id() == device_id))
    .then_some(device_id)
}

async fn quiesce_ble_for_usb_enumeration(
    ble_quiesce_request: Sender<'static, CriticalSectionRawMutex, (), 1>,
    ble_quiesce_ready: Receiver<'static, CriticalSectionRawMutex, (), 1>,
) {
    log::debug!("firmware: usb requesting ble quiesce for hub enumeration");
    if with_timeout(
        Duration::from_millis(BLE_QUIESCE_HANDSHAKE_TIMEOUT_MS),
        async {
            ble_quiesce_request.send(()).await;
            ble_quiesce_ready.receive().await;
        },
    )
    .await
    .is_err()
    {
        log::error!("firmware: USB BLE quiesce handshake timed out; rebooting");
        esp_hal::system::software_reset();
    }
    log::debug!("firmware: usb ble quiesce ready for hub enumeration");
}

async fn resume_ble_after_usb_enumeration(
    ble_quiesce_done: Sender<'static, CriticalSectionRawMutex, (), 1>,
) {
    if with_timeout(
        Duration::from_millis(BLE_QUIESCE_HANDSHAKE_TIMEOUT_MS),
        ble_quiesce_done.send(()),
    )
    .await
    .is_err()
    {
        log::error!("firmware: USB BLE resume handshake timed out; rebooting");
        esp_hal::system::software_reset();
    }
}

async fn enumerate_hub_port_with_retries<'d, A: embassy_usb_driver::host::UsbHostAllocator<'d>>(
    hub: &mut HubHandler<'d, A, MAX_HUB_PORTS>,
    config_buf: &mut [u8],
    port: u8,
    speed: embassy_usb_driver::Speed,
) -> Result<(embassy_usb_host::handler::EnumerationInfo, usize), embassy_usb_host::EnumerationError>
{
    const ATTEMPTS: usize = 4;
    let mut attempt = 0usize;
    loop {
        attempt += 1;
        let result = with_timeout(
            Duration::from_millis(HUB_CHILD_ENUMERATION_TIMEOUT_MS),
            hub.enumerate_port(config_buf, port, speed),
        )
        .await;
        match result {
            Ok(Ok(result)) => return Ok(result),
            Ok(Err(error)) if attempt < ATTEMPTS => {
                log::debug!(
                    "firmware: hub child enumerate retry port={} attempt={} err={:?}",
                    port,
                    attempt,
                    error
                );
                Timer::after_millis(100).await;
            }
            Ok(Err(error)) => return Err(error),
            Err(_) if attempt < ATTEMPTS => {
                log::debug!(
                    "firmware: hub child enumerate retry port={} attempt={} err=Timeout",
                    port,
                    attempt
                );
                Timer::after_millis(100).await;
            }
            Err(_) => return Err(embassy_usb_host::EnumerationError::RequestFailed),
        }
    }
}

pub(super) async fn attach_hid_interfaces_for_device<'d>(
    sender: &crate::runtime_task::ControlSender,
    bus_handle: &FirmwareBusHandle<'d>,
    topology: &mut DefaultUsbTopologyManager,
    active_slots: &mut [Option<ActiveUsbInterfaceSlot<'d>>; MAX_ACTIVE_USB_INTERFACES],
    device_id: DeviceId,
    enum_info: &embassy_usb_host::handler::EnumerationInfo,
    config_desc: &[u8],
    physical_port_path: &[u8],
    mirror_candidate: MirrorCandidateId,
    mirror_capture: &mut MirrorCaptureScratch,
    device_commands: DeviceCommandSender,
) -> Result<(), ()>
where
    'd: 'static,
{
    let mut pending_readers = heapless::Vec::<
        (
            usize,
            UsbHidReader<'d, FirmwareBusHandle<'d>>,
            DeviceId,
            InterfaceId,
        ),
        MAX_ACTIVE_USB_INTERFACES,
    >::new();
    let product_name = read_usb_product_name(bus_handle, enum_info)
        .await
        .unwrap_or_else(FixedName::empty);
    let identity =
        match read_usb_string_units(bus_handle, enum_info, enum_info.device_desc.serial_number)
            .await
        {
            Some(serial) if !serial.is_empty() => hidshift::InputIdentity::from_serial_utf16(
                enum_info.device_desc.vendor_id,
                enum_info.device_desc.product_id,
                &serial,
            )
            .unwrap_or_else(|| {
                hidshift::InputIdentity::from_port_path(
                    enum_info.device_desc.vendor_id,
                    enum_info.device_desc.product_id,
                    physical_port_path,
                )
            }),
            _ => hidshift::InputIdentity::from_port_path(
                enum_info.device_desc.vendor_id,
                enum_info.device_desc.product_id,
                physical_port_path,
            ),
        };
    let hid_interfaces = match find_hid_interfaces::<8>(config_desc) {
        Ok(interfaces) if !interfaces.is_empty() => interfaces,
        Ok(_) => {
            log::warn!("firmware: usb hid interface missing");
            return Err(());
        }
        Err(error) => {
            log::warn!("firmware: usb hid interface scan failed: {:?}", error);
            return Err(());
        }
    };
    if hid_interfaces.len() > 1 {
        log::info!(
            "firmware: usb composite hid detected interfaces={}",
            hid_interfaces.len()
        );
    }

    for hid_info in hid_interfaces.iter().copied() {
        let Some(slot_index) = active_slots.iter().position(Option::is_none) else {
            log::warn!(
                "firmware: skipping USB HID interface={} to preserve host control channel",
                hid_info.interface_number
            );
            continue;
        };
        let interface_id = match topology.register_interface(device_id, hid_info.interface_number) {
            Ok(interface_id) => interface_id,
            Err(error) => {
                log::warn!(
                    "firmware: usb topology interface register failed: {:?}",
                    error
                );
                return Err(());
            }
        };
        let mut control = match UsbHidControl::new(bus_handle, hid_info, enum_info) {
            Ok(control) => control,
            Err(error) => {
                log::warn!("firmware: usb hid control unsupported: {:?}", error);
                return Err(());
            }
        };
        match with_timeout(Duration::from_millis(500), control.set_idle(0, 0)).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => log::debug!(
                "firmware: usb set_idle failed interface={} err={:?}",
                interface_id.0,
                error
            ),
            Err(_) => log::debug!(
                "firmware: usb set_idle timed out interface={}",
                interface_id.0
            ),
        }
        if hid_info.supports_set_protocol() {
            match with_timeout(
                Duration::from_millis(500),
                control.ensure_protocol(PROTOCOL_REPORT),
            )
            .await
            {
                Ok(Ok(())) => {}
                Ok(Err(error)) => log::debug!(
                    "firmware: usb set_protocol(report) failed interface={} err={:?}",
                    interface_id.0,
                    error
                ),
                Err(_) => log::debug!(
                    "firmware: usb set_protocol(report) timed out interface={}",
                    interface_id.0
                ),
            }
        }

        let mut report_descriptor_buf = [0u8; REPORT_DESCRIPTOR_BUF_LEN];
        let session = match fetch_report_descriptor_with_retries(
            &mut control,
            &mut report_descriptor_buf,
            interface_id,
        )
        .await
        {
            Ok(len) => {
                let report_descriptor =
                    ReportDescriptor::<MAX_REPORT_FIELDS>::parse(&report_descriptor_buf[..len]);
                let descriptor = match to_core_descriptor(&report_descriptor) {
                    Ok(descriptor) => descriptor,
                    Err(error) => {
                        log::warn!(
                            "firmware: usb descriptor capacity exceeded interface={} err={:?}",
                            interface_id.0,
                            error
                        );
                        return Err(());
                    }
                };
                let source = match hidshift::UsbHidInterfaceSnapshot::new(
                    device_id,
                    interface_id,
                    hid_info.interface_number,
                    0,
                    hid_info.interface_subclass,
                    hid_info.interface_protocol,
                    &report_descriptor_buf[..len],
                ) {
                    Ok(source) => source,
                    Err(error) => {
                        log::warn!(
                            "firmware: usb source snapshot rejected interface={} err={:?}",
                            interface_id.0,
                            error
                        );
                        return Err(());
                    }
                };
                match UsbHidInterfaceRuntimeSession::<MAX_REPORT_FIELDS, MAX_REPORT_EVENTS>::from_source_snapshot(
                    source,
                    descriptor,
                    hid_info.boot_keyboard_led_fallback_allowed(),
                ) {
                    Ok(session) => session,
                    Err(error) => {
                        log::warn!(
                            "firmware: usb descriptor unsupported interface={} err={:?}",
                            interface_id.0,
                            error
                        );
                        return Err(());
                    }
                }
            }
            Err(error) => {
                log::warn!(
                    "firmware: usb report descriptor read failed interface={} err={:?}",
                    interface_id.0,
                    error
                );
                return Err(());
            }
        };
        drop(control);

        let led_output = if let Some(report) = session.led_output() {
            match report.build(KeyboardLedState::empty()) {
                Ok(bytes) => {
                    match UsbKeyboardLedWriter::new_for_interface(bus_handle, hid_info, enum_info) {
                        Ok(mut writer) => match writer.write_leds(bytes).await {
                            Ok(()) => true,
                            Err(error) => {
                                log::debug!(
                                    "firmware: usb led output unavailable interface={} err={:?}",
                                    interface_id.0,
                                    error
                                );
                                false
                            }
                        },
                        Err(error) => {
                            log::debug!(
                                "firmware: usb led output unavailable interface={} err={:?}",
                                interface_id.0,
                                error
                            );
                            false
                        }
                    }
                }
                Err(error) => {
                    log::debug!(
                        "firmware: usb led output invalid interface={} err={:?}",
                        interface_id.0,
                        error
                    );
                    false
                }
            }
        } else {
            false
        };

        let reader = match UsbHidReader::new(bus_handle, hid_info, enum_info) {
            Ok(reader) => reader,
            Err(HidError::NoPipe) => {
                log::warn!(
                    "firmware: skipping USB HID interface={} because no host channel is available",
                    hid_info.interface_number
                );
                let _ = topology.remove_interface(interface_id);
                continue;
            }
            Err(error) => {
                log::warn!("firmware: usb hid reader unsupported: {:?}", error);
                return Err(());
            }
        };
        log::info!(
            "firmware: usb runtime session ready device={} interface={} fields={} report_ids={} interval_ms={} out_ep=0x{:02x}",
            session.device_id().0,
            session.interface_id().0,
            session.descriptor().len(),
            session.descriptor().has_report_ids,
            hid_info.interrupt_in_interval_ms,
            hid_info.interrupt_out_ep
        );
        sender
            .send(ControlMessage::UsbHidInterfaceConnected {
                interface_id,
                device_id,
                led_output: led_output.then(|| session.led_output()).flatten(),
            })
            .await;
        sender
            .send(ControlMessage::UsbDeviceMetadataUpdated {
                device_id,
                vendor_id: enum_info.device_desc.vendor_id,
                product_id: enum_info.device_desc.product_id,
                instance_hash: identity.instance_hash,
                name: product_name,
                flags: session.device_kind_flags(),
            })
            .await;
        active_slots[slot_index] = Some(ActiveUsbInterfaceSlot {
            interface_id,
            led_output,
            hid_info,
            enum_info: *enum_info,
            session,
            last_led_bytes: None,
            _lifetime: PhantomData,
            mirror_session: None,
        });
        pending_readers
            .push((slot_index, reader, device_id, interface_id))
            .map_err(|_| ())?;
    }

    if pending_readers.is_empty() {
        log::warn!("firmware: usb device has no serviceable HID interfaces");
        return Err(());
    }

    if let Some(session) = device_link_session() {
        publish_mirror_profile(
            sender,
            bus_handle,
            active_slots,
            device_id,
            enum_info,
            config_desc,
            mirror_candidate,
            physical_port_path,
            mirror_capture,
            device_commands,
            session,
        )
        .await;
    }

    // Publish topology and finish profile transfer before a reader can
    // submit input. The runtime gives the topology messages priority.
    for (slot_index, reader, device_id, interface_id) in pending_readers {
        let decoder = {
            let Some(slot) = active_slots[slot_index].as_ref() else {
                return Err(());
            };
            UsbInputDecoder {
                reader: ReaderGeneration::attach(slot_index),
                endpoint: slot.hid_info.interrupt_in_ep,
                descriptor: slot.session.descriptor().clone(),
            }
        };
        let reader_task = match usb_interface_reader_task(reader, device_id, interface_id, decoder)
        {
            Ok(token) => token,
            Err(_) => {
                log::warn!(
                    "firmware: usb reader task capacity exceeded device={} interface={}",
                    device_id.0,
                    interface_id.0
                );
                return Err(());
            }
        };
        crate::spawn_wired_io(Ok(reader_task), "usb-interface-reader");
    }

    Ok(())
}

async fn fetch_report_descriptor_with_retries<'d>(
    control: &mut UsbHidControl<'d, FirmwareBusHandle<'d>>,
    report_descriptor_buf: &mut [u8; REPORT_DESCRIPTOR_BUF_LEN],
    interface_id: InterfaceId,
) -> Result<usize, HidError> {
    const ATTEMPTS: usize = 3;
    let mut attempt = 0usize;
    loop {
        attempt += 1;
        let result = with_timeout(
            Duration::from_millis(HID_REPORT_DESCRIPTOR_TIMEOUT_MS),
            control.fetch_report_descriptor(report_descriptor_buf),
        )
        .await;
        match result {
            Ok(Ok(bytes)) => return Ok(bytes.len()),
            Ok(Err(error)) if attempt < ATTEMPTS => {
                log::debug!(
                    "firmware: usb report descriptor read retry interface={} attempt={} err={:?}",
                    interface_id.0,
                    attempt,
                    error
                );
                Timer::after_millis(100).await;
            }
            Ok(Err(error)) => return Err(error),
            Err(_) if attempt < ATTEMPTS => {
                log::debug!(
                    "firmware: usb report descriptor read retry interface={} attempt={} err=Timeout",
                    interface_id.0,
                    attempt
                );
                Timer::after_millis(100).await;
            }
            Err(_) => return Err(HidError::Transfer(PipeError::Timeout)),
        }
    }
}

pub(super) async fn remove_device_and_notify<'d>(
    sender: &crate::runtime_task::ControlSender,
    bus_handle: &FirmwareBusHandle<'d>,
    topology: &mut DefaultUsbTopologyManager,
    active_slots: &mut [Option<ActiveUsbInterfaceSlot<'d>>; MAX_ACTIVE_USB_INTERFACES],
    device_id: DeviceId,
) -> Result<(), ()> {
    let mut disconnected = heapless::Vec::<InterfaceId, MAX_ACTIVE_USB_INTERFACES>::new();
    let mut result = Ok(());

    match topology.remove_device(device_id) {
        Ok(removal) => {
            for interface in removal.interfaces() {
                detach_active_slot_by_interface(
                    active_slots,
                    interface.interface_id,
                    &mut disconnected,
                );
            }
            for device in removal.devices() {
                bus_handle.free_address(device.usb_address);
            }
        }
        Err(error) => {
            log::warn!(
                "firmware: usb topology remove failed device={} err={:?}",
                device_id.0,
                error
            );
            result = Err(());
        }
    }

    detach_active_slots_for_device(active_slots, device_id, &mut disconnected);
    sender
        .send(ControlMessage::MirrorSourceDisconnected { device_id })
        .await;
    for interface_id in disconnected {
        sender
            .send(ControlMessage::UsbHidInterfaceDisconnected { interface_id })
            .await;
    }

    result
}

async fn remove_interface_and_notify<'d>(
    sender: &crate::runtime_task::ControlSender,
    topology: &mut DefaultUsbTopologyManager,
    active_slots: &mut [Option<ActiveUsbInterfaceSlot<'d>>; MAX_ACTIVE_USB_INTERFACES],
    interface_id: InterfaceId,
) {
    if let Err(error) = topology.remove_interface(interface_id) {
        log::warn!(
            "firmware: usb topology interface remove failed interface={} err={:?}",
            interface_id.0,
            error
        );
    }

    let mut disconnected = heapless::Vec::<InterfaceId, MAX_ACTIVE_USB_INTERFACES>::new();
    detach_active_slot_by_interface(active_slots, interface_id, &mut disconnected);
    for interface_id in disconnected {
        sender
            .send(ControlMessage::UsbHidInterfaceDisconnected { interface_id })
            .await;
    }
}

fn detach_active_slot_by_interface<'d>(
    active_slots: &mut [Option<ActiveUsbInterfaceSlot<'d>>; MAX_ACTIVE_USB_INTERFACES],
    interface_id: InterfaceId,
    disconnected: &mut heapless::Vec<InterfaceId, MAX_ACTIVE_USB_INTERFACES>,
) {
    for (index, slot) in active_slots.iter_mut().enumerate() {
        let should_detach = matches!(slot, Some(slot) if slot.interface_id == interface_id);
        if should_detach {
            ReaderGeneration::detach(index);
            if let Some(slot) = slot.take() {
                push_unique_interface_id(disconnected, slot.interface_id);
            }
        }
    }
}

fn detach_active_slots_for_device<'d>(
    active_slots: &mut [Option<ActiveUsbInterfaceSlot<'d>>; MAX_ACTIVE_USB_INTERFACES],
    device_id: DeviceId,
    disconnected: &mut heapless::Vec<InterfaceId, MAX_ACTIVE_USB_INTERFACES>,
) {
    for (index, slot) in active_slots.iter_mut().enumerate() {
        let should_detach = matches!(slot, Some(slot) if slot.session.device_id() == device_id);
        if should_detach {
            ReaderGeneration::detach(index);
            if let Some(slot) = slot.take() {
                push_unique_interface_id(disconnected, slot.interface_id);
            }
        }
    }
}

fn push_unique_interface_id<const N: usize>(
    interfaces: &mut heapless::Vec<InterfaceId, N>,
    interface_id: InterfaceId,
) {
    if !interfaces.iter().any(|existing| *existing == interface_id) {
        let _ = interfaces.push(interface_id);
    }
}
