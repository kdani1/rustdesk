use super::*;
use scrap::codec::{Quality, BR_BALANCED, BR_BEST, BR_SPEED};

/// Fast delay-based congestion estimator: shadow mode (roadmap M15), live (roadmap M16).
pub(crate) mod fast;
/// Several viewers: the primary viewer rule (roadmap M18); see primary.rs and tick_primary.
pub(super) mod primary;
/// b23: the resolution ladder, shadow only (stream-ladder).
pub(super) mod ladder;
/// b30 (B30-SPEC 3, area 5): `key_refresh::first_of_episode` for the lane host
/// (`crate::server::video_qos::first_of_episode`; `server::key_refresh` is private).
#[allow(unused_imports)]
pub(crate) use super::key_refresh::first_of_episode;
use std::{
    collections::{HashSet, VecDeque},
    time::{Duration, Instant},
};

/*
FPS adjust:
a. new user connected => set to INIT_FPS
b. TestDelay reply => update the user's fps from the excess delay, the reply's delay
   above the baseline this connection has shown so far:
     startup: two consecutive replies with excess < 50 ms permit doubling toward
       the viewer's cap; a higher excess or a brake ends this acceleration;
     excess < DELAY_THRESHOLD_150MS: a good reply; grows the fps, and after a
       reduction returns to the level held before it after two good replies;
     excess >= DELAY_THRESHOLD_150MS: a bad reply; nothing happens until three in a
       row confirm congestion, including after each reduction. FPS drops by a
       fifth at most; a second of excess cannot wait and halves it immediately.
       A recent fast restore also permits halving at 600 ms of excess.
   While the bitrate can still be reduced (ABR) it is reduced first and the fps keeps
   a floor: bitrate-targeted encoders do not send fewer bytes at fewer frames.
c. probe outstanding for more than two seconds => halve the fps for every further
   second, down to MIN_AUTO_FPS and never above the target it found; the late
   reply does not reduce again. Automatic reductions respect this floor unless
   the viewer requested a lower FPS cap.
d. second timeout / TestDelay reply => real fps is the minimum over all users;
   every user starts at INIT_FPS, adapts from its own target and is capped by its
   own limit, never by that minimum or by another user's limit

ratio adjust:
a. user set image quality => update to the maximum ratio of the latest quality
b. 3 seconds timeout => update ratio according to network delay
    When network delay < DELAY_THRESHOLD_150MS, increase ratio, max 150kbps;
    When a user calls for a reduction (two bad replies in a row, or a probe still
    out at the second tick past two seconds), decrease ratio by the step that user's
    own delay and confirmation call for, the most conservative step over all users;
    one slow reply or one short stall does not, and one user's spike is never paired
    with another user's confirmation.
c. confirmed congestion => decrease ratio at once, when the 3 seconds cooldown allows

fast (enable-fast-abr=Y, roadmap M16; see fast.rs and on_fast):
    Each connection's estimator reports its target; a connection whose estimator is eligible
    is "fast". The stream's ratio comes down at once to a fast connection's cut and goes up
    only as far as every fast connection's target allows (and no viewer's replies show delay).
    While any connection is fast the TestDelay loop above makes no increase, makes no cut
    within FAST_SUPPRESS_CUTS of a fast cut, and a fast connection's delay replies lower its
    fps only at the bitrate floor or at a second of excess. A quality choice voids every
    target (fast_epoch).

primary (enable-primary-viewer-rule=Y, roadmap M18; see primary.rs and tick_primary):
    Once per second the primary set is taken: viewers with control and input within 30 s, or
    every viewer when none qualifies. Only primary viewers count above: the stream's fps (their
    minimum, their start-up guard), their fps caps, their delay for the ratio, their fast
    estimators, the latest quality among them. Every viewer's lowered custom_fps counts as at
    least min(its login custom_fps, 24). A non-primary viewer that keeps falling behind is
    LAGGING: left behind by the capture loop and dropped to key frames.

internet viewers (wan-max-image-quality, wan-max-fps; see WanCaps):
    While a video viewer on an internet address is connected, a custom image quality counts for
    at most wan-max-image-quality (default 100, ratio 2.0) divided by the number of displays
    streamed, and the stream runs at most wan-max-fps (default 60), also when the primary viewer
    rule does not count that viewer. A tighter cap lowers the ratio at once (a viewer joining
    never raises it); the cap lifting when the viewer leaves is a quality change.

delay:
    TestDelay shares the video stream, so it measures the queue in front of it rather
    than the path RTT. The baseline starts at the first reply and follows lower
    delays immediately. Old minima expire after 20 fresh replies; a higher window
    minimum is learned gradually only when the recent floor is no longer rising.
    Outstanding-probe checks and their late replies do not age this window.
*/

// Constants
pub const FPS: u32 = 30;
pub const MIN_FPS: u32 = 1;
pub const MAX_FPS: u32 = 144;
pub const INIT_FPS: u32 = 15;
const MIN_AUTO_FPS: u32 = 5;

// Bitrate ratio constants for different quality levels
const BR_MAX: f32 = 40.0; // 2000 * 2 / 100
const BR_MIN: f32 = 0.2;
const BR_MIN_HIGH_RESOLUTION: f32 = 0.1; // For high resolution, BR_MIN is still too high, so we set a lower limit
const MAX_BR_MULTIPLE: f32 = 1.0;

const HISTORY_DELAY_LEN: usize = 2;
const ADJUST_RATIO_INTERVAL: usize = 3; // Adjust quality ratio every 3 seconds
const DYNAMIC_SCREEN_THRESHOLD: usize = 2; // Allow increase quality ratio if encode more than 2 times in one second
const DELAY_THRESHOLD_150MS: u32 = 150; // 150ms is the threshold for good network condition
const RESTORE_GUARD_SAMPLES: u8 = 5; // A restored level that congests this soon is lowered

// Fast mode (roadmap M16): the TestDelay loop makes no cut this soon after a fast cut.
const FAST_SUPPRESS_CUTS: Duration = Duration::from_secs(2);
// Fast mode: increases are applied at most this often over all connections.
const FAST_MIN_SPACING: Duration = Duration::from_millis(100);
// Fast mode: a fast connection's delay replies lower its fps at this excess even while the
// bitrate can still come down.
const FAST_FPS_BRAKE_MS: u32 = 1000;

#[derive(Default, Debug, Clone)]
struct UserDelay {
    stall_ticks: u8, // timer ticks the outstanding probe has been out beyond two seconds
    delay_history: VecDeque<u32>,
    fps: Option<u32>,
    rtt_calculator: RttCalculator,
    quick_increase_fps_count: usize,
    increase_fps_count: usize,
    consecutive_bad_samples: usize,
    fps_bad_samples: u8, // fresh bad replies since the last FPS reduction
    good_samples: usize, // since the last reduction, capped at 3
    replies_after_bitrate_reduction: Option<u8>,
    fps_before_congestion: Option<u32>, // level to return to once replies are good again
    samples_since_restore: Option<u8>,  // set by a restore, cleared once it proved stable
    stall_reference_fps: Option<u32>,   // fps when the outstanding probe passed two seconds
    startup_good_samples: u8,           // u8::MAX permanently ends startup acceleration
}

impl UserDelay {
    fn add_delay(&mut self, delay: u32) {
        if self.delay_history.len() >= HISTORY_DELAY_LEN {
            self.delay_history.pop_front();
        }
        self.delay_history.push_back(delay);
    }

    fn limit_fps_change(
        &mut self,
        current_fps: u32,
        fps: u32,
        delay: u32,
        bitrate_first: bool,
        braked: bool,
    ) -> u32 {
        // A spike stays in the average for several samples; confirm congestion with fresh samples.
        let delay = delay.saturating_sub(self.rtt_calculator.get_rtt().unwrap_or_default());
        if let Some(samples) = self.samples_since_restore.as_mut() {
            *samples = samples.saturating_add(1);
        }
        if delay < DELAY_THRESHOLD_150MS {
            self.consecutive_bad_samples = 0;
            self.fps_bad_samples = 0;
            self.replies_after_bitrate_reduction = None;
            self.good_samples = (self.good_samples + 1).min(3);
            return self.recover(current_fps, fps);
        }
        self.consecutive_bad_samples = (self.consecutive_bad_samples + 1).min(3);
        self.fps_bad_samples = (self.fps_bad_samples + 1).min(3);
        if let Some(replies) = self.replies_after_bitrate_reduction.as_mut() {
            *replies = (*replies + 1).min(2);
        }
        let failed_restore = delay >= 600
            && self
                .samples_since_restore
                .is_some_and(|samples| samples <= RESTORE_GUARD_SAMPLES);
        // A level that congests right after being restored is not the level to return to.
        if self
            .samples_since_restore
            .is_some_and(|samples| samples <= RESTORE_GUARD_SAMPLES)
            && (failed_restore || self.consecutive_bad_samples >= 3)
        {
            self.fps_before_congestion = Some(current_fps - current_fps / 4);
            self.samples_since_restore = None;
        }
        // The timeout brake already reduced for the probe this reply answers.
        if fps >= current_fps || braked {
            return current_fps;
        }
        // An extra second of delay cannot wait for another confirmation.
        if !failed_restore
            && delay < 1000
            && (self.fps_bad_samples < 3
                || (bitrate_first && self.replies_after_bitrate_reduction.unwrap_or_default() < 2))
        {
            return current_fps;
        }
        // A fast restore probes capacity. Roll it back promptly if the queue grows
        // again, rather than waiting through another ordinary confirmation window.
        let divisor = if delay >= 1000 || failed_restore {
            2
        } else {
            5
        };
        self.on_reduction(current_fps);
        fps.max(current_fps.saturating_sub((current_fps / divisor).max(1)))
    }

