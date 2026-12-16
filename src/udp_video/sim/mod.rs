//! `lane-sim`, the lane simulator of the latency harness (harness/DESIGN.md 2.3-2.5, feature
//! `lane-sim`, binary `src/bin/lane-sim.rs`).
//!
//! - **S1** (`lane-sim run <scenario.json>`): the real `UdpVideoHost`, `UdpVideoClient` and
//!   `ViewerLane` (pacing, FEC, fragmenting, ACKs, feedback, fast ABR glue, RFI, playout) in
//!   one process, real time, over a loopback proxy that applies `Netem` in both directions
//!   (`proxy`), a relay TCP model for the session stream (`control`), a capture/encoder model
//!   (`source`), the connection's side (`host_glue`, with the real `VIDEO_QOS` and
//!   `ConnFastAbr`) and the io_loop's side (`viewer_glue`).
//! - **S0** (`lane-sim s0 <scenario.json>`): virtual time (`s0`).
//! - Both write `<out_dir>\summary.json` (schema v1, `metrics`), `frames.csv`, and S1 also
//!   `windows.csv` and its own log `lane-sim.log`.
//!
//! Isolation: one scenario per process (the lanes, RFI, QoS and fast ABR state are process
//! globals). Before anything else the process renames its app (`APP_NAME`), so every `Config` /
//! `LocalConfig` read goes to a config of its own (`%APPDATA%\RustDeskLaneSim`), never the
//! owner's RustDesk config; options come only through the override map (`opt.rs`); its log
//! goes to `out_dir`, never the RustDesk log folder. Nothing calls `set_option`.

pub mod control;
pub mod host_glue;
pub mod metrics;
pub mod proxy;
pub mod s0;
pub mod scenario;
pub mod source;
pub mod viewer_glue;

use self::{
    metrics::{Metrics, SummaryCtx},
    scenario::{LaneKind, Scenario},
};
use crate::udp_video::{netem::Netem, opt, trace::Trace};
use hbb_common::log;
use serde_json::Value;
use std::{
    io::Write,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, OnceLock,
    },
    time::{Duration, Instant},
};

/// The app name the simulator runs under: its config folder is not RustDesk's.
pub const SIM_APP_NAME: &str = "RustDeskLaneSim";
const CONN_ID: i32 = 1;

/// SplitMix64 with the distributions the models need (seeded, reproducible).
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        Self(seed ^ 0x9e37_79b9_7f4a_7c15)
    }

    pub fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// Uniform in [0, 1).
    pub fn next_f64(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 / (1u64 << 53) as f64
    }

    pub fn uniform(&mut self, lo: f64, hi: f64) -> f64 {
        lo + (hi - lo) * self.next_f64()
    }

    pub fn normal(&mut self) -> f64 {
        let u1 = self.next_f64().max(1e-12);
        let u2 = self.next_f64();
        (-2.0 * u1.ln()).sqrt() * (2.0 * std::f64::consts::PI * u2).cos()
    }

    /// exp(N(0, sigma)): median 1.
    pub fn lognormal(&mut self, sigma: f64) -> f64 {
        (sigma * self.normal()).exp()
    }

    /// Lognormal with mean 1.
    pub fn lognormal_mean1(&mut self, sigma: f64) -> f64 {
        (sigma * self.normal() - sigma * sigma / 2.0).exp()
    }
}

// ---------------------------------------------------------------------------------------------
// Logger: everything into `<out_dir>\lane-sim.log`; the 5 s window lines also into the metrics.

struct SimLogger {
    t0: Instant,
    file: Mutex<std::io::BufWriter<std::fs::File>>,
    sink: Mutex<Option<Arc<Mutex<Metrics>>>>,
}

static LOGGER: OnceLock<&'static SimLogger> = OnceLock::new();

impl log::Log for SimLogger {
    fn enabled(&self, m: &log::Metadata) -> bool {
        m.level() <= log::Level::Info
    }

