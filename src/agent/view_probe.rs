// Input-lag probe of `rustdesk-agent view --input-probe N` (harness inputlag/DESIGN.md).
//
// The host shows tierr/inputprobe.html full screen (an Edge kiosk the harness starts). The page
// draws a black/white BAND near the bottom that encodes the pad zone its pointer is in (`id`),
// its state bits and a page frame counter, and it reacts to pointer moves on the PAD (a 16 x 8
// grid of zones in the middle of the screen). The probe sends one absolute mouse move to the
// centre of a random zone at `t_send`, then reads the band of every frame the client core hands
// to the UI callback until the band shows that zone: `t_seen`. Both are `Instant`s of this
// process (QPC on Windows), so e2e = t_seen - t_send needs no clock sync.
//
// Included in e2e: viewer queue -> uplink -> host SendInput -> Edge input-to-draw (rAF aligned)
// -> DWM -> wait for the capture tick -> capture, encode, send, network, FEC, pacing, decode, the
// RGBA conversion. NOT included: the viewer's own present (Flutter, vsync, panel scanout); the
// agent decodes into RAM (hwcodec RAM or software), the Flutter viewer may use the vram path.
//
// Safety: the only input this file can build is `probe_move` (MouseEvent mask 0 = move, no
// modifiers, no buttons), only to pad zone centres of the display rect the host announced, at
// most one move in flight, about 2-3 moves per second, at most MAX_N per run, and only while the
// latest decoded frame (<= 150 ms old) shows the probe page live, focused and not latched.
// Source-scan tests (view.rs) forbid every other input builder in the view files.

use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use base::message_proto::{Message, MouseEvent};
use serde_json::{json, Value};

/// Band layout id (the page's `LAYOUT`, compared by tests_py/test_inputlag.py).
pub const LAYOUT: &str = "ilag-band-1";
/// Schema of the probe records in `<tag>.jsonl`.
pub const SCHEMA: &str = "ilag-1";

// Geometry, as fractions of the streamed frame. tierr/inputprobe.html uses the same numbers
// (tests_py/test_inputlag.py compares them by regex).
pub const BAND_X0: f64 = 0.02;
pub const CELL_W: f64 = 0.03;
pub const CELLS: usize = 32;
pub const ROW_A_Y0: f64 = 0.80;
pub const ROW_B_Y0: f64 = 0.85;
pub const ROW_H: f64 = 0.05;
pub const PAD_X0: f64 = 0.20;
pub const PAD_W: f64 = 0.60;
pub const PAD_Y0: f64 = 0.25;
pub const PAD_H: f64 = 0.40;
pub const PAD_COLS: u32 = 16;
pub const PAD_ROWS: u32 = 8;
pub const ZONES: u32 = PAD_COLS * PAD_ROWS;
/// The central fraction of a zone (per axis) in which a pointer position counts.
pub const ZONE_CORE: f64 = 0.60;
/// Mean luma (R + 2G + B) / 4 below this is black, above `LUMA_HI` white, else unknown.
pub const LUMA_LO: u32 = 64;
pub const LUMA_HI: u32 = 192;
/// Unit of the band's ev2draw field (saturates at 255 units).
pub const EV2DRAW_UNIT_MS: f64 = 0.25;
/// Sample points (fractions of a cell): a 3 x 3 grid inside the central 50 % of the cell.
const SAMPLE_F: [f64; 3] = [0.375, 0.5, 0.625];
/// At most this many probes per run (`--input-probe`).
pub const MAX_N: u32 = 2000;
/// Data bits in the band (row A 15, row B 12; the 3 check bits come on top).
pub const DATA_BITS: usize = 27;

/// What the band of one frame says.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BandVals {
    pub id: u8,
    pub armed: bool,
    pub focus: bool,
    pub latched: bool,
    pub delayed: bool,
    pub frame: u8,
    pub ev2draw_q: u8,
}

impl BandVals {
    pub fn ev2draw_ms(&self) -> f64 {
        self.ev2draw_q as f64 * EV2DRAW_UNIT_MS
    }

    /// Row A's 15 bits (id 0..6, armed, focus, latched, delayed, frame 0..3), then row B's
    /// first 12 (frame 4..7, ev2draw 0..7).
    pub fn data_bits(&self) -> [bool; DATA_BITS] {
        let mut b = [false; DATA_BITS];
        for i in 0..7 {
            b[i] = (self.id >> i) & 1 == 1;
        }
        b[7] = self.armed;
        b[8] = self.focus;
        b[9] = self.latched;
        b[10] = self.delayed;
        for i in 0..8 {
            b[11 + i] = (self.frame >> i) & 1 == 1;
        }
        for i in 0..8 {
            b[19 + i] = (self.ev2draw_q >> i) & 1 == 1;
        }
        b
    }

    fn from_bits(b: &[bool; DATA_BITS]) -> Self {
        let num = |from: usize, n: usize| -> u8 {
            (0..n).fold(0u8, |acc, i| acc | ((b[from + i] as u8) << i))
        };
        BandVals {
            id: num(0, 7),
            armed: b[7],
            focus: b[8],
            latched: b[9],
            delayed: b[10],
            frame: num(11, 8),
            ev2draw_q: num(19, 8),
        }
    }
}

/// The 3-bit check: the number of set data bits, mod 8 (any single flipped bit changes it).
pub fn check_of(bits: &[bool; DATA_BITS]) -> u8 {
    (bits.iter().filter(|x| **x).count() % 8) as u8
}

/// The two band rows the page draws (true = white): row A = W B fiducial then 15 bit pairs
/// (b, !b); row B = B W fiducial then 15 bit pairs (12 data bits, 3 check bits).
pub fn encode_cells(v: &BandVals) -> ([bool; CELLS], [bool; CELLS]) {
    let d = v.data_bits();
    let c = check_of(&d);
    let mut a = [false; CELLS];
    let mut b = [false; CELLS];
    a[0] = true;
    b[1] = true;
    let mut rb = [false; 15];
    rb[..12].copy_from_slice(&d[15..27]);
    for i in 0..3 {
        rb[12 + i] = (c >> i) & 1 == 1;
    }
    for k in 0..15 {
        a[2 + 2 * k] = d[k];
        a[3 + 2 * k] = !d[k];
        b[2 + 2 * k] = rb[k];
        b[3 + 2 * k] = !rb[k];
    }
    (a, b)
}

/// One frame's band.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Band {
    Valid(BandVals),
    /// The fiducials are there but a bit cell is grey, a pair is not complementary or the check
    /// fails (a transition frame): never read as an id.
    Ambiguous,
    /// No band (no fiducials, or a frame too small / with a bad stride).
    Absent,
}

/// Reads the band of a decoded frame (any 4-byte format: the luma is symmetric in R and B).
pub fn read_band(img: &scrap::ImageRgb) -> Band {
    read_band_raw(&img.raw, img.w, img.h)
}

/// `read_band` on a raw buffer; the stride is raw.len() / h (ImageRgb has no stride field: the
/// rows are aligned to 1 or 64 bytes) and must be at least w * 4.
pub fn read_band_raw(raw: &[u8], w: usize, h: usize) -> Band {
    if w < 64 || h < 64 || raw.is_empty() {
        return Band::Absent;
    }
    let stride = raw.len() / h;
    if stride < w * 4 {
        return Band::Absent;
    }
    let cell = |y0: f64, i: usize| -> Option<bool> {
        let mut sum = 0u32;
        for fy in SAMPLE_F {
            let y = (((y0 + fy * ROW_H) * h as f64) as usize).min(h - 1);
            for fx in SAMPLE_F {
                let x = (((BAND_X0 + (i as f64 + fx) * CELL_W) * w as f64) as usize).min(w - 1);
                let p = y * stride + x * 4;
                sum += raw[p] as u32 + 2 * raw[p + 1] as u32 + raw[p + 2] as u32;
            }
        }
        // sum = 9 samples x 4 x luma
        let l = sum / 36;
        if l < LUMA_LO {
            Some(false)
        } else if l > LUMA_HI {
            Some(true)
        } else {
            None
        }
    };
    if cell(ROW_A_Y0, 0) != Some(true)
        || cell(ROW_A_Y0, 1) != Some(false)
        || cell(ROW_B_Y0, 0) != Some(false)
        || cell(ROW_B_Y0, 1) != Some(true)
    {
        return Band::Absent;
    }
    let pair = |y0: f64, k: usize| -> Option<bool> {
        match (cell(y0, 2 + 2 * k), cell(y0, 3 + 2 * k)) {
            (Some(x), Some(y)) if x != y => Some(x),
            _ => None,
        }
    };
    let mut d = [false; DATA_BITS];
    let mut c = 0u8;
    for k in 0..15 {
        match pair(ROW_A_Y0, k) {
            Some(x) => d[k] = x,
            None => return Band::Ambiguous,
        }
    }
    for k in 0..15 {
        match pair(ROW_B_Y0, k) {
            Some(x) if k < 12 => d[15 + k] = x,
            Some(x) => c |= (x as u8) << (k - 12),
            None => return Band::Ambiguous,
        }
    }
    if check_of(&d) != c {
        return Band::Ambiguous;
    }
    Band::Valid(BandVals::from_bits(&d))
}

/// Paints the band (and its black backing) into a 4-byte-per-pixel buffer, as the page does.
/// Used by the tests and the offline self-test.
pub fn paint_band(raw: &mut [u8], w: usize, h: usize, stride: usize, v: &BandVals) {
    paint_fill(raw, w, h, stride, (0.01, 0.99, 0.79, 0.91), 0);
    paint_cells(raw, w, h, stride, v, None);
}

/// Repaints the band cells of `v` (only those that differ from `prev`'s, when given: the
/// self-test's video thread repaints a few cells per frame, also in a debug build).
pub fn paint_cells(raw: &mut [u8], w: usize, h: usize, stride: usize, v: &BandVals, prev: Option<&BandVals>) {
    let (a, b) = encode_cells(v);
    let old = prev.map(encode_cells);
    for (r, (y0, row)) in [(ROW_A_Y0, a), (ROW_B_Y0, b)].into_iter().enumerate() {
        for (i, white) in row.iter().enumerate() {
            if let Some((oa, ob)) = &old {
                if (if r == 0 { oa[i] } else { ob[i] }) == *white {
                    continue;
                }
            }
            let x0 = BAND_X0 + i as f64 * CELL_W;
            paint_fill(raw, w, h, stride, (x0, x0 + CELL_W, y0, y0 + ROW_H), if *white { 255 } else { 0 });
        }
    }
}

fn paint_fill(raw: &mut [u8], w: usize, h: usize, stride: usize, (x0, x1, y0, y1): (f64, f64, f64, f64), val: u8) {
    let (xa, xb) = ((x0 * w as f64).round() as usize, ((x1 * w as f64).round() as usize).min(w));
    let (ya, yb) = ((y0 * h as f64).round() as usize, ((y1 * h as f64).round() as usize).min(h));
    if xa >= xb {
        return;
    }
    let px = [val, val, val, 255];
    for y in ya..yb {
        for p in raw[y * stride + xa * 4..y * stride + xb * 4].chunks_exact_mut(4) {
            p.copy_from_slice(&px);
        }
    }
}

/// The streamed display's rectangle in host virtual-desktop coordinates (set_display).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

/// The move target of zone `id` (its centre), or None for an empty rect / id out of range.
pub fn zone_target(r: Rect, id: u8) -> Option<(i32, i32)> {
    if r.w <= 0 || r.h <= 0 || id as u32 >= ZONES {
        return None;
    }
    let (col, row) = (id as u32 % PAD_COLS, id as u32 / PAD_COLS);
    let fx = PAD_X0 + PAD_W * (col as f64 + 0.5) / PAD_COLS as f64;
    let fy = PAD_Y0 + PAD_H * (row as f64 + 0.5) / PAD_ROWS as f64;
    Some((r.x + (r.w as f64 * fx).round() as i32, r.y + (r.h as f64 * fy).round() as i32))
}

