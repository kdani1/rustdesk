//! b30 network priority of the UDP video lane, host and viewer (B30-SPEC 1.4), modelled on
//! `windows_gpu_priority.rs`: options, guards that restore on drop, one `LATENCY net_priority`
//! line per lane end, and a `netprio=` session field such as `netprio=thr+tmr+wlan`.
//!
//! | Item | Option (host `Config`, viewer `LocalConfig`, via `udp_video::opt`) | Default |
//! |---|---|---|
//! | Lane thread priority HIGHEST | `enable-udp-video-thread-boost` | on |
//! | Viewer 1 ms timer while a lane is live | `enable-viewer-timer-1ms` | on |
//! | WLAN background scan off (`windows_wlan.rs`) | `enable-wlan-no-bgscan` | on |
//! | Viewer LAN marking: qWAVE `Voice` flow, LAN path only | `enable-viewer-lan-qos` | off |
//! | Internet DSCP (`d`): `AudioVideo` flow + `QOSSetFlow` | `udp-video-wan-dscp` (34/40/46) | flag `d` off |
//! | Received-TOS histogram per 10 s | `udp-video-log-tos` | off |
//!
//! Every failing OS call is logged once and ignored; nothing here blocks start-up (qwave.dll and
//! its exports are loaded at run time). An access-denied qWAVE call is not retried in this
//! process. `d` latches off for the session when the lane goes silent within 3 s of the mark.
//! Other targets get the same API as no-ops.

use crate::udp_video::{net, opt, packet::PathClass};
use hbb_common::log;
use std::{
    io,
    marker::PhantomData,
    net::{SocketAddr, UdpSocket},
    sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering},
    time::{Duration, Instant},
};

/// Host `Config` and viewer `LocalConfig`: "N" leaves the lane threads at their priority.
pub const OPTION_ENABLE_UDP_VIDEO_THREAD_BOOST: &str = "enable-udp-video-thread-boost";
/// Viewer `LocalConfig`: "N" does not hold the 1 ms timer while a lane is live.
pub const OPTION_ENABLE_VIEWER_TIMER_1MS: &str = "enable-viewer-timer-1ms";
/// Host `Config` and viewer `LocalConfig`: "N" leaves WLAN background scans on.
pub const OPTION_ENABLE_WLAN_NO_BGSCAN: &str = "enable-wlan-no-bgscan";
/// Viewer `LocalConfig`: "Y" adds a qWAVE `Voice` flow to a LAN lane's socket.
pub const OPTION_ENABLE_VIEWER_LAN_QOS: &str = "enable-viewer-lan-qos";
/// Host `Config`: the DSCP of flag `d` on an internet lane: 34 (AF41, also when unset), 40, 46.
pub const OPTION_UDP_VIDEO_WAN_DSCP: &str = "udp-video-wan-dscp";
/// Host `Config` and viewer `LocalConfig`: "Y" logs the received TOS bytes every 10 s.
pub const OPTION_UDP_VIDEO_LOG_TOS: &str = "udp-video-log-tos";

/// AF41, the default of `udp-video-wan-dscp`.
pub const WAN_DSCP_DEFAULT: u32 = 34;
/// `d` latches off when the lane goes silent within this time of the mark.
pub const DSCP_SILENCE_LATCH: Duration = Duration::from_secs(3);
/// b30 `d` (review): a marked lane that ends within this long of the mark latches `d` off for
/// its connection too. A path that drops the marked downlink leaves the host hearing the
/// viewer's unmarked pings, so the host sees no silence; the viewer stops the lane after its
/// hold (5 s) or timeout instead: 3 s + 5 s + 2 s of margin.
pub const DSCP_DEATH_LATCH: Duration = Duration::from_secs(10);
/// Received-TOS histogram period.
pub const TOS_LOG_EVERY: Duration = Duration::from_secs(10);

const ERROR_ACCESS_DENIED: u32 = 5;

/// The `udp-video-wan-dscp` value: 34, 40 or 46; unset or anything else means 34 (logged once).
pub fn wan_dscp_value(text: &str) -> u32 {
    match text.trim() {
        "" | "34" => 34,
        "40" => 40,
        "46" => 46,
        other => {
            opt::log_once(&format!(
                "option {OPTION_UDP_VIDEO_WAN_DSCP}=\"{other}\": not 34, 40 or 46, using 34"
            ));
            WAN_DSCP_DEFAULT
        }
    }
}

/// qWAVE traffic types used here (qos2.h `QOS_TRAFFIC_TYPE`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QosTraffic {
    AudioVideo,
    Voice,
}

/// The qWAVE calls, behind a trait so the state machines are tested without the service.
/// Errors are Win32 codes (126: no qwave.dll, 127: missing export, 5: access denied).
pub(crate) trait QosOps: Sync {
    /// A new qWAVE handle with `socket` (connected) added as a non-adaptive flow: the handle and
    /// the flow id. On failure nothing stays open.
    fn add(&self, socket: u64, traffic: QosTraffic) -> Result<(usize, u32), u32>;
    /// `QOSSetFlow(QOSSetOutgoingDSCPValue)`.
    fn set_dscp(&self, handle: usize, flow_id: u32, dscp: u32) -> Result<(), u32>;
    /// `QOSQueryFlow(QOSQueryPacketPriority)`: DSCP and L2 priority.
    fn query(&self, handle: usize, flow_id: u32) -> Result<(u32, u32), u32>;
    /// Closes the handle, which removes its flow.
    fn close(&self, handle: usize);
}

#[cfg(windows)]
fn qwave() -> Option<&'static dyn QosOps> {
    static QWAVE: crate::platform::windows_qos::Qwave = crate::platform::windows_qos::Qwave;
    Some(&QWAVE)
}

#[cfg(not(windows))]
fn qwave() -> Option<&'static dyn QosOps> {
    None
}

/// Process-wide latches: an access-denied qWAVE call is not retried for later lanes.
pub(crate) struct Latches {
    viewer_qos_denied: AtomicBool,
    wan_dscp_denied: AtomicBool,
    /// "Logged once" for each failing kind.
    logged: AtomicU8,
    /// `d` latched off for these host connections (a silence or a lane death soon after the
    /// mark); later lanes of the connection are not marked (`forget_conn_dscp` at its end).
    dscp_latched_conns: std::sync::Mutex<Vec<i32>>,
}

