//! Trace v1 loader (harness traces written by `harness\synth.py`): `<name>.slots.csv` (50 ms
//! slots), `<name>.events.csv` (exact stall and outage spans) and `<name>.meta.json`. The
//! emulator that plays a trace is `netem`; the field meanings are in the meta's `format` block.

use std::{io, path::Path};

/// One 50 ms slot of `slots.csv`. Times in ms, rates in kbit/s.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Slot {
    pub t_ms: f64,
    pub win: u32,
    /// Downlink bottleneck service rate while not stalled.
    pub rate_kbps: f64,
    pub base_fwd_ms: f64,
    pub fwd_extra_ms: f64,
    /// Mean of the exponential extra delay, one draw per 1/60 s jitter cell (see `netem`).
    pub fwd_jitter_ms: f64,
    /// Informational: ms of the slot under a fwd stall (exact spans are events).
    pub fwd_stall_ms: f64,
    pub base_rev_ms: f64,
    pub rev_extra_ms: f64,
    pub rev_stall_ms: f64,
    /// Gilbert loss per datagram: P(good->bad), P(bad->good).
    pub ge_p: f64,
    pub ge_r: f64,
    /// 0 none, 1 hold (both directions stalled), 2 drop (both blackholed, relay blocked).
    pub outage: u8,
    pub relay_rtt_ms: f64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EventKind {
    FwdStall,
    RevStall,
    OutageDrop,
    OutageHold,
    Other(String),
}

impl EventKind {
    fn parse(s: &str) -> Self {
        match s {
            "fwd_stall" => Self::FwdStall,
            "rev_stall" => Self::RevStall,
            "outage_drop" => Self::OutageDrop,
            "outage_hold" => Self::OutageHold,
            o => Self::Other(o.to_owned()),
        }
    }
}

/// One row of `events.csv`.
#[derive(Clone, Debug, PartialEq)]
pub struct Event {
    pub start_ms: f64,
    pub dur_ms: f64,
    pub kind: EventKind,
    pub value: String,
    pub src: String,
}

impl Event {
    pub fn end_ms(&self) -> f64 {
        self.start_ms + self.dur_ms
    }
}

/// A named scenario span inside the trace (clip episodes, or the full profiles' scheduled
/// episodes and outages).
#[derive(Clone, Debug, PartialEq)]
pub struct Episode {
    pub name: String,
    pub start_ms: f64,
    pub dur_ms: f64,
}

#[derive(Clone, Debug)]
pub struct Trace {
    /// File stem, e.g. `mobile-good.s1` or `mg-hold1600.s2`.
    pub name: String,
    pub profile: String,
    pub seed: Option<u64>,
    pub slot_ms: f64,
    pub duration_ms: f64,
    /// The bottleneck queue limit the trace was made for (the default `Netem` buffer).
    pub buffer_ms: f64,
    pub slots: Vec<Slot>,
    pub events: Vec<Event>,
    pub episodes: Vec<Episode>,
    pub meta: serde_json::Value,
}

const SLOT_COLS: [&str; 14] = [
    "t_ms",
    "win",
    "rate_kbps",
    "base_fwd_ms",
    "fwd_extra_ms",
    "fwd_jitter_ms",
    "fwd_stall_ms",
    "base_rev_ms",
    "rev_extra_ms",
    "rev_stall_ms",
    "ge_p",
    "ge_r",
    "outage",
    "relay_rtt_ms",
];

fn bad(msg: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg)
}

/// Splits one CSV line; handles double-quoted fields (the events' `src` column).
fn csv_fields(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quoted = false;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' if quoted && chars.peek() == Some(&'"') => {
                cur.push('"');
                chars.next();
            }
            '"' => quoted = !quoted,
            ',' if !quoted => out.push(std::mem::take(&mut cur)),
            c => cur.push(c),
        }
    }
    out.push(cur);
    out
}

fn lines(text: &str) -> impl Iterator<Item = &str> {
    text.lines()
        .map(|l| l.trim_end_matches('\r'))
        .filter(|l| !l.is_empty())
}

