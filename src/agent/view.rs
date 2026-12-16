// `rustdesk-agent view`: a headless measuring viewer for harness Tier R (harness/DESIGN.md 1,
// 2.6, area E). It connects to a peer with the saved peer password (never types or stores one),
// receives and decodes video through the same client core as the Flutter viewer, and writes a
// JSONL summary every 5 s and at the end (schema `rview-1`).
//
//   rustdesk-agent.exe view --peer <id> --dur <s 10..900>
//      [--opt k=v]...            process-local overrides only (opt::set_local_override)
//      [--netem <trace-stem> [--cap 0.05..10] [--seed n] [--offset s] [--buffer-ms n]]
//      [--trace-dir <dir>]       default <exe dir>\traces
//      [--tag [A-Za-z0-9._-]{1,64}]  default view-<unix>
//      [--out <dir>]             default %LOCALAPPDATA%\RustDeskHarness
//      [--no-reconnect] [--check]
//      [--fps-at <ms>:<fps 1..240>]...           b32 follow test (harness vfollow.py), scripted
//      [--res-at <ms>:<W>x<H>[@<hz 1..240>]]...   viewer actions, at most 32 in all, each at
//      [--reconnect-at <ms>]...                  <ms> after the FIRST VIDEO FRAME (< dur)
//      [--no-auto-match]
//      [--input-probe <n 1..2000> [--probe-seed <u64>] [--probe-start-ms <ms>] [--probe-delay-arm <K 1..4>]]
//   rustdesk-agent.exe view --probe-selftest <D ms 0..500> [--input-probe n] [--probe-seed n]
//      [--probe-delay-arm K] [--tag T] [--out DIR]      offline: no peer, no network, no input
//
// Input-lag probe (`--input-probe N`, harness inputlag.py / inputlag/DESIGN.md; view_probe.rs):
// the host shows tierr/inputprobe.html full screen; `probe_start_ms` (default 5000) after the
// first video frame, and only once the decoded frames show that page live, focused and not
// latched, view sends at most N absolute pointer moves (view_probe::probe_move: mask 0, no
// button, no modifier) through Interface::send to pad zone centres of the display rect the host
// announced, one at a time, 250-750 ms apart, and measures e2e = t_seen - t_send on this
// process's clock (`probe` / `probe_window` / `probe_end` records, schema ilag-1, in the same
// <tag>.jsonl). Refused with --check, with --reconnect-at, and when this peer's saved view-only
// option is on (read only, PeerConfig::load). Without --input-probe nothing in view mode builds
// an input message. `--probe-selftest D` runs the same runner against an in-process fake host
// with reaction delay D (view_probe::selftest) and prints a JSON verdict (0 ok, 10 failed).
//
// Scripted actions (b32 virtual display follow test; one `action` JSONL record each, with the
// wall clock, what was sent and the session round; the host's connection id is not known to a
// viewer, harness vfollow.py matches the host's log lines by peer address and time):
// - `--fps-at`: the toolbar's fps change, i.e. Session::set_custom_fps WITHOUT its per-peer save:
//   LoginConfigHandler::set_custom_fps(fps, false) and Interface::send of the returned message
//   (Misc.option OptionMessage{custom_fps}, the same message; the session's fps cap changes the
//   same way). The toolbar would also store "custom-fps" in this peer's config; view does not.
// - `--res-at`: the resolution menu's message (Session::change_resolution's
//   Misc.change_display_resolution for the session's current display, or Misc.change_resolution
//   toward a host older than the multi-UI-session version), with Resolution.refresh_hz only when
//   `@hz` is given. The menu path also arms the session's ChangeDisplayRecord, so that the host's
//   SwitchDisplay answer stores the size as this display's custom resolution in the peer config;
//   view does not arm it, so the action itself stores nothing. What the client core does with
//   the host's SwitchDisplay answer (ui_session_interface.rs set_custom_resolution) can still
//   store: (a) at the display's original size it always removes the display's saved custom
//   resolution and saves the peer config, as for any host-side display change; (b) at another
//   size, when the session's ChangeDisplayRecord names that display, it removes the entry and
//   saves (the record is expired). The b32 connect-time auto-match sets the record to display
//   -1, so (b) never applies in a session that auto-matched; with `--no-auto-match` the record
//   keeps its default (display 0, expired), so a `--res-at` to a non-original size of display 0
//   clears display 0's saved custom resolution in the Dell's peer config.
// - `--reconnect-at`: a manual reconnect round in the SAME session (Session::reconnect(false), the
//   reconnect button's path): the round's Data::Close, then a new io_loop round. The session's
//   b32 connect-time auto-match does not run again on such a round (Session.auto_matched). The
//   io_loop thread is kept in Session.thread for this (as the Flutter session does).
// - `--no-auto-match`: the viewer option "auto-match-local-display" = "N" for this process only.
//   The b32 auto-match (ui_session_interface.rs try_auto_match_local_display) reads
//   LocalConfig::get_option directly, which `--opt`'s opt::set_local_override cannot reach; view
//   puts the value into hbb_common::config::OVERWRITE_LOCAL_SETTINGS instead (process memory,
//   the custom-client override map LocalConfig::get_option reads first; never stored). Caveat:
//   while it is set, storing that key through LocalConfig in this process would drop the
//   user's stored value; nothing in view mode sets that option. Side effects of the auto-match
//   being off (client core behaviour, not of this flag's mechanism): handle_peer_info then
//   replays the current display's saved custom resolution (try_change_init_resolution: a
//   `resolution WxH@keep (plain request)` on a follow host) when the Dell's peer config has
//   one, and the session's ChangeDisplayRecord stays at its default (see `--res-at` (b)). No
//   vfollow.py scenario uses this flag for that reason (S3's two views both auto-match); its
//   analyser flags an auto request from such a view as a failure and a resolution request as
//   inconclusive. The connect-time auto-match itself (flag absent) saves "custom-fps" for the
//   peer (its set_custom_fps call saves), as the product does for any b32 viewer.
//
// What differs from the Flutter viewer (stated in the head record):
// - no Flutter present and no vsync: frames are counted when the client core hands them to the
//   UI callback (`on_rgba` / `on_texture`) and mapped onto a 60 Hz grid as in the S1 simulator;
// - no texture renderer plugin: the session has no adapter LUID, so decoding is hwcodec into RAM
//   or software (`render=soft` on the LATENCY client line), never the vram texture path;
// - the client core's normal peer-config refresh at login still happens (as in any viewer);
//   audio and clipboard follow the peer's saved settings (the login config is private).
// This file and view_metrics.rs / view_log.rs never write a config value (unit-tested). What the
// client core itself stores is the same as for any viewer session:
// - at login, PeerConfig `info` (username/hostname/platform), `keyboard_mode` when empty or
//   unsupported, the file time, and `direct_failures`; the saved password is kept (remember = a
//   password is saved);
// - when the first video thread starts (hwcodec builds, once per process), the user's
//   %APPDATA%\RustDesk\config\RustDesk_hwcodec.toml: client.rs get_hwcodec_config ->
//   ipc::get_hwcodec_config_from_server -> HwCodecConfig's `set` -> common_store("_hwcodec"), with
//   the hwcodec config the machine's own installed RustDesk service reports over IPC (as the
//   Flutter viewer does; nothing from the host or from this tool).
// There is no `--force-relay`: the client core would store `force-always-relay=Y` in the peer
// config. `--opt` values are process-local overrides (opt::set_local_override), never written.
//
// Files in <out>: <tag>.pid while running, <tag>.log, <tag>.jsonl, <tag>.frames.csv (per-frame
// rows, schema rframe-1, since 2026-12-05; written with every window and at the end), and
// <tag>.done (JSON with the exit code) written last, after the end record, on every exit except a
// usage error.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base::message_proto::{DisplayResolution, Message, Misc, Resolution};
use hbb_common::config::{LocalConfig, PeerConfig};
use hbb_common::log;
use hbb_common::rendezvous_proto::ConnType;
use serde_json::{json, Value};

use super::handler::{AgentHandler, Conn};
use super::view_log;
use super::view_metrics::{sample_vblank, start_vblank_sampler, Tap, FRAMES_HEADER, VB_STALE_US};
use super::view_probe::{self, Probe, ProbeIo};
use crate::client::{Data, Interface};
use crate::ui_session_interface::{io_loop, Session};
use crate::udp_video::{opt, shim, trace::Trace};

pub const EXIT_OK: i32 = 0;
pub const EXIT_USAGE: i32 = 2;
pub const EXIT_AUTH: i32 = 3;
pub const EXIT_CONNECT: i32 = 4;
pub const EXIT_EARLY: i32 = 5;
pub const EXIT_TRACE: i32 = 6;
pub const EXIT_OUT: i32 = 7;
pub const EXIT_NO_VIDEO: i32 = 8;
pub const EXIT_WATCHDOG: i32 = 9;
pub const EXIT_CHECK: i32 = 10;
/// `--input-probe` refused at run time (this peer's saved view-only option is on).
pub const EXIT_PROBE: i32 = 11;

const WINDOW: Duration = Duration::from_secs(5);
const TICK: Duration = Duration::from_millis(100);
const CONNECT_FOR: Duration = Duration::from_secs(30);
const REFRESH_AFTER: Duration = Duration::from_secs(8);
const NO_VIDEO_AFTER: Duration = Duration::from_secs(20);
const RECONNECTS: usize = 3;
const BACKOFF: Duration = Duration::from_secs(2);
const WATCHDOG_EXTRA: Duration = Duration::from_secs(60);
const JOIN_FOR: Duration = Duration::from_secs(5);

pub const USAGE: &str = "rustdesk-agent view --peer <id> --dur <10..900 s> [--opt k=v]... [--netem <trace-stem> [--cap 0.05..10] [--seed n] [--offset s] [--buffer-ms n]] [--trace-dir <dir>] [--tag <[A-Za-z0-9._-]{1,64}>] [--out <dir>] [--no-reconnect] [--check] [--fps-at <ms>:<fps 1..240>]... [--res-at <ms>:<W>x<H>[@<hz>]]... [--reconnect-at <ms>]... [--no-auto-match] [--input-probe <1..2000> [--probe-seed n] [--probe-start-ms ms] [--probe-delay-arm 1..4]] | view --probe-selftest <0..500 ms> [--input-probe n] [--probe-seed n] [--probe-delay-arm K] [--tag T] [--out DIR]";

/// b32 follow test: at most this many scripted actions per run.
pub const MAX_ACTIONS: usize = 32;
/// The viewer option the b32 auto-match reads (base::config::keys::OPTION_AUTO_MATCH_LOCAL_DISPLAY).
pub const AUTO_MATCH_KEY: &str = base::config::keys::OPTION_AUTO_MATCH_LOCAL_DISPLAY;
/// What an action record says about the host's connection id (a viewer never learns it).
pub const CONN_ID_UNKNOWN: &str = "not known to the viewer (the host logs it as `#N Connection opened from <addr>`): match by peer address and time";

/// One scripted viewer action (b32 follow test).
#[derive(Clone, Debug, PartialEq)]
pub enum ActionKind {
    /// The toolbar's fps change (OptionMessage.custom_fps), not saved.
    Fps(i32),
    /// The resolution menu's change for the current display, Resolution.refresh_hz if given.
    Res { w: i32, h: i32, hz: Option<i32> },
    /// A manual reconnect round of the same session (Session::reconnect(false)).
    Reconnect,
}

/// An action `at_ms` after the session's first video frame.
#[derive(Clone, Debug, PartialEq)]
pub struct Action {
    pub at_ms: u64,
    pub kind: ActionKind,
}

/// `--input-probe` (harness inputlag): the end-to-end input-lag probe of view_probe.rs.
#[derive(Clone, Debug, PartialEq)]
pub struct ProbeArgs {
    pub n: u32,
    pub seed: u64,
    /// Start this long after the first video frame.
    pub start_ms: u64,
    /// The page's delay arm K (validation runs; the page must be launched with the same K).
    pub delay_arm: Option<u8>,
}

/// Default `--probe-start-ms`.
pub const PROBE_START_MS: u64 = 5000;
/// Default probe count of `--probe-selftest`.
pub const PROBE_SELFTEST_N: u32 = 40;

#[derive(Clone, Debug, PartialEq)]
pub struct ViewArgs {
    pub peer: String,
    pub dur_s: u64,
    pub opts: Vec<(String, String)>,
    pub netem: Option<String>,
    pub cap: f64,
    pub seed: u64,
    pub offset_s: u64,
    pub buffer_ms: Option<u32>,
    pub trace_dir: Option<PathBuf>,
    pub tag: String,
    pub out: Option<PathBuf>,
    pub no_reconnect: bool,
    pub check: bool,
    /// Scripted actions, sorted by `at_ms` (stable: equal offsets keep the command-line order).
    pub actions: Vec<Action>,
    pub no_auto_match: bool,
    /// `--input-probe` (or the `--probe-selftest` plan).
    pub probe: Option<ProbeArgs>,
    /// `--probe-selftest <D ms>`: the offline probe self-test (no session).
    pub probe_selftest: Option<f64>,
}

/// `<ms>`: decimal digits only (no sign, no space), at most 7 of them.
fn parse_ms(s: &str, name: &str, v: &str) -> Result<u64, String> {
    if s.is_empty() || s.len() > 7 || !s.chars().all(|c| c.is_ascii_digit()) {
        return Err(format!("{name} {v}: <ms> must be 0..9999999 (digits only)"));
    }
    s.parse().map_err(|_| format!("{name} {v}: <ms> not a number"))
}

