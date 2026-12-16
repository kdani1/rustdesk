//! Send pacing for the UDP video lane.
//!
//! A frame of N datagrams sent back to back is a burst the Wi-Fi AP or a switch queue may drop
//! the tail of, and TCP's congestion control is no longer there to spread it. The pacer is a
//! token bucket: up to `burst_bytes` go out at once, the rest at `rate`. The target rate is
//! `max(1.5 x video bitrate, frame_bytes / min(0.5 x frame interval, MAX_SPREAD))`, so a frame
//! is always out within half a frame interval, an IDR included (the udp-video design, step 4),
//! and never takes longer than [`MAX_SPREAD`]: at a low frame rate (an idle desktop that sends
//! only on change) the viewer's live reassembly timeout must still cover the whole frame plus
//! jitter.
//!
//! The pacer only computes when to send; the live sender thread (M20) waits with a [`Waiter`]:
//! a high-resolution waitable timer on Windows (1803+) for all but the last 150 us, then a
//! spin, so the wait between bursts costs little CPU and is not rounded up to the 1 ms (or
//! 15.6 ms) scheduler tick. A wait shorter than [`MIN_WAIT`] is not waited at all: the burst
//! goes early and the bucket carries the debt into the next wait.

use std::time::{Duration, Instant};

/// Initial burst: 8 LAN datagrams, about 11 KB.
pub const DEFAULT_BURST_PACKETS: usize = 8;

/// Longest a paced frame takes from its first datagram to its last (bucket backlog aside);
/// well below the viewer's live reassembly timeout (`viewer::LIVE_FRAME_TIMEOUT`, 80 ms).
pub const MAX_SPREAD: Duration = Duration::from_millis(25);

/// The pacing rate for the current bitrate and frame, in bytes per second.
pub fn target_rate(bitrate_bps: u64, frame_bytes: usize, frame_interval: Duration) -> f64 {
    let by_bitrate = 1.5 * bitrate_bps as f64 / 8.0;
    let half = (frame_interval.as_secs_f64() * 0.5).min(MAX_SPREAD.as_secs_f64());
    let by_frame = if half > 0.0 {
        frame_bytes as f64 / half
    } else {
        f64::INFINITY
    };
    by_bitrate.max(by_frame)
}

/// b25: a LAN frame is out within this (or half a frame interval when shorter): every ms of
/// spread is a ms the viewer waits for the frame's last datagram.
pub const MAX_SPREAD_LAN: Duration = Duration::from_millis(4);
/// b25: the tighter LAN spread paces no faster than this (200 Mbit/s, bytes per second); a frame
/// that big keeps the [`target_rate`] spread.
pub const LAN_TIGHT_RATE_MAX: f64 = 25_000_000.0;

/// b25, LAN live lanes: [`target_rate`], with frames out within [`MAX_SPREAD_LAN`] as long as
/// that stays at or below [`LAN_TIGHT_RATE_MAX`].
pub fn target_rate_lan(bitrate_bps: u64, frame_bytes: usize, frame_interval: Duration) -> f64 {
    let base = target_rate(bitrate_bps, frame_bytes, frame_interval);
    let spread = (frame_interval.as_secs_f64() * 0.5).min(MAX_SPREAD_LAN.as_secs_f64());
    if spread <= 0.0 {
        return base;
    }
    let tight = (frame_bytes as f64 / spread).min(LAN_TIGHT_RATE_MAX);
    base.max(tight)
}

/// b23: the longest an internet lane's paced frame takes (bucket backlog aside); the frame term
/// `frame_bytes / MAX_SPREAD_WAN` is a floor no reference lowers.
pub const MAX_SPREAD_WAN: Duration = Duration::from_millis(60);

/// b26: a non-key internet frame is out within this (or half a frame interval when shorter);
/// b23's 0.75 x interval spread kept every frame 10-12 ms on the wire.
pub const MAX_SPREAD_WAN_P: Duration = Duration::from_millis(8);
/// b26: a non-key internet frame is paced at most this share of the viewer's fresh peak delivery
/// rate (never below 1.5 x ref).
pub const WAN_PEAK_SHARE: f64 = 0.5;

