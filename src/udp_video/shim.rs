//! Tier R viewer netem shim (harness/DESIGN.md 1, 2.2, area E): on the viewer, the lane's
//! datagrams from the host go through `Netem::down` and the viewer's datagrams to the host
//! (acks, pings, feedback, repair) through `Netem::up`, so a LAN session behaves like a trace.
//!
//! - Process-local and off in the product: only `agent::view` (the headless measuring viewer)
//!   and tests call [`install`] / [`set_harness_tap`]. While nothing is installed,
//!   [`proxy_for`] returns `None` after one relaxed atomic load and no thread is spawned.
//! - One `Netem` serves every lane of the process (one emulated link spans lane restarts, as in
//!   the S1 simulator, where the netem lives for the whole run).
//! - The proxy is modelled on `sim/proxy.rs` (4 MB socket buffers, POLL 400 us, NEAR 1500 us;
//!   unlike S1 a 1 s read timeout plus a wake datagram at shutdown, and the receive/release
//!   threads at THREAD_PRIORITY_HIGHEST like the viewer's lane thread): socket V on loopback
//!   faces the viewer's lane socket, socket H faces the host from the viewer's own lane address
//!   (`Accepted::local`, so the host's HELLO source check passes) and keeps only datagrams from
//!   `Accepted::host` (not connected, so the shutdown can wake it).
//! - Only the UDP lane is shimmed (`shim_scope: "udp-lane"`): the session's TCP/relay stream,
//!   TestDelay and TCP fallback video see the real network.

use super::{
    net,
    netem::{Netem, Verdict},
    pacing::Waiter,
    trace::Trace,
    viewer::Accepted,
};
use hbb_common::log;
use std::{
    collections::VecDeque,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket},
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        Arc, Mutex, RwLock,
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

const BUF: usize = 2048;
const SOCKET_BUF: usize = 4 * 1024 * 1024;
/// Receive timeout of the proxy sockets: only a fallback, `shutdown` wakes the receive threads
/// with a datagram. Kept long on purpose: on Windows a datagram that arrives just as a
/// SO_RCVTIMEO timeout fires can be lost (seen in the loopback test with a 5 ms timeout), and a
/// lost datagram here would be a loss outside the emulated link.
const READ_TIMEOUT: Duration = Duration::from_secs(1);
/// Longest sleep of the release thread while nothing is due soon (as the S1 proxy).
const POLL: Duration = Duration::from_micros(400);
/// Within this of a due time the release thread uses the spin-tail waiter (as the S1 proxy).
const NEAR: Duration = Duration::from_micros(1500);
/// `Proxy::drop` waits this long for its threads.
const JOIN_FOR: Duration = Duration::from_millis(200);

/// Lateness histogram upper edges in microseconds: 0..2000 in 100 us steps (20 bins), then
/// 3000, 5000, 10000; one more bin for everything above (overflow).
pub const LATE_EDGES_US: [u64; 23] = [
    100, 200, 300, 400, 500, 600, 700, 800, 900, 1000, 1100, 1200, 1300, 1400, 1500, 1600, 1700,
    1800, 1900, 2000, 3000, 5000, 10000,
];
pub const LATE_BINS: usize = LATE_EDGES_US.len() + 1;

/// What the shim emulates.
pub struct ShimCfg {
    pub trace: Trace,
    pub seed: u64,
    /// Downlink capacity scale.
    pub cap: f64,
    /// Bottleneck queue limit (the trace's own `buffer_ms` unless overridden).
    pub buffer_ms: u32,
    /// Trace time at the shim's t0, in microseconds (the run starts this far into the trace).
    pub offset_us: u64,
}

static ACTIVE: AtomicBool = AtomicBool::new(false);
static TAP: AtomicBool = AtomicBool::new(false);
/// Threads the shim has spawned since process start (tests check it stays put while off).
static SPAWNED: AtomicUsize = AtomicUsize::new(0);

lazy_static::lazy_static! {
    static ref STATE: RwLock<Option<Arc<ShimState>>> = RwLock::new(None);
}

/// Trace time (us) of the instant `at`: elapsed since `t0` plus the offset.
pub fn trace_us(t0: Instant, offset_us: u64, at: Instant) -> u64 {
    at.saturating_duration_since(t0).as_micros() as u64 + offset_us
}

/// The instant of trace time `at_us` (saturating at `t0` for trace times before the offset).
pub fn due_at(t0: Instant, offset_us: u64, at_us: u64) -> Instant {
    t0 + Duration::from_micros(at_us.saturating_sub(offset_us))
}

/// Installs the shim for every lane started from now on (agent `view --netem` and tests only;
/// the product never calls it). Replaces an earlier installation.
pub fn install(cfg: ShimCfg, t0: Instant) {
    let st = Arc::new(ShimState::new(cfg, t0));
    if let Ok(mut s) = STATE.write() {
        *s = Some(st);
        ACTIVE.store(true, Ordering::Release);
    }
}

/// Tests only: removes the shim.
#[cfg(test)]
pub fn uninstall() {
    if let Ok(mut s) = STATE.write() {
        *s = None;
    }
    ACTIVE.store(false, Ordering::Release);
}

/// Whether a shim is installed (false in the product).
pub fn installed() -> bool {
    ACTIVE.load(Ordering::Relaxed)
}

/// Harness tap: the viewer's live lane window line is logged also without
/// `enable-latency-log` (agent `view` only; false in the product).
pub fn set_harness_tap(on: bool) {
    TAP.store(on, Ordering::Relaxed);
}

