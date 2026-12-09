# Local patches

Based on [embassy-usb-synopsys-otg 0.4.0](https://crates.io/crates/embassy-usb-synopsys-otg/0.4.0).
Redistributed under the MIT option in [LICENSE-MIT](LICENSE-MIT).

- `src/host.rs` retains per-channel IRQ events. Cancelled transfers detach
  receive buffers and prevent stale IN rearming. Dropped pipes reserve their
  channel until hardware acknowledges the halt.
- Channel halts, FIFO flushes, and repeated periodic/PRE IRQ loss have bounded
  waits or retries. Recovery ends the root session, wakes transfers and waits
  for old pipes to be released, resets the controller, and redetects the device.
  `OtgHostPortControl` also exposes explicit recovery and root-port
  suspend/resume, pausing transfers across suspension.
- Periodic scheduling follows the endpoint interval and retries transient
  transaction errors. The full-speed PHY uses the 6 MHz timing for low-speed
  root devices. Behind a full-speed hub, low-speed transfers use PRE with a
  FIFO turn order and a new frame after the previous channel halts. The driver
  programs hub/port split routing for devices behind a high-speed hub.
- The manifest and lockfile add host-test dependencies for a mock Embassy timer
  and a standard-library critical section. The register-backed tests exercise
  channel retirement, recovery, PRE scheduling, and root-port timing.

The Host S3 firmware selects this copy through `[patch.crates-io]`.
