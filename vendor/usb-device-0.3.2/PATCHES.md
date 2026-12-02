# Local patches

Based on [usb-device 0.3.2](https://crates.io/crates/usb-device/0.3.2).
Redistributed under [LICENSE](LICENSE).

- `src/class.rs`, `src/control_pipe.rs`, and `src/device.rs` allow a USB class
  to defer an EP0 IN or OUT request while the Device S3 forwards it over SPI.
  `UsbDevice` exposes pending-state inspection, completion in either direction,
  and explicit rejection. The core leaves the response pending until the class
  completes or rejects it, a new SETUP arrives, or the bus resets.
- `src/device_builder.rs`, `src/descriptor.rs`, and `src/device.rs` let callers
  set the single configuration's `bConfigurationValue`, which defaults to 1.
  Callers must supply a nonzero value. The value is used in generated
  descriptors and in the core `GET_CONFIGURATION` and `SET_CONFIGURATION`
  handlers.

The Device S3 firmware selects this copy through `[patch.crates-io]` and enables
the upstream `control-buffer-256` feature for forwarded HID Feature reports.
