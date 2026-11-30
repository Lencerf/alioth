// Copyright 2026 Google LLC
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Differential trace conformance tests comparing the Rust [`ConnSm`] and
//! [`MuxerSm`] implementations against the machine-checked Lean 4
//! specification under `formal/vsock/`.

use std::env;
use std::io::Write;
use std::num::Wrapping;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::OnceLock;

use crate::virtio::dev::vsock::uds_vsock::conn::{
    ConnRxOp, ConnSm, ConnState, GuestResponseDecision, GuestShutdownDecision,
    HostReadableDecision, PeerCredit, TxRwDecision,
};
use crate::virtio::dev::vsock::uds_vsock::muxer::{
    ConnKey, ConnToken, MAX_CONNS, MAX_ORPHAN_RSTS, MuxerSm, RxWork,
};
use crate::virtio::dev::vsock::{ShutdownFlag, VsockHeader, VsockOp};

/// Simple deterministic xorshift64 PRNG so tests need zero extra dependencies.
struct Rng(u64);

impl Rng {
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn range(&mut self, bound: usize) -> usize {
        (self.next_u64() as usize) % bound
    }

    fn bool(&mut self) -> bool {
        (self.next_u64() & 1) == 1
    }

    /// Pick interesting `u32` values biased toward boundaries and `u32::MAX` wraparound.
    fn interesting_u32(&mut self) -> u32 {
        match self.range(12) {
            0 => 0,
            1 => 1,
            2 => 64,
            3 => 512,
            4 => 4096,
            5 => 65536,
            6 => 131072,
            7 => u32::MAX - 15,
            8 => u32::MAX - 1,
            9 => u32::MAX,
            _ => (self.next_u64() & 0x3ffff) as u32,
        }
    }
}

fn fmt_bool(b: bool) -> &'static str {
    if b { "1" } else { "0" }
}

fn fmt_state(s: ConnState) -> String {
    match s {
        ConnState::HostPendingRequest => "host_pending_req".to_string(),
        ConnState::HostRequested => "host_requested".to_string(),
        ConnState::GuestPendingResponse => "guest_pending_resp".to_string(),
        ConnState::Established => "established".to_string(),
        ConnState::Shutdown { flags } => format!("shutdown({})", flags.bits()),
        ConnState::PendingRst => "pending_rst".to_string(),
    }
}

fn fmt_conn(c: &ConnSm) -> String {
    format!(
        "st={} ba={} fc={} lfc={} tc={} pba={} pfc={} cu={} tpl={} hr={} he={} ww={} pf={} ncu={}",
        fmt_state(c.state),
        c.buf_alloc,
        c.fwd_cnt.0,
        c.last_fwd_cnt.0,
        c.tx_cnt.0,
        c.peer_buf_alloc,
        c.peer_fwd_cnt.0,
        fmt_bool(c.credit_update_pending),
        c.tx_pending_len,
        fmt_bool(c.host_readable),
        fmt_bool(c.host_eof),
        fmt_bool(c.want_writable()),
        c.peer_free(),
        fmt_bool(c.needs_credit_update()),
    )
}

fn fmt_guest_resp_dec(d: GuestResponseDecision) -> &'static str {
    match d {
        GuestResponseDecision::Ignore => "ignore",
        GuestResponseDecision::SendHostAck => "send_host_ack",
    }
}

fn fmt_guest_shut_dec(d: GuestShutdownDecision) -> &'static str {
    match d {
        GuestShutdownDecision::KeepOpen => "keep_open",
        GuestShutdownDecision::CloseAndRst => "close_and_rst",
    }
}

fn fmt_tx_rw_dec(d: TxRwDecision) -> &'static str {
    match d {
        TxRwDecision::Ignore => "ignore",
        TxRwDecision::Accept => "accept",
        TxRwDecision::Reset => "reset",
    }
}

fn fmt_host_read_dec(d: HostReadableDecision) -> &'static str {
    match d {
        HostReadableDecision::Ignore => "ignore",
        HostReadableDecision::CheckEofOnly => "check_eof_only",
        HostReadableDecision::TryDrainRx => "try_drain_rx",
    }
}

fn fmt_op(op: VsockOp) -> &'static str {
    match op {
        VsockOp::REQUEST => "req",
        VsockOp::RESPONSE => "resp",
        VsockOp::RST => "rst",
        VsockOp::SHUTDOWN => "shut",
        VsockOp::RW => "rw",
        VsockOp::CREDIT_UPDATE => "cu",
        VsockOp::CREDIT_REQUEST => "cr",
        _ => "other",
    }
}