    fn log(&self, r: &log::Record) {
        if !self.enabled(r.metadata()) {
            return;
        }
        let t = self.t0.elapsed();
        let line = format!("{}", r.args());
        if let Ok(mut f) = self.file.lock() {
            let _ = writeln!(
                f,
                "[{:>9.3}] {:<5} [{}] {}",
                t.as_secs_f64(),
                r.level(),
                r.module_path().unwrap_or(""),
                line
            );
        }
        if let Ok(s) = self.sink.lock() {
            if let Some(m) = s.as_ref() {
                if let Ok(mut m) = m.lock() {
                    let us = Instant::now().saturating_duration_since(m.t0).as_micros() as u64;
                    m.on_log_line(us, &line);
                }
            }
        }
    }

    fn flush(&self) {
        if let Ok(mut f) = self.file.lock() {
            let _ = f.flush();
        }
    }
}

/// Installs the process logger into `dir` (once per process).
fn install_logger(dir: &Path) -> Result<(), String> {
    let file = std::fs::File::create(dir.join("lane-sim.log"))
        .map_err(|e| format!("{}: {e}", dir.join("lane-sim.log").display()))?;
    let l: &'static SimLogger = Box::leak(Box::new(SimLogger {
        t0: Instant::now(),
        file: Mutex::new(std::io::BufWriter::new(file)),
        sink: Mutex::new(None),
    }));
    log::set_logger(l).map_err(|e| format!("logger: {e}"))?;
    log::set_max_level(log::LevelFilter::Info);
    let _ = LOGGER.set(l);
    Ok(())
}

fn logger_sink(m: Option<Arc<Mutex<Metrics>>>) {
    if let Some(l) = LOGGER.get() {
        if let Ok(mut s) = l.sink.lock() {
            *s = m;
        }
    }
}

fn logger_flush() {
    if let Some(l) = LOGGER.get() {
        log::Log::flush(*l);
    }
}

/// Points `Config` / `LocalConfig` at the simulator's own config folder. Must run before the
/// first config read of the process.
fn isolate_config() {
    if let Ok(mut n) = hbb_common::config::APP_NAME.write() {
        *n = SIM_APP_NAME.to_owned();
    }
}

fn build_label() -> String {
    let exe = std::env::current_exe().ok();
    let stamp = exe
        .as_ref()
        .and_then(|p| std::fs::metadata(p).ok())
        .and_then(|m| m.modified().ok())
        .map(|t| {
            let dt: chrono::DateTime<chrono::Utc> = t.into();
            dt.format("%Y%m%d-%H%M").to_string()
        })
        .unwrap_or_else(|| "unknown".to_owned());
    format!("lane-sim-{}-{stamp}", env!("CARGO_PKG_VERSION"))
}

// ---------------------------------------------------------------------------------------------
// S1

