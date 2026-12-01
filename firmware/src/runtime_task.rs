use core::sync::atomic::Ordering;

use embassy_futures::select::{Either3, select3};
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::channel::{Channel, Receiver, Sender};
use hidshift::DefaultRuntimeOwner;
use hidshift::runtime::RUNTIME_HOSTS_MAX;
use hidshift::runtime::message::{ControlMessage, RealtimeInput, RuntimeBleHostEvent};

use crate::platform::{ble_hid::BleRuntimeSnapshot, usb_host::ReaderGeneration};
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
pub(crate) async fn run(
    barrier_request: Receiver<'static, CriticalSectionRawMutex, usize, 1>,
    barrier_done: Sender<'static, CriticalSectionRawMutex, BleRuntimeSnapshot, 1>,
    barrier_resume: Receiver<'static, CriticalSectionRawMutex, (), 1>,
    sink: &'static mut ChannelTaskSink,
) {
    let owner = OWNER.take();
    log::info!("firmware: runtime owner task boot");

    loop {
        let resumed = match select3(
            CONTROL.ready_to_receive(),
            barrier_request.receive(),
            REALTIME.ready_to_receive(),
        )
        .await
        {
            Either3::First(()) => {
                if apply_next_control(owner, sink) {
                    sink.dispatch(owner, InputTrace::empty()).await;
                }
                false
            }
            Either3::Second(active_host_mask) => {
                crate::RUNTIME_QUIESCED.store(true, Ordering::Release);
                prepare_quiesce(owner, sink, active_host_mask, barrier_done);
                barrier_resume.receive().await;
                true
            }
            Either3::Third(()) => {
                if let Ok(input) = REALTIME.try_receive() {
                    process_realtime(owner, sink, input).await;
                }
                false
            }
        };
        crate::RUNTIME_HEARTBEAT.fetch_add(1, Ordering::Relaxed);
        if resumed {
            crate::RUNTIME_QUIESCED.store(false, Ordering::Release);
        }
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
            event: RuntimeBleHostEvent::Disconnected,
        } => {
            sink.discard_ble_input(*host_id);
        }
        _ => {}
    }
    sink.flush_pending();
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

#[inline(never)]
fn prepare_quiesce(
    owner: &mut DefaultRuntimeOwner,
    sink: &mut ChannelTaskSink,
    active_host_mask: usize,
    barrier_done: Sender<'static, CriticalSectionRawMutex, BleRuntimeSnapshot, 1>,
) {
    if let Err(error) = owner.prepare_for_quiesce() {
        log::error!("firmware: runtime quiesce preparation failed {:?}", error);
    }
    sink.discard_transient_input();
    for index in 0..RUNTIME_HOSTS_MAX {
        if active_host_mask & (1usize << index) != 0 {
            owner.mark_host_disconnected_for_quiesce(hidshift::HostId((index + 1) as u8));
        }
    }
    let runtime = owner.runtime();
    let storage = match runtime.storage_state() {
        Ok(storage) => Some(storage),
        Err(error) => {
            log::error!("firmware: runtime barrier snapshot failed {:?}", error);
            None
        }
    };
    if barrier_done
        .try_send(BleRuntimeSnapshot {
            storage,
            pairable_host: runtime.pairing_mode().map(|state| state.host_id),
        })
        .is_err()
    {
        log::error!("firmware: duplicate runtime quiesce snapshot; rebooting");
        esp_hal::system::software_reset();
    }
}
