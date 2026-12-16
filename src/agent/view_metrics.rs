// Tier R measuring viewer (`rustdesk-agent view`): what the session reports, turned into the
// per-5 s JSONL window records (schema `rview-1`, harness/DESIGN.md 2.6).
//
// - Present: the agent has no Flutter present and no vsync. A frame counts as *released* when
//   the client core hands it to the UI callback (`on_rgba` / `on_texture`); it is mapped onto a
//   60 Hz grid exactly as the S1 simulator does (`sim/metrics.rs::present_tick`): the frame is
//   shown at ceil((r + 1 ms) / 16.667 ms) * 16.667 ms, a later release before that tick replaces
//   it (`replaced`). Gaps are measured between consecutive shown ticks.
//   The same model runs a second time on the Dell's real vblank grid (`present_vb`, 2026-12-05):
//   a thread waits on every vblank of the primary display (`D3DKMTWaitForVerticalBlankEvent`,
//   source "kmt") and fits period and anchor to the wake times (`VbFit`: Theil-Sen per second,
//   lower envelope, long-span period), re-anchoring the grid every second (`set_vblank`).
//   DWM's `DwmGetCompositionTimingInfo(NULL)` is only a fallback ("dwm") and a diagnostic: on
//   ALZAPC it returned a nominal extrapolation (0 ppm against QPC, period truncated to
//   16666.6 us), not the panel's timing. Both grids also record the
//   release phase (`phase_hist`: where release + 1 ms falls between the previous tick, 0, and its
//   tick, 1; collisions happen near 0 = 1) and the times of single empty ticks (`tick_gaps`,
//   gaps of [25, 34) ms). The synthetic grid's keys and numbers are unchanged.
// - Per frame (`take_frames`, written by view to `<tag>.frames.csv`, schema `rframe-1`): host pts,
//   when the video thread took the frame, decode start / end and the release, all us since t0,
//   with each grid's tick and whether the frame was shown there (the last release of a tick;
//   `FRAMES_HEADER`). The video thread passes its
//   part through `crate::client::RELEASE_META` (set around the UI callback, same thread).
// - Latency: the client core's per-display `LATENCY client` summary (quality status JSON, one
//   per 5 s window), parsed from its `line` (`total_to_ui(est)` p50/p95/max, fps, hw, codec).
// - Lane: the viewer's `UDPVIDEO viewer` lines (window kv maps and lane events), tapped from the
//   process logger (`view_log.rs`).
// Line formats are only read here, never changed.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};

/// The present grid (as `sim/metrics.rs`).
pub const VSYNC_US: f64 = 1_000_000.0 / 60.0;
pub const STUTTER_MS: f64 = 34.0;
/// Gap histogram edges in ms; one more bin above the last (inf).
pub const GAP_EDGES_MS: [f64; 16] = [
    0.0, 8.0, 17.0, 25.0, 34.0, 50.0, 67.0, 84.0, 100.0, 150.0, 200.0, 300.0, 500.0, 1000.0, 2000.0,
    5000.0,
];
pub const GAP_BINS: usize = GAP_EDGES_MS.len();
/// Gaps of at least this many ms are listed one by one (`long_gaps`), at most `LONG_GAPS_MAX`.
pub const LONG_GAP_MS: f64 = STUTTER_MS;
pub const LONG_GAPS_MAX: usize = 2000;
/// A release must come this long before a tick to be shown at it (as `present_tick`).
pub const MARGIN_US: f64 = 1000.0;
/// Bins of the release phase histogram over one grid period.
pub const PHASE_BINS: usize = 32;
/// The gap histogram bin of a single empty tick ([25, 34) ms: 33.3 ms at 60 Hz).
pub const ONE_TICK_BIN: usize = 3;
/// Single empty ticks listed one by one per run (`tick_gaps`), at most.
pub const TICK_GAPS_MAX: usize = 20_000;
/// A vblank sample older than this many periods is stale (DWM not composing): not used. DWM's
/// `qpcVBlank` is often the coming vblank, so up to 2 periods ahead is accepted.
pub const VB_STALE_PERIODS: f64 = 3.0;
/// A vblank grid whose anchor is older than this (the sampler stopped) is not used.
pub const VB_STALE_US: f64 = 3_000_000.0;
/// Per-frame rows kept between two drains, at most (a stuck drain cannot grow memory).
pub const FRAMES_MAX: usize = 20_000;
/// The per-frame file's header (schema `rframe-1`): times in us since t0, empty when unknown.
/// `*_shown` = 1: the frame on screen at its tick, i.e. the last release of that tick (a later
/// one of the same tick clears it; it carries the same `*_tick_us`), except when the two fall
/// on either side of a drain: then both rows say 1, and the frame on screen is the last row with
/// that `*_tick_us`.
pub const FRAMES_HEADER: &str = "display,pts_ms,taken_us,dec_start_us,dec_end_us,release_us,syn_tick_us,syn_shown,vb_tick_us,vb_shown";

/// The 60 Hz tick a release at `release_us` is shown at (identical to `sim/metrics.rs`).
pub fn present_tick(release_us: u64) -> u64 {
    let k = ((release_us as f64 + 1000.0) / VSYNC_US).ceil();
    (k * VSYNC_US) as u64
}

/// Phase of a release on the synthetic grid: where `release + MARGIN_US` falls in its tick
/// period, 0 = just after the previous tick, towards 1 = just before its own tick.
pub fn syn_phase(release_us: u64) -> f64 {
    let x = (release_us as f64 + MARGIN_US) / VSYNC_US;
    x - x.floor()
}

/// A present grid with ticks at `anchor_us + k * period_us` (us since t0).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Grid {
    pub anchor_us: f64,
    pub period_us: f64,
}

impl Grid {
    /// The tick a release at `us` is shown at (the first tick at or after `us + MARGIN_US`), and
    /// its phase (as `syn_phase`).
    pub fn place(&self, us: u64) -> (u64, f64) {
        let x = (us as f64 + MARGIN_US - self.anchor_us) / self.period_us;
        let tick = self.anchor_us + x.ceil() * self.period_us;
        (tick.max(0.0) as u64, x - x.floor())
    }
}

/// One sample of DWM's composition timing, converted to us since t0.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VbSample {
    /// The last vblank (`qpcVBlank`), us since t0.
    pub anchor_us: f64,
    /// `qpcRefreshPeriod`, us.
    pub period_us: f64,
    /// `rateRefresh` (nominal rate, numerator / denominator).
    pub rate_num: u32,
    pub rate_den: u32,
    /// How long before the sample the vblank was, us.
    pub age_us: f64,
    /// Where the sample came from: "kmt" (D3DKMTWaitForVerticalBlankEvent, the panel's real
    /// vblank) or "dwm" (DwmGetCompositionTimingInfo, which may be a nominal extrapolation:
    /// review 2026-12-05 found it exactly 0 ppm against QPC on ALZAPC).
    pub source: &'static str,
}

/// Reads DWM's composition timing now; None when DWM does not answer (not Windows, or no
/// composition). `t0` is the Tap's time base.
pub fn sample_vblank(t0: Instant) -> Option<VbSample> {
    #[cfg(windows)]
    {
        dwm::sample(t0)
    }
    #[cfg(not(windows))]
    {
        let _ = t0;
        None
    }
}

#[cfg(windows)]
mod dwm {
    use super::VbSample;
    use std::time::Instant;

    #[repr(C, packed(1))]
    #[derive(Clone, Copy, Default)]
    struct UnsignedRatio {
        num: u32,
        den: u32,
    }

    // DWM_TIMING_INFO (dwmapi.h, 1-byte packed), field for field as windows-rs 0.61 declares it.
    #[repr(C, packed(1))]
    #[derive(Clone, Copy, Default)]
    #[allow(non_snake_case)]
    struct DwmTimingInfo {
        cbSize: u32,
        rateRefresh: UnsignedRatio,
        qpcRefreshPeriod: u64,
        rateCompose: UnsignedRatio,
        qpcVBlank: u64,
        cRefresh: u64,
        cDXRefresh: u32,
        qpcCompose: u64,
        cFrame: u64,
        cDXPresent: u32,
        cRefreshFrame: u64,
        cFrameSubmitted: u64,
        cDXPresentSubmitted: u32,
        cFrameConfirmed: u64,
        cDXPresentConfirmed: u32,
        cRefreshConfirmed: u64,
        cDXRefreshConfirmed: u32,
        cFramesLate: u64,
        cFramesOutstanding: u32,
        cFrameDisplayed: u64,
        qpcFrameDisplayed: u64,
        cRefreshFrameDisplayed: u64,
        cFrameComplete: u64,
        qpcFrameComplete: u64,
        cFramePending: u64,
        qpcFramePending: u64,
        cFramesDisplayed: u64,
        cFramesComplete: u64,
        cFramesPending: u64,
        cFramesAvailable: u64,
        cFramesDropped: u64,
        cFramesMissed: u64,
        cRefreshNextDisplayed: u64,
        cRefreshNextPresented: u64,
        cRefreshesDisplayed: u64,
        cRefreshesPresented: u64,
        cRefreshStarted: u64,
        cPixelsReceived: u64,
        cPixelsDrawn: u64,
        cBuffersEmpty: u64,
    }

    #[link(name = "dwmapi")]
    extern "system" {
        fn DwmGetCompositionTimingInfo(hwnd: isize, info: *mut DwmTimingInfo) -> i32;
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn QueryPerformanceCounter(count: *mut i64) -> i32;
        fn QueryPerformanceFrequency(freq: *mut i64) -> i32;
    }

    pub(super) const TIMING_INFO_SIZE: usize = std::mem::size_of::<DwmTimingInfo>();

    pub(super) fn sample(t0: Instant) -> Option<VbSample> {
        let mut info = DwmTimingInfo {
            cbSize: TIMING_INFO_SIZE as u32,
            ..Default::default()
        };
        // hwnd NULL: the composition timing of the whole desktop (Windows 8.1+ requires NULL).
        let hr = unsafe { DwmGetCompositionTimingInfo(0, &mut info) };
        // QPC and Instant read back to back: std's Instant is QPC on Windows, so this pairs the
        // two time bases to well under a microsecond.
        let now_i = Instant::now();
        let (mut q, mut f) = (0i64, 0i64);
        let ok = unsafe { QueryPerformanceCounter(&mut q) != 0 && QueryPerformanceFrequency(&mut f) != 0 };
        if hr < 0 || !ok || f <= 0 {
            return None;
        }
        let (vb, per) = (info.qpcVBlank, info.qpcRefreshPeriod);
        let rate = info.rateRefresh;
        if vb == 0 || per == 0 {
            return None;
        }
        let to_us = |ticks: f64| ticks * 1e6 / f as f64;
        let now_us = now_i.saturating_duration_since(t0).as_secs_f64() * 1e6;
        let age_us = to_us(q as f64 - vb as f64);
        Some(VbSample {
            anchor_us: now_us - age_us,
            period_us: to_us(per as f64),
            rate_num: rate.num,
            rate_den: rate.den,
            age_us,
            source: "dwm",
        })
    }
}

/// Turns the wake-up times of a vblank wait (us since t0; each one a vblank plus a wake delay
/// of tens of us, sometimes ms, and some vblanks missed) into a grid: every second the lower
/// envelope of that second's times (the vblank itself) projected onto its latest vblank, and a
/// period fitted over the whole span since the first anchor (sub-ppm after a few minutes).
#[derive(Default)]
pub struct VbFit {
    buf: Vec<f64>,
    period: Option<f64>,
    a0: Option<f64>,
    /// Times the long-span fit restarted: a step of more than 300 ppm in a second's own period,
    /// or 3 seconds in a row whose anchor is off the long-span prediction.
    pub restarts: u64,
    /// Seconds in a row whose anchor was more than `VB_JUMP_US` off the prediction.
    miss: u32,
    /// Seconds not used because their anchor was off the prediction (over the run).
    pub rejected: u64,
}

