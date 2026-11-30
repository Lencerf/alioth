# Formal Specification for Alioth VirtIO-vsock State Machines

This directory contains an executable Lean 4 specification and machine-checked
proofs for Alioth's two-layer Sans-I/O `UdsVsock` state machines:

- `VsockSm/Conn.lean` — Layer 1 (`ConnSm`, mirroring
  `alioth/src/virtio/dev/vsock/uds_vsock/conn.rs`):
  - Wrapping `UInt32` credit arithmetic (`peerFree_le_peerBufAlloc`)
  - Writable-interest invariant (`wantWritable_iff`)
  - RX payload bounds & header-only RX non-spinning (`nextRxOp_rw_bounds`,
    `nextRxOp_zero_payload_not_rw`, `nextRxOp_pendingRst`,
    `nextRxOp_creditUpdate_priority`)
  - `drain_rx` progress on `WouldBlock` and `EOF`
    (`onRxRwComplete_wouldBlock_clears_readable`,
    `onRxRwComplete_eof_clears_writable`, `onHostEof_clears`)
  - Host EOF reap-before-`REQUEST` vs `PendingRst`-after-`REQUEST`
  - TX pending cap enforcement (`onGuestTxRw_cap_enforced`,
    `onGuestTxRw_accept_within_cap`, `onHostTxProgress_hostLost_resets`)
  - Shutdown flag validity & full-shutdown reset (`onGuestShutdown_full_closes`,
    `onGuestShutdown_preserves_valid`)
- `VsockSm/Muxer.lean` — Layer 2 (`MuxerSm`, mirroring
  `alioth/src/virtio/dev/vsock/uds_vsock/muxer.rs`):
  - Every transition preserves `Bounded` (`connections.length ≤ MAX_CONNS` and
    `orphanRsts.length ≤ MAX_ORPHAN_RSTS`)
  - `pollRx` orphan-`RST` priority (`pollRx_orphan_priority`), `RxWork.data`
    length safety (`pollRx_data_bounds`), and header-only descriptor
    termination (`pollRx_zero_payload_not_data`)
  - Device reset completeness (`reset_clears_all`)
- `VsockSm/TraceRunner.lean` + `Main.lean` — compiled native oracle
  (`vsock-oracle`) used by Rust differential conformance tests in
  `alioth/src/virtio/dev/vsock/uds_vsock/conformance_test.rs`.

## Building & Checking Proofs

```bash
cd formal/vsock
lake build
```

## Running Differential Conformance Tests

```bash
cargo test -p alioth virtio::dev::vsock::uds_vsock::conformance_test
```

When `lake` (or a prebuilt `formal/vsock/.lake/build/bin/vsock-oracle`) is
available, the conformance test executes thousands of randomized and
adversarial traces against both the Rust state machines and the Lean 4 oracle
and asserts bit-for-bit agreement on every step. On hosts without Lean 4, the
same traces still verify all Rust invariants and checked-in golden expectations.
