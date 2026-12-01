use std::collections::VecDeque;
use std::error::Error;
use std::fs::{self, File};
use std::io::Read;
use std::path::Path;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use hidshift::e2e::{
    E2eCommand, E2ePacket, WIRED_LATENCY_REPORTS_MAX, WIRED_STAGE_SATURATED, WiredLatencySample,
};
use serde::Serialize;
use serialport::SerialPort;

use super::{send_normalized, wait_for_measurement_line};

const EV_KEY: u16 = 1;
const EV_REL: u16 = 2;
const KEY_A: u16 = 30;
const REL_X: u16 = 0;
const MOUSE_STREAM_REPORTS: u16 = WIRED_LATENCY_REPORTS_MAX;
const MOUSE_STREAM_INTERVALS_US: [u16; 2] = [1_000, 500];
const MOUSE_STREAM_X: i16 = 200;
const BATCHED_INTERVAL_MS: f64 = 0.5;
const MAX_MOUSE_STREAM_RATE_ERROR_FRACTION: f64 = 0.01;
const MAX_MOUSE_STREAM_DRAIN_MS: f64 = 500.0;
const MAX_MOUSE_STREAM_INTERARRIVAL_P95_MS: f64 = 5.0;
const MAX_MOUSE_STREAM_P95_GROWTH_MS: f64 = 0.5;
// Regression gate: about 20% above the 2026-12-01 result (mean 0.81-0.83 ms,
// p99 1.31 ms), which is dominated by the ~0.53 ms USB Full-Speed poll wait.
const MAX_SINGLE_MEAN_MS: f64 = 1.0;
const MAX_SINGLE_P99_MS: f64 = 1.5;

#[derive(Debug, Serialize)]
struct WiredPerformanceReport {
    schema_version: u8,
    unix_time_seconds: u64,
    path: &'static str,
    keyboard_linux_observed: LatencyStats,
    mouse_linux_observed: LatencyStats,
    keyboard_usb_in_complete: LatencyStats,
    mouse_usb_in_complete: LatencyStats,
    keyboard_stages: WiredStageStats,
    mouse_stages: WiredStageStats,
    forced_runtime_path: bool,
    forced_async_uart: bool,
    complete: bool,
    mouse_streams: Vec<MouseStreamStats>,
}

#[derive(Clone, Debug, Serialize)]
struct LatencyStats {
    samples: usize,
    mean_ms: f64,
    p50_ms: f64,
    p95_ms: f64,
    p99_ms: f64,
    max_ms: f64,
}

#[derive(Clone, Debug, Serialize)]
struct WiredStageStats {
    ingress_to_input_received: LatencyStats,
    input_processing: LatencyStats,
    input_processed_to_uart_dequeued: LatencyStats,
    uart_dequeued_to_tx_fifo: LatencyStats,
    uart_write_async: Option<LatencyStats>,
    tx_fifo_to_usb_completion_echo: LatencyStats,
    device_oldest_input_to_endpoint_write: LatencyStats,
    device_endpoint_write_to_xfrc: LatencyStats,
    runtime_input_depth: QueueDepthStats,
    uart_input_depth: QueueDepthStats,
    device_pending_inputs: QueueDepthStats,
    fast_path_samples: usize,
    runtime_path_samples: usize,
}

#[derive(Clone, Debug, Serialize)]
struct QueueDepthStats {
    max: u8,
    first_quarter_p95: u8,
    last_quarter_p95: u8,
}

#[derive(Clone, Debug, Serialize)]
struct MouseStreamStats {
    requested_interval_us: u16,
    requested_reports: u16,
    expected_x: i64,
    observed_x: i64,
    evdev_events: usize,
    source_duration_ms: f64,
    source_rate_hz: f64,
    source_timing: SourceTiming,
    linux_delivery_duration_ms: f64,
    evdev_interarrival: LatencyStats,
    batched_intervals: usize,
    usb_in_complete: LatencyStats,
    stages: WiredStageStats,
    usb_in_complete_first_quarter_p95_ms: f64,
    usb_in_complete_last_quarter_p95_ms: f64,
}

#[derive(Clone, Debug, Default, Serialize)]
struct SourceTiming {
    deadline_lateness_mean_us: f64,
    deadline_lateness_max_us: u64,
    submit_max_us: u64,
    runtime_queue_full: u16,
    runtime_submit_count: u16,
    runtime_submit_mean_us: Option<f64>,
    fast_retries: u32,
}