fn parse_int_in(s: &str, lo: i32, hi: i32, what: &str, name: &str, v: &str) -> Result<i32, String> {
    if s.is_empty() || s.len() > 5 || !s.chars().all(|c| c.is_ascii_digit()) {
        return Err(format!("{name} {v}: {what} must be {lo}..{hi} (digits only)"));
    }
    let n: i32 = s.parse().map_err(|_| format!("{name} {v}: {what} not a number"))?;
    if !(lo..=hi).contains(&n) {
        return Err(format!("{name} {v}: {what} must be {lo}..{hi}"));
    }
    Ok(n)
}

/// `--fps-at <ms>:<fps 1..240>`.
pub fn parse_fps_at(v: &str) -> Result<Action, String> {
    let name = "--fps-at";
    let (ms, fps) = v.split_once(':').ok_or_else(|| format!("{name} {v}: want <ms>:<fps>"))?;
    Ok(Action {
        at_ms: parse_ms(ms, name, v)?,
        kind: ActionKind::Fps(parse_int_in(fps, 1, 240, "fps", name, v)?),
    })
}

/// `--res-at <ms>:<W 320..7680>x<H 200..4320>[@<hz 1..240>]`.
pub fn parse_res_at(v: &str) -> Result<Action, String> {
    let name = "--res-at";
    let (ms, rest) = v.split_once(':').ok_or_else(|| format!("{name} {v}: want <ms>:<W>x<H>[@<hz>]"))?;
    let (size, hz) = match rest.split_once('@') {
        Some((size, hz)) => (size, Some(parse_int_in(hz, 1, 240, "hz", name, v)?)),
        None => (rest, None),
    };
    let (w, h) = size.split_once('x').ok_or_else(|| format!("{name} {v}: want <W>x<H>"))?;
    Ok(Action {
        at_ms: parse_ms(ms, name, v)?,
        kind: ActionKind::Res {
            w: parse_int_in(w, 320, 7680, "width", name, v)?,
            h: parse_int_in(h, 200, 4320, "height", name, v)?,
            hz,
        },
    })
}

/// `--reconnect-at <ms>`.
pub fn parse_reconnect_at(v: &str) -> Result<Action, String> {
    Ok(Action {
        at_ms: parse_ms(v, "--reconnect-at", v)?,
        kind: ActionKind::Reconnect,
    })
}

/// The JSON form of an action (head record and action records).
pub fn action_json(a: &Action) -> Value {
    match &a.kind {
        ActionKind::Fps(fps) => json!({"at_ms": a.at_ms, "kind": "fps", "fps": fps}),
        ActionKind::Res { w, h, hz } => {
            json!({"at_ms": a.at_ms, "kind": "res", "width": w, "height": h, "refresh_hz": hz})
        }
        ActionKind::Reconnect => json!({"at_ms": a.at_ms, "kind": "reconnect"}),
    }
}

/// Viewer option keys `--opt` may override (process-local, never written).
pub fn opt_key_allowed(k: &str) -> bool {
    (k.starts_with("udp-video-") && k.len() > "udp-video-".len())
        || matches!(k, "enable-udp-video" | "enable-udp-video-wan" | "enable-video-feedback")
}

fn valid_key_chars(k: &str) -> bool {
    k.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

pub fn valid_tag(t: &str) -> bool {
    !t.is_empty()
        && t.len() <= 64
        && t.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

fn valid_peer(p: &str) -> bool {
    !p.is_empty()
        && p.len() <= 64
        && p.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '@' | ':'))
}

fn valid_stem(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && !s.contains("..")
        && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// Parses the arguments after `view`.
pub fn parse_args(args: &[String]) -> Result<ViewArgs, String> {
    let mut a = ViewArgs {
        peer: String::new(),
        dur_s: 0,
        opts: Vec::new(),
        netem: None,
        cap: 1.0,
        seed: 1,
        offset_s: 0,
        buffer_ms: None,
        trace_dir: None,
        tag: String::new(),
        out: None,
        no_reconnect: false,
        check: false,
        actions: Vec::new(),
        no_auto_match: false,
        probe: None,
        probe_selftest: None,
    };
    let (mut cap_set, mut seed_set, mut offset_set, mut buf_set) = (false, false, false, false);
    let (mut probe_n, mut probe_seed, mut probe_start, mut probe_delay): (Option<u32>, Option<u64>, Option<u64>, Option<u8>) =
        (None, None, None, None);
    let mut i = 0;
    let val = |i: &mut usize, name: &str| -> Result<String, String> {
        *i += 1;
        args.get(*i)
            .cloned()
            .filter(|v| !v.starts_with("--"))
            .ok_or_else(|| format!("{name} needs a value"))
    };
    while i < args.len() {
        let k = args[i].as_str();
        match k {
            "--peer" => {
                a.peer = val(&mut i, k)?;
                if !valid_peer(&a.peer) {
                    return Err(format!("bad peer id {:?}", a.peer));
                }
            }
            "--dur" => {
                let v = val(&mut i, k)?;
                a.dur_s = v.parse().map_err(|_| format!("--dur {v}: not a number"))?;
                if !(10..=900).contains(&a.dur_s) {
                    return Err(format!("--dur {v}: must be 10..900 s"));
                }
            }
            "--opt" => {
                let v = val(&mut i, k)?;
                let (key, value) = v
                    .split_once('=')
                    .ok_or_else(|| format!("--opt {v}: want k=v"))?;
                if !valid_key_chars(key) || !opt_key_allowed(key) {
                    return Err(format!(
                        "--opt {key}: only udp-video-*, enable-udp-video, enable-udp-video-wan, enable-video-feedback"
                    ));
                }
                if value.len() > 200 || value.chars().any(|c| c.is_control() || c.is_whitespace()) {
                    return Err(format!("--opt {key}: bad value"));
                }
                a.opts.push((key.to_owned(), value.to_owned()));
            }
            "--netem" => {
                let v = val(&mut i, k)?;
                if !valid_stem(&v) {
                    return Err(format!("--netem {v}: a trace file stem like mobile-good.s4"));
                }
                a.netem = Some(v);
            }
            "--cap" => {
                let v = val(&mut i, k)?;
                a.cap = v.parse().map_err(|_| format!("--cap {v}: not a number"))?;
                if !(a.cap >= 0.05 && a.cap <= 10.0) {
                    return Err(format!("--cap {v}: must be 0.05..10"));
                }
                cap_set = true;
            }
            "--seed" => {
                let v = val(&mut i, k)?;
                a.seed = v.parse().map_err(|_| format!("--seed {v}: not a u64"))?;
                seed_set = true;
            }
            "--offset" => {
                let v = val(&mut i, k)?;
                a.offset_s = v.parse().map_err(|_| format!("--offset {v}: not a number of s"))?;
                if a.offset_s > 86_400 {
                    return Err(format!("--offset {v}: too large"));
                }
                offset_set = true;
            }
            "--buffer-ms" => {
                let v = val(&mut i, k)?;
                let b: u32 = v.parse().map_err(|_| format!("--buffer-ms {v}: not a number"))?;
                if !(1..=60_000).contains(&b) {
                    return Err(format!("--buffer-ms {v}: must be 1..60000"));
                }
                a.buffer_ms = Some(b);
                buf_set = true;
            }
            "--trace-dir" => a.trace_dir = Some(PathBuf::from(val(&mut i, k)?)),
            "--tag" => {
                let v = val(&mut i, k)?;
                if !valid_tag(&v) {
                    return Err(format!("--tag {v}: [A-Za-z0-9._-]{{1,64}}"));
                }
                a.tag = v;
            }
            "--out" => a.out = Some(PathBuf::from(val(&mut i, k)?)),
            "--force-relay" => {
                return Err("--force-relay is not supported: the client core would store force-always-relay=Y in this peer's config".to_owned())
            }
            "--no-reconnect" => a.no_reconnect = true,
            "--check" => a.check = true,
            "--fps-at" => a.actions.push(parse_fps_at(&val(&mut i, k)?)?),
            "--res-at" => a.actions.push(parse_res_at(&val(&mut i, k)?)?),
            "--reconnect-at" => a.actions.push(parse_reconnect_at(&val(&mut i, k)?)?),
            "--no-auto-match" => a.no_auto_match = true,
            "--input-probe" => {
                let v = val(&mut i, k)?;
                probe_n = Some(parse_int_in(&v, 1, view_probe::MAX_N as i32, "n", k, &v)? as u32);
            }
            "--probe-seed" => {
                let v = val(&mut i, k)?;
                probe_seed = Some(v.parse().map_err(|_| format!("--probe-seed {v}: not a u64"))?);
            }
            "--probe-start-ms" => {
                let v = val(&mut i, k)?;
                let ms = parse_ms(&v, k, &v)?;
                if ms > 600_000 {
                    return Err(format!("--probe-start-ms {v}: at most 600000"));
                }
                probe_start = Some(ms);
            }
            "--probe-delay-arm" => {
                let v = val(&mut i, k)?;
                probe_delay = Some(parse_int_in(&v, 1, 4, "K", k, &v)? as u8);
            }
            "--probe-selftest" => {
                let v = val(&mut i, k)?;
                a.probe_selftest = Some(parse_int_in(&v, 0, 500, "D ms", k, &v)? as f64);
            }
            other => return Err(format!("unknown argument {other:?}")),
        }
        i += 1;
    }
    if !a.actions.is_empty() {
        if a.check {
            return Err("--fps-at/--res-at/--reconnect-at need a session (not --check)".to_owned());
        }
        if a.actions.len() > MAX_ACTIONS {
            return Err(format!("{} scripted actions: at most {MAX_ACTIONS}", a.actions.len()));
        }
        // dur is checked below when missing; an offset must fall inside the run.
        if let Some(x) = a.actions.iter().find(|x| a.dur_s > 0 && x.at_ms >= a.dur_s * 1000) {
            return Err(format!(
                "scripted action at {} ms is not within --dur {} s",
                x.at_ms, a.dur_s
            ));
        }
        a.actions.sort_by_key(|x| x.at_ms);
    }
    if a.netem.is_none() && (cap_set || seed_set || offset_set || buf_set) {
        return Err("--cap/--seed/--offset/--buffer-ms need --netem".to_owned());
    }
    let probe_args = |n: u32| ProbeArgs {
        n,
        seed: probe_seed.unwrap_or(1),
        start_ms: probe_start.unwrap_or(PROBE_START_MS),
        delay_arm: probe_delay,
    };
    if a.probe_selftest.is_some() {
        if a.check {
            return Err("--probe-selftest and --check are separate self-tests".to_owned());
        }
        if !a.peer.is_empty() || a.dur_s != 0 || !a.actions.is_empty() || a.netem.is_some() {
            return Err("--probe-selftest runs without a session: no --peer, --dur, --netem or scripted actions".to_owned());
        }
        a.probe = Some(probe_args(probe_n.unwrap_or(PROBE_SELFTEST_N)));
    } else if let Some(n) = probe_n {
        if a.check {
            return Err("--input-probe needs a session (not --check)".to_owned());
        }
        if a.actions.iter().any(|x| x.kind == ActionKind::Reconnect) {
            return Err("--input-probe cannot be combined with --reconnect-at (a new round never restarts the probe)".to_owned());
        }
        a.probe = Some(probe_args(n));
    } else if probe_seed.is_some() || probe_start.is_some() || probe_delay.is_some() {
        return Err("--probe-seed/--probe-start-ms/--probe-delay-arm need --input-probe".to_owned());
    }
    if !a.check && a.probe_selftest.is_none() {
        if a.peer.is_empty() {
            return Err("--peer is required".to_owned());
        }
        if a.dur_s == 0 {
            return Err("--dur is required".to_owned());
        }
    }
    if a.tag.is_empty() {
        a.tag = format!("view-{}", unix_ms() / 1000);
    }
    Ok(a)
}

fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn default_out() -> PathBuf {
    match std::env::var_os("LOCALAPPDATA") {
        Some(d) => PathBuf::from(d).join("RustDeskHarness"),
        None => std::env::temp_dir().join("RustDeskHarness"),
    }
}

fn exe_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."))
}

fn exe_sha256() -> String {
    use hbb_common::sha2::{Digest, Sha256};
    let Ok(p) = std::env::current_exe() else {
        return String::new();
    };
    let Ok(bytes) = std::fs::read(p) else {
        return String::new();
    };
    Sha256::digest(&bytes)
        .iter()
        .map(|b| format!("{b:02X}"))
        .collect()
}

/// The JSONL file; the `end` record is written once (by the loop or the watchdog).
pub struct Jsonl {
    file: File,
    end_written: bool,
}

impl Jsonl {
    pub fn create(path: &Path) -> std::io::Result<Self> {
        let file = OpenOptions::new().create(true).append(true).open(path)?;
        Ok(Self {
            file,
            end_written: false,
        })
    }

    pub fn write(&mut self, v: &Value) {
        if self.end_written {
            return;
        }
        if v.get("k").and_then(|k| k.as_str()) == Some("end") {
            self.end_written = true;
        }
        let _ = writeln!(self.file, "{v}");
        let _ = self.file.flush();
    }
}

