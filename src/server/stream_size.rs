//! Host stream resolution (b23, docs/LATENCY-METRICS.md "Stream size").
//!
//! A display captured through DXGI with a texture encoder on hwcodec's FFmpeg or MFX driver may
//! be encoded below its own size: hwcodec scales it down in the BGRA -> NV12 blit it runs anyway.
//! The host then reports that display at the stream size (real origin, scale 1.0) in every
//! display message it builds and maps absolute mouse input and cursor positions between the two
//! sizes, so viewers need no change. One encoder serves all viewers of a display, so the size is
//! decided per display: the largest screen of its viewers, then the host cap (options
//! `stream-scale`, `stream-max-resolution`, viewer `native-stream`).

use super::video_service::VideoSource;
use base::{
    config::keys,
    message_proto::{option_message::BoolOption, *},
};
use hbb_common::{config::Config, log};
use std::{
    collections::{HashMap, VecDeque},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Mutex,
    },
    time::{Duration, Instant},
};

/// What a viewer asked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ViewerSize {
    /// Its largest local screen, physical pixels.
    Known(i32, i32),
    /// The host's own size (viewer option `native-stream`).
    Native,
    /// Nothing reported (stock or Android viewers).
    Unknown,
}

/// How a display's stream size follows its real size.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Policy {
    /// The largest stream size, None: the real size.
    pub limit: Option<(i32, i32)>,
    /// No limit: a new real mode of the encoder's aspect ratio that is not smaller keeps the
    /// encoder's size.
    pub latch: bool,
}

/// The policy for one display's viewers and the host cap.
pub fn policy_for(subs: &[ViewerSize], cap: Option<(i32, i32)>, enabled: bool) -> Policy {
    if !enabled || subs.contains(&ViewerSize::Native) {
        return Policy {
            limit: None,
            latch: false,
        };
    }
    let mut target: Option<(i32, i32)> = None;
    let mut all_known = !subs.is_empty();
    for s in subs {
        match *s {
            ViewerSize::Known(w, h) => {
                target = Some(target.map_or((w, h), |(tw, th)| (tw.max(w), th.max(h))));
            }
            _ => all_known = false,
        }
    }
    let target = if all_known { target } else { None };
    let limit = match (target, cap) {
        (Some(t), Some(c)) => Some((t.0.min(c.0), t.1.min(c.1))),
        (t, c) => t.or(c),
    };
    Policy {
        limit,
        latch: limit.is_none(),
    }
}

/// `real` scaled to fit `limit`: aspect kept, never up, even dimensions when scaled.
pub fn fit(real: (i32, i32), limit: Option<(i32, i32)>) -> (i32, i32) {
    let Some((lw, lh)) = limit else {
        return real;
    };
    let (rw, rh) = real;
    if rw <= 0 || rh <= 0 || lw <= 0 || lh <= 0 {
        return real;
    }
    let s = (lw as f64 / rw as f64).min(lh as f64 / rh as f64);
    if s >= 1.0 {
        return real;
    }
    let dim = |r: i32, l: i32| {
        let v = ((r as f64 * s).round() as i32).min(l);
        (v - v % 2).max(2)
    };
    (dim(rw, lw), dim(rh, lh))
}

/// The stream size for `real`; with the latch, the open encoder's size when it still applies.
pub fn resolve(real: (i32, i32), p: &Policy, encoder: Option<(i32, i32)>) -> (i32, i32) {
    if p.latch {
        if let Some(e) = encoder {
            let same_aspect = real.0 as i64 * e.1 as i64 == real.1 as i64 * e.0 as i64;
            return if same_aspect && real.0 >= e.0 { e } else { real };
        }
    }
    fit(real, p.limit)
}

/// One axis from stream to real coordinates; the far edges map onto each other.
pub fn stream_to_real(p: i32, origin: i32, stream_len: i32, real_len: i32) -> i32 {
    map_axis(p, origin, stream_len, real_len)
}

/// One axis from real to stream coordinates, the inverse of `stream_to_real`.
pub fn real_to_stream(p: i32, origin: i32, stream_len: i32, real_len: i32) -> i32 {
    map_axis(p, origin, real_len, stream_len)
}

fn map_axis(p: i32, origin: i32, from_len: i32, to_len: i32) -> i32 {
    if from_len == to_len {
        return p;
    }
    if from_len <= 1 || to_len <= 1 {
        return origin;
    }
    let d = (p as i64 - origin as i64).clamp(0, from_len as i64 - 1);
    let num = d * (to_len as i64 - 1);
    let den = from_len as i64 - 1;
    origin + ((2 * num + den) / (2 * den)) as i32
}

