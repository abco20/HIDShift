use std::error::Error;
use std::time::Duration;

use clap::Parser;
use hidshift::fallback::{FALLBACK_USB_PRODUCT_ID, FALLBACK_USB_VENDOR_ID};
use hidshift::management::{ManagementCommand, ManagementOutputTarget};
use hidshift_client::ManagementClient;

mod auto_route_tests;
mod bluetooth;
mod cli;
mod device_update;
mod espflash;
mod fallback_tests;
mod flash;
mod host;
mod input;
mod mirror_protocol;
mod mirror_tests;
mod usb_verify;
mod wired_performance;

use bluetooth::pair_linux_ble_peer;
use cli::Arguments;
use flash::{
    EspflashTarget, flash_device_image, flash_firmware, flash_host_only, flash_wired_performance,
    repository_root,
};
use host::{
    output_target_status, send_management_command, wait_for_management_ready,
    wait_for_mirror_ready, wait_for_wired_ready,
};
use input::open_input_events;
use usb_verify::{usb_identity_present, wait_for_usb_identity};

fn main() {
    if let Err(error) = run() {
        eprintln!("mirror-e2e: {error}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), Box<dyn Error>> {
    let arguments = Arguments::parse();
    let device_target = arguments
        .device_flash_port
        .as_deref()
        .map(|port| EspflashTarget::device(port, arguments.device_usb_jtag));
    let boot_timeout = Duration::from_secs(arguments.usb_timeout_seconds);
    if arguments.device_update_mode == device_update::UpdateMethod::ForceDownload
        && (arguments.device_uart
            || (arguments.device_image.is_none() && !arguments.wired_performance_only))
    {
        return Err("--device-update-mode force-download requires a native Device image flash or Wired performance run".into());
    }
    if let Some(image) = arguments.device_image.as_deref() {
        let root = repository_root()?;
        return if arguments.device_uart {
            flash_device_image(
                root,
                device_target.ok_or("missing Device UART port")?,
                image,
            )
        } else {
            device_update::flash_native_device(
                root,
                image,
                arguments.host_port.as_deref(),
                arguments.device_flash_port.as_deref(),
                arguments.device_update_mode,
                boot_timeout,
            )
        };
    }
    let host_port = arguments
        .host_port
        .as_deref()
        .ok_or("--host-port is required for E2E")?;
    if !arguments.skip_flash {
        if arguments.auto_route_only {
            flash_host_only(
                host_port,
                arguments.linux_controller_address.as_deref().ok_or(
                    "--linux-controller-address is required when flashing for --ble-address E2E",
                )?,
            )?;
        } else if arguments.wired_performance_only {
            flash_wired_performance(
                host_port,
                arguments.device_flash_port.as_deref(),
                arguments.device_uart,
                arguments.device_update_mode,
                boot_timeout,
            )?;
        } else {
            let device_target = device_target
                .ok_or("--device-flash-port is required unless --reuse-firmware is used")?;
            if arguments.ble_address.is_some() && arguments.linux_controller_address.is_none() {
                return Err(
                    "--linux-controller-address is required when flashing for --ble-address E2E"
                        .into(),
                );
            }
            flash_firmware(
                host_port,
                device_target,
                arguments.linux_controller_address.as_deref(),
            )?;
        }
    }
    let mut serial = serialport::new(host_port.to_string_lossy(), 115_200)
        .timeout(Duration::from_millis(100))
        .preserve_dtr_on_open()
        .open()?;
    wait_for_mirror_ready(&mut *serial)?;

    let mut client = ManagementClient::new(80);
    wait_for_management_ready(&mut *serial, &mut client, Duration::from_secs(30))?;
    if (!arguments.skip_flash || arguments.pair_ble)
        && let Some(address) = arguments.ble_address.as_deref()
    {
        pair_linux_ble_peer(&mut *serial, &mut client, address, arguments.ble_host_slot)?;
    }
    if arguments.wired_performance_only {
        if !usb_identity_present(FALLBACK_USB_VENDOR_ID, FALLBACK_USB_PRODUCT_ID)? {
            send_management_command(
                &mut *serial,
                &mut client,
                ManagementCommand::ClearMirrorTarget,
                "CLEAR_MIRROR_TARGET",
            )?;
        }
        let target = output_target_status(&mut *serial, &mut client)?;
        if target.selected != ManagementOutputTarget::Wired {
            send_management_command(
                &mut *serial,
                &mut client,
                ManagementCommand::SelectOutputTarget(ManagementOutputTarget::Wired),
                "SELECT_OUTPUT_TARGET(Wired)",
            )?;
        }
        wait_for_usb_identity(
            &mut *serial,
            FALLBACK_USB_VENDOR_ID,
            FALLBACK_USB_PRODUCT_ID,
            Duration::from_secs(arguments.usb_timeout_seconds),
        )?;
        wait_for_wired_ready(
            &mut *serial,
            &mut client,
            Duration::from_secs(arguments.usb_timeout_seconds),
        )?;
        let events = open_input_events(
            FALLBACK_USB_VENDOR_ID,
            FALLBACK_USB_PRODUCT_ID,
            3,
            Duration::from_secs(3),
        )?;
        wired_performance::run(
            &mut *serial,
            events,
            arguments.latency_samples,
            &arguments.results_dir,
            arguments.wired_async_uart,
        )?;
        return Ok(());
    }

    if arguments.auto_route_only {
        return auto_route_tests::verify_linked_auto_route(
            &mut *serial,
            &mut client,
            arguments.ble_host_slot,
            arguments.usb_timeout_seconds,
        );
    }
    if arguments.link_loss_only {
        let mut sequence = 2;
        fallback_tests::prepare_wired_fallback(&mut *serial, &mut client, boot_timeout)?;
        return fallback_tests::verify_link_loss(
            &mut *serial,
            &mut sequence,
            &mut client,
            arguments.usb_timeout_seconds,
        );
    }
    mirror_tests::run(&arguments, &mut *serial, &mut client, device_target)
}
