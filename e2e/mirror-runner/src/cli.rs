use std::path::PathBuf;

use clap::Parser;

use crate::device_update;

#[derive(Debug, Parser)]
pub(super) struct Arguments {
    #[arg(long)]
    pub(super) host_port: Option<PathBuf>,
    #[arg(long)]
    pub(super) device_flash_port: Option<PathBuf>,
    /// Use the Super Mini USB-Serial-JTAG port for Device flashing.
    #[arg(long, conflicts_with = "device_uart")]
    pub(super) device_usb_jtag: bool,
    /// Flash through a separate Device USB-to-UART adapter.
    #[arg(long, requires = "device_flash_port")]
    pub(super) device_uart: bool,
    #[arg(long, value_enum, default_value_t)]
    pub(super) device_update_mode: device_update::UpdateMethod,
    /// Flash this prebuilt Device image and exit.
    #[arg(long, conflicts_with_all = ["skip_flash", "wired_performance_only", "link_loss_only", "auto_route_only"])]
    pub(super) device_image: Option<PathBuf>,
    #[arg(long = "reuse-firmware", alias = "skip-flash")]
    pub(super) skip_flash: bool,
    /// Run only the UART link-loss/no-failover scenario against existing images.
    #[arg(long)]
    pub(super) link_loss_only: bool,
    /// Run only the linked Wired/BLE computer routing scenario.
    /// Flashes only the Host image unless --reuse-firmware is used.
    #[arg(long, requires = "ble_address", conflicts_with = "link_loss_only")]
    pub(super) auto_route_only: bool,
    /// Measure the Wired path with latency instrumentation on both boards.
    #[arg(long, conflicts_with_all = ["link_loss_only", "auto_route_only"])]
    pub(super) wired_performance_only: bool,
    /// Use UART write_async even when the FIFO has space, to measure its call cost.
    #[arg(long, requires = "wired_performance_only")]
    pub(super) wired_async_uart: bool,
    #[arg(long, default_value_t = 200)]
    pub(super) latency_samples: usize,
    #[arg(long, default_value = "e2e/results")]
    pub(super) results_dir: PathBuf,
    /// Skip T15 when the Linux hidraw node is not accessible to this user.
    #[arg(long)]
    pub(super) skip_hidraw: bool,
    /// Run BLE Management and release/suppression E2E through this bonded peer.
    #[arg(long)]
    pub(super) ble_address: Option<String>,
    /// Re-pair the BLE peer even when reusing already flashed images.
    #[arg(long)]
    pub(super) pair_ble: bool,
    /// Linux Bluetooth controller accepted by hardware-E2E Host firmware.
    #[arg(long)]
    pub(super) linux_controller_address: Option<String>,
    #[arg(long, default_value_t = 2)]
    pub(super) ble_host_slot: u8,
    #[arg(long, default_value = "target/release/hidshiftctl")]
    pub(super) hidshiftctl: PathBuf,
    #[arg(long, default_value = "e2e/fixtures/mirror/composite-a.hsmi")]
    pub(super) profile_a: PathBuf,
    #[arg(long, default_value = "e2e/fixtures/mirror/mouse-b.hsmi")]
    pub(super) profile_b: PathBuf,
    #[arg(
        long,
        default_value = "e2e/fixtures/mirror/invalid-duplicate-endpoint.hsmi"
    )]
    pub(super) invalid_profile: PathBuf,
    #[arg(long, default_value_t = 10)]
    pub(super) usb_timeout_seconds: u64,
}
