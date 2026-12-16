//! Host-side latency measurement of the capture loop and of each connection's select loop.
//! Measurement and logging only. What each number means: docs/LATENCY-METRICS.md.

use super::video_service::VideoSource;
use crate::client::latency::{format_summary, Samples, Summary, REPORT_INTERVAL};
use base::{
    config::keys,
    message_proto::{message, video_frame, Message},
};
use hbb_common::{config::Config, log};
use std::{
    cell::Cell,
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

// A video frame write longer than this is counted in `send_slow` (fixed, not the frame period).
const SLOW_SEND: Duration = Duration::from_millis(16);
// A select-loop branch body longer than this is counted in `busy_slow`.
const SLOW_BUSY: Duration = Duration::from_millis(16);
// A MouseEvent arrival gap longer than this is counted in `in_slow`.
const SLOW_INPUT_GAP: Duration = Duration::from_millis(16);
// Longer gaps between two MouseEvents are a pause of the user, not a stall: left out of `in_gap`.
const MAX_INPUT_GAP: Duration = Duration::from_secs(1);
// A capture restart whose first frame comes later than this is not reported as a `gap`: the
// session that asked for it is most likely gone, and the next one started the service anew.
const MAX_GAP: Duration = Duration::from_secs(60);
// At most one `LATENCY switch` line per display and source in this period.
const SWITCH_LOG_INTERVAL: Duration = Duration::from_secs(1);
const MAX_REASON_LEN: usize = 60;
// Per-frame records (`udp-video-frame-log=Y`): one `LATENCY frames` line per this period, or
// sooner once this many records wait.
const FRAME_LOG_INTERVAL: Duration = Duration::from_secs(1);
const FRAME_LOG_MAX: usize = 256;

// Video frame writes of the connections (connection.rs `rx_video`), per display, until that
// display's capture loop reports. Mirrors `LatencyStats::enabled`, so with logging off the
// per-frame cost is two clock reads (at the call site) plus one atomic load. Also gates the
// capture-restart (`gap`) bookkeeping.
static SEND_ENABLED: AtomicBool = AtomicBool::new(false);
lazy_static::lazy_static! {
    static ref SENDS: Mutex<HashMap<usize, Sends>> = Default::default();
    // A capture restart (or refresh request) per source and display, until the first frame
    // of the restarted capture loop is sent.
    static ref GAPS: Mutex<HashMap<(VideoSource, usize), Gap>> = Default::default();
    // When the last `LATENCY switch` line of a source and display was logged, and how many
    // were not logged since.
    static ref SWITCH_LOGS: Mutex<HashMap<(VideoSource, usize), (Option<Instant>, usize)>> = Default::default();
}

thread_local! {
    // The reason of the `bail!("SWITCH")` about to happen on this video service thread, set by
    // `note_switch` and taken by `on_restart`.
    static SWITCH_REASON: Cell<&'static str> = Cell::new("");
}

#[derive(Default)]
struct Sends {
    samples: Samples,
    slow: usize,
}

/// `stream.send` of one video frame on one connection. On TCP: protobuf serialization,
/// encryption and the write into the socket, including the wait for send-buffer space.
pub(super) fn on_video_send(msg: &Message, send: Duration) {
    if !SEND_ENABLED.load(Ordering::Relaxed) {
        return;
    }
    if let Some(message::Union::VideoFrame(vf)) = &msg.union {
        let mut sends = SENDS.lock().unwrap();
        let s = sends.entry(vf.display as usize).or_default();
        s.samples.push(send);
        if send > SLOW_SEND {
            s.slow += 1;
        }
    }
}

/// A capture restart, from the first request or `SWITCH` until the restarted loop sent a frame.
pub(super) struct Gap {
    since: Instant,
    reason: String,
    restarts: usize,
}

/// Names the reason of the `bail!("SWITCH")` that follows on this video service thread.
pub(super) fn note_switch(reason: &'static str) {
    SWITCH_REASON.with(|r| r.set(reason));
}

/// A viewer asked to refresh this display (`RefreshVideo`): the gap starts here, not when the
/// capture loop sees the request.
pub(super) fn on_refresh_request(source: VideoSource, display: usize) {
    if !SEND_ENABLED.load(Ordering::Relaxed) {
        return;
    }
    GAPS.lock()
        .unwrap()
        .entry((source, display))
        .or_insert_with(|| Gap {
            since: Instant::now(),
            reason: String::new(),
            restarts: 0,
        });
}

/// The capture loop of this source and display returned an error and will be restarted.
pub(super) fn on_restart(source: VideoSource, display: usize, err: &hbb_common::anyhow::Error) {
    let noted = SWITCH_REASON.with(|r| r.replace(""));
    if !SEND_ENABLED.load(Ordering::Relaxed) {
        return;
    }
    let reason = if noted.is_empty() {
        // Not a SWITCH: the error text, as one token.
        err.to_string()
            .chars()
            .take(MAX_REASON_LEN)
            .map(|c| if c.is_whitespace() || c == '=' { '_' } else { c })
            .collect()
    } else {
        noted.to_owned()
    };
    let mut gaps = GAPS.lock().unwrap();
    let gap = gaps.entry((source, display)).or_insert_with(|| Gap {
        since: Instant::now(),
        reason: String::new(),
        restarts: 0,
    });
    if gap.reason.is_empty() {
        gap.reason = reason;
    }
    gap.restarts += 1;
}

fn take_gap(source: VideoSource, display: usize) -> Option<Gap> {
    GAPS.lock()
        .unwrap()
        .remove(&(source, display))
        .filter(|g| g.since.elapsed() <= MAX_GAP)
}

fn log_switch(source: VideoSource, display: usize, gap: &Gap, ms: u128) {
    let now = Instant::now();
    let mut logs = SWITCH_LOGS.lock().unwrap();
    let entry = logs.entry((source, display)).or_insert((None, 0));
    if let Some(last) = entry.0 {
        if now.saturating_duration_since(last) < SWITCH_LOG_INTERVAL {
            entry.1 += 1;
            return;
        }
    }
    log::info!(
        "LATENCY switch source={} display={} reason={} restarts={} gap_ms={} not_logged={}",
        source.service_name_prefix(),
        display,
        if gap.reason.is_empty() {
            "refresh"
        } else {
            &gap.reason
        },
        gap.restarts,
        ms,
        entry.1,
    );
    *entry = (Some(now), 0);
}

pub(super) fn encoded_frames(msg: &Message) -> Option<&[base::message_proto::EncodedVideoFrame]> {
    use video_frame::Union::*;
    match &msg.union {
        Some(message::Union::VideoFrame(vf)) => match vf.union.as_ref()? {
            Vp8s(f) | Vp9s(f) | Av1s(f) | H264s(f) | H265s(f) => Some(&f.frames),
            _ => None,
        },
        _ => None,
    }
}

pub(super) struct LatencyStats {
    display: usize,
    source: VideoSource,
    enabled: bool,
    window_start: Instant,
    sent: usize,
    skipped: usize,
    idle: usize,
    grab: Samples,
    encode: Samples,
    wait: Samples,
    sleep: Samples,
    // Deadline pacing: times the loop was more than one period late and started a new schedule.
    reanchor: usize,
    // DXGI frame age at acquire; no sample from other capturers.
    age: Samples,
    // Encoder output of the window: bytes of all encoded frames, the largest frame, key frames
    // and the largest key frame.
    bytes: u64,
    max_frame: usize,
    keys: usize,
    key_max: usize,
    // The bitrate the encoder was last set to, kbps.
    set_kbps: u32,
    // `set_quality` calls in the window, and how many of them were followed by a key frame.
    qchg: usize,
    qchg_key: usize,
    qchg_pending: bool,
    gap: Samples,
    // The restart this capture loop was started for, until its first frame is sent.
    gap_pending: Option<Gap>,
    // enable-refresh-keyframe: refreshes served by a forced key frame, how many of those key
    // frames were encoded from the kept last image (static screen), and refreshes merged into a
    // pending key frame or deferred to the minimum key interval.
    rkey: usize,
    rkept: usize,
    rmerge: usize,
    // Static refine: re-encodes of the kept last image on a static screen.
    refine: usize,
    // Virtual framerate (nvenc-nominal-fps): the frame rate the encoder's bitrate is scaled for
    // (0: off), kept always like `set_kbps`, and how often it changed in the window.
    vfps: u32,
    vfchg: usize,
    // GPU scheduling priority of this capture loop (enable-host-gpu-priority /
    // enable-host-dwm-mmcss, Windows): what was applied ("off", "gpu", "dwm", "gpu+dwm", with
    // "-failed" parts), set once at capture start.
    gpuprio: &'static str,
    // M22 reference frame invalidation: lane requests served by invalidating, requests that fell
    // back to a key frame, recovery frames encoded from the kept image, the largest recovery frame.
    rfi: usize,
    rfi_idr: usize,
    rfi_kept: usize,
    rfi_max: usize,
    // Host stream resolution: the host cap, the encoder's size, whether it is below the display's
    // ("vp": scaled in the VideoProcessor blit) and in-place re-duplications in the window.
    stream_cap: String,
    stream_out: (i32, i32),
    stream_scale: &'static str,
    redup: usize,
    // b23: NV SDK driver submit to bitstream lock per frame, and the kbps the stream's curve set
    // (encoders that take kbps; None: the ratio path).
    nvenc: Samples,
    kbps_cfg: Option<u32>,
    // b23: the encoder's QP per frame since `take_qp_p50` (the ladder), whatever is logged.
    qp: Vec<u32>,
    // The capture loop's pts origin (`start` in video_service::run), once set, and the per-frame
    // log while `udp-video-frame-log=Y` and logging is on (checked again every window).
    frame_origin: Option<Instant>,
    frames: Option<FrameLog>,
}

/// Per-frame records of one capture loop, batched into `LATENCY frames` lines.
struct FrameLog {
    // `loop=`: the pts origin as Unix ms, so a reader tells this loop's pts from the next one's.
    origin_unix_ms: i64,
    buf: String,
    n: usize,
    since: Instant,
}

impl FrameLog {
    fn new(origin: Instant) -> Self {
        let back = origin.elapsed();
        let unix = std::time::SystemTime::now()
            .checked_sub(back)
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_millis() as i64);
        Self {
            origin_unix_ms: unix,
            buf: String::new(),
            n: 0,
            since: Instant::now(),
        }
    }

    fn push(&mut self, record: &str) {
        if self.n > 0 {
            self.buf.push(',');
        }
        self.buf.push_str(record);
        self.n += 1;
    }

    fn due(&self) -> bool {
        self.n >= FRAME_LOG_MAX || (self.n > 0 && self.since.elapsed() >= FRAME_LOG_INTERVAL)
    }

    /// The line of the waiting records (None without any); starts the next batch.
    fn take_line(&mut self, display: usize, run_tag: &str) -> Option<String> {
        self.since = Instant::now();
        if self.n == 0 {
            return None;
        }
        let line = frames_line(display, self.origin_unix_ms, self.n, &self.buf, run_tag);
        self.buf.clear();
        self.n = 0;
        Some(line)
    }
}

