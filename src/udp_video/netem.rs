//! Trace-driven network emulator (harness): one model for the S0 runner, the S1 loopback proxy
//! and the Tier R shim. Time is an input, so the same code runs in virtual and real time.
//!
//! Semantics are exactly the trace's `meta.json` `format.emulator_semantics`, and bit-for-bit
//! the reference `harness\netem_ref.py` (the unit tests replay its fixed vectors):
//!
//! - **Downlink** (host -> viewer) datagram sent at `t`, slot `s = slot(t)`:
//!   - jitter cell: a send at `t < c` or `t >= c + JIT_CELL_MS` (1000/60 ms) opens a new cell
//!     at `c = t`; the cell's jitter `J ~ Exp(fwd_jitter_ms)` is drawn once, at its first
//!     datagram that gets through (no draw when the mean is 0), and shared by every datagram sent
//!     in the cell. One draw per frame interval whatever the sender's pacing (synth.py fits
//!     `fwd_jitter_ms` with one draw per frame);
//!   - `outage[s] == 2`: drop (no loss draw);
//!   - Gilbert step, one draw per datagram: bad -> good with `ge_r[s]`, good -> bad with `ge_p[s]`;
//!   - `start` = `max(t, link_free)` released out of every `fwd_stall` and `outage == 1` slot;
//!     `start - t > buffer_ms`: drop (the link is not used);
//!   - `outage[slot(start)] == 2`: drop (queued into the blackhole; the link is not used);
//!   - `dep = start + bytes * 8 / (rate_kbps[slot(start)] * cap_scale)`, `link_free = dep`;
//!   - Gilbert bad: drop (after using the link);
//!   - arrival `= max(prev_arrival, dep + base_fwd + fwd_extra + J)` with the slot of `dep`.
//! - **Uplink** (acks, feedback, pings) sent at `t`: drop in outage 2; held through `rev_stall`
//!   and outage 1 to `t'`; drop when `outage[slot(t')] == 2`; arrival
//!   `= max(prev, t' + base_rev + rev_extra)`; no random loss.
//! - **Relay TCP** (reliable, never dropped; the caller keeps each direction in order):
//!   - `relay_down(t, bytes)` host -> viewer: waits for the path (outage 2 blocks it) and through
//!     every `fwd_stall` / outage 1 (the same radio link as the lane); a message larger than
//!     `RELAY_SERIALIZE_ABOVE` (TCP video) also takes the downlink bottleneck: `start =
//!     max(t, link_free)` released as above, `dep = start + bytes * 8 / rate`, `link_free = dep`
//!     (shared with the lane's datagrams); arrival `= dep + relay_rtt_ms / 2` of `slot(dep)`;
//!   - `relay_up(t)` viewer -> host: waits for the path and through every `rev_stall` / outage 1;
//!     arrival `= t' + relay_rtt_ms / 2` of `slot(t')`;
//!   - `None`: the path never comes back before the trace end.
//!   - `relay_one_way_us(t)`: `relay_rtt_ms / 2` of the slot, `None` in outage 2 (informational).
//! - Slots are clamped: after the trace end the last slot holds.
//! - PRNG: SplitMix64, two streams (`seed ^ GE_SALT` for the Gilbert draws, `seed ^ JIT_SALT`
//!   for the jitter), uniform `(x >> 11) * 2^-53`, `Exp(m) = -m * ln(1 - u)`.

use super::trace::{EventKind, Trace};
use std::sync::Arc;

const GE_SALT: u64 = 0x6A09_E667_F3BC_C909;
const JIT_SALT: u64 = 0xBB67_AE85_84CA_A73B;
/// Downlink datagrams sent within this of the send that opened the jitter cell share one jitter
/// draw (one frame interval at 60 fps).
pub const JIT_CELL_MS: f64 = 1000.0 / 60.0;
/// Relay messages larger than this take their transmission time on the downlink bottleneck.
pub const RELAY_SERIALIZE_ABOVE: usize = 2000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    Drop,
    Deliver { at_us: u64 },
}

