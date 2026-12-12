use embassy_futures::select::{Either, select};
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::channel::{Channel, Sender, TrySendError};
use embassy_sync::signal::Signal;
use hidshift::ble::notify_queue::BleInputNotification;
use hidshift::reports::BleHidReport;
use hidshift::runtime::owner::DefaultRuntimeOwner;
use hidshift::runtime::{
    BleCommandLane, BleTaskCommand, DefaultRuntimeCommandQueues, DeviceTaskCommand,
    ManagementTaskResponse, RUNTIME_BLE_CONTROL_COMMAND_QUEUE_CAPACITY,
    RUNTIME_DEVICE_COMMAND_QUEUE_CAPACITY, RUNTIME_STATUS_COMMAND_QUEUE_CAPACITY,
    RUNTIME_USB_COMMAND_QUEUE_CAPACITY, RuntimeTransportMetrics, StatusSnapshot,
    UsbHostTaskCommand,
};
use static_cell::{ConstStaticCell, StaticCell};

use crate::notification_queue;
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
                hidshift::management::ManagementDestination::DebugSerial => {
                    wired_management::print_response(management.response);
                }
                hidshift::management::ManagementDestination::WiredHid => {
                    // Device commands carry the reply in presentation order.
                    log::warn!("firmware: wired HID response reached status lane");
                }
                hidshift::management::ManagementDestination::Ble(host_id) => {
                    ble_sender
                        .send(BleTaskCommand::ManagementResponse {
                            host_id,
                            response: management.response,
                        })
                        .await;
                }
            },
            Either::Second(snapshot) => {
                let event = hidshift::management::ManagementEvent::StatusChanged {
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
    pending_usb: &'static mut [Option<UsbHostTaskCommand>; RUNTIME_USB_COMMAND_QUEUE_CAPACITY],
    status_updates_dropped: u32,
}

impl ChannelTaskSink {
    pub(crate) fn metrics(&self, ingress_depth: usize) -> RuntimeTransportMetrics {
        let (ble_notify_depth, mouse) = notification_queue::metrics();
        RuntimeTransportMetrics {
            runtime_input_depth: ingress_depth,
            ble_control_depth: self.ble_control.len(),
            ble_notify_depth,
            usb_depth: self.usb.len(),
            storage_depth: usize::from(storage_task::storage_pending()),
            status_depth: REPLIES.len() + usize::from(STATUS.signaled()),
            mouse,
            status_updates_dropped: self.status_updates_dropped,
        }
    }

    #[inline(never)]
    pub(crate) async fn dispatch(&mut self, owner: &DefaultRuntimeOwner, trace: InputTrace) {
        let queues = owner.queues();
        for command in queues.ble.iter().copied() {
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
            self.dispatch_control(owner, queues).await;
        }
    }

    #[inline(never)]
    async fn send_device_control(&self, session: u32, command: &DeviceTaskCommand) -> bool {
        send_in_device_session(&self.device, session, *command).await
    }

    #[inline(never)]
    async fn dispatch_control(
        &mut self,
        owner: &DefaultRuntimeOwner,
        queues: &DefaultRuntimeCommandQueues,
    ) {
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
                notification_queue::invalidate(host_id);
                telemetry::ble_queued();
                self.ble_control.send(command).await;
                return Ok(());
            }
            let notification = BleInputNotification {
                host_id,
                report,
                reason,
            };
            return if matches!(report, BleHidReport::Mouse(_))
                || command.class() == hidshift::runtime::CommandClass::Critical
            {
                notification_queue::send(notification).await;
                Ok(())
            } else if notification_queue::try_send(notification) {
                Ok(())
            } else {
                Err(ChannelTaskSendError::BleQueueFull)
            };
        }
        if command.class() == hidshift::runtime::CommandClass::Critical {
            self.ble_control.send(command).await;
        } else {
            let _ = self.ble_control.try_send(command);
        }
        Ok(())
    }

    async fn send_usb_with_policy(
        &mut self,
        command: UsbHostTaskCommand,
    ) -> Result<(), ChannelTaskSendError> {
        if command.class() == hidshift::runtime::CommandClass::Critical {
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

    pub(crate) fn flush_usb_commands(&mut self) {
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