    // Fresh low-delay replies permit recovery even while the average contains a spike:
    // a little at first, then back to the level held before congestion.
    fn recover(&mut self, current_fps: u32, fps: u32) -> u32 {
        let gradual = current_fps + (current_fps / 10).max(1);
        let level = self
            .fps_before_congestion
            .filter(|level| *level > current_fps);
        match (self.good_samples, level) {
            (2 | 3, Some(level)) => {
                self.fps_before_congestion = None;
                self.samples_since_restore = Some(0);
                fps.max(level)
            }
            (3, None) => {
                self.fps_before_congestion = None;
                fps.max(current_fps + (current_fps / 5).max(2))
            }
            _ => gradual,
        }
    }

    fn accelerate_startup(
        &mut self,
        current_fps: u32,
        fps: u32,
        cap: u32,
        delay: u32,
        braked: bool,
    ) -> u32 {
        if self.startup_good_samples == u8::MAX {
            return fps;
        }
        let excess = delay.saturating_sub(self.rtt_calculator.get_rtt().unwrap_or_default());
        // A low-load sample does not establish capacity: require two clean replies
        // per step and abandon startup probing on the first sign of queue growth.
        if braked || excess >= 50 || current_fps >= cap {
            self.startup_good_samples = u8::MAX;
            return fps;
        }
        self.startup_good_samples += 1;
        if self.startup_good_samples < 2 {
            return fps;
        }
        self.startup_good_samples = 0;
        let accelerated = fps.max(current_fps.saturating_mul(2)).min(cap);
        if accelerated >= cap {
            self.startup_good_samples = u8::MAX;
        }
        accelerated
    }

    // The first reduction of an episode remembers the level to return to.
    fn on_reduction(&mut self, current_fps: u32) {
        self.startup_good_samples = u8::MAX;
        self.good_samples = 0;
        self.fps_bad_samples = 0;
        if self.fps_before_congestion.is_none() {
            self.fps_before_congestion = Some(current_fps);
        }
    }

    // Bitrate is cut on confirmation only: two bad replies in a row, or a probe still
    // outstanding at the second tick past two seconds.  One slow reply or one short
    // stall is jitter, and a static screen would never earn the cut back.
    fn needs_bitrate_reduction(&self) -> bool {
        self.consecutive_bad_samples >= 2 || self.stall_ticks >= 2
    }

    // The bitrate step this viewer's own evidence calls for, None when it calls for
    // none.  Severity and confirmation come from the same viewer; the controller
    // never pairs one viewer's spike with another viewer's confirmation.
    fn ratio_reduction(&self) -> Option<f32> {
        if !self.needs_bitrate_reduction() {
            return None;
        }
        let excess = self.avg_delay();
        let confirmed = self.consecutive_bad_samples >= 3;
        Some(if excess < 200 {
            0.95
        } else if excess < 300 {
            0.9
        } else if excess < 500 {
            if confirmed {
                0.7
            } else {
                0.85
            }
        } else if confirmed {
            0.5
        } else {
            0.8
        })
    }

    // Average delay above the baseline: what the queue adds on top of the path itself.
    fn avg_delay(&self) -> u32 {
        if self.delay_history.is_empty() {
            return DELAY_THRESHOLD_150MS;
        }
        let avg_delay = self.delay_history.iter().sum::<u32>() / self.delay_history.len() as u32;
        avg_delay.saturating_sub(self.rtt_calculator.get_rtt().unwrap_or_default())
    }
}

// User session data structure
#[derive(Default, Debug, Clone)]
struct UserData {
    auto_adjust_fps: Option<u32>, // reserve for compatibility
    custom_fps: Option<u32>,
    quality: Option<(i64, Quality)>, // (time, quality)
    delay: UserDelay,
    record: bool,
    joined_at: Option<Instant>, // set by on_connection_open; the start-up guard's clock
    // Fast mode: the ratio this connection's estimator target stands for; None when it does
    // not drive the stream (no estimator, shadow, not eligible).
    fast_ratio: Option<f32>,
    // The custom_fps of the login options, for the request floor; None: the login options had
    // none (the viewer's quality is not "custom"), which counts as FPS.
    login_custom_fps: Option<u32>,
    // Primary viewer rule: in force (mirrors VideoQoS::primary_rule), and this viewer's state.
    rule: bool,
    policy: primary::ConnPolicy,
    // A viewer on an internet address: the caps its presence puts on the stream.
    wan: Option<WanCaps>,
    // b30 `c`: while the flag is active for this internet viewer, the kbps its cap stands for
    // (`udp-video-wan-ceiling-kbps`) in place of `wan.max_kbps`. Refreshed once a second.
    ceiling_kbps: Option<u32>,
}

/// The caps an internet viewer puts on the stream (host options `wan-max-image-quality` and
/// `wan-max-fps`, read when it logs in). The defaults restore what the 2026-11-17 baseline build
/// ran over the internet with the desktop viewer: custom quality 100 at up to 60 fps.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WanCaps {
    /// Highest custom ratio for one display; None: no cap.
    pub max_ratio: Option<f32>,
    /// Highest fps this viewer's request counts for; None: no cap.
    pub max_fps: Option<u32>,
    /// b23 (`wan-max-kbps`): the kbps the quality cap stands for on an encoder that takes kbps;
    /// None: the encoder's own curve.
    pub max_kbps: Option<u32>,
}

impl Default for WanCaps {
    fn default() -> Self {
        Self {
            max_ratio: Some(Self::ratio_of(100)),
            max_fps: Some(60),
            max_kbps: None,
        }
    }
}

impl WanCaps {
    // A custom image quality as the viewer sends it (100 = ratio 2.0, user_image_quality).
    fn ratio_of(quality: u32) -> f32 {
        (quality as f32 * 2.0 / 100.0).clamp(BR_MIN, BR_MAX)
    }

    /// Empty option: the default; "0" or unparsable: no cap.
    pub fn from_options() -> Self {
        let read = |key: &str, default: u32| -> Option<u32> {
            let v = Config::get_option(key);
            let v = v.trim();
            if v.is_empty() {
                return Some(default);
            }
            v.parse::<u32>().ok().filter(|v| *v > 0)
        };
        Self {
            max_ratio: read(base::config::keys::OPTION_WAN_MAX_IMAGE_QUALITY, 100)
                .map(Self::ratio_of),
            max_fps: read(base::config::keys::OPTION_WAN_MAX_FPS, 60)
                .map(|f| f.clamp(MIN_FPS, MAX_FPS)),
            max_kbps: Config::get_option(base::config::keys::OPTION_WAN_MAX_KBPS)
                .trim()
                .parse::<u32>()
                .ok()
                .filter(|v| *v > 0),
        }
    }
}

impl UserData {
    // The frame rate this viewer asked for, from its custom or auto-adjust limit.
    fn fps_cap(&self) -> u32 {
        let mut fps = self.custom_fps.unwrap_or(FPS);
        // Primary viewer rule: a lowered request counts as at least the floor.
        if self.rule && self.custom_fps.is_some() {
            fps = primary::floored_custom_fps(fps, Some(self.login_custom_fps.unwrap_or(FPS)));
        }
        if let Some(auto_adjust_fps) = self.auto_adjust_fps {
            if fps == 0 || auto_adjust_fps < fps {
                fps = auto_adjust_fps;
            }
        }
        // An internet viewer's request counts for at most wan-max-fps.
        if let Some(max_fps) = self.wan.and_then(|w| w.max_fps) {
            fps = fps.min(max_fps);
        }
        fps.clamp(MIN_FPS, MAX_FPS)
    }

    // Steers the stream: the primary viewer rule is off, or this viewer is primary.
    fn counts(&self) -> bool {
        !self.rule || self.policy.primary
    }

    // b23: the kbps this internet viewer's quality cap stands for (`wan-max-kbps`); b30 `c`:
    // the ceiling while the flag is active.
    fn wan_max_kbps(&self) -> Option<u32> {
        let wan = self.wan?;
        self.ceiling_kbps.or(wan.max_kbps)
    }
}

#[derive(Default, Debug, Clone)]
struct DisplayData {
    send_counter: usize, // Number of times encode during period
    support_changing_quality: bool,
}

