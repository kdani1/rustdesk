//! Per-frame ground truth and the per-run summary JSON (schema v1, harness/DESIGN.md 2.6), the
//! same for S1 and S0. Times are microseconds since the run's start (`t0`, the trace's 0).
//!
//! Definitions (DESIGN 2.6, applied after `WARMUP_S`):
//! - a frame is *shown* when it is the last one released before a 60 Hz present tick; its
//!   present time is that tick; `g2g` = present - capture;
//! - freeze: a gap of 100 ms or more between shown frames, counted as gap - 17 ms; stutter: a
//!   gap of 34 to 100 ms; the gap from the last shown frame to the end of the run counts too;
//! - onscreen fps: shown frames per 1 s bucket;
//! - `recover_ms`: from an episode's end until a 1 s window has at least 55 shown frames and
//!   their median g2g is within 20 ms of the median over the 10 s before the episode.
//! - S1 also reads the product's own 5 s log lines (`UDPVIDEO host`, `VFB host`,
//!   `LATENCY fast`) and merges them exactly as `harness\extract.py` does, so `ack_rtt_ms`,
//!   `q_owd_ms` and the window `set_kbps` are computed like the logged baselines (median over
//!   windows with at least 30 frames of the window's p50 / p95).

use crate::udp_video::{netem::NetemStats, trace::Trace};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, HashMap},
    io::Write,
    path::Path,
    time::Instant,
};

/// Seconds at the start of a run left out of the summary (the QoS start-up ramp).
pub const WARMUP_S: f64 = 10.0;
/// The present grid.
pub const VSYNC_US: f64 = 1_000_000.0 / 60.0;
const FREEZE_MS: f64 = 100.0;
const STUTTER_MS: f64 = 34.0;
const FRAME_MS: f64 = 17.0;
const G2G_BIN_MS: f64 = 5.0;
const G2G_BINS: usize = 200;
/// Freezes this long after an episode's end still count as the episode's.
const EPISODE_TAIL_MS: f64 = 1000.0;
/// A run whose 1 ms loops or capture woke later than this at p99 is invalid (re-run by hrun).
pub const LOOP_LATE_P99_MAX_US: f64 = 4000.0;

#[derive(Clone, Debug, Default)]
pub struct FrameRec {
    pub pts: i64,
    pub captured_us: u64,
    /// Encoded and handed to the connection (route).
    pub queued_us: u64,
    pub bytes: u32,
    pub key: bool,
    /// Went over the TCP (relay) model instead of the lane.
    pub tcp: bool,
    /// Reached the viewer's decoder path (lane ready queue or TCP).
    pub arrived_us: Option<u64>,
    /// Taken out of playout for its decode.
    pub released_us: Option<u64>,
    pub decoded_us: Option<u64>,
    /// The present tick it was shown at (None: never shown).
    pub presented_us: Option<u64>,
}

#[derive(Clone, Debug)]
pub struct LaneEv {
    pub t_us: u64,
    pub active: bool,
    pub reason: String,
}

/// b30: what the summary reports of the b30 features (S1; S0 fills `host_flags`,
/// `viewer_flags` only).
#[derive(Clone, Debug, Default)]
pub struct B30Rec {
    /// The flag letters in effect at the start (host profile A, viewer), "-" for none.
    pub host_flags: String,
    pub viewer_flags: String,
    /// Caps the last lane offered, the READY echo within them, and the viewer's active set
    /// (from `Profile`): last seen and every bit ever seen.
    pub offered: u32,
    pub negotiated: u32,
    pub active_last: u32,
    pub active_any: u32,
    /// Repair requests acted on by route, and the copies the dedupe dropped.
    pub repair_lane: u64,
    pub repair_tcp: u64,
    pub repair_dup: u64,
    /// `hold start` (t_us, viewer silent ms), and the closed holds' silence spans, ms.
    pub hold_open: Option<(u64, f64)>,
    pub holds: u64,
    pub hold_spans_ms: Vec<f64>,
    /// `i`: input the viewer generated (counter -> t_us, lane or TCP), the order applied.
    pub input_gen: HashMap<i32, (u64, bool)>,
    pub input_applied: Vec<(i32, u64, bool)>,
    pub host_input: Option<super::control::HostInputStats>,
    pub viewer_input: Option<crate::udp_video::input::InputStats>,
    /// The viewer lane's receive windows (`ViewerEvent::Window`), summed: its window line is
    /// logged only with the viewer's LocalConfig `enable-latency-log`, which the sim's own
    /// config does not have, so the counters are taken from the event itself.
    pub viewer: ViewerB30,
}

/// b30: the viewer's receive-window counters, summed over the run.
#[derive(Clone, Copy, Debug, Default)]
pub struct ViewerB30 {
    pub windows: u64,
    pub nacks: u64,
    pub nack_frames: u64,
    pub retx_received: u64,
    pub retx_late: u64,
    pub retx_repaired: u64,
    pub nack_expired: u64,
    pub nack_latch: u64,
    pub timings: u64,
    pub repairs: u64,
    pub profiles: u64,
    pub profile_lost: u64,
    pub input_acks: u64,
}

impl ViewerB30 {
    pub fn add(&mut self, w: &crate::udp_video::viewer::RecvWindow) {
        self.windows += 1;
        self.nacks += w.nacks;
        self.nack_frames += w.loss.nack_frames;
        self.retx_received += w.loss.retx_received;
        self.retx_late += w.loss.retx_late;
        self.retx_repaired += w.loss.retx_repaired;
        self.nack_expired += w.loss.nack_expired;
        self.nack_latch += w.nack_latch;
        self.timings += w.timings;
        self.repairs += w.repairs;
        self.profiles += w.profiles;
        self.profile_lost += w.profile_lost;
        self.input_acks += w.input_acks;
    }
}

#[derive(Clone, Copy, Debug)]
pub struct KbpsSample {
    pub t_us: u64,
    /// The encoder's configured bitrate (`VideoQoS::bitrate`, the `LATENCY fast` set_kbps).
    pub set_kbps: u32,
    pub fps: u32,
}

