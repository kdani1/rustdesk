//! Fast delay-based congestion estimator: shadow mode (roadmap M15), live (roadmap M16).
//!
//! One estimator per authorized remote-control or camera connection, fed per video frame write
//! (the connection's video branch, or the split session's writer task), by the TCP meter of the
//! session socket when there is one (M11, `enable-tcp-meter`), and by the capture loop when it
//! waits too long for this connection to take a frame (`on_send_stall`). Every 50 ms (driven by
//! those events, plus the connection's 1 s timer) it decides what a fast controller would do to
//! the shared encoder's bitrate: cut, cut hard, cut after an RTO, raise, or hold. In shadow mode
//! the decision is only logged; nothing the host sends changes. Live (`enable-fast-abr=Y`), each
//! decision goes to `VideoQoS::on_fast`, which sets the stream's ratio from the lowest target
//! over the live connections (`Report`, `Applied`), and the estimator follows the ratio the
//! stream really has (`Context::stream_kbps`).
//!
//! Units: the estimator works in measured kbps only (bytes the session wrote or TCP delivered).
//! `k`, an EWMA of measured / configured bitrate over full-rate seconds that are not
//! content-limited, turns a measured target into the configured bitrate it would set
//! (`would_set_kbps`), so a 30-fps nvenc at 60 fps or a virtual framerate (M7) do not skew the
//! thresholds.
//!
//! A third input, with per-frame feedback (M23, `enable-video-feedback=Y`), is the viewer's
//! feedback batch (`on_feedback`, through `FastAbrSink`): its queueing one-way delay is a queue
//! term, its GCC overuse verdict and its delivered rate stand in for the meter on unmetered
//! transports (relay, KCP, WebRTC, a live UDP lane), UDP datagram loss cuts (GCC's loss
//! controller), and a large viewer delay with a small network queue is the viewer's limit, not
//! the network's (docs/UDP-VIDEO.md, "Seam to the fast ABR").
//!
//! What each log field means: docs/LATENCY-METRICS.md, "Host: fast bitrate estimator, shadow
//! mode" and "Host: fast bitrate adaptation live".

use base::{config::keys, message_proto::Message};
use hbb_common::log;
use std::{
    collections::{HashMap, VecDeque},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Mutex, Weak,
    },
    time::{Duration, Instant},
};

// ---------------------------------------------------------------------------------------------
// Constants. Times in microseconds.

/// Decision grid: at most one evaluation per tick, except a capture-loop stall report.
pub const TICK_US: u64 = 50_000;
/// Send and delivery rates are measured over this window.
const RATE_WINDOW_US: u64 = 500_000;
/// OVERUSE needs the queue above `T_hi` all through this window (minimum of the step function).
const OVERUSE_WINDOW_US: u64 = 100_000;
/// NORMAL needs the p90 of the queue below `T_lo` over this window.
const NORMAL_WINDOW_US: u64 = 500_000;
/// Window of the writer busy share (unmetered growth test).
const BUSY_WINDOW_US: u64 = 250_000;
const BUSY_SHORTFALL: f64 = 0.8;
const BUSY_MIN_WRITES: usize = 3;
/// The adaptive threshold looks at the queue seen in NORMAL over this window.
const THRESHOLD_WINDOW_US: u64 = 10_000_000;
const THRESHOLD_EVERY_US: u64 = 1_000_000;
const THRESHOLD_MIN_SAMPLES: usize = 20;
const T_HI_INIT_MS: f64 = 60.0;
const T_HI_MIN_MS: f64 = 30.0;
const T_HI_MAX_MS: f64 = 150.0;
const T_HI_GAIN: f64 = 2.5;
/// Windowed minimum of the frame delay: two buckets of this length.
const BASE_BUCKET_US: u64 = 5_000_000;
/// A frame's queue value stands for this long after its write ended.
const FRAME_Q_HOLD_US: u64 = 200_000;
/// A meter reading older than this is not used for the queue.
const TCP_FRESH_US: u64 = 300_000;
/// SEVERE: the capture loop waited this long for this connection to take a frame. At most once
/// per stall episode: the reports until this connection's next write ends are one episode.
const SEVERE_STALL_US: u64 = 200_000;
/// After a cut no other cut for max(this, 2 x srtt): one queue is punished once.
const HOLD_MIN_US: u64 = 250_000;
/// Increases need this long in NORMAL, at most one per spacing.
const INCREASE_AFTER_US: u64 = 1_000_000;
const INCREASE_SPACING_US: u64 = 500_000;
/// App-limited (light content leaves the target unused, so the link is not probed): increases
/// need this long in NORMAL and frames in the last second, and only undo cuts: at most back to
/// the target before them, and not past the learned ceiling `C`. So a cut does not stay for
/// as long as the content stays light (the old loop raised then too), but the target is never
/// raised past what the link carried on unused budget.
const APP_LIMITED_INCREASE_AFTER_US: u64 = 3_000_000;
/// Below 0.9 x the learned ceiling: x1.08 per second (GCC); near it: +max(150 kbps, 2 %) per s.
const MULT_INCREASE_PER_S: f64 = 1.08;
const ADD_INCREASE_KBPS_PER_S: f64 = 150.0;
const ADD_INCREASE_SHARE_PER_S: f64 = 0.02;
/// OVERUSE within this long of reaching the ceiling lowers the ceiling by 10 %.
const CEILING_RECUR_US: u64 = 10_000_000;
const CEILING_EWMA: f64 = 0.3;
const CEILING_FORGET: f64 = 1.15;
/// After an RTO: judged once on the meter's delivery and send from the reading that showed it
/// on, over at least `RTO_JUDGE_US` and outside a pause; cut only if delivery stayed below
/// 0.85 x send. Not judged within `RTO_WATCH_US` (a pause longer than that is SEVERE's): ignored.
const RTO_JUDGE_US: u64 = 300_000;
const RTO_WATCH_US: u64 = 1_000_000;
const RTO_SHORTFALL: f64 = 0.85;
/// An RTO seen this soon after a cut belongs to the episode that cut: not judged again.
const RTO_AFTER_CUT_US: u64 = 500_000;
/// A growing queue: delivery below 0.95 x send (metered, last 100 ms).
const DELIVERY_SHORTFALL: f64 = 0.95;
/// A queue above `T_hi` for this long is standing, not a transient: OVERUSE without growth.
const STANDING_WINDOW_US: u64 = 500_000;
/// Metered: delivery above this share of the send rate drains a standing queue (a cut took
/// effect): no OVERUSE for it, the queue goes by itself.
const DRAINING_SHARE: f64 = 1.05;
/// No delivery for this long is a pause of the link (Wi-Fi airtime), not a capacity shortfall:
/// it never counts as OVERUSE (a long one still is SEVERE through the capture loop's stall).
const PAUSE_WINDOW_US: u64 = 100_000;
const PAUSE_BYTES: u64 = 1500;
/// GCC's decrease: 0.85 x the delivered rate, at most a 10 % step, never below half.
const BETA: f64 = 0.85;
const OVERUSE_STEP: f64 = 0.9;
/// A new target that differs by less than this is no decision.
const MIN_CHANGE: f64 = 0.03;
const K_MIN: f64 = 0.2;
const K_MAX: f64 = 5.0;
const K_EWMA: f64 = 0.2;
/// A sample above `k` comes in with this weight (the encoder reaching its budget again).
const K_EWMA_UP: f64 = 0.5;
/// A full-rate second under this share of `k` is content-limited (a static or simple screen
/// undershoots the budget): not learned from, `k` only drifts down by `K_DECAY` per such second
/// (so a real change of the coupling is still followed, slowly).
const K_CONTENT_LIMITED: f64 = 0.8;
const K_DECAY: f64 = 0.99;
/// Without a full-rate second to learn `k` from, the target starts after this long anyway.
const INIT_AFTER_US: u64 = 3_000_000;
const MAX_FRAMES: usize = 512;
const MAX_TCP: usize = 256;
const MAX_QS: usize = 2048;
const FRAME_KEEP_US: u64 = 2_000_000;
const TCP_KEEP_US: u64 = 2_000_000;
/// Frames larger than this many times the average have their excess serialization discounted.
const LARGE_FRAME: f64 = 2.0;
/// Per-frame feedback (M23): a batch's values count for this long (batches come every 50 ms).
const FB_FRESH_US: u64 = 300_000;
const FB_KEEP_US: u64 = 2_000_000;
const MAX_FB: usize = 128;
/// GCC's loss controller: datagram loss above this cuts by (1 - 0.5 x loss), at most once per
/// `FB_LOSS_SPACING_US` (the viewer's loss is over its last second); at or above `FB_LOSS_LOW`
/// no increase.
const FB_LOSS_HIGH: f64 = 0.10;
const FB_LOSS_LOW: f64 = 0.02;
const FB_LOSS_SPACING_US: u64 = 1_000_000;
/// The viewer's arrival-to-shown delay this large while the network queue is under `T_lo`: the
/// viewer (decode, present) is the limit, not the network; no cut.
const FB_RECEIVER_MS: f64 = 100.0;
/// b26, internet viewer: a delay cut is 0.85 x min(applied, delivered), at most -15 % of the
/// applied rate, at most one per 3 s.
const INTERNET_CUT_STEP: f64 = 0.85;
const INTERNET_CUT_SPACING_US: u64 = 3_000_000;
/// b26: app-limited and sending under this share of the applied rate: no delay cut, no `C`.
const INTERNET_APP_SHARE: f64 = 0.7;
/// b27: internet `T_hi` is learned from NORMAL samples as on LAN, clamped to 30..60 ms; `T_lo`
/// is `T_hi` / 1.5 (a jittery cellular path never has its p90 under a third of it). b26 learned
/// from all samples and followed its own queue to 120 ms.
const INTERNET_T_HI_GAIN: f64 = 1.5;
const INTERNET_T_HI_MIN_MS: f64 = 30.0;
// b26c: 60, not 120: a 100-120 ms standing queue was tolerated as "radio jitter" (conn=1241,
// q p95 120-390 ms for 90 s, felt as lag).
const INTERNET_T_HI_MAX_MS: f64 = 60.0;
/// b26: OVERUSE needs the queue above `T_hi` this long (radio retransmit spikes are shorter).
const INTERNET_OVERUSE_WINDOW_US: u64 = 200_000;
/// b26: x1.08/s up to the ceiling after this long without OVERUSE, also app-limited.
const INTERNET_INCREASE_AFTER_US: u64 = 3_000_000;
/// b26: a learned `C` is forgotten after this long.
const INTERNET_C_EXPIRE_US: u64 = 10_000_000;
/// b26c, internet viewer: the latency guard. The median queue over the last second above this
/// (at least `INTERNET_GUARD_MIN_SAMPLES` samples spanning `INTERNET_GUARD_SPAN_US`) cuts by
/// `INTERNET_GUARD_STEP` of the applied rate, whatever the content or the 3 s spacing, at most
/// once per `INTERNET_GUARD_SPACING_US`.
const INTERNET_GUARD_Q_MS: f64 = 60.0;
const INTERNET_GUARD_WINDOW_US: u64 = 1_000_000;
const INTERNET_GUARD_SPAN_US: u64 = 800_000;
const INTERNET_GUARD_MIN_SAMPLES: usize = 5;
const INTERNET_GUARD_STEP: f64 = 0.78;
const INTERNET_GUARD_SPACING_US: u64 = 1_000_000;
/// b26c: internet recovery x1.04/s (was x1.08/s), and none while the median queue over the last
/// second is above this.
const INTERNET_MULT_INCREASE_PER_S: f64 = 1.04;
const INTERNET_INCREASE_Q_MAX_MS: f64 = 35.0;
/// b26c review: the no-increase limit follows the path's own jitter floor (0.8 x the learned
/// p95, at least `INTERNET_INCREASE_Q_MAX_MS`) up to this.
const INTERNET_INCREASE_Q_CAP_MS: f64 = 50.0;
/// b26c review: at most this many guard cuts per queue episode (0.78^3 is about 0.47); the
/// episode ends once the median is back under the no-increase limit. Later the b26 rule.
const INTERNET_GUARD_MAX_CUTS: u8 = 3;

/// Harness seam (host option `video-fast-tune`, a `k=v;...` list with the lower-case names
/// below; empty: every default): the estimator's tunables, LAN set (`T_HI_*`, `BETA`,
/// `OVERUSE_STEP`, `MULT_INCREASE_PER_S`) and internet set. `Default` is the constants above;
/// the product never sets the option.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FastTune {
    /// `T_HI_INIT_MS`.
    pub t_hi_init_ms: f64,
    /// `T_HI_MIN_MS`.
    pub t_hi_min_ms: f64,
    /// `T_HI_MAX_MS`.
    pub t_hi_max_ms: f64,
    /// `T_HI_GAIN`.
    pub t_hi_gain: f64,
    /// `BETA`.
    pub beta: f64,
    /// `OVERUSE_STEP`.
    pub overuse_step: f64,
    /// `MULT_INCREASE_PER_S`.
    pub mult_increase_per_s: f64,
    /// `INTERNET_T_HI_MIN_MS`.
    pub internet_t_hi_min_ms: f64,
    /// `INTERNET_T_HI_MAX_MS`.
    pub internet_t_hi_max_ms: f64,
    /// `INTERNET_T_HI_GAIN`.
    pub internet_t_hi_gain: f64,
    /// `INTERNET_CUT_STEP`.
    pub internet_cut_step: f64,
    /// `INTERNET_CUT_SPACING_US`.
    pub internet_cut_spacing_us: u64,
    /// `INTERNET_GUARD_Q_MS`.
    pub internet_guard_q_ms: f64,
    /// `INTERNET_GUARD_STEP`.
    pub internet_guard_step: f64,
    /// `INTERNET_GUARD_MAX_CUTS`.
    pub internet_guard_max_cuts: u8,
    /// `INTERNET_MULT_INCREASE_PER_S`.
    pub internet_mult_increase_per_s: f64,
    /// `INTERNET_INCREASE_Q_MAX_MS`.
    pub internet_increase_q_max_ms: f64,
    /// `INTERNET_INCREASE_Q_CAP_MS`.
    pub internet_increase_q_cap_ms: f64,
    /// `INTERNET_INCREASE_AFTER_US`.
    pub internet_increase_after_us: u64,
    /// `INTERNET_C_EXPIRE_US`.
    pub internet_c_expire_us: u64,
    /// `FB_LOSS_HIGH`.
    pub fb_loss_high: f64,
    /// `FB_LOSS_LOW`.
    pub fb_loss_low: f64,
}

impl Default for FastTune {
    fn default() -> Self {
        Self {
            t_hi_init_ms: T_HI_INIT_MS,
            t_hi_min_ms: T_HI_MIN_MS,
            t_hi_max_ms: T_HI_MAX_MS,
            t_hi_gain: T_HI_GAIN,
            beta: BETA,
            overuse_step: OVERUSE_STEP,
            mult_increase_per_s: MULT_INCREASE_PER_S,
            internet_t_hi_min_ms: INTERNET_T_HI_MIN_MS,
            internet_t_hi_max_ms: INTERNET_T_HI_MAX_MS,
            internet_t_hi_gain: INTERNET_T_HI_GAIN,
            internet_cut_step: INTERNET_CUT_STEP,
            internet_cut_spacing_us: INTERNET_CUT_SPACING_US,
            internet_guard_q_ms: INTERNET_GUARD_Q_MS,
            internet_guard_step: INTERNET_GUARD_STEP,
            internet_guard_max_cuts: INTERNET_GUARD_MAX_CUTS,
            internet_mult_increase_per_s: INTERNET_MULT_INCREASE_PER_S,
            internet_increase_q_max_ms: INTERNET_INCREASE_Q_MAX_MS,
            internet_increase_q_cap_ms: INTERNET_INCREASE_Q_CAP_MS,
            internet_increase_after_us: INTERNET_INCREASE_AFTER_US,
            internet_c_expire_us: INTERNET_C_EXPIRE_US,
            fb_loss_high: FB_LOSS_HIGH,
            fb_loss_low: FB_LOSS_LOW,
        }
    }
}

impl FastTune {
    /// From the option text; unknown keys and bad values are ignored (logged once).
    pub fn from_text(text: &str) -> Self {
        use crate::udp_video::opt;
        let mut t = Self::default();
        opt::apply_kv(opt::OPTION_VIDEO_FAST_TUNE, text, &mut t, Self::set);
        t
    }

    /// `video-fast-tune` (through the harness override).
    pub fn from_option() -> Self {
        use crate::udp_video::opt;
        Self::from_text(&opt::get(opt::OPTION_VIDEO_FAST_TUNE))
    }