/// One `f=` record: `pts:cap_us:age_us:enc_us:bytes:key:sent`. `cap_us`: the capturer returned
/// the frame this long after the pts origin; `age_us`: the DXGI present age (QPC at acquire
/// minus `LastPresentTime`, `-` without one), so `cap_us - age_us` is the frame's present on the
/// host clock, late by the copy between acquire and `cap_us` (the capturer's own time);
/// `enc_us`: from there until it was queued to the connections; `bytes` / `key`: the encoder
/// output (`-` / `-` when the encode failed); `sent`: 1 if a connection got it.
fn frame_record(
    pts: i64,
    cap_us: u64,
    age_us: Option<u64>,
    enc_us: u64,
    encoded: Option<(usize, bool)>,
    sent: bool,
) -> String {
    let age = age_us.map_or_else(|| "-".to_owned(), |a| a.to_string());
    let (bytes, key) = match encoded {
        Some((b, k)) => (b.to_string(), if k { "1" } else { "0" }),
        None => ("-".to_owned(), "-"),
    };
    format!(
        "{pts}:{cap_us}:{age}:{enc_us}:{bytes}:{key}:{}",
        if sent { 1 } else { 0 }
    )
}

fn frames_line(display: usize, loop_ms: i64, n: usize, records: &str, run_tag: &str) -> String {
    format!("LATENCY frames display={display} loop={loop_ms} n={n} f={records}{run_tag}")
}

