//! Intra-refresh waves (b23 GDR, host option `enable-nvenc-gdr`, docs/UDP-VIDEO.md "GDR").
//!
//! - When reference frame invalidation is too late, or a lane asks for a key frame, the host
//!   asks the NV SDK driver for a wave instead of an IDR, but only for viewers that said their
//!   decoder can resume on one (`UdpVideoFeedback.gdr_ok`). The encoder marks the wave's first
//!   and clean frames in `EncodedVideoFrame.gdr` (1, 2); a stock viewer sees plain P frames.
//! - Each lane flags `FLAG_GDR_START` / `FLAG_GDR_CLEAN` only on its own frames, and only for a
//!   wave that started after its viewer asked ([`LaneWaves`]): a wave someone else asked for
//!   while this viewer was fine, or one that started before its loss, repairs nothing for it.
//! - [`WaveBudget`]: 4 waves in 5 s per capture loop escalate to an IDR (then the lane's
//!   `KF_MAX` rule ends the lane on sustained loss).
//!
//! Platform-neutral logic; only Windows hosts with NVIDIA HEVC ever start a wave.

use base::message_proto::{video_frame, VideoFrame};
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

use super::packet::{FLAG_GDR_CLEAN, FLAG_GDR_START};

/// `EncodedVideoFrame.gdr` of a wave's first frame.
pub const MARK_START: u32 = 1;
/// `EncodedVideoFrame.gdr` of a wave's clean frame.
pub const MARK_CLEAN: u32 = 2;

/// Waves per `BUDGET_WINDOW` a capture loop starts before it forces an IDR instead.
pub const BUDGET_MAX: usize = 4;
pub const BUDGET_WINDOW: Duration = Duration::from_secs(5);

/// Features.gdr this host advertises: the wave length in frames, 0 when it never repairs with
/// waves (option off, not Windows).
pub fn advertised_frames() -> u32 {
    if cfg!(windows) {
        scrap::codec::nvenc_gdr_frames().max(0) as u32
    } else {
        0
    }
}

/// The wave mark of a video frame (the largest of its encoded frames'), 0 for none.
pub fn mark_of(vf: &VideoFrame) -> u32 {
    use video_frame::Union::*;
    match vf.union.as_ref() {
        Some(Vp8s(f)) | Some(Vp9s(f)) | Some(Av1s(f)) | Some(H264s(f)) | Some(H265s(f)) => {
            f.frames.iter().map(|e| e.gdr).max().unwrap_or(0)
        }
        _ => 0,
    }
}

/// Per capture loop: the waves it started recently.
#[derive(Default)]
pub struct WaveBudget {
    started: VecDeque<Instant>,
}

impl WaveBudget {
    /// A wave may start now (and is counted); false: `BUDGET_MAX` waves already started within
    /// `BUDGET_WINDOW`, force an IDR instead.
    pub fn take(&mut self, now: Instant) -> bool {
        while let Some(t) = self.started.front() {
            if now.saturating_duration_since(*t) >= BUDGET_WINDOW {
                self.started.pop_front();
            } else {
                break;
            }
        }
        if self.started.len() >= BUDGET_MAX {
            return false;
        }
        self.started.push_back(now);
        true
    }

