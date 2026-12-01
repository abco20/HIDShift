//! Host-clock correlation for normalized Wired injections and Device USB ACKs.
use core::cell::RefCell;
use core::sync::atomic::AtomicBool;

use critical_section::Mutex;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::signal::Signal;
use embassy_time::{Duration, Instant, Timer};
use hidshift::e2e::{
    WIRED_LATENCY_REPORTS_MAX, WIRED_STAGE_SATURATED, WiredInputTrace, WiredLatencySample,
};
use hidshift::input::InputFrame;
use hidshift::interchip::usb_input::UsbCompletionTiming;
use hidshift::runtime::message::RuntimeInputMessage;

const PENDING_TRACES: usize = 64;
const VALUES_PER_LINE: usize = 12;
const EMPTY_SAMPLE: WiredLatencySample = WiredLatencySample {
    stages_us: [0; 5],
    depths: [0; 3],
    path: 0,
    uart_write_async_us: 0,
    device_queue_to_write_us: 0,
    device_write_to_xfrc_us: 0,
};

pub static FORCE_ASYNC_WRITE: AtomicBool = AtomicBool::new(false);

type ProbeSignal<T> = Signal<CriticalSectionRawMutex, T>;
struct Injection {
    sequence: u32,
    reports: u16,
    interval_us: u16,
    frame: InputFrame,
    ingress_us: u64,
    runtime_path: bool,
}

static INJECTION: ProbeSignal<Injection> = Signal::new();
static INJECTION_DONE: ProbeSignal<SourceTiming> = Signal::new();

#[derive(Default)]
pub struct SourceTiming {
    pub duration_us: u64,
    pub deadline_late_total_us: u64,
    pub deadline_late_max_us: u64,
    pub submit_max_us: u64,
    pub runtime_queue_full: u16,
    pub runtime_submit_total_us: u64,
    pub runtime_submit_count: u16,
    pub fast_retries: u32,
}

pub fn start_injection(
    sequence: u32,
    reports: u16,
    interval_us: u16,
    frame: InputFrame,
    ingress_us: u64,
    runtime_path: bool,
) {
    begin(sequence, reports);
    INJECTION.signal(Injection {
        sequence,
        reports,
        interval_us,
        frame,
        ingress_us,
        runtime_path,
    });
}

pub async fn wait_for_injection() -> SourceTiming {
    INJECTION_DONE.wait().await
}

#[embassy_executor::task]
pub async fn injection_task(sender: super::mirror_uart_task::RuntimeSender) {
    loop {
        let request = INJECTION.wait().await;
        let started = Instant::now();
        let mut timing = SourceTiming::default();
        for index in 0..request.reports {
            let mut ingress_us = request.ingress_us;
            if request.interval_us != 0 {
                let deadline = started
                    + Duration::from_micros(u64::from(index) * u64::from(request.interval_us));
                Timer::at(deadline).await;
                ingress_us = Instant::now().as_micros();
                let late = ingress_us.saturating_sub(deadline.as_micros());
                timing.deadline_late_total_us += late;
                timing.deadline_late_max_us = timing.deadline_late_max_us.max(late);
                crate::e2e_telemetry::record_ingress(request.sequence, ingress_us);
            }
            let submitted = Instant::now();
            let trace =
                WiredInputTrace::new(request.sequence, index, ingress_us, sender.len() as u8);
            loop {
                let path = if request.runtime_path {
                    crate::WiredIngress::Runtime
                } else {
                    crate::try_wired_fast_input(&request.frame, Some(trace))
                };
                match path {
                    crate::WiredIngress::Accepted => break,
                    crate::WiredIngress::Busy => {
                        // A thread-mode owner must get CPU time to finish.
                        // Sending another normal message here keeps its queue
                        // nonempty and prevents the fast path from recovering.
                        timing.fast_retries = timing.fast_retries.saturating_add(1);
                        Timer::after_micros(50).await;
                    }
                    crate::WiredIngress::Runtime => {
                        let before_send = Instant::now();
                        timing.runtime_queue_full += u16::from(sender.is_full());
                        timing.runtime_submit_count += 1;
                        send_runtime_input(&sender, &request.frame, trace).await;
                        timing.runtime_submit_total_us += before_send.elapsed().as_micros();
                        break;
                    }
                }
            }
            timing.submit_max_us = timing.submit_max_us.max(submitted.elapsed().as_micros());
            // If output catches up after several missed deadlines, let the UART
            // and USB readers run between injections already due.
            embassy_futures::yield_now().await;
        }
        timing.duration_us = started.elapsed().as_micros();
        INJECTION_DONE.signal(timing);
    }
}

#[inline(never)]
async fn send_runtime_input(
    sender: &super::mirror_uart_task::RuntimeSender,
    frame: &InputFrame,
    trace: WiredInputTrace,
) {
    sender
        .send(RuntimeInputMessage::MeasuredWiredInput {
            event: hidshift::BridgeEvent::InputFrame(frame.clone()),
            trace,
        })
        .await;
}

type SampleBuffer = [WiredLatencySample; WIRED_LATENCY_REPORTS_MAX as usize];
const SAMPLE_WORDS: usize = (WIRED_LATENCY_REPORTS_MAX as usize).div_ceil(32);

