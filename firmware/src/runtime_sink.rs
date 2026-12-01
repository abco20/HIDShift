use embassy_futures::select::{Either, select};
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::channel::{Channel, Sender, TrySendError};
use embassy_sync::signal::Signal;
use hidshift::DefaultRuntimeOwner;
use hidshift::RUNTIME_HOSTS_MAX;
use hidshift::mouse_accumulator::MouseReportAccumulator;
use hidshift::reports::BleHidReport;
use hidshift::runtime::{
    BleCommandLane, BleTaskCommand, DeviceTaskCommand, ManagementTaskResponse,
    RUNTIME_BLE_CONTROL_COMMAND_QUEUE_CAPACITY, RUNTIME_DEVICE_COMMAND_QUEUE_CAPACITY,
    RUNTIME_STATUS_COMMAND_QUEUE_CAPACITY, RUNTIME_USB_COMMAND_QUEUE_CAPACITY,
    RuntimeTransportMetrics, StatusSnapshot, UsbHostTaskCommand,
};
use static_cell::{ConstStaticCell, StaticCell};

use crate::notification_queue::{self, Notification};
use crate::platform::mirror_uart::{
    WiredInput, WiredInputSender, device_link_session, send_in_device_session,
};
use crate::platform::storage_task;
use crate::telemetry::{self, InputTrace};
use crate::wired_management;

static STATUS: Signal<CriticalSectionRawMutex, StatusSnapshot> = Signal::new();
static REPLIES: Channel<
    CriticalSectionRawMutex,
    ManagementTaskResponse,
    RUNTIME_STATUS_COMMAND_QUEUE_CAPACITY,
> = Channel::new();
static SINK: StaticCell<ChannelTaskSink> = StaticCell::new();
static PENDING_USB_COMMANDS: ConstStaticCell<
    [Option<UsbHostTaskCommand>; RUNTIME_USB_COMMAND_QUEUE_CAPACITY],
> = ConstStaticCell::new([None; RUNTIME_USB_COMMAND_QUEUE_CAPACITY]);

pub(crate) fn init() -> &'static mut ChannelTaskSink {
    SINK.init_with(|| ChannelTaskSink {
        ble_control: crate::BLE_CONTROL_COMMAND_CHANNEL.sender(),
        usb: crate::USB_COMMAND_CHANNEL.sender(),
        device: crate::DEVICE_COMMAND_CHANNEL.sender(),
        wired_input: crate::WIRED_INPUT_CHANNEL.sender(),
        mouse: MouseReportAccumulator::new(),
        pending_usb: PENDING_USB_COMMANDS.take(),
        status_updates_dropped: 0,
    })
}

#[inline(never)]
fn publish_storage_snapshot(owner: &DefaultRuntimeOwner) {
    match owner.pending_storage_snapshot() {
        Ok(Some((state, priority))) => {
            storage_task::publish_storage_snapshot(state, priority);
        }
        Ok(None) => {}
        Err(error) => log::error!("firmware: storage snapshot failed {:?}", error),
    }
}

#[embassy_executor::task]
pub(crate) async fn status_command_task(
    ble_sender: Sender<
        'static,
        CriticalSectionRawMutex,
        BleTaskCommand,
        RUNTIME_BLE_CONTROL_COMMAND_QUEUE_CAPACITY,
    >,
    device_sender: Sender<
        'static,
        CriticalSectionRawMutex,
        DeviceTaskCommand,
        RUNTIME_DEVICE_COMMAND_QUEUE_CAPACITY,
    >,
) {
    log::info!("firmware: status command task boot");
    loop {
        match select(REPLIES.receive(), STATUS.wait()).await {
            Either::First(management) => match management.destination {
                hidshift::ManagementDestination::DebugSerial => {
                    wired_management::print_response(management.response);
                }
                hidshift::ManagementDestination::WiredHid => {
                    // Device commands carry the reply in presentation order.
                    log::warn!("firmware: wired HID response reached status lane");
                }
                hidshift::ManagementDestination::Ble(host_id) => {
                    ble_sender
                        .send(BleTaskCommand::ManagementResponse {
                            host_id,
                            response: management.response,
                        })
                        .await;
                }
            },
            Either::Second(snapshot) => {
                let event = hidshift::ManagementEvent::StatusChanged {
                    sequence: snapshot.sequence as u16,
                };
                wired_management::print_event(event);
                if device_link_session().is_some() {
                    let _ = device_sender.try_send(DeviceTaskCommand::ManagementEvent(event));
                }
                snapshot.for_each_connected_host(|host_id| {
                    let _ = ble_sender.try_send(BleTaskCommand::ManagementEvent { host_id, event });
                });
                log::debug!("firmware: status snapshot {:?}", snapshot);
            }
        }
    }
}