/// Why `down`/`up` dropped (counted in `NetemStats`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DropReason {
    Outage,
    Buffer,
    Loss,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NetemStats {
    pub down: u64,
    pub delivered: u64,
    pub drop_outage: u64,
    pub drop_buffer: u64,
    pub drop_loss: u64,
    pub up: u64,
    pub up_drop: u64,
    /// Relay TCP messages (both directions) and the bytes that took the downlink bottleneck.
    pub relay: u64,
    pub relay_serialized_bytes: u64,
}

/// SplitMix64 (Steele, Lea, Flood 2014); the reference emulator uses the same.
#[derive(Clone, Debug)]
struct SplitMix64(u64);

impl SplitMix64 {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Uniform in [0, 1).
    fn uniform(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 * (1.0 / 9_007_199_254_740_992.0)
    }

    fn exp(&mut self, mean: f64) -> f64 {
        -mean * (1.0 - self.uniform()).ln()
    }
}

/// Merged, sorted, non-touching hold spans `[start, end)` in ms.
#[derive(Clone, Debug, Default)]
struct Holds {
    start: Vec<f64>,
    end: Vec<f64>,
}

impl Holds {
    fn new(mut spans: Vec<(f64, f64)>) -> Self {
        spans.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.total_cmp(&b.1)));
        let mut h = Holds::default();
        for (s, d) in spans {
            match h.end.last_mut() {
                Some(e) if s <= *e => *e = e.max(s + d),
                _ => {
                    h.start.push(s);
                    h.end.push(s + d);
                }
            }
        }
        h
    }

    /// Earliest time >= t outside every span.
    fn release(&self, mut t: f64) -> f64 {
        let mut j = self.end.partition_point(|&e| e <= t);
        while j < self.start.len() && self.start[j] <= t && t < self.end[j] {
            t = self.end[j];
            j += 1;
        }
        t
    }
}

pub struct Netem {
    trace: Arc<Trace>,
    cap_scale: f64,
    buffer_ms: f64,
    fwd_holds: Holds,
    rev_holds: Holds,
    ge_rng: SplitMix64,
    jit_rng: SplitMix64,
    ge_bad: bool,
    link_free_ms: f64,
    last_arrival_ms: f64,
    last_up_ms: f64,
    /// Send time that opened the current jitter cell, and the cell's draw.
    jit_cell_ms: Option<f64>,
    burst_j_ms: Option<f64>,
    last_drop: Option<DropReason>,
    stats: NetemStats,
}

fn to_us(ms: f64) -> u64 {
    if ms > 0.0 {
        (ms * 1000.0).round() as u64
    } else {
        0
    }
}

impl Netem {
    /// `cap_scale` multiplies the trace's downlink rate; `buffer_ms` is the bottleneck queue
    /// limit (pass `trace.buffer_ms` for the trace's own). Deterministic for a seed.
    pub fn new(trace: impl Into<Arc<Trace>>, seed: u64, cap_scale: f64, buffer_ms: f64) -> Self {
        let trace: Arc<Trace> = trace.into();
        let sm = trace.slot_ms;
        let hold: Vec<(f64, f64)> = trace
            .slots
            .iter()
            .enumerate()
            .filter(|(_, s)| s.outage == 1)
            .map(|(i, _)| (i as f64 * sm, sm))
            .collect();
        let spans = |k: EventKind| -> Vec<(f64, f64)> {
            trace
                .events
                .iter()
                .filter(|e| e.kind == k)
                .map(|e| (e.start_ms, e.dur_ms))
                .chain(hold.iter().copied())
                .collect()
        };
        let fwd_holds = Holds::new(spans(EventKind::FwdStall));
        let rev_holds = Holds::new(spans(EventKind::RevStall));
        Netem {
            trace,
            cap_scale,
            buffer_ms,
            fwd_holds,
            rev_holds,
            ge_rng: SplitMix64(seed ^ GE_SALT),
            jit_rng: SplitMix64(seed ^ JIT_SALT),
            ge_bad: false,
            link_free_ms: 0.0,
            last_arrival_ms: 0.0,
            last_up_ms: 0.0,
            jit_cell_ms: None,
            burst_j_ms: None,
            last_drop: None,
            stats: NetemStats::default(),
        }
    }

    /// `new` with capacity scale 1 and the trace's own buffer.
    pub fn with_trace_defaults(trace: impl Into<Arc<Trace>>, seed: u64) -> Self {
        let trace: Arc<Trace> = trace.into();
        let b = trace.buffer_ms;
        Self::new(trace, seed, 1.0, b)
    }

