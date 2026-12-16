//! Resolution ladder (b23, host option `stream-ladder`, docs/LATENCY-METRICS.md "Ladder"): the
//! stream size a capture loop would pick from its configured bitrate and the encoder's QP. Shadow
//! only: it logs the step it would take (`LADDER shadow`) and changes nothing. Live needs an
//! encoder that changes its size in place (the NV SDK driver's `set_size`), which does not exist
//! yet, so `Y` is refused and runs as shadow.
//!
//! - Rungs: the encoder's size (the cap), then heights 1080, 900, 720 and 540 below it, at the
//!   cap's aspect ratio, widths rounded to multiples of 8.
//! - Budget bits per pixel at a rung: `kbps_cfg * 1000 / (W * H * fps)`, from what the stream
//!   allows now (after fast cuts), not what the encoder sends (k on easy content is low).
//! - Down one rung: bpp < 0.040 for 3 s, or QP p50 > 36 for 3 s with bpp < 0.06. A cut of 40%
//!   or more steps at once (two rungs if one is not enough).
//! - Up one rung: bpp at the upper rung >= 0.055, QP p50 < 28 for 8 s, no cut for 10 s, loss
//!   below 2%.
//! - 5 s between steps, 15 s between up-steps; an up-step followed by a cut within 10 s is undone
//!   and the next up waits 30, 60, then 120 s. Never during OVERUSE or SEVERE.

use hbb_common::log;
use std::{
    sync::atomic::{AtomicU32, AtomicU64, Ordering},
    time::Instant,
};

pub const HEIGHTS: [u32; 4] = [1080, 900, 720, 540];
pub const BPP_DOWN: f64 = 0.040;
pub const BPP_DOWN_QP: f64 = 0.06;
pub const QP_DOWN: u32 = 36;
pub const BPP_UP: f64 = 0.055;
pub const QP_UP: u32 = 28;
pub const DOWN_HOLD_MS: u64 = 3_000;
pub const UP_HOLD_MS: u64 = 8_000;
pub const UP_NO_CUT_MS: u64 = 10_000;
pub const UP_LOSS_MAX: f64 = 0.02;
pub const STEP_GAP_MS: u64 = 5_000;
pub const AFTER_UP_MS: u64 = 15_000;
pub const UNDO_WINDOW_MS: u64 = 10_000;
pub const BACKOFF_MS: [u64; 3] = [30_000, 60_000, 120_000];
pub const BIG_CUT: f64 = 0.40;
/// A congestion state or a loss reading older than this no longer applies.
const SIGNAL_MAX_AGE_MS: u64 = 1_500;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Off,
    Shadow,
    /// Asked for, refused until the encoder can change its size in place; runs as shadow.
    Live,
}

/// Host option `stream-ladder`: "N" off, "Y" live (refused), anything else shadow.
pub fn mode() -> Mode {
    match hbb_common::config::Config::get_option(base::config::keys::OPTION_STREAM_LADDER).as_str()
    {
        "N" => Mode::Off,
        "Y" => Mode::Live,
        _ => Mode::Shadow,
    }
}

/// The rungs for an encoder of `w` x `h`, largest first.
pub fn rungs(w: u32, h: u32) -> Vec<(u32, u32)> {
    let mut v = vec![(w, h)];
    if h == 0 {
        return v;
    }
    for rh in HEIGHTS {
        if rh < h {
            let rw = ((w as u64 * rh as u64 / h as u64 + 4) / 8 * 8) as u32;
            v.push((rw, rh));
        }
    }
    v
}

/// Budget bits per pixel of `kbps` at a rung and frame rate.
pub fn bpp(kbps: u32, (w, h): (u32, u32), fps: u32) -> f64 {
    let px = w as f64 * h as f64 * fps.max(1) as f64;
    if px <= 0.0 {
        return 0.0;
    }
    kbps as f64 * 1000.0 / px
}

