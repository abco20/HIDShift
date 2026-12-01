use std::time::{Duration, Instant};

use anyhow::Result;
use hidshift::e2e::E2eCommand;
use serde::{Deserialize, Serialize};

use crate::latency::read_dut_snapshot;
use crate::serial::Harness;

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(super) struct StabilityStats {
    duration_seconds: f64,
    pub(super) reports_sent: u64,
    pub(super) reports_received: u64,
    pub(super) mismatches: u64,
    pub(super) timeouts: u64,
    probe_sequence_gaps: u64,
    last_timeout: Option<String>,
    dut_inputs: u32,
    dut_ble_queued: u32,
    dut_notify_done: u32,
    dut_counter_reset: bool,
}

pub(super) fn run_stability_test(
    harness: &mut Harness,
    duration: Duration,
) -> Result<StabilityStats> {
    let started = Instant::now();
    harness.reset_probe_diagnostics();
    let dut_before = read_dut_snapshot(harness)?;
    let mut sent = 0u64;
    let mut received = 0u64;
    let mut mismatches = 0u64;
    let mut timeouts = 0u64;
    let mut index = 0u8;
    let mut last_timeout = None;
    while started.elapsed() < duration {
        let key = 4 + index % 100;
        index = index.wrapping_add(1);
        for keys in [[key, 0, 0, 0, 0, 0], [0; 6]] {
            harness.send(E2eCommand::Keyboard { modifiers: 0, keys })?;
            sent += 1;
            let mut expected = [0; 8];
            expected[2..].copy_from_slice(&keys);
            match harness.await_notification("keyboard", &expected, Duration::from_millis(500)) {
                Ok(_) => received += 1,
                Err(error) => {
                    let error_text = error.to_string();
                    if error_text.contains("received unexpected") {
                        mismatches += 1;
                    } else {
                        timeouts += 1;
                    }
                    let telemetry = harness
                        .send(E2eCommand::ReadTimestamp { target_sequence: 0 })
                        .and_then(|(query_sequence, _)| {
                            let line = harness.wait_dut_sequence(
                                "STAMP",
                                query_sequence,
                                Duration::from_secs(1),
                            )?;
                            Ok(line.text)
                        })
                        .unwrap_or_else(|query_error| {
                            format!("timestamp query failed: {query_error}")
                        });
                    last_timeout = Some(format!("{error_text}; DUT telemetry: {telemetry}"));
                }
            }
        }
    }
    if received + timeouts + mismatches != sent {
        mismatches += sent.saturating_sub(received + timeouts + mismatches);
    }
    let dut_after = read_dut_snapshot(harness)?;
    let dut_counter_reset = dut_after.input_count < dut_before.input_count
        || dut_after.ble_queued_count < dut_before.ble_queued_count
        || dut_after.notify_done_count < dut_before.notify_done_count;
    Ok(StabilityStats {
        duration_seconds: started.elapsed().as_secs_f64(),
        reports_sent: sent,
        reports_received: received,
        mismatches,
        timeouts,
        probe_sequence_gaps: harness.probe_sequence_gaps(),
        last_timeout,
        dut_inputs: if dut_counter_reset {
            dut_after.input_count
        } else {
            dut_after.input_count - dut_before.input_count
        },
        dut_ble_queued: if dut_counter_reset {
            dut_after.ble_queued_count
        } else {
            dut_after.ble_queued_count - dut_before.ble_queued_count
        },
        dut_notify_done: if dut_counter_reset {
            dut_after.notify_done_count
        } else {
            dut_after.notify_done_count - dut_before.notify_done_count
        },
        dut_counter_reset,
    })
}
