//! Process-local option overrides for the lane simulator and tests (harness seam,
//! `harness/DESIGN.md` 2.1), and the `k=v;...` tunable lists.
//!
//! - [`get`] and [`get_local`] read a host (`Config`) or viewer (`LocalConfig`) option. While any
//!   override is set (one `AtomicBool`, false in the product), the override wins; otherwise they
//!   are exactly `Config::get_option` / `LocalConfig::get_option`.
//! - Only the lane simulator and the agent `view` tool fill the override map
//!   ([`set_override`], [`set_local_override`]); the product never does, and nothing here ever
//!   calls `set_option`.
//! - [`apply_kv`] parses the `k=v;...` lists of `video-fast-tune`, `viewer-playout-tune`,
//!   `viewer-release-gate`, `viewer-video-overlay` and `udp-video-lane-tune` (empty: every default). Unknown keys and bad values are ignored and
//!   logged once per option text.

use hbb_common::{
    config::{Config, LocalConfig},
    log,
};
use std::{
    collections::{HashMap, HashSet},
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex, RwLock,
    },
};

/// Host option, `k=v;...`: the fast ABR's tunables (`video_qos::fast::FastTune`).
pub const OPTION_VIDEO_FAST_TUNE: &str = "video-fast-tune";
/// Viewer (local) option, `k=v;...`: smooth playout's tunables (`client::playout::PlayoutTune`).
pub const OPTION_VIEWER_PLAYOUT_TUNE: &str = "viewer-playout-tune";
/// Viewer option, `k=v;...` (lists inside a value use `/`): the Windows x64 release gate on
/// Flutter's tick grid (`client::release_gate`). Per-peer value wins over the local one; read when
/// a display's video thread starts. Empty or mode=off: off (default).
pub const OPTION_VIEWER_RELEASE_GATE: &str = "viewer-release-gate";
/// Viewer option, `k=v;...` (lists inside a value use `/`): the Windows x64 DComp video overlay
/// (`client::video_overlay`, `platform::windows_video_overlay`; vram + flutter builds). Per-peer
/// value wins over the local one; read when a display's video thread starts. Empty or mode=off:
/// off (default), and the video thread pays one `Option` branch per frame.
pub const OPTION_VIEWER_VIDEO_OVERLAY: &str = "viewer-video-overlay";
/// Host option, `k=v;...`: the live lane's tunables (`udp_video::host::LaneTune`).
pub const OPTION_UDP_VIDEO_LANE_TUNE: &str = "udp-video-lane-tune";
/// Host option (and viewer local option) `Y`: a LAN session takes the internet or forwarded
/// lane instead of the LAN lane (harness Tier R). Anything else: as without it.
pub const OPTION_UDP_VIDEO_SIM_WAN: &str = "udp-video-sim-wan";
/// Host option: a run tag echoed as `run=` next to `prof=` on the 5 s log lines (empty: none).
pub const OPTION_LATENCY_RUN_TAG: &str = "latency-run-tag";
/// Host option `Y` (with `enable-latency-log=Y`): the capture loop also logs one record per
/// captured frame, batched into `LATENCY frames` lines (harness Tier R per-frame join on pts).
pub const OPTION_UDP_VIDEO_FRAME_LOG: &str = "udp-video-frame-log";

static ACTIVE: AtomicBool = AtomicBool::new(false);

#[derive(Default)]
struct Overrides {
    host: HashMap<String, String>,
    local: HashMap<String, String>,
}

impl Overrides {
    fn is_empty(&self) -> bool {
        self.host.is_empty() && self.local.is_empty()
    }
}

lazy_static::lazy_static! {
    static ref OVERRIDES: RwLock<Overrides> = Default::default();
    static ref LOGGED: Mutex<HashSet<String>> = Default::default();
}

fn override_of(local: bool, key: &str) -> Option<String> {
    if !ACTIVE.load(Ordering::Acquire) {
        return None;
    }
    let o = OVERRIDES.read().ok()?;
    if local {
        o.local.get(key).cloned()
    } else {
        o.host.get(key).cloned()
    }
}

/// A host option (`Config`), or its process-local override.
pub fn get(key: &str) -> String {
    override_of(false, key).unwrap_or_else(|| Config::get_option(key))
}

/// A viewer option (`LocalConfig`), or its process-local override.
pub fn get_local(key: &str) -> String {
    override_of(true, key).unwrap_or_else(|| LocalConfig::get_option(key))
}

fn update(f: impl FnOnce(&mut Overrides)) {
    if let Ok(mut o) = OVERRIDES.write() {
        f(&mut o);
        ACTIVE.store(!o.is_empty(), Ordering::Release);
    }
}

/// Simulator and tests only: `get(key)` returns `value` in this process from now on.
pub fn set_override(key: &str, value: &str) {
    update(|o| {
        o.host.insert(key.to_owned(), value.to_owned());
    });
}