struct Completed {
    sequence: u32,
    count: u16,
    received: u16,
    samples: SampleBuffer,
    valid: [u32; SAMPLE_WORDS],
}

static COMPLETED: Mutex<RefCell<Completed>> = Mutex::new(RefCell::new(Completed {
    sequence: 0,
    count: 0,
    received: 0,
    samples: [EMPTY_SAMPLE; WIRED_LATENCY_REPORTS_MAX as usize],
    valid: [0; SAMPLE_WORDS],
}));

pub fn begin(sequence: u32, count: u16) {
    critical_section::with(|cs| {
        let mut batch = COMPLETED.borrow_ref_mut(cs);
        if count <= WIRED_LATENCY_REPORTS_MAX {
            batch.valid.fill(0);
            batch.sequence = sequence;
            batch.count = count;
            batch.received = 0;
        }
    });
}

#[derive(Clone, Copy)]
struct PendingTrace {
    id: u16,
    input: WiredInputTrace,
    dequeued_us: u64,
    fifo_us: Option<u64>,
    uart_write_async_us: Option<u16>,
}

pub struct PendingTraces {
    next: u16,
    slots: [Option<PendingTrace>; PENDING_TRACES],
}

impl PendingTraces {
    pub const fn new() -> Self {
        Self {
            next: 1,
            slots: [None; PENDING_TRACES],
        }
    }

    pub fn register(&mut self, trace: Option<WiredInputTrace>, dequeued_us: u64) -> u16 {
        let Some(input) = trace else { return 0 };
        let id = self.next;
        self.next = self.next.checked_add(1).unwrap_or(1);
        self.slots[usize::from(id) % PENDING_TRACES] = Some(PendingTrace {
            id,
            input,
            dequeued_us,
            fifo_us: None,
            uart_write_async_us: None,
        });
        id
    }

    pub fn fifo_written(&mut self, id: u16, now_us: u64, async_us: Option<u64>) {
        if let Some(trace) = self.slots[usize::from(id) % PENDING_TRACES].as_mut()
            && trace.id == id
            && trace.fifo_us.is_none()
        {
            trace.fifo_us = Some(now_us);
            trace.uart_write_async_us =
                async_us.map(|elapsed| elapsed.min(u64::from(WIRED_STAGE_SATURATED - 1)) as u16);
        }
    }

    pub fn complete(&mut self, id: u16, received_us: u64, device: UsbCompletionTiming) {
        let slot = &mut self.slots[usize::from(id) % PENDING_TRACES];
        let Some(trace) = *slot else { return };
        let Some(fifo_us) = trace.fifo_us else { return };
        if id != trace.id {
            return;
        }
        *slot = None;
        let result = trace.input.complete(
            trace.dequeued_us,
            fifo_us,
            received_us,
            device,
            trace.uart_write_async_us,
        );
        critical_section::with(|cs| {
            let mut batch = COMPLETED.borrow_ref_mut(cs);
            if batch.sequence == trace.input.sequence && trace.input.index < batch.count {
                let index = usize::from(trace.input.index);
                let bit = 1u32 << (index % 32);
                if batch.valid[index / 32] & bit == 0 {
                    batch.samples[index] = result;
                    batch.valid[index / 32] |= bit;
                    batch.received += 1;
                }
            }
        });
    }
}

pub async fn print_results(request: u32, sequence: u32, count: u16) {
    let valid = critical_section::with(|cs| {
        let batch = COMPLETED.borrow_ref(cs);
        batch.sequence == sequence && batch.count == count && count != 0
    });
    if !valid {
        log::warn!(
            "@HIDSHIFT-E2E:ERROR,{},wired,unknown input sequence",
            request
        );
        return;
    }
    let deadline = Instant::now() + embassy_time::Duration::from_millis(200);
    while !critical_section::with(|cs| {
        let batch = COMPLETED.borrow_ref(cs);
        batch.received == batch.count
    }) && Instant::now() < deadline
    {
        Timer::after_millis(1).await;
    }
    for offset in (0..usize::from(count)).step_by(VALUES_PER_LINE) {
        let end = (offset + VALUES_PER_LINE).min(usize::from(count));
        let samples = critical_section::with(|cs| {
            let mut samples = [EMPTY_SAMPLE; VALUES_PER_LINE];
            let batch = COMPLETED.borrow_ref(cs);
            for (index, sample) in (offset..end).zip(&mut samples) {
                if batch.valid[index / 32] & (1u32 << (index % 32)) != 0 {
                    *sample = batch.samples[index];
                }
            }
            samples
        });
        let mut line = [0u8; VALUES_PER_LINE * WiredLatencySample::SERIAL_LEN];
        let used = (end - offset) * WiredLatencySample::SERIAL_LEN;
        for (sample, slot) in samples
            .iter()
            .zip(line[..used].chunks_exact_mut(WiredLatencySample::SERIAL_LEN))
        {
            slot.copy_from_slice(&sample.encode_serial());
        }
        if let Ok(payload) = core::str::from_utf8(&line[..used]) {
            log::info!("@HIDSHIFT-E2E:WIRED_STAGES85,{request},{sequence},{offset},{payload}");
        }
        // esp-println writes synchronously. Let the executor poll its
        // heartbeat and watchdog between bounded segments of the dump.
        embassy_futures::yield_now().await;
    }
}