    /// Sets one tunable by its key (a number of at least 0; shares and gains as given).
    pub fn set(&mut self, key: &str, v: &str) -> Result<(), crate::udp_video::opt::KvError> {
        use crate::udp_video::opt::{kv_f64, kv_int, KvError};
        match key {
            "t_hi_init_ms" => self.t_hi_init_ms = kv_f64(v)?,
            "t_hi_min_ms" => self.t_hi_min_ms = kv_f64(v)?,
            "t_hi_max_ms" => self.t_hi_max_ms = kv_f64(v)?,
            "t_hi_gain" => self.t_hi_gain = kv_f64(v)?,
            "beta" => self.beta = kv_f64(v)?,
            "overuse_step" => self.overuse_step = kv_f64(v)?,
            "mult_increase_per_s" => self.mult_increase_per_s = kv_f64(v)?,
            "internet_t_hi_min_ms" => self.internet_t_hi_min_ms = kv_f64(v)?,
            "internet_t_hi_max_ms" => self.internet_t_hi_max_ms = kv_f64(v)?,
            "internet_t_hi_gain" => self.internet_t_hi_gain = kv_f64(v)?,
            "internet_cut_step" => self.internet_cut_step = kv_f64(v)?,
            "internet_cut_spacing_us" => self.internet_cut_spacing_us = kv_int::<u64>(v)?,
            "internet_guard_q_ms" => self.internet_guard_q_ms = kv_f64(v)?,
            "internet_guard_step" => self.internet_guard_step = kv_f64(v)?,
            "internet_guard_max_cuts" => self.internet_guard_max_cuts = kv_int::<u8>(v)?,
            "internet_mult_increase_per_s" => self.internet_mult_increase_per_s = kv_f64(v)?,
            "internet_increase_q_max_ms" => self.internet_increase_q_max_ms = kv_f64(v)?,
            "internet_increase_q_cap_ms" => self.internet_increase_q_cap_ms = kv_f64(v)?,
            "internet_increase_after_us" => self.internet_increase_after_us = kv_int::<u64>(v)?,
            "internet_c_expire_us" => self.internet_c_expire_us = kv_int::<u64>(v)?,
            "fb_loss_high" => self.fb_loss_high = kv_f64(v)?,
            "fb_loss_low" => self.fb_loss_low = kv_f64(v)?,
            _ => return Err(KvError::Unknown),
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------------------------
// b30 (area 5): the internet lane flags the bitrate control and the encoder read.

/// b30 `a`: no cut while the 1 s send rate is under this share of the applied rate.
const APPLIM_NO_CUT_SHARE: f64 = 0.5;
/// b30 `a`: the pre-idle target is restored once the send rate is back at this share.
const APPLIM_RESTORE_SHARE: f64 = 0.6;
/// b30 `a`: at most one restore per this long.
const APPLIM_RESTORE_SPACING_US: u64 = 10_000_000;
/// b30 `o`: an overuse cut goes to this share of the lane's receive rate, not below the floor
/// (measured kbps).
const OWD_CUT_SHARE: f64 = 0.85;
const OWD_CUT_FLOOR_KBPS: f64 = 1500.0;
/// b30 `o`: recovery per second below the learned ceiling.
const OWD_INCREASE_PER_S: f64 = 1.08;
/// b30 `o`: the one-way excess rose over this window by more than `OWD_RISE_MS`: growing.
const OWD_RISE_WINDOW_US: u64 = 100_000;
const OWD_RISE_MS: f64 = 5.0;
/// b30 `o`: one-way samples kept.
const OWD_KEEP_US: u64 = 1_000_000;
const MAX_OWD: usize = 256;

/// b30: host option of the `c` bitrate ceiling on internet lanes, kbps (default and clamp).
pub const OPTION_WAN_CEILING_KBPS: &str = "udp-video-wan-ceiling-kbps";
pub const WAN_CEILING_DEFAULT_KBPS: u32 = 8000;
pub const WAN_CEILING_RANGE_KBPS: (u32, u32) = (4800, 10_000);

/// b30: the internet lane flag letters area 5 acts on. All false is b27.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AbrFlags {
    /// `a`: no cut while app-limited; restore the pre-idle target when content returns.
    pub applim: bool,
    /// `o`: the lane's one-way delay excess is the queue signal.
    pub owd: bool,
    /// `c`: the internet bitrate cap is `udp-video-wan-ceiling-kbps`.
    pub ceiling: bool,
    /// `l`: live resolution ladder 1080p -> 720p.
    pub ladder: bool,
    /// `v`: virtual fps scale capped at 1.2.
    pub vfps_cap: bool,
}

impl AbrFlags {
    /// The letters `a o c l v` (either case); anything else is ignored.
    #[allow(dead_code)] // tests and the lane simulator (`ConnFastAbr::set_flags`)
    pub fn parse(s: &str) -> Self {
        let mut f = Self::default();
        for c in s.chars() {
            match c.to_ascii_lowercase() {
                'a' => f.applim = true,
                'o' => f.owd = true,
                'c' => f.ceiling = true,
                'l' => f.ladder = true,
                'v' => f.vfps_cap = true,
                _ => {}
            }
        }
        f
    }

    /// The letters set, in `aoclv` order ("-" for none).
    pub fn letters(&self) -> String {
        let s: String = [
            (self.applim, 'a'),
            (self.owd, 'o'),
            (self.ceiling, 'c'),
            (self.ladder, 'l'),
            (self.vfps_cap, 'v'),
        ]
        .iter()
        .filter(|(on, _)| *on)
        .map(|(_, c)| *c)
        .collect();
        if s.is_empty() {
            "-".to_owned()
        } else {
            s
        }
    }
}

/// `udp-video-wan-ceiling-kbps` as text: unset or invalid is the default, a value is clamped.
pub fn wan_ceiling_from(v: &str) -> u32 {
    v.trim()
        .parse::<u32>()
        .ok()
        .filter(|v| *v > 0)
        .unwrap_or(WAN_CEILING_DEFAULT_KBPS)
        .clamp(WAN_CEILING_RANGE_KBPS.0, WAN_CEILING_RANGE_KBPS.1)
}

/// b30: the area-5 flags active for connection `conn` now (the A/B profile in effect).
pub fn abr_flags(conn: i32) -> AbrFlags {
    b30_flags::now(conn)
}

/// b30: `udp-video-wan-ceiling-kbps` now (read through the harness override, about once a
/// second).
pub fn wan_ceiling_kbps() -> u32 {
    b30_flags::ceiling()
}

// The one place the flags are read: `udp_video::host::wan_flags_now` (area 2: the profile in
// effect, cap letters only with their capability negotiated), and the ceiling option through
// `opt`, cached for 1 s.
mod b30_flags {
    use super::AbrFlags;
    use crate::udp_video::opt;
    use std::{
        sync::Mutex,
        time::{Duration, Instant},
    };

    const TTL: Duration = Duration::from_secs(1);

    lazy_static::lazy_static! {
        static ref CEILING: Mutex<Option<(Instant, u32)>> = Mutex::new(None);
    }

    pub fn now(conn: i32) -> AbrFlags {
        let f = crate::udp_video::host::wan_flags_now(conn);
        AbrFlags {
            applim: f.abr_applim,
            owd: f.owd,
            ceiling: f.ceiling,
            ladder: f.ladder,
            vfps_cap: f.vfps_cap,
        }
    }

    pub fn ceiling() -> u32 {
        let now = Instant::now();
        if let Ok(g) = CEILING.lock() {
            if let Some((at, v)) = *g {
                if now.saturating_duration_since(at) < TTL {
                    return v;
                }
            }
        }
        let v = super::wan_ceiling_from(&opt::get(super::OPTION_WAN_CEILING_KBPS));
        if let Ok(mut g) = CEILING.lock() {
            *g = Some((now, v));
        }
        v
    }
}

// ---------------------------------------------------------------------------------------------
// The estimator: pure, clock passed in, so recorded traces replay deterministically.

/// What the shared encoder looks like, read once per second (`VideoQoS::fast_context`).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Context {
    /// The bitrate the encoder was last set to, kbps.
    pub configured_kbps: u32,
    pub fps: u32,
    /// The lowest and highest bitrate QoS may set (`min_ratio`, the latest quality), kbps.
    pub floor_kbps: u32,
    pub ceil_kbps: u32,
    /// The latest quality's ratio: a change is the user picking another quality.
    pub quality: f32,
    /// ABR on and every display's encoder can change its bitrate.
    pub vbr: bool,
    /// The bitrate the stream's ratio stands for now, kbps (the encoder takes it at its next
    /// frame).
    pub stream_kbps: u32,
    /// Counts the user's quality choices (also a repeated one): a change resets the target.
    pub epoch: u32,
    /// Video services (displays, camera) sharing the ratio.
    pub displays: u32,
    /// `enable-fast-abr=Y`: the decisions set the stream's bitrate.
    pub live: bool,
    /// This viewer's fps caps: its custom fps (user setting) and its auto-adjust fps (a fork
    /// viewer's decode limit, `enable-fps-cap-split`); 0 when not sent.
    pub custom_fps: u32,
    pub auto_fps: u32,
}

/// What one connection's estimator asks of the stream, live (roadmap M16): `VideoQoS::on_fast`.
#[derive(Clone, Copy, Debug)]
pub struct Report {
    /// `Context::epoch` the estimator last saw: a decision from before a quality change is void.
    pub epoch: u32,
    /// The configured bitrate its target stands for, kbps; None when it does not drive the
    /// stream (shadow, off, or not eligible).
    pub set_kbps: Option<f64>,
    /// The decision of this evaluation; None for the once-a-second report.
    pub step: Option<Step>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Step {
    /// A cut (any kind): the stream goes down to this connection's target at once.
    Cut { react_ms: f64 },
    /// Raise the stream by this factor, never above any live connection's target.
    Increase { factor: f64 },
}

/// What `VideoQoS::on_fast` did with a report.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Applied {
    /// Registered or kept; no ratio change asked.
    Kept,
    /// The ratio went from `from` to `to`.
    Ratio { from: f32, to: f32 },
    /// Nothing changed, and why.
    Refused(&'static str),
}

/// One TCP meter reading, cumulative.
#[derive(Clone, Copy, Debug, Default)]
pub struct TcpInput {
    pub at_us: u64,
    pub app_bytes: u64,
    pub unique_out: u64,
    pub in_flight: u32,
    pub rtt_us: u32,
    pub min_rtt_us: u32,
    pub timeouts: u32,
    pub lim_rwin_ms: Option<u32>,
}

/// One per-frame feedback batch of the viewer (roadmap M23), host clock.
#[derive(Clone, Copy, Debug, Default)]
pub struct FeedbackSample {
    pub at_us: u64,
    /// Queueing one-way delay above the path's minimum, ms.
    pub q_owd_ms: Option<f64>,
    /// GCC's trendline detector says overuse.
    pub overuse: bool,
    /// What the viewer received over the batch's span, kbps.
    pub recv_kbps: Option<f64>,
    /// The viewer's largest arrival-to-shown delay of the batch, ms.
    pub viewer_ms: Option<f64>,
    /// UDP lane: datagrams lost per expected over the viewer's last second.
    pub loss: Option<f64>,
}

impl TcpInput {
    fn acked(&self) -> u64 {
        self.unique_out.saturating_sub(self.in_flight as u64)
    }

    fn unsent(&self) -> i64 {
        self.app_bytes as i64 - self.unique_out as i64
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Normal,
    /// Between the thresholds: no change.
    Hold,
    Overuse,
    Severe,
    /// The viewer does not read (receive window), not the network: no cut.
    Receiver,
}

impl State {
    fn letter(self) -> char {
        match self {
            State::Normal => 'N',
            State::Hold => 'H',
            State::Overuse => 'O',
            State::Severe => 'S',
            State::Receiver => 'R',
        }
    }

    fn index(self) -> usize {
        match self {
            State::Normal => 0,
            State::Hold => 1,
            State::Overuse => 2,
            State::Severe => 3,
            State::Receiver => 4,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Cut,
    Severe,
    Rto,
    /// Per-frame feedback: UDP datagram loss over `FB_LOSS_HIGH` (M23).
    Loss,
    Increase,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Kind::Cut => "cut",
            Kind::Severe => "severe",
            Kind::Rto => "rto",
            Kind::Loss => "loss",
            Kind::Increase => "inc",
        }
    }
}

/// A bitrate the estimator would set.
#[derive(Clone, Copy, Debug)]
pub struct Decision {
    pub kind: Kind,
    #[cfg_attr(not(test), allow(dead_code))]
    pub at_us: u64,
    /// Measured kbps.
    pub from_kbps: f64,
    pub to_kbps: f64,
    /// `to_kbps / k`: the configured bitrate it would set.
    pub set_kbps: f64,
    pub q_ms: f64,
    pub t_hi_ms: f64,
    pub r_send: f64,
    pub r_acked: f64,
    /// From the queue first exceeding `T_hi` (or the stalled write's start + `T_hi`) to here.
    pub react_ms: f64,
    /// Metered only: delivery was at least 0.95 x send at the cut (roadmap's false-cut test).
    pub false_cut: Option<bool>,
    pub metered: bool,
}

/// Counters of one report window.
#[derive(Clone, Debug, Default)]
pub struct Counters {
    pub evals: u32,
    /// Evaluations per state: N H O S R.
    pub states: [u32; 5],
    pub cuts: u32,
    pub severe: u32,
    pub rto_cuts: u32,
    pub rto_ignored: u32,
    pub incs: u32,
    /// Of `incs`: made while app-limited.
    pub app_incs: u32,
    /// Cuts not made because a HOLD from the previous one was running.
    pub held: u32,
    /// Cuts not made because the target already was at the floor.
    pub floor: u32,
    pub false_cuts: u32,
    pub stalls: u32,
    /// Full-rate seconds whose `k` sample was content-limited (not learned from).
    pub k_rejected: u32,
    /// Live: seconds the target came down to the stream's bitrate (another viewer's lower
    /// target, the TestDelay backstop, a refused increase).
    pub resync: u32,
    /// Per-frame feedback batches taken (M23), and the cuts their UDP loss made.
    pub feedback: u32,
    pub loss_cuts: u32,
    /// b23: evaluations held because a live lane's signals went silent (`hold=silence`).
    pub silence_holds: u32,
    /// b23: stall reports inside a paced write's expected time (`tcp-video-pace`), not counted.
    pub pace_stalls: u32,
    /// Live: decisions `VideoQoS::on_fast` applied, and refused.
    pub applied: u32,
    pub refused: u32,
    pub react_max_ms: f64,
    /// b26: the last cut, or delay cut not made, of the window ("overuse", "severe", "rto",
    /// "loss"; "app_lim", "spacing"), and the rate it came from (configured kbps).
    pub cut_reason: &'static str,
    pub cut_base_kbps: Option<f64>,
    /// b30 `a`: cuts not made because the send rate was under half the applied rate, and
    /// pre-idle targets restored.
    pub applim_held: u32,
    pub restores: u32,
}

#[derive(Clone, Copy)]
struct FrameRec {
    enq: u64,
    begin: u64,
    end: u64,
    bytes: u32,
    display: i32,
    q_ms: f32,
}

#[derive(Clone, Copy)]
struct Pending {
    enq: u64,
    begin: u64,
    bytes: u32,
    // b23 (`tcp-video-pace`): how long the paced write is expected to take, and how long it
    // waited for the pacer (known at its end). Both 0 when unpaced.
    pace_us: u64,
    paced_us: u64,
    // b23: the part of the queue wait (`enq`..`begin`) spent behind the previous write's expected
    // paced time: the pacer's, not the link's (`hol_from == hol_to` when none).
    hol_from: u64,
    hol_to: u64,
}

impl Pending {
    // The part of the time since `enq` the pacer is expected to account for at `now`: the wait
    // behind the previous paced write, then this write's own expected paced time.
    fn pace_credit(&self, now: u64) -> u64 {
        now.clamp(self.hol_from, self.hol_to) - self.hol_from
            + now.saturating_sub(self.begin).min(self.pace_us)
    }

