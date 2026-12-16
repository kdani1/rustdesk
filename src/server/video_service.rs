// 24FPS (actually 23.976FPS) is what video professionals ages ago determined to be the
// slowest playback rate that still looks smooth enough to feel real.
// Our eyes can see a slight difference and even though 30FPS actually shows
// more information and is more realistic.
// 60FPS is commonly used in game, teamviewer 12 support this for video editing user.

// how to capture with mouse cursor:
// https://docs.microsoft.com/zh-cn/windows/win32/direct3ddxgi/desktop-dup-api?redirectedfrom=MSDN

// RECORD: The following Project has implemented audio capture, hardware codec and mouse cursor drawn.
// https://github.com/PHZ76/DesktopSharing

// dxgi memory leak issue
// https://stackoverflow.com/questions/47801238/memory-leak-in-creating-direct2d-device
// but per my test, it is more related to AcquireNextFrame,
// https://forums.developer.nvidia.com/t/dxgi-outputduplication-memory-leak-when-using-nv-but-not-amd-drivers/108582

// to-do:
// https://slhck.info/video/2017/03/01/rate-control.html

use super::{display_service::check_display_changed, service::ServiceTmpl, video_qos::VideoQoS, *};
#[cfg(target_os = "linux")]
use crate::common::SimpleCallOnReturn;
#[cfg(target_os = "linux")]
use crate::platform::linux::is_x11;
use crate::privacy_mode::{get_privacy_mode_conn_id, INVALID_PRIVACY_MODE_CONN_ID};
#[cfg(windows)]
use crate::{
    platform::windows::is_process_consent_running,
    privacy_mode::{is_current_privacy_mode_impl, PRIVACY_MODE_IMPL_WIN_MAG},
    ui_interface::is_installed,
};
use hbb_common::{
    anyhow::anyhow,
    config,
    tokio::sync::{
        mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender},
        Mutex as TokioMutex,
    },
};
#[cfg(feature = "hwcodec")]
use scrap::hwcodec::{HwRamEncoder, HwRamEncoderConfig};
#[cfg(feature = "vram")]
use scrap::vram::{VRamEncoder, VRamEncoderConfig};
#[cfg(not(windows))]
use scrap::Capturer;
use scrap::{
    aom::AomEncoderConfig,
    codec::{Encoder, EncoderCfg},
    record::{Recorder, RecorderContext},
    vpxcodec::{VpxEncoderConfig, VpxVideoCodecId},
    CodecFormat, Display, EncodeInput, TraitCapturer, TraitPixelBuffer,
};
#[cfg(windows)]
use std::io::ErrorKind::ConnectionReset;
#[cfg(windows)]
use std::sync::Once;
use std::{
    collections::HashSet,
    io::ErrorKind::WouldBlock,
    ops::{Deref, DerefMut},
    time::{self, Duration, Instant},
};

pub const OPTION_REFRESH: &'static str = "refresh";
/// A live UDP lane lost frames of this display and wants a key frame. With
/// enable-refresh-keyframe a forced key frame that is never counted as a viewer's refresh (no
/// M13 escalation to a restart), else a refresh as before.
pub const OPTION_LANE_KEY: &'static str = "lane_key";
/// b23 GDR: a live UDP lane lost frames of this display and its viewer takes an intra-refresh
/// wave: one when the encoder has them and the wave budget allows, else `OPTION_LANE_KEY`.
pub const OPTION_LANE_WAVE: &'static str = "lane_wave";

/// One encoded message as the capture loop saw it: any key frame in it, and its size.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Encoded {
    pub key: bool,
    pub bytes: usize,
}

/// Roadmap M22: reference frame invalidations since the last recovery frame of this capture loop
/// (Windows monitors with `enable-nvenc-rfi=Y`; never set elsewhere). See docs/UDP-VIDEO.md.
#[derive(Default)]
struct RfiPending {
    // The oldest pts invalidated from: the recovery frame references only older frames.
    bound: Option<i64>,
}

#[cfg_attr(not(windows), allow(dead_code))]
impl RfiPending {
    fn on_invalidated(&mut self, from_pts: i64) {
        self.bound = Some(self.bound.map_or(from_pts, |b| b.min(from_pts)));
    }

    fn pending(&self) -> bool {
        self.bound.is_some()
    }

    fn clear(&mut self) {
        self.bound = None;
    }

    /// After an encode: the bound to register when the encoder made the recovery point. The
    /// encoder's flag is read every time, so a recovery point whose wait was dropped (a key frame
    /// went out instead) never marks a later frame.
    fn take(&mut self, encoder: &mut Encoder) -> Option<i64> {
        if encoder.take_recovery_point() {
            self.bound.take()
        } else {
            None
        }
    }

    /// A key frame went out: it repairs every loss, no recovery point is needed any more.
    fn on_sent(&mut self, encoded: &Encoded) {
        if encoded.key {
            self.bound = None;
        }
    }
}

// `bail!("SWITCH")` that names its reason for the `LATENCY switch` line (latency_stats.rs).
macro_rules! bail_switch {
    ($reason:expr) => {{
        super::latency_stats::note_switch($reason);
        bail!("SWITCH");
    }};
}

mod static_refresh;

#[cfg(windows)]
const DXGI_RECOVERY_LIMIT: usize = 3;
#[cfg(windows)]
const DXGI_RECOVERY_WINDOW: Duration = Duration::from_secs(10);
#[cfg(windows)]
const DXGI_RECOVERY_FRAME_GRACE: Duration = Duration::from_secs(2);
// A new DXGI capturer that has produced no image for this long falls back to GDI. Upstream fell
// back after 4 empty waits (~70 ms), which a fullscreen game switching display modes hits on
// every switch, leaving the session on GDI (~36 ms per 1440p grab, ~25 fps) until a restart.
#[cfg(windows)]
const NO_IMAGE_GDI_AFTER: Duration = Duration::from_secs(2);
// After a fallback to GDI (not forced by option or portable service), DXGI is tried again after
// these delays, per display; a DXGI run that lasts `DXGI_RETRY_RESET_AFTER` resets the backoff.
// Every failed try costs the viewer `NO_IMAGE_GDI_AFTER` of frozen picture (the stream stops
// while DXGI is given its chance), so a display that keeps failing is asked less and less often.
#[cfg(windows)]
const DXGI_RETRY_BACKOFF: [Duration; 6] = [
    Duration::from_secs(3),
    Duration::from_secs(10),
    Duration::from_secs(30),
    Duration::from_secs(60),
    Duration::from_secs(120),
    Duration::from_secs(300),
];
// With no monitor attached at all (a headless PC: monitor switched off or unplugged) DXGI has
// no output that delivers images, so retrying only freezes the picture: measured, one 2.3 s
// gap every 64 s for a whole session. While headless, DXGI is not retried; the monitor count
// is looked at again this often, and a monitor that appears is tried at once.
#[cfg(windows)]
const DXGI_HEADLESS_RECHECK: Duration = Duration::from_secs(5);
#[cfg(windows)]
const DXGI_RETRY_RESET_AFTER: Duration = Duration::from_secs(30);

/// b25: the captured output has no active monitor behind it (a sleeping monitor Windows still
/// lists, or the ghost of a virtual display after its plug-out): DXGI delivers no image from it,
/// so retrying only freezes the picture. Before b25 this was "no monitor device at all", which a
/// virtual display's own monitor, or a ghost next to it, made wrong both ways.
#[cfg(windows)]
fn no_real_monitor(display_name: &str) -> bool {
    crate::platform::windows::output_has_monitor(display_name) == Some(false)
}

// display name -> index into `DXGI_RETRY_BACKOFF`. A display has an entry from its first
// DXGI failure (level 0) until a DXGI run that lasts `DXGI_RETRY_RESET_AFTER`.
#[cfg(windows)]
fn dxgi_retry_level() -> &'static Mutex<HashMap<String, usize>> {
    static LEVEL: std::sync::OnceLock<Mutex<HashMap<String, usize>>> = std::sync::OnceLock::new();
    LEVEL.get_or_init(Default::default)
}

// Displays that had a "dxgi_vram" restart and no DXGI run lasting `DXGI_RETRY_RESET_AFTER` since.
#[cfg(all(windows, feature = "vram"))]
fn dxgi_vram_tried() -> &'static Mutex<HashSet<String>> {
    static TRIED: std::sync::OnceLock<Mutex<HashSet<String>>> = std::sync::OnceLock::new();
    TRIED.get_or_init(Default::default)
}

// b26: how long the input stays unscaled after an in-place mode change before "rfi_restore"
// restarts; a fullscreen game sets several modes within about a second.
#[cfg_attr(not(all(windows, feature = "vram")), allow(dead_code))]
const RFI_RESTORE_SETTLE: Duration = Duration::from_secs(2);

/// b26: an encoder opened for a scaled input has no RFI (FFmpeg blit). An in-place mode change
/// that makes the input unscaled keeps it; the capture loop restarts once the unscaled state has
/// held `RFI_RESTORE_SETTLE`, so the encoder is chosen again. Once per scaled -> unscaled change.
#[cfg_attr(not(all(windows, feature = "vram")), allow(dead_code))]
struct RfiRestore {
    scaled: bool,
    unscaled_at: Option<Instant>,
}

#[cfg_attr(not(all(windows, feature = "vram")), allow(dead_code))]
impl RfiRestore {
    fn new(scaled: bool) -> Self {
        Self {
            scaled,
            unscaled_at: None,
        }
    }

    /// The input is `scaled` now. True while it has been unscaled for `RFI_RESTORE_SETTLE` after
    /// being scaled, until `done`.
    fn settled(&mut self, scaled: bool, now: Instant) -> bool {
        if scaled {
            self.scaled = true;
            self.unscaled_at = None;
            return false;
        }
        if std::mem::take(&mut self.scaled) {
            self.unscaled_at = Some(now);
        }
        matches!(self.unscaled_at, Some(at) if now.saturating_duration_since(at) >= RFI_RESTORE_SETTLE)
    }

    /// Looked at: nothing more until the input is scaled and unscaled again.
    fn done(&mut self) {
        self.unscaled_at = None;
    }

    /// b26: not decided now (no internet viewer or lane yet, GDI): look again after another
    /// `RFI_RESTORE_SETTLE` while the input stays unscaled.
    fn retry(&mut self, now: Instant) {
        self.unscaled_at = Some(now);
    }
}

/// b30 `l` (B30-SPEC 1.3): the live resolution ladder's lower rung. The upper rung is the size
/// the stream would have without it.
pub(super) const LADDER_LOW: (i32, i32) = (1280, 720);
/// Down when the applied bitrate stays at or under this for `LADDER_DOWN_AFTER`.
const LADDER_DOWN_KBPS: u32 = 3000;
const LADDER_DOWN_AFTER: Duration = Duration::from_secs(10);
/// Up when it stays at or above this for `LADDER_UP_AFTER`.
const LADDER_UP_KBPS: u32 = 4500;
const LADDER_UP_AFTER: Duration = Duration::from_secs(30);
/// At least this long on a rung (a switch the flag or a LAN viewer forces up excepted).
const LADDER_DWELL: Duration = Duration::from_secs(30);
/// The 4th switch within 5 minutes locks the lower rung for the session: a down that is the 4th
/// locks after it, an up that would be the 4th is not made and locks.
const LADDER_LOCK_SWITCHES: usize = 4;
const LADDER_LOCK_WINDOW: Duration = Duration::from_secs(300);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LadderStep {
    Down,
    Up,
}

/// b30 `l`: one display's live ladder, kept across its capture loop's restarts (each switch is
/// one restart: the new encoder's first frame is the switch's one key frame).
#[derive(Debug, Default, Clone)]
pub(super) struct LiveLadder {
    /// On the lower rung (what the next encoder opens at).
    low: bool,
    below_since: Option<Instant>,
    above_since: Option<Instant>,
    last_switch: Option<Instant>,
    switches: std::collections::VecDeque<Instant>,
    locked: bool,
    /// The connections the session started with; a set with none of them is a new session.
    conns: Vec<i32>,
    /// The last tick found the ladder eligible (`ladder_limit` applies the rung only then).
    eligible: bool,
}

impl LiveLadder {
    pub(super) fn low(&self) -> bool {
        self.low
    }

    pub(super) fn locked(&self) -> bool {
        self.locked
    }

    fn switch(&mut self, now: Instant, low: bool) {
        self.low = low;
        self.last_switch = Some(now);
        self.switches.push_back(now);
        self.below_since = None;
        self.above_since = None;
    }

    /// Once a second: the viewers `conns`, the applied bitrate (configured kbps), and whether
    /// the ladder may run (`eligible`: every viewer internet with `l`, a scalable encoder).
    /// Some(step) when the encoder has to reopen at the other rung.
    pub(super) fn tick(
        &mut self,
        now: Instant,
        conns: &[i32],
        kbps: u32,
        eligible: bool,
    ) -> Option<LadderStep> {
        if !conns.is_empty() && !conns.iter().any(|c| self.conns.contains(c)) {
            // A new session: its own switch count and lock (the rung is the encoder's; a
            // lower rung the new session is not eligible for goes up below).
            *self = Self {
                low: self.low,
                conns: conns.to_vec(),
                ..Default::default()
            };
        } else {
            // The same session (a reconnect of one of its peers keeps the count and lock).
            for c in conns {
                if !self.conns.contains(c) {
                    self.conns.push(*c);
                }
            }
        }
        self.eligible = eligible;
        while self
            .switches
            .front()
            .is_some_and(|t| now.saturating_duration_since(*t) > LADDER_LOCK_WINDOW)
        {
            self.switches.pop_front();
        }
        if !eligible {
            self.below_since = None;
            self.above_since = None;
            if self.low {
                // LAN viewer, flag off, no scalable encoder: back to the full size at once
                // (counted toward the lock; once locked the ladder stays at full size).
                self.switch(now, false);
                if self.switches.len() >= LADDER_LOCK_SWITCHES {
                    self.locked = true;
                }
                return Some(LadderStep::Up);
            }
            return None;
        }
        let dwell = self
            .last_switch
            .map_or(true, |t| now.saturating_duration_since(t) >= LADDER_DWELL);
        if !self.low {
            self.above_since = None;
            // Locked: no more switches this session (a forced Up may have left it here).
            if self.locked || kbps > LADDER_DOWN_KBPS {
                self.below_since = None;
                return None;
            }
            let since = *self.below_since.get_or_insert(now);
            if now.saturating_duration_since(since) >= LADDER_DOWN_AFTER && dwell {
                self.switch(now, true);
                if self.switches.len() >= LADDER_LOCK_SWITCHES {
                    self.locked = true;
                }
                return Some(LadderStep::Down);
            }
            return None;
        }
        self.below_since = None;
        if self.locked || kbps < LADDER_UP_KBPS {
            self.above_since = None;
            return None;
        }
        let since = *self.above_since.get_or_insert(now);
        if now.saturating_duration_since(since) >= LADDER_UP_AFTER && dwell {
            if self.switches.len() + 1 >= LADDER_LOCK_SWITCHES {
                self.locked = true;
                self.above_since = None;
                return None;
            }
            self.switch(now, false);
            return Some(LadderStep::Up);
        }
        None
    }
}

lazy_static::lazy_static! {
    // b30 `l`: display index -> its live ladder.
    static ref LIVE_LADDERS: Mutex<HashMap<usize, LiveLadder>> = Default::default();
}

/// b30 `l`: the size limit the ladder puts on display `display`'s next encoder, if any.
#[cfg_attr(not(all(windows, feature = "vram")), allow(dead_code))]
fn ladder_limit(display: usize) -> Option<(i32, i32)> {
    LIVE_LADDERS
        .lock()
        .ok()?
        .get(&display)
        .filter(|l| l.low() && l.eligible)
        .map(|_| LADDER_LOW)
}

/// b30 `l` (review): the capture loop of `display` ended with its last viewer; the next session
/// starts at full size with its own count and lock (nothing carries over to a LAN or flags-off
/// session).
#[cfg_attr(not(all(windows, feature = "vram")), allow(dead_code))]
fn ladder_forget(display: usize) {
    if let Ok(mut m) = LIVE_LADDERS.lock() {
        m.remove(&display);
    }
}

/// b30 `l`: one second of display `display`'s ladder; Some(step) restarts its capture loop.
#[cfg_attr(not(all(windows, feature = "vram")), allow(dead_code))]
fn ladder_tick(
    display: usize,
    now: Instant,
    conns: &[i32],
    kbps: u32,
    eligible: bool,
) -> Option<(LadderStep, bool)> {
    let mut m = LIVE_LADDERS.lock().ok()?;
    if !eligible && !m.get(&display).is_some_and(|l| l.low()) {
        // Nothing to undo: no state for displays the ladder never ran on.
        if let Some(l) = m.get_mut(&display) {
            l.tick(now, conns, kbps, false);
        }
        return None;
    }
    let l = m.entry(display).or_default();
    l.tick(now, conns, kbps, eligible).map(|s| (s, l.locked()))
}