/// b23, internet and forwarded lanes (`udp-video-pace-wan`): the pacing rate in bytes per second,
/// `max(frame / MAX_SPREAD_WAN, clamp(frame / (0.75 x interval), 1.5 x ref, kmax x ref))`, with
/// `ref_bps` the stream's reference rate in bits per second (0: unknown, the frame term alone).
/// b26: only for key frames; other frames take [`target_rate_wan_p`] with `peak_bps`, the
/// viewer's fresh peak delivery rate in bits per second (0: unknown).
/// b27: the host passes `key` for P-frames too unless flag `s` (`host::WanFlags::short_spread`).
pub fn target_rate_wan(
    frame_bytes: usize,
    frame_interval: Duration,
    ref_bps: f64,
    kmax: f64,
    peak_bps: f64,
    key: bool,
) -> f64 {
    if !key {
        return target_rate_wan_p(frame_bytes, frame_interval, ref_bps, kmax, peak_bps);
    }
    let bytes = frame_bytes as f64;
    let floor = bytes / MAX_SPREAD_WAN.as_secs_f64();
    let span = frame_interval.as_secs_f64() * 0.75;
    let by_frame = if span > 0.0 {
        bytes / span
    } else {
        f64::INFINITY
    };
    let reference = ref_bps.max(0.0) / 8.0;
    let rate = if reference > 0.0 {
        let lo = 1.5 * reference;
        by_frame.clamp(lo, (kmax * reference).max(lo))
    } else {
        by_frame
    };
    floor.max(rate)
}

/// b26, a non-key internet frame: `max(frame / MAX_SPREAD_WAN, clamp(frame / spread, 1.5 x ref,
/// cap))`, spread `min(0.5 x interval, MAX_SPREAD_WAN_P)`, cap `max(WAN_PEAK_SHARE x peak,
/// kmax x ref)` (the peak only lifts it; never below 1.5 x ref). Rates as in [`target_rate_wan`].
pub fn target_rate_wan_p(
    frame_bytes: usize,
    frame_interval: Duration,
    ref_bps: f64,
    kmax: f64,
    peak_bps: f64,
) -> f64 {
    let bytes = frame_bytes as f64;
    let floor = bytes / MAX_SPREAD_WAN.as_secs_f64();
    let spread = (frame_interval.as_secs_f64() * 0.5).min(MAX_SPREAD_WAN_P.as_secs_f64());
    let by_frame = if spread > 0.0 {
        bytes / spread
    } else {
        f64::INFINITY
    };
    let reference = ref_bps.max(0.0) / 8.0;
    let peak = peak_bps.max(0.0) / 8.0;
    let lo = 1.5 * reference;
    // The peak only lifts the cap above b23's `kmax x ref`, never lowers it: on a link that
    // delivers at the host's own pace, the viewer's peak measures that pace, and a cap from it
    // would ratchet the pace down to the floor.
    let hi = match (peak > 0.0, reference > 0.0) {
        (true, true) => (WAN_PEAK_SHARE * peak).max(kmax * reference),
        (true, false) => WAN_PEAK_SHARE * peak,
        (false, true) => kmax * reference,
        (false, false) => f64::INFINITY,
    };
    floor.max(by_frame.clamp(lo, hi.max(lo)))
}

#[derive(Clone, Debug)]
pub struct Pacer {
    rate: f64,
    burst: f64,
    /// Bytes that may go out now; negative while paying off a send that has been scheduled
    /// ahead of the bucket.
    tokens: f64,
    last: Instant,
}

impl Pacer {
    /// `rate` in bytes per second (non-positive or NaN means unpaced), `burst_bytes` the
    /// bucket size. The bucket starts full.
    pub fn new(rate: f64, burst_bytes: usize, now: Instant) -> Self {
        let burst = burst_bytes.max(1) as f64;
        Self {
            rate: Self::sane(rate),
            burst,
            tokens: burst,
            last: now,
        }
    }

    fn sane(rate: f64) -> f64 {
        if rate.is_nan() || rate <= 0.0 {
            f64::INFINITY
        } else {
            rate
        }
    }