    // The queue wait behind the previous paced write, in all.
    fn hol_us(&self) -> u64 {
        self.hol_to - self.hol_from
    }
}

#[derive(Clone, Copy, Default)]
struct Rates {
    r_send: f64,
    r_acked: f64,
    // The queue grows now. Metered: TCP delivered under 0.95 x what was written over the last
    // 100 ms. Unmetered: the writer was busy most of the last 250 ms, or the frame delays rose
    // across the last 100 ms.
    growing: bool,
    // Nothing was delivered in the last 100 ms (metered), or one write has been blocked all
    // through it (unmetered).
    paused: bool,
    metered: bool,
}

pub struct FastEstimator {
    ack: bool,
    first_us: Option<u64>,
    ctx: Option<Context>,
    k: f64,
    k_samples: u32,
    target: Option<f64>,
    ceiling_c: Option<f64>,
    c_reached_at: Option<u64>,
    frames: VecDeque<FrameRec>,
    // Frames a live UDP lane took off TCP: (taken at, bytes, display). They count in the 1 s
    // rate, frame count and displays; they have no TCP write, so no queue sample.
    lane: VecDeque<(u64, u32, i32)>,
    // The last second's frames went over a live lane and no viewer feedback is fresh: no
    // congestion signal at all, so no decision ("udp").
    lane_blind: bool,
    // b23: the newest lane ACK round trip excess over its baseline (time, ms): a queue term.
    lane_rtt: Option<(u64, f64)>,
    tcp: VecDeque<TcpInput>,
    // Per-frame feedback batches (M23), last 2 s.
    fb: VecDeque<FeedbackSample>,
    last_loss_cut_at: Option<u64>,
    // Queue samples (time, ms, taken while NORMAL).
    qs: VecDeque<(u64, f32, bool)>,
    pending: Option<Pending>,
    base_bucket_at: u64,
    base_cur: Option<u64>,
    base_prev: Option<u64>,
    avg_bytes: f64,
    peak_acked: f64,
    peak_at: u64,
    state: State,
    normal_since: Option<u64>,
    hold_until: u64,
    last_inc: u64,
    last_eval: Option<u64>,
    onset: Option<u64>,
    t_hi: f64,
    t_hi_at: u64,
    timeouts_seen: Option<u32>,
    // The time and the meter reading at which a new RTO was seen.
    rto_watch: Option<(u64, TcpInput)>,
    last_cut_at: Option<u64>,
    // A stall report was SEVERE and this connection's write has not ended since.
    severe_episode: bool,
    // b23 (`tcp-video-pace`): the last paced write's begin and expected end.
    last_paced: Option<(u64, u64)>,
    app_limited: bool,
    displays_seen: usize,
    r_send_1s: f64,
    frames_1s: u32,
    // The target before the cuts not yet undone: how far an app-limited increase may go.
    restore: Option<f64>,
    last_q: f64,
    last_rates: Rates,
    pub counters: Counters,
    // b26: the viewer is on an internet address: the internet cut, threshold and recovery rules.
    internet: bool,
    // b26: where `t_hi` comes from: "init", "normal" (NORMAL samples; b27: also internet).
    t_hi_src: &'static str,
    last_overuse_at: Option<u64>,
    c_learned_at: Option<u64>,
    // b26: the lane's send window last held the capture loop (network-limited, not content).
    last_lane_hold: Option<u64>,
    // b26c: the learned queue p95 (internet), for `increase_q_max`. b27: of NORMAL samples
    // only, and no longer `T_lo`.
    q_p95_all: Option<f64>,
    // b26c review: evaluation queue samples only (time, ms) over `INTERNET_GUARD_WINDOW_US`:
    // each one carries the viewer's q_owd and the lane term, unlike the per-write TCP samples.
    qs_eval: VecDeque<(u64, f32)>,
    // b26c review: guard cuts in the current queue episode, and no guard until this time (a
    // receiver-limited or SEVERE episode is still in the 1 s window).
    guard_cuts: u8,
    guard_quiet_until: u64,
    // Harness seam: the tunables (`FastTune::default()`: the constants).
    tune: FastTune,
    // b30: the internet lane flags in effect (default: none, b27). Internet viewers only.
    flags: AbrFlags,
    // b30 `o`: the lane's one-way delay excess (time, ms), last second, newest last; and its
    // receive rate (time, kbps).
    owd: VecDeque<(u64, f32)>,
    owd_recv: Option<(u64, f64)>,
    // b30 `a`: the target when the send rate fell under half the applied rate (restored once
    // when it comes back), and when the last restore ran.
    pre_idle: Option<f64>,
    last_restore: Option<u64>,
}

impl FastEstimator {
    /// `ack`: the viewer acknowledges frames (`video_ack_required`), so the capture loop's wait
    /// for this connection includes the network round trip; its stalls never cut.
    #[allow(dead_code)] // tests and the lane simulator; connections use `with_tune`
    pub fn new(ack: bool) -> Self {
        Self::with_tune(ack, FastTune::default())
    }

    /// Harness seam: `new` with the tunables of `tune`.
    pub fn with_tune(ack: bool, tune: FastTune) -> Self {
        Self {
            ack,
            first_us: None,
            ctx: None,
            k: 1.0,
            k_samples: 0,
            target: None,
            ceiling_c: None,
            c_reached_at: None,
            frames: VecDeque::new(),
            lane: VecDeque::new(),
            lane_blind: false,
            lane_rtt: None,
            tcp: VecDeque::new(),
            fb: VecDeque::new(),
            last_loss_cut_at: None,
            qs: VecDeque::new(),
            pending: None,
            base_bucket_at: 0,
            base_cur: None,
            base_prev: None,
            avg_bytes: 0.0,
            peak_acked: 0.0,
            peak_at: 0,
            state: State::Normal,
            normal_since: None,
            hold_until: 0,
            last_inc: 0,
            last_eval: None,
            onset: None,
            t_hi: tune.t_hi_init_ms,
            t_hi_at: 0,
            timeouts_seen: None,
            rto_watch: None,
            last_cut_at: None,
            last_paced: None,
            severe_episode: false,
            app_limited: true,
            displays_seen: 0,
            r_send_1s: 0.0,
            frames_1s: 0,
            restore: None,
            last_q: 0.0,
            last_rates: Rates::default(),
            counters: Counters::default(),
            internet: false,
            t_hi_src: "init",
            last_overuse_at: None,
            c_learned_at: None,
            last_lane_hold: None,
            q_p95_all: None,
            qs_eval: VecDeque::new(),
            guard_cuts: 0,
            guard_quiet_until: 0,
            tune,
            flags: AbrFlags::default(),
            owd: VecDeque::new(),
            owd_recv: None,
            pre_idle: None,
            last_restore: None,
        }
    }

    /// b30: the internet lane flags in effect (`a`, `o`; the others are read elsewhere). They
    /// act on internet viewers only.
    pub fn set_flags(&mut self, flags: AbrFlags) {
        self.flags = flags;
    }

    pub fn flags(&self) -> AbrFlags {
        self.flags
    }

    // b30: `a` and `o` in effect (internet viewers only; LAN keeps its rules).
    fn a_on(&self) -> bool {
        self.internet && self.flags.applim
    }

    fn o_on(&self) -> bool {
        self.internet && self.flags.owd
    }

    /// b30 `o`: the lane's one-way delay excess over its 10 s minimum (ms) measured at `at`,
    /// and the viewer's receive rate then (kbps) if known.
    pub fn on_lane_owd(&mut self, at: u64, excess_ms: f64, recv_kbps: Option<f64>) {
        if self.owd.back().is_some_and(|(t, _)| at <= *t) {
            return;
        }
        self.owd.push_back((at, excess_ms.max(0.0) as f32));
        while self.owd.len() > MAX_OWD
            || self
                .owd
                .front()
                .is_some_and(|(t, _)| t + OWD_KEEP_US < at)
        {
            self.owd.pop_front();
        }
        if let Some(r) = recv_kbps.filter(|r| *r > 0.0) {
            self.owd_recv = Some((at, r));
        }
    }

    // b30 `o`: the newest one-way excess (ms), if `o` is on and it is fresh.
    fn fresh_owd(&self, now: u64) -> Option<f64> {
        if !self.o_on() {
            return None;
        }
        self.owd
            .back()
            .filter(|(at, _)| now.saturating_sub(*at) <= FB_FRESH_US)
            .map(|(_, q)| *q as f64)
    }

    // b30 `o`: the lane's receive rate (kbps), if `o` is on and it is fresh.
    fn fresh_owd_recv(&self, now: u64) -> Option<f64> {
        if !self.o_on() {
            return None;
        }
        self.owd_recv
            .filter(|(at, _)| now.saturating_sub(*at) <= FB_FRESH_US)
            .map(|(_, r)| r)
    }

    // b30 `o`: the one-way excess rose by more than `OWD_RISE_MS` over the last 100 ms.
    fn owd_rising(&self, now: u64) -> bool {
        if !self.o_on() {
            return false;
        }
        let from = now.saturating_sub(OWD_RISE_WINDOW_US);
        let mut it = self.owd.iter().filter(|(at, _)| *at >= from && *at <= now);
        let Some(first) = it.next() else {
            return false;
        };
        let last = it.last().unwrap_or(first);
        last.0 > first.0 && last.1 as f64 > first.1 as f64 + OWD_RISE_MS
    }

    // b30 `a`: what was sent over the last second at `now` (kbps): the lane's frames and the
    // TCP writes (the meter's rate when no lane frame), so the hold does not wait for
    // `on_second` (the b27 trace's first idle second still read the full second before it).
    fn send_rate_1s(&self, now: u64) -> f64 {
        let from = now.saturating_sub(1_000_000);
        let lane: u64 = self
            .lane
            .iter()
            .filter(|f| f.0 > from && f.0 <= now)
            .map(|f| f.1 as u64)
            .sum();
        if lane == 0 {
            if let Some((r_send, _)) = self.tcp_rate(now, 1_000_000, 500_000) {
                return r_send;
            }
        }
        let tcp: u64 = self
            .frames
            .iter()
            .filter(|f| f.end > from && f.end <= now)
            .map(|f| f.bytes as u64)
            .sum();
        (lane + tcp) as f64 * 8.0 / 1000.0
    }

    // b30 `a`: once a second, the pre-idle target: noted when the send rate falls under half
    // the applied rate, restored once (at most every 10 s) when it is back at 0.6 of it.
    fn applim_restore(&mut self, now: u64, ctx: Context) -> Option<Decision> {
        let target = self.target?;
        let applied = self.applied_kbps(target);
        if applied <= 0.0 {
            return None;
        }
        if self.r_send_1s < APPLIM_NO_CUT_SHARE * applied {
            self.pre_idle.get_or_insert(target);
            return None;
        }
        if self.r_send_1s < APPLIM_RESTORE_SHARE * applied {
            return None;
        }
        let pre = self.pre_idle.take()?;
        if self
            .last_restore
            .is_some_and(|t| now < t + APPLIM_RESTORE_SPACING_US)
        {
            return None;
        }
        let ceil = ctx.ceil_kbps as f64 * self.k;
        let to = if ceil > 0.0 { pre.min(ceil) } else { pre };
        if to <= target * (1.0 + MIN_CHANGE) {
            return None;
        }
        self.last_restore = Some(now);
        self.counters.restores += 1;
        if self.restore.is_some_and(|r| to >= r) {
            self.restore = None;
        }
        self.target = Some(to);
        self.last_inc = now;
        self.last_eval = Some(now);
        let (q, rates) = (self.last_q, self.last_rates);
        Some(self.decision(Kind::Increase, now, target, to, q, rates, 0.0, None))
    }

    /// Harness: the tunables in use.
    #[allow(dead_code)] // tests and the lane simulator
    pub fn tune(&self) -> &FastTune {
        &self.tune
    }

    /// b26: the viewer is on an internet address (its `VideoQoS` WAN caps); LAN keeps the rules
    /// it had.
    pub fn set_internet(&mut self, on: bool) {
        self.internet = on;
    }

    /// b26: `t_hi=`'s source for the log.
    pub fn t_hi_src(&self) -> &'static str {
        self.t_hi_src
    }

    pub fn target(&self) -> Option<f64> {
        self.target
    }

    pub fn k(&self) -> f64 {
        self.k
    }

    pub fn t_hi(&self) -> f64 {
        self.t_hi
    }

    pub fn ceiling(&self) -> Option<f64> {
        self.ceiling_c
    }

    pub fn state(&self) -> State {
        self.state
    }

    pub fn last_q(&self) -> f64 {
        self.last_q
    }

    /// b23: the newest lane ACK round trip excess, ms (`q_rtt=`).
    pub fn lane_rtt_ms(&self) -> Option<f64> {
        self.lane_rtt.map(|(_, q)| q)
    }

    /// b30: the newest lane one-way delay excess, ms (`q_owd1=`).
    pub fn lane_owd_ms(&self) -> Option<f64> {
        self.owd.back().map(|(_, q)| *q as f64)
    }

    pub fn last_rates(&self) -> (f64, f64) {
        (self.last_rates.r_send, self.last_rates.r_acked)
    }

    pub fn r_send_1s(&self) -> f64 {
        self.r_send_1s
    }

    pub fn app_limited(&self) -> bool {
        self.app_limited
    }

    pub fn is_metered(&self) -> bool {
        !self.tcp.is_empty()
    }

    pub fn is_ack(&self) -> bool {
        self.ack
    }

    /// Live: what this estimator asks of the stream (`VideoQoS::on_fast`), with this
    /// evaluation's decision.
    pub fn report(&self, d: Option<&Decision>) -> Report {
        let ctx = self.ctx.unwrap_or_default();
        let set_kbps = (ctx.live && self.ineligible().is_none())
            .then(|| self.target.map(|t| t / self.k.max(K_MIN)))
            .flatten();
        let step = d.filter(|_| set_kbps.is_some()).map(|d| match d.kind {
            Kind::Increase => Step::Increase {
                factor: if d.from_kbps > 0.0 {
                    d.to_kbps / d.from_kbps
                } else {
                    1.0
                },
            },
            _ => Step::Cut {
                react_ms: d.react_ms,
            },
        });
        Report {
            epoch: ctx.epoch,
            set_kbps,
            step,
        }
    }

    /// Why no decision is made, or None when the estimator decides.
    pub fn ineligible(&self) -> Option<&'static str> {
        let Some(ctx) = self.ctx else {
            return Some("ctx");
        };
        if !ctx.vbr {
            Some("vbr")
        } else if ctx.live && ctx.displays > 1 {
            // One ratio for several encoders: one connection's rate does not convert.
            Some("displays")
        } else if self.ack {
            Some("ack")
        } else if self.displays_seen > 1 {
            Some("multi")
        } else if self.lane_blind {
            Some("udp")
        } else if ctx.configured_kbps == 0 {
            Some("br")
        } else if self.target.is_none() {
            Some("init")
        } else {
            None
        }
    }

    /// A video frame was taken off the queue (`enq`: when the capture loop queued it) and its
    /// write starts at `begin`.
    pub fn on_write_begin(&mut self, enq: u64, begin: u64, bytes: u32) {
        self.first_us.get_or_insert(enq.min(begin));
        // b23: a frame queued while the previous write was paced waited for the pacer until
        // that write's expected end; only a wait past it (an overrun) is queue.
        let (hol_from, hol_to) = match self.last_paced {
            Some((from, until)) => {
                let a = enq.max(from);
                (a, begin.min(until).max(a))
            }
            None => (enq, enq),
        };
        self.pending = Some(Pending {
            enq,
            begin,
            bytes,
            pace_us: 0,
            paced_us: 0,
            hol_from,
            hol_to,
        });
    }

    /// b23: the pending write is paced and expected to take `expected_us`.
    pub fn on_pace(&mut self, expected_us: u64) {
        if let Some(p) = self.pending.as_mut() {
            p.pace_us = expected_us;
            self.last_paced = Some((p.begin, p.begin + expected_us));
        }
    }

    /// b23: the pending paced write waited `waited_us` for the pacer in all.
    pub fn on_paced(&mut self, waited_us: u64) {
        if let Some(p) = self.pending.as_mut() {
            p.paced_us = waited_us;
        }
    }

    /// The write that `on_write_begin` started ended at `end`.
    pub fn on_write_end(&mut self, end: u64, display: i32) -> Option<Decision> {
        let p = self.pending.take()?;
        // The connection takes frames again: a later stall is a new episode. The queue the
        // episode built up (this write's delay, the stall samples) was its SEVERE's: a HOLD from
        // here lets fresh frames show whether the link really falls short after it.
        if std::mem::take(&mut self.severe_episode) {
            self.hold_until = self.hold_until.max(end + HOLD_MIN_US);
            // b26d: the episode's queue samples age out of the guard's 1 s window first.
            self.guard_quiet_until = self.guard_quiet_until.max(end + INTERNET_GUARD_WINDOW_US);
        }
        // b23: the pacer's own waits are not queue, nor the wait behind the previous paced write.
        let delay = end
            .saturating_sub(p.enq)
            .saturating_sub(p.paced_us)
            .saturating_sub(p.hol_us());
        self.update_base(end, delay);
        let base = self.base();
        // A frame much larger than average (key frame, scene change) is allowed its excess
        // serialization at the best delivery rate seen: one big frame is not a queue.
        let rate = self.peak_acked.max(self.target.unwrap_or(0.0)).max(1.0);
        let excess = (p.bytes as f64 - LARGE_FRAME * self.avg_bytes).max(0.0);
        let ser_us = if self.avg_bytes > 0.0 {
            excess * 8.0 / rate * 1000.0
        } else {
            0.0
        };
        let q_ms = ((delay.saturating_sub(base)) as f64 - ser_us).max(0.0) / 1000.0;
        self.avg_bytes = if self.avg_bytes == 0.0 {
            p.bytes as f64
        } else {
            0.95 * self.avg_bytes + 0.05 * p.bytes as f64
        };
        self.frames.push_back(FrameRec {
            enq: p.enq,
            // b23: the writer was not busy on the socket while it waited for the pacer.
            begin: (p.begin + p.paced_us).min(end),
            end,
            bytes: p.bytes,
            display,
            q_ms: q_ms as f32,
        });
        while self.frames.len() > MAX_FRAMES
            || self
                .frames
                .front()
                .is_some_and(|f| f.end + FRAME_KEEP_US < end)
        {
            self.frames.pop_front();
        }
        // The sample carries the meter's queue too, so a backlog in the socket shows in every
        // frame's value, not only at the 50 ms evaluations.
        let q = q_ms.max(self.tcp_q(end, self.last_rates.r_acked));
        self.push_q(end, q);
        self.maybe_eval(end)
    }

    /// A live UDP lane took a video frame of `bytes` off TCP at `at`.
    pub fn on_lane_frame(&mut self, at: u64, bytes: u32, display: i32) {
        self.first_us.get_or_insert(at);
        self.lane.push_back((at, bytes, display));
        while self.lane.len() > MAX_FRAMES
            || self
                .lane
                .front()
                .is_some_and(|f| f.0 + FRAME_KEEP_US < at)
        {
            self.lane.pop_front();
        }
    }

    /// b26: the lane's send window held a frame at `at` (the sender waits for the network).
    pub fn on_lane_hold(&mut self, at: u64) {
        if self.last_lane_hold.map_or(true, |t| at > t) {
            self.last_lane_hold = Some(at);
        }
    }

    /// b23: the newest lane ACK round trip excess over the lane's baseline, measured at `at`.
    pub fn on_lane_rtt(&mut self, at: u64, excess_ms: f64) {
        if self.lane_rtt.map_or(true, |(t, _)| at > t) {
            self.lane_rtt = Some((at, excess_ms.max(0.0)));
        }
    }