/// One parsed 5 s log line.
#[derive(Clone, Debug)]
pub struct LogRow {
    pub t_us: u64,
    pub kind: &'static str,
    pub kv: HashMap<String, String>,
}

pub struct Metrics {
    pub t0: Instant,
    pub frames: BTreeMap<i64, FrameRec>,
    /// Key frames the source made (the first one included).
    pub keys: u64,
    pub lane: Vec<LaneEv>,
    pub kbps: Vec<KbpsSample>,
    /// Wire bytes delivered to the viewer per 1 s bucket: every lane datagram as the proxy
    /// released it (video, FEC parity, pings, headers) plus TCP video messages. `kbps.wire_mean`;
    /// the scored `kbps.delivered_mean` is the video payload of the frames that arrived.
    pub wire: Vec<u64>,
    pub frames_lost: u64,
    pub fec_rec: u64,
    pub logs: Vec<LogRow>,
    /// Proxy release lateness, µs, one per released datagram.
    pub late_us: Vec<u32>,
    /// Wake lateness of the 1 ms host and viewer loops (actual - intended), µs.
    pub loop_late_us: Vec<u32>,
    /// Capture lateness against the frame tick (the source's `wait_until`), µs.
    pub capture_late_us: Vec<u32>,
    pub netem: Option<NetemStats>,
    /// S0: (t_us, ack rtt ms) and (t_us, q_owd ms) samples, windowed like the log lines.
    pub s0_ack: Vec<(u64, f64)>,
    pub s0_q: Vec<(u64, f64)>,
    pub notes: Vec<String>,
    pub b30: B30Rec,
}

impl Metrics {
    pub fn new(t0: Instant) -> Self {
        Self {
            t0,
            frames: BTreeMap::new(),
            keys: 0,
            lane: Vec::new(),
            kbps: Vec::new(),
            wire: Vec::new(),
            frames_lost: 0,
            fec_rec: 0,
            logs: Vec::new(),
            late_us: Vec::new(),
            loop_late_us: Vec::new(),
            capture_late_us: Vec::new(),
            netem: None,
            s0_ack: Vec::new(),
            s0_q: Vec::new(),
            notes: Vec::new(),
            b30: B30Rec::default(),
        }
    }

    /// b30 `i`: the viewer made input event `x` at `t_us`, sent on the lane (or TCP).
    pub fn input_sent(&mut self, x: i32, t_us: u64, lane: bool) {
        self.b30.input_gen.insert(x, (t_us, lane));
    }

    /// b30 `i`: the host applied input event `x` at `t_us`.
    pub fn input_applied(&mut self, x: i32, t_us: u64, lane: bool) {
        self.b30.input_applied.push((x, t_us, lane));
    }

    pub fn us(&self, t: Instant) -> u64 {
        t.saturating_duration_since(self.t0).as_micros() as u64
    }

    pub fn on_frame(&mut self, f: FrameRec) {
        if f.key {
            self.keys += 1;
        }
        self.frames.insert(f.pts, f);
    }

    pub fn frame(&mut self, pts: i64) -> Option<&mut FrameRec> {
        self.frames.get_mut(&pts)
    }

    /// Wire bytes that reached the viewer at `t_us` (not the scored bitrate, see `wire`).
    pub fn on_wire(&mut self, t_us: u64, bytes: usize) {
        let i = (t_us / 1_000_000) as usize;
        if self.wire.len() <= i {
            self.wire.resize(i + 1, 0);
        }
        self.wire[i] += bytes as u64;
    }

    pub fn lane_event(&mut self, t_us: u64, active: bool, reason: &str) {
        self.lane.push(LaneEv {
            t_us,
            active,
            reason: reason.to_owned(),
        });
    }

    /// A log line the sim's logger saw (S1). Keeps the three 5 s window lines.
    pub fn on_log_line(&mut self, t_us: u64, line: &str) {
        // b30 `h`: the host's hold start / end lines.
        if line.starts_with("UDPVIDEO host conn=") {
            if let Some(rest) = line.split(" hold start: viewer silent ").nth(1) {
                let silent = rest
                    .split_whitespace()
                    .next()
                    .and_then(|x| x.parse::<f64>().ok())
                    .unwrap_or(0.0);
                self.b30.holds += 1;
                self.b30.hold_open = Some((t_us, silent));
                return;
            }
            if line.contains(" hold end: ") {
                if let Some((at, silent)) = self.b30.hold_open.take() {
                    self.b30
                        .hold_spans_ms
                        .push(t_us.saturating_sub(at) as f64 / 1000.0 + silent);
                }
                return;
            }
        }
        let kind = if line.contains("UDPVIDEO host conn=")
            && line.contains(" win_s=")
            && line.contains(" mode=live")
        {
            "udpwin"
        } else if line.contains("VFB host conn=") && line.contains(" secs=") {
            "vfb"
        } else if line.contains("LATENCY fast conn=") {
            "fast"
        } else {
            return;
        };
        self.logs.push(LogRow {
            t_us,
            kind,
            kv: kv(line),
        });
    }
}

fn kv(line: &str) -> HashMap<String, String> {
    let mut m = HashMap::new();
    for tok in line.split_whitespace() {
        if let Some((k, v)) = tok.split_once('=') {
            if !k.is_empty() && !k.contains('"') {
                m.entry(k.to_owned()).or_insert_with(|| v.to_owned());
            }
        }
    }
    m
}

fn num(s: Option<&String>) -> Option<f64> {
    s.and_then(|s| s.trim().parse::<f64>().ok()).filter(|x| x.is_finite())
}

/// `a/b/c` -> the i-th number.
fn split3(s: Option<&String>, i: usize) -> Option<f64> {
    s.and_then(|s| s.split('/').nth(i))
        .and_then(|x| x.trim().parse::<f64>().ok())
        .filter(|x| x.is_finite())
}

