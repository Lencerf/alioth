-- Copyright 2026 Google LLC
--
-- Licensed under the Apache License, Version 2.0 (the "License");
-- you may not use this file except in compliance with the License.
-- You may obtain a copy of the License at
--
--     https://www.apache.org/licenses/LICENSE-2.0
--
-- Unless required by applicable law or agreed to in writing, software
-- distributed under the License is distributed on an "AS IS" BASIS,
-- WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
-- See the License for the specific language governing permissions and
-- limitations under the License.

/-!
# Layer 1: Pure Per-Connection VirtIO-vsock State Machine (`ConnSm`)

Executable Lean 4 specification mirroring
`alioth/src/virtio/dev/vsock/uds_vsock/conn.rs`, together with machine-checked proofs
of its core safety, credit-bounding, and progress invariants.
-/

namespace VsockSm

/-- Maximum value representable in `UInt32` (`u32::MAX`). -/
def u32MaxNat : Nat := 4294967295

/-- Saturating addition on `UInt32` (`u32::saturating_add`). -/
def u32SatAdd (a b : UInt32) : UInt32 :=
  UInt32.ofNat (min (a.toNat + b.toNat) u32MaxNat)

/-- Saturating subtraction on `UInt32` (`u32::saturating_sub`). -/
def u32SatSub (a b : UInt32) : UInt32 :=
  if a >= b then a - b else 0

/-- Saturating multiplication on `UInt32` (`u32::saturating_mul`). -/
def u32SatMul (a b : UInt32) : UInt32 :=
  UInt32.ofNat (min (a.toNat * b.toNat) u32MaxNat)

theorem u32SatSub_le_left (a b : UInt32) : u32SatSub a b ≤ a := by
  unfold u32SatSub
  split
  · rename_i h
    have hle : b.toNat ≤ a.toNat := h
    change (a - b).toNat ≤ a.toNat
    rw [UInt32.toNat_sub_of_le a b hle]
    omega
  · exact UInt32.zero_le

