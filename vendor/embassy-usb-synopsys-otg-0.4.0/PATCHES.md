# Local patches

Base crate: `embassy-usb-synopsys-otg` 0.4.0.

Upstream source: <https://github.com/embassy-rs/embassy>

License: `MIT OR Apache-2.0`. This copy is redistributed under the MIT option;
see [LICENSE-MIT](LICENSE-MIT).

`src/host.rs` carries the USB Host fixes required by this firmware:

- retain events for multiple active host channels instead of overwriting them
- detach cancelled transfers and wait asynchronously for channel halts before reuse
- preserve periodic endpoint scheduling from `bInterval`
- retry transient periodic transaction errors without losing channel state
- suspend and resume the root port while pausing every active host transfer
- program the 6 MHz PHY clock and frame interval for low-speed root-port devices
- serialize PRE transactions across channels and wait for a new frame after
  each halt when a full-speed hub serves a low-speed device

The repository uses this copy through `[patch.crates-io]` in the root
`Cargo.toml`. Host stress testing with a one-level hub, composite keyboard, and
full-speed mouse exercises these changes.
