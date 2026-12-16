//! The scenario JSON of one run (harness/DESIGN.md 2.3): the fields `trace`, `seed`,
//! `cap_scale`, `lane`, `opts`, `dur_s`, `out_dir`, and (b30, optional) `viewer_opts`. `hrun.py`
//! writes it; harness metadata lives in its job.json, not here.
//!
//! Options: `opts` go into the host map (`opt::set_override`, what `opt::get` reads) and, as
//! before b30, also into the viewer map (`opt::set_local_override`), so a viewer key such as
//! `viewer-playout-tune` keeps working in `opts`. `viewer_opts` go into the viewer map only and
//! win over an `opts` entry of the same key (e.g. `udp-video-viewer-flags`, which the host never
//! reads). Unset everywhere means the product defaults (host flags `ahu`, viewer flags `p`).

use crate::udp_video::opt;
use base::config::keys;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

/// Which lane the host starts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LaneKind {
    /// `UdpVideoHost::start` (LAN path class, LAN window, no WAN pacing).
    Lan,
    /// `UdpVideoHost::start_wan` (internet lane: punch to the candidate, WAN datagram budget,
    /// WAN pacing and window).
    Wan,
    /// `UdpVideoHost::start_fwd` (forwarded lane: an internet lane without punch, the viewer
    /// sends first). The logged mobile sessions ran this one.
    Forwarded,
}

impl LaneKind {
    pub fn parse(s: &str) -> Result<Self, String> {
        match s.trim().to_ascii_lowercase().as_str() {
            "lan" => Ok(LaneKind::Lan),
            "wan" | "internet" => Ok(LaneKind::Wan),
            "forwarded" | "fwd" => Ok(LaneKind::Forwarded),
            o => Err(format!("lane \"{o}\": lan, wan or forwarded")),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            LaneKind::Lan => "lan",
            LaneKind::Wan => "wan",
            LaneKind::Forwarded => "forwarded",
        }
    }

    /// The viewer is on the internet (fast ABR internet rules, `VideoQoS::user_wan`, smooth
    /// playout's "internet" input).
    pub fn internet(self) -> bool {
        self != LaneKind::Lan
    }
}

#[derive(Clone, Debug)]
pub struct Scenario {
    /// Trace path prefix without extension (`...\clips\mg-steady.s1`).
    pub trace: String,
    pub seed: u64,
    pub cap_scale: f64,
    pub lane: LaneKind,
    /// Option overrides (process-local map of `opt.rs`), string to string: host and viewer.
    pub opts: BTreeMap<String, String>,
    /// b30: viewer-only option overrides (`opt::get_local`); they win over `opts`.
    pub viewer_opts: BTreeMap<String, String>,
    pub dur_s: f64,
    pub out_dir: PathBuf,
}

impl Scenario {
    pub fn load(path: &Path) -> Result<Self, String> {
        let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let v: serde_json::Value =
            serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
        Self::from_value(&v)
    }

    pub fn from_value(v: &serde_json::Value) -> Result<Self, String> {
        let s = |k: &str| v.get(k).and_then(|x| x.as_str()).map(|x| x.to_owned());
        let f = |k: &str| v.get(k).and_then(|x| x.as_f64());
        let trace = s("trace").ok_or("scenario: trace missing")?;
        let seed = v
            .get("seed")
            .and_then(|x| x.as_u64().or_else(|| x.as_f64().map(|f| f.max(0.0) as u64)))
            .ok_or("scenario: seed missing")?;
        let cap_scale = f("cap_scale").unwrap_or(1.0);
        if !(cap_scale > 0.0) {
            return Err(format!("scenario: cap_scale {cap_scale}"));
        }
        let lane = LaneKind::parse(&s("lane").unwrap_or_else(|| "wan".to_owned()))?;
        let map = |key: &str| -> BTreeMap<String, String> {
            let mut out = BTreeMap::new();
            if let Some(o) = v.get(key).and_then(|o| o.as_object()) {
                for (k, x) in o {
                    let val = match x {
                        serde_json::Value::String(s) => s.clone(),
                        serde_json::Value::Null => String::new(),
                        serde_json::Value::Bool(b) => if *b { "Y" } else { "N" }.to_owned(),
                        other => other.to_string(),
                    };
                    out.insert(k.clone(), val);
                }
            }
            out
        };
        let opts = map("opts");
        let viewer_opts = map("viewer_opts");
        let dur_s = f("dur_s").unwrap_or(120.0);
        if !(dur_s > 0.0) {
            return Err(format!("scenario: dur_s {dur_s}"));
        }
        let out_dir = PathBuf::from(s("out_dir").ok_or("scenario: out_dir missing")?);
        Ok(Self {
            trace,
            seed,
            cap_scale,
            lane,
            opts,
            viewer_opts,
            dur_s,
            out_dir,
        })
    }

