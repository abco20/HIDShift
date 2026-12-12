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
  grant, and transport submission. Immediate notifications propagate host and
  controller send errors. Queue draining skips PDUs for disconnected links.
- ACL transmit credits are controller-wide. Grants reserve credits and refund
  unused reservations. Each connection tracks submitted fragments until HCI
  completion or disconnect, which releases credits to senders on all links.
  Controller reset invalidates old grants and flushes link state.
  `Connection::acl_tx_state` preserves the counts before disconnect returns
  credits. A full event queue yields to the terminal disconnect event.
  `Connection::wait_for_transmitted_packets` waits for that link's outstanding
  fragments before HIDShift ends a manually paused link.
- `host.rs` and `channel_manager.rs` count ACL fragments from encoded L2CAP
  lengths, rounding each PDU independently and counting its header once.
- The GATT client inbox accepts packets during MTU exchange or while the receive
  task runs. Full inboxes drop incoming packets. Disconnect, slot reuse, and
  receiver cancellation release queued packets to the packet pool.
- `attribute_server.rs` makes `CccdTable::set_notify` public so HIDShift can
  restore subscription bits for a connected peer.
- The security manager retains the peer's public or static-random identity
  address type in `BondInformation` and applies encryption changes to the
  matching pairing session. When a stored bond restores link encryption, the
  host emits `BondedEncryptionEstablished` through both the connection and
  GATT event APIs without waiting for ATT activity. Unit tests cover bonded
  reconnection and identity address types.
- The single pairing session records its connection handle. Only that link's
  disconnect clears it, and SMP from another link starts a fresh session.
  Upstream cleared the session on any disconnect, so rejected reconnect
  attempts from other bonded peers aborted an in-progress pairing.
- `Stack::remove_bond_information` removes a live bond in one fallible
  security-manager borrow. It reports a retryable `Busy` error during a borrow
  conflict. The unit test covers contention, removal, and replacement without
  disturbing the other bond or the active pairing session.
- `Peripheral::wait_for_advertising_idle` waits for the runner's HCI Disable
  Advertising acknowledgement after cancellation so the application can
  safely update controller filter and resolving lists.

The Host S3 firmware selects this copy through `[patch.crates-io]`. The crate's
standalone `tests/gatt.rs` requires a platform-specific serial adapter argument.