#[derive(Clone, Copy, Debug)]
struct RawInputEvent {
    event_type: u16,
    code: u16,
    value: i32,
    kernel_time_us: i64,
}

#[derive(Clone, Copy, Debug)]
struct ObservedInputEvent {
    raw: RawInputEvent,
    received: Instant,
}

struct InputFile {
    file: File,
    pending: Vec<u8>,
}

struct InputObserver {
    inputs: Vec<InputFile>,
    events: VecDeque<ObservedInputEvent>,
}

impl InputObserver {
    fn new(files: Vec<File>) -> Self {
        Self {
            inputs: files
                .into_iter()
                .map(|file| InputFile {
                    file,
                    pending: Vec::new(),
                })
                .collect(),
            events: VecDeque::new(),
        }
    }

    fn drain(&mut self) -> Result<(), Box<dyn Error>> {
        self.events.clear();
        for input in &mut self.inputs {
            input.pending.clear();
            let mut bytes = [0; 256];
            loop {
                match input.file.read(&mut bytes) {
                    Ok(0) => break,
                    Ok(_) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(error) => return Err(error.into()),
                }
            }
        }
        Ok(())
    }

    fn wait_for(
        &mut self,
        event_type: u16,
        code: u16,
        value: i32,
        timeout: Duration,
    ) -> Result<ObservedInputEvent, Box<dyn Error>> {
        let deadline = Instant::now() + timeout;
        loop {
            while let Some(event) = self.events.pop_front() {
                if (event.raw.event_type, event.raw.code, event.raw.value)
                    == (event_type, code, value)
                {
                    return Ok(event);
                }
            }
            if Instant::now() >= deadline {
                return Err(format!(
                    "timeout waiting for evdev type {event_type} code {code} value {value}"
                )
                .into());
            }
            self.read_available()?;
            if self.events.is_empty() {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    }

    fn collect_relative_sum(
        &mut self,
        code: u16,
        expected: i64,
        timeout: Duration,
    ) -> Result<Vec<ObservedInputEvent>, Box<dyn Error>> {
        let deadline = Instant::now() + timeout;
        let mut total = 0i64;
        let mut events = Vec::new();
        while total != expected {
            if Instant::now() >= deadline {
                return Err(format!(
                    "timeout waiting for relative movement: observed {total}/{expected}"
                )
                .into());
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            let event = self.wait_for_any(remaining).map_err(|error| {
                format!("{error}: observed relative movement {total}/{expected}")
            })?;
            if (event.raw.event_type, event.raw.code) != (EV_REL, code) {
                continue;
            }
            total += i64::from(event.raw.value);
            events.push(event);
            if total > expected {
                return Err(format!(
                    "relative movement exceeded expectation: observed {total}/{expected}"
                )
                .into());
            }
        }
        Ok(events)
    }

    fn wait_for_any(&mut self, timeout: Duration) -> Result<ObservedInputEvent, Box<dyn Error>> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(event) = self.events.pop_front() {
                return Ok(event);
            }
            if Instant::now() >= deadline {
                return Err("timeout waiting for evdev input".into());
            }
            self.read_available()?;
            if self.events.is_empty() {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    }

    fn read_available(&mut self) -> Result<(), Box<dyn Error>> {
        for input in &mut self.inputs {
            let mut bytes = [0; 256];
            loop {
                match input.file.read(&mut bytes) {
                    Ok(0) => break,
                    Ok(length) => {
                        input.pending.extend_from_slice(&bytes[..length]);
                        let received = Instant::now();
                        self.events.extend(
                            decode_input_events(&mut input.pending)
                                .into_iter()
                                .map(|raw| ObservedInputEvent { raw, received }),
                        );
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(error) => return Err(error.into()),
                }
            }
        }
        Ok(())
    }
}

pub(super) fn run(
    serial: &mut dyn SerialPort,
    files: Vec<File>,
    latency_samples: usize,
    results_dir: &Path,
    runtime_path: bool,
    async_uart: bool,
) -> Result<(), Box<dyn Error>> {
    if latency_samples == 0 {
        return Err("--latency-samples must be positive".into());
    }
    let mut input = InputObserver::new(files);
    let mut sequence = 20_000;
    let path_request = sequence;
    send(
        serial,
        &mut sequence,
        E2eCommand::SetWiredRuntimePath {
            enabled: runtime_path,
        },
    )?;
    let marker = format!(
        "@HIDSHIFT-E2E:WIRED_PATH,{path_request},{}",
        u8::from(runtime_path)
    );
    wait_for_measurement_line(serial, marker.as_bytes(), Duration::from_secs(3))?;
    let uart_request = sequence;
    send(
        serial,
        &mut sequence,
        E2eCommand::SetWiredAsyncUart {
            enabled: async_uart,
        },
    )?;
    let marker = format!(
        "@HIDSHIFT-E2E:WIRED_ASYNC_UART,{uart_request},{}",
        u8::from(async_uart)
    );
    wait_for_measurement_line(serial, marker.as_bytes(), Duration::from_secs(3))?;
    send(serial, &mut sequence, E2eCommand::ReleaseAll)?;
    std::thread::sleep(Duration::from_millis(50));
    input.drain()?;

    let (keyboard, mouse) = measure_latency(serial, &mut input, &mut sequence, latency_samples)?;
    let unix_time_seconds = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    let mut report = WiredPerformanceReport {
        schema_version: 6,
        unix_time_seconds,
        path: "Host normalized input -> UART -> Device -> USB HID -> Linux evdev",
        keyboard_linux_observed: latency_stats(keyboard.linux),
        mouse_linux_observed: latency_stats(mouse.linux),
        keyboard_usb_in_complete: latency_stats(completion_ms(&keyboard.firmware)),
        mouse_usb_in_complete: latency_stats(completion_ms(&mouse.firmware)),
        keyboard_stages: stage_stats(&keyboard.firmware),
        mouse_stages: stage_stats(&mouse.firmware),
        forced_runtime_path: runtime_path,
        forced_async_uart: async_uart,
        complete: false,
        mouse_streams: Vec::new(),
    };
    fs::create_dir_all(results_dir)?;
    let result_path = results_dir.join(format!("{unix_time_seconds}-dual-wired.json"));
    fs::write(&result_path, serde_json::to_vec_pretty(&report)?)?;
    println!("result: {}", result_path.display());
    for interval_us in MOUSE_STREAM_INTERVALS_US {
        report.mouse_streams.push(measure_mouse_stream(
            serial,
            &mut input,
            &mut sequence,
            interval_us,
        )?);
        report.complete = report.mouse_streams.len() == MOUSE_STREAM_INTERVALS_US.len();
        fs::write(&result_path, serde_json::to_vec_pretty(&report)?)?;
    }
    println!("{}", serde_json::to_string_pretty(&report)?);
    for (name, stats) in [
        ("keyboard", &report.keyboard_usb_in_complete),
        ("mouse", &report.mouse_usb_in_complete),
    ] {
        if stats.mean_ms > MAX_SINGLE_MEAN_MS || stats.p99_ms > MAX_SINGLE_P99_MS {
            return Err(format!(
                "{name} USB IN completion exceeded the target (mean {:.3} ms, p99 {:.3} ms)",
                stats.mean_ms, stats.p99_ms
            )
            .into());
        }
    }
    for stream in &report.mouse_streams {
        if !mouse_stream_integrity_passes(stream) {
            return Err(format!(
                "{} µs stream failed (X {}/{}, source {:.1} Hz, delivery {:.1} ms, evdev p95 {:.3} ms, firmware p95 {:.3} to {:.3} ms)",
                stream.requested_interval_us, stream.observed_x, stream.expected_x,
                stream.source_rate_hz, stream.linux_delivery_duration_ms,
                stream.evdev_interarrival.p95_ms, stream.usb_in_complete_first_quarter_p95_ms,
                stream.usb_in_complete_last_quarter_p95_ms
            ).into());
        }
    }
    Ok(())
}

#[derive(Default)]
struct InputLatencies {
    linux: Vec<f64>,
    firmware: Vec<WiredLatencySample>,
}

fn measure_latency(
    serial: &mut dyn SerialPort,
    input: &mut InputObserver,
    sequence: &mut u32,
    samples: usize,
) -> Result<(InputLatencies, InputLatencies), Box<dyn Error>> {
    let mut keyboard = InputLatencies::default();
    let mut mouse = InputLatencies::default();
    input.drain()?;
    for index in 0..samples {
        std::thread::sleep(sample_phase_delay(index * 3));
        let input_sequence = *sequence;
        let started = send(
            serial,
            sequence,
            E2eCommand::Keyboard {
                modifiers: 0,
                keys: [4, 0, 0, 0, 0, 0],
            },
        )?;
        let event = input
            .wait_for(EV_KEY, KEY_A, 1, Duration::from_secs(2))
            .map_err(|error| format!("keyboard press sample {index}: {error}"))?;
        keyboard
            .linux
            .push(event.received.duration_since(started).as_secs_f64() * 1_000.0);
        keyboard
            .firmware
            .extend(read_usb_completion(serial, sequence, input_sequence, 1)?);

        std::thread::sleep(sample_phase_delay(index * 3 + 1));
        let input_sequence = *sequence;
        let started = send(
            serial,
            sequence,
            E2eCommand::Keyboard {
                modifiers: 0,
                keys: [0; 6],
            },
        )?;
        let event = input
            .wait_for(EV_KEY, KEY_A, 0, Duration::from_secs(2))
            .map_err(|error| format!("keyboard release sample {index}: {error}"))?;
        keyboard
            .linux
            .push(event.received.duration_since(started).as_secs_f64() * 1_000.0);
        keyboard
            .firmware
            .extend(read_usb_completion(serial, sequence, input_sequence, 1)?);

        let x = if index.is_multiple_of(2) { 1 } else { -1 };
        std::thread::sleep(sample_phase_delay(index * 3 + 2));
        let input_sequence = *sequence;
        let started = send(
            serial,
            sequence,
            E2eCommand::Mouse {
                buttons: 0,
                x,
                y: 0,
                wheel: 0,
                pan: 0,
            },
        )?;
        let event = input
            .wait_for(EV_REL, REL_X, i32::from(x), Duration::from_secs(2))
            .map_err(|error| format!("mouse sample {index}: {error}"))?;
        mouse
            .linux
            .push(event.received.duration_since(started).as_secs_f64() * 1_000.0);
        mouse
            .firmware
            .extend(read_usb_completion(serial, sequence, input_sequence, 1)?);
    }
    Ok((keyboard, mouse))
}

fn measure_mouse_stream(
    serial: &mut dyn SerialPort,
    input: &mut InputObserver,
    sequence: &mut u32,
    interval_us: u16,
) -> Result<MouseStreamStats, Box<dyn Error>> {
    input.drain()?;
    let mut serial_reader = serial.try_clone()?;
    let expected_x = i64::from(MOUSE_STREAM_REPORTS) * i64::from(MOUSE_STREAM_X);
    let stream_sequence = *sequence;
    let started = send(
        serial,
        sequence,
        E2eCommand::MouseStream {
            reports: MOUSE_STREAM_REPORTS,
            interval_us,
            x: MOUSE_STREAM_X,
            y: 0,
        },
    )?;
    let events = match input.collect_relative_sum(REL_X, expected_x, Duration::from_secs(10)) {
        Ok(events) => events,
        Err(error) => {
            let marker = format!("@HIDSHIFT-E2E:STREAM,{stream_sequence},");
            let source = wait_for_measurement_line(
                &mut *serial_reader,
                marker.as_bytes(),
                Duration::from_secs(1),
            )
            .map_or_else(|_| "no source completion marker".to_owned(), |line| line);
            return Err(format!("{interval_us} µs mouse stream: {error} ({source})").into());
        }
    };
    let delivered = events
        .last()
        .map(|event| event.received.duration_since(started))
        .unwrap_or_default();
    let marker = format!("@HIDSHIFT-E2E:STREAM,{stream_sequence},");
    let line = wait_for_measurement_line(
        &mut *serial_reader,
        marker.as_bytes(),
        Duration::from_secs(5),
    )?;
    let (source_duration_us, source_timing) = parse_stream_source(&line, stream_sequence)?;
    let firmware = read_usb_completion(serial, sequence, stream_sequence, MOUSE_STREAM_REPORTS)?;
    let completions = completion_ms(&firmware);
    let quarter = completions.len() / 4;
    let first = latency_stats(completions[..quarter].to_vec()).p95_ms;
    let last = latency_stats(completions[completions.len() - quarter..].to_vec()).p95_ms;
    let interarrival = events
        .windows(2)
        .map(|pair| {
            (pair[1].raw.kernel_time_us - pair[0].raw.kernel_time_us).max(0) as f64 / 1_000.0
        })
        .collect::<Vec<_>>();
    let batched_intervals = interarrival
        .iter()
        .filter(|duration| **duration < BATCHED_INTERVAL_MS)
        .count();
    let observed_x = events.iter().map(|event| i64::from(event.raw.value)).sum();
    Ok(MouseStreamStats {
        requested_interval_us: interval_us,
        requested_reports: MOUSE_STREAM_REPORTS,
        expected_x,
        observed_x,
        evdev_events: events.len(),
        source_duration_ms: source_duration_us as f64 / 1_000.0,
        source_rate_hz: f64::from(MOUSE_STREAM_REPORTS) * 1_000_000.0 / source_duration_us as f64,
        source_timing,
        linux_delivery_duration_ms: delivered.as_secs_f64() * 1_000.0,
        evdev_interarrival: latency_stats(interarrival),
        batched_intervals,
        usb_in_complete: latency_stats(completions),
        stages: stage_stats(&firmware),
        usb_in_complete_first_quarter_p95_ms: first,
        usb_in_complete_last_quarter_p95_ms: last,
    })
}

fn read_usb_completion(
    serial: &mut dyn SerialPort,
    sequence: &mut u32,
    input_sequence: u32,
    reports: u16,
) -> Result<Vec<WiredLatencySample>, Box<dyn Error>> {
    let request = *sequence;
    send(
        serial,
        sequence,
        E2eCommand::ReadWiredLatency {
            input_sequence,
            reports,
        },
    )?;
    let marker = format!("@HIDSHIFT-E2E:WIRED_STAGES85,{request},{input_sequence},");
    let mut values = Vec::with_capacity(usize::from(reports));
    while values.len() < usize::from(reports) {
        let line = wait_for_measurement_line(serial, marker.as_bytes(), Duration::from_secs(3))?;
        parse_usb_completion_line(&line, &marker, reports, &mut values)?;
    }
    let missing = values.iter().filter(|sample| sample.path == 0).count();
    if missing > 0 {
        return Err(format!(
            "input {input_sequence}: {missing}/{reports} USB IN completions missing"
        )
        .into());
    }
    if values.iter().any(|sample| {
        sample.stages_us.contains(&WIRED_STAGE_SATURATED)
            || sample.device_queue_to_write_us == WIRED_STAGE_SATURATED
            || sample.device_write_to_xfrc_us == WIRED_STAGE_SATURATED
    }) {
        return Err(format!("input {input_sequence}: stage timestamp exceeded the 65,534 µs range or was out of order").into());
    }
    Ok(values)
}

fn parse_usb_completion_line(
    line: &str,
    marker: &str,
    expected: u16,
    values: &mut Vec<WiredLatencySample>,
) -> Result<(), Box<dyn Error>> {
    let (_, payload) = line
        .split_once(marker)
        .ok_or("missing USB completion marker")?;
    let (offset, payload) = payload
        .split_once(',')
        .ok_or("missing USB completion offset")?;
    let offset = offset.parse::<usize>()?;
    if offset != values.len() {
        return Err(format!(
            "USB completion offsets out of order (expected {}, got {offset})",
            values.len()
        )
        .into());
    }
    let chunks = payload
        .as_bytes()
        .chunks_exact(WiredLatencySample::SERIAL_LEN);
    if chunks.len() == 0
        || !chunks.remainder().is_empty()
        || values.len() + chunks.len() > usize::from(expected)
    {
        return Err("invalid USB completion sample count".into());
    }
    for chunk in chunks {
        values.push(WiredLatencySample::decode_serial(chunk).ok_or("invalid Wired stage sample")?);
    }
    Ok(())
}

fn completion_ms(samples: &[WiredLatencySample]) -> Vec<f64> {
    samples
        .iter()
        .map(|sample| {
            sample
                .stages_us
                .iter()
                .map(|&value| f64::from(value))
                .sum::<f64>()
                / 1_000.0
        })
        .collect()
}

fn stage_stats(samples: &[WiredLatencySample]) -> WiredStageStats {
    let stages = |index: usize| {
        latency_stats(
            samples
                .iter()
                .map(|sample| f64::from(sample.stages_us[index]) / 1_000.0)
                .collect(),
        )
    };
    let depths = |index: usize| {
        let depths: Vec<_> = samples.iter().map(|sample| sample.depths[index]).collect();
        let quarter = (depths.len() / 4).max(1).min(depths.len());
        let p95 = |depths: &[u8]| {
            let mut sorted = depths.to_vec();
            sorted.sort_unstable();
            sorted
                .get(((sorted.len().saturating_sub(1) as f64) * 0.95).ceil() as usize)
                .copied()
                .unwrap_or_default()
        };
        QueueDepthStats {
            max: depths.iter().copied().max().unwrap_or_default(),
            first_quarter_p95: p95(&depths[..quarter]),
            last_quarter_p95: p95(&depths[depths.len() - quarter..]),
        }
    };
    let fast_path_samples = samples.iter().filter(|sample| sample.path == 2).count();
    let async_us: Vec<_> = samples
        .iter()
        .filter(|sample| sample.path != 0 && sample.uart_write_async_us != WIRED_STAGE_SATURATED)
        .map(|sample| f64::from(sample.uart_write_async_us) / 1_000.0)
        .collect();
    WiredStageStats {
        ingress_to_input_received: stages(0),
        input_processing: stages(1),
        input_processed_to_uart_dequeued: stages(2),
        uart_dequeued_to_tx_fifo: stages(3),
        uart_write_async: (!async_us.is_empty()).then(|| latency_stats(async_us)),
        tx_fifo_to_usb_completion_echo: stages(4),
        device_oldest_input_to_endpoint_write: latency_stats(
            samples
                .iter()
                .map(|sample| f64::from(sample.device_queue_to_write_us) / 1_000.0)
                .collect(),
        ),
        device_endpoint_write_to_xfrc: latency_stats(
            samples
                .iter()
                .map(|sample| f64::from(sample.device_write_to_xfrc_us) / 1_000.0)
                .collect(),
        ),
        runtime_input_depth: depths(0),
        uart_input_depth: depths(1),
        device_pending_inputs: depths(2),
        fast_path_samples,
        runtime_path_samples: samples.len() - fast_path_samples,
    }
}

fn send(
    serial: &mut dyn SerialPort,
    sequence: &mut u32,
    command: E2eCommand,
) -> Result<Instant, Box<dyn Error>> {
    let started = Instant::now();
    send_normalized(
        serial,
        E2ePacket {
            sequence: *sequence,
            command,
        },
    )?;
    *sequence = sequence.wrapping_add(1);
    Ok(started)
}

fn sample_phase_delay(index: usize) -> Duration {
    Duration::from_micros(((index as u64 * 379) % 1_000) + 31)
}

fn parse_stream_source(line: &str, sequence: u32) -> Result<(u64, SourceTiming), Box<dyn Error>> {
    let marker = format!("@HIDSHIFT-E2E:STREAM,{sequence},");
    let body = line
        .split_once(&marker)
        .map(|(_, body)| body)
        .ok_or("mouse stream completion did not match its sequence")?;
    let values = body
        .trim()
        .split(',')
        .map(str::parse)
        .collect::<Result<Vec<u64>, _>>()?;
    let &[
        reports,
        duration,
        late_total,
        late_max,
        submit_max,
        queue_full,
        runtime_total,
        runtime_count,
        fast_retries,
    ] = values.as_slice()
    else {
        return Err("invalid stream timing response".into());
    };
    if reports != u64::from(MOUSE_STREAM_REPORTS) {
        return Err(format!("stream completed {reports}/{MOUSE_STREAM_REPORTS} reports").into());
    }
    if duration == 0 || queue_full > runtime_count || runtime_count > reports {
        return Err("invalid stream duration response".into());
    }
    Ok((
        duration,
        SourceTiming {
            deadline_lateness_mean_us: late_total as f64 / reports as f64,
            deadline_lateness_max_us: late_max,
            submit_max_us: submit_max,
            runtime_queue_full: u16::try_from(queue_full)?,
            runtime_submit_count: u16::try_from(runtime_count)?,
            fast_retries: u32::try_from(fast_retries)?,
            runtime_submit_mean_us: (runtime_count != 0)
                .then(|| runtime_total as f64 / runtime_count as f64),
        },
    ))
}

fn decode_input_events(pending: &mut Vec<u8>) -> Vec<RawInputEvent> {
    let event_len = std::mem::size_of::<libc::timeval>() + 8;
    let complete = pending.len() / event_len;
    let mut events = Vec::with_capacity(complete);
    for event in pending[..complete * event_len].chunks_exact(event_len) {
        let offset = std::mem::size_of::<libc::timeval>();
        events.push(RawInputEvent {
            event_type: u16::from_ne_bytes([event[offset], event[offset + 1]]),
            code: u16::from_ne_bytes([event[offset + 2], event[offset + 3]]),
            value: i32::from_ne_bytes([
                event[offset + 4],
                event[offset + 5],
                event[offset + 6],
                event[offset + 7],
            ]),
            kernel_time_us: input_event_time_us(event),
        });
    }
    pending.drain(..complete * event_len);
    events
}

fn input_event_time_us(event: &[u8]) -> i64 {
    // SAFETY: decode_input_events passes one complete Linux input_event. The
    // compact byte buffer may be unaligned, so read_unaligned is required.
    let timestamp = unsafe { std::ptr::read_unaligned(event.as_ptr().cast::<libc::timeval>()) };
    timestamp.tv_sec.saturating_mul(1_000_000) + timestamp.tv_usec
}

fn latency_stats(mut values: Vec<f64>) -> LatencyStats {
    values.sort_by(f64::total_cmp);
    let samples = values.len();
    LatencyStats {
        samples,
        mean_ms: values.iter().sum::<f64>() / samples.max(1) as f64,
        p50_ms: percentile(&values, 0.50),
        p95_ms: percentile(&values, 0.95),
        p99_ms: percentile(&values, 0.99),
        max_ms: values.last().copied().unwrap_or_default(),
    }
}

fn percentile(sorted: &[f64], percentile: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let rank = ((sorted.len() - 1) as f64 * percentile).ceil() as usize;
    sorted[rank.min(sorted.len() - 1)]
}

fn mouse_stream_integrity_passes(stats: &MouseStreamStats) -> bool {
    let requested_rate = 1_000_000.0 / f64::from(stats.requested_interval_us);
    stats.observed_x == stats.expected_x
        && (stats.source_rate_hz / requested_rate - 1.0).abs()
            <= MAX_MOUSE_STREAM_RATE_ERROR_FRACTION
        && stats.linux_delivery_duration_ms <= stats.source_duration_ms + MAX_MOUSE_STREAM_DRAIN_MS
        && stats.evdev_interarrival.p95_ms <= MAX_MOUSE_STREAM_INTERARRIVAL_P95_MS
        && stats.usb_in_complete.samples == usize::from(stats.requested_reports)
        && stats.usb_in_complete_last_quarter_p95_ms - stats.usb_in_complete_first_quarter_p95_ms
            <= MAX_MOUSE_STREAM_P95_GROWTH_MS
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input_event(event_type: u16, code: u16, value: i32) -> Vec<u8> {
        let mut bytes = vec![0; std::mem::size_of::<libc::timeval>() + 8];
        let offset = std::mem::size_of::<libc::timeval>();
        bytes[offset..offset + 2].copy_from_slice(&event_type.to_ne_bytes());
        bytes[offset + 2..offset + 4].copy_from_slice(&code.to_ne_bytes());
        bytes[offset + 4..offset + 8].copy_from_slice(&value.to_ne_bytes());
        bytes
    }

    #[test]
    fn input_parser_preserves_partial_event_until_the_next_read() {
        let event = input_event(2, 0, 200);
        let split = event.len() - 3;
        let mut pending = event[..split].to_vec();

        assert!(decode_input_events(&mut pending).is_empty());
        pending.extend_from_slice(&event[split..]);
        let decoded = decode_input_events(&mut pending);

        assert_eq!(decoded.len(), 1);
        assert_eq!(
            (decoded[0].event_type, decoded[0].code, decoded[0].value),
            (2, 0, 200)
        );
        assert!(pending.is_empty());
    }

    #[test]
    fn latency_stats_report_tail_percentiles() {
        let stats = latency_stats(vec![1.0, 2.0, 3.0, 4.0, 100.0]);

        assert_eq!(stats.p50_ms, 3.0);
        assert_eq!(stats.p95_ms, 100.0);
        assert_eq!(stats.p99_ms, 100.0);
        assert_eq!(stats.max_ms, 100.0);
    }

    #[test]
    fn usb_ack_lines_must_cover_the_requested_sequence_in_order() {
        let mut values = Vec::new();
        let marker = "@HIDSHIFT-E2E:WIRED_STAGES85,7,6,";
        let line = |offset, sample: WiredLatencySample| {
            format!(
                "INFO {marker}{offset},{}",
                std::str::from_utf8(&sample.encode_serial()).unwrap()
            )
        };
        let sample = WiredLatencySample {
            stages_us: [10, 20, 30, 40, 500],
            depths: [0, 1, 3],
            path: 2,
            uart_write_async_us: 7,
            device_queue_to_write_us: 8,
            device_write_to_xfrc_us: 400,
        };
        parse_usb_completion_line(&line(0, sample), marker, 2, &mut values).unwrap();
        assert_eq!(values, [sample]);
        assert_eq!(completion_ms(&values), [0.6]);
        let stats = stage_stats(&values);
        assert_eq!(stats.uart_write_async.unwrap().p99_ms, 0.007);
        assert_eq!(stats.device_endpoint_write_to_xfrc.p99_ms, 0.4);
        assert!(parse_usb_completion_line(&line(0, sample), marker, 2, &mut values).is_err());
        assert!(
            parse_usb_completion_line(&format!("{marker}1,invalid"), marker, 2, &mut values)
                .is_err()
        );
        parse_usb_completion_line(
            &line(1, WiredLatencySample::default()),
            marker,
            2,
            &mut values,
        )
        .unwrap();
        assert_eq!(values[1].path, 0);
    }

    #[test]
    fn depth_slopes_and_path_counts_preserve_stream_order() {
        let mut samples = vec![
            WiredLatencySample {
                stages_us: [0; 5],
                depths: [0, 0, 1],
                path: 2,
                uart_write_async_us: WIRED_STAGE_SATURATED,
                ..WiredLatencySample::default()
            };
            8
        ];
        samples[6].depths = [2, 8, 13];
        samples[7].path = 1;
        let stats = stage_stats(&samples);
        assert_eq!(stats.fast_path_samples, 7);
        assert_eq!(stats.runtime_path_samples, 1);
        assert_eq!(stats.device_pending_inputs.first_quarter_p95, 1);
        assert_eq!(stats.device_pending_inputs.last_quarter_p95, 13);
    }

    #[test]
    fn stream_completion_requires_matching_report_count() {
        assert_eq!(
            parse_stream_source(
                "INFO @HIDSHIFT-E2E:STREAM,42,1000,999123,6000,88,115,2,420,4,5",
                42
            )
            .unwrap()
            .0,
            999_123,
        );
        assert!(parse_stream_source("INFO @HIDSHIFT-E2E:STREAM,42,999,999123", 42).is_err());
    }

    #[test]
    fn mouse_stream_gate_requires_all_movement_at_the_requested_rate() {
        let stats = MouseStreamStats {
            requested_interval_us: 1_000,
            requested_reports: 1_000,
            expected_x: 200_000,
            observed_x: 200_000,
            evdev_events: 250,
            source_duration_ms: 1_000.0,
            source_rate_hz: 1_000.0,
            source_timing: SourceTiming::default(),
            linux_delivery_duration_ms: 1_010.0,
            evdev_interarrival: latency_stats(Vec::new()),
            batched_intervals: 0,
            usb_in_complete: latency_stats(vec![0.2; 1_000]),
            stages: stage_stats(&[]),
            usb_in_complete_first_quarter_p95_ms: 0.2,
            usb_in_complete_last_quarter_p95_ms: 0.2,
        };
        assert!(mouse_stream_integrity_passes(&stats));
        assert!(!mouse_stream_integrity_passes(&MouseStreamStats {
            source_rate_hz: 989.9,
            ..stats.clone()
        }));
        assert!(!mouse_stream_integrity_passes(&MouseStreamStats {
            observed_x: 199_999,
            ..stats.clone()
        }));
        assert!(!mouse_stream_integrity_passes(&MouseStreamStats {
            linux_delivery_duration_ms: 1_500.1,
            ..stats.clone()
        }));
        assert!(!mouse_stream_integrity_passes(&MouseStreamStats {
            usb_in_complete_last_quarter_p95_ms: 0.8,
            ..stats.clone()
        }));
        assert!(!mouse_stream_integrity_passes(&MouseStreamStats {
            evdev_interarrival: LatencyStats {
                p95_ms: 5.1,
                ..latency_stats(Vec::new())
            },
            ..stats
        }));
    }
}