/// Linear-interpolated percentile (numpy/extract.py `pct`).
pub fn pct(v: &[f64], q: f64) -> Option<f64> {
    let mut v: Vec<f64> = v.iter().copied().filter(|x| x.is_finite()).collect();
    if v.is_empty() {
        return None;
    }
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let i = (v.len() - 1) as f64 * q;
    let (lo, hi) = (i.floor() as usize, i.ceil() as usize);
    Some(v[lo] + (v[hi] - v[lo]) * (i - lo as f64))
}

fn r1(x: Option<f64>) -> Value {
    match x {
        Some(x) if x.is_finite() => json!((x * 10.0).round() / 10.0),
        _ => Value::Null,
    }
}

fn r3(x: f64) -> Value {
    if x.is_finite() {
        json!((x * 1000.0).round() / 1000.0)
    } else {
        Value::Null
    }
}

/// One merged 5 s window (extract.py `build_windows`, the fields the summary needs).
#[derive(Clone, Debug, Default)]
pub struct Window {
    pub t_s: f64,
    pub frames: Option<f64>,
    pub ack_rtt_p50: Option<f64>,
    pub ack_rtt_p95: Option<f64>,
    pub q_owd_p50: Option<f64>,
    pub q_owd_p95: Option<f64>,
    pub q_owd_max: Option<f64>,
    pub set_kbps: Option<f64>,
    pub c_kbps: Option<f64>,
    pub fast_mode: Option<String>,
    pub fast_state: Option<String>,
    pub base_ms: Option<f64>,
    pub send_kbps: Option<f64>,
    pub win_frames: Option<f64>,
    pub dgram_loss_pct: Option<f64>,
}

pub fn merge_windows(logs: &[LogRow]) -> Vec<Window> {
    let of = |k: &str| -> Vec<&LogRow> { logs.iter().filter(|r| r.kind == k).collect() };
    let (udp, vfb, fast) = (of("udpwin"), of("vfb"), of("fast"));
    let nearest = |rows: &[&LogRow], t: f64, tol: f64| -> Option<usize> {
        let mut best: Option<(usize, f64)> = None;
        for (i, r) in rows.iter().enumerate() {
            let dt = (r.t_us as f64 / 1e6 - t).abs();
            if dt <= tol && best.map_or(true, |(_, b)| dt < b) {
                best = Some((i, dt));
            }
        }
        best.map(|(i, _)| i)
    };
    let mut out = Vec::new();
    for u in udp {
        let t = u.t_us as f64 / 1e6;
        let win_s = num(u.kv.get("win_s")).unwrap_or(5.0);
        let mut w = Window {
            t_s: t,
            frames: num(u.kv.get("frames")),
            ack_rtt_p50: split3(u.kv.get("ack_rtt_ms"), 0),
            ack_rtt_p95: split3(u.kv.get("ack_rtt_ms"), 1),
            base_ms: num(u.kv.get("base_ms")),
            win_frames: num(u.kv.get("win_frames")),
            send_kbps: num(u.kv.get("kB")).map(|kb| kb * 8.0 / win_s),
            ..Default::default()
        };
        if let Some(i) = nearest(&vfb, t + 1.0, 3.5) {
            let v = &vfb[i].kv;
            w.q_owd_p50 = split3(v.get("q_owd"), 0);
            w.q_owd_p95 = split3(v.get("q_owd"), 1);
            w.q_owd_max = split3(v.get("q_owd"), 2);
            w.dgram_loss_pct = num(v.get("dgram_loss"));
        }
        if let Some(i) = nearest(&fast, t + 1.0, 3.5) {
            let f = &fast[i].kv;
            w.set_kbps = num(f.get("set_kbps"));
            w.c_kbps = num(f.get("c_kbps"));
            w.fast_mode = f.get("mode").cloned();
            w.fast_state = f.get("state").cloned();
        }
        out.push(w);
    }
    out
}

/// What the summary needs besides the metrics.
pub struct SummaryCtx<'a> {
    pub tier: &'a str,
    pub build: String,
    pub trace: &'a Trace,
    pub cap_scale: f64,
    pub opts: &'a BTreeMap<String, String>,
    pub run_tag: String,
    pub dur_s: f64,
    pub lane: &'a str,
    /// b30: the scenario's viewer-only overrides.
    pub viewer_opts: &'a BTreeMap<String, String>,
}

impl Metrics {
    /// b30: the summary's new fields (schema v1, added keys only): `flags`, `caps`, `nack`,
    /// `repair`, `skip_pend`, `hold`, `input`. Host counters come from its own 5 s window lines
    /// (`UDPVIDEO host ... mode=live`), viewer counters from its receive windows; both over the
    /// whole run, so the last partial window is not in them.
    pub fn b30_summary(&self) -> serde_json::Map<String, Value> {
        let b = &self.b30;
        let v = &b.viewer;
        let host = |k: &str| -> u64 {
            self.logs
                .iter()
                .filter(|r| r.kind == "udpwin")
                .filter_map(|r| num(r.kv.get(k)))
                .sum::<f64>()
                .round() as u64
        };
        let caps = |c: u32| json!({"bits": c, "letters": crate::udp_video::caps::letters_of_caps(c)});
        let mut o = serde_json::Map::new();
        o.insert(
            "flags".into(),
            json!({"host": b.host_flags, "viewer": b.viewer_flags}),
        );
        o.insert(
            "caps".into(),
            json!({"offered": caps(b.offered), "negotiated": caps(b.negotiated),
                   "active_last": caps(b.active_last), "active_any": caps(b.active_any)}),
        );
        o.insert(
            "nack".into(),
            json!({"sent": v.nacks, "retx": host("retx"), "repaired": v.retx_repaired,
                   "late": v.retx_late, "retx_rx": v.retx_received, "frames": v.nack_frames,
                   "expired": v.nack_expired, "latch": v.nack_latch, "nack_rx": host("nack_rx"),
                   "retx_lost": host("retx_lost"), "test_drop": host("test_drop"),
                   "how": "sent: viewer Nack datagrams (each frame's twice); retx: host fragments resent; repaired: frames a resend completed; late: resends that came after the frame was given up"}),
        );
        o.insert(
            "repair".into(),
            json!({"lane": b.repair_lane, "tcp": b.repair_tcp, "dup": b.repair_dup,
                   "lane_rx": host("repair_rx"), "viewer_lane_sent": v.repairs,
                   "how": "requests acted on by the route that brought them first (lane Repair or TCP UdpVideoFeedback), dup: the other route's copies dropped"}),
        );
        o.insert(
            "lane_b30".into(),
            json!({"viewer_windows": v.windows, "timings_sent": v.timings, "timing_rx": host("timing_rx"),
                   "profiles_rx": v.profiles, "profile_lost": v.profile_lost,
                   "profiles_sent": host("profiles"), "input_acks_rx": v.input_acks}),
        );
        o.insert("skip_pend".into(), json!(host("skip_pend")));
        let hold_max = b.hold_spans_ms.iter().copied().fold(0.0f64, f64::max);
        o.insert(
            "hold".into(),
            json!({"count": b.holds, "ended": b.hold_spans_ms.len(),
                   "max_ms": r1(Some(hold_max)), "hold_drop": host("hold_drop"),
                   "how": "host hold start lines; max_ms: the viewer's silence a hold covered (silent ms at the start + start to end)"}),
        );
        o.insert("input".into(), self.input_summary());
        o
    }