/// A second whose envelope anchor is further than this from the long-span prediction is not
/// used (a tick numbering upset by late wake-ups, or the panel's phase moved); 3 in a row restart.
const VB_JUMP_US: f64 = 500.0;
/// More wake-ups than this in one second are not vblanks (a wait that does not block).
const VB_MAX_PER_SEC: usize = 600;

impl VbFit {
    /// A wake-up time; Some((anchor_us, period_us)) once a second.
    pub fn push(&mut self, t: f64) -> Option<(f64, f64)> {
        self.buf.push(t);
        if self.buf.len() < 20 || t - self.buf[0] < 1_000_000.0 {
            if self.buf.len() > 10_000 {
                self.buf.clear(); // waits returning without blocking: no grid
            }
            return None;
        }
        let buf = std::mem::take(&mut self.buf);
        if buf.len() > VB_MAX_PER_SEC {
            return None;
        }
        let sort = |v: &mut Vec<f64>| v.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let p0 = match self.period {
            Some(p) => p,
            None => {
                let mut d: Vec<f64> = buf.windows(2).map(|w| w[1] - w[0]).filter(|d| *d > 2_000.0 && *d < 100_000.0).collect();
                if d.len() < 10 {
                    return None;
                }
                sort(&mut d);
                d[d.len() / 2]
            }
        };
        if !(2_000.0..100_000.0).contains(&p0) {
            self.period = None;
            self.a0 = None;
            return None;
        }
        // Reference at the typical wake-up: the circular median of the phases relative to the
        // first wake-up, cut at the largest gap, so a first (or any) wake-up about half a period
        // late cannot split the typical cluster across the wrap. Only r mod p0 matters.
        let mut o: Vec<f64> = buf.iter().map(|x| (x - buf[0]).rem_euclid(p0)).collect();
        sort(&mut o);
        let n_o = o.len();
        let (mut gi, mut gmax) = (0usize, o[0] + p0 - o[n_o - 1]);
        for i in 1..n_o {
            if o[i] - o[i - 1] > gmax {
                gmax = o[i] - o[i - 1];
                gi = i;
            }
        }
        let j = (gi + n_o / 2) % n_o;
        let r = buf[0] + if j < gi { o[j] + p0 } else { o[j] };
        // Tick numbers: a wake-up is never before its vblank, so up to a quarter period before
        // the typical one and up to three quarters after it belong to the same vblank (a wake-up
        // more than half a period late must not count as an early one of the next vblank).
        let k: Vec<f64> = buf.iter().map(|x| ((x - r) / p0 + 0.25).floor()).collect();
        // This second's own period: the median of the pairwise slopes of points at least 20
        // vblanks apart (robust to late wake-ups); the lower envelope of the residuals is the
        // vblank itself.
        let mut sl: Vec<f64> = Vec::new();
        for i in 0..buf.len() {
            for j in (i + 1)..buf.len() {
                if k[j] - k[i] >= 20.0 {
                    sl.push((buf[j] - buf[i]) / (k[j] - k[i]));
                }
            }
        }
        if sl.len() < 10 {
            return None;
        }
        sort(&mut sl);
        let p_buf = sl[sl.len() / 2];
        if !(2_000.0..100_000.0).contains(&p_buf) {
            return None;
        }
        // A step in the rate (a mode change) restarts the long-span fit.
        if let Some(p) = self.period {
            if (p_buf / p - 1.0).abs() > 3e-4 {
                // This second may mix both rates: the next clean second seeds the new fit.
                self.period = None;
                self.a0 = None;
                self.miss = 0;
                self.restarts += 1;
                return None;
            }
        }
        let p = self.period.unwrap_or(p_buf);
        let a = r + buf.iter().zip(&k).map(|(x, k)| x - r - k * p).fold(f64::INFINITY, f64::min);
        match self.a0 {
            None => {
                self.a0 = Some(a);
                self.period = Some(p_buf);
            }
            Some(a0) => {
                let n = ((a - a0) / p).round();
                if n >= 30.0 {
                    // A second whose anchor is off the prediction is not used (nor published);
                    // three in a row mean the grid itself moved: restart.
                    if (a - (a0 + n * p)).abs() > VB_JUMP_US {
                        self.miss += 1;
                        self.rejected += 1;
                        if self.miss >= 3 {
                            self.period = None;
                            self.a0 = None;
                            self.miss = 0;
                            self.restarts += 1;
                        }
                        return None;
                    }
                    self.miss = 0;
                    self.period = Some((a - a0) / n);
                }
            }
        }
        let p = self.period.unwrap_or(p_buf);
        let k_last = k.last().copied().unwrap_or(0.0);
        Some((a + k_last * p, p))
    }
}

/// What the vblank thread does with one wait that returned success.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum WaitStep {
    /// A vblank: feed it to the fit.
    Use,
    /// A short wait: skip it and wait again at once (a real panel then blocks for a period).
    Skip,
    /// The 10th short wait in a row: the wait does not block (no panel): drop the grid.
    Drop,
    /// Still not blocking: sleep a second before the next try.
    Backoff,
}

/// Tells a vblank from a wait that does not block (a sleeping monitor's wait returns at once,
/// as Chromium's VSyncThreadWin handles). A single short wait is normal: the thread was late and
/// called the wait just before a vblank; the next wait, made at once, then blocks for about a
/// period. Waiting again at once (no sleep) keeps that from chaining at any panel rate below
/// about 1 kHz. A wait of 1 ms or more is a vblank.
#[derive(Default)]
pub struct WaitGuard {
    short_run: u32,
}

impl WaitGuard {
    pub fn step(&mut self, waited_us: f64) -> WaitStep {
        if waited_us >= 1_000.0 {
            self.short_run = 0;
            return WaitStep::Use;
        }
        self.short_run += 1;
        match self.short_run {
            n if n < 10 => WaitStep::Skip,
            10 => WaitStep::Drop,
            _ => WaitStep::Backoff,
        }
    }
}

/// The panel's real vblank: `D3DKMTWaitForVerticalBlankEvent` on the primary display's adapter
/// (gdi32, loaded at run time as `platform/windows_gpu_priority.rs` does).
#[cfg(windows)]
pub mod kmt {
    use std::ffi::c_void;
    use winapi::um::libloaderapi::{GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32};
    use winapi::um::winuser::{GetDC, ReleaseDC};

    #[repr(C)]
    struct OpenFromHdc {
        hdc: *mut c_void,
        h_adapter: u32,
        luid_low: u32,
        luid_high: i32,
        vidpn_source_id: u32,
    }
    #[repr(C)]
    struct WaitVblank {
        h_adapter: u32,
        h_device: u32,
        vidpn_source_id: u32,
    }
    #[repr(C)]
    struct CloseAdapter {
        h_adapter: u32,
    }
    type OpenFn = unsafe extern "system" fn(*mut OpenFromHdc) -> i32;
    type WaitFn = unsafe extern "system" fn(*const WaitVblank) -> i32;
    type CloseFn = unsafe extern "system" fn(*const CloseAdapter) -> i32;

    unsafe fn sym(name: &'static [u8]) -> Option<*mut c_void> {
        let wide: Vec<u16> = "gdi32.dll".encode_utf16().chain(std::iter::once(0)).collect();
        let m = LoadLibraryExW(wide.as_ptr(), std::ptr::null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32);
        if m.is_null() {
            return None;
        }
        let f = GetProcAddress(m, name.as_ptr() as _);
        (!f.is_null()).then_some(f as *mut c_void)
    }

    pub struct Vblank {
        wait: WaitFn,
        close: CloseFn,
        h_adapter: u32,
        vidpn_source_id: u32,
    }

    // The adapter handle is a plain kernel handle value, usable from any thread.
    unsafe impl Send for Vblank {}

    impl Vblank {
        /// The primary display's adapter and video present source; None when unavailable.
        pub fn open() -> Option<Self> {
            unsafe {
                let open: OpenFn = std::mem::transmute(sym(b"D3DKMTOpenAdapterFromHdc\0")?);
                let wait: WaitFn = std::mem::transmute(sym(b"D3DKMTWaitForVerticalBlankEvent\0")?);
                let close: CloseFn = std::mem::transmute(sym(b"D3DKMTCloseAdapter\0")?);
                let hdc = GetDC(std::ptr::null_mut());
                if hdc.is_null() {
                    return None;
                }
                let mut o = OpenFromHdc {
                    hdc: hdc as *mut c_void,
                    h_adapter: 0,
                    luid_low: 0,
                    luid_high: 0,
                    vidpn_source_id: 0,
                };
                let st = open(&mut o);
                ReleaseDC(std::ptr::null_mut(), hdc);
                if st < 0 {
                    return None;
                }
                Some(Self {
                    wait,
                    close,
                    h_adapter: o.h_adapter,
                    vidpn_source_id: o.vidpn_source_id,
                })
            }
        }

        /// Blocks until the next vblank; false on an error (display off, mode change).
        pub fn wait(&self) -> bool {
            let w = WaitVblank {
                h_adapter: self.h_adapter,
                h_device: 0,
                vidpn_source_id: self.vidpn_source_id,
            };
            unsafe { (self.wait)(&w) >= 0 }
        }
    }

    impl Drop for Vblank {
        fn drop(&mut self) {
            let c = CloseAdapter { h_adapter: self.h_adapter };
            unsafe {
                (self.close)(&c);
            }
        }
    }
}

/// Starts the thread that keeps the Tap's vblank grid anchored until the run ends: the panel's
/// vblank wait ("kmt") when it opens, else DWM's timing once a second ("dwm"; maybe nominal).
/// With "kmt", DWM is still read once a second as a comparison (`dwm_offset_us`). Returns the
/// source ("kmt", "dwm" or "none").
pub fn start_vblank_sampler(tap: std::sync::Arc<Tap>) -> &'static str {
    #[cfg(windows)]
    {
        if let Some(vb) = kmt::Vblank::open() {
            tap.set_vb_source("kmt");
            let _ = std::thread::Builder::new().name("view-vblank".to_owned()).spawn(move || {
                let mut vb = Some(vb);
                let mut fit = VbFit::default();
                let mut next_dwm = Instant::now();
                let mut guard = WaitGuard::default();
                while tap.end_ms().is_none() {
                    let w0 = Instant::now();
                    let ok = vb.as_ref().map(|v| v.wait()).unwrap_or(false);
                    if !ok {
                        // Display off or a mode change: count it, drop the grid (releases are
                        // unplaced until the next anchor), close the adapter, retry in a second.
                        tap.set_vblank(None);
                        tap.clear_vb_grid(false);
                        drop(vb.take());
                        fit = VbFit::default();
                        std::thread::sleep(Duration::from_secs(1));
                        vb = kmt::Vblank::open();
                        continue;
                    }
                    match guard.step(w0.elapsed().as_secs_f64() * 1e6) {
                        WaitStep::Use => {}
                        WaitStep::Skip => continue,
                        WaitStep::Drop => {
                            tap.set_vblank(None);
                            tap.clear_vb_grid(false);
                            fit = VbFit::default();
                            std::thread::sleep(Duration::from_secs(1));
                            continue;
                        }
                        WaitStep::Backoff => {
                            std::thread::sleep(Duration::from_secs(1));
                            continue;
                        }
                    }
                    let t = tap.now_us_f64();
                    let (restarts, rejected) = (fit.restarts, fit.rejected);
                    let s = fit.push(t);
                    if fit.restarts != restarts {
                        // A rate step or a moved grid: the old grid no longer describes the panel.
                        tap.clear_vb_grid(true);
                    } else if fit.rejected != rejected {
                        // A second off the prediction: do not place releases on a grid that may
                        // have moved; the next good second re-anchors it.
                        tap.clear_vb_grid(false);
                    }
                    if let Some((anchor_us, period_us)) = s {
                        tap.set_vblank(Some(VbSample {
                            anchor_us,
                            period_us,
                            rate_num: 0,
                            rate_den: 0,
                            age_us: t - anchor_us,
                            source: "kmt",
                        }));
                    }
                    if Instant::now() >= next_dwm {
                        // (not += 1 s: after a back-off it would lag and sample every vblank)
                        next_dwm = (next_dwm + Duration::from_secs(1)).max(Instant::now());
                        if let Some(d) = sample_vblank(tap.t0) {
                            tap.dwm_diag(d);
                        }
                    }
                }
            });
            return "kmt";
        }
    }
    if sample_vblank(tap.t0).is_none() {
        tap.set_vb_source("none");
        return "none";
    }
    tap.set_vb_source("dwm");
    let _ = std::thread::Builder::new().name("view-vblank".to_owned()).spawn(move || {
        while tap.end_ms().is_none() {
            // The grid IS DWM's here, so no dwm_diag (it would compare DWM with itself).
            let s = sample_vblank(tap.t0);
            if s.is_none() {
                tap.clear_vb_grid(false);
            }
            tap.set_vblank(s);
            std::thread::sleep(Duration::from_secs(1));
        }
    });
    "dwm"
}

