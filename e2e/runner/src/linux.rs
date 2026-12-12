use std::fs;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail, ensure};
use hidshift::e2e::E2eCommand;
use hidshift::ids::HostId;
use serde::Serialize;

use crate::bluetooth::{
    bluetoothctl, discover_hidshift_address, pair_linux_host, power_on_linux_bluetooth,
    wait_linux_link,
};
use crate::cli::Args;
use crate::evdev::{EV_REL, LinuxInputObserver, ObservedInputEvent};
use crate::flash::{DUT_CHIP, build_and_flash_linux, resolve_linux_dut};
use crate::latency::{
    DutInputTimestamps, read_dut_input_timestamp, read_dut_snapshot, sample_phase_delay,
};
use crate::management::{read_management_status, select_ble_host, start_pairing};
use crate::metrics::{
    BaselineComparison, LatencyStats, PerformanceBaseline, ble_game_latency_passes,
    compare_baseline, latency_stats,
};
use crate::report::{TestResult, read_baseline};
use crate::serial::{Harness, Source, open_dut_harness, wait_for_dut_readiness};

const MIN_MOUSE_STREAM_SOURCE_RATE_HZ: f64 = 900.0;
const MOUSE_STREAM_BATCH_INTERVAL_MS: f64 = 0.5;
const TRANSPORT_COUNTER_QUIET_MS: u64 = 250;

#[derive(Debug, Serialize)]
struct LinuxReport {
    schema_version: u8,
    unix_time_seconds: u64,
    dut_port: String,
    tests: Vec<TestResult>,
    keyboard_linux_observed: LatencyStats,
    keyboard_firmware: LatencyStats,
    mouse_linux_observed: LatencyStats,
    mouse_firmware: LatencyStats,
    mouse_stream: LinuxMouseStreamStats,
    stability: LinuxStabilityStats,
    keyboard_baseline_comparison: Option<BaselineComparison>,
    mouse_baseline_comparison: Option<BaselineComparison>,
}

struct LinuxLatencyMeasurement {
    observed: LatencyStats,
    firmware: LatencyStats,
}

#[derive(Debug, Serialize)]
struct LinuxStabilityStats {
    duration_seconds: f64,
    reports_sent: u64,
    reports_received: u64,
    mismatches: u64,
    timeouts: u64,
    last_timeout: Option<String>,
    dut_inputs: u32,
    dut_ble_queued: u32,
    dut_notify_done: u32,
    dut_counter_reset: bool,
}

#[derive(Debug, Serialize)]
struct LinuxMouseStreamStats {
    requested_reports: u16,
    received_events: usize,
    expected_x: i64,
    observed_x: i64,
    firmware_duration_ms: f64,
    firmware_input_rate_hz: f64,
    linux_delivery_duration_ms: f64,
    linux_effective_input_rate_hz: f64,
    evdev_interarrival: LatencyStats,
    batched_events: usize,
}