    fn input_summary(&self) -> Value {
        let b = &self.b30;
        if b.input_gen.is_empty() && b.input_applied.is_empty() {
            return json!({"sent": 0});
        }
        let mut seen = std::collections::HashSet::new();
        let (mut dup, mut reorder, mut prev) = (0u64, 0u64, None::<i32>);
        let mut lat = Vec::new();
        let (mut on_lane, mut on_tcp) = (0u64, 0u64);
        for (x, t, lane) in &b.input_applied {
            if !seen.insert(*x) {
                dup += 1;
                continue;
            }
            if prev.is_some_and(|p| *x < p) {
                reorder += 1;
            }
            prev = Some(prev.map_or(*x, |p| p.max(*x)));
            if *lane {
                on_lane += 1;
            } else {
                on_tcp += 1;
            }
            if let Some((g, _)) = b.input_gen.get(x) {
                lat.push(t.saturating_sub(*g) as f64 / 1000.0);
            }
        }
        let top = prev.unwrap_or(-1);
        let missing = b
            .input_gen
            .keys()
            .filter(|x| **x <= top && !seen.contains(*x))
            .count();
        let sent_lane = b.input_gen.values().filter(|(_, l)| *l).count();
        let mut v = json!({"sent": b.input_gen.len(), "sent_lane": sent_lane,
                           "applied": seen.len(), "applied_lane": on_lane, "applied_tcp": on_tcp,
                           "dup": dup, "reordered": reorder, "missing": missing,
                           "lat_ms": {"p50": r1(pct(&lat, 0.5)), "p95": r1(pct(&lat, 0.95)), "max": r1(lat.iter().copied().reduce(f64::max))}});
        if let Some(h) = b.host_input {
            v["host"] = json!({"applied_lane": h.applied_lane, "applied_tcp": h.applied_tcp, "dup": h.dup,
                               "skipped_tcp": h.skipped_tcp, "dropped": h.dropped, "acks": h.acks,
                               "to_tcp": h.to_tcp, "to_udp": h.to_udp});
        }
        if let Some(s) = b.viewer_input {
            v["viewer"] = json!({"lane_events": s.lane_events, "tcp_events": s.tcp_events,
                                 "datagrams": s.datagrams, "resends": s.resends, "acks": s.acks,
                                 "to_tcp": s.to_tcp, "to_udp": s.to_udp});
        }
        v
    }
}