/// One present grid's counters over the run (deltas are drained per window).
struct GridTrack {
    releases: u64,
    replaced: u64,
    shown: u64,
    last_tick: Option<u64>,
    gap_hist: Vec<u64>,
    long_gaps: Vec<(f64, f64)>,
    long_total: usize,
    tick_gaps: Vec<f64>,
    tick_total: usize,
    phase_hist: Vec<u64>,
}

impl Default for GridTrack {
    fn default() -> Self {
        Self {
            releases: 0,
            replaced: 0,
            shown: 0,
            last_tick: None,
            gap_hist: vec![0; GAP_BINS],
            long_gaps: Vec::new(),
            long_total: 0,
            tick_gaps: Vec::new(),
            tick_total: 0,
            phase_hist: vec![0; PHASE_BINS],
        }
    }
}

impl GridTrack {
    /// A release placed at `tick` with `phase`; true when it is shown (false: replaced). A tick
    /// within half a period of the last shown one is the same tick (a re-anchored grid may move
    /// it by a few us).
    fn on_release(&mut self, tick: u64, phase: f64, period_us: f64) -> bool {
        self.releases += 1;
        let b = ((phase * PHASE_BINS as f64) as usize).min(PHASE_BINS - 1);
        self.phase_hist[b] += 1;
        match self.last_tick {
            Some(l) if (tick as f64) <= l as f64 + period_us / 2.0 => {
                self.replaced += 1;
                false
            }
            prev => {
                if let Some(p) = prev {
                    let ms = (tick - p) as f64 / 1000.0;
                    let b = gap_bin(ms);
                    self.gap_hist[b] += 1;
                    let t_ms = (p as f64 / 100.0).round() / 10.0;
                    if ms >= LONG_GAP_MS {
                        self.long_total += 1;
                        if self.long_total <= LONG_GAPS_MAX {
                            self.long_gaps.push((t_ms, (ms * 10.0).round() / 10.0));
                        }
                    } else if b == ONE_TICK_BIN {
                        self.tick_total += 1;
                        if self.tick_total <= TICK_GAPS_MAX {
                            self.tick_gaps.push(t_ms);
                        }
                    }
                }
                self.shown += 1;
                self.last_tick = Some(tick);
                true
            }
        }
    }

    /// The window's deltas (the `_total` counts are over the run so far).
    fn drain(&mut self, m: &mut Map<String, Value>) {
        m.insert("releases".into(), json!(std::mem::take(&mut self.releases)));
        m.insert("shown".into(), json!(std::mem::take(&mut self.shown)));
        m.insert("replaced".into(), json!(std::mem::take(&mut self.replaced)));
        m.insert("gap_hist".into(), json!(std::mem::replace(&mut self.gap_hist, vec![0; GAP_BINS])));
        let lg: Vec<Value> = std::mem::take(&mut self.long_gaps).into_iter().map(|(t, ms)| json!([t, ms])).collect();
        m.insert("long_gaps".into(), json!(lg));
        m.insert("long_gaps_total".into(), json!(self.long_total));
        m.insert("tick_gaps".into(), json!(std::mem::take(&mut self.tick_gaps)));
        m.insert("tick_gaps_total".into(), json!(self.tick_total));
        m.insert("phase_hist".into(), json!(std::mem::replace(&mut self.phase_hist, vec![0; PHASE_BINS])));
    }
}

/// The vblank grid's sampling, per window.
#[derive(Default)]
struct VbStats {
    samples: u64,
    stale: u64,
    fails: u64,
    /// Fit restarts (rate step or moved grid); the grid was dropped each time.
    restarts: u64,
    /// Largest |new anchor - nearest tick of the previous grid|, us (how well the period held).
    resid_max_us: f64,
    last: Option<VbSample>,
    /// DWM's vblank against the grid (mod one period, in (-P/2, P/2]), us: last, min, max, n.
    dwm_off: Option<(f64, f64, f64, u64)>,
    dwm_period_us: Option<f64>,
    dwm_rate: Option<(u32, u32)>,
}

/// One row of the per-frame file (`FRAMES_HEADER`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct FrameRow {
    pub display: usize,
    pub pts_ms: Option<i64>,
    pub taken_us: Option<u64>,
    pub dec_start_us: Option<u64>,
    pub dec_end_us: Option<u64>,
    pub release_us: u64,
    pub syn_tick_us: u64,
    pub syn_shown: bool,
    pub vb_tick_us: Option<u64>,
    pub vb_shown: Option<bool>,
}

impl FrameRow {
    pub fn csv(&self) -> String {
        fn o<T: std::fmt::Display>(v: &Option<T>) -> String {
            v.as_ref().map(|x| x.to_string()).unwrap_or_default()
        }
        format!(
            "{},{},{},{},{},{},{},{},{},{}",
            self.display,
            o(&self.pts_ms),
            o(&self.taken_us),
            o(&self.dec_start_us),
            o(&self.dec_end_us),
            self.release_us,
            self.syn_tick_us,
            self.syn_shown as u8,
            o(&self.vb_tick_us),
            o(&self.vb_shown.map(|b| b as u8)),
        )
    }
}

/// Bin of a gap in ms.
pub fn gap_bin(ms: f64) -> usize {
    let mut i = 0;
    while i + 1 < GAP_EDGES_MS.len() && ms >= GAP_EDGES_MS[i + 1] {
        i += 1;
    }
    if ms >= *GAP_EDGES_MS.last().unwrap_or(&f64::MAX) {
        GAP_BINS - 1
    } else {
        i
    }
}

/// `k=v` tokens of a log line (after the first `UDPVIDEO viewer` / `LATENCY client`, if any).
pub fn kv_map(line: &str) -> Map<String, Value> {
    let mut m = Map::new();
    for tok in line.split_whitespace() {
        if let Some((k, v)) = tok.split_once('=') {
            if k.is_empty() || k.ends_with('<') || k.ends_with('>') {
                continue;
            }
            m.entry(k.to_owned())
                .or_insert_with(|| Value::String(v.trim_end_matches(':').to_owned()));
        }
    }
    m
}

fn f(v: &str) -> Option<f64> {
    v.trim_end_matches("ms").parse::<f64>().ok().filter(|x| x.is_finite())
}

/// `a/b/c` -> (a, b, c) where present.
pub fn split3(v: &str) -> (Option<f64>, Option<f64>, Option<f64>) {
    let mut it = v.split('/').map(f);
    (
        it.next().flatten(),
        it.next().flatten(),
        it.next().flatten(),
    )
}

/// One `LATENCY client display=N ...` line.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ClientLine {
    pub display: Option<u64>,
    pub total_p50: Option<f64>,
    pub total_p95: Option<f64>,
    pub total_max: Option<f64>,
    pub rfps: Option<f64>,
    pub dfps: Option<f64>,
    pub sfps: Option<f64>,
    pub hw: Option<String>,
    pub codec: Option<String>,
    pub render: Option<String>,
    pub via: Option<String>,
    pub kv: Map<String, Value>,
}

pub fn parse_client_line(line: &str) -> Option<ClientLine> {
    let i = line.find("LATENCY client display=")?;
    let kv = kv_map(&line[i + "LATENCY client ".len()..]);
    let s = |k: &str| kv.get(k).and_then(|v| v.as_str()).map(|v| v.to_owned());
    let (p50, p95, max) = s("total_to_ui(est)").map(|v| split3(&v)).unwrap_or_default();
    Some(ClientLine {
        display: s("display").and_then(|v| v.parse().ok()),
        total_p50: p50,
        total_p95: p95,
        total_max: max,
        rfps: s("rx_fps").and_then(|v| f(&v)),
        dfps: s("dec_fps").and_then(|v| f(&v)),
        sfps: s("shown_fps").and_then(|v| f(&v)),
        hw: s("hw"),
        codec: s("codec"),
        render: s("render"),
        via: s("via"),
        kv,
    })
}

/// A lane event from a `UDPVIDEO viewer` line: (event, kv).
pub fn parse_lane_event(line: &str) -> Option<(&'static str, Map<String, Value>)> {
    let i = line.find("UDPVIDEO viewer ")?;
    let body = &line[i + "UDPVIDEO viewer ".len()..];
    let kv = kv_map(body);
    let ev = if body.contains(" win_s=") && (body.contains(" mode=live") || body.contains(" mode=shadow")) {
        "window"
    } else if body.contains(" accepted lane=") {
        "accepted"
    } else if body.contains(" ready lane=") {
        "ready"
    } else if body.contains(" candidate lane=") {
        "candidate"
    } else if body.contains(" back on TCP") {
        "tcp"
    } else if body.contains(" live lane=") && body.contains(" epoch=") {
        "live"
    } else if body.contains(" closed lane=") {
        "closed"
    } else if body.contains(" refused lane=") {
        "refused"
    } else if body.contains("socket setup failed") {
        "setup_failed"
    } else {
        return None;
    };
    Some((ev, kv))
}

/// One `LATENCY client` entry of the quality status JSON, flattened for the JSONL.
fn latency_entry(display: &str, v: &Value) -> Option<(u64, Value)> {
    let seq = v.get("seq")?.as_u64()?;
    let line = v.get("line").and_then(|l| l.as_str()).unwrap_or("");
    let c = parse_client_line(line).unwrap_or_default();
    let num = |k: &str| v.get(k).and_then(|x| x.as_f64());
    Some((
        seq,
        json!({
            "display": display.parse::<u64>().ok().or(c.display),
            "seq": seq,
            "total_p50": c.total_p50.or_else(|| num("total")),
            "total_p95": c.total_p95,
            "total_max": c.total_max,
            "rfps": num("rfps").or(c.rfps),
            "dfps": num("dfps").or(c.dfps),
            "sfps": num("sfps").or(c.sfps),
            "hw": c.hw, "codec": c.codec, "render": c.render, "via": c.via,
        }),
    ))
}

#[derive(Default)]
struct TapInner {
    /// The synthetic 60 Hz grid from t0 (`present_tick`): the `present` record.
    syn: GridTrack,
    /// The Dell's vblank grid (`present_vb`), once DWM gave a sample.
    vb: GridTrack,
    vb_grid: Option<Grid>,
    vb_stats: VbStats,
    /// The vblank sampler's source ("kmt", "dwm", "none"; "" before it started).
    vb_source: &'static str,
    /// Display 0 releases not placed on the vblank grid: before the first sample, or more than
    /// `VB_STALE_US` after the last one.
    vb_unplaced: u64,
    frames: Vec<FrameRow>,
    /// Index in `frames` of the row now holding each grid's shown flag for its tick (a later
    /// release of the same tick takes it over); None once drained.
    syn_row: Option<usize>,
    vb_row: Option<usize>,
    frames_dropped: u64,
    other_displays: u64,
    frames_total: u64,
    sec_counts: BTreeMap<u64, u64>,
    latency: Vec<Value>,
    seen: HashSet<(String, u64)>,
    lane_windows: Vec<Value>,
    lane_events: Vec<Value>,
    conn: Vec<Value>,
    first_frame: Option<Instant>,
    /// The end of the measured run (us since t0): set once at `dur` (or at an early end) BEFORE
    /// the session is torn down; later frames are counted in `after_end` only, and the trailing
    /// gap is measured up to it, never into the shutdown.
    end_us: Option<u64>,
    after_end: u64,
    auth_failed: bool,
    error: Option<String>,
    msgboxes: HashMap<String, u64>,
}

