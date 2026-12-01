use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread::sleep;
use std::time::{Duration, Instant};

use clap::ValueEnum;
use hidshift::fallback::{FALLBACK_USB_PRODUCT_ID, FALLBACK_USB_VENDOR_ID};
use hidshift::interchip::DeviceUpdateMode;
use hidshift::management::{ManagementCommand, ManagementResult};
use hidshift_client::{ManagementClient, debug_serial::encode_serial_request};

mod rom;

const JTAG_BY_ID: &str =
    "/dev/serial/by-id/usb-Espressif_USB_JTAG_serial_debug_unit_E0:72:A1:E8:B0:98-if00";
const DEVICE_MAC: &str = "E0:72:A1:E8:B0:98";
const AUTOMATIC_TIMEOUT: Duration = Duration::from_secs(5);
const MANUAL_TIMEOUT: Duration = Duration::from_secs(90);

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, ValueEnum)]
pub(super) enum UpdateMethod {
    #[default]
    UsbJtag,
    ForceDownload,
}

impl From<UpdateMethod> for DeviceUpdateMode {
    fn from(method: UpdateMethod) -> Self {
        match method {
            UpdateMethod::UsbJtag => Self::UsbJtag,
            UpdateMethod::ForceDownload => Self::ForceDownload,
        }
    }
}

pub(super) fn flash_native_device(
    root: &Path,
    image: &Path,
    host_port: Option<&Path>,
    device_port: Option<&Path>,
    method: UpdateMethod,
    boot_timeout: Duration,
) -> Result<(), Box<dyn Error>> {
    if !root.join(image).is_file() {
        return Err(format!("Device image does not exist: {}", image.display()).into());
    }
    let detect = || find_jtag(device_port);
    let jtag = prepare_jtag(
        detect,
        || {
            host_port.and_then(|port| match request_handoff(port, method.into()) {
                Ok(result) => Some(result),
                Err(error) => {
                    eprintln!("Host did not confirm the Device update request: {error}");
                    None
                }
            })
        },
        |timeout| wait_for_jtag(detect, timeout),
        |message| eprintln!("{message}"),
    )?;

    // ForceDownload normally arrives already in ROM. An already-visible JTAG
    // port can also belong to a running USB-JTAG application (e.g. BLE Probe).
    let force = method == UpdateMethod::ForceDownload;
    let before = if force && rom::is_in_rom(&jtag.port) {
        "no-reset"
    } else {
        "usb-reset"
    };
    let mut flash = flash_command(&jtag.port, before, method, image);
    super::run_command(flash.current_dir(root), "flash Device S3")?;

    if force {
        let loader = wait_for_jtag(detect, AUTOMATIC_TIMEOUT)?
            .filter(|loader| loader.usb_path == jtag.usb_path)
            .ok_or("Device USB-JTAG did not reappear at the original USB port after flashing")?;
        rom::clear_force_download(&loader.port)?;
        super::run_command(
            espflash("board-info", &loader.port, "no-reset")
                .args(["--no-stub", "--after", "watchdog-reset"])
                .current_dir(root),
            "reset Device S3 after clearing FORCE_DOWNLOAD_BOOT",
        )?;
    }
    wait_for_wired_hid(&jtag.usb_path, boot_timeout)
}

fn espflash(action: &str, port: &Path, before: &str) -> Command {
    let mut command = Command::new("espflash");
    command
        .args([action, "--chip", "esp32s3", "--port"])
        .arg(port)
        .args(["--before", before]);
    command
}

fn flash_command(port: &Path, before: &str, method: UpdateMethod, image: &Path) -> Command {
    let mut command = espflash("flash", port, before);
    match method {
        UpdateMethod::UsbJtag => command.args(["--after", "watchdog-reset"]),
        UpdateMethod::ForceDownload => command.args(["--no-stub", "--after", "no-reset"]),
    };
    command
        .args(super::FLASH_SETTINGS)
        .args([
            "--partition-table",
            "partitions/bridge.csv",
            "--target-app-partition",
            "ota_0",
        ])
        .arg(image);
    command
}