impl Metrics {
    /// The summary JSON (schema v1). Also writes `frames.csv` and `windows.csv` to `out_dir`.
    pub fn summary(&self, c: &SummaryCtx, out_dir: Option<&Path>) -> Value {
        let dur_us = (c.dur_s * 1e6) as u64;
        let warm_us = ((WARMUP_S.min(c.dur_s * 0.25)) * 1e6) as u64;
        let span_min = ((dur_us - warm_us) as f64 / 60e6).max(1e-9);

        // Shown frames in present order.
        let mut shown: Vec<(u64, u64)> = self
            .frames
            .values()
            .filter_map(|f| f.presented_us.map(|p| (p, f.captured_us)))
            .filter(|(p, _)| *p < dur_us)
            .collect();
        shown.sort();
        let in_run: Vec<(u64, u64)> = shown.iter().copied().filter(|(p, _)| *p >= warm_us).collect();

        // Onscreen fps per 1 s bucket.
        let n_buckets = ((dur_us - warm_us) / 1_000_000).max(1) as usize;
        let mut buckets = vec![0f64; n_buckets];
        for (p, _) in &in_run {
            let i = ((p - warm_us) / 1_000_000) as usize;
            if i < n_buckets {
                buckets[i] += 1.0;
            }
        }
        let fps_mean = buckets.iter().sum::<f64>() / n_buckets as f64;

        // Gaps (from the last shown frame before the warm-up end, and to the run's end).
        let mut prev = shown
            .iter()
            .rev()
            .find(|(p, _)| *p < warm_us)
            .map(|(p, _)| *p)
            .unwrap_or(warm_us);
        let mut freeze_ms = 0.0;
        let mut freeze_n = 0u64;
        let mut longest = 0.0f64;
        let mut stutters = 0u64;
        let mut freezes: Vec<(f64, f64)> = Vec::new(); // (t_ms of the gap start, counted ms)
        let mut gap_at = |from: u64, to: u64| {
            let gap = (to.saturating_sub(from)) as f64 / 1000.0;
            if gap >= FREEZE_MS {
                let ms = gap - FRAME_MS;
                freeze_ms += ms;
                freeze_n += 1;
                longest = longest.max(ms);
                freezes.push((from as f64 / 1000.0, ms));
            } else if gap >= STUTTER_MS {
                stutters += 1;
            }
        };
        for (p, _) in &in_run {
            gap_at(prev, *p);
            prev = *p;
        }
        gap_at(prev, dur_us);

        // g2g.
        let g2g: Vec<f64> = in_run
            .iter()
            .map(|(p, c)| p.saturating_sub(*c) as f64 / 1000.0)
            .collect();
        let mut hist = vec![0u64; G2G_BINS + 1];
        for g in &g2g {
            let i = ((g / G2G_BIN_MS) as usize).min(G2G_BINS);
            hist[i] += 1;
        }

        // Episodes and freezes outside them.
        let episodes: Vec<(String, f64, f64)> = c
            .trace
            .episodes
            .iter()
            .map(|e| (e.name.clone(), e.start_ms, e.start_ms + e.dur_ms))
            .collect();
        let outside = freezes
            .iter()
            .filter(|(t, ms)| {
                !episodes
                    .iter()
                    .any(|(_, s, e)| *t <= e + EPISODE_TAIL_MS && t + ms + FRAME_MS >= *s)
            })
            .map(|(_, ms)| *ms)
            .fold(0.0f64, f64::max);
        let eps_json: Vec<Value> = episodes
            .iter()
            .map(|(name, s, e)| {
                json!({"name": name, "start_ms": r3(*s), "end_ms": r3(*e),
                       "recover_ms": recover_ms(&shown, *s, *e, dur_us).map(|x| (x * 10.0).round() / 10.0)})
            })
            .collect();

        // Lane. Before the first activation the video goes over TCP too: a lane that never comes
        // up (a handshake that always fails) is one stop and TCP for the whole run, a late first
        // activation adds its TCP time from the warm-up end.
        let first_active = self
            .lane
            .iter()
            .find(|e| e.active && e.t_us < dur_us)
            .map(|e| e.t_us);
        let mut stops = 0u64;
        let mut tcp_us = 0u64;
        let mut reasons = Vec::new();
        match first_active {
            None => {
                stops = 1;
                tcp_us = dur_us.saturating_sub(warm_us);
                reasons.push("never_active".to_owned());
            }
            Some(f) => tcp_us += f.saturating_sub(warm_us),
        }
        let mut down_since: Option<u64> = None;
        for e in &self.lane {
            if e.t_us >= dur_us {
                break;
            }
            if e.active {
                if let Some(s) = down_since.take() {
                    tcp_us += e.t_us.saturating_sub(s.max(warm_us)).min(e.t_us.saturating_sub(s));
                }
            } else if first_active.is_some_and(|f| e.t_us >= f) && down_since.is_none() {
                down_since = Some(e.t_us);
                if e.t_us >= warm_us {
                    stops += 1;
                    reasons.push(e.reason.clone());
                }
            }
        }
        if let Some(s) = down_since {
            tcp_us += dur_us.saturating_sub(s.max(warm_us));
        }
        let tcp_us = tcp_us as f64;

        // Bitrate.
        let ks: Vec<&KbpsSample> = self
            .kbps
            .iter()
            .filter(|k| k.t_us >= warm_us && k.t_us < dur_us)
            .collect();
        let set_vals: Vec<f64> = ks.iter().map(|k| k.set_kbps as f64).collect();
        let qos_fps: Vec<f64> = ks.iter().map(|k| k.fps as f64).collect();
        let set_mean = (!set_vals.is_empty()).then(|| set_vals.iter().sum::<f64>() / set_vals.len() as f64);
        let cuts = ks.windows(2).filter(|w| w[1].set_kbps < w[0].set_kbps).count();
        // Delivered bitrate: the video payload (encoded frame bytes) of the frames that reached
        // the viewer's decoder path in [warm-up, end), lane or TCP. FEC parity, pings and headers
        // are not picture: they are in `wire_mean` only, so more FEC is not scored as bitrate.
        let span_s = ((dur_us - warm_us) as f64 / 1e6).max(1e-9);
        let payload: u64 = self
            .frames
            .values()
            .filter(|f| f.arrived_us.is_some_and(|a| a >= warm_us && a < dur_us))
            .map(|f| f.bytes as u64)
            .sum();
        let deliv_kbps = payload as f64 * 8.0 / 1000.0 / span_s;
        let (b0, b1) = ((warm_us / 1_000_000) as usize, (dur_us / 1_000_000) as usize);
        let wire: u64 = self
            .wire
            .iter()
            .enumerate()
            .filter(|(i, _)| *i >= b0 && *i < b1)
            .map(|(_, b)| *b)
            .sum();
        let wire_kbps = wire as f64 * 8.0 / 1000.0 / ((b1.saturating_sub(b0)).max(1) as f64);

        // IDR: key frames captured after the warm-up.
        let idr = self
            .frames
            .values()
            .filter(|f| f.key && f.captured_us >= warm_us && f.captured_us < dur_us)
            .count() as f64;

        // Windows (S1 log lines) or the S0 samples.
        let wins = merge_windows(&self.logs);
        let active: Vec<&Window> = wins.iter().filter(|w| w.frames.unwrap_or(0.0) >= 30.0).collect();
        let col = |f: &dyn Fn(&Window) -> Option<f64>| -> Vec<f64> {
            active.iter().filter_map(|w| f(w)).collect()
        };
        let (ack50, ack95, q50, q95, wset) = if !wins.is_empty() {
            (
                col(&|w| w.ack_rtt_p50),
                col(&|w| w.ack_rtt_p95),
                col(&|w| w.q_owd_p50),
                col(&|w| w.q_owd_p95),
                col(&|w| w.set_kbps),
            )
        } else {
            let a = windowed(&self.s0_ack, dur_us);
            let q = windowed(&self.s0_q, dur_us);
            (
                a.iter().map(|x| x.0).collect(),
                a.iter().map(|x| x.1).collect(),
                q.iter().map(|x| x.0).collect(),
                q.iter().map(|x| x.1).collect(),
                Vec::new(),
            )
        };
        let set_median = pct(&set_vals, 0.5);

        // Loss.
        let ns = self.netem.unwrap_or_default();
        let dgram_loss = if ns.down > 0 {
            (ns.drop_loss + ns.drop_buffer + ns.drop_outage) as f64 / ns.down as f64
        } else {
            0.0
        };

        // Validity: the proxy's release lateness, the 1 ms loops' and the capture's wake
        // lateness (a descheduled viewer or host loop moves pop, feedback and present times).
        let late: Vec<f64> = self.late_us.iter().map(|x| *x as f64).collect();
        let late_p99 = pct(&late, 0.99).unwrap_or(0.0);
        let loop_late: Vec<f64> = self.loop_late_us.iter().map(|x| *x as f64).collect();
        let cap_late: Vec<f64> = self.capture_late_us.iter().map(|x| *x as f64).collect();
        let loop_p99 = pct(&loop_late, 0.99).unwrap_or(0.0);
        let cap_p99 = pct(&cap_late, 0.99).unwrap_or(0.0);
        let mut invalid_why = Vec::new();
        if late_p99 > 2000.0 {
            invalid_why.push(format!("sched_late_p99_us={late_p99:.0}"));
        }
        if loop_p99 > LOOP_LATE_P99_MAX_US {
            invalid_why.push(format!("loop_late_p99_us={loop_p99:.0}"));
        }
        if cap_p99 > LOOP_LATE_P99_MAX_US {
            invalid_why.push(format!("capture_late_p99_us={cap_p99:.0}"));
        }
        if self.frames.is_empty() {
            invalid_why.push("no frames".to_owned());
        }
        let valid = invalid_why.is_empty();

        let mut events: Vec<Value> = freezes
            .iter()
            .map(|(t, ms)| json!({"type": "freeze", "t_ms": r3(*t), "ms": r3(*ms)}))
            .collect();
        for e in &self.lane {
            events.push(json!({"type": if e.active {"lane_active"} else {"lane_stop"},
                               "t_ms": r3(e.t_us as f64 / 1000.0), "reason": e.reason}));
        }

        let fps_p10 = pct(&buckets, 0.10);
        let mut s = json!({
            "schema": 1,
            "tier": c.tier,
            "run_tag": c.run_tag,
            "build": c.build,
            "trace": c.trace.name,
            "profile": c.trace.profile,
            "lane_kind": c.lane,
            "cap_scale": c.cap_scale,
            "opts": c.opts,
            "dur_s": c.dur_s,
            "warmup_s": warm_us as f64 / 1e6,
            "valid": valid,
            "sched_late_p99_us": late_p99.round(),
            "sched_late": {"n": late.len(), "p50_us": r1(pct(&late, 0.5)), "p999_us": r1(pct(&late, 0.999)),
                           "max_us": late.iter().copied().fold(0.0, f64::max)},
            "fps_onscreen": {"mean": r1(Some(fps_mean)), "p10": r1(fps_p10), "p01": r1(pct(&buckets, 0.01))},
            "g2g_ms": {"p50": r1(pct(&g2g, 0.5)), "p95": r1(pct(&g2g, 0.95)), "p99": r1(pct(&g2g, 0.99)),
                       "hist": hist, "hist_bin_ms": G2G_BIN_MS},
            "freeze": {"ms_per_min": r1(Some(freeze_ms / span_min)), "count": freeze_n,
                       "longest_ms": r1(Some(longest)), "longest_outside_ms": r1(Some(outside))},
            "stutter_per_min": r1(Some(stutters as f64 / span_min)),
            "lane": {"stops": stops, "tcp_s": r1(Some(tcp_us / 1e6)), "reasons": reasons,
                     "ever_active": first_active.is_some(),
                     "first_active_ms": first_active.map(|t| t as f64 / 1000.0)},
            "idr_per_min": r3(idr / span_min),
            "kbps": {"set_mean": r1(set_mean), "set_median": r1(set_median),
                     "delivered_mean": r1(Some(deliv_kbps)), "wire_mean": r1(Some(wire_kbps)),
                     "delivered_how": "video payload of frames arrived after the warm-up (wire_mean: every datagram and TCP message)",
                     "cuts_per_min": r3(cuts as f64 / span_min),
                     "set_median_windows": r1(pct(&wset, 0.5))},
            "qos_fps": {"mean": r1((!qos_fps.is_empty()).then(|| qos_fps.iter().sum::<f64>() / qos_fps.len() as f64)), "p10": r1(pct(&qos_fps, 0.1))},
            "q_owd_ms": {"p50": r1(pct(&q50, 0.5)), "p95": r1(pct(&q95, 0.5)), "hist": [],
                         "how": "median over 5 s windows (frames>=30) of the window p50 / p95"},
            "ack_rtt_ms": {"p50": r1(pct(&ack50, 0.5)), "p95": r1(pct(&ack95, 0.5)), "hist": [],
                           "how": "median over 5 s windows (frames>=30) of the window p50 / p95"},
            "windows": {"n": wins.len(), "active": active.len()},
            "loss": {"dgram": dgram_loss, "frames_lost": self.frames_lost,
                     "fec_rec": self.fec_rec,
                     "netem": {"down": ns.down, "delivered": ns.delivered, "drop_loss": ns.drop_loss,
                               "drop_buffer": ns.drop_buffer, "drop_outage": ns.drop_outage,
                               "up": ns.up, "up_drop": ns.up_drop, "relay": ns.relay,
                               "relay_serialized_bytes": ns.relay_serialized_bytes}},
            "frames": {"captured": self.frames.len(),
                       "shown": in_run.len(),
                       "keys": self.keys},
            "episodes": eps_json,
            "events": events,
            "notes": self.notes,
        });
        // (outside the json! above: one macro call that large hits the recursion limit)
        if let Some(o) = s.as_object_mut() {
            o.insert("loop_late_p99_us".into(), json!(loop_p99.round()));
            o.insert("capture_late_p99_us".into(), json!(cap_p99.round()));
            o.insert(
                "loop_late".into(),
                json!({"n": loop_late.len(), "p50_us": r1(pct(&loop_late, 0.5)),
                       "max_us": loop_late.iter().copied().fold(0.0, f64::max),
                       "capture_n": cap_late.len(), "capture_p50_us": r1(pct(&cap_late, 0.5)),
                       "limit_p99_us": LOOP_LATE_P99_MAX_US}),
            );
            o.insert("invalid_why".into(), json!(invalid_why));
            o.insert("viewer_opts".into(), json!(c.viewer_opts));
            o.extend(self.b30_summary());
        }
        if let Some(dir) = out_dir {
            let _ = self.write_frames_csv(&dir.join("frames.csv"));
            let _ = write_windows_csv(&dir.join("windows.csv"), &wins);
        }
        s
    }

