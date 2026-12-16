//! Viewer side of intra-refresh waves (b23 GDR, docs/UDP-VIDEO.md "GDR"): one display's hidden
//! state, shared by the io_loop (which accepts a wave's first frame as an entry point after a
//! loss) and the decode thread (which decodes the wave without showing it, and shows again at the
//! clean frame).
//!
//! - Hidden from the entry until the clean frame (`EncodedVideoFrame.gdr` 2) or a key frame; the
//!   last good picture stays on screen. A new wave start while hidden restarts the wait.
//! - A decode error while hidden neither refreshes the stream nor counts towards the decoder's
//!   fail counter: the first asks for one new wave (on a lane), the next one for a key frame. A
//!   missing reference (HEVC "could not find ref with POC") is expected there and tolerated.
//! - No clean frame within N frames + RTT + 100 ms: a key frame is asked for (once).
//!
//! Windows viewers only (D3D11VA/FFmpeg keep decoding over missing references); the Quest's
//! MediaCodec is untested, so it never asks for or enters a wave.

use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex,
    },
    time::{Duration, Instant},
};

/// Frame interval the timeout assumes (30 fps, so a lower rate is not cut short).
const FRAME: Duration = Duration::from_millis(34);
/// The RTT allowance of the timeout: the viewer has no running RTT at the decoder.
const RTT: Duration = Duration::from_millis(150);
const SLACK: Duration = Duration::from_millis(100);

/// Whether this viewer takes waves (sets `gdr_ok`, enters at a wave start).
pub fn viewer_supported() -> bool {
    cfg!(windows)
}