impl Drop for LatencyStats {
    fn drop(&mut self) {
        self.flush_frames();
    }
}

impl LatencyStats {
    pub(super) fn new(source: VideoSource, display: usize, kbps: u32) -> Self {
        let enabled = is_enabled();
        SEND_ENABLED.store(enabled, Ordering::Relaxed);
        SENDS.lock().unwrap().remove(&display);
        Self {
            display,
            source,
            enabled,
            window_start: Instant::now(),
            sent: 0,
            skipped: 0,
            idle: 0,
            grab: Default::default(),
            encode: Default::default(),
            wait: Default::default(),
            sleep: Default::default(),
            reanchor: 0,
            age: Default::default(),
            bytes: 0,
            max_frame: 0,
            keys: 0,
            key_max: 0,
            set_kbps: kbps,
            qchg: 0,
            qchg_key: 0,
            qchg_pending: false,
            gap: Default::default(),
            gap_pending: take_gap(source, display),
            rkey: 0,
            rkept: 0,
            rmerge: 0,
            refine: 0,
            vfps: 0,
            vfchg: 0,
            gpuprio: "off",
            rfi: 0,
            rfi_idr: 0,
            rfi_kept: 0,
            rfi_max: 0,
            stream_cap: "-".to_owned(),
            stream_out: (0, 0),
            stream_scale: "off",
            redup: 0,
            nvenc: Default::default(),
            kbps_cfg: None,
            qp: Vec::new(),
            frame_origin: None,
            frames: None,
        }
    }

    /// The capture loop's pts origin: per-frame records count from it (`udp-video-frame-log`).
    pub(super) fn set_frame_origin(&mut self, origin: Instant) {
        self.frame_origin = Some(origin);
        self.update_frame_log();
    }

    // Starts or ends the per-frame log as `udp-video-frame-log` and the latency log say.
    fn update_frame_log(&mut self) {
        self.apply_frame_log(crate::udp_video::opt::frame_log());
    }

    fn apply_frame_log(&mut self, option: bool) {
        let want = self.enabled && option;
        match (want, self.frame_origin, self.frames.is_some()) {
            (true, Some(origin), false) => self.frames = Some(FrameLog::new(origin)),
            (false, _, true) => {
                self.flush_frames();
                self.frames = None;
            }
            _ => {}
        }
    }

    fn flush_frames(&mut self) {
        let display = self.display;
        if let Some(line) = self
            .frames
            .as_mut()
            .and_then(|f| f.take_line(display, &crate::udp_video::opt::run_tag_field()))
        {
            log::info!("{line}");
        }
    }

    /// One captured frame for the per-frame log (`udp-video-frame-log=Y`): `pts` as given to the
    /// encoder, `grab_done` when the capturer returned it, `age` its DXGI present age, `encode`
    /// from `grab_done` until it was queued, the encoder output (None: the encode failed) and
    /// whether a connection got it. Nothing without the log.
    pub(super) fn on_frame_record(
        &mut self,
        pts: i64,
        grab_done: Instant,
        age: Option<Duration>,
        encode: Duration,
        encoded: Option<(usize, bool)>,
        sent: bool,
    ) {
        let (Some(origin), Some(f)) = (self.frame_origin, self.frames.as_mut()) else {
            return;
        };
        let cap_us = grab_done.saturating_duration_since(origin).as_micros() as u64;
        f.push(&frame_record(
            pts,
            cap_us,
            age.map(|a| a.as_micros() as u64),
            encode.as_micros() as u64,
            encoded,
            sent,
        ));
        if f.due() {
            self.flush_frames();
        }
    }

    /// `cap=`, `out=` and `scale=` of the line: the stream size this capture loop opened at.
    pub(super) fn set_stream(&mut self, cap: String, out: (i32, i32), scaled: bool) {
        self.stream_cap = cap;
        self.stream_out = out;
        self.stream_scale = if scaled { "vp" } else { "off" };
    }

    /// A display mode change kept the encoder (`redup=`); `scaled`: it now scales.
    #[cfg_attr(not(all(windows, feature = "vram")), allow(dead_code))]
    pub(super) fn on_redup(&mut self, scaled: bool) {
        self.redup += 1;
        self.stream_scale = if scaled { "vp" } else { "off" };
    }