/// Collects what one session reports; the view loop drains it every 5 s.
pub struct Tap {
    pub t0: Instant,
    inner: Mutex<TapInner>,
}

impl Tap {
    pub fn new(t0: Instant) -> Self {
        Self {
            t0,
            inner: Mutex::new(TapInner::default()),
        }
    }

    /// Us since t0 of an Instant (None before t0 is impossible here; saturates at 0).
    fn us_of(&self, i: Option<Instant>) -> Option<u64> {
        i.map(|i| i.saturating_duration_since(self.t0).as_micros() as u64)
    }

    /// A DWM sample (or None: the call failed): re-anchors the vblank grid unless stale.
    pub fn set_vblank(&self, s: Option<VbSample>) {
        let Ok(mut g) = self.inner.lock() else { return };
        let Some(s) = s else {
            g.vb_stats.fails += 1;
            return;
        };
        if !(s.period_us > 1_000.0 && s.period_us < 100_000.0) || s.age_us < -2.0 * s.period_us || s.age_us > VB_STALE_PERIODS * s.period_us {
            g.vb_stats.stale += 1;
            return;
        }
        if let Some(old) = g.vb_grid {
            let r = s.anchor_us - old.anchor_us;
            let resid = (r - (r / old.period_us).round() * old.period_us).abs();
            if resid > g.vb_stats.resid_max_us {
                g.vb_stats.resid_max_us = resid;
            }
        }
        g.vb_grid = Some(Grid {
            anchor_us: s.anchor_us,
            period_us: s.period_us,
        });
        g.vb_stats.samples += 1;
        g.vb_stats.last = Some(s);
    }

    /// The vblank wait failed or stopped blocking, or the fit restarted: the grid no longer
    /// describes the panel, so releases are `unplaced` until the next anchor.
    pub fn clear_vb_grid(&self, restart: bool) {
        if let Ok(mut g) = self.inner.lock() {
            g.vb_grid = None;
            // The next grid starts a new gap sequence (no gap across the outage).
            g.vb.last_tick = None;
            if restart {
                g.vb_stats.restarts += 1;
            }
        }
    }

    pub fn set_vb_source(&self, src: &'static str) {
        if let Ok(mut g) = self.inner.lock() {
            g.vb_source = src;
        }
    }

    /// A DWM sample compared with the current grid (diagnostics: does DWM follow the panel?).
    pub fn dwm_diag(&self, d: VbSample) {
        let Ok(mut g) = self.inner.lock() else { return };
        g.vb_stats.dwm_period_us = Some(d.period_us);
        g.vb_stats.dwm_rate = Some((d.rate_num, d.rate_den));
        let Some(grid) = g.vb_grid else { return };
        let r = d.anchor_us - grid.anchor_us;
        let o = r - (r / grid.period_us).round() * grid.period_us;
        g.vb_stats.dwm_off = Some(match g.vb_stats.dwm_off {
            None => (o, o, o, 1),
            Some((_, lo, hi, n)) => (o, lo.min(o), hi.max(o), n + 1),
        });
    }

    /// Us since t0, fractional (the vblank sampler's clock).
    pub fn now_us_f64(&self) -> f64 {
        Instant::now().saturating_duration_since(self.t0).as_secs_f64() * 1e6
    }

    fn us(&self) -> u64 {
        Instant::now().saturating_duration_since(self.t0).as_micros() as u64
    }

    fn ms(&self) -> f64 {
        (self.us() as f64 / 1000.0 * 10.0).round() / 10.0
    }

    /// A frame handed to the UI callback (display 0 is measured; others only counted). Called on
    /// the video thread, inside the callback: the frame's details come from `RELEASE_META`.
    pub fn on_present(&self, display: usize) {
        let meta = crate::client::RELEASE_META.with(|m| m.get());
        self.on_present_meta(display, self.us(), meta);
    }

    /// `on_present` at `us` since t0 (the clock is injectable for tests).
    #[cfg(test)]
    pub fn on_present_at(&self, display: usize, us: u64) {
        self.on_present_meta(display, us, crate::client::ReleaseMeta::default());
    }

    /// `on_present` at `us` since t0 with the video thread's details of the frame.
    pub fn on_present_meta(&self, display: usize, us: u64, meta: crate::client::ReleaseMeta) {
        let (taken, dec_start, dec_end) = (self.us_of(meta.taken), self.us_of(meta.decode_start), self.us_of(meta.decode_end));
        let Ok(mut g) = self.inner.lock() else { return };
        g.frames_total += 1;
        if g.first_frame.is_none() {
            g.first_frame = Some(self.t0 + Duration::from_micros(us));
        }
        if g.end_us.is_some_and(|e| us >= e) {
            g.after_end += 1;
            return;
        }
        if display != 0 {
            g.other_displays += 1;
            return;
        }
        let t = present_tick(us);
        let syn_shown = g.syn.on_release(t, syn_phase(us), VSYNC_US);
        if syn_shown {
            *g.sec_counts.entry(t / 1_000_000).or_insert(0) += 1;
        }
        let (vb_tick, vb_shown) = match g.vb_grid {
            Some(grid) if us as f64 - grid.anchor_us <= VB_STALE_US => {
                let (vt, ph) = grid.place(us);
                let shown = g.vb.on_release(vt, ph, grid.period_us);
                // A replacing release belongs to the tick it replaced at (within half a period;
                // a re-anchor may move `place` by a few us): write that tick.
                (Some(if shown { vt } else { g.vb.last_tick.unwrap_or(vt) }), Some(shown))
            }
            _ => {
                g.vb_unplaced += 1;
                g.vb.last_tick = None;
                (None, None)
            }
        };
        // Per frame, the shown flag goes to the LAST release of a tick (the one on screen): a
        // release that replaces an earlier one of the same tick clears that row's flag. A row
        // already drained keeps its 1 (see FRAMES_HEADER).
        let idx = g.frames.len();
        let fits = idx < FRAMES_MAX;
        if !syn_shown {
            if let Some(i) = g.syn_row {
                if let Some(r) = g.frames.get_mut(i) {
                    r.syn_shown = false;
                }
            }
        }
        g.syn_row = if fits { Some(idx) } else { None };
        if vb_shown == Some(false) {
            if let Some(i) = g.vb_row {
                if let Some(r) = g.frames.get_mut(i) {
                    r.vb_shown = Some(false);
                }
            }
        }
        if vb_shown.is_some() {
            g.vb_row = if fits { Some(idx) } else { None };
        }
        if fits {
            g.frames.push(FrameRow {
                display,
                pts_ms: meta.pts,
                taken_us: taken,
                dec_start_us: dec_start,
                dec_end_us: dec_end,
                release_us: us,
                syn_tick_us: t,
                syn_shown: true,
                vb_tick_us: vb_tick,
                vb_shown: vb_shown.map(|_| true),
            });
        } else {
            g.frames_dropped += 1;
        }
    }

    /// The per-frame rows since the last call (and how many were dropped over the cap).
    pub fn take_frames(&self) -> (Vec<FrameRow>, u64) {
        let Ok(mut g) = self.inner.lock() else { return (Vec::new(), 0) };
        g.syn_row = None;
        g.vb_row = None;
        (std::mem::take(&mut g.frames), std::mem::take(&mut g.frames_dropped))
    }

    /// Ends the measured run at `us` since t0 (first call wins). Call it at `dur` before the
    /// session is closed.
    pub fn end_at(&self, us: u64) {
        if let Ok(mut g) = self.inner.lock() {
            if g.end_us.is_none() {
                g.end_us = Some(us);
            }
        }
    }

    /// Ends the measured run now (no-op when already ended).
    pub fn end_now(&self) {
        self.end_at(self.us());
    }

    /// The end of the measured run, ms since t0 (None while running).
    pub fn end_ms(&self) -> Option<f64> {
        self.inner.lock().ok()?.end_us.map(|e| e as f64 / 1000.0)
    }

    pub fn on_quality(&self, qs: &crate::client::QualityStatus) {
        let Some(text) = qs.latency.as_deref() else { return };
        let Ok(Value::Object(m)) = serde_json::from_str::<Value>(text) else { return };
        let Ok(mut g) = self.inner.lock() else { return };
        for (display, v) in m.iter() {
            if let Some((seq, e)) = latency_entry(display, v) {
                if g.seen.insert((display.clone(), seq)) {
                    g.latency.push(e);
                }
            }
        }
    }

    pub fn on_conn(&self, secure: bool, direct: bool, stream_type: &str) {
        let t = self.ms();
        if let Ok(mut g) = self.inner.lock() {
            g.conn.push(json!({"t_ms": t, "ev": "type", "detail": format!("secure={secure} direct={direct} stream={stream_type}")}));
        }
    }

    pub fn on_msgbox(&self, ty: &str, title: &str, text: &str) {
        let t = self.ms();
        if let Ok(mut g) = self.inner.lock() {
            if ty.starts_with("input-password") || ty.starts_with("re-input-password") || ty.starts_with("input-2fa") {
                g.auth_failed = true;
            }
            if ty == "error" || ty.starts_with("error") {
                if g.error.is_none() {
                    g.error = Some(if text.is_empty() { title } else { text }.to_owned());
                }
            }
            // Repeated boxes (re-connecting ...) are listed once per type and counted.
            let n = g.msgboxes.entry(ty.to_owned()).or_insert(0);
            *n += 1;
            if *n <= 3 {
                let d: String = format!("{ty}: {title}: {text}").chars().take(200).collect();
                g.conn.push(json!({"t_ms": t, "ev": "msgbox", "detail": d}));
            }
        }
    }

    /// A process log line (the logger forwards `UDPVIDEO viewer` / `LATENCY client` / `VFB viewer`).
    pub fn on_line(&self, line: &str) {
        let Some((ev, kv)) = parse_lane_event(line) else { return };
        let t = self.ms();
        let Ok(mut g) = self.inner.lock() else { return };
        if ev == "window" {
            let mut kv = kv;
            kv.insert("t_ms".into(), json!(t));
            g.lane_windows.push(Value::Object(kv));
        } else {
            let s = |k: &str| kv.get(k).cloned().unwrap_or(Value::Null);
            g.lane_events.push(json!({"t_ms": t, "ev": ev, "lane": s("lane"), "path": s("path"), "caps": s("caps"), "mode": s("mode")}));
        }
    }

    /// A connection event of the view loop (connect, reconnect, refresh, close).
    pub fn conn_event(&self, ev: &str, detail: &str) {
        let t = self.ms();
        if let Ok(mut g) = self.inner.lock() {
            g.conn.push(json!({"t_ms": t, "ev": ev, "detail": detail}));
        }
    }

    pub fn first_frame(&self) -> Option<Instant> {
        self.inner.lock().ok().and_then(|g| g.first_frame)
    }

    pub fn frames_total(&self) -> u64 {
        self.inner.lock().map(|g| g.frames_total).unwrap_or(0)
    }

    pub fn auth_failed(&self) -> bool {
        self.inner.lock().map(|g| g.auth_failed).unwrap_or(false)
    }

    pub fn error(&self) -> Option<String> {
        self.inner.lock().ok().and_then(|g| g.error.clone())
    }

    /// Gap from the last shown tick to the end of the measured run (`end_at`; now while still
    /// running), ms; None before the first frame. 0 when the last tick lies after the end.
    pub fn final_gap_ms(&self) -> Option<f64> {
        let now = self.us();
        let g = self.inner.lock().ok()?;
        let end = g.end_us.unwrap_or(now);
        g.syn.last_tick.map(|l| (end.saturating_sub(l) as f64 / 100.0).round() / 10.0)
    }