pub(super) fn run_suite(args: &Args, repo: &Path) -> Result<()> {
    let dut = resolve_linux_dut(args, repo)?;
    println!("DUT   {} ({DUT_CHIP})", dut.display());
    println!("Input Linux BlueZ + evdev");
    if !args.skip_flash {
        build_and_flash_linux(repo, &dut)?;
    }

    let mut harness = open_dut_harness(&dut)?;
    wait_for_dut_readiness(&mut harness, Duration::from_secs(12))?;
    wait_for_usb_inventory_settled(&mut harness, Duration::from_secs(15))?;
    provision_linux_host(&mut harness)?;
    let mut input = LinuxInputObserver::open_bluetooth("HIDShift", Duration::from_secs(15))?;
    input.drain();

    let mut tests = run_linux_functional_tests(&mut harness, &mut input).map_err(|error| {
        let sequence = harness.sequence.wrapping_sub(1);
        for line in harness.lines.try_iter() {
            eprintln!("{:?}: {}", line.source, line.text);
        }
        let snapshot = read_dut_snapshot(&mut harness);
        error.context(format!(
            "Linux functional test failed after DUT command {sequence}. Latest DUT telemetry {snapshot:?}"
        ))
    })?;
    input.drain();
    let (keyboard, mouse) =
        run_linux_latency_tests(&mut harness, &mut input, args.latency_samples)?;
    let mouse_stream = run_linux_mouse_stream_test(&mut harness, &mut input)?;
    let stability = run_linux_stability_test(
        &mut harness,
        &mut input,
        Duration::from_secs(args.stability_seconds),
    )?;

    let baseline = read_baseline(&repo.join(&args.linux_baseline))?;
    let keyboard_baseline_comparison = baseline
        .as_ref()
        .map(|baseline| compare_baseline(&baseline.keyboard, &keyboard.observed));
    let mouse_baseline_comparison = baseline
        .as_ref()
        .map(|baseline| compare_baseline(&baseline.mouse, &mouse.observed));
    if let Some(comparison) = &keyboard_baseline_comparison {
        tests.push(TestResult {
            name: "linux_keyboard_latency_baseline_regression".into(),
            passed: comparison.passed,
            detail: format!(
                "p95 {:.3} ms -> {:.3} ms ({:+.1}%)",
                comparison.baseline_p95_ms, comparison.current_p95_ms, comparison.change_percent
            ),
        });
    }
    if let Some(comparison) = &mouse_baseline_comparison {
        tests.push(TestResult {
            name: "linux_mouse_latency_baseline_regression".into(),
            passed: comparison.passed,
            detail: format!(
                "p95 {:.3} ms -> {:.3} ms ({:+.1}%)",
                comparison.baseline_p95_ms, comparison.current_p95_ms, comparison.change_percent
            ),
        });
    }
    tests.push(TestResult {
        name: "linux_mouse_stream_integrity".into(),
        passed: mouse_stream.observed_x == mouse_stream.expected_x
            && mouse_stream.firmware_input_rate_hz >= MIN_MOUSE_STREAM_SOURCE_RATE_HZ,
        detail: format!(
            "{}/{} evdev events, x={}/{}, source={:.1} Hz, Linux={:.1} reports/s, batched={}",
            mouse_stream.received_events,
            mouse_stream.requested_reports,
            mouse_stream.observed_x,
            mouse_stream.expected_x,
            mouse_stream.firmware_input_rate_hz,
            mouse_stream.linux_effective_input_rate_hz,
            mouse_stream.batched_events
        ),
    });
    // Firmware ingress telemetry counts only injected E2E commands, while BLE
    // transport counters also include reports from physical USB devices.
    tests.push(TestResult {
        name: "linux_short_stability".into(),
        passed: stability.mismatches == 0
            && stability.timeouts == 0
            && !stability.dut_counter_reset
            && stability.dut_inputs == stability.reports_sent as u32
            && stability.dut_ble_queued >= stability.reports_sent as u32
            && stability.dut_notify_done == stability.dut_ble_queued,
        detail: format!(
            "{}/{} events, mismatches={}, timeouts={}, counters={}/{}/{}",
            stability.reports_received,
            stability.reports_sent,
            stability.mismatches,
            stability.timeouts,
            stability.dut_inputs,
            stability.dut_ble_queued,
            stability.dut_notify_done
        ),
    });
    tests.push(TestResult {
        name: "linux_keyboard_firmware_latency".into(),
        passed: ble_game_latency_passes(&keyboard.firmware),
        detail: format!(
            "p50={:.3} ms p95={:.3} ms p99={:.3} ms",
            keyboard.firmware.p50_ms, keyboard.firmware.p95_ms, keyboard.firmware.p99_ms
        ),
    });
    tests.push(TestResult {
        name: "linux_mouse_firmware_latency".into(),
        passed: ble_game_latency_passes(&mouse.firmware),
        detail: format!(
            "p50={:.3} ms p95={:.3} ms p99={:.3} ms",
            mouse.firmware.p50_ms, mouse.firmware.p95_ms, mouse.firmware.p99_ms
        ),
    });

    let report = LinuxReport {
        schema_version: 2,
        unix_time_seconds: SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs(),
        dut_port: dut.display().to_string(),
        tests,
        keyboard_linux_observed: keyboard.observed,
        keyboard_firmware: keyboard.firmware,
        mouse_linux_observed: mouse.observed,
        mouse_firmware: mouse.firmware,
        mouse_stream,
        stability,
        keyboard_baseline_comparison,
        mouse_baseline_comparison,
    };
    let results_dir = repo.join(&args.results_dir);
    fs::create_dir_all(&results_dir)?;
    let result_path = results_dir.join(format!("{}-linux.json", report.unix_time_seconds));
    fs::write(&result_path, serde_json::to_vec_pretty(&report)?)?;
    if args.write_linux_baseline {
        let baseline_path = repo.join(&args.linux_baseline);
        if let Some(parent) = baseline_path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(
            &baseline_path,
            serde_json::to_vec_pretty(&PerformanceBaseline {
                schema_version: 2,
                metric: "linux_uart_injection_to_evdev".into(),
                keyboard: report.keyboard_linux_observed.clone(),
                mouse: report.mouse_linux_observed.clone(),
            })?,
        )?;
    }
    println!("\n{}", serde_json::to_string_pretty(&report)?);
    println!("result: {}", result_path.display());
    ensure!(
        report.tests.iter().all(|test| test.passed),
        "one or more Linux E2E tests failed"
    );
    Ok(())
}