theorem u32SatAdd_toNat (a b : UInt32) :
    (u32SatAdd a b).toNat = min (a.toNat + b.toNat) u32MaxNat := by
  unfold u32SatAdd u32MaxNat
  rw [UInt32.toNat_ofNat']
  have h : min (a.toNat + b.toNat) 4294967295 < UInt32.size := by
    change min (a.toNat + b.toNat) 4294967295 < 4294967296
    omega
  exact Nat.mod_eq_of_lt h

theorem u32_min_le_left (a b : UInt32) : min a b ≤ a := by
  show (if a ≤ b then a else b) ≤ a
  split
  · exact UInt32.le_refl a
  · rename_i h
    have hlt : b.toNat < a.toNat := by
      have : ¬ (a.toNat ≤ b.toNat) := h
      omega
    exact Nat.le_of_lt hlt

theorem u32_min_le_right (a b : UInt32) : min a b ≤ b := by
  show (if a ≤ b then a else b) ≤ b
  split
  · assumption
  · exact UInt32.le_refl b

/-- Minimum upper bound on queued guest->host bytes (`MIN_TX_PENDING_CAP`). -/
def minTxPendingCap : UInt32 := 65536

/-- Shutdown flag bitmask (`ShutdownFlag`: RECEIVE = 1, SEND = 2, ALL = 3). -/
def shutdownReceive : UInt32 := 1
def shutdownSend : UInt32 := 2
def shutdownAll : UInt32 := 3

def truncateShutdownFlags (raw : UInt32) : UInt32 :=
  raw &&& shutdownAll

/-- Peer credit snapshot extracted from an incoming guest `VsockHeader`. -/
structure PeerCredit where
  bufAlloc : UInt32 := 0
  fwdCnt : UInt32 := 0
  deriving DecidableEq, Repr

/-- Lifecycle state of a single stream vsock connection. -/
inductive ConnState where
  | hostPendingRequest
  | hostRequested
  | guestPendingResponse
  | established
  | shutdown (flags : UInt32)
  | pendingRst
  deriving DecidableEq, Repr

/-- Next RX virtqueue packet this connection wants to emit. -/
inductive ConnRxOp where
  | rst
  | request (bufAlloc : UInt32)
  | response (bufAlloc fwdCnt : UInt32)
  | creditUpdate (bufAlloc fwdCnt : UInt32)
  | rw (maxLen bufAlloc fwdCnt : UInt32)
  deriving DecidableEq, Repr

inductive GuestResponseDecision where
  | ignore
  | sendHostAck
  deriving DecidableEq, Repr

inductive GuestShutdownDecision where
  | keepOpen
  | closeAndRst
  deriving DecidableEq, Repr

inductive TxRwDecision where
  | ignore
  | accept
  | reset
  deriving DecidableEq, Repr

inductive HostReadableDecision where
  | ignore
  | checkEofOnly
  | tryDrainRx
  deriving DecidableEq, Repr

/-- Pure, total per-connection VirtIO-vsock stream state machine (`ConnSm`). -/
structure ConnSm where
  state : ConnState
  bufAlloc : UInt32
  fwdCnt : UInt32
  lastFwdCnt : UInt32
  txCnt : UInt32
  peerBufAlloc : UInt32
  peerFwdCnt : UInt32
  creditUpdatePending : Bool
  txPendingLen : UInt32
  writableRegistered : Bool
  hostReadable : Bool
  hostEof : Bool
  deriving DecidableEq, Repr

namespace ConnSm

def newHostInitiated (bufAlloc : UInt32) : ConnSm :=
  { state := .hostPendingRequest
    bufAlloc := bufAlloc
    fwdCnt := 0
    lastFwdCnt := 0
    txCnt := 0
    peerBufAlloc := 0
    peerFwdCnt := 0
    creditUpdatePending := false
    txPendingLen := 0
    writableRegistered := false
    hostReadable := false
    hostEof := false }

def newGuestInitiated (bufAlloc : UInt32) (credit : PeerCredit) : ConnSm :=
  { state := .guestPendingResponse
    bufAlloc := bufAlloc
    fwdCnt := 0
    lastFwdCnt := 0
    txCnt := 0
    peerBufAlloc := credit.bufAlloc
    peerFwdCnt := credit.fwdCnt
    creditUpdatePending := false
    txPendingLen := 0
    writableRegistered := false
    hostReadable := false
    hostEof := false }

def newEstablished (bufAlloc : UInt32) (credit : PeerCredit) : ConnSm :=
  { newGuestInitiated bufAlloc credit with state := .established }

def maxTxPending (c : ConnSm) : UInt32 :=
  max (u32SatMul c.bufAlloc 2) minTxPendingCap

def peerFree (c : ConnSm) : UInt32 :=
  let inflight := c.txCnt - c.peerFwdCnt
  u32SatSub c.peerBufAlloc inflight

def wantWritable (c : ConnSm) : Bool :=
  (c.state == .established) && (c.txPendingLen > 0) && !c.hostEof

def needsCreditUpdate (c : ConnSm) : Bool :=
  let unacked := c.fwdCnt - c.lastFwdCnt
  (unacked > 0) && (u32SatSub c.bufAlloc unacked <= c.bufAlloc / 2)

def updatePeerCredit (c : ConnSm) (credit : PeerCredit) : ConnSm :=
  { c with peerBufAlloc := credit.bufAlloc, peerFwdCnt := credit.fwdCnt }

def onGuestResponse (c : ConnSm) (credit : PeerCredit) : ConnSm × GuestResponseDecision :=
  if c.state != .hostRequested then
    (c, .ignore)
  else
    let c' := c.updatePeerCredit credit
    let c'' := { c' with
      state := .established
      hostReadable := if !c'.hostEof then true else c'.hostReadable }
    (c'', .sendHostAck)

def onGuestShutdown (c : ConnSm) (credit : PeerCredit) (incomingFlags : UInt32) :
    ConnSm × GuestShutdownDecision :=
  let c1 := c.updatePeerCredit credit
  let prev := match c1.state with
    | .shutdown f => f
    | _ => 0
  let flags := prev ||| truncateShutdownFlags incomingFlags
  if flags == shutdownAll then
    let c2 := { c1 with
      txPendingLen := 0
      creditUpdatePending := false
      hostReadable := false
      state := .pendingRst }
    (c2, .closeAndRst)
  else
    ({ c1 with state := .shutdown flags }, .keepOpen)

def onGuestCreditUpdate (c : ConnSm) (credit : PeerCredit) : ConnSm :=
  c.updatePeerCredit credit

def onGuestCreditRequest (c : ConnSm) (credit : PeerCredit) : ConnSm :=
  let c1 := c.updatePeerCredit credit
  if !c1.hostEof && c1.state != .pendingRst then
    { c1 with creditUpdatePending := true }
  else
    c1

def onGuestTxRw (c : ConnSm) (credit : PeerCredit) (len : UInt32) : ConnSm × TxRwDecision :=
  if c.state != .established then
    (c, .ignore)
  else
    let c1 := c.updatePeerCredit credit
    if u32SatAdd c1.txPendingLen len > c1.maxTxPending then
      let c2 := { c1 with
        txPendingLen := 0
        creditUpdatePending := false
        hostReadable := false
        state := .pendingRst }
      (c2, .reset)
    else
      (c1, .accept)

def onHostTxProgress (c : ConnSm) (acceptedBytes remainingPending : UInt32) (hostLost : Bool) :
    ConnSm :=
  let c1 := { c with fwdCnt := c.fwdCnt + acceptedBytes }
  if hostLost then
    { c1 with
      hostEof := true
      hostReadable := false
      txPendingLen := 0
      creditUpdatePending := false
      state := .pendingRst }
  else
    let c2 := { c1 with txPendingLen := remainingPending }
    if c2.state == .established && c2.needsCreditUpdate then
      { c2 with creditUpdatePending := true }
    else
      c2

def onHostReadable (c : ConnSm) (rxDescAvail : Bool) : ConnSm × HostReadableDecision :=
  if c.hostEof then
    (c, .ignore)
  else
    match c.state with
    | .hostPendingRequest =>
      if rxDescAvail then (c, .tryDrainRx) else (c, .checkEofOnly)
    | .established =>
      let c1 := { c with hostReadable := true }
      if c1.peerFree == 0 then (c1, .checkEofOnly) else (c1, .tryDrainRx)
    | .hostRequested | .guestPendingResponse | .shutdown _ | .pendingRst =>
      ({ c with hostReadable := true }, .ignore)

def onHostEof (c : ConnSm) : ConnSm × Bool :=
  let c1 := { c with
    hostEof := true
    hostReadable := false
    txPendingLen := 0
    creditUpdatePending := false }
  if c.state == .hostPendingRequest then
    (c1, true)
  else
    ({ c1 with state := .pendingRst }, false)

def forceReset (c : ConnSm) : ConnSm :=
  { c with
    hostReadable := false
    txPendingLen := 0
    creditUpdatePending := false
    state := .pendingRst }

def nextRxOp (c : ConnSm) (maxPayload : UInt32) : Option ConnRxOp :=
  match c.state with
  | .pendingRst => some .rst
  | .hostPendingRequest => some (.request c.bufAlloc)
  | .guestPendingResponse => some (.response c.bufAlloc c.fwdCnt)
  | .established =>
    if c.creditUpdatePending then
      some (.creditUpdate c.bufAlloc c.fwdCnt)
    else if c.hostReadable then
      let maxLen := min c.peerFree maxPayload
      if maxLen > 0 then
        some (.rw maxLen c.bufAlloc c.fwdCnt)
      else
        none
    else
      none
  | .hostRequested | .shutdown _ =>
    if c.creditUpdatePending && !c.hostEof then
      some (.creditUpdate c.bufAlloc c.fwdCnt)
    else
      none

def onRxRequestSent (c : ConnSm) : ConnSm :=
  if c.state == .hostPendingRequest then { c with state := .hostRequested } else c

def onRxResponseSent (c : ConnSm) : ConnSm :=
  if c.state == .guestPendingResponse then
    { c with state := .established, lastFwdCnt := c.fwdCnt }
  else
    c

def onRxCreditUpdateSent (c : ConnSm) : ConnSm :=
  { c with lastFwdCnt := c.fwdCnt, creditUpdatePending := false }

def onRxRwComplete (c : ConnSm) (nread : UInt32) (wouldBlock eof : Bool) : ConnSm :=
  let c1 :=
    if nread > 0 then
      { c with
        txCnt := c.txCnt + nread
        lastFwdCnt := c.fwdCnt
        creditUpdatePending := false }
    else
      c
  let c2 := if wouldBlock then { c1 with hostReadable := false } else c1
  if eof then (c2.onHostEof).1 else c2

/-! ### Machine-Checked Invariants for Layer 1 (`ConnSm`) -/

/-- Peer free credit never exceeds the peer's advertised `buf_alloc`, even
under `u32` wraparound or forged `peer_fwd_cnt`. -/
theorem peerFree_le_peerBufAlloc (c : ConnSm) : c.peerFree ≤ c.peerBufAlloc :=
  u32SatSub_le_left c.peerBufAlloc (c.txCnt - c.peerFwdCnt)

/-- `wantWritable` holds if and only if the connection is `Established`,
has queued guest->host bytes, and has not seen host EOF. -/
theorem wantWritable_iff (c : ConnSm) :
    c.wantWritable = true ↔
      c.state = .established ∧ c.txPendingLen > 0 ∧ c.hostEof = false := by
  unfold wantWritable
  simp [Bool.and_eq_true, beq_iff_eq, and_assoc]

/-- Any `ConnRxOp.rw` emitted by `nextRxOp` has strictly positive `maxLen`
bounded by both `peerFree` and `maxPayload`, and occurs only in `Established`
state when `hostReadable = true`. -/
theorem nextRxOp_rw_bounds (c : ConnSm) (maxPayload maxLen bufAlloc fwdCnt : UInt32)
    (h : c.nextRxOp maxPayload = some (.rw maxLen bufAlloc fwdCnt)) :
    0 < maxLen ∧ maxLen ≤ c.peerFree ∧ maxLen ≤ maxPayload ∧
      c.state = .established ∧ c.hostReadable = true := by
  unfold nextRxOp at h
  cases hs : c.state <;> simp [hs] at h
  split at h
  · cases h
  · split at h
    · rename_i hread
      split at h
      · rename_i hpos
        injection h with hEq
        cases hEq
        refine ⟨hpos, ?_, ?_, rfl, hread⟩
        · exact u32_min_le_left c.peerFree maxPayload
        · exact u32_min_le_right c.peerFree maxPayload
      · cases h
    · cases h

/-- A header-only RX descriptor (`maxPayload = 0`) never elicits `ConnRxOp.rw`,
preventing infinite spin in the `drain_rx` loop. -/
theorem nextRxOp_zero_payload_not_rw (c : ConnSm) (maxLen bufAlloc fwdCnt : UInt32) :
    c.nextRxOp 0 ≠ some (.rw maxLen bufAlloc fwdCnt) := by
  intro h
  have ⟨hpos, _, hle, _, _⟩ := nextRxOp_rw_bounds c 0 maxLen bufAlloc fwdCnt h
  have h1 : (0 : UInt32).toNat < maxLen.toNat := hpos
  have h2 : maxLen.toNat ≤ (0 : UInt32).toNat := hle
  omega

/-- `PendingRst` always yields `ConnRxOp.rst` regardless of descriptor payload size. -/
theorem nextRxOp_pendingRst (c : ConnSm) (maxPayload : UInt32)
    (h : c.state = .pendingRst) : c.nextRxOp maxPayload = some .rst := by
  simp [nextRxOp, h]

/-- `Established` connections prioritize `CreditUpdate` ahead of `Rw`. -/
theorem nextRxOp_creditUpdate_priority (c : ConnSm) (maxPayload : UInt32)
    (hs : c.state = .established) (hc : c.creditUpdatePending = true) :
    c.nextRxOp maxPayload = some (.creditUpdate c.bufAlloc c.fwdCnt) := by
  simp [nextRxOp, hs, hc]

/-- Host EOF unconditionally disables `wantWritable`, zeroes `txPendingLen`,
marks `hostEof = true`, and clears `hostReadable`. -/
theorem onHostEof_clears (c : ConnSm) :
    (c.onHostEof).1.wantWritable = false ∧
    (c.onHostEof).1.txPendingLen = 0 ∧
    (c.onHostEof).1.hostEof = true ∧
    (c.onHostEof).1.hostReadable = false := by
  unfold onHostEof
  split <;> simp [wantWritable]

/-- When `onRxRwComplete` observes `WouldBlock`, `hostReadable` is cleared,
ensuring `drain_rx` makes strictly decreasing progress on that connection. -/
theorem onRxRwComplete_wouldBlock_clears_readable (c : ConnSm) (nread : UInt32) (eof : Bool) :
    (c.onRxRwComplete nread true eof).hostReadable = false := by
  unfold onRxRwComplete
  cases eof
  · split <;> simp
  · dsimp only
    exact (onHostEof_clears _).2.2.2

/-- When `onRxRwComplete` observes `eof = true`, the connection leaves
`Established`, clears `txPendingLen`, and clears `wantWritable`. -/
theorem onRxRwComplete_eof_clears_writable (c : ConnSm) (nread : UInt32) (wouldBlock : Bool) :
    (c.onRxRwComplete nread wouldBlock true).wantWritable = false ∧
    (c.onRxRwComplete nread wouldBlock true).txPendingLen = 0 ∧
    (c.onRxRwComplete nread wouldBlock true).hostEof = true := by
  unfold onRxRwComplete
  dsimp only
  have h := onHostEof_clears
    (if wouldBlock then
      { (if nread > 0 then
          { c with txCnt := c.txCnt + nread, lastFwdCnt := c.fwdCnt, creditUpdatePending := false }
        else c) with hostReadable := false }
    else
      if nread > 0 then
        { c with txCnt := c.txCnt + nread, lastFwdCnt := c.fwdCnt, creditUpdatePending := false }
      else c)
  exact ⟨h.1, h.2.1, h.2.2.1⟩

/-- Host EOF before `REQUEST` was ever sent signals immediate reap (`true`)
without emitting `RST`; in all other states it moves to `PendingRst` (`false`). -/
theorem onHostEof_hostPendingRequest_reaps (c : ConnSm)
    (h : c.state = .hostPendingRequest) :
    (c.onHostEof).2 = true ∧ (c.onHostEof).1.wantWritable = false := by
  simp [onHostEof, h, wantWritable]

theorem onHostEof_after_request_pendingRst (c : ConnSm)
    (h : c.state ≠ .hostPendingRequest) :
    (c.onHostEof).1.state = .pendingRst ∧
    (c.onHostEof).2 = false ∧
    (c.onHostEof).1.wantWritable = false := by
  simp [onHostEof, h, wantWritable]

/-- Exceeding `maxTxPending` on guest `RW` resets the connection and clears
`txPendingLen` and `wantWritable`. -/
theorem onGuestTxRw_cap_enforced (c : ConnSm) (credit : PeerCredit) (len : UInt32)
    (hs : c.state = .established)
    (hover : u32SatAdd c.txPendingLen len > c.maxTxPending) :
    let (c', dec) := c.onGuestTxRw credit len
    dec = .reset ∧ c'.state = .pendingRst ∧ c'.txPendingLen = 0 ∧ c'.wantWritable = false := by
  unfold onGuestTxRw
  simp only [hs, bne_self_eq_false, Bool.false_eq_true, ↓reduceIte]
  have hover' : u32SatAdd (c.updatePeerCredit credit).txPendingLen len >
      (c.updatePeerCredit credit).maxTxPending := hover
  simp [hover', wantWritable]

/-- When `onGuestTxRw` accepts a payload, `txPendingLen + len` is guaranteed
within `maxTxPending` (no silent overflow past the cap). -/
theorem onGuestTxRw_accept_within_cap (c : ConnSm) (credit : PeerCredit) (len : UInt32)
    (h : (c.onGuestTxRw credit len).2 = .accept) :
    c.state = .established ∧ u32SatAdd c.txPendingLen len ≤ c.maxTxPending := by
  unfold onGuestTxRw at h
  split at h
  · cases h
  · rename_i hs
    have hsEq : c.state = .established := by
      simpa [bne_iff_ne] using hs
    dsimp only [updatePeerCredit] at h
    split at h
    · cases h
    · rename_i hnot
      refine ⟨hsEq, ?_⟩
      change ¬ (c.maxTxPending.toNat < (u32SatAdd c.txPendingLen len).toNat) at hnot
      change (u32SatAdd c.txPendingLen len).toNat ≤ c.maxTxPending.toNat
      omega

/-- Host socket loss during TX flush unconditionally resets the connection
and disables writable interest. -/
theorem onHostTxProgress_hostLost_resets (c : ConnSm) (accepted remaining : UInt32) :
    let c' := c.onHostTxProgress accepted remaining true
    c'.state = .pendingRst ∧ c'.hostEof = true ∧ c'.txPendingLen = 0 ∧ c'.wantWritable = false := by
  simp [onHostTxProgress, wantWritable]

/-- Reachability predicate: any `shutdown f` flag value contains only bits in
`shutdownAll` (`RECEIVE | SEND`). -/
def ValidShutdownFlags (c : ConnSm) : Prop :=
  ∀ f, c.state = .shutdown f → f ≤ shutdownAll

private theorem u32_or_three_of_le_three (f : UInt32) (hf : f ≤ 3) : f ||| 3 = 3 := by
  apply UInt32.toNat_inj.mp
  change (f.toNat ||| 3) = 3
  have hfn : f.toNat ≤ 3 := hf
  match h : f.toNat, hfn with
  | 0, _ | 1, _ | 2, _ | 3, _ => decide

/-- Full guest `SHUTDOWN` (`RECEIVE | SEND`) on any valid state transitions to
`PendingRst`, clears pending state, and requests `closeAndRst`. -/
theorem onGuestShutdown_full_closes (c : ConnSm) (credit : PeerCredit)
    (hvalid : c.ValidShutdownFlags) :
    let (c', dec) := c.onGuestShutdown credit shutdownAll
    dec = .closeAndRst ∧ c'.state = .pendingRst ∧ c'.txPendingLen = 0 ∧ c'.wantWritable = false := by
  unfold onGuestShutdown
  dsimp only [updatePeerCredit]
  cases hs : c.state with
  | shutdown f =>
    have hf : f ≤ shutdownAll := hvalid f hs
    have hor : f ||| truncateShutdownFlags shutdownAll = shutdownAll :=
      u32_or_three_of_le_three f hf
    simp [hor, wantWritable]
  | _ =>
    simp [truncateShutdownFlags, shutdownAll, wantWritable]

private theorem nat_or_le_three (a b : Nat) (ha : a ≤ 3) (hb : b ≤ 3) : (a ||| b) ≤ 3 := by
  match a, b, ha, hb with
  | 0, 0, _, _ | 0, 1, _, _ | 0, 2, _, _ | 0, 3, _, _
  | 1, 0, _, _ | 1, 1, _, _ | 1, 2, _, _ | 1, 3, _, _
  | 2, 0, _, _ | 2, 1, _, _ | 2, 2, _, _ | 2, 3, _, _
  | 3, 0, _, _ | 3, 1, _, _ | 3, 2, _, _ | 3, 3, _, _ => decide

/-- `onGuestShutdown` always preserves `ValidShutdownFlags`. -/
theorem onGuestShutdown_preserves_valid (c : ConnSm) (credit : PeerCredit) (incoming : UInt32)
    (hvalid : c.ValidShutdownFlags) :
    (c.onGuestShutdown credit incoming).1.ValidShutdownFlags := by
  unfold onGuestShutdown ValidShutdownFlags
  intro f' hf'
  dsimp only [updatePeerCredit] at hf'
  have hinc : truncateShutdownFlags incoming ≤ shutdownAll := by
    unfold truncateShutdownFlags shutdownAll
    change (incoming.toNat &&& 3) ≤ 3
    exact Nat.and_le_right
  cases hs : c.state with
  | shutdown f =>
    simp only [hs] at hf'
    split at hf'
    · cases hf'
    · injection hf' with hEq
      subst hEq
      exact nat_or_le_three _ _ (hvalid f hs) hinc
  | _ =>
    simp only [hs] at hf'
    split at hf'
    · cases hf'
    · injection hf' with hEq
      subst hEq
      exact nat_or_le_three _ _ (by decide) hinc

end ConnSm
end VsockSm
