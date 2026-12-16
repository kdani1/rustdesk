//! Smooth playout (`viewer-playout`, Windows viewer): received frames are held before the decode
//! and released on an even cadence, with a depth from the measured arrival jitter. The lateness
//! statistics run on every frame (also in "low" mode) for the `LATENCY client playout` line.
//! docs/LATENCY-METRICS.md "Viewer: smooth playout".

use super::{latency, MediaData, PresentPacing, VideoCounters};
use crate::udp_video::pacing::Waiter;
use base::{config::keys, message_proto::VideoFrame};
use crossbeam_queue::ArrayQueue;
use hbb_common::log;
use std::{
    collections::VecDeque,
    sync::{
        mpsc::{Receiver, RecvTimeoutError, TryRecvError},
        RwLock,
    },
    time::{Duration, Instant},
};

/// Platforms on which smooth playout can run; elsewhere nothing is recorded.
pub const SUPPORTED: bool = cfg!(windows);

/// The video thread's blocking receive. `tick` runs before every wait and bounds it: `None`
/// blocks until a message comes (plain `recv`, as without the DComp video overlay); `Some(d)`
/// waits at most `d` and asks again, so the overlay's requests are served while no frame comes
/// (static screen, stalled stream).
pub fn recv_ticked(
    rx: &Receiver<MediaData>,
    tick: &mut dyn FnMut() -> Option<Duration>,
) -> Result<MediaData, ()> {
    loop {
        let Some(wait) = tick() else {
            return rx.recv().map_err(|_| ());
        };
        match rx.recv_timeout(wait) {
            Ok(m) => return Ok(m),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return Err(()),
        }
    }
}

/// io_loop's decision, stored in `PresentPacing::playout` as an index: (mode, reason, smooth).
/// b30: the stored code may also carry [`CODE_TUNE_J`]; [`decision_index`] strips it.
pub const DECISIONS: [(&str, &str, bool); 7] = [
    ("low", "option", false),
    ("smooth", "option", true),
    ("auto:smooth", "game+internet", true),
    ("auto:low", "no-game", false),
    ("auto:low", "lan", false),
    ("low", "unsupported", false),
    // b30 `p`: every internet session at `P_ENTER_FPS` or more.
    ("auto:smooth", "internet+fps", true),
];
pub const DECISION_UNSUPPORTED: u8 = 5;
/// b30 `p`: auto, internet, `rx_fps >= P_ENTER_FPS`, without a game.
pub const DECISION_INTERNET_FPS: u8 = 6;
/// b30 `j`: this bit of the stored code asks the video thread for the `j` tuning
/// (`PlayoutTune::with_flag_j`); the rest is the `DECISIONS` index.
pub const CODE_TUNE_J: u8 = 0x80;

/// b30 `p`: smooth playout turns on at this received frame rate ...
pub const P_ENTER_FPS: f32 = 40.0;
/// ... and off again only after the rate stayed under this one for `P_LEAVE_AFTER`.
pub const P_LEAVE_FPS: f32 = 30.0;
pub const P_LEAVE_AFTER: Duration = Duration::from_secs(3);

/// The `DECISIONS` index of a stored code (without the `j` bit).
#[inline]
pub fn decision_index(code: u8) -> usize {
    (code & !CODE_TUNE_J) as usize
}

/// `choice`: the per-peer `viewer-playout` value, or the local one when that is empty.
///
/// b30 `p` (`flag_p`, viewer flag `p`): on "auto", an internet session whose received frame rate
/// `rx_fps` is at least `P_ENTER_FPS` is smooth whether or not a game holds the pointer. The
/// hysteresis (leave under `P_LEAVE_FPS` for `P_LEAVE_AFTER`) is [`FpsGate`]'s: the caller passes
/// the rate the gate gives back. With `flag_p` off, or on a LAN session, the b27 table.
pub fn decide(
    supported: bool,
    choice: &str,
    game: bool,
    internet: bool,
    rx_fps: f32,
    flag_p: bool,
) -> u8 {
    if !supported {
        return DECISION_UNSUPPORTED;
    }
    match choice {
        "low" => 0,
        "smooth" => 1,
        _ if game && internet => 2,
        _ if flag_p && internet && rx_fps >= P_ENTER_FPS => DECISION_INTERNET_FPS,
        _ if !game => 3,
        _ => 4,
    }
}

/// b30 `p`: the hysteresis of the frame rate rule. Enters at `P_ENTER_FPS`; once in, it stays in
/// until the rate has been under `P_LEAVE_FPS` for `P_LEAVE_AFTER`, so a rate around 40 fps does
/// not flap the playout mode.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct FpsGate {
    on: bool,
    below_since: Option<Instant>,
}

impl FpsGate {
    /// A new measurement `rx_fps` at `now`; returns the rate `decide` is to see: at least
    /// `P_ENTER_FPS` while the gate is in, the measurement otherwise.
    pub fn update(&mut self, rx_fps: f32, now: Instant) -> f32 {
        if !self.on {
            if rx_fps >= P_ENTER_FPS {
                self.on = true;
                self.below_since = None;
            }
        } else if rx_fps < P_LEAVE_FPS {
            let since = *self.below_since.get_or_insert(now);
            if now.saturating_duration_since(since) >= P_LEAVE_AFTER {
                self.on = false;
                self.below_since = None;
            }
        } else {
            self.below_since = None;
        }
        self.fps(rx_fps)
    }

    /// The rate `decide` is to see for `rx_fps`, without a new measurement.
    pub fn fps(&self, rx_fps: f32) -> f32 {
        if self.on {
            rx_fps.max(P_ENTER_FPS)
        } else {
            rx_fps
        }
    }

    #[cfg(test)]
    pub fn is_on(&self) -> bool {
        self.on
    }
}

// The owner's call (2026-12-01): at most 50 ms of added delay by default, so clicks in a game
// still feel immediate; `viewer-playout-max-ms` raises it per viewer.
const DEFAULT_MAX_MS: i64 = 50;
const MAX_MAX_MS: i64 = 250;
const SLOT_US: i64 = 1_000_000;
const SLOTS: usize = 10;
const BIN_US: i64 = 2_000;
const BINS: usize = 256;
// D drops to 0 when each of the last CLEAN_SLOTS has a lateness p99 of at most CLEAN_P99_US.
// A target within that bound needs no depth either.
const CLEAN_SLOTS: usize = 5;
const CLEAN_P99_US: i64 = 4_000;
const CLEAN_MIN_SAMPLES: u32 = 30;
// D comes down one interval a slot, after this many slots with the target more than an
// interval below it.
const DOWN_AFTER_SLOTS: u32 = 3;
const REBASE_SLOTS: u32 = 3;
const UP_LATE_FRAMES: u32 = 1;
const DECODE_SAMPLES: usize = 64;
const DECODE_MARGIN_US: i64 = 3_000;
const DECODE_LEAD_MIN_US: i64 = 4_000;
const DECODE_LEAD_MAX_US: i64 = 25_000;
// The due grid follows the pts timeline by 1/GRID_SMOOTH of its error a frame.
const GRID_SMOOTH: i64 = 16;
// A FIFO longer than this is released at once (the due times are wrong, or the decoder stalls).
const MAX_HELD: usize = 64;
pub const ARRIVAL_RING: usize = 256;
// Longest single sleep while frames are held: Windows' default timer granularity makes a
// channel timeout overshoot by up to 15.6 ms, so the wait goes through the high-resolution
// waiter in short steps and the channel is polled between them.
const POLL: Duration = Duration::from_millis(4);
const REPORT: Duration = Duration::from_secs(5);
const MAX_STAT_SAMPLES: usize = 1024;

/// Harness seam (viewer option `viewer-playout-tune`, a `k=v;...` list; empty: every default):
/// smooth playout's tunables. `Default` is the constants above; the product never sets it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PlayoutTune {
    /// `default_max_ms`: [`DEFAULT_MAX_MS`] (`viewer-playout-max-ms` still wins when set).
    pub default_max_ms: i64,
    /// `down_after_slots`: [`DOWN_AFTER_SLOTS`].
    pub down_after_slots: u32,
    /// `up_late_frames`: [`UP_LATE_FRAMES`].
    pub up_late_frames: u32,
    /// `decode_margin_us`: [`DECODE_MARGIN_US`].
    pub decode_margin_us: i64,
    /// `stall_tolerant`: the live lane's stall rule (`udp_video::viewer::stall_tolerant`); off
    /// also when `udp-video-stall-tolerant` is N.
    pub stall_tolerant: bool,
    /// `late_grid`: b24's late grid; off also when `viewer-playout-late-grid` is N.
    pub late_grid: bool,
}

