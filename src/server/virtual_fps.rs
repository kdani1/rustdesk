//! Roadmap M7, Windows hosts only: the frame rate the capture loop hands to an nvenc encoder
//! that runs with a virtual framerate (`nvenc-nominal-fps` > 0, `EncoderApi::set_fps`).
//!
//! The encoder was opened at a fixed nominal frame rate and NVENC's CBR budgets bitrate /
//! frame rate per frame, so the real bitrate is the QoS bitrate only when the encoder's bitrate
//! is rescaled to the frame rate actually encoded. This picks that frame rate:
//! - default: the QoS fps cap (exact under full motion; a sparse desktop gets fewer bits per
//!   frame than today),
//! - `nvenc-fps-from-send-rate=Y`: the frames encoded in the last second, kept between half the
//!   cap and the cap. Rises at once, falls only after two windows in a row, and ignores changes
//!   under 10 %, so a typing burst does not reconfigure the encoder every second.
//!
//! Pure state, no I/O: `check_qos` applies the result after it released the `VIDEO_QOS` lock.
//! See docs/LATENCY-METRICS.md.

// A lower measured frame rate is applied only after this many windows in a row.
const FALL_WINDOWS: u8 = 2;
/// b30 `v`: on internet lanes the bitrate scale (cap / applied frame rate) stays at or under
/// this, i.e. the applied frame rate at or above cap / 1.2.
#[cfg_attr(not(test), allow(dead_code))] // the floor uses it as cap * 5 / 6
pub(super) const SCALE_CAP: f64 = 1.2;

pub(super) struct VirtualFps {
    from_send_rate: bool,
    // The frame rate the encoder's bitrate is scaled for now (0: not applied yet).
    applied: u32,
    // Consecutive windows whose target was below `applied`.
    falling: u8,
    // b30 `v`: the scale cap is in effect (an internet viewer with the flag).
    scale_cap: bool,
}

impl VirtualFps {
    pub(super) fn new(from_send_rate: bool) -> Self {
        Self {
            from_send_rate,
            applied: 0,
            falling: 0,
            scale_cap: false,
        }
    }

    /// b30 `v`: cap the scale at `SCALE_CAP` (true while an internet viewer has the flag); read
    /// at the next `next`. Returns whether it changed.
    pub(super) fn set_scale_cap(&mut self, on: bool) -> bool {
        std::mem::replace(&mut self.scale_cap, on) != on
    }

    // The lowest frame rate applied for `cap`: half of it; b30 `v`: cap / 1.2, rounded up.
    fn floor(&self, cap: u32) -> u32 {
        let half = ((cap + 1) / 2).max(1);
        if self.scale_cap {
            // cap / 1.2 = cap * 5 / 6, rounded up (integers: no float rounding at 60 / 1.2).
            half.max(((cap * 5 + 5) / 6).min(cap))
        } else {
            half
        }
    }

    /// The frame rate the encoder runs at now.
    pub(super) fn applied(&self) -> u32 {
        self.applied
    }

    /// Called on every `check_qos`: `cap` is the QoS fps cap, `measured` the frames encoded per
    /// second over the window that just ended (`Some` about once per second). Returns the frame
    /// rate to apply now, when it differs from the applied one; the caller reports back with
    /// `on_applied`.
    pub(super) fn next(&mut self, cap: u32, measured: Option<f64>) -> Option<u32> {
        let cap = cap.max(1);
        if !self.from_send_rate {
            return (self.applied != cap).then_some(cap);
        }
        let floor = self.floor(cap);
        if self.applied == 0 {
            // Until the first window: the cap, as without the send rate.
            return Some(cap);
        }
        if self.applied > cap || self.applied < floor {
            // The cap moved: back inside the range at once.
            self.falling = 0;
            return Some(self.applied.clamp(floor, cap));
        }
        let Some(measured) = measured else {
            return None;
        };
        let target = (measured.round().max(0.0) as u32).clamp(floor, cap);
        if target >= self.applied {
            self.falling = 0;
            if target > self.applied && (target == cap || significant(self.applied, target)) {
                return Some(target);
            }
            return None;
        }
        if !significant(self.applied, target) {
            self.falling = 0;
            return None;
        }
        self.falling += 1;
        if self.falling >= FALL_WINDOWS {
            self.falling = 0;
            return Some(target);
        }
        None
    }

    /// The encoder took `fps`.
    pub(super) fn on_applied(&mut self, fps: u32) {
        self.applied = fps;
    }
}

// A change of at least 10 % of the applied frame rate (and at least 2 fps).
fn significant(applied: u32, target: u32) -> bool {
    let d = applied.abs_diff(target);
    d >= 2 && d * 10 >= applied
}

#[cfg(test)]
mod tests {
    use super::*;