    /// b23: a live lane frame went out: evaluates if a tick is due (the lane's ACK term reaches
    /// the estimator without a TCP write).
    pub fn on_lane_tick(&mut self, now: u64) -> Option<Decision> {
        self.maybe_eval(now)
    }

    fn fresh_lane_rtt(&self, now: u64) -> Option<f64> {
        self.lane_rtt
            .filter(|(at, _)| now.saturating_sub(*at) <= FB_FRESH_US)
            .map(|(_, q)| q)
    }

    // b23: lane frames went out in the last 300 ms and neither feedback nor a lane ACK is that
    // fresh: no signal now, so HOLD (no cut, no increase) rather than a NORMAL read from silence.
    fn lane_silent(&self, now: u64) -> bool {
        let from = now.saturating_sub(FB_FRESH_US);
        self.lane.back().is_some_and(|f| f.0 > from)
            && self.fresh_fb(now).is_none()
            && self.fresh_lane_rtt(now).is_none()
            && self.fresh_owd(now).is_none()
    }

    /// One TCP meter reading.
    pub fn on_tcp(&mut self, s: TcpInput) {
        if self.tcp.back().is_some_and(|b| b.at_us >= s.at_us) {
            return;
        }
        self.tcp.push_back(s);
        while self.tcp.len() > MAX_TCP
            || self
                .tcp
                .front()
                .is_some_and(|t| t.at_us + TCP_KEEP_US < s.at_us)
        {
            self.tcp.pop_front();
        }
    }

    /// One per-frame feedback batch of the viewer (M23).
    pub fn on_feedback(&mut self, s: FeedbackSample) -> Option<Decision> {
        if self.fb.back().is_some_and(|b| b.at_us > s.at_us) {
            return None;
        }
        self.first_us.get_or_insert(s.at_us);
        self.counters.feedback += 1;
        self.fb.push_back(s);
        while self.fb.len() > MAX_FB
            || self
                .fb
                .front()
                .is_some_and(|f| f.at_us + FB_KEEP_US < s.at_us)
        {
            self.fb.pop_front();
        }
        self.maybe_eval(s.at_us)
    }

    fn fresh_fb(&self, now: u64) -> Option<&FeedbackSample> {
        self.fb
            .back()
            .filter(|f| now.saturating_sub(f.at_us) <= FB_FRESH_US)
    }

    // The viewer's delivered rate over the rate window (kbps): the mean of the batches' rates.
    fn fb_rate(&self, now: u64) -> Option<f64> {
        let from = now.saturating_sub(RATE_WINDOW_US);
        let (sum, n) = self
            .fb
            .iter()
            .rev()
            .take_while(|f| f.at_us > from)
            .filter_map(|f| f.recv_kbps)
            .fold((0.0, 0u32), |(s, n), r| (s + r, n + 1));
        (n > 0 && now.saturating_sub(self.fb.back()?.at_us) <= FB_FRESH_US).then(|| sum / n as f64)
    }

    /// The capture loop has waited `waited` for this connection to take its frame.
    pub fn on_stall(&mut self, now: u64, waited: u64) -> Option<Decision> {
        let mut waited = waited;
        // b23: the write that holds the frame up is paced. Inside its expected time the wait is
        // the pacer's, not the link's; past it only the overrun counts.
        if let Some(p) = self.pending.filter(|p| p.pace_us > 0) {
            let paced_end = p.begin + p.pace_us;
            if now < paced_end {
                self.counters.pace_stalls += 1;
                return self.maybe_eval(now);
            }
            waited = waited.min(now - paced_end);
        }
        self.counters.stalls += 1;
        self.evaluate(now, Some(waited))
    }

    /// Once per second: the encoder context, `k`, app-limited, displays.
    pub fn on_second(&mut self, now: u64, ctx: Context) -> Option<Decision> {
        self.first_us.get_or_insert(now);
        // The configured bitrate changed within the second just measured (a fast cut, another
        // viewer's, the backstop): its rate belongs to two settings, no `k` sample.
        let configured_changed = self
            .ctx
            .is_some_and(|old| old.configured_kbps != ctx.configured_kbps);
        if let Some(old) = self.ctx {
            if (old.quality != ctx.quality || old.epoch != ctx.epoch)
                && ctx.ceil_kbps > 0
                && self.target.is_some()
            {
                // The user changed the quality: QoS jumps to the new ceiling, so does the target.
                self.target = Some(ctx.ceil_kbps as f64 * self.k);
                self.ceiling_c = None;
                self.c_reached_at = None;
                self.restore = None;
            }
        }
        self.ctx = Some(ctx);
        let from = now.saturating_sub(1_000_000);
        let mut frames_1s = 0u32;
        let mut bytes_1s = 0u64;
        let mut displays: Vec<i32> = Vec::new();
        for f in self.frames.iter() {
            if f.end > from {
                frames_1s += 1;
                bytes_1s += f.bytes as u64;
            }
            if !displays.contains(&f.display) {
                displays.push(f.display);
            }
        }
        let mut lane_1s = 0u32;
        for &(at, bytes, display) in self.lane.iter() {
            if at > from {
                lane_1s += 1;
                bytes_1s += bytes as u64;
            }
            if !displays.contains(&display) {
                displays.push(display);
            }
        }
        frames_1s += lane_1s;
        self.displays_seen = displays.len();
        self.frames_1s = frames_1s;
        // Frames over a live lane have no TCP write: the meter would read about zero.
        let r1 = match self.tcp_rate(now, 1_000_000, 500_000).filter(|_| lane_1s == 0) {
            Some((r_send, _)) => r_send,
            None => bytes_1s as f64 * 8.0 / 1000.0,
        };
        self.lane_blind = lane_1s > 0
            && self.fresh_fb(now).is_none()
            && self.fresh_lane_rtt(now).is_none()
            && self.fresh_owd(now).is_none();
        self.r_send_1s = r1;
        let full = ctx.fps > 0 && frames_1s as f64 >= 0.8 * ctx.fps as f64;
        let mut k_decayed = false;
        if full && !configured_changed && ctx.configured_kbps > 0 && r1 > 0.0 {
            let sample = (r1 / ctx.configured_kbps as f64).clamp(K_MIN, K_MAX);
            if self.k_samples == 0 {
                self.k = sample;
                self.k_samples = 1;
            } else if sample < K_CONTENT_LIMITED * self.k {
                // The content, not the encoder's coupling, limits this second.
                self.k = (self.k * K_DECAY).max(sample);
                self.counters.k_rejected += 1;
                k_decayed = true;
            } else {
                let w = if sample > self.k { K_EWMA_UP } else { K_EWMA };
                self.k = (1.0 - w) * self.k + w * sample;
                self.k_samples += 1;
            }
        }
        if self.target.is_none()
            && ctx.configured_kbps > 0
            && (self.k_samples > 0
                || self
                    .first_us
                    .is_some_and(|t| now.saturating_sub(t) >= INIT_AFTER_US))
        {
            self.target = Some(ctx.configured_kbps as f64 * self.k);
            self.last_inc = now;
        }
        // Not while `k` drifts down on content-limited seconds: that is not a lower ceiling.
        if let Some(t) = self.target.as_mut().filter(|_| !k_decayed) {
            let ceil = ctx.ceil_kbps as f64 * self.k;
            if ceil > 0.0 && *t > ceil {
                *t = ceil;
            }
            // Live: the stream runs lower than this target (a lower target of another viewer,
            // the TestDelay backstop, an increase the stream refused). Raise from what it has.
            if ctx.live && ctx.stream_kbps > 0 {
                let stream = ctx.stream_kbps as f64 * self.k;
                if *t > stream * (1.0 + MIN_CHANGE) {
                    *t = stream;
                    self.counters.resync += 1;
                } else if self.internet && *t < stream * (1.0 - MIN_CHANGE) {
                    // b26: also up to the applied rate, so a target set in the idle first
                    // seconds does not size a cut of the rate really applied.
                    *t = stream;
                    self.counters.resync += 1;
                }
            }
        }
        self.app_limited = (ctx.fps > 0 && (frames_1s as f64) < 0.7 * ctx.fps as f64)
            || self.target.is_some_and(|t| r1 < 0.7 * t);
        // b30 `a`: the pre-idle target back once the content returns (eligible estimators).
        if self.a_on() && self.ineligible().is_none() {
            if let Some(d) = self.applim_restore(now, ctx) {
                return Some(d);
            }
        }
        self.maybe_eval(now)
    }

    /// Evaluates if a tick is due (replay tests; the connection's 1 s timer uses `on_second`).
    #[cfg(test)]
    pub fn tick(&mut self, now: u64) -> Option<Decision> {
        self.maybe_eval(now)
    }

    fn maybe_eval(&mut self, now: u64) -> Option<Decision> {
        if self.last_eval.is_some_and(|t| now < t + TICK_US) {
            return None;
        }
        self.evaluate(now, None)
    }

    fn update_base(&mut self, now: u64, delay: u64) {
        if now >= self.base_bucket_at + BASE_BUCKET_US {
            self.base_prev = self.base_cur;
            self.base_cur = None;
            self.base_bucket_at = now;
        }
        self.base_cur = Some(self.base_cur.map_or(delay, |b| b.min(delay)));
    }

    fn base(&self) -> u64 {
        match (self.base_cur, self.base_prev) {
            (Some(a), Some(b)) => a.min(b),
            (Some(a), None) | (None, Some(a)) => a,
            (None, None) => 0,
        }
    }

    fn push_q(&mut self, at: u64, q_ms: f64) {
        let normal = self.state == State::Normal;
        self.qs.push_back((at, q_ms as f32, normal));
        while self.qs.len() > MAX_QS
            || self
                .qs
                .front()
                .is_some_and(|q| q.0 + THRESHOLD_WINDOW_US < at)
        {
            self.qs.pop_front();
        }
    }

    // b26: the stream's applied rate in measured kbps (live; read once a second), else `target`.
    fn applied_kbps(&self, target: f64) -> f64 {
        match self.ctx {
            Some(c) if c.live && c.stream_kbps > 0 => c.stream_kbps as f64 * self.k,
            _ => target,
        }
    }

    // b26c: the median queue (ms) over the last `INTERNET_GUARD_WINDOW_US`, when there are
    // enough samples spanning `INTERNET_GUARD_SPAN_US`.
    fn q_median_1s(&self, now: u64) -> Option<f64> {
        let from = now.saturating_sub(INTERNET_GUARD_WINDOW_US);
        let mut v: Vec<f32> = Vec::new();
        let mut first = None;
        for &(at, q) in self.qs_eval.iter().filter(|s| s.0 >= from && s.0 <= now) {
            first.get_or_insert(at);
            v.push(q);
        }
        let span = first.map_or(0, |f| now.saturating_sub(f));
        if v.len() < INTERNET_GUARD_MIN_SAMPLES || span < INTERNET_GUARD_SPAN_US {
            return None;
        }
        let mid = v.len() / 2;
        v.select_nth_unstable_by(mid, |a, b| a.total_cmp(b));
        Some(v[mid] as f64)
    }

    // b26c review: the no-increase limit on this path (see `INTERNET_INCREASE_Q_CAP_MS`).
    fn increase_q_max(&self) -> f64 {
        let t = &self.tune;
        self.q_p95_all
            .map_or(t.internet_increase_q_max_ms, |p| {
                t.internet_increase_q_max_ms.max(0.8 * p)
            })
            .min(t.internet_increase_q_cap_ms)
    }

    // b26: app-limited and sending well under `target` (the applied rate on an internet
    // viewer): a cut would change nothing on the wire. Not while the lane's send window held
    // the capture loop within the last second: then the network, not the content, limits.
    // b30 `a`: without the lane-hold override (b27 trace: 13 kbps sent, the window held by a
    // slow ACK path, and the guard cut it anyway).
    fn content_limited(&self, target: f64, now: u64) -> bool {
        self.app_limited
            && self.r_send_1s < INTERNET_APP_SHARE * target
            && (self.a_on()
                || !self
                    .last_lane_hold
                    .is_some_and(|t| now.saturating_sub(t) < 1_000_000))
    }

    fn fresh_tcp(&self, now: u64) -> Option<&TcpInput> {
        self.tcp
            .back()
            .filter(|t| now.saturating_sub(t.at_us) <= TCP_FRESH_US)
    }

    // Metered send and delivery rates over about `window` (kbps): readings at least
    // `min_span` apart.
    fn tcp_rate(&self, now: u64, window: u64, min_span: u64) -> Option<(f64, f64)> {
        let new = self.fresh_tcp(now)?;
        let old = self
            .tcp
            .iter()
            .rev()
            .find(|t| t.at_us + window <= new.at_us)
            .or_else(|| self.tcp.front())?;
        let span = new.at_us.saturating_sub(old.at_us);
        if span < min_span || span == 0 {
            return None;
        }
        let dt_ms = span as f64 / 1000.0;
        let r_send = new.app_bytes.saturating_sub(old.app_bytes) as f64 * 8.0 / dt_ms;
        let r_acked = new.acked().saturating_sub(old.acked()) as f64 * 8.0 / dt_ms;
        Some((r_send, r_acked))
    }

    // Metered send and delivery rates (kbps) from `base` to the newest reading, if at least
    // `min_span` apart.
    fn rates_since(&self, now: u64, base: &TcpInput, min_span: u64) -> Option<(f64, f64)> {
        let new = self.fresh_tcp(now)?;
        let span = new.at_us.saturating_sub(base.at_us);
        if span < min_span || span == 0 {
            return None;
        }
        let dt_ms = span as f64 / 1000.0;
        let r_send = new.app_bytes.saturating_sub(base.app_bytes) as f64 * 8.0 / dt_ms;
        let r_acked = new.acked().saturating_sub(base.acked()) as f64 * 8.0 / dt_ms;
        Some((r_send, r_acked))
    }

    fn rates(&self, now: u64) -> Rates {
        if let Some((r_send, r_acked)) = self.tcp_rate(now, RATE_WINDOW_US, RATE_WINDOW_US / 2) {
            let new = self.fresh_tcp(now);
            let paused = new.is_some_and(|new| {
                self.tcp
                    .iter()
                    .rev()
                    .find(|t| t.at_us + PAUSE_WINDOW_US <= new.at_us)
                    .is_some_and(|old| new.acked().saturating_sub(old.acked()) < PAUSE_BYTES)
            });
            // The backlog grows now: over the last 100 ms TCP delivered less than was written.
            // Right after a pause it delivers faster than that, so a pause never counts.
            let growing = self
                .tcp_rate(now, OVERUSE_WINDOW_US, OVERUSE_WINDOW_US * 4 / 5)
                .is_some_and(|(s, a)| s > 0.0 && a < DELIVERY_SHORTFALL * s);
            return Rates {
                r_send,
                r_acked,
                growing,
                paused,
                metered: true,
            };
        }
        let from = now.saturating_sub(RATE_WINDOW_US);
        let w_ms = RATE_WINDOW_US as f64 / 1000.0;
        let mut sent = 0u64;
        let mut done = 0u64;
        for f in self.frames.iter() {
            if f.enq > from && f.enq <= now {
                sent += f.bytes as u64;
            }
            if f.end > from && f.end <= now {
                done += f.bytes as u64;
            }
        }
        if let Some(p) = self.pending.filter(|p| p.enq > from) {
            sent += p.bytes as u64;
        }
        let paused = self
            .pending
            .is_some_and(|p| p.begin + p.pace_us + PAUSE_WINDOW_US <= now)
            && self
                .frames
                .back()
                .map_or(true, |f| f.end + PAUSE_WINDOW_US <= now);
        // Without a meter the viewer's feedback says what arrived (M23), and its overuse
        // verdict that a queue builds up.
        let fb_rate = self.fb_rate(now);
        let fb_overuse = self.fresh_fb(now).is_some_and(|f| f.overuse);
        // b30 `o`: the lane's receive rate when no batch rate is fresh; a rising one-way excess
        // is a growing queue.
        Rates {
            r_send: sent as f64 * 8.0 / w_ms,
            r_acked: fb_rate
                .or_else(|| self.fresh_owd_recv(now))
                .unwrap_or(done as f64 * 8.0 / w_ms),
            growing: self.writer_saturated(now)
                || self.delays_rising(now)
                || fb_overuse
                || self.owd_rising(now),
            paused,
            metered: false,
        }
    }

    // A video write was in progress for most of the last 250 ms, over several writes: the
    // socket takes data no faster than the link drains it. One long write is a pause instead.
    fn writer_saturated(&self, now: u64) -> bool {
        let from = now.saturating_sub(BUSY_WINDOW_US);
        let mut busy = 0u64;
        let mut writes = 0;
        for f in self.frames.iter().rev() {
            if f.end <= from {
                break;
            }
            busy += f.end.min(now).saturating_sub(f.begin.max(from));
            writes += 1;
        }
        if let Some(p) = self.pending {
            busy += now.saturating_sub((p.begin + p.pace_us).max(from));
        }
        writes >= BUSY_MIN_WRITES
            && busy.min(BUSY_WINDOW_US) as f64 >= BUSY_SHORTFALL * BUSY_WINDOW_US as f64
    }

    // The frames written in the last 100 ms saw a rising queue: a backlog building up.
    fn delays_rising(&self, now: u64) -> bool {
        let from = now.saturating_sub(OVERUSE_WINDOW_US);
        let mut it = self.frames.iter().filter(|f| f.end > from && f.end <= now);
        let Some(first) = it.next() else {
            return false;
        };
        let mut n = 1;
        let mut last = first;
        for f in it {
            n += 1;
            last = f;
        }
        n >= 3 && last.q_ms > first.q_ms + 5.0 && (last.q_ms as f64) > self.t_hi / 3.0
    }