impl Default for PlayoutTune {
    fn default() -> Self {
        Self {
            default_max_ms: DEFAULT_MAX_MS,
            down_after_slots: DOWN_AFTER_SLOTS,
            up_late_frames: UP_LATE_FRAMES,
            decode_margin_us: DECODE_MARGIN_US,
            stall_tolerant: true,
            late_grid: true,
        }
    }
}

/// b30 `j`: the depth cap ...
pub const J_MAX_MS: i64 = 33;
/// ... and the late frames within one 1 s slot that raise the depth.
pub const J_UP_LATE_FRAMES: u32 = 3;

impl PlayoutTune {
    /// b30 `j` (viewer flag): cap 33 ms (`J_MAX_MS`, also below a larger
    /// `viewer-playout-max-ms`), and three late frames in a 1 s slot (`J_UP_LATE_FRAMES`) to
    /// raise the depth. Everything else as `self`.
    pub fn with_flag_j(mut self) -> Self {
        self.default_max_ms = self.default_max_ms.min(J_MAX_MS);
        self.up_late_frames = self.up_late_frames.max(J_UP_LATE_FRAMES);
        self
    }

    /// From the option text; unknown keys and bad values are ignored (logged once).
    pub fn from_text(text: &str) -> Self {
        use crate::udp_video::opt;
        let mut t = Self::default();
        opt::apply_kv(opt::OPTION_VIEWER_PLAYOUT_TUNE, text, &mut t, Self::set);
        t
    }

    /// `viewer-playout-tune` (through the harness override).
    pub fn from_option() -> Self {
        use crate::udp_video::opt;
        Self::from_text(&opt::get_local(opt::OPTION_VIEWER_PLAYOUT_TUNE))
    }

    /// Sets one tunable by its key.
    pub fn set(&mut self, key: &str, v: &str) -> Result<(), crate::udp_video::opt::KvError> {
        use crate::udp_video::opt::{kv_bool, kv_int, KvError};
        match key {
            "default_max_ms" => {
                self.default_max_ms = kv_int::<i64>(v)
                    .and_then(|n| if (0..=MAX_MAX_MS).contains(&n) { Ok(n) } else { Err(KvError::Bad) })?
            }
            "down_after_slots" => {
                self.down_after_slots =
                    kv_int::<u32>(v).and_then(|n| if n >= 1 { Ok(n) } else { Err(KvError::Bad) })?
            }
            "up_late_frames" => {
                self.up_late_frames =
                    kv_int::<u32>(v).and_then(|n| if n >= 1 { Ok(n) } else { Err(KvError::Bad) })?
            }
            "decode_margin_us" => {
                self.decode_margin_us =
                    kv_int::<i64>(v).and_then(|n| if n >= 0 { Ok(n) } else { Err(KvError::Bad) })?
            }
            "stall_tolerant" => self.stall_tolerant = kv_bool(v)?,
            "late_grid" => self.late_grid = kv_bool(v)?,
            _ => return Err(KvError::Unknown),
        }
        Ok(())
    }
}

struct Slot {
    start_us: i64,
    min_transit: i64,
    bins: [u16; BINS],
    n: u32,
    over_cap: u32,
    late: u32,
}

impl Slot {
    fn new(start_us: i64, min_transit: i64) -> Self {
        Self {
            start_us,
            min_transit,
            bins: [0; BINS],
            n: 0,
            over_cap: 0,
            late: 0,
        }
    }
}

/// Floor, lateness histogram and depth controller. All times in µs on one local base.
struct Depth {
    cap_us: i64,
    // Newest at the back, at most SLOTS, none older than SLOTS seconds.
    slots: VecDeque<Slot>,
    d_us: i64,
    interval_us: i64,
    down_slots: u32,
    rebase_slots: u32,
    last_pts: Option<i64>,
    // b24: frames with a pts this window (`over_d_pct`).
    arrivals: usize,
    late_arr: usize,
    stall: usize,
    rebase: usize,
    d_up: usize,
    // Bumped when the floor restarts (reset or rebase): the due grid starts over.
    epoch: u32,
    // Harness seam (`PlayoutTune`): DOWN_AFTER_SLOTS and UP_LATE_FRAMES.
    down_after_slots: u32,
    up_late_frames: u32,
}

impl Depth {
    fn new(cap_ms: i64) -> Self {
        Self {
            cap_us: cap_ms.clamp(0, MAX_MAX_MS) * 1000,
            slots: VecDeque::new(),
            d_us: 0,
            interval_us: 16_667,
            down_slots: 0,
            rebase_slots: 0,
            last_pts: None,
            arrivals: 0,
            late_arr: 0,
            stall: 0,
            rebase: 0,
            d_up: 0,
            epoch: 0,
            down_after_slots: DOWN_AFTER_SLOTS,
            up_late_frames: UP_LATE_FRAMES,
        }
    }

    fn reset_floor(&mut self) {
        self.slots.clear();
        self.down_slots = 0;
        self.rebase_slots = 0;
        self.epoch = self.epoch.wrapping_add(1);
    }

    /// `x` rounded up to whole frame intervals, at most the cap. A lateness within the clean
    /// bound needs no depth.
    fn quantize(&self, x: i64) -> i64 {
        if x <= CLEAN_P99_US {
            return 0;
        }
        let iv = self.interval_us.max(1);
        (((x + iv - 1) / iv) * iv).min(self.cap_us)
    }

    // D up to `want`, quantised, when that is more than half an interval above it: the interval
    // estimate moves by a few µs a frame, which must not count as a change of D.
    fn raise(&mut self, want: i64) -> bool {
        let q = self.quantize(want);
        if q <= self.d_us + self.interval_us / 2 {
            return false;
        }
        self.d_us = q;
        self.down_slots = 0;
        true
    }

    fn floor(&self) -> Option<i64> {
        self.slots.iter().map(|s| s.min_transit).min()
    }

    /// A frame with host `pts` (ms) arrived at `now_us`: its lateness L over the floor, in µs.
    fn on_arrival(&mut self, pts: i64, now_us: i64) -> i64 {
        if let Some(last) = self.last_pts {
            if pts < last {
                // The host restarted its capture loop: pts counts from zero again.
                self.reset_floor();
            } else {
                let step = (pts - last).saturating_mul(1000);
                if (1_000..=100_000).contains(&step) {
                    self.interval_us += (step - self.interval_us) / 8;
                }
            }
        }
        self.last_pts = Some(pts);
        self.arrivals += 1;
        let transit = now_us - pts.saturating_mul(1000);
        self.rotate(now_us, transit);
        let floor = self.floor().unwrap_or(transit).min(transit);
        let l = (transit - floor).max(0);
        let (cap, d, half) = (self.cap_us, self.d_us, self.interval_us / 2);
        let Some(slot) = self.slots.back_mut() else {
            return l;
        };
        slot.min_transit = slot.min_transit.min(transit);
        slot.n += 1;
        if l > cap {
            slot.over_cap += 1;
        }
        if l > 2 * cap {
            self.stall += 1;
            return l;
        }
        let bin = ((l / BIN_US) as usize).min(BINS - 1);
        slot.bins[bin] = slot.bins[bin].saturating_add(1);
        if l > d {
            self.late_arr += 1;
        }
        if l > d + half {
            slot.late += 1;
            if slot.late >= self.up_late_frames {
                slot.late = 0;
                // Fast up: the window's p95 hardly moves for a burst of a few late frames, so
                // the late frame itself lifts D and the burst plays out late instead of
                // freezing and then skipping to the newest frame.
                let target = self.target();
                let want = if l <= cap { target.max(l) } else { target };
                if self.raise(want) {
                    self.d_up += 1;
                }
            }
        }
        l
    }

    fn rotate(&mut self, now_us: i64, transit: i64) {
        let new = self
            .slots
            .back()
            .map_or(true, |s| now_us - s.start_us >= SLOT_US);
        if !new {
            return;
        }
        if !self.slots.is_empty() {
            self.end_slot();
        }
        self.slots.push_back(Slot::new(now_us, transit));
        while self.slots.len() > SLOTS
            || self
                .slots
                .front()
                .map_or(false, |s| now_us - s.start_us >= SLOTS as i64 * SLOT_US)
        {
            self.slots.pop_front();
        }
    }