    pub fn set_rate(&mut self, rate: f64, now: Instant) {
        self.refill(now);
        self.rate = Self::sane(rate);
    }

    fn refill(&mut self, now: Instant) {
        let dt = now.saturating_duration_since(self.last).as_secs_f64();
        self.last = self.last.max(now);
        if self.rate.is_infinite() {
            self.tokens = self.burst;
        } else {
            self.tokens = (self.tokens + dt * self.rate).min(self.burst);
        }
    }

    /// Accounts for a datagram of `bytes` and returns how long after `now` it may be sent.
    /// Calls must come in send order; the next call's `now` may be earlier than this one's
    /// send time (the delays then add up).
    pub fn schedule(&mut self, bytes: usize, now: Instant) -> Duration {
        self.refill(now);
        self.tokens -= bytes as f64;
        if self.tokens >= 0.0 || self.rate.is_infinite() {
            if self.rate.is_infinite() {
                self.tokens = self.burst;
            }
            return Duration::ZERO;
        }
        Duration::from_secs_f64(-self.tokens / self.rate)
    }
}

/// Sleeps until `deadline`: a normal sleep for all but the last millisecond (the Windows
/// default timer granularity is 1 ms or worse), then a spin.
pub fn wait_until(deadline: Instant) {
    const SPIN: Duration = Duration::from_millis(1);
    loop {
        let now = Instant::now();
        if now >= deadline {
            return;
        }
        let left = deadline - now;
        if left > SPIN {
            std::thread::sleep(left - SPIN);
        } else {
            std::hint::spin_loop();
        }
    }
}

/// Waits for a deadline with sub-millisecond accuracy. Windows: a high-resolution waitable
/// timer (`CREATE_WAITABLE_TIMER_HIGH_RESOLUTION`) for all but the last `SPIN`, then a spin;
/// without that timer (before Windows 10 1803) and on other platforms, `wait_until`.
pub struct Waiter {
    #[cfg(windows)]
    timer: Option<win::Timer>,
}

/// The tail of a wait that is spun rather than slept (the high-resolution timer is accurate to
/// well under this).
const SPIN_TAIL: Duration = Duration::from_micros(150);
/// A shorter wait is skipped: spinning it would cost a busy core for little spacing.
pub const MIN_WAIT: Duration = Duration::from_micros(300);

impl Waiter {
    pub fn new() -> Self {
        Self {
            #[cfg(windows)]
            timer: win::Timer::new(),
        }
    }

    /// Whether the high-resolution timer is in use (logged once by the sender).
    pub fn high_resolution(&self) -> bool {
        #[cfg(windows)]
        {
            self.timer.is_some()
        }
        #[cfg(not(windows))]
        {
            false
        }
    }

    pub fn wait_until(&mut self, deadline: Instant) {
        if deadline.saturating_duration_since(Instant::now()) < MIN_WAIT {
            return;
        }
        #[cfg(windows)]
        if let Some(t) = &self.timer {
            let now = Instant::now();
            if deadline > now + SPIN_TAIL {
                t.sleep(deadline - now - SPIN_TAIL);
            }
            while Instant::now() < deadline {
                std::hint::spin_loop();
            }
            return;
        }
        wait_until(deadline);
    }
}

#[cfg(windows)]
mod win {
    use std::{ffi::c_void, time::Duration};

