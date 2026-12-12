# Hardware E2E suites

| Task | Hardware | Purpose |
| --- | --- | --- |
| `HIDSHIFT_DUT_PORT=<path> mise run e2e:pc` | one DUT + Linux PC | debug-UART management input/status/diagnostics smoke |
| `mise run e2e:linux` | one DUT + Linux PC | primary BLE input, user-observed latency, firmware latency, and stability |
| `mise run e2e:radio` | DUT + Probe + Linux PC | optional direct-air latency and retained two-host session |
| `mise run e2e:dual` | Host S3 + Device S3 + Linux PC | Wired presentation, exact descriptors, UART loss and recovery |
| `mise run e2e:dual-wired` | Host S3 + Device S3 + Linux PC | USB IN completion latency and 1/2 kHz mouse delivery |

Roles are resolved by stable USB serial and MAC identity, never by `ttyACM`
numbering.

## Primary Linux BLE suite

`e2e:linux` pairs Linux as host 1 and verifies keyboard, mouse, consumer,
latency, and continuous delivery through BlueZ evdev without a Probe board. It
records both DUT ingress-to-HCI-submit firmware latency and Linux-observed
UART-injection-to-evdev latency. The latter deliberately includes the Linux
Bluetooth and HID paths and uses its own baseline rather than the direct-air
latency gate. A 1 kHz mouse burst additionally checks that coalescing preserves
total movement and records the evdev delivery cadence.

## Direct BLE radio suite

The hardware suite measures the path from the DUT's normalized input boundary
through the real BLE stack to an ESP BLE Central probe. It does not replace
physical USB Host descriptor or enumeration testing.

## Requirements

- ESP32-S3 DUT connected over serial
- compatible ESP BLE Central probe connected over serial
- Linux with BlueZ, `bluetoothctl`, `espflash`, and the esp-rs toolchain
- serial and evdev access, normally through the `dialout` and `input` groups

The runner discovers unique ports below `/dev/serial/by-path`, then verifies
chip types with `espflash`. Ports can be supplied explicitly if discovery is
ambiguous.

## Run

```sh
mise run e2e:radio
```

Useful options are:

- `--dut-port` and `--probe-port` to override port discovery
- `--reuse-firmware` with explicit `--dut-port`, `--probe-port`, and `--probe-chip`
  to reuse loaded images without resetting boards during chip discovery. The
  Probe image must emit receive timestamps for latency measurement.
- `--skip-linux` to omit Linux-side integration checks
- `--write-baseline` to replace the checked-in baseline after a representative run

The runner flashes both images, pairs the Probe, and checks reconnect and bond
behavior. Readiness and latency exercise ordinary keyboard presses and releases.
Separate functional cases verify modifier and six-key rollover, mouse, and
consumer reports. The runner measures keyboard and mouse latency, runs
continuous delivery for the requested duration, and records connection interval,
peripheral latency, PHY, resets, sequence gaps, and the following pipeline stages:

```text
DUT ingress -> runtime -> BLE queue -> GATT/notify -> HCI -> air -> Probe
```

The primary metric maps DUT and Probe timestamps to the host using independent
minimum-round-trip clock synchronization. Host-observed latency, which includes
USB-serial delivery, is diagnostic only. The low-latency gate requires both
keyboard and mouse p95 below 10 ms and p99 at most 15 ms.

In the default full run, Linux is paired as host 2 and receives a keyboard
report through Bluetooth evdev before latency collection. The runner switches
back to the Probe and verifies that both links remain connected and encrypted,
so latency and stability cover a retained two-host session. `--skip-linux`
intentionally measures one link.

Timestamped JSON results are written to ignored files in `e2e/results/`.
`e2e/baseline.json` is the only tracked performance reference. Do not update it
from a short or otherwise unrepresentative run.

## Wired and Mirror E2E

`e2e/mirror-runner` flashes both S3 boards, uses normalized UART injection for
Fallback HID, and registers synthetic `.hsmi` candidates for dynamic Mirror
tests. It verifies Linux evdev, byte-exact Device/Configuration/HID Report
Descriptors, USB strings, raw endpoint reports, profile switching,
invalid-image rejection, BLE/Wired presentation switching, LED output, and
Device S3 reboot recovery without a physical test keyboard. It also drops
Host-side UART traffic long enough to exercise the 1.5-second link-loss path,
asserting that Wired remains selected with no active failover target before
Fallback recovers.