    /// The wave just taken did not start (the encoder has none): it does not count.
    pub fn refund(&mut self) {
        self.started.pop_back();
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Wait {
    /// The viewer asked with gdr_ok; the next wave start of the display covers its loss.
    Asked,
    /// The wave's first frame went to this lane flagged; its clean frame ends the wait.
    InWave,
}

/// Per live lane: displays whose viewer waits for a wave.
#[derive(Default)]
pub struct LaneWaves {
    waits: Vec<(u8, Wait)>,
}

impl LaneWaves {
    /// The viewer lost frames of `display` and takes a wave. A wave already running for it
    /// does not cover the new loss: the next start does (the encoder restarts the wave when it
    /// is asked again).
    pub fn ask(&mut self, display: u8) {
        match self.waits.iter_mut().find(|(d, _)| *d == display) {
            Some((_, w)) => *w = Wait::Asked,
            None => self.waits.push((display, Wait::Asked)),
        }
    }

    pub fn waiting(&self, display: u8) -> bool {
        self.waits.iter().any(|(d, _)| *d == display)
    }

    /// The flags for a frame of `display` with wave `mark` (`key`: an IDR, which ends every
    /// wait). Frames routed after `ask` are newer than everything the viewer lost, so a start
    /// seen while asked always covers the loss.
    pub fn route(&mut self, display: u8, mark: u32, key: bool) -> u8 {
        let Some(i) = self.waits.iter().position(|(d, _)| *d == display) else {
            return 0;
        };
        if key {
            self.waits.swap_remove(i);
            return 0;
        }
        match (self.waits[i].1, mark) {
            (_, MARK_START) => {
                self.waits[i].1 = Wait::InWave;
                FLAG_GDR_START
            }
            (Wait::InWave, MARK_CLEAN) => {
                self.waits.swap_remove(i);
                FLAG_GDR_CLEAN
            }
            _ => 0,
        }
    }

    /// A flagged frame was not sent: a start goes back to asked, a clean frame to in-wave (the
    /// viewer then times out into an IDR request).
    pub fn restore(&mut self, display: u8, flags: u8) {
        if flags & FLAG_GDR_START != 0 {
            self.ask(display);
        } else if flags & FLAG_GDR_CLEAN != 0 && !self.waiting(display) {
            self.waits.push((display, Wait::InWave));
        }
    }

    /// The wait ended another way (a recovery point for this viewer).
    pub fn clear(&mut self, display: u8) {
        self.waits.retain(|(d, _)| *d != display);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn budget_escalates_the_fifth_wave_in_five_seconds() {
        let t0 = Instant::now();
        let mut b = WaveBudget::default();
        for i in 0..BUDGET_MAX {
            assert!(b.take(t0 + Duration::from_millis(100 * i as u64)));
        }
        assert!(!b.take(t0 + Duration::from_millis(900)));
        // The first wave leaves the window: one more may start.
        assert!(b.take(t0 + BUDGET_WINDOW));
        assert!(!b.take(t0 + BUDGET_WINDOW + Duration::from_millis(1)));
        // An encoder without waves never spends the budget.
        let mut b = WaveBudget::default();
        for _ in 0..2 * BUDGET_MAX {
            assert!(b.take(t0));
            b.refund();
        }
    }

    #[test]
    fn routing_is_per_lane() {
        // Lane A asked for a wave, lane B did not: only A's frames carry the flags.
        let (mut a, mut b) = (LaneWaves::default(), LaneWaves::default());
        a.ask(0);
        let frames = [0, MARK_START, 0, 0, MARK_CLEAN, 0];
        let fa: Vec<u8> = frames.iter().map(|m| a.route(0, *m, false)).collect();
        let fb: Vec<u8> = frames.iter().map(|m| b.route(0, *m, false)).collect();
        assert_eq!(fa, vec![0, FLAG_GDR_START, 0, 0, FLAG_GDR_CLEAN, 0]);
        assert_eq!(fb, vec![0; 6]);
        assert!(!a.waiting(0));
    }

    #[test]
    fn a_wave_started_before_the_request_does_not_count() {
        // B lost a frame in the middle of A's wave: A's clean frame is not B's, the next start
        // is.
        let (mut a, mut b) = (LaneWaves::default(), LaneWaves::default());
        a.ask(0);
        assert_eq!(a.route(0, MARK_START, false), FLAG_GDR_START);
        b.ask(0);
        assert_eq!(a.route(0, MARK_CLEAN, false), FLAG_GDR_CLEAN);
        assert_eq!(b.route(0, MARK_CLEAN, false), 0);
        assert_eq!(b.route(0, MARK_START, false), FLAG_GDR_START);
        assert_eq!(b.route(0, MARK_CLEAN, false), FLAG_GDR_CLEAN);
    }

    #[test]
    fn a_key_frame_ends_the_wait_and_a_restart_flags_again() {
        let mut a = LaneWaves::default();
        a.ask(1);
        assert_eq!(a.route(1, MARK_START, false), FLAG_GDR_START);
        // The encoder restarted the wave (RFI or reconfigure inside it).
        assert_eq!(a.route(1, MARK_START, false), FLAG_GDR_START);
        assert_eq!(a.route(1, 0, true), 0);
        assert!(!a.waiting(1));
        assert_eq!(a.route(1, MARK_CLEAN, false), 0);
        // Displays are separate.
        a.ask(0);
        assert_eq!(a.route(1, MARK_START, false), 0);
        assert_eq!(a.route(0, MARK_START, false), FLAG_GDR_START);
    }

    #[test]
    fn an_unsent_start_is_asked_again() {
        let mut a = LaneWaves::default();
        a.ask(0);
        let f = a.route(0, MARK_START, false);
        a.restore(0, f);
        assert_eq!(a.route(0, MARK_CLEAN, false), 0);
        assert_eq!(a.route(0, MARK_START, false), FLAG_GDR_START);
    }
}
