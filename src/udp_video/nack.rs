//! b30 `n` (NACK), viewer side (B30-SPEC 1.3 "`n` NACK", 3 "Area 3", 4.4 and 4.7): the
//! constants of the rule, the NACK wait, the receive thread's round trip window that gates it,
//! the double sends, and the latch that turns `n` off for a while when retransmissions keep
//! failing.
//!
//! Which holes qualify, the one-`Nack`-per-frame rule and the wait itself live with the frames
//! in `fragment::Reassembler` (`nack_candidates`, `push_retx`, `next_deadline`); the receive
//! thread (`viewer::recv_loop`) sends what they return twice, `NACK_REPEAT` apart, only while
//! `CAP_NACK` is active on an internet lane.

use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

/// No NACK while the viewer's round trip p95 is above this: a retransmission could not arrive
/// within the wait.
pub const NACK_RTT_MAX: Duration = Duration::from_millis(90);
/// Reorder grace: a hole qualifies this long after the evidence that it is one.
pub const NACK_GRACE: Duration = Duration::from_millis(4);
/// Every `Nack` goes out twice, this far apart.
pub const NACK_REPEAT: Duration = Duration::from_millis(3);
/// The NACK wait is `rtt_p95 + NACK_WAIT_EXTRA`, clamped to `NACK_WAIT_MIN..=NACK_WAIT_MAX`.
pub const NACK_WAIT_EXTRA: Duration = Duration::from_millis(10);
pub const NACK_WAIT_MIN: Duration = Duration::from_millis(20);
pub const NACK_WAIT_MAX: Duration = Duration::from_millis(100);
/// Latch (B30-SPEC 4.7): this many expired NACK waits within `LATCH_WINDOW` turn `n` off for
/// `LATCH_OFF`.
pub const LATCH_COUNT: usize = 4;
pub const LATCH_WINDOW: Duration = Duration::from_secs(10);
pub const LATCH_OFF: Duration = Duration::from_secs(30);
/// Round trip samples kept for the p95 (pings every 200 ms, or 20 ms with `k`).
const RTT_SAMPLES: usize = 64;

/// How long a frame asked for waits before the b27 loss rule applies again.
pub fn nack_wait(rtt_p95: Duration) -> Duration {
    (rtt_p95 + NACK_WAIT_EXTRA).clamp(NACK_WAIT_MIN, NACK_WAIT_MAX)
}

/// The most recent ping round trips (microseconds); the p95 gates NACK and sizes the wait.
#[derive(Debug, Default)]
pub struct RttWindow {
    samples: VecDeque<u32>,
}

impl RttWindow {
    pub fn push_us(&mut self, us: i64) {
        if us < 0 {
            return;
        }
        if self.samples.len() >= RTT_SAMPLES {
            self.samples.pop_front();
        }
        self.samples.push_back(us.min(u32::MAX as i64) as u32);
    }

    /// Nearest-rank p95 of the samples kept; None before the first.
    pub fn p95(&self) -> Option<Duration> {
        if self.samples.is_empty() {
            return None;
        }
        let mut v: Vec<u32> = self.samples.iter().copied().collect();
        v.sort_unstable();
        let n = v.len();
        let at = (n * 95).div_ceil(100).saturating_sub(1).min(n - 1);
        Some(Duration::from_micros(v[at] as u64))
    }
}

/// The `n` latch: `LATCH_COUNT` expired waits within `LATCH_WINDOW` turn NACK off for
/// `LATCH_OFF`.
#[derive(Debug, Default)]
pub struct NackLatch {
    expired: VecDeque<Instant>,
    off_until: Option<Instant>,
    /// Times the latch closed (for the window line).
    pub trips: u64,
}