/// An encoder's configured bitrate (kbps) for a ratio, as its `set_quality` computes it
/// (`video_service::bitrate_curve`). None: linear through the last set point.
pub type BitrateCurve = Box<dyn Fn(f32) -> u32 + Send>;

// b23: the bitrate the encoder was last set to (`store_bitrate_at`), kbps: the UDP lane's
// pacing reads the encoder's target from it without taking the QoS lock.
static STREAM_KBPS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// b23: the encoder's configured bitrate, kbps (0 before the first encoder).
pub fn stream_kbps() -> u32 {
    STREAM_KBPS.load(std::sync::atomic::Ordering::Relaxed)
}

/// b23: the kbps `encoder` takes for `ratio` when it takes kbps (`EncoderApi::takes_kbps`);
/// None: the ratio path (`set_quality`).
pub fn kbps_for(qos: &VideoQoS, encoder: &scrap::codec::Encoder, ratio: f32) -> Option<u32> {
    if !encoder.takes_kbps() {
        return None;
    }
    qos.curve_kbps(ratio)
}

// Main QoS controller structure
pub struct VideoQoS {
    fps: u32,
    ratio: f32,
    users: HashMap<i32, UserData>,
    displays: HashMap<String, DisplayData>,
    bitrate_store: u32,
    // The ratio `bitrate_store` was set at: kbps per ratio for the fast estimators.
    bitrate_ratio: f32,
    // The encoder's own kbps-for-ratio curve (hwcodec: not linear), for the fast estimators.
    bitrate_curve: Option<BitrateCurve>,
    // b23: the encoder takes kbps from the curve (`EncoderApi::takes_kbps`), which the internet
    // viewers' wan-max-kbps scales (`kbps_scale`).
    kbps_encoder: bool,
    adjust_ratio_instant: Instant,
    abr_config: bool,
    first_reply_adjusts_ratio: bool, // false on Linux, where it can create vaapi twice
    // Fast mode: bumped by every quality choice; reports from before it are void.
    fast_epoch: u32,
    fast_cut_at: Option<Instant>,
    fast_change_at: Option<Instant>,
    // The last applied fast cut: its connection and when its queue began, for the reaction
    // time logged once the encoder took it (take_fast_cut).
    fast_cut_pending: Option<(i32, Instant)>,
    // At most one such log line per second; the cuts not logged since the last one.
    fast_cut_logged_at: Option<Instant>,
    fast_cuts_unlogged: u32,
    // Primary viewer rule (roadmap M18): in force, last tick, last logged state, last drop log.
    primary_rule: bool,
    primary_tick_at: Option<Instant>,
    primary_logged: String,
    primary_drops_logged_at: Option<Instant>,
    #[cfg(test)]
    test_now: Option<Instant>,
}

impl Default for VideoQoS {
    fn default() -> Self {
        VideoQoS {
            fps: FPS,
            ratio: BR_BALANCED,
            users: Default::default(),
            displays: Default::default(),
            bitrate_store: 0,
            bitrate_ratio: 0.0,
            bitrate_curve: None,
            kbps_encoder: false,
            adjust_ratio_instant: Instant::now(),
            abr_config: true,
            first_reply_adjusts_ratio: !cfg!(target_os = "linux"),
            fast_epoch: 0,
            fast_cut_at: None,
            fast_change_at: None,
            fast_cut_pending: None,
            fast_cut_logged_at: None,
            fast_cuts_unlogged: 0,
            primary_rule: false,
            primary_tick_at: None,
            primary_logged: String::new(),
            primary_drops_logged_at: None,
            #[cfg(test)]
            test_now: None,
        }
    }
}

// Clock; tests drive a virtual clock so timing is deterministic.
impl VideoQoS {
    fn now(&self) -> Instant {
        #[cfg(test)]
        if let Some(now) = self.test_now {
            return now;
        }
        Instant::now()
    }

    fn since(&self, instant: Instant) -> Duration {
        self.now().saturating_duration_since(instant)
    }

    #[cfg(test)]
    fn advance_ms(&mut self, ms: u64) {
        self.test_now = Some(self.now() + Duration::from_millis(ms));
    }
}

// Basic functionality
impl VideoQoS {
    // Calculate seconds per frame based on current FPS
    pub fn spf(&self) -> Duration {
        Duration::from_secs_f32(1. / (self.fps() as f32))
    }

    // Get current FPS within valid range
    pub fn fps(&self) -> u32 {
        let fps = self.fps;
        if fps >= MIN_FPS && fps <= MAX_FPS {
            fps
        } else {
            FPS
        }
    }

    // Store bitrate for later use (tests: at the current ratio)
    #[cfg(test)]
    pub fn store_bitrate(&mut self, bitrate: u32) {
        self.store_bitrate_at(bitrate, self.ratio);
    }

    // Store bitrate for later use, with the ratio the encoder was set to for it.
    pub fn store_bitrate_at(&mut self, bitrate: u32, ratio: f32) {
        self.bitrate_store = bitrate;
        self.bitrate_ratio = ratio;
        STREAM_KBPS.store(bitrate, std::sync::atomic::Ordering::Relaxed);
    }

    // The encoder's bitrate curve (None: linear), set with each new encoder.
    pub fn set_bitrate_curve(&mut self, curve: Option<BitrateCurve>) {
        self.bitrate_curve = curve;
    }

    /// b23: whether the encoder takes kbps from the curve, set with each new encoder.
    pub fn set_kbps_encoder(&mut self, on: bool) {
        self.kbps_encoder = on;
    }

    // b23: the factor on the curve of an encoder that takes kbps: the internet viewers' quality
    // cap then stands for the lowest wan-max-kbps among them. 1 otherwise.
    fn kbps_scale(&self) -> f32 {
        if !self.kbps_encoder {
            return 1.0;
        }
        let max = self
            .users
            .values()
            .filter_map(|u| u.wan_max_kbps())
            .min();
        let (Some(max), Some(cap), Some(curve)) =
            (max, self.wan_ratio_cap(), self.bitrate_curve.as_ref())
        else {
            return 1.0;
        };
        match curve(cap) {
            0 => 1.0,
            at_cap => max as f32 / at_cap as f32,
        }
    }

    /// b23: the kbps an encoder that takes kbps runs at for `ratio`: the curve installed at its
    /// open (its size), scaled by `kbps_scale`. None without a curve.
    pub fn curve_kbps(&self, ratio: f32) -> Option<u32> {
        let curve = self.bitrate_curve.as_ref()?;
        Some((curve(ratio) as f32 * self.kbps_scale()).round().max(1.0) as u32)
    }

    // Get stored bitrate
    pub fn bitrate(&self) -> u32 {
        self.bitrate_store
    }

    // Get current bitrate ratio with bounds checking
    pub fn ratio(&mut self) -> f32 {
        if self.ratio < BR_MIN_HIGH_RESOLUTION || self.ratio > BR_MAX {
            self.ratio = BR_BALANCED;
        }
        self.ratio
    }

    // Check if any user is in recording mode
    pub fn record(&self) -> bool {
        self.users.iter().any(|u| u.1.record)
    }

    pub fn set_support_changing_quality(&mut self, video_service_name: &str, support: bool) {
        if let Some(display) = self.displays.get_mut(video_service_name) {
            display.support_changing_quality = support;
        }
    }

    // Check if variable bitrate encoding is supported and enabled
    pub fn in_vbr_state(&self) -> bool {
        self.abr_config && self.displays.iter().all(|e| e.1.support_changing_quality)
    }

    // Configured kbps per unit of ratio, from the bitrate the encoder was last set to.
    fn kbps_per_ratio(&self) -> Option<f32> {
        let ratio = self.set_ratio();
        (ratio > 0.0 && self.bitrate_store > 0).then(|| self.bitrate_store as f32 / ratio)
    }

    // The ratio `bitrate_store` stands for.
    fn set_ratio(&self) -> f32 {
        if self.bitrate_ratio > 0.0 {
            self.bitrate_ratio
        } else {
            self.ratio
        }
    }

    // The encoder's curve, while it reproduces the bitrate the encoder was last set to at its
    // ratio (within 1 %): a curve that does not (a clamped or refused bitrate, another
    // encoder) is not trusted, the last set point's slope is used instead.
    fn trusted_curve(&self) -> Option<&BitrateCurve> {
        let curve = self.bitrate_curve.as_ref()?;
        let ratio = self.set_ratio();
        if self.bitrate_store == 0 || ratio <= 0.0 {
            return None;
        }
        let at = curve(ratio) as f32 * self.kbps_scale();
        let stored = self.bitrate_store as f32;
        ((at - stored).abs() <= 0.01 * stored + 1.0).then_some(curve)
    }

    // The configured kbps the encoder takes for `ratio`.
    fn kbps_at(&self, ratio: f32) -> Option<f32> {
        match self.trusted_curve() {
            Some(curve) => Some(curve(ratio) as f32 * self.kbps_scale()),
            None => self.kbps_per_ratio().map(|k| ratio * k),
        }
    }

