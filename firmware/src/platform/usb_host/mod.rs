mod command;
mod enumeration;
mod mirror_profile;
mod reader;

use crate::platform::mirror_uart::{DEVICE_LINK_SESSION, DeviceCommandSender};
use command::handle_usb_command;
use core::marker::PhantomData;
use embassy_executor::Spawner;
use embassy_futures::select::{Either, Either3, Either4, select, select3, select4};
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::channel::{Receiver, Sender};
use embassy_usb_host::class::hub::HubHandler;
use embassy_usb_host::{BusRoute, BusState};
use embassy_usb_synopsys_otg::PhyType;
use embassy_usb_synopsys_otg::host::{
    HostStateStorage, OtgHost, OtgHostAllocator, OtgHostInstance,
};
use enumeration::{
    USB_HUB_EVENT_QUEUE, USB_ROOT_EVENT_QUEUE, UsbHubTaskEvent, UsbRootTaskEvent,
    attach_hid_interfaces_for_device, handle_hub_device_enumerated, handle_hub_device_removed,
    handle_usb_reader_failure, remove_device_and_notify, usb_hub_task, usb_root_event_task,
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
use mirror_profile::{MIRROR_CAPTURE_STORAGE, refresh_mirror_profiles};
use reader::{USB_READER_FAILURES, usb_interrupt_handler};
use static_cell::ConstStaticCell;

pub(crate) use reader::ReaderGeneration;

const HOST_CHANNELS: usize = 8;
const CONFIG_DESCRIPTOR_BUF_LEN: usize = 512;
const REPORT_DESCRIPTOR_BUF_LEN: usize = hidshift::USB_HID_REPORT_DESCRIPTOR_MAX_LEN;
const REPORT_BUF_LEN: usize = hidshift::USB_HID_REPORT_MAX_LEN;
const MAX_REPORT_FIELDS: usize = 48;
const MAX_REPORT_EVENTS: usize = 32;
// ESP32-S3 exposes eight host channels. HubHandler permanently owns its
// interrupt and control pipes, so at most five HID readers are kept active and
// the final channel remains available for LED, control, and optional OUT work.
const MAX_ACTIVE_USB_INTERFACES: usize = 5;
const MAX_HUB_PORTS: usize = 4;
const HUB_CHILD_ENUMERATION_TIMEOUT_MS: u64 = 5_000;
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

        // All slots should have been detached on the previous disconnect, but
        // clear them defensively before accepting a new USB session.
        for (index, slot) in active_slots.iter_mut().enumerate() {
            if slot.is_some() {
                ReaderGeneration::detach(index);
            }
            *slot = None;
        }

        let (enum_info, config_len) = match bus_handle
            .enumerate(BusRoute::Direct(speed), &mut config_buf[..])
            .await
        {
            Ok(result) => {
                log::info!(
                    "firmware: usb enumerated addr={} config_len={} vid={:04x} pid={:04x}",
                    result.0.device_address,
                    result.1,
                    result.0.device_desc.vendor_id,
                    result.0.device_desc.product_id
                );
                result
            }
            Err(error) => {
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
            let Ok(hub) =
                HubHandler::<_, MAX_HUB_PORTS>::try_register(&bus_handle, &enum_info).await
            else {
                log::warn!("firmware: root hub registration failed");
                let _ = topology.remove_device(device_id);
                bus_handle.free_address(enum_info.device_address);
                continue;
            };
            log::info!("firmware: root hub registered ports_max={}", MAX_HUB_PORTS);
            let mut hub_port_devices = [None; MAX_HUB_PORTS];
            let hub_event_receiver = USB_HUB_EVENT_QUEUE.receiver();
            while hub_event_receiver.try_receive().is_ok() {}
            let hub_task = match usb_hub_task(
                hub,
                USB_HUB_EVENT_QUEUE.sender(),
                ble_quiesce_request,
                ble_quiesce_ready,
                ble_quiesce_done,
            ) {
                Ok(task) => task,
                Err(_) => {
                    log::warn!("firmware: usb hub task capacity exceeded");
                    let _ = topology.remove_device(device_id);
                    bus_handle.free_address(enum_info.device_address);
                    continue;
                }
            };
            spawner.spawn(hub_task);
            loop {
                match select4(
                    hub_event_receiver.receive(),
                    reader_receiver.receive(),
                    receiver.receive(),
                    select(
                        root_event_receiver.receive(),
                        device_link.changed_and(Option::is_some),
                    ),
                )
                .await
                {
                    Either4::First(UsbHubTaskEvent::DeviceEnumerated {
                        port,
                        enum_info: child_info,
                        config_len: child_config_len,
                        config: child_config,
                    }) => {
                        handle_hub_device_enumerated(
                            &sender,
                            &bus_handle,
                            &mut topology,
                            &mut active_slots,
                            &mut hub_port_devices,
                            device_id,
                            port,
                            child_info,
                            &child_config[..child_config_len],
                            mirror_capture,
                            device_commands,
                        )
                        .await;
                    }
                    Either4::First(UsbHubTaskEvent::DeviceRemoved { port }) => {
                        handle_hub_device_removed(
                            &sender,
                            &bus_handle,
                            &mut topology,
                            &mut active_slots,
                            &mut hub_port_devices,
                            port,
                        )
                        .await;
                    }
                    Either4::First(UsbHubTaskEvent::Failed) => {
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
                    Either4::Second(event) => {
                        if let Some(failed_device_id) = handle_usb_reader_failure(
                            &sender,
                            &mut topology,
                            &mut active_slots,
                            event,
                        )
                        .await
                        {
                            for child_device_id in hub_port_devices.iter_mut() {
                                if *child_device_id == Some(failed_device_id) {
                                    *child_device_id = None;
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
                        }
                    }
                    Either4::Third(command) => {
                        handle_usb_command(
                            &sender,
                            &bus_handle,
                            &port_control,
                            &mut active_slots,
                            command,
                        )
                        .await;
                    }
                    Either4::Fourth(Either::First(root_event)) => {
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
                reader_receiver.receive(),
                receiver.receive(),
                select(
                    root_event_receiver.receive(),
                    device_link.changed_and(Option::is_some),
                ),
            )
            .await
            {
                Either3::First(event) => {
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
                Either3::Second(command) => {
                    handle_usb_command(
                        &sender,
                        &bus_handle,
                        &port_control,
                        &mut active_slots,
                        command,
                    )
                    .await;
                }
                Either3::Third(Either::First(root_event)) => {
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
