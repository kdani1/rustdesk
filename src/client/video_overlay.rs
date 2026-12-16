//! Viewer DComp video overlay, pure part (option `viewer-video-overlay`, Windows only, off by
//! default). Plan: `harness/tierr/presentmon/VIDEO-OVERLAY-PLAN.md`; docs/LATENCY-METRICS.md
//! "Viewer: DComp video overlay".
//!
//! Flutter/ANGLE presents the whole viewer window through a legacy BLT swapchain (PresentMon
//! "Composed: Copy with GPU GDI"). The overlay copies each decoded GPU texture into our own
//! flip-model composition swapchain shown by a topmost DirectComposition visual on the viewer's
//! top-level window (`platform::windows_video_overlay`), so the picture can skip Flutter's tick,
//! raster hop and BLT, and may get independent flip / MPO.
//!
//! This module has no FFI (time injected as i64 steady ns): the tunables, the A/B arm schedule,
//! the geometry, the window eligibility truth table and the per-frame state machine. M1 scope:
//! arms `flutter`/`ov`/`ovfeed`, `geo=src`, `hwnd=fg`.

use crate::{client::release_gate, udp_video::opt};
use std::sync::atomic::{AtomicI64, AtomicU32, AtomicU64, Ordering};

/// Arms per option (as the release gate).
pub const MAX_ARMS: usize = 6;
/// After the overlay went back to Flutter it is not re-armed for this long (no flapping).
pub const REARM_DEBOUNCE_NS: i64 = 250_000_000;
/// A changed client size keeps the window ineligible until it is stable this long.
pub const RESIZE_DEBOUNCE_NS: i64 = 250_000_000;
/// Frames the decoder still feeds Flutter after the visual is committed (`feed=0` arms), so the
/// Flutter texture underneath holds a picture of the same moment.
pub const FEED_STOP_FRAMES: u32 = 2;
/// Leaving: the visual stays (and gets frames) this many refresh periods after Flutter is fed
/// again, so Flutter has presented the fresh texture before the overlay goes (no stale flash).
pub const LEAVE_REFRESHES: i64 = 2;
/// ... and at least this long (120-144 Hz panels: two refreshes are less than Flutter's tick,
/// raster and BLT of the re-fed texture).
pub const LEAVE_MIN_NS: i64 = 50_000_000;
/// The cursor left the toolbar band less than this long ago: still ineligible.
pub const BAND_REARM_NS: i64 = 500_000_000;
/// `idle_ms` default: an attached visual without a present for this long is taken down.
pub const IDLE_MS_DEFAULT: u32 = 300;
/// `top_px` default: the toolbar band, in logical px (scaled by the window's DPI / 96). The
/// expanded top toolbar is about 44 logical px plus its 20 px collapse handle.
pub const TOP_PX_DEFAULT: u32 = 72;
/// A dialog-type UI event keeps the overlay off this long (or until the cursor entered the
/// toolbar band after it), even when Rust saw the dialog close.
pub const DIALOG_STICKY_NS: i64 = 10_000_000_000;
/// The compositor asked the video thread to leave (re-feed + leave) and got no answer this long:
/// it detaches without a re-feed (the thread is stuck or gone).
pub const ASK_TIMEOUT_NS: i64 = 500_000_000;
/// The video thread's receive timeout while an overlay is armed, on or leaving (or a leave is
/// asked): it services the compositor's requests when no frame comes.
pub const SERVICE_WAKE_NS: i64 = 50_000_000;
/// Arming that has not been attached after this long gives up (back to Flutter, re-arm after
/// the debounce): the compositor ignores an attach for a window that just went ineligible.
pub const ARM_TIMEOUT_NS: i64 = 500_000_000;
/// Samples of the first 100 ms of each arm block are left out (the arm switch itself).
pub const BLOCK_WARMUP_NS: i64 = 100_000_000;
/// The top-level window class of a desktop_multi_window window (remote sessions).
pub const TOP_CLASS: &str = "RustdeskMultiWindow";
/// The Flutter engine's view (child) window class.
pub const VIEW_CLASS: &str = "FLUTTERVIEW";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Off,
    On,
}

impl Mode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Mode::Off => "off",
            Mode::On => "on",
        }
    }
}

/// One in-session A/B arm (M1). `ovhold`, `s1`, `tear` are M2 and rejected by the parser.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Arm {
    /// Today's path: Flutter shows the texture; the release gate runs as configured.
    Flutter,
    /// Overlay, `Present(0,0)`, Flutter not fed (`feed=0`).
    Ov,
    /// Overlay, `Present(0,0)`, Flutter still fed underneath (`feed=1`): does Flutter's BLT
    /// present below the visual block promotion?
    OvFeed,
}

impl Arm {
    pub fn as_str(&self) -> &'static str {
        match self {
            Arm::Flutter => "flutter",
            Arm::Ov => "ov",
            Arm::OvFeed => "ovfeed",
        }
    }

    /// The frame goes to the overlay swapchain.
    pub fn overlay(&self) -> bool {
        !matches!(self, Arm::Flutter)
    }

    /// Flutter's texture is fed while the overlay is on.
    pub fn feed(&self) -> bool {
        !matches!(self, Arm::Ov)
    }

    fn parse(tok: &str) -> Result<Self, opt::KvError> {
        match tok.to_ascii_lowercase().as_str() {
            "flutter" => Ok(Arm::Flutter),
            "ov" => Ok(Arm::Ov),
            "ovfeed" => Ok(Arm::OvFeed),
            // M2 arms: not implemented in this build.
            _ => Err(opt::KvError::Bad),
        }
    }
}

impl std::fmt::Display for Arm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Geometry mode. M1: `src` only (buffers at source size, DComp offset + scale + clip).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Geo {
    Src,
}

/// Where the toolbar band lies (`band`): `top` (the default; RustDesk's toolbar is docked at
/// the top unless moved), or `all` four edges of the client area (a toolbar docked elsewhere).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BandMode {
    Top,
    All,
}

impl BandMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            BandMode::Top => "top",
            BandMode::All => "all",
        }
    }
}

/// Where the window comes from. M1: `fg` only (foreground-window discovery).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HwndSrc {
    Fg,
}

/// The option's tunables (`viewer-video-overlay`, `k=v;...`, lists inside a value joined by `/`).
#[derive(Clone, Debug, PartialEq)]
pub struct OverlayTune {
    pub mode: Mode,
    /// Block length of the in-session arms (s); 0 = no arms (the first arm always).
    pub ab_s: u32,
    pub arms: Vec<Arm>,
    pub seed: u64,
    pub geo: Geo,
    /// `SetMaximumFrameLatency`; 0 = the arm's default (1 for `ov`/`ovfeed`).
    pub lat: u32,
    /// Swapchain `BufferCount`; 0 = the arm's default (2 for `ov`/`ovfeed`).
    pub buf: u32,
    pub hwnd: HwndSrc,
    /// Magenta border on the view rect and a geometry line per attach (origin check [A4]).
    pub probe: bool,
    /// The 5 s summary line (also on with `enable-latency-log`).
    pub log: bool,
    /// The compositor takes an attached visual down (after re-feeding Flutter) when its display
    /// has had no present for this long (ms, 100..=5000): a visual never outlives its frames.
    pub idle_ms: u32,
    /// Toolbar band: the overlay is off while the OS cursor is within this many logical px
    /// (scaled by the window's DPI / 96) of the client top (`band=all`: of any client edge),
    /// and 500 ms after; 0 = no band.
    pub top_px: u32,
    pub band: BandMode,
}

impl Default for OverlayTune {
    fn default() -> Self {
        Self {
            mode: Mode::Off,
            ab_s: 0,
            arms: vec![Arm::Ov],
            seed: 1,
            geo: Geo::Src,
            lat: 0,
            buf: 0,
            hwnd: HwndSrc::Fg,
            probe: false,
            log: false,
            idle_ms: IDLE_MS_DEFAULT,
            top_px: TOP_PX_DEFAULT,
            band: BandMode::Top,
        }
    }
}

impl OverlayTune {
    /// From the option text; unknown keys and bad values are ignored (logged once).
    // The shell uses `parse`; this form is for tests and tools.
    #[allow(dead_code)]
    pub fn from_text(text: &str) -> Self {
        Self::parse(text).0
    }

    /// From the option text, with the entries that were not applied (`opt::apply_kv`).
    pub fn parse(text: &str) -> (Self, Vec<String>) {
        let mut t = Self::default();
        let problems =
            opt::apply_kv(opt::OPTION_VIEWER_VIDEO_OVERLAY, text, &mut t, Self::set);
        (t, problems)
    }

    fn set(t: &mut Self, key: &str, v: &str) -> Result<(), opt::KvError> {
        use opt::{kv_bool, kv_int, KvError};
        let range = |v: &str, lo: u32, hi: u32| {
            kv_int::<u32>(v).and_then(|n| {
                if n == 0 || (lo..=hi).contains(&n) {
                    Ok(n)
                } else {
                    Err(KvError::Bad)
                }
            })
        };
        match key {
            "mode" => {
                t.mode = match v.to_ascii_lowercase().as_str() {
                    "off" => Mode::Off,
                    "on" => Mode::On,
                    _ => return Err(KvError::Bad),
                }
            }
            "ab_s" => t.ab_s = range(v, 5, 600)?,
            "arms" => {
                let arms = v
                    .split('/')
                    .map(|tok| Arm::parse(tok.trim()))
                    .collect::<Result<Vec<_>, _>>()?;
                if arms.is_empty() || arms.len() > MAX_ARMS {
                    return Err(KvError::Bad);
                }
                t.arms = arms;
            }
            "seed" => t.seed = kv_int::<u64>(v)?,
            "geo" => {
                t.geo = match v.to_ascii_lowercase().as_str() {
                    "src" => Geo::Src,
                    // `fs` is M2.
                    _ => return Err(KvError::Bad),
                }
            }
            "lat" => t.lat = range(v, 1, 3)?,
            "buf" => t.buf = range(v, 2, 4)?,
            "hwnd" => {
                t.hwnd = match v.to_ascii_lowercase().as_str() {
                    "fg" => HwndSrc::Fg,
                    // `dart` is M3.
                    _ => return Err(KvError::Bad),
                }
            }
            "probe" => t.probe = kv_bool(v)?,
            "log" => t.log = kv_bool(v)?,
            "idle_ms" => {
                let n = kv_int::<u32>(v)?;
                if !(100..=5000).contains(&n) {
                    return Err(KvError::Bad);
                }
                t.idle_ms = n;
            }
            "top_px" => {
                let n = kv_int::<u32>(v)?;
                if n > 1000 {
                    return Err(KvError::Bad);
                }
                t.top_px = n;
            }
            "band" => {
                t.band = match v.to_ascii_lowercase().as_str() {
                    "top" => BandMode::Top,
                    "all" => BandMode::All,
                    _ => return Err(KvError::Bad),
                }
            }
            _ => return Err(KvError::Unknown),
        }
        Ok(())
    }

