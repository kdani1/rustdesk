//! The frame source (harness/DESIGN.md 2.3): a capture loop and encoder model.
//!
//! - Capture in lock step like `video_service`'s loop: the next frame at max(the next tick of
//!   the stream's frame period, this frame fetched), the frame queued an encode time after its
//!   capture; while the connection holds a frame past `fast::stall_threshold` the fast
//!   estimators hear of the stall (`fast::on_send_stall`), and the wait ends after 3 s at most.
//! - The stream's frame period and bitrate come from the real `VIDEO_QOS` (the TestDelay loop,
//!   the fast ABR's `on_fast`), read at each frame as `check_qos` does; the encoder's
//!   configured kbps follows the ratio with a one-frame lag.
//! - Frame sizes: the configured kbps over `RC_FPS` (NVENC's rate control budget per frame),
//!   times a fill factor, a content factor and a lognormal spread; key frames a few times the
//!   mean. Fitted per lane kind to the host's `LATENCY server` lines (2026-12-02, windows of
//!   30 fps or more): LAN 1187 (462 windows) encode p50/p95 3.7/4.9 ms, per-5 s maxf/mean median
//!   1.93, keymax/mean 2.0; mobile 1188 (768 windows, NVENC vbv 2 frames, nearly flat) encode
//!   6.4/8.9 ms, maxf/mean 1.14, keymax/mean 3.2. The fill factors keep the mean: the logged
//!   encoder output (`srv_kbps` in harness\windows) of LAN 1187 is 4729 kbps at 4804 configured
//!   and 60 fps (fill 0.98), of mobile 1188 1972 kbps at 4804 and 48.5 fps (1972 / (4804 x 48.5
//!   / 60) = 0.51: the internet encoder profile). The content factors average 1.08 on both.
//! - Content script, seeded, a function of time only (both arms of a pair see the same content
//!   however many frames each captures): segments of 2-8 s, 70 % steady, 20 % high motion, 10 %
//!   low; a scene cut every 20-40 s. Per-frame noise (size, key multiplier, encode time) is a
//!   hash of (seed, 60 Hz slot of the capture time), so a skipped or extra frame in one arm does
//!   not shift the other frames' draws.
//! - Repairs: `force_key` (lane key frame requests, tail losses, fallbacks) makes the next frame
//!   a key frame; with RFI on (`enable-nvenc-rfi=Y` in `opts`) a pending `rfi` request makes it
//!   a recovery frame (2.5x) registered with `rfi::register`.

use super::{host_glue::HostVideo, metrics::{FrameRec, Metrics}, Rng};
use crate::{
    server::{video_qos::fast, video_service::VIDEO_QOS},
    udp_video::{pacing::Waiter, rfi},
};
use base::message_proto::{EncodedVideoFrame, EncodedVideoFrames, Message, VideoFrame};
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Condvar, Mutex,
    },
    time::{Duration, Instant},
};

/// The encoder's rate control frame rate: the per-frame budget is kbps / RC_FPS.
pub const RC_FPS: f64 = 60.0;
/// Configured kbps per unit of quality ratio: custom quality 100 (ratio 2.0) is the logged
/// 4804 kbps (`set_kbps` of 1187 and 1188).
pub const KBPS_PER_RATIO: f32 = 2402.0;
pub const FILL_LAN: f64 = 0.98;
pub const FILL_INTERNET: f64 = 0.51;
/// The video service's name for the one display.
pub const DISPLAY: &str = "lane-sim-display0";
const RECOVERY_FACTOR: f64 = 2.5;
const WAIT_MAX: Duration = Duration::from_secs(3);
/// The per-frame noise grid: one draw per 60 Hz slot of the capture time.
const SLOT_US: u64 = 16_667;
const SALT_CONTENT: u64 = 0x5eed_c0de_0000_0001;
const SALT_CUTS: u64 = 0x5eed_c0de_0000_0002;
const SALT_SIZE: u64 = 0x5eed_c0de_0000_0003;
const SALT_KEY: u64 = 0x5eed_c0de_0000_0004;
const SALT_ENCODE: u64 = 0x5eed_c0de_0000_0005;

/// The encoder's frame-size and encode-time shape of one lane kind (see the module doc).
#[derive(Clone, Copy, Debug)]
pub struct Shape {
    /// Lognormal sigma (mean 1) of the per-frame size spread.
    pub size_sigma: f64,
    /// Content factor of steady (70 %), high-motion (20 %) and low-motion (10 %) segments.
    pub motion: [f64; 3],
    pub scene_cut: f64,
    pub key_min: f64,
    pub key_max: f64,
    pub encode_median_us: f64,
    pub encode_sigma: f64,
}