/// "WIDTHxHEIGHT", both above 0.
pub fn parse_resolution(s: &str) -> Option<(i32, i32)> {
    let (w, h) = s.trim().split_once(|c| c == 'x' || c == 'X')?;
    let (w, h) = (w.trim().parse::<i32>().ok()?, h.trim().parse::<i32>().ok()?);
    (w > 0 && h > 0).then_some((w, h))
}

// (x, y, w, h)
type Rect = (i32, i32, i32, i32);

fn contains(r: &Rect, x: i32, y: i32) -> bool {
    x >= r.0 && y >= r.1 && x < r.0 + r.2 && y < r.1 + r.3
}

#[cfg_attr(any(target_os = "android", target_os = "ios"), allow(dead_code))]
/// An absolute point from the viewer (reported geometry) to real host coordinates. `rects` holds
/// each display's (real, reported) rectangle. A point outside every reported rectangle but inside
/// a scaled display's real one (the gap the smaller picture leaves) is clamped into it first.
fn point_to_real(rects: &[(Rect, Rect)], x: i32, y: i32) -> (i32, i32) {
    let map = |real: &Rect, rep: &Rect, x: i32, y: i32| {
        (
            stream_to_real(x, rep.0, rep.2, real.2),
            stream_to_real(y, rep.1, rep.3, real.3),
        )
    };
    if let Some((real, rep)) = rects.iter().find(|(_, rep)| contains(rep, x, y)) {
        return map(real, rep, x, y);
    }
    if let Some((real, rep)) = rects
        .iter()
        .find(|(real, rep)| real != rep && contains(real, x, y))
    {
        let cx = x.clamp(rep.0, rep.0 + rep.2.max(1) - 1);
        let cy = y.clamp(rep.1, rep.1 + rep.3.max(1) - 1);
        return map(real, rep, cx, cy);
    }
    (x, y)
}