    /// The scenario as JSON (what `from_value` reads back; `viewer_opts` only when set).
    pub fn to_value(&self) -> serde_json::Value {
        let mut v = serde_json::json!({
            "trace": self.trace, "seed": self.seed, "cap_scale": self.cap_scale,
            "lane": self.lane.label(), "opts": self.opts, "dur_s": self.dur_s,
            "out_dir": self.out_dir.display().to_string(),
        });
        if !self.viewer_opts.is_empty() {
            v["viewer_opts"] = serde_json::json!(self.viewer_opts);
        }
        v
    }

    pub fn run_tag(&self) -> String {
        self.opts
            .get(opt::OPTION_LATENCY_RUN_TAG)
            .cloned()
            .unwrap_or_default()
    }

    /// Fills the process-local override map: every `opts` entry as a host option and as a
    /// viewer option (the two sides read different keys), then every `viewer_opts` entry as a
    /// viewer option only (winning over `opts`), plus `enable-latency-log=Y` on a side that does
    /// not set it (the sim parses the 5 s lines the product logs with it). Nothing reaches any
    /// config file.
    pub fn apply_opts(&self) {
        for (k, v) in &self.opts {
            opt::set_override(k, v);
            opt::set_local_override(k, v);
        }
        for (k, v) in &self.viewer_opts {
            opt::set_local_override(k, v);
        }
        if !self.opts.contains_key(keys::OPTION_ENABLE_LATENCY_LOG) {
            opt::set_override(keys::OPTION_ENABLE_LATENCY_LOG, "Y");
            if !self.viewer_opts.contains_key(keys::OPTION_ENABLE_LATENCY_LOG) {
                opt::set_local_override(keys::OPTION_ENABLE_LATENCY_LOG, "Y");
            }
        }
    }

    /// The viewer's override of `key` (`viewer_opts`, else `opts`), if any.
    #[allow(dead_code)]
    pub fn viewer_opt(&self, key: &str) -> Option<&String> {
        self.viewer_opts.get(key).or_else(|| self.opts.get(key))
    }

    /// b30: `lane-sim-viewer-version`, default `caps::VIEWER_CAPS_VERSION` (8).
    pub fn viewer_version(&self) -> u32 {
        self.opts
            .get(SIM_VIEWER_VERSION)
            .and_then(|v| v.trim().parse::<u32>().ok())
            .unwrap_or(crate::udp_video::caps::VIEWER_CAPS_VERSION)
    }

    /// A sim-only switch in `opts` (never a product option): "Y"/"N", default `dflt`.
    pub fn sim_flag(&self, key: &str, dflt: bool) -> bool {
        match self.opts.get(key).map(|v| v.trim().to_ascii_uppercase()) {
            Some(v) if v == "Y" || v == "1" || v == "TRUE" => true,
            Some(v) if v == "N" || v == "0" || v == "FALSE" => false,
            _ => dflt,
        }
    }
}

/// Sim-only `opts` key: the host's pointer is captured by a game (`fast::auto_gate`, smooth
/// playout's "game" input). Default Y: the traces are CS2 gameplay.
pub const SIM_GAME: &str = "lane-sim-game";
/// Sim-only `opts` key (b30): the viewer's `LoginRequest.udp_video_version`, as the host's
/// offer gate sees it (default `caps::VIEWER_CAPS_VERSION`, 8; 7 plays a b27 viewer: no caps).
pub const SIM_VIEWER_VERSION: &str = "lane-sim-viewer-version";
/// Sim-only `opts` key (b30 `i`), "Y": the viewer sends a mouse move every
/// `viewer_glue::INPUT_EVERY` (offered to the lane input first, as io_loop does); the host side
/// applies it like `server::lane_input` and answers with `InputAck`. Default N (no input).
pub const SIM_INPUT: &str = "lane-sim-input";