fn fmt_hdr(h: &VsockHeader) -> String {
    format!(
        "sc={},dc={},sp={},dp={},op={},ba={},fc={}",
        h.src_cid,
        h.dst_cid,
        h.src_port,
        h.dst_port,
        fmt_op(h.op),
        h.buf_alloc,
        h.fwd_cnt.0
    )
}

fn fmt_conn_rx_op(op: Option<ConnRxOp>) -> String {
    match op {
        None => "none".to_string(),
        Some(ConnRxOp::Rst) => "rst".to_string(),
        Some(ConnRxOp::Request { buf_alloc }) => format!("req {buf_alloc}"),
        Some(ConnRxOp::Response { buf_alloc, fwd_cnt }) => {
            format!("resp {buf_alloc} {}", fwd_cnt.0)
        }
        Some(ConnRxOp::CreditUpdate { buf_alloc, fwd_cnt }) => {
            format!("cu {buf_alloc} {}", fwd_cnt.0)
        }
        Some(ConnRxOp::Rw {
            max_len,
            buf_alloc,
            fwd_cnt,
        }) => format!("rw {max_len} {buf_alloc} {}", fwd_cnt.0),
    }
}

fn fmt_key_opt(k: Option<ConnKey>) -> String {
    match k {
        None => "none".to_string(),
        Some((hp, gp)) => format!("{hp}:{gp}"),
    }
}

fn fmt_tok_opt(t: Option<ConnToken>) -> String {
    match t {
        None => "none".to_string(),
        Some(ConnToken(n)) => n.to_string(),
    }
}

fn fmt_work(w: Option<RxWork>) -> String {
    match w {
        None => "none".to_string(),
        Some(RxWork::Header(hdr)) => format!("hdr {}", fmt_hdr(&hdr)),
        Some(RxWork::RstAndClose {
            key: (hp, gp),
            token: ConnToken(t),
            hdr,
        }) => format!("rst_close {hp}:{gp} {t} {}", fmt_hdr(&hdr)),
        Some(RxWork::Data {
            key: (hp, gp),
            max_len,
            hdr,
        }) => format!("data {hp}:{gp} {max_len} {}", fmt_hdr(&hdr)),
    }
}

fn assert_conn_invariants(c: &ConnSm) {
    assert!(c.peer_free() <= c.peer_buf_alloc);
    assert_eq!(
        c.want_writable(),
        c.state == ConnState::Established && c.tx_pending_len > 0 && !c.host_eof
    );
    assert!(!matches!(c.next_rx_op(0), Some(ConnRxOp::Rw { .. })));
    if c.state == ConnState::PendingRst {
        assert_eq!(c.next_rx_op(0), Some(ConnRxOp::Rst));
        assert_eq!(c.next_rx_op(4096), Some(ConnRxOp::Rst));
    }
    if let Some(ConnRxOp::Rw { max_len, .. }) = c.next_rx_op(512) {
        assert!(max_len > 0);
        assert!(max_len <= 512);
        assert!(max_len <= c.peer_free());
        assert_eq!(c.state, ConnState::Established);
        assert!(c.host_readable);
    }
}

fn assert_muxer_invariants(m: &MuxerSm) {
    assert!(m.len() <= MAX_CONNS);
    assert!(m.orphan_rst_len() <= MAX_ORPHAN_RSTS);
}