    /// The `win` record of the last window (deltas, except `sec_counts` keyed by absolute s).
    pub fn snapshot(&self, t_s: f64, shim: Option<Value>) -> Value {
        let Ok(mut g) = self.inner.lock() else {
            return json!({"k": "win", "t_s": t_s, "error": "lock"});
        };
        let sec: Vec<Value> = std::mem::take(&mut g.sec_counts)
            .into_iter()
            .map(|(s, n)| json!([s, n]))
            .collect();
        let mut present = Map::new();
        g.syn.drain(&mut present);
        present.insert("other_displays".into(), json!(std::mem::take(&mut g.other_displays)));
        present.insert("after_end".into(), json!(std::mem::take(&mut g.after_end)));
        present.insert("sec_counts".into(), json!(sec));
        let mut vb = Map::new();
        g.vb.drain(&mut vb);
        let st = std::mem::take(&mut g.vb_stats);
        // "ok": every display-0 release of the window was placed on a fresh grid; "partial": some
        // were not (no sample yet, or the sampler stopped); "none": none was.
        let unplaced = std::mem::take(&mut g.vb_unplaced);
        let placed = vb.get("releases").and_then(|v| v.as_u64()).unwrap_or(0);
        vb.insert("grid".into(), json!(if placed == 0 { "none" } else if unplaced == 0 { "ok" } else { "partial" }));
        vb.insert("source".into(), json!(g.vb_source));
        vb.insert("unplaced".into(), json!(unplaced));
        vb.insert("dwm_offset_us".into(), json!(st.dwm_off.map(|(l, lo, hi, n)| json!({
            "last": (l * 10.0).round() / 10.0, "min": (lo * 10.0).round() / 10.0, "max": (hi * 10.0).round() / 10.0, "n": n}))));
        vb.insert("dwm_period_us".into(), json!(st.dwm_period_us.map(|p| (p * 1000.0).round() / 1000.0)));
        vb.insert("dwm_rate".into(), json!(st.dwm_rate.map(|(a, b)| format!("{a}/{b}"))));
        vb.insert("samples".into(), json!(st.samples));
        vb.insert("stale".into(), json!(st.stale));
        vb.insert("fails".into(), json!(st.fails));
        vb.insert("restarts".into(), json!(st.restarts));
        vb.insert("resid_max_us".into(), json!((st.resid_max_us * 10.0).round() / 10.0));
        vb.insert("period_us".into(), json!(g.vb_grid.map(|x| (x.period_us * 1000.0).round() / 1000.0)));
        // The vblank grid's phase against the synthetic one (0..1 of a period), so the two
        // phase histograms can be related.
        vb.insert("anchor_phase".into(), json!(g.vb_grid.map(|x| {
            let p = x.anchor_us / VSYNC_US;
            ((p - p.floor()) * 1e4).round() / 1e4
        })));
        g.vb_stats.last = st.last;
        g.vb_stats.dwm_period_us = st.dwm_period_us;
        g.vb_stats.dwm_rate = st.dwm_rate;
        let rec = json!({
            "k": "win",
            "t_s": t_s,
            "present": Value::Object(present),
            "present_vb": Value::Object(vb),
            "latency": std::mem::take(&mut g.latency),
            "lane_windows": std::mem::take(&mut g.lane_windows),
            "lane_events": std::mem::take(&mut g.lane_events),
            "shim": shim,
            "conn": std::mem::take(&mut g.conn),
        });
        rec
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Reference model of the S1 shown-frame semantics (`sim/metrics.rs`), offline: the shown
    // ticks of a release list and the freeze / stutter over them up to the run end.
    const FREEZE_MS: f64 = 100.0;
    const FRAME_MS: f64 = 17.0;

    fn ticks(releases: &[u64]) -> (Vec<u64>, u64) {
        let mut shown: Vec<u64> = Vec::new();
        let mut replaced = 0u64;
        for r in releases {
            let t = present_tick(*r);
            match shown.last() {
                Some(l) if *l >= t => replaced += 1,
                _ => shown.push(t),
            }
        }
        (shown, replaced)
    }

    #[derive(Debug, Default)]
    struct GapStats {
        freeze_ms: f64,
        freeze_n: u64,
        stutter_n: u64,
        hist: Vec<u64>,
        gaps: Vec<(f64, f64)>,
    }

    /// Gaps between shown ticks, plus the trailing gap to `end_us` (not in `hist`/`gaps`).
    fn gap_stats(shown: &[u64], end_us: u64) -> GapStats {
        let mut g = GapStats { hist: vec![0; GAP_BINS], ..Default::default() };
        let mut add = |from: u64, to: u64, inner: bool, g: &mut GapStats| {
            let ms = to.saturating_sub(from) as f64 / 1000.0;
            if inner {
                g.hist[gap_bin(ms)] += 1;
                if ms >= LONG_GAP_MS {
                    g.gaps.push((from as f64 / 1000.0, ms));
                }
            }
            if ms >= FREEZE_MS {
                g.freeze_ms += ms - FRAME_MS;
                g.freeze_n += 1;
            } else if ms >= STUTTER_MS {
                g.stutter_n += 1;
            }
        };
        for w in shown.windows(2) {
            add(w[0], w[1], true, &mut g);
        }
        if let Some(l) = shown.last() {
            if end_us > *l {
                add(*l, end_us, false, &mut g);
            }
        }
        g
    }

    /// What harness\rrun.py build_summary does with a run's JSONL (warm-up 0 here): the listed
    /// long gaps plus the end record's trailing gap ending at `final_gap_end_ms`.
    fn rrun_rule(long_gaps: &[(f64, f64)], final_gap: Option<f64>, end_ms: f64) -> (u64, f64, u64) {
        let mut gaps: Vec<(f64, f64)> = long_gaps.iter().filter(|(t, _)| *t < end_ms).map(|(t, g)| (*t, g.min(end_ms - t))).collect();
        if let Some(fg) = final_gap {
            if fg >= STUTTER_MS {
                gaps.push((end_ms - fg, fg));
            }
        }
        let (mut fz_n, mut fz_ms, mut st_n) = (0u64, 0f64, 0u64);
        for (_, g) in gaps {
            if g >= FREEZE_MS {
                fz_n += 1;
                fz_ms += g - FRAME_MS;
            } else if g >= STUTTER_MS {
                st_n += 1;
            }
        }
        (fz_n, fz_ms, st_n)
    }

    /// Feeds `releases` (us) to a Tap, ends it at `end_us`, then lets `after` more frames arrive
    /// (the shutdown); returns the drained windows' long gaps, the gap histogram sum, the shown
    /// and replaced counts and the end record's trailing gap.
    fn run_tap(releases: &[u64], end_us: u64, after: &[u64]) -> (Vec<(f64, f64)>, Vec<u64>, u64, u64, Option<f64>, u64) {
        let tap = Tap::new(Instant::now());
        let (mut lg, mut hist, mut shown, mut replaced, mut after_end) = (Vec::new(), vec![0u64; GAP_BINS], 0, 0, 0);
        let mut drain = |w: Value| {
            let p = &w["present"];
            for x in p["long_gaps"].as_array().unwrap() {
                lg.push((x[0].as_f64().unwrap(), x[1].as_f64().unwrap()));
            }
            for (i, n) in p["gap_hist"].as_array().unwrap().iter().enumerate() {
                hist[i] += n.as_u64().unwrap();
            }
            shown += p["shown"].as_u64().unwrap();
            replaced += p["replaced"].as_u64().unwrap();
            after_end += p["after_end"].as_u64().unwrap();
        };
        let mut next_win = 5_000_000u64;
        for r in releases {
            while *r >= next_win {
                drain(tap.snapshot((next_win / 1_000_000) as f64, None));
                next_win += 5_000_000;
            }
            tap.on_present_at(0, *r);
        }
        tap.end_at(end_us);
        for r in after {
            tap.on_present_at(0, *r);
        }
        let fg = tap.final_gap_ms();
        drain(tap.snapshot((next_win / 1_000_000) as f64, None));
        (lg, hist, shown, replaced, fg, after_end)
    }

    fn check_against_reference(name: &str, releases: &[u64], end_us: u64) {
        let (shown_ref, replaced_ref) = ticks(releases);
        let r = gap_stats(&shown_ref, end_us);
        let (lg, hist, shown, replaced, fg, _) = run_tap(releases, end_us, &[]);
        assert_eq!(shown as usize, shown_ref.len(), "{name}: shown");
        assert_eq!(replaced, replaced_ref, "{name}: replaced");
        assert_eq!(hist, r.hist, "{name}: gap histogram");
        assert_eq!(lg.len(), r.gaps.len(), "{name}: long gaps");
        for ((t, g), (rt, rg)) in lg.iter().zip(&r.gaps) {
            assert!((t - rt).abs() <= 0.051 && (g - rg).abs() <= 0.051, "{name}: gap ({t},{g}) vs ({rt},{rg})");
        }
        let want_fg = end_us.saturating_sub(*shown_ref.last().unwrap()) as f64 / 1000.0;
        assert!((fg.unwrap() - want_fg).abs() <= 0.051, "{name}: final gap {fg:?} vs {want_fg}");
        let (fz_n, fz_ms, st_n) = rrun_rule(&lg, fg, end_us as f64 / 1000.0);
        assert_eq!((fz_n, st_n), (r.freeze_n, r.stutter_n), "{name}: freeze/stutter counts");
        assert!((fz_ms - r.freeze_ms).abs() <= 0.051 * (fz_n as f64 + 1.0), "{name}: freeze_ms {fz_ms} vs {}", r.freeze_ms);
    }

    #[test]
    fn b30_tierr_view_present_ticks() {
        // 60 fps steady (with +-2 ms jitter): no stutter, no freeze.
        let mut x = 0x2545F4914F6CDD1Du64;
        let mut rnd = move |n: u64| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x % n
        };
        let steady: Vec<u64> = (0..600u64).map(|i| 5_000 + i * 16_667 + rnd(4_000)).collect();
        check_against_reference("steady", &steady, 10_000_000);
        let (shown, _) = ticks(&steady);
        let g = gap_stats(&shown, 10_000_000);
        assert_eq!((g.freeze_n, g.stutter_n), (0, 0));
        // A 120 ms hole in the releases: one freeze (116.7 or 133.3 ms on the grid, minus 17).
        let mut hole: Vec<u64> = (0..10u64).map(|i| 5_000 + i * 16_667).collect();
        let l = *hole.last().unwrap();
        hole.extend((0..10u64).map(|i| l + 120_000 + i * 16_667));
        let end = *hole.last().unwrap() + 16_667;
        check_against_reference("hole120", &hole, end);
        let g = gap_stats(&ticks(&hole).0, end);
        assert_eq!((g.freeze_n, g.stutter_n), (1, 0));
        assert!((g.freeze_ms - (116.667 - 17.0)).abs() < 0.01 || (g.freeze_ms - (133.333 - 17.0)).abs() < 0.01, "{}", g.freeze_ms);
        // A 50 ms hole: one stutter (a 40 ms hole can land on 33.3 ms of the grid: none).
        let st: Vec<u64> = vec![5_000, 21_667, 71_667, 88_334];
        check_against_reference("stutter50", &st, 105_000);
        assert_eq!(gap_stats(&ticks(&st).0, 105_000).stutter_n, 1);
        assert_eq!(gap_stats(&ticks(&[5_000, 21_667, 61_667, 78_334]).0, 95_000).stutter_n, 0);
        // The trailing gap counts: last frame near 1 s, run end 1.5 s -> one freeze (~483 ms).
        let tr: Vec<u64> = (0..60u64).map(|i| i * 16_667).collect();
        check_against_reference("trailing", &tr, 1_500_000);
        let g = gap_stats(&ticks(&tr).0, 1_500_000);
        assert_eq!(g.freeze_n, 1);
        assert!((g.freeze_ms - (1_500.0 - present_tick(59 * 16_667) as f64 / 1000.0 - 17.0)).abs() < 0.01);
        // Two releases before one tick: the first is replaced.
        let (shown, replaced) = ticks(&[1_000, 3_000, 30_000]);
        assert_eq!(replaced, 1);
        assert_eq!(shown, vec![present_tick(3_000), present_tick(30_000)]);
        check_against_reference("replaced", &[1_000, 3_000, 30_000], 50_000);
        // Random mix over 60 s (bursts, 40 ms stutters, 120..600 ms freezes), several windows.
        let mut rel = Vec::new();
        let mut t = 3_000u64;
        while t < 60_000_000 {
            rel.push(t);
            t += match rnd(100) {
                0 => 120_000 + rnd(480_000),
                1..=3 => 34_000 + rnd(40_000),
                4..=9 => rnd(6_000),
                _ => 12_000 + rnd(9_000),
            };
        }
        check_against_reference("random", &rel, 60_000_000);

        // The shutdown is not measured: a perfect 60 fps run ended at dur (10 s) and then torn
        // down for 300 ms without frames, then two late frames: no trailing freeze, the late
        // frames are only counted.
        let dur = 10_000_000u64;
        let perfect: Vec<u64> = (0..600u64).map(|i| 2_000 + i * 16_667).filter(|r| *r < dur).collect();
        let (lg, _, shown, _, fg, after_end) = run_tap(&perfect, dur, &[dur + 300_000, dur + 316_667]);
        assert!(fg.unwrap() <= 17.0, "trailing gap {fg:?} ms");
        assert_eq!(after_end, 2);
        assert_eq!(shown as usize, perfect.len());
        assert_eq!(rrun_rule(&lg, fg, dur as f64 / 1000.0), (0, 0.0, 0));
        // A real trailing stall before dur still counts.
        let stalled: Vec<u64> = perfect.iter().copied().filter(|r| *r < dur - 400_000).collect();
        let (lg, _, _, _, fg, _) = run_tap(&stalled, dur, &[dur + 300_000]);
        let (fz_n, fz_ms, _) = rrun_rule(&lg, fg, dur as f64 / 1000.0);
        assert_eq!(fz_n, 1);
        assert!((fz_ms - (fg.unwrap() - 17.0)).abs() < 1e-9 && fg.unwrap() > 380.0 && fg.unwrap() < 420.0, "{fg:?}");
        // The live clock (`on_present`) feeds the same tracker.
        let tap = Tap::new(Instant::now());
        tap.on_present(0);
        tap.on_present(0);
        tap.on_present(1);
        let w = tap.snapshot(5.0, None);
        assert_eq!(w["present"]["releases"], 2);
        assert_eq!(w["present"]["replaced"].as_u64().unwrap() + w["present"]["shown"].as_u64().unwrap(), 2);
        assert_eq!(w["present"]["other_displays"], 1);
        assert_eq!(tap.frames_total(), 3);
        // gap bins
        assert_eq!(gap_bin(0.0), 0);
        assert_eq!(gap_bin(16.9), 1);
        assert_eq!(gap_bin(17.0), 2);
        assert_eq!(gap_bin(100.0), 8);
        assert_eq!(gap_bin(4999.0), 14);
        assert_eq!(gap_bin(5000.0), 15);
        assert_eq!(gap_bin(1e9), 15);
    }

