use std::cell::Cell;
use std::future::{Future, pending};
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll, Wake, Waker};

#[path = "../firmware/src/platform/usb_host/reader_generation.rs"]
mod reader_generation;

use reader_generation::ReaderSlot;

#[derive(Default)]
struct WakeFlag(AtomicBool);

impl Wake for WakeFlag {
    fn wake(self: Arc<Self>) {
        self.0.store(true, Ordering::Release);
    }
}

struct PendingPipe<'a>(&'a Cell<bool>);

impl Drop for PendingPipe<'_> {
    fn drop(&mut self) {
        self.0.set(true);
    }
}

#[test]
fn detaching_wakes_a_pending_reader_and_waits_for_its_pipe_to_drop() {
    let slot = ReaderSlot::new();
    let generation = slot.attach();
    generation.start();
    let released = Cell::new(false);
    let pipe = PendingPipe(&released);
    let mut reading = pin!(generation.run(async move {
        let _pipe = pipe;
        pending::<()>().await;
    }));
    let wake = Arc::new(WakeFlag::default());
    let waker = Waker::from(wake.clone());
    let mut reader = Context::from_waker(&waker);
    let mut owner = Context::from_waker(Waker::noop());
    assert!(reading.as_mut().poll(&mut reader).is_pending());

    slot.cancel();
    assert!(!generation.is_current());
    assert!(wake.0.load(Ordering::Acquire));
    let mut stopped = pin!(slot.wait_stopped());
    assert!(stopped.as_mut().poll(&mut owner).is_pending());
    assert!(!released.get());

    assert_eq!(reading.as_mut().poll(&mut reader), Poll::Ready(()));
    assert!(released.get());
    assert_eq!(stopped.as_mut().poll(&mut owner), Poll::Ready(()));
    assert!(slot.attach().is_current());
    assert!(!generation.is_current());
}