fn run_rust_trace(lines: &[String]) -> Vec<String> {
    enum Mode {
        Init,
        Conn(ConnSm),
        Muxer(Box<MuxerSm>),
    }

    let mut mode = Mode::Init;
    let mut out = Vec::with_capacity(lines.len());

    for raw in lines {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let p: Vec<&str> = trimmed.split_whitespace().collect();
        match p.as_slice() {
            ["CONN_HOST", ba] => {
                let c = ConnSm::new_host_initiated(ba.parse().unwrap());
                assert_conn_invariants(&c);
                out.push(format!("STATE {}", fmt_conn(&c)));
                mode = Mode::Conn(c);
                continue;
            }
            ["CONN_GUEST", ba, pba, pfc] => {
                let c = ConnSm::new_guest_initiated(
                    ba.parse().unwrap(),
                    PeerCredit {
                        buf_alloc: pba.parse().unwrap(),
                        fwd_cnt: Wrapping(pfc.parse().unwrap()),
                    },
                );
                assert_conn_invariants(&c);
                out.push(format!("STATE {}", fmt_conn(&c)));
                mode = Mode::Conn(c);
                continue;
            }
            ["MUXER", cid] => {
                let m = MuxerSm::new(cid.parse().unwrap());
                assert_muxer_invariants(&m);
                out.push(format!(
                    "MUXER len={} orphans={}",
                    m.len(),
                    m.orphan_rst_len()
                ));
                mode = Mode::Muxer(Box::new(m));
                continue;
            }
            _ => {}
        }

        match &mut mode {
            Mode::Init => panic!("command before mode header: {trimmed}"),
            Mode::Conn(c) => {
                let line = match p.as_slice() {
                    ["GUEST_RESPONSE", pba, pfc] => {
                        let d = c.on_guest_response(PeerCredit {
                            buf_alloc: pba.parse().unwrap(),
                            fwd_cnt: Wrapping(pfc.parse().unwrap()),
                        });
                        format!("DEC {} | {}", fmt_guest_resp_dec(d), fmt_conn(c))
                    }
                    ["GUEST_SHUTDOWN", pba, pfc, flags] => {
                        let d = c.on_guest_shutdown(
                            PeerCredit {
                                buf_alloc: pba.parse().unwrap(),
                                fwd_cnt: Wrapping(pfc.parse().unwrap()),
                            },
                            ShutdownFlag::from_bits_truncate(flags.parse().unwrap()),
                        );
                        format!("DEC {} | {}", fmt_guest_shut_dec(d), fmt_conn(c))
                    }
                    ["GUEST_CREDIT_UPDATE", pba, pfc] => {
                        c.on_guest_credit_update(PeerCredit {
                            buf_alloc: pba.parse().unwrap(),
                            fwd_cnt: Wrapping(pfc.parse().unwrap()),
                        });
                        format!("OK | {}", fmt_conn(c))
                    }
                    ["GUEST_CREDIT_REQUEST", pba, pfc] => {
                        c.on_guest_credit_request(PeerCredit {
                            buf_alloc: pba.parse().unwrap(),
                            fwd_cnt: Wrapping(pfc.parse().unwrap()),
                        });
                        format!("OK | {}", fmt_conn(c))
                    }
                    ["GUEST_TX_RW", pba, pfc, len] => {
                        let d = c.on_guest_tx_rw(
                            PeerCredit {
                                buf_alloc: pba.parse().unwrap(),
                                fwd_cnt: Wrapping(pfc.parse().unwrap()),
                            },
                            len.parse().unwrap(),
                        );
                        format!("DEC {} | {}", fmt_tx_rw_dec(d), fmt_conn(c))
                    }
                    ["HOST_TX_PROGRESS", acc, rem, lost] => {
                        c.on_host_tx_progress(
                            acc.parse().unwrap(),
                            rem.parse().unwrap(),
                            *lost == "1",
                        );
                        format!("OK | {}", fmt_conn(c))
                    }
                    ["HOST_READABLE", avail] => {
                        let d = c.on_host_readable(*avail == "1");
                        format!("DEC {} | {}", fmt_host_read_dec(d), fmt_conn(c))
                    }
                    ["HOST_EOF"] => {
                        let reap = c.on_host_eof();
                        format!("REAP {} | {}", fmt_bool(reap), fmt_conn(c))
                    }
                    ["FORCE_RESET"] => {
                        c.force_reset();
                        format!("OK | {}", fmt_conn(c))
                    }
                    ["NEXT_RX_OP", mp] => {
                        let mp_u32: u32 = mp.parse().unwrap();
                        let op = c.next_rx_op(mp_u32);
                        if mp_u32 == 0 {
                            assert!(!matches!(op, Some(ConnRxOp::Rw { .. })));
                        }
                        format!("OP {}", fmt_conn_rx_op(op))
                    }
                    ["RX_REQUEST_SENT"] => {
                        c.on_rx_request_sent();
                        format!("OK | {}", fmt_conn(c))
                    }
                    ["RX_RESPONSE_SENT"] => {
                        c.on_rx_response_sent();
                        format!("OK | {}", fmt_conn(c))
                    }
                    ["RX_CREDIT_UPDATE_SENT"] => {
                        c.on_rx_credit_update_sent();
                        format!("OK | {}", fmt_conn(c))
                    }
                    ["RX_RW_COMPLETE", nread, wb, eof] => {
                        c.on_rx_rw_complete(nread.parse().unwrap(), *wb == "1", *eof == "1");
                        format!("OK | {}", fmt_conn(c))
                    }
                    _ => panic!("unknown conn cmd: {trimmed}"),
                };
                assert_conn_invariants(c);
                out.push(line);
            }
            Mode::Muxer(m) => {
                let line = match p.as_slice() {
                    ["HOST_CONNECT", tok, gp, ba] => {
                        let k = m.on_host_connect(
                            ConnToken(tok.parse().unwrap()),
                            gp.parse().unwrap(),
                            ba.parse().unwrap(),
                        );
                        format!(
                            "KEY {} len={} orphans={}",
                            fmt_key_opt(k),
                            m.len(),
                            m.orphan_rst_len()
                        )
                    }
                    ["CAN_ACCEPT_GUEST_REQUEST", hp, gp] => {
                        let ok =
                            m.can_accept_guest_request((hp.parse().unwrap(), gp.parse().unwrap()));
                        format!(
                            "ACCEPT {} len={} orphans={}",
                            fmt_bool(ok),
                            m.len(),
                            m.orphan_rst_len()
                        )
                    }
                    ["GUEST_REQUEST_CONNECTED", tok, hp, gp, ba, pba, pfc] => {
                        m.on_guest_request_connected(
                            ConnToken(tok.parse().unwrap()),
                            (hp.parse().unwrap(), gp.parse().unwrap()),
                            ba.parse().unwrap(),
                            PeerCredit {
                                buf_alloc: pba.parse().unwrap(),
                                fwd_cnt: Wrapping(pfc.parse().unwrap()),
                            },
                        );
                        format!("OK len={} orphans={}", m.len(), m.orphan_rst_len())
                    }
                    ["GUEST_REQUEST_FAILED", hp, gp] => {
                        m.on_guest_request_failed((hp.parse().unwrap(), gp.parse().unwrap()));
                        format!("OK len={} orphans={}", m.len(), m.orphan_rst_len())
                    }
                    ["GUEST_RESPONSE", hp, gp, pba, pfc] => {
                        let d = m.on_guest_response(
                            (hp.parse().unwrap(), gp.parse().unwrap()),
                            PeerCredit {
                                buf_alloc: pba.parse().unwrap(),
                                fwd_cnt: Wrapping(pfc.parse().unwrap()),
                            },
                        );
                        format!(
                            "DEC {} len={} orphans={}",
                            fmt_guest_resp_dec(d),
                            m.len(),
                            m.orphan_rst_len()
                        )
                    }
                    ["GUEST_RST", hp, gp] => {
                        let t = m.on_guest_rst((hp.parse().unwrap(), gp.parse().unwrap()));
                        format!(
                            "TOK {} len={} orphans={}",
                            fmt_tok_opt(t),
                            m.len(),
                            m.orphan_rst_len()
                        )
                    }
                    ["GUEST_SHUTDOWN", hp, gp, pba, pfc, flags] => {
                        let t = m.on_guest_shutdown(
                            (hp.parse().unwrap(), gp.parse().unwrap()),
                            PeerCredit {
                                buf_alloc: pba.parse().unwrap(),
                                fwd_cnt: Wrapping(pfc.parse().unwrap()),
                            },
                            ShutdownFlag::from_bits_truncate(flags.parse().unwrap()),
                        );
                        format!(
                            "TOK {} len={} orphans={}",
                            fmt_tok_opt(t),
                            m.len(),
                            m.orphan_rst_len()
                        )
                    }
                    ["GUEST_CREDIT_UPDATE", hp, gp, pba, pfc] => {
                        m.on_guest_credit_update(
                            (hp.parse().unwrap(), gp.parse().unwrap()),
                            PeerCredit {
                                buf_alloc: pba.parse().unwrap(),
                                fwd_cnt: Wrapping(pfc.parse().unwrap()),
                            },
                        );
                        format!("OK len={} orphans={}", m.len(), m.orphan_rst_len())
                    }
                    ["GUEST_CREDIT_REQUEST", hp, gp, pba, pfc] => {
                        m.on_guest_credit_request(
                            (hp.parse().unwrap(), gp.parse().unwrap()),
                            PeerCredit {
                                buf_alloc: pba.parse().unwrap(),
                                fwd_cnt: Wrapping(pfc.parse().unwrap()),
                            },
                        );
                        format!("OK len={} orphans={}", m.len(), m.orphan_rst_len())
                    }
                    ["GUEST_TX_RW", hp, gp, pba, pfc, len] => {
                        let d = m.on_guest_tx_rw(
                            (hp.parse().unwrap(), gp.parse().unwrap()),
                            PeerCredit {
                                buf_alloc: pba.parse().unwrap(),
                                fwd_cnt: Wrapping(pfc.parse().unwrap()),
                            },
                            len.parse().unwrap(),
                        );
                        format!(
                            "DEC {} len={} orphans={}",
                            fmt_tx_rw_dec(d),
                            m.len(),
                            m.orphan_rst_len()
                        )
                    }
                    ["GUEST_TX_MALFORMED", hp, gp] => {
                        m.on_guest_tx_malformed((hp.parse().unwrap(), gp.parse().unwrap()));
                        format!("OK len={} orphans={}", m.len(), m.orphan_rst_len())
                    }
                    ["HOST_TX_PROGRESS", hp, gp, acc, rem, lost] => {
                        m.on_host_tx_progress(
                            (hp.parse().unwrap(), gp.parse().unwrap()),
                            acc.parse().unwrap(),
                            rem.parse().unwrap(),
                            *lost == "1",
                        );
                        format!("OK len={} orphans={}", m.len(), m.orphan_rst_len())
                    }
                    ["HOST_READABLE", hp, gp, avail] => {
                        let d = m.on_host_readable(
                            (hp.parse().unwrap(), gp.parse().unwrap()),
                            *avail == "1",
                        );
                        format!(
                            "DEC {} len={} orphans={}",
                            fmt_host_read_dec(d),
                            m.len(),
                            m.orphan_rst_len()
                        )
                    }
                    ["HOST_EOF", hp, gp] => {
                        let t = m.on_host_eof((hp.parse().unwrap(), gp.parse().unwrap()));
                        format!(
                            "TOK {} len={} orphans={}",
                            fmt_tok_opt(t),
                            m.len(),
                            m.orphan_rst_len()
                        )
                    }
                    ["POLL_RX", mp] => {
                        let mp_u32: u32 = mp.parse().unwrap();
                        let w = m.poll_rx(mp_u32);
                        if let Some(RxWork::Data { max_len, .. }) = &w {
                            assert!(*max_len > 0);
                            assert!(*max_len <= mp_u32);
                        }
                        if mp_u32 == 0 {
                            assert!(!matches!(w, Some(RxWork::Data { .. })));
                        }
                        format!(
                            "WORK {} len={} orphans={}",
                            fmt_work(w),
                            m.len(),
                            m.orphan_rst_len()
                        )
                    }
                    ["RX_RW_COMPLETE", hp, gp, nread, wb, eof] => {
                        m.on_rx_rw_complete(
                            (hp.parse().unwrap(), gp.parse().unwrap()),
                            nread.parse().unwrap(),
                            *wb == "1",
                            *eof == "1",
                        );
                        format!("OK len={} orphans={}", m.len(), m.orphan_rst_len())
                    }
                    ["LOOKUP_TOKEN", tok] => {
                        let k = m.lookup_token(ConnToken(tok.parse().unwrap()));
                        format!("KEY {}", fmt_key_opt(k))
                    }
                    ["RESET"] => {
                        let mut toks: Vec<usize> = m.reset().into_iter().map(|t| t.0).collect();
                        toks.sort_unstable();
                        let joined = toks
                            .iter()
                            .map(usize::to_string)
                            .collect::<Vec<_>>()
                            .join(",");
                        format!(
                            "RESET {} len={} orphans={}",
                            joined,
                            m.len(),
                            m.orphan_rst_len()
                        )
                    }
                    _ => panic!("unknown muxer cmd: {trimmed}"),
                };
                assert_muxer_invariants(m);
                out.push(line);
            }
        }
    }
    out
}