impl Latches {
    pub(crate) const fn new() -> Self {
        Self {
            viewer_qos_denied: AtomicBool::new(false),
            wan_dscp_denied: AtomicBool::new(false),
            logged: AtomicU8::new(0),
            dscp_latched_conns: std::sync::Mutex::new(Vec::new()),
        }
    }

    fn conn_latched(&self, conn: i32) -> bool {
        self.dscp_latched_conns
            .lock()
            .map_or(false, |v| v.contains(&conn))
    }

    fn latch_conn(&self, conn: i32) {
        if let Ok(mut v) = self.dscp_latched_conns.lock() {
            if !v.contains(&conn) {
                v.push(conn);
            }
        }
    }

    fn forget_conn(&self, conn: i32) {
        if let Ok(mut v) = self.dscp_latched_conns.lock() {
            v.retain(|c| *c != conn);
        }
    }

    /// True the first time `kind` (a bit) is logged.
    fn first(&self, kind: u8) -> bool {
        self.logged.fetch_or(kind, Ordering::Relaxed) & kind == 0
    }
}

static LATCHES: Latches = Latches::new();

/// b30 `d`: the host connection `conn` ended; its silence latch goes with it.
pub fn forget_conn_dscp(conn: i32) {
    LATCHES.forget_conn(conn);
}

const LOGGED_VIEWER_QOS: u8 = 0x01;
const LOGGED_WAN_DSCP: u8 = 0x02;
const LOGGED_TOS: u8 = 0x04;
const LOGGED_THREAD: u8 = 0x08;
const LOGGED_TIMER: u8 = 0x10;

/// Logs a failure at warn the first time for its kind, at debug after that.
fn log_failure(latches: &Latches, kind: u8, msg: String) {
    if latches.first(kind) {
        log::warn!("{msg}");
    } else {
        log::debug!("{msg}");
    }
}

/// State of one item for the `netprio=` label.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Part {
    On,
    Failed,
}

fn part_text(name: &str, p: Option<Part>) -> Option<String> {
    match p? {
        Part::On => Some(name.to_owned()),
        Part::Failed => Some(format!("{name}-failed")),
    }
}

// Lane thread boost results per side, for the label: 0 none yet, 1 on, 2 failed, 3 option off.
static THREAD_HOST: AtomicU8 = AtomicU8::new(0);
static THREAD_VIEWER: AtomicU8 = AtomicU8::new(0);
static TIMER_HOLDERS: AtomicUsize = AtomicUsize::new(0);
static TIMER_FAILED: AtomicBool = AtomicBool::new(false);

fn thread_part(host: bool) -> Option<Part> {
    match if host { &THREAD_HOST } else { &THREAD_VIEWER }.load(Ordering::Relaxed) {
        1 => Some(Part::On),
        2 => Some(Part::Failed),
        _ => None,
    }
}

fn timer_part() -> Option<Part> {
    if TIMER_HOLDERS.load(Ordering::Relaxed) > 0 {
        Some(Part::On)
    } else if TIMER_FAILED.load(Ordering::Relaxed) {
        Some(Part::Failed)
    } else {
        None
    }
}

#[cfg(windows)]
fn wlan_part() -> Option<Part> {
    crate::platform::windows_wlan::bgscan_state().map(|ok| if ok { Part::On } else { Part::Failed })
}

#[cfg(not(windows))]
fn wlan_part() -> Option<Part> {
    None
}

/// Internet DSCP (`d`) state of one lane.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DscpState {
    /// Not marked (flag off, or not yet connected).
    Idle,
    /// Marked with this DSCP since `applied_at`.
    On(u32),
    /// A qWAVE call failed: the flow is removed and not retried for this lane.
    Failed(u32),
    /// The lane went silent right after the mark: off for the session.
    Latched,
}

struct DscpCtl {
    dscp: u32,
    state: DscpState,
    flow: Option<(usize, u32)>,
    applied_at: Option<Instant>,
}

impl DscpCtl {
    fn new(dscp: u32) -> Self {
        Self {
            dscp,
            state: DscpState::Idle,
            flow: None,
            applied_at: None,
        }
    }

    fn remove(&mut self, ops: &dyn QosOps) {
        if let Some((h, _)) = self.flow.take() {
            ops.close(h);
        }
        self.applied_at = None;
    }

    fn part(&self) -> Option<String> {
        match self.state {
            DscpState::Idle => None,
            DscpState::On(v) => Some(format!("dscp{v}")),
            DscpState::Failed(_) => Some("dscp-failed".to_owned()),
            DscpState::Latched => Some("dscp-latched".to_owned()),
        }
    }
}

struct TosLog {
    hist: net::TosHistogram,
    since: Instant,
}

/// The network priority of one lane end; drops its qWAVE flows. Declare it before the socket
/// (or drop it first): the flows name the socket.
pub struct LaneNetPriority {
    host: bool,
    conn: i32,
    path: PathClass,
    socket: u64,
    ops: Option<&'static dyn QosOps>,
    latches: &'static Latches,
    lan_qos: Option<(usize, u32)>,
    lan_qos_part: Option<Part>,
    dscp: DscpCtl,
    tos: Option<TosLog>,
    tos_part: Option<Part>,
    /// When the options were last read (`refresh_options`).
    checked_at: Instant,
}

#[cfg(windows)]
fn raw_socket(sock: &UdpSocket) -> u64 {
    use std::os::windows::io::AsRawSocket;
    sock.as_raw_socket()
}

#[cfg(not(windows))]
fn raw_socket(_sock: &UdpSocket) -> u64 {
    0
}

/// Whether the socket behind `raw` is connected (qWAVE needs a destination; the lane connects
/// on HELLO). The socket must be open: `LaneNetPriority` is dropped before it.
#[cfg(windows)]
fn raw_connected(raw: u64) -> bool {
    use std::os::windows::io::FromRawSocket;
    let sock = std::mem::ManuallyDrop::new(unsafe { UdpSocket::from_raw_socket(raw) });
    sock.peer_addr().is_ok()
}

