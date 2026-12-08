# HIDShift management protocol v1

This protocol is under development. Compatibility is not guaranteed until the
format is declared stable.

The product-level v1 envelope is variable length and transport neutral. Its
header contains magic `HS`, protocol version, frame kind, 16-bit request ID,
node ID, flags, and payload length; CRC-16/CCITT-FALSE follows the payload.
`src/management/frame.rs` is the host-tested envelope codec. Debug UART can use
COBS plus a zero delimiter. The envelope is designed for a BLE adapter
to fragment the same logical frame at the ATT boundary.

The shipping request/response adapter accepts fixed 20-byte v1 messages during
the firmware transition. Its status payload distinguishes a retrying/degraded
flash backend from healthy persistent storage. The user-facing
wired transport is a vendor-defined HID interface (`usage page 0xff60`, `usage
0x61`) with report IDs `0x10` request, `0x11` response, and `0x12` event. UART
hexadecimal `@HIDSHIFT:` and `@HIDSHIFT-EVENT:` lines carry local debugging,
hardware E2E, and Device update requests.

## GATT service

| Item | UUID | Properties |
| --- | --- | --- |
| Service | `7f510000-1b15-4f0d-9f4b-5b6d4f3a0001` | — |
| Request | `7f510001-1b15-4f0d-9f4b-5b6d4f3a0001` | write, write without response, encrypted |
| Response | `7f510002-1b15-4f0d-9f4b-5b6d4f3a0001` | read, notify, encrypted |
| Event | `7f510003-1b15-4f0d-9f4b-5b6d4f3a0001` | notify, encrypted |

Clients subscribe before writing. Byte 0 is version 1, byte 1 is the client
request ID, byte 2 is opcode/result, and subsequent bytes contain a length and
typed payload. `src/management/codec.rs` is the authoritative codec and rejects
unknown versions, opcodes, types, lengths, setting IDs, and scopes.

Supported command families are status, select, pairing start/cancel, forget,
host info/name/timing, USB device chunks, diagnostics, history, schema, and
single and batch setting reads and setting writes. Response payloads carry
explicit tags. Result codes distinguish invalid host, missing host, existing
bond, invalid name, invalid setting, missing indexed item, and internal errors.
USB device payloads include the input profile ID used as the target for
input-scoped settings. Only connected USB devices are enumerated; profiles are
retained independently for reconnection.

Capability bit 1 (`companion_events`) exposes the Event characteristic and
`GET_CLIENT_SESSION`. A status event contains a wrapping 16-bit sequence and
only invalidates the client's snapshot; clients fetch status again before
showing a route-change notification. The same event is emitted as an HID input
report, so a USB-connected Companion does not poll for normal changes. Initial
synchronization and reconnection establish a silent baseline.

Clients select Wired USB and BLE destinations with `SELECT_OUTPUT_TARGET`
and read their state with `GET_OUTPUT_TARGET_STATUS`. Mirror configuration uses
`GET_MIRROR_CANDIDATE`, `SET_MIRROR_TARGET`, and `CLEAR_MIRROR_TARGET`.

Output and Mirror selections are independent persisted values. Selecting BLE
keeps the Mirror target but presents neutral Fallback USB. Mirror operations
are asynchronous. Status reports
selected/active targets, availability, presentation, and operation ID.

`DISCONNECT_HOST` (`0x18`) pauses reconnects for a bonded BLE slot and ends
its link while preserving the bond. If the slot was selected, the device sends
release reports and switches to the next ready destination, or selects Wired
when none is ready. `CONNECT_HOST` (`0x19`) resumes connections for the slot
without selecting it. The pause state is saved per slot and restored at boot.
Global `auto_reconnect` controls automatic reconnects for unpaused slots.
`CONNECT_HOST` also lets a slot reconnect for the current boot when global
automatic reconnect is disabled.

Both commands take one host-slot byte and return status. An out-of-range slot
returns `InvalidHost`, and an empty or unbonded slot returns `HostNotFound`.
Both commands return `Unavailable` if persistent storage is unavailable.
Bit 4 (`0x10`) of the host flags in Status and Host Info means reconnect is
paused. Selecting a paused slot returns `Unavailable` until it is resumed.

`ENTER_DEVICE_UPDATE_MODE` (opcode `0x16`, one payload byte) is available on
the dual-S3 Host management UART. Mode `0` returns the Device PHY to
USB-Serial-JTAG and mode `1` enters ROM download. An `Ok` response with no
payload means the Device acknowledged the link request. `Unavailable` means
the link could not complete the request or the Device lacks the optional
update capability. BLE and Wired HID reject this command.

The vendor HID management collection is part of the standard HIDShift fallback
presentation. An exact mirrored presentation intentionally does not append a
HIDShift interface; management remains available through Host S3 BLE while it
is active.

`src/settings.rs` declares the settings schema once. CLI and Web use the same
compiled descriptors and verify the firmware schema version/count/hash before
showing values. Wire IDs are stable numeric values; display labels and command
keys are not used as persistent identifiers.

For `GET_SETTINGS_BATCH` (opcode `0x17`), the three request payload bytes are
scope, target ID, and zero-based index within that scope. The response has tag
`0x0c` and a 15-byte payload with scope in the high nibble and target ID in the
low nibble of byte 5, the echoed index in byte 6, and 13 packed value bytes. Use the
matching schema's order and bit widths to read unsigned values least-significant
bit first. A page contains every consecutive setting applicable to the target
that fits. Use the index of
the first value that did not fit as the next cursor, and stop at the end of the
scope.

## Input profiles and destination settings

Input profiles retain physical-layout and device-correction settings for up to
eight USB devices. Destination settings are separate and target Wired USB or a
BLE host slot; they hold the host layout, modifier policy, key/consumer remaps,
and exact shortcut remaps. Mirror raw forwarding does not use these normalized
input settings.