/// The zone the page assigns to a position (inverse of zone_target): None outside the pad or
/// outside the central ZONE_CORE of a zone (the page ignores those).
pub fn zone_at(r: Rect, x: i32, y: i32) -> Option<u8> {
    if r.w <= 0 || r.h <= 0 {
        return None;
    }
    let fx = ((x - r.x) as f64 + 0.5) / r.w as f64;
    let fy = ((y - r.y) as f64 + 0.5) / r.h as f64;
    let gx = (fx - PAD_X0) / PAD_W * PAD_COLS as f64;
    let gy = (fy - PAD_Y0) / PAD_H * PAD_ROWS as f64;
    if !(gx >= 0.0 && gx < PAD_COLS as f64 && gy >= 0.0 && gy < PAD_ROWS as f64) {
        return None;
    }
    let lo = (1.0 - ZONE_CORE) / 2.0;
    let (ux, uy) = (gx.fract(), gy.fract());
    if ux < lo || ux > 1.0 - lo || uy < lo || uy > 1.0 - lo {
        return None;
    }
    Some((gy as u32 * PAD_COLS + gx as u32) as u8)
}

/// THE ONLY input this agent's view mode builds: an absolute pointer move (mask 0 = move, no
/// button, no modifiers), sent through Interface::send like any viewer input.
pub fn probe_move(x: i32, y: i32) -> Message {
    let mut msg = Message::new();
    msg.set_mouse_event(MouseEvent {
        mask: crate::input::MOUSE_TYPE_MOVE,
        x,
        y,
        ..Default::default()
    });
    msg
}

/// xorshift64* (seeded; the slot plan of a seed is the same on every run).
#[derive(Clone, Debug)]
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        let s = seed ^ 0x9E37_79B9_7F4A_7C15;
        Rng(if s == 0 { 0x2545_F491_4F6C_DD1D } else { s })
    }
    pub fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    /// Uniform in [0, 1) with 53 bits.
    pub fn unit(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 / (1u64 << 53) as f64
    }
    pub fn below(&mut self, n: u32) -> u32 {
        ((self.unit() * n as f64) as u32).min(n.saturating_sub(1))
    }
}

/// The probe plan.
#[derive(Clone, Debug, PartialEq)]
pub struct ProbeCfg {
    pub n: u32,
    pub seed: u64,
    /// The page's delay arm K (validation runs): odd ids react K page frames later.
    pub delay_arm: Option<u8>,
    /// Gap between the previous slot's resolution and the next slot, uniform in [lo, hi) ms
    /// (plus the dither below).
    pub gap_ms: (f64, f64),
    /// After the gap, a further U(0, dither_ms) on a timer that frame arrivals do not wake
    /// (ProbeIo::sleep): the gap's end is released by a Condvar that every decoded frame
    /// notifies, so without it about half the sends would fall microseconds after a frame
    /// arrival, i.e. at a fixed phase of the host's display/capture clock, which biases e2e by up
    /// to +-T/2 depending on the pipeline latency mod T. 100 ms is a whole number of periods at
    /// 60, 50, 30, 20 and 10 Hz, so the send phase is uniform against any of those clocks.
    pub dither_ms: f64,
    pub null_frac: f64,
    pub timeout_ms: u64,
    pub null_watch_ms: u64,
    /// No input unless the last valid band is at most this old.
    pub interlock_ms: u64,
    pub live_ms: u64,
    pub live_frames: usize,
    pub arm_ms: u64,
    /// Frames come but no valid band (or focus 0) this long: stop.
    pub lost_ms: u64,
    /// No frame at all this long: stop.
    pub stall_ms: u64,
    pub max_timeouts: u32,
    pub max_strays: u32,
    pub window_ms: u64,
}

impl ProbeCfg {
    pub fn new(n: u32, seed: u64, delay_arm: Option<u8>) -> Self {
        ProbeCfg {
            n: n.min(MAX_N),
            seed,
            delay_arm,
            gap_ms: (250.0, 650.0),
            dither_ms: 100.0,
            null_frac: 0.10,
            timeout_ms: 1000,
            null_watch_ms: 300,
            interlock_ms: 150,
            live_ms: 20_000,
            live_frames: 8,
            arm_ms: 1000,
            lost_ms: 500,
            stall_ms: 3000,
            max_timeouts: 3,
            max_strays: 3,
            window_ms: 5000,
        }
    }

    pub fn head_json(&self) -> Value {
        json!({"n": self.n, "seed": self.seed, "gap_ms": [self.gap_ms.0, self.gap_ms.1], "dither_ms": self.dither_ms, "null_frac": self.null_frac,
               "timeout_ms": self.timeout_ms, "null_watch_ms": self.null_watch_ms, "interlock_ms": self.interlock_ms,
               "live_ms": self.live_ms, "arm_ms": self.arm_ms, "lost_ms": self.lost_ms, "stall_ms": self.stall_ms,
               "layout": LAYOUT, "schema": SCHEMA, "delay_arm": self.delay_arm, "view_only": false,
               "input": "absolute mouse move only (mask 0, no buttons, no modifiers) to pad zone centres"})
    }
}

/// Per-window frame counters (`probe_window` records).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Win {
    pub frames: u64,
    pub valid: u64,
    pub ambiguous: u64,
    pub absent: u64,
    pub page_dup: u64,
    pub page_skip: u64,
    pub focus0: u64,
    pub latched: u64,
    pub other_display: u64,
}

/// The first frame that showed a probe's zone.
#[derive(Clone, Copy, Debug)]
pub struct Seen {
    pub t: Instant,
    pub frames_waited: u32,
    pub ambiguous_before: u32,
    pub vals: BandVals,
}

#[derive(Clone, Debug)]
struct Pending {
    id: u8,
    prev: Option<u8>,
    frames: u32,
    ambiguous: u32,
    seen: Option<Seen>,
    mismatch: Option<u8>,
}

#[derive(Default)]
struct St {
    display: Option<usize>,
    last_frame: Option<Instant>,
    last_valid: Option<(Instant, BandVals)>,
    recent: VecDeque<(Instant, u8)>,
    prev_page_frame: Option<u8>,
    focus0_since: Option<Instant>,
    win: Win,
    pending: Option<Pending>,
    /// Null slot: the id when it began, and whether it changed (or the page latched).
    watch: Option<(Option<u8>, bool)>,
    rect: Option<Rect>,
    rect_changes: u32,
    keyboard_revoked: bool,
    no_pixels: bool,
    latched_seen: bool,
}

/// What the runner reads about the latest frames.
#[derive(Clone, Debug)]
pub struct Snap {
    pub last_frame: Option<Instant>,
    pub last_valid: Option<(Instant, BandVals)>,
    pub distinct_recent: usize,
    pub focus0_since: Option<Instant>,
    pub rect: Option<Rect>,
    pub rect_changes: u32,
    pub keyboard_revoked: bool,
    pub no_pixels: bool,
    pub latched_seen: bool,
}

/// The probe's shared state: fed by the handler (video thread, io_loop), read by the runner.
#[derive(Default)]
pub struct Probe {
    m: Mutex<St>,
    cv: Condvar,
}

const RECENT: Duration = Duration::from_secs(2);

impl Probe {
    pub fn new() -> Self {
        Self::default()
    }

    /// Only frames of this display are read (others are counted); None = any.
    pub fn set_display(&self, d: Option<usize>) {
        if let Ok(mut g) = self.m.lock() {
            g.display = d;
        }
    }

    /// From `on_rgba` (video thread), first thing: reads the band of a shown frame.
    pub fn on_frame(&self, display: usize, img: &scrap::ImageRgb, now: Instant) {
        if let Ok(g) = self.m.lock() {
            if g.display.map_or(false, |d| d != display) {
                drop(g);
                return self.on_band(display, Band::Absent, now);
            }
        }
        self.on_band(display, read_band(img), now);
    }

    /// The decoded band of one shown frame at `now`.
    pub fn on_band(&self, display: usize, band: Band, now: Instant) {
        let Ok(mut g) = self.m.lock() else {
            return;
        };
        if g.display.map_or(false, |d| d != display) {
            g.win.other_display += 1;
            return;
        }
        g.win.frames += 1;
        g.last_frame = Some(now);
        match band {
            Band::Valid(v) => {
                g.win.valid += 1;
                if let Some(pf) = g.prev_page_frame {
                    let d = v.frame.wrapping_sub(pf);
                    if d == 0 {
                        g.win.page_dup += 1;
                    } else if d > 1 {
                        g.win.page_skip += 1;
                    }
                }
                g.prev_page_frame = Some(v.frame);
                if !v.focus {
                    g.win.focus0 += 1;
                    if g.focus0_since.is_none() {
                        g.focus0_since = Some(now);
                    }
                } else {
                    g.focus0_since = None;
                }
                if v.latched {
                    g.win.latched += 1;
                    g.latched_seen = true;
                }
                g.recent.push_back((now, v.frame));
                while g.recent.front().map_or(false, |(t, _)| now.saturating_duration_since(*t) > RECENT) {
                    g.recent.pop_front();
                }
                g.last_valid = Some((now, v));
                if let Some((base, changed)) = g.watch.as_mut() {
                    match base {
                        Some(b) if *b != v.id => *changed = true,
                        Some(_) => {}
                        None => *base = Some(v.id),
                    }
                    if v.latched {
                        *changed = true;
                    }
                }
                if let Some(p) = g.pending.as_mut() {
                    p.frames += 1;
                    if p.seen.is_none() && p.mismatch.is_none() {
                        if v.id == p.id && v.armed {
                            p.seen = Some(Seen {
                                t: now,
                                frames_waited: p.frames,
                                ambiguous_before: p.ambiguous,
                                vals: v,
                            });
                        } else if v.id != p.id && Some(v.id) != p.prev {
                            p.mismatch = Some(v.id);
                        }
                    }
                }
            }
            Band::Ambiguous => {
                g.win.ambiguous += 1;
                if let Some(p) = g.pending.as_mut() {
                    p.frames += 1;
                    if p.seen.is_none() {
                        p.ambiguous += 1;
                    }
                }
            }
            Band::Absent => {
                g.win.absent += 1;
                if let Some(p) = g.pending.as_mut() {
                    p.frames += 1;
                }
            }
        }
        drop(g);
        self.cv.notify_all();
    }

    /// From `on_texture`: frames go to a GPU texture, the probe cannot read pixels.
    pub fn on_texture(&self) {
        if let Ok(mut g) = self.m.lock() {
            g.no_pixels = true;
        }
        self.cv.notify_all();
    }

    /// From `set_display` (peer info, SwitchDisplay).
    pub fn on_display(&self, x: i32, y: i32, w: i32, h: i32) {
        if w <= 0 || h <= 0 {
            return;
        }
        let r = Rect { x, y, w, h };
        if let Ok(mut g) = self.m.lock() {
            if g.rect.map_or(false, |o| o != r) {
                g.rect_changes += 1;
            }
            g.rect = Some(r);
        }
        self.cv.notify_all();
    }

    /// From `set_permission("keyboard", v)`: input revoked by the host user.
    pub fn on_keyboard(&self, allowed: bool) {
        if let Ok(mut g) = self.m.lock() {
            if !allowed {
                g.keyboard_revoked = true;
            }
        }
        self.cv.notify_all();
    }

    pub fn snap(&self, now: Instant) -> Snap {
        let g = match self.m.lock() {
            Ok(g) => g,
            Err(e) => e.into_inner(),
        };
        let mut seen = [false; 256];
        let mut distinct = 0;
        for (t, f) in g.recent.iter() {
            if now.saturating_duration_since(*t) <= RECENT && !seen[*f as usize] {
                seen[*f as usize] = true;
                distinct += 1;
            }
        }
        Snap {
            last_frame: g.last_frame,
            last_valid: g.last_valid,
            distinct_recent: distinct,
            focus0_since: g.focus0_since,
            rect: g.rect,
            rect_changes: g.rect_changes,
            keyboard_revoked: g.keyboard_revoked,
            no_pixels: g.no_pixels,
            latched_seen: g.latched_seen,
        }
    }