    fn write_frames_csv(&self, path: &Path) -> std::io::Result<()> {
        let mut w = std::io::BufWriter::new(std::fs::File::create(path)?);
        writeln!(
            w,
            "pts,captured_us,queued_us,bytes,key,tcp,arrived_us,released_us,decoded_us,presented_us"
        )?;
        let o = |x: Option<u64>| x.map_or(String::new(), |v| v.to_string());
        for f in self.frames.values() {
            writeln!(
                w,
                "{},{},{},{},{},{},{},{},{},{}",
                f.pts,
                f.captured_us,
                f.queued_us,
                f.bytes,
                f.key as u8,
                f.tcp as u8,
                o(f.arrived_us),
                o(f.released_us),
                o(f.decoded_us),
                o(f.presented_us)
            )?;
        }
        w.flush()
    }
}

fn write_windows_csv(path: &Path, wins: &[Window]) -> std::io::Result<()> {
    let mut w = std::io::BufWriter::new(std::fs::File::create(path)?);
    writeln!(w, "t,frames,ack_rtt_ms_p50,ack_rtt_ms_p95,base_ms,q_owd_p50,q_owd_p95,q_owd_max,set_kbps,c_kbps,fast_mode,fast_state,send_kbps,win_frames,dgram_loss_pct")?;
    let o = |x: Option<f64>| x.map_or(String::new(), |v| format!("{v}"));
    for x in wins {
        writeln!(
            w,
            "{:.3},{},{},{},{},{},{},{},{},{},{},{},{},{},{}",
            x.t_s,
            o(x.frames),
            o(x.ack_rtt_p50),
            o(x.ack_rtt_p95),
            o(x.base_ms),
            o(x.q_owd_p50),
            o(x.q_owd_p95),
            o(x.q_owd_max),
            o(x.set_kbps),
            o(x.c_kbps),
            x.fast_mode.clone().unwrap_or_default(),
            x.fast_state.clone().unwrap_or_default(),
            o(x.send_kbps),
            o(x.win_frames),
            o(x.dgram_loss_pct)
        )?;
    }
    w.flush()
}