#[cfg(not(windows))]
fn raw_connected(_raw: u64) -> bool {
    false
}

impl LaneNetPriority {
    /// The host lane end (`udp-video-host-rx`). Applies nothing yet on the socket except the
    /// TOS report when `udp-video-log-tos` is "Y"; `d` comes with [`Self::set_wan_dscp`].
    pub fn host(sock: &UdpSocket, path: PathClass, conn: i32) -> Self {
        let mut me = Self::build(
            true,
            conn,
            path,
            raw_socket(sock),
            qwave(),
            &LATCHES,
            false,
            false,
            wan_dscp_value(&opt::get(OPTION_UDP_VIDEO_WAN_DSCP)),
        );
        if opt::get(OPTION_UDP_VIDEO_LOG_TOS) == "Y" {
            me.enable_tos(sock);
        }
        me.log_line();
        me
    }

    /// The viewer lane end (`udp-video-rx`), on its connected socket: the qWAVE `Voice` flow on
    /// a LAN lane when `enable-viewer-lan-qos` is "Y".
    pub fn viewer(sock: &UdpSocket, path: PathClass) -> Self {
        let mut me = Self::build(
            false,
            0,
            path,
            raw_socket(sock),
            qwave(),
            &LATCHES,
            opt::get_local(OPTION_ENABLE_VIEWER_LAN_QOS) == "Y",
            sock.peer_addr().is_ok(),
            WAN_DSCP_DEFAULT,
        );
        if opt::get_local(OPTION_UDP_VIDEO_LOG_TOS) == "Y" {
            me.enable_tos(sock);
        }
        me.log_line();
        me
    }

    #[allow(clippy::too_many_arguments)]
    fn build(
        host: bool,
        conn: i32,
        path: PathClass,
        socket: u64,
        ops: Option<&'static dyn QosOps>,
        latches: &'static Latches,
        viewer_lan_qos: bool,
        connected: bool,
        wan_dscp: u32,
    ) -> Self {
        let mut me = Self {
            host,
            conn,
            path,
            socket,
            ops,
            latches,
            lan_qos: None,
            lan_qos_part: None,
            dscp: DscpCtl::new(wan_dscp),
            tos: None,
            tos_part: None,
            checked_at: Instant::now(),
        };
        if !host && viewer_lan_qos && path == PathClass::Lan {
            me.add_viewer_lan_qos(connected);
        }
        me
    }

    fn add_viewer_lan_qos(&mut self, connected: bool) {
        let Some(ops) = self.ops else {
            return;
        };
        if self.latches.viewer_qos_denied.load(Ordering::Relaxed) {
            // Access denied before in this process: not retried.
            self.lan_qos_part = Some(Part::Failed);
            return;
        }
        if !connected {
            self.lan_qos_part = Some(Part::Failed);
            log_failure(
                self.latches,
                LOGGED_VIEWER_QOS,
                "LATENCY net_priority side=viewer lanqos=failed (socket not connected)".to_owned(),
            );
            return;
        }
        match ops.add(self.socket, QosTraffic::Voice) {
            Ok((h, id)) => {
                self.lan_qos = Some((h, id));
                self.lan_qos_part = Some(Part::On);
                let q = match ops.query(h, id) {
                    Ok((dscp, l2)) => format!("dscp={dscp} l2={l2}"),
                    Err(code) => format!("query=failed({code})"),
                };
                log::info!("LATENCY net qos lane side=viewer flow=Voice {q}");
            }
            Err(code) => {
                self.lan_qos_part = Some(Part::Failed);
                if code == ERROR_ACCESS_DENIED {
                    self.latches
                        .viewer_qos_denied
                        .store(true, Ordering::Relaxed);
                }
                log_failure(
                    self.latches,
                    LOGGED_VIEWER_QOS,
                    format!("LATENCY net_priority side=viewer lanqos=failed({code})"),
                );
            }
        }
    }

    fn enable_tos(&mut self, sock: &UdpSocket) {
        match net::enable_recv_tos(sock) {
            Ok(()) => {
                self.tos = Some(TosLog {
                    hist: net::TosHistogram::new(),
                    since: Instant::now(),
                });
                self.tos_part = Some(Part::On);
            }
            Err(e) => {
                self.tos_part = Some(Part::Failed);
                log_failure(
                    self.latches,
                    LOGGED_TOS,
                    format!("LATENCY net_priority {} tos=failed ({e})", self.side()),
                );
            }
        }
    }

    fn side(&self) -> String {
        if self.host {
            format!("side=host conn={}", self.conn)
        } else {
            "side=viewer".to_owned()
        }
    }

    fn log_line(&self) {
        log::info!(
            "LATENCY net_priority {} path={} {}",
            self.side(),
            self.path.label(),
            self.label()
        );
    }

    /// Flag `d` on or off for this internet lane: an `AudioVideo` flow with
    /// `QOSSetFlow(QOSSetOutgoingDSCPValue)` = `udp-video-wan-dscp`, removed when off or when
    /// the set fails. Cheap when nothing changes, so it can be called on every pass. Never on a
    /// LAN lane; never again after a failure or the silence latch. A synchronous RPC on a change:
    /// call it from the host rx loop only, never the async runtime.
    pub fn set_wan_dscp(&mut self, on: bool) {
        let connected =
            self.dscp.flow.is_some() || (on && self.wants_mark() && raw_connected(self.socket));
        self.set_wan_dscp_at(on, connected, Instant::now());
    }

    fn wants_mark(&self) -> bool {
        self.host
            && self.path != PathClass::Lan
            && self.ops.is_some()
            && self.dscp.state == DscpState::Idle
    }