    fn begin_pending(&self, id: u8, prev: Option<u8>) {
        if let Ok(mut g) = self.m.lock() {
            g.pending = Some(Pending { id, prev, frames: 0, ambiguous: 0, seen: None, mismatch: None });
        }
    }

    /// (resolved, the pending state) without clearing it.
    fn pending_done(&self) -> bool {
        self.m
            .lock()
            .map(|g| g.pending.as_ref().map_or(true, |p| p.seen.is_some() || p.mismatch.is_some()))
            .unwrap_or(true)
    }

    fn take_pending(&self) -> Option<Pending> {
        self.m.lock().ok().and_then(|mut g| g.pending.take())
    }

    fn begin_watch(&self) {
        if let Ok(mut g) = self.m.lock() {
            let base = g.last_valid.map(|(_, v)| v.id);
            g.watch = Some((base, false));
        }
    }

    fn end_watch(&self) -> bool {
        self.m.lock().ok().and_then(|mut g| g.watch.take()).map_or(false, |(_, c)| c)
    }

    pub fn take_window(&self) -> Win {
        self.m.lock().map(|mut g| std::mem::take(&mut g.win)).unwrap_or_default()
    }

    /// Blocks until notified (a frame, a display/permission event) or until `until`.
    pub fn wait_until(&self, until: Instant) {
        let now = Instant::now();
        if until <= now {
            return;
        }
        if let Ok(g) = self.m.lock() {
            let _ = self.cv.wait_timeout(g, until - now);
        }
    }
}

/// Where the runner's time, input, waits, stop requests and records come from: the session in
/// view.rs, the fake hosts of the tests and of the offline self-test.
pub trait ProbeIo {
    fn now(&mut self) -> Instant;
    fn unix_ms(&mut self) -> u64;
    /// Sends ONE probe_move(x, y).
    fn send_move(&mut self, x: i32, y: i32);
    /// Waits for a probe notification or `until` (spurious returns are fine).
    fn wait(&mut self, probe: &Probe, until: Instant);
    /// Sleeps `d` on a timer only: frame arrivals and other probe notifications must NOT end it
    /// (the send-phase dither, ProbeCfg::dither_ms). Real clocks: std::thread::sleep (a
    /// high-resolution waitable timer on Windows).
    fn sleep(&mut self, probe: &Probe, d: Duration);
    fn stop_reason(&mut self) -> Option<String>;
    fn record(&mut self, v: Value);
}

fn ms_between(a: Instant, b: Instant) -> f64 {
    (b.saturating_duration_since(a).as_nanos() as f64 / 1000.0).round() / 1000.0
}

/// Nearest-rank stats (the harness recomputes them with CIs).
pub fn stats(v: &[f64]) -> Value {
    if v.is_empty() {
        return json!({"n": 0});
    }
    let mut s = v.to_vec();
    s.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let q = |p: f64| -> f64 {
        let k = ((p * s.len() as f64).ceil() as usize).clamp(1, s.len());
        s[k - 1]
    };
    let mean = s.iter().sum::<f64>() / s.len() as f64;
    let r = |x: f64| (x * 1000.0).round() / 1000.0;
    json!({"n": s.len(), "min": r(s[0]), "p50": r(q(0.5)), "p90": r(q(0.9)), "p95": r(q(0.95)), "p99": r(q(0.99)),
           "max": r(s[s.len() - 1]), "mean": r(mean)})
}

struct Run<'a> {
    p: &'a Probe,
    cfg: &'a ProbeCfg,
    t0: Instant,
    io: &'a mut dyn ProbeIo,
    rng: Rng,
    rec_i: u32,
    n_moves: u32,
    n_probe: u32,
    n_ok: u32,
    n_timeout: u32,
    n_mismatch: u32,
    n_stray: u32,
    n_null: u32,
    n_skip: u32,
    n_cancel: u32,
    consec_timeouts: u32,
    lats: Vec<f64>,
    ev2draw: Vec<f64>,
    next_win: Instant,
    win_n: u64,
    rect: Option<Rect>,
    rect_changes0: u32,
    armed: bool,
}

impl<'a> Run<'a> {
    fn ms(&self, t: Instant) -> f64 {
        ms_between(self.t0, t)
    }

    fn windows(&mut self, now: Instant) {
        while now >= self.next_win {
            self.win_n += 1;
            let w = self.p.take_window();
            let rec = json!({"k": "probe_window", "schema": SCHEMA, "win": self.win_n, "t_ms": self.ms(self.next_win),
                             "frames": w.frames, "valid": w.valid, "ambiguous": w.ambiguous, "absent": w.absent,
                             "page_dup": w.page_dup, "page_skip": w.page_skip, "focus0": w.focus0, "latched": w.latched,
                             "other_display": w.other_display});
            self.io.record(rec);
            self.next_win += Duration::from_millis(self.cfg.window_ms);
        }
    }

    /// A reason to stop for good, or None.
    fn stop_check(&mut self, now: Instant) -> Option<String> {
        if let Some(r) = self.io.stop_reason() {
            return Some(format!("stopped:{r}"));
        }
        let s = self.p.snap(now);
        if s.no_pixels {
            return Some("no_pixels".into());
        }
        if s.keyboard_revoked {
            return Some("keyboard_revoked".into());
        }
        if self.rect.is_some() && (s.rect_changes != self.rect_changes0 || s.rect != self.rect) {
            return Some("rect_changed".into());
        }
        if self.armed {
            if s.latched_seen {
                return Some("latched".into());
            }
            let lost = Duration::from_millis(self.cfg.lost_ms);
            if let Some(t) = s.focus0_since {
                if now.saturating_duration_since(t) > lost {
                    return Some("focus_lost".into());
                }
            }
            let lv = s.last_valid.map(|(t, _)| t);
            if let (Some(lv), Some(lf)) = (lv, s.last_frame) {
                if lf > lv && now.saturating_duration_since(lv) > lost {
                    return Some("band_lost".into());
                }
                if now.saturating_duration_since(lf) > Duration::from_millis(self.cfg.stall_ms) {
                    return Some("stream_stall".into());
                }
            }
        }
        None
    }

    /// Waits until `until`; Some(reason) when a stop condition fires first.
    fn sleep_until(&mut self, until: Instant) -> Option<String> {
        loop {
            let now = self.io.now();
            self.windows(now);
            if let Some(r) = self.stop_check(now) {
                return Some(r);
            }
            if now >= until {
                return None;
            }
            let slice = (now + Duration::from_millis(50)).min(until);
            self.io.wait(self.p, slice);
        }
    }

    /// Fresh (<= interlock_ms), focused, unlatched band: input may be sent.
    fn interlock(&self, s: &Snap, now: Instant) -> bool {
        match s.last_valid {
            Some((t, v)) => {
                now.saturating_duration_since(t) <= Duration::from_millis(self.cfg.interlock_ms)
                    && v.focus
                    && !v.latched
                    && !s.latched_seen
                    && (v.armed || !self.armed)
            }
            None => false,
        }
    }

    fn live(&self, s: &Snap, now: Instant) -> bool {
        self.interlock(s, now) && s.distinct_recent >= self.cfg.live_frames
    }

    fn summary(&self, reason: &str) -> Value {
        json!({"k": "probe_end", "schema": SCHEMA, "reason": reason, "n_moves": self.n_moves, "n_probe": self.n_probe,
               "n_ok": self.n_ok, "n_timeout": self.n_timeout, "n_mismatch": self.n_mismatch, "n_stray": self.n_stray,
               "n_null": self.n_null, "n_skip": self.n_skip, "n_cancel": self.n_cancel, "armed": self.armed,
               "lat_ms": stats(&self.lats), "ev2draw_ms": stats(&self.ev2draw), "layout": LAYOUT})
    }

    fn end(&mut self, reason: &str) -> Value {
        let now = self.io.now();
        // the window in progress
        self.next_win = self.next_win.min(now);
        self.windows(now);
        let v = self.summary(reason);
        self.io.record(v.clone());
        v
    }

    /// One move to zone `id` and its resolution; returns the result string.
    fn send_and_wait(&mut self, kind: &str, id: u8, prev: Option<u8>, wait_ms: u64) -> (String, Option<Seen>, Option<f64>) {
        let rect = self.rect.unwrap_or(Rect { x: 0, y: 0, w: 0, h: 0 });
        let Some((x, y)) = zone_target(rect, id) else {
            return ("no_target".into(), None, None);
        };
        self.p.begin_pending(id, prev);
        let last_frame = self.p.snap(self.io.now()).last_frame;
        let t_send = self.io.now();
        self.io.send_move(x, y);
        let t_unix = self.io.unix_ms();
        self.n_moves += 1;
        let dl = t_send + Duration::from_millis(wait_ms);
        let mut cancelled = false;
        loop {
            let now = self.io.now();
            self.windows(now);
            if self.p.pending_done() || now >= dl {
                break;
            }
            if self.io.stop_reason().is_some() {
                cancelled = true;
                break;
            }
            self.io.wait(self.p, (now + Duration::from_millis(50)).min(dl));
        }
        let pend = self.p.take_pending();
        let seen = pend.as_ref().and_then(|p| p.seen);
        let mism = pend.as_ref().and_then(|p| p.mismatch);
        let result = if seen.is_some() {
            "ok"
        } else if mism.is_some() {
            "mismatch"
        } else if cancelled {
            "cancelled"
        } else {
            "timeout"
        };
        self.rec_i += 1;
        let mut rec = json!({"k": "probe", "schema": SCHEMA, "i": self.rec_i, "kind": kind, "id": id, "x": x, "y": y,
                             "prev_id": prev, "t_send_ms": self.ms(t_send), "t_unix_ms": t_unix, "result": result,
                             "frames": pend.as_ref().map(|p| p.frames),
                             // the send's phase against the frame clock (uniform when the dither works)
                             "send_after_frame_ms": last_frame.map(|lf| ms_between(lf, t_send))});
        let lat = seen.map(|s| ms_between(t_send, s.t));
        if let (Some(s), Some(lat)) = (seen, lat) {
            rec["t_seen_ms"] = json!(self.ms(s.t));
            rec["lat_ms"] = json!(lat);
            rec["frames_waited"] = json!(s.frames_waited);
            rec["ambiguous_before"] = json!(s.ambiguous_before);
            rec["ev2draw_ms"] = json!(s.vals.ev2draw_ms());
            rec["delayed"] = json!(s.vals.delayed);
            rec["page_frame"] = json!(s.vals.frame);
        }
        if let Some(m) = mism {
            rec["got_id"] = json!(m);
        }
        self.io.record(rec);
        (result.to_owned(), seen, lat)
    }
}