    // The ratio at which the encoder takes `kbps` configured: the curve inverted by bisection
    // (it is non-decreasing), else linear through the last set point.
    fn ratio_for_kbps(&self, kbps: f64) -> Option<f32> {
        let Some(curve) = self.trusted_curve() else {
            return self.kbps_per_ratio().map(|k| (kbps / k as f64) as f32);
        };
        let kbps = kbps.max(0.0) / self.kbps_scale() as f64;
        let (mut lo, mut hi) = (0.0f32, BR_MAX * MAX_BR_MULTIPLE);
        if curve(hi) as f64 <= kbps {
            return Some(hi);
        }
        for _ in 0..32 {
            let mid = 0.5 * (lo + hi);
            if (curve(mid) as f64) < kbps {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        Some(hi)
    }

    /// What connection `id`'s fast estimator (roadmap M15/M16) needs from the shared encoder,
    /// read once per second: bitrates in configured kbps (the stream's ratio, the floor and the
    /// ceiling it may take: `min_ratio`, the latest quality), converted at the rate the encoder
    /// was last set at; `live`: enable-fast-abr=Y.
    pub fn fast_context(&self, id: i32, live: bool) -> fast::Context {
        let to_kbps = |r: f32| -> u32 { self.kbps_at(r).map_or(0, |k| k.round().max(0.0) as u32) };
        let quality = self.latest_quality().ratio();
        let user = self.users.get(&id);
        fast::Context {
            configured_kbps: self.bitrate_store,
            fps: self.fps(),
            floor_kbps: to_kbps(self.min_ratio()),
            ceil_kbps: to_kbps(quality * MAX_BR_MULTIPLE),
            quality,
            vbr: self.in_vbr_state() && !self.displays.is_empty(),
            stream_kbps: to_kbps(self.ratio),
            epoch: self.fast_epoch,
            displays: self.displays.len() as u32,
            live,
            custom_fps: user.and_then(|u| u.custom_fps).unwrap_or(0),
            auto_fps: user.and_then(|u| u.auto_adjust_fps).unwrap_or(0),
        }
    }

    // Some connection's estimator drives the stream (fast mode, roadmap M16).
    fn fast_live(&self) -> bool {
        self.users
            .values()
            .any(|u| u.fast_ratio.is_some() && u.counts())
    }

    /// Fast mode (roadmap M16): connection `id`'s estimator reports its target, and with
    /// `report.step` a decision. A cut brings the ratio down to this connection's target at
    /// once; an increase raises it by the decision's factor, at most to the lowest target of
    /// the fast connections ("min" over viewers), at most every FAST_MIN_SPACING, and not while
    /// any viewer's TestDelay replies show delay. Within [min_ratio, latest quality]. A report
    /// without a target, or one the stream cannot take (ABR off, several video services, no
    /// bitrate yet, a quality choice since), drops the connection from the fast set.
    pub fn on_fast(&mut self, id: i32, report: fast::Report) -> fast::Applied {
        use fast::{Applied, Step};
        let now = self.now();
        let unusable = if !self.in_vbr_state() || self.displays.is_empty() {
            Some("vbr")
        } else if self.displays.len() > 1 {
            Some("displays")
        } else if report.epoch != self.fast_epoch {
            Some("epoch")
        } else {
            None
        };
        let own = report.set_kbps.and_then(|kbps| self.ratio_for_kbps(kbps));
        let Some(user) = self.users.get_mut(&id) else {
            return Applied::Refused("user");
        };
        let (Some(_), Some(own), None) = (report.set_kbps, own, unusable) else {
            user.fast_ratio = None;
            return match (unusable, own, report.set_kbps) {
                (Some(why), _, Some(_)) => Applied::Refused(why),
                (None, None, Some(_)) => Applied::Refused("br"),
                _ => Applied::Kept,
            };
        };
        user.fast_ratio = Some(own);
        let Some(step) = report.step else {
            return Applied::Kept;
        };
        // Primary viewer rule: a viewer that is not primary does not steer the stream.
        if !user.counts() {
            return Applied::Refused("secondary");
        }
        let min = self.min_ratio();
        let max = (self.latest_quality().ratio() * MAX_BR_MULTIPLE).max(min);
        let from = self.ratio;
        let wanted = match step {
            Step::Cut { .. } if own >= from => return Applied::Refused("lower"),
            Step::Cut { .. } => own,
            Step::Increase { factor } => match self.fast_increase(from, factor) {
                Ok(v) => v,
                Err(why) => return Applied::Refused(why),
            },
        };
        let to = wanted.clamp(min, max);
        let increase = matches!(step, Step::Increase { .. });
        if (increase && to <= from) || (!increase && to >= from) {
            return Applied::Refused(if increase { "min" } else { "floor" });
        }
        self.ratio = to;
        self.fast_change_at = Some(now);
        if let Step::Cut { react_ms } = step {
            self.fast_cut_at = Some(now);
            let onset = now
                .checked_sub(Duration::from_micros((react_ms.max(0.0) * 1000.0) as u64))
                .unwrap_or(now);
            self.fast_cut_pending = Some((id, onset));
        }
        Applied::Ratio { from, to }
    }

    // Fast mode: the ratio an increase by `factor` from `from` may reach, or why none.
    fn fast_increase(&self, from: f32, factor: f64) -> Result<f32, &'static str> {
        if self
            .fast_change_at
            .is_some_and(|t| self.since(t) < FAST_MIN_SPACING)
        {
            return Err("spacing");
        }
        // As the TestDelay loop's own increases: none while any viewer's replies show delay
        // (a viewer without an estimator has no other voice; a fast one's may see a queue past
        // the first hop that its estimator does not).
        if self
            .users
            .values()
            .any(|u| {
                u.counts() && u.delay.fps.is_some() && u.delay.avg_delay() >= DELAY_THRESHOLD_150MS
            })
        {
            return Err("delay");
        }
        let lowest = self
            .users
            .values()
            .filter(|u| u.counts())
            .filter_map(|u| u.fast_ratio)
            .fold(f32::INFINITY, f32::min);
        Ok((from * factor as f32).min(lowest))
    }

    /// The fast cut the encoder just took (check_qos), for its log line: its connection, when
    /// its queue began (the reaction time) and the cuts not logged before it. At most one per
    /// second; the others are only counted.
    pub fn take_fast_cut(&mut self) -> Option<(i32, Instant, u32)> {
        let (id, onset) = self.fast_cut_pending.take()?;
        if self
            .fast_cut_logged_at
            .is_some_and(|t| self.since(t) < Duration::from_secs(1))
        {
            self.fast_cuts_unlogged += 1;
            return None;
        }
        self.fast_cut_logged_at = Some(self.now());
        Some((id, onset, std::mem::take(&mut self.fast_cuts_unlogged)))
    }
}

// User session management
impl VideoQoS {
    // Initialize new user session
    pub fn on_connection_open(&mut self, id: i32) {
        // Primary viewer rule: a new viewer has given no input yet, so it is primary only while
        // no viewer is primary by input (the next tick decides).
        let primary = !self.primary_rule
            || !self.users.values().any(|u| u.counts())
            || self.users.values().all(|u| u.counts());
        let mut user = UserData {
            joined_at: Some(self.now()),
            rule: self.primary_rule,
            ..Default::default()
        };
        user.policy.primary = primary;
        self.users.insert(id, user);
        self.abr_config = Config::get_option("enable-abr") != "N";
    }

    // Clean up user session
    pub fn on_connection_close(&mut self, id: i32) {
        let before = self.latest_quality();
        let wan = self.users.remove(&id).is_some_and(|u| u.wan.is_some());
        if self.users.is_empty() {
            *self = Default::default();
            return;
        }
        if wan {
            self.on_wan_cap_change(before, true);
        }
        // The stream follows the remaining viewers at once; a departed viewer's
        // start-up guard left with its entry.
        self.adjust_fps();
    }

    pub fn user_custom_fps(&mut self, id: i32, fps: u32) {
        if fps < MIN_FPS || fps > MAX_FPS {
            return;
        }
        if let Some(user) = self.users.get_mut(&id) {
            user.custom_fps = Some(fps);
        }
    }

    /// The custom_fps of a viewer's login options (before `user_custom_fps` with the same
    /// value): the reference of the primary viewer rule's request floor. A later custom_fps,
    /// such as a stock viewer's first fps reduction, never becomes the reference.
    pub fn user_login_custom_fps(&mut self, id: i32, fps: u32) {
        if fps < MIN_FPS || fps > MAX_FPS {
            return;
        }
        if let Some(user) = self.users.get_mut(&id) {
            user.login_custom_fps = Some(fps);
        }
    }

    pub fn user_auto_adjust_fps(&mut self, id: i32, fps: u32) {
        if fps < MIN_FPS || fps > MAX_FPS {
            return;
        }
        if let Some(user) = self.users.get_mut(&id) {
            user.auto_adjust_fps = Some(fps);
        }
    }