#[cfg(windows)]
struct DxgiRecoveryState {
    attempts: usize,
    window_started: Option<Instant>,
    restart_pending: bool,
    fallback_pending: bool,
}

#[cfg(windows)]
impl DxgiRecoveryState {
    fn new() -> Self {
        Self {
            attempts: 0,
            window_started: None,
            restart_pending: false,
            fallback_pending: false,
        }
    }

    fn next_attempt(&mut self) -> Option<usize> {
        if self
            .window_started
            .map(|started| started.elapsed() > DXGI_RECOVERY_WINDOW)
            .unwrap_or(true)
        {
            self.attempts = 0;
            self.window_started = Some(Instant::now());
        }
        if self.attempts >= DXGI_RECOVERY_LIMIT {
            self.fallback_pending = true;
            return None;
        }
        self.attempts += 1;
        self.restart_pending = true;
        Some(self.attempts)
    }

    fn take_restart_pending(&mut self) -> bool {
        std::mem::take(&mut self.restart_pending)
    }

    fn take_fallback_pending(&mut self) -> bool {
        std::mem::take(&mut self.fallback_pending)
    }
}

type FrameFetchedNotifierSender = UnboundedSender<(i32, Option<Instant>)>;
type FrameFetchedNotifierReceiver = Arc<TokioMutex<UnboundedReceiver<(i32, Option<Instant>)>>>;

lazy_static::lazy_static! {
    static ref FRAME_FETCHED_NOTIFIERS: Mutex<HashMap<usize, (FrameFetchedNotifierSender, FrameFetchedNotifierReceiver)>> = Mutex::new(HashMap::default());

    // display_idx -> set of conn id.
    // Used to record which connections need to be notified when
    // 1. A new frame is received from a web client.
    //   Because web client does not send the display index in message `VideoReceived`.
    // 2. The client is closing.
    static ref DISPLAY_CONN_IDS: Arc<Mutex<HashMap<usize, HashSet<i32>>>> = Default::default();
    pub static ref VIDEO_QOS: Arc<Mutex<VideoQoS>> = Default::default();
    pub static ref IS_UAC_RUNNING: Arc<Mutex<bool>> = Default::default();
    pub static ref IS_FOREGROUND_WINDOW_ELEVATED: Arc<Mutex<bool>> = Default::default();
    static ref SCREENSHOTS: Mutex<HashMap<(VideoSource, usize), Screenshot>> = Default::default();
}

struct Screenshot {
    sid: String,
    tx: Sender,
    restore_vram: bool,
}

#[inline]
pub fn notify_video_frame_fetched(display_idx: usize, conn_id: i32, frame_tm: Option<Instant>) {
    if let Some(notifier) = FRAME_FETCHED_NOTIFIERS.lock().unwrap().get(&display_idx) {
        notifier.0.send((conn_id, frame_tm)).ok();
    }
}

#[inline]
pub fn notify_video_frame_fetched_by_conn_id(conn_id: i32, frame_tm: Option<Instant>) {
    let vec_display_idx: Vec<usize> = {
        let display_conn_ids = DISPLAY_CONN_IDS.lock().unwrap();
        display_conn_ids
            .iter()
            .filter_map(|(display_idx, conn_ids)| {
                if conn_ids.contains(&conn_id) {
                    Some(*display_idx)
                } else {
                    None
                }
            })
            .collect()
    };
    let notifiers = FRAME_FETCHED_NOTIFIERS.lock().unwrap();
    for display_idx in vec_display_idx {
        if let Some(notifier) = notifiers.get(&display_idx) {
            notifier.0.send((conn_id, frame_tm)).ok();
        }
    }
}

struct VideoFrameController {
    display_idx: usize,
    cur: Instant,
    send_conn_ids: HashSet<i32>,
}

impl VideoFrameController {
    fn new(display_idx: usize) -> Self {
        Self {
            display_idx,
            cur: Instant::now(),
            send_conn_ids: HashSet::new(),
        }
    }

    fn reset(&mut self) {
        self.send_conn_ids.clear();
    }

    fn set_send(&mut self, tm: Instant, conn_ids: HashSet<i32>) {
        if !conn_ids.is_empty() {
            self.cur = tm;
            self.send_conn_ids = conn_ids;
            DISPLAY_CONN_IDS
                .lock()
                .unwrap()
                .insert(self.display_idx, self.send_conn_ids.clone());
        }
    }

