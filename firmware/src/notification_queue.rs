//! Cross-core handoff of ordered HID reports from the runtime to the BLE task.
use core::cell::RefCell;
use core::future::poll_fn;
use core::task::Poll;

use embassy_sync::waitqueue::WakerRegistration;
use hidshift::ble::notify_queue::{
    BleInputNotification, BleNotificationQueue, MouseAccumulatorStats,
};
use hidshift::ids::HostId;
use hidshift::runtime::{
    BleTaskCommand, RUNTIME_BLE_NOTIFY_COMMAND_QUEUE_CAPACITY, RUNTIME_HOSTS_MAX,
};

use crate::telemetry;

struct State {
    queue: BleNotificationQueue<RUNTIME_BLE_NOTIFY_COMMAND_QUEUE_CAPACITY>,
    generations: [u32; RUNTIME_HOSTS_MAX],
    receiver: WakerRegistration,
    sender: WakerRegistration,
}

impl State {
    fn push(&mut self, notification: BleInputNotification) -> bool {
        let depth = self.queue.len();
        if self.queue.push(notification).is_err() {
            return false;
        }
        if self.queue.len() > depth {
            telemetry::ble_queued();
        }
        self.receiver.wake();
        true
    }
}

static STATE: critical_section::Mutex<RefCell<State>> =
    critical_section::Mutex::new(RefCell::new(State {
        queue: BleNotificationQueue::new(),
        generations: [0; RUNTIME_HOSTS_MAX],
        receiver: WakerRegistration::new(),
        sender: WakerRegistration::new(),
    }));

fn with_state<T>(f: impl FnOnce(&mut State) -> T) -> T {
    critical_section::with(|cs| f(&mut STATE.borrow_ref_mut(cs)))
}

fn host_index(host_id: HostId) -> usize {
    usize::from(host_id.0).wrapping_sub(1)
}

pub(crate) fn invalidate(host_id: HostId) {
    with_state(|state| {
        if let Some(generation) = state.generations.get_mut(host_index(host_id)) {
            *generation = generation.wrapping_add(1);
        }
        state.queue.discard(host_id);
        state.sender.wake();
    });
}

pub(crate) fn metrics() -> (usize, MouseAccumulatorStats) {
    with_state(|state| (state.queue.len(), state.queue.stats()))
}

pub(crate) async fn send(notification: BleInputNotification) {
    let mut generation = None;
    poll_fn(|cx| {
        with_state(|state| {
            let current = state
                .generations
                .get(host_index(notification.host_id))
                .copied();
            // A route change or disconnect may invalidate a report while the
            // producer is suspended waiting for an ordered slot to open.
            if *generation.get_or_insert(current) != current {
                return Poll::Ready(());
            }
            if state.push(notification) {
                Poll::Ready(())
            } else {
                state.sender.register(cx.waker());
                Poll::Pending
            }
        })
    })
    .await
}

pub(crate) fn try_send(notification: BleInputNotification) -> bool {
    with_state(|state| state.push(notification))
}

pub(crate) async fn ready() {
    poll_fn(|cx| {
        with_state(|state| {
            if state.queue.is_empty() {
                state.receiver.register(cx.waker());
                Poll::Pending
            } else {
                Poll::Ready(())
            }
        })
    })
    .await
}

pub(crate) fn try_receive() -> Option<BleTaskCommand> {
    with_state(|state| {
        let depth = state.queue.len();
        let notification = state.queue.pop()?;
        if state.queue.len() < depth {
            state.sender.wake();
        } else {
            telemetry::ble_report_split();
        }
        Some(BleTaskCommand::Notify {
            host_id: notification.host_id,
            report: notification.report,
            reason: notification.reason,
        })
    })
}