    fn set_wan_dscp_at(&mut self, on: bool, connected: bool, now: Instant) {
        let Some(ops) = self.ops else {
            return;
        };
        if !self.host || self.path == PathClass::Lan {
            return;
        }
        match (on, self.dscp.state) {
            (true, DscpState::Idle) => {
                if self.latches.wan_dscp_denied.load(Ordering::Relaxed) {
                    self.dscp.state = DscpState::Failed(ERROR_ACCESS_DENIED);
                    return;
                }
                // An earlier lane of this connection latched `d` off: for the session.
                if self.latches.conn_latched(self.conn) {
                    self.dscp.state = DscpState::Latched;
                    log::info!(
                        "LATENCY net_priority {} wan_dscp latched off for this session",
                        self.side()
                    );
                    return;
                }
                if !connected {
                    // Before HELLO: tried again on the next call.
                    return;
                }
                let dscp = self.dscp.dscp;
                let result = ops
                    .add(self.socket, QosTraffic::AudioVideo)
                    .and_then(|(h, id)| {
                        match ops.set_dscp(h, id, dscp) {
                            Ok(()) => Ok((h, id)),
                            Err(code) => {
                                // The set failed: the flow goes, so the lane is unmarked.
                                ops.close(h);
                                Err(code)
                            }
                        }
                    });
                match result {
                    Ok((h, id)) => {
                        self.dscp.flow = Some((h, id));
                        self.dscp.applied_at = Some(now);
                        self.dscp.state = DscpState::On(dscp);
                        let q = match ops.query(h, id) {
                            Ok((d, l2)) => format!("dscp={d} l2={l2}"),
                            Err(code) => format!("query=failed({code})"),
                        };
                        log::info!(
                            "LATENCY net_priority {} wan_dscp={dscp} on flow=AudioVideo {q}",
                            self.side()
                        );
                    }
                    Err(code) => {
                        self.dscp.state = DscpState::Failed(code);
                        if code == ERROR_ACCESS_DENIED {
                            self.latches.wan_dscp_denied.store(true, Ordering::Relaxed);
                        }
                        log_failure(
                            self.latches,
                            LOGGED_WAN_DSCP,
                            format!(
                                "LATENCY net_priority {} wan_dscp={dscp} failed({code}), lane unmarked",
                                self.side()
                            ),
                        );
                    }
                }
            }
            (false, DscpState::On(dscp)) => {
                self.dscp.remove(ops);
                self.dscp.state = DscpState::Idle;
                log::info!("LATENCY net_priority {} wan_dscp={dscp} off", self.side());
            }
            _ => {}
        }
    }

    /// The host found the lane silent (nothing heard since `last_heard`). If that started
    /// within 3 s of the DSCP mark, the mark goes and `d` stays off for this session. Call it
    /// from the same thread as [`Self::set_wan_dscp`].
    pub fn on_silence(&mut self, last_heard: Instant) {
        let (Some(ops), DscpState::On(dscp), Some(at)) =
            (self.ops, self.dscp.state, self.dscp.applied_at)
        else {
            return;
        };
        if last_heard < at + DSCP_SILENCE_LATCH {
            self.dscp.remove(ops);
            self.dscp.state = DscpState::Latched;
            self.latches.latch_conn(self.conn);
            log::warn!(
                "LATENCY net_priority {} wan_dscp={dscp} latched off: lane silent {} ms after the mark",
                self.side(),
                last_heard.saturating_duration_since(at).as_millis()
            );
        }
    }

    /// Whether flag `d` is latched off for this session (after a silence or a failure).
    pub fn wan_dscp_latched(&self) -> bool {
        matches!(self.dscp.state, DscpState::Latched | DscpState::Failed(_))
    }

    /// The `netprio=` session field: the parts applied (`thr`, `tmr`, `wlan`, `lanqos`,
    /// `dscp34`, `tos`), each `-failed` when asked for and refused; `netprio=off` when none.
    pub fn label(&self) -> String {
        let parts: Vec<String> = [
            part_text("thr", thread_part(self.host)),
            if self.host {
                None
            } else {
                part_text("tmr", timer_part())
            },
            part_text("wlan", wlan_part()),
            part_text("lanqos", self.lan_qos_part),
            self.dscp.part(),
            part_text("tos", self.tos_part),
        ]
        .into_iter()
        .flatten()
        .collect();
        if parts.is_empty() {
            "netprio=off".to_owned()
        } else {
            format!("netprio={}", parts.join("+"))
        }
    }

    /// `sock.recv_from(buf)`, counting the received TOS when `udp-video-log-tos` is on (one
    /// `LATENCY net tos` line per 10 s). With the option off it is exactly `recv_from`.
    pub fn recv_from(
        &mut self,
        sock: &UdpSocket,
        buf: &mut [u8],
    ) -> io::Result<(usize, SocketAddr)> {
        self.refresh_options(Instant::now());
        let Some(tos) = self.tos.as_mut() else {
            return sock.recv_from(buf);
        };
        let (n, src, t) = net::recv_from_tos(sock, buf)?;
        tos.hist.record(t);
        let now = Instant::now();
        if now.saturating_duration_since(tos.since) >= TOS_LOG_EVERY {
            let line = tos.hist.summary();
            tos.hist.clear();
            tos.since = now;
            log::info!("LATENCY net tos {} {line}", self.side());
        }
        Ok((n, src))
    }
}

impl LaneNetPriority {
    /// b30 (review, B30-SPEC 4.3): the kill switches of the lane's options within 1 s:
    /// `enable-viewer-lan-qos` not "Y" removes the viewer's LAN flow, `udp-video-log-tos` not
    /// "Y" ends the TOS report (turning either on takes effect on the next lane).
    fn refresh_options(&mut self, now: Instant) {
        if now.saturating_duration_since(self.checked_at) < OPTION_RECHECK {
            return;
        }
        self.checked_at = now;
        if self.tos.is_some() {
            let tos = if self.host {
                opt::get(OPTION_UDP_VIDEO_LOG_TOS)
            } else {
                opt::get_local(OPTION_UDP_VIDEO_LOG_TOS)
            };
            if tos != "Y" {
                self.tos = None;
                self.tos_part = None;
                log::info!("LATENCY net_priority {} tos=off (option)", self.side());
            }
        }
        if !self.host && self.lan_qos.is_some() {
            if opt::get_local(OPTION_ENABLE_VIEWER_LAN_QOS) != "Y" {
                if let (Some(ops), Some((h, _))) = (self.ops, self.lan_qos.take()) {
                    ops.close(h);
                }
                self.lan_qos_part = None;
                log::info!("LATENCY net_priority {} lanqos=off (option)", self.side());
            }
        }
    }
}