    // The queue now, ms: the newest frame's value (for 200 ms), a write in progress, the meter.
    fn q_now(&self, now: u64, rates: &Rates) -> f64 {
        let mut q = 0.0f64;
        if let Some(f) = self.frames.back() {
            if now.saturating_sub(f.end) <= FRAME_Q_HOLD_US {
                q = f.q_ms as f64;
            }
        }
        if let Some(p) = self.pending {
            let delay = now.saturating_sub(p.enq).saturating_sub(p.pace_credit(now));
            q = q.max(delay.saturating_sub(self.base()) as f64 / 1000.0);
        }
        // The viewer's queueing one-way delay (M23): sees a queue past the socket (hbbr, the
        // viewer's own link) and a live UDP lane's, which no TCP term does.
        if let Some(q_owd) = self.fresh_fb(now).and_then(|f| f.q_owd_ms) {
            q = q.max(q_owd);
        }
        // b30 `o`: the lane's one-way delay excess (downlink only: uplink jitter is not in it).
        let owd = self.fresh_owd(now);
        if let Some(o) = owd {
            q = q.max(o);
        }
        // b23: a live lane's ACK round trip excess, once per frame and over UDP, so it is not
        // held up behind the session stream as feedback batches are. b30 `o`: only while the
        // one-way excess is above half the threshold (the rest is the uplink's).
        if let Some(q_rtt) = self.fresh_lane_rtt(now) {
            if owd.map_or(true, |o| o > self.t_hi / 2.0) {
                q = q.max(q_rtt);
            }
        }
        q.max(self.tcp_q(now, rates.r_acked))
    }

    // The meter's queue, ms: RTT above its minimum, and the unsent backlog beyond the frame just
    // written (that one is not a queue) at the delivery rate (a quarter of the target at least).
    fn tcp_q(&self, now: u64, r_acked: f64) -> f64 {
        let Some(t) = self.fresh_tcp(now) else {
            return 0.0;
        };
        let q_rtt = t.rtt_us.saturating_sub(t.min_rtt_us) as f64 / 1000.0;
        let rate = r_acked.max(0.25 * self.target.unwrap_or(0.0)).max(1.0);
        let backlog = (t.unsent() as f64 - self.avg_bytes).max(0.0);
        let q_backlog = backlog * 8.0 / rate;
        q_rtt.max(q_backlog)
    }

    // Minimum of the queue's step function over the last `window`.
    fn q_min(&self, now: u64, window: u64) -> f64 {
        let from = now.saturating_sub(window);
        let mut m = f64::INFINITY;
        for &(at, q, _) in self.qs.iter().rev() {
            if at > from {
                m = m.min(q as f64);
            } else {
                // The value at the window's start, unless it is stale.
                if at + 3 * window >= from {
                    m = m.min(q as f64);
                }
                break;
            }
        }
        if !m.is_finite() {
            m = 0.0;
        }
        // A write pending since before the window kept the queue above this all along.
        if let Some(p) = self.pending {
            let since = p.enq + self.base() + p.pace_credit(from);
            if since < from {
                m = m.max((from - since) as f64 / 1000.0);
            }
        }
        m
    }

    fn is_normal(&self, now: u64, t_lo: f64) -> bool {
        if let Some(p) = self.pending {
            let delay = now.saturating_sub(p.enq).saturating_sub(p.pace_credit(now));
            if delay as f64 / 1000.0 >= t_lo {
                return false;
            }
        }
        let from = now.saturating_sub(NORMAL_WINDOW_US);
        let mut v: Vec<f32> = self
            .qs
            .iter()
            .rev()
            .take_while(|q| q.0 > from)
            .map(|q| q.1)
            .collect();
        if v.is_empty() {
            return true;
        }
        v.sort_unstable_by(|a, b| a.total_cmp(b));
        let i = ((v.len() as f64 * 0.9).ceil() as usize).clamp(1, v.len()) - 1;
        (v[i] as f64) < t_lo
    }

    fn receiver_limited(&self, now: u64, t_lo: f64) -> bool {
        let Some(new) = self.fresh_tcp(now) else {
            return false;
        };
        let Some(new_lim) = new.lim_rwin_ms else {
            return false;
        };
        let Some(old) = self
            .tcp
            .iter()
            .rev()
            .find(|t| t.at_us + OVERUSE_WINDOW_US <= new.at_us)
        else {
            return false;
        };
        let Some(old_lim) = old.lim_rwin_ms else {
            return false;
        };
        let dt_ms = new.at_us.saturating_sub(old.at_us) as f64 / 1000.0;
        if dt_ms <= 0.0 {
            return false;
        }
        let share = new_lim.wrapping_sub(old_lim) as f64 / dt_ms;
        let q_rtt = new.rtt_us.saturating_sub(new.min_rtt_us) as f64 / 1000.0;
        share > 0.5 && q_rtt < t_lo
    }

    fn update_threshold(&mut self, now: u64) {
        if now < self.t_hi_at + THRESHOLD_EVERY_US && self.t_hi_at != 0 {
            return;
        }
        self.t_hi_at = now.max(1);
        let mut v: Vec<f32> = self.qs.iter().filter(|q| q.2).map(|q| q.1).collect();
        if v.len() < THRESHOLD_MIN_SAMPLES {
            // b27 review: an internet path no longer NORMAL goes back to the initial 60 ms, as
            // one that never was, rather than keeping a calm start's 30 ms.
            if self.internet && self.t_hi_src == "normal" {
                self.t_hi = self.tune.t_hi_init_ms.min(self.tune.internet_t_hi_max_ms);
                self.q_p95_all = None;
                self.t_hi_src = "init";
            }
            return;
        }
        v.sort_unstable_by(|a, b| a.total_cmp(b));
        let i = ((v.len() as f64 * 0.95).ceil() as usize).clamp(1, v.len()) - 1;
        if self.internet {
            // b27: NORMAL samples as on LAN, in the internet clamp; a path not NORMAL over the
            // window goes back to 60 ms (above).
            self.q_p95_all = Some(v[i] as f64);
            let t = &self.tune;
            self.t_hi = (t.t_hi_gain * v[i] as f64).clamp(
                t.internet_t_hi_min_ms,
                t.internet_t_hi_max_ms.max(t.internet_t_hi_min_ms),
            );
        } else {
            let t = &self.tune;
            self.t_hi = (t.t_hi_gain * v[i] as f64)
                .clamp(t.t_hi_min_ms, t.t_hi_max_ms.max(t.t_hi_min_ms));
        }
        self.t_hi_src = "normal";
    }

    fn evaluate(&mut self, now: u64, stall: Option<u64>) -> Option<Decision> {
        self.last_eval = Some(now);
        self.counters.evals += 1;
        self.update_threshold(now);
        let rates = self.rates(now);
        if now.saturating_sub(self.peak_at) > THRESHOLD_WINDOW_US || rates.r_acked > self.peak_acked
        {
            self.peak_acked = rates.r_acked;
            self.peak_at = now;
        }
        let q = self.q_now(now, &rates);
        self.push_q(now, q);
        self.qs_eval.push_back((now, q as f32));
        while self
            .qs_eval
            .front()
            .is_some_and(|s| s.0 + INTERNET_GUARD_WINDOW_US < now)
        {
            self.qs_eval.pop_front();
        }
        let t_hi = self.t_hi;
        let t_lo = if self.internet {
            // b27: not t_hi / 3: at the 30 ms floor that is 10 ms, which a cellular path's
            // p90 never reaches (b26 conn=1188, st=0/97/0/0/0).
            t_hi / self.tune.internet_t_hi_gain
        } else {
            t_hi / 3.0
        };
        if q > t_hi {
            if self.onset.is_none() {
                let onset = match self.pending {
                    Some(p) => (p.enq + self.base() + p.pace_credit(now) + (t_hi * 1000.0) as u64)
                        .min(now),
                    None => now,
                };
                self.onset = Some(onset);
            }
        } else if q < t_lo {
            self.onset = None;
        }
        if let Some(t) = self.tcp.back().copied() {
            if self.timeouts_seen.is_some_and(|seen| t.timeouts > seen) {
                if self
                    .last_cut_at
                    .is_some_and(|c| now.saturating_sub(c) < RTO_AFTER_CUT_US)
                {
                    // The pause or queue that just cut also made the RTO.
                    self.rto_watch = None;
                    self.counters.rto_ignored += 1;
                } else {
                    self.rto_watch = Some((now, t));
                }
            }
            self.timeouts_seen = Some(t.timeouts);
        }
        // One SEVERE per stall episode: the capture loop reports the same unfetched frame after
        // every slice, and an outage is not shortened by halving again.
        let severe_stall = !self.ack && stall.is_some_and(|w| w >= SEVERE_STALL_US);
        let severe = severe_stall && !self.severe_episode;
        if severe {
            self.severe_episode = true;
        }
        let receiver = self.receiver_limited(now, t_lo)
            || self.fresh_fb(now).is_some_and(|f| {
                f.viewer_ms.is_some_and(|v| v >= FB_RECEIVER_MS)
                    && f.q_owd_ms.is_some_and(|q| q < t_lo)
            });
        // OVERUSE: the queue stayed above T_hi for 100 ms, the link is not paused, and the queue
        // grows now or has stood above T_hi for 500 ms (a pause drains faster than that) and
        // is not draining (metered: delivery over 1.05 x send).
        let draining = rates.metered && rates.r_acked > DRAINING_SHARE * rates.r_send;
        let overuse_window = if self.internet {
            INTERNET_OVERUSE_WINDOW_US
        } else {
            OVERUSE_WINDOW_US
        };
        let overuse = !rates.paused
            && self.q_min(now, overuse_window) > t_hi
            && (rates.growing || (self.q_min(now, STANDING_WINDOW_US) > t_hi && !draining));
        let normal = self.is_normal(now, t_lo);
        let silent = !severe && self.lane_silent(now);
        let state = if severe {
            State::Severe
        } else if silent {
            State::Hold
        } else if receiver {
            State::Receiver
        } else if overuse {
            State::Overuse
        } else if normal {
            State::Normal
        } else {
            State::Hold
        };
        self.state = state;
        self.counters.states[state.index()] += 1;
        if matches!(state, State::Overuse | State::Severe) {
            self.last_overuse_at = Some(now);
        }
        if state == State::Normal {
            self.normal_since.get_or_insert(now);
        } else {
            self.normal_since = None;
        }
        self.last_q = q;
        self.last_rates = rates;
        if self.ineligible().is_some() {
            return None;
        }
        if silent {
            self.counters.silence_holds += 1;
            return None;
        }
        let (Some(target), Some(ctx)) = (self.target, self.ctx) else {
            return None;
        };
        let floor = ctx.floor_kbps as f64 * self.k;
        let ceil = (ctx.ceil_kbps as f64 * self.k).max(floor);
        // The RTO is judged on what happened after it, never on the outage that caused it.
        let mut rto_acked = 0.0;
        let rto_cut = match self.rto_watch {
            None => false,
            Some((at, base)) => match self.rates_since(now, &base, RTO_JUDGE_US) {
                Some((s, a)) if !rates.paused => {
                    self.rto_watch = None;
                    if s > 0.0 && a < RTO_SHORTFALL * s {
                        rto_acked = a;
                        true
                    } else {
                        self.counters.rto_ignored += 1;
                        false
                    }
                }
                _ if now > at + RTO_WATCH_US => {
                    self.rto_watch = None;
                    self.counters.rto_ignored += 1;
                    false
                }
                _ => false,
            },
        };
        let fb_loss = self.fresh_fb(now).and_then(|f| f.loss).unwrap_or(0.0);
        let loss_cut = fb_loss > self.tune.fb_loss_high
            && self
                .last_loss_cut_at
                .map_or(true, |t| now >= t + FB_LOSS_SPACING_US);
        // b26c: the latency guard (internet viewers only). b26c review: only a queue that is
        // still up now (200 ms minimum) and not draining, not while the content leaves the rate
        // unused, not within 1 s of a receiver-limited moment, a SEVERE cut or a pause, and at most
        // INTERNET_GUARD_MAX_CUTS per episode.
        let med = if self.internet {
            self.q_median_1s(now)
        } else {
            None
        };
        // The moment of SEVERE, not `severe_episode`: on a live lane that flag is only cleared by
        // a TCP write, so it would keep the guard off for the rest of the connection.
        // b26d: also while a SEVERE stall episode is open on a stall-driven (TCP) evaluation;
        // live-lane evaluations pass no stall, so the lane is not held off by the flag.
        if receiver || severe || rates.paused || (self.severe_episode && stall.is_some()) {
            self.guard_quiet_until = self.guard_quiet_until.max(now + INTERNET_GUARD_WINDOW_US);
        }
        // The queue now: the minimum of the evaluation samples over the last 200 ms.
        let q_min_eval = self
            .qs_eval
            .iter()
            .rev()
            .take_while(|s| s.0 + 200_000 > now)
            .map(|s| s.1 as f64)
            .fold(f64::INFINITY, f64::min);
        if med.is_some_and(|m| m <= self.increase_q_max()) {
            self.guard_cuts = 0;
        }
        let guard = self.internet
            && !receiver
            && !rates.paused
            && !draining
            && now >= self.guard_quiet_until
            && self.guard_cuts < self.tune.internet_guard_max_cuts
            && q_min_eval.is_finite()
            && q_min_eval > self.tune.internet_guard_q_ms
            && self
                .target
                .is_some_and(|t| !self.content_limited(self.applied_kbps(t), now))
            && med.is_some_and(|m| m > self.tune.internet_guard_q_ms);
        let kind = if severe {
            Some(Kind::Severe)
        } else if (overuse || guard) && !receiver {
            Some(Kind::Cut)
        } else if rto_cut && !receiver {
            Some(Kind::Rto)
        } else if loss_cut {
            Some(Kind::Loss)
        } else {
            None
        };
        let srtt_us = self.fresh_tcp(now).map(|t| t.rtt_us as u64).unwrap_or(0);
        if let Some(kind) = kind {
            // b30 `a`: never a cut (SEVERE aside) while the 1 s send rate is under half the
            // applied rate: the content, not the link, leaves it unused.
            if self.a_on()
                && kind != Kind::Severe
                && self.r_send_1s.min(self.send_rate_1s(now))
                    < APPLIM_NO_CUT_SHARE * self.applied_kbps(target)
            {
                self.counters.applim_held += 1;
                self.counters.cut_reason = "app_lim";
                self.counters.cut_base_kbps =
                    Some(self.applied_kbps(target) / self.k.max(K_MIN));
                return None;
            }
            // b26c: a guard cut waits only for its own spacing, not the post-cut hold.
            let guard_cut = guard && kind == Kind::Cut;
            if guard_cut {
                if self
                    .last_cut_at
                    .is_some_and(|c| now < c + INTERNET_GUARD_SPACING_US)
                {
                    self.counters.held += 1;
                    return None;
                }
            } else if now < self.hold_until {
                self.counters.held += 1;
                return None;
            }
            // b26: an internet delay cut starts from the rate applied now, not the target.
            let target = if self.internet && kind == Kind::Cut {
                self.applied_kbps(target)
            } else {
                target
            };
            let base_kbps = target / self.k.max(K_MIN);
            if self.internet && kind == Kind::Cut && !guard_cut {
                // b26: a delay cut while the content leaves the rate unused changes nothing on
                // the wire (hold), and one queue episode is cut at most once per 3 s.
                let why = if self.content_limited(target, now) {
                    Some("app_lim")
                } else if self
                    .last_cut_at
                    .is_some_and(|c| now < c + self.tune.internet_cut_spacing_us)
                {
                    self.counters.held += 1;
                    Some("spacing")
                } else {
                    None
                };
                if let Some(why) = why {
                    self.counters.cut_reason = why;
                    self.counters.cut_base_kbps = Some(base_kbps);
                    return None;
                }
            }
            let tn = self.tune;
            let to = match kind {
                Kind::Severe => 0.5 * target,
                Kind::Rto => (tn.beta * rto_acked).max(0.5 * target),
                Kind::Loss => (1.0 - 0.5 * fb_loss.min(1.0)) * target,
                // b26c: the latency guard, -22 % of the applied rate.
                Kind::Cut if guard_cut => tn.internet_guard_step * target,
                // b30 `o`: 0.85 x the lane's receive rate, not under 1500 kbps.
                Kind::Cut if self.o_on() => {
                    match self
                        .fresh_owd_recv(now)
                        .or((rates.r_acked > 0.0).then_some(rates.r_acked))
                    {
                        Some(r) => (OWD_CUT_SHARE * r).max(OWD_CUT_FLOOR_KBPS),
                        None => tn.internet_cut_step * target,
                    }
                }
                // b26: at most -15 % of the applied rate.
                Kind::Cut if self.internet => (tn.internet_cut_step * target.min(rates.r_acked))
                    .max(tn.internet_cut_step * target),
                _ => (tn.overuse_step * target)
                    .min(tn.beta * rates.r_acked)
                    .max(0.5 * target),
            }
            .max(floor);
            if to > target * (1.0 - MIN_CHANGE) {
                self.counters.floor += 1;
                return None;
            }
            if kind == Kind::Loss {
                self.last_loss_cut_at = Some(now);
            }
            // b26: an internet viewer's content-limited delivery says nothing about the link.
            let c_unused = self.internet && self.content_limited(target, now);
            if !matches!(kind, Kind::Severe | Kind::Loss) && rates.r_acked > 0.0 && !c_unused {
                let mut c = self.ceiling_c.map_or(rates.r_acked, |c| {
                    (1.0 - CEILING_EWMA) * c + CEILING_EWMA * rates.r_acked
                });
                if self
                    .c_reached_at
                    .is_some_and(|t| now.saturating_sub(t) < CEILING_RECUR_US)
                {
                    c *= 0.9;
                }
                self.ceiling_c = Some(c);
                self.c_reached_at = None;
                self.c_learned_at = Some(now);
            }
            self.counters.cut_reason = match kind {
                Kind::Cut if guard_cut => "guard",
                Kind::Cut => "overuse",
                _ => kind.name(),
            };
            self.counters.cut_base_kbps = Some(base_kbps);
            self.restore = Some(self.restore.map_or(target, |r| r.max(target)));
            self.target = Some(to);
            self.hold_until = now + HOLD_MIN_US.max(2 * srtt_us);
            self.last_inc = now;
            self.normal_since = None;
            self.last_cut_at = Some(now);
            if guard_cut {
                self.guard_cuts = self.guard_cuts.saturating_add(1);
            }
            // An RTO being watched belongs to the episode this cut covers.
            self.rto_watch = None;
            let react_ms = self
                .onset
                .take()
                .map(|o| now.saturating_sub(o) as f64 / 1000.0)
                .unwrap_or(0.0);
            let false_cut = rates
                .metered
                .then(|| rates.r_send > 0.0 && rates.r_acked >= DELIVERY_SHORTFALL * rates.r_send);
            match kind {
                Kind::Severe => self.counters.severe += 1,
                Kind::Rto => self.counters.rto_cuts += 1,
                Kind::Loss => self.counters.loss_cuts += 1,
                _ => self.counters.cuts += 1,
            }
            if false_cut == Some(true) {
                self.counters.false_cuts += 1;
            }
            self.counters.react_max_ms = self.counters.react_max_ms.max(react_ms);
            return Some(self.decision(kind, now, target, to, q, rates, react_ms, false_cut));
        }
        if self.internet {
            return self.internet_increase(now, state, target, ceil, fb_loss, q, rates);
        }
        let (increase_after, inc_ceil) = if self.app_limited {
            let c = match (self.restore, self.frames_1s > 0) {
                (Some(r), true) => r.min(self.ceiling_c.unwrap_or(r)).min(ceil),
                _ => 0.0,
            };
            (APP_LIMITED_INCREASE_AFTER_US, c)
        } else {
            (INCREASE_AFTER_US, ceil)
        };
        if state == State::Normal
            && fb_loss < self.tune.fb_loss_low
            && now >= self.hold_until
            && self
                .normal_since
                .is_some_and(|t| now.saturating_sub(t) >= increase_after)
            && now >= self.last_inc + INCREASE_SPACING_US
            && target < inc_ceil
        {
            let dt = now.saturating_sub(self.last_inc).min(1_000_000) as f64 / 1e6;
            let near = self.ceiling_c.is_some_and(|c| target >= 0.9 * c);
            let to = if near {
                target + ADD_INCREASE_KBPS_PER_S.max(ADD_INCREASE_SHARE_PER_S * target) * dt
            } else {
                target * self.tune.mult_increase_per_s.powf(dt)
            }
            .min(inc_ceil);
            // Only a used target says anything about the ceiling.
            if !self.app_limited {
                if !near && self.ceiling_c.is_some_and(|c| to >= 0.9 * c) {
                    self.c_reached_at = Some(now);
                }
                if self.ceiling_c.is_some_and(|c| to > CEILING_FORGET * c) {
                    // Well past the learned ceiling without an overuse: the link got better.
                    self.ceiling_c = None;
                    self.c_reached_at = None;
                }
            } else {
                self.counters.app_incs += 1;
            }
            if self.restore.is_some_and(|r| to >= r) {
                self.restore = None;
            }
            self.target = Some(to);
            self.last_inc = now;
            self.counters.incs += 1;
            return Some(self.decision(Kind::Increase, now, target, to, q, rates, 0.0, None));
        }
        None
    }