/// A real host point (cursor position) to the reported geometry of the display it is on.
fn point_to_stream(rects: &[(Rect, Rect)], x: i32, y: i32) -> (i32, i32) {
    match rects.iter().find(|(real, _)| contains(real, x, y)) {
        Some((real, rep)) => (
            real_to_stream(x, rep.0, rep.2, real.2),
            real_to_stream(y, rep.1, rep.3, real.3),
        ),
        None => (x, y),
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct ViewerEntry {
    size: Option<(i32, i32)>,
    native: bool,
}

impl ViewerEntry {
    fn size(&self) -> ViewerSize {
        if self.native {
            ViewerSize::Native
        } else if let Some((w, h)) = self.size {
            ViewerSize::Known(w, h)
        } else {
            ViewerSize::Unknown
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct State {
    encoder_size: (i32, i32),
    scale_capable: bool,
    policy: Policy,
    // A viewer asked for another display mode: the next mode change does not keep the
    // encoder's size through the latch (it restarts at the new mode).
    latch_released: bool,
}

lazy_static::lazy_static! {
    // conn id -> what the viewer reported (absent: Unknown).
    static ref VIEWER_SIZES: Mutex<HashMap<i32, ViewerEntry>> = Default::default();
    // The encoder each display's capture loop opened last; kept when the loop exits.
    static ref STREAM_STATE: Mutex<HashMap<(VideoSource, usize), State>> = Default::default();
    // The geometry the viewers were last told per display (x, y, w, h), and whether the stream
    // size was involved then (below the real size, or a scale-capable encoder that can latch).
    static ref LAST_REPORTED: Mutex<HashMap<(VideoSource, usize), (Rect, bool)>> = Default::default();
    // The last PeerInfo display list (and platform additions) the display service sent.
    static ref LAST_PEER_INFO: Mutex<Option<(Vec<DisplayInfo>, String)>> = Default::default();
}
// Bumped when a viewer's reported size or native request changes (not when it leaves).
static VIEWER_GEN: AtomicU64 = AtomicU64::new(0);
// Some display's encoder can stream below its real size: input and cursor mapping run.
static ANY_SCALED: AtomicBool = AtomicBool::new(false);

#[cfg_attr(not(all(windows, feature = "vram")), allow(dead_code))]
const REDUP_MAX: usize = 5;
#[cfg_attr(not(all(windows, feature = "vram")), allow(dead_code))]
const REDUP_WINDOW: Duration = Duration::from_secs(2);

fn enabled() -> bool {
    Config::get_option(keys::OPTION_STREAM_SCALE) != "N"
}

fn host_cap() -> Option<(i32, i32)> {
    parse_resolution(&Config::get_option(keys::OPTION_STREAM_MAX_RESOLUTION))
}

fn size_label(s: (i32, i32)) -> String {
    format!("{}x{}", s.0, s.1)
}

/// A viewer's login options or a later `Misc.option`: its screen size and native request.
pub(super) fn on_viewer_options(conn_id: i32, opt: &OptionMessage) {
    let res = opt.viewer_max_resolution.as_ref().map(|r| (r.width, r.height));
    let native = match opt.native_stream.enum_value() {
        Ok(BoolOption::Yes) => Some(true),
        Ok(BoolOption::No) => Some(false),
        _ => None,
    };
    if res.is_none() && native.is_none() {
        return;
    }
    let mut sizes = VIEWER_SIZES.lock().unwrap();
    let entry = sizes.entry(conn_id).or_default();
    let before = entry.size();
    if let Some((w, h)) = res {
        entry.size = (w > 0 && h > 0).then_some((w, h));
    }
    if let Some(native) = native {
        entry.native = native;
    }
    let after = entry.size();
    drop(sizes);
    if before != after {
        VIEWER_GEN.fetch_add(1, Ordering::Relaxed);
        // A viewer can toggle native-stream at any rate.
        hbb_common::throttled_log!(
            Duration::from_secs(1),
            info,
            "LATENCY stream_size viewer conn={conn_id} {before:?} -> {after:?}"
        );
    }
}

/// The connection closed. The streams keep their size until their next natural restart.
pub(super) fn remove_viewer(conn_id: i32) {
    VIEWER_SIZES.lock().unwrap().remove(&conn_id);
}

pub(super) fn viewer_gen() -> u64 {
    VIEWER_GEN.load(Ordering::Relaxed)
}

pub(super) fn viewer_sizes(conn_ids: &[i32]) -> Vec<ViewerSize> {
    let sizes = VIEWER_SIZES.lock().unwrap();
    conn_ids
        .iter()
        .map(|id| sizes.get(id).map_or(ViewerSize::Unknown, |e| e.size()))
        .collect()
}

/// The stream size decision of one encoder open (`get_encoder_config`), logged once.
#[derive(Clone, Debug)]
pub(super) struct Decision {
    display: usize,
    viewers: Vec<ViewerSize>,
    cap: Option<(i32, i32)>,
    enabled: bool,
    policy: Policy,
    pub real: (i32, i32),
    pub out: (i32, i32),
    pub scale_capable: bool,
    reason: &'static str,
}

impl Decision {
    /// Reads the host options and the viewers of the display; the CPU path until `vram`.
    pub(super) fn new(display: usize, subscriber_ids: &[i32], real: (usize, usize)) -> Self {
        let viewers = viewer_sizes(subscriber_ids);
        let cap = host_cap();
        let enabled = enabled();
        let policy = policy_for(&viewers, cap, enabled);
        let real = (real.0 as i32, real.1 as i32);
        Self {
            display,
            viewers,
            cap,
            enabled,
            policy,
            real,
            out: real,
            scale_capable: false,
            reason: if enabled { "cpu_path" } else { "off" },
        }
    }

    /// Back to the CPU path before an encoder config is chosen (again).
    pub(super) fn reset(&mut self) {
        self.out = self.real;
        self.scale_capable = false;
        self.reason = if self.enabled { "cpu_path" } else { "off" };
    }

    /// The texture encoder path. `scales_input`: its hwcodec driver takes a larger texture,
    /// `dxgi`: the in-process DXGI capturer feeds it, `rfi`: it would open with reference frame
    /// invalidation (NV SDK driver, which cannot scale).
    pub(super) fn vram(&mut self, scales_input: bool, dxgi: bool, rfi: bool) {
        if !self.enabled {
            return;
        }
        if !dxgi {
            self.reason = "cpu_path";
            return;
        }
        if !scales_input {
            self.reason = "driver";
            return;
        }
        let size = resolve(self.real, &self.policy, None);
        if rfi && size == self.real {
            self.reason = "rfi";
            return;
        }
        self.scale_capable = true;
        self.out = size;
        self.reason = if self.viewers.contains(&ViewerSize::Native) {
            "native"
        } else if self.policy.latch {
            "latch"
        } else if self.cap.is_some() && self.policy.limit == self.cap {
            "cap"
        } else {
            "viewer"
        };
    }

    pub(super) fn scaled(&self) -> bool {
        self.out != self.real
    }

    pub(super) fn cap_label(&self) -> String {
        self.cap.map_or("-".to_owned(), size_label)
    }

    pub(super) fn log(&self) {
        let viewers = if self.viewers.is_empty() {
            "-".to_owned()
        } else {
            self.viewers
                .iter()
                .map(|v| match v {
                    ViewerSize::Known(w, h) => size_label((*w, *h)),
                    ViewerSize::Native => "native".to_owned(),
                    ViewerSize::Unknown => "unknown".to_owned(),
                })
                .collect::<Vec<_>>()
                .join(",")
        };
        log::info!(
            "LATENCY stream_size display={} host={} viewers={} cap={} out={} reason={}",
            self.display,
            size_label(self.real),
            viewers,
            self.cap_label(),
            size_label(self.out),
            self.reason
        );
    }
}

/// The capture loop opened its encoder: `encoder_size` as opened, `scales_input` whether that
/// encoder (its actual driver) takes a larger texture.
pub(super) fn on_encoder_open(
    source: VideoSource,
    display: usize,
    decision: &Decision,
    encoder_size: (i32, i32),
    scales_input: bool,
) {
    let mut states = STREAM_STATE.lock().unwrap();
    states.insert(
        (source, display),
        State {
            encoder_size,
            scale_capable: decision.scale_capable && scales_input,
            policy: decision.policy,
            latch_released: false,
        },
    );
    let any = states.values().any(|s| s.scale_capable);
    drop(states);
    ANY_SCALED.store(any, Ordering::Relaxed);
}

#[cfg_attr(not(all(windows, feature = "vram")), allow(dead_code))]
/// The open encoder of this display keeps its size through a mode change to `real`.
pub(super) fn in_place_possible(source: VideoSource, display: usize, real: (i32, i32)) -> bool {
    match STREAM_STATE.lock().unwrap().get(&(source, display)) {
        Some(s) if s.scale_capable => {
            let mut policy = s.policy;
            if s.latch_released {
                policy.latch = false;
            }
            resolve(real, &policy, Some(s.encoder_size)) == s.encoder_size
        }
        _ => false,
    }
}

#[cfg_attr(any(target_os = "android", target_os = "ios"), allow(dead_code))]
/// A viewer asked for another mode of this display (Resolution menu, "Original"): it gets it,
/// the latch does not hold the stream at the encoder's size through that change.
pub(super) fn on_resolution_request(display: usize) {
    if let Some(s) = STREAM_STATE
        .lock()
        .unwrap()
        .get_mut(&(VideoSource::Monitor, display))
    {
        s.latch_released = true;
    }
}

fn involved(source: VideoSource, idx: usize, scaled: bool) -> bool {
    scaled || is_scale_capable(source, idx)
}

pub(super) fn is_scale_capable(source: VideoSource, display: usize) -> bool {
    STREAM_STATE
        .lock()
        .unwrap()
        .get(&(source, display))
        .is_some_and(|s| s.scale_capable)
}

/// The viewers' sizes changed (`VIEWER_GEN`): the size the open encoder of this display should
/// have now differs from its own (restart, switch reason `stream_size`).
pub(super) fn size_outdated(
    source: VideoSource,
    display: usize,
    subscriber_ids: &[i32],
    real: (i32, i32),
) -> bool {
    let policy = policy_for(&viewer_sizes(subscriber_ids), host_cap(), enabled());
    let mut states = STREAM_STATE.lock().unwrap();
    let Some(state) = states.get_mut(&(source, display)) else {
        return false;
    };
    if !state.scale_capable {
        return false;
    }
    if resolve(real, &policy, Some(state.encoder_size)) != state.encoder_size {
        return true;
    }
    // Same size: later mode changes follow the new request (e.g. native ends the latch).
    state.policy = policy;
    false
}

/// The size a display is reported at for its real size now. `predict`: with no encoder opened
/// for it yet, the size one would open at (login PeerInfo); otherwise the real size.
fn reported_size(key: (VideoSource, usize), real: (i32, i32), predict: bool) -> (i32, i32) {
    if key.0.is_camera() {
        return real;
    }
    let state = STREAM_STATE.lock().unwrap().get(&key).copied();
    match state {
        Some(s) if !s.scale_capable => real,
        Some(s) => {
            if resolve(real, &s.policy, Some(s.encoder_size)) == s.encoder_size {
                s.encoder_size
            } else {
                resolve(real, &s.policy, None)
            }
        }
        None if predict => predicted_size(real),
        None => real,
    }
}

fn predicted_size(real: (i32, i32)) -> (i32, i32) {
    #[cfg(all(windows, feature = "vram"))]
    if enabled() && scrap::vram::VRamEncoder::scaled_input_possible() {
        let viewers: Vec<ViewerSize> = VIEWER_SIZES
            .lock()
            .unwrap()
            .values()
            .map(|e| e.size())
            .collect();
        return resolve(real, &policy_for(&viewers, host_cap(), true), None);
    }
    real
}

/// `d` (real) as the viewers are told: width and height at the stream size, origin, scale and
/// modes unchanged; `original_resolution` follows when the real mode is the original one.
pub(super) fn rewrite_display(source: VideoSource, idx: usize, d: &mut DisplayInfo) {
    let real = (d.width, d.height);
    let (w, h) = reported_size((source, idx), real, true);
    if (w, h) == real {
        return;
    }
    d.width = w;
    d.height = h;
    if let Some(o) = d.original_resolution.as_mut() {
        if (o.width, o.height) == real {
            o.width = w;
            o.height = h;
        }
    }
}

/// The login PeerInfo's display list, rewritten; what the viewers were told is remembered.
pub(super) fn report_displays(displays: &mut [DisplayInfo]) {
    for (idx, d) in displays.iter_mut().enumerate() {
        let real = (d.width, d.height);
        rewrite_display(VideoSource::Monitor, idx, d);
        let involved = involved(VideoSource::Monitor, idx, real != (d.width, d.height));
        note_reported(VideoSource::Monitor, idx, d, involved);
    }
}

fn note_reported(source: VideoSource, idx: usize, reported: &DisplayInfo, involved: bool) {
    LAST_REPORTED.lock().unwrap().insert(
        (source, idx),
        (
            (reported.x, reported.y, reported.width, reported.height),
            involved,
        ),
    );
}

/// A SwitchDisplay built from the real `d` was sent to all viewers of the display.
pub(super) fn note_switch_display(source: VideoSource, idx: usize, d: &DisplayInfo) {
    let mut reported = d.clone();
    rewrite_display(source, idx, &mut reported);
    let involved = involved(source, idx, (d.width, d.height) != (reported.width, reported.height));
    note_reported(source, idx, &reported, involved);
}

#[cfg_attr(not(all(windows, feature = "vram")), allow(dead_code))]
/// Start of a capture loop: the display's real geometry now when what the viewers were told
/// differs from what they should see (a SwitchDisplay is due). Only when the stream size is or
/// was involved (scaled, or a scale-capable encoder: one that latched kept its size through mode
/// changes nobody was told about); without it nothing changes from before. Monitors only.
pub(super) fn switch_display_due(idx: usize) -> Option<DisplayInfo> {
    let real = super::display_service::get_display_info(idx)?;
    let mut reported = real.clone();
    rewrite_display(VideoSource::Monitor, idx, &mut reported);
    let now = (reported.x, reported.y, reported.width, reported.height);
    let involved_now = involved(
        VideoSource::Monitor,
        idx,
        (real.width, real.height) != (reported.width, reported.height),
    );
    let last = LAST_REPORTED
        .lock()
        .unwrap()
        .get(&(VideoSource::Monitor, idx))
        .copied();
    let real_rect = (real.x, real.y, real.width, real.height);
    switch_due(now, involved_now, last, real_rect).then_some(real)
}

#[cfg_attr(not(all(windows, feature = "vram")), allow(dead_code))]
/// `now`: the geometry viewers should see, `last`: what they were told and whether the stream
/// size was involved then (none recorded: the real geometry, uninvolved).
fn switch_due(now: Rect, involved_now: bool, last: Option<(Rect, bool)>, real: Rect) -> bool {
    let (last, involved_then) = last.unwrap_or((real, false));
    now != last && (involved_now || involved_then)
}

/// The display service's PeerInfo: false when its rewritten display list and platform additions
/// equal the last one sent (a mode change the stream size hides), so it is not sent again.
pub(super) fn peer_info_changed(msg: &Message) -> bool {
    let Some(message::Union::PeerInfo(pi)) = &msg.union else {
        return true;
    };
    let mut last = LAST_PEER_INFO.lock().unwrap();
    if let Some((displays, additions)) = last.as_ref() {
        if *displays == pi.displays && *additions == pi.platform_additions {
            log::info!("LATENCY stream_size peer_info unchanged, not sent");
            return false;
        }
    }
    *last = Some((pi.displays.clone(), pi.platform_additions.clone()));
    drop(last);
    let reals = super::display_service::get_sync_displays();
    for (idx, d) in pi.displays.iter().enumerate() {
        let scaled = reals
            .get(idx)
            .is_some_and(|r| (r.width, r.height) != (d.width, d.height));
        note_reported(VideoSource::Monitor, idx, d, involved(VideoSource::Monitor, idx, scaled));
    }
    true
}

/// The display service resends its list on purpose (new subscriber, resync): never deduplicated.
pub(super) fn forget_peer_info() {
    *LAST_PEER_INFO.lock().unwrap() = None;
}

fn rects(displays: &[DisplayInfo]) -> Vec<(Rect, Rect)> {
    displays
        .iter()
        .enumerate()
        .map(|(idx, d)| {
            let (w, h) = reported_size((VideoSource::Monitor, idx), (d.width, d.height), false);
            ((d.x, d.y, d.width, d.height), (d.x, d.y, w, h))
        })
        .collect()
}

#[cfg_attr(any(target_os = "android", target_os = "ios"), allow(dead_code))]
/// An incoming mouse event: absolute coordinates from the reported geometry to real ones.
/// Wheel, trackpad and relative moves carry no position and are left alone.
pub(super) fn on_mouse_event(e: &mut MouseEvent) {
    if !ANY_SCALED.load(Ordering::Relaxed) || !has_position(e.mask) {
        return;
    }
    let (x, y) =
        super::display_service::with_sync_displays(|d| point_to_real(&rects(d), e.x, e.y));
    e.x = x;
    e.y = y;
}

#[cfg_attr(any(target_os = "android", target_os = "ios"), allow(dead_code))]
fn has_position(mask: i32) -> bool {
    use crate::common::input::*;
    let t = mask & MOUSE_TYPE_MASK;
    t != MOUSE_TYPE_WHEEL && t != MOUSE_TYPE_TRACKPAD && t != MOUSE_TYPE_MOVE_RELATIVE
}

/// An outgoing cursor position (real) in the reported geometry; None when unchanged.
pub(super) fn on_cursor_pos(pos: &CursorPosition) -> Option<Message> {
    if !ANY_SCALED.load(Ordering::Relaxed) {
        return None;
    }
    let (x, y) =
        super::display_service::with_sync_displays(|d| point_to_stream(&rects(d), pos.x, pos.y));
    if (x, y) == (pos.x, pos.y) {
        return None;
    }
    let mut pos = pos.clone();
    pos.x = x;
    pos.y = y;
    let mut msg = Message::new();
    msg.set_cursor_position(pos);
    Some(msg)
}

#[cfg_attr(not(all(windows, feature = "vram")), allow(dead_code))]
/// At most `REDUP_MAX` in-place re-duplications in `REDUP_WINDOW` per capture loop.
#[derive(Default)]
pub(super) struct RedupBudget {
    times: VecDeque<Instant>,
}

#[cfg_attr(not(all(windows, feature = "vram")), allow(dead_code))]
impl RedupBudget {
    pub(super) fn take(&mut self, now: Instant) -> bool {
        while self
            .times
            .front()
            .is_some_and(|t| now.saturating_duration_since(*t) >= REDUP_WINDOW)
        {
            self.times.pop_front();
        }
        if self.times.len() >= REDUP_MAX {
            return false;
        }
        self.times.push_back(now);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FHD: (i32, i32) = (1920, 1080);

    #[test]
    fn fit_examples() {
        let l = Some(FHD);
        assert_eq!(fit((2560, 1440), l), FHD);
        assert_eq!(fit(FHD, l), FHD);
        assert_eq!(fit((3840, 2160), l), FHD);
        assert_eq!(fit((3440, 1440), l), (1920, 804));
        assert_eq!(fit((1280, 960), l), (1280, 960));
        assert_eq!(fit((1366, 768), Some((1280, 720))), (1280, 720));
        assert_eq!(fit((1440, 2560), l), (608, 1080));
        assert_eq!(fit((2560, 1440), None), (2560, 1440));
        // Native size is never forced even.
        assert_eq!(fit((1365, 767), l), (1365, 767));
        for real in [(2561, 1441), (5120, 1440), (1000, 3000), (7680, 4320), (1367, 769)] {
            let (w, h) = fit(real, Some((1280, 720)));
            assert!(w <= 1280 && h <= 720 && w % 2 == 0 && h % 2 == 0, "{real:?}");
        }
    }

    #[test]
    fn policy_cases() {
        use ViewerSize::*;
        let p = policy_for(&[Known(1920, 1080), Known(1280, 1200)], None, true);
        assert_eq!(p, Policy { limit: Some((1920, 1200)), latch: false });
        let p = policy_for(&[Known(1920, 1080), Native], Some((1280, 720)), true);
        assert_eq!(p, Policy { limit: None, latch: false });
        assert_eq!(
            policy_for(&[Known(1920, 1080), Unknown], None, true),
            Policy { limit: None, latch: true }
        );
        assert_eq!(
            policy_for(&[Unknown], Some((1280, 720)), true),
            Policy { limit: Some((1280, 720)), latch: false }
        );
        assert_eq!(
            policy_for(&[Known(2560, 1440)], Some(FHD), true).limit,
            Some(FHD)
        );
        assert_eq!(
            policy_for(&[Known(1280, 720)], Some(FHD), false),
            Policy { limit: None, latch: false }
        );
        assert_eq!(policy_for(&[], None, true), Policy { limit: None, latch: true });
    }

    #[test]
    fn resolve_latch_and_limit() {
        let latch = Policy { limit: None, latch: true };
        assert_eq!(resolve((2560, 1440), &latch, Some(FHD)), FHD);
        assert_eq!(resolve(FHD, &latch, Some((2560, 1440))), FHD);
        assert_eq!(resolve((1280, 960), &latch, Some(FHD)), (1280, 960));
        assert_eq!(resolve((2560, 1440), &latch, None), (2560, 1440));
        let limit = Policy { limit: Some(FHD), latch: false };
        assert_eq!(resolve(FHD, &limit, Some(FHD)), FHD);
        assert_eq!(resolve((2560, 1440), &limit, Some(FHD)), FHD);
        assert_eq!(resolve((1280, 960), &limit, Some(FHD)), (1280, 960));
    }

    #[test]
    fn mapping_axes() {
        assert_eq!(stream_to_real(1919, 0, 1920, 2560), 2559);
        assert_eq!(stream_to_real(0, 0, 1920, 2560), 0);
        assert_eq!(real_to_stream(2559, 0, 1920, 2560), 1919);
        for p in 0..1920 {
            let back = real_to_stream(stream_to_real(p, 0, 1920, 2560), 0, 1920, 2560);
            assert!((back - p).abs() <= 1, "{p} -> {back}");
        }
        assert_eq!(stream_to_real(777, 0, 1920, 1920), 777);
        assert_eq!(real_to_stream(-5, 0, 1920, 1920), -5);
        assert_eq!(stream_to_real(-1920 + 1919, -1920, 1920, 2560), -1920 + 2559);
        assert_eq!(stream_to_real(-1920, -1920, 1920, 2560), -1920);
        assert_eq!(stream_to_real(5, 0, 1, 2560), 0);
    }

    #[test]
    fn points_between_displays() {
        // Display 0 at 2560x1440 streamed at 1920x1080; display 1 to its right, unscaled.
        let rects = [
            ((0, 0, 2560, 1440), (0, 0, 1920, 1080)),
            ((2560, 0, 1920, 1080), (2560, 0, 1920, 1080)),
        ];
        assert_eq!(point_to_real(&rects, 1919, 1079), (2559, 1439));
        assert_eq!(point_to_real(&rects, 960, 540), (1280, 720));
        // In the gap the smaller picture leaves: clamped to its edge.
        assert_eq!(point_to_real(&rects, 2000, 100), (2559, 133));
        assert_eq!(point_to_real(&rects, 2600, 10), (2600, 10));
        assert_eq!(point_to_real(&rects, -50, -50), (-50, -50));
        assert_eq!(point_to_stream(&rects, 2559, 1439), (1919, 1079));
        assert_eq!(point_to_stream(&rects, 3000, 500), (3000, 500));
    }

    #[test]
    fn rewrite_keeps_origin_scale_and_modes() {
        let key = (VideoSource::Monitor, 900);
        STREAM_STATE.lock().unwrap().insert(
            key,
            State {
                encoder_size: FHD,
                scale_capable: true,
                policy: Policy { limit: Some(FHD), latch: false },
                latch_released: false,
            },
        );
        let display = |w: i32, h: i32, ow: i32, oh: i32| DisplayInfo {
            x: -2560,
            y: 0,
            width: w,
            height: h,
            name: "\\\\.\\DISPLAY1".to_owned(),
            scale: 1.0,
            original_resolution: Some(Resolution {
                width: ow,
                height: oh,
                ..Default::default()
            })
            .into(),
            ..Default::default()
        };
        let mut a = display(2560, 1440, 2560, 1440);
        rewrite_display(VideoSource::Monitor, 900, &mut a);
        assert_eq!((a.x, a.y, a.width, a.height), (-2560, 0, 1920, 1080));
        assert_eq!(a.scale, 1.0);
        assert_eq!(a.original_resolution.width, 1920);
        let mut b = display(1920, 1080, 1920, 1080);
        rewrite_display(VideoSource::Monitor, 900, &mut b);
        assert_eq!(a, b);
        // A changed mode keeps the real original resolution (the "Original" toolbar item).
        let mut c = display(2560, 1440, 3840, 2160);
        rewrite_display(VideoSource::Monitor, 900, &mut c);
        assert_eq!(c.original_resolution.width, 3840);
        STREAM_STATE.lock().unwrap().remove(&key);
    }

    #[test]
    fn latch_released_by_resolution_request() {
        let idx = 901;
        let key = (VideoSource::Monitor, idx);
        STREAM_STATE.lock().unwrap().insert(
            key,
            State {
                encoder_size: FHD,
                scale_capable: true,
                policy: Policy { limit: None, latch: true },
                latch_released: false,
            },
        );
        assert!(in_place_possible(VideoSource::Monitor, idx, (2560, 1440)));
        on_resolution_request(idx);
        assert!(!in_place_possible(VideoSource::Monitor, idx, (2560, 1440)));
        // Until the restart the viewers keep the size they were told.
        let mut d = DisplayInfo {
            width: 2560,
            height: 1440,
            ..Default::default()
        };
        rewrite_display(VideoSource::Monitor, idx, &mut d);
        assert_eq!((d.width, d.height), FHD);
        STREAM_STATE.lock().unwrap().remove(&key);
    }

    #[test]
    fn switch_due_cases() {
        let real = (0, 0, 2560, 1440);
        let fhd = (0, 0, 1920, 1080);
        // Nothing recorded, nothing scaled: as before.
        assert!(!switch_due(real, false, None, real));
        // Nothing recorded, the new encoder scales.
        assert!(switch_due(fhd, true, None, real));
        // Latched at 1080p through an in-place change (told 1080p while 1080p was real), then
        // restarted at the real 1440p: the viewers must hear of it.
        assert!(switch_due(real, true, Some((fhd, true)), real));
        assert!(switch_due(real, false, Some((fhd, true)), real));
        // Stream size never involved.
        assert!(!switch_due(real, false, Some((fhd, false)), real));
        // Up to date.
        assert!(!switch_due(fhd, true, Some((fhd, true)), real));
    }

    #[test]
    fn mouse_types_with_position() {
        use crate::common::input::*;
        assert!(has_position(MOUSE_TYPE_MOVE));
        assert!(has_position(MOUSE_TYPE_DOWN | (MOUSE_BUTTON_LEFT << 3)));
        assert!(has_position(MOUSE_TYPE_UP | (MOUSE_BUTTON_LEFT << 3)));
        assert!(!has_position(MOUSE_TYPE_WHEEL));
        assert!(!has_position(MOUSE_TYPE_TRACKPAD));
        assert!(!has_position(MOUSE_TYPE_MOVE_RELATIVE));
    }

    #[test]
    fn peer_info_dedupe() {
        let msg = |w: i32| {
            let mut pi = PeerInfo::new();
            pi.displays = vec![DisplayInfo {
                x: 5000,
                width: w,
                height: 1080,
                ..Default::default()
            }];
            pi.platform_additions = "{}".to_owned();
            let mut m = Message::new();
            m.set_peer_info(pi);
            m
        };
        forget_peer_info();
        assert!(peer_info_changed(&msg(1920)));
        assert!(!peer_info_changed(&msg(1920)));
        assert!(peer_info_changed(&msg(2560)));
        forget_peer_info();
        assert!(peer_info_changed(&msg(2560)));
        forget_peer_info();
    }

    #[test]
    fn redup_budget() {
        let mut b = RedupBudget::default();
        let t = Instant::now();
        for _ in 0..REDUP_MAX {
            assert!(b.take(t));
        }
        assert!(!b.take(t + Duration::from_millis(1999)));
        assert!(b.take(t + REDUP_WINDOW));
    }

    #[test]
    fn parse_cap() {
        assert_eq!(parse_resolution("1920x1080"), Some(FHD));
        assert_eq!(parse_resolution(" 1280 X 720 "), Some((1280, 720)));
        assert_eq!(parse_resolution(""), None);
        assert_eq!(parse_resolution("0x1080"), None);
        assert_eq!(parse_resolution("1920"), None);
    }
}