/// S0 samples in 5 s windows: (p50, p95) of each window with at least 30 samples.
fn windowed(samples: &[(u64, f64)], dur_us: u64) -> Vec<(f64, f64)> {
    let mut out = Vec::new();
    let mut t = 0u64;
    while t < dur_us {
        let v: Vec<f64> = samples
            .iter()
            .filter(|(at, _)| *at >= t && *at < t + 5_000_000)
            .map(|(_, x)| *x)
            .collect();
        if v.len() >= 30 {
            out.push((pct(&v, 0.5).unwrap(), pct(&v, 0.95).unwrap()));
        }
        t += 5_000_000;
    }
    out
}

/// `recover_ms` of an episode [start_ms, end_ms]: see the module doc. None: not within the run.
fn recover_ms(shown: &[(u64, u64)], start_ms: f64, end_ms: f64, dur_us: u64) -> Option<f64> {
    let g = |from_us: u64, to_us: u64| -> Vec<f64> {
        shown
            .iter()
            .filter(|(p, _)| *p >= from_us && *p < to_us)
            .map(|(p, c)| p.saturating_sub(*c) as f64 / 1000.0)
            .collect()
    };
    let s_us = (start_ms * 1000.0) as u64;
    let e_us = (end_ms * 1000.0) as u64;
    let pre = pct(&g(s_us.saturating_sub(10_000_000), s_us), 0.5)?;
    let mut t = e_us.max(1_000_000);
    while t <= dur_us {
        let w = g(t.saturating_sub(1_000_000), t);
        if w.len() >= 55 && pct(&w, 0.5).is_some_and(|m| m <= pre + 20.0) {
            return Some((t - e_us) as f64 / 1000.0);
        }
        t += 100_000;
    }
    None
}

/// The vsync tick a release at `release_us` is shown at (a frame needs ~1 ms to reach the
/// texture before the tick).
pub fn present_tick(release_us: u64) -> u64 {
    let k = ((release_us as f64 + 1000.0) / VSYNC_US).ceil();
    (k * VSYNC_US) as u64
}

/// Time the product's UI callback takes after the release (`present_end` is read right after
/// `video_callback`); part of the feedback's present time.
pub const UI_CALLBACK_US: u64 = 300;

/// Decode, release and present of the frames playout hands out, in order (both tiers).
/// The release is `Playout::wait_release`'s: a frame held on schedule (paced) is released at
/// max(decode end, its due time, previous release + half an interval), read from playout
/// (`Playout::current_release`); any other frame at its decode end. It is shown at the next
/// 60 Hz tick.
pub struct Presenter {
    decoder_free_us: u64,
    last_release_us: Option<u64>,
    last_shown: Option<(u64, i64)>,
}

/// What became of one frame taken out of playout.
#[derive(Clone, Copy, Debug)]
pub struct Presented {
    pub pts: i64,
    pub decoded_us: u64,
    /// When smooth playout released it to the UI (shown frames).
    pub release_us: Option<u64>,
    /// The present tick, if shown.
    pub present_us: Option<u64>,
    /// An earlier frame that lost its present tick to this one (pts).
    pub replaced: Option<i64>,
}

impl Default for Presenter {
    fn default() -> Self {
        Self::new()
    }
}

impl Presenter {
    pub fn new() -> Self {
        Self {
            decoder_free_us: 0,
            last_release_us: None,
            last_shown: None,
        }
    }