/// LAN 1187: maxf/mean 1.93 per 5 s, keymax/mean 2.0, encode 3.7/4.9 ms.
pub const SHAPE_LAN: Shape = Shape {
    size_sigma: 0.23,
    motion: [1.05, 1.35, 0.75],
    scene_cut: 1.8,
    key_min: 1.6,
    key_max: 2.4,
    encode_median_us: 3700.0,
    encode_sigma: 0.17,
};

/// Mobile 1188 (internet encoder profile, vbv 2 frames): maxf/mean 1.14, keymax/mean 3.2,
/// encode 6.4/8.9 ms.
pub const SHAPE_INTERNET: Shape = Shape {
    size_sigma: 0.045,
    motion: [1.08, 1.11, 1.05],
    scene_cut: 1.12,
    key_min: 2.4,
    key_max: 3.8,
    encode_median_us: 6400.0,
    encode_sigma: 0.20,
};

/// Frame sizes and encode times (shared with S0).
pub struct SourceModel {
    seed: u64,
    shape: Shape,
    fill: f64,
    /// Content segments (start µs, factor), generated on demand from their own stream.
    segs: Vec<(u64, f64)>,
    seg_end_us: u64,
    seg_rng: Rng,
    /// Scene cut times, generated on demand; `cut_idx` is the next one not yet applied.
    cuts: Vec<u64>,
    cut_rng: Rng,
    cut_idx: usize,
}

impl SourceModel {
    /// `seed`: the scenario's (the content is the same for both arms of a pair).
    pub fn new(seed: u64, internet: bool) -> Self {
        Self::with_shape(
            seed,
            if internet { SHAPE_INTERNET } else { SHAPE_LAN },
            if internet { FILL_INTERNET } else { FILL_LAN },
        )
    }

    pub fn with_shape(seed: u64, shape: Shape, fill: f64) -> Self {
        let mut cut_rng = Rng::new(seed ^ SALT_CUTS);
        let first_cut = (cut_rng.uniform(20.0, 40.0) * 1e6) as u64;
        Self {
            seed,
            shape,
            fill,
            segs: Vec::new(),
            seg_end_us: 0,
            seg_rng: Rng::new(seed ^ SALT_CONTENT),
            cuts: vec![first_cut],
            cut_rng,
            cut_idx: 0,
        }
    }

    /// The content factor at `t_us` (the script is extended as far as needed).
    fn motion_at(&mut self, t_us: u64) -> f64 {
        while self.seg_end_us <= t_us {
            let u = self.seg_rng.next_f64();
            let m = self.shape.motion[if u < 0.7 {
                0
            } else if u < 0.9 {
                1
            } else {
                2
            }];
            self.segs.push((self.seg_end_us, m));
            self.seg_end_us += (self.seg_rng.uniform(2.0, 8.0) * 1e6) as u64;
        }
        let i = self.segs.partition_point(|s| s.0 <= t_us);
        self.segs[i.saturating_sub(1)].1
    }

    /// Whether a scene cut falls at or before `t_us` that no earlier frame took.
    fn cut_due(&mut self, t_us: u64) -> bool {
        while self.cuts.last().is_some_and(|&c| c <= t_us) {
            let last = *self.cuts.last().unwrap_or(&0);
            self.cuts.push(last + (self.cut_rng.uniform(20.0, 40.0) * 1e6) as u64);
        }
        let mut due = false;
        while self.cut_idx < self.cuts.len() && self.cuts[self.cut_idx] <= t_us {
            self.cut_idx += 1;
            due = true;
        }
        due
    }

    /// A stateless stream for the frame captured at `t_us` (its 60 Hz slot).
    fn slot_rng(&self, t_us: u64, salt: u64) -> Rng {
        Rng::new(self.seed ^ salt ^ (t_us / SLOT_US).wrapping_mul(0x9e37_79b9_7f4a_7c15))
    }

    /// Bytes of a frame captured at `t_us` with the encoder at `kbps`. `recovery`: an RFI
    /// recovery frame.
    pub fn frame_bytes(&mut self, t_us: u64, kbps: f64, key: bool, recovery: bool) -> u32 {
        let mut f = self.motion_at(t_us) * self.slot_rng(t_us, SALT_SIZE).lognormal_mean1(self.shape.size_sigma);
        if self.cut_due(t_us) {
            f *= self.shape.scene_cut;
        }
        if key {
            f *= self
                .slot_rng(t_us, SALT_KEY)
                .uniform(self.shape.key_min, self.shape.key_max);
        } else if recovery {
            f *= RECOVERY_FACTOR;
        }
        let budget = kbps.max(50.0) * 1000.0 / 8.0 / RC_FPS * self.fill;
        (budget * f).clamp(200.0, 1_500_000.0) as u32
    }