    pub fn user_image_quality(&mut self, id: i32, image_quality: i32) {
        let convert_quality = |q: i32| -> Quality {
            if q == ImageQuality::Balanced.value() {
                Quality::Balanced
            } else if q == ImageQuality::Low.value() {
                Quality::Low
            } else if q == ImageQuality::Best.value() {
                Quality::Best
            } else {
                let b = ((q >> 8 & 0xFFF) * 2) as f32 / 100.0;
                Quality::Custom(b.clamp(BR_MIN, BR_MAX))
            }
        };

        let quality = Some((hbb_common::get_time(), convert_quality(image_quality)));
        let before = self.latest_quality();
        if let Some(user) = self.users.get_mut(&id) {
            user.quality = quality;
            // Primary viewer rule: a non-primary viewer's choice applies only when it is the
            // stream's (no primary viewer chose one); otherwise it waits until it is primary.
            if !user.counts() && self.latest_quality() == before {
                return;
            }
            // update ratio directly
            self.ratio = self.latest_quality().ratio();
            // Fast mode: every estimator target was for the old quality.
            self.fast_epoch = self.fast_epoch.wrapping_add(1);
            self.fast_cut_pending = None;
            self.users.values_mut().for_each(|u| u.fast_ratio = None);
        }
    }

    pub fn user_record(&mut self, id: i32, v: bool) {
        if let Some(user) = self.users.get_mut(&id) {
            user.record = v;
        }
    }

    pub fn user_network_delay(&mut self, id: i32, delay: u32) {
        let target_ratio = self.latest_quality().ratio();
        // Fewer frames only save bytes with encoders that size frames for a fixed rate;
        // bitrate-targeted encoders keep the bitrate, so the bitrate has to come down first.
        let bitrate_first = self.can_reduce_bitrate();

        // For bad network, small fps means quick reaction and high quality
        let (min_fps, normal_fps) = if target_ratio >= BR_BEST {
            (8, 16)
        } else if target_ratio >= BR_BALANCED {
            (10, 20)
        } else {
            (12, 24)
        };

        // Calculate minimum acceptable delay-fps product
        let dividend_ms = DELAY_THRESHOLD_150MS * min_fps;

        let mut adjust_ratio = false;
        let mut reduce_bitrate = false;
        if let Some(user) = self.users.get_mut(&id) {
            // Fast mode: this connection's bitrate follows its estimator.
            let fast_user = user.fast_ratio.is_some();
            let delay = delay.max(10);
            // The reply closes the outstanding probe, braked or not.
            user.delay.stall_ticks = 0;
            let braked = user.delay.stall_reference_fps.take().is_some();
            let old_avg_delay = user.delay.avg_delay();
            if !braked {
                user.delay.rtt_calculator.update(delay);
            }
            user.delay.add_delay(delay);
            let mut avg_delay = user.delay.avg_delay();
            avg_delay = avg_delay.max(10);
            // Each viewer adapts from its own target, starts at INIT_FPS and is capped
            // by its own limit.  The stream follows the slowest viewer in adjust_fps;
            // neither that minimum nor another viewer's limit feeds back into it.
            let user_cap = user.fps_cap();
            let current_fps = user.delay.fps.unwrap_or(INIT_FPS.min(user_cap));
            let mut fps = current_fps;

            // Adaptive FPS adjustment based on network delay:
            if avg_delay < 50 {
                user.delay.quick_increase_fps_count += 1;
                let mut step = if fps < normal_fps { 1 } else { 0 };
                if user.delay.quick_increase_fps_count >= 3 {
                    // After 3 consecutive good samples, increase more aggressively
                    user.delay.quick_increase_fps_count = 0;
                    step = 5;
                }
                fps = min_fps.max(fps + step);
            } else if avg_delay < 100 {
                let step = if avg_delay < old_avg_delay {
                    if fps < normal_fps {
                        1
                    } else {
                        0
                    }
                } else {
                    0
                };
                fps = min_fps.max(fps + step);
            } else if avg_delay < DELAY_THRESHOLD_150MS {
                fps = min_fps.max(fps);
            } else {
                let devide_fps = ((fps as f32) / (avg_delay as f32 / DELAY_THRESHOLD_150MS as f32))
                    .ceil() as u32;
                if avg_delay < 200 {
                    fps = min_fps.max(devide_fps);
                } else if avg_delay < 300 {
                    fps = min_fps.min(devide_fps);
                } else if avg_delay < 600 {
                    fps = dividend_ms / avg_delay;
                } else {
                    fps = (dividend_ms / avg_delay).min(devide_fps);
                }
            }

            if avg_delay < DELAY_THRESHOLD_150MS {
                user.delay.increase_fps_count += 1;
            } else {
                user.delay.increase_fps_count = 0;
            }
            if user.delay.increase_fps_count >= 3 {
                // After 3 stable samples, try increasing FPS
                user.delay.increase_fps_count = 0;
                fps += 1;
            }

            // Reset quick increase counter if network condition worsens
            if avg_delay > 50 {
                user.delay.quick_increase_fps_count = 0;
            }

            if bitrate_first {
                // While the bitrate can still come down, the frame rate keeps its floor.
                fps = fps.max(min_fps);
            }
            fps = fps.max(MIN_AUTO_FPS.min(user_cap));
            fps = user
                .delay
                .limit_fps_change(current_fps, fps, delay, bitrate_first, braked);
            fps = user
                .delay
                .accelerate_startup(current_fps, fps, user_cap, delay, braked);
            // Fast mode: while the bitrate can still come down, the estimator answers delay;
            // the fps drops only for a second of excess (the probe-timeout brake stays too).
            let excess =
                delay.saturating_sub(user.delay.rtt_calculator.get_rtt().unwrap_or_default());
            if fast_user && bitrate_first && excess < FAST_FPS_BRAKE_MS && fps < current_fps {
                fps = current_fps;
            }
            reduce_bitrate = bitrate_first
                && user.counts()
                && user.delay.needs_bitrate_reduction()
                && user.delay.replies_after_bitrate_reduction.is_none();
            fps = fps.clamp(MIN_FPS, user_cap);
            // first network delay message
            adjust_ratio = user.delay.fps.is_none();
            user.delay.fps = Some(fps);
            let base = user.delay.rtt_calculator.get_rtt().unwrap_or_default();
            log::trace!(
                "qos_trace t={} id={id} delay={delay} base={base} excess={} avg={avg_delay} bad={} good={} braked={braked} fps={fps} ratio={:.3} reduce_bitrate={reduce_bitrate}",
                hbb_common::get_time(),
                delay.saturating_sub(base),
                user.delay.consecutive_bad_samples,
                user.delay.good_samples,
                self.ratio,
            );
        }
        self.adjust_fps();
        // A viewer's first reply is one more trigger of the periodic adjustment and
        // keeps its cooldown: a viewer joining right after a cut must not spend the
        // other viewers' evidence a second time.
        if adjust_ratio
            && self.first_reply_adjusts_ratio
            && self.since(self.adjust_ratio_instant).as_secs() >= ADJUST_RATIO_INTERVAL as u64
        {
            self.adjust_ratio(false);
        }
        if reduce_bitrate
            && self.since(self.adjust_ratio_instant).as_secs() >= ADJUST_RATIO_INTERVAL as u64
        {
            self.adjust_ratio(false);
        }
    }

    pub fn user_delay_response_elapsed(&mut self, id: i32, elapsed: u128) {
        let Some(user) = self.users.get_mut(&id) else {
            return;
        };
        if elapsed <= 2000 {
            return;
        }
        user.delay.stall_ticks = user.delay.stall_ticks.saturating_add(1);
        user.delay.add_delay(elapsed as u32);
        // Halve for every second the probe stays out beyond the first: two seconds
        // halve, three quarter, and so on down to the floor.
        let reference = match user.delay.stall_reference_fps {
            Some(reference) => reference,
            None => {
                let reference = user.delay.fps.unwrap_or(INIT_FPS.min(user.fps_cap()));
                user.delay.stall_reference_fps = Some(reference);
                user.delay.on_reduction(reference);
                reference
            }
        };
        let divisor = 1u32 << ((elapsed / 1000) as u32).saturating_sub(1).min(5);
        let user_cap = user.fps_cap();
        // The floor is a floor, not a lift: a target already below it stays.
        let current = user.delay.fps.unwrap_or(reference);
        let fps = (reference / divisor)
            .clamp(MIN_AUTO_FPS.min(user_cap), user_cap)
            .min(current);
        user.delay.fps = Some(fps);
        log::trace!(
            "qos_trace t={} id={id} timeout={elapsed} fps={fps}",
            hbb_common::get_time()
        );
        self.adjust_fps();
    }
}

// Common adjust functions
impl VideoQoS {
    pub fn new_display(&mut self, video_service_name: String) {
        let before = self.latest_quality();
        self.displays
            .insert(video_service_name, DisplayData::default());
        self.on_wan_cap_change(before, false);
    }

