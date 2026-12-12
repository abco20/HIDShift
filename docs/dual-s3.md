# Dual-S3 Wired USB and HID Mirror

Host S3 handles USB inputs, BLE, routing, and management. Device S3 provides
native USB HID output. Wired shows as Unavailable when Device S3 is
disconnected, and ready BLE hosts remain selectable.

Host S3 keeps BLE and management on the primary core. After the BLE controller
is ready, the second-core executor owns USB Host and the inter-chip UART,
including their interrupts. During active Wired fallback, standard input uses
the runtime's existing profile, aggregation, and suppression state and queues
reports directly to UART. Shortcuts and presentation changes run through the
runtime transaction.

## Wiring

Connect a common ground and cross the UART1 TX and RX lines.

| Direction | Host S3 | Device S3 |
| --- | --- | --- |
| Host → Device | GPIO40 TX | GPIO11 RX |
| Device → Host | GPIO42 RX | GPIO9 TX |

The link runs at 5 Mbaud, 8N1. Update both boards for inter-chip protocol v2.
Device S3 native USB uses GPIO19 D− and GPIO20 D+.

## Output and presentation

HIDShift remembers eight BLE hosts and maintains up to four simultaneous links.
Selecting an offline host or starting pairing when all links are busy frees the
least recently used inactive link. Its pairing is retained. Only one output
receives input at a time. When
Companion links Wired to a BLE slot on the same PC, selecting either route
selects that PC. Once Wired is ready and active, HIDShift disconnects that
PC’s BLE link and keeps its pairing. If UART drops or USB stays unconfigured
for one second, BLE can reconnect, so fallback may take longer. HIDShift
waits for USB during Mirror re-enumeration. If the selected PC loses both routes,
HIDShift tries the next ready PC. Without a link, selecting Wired keeps that
selection through USB loss.

A BLE target is Ready for selection and GPIO0 cycling only when its Keyboard
notification path is ready. Mouse and Consumer reports still use their own
CCCD readiness and are never broadcast to another target.

Mirror selection is stored separately:

- Wired without an available Mirror uses `HIDShift Wired`, a driverless
  Keyboard + Mouse + Consumer composite HID.
- Wired with an available Mirror presents that device's validated descriptors
  and forwards raw interrupt and HID control reports without Report ID
  rewriting.
- BLE always uses normalized aggregated input. Selecting a separate BLE PC
  presents neutral Fallback USB. A linked BLE route keeps the Wired PC's USB
  presentation.

Fallback is a built-in MirrorImage and uses the same parser, validator,
endpoint planner, descriptor path, and dynamic USB state machine as mirrored
devices. Only its standard HID report adaptation and class semantics are
profile-specific.

Only one Full-Speed, HID-only, single-configuration device can be mirrored.
Up to four HID interfaces, four IN endpoints, four OUT endpoints, 64-byte
interrupt packets, and a 16 KiB MirrorImage are accepted. Bulk, isochronous,
non-HID interfaces, alternate settings, and multiple configurations are
rejected before activation. A source device's Remote Wakeup capability is
preserved in the Configuration Descriptor, including the standard
SET/CLEAR_FEATURE and GET_STATUS state. Fallback also advertises Remote
Wakeup. While USB is suspended, Device S3 emits one 10 ms resume signal for
the first standard or mirrored input only when the PC has enabled Remote
Wakeup. The main loop services UART and USB while the resume signal is active.

## Build and flash

The release archive contains the Host image. Build the Device image from the
same version of the source tree.

```sh
mise run esp:install
mise run firmware:build
mise run device-firmware:build

HIDSHIFT_HOST_PORT=/dev/serial/by-id/<host> mise run firmware:flash
HIDSHIFT_HOST_PORT=/dev/serial/by-id/<host> mise run device-firmware:flash
```

Both flash tasks use DIO at 80 MHz. The Device task finds the Super Mini by its
USB-Serial-JTAG identity. If the
port is hidden by HID, it asks the connected Host S3 to hand off the USB PHY.
For the first update from older firmware, hold BOOT while pressing and
releasing RESET, then release BOOT when prompted. The task waits for the
Device to re-enumerate as USB HID on the same port after flashing.

The default `HIDSHIFT_DEVICE_UPDATE_MODE=usb-jtag` uses the standard USB
reset-to-download sequence. Set `HIDSHIFT_DEVICE_UPDATE_MODE=force-download`
to enter ROM from the Device firmware and clear the boot flag after flashing.

Host S3 connects to the USB Hub. Device S3 connects its native USB port to the
Wired PC. Device USB contains HID only; use Host S3 BLE management during
Mirror mode.

For a non-suspend hardware check, build Device S3 with `--features
hardware-e2e`. Its boot-only register self-test prints the following line on
the Device S3 USB-UART and then continues normal enumeration:

```text
@HIDSHIFT-REMOTE-WAKE:clear-before=true,asserted=true,cleared=true
```

This verifies the PHY clock ungate and DCTL Remote Wakeup signal read-back.
For Wired latency measurements, use the [Wired and Mirror E2E suite](../e2e/README.md#wired-and-mirror-e2e).

## Management

```sh
hidshiftctl --ble target status
hidshiftctl --ble target usb
hidshiftctl --ble target ble 1
hidshiftctl --ble mirror list
hidshiftctl --ble mirror select 0
hidshiftctl --ble mirror clear
```

The Web UI shows routing and Mirror candidates only when firmware reports the
dual-S3 capability. It stays connected over BLE during USB
detach/re-enumeration.

## Recovery

Device S3 validates and stores profiles transactionally in two flash slots.
Invalid images preserve the current presentation. A UART link that is missing
for 1.5 seconds or uses an incompatible protocol falls back to `HIDShift Wired`.
Profile activation holds USB detached for 100 ms so the PC can detect the
descriptor change.