    fn apply(v: &mut VirtualFps, cap: u32, measured: Option<f64>) -> Option<u32> {
        let r = v.next(cap, measured);
        if let Some(fps) = r {
            v.on_applied(fps);
        }
        r
    }

    #[test]
    fn latency_virtual_fps_cap_mode_follows_cap() {
        let mut v = VirtualFps::new(false);
        assert_eq!(apply(&mut v, 60, None), Some(60));
        assert_eq!(apply(&mut v, 60, Some(12.0)), None);
        assert_eq!(apply(&mut v, 27, None), Some(27));
        assert_eq!(apply(&mut v, 27, Some(27.0)), None);
        assert_eq!(v.applied(), 27);
    }

    #[test]
    fn latency_virtual_fps_send_rate_rises_at_once_falls_after_two_windows() {
        let mut v = VirtualFps::new(true);
        assert_eq!(apply(&mut v, 60, None), Some(60));
        // Sparse desktop: floor is half the cap.
        assert_eq!(apply(&mut v, 60, Some(5.0)), None);
        assert_eq!(apply(&mut v, 60, Some(4.0)), Some(30));
        assert_eq!(apply(&mut v, 60, None), None);
        // Motion: up in one window.
        assert_eq!(apply(&mut v, 60, Some(58.6)), Some(59));
        // Small wobble is ignored.
        assert_eq!(apply(&mut v, 60, Some(55.0)), None);
        assert_eq!(apply(&mut v, 60, Some(56.0)), None);
        // Up to the cap always applies.
        assert_eq!(apply(&mut v, 60, Some(61.0)), Some(60));
        // A single low window does not fall.
        assert_eq!(apply(&mut v, 60, Some(40.0)), None);
        assert_eq!(apply(&mut v, 60, Some(60.0)), None);
        assert_eq!(apply(&mut v, 60, Some(40.0)), None);
        assert_eq!(v.applied(), 60);
    }

    #[test]
    fn latency_virtual_fps_send_rate_follows_cap_changes() {
        let mut v = VirtualFps::new(true);
        assert_eq!(apply(&mut v, 60, None), Some(60));
        // The viewer's auto-fps lowers the cap: at once, without a window.
        assert_eq!(apply(&mut v, 20, None), Some(20));
        assert_eq!(apply(&mut v, 20, Some(20.0)), None);
        // The cap rises: the applied rate is now below the floor.
        assert_eq!(apply(&mut v, 60, None), Some(30));
        assert_eq!(apply(&mut v, 60, Some(60.0)), Some(60));
        assert_eq!(apply(&mut v, 1, None), Some(1));
    }

    #[test]
    fn b30_vfps_scale_capped_at_1_2() {
        assert!((SCALE_CAP - 1.2).abs() < 1e-9);
        let mut v = VirtualFps::new(true);
        v.set_scale_cap(true);
        assert_eq!(apply(&mut v, 60, None), Some(60));
        // A sparse desktop: 50 fps at least (scale 60 / 50 = 1.2), not 30.
        assert_eq!(apply(&mut v, 60, Some(5.0)), None);
        assert_eq!(apply(&mut v, 60, Some(4.0)), Some(50));
        assert_eq!(apply(&mut v, 60, Some(4.0)), None);
        assert!(60.0 / v.applied() as f64 <= SCALE_CAP + 1e-9);
        // Other caps round up: 30 -> 25, 59 -> 50, 1 -> 1.
        for (cap, floor) in [(30, 25), (59, 50), (1, 1), (2, 2)] {
            let mut v = VirtualFps::new(true);
            v.set_scale_cap(true);
            apply(&mut v, cap, None);
            apply(&mut v, cap, Some(0.0));
            apply(&mut v, cap, Some(0.0));
            assert_eq!(v.applied(), floor, "cap {cap}");
            assert!(cap as f64 / v.applied() as f64 <= SCALE_CAP + 1e-9);
        }
        // Turned on while below the capped floor: back inside at once; off: half the cap.
        let mut v = VirtualFps::new(true);
        apply(&mut v, 60, None);
        apply(&mut v, 60, Some(4.0));
        assert_eq!(apply(&mut v, 60, Some(4.0)), Some(30));
        v.set_scale_cap(true);
        assert_eq!(apply(&mut v, 60, None), Some(50));
        v.set_scale_cap(false);
        assert_eq!(apply(&mut v, 60, Some(4.0)), None);
        assert_eq!(apply(&mut v, 60, Some(4.0)), Some(30));
    }

    #[test]
    fn b30_vfps_cap_mode_unchanged() {
        // Without the send rate the encoder runs at the cap: scale 1, nothing to cap.
        let mut v = VirtualFps::new(false);
        v.set_scale_cap(true);
        assert_eq!(apply(&mut v, 60, None), Some(60));
        assert_eq!(apply(&mut v, 60, Some(5.0)), None);
        assert_eq!(v.applied(), 60);
    }
}