    // The newest slot ended: the depth rules, or a rebase that keeps only its floor.
    fn end_slot(&mut self) {
        let Some(cur) = self.slots.back() else {
            return;
        };
        if cur.n > 0 && cur.over_cap * 2 > cur.n {
            self.rebase_slots += 1;
        } else {
            self.rebase_slots = 0;
        }
        if self.rebase_slots >= REBASE_SLOTS {
            let keep = Slot::new(cur.start_us, cur.min_transit);
            self.slots.clear();
            self.slots.push_back(keep);
            self.rebase_slots = 0;
            self.down_slots = 0;
            self.rebase += 1;
            self.epoch = self.epoch.wrapping_add(1);
            return;
        }
        let recent = self.slots.len().saturating_sub(CLEAN_SLOTS);
        let (n, _) = percentile(self.slots.range(recent..), 0.99);
        // Each slot on its own: a late burst of a few frames must not vanish in the p99 of
        // five seconds and drop D right after it was raised for that burst.
        let clean = self.slots.len() >= CLEAN_SLOTS
            && n >= CLEAN_MIN_SAMPLES
            && self
                .slots
                .range(recent..)
                .all(|s| s.over_cap == 0 && percentile(std::iter::once(s), 0.99).1 <= CLEAN_P99_US);
        if clean {
            self.d_us = 0;
            self.down_slots = 0;
            return;
        }
        let target = self.target();
        if self.raise(target) {
            return;
        }
        if target < self.d_us - self.interval_us {
            // Down toward the target, one interval a slot after DOWN_AFTER_SLOTS: a quick
            // fall and rise again feels like rubber-band aim.
            self.down_slots += 1;
            if self.down_slots >= self.down_after_slots {
                let iv = self.interval_us.max(1);
                let below = ((self.d_us + iv / 2) / iv - 1).max(0) * iv;
                self.d_us = below.max(self.quantize(target));
            }
        } else {
            self.down_slots = 0;
        }
    }

    /// p95 of the lateness over the window, at most the cap.
    fn target(&self) -> i64 {
        percentile(self.slots.iter(), 0.95).1.min(self.cap_us)
    }

    /// Age of the slot that holds the floor, in s.
    fn floor_age_s(&self, now_us: i64) -> f64 {
        self.slots
            .iter()
            .min_by_key(|s| s.min_transit)
            .map_or(0.0, |s| (now_us - s.start_us) as f64 / 1e6)
    }
}

// (samples, upper edge of the bin holding quantile `q`) over `slots`.
fn percentile<'a>(slots: impl Iterator<Item = &'a Slot>, q: f64) -> (u32, i64) {
    let mut hist = [0u32; BINS];
    for s in slots {
        for (h, b) in hist.iter_mut().zip(s.bins.iter()) {
            *h += *b as u32;
        }
    }
    let total: u32 = hist.iter().sum();
    if total == 0 {
        return (0, 0);
    }
    let want = ((total as f64) * q).ceil().max(1.0) as u32;
    let mut seen = 0;
    for (i, h) in hist.iter().enumerate() {
        seen += h;
        if seen >= want {
            return (total, (i as i64 + 1) * BIN_US);
        }
    }
    (total, BINS as i64 * BIN_US)
}

// p50 and p95 of `v`, in the unit of `v`.
fn p50_p95(v: &mut [u32]) -> (u32, u32) {
    if v.is_empty() {
        return (0, 0);
    }
    v.sort_unstable();
    let at = |q: f64| v[(((v.len() - 1) as f64) * q).round() as usize];
    (at(0.5), at(0.95))
}

struct Held<F> {
    frame: F,
    key: bool,
    arrived: Instant,
    ingested: Instant,
    due: Instant,
}

// The frame the last `pop_ready` released.
struct Current {
    due: Instant,
    show: bool,
    // Held on schedule (not flushed or drained).
    paced: bool,
    hold: Duration,
    arrived: Instant,
}

struct Stats {
    start: Instant,
    holds_ms: Vec<u32>,
    release_err_us: Vec<u32>,
    play_skip: usize,
    repeat: usize,
    dec_late: usize,
    depth_max: usize,
    flush: usize,
    // Held frames whose due time moved when D rose.
    shifted: usize,
    // Lowest and highest D seen in the window.
    d_range: Option<(i64, i64)>,
}

impl Stats {
    fn new(start: Instant) -> Self {
        Self {
            start,
            holds_ms: Vec::new(),
            release_err_us: Vec::new(),
            play_skip: 0,
            repeat: 0,
            dec_late: 0,
            depth_max: 0,
            flush: 0,
            shifted: 0,
            d_range: None,
        }
    }

    fn note_depth(&mut self, d: i64) {
        self.d_range = Some(match self.d_range {
            Some((lo, hi)) => (lo.min(d), hi.max(d)),
            None => (d, d),
        });
    }
}

fn push_sample(v: &mut Vec<u32>, x: u32) {
    if v.len() < MAX_STAT_SAMPLES {
        v.push(x);
    }
}

/// One display's playout state, owned by its video thread.
pub struct Playout<F> {
    base: Instant,
    depth: Depth,
    fifo: VecDeque<Held<F>>,
    smooth: bool,
    code: Option<u8>,
    // A message that came after the held frames: they are released at once, then it.
    pending_msg: Option<MediaData>,
    decode_us: VecDeque<i64>,
    lead_us: i64,
    current: Option<Current>,
    last_release: Option<Instant>,
    waiter: Waiter,
    stats: Stats,
    // Due time (µs) of the last frame on the grid, with the floor epoch and D it was set under.
    grid: Option<(i64, (u32, i64))>,
    // b24 `viewer-playout-late-grid`: a late frame takes the next grid slot at or after now, and
    // only an early frame or a floor restart restarts the grid.
    late_grid: bool,
    // Harness seam (`PlayoutTune`): DECODE_MARGIN_US.
    decode_margin_us: i64,
    // b30 `j`: the cap and tunables without it, and whether it is applied now.
    base_cap_ms: i64,
    base_tune: PlayoutTune,
    tune_j: bool,
}

impl<F> Playout<F> {
    /// Reads `viewer-playout-max-ms`, `viewer-playout-late-grid` and (harness)
    /// `viewer-playout-tune`.
    pub fn new() -> Self {
        use crate::udp_video::opt;
        let tune = PlayoutTune::from_option();
        let cap = opt::get_local(keys::OPTION_VIEWER_PLAYOUT_MAX_MS)
            .trim()
            .parse::<i64>()
            .unwrap_or(tune.default_max_ms);
        let mut p = Self::with_tune(cap, tune);
        p.late_grid =
            tune.late_grid && opt::get_local(keys::OPTION_VIEWER_PLAYOUT_LATE_GRID) != "N";
        p
    }

    /// Harness seam: a playout with depth cap `cap_ms` and the tunables of `tune` (its
    /// `late_grid` included; `stall_tolerant` is the lane's).
    pub(crate) fn with_tune(cap_ms: i64, tune: PlayoutTune) -> Self {
        let mut p = Self::with_cap(cap_ms);
        p.depth.down_after_slots = tune.down_after_slots;
        p.depth.up_late_frames = tune.up_late_frames;
        p.decode_margin_us = tune.decode_margin_us;
        p.late_grid = tune.late_grid;
        p.base_tune = tune;
        p
    }

    /// b30 `j`: applies or removes the `j` tuning (`PlayoutTune::with_flag_j`) on the running
    /// depth controller: the cap (D comes down to it at once) and the late frames that raise D.
    fn set_tune_j(&mut self, on: bool) {
        if self.tune_j == on {
            return;
        }
        self.tune_j = on;
        let (cap_ms, up_late) = if on {
            (
                self.base_cap_ms.min(J_MAX_MS),
                self.base_tune.with_flag_j().up_late_frames,
            )
        } else {
            (self.base_cap_ms, self.base_tune.up_late_frames)
        };
        self.depth.cap_us = cap_ms.clamp(0, MAX_MAX_MS) * 1000;
        self.depth.d_us = self.depth.d_us.min(self.depth.cap_us);
        self.depth.up_late_frames = up_late;
    }

    fn with_cap(cap_ms: i64) -> Self {
        let now = Instant::now();
        Self {
            // Arrivals io_loop stamped before this thread started stay after the base.
            base: now.checked_sub(Duration::from_secs(10)).unwrap_or(now),
            depth: Depth::new(cap_ms),
            fifo: VecDeque::new(),
            smooth: false,
            code: None,
            pending_msg: None,
            decode_us: VecDeque::new(),
            lead_us: 5_000,
            current: None,
            last_release: None,
            waiter: Waiter::new(),
            stats: Stats::new(now),
            grid: None,
            late_grid: true,
            decode_margin_us: DECODE_MARGIN_US,
            base_cap_ms: cap_ms,
            base_tune: PlayoutTune::default(),
            tune_j: false,
        }
    }