    // b26, internet viewer: recovery does not wait for NORMAL (cellular jitter keeps the queue
    // between the thresholds): x1.08/s up to the ceiling after 3 s without OVERUSE, also while
    // app-limited; near a learned `C` (younger than 10 s) the additive step.
    #[allow(clippy::too_many_arguments)]
    fn internet_increase(
        &mut self,
        now: u64,
        state: State,
        target: f64,
        ceil: f64,
        fb_loss: f64,
        q: f64,
        rates: Rates,
    ) -> Option<Decision> {
        if self
            .c_learned_at
            .is_some_and(|t| now.saturating_sub(t) >= self.tune.internet_c_expire_us)
        {
            self.ceiling_c = None;
            self.c_reached_at = None;
            self.c_learned_at = None;
        }
        let quiet_since = self.last_overuse_at.max(self.last_cut_at).unwrap_or(0);
        if !matches!(state, State::Normal | State::Hold)
            || fb_loss >= self.tune.fb_loss_low
            || now < self.hold_until
            || now < quiet_since + self.tune.internet_increase_after_us
            || now < self.last_inc + INCREASE_SPACING_US
            || target >= ceil
            // b26c: not while the queue is still up.
            || self
                .q_median_1s(now)
                .is_some_and(|m| m > self.increase_q_max())
        {
            return None;
        }
        let dt = now.saturating_sub(self.last_inc).min(1_000_000) as f64 / 1e6;
        let near = self.ceiling_c.is_some_and(|c| target >= 0.9 * c);
        // b30 `o`: 8 %/s below the learned ceiling.
        let mult = if self.o_on() && self.ceiling_c.is_some() {
            OWD_INCREASE_PER_S
        } else {
            self.tune.internet_mult_increase_per_s
        };
        let to = if near {
            target + ADD_INCREASE_KBPS_PER_S.max(ADD_INCREASE_SHARE_PER_S * target) * dt
        } else {
            target * mult.powf(dt)
        }
        .min(ceil);
        if self.app_limited {
            self.counters.app_incs += 1;
        } else if !near && self.ceiling_c.is_some_and(|c| to >= 0.9 * c) {
            self.c_reached_at = Some(now);
        }
        if self.restore.is_some_and(|r| to >= r) {
            self.restore = None;
        }
        self.target = Some(to);
        self.last_inc = now;
        self.counters.incs += 1;
        Some(self.decision(Kind::Increase, now, target, to, q, rates, 0.0, None))
    }

    #[allow(clippy::too_many_arguments)]
    fn decision(
        &self,
        kind: Kind,
        now: u64,
        from: f64,
        to: f64,
        q: f64,
        rates: Rates,
        react_ms: f64,
        false_cut: Option<bool>,
    ) -> Decision {
        Decision {
            kind,
            at_us: now,
            from_kbps: from,
            to_kbps: to,
            set_kbps: to / self.k.max(K_MIN),
            q_ms: q,
            t_hi_ms: self.t_hi,
            r_send: rates.r_send,
            r_acked: rates.r_acked,
            react_ms,
            false_cut,
            metered: rates.metered,
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Per-connection wrapper: the estimator shared by the connection task, its writer task and the
// capture threads, and its log lines.

// Connections whose estimator is on (created on, and not turned off by the option since); the
// capture loop's wait keeps its 300 ms slices and makes no stall reports while 0.
static LIVE: AtomicUsize = AtomicUsize::new(0);
// At most one `FASTABR` decision line per connection in this period.
const DECISION_LOG_INTERVAL: Duration = Duration::from_secs(2);

lazy_static::lazy_static! {
    static ref REGISTRY: Mutex<HashMap<i32, Weak<ConnFastAbr>>> = Default::default();
}

/// enable-fast-abr-shadow: on unless "N" on Windows (where the TCP meter pairs with it); off
/// unless "Y" elsewhere, so other platforms behave as before by default.
pub fn shadow_option() -> bool {
    let v = crate::udp_video::opt::get(keys::OPTION_ENABLE_FAST_ABR_SHADOW);
    if cfg!(windows) {
        v != "N"
    } else {
        v == "Y"
    }
}

/// enable-fast-abr: "Y" live for every connection (roadmap M16); empty or "auto" (b23
/// default) live per connection while its `auto_gate` holds; anything else off.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LiveMode {
    Off,
    On,
    Auto,
}

impl LiveMode {
    pub fn from_option(v: &str) -> Self {
        match v.trim() {
            "Y" => LiveMode::On,
            "" | "auto" => LiveMode::Auto,
            _ => LiveMode::Off,
        }
    }

    /// Whether a connection whose auto gate is `gate` is live.
    pub fn live(self, gate: bool) -> bool {
        match self {
            LiveMode::On => true,
            LiveMode::Off => false,
            LiveMode::Auto => gate,
        }
    }
}

pub fn live_mode() -> LiveMode {
    LiveMode::from_option(&crate::udp_video::opt::get(keys::OPTION_ENABLE_FAST_ABR))
}

/// b23, enable-fast-abr=auto: live for a connection while the viewer is on the internet, sends
/// per-frame feedback, and the host's pointer is captured by a game or was released less than
/// 120 s ago. One display is the estimator's own eligibility rule ("displays").
pub fn auto_gate(internet: bool, feedback: bool, game: bool) -> bool {
    internet && feedback && game
}

/// b27: `auto_gate`, also open without a game while a live UDP lane carries the video (all
/// three b26c stops ran with the legacy controller raising the rate into overuse).
pub fn auto_gate_lane(internet: bool, feedback: bool, game: bool, lane_live: bool) -> bool {
    auto_gate(internet, feedback, game || lane_live)
}

/// b27: the ratio a new live lane starts the stream at after a TCP fallback: `last` (the fast
/// ABR's rate when the last lane stopped) within `[min, max]` (the floor, the latest quality
/// with the WAN cap); None when the stream is already within `MIN_CHANGE` of it.
pub fn lane_restart_ratio(last: f32, now: f32, min: f32, max: f32) -> Option<f32> {
    let to = last.clamp(min, max.max(min));
    ((to - now).abs() > MIN_CHANGE as f32 * now).then_some(to)
}

/// b27: the stream's configured kbps while connection `id`'s fast ABR drives it (live, on, its
/// target registered with the stream), read when its live lane stops; None otherwise.
pub fn lane_stop_kbps(id: i32) -> Option<(u32, u32)> {
    let c = REGISTRY.lock().ok()?.get(&id).and_then(|w| w.upgrade())?;
    if !c.drives() {
        return None;
    }
    let qos = super::super::video_service::VIDEO_QOS.lock().ok()?;
    qos.users.get(&id).and_then(|u| u.fast_ratio)?;
    let kbps = qos
        .kbps_at(qos.ratio)
        .map(|k| k.round() as u32)
        .filter(|k| *k > 0)?;
    // b27 review: with the quality epoch, so a quality chosen while on TCP wins.
    Some((kbps, qos.fast_epoch))
}

/// b27: a new live lane after a TCP fallback: the stream back at `kbps` (from `lane_stop_kbps`)
/// instead of where the TestDelay loop took it on TCP, under the same conditions as a fast
/// report (`VideoQoS::on_fast`). Returns the ratio change.
pub fn lane_restart(id: i32, kbps: u32, epoch: u32) -> Option<(f32, f32)> {
    let mut qos = super::super::video_service::VIDEO_QOS.lock().ok()?;
    if !qos.in_vbr_state()
        || qos.displays.len() != 1
        || epoch != qos.fast_epoch
        || !qos.users.get(&id).is_some_and(|u| u.counts())
    {
        return None;
    }
    let last = qos.ratio_for_kbps(kbps as f64)?;
    let min = qos.min_ratio();
    // b27 review: never above another counting viewer's fast target (as `fast_increase`).
    let lowest = qos
        .users
        .iter()
        .filter(|(uid, u)| **uid != id && u.counts())
        .filter_map(|(_, u)| u.fast_ratio)
        .fold(f32::INFINITY, f32::min);
    let max = (qos.latest_quality().ratio() * super::MAX_BR_MULTIPLE)
        .min(lowest)
        .max(min);
    let from = qos.ratio;
    let to = lane_restart_ratio(last, from, min, max)?;
    let now = qos.now();
    qos.ratio = to;
    qos.fast_change_at = Some(now);
    Some((from, to))
}

// b23: the host pointer captured by a game now, and when it was last released (the cursor
// service reports changes, Windows only).
static POINTER_CAPTURED: AtomicBool = AtomicBool::new(false);
static POINTER_RELEASED_AT: Mutex<Option<Instant>> = Mutex::new(None);
/// b23: the game counts as active this long after the pointer was released (as the viewer's
/// playout policy).
pub const GAME_HOLD: Duration = Duration::from_secs(120);

/// b23: the host pointer is captured (`true`) by a game or not, at every cursor poll.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn on_pointer_captured(captured: bool) {
    if !captured && POINTER_CAPTURED.load(Ordering::Relaxed) {
        if let Ok(mut at) = POINTER_RELEASED_AT.lock() {
            *at = Some(Instant::now());
        }
    }
    POINTER_CAPTURED.store(captured, Ordering::Relaxed);
}

/// b23: a game holds the host pointer, or released it less than `GAME_HOLD` ago.
pub fn pointer_game_active() -> bool {
    POINTER_CAPTURED.load(Ordering::Relaxed)
        || POINTER_RELEASED_AT
            .lock()
            .ok()
            .and_then(|at| *at)
            .is_some_and(|at| at.elapsed() < GAME_HOLD)
}

/// Whether a connection runs an estimator at all: shadow or live. `auto` counts on Windows
/// only, the one platform with per-frame feedback (elsewhere it never goes live).
pub fn enabled() -> bool {
    match live_mode() {
        LiveMode::On => true,
        LiveMode::Auto if cfg!(windows) => true,
        _ => shadow_option(),
    }
}

/// The capture loop's wait slice while any connection runs an estimator: 2 frame periods,
/// 20..300 ms, so a stall is reported at frame granularity. None: keep the 300 ms slice.
pub fn stall_slice(spf: Duration) -> Option<Duration> {
    if LIVE.load(Ordering::Relaxed) == 0 {
        return None;
    }
    Some(slice_for(spf))
}

fn slice_for(spf: Duration) -> Duration {
    (spf * 2).clamp(Duration::from_millis(20), Duration::from_millis(300))
}

/// A wait longer than this is reported to the estimators of the connections that did not take
/// the frame: max(3 frame periods, 50 ms).
pub fn stall_threshold(spf: Duration) -> Duration {
    (spf * 3).max(Duration::from_millis(50))
}

/// From the capture loop: these connections have not taken the current frame for `waited`.
pub fn on_send_stall(ids: impl Iterator<Item = i32>, waited: Duration) {
    let conns: Vec<Arc<ConnFastAbr>> = {
        let Ok(reg) = REGISTRY.lock() else {
            return;
        };
        ids.filter_map(|id| reg.get(&id).and_then(|w| w.upgrade()))
            .collect()
    };
    for c in conns {
        c.on_stall(waited);
    }
}

struct LogState {
    latency_log: bool,
    // Live: what the stream did with the last report ("on", or why it is not driven).
    live_state: &'static str,
    window_start: Instant,
    q: crate::client::latency::Samples,
    last_line: Option<Instant>,
    skipped: u32,
}

struct Inner {
    est: FastEstimator,
    log: LogState,
    // b30 harness: flags given by `set_flags` instead of the options.
    flags_fixed: Option<AbrFlags>,
    #[cfg(windows)]
    tcp: Option<Arc<crate::platform::windows_qos::HostSocket>>,
}

/// One connection's estimator, shadow or live.
pub struct ConnFastAbr {
    id: i32,
    epoch: Instant,
    on: AtomicBool,
    // enable-fast-abr=Y: decisions go to `VideoQoS::on_fast`. Flipped by the 1 s timer only.
    live: AtomicBool,
    // b23, enable-fast-abr=auto: the connection's `auto_gate`, set by its 1 s timer.
    gate: AtomicBool,
    // b23: shared with the connection's live UDP lanes (ACK excess in, `fast_live` out).
    signal: std::sync::OnceLock<Arc<crate::udp_video::host::LaneSignal>>,
    inner: Mutex<Inner>,
}

impl ConnFastAbr {
    pub fn new(id: i32, ack: bool) -> Arc<Self> {
        let live = live_mode().live(false);
        // Harness seam: `video-fast-tune` (unset in the product: the constants).
        let tune = FastTune::from_option();
        let c = Arc::new(Self {
            id,
            epoch: Instant::now(),
            on: AtomicBool::new(true),
            live: AtomicBool::new(live),
            gate: AtomicBool::new(false),
            signal: std::sync::OnceLock::new(),
            inner: Mutex::new(Inner {
                est: FastEstimator::with_tune(ack, tune),
                log: LogState {
                    latency_log: latency_log_enabled(),
                    live_state: "-",
                    window_start: Instant::now(),
                    q: Default::default(),
                    last_line: None,
                    skipped: 0,
                },
                flags_fixed: None,
                #[cfg(windows)]
                tcp: None,
            }),
        });
        if let Ok(mut reg) = REGISTRY.lock() {
            reg.insert(id, Arc::downgrade(&c));
        }
        LIVE.fetch_add(1, Ordering::Relaxed);
        log::info!("FASTABR {} conn={} ack={}", mode_name(live), id, ack as u8);
        if tune != FastTune::default() {
            log::info!("FASTABR {} conn={} tune {:?}", mode_name(live), id, tune);
        }
        c
    }