    /// `gpuprio=` of the line: the capture loop's GPU priority guard (Windows, roadmap M17).
    #[cfg(windows)]
    pub(super) fn set_gpu_priority(&mut self, label: &'static str) {
        self.gpuprio = label;
    }

    /// `grab`: capturer call until it returned the frame.
    /// `encode`: from there until the encoded frame was queued to the connections.
    /// `age`: how old the frame was when the capturer got it (DXGI only).
    pub(super) fn on_frame(
        &mut self,
        grab: Duration,
        encode: Duration,
        sent: bool,
        age: Option<Duration>,
    ) {
        if !self.enabled {
            return;
        }
        self.grab.push(grab);
        self.encode.push(encode);
        if let Some(age) = age {
            self.age.push(age);
        }
        if sent {
            self.sent += 1;
        } else {
            self.skipped += 1;
        }
    }

    /// One encoded message, before it goes to the connections; repeat encodes included.
    pub(super) fn on_encoded(&mut self, msg: &Message) {
        if !self.enabled {
            return;
        }
        let Some(frames) = encoded_frames(msg) else {
            return;
        };
        let mut key = false;
        for f in frames {
            let n = f.data.len();
            self.bytes += n as u64;
            self.max_frame = self.max_frame.max(n);
            if f.key {
                key = true;
                self.keys += 1;
                self.key_max = self.key_max.max(n);
            }
        }
        if self.qchg_pending && !frames.is_empty() {
            self.qchg_pending = false;
            if key {
                self.qchg_key += 1;
            }
        }
    }

    /// A frame reached at least one connection: ends the restart gap this loop started with.
    #[inline]
    pub(super) fn on_sent(&mut self) {
        if let Some(gap) = self.gap_pending.take() {
            let d = gap.since.elapsed();
            self.gap.push(d);
            log_switch(self.source, self.display, &gap, d.as_millis());
        }
    }

    /// A forced key frame for a refresh reached at least one connection (`kept`: encoded from the
    /// kept last image). Ends the refresh's gap, logged like a restart with reason
    /// `refresh_keyframe` and `restarts=0`.
    pub(super) fn on_refresh_key_sent(&mut self, kept: bool) {
        if !self.enabled {
            return;
        }
        self.rkey += 1;
        if kept {
            self.rkept += 1;
        }
        if let Some(mut gap) = take_gap(self.source, self.display) {
            if gap.reason.is_empty() {
                gap.reason = "refresh_keyframe".to_owned();
            }
            let d = gap.since.elapsed();
            self.gap.push(d);
            log_switch(self.source, self.display, &gap, d.as_millis());
        }
    }

    /// A refresh merged into a pending key frame or deferred to the minimum key interval.
    pub(super) fn on_refresh_merged(&mut self) {
        if self.enabled {
            self.rmerge += 1;
        }
    }

    /// A lane's RFI request (M22): `done` the frames were invalidated, else a key frame repairs it.
    pub(super) fn on_rfi(&mut self, done: bool) {
        if self.enabled {
            if done {
                self.rfi += 1;
            } else {
                self.rfi_idr += 1;
            }
        }
    }

    /// The recovery frame after an invalidation was encoded from the kept image (static screen).
    pub(super) fn on_rfi_kept(&mut self) {
        if self.enabled {
            self.rfi_kept += 1;
        }
    }

    /// A recovery frame of `bytes` went to the connections.
    pub(super) fn on_recovery(&mut self, bytes: usize) {
        if self.enabled {
            self.rfi_max = self.rfi_max.max(bytes);
        }
    }

    /// One static-refine re-encode of the kept last image.
    pub(super) fn on_refine(&mut self) {
        if self.enabled {
            self.refine += 1;
        }
    }

    /// Virtual framerate: the encoder's bitrate is now scaled for `fps` (0: turned off).
    pub(super) fn on_virtual_fps(&mut self, fps: u32) {
        self.vfps = fps;
        if self.enabled {
            self.vfchg += 1;
        }
    }

    /// The encoder's bitrate was changed by `set_quality` (QoS ratio change).
    pub(super) fn on_quality(&mut self, kbps: u32) {
        self.set_kbps = kbps;
        if self.enabled {
            self.qchg += 1;
            self.qchg_pending = true;
        }
    }

    /// b23: the NV SDK driver took `us` from submit to bitstream lock for a frame.
    pub(super) fn on_hw_encode(&mut self, us: u32) {
        if self.enabled {
            self.nvenc.push(Duration::from_micros(us as u64));
        }
    }

    /// b23: the average QP of an encoded frame (NV SDK driver, FFmpeg nvenc).
    pub(super) fn on_qp(&mut self, qp: u32) {
        if self.qp.len() < 512 {
            self.qp.push(qp);
        }
    }

    /// b23: the QP median of the frames since the last call, None without any.
    pub(super) fn take_qp_p50(&mut self) -> Option<u32> {
        if self.qp.is_empty() {
            return None;
        }
        self.qp.sort_unstable();
        let p50 = self.qp[self.qp.len() / 2];
        self.qp.clear();
        Some(p50)
    }

    /// b23: the stream's curve set this encoder to `kbps` (`kbps_cfg=`).
    pub(super) fn on_kbps_cfg(&mut self, kbps: u32) {
        self.kbps_cfg = Some(kbps);
    }

    /// b23: the kbps last asked of the encoder (`on_kbps_cfg`), whether it took it or not.
    pub(super) fn kbps_cfg(&self) -> Option<u32> {
        self.kbps_cfg
    }

    /// The capturer had no new image within one frame period.
    pub(super) fn on_idle(&mut self) {
        if self.enabled {
            self.idle += 1;
        }
    }