fn find_or_build_lean_oracle() -> Option<&'static PathBuf> {
    static ORACLE: OnceLock<Option<PathBuf>> = OnceLock::new();
    ORACLE
        .get_or_init(|| {
            let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
            let formal_dir = manifest_dir.parent()?.join("formal/vsock");
            let bin_path = formal_dir.join(".lake/build/bin/vsock-oracle");
            if bin_path.is_file() {
                return Some(bin_path);
            }

            let lake_candidates: Vec<PathBuf> = [
                Some(PathBuf::from("lake")),
                env::var_os("HOME").map(|h| PathBuf::from(h).join(".elan/bin/lake")),
            ]
            .into_iter()
            .flatten()
            .collect();

            for lake in lake_candidates {
                let status = Command::new(&lake)
                    .arg("build")
                    .arg("vsock-oracle")
                    .current_dir(&formal_dir)
                    .status();
                if matches!(status, Ok(s) if s.success()) && bin_path.is_file() {
                    return Some(bin_path);
                }
            }
            None
        })
        .as_ref()
}

fn verify_against_lean_oracle(trace: &[String]) {
    let rust_out = run_rust_trace(trace);
    let Some(oracle) = find_or_build_lean_oracle() else {
        if env::var_os("ALIOTH_REQUIRE_LEAN_ORACLE").is_some() {
            panic!("ALIOTH_REQUIRE_LEAN_ORACLE is set, but vsock-oracle / lake was not found");
        }
        return;
    };

    let mut child = Command::new(oracle)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to spawn vsock-oracle");
    {
        let stdin = child.stdin.as_mut().unwrap();
        for line in trace {
            writeln!(stdin, "{line}").unwrap();
        }
    }
    let output = child.wait_with_output().expect("vsock-oracle failed");
    assert!(
        output.status.success(),
        "vsock-oracle exited with {:?}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    let lean_out: Vec<String> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();

    assert_eq!(
        rust_out.len(),
        lean_out.len(),
        "output length mismatch: rust={} lean={}",
        rust_out.len(),
        lean_out.len()
    );
    for (idx, ((cmd, r), l)) in trace
        .iter()
        .zip(rust_out.iter())
        .zip(lean_out.iter())
        .enumerate()
    {
        assert_eq!(
            r, l,
            "divergence at step {idx} (`{cmd}`):\n  rust: {r}\n  lean: {l}"
        );
    }
}

fn generate_conn_trace(seed: u64, steps: usize) -> Vec<String> {
    let mut rng = Rng(seed);
    let mut cmds = Vec::with_capacity(steps + 1);
    let init_ba = rng.interesting_u32();
    if rng.bool() {
        cmds.push(format!("CONN_HOST {init_ba}"));
    } else {
        let pba = rng.interesting_u32();
        let pfc = rng.interesting_u32();
        cmds.push(format!("CONN_GUEST {init_ba} {pba} {pfc}"));
    }

    for _ in 0..steps {
        let cmd = match rng.range(14) {
            0 => format!(
                "GUEST_RESPONSE {} {}",
                rng.interesting_u32(),
                rng.interesting_u32()
            ),
            1 => format!(
                "GUEST_SHUTDOWN {} {} {}",
                rng.interesting_u32(),
                rng.interesting_u32(),
                rng.range(8)
            ),
            2 => format!(
                "GUEST_CREDIT_UPDATE {} {}",
                rng.interesting_u32(),
                rng.interesting_u32()
            ),
            3 => format!(
                "GUEST_CREDIT_REQUEST {} {}",
                rng.interesting_u32(),
                rng.interesting_u32()
            ),
            4 => format!(
                "GUEST_TX_RW {} {} {}",
                rng.interesting_u32(),
                rng.interesting_u32(),
                rng.interesting_u32()
            ),
            5 => format!(
                "HOST_TX_PROGRESS {} {} {}",
                rng.interesting_u32(),
                rng.interesting_u32(),
                if rng.range(8) == 0 { 1 } else { 0 }
            ),
            6 => format!("HOST_READABLE {}", fmt_bool(rng.bool())),
            7 => "HOST_EOF".to_string(),
            8 => "FORCE_RESET".to_string(),
            9 => format!("NEXT_RX_OP {}", rng.interesting_u32()),
            10 => "RX_REQUEST_SENT".to_string(),
            11 => "RX_RESPONSE_SENT".to_string(),
            12 => "RX_CREDIT_UPDATE_SENT".to_string(),
            _ => format!(
                "RX_RW_COMPLETE {} {} {}",
                rng.interesting_u32(),
                fmt_bool(rng.bool()),
                if rng.range(6) == 0 { 1 } else { 0 }
            ),
        };
        cmds.push(cmd);
    }
    cmds
}

fn generate_muxer_trace(seed: u64, steps: usize) -> Vec<String> {
    let mut rng = Rng(seed);
    let mut cmds = Vec::with_capacity(steps + 1);
    cmds.push("MUXER 3".to_string());

    let mut next_tok: usize = 100;
    let mut known_keys: Vec<ConnKey> = Vec::new();

    for _ in 0..steps {
        let pick_key = |rng: &mut Rng, keys: &[ConnKey]| -> ConnKey {
            if !keys.is_empty() && rng.range(4) != 0 {
                keys[rng.range(keys.len())]
            } else {
                (1024 + rng.range(8) as u32, 5000 + rng.range(8) as u32)
            }
        };

        let cmd = match rng.range(18) {
            0 => {
                let tok = next_tok;
                next_tok += 1;
                let gp = 5000 + rng.range(8) as u32;
                let ba = rng.interesting_u32();
                format!("HOST_CONNECT {tok} {gp} {ba}")
            }
            1 => {
                let (hp, gp) = (2000 + rng.range(6) as u32, 6000 + rng.range(6) as u32);
                known_keys.push((hp, gp));
                format!("CAN_ACCEPT_GUEST_REQUEST {hp} {gp}")
            }
            2 => {
                let tok = next_tok;
                next_tok += 1;
                let (hp, gp) = (2000 + rng.range(6) as u32, 6000 + rng.range(6) as u32);
                known_keys.push((hp, gp));
                format!(
                    "GUEST_REQUEST_CONNECTED {tok} {hp} {gp} {} {} {}",
                    rng.interesting_u32(),
                    rng.interesting_u32(),
                    rng.interesting_u32()
                )
            }
            3 => {
                let (hp, gp) = pick_key(&mut rng, &known_keys);
                format!("GUEST_REQUEST_FAILED {hp} {gp}")
            }
            4 => {
                let (hp, gp) = pick_key(&mut rng, &known_keys);
                format!(
                    "GUEST_RESPONSE {hp} {gp} {} {}",
                    rng.interesting_u32(),
                    rng.interesting_u32()
                )
            }
            5 => {
                let (hp, gp) = pick_key(&mut rng, &known_keys);
                format!("GUEST_RST {hp} {gp}")
            }
            6 => {
                let (hp, gp) = pick_key(&mut rng, &known_keys);
                format!(
                    "GUEST_SHUTDOWN {hp} {gp} {} {} {}",
                    rng.interesting_u32(),
                    rng.interesting_u32(),
                    rng.range(8)
                )
            }
            7 => {
                let (hp, gp) = pick_key(&mut rng, &known_keys);
                format!(
                    "GUEST_CREDIT_UPDATE {hp} {gp} {} {}",
                    rng.interesting_u32(),
                    rng.interesting_u32()
                )
            }
            8 => {
                let (hp, gp) = pick_key(&mut rng, &known_keys);
                format!(
                    "GUEST_CREDIT_REQUEST {hp} {gp} {} {}",
                    rng.interesting_u32(),
                    rng.interesting_u32()
                )
            }
            9 => {
                let (hp, gp) = pick_key(&mut rng, &known_keys);
                format!(
                    "GUEST_TX_RW {hp} {gp} {} {} {}",
                    rng.interesting_u32(),
                    rng.interesting_u32(),
                    rng.interesting_u32()
                )
            }
            10 => {
                let (hp, gp) = pick_key(&mut rng, &known_keys);
                format!("GUEST_TX_MALFORMED {hp} {gp}")
            }
            11 => {
                let (hp, gp) = pick_key(&mut rng, &known_keys);
                format!(
                    "HOST_TX_PROGRESS {hp} {gp} {} {} {}",
                    rng.interesting_u32(),
                    rng.interesting_u32(),
                    if rng.range(6) == 0 { 1 } else { 0 }
                )
            }
            12 => {
                let (hp, gp) = pick_key(&mut rng, &known_keys);
                format!("HOST_READABLE {hp} {gp} {}", fmt_bool(rng.bool()))
            }
            13 => {
                let (hp, gp) = pick_key(&mut rng, &known_keys);
                format!("HOST_EOF {hp} {gp}")
            }
            14 | 15 => format!("POLL_RX {}", rng.interesting_u32()),
            16 => {
                let (hp, gp) = pick_key(&mut rng, &known_keys);
                format!(
                    "RX_RW_COMPLETE {hp} {gp} {} {} {}",
                    rng.interesting_u32(),
                    fmt_bool(rng.bool()),
                    if rng.range(5) == 0 { 1 } else { 0 }
                )
            }
            _ => {
                if rng.range(10) == 0 {
                    known_keys.clear();
                    "RESET".to_string()
                } else {
                    let tok = 100 + rng.range((next_tok - 100).max(1));
                    format!("LOOKUP_TOKEN {tok}")
                }
            }
        };
        cmds.push(cmd);
    }
    cmds
}

#[test]
fn conn_sm_differential_conformance_test() {
    let mut full_trace = Vec::new();

    // Targeted adversarial scenario: u32::MAX wraparound, zero-payload RX,
    // TX pending cap overflow, partial + full shutdown, host EOF.
    let adversarial = [
        "CONN_HOST 4294967295",
        "NEXT_RX_OP 0",
        "RX_REQUEST_SENT",
        "GUEST_RESPONSE 64 4294967286",
        "HOST_READABLE 1",
        "NEXT_RX_OP 0",
        "NEXT_RX_OP 20",
        "RX_RW_COMPLETE 20 0 0",
        "NEXT_RX_OP 4096",
        "GUEST_CREDIT_UPDATE 64 20",
        "NEXT_RX_OP 4096",
        "GUEST_TX_RW 64 20 65536",
        "HOST_TX_PROGRESS 4294967200 65536 0",
        "HOST_TX_PROGRESS 200 0 0",
        "NEXT_RX_OP 0",
        "RX_CREDIT_UPDATE_SENT",
        "GUEST_SHUTDOWN 64 20 1",
        "GUEST_SHUTDOWN 64 20 2",
        "NEXT_RX_OP 0",
        // Host EOF before REQUEST reaps immediately.
        "CONN_HOST 8192",
        "HOST_EOF",
        // Guest-initiated TX cap overflow.
        "CONN_GUEST 4096 4096 0",
        "NEXT_RX_OP 0",
        "RX_RESPONSE_SENT",
        "GUEST_TX_RW 4096 0 65536",
        "HOST_TX_PROGRESS 0 65536 0",
        "GUEST_TX_RW 4096 0 1",
        "NEXT_RX_OP 0",
    ];
    full_trace.extend(adversarial.into_iter().map(str::to_string));

    for seed in 1u64..=8 {
        full_trace.extend(generate_conn_trace(
            seed.wrapping_mul(0x9E37_79B9_7F4A_7C15),
            500,
        ));
    }

    verify_against_lean_oracle(&full_trace);
}

#[test]
fn muxer_sm_differential_conformance_test() {
    let mut full_trace = Vec::new();

    // Targeted adversarial scenario: orphan RST cap saturation, round-robin
    // fairness across 3 readable established connections, poll_rx(0), reset.
    full_trace.push("MUXER 3".to_string());
    for p in 0..(MAX_ORPHAN_RSTS + 16) {
        full_trace.push(format!("GUEST_REQUEST_FAILED {p} 9000"));
    }
    // Drain 3 orphan RSTs, verify priority ahead of new connections.
    full_trace.push("HOST_CONNECT 10 8000 8192".to_string());
    full_trace.push("POLL_RX 0".to_string());
    full_trace.push("POLL_RX 4096".to_string());
    full_trace.push("RESET".to_string());

    // Round-robin fairness across 3 established connections.
    for i in 0..3u32 {
        let tok = 50 + i;
        let hp = 3000 + i;
        let gp = 4000 + i;
        full_trace.push(format!("CAN_ACCEPT_GUEST_REQUEST {hp} {gp}"));
        full_trace.push(format!(
            "GUEST_REQUEST_CONNECTED {tok} {hp} {gp} 8192 4096 0"
        ));
        full_trace.push("POLL_RX 0".to_string());
        full_trace.push(format!("HOST_READABLE {hp} {gp} 1"));
    }
    full_trace.push("POLL_RX 0".to_string());
    full_trace.push("POLL_RX 128".to_string());
    full_trace.push("POLL_RX 128".to_string());
    full_trace.push("POLL_RX 128".to_string());
    full_trace.push("POLL_RX 128".to_string());
    full_trace.push("RESET".to_string());

    // MAX_CONNS capacity saturation & rejection.
    for i in 0..MAX_CONNS {
        let tok = 10_000 + i;
        full_trace.push(format!("HOST_CONNECT {tok} 7000 8192"));
    }
    full_trace.push("HOST_CONNECT 99999 7000 8192".to_string());
    full_trace.push("CAN_ACCEPT_GUEST_REQUEST 8888 7777".to_string());
    full_trace.push("GUEST_REQUEST_CONNECTED 99998 8888 7777 8192 4096 0".to_string());
    full_trace.push("POLL_RX 0".to_string());
    full_trace.push("RESET".to_string());

    for seed in 1u64..=8 {
        full_trace.extend(generate_muxer_trace(
            seed.wrapping_mul(0xBF58_476D_1CE4_E5B9),
            500,
        ));
    }

    verify_against_lean_oracle(&full_trace);
}
