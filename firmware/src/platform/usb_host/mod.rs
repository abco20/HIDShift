mod command;
mod enumeration;
mod hub;
mod mirror_profile;
mod reader;
mod reader_generation;

use crate::platform::mirror_uart::{DEVICE_LINK_SESSION, DeviceCommandSender};
use command::handle_usb_command;
use core::marker::PhantomData;
use core::pin::pin;
use embassy_executor::Spawner;
use embassy_futures::select::{Either, Either3, Either4, select, select3, select4};
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::channel::{Receiver, Sender};
use embassy_time::{Duration, Timer, with_timeout};
use embassy_usb_host::{BusRoute, BusState};
use embassy_usb_synopsys_otg::PhyType;
use embassy_usb_synopsys_otg::host::{
    HostStateStorage, OtgHost, OtgHostAllocator, OtgHostInstance,
};
use enumeration::{
    HubAttachmentError, USB_ROOT_EVENT_QUEUE, UsbRootTaskEvent, attach_hid_interfaces_for_device,
    handle_hub_device_enumerated, handle_usb_reader_failure, quiesce_ble_for_usb_enumeration,
    remove_device_and_notify, remove_hub_child, resume_ble_after_usb_enumeration,
    usb_root_event_task,
};
use esp_hal::otg_fs::Usb;
use esp_hal::peripherals::Interrupt;
use esp_synopsys_usb_otg::UsbPeripheral;
use hidshift::MirrorCandidateId;
use hidshift::ids::InterfaceId;
use hidshift::runtime::message::ControlMessage;
use hidshift::runtime::{
    RUNTIME_USB_COMMAND_QUEUE_CAPACITY, RuntimeDiagnosticsEvent, UsbHostTaskCommand,
};
use hidshift::usb_hid::host_interface::{HidInterfaceInfo, config_descriptor_has_interface_class};
use hidshift::usb_hid::host_runtime::UsbHidInterfaceRuntimeSession;
use hidshift::usb_hid::topology::{DefaultUsbTopologyManager, UsbDeviceRoute};
use hub::{Hub, HubChildError, HubEvent, HubPollError};
use mirror_profile::{MIRROR_CAPTURE_STORAGE, refresh_mirror_profiles};
use reader::{USB_READER_FAILURES, usb_interrupt_handler};
use static_cell::ConstStaticCell;

pub(crate) type ReaderGeneration = reader_generation::ReaderGeneration<'static>;

const HOST_CHANNELS: usize = 8;
const CONFIG_DESCRIPTOR_BUF_LEN: usize = 512;
const REPORT_DESCRIPTOR_BUF_LEN: usize = hidshift::USB_HID_REPORT_DESCRIPTOR_MAX_LEN;
const REPORT_BUF_LEN: usize = hidshift::USB_HID_REPORT_MAX_LEN;
const MAX_REPORT_FIELDS: usize = 48;
const MAX_REPORT_EVENTS: usize = 32;
// ESP32-S3 exposes eight host channels. The hub permanently owns its
// interrupt and control pipes, so at most five HID readers are kept active and
// the final channel remains available for LED, control, and optional OUT work.
const MAX_ACTIVE_USB_INTERFACES: usize = 5;
const MAX_HUB_PORTS: usize = 4;
const USB_ROOT_ENUMERATION_TIMEOUT_MS: u64 = 5_000;
const HID_REPORT_DESCRIPTOR_TIMEOUT_MS: u64 = 2_000;
const USB_CONTROL_REQUEST_TIMEOUT_MS: u64 = 500;
const USB_LED_WRITE_TIMEOUT_MS: u64 = 20;
const BLE_QUIESCE_HANDSHAKE_TIMEOUT_MS: u64 = 2_000;

static HOST_STATE: HostStateStorage<HOST_CHANNELS> = HostStateStorage::new();
static BUS_STATE: BusState = BusState::new();

type FirmwareBusHandle<'d> = embassy_usb_host::BusHandle<'d, OtgHostAllocator<'d>>;

struct ActiveUsbInterfaceSlot<'d> {
    interface_id: InterfaceId,
    led_output: bool,
    hid_info: HidInterfaceInfo,
    enum_info: embassy_usb_host::handler::EnumerationInfo,
    session: UsbHidInterfaceRuntimeSession<MAX_REPORT_FIELDS, MAX_REPORT_EVENTS>,
    last_led_bytes: Option<hidshift::usb_hid::output::KeyboardLedOutputBytes>,
    _lifetime: PhantomData<&'d ()>,
    mirror_session: Option<u32>,
}

// The USB task polls several nested futures while retaining up to eight HID
// sessions. Keep its long-lived state out of the executor's thread stack; the
// ESP32-S3 USB host path otherwise needs more stack than the shared executor
// task has available during its first poll.
type StaticActiveUsbInterfaceSlot = ActiveUsbInterfaceSlot<'static>;

