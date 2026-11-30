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

import VsockSm.Conn

/-!
# Layer 2: Pure Multi-Connection VirtIO-vsock Muxer State Machine (`MuxerSm`)

Executable Lean 4 specification mirroring
`alioth/src/virtio/dev/vsock/uds_vsock/muxer.rs`, together with machine-checked proofs
of resource bounding (`MAX_CONNS`, `MAX_ORPHAN_RSTS`), `pollRx` priority and
payload-bound safety, and device reset completeness.
-/

namespace VsockSm

def vsockCidHost : UInt32 := 2
def firstEphemeralPort : UInt32 := 1024
def maxConns : Nat := 1024
def maxOrphanRsts : Nat := 256

abbrev ConnKey := UInt32 × UInt32
abbrev ConnToken := Nat

inductive VsockOp where
  | request
  | response
  | rst
  | shutdown
  | rw
  | creditUpdate
  | creditRequest
  deriving DecidableEq, Repr

structure VsockHeader where
  srcCid : UInt32
  dstCid : UInt32
  srcPort : UInt32
  dstPort : UInt32
  len : UInt32 := 0
  op : VsockOp
  flags : UInt32 := 0
  bufAlloc : UInt32 := 0
  fwdCnt : UInt32 := 0
  deriving DecidableEq, Repr

inductive RxWork where
  | header (hdr : VsockHeader)
  | rstAndClose (key : ConnKey) (token : ConnToken) (hdr : VsockHeader)
  | data (key : ConnKey) (maxLen : UInt32) (hdr : VsockHeader)
  deriving DecidableEq, Repr

/-! ### Total Association-List Helpers -/