    pub fn remove_display(&mut self, video_service_name: &str) {
        let before = self.latest_quality();
        self.displays.remove(video_service_name);
        self.on_wan_cap_change(before, false);
    }

    pub fn update_display_data(&mut self, video_service_name: &str, send_counter: usize) {
        if let Some(display) = self.displays.get_mut(video_service_name) {
            display.send_counter += send_counter;
        }
        // b30 `c`: the internet viewers' ceiling follows the profile in effect (the capture
        // loop then reconfigures a kbps encoder within the second, `check_qos`).
        self.refresh_wan_ceilings(|id| {
            fast::abr_flags(id)
                .ceiling
                .then(fast::wan_ceiling_kbps)
        });
        self.tick_primary();
        self.adjust_fps();
        let abr_enabled = self.in_vbr_state();
        if abr_enabled {
            if self.since(self.adjust_ratio_instant).as_secs() >= ADJUST_RATIO_INTERVAL as u64 {
                let dynamic_screen = self
                    .displays
                    .iter()
                    .any(|d| d.1.send_counter >= ADJUST_RATIO_INTERVAL * DYNAMIC_SCREEN_THRESHOLD);
                self.adjust_ratio(dynamic_screen);
            }
        } else {
            self.ratio = self.latest_quality().ratio();
        }
    }

    #[inline]
    fn highest_fps(&self) -> u32 {
        let fps = self
            .users
            .values()
            .filter(|u| u.counts())
            .map(|u| u.fps_cap())
            .min()
            .unwrap_or(FPS);
        // wan-max-fps protects the internet link, so it holds for every internet viewer, also
        // one the primary viewer rule does not count (the stream it receives runs at this fps).
        let wan_cap = self
            .users
            .values()
            .filter_map(|u| u.wan.and_then(|w| w.max_fps))
            .min();
        wan_cap
            .map_or(fps, |cap| fps.min(cap))
            .clamp(MIN_FPS, MAX_FPS)
    }

    // Get latest quality settings from all users, within the internet viewers' cap
    pub fn latest_quality(&self) -> Quality {
        // Primary viewer rule: the latest choice among the primary viewers, if any made one.
        let latest = |primary_only: bool| {
            self.users
                .values()
                .filter(|u| !primary_only || u.counts())
                .filter_map(|u| u.quality)
                .max_by(|a, b| a.0.cmp(&b.0))
        };
        let quality = latest(true)
            .or_else(|| latest(false))
            .unwrap_or((0, Quality::Balanced))
            .1;
        match (quality, self.wan_ratio_cap()) {
            (Quality::Custom(r), Some(cap)) if r > cap => Quality::Custom(cap),
            _ => quality,
        }
    }

    /// The highest custom ratio while an internet viewer is connected: the tightest
    /// wan-max-image-quality among them, divided by the displays streamed (every display runs
    /// at the stream's ratio, so the link carries all of them).
    fn wan_ratio_cap(&self) -> Option<f32> {
        let cap = self
            .users
            .values()
            .filter_map(|u| u.wan.and_then(|w| w.max_ratio))
            .reduce(f32::min)?;
        Some((cap / self.displays.len().max(1) as f32).max(BR_MIN))
    }

    /// b30: whether `flag(id)` holds for some internet viewer (`v`: the capture loop's virtual
    /// fps scale cap). LAN viewers never count.
    pub fn any_wan_flag(&self, flag: impl Fn(i32) -> bool) -> bool {
        self.users
            .iter()
            .any(|(id, u)| u.wan.is_some() && flag(*id))
    }

    /// b30 `l`: every one of `conns` (a display's viewers) is an internet viewer for which
    /// `flag(id)` holds; false without viewers or with any LAN viewer.
    pub fn all_wan_flag(&self, conns: &[i32], flag: impl Fn(i32) -> bool) -> bool {
        !conns.is_empty()
            && conns
                .iter()
                .all(|id| self.users.get(id).is_some_and(|u| u.wan.is_some()) && flag(*id))
    }

    /// b30 `c`: every internet viewer's ceiling, `ceiling(id)` (Some(kbps) while the flag is
    /// active for it); LAN viewers have none. Returns whether one changed.
    pub fn refresh_wan_ceilings(&mut self, ceiling: impl Fn(i32) -> Option<u32>) -> bool {
        let mut changed = false;
        for (id, u) in self.users.iter_mut() {
            let c = if u.wan.is_some() { ceiling(*id) } else { None };
            if c != u.ceiling_kbps {
                log::info!("WAN ceiling conn={id} kbps={:?} -> {:?}", u.ceiling_kbps, c);
                u.ceiling_kbps = c;
                changed = true;
            }
        }
        changed
    }

    /// A viewer on an internet address (`caps`), or not (None), as the connection classified it
    /// at login. Joining lowers the ratio to the cap at once and never raises it (a ratio the
    /// delay control has cut below the cap stays); clearing the caps is a quality change.
    pub fn user_wan(&mut self, id: i32, caps: Option<WanCaps>) {
        let before = self.latest_quality();
        let Some(user) = self.users.get_mut(&id) else {
            return;
        };
        user.wan = caps;
        log::info!("WAN conn={id} caps={caps:?}");
        self.on_wan_cap_change(before, caps.is_none());
    }

    // After the internet cap may have changed (viewer or display count): a tighter cap lowers
    // the ratio at once; a looser one raises it only when `raise` (a viewer left), not for a
    // display restarting, so the delay-based ratio is not reset by every encoder restart.
    fn on_wan_cap_change(&mut self, before: Quality, raise: bool) {
        let after = self.latest_quality();
        if after == before {
            return;
        }
        let ratio = after.ratio();
        let to = if raise { ratio } else { self.ratio.min(ratio) };
        log::info!(
            "WAN quality cap {:?} -> {:?} ({} displays), ratio {:.3} -> {:.3}",
            before,
            after,
            self.displays.len(),
            self.ratio,
            to
        );
        if to != self.ratio {
            self.ratio = to;
            self.fast_epoch = self.fast_epoch.wrapping_add(1);
            self.fast_cut_pending = None;
            self.users.values_mut().for_each(|u| u.fast_ratio = None);
        }
    }

    // Lowest ratio the latest quality allows: keeps about 1Mbps at high resolutions.
    fn min_ratio(&self) -> f32 {
        let current_bitrate = self.bitrate();
        let ratio_1mbps = if current_bitrate > 0 {
            Some((self.ratio * 1000.0 / current_bitrate as f32).max(BR_MIN_HIGH_RESOLUTION))
        } else {
            None
        };
        match self.latest_quality() {
            Quality::Best => {
                let mut min = BR_BEST / 2.5;
                if let Some(ratio_1mbps) = ratio_1mbps {
                    if min > ratio_1mbps {
                        min = ratio_1mbps;
                    }
                }
                min.max(BR_MIN)
            }
            Quality::Balanced => {
                let mut min = (BR_BALANCED / 2.0).min(0.4);
                if let Some(ratio_1mbps) = ratio_1mbps {
                    if min > ratio_1mbps {
                        min = ratio_1mbps;
                    }
                }
                min.max(BR_MIN_HIGH_RESOLUTION)
            }
            Quality::Low | Quality::Custom(_) => BR_MIN_HIGH_RESOLUTION,
        }
    }

    // Whether congestion can still be answered with a lower bitrate.  Within two
    // percent of the floor another step is not worth waiting a cooldown for.
    fn can_reduce_bitrate(&self) -> bool {
        self.in_vbr_state() && !self.displays.is_empty() && self.ratio > self.min_ratio() * 1.02
    }

    // Every ratio adjustment starts a new window for the dynamic screen counters.
    fn reset_send_counters(&mut self) {
        self.displays.values_mut().for_each(|d| d.send_counter = 0);
    }

