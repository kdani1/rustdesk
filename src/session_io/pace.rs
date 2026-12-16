//! b23: pacing of video writes on a split TCP session (option `tcp-video-pace`, off by default;
//! docs/LATENCY-METRICS.md "Host: TCP video write pacing").
//!
//! A frame written in one piece leaves the host at line rate, a burst a shallow queue or a
//! policer on the way (a phone hotspot, a tethering shaper) may drop the tail of, which TCP then
//! repairs one round trip or one RTO later. Paced, the writer hands the encrypted message to the
//! socket in chunks at a rate that follows the stream, not the link:
//! `R = clamp(frame / (0.75 x frame interval), k x ref, 2.5 x ref)`, with `ref` the larger of the
//! encoder's bitrate and the frame bytes queued over the last second (measured at enqueue: at
//! send, while the pacer is backlogged, the rate would follow itself). The wire is unchanged:
//! one message, one nonce, the same framing; only the spacing of its bytes changes.
//!
//! The wait between chunks uses the UDP lane's high-resolution [`Waiter`] on one thread per
//! paced writer (a tokio sleep rounds up to the 1 ms or 15.6 ms tick, which would clump the
//! chunks into the bursts this is meant to remove).

use crate::udp_video::pacing::{Pacer, Waiter};
use base::config::keys;
use hbb_common::{config::Config, log, tokio};
use std::{
    collections::VecDeque,
    sync::mpsc,
    time::{Duration, Instant},
};

/// The highest multiple of `ref` the rate takes.
pub const KMAX: f64 = 2.5;
/// Bucket depth: what goes out at once after an idle gap.
pub const BUCKET_BYTES: usize = 8 * 1024;
/// The smallest chunk: 4 KB and at least 3 full TCP segments.
const MIN_CHUNK: usize = 3 * 1460;
/// A chunk carries this much time at the rate.
const CHUNK_SPAN: Duration = Duration::from_millis(4);
/// The option is read again after this long.
const OPTION_EVERY: Duration = Duration::from_secs(1);
const LOG_EVERY: Duration = Duration::from_secs(1);

#[cfg(test)]
thread_local! {
    // Tests: k without writing the option to the config.
    pub static FORCED_K: std::cell::Cell<Option<f64>> = const { std::cell::Cell::new(None) };
}

/// k from the option value: None is off (empty, "0", negative or not a number).
pub fn parse_k(v: &str) -> Option<f64> {
    let k: f64 = v.trim().parse().ok()?;
    (k.is_finite() && k > 0.0).then(|| k.clamp(1.0, KMAX))
}

/// The pacing rate for a frame of `bytes`, bytes per second, with `ref_bps` the stream's
/// reference in bits per second. None (unpaced) while there is no reference yet.
pub fn rate(bytes: usize, interval: Duration, ref_bps: f64, k: f64) -> Option<f64> {
    let reference = ref_bps / 8.0;
    if !(reference > 0.0) || !reference.is_finite() {
        return None;
    }
    let span = interval.as_secs_f64() * 0.75;
    let by_frame = if span > 0.0 {
        bytes as f64 / span
    } else {
        f64::INFINITY
    };
    let lo = k * reference;
    Some(by_frame.clamp(lo, (KMAX * reference).max(lo)))
}

/// Chunk size at `rate` (bytes per second): `max(4 KB, R x 4 ms)`, at least 3 segments.
pub fn chunk_bytes(rate: f64) -> usize {
    let by_rate = rate * CHUNK_SPAN.as_secs_f64();
    if by_rate.is_finite() && by_rate > MIN_CHUNK as f64 {
        by_rate as usize
    } else {
        MIN_CHUNK
    }
}

/// How one video frame is written.
#[derive(Clone, Copy, Debug)]
pub struct Plan {
    /// Bytes per second.
    pub rate: f64,
    pub chunk: usize,
    /// `bytes / rate`: how long the frame's write is expected to take. The estimator does not
    /// read a stall or a queue into this (`ConnFastAbr::on_pace`).
    pub expected: Duration,
    /// The reference, bits per second.
    pub ref_bps: f64,
}

/// What a paced write did.
#[derive(Clone, Copy, Debug)]
pub struct Paced {
    /// Time spent waiting for the pacer (the frame's bucket debt), not for the socket.
    pub waited: Duration,
    /// When the last chunk was handed to the socket: the frame's send time.
    pub last_chunk_at: std::time::Instant,
    pub chunks: u32,
}

// One thread per paced writer waits with the high-resolution timer and wakes the writer task.
struct PaceTimer(mpsc::Sender<(Instant, tokio::sync::oneshot::Sender<()>)>);

impl PaceTimer {
    fn spawn() -> Option<Self> {
        let (tx, rx) = mpsc::channel::<(Instant, tokio::sync::oneshot::Sender<()>)>();
        std::thread::Builder::new()
            .name("tcp-video-pace".to_owned())
            .spawn(move || {
                let mut waiter = Waiter::new();
                // Ends when the writer (the sender) is gone.
                while let Ok((deadline, done)) = rx.recv() {
                    waiter.wait_until(deadline);
                    let _ = done.send(());
                }
            })
            .map_err(|e| log::warn!("tcp-video-pace: no timer thread: {e}"))
            .ok()?;
        Some(Self(tx))
    }
}

