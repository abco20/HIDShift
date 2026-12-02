use super::mirror_profile::{
    MirrorCaptureScratch, publish_mirror_profile, read_usb_product_name, read_usb_string_units,
    to_core_descriptor,
};
use super::reader::{READER_SLOTS, UsbInputDecoder, UsbReaderFailure, usb_interface_reader_task};
use super::{
    ActiveUsbInterfaceSlot, FirmwareBusHandle, HID_REPORT_DESCRIPTOR_TIMEOUT_MS,
    MAX_ACTIVE_USB_INTERFACES, MAX_HUB_PORTS, MAX_REPORT_EVENTS, MAX_REPORT_FIELDS,
    REPORT_DESCRIPTOR_BUF_LEN, USB_LED_WRITE_TIMEOUT_MS,
};
use crate::platform::mirror_uart::{DeviceCommandSender, device_link_session};
use crate::platform::usb_output_transport::UsbKeyboardLedWriter;
use crate::platform::usb_transport::{UsbHidControl, UsbHidReader};
use core::marker::PhantomData;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::channel::{Channel, Sender};
use embassy_time::{Duration, Timer, with_timeout};
use embassy_usb_driver::Speed;
use embassy_usb_driver::host::{DeviceEvent, PipeError};
use embassy_usb_host::class::hid::{HidError, PROTOCOL_REPORT, ReportDescriptor};
use embassy_usb_synopsys_otg::host::OtgHost;
use hidshift::MirrorCandidateId;
use hidshift::ids::{DeviceId, InterfaceId};
use hidshift::input::KeyboardLedState;
use hidshift::runtime::RuntimeDiagnosticsEvent;
use hidshift::runtime::message::ControlMessage;
use hidshift::storage::FixedName;
use hidshift::usb_hid::host_interface::{
    HidInterfaceInfo, find_hid_interfaces, select_hid_reader_slot,
};
use hidshift::usb_hid::host_runtime::UsbHidInterfaceRuntimeSession;
use hidshift::usb_hid::topology::{DefaultUsbTopologyManager, UsbDeviceRoute};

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

pub(super) enum HubAttachmentError {
    Unregistered,
    Registered(DeviceId),
}

pub(super) async fn handle_hub_device_enumerated<'d>(
    sender: &crate::runtime_task::ControlSender,
    bus_handle: &FirmwareBusHandle<'d>,
    topology: &mut DefaultUsbTopologyManager,
    active_slots: &mut [Option<ActiveUsbInterfaceSlot<'d>>; MAX_ACTIVE_USB_INTERFACES],
    hub_device_id: DeviceId,
    port: u8,
    child_info: embassy_usb_host::handler::EnumerationInfo,
    child_config_desc: &[u8],
    mirror_capture: &mut MirrorCaptureScratch,
    device_commands: DeviceCommandSender,
) -> Result<(), HubAttachmentError>
where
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
        return Err(HubAttachmentError::Unregistered);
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
            return Err(HubAttachmentError::Unregistered);
        }
    };
    attach_hid_interfaces_for_device(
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
    .map_err(|()| HubAttachmentError::Registered(child_device_id))
}