    /// Every tunable as `k=v;...` (parses back to the same tune).
    pub fn canonical(&self) -> String {
        let arms: Vec<&str> = self.arms.iter().map(|a| a.as_str()).collect();
        format!(
            "mode={};ab_s={};arms={};seed={};geo=src;lat={};buf={};hwnd=fg;probe={};log={};idle_ms={};top_px={};band={}",
            self.mode.as_str(),
            self.ab_s,
            arms.join("/"),
            self.seed,
            self.lat,
            self.buf,
            self.probe as u8,
            self.log as u8,
            self.idle_ms,
            self.top_px,
            self.band.as_str(),
        )
    }

    /// `SetMaximumFrameLatency` of the swapchain (M1 arms: 1 unless `lat` says otherwise).
    pub fn latency(&self) -> u32 {
        if self.lat > 0 {
            self.lat
        } else {
            1
        }
    }

    /// `BufferCount` of the swapchain (M1 arms: 2 unless `buf` says otherwise).
    pub fn buffers(&self) -> u32 {
        if self.buf > 0 {
            self.buf
        } else {
            2
        }
    }
}

/// (block, arm) at steady time `now_ns`, on the release gate's schedule (`release_gate::
/// arm_index_at`: the same clock, block numbering and permutation scheme, so the offline join
/// maps a QPC time to an arm the same way). Without arms (`ab_s = 0`): (0, the first arm).
pub fn arm_at(now_ns: i64, tune: &OverlayTune) -> (i64, Arm) {
    match release_gate::arm_index_at(now_ns, tune.ab_s, tune.arms.len(), tune.seed) {
        Some((block, i)) => (block, tune.arms[i]),
        None => (0, tune.arms.first().copied().unwrap_or(Arm::Ov)),
    }
}

// ---- Geometry ----

/// A rectangle in integer physical pixels (`RECT` semantics: right/bottom exclusive).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl Rect {
    pub fn new(left: i32, top: i32, right: i32, bottom: i32) -> Self {
        Self {
            left,
            top,
            right,
            bottom,
        }
    }

    pub fn w(&self) -> i32 {
        self.right - self.left
    }

    pub fn h(&self) -> i32 {
        self.bottom - self.top
    }

    pub fn is_empty(&self) -> bool {
        self.w() <= 0 || self.h() <= 0
    }

    pub fn offset(&self, dx: i32, dy: i32) -> Self {
        Self::new(self.left + dx, self.top + dy, self.right + dx, self.bottom + dy)
    }

    /// Both non-empty and overlapping.
    pub fn intersects(&self, o: &Rect) -> bool {
        !self.is_empty()
            && !o.is_empty()
            && self.left < o.right
            && o.left < self.right
            && self.top < o.bottom
            && o.top < self.bottom
    }
}

impl std::fmt::Display for Rect {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{},{},{}x{}", self.left, self.top, self.w(), self.h())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Filter {
    /// 1:1 (`DCOMPOSITION_BITMAP_INTERPOLATION_MODE_NEAREST_NEIGHBOR`).
    Nearest,
    Linear,
}

/// Where the content visual goes in the DComp target's coordinates.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Placement {
    /// The picture (integer physical px).
    pub dst: Rect,
    /// `dst` size / source size.
    pub scale_x: f32,
    pub scale_y: f32,
    pub filter: Filter,
    /// The clip visual's rectangle: the Flutter view (nothing is drawn outside it).
    pub clip: Rect,
}

/// The view rect in the target's coordinates: the FLUTTERVIEW client rect `(0,0,w,h)` mapped
/// into the top-level window's client coordinates (`MapWindowPoints(view, top)` of its origin).
pub fn view_in_target(view_origin: (i32, i32), view_w: i32, view_h: i32) -> Rect {
    Rect::new(
        view_origin.0,
        view_origin.1,
        view_origin.0 + view_w,
        view_origin.1 + view_h,
    )
}

/// Aspect fit of a `src_w` x `src_h` picture into `view`, centred, in integer physical px (as
/// the Flutter "adaptive" view style: `scale = min(vw/sw, vh/sh)`, offset `(v - s*scale)/2`).
/// None for an empty source or view.
pub fn fit(src_w: u32, src_h: u32, view: Rect) -> Option<Placement> {
    if src_w == 0 || src_h == 0 || view.is_empty() {
        return None;
    }
    let (sw, sh) = (src_w as f64, src_h as f64);
    let (vw, vh) = (view.w() as f64, view.h() as f64);
    let s = (vw / sw).min(vh / sh);
    let w = ((sw * s).round() as i32).clamp(1, view.w());
    let h = ((sh * s).round() as i32).clamp(1, view.h());
    let x = view.left + (view.w() - w) / 2;
    let y = view.top + (view.h() - h) / 2;
    let filter = if w as u32 == src_w && h as u32 == src_h {
        Filter::Nearest
    } else {
        Filter::Linear
    };
    Some(Placement {
        dst: Rect::new(x, y, x + w, y + h),
        scale_x: w as f32 / src_w as f32,
        scale_y: h as f32 / src_h as f32,
        filter,
        clip: view,
    })
}

/// One DComp visual's own placement: its offset and its scale transform. DComp applies a
/// visual's transform after its offset: a point `p` of the visual lands at
/// `scale * (p + offset)` in the parent. So a visual never carries both (com-1): offsets go on
/// a parent "pos" visual, scales on the child.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Node {
    pub offset: (f32, f32),
    pub scale: (f32, f32),
}

impl Node {
    pub fn at(x: i32, y: i32) -> Self {
        Self {
            offset: (x as f32, y as f32),
            scale: (1.0, 1.0),
        }
    }

    pub fn scaled(sx: f32, sy: f32) -> Self {
        Self {
            offset: (0.0, 0.0),
            scale: (sx, sy),
        }
    }

    /// A point of this visual in the parent's coordinates (DComp order: offset, then transform;
    /// the model the placement tests check the layout against).
    #[cfg(test)]
    pub fn apply(&self, p: (f32, f32)) -> (f32, f32) {
        (
            (p.0 + self.offset.0) * self.scale.0,
            (p.1 + self.offset.1) * self.scale.1,
        )
    }
}

/// A point through a chain of visuals, innermost (content) first.
#[cfg(test)]
pub fn through(chain: &[Node], p: (f32, f32)) -> (f32, f32) {
    chain.iter().fold(p, |p, n| n.apply(p))
}

/// The visual tree of one attached display, in the target's coordinates:
/// `root -> clip (rect clip) -> pos -> content (swapchain)`, and per probe edge
/// `root -> probe pos -> probe content (the 8x8 magenta swapchain)`, the probes on top.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Layout {
    /// Offset only: the picture's top-left (`dst.left`, `dst.top`).
    pub pos: Node,
    /// Scale only: source px -> `dst` px.
    pub content: Node,
    /// The clip visual's rectangle (no offset, no transform on the clip visual).
    pub clip: Rect,
    /// (pos, content) per probe edge: top, bottom, left, right of the view (`clip`).
    pub probes: [(Node, Node); 4],
}

/// The layout of a placement; probe edges `probe_px` thick from a `probe_src` px square
/// swapchain.
pub fn layout(p: &Placement, probe_src: u32, probe_px: i32) -> Layout {
    let v = p.clip;
    let px = probe_px.clamp(1, v.w().min(v.h()).max(1));
    let edges = [
        (v.left, v.top, v.w(), px),
        (v.left, v.bottom - px, v.w(), px),
        (v.left, v.top, px, v.h()),
        (v.right - px, v.top, px, v.h()),
    ];
    let src = probe_src.max(1) as f32;
    let probes = edges.map(|(x, y, w, h)| (Node::at(x, y), Node::scaled(w as f32 / src, h as f32 / src)));
    Layout {
        pos: Node::at(p.dst.left, p.dst.top),
        content: Node::scaled(p.scale_x, p.scale_y),
        clip: v,
        probes,
    }
}

/// The view style the overlay geometry matches (`fit` = Flutter's `adaptive`: aspect fit,
/// centred). Any other style (`original`, `custom`, scroll/pan) would put the picture
/// elsewhere: off (safety-4).
pub fn view_style_ok(style: &str) -> Result<(), &'static str> {
    if style == "adaptive" {
        Ok(())
    } else {
        Err("view_style")
    }
}

// ---- Eligibility (hwnd=fg discovery) ----

/// What the compositor thread found about the windows (and the decoder about the UI sessions).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WinFacts {
    /// dcomp.dll and `DCompositionCreateDevice2` were found.
    pub dcomp: bool,
    /// The UI check (`InvokeUiSession::video_overlay_check`): exactly one UI session in the
    /// process, showing only this display, with texture rendering.
    pub ui: Result<(), &'static str>,
    /// Visible top-level `RustdeskMultiWindow` windows of this process.
    pub candidates: usize,
    /// The foreground window is that (single) candidate.
    pub fg: bool,
    pub iconic: bool,
    /// FLUTTERVIEW children of the candidate (exactly one expected).
    pub views: usize,
    /// The candidate's client rect, in screen coordinates.
    pub client: Rect,
    /// Its monitor's rect.
    pub monitor: Rect,
    /// The view rect in the target's coordinates.
    pub view: Rect,
    /// The client size changed less than `RESIZE_DEBOUNCE_NS` ago.
    pub resizing: bool,
    /// Other visible top-level windows of this process above the viewer in z-order (on its
    /// monitor) or owned by it: native dialogs and popups that are separate HWNDs (safety-1).
    pub others: usize,
    /// The OS cursor is in the toolbar band, or left it less than `BAND_REARM_NS` ago.
    pub cursor_band: bool,
}

impl Default for WinFacts {
    fn default() -> Self {
        Self {
            dcomp: false,
            ui: Err("ui_unknown"),
            candidates: 0,
            fg: false,
            iconic: false,
            views: 0,
            client: Rect::default(),
            monitor: Rect::default(),
            view: Rect::default(),
            resizing: false,
            others: 0,
            cursor_band: false,
        }
    }
}

/// The M1 truth table: anything ambiguous turns the overlay off, with the first reason.
pub fn eligibility(f: &WinFacts) -> Result<(), &'static str> {
    if !f.dcomp {
        return Err("no_dcomp");
    }
    f.ui?;
    match f.candidates {
        0 => return Err("no_window"),
        1 => {}
        _ => return Err("multi_window"),
    }
    if !f.fg {
        return Err("not_fg");
    }
    if f.iconic {
        return Err("iconic");
    }
    match f.views {
        0 => return Err("no_view"),
        1 => {}
        _ => return Err("multi_view"),
    }
    if f.client.is_empty() || f.view.is_empty() {
        return Err("empty");
    }
    if f.client != f.monitor {
        return Err("not_fullscreen");
    }
    if f.view.w() != f.client.w() || f.view.h() != f.client.h() {
        // Fullscreen, but the view does not cover the client area (unexpected layout).
        return Err("view_not_client");
    }
    if f.resizing {
        return Err("resize");
    }
    if f.others > 0 {
        return Err("other_window");
    }
    if f.cursor_band {
        return Err("cursor_band");
    }
    Ok(())
}

