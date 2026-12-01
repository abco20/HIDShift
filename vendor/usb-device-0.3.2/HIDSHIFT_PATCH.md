# HIDShift local patch

This is `usb-device` 0.3.2 with a minimal deferred EP0 extension used only by
the Device S3 firmware.

The patch adds:

- `ControlIn::defer` and `ControlOut::defer`;
- `UsbDevice::{complete_control_in, complete_control_out,
  reject_deferred_control}`;
- preservation of the EP0 response state while a Mirror control request
  crosses the SPI link;
- a configurable non-zero `bConfigurationValue` that is advertised and
  handled by the core `GET_CONFIGURATION`/`SET_CONFIGURATION` state machine.

The Device firmware enables the upstream `control-buffer-256` feature to
forward HID Feature reports up to the inter-chip protocol limit.