fn provision_linux_host(harness: &mut Harness) -> Result<()> {
    power_on_linux_bluetooth()?;
    let status = read_management_status(harness)?;
    if !status.hosts[0].bonded {
        start_pairing(harness, HostId(1))?;
    }
    println!("provisioning: LinuxAdvertising");
    let address = discover_hidshift_address()?;
    if !status.hosts[0].bonded {
        println!("provisioning: LinuxPair");
        pair_linux_host(&address, || start_pairing(harness, HostId(1)))?;
        wait_for_host_bond(harness, HostId(1), Duration::from_secs(15))?;
    }
    bluetoothctl(&["trust", &address], 10)?;
    println!("provisioning: LinuxLink");
    wait_linux_link(&address, Duration::from_secs(60))?;
    select_ble_host(harness, HostId(1))?;
    thread::sleep(Duration::from_secs(2));
    let status = read_management_status(harness)?;
    ensure!(
        status.hosts[0].connected
            && status.hosts[0].encrypted
            && status.active_host == Some(HostId(1)),
        "Linux host did not become the active encrypted session"
    );
    Ok(())
}

fn wait_for_usb_inventory_settled(harness: &mut Harness, timeout: Duration) -> Result<()> {
    let deadline = Instant::now() + timeout;
    let mut previous = None;
    let mut stable_samples = 0;
    while Instant::now() < deadline {
        let status = read_management_status(harness)?;
        let current = (
            status.usb.device_count,
            status.usb.interface_count,
            status.usb.keyboard_count,
        );
        if current.0 > 0 && current.1 > 0 && Some(current) == previous {
            stable_samples += 1;
            if stable_samples >= 3 {
                return Ok(());
            }
        } else {
            stable_samples = 0;
        }
        previous = Some(current);
        thread::sleep(Duration::from_millis(500));
    }
    bail!("DUT USB inventory did not settle before Linux pairing")
}

fn wait_for_host_bond(harness: &mut Harness, host_id: HostId, timeout: Duration) -> Result<()> {
    let deadline = Instant::now() + timeout;
    let index = usize::from(host_id.0 - 1);
    while Instant::now() < deadline {
        let status = read_management_status(harness)?;
        if status.hosts[index].bonded {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(500));
    }
    bail!("DUT did not persist the Linux host bond")
}

const EV_KEY: u16 = 1;
const KEY_A: u16 = 30;
const KEY_B: u16 = 48;
const KEY_C: u16 = 46;
const KEY_D: u16 = 32;
const KEY_E: u16 = 18;
const KEY_F: u16 = 33;
const KEY_LEFT_SHIFT: u16 = 42;
const KEY_VOLUME_UP: u16 = 115;
const BTN_LEFT: u16 = 272;
const BTN_RIGHT: u16 = 273;
const REL_X: u16 = 0;
const REL_Y: u16 = 1;
const REL_HWHEEL: u16 = 6;
const REL_WHEEL: u16 = 8;