pub(crate) struct ChannelTaskSink {
    ble_control: Sender<
        'static,
        CriticalSectionRawMutex,
        BleTaskCommand,
        RUNTIME_BLE_CONTROL_COMMAND_QUEUE_CAPACITY,
    >,
    usb: Sender<
        'static,
        CriticalSectionRawMutex,
        UsbHostTaskCommand,
        RUNTIME_USB_COMMAND_QUEUE_CAPACITY,
    >,
    wired_input: WiredInputSender,
    device: Sender<
        'static,
        CriticalSectionRawMutex,
        DeviceTaskCommand,
        RUNTIME_DEVICE_COMMAND_QUEUE_CAPACITY,
    >,
    mouse: MouseReportAccumulator<RUNTIME_HOSTS_MAX>,
    pending_usb: &'static mut [Option<UsbHostTaskCommand>; RUNTIME_USB_COMMAND_QUEUE_CAPACITY],
    status_updates_dropped: u32,
}

impl ChannelTaskSink {
    pub(crate) fn metrics(&self, ingress_depth: usize) -> RuntimeTransportMetrics {
        RuntimeTransportMetrics {
            runtime_input_depth: ingress_depth,
            ble_control_depth: self.ble_control.len(),
            ble_notify_depth: notification_queue::len(),
            usb_depth: self.usb.len(),
            storage_depth: usize::from(storage_task::storage_pending()),
            status_depth: REPLIES.len() + usize::from(STATUS.signaled()),
            mouse: self.mouse.stats(),
            status_updates_dropped: self.status_updates_dropped,
        }
    }

    pub(crate) fn discard_ble_input(&mut self, host_id: hidshift::HostId) {
        notification_queue::invalidate(host_id);
        self.mouse.discard(host_id);
    }

    pub(crate) fn discard_transient_input(&mut self) {
        self.mouse.discard_all();
    }

    #[inline(never)]
    pub(crate) async fn dispatch(&mut self, owner: &DefaultRuntimeOwner, trace: InputTrace) {
        let queues = owner.default_queues();
        self.flush_mouse_accumulator();
        for command in queues.ble.iter().copied() {
            telemetry::ble_queued(command);
            if let Err(error) = self.send_ble_with_policy(command).await {
                log::debug!("firmware: BLE queue {:?}", error);
            }
        }
        if !queues.device.is_empty()
            && let Some(session) = device_link_session()
        {
            for command in &queues.device {
                let delivered = match WiredInput::from_command(command, session, trace) {
                    Some(mut input) => {
                        input.trace.queued(self.wired_input.len());
                        match self.wired_input.try_send(input) {
                            Ok(()) => true,
                            Err(TrySendError::Full(input)) => {
                                send_in_device_session(&self.wired_input, session, input).await
                            }
                        }
                    }
                    None => self.send_device_control(session, command).await,
                };
                if !delivered {
                    break;
                }
            }
        }
        if !queues.usb_host.is_empty()
            || !queues.storage.is_empty()
            || !queues.status.is_empty()
            || !queues.effects.is_empty()
        {
            self.dispatch_control(owner).await;
        }
    }

    #[inline(never)]
    async fn send_device_control(&self, session: u32, command: &DeviceTaskCommand) -> bool {
        send_in_device_session(&self.device, session, *command).await
    }

    #[inline(never)]
    async fn dispatch_control(&mut self, owner: &DefaultRuntimeOwner) {
        let queues = owner.default_queues();
        for command in queues.usb_host.iter().copied() {
            if let Err(error) = self.send_usb_with_policy(command).await {
                log::debug!("firmware: USB queue {:?}", error);
            }
        }
        if !queues.storage.is_empty() {
            publish_storage_snapshot(owner);
        }
        for command in &queues.status {
            if let Some(management) = command.management {
                REPLIES.send(management).await;
            } else {
                critical_section::with(|_| {
                    if STATUS.signaled() {
                        self.status_updates_dropped = self.status_updates_dropped.saturating_add(1);
                    }
                    STATUS.signal(command.snapshot);
                });
            }
        }
        for effect in &queues.effects {
            apply_runtime_effect(*effect);
        }
    }