/// The band thickness in physical px: `logical` px at the window's `dpi` (96 = 100 %).
pub fn band_px(logical: u32, dpi: u32) -> i32 {
    let dpi = if dpi == 0 { 96 } else { dpi };
    ((logical as i64 * dpi as i64 + 48) / 96).min(i32::MAX as i64) as i32
}

/// The OS cursor (screen px; None = unknown, counts as inside) is in the toolbar band of
/// `client` (screen px): within `px` physical px of its top (`Top`) or of any edge (`All`).
/// `px` 0: no band.
pub fn in_band(cursor: Option<(i32, i32)>, client: Rect, px: i32, mode: BandMode) -> bool {
    if px <= 0 {
        return false;
    }
    let Some((x, y)) = cursor else {
        return true;
    };
    if x < client.left || x >= client.right || y < client.top || y >= client.bottom {
        return false;
    }
    let near = |a: i32, edge: i32| (a as i64 - edge as i64).abs() < px as i64;
    match mode {
        BandMode::Top => near(y, client.top),
        BandMode::All => {
            near(y, client.top)
                || near(x, client.left)
                || (y as i64) >= client.bottom as i64 - px as i64
                || (x as i64) >= client.right as i64 - px as i64
        }
    }
}

/// The toolbar band (safety-1): the RustDesk remote toolbar shows when the cursor is at the
/// edge it is docked on; the overlay (topmost visual) would cover it. In the band, or out of it
/// for less than `BAND_REARM_NS`: ineligible.
#[derive(Default)]
pub struct CursorBand {
    last_in_ns: Option<i64>,
}

impl CursorBand {
    /// `inside`: `in_band` now.
    pub fn observe(&mut self, now_ns: i64, inside: bool) -> bool {
        if inside {
            self.last_in_ns = Some(now_ns);
            return true;
        }
        matches!(self.last_in_ns, Some(t) if now_ns - t < BAND_REARM_NS)
    }
}

// ---- Dialogs (fixes-1) ----

/// `DialogState::open` bits: what kind of dialog Rust raised and has not seen close.
pub mod dialog {
    /// `msgbox` (cleared by a `cancel_msgbox` of its own tag, or by a transient msgbox: Flutter's
    /// `msgBox` closes all others first).
    pub const MSGBOX: u32 = 1;
    /// Voice call waiting / incoming (cleared by started / closed).
    pub const VOICE: u32 = 2;
    /// File transfer confirm / job error, printer request, screenshot (no Rust-side close).
    /// (`update_privacy_mode` is no dialog: Flutter only refreshes state, and it comes on every
    /// connect; privacy-mode results come as msgboxes.)
    pub const PROMPT: u32 = 4;
}

/// Per UI session (`FlutterHandler`): dialog-type events raised by Rust. Written by the UI
/// event path, read by the overlay compositor every poll.
#[derive(Default)]
pub struct DialogState {
    seq: AtomicU64,
    last_ns: AtomicI64,
    open: AtomicU32,
    // Flutter's tag of the msgbox `MSGBOX` stands for (`msgbox_tag`), None while none is open.
    msgbox_tag: std::sync::Mutex<Option<String>>,
}

/// One read of a `DialogState`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DialogFacts {
    /// Dialog events so far (0: none).
    pub seq: u64,
    /// `mono_ns` of the last one.
    pub last_ns: i64,
    pub open: u32,
}

impl DialogState {
    /// A dialog-type event at `now_ns` (`mono_ns`); `open` the bits it leaves open (0: one
    /// Flutter closes by itself).
    pub fn event_at(&self, now_ns: i64, open: u32) {
        self.last_ns.store(now_ns, Ordering::Release);
        self.open.fetch_or(open, Ordering::AcqRel);
        self.seq.fetch_add(1, Ordering::AcqRel);
    }

    pub fn event(&self, open: u32) {
        self.event_at(mono_ns(), open);
    }

    /// A close event for `bits` (the sticky time still runs from the last event).
    pub fn close(&self, bits: u32) {
        self.open.fetch_and(!bits, Ordering::AcqRel);
    }

    pub fn facts(&self) -> DialogFacts {
        DialogFacts {
            seq: self.seq.load(Ordering::Acquire),
            last_ns: self.last_ns.load(Ordering::Acquire),
            open: self.open.load(Ordering::Acquire),
        }
    }

    /// `FlutterHandler::msgbox`: every msgbox is a dialog. Flutter's `msgBox` closes every other
    /// dialog first, so only this one is open after it. The ones Flutter closes itself on the
    /// next picture or reconnect (connecting, waiting for image, restarting) leave nothing
    /// open; any other stays open until a `cancel_msgbox` of its tag (or the band,
    /// `DialogGate`).
    pub fn msgbox(&self, msgtype: &str, title: &str, text: &str, link: &str) {
        let bits = msgbox_open_bits(msgtype, title, text);
        let mut tag = self.msgbox_tag.lock().unwrap();
        *tag = (bits != 0).then(|| msgbox_tag(msgtype, title, text, link));
        if bits == 0 {
            self.close(dialog::MSGBOX);
        }
        self.event(bits);
    }

    /// `FlutterHandler::cancel_msgbox`: Flutter closes only the dialog of that tag, so the
    /// msgbox counts as closed only when it is the one open. Cancels of other tags (the
    /// on-uac / wait-uac / elevation-error triplets) change nothing.
    pub fn cancel_msgbox(&self, tag: &str) {
        let mut open = self.msgbox_tag.lock().unwrap();
        if open.as_deref() == Some(tag) {
            *open = None;
            self.close(dialog::MSGBOX);
        }
    }

    /// `FlutterHandler::push_event_`: the other dialog-type events and the close events.
    pub fn ui_event(&self, name: &str) {
        match name {
            "override_file_confirm" | "job_error" | "printer_request" | "screenshot" => {
                self.event(dialog::PROMPT)
            }
            "on_voice_call_waiting" | "on_voice_call_incoming" => self.event(dialog::VOICE),
            "on_voice_call_started" | "on_voice_call_closed" => self.close(dialog::VOICE),
            _ => {}
        }
    }
}

/// Flutter's tag of a msgbox without its session prefix (`msgBox`: type-title-text-link), the
/// form `cancel_msgbox` sends.
pub fn msgbox_tag(msgtype: &str, title: &str, text: &str, link: &str) -> String {
    format!("{msgtype}-{title}-{text}-{link}")
}

/// The open bits of a msgbox: 0 for the ones Flutter closes on its own.
pub fn msgbox_open_bits(msgtype: &str, title: &str, text: &str) -> u32 {
    let transient = msgtype == "connecting"
        || msgtype.starts_with("restarting")
        || title == "Connecting..."
        || text == "Connected, waiting for image...";
    if transient {
        0
    } else {
        dialog::MSGBOX
    }
}

/// Process-wide monotonic ns (the dialog clock).
pub fn mono_ns() -> i64 {
    static T0: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    // +1: an event at the origin is not "no event".
    T0.get_or_init(std::time::Instant::now).elapsed().as_nanos().min(i64::MAX as u128) as i64 + 1
}

/// The compositor's view of one session's dialogs: blocked (`off=dialog`) from a dialog event
/// until the cursor *entered* the toolbar band after it (moved in from outside: the user is
/// back at the controls), or, once nothing is open any more, `DIALOG_STICKY_NS` after the last
/// event. A dialog Rust never sees close (most: Flutter closes them) needs the band. Without a
/// band (`top_px=0`: `has_band` false) nothing could clear an open one: the sticky time alone.
#[derive(Default)]
pub struct DialogGate {
    seq: u64,
    was_in: bool,
    entered: bool,
}

impl DialogGate {
    pub fn observe(&mut self, now_ns: i64, f: DialogFacts, in_band: bool, has_band: bool) -> bool {
        if f.seq != self.seq {
            // A new event: the band must be entered again (sitting in it does not count).
            self.seq = f.seq;
            self.entered = false;
        } else if in_band && !self.was_in {
            self.entered = true;
        }
        self.was_in = in_band;
        if f.seq == 0 || self.entered {
            return false;
        }
        (has_band && f.open != 0) || now_ns - f.last_ns < DIALOG_STICKY_NS
    }
}

// ---- Leave handshake (threads-1) ----

/// The compositor's side of one visual's leave. The compositor never re-feeds (that would use
/// the decoder's immediate context off its thread): it asks the display's video thread, which
/// re-feeds its own snapshot and answers with `Msg::Leave`; no answer in `ASK_TIMEOUT_NS`: the
/// visual goes without a re-feed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LeaveAsk {
    asked_ns: Option<i64>,
    detach_at_ns: Option<i64>,
}

impl LeaveAsk {
    /// A leave is wanted: true when the request is new (post it to the video thread).
    pub fn ask(&mut self, now_ns: i64) -> bool {
        if self.leaving() {
            return false;
        }
        self.asked_ns = Some(now_ns);
        true
    }

    /// The video thread's leave (an answer, or its own): `immediate` when its re-feed could not
    /// reach Flutter. Returns true to detach now.
    pub fn answer(&mut self, now_ns: i64, immediate: bool, delay_ns: i64) -> bool {
        self.asked_ns = None;
        if immediate {
            return true;
        }
        let at = now_ns + delay_ns;
        self.detach_at_ns = Some(self.detach_at_ns.map_or(at, |t| t.min(at)));
        false
    }

    /// Detach now: the leave delay ran out, or the ask went unanswered.
    pub fn due(&self, now_ns: i64) -> bool {
        self.deadline().map_or(false, |d| now_ns >= d)
    }