fn run_linux_functional_tests(
    harness: &mut Harness,
    input: &mut LinuxInputObserver,
) -> Result<Vec<TestResult>> {
    harness.send(E2eCommand::ReleaseAll)?;
    thread::sleep(Duration::from_millis(100));
    input.drain();
    let mut tests = Vec::new();

    harness.send(E2eCommand::Keyboard {
        modifiers: 0,
        keys: [4, 0, 0, 0, 0, 0],
    })?;
    input.wait_for(EV_KEY, KEY_A, 1, Duration::from_secs(2))?;
    harness.send(E2eCommand::ReleaseAll)?;
    input.wait_for(EV_KEY, KEY_A, 0, Duration::from_secs(2))?;
    tests.push(TestResult {
        name: "linux_keyboard_press_release".into(),
        passed: true,
        detail: "KEY_A press/release reached evdev".into(),
    });

    input.drain();
    harness.send(E2eCommand::Keyboard {
        modifiers: 0x02,
        keys: [4, 5, 6, 7, 8, 9],
    })?;
    let six_key_press = [
        (EV_KEY, KEY_LEFT_SHIFT, 1),
        (EV_KEY, KEY_A, 1),
        (EV_KEY, KEY_B, 1),
        (EV_KEY, KEY_C, 1),
        (EV_KEY, KEY_D, 1),
        (EV_KEY, KEY_E, 1),
        (EV_KEY, KEY_F, 1),
    ];
    input.wait_for_all(&six_key_press, Duration::from_secs(2))?;
    harness.send(E2eCommand::ReleaseAll)?;
    let six_key_release = six_key_press.map(|(event_type, code, _)| (event_type, code, 0));
    input.wait_for_all(&six_key_release, Duration::from_secs(2))?;
    tests.push(TestResult {
        name: "linux_keyboard_modifier_6kro".into(),
        passed: true,
        detail: "Left Shift + A-F press/release reached evdev".into(),
    });

    input.drain();
    harness.send(E2eCommand::Mouse {
        buttons: 3,
        x: 10,
        y: -7,
        wheel: 2,
        pan: -1,
    })?;
    input.wait_for_all(
        &[
            (EV_KEY, BTN_LEFT, 1),
            (EV_KEY, BTN_RIGHT, 1),
            (EV_REL, REL_X, 10),
            (EV_REL, REL_Y, -7),
            (EV_REL, REL_WHEEL, 2),
            (EV_REL, REL_HWHEEL, -1),
        ],
        Duration::from_secs(2),
    )?;
    harness.send(E2eCommand::ReleaseAll)?;
    input.wait_for_all(
        &[(EV_KEY, BTN_LEFT, 0), (EV_KEY, BTN_RIGHT, 0)],
        Duration::from_secs(2),
    )?;
    tests.push(TestResult {
        name: "linux_mouse".into(),
        passed: true,
        detail: "buttons, X/Y, wheel and pan reached evdev".into(),
    });

    input.drain();
    harness.send(E2eCommand::Consumer { usage: 0x00e9 })?;
    input.wait_for(EV_KEY, KEY_VOLUME_UP, 1, Duration::from_secs(2))?;
    harness.send(E2eCommand::ReleaseAll)?;
    input.wait_for(EV_KEY, KEY_VOLUME_UP, 0, Duration::from_secs(2))?;
    tests.push(TestResult {
        name: "linux_consumer".into(),
        passed: true,
        detail: "Volume Up press/release reached evdev".into(),
    });
    Ok(tests)
}

fn run_linux_latency_tests(
    harness: &mut Harness,
    input: &mut LinuxInputObserver,
    samples: usize,
) -> Result<(LinuxLatencyMeasurement, LinuxLatencyMeasurement)> {
    ensure!(samples > 0, "--latency-samples must be positive");
    let mut keyboard_observed = Vec::with_capacity(samples * 2);
    let mut keyboard_firmware = Vec::with_capacity(samples * 2);
    let mut mouse_observed = Vec::with_capacity(samples);
    let mut mouse_firmware = Vec::with_capacity(samples);
    input.drain();
    for index in 0..samples {
        thread::sleep(sample_phase_delay(index * 3));
        let (sequence, started) = harness.send(E2eCommand::Keyboard {
            modifiers: 0,
            keys: [4, 0, 0, 0, 0, 0],
        })?;
        let event = input.wait_for(EV_KEY, KEY_A, 1, Duration::from_secs(2))?;
        record_linux_latency(
            harness,
            sequence,
            started,
            event,
            &mut keyboard_observed,
            &mut keyboard_firmware,
        )?;

        thread::sleep(sample_phase_delay(index * 3 + 1));
        let (sequence, started) = harness.send(E2eCommand::Keyboard {
            modifiers: 0,
            keys: [0; 6],
        })?;
        let event = input.wait_for(EV_KEY, KEY_A, 0, Duration::from_secs(2))?;
        record_linux_latency(
            harness,
            sequence,
            started,
            event,
            &mut keyboard_observed,
            &mut keyboard_firmware,
        )?;

        let x = if index % 2 == 0 { 1 } else { -1 };
        thread::sleep(sample_phase_delay(index * 3 + 2));
        let (sequence, started) = harness.send(E2eCommand::Mouse {
            buttons: 0,
            x,
            y: 0,
            wheel: 0,
            pan: 0,
        })?;
        let event = input.wait_for(EV_REL, REL_X, i32::from(x), Duration::from_secs(2))?;
        record_linux_latency(
            harness,
            sequence,
            started,
            event,
            &mut mouse_observed,
            &mut mouse_firmware,
        )?;
    }
    Ok((
        LinuxLatencyMeasurement {
            observed: latency_stats(keyboard_observed),
            firmware: latency_stats(keyboard_firmware),
        },
        LinuxLatencyMeasurement {
            observed: latency_stats(mouse_observed),
            firmware: latency_stats(mouse_firmware),
        },
    ))
}