/// Runs the probe (liveness gate, arming, slots) until a stop condition; writes `probe`,
/// `probe_window` and `probe_end` records through `io` and returns the `probe_end` record.
pub fn run_probe(p: &Probe, cfg: &ProbeCfg, t0: Instant, io: &mut dyn ProbeIo) -> Value {
    let start = io.now();
    let mut r = Run {
        p,
        cfg,
        t0,
        io,
        rng: Rng::new(cfg.seed),
        rec_i: 0,
        n_moves: 0,
        n_probe: 0,
        n_ok: 0,
        n_timeout: 0,
        n_mismatch: 0,
        n_stray: 0,
        n_null: 0,
        n_skip: 0,
        n_cancel: 0,
        consec_timeouts: 0,
        lats: Vec::new(),
        ev2draw: Vec::new(),
        next_win: start + Duration::from_millis(cfg.window_ms),
        win_n: 0,
        rect: None,
        rect_changes0: 0,
        armed: false,
    };
    // 1. Liveness: the probe page is what the stream shows (no input before this).
    let dl = start + Duration::from_millis(cfg.live_ms);
    loop {
        let now = r.io.now();
        r.windows(now);
        if let Some(x) = r.stop_check(now) {
            return r.end(&x);
        }
        let s = r.p.snap(now);
        if r.live(&s, now) {
            break;
        }
        if now >= dl {
            return r.end("page_absent");
        }
        r.io.wait(r.p, (now + Duration::from_millis(50)).min(dl));
    }
    // 2. The display rect the host announced.
    let s = r.p.snap(r.io.now());
    match s.rect {
        Some(rect) if rect.w > 0 && rect.h > 0 => {
            r.rect = Some(rect);
            r.rect_changes0 = s.rect_changes;
        }
        _ => return r.end("no_rect"),
    }
    // 3. Arming move: must be seen (armed=1, its id) within arm_ms; at most this one move
    // lands if it is not (a coordinate mapping error).
    let cur = s.last_valid.map(|(_, v)| v.id);
    let id = pick_id(&mut r.rng, cur);
    let (res, seen, _) = r.send_and_wait("arm", id, cur, cfg.arm_ms);
    if res != "ok" {
        return r.end(if res == "cancelled" { "stopped:arming" } else { "arm_failed" });
    }
    r.armed = true;
    let mut last = seen.map(|s| s.t).unwrap_or_else(|| r.io.now());
    // 4. Slots, each after the previous one is resolved.
    loop {
        if r.n_probe >= cfg.n {
            return r.end("n_reached");
        }
        let gap = cfg.gap_ms.0 + (cfg.gap_ms.1 - cfg.gap_ms.0) * r.rng.unit();
        let null = r.rng.unit() < cfg.null_frac;
        let dither = cfg.dither_ms * r.rng.unit();
        let at = last + Duration::from_micros((gap * 1000.0) as u64);
        if let Some(x) = r.sleep_until(at) {
            return r.end(&x);
        }
        // sleep_until returns on a frame's notify about half the time: decouple the send
        // instant from the frame clock (see ProbeCfg::dither_ms).
        r.io.sleep(r.p, Duration::from_micros((dither * 1000.0) as u64));
        let now = r.io.now();
        r.windows(now);
        if let Some(x) = r.stop_check(now) {
            return r.end(&x);
        }
        let s = r.p.snap(now);
        let cur = s.last_valid.map(|(_, v)| v.id);
        let id = pick_id(&mut r.rng, cur);
        if null {
            r.n_null += 1;
            r.p.begin_watch();
            let t_w = r.io.now();
            let stop = r.sleep_until(t_w + Duration::from_millis(cfg.null_watch_ms));
            let stray = r.p.end_watch();
            r.rec_i += 1;
            let t_unix = r.io.unix_ms();
            let rec = json!({"k": "probe", "schema": SCHEMA, "i": r.rec_i, "kind": "null", "id": cur,
                             "t_send_ms": r.ms(t_w), "t_unix_ms": t_unix,
                             "result": if stray { "stray" } else { "ok" }});
            r.io.record(rec);
            if stray {
                r.n_stray += 1;
                if r.n_stray >= cfg.max_strays {
                    return r.end("strays");
                }
            }
            if let Some(x) = stop {
                return r.end(&x);
            }
            last = r.io.now();
            continue;
        }
        if !r.interlock(&s, now) {
            // Not sent: the stop rules (band/focus lost, latch) end the run when it persists.
            r.n_skip += 1;
            last = now;
            continue;
        }
        r.n_probe += 1;
        let (res, seen, lat) = r.send_and_wait("probe", id, cur, cfg.timeout_ms);
        match res.as_str() {
            "ok" => {
                r.n_ok += 1;
                r.consec_timeouts = 0;
                if let (Some(s), Some(lat)) = (seen, lat) {
                    r.lats.push(lat);
                    r.ev2draw.push(s.vals.ev2draw_ms());
                }
            }
            "mismatch" => {
                r.n_mismatch += 1;
                r.consec_timeouts = 0;
            }
            "cancelled" => {
                r.n_cancel += 1;
            }
            _ => {
                r.n_timeout += 1;
                r.consec_timeouts += 1;
                if r.consec_timeouts >= cfg.max_timeouts {
                    return r.end("timeouts");
                }
                // Settle: a late reaction must not land in the next slot (it would read as a
                // mismatch there): wait until the band shows the id, or one more timeout.
                let dl = r.io.now() + Duration::from_millis(cfg.timeout_ms);
                loop {
                    let now = r.io.now();
                    let s = r.p.snap(now);
                    if s.last_valid.map_or(false, |(_, v)| v.id == id) || now >= dl {
                        break;
                    }
                    if let Some(x) = r.stop_check(now) {
                        return r.end(&x);
                    }
                    r.io.wait(r.p, (now + Duration::from_millis(50)).min(dl));
                }
            }
        }
        last = r.io.now();
    }
}

/// The `probe_end` record of a probe that never ran (stopped before its start).
pub fn end_unstarted(reason: &str) -> Value {
    json!({"k": "probe_end", "schema": SCHEMA, "reason": reason, "n_moves": 0, "n_probe": 0, "n_ok": 0, "n_timeout": 0,
           "n_mismatch": 0, "n_stray": 0, "n_null": 0, "n_skip": 0, "n_cancel": 0, "armed": false,
           "lat_ms": stats(&[]), "ev2draw_ms": stats(&[]), "layout": LAYOUT})
}

/// A random zone id different from `cur` (uniform over the other 127).
pub fn pick_id(rng: &mut Rng, cur: Option<u8>) -> u8 {
    match cur {
        Some(c) if (c as u32) < ZONES => {
            let k = rng.below(ZONES - 1) as u8;
            if k >= c {
                k + 1
            } else {
                k
            }
        }
        _ => rng.below(ZONES) as u8,
    }
}

// ------------------------------------------------------------------------------------------------
// Fake host (unit tests with a virtual clock, and the offline self-test in real time): a page
// that draws a move's zone at the first page tick >= send + D (K ticks later for odd ids with the
// delay arm), seen by a free-running capture every t_cap and delivered e after the capture.
// ------------------------------------------------------------------------------------------------

/// One move the fake page received.
#[derive(Clone, Debug)]
pub struct Reaction {
    pub sent: Instant,
    pub id: Option<u8>,
    pub tick: Instant,
    pub delayed: bool,
    /// When the first frame showing it was handed to the probe.
    pub first_shown: Option<Instant>,
}

#[derive(Clone, Debug)]
pub struct FakePage {
    pub origin: Instant,
    pub t_page: f64,
    pub t_cap: f64,
    pub cap_phase: f64,
    pub d: f64,
    pub e: f64,
    pub k: u8,
    pub rect: Rect,
    pub react: bool,
    /// React with another zone than the one moved to (mismatch tests).
    pub wrong: bool,
    pub reactions: Vec<Reaction>,
}

impl FakePage {
    /// Times in seconds: page period t_page, capture period t_cap (first capture at cap_phase),
    /// reaction delay d, capture-to-delivery e.
    pub fn new(origin: Instant, t_page: f64, t_cap: f64, cap_phase: f64, d: f64, e: f64, k: u8) -> Self {
        FakePage {
            origin,
            t_page,
            t_cap,
            cap_phase,
            d,
            e,
            k,
            rect: Rect { x: 0, y: 0, w: 1920, h: 1080 },
            react: true,
            wrong: false,
            reactions: Vec::new(),
        }
    }

    fn off(&self, t: Instant) -> f64 {
        t.saturating_duration_since(self.origin).as_secs_f64()
    }

    fn at(&self, s: f64) -> Instant {
        self.origin + Duration::from_secs_f64(s.max(0.0))
    }

    pub fn on_move(&mut self, sent: Instant, x: i32, y: i32) {
        if !self.react {
            return;
        }
        let mut id = zone_at(self.rect, x, y);
        if self.wrong {
            id = id.map(|i| (i + 1) % ZONES as u8);
        }
        let delayed = self.k > 0 && id.map_or(false, |i| i % 2 == 1);
        let n = ((self.off(sent) + self.d) / self.t_page - 1e-9).ceil() + if delayed { self.k as f64 } else { 0.0 };
        let tick = self.at(n * self.t_page);
        self.reactions.push(Reaction { sent, id, tick, delayed, first_shown: None });
    }

    /// The band at time `t` (and the index of the reaction it shows).
    pub fn state_at(&self, t: Instant) -> (BandVals, Option<usize>) {
        let shown = self.reactions.iter().rposition(|r| r.tick <= t && r.id.is_some());
        let frame = ((self.off(t) / self.t_page).floor() as u64 % 256) as u8;
        let mut v = BandVals { id: 0, armed: false, focus: true, latched: false, delayed: false, frame, ev2draw_q: 12 };
        if let Some(i) = shown {
            let r = &self.reactions[i];
            v.id = r.id.unwrap_or(0);
            v.armed = true;
            v.delayed = r.delayed;
            let ev = 3.0 + if r.delayed { self.k as f64 * self.t_page * 1000.0 } else { 0.0 };
            v.ev2draw_q = (ev / EV2DRAW_UNIT_MS).round().min(255.0) as u8;
        }
        (v, shown)
    }

    pub fn capture(&self, n: u64) -> Instant {
        self.at(self.cap_phase + n as f64 * self.t_cap)
    }

    pub fn delivery(&self, n: u64) -> Instant {
        self.at(self.cap_phase + n as f64 * self.t_cap + self.e)
    }

    /// Marks reaction `i` as shown at `t` (first time only).
    pub fn mark_shown(&mut self, i: Option<usize>, t: Instant) {
        if let Some(r) = i.and_then(|i| self.reactions.get_mut(i)) {
            if r.first_shown.is_none() {
                r.first_shown = Some(t);
            }
        }
    }
}

fn sleep_precise(until: Instant) {
    loop {
        let now = Instant::now();
        if now >= until {
            return;
        }
        let left = until - now;
        if left > Duration::from_millis(3) {
            std::thread::sleep(left - Duration::from_millis(2));
        } else {
            std::thread::yield_now();
        }
    }
}

struct SelftestIo {
    page: Arc<Mutex<FakePage>>,
    records: Vec<Value>,
}

impl ProbeIo for SelftestIo {
    fn now(&mut self) -> Instant {
        Instant::now()
    }
    fn unix_ms(&mut self) -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)
    }
    fn send_move(&mut self, x: i32, y: i32) {
        let now = Instant::now();
        if let Ok(mut p) = self.page.lock() {
            p.on_move(now, x, y);
        }
    }
    fn wait(&mut self, probe: &Probe, until: Instant) {
        probe.wait_until(until);
    }
    fn sleep(&mut self, _probe: &Probe, d: Duration) {
        std::thread::sleep(d);
    }
    fn stop_reason(&mut self) -> Option<String> {
        None
    }
    fn record(&mut self, v: Value) {
        self.records.push(v);
    }
}

/// Late video frames (ms) above which a self-test attempt says nothing about the probe: the
/// machine stalled the fake host's video thread. Such an attempt is repeated (at most
/// SELFTEST_ATTEMPTS in all); its records are dropped.
pub const SELFTEST_LATE_MS: f64 = 20.0;
pub const SELFTEST_ATTEMPTS: usize = 3;
/// The self-test's fake host: page and capture share one 60 Hz clock (like the IDD's vsync and
/// the DDA capture tick on the real host), the capture 4.7 ms after each page tick, delivery
/// 8 ms after the capture.
pub const SELFTEST_T_MS: f64 = 1000.0 / 60.0;
pub const SELFTEST_CAP_PHASE_MS: f64 = 4.7;
pub const SELFTEST_DELIVERY_MS: f64 = 8.0;
/// Sends within this long after a frame arrival count as frame-locked; with a uniform send phase
/// about 0.5 / 16.7 = 3 % do. The self-test fails above max(4, 12 %).
pub const SEND_LOCK_MS: f64 = 0.5;