impl NackLatch {
    /// `n` waits expired at `now`.
    pub fn note_expired(&mut self, n: u64, now: Instant) {
        for _ in 0..n.min(LATCH_COUNT as u64) {
            self.expired.push_back(now);
        }
        while self
            .expired
            .front()
            .is_some_and(|t| now.saturating_duration_since(*t) > LATCH_WINDOW)
        {
            self.expired.pop_front();
        }
        while self.expired.len() > LATCH_COUNT {
            self.expired.pop_front();
        }
        if self.expired.len() >= LATCH_COUNT && self.allowed(now) {
            self.off_until = Some(now + LATCH_OFF);
            self.expired.clear();
            self.trips += 1;
        }
    }

    /// NACK may be sent at `now`.
    pub fn allowed(&self, now: Instant) -> bool {
        self.off_until.map_or(true, |t| now >= t)
    }
}

/// Second copies due later (a `Nack` after `NACK_REPEAT`, a `Repair` after 5 ms), bounded.
#[derive(Debug)]
pub struct Resends<T> {
    items: Vec<(Instant, T)>,
}

impl<T> Default for Resends<T> {
    fn default() -> Self {
        Self { items: Vec::new() }
    }
}

/// Second copies kept at most; more are dropped (each has had its first copy).
const RESENDS_MAX: usize = 64;

impl<T> Resends<T> {
    pub fn push(&mut self, at: Instant, item: T) {
        if self.items.len() < RESENDS_MAX {
            self.items.push((at, item));
        }
    }

    /// The items due at `now`, in the order they were pushed.
    pub fn take_due(&mut self, now: Instant) -> Vec<T> {
        if !self.items.iter().any(|(at, _)| *at <= now) {
            return Vec::new();
        }
        let (due, rest): (Vec<_>, Vec<_>) =
            std::mem::take(&mut self.items).into_iter().partition(|(at, _)| *at <= now);
        self.items = rest;
        due.into_iter().map(|(_, t)| t).collect()
    }

    /// The earliest due time, if any.
    pub fn next(&self) -> Option<Instant> {
        self.items.iter().map(|(at, _)| *at).min()
    }

    pub fn clear(&mut self) {
        self.items.clear();
    }
}

#[cfg(test)]
mod b30_tests {
    use super::*;

    #[test]
    fn b30_viewer_nack_wait_rtt_and_latch() {
        let ms = |n: u64| Duration::from_millis(n);
        assert_eq!(nack_wait(ms(0)), ms(20));
        assert_eq!(nack_wait(ms(25)), ms(35));
        assert_eq!(nack_wait(ms(200)), ms(100));
        let mut w = RttWindow::default();
        assert_eq!(w.p95(), None);
        for us in 1..=100 {
            w.push_us(us * 1000);
        }
        // The last 64 samples: 37..=100 ms; nearest-rank p95 of 64 is the 61st.
        assert_eq!(w.p95(), Some(ms(97)));
        w.push_us(-5);
        assert_eq!(w.p95(), Some(ms(97)));
        let t0 = Instant::now();
        let mut l = NackLatch::default();
        l.note_expired(3, t0);
        assert!(l.allowed(t0));
        // The fourth more than 10 s after the first three does not latch.
        l.note_expired(1, t0 + Duration::from_secs(11));
        assert!(l.allowed(t0 + Duration::from_secs(11)));
        l.note_expired(3, t0 + Duration::from_secs(12));
        assert!(!l.allowed(t0 + Duration::from_secs(12)));
        assert!(!l.allowed(t0 + Duration::from_secs(41)));
        assert!(l.allowed(t0 + Duration::from_secs(42)));
        assert_eq!(l.trips, 1);
        let mut r: Resends<u32> = Resends::default();
        r.push(t0 + ms(3), 1);
        r.push(t0 + ms(5), 2);
        assert_eq!(r.next(), Some(t0 + ms(3)));
        assert!(r.take_due(t0).is_empty());
        assert_eq!(r.take_due(t0 + ms(4)), vec![1]);
        assert_eq!(r.take_due(t0 + ms(9)), vec![2]);
        assert_eq!(r.next(), None);
    }
}