    fn present_of(w: &Value, k: &str) -> (u64, u64, u64, Vec<u64>, Vec<u64>, Vec<f64>) {
        let p = &w[k];
        let v = |x: &str| p[x].as_array().unwrap().iter().map(|n| n.as_u64().unwrap()).collect::<Vec<_>>();
        (
            p["releases"].as_u64().unwrap(),
            p["shown"].as_u64().unwrap(),
            p["replaced"].as_u64().unwrap(),
            v("gap_hist"),
            v("phase_hist"),
            p["tick_gaps"].as_array().unwrap().iter().map(|x| x.as_f64().unwrap()).collect(),
        )
    }

    fn vb(anchor_us: f64, period_us: f64) -> Option<VbSample> {
        Some(VbSample { anchor_us, period_us, rate_num: 60, rate_den: 1, age_us: 100.0, source: "kmt" })
    }

    #[test]
    fn tierr_view_vblank_grid() {
        // A vblank grid equal to the synthetic one gives the same counts and histograms.
        let mut x = 0x9E3779B97F4A7C15u64;
        let mut rnd = move |n: u64| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x % n
        };
        let rel: Vec<u64> = (0..290u64).map(|i| 3_000 + i * 16_667 + rnd(6_000)).collect();
        let tap = Tap::new(Instant::now());
        // The same grid as the synthetic one, anchored mid-run (an anchor ages out after 3 s).
        tap.set_vblank(vb(150.0 * VSYNC_US, VSYNC_US));
        for r in &rel {
            tap.on_present_at(0, *r);
        }
        let w = tap.snapshot(5.0, None);
        let a = present_of(&w, "present");
        let b = present_of(&w, "present_vb");
        assert_eq!(a, b);
        assert_eq!(a.0, 290);
        assert_eq!(a.4.iter().sum::<u64>(), 290);
        assert_eq!(w["present_vb"]["grid"], "ok");
        assert_eq!(w["present_vb"]["samples"], 1);

        // Constant release phase: every release in one phase bin, none replaced, and the vblank
        // grid shifted by half a period puts them half a period away.
        let tap = Tap::new(Instant::now());
        tap.set_vblank(vb(VSYNC_US / 2.0, VSYNC_US));
        let steady: Vec<u64> = (0..120u64).map(|i| 5_000 + (i as f64 * VSYNC_US) as u64).collect();
        for r in &steady {
            tap.on_present_at(0, *r);
        }
        let w = tap.snapshot(5.0, None);
        let (_, shown, repl, _, ph, _) = present_of(&w, "present");
        assert_eq!((shown, repl), (120, 0));
        let bin = |ph: &[u64]| ph.iter().position(|n| *n > 0).unwrap();
        assert_eq!(ph.iter().filter(|n| **n > 0).count(), 1);
        // (5000 + 1000) / 16666.7 = 0.36 -> bin 11; on the shifted grid 0.86 -> bin 27.
        assert_eq!(bin(&ph), 11);
        let (_, shown_vb, repl_vb, _, ph_vb, _) = present_of(&w, "present_vb");
        assert_eq!((shown_vb, repl_vb), (120, 0));
        assert_eq!(bin(&ph_vb), 27);

        // Releases sitting on a vblank boundary with +-0.5 ms jitter collide there (replaced +
        // single empty ticks), and are clean on the synthetic grid half a period away.
        let tap = Tap::new(Instant::now());
        tap.set_vblank(vb(6_000.0 + 150.0 * VSYNC_US, VSYNC_US));
        let edge: Vec<u64> = (0..300u64).map(|i| (5_000.0 + i as f64 * VSYNC_US) as u64 + rnd(1_000) - 500).collect();
        for r in &edge {
            tap.on_present_at(0, *r);
        }
        let w = tap.snapshot(5.0, None);
        let (_, _, repl, gh, _, tg) = present_of(&w, "present");
        assert_eq!(repl, 0);
        assert_eq!(gh[ONE_TICK_BIN], 0);
        assert!(tg.is_empty());
        let (rel_vb, shown_vb, repl_vb, gh_vb, _, tg_vb) = present_of(&w, "present_vb");
        assert_eq!(rel_vb, shown_vb + repl_vb);
        assert!(repl_vb > 20, "replaced on the vblank boundary: {repl_vb}");
        assert_eq!(gh_vb[ONE_TICK_BIN] as usize, tg_vb.len());
        assert!(tg_vb.len() as u64 >= repl_vb - 2 && tg_vb.len() as u64 <= repl_vb + 2, "{} vs {repl_vb}", tg_vb.len());

        // A re-anchor that moves the grid by a few us does not split one tick into two.
        let tap = Tap::new(Instant::now());
        tap.set_vblank(vb(0.0, VSYNC_US));
        tap.on_present_at(0, 10_000);
        tap.set_vblank(vb(3.0, VSYNC_US));
        tap.on_present_at(0, 12_000);
        let w = tap.snapshot(5.0, None);
        assert_eq!((w["present_vb"]["shown"].as_u64(), w["present_vb"]["replaced"].as_u64()), (Some(1), Some(1)));
        // Per frame the replacing release carries the tick it replaced at (not its own 3 us
        // later one on the moved grid) and holds the shown flag.
        let (rows, _) = tap.take_frames();
        let own = Grid { anchor_us: 3.0, period_us: VSYNC_US }.place(12_000).0;
        assert_ne!(rows[0].vb_tick_us, Some(own));
        assert_eq!(rows[1].vb_tick_us, rows[0].vb_tick_us);
        assert_eq!((rows[0].vb_shown, rows[1].vb_shown), (Some(false), Some(true)));

        assert!((w["present_vb"]["resid_max_us"].as_f64().unwrap() - 3.0).abs() < 0.11);
        // A failed wait or a fit restart drops the grid: releases are unplaced until the next
        // anchor (the window is "partial"), and restarts are counted.
        let tap = Tap::new(Instant::now());
        tap.set_vblank(vb(0.0, VSYNC_US));
        tap.on_present_at(0, 10_000);
        tap.clear_vb_grid(true);
        tap.on_present_at(0, 30_000);
        let w = tap.snapshot(5.0, None);
        let p = &w["present_vb"];
        assert_eq!((p["grid"].as_str(), p["unplaced"].as_u64(), p["restarts"].as_u64()), (Some("partial"), Some(1), Some(1)));
        tap.set_vblank(vb(40_000.0, VSYNC_US));
        tap.on_present_at(0, 50_000);
        let w = tap.snapshot(10.0, None);
        assert_eq!((w["present_vb"]["grid"].as_str(), w["present_vb"]["restarts"].as_u64()), (Some("ok"), Some(0)));
        // The first release on the new grid is not a gap from the old grid's last tick.
        assert!(w["present_vb"]["long_gaps"].as_array().map_or(true, |a| a.is_empty()), "{}", w["present_vb"]);
        assert!(w["present_vb"]["gap_hist"].as_array().unwrap().iter().all(|n| n.as_u64() == Some(0)));

        // A grid whose anchor is more than 3 s old is not used (the sampler stopped).
        let tap = Tap::new(Instant::now());
        tap.set_vblank(vb(0.0, VSYNC_US));
        tap.on_present_at(0, 2_900_000);
        tap.on_present_at(0, 3_100_000);
        let w = tap.snapshot(5.0, None);
        assert_eq!((w["present_vb"]["releases"].as_u64(), w["present_vb"]["unplaced"].as_u64()), (Some(1), Some(1)));
        assert_eq!(w["present_vb"]["grid"], "partial");
        assert_eq!(w["present_vb"]["source"], "");
        tap.set_vb_source("kmt");
        tap.on_present_at(0, 3_200_000);
        let w = tap.snapshot(10.0, None);
        assert_eq!((w["present_vb"]["grid"].as_str(), w["present_vb"]["source"].as_str()), (Some("none"), Some("kmt")));
        // DWM compared with the grid: its offset mod one period.
        tap.set_vblank(vb(3_200_000.0, VSYNC_US));
        tap.dwm_diag(VbSample { anchor_us: 3_200_000.0 + 10.0 * VSYNC_US + 250.0, source: "dwm", ..vb(0.0, 16_666.6).unwrap() });
        tap.dwm_diag(VbSample { anchor_us: 3_200_000.0 - 3.0 * VSYNC_US - 100.0, source: "dwm", ..vb(0.0, 16_666.6).unwrap() });
        let w = tap.snapshot(15.0, None);
        let d = &w["present_vb"]["dwm_offset_us"];
        assert_eq!((d["last"].as_f64(), d["min"].as_f64(), d["max"].as_f64(), d["n"].as_u64()), (Some(-100.0), Some(-100.0), Some(250.0), Some(2)));
        assert_eq!(w["present_vb"]["dwm_period_us"].as_f64(), Some(16_666.6));