fn record_linux_latency(
    harness: &mut Harness,
    sequence: u32,
    started: Instant,
    event: ObservedInputEvent,
    observed: &mut Vec<f64>,
    firmware: &mut Vec<f64>,
) -> Result<()> {
    observed.push(event.received.duration_since(started).as_secs_f64() * 1_000.0);
    firmware.push(firmware_latency_ms(read_dut_input_timestamp(
        harness, sequence,
    )?)?);
    Ok(())
}

fn run_linux_mouse_stream_test(
    harness: &mut Harness,
    input: &mut LinuxInputObserver,
) -> Result<LinuxMouseStreamStats> {
    const REPORTS: u16 = 1_000;
    const INTERVAL_US: u16 = 1_000;
    const X_PER_REPORT: i16 = 200;

    input.drain();
    let expected_x = i64::from(REPORTS) * i64::from(X_PER_REPORT);
    let started = Instant::now();
    let (sequence, _) = harness.send(E2eCommand::MouseStream {
        reports: REPORTS,
        interval_us: INTERVAL_US,
        x: X_PER_REPORT,
        y: 0,
    })?;
    let events = input.collect_relative_sum(REL_X, expected_x, Duration::from_secs(10))?;
    let linux_delivery_duration_ms = started.elapsed().as_secs_f64() * 1_000.0;
    let marker = format!("@HIDSHIFT-E2E:STREAM,{sequence},");
    let completion = harness.wait_marker(Source::Dut, &marker, Duration::from_secs(5))?;
    let firmware_duration_us = parse_mouse_stream_completion(&completion.text, sequence, REPORTS)?;
    let interarrival = events
        .windows(2)
        .map(|pair| (pair[1].kernel_time_us - pair[0].kernel_time_us).max(0) as f64 / 1_000.0)
        .collect::<Vec<_>>();
    let batched_events = interarrival
        .iter()
        .filter(|duration| **duration < MOUSE_STREAM_BATCH_INTERVAL_MS)
        .count();
    let observed_x = events.iter().map(|event| i64::from(event.value)).sum();
    let firmware_duration_ms = firmware_duration_us as f64 / 1_000.0;
    Ok(LinuxMouseStreamStats {
        requested_reports: REPORTS,
        received_events: events.len(),
        expected_x,
        observed_x,
        firmware_duration_ms,
        firmware_input_rate_hz: f64::from(REPORTS) * 1_000_000.0 / firmware_duration_us as f64,
        linux_delivery_duration_ms,
        linux_effective_input_rate_hz: f64::from(REPORTS) * 1_000.0 / linux_delivery_duration_ms,
        evdev_interarrival: latency_stats(interarrival),
        batched_events,
    })
}

fn parse_mouse_stream_completion(line: &str, sequence: u32, expected_reports: u16) -> Result<u64> {
    let marker = format!("@HIDSHIFT-E2E:STREAM,{sequence},");
    let body = line
        .split_once(&marker)
        .map(|(_, body)| body)
        .context("DUT mouse stream completion did not match its sequence")?;
    let mut fields = body.trim().split(',');
    let reports = fields
        .next()
        .context("DUT mouse stream completion omitted report count")?
        .parse::<u16>()?;
    ensure!(
        reports == expected_reports,
        "DUT mouse stream completed {reports}/{expected_reports} reports"
    );
    let duration_us = fields
        .next()
        .context("DUT mouse stream completion omitted duration")?
        .parse::<u64>()?;
    ensure!(duration_us > 0, "DUT mouse stream duration was zero");
    ensure!(
        fields.next().is_none(),
        "DUT mouse stream completion had trailing fields"
    );
    Ok(duration_us)
}