    /// The decode of a frame playout released at `pop_us`, taking `decode_us` once the decoder
    /// is free: its end.
    pub fn decode(&mut self, pop_us: u64, decode_us: u64) -> u64 {
        let start = pop_us.max(self.decoder_free_us);
        let end = start + decode_us;
        self.decoder_free_us = end;
        end
    }

    /// Release and present of a frame decoded by `end_us`. `show`: playout's verdict (after its
    /// `recheck`); `paced`: (due time, least spacing after the previous release) of a frame held
    /// on schedule, from `Playout::current_release`.
    pub fn present(&mut self, pts: i64, end_us: u64, show: bool, paced: Option<(u64, u64)>) -> Presented {
        let end = end_us;
        if !show {
            return Presented {
                pts,
                decoded_us: end,
                release_us: None,
                present_us: None,
                replaced: None,
            };
        }
        let mut release = end;
        if let Some((due_us, half_us)) = paced {
            release = release.max(due_us);
            if let Some(l) = self.last_release_us {
                release = release.max(l + half_us);
            }
        }
        self.last_release_us = Some(release);
        let tick = present_tick(release);
        let replaced = match self.last_shown {
            Some((t, p)) if t == tick => Some(p),
            _ => None,
        };
        self.last_shown = Some((tick, pts));
        Presented {
            pts,
            decoded_us: end,
            release_us: Some(release),
            present_us: Some(tick),
            replaced,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn presenter_late_frame_shows_after_decode_not_pop_plus_lead() {
        let mut p = Presenter::new();
        // due 10 ms in the past (a late frame): released at decode end, shown at the next tick
        let pop = 1_000_000u64;
        let end = p.decode(pop, 3_000);
        let pr = p.present(1, end, true, Some((pop - 10_000, 8_333)));
        assert_eq!(pr.release_us, Some(pop + 3_000));
        assert_eq!(pr.present_us, Some(present_tick(pop + 3_000)));
        // on time: waits for its due time
        let pop2 = 1_100_000u64;
        let end2 = p.decode(pop2, 2_000);
        let pr2 = p.present(2, end2, true, Some((pop2 + 9_000, 8_333)));
        assert_eq!(pr2.release_us, Some(pop2 + 9_000));
        // not paced (immediate): decode end
        let end3 = p.decode(1_200_000, 2_000);
        assert_eq!(p.present(3, end3, true, None).release_us, Some(1_202_000));
    }

    /// b30: hold lines and host window counters reach the summary's new fields.
    #[test]
    fn b30_sim_summary_hold_and_counters() {
        let mut m = Metrics::new(Instant::now());
        m.on_log_line(8_000_000, "UDPVIDEO host conn=1 hold start: viewer silent 1004 ms, video paused, stop after 5 s");
        m.on_log_line(8_600_000, "UDPVIDEO host conn=1 lane=00000000000000aa hold end: viewer heard again, repair display=0");
        m.on_log_line(10_000_000, "UDPVIDEO host conn=1 lane=00000000000000aa mode=live win_s=5.0 frames=300 keys=1 test_loss=10 test_drop=3 retx=2 nack_rx=4 skip_pend=7 holds=1");
        m.on_log_line(15_000_000, "UDPVIDEO host conn=1 lane=00000000000000aa mode=live win_s=5.0 frames=300 keys=0 test_loss=10 retx=1");
        let b = m.b30_summary();
        assert_eq!(b["hold"]["count"], 1);
        assert_eq!(b["hold"]["max_ms"], 1604.0);
        assert_eq!(b["nack"]["retx"], 3);
        assert_eq!(b["nack"]["test_drop"], 3);
        assert_eq!(b["skip_pend"], 7);
        assert_eq!(b["input"]["sent"], 0);
        // the window lines still merge as before
        assert_eq!(merge_windows(&m.logs).len(), 2);
    }

    #[test]
    fn lane_never_active_counts_as_tcp() {
        let t0 = Instant::now();
        let tr = Trace::parse(
            "x",
            "t_ms,win,rate_kbps,base_fwd_ms,fwd_extra_ms,fwd_jitter_ms,fwd_stall_ms,base_rev_ms,rev_extra_ms,rev_stall_ms,ge_p,ge_r,outage,relay_rtt_ms\n0,0,1000,1,0,0,0,1,0,0,0,1,0,10\n",
            "start_ms,dur_ms,kind,value,src\n",
            "{\"slot_ms\": 50}",
        )
        .unwrap();
        let opts = BTreeMap::new();
        let ctx = SummaryCtx {
            tier: "S1",
            build: "t".into(),
            trace: &tr,
            cap_scale: 1.0,
            opts: &opts,
            run_tag: String::new(),
            dur_s: 60.0,
            lane: "wan",
            viewer_opts: &opts,
        };
        let mut m = Metrics::new(t0);
        m.on_frame(FrameRec {
            pts: 1,
            bytes: 1000,
            arrived_us: Some(20_000_000),
            ..Default::default()
        });
        let s = m.summary(&ctx, None);
        assert_eq!(s["lane"]["stops"], 1);
        assert_eq!(s["lane"]["tcp_s"], 50.0);
        assert_eq!(s["lane"]["ever_active"], false);
        // 1000 B over the 50 s after the warm-up
        assert_eq!(s["kbps"]["delivered_mean"], 0.2);
        // late first activation at 40 s: 30 s of TCP, no stop
        m.lane_event(40_000_000, true, "active");
        let s = m.summary(&ctx, None);
        assert_eq!(s["lane"]["stops"], 0);
        assert_eq!(s["lane"]["tcp_s"], 30.0);
    }
}

/// Applies a `Presented` to the frame records.
pub fn record_presented(m: &mut Metrics, p: &Presented, released_us: u64) {
    if let Some(prev) = p.replaced {
        if let Some(f) = m.frame(prev) {
            f.presented_us = None;
        }
    }
    if let Some(f) = m.frame(p.pts) {
        f.released_us = Some(released_us);
        f.decoded_us = Some(p.decoded_us);
        f.presented_us = p.present_us;
    }
}
