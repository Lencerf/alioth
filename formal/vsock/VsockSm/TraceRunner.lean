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
import VsockSm.Muxer

/-!
# Deterministic Trace Runner for Differential Conformance Testing

Executes line-oriented ASCII traces against the verified Lean 4 `ConnSm` and
`MuxerSm` specifications so Rust tests can verify bit-for-bit behavioral
equivalence across randomized and adversarial traces.
-/

namespace VsockSm.Trace

private def parseU32 (s : String) : UInt32 :=
  UInt32.ofNat (s.toNat?.getD 0)

private def parseNat (s : String) : Nat :=
  s.toNat?.getD 0

private def parseBool (s : String) : Bool :=
  s == "1"

private def fmtBool (b : Bool) : String :=
  if b then "1" else "0"

private def fmtState : ConnState → String
  | .hostPendingRequest => "host_pending_req"
  | .hostRequested => "host_requested"
  | .guestPendingResponse => "guest_pending_resp"
  | .established => "established"
  | .shutdown f => s!"shutdown({f.toNat})"
  | .pendingRst => "pending_rst"

def fmtConn (c : ConnSm) : String :=
  s!"st={fmtState c.state} ba={c.bufAlloc.toNat} fc={c.fwdCnt.toNat} lfc={c.lastFwdCnt.toNat} " ++
  s!"tc={c.txCnt.toNat} pba={c.peerBufAlloc.toNat} pfc={c.peerFwdCnt.toNat} " ++
  s!"cu={fmtBool c.creditUpdatePending} tpl={c.txPendingLen.toNat} " ++
  s!"hr={fmtBool c.hostReadable} he={fmtBool c.hostEof} " ++
  s!"ww={fmtBool c.wantWritable} pf={c.peerFree.toNat} ncu={fmtBool c.needsCreditUpdate}"

private def fmtGuestRespDec : GuestResponseDecision → String
  | .ignore => "ignore"
  | .sendHostAck => "send_host_ack"

private def fmtGuestShutDec : GuestShutdownDecision → String
  | .keepOpen => "keep_open"
  | .closeAndRst => "close_and_rst"

private def fmtTxRwDec : TxRwDecision → String
  | .ignore => "ignore"
  | .accept => "accept"
  | .reset => "reset"

private def fmtHostReadDec : HostReadableDecision → String
  | .ignore => "ignore"
  | .checkEofOnly => "check_eof_only"
  | .tryDrainRx => "try_drain_rx"

private def fmtOp : VsockOp → String
  | .request => "req"
  | .response => "resp"
  | .rst => "rst"
  | .shutdown => "shut"
  | .rw => "rw"
  | .creditUpdate => "cu"
  | .creditRequest => "cr"

private def fmtHdr (h : VsockHeader) : String :=
  s!"sc={h.srcCid.toNat},dc={h.dstCid.toNat},sp={h.srcPort.toNat},dp={h.dstPort.toNat}," ++
  s!"op={fmtOp h.op},ba={h.bufAlloc.toNat},fc={h.fwdCnt.toNat}"

private def fmtConnRxOp : Option ConnRxOp → String
  | none => "none"
  | some .rst => "rst"
  | some (.request ba) => s!"req {ba.toNat}"
  | some (.response ba fc) => s!"resp {ba.toNat} {fc.toNat}"
  | some (.creditUpdate ba fc) => s!"cu {ba.toNat} {fc.toNat}"
  | some (.rw ml ba fc) => s!"rw {ml.toNat} {ba.toNat} {fc.toNat}"

private def fmtKeyOpt : Option ConnKey → String
  | none => "none"
  | some (hp, gp) => s!"{hp.toNat}:{gp.toNat}"

private def fmtTokOpt : Option ConnToken → String
  | none => "none"
  | some t => s!"{t}"

private def fmtWork : Option RxWork → String
  | none => "none"
  | some (.header hdr) => s!"hdr {fmtHdr hdr}"
  | some (.rstAndClose (hp, gp) tok hdr) => s!"rst_close {hp.toNat}:{gp.toNat} {tok} {fmtHdr hdr}"
  | some (.data (hp, gp) ml hdr) => s!"data {hp.toNat}:{gp.toNat} {ml.toNat} {fmtHdr hdr}"

private def sortNats (xs : List Nat) : List Nat :=
  xs.mergeSort (· ≤ ·)