def assocGet [BEq α] (l : List (α × β)) (k : α) : Option β :=
  match l with
  | [] => none
  | (k', v) :: rest => if k' == k then some v else assocGet rest k

def assocContains [BEq α] (l : List (α × β)) (k : α) : Bool :=
  (assocGet l k).isSome

def assocSet [BEq α] (l : List (α × β)) (k : α) (v : β) : List (α × β) :=
  match l with
  | [] => [(k, v)]
  | (k', v') :: rest =>
    if k' == k then (k, v) :: rest else (k', v') :: assocSet rest k v

def assocRemove [BEq α] (l : List (α × β)) (k : α) : List (α × β) :=
  l.filter (fun p => !(p.1 == k))

def assocModify [BEq α] (l : List (α × β)) (k : α) (f : β → β) : List (α × β) :=
  match l with
  | [] => []
  | (k', v) :: rest =>
    if k' == k then (k', f v) :: rest else (k', v) :: assocModify rest k f

theorem assocSet_length_le [BEq α] (l : List (α × β)) (k : α) (v : β) :
    (assocSet l k v).length ≤ l.length + 1 := by
  induction l with
  | nil => simp [assocSet]
  | cons hd tl ih =>
    rcases hd with ⟨k', v'⟩
    unfold assocSet
    split
    · simp
    · simp only [List.length_cons]
      omega

theorem assocRemove_length_le [BEq α] (l : List (α × β)) (k : α) :
    (assocRemove l k).length ≤ l.length := by
  unfold assocRemove
  exact List.length_filter_le _ _

theorem assocModify_length [BEq α] (l : List (α × β)) (k : α) (f : β → β) :
    (assocModify l k f).length = l.length := by
  induction l with
  | nil => rfl
  | cons hd tl ih =>
    rcases hd with ⟨k', v⟩
    unfold assocModify
    split <;> simp [ih]

/-! ### `MuxerSm` State & Transitions -/

structure MuxerSm where
  guestCid : UInt32
  connections : List (ConnKey × ConnSm)
  tokens : List (ConnToken × ConnKey)
  keyToToken : List (ConnKey × ConnToken)
  hostPorts : List (UInt32 × UInt32)
  orphanRsts : List ConnKey
  rxRr : List ConnKey
  nextPort : UInt32
  deriving DecidableEq, Repr

namespace MuxerSm

def new (guestCid : UInt32) : MuxerSm :=
  { guestCid := guestCid
    connections := []
    tokens := []
    keyToToken := []
    hostPorts := []
    orphanRsts := []
    rxRr := []
    nextPort := firstEphemeralPort }

def lookupToken (m : MuxerSm) (token : ConnToken) : Option ConnKey :=
  assocGet m.tokens token

def conn (m : MuxerSm) (key : ConnKey) : Option ConnSm :=
  assocGet m.connections key

def len (m : MuxerSm) : Nat :=
  m.connections.length

def orphanRstLen (m : MuxerSm) : Nat :=
  m.orphanRsts.length

def makeHdr (m : MuxerSm) (hostPort guestPort : UInt32) (op : VsockOp)
    (bufAlloc fwdCnt : UInt32) : VsockHeader :=
  { srcCid := vsockCidHost
    dstCid := m.guestCid
    srcPort := hostPort
    dstPort := guestPort
    len := 0
    op := op
    flags := 0
    bufAlloc := bufAlloc
    fwdCnt := fwdCnt }

def enqueueOrphanRst (m : MuxerSm) (key : ConnKey) : MuxerSm :=
  if m.orphanRsts.length < maxOrphanRsts then
    { m with orphanRsts := m.orphanRsts ++ [key] }
  else
    m

/-- Probe from `port` wrapping around `UInt32` until finding a port absent
from `hostPorts`. Fuel `hostPorts.length + 1` is always sufficient because
`hostPorts.length ≤ maxConns < 2^32`. -/
def findFreePort (hostPorts : List (UInt32 × UInt32)) (port : UInt32) :
    Nat → Option UInt32
  | 0 => none
  | fuel + 1 =>
    if assocContains hostPorts port then
      findFreePort hostPorts (port + 1) fuel
    else
      some port

def allocatePort (m : MuxerSm) : MuxerSm × Option UInt32 :=
  match findFreePort m.hostPorts m.nextPort (m.hostPorts.length + 1) with
  | none => (m, none)
  | some port => ({ m with nextPort := port + 1 }, some port)

def insertConn (m : MuxerSm) (token : ConnToken) (key : ConnKey) (c : ConnSm) : MuxerSm :=
  let hostPort := key.1
  let curCount := (assocGet m.hostPorts hostPort).getD 0
  { m with
    connections := assocSet m.connections key c
    tokens := assocSet m.tokens token key
    keyToToken := assocSet m.keyToToken key token
    hostPorts := assocSet m.hostPorts hostPort (curCount + 1)
    rxRr := m.rxRr ++ [key] }

def removeConn (m : MuxerSm) (key : ConnKey) : MuxerSm × Option ConnToken :=
  if !assocContains m.connections key then
    (m, none)
  else
    let token := assocGet m.keyToToken key
    let tokens' := match token with
      | some t => assocRemove m.tokens t
      | none => m.tokens
    let hostPort := key.1
    let hostPorts' := match assocGet m.hostPorts hostPort with
      | some cnt =>
        if cnt <= 1 then assocRemove m.hostPorts hostPort
        else assocSet m.hostPorts hostPort (cnt - 1)
      | none => m.hostPorts
    let m' := { m with
      connections := assocRemove m.connections key
      tokens := tokens'
      keyToToken := assocRemove m.keyToToken key
      hostPorts := hostPorts'
      rxRr := m.rxRr.filter (fun k => !(k == key)) }
    (m', token)

def onHostConnect (m : MuxerSm) (token : ConnToken) (guestPort bufAlloc : UInt32) :
    MuxerSm × Option ConnKey :=
  if m.connections.length >= maxConns then
    (m, none)
  else
    let (m1, optPort) := m.allocatePort
    match optPort with
    | none => (m1, none)
    | some hostPort =>
      let key := (hostPort, guestPort)
      if assocContains m1.connections key then
        (m1, none)
      else
        (m1.insertConn token key (ConnSm.newHostInitiated bufAlloc), some key)

def canAcceptGuestRequest (m : MuxerSm) (key : ConnKey) : MuxerSm × Bool :=
  if m.connections.length >= maxConns || assocContains m.connections key then
    (m.enqueueOrphanRst key, false)
  else
    (m, true)

def onGuestRequestConnected (m : MuxerSm) (token : ConnToken) (key : ConnKey)
    (bufAlloc : UInt32) (credit : PeerCredit) : MuxerSm :=
  if m.connections.length >= maxConns || assocContains m.connections key then
    m
  else
    m.insertConn token key (ConnSm.newGuestInitiated bufAlloc credit)

def onGuestRequestFailed (m : MuxerSm) (key : ConnKey) : MuxerSm :=
  m.enqueueOrphanRst key

def onGuestResponse (m : MuxerSm) (key : ConnKey) (credit : PeerCredit) :
    MuxerSm × GuestResponseDecision :=
  match assocGet m.connections key with
  | none => (m, .ignore)
  | some c =>
    let (c', dec) := c.onGuestResponse credit
    ({ m with connections := assocModify m.connections key (fun _ => c') }, dec)

def onGuestRst (m : MuxerSm) (key : ConnKey) : MuxerSm × Option ConnToken :=
  m.removeConn key

def onGuestShutdown (m : MuxerSm) (key : ConnKey) (credit : PeerCredit) (flags : UInt32) :
    MuxerSm × Option ConnToken :=
  match assocGet m.connections key with
  | none => (m, none)
  | some c =>
    let (c', dec) := c.onGuestShutdown credit flags
    let m1 := { m with connections := assocModify m.connections key (fun _ => c') }
    match dec with
    | .keepOpen => (m1, none)
    | .closeAndRst =>
      let (m2, tok) := m1.removeConn key
      (m2.enqueueOrphanRst key, tok)

def onGuestCreditUpdate (m : MuxerSm) (key : ConnKey) (credit : PeerCredit) : MuxerSm :=
  { m with connections := assocModify m.connections key (fun c => c.onGuestCreditUpdate credit) }

def onGuestCreditRequest (m : MuxerSm) (key : ConnKey) (credit : PeerCredit) : MuxerSm :=
  if assocContains m.connections key then
    { m with connections := assocModify m.connections key (fun c => c.onGuestCreditRequest credit) }
  else
    m.enqueueOrphanRst key

def onGuestTxRw (m : MuxerSm) (key : ConnKey) (credit : PeerCredit) (len : UInt32) :
    MuxerSm × TxRwDecision :=
  match assocGet m.connections key with
  | none => (m, .ignore)
  | some c =>
    let (c', dec) := c.onGuestTxRw credit len
    ({ m with connections := assocModify m.connections key (fun _ => c') }, dec)

def onGuestTxMalformed (m : MuxerSm) (key : ConnKey) : MuxerSm :=
  { m with connections := assocModify m.connections key ConnSm.forceReset }

def onHostTxProgress (m : MuxerSm) (key : ConnKey)
    (acceptedBytes remainingPending : UInt32) (hostLost : Bool) : MuxerSm :=
  { m with
    connections := assocModify m.connections key
      (fun c => c.onHostTxProgress acceptedBytes remainingPending hostLost) }

def onHostReadable (m : MuxerSm) (key : ConnKey) (rxDescAvail : Bool) :
    MuxerSm × HostReadableDecision :=
  match assocGet m.connections key with
  | none => (m, .ignore)
  | some c =>
    let (c', dec) := c.onHostReadable rxDescAvail
    ({ m with connections := assocModify m.connections key (fun _ => c') }, dec)

def onHostEof (m : MuxerSm) (key : ConnKey) : MuxerSm × Option ConnToken :=
  match assocGet m.connections key with
  | none => (m, none)
  | some c =>
    let (c', reapNow) := c.onHostEof
    let m1 := { m with connections := assocModify m.connections key (fun _ => c') }
    if reapNow then m1.removeConn key else (m1, none)

/-- Round-robin scan over `rxRr` looking for an `Established` connection ready
to emit `ConnRxOp.rw` with `maxPayload > 0`. -/
def pollRxDataLoop (m : MuxerSm) (maxPayload : UInt32) :
    Nat → List ConnKey → List ConnKey × Option RxWork
  | 0, rr => (rr, none)
  | _ + 1, [] => ([], none)
  | n + 1, key :: rest =>
    let rr' := rest ++ [key]
    match assocGet m.connections key with
    | some c =>
      match c.nextRxOp maxPayload with
      | some (.rw maxLen bufAlloc fwdCnt) =>
        let hdr := m.makeHdr key.1 key.2 .rw bufAlloc fwdCnt
        (rr', some (.data key maxLen hdr))
      | _ => pollRxDataLoop m maxPayload n rr'
    | none => pollRxDataLoop m maxPayload n rr'

/-- Pull the next highest-priority RX work item for an RX descriptor with
`maxPayload` writable payload bytes. -/
def pollRx (m : MuxerSm) (maxPayload : UInt32) : MuxerSm × Option RxWork :=
  -- 1. Stateless orphan RSTs.
  match m.orphanRsts with
  | key :: rest =>
    let hdr := m.makeHdr key.1 key.2 .rst 0 0
    ({ m with orphanRsts := rest }, some (.header hdr))
  | [] =>
    -- 2. PendingRst connections.
    match m.rxRr.find? (fun k =>
      match assocGet m.connections k with
      | some c => c.state == .pendingRst
      | none => false) with
    | some key =>
      let hdr := m.makeHdr key.1 key.2 .rst 0 0
      let (m1, optTok) := m.removeConn key
      match optTok with
      | some tok => (m1, some (.rstAndClose key tok hdr))
      | none => (m1, some (.header hdr))
    | none =>
      -- 3. Pending REQUEST / RESPONSE handshakes.
      match m.rxRr.find? (fun k =>
        match assocGet m.connections k with
        | some c => c.state == .hostPendingRequest || c.state == .guestPendingResponse
        | none => false) with
      | some key =>
        match assocGet m.connections key with
        | some c =>
          match c.nextRxOp maxPayload with
          | some (.request bufAlloc) =>
            let m1 := { m with
              connections := assocModify m.connections key ConnSm.onRxRequestSent }
            let hdr := m1.makeHdr key.1 key.2 .request bufAlloc 0
            (m1, some (.header hdr))
          | some (.response bufAlloc fwdCnt) =>
            let m1 := { m with
              connections := assocModify m.connections key ConnSm.onRxResponseSent }
            let hdr := m1.makeHdr key.1 key.2 .response bufAlloc fwdCnt
            (m1, some (.header hdr))
          | _ => (m, none)
        | none => (m, none)
      | none =>
        -- 4. Pending CREDIT_UPDATE packets.
        match m.rxRr.find? (fun k =>
          match assocGet m.connections k with
          | some c =>
            match c.nextRxOp maxPayload with
            | some (.creditUpdate _ _) => true
            | _ => false
          | none => false) with
        | some key =>
          match assocGet m.connections key with
          | some c =>
            match c.nextRxOp maxPayload with
            | some (.creditUpdate bufAlloc fwdCnt) =>
              let m1 := { m with
                connections := assocModify m.connections key ConnSm.onRxCreditUpdateSent }
              let hdr := m1.makeHdr key.1 key.2 .creditUpdate bufAlloc fwdCnt
              (m1, some (.header hdr))
            | _ => (m, none)
          | none => (m, none)
        | none =>
          -- 5. Round-robin data transfer (requires maxPayload > 0).
          if maxPayload == 0 then
            (m, none)
          else
            let (rr', work) := pollRxDataLoop m maxPayload m.rxRr.length m.rxRr
            ({ m with rxRr := rr' }, work)

def onRxRwComplete (m : MuxerSm) (key : ConnKey) (nread : UInt32) (wouldBlock eof : Bool) :
    MuxerSm :=
  { m with
    connections := assocModify m.connections key
      (fun c => c.onRxRwComplete nread wouldBlock eof) }

def reset (m : MuxerSm) : MuxerSm × List ConnToken :=
  let toks := m.tokens.map Prod.fst
  (MuxerSm.new m.guestCid, toks)

/-! ### Machine-Checked Invariants for Layer 2 (`MuxerSm`) -/

/-- Core resource-bounding invariant: active connections never exceed
`MAX_CONNS`, and queued orphan RSTs never exceed `MAX_ORPHAN_RSTS`. -/
def Bounded (m : MuxerSm) : Prop :=
  m.connections.length ≤ maxConns ∧ m.orphanRsts.length ≤ maxOrphanRsts

theorem new_bounded (cid : UInt32) : (MuxerSm.new cid).Bounded := by
  simp [Bounded, MuxerSm.new, maxConns, maxOrphanRsts]

theorem enqueueOrphanRst_preserves_bounded (m : MuxerSm) (key : ConnKey) (hb : m.Bounded) :
    (m.enqueueOrphanRst key).Bounded := by
  rcases hb with ⟨hc, ho⟩
  unfold enqueueOrphanRst
  split
  · rename_i hlt
    exact ⟨hc, by simp; omega⟩
  · exact ⟨hc, ho⟩

theorem removeConn_preserves_bounded (m : MuxerSm) (key : ConnKey) (hb : m.Bounded) :
    (m.removeConn key).1.Bounded := by
  rcases hb with ⟨hc, ho⟩
  unfold removeConn
  split
  · exact ⟨hc, ho⟩
  · refine ⟨?_, ho⟩
    exact Nat.le_trans (assocRemove_length_le m.connections key) hc

theorem allocatePort_preserves_bounded (m : MuxerSm) (hb : m.Bounded) :
    (m.allocatePort).1.Bounded := by
  unfold allocatePort
  cases findFreePort m.hostPorts m.nextPort (m.hostPorts.length + 1) <;> exact hb

theorem onHostConnect_preserves_bounded (m : MuxerSm) (tok : ConnToken)
    (guestPort bufAlloc : UInt32) (hb : m.Bounded) :
    (m.onHostConnect tok guestPort bufAlloc).1.Bounded := by
  unfold onHostConnect
  split
  · exact hb
  · rename_i hlt
    have hlt' : m.connections.length < maxConns := by omega
    have hb1 : (m.allocatePort).1.Bounded := allocatePort_preserves_bounded m hb
    have hlen1 : (m.allocatePort).1.connections.length = m.connections.length := by
      unfold allocatePort
      cases findFreePort m.hostPorts m.nextPort (m.hostPorts.length + 1) <;> rfl
    cases halloc : m.allocatePort with
    | mk m1 optPort =>
      rw [halloc] at hb1 hlen1
      dsimp only at hb1 hlen1 ⊢
      cases optPort with
      | none => exact hb1
      | some hp =>
        dsimp only
        split
        · exact hb1
        · refine ⟨?_, hb1.2⟩
          unfold insertConn
          dsimp only
          have hset := assocSet_length_le m1.connections (hp, guestPort)
            (ConnSm.newHostInitiated bufAlloc)
          omega

theorem canAcceptGuestRequest_preserves_bounded (m : MuxerSm) (key : ConnKey) (hb : m.Bounded) :
    (m.canAcceptGuestRequest key).1.Bounded := by
  unfold canAcceptGuestRequest
  split
  · exact enqueueOrphanRst_preserves_bounded m key hb
  · exact hb

theorem onGuestRequestConnected_preserves_bounded (m : MuxerSm) (tok : ConnToken)
    (key : ConnKey) (bufAlloc : UInt32) (credit : PeerCredit) (hb : m.Bounded) :
    (m.onGuestRequestConnected tok key bufAlloc credit).Bounded := by
  unfold onGuestRequestConnected
  split
  · exact hb
  · rename_i hnot
    have hlt : m.connections.length < maxConns := by
      simp only [Bool.or_eq_true, decide_eq_true_eq, not_or] at hnot
      omega
    refine ⟨?_, hb.2⟩
    unfold insertConn
    dsimp only
    have hset := assocSet_length_le m.connections key (ConnSm.newGuestInitiated bufAlloc credit)
    omega

theorem onGuestRequestFailed_preserves_bounded (m : MuxerSm) (key : ConnKey) (hb : m.Bounded) :
    (m.onGuestRequestFailed key).Bounded :=
  enqueueOrphanRst_preserves_bounded m key hb

theorem onGuestResponse_preserves_bounded (m : MuxerSm) (key : ConnKey) (credit : PeerCredit)
    (hb : m.Bounded) : (m.onGuestResponse key credit).1.Bounded := by
  unfold onGuestResponse
  cases assocGet m.connections key with
  | none => exact hb
  | some c =>
    exact ⟨by simp [assocModify_length, hb.1], hb.2⟩

theorem onGuestRst_preserves_bounded (m : MuxerSm) (key : ConnKey) (hb : m.Bounded) :
    (m.onGuestRst key).1.Bounded :=
  removeConn_preserves_bounded m key hb

theorem onGuestShutdown_preserves_bounded (m : MuxerSm) (key : ConnKey) (credit : PeerCredit)
    (flags : UInt32) (hb : m.Bounded) :
    (m.onGuestShutdown key credit flags).1.Bounded := by
  unfold onGuestShutdown
  cases assocGet m.connections key with
  | none => exact hb
  | some c =>
    dsimp only
    have hb1 : ({ m with
        connections := assocModify m.connections key (fun _ => (c.onGuestShutdown credit flags).1)
      }).Bounded := ⟨by simp [assocModify_length, hb.1], hb.2⟩
    cases (c.onGuestShutdown credit flags).2 with
    | keepOpen => exact hb1
    | closeAndRst =>
      dsimp only
      exact enqueueOrphanRst_preserves_bounded _ key (removeConn_preserves_bounded _ key hb1)

theorem onGuestCreditUpdate_preserves_bounded (m : MuxerSm) (key : ConnKey) (credit : PeerCredit)
    (hb : m.Bounded) : (m.onGuestCreditUpdate key credit).Bounded :=
  ⟨by simp [onGuestCreditUpdate, assocModify_length, hb.1], hb.2⟩

theorem onGuestCreditRequest_preserves_bounded (m : MuxerSm) (key : ConnKey) (credit : PeerCredit)
    (hb : m.Bounded) : (m.onGuestCreditRequest key credit).Bounded := by
  unfold onGuestCreditRequest
  split
  · exact ⟨by simp [assocModify_length, hb.1], hb.2⟩
  · exact enqueueOrphanRst_preserves_bounded m key hb

theorem onGuestTxRw_preserves_bounded (m : MuxerSm) (key : ConnKey) (credit : PeerCredit)
    (len : UInt32) (hb : m.Bounded) : (m.onGuestTxRw key credit len).1.Bounded := by
  unfold onGuestTxRw
  cases assocGet m.connections key with
  | none => exact hb
  | some c => exact ⟨by simp [assocModify_length, hb.1], hb.2⟩

theorem onGuestTxMalformed_preserves_bounded (m : MuxerSm) (key : ConnKey) (hb : m.Bounded) :
    (m.onGuestTxMalformed key).Bounded :=
  ⟨by simp [onGuestTxMalformed, assocModify_length, hb.1], hb.2⟩

theorem onHostTxProgress_preserves_bounded (m : MuxerSm) (key : ConnKey)
    (acc rem : UInt32) (lost : Bool) (hb : m.Bounded) :
    (m.onHostTxProgress key acc rem lost).Bounded :=
  ⟨by simp [onHostTxProgress, assocModify_length, hb.1], hb.2⟩

theorem onHostReadable_preserves_bounded (m : MuxerSm) (key : ConnKey) (avail : Bool)
    (hb : m.Bounded) : (m.onHostReadable key avail).1.Bounded := by
  unfold onHostReadable
  cases assocGet m.connections key with
  | none => exact hb
  | some c => exact ⟨by simp [assocModify_length, hb.1], hb.2⟩

theorem onHostEof_preserves_bounded (m : MuxerSm) (key : ConnKey) (hb : m.Bounded) :
    (m.onHostEof key).1.Bounded := by
  unfold onHostEof
  cases assocGet m.connections key with
  | none => exact hb
  | some c =>
    dsimp only
    have hb1 : ({ m with
        connections := assocModify m.connections key (fun _ => (c.onHostEof).1)
      }).Bounded := ⟨by simp [assocModify_length, hb.1], hb.2⟩
    split
    · exact removeConn_preserves_bounded _ key hb1
    · exact hb1

theorem onRxRwComplete_preserves_bounded (m : MuxerSm) (key : ConnKey)
    (nread : UInt32) (wb eof : Bool) (hb : m.Bounded) :
    (m.onRxRwComplete key nread wb eof).Bounded :=
  ⟨by simp [onRxRwComplete, assocModify_length, hb.1], hb.2⟩

theorem pollRx_preserves_bounded (m : MuxerSm) (maxPayload : UInt32) (hb : m.Bounded) :
    (m.pollRx maxPayload).1.Bounded := by
  unfold pollRx
  cases horph : m.orphanRsts with
  | cons key rest =>
    refine ⟨hb.1, ?_⟩
    have ho : (key :: rest).length ≤ maxOrphanRsts := horph ▸ hb.2
    simp only [List.length_cons] at ho
    dsimp only
    omega
  | nil =>
    dsimp only
    cases m.rxRr.find? _ with
    | some key =>
      dsimp only
      have hrem := removeConn_preserves_bounded m key hb
      cases (m.removeConn key).2 <;> exact hrem
    | none =>
      dsimp only
      cases m.rxRr.find? _ with
      | some key =>
        dsimp only
        cases assocGet m.connections key with
        | none => exact hb
        | some c =>
          dsimp only
          cases c.nextRxOp maxPayload with
          | none => exact hb
          | some op =>
            cases op with
            | request _ => exact ⟨by dsimp only; rw [assocModify_length]; exact hb.1, by simp [maxOrphanRsts]⟩
            | response _ _ => exact ⟨by dsimp only; rw [assocModify_length]; exact hb.1, by simp [maxOrphanRsts]⟩
            | _ => exact hb
      | none =>
        dsimp only
        cases m.rxRr.find? _ with
        | some key =>
          dsimp only
          cases assocGet m.connections key with
          | none => exact hb
          | some c =>
            dsimp only
            cases c.nextRxOp maxPayload with
            | none => exact hb
            | some op =>
              cases op with
              | creditUpdate _ _ => exact ⟨by dsimp only; rw [assocModify_length]; exact hb.1, by simp [maxOrphanRsts]⟩
              | _ => exact hb
        | none =>
          dsimp only
          split
          · exact hb
          · exact ⟨hb.1, by simp [maxOrphanRsts]⟩

/-- Device reset empties all tables and restores `nextPort = firstEphemeralPort`. -/
theorem reset_clears_all (m : MuxerSm) :
    let m' := (m.reset).1
    m'.Bounded ∧ m'.connections = [] ∧ m'.tokens = [] ∧ m'.keyToToken = [] ∧
    m'.hostPorts = [] ∧ m'.orphanRsts = [] ∧ m'.rxRr = [] ∧
    m'.nextPort = firstEphemeralPort := by
  simp [reset, MuxerSm.new, Bounded, maxConns, maxOrphanRsts]

/-- `pollRx` always gives highest priority to queued orphan `RST`s without
modifying the active connection table. -/
theorem pollRx_orphan_priority (m : MuxerSm) (key : ConnKey) (rest : List ConnKey)
    (maxPayload : UInt32) (h : m.orphanRsts = key :: rest) :
    m.pollRx maxPayload =
      ({ m with orphanRsts := rest }, some (.header (m.makeHdr key.1 key.2 .rst 0 0))) := by
  simp [pollRx, h]

/-- Every `RxWork.data` produced by `pollRxDataLoop` has `0 < maxLen ≤ maxPayload`
and an `RW` header. -/
theorem pollRxDataLoop_data_bounds (m : MuxerSm) (maxPayload : UInt32)
    (fuel : Nat) (rr : List ConnKey) (key : ConnKey) (maxLen : UInt32) (hdr : VsockHeader)
    (h : (pollRxDataLoop m maxPayload fuel rr).2 = some (.data key maxLen hdr)) :
    0 < maxLen ∧ maxLen ≤ maxPayload ∧ hdr.op = .rw := by
  induction fuel generalizing rr with
  | zero => cases h
  | succ n ih =>
    cases rr with
    | nil => cases h
    | cons k rest =>
      unfold pollRxDataLoop at h
      cases hget : assocGet m.connections k with
      | none =>
        simp only [hget] at h
        exact ih (rest ++ [k]) h
      | some c =>
        simp only [hget] at h
        cases hop : c.nextRxOp maxPayload with
        | some op =>
          cases op with
          | rw ml ba fc =>
            simp only [hop] at h
            injection h with hEq
            cases hEq
            have ⟨hpos, _, hle, _, _⟩ := ConnSm.nextRxOp_rw_bounds c maxPayload maxLen ba fc hop
            exact ⟨hpos, hle, rfl⟩
          | _ =>
            simp only [hop] at h
            exact ih (rest ++ [k]) h
        | none =>
          simp only [hop] at h
          exact ih (rest ++ [k]) h

/-- Every `RxWork.data` emitted by `pollRx` satisfies `0 < maxLen ≤ maxPayload`
and has `op = .rw`. -/
theorem pollRx_data_bounds (m : MuxerSm) (maxPayload : UInt32)
    (key : ConnKey) (maxLen : UInt32) (hdr : VsockHeader)
    (h : (m.pollRx maxPayload).2 = some (.data key maxLen hdr)) :
    0 < maxLen ∧ maxLen ≤ maxPayload ∧ hdr.op = .rw := by
  unfold pollRx at h
  cases horph : m.orphanRsts with
  | cons _ _ => simp [horph] at h
  | nil =>
    simp only [horph] at h
    cases h1 : m.rxRr.find? (fun k =>
      match assocGet m.connections k with
      | some c => c.state == .pendingRst
      | none => false) with
    | some k =>
      simp only [h1] at h
      cases hrem : m.removeConn k with
      | mk m1 optTok =>
        rw [hrem] at h
        cases optTok <;> simp at h
    | none =>
      simp only [h1] at h
      cases h2 : m.rxRr.find? (fun k =>
        match assocGet m.connections k with
        | some c => c.state == .hostPendingRequest || c.state == .guestPendingResponse
        | none => false) with
      | some k =>
        simp only [h2] at h
        cases hg : assocGet m.connections k with
        | none => simp [hg] at h
        | some c =>
          simp only [hg] at h
          cases hop : c.nextRxOp maxPayload with
          | none => simp [hop] at h
          | some op => cases op <;> simp [hop] at h
      | none =>
        simp only [h2] at h
        cases h3 : m.rxRr.find? (fun k =>
          match assocGet m.connections k with
          | some c =>
            match c.nextRxOp maxPayload with
            | some (.creditUpdate _ _) => true
            | _ => false
          | none => false) with
        | some k =>
          simp only [h3] at h
          cases hg : assocGet m.connections k with
          | none => simp [hg] at h
          | some c =>
            simp only [hg] at h
            cases hop : c.nextRxOp maxPayload with
            | none => simp [hop] at h
            | some op => cases op <;> simp [hop] at h
        | none =>
          simp only [h3] at h
          split at h
          · simp at h
          · exact pollRxDataLoop_data_bounds m maxPayload m.rxRr.length m.rxRr key maxLen hdr h

/-- A header-only RX descriptor (`maxPayload = 0`) never elicits `RxWork.data`
from `pollRx`, guaranteeing termination of `UdsVsock::drain_rx`. -/
theorem pollRx_zero_payload_not_data (m : MuxerSm) (key : ConnKey)
    (maxLen : UInt32) (hdr : VsockHeader) :
    (m.pollRx 0).2 ≠ some (.data key maxLen hdr) := by
  intro h
  have ⟨hpos, hle, _⟩ := pollRx_data_bounds m 0 key maxLen hdr h
  have h1 : (0 : UInt32).toNat < maxLen.toNat := hpos
  have h2 : maxLen.toNat ≤ (0 : UInt32).toNat := hle
  omega

end MuxerSm
end VsockSm