    /// Time until every connection took the frame off its queue to start sending it.
    pub(super) fn on_wait(&mut self, sent: bool, wait: Duration) {
        if self.enabled && sent {
            self.wait.push(wait);
        }
    }

    pub(super) fn on_sleep(&mut self, sleep: Duration) {
        if self.enabled {
            self.sleep.push(sleep);
        }
    }

    /// Deadline pacing started a new schedule because the loop was more than one period late.
    pub(super) fn on_reanchor(&mut self) {
        if self.enabled {
            self.reanchor += 1;
        }
    }

    /// `deadline`: the loop runs on absolute deadlines (`enable-capture-deadline-pacing`).
    pub(super) fn tick(&mut self, spf: Duration, deadline: bool) {
        let elapsed = self.window_start.elapsed();
        if elapsed < REPORT_INTERVAL {
            return;
        }
        // Drained every window, whatever is logged, so the store stays bounded.
        let sends = SENDS.lock().unwrap().remove(&self.display).unwrap_or_default();
        if self.enabled && self.sent + self.skipped + self.idle > 0 {
            let secs = elapsed.as_secs_f64();
            log::info!(
                "LATENCY server display={} fps={:.1} spf={}ms grab={} encode={} wait={} send={} sleep={} sent={} skipped={} idle={} send_slow={} age={} kbps={:.0} set_kbps={} maxf={} key={} keymax={} qchg={} qchg_key={} gap={} pacing={} reanchor={} rkey={} rkept={} rmerge={} refine={} vfps={} vfchg={} gpuprio={} rfi={} rfi_idr={} rfi_kept={} rfi_max={} qos_sig={} cap={} out={}x{} scale={} redup={} nvenc_ms={} kbps_cfg={} {}",
                self.display,
                self.sent as f64 / secs,
                spf.as_millis(),
                format_summary(self.grab.summary()),
                format_summary(self.encode.summary()),
                format_summary(self.wait.summary()),
                format_summary(sends.samples.summary()),
                format_summary(self.sleep.summary()),
                self.sent,
                self.skipped,
                self.idle,
                sends.slow,
                format_summary(self.age.summary()),
                self.bytes as f64 * 8.0 / 1000.0 / secs,
                self.set_kbps,
                self.max_frame,
                self.keys,
                self.key_max,
                self.qchg,
                self.qchg_key,
                format_summary(self.gap.summary()),
                if deadline { "deadline" } else { "relative" },
                self.reanchor,
                self.rkey,
                self.rkept,
                self.rmerge,
                self.refine,
                self.vfps,
                self.vfchg,
                self.gpuprio,
                self.rfi,
                self.rfi_idr,
                self.rfi_kept,
                self.rfi_max,
                // A live UDP lane feeds QoS its own delay signal (docs/UDP-VIDEO.md).
                if crate::udp_video::host::live_lanes() > 0 { "udp" } else { "tcp" },
                self.stream_cap,
                self.stream_out.0,
                self.stream_out.1,
                self.stream_scale,
                self.redup,
                format_summary(self.nvenc.summary()),
                self.kbps_cfg.map_or_else(|| "-".to_owned(), |k| k.to_string()),
                // b30 (B30-SPEC 1.1): the A/B profile in effect, last.
                crate::udp_video::host::process_log_fields(),
            );
        }
        self.window_start = Instant::now();
        self.sent = 0;
        self.skipped = 0;
        self.idle = 0;
        self.grab.clear();
        self.encode.clear();
        self.wait.clear();
        self.sleep.clear();
        self.reanchor = 0;
        self.age.clear();
        self.bytes = 0;
        self.max_frame = 0;
        self.keys = 0;
        self.key_max = 0;
        self.qchg = 0;
        self.qchg_key = 0;
        self.gap.clear();
        self.rkey = 0;
        self.rkept = 0;
        self.rmerge = 0;
        self.refine = 0;
        self.vfchg = 0;
        self.rfi = 0;
        self.rfi_idr = 0;
        self.rfi_kept = 0;
        self.rfi_max = 0;
        self.redup = 0;
        self.nvenc.clear();
        self.enabled = is_enabled();
        SEND_ENABLED.store(self.enabled, Ordering::Relaxed);
        self.update_frame_log();
    }
}

/// Video frame writes of a split connection's writer task (`session_io`), for its `ConnStats`.
#[derive(Default)]
pub(super) struct SplitSends {
    enabled: AtomicBool,
    window: Mutex<SendWindow>,
}

#[derive(Default)]
struct SendWindow {
    send: Samples,
    max: Duration,
    slow: usize,
    frames: usize,
}

impl SplitSends {
    /// One video frame write by the writer task. With logging off: one atomic load.
    pub(super) fn push(&self, send: Duration) {
        if !self.enabled.load(Ordering::Relaxed) {
            return;
        }
        if let Ok(mut w) = self.window.lock() {
            w.send.push(send);
            w.max = w.max.max(send);
            w.frames += 1;
            if send > SLOW_SEND {
                w.slow += 1;
            }
        }
    }
}