pub fn harness_tap() -> bool {
    TAP.load(Ordering::Relaxed)
}

/// Threads spawned by the shim since process start (tests).
#[cfg(test)]
pub fn spawned_threads() -> usize {
    SPAWNED.load(Ordering::Relaxed)
}

/// Counters and the release lateness since the last `take_stats`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ShimStats {
    pub fwd_rx: u64,
    pub fwd_drop: u64,
    pub fwd_tx: u64,
    /// Forward datagrams due before the viewer's lane socket had sent anything (nothing to
    /// send them to: discarded, as a NAT would).
    pub fwd_nopeer: u64,
    /// Released datagrams whose `send` failed (forward to the lane socket / ack to the host).
    pub fwd_send_err: u64,
    pub ack_send_err: u64,
    pub ack_rx: u64,
    pub ack_drop: u64,
    pub ack_tx: u64,
    /// Datagrams at H from another source than the host (dropped, not emulated).
    pub foreign: u64,
    /// `LATE_BINS` counts (see `LATE_EDGES_US`).
    pub late_hist: Vec<u64>,
    /// Upper edge of the bin holding the 99th percentile; the largest lateness seen when that
    /// is the overflow bin; None without releases.
    pub late_p99_us: Option<u64>,
    pub late_max_us: u64,
}

/// Drains the installed shim's counters (None when no shim is installed).
pub fn take_stats() -> Option<ShimStats> {
    if !installed() {
        return None;
    }
    let st = STATE.read().ok()?.clone()?;
    Some(st.take_stats())
}

/// Upper edge of the bin holding quantile `q` of `hist`; `max` for the overflow bin.
pub fn hist_quantile_us(hist: &[u64], q: f64, max: u64) -> Option<u64> {
    let total: u64 = hist.iter().sum();
    if total == 0 {
        return None;
    }
    let want = ((total as f64) * q).ceil().max(1.0) as u64;
    let mut acc = 0u64;
    for (i, n) in hist.iter().enumerate() {
        acc += n;
        if acc >= want {
            return Some(LATE_EDGES_US.get(i).copied().unwrap_or(max));
        }
    }
    Some(max)
}

fn late_bin(us: u64) -> usize {
    LATE_EDGES_US
        .iter()
        .position(|e| us < *e)
        .unwrap_or(LATE_EDGES_US.len())
}

/// The shared emulated link: one `Netem`, its time base and the counters.
pub struct ShimState {
    netem: Mutex<Netem>,
    t0: Instant,
    offset_us: u64,
    fwd_rx: AtomicU64,
    fwd_drop: AtomicU64,
    fwd_tx: AtomicU64,
    fwd_nopeer: AtomicU64,
    fwd_send_err: AtomicU64,
    ack_send_err: AtomicU64,
    ack_rx: AtomicU64,
    ack_drop: AtomicU64,
    ack_tx: AtomicU64,
    foreign: AtomicU64,
    late: [AtomicU64; LATE_BINS],
    late_max: AtomicU64,
    /// Tests: every forward verdict as (trace us, bytes, delivered).
    #[cfg(test)]
    fwd_log: Mutex<Vec<(u64, usize, Option<u64>)>>,
}

impl ShimState {
    pub fn new(cfg: ShimCfg, t0: Instant) -> Self {
        let netem = Netem::new(cfg.trace, cfg.seed, cfg.cap, cfg.buffer_ms as f64);
        Self {
            netem: Mutex::new(netem),
            t0,
            offset_us: cfg.offset_us,
            fwd_rx: AtomicU64::new(0),
            fwd_drop: AtomicU64::new(0),
            fwd_tx: AtomicU64::new(0),
            fwd_nopeer: AtomicU64::new(0),
            fwd_send_err: AtomicU64::new(0),
            ack_send_err: AtomicU64::new(0),
            ack_rx: AtomicU64::new(0),
            ack_drop: AtomicU64::new(0),
            ack_tx: AtomicU64::new(0),
            foreign: AtomicU64::new(0),
            late: Default::default(),
            late_max: AtomicU64::new(0),
            #[cfg(test)]
            fwd_log: Mutex::new(Vec::new()),
        }
    }

    /// A host -> viewer datagram of `n` bytes received at `at`: when to release it, or None.
    pub fn fwd(&self, at: Instant, n: usize) -> Option<Instant> {
        self.fwd_rx.fetch_add(1, Ordering::Relaxed);
        let now_us = trace_us(self.t0, self.offset_us, at);
        let v = match self.netem.lock() {
            Ok(mut ne) => ne.down(now_us, n),
            Err(_) => Verdict::Drop,
        };
        #[cfg(test)]
        if let Ok(mut l) = self.fwd_log.lock() {
            l.push((
                now_us,
                n,
                match v {
                    Verdict::Deliver { at_us } => Some(at_us),
                    Verdict::Drop => None,
                },
            ));
        }
        match v {
            Verdict::Deliver { at_us } => Some(due_at(self.t0, self.offset_us, at_us)),
            Verdict::Drop => {
                self.fwd_drop.fetch_add(1, Ordering::Relaxed);
                None
            }
        }
    }

