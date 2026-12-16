//! b30 `n` (NACK), host side: the retransmit ring per display (B30-SPEC 1.3 "`n` NACK", 3
//! "Area 2", 4.7). Frame bytes plus the original `VideoHeader`s, 64 frames or 300 ms per
//! display; `take` gives the data fragments a `Nack` asks for, each at most once, within a byte
//! budget. The host's send loop seals them as type 12 (`VideoRetx`) with the identical header
//! and a new seq, through its pacer.
//!
//! The ring lives in its own lock (`host.rs` `Shared::retx`), never inside `Shared.live`
//! (B30-SPEC 4.8).
//!
//! - [`RetxBudget`]: 10 % of the encoder target per second, at most one second of it banked.
//! - [`RetxLatch`]: a retransmission that is itself lost (the viewer still reports the frame
//!   lost after it was resent) four times in 10 s turns `n` off for 30 s.

use super::packet::{Nack, VideoHeader, VIDEO_OVERHEAD};
use std::{
    collections::VecDeque,
    ops::Range,
    sync::Arc,
    time::{Duration, Instant},
};

/// Frames per display held at most.
pub const RETX_FRAMES: usize = 64;
/// Frames are held at most this long.
pub const RETX_AGE: Duration = Duration::from_millis(300);
/// A fragment is resent only while the frame's age plus the lane's minimum RTT is below this.
pub const RETX_DEADLINE: Duration = Duration::from_millis(120);
/// Retransmission budget, share of the encoder target per second.
pub const RETX_BUDGET_SHARE: f64 = 0.10;
/// Latch (B30-SPEC 4.7): this many lost retransmissions within `LATCH_WINDOW` turn `n` off for
/// `LATCH_OFF`.
pub const LATCH_LOSSES: usize = 4;
pub const LATCH_WINDOW: Duration = Duration::from_secs(10);
pub const LATCH_OFF: Duration = Duration::from_secs(30);

/// One sent frame.
struct Held {
    display: u8,
    frame_id: u32,
    at: Instant,
    /// Data fragment headers in index order (FEC fields as sent).
    headers: Vec<VideoHeader>,
    bytes: Arc<[u8]>,
    /// Per data fragment: already resent.
    resent: Vec<bool>,
    /// A loss report for this frame after a resend was already counted (`RetxLatch`).
    loss_counted: bool,
}

/// What one `take` found, besides the fragments (for the counters of the window line).
#[derive(Debug, Default)]
pub struct Taken {
    /// (original header, byte range of the frame) of each fragment to resend, in index order.
    pub parts: Vec<(VideoHeader, Range<usize>)>,
    /// The frame's bytes (Some whenever `parts` is not empty).
    pub bytes: Option<Arc<[u8]>>,
    /// The frame is held but too old to repair in time.
    pub late: bool,
    /// The frame is not held (never stored, evicted, or another fragment count).
    pub missing: bool,
    /// Fragments asked for that were already resent once.
    pub dup: u32,
    /// Fragments left out because the budget ran out.
    pub over_budget: u32,
}

pub struct RetxRing {
    max_frames: usize,
    max_age: Duration,
    /// The fragment payload size the frames were cut with (`PathClass::max_fragment_payload`);
    /// 0: unknown, nothing can be taken.
    max_payload: usize,
    frames: VecDeque<Held>,
}

impl RetxRing {
    pub fn new(max_frames: usize, max_age: Duration) -> Self {
        Self {
            max_frames: max_frames.max(1),
            max_age,
            max_payload: 0,
            frames: VecDeque::new(),
        }
    }

    /// The payload size of every fragment but a frame's last (`fragment::fragment`'s
    /// `max_payload`): needed to find a fragment's bytes.
    pub fn with_max_payload(mut self, max_payload: usize) -> Self {
        self.max_payload = max_payload;
        self
    }

    /// Frames held now.
    pub fn len(&self) -> usize {
        self.frames.len()
    }

    fn evict(&mut self, now: Instant) {
        let max_age = self.max_age;
        self.frames
            .retain(|f| now.saturating_duration_since(f.at) <= max_age);
    }