impl Drop for LaneNetPriority {
    fn drop(&mut self) {
        let Some(ops) = self.ops else {
            return;
        };
        if let Some((h, _)) = self.lan_qos.take() {
            ops.close(h);
        }
        // b30 `d`: a lane that ends soon after its mark latches `d` off for the connection.
        if let (DscpState::On(dscp), Some(at)) = (self.dscp.state, self.dscp.applied_at) {
            if at.elapsed() < DSCP_DEATH_LATCH {
                self.latches.latch_conn(self.conn);
                log::warn!(
                    "LATENCY net_priority {} wan_dscp={dscp} latched off for the session: lane ended {} ms after the mark",
                    self.side(),
                    at.elapsed().as_millis()
                );
            }
        }
        self.dscp.remove(ops);
    }
}

/// A lane thread's raised priority; the previous one is restored when dropped (on the same
/// thread: not `Send`).
pub struct ThreadBoost {
    #[allow(dead_code)]
    previous: Option<i32>,
    /// The lane guard `lane_thread_boost` returned: its drop ends the thread's lane boost.
    lane: bool,
    _not_send: PhantomData<*const ()>,
}

/// How often a lane end looks at its options again (B30-SPEC 4.3: a kill switch within 1 s).
pub const OPTION_RECHECK: Duration = Duration::from_secs(1);

/// A lane thread's boost: its name (which option it reads), the raised priority while on, and
/// when the option was last read.
struct LaneBoost {
    name: &'static str,
    inner: Option<ThreadBoost>,
    checked: Instant,
}

thread_local! {
    static LANE_BOOST: std::cell::RefCell<Option<LaneBoost>> = const { std::cell::RefCell::new(None) };
}

fn boost_option(name: &str) -> bool {
    let value = if name.starts_with("udp-video-host") {
        opt::get(OPTION_ENABLE_UDP_VIDEO_THREAD_BOOST)
    } else {
        opt::get_local(OPTION_ENABLE_UDP_VIDEO_THREAD_BOOST)
    };
    value != "N"
}

/// The boost of `name` when its option is on (None when off), with the label status.
fn apply_boost(name: &'static str, on: bool) -> Option<ThreadBoost> {
    let status = if name.starts_with("udp-video-host") {
        &THREAD_HOST
    } else {
        &THREAD_VIEWER
    };
    if !on {
        status.store(3, Ordering::Relaxed);
        return None;
    }
    let (boost, ok) = boost_current_thread(name);
    status.store(if ok { 1 } else { 2 }, Ordering::Relaxed);
    Some(boost)
}

/// Raises the calling lane thread to THREAD_PRIORITY_HIGHEST while the guard lives:
/// `udp-video-host-tx` / `udp-video-host-rx` read the host option, other names (the viewer's
/// `udp-video-rx`) the viewer's, `enable-udp-video-thread-boost` ("N": unchanged). The thread's
/// loop calls [`refresh_lane_thread_boost`] each pass, so the option takes effect within 1 s.
pub fn lane_thread_boost(name: &'static str) -> ThreadBoost {
    let inner = apply_boost(name, boost_option(name));
    let old = LANE_BOOST.with(|l| {
        l.borrow_mut().replace(LaneBoost {
            name,
            inner,
            checked: Instant::now(),
        })
    });
    drop(old);
    ThreadBoost {
        previous: None,
        lane: true,
        _not_send: PhantomData,
    }
}

/// b30 (review, B30-SPEC 4.3): the calling lane thread's boost follows its option, read at most
/// once per `OPTION_RECHECK`: "N" restores the previous priority, on again raises it. No-op on a
/// thread without `lane_thread_boost`.
pub fn refresh_lane_thread_boost() {
    let now = Instant::now();
    let dropped = LANE_BOOST.with(|l| {
        let mut l = l.borrow_mut();
        let s = l.as_mut()?;
        if now.saturating_duration_since(s.checked) < OPTION_RECHECK {
            return None;
        }
        s.checked = now;
        let on = boost_option(s.name);
        if on == s.inner.is_some() {
            return None;
        }
        log::info!(
            "LATENCY net_priority thread={} prio={}",
            s.name,
            if on { "on" } else { "off (option)" }
        );
        if on {
            s.inner = apply_boost(s.name, true);
            None
        } else {
            let _ = apply_boost(s.name, false);
            s.inner.take()
        }
    });
    // Restores the previous priority (outside the thread-local borrow).
    drop(dropped);
}

/// THREAD_PRIORITY_HIGHEST (winbase.h).
#[cfg(windows)]
const THREAD_PRIORITY_HIGHEST: i32 = 2;

/// Raises the calling thread to HIGHEST: the guard, and whether the thread now runs at HIGHEST
/// or above. A failure is logged once.
#[cfg(windows)]
fn boost_current_thread(name: &str) -> (ThreadBoost, bool) {
    use windows::Win32::System::Threading::{
        GetCurrentThread, GetThreadPriority, SetThreadPriority, THREAD_PRIORITY,
    };
    // GetThreadPriority's failure value (MAXLONG).
    const THREAD_PRIORITY_ERROR_RETURN: i32 = i32::MAX;
    let none = ThreadBoost {
        previous: None,
        lane: false,
        _not_send: PhantomData,
    };
    let previous = unsafe { GetThreadPriority(GetCurrentThread()) };
    if previous == THREAD_PRIORITY_ERROR_RETURN {
        log_failure(
            &LATCHES,
            LOGGED_THREAD,
            format!("LATENCY net_priority thread={name} prio=failed (GetThreadPriority)"),
        );
        return (none, false);
    }
    if previous >= THREAD_PRIORITY_HIGHEST {
        return (none, true);
    }
    match unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY(THREAD_PRIORITY_HIGHEST)) }
    {
        Ok(()) => (
            ThreadBoost {
                previous: Some(previous),
                lane: false,
                _not_send: PhantomData,
            },
            true,
        ),
        Err(e) => {
            log_failure(
                &LATCHES,
                LOGGED_THREAD,
                format!("LATENCY net_priority thread={name} prio=failed ({e})"),
            );
            (none, false)
        }
    }
}