fn request_handoff(
    host_port: &Path,
    mode: DeviceUpdateMode,
) -> Result<ManagementResult, Box<dyn Error>> {
    let mut serial = serialport::new(host_port.to_string_lossy(), 115_200)
        .preserve_dtr_on_open()
        .timeout(Duration::from_millis(100))
        .open()?;
    let mut client = ManagementClient::new(80);
    let pending = client
        .begin(ManagementCommand::EnterDeviceUpdateMode(mode))
        .map_err(|error| format!("ENTER_DEVICE_UPDATE_MODE request: {error:?}"))?;
    serial.write_all(&encode_serial_request(pending))?;
    let response =
        super::wait_management_response(&mut *serial, &mut client, Duration::from_secs(3))?;
    Ok(response.result)
}

fn prepare_jtag<T>(
    detect: impl FnOnce() -> Result<Option<T>, Box<dyn Error>>,
    request: impl FnOnce() -> Option<ManagementResult>,
    wait: impl Fn(Duration) -> Result<Option<T>, Box<dyn Error>>,
    prompt: impl Fn(&'static str),
) -> Result<T, Box<dyn Error>> {
    if let Some(port) = detect()? {
        return Ok(port);
    }
    let reason = match request() {
        Some(ManagementResult::Ok) => {
            if let Some(port) = wait(AUTOMATIC_TIMEOUT)? {
                return Ok(port);
            }
            "Device did not enumerate USB-Serial-JTAG after the update request."
        }
        Some(ManagementResult::Unavailable) => {
            "Device firmware or link does not support the update request."
        }
        Some(_) | None => {
            "Host update command unavailable (older Host firmware or management connection)."
        }
    };
    prompt(reason);
    prompt(
        "Hold Device BOOT, press and release RESET, then release BOOT. Waiting up to 90 seconds.",
    );
    wait(MANUAL_TIMEOUT)?
        .ok_or_else(|| format!("Super Mini {DEVICE_MAC} USB-Serial-JTAG did not enumerate").into())
}

struct JtagDevice {
    port: PathBuf,
    usb_path: PathBuf,
}

fn find_jtag(requested: Option<&Path>) -> Result<Option<JtagDevice>, Box<dyn Error>> {
    let by_id = Path::new(JTAG_BY_ID);
    // Prefer the stable identity after a port number changes on re-enumeration.
    for port in [Some(by_id), requested].into_iter().flatten() {
        let tty = match fs::canonicalize(port) {
            Ok(tty) => tty,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        let Some(name) = tty.file_name() else {
            continue;
        };
        let sysfs = Path::new("/sys/class/tty").join(name).join("device");
        let Ok(interface) = fs::canonicalize(sysfs) else {
            continue;
        };
        if let Some(device) = interface
            .ancestors()
            .find(|path| path.join("idVendor").exists())
        {
            if super::read_hex(device.join("idVendor")) == Some(0x303a)
                && super::read_hex(device.join("idProduct")) == Some(0x1001)
                && fs::read_to_string(device.join("serial"))
                    .is_ok_and(|serial| serial.trim().eq_ignore_ascii_case(DEVICE_MAC))
            {
                return Ok(Some(JtagDevice {
                    port: port.to_owned(),
                    usb_path: device.to_owned(),
                }));
            }
            if port == by_id {
                return Err(format!("{} points to a different USB device", port.display()).into());
            }
        }
    }
    Ok(None)
}

fn wait_for_jtag(
    detect: impl Fn() -> Result<Option<JtagDevice>, Box<dyn Error>>,
    timeout: Duration,
) -> Result<Option<JtagDevice>, Box<dyn Error>> {
    let deadline = Instant::now() + timeout;
    loop {
        let port = detect()?;
        if port.is_some() || Instant::now() >= deadline {
            return Ok(port);
        }
        sleep(Duration::from_millis(100));
    }
}

fn wait_for_wired_hid(usb_path: &Path, timeout: Duration) -> Result<(), Box<dyn Error>> {
    let deadline = Instant::now() + timeout;
    loop {
        if let (Some(vid), Some(pid)) = (
            super::read_hex(usb_path.join("idVendor")),
            super::read_hex(usb_path.join("idProduct")),
        ) && (vid, pid) != (0x303a, 0x1001)
            && fs::read_dir(usb_path).is_ok_and(|entries| {
                entries
                    .flatten()
                    .any(|entry| super::read_hex(entry.path().join("bInterfaceClass")) == Some(3))
            })
        {
            let name = if (vid, pid) == (FALLBACK_USB_VENDOR_ID, FALLBACK_USB_PRODUCT_ID) {
                "HIDShift Wired"
            } else {
                "Wired USB HID"
            };
            println!(
                "Device S3 re-enumerated as {name} ({vid:04x}:{pid:04x}) at {}",
                usb_path.display()
            );
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "Device S3 did not re-enumerate as Wired USB HID at {}",
                usb_path.display()
            )
            .into());
        }
        sleep(Duration::from_millis(100));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[test]
    fn existing_jtag_port_skips_host_command() {
        let port = prepare_jtag(
            || Ok(Some("jtag")),
            || panic!("must not request a handoff"),
            |_| panic!("must not wait"),
            |_| panic!("must not prompt"),
        )
        .unwrap();
        assert_eq!(port, "jtag");
    }

    #[test]
    fn older_host_or_device_prompts_and_waits_for_download_mode() {
        for reply in [Some(ManagementResult::Unavailable), None] {
            let waits = RefCell::new(Vec::new());
            let prompts = RefCell::new(Vec::new());
            let port = prepare_jtag(
                || Ok(None),
                || reply,
                |timeout| {
                    waits.borrow_mut().push(timeout);
                    Ok(Some("jtag"))
                },
                |message| prompts.borrow_mut().push(message),
            )
            .unwrap();
            assert_eq!(port, "jtag");
            assert_eq!(*waits.borrow(), [MANUAL_TIMEOUT]);
            assert_eq!(prompts.borrow().len(), 2);
        }
    }

    #[test]
    fn acknowledged_handoff_waits_briefly_before_manual_fallback() {
        let waits = RefCell::new(Vec::new());
        let port = prepare_jtag(
            || Ok(None),
            || Some(ManagementResult::Ok),
            |timeout| {
                waits.borrow_mut().push(timeout);
                Ok((timeout == MANUAL_TIMEOUT).then_some("jtag"))
            },
            |_| {},
        )
        .unwrap();
        assert_eq!(port, "jtag");
        assert_eq!(*waits.borrow(), [AUTOMATIC_TIMEOUT, MANUAL_TIMEOUT]);
    }

    #[test]
    fn force_flash_stays_in_rom_for_cleanup_and_default_flash_reboots() {
        let port = Path::new("verified-jtag");
        let image = Path::new("device.elf");
        let forced = flash_command(port, "no-reset", UpdateMethod::ForceDownload, image);
        let forced: Vec<_> = forced.get_args().collect();
        assert!(forced.contains(&std::ffi::OsStr::new("--no-stub")));
        assert!(
            forced
                .windows(2)
                .any(|args| args == ["--before", "no-reset"])
        );
        assert!(
            forced
                .windows(2)
                .any(|args| args == ["--after", "no-reset"])
        );

        let normal = flash_command(port, "usb-reset", UpdateMethod::default(), image);
        let normal: Vec<_> = normal.get_args().collect();
        assert!(
            normal
                .windows(2)
                .any(|args| args == ["--before", "usb-reset"])
        );
        assert!(
            normal
                .windows(2)
                .any(|args| args == ["--after", "watchdog-reset"])
        );
    }
}
