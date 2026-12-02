# Local patch

Based on [embassy-usb-host 0.1.0](https://crates.io/crates/embassy-usb-host/0.1.0).
Redistributed under the MIT option in [LICENSE-MIT](LICENSE-MIT).

Hold the bus address in a reservation until enumeration succeeds. Errors and
future cancellation release it while the enumeration mutex is still held.