    /// A viewer -> host datagram of `n` bytes received at `at`: when to release it, or None.
    pub fn ack(&self, at: Instant, n: usize) -> Option<Instant> {
        self.ack_rx.fetch_add(1, Ordering::Relaxed);
        let now_us = trace_us(self.t0, self.offset_us, at);
        let v = match self.netem.lock() {
            Ok(mut ne) => ne.up(now_us, n),
            Err(_) => Verdict::Drop,
        };
        match v {
            Verdict::Deliver { at_us } => Some(due_at(self.t0, self.offset_us, at_us)),
            Verdict::Drop => {
                self.ack_drop.fetch_add(1, Ordering::Relaxed);
                None
            }
        }
    }

    fn released(&self, fwd: bool, late_us: u64) {
        if fwd {
            self.fwd_tx.fetch_add(1, Ordering::Relaxed);
        } else {
            self.ack_tx.fetch_add(1, Ordering::Relaxed);
        }
        self.late[late_bin(late_us)].fetch_add(1, Ordering::Relaxed);
        self.late_max.fetch_max(late_us, Ordering::Relaxed);
    }

    pub fn take_stats(&self) -> ShimStats {
        let t = |a: &AtomicU64| a.swap(0, Ordering::Relaxed);
        let late_hist: Vec<u64> = self.late.iter().map(t).collect();
        let late_max_us = t(&self.late_max);
        ShimStats {
            fwd_rx: t(&self.fwd_rx),
            fwd_drop: t(&self.fwd_drop),
            fwd_tx: t(&self.fwd_tx),
            fwd_nopeer: t(&self.fwd_nopeer),
            fwd_send_err: t(&self.fwd_send_err),
            ack_send_err: t(&self.ack_send_err),
            ack_rx: t(&self.ack_rx),
            ack_drop: t(&self.ack_drop),
            ack_tx: t(&self.ack_tx),
            foreign: t(&self.foreign),
            late_p99_us: hist_quantile_us(&late_hist, 0.99, late_max_us),
            late_hist,
            late_max_us,
        }
    }
}

/// The proxy of one lane: the viewer's lane socket sends to and receives from `v_addr`.
pub struct Proxy {
    pub v_addr: SocketAddr,
    /// H's local address (the lane's address as the host sees it; an internet lane's candidate
    /// port).
    pub h_addr: SocketAddr,
    stop: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
}

impl Proxy {
    /// Stops the threads and joins them for up to `JOIN_FOR`; true when all were joined (a late
    /// one is detached: it sees `stop` within one read timeout and ends on its own).
    pub fn shutdown(&mut self) -> bool {
        self.stop.store(true, Ordering::Relaxed);
        // Wake the blocked receive threads (they see `stop` on any datagram).
        if let Ok(w) = UdpSocket::bind(SocketAddr::new(loopback_of(self.v_addr.ip()), 0)) {
            for to in [self.v_addr, local_target(self.h_addr)] {
                let _ = w.send_to(&[0u8], to);
            }
        }
        let end = Instant::now() + JOIN_FOR;
        let mut all = true;
        for t in std::mem::take(&mut self.threads) {
            while !t.is_finished() && Instant::now() < end {
                std::thread::sleep(Duration::from_millis(2));
            }
            if t.is_finished() {
                let _ = t.join();
            } else {
                all = false;
            }
        }
        all
    }
}

impl Drop for Proxy {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Where a local socket reaches `a` (an unspecified bind address is reached on loopback).
fn local_target(a: SocketAddr) -> SocketAddr {
    if a.ip().is_unspecified() {
        SocketAddr::new(loopback_of(a.ip()), a.port())
    } else {
        a
    }
}

/// The loopback address of `ip`'s family.
pub fn loopback_of(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V4(_) => IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V6(_) => IpAddr::V6(Ipv6Addr::LOCALHOST),
    }
}

/// The proxy for a lane about to start, or None when no shim is installed (the product).
pub fn proxy_for(a: &Accepted) -> Result<Option<Proxy>, String> {
    if !installed() {
        return Ok(None);
    }
    let Some(st) = STATE.read().ok().and_then(|s| s.clone()) else {
        return Ok(None);
    };
    Proxy::start(st, a).map(Some)
}

struct Pkt {
    due: Instant,
    data: Vec<u8>,
}

#[derive(Default)]
struct Queues {
    fwd: VecDeque<Pkt>,
    ack: VecDeque<Pkt>,
}

struct Link {
    st: Arc<ShimState>,
    host: SocketAddr,
    q: Mutex<Queues>,
    viewer: Mutex<Option<SocketAddr>>,
    stop: Arc<AtomicBool>,
}

fn same_addr(a: SocketAddr, b: SocketAddr) -> bool {
    hbb_common::try_into_v4(a) == hbb_common::try_into_v4(b)
}