    /// Keeps one sent frame: its fragment headers in index order and the whole frame's bytes.
    pub fn store(
        &mut self,
        display: u8,
        frame_id: u32,
        headers: Vec<VideoHeader>,
        bytes: Arc<[u8]>,
        now: Instant,
    ) {
        self.evict(now);
        // Another frame with this id (a lane restart of the display's ids) replaces it.
        self.frames
            .retain(|f| !(f.display == display && f.frame_id == frame_id));
        let held = self.frames.iter().filter(|f| f.display == display).count();
        if held >= self.max_frames {
            if let Some(i) = self.frames.iter().position(|f| f.display == display) {
                self.frames.remove(i);
            }
        }
        let n = headers.len();
        self.frames.push_back(Held {
            display,
            frame_id,
            at: now,
            headers,
            bytes,
            resent: vec![false; n],
            loss_counted: false,
        });
    }


    /// The fragments `nack` asks for that are still held and not yet resent, as
    /// (original header, byte range of the frame), within `budget_bytes` (reduced by what is
    /// returned: payload plus `VIDEO_OVERHEAD` per fragment).
    pub fn take(
        &mut self,
        nack: &Nack,
        now: Instant,
        budget_bytes: &mut usize,
    ) -> Vec<(VideoHeader, Range<usize>)> {
        let max_age = self.max_age;
        self.take_within(nack, now, max_age, budget_bytes).parts
    }

    /// `take` for a frame at most `max_age` old (the host passes `RETX_DEADLINE` minus the
    /// lane's minimum RTT), with what it found.
    pub fn take_within(
        &mut self,
        nack: &Nack,
        now: Instant,
        max_age: Duration,
        budget_bytes: &mut usize,
    ) -> Taken {
        let mut out = Taken::default();
        if !nack.is_valid() {
            out.missing = true;
            return out;
        }
        let max_payload = self.max_payload;
        let Some(fi) = self
            .frames
            .iter()
            .position(|f| f.display == nack.display && f.frame_id == nack.frame_id)
        else {
            out.missing = true;
            return out;
        };
        let count = self.frames[fi].headers.len();
        if nack.frag_count != 0 && nack.frag_count as usize != count {
            out.missing = true;
            return out;
        }
        if now.saturating_duration_since(self.frames[fi].at) > max_age.min(self.max_age) {
            out.late = true;
            return out;
        }
        let wanted: Vec<usize> = if nack.frag_count == 0 {
            (0..count).collect()
        } else {
            nack.ranges
                .iter()
                .flat_map(|&(s, l)| s as usize..s as usize + l as usize)
                .filter(|i| *i < count)
                .collect()
        };
        let len = self.frames[fi].bytes.len();
        let mut seen = vec![false; count];
        for i in wanted {
            if std::mem::replace(&mut seen[i], true) {
                continue;
            }
            if self.frames[fi].resent[i] {
                out.dup += 1;
                continue;
            }
            let h = self.frames[fi].headers[i];
            let Some(range) = range_of(max_payload, &h, len) else {
                out.missing = true;
                continue;
            };
            let cost = range.len() + VIDEO_OVERHEAD;
            if cost > *budget_bytes {
                out.over_budget += 1;
                continue;
            }
            *budget_bytes -= cost;
            self.frames[fi].resent[i] = true;
            out.parts.push((h, range));
        }
        if !out.parts.is_empty() {
            out.bytes = Some(self.frames[fi].bytes.clone());
        }
        out
    }

    /// The viewer reports frames `first..=last` (wrapping) of `display` lost: true once per
    /// frame that had a fragment resent (that retransmission was lost too).
    pub fn lost_after_resend(&mut self, display: u8, first: u32, last: u32) -> bool {
        let span = last.wrapping_sub(first);
        if span > RETX_FRAMES as u32 * 4 {
            return false;
        }
        let mut any = false;
        for f in self.frames.iter_mut() {
            if f.display == display
                && f.frame_id.wrapping_sub(first) <= span
                && !f.loss_counted
                && f.resent.iter().any(|r| *r)
            {
                f.loss_counted = true;
                any = true;
            }
        }
        any
    }

    pub fn clear(&mut self) {
        self.frames.clear();
    }
}

/// The bytes of fragment `h` of a frame of `len` bytes cut at `max_payload` (0: unknown).
fn range_of(max_payload: usize, h: &VideoHeader, len: usize) -> Option<Range<usize>> {
    if max_payload == 0 {
        return None;
    }
    let start = (h.frag_index as usize).checked_mul(max_payload)?;
    if start > len || (start == len && len != 0) {
        return None;
    }
    Some(start..(start + max_payload).min(len))
}

/// 10 % of the target per second as a token bucket of bytes, at most one second banked.
#[derive(Debug, Default)]
pub struct RetxBudget {
    avail: f64,
    last: Option<Instant>,
}