#[derive(Default)]
struct Window {
    frames: u32,
    chunks: u32,
    rate_sum: f64,
    ref_sum: f64,
    wait: Duration,
    debt_max: Duration,
    spread_max: Duration,
}

/// The split writer's pacing state.
pub struct VideoPace {
    k: Option<f64>,
    k_read: Option<Instant>,
    interval: Duration,
    last_queued: Option<Instant>,
    // Frame bytes by queue time over the last second.
    enq: VecDeque<(Instant, usize)>,
    pacer: Pacer,
    timer: Option<PaceTimer>,
    timer_failed: bool,
    window: Window,
    window_start: Option<Instant>,
}

impl VideoPace {
    pub fn new() -> Self {
        Self {
            k: None,
            k_read: None,
            interval: Duration::from_micros(16_667),
            last_queued: None,
            enq: VecDeque::new(),
            pacer: Pacer::new(0.0, BUCKET_BYTES, Instant::now()),
            timer: None,
            timer_failed: false,
            window: Window::default(),
            window_start: None,
        }
    }

    fn refresh_k(&mut self, now: Instant) {
        if self
            .k_read
            .is_some_and(|t| now.saturating_duration_since(t) < OPTION_EVERY)
        {
            return;
        }
        self.k_read = Some(now);
        #[cfg(test)]
        if let Some(k) = FORCED_K.with(|k| k.get()) {
            self.k = Some(k);
            return;
        }
        self.k = parse_k(&Config::get_option(keys::OPTION_TCP_VIDEO_PACE));
    }

    /// A video frame of `bytes` queued at `queued` is about to be written on a session that may
    /// be paced, with the encoder at `target_kbps`. None: write it in one piece, as before.
    pub fn plan(
        &mut self,
        queued: Instant,
        bytes: usize,
        target_kbps: u32,
        now: Instant,
    ) -> Option<Plan> {
        self.refresh_k(now);
        let k = self.k?;
        self.plan_with(k, queued, bytes, target_kbps, now)
    }

    fn plan_with(
        &mut self,
        k: f64,
        queued: Instant,
        bytes: usize,
        target_kbps: u32,
        now: Instant,
    ) -> Option<Plan> {
        if let Some(last) = self.last_queued {
            let dt = queued.saturating_duration_since(last);
            if dt > Duration::ZERO {
                let dt = dt.clamp(Duration::from_millis(4), Duration::from_millis(100));
                self.interval = (self.interval * 7 + dt) / 8;
            }
        }
        self.last_queued = Some(queued);
        while self
            .enq
            .front()
            .is_some_and(|(t, _)| queued.saturating_duration_since(*t) >= Duration::from_secs(1))
        {
            self.enq.pop_front();
        }
        let out_1s = self.enq.iter().map(|(_, b)| *b as f64).sum::<f64>() * 8.0;
        self.enq.push_back((queued, bytes));
        let ref_bps = (target_kbps as f64 * 1000.0).max(out_1s);
        let Some(r) = rate(bytes, self.interval, ref_bps, k) else {
            self.pacer.set_rate(0.0, now);
            return None;
        };
        self.pacer.set_rate(r, now);
        Some(Plan {
            rate: r,
            chunk: chunk_bytes(r),
            expected: Duration::from_secs_f64(bytes as f64 / r),
            ref_bps,
        })
    }

    /// How long after `now` a chunk of `bytes` may go.
    pub fn schedule(&mut self, bytes: usize, now: Instant) -> Duration {
        self.pacer.schedule(bytes, now)
    }

    /// Waits until `deadline` on the timer thread (a tokio sleep without it).
    pub async fn wait_until(&mut self, deadline: Instant) {
        if self.timer.is_none() && !self.timer_failed {
            self.timer = PaceTimer::spawn();
            self.timer_failed = self.timer.is_none();
        }
        if let Some(t) = &self.timer {
            let (tx, rx) = tokio::sync::oneshot::channel();
            if t.0.send((deadline, tx)).is_ok() && rx.await.is_ok() {
                return;
            }
            self.timer = None;
            self.timer_failed = true;
        }
        tokio::time::sleep_until(deadline.into()).await;
    }