    pub fn trace(&self) -> &Arc<Trace> {
        &self.trace
    }

    pub fn stats(&self) -> NetemStats {
        self.stats
    }

    /// Why the last dropped `down`/`up` was dropped.
    pub fn last_drop(&self) -> Option<DropReason> {
        self.last_drop
    }

    fn drop_down(&mut self, why: DropReason) -> Verdict {
        match why {
            DropReason::Outage => self.stats.drop_outage += 1,
            DropReason::Buffer => self.stats.drop_buffer += 1,
            DropReason::Loss => self.stats.drop_loss += 1,
        }
        self.last_drop = Some(why);
        Verdict::Drop
    }

    /// A downlink (host -> viewer) datagram of `bytes` sent at `now_us`.
    pub fn down(&mut self, now_us: u64, bytes: usize) -> Verdict {
        let t = now_us as f64 / 1000.0;
        self.stats.down += 1;
        if self
            .jit_cell_ms
            .map_or(true, |c| t < c || t - c >= JIT_CELL_MS)
        {
            self.jit_cell_ms = Some(t);
            self.burst_j_ms = None;
        }
        let tr = self.trace.clone();
        let s = tr.slot(t);
        if s.outage == 2 {
            return self.drop_down(DropReason::Outage);
        }
        if self.ge_bad {
            if self.ge_rng.uniform() < s.ge_r {
                self.ge_bad = false;
            }
        } else if self.ge_rng.uniform() < s.ge_p {
            self.ge_bad = true;
        }
        let start = self.fwd_holds.release(t.max(self.link_free_ms));
        if start - t > self.buffer_ms {
            return self.drop_down(DropReason::Buffer);
        }
        if tr.slot(start).outage == 2 {
            return self.drop_down(DropReason::Outage);
        }
        let rate = tr.slot(start).rate_kbps * self.cap_scale;
        let dep = start + if rate > 0.0 { bytes as f64 * 8.0 / rate } else { 0.0 };
        self.link_free_ms = dep;
        if self.ge_bad {
            return self.drop_down(DropReason::Loss);
        }
        let d = tr.slot(dep);
        let j = match self.burst_j_ms {
            Some(j) => j,
            None => {
                let j = if d.fwd_jitter_ms > 0.0 {
                    self.jit_rng.exp(d.fwd_jitter_ms)
                } else {
                    0.0
                };
                self.burst_j_ms = Some(j);
                j
            }
        };
        let a = self
            .last_arrival_ms
            .max(dep + d.base_fwd_ms + d.fwd_extra_ms + j);
        self.last_arrival_ms = a;
        self.stats.delivered += 1;
        Verdict::Deliver { at_us: to_us(a) }
    }

    /// An uplink (viewer -> host) datagram sent at `now_us`. `bytes` does not matter: the uplink
    /// has no rate limit in the trace model.
    pub fn up(&mut self, now_us: u64, _bytes: usize) -> Verdict {
        let t = now_us as f64 / 1000.0;
        self.stats.up += 1;
        let tr = self.trace.clone();
        if tr.slot(t).outage == 2 {
            self.stats.up_drop += 1;
            self.last_drop = Some(DropReason::Outage);
            return Verdict::Drop;
        }
        let t2 = self.rev_holds.release(t);
        let d = tr.slot(t2);
        if d.outage == 2 {
            self.stats.up_drop += 1;
            self.last_drop = Some(DropReason::Outage);
            return Verdict::Drop;
        }
        let a = self.last_up_ms.max(t2 + d.base_rev_ms + d.rev_extra_ms);
        self.last_up_ms = a;
        Verdict::Deliver { at_us: to_us(a) }
    }

    /// The first time at or after `t_ms` the path is not dropped (outage 2); `None` when it
    /// stays dropped to the trace end (the last slot holds).
    fn path_open_at(&self, t_ms: f64) -> Option<f64> {
        let tr = &self.trace;
        let mut t = t_ms;
        loop {
            if tr.slot(t).outage != 2 {
                return Some(t);
            }
            let i = tr.slot_index(t);
            if i + 1 >= tr.slots.len() {
                return None;
            }
            // The next slot's start (at least t, so the loop always moves forward).
            t = ((i + 1) as f64 * tr.slot_ms).max(t);
        }
    }

