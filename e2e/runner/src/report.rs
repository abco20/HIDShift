use std::fs;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, ensure};
use serde::Serialize;

use crate::cli::Args;
use crate::latency::{LatencyMeasurement, PipelineLatencyStats};
use crate::metrics::{
    BaselineComparison, LatencyStats, PerformanceBaseline, ble_game_latency_passes,
    compare_baseline, latency_advisory,
};
use crate::stability::StabilityStats;

#[derive(Debug, Serialize)]
struct Report {
    schema_version: u8,
    unix_time_seconds: u64,
    dut_port: String,
    probe_port: String,
    tests: Vec<TestResult>,
    /// Probe-clock-synchronized latency. This excludes the probe's UART
    /// formatting and USB-serial delivery delay.
    latency: LatencyStats,
    /// Wall-clock latency observed when the complete probe line reaches Linux.
    host_observed_latency: LatencyStats,
    pipeline_latency: PipelineLatencyStats,
    mouse_latency: LatencyStats,
    mouse_host_observed_latency: LatencyStats,
    mouse_pipeline_latency: PipelineLatencyStats,
    clock_sync: ClockSyncStats,
    stability: StabilityStats,
    baseline_comparison: Option<BaselineComparison>,
    experiential_latency_advisory: String,
}

#[derive(Debug, Serialize)]
pub(super) struct TestResult {
    pub(super) name: String,
    pub(super) passed: bool,
    pub(super) detail: String,
}

#[derive(Clone, Debug, Serialize)]
pub(super) struct ClockSyncStats {
    pub(super) samples_per_device: usize,
    pub(super) probe_best_round_trip_ms: f64,
    pub(super) dut_best_round_trip_ms: f64,
    pub(super) combined_uncertainty_ms: f64,
}

pub(super) struct RadioMeasurements {
    pub(super) keyboard: LatencyMeasurement,
    pub(super) mouse: LatencyMeasurement,
    pub(super) clock_sync: ClockSyncStats,
    pub(super) stability: StabilityStats,
}

pub(super) fn write_radio_report(
    args: &Args,
    repo: &Path,
    dut: &Path,
    probe: &Path,
    mut tests: Vec<TestResult>,
    measurements: RadioMeasurements,
) -> Result<()> {
    let RadioMeasurements {
        keyboard,
        mouse,
        clock_sync,
        stability,
    } = measurements;
    let latency = keyboard.end_to_end;
    let host_observed_latency = keyboard.host_observed;
    let baseline = read_baseline(&repo.join(&args.baseline))?;
    let baseline_comparison =
        baseline.map(|baseline| compare_baseline(&baseline.keyboard, &latency));
    if let Some(comparison) = &baseline_comparison {
        tests.push(TestResult {
            name: "latency_baseline_regression".into(),
            passed: comparison.passed,
            detail: format!(
                "p95 {:.3} ms -> {:.3} ms ({:+.1}%)",
                comparison.baseline_p95_ms, comparison.current_p95_ms, comparison.change_percent
            ),
        });
    }
    tests.push(TestResult {
        name: "short_stability".into(),
        passed: stability.timeouts == 0 && stability.mismatches == 0,
        detail: format!(
            "{}/{} reports, mismatches={}, timeouts={}",
            stability.reports_received,
            stability.reports_sent,
            stability.mismatches,
            stability.timeouts
        ),
    });

    tests.push(TestResult {
        name: "keyboard_latency_target".into(),
        passed: ble_game_latency_passes(&latency),
        detail: format!(
            "p50={:.3} ms p95={:.3} ms p99={:.3} ms",
            latency.p50_ms, latency.p95_ms, latency.p99_ms
        ),
    });
    tests.push(TestResult {
        name: "mouse_latency_target".into(),
        passed: ble_game_latency_passes(&mouse.end_to_end),
        detail: format!(
            "p50={:.3} ms p95={:.3} ms p99={:.3} ms",
            mouse.end_to_end.p50_ms, mouse.end_to_end.p95_ms, mouse.end_to_end.p99_ms
        ),
    });

    let advisory = latency_advisory(if mouse.end_to_end.p95_ms > latency.p95_ms {
        &mouse.end_to_end
    } else {
        &latency
    })
    .to_owned();
    let report = Report {
        schema_version: 2,
        unix_time_seconds: SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs(),
        dut_port: dut.display().to_string(),
        probe_port: probe.display().to_string(),
        tests,
        latency,
        host_observed_latency,
        pipeline_latency: keyboard.pipeline,
        mouse_latency: mouse.end_to_end,
        mouse_host_observed_latency: mouse.host_observed,
        mouse_pipeline_latency: mouse.pipeline,
        clock_sync,
        stability,
        baseline_comparison,
        experiential_latency_advisory: advisory,
    };

    let results_dir = repo.join(&args.results_dir);
    fs::create_dir_all(&results_dir)?;
    let result_path = results_dir.join(format!("{}.json", report.unix_time_seconds));
    fs::write(&result_path, serde_json::to_vec_pretty(&report)?)?;
    if args.write_baseline {
        let baseline_path = repo.join(&args.baseline);
        if let Some(parent) = baseline_path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(
            &baseline_path,
            serde_json::to_vec_pretty(&PerformanceBaseline {
                schema_version: 2,
                metric: "dut_ingress_to_probe_clock_synchronized".into(),
                keyboard: report.latency.clone(),
                mouse: report.mouse_latency.clone(),
            })?,
        )?;
    }

    println!("\n{}", serde_json::to_string_pretty(&report)?);
    println!("result: {}", result_path.display());
    ensure!(
        report.tests.iter().all(|test| test.passed),
        "one or more E2E tests failed"
    );
    Ok(())
}

pub(super) fn read_baseline(path: &Path) -> Result<Option<PerformanceBaseline>> {
    match fs::read(path) {
        Ok(bytes) => {
            let baseline: PerformanceBaseline = serde_json::from_slice(&bytes).context(
                "baseline uses the legacy latency schema; regenerate it with --write-baseline",
            )?;
            ensure!(baseline.schema_version == 2, "unsupported baseline schema");
            Ok(Some(baseline))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}