/// One second's inputs.
#[derive(Clone, Copy, Debug, Default)]
pub struct Input {
    /// What the stream allows now, kbps.
    pub kbps_cfg: u32,
    pub fps: u32,
    /// The encoder's QP median over the last second (None: not reported).
    pub qp_p50: Option<u32>,
    /// A viewer's fast estimator is in OVERUSE or SEVERE.
    pub congested: bool,
    /// Datagram loss rate a viewer reported, 0..1.
    pub loss: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    Hold(&'static str),
    /// Down this many rungs.
    Down(usize),
    Up,
    /// An up-step undone by a cut within 10 s (one rung down, back-off).
    Undo,
}

/// The ladder's memory between seconds (times in ms on the caller's clock).
#[derive(Clone, Debug, Default)]
pub struct Timers {
    down_since: Option<u64>,
    up_since: Option<u64>,
    last_step: Option<u64>,
    last_up: Option<u64>,
    last_cut: Option<u64>,
    prev_kbps: Option<u32>,
    backoff: usize,
    up_after: u64,
}

impl Timers {
    fn commit(&mut self, now: u64) {
        self.last_step = Some(now);
        self.down_since = None;
        self.up_since = None;
    }
}

/// The step at `rung` (index into `rungs`) for this second's inputs at `now` ms.
pub fn step(rung: usize, rungs: &[(u32, u32)], inp: &Input, now: u64, t: &mut Timers) -> Step {
    let last = rungs.len().saturating_sub(1);
    let rung = rung.min(last);
    let cut = t
        .prev_kbps
        .filter(|p| inp.kbps_cfg < *p && *p > 0)
        .map(|p| 1.0 - inp.kbps_cfg as f64 / p as f64);
    t.prev_kbps = Some(inp.kbps_cfg);
    if cut.is_some() {
        t.last_cut = Some(now);
    }
    let fps = inp.fps.max(1);
    let at = |r: usize| bpp(inp.kbps_cfg, rungs[r], fps);
    if let Some(up) = t.last_up {
        if now.saturating_sub(up) < UNDO_WINDOW_MS {
            if cut.is_some() && rung < last {
                t.up_after = now + BACKOFF_MS[t.backoff.min(BACKOFF_MS.len() - 1)];
                t.backoff = (t.backoff + 1).min(BACKOFF_MS.len() - 1);
                t.last_up = None;
                t.commit(now);
                return Step::Undo;
            }
        } else if t.backoff > 0 && t.up_after <= up {
            // The last up-step held: the back-off starts over.
            t.backoff = 0;
        }
    }
    if inp.congested {
        t.up_since = None;
        return Step::Hold("congested");
    }
    if cut.is_some_and(|f| f >= BIG_CUT) && rung < last {
        let mut n = 1;
        while n < 2 && rung + n < last && at(rung + n) < BPP_DOWN {
            n += 1;
        }
        t.commit(now);
        return Step::Down(n);
    }
    let spaced = t
        .last_step
        .map_or(true, |s| now.saturating_sub(s) >= STEP_GAP_MS);
    let b = at(rung);
    let down = b < BPP_DOWN || (inp.qp_p50.is_some_and(|q| q > QP_DOWN) && b < BPP_DOWN_QP);
    if down && rung < last {
        t.up_since = None;
        let since = *t.down_since.get_or_insert(now);
        if now.saturating_sub(since) >= DOWN_HOLD_MS && spaced {
            t.commit(now);
            return Step::Down(1);
        }
        return Step::Hold("down_wait");
    }
    t.down_since = None;
    if rung > 0 {
        let up = at(rung - 1) >= BPP_UP
            && inp.qp_p50.is_some_and(|q| q < QP_UP)
            && t
                .last_cut
                .map_or(true, |c| now.saturating_sub(c) >= UP_NO_CUT_MS)
            && inp.loss < UP_LOSS_MAX;
        if up {
            let since = *t.up_since.get_or_insert(now);
            if now < t.up_after {
                return Step::Hold("backoff");
            }
            let after_up = t
                .last_up
                .map_or(true, |u| now.saturating_sub(u) >= AFTER_UP_MS);
            if now.saturating_sub(since) >= UP_HOLD_MS && spaced && after_up {
                t.commit(now);
                t.last_up = Some(now);
                return Step::Up;
            }
            return Step::Hold("up_wait");
        }
        t.up_since = None;
    }
    Step::Hold("ok")
}

// Signals of the connections' fast estimators, read by every capture loop's ladder: when one
// was last in OVERUSE or SEVERE, and the last datagram loss a viewer reported (ms since START).
static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
static CONGESTED_AT: AtomicU64 = AtomicU64::new(0);
static LOSS_AT: AtomicU64 = AtomicU64::new(0);
static LOSS_PERMILLE: AtomicU32 = AtomicU32::new(0);

fn now_ms() -> u64 {
    // +1: 0 means "never" in the statics.
    START.get_or_init(Instant::now).elapsed().as_millis() as u64 + 1
}

/// A fast estimator evaluated in OVERUSE or SEVERE.
pub fn note_congested() {
    CONGESTED_AT.store(now_ms(), Ordering::Relaxed);
}

/// A viewer's per-frame feedback reported this datagram loss rate.
pub fn note_loss(loss: f64) {
    LOSS_PERMILLE.store((loss.clamp(0.0, 1.0) * 1000.0) as u32, Ordering::Relaxed);
    LOSS_AT.store(now_ms(), Ordering::Relaxed);
}

/// Shadow ladder of one capture loop.
pub struct Ladder {
    rungs: Vec<(u32, u32)>,
    rung: usize,
    timers: Timers,
    last_tick: Instant,
    hold_logged: Instant,
}

impl Ladder {
    /// None when `stream-ladder` is N. Logs once when live was asked for.
    pub fn new(display: usize, w: u32, h: u32) -> Option<Self> {
        let mode = mode();
        if mode == Mode::Off {
            return None;
        }
        if mode == Mode::Live {
            log::info!(
                "LADDER display={display} live refused: the encoder cannot change its size in place (no NV SDK driver set_size); shadow"
            );
        }
        let now = Instant::now();
        Some(Self {
            rungs: rungs(w, h),
            rung: 0,
            timers: Timers::default(),
            last_tick: now,
            hold_logged: now,
        })
    }