    fn us(&self, t: Instant) -> i64 {
        t.saturating_duration_since(self.base).as_micros() as i64
    }

    /// Applies io_loop's decision (a `DECISIONS` index, b30: maybe with `CODE_TUNE_J`).
    /// Returns whether smooth playout turned on or off.
    pub fn sync(&mut self, code: u8, display: usize) -> bool {
        if !SUPPORTED || self.code == Some(code) {
            return false;
        }
        let (mode, reason, smooth) = DECISIONS
            .get(decision_index(code))
            .copied()
            .unwrap_or(DECISIONS[DECISION_UNSUPPORTED as usize]);
        let tune_j = code & CODE_TUNE_J != 0;
        if tune_j != self.tune_j {
            self.set_tune_j(tune_j);
            log::info!(
                "LATENCY client playout display={display} tune={} cap={} up_late={}",
                if tune_j { "j" } else { "-" },
                self.depth.cap_us / 1000,
                self.depth.up_late_frames
            );
        }
        log::info!(
            "LATENCY client playout display={display} state={} mode={mode} reason={reason}",
            if smooth { "on" } else { "off" }
        );
        self.code = Some(code);
        if smooth == self.smooth {
            return false;
        }
        self.smooth = smooth;
        self.depth.reset_floor();
        true
    }

    /// Frames come through `next` (smooth on, or held frames or a message still to hand out).
    pub fn is_active(&self) -> bool {
        self.smooth || !self.fifo.is_empty() || self.pending_msg.is_some()
    }

    /// Floor reset: `MediaData::Reset` or a codec change.
    pub fn reset(&mut self) {
        self.depth.reset_floor();
    }

    pub(crate) fn admit(
        &mut self,
        frame: F,
        key: bool,
        pts: Option<i64>,
        arrived: Instant,
        now: Instant,
    ) {
        let due = match pts {
            Some(pts) => {
                let arrived_us = self.us(arrived);
                let before = self.depth.d_us;
                let l = self.depth.on_arrival(pts, arrived_us);
                let d = self.depth.d_us;
                self.stats.note_depth(d);
                if d > before {
                    // The held frames move with D, so they stay one interval apart from this
                    // one: one freeze now instead of a freeze and a skip later.
                    let delta = Duration::from_micros((d - before) as u64);
                    for h in self.fifo.iter_mut() {
                        h.due += delta;
                    }
                    self.stats.shifted += self.fifo.len();
                    // b24: the grid moves with them (it no longer restarts on a change of D).
                    if self.late_grid {
                        if let Some((g, _)) = self.grid.as_mut() {
                            *g += d - before;
                        }
                    }
                }
                let raw = arrived_us + (d - l).max(0);
                let due_us = if self.late_grid {
                    // b24: late (at or past D, beyond the clean bound): no due time of its own.
                    let late = l >= d && l > CLEAN_P99_US;
                    let now_us = self.us(now);
                    self.grid_due_late(raw, late, now_us)
                } else {
                    self.grid_due(raw)
                };
                self.base + Duration::from_micros(due_us.max(0) as u64)
            }
            None => {
                self.grid = None;
                arrived
            }
        };
        self.fifo.push_back(Held {
            frame,
            key,
            arrived,
            ingested: now,
            due,
        });
        self.stats.depth_max = self.stats.depth_max.max(self.fifo.len());
    }

    // `raw` is floor + pts + D, so it carries the host's whole-millisecond pts (16, 17, 17 ms
    // steps) and its capture jitter. The grid steps one interval a frame and follows `raw`
    // slowly; it starts over at `raw` after a floor restart, a change of D, or an error of more
    // than half an interval (a frame the host did not send is one interval).
    fn grid_due(&mut self, raw: i64) -> i64 {
        let iv = self.depth.interval_us;
        let key = (self.depth.epoch, self.depth.d_us);
        let g = match self.grid {
            Some((prev, k)) if k == key => {
                let g = prev + iv;
                if (raw - g).abs() > iv / 2 {
                    raw
                } else {
                    g + (raw - g) / GRID_SMOOTH
                }
            }
            _ => raw,
        };
        self.grid = Some((g, key));
        g
    }

    // b24 `late_grid`: as `grid_due`, but a late frame (`late`) is due at the first grid slot at
    // or after `now_us` (the last frame's slot again when that is still ahead: drain to the
    // newest picks one), and a frame more than half an interval after its slot (the host
    // skipped frames, or D rose) takes the slot nearest `raw`. The grid starts over only for a
    // frame more than half an interval early or a floor restart, never for a late one.
    fn grid_due_late(&mut self, raw: i64, late: bool, now_us: i64) -> i64 {
        let iv = self.depth.interval_us.max(1);
        let epoch = self.depth.epoch;
        let g = match self.grid {
            Some((prev, (e, _))) if e == epoch => {
                if late {
                    let k = (now_us - prev + iv - 1).div_euclid(iv).max(0);
                    prev + k * iv
                } else {
                    let g = prev + iv;
                    if raw < g - iv / 2 {
                        raw
                    } else if raw > g + iv / 2 {
                        prev + (raw - prev + iv / 2).div_euclid(iv) * iv
                    } else {
                        g + (raw - g) / GRID_SMOOTH
                    }
                }
            }
            _ => raw,
        };
        self.grid = Some((g, (epoch, self.depth.d_us)));
        g
    }

    fn immediate(&self) -> bool {
        !self.smooth || self.pending_msg.is_some()
    }

    // When the head is taken for its decode.
    fn pop_at(&self) -> Option<Instant> {
        let head = self.fifo.front()?;
        Some(
            head.due
                .checked_sub(Duration::from_micros(self.lead_us as u64))
                .unwrap_or(head.due),
        )
    }

    // The head, once it is time to decode it; whether it is shown is decided here: not when
    // the next held frame is already due too (drain to the newest).
    pub(crate) fn pop_ready(&mut self, now: Instant) -> Option<(F, bool)> {
        let immediate = self.immediate();
        let at = self.pop_at()?;
        if !immediate && self.fifo.len() <= MAX_HELD && now < at {
            return None;
        }
        let h = self.fifo.pop_front()?;
        // b24: a frame sharing its slot with the next one (late frames of a burst) is not shown,
        // also when it is taken a decode lead before that slot.
        let by = if self.late_grid { now.max(h.due) } else { now };
        let show = match self.fifo.front() {
            None => true,
            Some(next) => !immediate && next.due > by,
        };
        if !show {
            self.stats.play_skip += 1;
        }
        self.current = Some(Current {
            due: if immediate { now } else { h.due },
            show,
            paced: !immediate,
            hold: now.saturating_duration_since(h.ingested),
            arrived: h.arrived,
        });
        Some((h.frame, h.key))
    }

    fn drop_non_key(&mut self, mut dropped: impl FnMut()) {
        self.fifo.retain(|h| {
            if !h.key {
                dropped();
            }
            h.key
        });
    }

    /// Whether the frame `next` released is to be shown.
    pub fn want_output(&self) -> bool {
        self.current.as_ref().map_or(true, |c| c.show)
    }

    /// Harness (`lane-sim`): the due time of the frame the last `pop_ready` released, whether it
    /// was held on schedule (paced), and the least spacing after the previous release (half the
    /// frame interval): what `wait_release` waits for. Read-only; the product never calls it.
    #[cfg(feature = "lane-sim")]
    pub(crate) fn current_release(&self) -> Option<(Instant, bool, Duration)> {
        let c = self.current.as_ref()?;
        let half = Duration::from_micros((self.depth.interval_us / 2).max(0) as u64);
        Some((c.due, c.paced, half))
    }

    /// How long the frame `next` released was held before its decode.
    pub fn hold(&self) -> Duration {
        self.current.as_ref().map_or(Duration::ZERO, |c| c.hold)
    }

    /// Frames held whose due time has passed (a backlog, for the queue reports).
    pub fn overdue(&self, now: Instant) -> usize {
        self.fifo.iter().filter(|h| h.due <= now).count()
    }

    /// After the decode of a frame: feeds the decode lead (max of the last 64 + 3 ms).
    pub fn on_decoded(&mut self, took: Duration) {
        if !SUPPORTED {
            return;
        }
        if self.decode_us.len() >= DECODE_SAMPLES {
            self.decode_us.pop_front();
        }
        self.decode_us.push_back(took.as_micros() as i64);
        let max = self.decode_us.iter().copied().max().unwrap_or(0);
        self.lead_us =
            (max + self.decode_margin_us).clamp(DECODE_LEAD_MIN_US, DECODE_LEAD_MAX_US);
    }