/// One S1 run of `sc` (overrides applied here). Returns the summary; files go to `out_dir`.
pub fn run_s1(sc: &Scenario, trace: Arc<Trace>) -> Result<Value, String> {
    sc.apply_opts();
    let game = sc.sim_flag(scenario::SIM_GAME, true);
    let t0 = Instant::now();
    let end = t0 + Duration::from_secs_f64(sc.dur_s);
    let metrics = Arc::new(Mutex::new(Metrics::new(t0)));
    if let Ok(mut m) = metrics.lock() {
        let (h, v) = flag_letters();
        m.b30.host_flags = h;
        m.b30.viewer_flags = v;
    }
    logger_sink(Some(metrics.clone()));
    log::info!(
        "LANESIM run trace={} lane={} seed={} cap_scale={} dur_s={} opts={:?} viewer_opts={:?}",
        trace.name,
        sc.lane.label(),
        sc.seed,
        sc.cap_scale,
        sc.dur_s,
        sc.opts,
        sc.viewer_opts
    );
    let netem = Arc::new(Mutex::new(Netem::new(
        trace.clone(),
        sc.seed,
        sc.cap_scale,
        trace.buffer_ms,
    )));
    let proxy = Arc::new(
        proxy::Proxy::start(netem.clone(), t0, metrics.clone()).map_err(|e| format!("proxy: {e}"))?,
    );
    let to_viewer = Arc::new(control::Link::new(netem.clone(), t0, true));
    let to_host = Arc::new(control::Link::new(netem.clone(), t0, false));
    let ctl = Arc::new(source::EncoderCtl::default());
    let stop = Arc::new(AtomicBool::new(false));
    host_glue::setup_qos(CONN_ID, sc.lane.internet());
    let host = host_glue::HostSide::new(
        host_glue::HostCfg {
            conn_id: CONN_ID,
            kind: sc.lane,
            game,
            t0,
            viewer_version: sc.viewer_version(),
        },
        proxy.clone(),
        to_viewer.clone(),
        to_host.clone(),
        ctl.clone(),
        metrics.clone(),
        stop.clone(),
    );
    let video = host.video();
    let _viewer = viewer_glue::start(
        viewer_glue::ViewerCfg {
            kind: sc.lane,
            game,
            seed: sc.seed,
            t0,
            v_addr: proxy.v_addr,
            input: sc.sim_flag(scenario::SIM_INPUT, false),
        },
        to_viewer,
        to_host,
        metrics.clone(),
        stop.clone(),
    );
    let host_thread = std::thread::Builder::new()
        .name("sim-host-conn".to_owned())
        .spawn(move || host.run())
        .map_err(|e| e.to_string())?;
    let src = {
        let (ctl, metrics) = (ctl.clone(), metrics.clone());
        let cfg = source::SourceCfg {
            conn_id: CONN_ID,
            seed: sc.seed,
            internet: sc.lane.internet(),
            rfi: opt::get(base::config::keys::OPTION_ENABLE_NVENC_RFI) == "Y",
            t0,
            end,
        };
        std::thread::Builder::new()
            .name("sim-capture".to_owned())
            .spawn(move || source::run(cfg, ctl, video, metrics))
            .map_err(|e| e.to_string())?
    };
    let _ = src.join();
    // Let the last frames reach the viewer.
    std::thread::sleep(Duration::from_millis(300));
    stop.store(true, Ordering::Relaxed);
    ctl.stop.store(true, Ordering::Relaxed);
    let _ = host_thread.join();
    proxy.stop();
    std::thread::sleep(Duration::from_millis(100));
    logger_sink(None);
    {
        let mut q = crate::server::video_service::VIDEO_QOS.lock().unwrap();
        q.on_connection_close(CONN_ID);
        q.remove_display(source::DISPLAY);
    }
    let mut m = metrics.lock().map_err(|_| "metrics poisoned".to_owned())?;
    m.netem = netem.lock().ok().map(|n| n.stats());
    let ctx = SummaryCtx {
        tier: "S1",
        build: build_label(),
        trace: &trace,
        cap_scale: sc.cap_scale,
        opts: &sc.opts,
        run_tag: sc.run_tag(),
        dur_s: sc.dur_s,
        lane: sc.lane.label(),
        viewer_opts: &sc.viewer_opts,
    };
    Ok(m.summary(&ctx, Some(&sc.out_dir)))
}

/// b30: the host's profile A letters and the viewer's flag letters now ("-" for none).
fn flag_letters() -> (String, String) {
    let dash = |s: String| if s.is_empty() { "-".to_owned() } else { s };
    (
        dash(crate::udp_video::host::wan_flags().letters()),
        dash(crate::udp_video::viewer::viewer_flags_local().letters()),
    )
}

/// One S0 run of `sc` (overrides applied here).
pub fn run_s0(sc: &Scenario, trace: Arc<Trace>) -> Result<Value, String> {
    sc.apply_opts();
    let started = Instant::now();
    let mut r = s0::run_trace(sc, trace)?;
    let (h, v) = flag_letters();
    r.metrics.b30.host_flags = h;
    r.metrics.b30.viewer_flags = v;
    let ctx = SummaryCtx {
        tier: "S0",
        build: build_label(),
        trace: &r.trace,
        cap_scale: sc.cap_scale,
        opts: &sc.opts,
        run_tag: sc.run_tag(),
        dur_s: sc.dur_s,
        lane: sc.lane.label(),
        viewer_opts: &sc.viewer_opts,
    };
    let mut s = r.metrics.summary(&ctx, Some(&sc.out_dir));
    if let Some(o) = s.as_object_mut() {
        o.insert(
            "wall_s".to_owned(),
            serde_json::json!(started.elapsed().as_secs_f64()),
        );
    }
    Ok(s)
}