/// One connection's select loop (`Connection::start`): how long each branch body kept the loop
/// from polling the others, the arrival gaps of the viewer's MouseEvents at the reader, and this
/// connection's own video frame writes. One `LATENCY conn` line per 5 s; with a TCP meter on the
/// session socket (Windows, enable-tcp-meter) also one `LATENCY tcp` line.
pub(super) struct ConnStats {
    id: i32,
    via: &'static str,
    // Split session stream (enable-split-session-io): video writes and writer queue counters
    // come from the writer task.
    split_sends: Option<Arc<SplitSends>>,
    writer: Option<Arc<crate::session_io::Shared>>,
    #[cfg(windows)]
    tcp: Option<Arc<crate::platform::windows_qos::HostSocket>>,
    enabled: bool,
    window_start: Instant,
    // The branch running now and when it started; only set while measuring.
    branch: Option<(&'static str, Instant)>,
    busy: Samples,
    busy_max: Duration,
    busy_max_branch: &'static str,
    busy_slow: usize,
    last_input: Option<Instant>,
    in_gap: Samples,
    in_gap_max: Duration,
    in_slow: usize,
    inputs: usize,
    send: Samples,
    send_max: Duration,
    send_slow: usize,
    frames: usize,
    /// b25: the TestDelay round trips (the viewer's delay indicator), this window.
    tdelay: Samples,
    tdelay_max: Duration,
}

impl ConnStats {
    pub(super) fn new(id: i32, via: &'static str) -> Self {
        Self {
            id,
            via,
            split_sends: None,
            writer: None,
            #[cfg(windows)]
            tcp: None,
            enabled: is_enabled(),
            window_start: Instant::now(),
            branch: None,
            busy: Default::default(),
            busy_max: Duration::ZERO,
            busy_max_branch: "",
            busy_slow: 0,
            last_input: None,
            in_gap: Default::default(),
            in_gap_max: Duration::ZERO,
            in_slow: 0,
            inputs: 0,
            send: Default::default(),
            send_max: Duration::ZERO,
            send_slow: 0,
            frames: 0,
            tdelay: Default::default(),
            tdelay_max: Duration::ZERO,
        }
    }

    /// b25: a TestDelay round trip of `ms` (what the viewer shows as the delay).
    #[inline]
    pub(super) fn on_test_delay(&mut self, ms: u32) {
        if !self.enabled {
            return;
        }
        let d = Duration::from_millis(ms as u64);
        self.tdelay.push(d);
        self.tdelay_max = self.tdelay_max.max(d);
    }

    /// The session stream was split: video writes are now counted by the writer task.
    pub(super) fn set_split(
        &mut self,
        sends: Arc<SplitSends>,
        writer: Arc<crate::session_io::Shared>,
    ) {
        sends.enabled.store(self.enabled, Ordering::Relaxed);
        self.split_sends = Some(sends);
        self.writer = Some(writer);
    }

    /// The TCP meter of this connection's session socket.
    #[cfg(windows)]
    pub(super) fn set_tcp(&mut self, socket: Arc<crate::platform::windows_qos::HostSocket>) {
        socket.set_active(self.enabled);
        self.tcp = Some(socket);
    }

    /// A branch of the select loop starts its body. With logging off: one `bool` check.
    #[inline]
    pub(super) fn begin(&mut self, branch: &'static str) {
        if self.enabled {
            self.branch = Some((branch, Instant::now()));
        }
    }

    /// The previous branch body ended (called at the top of the loop, so `continue` is covered).
    #[inline]
    pub(super) fn end(&mut self) {
        if let Some((branch, start)) = self.branch.take() {
            let d = start.elapsed();
            self.busy.push(d);
            if d > self.busy_max {
                self.busy_max = d;
                self.busy_max_branch = branch;
            }
            if d > SLOW_BUSY {
                self.busy_slow += 1;
            }
        }
    }

    /// A message parsed by the reader.
    #[inline]
    pub(super) fn on_message(&mut self, msg: &Message) {
        if !self.enabled {
            return;
        }
        if let Some(message::Union::MouseEvent(_)) = &msg.union {
            let now = Instant::now();
            self.inputs += 1;
            if let Some(last) = self.last_input.replace(now) {
                let gap = now.saturating_duration_since(last);
                if gap <= MAX_INPUT_GAP {
                    self.in_gap.push(gap);
                    self.in_gap_max = self.in_gap_max.max(gap);
                    if gap > SLOW_INPUT_GAP {
                        self.in_slow += 1;
                    }
                }
            }
        }
    }

    /// One video frame write of this connection (`stream.send`).
    #[inline]
    pub(super) fn on_video_send(&mut self, send: Duration) {
        if !self.enabled {
            return;
        }
        self.frames += 1;
        self.send.push(send);
        self.send_max = self.send_max.max(send);
        if send > SLOW_SEND {
            self.send_slow += 1;
        }
    }