    /// b24: after the decode of a frame `next` released to be shown, before its UI callback:
    /// false (and counted as `play_skip`) when the next held frame is already due too, so that
    /// one is shown in its place. Only for frames held on schedule.
    pub fn recheck(&mut self, now: Instant) -> bool {
        let next_due = self.fifo.front().map(|h| h.due);
        let Some(c) = self.current.as_mut() else {
            return true;
        };
        if !c.show || !c.paced {
            return c.show;
        }
        if next_due.is_some_and(|due| due <= now) {
            c.show = false;
            self.stats.play_skip += 1;
            return false;
        }
        true
    }

    /// Before the UI callback of a shown frame `next` released: waits for its due time, and
    /// (b24) at least half an interval after the previous release. Returns the time waited.
    pub fn wait_release(&mut self) -> Duration {
        let Some(c) = self.current.as_ref() else {
            return Duration::ZERO;
        };
        if !c.show {
            return Duration::ZERO;
        }
        let (mut due, paced, arrived) = (c.due, c.paced, c.arrived);
        if paced {
            if let Some(last) = self.last_release {
                let half = Duration::from_micros((self.depth.interval_us / 2).max(0) as u64);
                due = due.max(last + half);
            }
        }
        let start = Instant::now();
        if start < due {
            self.waiter.wait_until(due);
        }
        let end = Instant::now();
        if paced {
            if start >= due {
                self.stats.dec_late += 1;
            }
            push_sample(
                &mut self.stats.release_err_us,
                end.saturating_duration_since(due).as_micros() as u32,
            );
            if let Some(last) = self.last_release {
                let gap = end.saturating_duration_since(last).as_micros() as i64;
                if gap > self.depth.interval_us * 3 / 2 && gap < 1_000_000 {
                    self.stats.repeat += 1;
                }
            }
        }
        push_sample(
            &mut self.stats.holds_ms,
            end.saturating_duration_since(arrived).as_millis() as u32,
        );
        self.last_release = Some(end);
        end.saturating_duration_since(start)
    }

    /// Every 5 s, with `enable-latency-log`: the `LATENCY client playout` line. b30: `lane`
    /// gives the session's `prof= flags= caps=` fields for its end (called only when it prints).
    pub fn maybe_report(&mut self, display: usize, now: Instant, lane: impl FnOnce() -> String) {
        if !SUPPORTED || now.saturating_duration_since(self.stats.start) < REPORT {
            return;
        }
        let mut st = std::mem::replace(&mut self.stats, Stats::new(now));
        let (late_arr, stall, rebase, d_up, arrivals) = (
            std::mem::take(&mut self.depth.late_arr),
            std::mem::take(&mut self.depth.stall),
            std::mem::take(&mut self.depth.rebase),
            std::mem::take(&mut self.depth.d_up),
            std::mem::take(&mut self.depth.arrivals),
        );
        // b24: frames that arrived past D (late or stalled), percent of those with a pts.
        let over_d_pct = if arrivals > 0 {
            (late_arr + stall) as f64 * 100.0 / arrivals as f64
        } else {
            0.0
        };
        if !latency::is_log_enabled() {
            return;
        }
        let (mode, reason, _) = self
            .code
            .and_then(|c| DECISIONS.get(decision_index(c)).copied())
            .unwrap_or(DECISIONS[DECISION_UNSUPPORTED as usize]);
        let (hold50, hold95) = p50_p95(&mut st.holds_ms);
        let (err50, err95) = p50_p95(&mut st.release_err_us);
        let (d_min, d_max) = st.d_range.unwrap_or((self.depth.d_us, self.depth.d_us));
        log::info!(
            "LATENCY client playout display={display} mode={mode} reason={reason} D={:.1} d_min={:.1} d_max={:.1} d_up={d_up} shifted={} target={:.1} cap={} F_age_s={:.1} hold={hold50}/{hold95} late_arr={late_arr} play_skip={} repeat={} dec_lead={:.1} dec_late={} release_err={:.2}/{:.2} depth_max={} flush={} rebase={rebase} stall={stall} over_d_pct={over_d_pct:.1} late_grid={} vsync=off tune={} {}",
            self.depth.d_us as f64 / 1000.0,
            d_min as f64 / 1000.0,
            d_max as f64 / 1000.0,
            st.shifted,
            self.depth.target() as f64 / 1000.0,
            self.depth.cap_us / 1000,
            self.depth.floor_age_s(self.us(now)),
            st.play_skip,
            st.repeat,
            self.lead_us as f64 / 1000.0,
            st.dec_late,
            err50 as f64 / 1000.0,
            err95 as f64 / 1000.0,
            st.depth_max,
            st.flush,
            if self.late_grid { "on" } else { "off" },
            if self.tune_j { "j" } else { "-" },
            lane(),
        );
    }
}

impl Playout<VideoFrame> {
    /// The lateness statistics of a frame the normal path took (smooth off).
    pub fn observe(&mut self, pts: Option<i64>, pacing: &PresentPacing) {
        if !SUPPORTED {
            return;
        }
        let Some(pts) = pts else {
            return;
        };
        let arrived = pacing.take_arrival(pts).unwrap_or_else(Instant::now);
        let now_us = self.us(arrived);
        self.depth.on_arrival(pts, now_us);
        self.stats.note_depth(self.depth.d_us);
        self.current = None;
    }

    /// In place of `recv()` while `is_active`: the next frame to decode, boxed as
    /// `MediaData::VideoFrame` with `Some(key_frame)`, or another message with `None`. Held
    /// frames are released before a message that came after them. A wait for the channel goes
    /// through `recv_ticked` with `tick`; a wait for a held frame is short (`POLL`) already.
    pub fn next(
        &mut self,
        rx: &Receiver<MediaData>,
        queue: &RwLock<ArrayQueue<VideoFrame>>,
        discard: &RwLock<bool>,
        counters: &VideoCounters,
        pacing: &PresentPacing,
        tick: &mut dyn FnMut() -> Option<Duration>,
    ) -> (Result<MediaData, ()>, Option<bool>) {
        loop {
            if !self.fifo.is_empty() && *discard.read().unwrap() {
                self.drop_non_key(|| counters.on_discarded());
            }
            if self.smooth && self.pending_msg.is_none() {
                loop {
                    match rx.try_recv() {
                        Ok(m) => {
                            if let Some(m) = self.ingest(m, queue, discard, counters, pacing) {
                                self.on_message(m);
                                break;
                            }
                        }
                        Err(TryRecvError::Empty) => break,
                        Err(TryRecvError::Disconnected) => return (Err(()), None),
                    }
                }
            }
            let now = Instant::now();
            if let Some((vf, key)) = self.pop_ready(now) {
                return (Ok(MediaData::VideoFrame(Box::new(vf))), Some(key));
            }
            if self.fifo.is_empty() {
                if let Some(m) = self.pending_msg.take() {
                    return (Ok(m), None);
                }
                if !self.smooth {
                    return (recv_ticked(rx, tick), None);
                }
                match recv_ticked(rx, tick) {
                    Ok(m) => {
                        if let Some(m) = self.ingest(m, queue, discard, counters, pacing) {
                            return (Ok(m), None);
                        }
                    }
                    Err(_) => return (Err(()), None),
                }
                continue;
            }
            if let Some(at) = self.pop_at() {
                self.waiter.wait_until(at.min(now + POLL));
            }
        }
    }

    fn on_message(&mut self, m: MediaData) {
        if !self.fifo.is_empty() {
            self.stats.flush += 1;
        }
        self.pending_msg = Some(m);
    }