        // Stale or failed samples are not used; releases before any sample are not placed.
        let tap = Tap::new(Instant::now());
        tap.on_present_at(0, 1_000);
        tap.set_vblank(None);
        tap.set_vblank(Some(VbSample { age_us: 4.0 * VSYNC_US, ..vb(0.0, VSYNC_US).unwrap() }));
        tap.set_vblank(Some(VbSample { period_us: 0.0, ..vb(0.0, VSYNC_US).unwrap() }));
        tap.on_present_at(0, 20_000);
        let w = tap.snapshot(5.0, None);
        let p = &w["present_vb"];
        assert_eq!((p["grid"].as_str(), p["unplaced"].as_u64(), p["releases"].as_u64()), (Some("none"), Some(2), Some(0)));
        assert_eq!((p["fails"].as_u64(), p["stale"].as_u64(), p["samples"].as_u64()), (Some(1), Some(2), Some(0)));
        assert_eq!(w["present"]["releases"], 2);
        // The window counters are deltas.
        tap.set_vblank(vb(0.0, VSYNC_US));
        let w = tap.snapshot(10.0, None);
        assert_eq!((w["present_vb"]["fails"].as_u64(), w["present_vb"]["samples"].as_u64()), (Some(0), Some(1)));
        assert_eq!(w["present_vb"]["period_us"].as_f64(), Some((VSYNC_US * 1000.0).round() / 1000.0));
    }

    #[test]
    fn tierr_view_tick_gaps_and_frames() {
        // One missing release in a steady 60 fps run: one single empty tick, listed with the
        // time of the tick before it; a 50 ms hole is a long gap, not a tick gap.
        let mut rel: Vec<u64> = (0..30u64).map(|i| 5_000 + (i as f64 * VSYNC_US) as u64).collect();
        rel.remove(10);
        let hole_from = rel[20];
        rel.retain(|r| *r <= hole_from || *r >= hole_from + 50_000);
        let tap = Tap::new(Instant::now());
        for r in &rel {
            tap.on_present_at(0, *r);
        }
        let w = tap.snapshot(5.0, None);
        let tg: Vec<f64> = w["present"]["tick_gaps"].as_array().unwrap().iter().map(|x| x.as_f64().unwrap()).collect();
        assert_eq!(tg.len(), 1);
        assert!((tg[0] - present_tick(rel[9]) as f64 / 1000.0).abs() < 0.051, "{tg:?}");
        assert_eq!(w["present"]["tick_gaps_total"], 1);
        assert_eq!(w["present"]["long_gaps"].as_array().unwrap().len(), 1);
        assert_eq!(w["present_vb"]["grid"], "none");
        // Per-frame rows: the video thread's details, both grids, shown flags.
        let t0 = Instant::now();
        let tap = Tap::new(t0);
        tap.set_vblank(vb(0.0, VSYNC_US));
        let meta = crate::client::ReleaseMeta {
            pts: Some(1234),
            taken: Some(t0 + Duration::from_micros(1_000)),
            decode_start: Some(t0 + Duration::from_micros(1_100)),
            decode_end: Some(t0 + Duration::from_micros(4_000)),
        };
        tap.on_present_meta(0, 4_010, meta);
        tap.on_present_at(0, 6_000);
        tap.on_present_at(1, 7_000);
        let (rows, dropped) = tap.take_frames();
        assert_eq!((rows.len(), dropped), (2, 0));
        // Both map to one tick: the later release (6000) is the one on screen.
        assert_eq!(rows[0].csv(), format!("0,1234,1000,1100,4000,4010,{t},0,{t},0", t = present_tick(4_010)));
        assert_eq!(rows[1].csv(), format!("0,,,,,6000,{t},1,{t},1", t = present_tick(6_000)));
        assert_eq!(FRAMES_HEADER.split(',').count(), rows[0].csv().split(',').count());
        assert!(tap.take_frames().0.is_empty());
        // The video thread's thread-local is what on_present reads (empty outside a callback).
        crate::client::RELEASE_META.with(|m| m.set(meta));
        tap.on_present(0);
        crate::client::RELEASE_META.with(|m| m.set(Default::default()));
        tap.on_present(0);
        let (rows, _) = tap.take_frames();
        assert_eq!((rows[0].pts_ms, rows[0].dec_end_us), (Some(1234), Some(4_000)));
        assert_eq!((rows[1].pts_ms, rows[1].dec_end_us), (None, None));
    }

    #[test]
    fn tierr_view_vblank_fit() {
        // A 59.94 Hz panel (16683.35 us) on the Dell clock, first vblank at 3210 us; wake-ups
        // 20-300 us late, every 50th 2-9 ms late, every 97th vblank missed, the first one 9 ms
        // late (worse than half a period off the others' typical delay).
        let p_true = 1_000_000.0 / (60_000.0 / 1001.0);
        let mut x = 0x1234_5678_9ABC_DEF0u64;
        let mut rnd = move |n: u64| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x % n
        };
        let mut fit = VbFit::default();
        let mut out = Vec::new();
        for k in 0..(60 * 120u64) {
            if k % 97 == 50 {
                continue;
            }
            let delay = if k == 0 { 9_000.0 } else if k % 50 == 7 { 2_000.0 + rnd(7_000) as f64 } else { 20.0 + rnd(280) as f64 };
            let t = 3_210.0 + k as f64 * p_true + delay;
            if let Some(s) = fit.push(t) {
                out.push((t, s));
            }
        }
        assert!(out.len() >= 115, "{}", out.len());
        for (i, (t, (anchor, period))) in out.iter().enumerate() {
            // Each anchor is a true vblank (within the smallest wake delay) close to its time;
            // the first seconds' period is only good to ~50 ppm, so their projection may be off
            // by tens of us.
            let k = ((anchor - 3_210.0) / p_true).round();
            let err = anchor - (3_210.0 + k * p_true);
            if i < 5 {
                assert!(err.abs() < 150.0, "anchor err {err} at {i}");
            } else {
                assert!(err >= -5.0 && err < 120.0, "anchor err {err} at {i}");
            }
            assert!((t - anchor).abs() < 2.0 * p_true, "{t} {anchor}");
            assert!((period / p_true - 1.0).abs() < 2e-4, "{period}");
        }
        // After two minutes the period is sub-ppm.
        let (_, (_, p_end)) = out.last().unwrap();
        assert!((p_end / p_true - 1.0).abs() < 1e-6, "{p_end} vs {p_true}");
        assert_eq!(fit.restarts, 0);
        // A refresh rate change (60 -> 59.94 Hz) restarts the fit instead of bending it.
        let mut fit = VbFit::default();
        let mut last = None;
        for k in 0..(60 * 20u64) {
            let p = if k < 600 { VSYNC_US } else { p_true };
            let t0 = if k < 600 { 0.0 } else { 600.0 * VSYNC_US - 600.0 * p_true };
            if let Some(s) = fit.push(t0 + k as f64 * p + 50.0) {
                last = Some(s);
            }
        }
        assert!(fit.restarts >= 1 && fit.restarts <= 2, "{}", fit.restarts);
        assert!((last.unwrap().1 / p_true - 1.0).abs() < 1e-5, "{last:?}");
        // Waits that return at once never give a grid (2 s of them).
        let mut fit = VbFit::default();
        assert!((0..200_000).all(|i| fit.push(i as f64 * 10.0).is_none()));
        let on_grid = |anchor: f64, base: f64| {
            let kk = ((anchor - base) / p_true).round();
            anchor - (base + kk * p_true)
        };
        // More than VB_MAX_PER_SEC wake-ups a second after an established fit are not vblanks:
        // no grid and no restart; clean 60 Hz after them publishes again on the true grid.
        let mut fit = VbFit::default();
        for k in 0..(60 * 10u64) {
            fit.push(3_210.0 + k as f64 * p_true + 20.0 + rnd(280) as f64);
        }
        let (p_before, r_before) = (fit.period, fit.restarts);
        assert!(p_before.is_some());
        let tf = 3_210.0 + 600.0 * p_true;
        for i in 0..2_500u64 {
            assert!(fit.push(tf + i as f64 * 1_200.0).is_none(), "burst wake-up {i} gave a grid");
        }
        assert_eq!((fit.period, fit.restarts), (p_before, r_before));
        let k0 = ((tf + 2_500.0 * 1_200.0 - 3_210.0) / p_true).ceil() as u64 + 1;
        let mut again = None;
        for k in k0..(k0 + 60 * 4) {
            if let Some(s) = fit.push(3_210.0 + k as f64 * p_true + 20.0 + rnd(280) as f64) {
                again = Some(s); // the last: the second mixing burst and 60 Hz may be rejected
            }
        }
        let e = on_grid(again.expect("publishes again after the burst").0, 3_210.0);
        assert!(e > -5.0 && e < 150.0, "anchor err after the burst {e}");
        // A later second (after an established fit) whose FIRST wake-up is 8.52 ms late (about
        // half a period plus the typical delay) and every 10th 4.5 ms late: the tick numbering
        // follows the typical wake-up, so no second is dropped and no anchor moves (with the old
        // linear median of offsets wrapped into (-p/2, p/2] this second is rejected).
        let mut fit = VbFit::default();
        let mut errs = Vec::new();
        let (mut bad_left, mut done_bad) = (0u32, false);
        for k in 0..(60 * 40u64) {
            if !done_bad && k >= 60 * 20 && fit.buf.is_empty() {
                bad_left = 61;
                done_bad = true;
            }
            // Inside the bad second the delays are fixed so the typical wake-ups split evenly
            // across the wrap seen from the late first one (100 us wraps, 250 us does not) with
            // the 4.5 ms ones between: a linear median lands on those.
            let delay = if bad_left == 61 {
                8_520.0
            } else if bad_left > 0 && k % 10 == 3 {
                4_500.0
            } else if bad_left > 0 {
                if k % 2 == 0 { 100.0 } else { 250.0 }
            } else {
                20.0 + rnd(280) as f64
            };
            bad_left = bad_left.saturating_sub(1);
            if let Some((anchor, period)) = fit.push(3_210.0 + k as f64 * p_true + delay) {
                errs.push((on_grid(anchor, 3_210.0), period));
            }
        }
        assert!(done_bad);
        assert_eq!((fit.restarts, fit.rejected), (0, 0));
        assert!(errs.len() >= 35, "{}", errs.len());
        for (i, (e, p)) in errs.iter().enumerate() {
            // as above: the first seconds' projection may be off by tens of us either way
            if i < 5 {
                assert!(e.abs() < 150.0, "anchor err {e} at {i}");
            } else {
                assert!(*e > -5.0 && *e < 150.0, "anchor err {e} at {i}");
            }
            assert!((p / p_true - 1.0).abs() < 2e-4, "{p}");
        }
        let p_end = errs.last().unwrap().1;
        assert!((p_end / p_true - 1.0).abs() < 2e-6, "{p_end}");
        // The same in the seeding second (no prediction yet to guard it; same fixed delays): the
        // first anchor stays on the vblank (this case pins the tick numbering; it does not tell
        // the circular median from the old one).
        let mut fit = VbFit::default();
        let mut first = None;
        for k in 0..(60 * 3u64) {
            let delay = if k == 0 {
                8_520.0
            } else if k % 10 == 3 {
                4_500.0
            } else if k % 2 == 0 {
                100.0
            } else {
                250.0
            };
            if let Some(s) = fit.push(3_210.0 + k as f64 * p_true + delay) {
                first.get_or_insert(s);
            }
        }
        let e = on_grid(first.unwrap().0, 3_210.0);
        assert!(e.abs() < 150.0, "seeding anchor err {e}");
        // The grid's phase moves by 5 ms at a second's start (a mode set at the same rate; each
        // second's own period stays right, so the 300 ppm check cannot see it): three seconds off
        // the prediction are dropped, the third restarts the fit, which re-locks on the new phase.
        let mut fit = VbFit::default();
        let (mut shift, mut shifted, mut last, mut none_after) = (0.0, false, None, 0u32);
        for k in 0..(60 * 30u64) {
            if !shifted && k >= 60 * 15 && fit.buf.is_empty() {
                shift = 5_000.0;
                shifted = true;
            }
            let before = fit.buf.len();
            match fit.push(3_210.0 + k as f64 * p_true + shift + 20.0 + rnd(280) as f64) {
                Some(s) => last = Some(s),
                None if shifted && before > 0 && fit.buf.is_empty() => none_after += 1,
                None => {}
            }
        }
        assert!(shifted);
        assert_eq!((fit.restarts, fit.rejected), (1, 3));
        assert_eq!(none_after, 3); // the 3 rejected seconds; the re-seeding second publishes
        let e = on_grid(last.unwrap().0, 8_210.0);
        assert!(e > -5.0 && e < 300.0, "anchor err after the move {e}");
        assert!((last.unwrap().1 / p_true - 1.0).abs() < 2e-4);
    }

    #[test]
    fn tierr_view_wait_guard() {
        // A 360 Hz panel (2778 us): one late call returns 300 us after a vblank; waiting again at
        // once blocks for nearly a period, so the guard never drops the grid (a fixed 2 ms sleep
        // after a short wait chained short waits at 330-400 Hz).
        let mut g = WaitGuard::default();
        let mut steps = vec![g.step(300.0)];
        for _ in 0..1_000 {
            steps.push(g.step(2_700.0));
            steps.push(g.step(150.0)); // the occasional late call
            steps.push(g.step(2_778.0));
        }
        assert_eq!(steps[0], WaitStep::Skip);
        assert!(!steps.contains(&WaitStep::Drop) && !steps.contains(&WaitStep::Backoff));
        // A wait that never blocks: 9 skips, then the grid is dropped once, then back-off.
        let mut g = WaitGuard::default();
        let steps: Vec<WaitStep> = (0..13).map(|_| g.step(5.0)).collect();
        assert!(steps[..9].iter().all(|s| *s == WaitStep::Skip));
        assert_eq!(&steps[9..], &[WaitStep::Drop, WaitStep::Backoff, WaitStep::Backoff, WaitStep::Backoff]);
        // The panel comes back: the first real wait is used again.
        assert_eq!(g.step(16_683.0), WaitStep::Use);
        assert_eq!(g.step(500.0), WaitStep::Skip);
    }

    #[test]
    fn tierr_view_kmt_vblank() {
        // The panel's vblank wait on this machine: consecutive wake-ups one period apart.
        #[cfg(windows)]
        match kmt::Vblank::open() {
            Some(v) => {
                let t0 = Instant::now();
                let ts: Vec<f64> = (0..40).filter(|_| v.wait()).map(|_| t0.elapsed().as_secs_f64() * 1e6).collect();
                assert_eq!(ts.len(), 40);
                let mut d: Vec<f64> = ts.windows(2).map(|w| w[1] - w[0]).collect();
                d.sort_by(|a, b| a.partial_cmp(b).unwrap());
                let med = d[d.len() / 2];
                assert!(med > 4_000.0 && med < 50_000.0, "median vblank interval {med} us");
                eprintln!("KMT vblank: median interval {med:.1} us, min {:.1}, max {:.1}", d[0], d[d.len() - 1]);
            }
            None => eprintln!("KMT vblank: not available here"),
        }
    }

    #[test]
    fn tierr_view_dwm_sample() {
        // The struct size dwmapi expects (cbSize), and a live sample where DWM composes.
        #[cfg(windows)]
        assert_eq!(dwm::TIMING_INFO_SIZE, 4 + 8 + 8 + 8 + 8 + 8 + 4 + 8 + 8 + 4 + 8 + 8 + 4 + 8 + 4 + 8 + 4 + 8 + 4 + 21 * 8);
        let t0 = Instant::now();
        std::thread::sleep(Duration::from_millis(50));
        match sample_vblank(t0) {
            Some(s) => {
                assert!(s.period_us > 4_000.0 && s.period_us < 50_000.0, "{s:?}");
                // qpcVBlank is often the coming vblank (seen on ALZAPC: 14 ms ahead), so up to two periods ahead is accepted.
                assert!(s.age_us > -2.0 * s.period_us && s.anchor_us > 0.0 && s.anchor_us < 1_000_000.0, "{s:?}");
                assert!(s.rate_num > 0 && s.rate_den > 0, "{s:?}");
                eprintln!("DWM sample: {s:?}");
            }
            None => eprintln!("DWM sample: none (no composition here)"),
        }
    }

    // Fixtures: lines copied verbatim from a real b23 viewer log on this machine
    // (C:\RustDeskBuild\latency\history\b23test\RustDesk_rCURRENT.log, 2026-12-01 18:06, peer
    // 240968548, internet lane wan4). The 1187/1188 viewer logs (dm-1188.txt) are not on this
    // machine. The READY line's `caps=` field is b30's (viewer.rs format string), appended.
    const CLIENT_LINE: &str = "[2026-12-01 18:06:58.628723 +01:00] INFO [src\\client\\latency.rs:783] LATENCY client display=0 codec=H265 hw=true pacing=on fps=26.6 net+server(est)=44.5/99.5/116.3 queue=0.0/8.7/22.6 decode=4.8/6.9/27.5 to_ui=0.2/0.4/1.6 ui_take=n/a total_to_ui(est)=49.4/91.7/109.2 offset_err<=23.0ms queue_len=3 ui_dropped=0 ui_replaced=0 rtt_min=46ms rx_fps=17.8 dec_fps=17.8 shown_fps=16.2 skip=8 decode_skip=1.9/1.9/1.9 decode_skip_conv=5.1/7.6/7.6 noout=1 owed_lost=0 recheck_rej=7 rej_before=1 shown_gap=18.0/198.7/455.8 gap50=23 gap_long=0 gap_max_ms=455 late=15.3/64.3/79.2 would_late_17=64 would_late_33=31 close8=37 discard=0 dec_fail=0 via=Relay render=texture";
    const WINDOW_LINE: &str = "[2026-12-01 18:06:57.842851 +01:00] INFO [src\\udp_video\\viewer.rs:1600] UDPVIDEO viewer peer=240968548 lane=81aa71e763ba404f mode=live win_s=5.0 frames=101 lost=0 gated=0 frag_miss=0 dgrams=1270/1270 loss_pct=0.00 reorder=0/0 dup=0 late=0 bad=0 drop=0/0/0/0 shown=101 held=0/0 stale=0 gated_app=0 kf_req=0 lost_fixed=0 tcp_drop=0 rp=0 fix_ms=- owd_var_ms=18.8/54.6/81.6 asm_ms=0.1/31.1/65.3 rtt_ms=60.9/104.5/113.8 pings=25/25 acks=187 rx_err=0 fec_rec=0 fec_unrec=0 fec_shards=0 parity=270 slow=0 key_lost=0 rx_gap_max_ms=267";
    const ACCEPTED_LINE: &str = "[2026-12-01 18:06:52.839613 +01:00] INFO [src\\udp_video\\viewer.rs:1079] UDPVIDEO viewer peer=240968548 accepted lane=81aa71e763ba404f mode=live host=87.97.82.167:21120 local=0.0.0.0:57809 every=2 timeout_ms=1000 fec=20 path=wan4 max_datagram=1024";
    const LIVE_LINE: &str = "[2026-12-01 18:06:53.290222 +01:00] INFO [src\\udp_video\\viewer.rs:1143] UDPVIDEO viewer peer=240968548 live lane=81aa71e763ba404f epoch=0 held=0 closed=false";
    const TCP_LINE: &str = "[2026-12-01 18:07:12.002904 +01:00] INFO [src\\udp_video\\viewer.rs:1199] UDPVIDEO viewer peer=240968548 live lane=81aa71e763ba404f back on TCP: key frame awaited on displays [0]";
    const CLOSED_LINE: &str = "[2026-12-01 18:07:12.002867 +01:00] INFO [src\\udp_video\\viewer.rs:1011] UDPVIDEO viewer peer=240968548 closed lane=81aa71e763ba404f: host stopped live lane: sustained loss: 4 key frames in 5 s (last: request for display 0 frames 488..=488) (in_band=true)";
    const READY_LINE: &str = "[2026-12-01 18:06:52.874041 +01:00] INFO [src\\udp_video\\viewer.rs:1333] UDPVIDEO viewer peer=240968548 ready lane=81aa71e763ba404f after_ms=33 hellos=2 caps=18";

    #[test]
    fn b30_tierr_view_client_line_parse() {
        let c = parse_client_line(CLIENT_LINE).unwrap();
        assert_eq!(c.display, Some(0));
        assert_eq!((c.total_p50, c.total_p95, c.total_max), (Some(49.4), Some(91.7), Some(109.2)));
        assert_eq!((c.rfps, c.dfps, c.sfps), (Some(17.8), Some(17.8), Some(16.2)));
        assert_eq!(c.hw.as_deref(), Some("true"));
        assert_eq!(c.codec.as_deref(), Some("H265"));
        assert_eq!(c.render.as_deref(), Some("texture"));
        assert_eq!(c.via.as_deref(), Some("Relay"));
        // unknown keys are kept
        assert_eq!(c.kv["gap_max_ms"], "455");
        assert!(!c.kv.contains_key("offset_err<"));
        assert!(parse_client_line(WINDOW_LINE).is_none());
        // The quality JSON entry (what on_quality gets) flattens through the same parser.
        let qs = crate::client::QualityStatus {
            latency: Some(json!({"0": {"seq": 7, "line": CLIENT_LINE, "total": 49.4, "rfps": 17.8, "dfps": 17.8, "sfps": 16.2}}).to_string()),
            ..Default::default()
        };
        let tap = Tap::new(Instant::now());
        tap.on_quality(&qs);
        tap.on_quality(&qs); // same (display, seq): deduplicated
        let w = tap.snapshot(5.0, None);
        let l = w["latency"].as_array().unwrap();
        assert_eq!(l.len(), 1);
        assert_eq!(l[0]["total_p95"], 91.7);
        assert_eq!(l[0]["display"], 0);
        assert_eq!(l[0]["via"], "Relay");
    }

    #[test]
    fn b30_tierr_view_lane_window_parse() {
        let (ev, kv) = parse_lane_event(WINDOW_LINE).unwrap();
        assert_eq!(ev, "window");
        assert_eq!(kv["rtt_ms"], "60.9/104.5/113.8");
        assert_eq!(split3(kv["rtt_ms"].as_str().unwrap()), (Some(60.9), Some(104.5), Some(113.8)));
        assert_eq!(kv["lane"], "81aa71e763ba404f");
        assert_eq!(kv["loss_pct"], "0.00");
        assert_eq!(kv["fec_rec"], "0");
        assert_eq!(kv["owd_var_ms"], "18.8/54.6/81.6");
        let (ev, kv) = parse_lane_event(ACCEPTED_LINE).unwrap();
        assert_eq!(ev, "accepted");
        assert_eq!(kv["path"], "wan4");
        assert_eq!(parse_lane_event(LIVE_LINE).unwrap().0, "live");
        assert_eq!(parse_lane_event(TCP_LINE).unwrap().0, "tcp");
        assert_eq!(parse_lane_event(CLOSED_LINE).unwrap().0, "closed");
        let (ev, kv) = parse_lane_event(READY_LINE).unwrap();
        assert_eq!(ev, "ready");
        assert_eq!(kv["caps"], "18");
        assert!(parse_lane_event(CLIENT_LINE).is_none());
        let tap = Tap::new(Instant::now());
        for l in [ACCEPTED_LINE, READY_LINE, LIVE_LINE, WINDOW_LINE, CLOSED_LINE, TCP_LINE] {
            tap.on_line(l);
        }
        let w = tap.snapshot(5.0, None);
        assert_eq!(w["lane_windows"].as_array().unwrap().len(), 1);
        let evs: Vec<&str> = w["lane_events"].as_array().unwrap().iter().map(|e| e["ev"].as_str().unwrap()).collect();
        assert_eq!(evs, vec!["accepted", "ready", "live", "closed", "tcp"]);
        assert_eq!(w["lane_events"][0]["path"], "wan4");
    }
}