    /// From the loop's 1 s timer: logs and resets every `REPORT_INTERVAL`.
    pub(super) fn tick(&mut self, log_it: bool) {
        let elapsed = self.window_start.elapsed();
        if elapsed < REPORT_INTERVAL {
            return;
        }
        if let Some(sends) = self.split_sends.as_ref() {
            let w = sends
                .window
                .lock()
                .map(|mut w| std::mem::take(&mut *w))
                .unwrap_or_default();
            self.send.append(&w.send);
            self.send_max = self.send_max.max(w.max);
            self.send_slow += w.slow;
            self.frames += w.frames;
        }
        let writer = self.writer.as_ref().map(|w| w.take_window());
        #[cfg(windows)]
        if let Some(w) = self.tcp.as_ref().and_then(|t| t.take_window()) {
            if self.enabled && log_it && (w.samples > 0 || w.app_bytes > 0) {
                log_tcp(self.id, self.via, &w);
            }
        }
        if self.enabled && log_it && (self.frames > 0 || self.inputs > 0) {
            log::info!(
                "LATENCY conn id={} via={} busy={} busy_max_in={} busy_slow={} in_gap={} in_slow={} in_n={} send={} send_slow={} frames={} io={} ctrlq={} qmax_kb={} adrop={} bulk_n={} tdelay={}",
                self.id,
                self.via,
                format_summary(with_max(self.busy.summary(), self.busy_max)),
                if self.busy_max_branch.is_empty() {
                    "-"
                } else {
                    self.busy_max_branch
                },
                self.busy_slow,
                format_summary(with_max(self.in_gap.summary(), self.in_gap_max)),
                self.in_slow,
                self.inputs,
                format_summary(with_max(self.send.summary(), self.send_max)),
                self.send_slow,
                self.frames,
                if writer.is_some() { "split" } else { "whole" },
                format_summary(
                    writer
                        .as_ref()
                        .and_then(|w| with_max(w.ctrlq.summary(), w.ctrlq_max))
                ),
                writer.as_ref().map(|w| w.queued_max / 1024).unwrap_or(0),
                writer.as_ref().map(|w| w.audio_dropped).unwrap_or(0),
                writer.as_ref().map(|w| w.bulk_writes).unwrap_or(0),
                format_summary(with_max(self.tdelay.summary(), self.tdelay_max)),
            );
        }
        self.window_start = Instant::now();
        self.busy.clear();
        self.busy_max = Duration::ZERO;
        self.busy_max_branch = "";
        self.busy_slow = 0;
        self.in_gap.clear();
        self.in_gap_max = Duration::ZERO;
        self.in_slow = 0;
        self.inputs = 0;
        self.send.clear();
        self.send_max = Duration::ZERO;
        self.send_slow = 0;
        self.frames = 0;
        self.tdelay.clear();
        self.tdelay_max = Duration::ZERO;
        self.enabled = is_enabled();
        if let Some(sends) = self.split_sends.as_ref() {
            sends.enabled.store(self.enabled, Ordering::Relaxed);
        }
        #[cfg(windows)]
        if let Some(t) = self.tcp.as_ref() {
            t.set_active(self.enabled);
        }
        if !self.enabled {
            self.branch = None;
            self.last_input = None;
        }
    }
}

#[cfg(windows)]
fn kb(bytes: i64) -> String {
    format!("{:.0}", bytes as f64 / 1024.0)
}

/// `LATENCY tcp`: one metered session socket over one report window.
#[cfg(windows)]
fn log_tcp(id: i32, via: &str, w: &crate::platform::windows_qos::TcpWindow) {
    let mut rtt = Samples::default();
    for us in &w.rtt_us {
        rtt.push(Duration::from_micros(*us as u64));
    }
    let lim = |i: usize| {
        w.snd_lim_ms
            .map(|l| l[i].to_string())
            .unwrap_or_else(|| "n/a".to_owned())
    };
    log::info!(
        "LATENCY tcp conn={} via={} ver={} n={} pend={} app_kb={} out_kb={} rtt={} minrtt={:.1} unsent_max_kb={} unsent_last_kb={} inflight_max_kb={} cwnd_kb={} sndwnd_kb={} retrans_kb={} fastre={} rto={} dupack={} lim_rwin_ms={} lim_cwnd_ms={} lim_snd_ms={}",
        id,
        via,
        w.version,
        w.samples,
        w.pending,
        kb(w.app_bytes as i64),
        kb(w.out_bytes as i64),
        format_summary(rtt.summary()),
        w.min_rtt_us as f64 / 1000.0,
        kb(w.unsent_max),
        kb(w.unsent_last),
        kb(w.in_flight_max as i64),
        kb(w.cwnd_last as i64),
        kb(w.snd_wnd_last as i64),
        kb(w.retrans_bytes as i64),
        w.fast_retrans,
        w.timeouts,
        w.dup_acks,
        lim(0),
        lim(1),
        lim(2),
    );
}

// The samples keep the first `MAX_SAMPLES` of a window; the max is tracked over all of them.
fn with_max(s: Option<Summary>, max: Duration) -> Option<Summary> {
    s.map(|mut s| {
        s.max = s.max.max(max.as_micros().min(u32::MAX as u128) as u32);
        s
    })
}

fn is_enabled() -> bool {
    Config::get_option(keys::OPTION_ENABLE_LATENCY_LOG) == "Y"
}

#[cfg(test)]
mod tests {
    use super::*;
    use base::message_proto::{EncodedVideoFrame, EncodedVideoFrames, VideoFrame};