    // A message from io_loop: a frame goes into the FIFO (None), anything else is returned.
    fn ingest(
        &mut self,
        m: MediaData,
        queue: &RwLock<ArrayQueue<VideoFrame>>,
        discard: &RwLock<bool>,
        counters: &VideoCounters,
        pacing: &PresentPacing,
    ) -> Option<MediaData> {
        let (vf, key) = match m {
            MediaData::VideoFrame(vf) => {
                pacing.on_key_frame_taken();
                *discard.write().unwrap() = false;
                (*vf, true)
            }
            MediaData::VideoQueue => {
                let vf = queue.read().unwrap().pop()?;
                if *discard.read().unwrap() {
                    counters.on_discarded();
                    return None;
                }
                (vf, false)
            }
            other => return Some(other),
        };
        let now = Instant::now();
        let pts = latency::frame_pts(&vf);
        let arrived = pts.and_then(|pts| pacing.take_arrival(pts)).unwrap_or(now);
        self.admit(vf, key, pts, arrived, now);
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FRAME_MS: i64 = 16;

    /// The DComp video overlay's wake reaches smooth playout's blocking wait: with an empty
    /// FIFO and no message, `next` keeps calling `tick` (it does not block for good) and
    /// returns what comes; a `None` tick is the plain blocking receive.
    #[test]
    fn latency_video_overlay_playout_wake() {
        let queue = RwLock::new(ArrayQueue::new(4));
        let discard = RwLock::new(false);
        let counters = VideoCounters::default();
        let pacing = PresentPacing::new();
        for smooth in [true, false] {
            let mut p = Playout::<VideoFrame>::with_cap(100);
            p.smooth = smooth;
            let (tx, rx) = std::sync::mpsc::channel();
            let mut ticks = 0;
            let mut tick = || {
                ticks += 1;
                if ticks == 3 {
                    tx.send(MediaData::Reset).unwrap();
                }
                Some(Duration::from_millis(1))
            };
            let (m, held) = p.next(&rx, &queue, &discard, &counters, &pacing, &mut tick);
            assert!(matches!(m, Ok(MediaData::Reset)), "smooth {smooth}");
            assert_eq!(held, None);
            assert_eq!(ticks, 3, "smooth {smooth}");
        }
        // No wake: the plain receive, untouched by the hook.
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send(MediaData::Reset).unwrap();
        let mut calls = 0;
        assert!(recv_ticked(&rx, &mut || {
            calls += 1;
            None
        })
        .is_ok());
        assert_eq!(calls, 1);
        drop(tx);
        assert!(recv_ticked(&rx, &mut || Some(Duration::from_millis(1))).is_err());
    }

    fn at(t0: Instant, ms: i64) -> Instant {
        t0 + Duration::from_micros((ms * 1000) as u64)
    }

    // Frame `i` of a clumpy link: frames arrive three at a time, every 3 frame intervals.
    fn clumpy_arrival_ms(i: i64) -> i64 {
        (i / 3 + 1) * 3 * FRAME_MS
    }

    #[test]
    fn decide_truth_table() {
        // b27 rows: `p` off, any rate.
        for (fps, p) in [(0.0, false), (60.0, false), (0.0, true)] {
            assert_eq!(decide(false, "smooth", true, true, fps, p), DECISION_UNSUPPORTED);
            assert_eq!(decide(true, "low", true, true, fps, p), 0);
            assert_eq!(decide(true, "smooth", false, false, fps, p), 1);
            for auto in ["", "auto", "bogus"] {
                assert_eq!(decide(true, auto, true, true, fps, p), 2);
                assert_eq!(decide(true, auto, false, true, fps, p), 3);
                assert_eq!(decide(true, auto, true, false, fps, p), 4);
                assert_eq!(decide(true, auto, false, false, fps, p), 3);
            }
        }
        // b30 `p`: auto + internet + 40 fps or more is smooth, game or not.
        for auto in ["", "auto", "bogus"] {
            assert_eq!(decide(true, auto, false, true, 40.0, true), DECISION_INTERNET_FPS);
            assert_eq!(decide(true, auto, false, true, 144.0, true), DECISION_INTERNET_FPS);
            assert_eq!(decide(true, auto, true, true, 60.0, true), 2);
            assert_eq!(decide(true, auto, false, true, 39.9, true), 3);
            // LAN rows unchanged.
            assert_eq!(decide(true, auto, true, false, 60.0, true), 4);
            assert_eq!(decide(true, auto, false, false, 60.0, true), 3);
        }
        // The options still win, and an unsupported platform stays off.
        assert_eq!(decide(true, "low", false, true, 60.0, true), 0);
        assert_eq!(decide(true, "smooth", false, false, 0.0, true), 1);
        assert_eq!(decide(false, "", false, true, 60.0, true), DECISION_UNSUPPORTED);
        for code in 0..DECISIONS.len() {
            assert_eq!(
                DECISIONS[code].2,
                code == 1 || code == 2 || code == DECISION_INTERNET_FPS as usize
            );
        }
        assert_eq!(decision_index(DECISION_INTERNET_FPS | CODE_TUNE_J), 6);
    }

    /// b30 `p`: the 40/30 fps hysteresis with the 3 s hold, and no flapping at 38-42 fps.
    #[test]
    fn b30_client_playout_p_hysteresis() {
        let t0 = Instant::now();
        let s = |n: u64| t0 + Duration::from_secs(n);
        let code = |g: &mut FpsGate, fps: f32, now: Instant| {
            let f = g.update(fps, now);
            decide(true, "", false, true, f, true)
        };
        let mut g = FpsGate::default();
        // Under 40: stays low.
        assert_eq!(code(&mut g, 39.0, s(0)), 3);
        assert_eq!(code(&mut g, 35.0, s(1)), 3);
        // 40 enters.
        assert_eq!(code(&mut g, 40.0, s(2)), DECISION_INTERNET_FPS);
        // 30 to 40 keeps it on as long as it lasts.
        for n in 3..20 {
            assert_eq!(code(&mut g, 31.0, s(n)), DECISION_INTERNET_FPS, "{n}");
        }
        // Under 30: on for 3 s, then off.
        assert_eq!(code(&mut g, 29.0, s(20)), DECISION_INTERNET_FPS);
        assert_eq!(code(&mut g, 10.0, s(21)), DECISION_INTERNET_FPS);
        assert_eq!(code(&mut g, 0.0, s(22)), DECISION_INTERNET_FPS);
        assert_eq!(code(&mut g, 0.0, s(23)), 3);
        assert!(!g.is_on());
        // A dip under 30 that ends before 3 s does not leave.
        assert_eq!(code(&mut g, 60.0, s(24)), DECISION_INTERNET_FPS);
        assert_eq!(code(&mut g, 20.0, s(25)), DECISION_INTERNET_FPS);
        assert_eq!(code(&mut g, 20.0, s(27)), DECISION_INTERNET_FPS);
        assert_eq!(code(&mut g, 35.0, s(28)), DECISION_INTERNET_FPS);
        assert_eq!(code(&mut g, 20.0, s(29)), DECISION_INTERNET_FPS);
        assert_eq!(code(&mut g, 20.0, s(31)), DECISION_INTERNET_FPS);
        assert_eq!(code(&mut g, 20.0, s(32)), 3);
        // 38-42 fps for a minute, every second: at most one change (the entry).
        for start in [38.0f32, 42.0] {
            let mut g = FpsGate::default();
            let mut changes = 0;
            let mut last = code(&mut g, start, s(100));
            for n in 1..60u64 {
                let fps = 38.0 + ((n * 7) % 5) as f32;
                let c = code(&mut g, fps, s(100 + n));
                if c != last {
                    changes += 1;
                    last = c;
                }
            }
            assert!(changes <= 1, "start {start}: {changes} changes");
            assert_eq!(last, DECISION_INTERNET_FPS);
        }
        // `p` off or LAN: the gate does not matter.
        let mut g = FpsGate::default();
        let f = g.update(60.0, s(0));
        assert_eq!(decide(true, "", false, true, f, false), 3);
        assert_eq!(decide(true, "", false, false, f, true), 3);
    }

    /// b30 `j`: cap 33 ms (also under a larger option), three late frames in a slot to raise
    /// D, switched on and off by the stored code without a new playout; off is the b27 tuning.
    #[test]
    fn b30_client_playout_j_tuning() {
        let t = PlayoutTune::default().with_flag_j();
        assert_eq!((t.default_max_ms, t.up_late_frames), (J_MAX_MS, J_UP_LATE_FRAMES));
        assert_eq!(
            PlayoutTune {
                default_max_ms: 20,
                up_late_frames: 5,
                ..Default::default()
            }
            .with_flag_j(),
            PlayoutTune {
                default_max_ms: 20,
                up_late_frames: 5,
                ..Default::default()
            }
        );
        let mut p = Playout::<i64>::with_tune(50, PlayoutTune::default());
        p.depth.d_us = 50_000;
        if SUPPORTED {
            assert!(!p.sync(3 | CODE_TUNE_J, 0));
            assert_eq!(p.depth.cap_us, 33_000);
            assert_eq!(p.depth.d_us, 33_000);
            assert_eq!(p.depth.up_late_frames, J_UP_LATE_FRAMES);
            assert!(!p.sync(3, 0));
            assert_eq!(p.depth.cap_us, 50_000);
            assert_eq!(p.depth.up_late_frames, UP_LATE_FRAMES);
        }
        // Three late frames in one slot raise D under `j`; one does not.
        let mut d = Depth::new(33);
        d.up_late_frames = J_UP_LATE_FRAMES;
        let (mut pts, mut t) = warm_up(&mut d, 0);
        for k in 0..2 {
            d.on_arrival(pts, t + 20_000);
            assert_eq!(d.d_us, 0, "late frame {k}");
            pts += FRAME_MS;
            t += FRAME_MS * 1000;
        }
        d.on_arrival(pts, t + 20_000);
        assert!(d.d_us > 0 && d.d_us <= 33_000, "D={}", d.d_us);
        assert_eq!(d.d_up, 1);
    }

    #[test]
    fn clumpy_arrivals_get_even_due_times() {
        let mut p = Playout::<i64>::with_cap(100);
        p.smooth = true;
        let t0 = p.base;
        let mut dues = Vec::new();
        for i in 0..(5 * 60) {
            let arrived = at(t0, 1000 + clumpy_arrival_ms(i));
            p.admit(i, false, Some(i * FRAME_MS), arrived, arrived);
            let h = p.fifo.pop_back().unwrap();
            if i >= 4 * 60 {
                dues.push(h.due);
            }
        }
        assert!(p.depth.d_us >= 2 * FRAME_MS * 1000, "D={}", p.depth.d_us);
        for w in dues.windows(2) {
            let step = w[1].saturating_duration_since(w[0]).as_micros() as i64;
            assert!((step - FRAME_MS * 1000).abs() <= 1, "step {step}");
        }
    }

    #[test]
    fn depth_rises_within_a_slot_and_falls_one_interval_per_second() {
        let mut d = Depth::new(100);
        // Every other frame 40 ms late: D follows at the first late frame.
        let mut t = 1_000_000;
        let mut pts = 0;
        let mut risen_at = None;
        for i in 0..60 {
            let late = if i % 2 == 1 { 40_000 } else { 0 };
            d.on_arrival(pts, t + late);
            if risen_at.is_none() && d.d_us >= 40_000 {
                risen_at = Some(i);
            }
            pts += FRAME_MS;
            t += FRAME_MS * 1000;
        }
        assert_eq!(risen_at, Some(1));
        // Then 10 ms of jitter: the target is 12 ms once the late second left the window, one
        // interval of D.
        let mut per_second = Vec::new();
        for i in 0..(25 * 60) {
            let late = if i % 2 == 1 { 10_000 } else { 0 };
            d.on_arrival(pts, t + late);
            pts += FRAME_MS;
            t += FRAME_MS * 1000;
            if i % 60 == 59 {
                per_second.push(d.d_us);
            }
        }
        // The first D was set while the interval estimate still came down from 16.7 ms.
        for w in per_second.windows(2) {
            assert!(w[1] <= w[0], "{per_second:?}");
            assert!(w[0] - w[1] <= d.interval_us * 9 / 8, "{per_second:?}");
        }
        let last = *per_second.last().unwrap();
        assert_eq!(last, d.interval_us, "{per_second:?}");
    }

    // 2 s of frames every 16 ms, every other one `late` µs late. Returns (pts, t) to go on from.
    fn warm_up(d: &mut Depth, late: i64) -> (i64, i64) {
        let (mut pts, mut t) = (0, 1_000_000);
        for i in 0..125 {
            d.on_arrival(pts, t + if i % 2 == 1 { late } else { 0 });
            pts += FRAME_MS;
            t += FRAME_MS * 1000;
        }
        (pts, t)
    }

    #[test]
    fn one_late_frame_raises_depth_to_whole_intervals_capped() {
        let mut d = Depth::new(100);
        let (pts, t) = warm_up(&mut d, 0);
        let iv = d.interval_us;
        d.on_arrival(pts, t + 30_000);
        assert_eq!(d.d_us, 2 * iv);
        assert_eq!(d.d_up, 1);
        d.on_arrival(pts + FRAME_MS, t + FRAME_MS * 1000 + 99_000);
        assert_eq!(d.d_us, 100_000);
        assert_eq!(d.d_up, 2);
    }

    #[test]
    fn depth_is_a_multiple_of_the_interval() {
        let mut d = Depth::new(250);
        let (mut pts, mut t) = warm_up(&mut d, 0);
        let iv = d.interval_us;
        let mut seed = 7u64;
        for _ in 0..(20 * 60) {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            // Mostly on time, sometimes up to 120 ms late.
            let late = if seed >> 60 == 0 {
                ((seed >> 20) % 120_000) as i64
            } else {
                0
            };
            d.on_arrival(pts, t + late);
            assert_eq!(d.interval_us, iv);
            assert_eq!(d.d_us % iv, 0, "D={}", d.d_us);
            pts += FRAME_MS;
            t += FRAME_MS * 1000;
        }
        assert!(d.d_up > 0);
    }

    #[test]
    fn depth_holds_for_two_slots_then_falls_one_interval_per_slot() {
        let mut d = Depth::new(100);
        // 6 ms of jitter: p99 over the clean bound, target one interval.
        let (mut pts, mut t) = warm_up(&mut d, 6_000);
        let iv = d.interval_us;
        assert_eq!(d.d_us, iv);
        d.d_us = 4 * iv;
        let mut at_slot_end = Vec::new();
        for i in 0..(8 * 63) {
            d.on_arrival(pts, t + if i % 2 == 1 { 6_000 } else { 0 });
            // The first frame of a new slot: the previous one just ended.
            if d.slots.back().map(|s| s.n) == Some(1) {
                at_slot_end.push(d.d_us / iv);
            }
            pts += FRAME_MS;
            t += FRAME_MS * 1000;
        }
        assert_eq!(&at_slot_end[..6], &[4, 4, 3, 2, 1, 1], "{at_slot_end:?}");
    }

    #[test]
    fn clean_drop_needs_five_clean_slots() {
        let mut d = Depth::new(100);
        let t0 = 1_000_000;
        let mut t = t0;
        for i in 0..(8 * 63) {
            d.on_arrival(i * FRAME_MS, t + if i == 10 { 30_000 } else { 0 });
            if t < t0 + 5 * SLOT_US && i >= 10 {
                assert!(d.d_us > 0, "frame {i}");
            }
            if t >= t0 + 7 * SLOT_US {
                assert_eq!(d.d_us, 0, "frame {i}");
            }
            t += FRAME_MS * 1000;
        }
    }

    #[test]
    fn decode_lead_is_the_max_plus_margin_clamped() {
        if !SUPPORTED {
            return;
        }
        let mut p = Playout::<i64>::with_cap(100);
        for ms in [2, 3, 10, 4] {
            p.on_decoded(Duration::from_millis(ms));
        }
        assert_eq!(p.lead_us, 13_000);
        let mut p = Playout::<i64>::with_cap(100);
        p.on_decoded(Duration::from_micros(500));
        assert_eq!(p.lead_us, DECODE_LEAD_MIN_US);
        p.on_decoded(Duration::from_millis(40));
        assert_eq!(p.lead_us, DECODE_LEAD_MAX_US);
    }

    #[test]
    fn burst_shifts_held_frames_and_plays_without_a_skip() {
        let mut p = Playout::<i64>::with_cap(100);
        p.smooth = true;
        let t0 = p.base;
        let mut i = 0;
        for _ in 0..10 {
            let now = 1000 + i * FRAME_MS;
            p.admit(i, false, Some(i * FRAME_MS), at(t0, now), at(t0, now));
            while p.pop_ready(at(t0, now)).is_some() {}
            i += 1;
        }
        // The decoder is busy while frame 10 comes 20 ms late and frame 11 60 ms late, with
        // 12 and 13 right behind it: all four are admitted before the next pop.
        let first = i;
        for late in [20, 60, 44, 28] {
            let arrived = at(t0, 1000 + i * FRAME_MS + late);
            p.admit(i, false, Some(i * FRAME_MS), arrived, arrived);
            i += 1;
        }
        let burst_at = 1000 + (i - 1) * FRAME_MS + 28;
        assert!(p.stats.shifted >= 1);
        let mut popped = Vec::new();
        for now in burst_at..(burst_at + 200) {
            while let Some((frame, _)) = p.pop_ready(at(t0, now)) {
                let due = p.current.as_ref().unwrap().due;
                popped.push((frame, p.want_output(), due));
            }
        }
        assert_eq!(
            popped.iter().map(|x| (x.0, x.1)).collect::<Vec<_>>(),
            (first..i).map(|f| (f, true)).collect::<Vec<_>>()
        );
        let iv = p.depth.interval_us;
        for w in popped.windows(2) {
            let step = w[1].2.saturating_duration_since(w[0].2).as_micros() as i64;
            assert!((step - iv).abs() <= 1_000, "step {step}");
        }
    }

    #[test]
    fn due_grid_evens_whole_millisecond_pts_and_snaps_on_a_gap() {
        // b23 rule: the grid starts over at the gap frame's own due time, 40 ms on.
        assert!((due_grid_gap_step(false) - 40_000).abs() <= 1_000);
        // b24 late grid: it keeps its phase and takes the slot nearest it, two intervals on (the
        // interval estimate itself took a step of the 40 ms pts gap: about 19.6 ms now).
        let (step, iv) = due_grid_gap_step_iv(true);
        assert!((step - 2 * iv).abs() <= 2, "step {step} iv {iv}");
    }

    fn due_grid_gap_step(late_grid: bool) -> i64 {
        due_grid_gap_step_iv(late_grid).0
    }

    // The due grid over clumpy arrivals of 16/17 ms pts; returns the step to a frame after a
    // 40 ms gap of the host, and the interval estimate then.
    fn due_grid_gap_step_iv(late_grid: bool) -> (i64, i64) {
        let mut p = Playout::<i64>::with_cap(100);
        p.late_grid = late_grid;
        p.smooth = true;
        let t0 = p.base;
        let mut pts = 0;
        let mut dues = Vec::new();
        for i in 0..(5 * 60) {
            // 16, 17, 17 ms steps, arriving three at a time every 50 ms.
            let arrived = at(t0, 1000 + (i / 3 + 1) * 50);
            p.admit(i, false, Some(pts), arrived, arrived);
            let h = p.fifo.pop_back().unwrap();
            if i >= 4 * 60 {
                dues.push(h.due);
            }
            pts += if i % 3 == 0 { 16 } else { 17 };
        }
        for w in dues.windows(2) {
            let step = w[1].saturating_duration_since(w[0]).as_micros() as i64;
            assert!((step - 16_667).abs() <= 100, "step {step}");
        }
        // The host sent nothing for 40 ms.
        let last = *dues.last().unwrap();
        pts += 40 - 17;
        // On time: the floor is the transit of the third frame of each clump, 17 ms.
        let arrived = at(t0, 1000 + pts + 17);
        p.admit(5 * 60, false, Some(pts), arrived, arrived);
        let h = p.fifo.pop_back().unwrap();
        (
            h.due.saturating_duration_since(last).as_micros() as i64,
            p.depth.interval_us,
        )
    }

    #[test]
    fn stalls_do_not_move_depth() {
        let mut d = Depth::new(100);
        let mut t = 1_000_000;
        for i in 0..(5 * 60) {
            // Six frames a second 300 ms late (over twice the cap).
            let late = if i % 10 == 5 { 300_000 } else { 0 };
            d.on_arrival(i * FRAME_MS, t + late);
            t += FRAME_MS * 1000;
        }
        assert!(d.d_us <= 4_000, "D={}", d.d_us);
        assert!(d.stall > 0);
    }

    #[test]
    fn after_a_stall_only_the_newest_due_frame_is_shown() {
        let mut p = Playout::<i64>::with_cap(100);
        p.smooth = true;
        let t0 = p.base;
        let mut i = 0;
        let mut now = 0;
        for _ in 0..120 {
            now = 1000 + i * FRAME_MS;
            p.admit(i, false, Some(i * FRAME_MS), at(t0, now), at(t0, now));
            while p.pop_ready(at(t0, now + 50)).is_some() {}
            i += 1;
        }
        // Nothing for 200 ms, then five frames at once: later than the cap, so D stays and
        // the late frames are drained to the newest.
        let burst = now + 200;
        for _ in 0..5 {
            p.admit(i, false, Some(i * FRAME_MS), at(t0, burst), at(t0, burst));
            i += 1;
        }
        // b24: they share the next grid slot at or after the burst, where the newest wins.
        let mut shown = Vec::new();
        for now in burst..(burst + 3 * FRAME_MS) {
            while let Some((frame, _)) = p.pop_ready(at(t0, now)) {
                shown.push((frame, p.want_output()));
            }
        }
        let first = i - 5;
        assert_eq!(
            shown,
            (first..i).map(|f| (f, f == i - 1)).collect::<Vec<_>>()
        );
    }

    /// b24 V1: bursts of five late frames (after stalls under the cap) are each released at one
    /// grid slot at or after their arrival, never before; the newest of a burst is the one shown;
    /// a late frame does not move the grid, a frame early by more than half an interval does.
    #[test]
    fn latency_b24_late_frames_release_on_the_grid() {
        let mut p = Playout::<i64>::with_cap(100);
        p.smooth = true;
        let t0 = p.base;
        let mut i = 0;
        for _ in 0..120 {
            let now = 1000 + i * FRAME_MS;
            p.admit(i, false, Some(i * FRAME_MS), at(t0, now), at(t0, now));
            while p.pop_ready(at(t0, now + 50)).is_some() {}
            i += 1;
        }
        let iv = p.depth.interval_us;
        let (grid0, _) = p.grid.unwrap();
        let mut shown = Vec::new();
        let mut dues = Vec::new();
        // Three bursts of 5 frames, each frame over 200 ms late (a stall: D stays 0).
        for _ in 0..3 {
            let burst = 1000 + (i + 4) * FRAME_MS + 210;
            for _ in 0..5 {
                p.admit(i, false, Some(i * FRAME_MS), at(t0, burst), at(t0, burst));
                i += 1;
            }
            assert_eq!(p.depth.d_us, 0);
            let (g, _) = p.grid.unwrap();
            // On the old grid's phase, at or after the burst.
            assert_eq!((g - grid0).rem_euclid(iv), 0);
            assert!(g >= p.us(at(t0, burst)));
            assert!(g < p.us(at(t0, burst)) + iv);
            for t in burst..(burst + 2 * FRAME_MS) {
                while let Some((frame, _)) = p.pop_ready(at(t0, t)) {
                    if p.want_output() {
                        shown.push(frame);
                        dues.push(p.current.as_ref().unwrap().due);
                    }
                }
            }
        }
        assert_eq!(shown, vec![124, 129, 134]);
        for w in dues.windows(2) {
            assert!(w[1].saturating_duration_since(w[0]).as_micros() as i64 >= iv / 2);
        }
        let (g, _) = p.grid.unwrap();
        // A late frame whose slot is still ahead keeps the grid where it is.
        assert_eq!(p.grid_due_late(g - 3 * iv, true, g - 3 * iv), g);
        // A frame early by more than half an interval restarts it at its own due time.
        let early = g + iv - iv / 2 - 1_000;
        assert_eq!(p.grid_due_late(early, false, early), early);
        // One within half an interval of its slot follows the grid.
        let on = early + iv + 500;
        assert_eq!(
            p.grid_due_late(on, false, on),
            early + iv + 500 / GRID_SMOOTH
        );
    }

    /// b24 V2: a frame whose next held frame is due by the end of its decode is not shown, and
    /// a shown frame is not handed off sooner than half an interval after the previous one.
    #[test]
    fn latency_b24_recheck_after_decode() {
        if !SUPPORTED {
            return;
        }
        let mut p = Playout::<i64>::with_cap(100);
        p.smooth = true;
        let t0 = p.base;
        let now = at(t0, 1000);
        let then = at(t0, 1000 + FRAME_MS);
        p.admit(0, false, Some(0), now, now);
        p.admit(1, false, Some(FRAME_MS), then, then);
        let first_due = p.fifo[0].due;
        let next_due = p.fifo[1].due;
        assert!(p.pop_ready(first_due).is_some() && p.want_output());
        // The decode ended after the next frame's due time.
        assert!(!p.recheck(next_due));
        assert!(!p.want_output());
        assert_eq!(p.stats.play_skip, 1);
        assert!(p.pop_ready(next_due).is_some());
        assert!(p.recheck(next_due));
        // A release half an interval after the last one at the earliest.
        p.last_release = Some(Instant::now() + Duration::from_millis(20));
        let waited = p.wait_release();
        assert!(waited >= Duration::from_millis(20), "{waited:?}");
    }

    #[test]
    fn pts_regression_resets_the_floor() {
        let mut d = Depth::new(100);
        let mut t = 1_000_000;
        for i in 0..120 {
            d.on_arrival(5_000 + i * FRAME_MS, t);
            t += FRAME_MS * 1000;
        }
        // The host restarted capture: pts from 0 at the same wall time.
        assert_eq!(d.on_arrival(0, t), 0);
        assert_eq!(d.on_arrival(FRAME_MS, t + FRAME_MS * 1000), 0);
    }
}

/// Harness seam: `PlayoutTune`.
#[cfg(test)]
mod tune_tests;
