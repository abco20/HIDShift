use std::path::PathBuf;

use clap::{Parser, ValueEnum};

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
pub(super) enum ProbeChip {
    Esp32,
    #[value(name = "esp32s3")]
    Esp32S3,
}

#[derive(Parser, Debug)]
#[command(about = "HIDShift BLE hardware E2E runner")]
pub(super) struct Args {
    /// Run the primary E2E against Linux evdev without a Probe board.
    #[arg(long, conflicts_with_all = ["probe_port", "probe_chip", "skip_linux"])]
    pub(super) linux_only: bool,
    #[arg(long)]
    pub(super) dut_port: Option<PathBuf>,
    #[arg(long)]
    pub(super) probe_port: Option<PathBuf>,
    /// Required with --reuse-firmware so discovery does not reset the loaded probe.
    #[arg(long, value_enum)]
    pub(super) probe_chip: Option<ProbeChip>,
    #[arg(long = "reuse-firmware", alias = "skip-flash")]
    pub(super) skip_flash: bool,
    #[arg(long)]
    pub(super) skip_linux: bool,
    #[arg(long, default_value_t = 500)]
    pub(super) latency_samples: usize,
    #[arg(long, default_value_t = 120)]
    pub(super) stability_seconds: u64,
    #[arg(long, default_value = "e2e/baseline.json")]
    pub(super) baseline: PathBuf,
    #[arg(long)]
    pub(super) write_baseline: bool,
    #[arg(long, default_value = "e2e/results")]
    pub(super) results_dir: PathBuf,
    #[arg(long, default_value = "e2e/linux-baseline.json")]
    pub(super) linux_baseline: PathBuf,
    #[arg(long)]
    pub(super) write_linux_baseline: bool,
}
