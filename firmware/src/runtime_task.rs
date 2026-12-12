use core::sync::atomic::Ordering;

use embassy_futures::select::{Either, select};
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::channel::{Channel, Sender};
use hidshift::runtime::message::{ControlMessage, RealtimeInput, RuntimeBleHostEvent};
use hidshift::runtime::owner::DefaultRuntimeOwner;

use crate::platform::usb_host::ReaderGeneration;
use crate::runtime_sink::ChannelTaskSink;
use crate::telemetry::{self, InputTrace};

const CONTROL_CAPACITY: usize = 16;
const REALTIME_CAPACITY: usize = hidshift::runtime::RUNTIME_INPUT_QUEUE_CAPACITY;

pub(crate) type ControlSender =
    Sender<'static, CriticalSectionRawMutex, ControlMessage, CONTROL_CAPACITY>;
pub(crate) static CONTROL: Channel<CriticalSectionRawMutex, ControlMessage, CONTROL_CAPACITY> =
    Channel::new();
pub(crate) static REALTIME: Channel<CriticalSectionRawMutex, Input, REALTIME_CAPACITY> =
    Channel::new();

#[derive(Clone, Copy)]
pub(crate) struct Input {
    pub(crate) report: RealtimeInput,
    pub(crate) reader: Option<ReaderGeneration>,
    pub(crate) trace: InputTrace,
}

impl Input {
    pub(crate) fn usb(report: RealtimeInput, reader: ReaderGeneration) -> Self {
        Self {
            report,
            reader: Some(reader),
            trace: InputTrace::empty(),
        }
    }
}

// One owner serializes every DataPlane commit and the resulting output
// with route changes and releases. Nothing borrows the owner from an ISR.
static OWNER: static_cell::ConstStaticCell<DefaultRuntimeOwner> =
    static_cell::ConstStaticCell::new(DefaultRuntimeOwner::new(0));

#[embassy_executor::task]
pub(crate) async fn run(sink: &'static mut ChannelTaskSink) {
    let owner = OWNER.take();
    owner.set_device_id(
        esp_hal::efuse::base_mac_address()
            .as_bytes()
            .try_into()
            .unwrap_or_default(),
    );
    log::info!("firmware: runtime owner task boot");

    loop {
        match select(CONTROL.ready_to_receive(), REALTIME.ready_to_receive()).await {
            Either::First(()) => {
                if apply_next_control(owner, sink) {
                    sink.dispatch(owner, InputTrace::empty()).await;
                }
            }
            Either::Second(()) => {
                if let Ok(input) = REALTIME.try_receive() {
                    process_realtime(owner, sink, input).await;
                }
            }
        }
        crate::RUNTIME_HEARTBEAT.fetch_add(1, Ordering::Relaxed);
        // A busy input lane can remain ready indefinitely. Give USB topology
        // and other thread-mode tasks a chance to publish their control work.
        embassy_futures::yield_now().await;
    }
}

#[inline(never)]
fn apply_next_control(owner: &mut DefaultRuntimeOwner, sink: &mut ChannelTaskSink) -> bool {
    let Ok(message) = CONTROL.try_receive() else {
        return false;
    };
    match &message {
        ControlMessage::Tick { .. } => crate::RUNTIME_TICK_PENDING.mark_processed(),
        ControlMessage::BleHostEvent {
            host_id,
            event: RuntimeBleHostEvent::Disconnected { .. },
        } => {
            crate::notification_queue::invalidate(*host_id);
        }
        _ => {}
    }
    sink.flush_usb_commands();
    owner.observe_transport_metrics(sink.metrics(CONTROL.len() + REALTIME.len()));
    log::trace!("firmware: runtime control {:?}", message);
    if let Err(error) = owner.process_input(message.as_runtime_input()) {
        log::error!("firmware: runtime owner error {:?}", error);
        return false;
    }
    true
}

#[inline(never)]
async fn process_realtime(
    owner: &mut DefaultRuntimeOwner,
    sink: &mut ChannelTaskSink,
    input: Input,
) {
    if input.reader.is_some_and(|reader| !reader.is_current()) {
        return;
    }
    let started = telemetry::runtime_received();
    if let Err(error) = owner.process_realtime(input.report) {
        log::error!("firmware: realtime input error {:?}", error);
        return;
    }
    let mut trace = input.trace;
    telemetry::runtime_dispatched(started, &mut trace);
    sink.dispatch(owner, trace).await;
}