#[cfg(not(windows))]
fn boost_current_thread(_name: &str) -> (ThreadBoost, bool) {
    (
        ThreadBoost {
            previous: None,
            lane: false,
            _not_send: PhantomData,
        },
        false,
    )
}

impl Drop for ThreadBoost {
    fn drop(&mut self) {
        if self.lane {
            // The thread's lane boost ends (its inner guard restores, outside the borrow).
            let old = LANE_BOOST.with(|l| l.borrow_mut().take());
            drop(old);
        }
        #[cfg(windows)]
        if let Some(previous) = self.previous.take() {
            use windows::Win32::System::Threading::{
                GetCurrentThread, SetThreadPriority, THREAD_PRIORITY,
            };
            let _ = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY(previous)) };
        }
    }
}

/// The 1 ms system timer resolution, held while it lives (viewer, while a lane is live).
pub struct TimerGuard {
    #[cfg(windows)]
    _timer: crate::platform::windows::TimerResolution1ms,
    held: bool,
}

/// b30 (review, B30-SPEC 4.3): `enable-viewer-timer-1ms` is not "N" now (the io_loop drops a
/// held guard within a status tick when it turns "N").
pub fn viewer_timer_option_on() -> bool {
    opt::get_local(OPTION_ENABLE_VIEWER_TIMER_1MS) != "N"
}

/// `timeBeginPeriod(1)` for the viewer while a lane is live, unless `enable-viewer-timer-1ms`
/// is "N" (then None). A refused request is logged once; the guard then holds nothing.
/// None on other targets.
pub fn viewer_timer_guard() -> Option<TimerGuard> {
    #[cfg(windows)]
    {
        if opt::get_local(OPTION_ENABLE_VIEWER_TIMER_1MS) == "N" {
            return None;
        }
        let timer = crate::platform::windows::timer_resolution_1ms();
        let held = timer.is_held();
        if held {
            TIMER_HOLDERS.fetch_add(1, Ordering::Relaxed);
        } else {
            TIMER_FAILED.store(true, Ordering::Relaxed);
            log_failure(
                &LATCHES,
                LOGGED_TIMER,
                "LATENCY net_priority side=viewer tmr=failed (timeBeginPeriod)".to_owned(),
            );
        }
        Some(TimerGuard {
            _timer: timer,
            held,
        })
    }
    #[cfg(not(windows))]
    {
        None
    }
}

impl TimerGuard {
    /// Whether the 1 ms resolution was granted.
    pub fn is_held(&self) -> bool {
        self.held
    }
}

