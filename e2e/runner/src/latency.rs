use std::io::Write;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use hidshift::e2e::E2eCommand;
use serde::Serialize;

use crate::metrics::{LatencyStats, latency_stats};
use crate::probe::{parse_probe_clock_response, parse_probe_notification};
use crate::serial::{Harness, SerialLine, Source};

#[derive(Clone, Debug, Serialize)]
pub(super) struct PipelineLatencyStats {
    ingress_to_runtime: LatencyStats,
    runtime_processing: LatencyStats,
    runtime_queueing: LatencyStats,
    ble_queue_to_receive: LatencyStats,
    ble_dispatch: LatencyStats,
    notify_call: LatencyStats,
    notify_done_to_hci_dequeue: LatencyStats,
    hci_dequeue_to_credit: LatencyStats,
    hci_credit_to_submit: LatencyStats,
    notify_done_to_hci_submit: LatencyStats,
    hci_submit_to_probe: LatencyStats,
    notify_done_to_probe: LatencyStats,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
struct BleLinkTelemetry {
    connected: bool,
    connection_interval_us: u32,
    peripheral_latency: u16,
    supervision_timeout_ms: u32,
    tx_phy: u8,
    rx_phy: u8,
    parameter_updates: u32,
    phy_updates: u32,
}

pub(super) struct LatencyMeasurement {
    pub(super) end_to_end: LatencyStats,
    pub(super) host_observed: LatencyStats,
    pub(super) pipeline: PipelineLatencyStats,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct DutInputTimestamps {
    query_sequence: u32,
    input_sequence: u32,
    pub(super) ingress_us: u64,
    runtime_us: u64,
    runtime_dispatch_us: u64,
    ble_queued_us: u64,
    ble_receive_us: u64,
    notify_start_us: u64,
    notify_done_us: u64,
    pub(super) hci_submit_us: u64,
    hci_dequeue_us: u64,
    hci_credit_us: u64,
    pub(super) input_count: u32,
    pub(super) ble_queued_count: u32,
    pub(super) notify_done_count: u32,
    ble_link: BleLinkTelemetry,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct DeviceClockSync {
    host_anchor: Instant,
    probe_anchor_us: u64,
    pub(super) round_trip: Duration,
}

struct LatencySamples {
    synchronized: Vec<f64>,
    observed: Vec<f64>,
    ingress_to_runtime: Vec<f64>,
    runtime_processing: Vec<f64>,
    runtime_queueing: Vec<f64>,
    runtime_to_ble: Vec<f64>,
    ble_dispatch: Vec<f64>,
    notify_call: Vec<f64>,
    notify_done_to_hci_dequeue: Vec<f64>,
    hci_dequeue_to_credit: Vec<f64>,
    hci_credit_to_submit: Vec<f64>,
    notify_done_to_hci_submit: Vec<f64>,
    hci_submit_to_probe: Vec<f64>,
    notify_to_probe: Vec<f64>,
}

impl LatencySamples {
    fn with_capacity(capacity: usize) -> Self {
        Self {
            synchronized: Vec::with_capacity(capacity),
            observed: Vec::with_capacity(capacity),
            ingress_to_runtime: Vec::with_capacity(capacity),
            runtime_processing: Vec::with_capacity(capacity),
            runtime_queueing: Vec::with_capacity(capacity),
            runtime_to_ble: Vec::with_capacity(capacity),
            ble_dispatch: Vec::with_capacity(capacity),
            notify_call: Vec::with_capacity(capacity),
            notify_done_to_hci_dequeue: Vec::with_capacity(capacity),
            hci_dequeue_to_credit: Vec::with_capacity(capacity),
            hci_credit_to_submit: Vec::with_capacity(capacity),
            notify_done_to_hci_submit: Vec::with_capacity(capacity),
            hci_submit_to_probe: Vec::with_capacity(capacity),
            notify_to_probe: Vec::with_capacity(capacity),
        }
    }

    fn finish(self) -> LatencyMeasurement {
        LatencyMeasurement {
            end_to_end: latency_stats(self.synchronized),
            host_observed: latency_stats(self.observed),
            pipeline: PipelineLatencyStats {
                ingress_to_runtime: latency_stats(self.ingress_to_runtime),
                runtime_processing: latency_stats(self.runtime_processing),
                runtime_queueing: latency_stats(self.runtime_queueing),
                ble_queue_to_receive: latency_stats(self.runtime_to_ble),
                ble_dispatch: latency_stats(self.ble_dispatch),
                notify_call: latency_stats(self.notify_call),
                notify_done_to_hci_dequeue: latency_stats(self.notify_done_to_hci_dequeue),
                hci_dequeue_to_credit: latency_stats(self.hci_dequeue_to_credit),
                hci_credit_to_submit: latency_stats(self.hci_credit_to_submit),
                notify_done_to_hci_submit: latency_stats(self.notify_done_to_hci_submit),
                hci_submit_to_probe: latency_stats(self.hci_submit_to_probe),
                notify_done_to_probe: latency_stats(self.notify_to_probe),
            },
        }
    }
}

pub(super) fn run_latency_tests(
    harness: &mut Harness,
    samples: usize,
    probe_clock_sync: DeviceClockSync,
    dut_clock_sync: DeviceClockSync,
) -> Result<(LatencyMeasurement, LatencyMeasurement)> {
    ensure!(samples > 0, "--latency-samples must be positive");
    let mut keyboard_values = LatencySamples::with_capacity(samples * 2);
    let mut mouse_values = LatencySamples::with_capacity(samples);
    for index in 0..samples {
        let key = 4 + (index % 100) as u8;
        thread::sleep(sample_phase_delay(index * 3));
        let (input_sequence, started) = harness.send(E2eCommand::Keyboard {
            modifiers: 0,
            keys: [key, 0, 0, 0, 0, 0],
        })?;
        let line = harness.await_notification(
            "keyboard",
            &[0, 0, key, 0, 0, 0, 0, 0],
            Duration::from_secs(2),
        )?;
        let dut_timestamps = read_dut_input_timestamp(harness, input_sequence)?;
        record_latency_sample(
            &line,
            started,
            probe_clock_sync,
            dut_clock_sync,
            dut_timestamps,
            &mut keyboard_values,
        )?;

        thread::sleep(sample_phase_delay(index * 3 + 1));
        let (input_sequence, started) = harness.send(E2eCommand::Keyboard {
            modifiers: 0,
            keys: [0; 6],
        })?;
        let line = harness.await_notification("keyboard", &[0; 8], Duration::from_secs(2))?;
        let dut_timestamps = read_dut_input_timestamp(harness, input_sequence)?;
        record_latency_sample(
            &line,
            started,
            probe_clock_sync,
            dut_clock_sync,
            dut_timestamps,
            &mut keyboard_values,
        )?;

        let x = if index % 2 == 0 { 1 } else { -1 };
        thread::sleep(sample_phase_delay(index * 3 + 2));
        let (input_sequence, started) = harness.send(E2eCommand::Mouse {
            buttons: 0,
            x,
            y: 0,
            wheel: 0,
            pan: 0,
        })?;
        let expected_x = x.to_le_bytes();
        let line = match harness.await_notification(
            "mouse",
            &[0, expected_x[0], expected_x[1], 0, 0, 0, 0],
            Duration::from_secs(2),
        ) {
            Ok(line) => line,
            Err(error) => {
                let telemetry = read_dut_input_timestamp(harness, input_sequence);
                bail!("{error}; DUT telemetry after mouse timeout: {telemetry:?}")
            }
        };
        let dut_timestamps = read_dut_input_timestamp(harness, input_sequence)?;
        record_latency_sample(
            &line,
            started,
            probe_clock_sync,
            dut_clock_sync,
            dut_timestamps,
            &mut mouse_values,
        )?;
    }
    Ok((keyboard_values.finish(), mouse_values.finish()))
}

/// Prevent the lockstep harness from repeatedly injecting at the same point
/// in the 7.5 ms BLE connection interval. Without this, the probe UART return
/// time phase-locks every sample just after an event and measures a synthetic
/// two-event worst case rather than normal asynchronous HID traffic.
pub(super) fn sample_phase_delay(index: usize) -> Duration {
    Duration::from_micros(((index as u64 * 2_713) % 7_500) + 137)
}

fn record_latency_sample(
    line: &SerialLine,
    started: Instant,
    probe_clock_sync: DeviceClockSync,
    dut_clock_sync: DeviceClockSync,
    dut: DutInputTimestamps,
    samples: &mut LatencySamples,
) -> Result<()> {
    ensure!(
        dut.ingress_us <= dut.runtime_us
            && dut.runtime_us <= dut.runtime_dispatch_us
            && dut.runtime_dispatch_us <= dut.ble_queued_us
            && dut.ble_queued_us <= dut.ble_receive_us
            && dut.ble_receive_us <= dut.notify_start_us
            && dut.notify_start_us <= dut.notify_done_us
            && dut.notify_done_us <= dut.hci_dequeue_us
            && dut.hci_dequeue_us <= dut.hci_credit_us
            && dut.hci_credit_us <= dut.hci_submit_us
            && dut.notify_done_us <= dut.hci_submit_us,
        "DUT pipeline timestamps are incomplete or unordered: {dut:?}"
    );
    let notification = parse_probe_notification(&line.text)
        .context("matched probe notification could not be decoded")?;
    let probe_received = probe_clock_sync
        .host_time(notification.probe_us)
        .context("probe clock timestamp is out of range")?;
    let dut_ingress = dut_clock_sync
        .host_time(dut.ingress_us)
        .context("DUT clock timestamp is out of range")?;
    let dut_notify_done = dut_clock_sync
        .host_time(dut.notify_done_us)
        .context("DUT notify completion timestamp is out of range")?;
    let dut_hci_submit = dut_clock_sync
        .host_time(dut.hci_submit_us)
        .context("DUT HCI submit timestamp is out of range")?;
    let cross_device_uncertainty = probe_clock_sync.round_trip / 2 + dut_clock_sync.round_trip / 2;
    let synchronized = duration_between_synchronized_devices(
        probe_received,
        dut_ingress,
        cross_device_uncertainty,
    )
    .context("cross-device clock synchronization exceeded its uncertainty")?;
    samples
        .synchronized
        .push(synchronized.as_secs_f64() * 1_000.0);
    samples
        .observed
        .push(line.received.duration_since(started).as_secs_f64() * 1_000.0);
    samples
        .ingress_to_runtime
        .push((dut.runtime_us - dut.ingress_us) as f64 / 1_000.0);
    samples
        .runtime_processing
        .push((dut.runtime_dispatch_us - dut.runtime_us) as f64 / 1_000.0);
    samples
        .runtime_queueing
        .push((dut.ble_queued_us - dut.runtime_dispatch_us) as f64 / 1_000.0);
    samples
        .runtime_to_ble
        .push((dut.ble_receive_us - dut.ble_queued_us) as f64 / 1_000.0);
    samples
        .ble_dispatch
        .push((dut.notify_start_us - dut.ble_receive_us) as f64 / 1_000.0);
    samples
        .notify_call
        .push((dut.notify_done_us - dut.notify_start_us) as f64 / 1_000.0);
    samples
        .notify_done_to_hci_dequeue
        .push((dut.hci_dequeue_us - dut.notify_done_us) as f64 / 1_000.0);
    samples
        .hci_dequeue_to_credit
        .push((dut.hci_credit_us - dut.hci_dequeue_us) as f64 / 1_000.0);
    samples
        .hci_credit_to_submit
        .push((dut.hci_submit_us - dut.hci_credit_us) as f64 / 1_000.0);
    samples
        .notify_done_to_hci_submit
        .push((dut.hci_submit_us - dut.notify_done_us) as f64 / 1_000.0);
    samples.hci_submit_to_probe.push(
        duration_between_synchronized_devices(
            probe_received,
            dut_hci_submit,
            cross_device_uncertainty,
        )
        .context("BLE HCI-submit-to-probe latency exceeded clock uncertainty")?
        .as_secs_f64()
            * 1_000.0,
    );
    samples.notify_to_probe.push(
        duration_between_synchronized_devices(
            probe_received,
            dut_notify_done,
            cross_device_uncertainty,
        )
        .context("BLE notify-done-to-probe latency exceeded clock uncertainty")?
        .as_secs_f64()
            * 1_000.0,
    );
    Ok(())
}

pub(super) fn synchronize_probe_clock(
    harness: &mut Harness,
    samples: usize,
) -> Result<DeviceClockSync> {
    ensure!(
        samples > 0,
        "clock synchronization needs at least one sample"
    );
    let mut best = None;
    for sequence in 0..samples as u32 {
        let started = Instant::now();
        let writer = harness
            .probe_writer
            .as_mut()
            .context("probe clock synchronization requires a Probe serial port")?;
        writeln!(writer, "@T:{sequence:08x}")?;
        writer.flush()?;
        let deadline = Instant::now() + Duration::from_secs(1);
        let response = loop {
            let remaining = deadline
                .checked_duration_since(Instant::now())
                .context("probe clock response timed out")?;
            let line = harness.lines.recv_timeout(remaining)?;
            if line.source == Source::Probe
                && let Some((received_sequence, probe_us)) = parse_probe_clock_response(&line.text)
                && received_sequence == sequence
            {
                break (line.received, probe_us);
            }
        };
        let round_trip = response.0.duration_since(started);
        let candidate = DeviceClockSync {
            host_anchor: started + round_trip / 2,
            probe_anchor_us: response.1,
            round_trip,
        };
        if best.is_none_or(|current: DeviceClockSync| round_trip < current.round_trip) {
            best = Some(candidate);
        }
        thread::sleep(Duration::from_millis(5));
    }
    best.context("probe clock synchronization produced no samples")
}

pub(super) fn synchronize_dut_clock(
    harness: &mut Harness,
    samples: usize,
) -> Result<DeviceClockSync> {
    ensure!(
        samples > 0,
        "DUT clock synchronization needs at least one sample"
    );
    let mut best = None;
    for _ in 0..samples {
        let (sequence, started) = harness.send(E2eCommand::Hello)?;
        let line = harness.wait_dut_sequence("QUEUED", sequence, Duration::from_secs(1))?;
        let (_, dut_us) = parse_dut_queued_timestamp(&line.text)
            .context("invalid DUT clock synchronization response")?;
        let round_trip = line.received.duration_since(started);
        let candidate = DeviceClockSync {
            host_anchor: started + round_trip / 2,
            probe_anchor_us: dut_us,
            round_trip,
        };
        if best.is_none_or(|current: DeviceClockSync| round_trip < current.round_trip) {
            best = Some(candidate);
        }
        thread::sleep(Duration::from_millis(5));
    }
    best.context("DUT clock synchronization produced no samples")
}

pub(super) fn read_dut_input_timestamp(
    harness: &mut Harness,
    expected_sequence: u32,
) -> Result<DutInputTimestamps> {
    let timestamps = read_dut_snapshot(harness)?;
    ensure!(
        timestamps.input_sequence == expected_sequence,
        "DUT timestamp sequence mismatch: expected {expected_sequence}, got {}",
        timestamps.input_sequence
    );
    Ok(timestamps)
}

pub(super) fn read_dut_snapshot(harness: &mut Harness) -> Result<DutInputTimestamps> {
    let (query_sequence, _) = harness.send(E2eCommand::ReadTimestamp { target_sequence: 0 })?;
    let line = harness.wait_dut_sequence("STAMP", query_sequence, Duration::from_secs(1))?;
    parse_dut_input_timestamp(&line.text).context("invalid DUT input timestamp response")
}

fn parse_dut_queued_timestamp(line: &str) -> Option<(u32, u64)> {
    let body = line.split_once("@HIDSHIFT-E2E:QUEUED,")?.1;
    let mut fields = body.split(',');
    Some((fields.next()?.parse().ok()?, fields.next()?.parse().ok()?))
}

pub(super) fn parse_dut_input_timestamp(line: &str) -> Option<DutInputTimestamps> {
    let body = line.split_once("@HIDSHIFT-E2E:STAMP,")?.1;
    let mut fields = body.split(',');
    let timestamps = DutInputTimestamps {
        query_sequence: fields.next()?.parse().ok()?,
        input_sequence: fields.next()?.parse().ok()?,
        ingress_us: fields.next()?.parse().ok()?,
        runtime_us: fields.next()?.parse().ok()?,
        runtime_dispatch_us: fields.next()?.parse().ok()?,
        ble_queued_us: fields.next()?.parse().ok()?,
        ble_receive_us: fields.next()?.parse().ok()?,
        notify_start_us: fields.next()?.parse().ok()?,
        notify_done_us: fields.next()?.parse().ok()?,
        input_count: fields.next()?.parse().ok()?,
        ble_queued_count: fields.next()?.parse().ok()?,
        notify_done_count: fields.next()?.parse().ok()?,
        ble_link: BleLinkTelemetry {
            connected: match fields.next()? {
                "0" => false,
                "1" => true,
                _ => return None,
            },
            connection_interval_us: fields.next()?.parse().ok()?,
            peripheral_latency: fields.next()?.parse().ok()?,
            supervision_timeout_ms: fields.next()?.parse().ok()?,
            tx_phy: fields.next()?.parse().ok()?,
            rx_phy: fields.next()?.parse().ok()?,
            parameter_updates: fields.next()?.parse().ok()?,
            phy_updates: fields.next()?.parse().ok()?,
        },
        hci_submit_us: fields.next()?.parse().ok()?,
        hci_dequeue_us: fields.next()?.parse().ok()?,
        hci_credit_us: fields.next()?.parse().ok()?,
    };
    fields.next().is_none().then_some(timestamps)
}

impl DeviceClockSync {
    fn host_time(self, probe_us: u64) -> Option<Instant> {
        if probe_us >= self.probe_anchor_us {
            self.host_anchor
                .checked_add(Duration::from_micros(probe_us - self.probe_anchor_us))
        } else {
            self.host_anchor
                .checked_sub(Duration::from_micros(self.probe_anchor_us - probe_us))
        }
    }
}

fn duration_between_synchronized_devices(
    later: Instant,
    earlier: Instant,
    uncertainty: Duration,
) -> Option<Duration> {
    if let Some(duration) = later.checked_duration_since(earlier) {
        return Some(duration);
    }
    let apparent_lead = earlier.checked_duration_since(later)?;
    (apparent_lead <= uncertainty).then_some(Duration::ZERO)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_clock_parser_and_mapping_use_probe_receive_time() {
        assert_eq!(
            parse_probe_clock_response("@T:0000002a:000000000001e240"),
            Some((42, 123456))
        );
        let host_anchor = Instant::now();
        let sync = DeviceClockSync {
            host_anchor,
            probe_anchor_us: 1_000_000,
            round_trip: Duration::from_millis(2),
        };
        assert_eq!(
            sync.host_time(1_007_500),
            Some(host_anchor + Duration::from_micros(7_500))
        );
        assert_eq!(
            sync.host_time(999_000),
            Some(host_anchor - Duration::from_millis(1))
        );
    }

    #[test]
    fn cross_device_duration_clamps_only_bounded_clock_error() {
        let anchor = Instant::now();
        assert_eq!(
            duration_between_synchronized_devices(
                anchor + Duration::from_millis(2),
                anchor,
                Duration::from_millis(1),
            ),
            Some(Duration::from_millis(2))
        );
        assert_eq!(
            duration_between_synchronized_devices(
                anchor,
                anchor + Duration::from_micros(100),
                Duration::from_millis(1),
            ),
            Some(Duration::ZERO)
        );
        assert_eq!(
            duration_between_synchronized_devices(
                anchor,
                anchor + Duration::from_millis(2),
                Duration::from_millis(1),
            ),
            None
        );
    }

    #[test]
    fn interleaved_keyboard_and_mouse_each_span_the_connection_interval() {
        for offset in 0..3 {
            let delays = (0..200)
                .map(|index| sample_phase_delay(index * 3 + offset).as_micros())
                .collect::<Vec<_>>();
            assert!(delays.iter().all(|delay| (137..7_637).contains(delay)));
            assert!(delays.iter().copied().min().unwrap() < 1_000);
            assert!(delays.iter().copied().max().unwrap() > 7_000);
        }
    }

    #[test]
    fn dut_timestamp_parsers_accept_logger_prefixes() {
        assert_eq!(
            parse_dut_queued_timestamp("INFO - @HIDSHIFT-E2E:QUEUED,42,123456"),
            Some((42, 123456))
        );
        assert_eq!(
            parse_dut_input_timestamp(
                "INFO - @HIDSHIFT-E2E:STAMP,43,42,123400,123450,123460,123465,123470,123480,123490,7,6,5,1,7500,0,2000,2,2,1,1,123495,123491,123493"
            ),
            Some(DutInputTimestamps {
                query_sequence: 43,
                input_sequence: 42,
                ingress_us: 123400,
                runtime_us: 123450,
                runtime_dispatch_us: 123460,
                ble_queued_us: 123465,
                ble_receive_us: 123470,
                notify_start_us: 123480,
                notify_done_us: 123490,
                hci_submit_us: 123495,
                hci_dequeue_us: 123491,
                hci_credit_us: 123493,
                input_count: 7,
                ble_queued_count: 6,
                notify_done_count: 5,
                ble_link: BleLinkTelemetry {
                    connected: true,
                    connection_interval_us: 7_500,
                    peripheral_latency: 0,
                    supervision_timeout_ms: 2_000,
                    tx_phy: 2,
                    rx_phy: 2,
                    parameter_updates: 1,
                    phy_updates: 1,
                },
            })
        );
    }
}