fn run_linux_stability_test(
    harness: &mut Harness,
    input: &mut LinuxInputObserver,
    duration: Duration,
) -> Result<LinuxStabilityStats> {
    input.drain();
    let started = Instant::now();
    let dut_before = read_settled_dut_snapshot(harness, Duration::from_secs(3))?;
    let mut sent = 0u64;
    let mut received = 0u64;
    let mut timeouts = 0u64;
    let mut last_timeout = None;
    let mut index = 0u64;
    while started.elapsed() < duration {
        let (usage, code) = if index.is_multiple_of(2) {
            (4, KEY_A)
        } else {
            (5, KEY_B)
        };
        index += 1;
        for (keys, value) in [([usage, 0, 0, 0, 0, 0], 1), ([0; 6], 0)] {
            harness.send(E2eCommand::Keyboard { modifiers: 0, keys })?;
            sent += 1;
            match input.wait_for(EV_KEY, code, value, Duration::from_millis(500)) {
                Ok(_) => received += 1,
                Err(error) => {
                    timeouts += 1;
                    last_timeout = Some(error.to_string());
                }
            }
        }
    }
    let dut_after = read_settled_dut_snapshot(harness, Duration::from_secs(3))?;
    let dut_counter_reset = dut_after.input_count < dut_before.input_count
        || dut_after.ble_queued_count < dut_before.ble_queued_count
        || dut_after.notify_done_count < dut_before.notify_done_count;
    Ok(LinuxStabilityStats {
        duration_seconds: started.elapsed().as_secs_f64(),
        reports_sent: sent,
        reports_received: received,
        mismatches: sent.saturating_sub(received + timeouts),
        timeouts,
        last_timeout,
        dut_inputs: dut_after.input_count.saturating_sub(dut_before.input_count),
        dut_ble_queued: dut_after
            .ble_queued_count
            .saturating_sub(dut_before.ble_queued_count),
        dut_notify_done: dut_after
            .notify_done_count
            .saturating_sub(dut_before.notify_done_count),
        dut_counter_reset,
    })
}

fn read_settled_dut_snapshot(
    harness: &mut Harness,
    timeout: Duration,
) -> Result<DutInputTimestamps> {
    let deadline = Instant::now() + timeout;
    let mut previous = read_dut_snapshot(harness)?;
    let mut stable_since = Instant::now();
    loop {
        thread::sleep(Duration::from_millis(20));
        let current = read_dut_snapshot(harness)?;
        if current.input_count == previous.input_count
            && current.ble_queued_count == previous.ble_queued_count
            && current.notify_done_count == previous.notify_done_count
        {
            if stable_since.elapsed() >= Duration::from_millis(TRANSPORT_COUNTER_QUIET_MS) {
                return Ok(current);
            }
        } else {
            stable_since = Instant::now();
        }
        ensure!(
            Instant::now() < deadline,
            "DUT transport counters did not settle"
        );
        previous = current;
    }
}

fn firmware_latency_ms(timestamps: DutInputTimestamps) -> Result<f64> {
    ensure!(
        timestamps.ingress_us <= timestamps.hci_submit_us,
        "DUT HCI submit precedes ingress"
    );
    Ok((timestamps.hci_submit_us - timestamps.ingress_us) as f64 / 1_000.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::latency::parse_dut_input_timestamp;

    #[test]
    fn firmware_latency_uses_one_dut_clock() {
        let timestamps = parse_dut_input_timestamp(
            "@HIDSHIFT-E2E:STAMP,43,42,1000,1050,1060,1065,1070,1080,1090,7,6,5,1,7500,0,2000,2,2,1,1,3250,1091,1093",
        )
        .unwrap();

        assert_eq!(firmware_latency_ms(timestamps).unwrap(), 2.25);
    }

    #[test]
    fn mouse_stream_completion_uses_matching_sequence_and_duration() {
        assert_eq!(
            parse_mouse_stream_completion("INFO - @HIDSHIFT-E2E:STREAM,42,1000,1234567", 42, 1000,)
                .unwrap(),
            1_234_567
        );
        assert!(
            parse_mouse_stream_completion("INFO - @HIDSHIFT-E2E:STREAM,41,1000,1234567", 42, 1000,)
                .is_err()
        );
        assert!(
            parse_mouse_stream_completion("INFO - @HIDSHIFT-E2E:STREAM,42,999,1234567", 42, 1000,)
                .is_err()
        );
    }
}