impl Proxy {
    /// Binds V (loopback of the host's family) and H (`a.local`, port 0; not connected: it
    /// sends to `a.host` and keeps only `a.host`'s datagrams) and starts the receive and release
    /// threads.
    pub fn start(st: Arc<ShimState>, a: &Accepted) -> Result<Self, String> {
        let bind = |ip: IpAddr| -> Result<UdpSocket, String> {
            let (s, notes) =
                net::bind(ip, SOCKET_BUF, SOCKET_BUF).map_err(|e| format!("shim bind {ip}: {e}"))?;
            for n in notes {
                log::warn!("UDPVIDEO shim socket option failed: {n}");
            }
            s.set_read_timeout(Some(READ_TIMEOUT))
                .map_err(|e| format!("shim timeout: {e}"))?;
            Ok(s)
        };
        let v = bind(loopback_of(a.host.ip()))?;
        // H is not connected (rx_h filters on the host's address and counts the rest as
        // `foreign`), so `shutdown` can wake its receive thread with a local datagram.
        let h = bind(a.local)?;
        let v_addr = v.local_addr().map_err(|e| e.to_string())?;
        let h_addr = h.local_addr().map_err(|e| e.to_string())?;
        let (v, h) = (Arc::new(v), Arc::new(h));
        let stop = Arc::new(AtomicBool::new(false));
        let link = Arc::new(Link {
            st,
            host: a.host,
            q: Mutex::new(Queues::default()),
            viewer: Mutex::new(None),
            stop: stop.clone(),
        });
        let mut threads = Vec::with_capacity(3);
        let spawn = |name: &str, f: Box<dyn FnOnce() + Send>| -> Result<JoinHandle<()>, String> {
            SPAWNED.fetch_add(1, Ordering::Relaxed);
            std::thread::Builder::new()
                .name(name.to_owned())
                .spawn(f)
                .map_err(|e| format!("shim spawn: {e}"))
        };
        let mut started = || -> Result<(), String> {
            let (s, l) = (h.clone(), link.clone());
            threads.push(spawn("udp-shim-h", Box::new(move || rx_h(&s, &l)))?);
            let (s, l) = (v.clone(), link.clone());
            threads.push(spawn("udp-shim-v", Box::new(move || rx_v(&s, &l)))?);
            let (sh, sv, l) = (h.clone(), v.clone(), link.clone());
            threads.push(spawn("udp-shim-tx", Box::new(move || tx_loop(&sh, &sv, &l)))?);
            Ok(())
        };
        if let Err(e) = started() {
            stop.store(true, Ordering::Relaxed);
            return Err(e);
        }
        log::info!(
            "UDPVIDEO shim lane proxy host={} h={h_addr} v={v_addr}",
            a.host
        );
        Ok(Self {
            v_addr,
            h_addr,
            stop,
            threads,
        })
    }
}

fn rx_h(sock: &UdpSocket, l: &Link) {
    // The emulated network must not wait for the CPU: the host-facing receive and the release
    // thread run at THREAD_PRIORITY_HIGHEST like the viewer's own lane receive thread (same
    // viewer option, enable-udp-video-thread-boost, default on).
    let _boost = crate::platform::windows_net_priority::lane_thread_boost("udp-video-shim-rx");
    let mut buf = vec![0u8; BUF];
    while !l.stop.load(Ordering::Relaxed) {
        let (n, src) = match sock.recv_from(&mut buf) {
            Ok(x) => x,
            Err(e) if net::is_timeout(&e) => continue,
            Err(e) => {
                log::debug!("UDPVIDEO shim recv h: {e}");
                std::thread::sleep(Duration::from_millis(1));
                continue;
            }
        };
        let now = Instant::now();
        if l.stop.load(Ordering::Relaxed) {
            break;
        }
        if !same_addr(src, l.host) {
            l.st.foreign.fetch_add(1, Ordering::Relaxed);
            continue;
        }
        if let Some(due) = l.st.fwd(now, n) {
            if let Ok(mut q) = l.q.lock() {
                q.fwd.push_back(Pkt {
                    due,
                    data: buf[..n].to_vec(),
                });
            }
        }
    }
}

fn rx_v(sock: &UdpSocket, l: &Link) {
    let mut buf = vec![0u8; BUF];
    while !l.stop.load(Ordering::Relaxed) {
        let (n, src) = match sock.recv_from(&mut buf) {
            Ok(x) => x,
            Err(e) if net::is_timeout(&e) => continue,
            Err(e) => {
                log::debug!("UDPVIDEO shim recv v: {e}");
                std::thread::sleep(Duration::from_millis(1));
                continue;
            }
        };
        let now = Instant::now();
        if l.stop.load(Ordering::Relaxed) {
            break;
        }
        // The viewer's lane socket is the first sender; nothing else is forwarded.
        let ok = match l.viewer.lock() {
            Ok(mut p) => match *p {
                Some(v) => v == src,
                None => {
                    *p = Some(src);
                    true
                }
            },
            Err(_) => return,
        };
        if !ok {
            continue;
        }
        if let Some(due) = l.st.ack(now, n) {
            if let Ok(mut q) = l.q.lock() {
                q.ack.push_back(Pkt {
                    due,
                    data: buf[..n].to_vec(),
                });
            }
        }
    }
}