    #[tokio::main(flavor = "current_thread")]
    async fn try_wait_next(&mut self, fetched_conn_ids: &mut HashSet<i32>, timeout_millis: u64) {
        if self.send_conn_ids.is_empty() {
            return;
        }

        let timeout_dur = Duration::from_millis(timeout_millis as u64);
        let receiver = {
            match FRAME_FETCHED_NOTIFIERS
                .lock()
                .unwrap()
                .get(&self.display_idx)
            {
                Some(notifier) => notifier.1.clone(),
                None => {
                    return;
                }
            }
        };
        let mut receiver_guard = receiver.lock().await;
        match tokio::time::timeout(timeout_dur, receiver_guard.recv()).await {
            Err(_) => {
                // break if timeout
                // log::error!("blocking wait frame receiving timeout {}", timeout_millis);
            }
            Ok(Some((id, instant))) => {
                if let Some(tm) = instant {
                    log::trace!("Channel recv latency: {}", tm.elapsed().as_secs_f32());
                }
                fetched_conn_ids.insert(id);
            }
            Ok(None) => {
                // this branch would never be reached
            }
        }
        while !receiver_guard.is_empty() {
            if let Some((id, instant)) = receiver_guard.recv().await {
                if let Some(tm) = instant {
                    log::trace!("Channel recv latency: {}", tm.elapsed().as_secs_f32());
                }
                fetched_conn_ids.insert(id);
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub enum VideoSource {
    Monitor,
    Camera,
}

impl VideoSource {
    pub fn service_name_prefix(&self) -> &'static str {
        match self {
            VideoSource::Monitor => "monitor",
            VideoSource::Camera => "camera",
        }
    }

    pub fn is_monitor(&self) -> bool {
        matches!(self, VideoSource::Monitor)
    }

    pub fn is_camera(&self) -> bool {
        matches!(self, VideoSource::Camera)
    }
}

#[derive(Clone)]
pub struct VideoService {
    sp: GenericService,
    idx: usize,
    source: VideoSource,
    #[cfg(windows)]
    dxgi_recovery_state: Arc<Mutex<DxgiRecoveryState>>,
}

impl Deref for VideoService {
    type Target = ServiceTmpl<ConnInner>;

    fn deref(&self) -> &Self::Target {
        &self.sp
    }
}

impl DerefMut for VideoService {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.sp
    }
}

pub fn get_service_name(source: VideoSource, idx: usize) -> String {
    format!("{}{}", source.service_name_prefix(), idx)
}

pub fn new(source: VideoSource, idx: usize) -> GenericService {
    let _ = FRAME_FETCHED_NOTIFIERS
        .lock()
        .unwrap()
        .entry(idx)
        .or_insert_with(|| {
            let (tx, rx) = unbounded_channel();
            (tx, Arc::new(TokioMutex::new(rx)))
        });
    let vs = VideoService {
        sp: GenericService::new(get_service_name(source, idx), true),
        idx,
        source,
        #[cfg(windows)]
        dxgi_recovery_state: Arc::new(Mutex::new(DxgiRecoveryState::new())),
    };
    let (source, display) = (vs.source, vs.idx);
    GenericService::run(&vs, move |vs: VideoService| {
        let res = run(vs);
        if let Err(err) = &res {
            super::latency_stats::on_restart(source, display, err);
        }
        res
    });
    vs.sp
}

// Capturer object is expensive, avoiding to create it frequently.
fn create_capturer(
    privacy_mode_id: i32,
    display: Display,
    _current: usize,
    _portable_service_running: bool,
) -> ResultType<Box<dyn TraitCapturer>> {
    #[cfg(not(windows))]
    let c: Option<Box<dyn TraitCapturer>> = None;
    #[cfg(windows)]
    let mut c: Option<Box<dyn TraitCapturer>> = None;
    if privacy_mode_id > 0 {
        #[cfg(windows)]
        {
            // Windows Mode 1 can cover every local monitor with overlay windows,
            // but the legacy magnifier capture backend is still single-monitor
            // constrained. Keep display-switch gating aligned with that backend
            // limit, not just the overlay coverage.
            if let Some(c1) = crate::privacy_mode::win_mag::create_capturer(
                privacy_mode_id,
                display.origin(),
                display.width(),
                display.height(),
            )? {
                c = Some(Box::new(c1));
            }
        }
    }

    match c {
        Some(c1) => return Ok(c1),
        None => {
            #[cfg(windows)]
            {
                log::debug!("Create capturer dxgi|gdi");
                return crate::portable_service::client::create_capturer(
                    _current,
                    display,
                    _portable_service_running,
                );
            }
            #[cfg(not(windows))]
            {
                log::debug!("Create capturer from scrap");
                return Ok(Box::new(
                    Capturer::new(display).with_context(|| "Failed to create capturer")?,
                ));
            }
        }
    };
}

// This function works on privacy mode. Windows only for now.
pub fn test_create_capturer(
    privacy_mode_id: i32,
    display_idx: usize,
    timeout_millis: u64,
) -> String {
    let test_begin = Instant::now();
    loop {
        let err = match Display::all() {
            Ok(mut displays) => {
                if displays.len() <= display_idx {
                    anyhow!(
                        "Failed to get display {}, the displays' count is {}",
                        display_idx,
                        displays.len()
                    )
                } else {
                    let display = displays.remove(display_idx);
                    match create_capturer(privacy_mode_id, display, display_idx, false) {
                        Ok(_) => return "".to_owned(),
                        Err(e) => e,
                    }
                }
            }
            Err(e) => e.into(),
        };
        if test_begin.elapsed().as_millis() >= timeout_millis as _ {
            return err.to_string();
        }
        std::thread::sleep(Duration::from_millis(300));
    }
}

// Note: This function is extremely expensive, do not call it frequently.
#[cfg(windows)]
fn check_uac_switch(privacy_mode_id: i32, capturer_privacy_mode_id: i32) -> ResultType<()> {
    if capturer_privacy_mode_id != INVALID_PRIVACY_MODE_CONN_ID
        && is_current_privacy_mode_impl(PRIVACY_MODE_IMPL_WIN_MAG)
    {
        if !is_installed() {
            if privacy_mode_id != capturer_privacy_mode_id {
                if !is_process_consent_running()? {
                    bail!("consent.exe is not running");
                }
            }
            if is_process_consent_running()? {
                bail!("consent.exe is running");
            }
        }
    }
    Ok(())
}

pub(super) struct CapturerInfo {
    pub origin: (i32, i32),
    pub width: usize,
    pub height: usize,
    pub ndisplay: usize,
    pub current: usize,
    pub privacy_mode_id: i32,
    pub _capturer_privacy_mode_id: i32,
    pub capturer: Box<dyn TraitCapturer>,
    /// b25: the platform's device name of the captured display (`\\.\DISPLAY12` on Windows; empty for a
    /// camera). Not the service name ("monitor0"), which stays with the index while the display
    /// behind it changes (a sleeping monitor replaced by our virtual display).
    pub device_name: String,
}

impl Deref for CapturerInfo {
    type Target = Box<dyn TraitCapturer>;

    fn deref(&self) -> &Self::Target {
        &self.capturer
    }
}

impl DerefMut for CapturerInfo {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.capturer
    }
}

fn get_capturer_monitor(
    current: usize,
    portable_service_running: bool,
) -> ResultType<CapturerInfo> {
    #[cfg(target_os = "linux")]
    {
        if !is_x11() {
            return super::wayland::get_capturer_for_display(current);
        }
    }

    let mut displays = Display::all()?;
    let ndisplay = displays.len();
    if ndisplay <= current {
        bail!(
            "Failed to get display {}, displays len: {}",
            current,
            ndisplay
        );
    }

    let display = displays.remove(current);

    #[cfg(target_os = "linux")]
    if let Display::X11(inner) = &display {
        if let Err(err) = inner.get_shm_status() {
            log::warn!(
                "MIT-SHM extension not working properly on select X11 server: {:?}",
                err
            );
        }
    }

    let (origin, width, height) = (display.origin(), display.width(), display.height());
    let name = display.name();
    log::debug!(
        "#displays={}, current={}, origin: {:?}, width={}, height={}, cpus={}/{}, name:{}",
        ndisplay,
        current,
        &origin,
        width,
        height,
        num_cpus::get_physical(),
        num_cpus::get(),
        &name,
    );

    let privacy_mode_id = get_privacy_mode_conn_id().unwrap_or(INVALID_PRIVACY_MODE_CONN_ID);
    #[cfg(not(windows))]
    let capturer_privacy_mode_id = privacy_mode_id;
    #[cfg(windows)]
    let mut capturer_privacy_mode_id = privacy_mode_id;
    #[cfg(windows)]
    {
        if capturer_privacy_mode_id != INVALID_PRIVACY_MODE_CONN_ID
            && is_current_privacy_mode_impl(PRIVACY_MODE_IMPL_WIN_MAG)
        {
            if !is_installed() {
                if is_process_consent_running()? {
                    capturer_privacy_mode_id = INVALID_PRIVACY_MODE_CONN_ID;
                }
            }
        }
    }
    log::debug!(
        "Try create capturer with capturer privacy mode id {}",
        capturer_privacy_mode_id,
    );

    if privacy_mode_id != INVALID_PRIVACY_MODE_CONN_ID {
        if privacy_mode_id != capturer_privacy_mode_id {
            log::info!("In privacy mode, but show UAC prompt window for now");
        } else {
            log::info!("In privacy mode, the peer side cannot watch the screen");
        }
    }
    let capturer = create_capturer(
        capturer_privacy_mode_id,
        display,
        current,
        portable_service_running,
    )?;
    Ok(CapturerInfo {
        origin,
        width,
        height,
        ndisplay,
        current,
        privacy_mode_id,
        _capturer_privacy_mode_id: capturer_privacy_mode_id,
        capturer,
        device_name: name,
    })
}

fn get_capturer_camera(current: usize) -> ResultType<CapturerInfo> {
    let cameras = camera::Cameras::get_sync_cameras();
    let ncamera = cameras.len();
    if ncamera <= current {
        bail!("Failed to get camera {}, cameras len: {}", current, ncamera,);
    }
    let Some(camera) = cameras.get(current) else {
        bail!(
            "Camera of index {} doesn't exist or platform not supported",
            current
        );
    };
    let capturer = camera::Cameras::get_capturer(current)?;
    let (width, height) = (camera.width as usize, camera.height as usize);
    let origin = (camera.x as i32, camera.y as i32);
    let name = &camera.name;
    let privacy_mode_id = get_privacy_mode_conn_id().unwrap_or(INVALID_PRIVACY_MODE_CONN_ID);
    let _capturer_privacy_mode_id = privacy_mode_id;
    log::debug!(
        "#cameras={}, current={}, origin: {:?}, width={}, height={}, cpus={}/{}, name:{}",
        ncamera,
        current,
        &origin,
        width,
        height,
        num_cpus::get_physical(),
        num_cpus::get(),
        name,
    );
    return Ok(CapturerInfo {
        origin,
        width,
        height,
        ndisplay: ncamera,
        current,
        privacy_mode_id,
        _capturer_privacy_mode_id: privacy_mode_id,
        capturer,
        device_name: String::new(),
    });
}
fn get_capturer(
    source: VideoSource,
    current: usize,
    portable_service_running: bool,
) -> ResultType<CapturerInfo> {
    match source {
        VideoSource::Monitor => get_capturer_monitor(current, portable_service_running),
        VideoSource::Camera => get_capturer_camera(current),
    }
}

fn run(vs: VideoService) -> ResultType<()> {
    let mut _raii = Raii::new(vs.idx, vs.sp.name());
    // b25h: 1 ms timer while this capture loop runs (DXGI waits, sleeps, refresh deadlines).
    #[cfg(windows)]
    let _timer_resolution = crate::platform::windows::timer_resolution_1ms();
    // Wayland only support one video capturer for now. It is ok to call ensure_inited() here.
    //
    // ensure_inited() is needed because clear() may be called.
    // to-do: wayland ensure_inited should pass current display index.
    // But for now, we do not support multi-screen capture on wayland.
    #[cfg(target_os = "linux")]
    super::wayland::ensure_inited()?;
    #[cfg(target_os = "linux")]
    let _wayland_call_on_ret = {
        // Increment active display count when starting
        let _display_count = super::wayland::increment_active_display_count();

        SimpleCallOnReturn {
            b: true,
            f: Box::new(|| {
                // Decrement active display count and only clear if this was the last display
                let remaining_count = super::wayland::decrement_active_display_count();
                if remaining_count == 0 {
                    super::wayland::clear();
                }
            }),
        }
    };

    #[cfg(windows)]
    let last_portable_service_running = crate::portable_service::client::running();
    #[cfg(not(windows))]
    let last_portable_service_running = false;

    let display_idx = vs.idx;
    #[cfg(windows)]
    let dxgi_recovery_state = vs.dxgi_recovery_state.clone();
    let sp = vs.sp;
    let mut c = get_capturer(vs.source, display_idx, last_portable_service_running)?;
    #[cfg(windows)]
    // ACCESS_LOST marks the next successful capturer creation as a recovery. This timestamp is
    // consumed once and temporarily holds off the normal WouldBlock-to-GDI fallback, giving the
    // replacement DXGI capturer time to produce its first frame. Normal startup is unaffected.
    let dxgi_recovery_started = dxgi_recovery_state
        .lock()
        .unwrap()
        .take_restart_pending()
        .then(Instant::now);
    #[cfg(windows)]
    if dxgi_recovery_state.lock().unwrap().take_fallback_pending() {
        c.set_gdi();
        log::info!("dxgi recovery exhausted, fall back to gdi");
    }
    #[cfg(windows)]
    if !scrap::codec::enable_directx_capture() && !c.is_gdi() {
        log::info!("disable dxgi with option, fall back to gdi");
        c.set_gdi();
    }
    // Headless and DXGI already failed on this display since the service started: do not make
    // the viewer wait `NO_IMAGE_GDI_AFTER` for an image that cannot come (see
    // DXGI_HEADLESS_RECHECK). The first run after a start still tries DXGI once.
    #[cfg(windows)]
    let started_headless = !c.is_gdi()
        && !last_portable_service_running
        && scrap::codec::enable_directx_capture()
        && Config::get_option(base::config::keys::OPTION_ENABLE_DXGI_RETRY) != "N"
        && vs.source.is_monitor()
        && dxgi_retry_level()
            .lock()
            .unwrap()
            .contains_key(sp.name().as_str())
        && no_real_monitor(&c.device_name);
    #[cfg(windows)]
    if started_headless {
        log::info!("no monitor attached and dxgi failed before, start on gdi");
        super::display_service::set_dxgi_blank(&c.device_name, true);
        c.set_gdi();
        #[cfg(feature = "vram")]
        VRamEncoder::set_fallback_gdi(sp.name(), true);
    }
    // GPU scheduling priority for capture and encode (enable-host-gpu-priority, roadmap M17).
    // Before the encoder is opened: hwcodec reads the priority for devices it creates itself.
    #[cfg(windows)]
    let gpu_priority = crate::platform::windows_gpu_priority::HostGpuPriority::acquire(
        display_idx,
        |priority| c.set_gpu_thread_priority(priority),
    );
    // Internet encoder profile (`wan-encoder-profile`): the nvenc settings this run's encoder
    // opens with, and the join/leave generation they were read at. Checked again once the
    // encoder is open (a viewer joining or leaving meanwhile leaves them unsure) and in the loop.
    let wan_generation_before = scrap::codec::wan_generation();
    let mut wan_encoder_settings = (
        scrap::codec::nvenc_nominal_fps(),
        scrap::codec::nvenc_vbv_frames(),
        scrap::codec::nv_vbv_frames(),
    );
    if scrap::codec::wan_encoder_profile() {
        log::info!(
            "wan encoder profile: {} internet viewer(s), baseline encoder (no virtual framerate, default VBV, refresh restarts)",
            scrap::codec::wan_viewers()
        );
    }
    let mut video_qos = VIDEO_QOS.lock().unwrap();
    let mut spf = video_qos.spf();
    let mut quality = video_qos.ratio();
    let record_incoming = config::option2bool(
        "allow-auto-record-incoming",
        &Config::get_option("allow-auto-record-incoming"),
    );
    let client_record = video_qos.record();
    drop(video_qos);
    // Host stream resolution: the viewers' sizes this encoder opens for (see the loop).
    let mut stream_gen_seen = super::stream_size::viewer_gen();
    let mut stream = super::stream_size::Decision::new(
        display_idx,
        &sp.subscriber_ids(),
        (c.width, c.height),
    );
    let (mut encoder, encoder_cfg, codec_format, use_i444, recorder) = match setup_encoder(
        &c,
        sp.name(),
        quality,
        client_record,
        record_incoming,
        last_portable_service_running,
        vs.source,
        display_idx,
        &mut stream,
    ) {
        Ok(result) => result,
        Err(err) => {
            log::error!("Failed to create encoder: {err:?}, fallback to VP9");
            Encoder::set_fallback(&EncoderCfg::VPX(VpxEncoderConfig {
                width: c.width as _,
                height: c.height as _,
                quality,
                codec: VpxVideoCodecId::VP9,
                keyframe_interval: None,
            }));
            setup_encoder(
                &c,
                sp.name(),
                quality,
                client_record,
                record_incoming,
                last_portable_service_running,
                vs.source,
                display_idx,
                &mut stream,
            )?
        }
    };
    // An internet viewer joined or left while the encoder opened: it may have read either
    // profile, so the loop restarts it on its first pass.
    let mut wan_generation_seen = scrap::codec::wan_generation();
    let mut wan_settings_unsure = wan_generation_seen != wan_generation_before;
    // Capture and encode run on this thread: keep it scheduled under CPU load. Only with a
    // hardware encoder; a software encode at MMCSS priority would take CPU from a game.
    #[cfg(windows)]
    let _mmcss = encoder
        .is_hardware()
        .then(crate::platform::windows::mmcss_capture);
    #[cfg(feature = "vram")]
    c.set_output_texture(encoder.input_texture());
    let encoder_size = stream_encoder_size(&encoder_cfg, &c);
    super::stream_size::on_encoder_open(
        vs.source,
        display_idx,
        &stream,
        encoder_size,
        encoder.scales_input_texture(),
    );
    stream.log();
    // The viewers learn the stream size before its first frame (a texture renderer drops frames
    // of another size).
    #[cfg(all(windows, feature = "vram"))]
    if vs.source.is_monitor() {
        if let Some(display) = super::stream_size::switch_display_due(display_idx) {
            if let Some(msg_out) =
                make_display_changed_msg(display_idx, Some(display.clone()), VideoSource::Monitor)
            {
                let msg_out = Arc::new(msg_out);
                sp.send_shared(msg_out.clone());
                sp.snapshot(move |sps| {
                    sps.send_shared(msg_out.clone());
                    Ok(())
                })?;
                super::stream_size::note_switch_display(VideoSource::Monitor, display_idx, &display);
                log::info!("LATENCY stream_size display={display_idx} switch_display sent at start");
            }
        }
    }
    #[cfg(all(windows, feature = "vram"))]
    let mut redup_budget = super::stream_size::RedupBudget::default();
    #[cfg(target_os = "android")]
    if vs.source.is_monitor() {
        if let Err(e) = check_change_scale(encoder.is_hardware()) {
            try_broadcast_display_changed(&sp, display_idx, &c, true).ok();
            bail!(e);
        }
    }
    #[cfg(windows)]
    if vs.source.is_monitor() {
        announce_privacy_mode_display(&sp, display_idx, &c)?;
    }
    {
        let mut qos = VIDEO_QOS.lock().unwrap();
        qos.store_bitrate_at(encoder.bitrate(), quality);
        qos.set_bitrate_curve(bitrate_curve(&encoder_cfg));
        qos.set_kbps_encoder(encoder.takes_kbps());
    }
    VIDEO_QOS
        .lock()
        .unwrap()
        .set_support_changing_quality(&sp.name(), encoder.support_changing_quality());
    log::info!("initial quality: {quality:?}");

    if sp.is_option_true(OPTION_REFRESH) {
        sp.set_option_bool(OPTION_REFRESH, false);
    }
    // The new encoder's first frame is a key frame.
    if sp.is_option_true(OPTION_LANE_KEY) {
        sp.set_option_bool(OPTION_LANE_KEY, false);
    }
    if sp.is_option_true(OPTION_LANE_WAVE) {
        sp.set_option_bool(OPTION_LANE_WAVE, false);
    }
    #[cfg(windows)]
    let key_tag = encoder_tag(&encoder_cfg, codec_format);
    #[cfg(windows)]
    if vs.source.is_monitor() {
        super::video_qos::primary::on_new_encoder(display_idx, key_tag);
    }

    let mut frame_controller = VideoFrameController::new(display_idx);
    // M22: this loop's pts start from 0, so older RFI requests and recovery frames of this
    // display no longer name its frames.
    if vs.source.is_monitor() {
        crate::udp_video::rfi::reset_display(display_idx);
    }
    let mut rfi = RfiPending::default();
    // b23 GDR: waves this loop started (4 in 5 s escalate to an IDR).
    #[cfg(windows)]
    let mut wave_budget = crate::udp_video::gdr::WaveBudget::default();
    // b30 `l`: when the live ladder last looked.
    #[cfg(all(windows, feature = "vram"))]
    let mut live_ladder_at = Instant::now();
    // b23: the resolution ladder, shadow (stream-ladder), monitors only.
    let mut ladder = if vs.source.is_monitor() {
        super::video_qos::ladder::Ladder::new(
            display_idx,
            encoder_size.0.max(0) as u32,
            encoder_size.1.max(0) as u32,
        )
    } else {
        None
    };

    let start = time::Instant::now();
    let mut last_check_displays = time::Instant::now();
    #[cfg(windows)]
    let mut try_gdi = 1;
    #[cfg(windows)]
    log::info!("gdi: {}", c.is_gdi());
    // When this run fell back from DXGI to GDI (`set_gdi` below or the recovery fallback above),
    // for the periodic DXGI retry. Not for GDI forced by option or the portable service, and not
    // for a camera (its capturer always reports is_gdi, and a "retry" would only restart it).
    #[cfg(windows)]
    let dxgi_retry = vs.source.is_monitor()
        && !last_portable_service_running
        && scrap::codec::enable_directx_capture()
        && Config::get_option(base::config::keys::OPTION_ENABLE_DXGI_RETRY) != "N";
    #[cfg(windows)]
    let mut gdi_fallback_at: Option<Instant> = (dxgi_retry && c.is_gdi()).then(Instant::now);
    #[cfg(windows)]
    let mut dxgi_retry_reset = false;
    // Last look at the monitor count for the DXGI retry, and whether it found none.
    #[cfg(windows)]
    let mut dxgi_headless_checked: Option<Instant> = started_headless.then(Instant::now);
    #[cfg(windows)]
    let mut dxgi_headless = started_headless;
    // Set when the first DXGI image of this run cleared the display's GDI mark (see the loop).
    #[cfg(all(windows, feature = "vram"))]
    let mut dxgi_vram_restore = false;
    // b26: reopen with RFI once an in-place mode change leaves the input unscaled.
    #[cfg(all(windows, feature = "vram"))]
    let mut rfi_restore = RfiRestore::new(encoder_size != (c.width as i32, c.height as i32));
    #[cfg(windows)]
    start_uac_elevation_check();

    #[cfg(target_os = "linux")]
    let mut would_block_count = 0u32;
    let mut yuv = Vec::new();
    let mut mid_data = Vec::new();
    let mut repeat_encode_counter = 0;
    let repeat_encode_max = 10;
    let mut encode_fail_counter = 0;
    let mut first_frame = true;
    // Set once the encoder emits its first packet; until then it may legitimately return nothing.
    let mut encoder_warmed_up = false;
    // The encoder's size (the recorder and kept frames); below the display's with stream scaling.
    let capture_width = encoder_size.0 as usize;
    let capture_height = encoder_size.1 as usize;
    let mut static_refresh = static_refresh::StaticRefresh::new(
        vs.source,
        codec_format,
        &encoder_cfg,
        &sp,
        &recorder,
        display_idx,
        capture_width,
        capture_height,
    );
    // Upstream's static refresh (re-encodes of the last image on a static screen) is off with
    // `enable-static-refine=N`, as the fork's own static refine is.
    let static_refresh_on =
        Config::get_option(base::config::keys::OPTION_ENABLE_STATIC_REFINE) != "N";
    let (mut second_instant, mut send_counter) = (Instant::now(), 0);
    let mut latency_stats =
        super::latency_stats::LatencyStats::new(vs.source, display_idx, encoder.bitrate());
    #[cfg(windows)]
    latency_stats.set_gpu_priority(gpu_priority.label());
    latency_stats.set_stream(
        stream.cap_label(),
        encoder_size,
        encoder_size != (c.width as i32, c.height as i32),
    );
    // Per-frame records (udp-video-frame-log) count from this loop's pts origin.
    latency_stats.set_frame_origin(start);
    // M13: refreshes served by a forced key frame (enable-refresh-keyframe, read per refresh).
    #[cfg(windows)]
    let mut key_refresh = super::key_refresh::KeyRefresh::default();
    // M14: re-encodes of the kept last image on a static screen, only on an encoder that runs
    // with the small VBV (nvenc with `nvenc-vbv-frames` > 0): the two only go on together, and
    // `enable-static-refine=N` turns both off (`nvenc_vbv_frames` is then 0).
    #[cfg(windows)]
    let mut static_refine = super::key_refresh::StaticRefine::new(encoder.small_vbv());
    #[cfg(windows)]
    if static_refine.enabled() {
        log::info!("static refine on");
    }
    // M7: an nvenc encoder opened at `nvenc-nominal-fps` gets its bitrate rescaled to the frame
    // rate the loop runs at (check_qos).
    #[cfg(windows)]
    let mut virtual_fps = encoder.virtual_fps().then(|| {
        super::virtual_fps::VirtualFps::new(
            Config::get_option(base::config::keys::OPTION_NVENC_FPS_FROM_SEND_RATE) == "Y",
        )
    });
    // Absolute frame deadlines instead of sleeping for the rest of each period (Windows only).
    #[cfg(windows)]
    let deadline_pacing =
        Config::get_option(base::config::keys::OPTION_ENABLE_CAPTURE_DEADLINE_PACING) != "N";
    #[cfg(not(windows))]
    let deadline_pacing = false;
    // Only the in-process DXGI capturer gets the longer wait: the portable service takes the
    // timeout as its own frame period, GDI, magnifier and camera capturers ignore it.
    let dxgi_wait_margin =
        deadline_pacing && vs.source.is_monitor() && !last_portable_service_running;
    let mut next_tick = Instant::now();
    // Primary viewer rule (roadmap M18): the LAGGING connections, and when this run last forced a
    // key frame for connections dropping to one (the run's first frame is a key frame).
    let mut lag_cache = super::video_qos::primary::LagCache::default();
    let no_lagging = HashSet::new();
    #[cfg(windows)]
    let mut lag_key_at = Instant::now();

    while sp.ok() {
        #[cfg(windows)]
        check_uac_switch(c.privacy_mode_id, c._capturer_privacy_mode_id)?;
        let quality_before = quality;
        check_qos(
            &mut encoder,
            &mut quality,
            &mut spf,
            client_record,
            &mut send_counter,
            &mut second_instant,
            &sp.name(),
            #[cfg(windows)]
            &mut virtual_fps,
            &mut latency_stats,
        )?;
        if quality != quality_before && encoder.support_changing_quality() {
            latency_stats.on_quality(encoder.bitrate());
        }
        // M22: an encoder with reference frame invalidation is wanted (a UDP lane with
        // enable-nvenc-rfi=Y), and a lane's loss report invalidates the lost frames, or falls
        // back to a key frame through the refresh below.
        #[cfg(windows)]
        {
            if encoder.wants_rfi_encoder() {
                log::info!("switch to the NV SDK driver for reference frame invalidation");
                bail_switch!("nv_rfi");
            }
            if vs.source.is_monitor() {
                if let Some((from_pts, gdr_ok, lanes)) =
                    crate::udp_video::rfi::take_request_lanes(display_idx)
                {
                    match encoder.invalidate_refs(from_pts) {
                        scrap::codec::Rfi::Done => {
                            rfi.on_invalidated(from_pts);
                            latency_stats.on_rfi(true);
                            // b24: the lanes count repairs and fallbacks for their stop rule.
                            crate::udp_video::rfi::report(&lanes, true);
                        }
                        // b23 GDR: too late for RFI, and every lane asking takes a wave.
                        scrap::codec::Rfi::TooLate
                            if gdr_ok
                                && start_wave(
                                    &mut encoder,
                                    &mut wave_budget,
                                    display_idx,
                                    "rfi_late",
                                ) =>
                        {
                            latency_stats.on_rfi(false);
                        }
                        r => {
                            log::debug!("rfi from pts {from_pts}: {r:?}, key frame instead");
                            latency_stats.on_rfi(false);
                            crate::udp_video::rfi::report(&lanes, false);
                            sp.set_option_bool(OPTION_LANE_KEY, true);
                        }
                    }
                }
            }
        }
        if sp.is_option_true(OPTION_LANE_WAVE) {
            sp.set_option_bool(OPTION_LANE_WAVE, false);
            #[cfg(windows)]
            let started = vs.source.is_monitor()
                && start_wave(&mut encoder, &mut wave_budget, display_idx, "lane_key");
            #[cfg(not(windows))]
            let started = false;
            if !started {
                sp.set_option_bool(OPTION_LANE_KEY, true);
            }
        }
        if let Some(l) = ladder.as_mut().filter(|l| l.due()) {
            let fps = (1.0 / spf.as_secs_f64().max(0.001)).round() as u32;
            l.tick(
                display_idx,
                latency_stats.kbps_cfg().unwrap_or(encoder.bitrate()),
                fps,
                latency_stats.take_qp_p50(),
                Config::get_option(base::config::keys::OPTION_ENABLE_LATENCY_LOG) == "Y",
            );
        }
        // b30 `l`: the live ladder, once a second: monitors with a texture encoder that scales
        // its input, every viewer on the internet with the flag. A switch reopens the encoder.
        #[cfg(all(windows, feature = "vram"))]
        if vs.source.is_monitor() && live_ladder_at.elapsed() >= Duration::from_secs(1) {
            live_ladder_at = Instant::now();
            let conns = sp.subscriber_ids();
            let scalable = matches!(&encoder_cfg, EncoderCfg::VRAM(v) if VRamEncoder::scales_input(&v.feature))
                && !c.is_gdi()
                && !last_portable_service_running
                && c._capturer_privacy_mode_id == INVALID_PRIVACY_MODE_CONN_ID;
            let eligible = scalable
                && VIDEO_QOS.lock().unwrap().all_wan_flag(&conns, |id| {
                    super::video_qos::fast::abr_flags(id).ladder
                });
            let kbps = latency_stats.kbps_cfg().unwrap_or(encoder.bitrate());
            if let Some((step, locked)) =
                ladder_tick(display_idx, Instant::now(), &conns, kbps, eligible)
            {
                log::info!(
                    "LATENCY ladder display={display_idx} switch={step:?} kbps_cfg={kbps} eligible={} locked={} out={}x{}",
                    eligible as u8,
                    locked as u8,
                    encoder_size.0,
                    encoder_size.1
                );
                bail_switch!("ladder");
            }
        }
        if sp.is_option_true(OPTION_LANE_KEY) {
            #[cfg(windows)]
            let keyframe = refresh_keyframe_enabled();
            #[cfg(not(windows))]
            let keyframe = false;
            if !keyframe {
                // Without forced key frames a lane's repair is a refresh (capture restart).
                sp.set_option_bool(OPTION_LANE_KEY, false);
                super::latency_stats::on_refresh_request(vs.source, display_idx);
                sp.set_option_bool(OPTION_REFRESH, true);
            }
            #[cfg(windows)]
            if keyframe {
                let now = Instant::now();
                // b30 `u`: the first repair of a loss episode skips the minimum key interval.
                let first = vs.source.is_monitor()
                    && super::key_refresh::take_episode_skip(display_idx, now);
                match key_refresh.on_lane_key_first(now, first) {
                    super::key_refresh::LaneKey::Wait => {}
                    super::key_refresh::LaneKey::Merged => {
                        sp.set_option_bool(OPTION_LANE_KEY, false);
                        super::latency_stats::on_refresh_request(vs.source, display_idx);
                        latency_stats.on_refresh_merged();
                    }
                    super::key_refresh::LaneKey::Request => {
                        sp.set_option_bool(OPTION_LANE_KEY, false);
                        super::latency_stats::on_refresh_request(vs.source, display_idx);
                        if encoder.request_keyframe() {
                            key_refresh.on_lane_requested(now);
                            if vs.source.is_monitor() {
                                super::video_qos::primary::set_key_supported(display_idx);
                            }
                        } else {
                            // The refresh below restarts ("refresh_unsupported").
                            sp.set_option_bool(OPTION_REFRESH, true);
                        }
                    }
                }
            }
        }
        // On macOS, a refresh here would destroy a hardware encoder that has been fed a frame but
        // not yet produced its first packet, restarting the warm-up forever. Defer until it has;
        // one that never does is still switched away from by max_fail_times in handle_one_frame.
        if sp.is_option_true(OPTION_REFRESH)
            && refresh_allowed(first_frame, encoder_warmed_up, encoder.latency_free())
        {
            #[cfg(windows)]
            let keyframe = refresh_keyframe_enabled();
            #[cfg(not(windows))]
            let keyframe = false;
            if !keyframe {
                if vs.source.is_monitor() {
                    let _ = try_broadcast_display_changed(&sp, display_idx, &c, true);
                }
                log::info!("switch to refresh");
                bail_switch!("refresh");
            }
            #[cfg(windows)]
            {
                // Cleared here: the encoder keeps running, so run() does not start over.
                sp.set_option_bool(OPTION_REFRESH, false);
                if vs.source.is_monitor() {
                    #[cfg(feature = "vram")]
                    mode_change_if_display_changed(
                        &mut c,
                        &encoder,
                        display_idx,
                        &mut redup_budget,
                        &dxgi_recovery_state,
                        &mut latency_stats,
                        true,
                    )?;
                    // A real display change still restarts capture.
                    try_broadcast_display_changed(&sp, display_idx, &c, true)?;
                }
                // A screenshot is taken from the next captured image, which a static screen
                // only gives after a restart.
                if SCREENSHOTS
                    .lock()
                    .unwrap()
                    .contains_key(&(vs.source, display_idx))
                {
                    log::info!("switch to refresh for a screenshot");
                    bail_switch!("refresh_screenshot");
                }
                match key_refresh.on_refresh(Instant::now()) {
                    super::key_refresh::RefreshAction::Request => {
                        request_refresh_key(&mut encoder, &mut key_refresh)?;
                        if vs.source.is_monitor() {
                            super::video_qos::primary::set_key_supported(display_idx);
                        }
                    }
                    super::key_refresh::RefreshAction::Merged => latency_stats.on_refresh_merged(),
                    super::key_refresh::RefreshAction::Switch(reason) => {
                        log::info!("refresh escalated to SWITCH: {reason}");
                        bail_switch!(reason);
                    }
                }
            }
        }
        #[cfg(windows)]
        {
            let now = Instant::now();
            if key_refresh.take_due(now) {
                request_refresh_key(&mut encoder, &mut key_refresh)?;
                if vs.source.is_monitor() {
                    super::video_qos::primary::set_key_supported(display_idx);
                }
            }
            // Primary viewer rule: connections this loop sends to that drop to a key frame get
            // one, at most once per LAG_KEY_INTERVAL; never counted as a viewer's refresh.
            // Monitors only, and never again on an encoder that refused one.
            let lag_dropping = if vs.source.is_monitor()
                && super::video_qos::primary::key_on_demand(display_idx)
                && super::video_qos::primary::key_wanted(display_idx)
                && now.saturating_duration_since(lag_key_at)
                    >= super::video_qos::primary::LAG_KEY_INTERVAL
                && key_refresh.on_lag_key(now)
            {
                super::video_qos::primary::dropping_among(
                    display_idx,
                    &frame_controller.send_conn_ids,
                )
            } else {
                0
            };
            if lag_dropping > 0 {
                lag_key_at = now;
                if encoder.request_keyframe() {
                    key_refresh.on_lag_requested(now);
                    log::info!("PRIMARY key display={display_idx} dropping={lag_dropping}");
                } else {
                    super::video_qos::primary::set_key_unsupported(display_idx, key_tag);
                    bail_switch!("lag_key_unsupported");
                }
            }
            if key_refresh.timed_out(now) {
                log::warn!(
                    "refresh: no key frame within {:?}, switch",
                    super::key_refresh::KEY_TIMEOUT
                );
                bail_switch!("refresh_key_timeout");
            }
        }
        if codec_format != Encoder::negotiated_codec() {
            log::info!(
                "switch due to codec changed, {:?} -> {:?}",
                codec_format,
                Encoder::negotiated_codec()
            );
            bail_switch!("codec");
        }
        #[cfg(windows)]
        if last_portable_service_running != crate::portable_service::client::running() {
            log::info!("switch due to portable service running changed");
            bail_switch!("portable_service");
        }
        if Encoder::use_i444(&encoder_cfg) != use_i444 {
            log::info!("switch due to i444 changed");
            bail_switch!("i444");
        }
        // An internet viewer joined or left: restart when the encoder settings it opened with
        // no longer hold (the options are only read when an encoder is created).
        let wan_generation_now = scrap::codec::wan_generation();
        if wan_generation_now != wan_generation_seen || wan_settings_unsure {
            wan_generation_seen = wan_generation_now;
            let settings = (
                scrap::codec::nvenc_nominal_fps(),
                scrap::codec::nvenc_vbv_frames(),
                scrap::codec::nv_vbv_frames(),
            );
            // b23: the NV SDK driver takes the profile's frame rate and VBV by reconfiguring; an
            // encoder that is not it ignores the NV-only VBV.
            let changed = wan_settings_unsure || settings != wan_encoder_settings;
            if changed && encoder.reconfigure_wan() {
                wan_encoder_settings = settings;
                #[cfg(windows)]
                {
                    virtual_fps = encoder.virtual_fps().then(|| {
                        super::virtual_fps::VirtualFps::new(
                            Config::get_option(
                                base::config::keys::OPTION_NVENC_FPS_FROM_SEND_RATE,
                            ) == "Y",
                        )
                    });
                    static_refine = super::key_refresh::StaticRefine::new(encoder.small_vbv());
                }
                log::info!(
                    "wan encoder profile: {} internet viewer(s), reconfigured without a restart (nominal fps/vbv frames/nv vbv frames {settings:?})",
                    scrap::codec::wan_viewers()
                );
            } else if changed
                && (wan_settings_unsure
                    || (settings.0, settings.1) != (wan_encoder_settings.0, wan_encoder_settings.1))
            {
                log::info!(
                    "switch due to wan encoder profile changed{}: {} internet viewer(s), nominal fps/vbv frames {wan_encoder_settings:?} -> {settings:?}",
                    if wan_settings_unsure { " while the encoder opened" } else { "" },
                    scrap::codec::wan_viewers()
                );
                bail_switch!("wan_profile");
            }
            wan_settings_unsure = false;
        }
        // A viewer's reported size or native request changed: restart when this encoder's size
        // no longer follows from them (a viewer leaving keeps the size).
        let stream_gen_now = super::stream_size::viewer_gen();
        if stream_gen_now != stream_gen_seen {
            stream_gen_seen = stream_gen_now;
            if super::stream_size::size_outdated(
                vs.source,
                display_idx,
                &sp.subscriber_ids(),
                (c.width as i32, c.height as i32),
            ) {
                log::info!("switch due to stream size changed");
                bail_switch!("stream_size");
            }
        }
        #[cfg(windows)]
        if let Some(at) = gdi_fallback_at {
            let level = *dxgi_retry_level().lock().unwrap().get(sp.name().as_str()).unwrap_or(&0);
            let delay = DXGI_RETRY_BACKOFF[level.min(DXGI_RETRY_BACKOFF.len() - 1)];
            let waited = at.elapsed() >= delay;
            // Look at the monitor count before a retry that is due, and every
            // DXGI_HEADLESS_RECHECK while headless. A retry needs the backoff to have passed and
            // a monitor on two looks in a row: the look that first sees one only notes it, so an
            // output that is still coming up, or a monitor whose presence flaps, is not tried
            // the moment it arrives.
            let mut monitor_confirmed = false;
            if (waited || dxgi_headless)
                && dxgi_headless_checked
                    .map_or(true, |checked| checked.elapsed() >= DXGI_HEADLESS_RECHECK)
            {
                dxgi_headless_checked = Some(Instant::now());
                let headless = no_real_monitor(&c.device_name);
                monitor_confirmed = !headless && !dxgi_headless;
                if headless != dxgi_headless {
                    dxgi_headless = headless;
                    if headless {
                        log::info!("no monitor attached: staying on gdi, dxgi is not retried until one appears");
                        // b25: any way onto GDI (a capturer GDI from creation, a DXGI error)
                        // reaches this look within DXGI_RETRY_BACKOFF[0].
                        if vs.source.is_monitor() {
                            super::display_service::set_dxgi_blank(&c.device_name, true);
                        }
                    } else {
                        log::info!("a monitor is attached again, dxgi is retried at the next look");
                    }
                }
            }
            if waited && monitor_confirmed {
                dxgi_retry_level()
                    .lock()
                    .unwrap()
                    .insert(sp.name(), (level + 1).min(DXGI_RETRY_BACKOFF.len() - 1));
                #[cfg(feature = "vram")]
                VRamEncoder::set_fallback_gdi(sp.name(), false);
                log::info!("gdi for {:?}, retry dxgi (level {level})", at.elapsed());
                bail_switch!("gdi_retry_dxgi");
            }
        } else if !dxgi_retry_reset && !c.is_gdi() && start.elapsed() >= DXGI_RETRY_RESET_AFTER {
            dxgi_retry_reset = true;
            dxgi_retry_level().lock().unwrap().remove(sp.name().as_str());
            if vs.source.is_monitor() {
                super::display_service::set_dxgi_blank(&c.device_name, false);
            }
            #[cfg(feature = "vram")]
            dxgi_vram_tried().lock().unwrap().remove(c.device_name.as_str());
        }
        // After a GDI spell (headless start, failed DXGI try) the mark that keeps every display
        // off the texture encoder was still set when this run's encoder was created. The first
        // DXGI image cleared it; restart so the encoder is chosen again without it, but only if
        // that choice would now be the texture encoder (same test as get_encoder_config), and
        // only once per display until a DXGI run has lasted DXGI_RETRY_RESET_AFTER: if the
        // texture run falls back to GDI, "gdi_vram" below sets the mark again, and the two
        // restarts would otherwise alternate.
        #[cfg(all(windows, feature = "vram"))]
        if dxgi_vram_restore {
            dxgi_vram_restore = false;
            if !c.is_gdi() && !encoder.input_texture() {
                Encoder::update(scrap::codec::EncodingUpdate::Check);
                if VRamEncoder::try_get(&c.device(), Encoder::negotiated_codec()).is_some()
                    && dxgi_vram_tried().lock().unwrap().insert(c.device_name.clone())
                {
                    log::info!("dxgi delivers again, restart for the texture encoder");
                    bail_switch!("dxgi_vram");
                }
            }
        }
        // b26: the encoder was opened for a scaled input without RFI and the input is unscaled
        // now: restart when a fresh choice would be unscaled with RFI. Internet viewers only.
        // b27: off unless the 'r' WAN flag is on (b26 restarts cost 215-226 ms freezes and the
        // restored RFI never repaired a loss: rfi_ok 0 of 7).
        #[cfg(all(windows, feature = "vram"))]
        let rfi_settled = rfi_restore.settled(
            encoder_size != (c.width as i32, c.height as i32),
            Instant::now(),
        );
        #[cfg(all(windows, feature = "vram"))]
        if rfi_settled && !crate::udp_video::host::wan_flags().rfi_restore {
            // b27 review: flag off: consume the arming, so a later flip to an 'r' profile does
            // not restart for a mode change minutes old.
            rfi_restore.done();
        } else if rfi_settled {
            let mut decided = false;
            if let EncoderCfg::VRAM(v) = &encoder_cfg {
                let wan = scrap::codec::wan_viewers();
                if wan > 0 && !c.is_gdi() && VRamEncoder::rfi_restorable(v) {
                    decided = true;
                    let mut fresh = super::stream_size::Decision::new(
                        display_idx,
                        &sp.subscriber_ids(),
                        (c.width, c.height),
                    );
                    fresh.vram(VRamEncoder::scales_input(&v.feature), true, true);
                    let restart = !fresh.scaled();
                    log::info!(
                        "LATENCY rfi_restore display={} host={}x{} out={}x{} fresh_out={}x{} wan={} restart={}",
                        display_idx,
                        c.width,
                        c.height,
                        encoder_size.0,
                        encoder_size.1,
                        fresh.out.0,
                        fresh.out.1,
                        wan,
                        restart as u8
                    );
                    if restart {
                        rfi_restore.done();
                        bail_switch!("rfi_restore");
                    }
                }
            }
            if decided {
                rfi_restore.done();
            } else {
                rfi_restore.retry(Instant::now());
            }
        }
        #[cfg(all(windows, feature = "vram"))]
        if c.is_gdi() && encoder.input_texture() {
            log::info!("changed to gdi when using vram");
            VRamEncoder::set_fallback_gdi(sp.name(), true);
            bail_switch!("gdi_vram");
        }
        if vs.source.is_monitor() {
            check_privacy_mode_changed(&sp, display_idx, &c)?;
        }
        #[cfg(windows)]
        {
            if crate::platform::windows::desktop_changed()
                && !crate::portable_service::client::running()
            {
                bail!("Desktop changed");
            }
        }
        let now = time::Instant::now();
        if vs.source.is_monitor() && last_check_displays.elapsed().as_millis() > 1000 {
            last_check_displays = now;
            #[cfg(all(windows, feature = "vram"))]
            mode_change_if_display_changed(
                &mut c,
                &encoder,
                display_idx,
                &mut redup_budget,
                &dxgi_recovery_state,
                &mut latency_stats,
                false,
            )?;
            // This check may be redundant, but it is better to be safe.
            // The previous check in `sp.is_option_true(OPTION_REFRESH)` block may be enough.
            try_broadcast_display_changed(&sp, display_idx, &c, false)?;
        }

        frame_controller.reset();
        // `wait` is sampled for captured frames only, not for kept-image and refine encodes.
        #[cfg_attr(not(windows), allow(unused_mut))]
        let mut wait_sample = true;

        let time = now - start;
        let ms = (time.as_secs() * 1000 + time.subsec_millis() as u64) as i64;
        #[cfg_attr(not(windows), allow(unused_mut))]
        let mut frame_timeout = if dxgi_wait_margin {
            dxgi_frame_timeout(spf)
        } else {
            spf
        };
        // A requested or deferred refresh key frame is due before the capturer's timeout.
        #[cfg(windows)]
        if let Some(due) = key_refresh.next_due(spf) {
            frame_timeout = frame_timeout
                .min(due.saturating_duration_since(Instant::now()))
                .max(Duration::from_millis(1));
        }
        let grab_begin = Instant::now();
        let res = match c.frame(frame_timeout) {
            Ok(frame) => {
                let grab_done = Instant::now();
                repeat_encode_counter = 0;
                if frame.valid() {
                    let screenshot_key = (vs.source, display_idx);
                    let screenshot = SCREENSHOTS.lock().unwrap().remove(&screenshot_key);
                    if let Some(mut screenshot) = screenshot {
                        let restore_vram = screenshot.restore_vram;
                        let (msg, w, h, data) = match &frame {
                            scrap::Frame::PixelBuffer(f) => match get_rgba_from_pixelbuf(f) {
                                Ok(rgba) => ("".to_owned(), f.width(), f.height(), rgba),
                                Err(e) => {
                                    let serr = e.to_string();
                                    log::error!(
                                        "Failed to convert the pix format into rgba, {}",
                                        &serr
                                    );
                                    (format!("Convert pixfmt: {}", serr), 0, 0, vec![])
                                }
                            },
                            scrap::Frame::Texture(_) => {
                                if restore_vram {
                                    // Already set one time, just ignore to break infinite loop.
                                    // Though it's unreachable, this branch is kept to avoid infinite loop.
                                    (
                                        "Please change codec and try again.".to_owned(),
                                        0,
                                        0,
                                        vec![],
                                    )
                                } else {
                                    #[cfg(all(windows, feature = "vram"))]
                                    VRamEncoder::set_not_use(sp.name(), true);
                                    screenshot.restore_vram = true;
                                    SCREENSHOTS
                                        .lock()
                                        .unwrap()
                                        .insert(screenshot_key, screenshot);
                                    _raii.try_vram = false;
                                    bail_switch!("screenshot");
                                }
                            }
                        };
                        std::thread::spawn(move || {
                            handle_screenshot(screenshot, msg, w, h, data);
                        });
                        if restore_vram {
                            bail_switch!("screenshot");
                        }
                    }

                    let frame = frame.to(encoder.yuvfmt(), &mut yuv, &mut mid_data)?;
                    static_refresh.on_frame(&frame);
                    let (result, _encoded) = handle_one_frame(
                        display_idx,
                        &sp,
                        frame,
                        ms,
                        &mut encoder,
                        recorder.clone(),
                        &mut encode_fail_counter,
                        &mut first_frame,
                        &mut encoder_warmed_up,
                        capture_width,
                        capture_height,
                        &mut latency_stats,
                        &mut rfi,
                    )?;
                    static_refresh.on_frame_encoded(&result);
                    let send_conn_ids = result.send_conn_ids;
                    #[cfg(windows)]
                    if let Some(encoded) = _encoded {
                        static_refine.on_frame(encoded);
                        match key_refresh.on_encoded(encoded, Instant::now(), false) {
                            Ok(true) if !send_conn_ids.is_empty() => {
                                latency_stats.on_refresh_key_sent(false)
                            }
                            Ok(_) => {}
                            Err(reason) => {
                                log::warn!("refresh: the forced key frame did not come, switch");
                                bail_switch!(reason);
                            }
                        }
                    }
                    // The frame no longer borrows the capturer; the age is of the frame just encoded.
                    #[cfg(windows)]
                    let age = c.last_present_age();
                    #[cfg(not(windows))]
                    let age = None;
                    let encode = grab_done.elapsed();
                    latency_stats.on_frame(
                        grab_done.saturating_duration_since(grab_begin),
                        encode,
                        !send_conn_ids.is_empty(),
                        age,
                    );
                    latency_stats.on_frame_record(
                        ms,
                        grab_done,
                        age,
                        encode,
                        _encoded.map(|e| (e.bytes, e.key)),
                        !send_conn_ids.is_empty(),
                    );
                    frame_controller.set_send(now, send_conn_ids);
                    send_counter += 1;
                }
                #[cfg(windows)]
                {
                    #[cfg(feature = "vram")]
                    if try_gdi > 0 && !c.is_gdi() {
                        // DXGI delivers again (the first image of this run, also when empty
                        // waits came before it). If this display was marked for GDI, the
                        // encoder of this run was created without the texture path: note it,
                        // so the loop restarts once and gets the texture encoder back.
                        if VRamEncoder::is_fallback_gdi(sp.name().as_str()) {
                            dxgi_vram_restore = true;
                        }
                        VRamEncoder::set_fallback_gdi(sp.name(), false);
                    }
                    try_gdi = 0;
                }
                Ok(())
            }
            Err(err) => Err(err),
        };

        // No new image within the capturer's timeout, which under deadline pacing is longer
        // than spf (`dxgi_frame_timeout`).
        let idle = matches!(res, Err(ref e) if e.kind() == WouldBlock);
        match res {
            Err(ref e) if e.kind() == WouldBlock => {
                latency_stats.on_idle();
                #[cfg(windows)]
                if dxgi_recovery_started
                    .map(|started| started.elapsed() >= DXGI_RECOVERY_FRAME_GRACE)
                    .unwrap_or(true)
                {
                    if try_gdi > 0 && !c.is_gdi() {
                        // With `dxgi_retry` (default), wait `NO_IMAGE_GDI_AFTER` for the first
                        // image; without it, upstream's 4 empty waits.
                        if try_gdi > 3 && (!dxgi_retry || start.elapsed() >= NO_IMAGE_GDI_AFTER) {
                            c.set_gdi();
                            try_gdi = 0;
                            if dxgi_retry {
                                gdi_fallback_at = Some(Instant::now());
                                // Remembered across restarts of this loop (see started_headless).
                                dxgi_retry_level().lock().unwrap().entry(sp.name()).or_insert(0);
                            }
                            log::info!("No image for {:?}, fall back to gdi", start.elapsed());
                            if vs.source.is_monitor() && no_real_monitor(&c.device_name) {
                                super::display_service::set_dxgi_blank(&c.device_name, true);
                            }
                        } else {
                            try_gdi += 1;
                        }
                    }
                }
                #[cfg(target_os = "linux")]
                {
                    would_block_count += 1;
                    if !is_x11() {
                        if would_block_count >= 100 {
                            // to-do: Unknown reason for WouldBlock 100 times (seconds = 100 * 1 / fps)
                            // https://github.com/rustdesk/rustdesk/blob/63e6b2f8ab51743e77a151e2b7ff18816f5fa2fb/libs/scrap/src/common/wayland.rs#L81
                            //
                            // Do not reset the capturer for now, as it will cause the prompt to show every few minutes.
                            // https://github.com/rustdesk/rustdesk/issues/4276
                            //
                            // super::wayland::clear();
                            // bail!("Wayland capturer none 100 times, try restart capture");
                        }
                    }
                }
                // No new image: a requested key frame comes from the kept last image, or a key
                // or large frame on a now static screen is refined.
                #[cfg(windows)]
                {
                    let now = Instant::now();
                    if key_refresh.kept_due(now, spf) {
                        check_new_subscriber(&sp)?;
                        let (send_conn_ids, encoded) = match encode_kept_frame(
                            display_idx,
                            &sp,
                            &mut encoder,
                            &yuv,
                            ms,
                            &recorder,
                            capture_width,
                            capture_height,
                            &mut latency_stats,
                            &mut rfi,
                        ) {
                            Ok(v) => v,
                            Err(e) => {
                                log::warn!("refresh: no key frame from the kept image ({e}), switch");
                                bail_switch!("refresh_kept_failed");
                            }
                        };
                        match key_refresh.on_encoded(encoded, now, true) {
                            Ok(served) => {
                                static_refine.on_kept_key();
                                if served && !send_conn_ids.is_empty() {
                                    latency_stats.on_refresh_key_sent(true);
                                }
                            }
                            Err(reason) => {
                                log::warn!("refresh: the kept image gave no key frame, switch");
                                bail_switch!(reason);
                            }
                        }
                        frame_controller.set_send(now, send_conn_ids);
                        wait_sample = false;
                        send_counter += 1;
                    } else if rfi.pending() && !key_refresh.pending() {
                        // M22: the recovery frame after an invalidation, from the kept image.
                        check_new_subscriber(&sp)?;
                        match encode_kept_frame(
                            display_idx,
                            &sp,
                            &mut encoder,
                            &yuv,
                            ms,
                            &recorder,
                            capture_width,
                            capture_height,
                            &mut latency_stats,
                            &mut rfi,
                        ) {
                            Ok((send_conn_ids, encoded)) => {
                                latency_stats.on_rfi_kept();
                                let _ = key_refresh.on_encoded(encoded, now, true);
                                frame_controller.set_send(now, send_conn_ids);
                                wait_sample = false;
                                send_counter += 1;
                            }
                            Err(e) => {
                                log::warn!(
                                    "rfi: no recovery frame from the kept image ({e}), key frame instead"
                                );
                                latency_stats.on_rfi(false);
                                rfi.clear();
                                sp.set_option_bool(OPTION_LANE_KEY, true);
                            }
                        }
                    } else if !key_refresh.pending() && static_refine.on_idle(now) {
                        check_new_subscriber(&sp)?;
                        match encode_kept_frame(
                            display_idx,
                            &sp,
                            &mut encoder,
                            &yuv,
                            ms,
                            &recorder,
                            capture_width,
                            capture_height,
                            &mut latency_stats,
                            &mut rfi,
                        ) {
                            Ok((send_conn_ids, encoded)) => {
                                latency_stats.on_refine();
                                let _ = key_refresh.on_encoded(encoded, now, true);
                                frame_controller.set_send(now, send_conn_ids);
                                wait_sample = false;
                                send_counter += 1;
                            }
                            Err(e) => {
                                log::warn!("static refine failed, off until the next restart: {e}");
                                static_refine.disable();
                            }
                        }
                    }
                }
                if !encoder.latency_free() && yuv.len() > 0 {
                    // yun.len() > 0 means the frame is not texture.
                    if repeat_encode_counter < repeat_encode_max {
                        repeat_encode_counter += 1;
                        let send_conn_ids = handle_one_frame(
                            display_idx,
                            &sp,
                            EncodeInput::YUV(&yuv),
                            ms,
                            &mut encoder,
                            recorder.clone(),
                            &mut encode_fail_counter,
                            &mut first_frame,
                            &mut encoder_warmed_up,
                            capture_width,
                            capture_height,
                            &mut latency_stats,
                            &mut rfi,
                        )?
                        .0
                        .send_conn_ids;
                        static_refresh.on_encoded(!send_conn_ids.is_empty());
                        frame_controller.set_send(now, send_conn_ids);
                        send_counter += 1;
                    }
                }
                // Upstream's static refresh encodes outside the fork's frame bookkeeping (forced
                // key frames, RFI recovery points, latency stats): on Windows it waits while a key
                // frame or a recovery frame is pending, leaves an encoder with the fork's own
                // static refine (M14, small VBV) to that, and a kept-image encode above (they
                // clear `wait_sample`) restarts its interval.
                #[cfg(windows)]
                if !wait_sample {
                    static_refresh.on_encoded(false);
                }
                #[cfg(windows)]
                let static_refresh_ok = static_refresh_on
                    && !key_refresh.pending()
                    && !rfi.pending()
                    && !encoder.small_vbv();
                #[cfg(not(windows))]
                let static_refresh_ok = static_refresh_on;
                if static_refresh_ok {
                    let sent_before = !frame_controller.send_conn_ids.is_empty();
                    static_refresh.try_encode(
                        &yuv,
                        spf,
                        quality,
                        now,
                        ms,
                        &mut encoder,
                        &mut frame_controller,
                    )?;
                    // `wait` is sampled for captured frames only.
                    if !sent_before && !frame_controller.send_conn_ids.is_empty() {
                        wait_sample = false;
                    }
                }
            }
            Err(err) => {
                // A display mode change that keeps the stream size: the capturer duplicates the
                // output again and the encoder keeps running.
                #[cfg(all(windows, feature = "vram"))]
                if vs.source.is_monitor() && !c.is_gdi() && err.kind() == ConnectionReset {
                    let mode_change = handle_mode_change(
                        &mut c,
                        &encoder,
                        display_idx,
                        &mut redup_budget,
                        &dxgi_recovery_state,
                        &mut latency_stats,
                    )?;
                    if mode_change == ModeChange::InPlace {
                        continue;
                    }
                }
                #[cfg(windows)]
                // The display-change check can restart capture before error handling below.
                let recovery_attempt = if !c.is_gdi() && err.kind() == ConnectionReset {
                    dxgi_recovery_state.lock().unwrap().next_attempt()
                } else {
                    None
                };
                // This check may be redundant, but it is better to be safe.
                // The previous check in `sp.is_option_true(OPTION_REFRESH)` block may be enough.
                if vs.source.is_monitor() {
                    try_broadcast_display_changed(&sp, display_idx, &c, true)?;
                }

                #[cfg(windows)]
                if !c.is_gdi() {
                    if err.kind() == ConnectionReset {
                        if let Some(attempt) = recovery_attempt {
                            log::debug!(
                                "dxgi access lost, restart capture: attempt {attempt}, error: {err:?}"
                            );
                            bail_switch!("dxgi_access_lost");
                        }
                        log::warn!(
                            "dxgi access lost after {DXGI_RECOVERY_LIMIT} restarts in {} seconds, fall back to gdi: {err:?}",
                            DXGI_RECOVERY_WINDOW.as_secs()
                        );
                        dxgi_recovery_state.lock().unwrap().take_fallback_pending();
                    }
                    c.set_gdi();
                    if dxgi_retry {
                        gdi_fallback_at = Some(Instant::now());
                        dxgi_retry_level().lock().unwrap().entry(sp.name()).or_insert(0);
                    }
                    log::info!("dxgi error, fall back to gdi: {:?}", err);
                    if vs.source.is_monitor() && no_real_monitor(&c.device_name) {
                        super::display_service::set_dxgi_blank(&c.device_name, true);
                    }
                    continue;
                }
                return Err(err.into());
            }
            _ => {
                #[cfg(target_os = "linux")]
                {
                    would_block_count = 0;
                }
            }
        }

        let mut fetched_conn_ids = HashSet::new();
        let timeout_millis = 3_000u64;
        // A fast bitrate estimator runs (enable-fast-abr-shadow): shorter slices, and the
        // connections that keep the frame waiting are reported to it.
        let stall_slice = super::video_qos::fast::stall_slice(spf);
        let stall_after = super::video_qos::fast::stall_threshold(spf);
        let slice_millis = stall_slice.map_or(300, |d| d.as_millis() as u64);
        // Primary viewer rule: LAGGING connections are waited for one frame period at most,
        // where their frames can be dropped to a key frame.
        let lagging = if vs.source.is_monitor()
            && super::video_qos::primary::key_on_demand(display_idx)
        {
            lag_cache.get()
        } else {
            &no_lagging
        };
        let mut next_slice = slice_millis;
        let wait_begin = Instant::now();
        while wait_begin.elapsed().as_millis() < timeout_millis as _ {
            if vs.source.is_monitor() {
                check_privacy_mode_changed(&sp, display_idx, &c)?;
            }
            frame_controller.try_wait_next(&mut fetched_conn_ids, next_slice);
            // break if all connections have received current frame
            let (done, grace_left) = super::video_qos::primary::wait_done(
                &frame_controller.send_conn_ids,
                &fetched_conn_ids,
                lagging,
                wait_begin.elapsed(),
                spf,
            );
            if done {
                break;
            }
            next_slice = grace_left.map_or(slice_millis, |d| {
                (d.as_millis() as u64).clamp(1, slice_millis)
            });
            if stall_slice.is_some() {
                let waited = wait_begin.elapsed();
                if waited >= stall_after {
                    super::video_qos::fast::on_send_stall(
                        frame_controller
                            .send_conn_ids
                            .iter()
                            .filter(|id| !fetched_conn_ids.contains(id))
                            .copied(),
                        waited,
                    );
                }
            }
        }
        latency_stats.on_wait(
            wait_sample && !frame_controller.send_conn_ids.is_empty(),
            wait_begin.elapsed(),
        );
        DISPLAY_CONN_IDS.lock().unwrap().remove(&display_idx);

        // A refresh key frame that is due before the end of this period cuts the sleep short.
        #[cfg(windows)]
        let refresh_due = key_refresh.next_due(spf);
        #[cfg(not(windows))]
        let refresh_due: Option<Instant> = None;
        if deadline_pacing {
            next_tick += spf;
            let now = Instant::now();
            if let Some(due) = refresh_due {
                if due < next_tick {
                    // The schedule continues from the refresh deadline.
                    next_tick = due.max(now);
                }
            }
            if now < next_tick {
                latency_stats.on_sleep(next_tick - now);
                std::thread::sleep(next_tick - now);
            } else if idle {
                // Late only by the capturer's longer timeout, with no frame to catch up on:
                // follow it without counting a re-anchor.
                next_tick = now;
            } else if now - next_tick > spf {
                // More than one period late (a long wait, a stall, a camera slower than the
                // target): start a new schedule from now rather than bursting frames to catch up.
                next_tick = now;
                latency_stats.on_reanchor();
            }
        } else {
            let elapsed = now.elapsed();
            // may need to enable frame(timeout)
            log::trace!("{:?} {:?}", time::Instant::now(), elapsed);
            if elapsed < spf {
                let mut rest = spf - elapsed;
                if let Some(due) = refresh_due {
                    rest = rest.min(due.saturating_duration_since(Instant::now()));
                }
                if !rest.is_zero() {
                    latency_stats.on_sleep(rest);
                    std::thread::sleep(rest);
                }
            }
        }
        latency_stats.tick(spf, deadline_pacing);
    }

    // b25: the service stops capturing this display (unsubscribed or stopped; a restart leaves
    // through bail_switch! instead). Its GDI mark would otherwise keep every other display, the
    // virtual display a connection moved to included, off the texture encoder.
    #[cfg(all(windows, feature = "vram"))]
    if vs.source.is_monitor() {
        VRamEncoder::set_fallback_gdi(sp.name(), false);
        // b30 `l`: the ladder's rung and lock end with the session (a switch leaves through
        // bail_switch! and keeps them).
        ladder_forget(display_idx);
    }
    Ok(())
}

// How long DXGI may wait for a new image under deadline pacing: ceil(spf) + 2 ms. The plain spf
// truncated to ms (16 ms at 60 fps) is shorter than the present interval (16.67 ms), so a loop
// that keeps pace with vsync would time out just before the next present and skip a tick.
fn dxgi_frame_timeout(spf: Duration) -> Duration {
    Duration::from_millis(((spf.as_micros() + 999) / 1000) as u64 + 2)
}

struct Raii {
    display_idx: usize,
    name: String,
    try_vram: bool,
}

impl Raii {
    fn new(display_idx: usize, name: String) -> Self {
        log::info!("new video service: {}", name);
        VIDEO_QOS.lock().unwrap().new_display(name.clone());
        Raii {
            display_idx,
            name,
            try_vram: true,
        }
    }
}

impl Drop for Raii {
    fn drop(&mut self) {
        log::info!("stop video service: {}", self.name);
        #[cfg(feature = "vram")]
        if self.try_vram {
            VRamEncoder::set_not_use(self.name.clone(), false);
        }
        #[cfg(feature = "vram")]
        Encoder::update(scrap::codec::EncodingUpdate::Check);
        VIDEO_QOS.lock().unwrap().remove_display(&self.name);
        DISPLAY_CONN_IDS.lock().unwrap().remove(&self.display_idx);
    }
}

fn setup_encoder(
    c: &CapturerInfo,
    name: String,
    quality: f32,
    client_record: bool,
    record_incoming: bool,
    last_portable_service_running: bool,
    source: VideoSource,
    display_idx: usize,
    stream: &mut super::stream_size::Decision,
) -> ResultType<(
    Encoder,
    EncoderCfg,
    CodecFormat,
    bool,
    Arc<Mutex<Option<Recorder>>>,
)> {
    let encoder_cfg = get_encoder_config(
        &c,
        name.to_string(),
        quality,
        client_record || record_incoming,
        last_portable_service_running,
        source,
        display_idx,
        stream,
    );
    Encoder::set_fallback(&encoder_cfg);
    let codec_format = Encoder::negotiated_codec();
    let recorder = get_recorder(record_incoming, display_idx, source == VideoSource::Camera);
    let use_i444 = Encoder::use_i444(&encoder_cfg);
    let encoder = Encoder::new(encoder_cfg.clone(), use_i444)?;
    Ok((encoder, encoder_cfg, codec_format, use_i444, recorder))
}

// The kind of encoder (config variant and codec) for the primary viewer rule's mark of one that
// refused a forced key frame (`primary::on_new_encoder`).
#[cfg(windows)]
fn encoder_tag(cfg: &EncoderCfg, format: CodecFormat) -> u8 {
    let kind: u8 = match cfg {
        EncoderCfg::VPX(_) => 1,
        EncoderCfg::AOM(_) => 2,
        #[cfg(feature = "hwcodec")]
        EncoderCfg::HWRAM(_) => 3,
        #[cfg(feature = "vram")]
        EncoderCfg::VRAM(_) => 4,
    };
    (kind << 4) | (format as u8 & 0x0f)
}

// The encoder's configured kbps for a ratio, as its `set_quality` computes it, for the fast
// bitrate estimators' conversions (roadmap M16): hwcodec RAM and VRAM encoders are not linear
// in the ratio. None (vpx, aom): linear. QoS checks the curve against the stored bitrate, so a
// fallback encoder with another curve is not misread.
fn bitrate_curve(cfg: &EncoderCfg) -> Option<super::video_qos::BitrateCurve> {
    match cfg {
        #[cfg(feature = "hwcodec")]
        EncoderCfg::HWRAM(c) => {
            let (name, width, height) = (c.name.clone(), c.width, c.height);
            Some(Box::new(move |r| HwRamEncoder::bitrate(&name, width, height, r)))
        }
        #[cfg(feature = "vram")]
        EncoderCfg::VRAM(c) => {
            let (format, width, height) = (c.feature.data_format, c.width, c.height);
            Some(Box::new(move |r| VRamEncoder::bitrate(format, width, height, r)))
        }
        _ => None,
    }
}

fn get_encoder_config(
    c: &CapturerInfo,
    _name: String,
    quality: f32,
    record: bool,
    _portable_service: bool,
    _source: VideoSource,
    _display_idx: usize,
    stream: &mut super::stream_size::Decision,
) -> EncoderCfg {
    stream.reset();
    #[cfg(all(windows, feature = "vram"))]
    if _portable_service || c.is_gdi() || _source == VideoSource::Camera {
        log::info!("gdi:{}, portable:{}", c.is_gdi(), _portable_service);
        VRamEncoder::set_not_use(_name, true);
    }
    #[cfg(feature = "vram")]
    Encoder::update(scrap::codec::EncodingUpdate::Check);
    // https://www.wowza.com/community/t/the-correct-keyframe-interval-in-obs-studio/95162
    let keyframe_interval = if record { Some(240) } else { None };
    let negotiated_codec = Encoder::negotiated_codec();
    match negotiated_codec {
        CodecFormat::H264 | CodecFormat::H265 => {
            #[cfg(feature = "vram")]
            if let Some(feature) = VRamEncoder::try_get(&c.device(), negotiated_codec) {
                // Host stream resolution: only the in-process DXGI capturer of a monitor.
                #[cfg(windows)]
                let dxgi = !c.is_gdi()
                    && !_portable_service
                    && _source.is_monitor()
                    && c._capturer_privacy_mode_id == INVALID_PRIVACY_MODE_CONN_ID;
                #[cfg(not(windows))]
                let dxgi = false;
                stream.vram(
                    VRamEncoder::scales_input(&feature),
                    dxgi,
                    VRamEncoder::rfi_would_open(&feature),
                );
                // b30 `l`: the live ladder's lower rung, on an encoder that scales its input
                // (a scaled input opens without RFI).
                #[cfg(windows)]
                if dxgi && VRamEncoder::scales_input(&feature) {
                    if let Some(limit) = ladder_limit(_display_idx) {
                        let out = super::stream_size::fit(stream.out, Some(limit));
                        if out != stream.out {
                            log::info!(
                                "LATENCY ladder display={} live rung {}x{} -> {}x{}",
                                _display_idx,
                                stream.out.0,
                                stream.out.1,
                                out.0,
                                out.1
                            );
                            stream.out = out;
                            stream.scale_capable = true;
                        }
                    }
                }
                return EncoderCfg::VRAM(VRamEncoderConfig {
                    device: c.device(),
                    width: stream.out.0 as _,
                    height: stream.out.1 as _,
                    quality,
                    feature,
                    keyframe_interval,
                    scaled: stream.scaled(),
                });
            }
            #[cfg(feature = "hwcodec")]
            if let Some(hw) = HwRamEncoder::try_get(negotiated_codec) {
                return EncoderCfg::HWRAM(HwRamEncoderConfig {
                    name: hw.name,
                    mc_name: hw.mc_name,
                    width: c.width,
                    height: c.height,
                    quality,
                    keyframe_interval,
                });
            }
            EncoderCfg::VPX(VpxEncoderConfig {
                width: c.width as _,
                height: c.height as _,
                quality,
                codec: VpxVideoCodecId::VP9,
                keyframe_interval,
            })
        }
        format @ (CodecFormat::VP8 | CodecFormat::VP9) => EncoderCfg::VPX(VpxEncoderConfig {
            width: c.width as _,
            height: c.height as _,
            quality,
            codec: if format == CodecFormat::VP8 {
                VpxVideoCodecId::VP8
            } else {
                VpxVideoCodecId::VP9
            },
            keyframe_interval,
        }),
        CodecFormat::AV1 => EncoderCfg::AOM(AomEncoderConfig {
            width: c.width as _,
            height: c.height as _,
            quality,
            keyframe_interval,
        }),
        _ => EncoderCfg::VPX(VpxEncoderConfig {
            width: c.width as _,
            height: c.height as _,
            quality,
            codec: VpxVideoCodecId::VP9,
            keyframe_interval,
        }),
    }
}

// The size the encoder was opened at.
fn stream_encoder_size(cfg: &EncoderCfg, c: &CapturerInfo) -> (i32, i32) {
    match cfg {
        #[cfg(feature = "vram")]
        EncoderCfg::VRAM(v) => (v.width as i32, v.height as i32),
        _ => (c.width as i32, c.height as i32),
    }
}

#[cfg(all(windows, feature = "vram"))]
#[derive(Debug, PartialEq, Eq)]
enum ModeChange {
    InPlace,
    Restart,
}

/// Host stream resolution: after `ACCESS_LOST` (or a display change seen in the display list) on
/// a scale-capable texture encoder, duplicates the output again on the same device. `InPlace`
/// when the encoder keeps its size for the new mode: capture goes on with no restart, no
/// `SwitchDisplay` and no key frame. `Restart`: today's path (display_changed). A failed
/// re-duplication restarts capture as a DXGI recovery attempt.
#[cfg(all(windows, feature = "vram"))]
fn handle_mode_change(
    c: &mut CapturerInfo,
    encoder: &Encoder,
    display_idx: usize,
    budget: &mut super::stream_size::RedupBudget,
    dxgi_recovery_state: &Mutex<DxgiRecoveryState>,
    latency_stats: &mut super::latency_stats::LatencyStats,
) -> ResultType<ModeChange> {
    use std::io::ErrorKind::{Interrupted, PermissionDenied, Unsupported};
    const RETRY_FOR: Duration = Duration::from_millis(300);
    const RETRY_EVERY: Duration = Duration::from_millis(10);
    let started = Instant::now();
    if c.is_gdi()
        || !encoder.input_texture()
        || !encoder.scales_input_texture()
        || !super::stream_size::is_scale_capable(VideoSource::Monitor, display_idx)
    {
        return Ok(ModeChange::Restart);
    }
    if !budget.take(started) {
        log::info!("mode change: too many in-place re-duplications, restart capture");
        return Ok(ModeChange::Restart);
    }
    let res = loop {
        match c.capturer.reduplicate() {
            Ok(r) => break Ok(r),
            Err(e)
                if matches!(e.kind(), Interrupted | PermissionDenied | ConnectionReset)
                    && started.elapsed() < RETRY_FOR =>
            {
                std::thread::sleep(RETRY_EVERY);
            }
            Err(e) => break Err(e),
        }
    };
    let (origin, width, height) = match res {
        Ok(r) => r,
        Err(e) if e.kind() == Unsupported => return Ok(ModeChange::Restart),
        Err(e) => {
            log::warn!(
                "mode change: re-duplication failed after {:?}: {e:?}, restart capture",
                started.elapsed()
            );
            if dxgi_recovery_state.lock().unwrap().next_attempt().is_some() {
                bail_switch!("dxgi_access_lost");
            }
            // Recovery exhausted: the caller's ACCESS_LOST handling falls back to GDI as before
            // (a restart here would retry DXGI forever, the budget being per capture loop).
            return Ok(ModeChange::Restart);
        }
    };
    let real = (width as i32, height as i32);
    if !super::stream_size::in_place_possible(VideoSource::Monitor, display_idx, real) {
        log::info!(
            "mode change: display {display_idx} now {width}x{height} at {origin:?}, the stream size changes, restart"
        );
        return Ok(ModeChange::Restart);
    }
    c.origin = origin;
    c.width = width;
    c.height = height;
    // The mouse mapping reads the real rectangle from the synced list: refresh it now.
    crate::display_service::check_displays_changed().ok();
    let encoder_size = (encoder.yuvfmt().w as i32, encoder.yuvfmt().h as i32);
    latency_stats.on_redup(encoder_size != real);
    log::info!(
        "LATENCY switch source=monitor display={} reason=mode_change restarts=0 gap_ms={} host={}x{} out={}x{}",
        display_idx,
        started.elapsed().as_millis(),
        width,
        height,
        encoder_size.0,
        encoder_size.1
    );
    Ok(ModeChange::InPlace)
}

/// The synced display list shows this display at another mode than the capturer (the periodic
/// check, or a refresh): try the in-place re-duplication first. On `Restart` the caller's
/// `try_broadcast_display_changed` restarts as before.
#[cfg(all(windows, feature = "vram"))]
fn mode_change_if_display_changed(
    c: &mut CapturerInfo,
    encoder: &Encoder,
    display_idx: usize,
    budget: &mut super::stream_size::RedupBudget,
    dxgi_recovery_state: &Mutex<DxgiRecoveryState>,
    latency_stats: &mut super::latency_stats::LatencyStats,
    refresh: bool,
) -> ResultType<()> {
    if c.is_gdi() || !super::stream_size::is_scale_capable(VideoSource::Monitor, display_idx) {
        return Ok(());
    }
    if refresh {
        crate::display_service::check_displays_changed().ok();
    }
    let Some(d) = check_display_changed(
        c.ndisplay,
        c.current,
        (c.origin.0, c.origin.1, c.width, c.height),
    ) else {
        return Ok(());
    };
    // Only this display's mode or position; a display added or removed restarts as before.
    if (d.x, d.y, d.width, d.height) == (c.origin.0, c.origin.1, c.width as i32, c.height as i32) {
        return Ok(());
    }
    handle_mode_change(
        c,
        encoder,
        display_idx,
        budget,
        dxgi_recovery_state,
        latency_stats,
    )?;
    Ok(())
}

fn get_recorder(
    record_incoming: bool,
    display_idx: usize,
    camera: bool,
) -> Arc<Mutex<Option<Recorder>>> {
    #[cfg(windows)]
    let root = crate::platform::is_root();
    #[cfg(not(windows))]
    let root = false;
    let recorder = if record_incoming {
        use crate::hbbs_http::record_upload;

        let tx = if record_upload::is_enable() {
            let (tx, rx) = std::sync::mpsc::channel();
            record_upload::run(rx);
            Some(tx)
        } else {
            None
        };
        Recorder::new(RecorderContext {
            server: true,
            id: Config::get_id(),
            dir: crate::ui_interface::video_save_directory(root),
            display_idx,
            camera,
            tx,
        })
        .map_or(Default::default(), |r| Arc::new(Mutex::new(Some(r))))
    } else {
        Default::default()
    };

    recorder
}

#[cfg(target_os = "android")]
fn check_change_scale(hardware: bool) -> ResultType<()> {
    use base::config::keys::OPTION_ENABLE_ANDROID_SOFTWARE_ENCODING_HALF_SCALE as SCALE_SOFT;

    // isStart flag is set at the end of startCapture() in Android, wait it to be set.
    let n = 60; // 3s
    for i in 0..n {
        if scrap::is_start() == Some(true) {
            log::info!("start flag is set");
            break;
        }
        log::info!("wait for start, {i}");
        std::thread::sleep(Duration::from_millis(50));
        if i == n - 1 {
            log::error!("wait for start timeout");
        }
    }
    let screen_size = scrap::screen_size();
    let scale_soft = hbb_common::config::option2bool(SCALE_SOFT, &Config::get_option(SCALE_SOFT));
    let half_scale = !hardware && scale_soft;
    log::info!("hardware: {hardware}, scale_soft: {scale_soft}, screen_size: {screen_size:?}",);
    scrap::android::call_main_service_set_by_name(
        "half_scale",
        Some(half_scale.to_string().as_str()),
        None,
    )
    .ok();
    let old_scale = screen_size.2;
    let new_scale = scrap::screen_size().2;
    log::info!("old_scale: {old_scale}, new_scale: {new_scale}");
    if old_scale != new_scale {
        log::info!("switch due to scale changed, {old_scale} -> {new_scale}");
        // switch is not a must, but it is better to do so.
        bail_switch!("scale");
    }
    Ok(())
}

fn check_privacy_mode_changed(
    sp: &GenericService,
    display_idx: usize,
    ci: &CapturerInfo,
) -> ResultType<()> {
    let privacy_mode_id_2 = get_privacy_mode_conn_id().unwrap_or(INVALID_PRIVACY_MODE_CONN_ID);
    if ci.privacy_mode_id != privacy_mode_id_2 {
        if privacy_mode_id_2 != INVALID_PRIVACY_MODE_CONN_ID {
            let msg_out = crate::common::make_privacy_mode_msg(
                back_notification::PrivacyModeState::PrvOnByOther,
                "".to_owned(),
            );
            sp.send_to_others(msg_out, privacy_mode_id_2);
        }
        log::info!("switch due to privacy mode changed");
        try_broadcast_display_changed(&sp, display_idx, ci, true).ok();
        bail_switch!("privacy_mode");
    }
    Ok(())
}

// Privacy mode 2 can switch to the virtual display between two runs of this service: one run
// exits before the switch, the next starts on the new display with the new privacy id, and no
// check sees a change. Announce the display whenever capture starts in privacy mode 2.
#[cfg(windows)]
fn announce_privacy_mode_display(
    sp: &GenericService,
    display_idx: usize,
    ci: &CapturerInfo,
) -> ResultType<()> {
    if ci.privacy_mode_id == INVALID_PRIVACY_MODE_CONN_ID
        || !is_current_privacy_mode_impl(crate::privacy_mode::PRIVACY_MODE_IMPL_WIN_VIRTUAL_DISPLAY)
    {
        return Ok(());
    }
    crate::display_service::check_displays_changed().ok();
    // `make_display_changed_msg` falls back to `display_idx`'s info; resolved here, so the
    // stream-size note below records the display the message describes.
    let display = display_service::get_display_info(ci.current)
        .or_else(|| display_service::get_display_info(display_idx));
    let Some(msg_out) =
        make_display_changed_msg(display_idx, display.clone(), VideoSource::Monitor)
    else {
        return Ok(());
    };
    let msg_out = Arc::new(msg_out);
    sp.send_shared(msg_out.clone());
    // What the viewers were told (stream size), as for every SwitchDisplay of this service.
    if let Some(display) = &display {
        super::stream_size::note_switch_display(VideoSource::Monitor, display_idx, display);
    }
    sp.snapshot(move |sps| {
        sps.send_shared(msg_out.clone());
        Ok(())
    })
}

#[inline]
fn refresh_allowed(unfed: bool, warmed_up: bool, latency_free: bool) -> bool {
    // Only VideoToolbox has been seen to need this; other platforms keep refreshing as before.
    !cfg!(target_os = "macos") || unfed || warmed_up || latency_free
}

#[inline]
fn handle_one_frame(
    display: usize,
    sp: &GenericService,
    frame: EncodeInput,
    ms: i64,
    encoder: &mut Encoder,
    recorder: Arc<Mutex<Option<Recorder>>>,
    encode_fail_counter: &mut usize,
    first_frame: &mut bool,
    encoder_warmed_up: &mut bool,
    width: usize,
    height: usize,
    latency_stats: &mut super::latency_stats::LatencyStats,
    rfi: &mut RfiPending,
) -> ResultType<(static_refresh::FrameEncodeResult, Option<Encoded>)> {
    check_new_subscriber(sp)?;

    let mut send_conn_ids: HashSet<i32> = Default::default();
    let mut encoded = None;
    let mut vpx_no_output = false;
    let first = *first_frame;
    *first_frame = false;
    let result = encoder.encode_to_message(frame, ms);
    if let Some(us) = encoder.take_hw_encode_us() {
        latency_stats.on_hw_encode(us);
    }
    if result.is_ok() {
        if let Some(qp) = encoder.last_qp() {
            latency_stats.on_qp(qp);
        }
    }
    match result {
        Ok(vf) => {
            *encode_fail_counter = 0;
            *encoder_warmed_up = true;
            let recovery = rfi.take(encoder);
            let (ids, info) = send_encoded(
                display,
                sp,
                vf,
                &recorder,
                width,
                height,
                latency_stats,
                recovery,
            );
            rfi.on_sent(&info);
            send_conn_ids = ids;
            encoded = Some(info);
        }
        Err(e) => {
            vpx_no_output = e.is::<scrap::VpxNoOutput>();
            *encode_fail_counter += 1;
            // Encoding errors are not frequent except on Android
            if !cfg!(target_os = "android") {
                log::error!("encode fail: {e:?}, times: {}", *encode_fail_counter,);
            }
            let max_fail_times = if cfg!(target_os = "android") && encoder.is_hardware() {
                9
            } else {
                3
            };
            let repeat = !encoder.latency_free();
            // repeat encoders can reach max_fail_times on the first frame
            if (first && !repeat) || *encode_fail_counter >= max_fail_times {
                *encode_fail_counter = 0;
                if encoder.is_hardware() {
                    encoder.disable();
                    log::error!("switch due to encoding fails, first frame: {first}, error: {e:?}");
                    bail_switch!("encode_fail");
                }
            }
            match e.to_string().as_str() {
                scrap::codec::ENCODE_NEED_SWITCH => {
                    encoder.disable();
                    log::error!("switch due to encoder need switch");
                    bail_switch!("encoder_need_switch");
                }
                _ => {}
            }
        }
    }
    Ok((
        static_refresh::FrameEncodeResult {
            send_conn_ids,
            vpx_no_output,
        },
        encoded,
    ))
}

fn check_new_subscriber(sp: &GenericService) -> ResultType<()> {
    sp.snapshot(|sps| {
        // so that new sub and old sub share the same encoder after switch
        if sps.has_subscribes() {
            log::info!("switch due to new subscriber");
            bail_switch!("new_subscriber");
        }
        Ok(())
    })
}

/// b23 GDR: asks the encoder for an intra-refresh wave instead of a key frame. False (the caller
/// forces a key frame): no waves on this encoder, or `gdr::BUDGET_MAX` waves within
/// `gdr::BUDGET_WINDOW` already.
#[cfg_attr(not(windows), allow(dead_code))]
fn start_wave(
    encoder: &mut Encoder,
    budget: &mut crate::udp_video::gdr::WaveBudget,
    display: usize,
    reason: &str,
) -> bool {
    if !budget.take(Instant::now()) {
        // Requests come at the rate of the viewers' losses.
        hbb_common::throttled_log!(
            Duration::from_secs(1),
            info,
            "GDR host display={display} gdr_budget: {} waves in {} s, key frame instead ({reason})",
            crate::udp_video::gdr::BUDGET_MAX,
            crate::udp_video::gdr::BUDGET_WINDOW.as_secs()
        );
        return false;
    }
    if !encoder.request_wave() {
        budget.refund();
        return false;
    }
    log::info!("GDR host display={display} gdr_start reason={reason}");
    true
}

// Records and sends one encoded frame to the display's connections. `recovery`: the frame is
// the recovery point after invalidating from this pts on (M22), registered for the lanes first.
fn send_encoded(
    display: usize,
    sp: &GenericService,
    mut vf: VideoFrame,
    recorder: &Arc<Mutex<Option<Recorder>>>,
    width: usize,
    height: usize,
    latency_stats: &mut super::latency_stats::LatencyStats,
    recovery: Option<i64>,
) -> (HashSet<i32>, Encoded) {
    vf.display = display as _;
    let mut msg = Message::new();
    msg.set_video_frame(vf);
    let mut encoded = Encoded::default();
    let mut pts = None;
    for f in super::latency_stats::encoded_frames(&msg).unwrap_or_default() {
        encoded.key |= f.key;
        encoded.bytes += f.data.len();
        pts.get_or_insert(f.pts);
    }
    if let (Some(bound), Some(pts)) = (recovery, pts) {
        crate::udp_video::rfi::register(display, pts, bound);
        latency_stats.on_recovery(encoded.bytes);
    }
    recorder
        .lock()
        .unwrap()
        .as_mut()
        .map(|r| r.write_message(&msg, width, height));
    latency_stats.on_encoded(&msg);
    let send_conn_ids = sp.send_video_frame(msg);
    if !send_conn_ids.is_empty() {
        latency_stats.on_sent();
    }
    (send_conn_ids, encoded)
}

/// Encodes the kept last image again without a new capture: VRAM re-encodes its NV12 surface,
/// YUV encoders the kept YUV buffer; a pending forced key frame applies. Errors never count as
/// encode failures and never disable the encoder: the caller restarts or stops refining.
#[cfg(windows)]
fn encode_kept_frame(
    display: usize,
    sp: &GenericService,
    encoder: &mut Encoder,
    yuv: &[u8],
    ms: i64,
    recorder: &Arc<Mutex<Option<Recorder>>>,
    width: usize,
    height: usize,
    latency_stats: &mut super::latency_stats::LatencyStats,
    rfi: &mut RfiPending,
) -> ResultType<(HashSet<i32>, Encoded)> {
    #[cfg(feature = "vram")]
    let texture = encoder.input_texture();
    #[cfg(not(feature = "vram"))]
    let texture = false;
    let vf = if texture {
        encoder.encode_last(ms)?
    } else if !yuv.is_empty() {
        encoder.encode_to_message(EncodeInput::YUV(yuv), ms)?
    } else {
        bail!("no kept image");
    };
    let recovery = rfi.take(encoder);
    let (ids, info) = send_encoded(
        display,
        sp,
        vf,
        recorder,
        width,
        height,
        latency_stats,
        recovery,
    );
    rfi.on_sent(&info);
    Ok((ids, info))
}

/// `enable-refresh-keyframe=Y`, unless the internet encoder profile is on (`wan-encoder-profile`):
/// then a refresh restarts capture as in the 2026-11-17 baseline build.
pub(crate) fn refresh_keyframe_enabled() -> bool {
    Config::get_option(base::config::keys::OPTION_ENABLE_REFRESH_KEYFRAME) == "Y"
        && !scrap::codec::wan_encoder_profile()
}

#[cfg(windows)]
fn request_refresh_key(
    encoder: &mut Encoder,
    key_refresh: &mut super::key_refresh::KeyRefresh,
) -> ResultType<()> {
    if !encoder.request_keyframe() {
        log::info!("refresh: this encoder has no forced key frame, switch");
        bail_switch!("refresh_unsupported");
    }
    key_refresh.on_requested(Instant::now());
    Ok(())
}

#[inline]
pub fn refresh() {
    #[cfg(target_os = "android")]
    Display::refresh_size();
}

#[cfg(windows)]
fn start_uac_elevation_check() {
    static START: Once = Once::new();
    START.call_once(|| {
        if !crate::platform::is_installed() && !crate::platform::is_root() {
            std::thread::spawn(|| loop {
                std::thread::sleep(std::time::Duration::from_secs(1));
                if let Ok(uac) = is_process_consent_running() {
                    *IS_UAC_RUNNING.lock().unwrap() = uac;
                }
                if !crate::platform::is_elevated(None).unwrap_or(false) {
                    if let Ok(elevated) = crate::platform::is_foreground_window_elevated() {
                        *IS_FOREGROUND_WINDOW_ELEVATED.lock().unwrap() = elevated;
                    }
                }
            });
        }
    });
}

#[inline]
fn try_broadcast_display_changed(
    sp: &GenericService,
    display_idx: usize,
    cap: &CapturerInfo,
    refresh: bool,
) -> ResultType<()> {
    if refresh {
        // Get display information immediately.
        crate::display_service::check_displays_changed().ok();
    }
    if let Some(display) = check_display_changed(
        cap.ndisplay,
        cap.current,
        (cap.origin.0, cap.origin.1, cap.width, cap.height),
    ) {
        log::info!("Display {} changed", display);
        if let Some(msg_out) =
            make_display_changed_msg(display_idx, Some(display.clone()), VideoSource::Monitor)
        {
            let msg_out = Arc::new(msg_out);
            sp.send_shared(msg_out.clone());
            super::stream_size::note_switch_display(VideoSource::Monitor, display_idx, &display);
            // switch display may occur before the first video frame, add snapshot to send to new subscribers
            sp.snapshot(move |sps| {
                sps.send_shared(msg_out.clone());
                Ok(())
            })?;
            bail_switch!("display_changed");
        }
    }
    Ok(())
}

pub fn make_display_changed_msg(
    display_idx: usize,
    opt_display: Option<DisplayInfo>,
    source: VideoSource,
) -> Option<Message> {
    let mut display = match opt_display {
        Some(d) => d,
        None => match source {
            VideoSource::Monitor => display_service::get_display_info(display_idx)?,
            VideoSource::Camera => camera::Cameras::get_sync_cameras()
                .get(display_idx)?
                .clone(),
        },
    };
    // The stream size; `display.name` (supported modes below) stays the real display's.
    super::stream_size::rewrite_display(source, display_idx, &mut display);
    let mut misc = Misc::new();
    misc.set_switch_display(SwitchDisplay {
        display: display_idx as _,
        x: display.x,
        y: display.y,
        width: display.width,
        height: display.height,
        cursor_embedded: match source {
            VideoSource::Monitor => display_service::capture_cursor_embedded(),
            VideoSource::Camera => false,
        },
        #[cfg(not(target_os = "android"))]
        resolutions: Some(SupportedResolutions {
            resolutions: match source {
                VideoSource::Monitor => {
                    if display.name.is_empty() {
                        vec![]
                    } else {
                        crate::platform::resolutions(&display.name)
                    }
                }
                VideoSource::Camera => camera::Cameras::get_camera_resolution(display_idx)
                    .ok()
                    .into_iter()
                    .collect(),
            },
            ..SupportedResolutions::default()
        })
        .into(),
        original_resolution: display.original_resolution,
        ..Default::default()
    });
    let mut msg_out = Message::new();
    msg_out.set_misc(misc);
    Some(msg_out)
}

fn check_qos(
    encoder: &mut Encoder,
    ratio: &mut f32,
    spf: &mut Duration,
    client_record: bool,
    send_counter: &mut usize,
    second_instant: &mut Instant,
    name: &str,
    #[cfg(windows)] virtual_fps: &mut Option<super::virtual_fps::VirtualFps>,
    latency_stats: &mut super::latency_stats::LatencyStats,
) -> ResultType<()> {
    let mut video_qos = VIDEO_QOS.lock().unwrap();
    *spf = video_qos.spf();
    let fps_cap = video_qos.fps();
    let mut measured_fps = None;
    // b30 `v`: whether an internet viewer has the virtual fps scale cap, once a second.
    #[cfg_attr(not(windows), allow(unused_mut, unused_variables))]
    let mut vfps_cap = None;
    // Fast mode (roadmap M16): a cut the encoder takes now, for its reaction time.
    let mut fast_cut = None;
    if *ratio != video_qos.ratio() {
        *ratio = video_qos.ratio();
        if encoder.support_changing_quality() {
            // b23: an encoder that takes kbps gets the stream curve's kbps for the ratio.
            match super::video_qos::kbps_for(&video_qos, encoder, *ratio) {
                Some(kbps) => {
                    if let Some(r) = encoder.set_bitrate_kbps(kbps) {
                        allow_err!(r);
                    }
                    latency_stats.on_kbps_cfg(kbps);
                }
                None => allow_err!(encoder.set_quality(*ratio)),
            }
            video_qos.store_bitrate_at(encoder.bitrate(), *ratio);
            fast_cut = video_qos.take_fast_cut();
        } else {
            // Now only vaapi doesn't support changing quality
            if !video_qos.in_vbr_state() && !video_qos.latest_quality().is_custom() {
                log::info!("switch to change quality");
                bail_switch!("quality");
            }
        }
    }
    if client_record != video_qos.record() {
        log::info!("switch due to record changed");
        bail_switch!("record");
    }
    let window = second_instant.elapsed();
    if window > Duration::from_secs(1) {
        measured_fps = Some(*send_counter as f64 / window.as_secs_f64());
        *second_instant = Instant::now();
        video_qos.update_display_data(&name, *send_counter);
        *send_counter = 0;
        vfps_cap = Some(video_qos.any_wan_flag(|id| {
            super::video_qos::fast::abr_flags(id).vfps_cap
        }));
        // b23: the curve's kbps can change at the same ratio (wan-max-kbps of an internet viewer
        // joining or leaving): checked once a second. A value the encoder refused is not asked
        // again every second (its error would repeat in the log).
        if let Some(kbps) = super::video_qos::kbps_for(&video_qos, encoder, *ratio)
            .filter(|k| *k != encoder.bitrate() && Some(*k) != latency_stats.kbps_cfg())
        {
            if let Some(r) = encoder.set_bitrate_kbps(kbps) {
                allow_err!(r);
            }
            latency_stats.on_kbps_cfg(kbps);
            video_qos.store_bitrate_at(encoder.bitrate(), *ratio);
        }
    }
    drop(video_qos);
    if let Some((conn, onset, unlogged)) = fast_cut {
        log::info!(
            "FASTABR applied conn={} display={} ratio={:.3} kbps={} reaction_ms={} unlogged={}",
            conn,
            name,
            *ratio,
            encoder.bitrate(),
            onset.elapsed().as_millis(),
            unlogged
        );
    }
    // Virtual framerate, after the lock: the NVENC SDK driver reconfigures the encoder here.
    #[cfg(windows)]
    if let Some(vf) = virtual_fps.as_mut() {
        if let Some(on) = vfps_cap {
            if vf.set_scale_cap(on) {
                log::info!(
                    "virtual fps: {name} scale cap {}",
                    if on { "1.2 (internet, v)" } else { "off" }
                );
            }
        }
        if let Some(fps) = vf.next(fps_cap, measured_fps) {
            let first = vf.applied() == 0;
            if encoder.set_fps(fps) {
                vf.on_applied(fps);
                latency_stats.on_virtual_fps(fps);
                if first {
                    log::info!("virtual fps: {name} encoder runs at {fps} fps (cap {fps_cap})");
                }
            } else {
                // Back to neutral before giving up: at the nominal rate FFmpeg nvenc's scale is 1
                // and the NVENC SDK driver runs at the rate it was opened with, i.e. "off".
                let applied = vf.applied();
                let nominal = scrap::codec::nvenc_nominal_fps();
                if applied == 0 || applied == nominal || (nominal > 0 && encoder.set_fps(nominal)) {
                    log::warn!("virtual fps: {name} encoder refused {fps} fps, off until restart");
                    latency_stats.on_virtual_fps(0);
                } else {
                    // `vfps` keeps reporting the rate the encoder is stuck at.
                    log::warn!(
                        "virtual fps: {name} encoder refused {fps} fps and the reset to {nominal}, stays at {applied} fps until restart"
                    );
                }
                *virtual_fps = None;
            }
        }
    }
    #[cfg(not(windows))]
    let _ = (fps_cap, measured_fps, latency_stats, vfps_cap);
    Ok(())
}

pub fn set_take_screenshot(source: VideoSource, display_idx: usize, sid: String, tx: Sender) {
    SCREENSHOTS.lock().unwrap().insert(
        (source, display_idx),
        Screenshot {
            sid,
            tx,
            restore_vram: false,
        },
    );
}

// We need to this function, because the `stride` may be larger than `width * 4`.
fn get_rgba_from_pixelbuf<'a>(pixbuf: &scrap::PixelBuffer<'a>) -> ResultType<Vec<u8>> {
    let w = pixbuf.width();
    let h = pixbuf.height();
    let stride = pixbuf.stride();
    let Some(s) = stride.get(0) else {
        bail!("Invalid pixel buf stride.")
    };

    if *s == w * 4 {
        let mut rgba = vec![];
        scrap::convert(pixbuf, scrap::Pixfmt::RGBA, &mut rgba)?;
        Ok(rgba)
    } else {
        let bgra = pixbuf.data();
        let mut bit_flipped = Vec::with_capacity(w * h * 4);
        for y in 0..h {
            for x in 0..w {
                let i = s * y + 4 * x;
                bit_flipped.extend_from_slice(&[bgra[i + 2], bgra[i + 1], bgra[i], bgra[i + 3]]);
            }
        }
        Ok(bit_flipped)
    }
}