pub fn head_record(a: &ViewArgs, t0_unix_ms: u64, latency_log: &str, netem: Option<Value>) -> Value {
    let opts: serde_json::Map<String, Value> = a
        .opts
        .iter()
        .map(|(k, v)| (k.clone(), Value::String(v.clone())))
        .collect();
    let lan_host = Some(std::net::IpAddr::V4(std::net::Ipv4Addr::new(192, 168, 0, 1)));
    json!({
        "k": "head",
        "schema": "rview-1",
        "tag": a.tag,
        "peer": a.peer,
        "dur_s": a.dur_s,
        "t0_unix_ms": t0_unix_ms,
        "build": {"exe_sha256": exe_sha256(), "version": crate::VERSION},
        "opts": opts,
        "netem": netem,
        "latency_log": latency_log,
        // What the viewer would advertise to a host of unknown address (relay) and to a LAN host;
        // the value of the session itself is the `caps_version` conn event after connect.
        "caps_version_nohost": crate::udp_video::viewer::advertised_version(ConnType::DEFAULT_CONN, None),
        "caps_version_lan_host": crate::udp_video::viewer::advertised_version(ConnType::DEFAULT_CONN, lan_host),
        "force_relay": false,
        "shim_scope": if a.netem.is_some() { "udp-lane" } else { "none" },
        "present_src": "rgba-callback",
        "g2g_src": "total_to_ui_est",
        // b32 follow test (vfaction-1): scripted actions, their time base, and the auto-match.
        "actions": a.actions.iter().map(action_json).collect::<Vec<_>>(),
        "action_base": "first_frame",
        "action_schema": "vfaction-1",
        "auto_match": if a.no_auto_match { "off" } else { "on" },
        "auto_match_override": if a.no_auto_match { "OVERWRITE_LOCAL_SETTINGS auto-match-local-display=N (process-local)" } else { "none" },
        "deviations": if a.probe.is_some() {
            format!("{BASE_DEVIATIONS}; {PROBE_DEVIATIONS}")
        } else {
            BASE_DEVIATIONS.to_owned()
        },
        // harness inputlag (schema ilag-1): the probe plan, or null.
        "input_probe": a.probe.as_ref().map(probe_head),
    })
}

/// The per-frame file (`<tag>.frames.csv`, truncated, with its header); None when it cannot be
/// written (the run goes on without it).
fn frames_file(p: &Path) -> Option<std::io::BufWriter<File>> {
    let f = OpenOptions::new().create(true).write(true).truncate(true).open(p).ok()?;
    let mut w = std::io::BufWriter::new(f);
    writeln!(w, "{FRAMES_HEADER}").ok()?;
    w.flush().ok()?;
    Some(w)
}

/// Pending per-frame rows to the per-frame file; the window's `frames` summary.
fn write_frames(tap: &Tap, frames: &Mutex<Option<std::io::BufWriter<File>>>) -> Value {
    let (rows, dropped) = tap.take_frames();
    let mut v = json!({"rows": rows.len(), "dropped": dropped});
    if let Ok(mut f) = frames.lock() {
        if let Some(w) = f.as_mut() {
            let ok = rows.iter().all(|r| writeln!(w, "{}", r.csv()).is_ok()) && w.flush().is_ok();
            if !ok {
                v["write_error"] = json!(true);
            }
        }
    }
    v
}

/// The head record's `present_vb`: the vblank grid's source and DWM's first sample (DWM is a
/// comparison only when the source is "kmt").
pub fn present_vb_head(source: &str, dwm: Option<super::view_metrics::VbSample>) -> Value {
    json!({
        "source": source,
        "grid": match source {
            "kmt" => "D3DKMTWaitForVerticalBlankEvent on the primary display: every vblank's wake-up time; each second the lower envelope gives the anchor and the period is fitted over the run; release shown at the first tick >= release + 1 ms (as the 60 Hz grid)",
            "dwm" => "DwmGetCompositionTimingInfo(NULL) once a second (fallback: may be a nominal extrapolation, not the panel)",
            _ => "none",
        },
        "stale_rule": format!("releases more than {} s after the last anchor are not placed (unplaced)", VB_STALE_US / 1e6),
        "dwm_first": dwm.map(|s| json!({
            "period_us": (s.period_us * 1000.0).round() / 1000.0,
            "rate": format!("{}/{}", s.rate_num, s.rate_den),
            "age_us": (s.age_us * 10.0).round() / 10.0,
        })),
    })
}

const BASE_DEVIATIONS: &str = "present = client core UI callback on a 60 Hz grid (no Flutter present/vsync); no texture plugin (no adapter LUID: hwcodec RAM or software decode); TCP/relay/TestDelay not shimmed";
/// What the input probe's e2e number includes and excludes (also in every harness summary).
pub const PROBE_DEVIATIONS: &str = "input probe e2e = t_seen (entry of the UI callback for the first shown frame whose band shows the zone) - t_send (just before Interface::send), both on this process's clock; EXCLUDED: this viewer's own present (Flutter render, vsync wait, panel scanout and response; glass-to-glass is roughly 8-25 ms more at 60 Hz) and the Flutter vram texture path (decoding here is hwcodec RAM or software, see the LATENCY client decoder path=/hw= line); INCLUDED: the host page's own input-to-draw (pointermove, 1-2 browser frames, like a game) and DWM; the probe session sends input, so it is the host's controlling viewer (not comparable with passive Tier R runs)";

/// The head record's `input_probe` object.
pub fn probe_head(p: &ProbeArgs) -> Value {
    let mut h = view_probe::ProbeCfg::new(p.n, p.seed, p.delay_arm).head_json();
    h["start_ms"] = json!(p.start_ms);
    h["start_base"] = json!("first_frame");
    h["e2e"] = json!("t_seen - t_send, Instant of the viewer process");
    h
}

/// The `end` record. `final_gap_ms` is the gap from the last shown frame to `final_gap_end_ms`
/// (ms since t0: `dur` for a full run), measured before the session is torn down.
pub fn end_record(reason: &str, exit: i32, final_gap_ms: Option<f64>, final_gap_end_ms: Option<f64>, reconnects: usize, frames_total: u64, detail: &str) -> Value {
    json!({
        "k": "end",
        "reason": reason,
        "exit": exit,
        "final_gap_ms": final_gap_ms,
        "final_gap_end_ms": final_gap_end_ms,
        "reconnects": reconnects,
        "frames_total": frames_total,
        "detail": detail,
        "t_end_unix_ms": unix_ms(),
    })
}

/// Applies the `--opt` overrides (process-local; nothing is written).
pub fn apply_overrides(opts: &[(String, String)]) {
    for (k, v) in opts {
        opt::set_local_override(k, v);
    }
}

/// `--no-auto-match`: "auto-match-local-display" = "N" for this process (see the file header:
/// the custom-client override map LocalConfig::get_option reads first; nothing is stored).
pub fn apply_no_auto_match() {
    if let Ok(mut m) = hbb_common::config::OVERWRITE_LOCAL_SETTINGS.write() {
        m.insert(AUTO_MATCH_KEY.to_owned(), "N".to_owned());
    }
}

/// One `action` record (schema vfaction-1). `due_ms` / `t_ms` are ms since t0 (the head's
/// `t0_unix_ms`), `t_unix_ms` the wall clock when it was sent. `session`: view's own session
/// count (a new Session after a failure counts up); `round`: Session.reconnect_count (scripted
/// reconnect rounds of the same session).
pub fn action_record(
    i: usize,
    act: &Action,
    due_ms: Option<f64>,
    t_ms: f64,
    t_unix_ms: u64,
    sent: Value,
    peer: &str,
    session: usize,
    round: usize,
) -> Value {
    let mut v = json!({
        "k": "action",
        "i": i,
        "due_ms": due_ms,
        "t_ms": t_ms,
        "t_unix_ms": t_unix_ms,
        "sent": sent,
        "peer": peer,
        "conn_id": Value::Null,
        "conn_id_note": CONN_ID_UNKNOWN,
        "session": session,
        "round": round,
    });
    if let (Value::Object(m), Value::Object(a)) = (&mut v, action_json(act)) {
        for (k, x) in a {
            m.insert(k, x);
        }
    }
    v
}

/// The `sent` part of an fps action: what `send_fps` sends.
pub fn fps_sent(fps: i32) -> Value {
    json!({"ok": true, "msg": "Misc.option(OptionMessage{custom_fps})", "custom_fps": fps, "saved": false,
           "path": "LoginConfigHandler::set_custom_fps(fps, false) + Interface::send (toolbar message, no per-peer save)"})
}

/// The toolbar's fps change without its per-peer save (see the file header).
fn send_fps(session: &Session<AgentHandler>, fps: i32) -> Value {
    let msg = match session.lc.write() {
        Ok(mut lc) => lc.set_custom_fps(fps, false),
        Err(_) => return json!({"ok": false, "why": "login config lock poisoned"}),
    };
    Interface::send(session, Data::Message(msg));
    fps_sent(fps)
}

/// The resolution menu's message for display `display` (Session::change_resolution builds the
/// same, without refresh_hz), with Resolution.refresh_hz when given; nothing is stored.
pub fn res_message(multi_ui: bool, display: i32, w: i32, h: i32, hz: Option<i32>) -> Message {
    let resolution = Resolution {
        width: w,
        height: h,
        refresh_hz: hz.unwrap_or(0),
        ..Default::default()
    };
    let mut misc = Misc::new();
    if multi_ui {
        misc.set_change_display_resolution(DisplayResolution {
            display,
            resolution: Some(resolution).into(),
            ..Default::default()
        });
    } else {
        misc.set_change_resolution(resolution);
    }
    let mut msg = Message::new();
    msg.set_misc(misc);
    msg
}

fn send_res(session: &Session<AgentHandler>, w: i32, h: i32, hz: Option<i32>) -> Value {
    let (display, version) = match session.lc.read() {
        Ok(lc) => (lc.peer_info.as_ref().map(|p| p.current_display).unwrap_or(0), lc.version),
        Err(_) => return json!({"ok": false, "why": "login config lock poisoned"}),
    };
    let multi_ui = crate::common::is_support_multi_ui_session_num(version);
    Interface::send(session, Data::Message(res_message(multi_ui, display, w, h, hz)));
    json!({"ok": true,
           "msg": if multi_ui { "Misc.change_display_resolution" } else { "Misc.change_resolution" },
           "display": display, "width": w, "height": h, "refresh_hz": hz.unwrap_or(0), "saved": false})
}

struct Live {
    session: Session<AgentHandler>,
    handler: AgentHandler,
}

/// The session's io_loop thread (Session.thread, replaced by a reconnect round) has ended.
fn io_finished(s: &Session<AgentHandler>) -> bool {
    s.thread
        .lock()
        .map(|g| g.as_ref().map_or(true, |h| h.is_finished()))
        .unwrap_or(true)
}

fn start_session(peer: &str, tap: &Arc<Tap>, probe: Option<&Arc<Probe>>) -> Result<Live, String> {
    let session: Session<AgentHandler> = Session {
        // Empty preset password: the client core falls back to the saved peer password.
        password: String::new(),
        args: Vec::new(),
        server_keyboard_enabled: Arc::new(RwLock::new(true)),
        server_file_transfer_enabled: Arc::new(RwLock::new(true)),
        server_clipboard_enabled: Arc::new(RwLock::new(true)),
        reconnect_count: Arc::new(AtomicUsize::new(0)),
        ..Default::default()
    };
    let handler = session.ui_handler.clone();
    handler.attach_sender(session.sender.clone());
    let _ = handler.state.view.set(tap.clone());
    if let Some(p) = probe {
        // Before io_loop starts: set_display (peer info) must reach the probe.
        let _ = handler.state.probe.set(p.clone());
    }
    session.lc.write().unwrap().initialize(
        peer.to_string(),
        ConnType::DEFAULT_CONN,
        None,
        false, // never force relay: it would be stored in the peer config (client.rs handle_peer_info)
        None,
        None,
        None,
        "", // login_method (upstream 1.5.5): none, keep the stored one
    );
    let s = session.clone();
    let io = std::thread::Builder::new()
        .name("view-io".to_owned())
        .spawn(move || io_loop(s, 0))
        .map_err(|e| format!("spawn io_loop: {e}"))?;
    // Kept where the Flutter session keeps it: Session::reconnect (`--reconnect-at`) closes the
    // round through it and puts the next round's thread there.
    if let Ok(mut t) = session.thread.lock() {
        *t = Some(io);
    }
    Ok(Live { session, handler })
}

fn close_session(l: Live) {
    l.session.close();
    let end = Instant::now() + JOIN_FOR;
    while !io_finished(&l.session) && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(50));
    }
    let io = l.session.thread.lock().ok().and_then(|mut t| t.take());
    if let Some(io) = io {
        if io.is_finished() {
            let _ = io.join();
        }
    }
}

fn session_errors(h: &AgentHandler) -> usize {
    h.state.m.lock().map(|g| g.errors.len()).unwrap_or(0)
}

fn is_failed(h: &AgentHandler) -> Option<String> {
    match &h.state.m.lock().ok()?.conn {
        Conn::Failed(e) => Some(e.clone()),
        _ => None,
    }
}

/// The probe's view of a live session: real clock, Interface::send, the session's JSONL.
struct SessionProbeIo {
    session: Session<AgentHandler>,
    stop: Arc<Mutex<Option<String>>>,
    jl: Arc<Mutex<Jsonl>>,
}

