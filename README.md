# HIDShift

HIDShift bridges USB keyboards, mice, and consumer controls to the selected
BLE or wired USB target. Host S3 handles USB inputs and BLE. Add a Device S3
for wired USB output and HID mirroring.

## Quick start

Hardware:

- ESP32-S3 for the Host
- USB OTG D- on GPIO19 and D+ on GPIO20
- Active-low control button on GPIO0
- A stable 5 V supply for the board and attached USB devices

Install the tools, build, and flash the standard image:

```sh
mise install
mise run esp:install
mise run firmware:flash
```

Direct HID devices, composite devices, and one level of USB hub are supported.
Pair a BLE host with a 3–8 second GPIO0 press, then use a short press to select it.
For wired USB output, follow the [Dual-S3 wiring and Device setup](docs/dual-s3.md).

## Controls

Actions occur when GPIO0 is released.

| Hold | Action |
| --- | --- |
| Less than 3 seconds | Select the next ready destination |
| 3–8 seconds | Pair a new destination |
| 8 seconds or longer | Forget the active destination |

## Management

The device can be managed over BLE or USB HID:

- `tools/hidshiftctl`: command-line interface
- `web`: Web Bluetooth / WebHID interface

```sh
cargo run --release --manifest-path tools/hidshiftctl/Cargo.toml -- status
mise run web:serve
```

## Development

The bridge core is `no_std` and tested on the host:

```sh
mise run host:ci
mise run firmware:check
```

Hardware tests are split by the equipment they require:

```sh
mise run e2e:pc
mise run e2e:radio
mise run e2e:dual
```

## Documentation

- [Management protocol](docs/management-protocol.md)
- [Dual-S3 wiring and behavior](docs/dual-s3.md)
- [Hardware E2E suites](e2e/README.md)
- [Change history](CHANGELOG.md)

## License

HIDShift is licensed under the MIT License. See [LICENSE](LICENSE) and
[THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).