static CONFIG_DESCRIPTOR_STORAGE: ConstStaticCell<[u8; CONFIG_DESCRIPTOR_BUF_LEN]> =
    ConstStaticCell::new([0; CONFIG_DESCRIPTOR_BUF_LEN]);
static TOPOLOGY_STORAGE: ConstStaticCell<DefaultUsbTopologyManager> =
    ConstStaticCell::new(DefaultUsbTopologyManager::new());
static ACTIVE_SLOTS_STORAGE: ConstStaticCell<
    [Option<StaticActiveUsbInterfaceSlot>; MAX_ACTIVE_USB_INTERFACES],
> = ConstStaticCell::new([const { None }; MAX_ACTIVE_USB_INTERFACES]);

#[embassy_executor::task]
pub async fn usb_input_task(
    spawner: Spawner,
    sender: crate::runtime_task::ControlSender,
    receiver: Receiver<
        'static,
        CriticalSectionRawMutex,
        UsbHostTaskCommand,
        RUNTIME_USB_COMMAND_QUEUE_CAPACITY,
    >,
    device_commands: DeviceCommandSender,
    usb0: esp_hal::peripherals::USB0<'static>,
    usb_dp: esp_hal::peripherals::GPIO20<'static>,
    usb_dm: esp_hal::peripherals::GPIO19<'static>,
    ble_quiesce_request: Sender<'static, CriticalSectionRawMutex, (), 1>,
    ble_quiesce_ready: Receiver<'static, CriticalSectionRawMutex, (), 1>,
    ble_quiesce_done: Sender<'static, CriticalSectionRawMutex, (), 1>,
) {
    log::info!("firmware: usb input task boot");
    log::info!("firmware: waiting for USB HID device on OTG");

    // esp-hal binds the USB interrupt to AppCpu, which owns the controller.
    esp_hal::interrupt::bind_handler(Interrupt::USB, usb_interrupt_handler);
    let usb = Usb::new(usb0, usb_dp, usb_dm);
    let host = new_otg_host(usb);
    let port_control = host.port_control();

    let (bus_controller, bus_handle) = embassy_usb_host::bus(host, &BUS_STATE);
    let config_buf = CONFIG_DESCRIPTOR_STORAGE.take();
    let mut topology = TOPOLOGY_STORAGE.take();
    let mut active_slots = ACTIVE_SLOTS_STORAGE.take();
    let reader_receiver = USB_READER_FAILURES.receiver();
    let mirror_capture = MIRROR_CAPTURE_STORAGE.take();
    let Some(mut device_link) = DEVICE_LINK_SESSION.receiver() else {
        log::error!("firmware: USB could not subscribe to the Device link");
        esp_hal::system::software_reset();
    };
    let root_event_receiver = USB_ROOT_EVENT_QUEUE.receiver();
    while root_event_receiver.try_receive().is_ok() {}
    let root_task = match usb_root_event_task(bus_controller, USB_ROOT_EVENT_QUEUE.sender()) {
        Ok(task) => task,
        Err(_) => {
            log::error!("firmware: USB root event task capacity exceeded");
            esp_hal::system::software_reset();
        }
    };
    spawner.spawn(root_task);

    loop {
        let speed = loop {
            match root_event_receiver.receive().await {
                UsbRootTaskEvent::Connected(speed) => break speed,
                UsbRootTaskEvent::Disconnected => {}
            }
        };
        log::info!("firmware: usb connected speed={:?}", speed);

        let (enum_info, config_len) = match with_timeout(
            Duration::from_millis(USB_ROOT_ENUMERATION_TIMEOUT_MS),
            bus_handle.enumerate(BusRoute::Direct(speed), &mut config_buf[..]),
        )
        .await
        {
            Ok(Ok(result)) => {
                log::info!(
                    "firmware: usb enumerated addr={} config_len={} vid={:04x} pid={:04x}",
                    result.0.device_address,
                    result.1,
                    result.0.device_desc.vendor_id,
                    result.0.device_desc.product_id
                );
                result
            }
            error => {
                log::warn!("firmware: usb enumerate failed: {:?}", error);
                sender
                    .send(ControlMessage::DiagnosticsEvent(
                        RuntimeDiagnosticsEvent::UsbError,
                    ))
                    .await;
                continue;
            }
        };

        let device_id =
            match topology.connect_device(enum_info.device_address, UsbDeviceRoute::Direct) {
                Ok(device_id) => device_id,
                Err(error) => {
                    log::warn!("firmware: usb topology device register failed: {:?}", error);
                    bus_handle.free_address(enum_info.device_address);
                    continue;
                }
            };
        let config_desc = &config_buf[..config_len];
        if config_descriptor_has_interface_class(config_desc, 0x09) {
            let mut hub = match Hub::<_, MAX_HUB_PORTS>::register(
                &bus_handle,
                enum_info,
                config_desc,
            )
            .await
            {
                Ok(hub) => hub,
                Err(error) => {
                    log::warn!("firmware: root hub registration failed: {:?}", error);
                    let _ = topology.remove_device(device_id);
                    bus_handle.free_address(enum_info.device_address);
                    continue;
                }
            };
            log::info!("firmware: root hub registered ports_max={}", MAX_HUB_PORTS);
            'hub_session: loop {
                let event = {
                    // Keep the interrupt transfer pending while handling USB
                    // commands. Dropping it at session end releases the pipe.
                    let mut hub_event = pin!(hub.wait_for_event());
                    loop {
                        match select4(
                            root_event_receiver.receive(),
                            hub_event.as_mut(),
                            reader_receiver.receive(),
                            select(receiver.receive(), device_link.changed_and(Option::is_some)),
                        )
                        .await
                        {
                            Either4::First(root_event) => {
                                log::info!("firmware: USB root session ended: {:?}", root_event);
                                break 'hub_session;
                            }
                            Either4::Second(event) => break Either::First(event),
                            Either4::Third(event) => {
                                if let Some(failed_device_id) = handle_usb_reader_failure(
                                    &sender,
                                    &mut topology,
                                    &mut active_slots,
                                    event,
                                )
                                .await
                                {
                                    break Either::Second(failed_device_id);
                                }
                            }
                            Either4::Fourth(Either::First(command)) => {
                                handle_usb_command(
                                    &sender,
                                    &bus_handle,
                                    &port_control,
                                    &mut active_slots,
                                    command,
                                )
                                .await;
                            }
                            Either4::Fourth(Either::Second(session)) => {
                                refresh_mirror_profiles(
                                    &sender,
                                    &bus_handle,
                                    &topology,
                                    &mut active_slots,
                                    config_buf,
                                    mirror_capture,
                                    device_commands,
                                    session,
                                )
                                .await;
                            }
                        }
                    }
                };
                let event = match event {
                    Either::First(event) => event,
                    Either::Second(failed_device_id) => {
                        if let Some(UsbDeviceRoute::Downstream { port, .. }) = topology
                            .devices()
                            .find(|device| device.device_id == failed_device_id)
                            .map(|device| device.route)
                        {
                            if let Err(error) = hub.isolate_port(port).await {
                                log::warn!(
                                    "firmware: could not isolate failed hub child: {:?}",
                                    error
                                );
                                port_control.request_recovery();
                                break;
                            }
                        }
                        let _ = remove_device_and_notify(
                            &sender,
                            &bus_handle,
                            &mut topology,
                            &mut active_slots,
                            failed_device_id,
                        )
                        .await;
                        continue;
                    }
                };
                match event {
                    Ok(HubEvent::DeviceDetected { port }) => {
                        log::info!("firmware: hub device detected port={}", port + 1);
                        // A disconnect and reconnect can share one connection-change bit.
                        remove_hub_child(
                            &sender,
                            &bus_handle,
                            &mut topology,
                            &mut active_slots,
                            device_id,
                            port,
                        )
                        .await;
                        quiesce_ble_for_usb_enumeration(ble_quiesce_request, ble_quiesce_ready)
                            .await;
                        let result = hub.enumerate_port_with_retries(config_buf, port).await;
                        resume_ble_after_usb_enumeration(ble_quiesce_done).await;
                        if let Ok(root_event) = root_event_receiver.try_receive() {
                            if let Ok((child_info, _)) = result {
                                bus_handle.free_address(child_info.device_address);
                            }
                            log::info!("firmware: USB root session ended: {:?}", root_event);
                            break;
                        }
                        match result {
                            Ok((child_info, config_len)) => {
                                log::info!(
                                    "firmware: hub child enumerated port={} speed={:?} vid={:04x} pid={:04x}",
                                    port + 1,
                                    child_info.speed(),
                                    child_info.device_desc.vendor_id,
                                    child_info.device_desc.product_id,
                                );
                                if let Err(attachment) = handle_hub_device_enumerated(
                                    &sender,
                                    &bus_handle,
                                    &mut topology,
                                    &mut active_slots,
                                    device_id,
                                    port,
                                    child_info,
                                    &config_buf[..config_len],
                                    mirror_capture,
                                    device_commands,
                                )
                                .await
                                {
                                    let isolated = hub.isolate_port(port).await;
                                    if let Err(error) = &isolated {
                                        log::warn!(
                                            "firmware: could not isolate unattached hub child: {:?}",
                                            error
                                        );
                                        port_control.request_recovery();
                                    }
                                    match attachment {
                                        HubAttachmentError::Unregistered => {
                                            bus_handle.free_address(child_info.device_address);
                                        }
                                        HubAttachmentError::Registered(child_id) => {
                                            let _ = remove_device_and_notify(
                                                &sender,
                                                &bus_handle,
                                                &mut topology,
                                                &mut active_slots,
                                                child_id,
                                            )
                                            .await;
                                        }
                                    }
                                    if isolated.is_err() {
                                        break;
                                    }
                                }
                            }
                            Err(HubChildError::Enumeration(error)) => {
                                log::warn!(
                                    "firmware: hub child enumerate failed port={} err={:?}",
                                    port + 1,
                                    error
                                );
                            }
                            Err(HubChildError::Isolation(error)) => {
                                log::warn!(
                                    "firmware: hub child isolation failed port={} err={:?}",
                                    port + 1,
                                    error
                                );
                                port_control.request_recovery();
                                break;
                            }
                        }
                    }
                    Ok(HubEvent::DeviceRemoved { port }) => {
                        log::info!("firmware: hub device removed port={}", port + 1);
                        remove_hub_child(
                            &sender,
                            &bus_handle,
                            &mut topology,
                            &mut active_slots,
                            device_id,
                            port,
                        )
                        .await;
                    }
                    Err(HubPollError::Disconnected) => break,
                    Err(HubPollError::Recover(error)) => {
                        log::warn!(
                            "firmware: hub status polling failed; recovering USB session: {:?}",
                            error
                        );
                        port_control.request_recovery();
                        sender
                            .send(ControlMessage::DiagnosticsEvent(
                                RuntimeDiagnosticsEvent::UsbError,
                            ))
                            .await;
                        break;
                    }
                    Err(HubPollError::Retry(error)) => {
                        log::warn!("firmware: retrying hub status polling after {:?}", error);
                        Timer::after_millis(20).await;
                    }
                }
            }
            drop(hub);
            let _ = remove_device_and_notify(
                &sender,
                &bus_handle,
                &mut topology,
                &mut active_slots,
                device_id,
            )
            .await;
            continue;
        }

        if attach_hid_interfaces_for_device(
            &sender,
            &bus_handle,
            &mut topology,
            &mut active_slots,
            device_id,
            &enum_info,
            config_desc,
            &[0],
            MirrorCandidateId(0),
            mirror_capture,
            device_commands,
        )
        .await
        .is_err()
        {
            let _ = remove_device_and_notify(
                &sender,
                &bus_handle,
                &mut topology,
                &mut active_slots,
                device_id,
            )
            .await;
            continue;
        }

        loop {
            match select3(
                root_event_receiver.receive(),
                reader_receiver.receive(),
                select(receiver.receive(), device_link.changed_and(Option::is_some)),
            )
            .await
            {
                Either3::Second(event) => {
                    if let Some(failed_device_id) =
                        handle_usb_reader_failure(&sender, &mut topology, &mut active_slots, event)
                            .await
                    {
                        let _ = remove_device_and_notify(
                            &sender,
                            &bus_handle,
                            &mut topology,
                            &mut active_slots,
                            failed_device_id,
                        )
                        .await;
                        break;
                    }
                }
                Either3::Third(Either::First(command)) => {
                    handle_usb_command(
                        &sender,
                        &bus_handle,
                        &port_control,
                        &mut active_slots,
                        command,
                    )
                    .await;
                }
                Either3::First(root_event) => {
                    log::info!("firmware: USB root session ended: {:?}", root_event);
                    let _ = remove_device_and_notify(
                        &sender,
                        &bus_handle,
                        &mut topology,
                        &mut active_slots,
                        device_id,
                    )
                    .await;
                    break;
                }
                Either3::Third(Either::Second(session)) => {
                    refresh_mirror_profiles(
                        &sender,
                        &bus_handle,
                        &topology,
                        &mut active_slots,
                        config_buf,
                        mirror_capture,
                        device_commands,
                        session,
                    )
                    .await;
                }
            }
        }
    }
}

fn new_otg_host(usb: Usb<'static>) -> OtgHost<'static> {
    <Usb<'static> as UsbPeripheral>::enable();

    let regs = unsafe {
        embassy_usb_synopsys_otg::otg_v1::Otg::from_ptr(
            <Usb<'static> as UsbPeripheral>::REGISTERS.cast_mut(),
        )
    };

    let instance = OtgHostInstance {
        regs,
        state: HOST_STATE.as_host_state(),
        fifo_depth_words: <Usb<'static> as UsbPeripheral>::FIFO_DEPTH_WORDS as u16,
        phy_type: PhyType::InternalFullSpeed,
    };

    core::mem::forget(usb);
    OtgHost::new(instance)
}