    /// Encode time of the frame captured at `t_us`.
    pub fn encode_us(&mut self, t_us: u64) -> u64 {
        (self.shape.encode_median_us * self.slot_rng(t_us, SALT_ENCODE).lognormal(self.shape.encode_sigma))
            .clamp(1500.0, 25_000.0) as u64
    }
}

/// A video frame message of `bytes` (H.265, one encoded frame, opaque payload).
pub fn video_msg(pts: i64, bytes: u32, key: bool) -> Message {
    let mut frames = EncodedVideoFrames::new();
    frames.frames.push(EncodedVideoFrame {
        data: vec![0x5a; bytes as usize].into(),
        key,
        pts,
        ..Default::default()
    });
    let mut vf = VideoFrame::new();
    vf.set_h265s(frames);
    vf.display = 0;
    let mut msg = Message::new();
    msg.set_video_frame(vf);
    msg
}

/// What the connection side tells the capture loop.
#[derive(Default)]
pub struct EncoderCtl {
    pub force_key: AtomicBool,
    pub stop: AtomicBool,
    fetched: Mutex<u32>,
    cv: Condvar,
}

impl EncoderCtl {
    /// `notify_video_frame_fetched` of this connection.
    pub fn notify_fetched(&self) {
        if let Ok(mut n) = self.fetched.lock() {
            *n += 1;
            self.cv.notify_all();
        }
    }

    /// `try_wait_next` for up to `slice`: true when a fetch was reported (all pending ones are
    /// taken, as the frame controller drains its channel).
    fn wait_fetched(&self, slice: Duration) -> bool {
        let Ok(mut n) = self.fetched.lock() else {
            return true;
        };
        let deadline = Instant::now() + slice;
        while *n == 0 {
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            match self.cv.wait_timeout(n, deadline - now) {
                Ok((g, _)) => n = g,
                Err(_) => return true,
            }
        }
        *n = 0;
        true
    }
}

pub struct SourceCfg {
    pub conn_id: i32,
    pub seed: u64,
    pub internet: bool,
    pub rfi: bool,
    pub t0: Instant,
    pub end: Instant,
}