/// A required number: an empty or missing field is an error (the Python reference raises on
/// `float('')` too, so a hand-edited file cannot silently mean rate 0 = uncapped).
fn num(s: &str, what: &str, line: usize) -> io::Result<f64> {
    let s = s.trim();
    if s.is_empty() {
        return Err(bad(format!("{what}: line {line}: empty field")));
    }
    s.parse::<f64>()
        .map_err(|_| bad(format!("{what}: line {line}: bad number {s:?}")))
}

fn parse_slots(text: &str) -> io::Result<Vec<Slot>> {
    let mut it = lines(text);
    let head = csv_fields(it.next().ok_or_else(|| bad("slots.csv: empty".into()))?);
    let mut idx = [0usize; 14];
    for (k, col) in SLOT_COLS.iter().enumerate() {
        idx[k] = head
            .iter()
            .position(|h| h.trim() == *col)
            .ok_or_else(|| bad(format!("slots.csv: no column {col}")))?;
    }
    let mut out = Vec::new();
    for (n, l) in it.enumerate() {
        let f = csv_fields(l);
        let g = |k: usize| -> io::Result<f64> {
            num(
                f.get(idx[k]).map(String::as_str).unwrap_or(""),
                "slots.csv",
                n + 2,
            )
        };
        out.push(Slot {
            t_ms: g(0)?,
            win: g(1)? as u32,
            rate_kbps: g(2)?,
            base_fwd_ms: g(3)?,
            fwd_extra_ms: g(4)?,
            fwd_jitter_ms: g(5)?,
            fwd_stall_ms: g(6)?,
            base_rev_ms: g(7)?,
            rev_extra_ms: g(8)?,
            rev_stall_ms: g(9)?,
            ge_p: g(10)?,
            ge_r: g(11)?,
            outage: g(12)? as u8,
            relay_rtt_ms: g(13)?,
        });
    }
    if out.is_empty() {
        return Err(bad("slots.csv: no slots".into()));
    }
    Ok(out)
}

fn parse_events(text: &str) -> io::Result<Vec<Event>> {
    let mut it = lines(text);
    let head = match it.next() {
        Some(h) => csv_fields(h),
        None => return Ok(Vec::new()),
    };
    let col = |name: &str| head.iter().position(|h| h.trim() == name);
    let (s, d, k) = match (col("start_ms"), col("dur_ms"), col("kind")) {
        (Some(s), Some(d), Some(k)) => (s, d, k),
        _ => return Err(bad("events.csv: needs start_ms, dur_ms, kind".into())),
    };
    let (v, src) = (col("value"), col("src"));
    let mut out = Vec::new();
    for (n, l) in it.enumerate() {
        let f = csv_fields(l);
        let get = |i: Option<usize>| i.and_then(|i| f.get(i)).cloned().unwrap_or_default();
        out.push(Event {
            start_ms: num(&get(Some(s)), "events.csv", n + 2)?,
            dur_ms: num(&get(Some(d)), "events.csv", n + 2)?,
            kind: EventKind::parse(get(Some(k)).trim()),
            value: get(v),
            src: get(src),
        });
    }
    out.sort_by(|a, b| a.start_ms.total_cmp(&b.start_ms));
    Ok(out)
}

/// "HH:MM:SS[.f]" -> seconds.
fn hms_s(s: &str) -> Option<f64> {
    let mut p = s.split(':');
    let h: f64 = p.next()?.parse().ok()?;
    let m: f64 = p.next()?.parse().ok()?;
    let sec: f64 = p.next()?.parse().ok()?;
    Some(h * 3600.0 + m * 60.0 + sec)
}