impl ProbeIo for SessionProbeIo {
    fn now(&mut self) -> Instant {
        Instant::now()
    }
    fn unix_ms(&mut self) -> u64 {
        unix_ms()
    }
    fn send_move(&mut self, x: i32, y: i32) {
        // The one input of view mode (view_probe::probe_move), on the normal input path.
        Interface::send(&self.session, Data::Message(view_probe::probe_move(x, y)));
    }
    fn wait(&mut self, probe: &Probe, until: Instant) {
        probe.wait_until(until);
    }
    fn sleep(&mut self, _probe: &Probe, d: Duration) {
        // a timer only (high-resolution waitable timer in std): frame arrivals do not end it
        std::thread::sleep(d);
    }
    fn stop_reason(&mut self) -> Option<String> {
        self.stop.lock().ok().and_then(|g| g.clone())
    }
    fn record(&mut self, v: Value) {
        if let Ok(mut j) = self.jl.lock() {
            j.write(&v);
        }
    }
}

/// Asks the probe thread to stop (first reason wins) and waits up to 3 s for it.
fn stop_probe(stop: &Mutex<Option<String>>, th: &mut Option<std::thread::JoinHandle<()>>, why: &str) {
    if let Ok(mut g) = stop.lock() {
        if g.is_none() {
            *g = Some(why.to_owned());
        }
    }
    if let Some(h) = th.take() {
        let end = Instant::now() + Duration::from_secs(3);
        while !h.is_finished() && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(10));
        }
        if h.is_finished() {
            let _ = h.join();
        }
    }
}

/// `--probe-selftest <D ms>`: view_probe::selftest, its records in <out>/<tag>.jsonl (head,
/// probe..., end) and the verdict JSON on stdout. 0 = ok, 10 = failed, 7 = output not writable.
fn probe_selftest(a: &ViewArgs, out: &Path, d_ms: f64) -> i32 {
    let pa = a.probe.clone().unwrap_or(ProbeArgs { n: PROBE_SELFTEST_N, seed: 1, start_ms: 0, delay_arm: None });
    let cfg = view_probe::ProbeCfg::new(pa.n, pa.seed, pa.delay_arm);
    let path = out.join(format!("{}.jsonl", a.tag));
    let _ = std::fs::remove_file(&path);
    let jl = match Jsonl::create(&path) {
        Ok(j) => Arc::new(Mutex::new(j)),
        Err(e) => {
            eprintln!("rustdesk-agent view: {}: {e}", path.display());
            return EXIT_OUT;
        }
    };
    let mut head = head_record(a, unix_ms(), "-", None);
    head["probe_selftest"] = json!({"delay_ms": d_ms,
        "fake_host": "page and capture on one 60 Hz clock (capture 4.7 ms after the page tick), delivery 8 ms after the capture, 1920x1080 ABGR rows aligned to 64 B; in-process: no network, no peer, no input",
        "validates": "band decoding, first-showing-frame matching, bookkeeping, send phase not frame-locked, mean vs model; NOT the input path, coordinate mapping, real decoder output or the host clock domain"});
    if let Ok(mut j) = jl.lock() {
        j.write(&head);
    }
    let sink = jl.clone();
    let v = view_probe::selftest(&cfg, d_ms, Box::new(move |r: &Value| {
        if let Ok(mut j) = sink.lock() {
            j.write(r);
        }
    }));
    let ok = v["ok"] == json!(true);
    let code = if ok { EXIT_OK } else { EXIT_CHECK };
    let mut end = end_record("selftest", code, None, None, 0, v["frames"].as_u64().unwrap_or(0), "");
    end["input_probe"] = v["end"].clone();
    end["selftest"] = v.clone();
    if let Ok(mut j) = jl.lock() {
        j.write(&end);
    }
    println!("{v}");
    code
}

pub fn main(args: &[String]) -> i32 {
    main_with(args, true)
}

/// Writes `<tag>.done` (the end signal the harness polls for) and removes `<tag>.pid`.
pub fn mark_done(out: &Path, tag: &str, code: i32) {
    let _ = std::fs::write(
        out.join(format!("{tag}.done")),
        json!({"exit": code, "tag": tag, "t_unix_ms": unix_ms()}).to_string(),
    );
    let _ = std::fs::remove_file(out.join(format!("{tag}.pid")));
}

/// `main` with the process logger optional (unit tests run without it).
pub fn main_with(args: &[String], install_logger: bool) -> i32 {
    let a = match parse_args(args) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("rustdesk-agent view: {e}\nusage: {USAGE}");
            return EXIT_USAGE;
        }
    };
    let out = a.out.clone().unwrap_or_else(default_out);
    if let Err(e) = std::fs::create_dir_all(&out) {
        eprintln!("rustdesk-agent view: output dir {}: {e}", out.display());
        return EXIT_OUT;
    }
    let pid_path = out.join(format!("{}.pid", a.tag));
    if let Err(e) = std::fs::write(&pid_path, std::process::id().to_string()) {
        eprintln!("rustdesk-agent view: output dir {} not writable: {e}", out.display());
        return EXIT_OUT;
    }
    if install_logger {
        if let Err(e) = view_log::install(&out.join(format!("{}.log", a.tag))) {
            eprintln!("rustdesk-agent view: log: {e}");
            mark_done(&out, &a.tag, EXIT_OUT);
            return EXIT_OUT;
        }
    }
    let code = if a.check {
        check(&a)
    } else if let Some(d) = a.probe_selftest {
        probe_selftest(&a, &out, d)
    } else {
        run(&a, &out)
    };
    view_log::flush();
    mark_done(&out, &a.tag, code);
    code
}

fn trace_path(a: &ViewArgs, stem: &str) -> PathBuf {
    a.trace_dir.clone().unwrap_or_else(|| exe_dir().join("traces")).join(stem)
}

fn load_trace(a: &ViewArgs) -> Result<Option<Trace>, String> {
    match &a.netem {
        None => Ok(None),
        Some(stem) => {
            let p = trace_path(a, stem);
            Trace::load(&p).map(Some).map_err(|e| format!("trace {}: {e}", p.display()))
        }
    }
}

fn netem_head(a: &ViewArgs, tr: &Trace) -> Value {
    let buffer_ms = a.buffer_ms.unwrap_or(tr.buffer_ms.round() as u32);
    json!({
        "stem": a.netem, "seed": a.seed, "cap": a.cap, "buffer_ms": buffer_ms, "offset_s": a.offset_s,
        "trace_duration_ms": tr.duration_ms,
        "beyond_trace": (a.offset_s + a.dur_s) as f64 * 1000.0 > tr.duration_ms,
    })
}

/// `--check`: no connection. Loads the trace (when given) and runs the shim on loopback with
/// 1000 datagrams; prints a JSON verdict. 0 = ok, 10 = check failed, 6 = trace load failed.
fn check(a: &ViewArgs) -> i32 {
    let mut res = json!({"check": true, "tag": a.tag, "version": crate::VERSION, "exe_sha256": exe_sha256()});
    let tr = match load_trace(a) {
        Ok(t) => t,
        Err(e) => {
            res["error"] = json!(e);
            println!("{res}");
            return EXIT_TRACE;
        }
    };
    let Some(tr) = tr else {
        res["shim"] = json!("skipped (no --netem)");
        res["ok"] = json!(true);
        println!("{res}");
        return EXIT_OK;
    };
    res["netem"] = netem_head(a, &tr);
    match shim_selftest(a, tr) {
        Ok((ok, v)) => {
            res["shim"] = v;
            res["ok"] = json!(ok);
            println!("{res}");
            if ok {
                EXIT_OK
            } else {
                EXIT_CHECK
            }
        }
        Err(e) => {
            res["error"] = json!(e);
            res["ok"] = json!(false);
            println!("{res}");
            EXIT_CHECK
        }
    }
}

/// The `--check` self-test, through the same entry points a lane uses (`shim::install`, then
/// `shim::proxy_for(&Accepted)` as `UdpVideoClient::start` calls it), on loopback:
/// - forward: 5000 datagrams of 1200 B every 2 ms (10 s, 4.8 Mbit/s) from a fake host to H;
///   each one is dropped by the emulator or reaches the fake lane socket;
/// - ack path: the lane socket sends a 64 B datagram every 10 ms to V; each one is dropped by
///   the emulator or reaches the fake host from H's address;
/// - foreign: 20 datagrams to H from another socket never reach the lane socket;
/// - timing: release lateness p99 <= 2000 us (the run validity limit).
/// Not covered: the viewer's own lane code (candidate = H's port, NAT query skipped), the
/// host's HELLO source check, and the real network: those need a real session.
fn shim_selftest(a: &ViewArgs, tr: Trace) -> Result<(bool, Value), String> {
    use std::net::{IpAddr, Ipv4Addr, UdpSocket};
    const N_FWD: u64 = 5000;
    const ACK_EVERY: u64 = 5;
    const N_FOREIGN: u64 = 20;
    let buffer_ms = a.buffer_ms.unwrap_or(tr.buffer_ms.round() as u32);
    let t0 = Instant::now();
    shim::install(
        shim::ShimCfg {
            trace: tr,
            seed: a.seed,
            cap: a.cap,
            buffer_ms,
            offset_us: a.offset_s * 1_000_000,
        },
        t0,
    );
    let lo = IpAddr::V4(Ipv4Addr::LOCALHOST);
    let e = |e: std::io::Error| e.to_string();
    // The fake host and lane sockets get the lane's 4 MB buffers (as the real lane socket).
    let big = |ip: IpAddr| -> Result<UdpSocket, String> {
        crate::udp_video::net::bind(ip, 4 << 20, 4 << 20).map(|(s, _)| s).map_err(e)
    };
    let host = big(lo)?;
    let lane = big(lo)?;
    let stranger = UdpSocket::bind((lo, 0)).map_err(e)?;
    // 1 s: a Windows UDP datagram arriving as a SO_RCVTIMEO timeout fires can be lost; with
    // traffic every 2 ms no timeout fires before the end of the test.
    lane.set_read_timeout(Some(Duration::from_secs(1))).map_err(e)?;
    host.set_read_timeout(Some(Duration::from_secs(1))).map_err(e)?;
    let acc = crate::udp_video::viewer::Accepted {
        local: lo,
        host: host.local_addr().map_err(e)?,
        secret: [0u8; crate::udp_video::crypto::SECRET_LEN],
        every: 1,
        live: true,
        timeout: Duration::from_secs(1),
        fec: 0,
        wan: None,
    };
    let p = shim::proxy_for(&acc)?.ok_or("proxy_for returned None after install")?;
    // The viewer speaks first (as the lane's HELLO): the proxy learns the lane socket.
    lane.send_to(b"hello", p.v_addr).map_err(e)?;
    let stop = Arc::new(AtomicBool::new(false));
    // (received, from a wrong source)
    let lane_got = Arc::new(Mutex::new((0u64, 0u64)));
    let host_got = Arc::new(Mutex::new((0u64, 0u64)));
    let rx_lane = {
        let (sock, stop, got, v) = (lane.try_clone().map_err(e)?, stop.clone(), lane_got.clone(), p.v_addr);
        std::thread::spawn(move || {
            let mut b = [0u8; 2048];
            // Until stopped AND the socket is empty (one read timeout with nothing).
            loop {
                let r = sock.recv_from(&mut b);
                if r.is_err() && stop.load(Ordering::Relaxed) {
                    break;
                }
                if let Ok((n, src)) = r {
                    if let Ok(mut g) = got.lock() {
                        if src == v && n == 1200 {
                            g.0 += 1;
                        } else {
                            g.1 += 1;
                        }
                    }
                }
            }
        })
    };
    let rx_host = {
        let (sock, stop, got, h) = (host.try_clone().map_err(e)?, stop.clone(), host_got.clone(), p.h_addr);
        std::thread::spawn(move || {
            let mut b = [0u8; 2048];
            loop {
                let r = sock.recv_from(&mut b);
                if r.is_err() && stop.load(Ordering::Relaxed) {
                    break;
                }
                if let Ok((n, src)) = r {
                    if let Ok(mut g) = got.lock() {
                        if src == h && (n == 64 || n == 5) {
                            g.0 += 1;
                        } else {
                            g.1 += 1;
                        }
                    }
                }
            }
        })
    };
    let mut w = crate::udp_video::pacing::Waiter::new();
    let data = vec![0u8; 1200];
    let ack = [7u8; 64];
    let mut acks_sent = 1u64; // the hello
    for i in 0..N_FWD {
        w.wait_until(t0 + Duration::from_millis(50 + 2 * i));
        let _ = host.send_to(&data, p.h_addr);
        if i % ACK_EVERY == 0 {
            let _ = lane.send_to(&ack, p.v_addr);
            acks_sent += 1;
        }
        if i < N_FOREIGN {
            let _ = stranger.send_to(&data, p.h_addr);
        }
    }
    // Let the emulated delays (and any held datagrams) drain.
    let mut total = StatsAcc::default();
    let end = Instant::now() + Duration::from_secs(15);
    loop {
        std::thread::sleep(Duration::from_millis(200));
        total.add(&shim::take_stats().unwrap_or_default());
        let fwd_done = total.fwd_rx >= N_FWD && total.fwd_rx == total.fwd_drop + total.fwd_tx + total.fwd_nopeer;
        let ack_done = total.ack_rx >= acks_sent && total.ack_rx == total.ack_drop + total.ack_tx;
        if (fwd_done && ack_done) || Instant::now() > end {
            break;
        }
    }
    std::thread::sleep(Duration::from_millis(100));
    stop.store(true, Ordering::Relaxed);
    let _ = rx_lane.join();
    let _ = rx_host.join();
    drop(p);
    total.add(&shim::take_stats().unwrap_or_default());
    let late_p99 = shim::hist_quantile_us(&total.late_hist, 0.99, total.late_max_us);
    let (lane_rx, lane_bad) = *lane_got.lock().map_err(|_| "lock")?;
    let (host_rx, host_bad) = *host_got.lock().map_err(|_| "lock")?;
    let checks = json!({
        "fwd_all_seen": total.fwd_rx == N_FWD,
        "fwd_accounted": total.fwd_tx + total.fwd_drop + total.fwd_nopeer == total.fwd_rx,
        "fwd_nopeer_zero": total.fwd_nopeer == 0,
        // every released datagram reached the lane socket, or its send failed and was counted
        "lane_got_tx": lane_rx + total.fwd_send_err == total.fwd_tx,
        "send_err_le_0_1_pct": (total.fwd_send_err + total.ack_send_err) * 1000 <= total.fwd_tx + total.ack_tx,
        "lane_no_foreign": lane_bad == 0,
        "ack_all_seen": total.ack_rx == acks_sent,
        "ack_accounted": total.ack_tx + total.ack_drop == total.ack_rx,
        "host_got_ack_tx_from_h": host_rx + total.ack_send_err == total.ack_tx && host_bad == 0,
        "late_p99_le_2000": late_p99.map_or(false, |l| l <= 2000),
    });
    let ok = checks.as_object().map_or(false, |m| m.values().all(|v| v == &json!(true)));
    Ok((
        ok,
        json!({"fwd_sent": N_FWD, "fwd_rx": total.fwd_rx, "fwd_drop": total.fwd_drop, "fwd_tx": total.fwd_tx,
               "fwd_nopeer": total.fwd_nopeer, "fwd_send_err": total.fwd_send_err, "ack_send_err": total.ack_send_err,
               "lane_received": lane_rx, "lane_wrong_source": lane_bad,
               "ack_sent": acks_sent, "ack_rx": total.ack_rx, "ack_drop": total.ack_drop, "ack_tx": total.ack_tx,
               "host_received_from_h": host_rx, "host_wrong_source": host_bad,
               "foreign_sent": N_FOREIGN, "foreign_counted": total.foreign,
               "late_p99_us": late_p99, "late_max_us": total.late_max_us,
               "late_hist": total.late_hist, "limit_late_p99_us": 2000, "checks": checks,
               "not_covered": "viewer lane code (candidate = H port, NAT query skipped), host HELLO source check, real network"}),
    ))
}