A normal flashing run erases the Host settings partition and Device Mirror
profile partition first, so every run exercises fresh Profile A/B commits.
The Mirror runner builds its Host image with volatile settings storage so it
can run without pausing the UART link for flash writes. Device S3 profile flash
and reboot persistence are exercised by the suite.

```sh
cargo run --manifest-path e2e/mirror-runner/Cargo.toml -- \
  --host-port /dev/serial/by-id/<host-s3> \
  --device-flash-port /dev/serial/by-id/<device-s3> \
  --ble-address <dut-ble-address> \
  --linux-controller-address <linux-controller-address>
```

Use `--reuse-firmware` to reuse loaded images. Explicit ports avoid confusing the
two ESP32-S3 roles after Device S3 changes its native USB identity. Pass
`--device-usb-jtag` when the Device S3 is flashed through its native USB-JTAG
serial port. T24 requires a separate Device UART because native USB-JTAG is
unavailable while the Device presents USB HID.
`--ble-address` enables the BlueZ BLE Management, HID release/suppression and
no-broadcast cases in `--ble-host-slot` (default 2). Build `tools/hidshiftctl`
in release mode first or override `--hidshiftctl`. A flashing BLE run also
requires the local controller address so the hardware-E2E firmware can
authorize that peer. Because hardware-E2E bond state is volatile, a flashing
run removes the stale BlueZ bond and pairs the peer automatically.
`--reuse-firmware` preserves and reuses the existing bond unless `--pair-ble` is
also specified.
`--skip-hidraw` omits Vendor and Feature Report cases when local udev policy
does not grant read/write access to `/dev/hidraw*`; evdev cases still run.
Use `--reuse-firmware --link-loss-only` for a short T26 run against existing
hardware-E2E images. The link resumes automatically after the fault.
`--auto-route-only --ble-address <addr>` runs T27–T29: it links the Wired route
to the bonded BLE slot on the same Linux PC, then checks that UART link loss
falls back to BLE and that link recovery returns to Wired. It unlinks the slot
afterwards. Without `--reuse-firmware` it flashes only the Host image and needs
`--linux-controller-address`.

For latency measurements, use the Host serial port. The runner finds the
Super Mini USB-Serial-JTAG port and, if needed, asks the running Host to
switch the Device to it. For older firmware, follow the runner's BOOT+RESET
prompt.

```sh
HIDSHIFT_HOST_PORT=/dev/serial/by-id/<host-s3> mise run e2e:dual-wired
```

The task flashes Device with `hardware-e2e` and Host with `wired-performance`,
then checks that the Device re-enumerates as Wired HID. Use this Host image
only for latency measurements. Reflash with the Mirror runner before uploading
synthetic profiles. Set
`HIDSHIFT_DEVICE_UPDATE_MODE=force-download` to use the ROM handoff path
(`--device-update-mode force-download` in the runner).
Update both images together for the USB completion
measurements. To repeat a run, invoke `e2e/mirror-runner` with
`--wired-performance-only --reuse-firmware` and the Host port.
All Wired injections use the realtime input queue.
`--wired-async-uart` forces `write_async` even with FIFO space so its call
duration can be compared with the default synchronous writes.

The JSON in `e2e/results/` reports Linux-observed latency and Host-clock
latency from normalized ingress through the Device USB IN completion echo.
Check `keyboard_usb_in_complete` and `mouse_usb_in_complete` for mean ≤ 1.0 ms
and p99 ≤ 1.5 ms. Both streams must generate within 1% of their requested
rate, preserve total movement and sequence count, and keep the last quarter's
completion p95 at most 0.5 ms above the first quarter's p95. The runner saves each
completed phase so an interrupted run retains its earlier results.

The `*_stages` and stream `stages` fields split ingress, input processing,
UART dequeue, TX FIFO write, and echo receipt. The input-received timestamp
marks the realtime queue dequeue.
`uart_write_async` is null when all measured writes were synchronous.
Device-local fields show queue-to-endpoint-write time for the oldest measured
input in each USB transfer, and endpoint-write-to-XFRC time on the Device clock.
Coalesced inputs share those values. Queue depths and `source_timing` distinguish
pending Device inputs, Host injection deadline lateness, and runtime queue waits.