fn episodes_of(meta: &serde_json::Value) -> Vec<Episode> {
    let mut out = Vec::new();
    if let Some(eps) = meta
        .get("clip")
        .and_then(|c| c.get("episodes"))
        .and_then(|e| e.as_array())
    {
        for e in eps {
            out.push(Episode {
                name: e.get("name").and_then(|v| v.as_str()).unwrap_or("").to_owned(),
                start_ms: e.get("start_ms").and_then(|v| v.as_f64()).unwrap_or(0.0),
                dur_ms: e.get("dur_ms").and_then(|v| v.as_f64()).unwrap_or(0.0),
            });
        }
        return out;
    }
    if let Some(eps) = meta.get("episodes").and_then(|e| e.as_array()) {
        for (i, e) in eps.iter().enumerate() {
            // synth.py writes the span the trace actually replays (eligible windows back to back
            // from the window of `at_s`); older metas only have the logged hh:mm:ss span
            if let (Some(at), Some(dur)) = (
                e.get("replayed_at_s").and_then(|v| v.as_f64()),
                e.get("replayed_dur_s").and_then(|v| v.as_f64()),
            ) {
                out.push(Episode {
                    name: format!("episode{i}"),
                    start_ms: at * 1000.0,
                    dur_ms: dur * 1000.0,
                });
                continue;
            }
            let at = e.get("at_s").and_then(|v| v.as_f64()).unwrap_or(0.0);
            let dur = match (
                e.get("start").and_then(|v| v.as_str()).and_then(hms_s),
                e.get("end").and_then(|v| v.as_str()).and_then(hms_s),
            ) {
                (Some(a), Some(b)) => (b - a).rem_euclid(86400.0),
                _ => 0.0,
            };
            out.push(Episode {
                name: format!("episode{i}"),
                start_ms: at * 1000.0,
                dur_ms: dur * 1000.0,
            });
        }
    }
    if let Some(os) = meta.get("outages").and_then(|e| e.as_array()) {
        for (i, o) in os.iter().enumerate() {
            let mode = o.get("mode").and_then(|v| v.as_str()).unwrap_or("");
            out.push(Episode {
                name: format!("outage{i}_{mode}"),
                start_ms: o.get("at_s").and_then(|v| v.as_f64()).unwrap_or(0.0) * 1000.0,
                dur_ms: o.get("dur_s").and_then(|v| v.as_f64()).unwrap_or(0.0) * 1000.0,
            });
        }
    }
    out
}

impl Trace {
    /// Loads `<stem>.slots.csv`, `<stem>.events.csv` and `<stem>.meta.json`. `path` is the stem
    /// (`...\traces\mobile-good.s1`) or any one of the three files.
    pub fn load(path: impl AsRef<Path>) -> io::Result<Trace> {
        let p = path.as_ref().to_string_lossy().into_owned();
        let stem = [".slots.csv", ".events.csv", ".meta.json"]
            .iter()
            .find_map(|s| p.strip_suffix(s))
            .unwrap_or(&p)
            .to_owned();
        let read = |suffix: &str| {
            std::fs::read_to_string(format!("{stem}{suffix}"))
                .map_err(|e| io::Error::new(e.kind(), format!("{stem}{suffix}: {e}")))
        };
        let slots = read(".slots.csv")?;
        let events = read(".events.csv")?;
        let meta = read(".meta.json")?;
        let name = Path::new(&stem)
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        Self::parse(&name, &slots, &events, &meta)
    }

    /// Builds a trace from the three files' contents.
    pub fn parse(name: &str, slots_csv: &str, events_csv: &str, meta_json: &str) -> io::Result<Trace> {
        let meta: serde_json::Value = serde_json::from_str(meta_json)
            .map_err(|e| bad(format!("meta.json: {e}")))?;
        let slots = parse_slots(slots_csv)?;
        let events = parse_events(events_csv)?;
        let f = |k: &str| meta.get(k).and_then(|v| v.as_f64());
        let slot_ms = f("slot_ms").unwrap_or(50.0);
        if !(slot_ms > 0.0) {
            return Err(bad("meta.json: slot_ms must be > 0".into()));
        }
        Ok(Trace {
            name: name.to_owned(),
            profile: meta
                .get("profile")
                .and_then(|v| v.as_str())
                .unwrap_or(name)
                .to_owned(),
            seed: meta.get("seed").and_then(|v| v.as_u64()),
            slot_ms,
            duration_ms: f("duration_ms").unwrap_or(slots.len() as f64 * slot_ms),
            buffer_ms: f("buffer_ms").unwrap_or(4000.0),
            episodes: episodes_of(&meta),
            slots,
            events,
            meta,
        })
    }

    /// Slot index of a time in ms: floor(t / slot_ms) with Python's float floor division (the
    /// reference emulator's), clamped to the trace (the last slot holds after the end).
    pub fn slot_index(&self, t_ms: f64) -> usize {
        let i = py_floordiv(t_ms, self.slot_ms);
        if !(i > 0.0) {
            0
        } else {
            (i as usize).min(self.slots.len() - 1)
        }
    }