#[derive(Clone, Default)]
struct StatsAcc {
    fwd_rx: u64,
    fwd_drop: u64,
    fwd_tx: u64,
    fwd_nopeer: u64,
    fwd_send_err: u64,
    ack_send_err: u64,
    ack_rx: u64,
    ack_drop: u64,
    ack_tx: u64,
    foreign: u64,
    late_hist: Vec<u64>,
    late_max_us: u64,
}

impl StatsAcc {
    fn add(&mut self, s: &shim::ShimStats) {
        self.fwd_rx += s.fwd_rx;
        self.fwd_drop += s.fwd_drop;
        self.fwd_tx += s.fwd_tx;
        self.fwd_nopeer += s.fwd_nopeer;
        self.fwd_send_err += s.fwd_send_err;
        self.ack_send_err += s.ack_send_err;
        self.ack_rx += s.ack_rx;
        self.ack_drop += s.ack_drop;
        self.ack_tx += s.ack_tx;
        self.foreign += s.foreign;
        if self.late_hist.len() < s.late_hist.len() {
            self.late_hist.resize(s.late_hist.len(), 0);
        }
        for (a, b) in self.late_hist.iter_mut().zip(&s.late_hist) {
            *a += b;
        }
        self.late_max_us = self.late_max_us.max(s.late_max_us);
    }
}

fn shim_json(s: Option<shim::ShimStats>) -> Option<Value> {
    s.map(|s| {
        json!({
            "fwd": {"rx": s.fwd_rx, "drop": s.fwd_drop, "tx": s.fwd_tx, "nopeer": s.fwd_nopeer, "send_err": s.fwd_send_err},
            "ack": {"rx": s.ack_rx, "drop": s.ack_drop, "tx": s.ack_tx, "send_err": s.ack_send_err},
            "foreign": s.foreign,
            "late_hist": s.late_hist,
            "late_p99_us": s.late_p99_us,
            "late_max_us": s.late_max_us,
        })
    })
}

