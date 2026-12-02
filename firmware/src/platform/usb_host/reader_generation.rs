use core::future::{Future, poll_fn};
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use core::task::Poll;
use embassy_futures::select::select;
use embassy_sync::waitqueue::AtomicWaker;

pub(super) struct ReaderSlot {
    generation: AtomicU32,
    running: AtomicBool,
    cancellation: AtomicWaker,
    stopped: AtomicWaker,
}

impl ReaderSlot {
    pub(super) const fn new() -> Self {
        Self {
            generation: AtomicU32::new(0),
            running: AtomicBool::new(false),
            cancellation: AtomicWaker::new(),
            stopped: AtomicWaker::new(),
        }
    }

    pub(super) fn attach(&self) -> ReaderGeneration<'_> {
        ReaderGeneration {
            slot: self,
            generation: self
                .generation
                .fetch_add(1, Ordering::AcqRel)
                .wrapping_add(1),
        }
    }

    pub(super) fn cancel(&self) {
        self.generation.fetch_add(1, Ordering::Release);
        self.cancellation.wake();
    }

    pub(super) async fn wait_stopped(&self) {
        poll_fn(|cx| {
            self.stopped.register(cx.waker());
            if self.running.load(Ordering::Acquire) {
                Poll::Pending
            } else {
                Poll::Ready(())
            }
        })
        .await;
    }
}

#[derive(Clone, Copy)]
pub(crate) struct ReaderGeneration<'a> {
    slot: &'a ReaderSlot,
    generation: u32,
}

impl ReaderGeneration<'_> {
    #[inline(always)]
    pub(crate) fn is_current(self) -> bool {
        self.slot.generation.load(Ordering::Acquire) == self.generation
    }

    pub(super) fn start(self) {
        self.slot.running.store(true, Ordering::Release);
    }

    pub(super) async fn run(self, reader: impl Future<Output = ()>) {
        let cancelled = poll_fn(|cx| {
            self.slot.cancellation.register(cx.waker());
            if self.is_current() {
                Poll::Pending
            } else {
                Poll::Ready(())
            }
        });
        // Own the reader future so its transfer and pipe drop before the
        // owner can reuse this slot or give the device address back to USB.
        select(cancelled, reader).await;
        self.slot.running.store(false, Ordering::Release);
        self.slot.stopped.wake();
    }
}
