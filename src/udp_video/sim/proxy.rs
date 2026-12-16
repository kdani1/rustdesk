//! The loopback impairment proxy (harness/DESIGN.md 2.3): socket H faces the host, socket V the
//! viewer. A datagram the host sends to H goes through `Netem::down` and leaves V for the
//! viewer at its arrival time; one the viewer sends to V goes through `Netem::up` and leaves H.
//! The emulator keeps each direction in order (FIFO), so each has a plain queue; one release
//! thread sends what is due, a high-resolution wait for the near ones, and records how late each
//! release was (`sched_late_us`, the run's validity).

use super::metrics::Metrics;
use crate::udp_video::{
    net,
    netem::{Netem, Verdict},
    pacing::Waiter,
};
use hbb_common::log;
use std::{
    collections::VecDeque,
    io,
    net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

const BUF: usize = 2048;
const SOCKET_BUF: usize = 4 * 1024 * 1024;
/// Longest sleep of the release thread while nothing is due soon: new datagrams are found at
/// most this late, and every emulated one-way delay is longer.
const POLL: Duration = Duration::from_micros(400);
/// Within this of a due time the release thread uses the spin-tail waiter.
const NEAR: Duration = Duration::from_micros(1500);

struct Pkt {
    due: Instant,
    data: Vec<u8>,
}

#[derive(Default)]
struct Queues {
    down: VecDeque<Pkt>,
    up: VecDeque<Pkt>,
}

struct Shared {
    t0: Instant,
    netem: Arc<Mutex<Netem>>,
    q: Mutex<Queues>,
    host: Mutex<Option<SocketAddr>>,
    viewer: Mutex<Option<SocketAddr>>,
    stop: AtomicBool,
    metrics: Arc<Mutex<Metrics>>,
}

pub struct Proxy {
    /// Where the viewer sends (its lane's "host" address).
    pub v_addr: SocketAddr,
    /// Where the host sends (its lane's viewer address, the WAN candidate port).
    pub h_addr: SocketAddr,
    shared: Arc<Shared>,
}

fn lo() -> IpAddr {
    IpAddr::V4(Ipv4Addr::LOCALHOST)
}

impl Proxy {
    pub fn start(
        netem: Arc<Mutex<Netem>>,
        t0: Instant,
        metrics: Arc<Mutex<Metrics>>,
    ) -> io::Result<Self> {
        let bind = || -> io::Result<UdpSocket> {
            let (s, notes) = net::bind(lo(), SOCKET_BUF, SOCKET_BUF)?;
            for n in notes {
                log::warn!("LANESIM proxy socket option failed: {n}");
            }
            s.set_read_timeout(Some(Duration::from_millis(50)))?;
            Ok(s)
        };
        let h = Arc::new(bind()?);
        let v = Arc::new(bind()?);
        let (h_addr, v_addr) = (h.local_addr()?, v.local_addr()?);
        let shared = Arc::new(Shared {
            t0,
            netem,
            q: Mutex::new(Queues::default()),
            host: Mutex::new(None),
            viewer: Mutex::new(None),
            stop: AtomicBool::new(false),
            metrics,
        });
        for down in [true, false] {
            let (sock, sh) = (if down { h.clone() } else { v.clone() }, shared.clone());
            std::thread::Builder::new()
                .name(if down { "sim-proxy-h" } else { "sim-proxy-v" }.to_owned())
                .spawn(move || rx_loop(&sock, &sh, down))?;
        }
        {
            let sh = shared.clone();
            std::thread::Builder::new()
                .name("sim-proxy-tx".to_owned())
                .spawn(move || tx_loop(&h, &v, &sh))?;
        }
        Ok(Self {
            v_addr,
            h_addr,
            shared,
        })
    }

    /// The host lane's socket (also learned from its datagrams).
    pub fn set_host(&self, a: SocketAddr) {
        if let Ok(mut h) = self.shared.host.lock() {
            *h = Some(a);
        }
    }

    pub fn stop(&self) {
        self.shared.stop.store(true, Ordering::Relaxed);
    }
}

fn rx_loop(sock: &UdpSocket, sh: &Shared, down: bool) {
    let mut buf = vec![0u8; BUF];
    while !sh.stop.load(Ordering::Relaxed) {
        let (n, src) = match sock.recv_from(&mut buf) {
            Ok(x) => x,
            Err(e) if net::is_timeout(&e) => continue,
            Err(e) => {
                // A closed peer port (ICMP reset) is not fatal for a proxy.
                log::debug!("LANESIM proxy recv: {e}");
                std::thread::sleep(Duration::from_millis(1));
                continue;
            }
        };
        let now = Instant::now();
        let now_us = now.saturating_duration_since(sh.t0).as_micros() as u64;
        let peer = if down { &sh.host } else { &sh.viewer };
        if let Ok(mut p) = peer.lock() {
            if *p != Some(src) {
                *p = Some(src);
            }
        }
        let verdict = match sh.netem.lock() {
            Ok(mut ne) => {
                if down {
                    ne.down(now_us, n)
                } else {
                    ne.up(now_us, n)
                }
            }
            Err(_) => return,
        };
        if let Verdict::Deliver { at_us } = verdict {
            let pkt = Pkt {
                due: sh.t0 + Duration::from_micros(at_us),
                data: buf[..n].to_vec(),
            };
            if let Ok(mut q) = sh.q.lock() {
                if down {
                    q.down.push_back(pkt);
                } else {
                    q.up.push_back(pkt);
                }
            }
        }
    }
}

fn tx_loop(h: &UdpSocket, v: &UdpSocket, sh: &Shared) {
    let mut waiter = Waiter::new();
    let mut late: Vec<u32> = Vec::with_capacity(1 << 16);
    let mut delivered: Vec<(u64, usize)> = Vec::with_capacity(1 << 12);
    while !sh.stop.load(Ordering::Relaxed) {
        let now = Instant::now();
        let mut due_down: Vec<Pkt> = Vec::new();
        let mut due_up: Vec<Pkt> = Vec::new();
        let next = match sh.q.lock() {
            Ok(mut q) => {
                while q.down.front().is_some_and(|p| p.due <= now) {
                    due_down.extend(q.down.pop_front());
                }
                while q.up.front().is_some_and(|p| p.due <= now) {
                    due_up.extend(q.up.pop_front());
                }
                match (q.down.front(), q.up.front()) {
                    (Some(a), Some(b)) => Some(a.due.min(b.due)),
                    (a, b) => a.or(b).map(|p| p.due),
                }
            }
            Err(_) => return,
        };
        if !due_down.is_empty() || !due_up.is_empty() {
            let viewer = sh.viewer.lock().ok().and_then(|v| *v);
            let host = sh.host.lock().ok().and_then(|h| *h);
            for p in due_down {
                let at = Instant::now();
                late.push(at.saturating_duration_since(p.due).as_micros().min(u32::MAX as u128) as u32);
                // Before the viewer's first datagram nothing is mapped (a NAT drops it too).
                if let Some(to) = viewer {
                    let _ = v.send_to(&p.data, to);
                    delivered.push((
                        at.saturating_duration_since(sh.t0).as_micros() as u64,
                        p.data.len(),
                    ));
                }
            }
            for p in due_up {
                let at = Instant::now();
                late.push(at.saturating_duration_since(p.due).as_micros().min(u32::MAX as u128) as u32);
                if let Some(to) = host {
                    let _ = h.send_to(&p.data, to);
                }
            }
            if delivered.len() >= 1024 || late.len() >= 1 << 15 {
                flush(sh, &mut late, &mut delivered);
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
    flush(sh, &mut late, &mut delivered);
}

fn flush(sh: &Shared, late: &mut Vec<u32>, delivered: &mut Vec<(u64, usize)>) {
    if let Ok(mut m) = sh.metrics.lock() {
        m.late_us.append(late);
        for (t, b) in delivered.drain(..) {
            m.on_wire(t, b);
        }
    }
}