fn run(a: &ViewArgs, out: &Path) -> i32 {
    let jsonl_path = out.join(format!("{}.jsonl", a.tag));
    let jl = match Jsonl::create(&jsonl_path) {
        Ok(j) => Arc::new(Mutex::new(j)),
        Err(e) => {
            eprintln!("rustdesk-agent view: {}: {e}", jsonl_path.display());
            return EXIT_OUT;
        }
    };
    let write = |v: Value| {
        if let Ok(mut j) = jl.lock() {
            j.write(&v);
        }
    };
    // The client core, as in MCP mode (logging stays with ViewLogger: no init_log).
    if !crate::common::global_init() {
        eprintln!("rustdesk-agent view: global_init() failed");
        write(end_record("connect", EXIT_CONNECT, None, None, 0, 0, "global_init failed"));
        return EXIT_CONNECT;
    }
    crate::load_custom_client();
    #[cfg(windows)]
    {
        if !crate::platform::windows::bootstrap() {
            eprintln!("rustdesk-agent view: windows bootstrap() failed");
            write(end_record("connect", EXIT_CONNECT, None, None, 0, 0, "bootstrap failed"));
            return EXIT_CONNECT;
        }
    }
    apply_overrides(&a.opts);
    if a.no_auto_match {
        apply_no_auto_match();
    }
    let t0 = Instant::now();
    let t0_unix_ms = unix_ms();
    let tap = Arc::new(Tap::new(t0));
    view_log::set_tap(tap.clone());
    let netem = match load_trace(a) {
        Ok(Some(tr)) => {
            let head = netem_head(a, &tr);
            let buffer_ms = a.buffer_ms.unwrap_or(tr.buffer_ms.round() as u32);
            shim::install(
                shim::ShimCfg {
                    trace: tr,
                    seed: a.seed,
                    cap: a.cap,
                    buffer_ms,
                    offset_us: a.offset_s * 1_000_000,
                },
                t0,
            );
            Some(head)
        }
        Ok(None) => None,
        Err(e) => {
            eprintln!("rustdesk-agent view: {e}");
            write(head_record(a, t0_unix_ms, "?", None));
            write(end_record("trace", EXIT_TRACE, None, None, 0, 0, &e));
            return EXIT_TRACE;
        }
    };
    shim::set_harness_tap(true);
    let latency_log = LocalConfig::get_option("enable-latency-log");
    let latency_log = if latency_log == "Y" { "Y" } else { "N" };
    // The Dell's vblank grid (`present_vb`): the panel's vblank wait (or DWM as a fallback).
    let dwm0 = sample_vblank(t0);
    let vb_source = start_vblank_sampler(tap.clone());
    let frames_name = format!("{}.frames.csv", a.tag);
    let frames = frames_file(&out.join(&frames_name));
    let mut head = head_record(a, t0_unix_ms, latency_log, netem);
    head["present_vb"] = present_vb_head(vb_source, dwm0);
    head["frames_file"] = json!(frames.as_ref().map(|_| frames_name.clone()));
    head["frames_schema"] = json!("rframe-1");
    head["frames_header"] = json!(FRAMES_HEADER);
    let frames = Arc::new(Mutex::new(frames));
    write(head);
    if latency_log != "Y" {
        log::warn!("view: enable-latency-log is not Y on this viewer: no LATENCY client summaries; rrun marks the run invalid");
        eprintln!("rustdesk-agent view: warning: enable-latency-log is not Y (g2g and latency entries missing; the run will be invalid)");
    }
    let peer_cfg = PeerConfig::load(&a.peer);
    if peer_cfg.password.is_empty() {
        let msg = "no saved password for this peer: save the password once in the RustDesk viewer";
        eprintln!("rustdesk-agent view: {msg}");
        write(end_record("auth", EXIT_AUTH, None, None, 0, 0, msg));
        return EXIT_AUTH;
    }
    // `--input-probe`: refused when this peer's saved view-only option is on (read only).
    if a.probe.is_some() && peer_cfg.view_only.v {
        let msg = "--input-probe refused: this peer's saved view-only option is on (no input would reach the host)";
        eprintln!("rustdesk-agent view: {msg}");
        write(end_record("probe_refused", EXIT_PROBE, None, None, 0, 0, msg));
        return EXIT_PROBE;
    }
    let probe: Option<Arc<Probe>> = a.probe.as_ref().map(|_| Arc::new(Probe::new()));
    let probe_stop: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let probe_end: Arc<Mutex<Option<Value>>> = Arc::new(Mutex::new(None));
    let mut probe_thread: Option<std::thread::JoinHandle<()>> = None;
    let mut probe_started = false;
    // Watchdog: dur + 60 s after the start, whatever happens.
    {
        let (jl, tap, frames) = (jl.clone(), tap.clone(), frames.clone());
        let (out, tag) = (out.to_path_buf(), a.tag.clone());
        let limit = Duration::from_secs(a.dur_s) + WATCHDOG_EXTRA;
        let _ = std::thread::Builder::new()
            .name("view-watchdog".to_owned())
            .spawn(move || {
                std::thread::sleep(limit);
                tap.end_now();
                // The pending per-frame rows, unless a writer is stuck (never wait here).
                let (rows, _) = tap.take_frames();
                if let Ok(mut f) = frames.try_lock() {
                    if let Some(w) = f.as_mut() {
                        for r in &rows {
                            let _ = writeln!(w, "{}", r.csv());
                        }
                        let _ = w.flush();
                    }
                }
                if let Ok(mut j) = jl.lock() {
                    j.write(&end_record("watchdog", EXIT_WATCHDOG, tap.final_gap_ms(), tap.end_ms(), 0, tap.frames_total(), "dur + 60 s"));
                }
                view_log::flush();
                mark_done(&out, &tag, EXIT_WATCHDOG);
                std::process::exit(EXIT_WATCHDOG);
            });
    }
    let dur = Duration::from_secs(a.dur_s);
    let mut reconnects = 0usize;
    // The measured run ends at `dur` (or when it ends early) BEFORE the session is torn down:
    // `tap.end_at` / `end_now` is called first, so the close time is never a trailing gap.
    let finish = |reason: &str, code: i32, reconnects: usize, detail: &str| {
        tap.end_now();
        let mut v = end_record(reason, code, tap.final_gap_ms(), tap.end_ms(), reconnects, tap.frames_total(), detail);
        // Per-frame rows after the last window (an exit without a final window).
        v["frames_tail"] = write_frames(&tap, &frames);
        v["first_frame_ms"] = json!(tap
            .first_frame()
            .map(|f| (f.saturating_duration_since(t0).as_micros() as f64 / 100.0).round() / 10.0));
        if let Some(p) = probe_end.lock().ok().and_then(|g| g.clone()) {
            v["input_probe"] = p;
        }
        if let Ok(mut j) = jl.lock() {
            j.write(&v);
        }
        code
    };
    let mut next_win = t0 + WINDOW;
    let mut win_n = 0u64;
    let flush_window = |win_n: &mut u64| {
        *win_n += 1;
        let mut v = tap.snapshot((*win_n * WINDOW.as_secs()) as f64, shim_json(shim::take_stats()));
        v["frames"] = write_frames(&tap, &frames);
        if let Ok(mut j) = jl.lock() {
            j.write(&v);
        }
        // The .log is buffered: flush it with every window, so a hard stop loses at most 5 s.
        view_log::flush();
    };
    // b32 follow test: the next scripted action (a.actions is sorted), and view's own session
    // count (a new Session after a failure: its auto-match runs again, as for a new viewer).
    let mut next_action = 0usize;
    let mut session_n = 0usize;
    let write_action = |i: usize, act: &Action, sent: Value, session_n: usize, round: usize| {
        let due = tap.first_frame().map(|f| {
            let d = f.saturating_duration_since(t0) + Duration::from_millis(act.at_ms);
            (d.as_micros() as f64 / 100.0).round() / 10.0
        });
        let t_ms = (t0.elapsed().as_micros() as f64 / 100.0).round() / 10.0;
        let rec = action_record(i, act, due, t_ms, unix_ms(), sent, &a.peer, session_n, round);
        log::info!("VFOLLOW view action {rec}");
        if let Ok(mut j) = jl.lock() {
            j.write(&rec);
        }
    };
    'sessions: loop {
        session_n += 1;
        tap.conn_event(if reconnects == 0 { "connect" } else { "reconnect" }, &a.peer);
        let live = match start_session(&a.peer, &tap, probe.as_ref()) {
            Ok(l) => l,
            Err(e) => return finish("connect", EXIT_CONNECT, reconnects, &e),
        };
        // Connected?
        let connected = live.handler.wait_connected(CONNECT_FOR);
        if let Err(e) = connected {
            let auth = tap.auth_failed() || e.contains("authentication") || e.to_lowercase().contains("password");
            let retry = !auth && reconnects < RECONNECTS && !a.no_reconnect && t0.elapsed() + BACKOFF < dur;
            if !retry {
                tap.end_now();
            }
            close_session(live);
            if auth {
                eprintln!("rustdesk-agent view: login failed: {e}");
                return finish("auth", EXIT_AUTH, reconnects, &e);
            }
            if retry {
                reconnects += 1;
                std::thread::sleep(BACKOFF);
                continue 'sessions;
            }
            eprintln!("rustdesk-agent view: connect failed: {e}");
            return finish(if reconnects == 0 { "connect" } else { "early" }, if reconnects == 0 { EXIT_CONNECT } else { EXIT_EARLY }, reconnects, &e);
        }
        tap.conn_event("ready", "");
        {
            // The caps version this session advertised (it depends on the host address).
            let host_ip = live.session.lc.read().map(|l| l.udp_video_host).unwrap_or(None);
            let v = crate::udp_video::viewer::advertised_version(ConnType::DEFAULT_CONN, host_ip);
            tap.conn_event("caps_version", &format!("{v} udp_video_host={}", host_ip.map_or("-".to_owned(), |ip| ip.to_string())));
        }
        // `--input-probe`: once per run (a later session never restarts it), after the first video
        // frame + probe_start_ms; the runner itself gates every move on the decoded page.
        if let (Some(p), Some(pa)) = (probe.as_ref(), a.probe.as_ref()) {
            if !probe_started {
                probe_started = true;
                let (p, sess, stop, endv, jl, tap) =
                    (p.clone(), live.session.clone(), probe_stop.clone(), probe_end.clone(), jl.clone(), tap.clone());
                let cfg = view_probe::ProbeCfg::new(pa.n, pa.seed, pa.delay_arm);
                let start_after = Duration::from_millis(pa.start_ms);
                probe_thread = std::thread::Builder::new()
                    .name("view-probe".to_owned())
                    .spawn(move || {
                        loop {
                            if let Some(why) = stop.lock().ok().and_then(|g| g.clone()) {
                                let v = view_probe::end_unstarted(&format!("stopped:{why}"));
                                if let Ok(mut j) = jl.lock() {
                                    j.write(&v);
                                }
                                if let Ok(mut e) = endv.lock() {
                                    *e = Some(v);
                                }
                                return;
                            }
                            if tap.first_frame().map_or(false, |f| Instant::now() >= f + start_after) {
                                break;
                            }
                            std::thread::sleep(Duration::from_millis(20));
                        }
                        let display = sess
                            .lc
                            .read()
                            .ok()
                            .and_then(|lc| lc.peer_info.as_ref().map(|pi| pi.current_display.max(0) as usize));
                        p.set_display(display);
                        let mut io = SessionProbeIo { session: sess, stop, jl };
                        let v = view_probe::run_probe(&p, &cfg, t0, &mut io);
                        log::info!("ILAG probe end {v}");
                        if let Ok(mut e) = endv.lock() {
                            *e = Some(v);
                        }
                    })
                    .ok();
            }
        }
        let ready_at = Instant::now();
        let mut errors0 = session_errors(&live.handler);
        let frames0 = tap.frames_total();
        let mut refreshed = false;
        // A scripted reconnect round in flight: (since, reconnect_count it started).
        let mut round_wait: Option<(Instant, usize)> = None;
        loop {
            // Wake at `dur` itself (and at the next scripted action), not up to one tick after.
            let now0 = Instant::now();
            let to_end = (t0 + dur).saturating_duration_since(now0);
            let to_action = match (tap.first_frame(), a.actions.get(next_action)) {
                (Some(f), Some(x)) => (f + Duration::from_millis(x.at_ms)).saturating_duration_since(now0),
                _ => TICK,
            };
            std::thread::sleep(TICK.min(to_end).min(to_action).max(Duration::from_millis(1)));
            let now = Instant::now();
            if now.saturating_duration_since(t0) >= dur {
                // End the measurement at dur exactly, then tear down.
                tap.end_at(dur.as_micros() as u64);
                stop_probe(&probe_stop, &mut probe_thread, "dur");
                close_session(live);
                while next_win <= t0 + dur {
                    flush_window(&mut win_n);
                    next_win += WINDOW;
                }
                if win_n * WINDOW.as_secs() < a.dur_s {
                    flush_window(&mut win_n);
                }
                return finish("dur", EXIT_OK, reconnects, "");
            }
            while now >= next_win {
                flush_window(&mut win_n);
                next_win += WINDOW;
            }
            // A scripted reconnect round is in once its PeerInfo came (handle_peer_info, after
            // the auto-match decision); errors of the closed round no longer count.
            if let Some((since, n)) = round_wait {
                let pi = live.handler.state.m.lock().map(|g| g.peer_info).unwrap_or(false);
                if pi {
                    round_wait = None;
                    errors0 = session_errors(&live.handler);
                    tap.conn_event("round_ready", &format!("round {n} after {} ms", since.elapsed().as_millis()));
                } else if since.elapsed() >= CONNECT_FOR {
                    round_wait = None;
                    tap.conn_event("round_failed", &format!("round {n}: no PeerInfo in {} s", CONNECT_FOR.as_secs()));
                    errors0 = 0; // ends the session below: a failed round is a failed session
                    if let Ok(mut g) = live.handler.state.m.lock() {
                        if g.errors.is_empty() {
                            g.errors.push(format!("scripted reconnect round {n}: no PeerInfo in {} s", CONNECT_FOR.as_secs()));
                        }
                    }
                }
            }
            // Scripted actions due now (offsets from the first video frame). fps / resolution
            // actions wait while a scripted reconnect round is not in yet.
            if let Some(ff) = tap.first_frame() {
                while let Some(act) = a.actions.get(next_action) {
                    if now < ff + Duration::from_millis(act.at_ms) {
                        break;
                    }
                    if round_wait.is_some() && act.kind != ActionKind::Reconnect {
                        break;
                    }
                    let round = live.session.reconnect_count.load(Ordering::SeqCst);
                    let sent = match &act.kind {
                        ActionKind::Fps(fps) => send_fps(&live.session, *fps),
                        ActionKind::Res { w, h, hz } => send_res(&live.session, *w, *h, *hz),
                        ActionKind::Reconnect => {
                            if round_wait.is_some() {
                                json!({"ok": false, "why": "a scripted reconnect round is still in flight"})
                            } else {
                                if let Ok(mut g) = live.handler.state.m.lock() {
                                    g.peer_info = false;
                                }
                                live.session.reconnect(false);
                                let after = live.session.reconnect_count.load(Ordering::SeqCst);
                                if after > round {
                                    round_wait = Some((Instant::now(), after));
                                    tap.conn_event("round_reconnect", &format!("round {after} (scripted)"));
                                    json!({"ok": true, "msg": "Session::reconnect(false)", "round_before": round, "round_after": after})
                                } else {
                                    if let Ok(mut g) = live.handler.state.m.lock() {
                                        g.peer_info = true;
                                    }
                                    json!({"ok": false, "why": "Session::reconnect did nothing (the round was still connecting)"})
                                }
                            }
                        }
                    };
                    write_action(next_action, act, sent, session_n, round);
                    next_action += 1;
                }
            }
            let no_frame = tap.frames_total() == frames0;
            if no_frame && !refreshed && now.saturating_duration_since(ready_at) >= REFRESH_AFTER {
                refreshed = true;
                tap.conn_event("refresh_video", "no frame 8 s after ready");
                live.session.refresh_video(0);
            }
            if no_frame && now.saturating_duration_since(ready_at) >= NO_VIDEO_AFTER {
                tap.end_now();
                stop_probe(&probe_stop, &mut probe_thread, "nofirstframe");
                close_session(live);
                flush_window(&mut win_n);
                return finish("nofirstframe", EXIT_NO_VIDEO, reconnects, "no video 20 s after ready");
            }
            // While a scripted reconnect round is coming in, only its thread ending (or the
            // round timing out above) ends the session.
            let ended = io_finished(&live.session)
                || is_failed(&live.handler).is_some()
                || (round_wait.is_none() && session_errors(&live.handler) > errors0);
            if ended {
                let why = live.handler.first_error().or_else(|| tap.error()).unwrap_or_else(|| "session ended".to_owned());
                tap.conn_event("ended", &why);
                if a.no_reconnect || reconnects >= RECONNECTS {
                    tap.end_now();
                }
                stop_probe(&probe_stop, &mut probe_thread, "session_ended");
                close_session(live);
                if a.no_reconnect || reconnects >= RECONNECTS {
                    flush_window(&mut win_n);
                    return finish("early", EXIT_EARLY, reconnects, &why);
                }
                reconnects += 1;
                std::thread::sleep(BACKOFF);
                continue 'sessions;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn b30_tierr_view_cli_parse() {
        let a = parse_args(&s(&["--peer", "240968548", "--dur", "300", "--opt", "udp-video-sim-wan=Y", "--netem", "mobile-good.s4", "--seed", "5", "--offset", "280", "--tag", "r1.mg-p1_A", "--out", "C:\\x"])).unwrap();
        assert_eq!(a.peer, "240968548");
        assert_eq!(a.dur_s, 300);
        assert_eq!(a.opts, vec![("udp-video-sim-wan".to_owned(), "Y".to_owned())]);
        assert_eq!(a.netem.as_deref(), Some("mobile-good.s4"));
        assert_eq!((a.seed, a.offset_s, a.cap), (5, 280, 1.0));
        assert_eq!(a.tag, "r1.mg-p1_A");
        assert!(!a.check && !a.no_reconnect);
        // defaults
        let a = parse_args(&s(&["--peer", "1", "--dur", "10", "--no-reconnect"])).unwrap();
        assert!(a.tag.starts_with("view-") && valid_tag(&a.tag));
        assert!(a.no_reconnect && a.netem.is_none());
        // --force-relay is refused: the client core would store force-always-relay=Y.
        assert!(parse_args(&s(&["--peer", "1", "--dur", "10", "--force-relay"])).unwrap_err().contains("force-always-relay"));
        // --check needs no peer
        assert!(parse_args(&s(&["--check", "--netem", "mobile-good.s4"])).unwrap().check);
        // invalid cases
        for bad in [
            vec!["--dur", "300"],                                       // no peer
            vec!["--peer", "1"],                                        // no dur
            vec!["--peer", "1", "--dur", "9"],                          // dur bounds
            vec!["--peer", "1", "--dur", "901"],
            vec!["--peer", "1", "--dur", "x"],
            vec!["--peer", "1", "--dur", "60", "--opt", "enable-latency-log=Y"], // not allowed
            vec!["--peer", "1", "--dur", "60", "--opt", "custom-rendezvous-server=x"],
            vec!["--peer", "1", "--dur", "60", "--opt", "udp-video-sim-wan"],      // no =
            vec!["--peer", "1", "--dur", "60", "--opt", "udp-video-=Y"],
            vec!["--peer", "1", "--dur", "60", "--opt", "UDP-VIDEO-X=Y"],
            vec!["--peer", "1", "--dur", "60", "--tag", "a b"],
            vec!["--peer", "1", "--dur", "60", "--tag", "a/b"],
            vec!["--peer", "1", "--dur", "60", "--tag", &"x".repeat(65)],
            vec!["--peer", "1", "--dur", "60", "--cap", "0.01", "--netem", "m.s1"],
            vec!["--peer", "1", "--dur", "60", "--seed", "3"],          // needs --netem
            vec!["--peer", "1", "--dur", "60", "--netem", "..\\x"],
            vec!["--peer", "1", "--dur", "60", "--bogus"],
            vec!["--peer", "1", "--dur", "60", "--tag"],                 // missing value
            vec!["--peer", "1", "--dur", "--tag"],
        ] {
            let args: Vec<String> = bad.iter().map(|x| x.to_string()).collect();
            assert!(parse_args(&args).is_err(), "should fail: {bad:?}");
        }
        assert!(opt_key_allowed("enable-udp-video"));
        assert!(opt_key_allowed("enable-udp-video-wan"));
        assert!(opt_key_allowed("enable-video-feedback"));
        assert!(opt_key_allowed("udp-video-viewer-flags"));
        assert!(!opt_key_allowed("enable-latency-log"));
        // a usage error is exit 2 (no output dir is touched before parsing)
        assert_eq!(main(&s(&["--peer", "1", "--dur", "5"])), EXIT_USAGE);
    }

    #[test]
    fn b30_tierr_view_jsonl_roundtrip() {
        let dir = std::env::temp_dir().join(format!("tierr-jsonl-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("t.jsonl");
        let _ = std::fs::remove_file(&p);
        let a = parse_args(&s(&["--peer", "240968548", "--dur", "60", "--opt", "udp-video-sim-wan=Y", "--tag", "rt"])).unwrap();
        let head = head_record(&a, 1234, "Y", Some(json!({"stem": "mobile-good.s4", "seed": 4})));
        let tap = Tap::new(Instant::now());
        tap.on_present(0);
        let win = tap.snapshot(5.0, Some(json!({"fwd": {"rx": 1, "drop": 0, "tx": 1}})));
        let end = end_record("dur", 0, Some(12.5), Some(60_000.0), 0, 1, "");
        {
            let mut j = Jsonl::create(&p).unwrap();
            j.write(&head);
            j.write(&win);
            j.write(&end);
            j.write(&end_record("watchdog", 9, None, None, 0, 0, "")); // ignored after the end
        }
        let text = std::fs::read_to_string(&p).unwrap();
        let recs: Vec<Value> = text.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(recs.len(), 3);
        assert_eq!(recs[0], head);
        assert_eq!(recs[1], win);
        assert_eq!(recs[2], end);
        assert_eq!(recs[0]["schema"], "rview-1");
        assert_eq!(recs[0]["opts"]["udp-video-sim-wan"], "Y");
        assert_eq!(recs[0]["latency_log"], "Y");
        assert_eq!(recs[1]["present"]["releases"], 1);
        assert_eq!(recs[2]["reason"], "dur");
        assert_eq!(recs[2]["final_gap_end_ms"], 60_000.0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The end signal the harness polls for: `<tag>.done` with the exit code, written last; the
    /// pid file is gone afterwards.
    #[test]
    fn b30_tierr_view_done_file() {
        let dir = std::env::temp_dir().join(format!("tierr-done-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let out = dir.to_string_lossy().to_string();
        assert_eq!(main_with(&s(&["--check", "--tag", "donetest", "--out", &out]), false), EXIT_OK);
        let done: Value = serde_json::from_str(&std::fs::read_to_string(dir.join("donetest.done")).unwrap()).unwrap();
        assert_eq!(done["exit"], 0);
        assert_eq!(done["tag"], "donetest");
        assert!(!dir.join("donetest.pid").exists());
        // A failing exit writes it too (missing trace: exit 6).
        assert_eq!(
            main_with(&s(&["--check", "--netem", "no-such.s4", "--trace-dir", &out, "--tag", "donetrace", "--out", &out]), false),
            EXIT_TRACE
        );
        let done: Value = serde_json::from_str(&std::fs::read_to_string(dir.join("donetrace.done")).unwrap()).unwrap();
        assert_eq!(done["exit"], EXIT_TRACE);
        assert!(!dir.join("donetrace.pid").exists());
        // mark_done alone (the watchdog's path).
        std::fs::write(dir.join("wd.pid"), "1").unwrap();
        mark_done(&dir, "wd", EXIT_WATCHDOG);
        assert!(!dir.join("wd.pid").exists());
        assert!(std::fs::read_to_string(dir.join("wd.done")).unwrap().contains("\"exit\":9"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn b30_tierr_view_override_only() {
        let key = "udp-video-sim-wan";
        let before_local = LocalConfig::get_option(key);
        let before_host = hbb_common::config::Config::get_option(key);
        apply_overrides(&[(key.to_owned(), "Y".to_owned())]);
        assert_eq!(opt::get_local(key), "Y");
        assert!(opt::sim_wan_local());
        // Nothing was written: the stored options are unchanged, and the host side is untouched.
        assert_eq!(LocalConfig::get_option(key), before_local);
        assert_eq!(hbb_common::config::Config::get_option(key), before_host);
        assert!(!opt::sim_wan() || before_host == "Y");
        // With the override a LAN host gets the caps version (8) where internet lanes are allowed.
        let lan = Some(std::net::IpAddr::V4(std::net::Ipv4Addr::new(192, 168, 0, 10)));
        let v = crate::udp_video::viewer::advertised_version(ConnType::DEFAULT_CONN, lan);
        if crate::client::VIEWER_LATENCY_DEFAULTS
            && crate::udp_video::viewer::enabled()
            && crate::udp_video::viewer::wan_allowed()
        {
            assert_eq!(v, crate::udp_video::caps::VIEWER_CAPS_VERSION);
            assert_eq!(v, 8);
        } else {
            println!("advertised_version {v}: this machine's own config disables the lane (not checked)");
        }
        opt::clear_local_override(key);
        assert_eq!(opt::get_local(key), before_local);
    }

    /// `--opt enable-video-feedback=N|Y` reaches the per-frame feedback switch
    /// (video_feedback::viewer::enabled reads opt::get_local); without an override it reads the
    /// stored option exactly as before, and nothing is written.
    #[test]
    fn b30_tierr_view_feedback_override() {
        let key = "enable-video-feedback";
        assert!(opt_key_allowed(key));
        let v = crate::video_feedback::VERSION;
        let stored = LocalConfig::get_option(key);
        let base = crate::client::VIEWER_LATENCY_DEFAULTS && stored != "N";
        assert_eq!(crate::video_feedback::viewer::enabled(v), base);
        assert!(!crate::video_feedback::viewer::enabled(v.saturating_sub(1)) || v == 0);
        apply_overrides(&[(key.to_owned(), "N".to_owned())]);
        assert!(!crate::video_feedback::viewer::enabled(v));
        apply_overrides(&[(key.to_owned(), "Y".to_owned())]);
        assert_eq!(crate::video_feedback::viewer::enabled(v), crate::client::VIEWER_LATENCY_DEFAULTS);
        assert_eq!(LocalConfig::get_option(key), stored);
        opt::clear_local_override(key);
        assert_eq!(crate::video_feedback::viewer::enabled(v), base);
    }

    /// A source scan of view.rs / view_metrics.rs / view_log.rs only. It cannot see what the
    /// client core does inside a session (it is not a runtime check): the login's PeerConfig
    /// store and the hwcodec config write (RustDesk_hwcodec.toml through client.rs
    /// get_hwcodec_config, see the file header) happen there and are not covered by this test.
    #[test]
    fn b30_tierr_view_no_config_writes() {
        for (name, src) in [
            ("view.rs", include_str!("view.rs")),
            ("view_metrics.rs", include_str!("view_metrics.rs")),
            ("view_log.rs", include_str!("view_log.rs")),
        ] {
            // Only the code part: this test's own needles are spelled split.
            let code = src.split("#[cfg(test)]").next().unwrap();
            for needle in [
                concat!("set_", "option("),
                concat!("toggle_", "option("),
                concat!(".st", "ore(&"),
                concat!("Config::", "set"),
                concat!("init_", "log("),
            ] {
                assert!(!code.contains(needle), "{name} contains {needle}");
            }
        }
    }

    // ------------------------------------------------------------------------------------------
    // b32 virtual display follow test (harness vfollow.py): scripted actions, --no-auto-match.
    // ------------------------------------------------------------------------------------------

    fn vargs(extra: &[&str]) -> Vec<String> {
        let mut v = s(&["--peer", "240968548", "--dur", "60"]);
        v.extend(extra.iter().map(|x| x.to_string()));
        v
    }

    #[test]
    fn b32vf_view_cli_actions() {
        let a = parse_args(&vargs(&[
            "--fps-at", "44000:60", "--fps-at", "8000:90", "--fps-at", "20000:120",
            "--fps-at", "32000:72", "--res-at", "5000:2560x1440@120", "--res-at", "5000:1920x1080",
            "--reconnect-at", "30000", "--no-auto-match",
        ]))
        .unwrap();
        assert!(a.no_auto_match);
        let kinds: Vec<(u64, ActionKind)> = a.actions.iter().map(|x| (x.at_ms, x.kind.clone())).collect();
        assert_eq!(
            kinds,
            vec![
                // sorted by offset; equal offsets keep the command-line order
                (5000, ActionKind::Res { w: 2560, h: 1440, hz: Some(120) }),
                (5000, ActionKind::Res { w: 1920, h: 1080, hz: None }),
                (8000, ActionKind::Fps(90)),
                (20000, ActionKind::Fps(120)),
                (30000, ActionKind::Reconnect),
                (32000, ActionKind::Fps(72)),
                (44000, ActionKind::Fps(60)),
            ]
        );
        // bounds that are allowed
        for ok in [["--fps-at", "0:1"], ["--fps-at", "59999:240"], ["--res-at", "1:320x200@1"], ["--res-at", "2:7680x4320"]] {
            assert!(parse_args(&vargs(&ok)).is_ok(), "{ok:?}");
        }
        // exactly MAX_ACTIONS
        let mut v = vargs(&[]);
        for i in 0..MAX_ACTIONS {
            v.push("--fps-at".into());
            v.push(format!("{}:60", i * 100));
        }
        assert_eq!(parse_args(&v).unwrap().actions.len(), MAX_ACTIONS);
        // no actions: as before
        let a = parse_args(&vargs(&[])).unwrap();
        assert!(a.actions.is_empty() && !a.no_auto_match);
    }

    #[test]
    fn b32vf_view_cli_refusals() {
        for bad in [
            &["--fps-at", "8000:0"][..],
            &["--fps-at", "8000:241"],
            &["--fps-at", "8000:-1"],
            &["--fps-at", "8000:+90"],
            &["--fps-at", "8000:9 0"],
            &["--fps-at", "8000"],
            &["--fps-at", ":90"],
            &["--fps-at", "-5:90"],
            &["--fps-at", "+5:90"],
            &["--fps-at", "x:90"],
            &["--fps-at", "60000:90"], // == dur: not within the run
            &["--fps-at", "99999999:90"],
            &["--fps-at"],
            &["--res-at", "1000:1920x1080@0"],
            &["--res-at", "1000:1920x1080@241"],
            &["--res-at", "1000:1920*1080"],
            &["--res-at", "1000:100x1080"],
            &["--res-at", "1000:1920x99999"],
            &["--res-at", "1000:1920x1080@"],
            &["--res-at", "1000"],
            &["--res-at", "60000:1920x1080"],
            &["--reconnect-at", "60000"],
            &["--reconnect-at", "a"],
            &["--reconnect-at", ""],
        ] {
            assert!(parse_args(&vargs(bad)).is_err(), "should fail: {bad:?}");
        }
        // more than MAX_ACTIONS
        let mut v = vargs(&[]);
        for i in 0..=MAX_ACTIONS {
            v.push("--fps-at".into());
            v.push(format!("{}:60", i * 100));
        }
        assert!(parse_args(&v).unwrap_err().contains("at most 32"));
        // actions need a session
        assert!(parse_args(&s(&["--check", "--fps-at", "1000:60"])).unwrap_err().contains("not --check"));
        // the error names the offset and dur
        assert!(parse_args(&vargs(&["--fps-at", "61000:60"])).unwrap_err().contains("not within --dur 60 s"));
        // a usage error is exit 2
        assert_eq!(main(&vargs(&["--fps-at", "1000:0"])), EXIT_USAGE);
    }

    /// The exact view arguments harness vfollow.py plans (S0..S5) parse here.
    #[test]
    fn b32vf_view_harness_lines() {
        let lines: [&[&str]; 7] = [
            &["--peer", "240968548", "--dur", "20"],                                                    // S1
            &["--peer", "240968548", "--dur", "60", "--fps-at", "8000:90", "--fps-at", "20000:120", "--fps-at", "32000:72", "--fps-at", "44000:60"], // S2
            &["--peer", "240968548", "--dur", "40", "--fps-at", "8000:90", "--fps-at", "26000:72"],       // S3 A
            &["--peer", "240968548", "--dur", "40", "--fps-at", "16000:120"],                            // S3 B
            &["--peer", "240968548", "--dur", "45", "--fps-at", "8000:90", "--reconnect-at", "16000"],   // S4
            &["--peer", "240968548", "--dur", "30", "--fps-at", "8000:90", "--fps-at", "8300:120", "--fps-at", "8600:144"], // S5
            &["--peer", "240968548", "--dur", "20", "--fps-at", "6000:60"],                              // S0
        ];
        let n = [0usize, 4, 2, 1, 2, 3, 1];
        for (l, n) in lines.iter().zip(n) {
            let mut v = s(l);
            v.extend(s(&["--tag", "vf.S.A", "--out", "C:\\x"]));
            let a = parse_args(&v).unwrap();
            assert_eq!(a.actions.len(), n, "{l:?}");
        }
    }

    /// The action record (vfaction-1) and the head record's action fields.
    #[test]
    fn b32vf_view_action_record() {
        let act = parse_fps_at("8000:90").unwrap();
        let r = action_record(2, &act, Some(9123.4), 9125.0, 1_764_806_000_123, fps_sent(90), "240968548", 1, 0);
        assert_eq!(r["k"], "action");
        assert_eq!(r["i"], 2);
        assert_eq!(r["kind"], "fps");
        assert_eq!(r["fps"], 90);
        assert_eq!(r["at_ms"], 8000);
        assert_eq!(r["due_ms"], 9123.4);
        assert_eq!(r["t_ms"], 9125.0);
        assert_eq!(r["t_unix_ms"], 1_764_806_000_123u64);
        assert_eq!(r["sent"]["custom_fps"], 90);
        assert_eq!(r["sent"]["saved"], false);
        assert_eq!(r["sent"]["ok"], true);
        assert_eq!(r["peer"], "240968548");
        assert!(r["conn_id"].is_null());
        assert!(r["conn_id_note"].as_str().unwrap().contains("Connection opened"));
        assert_eq!((r["session"].clone(), r["round"].clone()), (json!(1), json!(0)));
        let res = action_json(&parse_res_at("5000:2560x1440@120").unwrap());
        assert_eq!(res, json!({"at_ms": 5000, "kind": "res", "width": 2560, "height": 1440, "refresh_hz": 120}));
        let res = action_json(&parse_res_at("5000:2560x1440").unwrap());
        assert!(res["refresh_hz"].is_null());
        assert_eq!(action_json(&parse_reconnect_at("16000").unwrap()), json!({"at_ms": 16000, "kind": "reconnect"}));
        // The message sent for a resolution action: refresh_hz only when given.
        let m = res_message(true, 0, 2560, 1440, Some(120));
        let r = m.misc().change_display_resolution().resolution.as_ref().unwrap();
        assert_eq!((r.width, r.height, r.refresh_hz, r.auto_match), (2560, 1440, 120, false));
        let m = res_message(true, 1, 1920, 1080, None);
        assert_eq!(m.misc().change_display_resolution().display, 1);
        assert_eq!(m.misc().change_display_resolution().resolution.as_ref().unwrap().refresh_hz, 0);
        let m = res_message(false, 0, 1920, 1080, None);
        assert_eq!(m.misc().change_resolution().width, 1920);
        // head record and a JSONL round trip
        let a = parse_args(&vargs(&["--fps-at", "8000:90", "--no-auto-match", "--tag", "vfr"])).unwrap();
        let head = head_record(&a, 1234, "Y", None);
        assert_eq!(head["schema"], "rview-1");
        assert_eq!(head["action_schema"], "vfaction-1");
        assert_eq!(head["action_base"], "first_frame");
        assert_eq!(head["auto_match"], "off");
        assert_eq!(head["actions"], json!([{"at_ms": 8000, "kind": "fps", "fps": 90}]));
        let dir = std::env::temp_dir().join(format!("b32vf-jsonl-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("t.jsonl");
        let _ = std::fs::remove_file(&p);
        let rec = action_record(0, &act, None, 1.0, 2, json!({"ok": false, "why": "x"}), "1", 1, 0);
        {
            let mut j = Jsonl::create(&p).unwrap();
            j.write(&head);
            j.write(&rec);
            j.write(&end_record("dur", 0, None, None, 0, 0, ""));
        }
        let recs: Vec<Value> = std::fs::read_to_string(&p).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(recs.len(), 3);
        assert_eq!(recs[0], head);
        assert_eq!(recs[1], rec);
        assert_eq!(recs[2]["k"], "end");
        assert!(recs[1]["due_ms"].is_null());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `--no-auto-match` reaches what try_auto_match_local_display reads (LocalConfig::get_option
    /// of OPTION_AUTO_MATCH_LOCAL_DISPLAY), and `--opt`'s opt::set_local_override does not.
    #[test]
    fn b32vf_view_no_auto_match_override() {
        // The product reads the option through LocalConfig::get_option (source of b32).
        let ui = include_str!("../ui_session_interface.rs");
        let f = ui.split("fn try_auto_match_local_display").nth(1).expect("try_auto_match_local_display");
        let body = &f[..f.find("\n    }\n").unwrap_or(f.len())];
        assert!(body.contains("LocalConfig::get_option(base::config::keys::OPTION_AUTO_MATCH_LOCAL_DISPLAY) == \"N\""));
        assert_eq!(AUTO_MATCH_KEY, "auto-match-local-display");
        let before = LocalConfig::get_option(AUTO_MATCH_KEY);
        let had = hbb_common::config::OVERWRITE_LOCAL_SETTINGS.read().unwrap().get(AUTO_MATCH_KEY).cloned();
        // opt's override is not seen by LocalConfig::get_option: why --no-auto-match exists.
        opt::set_local_override(AUTO_MATCH_KEY, "N");
        assert_eq!(opt::get_local(AUTO_MATCH_KEY), "N");
        assert_eq!(LocalConfig::get_option(AUTO_MATCH_KEY), before);
        opt::clear_local_override(AUTO_MATCH_KEY);
        // The process-local overwrite is.
        apply_no_auto_match();
        assert_eq!(LocalConfig::get_option(AUTO_MATCH_KEY), "N");
        assert_eq!(opt::get_local(AUTO_MATCH_KEY), "N");
        // back to the stored value (nothing was stored)
        {
            let mut m = hbb_common::config::OVERWRITE_LOCAL_SETTINGS.write().unwrap();
            match had {
                Some(v) => m.insert(AUTO_MATCH_KEY.to_owned(), v),
                None => m.remove(AUTO_MATCH_KEY),
            };
        }
        assert_eq!(LocalConfig::get_option(AUTO_MATCH_KEY), before);
    }

    /// Source scan of the scripted-action code (view.rs code part): the fps action is the
    /// non-saving set_custom_fps only; no resolution / config store call is made.
    #[test]
    fn b32vf_view_no_config_writes() {
        let code = include_str!("view.rs").split("#[cfg(test)]").next().unwrap();
        let all = code.matches(concat!("set_custom_", "fps(")).count();
        let nosave = code.matches(concat!("set_custom_", "fps(fps, false)")).count();
        assert!(all >= 1 && all == nosave, "set_custom_fps calls {all}, non-saving {nosave}");
        for needle in [
            concat!("set_custom_", "fps(fps, true)"),
            concat!(".change_", "resolution("),
            concat!("set_custom_", "resolution("),
            concat!("save_", "config("),
            concat!("save_custom_", "image_quality("),
            concat!("Local", "Config::set"),
            concat!("Peer", "Config::set"),
        ] {
            assert!(!code.contains(needle), "view.rs contains {needle}");
        }
        // The only write to the override map is the auto-match key.
        assert_eq!(code.matches(concat!("OVERWRITE_LOCAL_", "SETTINGS.write()")).count(), 1);
        assert!(code.contains(concat!("m.insert(AUTO_MATCH_", "KEY.to_owned(), \"N\".to_owned())")));
    }

    // ------------------------------------------------------------------------------------------
    // harness inputlag: --input-probe, --probe-selftest (view_probe.rs).
    // ------------------------------------------------------------------------------------------

    #[test]
    fn ilag_view_cli_probe() {
        let a = parse_args(&vargs(&["--input-probe", "300", "--probe-seed", "17", "--probe-start-ms", "8000", "--probe-delay-arm", "3"])).unwrap();
        assert_eq!(a.probe, Some(ProbeArgs { n: 300, seed: 17, start_ms: 8000, delay_arm: Some(3) }));
        assert_eq!(a.probe_selftest, None);
        // defaults; off without the flag
        let a = parse_args(&vargs(&["--input-probe", "1"])).unwrap();
        assert_eq!(a.probe, Some(ProbeArgs { n: 1, seed: 1, start_ms: PROBE_START_MS, delay_arm: None }));
        assert_eq!(parse_args(&vargs(&[])).unwrap().probe, None);
        assert!(parse_args(&vargs(&["--input-probe", "2000"])).is_ok());
        // with fps actions (no reconnect) it is allowed
        assert!(parse_args(&vargs(&["--input-probe", "10", "--fps-at", "8000:60"])).is_ok());
        for bad in [
            &["--input-probe", "0"][..],
            &["--input-probe", "2001"],
            &["--input-probe", "-5"],
            &["--input-probe", "x"],
            &["--input-probe"],
            &["--input-probe", "10", "--probe-delay-arm", "0"],
            &["--input-probe", "10", "--probe-delay-arm", "5"],
            &["--input-probe", "10", "--probe-start-ms", "600001"],
            &["--input-probe", "10", "--probe-seed", "-1"],
            &["--probe-seed", "3"],                 // needs --input-probe
            &["--probe-delay-arm", "2"],
            &["--probe-start-ms", "100"],
            &["--input-probe", "10", "--reconnect-at", "16000"],
        ] {
            assert!(parse_args(&vargs(bad)).is_err(), "should fail: {bad:?}");
        }
        assert!(parse_args(&s(&["--check", "--input-probe", "10"])).unwrap_err().contains("not --check"));
        assert!(parse_args(&vargs(&["--input-probe", "5", "--reconnect-at", "1000"])).unwrap_err().contains("reconnect"));
        assert_eq!(main(&vargs(&["--input-probe", "0"])), EXIT_USAGE);
        // the self-test: no session
        let a = parse_args(&s(&["--probe-selftest", "30", "--tag", "st"])).unwrap();
        assert_eq!(a.probe_selftest, Some(30.0));
        assert_eq!(a.probe.as_ref().map(|p| p.n), Some(PROBE_SELFTEST_N));
        let a = parse_args(&s(&["--probe-selftest", "0", "--input-probe", "12", "--probe-delay-arm", "2"])).unwrap();
        assert_eq!(a.probe, Some(ProbeArgs { n: 12, seed: 1, start_ms: PROBE_START_MS, delay_arm: Some(2) }));
        for bad in [
            &["--probe-selftest", "501"][..],
            &["--probe-selftest", "-1"],
            &["--probe-selftest", "30", "--check"],
            &["--probe-selftest", "30", "--peer", "1"],
            &["--probe-selftest", "30", "--dur", "60"],
        ] {
            assert!(parse_args(&s(bad)).is_err(), "should fail: {bad:?}");
        }
    }

    /// The exact view arguments harness inputlag.py plans parse here.
    #[test]
    fn ilag_view_harness_lines() {
        for (l, n) in [
            (&["--peer", "240968548", "--dur", "60", "--input-probe", "40", "--probe-seed", "1"][..], 40u32),
            (&["--peer", "240968548", "--dur", "300", "--input-probe", "2000", "--probe-seed", "2"], 2000),
            (&["--peer", "240968548", "--dur", "120", "--input-probe", "2000", "--probe-seed", "5", "--probe-delay-arm", "3"], 2000),
        ] {
            let mut v = s(l);
            v.extend(s(&["--tag", "il.r1", "--out", "C:\\x"]));
            let a = parse_args(&v).unwrap();
            assert_eq!(a.probe.as_ref().map(|p| p.n), Some(n), "{l:?}");
        }
    }

    #[test]
    fn ilag_view_head_record() {
        let a = parse_args(&vargs(&["--input-probe", "50", "--probe-seed", "9", "--probe-delay-arm", "2", "--tag", "ilh"])).unwrap();
        let head = head_record(&a, 1234, "Y", None);
        let ip = &head["input_probe"];
        assert_eq!(ip["n"], 50);
        assert_eq!(ip["seed"], 9);
        assert_eq!(ip["delay_arm"], 2);
        assert_eq!(ip["start_ms"], PROBE_START_MS);
        assert_eq!(ip["layout"], view_probe::LAYOUT);
        assert_eq!(ip["schema"], view_probe::SCHEMA);
        assert_eq!(ip["gap_ms"], json!([250.0, 650.0]));
        assert_eq!(ip["dither_ms"], json!(100.0));
        assert_eq!(ip["timeout_ms"], 1000);
        assert_eq!(ip["view_only"], false);
        let dev = head["deviations"].as_str().unwrap();
        assert!(dev.contains("EXCLUDED") && dev.contains("vsync") && dev.contains("INCLUDED"));
        // without the probe: as before
        let b = parse_args(&vargs(&["--tag", "ilh"])).unwrap();
        let head = head_record(&b, 1234, "Y", None);
        assert!(head["input_probe"].is_null());
        assert!(!head["deviations"].as_str().unwrap().contains("probe"));
    }

    /// The offline self-test through main: exit 0, a verdict, and its records in <tag>.jsonl.
    #[test]
    fn ilag_view_probe_selftest_main() {
        let dir = std::env::temp_dir().join(format!("ilag-selftest-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let out = dir.to_string_lossy().to_string();
        let code = main_with(&s(&["--probe-selftest", "25", "--input-probe", "6", "--tag", "ilst", "--out", &out]), false);
        assert_eq!(code, EXIT_OK);
        let text = std::fs::read_to_string(dir.join("ilst.jsonl")).unwrap();
        let recs: Vec<Value> = text.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(recs[0]["k"], "head");
        assert_eq!(recs[0]["probe_selftest"]["delay_ms"], 25.0);
        assert_eq!(recs.iter().filter(|r| r["k"] == "probe" && r["kind"] == "probe").count(), 6);
        assert_eq!(recs.iter().filter(|r| r["k"] == "probe_end").count(), 1);
        let end = recs.last().unwrap();
        assert_eq!(end["k"], "end");
        assert_eq!(end["selftest"]["ok"], true);
        assert_eq!(end["input_probe"]["n_ok"], 6);
        assert!(dir.join("ilst.done").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Source scan: the view files build no input but the probe's move (view_probe::probe_move,
    /// one MouseEvent literal, mask 0), send no key/clipboard, and write no config.
    #[test]
    fn ilag_view_input_source_scan() {
        let files = [
            ("view.rs", include_str!("view.rs")),
            ("view_probe.rs", include_str!("view_probe.rs")),
            ("view_metrics.rs", include_str!("view_metrics.rs")),
            ("view_log.rs", include_str!("view_log.rs")),
        ];
        for (name, src) in files {
            let code = src.split("#[cfg(test)]").next().unwrap();
            for needle in [
                concat!("MOUSE_TYPE_", "DOWN"),
                concat!("MOUSE_TYPE_", "UP"),
                concat!("MOUSE_TYPE_", "WHEEL"),
                concat!("MOUSE_TYPE_", "TRACKPAD"),
                concat!("MOUSE_TYPE_", "MOVE_RELATIVE"),
                concat!("MOUSE_", "BUTTON_"),
                concat!("send_", "mouse"),
                concat!("input_", "key"),
                concat!("input_", "string"),
                concat!("Key", "Event"),
                concat!("PointerDevice", "Event"),
                concat!("set_", "clipboard"),
                concat!("Touch", "Event"),
                // the config needles of b30_tierr_view_no_config_writes
                concat!("set_", "option("),
                concat!("toggle_", "option("),
                concat!(".st", "ore(&"),
                concat!("Config::", "set"),
                concat!("init_", "log("),
            ] {
                assert!(!code.contains(needle), "{name} contains {needle}");
            }
        }
        let probe = files[1].1.split("#[cfg(test)]").next().unwrap();
        let view = files[0].1.split("#[cfg(test)]").next().unwrap();
        // one MouseEvent literal, in probe_move, mask MOVE; view.rs builds none
        assert_eq!(probe.matches(concat!("MouseEvent", " {")).count(), 1);
        let f = probe.split(concat!("pub fn probe_", "move(")).nth(1).expect("probe_move");
        let body = &f[..f.find("\n}").unwrap()];
        assert!(body.contains(concat!("mask: crate::input::MOUSE_TYPE_", "MOVE,")));
        assert!(body.contains("..Default::default()") && !body.contains("modifiers"));
        assert_eq!(view.matches(concat!("Mouse", "Event")).count(), 0);
        // view.rs sends exactly one probe message, from SessionProbeIo::send_move
        assert_eq!(view.matches(concat!("view_probe::probe_", "move(")).count(), 1);
        assert_eq!(probe.matches(concat!("set_mouse_", "event(")).count(), 1);
    }
}