    /// Released from `holds` and out of outage 2 (both repeated until neither applies).
    fn relay_release(&self, mut t: f64, fwd: bool) -> Option<f64> {
        for _ in 0..10_000 {
            let r = if fwd {
                self.fwd_holds.release(t)
            } else {
                self.rev_holds.release(t)
            };
            let o = self.path_open_at(r)?;
            if o == r {
                return Some(r);
            }
            t = o;
        }
        Some(t)
    }

    /// Relay TCP host -> viewer: arrival (µs) of a `bytes` message sent at `now_us`, see the
    /// module doc. Large messages share the downlink bottleneck with the lane's datagrams.
    pub fn relay_down(&mut self, now_us: u64, bytes: usize) -> Option<u64> {
        let t = now_us as f64 / 1000.0;
        self.stats.relay += 1;
        let tr = self.trace.clone();
        let at = if bytes > RELAY_SERIALIZE_ABOVE {
            let start = self.relay_release(t.max(self.link_free_ms), true)?;
            let rate = tr.slot(start).rate_kbps * self.cap_scale;
            let dep = start + if rate > 0.0 { bytes as f64 * 8.0 / rate } else { 0.0 };
            self.link_free_ms = dep;
            self.stats.relay_serialized_bytes += bytes as u64;
            dep + tr.slot(dep).relay_rtt_ms.max(0.0) / 2.0
        } else {
            let start = self.relay_release(t, true)?;
            start + tr.slot(start).relay_rtt_ms.max(0.0) / 2.0
        };
        Some(to_us(at))
    }

    /// Relay TCP viewer -> host: arrival (µs) of a message sent at `now_us`.
    pub fn relay_up(&mut self, now_us: u64) -> Option<u64> {
        let t = now_us as f64 / 1000.0;
        self.stats.relay += 1;
        let start = self.relay_release(t, false)?;
        Some(to_us(start + self.trace.slot(start).relay_rtt_ms.max(0.0) / 2.0))
    }