fn write_summary(dir: &Path, s: &Value) -> Result<(), String> {
    let p = dir.join("summary.json");
    let text = serde_json::to_string_pretty(s).map_err(|e| e.to_string())?;
    std::fs::write(&p, text).map_err(|e| format!("{}: {e}", p.display()))
}

fn load_scenario(path: &str) -> Result<(Scenario, Arc<Trace>), String> {
    let sc = Scenario::load(Path::new(path))?;
    std::fs::create_dir_all(&sc.out_dir)
        .map_err(|e| format!("{}: {e}", sc.out_dir.display()))?;
    let trace = Arc::new(Trace::load(&sc.trace).map_err(|e| format!("trace: {e}"))?);
    Ok((sc, trace))
}

/// The CLI (`src/bin/lane-sim.rs`): exit code.
pub fn run(args: Vec<String>) -> i32 {
    isolate_config();
    let cmd = args.get(1).map(|s| s.as_str()).unwrap_or("");
    let res = match (cmd, args.get(2)) {
        ("run", Some(p)) | ("s0", Some(p)) => (|| -> Result<(), String> {
            let (sc, trace) = load_scenario(p)?;
            install_logger(&sc.out_dir)?;
            let s = if cmd == "run" {
                run_s1(&sc, trace)?
            } else {
                run_s0(&sc, trace)?
            };
            write_summary(&sc.out_dir, &s)?;
            logger_flush();
            println!(
                "{} valid={} sched_late_p99_us={} g2g_p95={} fps_p10={} freeze_ms_per_min={} stops={}",
                sc.out_dir.join("summary.json").display(),
                s["valid"],
                s["sched_late_p99_us"],
                s["g2g_ms"]["p95"],
                s["fps_onscreen"]["p10"],
                s["freeze"]["ms_per_min"],
                s["lane"]["stops"]
            );
            Ok(())
        })(),
        ("selftest", _) => selftest(args.get(2).map(PathBuf::from)),
        _ => Err("usage: lane-sim run <scenario.json> | s0 <scenario.json> | selftest [dir]".to_owned()),
    };
    match res {
        Ok(()) => 0,
        Err(e) => {
            log::error!("LANESIM failed: {e}");
            logger_flush();
            eprintln!("lane-sim: {e}");
            1
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Built-in trace and self test.

/// A synthetic steady trace (no stalls, no loss): `secs` long, `rate_kbps` down, `base_ms`
/// one way each direction, relay RTT `relay_ms`, plus `stall` (start_ms, dur_ms) forward stalls.
pub fn synthetic_trace(name: &str, secs: u32, rate_kbps: f64, base_ms: f64, relay_ms: f64, stalls: &[(f64, f64)]) -> Trace {
    let (slots, events, meta) = synthetic_trace_text(name, secs, rate_kbps, base_ms, relay_ms, stalls, &[]);
    Trace::parse(name, &slots, &events, &meta).expect("synthetic trace")
}

/// The three files of a synthetic trace (slots.csv, events.csv, meta.json): as
/// [`synthetic_trace`], plus `outages` (start_ms, dur_ms) during which the path is dropped both
/// ways (outage 2, whole 50 ms slots).
pub fn synthetic_trace_text(
    name: &str,
    secs: u32,
    rate_kbps: f64,
    base_ms: f64,
    relay_ms: f64,
    stalls: &[(f64, f64)],
    outages: &[(f64, f64)],
) -> (String, String, String) {
    let mut slots = String::from("t_ms,win,rate_kbps,base_fwd_ms,fwd_extra_ms,fwd_jitter_ms,fwd_stall_ms,base_rev_ms,rev_extra_ms,rev_stall_ms,ge_p,ge_r,outage,relay_rtt_ms\n");
    for i in 0..(secs * 20) {
        let t = (i * 50) as f64;
        let outage = outages.iter().any(|(s, d)| t >= *s && t < s + d) as u8 * 2;
        slots.push_str(&format!(
            "{},{},{rate_kbps},{base_ms},0,0.5,0,{base_ms},0,0,0,1,{outage},{relay_ms}\n",
            i * 50,
            i / 100
        ));
    }
    let mut events = String::from("start_ms,dur_ms,kind,value,src\n");
    for (s, d) in stalls {
        events.push_str(&format!("{s},{d},fwd_stall,,\n"));
    }
    for (s, d) in outages {
        events.push_str(&format!("{s},{d},outage_drop,,\n"));
    }
    let eps: Vec<Value> = stalls
        .iter()
        .enumerate()
        .map(|(i, (s, d))| serde_json::json!({"name": format!("stall{i}"), "start_ms": s, "dur_ms": d}))
        .chain(outages.iter().enumerate().map(|(i, (s, d))| {
            serde_json::json!({"name": format!("outage{i}"), "start_ms": s, "dur_ms": d})
        }))
        .collect();
    let meta = serde_json::json!({
        "profile": "synthetic", "slot_ms": 50, "duration_ms": secs * 1000, "buffer_ms": 4000,
        "seed": 1, "clip": {"name": name, "episodes": eps}
    });
    (slots, events, meta.to_string())
}

fn check(out: &mut Vec<String>, ok: bool, what: String) -> bool {
    out.push(format!("{} {what}", if ok { "PASS" } else { "FAIL" }));
    ok
}

/// `lane-sim selftest [dir]`: a 15 s S1 run on a synthetic internet path with one 300 ms
/// stall, the S0 run of the same, a 600 s S0 timing run, and the b30 checks (four 15 s S1 runs
/// in child processes, `selftest_b30`). Results in `dir` (default: %TEMP%\lane-sim-selftest).
fn selftest(dir: Option<PathBuf>) -> Result<(), String> {
    let dir = dir.unwrap_or_else(|| std::env::temp_dir().join("lane-sim-selftest"));
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    install_logger(&dir)?;
    let mut out = Vec::new();
    let mut ok = true;
    let trace = Arc::new(synthetic_trace("selftest.s1", 30, 20_000.0, 10.0, 40.0, &[(8000.0, 300.0)]));
    let sc = |sub: &str, dur: f64| Scenario {
        trace: "synthetic".to_owned(),
        seed: 1,
        cap_scale: 1.0,
        lane: LaneKind::Forwarded,
        opts: [(opt::OPTION_LATENCY_RUN_TAG.to_owned(), format!("selftest/{sub}"))]
            .into_iter()
            .collect(),
        viewer_opts: Default::default(),
        dur_s: dur,
        out_dir: dir.join(sub),
    };
    let s1 = sc("s1", 15.0);
    std::fs::create_dir_all(&s1.out_dir).map_err(|e| e.to_string())?;
    let s = run_s1(&s1, trace.clone())?;
    write_summary(&s1.out_dir, &s)?;
    ok &= check(&mut out, s["schema"] == 1 && s["tier"] == "S1", "S1 summary schema".into());
    ok &= check(&mut out, s["lane"]["ever_active"] == true, format!("S1 lane active (first at {} ms)", s["lane"]["first_active_ms"]));
    let shown = s["frames"]["shown"].as_u64().unwrap_or(0);
    ok &= check(&mut out, shown >= 200, format!("S1 frames shown after warm-up: {shown}"));
    let late = s["sched_late_p99_us"].as_f64().unwrap_or(f64::MAX);
    ok &= check(&mut out, late < 2000.0, format!("S1 proxy sched_late p99 {late} us (< 2000)"));
    let g2g = s["g2g_ms"]["p50"].as_f64().unwrap_or(f64::MAX);
    ok &= check(&mut out, (15.0..150.0).contains(&g2g), format!("S1 g2g p50 {g2g} ms (one way 10 ms)"));
    let ack = s["ack_rtt_ms"]["p50"].as_f64();
    ok &= check(&mut out, ack.is_some_and(|a| (18.0..60.0).contains(&a)), format!("S1 ack_rtt p50 {ack:?} ms (path RTT 20 ms)"));
    for k in ["fps_onscreen", "g2g_ms", "freeze", "lane", "kbps", "q_owd_ms", "ack_rtt_ms", "loss", "episodes", "events"] {
        ok &= check(&mut out, !s[k].is_null(), format!("S1 field {k}"));
    }
    let s0d = sc("s0", 30.0);
    std::fs::create_dir_all(&s0d.out_dir).map_err(|e| e.to_string())?;
    let z = run_s0(&s0d, trace.clone())?;
    write_summary(&s0d.out_dir, &z)?;
    let shown0 = z["frames"]["shown"].as_u64().unwrap_or(0);
    ok &= check(&mut out, z["tier"] == "S0" && shown0 > 900, format!("S0 frames shown {shown0}"));
    ok &= check(&mut out, z["episodes"][0]["recover_ms"].is_number(), format!("S0 stall episode recover_ms {}", z["episodes"][0]["recover_ms"]));
    let long = Arc::new(synthetic_trace("long.s1", 600, 20_000.0, 10.0, 40.0, &[]));
    let s0l = sc("s0-600", 600.0);
    std::fs::create_dir_all(&s0l.out_dir).map_err(|e| e.to_string())?;
    let started = Instant::now();
    let zl = run_s0(&s0l, long)?;
    let wall = started.elapsed().as_secs_f64();
    write_summary(&s0l.out_dir, &zl)?;
    ok &= check(&mut out, wall < 2.0, format!("S0 600 s run took {wall:.2} s (< 2 s)"));
    ok &= check(
        &mut out,
        z["flags"]["host"] == "ahu" && z["flags"]["viewer"] == "p",
        format!("S0 default flags host={} viewer={}", z["flags"]["host"], z["flags"]["viewer"]),
    );
    opt::clear();
    ok &= selftest_b30(&dir, &mut out);
    for l in &out {
        println!("{l}");
        log::info!("LANESIM selftest {l}");
    }
    logger_flush();
    if ok {
        Ok(())
    } else {
        Err("selftest failed".to_owned())
    }
}

/// One S1 run in a child process of this executable (`lane-sim run`): the lanes, QoS, RFI and
/// option caches are process globals, so every b30 check gets a fresh process. The trace files
/// are written to `<dir>\traces`; returns the run's summary.
fn child_run(
    dir: &Path,
    sub: &str,
    trace: (&str, &(String, String, String)),
    opts: &[(&str, &str)],
    viewer_opts: &[(&str, &str)],
    dur_s: f64,
) -> Result<Value, String> {
    let tdir = dir.join("traces");
    std::fs::create_dir_all(&tdir).map_err(|e| e.to_string())?;
    let prefix = tdir.join(trace.0);
    let (slots, events, meta) = trace.1;
    for (ext, text) in [("slots.csv", slots), ("events.csv", events), ("meta.json", meta)] {
        let p = PathBuf::from(format!("{}.{ext}", prefix.display()));
        std::fs::write(&p, text).map_err(|e| format!("{}: {e}", p.display()))?;
    }
    let mut o: std::collections::BTreeMap<String, String> = opts
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    o.entry(opt::OPTION_LATENCY_RUN_TAG.to_owned())
        .or_insert_with(|| format!("selftest/{sub}"));
    let sc = Scenario {
        trace: prefix.display().to_string(),
        seed: 1,
        cap_scale: 1.0,
        lane: LaneKind::Forwarded,
        opts: o,
        viewer_opts: viewer_opts
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
        dur_s,
        out_dir: dir.join(sub),
    };
    std::fs::create_dir_all(&sc.out_dir).map_err(|e| e.to_string())?;
    let sp = sc.out_dir.join("scenario.json");
    std::fs::write(&sp, sc.to_value().to_string()).map_err(|e| e.to_string())?;
    let _ = std::fs::remove_file(sc.out_dir.join("summary.json"));
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    log::info!("LANESIM selftest child {sub}: {} run {}", exe.display(), sp.display());
    let st = std::process::Command::new(&exe)
        .arg("run")
        .arg(&sp)
        .stdout(std::process::Stdio::null())
        .status()
        .map_err(|e| format!("{sub}: {e}"))?;
    let text = std::fs::read_to_string(sc.out_dir.join("summary.json"))
        .map_err(|e| format!("{sub}: exit {st}, no summary: {e}"))?;
    serde_json::from_str(&text).map_err(|e| format!("{sub}: {e}"))
}

/// The b30 self checks, each a 15 s S1 run in its own process on the synthetic forwarded path:
/// flags off (`-` both sides) and the defaults both run; NACK repairs frames under
/// `udp-video-test-loss=10` (flags `ahun`, FEC off so only a resend can repair); a 1.5 s outage
/// is held (default `h`) without a lane stop.
fn selftest_b30(dir: &Path, out: &mut Vec<String>) -> bool {
    use crate::udp_video::caps::{CAP_ALL, CAP_HOLD, CAP_REPAIR};
    let mut ok = true;
    let steady = synthetic_trace_text("b30-steady.s1", 30, 20_000.0, 10.0, 40.0, &[], &[]);
    let outage = synthetic_trace_text("b30-outage.s1", 30, 20_000.0, 10.0, 40.0, &[], &[(8000.0, 1500.0)]);
    let mut run = |sub: &str, tr: (&str, &(String, String, String)), o: &[(&str, &str)], v: &[(&str, &str)]| {
        match child_run(dir, sub, tr, o, v, 15.0) {
            Ok(s) => Some(s),
            Err(e) => {
                out.push(format!("FAIL b30 {sub}: {e}"));
                None
            }
        }
    };
    let off = run(
        "b30-off",
        ("b30-steady.s1", &steady),
        &[("udp-video-wan-flags", "-")],
        &[("udp-video-viewer-flags", "-")],
    );
    let dflt = run("b30-default", ("b30-steady.s1", &steady), &[], &[]);
    let nack = run(
        "b30-n-loss10",
        ("b30-steady.s1", &steady),
        &[
            ("udp-video-wan-flags", "ahun"),
            ("udp-video-test-loss", "10"),
            ("udp-video-fec-percent", "0"),
        ],
        &[],
    );
    // The paired A of the NACK run (defaults, same loss): repairs go on the lane and TCP, and
    // the host acts on one copy of each.
    let loss = run(
        "b30-u-loss10",
        ("b30-steady.s1", &steady),
        &[("udp-video-test-loss", "10"), ("udp-video-fec-percent", "0")],
        &[],
    );
    let hold = run("b30-hold1500", ("b30-outage.s1", &outage), &[], &[]);
    let base_ok = |s: &Value| {
        s["valid"] == true
            && s["lane"]["ever_active"] == true
            && s["frames"]["shown"].as_u64().unwrap_or(0) >= 200
    };
    let caps_of = |s: &Value, k: &str| s["caps"][k]["bits"].as_u64().unwrap_or(u64::MAX) as u32;
    let mut c = |good: bool, what: String| ok &= check(out, good, what);
    match &off {
        Some(s) => c(
            base_ok(s)
                && s["flags"]["host"] == "-"
                && s["flags"]["viewer"] == "-"
                && caps_of(s, "negotiated") == CAP_ALL
                && caps_of(s, "active_any") == 0,
            format!(
                "b30 flags off: runs (shown {}, stops {}), flags {}/{}, negotiated {}, active {}",
                s["frames"]["shown"], s["lane"]["stops"], s["flags"]["host"], s["flags"]["viewer"],
                s["caps"]["negotiated"]["letters"], s["caps"]["active_any"]["letters"]
            ),
        ),
        None => {}
    }
    match &dflt {
        Some(s) => c(
            base_ok(s)
                && s["flags"]["host"] == "ahu"
                && s["flags"]["viewer"] == "p"
                && caps_of(s, "active_any") & (CAP_HOLD | CAP_REPAIR) == CAP_HOLD | CAP_REPAIR,
            format!(
                "b30 defaults: runs (shown {}, stops {}), flags {}/{}, active {}",
                s["frames"]["shown"], s["lane"]["stops"], s["flags"]["host"], s["flags"]["viewer"],
                s["caps"]["active_any"]["letters"]
            ),
        ),
        None => {}
    }
    match &nack {
        Some(s) => c(
            base_ok(s)
                && s["nack"]["sent"].as_u64().unwrap_or(0) >= 1
                && s["nack"]["retx"].as_u64().unwrap_or(0) >= 1
                && s["nack"]["repaired"].as_u64().unwrap_or(0) >= 1,
            format!(
                "b30 NACK under test-loss 10: test_drop {} nack sent {} retx {} repaired {} late {} expired {}",
                s["nack"]["test_drop"], s["nack"]["sent"], s["nack"]["retx"], s["nack"]["repaired"],
                s["nack"]["late"], s["nack"]["expired"]
            ),
        ),
        None => {}
    }
    match &loss {
        Some(s) => c(
            base_ok(s)
                && s["repair"]["lane"].as_u64().unwrap_or(0) + s["repair"]["tcp"].as_u64().unwrap_or(0) >= 1
                && s["repair"]["dup"].as_u64().unwrap_or(0) >= 1,
            format!(
                "b30 repair dedupe under test-loss 10 (no n): acted lane {} tcp {}, copies dropped {}, viewer lane copies {}; g2g p50 {} (NACK run {})",
                s["repair"]["lane"], s["repair"]["tcp"], s["repair"]["dup"], s["repair"]["viewer_lane_sent"],
                s["g2g_ms"]["p50"], nack.as_ref().map_or(Value::Null, |n| n["g2g_ms"]["p50"].clone())
            ),
        ),
        None => {}
    }
    match &hold {
        Some(s) => c(
            base_ok(s)
                && s["lane"]["stops"] == 0
                && s["hold"]["count"].as_u64().unwrap_or(0) >= 1,
            format!(
                "b30 hold: 1.5 s outage, stops {} {} holds {} (max {} ms), repairs lane {} tcp {} dup {}",
                s["lane"]["stops"], s["lane"]["reasons"], s["hold"]["count"], s["hold"]["max_ms"],
                s["repair"]["lane"], s["repair"]["tcp"], s["repair"]["dup"]
            ),
        ),
        None => {}
    }
    drop(c);
    ok && off.is_some() && dflt.is_some() && nack.is_some() && loss.is_some() && hold.is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 20 s S1 run on the built-in internet path: the lane goes live, frames are shown, the
    /// proxy keeps time, and the summary has the schema v1 fields.
    #[test]
    fn lane_sim_smoke() {
        let dir = std::env::temp_dir().join(format!("lane_sim_smoke_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let trace = Arc::new(synthetic_trace("smoke.s1", 30, 20_000.0, 10.0, 40.0, &[]));
        let sc = Scenario {
            trace: "synthetic".to_owned(),
            seed: 3,
            cap_scale: 1.0,
            lane: LaneKind::Wan,
            opts: Default::default(),
            viewer_opts: Default::default(),
            dur_s: 20.0,
            out_dir: dir.clone(),
        };
        let s = run_s1(&sc, trace);
        opt::clear();
        let s = s.unwrap();
        assert_eq!(s["schema"], 1);
        assert_eq!(s["lane"]["ever_active"], true, "{s}");
        assert!(s["frames"]["shown"].as_u64().unwrap() >= 200, "{s}");
        assert!(s["g2g_ms"]["p50"].as_f64().unwrap() < 150.0, "{s}");
        assert!(s["sched_late_p99_us"].as_f64().unwrap() < 5000.0, "{s}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