/// The offline self-test (`view --probe-selftest <D ms>`): the real runner, threads, Condvar and
/// band reader against a fake host in real time (no network, no peer, no input anywhere): page
/// reaction delay D, page and capture on one common 60 Hz clock (capture 4.7 ms after the page
/// tick), delivery 8 ms after the capture, frames painted into a 1920x1080 ABGR buffer with
/// 64-byte rows. What it validates: band decoding of painted frames, that the runner credits
/// the first delivered frame showing the zone (no off-by-one frame), the bookkeeping, that the
/// send instant is not locked to frame arrivals (send phase), and the absolute mean against the
/// model D + T/2 + 4.7 + 8 (+ K T for delayed ids), computed from the fake host's parameters,
/// not from its timestamps. With one common clock a send phase locked to the frame clock does
/// not average out (it would with a drifting capture clock). What it cannot validate: the input
/// path (Interface::send, io_loop, uplink), coordinate mapping, real decoder output, coalescing
/// or the host's clock domain. Note that the per-probe "truth" (first_shown) is taken with the
/// same Instant as the measurement's t_seen, so `max_abs_err_ms` shows frame matching only.
/// Returns the verdict JSON; `sink` gets the records of the attempt the verdict describes
/// (attempts stalled by the machine are repeated).
pub fn selftest(cfg: &ProbeCfg, d_ms: f64, mut sink: Box<dyn FnMut(&Value) + Send>) -> Value {
    let mut attempt = 0;
    loop {
        attempt += 1;
        let (mut v, records) = selftest_once(cfg, d_ms);
        let late = v["video_late_max_ms"].as_f64().unwrap_or(f64::INFINITY);
        if v["ok"] != json!(true) && late > SELFTEST_LATE_MS && attempt < SELFTEST_ATTEMPTS {
            continue;
        }
        for r in &records {
            sink(r);
        }
        v["attempts"] = json!(attempt);
        return v;
    }
}

