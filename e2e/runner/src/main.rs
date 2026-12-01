use std::path::Path;

use anyhow::{Context, Result};
use clap::Parser;

mod bluetooth;
mod board;
mod cli;
mod evdev;
mod flash;
mod latency;
mod linux;
mod management;
mod metrics;
mod probe;
mod radio;
mod report;
mod serial;
mod stability;

fn main() -> Result<()> {
    let args = cli::Args::parse();
    let repo = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .context("runner must live below the repository root")?;
    if args.linux_only {
        linux::run_suite(&args, repo)
    } else {
        radio::run_suite(&args, repo)
    }
}