    /// A second passed since the last `tick`.
    pub fn due(&self) -> bool {
        self.last_tick.elapsed().as_millis() >= 1000
    }

    /// Once per second (`due`): this second's configured kbps, frame rate and QP median.
    pub fn tick(
        &mut self,
        display: usize,
        kbps_cfg: u32,
        fps: u32,
        qp_p50: Option<u32>,
        log_holds: bool,
    ) {
        let now = Instant::now();
        self.last_tick = now;
        let ms = now_ms();
        let fresh = |at: u64| at > 0 && ms.saturating_sub(at) <= SIGNAL_MAX_AGE_MS;
        let loss = if fresh(LOSS_AT.load(Ordering::Relaxed)) {
            LOSS_PERMILLE.load(Ordering::Relaxed) as f64 / 1000.0
        } else {
            0.0
        };
        let input = Input {
            kbps_cfg,
            fps,
            qp_p50,
            congested: fresh(CONGESTED_AT.load(Ordering::Relaxed)),
            loss,
        };
        let from = self.rungs[self.rung];
        let s = step(self.rung, &self.rungs, &input, ms, &mut self.timers);
        let (lad, to) = match s {
            Step::Down(n) => {
                self.rung = (self.rung + n).min(self.rungs.len() - 1);
                ("down", self.rung)
            }
            Step::Undo => {
                self.rung = (self.rung + 1).min(self.rungs.len() - 1);
                ("undo", self.rung)
            }
            Step::Up => {
                self.rung = self.rung.saturating_sub(1);
                ("up", self.rung)
            }
            Step::Hold(why) => {
                // Holds only with enable-latency-log, every 10 s.
                if log_holds && now.saturating_duration_since(self.hold_logged).as_secs() >= 10 {
                    self.hold_logged = now;
                    log::info!(
                        "LADDER shadow display={display} rung={}x{} bpp={:.3} qp={} kbps_cfg={kbps_cfg} fps={fps} loss={:.3} lad=hold({why})",
                        from.0,
                        from.1,
                        bpp(kbps_cfg, from, fps),
                        qp_p50.map_or_else(|| "-".to_owned(), |q| q.to_string()),
                        loss
                    );
                }
                return;
            }
        };
        let to = self.rungs[to];
        log::info!(
            "LADDER shadow display={display} rung={}x{} -> {}x{} bpp={:.3} qp={} kbps_cfg={kbps_cfg} fps={fps} loss={:.3} lad={lad} (would step)",
            from.0,
            from.1,
            to.0,
            to.1,
            bpp(kbps_cfg, from, fps),
            qp_p50.map_or_else(|| "-".to_owned(), |q| q.to_string()),
            loss
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const R1080: (u32, u32) = (1920, 1080);

    fn run(
        rung: usize,
        rungs: &[(u32, u32)],
        inputs: impl Fn(u64) -> Input,
        secs: u64,
        t: &mut Timers,
    ) -> Vec<(u64, Step)> {
        (1..=secs)
            .map(|s| (s, step(rung, rungs, &inputs(s * 1000), s * 1000, t)))
            .filter(|(_, st)| !matches!(st, Step::Hold(_)))
            .collect()
    }

    #[test]
    fn rungs_keep_the_aspect_ratio() {
        assert_eq!(
            rungs(2560, 1440),
            vec![(2560, 1440), (1920, 1080), (1600, 900), (1280, 720), (960, 540)]
        );
        assert_eq!(rungs(1920, 1080), vec![R1080, (1600, 900), (1280, 720), (960, 540)]);
        // 1366x768 -> 960 x 540 rounds 960.2 to a multiple of 8.
        assert_eq!(rungs(1366, 768).last(), Some(&(960, 540)));
    }

    /// The 0.040 down point at 60 fps: 4.98 Mbps at 1080p, 3.46 at 900p, 2.21 at 720p.
    #[test]
    fn threshold_table_at_60_fps() {
        let r = rungs(1920, 1080);
        for (i, below, above) in [(0, 4900, 5000), (1, 3400, 3500), (2, 2200, 2250)] {
            let inp = |k| Input {
                kbps_cfg: k,
                fps: 60,
                qp_p50: Some(30),
                ..Default::default()
            };
            let mut t = Timers::default();
            let steps = run(i, &r, |_| inp(below), 4, &mut t);
            assert_eq!(steps, vec![(4, Step::Down(1))], "rung {i} at {below} kbps");
            let mut t = Timers::default();
            assert!(run(i, &r, |_| inp(above), 10, &mut t).is_empty(), "rung {i} at {above}");
        }
    }

    /// Low k (an easy picture) with a high budget does not step down; a starved encoder (high
    /// QP) does below 0.06.
    #[test]
    fn a_high_budget_stays_and_high_qp_steps() {
        let r = rungs(1920, 1080);
        let mut t = Timers::default();
        let easy = |_| Input {
            kbps_cfg: 6600,
            fps: 60,
            qp_p50: Some(22),
            ..Default::default()
        };
        assert!(run(0, &r, easy, 20, &mut t).is_empty());
        let mut t = Timers::default();
        let starved = |_| Input {
            kbps_cfg: 6600,
            fps: 60,
            qp_p50: Some(40),
            ..Default::default()
        };
        assert_eq!(run(0, &r, starved, 4, &mut t), vec![(4, Step::Down(1))]);
    }

    /// Up needs 8 s of the up condition; a big cut steps at once; congestion holds.
    #[test]
    fn hysteresis_and_big_cut() {
        let r = rungs(1920, 1080);
        let mut t = Timers::default();
        // At 900p with 7000 kbps: 1080p bpp = 0.056 >= 0.055, QP low.
        let good = |_| Input {
            kbps_cfg: 7000,
            fps: 60,
            qp_p50: Some(25),
            ..Default::default()
        };
        assert_eq!(run(1, &r, good, 10, &mut t), vec![(9, Step::Up)]);
        // A 45% cut: down at once, two rungs when one leaves bpp under 0.040.
        let mut t = Timers::default();
        t.prev_kbps = Some(6000);
        let s = step(
            0,
            &r,
            &Input {
                kbps_cfg: 3300,
                fps: 60,
                qp_p50: Some(30),
                ..Default::default()
            },
            1000,
            &mut t,
        );
        assert_eq!(s, Step::Down(2));
        // Congestion holds everything.
        let mut t = Timers::default();
        let congested = |_| Input {
            kbps_cfg: 2000,
            fps: 60,
            congested: true,
            ..Default::default()
        };
        assert!(run(0, &r, congested, 10, &mut t).is_empty());
    }

    /// An up-step followed by a cut within 10 s is undone; the next up waits 30 s, then 60 s.
    #[test]
    fn back_off_after_an_undone_up() {
        let r = rungs(1920, 1080);
        let mut t = Timers::default();
        let good = Input {
            kbps_cfg: 7000,
            fps: 60,
            qp_p50: Some(25),
            ..Default::default()
        };
        let mut now = 0;
        let mut first_up = None;
        while first_up.is_none() {
            now += 1000;
            if step(1, &r, &good, now, &mut t) == Step::Up {
                first_up = Some(now);
            }
        }
        // 3 s later a 10% cut: undone.
        let cut = Input {
            kbps_cfg: 6300,
            ..good
        };
        assert_eq!(step(0, &r, &cut, now + 3000, &mut t), Step::Undo);
        let undone = now + 3000;
        // Back at 900p, conditions good again (no cut for 10 s): no up before 30 s.
        let mut up_at = None;
        let mut n = undone;
        while up_at.is_none() && n < undone + 200_000 {
            n += 1000;
            if step(1, &r, &good, n, &mut t) == Step::Up {
                up_at = Some(n);
            }
        }
        assert!(up_at.unwrap() - undone >= 30_000);
        // Undone again: the next wait is 60 s.
        let again = up_at.unwrap() + 2000;
        assert_eq!(step(0, &r, &Input { kbps_cfg: 5000, ..good }, again, &mut t), Step::Undo);
        let mut up2 = None;
        let mut n = again;
        while up2.is_none() && n < again + 300_000 {
            n += 1000;
            if step(1, &r, &good, n, &mut t) == Step::Up {
                up2 = Some(n);
            }
        }
        assert!(up2.unwrap() - again >= 60_000);
    }
}