    // Adjust quality ratio based on network delay and screen changes
    fn adjust_ratio(&mut self, dynamic_screen: bool) {
        if !self.in_vbr_state() {
            return;
        }
        // Get maximum delay from all users
        let max_delay = self
            .users
            .values()
            .filter(|u| u.counts())
            .map(|u| u.delay.avg_delay())
            .max();
        let Some(max_delay) = max_delay else {
            return;
        };
        // Each viewer judges its own delay; the stream takes the most conservative
        // step any viewer asks for.
        let reduction = self
            .users
            .values()
            .filter(|u| u.counts())
            .filter_map(|u| u.delay.ratio_reduction())
            .reduce(f32::min);
        // Fast mode: the estimators own increases; this loop stays a backstop for cuts, except
        // right after a fast cut (one queue is not cut twice).
        if self.fast_live() {
            let after_fast_cut = self
                .fast_cut_at
                .is_some_and(|t| self.since(t) < FAST_SUPPRESS_CUTS);
            if reduction.is_none() || after_fast_cut {
                // No cooldown either: a confirmed reduction later is acted on at once.
                self.reset_send_counters();
                return;
            }
        }
        if reduction.is_none() && max_delay >= DELAY_THRESHOLD_150MS {
            // Elevated but unconfirmed: no change, and no cooldown either, so a
            // confirmation on the next reply is acted on at once.
            self.reset_send_counters();
            return;
        }

        let target_ratio = self.latest_quality().ratio();
        let current_ratio = self.ratio;
        let current_bitrate = self.bitrate();

        // Calculate ratio for adding 150kbps bandwidth
        let ratio_add_150kbps = if current_bitrate > 0 {
            Some((current_bitrate + 150) as f32 * current_ratio / current_bitrate as f32)
        } else {
            None
        };

        let min = self.min_ratio();
        let max = target_ratio * MAX_BR_MULTIPLE;

        let mut v = current_ratio;

        // Three bad replies in a row confirm congestion; with a bitrate-targeted
        // encoder the bitrate is then the only thing that drains the queue, so it
        // comes down hard.  Increases need every viewer below the threshold.
        if let Some(factor) = reduction {
            v = current_ratio * factor;
        } else if max_delay < 50 {
            if dynamic_screen {
                v = current_ratio * 1.15;
            }
        } else if max_delay < 100 {
            if dynamic_screen {
                v = current_ratio * 1.1;
            }
        } else if dynamic_screen {
            v = current_ratio * 1.05;
        }

        // Limit quality increase rate for better stability
        if let Some(ratio_add_150kbps) = ratio_add_150kbps {
            if v > ratio_add_150kbps
                && ratio_add_150kbps > current_ratio
                && current_ratio >= BR_SPEED
            {
                v = ratio_add_150kbps;
            }
        }

        if reduction.is_some() {
            for user in self.users.values_mut() {
                if user.delay.needs_bitrate_reduction()
                    && user.delay.replies_after_bitrate_reduction.is_none()
                {
                    // One outstanding probe may have started before the bitrate change.
                    user.delay.replies_after_bitrate_reduction =
                        Some(if v.clamp(min, max) < current_ratio {
                            0
                        } else {
                            2
                        });
                }
            }
        }
        if self.fast_live() && v.clamp(min, max) < current_ratio {
            log::info!(
                "FASTABR backstop cut ratio={:.3}->{:.3}",
                current_ratio,
                v.clamp(min, max)
            );
        }
        self.ratio = v.clamp(min, max);
        self.reset_send_counters();
        self.adjust_ratio_instant = self.now();
    }

    // Adjust fps based on network delay and user response time
    fn adjust_fps(&mut self) {
        let highest_fps = self.highest_fps();
        // Get minimum fps from all users
        let mut fps = self
            .users
            .values()
            .filter(|u| u.counts())
            .map(|u| u.delay.fps.unwrap_or(INIT_FPS))
            .min()
            .unwrap_or(INIT_FPS);

        // Every viewer inside its first second keeps the stream at INIT_FPS to
        // ensure stability; each viewer carries its own start-up clock.
        if self.users.values().any(|u| {
            u.counts()
                && u.joined_at
                    .is_some_and(|joined| self.since(joined).as_secs() < 1)
        }) {
            fps = fps.min(INIT_FPS);
        }

        // Ensure fps stays within valid range
        self.fps = fps.clamp(MIN_FPS, highest_fps);
    }
}

// Primary viewer rule (roadmap M18): see primary.rs.
impl VideoQoS {
    /// Once per second (every display's capture loop calls update_display_data each second):
    /// read the option and the connections' gates, take the primary set and the LAGGING
    /// connections. With the rule off and not in force before, only the option is read.
    fn tick_primary(&mut self) {
        if self
            .primary_tick_at
            .is_some_and(|t| self.since(t) < Duration::from_millis(900))
        {
            return;
        }
        self.primary_tick_at = Some(self.now());
        // Unit tests drive apply_primary directly; the host's option and gates stay out.
        if cfg!(test) {
            return;
        }
        let rule = primary::rule_option();
        if !rule && !self.primary_rule {
            return;
        }
        let mut infos = primary::take_infos();
        if !self.primary_rule {
            // Counters from before the rule was on are not evidence.
            for i in infos.values_mut() {
                i.peak = 0;
                i.dropped = 0;
                i.runs = 0;
            }
        }
        self.apply_primary(rule, &infos);
    }

    fn apply_primary(&mut self, rule: bool, infos: &HashMap<i32, primary::GateInfo>) {
        let quality_before = self.latest_quality();
        let mut lagging = HashSet::new();
        self.primary_rule = rule;
        if rule {
            let set = primary::primary_set(self.users.keys().copied(), infos);
            // Someone is primary by control and input; the others may lag.
            let by_input = set.len() < self.users.len();
            let stream_ratio = self.ratio;
            for (id, u) in self.users.iter_mut() {
                u.rule = true;
                let is_primary = set.contains(id);
                if is_primary || !by_input {
                    u.policy.reset(true);
                    continue;
                }
                u.policy.primary = false;
                let info = infos.get(id).copied().unwrap_or_default();
                // Behind the stream: its queue reached the drop level or it is dropping, its
                // delay probe is out or confirms a queue, or its own estimator wants much less.
                let behind = info.peak >= primary::LAG_QUEUE_FRAMES
                    || info.dropped > 0
                    || u.delay.stall_ticks > 0
                    || u.delay.needs_bitrate_reduction()
                    || u
                        .fast_ratio
                        .is_some_and(|r| r < primary::LAG_TARGET_SHARE * stream_ratio);
                u.policy.second(behind, &info);
                if u.policy.lagging {
                    lagging.insert(*id);
                }
            }
        } else {
            for u in self.users.values_mut() {
                u.rule = false;
                u.policy.reset(true);
            }
        }
        primary::publish_lagging(&lagging);
        let quality = self.latest_quality();
        if quality != quality_before {
            // The primary viewers' quality choice takes over, as a quality choice does.
            self.ratio = quality.ratio();
            self.fast_epoch = self.fast_epoch.wrapping_add(1);
            self.fast_cut_pending = None;
            self.users.values_mut().for_each(|u| u.fast_ratio = None);
        }
        self.adjust_fps();
        self.log_primary(&lagging);
    }

    // One line per change of the rule, the primary set or the LAGGING set; drop counts every
    // 10 s for the connections that dropped frames.
    fn log_primary(&mut self, lagging: &HashSet<i32>) {
        let ids = |f: &dyn Fn(&UserData) -> bool| {
            let mut v: Vec<i32> = self
                .users
                .iter()
                .filter(|(_, u)| f(u))
                .map(|(id, _)| *id)
                .collect();
            v.sort_unstable();
            v
        };
        let state = if self.primary_rule {
            let mut lag: Vec<i32> = lagging.iter().copied().collect();
            lag.sort_unstable();
            format!(
                "rule=on primary={:?} secondary={:?} lagging={:?}",
                ids(&|u| u.policy.primary),
                ids(&|u| !u.policy.primary),
                lag
            )
        } else {
            "rule=off".to_owned()
        };
        if state != self.primary_logged {
            log::info!(
                "PRIMARY {} fps={} ratio={:.3} quality={:?}",
                state,
                self.fps,
                self.ratio,
                self.latest_quality()
            );
            self.primary_logged = state;
        }
        if self
            .primary_drops_logged_at
            .is_some_and(|t| self.since(t) < Duration::from_secs(10))
        {
            return;
        }
        self.primary_drops_logged_at = Some(self.now());
        let mut drops: Vec<(i32, (u32, u32, u32), bool)> = self
            .users
            .iter_mut()
            .filter_map(|(id, u)| {
                let lagging = u.policy.lagging;
                u.policy.take_drops().map(|d| (*id, d, lagging))
            })
            .collect();
        drops.sort_unstable_by_key(|d| d.0);
        for (id, (frames, runs, peak), lagging) in drops {
            log::info!(
                "PRIMARY drops conn={id} frames={frames} runs={runs} peak_queue={peak} lagging={lagging}"
            );
        }
    }
}

#[derive(Default, Debug, Clone)]
struct RttCalculator {
    baseline: Option<u32>,
    samples: VecDeque<u32>,
}

impl RttCalculator {
    const WINDOW_SAMPLES: usize = 20;
    const MAX_INCREASE_MS: u32 = 50;

    pub fn update(&mut self, delay: u32) {
        if self.samples.len() >= Self::WINDOW_SAMPLES {
            self.samples.pop_front();
        }
        self.samples.push_back(delay);
        let baseline = self.baseline.unwrap_or(delay).min(delay);
        self.baseline = Some(baseline);

        if self.samples.len() < Self::WINDOW_SAMPLES {
            return;
        }
        let half = Self::WINDOW_SAMPLES / 2;
        let older_min = self.samples.iter().take(half).min().copied();
        let recent_min = self.samples.iter().skip(half).min().copied();
        let (Some(older_min), Some(recent_min)) = (older_min, recent_min) else {
            return;
        };
        // A rising floor can be a growing queue. Allow 10 ms of probe granularity,
        // but wait for it to settle before forgetting the old baseline.
        if recent_min > older_min.saturating_add(10) {
            return;
        }
        let rise = older_min.min(recent_min).saturating_sub(baseline);
        if rise > 0 {
            self.baseline = Some(baseline + (rise / 2).clamp(1, Self::MAX_INCREASE_MS));
        }
    }

