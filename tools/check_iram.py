#!/usr/bin/env python3
"""Verify latency-critical functions in the linked ESP32-S3 images."""

import argparse
from pathlib import Path
import re
import shutil
import subprocess
import sys


ROOT = Path(__file__).resolve().parent.parent
RELEASE = Path("target/xtensa-esp32s3-none-elf/release")
IRAM = ".rwtext"
SECTION = re.compile(r"^\s*\d+\s+\.rwtext\s+([\da-f]+)\b", re.MULTILINE)
FUNCTION = re.compile(r"^[\da-f]+\s+.*?\bF\s+(\S+)\s+[\da-f]+\s+(.+)$", re.MULTILINE)

HOST = {
    "USB IRQ": r"^firmware::platform::usb_host::reader::__esp_hal_internal_usb_interrupt_handler$",
    "USB interrupt IN": r"^<embassy_usb_synopsys_otg::host::Channel<.*pipe::Interrupt, .*pipe::In> as .*>::request_in::\{closure#0\}$",
    "USB reader": r"^<embassy_executor::raw::TaskStorage<firmware::platform::usb_host::reader::.*>>::poll$",
    "runtime task": r"^<embassy_executor::raw::TaskStorage<firmware::runtime_task::__run_task::.*>>::poll$",
    "runtime routing": r"^<hidshift::runtime::owner::RuntimeOwner<.*>>::process_realtime$",
    "DataPlane prepare": r"^<hidshift::dataplane::DataPlane>::prepare_standard_frame$",
    "DataPlane commit": r"^<hidshift::dataplane::DataPlane>::commit_input$",
    "runtime output": r"^<firmware::runtime_sink::ChannelTaskSink>::dispatch::\{closure#0\}$",
    "UART TX task": r"^<embassy_executor::raw::TaskStorage<firmware::platform::mirror_uart::tx_hot::.*>>::poll$",
    "BLE HID notify": r"^firmware::platform::ble_hid::notify::poll_hid_notify(?:$|::<)",
}

DEVICE = {
    "device loop": r"^hidshift_device::run::<",
    "USB poll": r"^<hidshift_device::usb_dynamic::DynamicUsb<.*>>::poll$",
    "USB input enqueue": r"^<hidshift_device::usb_dynamic::DynamicUsb<.*>>::enqueue_standard_report$",
    "USB IN write": r"^<hidshift_device::usb_dynamic::DynamicUsb<.*>>::write_input$",
    "USB IN completion": r"^<hidshift_device::usb_dynamic::DynamicUsb<.*> as usb_device::class::UsbClass<.*>>::endpoint_in_complete$",
}


def inspect(objdump, path, required):
    if not path.is_file():
        raise ValueError(f"{path}: release ELF is missing")
    table = subprocess.check_output(
        [objdump, "-h", "-t", "-C", str(path)], text=True, stderr=subprocess.STDOUT
    )
    section = SECTION.search(table)
    if not section:
        raise ValueError(f"{path}: missing {IRAM} section")
    symbols = FUNCTION.findall(table)

    verified = []
    errors = []
    for label, pattern in required.items():
        matches = [(section, name) for section, name in symbols if re.search(pattern, name)]
        if not matches:
            errors.append(f"{label}: required function missing ({pattern})")
            continue
        misplaced = [(section, name) for section, name in matches if section != IRAM]
        if misplaced:
            errors.extend(f"{label}: {name} is in {section}, expected {IRAM}" for section, name in misplaced)
        else:
            verified.append(label)
    size = int(section[1], 16)
    print(f"{path.name} {IRAM}: {size:,} B | {', '.join(verified)}", flush=True)
    return errors


def main(argv=None):
    parser = argparse.ArgumentParser(
        description=__doc__, epilog="Both ELFs are checked by default."
    )
    selection = parser.add_mutually_exclusive_group()
    selection.add_argument("--host-only", action="store_true", help="check only the Host ELF")
    selection.add_argument("--device-only", action="store_true", help="check only the Device ELF")
    parser.add_argument("--host-elf", type=Path, default=ROOT / "firmware" / RELEASE / "firmware")
    parser.add_argument("--device-elf", type=Path, default=ROOT / "device-firmware" / RELEASE / "hidshift-device")
    parser.add_argument("--objdump", help="path to a Rust-demangling ELF objdump")
    args = parser.parse_args(argv)
    objdump = args.objdump or next(
        (path for tool in ("xtensa-esp-elf-objdump", "llvm-objdump", "objdump")
         if (path := shutil.which(tool))),
        None,
    )
    if not objdump:
        parser.error("install the ESP toolchain or provide an ELF objdump with --objdump")

    checks = []
    if not args.device_only:
        checks.append((args.host_elf, HOST))
    if not args.host_only:
        checks.append((args.device_elf, DEVICE))

    failed = False
    for path, required in checks:
        try:
            errors = inspect(objdump, path, required)
        except subprocess.CalledProcessError as error:
            errors = [error.output.strip() or str(error)]
        except (OSError, ValueError) as error:
            errors = [str(error)]
        if errors:
            failed = True
            for message in errors:
                print(f"{path.name}: {message}", file=sys.stderr)
    return int(failed)


if __name__ == "__main__":
    sys.exit(main())