    /// The slot covering `t_ms` (clamped to the trace).
    pub fn slot(&self, t_ms: f64) -> &Slot {
        &self.slots[self.slot_index(t_ms)]
    }

    pub fn events(&self) -> &[Event] {
        &self.events
    }

    /// Events of one kind, in start order.
    pub fn events_of<'a>(&'a self, kind: &'a EventKind) -> impl Iterator<Item = &'a Event> + 'a {
        self.events.iter().filter(move |e| &e.kind == kind)
    }
}

/// Python's `float // float` (CPython float_floor_div), so slot indices match the reference
/// emulator exactly at slot boundaries.
pub(crate) fn py_floordiv(vx: f64, wx: f64) -> f64 {
    let m = vx % wx;
    let mut div = (vx - m) / wx;
    if m != 0.0 && ((wx < 0.0) != (m < 0.0)) {
        div -= 1.0;
    }
    if div != 0.0 {
        let fl = div.floor();
        if div - fl > 0.5 {
            fl + 1.0
        } else {
            fl
        }
    } else {
        0.0f64.copysign(vx / wx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MG_SLOTS: &str = include_str!("netem_testdata/mg-excerpt.slots.csv");
    const MG_EVENTS: &str = include_str!("netem_testdata/mg-excerpt.events.csv");
    const MG_META: &str = include_str!("netem_testdata/mg-excerpt.meta.json");

    #[test]
    fn trace_parses_excerpt() {
        let t = Trace::parse("mg-excerpt", MG_SLOTS, MG_EVENTS, MG_META).unwrap();
        assert_eq!(t.slot_ms, 50.0);
        assert_eq!(t.slots.len(), 160);
        assert_eq!(t.profile, "mobile-good");
        assert_eq!(t.buffer_ms, 4000.0);
        assert_eq!(t.slot(0.0).t_ms, 0.0);
        assert_eq!(t.slot(49.999).t_ms, 0.0);
        assert_eq!(t.slot(50.0).t_ms, 50.0);
        assert_eq!(t.slot(1e9).t_ms, 7950.0);
        assert_eq!(t.slot(-5.0).t_ms, 0.0);
        let big = t
            .events_of(&EventKind::FwdStall)
            .find(|e| e.dur_ms > 1000.0)
            .unwrap();
        assert!((big.start_ms - 4004.8).abs() < 1e-9 && (big.dur_ms - 1656.7).abs() < 1e-9);
        assert!(t.slots.iter().any(|s| s.ge_p > 0.0));
    }

    #[test]
    fn trace_csv_quotes_and_floordiv() {
        let f = csv_fields(r#"430000.0,19000.0,outage_drop,,"a, ""b"" c""#);
        assert_eq!(f, vec!["430000.0", "19000.0", "outage_drop", "", r#"a, "b" c"#]);
        assert_eq!(py_floordiv(150.0, 50.0), 3.0);
        assert_eq!(py_floordiv(149.9999, 50.0), 2.0);
        assert_eq!(py_floordiv(-0.5, 50.0), -1.0);
    }

    #[test]
    fn trace_blank_field_is_an_error() {
        let mut lines: Vec<String> = MG_SLOTS.lines().map(str::to_owned).collect();
        // blank the rate_kbps cell of the first data row
        let f: Vec<&str> = lines[1].split(',').collect();
        let mut g: Vec<String> = f.iter().map(|x| x.to_string()).collect();
        g[2] = String::new();
        lines[1] = g.join(",");
        let bad = lines.join("
");
        assert!(Trace::parse("x", &bad, MG_EVENTS, MG_META).is_err());
    }

    #[test]
    fn trace_episode_prefers_replayed_span() {
        let meta = serde_json::json!({"episodes": [
            {"session": "s", "start": "21:00:00", "end": "21:00:50", "at_s": 30,
             "replayed_at_s": 30.0, "replayed_dur_s": 25.0},
            {"session": "s", "start": "21:00:00", "end": "21:00:20", "at_s": 300}]});
        let e = episodes_of(&meta);
        assert_eq!(e[0].dur_ms, 25_000.0);
        assert_eq!(e[1].dur_ms, 20_000.0);
    }
}
