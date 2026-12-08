# Local patches

Based on [trouble-host 0.6.0](https://crates.io/crates/trouble-host/0.6.0).
Redistributed under the MIT option in [LICENSE-MIT](LICENSE-MIT).

- `connection.rs` exposes the LE L2CAP connection-parameter request for valid
  peripheral requests and uses it for the existing fallback. HIDShift can use
  that path when a central rejects the optional Link Layer procedure asynchronously.
- `attribute.rs` adds notification methods that can preserve the shared
  characteristic value or submit directly after draining older queued PDUs.
  `connection_manager.rs`, `host.rs`, and `lib.rs` add queue flushing, shared
  submission, and transmit observers for PDU preparation, dequeue, ACL credit
  grant, and transport submission. `Connection::wait_for_transmitted_packets`
  lets HIDShift wait for ACL credits before ending a manually paused link.
- `attribute_server.rs` makes `CccdTable::set_notify` public so HIDShift can
  restore subscription bits for a connected peer.
- The security manager retains the peer's public or static-random identity
  address type in `BondInformation` and applies encryption changes to the
  matching pairing session. When a stored bond restores link encryption, the
  host emits `BondedEncryptionEstablished` through both the connection and
  GATT event APIs without waiting for ATT activity. Unit tests cover bonded
  reconnection and identity address types.

The Host S3 firmware selects this copy through `[patch.crates-io]`. The crate's
standalone `tests/gatt.rs` requires a platform-specific serial adapter argument.