/// The timeout of a wave of `frames` frames.
pub fn timeout(frames: u32) -> Duration {
    FRAME * frames.max(1) + RTT + SLACK
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Show {
    /// Not in a wave: the usual rules.
    Normal,
    /// Decode, do not show.
    Hide,
    /// Hidden, and the wave timed out: ask for a key frame (once), keep hiding.
    HideAskKey,
    /// The wave ended (clean frame, or a key frame): show this frame.
    Shown { fix: Duration, clean: bool },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OnError {
    /// Not hidden: the usual handling (refresh, fail counter).
    NotGdr,
    /// Hidden: nothing to do.
    Tolerated,
    /// Hidden, first error: one new wave is asked for (`take_wave_wanted`).
    Wave,
    /// Hidden: ask for a key frame.
    Key,
}

#[derive(Clone, Copy, Debug)]
struct Hidden {
    since: Instant,
    deadline: Instant,
    frames: u32,
    lane: bool,
    errors: u8,
    key_asked: bool,
}

#[derive(Default)]
pub struct GdrView {
    hidden: AtomicBool,
    wave_wanted: AtomicBool,
    st: Mutex<Option<Hidden>>,
}

impl GdrView {
    /// A wave's first frame is accepted as the entry point after a loss (`lane`: on the UDP
    /// lane, where a new wave can be asked for).
    pub fn enter(&self, now: Instant, frames: u32, lane: bool) {
        if let Ok(mut st) = self.st.lock() {
            let since = st.map_or(now, |h| h.since);
            *st = Some(Hidden {
                since,
                deadline: now + timeout(frames),
                frames,
                lane,
                errors: 0,
                key_asked: st.map_or(false, |h| h.key_asked),
            });
            self.hidden.store(true, Ordering::Relaxed);
        }
    }

    pub fn hidden(&self) -> bool {
        self.hidden.load(Ordering::Relaxed)
    }

    /// The decode thread takes a frame with wave `mark` (`key`: a key frame).
    pub fn on_frame(&self, mark: u32, key: bool, now: Instant) -> Show {
        if !self.hidden() {
            return Show::Normal;
        }
        let Ok(mut st) = self.st.lock() else {
            return Show::Normal;
        };
        let Some(h) = st.as_mut() else {
            self.hidden.store(false, Ordering::Relaxed);
            return Show::Normal;
        };
        if key || mark == crate::udp_video::gdr::MARK_CLEAN {
            let fix = now.saturating_duration_since(h.since);
            *st = None;
            self.hidden.store(false, Ordering::Relaxed);
            return Show::Shown { fix, clean: !key };
        }
        if mark == crate::udp_video::gdr::MARK_START {
            // The encoder restarted the wave (RFI or a reconfigure inside it, a new request).
            h.deadline = now + timeout(h.frames);
            return Show::Hide;
        }
        if now >= h.deadline && !h.key_asked {
            h.key_asked = true;
            return Show::HideAskKey;
        }
        Show::Hide
    }

    /// A decode error (`missing_ref`: HEVC "could not find ref with POC", the frame was decoded
    /// over a reference it lacks).
    pub fn on_error(&self, missing_ref: bool) -> OnError {
        if !self.hidden() {
            return OnError::NotGdr;
        }
        let Ok(mut st) = self.st.lock() else {
            return OnError::NotGdr;
        };
        let Some(h) = st.as_mut() else {
            return OnError::NotGdr;
        };
        if missing_ref {
            // Expected: the wave's first frames still list the lost frames among their
            // references (the encoder keeps several), and the wave repairs what used them.
            return OnError::Tolerated;
        }
        h.errors = h.errors.saturating_add(1);
        if h.errors == 1 && h.lane {
            self.wave_wanted.store(true, Ordering::Relaxed);
            return OnError::Wave;
        }
        if h.key_asked {
            return OnError::Tolerated;
        }
        h.key_asked = true;
        OnError::Key
    }

    /// A new wave was asked for by the decode thread (the io_loop sends the lane request).
    pub fn take_wave_wanted(&self) -> bool {
        self.wave_wanted.swap(false, Ordering::Relaxed)
    }

    /// The decoder was reset: the next key frame starts it, nothing is hidden.
    pub fn reset(&self) {
        if let Ok(mut st) = self.st.lock() {
            *st = None;
        }
        self.hidden.store(false, Ordering::Relaxed);
        self.wave_wanted.store(false, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::udp_video::gdr::{MARK_CLEAN, MARK_START};

    #[test]
    fn hidden_from_entry_to_clean() {
        let g = GdrView::default();
        let t0 = Instant::now();
        assert_eq!(g.on_frame(MARK_START, false, t0), Show::Normal);
        g.enter(t0, 8, true);
        assert_eq!(g.on_frame(MARK_START, false, t0), Show::Hide);
        assert_eq!(g.on_frame(0, false, t0 + FRAME), Show::Hide);
        let fix = FRAME * 8;
        assert_eq!(
            g.on_frame(MARK_CLEAN, false, t0 + fix),
            Show::Shown { fix, clean: true }
        );
        assert_eq!(g.on_frame(0, false, t0 + fix), Show::Normal);
        // A key frame ends it too.
        g.enter(t0, 8, false);
        assert!(matches!(g.on_frame(0, true, t0 + FRAME), Show::Shown { clean: false, .. }));
    }

    #[test]
    fn timeout_asks_for_a_key_frame_once() {
        let g = GdrView::default();
        let t0 = Instant::now();
        g.enter(t0, 8, true);
        let late = t0 + timeout(8);
        assert_eq!(g.on_frame(0, false, late), Show::HideAskKey);
        assert_eq!(g.on_frame(0, false, late + FRAME), Show::Hide);
        // A restart moves the deadline but a key frame was already asked for.
        assert_eq!(g.on_frame(MARK_START, false, late + FRAME), Show::Hide);
    }

    #[test]
    fn decode_errors_ask_for_a_wave_then_a_key_frame() {
        let g = GdrView::default();
        assert_eq!(g.on_error(false), OnError::NotGdr);
        assert_eq!(g.on_error(true), OnError::NotGdr);
        let t0 = Instant::now();
        g.enter(t0, 8, true);
        // Missing references are expected in a wave and do not count.
        assert_eq!(g.on_error(true), OnError::Tolerated);
        assert_eq!(g.on_error(true), OnError::Tolerated);
        assert!(!g.take_wave_wanted());
        assert_eq!(g.on_error(false), OnError::Wave);
        assert!(g.take_wave_wanted());
        assert!(!g.take_wave_wanted());
        assert_eq!(g.on_error(false), OnError::Key);
        assert_eq!(g.on_error(false), OnError::Tolerated);
        // On TCP no wave can be asked for: the first error asks for a key frame.
        g.reset();
        g.enter(t0, 8, false);
        assert_eq!(g.on_error(false), OnError::Key);
    }
}