    fn mode(&self) -> &'static str {
        mode_name(self.live.load(Ordering::Relaxed))
    }

    /// b23: the connection's lane signal (its live lanes' ACK excess; whether this estimator is
    /// live, for the lane's QoS sample).
    pub fn set_lane_signal(&self, signal: Arc<crate::udp_video::host::LaneSignal>) {
        let _ = self.signal.set(signal);
    }

    /// b23, enable-fast-abr=auto: whether this connection's `auto_gate` holds now (the 1 s
    /// timer, before `on_second`).
    pub fn set_auto_gate(&self, gate: bool) {
        self.gate.store(gate, Ordering::Relaxed);
    }

    // b23: the lane's newest ACK excess into the estimator (read, never called back into).
    fn feed_lane(&self, inner: &mut Inner) {
        if let Some((excess_us, at)) = self.signal.get().and_then(|s| s.rtt_excess()) {
            inner
                .est
                .on_lane_rtt(self.us(at), excess_us as f64 / 1000.0);
        }
        if let Some(at) = self.signal.get().and_then(|s| s.win_hold()) {
            inner.est.on_lane_hold(self.us(at));
        }
        // b30 `o`: the lane's one-way delay excess and receive rate (always read; the
        // estimator uses them only with `o` on an internet viewer).
        if let Some((excess_us, at, recv)) = self.signal.get().and_then(|s| lane_owd(s)) {
            inner.est.on_lane_owd(
                self.us(at),
                excess_us as f64 / 1000.0,
                recv.map(|r| r as f64),
            );
        }
    }

    /// b30 harness seam: the flags the once-a-second evaluation reads from the options
    /// (`abr_flags`), given instead; None reads the options again.
    #[allow(dead_code)] // tests and the lane simulator
    pub fn set_flags(&self, flags: Option<AbrFlags>) {
        if let Ok(mut inner) = self.inner.lock() {
            inner.flags_fixed = flags;
            if let Some(f) = flags {
                inner.est.set_flags(f);
            }
        }
    }

    /// The TCP meter of the session socket (metered sockets only).
    #[cfg(windows)]
    pub fn set_tcp(&self, socket: Arc<crate::platform::windows_qos::HostSocket>) {
        socket.set_fast_active(self.on.load(Ordering::Relaxed));
        if let Ok(mut inner) = self.inner.lock() {
            inner.tcp = Some(socket);
        }
    }

    fn us(&self, t: Instant) -> u64 {
        t.saturating_duration_since(self.epoch).as_micros() as u64
    }

    /// A video frame was taken off the queue; its write starts now.
    pub fn on_dequeue(&self, msg: &Message, queued_at: Instant) {
        if !self.on.load(Ordering::Relaxed) {
            return;
        }
        let Some(frames) = super::super::latency_stats::encoded_frames(msg) else {
            return;
        };
        let bytes: usize = frames.iter().map(|f| f.data.len()).sum();
        let now = Instant::now();
        if let Ok(mut inner) = self.inner.lock() {
            inner
                .est
                .on_write_begin(self.us(queued_at), self.us(now), bytes as u32);
        }
    }

    /// b23 (`tcp-video-pace`): the frame just dequeued is written paced, in about `expected`.
    pub fn on_pace(&self, expected: Duration) {
        if !self.on.load(Ordering::Relaxed) {
            return;
        }
        if let Ok(mut inner) = self.inner.lock() {
            inner.est.on_pace(expected.as_micros() as u64);
        }
    }

    /// b23: the paced write waited `waited` for the pacer in all (before `on_sent`).
    pub fn on_paced(&self, waited: Duration) {
        if !self.on.load(Ordering::Relaxed) {
            return;
        }
        if let Ok(mut inner) = self.inner.lock() {
            inner.est.on_paced(waited.as_micros() as u64);
        }
    }

    /// A live UDP lane took a video frame off TCP now (no TCP write follows).
    pub fn on_lane(&self, msg: &Message) {
        if !self.on.load(Ordering::Relaxed) {
            return;
        }
        let Some(base::message_proto::message::Union::VideoFrame(vf)) = &msg.union else {
            return;
        };
        let bytes: usize = super::super::latency_stats::encoded_frames(msg)
            .map(|f| f.iter().map(|f| f.data.len()).sum())
            .unwrap_or(0);
        let now = Instant::now();
        if let Ok(mut inner) = self.inner.lock() {
            inner.est.on_lane_frame(self.us(now), bytes as u32, vf.display);
            // b23: the lane's ACK excess is a queue term between feedback batches.
            if self.signal.get().is_some() {
                self.feed_lane(&mut inner);
                let d = inner.est.on_lane_tick(self.us(now));
                self.after_eval(&mut inner, d);
            }
        }
    }

    /// The write of a video frame ended now.
    pub fn on_sent(&self, msg: &Message) {
        if !self.on.load(Ordering::Relaxed) {
            return;
        }
        let Some(base::message_proto::message::Union::VideoFrame(vf)) = &msg.union else {
            return;
        };
        let now = Instant::now();
        let Ok(mut inner) = self.inner.lock() else {
            return;
        };
        #[cfg(windows)]
        self.feed_tcp(&mut inner);
        self.feed_lane(&mut inner);
        let d = inner.est.on_write_end(self.us(now), vf.display);
        self.after_eval(&mut inner, d);
    }

    /// One per-frame feedback batch of the viewer (M23), from the connection task.
    pub fn on_feedback(&self, input: &crate::video_feedback::host::FeedbackInput) {
        if !self.on.load(Ordering::Relaxed) {
            return;
        }
        let Ok(mut inner) = self.inner.lock() else {
            return;
        };
        #[cfg(windows)]
        self.feed_tcp(&mut inner);
        self.feed_lane(&mut inner);
        if let Some(loss) = input.loss {
            super::ladder::note_loss(loss);
        }
        let sample = FeedbackSample {
            at_us: self.us(input.at),
            q_owd_ms: input.q_owd_ms,
            overuse: input.usage == crate::video_feedback::host::Usage::Overuse,
            recv_kbps: input.recv_kbps,
            viewer_ms: input.viewer_ms,
            loss: input.loss,
        };
        let d = inner.est.on_feedback(sample);
        self.after_eval(&mut inner, d);
    }

    /// Live and on: this estimator sets the stream's bitrate, so the feedback's `LegacyQos`
    /// path steps aside (no double count of the same delay in `video_qos`).
    pub fn drives(&self) -> bool {
        self.on.load(Ordering::Relaxed) && self.live.load(Ordering::Relaxed)
    }

    fn on_stall(&self, waited: Duration) {
        if !self.on.load(Ordering::Relaxed) {
            return;
        }
        let now = Instant::now();
        let Ok(mut inner) = self.inner.lock() else {
            return;
        };
        #[cfg(windows)]
        self.feed_tcp(&mut inner);
        self.feed_lane(&mut inner);
        let d = inner.est.on_stall(self.us(now), waited.as_micros() as u64);
        self.after_eval(&mut inner, d);
    }

    /// From the connection's 1 s timer: the options, the encoder context, the report to the
    /// stream (live), the report window.
    pub fn on_second(&self) {
        let mode = live_mode();
        let gate = self.gate.load(Ordering::Relaxed);
        let live = mode.live(gate);
        // auto: the estimator keeps running in shadow while the gate is closed, so it has a
        // target when the gate opens.
        let on = live || shadow_option() || (mode == LiveMode::Auto && cfg!(windows));
        if self.on.swap(on, Ordering::Relaxed) != on {
            // Only this timer flips `on`; `Drop` reads it to undo this connection's share.
            if on {
                LIVE.fetch_add(1, Ordering::Relaxed);
            } else {
                LIVE.fetch_sub(1, Ordering::Relaxed);
            }
            log::info!(
                "FASTABR {} conn={} {}",
                mode_name(live),
                self.id,
                if on { "on" } else { "off" }
            );
        }
        let was_live = self.live.swap(live, Ordering::Relaxed);
        if was_live != live && on {
            log::info!(
                "FASTABR {} conn={} mode{}",
                mode_name(live),
                self.id,
                if mode == LiveMode::Auto {
                    // Hand-back (live -> shadow): the ratio stays where it is, the TestDelay
                    // loop and the lane's QoS sample take over again.
                    format!(" live=auto gate={}", gate as u8)
                } else {
                    String::new()
                }
            );
        }
        if let Some(s) = self.signal.get().filter(|_| !(live && on)) {
            s.set_fast_live(false);
        }
        let Ok(mut inner) = self.inner.lock() else {
            return;
        };
        #[cfg(windows)]
        if let Some(t) = inner.tcp.as_ref() {
            t.set_fast_active(on);
        }
        if !on {
            if was_live {
                // Hand the bitrate back: this connection no longer bounds the stream.
                self.push(&mut inner, None);
            }
            return;
        }
        let now = Instant::now();
        #[cfg(windows)]
        self.feed_tcp(&mut inner);
        self.feed_lane(&mut inner);
        let ctx = super::super::video_service::VIDEO_QOS
            .lock()
            .unwrap()
            .fast_context(self.id, live);
        // b26: the connection classified the viewer as internet at login (`user_wan`).
        let internet = super::super::video_service::VIDEO_QOS
            .lock()
            .unwrap()
            .users
            .get(&self.id)
            .is_some_and(|u| u.wan.is_some());
        inner.est.set_internet(internet);
        self.second_locked(&mut inner, now, ctx, live, was_live);
    }

    /// Harness seam (lane simulator): `on_second` with the encoder context `ctx` given instead
    /// of read from `VIDEO_QOS`, and no option re-read (the mode is what `on_second` last set,
    /// or the creation's). Runs the same once-a-second evaluation, report to the stream and log
    /// window as `on_second`, and returns the report the stream got (`set_kbps` None while not
    /// live). The internet rules follow `set_internet`.
    #[allow(dead_code)] // tests and the lane simulator
    pub fn on_second_with(&self, now: Instant, ctx: Context) -> Report {
        let none = Report {
            epoch: ctx.epoch,
            set_kbps: None,
            step: None,
        };
        if !self.on.load(Ordering::Relaxed) {
            return none;
        }
        let live = self.live.load(Ordering::Relaxed);
        let Ok(mut inner) = self.inner.lock() else {
            return none;
        };
        self.feed_lane(&mut inner);
        self.second_locked(&mut inner, now, ctx, live, live);
        let mut report = inner.est.report(None);
        if !live {
            report.set_kbps = None;
            report.step = None;
        }
        report
    }

    /// Harness seam: the viewer is on an internet address (`on_second` takes it from
    /// `VIDEO_QOS` instead).
    #[allow(dead_code)] // tests and the lane simulator
    pub fn set_internet(&self, on: bool) {
        if let Ok(mut inner) = self.inner.lock() {
            inner.est.set_internet(on);
        }
    }

    // The once-a-second evaluation with the inner lock held: `on_second` after its option and
    // context reads, and `on_second_with`.
    fn second_locked(
        &self,
        inner: &mut Inner,
        now: Instant,
        ctx: Context,
        live: bool,
        was_live: bool,
    ) {
        // b30: the flags of the profile in effect, through the options (`opt`), once a second.
        let flags = inner.flags_fixed.unwrap_or_else(|| abr_flags(self.id));
        inner.est.set_flags(flags);
        let d = inner.est.on_second(self.us(now), ctx);
        self.after_eval(inner, d);
        // b23: the lane leaves its ACK excess and loss penalty to this estimator only while it
        // really sets the bitrate.
        if let Some(s) = self.signal.get() {
            s.set_fast_live(live && inner.est.ineligible().is_none());
        }
        if live || was_live {
            // Once a second, decision or not: registers this connection's target with the
            // stream, or drops it (shadow again, not eligible).
            self.push(inner, None);
        }
        if inner.log.window_start.elapsed() >= crate::client::latency::REPORT_INTERVAL {
            if inner.log.latency_log {
                self.log_window(inner, ctx);
            }
            inner.est.counters = Counters::default();
            inner.log.q.clear();
            inner.log.window_start = Instant::now();
            inner.log.latency_log = latency_log_enabled();
        }
    }

    #[cfg(windows)]
    fn feed_tcp(&self, inner: &mut Inner) {
        let Some(s) = inner.tcp.as_ref().and_then(|t| t.snapshot()) else {
            return;
        };
        let input = TcpInput {
            at_us: self.us(s.at),
            app_bytes: s.app_bytes,
            unique_out: s.unique_out,
            in_flight: s.in_flight,
            rtt_us: s.rtt_us,
            min_rtt_us: s.min_rtt_us,
            timeouts: s.timeouts,
            lim_rwin_ms: s.lim_rwin_ms,
        };
        inner.est.on_tcp(input);
    }

    // Live: hands the estimator's target, and decision `d` if any, to the stream. Called with
    // the inner lock held, so one connection's reports reach the stream in order (lock order:
    // this connection's inner, then VIDEO_QOS; VideoQoS never calls back into an estimator).
    fn push(&self, inner: &mut Inner, d: Option<&Decision>) -> Option<Applied> {
        let mut report = inner.est.report(d);
        if !self.live.load(Ordering::Relaxed) || !self.on.load(Ordering::Relaxed) {
            // The context may still say live: the option changed after it was read.
            report.set_kbps = None;
            report.step = None;
        }
        let applied = super::super::video_service::VIDEO_QOS
            .lock()
            .unwrap()
            .on_fast(self.id, report);
        inner.log.live_state = match applied {
            Applied::Refused(why) if report.step.is_none() => why,
            _ if report.set_kbps.is_none() => inner.est.ineligible().unwrap_or("off"),
            _ => "on",
        };
        if report.step.is_some() {
            match applied {
                Applied::Ratio { .. } => inner.est.counters.applied += 1,
                _ => inner.est.counters.refused += 1,
            }
        }
        report.step.map(|_| applied)
    }

    fn after_eval(&self, inner: &mut Inner, d: Option<Decision>) {
        if matches!(inner.est.state(), State::Overuse | State::Severe) {
            super::ladder::note_congested();
        }
        if inner.log.latency_log {
            let q = inner.est.last_q();
            inner.log.q.push(Duration::from_micros((q * 1000.0) as u64));
        }
        let Some(d) = d else {
            return;
        };
        let applied = if self.live.load(Ordering::Relaxed) {
            self.push(inner, Some(&d))
        } else {
            None
        };
        if d.kind == Kind::Increase {
            return;
        }
        let now = Instant::now();
        if inner
            .log
            .last_line
            .is_some_and(|t| now.saturating_duration_since(t) < DECISION_LOG_INTERVAL)
        {
            inner.log.skipped += 1;
            return;
        }
        let skipped = std::mem::take(&mut inner.log.skipped);
        inner.log.last_line = Some(now);
        log::info!(
            "FASTABR {} conn={} kind={} from_kbps={:.0} to_kbps={:.0} would_set_kbps={:.0} k={:.2} q_ms={:.1} t_hi_ms={:.0} r_send={:.0} r_acked={:.0} react_ms={:.0} fc={} meter={} skipped={}{}",
            self.mode(),
            self.id,
            d.kind.name(),
            d.from_kbps,
            d.to_kbps,
            d.set_kbps,
            inner.est.k(),
            d.q_ms,
            d.t_hi_ms,
            d.r_send,
            d.r_acked,
            d.react_ms,
            match d.false_cut {
                Some(true) => "1",
                Some(false) => "0",
                None => "-",
            },
            d.metered as u8,
            skipped,
            match applied {
                None => String::new(),
                Some(Applied::Ratio { from, to }) => format!(" ratio={:.3}->{:.3}", from, to),
                Some(Applied::Kept) => " ratio=kept".to_owned(),
                Some(Applied::Refused(why)) => format!(" refused={}", why),
            },
        );
    }

