//! DirectComposition video overlay for the Flutter viewer (option `viewer-video-overlay`, off by
//! default). Pure part, tunables and the per-frame state machine: `client::video_overlay`. Plan:
//! `harness/tierr/presentmon/VIDEO-OVERLAY-PLAN.md` (M1); docs/LATENCY-METRICS.md "Viewer: DComp
//! video overlay".
//!
//! - **Compositor thread `ov-comp`** (one per process, started by the first overlay): owns every
//!   DComp object. `dcomp.dll` is loaded with `LoadLibraryExW(SYSTEM32)` + `GetProcAddress`
//!   (`DCompositionCreateDevice2` with a null rendering device), so librustdesk gets no static
//!   dcomp import. Every 50 ms it finds the viewer window (`hwnd=fg`: the single visible
//!   `RustdeskMultiWindow` of this process, foreground, not minimized, fullscreen, with one
//!   FLUTTERVIEW child, size stable 250 ms) and publishes per display whether the overlay may be
//!   on (it runs each display's UI check itself, so a display whose video thread went quiet is
//!   still judged; plus the session's dialog events and the DPI-scaled toolbar band). It
//!   attaches a display's swapchain under a topmost target (`CreateTargetForHwnd(top, TRUE)`):
//!   `root -> clip -> pos (offset) -> content (scale)`, probe edges on top
//!   (`video_overlay::layout`). It never touches a decoder device: to take a visual down it
//!   asks the display's video thread (`Slot::leave_req`), which re-feeds Flutter its own
//!   snapshot of the last presented frame and answers with `Msg::Leave`; the visual goes after
//!   the leave delay (`leave_delay_ns`), at once when the re-feed cannot reach Flutter (the view
//!   does not show the display, the session closed), without a re-feed when no answer comes in
//!   `ASK_TIMEOUT_NS`, at once when the video thread ended. It leaves when the window goes
//!   ineligible (incl. dialogs, the toolbar band and other windows of this process above the
//!   viewer), when the display has had no present for `idle_ms`, or on a compositor failure.
//!   The video thread waits for frames with a 50 ms timeout while a visual is up, so it serves
//!   the request without frames too.
//! - **`VideoOverlay`** (one per display video thread): the arm schedule, the state machine and
//!   the presenter. The presenter (DXGI/D3D11 calls only, on the decoder's device and immediate
//!   context) copies the decoded texture into a flip-model composition swapchain and presents
//!   it. The DXGI factory comes from the texture's device (`GetDevice` -> `IDXGIDevice` ->
//!   `GetAdapter` -> `GetParent`): no d3d11/dxgi import either.
//!
//! Anything unexpected falls back to the Flutter path (logged once per reason) until the next
//! decoder reset; anything ambiguous about the window keeps the overlay off (reason on the 5 s
//! line).

use crate::{
    client::{
        release_gate::steady_ns,
        video_overlay::{self as vo, Arm, Filter, Machine, Mode, OverlayTune, Phase, Rect, Step},
    },
    platform::windows_dwm_timing as dwm,
    udp_video::opt,
};
use hbb_common::log;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    ffi::c_void,
    sync::{
        atomic::{AtomicBool, AtomicI64, AtomicIsize, AtomicU64, Ordering},
        mpsc, Arc, Mutex, OnceLock,
    },
    time::{Duration, Instant},
};
use windows::{
    core::{Interface, BOOL, GUID, HRESULT, PCWSTR},
    Win32::{
        Foundation::{CloseHandle, HANDLE, HWND, LPARAM, POINT, RECT, WAIT_OBJECT_0},
        Graphics::{
            Direct3D11::{
                ID3D11Device, ID3D11DeviceContext, ID3D11RenderTargetView, ID3D11Texture2D,
                D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX, D3D11_TEXTURE2D_DESC,
            },
            DirectComposition::{
                IDCompositionDesktopDevice, IDCompositionRectangleClip,
                IDCompositionScaleTransform, IDCompositionTarget, IDCompositionVisual,
                IDCompositionVisual2, DCOMPOSITION_BITMAP_INTERPOLATION_MODE_LINEAR,
                DCOMPOSITION_BITMAP_INTERPOLATION_MODE_NEAREST_NEIGHBOR,
                DCOMPOSITION_BORDER_MODE_HARD,
            },
            Dxgi::{
                Common::{
                    DXGI_ALPHA_MODE_IGNORE, DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM,
                    DXGI_FORMAT_NV12, DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_SAMPLE_DESC,
                },
                IDXGIAdapter, IDXGIDevice, IDXGIFactory2, IDXGIOutput, IDXGIOutput2,
                IDXGIOutput3, IDXGISwapChain1, IDXGISwapChain2, IDXGISwapChainMedia,
                DXGI_FRAME_PRESENTATION_MODE_COMPOSED,
                DXGI_FRAME_PRESENTATION_MODE_COMPOSITION_FAILURE,
                DXGI_FRAME_PRESENTATION_MODE_NONE, DXGI_FRAME_PRESENTATION_MODE_OVERLAY,
                DXGI_FRAME_STATISTICS, DXGI_FRAME_STATISTICS_MEDIA, DXGI_PRESENT,
                DXGI_SCALING_STRETCH, DXGI_SWAP_CHAIN_DESC1,
                DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT,
                DXGI_SWAP_EFFECT_FLIP_DISCARD, DXGI_USAGE_RENDER_TARGET_OUTPUT,
            },
            Gdi::{
                ClientToScreen, GetMonitorInfoW, MapWindowPoints, MonitorFromWindow, HMONITOR,
                MONITORINFO, MONITOR_DEFAULTTONEAREST,
            },
        },
        System::Threading::{GetCurrentProcessId, WaitForSingleObjectEx},
        UI::WindowsAndMessaging::{
            EnumWindows, FindWindowExW, GetClassNameW, GetClientRect, GetCursorPos,
            GetForegroundWindow, GetWindow, GetWindowRect, GetWindowThreadProcessId, IsIconic,
            IsWindow, IsWindowVisible, GW_HWNDPREV, GW_OWNER,
        },
    },
};
use winapi::um::libloaderapi::{GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32};

/// Summary line period (with `log=1` or `enable-latency-log`).
pub const REPORT: Duration = Duration::from_secs(5);
/// Window discovery period of the compositor thread.
const POLL: Duration = Duration::from_millis(50);
/// The refresh period when DWM cannot tell (60 Hz).
const DEFAULT_REFRESH_NS: i64 = 16_666_667;
/// Probe border thickness (px) and probe swapchain size.
const PROBE_PX: i32 = 4;
const PROBE_SC: u32 = 8;
/// Present QPCs kept to match `GetFrameStatistics` (present -> display).
const PRESENT_RING: usize = 32;
/// Samples per report window (bounded memory).
const MAX_SAMPLES: usize = 4096;

/// Re-feeds a texture to Flutter (`InvokeUiSession::on_texture` of the display) when the view
/// still shows exactly this display (`video_overlay_shows`); whether it did. Called on the
/// display's video thread only (the plugin copies on the texture's device immediate context).
pub type Refeed = Arc<dyn Fn(*mut c_void) -> bool + Send + Sync>;
/// The UI part of the eligibility (`InvokeUiSession::video_overlay_check` plus the view style),
/// run by the compositor thread every poll.
pub type UiCheck = Arc<dyn Fn() -> Result<(), &'static str> + Send + Sync>;

// A COM pointer handed between the video thread and the compositor thread (DXGI and D3D11
// objects are free-threaded; DComp objects never leave the compositor thread).
struct SendCom<T>(T);
unsafe impl<T> Send for SendCom<T> {}

fn hr_of(e: &windows::core::Error) -> u32 {
    e.code().0 as u32
}

// ---- dcomp.dll ----

type CreateDevice2Fn =
    unsafe extern "system" fn(rendering: *mut c_void, iid: *const GUID, out: *mut *mut c_void) -> HRESULT;

/// `DCompositionCreateDevice2` from `%SystemRoot%\System32\dcomp.dll`, loaded once.
fn dcomp_create_device2() -> Option<CreateDevice2Fn> {
    static F: OnceLock<Option<usize>> = OnceLock::new();
    F.get_or_init(|| unsafe {
        let wide: Vec<u16> = "dcomp.dll".encode_utf16().chain(std::iter::once(0)).collect();
        let module =
            LoadLibraryExW(wide.as_ptr(), std::ptr::null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32);
        if module.is_null() {
            return None;
        }
        let f = GetProcAddress(module, b"DCompositionCreateDevice2\0".as_ptr() as _);
        (!f.is_null()).then_some(f as usize)
    })
    .map(|f| unsafe { std::mem::transmute::<usize, CreateDevice2Fn>(f) })
}