fn handle_screenshot(screenshot: Screenshot, msg: String, w: usize, h: usize, data: Vec<u8>) {
    let mut response = ScreenshotResponse::new();
    response.sid = screenshot.sid;
    if msg.is_empty() {
        if data.is_empty() {
            response.msg = "Failed to take screenshot, please try again later.".to_owned();
        } else {
            fn encode_png(width: usize, height: usize, rgba: Vec<u8>) -> ResultType<Vec<u8>> {
                let mut png = Vec::new();
                let mut encoder =
                    repng::Options::smallest(width as _, height as _).build(&mut png)?;
                encoder.write(&rgba)?;
                encoder.finish()?;
                Ok(png)
            }
            match encode_png(w as _, h as _, data) {
                Ok(png) => {
                    response.data = png.into();
                }
                Err(e) => {
                    response.msg = format!("Error encoding png: {}", e);
                }
            }
        }
    } else {
        response.msg = msg;
    }
    let mut msg_out = Message::new();
    msg_out.set_screenshot_response(response);
    if let Err(e) = screenshot
        .tx
        .send((hbb_common::tokio::time::Instant::now(), Arc::new(msg_out)))
    {
        log::error!("Failed to send screenshot, {}", e);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn latency_rfi_restore_b26_once_after_unscaled_settles() {
        let t0 = Instant::now();
        let ms = Duration::from_millis;
        let mut r = RfiRestore::new(true);
        assert!(!r.settled(true, t0));
        // In-place mode change: the input is unscaled from t0 + 100 ms.
        assert!(!r.settled(false, t0 + ms(100)));
        assert!(!r.settled(false, t0 + ms(100) + RFI_RESTORE_SETTLE - ms(1)));
        assert!(r.settled(false, t0 + ms(100) + RFI_RESTORE_SETTLE));
        r.done();
        assert!(!r.settled(false, t0 + ms(100) + RFI_RESTORE_SETTLE * 10));
    }

    /// b26 review: a check that could not decide (no internet lane yet) looks again later.
    #[test]
    fn latency_rfi_restore_b26_retry_looks_again() {
        let t0 = Instant::now();
        let mut r = RfiRestore::new(true);
        assert!(!r.settled(false, t0));
        assert!(r.settled(false, t0 + RFI_RESTORE_SETTLE));
        r.retry(t0 + RFI_RESTORE_SETTLE);
        assert!(!r.settled(false, t0 + RFI_RESTORE_SETTLE * 2 - Duration::from_millis(1)));
        assert!(r.settled(false, t0 + RFI_RESTORE_SETTLE * 2));
    }

    #[test]
    fn latency_rfi_restore_b26_never_for_an_unscaled_open() {
        let t0 = Instant::now();
        let mut r = RfiRestore::new(false);
        assert!(!r.settled(false, t0));
        assert!(!r.settled(false, t0 + RFI_RESTORE_SETTLE * 10));
    }

    #[test]
    fn latency_rfi_restore_b26_mode_flaps_restart_the_settle_and_rearm() {
        let t0 = Instant::now();
        let ms = Duration::from_millis;
        let mut r = RfiRestore::new(true);
        // A fullscreen game sets several modes: scaled again before the settle ends.
        assert!(!r.settled(false, t0));
        assert!(!r.settled(true, t0 + ms(300)));
        assert!(!r.settled(false, t0 + ms(600)));
        assert!(!r.settled(false, t0 + RFI_RESTORE_SETTLE));
        assert!(r.settled(false, t0 + ms(600) + RFI_RESTORE_SETTLE));
        r.done();
        // A later scaled -> unscaled change gets its own look.
        let t1 = t0 + RFI_RESTORE_SETTLE * 10;
        assert!(!r.settled(true, t1));
        assert!(!r.settled(false, t1 + ms(1)));
        assert!(r.settled(false, t1 + ms(1) + RFI_RESTORE_SETTLE));
    }

    #[test]
    fn refresh_waits_for_hw_encoder_warmup() {
        // Deferred on macOS only; everywhere else a refresh is always allowed.
        assert_eq!(
            refresh_allowed(false, false, false),
            !cfg!(target_os = "macos")
        );
        assert!(refresh_allowed(false, true, false));
        assert!(refresh_allowed(false, false, true));
        // Nothing fed yet: no warm-up to lose, and a refresh can restart a stalled capturer.
        assert!(refresh_allowed(true, false, false));
    }
}

/// b30 (area 5): `l`, the live resolution ladder.
#[cfg(test)]
mod b30_ladder_tests {
    use super::*;

    const S: Duration = Duration::from_secs(1);
    const CONNS: &[i32] = &[7];

    // One tick a second for `secs` at `kbps`; the steps taken.
    fn ticks(
        l: &mut LiveLadder,
        t: &mut Instant,
        secs: u64,
        kbps: u32,
        eligible: bool,
    ) -> Vec<LadderStep> {
        let mut out = Vec::new();
        for _ in 0..secs {
            *t += S;
            out.extend(l.tick(*t, CONNS, kbps, eligible));
        }
        out
    }

    #[test]
    fn b30_ladder_hysteresis_and_dwell() {
        let mut t = Instant::now();
        let mut l = LiveLadder::default();
        // 3001 kbps never goes down; 3000 for 9 s does not either.
        assert!(ticks(&mut l, &mut t, 30, 3001, true).is_empty());
        assert!(ticks(&mut l, &mut t, 10, 3000, true).is_empty());
        // The 11th second at or under 3000 (10 s after the first): down, once.
        assert_eq!(ticks(&mut l, &mut t, 1, 2500, true), vec![LadderStep::Down]);
        assert!(l.low());
        assert!(ticks(&mut l, &mut t, 5, 2500, true).is_empty());
        // 4499 never goes up; 4500 for 30 s does, not before.
        assert!(ticks(&mut l, &mut t, 40, 4499, true).is_empty());
        assert!(ticks(&mut l, &mut t, 30, 4500, true).is_empty());
        assert_eq!(ticks(&mut l, &mut t, 1, 6000, true), vec![LadderStep::Up]);
        assert!(!l.low());
        // Dwell: a collapse right after an up waits 30 s on the rung, then 10 s at 3000 are
        // already behind it.
        let d = ticks(&mut l, &mut t, 29, 1000, true);
        assert!(d.is_empty(), "{d:?}");
        assert_eq!(ticks(&mut l, &mut t, 1, 1000, true), vec![LadderStep::Down]);
        // A bitrate between the thresholds holds the rung.
        assert!(ticks(&mut l, &mut t, 120, 3500, true).is_empty());
        assert!(l.low());
    }

    #[test]
    fn b30_ladder_locks_after_four_switches_in_5_min() {
        let mut t = Instant::now();
        let mut l = LiveLadder::default();
        let mut steps = Vec::new();
        for _ in 0..6 {
            steps.extend(ticks(&mut l, &mut t, 31, 1000, true));
            steps.extend(ticks(&mut l, &mut t, 31, 8000, true));
        }
        // Down, up, down; the up that would be the 4th switch in 5 minutes is not made: the
        // lower rung for the rest of the session.
        assert_eq!(
            steps,
            vec![LadderStep::Down, LadderStep::Up, LadderStep::Down]
        );
        assert!(l.low() && l.locked());
        assert!(ticks(&mut l, &mut t, 600, 9000, true).is_empty());
        // A new session (other viewers) starts unlocked, on the rung the encoder has.
        let mut t2 = t + S;
        assert_eq!(l.tick(t2, &[8], 9000, true), None);
        assert!(!l.locked() && l.low());
        for _ in 0..30 {
            t2 += S;
            if let Some(s) = l.tick(t2, &[8], 9000, true) {
                assert_eq!(s, LadderStep::Up);
                return;
            }
        }
        panic!("no up in the new session");
    }

    #[test]
    fn b30_ladder_lock_window_is_5_min() {
        let mut t = Instant::now();
        let mut l = LiveLadder::default();
        // Fast switching: down, up, down as soon as dwell and holds allow.
        assert_eq!(ticks(&mut l, &mut t, 11, 1000, true), vec![LadderStep::Down]);
        assert_eq!(ticks(&mut l, &mut t, 31, 8000, true), vec![LadderStep::Up]);
        assert_eq!(ticks(&mut l, &mut t, 31, 1000, true), vec![LadderStep::Down]);
        // Three switches in 73 s: the next up would be the 4th, so it is not made.
        assert!(ticks(&mut l, &mut t, 60, 8000, true).is_empty());
        assert!(l.locked());
        // Spread out over more than 5 minutes there is no lock.
        let mut t = Instant::now();
        let mut l = LiveLadder::default();
        let mut n = 0;
        for _ in 0..4 {
            n += ticks(&mut l, &mut t, 200, 1000, true).len();
            n += ticks(&mut l, &mut t, 200, 8000, true).len();
        }
        assert_eq!(n, 8);
        assert!(!l.locked() && !l.low());
    }

    #[test]
    fn b30_ladder_one_restart_per_switch_and_lan_back_up() {
        let mut t = Instant::now();
        let mut l = LiveLadder::default();
        // Exactly one step (one restart, whose first frame is the one key frame) per switch.
        let d = ticks(&mut l, &mut t, 60, 1000, true);
        assert_eq!(d, vec![LadderStep::Down]);
        // Not eligible any more (a LAN viewer joined, the flag went off): back up at once,
        // dwell or not, once.
        t += S;
        assert_eq!(l.tick(t, CONNS, 1000, false), Some(LadderStep::Up));
        assert!(!l.low());
        assert!(ticks(&mut l, &mut t, 60, 1000, false).is_empty());
        // Never down while not eligible (LAN unchanged).
        let mut l = LiveLadder::default();
        assert!(ticks(&mut l, &mut t, 120, 100, false).is_empty());
        assert!(!l.low());
    }

    #[test]
    fn b30_ladder_low_rung_size() {
        use super::super::stream_size::fit;
        assert_eq!(fit((1920, 1080), Some(LADDER_LOW)), (1280, 720));
        assert_eq!(fit((2560, 1440), Some(LADDER_LOW)), (1280, 720));
        assert_eq!(fit((1280, 720), Some(LADDER_LOW)), (1280, 720));
        // The shared table: no state, no limit; a display the ladder never ran on stays so.
        assert_eq!(ladder_limit(usize::MAX - 3), None);
        let t = Instant::now();
        assert_eq!(ladder_tick(usize::MAX - 3, t, &[1], 100, false), None);
        assert!(LIVE_LADDERS.lock().unwrap().get(&(usize::MAX - 3)).is_none());
    }

    /// Review: A/B flips (eligible every other minute) at a low bitrate switch at most 4 times
    /// in 5 minutes; the forced up counts toward the lock and a locked ladder never goes down.
    #[test]
    fn b30_ladder_ab_flips_bounded_by_lock() {
        let mut t = Instant::now();
        let mut l = LiveLadder::default();
        let mut steps = Vec::new();
        for _ in 0..10 {
            steps.extend(ticks(&mut l, &mut t, 60, 1000, true));
            steps.extend(ticks(&mut l, &mut t, 60, 1000, false));
        }
        assert_eq!(
            steps,
            vec![
                LadderStep::Down,
                LadderStep::Up,
                LadderStep::Down,
                LadderStep::Up
            ]
        );
        assert!(l.locked() && !l.low());
        // A viewer joining the session (same session) keeps the lock.
        t += S;
        assert_eq!(l.tick(t, &[7, 9], 1000, true), None);
        t += S;
        assert_eq!(l.tick(t, &[9], 1000, true), None);
        assert!(l.locked());
    }

    /// Review: the lower rung does not carry over to the next session: the size limit applies
    /// only while eligible, and the capture loop's end forgets the display's ladder.
    #[test]
    fn b30_ladder_no_carry_over() {
        let d = usize::MAX - 5;
        let mut t = Instant::now();
        let mut steps = Vec::new();
        for _ in 0..11 {
            t += S;
            steps.extend(ladder_tick(d, t, CONNS, 1000, true));
        }
        assert_eq!(steps.len(), 1);
        assert_eq!(ladder_limit(d), Some(LADDER_LOW));
        // The internet session ends: its capture loop ends with the last viewer.
        ladder_forget(d);
        assert_eq!(ladder_limit(d), None);
        // A LAN viewer: no limit, no state, no restart.
        t += S;
        assert_eq!(ladder_tick(d, t, &[8], 1000, false), None);
        assert!(LIVE_LADDERS.lock().unwrap().get(&d).is_none());
        // A stale low entry that is not eligible gives no size limit.
        LIVE_LADDERS.lock().unwrap().insert(
            d,
            LiveLadder {
                low: true,
                eligible: false,
                ..Default::default()
            },
        );
        assert_eq!(ladder_limit(d), None);
        ladder_forget(d);
    }
}