    const CREATE_WAITABLE_TIMER_HIGH_RESOLUTION: u32 = 0x0000_0002;
    const TIMER_ALL_ACCESS: u32 = 0x001F_0003;
    const INFINITE: u32 = 0xFFFF_FFFF;

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateWaitableTimerExW(
            attrs: *mut c_void,
            name: *const u16,
            flags: u32,
            access: u32,
        ) -> *mut c_void;
        fn SetWaitableTimer(
            timer: *mut c_void,
            due: *const i64,
            period: i32,
            routine: *mut c_void,
            arg: *mut c_void,
            resume: i32,
        ) -> i32;
        fn WaitForSingleObject(handle: *mut c_void, ms: u32) -> u32;
        fn CloseHandle(handle: *mut c_void) -> i32;
    }

    pub struct Timer(*mut c_void);

    // The handle is used by the one thread that owns the Waiter; moving it is fine.
    unsafe impl Send for Timer {}

    impl Timer {
        pub fn new() -> Option<Self> {
            let h = unsafe {
                CreateWaitableTimerExW(
                    std::ptr::null_mut(),
                    std::ptr::null(),
                    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                    TIMER_ALL_ACCESS,
                )
            };
            (!h.is_null()).then_some(Self(h))
        }

        pub fn sleep(&self, d: Duration) {
            // Relative due time in 100 ns units, negative.
            let due = -((d.as_nanos() / 100).clamp(1, i64::MAX as u128) as i64);
            unsafe {
                if SetWaitableTimer(
                    self.0,
                    &due,
                    0,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    0,
                ) != 0
                {
                    WaitForSingleObject(self.0, INFINITE);
                } else {
                    std::thread::sleep(d);
                }
            }
        }
    }

    impl Drop for Timer {
        fn drop(&mut self) {
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

#[cfg(test)]
mod latency_tests {
    use super::*;

    #[test]
    fn target_rate_covers_bitrate_and_frame() {
        let iv = Duration::from_micros(16_667);
        // 20 Mbit/s, small P-frame: the bitrate term wins (3.75 MB/s).
        let r = target_rate(20_000_000, 10_000, iv);
        assert!((r - 3_750_000.0).abs() < 1.0);
        // 300 KB IDR: must be out within ~8.3 ms.
        let r = target_rate(20_000_000, 300_000, iv);
        assert!((r - 300_000.0 / 0.0083335).abs() / r < 1e-3);
        assert!(target_rate(0, 1, Duration::ZERO).is_infinite());
        // 10 fps or an idle desktop (interval EWMA near 100 ms): the frame term spreads a
        // 300 KB frame over MAX_SPREAD, not over 50 ms.
        let r = target_rate(1_000_000, 300_000, Duration::from_millis(100));
        assert!((r - 300_000.0 / MAX_SPREAD.as_secs_f64()).abs() / r < 1e-6);
    }

    /// b25: LAN frames up to 100 KB are out within 4 ms at 60 fps; bigger ones keep the b24
    /// spread (never faster than 200 Mbit/s unless b24 already was).
    #[test]
    fn latency_b25_lan_rate_tight_spread() {
        let iv = Duration::from_micros(16_667);
        let ms = |bytes: usize, r: f64| bytes as f64 / r * 1000.0;
        let r = target_rate_lan(5_000_000, 10_000, iv);
        assert!((ms(10_000, r) - 4.0).abs() < 0.01, "{}", ms(10_000, r));
        let r = target_rate_lan(5_000_000, 100_000, iv);
        assert!((ms(100_000, r) - 4.0).abs() < 0.01);
        // 150 KB: capped at 200 Mbit/s (6 ms), still tighter than b24's 8.3 ms.
        let r = target_rate_lan(5_000_000, 150_000, iv);
        assert!((r - LAN_TIGHT_RATE_MAX).abs() < 1.0);
        // 300 KB IDR: b24's rule is already faster than the cap.
        let r = target_rate_lan(5_000_000, 300_000, iv);
        assert!((r - target_rate(5_000_000, 300_000, iv)).abs() < 1.0);
        // Never slower than b24.
        for frame in [100, 2_000, 50_000, 500_000] {
            assert!(target_rate_lan(20_000_000, frame, iv) >= target_rate(20_000_000, frame, iv));
        }
        assert!(target_rate_lan(0, 1, Duration::ZERO).is_infinite());
    }

    /// b23 WAN pacing at 60 fps: the spec's worked cases at ref 6.6 Mbps, a low ref, no ref.
    #[test]
    fn latency_wan_rate_worked_cases() {
        let iv = Duration::from_micros(16_667);
        let mbps = |r: f64| r * 8.0 / 1e6;
        let ms = |bytes: usize, r: f64| bytes as f64 / r * 1000.0;
        // A 16.5 KB P-frame: b26: out within 8 ms, 16.5 Mbps (also the 2.5 x ref cap without a
        // peak); b23's 0.75 x interval term gave 10.56 Mbps.
        let r = target_rate_wan(16_500, iv, 6.6e6, 2.5, 0.0, false);
        assert!((mbps(r) - 16.5).abs() < 0.01, "{}", mbps(r));
        // b23's rule, now for key frames only.
        let r = target_rate_wan(16_500, iv, 6.6e6, 2.5, 0.0, true);
        assert!((mbps(r) - 10.56).abs() < 0.05, "{}", mbps(r));
        // A 120 KB IDR: capped at 2.5 x ref, 16.5 Mbps, out in about 58 ms.
        let r = target_rate_wan(120_000, iv, 6.6e6, 2.5, 0.0, true);
        assert!((mbps(r) - 16.5).abs() < 0.01, "{}", mbps(r));
        assert!((ms(120_000, r) - 58.2).abs() < 0.5);
        // A 215 KB IDR: the 60 ms floor wins over the cap, 28.7 Mbps.
        let r = target_rate_wan(215_000, iv, 6.6e6, 2.5, 0.0, true);
        assert!((mbps(r) - 28.67).abs() < 0.05, "{}", mbps(r));
        assert!((ms(215_000, r) - 60.0).abs() < 0.01);
        // Low ref (1.83 Mbps) and a 199 KB scene cut: 60 ms, not the 350 ms of 2.5 x ref (b26: a
        // non-key frame keeps the same floor).
        let r = target_rate_wan(199_000, iv, 1.83e6, 2.5, 0.0, false);
        assert!((ms(199_000, r) - 60.0).abs() < 0.01);
        // No ref at all: the frame term. b26: a P-frame's is frame / 8 ms, not / (0.75 x interval).
        let r = target_rate_wan(16_500, iv, 0.0, 2.5, 0.0, false);
        assert!((r - 16_500.0 / MAX_SPREAD_WAN_P.as_secs_f64()).abs() < 1.0);
        let r = target_rate_wan(16_500, iv, 0.0, 2.5, 0.0, true);
        assert!((r - 16_500.0 / (0.75 * iv.as_secs_f64())).abs() < 1.0);
        // The LAN rule is untouched.
        assert!((target_rate(20_000_000, 10_000, iv) - 3_750_000.0).abs() < 1.0);
    }

    /// b24: with the reference at the stream's rate (no delivery peak in it), 2 KB and 30 KB
    /// frames are paced within 1.5..=2.5 x the reference; a 14 KB frame at 5.8 Mbps spreads over
    /// 5 ms or more (at most 0.75 x the interval), not the 0.1-1.5 ms of b23.
    #[test]
    fn latency_b24_wan_rate_stays_near_the_reference() {
        let iv = Duration::from_micros(16_667);
        for reference in [5.8e6, 7.92e6] {
            let bytes_per_s = reference / 8.0;
            for frame in [2_000, 30_000] {
                let r = target_rate_wan(frame, iv, reference, 2.5, 0.0, false);
                assert!(
                    r >= 1.5 * bytes_per_s - 1.0 && r <= 2.5 * bytes_per_s + 1.0,
                    "{frame} B at {reference}: {r}"
                );
            }
        }
        // b26: 8.0 ms (MAX_SPREAD_WAN_P), still in range; b24 gave 12.5 ms.
        let r = target_rate_wan(14_000, iv, 5.8e6, 2.5, 0.0, false);
        let spread_ms = 14_000.0 / r * 1000.0;
        assert!((5.0..=12.6).contains(&spread_ms), "{spread_ms}");
    }

    /// b26: a P-frame is out within min(0.5 x interval, 8 ms), capped at max(0.5 x the viewer's
    /// peak, kmax x ref); key frames keep the b23 rule and ignore the peak.
    #[test]
    fn latency_b26_wan_rate_short_spread() {
        let iv = Duration::from_micros(16_667);
        let ms = |bytes: usize, r: f64| bytes as f64 / r * 1000.0;
        // conn=1188: 15.2 KB frames at ref 5765 kbps, peak 65 Mbps: 8 ms, not 10-12 ms.
        let r = target_rate_wan(15_200, iv, 5.765e6, 2.5, 65e6, false);
        assert!((ms(15_200, r) - 8.0).abs() < 0.01, "{}", ms(15_200, r));
        // 120 fps: half the interval.
        let r = target_rate_wan(15_200, Duration::from_micros(8_333), 5.765e6, 2.5, 65e6, false);
        assert!((ms(15_200, r) - 4.1665).abs() < 0.01, "{}", ms(15_200, r));
        // A low peak (24 or 10 Mbps) never caps below b23's kmax x ref (2.5 x 5765 kbps):
        // 15.2 KB in about 8.4 ms, not ratcheted down by a peak that only measures our pace.
        for peak in [24e6, 10e6] {
            let r = target_rate_wan(15_200, iv, 5.765e6, 2.5, peak, false);
            assert!((r - 2.5 * 5.765e6 / 8.0).abs() < 1.0, "{peak}: {r}");
        }
        // A key frame: the b23 rule, the peak does not raise it.
        let key = target_rate_wan(120_000, iv, 6.6e6, 2.5, 65e6, true);
        assert!((key - target_rate_wan(120_000, iv, 6.6e6, 2.5, 0.0, true)).abs() < 1.0);
        assert!((ms(120_000, key) - 58.2).abs() < 0.5);
    }

    #[test]
    fn burst_then_rate() {
        let t0 = Instant::now();
        // 1 MB/s, burst of 3 x 1000 B.
        let mut p = Pacer::new(1_000_000.0, 3_000, t0);
        let delays: Vec<_> = (0..6).map(|_| p.schedule(1_000, t0)).collect();
        assert_eq!(&delays[..3], &[Duration::ZERO; 3]);
        assert_eq!(delays[3], Duration::from_millis(1));
        assert_eq!(delays[4], Duration::from_millis(2));
        assert_eq!(delays[5], Duration::from_millis(3));
        // After the backlog drains and the bucket refills, a burst goes out again.
        let later = t0 + Duration::from_millis(10);
        assert_eq!(p.schedule(1_000, later), Duration::ZERO);
    }

    #[test]
    fn whole_frame_within_half_an_interval() {
        let t0 = Instant::now();
        let iv = Duration::from_micros(16_667);
        let frame = 200_000usize;
        let rate = target_rate(10_000_000, frame, iv);
        let mut p = Pacer::new(rate, DEFAULT_BURST_PACKETS * 1400, t0);
        let mut last = Duration::ZERO;
        for _ in 0..frame.div_ceil(1400) {
            last = p.schedule(1400, t0);
        }
        assert!(last <= iv / 2, "{last:?}");
        assert!(last >= iv / 3, "{last:?}");
    }

    #[test]
    fn unpaced_and_rate_change() {
        let t0 = Instant::now();
        let mut p = Pacer::new(0.0, 1_000, t0);
        for _ in 0..100 {
            assert_eq!(p.schedule(1_400, t0), Duration::ZERO);
        }
        p.set_rate(1_000.0, t0);
        assert_eq!(p.schedule(1_000, t0), Duration::ZERO);
        assert_eq!(p.schedule(500, t0), Duration::from_millis(500));
    }

    #[test]
    fn wait_until_returns_at_or_after_deadline() {
        let deadline = Instant::now() + Duration::from_millis(3);
        wait_until(deadline);
        assert!(Instant::now() >= deadline);
        wait_until(Instant::now() - Duration::from_millis(1));
        let mut w = Waiter::new();
        for us in [1_000u64, 1_500, 4_000] {
            let deadline = Instant::now() + Duration::from_micros(us);
            w.wait_until(deadline);
            assert!(Instant::now() >= deadline);
        }
        // Below MIN_WAIT: no wait at all (returns before that deadline unless descheduled).
        w.wait_until(Instant::now() + Duration::from_micros(100));
        #[cfg(windows)]
        assert!(w.high_resolution());
    }
}