fn selftest_once(cfg: &ProbeCfg, d_ms: f64) -> (Value, Vec<Value>) {
    const W: usize = 1920;
    const H: usize = 1080;
    let (t_page, t_cap, e) = (SELFTEST_T_MS / 1000.0, SELFTEST_T_MS / 1000.0, SELFTEST_DELIVERY_MS / 1000.0);
    let cap_phase = SELFTEST_CAP_PHASE_MS / 1000.0;
    let k = cfg.delay_arm.unwrap_or(0);
    let t0 = Instant::now();
    let origin = t0 + Duration::from_millis(20);
    let page = Arc::new(Mutex::new(FakePage::new(origin, t_page, t_cap, cap_phase, d_ms / 1000.0, e, k)));
    let probe = Arc::new(Probe::new());
    probe.set_display(Some(0));
    probe.on_display(0, 0, W as i32, H as i32);
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let video = {
        let (page, probe, stop) = (page.clone(), probe.clone(), stop.clone());
        std::thread::Builder::new().name("probe-selftest-video".into()).spawn(move || {
            let stride = (W * 4 + 63) / 64 * 64;
            let mut img = scrap::ImageRgb::new(scrap::ImageFormat::ABGR, 64);
            img.w = W;
            img.h = H;
            img.raw = vec![128u8; stride * H];
            let mut n = 0u64;
            let mut late_max = 0.0f64;
            let mut painted: Option<BandVals> = None;
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                let (cap, due) = match page.lock() {
                    Ok(p) => (p.capture(n), p.delivery(n)),
                    Err(_) => break,
                };
                sleep_precise(cap);
                let (vals, shown) = match page.lock() {
                    Ok(p) => p.state_at(cap),
                    Err(_) => break,
                };
                match &painted {
                    None => paint_band(&mut img.raw, W, H, stride, &vals),
                    Some(p) => paint_cells(&mut img.raw, W, H, stride, &vals, Some(p)),
                }
                painted = Some(vals);
                sleep_precise(due);
                let now = Instant::now();
                late_max = late_max.max(now.saturating_duration_since(due).as_secs_f64() * 1000.0);
                if let Ok(mut p) = page.lock() {
                    p.mark_shown(shown, now);
                }
                probe.on_frame(0, &img, now);
                n += 1;
            }
            (n, late_max)
        })
    };
    let mut io = SelftestIo { page: page.clone(), records: Vec::new() };
    let end = run_probe(&probe, cfg, t0, &mut io);
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    let (frames, late_max_ms) = match video {
        Ok(h) => h.join().unwrap_or((0, f64::NAN)),
        Err(_) => (0, f64::NAN),
    };
    let reactions = page.lock().map(|p| p.reactions.clone()).unwrap_or_default();
    let moves: Vec<&Value> = io.records.iter().filter(|r| r["k"] == "probe" && r["kind"] != "null").collect();
    let mut errs = Vec::new();
    let mut lats = Vec::new();
    let mut models = Vec::new();
    let mut unmatched = 0usize;
    // per probe: D + T/2 + capture phase + delivery (+ K T for a delayed id)
    let base = d_ms + SELFTEST_T_MS / 2.0 + SELFTEST_CAP_PHASE_MS + SELFTEST_DELIVERY_MS;
    for (rec, re) in moves.iter().zip(reactions.iter()) {
        match (rec["lat_ms"].as_f64(), re.first_shown) {
            (Some(lat), Some(fs)) => {
                let truth = fs.saturating_duration_since(re.sent).as_secs_f64() * 1000.0;
                errs.push((lat - truth).abs());
                if rec["kind"] == "probe" {
                    lats.push(lat);
                    models.push(base + if re.delayed { k as f64 * SELFTEST_T_MS } else { 0.0 });
                }
            }
            _ => unmatched += 1,
        }
    }
    let max_err = errs.iter().cloned().fold(0.0f64, f64::max);
    let lo = d_ms + SELFTEST_CAP_PHASE_MS + SELFTEST_DELIVERY_MS - 0.5;
    let hi = d_ms + SELFTEST_CAP_PHASE_MS + SELFTEST_DELIVERY_MS + (1.0 + k as f64) * SELFTEST_T_MS + 3.0;
    let n_l = lats.len().max(1) as f64;
    let mean = lats.iter().sum::<f64>() / n_l;
    let model_mean = models.iter().sum::<f64>() / n_l;
    // the reaction wait is uniform on [0, T): sd T / sqrt(12); 3 SE plus 0.5 ms for the threads
    let mean_tol = 3.0 * SELFTEST_T_MS / 12f64.sqrt() / n_l.sqrt() + 0.5;
    let phases: Vec<f64> = moves
        .iter()
        .filter(|r| r["kind"] == "probe")
        .filter_map(|r| r["send_after_frame_ms"].as_f64())
        .collect();
    let locked = phases.iter().filter(|p| **p < SEND_LOCK_MS).count();
    let lock_max = 4usize.max((0.12 * phases.len() as f64).ceil() as usize);
    let min_lat = lats.iter().cloned().fold(f64::INFINITY, f64::min);
    let max_lat = lats.iter().cloned().fold(0.0f64, f64::max);
    let n_probe = end["n_probe"].as_u64().unwrap_or(0);
    let checks = json!({
        "ended_n_reached": end["reason"] == "n_reached",
        "all_probes_ok": n_probe == cfg.n as u64 && end["n_ok"].as_u64() == Some(n_probe),
        "no_timeout_mismatch_stray": end["n_timeout"] == 0 && end["n_mismatch"] == 0 && end["n_stray"] == 0,
        "moves_match_reactions": moves.len() == reactions.len() && unmatched == 0,
        // t_seen and the fake's first_shown are the same Instant: this shows frame matching only
        "first_showing_frame_credited": !errs.is_empty() && max_err <= 1.0,
        "lat_within_model_bounds": !lats.is_empty() && min_lat >= lo && max_lat <= hi,
        "mean_matches_model": !lats.is_empty() && (mean - model_mean).abs() <= mean_tol,
        "send_phase_not_frame_locked": !phases.is_empty() && locked <= lock_max,
        "video_on_time": late_max_ms <= SELFTEST_LATE_MS,
    });
    let ok = checks.as_object().map_or(false, |m| m.values().all(|v| v == &json!(true)));
    let v = json!({"probe_selftest": true, "ok": ok, "checks": checks, "delay_ms": d_ms, "delivery_ms": e * 1000.0,
           "t_page_ms": t_page * 1000.0, "t_cap_ms": t_cap * 1000.0, "cap_phase_ms": SELFTEST_CAP_PHASE_MS,
           "common_clock": true, "delay_arm": cfg.delay_arm,
           "bounds_ms": [lo, hi], "max_abs_err_ms": max_err, "mean_ms": mean, "model_mean_ms": model_mean,
           "mean_tol_ms": mean_tol, "send_locked": locked, "send_locked_max": lock_max, "send_phases": phases.len(), "lat_ms": stats(&lats), "frames": frames,
           "video_late_max_ms": late_max_ms, "moves": moves.len(), "reactions": reactions.len(), "end": end});
    (v, io.records)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A row as text, W = white, B = black (reference vectors shared with the Python reader;
    /// test-only, so it lives here: the release build had it as dead code).
    fn cells_string(row: &[bool]) -> String {
        row.iter().map(|w| if *w { 'W' } else { 'B' }).collect()
    }

    /// Reference vectors (id, armed, focus, latched, delayed, frame, ev2draw_q, row A, row B),
    /// computed independently by tests_py/test_inputlag.py's encoder, which reads this table.
    pub const VECTORS: [(u8, bool, bool, bool, bool, u8, u8, &str, &str); 4] = [
        (42, true, true, false, false, 165, 37, "WBBWWBBWWBBWWBBWWBWBBWBWWBBWWBBW", "BWBWWBBWWBWBBWWBBWBWWBBWBWBWBWWB"),
        (0, false, true, false, false, 0, 0, "WBBWBWBWBWBWBWBWBWWBBWBWBWBWBWBW", "BWBWBWBWBWBWBWBWBWBWBWBWBWWBBWBW"),
        (127, true, false, true, true, 255, 255, "WBWBWBWBWBWBWBWBWBBWWBWBWBWBWBWB", "BWWBWBWBWBWBWBWBWBWBWBWBWBBWWBBW"),
        (85, true, true, false, true, 3, 200, "WBWBBWWBBWWBBWWBWBWBBWWBWBWBBWBW", "BWBWBWBWBWBWBWBWWBBWBWWBWBBWBWWB"),
    ];

    fn vals(t: &(u8, bool, bool, bool, bool, u8, u8, &str, &str)) -> BandVals {
        BandVals { id: t.0, armed: t.1, focus: t.2, latched: t.3, delayed: t.4, frame: t.5, ev2draw_q: t.6 }
    }

    fn stride_for(w: usize, align: usize) -> usize {
        (w * 4 + align - 1) / align * align
    }

    /// A frame with a coloured gradient background (R != B, so ABGR vs ARGB differ) and the band.
    fn frame(w: usize, h: usize, align: usize, argb: bool, v: &BandVals) -> (Vec<u8>, usize) {
        let stride = stride_for(w, align);
        let mut raw = vec![0u8; stride * h];
        for y in 0..h {
            for x in 0..w {
                let (r, g, b) = ((x * 255 / w) as u8, ((x + y) * 97 % 256) as u8, (y * 255 / h) as u8);
                let p = y * stride + x * 4;
                let (c0, c2) = if argb { (b, r) } else { (r, b) };
                raw[p] = c0;
                raw[p + 1] = g;
                raw[p + 2] = c2;
                raw[p + 3] = 255;
            }
        }
        paint_band(&mut raw, w, h, stride, v);
        (raw, stride)
    }

    fn band_rows(h: usize) -> std::ops::Range<usize> {
        (h as f64 * 0.77) as usize..((h as f64 * 0.93) as usize).min(h)
    }

    /// Deterministic noise of standard deviation `sigma` (sum of 4 uniforms) on the band rows.
    fn add_noise(raw: &mut [u8], w: usize, h: usize, stride: usize, sigma: f64) {
        let mut s = 0x1234_5678u64;
        let mut u = || {
            s = s.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (s >> 11) as f64 / (1u64 << 53) as f64 - 0.5
        };
        for y in band_rows(h) {
            for x in 0..w {
                for c in 0..3 {
                    let n = (u() + u() + u() + u()) * 3f64.sqrt() * sigma;
                    let p = y * stride + x * 4 + c;
                    raw[p] = (raw[p] as f64 + n).round().clamp(0.0, 255.0) as u8;
                }
            }
        }
    }

    /// 3 px box blur (horizontal then vertical) on the band rows.
    fn blur3(raw: &mut [u8], w: usize, h: usize, stride: usize) {
        let src = raw.to_vec();
        let rows = band_rows(h);
        let mut tmp = src.clone();
        for y in rows.clone() {
            for x in 1..w - 1 {
                for c in 0..3 {
                    let p = |xx: usize| src[y * stride + xx * 4 + c] as u32;
                    tmp[y * stride + x * 4 + c] = ((p(x - 1) + p(x) + p(x + 1)) / 3) as u8;
                }
            }
        }
        for y in rows.start + 1..rows.end - 1 {
            for x in 0..w {
                for c in 0..3 {
                    let p = |yy: usize| tmp[yy * stride + x * 4 + c] as u32;
                    raw[y * stride + x * 4 + c] = ((p(y - 1) + p(y) + p(y + 1)) / 3) as u8;
                }
            }
        }
    }

    /// 4:2:0-style chroma smear: U and V averaged over 2x2 blocks (BT.601), luma kept.
    fn chroma_smear(raw: &mut [u8], w: usize, h: usize, stride: usize) {
        let rows = band_rows(h);
        let blk = [(0usize, 0usize), (1, 0), (0, 1), (1, 1)];
        let mut y = rows.start & !1;
        while y + 1 < rows.end {
            let mut x = 0;
            while x + 1 < w {
                let mut lum = [0.0f64; 4];
                let (mut us, mut vs) = (0.0, 0.0);
                for (i, (dx, dy)) in blk.iter().enumerate() {
                    let p = (y + dy) * stride + (x + dx) * 4;
                    let (r, g, b) = (raw[p] as f64, raw[p + 1] as f64, raw[p + 2] as f64);
                    lum[i] = 0.299 * r + 0.587 * g + 0.114 * b;
                    us += -0.169 * r - 0.331 * g + 0.5 * b;
                    vs += 0.5 * r - 0.419 * g - 0.081 * b;
                }
                let (u, v) = (us / 4.0, vs / 4.0);
                let cl = |x: f64| x.round().clamp(0.0, 255.0) as u8;
                for (i, (dx, dy)) in blk.iter().enumerate() {
                    let p = (y + dy) * stride + (x + dx) * 4;
                    raw[p] = cl(lum[i] + 1.402 * v);
                    raw[p + 1] = cl(lum[i] - 0.344 * u - 0.714 * v);
                    raw[p + 2] = cl(lum[i] + 1.772 * u);
                }
                x += 2;
            }
            y += 2;
        }
    }

    /// Area-average downscale to (dw, dh), band rows only (the rest stays grey).
    fn downscale(raw: &[u8], w: usize, h: usize, stride: usize, dw: usize, dh: usize) -> Vec<u8> {
        let ds = stride_for(dw, 1);
        let mut out = vec![128u8; ds * dh];
        let (sx, sy) = (w as f64 / dw as f64, h as f64 / dh as f64);
        for y in band_rows(dh) {
            let y0 = (y as f64 * sy) as usize;
            let y1 = (((y + 1) as f64 * sy) as usize).min(h).max(y0 + 1);
            for x in 0..dw {
                let x0 = (x as f64 * sx) as usize;
                let x1 = (((x + 1) as f64 * sx) as usize).min(w).max(x0 + 1);
                for c in 0..3 {
                    let mut sum = 0u32;
                    for yy in y0..y1 {
                        for xx in x0..x1 {
                            sum += raw[yy * stride + xx * 4 + c] as u32;
                        }
                    }
                    out[y * ds + x * 4 + c] = (sum / ((y1 - y0) * (x1 - x0)) as u32) as u8;
                }
                out[y * ds + x * 4 + 3] = 255;
            }
        }
        out
    }

    /// Sets every channel of a band cell (row y0, cell i) to f(old).
    fn paint_cell(raw: &mut [u8], w: usize, h: usize, stride: usize, y0: f64, i: usize, f: &dyn Fn(u8) -> u8) {
        let x0 = ((BAND_X0 + i as f64 * CELL_W) * w as f64).round() as usize;
        let x1 = ((BAND_X0 + (i + 1) as f64 * CELL_W) * w as f64).round() as usize;
        for y in (y0 * h as f64).round() as usize..((y0 + ROW_H) * h as f64).round() as usize {
            for x in x0..x1 {
                for c in 0..3 {
                    raw[y * stride + x * 4 + c] = f(raw[y * stride + x * 4 + c]);
                }
            }
        }
    }

    #[test]
    fn ilag_band_vectors() {
        for t in VECTORS.iter() {
            let (a, b) = encode_cells(&vals(t));
            assert_eq!(cells_string(&a), t.7, "{t:?}");
            assert_eq!(cells_string(&b), t.8, "{t:?}");
        }
        // bit round trip for every id and a spread of the other fields
        let mut rng = Rng::new(7);
        for id in 0..128u8 {
            let v = BandVals {
                id,
                armed: rng.unit() < 0.5,
                focus: rng.unit() < 0.5,
                latched: rng.unit() < 0.5,
                delayed: rng.unit() < 0.5,
                frame: rng.below(256) as u8,
                ev2draw_q: rng.below(256) as u8,
            };
            assert_eq!(BandVals::from_bits(&v.data_bits()), v);
        }
    }

    /// The self-test's incremental repaint (changed cells only) equals a full repaint.
    #[test]
    fn ilag_paint_cells_incremental() {
        let (w, h) = (640usize, 360usize);
        let stride = (w * 4 + 63) / 64 * 64;
        let mut inc = vec![128u8; stride * h];
        let v1 = BandVals { id: 42, armed: true, focus: true, latched: false, delayed: false, frame: 165, ev2draw_q: 37 };
        paint_band(&mut inc, w, h, stride, &v1);
        let mut prev = v1;
        for (i, id) in [7u8, 7, 127, 0, 85].into_iter().enumerate() {
            let v = BandVals { id, frame: prev.frame.wrapping_add(1 + i as u8), delayed: id % 2 == 1, ..prev };
            paint_cells(&mut inc, w, h, stride, &v, Some(&prev));
            let mut full = vec![128u8; stride * h];
            paint_band(&mut full, w, h, stride, &v);
            assert!(inc == full, "step {i}");
            assert_eq!(read_band_raw(&inc, w, h), Band::Valid(v));
            prev = v;
        }
    }

    #[test]
    fn ilag_read_band_formats() {
        for (w, h) in [(1920, 1080), (2560, 1440), (1280, 720)] {
            for align in [1, 64] {
                for argb in [false, true] {
                    for t in VECTORS.iter() {
                        let v = vals(t);
                        let (raw, stride) = frame(w, h, align, argb, &v);
                        assert_eq!(raw.len() / h, stride);
                        assert_eq!(read_band_raw(&raw, w, h), Band::Valid(v), "{w}x{h} align {align} argb {argb}");
                    }
                }
            }
        }
        // every id at 1920x1080 through an ImageRgb (the on_rgba type)
        for id in 0..128u8 {
            let v = BandVals { id, armed: true, focus: true, frame: id.wrapping_mul(3), ev2draw_q: 255 - id, ..Default::default() };
            let (raw, _) = frame(1920, 1080, 64, false, &v);
            let mut img = scrap::ImageRgb::new(scrap::ImageFormat::ABGR, 64);
            img.w = 1920;
            img.h = 1080;
            img.raw = raw;
            assert_eq!(read_band(&img), Band::Valid(v));
        }
    }

    #[test]
    fn ilag_read_band_degraded() {
        let v = vals(&VECTORS[0]);
        for (w, h) in [(1920, 1080), (1280, 720)] {
            let (mut raw, stride) = frame(w, h, 64, false, &v);
            add_noise(&mut raw, w, h, stride, 20.0);
            assert_eq!(read_band_raw(&raw, w, h), Band::Valid(v), "noise {w}x{h}");
            blur3(&mut raw, w, h, stride);
            assert_eq!(read_band_raw(&raw, w, h), Band::Valid(v), "noise+blur {w}x{h}");
            chroma_smear(&mut raw, w, h, stride);
            assert_eq!(read_band_raw(&raw, w, h), Band::Valid(v), "noise+blur+chroma {w}x{h}");
        }
        let (raw, stride) = frame(1920, 1080, 1, false, &v);
        for (dw, dh) in [(960, 540), (1286, 723)] {
            let d = downscale(&raw, 1920, 1080, stride, dw, dh);
            assert_eq!(read_band_raw(&d, dw, dh), Band::Valid(v), "downscale {dw}x{dh}");
        }
    }

    /// A blend of two band states (a transition frame) reads as one of them or Ambiguous, never
    /// as anything else.
    #[test]
    fn ilag_read_band_transition_never_wrong() {
        let a = vals(&VECTORS[0]);
        let b = BandVals { id: 43, frame: 166, ev2draw_q: 12, ..a };
        let (ra, stride) = frame(1920, 1080, 64, false, &a);
        let (rb, _) = frame(1920, 1080, 64, false, &b);
        let mut amb = 0;
        for i in 0..=40 {
            let al = i as f64 / 40.0;
            let mix: Vec<u8> = ra.iter().zip(rb.iter()).map(|(x, y)| ((1.0 - al) * *x as f64 + al * *y as f64).round() as u8).collect();
            let mut noisy = mix.clone();
            add_noise(&mut noisy, 1920, 1080, stride, 12.0);
            for img in [&mix, &noisy] {
                match read_band_raw(img, 1920, 1080) {
                    Band::Valid(x) => assert!(x == a || x == b, "alpha {al}: {x:?}"),
                    Band::Ambiguous => amb += 1,
                    Band::Absent => panic!("alpha {al}: absent"),
                }
            }
        }
        assert!(amb >= 10, "mid blends must be ambiguous ({amb})");
    }

    #[test]
    fn ilag_read_band_rejects() {
        let v = vals(&VECTORS[0]);
        let (w, h) = (1920usize, 1080usize);
        let (raw, stride) = frame(w, h, 64, false, &v);
        // a missing fiducial: row A cell 0 painted black
        let mut bad = raw.clone();
        paint_cell(&mut bad, w, h, stride, ROW_A_Y0, 0, &|_| 0);
        assert_eq!(read_band_raw(&bad, w, h), Band::Absent);
        // a flipped data pair (both cells): the check catches it
        let mut bad = raw.clone();
        paint_cell(&mut bad, w, h, stride, ROW_A_Y0, 2, &|x| 255 - x);
        paint_cell(&mut bad, w, h, stride, ROW_A_Y0, 3, &|x| 255 - x);
        assert_eq!(read_band_raw(&bad, w, h), Band::Ambiguous);
        // a pair that is not complementary (both white)
        let mut bad = raw.clone();
        paint_cell(&mut bad, w, h, stride, ROW_B_Y0, 4, &|_| 255);
        paint_cell(&mut bad, w, h, stride, ROW_B_Y0, 5, &|_| 255);
        assert_eq!(read_band_raw(&bad, w, h), Band::Ambiguous);
        // a grey cell
        let mut bad = raw.clone();
        paint_cell(&mut bad, w, h, stride, ROW_A_Y0, 9, &|_| 128);
        assert_eq!(read_band_raw(&bad, w, h), Band::Ambiguous);
        // no band at all, short buffers, a tiny frame
        let plain = vec![90u8; stride_for(w, 64) * h];
        assert_eq!(read_band_raw(&plain, w, h), Band::Absent);
        assert_eq!(read_band_raw(&raw[..raw.len() / 2], w, h), Band::Absent);
        assert_eq!(read_band_raw(&raw[..w * 4 * h - 4], w, h), Band::Absent);
        assert_eq!(read_band_raw(&[255u8; 32 * 32 * 4], 32, 32), Band::Absent);
        assert_eq!(read_band_raw(&[], w, h), Band::Absent);
    }

    #[test]
    fn ilag_probe_move_and_zones() {
        let m = probe_move(1234, -56);
        let me = m.mouse_event();
        assert_eq!(me.mask, 0);
        assert_eq!(me.mask, crate::input::MOUSE_TYPE_MOVE);
        assert!(me.modifiers.is_empty());
        assert_eq!((me.x, me.y), (1234, -56));
        for r in [
            Rect { x: 0, y: 0, w: 1920, h: 1080 },
            Rect { x: 1920, y: 0, w: 2560, h: 1440 },
            Rect { x: -1280, y: -720, w: 1280, h: 720 },
            Rect { x: 0, y: 0, w: 1366, h: 768 },
        ] {
            for id in 0..ZONES as u8 {
                let (x, y) = zone_target(r, id).unwrap();
                assert!(x as f64 >= r.x as f64 + PAD_X0 * r.w as f64 && (x as f64) < r.x as f64 + (PAD_X0 + PAD_W) * r.w as f64);
                assert!(y as f64 >= r.y as f64 + PAD_Y0 * r.h as f64 && (y as f64) < r.y as f64 + (PAD_Y0 + PAD_H) * r.h as f64);
                assert_eq!(zone_at(r, x, y), Some(id), "{r:?} {id}");
            }
            assert_eq!(zone_target(r, ZONES as u8), None);
            // outside the pad, and on a zone edge: ignored
            assert_eq!(zone_at(r, r.x + 2, r.y + 2), None);
            assert_eq!(zone_at(r, r.x + r.w / 2, r.y + (r.h as f64 * 0.95) as i32), None);
            let edge_x = r.x + (r.w as f64 * (PAD_X0 + PAD_W / PAD_COLS as f64)).round() as i32;
            let (_, cy) = zone_target(r, 0).unwrap();
            assert_eq!(zone_at(r, edge_x, cy), None);
        }
        assert_eq!(zone_target(Rect { x: 0, y: 0, w: 0, h: 1080 }, 3), None);
        assert_eq!(zone_at(Rect { x: 0, y: 0, w: 0, h: 0 }, 1, 1), None);
        let mut rng = Rng::new(3);
        for _ in 0..2000 {
            let c = rng.below(128) as u8;
            let id = pick_id(&mut rng, Some(c));
            assert!(id != c && (id as u32) < ZONES);
        }
    }

    // ---- the runner against a fake host on a virtual clock ----

    type Hook = Box<dyn FnMut(f64, BandVals) -> Option<Band>>;

    struct FakeIo {
        now: Instant,
        start: Instant,
        page: FakePage,
        n: u64,
        hook: Hook,
        records: Vec<Value>,
        sent: Vec<(Instant, i32, i32)>,
        stop_at: Option<f64>,
        react_moves: Option<usize>,
        wrong_after: Option<usize>,
        rect_at: Option<f64>,
        kb_at: Option<f64>,
        tex_at: Option<f64>,
        /// Model of a coarse OS timer (Windows' default 15.625 ms tick): a `wait` that is not
        /// ended by a frame ends at the first tick >= until, not at until. `sleep` stays exact
        /// (std::thread::sleep uses a high-resolution waitable timer).
        timer_res: Option<f64>,
    }

    impl FakeIo {
        fn new(start: Instant, d_ms: f64, k: u8, t_cap: f64) -> Self {
            FakeIo {
                now: start,
                start,
                page: FakePage::new(start, 1.0 / 60.0, t_cap, 0.0031, d_ms / 1000.0, 0.008, k),
                n: 0,
                hook: Box::new(|_, v| Some(Band::Valid(v))),
                records: Vec::new(),
                sent: Vec::new(),
                stop_at: None,
                react_moves: None,
                wrong_after: None,
                rect_at: None,
                kb_at: None,
                tex_at: None,
                timer_res: None,
            }
        }
        fn off(&self) -> f64 {
            (self.now - self.start).as_secs_f64()
        }
        fn recs(&self, k: &str) -> Vec<&Value> {
            self.records.iter().filter(|r| r["k"] == k).collect()
        }
    }

    impl ProbeIo for FakeIo {
        fn now(&mut self) -> Instant {
            self.now
        }
        fn unix_ms(&mut self) -> u64 {
            1_764_800_000_000 + (self.now - self.start).as_millis() as u64
        }
        fn send_move(&mut self, x: i32, y: i32) {
            self.sent.push((self.now, x, y));
            if self.react_moves.map_or(false, |k| self.sent.len() > k) {
                self.page.react = false;
            }
            if self.wrong_after.map_or(false, |k| self.sent.len() > k) {
                self.page.wrong = true;
            }
            self.page.on_move(self.now, x, y);
        }
        fn wait(&mut self, probe: &Probe, until: Instant) {
            let due = self.page.delivery(self.n);
            let until = match self.timer_res {
                Some(res) => {
                    let off = (until - self.start).as_secs_f64();
                    self.start + Duration::from_secs_f64(((off / res) - 1e-12).ceil() * res)
                }
                None => until,
            };
            let t = due.min(until).max(self.now);
            self.now = t;
            let off = self.off();
            if self.rect_at.map_or(false, |a| off >= a) {
                self.rect_at = None;
                probe.on_display(0, 0, 1280, 720);
            }
            if self.kb_at.map_or(false, |a| off >= a) {
                self.kb_at = None;
                probe.on_keyboard(false);
            }
            if self.tex_at.map_or(false, |a| off >= a) {
                self.tex_at = None;
                probe.on_texture();
            }
            if due <= until {
                let cap = self.page.capture(self.n);
                self.n += 1;
                let (v, shown) = self.page.state_at(cap);
                if let Some(b) = (self.hook)(off, v) {
                    if b == Band::Valid(v) {
                        self.page.mark_shown(shown, self.now);
                    }
                    probe.on_band(0, b, self.now);
                }
            }
        }
        fn sleep(&mut self, probe: &Probe, d: Duration) {
            // exact: frames due meanwhile are delivered, but none of them ends the sleep
            let end = self.now + d;
            let res = self.timer_res.take();
            while self.now < end {
                self.wait(probe, end);
            }
            self.timer_res = res;
        }
        fn stop_reason(&mut self) -> Option<String> {
            let off = self.off();
            self.stop_at.filter(|s| off >= *s).map(|_| "dur".to_owned())
        }
        fn record(&mut self, v: Value) {
            self.records.push(v);
        }
    }

    fn run_fake(cfg: &ProbeCfg, io: &mut FakeIo) -> Value {
        let p = Probe::new();
        p.set_display(Some(0));
        p.on_display(0, 0, 1920, 1080);
        let t0 = io.start;
        run_probe(&p, cfg, t0, io)
    }

    /// Every ok probe's latency equals the fake's ground truth; returns (id, latency) of the
    /// ok probes (not the arming move).
    fn check_truth(io: &FakeIo) -> Vec<(u8, f64)> {
        let moves: Vec<&Value> = io.records.iter().filter(|r| r["k"] == "probe" && r["kind"] != "null").collect();
        assert_eq!(moves.len(), io.page.reactions.len());
        assert_eq!(moves.len(), io.sent.len());
        let mut out = Vec::new();
        for (rec, re) in moves.iter().zip(io.page.reactions.iter()) {
            if rec["result"] == "ok" {
                let truth = (re.first_shown.unwrap() - re.sent).as_secs_f64() * 1000.0;
                let lat = rec["lat_ms"].as_f64().unwrap();
                assert!((lat - truth).abs() < 0.002, "{lat} vs {truth}");
                assert_eq!(rec["id"].as_u64().map(|x| x as u8), re.id);
                if rec["kind"] == "probe" {
                    out.push((re.id.unwrap(), lat));
                }
            }
        }
        out
    }

    #[test]
    fn ilag_runner_happy_path() {
        let start = Instant::now();
        let mut io = FakeIo::new(start, 20.0, 0, 1.0 / 60.0);
        let cfg = ProbeCfg::new(60, 11, None);
        let end = run_fake(&cfg, &mut io);
        assert_eq!(end["reason"], "n_reached", "{end}");
        assert_eq!(end["n_probe"], 60);
        assert_eq!(end["n_ok"], 60);
        assert_eq!(end["n_moves"], 61); // + the arming move
        assert_eq!((end["n_timeout"].as_u64(), end["n_mismatch"].as_u64(), end["n_stray"].as_u64()), (Some(0), Some(0), Some(0)));
        let lats = check_truth(&io);
        assert_eq!(lats.len(), 60);
        // D + E <= lat < D + E + T_page + T_cap
        for (_, l) in &lats {
            assert!(*l >= 28.0 - 1e-6 && *l <= 28.0 + 2.0 * 16.667 + 0.01, "{l}");
        }
        // no move before the liveness gate (>= 8 distinct page frames)
        assert!((io.sent[0].0 - start).as_secs_f64() > 7.0 / 60.0);
        // targets are zone centres of their ids
        let rect = Rect { x: 0, y: 0, w: 1920, h: 1080 };
        let moves: Vec<&Value> = io.records.iter().filter(|r| r["k"] == "probe" && r["kind"] != "null").collect();
        for m in &moves {
            let (x, y) = (m["x"].as_i64().unwrap() as i32, m["y"].as_i64().unwrap() as i32);
            assert_eq!(zone_at(rect, x, y).map(|z| z as u64), m["id"].as_u64());
            assert_ne!(m["id"], m["prev_id"]);
        }
        // never overlapping: each slot starts >= 250 ms (<= 750 ms) after the previous resolution
        let probes: Vec<&Value> = io.records.iter().filter(|r| r["k"] == "probe").collect();
        for w in probes.windows(2) {
            let prev_end = w[0]["t_seen_ms"].as_f64().unwrap_or_else(|| {
                w[0]["t_send_ms"].as_f64().unwrap() + if w[0]["kind"] == "null" { 300.0 } else { 0.0 }
            });
            let gap = w[1]["t_send_ms"].as_f64().unwrap() - prev_end;
            assert!(gap >= 249.99 && gap <= 750.0 + 17.0, "gap {gap}");
        }
        let nulls = probes.iter().filter(|r| r["kind"] == "null").count();
        assert!(nulls >= 1 && nulls <= 20, "nulls {nulls}");
        assert!(probes.iter().filter(|r| r["kind"] == "null").all(|r| r["result"] == "ok"));
        // windows every 5 s, the end record last
        assert!(io.recs("probe_window").len() >= 5);
        assert_eq!(io.records.last().unwrap()["k"], "probe_end");
        assert!(io.recs("probe_window").iter().all(|w| w["ambiguous"] == 0));
        assert!(io.recs("probe_window").iter().take(4).all(|w| w["valid"].as_u64() > Some(0)));
    }

    #[test]
    fn ilag_runner_seed_determinism() {
        let plan = |seed: u64| {
            let start = Instant::now();
            let mut io = FakeIo::new(start, 20.0, 0, 1.0 / 60.0);
            run_fake(&ProbeCfg::new(25, seed, None), &mut io);
            io.sent.iter().map(|(t, x, y)| ((*t - start).as_micros(), *x, *y)).collect::<Vec<_>>()
        };
        assert_eq!(plan(5), plan(5));
        assert_ne!(plan(5), plan(6));
    }

    #[test]
    fn ilag_runner_no_input_without_live_page() {
        let cases: Vec<(&str, Hook)> = vec![
            ("absent", Box::new(|_, _| Some(Band::Absent))),
            ("ambiguous", Box::new(|_, _| Some(Band::Ambiguous))),
            ("unfocused", Box::new(|_, v| Some(Band::Valid(BandVals { focus: false, ..v })))),
            ("latched", Box::new(|_, v| Some(Band::Valid(BandVals { latched: true, ..v })))),
            ("frozen page", Box::new(|_, v| Some(Band::Valid(BandVals { frame: 7, ..v })))),
            ("no frames", Box::new(|_, _| None)),
        ];
        for (name, hook) in cases {
            let start = Instant::now();
            let mut io = FakeIo::new(start, 20.0, 0, 1.0 / 60.0);
            io.hook = hook;
            let end = run_fake(&ProbeCfg::new(10, 1, None), &mut io);
            assert_eq!(end["reason"], "page_absent", "{name}");
            assert!(io.sent.is_empty(), "{name}");
            assert!(io.off() >= 20.0 && io.off() < 20.2, "{name} {}", io.off());
        }
    }

    #[test]
    fn ilag_runner_stops() {
        let cfg = ProbeCfg::new(200, 2, None);
        let run = |setup: &dyn Fn(&mut FakeIo)| {
            let mut io = FakeIo::new(Instant::now(), 20.0, 0, 1.0 / 60.0);
            setup(&mut io);
            let end = run_fake(&cfg, &mut io);
            (end, io)
        };
        // arming fails: exactly one move
        let (end, io) = run(&|io| io.page.react = false);
        assert_eq!(end["reason"], "arm_failed");
        assert_eq!(io.sent.len(), 1);
        // the page stops reacting after 6 moves: 3 timeouts in a row
        let (end, io) = run(&|io| io.react_moves = Some(6));
        assert_eq!(end["reason"], "timeouts");
        assert_eq!(end["n_timeout"], 3);
        assert_eq!(io.sent.len(), 9);
        // a wrong zone reacts: mismatches, never ok
        let (end, _) = run(&|io| io.wrong_after = Some(1));
        // (a wrong zone equal to the zone already shown leaves the band unchanged: a timeout)
        assert_eq!(end["reason"], "n_reached");
        let (mm, to) = (end["n_mismatch"].as_u64().unwrap(), end["n_timeout"].as_u64().unwrap());
        assert_eq!(mm + to, 200, "{end}");
        assert!(mm >= 190, "{end}");
        assert_eq!(end["n_ok"], 0);
        // after arming: latch, focus loss, band loss, stream stall
        let hooks: Vec<(&str, Hook)> = vec![
            ("latched", Box::new(|t, v| Some(Band::Valid(BandVals { latched: t > 3.0, ..v })))),
            ("focus_lost", Box::new(|t, v| Some(Band::Valid(BandVals { focus: t <= 3.0, ..v })))),
            ("band_lost", Box::new(|t, v| Some(if t > 3.0 { Band::Absent } else { Band::Valid(v) }))),
            ("stream_stall", Box::new(|t, v| if t > 3.0 { None } else { Some(Band::Valid(v)) })),
        ];
        for (want, hook) in hooks {
            let mut io = FakeIo::new(Instant::now(), 20.0, 0, 1.0 / 60.0);
            io.hook = hook;
            let end = run_fake(&cfg, &mut io);
            assert_eq!(end["reason"], want);
            let limit = if want == "stream_stall" { 3.0 + 3.0 + 1.1 } else { 3.0 + 0.5 + 1.1 };
            assert!(io.off() > 3.0 && io.off() < limit, "{want} at {}", io.off());
            // no new move once the condition began, except one already in flight
            let late = io.sent.iter().filter(|(t, _, _)| (*t - io.start).as_secs_f64() > 3.0 + 0.2).count();
            assert!(late <= 1, "{want}: {late} moves after the stop condition");
        }
        // rect change, keyboard revoked, texture frames, the stop flag
        let setups: Vec<(&str, Box<dyn Fn(&mut FakeIo)>)> = vec![
            ("rect_changed", Box::new(|io| io.rect_at = Some(3.0))),
            ("keyboard_revoked", Box::new(|io| io.kb_at = Some(3.0))),
            ("no_pixels", Box::new(|io| io.tex_at = Some(3.0))),
            ("stopped:dur", Box::new(|io| io.stop_at = Some(3.0))),
        ];
        for (want, setup) in setups {
            let (end, io) = run(&*setup);
            assert_eq!(end["reason"], want);
            assert!(io.off() >= 3.0 && io.off() < 4.1, "{want} at {}", io.off());
        }
        // strays: the id changes by itself (an owner moving the pointer) during null slots
        let mut io = FakeIo::new(Instant::now(), 20.0, 0, 1.0 / 60.0);
        io.hook = Box::new(|t, v| {
            let flip = t > 2.0 && ((t * 10.0) as u64) % 2 == 1;
            Some(Band::Valid(BandVals { id: if flip { v.id ^ 1 } else { v.id }, ..v }))
        });
        let end = run_fake(&cfg, &mut io);
        assert_eq!(end["reason"], "strays");
        assert_eq!(end["n_stray"], 3);
        // n cap
        let mut io = FakeIo::new(Instant::now(), 20.0, 0, 1.0 / 60.0);
        let end = run_fake(&ProbeCfg::new(7, 9, None), &mut io);
        assert_eq!((end["reason"].as_str(), end["n_probe"].as_u64(), io.sent.len()), (Some("n_reached"), Some(7), 8));
        assert_eq!(ProbeCfg::new(5000, 1, None).n, MAX_N);
    }

    /// Fake host with a known delay D and a free-running 59.94 Hz capture: the measured mean
    /// matches the model D + E + T_page/2 + T_cap/2 within 0.5 ms (and each probe its truth).
    #[test]
    fn ilag_runner_known_delay_model() {
        let start = Instant::now();
        let t_cap = 1.001 / 60.0;
        let mut io = FakeIo::new(start, 20.0, 0, t_cap);
        let end = run_fake(&ProbeCfg::new(2000, 21, None), &mut io);
        assert_eq!(end["reason"], "n_reached");
        let lats = check_truth(&io);
        assert_eq!(lats.len(), 2000);
        let mean = lats.iter().map(|x| x.1).sum::<f64>() / lats.len() as f64;
        let model = 20.0 + 8.0 + 1000.0 / 60.0 / 2.0 + t_cap * 1000.0 / 2.0;
        assert!((mean - model).abs() < 0.5, "mean {mean} model {model}");
        let (lo, hi) = lats.iter().fold((f64::MAX, 0.0f64), |a, x| (a.0.min(x.1), a.1.max(x.1)));
        assert!(lo >= 28.0 - 1e-6 && hi <= 28.0 + 1000.0 / 60.0 + t_cap * 1000.0 + 1e-6, "{lo} {hi}");
        // the delay arm K = 3: odd ids 3 page frames later
        let mut io = FakeIo::new(start, 20.0, 3, t_cap);
        let end = run_fake(&ProbeCfg::new(600, 22, Some(3)), &mut io);
        assert_eq!(end["reason"], "n_reached");
        let lats = check_truth(&io);
        let mean_of = |odd: bool| {
            let v: Vec<f64> = lats.iter().filter(|x| (x.0 % 2 == 1) == odd).map(|x| x.1).collect();
            v.iter().sum::<f64>() / v.len() as f64
        };
        let d = mean_of(true) - mean_of(false);
        assert!((d - 50.0).abs() < 2.0, "delay arm difference {d}");
        let delayed = io
            .records
            .iter()
            .filter(|r| r["kind"] == "probe" && r["result"] == "ok")
            .all(|r| r["delayed"].as_bool() == Some(r["id"].as_u64().unwrap() % 2 == 1));
        assert!(delayed);
    }

    /// Review finding (send phase locked to the frame clock): the gap's end is released by the
    /// Condvar that every frame notifies, and a coarse OS timer ends the other waits up to
    /// 15.6 ms late, so without the dither about half the sends fall right after a frame
    /// arrival. With page and capture on ONE clock (as on the real host) that fixes the
    /// reaction-wait term and biases the mean; with a drifting capture clock it averages out,
    /// which is why this test uses a common clock. The send phase against the frame arrivals
    /// must be uniform and the mean must match D + T/2 + capture phase + delivery.
    #[test]
    fn ilag_send_phase_not_locked_common_clock() {
        let start = Instant::now();
        let t = 1.0 / 60.0;
        let mut io = FakeIo::new(start, 20.0, 0, t);
        io.timer_res = Some(0.015625);
        let end = run_fake(&ProbeCfg::new(2000, 31, None), &mut io);
        assert_eq!(end["reason"], "n_reached", "{end}");
        let lats = check_truth(&io);
        assert_eq!(lats.len(), 2000);
        let mean = lats.iter().map(|x| x.1).sum::<f64>() / lats.len() as f64;
        // FakeIo: capture phase 3.1 ms, delivery 8 ms
        let model = 20.0 + 1000.0 * t / 2.0 + 3.1 + 8.0;
        assert!((mean - model).abs() < 0.5, "mean {mean} model {model}");
        let ph: Vec<f64> = io
            .records
            .iter()
            .filter(|r| r["k"] == "probe" && r["kind"] == "probe")
            .map(|r| r["send_after_frame_ms"].as_f64().unwrap())
            .collect();
        assert_eq!(ph.len(), 2000);
        let locked = ph.iter().filter(|p| **p < SEND_LOCK_MS).count() as f64 / ph.len() as f64;
        assert!(locked < 0.06, "{:.1} % of sends within {SEND_LOCK_MS} ms after a frame", locked * 100.0);
        let mut bins = [0usize; 16];
        for p in &ph {
            assert!(*p >= 0.0 && *p < 1000.0 * t + 1e-6, "phase {p}");
            bins[((p / (1000.0 * t) * 16.0) as usize).min(15)] += 1;
        }
        let max_share = *bins.iter().max().unwrap() as f64 / ph.len() as f64;
        assert!(max_share < 1.5 / 16.0, "bins {bins:?}");
        // the same coarse-timer run with the dither off reproduces the lock (the regression
        // this test guards against)
        let mut io = FakeIo::new(start, 20.0, 0, t);
        io.timer_res = Some(0.015625);
        let mut cfg = ProbeCfg::new(400, 31, None);
        cfg.dither_ms = 0.0;
        run_fake(&cfg, &mut io);
        let ph: Vec<f64> = io
            .records
            .iter()
            .filter(|r| r["k"] == "probe" && r["kind"] == "probe")
            .filter_map(|r| r["send_after_frame_ms"].as_f64())
            .collect();
        let locked = ph.iter().filter(|p| **p < SEND_LOCK_MS).count() as f64 / ph.len() as f64;
        assert!(locked > 0.25, "without the dither only {:.1} % locked", locked * 100.0);
    }

    #[test]
    fn ilag_records_json() {
        let mut io = FakeIo::new(Instant::now(), 20.0, 0, 1.0 / 60.0);
        let end = run_fake(&ProbeCfg::new(12, 3, None), &mut io);
        for r in &io.records {
            let text = r.to_string();
            let back: Value = serde_json::from_str(&text).unwrap();
            assert_eq!(&back, r);
            assert_eq!(r["schema"], SCHEMA);
        }
        let p = io.records.iter().find(|r| r["k"] == "probe" && r["kind"] == "probe").unwrap();
        for key in ["i", "id", "x", "y", "t_send_ms", "t_seen_ms", "lat_ms", "frames_waited", "ambiguous_before",
                    "ev2draw_ms", "delayed", "page_frame", "result", "t_unix_ms", "send_after_frame_ms"] {
            assert!(!p[key].is_null(), "probe record lacks {key}");
        }
        assert_eq!(end["lat_ms"]["n"], 12);
        let h = ProbeCfg::new(12, 3, Some(2)).head_json();
        assert_eq!((h["layout"].as_str(), h["delay_arm"].as_u64(), h["n"].as_u64()), (Some(LAYOUT), Some(2), Some(12)));
        let s = stats(&[3.0, 1.0, 2.0, 4.0]);
        assert_eq!((s["min"].as_f64(), s["p50"].as_f64(), s["max"].as_f64(), s["mean"].as_f64()), (Some(1.0), Some(2.0), Some(4.0), Some(2.5)));
    }

    /// The real-time self-test (threads, Condvar, painted 1920x1080 frames), short.
    #[test]
    fn ilag_selftest_real_time() {
        let v = selftest(&ProbeCfg::new(8, 4, None), 30.0, Box::new(|_| {}));
        assert_eq!(v["ok"], true, "{v}");
    }
}