/// `GetDpiForWindow` (Windows 10 1607+), looked up at run time: a static import would keep
/// librustdesk from loading on older Windows. 96 when missing or failing.
fn dpi_for_window(hwnd: HWND) -> u32 {
    type F = unsafe extern "system" fn(HWND) -> u32;
    static P: OnceLock<Option<usize>> = OnceLock::new();
    let p = P.get_or_init(|| unsafe {
        let wide: Vec<u16> = "user32.dll".encode_utf16().chain(std::iter::once(0)).collect();
        let module =
            LoadLibraryExW(wide.as_ptr(), std::ptr::null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32);
        if module.is_null() {
            return None;
        }
        let f = GetProcAddress(module, b"GetDpiForWindow\0".as_ptr() as _);
        (!f.is_null()).then_some(f as usize)
    });
    match p {
        Some(f) => {
            let f = unsafe { std::mem::transmute::<usize, F>(*f) };
            match unsafe { f(hwnd) } {
                0 => 96,
                dpi => dpi,
            }
        }
        None => 96,
    }
}

// ---- Shared state of one display ----

struct Slot {
    key: u64,
    display: usize,
    refeed: Refeed,
    check: UiCheck,
    /// The UI session's dialog events (None: no Flutter UI).
    dialogs: Option<Arc<vo::DialogState>>,
    idle_ms: u32,
    top_px: u32,
    band: vo::BandMode,
    // Video thread -> compositor.
    /// Steady ns of the last present (0: none yet).
    last_present_ns: AtomicI64,
    // Compositor -> video thread.
    eligible: AtomicBool,
    attached: AtomicBool,
    /// A leave is under way (detach pending): no overlay frames are wanted until it is done.
    leaving: AtomicBool,
    /// The compositor asks the video thread to leave: re-feed its snapshot (on its own thread,
    /// the decoder's immediate context is its alone) and answer with `Msg::Leave`.
    leave_req: AtomicBool,
    off: Mutex<&'static str>,
    failed: Mutex<Option<String>>,
    hwnd: AtomicIsize,
}

enum Msg {
    Register(Arc<Slot>),
    Attach {
        key: u64,
        sc: SendCom<IDXGISwapChain1>,
        probe: Option<SendCom<IDXGISwapChain1>>,
        src: (u32, u32),
    },
    /// Detach: after the leave delay (the video thread re-fed or fed Flutter already), or at
    /// once (a wanted re-feed could not reach Flutter). Also the answer to `Slot::leave_req`.
    Leave { key: u64, immediate: bool },
    /// The video thread ended.
    Drop { key: u64 },
    /// A UI session closed: every visual leaves (at once when its view is gone).
    SessionClosed,
}

fn sender() -> mpsc::Sender<Msg> {
    static TX: OnceLock<Mutex<mpsc::Sender<Msg>>> = OnceLock::new();
    TX.get_or_init(|| {
        let (tx, rx) = mpsc::channel();
        let spawned = std::thread::Builder::new()
            .name("ov-comp".to_owned())
            .spawn(move || Compositor::new().run(rx));
        if let Err(e) = spawned {
            log::error!("LATENCY client overlay compositor thread failed: {e}");
        }
        Mutex::new(tx)
    })
    .lock()
    .unwrap()
    .clone()
}

static STARTED: AtomicBool = AtomicBool::new(false);

/// `flutter_ffi::session_close`, after the session was removed: every overlay visual leaves; a
/// visual whose view is gone (the closed session's) goes at once, any other after a re-feed.
/// No-op when the overlay never ran in this process.
pub fn session_closed() {
    if STARTED.load(Ordering::Acquire) {
        let _ = sender().send(Msg::SessionClosed);
    }
}

// ---- Compositor thread ----

/// What one discovery pass found about the viewer window.
#[derive(Clone, Copy, Default)]
struct Disc {
    facts: vo::WinFacts,
    top: isize,
    view_hwnd: isize,
    /// Client origin minus window origin of `top` (non-client offset, [A4]).
    nc: (i32, i32),
    /// The first of `facts.others` (for the window line).
    other: isize,
    /// `GetDpiForWindow(top)` (96 when unknown).
    dpi: u32,
}

struct Target {
    target: IDCompositionTarget,
    root: IDCompositionVisual2,
    users: usize,
}

struct ProbeVis {
    pos: IDCompositionVisual2,
    _content: IDCompositionVisual2,
    scale: IDCompositionScaleTransform,
}

struct Entry {
    hwnd: isize,
    clip: IDCompositionVisual2,
    pos: IDCompositionVisual2,
    content: IDCompositionVisual2,
    scale: IDCompositionScaleTransform,
    rclip: IDCompositionRectangleClip,
    probes: Vec<ProbeVis>,
    placement: Option<vo::Placement>,
    src: (u32, u32),
    leave: vo::LeaveAsk,
    _sc: IDXGISwapChain1,
    _probe_sc: Option<IDXGISwapChain1>,
}

struct Compositor {
    dev: Option<IDCompositionDesktopDevice>,
    slots: HashMap<u64, Arc<Slot>>,
    targets: HashMap<isize, Target>,
    entries: HashMap<u64, Entry>,
    disc: Disc,
    bands: HashMap<u64, vo::CursorBand>,
    dialog_gates: HashMap<u64, vo::DialogGate>,
    size: vo::SizeWatch,
    size_top: isize,
    last_poll: Option<Instant>,
    last_window_log: String,
    logged: HashSet<String>,
    pid: u32,
    freq: i64,
}

fn rect_of(r: &RECT) -> Rect {
    Rect::new(r.left, r.top, r.right, r.bottom)
}

