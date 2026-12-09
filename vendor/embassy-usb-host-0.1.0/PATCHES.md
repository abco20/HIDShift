# Local patches

Based on [embassy-usb-host 0.1.0](https://crates.io/crates/embassy-usb-host/0.1.0).
Redistributed under the MIT option in [LICENSE-MIT](LICENSE-MIT).

- `src/lib.rs` reserves the USB address until enumeration succeeds. Errors and
  cancelled futures release it while the enumeration lock is held. The address
  bitmap includes index 127, and enumeration checks the configuration buffer
  before slicing it for the header read.
- `src/class/hid_report.rs` tracks separate Input offsets for the full Report ID
  space, validates descriptor item boundaries and stack operations, and checks
  field capacity, bit arithmetic, and signed and unsigned extraction. Usage lists
  are read from the descriptor without a fixed-size list buffer. Layouts that
  cannot be represented, including sparse Arrays and alternate usage sets, return
  an error through `try_parse`. The existing `parse` API returns an empty layout
  on error, which keeps partial layouts out of firmware decoding.
- The standalone `Cargo.lock` is from the published crate and supports
  `cargo test --locked` for the vendor tests.

The root workspace and Host S3 firmware select this copy through
`[patch.crates-io]`.