    pub(crate) fn flush_pending(&mut self) {
        self.flush_mouse_accumulator();
        self.flush_usb_commands();
    }

    async fn send_ble_with_policy(
        &mut self,
        command: BleTaskCommand,
    ) -> Result<(), ChannelTaskSendError> {
        if let BleTaskCommand::Notify {
            host_id,
            report,
            reason,
        } = command
        {
            if command.lane() == BleCommandLane::Control {
                self.discard_ble_input(host_id);
                self.ble_control.send(command).await;
                return Ok(());
            }
            let notification = Notification::new(host_id, report, reason);
            if let BleHidReport::Mouse(report) = report {
                if reason == hidshift::NotifyReason::Input && self.mouse.push(host_id, report) {
                    self.flush_mouse_accumulator();
                    return Ok(());
                }
                // Preserve button edges behind movement queued with the
                // previous button state, including movement already in FIFO.
                self.flush_mouse_accumulator_ordered(host_id).await;
                let _ = self.mouse.set_buttons(host_id, report.buttons());
                notification_queue::send(notification).await;
                return Ok(());
            }
            return if command.class() == hidshift::CommandClass::Critical {
                notification_queue::send(notification).await;
                Ok(())
            } else if notification_queue::try_send(notification) {
                Ok(())
            } else {
                Err(ChannelTaskSendError::BleQueueFull)
            };
        }
        if command.class() == hidshift::CommandClass::Critical {
            self.ble_control.send(command).await;
        } else {
            let _ = self.ble_control.try_send(command);
        }
        Ok(())
    }

    async fn flush_mouse_accumulator_ordered(&mut self, host_id: hidshift::HostId) {
        while let Some(report) = self.mouse.take_next(host_id) {
            notification_queue::send(Notification::new(
                host_id,
                BleHidReport::Mouse(report),
                hidshift::NotifyReason::Input,
            ))
            .await;
        }
    }

    fn flush_mouse_accumulator(&mut self) {
        for host in 1..=RUNTIME_HOSTS_MAX as u8 {
            if notification_queue::free_capacity() == 0 {
                break;
            }
            let host_id = hidshift::HostId(host);
            let Some(report) = self.mouse.take_next(host_id) else {
                continue;
            };
            if !notification_queue::try_send(Notification::new(
                host_id,
                BleHidReport::Mouse(report),
                hidshift::NotifyReason::Input,
            )) {
                let _ = self.mouse.push(host_id, report);
                break;
            }
        }
    }

    async fn send_usb_with_policy(
        &mut self,
        command: UsbHostTaskCommand,
    ) -> Result<(), ChannelTaskSendError> {
        if command.class() == hidshift::CommandClass::Critical {
            self.usb.send(command).await;
            return Ok(());
        }
        let Some(target) = command.led_target() else {
            return Err(ChannelTaskSendError::UsbQueueFull);
        };
        let slot = self
            .pending_usb
            .iter()
            .position(|pending| pending.is_some_and(|pending| pending.led_target() == Some(target)))
            .or_else(|| self.pending_usb.iter().position(Option::is_none))
            .ok_or(ChannelTaskSendError::UsbQueueFull)?;
        self.pending_usb[slot] = Some(command);
        self.flush_usb_commands();
        Ok(())
    }

    fn flush_usb_commands(&mut self) {
        for pending in self.pending_usb.iter_mut() {
            if self.usb.free_capacity() == 0 {
                break;
            }
            let Some(command) = pending.take() else {
                continue;
            };
            if self.usb.try_send(command).is_err() {
                *pending = Some(command);
                break;
            }
        }
    }
}

fn apply_runtime_effect(effect: hidshift::runtime::RuntimeEffect) {
    match effect {
        hidshift::runtime::RuntimeEffect::SetLogLevel(level) => {
            log::set_max_level(match level {
                0 => log::LevelFilter::Error,
                1 => log::LevelFilter::Warn,
                _ => log::LevelFilter::Info,
            });
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ChannelTaskSendError {
    BleQueueFull,
    UsbQueueFull,
}