    fn h265(frames: &[(usize, bool)]) -> Message {
        let mut vf = VideoFrame::new();
        vf.set_h265s(EncodedVideoFrames {
            frames: frames
                .iter()
                .map(|&(n, key)| EncodedVideoFrame {
                    data: vec![0u8; n].into(),
                    key,
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        });
        let mut msg = Message::new();
        msg.set_video_frame(vf);
        msg
    }

    #[test]
    fn latency_encoder_output_counters() {
        let mut s = LatencyStats::new(VideoSource::Camera, 97, 3000);
        s.enabled = true;
        s.on_encoded(&h265(&[(100, false)]));
        s.on_quality(2000);
        s.on_encoded(&h265(&[(5000, true), (200, false)]));
        s.on_quality(1000);
        s.on_encoded(&h265(&[(300, false)]));
        assert_eq!(s.bytes, 5600);
        assert_eq!(s.max_frame, 5000);
        assert_eq!(s.keys, 1);
        assert_eq!(s.key_max, 5000);
        assert_eq!(s.set_kbps, 1000);
        assert_eq!((s.qchg, s.qchg_key), (2, 1));
    }

    #[test]
    fn latency_restart_gap_keeps_first_start_and_reason() {
        SEND_ENABLED.store(true, Ordering::Relaxed);
        let key = (VideoSource::Camera, 98);
        on_refresh_request(key.0, key.1);
        let since = GAPS.lock().unwrap()[&key].since;
        note_switch("refresh");
        on_restart(key.0, key.1, &hbb_common::anyhow::anyhow!("SWITCH"));
        on_restart(key.0, key.1, &hbb_common::anyhow::anyhow!("Desktop changed"));
        let gap = take_gap(key.0, key.1).unwrap();
        assert_eq!(gap.since, since);
        assert_eq!(gap.reason, "refresh");
        assert_eq!(gap.restarts, 2);
        assert!(take_gap(key.0, key.1).is_none());
        // Without a noted reason the error text is the reason, as one token.
        on_restart(key.0, key.1, &hbb_common::anyhow::anyhow!("Desktop changed"));
        assert_eq!(take_gap(key.0, key.1).unwrap().reason, "Desktop_changed");
        SEND_ENABLED.store(false, Ordering::Relaxed);
    }

    #[test]
    fn latency_refresh_key_ends_gap() {
        SEND_ENABLED.store(true, Ordering::Relaxed);
        let key = (VideoSource::Camera, 96);
        let mut s = LatencyStats::new(key.0, key.1, 3000);
        s.enabled = true;
        on_refresh_request(key.0, key.1);
        s.on_refresh_merged();
        s.on_refresh_key_sent(true);
        assert!(take_gap(key.0, key.1).is_none());
        assert_eq!((s.rkey, s.rkept, s.rmerge), (1, 1, 1));
        assert_eq!(s.gap.summary().map(|_| ()), Some(()));
        // No refresh pending: counted, no gap sample.
        s.gap.clear();
        s.on_refresh_key_sent(false);
        assert_eq!((s.rkey, s.rkept), (2, 1));
        assert!(s.gap.summary().is_none());
        SEND_ENABLED.store(false, Ordering::Relaxed);
    }

    #[test]
    fn latency_frame_records_and_lines() {
        assert_eq!(
            frame_record(1234, 1_234_567, Some(890), 4321, Some((15000, true)), true),
            "1234:1234567:890:4321:15000:1:1"
        );
        assert_eq!(
            frame_record(0, 5, None, 7, None, false),
            "0:5:-:7:-:-:0"
        );
        assert_eq!(
            frames_line(1, 1765000000000, 2, "a,b", " run=t1"),
            "LATENCY frames display=1 loop=1765000000000 n=2 f=a,b run=t1"
        );
        // Batching: one line per FRAME_LOG_MAX records, the rest at the next take.
        let origin = Instant::now();
        let mut f = FrameLog::new(origin);
        assert!(f.origin_unix_ms > 1_700_000_000_000);
        assert!(!f.due());
        assert_eq!(f.take_line(0, ""), None);
        for i in 0..FRAME_LOG_MAX {
            assert!(!f.due(), "due before {i} records");
            f.push(&format!("{i}"));
        }
        assert!(f.due());
        let line = f.take_line(0, "").unwrap();
        assert!(line.starts_with(&format!("LATENCY frames display=0 loop={} n={FRAME_LOG_MAX} f=0,1,2,", f.origin_unix_ms)));
        assert!(line.ends_with(&format!(",{}", FRAME_LOG_MAX - 1)));
        assert_eq!((f.n, f.buf.as_str()), (0, ""));
        f.push("x");
        assert!(!f.due());
        f.since = Instant::now() - FRAME_LOG_INTERVAL;
        assert!(f.due());
        assert_eq!(f.take_line(2, " run=r").as_deref(), Some(format!("LATENCY frames display=2 loop={} n=1 f=x run=r", f.origin_unix_ms).as_str()));
    }

    #[test]
    fn latency_frame_log_follows_options() {
        // The option is passed in (other tests clear the process-wide overrides in parallel).
        let mut s = LatencyStats::new(VideoSource::Camera, 95, 3000);
        let origin = Instant::now() - Duration::from_millis(50);
        // No origin yet: no log even with logging and the option on.
        s.enabled = true;
        s.apply_frame_log(true);
        assert!(s.frames.is_none());
        // Logging off: no records whatever the frame-log option says.
        s.enabled = false;
        s.frame_origin = Some(origin);
        s.apply_frame_log(true);
        assert!(s.frames.is_none());
        s.on_frame_record(1, Instant::now(), None, Duration::ZERO, None, true);
        // Logging on and the option set: records count from the origin.
        s.enabled = true;
        s.apply_frame_log(true);
        let grab = origin + Duration::from_micros(16_700);
        s.on_frame_record(16, grab, Some(Duration::from_micros(900)), Duration::from_micros(4_000), Some((12_000, false)), true);
        let f = s.frames.as_ref().unwrap();
        assert_eq!((f.n, f.buf.as_str()), (1, "16:16700:900:4000:12000:0:1"));
        // Option cleared: the log ends (its records are flushed), no more records.
        s.apply_frame_log(false);
        assert!(s.frames.is_none());
        s.on_frame_record(33, grab, None, Duration::ZERO, None, true);
        assert!(s.frames.is_none());
        // On again: a new log of the same loop (same origin).
        s.apply_frame_log(true);
        assert_eq!(s.frames.as_ref().map(|f| f.n), Some(0));
    }

    #[test]
    fn latency_conn_busy_tracks_slowest_branch() {
        let mut c = ConnStats::new(1, "TCP-punch");
        c.enabled = true;
        c.begin("read");
        c.end();
        c.begin("video");
        std::thread::sleep(Duration::from_millis(20));
        c.end();
        c.end(); // no branch running: no sample
        assert_eq!(c.busy.summary().map(|_| ()), Some(()));
        assert_eq!(c.busy_max_branch, "video");
        assert_eq!(c.busy_slow, 1);
        c.enabled = false;
        c.begin("rx");
        assert!(c.branch.is_none());
    }
}