    pub fn get_rtt(&self) -> Option<u32> {
        self.baseline
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stable_qos() -> VideoQoS {
        let mut qos = VideoQoS::default();
        qos.advance_ms(2000);
        qos.users.insert(1, UserData::default());
        for _ in 0..12 {
            qos.user_network_delay(1, 10);
        }
        assert_eq!(qos.fps(), FPS);
        qos
    }

    #[test]
    fn isolated_delay_spike_does_not_lower_fps() {
        let mut qos = stable_qos();
        for delay in [800, 10, 10, 10] {
            qos.user_network_delay(1, delay);
            assert_eq!(qos.fps(), FPS);
        }
    }

    #[test]
    fn occasional_spikes_do_not_accumulate_congestion() {
        let mut qos = stable_qos();
        for delay in [800, 10, 10].repeat(20) {
            qos.user_network_delay(1, delay);
            assert_eq!(qos.fps(), FPS);
        }
    }

    #[test]
    fn sustained_delay_reduces_fps_gradually() {
        let mut qos = stable_qos();
        for expected_fps in [30, 30, 24, 24, 24, 20] {
            qos.user_network_delay(1, 800);
            assert_eq!(qos.fps(), expected_fps);
        }
    }

    #[test]
    fn delay_history_keeps_two_samples() {
        let mut delay = UserDelay::default();
        for sample in [1, 2, 3] {
            delay.add_delay(sample);
        }
        assert_eq!(delay.delay_history.len(), HISTORY_DELAY_LEN);
    }

    #[test]
    fn response_timeout_halves_fps_for_each_second_outstanding() {
        let mut qos = stable_qos();
        for (elapsed, expected) in [(2001, 15), (3001, 7), (4001, 5), (5001, 5), (6001, 5)] {
            qos.user_delay_response_elapsed(1, elapsed);
            assert_eq!(qos.fps(), expected, "{elapsed} ms outstanding");
        }
    }

    #[test]
    fn severe_delay_does_not_wait_for_another_reply() {
        let mut qos = stable_qos();
        qos.user_network_delay(1, 1200);
        assert_eq!(qos.fps(), 15);
    }

    #[test]
    fn response_timeout_recovers_in_two_good_replies() {
        let mut qos = stable_qos();
        qos.user_delay_response_elapsed(1, 3000);
        assert_eq!(qos.fps(), 7);
        qos.user_network_delay(1, 3200);
        assert_eq!(
            qos.fps(),
            7,
            "the late reply belongs to the stall that was braked"
        );
        qos.user_delay_response_elapsed(1, 0);
        qos.user_network_delay(1, 10);
        assert_eq!(
            qos.fps(),
            8,
            "one good reply must not restore the full frame rate"
        );
        qos.user_network_delay(1, 10);
        assert_eq!(
            qos.fps(),
            FPS,
            "the second good reply restores the frame rate"
        );
        qos.user_network_delay(1, 10);
        assert_eq!(qos.fps(), FPS, "the third keeps the restored frame rate");
    }

    #[test]
    fn restore_aims_lower_after_a_restore_that_congested() {
        let mut qos = stable_qos();
        for _ in 0..2 {
            qos.user_network_delay(1, 1200);
        }
        assert_eq!(qos.fps(), 8);
        qos.user_network_delay(1, 10);
        qos.user_network_delay(1, 10);
        assert_eq!(qos.fps(), FPS);
        // The restored level congests at once, so the next restore aims lower.
        for _ in 0..3 {
            qos.user_network_delay(1, 400);
        }
        assert!(qos.fps() < FPS);
        qos.user_network_delay(1, 10);
        qos.user_network_delay(1, 10);
        assert!(
            qos.fps() < FPS,
            "no return to the level that failed: {}",
            qos.fps()
        );
        qos.user_network_delay(1, 10);
        assert_eq!(qos.fps(), FPS, "ordinary recovery can still reach the cap");
    }

    #[test]
    fn custom_fps_limit_applies_during_delay_spike() {
        let mut qos = stable_qos();
        qos.user_custom_fps(1, 12);
        qos.user_network_delay(1, 800);
        assert_eq!(qos.fps(), 12);
    }

    mod adaptation;
    mod baseline;
    mod fast_live;
    mod invariants;
    mod jitter;
    mod kbps_and_gate;
    mod primary_rule;
    mod recovery;
    mod robustness;
    mod sim;
    mod smoke;
    mod startup;
    mod wan;
}

/// b30 (area 5): `c`, the internet ceiling.
#[cfg(test)]
mod b30_tests {
    use super::*;

    // One internet viewer at custom quality 2.0 on an encoder that takes kbps, whose curve is
    // `per_ratio` kbps per unit of ratio, without `wan-max-kbps`.
    fn kbps_session(per_ratio: f32) -> VideoQoS {
        let mut qos = VideoQoS::default();
        qos.users.insert(
            1,
            UserData {
                quality: Some((0, Quality::Custom(2.0))),
                ..Default::default()
            },
        );
        qos.new_display("first".to_owned());
        qos.set_support_changing_quality("first", true);
        qos.abr_config = true;
        qos.set_bitrate_curve(Some(Box::new(move |r| (per_ratio * r) as u32)));
        qos.set_kbps_encoder(true);
        qos.user_wan(1, Some(WanCaps::default()));
        qos.ratio = 2.0;
        let kbps = qos.curve_kbps(2.0).unwrap();
        qos.store_bitrate_at(kbps, 2.0);
        qos
    }

    #[test]
    fn b30_abr_ceiling_option_default_and_clamp() {
        assert_eq!(fast::wan_ceiling_from(""), 8000);
        assert_eq!(fast::wan_ceiling_from("abc"), 8000);
        assert_eq!(fast::wan_ceiling_from("0"), 8000);
        assert_eq!(fast::wan_ceiling_from("3000"), 4800);
        assert_eq!(fast::wan_ceiling_from(" 6000 "), 6000);
        assert_eq!(fast::wan_ceiling_from("20000"), 10_000);
    }

    #[test]
    fn b30_abr_ceiling_follows_profile_flips_without_restart() {
        let mut qos = kbps_session(3300.0);
        let (ratio, epoch) = (qos.ratio, qos.fast_epoch);
        // Profile without `c`: the encoder's own curve.
        assert!(!qos.refresh_wan_ceilings(|_| None));
        assert_eq!(qos.curve_kbps(2.0), Some(6600));
        // Flip to a profile with `c`: the cap stands for the ceiling; the ratio, and with it
        // the encoder (only its kbps is set again, `check_qos`), and the fast epoch stay.
        assert!(qos.refresh_wan_ceilings(|_| Some(8000)));
        assert_eq!(qos.curve_kbps(2.0), Some(8000));
        assert_eq!(qos.curve_kbps(1.0), Some(4000));
        // `check_qos` sets the encoder's kbps within the second and stores it.
        let kbps = qos.curve_kbps(qos.ratio).unwrap();
        qos.store_bitrate_at(kbps, qos.ratio);
        assert_eq!(qos.fast_context(1, true).ceil_kbps, 8000);
        assert!(!qos.refresh_wan_ceilings(|_| Some(8000)));
        assert_eq!((qos.ratio, qos.fast_epoch), (ratio, epoch));
        // And back.
        assert!(qos.refresh_wan_ceilings(|_| None));
        assert_eq!(qos.curve_kbps(2.0), Some(6600));
        assert_eq!((qos.ratio, qos.fast_epoch), (ratio, epoch));
        // The ceiling wins over wan-max-kbps while `c` is active.
        qos.user_wan(
            1,
            Some(WanCaps {
                max_kbps: Some(6000),
                ..Default::default()
            }),
        );
        assert_eq!(qos.curve_kbps(2.0), Some(6000));
        qos.refresh_wan_ceilings(|_| Some(5000));
        assert_eq!(qos.curve_kbps(2.0), Some(5000));
    }

    #[test]
    fn b30_abr_ceiling_never_on_lan_viewers() {
        let mut qos = kbps_session(3300.0);
        qos.user_wan(1, None);
        assert!(!qos.refresh_wan_ceilings(|_| Some(5000)));
        assert_eq!(qos.curve_kbps(2.0), Some(6600));
        // An encoder on the ratio path ignores it, as it ignores wan-max-kbps.
        let mut qos = kbps_session(3300.0);
        qos.refresh_wan_ceilings(|_| Some(5000));
        qos.set_kbps_encoder(false);
        assert_eq!(qos.curve_kbps(2.0), Some(6600));
    }
}
