//! DWM composition timing and QPC for the viewer release gate (`client::release_gate`).
//!
//! `DwmGetCompositionTimingInfo(NULL, ..)` gives the desktop's refresh rate as DWM reports it
//! (`rateRefresh`, which Flutter's Windows embedder re-reads on every `OnVsync` to compute its
//! frame interval) and the QPC time of the last vblank. The packed `DWM_TIMING_INFO` below is a
//! field-for-field copy of the one in `src/agent/view_metrics.rs` (Tier R, left untouched in
//! phase 1; the dedupe is deferred). The layout test in `release_gate` guards the copy.

#[repr(C, packed(1))]
#[derive(Clone, Copy, Default)]
pub(crate) struct UnsignedRatio {
    pub num: u32,
    pub den: u32,
}

// DWM_TIMING_INFO (dwmapi.h, 1-byte packed), field for field as windows-rs 0.61 declares it.
#[repr(C, packed(1))]
#[derive(Clone, Copy, Default)]
#[allow(non_snake_case)]
pub(crate) struct DwmTimingInfo {
    pub cbSize: u32,
    pub rateRefresh: UnsignedRatio,
    pub qpcRefreshPeriod: u64,
    pub rateCompose: UnsignedRatio,
    pub qpcVBlank: u64,
    pub cRefresh: u64,
    pub cDXRefresh: u32,
    pub qpcCompose: u64,
    pub cFrame: u64,
    pub cDXPresent: u32,
    pub cRefreshFrame: u64,
    pub cFrameSubmitted: u64,
    pub cDXPresentSubmitted: u32,
    pub cFrameConfirmed: u64,
    pub cDXPresentConfirmed: u32,
    pub cRefreshConfirmed: u64,
    pub cDXRefreshConfirmed: u32,
    pub cFramesLate: u64,
    pub cFramesOutstanding: u32,
    pub cFrameDisplayed: u64,
    pub qpcFrameDisplayed: u64,
    pub cRefreshFrameDisplayed: u64,
    pub cFrameComplete: u64,
    pub qpcFrameComplete: u64,
    pub cFramePending: u64,
    pub qpcFramePending: u64,
    pub cFramesDisplayed: u64,
    pub cFramesComplete: u64,
    pub cFramesPending: u64,
    pub cFramesAvailable: u64,
    pub cFramesDropped: u64,
    pub cFramesMissed: u64,
    pub cRefreshNextDisplayed: u64,
    pub cRefreshNextPresented: u64,
    pub cRefreshesDisplayed: u64,
    pub cRefreshesPresented: u64,
    pub cRefreshStarted: u64,
    pub cPixelsReceived: u64,
    pub cPixelsDrawn: u64,
    pub cBuffersEmpty: u64,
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

/// `sizeof(DWM_TIMING_INFO)`: 292 bytes.
pub const TIMING_INFO_SIZE: usize = std::mem::size_of::<DwmTimingInfo>();

/// The fields of one `DwmGetCompositionTimingInfo` read the release gate uses.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DwmRead {
    /// `rateRefresh` (num/den Hz, as Flutter reads it).
    pub num: u32,
    pub den: u32,
    /// `qpcVBlank`: QPC time of the last vblank.
    pub qpc_vblank: u64,
    /// `qpcRefreshPeriod`, in QPC ticks.
    pub qpc_period: u64,
}

/// `DwmGetCompositionTimingInfo(NULL, ..)`; `Err(hr)` when it fails (`hr < 0`).
pub fn read() -> Result<DwmRead, i32> {
    let mut info = DwmTimingInfo {
        cbSize: TIMING_INFO_SIZE as u32,
        ..Default::default()
    };
    // hwnd NULL: the composition timing of the whole desktop (Windows 8.1+ requires NULL).
    let hr = unsafe { DwmGetCompositionTimingInfo(0, &mut info) };
    if hr < 0 {
        return Err(hr);
    }
    let rate = info.rateRefresh;
    Ok(DwmRead {
        num: rate.num,
        den: rate.den,
        qpc_vblank: info.qpcVBlank,
        qpc_period: info.qpcRefreshPeriod,
    })
}

/// `QueryPerformanceCounter` (0 if it fails, which it does not on XP and later).
pub fn qpc() -> i64 {
    let mut q = 0i64;
    unsafe {
        QueryPerformanceCounter(&mut q);
    }
    q
}

/// `QueryPerformanceFrequency` (fixed at boot); read once by the caller.
pub fn qpc_freq() -> i64 {
    let mut f = 0i64;
    unsafe {
        QueryPerformanceFrequency(&mut f);
    }
    f
}