impl RetxBudget {
    /// Bytes per second for an encoder target of `target_kbps`.
    pub fn rate(target_kbps: u32) -> f64 {
        target_kbps as f64 * 1000.0 / 8.0 * RETX_BUDGET_SHARE
    }

    /// The bytes that may be resent now (refilled for `target_kbps`); give back what is left
    /// with `settle`.
    pub fn available(&mut self, target_kbps: u32, now: Instant) -> usize {
        let rate = Self::rate(target_kbps);
        match self.last {
            None => self.avail = rate,
            Some(t) => {
                let dt = now.saturating_duration_since(t).as_secs_f64();
                self.avail = (self.avail + dt * rate).min(rate);
            }
        }
        self.last = Some(now);
        self.avail.max(0.0) as usize
    }

    /// What is left of `available`'s bytes after the resend.
    pub fn settle(&mut self, left: usize) {
        self.avail = left as f64;
    }
}

/// B30-SPEC 4.7: lost retransmissions turn `n` off for a while.
#[derive(Debug, Default)]
pub struct RetxLatch {
    losses: VecDeque<Instant>,
    off_until: Option<Instant>,
    /// Times the latch fired (log).
    pub fired: u64,
}

impl RetxLatch {
    /// A retransmission was lost at `now`; true when this turns `n` off.
    pub fn on_lost(&mut self, now: Instant) -> bool {
        while self
            .losses
            .front()
            .is_some_and(|t| now.saturating_duration_since(*t) > LATCH_WINDOW)
        {
            self.losses.pop_front();
        }
        self.losses.push_back(now);
        if self.losses.len() >= LATCH_LOSSES && !self.off(now) {
            self.losses.clear();
            self.off_until = Some(now + LATCH_OFF);
            self.fired += 1;
            return true;
        }
        false
    }

    /// `n` is latched off at `now`.
    pub fn off(&self, now: Instant) -> bool {
        self.off_until.is_some_and(|t| now < t)
    }
}

/// The host lane's NACK state: ring, budget and latch under one lock.
pub struct Retx {
    pub ring: RetxRing,
    pub budget: RetxBudget,
    pub latch: RetxLatch,
}