fn class_of(hwnd: HWND) -> String {
    let mut buf = [0u16; 64];
    let n = unsafe { GetClassNameW(hwnd, &mut buf) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

struct EnumCtx {
    pid: u32,
    found: Vec<isize>,
    /// Every visible top-level window of this process.
    mine: Vec<isize>,
}

unsafe extern "system" fn enum_top(hwnd: HWND, lp: LPARAM) -> BOOL {
    let ctx = unsafe { &mut *(lp.0 as *mut EnumCtx) };
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    if pid == ctx.pid && unsafe { IsWindowVisible(hwnd) }.as_bool() {
        ctx.mine.push(hwnd.0 as isize);
        if class_of(hwnd) == vo::TOP_CLASS {
            ctx.found.push(hwnd.0 as isize);
        }
    }
    BOOL(1)
}

/// Visible top-level windows of this process (other than `top`) owned by `top`, or above it in
/// z-order on `monitor`: native dialogs and popups that are separate HWNDs. Flutter's own
/// dialogs and menus are drawn inside the FLUTTERVIEW and are not seen here.
unsafe fn other_windows(top: HWND, mine: &[isize], monitor: Rect) -> (usize, isize) {
    let mut above = HashSet::new();
    let mut w = top;
    for _ in 0..4096 {
        match unsafe { GetWindow(w, GW_HWNDPREV) } {
            Ok(prev) if !prev.is_invalid() => {
                above.insert(prev.0 as isize);
                w = prev;
            }
            _ => break,
        }
    }
    let (mut n, mut first) = (0, 0);
    for &h in mine {
        if h == top.0 as isize {
            continue;
        }
        let hw = HWND(h as *mut c_void);
        let owned = unsafe { GetWindow(hw, GW_OWNER) }.map_or(false, |o| o == top);
        if !owned && !above.contains(&h) {
            continue;
        }
        let mut r = RECT::default();
        if unsafe { GetWindowRect(hw, &mut r) }.is_err() {
            continue;
        }
        let r = rect_of(&r);
        if r.is_empty() || (!owned && !r.intersects(&monitor)) {
            continue;
        }
        n += 1;
        if first == 0 {
            first = h;
        }
    }
    (n, first)
}

/// `hwnd=fg` discovery (M1). The UI part of the facts is filled per display by the caller.
fn discover(pid: u32, dcomp: bool) -> Disc {
    let mut d = Disc::default();
    d.facts.dcomp = dcomp;
    let mut ctx = EnumCtx {
        pid,
        found: Vec::new(),
        mine: Vec::new(),
    };
    unsafe {
        let _ = EnumWindows(Some(enum_top), LPARAM(&mut ctx as *mut EnumCtx as isize));
    }
    d.facts.candidates = ctx.found.len();
    if ctx.found.len() != 1 {
        return d;
    }
    let top = HWND(ctx.found[0] as *mut c_void);
    d.top = ctx.found[0];
    unsafe {
        d.facts.fg = GetForegroundWindow() == top;
        d.facts.iconic = IsIconic(top).as_bool();
        let view_class: Vec<u16> = vo::VIEW_CLASS.encode_utf16().chain(std::iter::once(0)).collect();
        let first = FindWindowExW(Some(top), None, PCWSTR(view_class.as_ptr()), PCWSTR::null());
        if let Ok(view) = first {
            d.view_hwnd = view.0 as isize;
            d.facts.views = 1;
            if FindWindowExW(Some(top), Some(view), PCWSTR(view_class.as_ptr()), PCWSTR::null())
                .is_ok()
            {
                d.facts.views = 2;
            }
        }
        let mut rc = RECT::default();
        if GetClientRect(top, &mut rc).is_ok() {
            let mut o = POINT::default();
            let _ = ClientToScreen(top, &mut o);
            d.facts.client = rect_of(&rc).offset(o.x, o.y);
            let mut wr = RECT::default();
            if GetWindowRect(top, &mut wr).is_ok() {
                d.nc = (o.x - wr.left, o.y - wr.top);
            }
        }
        let mon = MonitorFromWindow(top, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if GetMonitorInfoW(mon, &mut mi).as_bool() {
            d.facts.monitor = rect_of(&mi.rcMonitor);
        }
        (d.facts.others, d.other) = other_windows(top, &ctx.mine, d.facts.monitor);
        d.dpi = dpi_for_window(top);
        if d.facts.views == 1 {
            let view = HWND(d.view_hwnd as *mut c_void);
            let mut vr = RECT::default();
            if GetClientRect(view, &mut vr).is_ok() {
                // The view's client origin in the top-level window's client coordinates: the
                // DComp target's coordinate space ([A4], checked with `probe=1`).
                let mut pts = [POINT::default()];
                MapWindowPoints(Some(view), Some(top), &mut pts);
                d.facts.view = vo::view_in_target((pts[0].x, pts[0].y), vr.right, vr.bottom);
            }
        }
    }
    d
}

impl Compositor {
    fn new() -> Self {
        Self {
            dev: None,
            slots: HashMap::new(),
            targets: HashMap::new(),
            entries: HashMap::new(),
            disc: Disc::default(),
            bands: HashMap::new(),
            dialog_gates: HashMap::new(),
            size: vo::SizeWatch::default(),
            size_top: 0,
            last_poll: None,
            last_window_log: String::new(),
            logged: HashSet::new(),
            pid: unsafe { GetCurrentProcessId() },
            freq: dwm::qpc_freq(),
        }
    }

    fn log_once(&mut self, msg: String) {
        if self.logged.len() < 256 && self.logged.insert(msg.clone()) {
            log::warn!("{msg}");
        }
    }

    fn run(mut self, rx: mpsc::Receiver<Msg>) {
        log::info!("LATENCY client overlay compositor start");
        loop {
            let now = Instant::now();
            let mut timeout = if self.slots.is_empty() {
                Duration::from_secs(3600)
            } else {
                POLL.saturating_sub(self.last_poll.map_or(POLL, |t| now - t))
            };
            let now_ns = self.now_ns();
            for e in self.entries.values() {
                if let Some(d) = e.leave.deadline() {
                    timeout = timeout.min(Duration::from_nanos((d - now_ns).max(0) as u64));
                }
            }
            match rx.recv_timeout(timeout) {
                Ok(msg) => self.handle(msg),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
            let now = Instant::now();
            if !self.slots.is_empty()
                && self.last_poll.map_or(true, |t| now - t >= POLL)
            {
                self.poll(now);
            }
            self.leave_due();
        }
    }

    fn now_ns(&self) -> i64 {
        steady_ns(dwm::qpc(), self.freq)
    }

    fn handle(&mut self, msg: Msg) {
        match msg {
            Msg::Register(slot) => {
                self.slots.insert(slot.key, slot);
                // Facts for the first frames.
                self.poll(Instant::now());
            }
            Msg::Attach { key, sc, probe, src } => self.attach(key, sc.0, probe.map(|p| p.0), src),
            Msg::Leave { key, immediate } => {
                let now_ns = self.now_ns();
                let delay = vo::leave_delay_ns(refresh_ns(self.freq));
                let now = match self.entries.get_mut(&key) {
                    Some(e) => e.leave.answer(now_ns, immediate, delay),
                    None => false,
                };
                if let Some(s) = self.slots.get(&key) {
                    s.leave_req.store(false, Ordering::Release);
                    if self.entries.contains_key(&key) {
                        s.leaving.store(true, Ordering::Release);
                    }
                }
                if now {
                    self.detach(key);
                }
            }
            Msg::Drop { key } => {
                // The video thread ended (session closing): nothing re-feeds any more.
                self.detach(key);
                self.slots.remove(&key);
                self.bands.remove(&key);
                self.dialog_gates.remove(&key);
                if self.slots.is_empty() {
                    // Nothing left to show: the device goes too (a new overlay makes another).
                    self.dev = None;
                }
            }
            Msg::SessionClosed => {
                // Called after the session was removed: the video thread's re-feed fails for the
                // closed session's view (its visual goes at once); a visual of a session still
                // alive leaves after a re-feed; no answer: gone after ASK_TIMEOUT_NS.
                let keys: Vec<u64> = self.entries.keys().copied().collect();
                for k in keys {
                    self.leave(k, "session_closed");
                }
                for s in self.slots.values() {
                    // Ineligible until the next poll runs the UI check again.
                    s.eligible.store(false, Ordering::Release);
                    *s.off.lock().unwrap() = "session_closed";
                }
            }
        }
    }

    fn poll(&mut self, now: Instant) {
        self.last_poll = Some(now);
        let mut d = discover(self.pid, dcomp_create_device2().is_some());
        if d.top != self.size_top {
            self.size = vo::SizeWatch::default();
            self.size_top = d.top;
        }
        let now_ns = steady_ns(dwm::qpc(), self.freq);
        if d.top != 0 {
            d.facts.resizing = self.size.observe(now_ns, (d.facts.client.w(), d.facts.client.h()));
        }
        self.disc = d;
        let other = if d.other != 0 {
            format!("{:#x}:{}", d.other, class_of(HWND(d.other as *mut c_void)))
        } else {
            "-".to_owned()
        };
        let window = format!(
            "top={:#x} view={:#x} candidates={} fg={} iconic={} views={} client={} monitor={} view_rect={} nc={},{} others={} other={}",
            d.top,
            d.view_hwnd,
            d.facts.candidates,
            d.facts.fg as u8,
            d.facts.iconic as u8,
            d.facts.views,
            d.facts.client,
            d.facts.monitor,
            d.facts.view,
            d.nc.0,
            d.nc.1,
            d.facts.others,
            other,
        );
        // The window as found, when it changes (resizes show once per settled size).
        if window != self.last_window_log && !d.facts.resizing {
            log::info!("LATENCY client overlay window {window}");
            self.last_window_log = window;
        }
        let cursor = unsafe {
            let mut p = POINT::default();
            GetCursorPos(&mut p).ok().map(|_| (p.x, p.y))
        };
        let slots: Vec<Arc<Slot>> = self.slots.values().cloned().collect();
        for slot in slots {
            let mut f = d.facts;
            // The UI check runs here, not on the video thread: a display whose thread went
            // quiet (display switch) is judged as fresh as one that gets frames.
            f.ui = (slot.check)();
            let band_px = vo::band_px(slot.top_px, d.dpi);
            let inside = vo::in_band(cursor, d.facts.client, band_px, slot.band);
            f.cursor_band = self.bands.entry(slot.key).or_default().observe(now_ns, inside);
            // Dialogs Rust raised (fixes-1): within this poll, as the other UI reasons.
            if let Some(dialogs) = slot.dialogs.as_ref() {
                let blocked = self.dialog_gates.entry(slot.key).or_default().observe(
                    vo::mono_ns(),
                    dialogs.facts(),
                    inside,
                    band_px > 0,
                );
                if blocked {
                    f.ui = Err("dialog");
                }
            }
            let verdict = vo::eligibility(&f);
            slot.hwnd.store(d.top, Ordering::Release);
            *slot.off.lock().unwrap() = verdict.err().unwrap_or("-");
            slot.eligible.store(verdict.is_ok(), Ordering::Release);
            let Some((e_hwnd, leaving, src, placement)) = self
                .entries
                .get(&slot.key)
                .map(|e| (e.hwnd, e.leave.leaving(), e.src, e.placement))
            else {
                continue;
            };
            if leaving {
                continue;
            }
            let last = slot.last_present_ns.load(Ordering::Acquire);
            let why = if e_hwnd != d.top {
                // Another (or no) window: the visual's window is not the viewer any more.
                Some("hwnd")
            } else if let Err(r) = verdict {
                Some(r)
            } else if vo::idle(now_ns, last, slot.idle_ms) {
                // No present for idle_ms: the video thread went quiet (display switch,
                // stalled stream); a visual never outlives its frames.
                Some("idle")
            } else {
                None
            };
            if let Some(why) = why {
                self.leave(slot.key, why);
            } else if let Some(p) = vo::fit(src.0, src.1, d.facts.view) {
                if placement != Some(p) {
                    let key = slot.key;
                    if let Err(err) = self.place(key, p).and_then(|_| self.commit()) {
                        self.fail(key, format!("place:{:#x}", hr_of(&err)));
                    }
                }
            }
        }
    }

    fn leave_due(&mut self) {
        let now_ns = self.now_ns();
        let due: Vec<(u64, bool)> = self
            .entries
            .iter()
            .filter(|(_, e)| e.leave.due(now_ns))
            .map(|(k, e)| (*k, e.leave.unanswered()))
            .collect();
        for (k, unanswered) in due {
            if unanswered {
                let display = self.slots.get(&k).map_or(usize::MAX, |s| s.display);
                log::info!(
                    "LATENCY client overlay leave display={display} reason=no_answer refeed=0 detach=now"
                );
            }
            self.detach(k);
        }
    }

    fn device(&mut self) -> Result<IDCompositionDesktopDevice, String> {
        if let Some(d) = &self.dev {
            return Ok(d.clone());
        }
        let Some(create) = dcomp_create_device2() else {
            return Err("no_dcomp".to_owned());
        };
        let mut p: *mut c_void = std::ptr::null_mut();
        let hr = unsafe { create(std::ptr::null_mut(), &IDCompositionDesktopDevice::IID, &mut p) };
        if hr.is_err() || p.is_null() {
            return Err(format!("dcomp_device:{:#x}", hr.0 as u32));
        }
        let dev = unsafe { IDCompositionDesktopDevice::from_raw(p) };
        self.dev = Some(dev.clone());
        Ok(dev)
    }

    fn commit(&self) -> windows::core::Result<()> {
        match &self.dev {
            Some(d) => unsafe { d.Commit() },
            None => Ok(()),
        }
    }

    /// Take `key`'s visual down: ask the display's video thread to re-feed Flutter its snapshot
    /// and answer (`Msg::Leave`): detach after the leave delay, at once when the re-feed could
    /// not reach Flutter, or without a re-feed when no answer comes in `ASK_TIMEOUT_NS`. The
    /// compositor never touches the decoder's device itself.
    fn leave(&mut self, key: u64, why: &str) {
        let now_ns = self.now_ns();
        let asked = match self.entries.get_mut(&key) {
            Some(e) => e.leave.ask(now_ns),
            None => return,
        };
        if !asked {
            return;
        }
        let Some(slot) = self.slots.get(&key).cloned() else {
            return self.detach(key);
        };
        slot.leaving.store(true, Ordering::Release);
        slot.leave_req.store(true, Ordering::Release);
        log::info!(
            "LATENCY client overlay leave display={} reason={why} asked=1",
            slot.display
        );
    }

    fn fail(&mut self, key: u64, reason: String) {
        let display = self.slots.get(&key).map_or(usize::MAX, |s| s.display);
        self.log_once(format!(
            "LATENCY client overlay fallback display={display} reason={reason} (compositor)"
        ));
        if let Some(s) = self.slots.get(&key) {
            *s.failed.lock().unwrap() = Some(reason);
        }
        // An entry that is up leaves with a re-feed; a half-built one never showed.
        self.leave(key, "fail");
    }

    fn attach(
        &mut self,
        key: u64,
        sc: IDXGISwapChain1,
        probe: Option<IDXGISwapChain1>,
        src: (u32, u32),
    ) {
        let Some(slot) = self.slots.get(&key).cloned() else {
            return;
        };
        if self.entries.contains_key(&key) {
            self.detach(key);
        }
        // Fresh facts: the window may have changed since the last poll.
        self.poll(Instant::now());
        if !slot.eligible.load(Ordering::Acquire) {
            return;
        }
        let top = self.disc.top;
        let Some(p) = vo::fit(src.0, src.1, self.disc.facts.view) else {
            return;
        };
        let dev = match self.device() {
            Ok(d) => d,
            Err(r) => return self.fail(key, r),
        };
        if !self.targets.contains_key(&top) {
            let made = unsafe {
                dev.CreateTargetForHwnd(HWND(top as *mut c_void), true)
                    .map_err(|e| format!("target:{:#x}", hr_of(&e)))
                    .and_then(|target| {
                        let root = dev
                            .CreateVisual()
                            .map_err(|e| format!("visual:{:#x}", hr_of(&e)))?;
                        target
                            .SetRoot(&root)
                            .map_err(|e| format!("set_root:{:#x}", hr_of(&e)))?;
                        Ok(Target {
                            target,
                            root,
                            users: 0,
                        })
                    })
            };
            match made {
                Ok(t) => {
                    self.targets.insert(top, t);
                }
                Err(r) => return self.fail(key, r),
            }
        }
        slot.leaving.store(false, Ordering::Release);
        slot.leave_req.store(false, Ordering::Release);
        let built = unsafe { self.build_entry(&dev, top, sc, probe, src) };
        let entry = match built {
            Ok(e) => e,
            Err(e) => {
                self.drop_target_if_unused(top);
                return self.fail(key, format!("attach:{:#x}", hr_of(&e)));
            }
        };
        if let Some(t) = self.targets.get_mut(&top) {
            t.users += 1;
        }
        self.entries.insert(key, entry);
        if let Err(e) = self.place(key, p).and_then(|_| self.commit()) {
            return self.fail(key, format!("commit:{:#x}", hr_of(&e)));
        }
        slot.attached.store(true, Ordering::Release);
        let d = self.disc;
        log::info!(
            "LATENCY client overlay attach display={} hwnd={:#x} view={} nc={},{} src={}x{} dst={} scale={:.4}/{:.4} filter={} probe={}",
            slot.display,
            top,
            d.facts.view,
            d.nc.0,
            d.nc.1,
            src.0,
            src.1,
            p.dst,
            p.scale_x,
            p.scale_y,
            if p.filter == Filter::Nearest { "nearest" } else { "linear" },
            self.entries.get(&key).map_or(0, |e| e.probes.len()),
        );
    }

    unsafe fn build_entry(
        &self,
        dev: &IDCompositionDesktopDevice,
        top: isize,
        sc: IDXGISwapChain1,
        probe: Option<IDXGISwapChain1>,
        src: (u32, u32),
    ) -> windows::core::Result<Entry> {
        // root -> clip (rect clip) -> pos (offset) -> content (scale): DComp applies a visual's
        // transform after its offset, so the two never share a visual (`vo::layout`).
        let root = &self.targets.get(&top).expect("target made above").root;
        let clip = dev.CreateVisual()?;
        let pos = dev.CreateVisual()?;
        let content = dev.CreateVisual()?;
        let scale = dev.CreateScaleTransform()?;
        let rclip = dev.CreateRectangleClip()?;
        content.SetContent(&sc)?;
        content.SetTransform(&scale)?;
        content.SetBorderMode(DCOMPOSITION_BORDER_MODE_HARD)?;
        pos.AddVisual(&content, true, None::<&IDCompositionVisual>)?;
        clip.SetClip(&rclip)?;
        clip.AddVisual(&pos, true, None::<&IDCompositionVisual>)?;
        // insertAbove=TRUE with no reference: the bottom of the root's children.
        root.AddVisual(&clip, true, None::<&IDCompositionVisual>)?;
        let mut probes = Vec::new();
        if let Some(psc) = probe.as_ref() {
            for _ in 0..4 {
                let ppos = dev.CreateVisual()?;
                let pc = dev.CreateVisual()?;
                let s = dev.CreateScaleTransform()?;
                pc.SetContent(psc)?;
                pc.SetTransform(&s)?;
                pc.SetBorderMode(DCOMPOSITION_BORDER_MODE_HARD)?;
                ppos.AddVisual(&pc, true, None::<&IDCompositionVisual>)?;
                // insertAbove=FALSE with no reference: the top, above the video (com-2).
                root.AddVisual(&ppos, false, None::<&IDCompositionVisual>)?;
                probes.push(ProbeVis {
                    pos: ppos,
                    _content: pc,
                    scale: s,
                });
            }
        }
        Ok(Entry {
            hwnd: top,
            clip,
            pos,
            content,
            scale,
            rclip,
            probes,
            placement: None,
            src,
            leave: vo::LeaveAsk::default(),
            _sc: sc,
            _probe_sc: probe,
        })
    }

    fn place(&mut self, key: u64, p: vo::Placement) -> windows::core::Result<()> {
        let Some(e) = self.entries.get_mut(&key) else {
            return Ok(());
        };
        let l = vo::layout(&p, PROBE_SC, PROBE_PX);
        unsafe {
            // Offset on pos only, scale on content only.
            e.pos.SetOffsetX2(l.pos.offset.0)?;
            e.pos.SetOffsetY2(l.pos.offset.1)?;
            e.content.SetOffsetX2(l.content.offset.0)?;
            e.content.SetOffsetY2(l.content.offset.1)?;
            e.scale.SetScaleX2(l.content.scale.0)?;
            e.scale.SetScaleY2(l.content.scale.1)?;
            e.content.SetBitmapInterpolationMode(match p.filter {
                Filter::Nearest => DCOMPOSITION_BITMAP_INTERPOLATION_MODE_NEAREST_NEIGHBOR,
                Filter::Linear => DCOMPOSITION_BITMAP_INTERPOLATION_MODE_LINEAR,
            })?;
            e.rclip.SetLeft2(l.clip.left as f32)?;
            e.rclip.SetTop2(l.clip.top as f32)?;
            e.rclip.SetRight2(l.clip.right as f32)?;
            e.rclip.SetBottom2(l.clip.bottom as f32)?;
            // Probe: a magenta frame on the view's edges (top, bottom, left, right), above the
            // video; unscaled offsets on each probe's pos visual.
            for (v, (pos, content)) in e.probes.iter().zip(l.probes) {
                v.pos.SetOffsetX2(pos.offset.0)?;
                v.pos.SetOffsetY2(pos.offset.1)?;
                v.scale.SetScaleX2(content.scale.0)?;
                v.scale.SetScaleY2(content.scale.1)?;
            }
        }
        e.placement = Some(p);
        Ok(())
    }

    fn drop_target_if_unused(&mut self, hwnd: isize) {
        if self.targets.get(&hwnd).map_or(false, |t| t.users == 0) {
            if let Some(t) = self.targets.remove(&hwnd) {
                // No visual tree left on the window: Flutter's own presentation is as without
                // the overlay (the `flutter` arm must not run under an empty target).
                unsafe {
                    if IsWindow(Some(HWND(hwnd as *mut c_void))).as_bool() {
                        let _ = t.target.SetRoot(None::<&IDCompositionVisual>);
                    }
                }
            }
        }
    }

    fn detach(&mut self, key: u64) {
        let Some(e) = self.entries.remove(&key) else {
            if let Some(s) = self.slots.get(&key) {
                s.attached.store(false, Ordering::Release);
                s.leaving.store(false, Ordering::Release);
            }
            return;
        };
        if let Some(t) = self.targets.get_mut(&e.hwnd) {
            unsafe {
                let _ = t.root.RemoveVisual(&e.clip);
                for v in &e.probes {
                    let _ = t.root.RemoveVisual(&v.pos);
                }
            }
            t.users = t.users.saturating_sub(1);
        }
        self.drop_target_if_unused(e.hwnd);
        if let Err(err) = self.commit() {
            let display = self.slots.get(&key).map_or(usize::MAX, |s| s.display);
            self.log_once(format!(
                "LATENCY client overlay detach display={display} commit failed {:#x}",
                hr_of(&err)
            ));
        }
        drop(e);
        if let Some(s) = self.slots.get(&key) {
            s.attached.store(false, Ordering::Release);
            s.leaving.store(false, Ordering::Release);
            s.leave_req.store(false, Ordering::Release);
        }
    }
}

fn refresh_ns(freq: i64) -> i64 {
    match dwm::read() {
        Ok(r) if r.qpc_period > 0 && freq > 0 => {
            let ns = steady_ns(r.qpc_period.min(i64::MAX as u64) as i64, freq);
            if (2_000_000..=100_000_000).contains(&ns) {
                ns
            } else {
                DEFAULT_REFRESH_NS
            }
        }
        _ => DEFAULT_REFRESH_NS,
    }
}

// ---- Presenter (video thread) ----

struct Presenter {
    device: ID3D11Device,
    ctx: ID3D11DeviceContext,
    sc: IDXGISwapChain1,
    media: Option<IDXGISwapChainMedia>,
    back: ID3D11Texture2D,
    waitable: HANDLE,
    size: (u32, u32),
    format: DXGI_FORMAT,
    probe: Option<IDXGISwapChain1>,
    /// The overlay's own copy of the last presented frame (same device, size and format):
    /// the only texture ever re-fed to Flutter. Never a decoder ring slot (later decodes,
    /// GDR-hidden ones too, overwrite those); dropped with the presenter (decoder reset,
    /// size/format/device change), so no texture or device of a gone decoder stays pinned.
    snap: ID3D11Texture2D,
    ring: VecDeque<(u32, i64)>,
    last_stats: Option<(u32, u32)>,
}

impl Drop for Presenter {
    fn drop(&mut self) {
        if !self.waitable.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.waitable);
            }
        }
    }
}

struct Presented {
    wait: Duration,
    qpc: i64,
    busy: bool,
    disp_us: Option<u32>,
    disc: u32,
}

fn composition_swapchain(
    factory: &IDXGIFactory2,
    device: &ID3D11Device,
    w: u32,
    h: u32,
    format: DXGI_FORMAT,
    buffers: u32,
    waitable: bool,
) -> windows::core::Result<IDXGISwapChain1> {
    let desc = DXGI_SWAP_CHAIN_DESC1 {
        Width: w,
        Height: h,
        Format: format,
        Stereo: BOOL(0),
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
        BufferCount: buffers,
        Scaling: DXGI_SCALING_STRETCH,
        SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
        AlphaMode: DXGI_ALPHA_MODE_IGNORE,
        Flags: if waitable {
            DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT.0 as u32
        } else {
            0
        },
    };
    unsafe { factory.CreateSwapChainForComposition(device, &desc, None::<&IDXGIOutput>) }
}

impl Presenter {
    unsafe fn new(
        tex: &ID3D11Texture2D,
        desc: &D3D11_TEXTURE2D_DESC,
        tune: &OverlayTune,
    ) -> Result<(Self, IDXGIAdapter), String> {
        let e = |what: &str| {
            let what = what.to_owned();
            move |err: windows::core::Error| format!("{what}:{:#x}", hr_of(&err))
        };
        let device = tex.GetDevice().map_err(e("get_device"))?;
        let adapter = device
            .cast::<IDXGIDevice>()
            .and_then(|d| d.GetAdapter())
            .map_err(e("adapter"))?;
        let factory: IDXGIFactory2 = adapter.GetParent().map_err(e("factory2"))?;
        let sc = composition_swapchain(
            &factory,
            &device,
            desc.Width,
            desc.Height,
            desc.Format,
            tune.buffers(),
            true,
        )
        .map_err(e("swapchain"))?;
        let sc2: IDXGISwapChain2 = sc.cast().map_err(e("swapchain2"))?;
        sc2.SetMaximumFrameLatency(tune.latency())
            .map_err(e("max_latency"))?;
        let waitable = sc2.GetFrameLatencyWaitableObject();
        let ctx = device.GetImmediateContext().map_err(e("context"))?;
        let back: ID3D11Texture2D = sc.GetBuffer(0).map_err(e("buffer"))?;
        // The snapshot: the decoded texture's description (what the Flutter plugin already
        // copies from) without a keyed mutex, on the same device.
        let mut sd = *desc;
        sd.MiscFlags &= !(D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX.0 as u32);
        let mut snap: Option<ID3D11Texture2D> = None;
        device
            .CreateTexture2D(&sd, None, Some(&mut snap))
            .map_err(e("snapshot"))?;
        let snap = snap.ok_or_else(|| "snapshot:null".to_owned())?;
        let media = sc.cast::<IDXGISwapChainMedia>().ok();
        let probe = if tune.probe {
            // An 8x8 magenta swapchain, presented once (the border visuals scale it).
            let p = composition_swapchain(
                &factory,
                &device,
                PROBE_SC,
                PROBE_SC,
                DXGI_FORMAT_B8G8R8A8_UNORM,
                2,
                false,
            )
            .map_err(e("probe_swapchain"))?;
            let bb: ID3D11Texture2D = p.GetBuffer(0).map_err(e("probe_buffer"))?;
            let mut rtv: Option<ID3D11RenderTargetView> = None;
            device
                .CreateRenderTargetView(&bb, None, Some(&mut rtv))
                .map_err(e("probe_rtv"))?;
            if let Some(rtv) = rtv {
                ctx.ClearRenderTargetView(&rtv, &[1.0, 0.0, 1.0, 1.0]);
            }
            p.Present(0, DXGI_PRESENT::default())
                .ok()
                .map_err(e("probe_present"))?;
            Some(p)
        } else {
            None
        };
        Ok((
            Self {
                device,
                ctx,
                sc,
                media,
                back,
                waitable,
                size: (desc.Width, desc.Height),
                format: desc.Format,
                probe,
                snap,
                ring: VecDeque::with_capacity(PRESENT_RING),
                last_stats: None,
            },
            adapter,
        ))
    }

    unsafe fn present(&mut self, tex: &ID3D11Texture2D) -> Result<Presented, String> {
        // Ordered after the decoder's VideoProcessor blit on the same (multithread-protected)
        // immediate context.
        self.ctx.CopyResource(&self.back, tex);
        // M1 arms never wait on the waitable: polled (and consumed) only to count frames that
        // arrive while the queue is full (`busy`).
        let busy = !self.waitable.is_invalid()
            && WaitForSingleObjectEx(self.waitable, 0, false) != WAIT_OBJECT_0;
        let qpc = dwm::qpc();
        let t = Instant::now();
        let hr = self.sc.Present(0, DXGI_PRESENT::default());
        let took = t.elapsed();
        if hr.is_err() {
            return Err(format!("present:{:#x}", hr.0 as u32));
        }
        if let Ok(n) = self.sc.GetLastPresentCount() {
            if self.ring.len() >= PRESENT_RING {
                self.ring.pop_front();
            }
            self.ring.push_back((n, qpc));
        }
        // Present -> display of the newest displayed present (frame statistics, flip model).
        let mut disp_us = None;
        let mut disc = 0;
        let mut fs = DXGI_FRAME_STATISTICS::default();
        if self.sc.GetFrameStatistics(&mut fs).is_ok() && fs.PresentCount != 0 {
            let cur = (fs.PresentCount, fs.PresentRefreshCount);
            if let Some(prev) = self.last_stats {
                if cur.0 != prev.0 {
                    disc = vo::superseded(prev, cur);
                    if let Some((_, q)) = self.ring.iter().find(|(n, _)| *n == fs.PresentCount) {
                        let d = fs.SyncQPCTime - q;
                        let freq = dwm::qpc_freq();
                        if d >= 0 && freq > 0 {
                            let us = (d as i128 * 1_000_000 / freq as i128) as i64;
                            if us < 1_000_000 {
                                disp_us = Some(us as u32);
                            }
                        }
                    }
                }
            }
            self.last_stats = Some(cur);
        }
        // The snapshot for a re-feed: after `Present` and its bookkeeping, off the path to the
        // screen. Presented frames only (a GDR-hidden decode never gets here).
        self.ctx.CopyResource(&self.snap, tex);
        // `Present` time above 1 ms counts as a wait (left out of decode time like the gate's).
        let wait = took.saturating_sub(Duration::from_millis(1));
        Ok(Presented {
            wait,
            qpc,
            busy,
            disp_us,
            disc,
        })
    }

    /// `GetFrameStatisticsMedia`: (CompositionMode, ApprovedPresentDuration).
    fn media(&self) -> (String, u32) {
        let Some(m) = self.media.as_ref() else {
            return ("na".to_owned(), 0);
        };
        let mut st = DXGI_FRAME_STATISTICS_MEDIA::default();
        match unsafe { m.GetFrameStatisticsMedia(&mut st) } {
            Ok(()) => {
                let mode = match st.CompositionMode {
                    DXGI_FRAME_PRESENTATION_MODE_COMPOSED => "COMPOSED".to_owned(),
                    DXGI_FRAME_PRESENTATION_MODE_OVERLAY => "OVERLAY".to_owned(),
                    DXGI_FRAME_PRESENTATION_MODE_NONE => "NONE".to_owned(),
                    DXGI_FRAME_PRESENTATION_MODE_COMPOSITION_FAILURE => "FAILURE".to_owned(),
                    m => format!("mode{}", m.0),
                };
                (mode, st.ApprovedPresentDuration)
            }
            Err(e) => (format!("err:{:#x}", hr_of(&e)), 0),
        }
    }
}

/// `IDXGIOutput2::SupportsOverlays` and `IDXGIOutput3::CheckOverlaySupport` (BGRA8, NV12) of
/// the output showing `hwnd`, on `adapter` (the decoder's). A short field for the 5 s line.
unsafe fn overlay_caps(
    adapter: &IDXGIAdapter,
    device: &ID3D11Device,
    hwnd: isize,
    display: usize,
) -> String {
    let mon: HMONITOR = MonitorFromWindow(HWND(hwnd as *mut c_void), MONITOR_DEFAULTTONEAREST);
    for i in 0..16 {
        let Ok(out) = adapter.EnumOutputs(i) else {
            break;
        };
        let Ok(desc) = out.GetDesc() else {
            continue;
        };
        if desc.Monitor != mon {
            continue;
        }
        let name_len = desc.DeviceName.iter().position(|c| *c == 0).unwrap_or(32);
        let name = String::from_utf16_lossy(&desc.DeviceName[..name_len]);
        let mpo = out
            .cast::<IDXGIOutput2>()
            .map_or("-".to_owned(), |o| (o.SupportsOverlays().as_bool() as u8).to_string());
        let check = |fmt| match out.cast::<IDXGIOutput3>() {
            Ok(o) => match o.CheckOverlaySupport(fmt, device) {
                Ok(flags) => format!("{flags:#x}"),
                Err(e) => format!("err{:#x}", hr_of(&e)),
            },
            Err(_) => "-".to_owned(),
        };
        let (bgra, nv12) = (
            check(DXGI_FORMAT_B8G8R8A8_UNORM),
            check(DXGI_FORMAT_NV12),
        );
        log::info!(
            "LATENCY client overlay caps display={display} output={name} mpo={mpo} bgra={bgra} nv12={nv12}"
        );
        return format!("mpo:{mpo},bgra:{bgra},nv12:{nv12}");
    }
    // The window's monitor is not on the decoder's adapter (hybrid GPU): composed for sure.
    log::info!("LATENCY client overlay caps display={display} output=- (not on the decoder's adapter)");
    "no_output".to_owned()
}

// ---- The video thread's overlay ----

#[derive(Default)]
struct Stats {
    frames: u64,
    pres: u64,
    disc: u64,
    busy: u64,
    fed: u64,
    wait_us: Vec<u32>,
    disp_us: Vec<u32>,
}

/// One display's overlay (video thread). None from `from_option` when the option is off.
pub struct VideoOverlay {
    display: usize,
    tune: OverlayTune,
    freq: i64,
    slot: Arc<Slot>,
    tx: mpsc::Sender<Msg>,
    m: Machine,
    pres: Option<Presenter>,
    rebuilds: u32,
    step: Step,
    /// A presenter-side exit (size/device change, failure, decoder reset) happened after this
    /// frame's gate decision: the gate is reset before the next one (com-4).
    pending_gate_reset: bool,
    arm: Arm,
    block: Option<i64>,
    block_start_ns: i64,
    now_ns: i64,
    pixelbuffer: bool,
    failed: Option<String>,
    st: Stats,
    report_since: Instant,
    log5: bool,
    logged: HashSet<String>,
    refresh_ns: i64,
    refresh_at: Option<Instant>,
    caps: Option<String>,
}

fn fmt_pp(v: &mut [u32]) -> String {
    vo::p50_p90(v).map_or("-/-".to_owned(), |(a, b)| format!("{a}/{b}"))
}

impl VideoOverlay {
    /// The overlay of display `display`'s video thread: option text `peer_text` (the per-peer
    /// value) if non-empty, else the local option. None when off (the default).
    pub fn from_option(
        display: usize,
        peer_text: &str,
        refeed: Refeed,
        check: UiCheck,
        dialogs: Option<Arc<vo::DialogState>>,
    ) -> Option<Self> {
        let text = if peer_text.trim().is_empty() {
            opt::get_local(opt::OPTION_VIEWER_VIDEO_OVERLAY)
        } else {
            peer_text.to_owned()
        };
        if text.trim().is_empty() {
            return None;
        }
        let (tune, _) = OverlayTune::parse(&text);
        let freq = dwm::qpc_freq();
        let dcomp = dcomp_create_device2().is_some();
        log::info!(
            "LATENCY client overlay start display={display} mode={} tune={} qpc_f={freq} dcomp={}",
            tune.mode.as_str(),
            tune.canonical(),
            dcomp as u8,
        );
        if tune.mode == Mode::Off {
            return None;
        }
        static KEYS: AtomicU64 = AtomicU64::new(1);
        let slot = Arc::new(Slot {
            key: KEYS.fetch_add(1, Ordering::Relaxed),
            display,
            refeed,
            check,
            dialogs,
            idle_ms: tune.idle_ms,
            top_px: tune.top_px,
            band: tune.band,
            last_present_ns: AtomicI64::new(0),
            eligible: AtomicBool::new(false),
            attached: AtomicBool::new(false),
            leaving: AtomicBool::new(false),
            leave_req: AtomicBool::new(false),
            off: Mutex::new("starting"),
            failed: Mutex::new(None),
            hwnd: AtomicIsize::new(0),
        });
        let tx = sender();
        STARTED.store(true, Ordering::Release);
        let _ = tx.send(Msg::Register(slot.clone()));
        let log5 = tune.log || crate::client::latency::is_log_enabled();
        let (_, arm) = vo::arm_at(0, &tune);
        Some(Self {
            display,
            tune,
            freq,
            slot,
            tx,
            m: Machine::default(),
            pres: None,
            rebuilds: 0,
            pending_gate_reset: false,
            step: Step {
                feed: true,
                ..Default::default()
            },
            arm,
            block: None,
            block_start_ns: 0,
            now_ns: 0,
            pixelbuffer: false,
            failed: None,
            st: Stats::default(),
            report_since: Instant::now(),
            log5,
            logged: HashSet::new(),
            refresh_ns: DEFAULT_REFRESH_NS,
            refresh_at: None,
            caps: None,
        })
    }

    fn fallback(&mut self, reason: &str) {
        if self.logged.len() < 64 && self.logged.insert(reason.to_owned()) {
            log::warn!(
                "LATENCY client overlay fallback display={} reason={reason}",
                self.display
            );
        }
        self.failed = Some(reason.to_owned());
    }

    fn send_leave(&self, immediate: bool) {
        let _ = self.tx.send(Msg::Leave {
            key: self.slot.key,
            immediate,
        });
    }

    /// The snapshot of the last presented frame to Flutter again (this thread only); whether
    /// it got there.
    fn refeed_snapshot(&self) -> bool {
        match self.pres.as_ref() {
            Some(p) => (self.slot.refeed)(p.snap.as_raw()),
            None => false,
        }
    }

    /// A step's exit on this thread: re-feed (the snapshot, on the thread that feeds Flutter,
    /// so it lands before any newer frame), then the leave.
    fn exit(&self, s: &Step) {
        vo::run_exit(s, || self.refeed_snapshot(), |now| self.send_leave(now));
    }

    /// After every receive (a message or the timeout of `wake`): a leave the compositor asked
    /// for (cursor band, dialog, idle, window, failure) is served here: re-feed, then the
    /// answer. Frames that are not presented (GDR-hidden) still pass here.
    /// Also ends an arming that never attached at `ARM_TIMEOUT_NS` when no frame comes to do it
    /// (`Machine::expire_arming`), so `wake` is bounded there too.
    pub fn service(&mut self) {
        if self.slot.leave_req.swap(false, Ordering::AcqRel) {
            let s = self.m.service();
            self.exit(&s);
        }
        if self.m.phase() == Phase::Arming {
            let now_ns = steady_ns(dwm::qpc(), self.freq);
            let attached = self.slot.attached.load(Ordering::Acquire);
            if let Some(s) = self.m.expire_arming(now_ns, attached) {
                self.exit(&s);
                self.pending_gate_reset |= s.reset_gate;
            }
        }
    }

    /// The receive timeout while a visual is up or on its way (arming, attached, or a leave
    /// asked): no frame may come for a while (static screen, stalled stream), and the
    /// compositor's request must still be served. None (block as without the overlay)
    /// otherwise, e.g. once the visual is gone and the thread waits for the next frame. An
    /// arming that does not attach ends after `ARM_TIMEOUT_NS` (`service`), and with it the wake.
    pub fn wake(&self) -> Option<Duration> {
        (self.m.phase() == Phase::Arming
            || self.slot.attached.load(Ordering::Acquire)
            || self.slot.leave_req.load(Ordering::Acquire))
        .then(|| Duration::from_nanos(vo::SERVICE_WAKE_NS as u64))
    }

    /// Per frame to be shown, before the release gate: the arm, the state machine's step for
    /// this frame (`bypass_gate`, `reset_gate`).
    pub fn step(&mut self, pixelbuffer: bool) -> Step {
        let now = Instant::now();
        let now_ns = steady_ns(dwm::qpc(), self.freq);
        self.now_ns = now_ns;
        self.pixelbuffer = pixelbuffer;
        self.check_block(now_ns, now);
        if self.refresh_at.map_or(true, |t| now - t >= REPORT) {
            self.refresh_at = Some(now);
            self.refresh_ns = refresh_ns(self.freq);
        }
        self.service();
        let pending = std::mem::take(&mut self.pending_gate_reset);
        let failed = self.slot.failed.lock().unwrap().take();
        if let Some(reason) = failed {
            // The compositor failed and asked for the leave. The exit (re-feed of the snapshot,
            // then the answer) runs while the presenter and its snapshot still exist.
            self.fallback(&reason);
            let s = self.m.fail();
            self.exit(&s);
            self.pres = None;
            self.step = Step {
                reset_gate: s.reset_gate || pending,
                ..s
            };
            return self.step;
        }
        // A compositor leave under way (ineligible, idle, cursor band, ...): no overlay until
        // it detached.
        let want = self.arm.overlay()
            && !pixelbuffer
            && self.slot.eligible.load(Ordering::Acquire)
            && !self.slot.leaving.load(Ordering::Acquire);
        let attached = self.slot.attached.load(Ordering::Acquire);
        let s = self
            .m
            .frame(now_ns, want, self.arm.feed(), attached, self.refresh_ns);
        self.exit(&s);
        self.step = Step {
            reset_gate: s.reset_gate || pending,
            ..s
        };
        self.step
    }

    /// After the gate, for a frame still to be shown: copy and present when the step says so.
    /// Returns (time to leave out of the decode time, raw QPC before `Present`).
    pub fn present(&mut self, texture: *mut c_void) -> Option<(Duration, i64)> {
        if !self.step.present {
            return None;
        }
        match unsafe { self.present_inner(texture) } {
            Ok(r) => {
                self.st.pres += 1;
                self.st.busy += r.busy as u64;
                self.st.disc += r.disc as u64;
                if self.now_ns - self.block_start_ns >= vo::BLOCK_WARMUP_NS {
                    if self.st.wait_us.len() < MAX_SAMPLES {
                        self.st.wait_us.push(r.wait.as_micros().min(u32::MAX as u128) as u32);
                    }
                    if let Some(d) = r.disp_us {
                        if self.st.disp_us.len() < MAX_SAMPLES {
                            self.st.disp_us.push(d);
                        }
                    }
                }
                if self.step.attach {
                    if let Some(p) = self.pres.as_ref() {
                        let _ = self.tx.send(Msg::Attach {
                            key: self.slot.key,
                            sc: SendCom(p.sc.clone()),
                            probe: p.probe.clone().map(SendCom),
                            src: p.size,
                        });
                    }
                }
                Some((r.wait, r.qpc))
            }
            Err(Rebuild::Changed) => {
                // Size or device changed: Flutter gets the last presented texture again, then
                // this frame; the visual goes after the leave delay; the overlay re-arms with a
                // new swapchain after the debounce.
                self.pres = None;
                let s = self.m.force_off(self.now_ns);
                // This frame goes to Flutter right after: it is the re-feed (newer than the
                // snapshot, which may be of the old device or size).
                self.exit(&Step { refeed: false, ..s });
                self.pending_gate_reset |= s.reset_gate;
                self.step = s;
                None
            }
            Err(Rebuild::Fail(reason)) => {
                self.fallback(&reason);
                self.pres = None;
                let s = self.m.fail();
                // As above: this frame goes to Flutter.
                self.exit(&Step { refeed: false, ..s });
                self.pending_gate_reset |= s.reset_gate;
                self.step = s;
                None
            }
        }
    }

    unsafe fn present_inner(&mut self, texture: *mut c_void) -> Result<Presented, Rebuild> {
        let Some(tex) = ID3D11Texture2D::from_raw_borrowed(&texture) else {
            return Err(Rebuild::Fail("null_texture".to_owned()));
        };
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        tex.GetDesc(&mut desc);
        if desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM && desc.Format != DXGI_FORMAT_R8G8B8A8_UNORM {
            return Err(Rebuild::Fail(format!("format:{}", desc.Format.0)));
        }
        if desc.SampleDesc.Count != 1 || desc.ArraySize != 1 {
            return Err(Rebuild::Fail("texture_layout".to_owned()));
        }
        if let Some(p) = self.pres.as_ref() {
            let device = tex.GetDevice().map_err(|e| Rebuild::Fail(format!("get_device:{:#x}", hr_of(&e))))?;
            let same_device = device.as_raw() == p.device.as_raw();
            if !same_device {
                self.rebuilds += 1;
                if self.rebuilds > 1 {
                    return Err(Rebuild::Fail("device_changed_twice".to_owned()));
                }
                return Err(Rebuild::Changed);
            }
            if p.size != (desc.Width, desc.Height) || p.format != desc.Format {
                return Err(Rebuild::Changed);
            }
        }
        if self.pres.is_none() {
            if self.m.phase() != Phase::Arming {
                // Only an arming frame makes a swapchain.
                return Err(Rebuild::Changed);
            }
            let (p, adapter) =
                Presenter::new(tex, &desc, &self.tune).map_err(Rebuild::Fail)?;
            log::info!(
                "LATENCY client overlay swapchain display={} sc={:#x} size={}x{} fmt={} buf={} lat={} probe={}",
                self.display,
                p.sc.as_raw() as usize,
                desc.Width,
                desc.Height,
                desc.Format.0,
                self.tune.buffers(),
                self.tune.latency(),
                p.probe.is_some() as u8,
            );
            if self.caps.is_none() {
                let hwnd = self.slot.hwnd.load(Ordering::Acquire);
                self.caps = Some(overlay_caps(&adapter, &p.device, hwnd, self.display));
            }
            self.pres = Some(p);
        }
        let p = self.pres.as_mut().expect("made above");
        let r = p.present(tex).map_err(Rebuild::Fail)?;
        self.slot.last_present_ns.store(self.now_ns, Ordering::Release);
        if self.slot.leaving.load(Ordering::Acquire) {
            // A leave is under way: Flutter gets this frame too, so it never ends on an older
            // picture than the visual's.
            self.step.feed = true;
        }
        Ok(r)
    }

    /// Whether Flutter gets this frame (`flutter::TEXTURE_FEED`): the step's, after a failed
    /// present always.
    pub fn feed(&mut self) -> bool {
        self.st.frames += 1;
        // Frames on the overlay that Flutter got too (ovfeed, arming, the first frames of On,
        // leaving).
        if self.step.present && self.step.feed {
            self.st.fed += 1;
        }
        self.step.feed
    }

    /// Decoder start, reset or format change: a failed overlay may try again; a live one goes
    /// back to Flutter at once (the decoder's device may change): the last presented texture
    /// is re-fed, the visual goes after the leave delay.
    pub fn on_decoder_reset(&mut self) {
        if self.pres.is_some() {
            let s = self.m.force_off(self.now_ns);
            // Re-feed the snapshot (the old decoder's device stays alive through it), then drop
            // the presenter: no texture or device of the old decoder stays referenced.
            self.exit(&s);
            self.pres = None;
            self.pending_gate_reset |= s.reset_gate;
        }
        self.m.reset_failed();
        self.failed = None;
        self.rebuilds = 0;
        *self.slot.failed.lock().unwrap() = None;
    }

    fn off_reason(&self) -> String {
        if let Some(f) = &self.failed {
            if self.m.phase() == Phase::Failed {
                return format!("failed:{f}");
            }
        }
        match self.m.phase() {
            Phase::On | Phase::Arming | Phase::Leaving => "-".to_owned(),
            _ if !self.arm.overlay() => "arm".to_owned(),
            _ if self.pixelbuffer => "pixelbuffer".to_owned(),
            _ if !self.slot.eligible.load(Ordering::Acquire) => {
                self.slot.off.lock().unwrap().to_string()
            }
            _ if self.now_ns < self.m.rearm_after_ns() => "rearm".to_owned(),
            _ => "-".to_owned(),
        }
    }

    // At an arm-block change: the old block's summary, then the arm line (every summary line
    // belongs to one arm), as the gate.
    fn check_block(&mut self, now_ns: i64, now: Instant) {
        let (block, arm) = vo::arm_at(now_ns, &self.tune);
        if self.block == Some(block) {
            return;
        }
        if self.block.is_some() {
            self.report(now);
        }
        let boundary_ns = block as i128 * self.tune.ab_s as i128 * 1_000_000_000;
        let qpc = (boundary_ns * self.freq as i128 + 999_999_999).div_euclid(1_000_000_000);
        if self.tune.ab_s > 0 {
            log::info!(
                "LATENCY client overlay arm display={} block={block} arm={arm} qpc={qpc}",
                self.display
            );
        }
        self.block = Some(block);
        self.block_start_ns = if self.tune.ab_s > 0 {
            boundary_ns.clamp(i64::MIN as i128, i64::MAX as i128) as i64
        } else {
            now_ns
        };
        self.arm = arm;
    }

    /// Every frame: the summary line every 5 s (with `log=1` or the latency log).
    pub fn maybe_report(&mut self, now: Instant) {
        if self.log5 && now.saturating_duration_since(self.report_since) >= REPORT {
            self.report(now);
        }
    }

    fn report(&mut self, now: Instant) {
        let mut st = std::mem::take(&mut self.st);
        let win_ms = now.saturating_duration_since(self.report_since).as_millis();
        self.report_since = now;
        if st.frames == 0 && st.pres == 0 {
            return;
        }
        let (cmode, apd) = self
            .pres
            .as_ref()
            .map_or(("-".to_owned(), 0), |p| p.media());
        log::info!(
            "LATENCY client overlay display={} block={} arm={} state={} sc={:#x} hwnd={:#x} cmode={} apd={} pres={} disc={} busy={} fed={} frames={} wait_us={} disp_us={} caps={} off={} win_ms={}",
            self.display,
            self.block.map_or("-".to_owned(), |b| b.to_string()),
            self.arm,
            self.m.phase().as_str(),
            self.pres.as_ref().map_or(0, |p| p.sc.as_raw() as usize),
            self.slot.hwnd.load(Ordering::Acquire),
            cmode,
            apd,
            st.pres,
            st.disc,
            st.busy,
            st.fed,
            st.frames,
            fmt_pp(&mut st.wait_us),
            fmt_pp(&mut st.disp_us),
            self.caps.as_deref().unwrap_or("-"),
            self.off_reason(),
            win_ms,
        );
    }
}

enum Rebuild {
    /// Size, format or device changed: rebuild after a return to Flutter.
    Changed,
    Fail(String),
}

impl Drop for VideoOverlay {
    fn drop(&mut self) {
        self.report(Instant::now());
        let _ = self.tx.send(Msg::Drop { key: self.slot.key });
    }
}