def stepConn (c : ConnSm) (parts : List String) : ConnSm × String :=
  match parts with
  | ["GUEST_RESPONSE", pba, pfc] =>
    let (c', d) := c.onGuestResponse { bufAlloc := parseU32 pba, fwdCnt := parseU32 pfc }
    (c', s!"DEC {fmtGuestRespDec d} | {fmtConn c'}")
  | ["GUEST_SHUTDOWN", pba, pfc, flags] =>
    let (c', d) := c.onGuestShutdown { bufAlloc := parseU32 pba, fwdCnt := parseU32 pfc } (parseU32 flags)
    (c', s!"DEC {fmtGuestShutDec d} | {fmtConn c'}")
  | ["GUEST_CREDIT_UPDATE", pba, pfc] =>
    let c' := c.onGuestCreditUpdate { bufAlloc := parseU32 pba, fwdCnt := parseU32 pfc }
    (c', s!"OK | {fmtConn c'}")
  | ["GUEST_CREDIT_REQUEST", pba, pfc] =>
    let c' := c.onGuestCreditRequest { bufAlloc := parseU32 pba, fwdCnt := parseU32 pfc }
    (c', s!"OK | {fmtConn c'}")
  | ["GUEST_TX_RW", pba, pfc, len] =>
    let (c', d) := c.onGuestTxRw { bufAlloc := parseU32 pba, fwdCnt := parseU32 pfc } (parseU32 len)
    (c', s!"DEC {fmtTxRwDec d} | {fmtConn c'}")
  | ["HOST_TX_PROGRESS", acc, rem, lost] =>
    let c' := c.onHostTxProgress (parseU32 acc) (parseU32 rem) (parseBool lost)
    (c', s!"OK | {fmtConn c'}")
  | ["HOST_READABLE", avail] =>
    let (c', d) := c.onHostReadable (parseBool avail)
    (c', s!"DEC {fmtHostReadDec d} | {fmtConn c'}")
  | ["HOST_EOF"] =>
    let (c', reap) := c.onHostEof
    (c', s!"REAP {fmtBool reap} | {fmtConn c'}")
  | ["FORCE_RESET"] =>
    let c' := c.forceReset
    (c', s!"OK | {fmtConn c'}")
  | ["NEXT_RX_OP", mp] =>
    (c, s!"OP {fmtConnRxOp (c.nextRxOp (parseU32 mp))}")
  | ["RX_REQUEST_SENT"] =>
    let c' := c.onRxRequestSent
    (c', s!"OK | {fmtConn c'}")
  | ["RX_RESPONSE_SENT"] =>
    let c' := c.onRxResponseSent
    (c', s!"OK | {fmtConn c'}")
  | ["RX_CREDIT_UPDATE_SENT"] =>
    let c' := c.onRxCreditUpdateSent
    (c', s!"OK | {fmtConn c'}")
  | ["RX_RW_COMPLETE", nread, wb, eof] =>
    let c' := c.onRxRwComplete (parseU32 nread) (parseBool wb) (parseBool eof)
    (c', s!"OK | {fmtConn c'}")
  | _ => (c, s!"ERR unknown_conn_cmd {parts}")

def stepMuxer (m : MuxerSm) (parts : List String) : MuxerSm × String :=
  match parts with
  | ["HOST_CONNECT", tok, gp, ba] =>
    let (m', keyOpt) := m.onHostConnect (parseNat tok) (parseU32 gp) (parseU32 ba)
    (m', s!"KEY {fmtKeyOpt keyOpt} len={m'.len} orphans={m'.orphanRstLen}")
  | ["CAN_ACCEPT_GUEST_REQUEST", hp, gp] =>
    let (m', ok) := m.canAcceptGuestRequest (parseU32 hp, parseU32 gp)
    (m', s!"ACCEPT {fmtBool ok} len={m'.len} orphans={m'.orphanRstLen}")
  | ["GUEST_REQUEST_CONNECTED", tok, hp, gp, ba, pba, pfc] =>
    let m' := m.onGuestRequestConnected (parseNat tok) (parseU32 hp, parseU32 gp) (parseU32 ba)
      { bufAlloc := parseU32 pba, fwdCnt := parseU32 pfc }
    (m', s!"OK len={m'.len} orphans={m'.orphanRstLen}")
  | ["GUEST_REQUEST_FAILED", hp, gp] =>
    let m' := m.onGuestRequestFailed (parseU32 hp, parseU32 gp)
    (m', s!"OK len={m'.len} orphans={m'.orphanRstLen}")
  | ["GUEST_RESPONSE", hp, gp, pba, pfc] =>
    let (m', dec) := m.onGuestResponse (parseU32 hp, parseU32 gp)
      { bufAlloc := parseU32 pba, fwdCnt := parseU32 pfc }
    (m', s!"DEC {fmtGuestRespDec dec} len={m'.len} orphans={m'.orphanRstLen}")
  | ["GUEST_RST", hp, gp] =>
    let (m', tok) := m.onGuestRst (parseU32 hp, parseU32 gp)
    (m', s!"TOK {fmtTokOpt tok} len={m'.len} orphans={m'.orphanRstLen}")
  | ["GUEST_SHUTDOWN", hp, gp, pba, pfc, flags] =>
    let (m', tok) := m.onGuestShutdown (parseU32 hp, parseU32 gp)
      { bufAlloc := parseU32 pba, fwdCnt := parseU32 pfc } (parseU32 flags)
    (m', s!"TOK {fmtTokOpt tok} len={m'.len} orphans={m'.orphanRstLen}")
  | ["GUEST_CREDIT_UPDATE", hp, gp, pba, pfc] =>
    let m' := m.onGuestCreditUpdate (parseU32 hp, parseU32 gp)
      { bufAlloc := parseU32 pba, fwdCnt := parseU32 pfc }
    (m', s!"OK len={m'.len} orphans={m'.orphanRstLen}")
  | ["GUEST_CREDIT_REQUEST", hp, gp, pba, pfc] =>
    let m' := m.onGuestCreditRequest (parseU32 hp, parseU32 gp)
      { bufAlloc := parseU32 pba, fwdCnt := parseU32 pfc }
    (m', s!"OK len={m'.len} orphans={m'.orphanRstLen}")
  | ["GUEST_TX_RW", hp, gp, pba, pfc, len] =>
    let (m', dec) := m.onGuestTxRw (parseU32 hp, parseU32 gp)
      { bufAlloc := parseU32 pba, fwdCnt := parseU32 pfc } (parseU32 len)
    (m', s!"DEC {fmtTxRwDec dec} len={m'.len} orphans={m'.orphanRstLen}")
  | ["GUEST_TX_MALFORMED", hp, gp] =>
    let m' := m.onGuestTxMalformed (parseU32 hp, parseU32 gp)
    (m', s!"OK len={m'.len} orphans={m'.orphanRstLen}")
  | ["HOST_TX_PROGRESS", hp, gp, acc, rem, lost] =>
    let m' := m.onHostTxProgress (parseU32 hp, parseU32 gp) (parseU32 acc) (parseU32 rem) (parseBool lost)
    (m', s!"OK len={m'.len} orphans={m'.orphanRstLen}")
  | ["HOST_READABLE", hp, gp, avail] =>
    let (m', dec) := m.onHostReadable (parseU32 hp, parseU32 gp) (parseBool avail)
    (m', s!"DEC {fmtHostReadDec dec} len={m'.len} orphans={m'.orphanRstLen}")
  | ["HOST_EOF", hp, gp] =>
    let (m', tok) := m.onHostEof (parseU32 hp, parseU32 gp)
    (m', s!"TOK {fmtTokOpt tok} len={m'.len} orphans={m'.orphanRstLen}")
  | ["POLL_RX", mp] =>
    let (m', work) := m.pollRx (parseU32 mp)
    (m', s!"WORK {fmtWork work} len={m'.len} orphans={m'.orphanRstLen}")
  | ["RX_RW_COMPLETE", hp, gp, nread, wb, eof] =>
    let m' := m.onRxRwComplete (parseU32 hp, parseU32 gp) (parseU32 nread) (parseBool wb) (parseBool eof)
    (m', s!"OK len={m'.len} orphans={m'.orphanRstLen}")
  | ["LOOKUP_TOKEN", tok] =>
    (m, s!"KEY {fmtKeyOpt (m.lookupToken (parseNat tok))}")
  | ["RESET"] =>
    let (m', toks) := m.reset
    let sorted := (sortNats toks).map toString
    (m', s!"RESET {String.intercalate "," sorted} len={m'.len} orphans={m'.orphanRstLen}")
  | _ => (m, s!"ERR unknown_muxer_cmd {parts}")

inductive Mode where
  | init
  | conn (c : ConnSm)
  | muxer (m : MuxerSm)

def runLines (lines : List String) : List String :=
  let rec go (mode : Mode) (rest : List String) (acc : List String) : List String :=
    match rest with
    | [] => acc.reverse
    | line :: tl =>
      let trimmed := line.trimAscii.toString
      if trimmed.isEmpty then
        go mode tl acc
      else
        let parts := trimmed.splitOn " " |>.filter (fun s => !s.isEmpty)
        match parts with
        | ["CONN_HOST", ba] =>
          let c := ConnSm.newHostInitiated (parseU32 ba)
          go (.conn c) tl (s!"STATE {fmtConn c}" :: acc)
        | ["CONN_GUEST", ba, pba, pfc] =>
          let c := ConnSm.newGuestInitiated (parseU32 ba)
            { bufAlloc := parseU32 pba, fwdCnt := parseU32 pfc }
          go (.conn c) tl (s!"STATE {fmtConn c}" :: acc)
        | ["MUXER", cid] =>
          let m := MuxerSm.new (parseU32 cid)
          go (.muxer m) tl (s!"MUXER len={m.len} orphans={m.orphanRstLen}" :: acc)
        | _ =>
          match mode with
          | .init => go .init tl (s!"ERR no_mode {trimmed}" :: acc)
          | .conn c =>
            let (c', out) := stepConn c parts
            go (.conn c') tl (out :: acc)
          | .muxer m =>
            let (m', out) := stepMuxer m parts
            go (.muxer m') tl (out :: acc)
  go .init lines []

end VsockSm.Trace