    pub fn deadline(&self) -> Option<i64> {
        let ask = self.asked_ns.map(|t| t + ASK_TIMEOUT_NS);
        match (ask, self.detach_at_ns) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    /// An ask still unanswered (for the log).
    pub fn unanswered(&self) -> bool {
        self.asked_ns.is_some() && self.detach_at_ns.is_none()
    }

    pub fn leaving(&self) -> bool {
        self.asked_ns.is_some() || self.detach_at_ns.is_some()
    }
}

/// An attached visual whose display has had no present for `idle_ms` (integration-1): the video
/// thread stopped (display switch, stalled stream) and nothing else would take it down.
/// `last_present_ns` 0: never presented (not idle; nothing attached yet).
pub fn idle(now_ns: i64, last_present_ns: i64, idle_ms: u32) -> bool {
    last_present_ns != 0 && now_ns - last_present_ns >= idle_ms as i64 * 1_000_000
}

/// The leave delay: `LEAVE_REFRESHES` refresh periods, at least `LEAVE_MIN_NS`.
pub fn leave_delay_ns(refresh_ns: i64) -> i64 {
    (LEAVE_REFRESHES * refresh_ns.max(1)).max(LEAVE_MIN_NS)
}

/// When the visual goes after a leave: at once only when a wanted re-feed of the last texture
/// did not reach Flutter (the view does not show this display, or the session is closed:
/// nothing to wait for); else after `leave_delay_ns` (Flutter presents the re-fed or freshly
/// fed texture first).
pub fn detach_now(refed: Option<bool>) -> bool {
    refed == Some(false)
}

/// A step's exit, in order: the re-feed first (`refeed`: the last presented texture to
/// Flutter, returns whether it got there), then the leave (`leave(immediate)`).
pub fn run_exit(s: &Step, refeed: impl FnOnce() -> bool, leave: impl FnOnce(bool)) {
    let refed = if s.refeed { Some(refeed()) } else { None };
    if s.leave {
        leave(detach_now(refed));
    }
}

/// Client-size debounce: `true` while the size changed less than `RESIZE_DEBOUNCE_NS` ago.
#[derive(Default)]
pub struct SizeWatch {
    last: Option<(i32, i32)>,
    changed_ns: i64,
}

impl SizeWatch {
    pub fn observe(&mut self, now_ns: i64, size: (i32, i32)) -> bool {
        match self.last {
            Some(s) if s == size => {}
            Some(_) => {
                self.last = Some(size);
                self.changed_ns = now_ns;
            }
            None => {
                // The first look is not a change.
                self.last = Some(size);
                self.changed_ns = i64::MIN / 2;
            }
        }
        now_ns - self.changed_ns < RESIZE_DEBOUNCE_NS
    }
}

// ---- State machine ----

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Off,
    /// The first frame went into the unattached swapchain; the compositor attaches it.
    Arming,
    On,
    /// Flutter fed again; the visual goes after `LEAVE_REFRESHES` refresh periods.
    Leaving,
    /// A fallback hit: the Flutter path until the next decoder reset.
    Failed,
}

impl Phase {
    pub fn as_str(&self) -> &'static str {
        match self {
            Phase::Off => "off",
            Phase::Arming => "arming",
            Phase::On => "on",
            Phase::Leaving => "leaving",
            Phase::Failed => "failed",
        }
    }
}

/// What the decoder does with one frame that is to be shown.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Step {
    /// Copy into the overlay swapchain and present.
    pub present: bool,
    /// Hand the texture to Flutter (`TEXTURE_FEED`).
    pub feed: bool,
    /// The release gate lets the frame through (`Bypass::Overlay`).
    pub bypass_gate: bool,
    /// Ask the compositor to attach the swapchain (after the present).
    pub attach: bool,
    /// Ask the compositor to leave (detach after `leave_delay_ns`; at once only when a wanted
    /// `refeed` did not reach Flutter, `detach_now`).
    pub leave: bool,
    /// Before the leave: hand the last presented texture to Flutter again (Flutter's copy may
    /// be up to an arm block old in `ov`), so the picture under the visual is current when it
    /// goes (com-3). Comes with `leave`; `run_exit` keeps the order.
    pub refeed: bool,
    /// Back on the Flutter path: reset the release gate before its decision.
    pub reset_gate: bool,
}

const FLUTTER: Step = Step {
    present: false,
    feed: true,
    bypass_gate: false,
    attach: false,
    leave: false,
    refeed: false,
    reset_gate: false,
};

/// `Off -> Arming -> On -> Leaving -> Off`, plus `Failed`. One per display (video thread).
pub struct Machine {
    phase: Phase,
    on_frames: u32,
    arming_since_ns: i64,
    leave_until_ns: i64,
    rearm_after_ns: i64,
}

impl Default for Machine {
    fn default() -> Self {
        Self {
            phase: Phase::Off,
            on_frames: 0,
            arming_since_ns: 0,
            leave_until_ns: 0,
            rearm_after_ns: i64::MIN,
        }
    }
}

impl Machine {
    pub fn phase(&self) -> Phase {
        self.phase
    }

    /// Re-arm is held back until this time (after a return to Flutter).
    pub fn rearm_after_ns(&self) -> i64 {
        self.rearm_after_ns
    }

    fn to_off(&mut self, now_ns: i64) -> Step {
        self.phase = Phase::Off;
        self.rearm_after_ns = now_ns + REARM_DEBOUNCE_NS;
        Step {
            reset_gate: true,
            ..FLUTTER
        }
    }

    /// One frame to be shown at `now_ns`. `want`: the arm is an overlay arm, the frame is a GPU
    /// texture, the window is eligible and nothing failed. `feed_arm`: the arm feeds Flutter.
    /// `attached`: the compositor has the visual committed. `refresh_ns`: the refresh period.
    pub fn frame(
        &mut self,
        now_ns: i64,
        want: bool,
        feed_arm: bool,
        attached: bool,
        refresh_ns: i64,
    ) -> Step {
        match self.phase {
            Phase::Failed => FLUTTER,
            Phase::Off => {
                if want && now_ns >= self.rearm_after_ns {
                    self.phase = Phase::Arming;
                    self.arming_since_ns = now_ns;
                    Step {
                        present: true,
                        feed: true,
                        bypass_gate: true,
                        attach: true,
                        ..FLUTTER
                    }
                } else {
                    FLUTTER
                }
            }
            Phase::Arming => {
                if !want {
                    // The attach may land anyway: the compositor detaches it.
                    let s = self.to_off(now_ns);
                    return Step { leave: true, ..s };
                }
                if attached {
                    self.phase = Phase::On;
                    self.on_frames = 0;
                    return self.on_frame(feed_arm);
                }
                if now_ns - self.arming_since_ns >= ARM_TIMEOUT_NS {
                    let s = self.to_off(now_ns);
                    return Step { leave: true, ..s };
                }
                Step {
                    present: true,
                    feed: true,
                    bypass_gate: true,
                    ..FLUTTER
                }
            }
            Phase::On => {
                if !attached {
                    // The compositor took it down on its own (window lost, failure).
                    return self.to_off(now_ns);
                }
                if !want {
                    self.phase = Phase::Leaving;
                    self.leave_until_ns = now_ns + leave_delay_ns(refresh_ns);
                    return Step {
                        present: true,
                        feed: true,
                        bypass_gate: true,
                        leave: true,
                        ..FLUTTER
                    };
                }
                self.on_frame(feed_arm)
            }
            Phase::Leaving => {
                if !attached || now_ns >= self.leave_until_ns {
                    self.to_off(now_ns)
                } else {
                    Step {
                        present: true,
                        feed: true,
                        bypass_gate: true,
                        ..FLUTTER
                    }
                }
            }
        }
    }

    fn on_frame(&mut self, feed_arm: bool) -> Step {
        self.on_frames = self.on_frames.saturating_add(1);
        Step {
            present: true,
            feed: feed_arm || self.on_frames <= FEED_STOP_FRAMES,
            bypass_gate: true,
            ..FLUTTER
        }
    }

    /// The presenter cannot present this frame (size or device changed, decoder reset): back
    /// to Flutter at once. The visual still goes only after the re-feed and the leave delay
    /// (from `On`/`Leaving`; `Arming` fed every frame).
    pub fn force_off(&mut self, now_ns: i64) -> Step {
        let refeed = matches!(self.phase, Phase::On | Phase::Leaving);
        match self.phase {
            Phase::Failed => FLUTTER,
            Phase::Off => FLUTTER,
            _ => Step {
                leave: true,
                refeed,
                ..self.to_off(now_ns)
            },
        }
    }

    /// A fallback: Flutter until `reset_failed`. Returns the step for this frame (from an
    /// overlay phase: re-feed, leave, gate reset).
    pub fn fail(&mut self) -> Step {
        let was_overlay = matches!(self.phase, Phase::Arming | Phase::On | Phase::Leaving);
        let refeed = matches!(self.phase, Phase::On | Phase::Leaving);
        self.phase = Phase::Failed;
        Step {
            reset_gate: was_overlay,
            leave: was_overlay,
            refeed,
            ..FLUTTER
        }
    }

    /// The compositor asked for a leave (cursor band, dialog, idle, ...): serviced on the video
    /// thread, with or without a frame. From `On`/`Leaving` it re-feeds the snapshot first (the
    /// visual may be the only current picture); the state itself moves on the next frame
    /// (`leaving` makes the frame unwanted) or when the detach lands.
    pub fn service(&self) -> Step {
        Step {
            leave: true,
            refeed: matches!(self.phase, Phase::On | Phase::Leaving),
            feed: true,
            ..Step::default()
        }
    }

    /// An arming that never attached, at `ARM_TIMEOUT_NS`, when no frame came to end it (the
    /// video thread's timed wait): Off with the leave, as `frame` would. None otherwise, also
    /// once the visual is attached (the next frame turns that into `On`; `wake` holds while
    /// it is attached).
    pub fn expire_arming(&mut self, now_ns: i64, attached: bool) -> Option<Step> {
        if self.phase != Phase::Arming || attached || now_ns - self.arming_since_ns < ARM_TIMEOUT_NS
        {
            return None;
        }
        let s = self.to_off(now_ns);
        Some(Step { leave: true, ..s })
    }

    /// Decoder reset: a failed overlay may try again.
    pub fn reset_failed(&mut self) {
        if self.phase == Phase::Failed {
            self.phase = Phase::Off;
        }
    }
}

/// p50/p90 of `v` (sorted in place): the nearest-rank values, as `Samples::summary`.
pub fn p50_p90(v: &mut [u32]) -> Option<(u32, u32)> {
    if v.is_empty() {
        return None;
    }
    v.sort_unstable();
    let n = v.len();
    let rank = |p: f64| ((p * n as f64).ceil() as usize).clamp(1, n) - 1;
    Some((v[rank(0.5)], v[rank(0.9)]))
}

