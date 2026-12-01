//! Ordered HID notifications with a per-host cutoff at routing boundaries.
use core::sync::atomic::{AtomicU32, Ordering};

use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::channel::Channel;
use hidshift::reports::BleHidReport;
use hidshift::runtime::{
    BleTaskCommand, RUNTIME_BLE_NOTIFY_COMMAND_QUEUE_CAPACITY, RUNTIME_HOSTS_MAX,
};
use hidshift::{HostId, NotifyReason};

static GENERATIONS: [AtomicU32; RUNTIME_HOSTS_MAX] =
    [const { AtomicU32::new(0) }; RUNTIME_HOSTS_MAX];
static QUEUE: Channel<
    CriticalSectionRawMutex,
    Notification,
    RUNTIME_BLE_NOTIFY_COMMAND_QUEUE_CAPACITY,
> = Channel::new();

#[derive(Clone, Copy)]
pub(crate) struct Notification {
    host_id: HostId,
    report: BleHidReport,
    reason: NotifyReason,
    generation: u32,
}

impl Notification {
    pub(crate) fn new(host_id: HostId, report: BleHidReport, reason: NotifyReason) -> Self {
        Self {
            host_id,
            report,
            reason,
            generation: generation(host_id),
        }
    }

    fn current(self) -> Option<BleTaskCommand> {
        (generation(self.host_id) == self.generation).then_some(BleTaskCommand::Notify {
            host_id: self.host_id,
            report: self.report,
            reason: self.reason,
        })
    }
}

fn generation_counter(host_id: HostId) -> Option<&'static AtomicU32> {
    GENERATIONS.get(usize::from(host_id.0).wrapping_sub(1))
}

fn generation(host_id: HostId) -> u32 {
    generation_counter(host_id).map_or(0, |counter| counter.load(Ordering::Acquire))
}

pub(crate) fn invalidate(host_id: HostId) {
    if let Some(counter) = generation_counter(host_id) {
        counter.fetch_add(1, Ordering::AcqRel);
    }
}

pub(crate) fn len() -> usize {
    QUEUE.len()
}

pub(crate) fn free_capacity() -> usize {
    QUEUE.free_capacity()
}

pub(crate) async fn send(notification: Notification) {
    QUEUE.send(notification).await;
}

pub(crate) fn try_send(notification: Notification) -> bool {
    QUEUE.try_send(notification).is_ok()
}

pub(crate) async fn ready() {
    QUEUE.ready_to_receive().await
}

pub(crate) fn try_receive() -> Option<BleTaskCommand> {
    while let Ok(notification) = QUEUE.try_receive() {
        if let Some(command) = notification.current() {
            return Some(command);
        }
    }
    None
}

pub(crate) async fn receive() -> BleTaskCommand {
    loop {
        if let Some(command) = QUEUE.receive().await.current() {
            return command;
        }
    }
}

pub(crate) fn clear() {
    QUEUE.clear();
}