/// Simulator and tests only: `get_local(key)` returns `value` in this process from now on.
pub fn set_local_override(key: &str, value: &str) {
    update(|o| {
        o.local.insert(key.to_owned(), value.to_owned());
    });
}

/// Drops the host override of `key`; `get(key)` reads `Config` again.
pub fn clear_override(key: &str) {
    update(|o| {
        o.host.remove(key);
    });
}

/// Drops the viewer override of `key`; `get_local(key)` reads `LocalConfig` again.
pub fn clear_local_override(key: &str) {
    update(|o| {
        o.local.remove(key);
    });
}

/// Drops every override.
pub fn clear() {
    update(|o| {
        o.host.clear();
        o.local.clear();
    });
}

/// Whether any override is set (false in the product).
pub fn active() -> bool {
    ACTIVE.load(Ordering::Acquire)
}

/// `latency-run-tag` as a log field: " run=<tag>" (whitespace and `=` replaced by `_`), or empty.
pub fn run_tag_field() -> String {
    let tag = get(OPTION_LATENCY_RUN_TAG);
    let tag = tag.trim();
    if tag.is_empty() {
        return String::new();
    }
    let tag: String = tag
        .chars()
        .map(|c| if c.is_whitespace() || c == '=' { '_' } else { c })
        .collect();
    format!(" run={tag}")
}

/// Host option `udp-video-frame-log=Y`.
pub fn frame_log() -> bool {
    get(OPTION_UDP_VIDEO_FRAME_LOG) == "Y"
}

/// Host option `udp-video-sim-wan=Y`.
pub fn sim_wan() -> bool {
    get(OPTION_UDP_VIDEO_SIM_WAN) == "Y"
}

/// Viewer option `udp-video-sim-wan=Y`.
pub fn sim_wan_local() -> bool {
    get_local(OPTION_UDP_VIDEO_SIM_WAN) == "Y"
}

/// Logs `msg` once per process.
pub fn log_once(msg: &str) {
    let first = LOGGED
        .lock()
        .map(|mut l| {
            if l.len() >= 256 {
                return false;
            }
            l.insert(msg.to_owned())
        })
        .unwrap_or(false);
    if first {
        log::warn!("{msg}");
    }
}

/// Why one `k=v` entry was not applied.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KvError {
    /// No tunable of that name.
    Unknown,
    /// The value does not parse or is out of range.
    Bad,
}

/// Splits `k=v;k=v` (also `,` or whitespace-free newlines as separators) into trimmed pairs.
/// Entries without `=` or with an empty key come back as `Err(entry)`.
pub fn parse_kv(text: &str) -> Vec<Result<(String, String), String>> {
    text.split(|c| c == ';' || c == ',' || c == '\n')
        .map(str::trim)
        .filter(|e| !e.is_empty())
        .map(|e| match e.split_once('=') {
            Some((k, v)) if !k.trim().is_empty() => {
                Ok((k.trim().to_ascii_lowercase(), v.trim().to_owned()))
            }
            _ => Err(e.to_owned()),
        })
        .collect()
}

/// Applies the `k=v` list `text` of option `option` to `target` with `set`. Returns the
/// entries that were not applied, as "key: unknown" / "key=value: bad value" / "entry: no =";
/// they are logged once per option text.
pub fn apply_kv<T>(
    option: &str,
    text: &str,
    target: &mut T,
    set: impl Fn(&mut T, &str, &str) -> Result<(), KvError>,
) -> Vec<String> {
    let mut problems = Vec::new();
    for entry in parse_kv(text) {
        match entry {
            Ok((k, v)) => match set(target, &k, &v) {
                Ok(()) => {}
                Err(KvError::Unknown) => problems.push(format!("{k}: unknown")),
                Err(KvError::Bad) => problems.push(format!("{k}={v}: bad value")),
            },
            Err(e) => problems.push(format!("{e}: no =")),
        }
    }
    if !problems.is_empty() {
        log_once(&format!(
            "option {option}=\"{}\": ignored {}",
            text.trim(),
            problems.join(", ")
        ));
    }
    problems
}

/// A finite number of at least 0.
pub fn kv_f64(v: &str) -> Result<f64, KvError> {
    v.parse::<f64>()
        .ok()
        .filter(|x| x.is_finite() && *x >= 0.0)
        .ok_or(KvError::Bad)
}

/// An unsigned integer (`u64`, `u32`, `usize`, `u8`, `i64` ...).
pub fn kv_int<N: std::str::FromStr>(v: &str) -> Result<N, KvError> {
    v.parse::<N>().map_err(|_| KvError::Bad)
}

/// `1`/`0`, `y`/`n`, `true`/`false`, `on`/`off` (any case).
pub fn kv_bool(v: &str) -> Result<bool, KvError> {
    match v.to_ascii_lowercase().as_str() {
        "1" | "y" | "yes" | "true" | "on" => Ok(true),
        "0" | "n" | "no" | "false" | "off" => Ok(false),
        _ => Err(KvError::Bad),
    }
}

#[cfg(test)]
mod tests;