impl Drop for TimerGuard {
    fn drop(&mut self) {
        if self.held {
            // Each held guard added exactly one.
            TIMER_HOLDERS.fetch_sub(1, Ordering::Relaxed);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{atomic::AtomicU32, Mutex};

    /// A qWAVE stand-in: scripted results, call counts, open handles.
    #[derive(Default)]
    struct FakeQos {
        add_err: Option<u32>,
        set_err: Option<u32>,
        adds: AtomicU32,
        sets: AtomicU32,
        closes: AtomicU32,
        open: Mutex<Vec<usize>>,
        next: AtomicUsize,
    }

    impl QosOps for FakeQos {
        fn add(&self, _socket: u64, _traffic: QosTraffic) -> Result<(usize, u32), u32> {
            self.adds.fetch_add(1, Ordering::Relaxed);
            if let Some(code) = self.add_err {
                return Err(code);
            }
            let h = self.next.fetch_add(1, Ordering::Relaxed) + 100;
            self.open.lock().unwrap().push(h);
            Ok((h, 7))
        }
        fn set_dscp(&self, _h: usize, _id: u32, _dscp: u32) -> Result<(), u32> {
            self.sets.fetch_add(1, Ordering::Relaxed);
            self.set_err.map_or(Ok(()), Err)
        }
        fn query(&self, _h: usize, _id: u32) -> Result<(u32, u32), u32> {
            Ok((34, 5))
        }
        fn close(&self, h: usize) {
            self.closes.fetch_add(1, Ordering::Relaxed);
            self.open.lock().unwrap().retain(|x| *x != h);
        }
    }

    fn leak<T>(t: T) -> &'static T {
        Box::leak(Box::new(t))
    }

    fn host(ops: &'static FakeQos, latches: &'static Latches, path: PathClass) -> LaneNetPriority {
        LaneNetPriority::build(true, 9, path, 1, Some(ops), latches, false, true, 34)
    }

    fn viewer(ops: &'static FakeQos, latches: &'static Latches, lan_qos: bool) -> LaneNetPriority {
        LaneNetPriority::build(
            false,
            0,
            PathClass::Lan,
            1,
            Some(ops),
            latches,
            lan_qos,
            true,
            34,
        )
    }

    #[cfg(windows)]
    fn current_priority() -> i32 {
        use windows::Win32::System::Threading::{GetCurrentThread, GetThreadPriority};
        unsafe { GetThreadPriority(GetCurrentThread()) }
    }

    /// The thread boost raises to HIGHEST and restores the previous priority on drop; a thread
    /// already at HIGHEST is left alone (and not lowered on drop).
    #[test]
    fn b30_net_thread_boost_restores_on_drop() {
        std::thread::spawn(|| {
            #[cfg(windows)]
            {
                let before = current_priority();
                assert!(before < THREAD_PRIORITY_HIGHEST);
                {
                    let (_boost, ok) = boost_current_thread("b30-test");
                    assert!(ok);
                    assert_eq!(current_priority(), THREAD_PRIORITY_HIGHEST);
                }
                assert_eq!(current_priority(), before);
                // Already HIGHEST: kept, and still HIGHEST after the guard goes.
                let (outer, _) = boost_current_thread("b30-test");
                {
                    let (inner, ok) = boost_current_thread("b30-test");
                    assert!(ok && inner.previous.is_none());
                }
                assert_eq!(current_priority(), THREAD_PRIORITY_HIGHEST);
                drop(outer);
                assert_eq!(current_priority(), before);
            }
            #[cfg(not(windows))]
            {
                let (_b, ok) = boost_current_thread("b30-test");
                assert!(!ok);
            }
        })
        .join()
        .unwrap();
    }

    /// The timer guard counts its holders for the label and gives the count back on drop.
    #[test]
    fn b30_net_timer_guard_restores_on_drop() {
        let before = TIMER_HOLDERS.load(Ordering::Relaxed);
        let guard = TimerGuard {
            #[cfg(windows)]
            _timer: crate::platform::windows::timer_resolution_1ms(),
            held: true,
        };
        TIMER_HOLDERS.fetch_add(1, Ordering::Relaxed);
        assert_eq!(timer_part(), Some(Part::On));
        drop(guard);
        assert_eq!(TIMER_HOLDERS.load(Ordering::Relaxed), before);
    }

    /// The lane's qWAVE flows close when the guard drops.
    #[test]
    fn b30_net_flows_close_on_drop() {
        let ops = leak(FakeQos::default());
        let latches = leak(Latches::new());
        let mut h = host(ops, latches, PathClass::WanV4);
        h.set_wan_dscp_at(true, true, Instant::now());
        let v = viewer(ops, latches, true);
        assert_eq!(ops.open.lock().unwrap().len(), 2);
        drop(h);
        drop(v);
        assert!(ops.open.lock().unwrap().is_empty());
        assert_eq!(ops.closes.load(Ordering::Relaxed), 2);
    }

    /// A missing QOSSetFlow export (127), or qwave.dll missing (126), only leaves `d` failed:
    /// the lane starts, the flow is removed, and it is not tried again.
    #[test]
    fn b30_net_missing_qwave_export_does_not_stop_startup() {
        for code in [127u32, 126] {
            let ops = leak(FakeQos {
                set_err: (code == 127).then_some(127),
                add_err: (code == 126).then_some(126),
                ..Default::default()
            });
            let latches = leak(Latches::new());
            let mut h = host(ops, latches, PathClass::WanV4);
            h.set_wan_dscp_at(true, true, Instant::now());
            assert_eq!(h.dscp.state, DscpState::Failed(code));
            assert!(
                ops.open.lock().unwrap().is_empty(),
                "flow removed after the failed set"
            );
            assert!(h.label().contains("dscp-failed"), "{}", h.label());
            h.set_wan_dscp_at(true, true, Instant::now());
            assert_eq!(ops.adds.load(Ordering::Relaxed), 1, "not retried");
            assert!(h.wan_dscp_latched());
        }
        // No qWAVE at all (other targets): nothing happens.
        let mut none = LaneNetPriority::build(
            true,
            1,
            PathClass::WanV4,
            1,
            None,
            leak(Latches::new()),
            false,
            true,
            34,
        );
        none.set_wan_dscp_at(true, true, Instant::now());
        assert_eq!(none.dscp.state, DscpState::Idle);
    }

    /// Access denied on the viewer's LAN flow: `lanqos-failed`, and no later lane in this
    /// process asks again.
    #[test]
    fn b30_net_viewer_access_denied_logged_failed_not_retried() {
        let ops = leak(FakeQos {
            add_err: Some(ERROR_ACCESS_DENIED),
            ..Default::default()
        });
        let latches = leak(Latches::new());
        let v = viewer(ops, latches, true);
        assert_eq!(v.lan_qos_part, Some(Part::Failed));
        assert!(v.label().contains("lanqos-failed"), "{}", v.label());
        let again = viewer(ops, latches, true);
        assert!(again.label().contains("lanqos-failed"));
        assert_eq!(ops.adds.load(Ordering::Relaxed), 1, "not retried");
        // Another error is not latched for the process.
        let ops = leak(FakeQos {
            add_err: Some(10022),
            ..Default::default()
        });
        let latches = leak(Latches::new());
        let _ = viewer(ops, latches, true);
        let _ = viewer(ops, latches, true);
        assert_eq!(ops.adds.load(Ordering::Relaxed), 2);
        // Access denied on the host's DSCP: the same, for later lanes.
        let ops = leak(FakeQos {
            set_err: Some(ERROR_ACCESS_DENIED),
            ..Default::default()
        });
        let latches = leak(Latches::new());
        let mut a = host(ops, latches, PathClass::WanV4);
        a.set_wan_dscp_at(true, true, Instant::now());
        let mut b = host(ops, latches, PathClass::WanV4);
        b.set_wan_dscp_at(true, true, Instant::now());
        assert_eq!(ops.adds.load(Ordering::Relaxed), 1);
        assert!(b.label().contains("dscp-failed"));
    }

    /// Viewer LAN marking only with its option and only on a LAN lane.
    #[test]
    fn b30_net_viewer_lan_qos_gates() {
        let ops = leak(FakeQos::default());
        let latches = leak(Latches::new());
        let off = viewer(ops, latches, false);
        assert_eq!(off.lan_qos_part, None);
        let wan = LaneNetPriority::build(
            false,
            0,
            PathClass::WanV4,
            1,
            Some(ops),
            latches,
            true,
            true,
            34,
        );
        assert_eq!(wan.lan_qos_part, None);
        assert_eq!(ops.adds.load(Ordering::Relaxed), 0);
        let on = viewer(ops, latches, true);
        assert_eq!(on.lan_qos_part, Some(Part::On));
        assert!(on.label().contains("lanqos"));
    }

    /// `d`: marks on an internet lane once connected, toggles with the flag, never on the LAN,
    /// and latches off for the session when the lane goes silent within 3 s of the mark.
    #[test]
    fn b30_net_wan_dscp_latch() {
        let ops = leak(FakeQos::default());
        let latches = leak(Latches::new());
        let t0 = Instant::now();
        // LAN: never.
        let mut lan = host(ops, latches, PathClass::Lan);
        lan.set_wan_dscp_at(true, true, t0);
        assert_eq!(ops.adds.load(Ordering::Relaxed), 0);
        assert_eq!(lan.label().contains("dscp"), false);
        let mut h = host(ops, latches, PathClass::WanV4);
        // Not connected yet: waits.
        h.set_wan_dscp_at(true, false, t0);
        assert_eq!(h.dscp.state, DscpState::Idle);
        h.set_wan_dscp_at(true, true, t0);
        assert_eq!(h.dscp.state, DscpState::On(34));
        assert!(h.label().contains("dscp34"), "{}", h.label());
        // Idempotent while on.
        h.set_wan_dscp_at(true, true, t0);
        assert_eq!(ops.adds.load(Ordering::Relaxed), 1);
        // Flag off removes, on again re-marks.
        h.set_wan_dscp_at(false, true, t0);
        assert_eq!(h.dscp.state, DscpState::Idle);
        assert!(ops.open.lock().unwrap().is_empty());
        let t1 = t0 + Duration::from_secs(10);
        h.set_wan_dscp_at(true, true, t1);
        assert_eq!(ops.adds.load(Ordering::Relaxed), 2);
        // Silence that started 5 s after the mark: not the mark's doing.
        h.on_silence(t1 + Duration::from_secs(5));
        assert_eq!(h.dscp.state, DscpState::On(34));
        // A new mark, then silence 1 s later: latched for the session.
        h.set_wan_dscp_at(false, true, t1);
        let t2 = t1 + Duration::from_secs(20);
        h.set_wan_dscp_at(true, true, t2);
        h.on_silence(t2 + Duration::from_secs(1));
        assert_eq!(h.dscp.state, DscpState::Latched);
        assert!(h.wan_dscp_latched());
        assert!(ops.open.lock().unwrap().is_empty(), "the mark is removed");
        assert!(h.label().contains("dscp-latched"), "{}", h.label());
        let adds = ops.adds.load(Ordering::Relaxed);
        h.set_wan_dscp_at(true, true, t2 + Duration::from_secs(60));
        h.set_wan_dscp_at(false, true, t2 + Duration::from_secs(61));
        h.set_wan_dscp_at(true, true, t2 + Duration::from_secs(62));
        assert_eq!(
            ops.adds.load(Ordering::Relaxed),
            adds,
            "latched: never marked again"
        );
    }

    /// Review: the `d` latch is per connection, not per lane: the next lane of a connection
    /// whose lane went silent after the mark, or ended within `DSCP_DEATH_LATCH` of it (the
    /// viewer stopped hearing the marked downlink), is not marked; another connection is, and
    /// the latch ends with the connection.
    #[test]
    fn b30_net_wan_dscp_latch_per_connection() {
        let ops = leak(FakeQos::default());
        let latches = leak(Latches::new());
        let t0 = Instant::now();
        let lane = |conn: i32| {
            LaneNetPriority::build(true, conn, PathClass::WanV4, 1, Some(ops), latches, false, true, 34)
        };
        // Host-side silence 1 s after the mark.
        let mut a = lane(5);
        a.set_wan_dscp_at(true, true, t0);
        a.on_silence(t0 + Duration::from_secs(1));
        drop(a);
        let mut a2 = lane(5);
        a2.set_wan_dscp_at(true, true, t0);
        assert_eq!(a2.dscp.state, DscpState::Latched);
        assert_eq!(ops.adds.load(Ordering::Relaxed), 1);
        // Another connection is marked.
        let mut b = lane(6);
        b.set_wan_dscp_at(true, true, Instant::now());
        assert_eq!(b.dscp.state, DscpState::On(34));
        // Its lane dies right after the mark (no host-side silence): latched for it too.
        drop(b);
        let mut b2 = lane(6);
        b2.set_wan_dscp_at(true, true, Instant::now());
        assert_eq!(b2.dscp.state, DscpState::Latched);
        // A lane unmarked by the flag before it ends latches nothing.
        let mut c = lane(7);
        c.set_wan_dscp_at(true, true, Instant::now());
        c.set_wan_dscp_at(false, true, Instant::now());
        drop(c);
        assert!(!latches.conn_latched(7));
        // The connection's end clears it.
        latches.forget_conn(5);
        let mut a3 = lane(5);
        a3.set_wan_dscp_at(true, true, Instant::now());
        assert_eq!(a3.dscp.state, DscpState::On(34));
        a3.set_wan_dscp_at(false, true, Instant::now());
    }

    #[test]
    fn b30_net_wan_dscp_option_values() {
        assert_eq!(wan_dscp_value(""), 34);
        assert_eq!(wan_dscp_value("34"), 34);
        assert_eq!(wan_dscp_value(" 40 "), 40);
        assert_eq!(wan_dscp_value("46"), 46);
        assert_eq!(wan_dscp_value("48"), 34);
        assert_eq!(wan_dscp_value("x"), 34);
    }

    #[test]
    fn b30_net_label_parts() {
        let ops = leak(FakeQos::default());
        let latches = leak(Latches::new());
        let h = host(ops, latches, PathClass::Lan);
        let l = h.label();
        assert!(l.starts_with("netprio="), "{l}");
        assert!(
            !l.contains("lanqos") && !l.contains("dscp") && !l.contains("tmr"),
            "{l}"
        );
        assert_eq!(
            part_text("thr", Some(Part::Failed)).as_deref(),
            Some("thr-failed")
        );
        assert_eq!(part_text("thr", None), None);
    }

    /// With `udp-video-log-tos` off, `recv_from` is the socket's own.
    #[test]
    fn b30_net_recv_from_passthrough() {
        let ops = leak(FakeQos::default());
        let latches = leak(Latches::new());
        let rx = UdpSocket::bind("127.0.0.1:0").unwrap();
        let tx = UdpSocket::bind("127.0.0.1:0").unwrap();
        let mut v = viewer(ops, latches, false);
        tx.send_to(b"abc", rx.local_addr().unwrap()).unwrap();
        rx.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut buf = [0u8; 16];
        let (n, src) = v.recv_from(&rx, &mut buf).unwrap();
        assert_eq!((&buf[..n], src), (&b"abc"[..], tx.local_addr().unwrap()));
        // And with it on, the histogram counts.
        v.enable_tos(&rx);
        tx.send_to(b"de", rx.local_addr().unwrap()).unwrap();
        let (n, _) = v.recv_from(&rx, &mut buf).unwrap();
        assert_eq!(n, 2);
        if cfg!(windows) {
            assert_eq!(v.tos.as_ref().map(|t| t.hist.total()), Some(1));
        }
    }
}