fn tx_loop(h: &UdpSocket, v: &UdpSocket, l: &Link) {
    let _boost = crate::platform::windows_net_priority::lane_thread_boost("udp-video-shim-tx");
    let mut waiter = Waiter::new();
    while !l.stop.load(Ordering::Relaxed) {
        let now = Instant::now();
        let mut due_fwd: Vec<Pkt> = Vec::new();
        let mut due_ack: Vec<Pkt> = Vec::new();
        let next = match l.q.lock() {
            Ok(mut q) => {
                while q.fwd.front().is_some_and(|p| p.due <= now) {
                    due_fwd.extend(q.fwd.pop_front());
                }
                while q.ack.front().is_some_and(|p| p.due <= now) {
                    due_ack.extend(q.ack.pop_front());
                }
                match (q.fwd.front(), q.ack.front()) {
                    (Some(a), Some(b)) => Some(a.due.min(b.due)),
                    (a, b) => a.or(b).map(|p| p.due),
                }
            }
            Err(_) => return,
        };
        if !due_fwd.is_empty() || !due_ack.is_empty() {
            let viewer = l.viewer.lock().ok().and_then(|v| *v);
            for p in due_fwd {
                let at = Instant::now();
                // Before the viewer's first datagram nothing is mapped (a NAT drops it too).
                if let Some(to) = viewer {
                    if v.send_to(&p.data, to).is_err() {
                        l.st.fwd_send_err.fetch_add(1, Ordering::Relaxed);
                    }
                    l.st.released(true, at.saturating_duration_since(p.due).as_micros() as u64);
                } else {
                    l.st.fwd_nopeer.fetch_add(1, Ordering::Relaxed);
                }
            }
            for p in due_ack {
                let at = Instant::now();
                if h.send_to(&p.data, l.host).is_err() {
                    l.st.ack_send_err.fetch_add(1, Ordering::Relaxed);
                }
                l.st.released(false, at.saturating_duration_since(p.due).as_micros() as u64);
            }
            continue;
        }
        let now = Instant::now();
        match next {
            Some(d) if d <= now + NEAR => waiter.wait_until(d.min(now + POLL)),
            Some(d) => std::thread::sleep((d - now - NEAR / 2).min(POLL)),
            None => std::thread::sleep(POLL),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::udp_video::{crypto::SECRET_LEN, trace::Trace};

    fn excerpt(name: &str) -> Trace {
        let (s, e, m) = match name {
            "mg-excerpt" => (
                include_str!("netem_testdata/mg-excerpt.slots.csv"),
                include_str!("netem_testdata/mg-excerpt.events.csv"),
                include_str!("netem_testdata/mg-excerpt.meta.json"),
            ),
            "mb-excerpt" => (
                include_str!("netem_testdata/mb-excerpt.slots.csv"),
                include_str!("netem_testdata/mb-excerpt.events.csv"),
                include_str!("netem_testdata/mb-excerpt.meta.json"),
            ),
            "edge-excerpt" => (
                include_str!("netem_testdata/edge-excerpt.slots.csv"),
                include_str!("netem_testdata/edge-excerpt.events.csv"),
                include_str!("netem_testdata/edge-excerpt.meta.json"),
            ),
            o => panic!("no excerpt {o}"),
        };
        Trace::parse(name, s, e, m).unwrap()
    }

    /// `tr` with `offset_ms` of quiet slots (slot 0's values, no outage) in front and every
    /// event shifted: trace time `t + offset` of the result is trace time `t` of `tr`.
    fn shifted(tr: &Trace, offset_ms: f64) -> Trace {
        let mut out = tr.clone();
        let k = (offset_ms / tr.slot_ms).round() as usize;
        assert!((k as f64 * tr.slot_ms - offset_ms).abs() < 1e-9);
        let mut pre = tr.slots[0].clone();
        pre.outage = 0;
        let mut slots = vec![pre; k];
        for (i, s) in slots.iter_mut().enumerate() {
            s.t_ms = i as f64 * tr.slot_ms;
        }
        for s in &tr.slots {
            let mut s = s.clone();
            s.t_ms += offset_ms;
            slots.push(s);
        }
        out.slots = slots;
        for e in out.events.iter_mut() {
            e.start_ms += offset_ms;
        }
        out.duration_ms += offset_ms;
        out
    }

    struct Head {
        trace: String,
        seed: u64,
        cap: f64,
        buffer_ms: f64,
    }

    fn head(text: &str) -> Head {
        let h = text.lines().next().unwrap().trim_start_matches('#');
        let kv: std::collections::HashMap<&str, &str> =
            h.split_whitespace().filter_map(|p| p.split_once('=')).collect();
        Head {
            trace: kv["trace"].to_owned(),
            seed: kv["seed"].parse().unwrap(),
            cap: kv["cap_scale"].parse().unwrap(),
            buffer_ms: kv["buffer_ms"].parse().unwrap(),
        }
    }

    fn rows(text: &str) -> Vec<(String, u64, usize, String, i64)> {
        text.lines()
            .skip(2)
            .map(|l| l.trim_end_matches('\r'))
            .filter(|l| !l.is_empty())
            .map(|l| {
                let f: Vec<&str> = l.split(',').collect();
                (
                    f[0].to_owned(),
                    f[1].parse().unwrap(),
                    f[2].parse().unwrap(),
                    f[3].to_owned(),
                    f[4].parse().unwrap(),
                )
            })
            .collect()
    }

    /// Replays a `netem_ref.py` vector through a `ShimState` via the instant mapping
    /// (`trace_us` / `due_at`) with trace offset `offset_s`. Returns (rows, max |err| us).
    fn replay(text: &str, offset_s: u64) -> (usize, i64) {
        let h = head(text);
        let offset_us = offset_s * 1_000_000;
        let tr = shifted(&excerpt(&h.trace), (offset_s * 1000) as f64);
        let t0 = Instant::now();
        let st = ShimState::new(
            ShimCfg {
                trace: tr,
                seed: h.seed,
                cap: h.cap,
                buffer_ms: h.buffer_ms as u32,
                offset_us,
            },
            t0,
        );
        let (mut n, mut max_err) = (0usize, 0i64);
        for (i, (dir, send, bytes, verdict, want_at)) in rows(text).into_iter().enumerate() {
            // The row's send happens `send` us after t0 (the run started `offset_s` into the
            // shifted trace, which is the vector's trace time 0).
            let at = t0 + Duration::from_micros(send);
            let got: Option<Instant> = match dir.as_str() {
                "d" => st.fwd(at, bytes),
                "u" => st.ack(at, bytes),
                // Relay rows only keep the emulator's state as in the vector (the shim never
                // relays); they go to the netem directly at the mapped trace time.
                "t" => {
                    let tu = trace_us(t0, offset_us, at);
                    st.netem
                        .lock()
                        .unwrap()
                        .relay_down(tu, bytes)
                        .map(|a| due_at(t0, offset_us, a))
                }
                "v" => {
                    let tu = trace_us(t0, offset_us, at);
                    st.netem
                        .lock()
                        .unwrap()
                        .relay_up(tu)
                        .map(|a| due_at(t0, offset_us, a))
                }
                "r" => continue,
                o => panic!("bad dir {o}"),
            };
            match (verdict.as_str(), got) {
                ("D", None) => {}
                ("A", Some(due)) => {
                    let at_us = due.saturating_duration_since(t0).as_micros() as i64;
                    let err = (at_us - want_at).abs();
                    max_err = max_err.max(err);
                    assert!(err <= 100, "offset {offset_s}: row {i}: want {want_at}, got {at_us}");
                }
                (v, g) => panic!("offset {offset_s}: row {i} ({dir} {send}): want {v}, got {g:?}"),
            }
            n += 1;
        }
        (n, max_err)
    }

    #[test]
    fn b30_tierr_shim_vector_replay() {
        for (name, text) in [
            ("vec-mg", include_str!("netem_testdata/vec-mg.csv")),
            ("vec-mg-buf", include_str!("netem_testdata/vec-mg-buf.csv")),
            ("vec-mb", include_str!("netem_testdata/vec-mb.csv")),
            ("vec-edge", include_str!("netem_testdata/vec-edge.csv")),
        ] {
            for offset_s in [0u64, 280] {
                let (n, err) = replay(text, offset_s);
                println!("{name} offset {offset_s} s: {n} rows, max |err| {err} us");
                assert!(n > 500);
            }
        }
    }

    #[test]
    fn b30_tierr_shim_offset_mapping() {
        let t0 = Instant::now();
        let at = t0 + Duration::from_micros(1_234_567);
        assert_eq!(trace_us(t0, 0, at), 1_234_567);
        assert_eq!(trace_us(t0, 280_000_000, at), 281_234_567);
        // round trip
        for off in [0u64, 5_000_000, 280_000_000] {
            let tu = trace_us(t0, off, at);
            assert_eq!(due_at(t0, off, tu), at);
        }
        // an instant before t0 maps to the offset; a trace time before the offset to t0
        assert_eq!(trace_us(at, 7, t0), 7);
        assert_eq!(due_at(t0, 280_000_000, 1_000_000), t0);
        assert_eq!(due_at(t0, 280_000_000, 280_000_000), t0);
        // histogram quantile edges
        let mut h = vec![0u64; LATE_BINS];
        h[0] = 98;
        h[3] = 1;
        h[LATE_BINS - 1] = 1;
        assert_eq!(hist_quantile_us(&h, 0.99, 50_000), Some(400));
        assert_eq!(hist_quantile_us(&h, 1.0, 50_000), Some(50_000));
        assert_eq!(hist_quantile_us(&vec![0; LATE_BINS], 0.99, 0), None);
        assert_eq!(late_bin(0), 0);
        assert_eq!(late_bin(99), 0);
        assert_eq!(late_bin(100), 1);
        assert_eq!(late_bin(1999), 19);
        assert_eq!(late_bin(2000), 20);
        assert_eq!(late_bin(10_000), LATE_BINS - 1);
    }

    fn lo() -> IpAddr {
        IpAddr::V4(Ipv4Addr::LOCALHOST)
    }

    fn accepted(host: SocketAddr) -> Accepted {
        Accepted {
            local: lo(),
            host,
            secret: [0u8; SECRET_LEN],
            every: 1,
            live: true,
            timeout: Duration::from_secs(1),
            fec: 0,
            wan: None,
        }
    }

    fn sock() -> UdpSocket {
        let (s, _) = net::bind(lo(), SOCKET_BUF, SOCKET_BUF).unwrap();
        s.set_read_timeout(Some(Duration::from_millis(20))).unwrap();
        s
    }

    fn mg_state(t0: Instant) -> Arc<ShimState> {
        let text = include_str!("netem_testdata/vec-mg.csv");
        let h = head(text);
        Arc::new(ShimState::new(
            ShimCfg {
                trace: excerpt(&h.trace),
                seed: h.seed,
                cap: h.cap,
                buffer_ms: h.buffer_ms as u32,
                offset_us: 0,
            },
            t0,
        ))
    }

    fn pct(v: &mut Vec<i64>, q: f64) -> i64 {
        v.sort();
        v[((v.len() - 1) as f64 * q).round() as usize]
    }

    /// One loopback run; set equality and counters are asserted, the timing is returned as
    /// (arrival error p95 us, lateness p99 us, lateness max us).
    fn loopback_attempt(attempt: u32) -> (i64, u64, u64) {
        let host = sock();
        let lane = sock();
        // Blocking receive, ended by a 1-byte sentinel: a Windows UDP socket with SO_RCVTIMEO can
        // lose a datagram that arrives as the timeout fires, which is not the shim's loss.
        lane.set_read_timeout(None).unwrap();
        // The lane starts 50 ms before the trace's 0 so the setup is not in the timing.
        let t0 = Instant::now() + Duration::from_millis(50);
        let st = mg_state(t0);
        let p = Proxy::start(st.clone(), &accepted(host.local_addr().unwrap())).unwrap();
        // The viewer speaks first (the shim learns its address).
        lane.send_to(b"hello", p.v_addr).unwrap();
        let mut b = [0u8; 2048];
        // Through up(): held at least to t0 plus the trace's reverse delay.
        host.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let (_, h_src) = host.recv_from(&mut b).unwrap();
        assert_eq!(h_src, p.h_addr);
        // 3000 datagrams paced as the vector's downlink rows, seq in the first 4 bytes.
        let text = include_str!("netem_testdata/vec-mg.csv");
        let sends: Vec<(u64, usize)> = rows(text)
            .into_iter()
            .filter(|r| r.0 == "d")
            .take(3000)
            .map(|r| (r.1, r.2))
            .collect();
        let rx = {
            let lane = lane.try_clone().unwrap();
            std::thread::spawn(move || {
                let mut got: Vec<(u32, Instant)> = Vec::new();
                let mut buf = [0u8; 2048];
                loop {
                    match lane.recv_from(&mut buf) {
                        Ok((n, _)) if n >= 4 => {
                            got.push((u32::from_le_bytes(buf[..4].try_into().unwrap()), Instant::now()));
                        }
                        Ok(_) => break, // the sentinel
                        Err(_) => {}
                    }
                }
                got
            })
        };
        let mut w = Waiter::new();
        for (i, (send_us, bytes)) in sends.iter().enumerate() {
            w.wait_until(t0 + Duration::from_micros(*send_us));
            let mut d = vec![0u8; *bytes];
            d[..4].copy_from_slice(&(i as u32).to_le_bytes());
            host.send_to(&d, p.h_addr).unwrap();
        }
        // Wait until every datagram is released or dropped, then end the receiver.
        let end = Instant::now() + Duration::from_secs(30);
        while Instant::now() < end {
            let done = st.fwd_tx.load(Ordering::Relaxed) + st.fwd_drop.load(Ordering::Relaxed) + st.fwd_nopeer.load(Ordering::Relaxed);
            if done >= sends.len() as u64 {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        std::thread::sleep(Duration::from_millis(300));
        host.send_to(&[0xff], lane.local_addr().unwrap()).unwrap();
        let got = rx.join().unwrap();
        // The netem's verdicts, in arrival order at H (seq = index).
        let log = st.fwd_log.lock().unwrap().clone();
        assert_eq!(log.len(), sends.len(), "every datagram reached the emulator");
        let want: std::collections::BTreeSet<u32> = log
            .iter()
            .enumerate()
            .filter(|(_, r)| r.2.is_some())
            .map(|(i, _)| i as u32)
            .collect();
        let have: std::collections::BTreeSet<u32> = got.iter().map(|g| g.0).collect();
        let stats = st.take_stats();
        // Delivered = the netem's verdict set, less datagrams whose loopback send failed (counted).
        assert!(have.is_subset(&want), "nothing outside the verdict set arrives");
        let missing: Vec<u32> = want.difference(&have).copied().collect();
        assert_eq!(missing.len() as u64, stats.fwd_send_err, "missing {missing:?} = send errors {}", stats.fwd_send_err);
        let drops = sends.len() - want.len();
        // The same vector rows replayed at their nominal send times: drops differ only where a
        // send landed in another 50 ms slot (informational).
        let mut ne = Netem::new(excerpt("mg-excerpt"), 7, 1.0, 4000.0);
        let nominal_drops = sends
            .iter()
            .filter(|(s, b)| matches!(ne.down(*s, *b), Verdict::Drop))
            .count();
        // Arrival error against the due time.
        let mut errs: Vec<i64> = got
            .iter()
            .map(|(seq, at)| {
                let due = due_at(t0, 0, log[*seq as usize].2.unwrap());
                at.saturating_duration_since(due).as_micros() as i64
                    - due.saturating_duration_since(*at).as_micros() as i64
            })
            .collect();
        let p95 = pct(&mut errs, 0.95);
        let p99_late = stats.late_p99_us.unwrap_or(0);
        println!(
            "loopback fwd: sent {} delivered {} drops {drops} (nominal-time replay {nominal_drops}), arrival err p95 {p95} us, late p99 {p99_late} us max {} us, stats {stats:?}",
            sends.len(),
            have.len(),
            stats.late_max_us
        );
        assert_eq!(stats.fwd_rx as usize, sends.len());
        assert_eq!(stats.fwd_drop as usize, drops);
        assert_eq!(stats.fwd_nopeer, 0, "the viewer spoke first");
        let _ = attempt;
        (p95, p99_late, stats.late_max_us)
    }

    /// Lateness (us) p99 and max of 3000 plain `Waiter::wait_until` calls 2 ms apart in this
    /// thread: what the machine's scheduler allows right now, without the shim.
    fn timer_baseline() -> (i64, i64) {
        let mut w = Waiter::new();
        let t0 = Instant::now() + Duration::from_millis(5);
        let mut late: Vec<i64> = (0..3000u64)
            .map(|i| {
                let due = t0 + Duration::from_millis(2 * i);
                w.wait_until(due);
                Instant::now().saturating_duration_since(due).as_micros() as i64
            })
            .collect();
        let max = *late.iter().max().unwrap();
        (pct(&mut late, 0.99), max)
    }

    /// The loopback timing test. Set equality is asserted on every attempt. Timing must meet
    /// the limits (arrival error p95 <= 1.5 ms, release lateness p99 <= 2000 us) in one of three
    /// attempts; when all three miss, a timer baseline without the shim decides: baseline
    /// p99 > 500 us means the machine cannot hold the timing now (INCONCLUSIVE, printed),
    /// otherwise the shim is too late and the test fails.
    #[test]
    fn b30_tierr_shim_loopback_fwd() {
        let mut misses = Vec::new();
        for attempt in 1..=3 {
            let (p95, p99_late, max) = loopback_attempt(attempt);
            if p95 <= 1500 && p99_late <= 2000 {
                println!("b30_tierr_shim_loopback_fwd: timing ok on attempt {attempt} (p95 {p95} us, late p99 {p99_late} us, max {max} us); earlier misses {misses:?}");
                return;
            }
            misses.push((p95, p99_late, max));
        }
        let (b99, bmax) = timer_baseline();
        if b99 > 500 {
            println!("b30_tierr_shim_loopback_fwd: INCONCLUSIVE timing: 3 attempts missed {misses:?} and the timer baseline without the shim has p99 {b99} us (max {bmax} us) > 500 us: machine loaded; set equality was checked");
            return;
        }
        panic!("shim timing: 3 attempts (arrival p95, late p99, late max) {misses:?} miss p95 <= 1500 / p99 <= 2000 while the timer baseline is p99 {b99} us max {bmax} us");
    }

    #[test]
    fn b30_tierr_shim_ack_path() {
        let host = sock();
        let lane = sock();
        let stranger = sock();
        let t0 = Instant::now();
        let st = mg_state(t0);
        let p = Proxy::start(st.clone(), &accepted(host.local_addr().unwrap())).unwrap();
        let mut b = [0u8; 2048];
        for i in 0..20u8 {
            lane.send_to(&[i; 64], p.v_addr).unwrap();
        }
        let mut seen = Vec::new();
        let end = Instant::now() + Duration::from_secs(3);
        while seen.len() < 20 && Instant::now() < end {
            if let Ok((n, src)) = host.recv_from(&mut b) {
                assert_eq!(n, 64);
                assert_eq!(src, p.h_addr, "the host sees H's address");
                seen.push(b[0]);
            }
        }
        assert_eq!(seen, (0..20u8).collect::<Vec<_>>(), "acks arrive in order, none dropped (no uplink loss)");
        // Through up(): each was held for the trace's reverse delay (> 0 at t=0 of mg).
        let st1 = st.take_stats();
        assert_eq!(st1.ack_rx, 20);
        assert_eq!(st1.ack_tx, 20);
        // Datagrams at H from another source than the host are dropped.
        for _ in 0..5 {
            stranger.send_to(b"spoof", p.h_addr).unwrap();
        }
        // The host's own datagram is forwarded to the lane socket.
        host.send_to(&[9u8; 100], p.h_addr).unwrap();
        lane.set_read_timeout(Some(Duration::from_millis(100))).unwrap();
        let mut got_host = 0;
        let end = Instant::now() + Duration::from_secs(3);
        while Instant::now() < end {
            match lane.recv_from(&mut b) {
                Ok((n, src)) => {
                    assert_eq!(src, p.v_addr);
                    assert_eq!(n, 100, "only the host's datagram arrives");
                    got_host += 1;
                }
                Err(_) if got_host > 0 => break,
                Err(_) => {}
            }
        }
        let st2 = st.take_stats();
        // H takes only the host's datagrams: the 5 others are counted and never forwarded.
        assert_eq!(st2.foreign, 5);
        assert_eq!(st2.fwd_rx, 1);
        assert!(got_host + st2.fwd_drop as usize == 1);
    }

    #[test]
    fn b30_tierr_shim_off_inert() {
        uninstall();
        set_harness_tap(false);
        let before = spawned_threads();
        let host = sock();
        let a = accepted(host.local_addr().unwrap());
        assert!(!installed());
        assert!(proxy_for(&a).unwrap().is_none());
        assert!(!harness_tap());
        assert!(take_stats().is_none());
        assert_eq!(spawned_threads(), before, "no shim thread while off");
    }

    #[test]
    fn b30_tierr_shim_drop_stops() {
        let host = sock();
        let st = mg_state(Instant::now());
        let p = Proxy::start(st, &accepted(host.local_addr().unwrap())).unwrap();
        let mut p = p;
        assert_eq!(p.threads.len(), 3);
        let stop = p.stop.clone();
        let started = Instant::now();
        let joined = p.shutdown();
        let took = started.elapsed();
        assert!(stop.load(Ordering::Relaxed));
        assert!(joined, "every proxy thread joined");
        assert!(took <= JOIN_FOR, "shutdown took {took:?}");
        assert!(p.threads.is_empty());
        drop(p);
        println!("proxy shutdown joined 3 threads in {took:?}");
    }

    /// `install` + `proxy_for` (the path `UdpVideoClient::start` takes), then uninstall.
    #[test]
    fn b30_tierr_shim_install_proxy_for() {
        let host = sock();
        let text = include_str!("netem_testdata/vec-mg.csv");
        let h = head(text);
        install(
            ShimCfg {
                trace: excerpt(&h.trace),
                seed: h.seed,
                cap: 1.0,
                buffer_ms: 4000,
                offset_us: 0,
            },
            Instant::now(),
        );
        assert!(installed());
        let p = proxy_for(&accepted(host.local_addr().unwrap())).unwrap();
        assert!(p.is_some());
        drop(p);
        assert!(take_stats().is_some());
        uninstall();
        assert!(!installed());
    }
}