pub(super) async fn remove_hub_child<'d>(
    sender: &crate::runtime_task::ControlSender,
    bus_handle: &FirmwareBusHandle<'d>,
    topology: &mut DefaultUsbTopologyManager,
    active_slots: &mut [Option<ActiveUsbInterfaceSlot<'d>>; MAX_ACTIVE_USB_INTERFACES],
    hub_device_id: DeviceId,
    port: u8,
) {
    let route = UsbDeviceRoute::Downstream {
        hub_device_id,
        port,
    };
    let child_device_id = topology
        .devices()
        .find(|child| child.route == route)
        .map(|child| child.device_id);
    if let Some(child_device_id) = child_device_id {
        let _ =
            remove_device_and_notify(sender, bus_handle, topology, active_slots, child_device_id)
                .await;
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
        let select_slot = |standard_input| {
            let slots = active_slots
                .iter()
                .map(|slot| slot.as_ref().map(|slot| slot.standard_input));
            select_hid_reader_slot(slots, standard_input)
        };
        let Some(provisional_slot) = select_slot(true) else {
            log::warn!(
                "firmware: skipping USB HID device={} interface={} to reserve a control channel",
                device_id.0,
                hid_info.interface_number
            );
            continue;
        };
        let replacing_raw = active_slots[provisional_slot].is_some();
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
                if replacing_raw {
                    let _ = topology.remove_interface(interface_id);
                    continue;
                }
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

        let session =
            read_hid_session(&mut control, hid_info, device_id, interface_id, identity).await;
        drop(control);
        let session = match session {
            Ok(session) => session,
            Err(()) if replacing_raw => {
                let _ = topology.remove_interface(interface_id);
                continue;
            }
            Err(()) => return Err(()),
        };
        let device_kind_flags = session.device_kind_flags();
        let standard_input = device_kind_flags != 0;
        let Some(slot_index) = select_slot(standard_input) else {
            log::debug!(
                "firmware: skipping raw-only USB device={} interface={} to reserve a control channel",
                device_id.0,
                hid_info.interface_number
            );
            let _ = topology.remove_interface(interface_id);
            continue;
        };

        // The descriptor control pipe has been released. Use that channel
        // briefly so an allocation failure leaves the previous reader active.
        let reader = match UsbHidReader::new(bus_handle, hid_info, enum_info) {
            Ok(reader) => reader,
            Err(error) => {
                log::warn!(
                    "firmware: skipping USB HID device={} interface={} reader unavailable: {:?}",
                    device_id.0,
                    hid_info.interface_number,
                    error
                );
                let _ = topology.remove_interface(interface_id);
                continue;
            }
        };

        if let Some(previous) = &active_slots[slot_index] {
            let previous_interface = previous.interface_id;
            if let Some(index) = pending_readers
                .iter()
                .position(|(_, _, _, interface)| *interface == previous_interface)
            {
                pending_readers.remove(index);
            }
            log::info!(
                "firmware: reclaiming raw-only USB interface={} for device={} interface={}",
                previous_interface.0,
                device_id.0,
                interface_id.0
            );
            remove_interface_and_notify(sender, topology, active_slots, previous_interface).await;
        }

        let led_output = if let Some(report) = session.led_output() {
            match report.build(KeyboardLedState::empty()) {
                Ok(bytes) => {
                    match UsbKeyboardLedWriter::new_for_interface(bus_handle, hid_info, enum_info) {
                        Ok(mut writer) => match with_timeout(
                            Duration::from_millis(USB_LED_WRITE_TIMEOUT_MS),
                            writer.write_leds(bytes),
                        )
                        .await
                        {
                            Ok(Ok(())) => true,
                            error => {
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

        log::info!(
            "firmware: usb runtime session ready device={} interface={} number={} fields={} report_ids={} interval_ms={} out_ep=0x{:02x} flags=0x{:02x}",
            session.device_id().0,
            session.interface_id().0,
            hid_info.interface_number,
            session.descriptor().len(),
            session.descriptor().has_report_ids,
            hid_info.interrupt_in_interval_ms,
            hid_info.interrupt_out_ep,
            device_kind_flags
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
                flags: device_kind_flags,
            })
            .await;
        active_slots[slot_index] = Some(ActiveUsbInterfaceSlot {
            interface_id,
            standard_input,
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
                reader: READER_SLOTS[slot_index].attach(),
                endpoint: slot.hid_info.interrupt_in_ep,
                descriptor: slot.session.descriptor().clone(),
            }
        };
        let generation = decoder.reader;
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
        generation.start();
        crate::spawn_wired_io(Ok(reader_task), "usb-interface-reader");
    }

    Ok(())
}

async fn read_hid_session<'d>(
    control: &mut UsbHidControl<'d, FirmwareBusHandle<'d>>,
    hid_info: HidInterfaceInfo,
    device_id: DeviceId,
    interface_id: InterfaceId,
    identity: hidshift::InputIdentity,
) -> Result<UsbHidInterfaceRuntimeSession<MAX_REPORT_FIELDS, MAX_REPORT_EVENTS>, ()> {
    let mut report_descriptor_buf = [0u8; REPORT_DESCRIPTOR_BUF_LEN];
    let len =
        fetch_report_descriptor_with_retries(control, &mut report_descriptor_buf, interface_id)
            .await
            .map_err(|error| {
                log::warn!(
                    "firmware: usb report descriptor read failed interface={} err={:?}",
                    interface_id.0,
                    error
                );
            })?;
    let bytes = &report_descriptor_buf[..len];
    let parsed = ReportDescriptor::<MAX_REPORT_FIELDS>::parse(bytes);
    let mut descriptor = to_core_descriptor(&parsed).map_err(|error| {
        log::warn!(
            "firmware: usb descriptor capacity exceeded interface={} err={:?}",
            interface_id.0,
            error
        );
    })?;
    descriptor.apply_input_quirks(
        identity.vendor_id,
        identity.product_id,
        hid_info.interface_number,
    );
    let source = hidshift::UsbHidInterfaceSnapshot::new(
        device_id,
        interface_id,
        hid_info.interface_number,
        0,
        hid_info.interface_subclass,
        hid_info.interface_protocol,
        bytes,
    )
    .map_err(|error| {
        log::warn!(
            "firmware: usb source snapshot rejected interface={} err={:?}",
            interface_id.0,
            error
        );
    })?;
    UsbHidInterfaceRuntimeSession::from_source_snapshot(
        source,
        descriptor,
        hid_info.boot_keyboard_led_fallback_allowed(),
    )
    .map_err(|error| {
        log::warn!(
            "firmware: usb descriptor unsupported interface={} err={:?}",
            interface_id.0,
            error
        );
    })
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
    let removal = topology.remove_device(device_id);
    let disconnected = detach_active_slots(active_slots, |slot| {
        slot.session.device_id() == device_id
            || removal.as_ref().is_ok_and(|removal| {
                removal
                    .interfaces()
                    .any(|interface| interface.interface_id == slot.interface_id)
            })
    })
    .await;

    let result = match removal {
        Ok(removal) => {
            for device in removal.devices() {
                bus_handle.free_address(device.usb_address);
                sender
                    .send(ControlMessage::MirrorSourceDisconnected {
                        device_id: device.device_id,
                    })
                    .await;
            }
            Ok(())
        }
        Err(error) => {
            log::warn!(
                "firmware: usb topology remove failed device={} err={:?}",
                device_id.0,
                error
            );
            sender
                .send(ControlMessage::MirrorSourceDisconnected { device_id })
                .await;
            Err(())
        }
    };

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
    let mirror_source = active_slots
        .iter()
        .flatten()
        .find(|slot| slot.interface_id == interface_id && slot.mirror_session.is_some())
        .map(|slot| slot.session.device_id());
    if let Err(error) = topology.remove_interface(interface_id) {
        log::warn!(
            "firmware: usb topology interface remove failed interface={} err={:?}",
            interface_id.0,
            error
        );
    }

    for interface_id in
        detach_active_slots(active_slots, |slot| slot.interface_id == interface_id).await
    {
        sender
            .send(ControlMessage::UsbHidInterfaceDisconnected { interface_id })
            .await;
    }
    if let Some(device_id) = mirror_source {
        // Exact mirroring requires a reader for every interrupt IN interface.
        for slot in active_slots
            .iter_mut()
            .flatten()
            .filter(|slot| slot.session.device_id() == device_id)
        {
            slot.mirror_session = None;
        }
        sender
            .send(ControlMessage::MirrorSourceDisconnected { device_id })
            .await;
    }
}

async fn detach_active_slots<'d>(
    active_slots: &mut [Option<ActiveUsbInterfaceSlot<'d>>; MAX_ACTIVE_USB_INTERFACES],
    matches: impl Fn(&ActiveUsbInterfaceSlot<'d>) -> bool,
) -> heapless::Vec<InterfaceId, MAX_ACTIVE_USB_INTERFACES> {
    let mut stopping = [false; MAX_ACTIVE_USB_INTERFACES];
    let mut disconnected = heapless::Vec::new();
    for (index, slot) in active_slots.iter_mut().enumerate() {
        if slot.as_ref().is_some_and(&matches) {
            READER_SLOTS[index].cancel();
            stopping[index] = true;
            if let Some(slot) = slot.take() {
                let _ = disconnected.push(slot.interface_id);
            }
        }
    }
    for (index, stop) in stopping.into_iter().enumerate() {
        if stop {
            READER_SLOTS[index].wait_stopped().await;
        }
    }
    disconnected
}