    fn log_window(&self, inner: &Inner, ctx: Context) {
        let e = &inner.est;
        let c = &e.counters;
        let (r_send, r_acked) = e.last_rates();
        let target = e.target();
        log::info!(
            "LATENCY fast conn={} mode={} opt={} gate={} live={} elig={} state={} meter={} ack={} k={:.2} set_kbps={} stream_kbps={} target_kbps={} would_set_kbps={} floor_kbps={} ceil_kbps={} c_kbps={} r_send_1s={:.0} r_send={:.0} r_acked={:.0} app_lim={} q={} q_rtt={} t_hi_ms={:.0} st={}/{}/{}/{}/{} cuts={} severe={} rto={} rto_ign={} incs={} app_incs={} held={} hold_silence={} floor={} fc={} stalls={} react_max_ms={:.0} k_rej={} applied={} refused={} resync={} fps_cap={}/{} fb={} loss_cuts={} pace_stall_ign={} cut_reason={} base_kbps={} t_hi_src={} abr={} applim_held={} restores={} q_owd1={} {}{}",
            self.id,
            self.mode(),
            match live_mode() {
                LiveMode::On => "Y",
                LiveMode::Off => "N",
                LiveMode::Auto => "auto",
            },
            self.gate.load(Ordering::Relaxed) as u8,
            inner.log.live_state,
            e.ineligible().unwrap_or("yes"),
            e.state().letter(),
            e.is_metered() as u8,
            e.is_ack() as u8,
            e.k(),
            ctx.configured_kbps,
            ctx.stream_kbps,
            fmt_kbps(target),
            fmt_kbps(target.map(|t| t / e.k().max(K_MIN))),
            ctx.floor_kbps,
            ctx.ceil_kbps,
            fmt_kbps(e.ceiling()),
            e.r_send_1s(),
            r_send,
            r_acked,
            e.app_limited() as u8,
            crate::client::latency::format_summary(inner.log.q.summary()),
            e.lane_rtt_ms()
                .map_or_else(|| "-".to_owned(), |q| format!("{q:.1}")),
            e.t_hi(),
            c.states[0],
            c.states[1],
            c.states[2],
            c.states[3],
            c.states[4],
            c.cuts,
            c.severe,
            c.rto_cuts,
            c.rto_ignored,
            c.incs,
            c.app_incs,
            c.held,
            c.silence_holds,
            c.floor,
            c.false_cuts,
            c.stalls,
            c.react_max_ms,
            c.k_rejected,
            c.applied,
            c.refused,
            c.resync,
            fmt_fps(ctx.custom_fps),
            fmt_fps(ctx.auto_fps),
            c.feedback,
            c.loss_cuts,
            c.pace_stalls,
            if c.cut_reason.is_empty() {
                "-"
            } else {
                c.cut_reason
            },
            fmt_kbps(c.cut_base_kbps),
            e.t_hi_src(),
            // b30: the area-5 flags in effect, and what `a` did.
            e.flags().letters(),
            c.applim_held,
            c.restores,
            e.lane_owd_ms()
                .map_or_else(|| "-".to_owned(), |q| format!("{q:.1}")),
            // b30 (B30-SPEC 1.1): `prof=A|B flags=<letters> caps=<hex>`, caps active for this
            // connection.
            crate::udp_video::host::log_fields(
                crate::udp_video::host::wan_flags_now(self.id).caps()
            ),
            // Harness: `latency-run-tag`.
            crate::udp_video::opt::run_tag_field(),
        );
    }
}

/// The seam from per-frame feedback (M23) to this estimator: pushed into the connection's
/// `ConnFeedback::sinks` when both exist (docs/UDP-VIDEO.md, "Seam to the fast ABR").
pub struct FastAbrSink(pub Arc<ConnFastAbr>);

impl crate::video_feedback::host::FeedbackSink for FastAbrSink {
    fn on_feedback(&mut self, input: &crate::video_feedback::host::FeedbackInput) {
        self.0.on_feedback(input);
    }

    fn replaces_legacy_qos(&self) -> bool {
        self.0.drives()
    }
}

impl Drop for ConnFastAbr {
    fn drop(&mut self) {
        if let Ok(mut reg) = REGISTRY.lock() {
            if reg
                .get(&self.id)
                .is_some_and(|w| std::ptr::eq(w.as_ptr(), self as *const _))
            {
                reg.remove(&self.id);
            }
        }
        if self.on.load(Ordering::Relaxed) {
            LIVE.fetch_sub(1, Ordering::Relaxed);
        }
        if let Some(s) = self.signal.get() {
            s.set_fast_live(false);
        }
        #[cfg(windows)]
        if let Ok(inner) = self.inner.lock() {
            if let Some(t) = inner.tcp.as_ref() {
                t.set_fast_active(false);
            }
        }
    }
}

// b30 `o`: the lane's one-way delay excess (µs), when it was measured, and the viewer's receive
// rate (kbps, None while 0), from the connection's `LaneSignal` (area 2 publishes them from the
// viewer's `FrameTiming`).
fn lane_owd(signal: &crate::udp_video::host::LaneSignal) -> Option<(u32, Instant, Option<u32>)> {
    let (excess_us, at) = signal.owd_excess()?;
    let recv = signal.recv_rate_kbps();
    Some((excess_us, at, (recv > 0).then_some(recv)))
}

fn mode_name(live: bool) -> &'static str {
    if live {
        "live"
    } else {
        "shadow"
    }
}

fn fmt_fps(v: u32) -> String {
    if v == 0 {
        "-".to_owned()
    } else {
        v.to_string()
    }
}

fn fmt_kbps(v: Option<f64>) -> String {
    v.map(|v| format!("{:.0}", v))
        .unwrap_or_else(|| "-".to_owned())
}

fn latency_log_enabled() -> bool {
    crate::udp_video::opt::get(keys::OPTION_ENABLE_LATENCY_LOG) == "Y"
}

#[cfg(test)]
mod tests;

/// Harness seams (`FastTune`, `on_second_with`).
#[cfg(test)]
mod tune_tests;

/// b30 (area 5): `a` and `o` on an internet viewer's live lane.
#[cfg(test)]
mod b30_tests {
    use super::*;

    const CEIL: f64 = 6000.0;

    fn ctx(stream: f64) -> Context {
        Context {
            configured_kbps: stream as u32,
            fps: 60,
            floor_kbps: 500,
            ceil_kbps: CEIL as u32,
            quality: 0.67,
            vbr: true,
            stream_kbps: stream as u32,
            displays: 1,
            live: true,
            ..Default::default()
        }
    }

    fn est(internet: bool, flags: &str) -> FastEstimator {
        let mut e = FastEstimator::new(false);
        e.set_internet(internet);
        e.set_flags(AbrFlags::parse(flags));
        e
    }

    // What the lane and the viewer report at one 50 ms tick.
    #[derive(Clone, Copy, Default)]
    struct Path {
        // ACK round trip excess, one-way excess (ms), lane receive rate (kbps).
        rtt: Option<f64>,
        owd: Option<f64>,
        recv: Option<f64>,
        // The feedback batch's queue and GCC verdict.
        fb_q: f64,
        overuse: bool,
        // The send window held the capture loop.
        hold: bool,
    }

    fn calm(_: u64) -> Path {
        Path {
            fb_q: 2.0,
            ..Default::default()
        }
    }

    // `secs` of 50 ms ticks: `fps` lane frames a second carrying `sent(stream)` kbps, the
    // lane's signals and a feedback batch every tick, `on_second` every second. With `follow`
    // the stream moves on a decision as `VideoQoS::on_fast` moves it; else it stays.
    #[allow(clippy::too_many_arguments)]
    fn run(
        est: &mut FastEstimator,
        t: &mut u64,
        stream: &mut f64,
        secs: f64,
        fps: u64,
        follow: bool,
        sent: &dyn Fn(f64) -> f64,
        path: &dyn Fn(u64) -> Path,
    ) -> Vec<Decision> {
        let mut out = Vec::new();
        let end = *t + (secs * 1e6) as u64;
        while *t < end {
            *t += 50_000;
            let tick = *t / 50_000;
            let n = tick * fps / 20 - (tick - 1) * fps / 20;
            let kbps = sent(*stream);
            let bytes = (kbps * 1000.0 / 8.0 / fps as f64) as u32;
            for i in 0..n {
                est.on_lane_frame(*t - 1_000 * (n - 1 - i), bytes, 0);
            }
            let p = path(*t);
            if let Some(r) = p.rtt {
                est.on_lane_rtt(*t, r);
            }
            if let Some(o) = p.owd {
                est.on_lane_owd(*t, o, p.recv.or(Some(kbps)));
            }
            if p.hold {
                est.on_lane_hold(*t);
            }
            let s = FeedbackSample {
                at_us: *t,
                q_owd_ms: Some(p.fb_q),
                overuse: p.overuse,
                recv_kbps: Some(kbps),
                viewer_ms: Some(20.0),
                loss: Some(0.0),
            };
            let mut ds: Vec<Decision> = est.on_feedback(s).into_iter().collect();
            if *t % 1_000_000 == 0 {
                ds.extend(est.on_second(*t, ctx(*stream)));
            }
            for d in ds {
                if follow {
                    *stream = match d.kind {
                        Kind::Increase => (*stream * d.to_kbps / d.from_kbps)
                            .min(d.set_kbps)
                            .max(*stream),
                        _ => d.set_kbps.min(*stream),
                    }
                    .min(CEIL);
                }
                out.push(d);
            }
        }
        out
    }

    fn cuts(d: &[Decision]) -> usize {
        d.iter().filter(|d| d.kind != Kind::Increase).count()
    }

    // The b27 trace: 13 kbps on the wire (a static screen) under 4000 applied, the ACK round
    // trip excess 89..215 ms over a slow uplink, the send window held by those ACKs.
    fn b27_trace(t: u64) -> Path {
        Path {
            rtt: Some(89.0 + ((t / 50_000 * 37) % 127) as f64),
            fb_q: 5.0,
            hold: true,
            ..Default::default()
        }
    }

    fn b27_run(e: &mut FastEstimator) -> Vec<Decision> {
        let (mut t, mut stream) = (0u64, 4000.0);
        let _ = run(e, &mut t, &mut stream, 5.0, 60, true, &|s| s, &calm);
        assert_eq!(e.ineligible(), None);
        run(e, &mut t, &mut stream, 20.0, 10, true, &|_| 13.0, &b27_trace)
    }

    #[test]
    fn b30_abr_flags_parse_and_letters() {
        let f = AbrFlags::parse("AhUoclvxyz");
        assert!(f.applim && f.owd && f.ceiling && f.ladder && f.vfps_cap);
        assert_eq!(f.letters(), "aoclv");
        assert_eq!(AbrFlags::parse("-"), AbrFlags::default());
        assert_eq!(AbrFlags::default().letters(), "-");
        assert_eq!(AbrFlags::parse("hu").letters(), "-");
    }

    #[test]
    fn b30_abr_applim_b27_trace_no_cut() {
        // b27 (no flag): the lane-hold override made the trace "network-limited": it cut.
        let mut b27 = est(true, "-");
        let d = b27_run(&mut b27);
        assert!(cuts(&d) > 0, "{:?}", d);
        // `a`: zero cuts.
        let mut a = est(true, "a");
        let d = b27_run(&mut a);
        assert_eq!(cuts(&d), 0, "{:?}", d);
        assert_eq!(a.counters.cut_reason, "app_lim");
        assert!(a.counters.applim_held > 0 || a.counters.held > 0, "{:?}", a.counters);
    }

    #[test]
    fn b30_abr_applim_real_overuse_still_cuts() {
        let mut e = est(true, "a");
        let (mut t, mut stream) = (0u64, 4000.0);
        let _ = run(&mut e, &mut t, &mut stream, 5.0, 60, true, &|s| s, &calm);
        let queue = |_| Path {
            fb_q: 150.0,
            overuse: true,
            hold: true,
            ..Default::default()
        };
        let d = run(&mut e, &mut t, &mut stream, 3.0, 60, true, &|s| s, &queue);
        assert!(cuts(&d) > 0, "{:?}", d);
        assert!(stream < 3500.0, "{stream}");
        assert_eq!(e.counters.applim_held, 0);
    }

    #[test]
    fn b30_abr_applim_restore_once_per_10_s() {
        let mut e = est(true, "a");
        let (mut t, mut stream) = (0u64, 4000.0);
        let idle = |_: f64| 13.0;
        let full = |s: f64| s;
        // The stream stays at 4000 (the estimator's increases are not taken).
        let _ = run(&mut e, &mut t, &mut stream, 5.0, 60, false, &full, &calm);
        let before = e.target().unwrap();
        assert!((before - 4000.0).abs() < 5.0, "{before}");
        // Idle at 4000, then the stream comes down under it (another viewer, the backstop) and
        // the target follows it.
        let episode = |e: &mut FastEstimator, t: &mut u64, stream: &mut f64| {
            *stream = 4000.0;
            let _ = run(e, t, stream, 1.0, 10, false, &idle, &calm);
            *stream = 2000.0;
            let _ = run(e, t, stream, 2.0, 10, false, &idle, &calm);
            assert!(e.target().unwrap() < 0.6 * before, "{:?}", e.target());
            // The content is back.
            run(e, t, stream, 2.0, 60, true, &full, &calm)
        };
        let d = episode(&mut e, &mut t, &mut stream);
        assert_eq!(e.counters.restores, 1, "{:?}", d);
        // The restore is the one jump (the recovery's own steps are a few percent).
        let jumps: Vec<_> = d
            .iter()
            .filter(|d| d.kind == Kind::Increase && d.to_kbps > 1.5 * d.from_kbps)
            .collect();
        assert_eq!(jumps.len(), 1, "{:?}", d);
        let r = jumps[0];
        assert!((r.to_kbps - before).abs() < 1.0, "{r:?} {before}");
        assert!(stream > 3900.0, "{stream}");
        // A second episode within 10 s of the restore: no restore.
        let _ = episode(&mut e, &mut t, &mut stream);
        assert_eq!(e.counters.restores, 1);
        // Later than that: once again.
        let _ = run(&mut e, &mut t, &mut stream, 1.0, 10, false, &idle, &calm);
        let _ = episode(&mut e, &mut t, &mut stream);
        assert_eq!(e.counters.restores, 2);
    }

    #[test]
    fn b30_abr_flags_leave_lan_unchanged() {
        let runs = |flags: &str| {
            let mut e = est(false, flags);
            let d = b27_run(&mut e);
            d.iter()
                .map(|d| (d.kind, d.at_us, d.to_kbps.round() as i64))
                .collect::<Vec<_>>()
        };
        assert_eq!(runs("-"), runs("aoclv"));
    }

    // Uplink-only jitter: the ACK round trip excess swings 100..200 ms, the one-way excess of
    // the downlink stays 3..8 ms.
    fn uplink_jitter(t: u64) -> Path {
        let i = t / 50_000;
        Path {
            rtt: Some(100.0 + ((i * 53) % 101) as f64),
            owd: Some(3.0 + (i % 6) as f64),
            fb_q: 3.0,
            ..Default::default()
        }
    }

    #[test]
    fn b30_abr_owd_uplink_jitter_no_cut() {
        let go = |flags: &str| {
            let mut e = est(true, flags);
            let (mut t, mut stream) = (0u64, 4000.0);
            let calm_owd = |_| Path {
                owd: Some(4.0),
                fb_q: 2.0,
                ..Default::default()
            };
            let _ = run(&mut e, &mut t, &mut stream, 5.0, 60, true, &|s| s, &calm_owd);
            run(&mut e, &mut t, &mut stream, 10.0, 60, true, &|s| s, &uplink_jitter)
        };
        // Without `o` the ACK excess is the queue: cuts.
        assert!(cuts(&go("-")) > 0);
        // With `o` the uplink's share is left out.
        let d = go("o");
        assert_eq!(cuts(&d), 0, "{:?}", d);
    }

    #[test]
    fn b30_abr_owd_downlink_ramp_cuts_within_300_ms() {
        let mut e = est(true, "o");
        let (mut t, mut stream) = (0u64, 4000.0);
        let calm_owd = |_| Path {
            owd: Some(4.0),
            fb_q: 2.0,
            ..Default::default()
        };
        let _ = run(&mut e, &mut t, &mut stream, 5.0, 60, true, &|s| s, &calm_owd);
        assert_eq!(e.ineligible(), None);
        let t_hi = e.t_hi();
        let start = t;
        // The downlink queue grows 0.4 ms per ms (a link at 0.7 of what is sent).
        let ramp = move |at: u64| Path {
            owd: Some(4.0 + 0.4 * (at - start) as f64 / 1000.0),
            fb_q: 2.0,
            ..Default::default()
        };
        let d = run(&mut e, &mut t, &mut stream, 1.0, 60, true, &|s| s, &ramp);
        let cross = start + ((t_hi - 4.0) / 0.4 * 1000.0) as u64;
        let cut = d
            .iter()
            .find(|d| d.kind == Kind::Cut)
            .unwrap_or_else(|| panic!("no cut, t_hi {t_hi}: {d:?}"));
        assert!(cut.at_us <= cross + 300_000, "{} {} {cut:?}", cut.at_us, cross);
        // 0.85 x the receive rate (about what is sent at full rate).
        assert!(
            (cut.to_kbps - 0.85 * cut.from_kbps).abs() < 0.03 * cut.from_kbps,
            "{cut:?}"
        );
    }

    #[test]
    fn b30_abr_owd_cut_floor_and_no_signal_without_flag() {
        let mut e = est(true, "o");
        let (mut t, mut stream) = (0u64, 4000.0);
        let calm_owd = |_| Path {
            owd: Some(4.0),
            fb_q: 2.0,
            ..Default::default()
        };
        let _ = run(&mut e, &mut t, &mut stream, 5.0, 60, true, &|s| s, &calm_owd);
        let slow = |_| Path {
            owd: Some(150.0),
            recv: Some(1000.0),
            fb_q: 2.0,
            overuse: true,
            ..Default::default()
        };
        let d = run(&mut e, &mut t, &mut stream, 1.0, 60, true, &|s| s, &slow);
        let cut = d.iter().find(|d| d.kind == Kind::Cut).expect("cut");
        assert!((cut.to_kbps - OWD_CUT_FLOOR_KBPS).abs() < 1.0, "{cut:?}");
        // Without `o` the one-way signal is not read at all.
        let mut e = est(true, "-");
        e.on_lane_owd(1_000, 500.0, Some(100.0));
        assert_eq!(e.fresh_owd(1_000), None);
        assert_eq!(e.fresh_owd_recv(1_000), None);
        assert!(!e.owd_rising(1_000));
    }

    #[test]
    fn b30_abr_conn_flags_seam() {
        let c = ConnFastAbr::new(-30_005, false);
        c.set_internet(true);
        c.set_flags(Some(AbrFlags::parse("ao")));
        let _ = c.on_second_with(Instant::now(), ctx(4000.0));
        assert_eq!(c.inner.lock().unwrap().est.flags(), AbrFlags::parse("ao"));
        c.set_flags(Some(AbrFlags::default()));
        let _ = c.on_second_with(Instant::now(), ctx(4000.0));
        assert_eq!(c.inner.lock().unwrap().est.flags(), AbrFlags::default());
    }
}