/// Superseded presents between two `GetFrameStatistics` reads (estimate): presents that got no
/// refresh of their own (`dPresentCount - dPresentRefreshCount`, never negative).
pub fn superseded(prev: (u32, u32), cur: (u32, u32)) -> u32 {
    let dp = cur.0.wrapping_sub(prev.0);
    let dr = cur.1.wrapping_sub(prev.1);
    // A wrapped or reset counter (a new swapchain) is not an estimate.
    if dp > 1_000_000 || dr > 1_000_000 {
        return 0;
    }
    dp.saturating_sub(dr)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: i64 = 1_000_000;
    const REFRESH: i64 = 16_666_667;

    #[test]
    fn latency_video_overlay_tune_parse() {
        let (t, p) = OverlayTune::parse("");
        assert!(p.is_empty());
        assert_eq!(t, OverlayTune::default());
        assert_eq!(t.mode, Mode::Off);
        assert_eq!(t.arms, vec![Arm::Ov]);
        let (t, p) = OverlayTune::parse("mode=on;ab_s=10;arms=flutter/ov/ovfeed;log=1");
        assert!(p.is_empty(), "{p:?}");
        assert_eq!(
            t,
            OverlayTune {
                mode: Mode::On,
                ab_s: 10,
                arms: vec![Arm::Flutter, Arm::Ov, Arm::OvFeed],
                log: true,
                ..OverlayTune::default()
            }
        );
        let (t, p) = OverlayTune::parse(
            "MODE=On; ab_s=600; arms=OV/flutter; seed=7; geo=src; lat=3; buf=4; hwnd=fg; probe=y; log=0",
        );
        assert!(p.is_empty(), "{p:?}");
        assert_eq!(t.mode, Mode::On);
        assert_eq!(t.arms, vec![Arm::Ov, Arm::Flutter]);
        assert_eq!((t.seed, t.lat, t.buf, t.probe, t.log), (7, 3, 4, true, false));
        assert_eq!((t.latency(), t.buffers()), (3, 4));
        assert_eq!(OverlayTune::default().latency(), 1);
        assert_eq!(OverlayTune::default().buffers(), 2);
        // Out of range, M2/M3 values and unknown keys are ignored one by one.
        for bad in [
            "ab_s=3",
            "ab_s=601",
            "arms=",
            "arms=ov//flutter",
            "arms=ov/s1",
            "arms=ovhold",
            "arms=tear",
            "arms=ov/ov/ov/ov/ov/ov/ov",
            "geo=fs",
            "hwnd=dart",
            "lat=4",
            "buf=1",
            "buf=5",
            "probe=2",
            "mode=observe",
            "seed=-1",
            "idle_ms=0",
            "idle_ms=99",
            "idle_ms=5001",
            "top_px=1001",
            "top_px=-1",
            "band=left",
        ] {
            let (t, p) = OverlayTune::parse(&format!("mode=on;{bad}"));
            assert_eq!(p.len(), 1, "{bad}: {p:?}");
            assert_eq!(
                t,
                OverlayTune {
                    mode: Mode::On,
                    ..OverlayTune::default()
                },
                "{bad}"
            );
        }
        assert_eq!(
            OverlayTune::parse("mode=on;handle=block").1,
            vec!["handle: unknown".to_owned()]
        );
        // idle_ms / top_px.
        let (t, p) = OverlayTune::parse("mode=on;idle_ms=100;top_px=0");
        assert!(p.is_empty(), "{p:?}");
        assert_eq!((t.idle_ms, t.top_px), (100, 0));
        let (t, _) = OverlayTune::parse("mode=on;idle_ms=5000;top_px=1000;band=ALL");
        assert_eq!((t.idle_ms, t.top_px, t.band), (5000, 1000, BandMode::All));
        assert_eq!(OverlayTune::default().band, BandMode::Top);
        assert_eq!(
            (OverlayTune::default().idle_ms, OverlayTune::default().top_px),
            (IDLE_MS_DEFAULT, TOP_PX_DEFAULT)
        );
        // `lat=0`/`buf=0`/`ab_s=0`: the defaults.
        let (t, p) = OverlayTune::parse("mode=on;lat=0;buf=0;ab_s=0");
        assert!(p.is_empty());
        assert_eq!(t.latency(), 1);
        assert_eq!(t.buffers(), 2);
    }

    #[test]
    fn latency_video_overlay_tune_canonical() {
        for text in [
            "",
            "mode=on",
            "mode=on;ab_s=10;arms=flutter/ov/ovfeed;log=1",
            "mode=on;ab_s=5;arms=ovfeed/ov;seed=99;lat=2;buf=3;probe=1",
            "mode=on;idle_ms=1000;top_px=0",
            "mode=on;band=all;top_px=60",
        ] {
            let t = OverlayTune::from_text(text);
            let c = t.canonical();
            let (back, p) = OverlayTune::parse(&c);
            assert!(p.is_empty(), "{c}: {p:?}");
            assert_eq!(back, t, "{c}");
        }
        assert_eq!(
            OverlayTune::from_text("mode=on;ab_s=10;arms=flutter/ov/ovfeed;log=1").canonical(),
            "mode=on;ab_s=10;arms=flutter/ov/ovfeed;seed=1;geo=src;lat=0;buf=0;hwnd=fg;probe=0;log=1;idle_ms=300;top_px=72;band=top"
        );
    }

    #[test]
    fn latency_video_overlay_schedule() {
        let t = OverlayTune::from_text("mode=on;ab_s=10;arms=flutter/ov/ovfeed;seed=3");
        let block_ns = 10_000_000_000i64;
        let base = (698_000_000_000_000i64 / (3 * block_ns)) * 3 * block_ns;
        let mut orders = Vec::new();
        for cycle in 0..30 {
            let mut seen: Vec<&str> = (0..3)
                .map(|b| arm_at(base + (cycle * 3 + b) * block_ns + 5, &t).1.as_str())
                .collect();
            orders.push(seen.clone());
            seen.sort();
            assert_eq!(seen, vec!["flutter", "ov", "ovfeed"], "cycle {cycle}");
        }
        assert!(orders.iter().any(|o| *o != orders[0]), "not one fixed order");
        // Block numbers and edges as the gate.
        let now = base + 17 * block_ns + 1;
        assert_eq!(arm_at(now, &t).0, base / block_ns + 17);
        assert_eq!(arm_at(base + 4 * block_ns, &t).0, base / block_ns + 4);
        assert_eq!(arm_at(base + 4 * block_ns - 1, &t).0, base / block_ns + 3);
        // The same permutation as the gate's for the same seed and arm count.
        for b in 0..60i64 {
            let ns = base + b * block_ns;
            let (blk, idx) = release_gate::arm_index_at(ns, 10, 3, 3).unwrap();
            assert_eq!(arm_at(ns, &t), (blk, t.arms[idx]));
        }
        // No arms: the first one.
        let t = OverlayTune::from_text("mode=on;arms=ovfeed/ov");
        assert_eq!(arm_at(now, &t), (0, Arm::OvFeed));
        assert_eq!(arm_at(now, &OverlayTune::from_text("mode=on")), (0, Arm::Ov));
        assert!(Arm::Ov.overlay() && Arm::OvFeed.overlay() && !Arm::Flutter.overlay());
        assert!(!Arm::Ov.feed() && Arm::OvFeed.feed() && Arm::Flutter.feed());
    }

    #[test]
    fn latency_video_overlay_geometry() {
        // 1080p into a 1080p fullscreen view: 1:1, nearest.
        let view = view_in_target((0, 0), 1920, 1080);
        let p = fit(1920, 1080, view).unwrap();
        assert_eq!(p.dst, Rect::new(0, 0, 1920, 1080));
        assert_eq!((p.scale_x, p.scale_y), (1.0, 1.0));
        assert_eq!(p.filter, Filter::Nearest);
        assert_eq!(p.clip, view);
        // 1440p source on a 1080p laptop panel: scaled, linear.
        let p = fit(2560, 1440, view).unwrap();
        assert_eq!(p.dst, Rect::new(0, 0, 1920, 1080));
        assert_eq!(p.scale_x, 0.75);
        assert_eq!(p.filter, Filter::Linear);
        // 4:3 into 16:9: pillarbox, centred, integer px.
        let p = fit(1024, 768, view).unwrap();
        assert_eq!(p.dst, Rect::new(240, 0, 1680, 1080));
        assert_eq!(p.dst.w(), 1440);
        // 16:10 into 16:9 at 2560x1600 -> 1728x1080, x = (1920-1728)/2 = 96.
        let p = fit(2560, 1600, view).unwrap();
        assert_eq!(p.dst, Rect::new(96, 0, 1824, 1080));
        // Odd remainder rounds down (left/top), the size is exact.
        let p = fit(1000, 1000, view_in_target((0, 0), 1001, 500)).unwrap();
        assert_eq!(p.dst, Rect::new(250, 0, 750, 500));
        // Rounding of the scaled size: 1366x768 into 1920x1080 (s = 1920/1366, h = 1079.47).
        let p = fit(1366, 768, view).unwrap();
        assert_eq!(p.dst, Rect::new(0, 0, 1920, 1079));
        assert_eq!(p.filter, Filter::Linear);
        // The MapWindowPoints origin moves everything ([A4]: non-client offset).
        let view = view_in_target((8, 31), 1904, 1041);
        let p = fit(1904, 1041, view).unwrap();
        assert_eq!(p.dst, Rect::new(8, 31, 1912, 1072));
        assert_eq!(p.clip, view);
        assert_eq!(p.filter, Filter::Nearest);
        // Smaller source than the view: upscaled like Flutter's adaptive style.
        let p = fit(960, 540, view_in_target((0, 0), 1920, 1080)).unwrap();
        assert_eq!(p.dst, Rect::new(0, 0, 1920, 1080));
        assert_eq!(p.scale_x, 2.0);
        // Degenerate.
        assert!(fit(0, 1080, view).is_none());
        assert!(fit(1920, 1080, Rect::default()).is_none());
        assert_eq!(Rect::new(1, 2, 3, 4).offset(10, 20), Rect::new(11, 22, 13, 24));
        assert_eq!(Rect::new(8, 31, 1912, 1072).to_string(), "8,31,1904x1041");
    }

    fn good_facts() -> WinFacts {
        let mon = Rect::new(0, 0, 1920, 1080);
        WinFacts {
            dcomp: true,
            ui: Ok(()),
            candidates: 1,
            fg: true,
            iconic: false,
            views: 1,
            client: mon,
            monitor: mon,
            view: mon,
            resizing: false,
            others: 0,
            cursor_band: false,
        }
    }

    #[test]
    fn latency_video_overlay_eligibility() {
        assert_eq!(eligibility(&good_facts()), Ok(()));
        assert_eq!(eligibility(&WinFacts::default()), Err("no_dcomp"));
        let cases: Vec<(WinFacts, &str)> = vec![
            (WinFacts { dcomp: false, ..good_facts() }, "no_dcomp"),
            (WinFacts { ui: Err("multi_session"), ..good_facts() }, "multi_session"),
            (WinFacts { candidates: 0, ..good_facts() }, "no_window"),
            (WinFacts { candidates: 2, ..good_facts() }, "multi_window"),
            (WinFacts { fg: false, ..good_facts() }, "not_fg"),
            (WinFacts { iconic: true, ..good_facts() }, "iconic"),
            (WinFacts { views: 0, ..good_facts() }, "no_view"),
            (WinFacts { views: 2, ..good_facts() }, "multi_view"),
            (WinFacts { client: Rect::default(), ..good_facts() }, "empty"),
            (WinFacts { view: Rect::default(), ..good_facts() }, "empty"),
            (
                WinFacts {
                    client: Rect::new(0, 0, 1920, 1040),
                    view: Rect::new(0, 0, 1920, 1040),
                    ..good_facts()
                },
                "not_fullscreen",
            ),
            // Fullscreen on the second monitor is fine.
            (
                WinFacts {
                    client: Rect::new(1920, 0, 3840, 1080),
                    monitor: Rect::new(1920, 0, 3840, 1080),
                    ..good_facts()
                },
                "",
            ),
            (WinFacts { view: Rect::new(0, 40, 1920, 1080), ..good_facts() }, "view_not_client"),
            (WinFacts { resizing: true, ..good_facts() }, "resize"),
            (WinFacts { others: 1, ..good_facts() }, "other_window"),
            (WinFacts { cursor_band: true, ..good_facts() }, "cursor_band"),
            (WinFacts { ui: Err("view_style"), ..good_facts() }, "view_style"),
            (WinFacts { resizing: true, cursor_band: true, ..good_facts() }, "resize"),
            // Earlier rules win.
            (
                WinFacts {
                    ui: Err("multi_display"),
                    candidates: 2,
                    fg: false,
                    iconic: true,
                    ..good_facts()
                },
                "multi_display",
            ),
            (WinFacts { fg: false, iconic: true, resizing: true, ..good_facts() }, "not_fg"),
            (WinFacts { iconic: true, views: 0, ..good_facts() }, "iconic"),
        ];
        for (f, want) in cases {
            let got = eligibility(&f);
            if want.is_empty() {
                assert_eq!(got, Ok(()), "{f:?}");
            } else {
                assert_eq!(got, Err(want), "{f:?}");
            }
        }
    }

    #[test]
    fn latency_video_overlay_size_debounce() {
        let mut w = SizeWatch::default();
        assert!(!w.observe(0, (1920, 1080)), "the first look is stable");
        assert!(!w.observe(100 * MS, (1920, 1080)));
        assert!(w.observe(200 * MS, (1600, 900)));
        assert!(w.observe(200 * MS + RESIZE_DEBOUNCE_NS - 1, (1600, 900)));
        assert!(!w.observe(200 * MS + RESIZE_DEBOUNCE_NS, (1600, 900)));
        // Each change restarts the debounce.
        assert!(w.observe(1000 * MS, (1920, 1080)));
        assert!(w.observe(1100 * MS, (1920, 1000)));
        assert!(w.observe(1100 * MS + RESIZE_DEBOUNCE_NS - 1, (1920, 1000)));
        assert!(!w.observe(1100 * MS + RESIZE_DEBOUNCE_NS, (1920, 1000)));
    }

    #[test]
    fn latency_video_overlay_state_machine() {
        let mut m = Machine::default();
        let mut t = 1_000 * MS;
        // Off, not wanted: Flutter.
        assert_eq!(m.frame(t, false, false, false, REFRESH), FLUTTER);
        // Arming: present into the unattached swapchain, attach, Flutter still fed.
        let s = m.frame(t, true, false, false, REFRESH);
        assert_eq!(
            (s.present, s.feed, s.bypass_gate, s.attach, s.leave, s.reset_gate),
            (true, true, true, true, false, false)
        );
        assert_eq!(m.phase(), Phase::Arming);
        // Not attached yet: no second attach.
        t += 16 * MS;
        let s = m.frame(t, true, false, false, REFRESH);
        assert_eq!((s.present, s.feed, s.attach), (true, true, false));
        // Attached: On; `ov` keeps feeding FEED_STOP_FRAMES frames, then stops.
        let mut feeds = Vec::new();
        for _ in 0..5 {
            t += 16 * MS;
            let s = m.frame(t, true, false, true, REFRESH);
            assert!(s.present && s.bypass_gate && !s.attach && !s.leave);
            feeds.push(s.feed);
        }
        assert_eq!(m.phase(), Phase::On);
        assert_eq!(feeds, vec![true, true, false, false, false]);
        // `ovfeed` always feeds.
        let s = m.frame(t, true, true, true, REFRESH);
        assert!(s.feed);
        // Leaving: fed again at once, still presented, leave asked once.
        t += 16 * MS;
        let s = m.frame(t, false, false, true, REFRESH);
        assert_eq!(
            (s.present, s.feed, s.bypass_gate, s.leave, s.reset_gate),
            (true, true, true, true, false)
        );
        assert_eq!(m.phase(), Phase::Leaving);
        let leave_at = t;
        t += 10 * MS;
        let s = m.frame(t, false, false, true, REFRESH);
        assert_eq!((s.present, s.feed, s.bypass_gate, s.leave), (true, true, true, false));
        // After the leave delay (LEAVE_REFRESHES refreshes, at least LEAVE_MIN_NS): Off, the
        // gate is reset.
        t = leave_at + leave_delay_ns(REFRESH) - 1;
        assert!(m.frame(t, false, false, true, REFRESH).present);
        t = leave_at + leave_delay_ns(REFRESH);
        let s = m.frame(t, false, false, true, REFRESH);
        assert_eq!(s, Step { reset_gate: true, ..FLUTTER });
        assert_eq!(m.phase(), Phase::Off);
        // Re-arm debounce.
        let s = m.frame(t + REARM_DEBOUNCE_NS - 1, true, false, false, REFRESH);
        assert_eq!(s, FLUTTER);
        let s = m.frame(t + REARM_DEBOUNCE_NS, true, false, false, REFRESH);
        assert!(s.attach);
        assert_eq!(m.phase(), Phase::Arming);
        // Arming, then not wanted: straight back, leave (a late attach is undone).
        let s = m.frame(t + REARM_DEBOUNCE_NS + MS, false, false, false, REFRESH);
        assert_eq!(s, Step { leave: true, reset_gate: true, ..FLUTTER });
        assert_eq!(m.phase(), Phase::Off);
        // Arming never attached: gives up after ARM_TIMEOUT_NS.
        let t = t + 10_000 * MS;
        assert!(m.frame(t, true, false, false, REFRESH).attach);
        let s = m.frame(t + ARM_TIMEOUT_NS - 1, true, false, false, REFRESH);
        assert!(s.present && !s.leave);
        let s = m.frame(t + ARM_TIMEOUT_NS, true, false, false, REFRESH);
        assert_eq!(s, Step { leave: true, reset_gate: true, ..FLUTTER });
        assert_eq!(m.phase(), Phase::Off);
        assert_eq!(m.rearm_after_ns(), t + ARM_TIMEOUT_NS + REARM_DEBOUNCE_NS);
    }

    #[test]
    fn latency_video_overlay_state_machine_detach_and_fail() {
        let mut t = 0i64;
        let mut on = || {
            let mut m = Machine::default();
            m.frame(t, true, false, false, REFRESH);
            m.frame(t + MS, true, false, true, REFRESH);
            assert_eq!(m.phase(), Phase::On);
            t += 1000 * MS;
            m
        };
        // The compositor detached on its own (window lost): Off on the next frame.
        let mut m = on();
        let s = m.frame(5 * MS, true, false, false, REFRESH);
        assert_eq!(s, Step { reset_gate: true, ..FLUTTER });
        assert_eq!(m.phase(), Phase::Off);
        // Leaving ends early when the compositor detached already.
        let mut m = on();
        m.frame(5 * MS, false, false, true, REFRESH);
        assert_eq!(m.phase(), Phase::Leaving);
        let s = m.frame(6 * MS, false, false, false, REFRESH);
        assert!(s.reset_gate && s.feed && !s.present);
        // A new want during Leaving does not cut it short.
        let mut m = on();
        m.frame(5 * MS, false, false, true, REFRESH);
        let s = m.frame(6 * MS, true, false, true, REFRESH);
        assert_eq!(m.phase(), Phase::Leaving);
        assert!(s.feed && s.present);
        // force_off (size/device change, decoder reset): Flutter at once; the visual goes after
        // the re-feed and the leave delay.
        let mut m = on();
        let s = m.force_off(5 * MS);
        assert_eq!(s, Step { reset_gate: true, leave: true, refeed: true, ..FLUTTER });
        assert_eq!(m.phase(), Phase::Off);
        assert_eq!(m.rearm_after_ns(), 5 * MS + REARM_DEBOUNCE_NS);
        assert_eq!(Machine::default().force_off(0), FLUTTER);
        // From Arming every frame was fed: leave without a re-feed.
        let mut m = Machine::default();
        m.frame(0, true, false, false, REFRESH);
        assert_eq!(
            m.force_off(MS),
            Step { reset_gate: true, leave: true, ..FLUTTER }
        );
        // fail: Flutter until reset_failed, whatever is wanted.
        let mut m = on();
        let s = m.fail();
        assert_eq!(s, Step { reset_gate: true, leave: true, refeed: true, ..FLUTTER });
        for i in 0..3 {
            assert_eq!(m.frame(i * MS, true, false, true, REFRESH), FLUTTER);
        }
        assert_eq!(m.force_off(0), FLUTTER);
        m.reset_failed();
        assert_eq!(m.phase(), Phase::Off);
        assert!(m.frame(10_000 * MS, true, false, false, REFRESH).attach);
        // Failing from Off does not reset the gate (it was never bypassed).
        assert_eq!(Machine::default().fail(), FLUTTER);
    }

    fn close(a: (f32, f32), b: (i32, i32)) -> bool {
        (a.0 - b.0 as f32).abs() < 0.01 && (a.1 - b.1 as f32).abs() < 0.01
    }

    #[test]
    fn latency_video_overlay_placement() {
        // 4:3 source pillarboxed on a 1080p view behind an [A4] client offset.
        let view = view_in_target((8, 31), 1920, 1080);
        let p = fit(1024, 768, view).unwrap();
        assert_eq!(p.dst, Rect::new(248, 31, 1688, 1111));
        let l = layout(&p, 8, 4);
        // Offset and scale never on one visual.
        assert_eq!(l.pos, Node::at(248, 31));
        assert_eq!(l.content, Node::scaled(p.scale_x, p.scale_y));
        assert_eq!(l.clip, view);
        // Source corners land on the dst corners through content -> pos.
        let chain = [l.content, l.pos];
        assert!(close(through(&chain, (0.0, 0.0)), (248, 31)));
        assert!(close(through(&chain, (1024.0, 768.0)), (1688, 1111)));
        assert!(close(through(&chain, (512.0, 384.0)), (968, 571)));
        // The M1 bug (com-1): offset and scale on the content visual scale the offset too.
        let one = Node {
            offset: (p.dst.left as f32, p.dst.top as f32),
            scale: (p.scale_x, p.scale_y),
        };
        assert!(!close(one.apply((0.0, 0.0)), (248, 31)));
        // 1:1 at the origin: both forms agree, which is why a 1080p-on-1080p run hid it.
        let q = fit(1920, 1080, view_in_target((0, 0), 1920, 1080)).unwrap();
        let lq = layout(&q, 8, 4);
        assert!(close(through(&[lq.content, lq.pos], (1920.0, 1080.0)), (1920, 1080)));
        // Probes (com-2): each edge of the view, unscaled offsets, 4 px thick.
        let want = [
            (Rect::new(8, 31, 1928, 35)),
            (Rect::new(8, 1107, 1928, 1111)),
            (Rect::new(8, 31, 12, 1111)),
            (Rect::new(1924, 31, 1928, 1111)),
        ];
        for ((pos, content), r) in l.probes.iter().zip(want) {
            assert_eq!(pos.scale, (1.0, 1.0), "{r}");
            assert_eq!(content.offset, (0.0, 0.0), "{r}");
            let chain = [*content, *pos];
            assert!(close(through(&chain, (0.0, 0.0)), (r.left, r.top)), "{r}");
            assert!(close(through(&chain, (8.0, 8.0)), (r.right, r.bottom)), "{r}");
        }
        // A tiny view keeps the probe inside it.
        let tiny = fit(2, 2, Rect::new(0, 0, 2, 2)).unwrap();
        let lt = layout(&tiny, 8, 4);
        assert!(close(through(&[lt.probes[1].1, lt.probes[1].0], (0.0, 0.0)), (0, 0)));
        assert!(Rect::new(0, 0, 10, 10).intersects(&Rect::new(9, 9, 20, 20)));
        assert!(!Rect::new(0, 0, 10, 10).intersects(&Rect::new(10, 0, 20, 10)));
        assert!(!Rect::new(0, 0, 10, 10).intersects(&Rect::default()));
    }

    #[test]
    fn latency_video_overlay_idle_and_leave_delay() {
        let idle_ms = IDLE_MS_DEFAULT;
        let t0 = 5_000 * MS;
        assert!(!idle(t0, 0, idle_ms), "never presented");
        assert!(!idle(t0 + 299 * MS, t0, idle_ms));
        assert!(idle(t0 + 300 * MS, t0, idle_ms));
        assert!(idle(t0 + 10_000 * MS, t0, idle_ms));
        assert!(!idle(t0 + 999 * MS, t0, 1000));
        assert!(idle(t0 + 100 * MS, t0, 100));
        // Leave delay: two refreshes, at least 50 ms (120-144 Hz).
        assert_eq!(leave_delay_ns(REFRESH), LEAVE_MIN_NS);
        assert_eq!(leave_delay_ns(6_944_444), LEAVE_MIN_NS);
        assert_eq!(leave_delay_ns(40 * MS), 80 * MS);
        assert_eq!(leave_delay_ns(0), LEAVE_MIN_NS);
    }

    #[test]
    fn latency_video_overlay_cursor_band() {
        let client = Rect::new(0, 0, 1920, 1080);
        let px = band_px(48, 96);
        let mut b = CursorBand::default();
        let at = |b: &mut CursorBand, t: i64, c: (i32, i32)| {
            b.observe(t, in_band(Some(c), client, px, BandMode::Top))
        };
        assert!(!at(&mut b, 0, (960, 540)));
        // Into the band (y 0..47): ineligible.
        assert!(at(&mut b, 100 * MS, (960, 47)));
        assert!(at(&mut b, 110 * MS, (0, 0)));
        // Out of it: still ineligible for BAND_REARM_NS.
        assert!(at(&mut b, 200 * MS, (960, 48)));
        assert!(at(&mut b, 110 * MS + BAND_REARM_NS - 1, (960, 600)));
        assert!(!at(&mut b, 110 * MS + BAND_REARM_NS, (960, 600)));
        // Back in restarts it.
        let t = 2_000 * MS;
        assert!(at(&mut b, t, (1919, 10)));
        assert!(at(&mut b, t + 400 * MS, (1000, 1000)));
        assert!(!at(&mut b, t + 500 * MS, (1000, 1000)));
        // Other monitors / outside the client: not the band.
        for c in [(1920, 10), (-5, 10), (100, -1)] {
            assert!(!in_band(Some(c), client, px, BandMode::Top), "{c:?}");
        }
        // A client on a second monitor.
        let right = Rect::new(1920, 0, 3840, 1080);
        assert!(in_band(Some((1920, 5)), right, px, BandMode::Top));
        // Unknown cursor: in the band. px 0: no band at all.
        assert!(in_band(None, client, px, BandMode::Top));
        assert!(!in_band(Some((960, 0)), client, 0, BandMode::Top));
        assert!(!in_band(None, client, 0, BandMode::All));
    }

    #[test]
    fn latency_video_overlay_band_dpi() {
        // top_px is logical px: 72 at 100 / 125 / 150 %.
        assert_eq!(band_px(72, 96), 72);
        assert_eq!(band_px(72, 120), 90);
        assert_eq!(band_px(72, 144), 108);
        assert_eq!(band_px(72, 192), 144);
        assert_eq!(band_px(48, 120), 60);
        assert_eq!(band_px(1, 144), 2, "rounds half up");
        assert_eq!(band_px(0, 144), 0);
        assert_eq!(band_px(72, 0), 72, "unknown dpi: 96");
        let client = Rect::new(0, 0, 2560, 1440);
        // The finding's case: the collapse handle at y = 80 physical px at 125 %.
        let px = band_px(TOP_PX_DEFAULT, 120);
        assert!(in_band(Some((1280, 80)), client, px, BandMode::Top));
        assert!(in_band(Some((1280, 89)), client, px, BandMode::Top));
        assert!(!in_band(Some((1280, 90)), client, px, BandMode::Top));
        assert!(!in_band(Some((1280, 80)), client, band_px(48, 96), BandMode::Top));
        // band=all: every edge, `px` deep; the middle is free.
        let px = band_px(TOP_PX_DEFAULT, 144);
        assert_eq!(px, 108);
        for (c, want) in [
            ((1280, 107), true),
            ((1280, 108), false),
            ((1280, 1440 - 108), true),
            ((1280, 1440 - 109), false),
            ((107, 720), true),
            ((108, 720), false),
            ((2560 - 108, 720), true),
            ((2560 - 109, 720), false),
            ((1280, 720), false),
            ((2560, 720), false),
        ] {
            assert_eq!(in_band(Some(c), client, px, BandMode::All), want, "all {c:?}");
        }
        // band=top ignores the other edges.
        assert!(!in_band(Some((5, 720)), client, px, BandMode::Top));
        assert!(!in_band(Some((1280, 1439)), client, px, BandMode::Top));
    }

    #[test]
    fn latency_video_overlay_dialog_block() {
        let t0 = 1_000 * MS;
        let st = DialogState::default();
        let mut g = DialogGate::default();
        // No dialog yet.
        assert!(!g.observe(t0, st.facts(), false, true));
        // A msgbox Rust cannot see close: blocked past the sticky time, until the band is
        // entered.
        st.event_at(t0, msgbox_open_bits("error", "Connection Error", "x"));
        assert_eq!(st.facts().open, dialog::MSGBOX);
        assert!(g.observe(t0 + MS, st.facts(), false, true));
        assert!(g.observe(t0 + DIALOG_STICKY_NS + MS, st.facts(), false, true));
        assert!(!g.observe(t0 + DIALOG_STICKY_NS + 2 * MS, st.facts(), true, true), "band entered");
        assert!(!g.observe(t0 + DIALOG_STICKY_NS + 3 * MS, st.facts(), false, true));
        // Sitting in the band when the event comes is not an entry: out and in again.
        let t1 = 20_000 * MS;
        assert!(!g.observe(t1 - MS, st.facts(), true, true));
        st.event_at(t1, dialog::MSGBOX);
        assert!(g.observe(t1, st.facts(), true, true));
        assert!(g.observe(t1 + MS, st.facts(), true, true));
        assert!(g.observe(t1 + 2 * MS, st.facts(), false, true));
        assert!(!g.observe(t1 + 3 * MS, st.facts(), true, true));
        // A close event (cancel_msgbox) clears it, but the sticky time still runs.
        let mut g = DialogGate::default();
        let st = DialogState::default();
        st.msgbox("on-uac", "Prompt", "x", "");
        let t0 = st.facts().last_ns;
        assert!(g.observe(t0, st.facts(), false, true));
        st.cancel_msgbox(&msgbox_tag("on-uac", "Prompt", "x", ""));
        assert_eq!(st.facts().open, 0);
        assert!(g.observe(t0 + DIALOG_STICKY_NS - 1, st.facts(), false, true));
        assert!(!g.observe(t0 + DIALOG_STICKY_NS, st.facts(), false, true));
        // Each new event restarts the sticky time and needs a new band entry.
        st.event_at(t0 + 30_000 * MS, 0);
        assert!(g.observe(t0 + 30_000 * MS + 9_999 * MS, st.facts(), false, true));
        assert!(!g.observe(t0 + 40_000 * MS, st.facts(), false, true));
        // Transient msgboxes (Flutter closes them on the next picture / reconnect): only the
        // sticky time.
        for (ty, title, text) in [
            ("connecting", "Connecting...", "Connection in progress. Please wait."),
            ("info", "", "Connected, waiting for image..."),
            ("restarting", "Restarting remote device", "x"),
            ("restarting-show", "Connecting...", "x"),
        ] {
            assert_eq!(msgbox_open_bits(ty, title, text), 0, "{ty}");
        }
        for ty in ["error", "input-password", "on-uac", "wait-uac", "elevation-error", "info", "success", "relay-hint"] {
            assert_eq!(msgbox_open_bits(ty, "Privacy mode", "x"), dialog::MSGBOX, "{ty}");
        }
        // Other dialog-type events and their closes.
        let st = DialogState::default();
        st.ui_event("override_file_confirm");
        st.ui_event("on_voice_call_waiting");
        assert_eq!(st.facts().open, dialog::PROMPT | dialog::VOICE);
        assert_eq!(st.facts().seq, 2);
        st.ui_event("on_voice_call_closed");
        assert_eq!(st.facts().open, dialog::PROMPT);
        // Unrelated events change nothing; `update_privacy_mode` (every connect, no dialog in
        // Flutter) and `cancel_msgbox` (handled by tag) among them.
        let seq = st.facts().seq;
        for n in [
            "cursor_position",
            "msgbox",
            "switch_display",
            "peer_info",
            "permission",
            "update_privacy_mode",
            "cancel_msgbox",
        ] {
            st.ui_event(n);
        }
        assert_eq!(st.facts().seq, seq);
        assert_eq!(eligibility(&WinFacts { ui: Err("dialog"), ..good_facts() }), Err("dialog"));
        assert!(mono_ns() > 0);
    }

    /// dialogs-1: a connect (`update_privacy_mode` on every peer_info) leaves no dialog open,
    /// and without a band (`top_px=0`) an open one still ends with the sticky time.
    #[test]
    fn latency_video_overlay_dialog_privacy_and_no_band() {
        let st = DialogState::default();
        st.ui_event("update_privacy_mode");
        assert_eq!(st.facts(), DialogFacts::default());
        let mut g = DialogGate::default();
        assert!(!g.observe(MS, st.facts(), false, true));
        assert!(!g.observe(MS, st.facts(), false, false));
        // A prompt Rust never sees close: with a band it waits for an entry; without one the
        // sticky time ends it.
        let t0 = 1_000 * MS;
        st.event_at(t0, dialog::PROMPT);
        let mut banded = DialogGate::default();
        let mut bandless = DialogGate::default();
        let late = t0 + DIALOG_STICKY_NS;
        assert!(banded.observe(t0, st.facts(), false, true));
        assert!(bandless.observe(t0, st.facts(), false, false));
        assert!(bandless.observe(late - 1, st.facts(), false, false));
        assert!(!bandless.observe(late, st.facts(), false, false));
        assert!(banded.observe(late, st.facts(), false, true));
        // The compositor passes `has_band` from the band's pixel size.
        assert!(band_px(0, 144) <= 0);
        assert!(band_px(TOP_PX_DEFAULT, 0) > 0);
    }

    /// dialogs-2: only a cancel of the open msgbox's own tag closes it; a new msgbox replaces
    /// it (Flutter's `msgBox` closes all others), a transient one closes it.
    #[test]
    fn latency_video_overlay_dialog_msgbox_tags() {
        let st = DialogState::default();
        st.msgbox("custom-nocancel-success", "Successful", "Elevated", "");
        assert_eq!(st.facts().open, dialog::MSGBOX);
        // The ForegroundWindowElevated(false) triplet: other dialogs' tags.
        for tag in ["on-foreground-elevated", "wait-uac", "elevation-error"] {
            st.cancel_msgbox(tag);
        }
        st.cancel_msgbox(&msgbox_tag("on-uac", "Prompt", "Please wait for confirmation of UAC...", ""));
        assert_eq!(st.facts().open, dialog::MSGBOX, "a cancel of another tag");
        st.cancel_msgbox(&msgbox_tag("custom-nocancel-success", "Successful", "Elevated", ""));
        assert_eq!(st.facts().open, 0);
        // A cancel for a msgbox that was never open (the dead-path hide) changes nothing.
        let seq = st.facts().seq;
        st.cancel_msgbox(&msgbox_tag("custom-nocancel", "Dead path", "x", ""));
        assert_eq!((st.facts().open, st.facts().seq), (0, seq));
        // A newer msgbox replaces the tracked one: the old tag no longer closes anything.
        st.msgbox("error", "A", "x", "");
        st.msgbox("error", "B", "y", "http://l");
        st.cancel_msgbox(&msgbox_tag("error", "A", "x", ""));
        assert_eq!(st.facts().open, dialog::MSGBOX);
        st.cancel_msgbox(&msgbox_tag("error", "B", "y", "http://l"));
        assert_eq!(st.facts().open, 0);
        // A transient msgbox (connecting) closes the open one in Flutter too.
        st.msgbox("error", "C", "z", "");
        st.msgbox("connecting", "Connecting...", "Connection in progress. Please wait.", "");
        assert_eq!(st.facts().open, 0);
        st.cancel_msgbox(&msgbox_tag("error", "C", "z", ""));
        assert_eq!(st.facts().open, 0);
        // The cancel of a cancelled tag is a no-op, other bits stay.
        st.ui_event("on_voice_call_incoming");
        st.msgbox("error", "D", "w", "");
        st.cancel_msgbox(&msgbox_tag("error", "D", "w", ""));
        st.cancel_msgbox(&msgbox_tag("error", "D", "w", ""));
        assert_eq!(st.facts().open, dialog::VOICE);
    }

    /// handshake-4: an arming without frames ends at ARM_TIMEOUT_NS on the video thread's
    /// timed wait (Off, with the leave), so its wake is bounded; an attached one stays.
    #[test]
    fn latency_video_overlay_arming_expiry() {
        let t = 1_000 * MS;
        let mut m = Machine::default();
        assert_eq!(m.expire_arming(t, false), None, "off");
        let s = m.frame(t, true, false, false, REFRESH);
        assert_eq!(m.phase(), Phase::Arming);
        assert!(s.present && s.feed && s.bypass_gate);
        assert_eq!(m.expire_arming(t + ARM_TIMEOUT_NS - 1, false), None);
        assert_eq!(m.expire_arming(t + ARM_TIMEOUT_NS, true), None, "attached");
        assert_eq!(m.phase(), Phase::Arming);
        let s = m.expire_arming(t + ARM_TIMEOUT_NS, false).expect("expired");
        assert!(s.leave && s.reset_gate && !s.refeed && !s.present && !s.bypass_gate);
        assert_eq!(m.phase(), Phase::Off);
        assert_eq!(m.rearm_after_ns(), t + ARM_TIMEOUT_NS + REARM_DEBOUNCE_NS);
        assert_eq!(m.expire_arming(t + 2 * ARM_TIMEOUT_NS, false), None, "once");
        // The same end as the frame path at the timeout.
        let mut f = Machine::default();
        f.frame(t, true, false, false, REFRESH);
        assert_eq!(f.frame(t + ARM_TIMEOUT_NS, true, false, false, REFRESH), s);
    }

    #[test]
    fn latency_video_overlay_leave_handshake() {
        let t = 1_000 * MS;
        let delay = leave_delay_ns(REFRESH);
        // Compositor asks; a second ask is not posted again.
        let mut a = LeaveAsk::default();
        assert!(!a.leaving() && a.deadline().is_none() && !a.due(t));
        assert!(a.ask(t));
        assert!(!a.ask(t + MS));
        assert!(a.leaving() && a.unanswered());
        assert!(!a.due(t + ASK_TIMEOUT_NS - 1));
        // The video thread answers after re-feeding: detach after the leave delay.
        assert!(!a.answer(t + 20 * MS, false, delay));
        assert!(!a.unanswered());
        assert_eq!(a.deadline(), Some(t + 20 * MS + delay));
        assert!(!a.due(t + 20 * MS + delay - 1));
        assert!(a.due(t + 20 * MS + delay));
        // Its re-feed could not reach Flutter: at once.
        let mut a = LeaveAsk::default();
        a.ask(t);
        assert!(a.answer(t + MS, true, delay));
        // No answer (thread stuck or gone): due at the ask timeout, without a re-feed.
        let mut a = LeaveAsk::default();
        a.ask(t);
        assert_eq!(a.deadline(), Some(t + ASK_TIMEOUT_NS));
        assert!(a.due(t + ASK_TIMEOUT_NS) && a.unanswered());
        // A leave of the video thread's own (no ask): a later answer keeps the earlier time.
        let mut a = LeaveAsk::default();
        assert!(!a.answer(t, false, delay));
        assert!(!a.answer(t + 30 * MS, false, delay));
        assert_eq!(a.deadline(), Some(t + delay));
        assert!(!a.ask(t + MS), "already leaving");
        // The video thread's side: from On the request re-feeds first, then leaves.
        let mut m = Machine::default();
        m.frame(0, true, false, false, REFRESH);
        let s = m.service();
        assert!(s.leave && !s.refeed, "arming fed every frame");
        m.frame(MS, true, false, true, REFRESH);
        assert_eq!(m.phase(), Phase::On);
        let s = m.service();
        assert!(s.leave && s.refeed && !s.present);
        let log = std::cell::RefCell::new(Vec::new());
        run_exit(
            &s,
            || {
                log.borrow_mut().push("refeed");
                true
            },
            |now| log.borrow_mut().push(if now { "leave now" } else { "leave delayed" }),
        );
        assert_eq!(*log.borrow(), vec!["refeed", "leave delayed"]);
        // service() does not move the state: the next frame, unwanted while leaving, does.
        assert_eq!(m.phase(), Phase::On);
        let f = m.frame(2 * MS, false, false, true, REFRESH);
        assert!(f.present && f.feed && f.leave);
        assert_eq!(m.phase(), Phase::Leaving);
        assert!(m.service().refeed);
        // Off (e.g. after Arming gave up): leave without a re-feed, delayed.
        assert_eq!(Machine::default().service(), Step { leave: true, feed: true, ..Step::default() });
    }

    #[test]
    fn latency_video_overlay_view_style() {
        assert_eq!(view_style_ok("adaptive"), Ok(()));
        for s in ["original", "custom", "", "Adaptive", "fit"] {
            assert_eq!(view_style_ok(s), Err("view_style"), "{s}");
        }
        // As the UI check's error, it keeps the window ineligible with that reason.
        let f = WinFacts {
            ui: view_style_ok("original"),
            ..good_facts()
        };
        assert_eq!(eligibility(&f), Err("view_style"));
    }

    #[test]
    fn latency_video_overlay_refeed_before_detach() {
        // Every exit from On re-feeds before it leaves; the visual waits for the leave delay
        // unless the re-feed could not reach Flutter.
        let on = || {
            let mut m = Machine::default();
            m.frame(0, true, false, false, REFRESH);
            m.frame(MS, true, false, true, REFRESH);
            for i in 0..5 {
                m.frame((2 + i) * MS, true, false, true, REFRESH);
            }
            assert_eq!(m.phase(), Phase::On);
            m
        };
        let exits: Vec<(&str, Step)> = vec![
            ("force_off", on().force_off(10 * MS)),
            ("fail", on().fail()),
            ("leaving_force_off", {
                let mut m = on();
                m.frame(10 * MS, false, false, true, REFRESH);
                assert_eq!(m.phase(), Phase::Leaving);
                m.force_off(11 * MS)
            }),
        ];
        for (name, s) in exits {
            assert!(s.refeed && s.leave && s.feed && !s.present, "{name}: {s:?}");
            let log = std::cell::RefCell::new(Vec::new());
            run_exit(
                &s,
                || {
                    log.borrow_mut().push("refeed".to_owned());
                    true
                },
                |now| log.borrow_mut().push(format!("leave now={now}")),
            );
            assert_eq!(*log.borrow(), vec!["refeed", "leave now=false"], "{name}");
            // The view does not show this display (or the session closed): at once.
            let log = std::cell::RefCell::new(Vec::new());
            run_exit(
                &s,
                || {
                    log.borrow_mut().push("refeed".to_owned());
                    false
                },
                |now| log.borrow_mut().push(format!("leave now={now}")),
            );
            assert_eq!(*log.borrow(), vec!["refeed", "leave now=true"], "{name}");
        }
        // Leaves whose frame is fed directly (On -> Leaving, Arming -> Off): no re-feed, delayed.
        let mut m = on();
        let s = m.frame(10 * MS, false, false, true, REFRESH);
        assert!(s.leave && s.feed && !s.refeed);
        let log = std::cell::RefCell::new(Vec::new());
        run_exit(&s, || unreachable!(), |now| log.borrow_mut().push(now));
        assert_eq!(*log.borrow(), vec![false]);
        // Nothing to leave: nothing runs.
        run_exit(&FLUTTER, || unreachable!(), |_| unreachable!());
        assert!(!detach_now(None) && !detach_now(Some(true)) && detach_now(Some(false)));
    }

    #[test]
    fn latency_video_overlay_stats_helpers() {
        assert_eq!(p50_p90(&mut []), None);
        assert_eq!(p50_p90(&mut [5]), Some((5, 5)));
        let mut v: Vec<u32> = (1..=10).rev().collect();
        assert_eq!(p50_p90(&mut v), Some((5, 9)));
        assert_eq!(superseded((10, 100), (12, 101)), 1);
        assert_eq!(superseded((10, 100), (12, 102)), 0);
        assert_eq!(superseded((10, 100), (11, 105)), 0);
        assert_eq!(superseded((10, 100), (10, 100)), 0);
        // A reset counter is ignored.
        assert_eq!(superseded((500, 100), (3, 104)), 0);
    }
}