    /// Relay TCP one-way delay at `now_us`; `None` while the path is dropped (outage 2).
    pub fn relay_one_way_us(&self, now_us: u64) -> Option<u64> {
        let s = self.trace.slot(now_us as f64 / 1000.0);
        if s.outage == 2 {
            None
        } else {
            Some(to_us(s.relay_rtt_ms / 2.0))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    fn excerpt(name: &str) -> Trace {
        let (s, e, m) = match name {
            "mg-excerpt" => (
                include_str!("netem_testdata/mg-excerpt.slots.csv"),
                include_str!("netem_testdata/mg-excerpt.events.csv"),
                include_str!("netem_testdata/mg-excerpt.meta.json"),
            ),
            "mb-excerpt" => (
                include_str!("netem_testdata/mb-excerpt.slots.csv"),
                include_str!("netem_testdata/mb-excerpt.events.csv"),
                include_str!("netem_testdata/mb-excerpt.meta.json"),
            ),
            "edge-excerpt" => (
                include_str!("netem_testdata/edge-excerpt.slots.csv"),
                include_str!("netem_testdata/edge-excerpt.events.csv"),
                include_str!("netem_testdata/edge-excerpt.meta.json"),
            ),
            o => panic!("no excerpt {o}"),
        };
        Trace::parse(name, s, e, m).unwrap()
    }

    /// Replays one `netem_ref.py` vector; returns the Rust stats.
    fn replay_vector(text: &str) -> NetemStats {
        let mut lines = text.lines().map(|l| l.trim_end_matches('\r'));
        let head = lines.next().unwrap().trim_start_matches('#');
        let kv: std::collections::HashMap<&str, &str> = head
            .split_whitespace()
            .filter_map(|p| p.split_once('='))
            .collect();
        let tr = excerpt(kv["trace"]);
        let mut ne = Netem::new(
            tr,
            kv["seed"].parse().unwrap(),
            kv["cap_scale"].parse().unwrap(),
            kv["buffer_ms"].parse().unwrap(),
        );
        assert_eq!(lines.next().unwrap(), "dir,send_us,bytes,verdict,at_us,reason");
        let (mut n, mut max_err) = (0usize, 0i64);
        for (i, l) in lines.filter(|l| !l.is_empty()).enumerate() {
            let f: Vec<&str> = l.split(',').collect();
            let send: u64 = f[1].parse().unwrap();
            let bytes: usize = f[2].parse().unwrap();
            let want_at: i64 = f[4].parse().unwrap();
            let got = match f[0] {
                "d" => ne.down(send, bytes),
                "u" => ne.up(send, bytes),
                "r" => match ne.relay_one_way_us(send) {
                    Some(us) => Verdict::Deliver { at_us: us },
                    None => Verdict::Drop,
                },
                "t" => match ne.relay_down(send, bytes) {
                    Some(us) => Verdict::Deliver { at_us: us },
                    None => Verdict::Drop,
                },
                "v" => match ne.relay_up(send) {
                    Some(us) => Verdict::Deliver { at_us: us },
                    None => Verdict::Drop,
                },
                o => panic!("bad dir {o}"),
            };
            match (f[3], got) {
                ("D", Verdict::Drop) => {
                    if f[0] == "d" {
                        let why = match f[5] {
                            "outage" => DropReason::Outage,
                            "buffer" => DropReason::Buffer,
                            "loss" => DropReason::Loss,
                            o => panic!("bad reason {o}"),
                        };
                        assert_eq!(ne.last_drop(), Some(why), "row {i}: {l}");
                    }
                }
                ("A", Verdict::Deliver { at_us }) => {
                    let err = (at_us as i64 - want_at).abs();
                    max_err = max_err.max(err);
                    assert!(err <= 100, "row {i}: {l}: got {at_us} us");
                }
                (v, g) => panic!("row {i}: {l}: want {v}, got {g:?}"),
            }
            n += 1;
        }
        let st = ne.stats();
        let want = |k: &str| kv[k].parse::<u64>().unwrap();
        assert_eq!(st.down, want("down"));
        assert_eq!(st.delivered, want("delivered"));
        assert_eq!(st.drop_outage, want("drop_outage"));
        assert_eq!(st.drop_buffer, want("drop_buffer"));
        assert_eq!(st.drop_loss, want("drop_loss"));
        assert_eq!(st.up, want("up"));
        assert_eq!(st.up_drop, want("up_drop"));
        if kv.contains_key("relay") {
            assert_eq!(st.relay, want("relay"));
            assert_eq!(st.relay_serialized_bytes, want("relay_serialized_bytes"));
        }
        println!("{}: {n} rows, max |arrival err| {max_err} us, {st:?}", kv["trace"]);
        st
    }

    #[test]
    fn netem_matches_reference_mobile_good() {
        // GE loss burst window and the 1.66 s fwd stall
        let st = replay_vector(include_str!("netem_testdata/vec-mg.csv"));
        assert!(st.drop_loss > 0);
    }

    #[test]
    fn netem_matches_reference_buffer_drop() {
        // 0.6 x capacity, 150 ms buffer across the 1.66 s stall
        let st = replay_vector(include_str!("netem_testdata/vec-mg-buf.csv"));
        assert!(st.drop_buffer > 0 && st.drop_loss > 0);
    }

    #[test]
    fn netem_matches_reference_mobile_bad() {
        // stalls, an injected outage hold at 1.0-1.4 s, the outage drop from 4.0 s
        let st = replay_vector(include_str!("netem_testdata/vec-mb.csv"));
        assert!(st.drop_outage > 0 && st.up_drop > 0);
    }

    #[test]
    fn netem_matches_reference_edges() {
        // jitter-cell edges (sends 1/60 s apart and just under), paced single datagrams 3-13 ms
        // apart, GE loss, the outage drop and relay TCP both ways (large messages serialized)
        let st = replay_vector(include_str!("netem_testdata/vec-edge.csv"));
        assert!(st.drop_loss > 0 && st.drop_outage > 0 && st.relay > 0);
        assert!(st.relay_serialized_bytes > 0);
    }

    #[test]
    fn netem_outage_hold_and_drop() {
        let tr = excerpt("mb-excerpt");
        let mut ne = Netem::with_trace_defaults(tr, 1);
        // sent inside the 1000-1400 ms hold: nothing arrives before the hold ends (+ base)
        match ne.down(1_100_000, 1200) {
            Verdict::Deliver { at_us } => assert!(at_us >= 1_400_000, "{at_us}"),
            v => panic!("{v:?}"),
        }
        match ne.up(1_200_000, 64) {
            Verdict::Deliver { at_us } => assert!(at_us >= 1_400_000, "{at_us}"),
            v => panic!("{v:?}"),
        }
        assert!(ne.relay_one_way_us(1_200_000).is_some());
        // outage drop from 4000 ms
        assert_eq!(ne.down(5_000_000, 1200), Verdict::Drop);
        assert_eq!(ne.last_drop(), Some(DropReason::Outage));
        assert_eq!(ne.up(5_000_000, 64), Verdict::Drop);
        assert_eq!(ne.relay_one_way_us(5_000_000), None);
    }

    #[test]
    fn netem_relay_tcp_shares_link_and_holds() {
        let tr = excerpt("mb-excerpt");
        let mut ne = Netem::with_trace_defaults(tr, 1);
        // sent inside the 1000-1400 ms outage hold: waits for its end, both directions
        assert!(ne.relay_down(1_100_000, 100).unwrap() >= 1_400_000);
        assert!(ne.relay_up(1_100_000).unwrap() >= 1_400_000);
        // a large message occupies the downlink: a datagram sent right after it queues behind it
        let mut ne = Netem::with_trace_defaults(excerpt("mg-excerpt"), 1);
        let t = 100_000u64;
        let big = 200_000usize;
        let a = ne.relay_down(t, big).unwrap();
        let rate = ne.trace().slot(100.0).rate_kbps;
        let tx_ms = big as f64 * 8.0 / rate;
        assert!(a as f64 / 1000.0 >= 100.0 + tx_ms - 0.01);
        match ne.down(t + 1, 1200) {
            Verdict::Deliver { at_us } => assert!(at_us as f64 / 1000.0 >= 100.0 + tx_ms),
            v => panic!("{v:?}"),
        }
        // outage 2 blocks: from 4000 ms on the mb excerpt the path never comes back
        let mut ne = Netem::with_trace_defaults(excerpt("mb-excerpt"), 1);
        assert_eq!(ne.relay_down(5_000_000, 100), None);
        assert_eq!(ne.relay_up(5_000_000), None);
    }

    /// Frame completion (last arrival - first send) p50/p95 in ms of 60 fps frames of `n`
    /// datagrams of 1200 B, sent at `offsets_us` after the frame start.
    fn completion(tr: &Arc<Trace>, offsets_us: &[u64], frames: u64) -> (f64, f64) {
        let mut ne = Netem::new(tr.clone(), 7, 1.0, tr.buffer_ms);
        let mut done = Vec::new();
        for f in 0..frames {
            let t0 = (f as f64 * 1_000_000.0 / 60.0) as u64;
            let mut last = None;
            let mut lost = false;
            for o in offsets_us {
                match ne.down(t0 + o, 1200) {
                    Verdict::Deliver { at_us } => last = Some(at_us),
                    Verdict::Drop => lost = true,
                }
            }
            if let (Some(l), false) = (last, lost) {
                done.push((l - t0) as f64 / 1000.0);
            }
        }
        done.sort_by(|a, b| a.total_cmp(b));
        let q = |p: f64| done[((done.len() - 1) as f64 * p) as usize];
        (q(0.5), q(0.95))
    }

    #[test]
    fn netem_jitter_does_not_depend_on_pacing() {
        // The jitter draw is per send-time cell, not per run of sends < 2 ms apart: frames sent
        // with 1.9 or 2.1 ms between datagrams, or in bursts of 4 or 16, differ only by the
        // longer send span.
        let (tr, what) = trace_600s();
        let tr = Arc::new(tr);
        let frames = 60 * 120;
        let gaps = |g: u64| (0..6u64).map(|k| k * g).collect::<Vec<_>>();
        let (a50, a95) = completion(&tr, &gaps(1_900), frames);
        let (b50, b95) = completion(&tr, &gaps(2_100), frames);
        println!("{what}: 1.9 ms gaps {a50:.1}/{a95:.1}, 2.1 ms gaps {b50:.1}/{b95:.1}");
        assert!((b50 - a50).abs() <= 1.5 && (b95 - a95).abs() <= 2.0);
        // 8 datagrams: bursts of 4 (5 ms apart) vs one burst of 16 (0.1 ms apart)
        let b4: Vec<u64> = (0..8u64).map(|k| (k / 4) * 5_000 + (k % 4) * 100).collect();
        let b16: Vec<u64> = (0..8u64).map(|k| k * 100).collect();
        let (c50, c95) = completion(&tr, &b4, frames);
        let (d50, d95) = completion(&tr, &b16, frames);
        println!("{what}: burst 4 {c50:.1}/{c95:.1}, burst 16 {d50:.1}/{d95:.1}");
        let span = 5.3 - 0.7;
        assert!(c50 - d50 <= span + 1.0 && c95 - d95 <= span + 1.5, "{c50} {d50} {c95} {d95}");
    }

    #[test]
    fn netem_deterministic_per_seed() {
        let tr: Arc<Trace> = Arc::new(excerpt("mg-excerpt"));
        let run = |seed: u64| {
            let mut ne = Netem::new(tr.clone(), seed, 1.0, tr.buffer_ms);
            (0..20_000u64)
                .map(|i| ne.down(i * 350, 1200))
                .collect::<Vec<_>>()
        };
        assert_eq!(run(3), run(3));
        assert_ne!(run(3), run(4));
    }

    /// The real 600 s mobile-good trace when the harness folder is on this machine, else the
    /// excerpt tiled to 600 s.
    fn trace_600s() -> (Trace, &'static str) {
        let p = r"C:\RustDeskBuild\latency\harness\traces\mobile-good.s1";
        if let Ok(t) = Trace::load(p) {
            return (t, "harness mobile-good.s1");
        }
        let ex = excerpt("mg-excerpt");
        let span = ex.slots.len() as f64 * ex.slot_ms;
        let reps = (600_000.0 / span).ceil() as usize;
        let mut t = ex.clone();
        t.slots.clear();
        t.events.clear();
        for r in 0..reps {
            let off = r as f64 * span;
            t.slots.extend(ex.slots.iter().map(|s| {
                let mut s = s.clone();
                s.t_ms += off;
                s
            }));
            t.events.extend(ex.events.iter().map(|e| {
                let mut e = e.clone();
                e.start_ms += off;
                e
            }));
        }
        t.duration_ms = t.slots.len() as f64 * t.slot_ms;
        (t, "mg-excerpt tiled")
    }

    #[test]
    fn netem_perf_600s_stream() {
        let (tr, what) = trace_600s();
        let t0 = Instant::now();
        let mut ne = Netem::with_trace_defaults(tr, 1);
        // 60 fps, 5 Mbit/s: ~10.4 kB frames in 1200 B datagrams, bursts of 8 at 0.1 ms, 2.5 ms
        // between bursts; an ack every 10 ms; a relay query every 50 ms
        let mut rng = SplitMix64(42);
        let (mut sent, mut acks, mut got) = (0u64, 0u64, 0u64);
        let frame_us = 1_000_000.0 / 60.0;
        let mut next_ack = 3_000u64;
        let mut next_relay = 7_000u64;
        for f in 0..(600 * 60u64) {
            let tf = (f as f64 * frame_us) as u64;
            let mut size = 5_000_000.0 / 8.0 / 60.0 * (0.6 + 0.8 * rng.uniform());
            if f % 120 == 0 {
                size *= 6.0;
            }
            let nd = (size / 1200.0).ceil() as u64;
            for k in 0..nd {
                let t = tf + (k / 8) * 2_500 + (k % 8) * 100;
                while next_ack <= t {
                    ne.up(next_ack, 64);
                    acks += 1;
                    next_ack += 10_000;
                }
                while next_relay <= t {
                    let _ = ne.relay_one_way_us(next_relay);
                    next_relay += 50_000;
                }
                if let Verdict::Deliver { .. } = ne.down(t, 1200) {
                    got += 1;
                }
                sent += 1;
            }
        }
        let el = t0.elapsed();
        println!(
            "netem perf ({what}): {sent} datagrams ({got} delivered), {acks} acks in {:.3} s \
             (incl. trace setup) {:?}",
            el.as_secs_f64(),
            ne.stats()
        );
        assert!(sent > 300_000);
        // a generous bound: well under 1 s with optimisation, debug builds are slower
        assert!(el.as_secs_f64() < 20.0, "{el:?}");
    }
}