/// The capture loop; returns at `cfg.end` or on `ctl.stop`.
pub fn run(cfg: SourceCfg, ctl: Arc<EncoderCtl>, host: Arc<HostVideo>, metrics: Arc<Mutex<Metrics>>) {
    let mut model = SourceModel::new(cfg.seed, cfg.internet);
    let mut waiter = Waiter::new();
    let (mut ratio, mut kbps) = {
        let mut q = VIDEO_QOS.lock().unwrap();
        let r = q.ratio();
        (r, q.bitrate())
    };
    let mut next_tick = Instant::now();
    let mut second = Instant::now();
    let mut send_counter = 0usize;
    let mut last_pts = -1i64;
    let mut first = true;
    let mut late: Vec<u32> = Vec::with_capacity(1024);
    loop {
        if ctl.stop.load(Ordering::Relaxed) || Instant::now() >= cfg.end {
            break;
        }
        let now = Instant::now();
        if next_tick > now + Duration::from_millis(2) {
            std::thread::sleep(next_tick - now - Duration::from_millis(1));
        }
        waiter.wait_until(next_tick);
        let captured = Instant::now();
        late.push(captured.saturating_duration_since(next_tick).as_micros().min(u32::MAX as u128) as u32);
        if late.len() >= 1024 {
            if let Ok(mut m) = metrics.lock() {
                m.capture_late_us.append(&mut late);
            }
        }
        // check_qos: the frame period, the ratio change (kbps for the next frame), the 1 s
        // display data.
        let enc_kbps = kbps;
        let spf = {
            let mut q = VIDEO_QOS.lock().unwrap();
            let spf = q.spf();
            if ratio != q.ratio() {
                ratio = q.ratio();
                kbps = q
                    .curve_kbps(ratio)
                    .unwrap_or((ratio * KBPS_PER_RATIO).round() as u32);
                q.store_bitrate_at(kbps, ratio);
                let _ = q.take_fast_cut();
            }
            if second.elapsed() > Duration::from_secs(1) {
                second = Instant::now();
                q.update_display_data(DISPLAY, send_counter);
                send_counter = 0;
            }
            spf
        };
        let key = first || ctl.force_key.swap(false, Ordering::Relaxed);
        first = false;
        let mut recovery: Option<(i64, Vec<u64>)> = None;
        if cfg.rfi {
            if let Some((from, _gdr, lanes)) = rfi::take_request_lanes(0) {
                if key {
                    rfi::report(&lanes, false);
                } else {
                    recovery = Some((from, lanes));
                }
            }
        }
        let t_us = captured.saturating_duration_since(cfg.t0).as_micros() as u64;
        let bytes = model.frame_bytes(t_us, enc_kbps as f64, key, recovery.is_some());
        let enc = Duration::from_micros(model.encode_us(t_us));
        waiter.wait_until(captured + enc);
        let queued = Instant::now();
        let pts = ((t_us / 1000) as i64).max(last_pts + 1);
        last_pts = pts;
        if let Some((from, lanes)) = recovery {
            rfi::register(0, pts, from);
            rfi::report(&lanes, true);
        }
        let msg = Arc::new(video_msg(pts, bytes, key));
        if let Ok(mut m) = metrics.lock() {
            let queued_us = m.us(queued);
            m.on_frame(FrameRec {
                pts,
                captured_us: t_us,
                queued_us,
                bytes,
                key,
                ..Default::default()
            });
        }
        send_counter += 1;
        let tcp = host.on_video(&msg, queued, &ctl);
        if tcp {
            if let Ok(mut m) = metrics.lock() {
                if let Some(f) = m.frame(pts) {
                    f.tcp = true;
                }
            }
        }
        // The capture loop's wait for the connection to fetch the frame.
        let slice = fast::stall_slice(spf).unwrap_or(Duration::from_millis(300));
        let stall_after = fast::stall_threshold(spf);
        let wait_begin = Instant::now();
        while wait_begin.elapsed() < WAIT_MAX && !ctl.stop.load(Ordering::Relaxed) {
            if ctl.wait_fetched(slice) {
                break;
            }
            let waited = wait_begin.elapsed();
            if waited >= stall_after {
                fast::on_send_stall(std::iter::once(cfg.conn_id), waited);
            }
        }
        next_tick += spf;
        let now = Instant::now();
        if now > next_tick {
            next_tick = now;
        }
    }
    if let Ok(mut m) = metrics.lock() {
        m.capture_late_us.append(&mut late);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn median(mut v: Vec<f64>) -> f64 {
        v.sort_by(|a, b| a.total_cmp(b));
        v[v.len() / 2]
    }

    /// Per-5 s window medians of maxf/mean (no key frame) and keymax/mean (one key frame at the
    /// window start), and the encode time p50/p95, at 60 fps over 20 min.
    fn shape_stats(internet: bool) -> (f64, f64, f64, f64) {
        let mut m = SourceModel::new(11, internet);
        let (mut mx, mut km, mut enc) = (Vec::new(), Vec::new(), Vec::new());
        let n = 300u64;
        for w in 0..240u64 {
            let mut sizes = Vec::new();
            for i in 0..n {
                let t = (w * n + i) * 16_667;
                let key = w % 2 == 1 && i == 0;
                sizes.push((m.frame_bytes(t, 4804.0, key, false) as f64, key));
                enc.push(m.encode_us(t) as f64);
            }
            let mean = sizes.iter().map(|s| s.0).sum::<f64>() / n as f64;
            if w % 2 == 1 {
                km.push(sizes[0].0 / mean);
            } else {
                mx.push(sizes.iter().map(|s| s.0).fold(0.0, f64::max) / mean);
            }
        }
        enc.sort_by(|a, b| a.total_cmp(b));
        let p = |q: f64| enc[((enc.len() - 1) as f64 * q) as usize];
        (median(mx), median(km), p(0.5), p(0.95))
    }

    #[test]
    fn source_shape_matches_logged_encoder() {
        for (internet, want_mx, want_km, want_e50, want_e95) in
            [(false, 1.93, 2.0, 3700.0, 4900.0), (true, 1.14, 3.2, 6400.0, 8900.0)]
        {
            let (mx, km, e50, e95) = shape_stats(internet);
            println!("internet={internet}: maxf/mean {mx:.2} keymax/mean {km:.2} encode {e50:.0}/{e95:.0} us");
            let near = |got: f64, want: f64| (got / want - 1.0).abs() <= 0.15;
            assert!(near(mx, want_mx), "maxf/mean {mx} vs {want_mx}");
            assert!(near(km, want_km), "keymax/mean {km} vs {want_km}");
            assert!(near(e50, want_e50) && near(e95, want_e95), "encode {e50}/{e95}");
        }
    }

    #[test]
    fn source_content_is_paired_across_arms() {
        // arm B skips a frame and makes a key frame where A does not: every other frame's size
        // and encode time stay the same
        let (mut a, mut b) = (SourceModel::new(5, true), SourceModel::new(5, true));
        for i in 0..20_000u64 {
            let t = i * 16_667;
            let (ka, kb) = (false, i == 700);
            let ea = a.encode_us(t);
            let sa = a.frame_bytes(t, 3000.0, ka, false);
            if i == 400 {
                continue; // B never captures this slot
            }
            let eb = b.encode_us(t);
            let sb = b.frame_bytes(t, 3000.0, kb, false);
            if !kb {
                assert_eq!((sa, ea), (sb, eb), "frame {i}");
            }
        }
    }
}