impl Retx {
    pub fn new(max_payload: usize) -> Self {
        Self {
            ring: RetxRing::new(RETX_FRAMES, RETX_AGE).with_max_payload(max_payload),
            budget: RetxBudget::default(),
            latch: RetxLatch::default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::udp_video::{
        fragment::{fragment, FrameMeta},
        packet::{ArrayVec, PathClass},
    };

    fn frame(len: usize) -> (Vec<VideoHeader>, Arc<[u8]>, usize) {
        let bytes: Vec<u8> = (0..len).map(|i| (i * 7) as u8).collect();
        let p = PathClass::WanV4.max_fragment_payload();
        let headers = fragment(
            &bytes,
            FrameMeta {
                frame_id: 5,
                ..Default::default()
            },
            p,
        )
        .unwrap()
        .into_iter()
        .map(|(h, _)| h)
        .collect();
        (headers, bytes.into(), p)
    }

    fn nack(frame_id: u32, frag_count: u16, ranges: &[(u16, u16)]) -> Nack {
        Nack {
            display: 0,
            frame_id,
            frag_count,
            ranges: ArrayVec::try_from(ranges).unwrap(),
        }
    }

    #[test]
    fn b30_host_retx_single_resend_and_ranges() {
        let (headers, bytes, p) = frame(5000);
        let n = headers.len();
        let mut r = RetxRing::new(RETX_FRAMES, RETX_AGE).with_max_payload(p);
        let t0 = Instant::now();
        r.store(0, 5, headers.clone(), bytes.clone(), t0);
        let mut budget = usize::MAX;
        let got = r.take(&nack(5, n as u16, &[(1, 2)]), t0, &mut budget);
        assert_eq!(got.len(), 2);
        for (h, range) in &got {
            // The identical header, and the fragment's own bytes.
            assert_eq!(*h, headers[h.frag_index as usize]);
            let parts = fragment(&bytes, FrameMeta { frame_id: 5, ..Default::default() }, p).unwrap();
            assert_eq!(&bytes[range.clone()], parts[h.frag_index as usize].1);
        }
        // Each fragment at most once: a second NACK gets nothing, counted as dup.
        let again = r.take_within(&nack(5, n as u16, &[(0, 3)]), t0, RETX_AGE, &mut budget);
        assert_eq!(again.parts.len(), 1);
        assert_eq!(again.parts[0].0.frag_index, 0);
        assert_eq!(again.dup, 2);
        // The whole frame: only what was not resent yet, the last fragment short.
        let rest = r.take(&nack(5, 0, &[]), t0, &mut budget);
        assert_eq!(rest.len(), n - 3);
        assert_eq!(rest.last().unwrap().1.end, 5000);
        // A wrong fragment count or an unknown frame: nothing.
        let mut r2 = RetxRing::new(RETX_FRAMES, RETX_AGE).with_max_payload(p);
        r2.store(0, 5, headers, bytes, t0);
        assert!(r2.take_within(&nack(5, n as u16 + 1, &[(0, 1)]), t0, RETX_AGE, &mut budget).missing);
        assert!(r2.take_within(&nack(6, 0, &[]), t0, RETX_AGE, &mut budget).missing);
    }

    #[test]
    fn b30_host_retx_budget_and_late_drop() {
        let (headers, bytes, p) = frame(20_000);
        let n = headers.len();
        let mut r = RetxRing::new(RETX_FRAMES, RETX_AGE).with_max_payload(p);
        let t0 = Instant::now();
        r.store(0, 5, headers, bytes, t0);
        // Room for two full fragments only.
        let mut budget = 2 * (p + VIDEO_OVERHEAD) + 10;
        let t = r.take_within(&nack(5, 0, &[]), t0, RETX_AGE, &mut budget);
        assert_eq!(t.parts.len(), 2);
        assert_eq!(t.over_budget as usize, n - 2);
        assert_eq!(budget, 10);
        // Too old for the deadline: dropped and counted, nothing marked resent.
        let late = t0 + Duration::from_millis(100);
        let mut budget = usize::MAX;
        let t = r.take_within(&nack(5, 0, &[]), late, Duration::from_millis(90), &mut budget);
        assert!(t.late && t.parts.is_empty());
        assert_eq!(r.take_within(&nack(5, 0, &[]), late, RETX_AGE, &mut budget).parts.len(), n - 2);
        // Past the ring's own age the frame is evicted on the next store.
        let (h2, b2, _) = frame(100);
        r.store(0, 6, h2, b2, t0 + RETX_AGE + Duration::from_millis(1));
        assert_eq!(r.len(), 1);

        // The budget: 10 % of the target per second, one second banked at most.
        let mut b = RetxBudget::default();
        assert_eq!(b.available(8000, t0), 100_000);
        b.settle(0);
        assert_eq!(b.available(8000, t0 + Duration::from_millis(500)), 50_000);
        b.settle(50_000);
        assert_eq!(b.available(8000, t0 + Duration::from_secs(5)), 100_000);
    }

    #[test]
    fn b30_host_retx_ring_bounds_and_latch() {
        let t0 = Instant::now();
        let mut r = RetxRing::new(RETX_FRAMES, RETX_AGE).with_max_payload(1000);
        for id in 0..(RETX_FRAMES as u32 + 10) {
            r.store(0, id, vec![VideoHeader::default()], Arc::from(&[1u8][..]), t0);
            r.store(1, id, vec![VideoHeader::default()], Arc::from(&[1u8][..]), t0);
        }
        assert_eq!(r.len(), 2 * RETX_FRAMES);
        // A loss report after a resend counts once per frame.
        let mut budget = usize::MAX;
        assert_eq!(r.take(&nack(70, 0, &[]), t0, &mut budget).len(), 1);
        assert!(!r.lost_after_resend(0, 60, 69));
        assert!(r.lost_after_resend(0, 69, 72));
        assert!(!r.lost_after_resend(0, 69, 72));
        // Four lost retransmissions in 10 s: off for 30 s.
        let mut l = RetxLatch::default();
        let s = Duration::from_secs;
        let ms = Duration::from_millis;
        assert!(!l.on_lost(t0));
        assert!(!l.on_lost(t0 + s(1)));
        assert!(!l.on_lost(t0 + s(2)));
        // The first two are older than 10 s by now: four losses, but not within 10 s.
        assert!(!l.on_lost(t0 + ms(11_500)));
        assert!(!l.on_lost(t0 + ms(11_600)));
        assert!(!l.off(t0 + ms(11_600)));
        // 2 s, 11.5 s, 11.6 s, 11.7 s: four within 10 s.
        assert!(l.on_lost(t0 + ms(11_700)));
        assert!(l.off(t0 + s(12)) && l.off(t0 + ms(41_600)));
        assert!(!l.off(t0 + ms(41_700)));
        assert_eq!(l.fired, 1);
    }
}