    /// A paced frame was written in `spread`; one line per second while frames are paced.
    pub fn on_written(&mut self, conn: i32, plan: &Plan, paced: &Paced, spread: Duration) {
        let w = &mut self.window;
        w.frames += 1;
        w.chunks += paced.chunks;
        w.rate_sum += plan.rate * 8.0 / 1000.0;
        w.ref_sum += plan.ref_bps / 1000.0;
        w.wait += paced.waited;
        w.debt_max = w.debt_max.max(paced.waited);
        w.spread_max = w.spread_max.max(spread);
        let now = Instant::now();
        let start = *self.window_start.get_or_insert(now);
        if now.saturating_duration_since(start) < LOG_EVERY {
            return;
        }
        let w = std::mem::take(&mut self.window);
        self.window_start = Some(now);
        let n = w.frames.max(1) as f64;
        let ms = |d: Duration| d.as_secs_f64() * 1000.0;
        log::info!(
            "LATENCY tcp_pace conn={} k={:.2} frames={} chunks={} pace_kbps={:.0} pace_ref={:.0} spread_ms_max={:.1} pace_wait_ms={:.1} pace_debt_ms={:.1}",
            conn,
            self.k.unwrap_or(0.0),
            w.frames,
            w.chunks,
            w.rate_sum / n,
            w.ref_sum / n,
            ms(w.spread_max),
            ms(w.wait),
            ms(w.debt_max),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const IV: Duration = Duration::from_micros(16_667);

    #[test]
    fn latency_tcp_pace_option() {
        assert_eq!(parse_k(""), None);
        assert_eq!(parse_k("0"), None);
        assert_eq!(parse_k("-1"), None);
        assert_eq!(parse_k("N"), None);
        assert_eq!(parse_k("NaN"), None);
        assert_eq!(parse_k("1.25"), Some(1.25));
        assert_eq!(parse_k(" 1.5 "), Some(1.5));
        assert_eq!(parse_k("0.5"), Some(1.0));
        assert_eq!(parse_k("9"), Some(KMAX));
    }

    // R = clamp(frame / (0.75 x interval), k x ref, 2.5 x ref) at ref 6.6 Mbps, 60 fps, k 1.25.
    #[test]
    fn latency_tcp_pace_rate() {
        let mbps = |r: f64| r * 8.0 / 1e6;
        // An average P-frame (13.75 KB): the frame term (8.8 Mbps) lies between k x ref (8.25)
        // and 2.5 x ref (16.5).
        let r = rate(13_750, IV, 6.6e6, 1.25).unwrap();
        assert!((mbps(r) - 8.8).abs() < 0.01, "{}", mbps(r));
        // A small frame goes at k x ref.
        let r = rate(2_000, IV, 6.6e6, 1.25).unwrap();
        assert!((mbps(r) - 8.25).abs() < 1e-9, "{}", mbps(r));
        // A 120 KB IDR is capped at 2.5 x ref: 16.5 Mbps, about 58 ms.
        let r = rate(120_000, IV, 6.6e6, 1.25).unwrap();
        assert!((mbps(r) - 16.5).abs() < 1e-9);
        assert!((120_000.0 / r * 1000.0 - 58.2).abs() < 0.1);
        // No reference: unpaced.
        assert!(rate(120_000, IV, 0.0, 1.25).is_none());
        // k above 2.5 never lowers the cap below k x ref.
        let r = rate(1_000, IV, 8e6, 2.5).unwrap();
        assert!((r - 2.5e6).abs() < 1e-6);
    }

    #[test]
    fn latency_tcp_pace_chunks() {
        // 4 ms of 8.25 Mbps is 4125 B: three segments (4380 B) win.
        assert_eq!(chunk_bytes(8.25e6 / 8.0), MIN_CHUNK);
        // 4 ms of 50 Mbps: 25 KB.
        assert_eq!(chunk_bytes(50e6 / 8.0), 25_000);
        assert_eq!(chunk_bytes(f64::INFINITY), MIN_CHUNK);
    }

    // ref is the larger of the encoder's bitrate and the bytes queued over 1 s (measured before
    // the frame itself), and a paced frame of N bytes takes about (N - bucket) / R.
    #[test]
    fn latency_tcp_pace_reference_and_schedule() {
        let t0 = Instant::now();
        let mut p = VideoPace::new();
        // The encoder overshoots its 4 Mbps target: 60 frames of 16.5 KB in a second is 7.9 Mbps.
        let mut plan = None;
        for i in 0..61u32 {
            let at = t0 + IV * i;
            plan = p.plan_with(1.25, at, 16_500, 4_000, at);
        }
        let plan = plan.unwrap();
        assert!((plan.ref_bps - 7.92e6).abs() < 0.2e6, "{}", plan.ref_bps);
        // The encoder target wins when the output is below it.
        let mut q = VideoPace::new();
        let plan2 = q.plan_with(1.25, t0, 16_500, 4_000, t0).unwrap();
        assert_eq!(plan2.ref_bps, 4e6);
        // Schedule a 120 KB frame at that plan's rate: the first 8 KB go at once, the rest at R.
        let now = t0 + Duration::from_secs(5);
        let big = p.plan_with(1.25, now, 120_000, 4_000, now).unwrap();
        let mut last = Duration::ZERO;
        let mut sent = 0;
        while sent < 120_000 {
            let n = big.chunk.min(120_000 - sent);
            last = p.schedule(n, now);
            sent += n;
        }
        let want = (120_000 - BUCKET_BYTES) as f64 / big.rate;
        assert!((last.as_secs_f64() - want).abs() < 1e-3, "{last:?} {want}");
        assert!(last <= big.expected);
        // No reference at all: unpaced, written in one piece.
        let mut r = VideoPace::new();
        assert!(r.plan_with(1.25, t0, 50_000, 0, t0).is_none());
        assert_eq!(r.schedule(50_000, t0), Duration::ZERO);
    }
}
