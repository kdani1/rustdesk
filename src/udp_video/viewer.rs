//! Viewer end of the UDP video lane: shadow probe (M19) and live video (M20).
//!
//! - The viewer advertises `LoginRequest.udp_video_version` ([`advertised_version`], 5: live
//!   mode with EPOCH markers, FEC parity shards and RECOVERY_POINT frames too) on Windows, for
//!   remote control, unless `enable-udp-video` is `N`.
//! - RFI (M22): a display broken by a loss resumes at a key frame or at a frame the host flagged
//!   `RECOVERY_POINT` (the receive thread's loss gate and the io_loop both take either); the host
//!   flags one only for this viewer's own loss, so it never references a frame the viewer lacks.
//! - FEC (M21): the receive thread takes parity shards whenever they come and rebuilds lost
//!   fragments at once (`fragment::Reassembler::push_parity`); the window line splits losses
//!   into recovered (`fec_rec`) and unrecoverable (`fec_unrec`).
//! - On the host's offer, [`ViewerLane::on_offer`] checks it and starts a [`UdpVideoClient`]:
//!   a socket bound to the session's own local TCP address (never the wildcard), connected to
//!   the host's offered address, and one receive thread. The thread sends HELLO every 20 ms for
//!   up to 1 s; on HELLO_ACK the io_loop sends READY over TCP. Then it pings every 200 ms and
//!   reassembles frames; it parses each complete one on the thread (so the io_loop does no
//!   full-frame parse) and hands it, stamped, through a tokio mpsc to a `select!` branch of the
//!   io_loop.
//! - Shadow: the io_loop pairs UDP and TCP copies by pts ([`super::shadow::ShadowMatcher`]) and
//!   logs a `UDPVIDEO viewer` line every 5 s. UDP copies are never decoded or shown.
//! - Live: the receive thread reassembles with the loss gate on (after a loss no frame reaches
//!   the io_loop until a key frame), reports losses, ACKs every display's progress over UDP
//!   (the host's send window and QoS signal), and gives up when the host is silent for the
//!   offer's `timeout_ms`. The io_loop ([`ViewerLane`]) holds UDP frames until it read the
//!   ACTIVE marker and the SwitchDisplay of their epoch (the one right after an EPOCH marker)
//!   on TCP, feeds them to the same video frame handling as TCP frames (decoder queue, M4
//!   pacer, M5 fps control, latency stats), asks the host for a key frame while a display is
//!   broken (`UdpVideoFeedback`: at once, then again every `kf_retry` until one arrives), and
//!   asks it to stop the lane (`KindRequestStop`) when a display stays broken for 1 s, frames
//!   are held (for ACTIVE or a SwitchDisplay) for 1 s, frames arrive for 1 s but only of an
//!   ended epoch, or the thread gave up. The host's in-band STOP says which frames went over UDP last, so
//!   the TCP stream after it is decoded only from a key frame if any of them did not arrive.
//!
//! Dropping the client (STOP from the host, a refused handshake, the end of the io_loop round)
//! stops the thread within 100 ms and closes the socket.
//!
//! b30 (B30-SPEC 1.1-1.3, 2.2, 3 "Area 3"): the viewer advertises lane v8
//! (`caps::VIEWER_CAPS_VERSION`) and echoes the host's offered caps in READY minus its veto
//! (`udp-video-viewer-caps-off`); the host's `Profile` datagram says which are active (0 after
//! 3 s of hearing the host without one). Every lane feature runs only on an internet lane and
//! with its bit active: `h` (watchdog re-requests at 250/500/1000/2000 ms, stop after 5 s, hold
//! through 5 s of silence), `u` (`Repair` on the lane twice, 5 ms apart, besides the TCP
//! request), `k` (pings every 20 ms; the viewer's own `k` only against a pre-b30 host), `n`
//! (`Nack` twice 3 ms apart for the holes `fragment::Reassembler::nack_candidates` names, type 12
//! into `push_retx`), `o` (`FrameTiming` per completed frame) and `i` (`input::LaneInput`, one
//! per session round). The viewer-only flags (`p`, `j`, `k`) come from
//! `udp-video-viewer-flags[-b]` and the profile ([`ViewerLane::viewer_flags`]). With no caps
//! offered or every bit vetoed the lane behaves as in b27.

use super::{
    caps::{
        caps_of_letters, letters_of_caps, ViewerFlags, CAP_HOLD, CAP_INPUT, CAP_KEEPALIVE,
        CAP_NACK, CAP_REPAIR, CAP_TIMING, OPTION_VIEWER_AB, OPTION_VIEWER_CAPS_OFF,
        OPTION_VIEWER_FLAGS, OPTION_VIEWER_FLAGS_B, VIEWER_CAPS_VERSION,
    },
    crypto::{Role, SECRET_LEN},
    fragment::{Event, LossStats, ReassemblyConfig},
    fec,
    host::{
        DEFAULT_TIMEOUT, LANE_VERSION, LIVE_LANE_VERSION, TIMEOUT_RANGE_MS, VIEWER_RFI_VERSION,
    },
    input::{InputLink, LaneInput},
    lane::{DropStats, LaneReceiver, LaneSender, Received},
    nack::{NackLatch, Resends, RttWindow, NACK_REPEAT},
    net::{self, LaneClock, ReadTimeout},
    packet::{
        Ack, FrameTiming, Inner, Nack, PathClass, Repair, ACK_NO_FRAME, FLAG_GDR_START, FLAG_KEY,
        FLAG_RECOVERY_POINT, OUTER_LEN, PROFILE_A, PROFILE_B, REPAIR_RFI, TAG_LEN,
        TIMING_FEC_USED, TIMING_RETX_USED, VIDEO_OVERHEAD,
    },
    shadow::{Samples, ShadowMatcher},
};
use crate::platform::windows_net_priority::{lane_thread_boost, LaneNetPriority};
use base::{
    config::keys,
    message_proto::{
        message, udp_video_control, udp_video_offer, Message, Misc, UdpVideoControl,
        UdpVideoFeedback, UdpVideoOffer, VideoFrame,
    },
};
use crate::video_feedback::viewer::{LostRange, UdpCounts};
use hbb_common::{log, protobuf::Message as _, rendezvous_proto::ConnType, tokio::sync::mpsc};
use std::{
    collections::VecDeque,
    net::{IpAddr, SocketAddr, UdpSocket},
    sync::{
        atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const HELLO_EVERY: Duration = Duration::from_millis(20);
const HELLO_FOR: Duration = Duration::from_secs(1);
/// Internet lane (M24): the host starts punching only once the candidate crossed the session
/// stream, so HELLOs go on longer (inside the host's 6 s handshake).
const HELLO_FOR_WAN: Duration = Duration::from_secs(3);
const PING_EVERY: Duration = Duration::from_millis(200);
/// Live: every display's ACK is repeated this often even without progress.
const ACK_EVERY: Duration = Duration::from_millis(50);
const WINDOW: Duration = Duration::from_secs(5);
const RECV_BUF: usize = 2048;
/// Shadow frames are unpaced and share the link with the full TCP copy, so a big frame can
/// take well over the live lane's 50 ms to arrive whole. A slow but complete frame must still
/// be delivered and paired (a late one shows as a negative ahead sample), not counted as lost.
const SHADOW_FRAME_TIMEOUT: Duration = Duration::from_millis(500);
/// Live: receive errors in a row that end the lane.
const RECV_ERRORS_MAX: u32 = 5;
/// Live: UDP frames held for ACTIVE or a SwitchDisplay, at most; an overflow is a loss.
const HOLD_MAX: usize = 32;
/// Live: a display broken this long after a loss (no key frame), or frames waiting this long
/// for ACTIVE, and the viewer asks the host to stop the lane.
pub const WATCHDOG: Duration = Duration::from_secs(1);
/// Loss ranges kept for the per-frame feedback between two batches (a batch carries 16).
const FEEDBACK_LOST_MAX: usize = 32;
/// Live: while a display waits for a key frame, the request is repeated this long after the
/// last one (the key frame or its request may be lost too). Losses in between ask nothing: the
/// key frame already asked for repairs them. About 2.5x the usual request-to-IDR time on a LAN.
/// b24: the shortest repeat; the actual one follows the ping round trip (`kf_retry`), up to
/// `KF_RETRY_MAX`, and is `KF_RETRY_NO_RTT` before the first estimate.
const KF_RETRY: Duration = Duration::from_millis(250);
const KF_RETRY_MAX: Duration = Duration::from_millis(600);
const KF_RETRY_NO_RTT: Duration = Duration::from_millis(400);
/// A host offers one lane per setup: an offer this soon after the last accepted one is refused,
/// so a host cannot churn sockets and threads or aim HELLOs at many addresses.
const OFFER_MIN_GAP: Duration = Duration::from_secs(2);
/// Live: a frame not complete this long after its first fragment is lost. Above the pacer's
/// longest spread (`pacing::MAX_SPREAD`, 25 ms) with room for Wi-Fi jitter.
pub const LIVE_FRAME_TIMEOUT: Duration = Duration::from_millis(80);
/// b30 `k`: the live ping interval with the radio keepalive.
pub const KEEPALIVE_EVERY: Duration = Duration::from_millis(20);
/// b30: hearing the host this long without a `Profile`, the active caps fall to 0.
pub const PROFILE_TIMEOUT: Duration = Duration::from_secs(3);
/// b30 `h`: a broken display (and a silent host) is held this long before the viewer asks to
/// stop the lane.
pub const HOLD_STOP: Duration = Duration::from_secs(5);
/// b30 `h`: the gaps between a broken display's repair requests (the last one repeats).
pub const HOLD_RETRY: [Duration; 4] = [
    Duration::from_millis(250),
    Duration::from_millis(500),
    Duration::from_millis(1000),
    Duration::from_millis(2000),
];
/// b30 `u`: the lane `Repair` goes out again this long after the first copy.
pub const REPAIR_REPEAT: Duration = Duration::from_millis(5);
/// b30: the viewer flag options are read again after this long.
const VIEWER_OPTIONS_TTL: Duration = Duration::from_secs(1);

/// The lane version to advertise in the login request, 0 for none. `host_ip`: the host's
/// address on a direct session (`LoginConfigHandler::udp_video_host`). Internet and forwarded
/// lanes (v7, which includes v6) are advertised unless that address is on the LAN (the LAN
/// lane's case); without an address (relay) only a forwarded offer, which names the host's
/// public address, can be taken.
///
/// b30: where internet lanes are allowed it advertises `VIEWER_CAPS_VERSION` (8, lane caps;
/// the host's version gates are `<` / `>=`, so a pre-b30 host takes 8 as 7). Otherwise (WAN
/// option N, a proxy or WebSocket, a host on the LAN) it keeps b27's `VIEWER_RFI_VERSION` (5),
/// so no host makes an internet or forwarded offer the viewer would refuse or hairpin, and
/// caps, which only internet lanes carry, are not needed (review; amends B30-SPEC 2.2 step 1).
pub fn advertised_version(conn_type: ConnType, host_ip: Option<IpAddr>) -> u32 {
    // Windows and Android viewers advertise (`client::VIEWER_LATENCY_DEFAULTS`).
    if !(crate::client::VIEWER_LATENCY_DEFAULTS && conn_type == ConnType::DEFAULT_CONN && enabled())
    {
        0
    } else if wan_allowed()
        && host_ip.map_or(true, |ip| net::wan_ip(ip).is_ok() || super::opt::sim_wan_local())
    {
        // Harness: viewer option udp-video-sim-wan=Y advertises it to a LAN host too.
        VIEWER_CAPS_VERSION
    } else {
        VIEWER_RFI_VERSION
    }
}

/// Viewer option `enable-udp-video`: on unless "N". It only advertises; the host decides.
pub fn enabled() -> bool {
    super::opt::get_local(keys::OPTION_ENABLE_UDP_VIDEO) != "N"
}

/// Viewer option `enable-udp-video-wan` (M24): on unless "N". It only advertises internet
/// lanes (and refuses an offer of one); the host decides.
pub fn wan_enabled() -> bool {
    super::opt::get_local(keys::OPTION_ENABLE_UDP_VIDEO_WAN) != "N"
}

/// b24, viewer option `udp-video-stall-tolerant`: on unless "N". A live lane's head frame is
/// lost on its timer only when something arrived after its last fragment; while the lane is
/// silent it waits up to `fragment::STALL_CAP`. "N": the b23 rule. Harness: also off with
/// `stall_tolerant=0` in `viewer-playout-tune`.
pub fn stall_tolerant() -> bool {
    super::opt::get_local(keys::OPTION_UDP_VIDEO_STALL_TOLERANT) != "N"
        && crate::client::playout::PlayoutTune::from_option().stall_tolerant
}

/// b24: the key frame request is repeated after `clamp(2 x rtt_p95 + 100 ms, 250, 600)` ms;
/// without a round trip estimate after `KF_RETRY_NO_RTT`.
fn kf_retry(rtt_p95: Option<Duration>) -> Duration {
    match rtt_p95 {
        Some(rtt) => (rtt * 2 + Duration::from_millis(100)).clamp(KF_RETRY, KF_RETRY_MAX),
        None => KF_RETRY_NO_RTT,
    }
}

/// An internet lane may be advertised and run: `enable-udp-video-wan` not N and no SOCKS proxy or
/// WebSocket set on this viewer. The lane's UDP (NAT query, HELLOs) would bypass the proxy and
/// show this machine's own address, and the host sees the proxy's address as the session peer,
/// so the handshake could never succeed anyway (the host's gate has the same rule).
pub fn wan_allowed() -> bool {
    wan_enabled()
        && hbb_common::config::Config::get_socks().is_none()
        && !hbb_common::config::use_ws()
}

/// b30: the viewer's A/B options (B30-SPEC 1.1): profile A's flags (`udp-video-viewer-flags`,
/// unset `p`, `-` none), profile B's (`udp-video-viewer-flags-b`, unset none) and the A/B
/// period in seconds (`udp-video-viewer-ab`; empty, 0 or invalid: off, always A).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ViewerOptions {
    pub a: ViewerFlags,
    pub b: ViewerFlags,
    pub ab_s: u64,
}

impl ViewerOptions {
    pub fn from_strings(a: &str, b: &str, ab: &str) -> Self {
        Self {
            a: ViewerFlags::from_option(a),
            b: ViewerFlags::parse(b),
            ab_s: ab.trim().parse::<u64>().ok().filter(|s| *s > 0).unwrap_or(0),
        }
    }

    pub fn read() -> Self {
        Self::from_strings(
            &super::opt::get_local(OPTION_VIEWER_FLAGS),
            &super::opt::get_local(OPTION_VIEWER_FLAGS_B),
            &super::opt::get_local(OPTION_VIEWER_AB),
        )
    }

    /// `read`, at most about once a second (every time while harness overrides are set, so the
    /// simulator and tests see a change at once).
    pub fn cached() -> Self {
        lazy_static::lazy_static! {
            static ref CACHE: Mutex<Option<(Instant, ViewerOptions)>> = Mutex::new(None);
        }
        if super::opt::active() {
            return Self::read();
        }
        let now = Instant::now();
        let Ok(mut c) = CACHE.lock() else {
            return Self::read();
        };
        match *c {
            Some((at, o)) if now.saturating_duration_since(at) < VIEWER_OPTIONS_TTL => o,
            _ => {
                let o = Self::read();
                *c = Some((now, o));
                o
            }
        }
    }

    /// Profile B now: the host's `Profile` when a b30 host sends one (`host_prof`), otherwise
    /// `host::ab_profile_b` on this viewer's clock (`now_s`: seconds since the epoch).
    pub fn profile_b(&self, host_prof: Option<u8>, now_s: u64) -> bool {
        match host_prof {
            Some(p) => p == PROFILE_B,
            None => super::host::ab_profile_b(now_s, self.ab_s),
        }
    }

    /// The flags of the current profile.
    pub fn flags(&self, host_prof: Option<u8>, now_s: u64) -> ViewerFlags {
        if self.profile_b(host_prof, now_s) {
            self.b
        } else {
            self.a
        }
    }
}

fn epoch_s() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// b30: the viewer flags without a lane (or with a pre-b30 host): profile A or B on this
/// viewer's clock.
pub fn viewer_flags_local() -> ViewerFlags {
    ViewerOptions::cached().flags(None, epoch_s())
}

/// b30: the caps this viewer vetoes (`udp-video-viewer-caps-off`).
pub fn caps_veto() -> u32 {
    caps_of_letters(&super::opt::get_local(OPTION_VIEWER_CAPS_OFF))
}

/// What an io_loop round knows for an internet lane (M24).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WanRound {
    /// The host's address as this viewer reached the session (TCP punch, direct IP, KCP); None
    /// on relay (only a forwarded offer, which names the address, can be taken then).
    pub host: Option<IpAddr>,
    /// The rendezvous server the session went through (host name or address, maybe a port):
    /// the lane asks it for its public port.
    pub rendezvous: String,
}

/// A complete shadow frame, stamped and parsed by the receive thread.
pub struct ShadowFrame {
    /// The serialized message (compared by the tests; the io_loop pairs by `key` only).
    #[cfg_attr(not(test), allow(dead_code))]
    pub data: Vec<u8>,
    /// (display, pts) of the video frame inside, if it parsed and has a pts.
    pub key: Option<(i32, i64)>,
    pub completed_at: Instant,
}

/// A complete live frame, parsed by the receive thread.
pub struct LiveFrame {
    pub vf: VideoFrame,
    pub display: u8,
    pub frame_id: u32,
    pub epoch: u8,
    /// The host flagged it as a key frame.
    pub key: bool,
    /// The host flagged it as a recovery point for this viewer's loss (M22): it ends a broken
    /// display like a key frame.
    pub recovery: bool,
    /// b23 GDR: the first frame of an intra-refresh wave that covers this viewer's loss: it ends
    /// a broken display too, hidden until the wave's clean frame.
    pub gdr_start: bool,
    pub bytes: usize,
    /// b30: when its first fragment arrived, and when it was assembled, on the receive thread.
    pub first_at: Instant,
    pub assembled_at: Instant,
    /// b30: the lane frame id (`frame_id`), for the per-frame feedback.
    pub lane_frame_id: u32,
}

/// b30: what the per-frame feedback (`VideoFeedbackFrame` fields 7-9) needs of a live frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LaneTiming {
    pub first_at: Instant,
    pub assembled_at: Instant,
    pub lane_frame_id: u32,
}

/// b30: a live frame ready for the decoder path ([`ViewerLane::next_ready_timed`]).
// Area 4 (io_loop) takes it for the per-frame feedback.
#[allow(dead_code)]
pub struct ReadyFrame {
    pub vf: VideoFrame,
    /// A wave start that ends a broken display (b23 GDR).
    pub gdr_entry: bool,
    pub timing: LaneTiming,
}

/// What the receive thread measured in one window.
#[derive(Default)]
pub struct RecvWindow {
    pub span: Duration,
    pub loss: LossStats,
    pub drops: DropStats,
    pub rtt: Samples,
    /// Arrival of each frame's first fragment minus the host's `send_us`, stamped right before
    /// it sealed and sent the frame's first datagram, both lane clocks: an unknown constant
    /// plus the one-way delay of one datagram, independent of frame size. Only its variation
    /// is reported.
    pub transit: Samples,
    /// First to last fragment of a frame.
    pub assembly: Samples,
    pub pings: u64,
    pub pongs: u64,
    pub acks: u64,
    pub recv_errors: u64,
    /// Longest time between two authenticated datagrams from the host.
    pub rx_gap_max: Duration,
    /// b30 (spec 1.4): how much later than asked a receive timeout returned.
    pub rx_timeout_over: Samples,
    /// b30 `n`: `Nack` datagrams sent (each frame's counts twice).
    pub nacks: u64,
    /// b30 `n`: times the latch turned NACK off.
    pub nack_latch: u64,
    /// b30 `o`: `FrameTiming` datagrams sent.
    pub timings: u64,
    /// b30 `u`: `Repair` datagrams sent by the receive thread (the second copies).
    pub repairs: u64,
    /// b30: `Profile` datagrams heard, and the active caps falling to 0 for lack of one.
    pub profiles: u64,
    pub profile_lost: u64,
    /// b30 `i`: `InputAck` datagrams heard.
    pub input_acks: u64,
}

pub enum ViewerEvent {
    HelloAck {
        after: Duration,
        hellos: u32,
    },
    HandshakeFailed(String),
    Frame(ShadowFrame),
    Live(LiveFrame),
    /// Live: frames `from..=to` of `display` will never come; nothing of that display comes
    /// until a key frame. `repaired`: a key frame of the display completed in the same poll and
    /// is its next event, so nothing needs asking.
    Lost {
        display: u8,
        from: u32,
        to: u32,
        repaired: bool,
    },
    /// Live: every `ACK_EVERY` (50 ms) while the lane is up; the io_loop repeats key frame
    /// requests on it.
    Tick,
    /// Live: the receiver's loss counters since the previous one, right before a `Tick` when
    /// any changed; the per-frame feedback (M23) reports them.
    Counts(UdpCounts),
    /// Live: the thread gave up on the lane (silence, socket errors) and stopped.
    Failed(String),
    /// Internet lane (M24), before the HELLOs: the lane socket's public port (`mapped`: the
    /// rendezvous server's answer; otherwise its local port), for the host's punch.
    Candidate {
        port: u16,
        mapped: bool,
        after: Duration,
    },
    Window(Box<RecvWindow>),
    /// b30 `i`: a lane input switch waits for `LaneInput::poll` (the io_loop polls after every
    /// event).
    InputWake,
}

/// Socket and receive thread of one lane.
pub struct UdpVideoClient {
    lane_id: u64,
    shared: Arc<LaneShared>,
    /// Harness (Tier R, edit 1/3): the viewer netem shim's proxy of this lane; None in the
    /// product (`shim::proxy_for` returns None while no shim is installed).
    _shim: Option<super::shim::Proxy>,
}

impl Drop for UdpVideoClient {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        // Ends the LaneInput <-> LaneShared cycle (the input keeps the link until it is reset).
        if let Ok(mut i) = self.shared.input.lock() {
            *i = None;
        }
    }
}

/// b30: one lane's state shared by its receive thread and the io_loop: the sender (sealed
/// under its lock, sent after it; B30-SPEC 4.8), a clone of the socket for sends from the
/// io_loop, and the caps.
pub(crate) struct LaneShared {
    stop: AtomicBool,
    path: PathClass,
    clock: LaneClock,
    tx: Mutex<LaneSender>,
    /// A clone of the lane socket (None: the clone failed; io_loop-side sends are skipped).
    socket: Option<UdpSocket>,
    /// The host's `UdpVideoOffer.caps` (0: a pre-b30 host, or none offered).
    offered: AtomicU32,
    /// The READY echo: offered minus the veto (0 on a LAN lane).
    echo: AtomicU32,
    /// `Profile.active` AND the echo; 0 before the first `Profile` and after `PROFILE_TIMEOUT`.
    active: AtomicU32,
    /// The last `Profile.prof`, valid while `profile_fresh`.
    prof: AtomicU8,
    profile_fresh: AtomicBool,
    /// HELLO_ACK arrived.
    acked: AtomicBool,
    /// b30 `u`: the last `Repair.req_id`.
    req_id: AtomicU32,
    /// b30 `u` / `n`: second copies the receive thread sends when due.
    delayed: Mutex<Resends<Delayed>>,
    /// b30 `i`: the round's lane input (set by `ViewerLane` for a live lane).
    input: Mutex<Option<Arc<LaneInput>>>,
    /// b30 `i`: lane clock ms + 1 when the host was last heard (0: never), and the ping round
    /// trip p95 in us (0: unknown), kept by the receive thread for `InputLink::ready`.
    heard_ms: AtomicU64,
    rtt_p95_us: AtomicU32,
}

/// b30 `i` (review): input returns to the lane only while the host was heard this recently
/// (not during an outage the lane holds through)...
const INPUT_READY_HEARD: Duration = Duration::from_millis(500);
/// ...and the lane's round trip p95 is under this, so an ack can come within `FALLBACK_AGE`.
const INPUT_READY_RTT: Duration = Duration::from_millis(80);
/// b30 (review): io_loop-side sends on the socket clone give up after this instead of blocking
/// the session loop on a full send buffer (non-Windows; the datagram is dropped: input resends
/// and falls back, a repair also goes on TCP).
#[cfg(not(windows))]
const IO_SEND_TIMEOUT: Duration = Duration::from_millis(5);

/// b30: a datagram the receive thread sends later.
#[derive(Clone, Debug)]
enum Delayed {
    Nack(Nack),
    Repair(Repair),
}

impl LaneShared {
    fn new(secret: &[u8; SECRET_LEN], lane_id: u64, path: PathClass, socket: Option<UdpSocket>) -> Self {
        Self {
            stop: AtomicBool::new(false),
            path,
            clock: LaneClock::new(),
            // The viewer sends only control datagrams; its sender's path does not matter.
            tx: Mutex::new(LaneSender::new(secret, lane_id, Role::Viewer, PathClass::Lan)),
            socket,
            offered: AtomicU32::new(0),
            echo: AtomicU32::new(0),
            active: AtomicU32::new(0),
            prof: AtomicU8::new(PROFILE_A),
            profile_fresh: AtomicBool::new(false),
            acked: AtomicBool::new(false),
            req_id: AtomicU32::new(0),
            delayed: Mutex::new(Resends::default()),
            input: Mutex::new(None),
            heard_ms: AtomicU64::new(0),
            rtt_p95_us: AtomicU32::new(0),
        }
    }

    /// b30 `i`: the receive thread heard the host.
    fn on_heard(&self) {
        let ms = self.clock.elapsed().as_millis() as u64 + 1;
        self.heard_ms.store(ms, Ordering::Relaxed);
    }

    /// b30 `i`: the receive thread's ping round trip p95.
    fn set_rtt_p95(&self, p95: Option<Duration>) {
        let us = p95.map_or(0, |d| d.as_micros().clamp(1, u32::MAX as u128) as u32);
        self.rtt_p95_us.store(us, Ordering::Relaxed);
    }

    /// b30 `i`: the host was heard within `within`.
    fn heard_within(&self, within: Duration) -> bool {
        match self.heard_ms.load(Ordering::Relaxed) {
            0 => false,
            ms => {
                self.clock
                    .elapsed()
                    .saturating_sub(Duration::from_millis(ms - 1))
                    < within
            }
        }
    }

    /// An internet lane (every b30 lane feature needs one; B30-SPEC 4.1).
    fn wan(&self) -> bool {
        self.path != PathClass::Lan
    }

    /// One sealed datagram (the sender's lock is released before the caller sends it).
    fn seal(&self, inner: &Inner) -> Option<Vec<u8>> {
        self.tx.lock().ok()?.seal(inner).ok()
    }

    /// Sends from the io_loop side, on the socket clone.
    fn send_io(&self, inner: &Inner) {
        if let (Some(sock), Some(d)) = (self.socket.as_ref(), self.seal(inner)) {
            let _ = sock.send(&d);
        }
    }

    fn active_caps(&self) -> u32 {
        if self.wan() && !self.stop.load(Ordering::Relaxed) {
            self.active.load(Ordering::Relaxed)
        } else {
            0
        }
    }

    /// The host offered caps (a b30 host).
    fn host_b30(&self) -> bool {
        self.offered.load(Ordering::Relaxed) != 0
    }

    /// The host's profile while its `Profile` is fresh.
    fn host_prof(&self) -> Option<u8> {
        self.profile_fresh
            .load(Ordering::Relaxed)
            .then(|| self.prof.load(Ordering::Relaxed))
    }

    fn input(&self) -> Option<Arc<LaneInput>> {
        self.input.lock().ok().and_then(|i| i.clone())
    }

    /// b30 `u`: the lane copy of a repair request (the caller still sends the TCP one), twice,
    /// `REPAIR_REPEAT` apart. Only with `CAP_REPAIR` active.
    fn send_repair(&self, display: u8, from: u32, to: u32) {
        if self.active_caps() & CAP_REPAIR == 0 {
            return;
        }
        let r = Repair {
            display,
            req_id: self.req_id.fetch_add(1, Ordering::Relaxed).wrapping_add(1),
            kind: REPAIR_RFI,
            first_frame: from,
            last_frame: to,
        };
        self.send_io(&Inner::Repair(r));
        if let Ok(mut d) = self.delayed.lock() {
            d.push(Instant::now() + REPAIR_REPEAT, Delayed::Repair(r));
        }
    }
}

impl InputLink for LaneShared {
    fn active(&self) -> bool {
        self.acked.load(Ordering::Relaxed) && self.active_caps() & CAP_INPUT != 0
    }

    fn ready(&self) -> bool {
        let rtt = self.rtt_p95_us.load(Ordering::Relaxed);
        self.active()
            && self.heard_within(INPUT_READY_HEARD)
            && (rtt == 0 || Duration::from_micros(rtt as u64) < INPUT_READY_RTT)
    }

    fn max_inner(&self) -> usize {
        self.path.max_datagram() - OUTER_LEN - TAG_LEN
    }

    fn send(&self, first_seq: u32, events: &[Vec<u8>]) {
        self.send_io(&Inner::Input {
            first_seq,
            send_us: self.clock.now_us(),
            events: events.to_vec(),
        });
    }
}

/// What a valid offer gives the viewer.
#[derive(Debug, PartialEq, Eq)]
pub struct Accepted {
    pub local: IpAddr,
    pub host: SocketAddr,
    pub secret: [u8; SECRET_LEN],
    pub every: u32,
    pub live: bool,
    /// Live: silence from the host this long ends the lane.
    pub timeout: Duration,
    /// FEC parity the host adds, in percent (0: none). Logged only: parity shards are taken
    /// whenever they come.
    pub fec: u32,
    /// Internet lane (M24): the rendezvous server to ask for the public port; `local` is then
    /// the wildcard of the host's family.
    pub wan: Option<String>,
}

/// Checks an offer against what this build speaks and the session's own local address.
/// `session_host`: the host address the session stream reached, when known; the offer must
/// name that host (it binds the very address the viewer's TCP stream reached), so a host
/// cannot aim the viewer's datagrams at another address of the viewer's network.
pub fn check_offer(
    offer: &UdpVideoOffer,
    local: SocketAddr,
    session_host: Option<IpAddr>,
) -> Result<Accepted, String> {
    if offer.wan {
        return Err("internet lane offered on a LAN check".to_owned());
    }
    let mut a = check_common(offer)?;
    let host_ip = net::ip_from_bytes(&offer.ip).ok_or("bad host address")?;
    let host_ip = net::lane_ip(host_ip).map_err(|e| format!("host address: {e}"))?;
    let local_ip = net::lane_ip(local.ip()).map_err(|e| format!("local address {local}: {e}"))?;
    if local_ip.is_ipv4() != host_ip.is_ipv4() {
        return Err("address families differ".to_owned());
    }
    if let Some(session) = session_host {
        let session = hbb_common::try_into_v4(SocketAddr::new(session, 0)).ip();
        if session != host_ip {
            return Err(format!(
                "host address {host_ip} is not the session's host {session}"
            ));
        }
    }
    a.local = local_ip;
    a.host = SocketAddr::new(host_ip, a.host.port());
    Ok(a)
}

/// Checks an internet lane offer (M24): the host IP is the one this viewer reached the session
/// on (the offer has none), the port the offer's, the datagram budget at most the WAN one of
/// that family. A forwarded offer names the host's public address in `ip`: it must be a public
/// unicast address, and no NAT query is made (`wan` is then the empty server).
#[allow(dead_code)] // `on_offer` calls `check_wan_offer_with`
pub fn check_wan_offer(offer: &UdpVideoOffer, wan: &WanRound) -> Result<Accepted, String> {
    check_wan_offer_with(offer, wan, false)
}

/// `check_wan_offer`; with `sim_wan` (harness, viewer option `udp-video-sim-wan=Y`) a LAN host
/// address passes too.
pub fn check_wan_offer_with(
    offer: &UdpVideoOffer,
    wan: &WanRound,
    sim_wan: bool,
) -> Result<Accepted, String> {
    if !offer.wan {
        return Err("LAN lane offered on an internet check".to_owned());
    }
    let forwarded = !offer.ip.is_empty();
    let host = if forwarded {
        net::ip_from_bytes(&offer.ip).ok_or("bad forwarded host address")?
    } else {
        wan.host
            .ok_or("no host address (session not direct, and the offer names none)")?
    };
    let host_ip = net::wan_ip(host)
        .or_else(|e| if sim_wan { net::lane_ip(host) } else { Err(e) })
        .map_err(|e| format!("host address {host}: {e}"))?;
    let path = if host_ip.is_ipv4() {
        PathClass::WanV4
    } else {
        PathClass::WanV6
    };
    if offer.max_datagram as usize > path.max_datagram() {
        return Err(format!(
            "max_datagram {} above the {} budget {}",
            offer.max_datagram,
            path.label(),
            path.max_datagram()
        ));
    }
    let mut a = check_common(offer)?;
    a.local = net::any_of_family(host_ip);
    a.host = SocketAddr::new(host_ip, a.host.port());
    a.wan = Some(if forwarded {
        String::new()
    } else {
        wan.rendezvous.clone()
    });
    Ok(a)
}

/// The checks every offer needs; `local` and the host IP are left unspecified.
fn check_common(offer: &UdpVideoOffer) -> Result<Accepted, String> {
    let live = match offer.mode.enum_value() {
        Ok(udp_video_offer::Mode::ModeShadow) => false,
        Ok(udp_video_offer::Mode::ModeLive) => true,
        _ => return Err(format!("mode {:?} unsupported", offer.mode)),
    };
    // Live needs the EPOCH markers of lane v2: an older live host marks no SwitchDisplay, and
    // this viewer bumps its epoch only for marked ones.
    let want = if live { LIVE_LANE_VERSION } else { LANE_VERSION };
    if offer.version != want {
        return Err(format!(
            "{} lane version {} unsupported (want {want})",
            if live { "live" } else { "shadow" },
            offer.version
        ));
    }
    let secret: [u8; SECRET_LEN] = offer
        .secret
        .as_ref()
        .try_into()
        .map_err(|_| format!("secret of {} bytes", offer.secret.len()))?;
    let max = offer.max_datagram as usize;
    if max <= VIDEO_OVERHEAD || max > RECV_BUF {
        return Err(format!("max_datagram {max}"));
    }
    let port = u16::try_from(offer.port)
        .ok()
        .filter(|p| *p != 0)
        .ok_or_else(|| format!("port {}", offer.port))?;
    let timeout = Some(offer.timeout_ms as u64)
        .filter(|ms| (TIMEOUT_RANGE_MS.0..=TIMEOUT_RANGE_MS.1).contains(ms))
        .map(Duration::from_millis)
        .unwrap_or(DEFAULT_TIMEOUT);
    let none = IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED);
    Ok(Accepted {
        local: none,
        host: SocketAddr::new(none, port),
        secret,
        every: offer.shadow_every.max(1),
        live,
        timeout,
        fec: offer.fec_percent.min(fec::MAX_PERCENT),
        wan: None,
    })
}

impl UdpVideoClient {
    pub fn start(
        a: &Accepted,
        lane_id: u64,
        tx: mpsc::UnboundedSender<ViewerEvent>,
    ) -> Result<(Self, SocketAddr), String> {
        // Harness (Tier R, edit 2/3): with the viewer shim installed (agent `view --netem`
        // only) the lane socket talks to the shim's loopback socket and the shim faces the
        // host; `a.host` stays the real host for the path class and `RecvParams.wan`. Product:
        // `proxy_for` is one relaxed load and None, so `bind`/`target` are `a.local`/`a.host`.
        let shim = super::shim::proxy_for(a)?;
        let (bind, target) = match &shim {
            Some(p) => (super::shim::loopback_of(p.v_addr.ip()), p.v_addr),
            None => (a.local, a.host),
        };
        let (socket, notes) = net::bind(bind, net::VIEWER_RCVBUF, 0)
            .map_err(|e| format!("bind {}: {e}", bind))?;
        for n in notes {
            log::warn!("UDPVIDEO viewer socket option failed: {n}");
        }
        // An internet lane connects on its thread, after the NAT query (which needs the socket
        // unconnected to hear the rendezvous server). Shimmed: no NAT query (the shim's H socket
        // faces the host), so it connects to the shim now.
        if a.wan.is_none() || shim.is_some() {
            socket
                .connect(target)
                .map_err(|e| format!("connect {}: {e}", target))?;
        }
        let local = socket.local_addr().map_err(|e| e.to_string())?;
        let path = match (&a.wan, a.host.is_ipv4()) {
            (None, _) => PathClass::Lan,
            (Some(_), true) => PathClass::WanV4,
            (Some(_), false) => PathClass::WanV6,
        };
        // b30: the io_loop's sends (repair, input) go out on a clone of the same socket (an
        // internet lane connects it later on the thread; the clone shares that).
        let clone = match socket.try_clone() {
            Ok(s) => {
                // Never block the io_loop on a full send buffer (review, B30-SPEC 4.8).
                #[cfg(not(windows))]
                if let Err(e) = s.set_write_timeout(Some(IO_SEND_TIMEOUT)) {
                    log::warn!("UDPVIDEO viewer socket clone write timeout: {e}");
                }
                Some(s)
            }
            Err(e) => {
                log::warn!("UDPVIDEO viewer socket clone failed: {e}");
                None
            }
        };
        let shared = Arc::new(LaneShared::new(&a.secret, lane_id, path, clone));
        let params = RecvParams {
            secret: a.secret,
            lane_id,
            live: a.live,
            timeout: a.timeout,
            wan: a.wan.clone().map(|server| (server, a.host)),
            shim_port: shim.as_ref().map(|p| p.h_addr.port()),
        };
        let shared2 = shared.clone();
        std::thread::Builder::new()
            .name("udp-video-rx".to_owned())
            .spawn(move || recv_loop(socket, params, tx, shared2))
            .map_err(|e| format!("spawn: {e}"))?;
        Ok((
            Self {
                lane_id,
                shared,
                _shim: shim,
            },
            local,
        ))
    }

    /// b30: the caps active now (the host's `Profile` AND the READY echo; 0 on a LAN lane, before
    /// the first `Profile` and after `PROFILE_TIMEOUT` without one).
    pub fn active_caps(&self) -> u32 {
        self.shared.active_caps()
    }

    /// b30: the host's profile (`PROFILE_A` 0, `PROFILE_B` 1) from its `Profile`; A when none
    /// is fresh.
    #[allow(dead_code)] // B30-SPEC 3 interface; the io_loop reads ViewerLane::prof
    pub fn prof(&self) -> u8 {
        self.shared.host_prof().unwrap_or(PROFILE_A)
    }

    /// b30 `i`: the session round's lane input this lane carries (None for a shadow lane).
    #[allow(dead_code)] // B30-SPEC 3 interface; the io_loop reads ViewerLane::lane_input
    pub fn lane_input(&self) -> Option<Arc<LaneInput>> {
        self.shared.input()
    }
}

struct RecvParams {
    secret: [u8; SECRET_LEN],
    lane_id: u64,
    live: bool,
    timeout: Duration,
    /// Internet lane: the rendezvous server (for the NAT query) and the host's address.
    wan: Option<(String, SocketAddr)>,
    /// Harness shim (edit 2/3): the shim's host-facing port, reported as the candidate instead
    /// of the NAT query; None in the product.
    shim_port: Option<u16>,
}

/// Internet lane, on the receive thread before the HELLOs: asks the rendezvous server for the
/// socket's public port, reports it (the local port without an answer) for the host's punch,
/// then connects the socket to the host. Err when the socket cannot be connected.
fn wan_prepare(
    socket: &UdpSocket,
    server: &str,
    host: SocketAddr,
    tx: &mpsc::UnboundedSender<ViewerEvent>,
) -> Result<(), String> {
    let started = Instant::now();
    let local_port = socket.local_addr().map(|a| a.port()).unwrap_or(0);
    let mapped = net::rendezvous_udp(server, host.ip())
        .and_then(|rs| net::nat_port(socket, rs, net::NAT_QUERY_FOR));
    let _ = tx.send(ViewerEvent::Candidate {
        port: mapped.unwrap_or(local_port),
        mapped: mapped.is_some(),
        after: started.elapsed(),
    });
    socket
        .connect(host)
        .map_err(|e| format!("connect {host}: {e}"))?;
    // Later NAT replies would only count as malformed datagrams.
    net::drain(socket);
    Ok(())
}

/// Live: what the next ACK of a display says besides `settled`.
struct AckState {
    display: u8,
    echo_send_us: u32,
    first_at: Option<Instant>,
    lost_total: u32,
}

fn ack_state(acks: &mut Vec<AckState>, display: u8) -> &mut AckState {
    let i = match acks.iter().position(|a| a.display == display) {
        Some(i) => i,
        None => {
            acks.push(AckState {
                display,
                echo_send_us: 0,
                first_at: None,
                lost_total: 0,
            });
            acks.len() - 1
        }
    };
    &mut acks[i]
}

/// b30 `k`: the live ping interval: `KEEPALIVE_EVERY` on an internet lane with `CAP_KEEPALIVE`
/// active, or, against a pre-b30 host (no caps offered), with the viewer's own `k`.
fn ping_every(shared: &LaneShared, live: bool) -> Duration {
    let keepalive = live
        && shared.wan()
        && if shared.host_b30() {
            shared.active_caps() & CAP_KEEPALIVE != 0
        } else {
            viewer_flags_local().keepalive
        };
    if keepalive {
        KEEPALIVE_EVERY
    } else {
        PING_EVERY
    }
}

/// b30: the receive timeout, shortened (to 1 ms at least) for a b30 send or check due earlier.
/// Without one it is the b27 timeout.
fn recv_timeout(base: Duration, due: Option<Instant>, now: Instant) -> Duration {
    match due {
        Some(at) => at
            .saturating_duration_since(now)
            .clamp(Duration::from_millis(1), base),
        None => base,
    }
}

fn recv_loop(
    socket: UdpSocket,
    p: RecvParams,
    tx: mpsc::UnboundedSender<ViewerEvent>,
    shared: Arc<LaneShared>,
) {
    #[cfg(windows)]
    let _boost = crate::platform::windows::viewer_thread_boost("udp_video", None);
    // b30 (spec 1.4): THREAD_PRIORITY_HIGHEST unless enable-udp-video-thread-boost is N; after
    // the boost above, so it is restored first.
    let _lane_boost = lane_thread_boost("udp-video-rx");
    let stop = &shared.stop;
    let lane_id = p.lane_id;
    let hello_for = if let Some((server, host)) = &p.wan {
        if let Some(port) = p.shim_port {
            // Harness shim (edit 2/3): the socket is connected to the shim; its H socket is the
            // lane's address toward the host, so its port is the candidate (no NAT query).
            let _ = tx.send(ViewerEvent::Candidate {
                port,
                mapped: false,
                after: Duration::ZERO,
            });
        } else if let Err(e) = wan_prepare(&socket, server, *host, &tx) {
            let _ = tx.send(ViewerEvent::HandshakeFailed(e));
            return;
        }
        HELLO_FOR_WAN
    } else {
        HELLO_FOR
    };
    // b30 (spec 1.4): on the connected socket; dropped before it (locals go before arguments).
    let mut netprio = LaneNetPriority::viewer(&socket, shared.path);
    let config = if p.live {
        // Live: never a frame whose reference is missing; a display starts at frame 0, the
        // host's first.
        ReassemblyConfig {
            first_frame_id: Some(0),
            frame_timeout: LIVE_FRAME_TIMEOUT,
            rate_timeout: true,
            // b23: an internet lane's host paces a frame over up to 60 ms.
            large_p_rate_deadline: p.wan.is_some(),
            // b24: a cellular stall delivers late, not never.
            stall_tolerant: stall_tolerant(),
            ..Default::default()
        }
    } else {
        // Shadow frames are measured, never decoded: no gate after a loss, every complete
        // frame counts, also a slow one.
        ReassemblyConfig {
            gate_after_loss: false,
            frame_timeout: SHADOW_FRAME_TIMEOUT,
            ..Default::default()
        }
    };
    let mut lane_rx = LaneReceiver::new(&p.secret, lane_id, Role::Viewer, config);
    let clock = &shared.clock;
    let started = Instant::now();
    let mut acked = false;
    let mut hellos = 0u32;
    let mut next_hello = started;
    let mut next_ping = started;
    let mut next_ack = started;
    let mut ping_id = 0u32;
    let mut win = RecvWindow::default();
    let mut win_start = started;
    let mut timeout = ReadTimeout::new();
    let mut buf = vec![0u8; RECV_BUF];
    let mut error_logged = false;
    let mut errors_in_row = 0u32;
    let mut last_heard = started;
    let mut acks: Vec<AckState> = Vec::new();
    // Feedback (M23): the receiver's counters at the last `Counts`, and what a window reset
    // took since then.
    let mut fb_prev = UdpCounts::default();
    let mut fb_carry = UdpCounts::default();
    // b30: the round trip window that gates NACK, the NACK latch and its expiry count, when the
    // last `Profile` came, and the receive timeout last asked for.
    let mut rtt_win = RttWindow::default();
    let mut latch = NackLatch::default();
    let mut nack_expired_seen = 0u64;
    let mut last_profile = started;
    let mut input_woke = false;
    let send = |inner: &Inner| {
        if let Some(d) = shared.seal(inner) {
            let _ = socket.send(&d);
        }
    };
    while !stop.load(Ordering::Relaxed) {
        // b30 (B30-SPEC 4.3): the thread boost follows its option within 1 s.
        crate::platform::windows_net_priority::refresh_lane_thread_boost();
        let now = Instant::now();
        if !acked {
            if now.duration_since(started) >= hello_for {
                let _ = tx.send(ViewerEvent::HandshakeFailed(format!(
                    "no HELLO_ACK in {} ms after {hellos} HELLO",
                    hello_for.as_millis()
                )));
                return;
            }
            if now >= next_hello {
                send(&Inner::Hello { lane_id });
                hellos += 1;
                next_hello = now + HELLO_EVERY;
            }
        } else {
            if now >= next_ping {
                ping_id = ping_id.wrapping_add(1);
                send(&Inner::Ping {
                    id: ping_id,
                    send_us: clock.now_us(),
                });
                win.pings += 1;
                next_ping = now + ping_every(&shared, p.live);
            }
            if p.live {
                // b30 `h`: with CAP_HOLD active the lane is held through 5 s of silence. The
                // caps do not decay while nothing is heard (see the Profile timeout below).
                let limit = if shared.active_caps() & CAP_HOLD != 0 {
                    p.timeout.max(HOLD_STOP)
                } else {
                    p.timeout
                };
                let silent = now.saturating_duration_since(last_heard);
                if silent >= limit {
                    let _ = tx.send(ViewerEvent::Failed(format!(
                        "no datagram from the host in {} ms",
                        silent.as_millis()
                    )));
                    return;
                }
            }
            // b30: hearing the host for PROFILE_TIMEOUT without a Profile: every lane feature
            // falls back.
            if shared.profile_fresh.load(Ordering::Relaxed)
                && last_heard.saturating_duration_since(last_profile) >= PROFILE_TIMEOUT
            {
                shared.active.store(0, Ordering::Relaxed);
                shared.profile_fresh.store(false, Ordering::Relaxed);
                win.profile_lost += 1;
                log::info!(
                    "UDPVIDEO viewer lane={lane_id:016x} profile lost: none for {} ms, caps off",
                    PROFILE_TIMEOUT.as_millis()
                );
            }
        }
        // b30: second copies due now (Nack, Repair), then the lane input's resends.
        let delayed = shared
            .delayed
            .lock()
            .map(|mut d| d.take_due(now))
            .unwrap_or_default();
        for d in delayed {
            match d {
                Delayed::Nack(n) => {
                    send(&Inner::Nack(n));
                    win.nacks += 1;
                }
                Delayed::Repair(r) => {
                    send(&Inner::Repair(r));
                    win.repairs += 1;
                }
            }
        }
        let input = if p.live { shared.input() } else { None };
        let input_due = match &input {
            Some(i) => {
                let t = i.tick(now);
                // Once per pending switch (the io_loop polls after every event).
                if t.wake && !input_woke && tx.send(ViewerEvent::InputWake).is_err() {
                    return;
                }
                input_woke = t.wake;
                t.next
            }
            None => None,
        };
        // b30 `n`: the reassembler's NACK rule is armed only with CAP_NACK active on a live
        // lane, a round trip p95 known (at most 90 ms) and the latch open; otherwise b27.
        let nack_rtt = if p.live
            && acked
            && shared.active_caps() & CAP_NACK != 0
            && latch.allowed(now)
        {
            rtt_win.p95()
        } else {
            None
        };
        lane_rx.reassembler().arm_nack(nack_rtt);
        let busy = !acked || lane_rx.next_deadline().is_some() || (p.live && !acks.is_empty());
        let base = if busy {
            net::RECV_TIMEOUT_BUSY
        } else {
            net::RECV_TIMEOUT_IDLE
        };
        let due = [
            shared.delayed.lock().ok().and_then(|d| d.next()),
            input_due,
            lane_rx.reassembler().nack_wake(),
        ]
        .into_iter()
        .flatten()
        .min();
        let asked_timeout = recv_timeout(base, due, now);
        timeout.set(&socket, asked_timeout);
        let recv_at = Instant::now();
        match netprio.recv_from(&socket, &mut buf).map(|(n, _)| n) {
            Ok(n) => {
                errors_in_row = 0;
                let res = lane_rx.on_datagram(&mut buf[..n], Instant::now());
                if res.is_ok() {
                    let heard = Instant::now();
                    win.rx_gap_max = win
                        .rx_gap_max
                        .max(heard.saturating_duration_since(last_heard));
                    last_heard = heard;
                    shared.on_heard();
                }
                match res {
                    Ok(Received::HelloAck { lane_id: l }) if l == lane_id && !acked => {
                        acked = true;
                        shared.acked.store(true, Ordering::Relaxed);
                        next_ping = Instant::now();
                        let ev = ViewerEvent::HelloAck {
                            after: started.elapsed(),
                            hellos,
                        };
                        if tx.send(ev).is_err() {
                            return;
                        }
                    }
                    Ok(Received::Pong { echo_us, .. }) => {
                        win.pongs += 1;
                        let rtt = net::us_diff(clock.now_us(), echo_us);
                        win.rtt.push(rtt);
                        rtt_win.push_us(rtt);
                        shared.set_rtt_p95(rtt_win.p95());
                    }
                    // b30: the host's profile and active caps (only what this viewer echoed).
                    Ok(Received::Profile(pr)) => {
                        win.profiles += 1;
                        last_profile = Instant::now();
                        let active = pr.active & shared.echo.load(Ordering::Relaxed);
                        let was = (
                            shared.profile_fresh.load(Ordering::Relaxed),
                            shared.prof.load(Ordering::Relaxed),
                            shared.active.load(Ordering::Relaxed),
                        );
                        shared.prof.store(pr.prof, Ordering::Relaxed);
                        shared.active.store(active, Ordering::Relaxed);
                        shared.profile_fresh.store(true, Ordering::Relaxed);
                        if was != (true, pr.prof, active) {
                            log::info!(
                                "UDPVIDEO viewer lane={lane_id:016x} profile prof={} caps={active:x} ({}) host_flags={:x}",
                                if pr.prof == PROFILE_B { "B" } else { "A" },
                                letters_of_caps(active),
                                pr.flags
                            );
                        }
                    }
                    Ok(Received::InputAck(a)) => {
                        win.input_acks += 1;
                        if let Some(i) = shared.input() {
                            i.on_ack(a, Instant::now());
                        }
                    }
                    // b30 `n`: a retransmitted data fragment.
                    Ok(Received::VideoRetx { header, payload }) if p.live => {
                        lane_rx
                            .reassembler()
                            .push_retx(header, &payload, Instant::now());
                    }
                    // Video fragments surface through poll; refused datagrams are in DropStats.
                    Ok(_) | Err(_) => {}
                }
            }
            Err(e) if net::is_timeout(&e) => {
                // b30 (spec 1.4): how late the timer let the receive return.
                win.rx_timeout_over.push_duration(
                    recv_at
                        .elapsed()
                        .saturating_sub(asked_timeout),
                );
            }
            Err(e) => {
                win.recv_errors += 1;
                errors_in_row += 1;
                if !error_logged {
                    error_logged = true;
                    log::warn!("UDPVIDEO viewer recv error: {e}");
                }
                if p.live && errors_in_row >= RECV_ERRORS_MAX {
                    // `e` is in the warning above; the host gets the count only.
                    let _ = tx.send(ViewerEvent::Failed(format!(
                        "{errors_in_row} receive errors in a row"
                    )));
                    return;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        let mut changed: Vec<u8> = Vec::new();
        let events = lane_rx.poll(Instant::now());
        // A loss followed in the same poll by a key frame of its display (that frame overtook
        // the gap, which is why it was declared lost) is already repaired.
        let repaired: Vec<bool> = (0..events.len())
            .map(|i| match &events[i] {
                Event::Lost { display, .. } => events[i + 1..].iter().any(|e| {
                    matches!(e, Event::Frame(f) if f.display == *display && f.flags & FLAG_KEY != 0)
                }),
                Event::Frame(_) => false,
            })
            .collect();
        for (ev, repaired) in events.into_iter().zip(repaired) {
            match ev {
                Event::Frame(f) => {
                    win.transit
                        .push(net::us_diff(clock.us(f.first_fragment_at), f.send_us));
                    win.assembly.push_duration(
                        f.completed_at
                            .saturating_duration_since(f.first_fragment_at),
                    );
                    let out = if p.live {
                        let a = ack_state(&mut acks, f.display);
                        a.echo_send_us = f.send_us;
                        a.first_at = Some(f.first_fragment_at);
                        if !changed.contains(&f.display) {
                            changed.push(f.display);
                        }
                        let bytes = f.data.len();
                        // b30 `o`: the frame's lane timing, with CAP_TIMING active.
                        if shared.active_caps() & CAP_TIMING != 0 {
                            send(&Inner::FrameTiming(FrameTiming {
                                display: f.display,
                                frame_id: f.frame_id,
                                send_us: f.send_us,
                                first_rx_us: clock.us(f.first_fragment_at),
                                asm_us: f
                                    .completed_at
                                    .saturating_duration_since(f.first_fragment_at)
                                    .as_micros()
                                    .min(u32::MAX as u128)
                                    as u32,
                                rx_bytes: bytes.min(u32::MAX as usize) as u32,
                                flags: if f.fec_used { TIMING_FEC_USED } else { 0 }
                                    | if f.retx_used { TIMING_RETX_USED } else { 0 },
                            }));
                            win.timings += 1;
                        }
                        match parse_video(&f.data) {
                            Some(vf) => ViewerEvent::Live(LiveFrame {
                                vf,
                                display: f.display,
                                frame_id: f.frame_id,
                                epoch: f.epoch,
                                key: f.flags & FLAG_KEY != 0,
                                recovery: f.flags & FLAG_RECOVERY_POINT != 0,
                                gdr_start: f.flags & FLAG_GDR_START != 0,
                                bytes,
                                first_at: f.first_fragment_at,
                                assembled_at: f.completed_at,
                                lane_frame_id: f.frame_id,
                            }),
                            None => {
                                // Authenticated but not a video frame: a loss like any other.
                                lane_rx.reassembler().force_recovery(f.display);
                                ViewerEvent::Lost {
                                    display: f.display,
                                    from: f.frame_id,
                                    to: f.frame_id,
                                    repaired: false,
                                }
                            }
                        }
                    } else {
                        let key = parse_video(&f.data).and_then(|vf| {
                            crate::client::latency::frame_pts(&vf).map(|pts| (vf.display, pts))
                        });
                        ViewerEvent::Frame(ShadowFrame {
                            data: f.data,
                            key,
                            completed_at: f.completed_at,
                        })
                    };
                    if tx.send(out).is_err() {
                        return;
                    }
                }
                Event::Lost { display, from, to } => {
                    if !p.live {
                        continue;
                    }
                    let a = ack_state(&mut acks, display);
                    a.lost_total = a
                        .lost_total
                        .wrapping_add(to.wrapping_sub(from).wrapping_add(1));
                    if !changed.contains(&display) {
                        changed.push(display);
                    }
                    let ev = ViewerEvent::Lost {
                        display,
                        from,
                        to,
                        repaired,
                    };
                    if tx.send(ev).is_err() {
                        return;
                    }
                }
            }
        }
        // b30 `n`: NACK the holes that qualify, each frame once, twice 3 ms apart (also those
        // `release` asked for while armed); with CAP_NACK active, a round trip p95 known, and the
        // latch open.
        if nack_rtt.is_some() {
            let now = Instant::now();
            // Retransmissions that did not repair their frame (review: not every expired wait;
            // a burst the host cannot repair in time is not a lost retransmission).
            let expired = lane_rx.reassembler().nack_retx_lost_total();
            if expired > nack_expired_seen {
                let trips = latch.trips;
                latch.note_expired(expired - nack_expired_seen, now);
                if latch.trips != trips {
                    win.nack_latch += 1;
                    lane_rx.reassembler().arm_nack(None);
                    log::info!(
                        "UDPVIDEO viewer lane={lane_id:016x} nack off for 30 s: retransmissions lost"
                    );
                }
                nack_expired_seen = expired;
            }
            if let Some(rtt) = nack_rtt.filter(|_| latch.allowed(now)) {
                let nacks = lane_rx.reassembler().nack_candidates(now, rtt);
                if !nacks.is_empty() {
                    if let Ok(mut d) = shared.delayed.lock() {
                        for n in &nacks {
                            d.push(now + NACK_REPEAT, Delayed::Nack(n.clone()));
                        }
                    }
                }
                for n in nacks {
                    // Its frame now counts as settled: the ACK below says so at once.
                    if !changed.contains(&n.display) {
                        changed.push(n.display);
                    }
                    send(&Inner::Nack(n));
                    win.nacks += 1;
                }
            }
        }
        if p.live && acked {
            let now = Instant::now();
            let periodic = now >= next_ack;
            if periodic {
                next_ack = now + ACK_EVERY;
            }
            for a in acks.iter() {
                if !periodic && !changed.contains(&a.display) {
                    continue;
                }
                let settled = lane_rx.reassembler().settled(a.display);
                let ack = Ack {
                    display: a.display,
                    settled: settled.unwrap_or(0),
                    has_settled: settled.is_some(),
                    echo_send_us: a.echo_send_us,
                    hold_us: a.first_at.map_or(ACK_NO_FRAME, |t| {
                        now.saturating_duration_since(t)
                            .as_micros()
                            .min(ACK_NO_FRAME as u128 - 1) as u32
                    }),
                    lost_total: a.lost_total,
                };
                send(&Inner::Ack(ack));
                win.acks += 1;
            }
            if periodic {
                let mut cur = udp_counts(lane_rx.reassembler().stats());
                cur.deliv_peak_kbps = lane_rx.reassembler().deliv_peak_kbps(now);
                let mut delta = cur.minus(&fb_prev);
                delta.add(&fb_carry);
                fb_prev = cur;
                fb_carry = UdpCounts::default();
                if !delta.is_zero() && tx.send(ViewerEvent::Counts(delta)).is_err() {
                    return;
                }
                if tx.send(ViewerEvent::Tick).is_err() {
                    return;
                }
            }
        }
        let now = Instant::now();
        if now.duration_since(win_start) >= WINDOW {
            let (loss, drops) = lane_rx.take_stats();
            fb_carry.add(&udp_counts(&loss).minus(&fb_prev));
            fb_prev = UdpCounts::default();
            win.loss = loss;
            win.drops = drops;
            win.span = now.duration_since(win_start);
            win_start = now;
            if tx
                .send(ViewerEvent::Window(Box::new(std::mem::take(&mut win))))
                .is_err()
            {
                return;
            }
        }
    }
}

/// b30 `h`: the gap after a broken display's `reqs`-th request (1: the first).
fn hold_retry(reqs: u32) -> Duration {
    HOLD_RETRY[(reqs.max(1) as usize - 1).min(HOLD_RETRY.len() - 1)]
}

/// The counters the per-frame feedback reports, from the receiver's window statistics.
fn udp_counts(s: &LossStats) -> UdpCounts {
    UdpCounts {
        datagrams_expected: s.datagrams_expected,
        datagrams_received: s.datagrams_received,
        frames_completed: s.frames_completed,
        frames_lost: s.frames_lost,
        fec_recovered: s.fec_recovered,
        fec_unrecoverable: s.fec_unrecoverable,
        deliv_peak_kbps: 0,
    }
}

fn control(kind: udp_video_control::Kind, lane_id: u64, reason: &str) -> Message {
    let mut misc = Misc::new();
    misc.set_udp_video_control(UdpVideoControl {
        kind: kind.into(),
        lane_id,
        reason: reason.to_owned(),
        ..Default::default()
    });
    let mut msg = Message::new();
    msg.set_misc(misc);
    msg
}

fn keyframe_request(lane_id: u64, display: u8, from: u32, to: u32, gdr_ok: bool) -> Message {
    let mut misc = Misc::new();
    misc.set_udp_video_feedback(UdpVideoFeedback {
        lane_id,
        display: display as i32,
        request_keyframe: true,
        lost_from: from,
        lost_to: to,
        gdr_ok,
        ..Default::default()
    });
    let mut msg = Message::new();
    msg.set_misc(misc);
    msg
}

struct Round {
    /// The session stream's local address, when the session may take a lane.
    local: Option<SocketAddr>,
    /// The host address the session stream reached (direct TCP), when known.
    lan_host: Option<IpAddr>,
    /// Internet lane (M24): the host's address and the rendezvous server, when the session may
    /// take one.
    wan: Option<WanRound>,
    tx: mpsc::UnboundedSender<ViewerEvent>,
}

/// Live: one display's state in the io_loop.
struct LiveDisp {
    display: u8,
    /// The last frame id handed to the decoder path.
    delivered: Option<u32>,
    /// Since the loss that broke this display; frames are dropped until a key frame.
    awaiting: Option<Instant>,
    /// The last key frame request while awaiting.
    last_req: Option<Instant>,
    /// The first frames lost since `awaiting` (what the requests report).
    lost: (u32, u32),
    /// b30 `h`: requests made since `awaiting` began (the `HOLD_RETRY` step).
    reqs: u32,
    /// Broken when a SwitchDisplay started a new epoch, and no frame of the display came in
    /// that epoch yet (it may be a display the session left): no key frame requests and no
    /// watchdog for it until one does.
    parked: bool,
}

/// Live: the io_loop's state of a live lane, kept after the client closed until the host's
/// in-band STOP said which frames went over UDP.
struct LiveLane {
    lane_id: u64,
    /// The ACTIVE marker was read on TCP.
    active: bool,
    /// The epoch UDP frames must carry to be shown now.
    epoch: u8,
    held: VecDeque<LiveFrame>,
    held_since: Option<Instant>,
    /// The EPOCH marker read on TCP: the next SwitchDisplay makes this epoch current.
    next_epoch: Option<u8>,
    /// Since frames arrive only of an epoch that has ended (none reached the decoder since).
    stale_since: Option<Instant>,
    /// The receive side is gone (REQUEST_STOP sent); waiting for the in-band STOP.
    closed: bool,
    displays: Vec<LiveDisp>,
}

impl LiveLane {
    fn new(lane_id: u64) -> Self {
        Self {
            lane_id,
            active: false,
            epoch: 0,
            held: VecDeque::new(),
            held_since: None,
            next_epoch: None,
            stale_since: None,
            closed: false,
            displays: Vec::new(),
        }
    }

    fn disp(&mut self, display: u8) -> &mut LiveDisp {
        let i = match self.displays.iter().position(|d| d.display == display) {
            Some(i) => i,
            None => {
                self.displays.push(LiveDisp {
                    display,
                    delivered: None,
                    awaiting: None,
                    last_req: None,
                    lost: (0, 0),
                    reqs: 0,
                    parked: false,
                });
                self.displays.len() - 1
            }
        };
        &mut self.displays[i]
    }
}

/// `a` is a later epoch than `b`.
fn epoch_ahead(a: u8, b: u8) -> bool {
    (a.wrapping_sub(b) as i8) > 0
}

/// Live counters for the window line.
#[derive(Default)]
struct LiveStats {
    delivered: u64,
    held: u64,
    held_max: usize,
    stale: u64,
    gated: u64,
    kf_req: u64,
    /// Losses a key frame right behind them repaired (no request).
    lost_fixed: u64,
    tcp_drop: u64,
    /// Broken displays resumed at a RECOVERY_POINT frame (M22), and from the loss to the frame
    /// that resumed a broken display (key or recovery point).
    rp: u64,
    fix: Samples,
}

/// The io_loop's lane state across rounds.
#[derive(Default)]
pub struct ViewerLane {
    round: Option<Round>,
    client: Option<UdpVideoClient>,
    matcher: ShadowMatcher,
    peer: String,
    /// When `peer.next()` returned the TCP message being handled.
    tcp_rx_at: Option<Instant>,
    live: Option<LiveLane>,
    /// Displays whose TCP frames are dropped until a key frame: a live lane ended with frames
    /// of them that never reached the decoder.
    tcp_await_key: Vec<i32>,
    /// Live frames ready for the decoder path, in order; b23: true for a wave start that ended a
    /// broken display (the decoder hides the wave); b30: the lane timing.
    ready: VecDeque<(VideoFrame, bool, LaneTiming)>,
    /// b30 `i`: the round's lane input (one per session round: the host's input state is per
    /// connection); linked to the live lane while there is one.
    input: Option<Arc<LaneInput>>,
    /// b23 GDR: the host repairs with waves (Features.gdr) and this viewer takes them.
    gdr: bool,
    udp_bytes: usize,
    stats: LiveStats,
    /// For the per-frame feedback (M23): receiver counters and loss ranges since
    /// `take_feedback`, the ranges bounded by `FEEDBACK_LOST_MAX`.
    fb_counts: UdpCounts,
    fb_lost: Vec<LostRange>,
    /// When the last offer of this round was accepted (`OFFER_MIN_GAP`).
    last_offer: Option<Instant>,
    /// b24: the ping round trip p95 of the last window that had one (`kf_retry`).
    rtt_p95: Option<Duration>,
}

impl ViewerLane {
    /// A new io_loop round. `local` is the session stream's local address when the session is
    /// direct TCP (no KCP, no WebRTC, no relay) and encrypted, else None (a LAN offer is
    /// refused). `wan`: what an internet lane needs when the session is direct (KCP too) and
    /// encrypted and the host's address is known, else None (an internet offer is refused).
    /// `lan_host`: the host address the session stream reached, which a LAN offer must name.
    pub fn begin_round(
        &mut self,
        peer: &str,
        local: Option<SocketAddr>,
        lan_host: Option<IpAddr>,
        wan: Option<WanRound>,
    ) -> mpsc::UnboundedReceiver<ViewerEvent> {
        let (tx, rx) = mpsc::unbounded_channel();
        self.client = None;
        self.live = None;
        self.tcp_await_key.clear();
        self.ready.clear();
        self.stats = LiveStats::default();
        self.fb_counts = UdpCounts::default();
        self.fb_lost.clear();
        self.matcher = ShadowMatcher::default();
        self.peer = peer.to_owned();
        self.last_offer = None;
        self.rtt_p95 = None;
        if let Some(i) = self.input.take() {
            i.set_link(None);
        }
        self.input = Some(Arc::new(LaneInput::new()));
        self.round = Some(Round {
            local,
            lan_host,
            wan,
            tx,
        });
        rx
    }

    pub fn end_round(&mut self) {
        self.close("session round ended");
        self.live = None;
        self.ready.clear();
        self.round = None;
        if let Some(i) = self.input.take() {
            i.set_link(None);
        }
    }

    fn close(&mut self, why: &str) {
        // b30 `i`: input falls back to TCP at the next `poll`.
        if let Some(i) = &self.input {
            i.set_link(None);
        }
        if let Some(c) = self.client.take() {
            log::info!(
                "UDPVIDEO viewer peer={} closed lane={:016x}: {why}",
                self.peer,
                c.lane_id
            );
        }
    }

    /// The host's offer; returns the message to send back when it is refused.
    pub fn on_offer(&mut self, offer: &UdpVideoOffer) -> Option<Message> {
        let peer = self.peer.clone();
        let refuse = |why: String| {
            log::info!(
                "UDPVIDEO viewer peer={peer} refused lane={:016x}: {why}",
                offer.lane_id
            );
            Some(control(
                udp_video_control::Kind::KindRequestStop,
                offer.lane_id,
                &format!("viewer refused: {why}"),
            ))
        };
        if !enabled() {
            return refuse("enable-udp-video is N".to_owned());
        }
        let Some(round) = &self.round else {
            return refuse("no session round".to_owned());
        };
        if self
            .last_offer
            .is_some_and(|t| t.elapsed() < OFFER_MIN_GAP)
        {
            return refuse(format!(
                "offer within {} ms of the last one",
                OFFER_MIN_GAP.as_millis()
            ));
        }
        let checked = if offer.wan {
            if !wan_enabled() {
                return refuse("enable-udp-video-wan is N".to_owned());
            }
            if !wan_allowed() {
                return refuse(
                    "internet lane: a proxy or WebSocket is set on the viewer".to_owned(),
                );
            }
            let Some(wan) = &round.wan else {
                return refuse(
                    "internet lane: session is not encrypted, or is WebRTC".to_owned(),
                );
            };
            check_wan_offer_with(offer, wan, super::opt::sim_wan_local())
        } else {
            let Some(local) = round.local else {
                return refuse("session is not direct encrypted TCP".to_owned());
            };
            check_offer(offer, local, round.lan_host)
        };
        let a = match checked {
            Ok(a) => a,
            Err(why) => return refuse(why),
        };
        let tx = round.tx.clone();
        match self.accept(&a, offer.lane_id, tx) {
            Ok(bound) => {
                // b30: a b30 host offers its caps (0 or absent: a pre-b30 host).
                self.set_offered_caps(offer.caps);
                log::info!(
                    "UDPVIDEO viewer peer={} accepted lane={:016x} mode={} host={} local={} every={} timeout_ms={} fec={} path={} max_datagram={} caps={:x}",
                    self.peer,
                    offer.lane_id,
                    if a.live { "live" } else { "shadow" },
                    a.host,
                    bound,
                    a.every,
                    a.timeout.as_millis(),
                    a.fec,
                    match (&a.wan, a.host.is_ipv4()) {
                        (None, _) => PathClass::Lan.label(),
                        (Some(_), true) => PathClass::WanV4.label(),
                        (Some(_), false) => PathClass::WanV6.label(),
                    },
                    offer.max_datagram,
                    offer.caps
                );
                None
            }
            Err(why) => {
                // The OS error text stays in this log: the host gets a fixed reason.
                log::info!(
                    "UDPVIDEO viewer peer={} lane={:016x} socket setup failed: {why}",
                    self.peer,
                    offer.lane_id
                );
                refuse("socket setup failed".to_owned())
            }
        }
    }

    /// The tail of `on_offer` once an offer passed its checks (harness seam: the lane simulator
    /// calls it with an `Accepted` of its own, e.g. on loopback): ends the current lane, starts
    /// a `UdpVideoClient` for `a` with events to `tx`, and a live lane's state. Returns the bound
    /// local address, or why the socket setup failed.
    pub(crate) fn accept(
        &mut self,
        a: &Accepted,
        lane_id: u64,
        tx: mpsc::UnboundedSender<ViewerEvent>,
    ) -> Result<SocketAddr, String> {
        self.close("replaced by a new offer");
        self.replace_live();
        self.last_offer = Some(Instant::now());
        let (client, bound) = UdpVideoClient::start(a, lane_id, tx)?;
        if a.live {
            // b30 `i`: the round's input goes out on this lane while `CAP_INPUT` is active.
            if let Some(i) = &self.input {
                if let Ok(mut slot) = client.shared.input.lock() {
                    *slot = Some(i.clone());
                }
                i.set_link(Some(client.shared.clone() as Arc<dyn InputLink>));
            }
        }
        self.client = Some(client);
        self.matcher = ShadowMatcher::default();
        if a.live {
            self.live = Some(LiveLane::new(lane_id));
        }
        Ok(bound)
    }

    /// b30: the caps the host offered for the current lane (`UdpVideoOffer.caps`); the READY
    /// echo is built from them. The lane simulator's `accept` leaves them 0 (a pre-b30 host).
    pub(crate) fn set_offered_caps(&mut self, caps: u32) {
        if let Some(c) = &self.client {
            c.shared.offered.store(caps, Ordering::Relaxed);
        }
    }

    /// b30: the READY echo: the offered caps minus the veto (`udp-video-viewer-caps-off`); 0 on
    /// a LAN lane (no lane feature runs there) and from a pre-b30 host.
    fn ready_echo(&self) -> u32 {
        let Some(c) = &self.client else {
            return 0;
        };
        if !c.shared.wan() {
            return 0;
        }
        let echo = c.shared.offered.load(Ordering::Relaxed) & !caps_veto();
        c.shared.echo.store(echo, Ordering::Relaxed);
        echo
    }

    /// b30: the caps active now on the current lane (0 without one; see
    /// [`UdpVideoClient::active_caps`]).
    pub fn active_caps(&self) -> u32 {
        self.client.as_ref().map_or(0, |c| c.active_caps())
    }

    /// b30: the host's profile from its `Profile` (`PROFILE_A` without a fresh one).
    #[allow(dead_code)] // for area 4 (io_loop)
    pub fn prof(&self) -> u8 {
        self.client.as_ref().map_or(PROFILE_A, |c| c.prof())
    }

    /// b30 `i`: the round's lane input. Some for the whole session round (also without a lane:
    /// `offer` then says `Tcp`), so the client must `offer` every input message and `poll` each
    /// loop pass, to deliver the switch back to TCP when a lane ends.
    #[allow(dead_code)] // for area 4 (io_loop)
    pub fn lane_input(&self) -> Option<Arc<LaneInput>> {
        self.input.clone()
    }

    /// b30: the viewer flags now (`p`, `j`, `k`): profile A or B from the host's `Profile` when
    /// a b30 host sends one, otherwise from `udp-video-viewer-ab` on this viewer's clock.
    #[allow(dead_code)] // for area 4 (playout p / j)
    pub fn viewer_flags(&self) -> ViewerFlags {
        let host = self
            .client
            .as_ref()
            .filter(|c| c.shared.host_b30())
            .and_then(|c| c.shared.host_prof());
        ViewerOptions::cached().flags(host, epoch_s())
    }

    /// b30: `prof=A|B flags=<letters> caps=<hex>` for the window lines.
    fn profile_field(&self) -> String {
        let host = self
            .client
            .as_ref()
            .filter(|c| c.shared.host_b30())
            .and_then(|c| c.shared.host_prof());
        let o = ViewerOptions::cached();
        let now_s = epoch_s();
        let letters = o.flags(host, now_s).letters();
        format!(
            "prof={} flags={} caps={:x}",
            if o.profile_b(host, now_s) { "B" } else { "A" },
            if letters.is_empty() { "-" } else { &letters },
            self.active_caps()
        )
    }

    /// A live lane is replaced before its in-band STOP came: whatever it carried is unknown, so
    /// its displays start again on TCP only from a key frame.
    fn replace_live(&mut self) {
        if let Some(l) = self.live.take() {
            if l.active {
                for d in &l.displays {
                    self.await_tcp_key(d.display as i32);
                }
            }
        }
    }

    fn await_tcp_key(&mut self, display: i32) {
        if !self.tcp_await_key.contains(&display) {
            self.tcp_await_key.push(display);
        }
    }

    /// Lane control from the host.
    pub fn on_control(&mut self, c: &UdpVideoControl) {
        let kind = c.kind.enum_value();
        if self.live.as_ref().map(|l| l.lane_id) == Some(c.lane_id) {
            match kind {
                Ok(udp_video_control::Kind::KindActive) => {
                    let peer = self.peer.clone();
                    if let Some(l) = self.live.as_mut() {
                        l.active = true;
                        l.epoch = c.epoch as u8;
                        log::info!(
                            "UDPVIDEO viewer peer={peer} live lane={:016x} epoch={} held={} closed={}",
                            l.lane_id,
                            l.epoch,
                            l.held.len(),
                            l.closed
                        );
                    }
                    self.release_held();
                }
                Ok(udp_video_control::Kind::KindEpoch) => {
                    if let Some(l) = self.live.as_mut() {
                        l.next_epoch = Some(c.epoch as u8);
                    }
                }
                Ok(udp_video_control::Kind::KindStop) => self.finish_live(c),
                _ => {}
            }
            return;
        }
        let ours = self.client.as_ref().map(|c| c.lane_id);
        if ours != Some(c.lane_id) {
            return;
        }
        if kind == Ok(udp_video_control::Kind::KindStop) {
            let why = format!("host stopped: {}", c.reason);
            self.close(&why);
        }
    }

    /// The host ended the live lane. In band, it lists the last frame it gave UDP per display:
    /// a display whose last frame did not reach the decoder takes TCP frames only from a key
    /// frame (the host asked for one).
    fn finish_live(&mut self, c: &UdpVideoControl) {
        let Some(mut l) = self.live.take() else {
            return;
        };
        self.close(&format!(
            "host stopped live lane: {} (in_band={})",
            c.reason, c.in_band
        ));
        if !l.active {
            return;
        }
        let mut broken = Vec::new();
        if c.in_band {
            for lf in &c.last_frames {
                let display = lf.display.clamp(0, u8::MAX as i32) as u8;
                let d = l.disp(display);
                if d.delivered != Some(lf.frame_id) || d.awaiting.is_some() {
                    broken.push(lf.display);
                }
            }
        } else {
            broken.extend(l.displays.iter().map(|d| d.display as i32));
        }
        log::info!(
            "UDPVIDEO viewer peer={} live lane={:016x} back on TCP: key frame awaited on displays {:?}",
            self.peer,
            l.lane_id,
            broken
        );
        for d in broken {
            self.await_tcp_key(d);
        }
    }

    /// A SwitchDisplay was read on TCP. After an EPOCH marker it starts the marker's epoch: UDP
    /// frames of it may be shown now. Without one it is a SwitchDisplay the host sent outside
    /// the video stream (display switch answer, message query), which its tap never counted.
    pub fn on_switch_display(&mut self) {
        if let Some(l) = self.live.as_mut() {
            if !l.active || l.closed {
                return;
            }
            if let Some(epoch) = l.next_epoch.take() {
                l.epoch = epoch;
                for d in l.displays.iter_mut() {
                    d.parked = d.awaiting.is_some();
                }
                self.release_held();
            }
        }
    }

    /// Delivers held frames whose epoch is current, in order; later epochs stay held, earlier
    /// ones are dropped.
    fn release_held(&mut self) {
        let Some(l) = self.live.as_mut() else {
            return;
        };
        if !l.active || l.closed {
            return;
        }
        let held = std::mem::take(&mut l.held);
        l.held_since = None;
        for f in held {
            self.on_live_frame(f);
        }
    }

    fn on_live_frame(&mut self, f: LiveFrame) {
        let Some(l) = self.live.as_mut() else {
            return;
        };
        if l.closed {
            return;
        }
        if !l.active || epoch_ahead(f.epoch, l.epoch) {
            if l.held.len() >= HOLD_MAX {
                if let Some(old) = l.held.pop_front() {
                    // A dropped frame breaks its display's chain: a loss, asked for like one.
                    let d = l.disp(old.display);
                    if d.awaiting.is_none() {
                        d.awaiting = Some(Instant::now());
                        d.lost = (old.frame_id, old.frame_id);
                    }
                }
            }
            l.held.push_back(f);
            l.held_since.get_or_insert_with(Instant::now);
            self.stats.held += 1;
            self.stats.held_max = self.stats.held_max.max(l.held.len());
            return;
        }
        if f.epoch != l.epoch {
            // From before a SwitchDisplay already read: that stream has ended.
            self.stats.stale += 1;
            l.stale_since.get_or_insert_with(Instant::now);
            return;
        }
        let d = l.disp(f.display);
        if std::mem::take(&mut d.parked) && !f.key && !f.recovery {
            // The display is still received: it waits for its key frame from now, and asks.
            d.awaiting = Some(Instant::now());
            d.last_req = None;
            d.reqs = 0;
        }
        // b23 GDR: a wave start the host flagged for this viewer's loss is an entry point.
        let gdr_entry = self.gdr && f.gdr_start && d.awaiting.is_some();
        if d.awaiting.is_some() && !f.key && !f.recovery && !gdr_entry {
            self.stats.gated += 1;
            return;
        }
        if let Some(since) = d.awaiting.take() {
            self.stats.fix.push_duration(since.elapsed());
            if !f.key {
                self.stats.rp += 1;
            }
            d.reqs = 0;
        }
        if f.key || f.recovery || gdr_entry {
            d.last_req = None;
        }
        l.stale_since = None;
        let d = l.disp(f.display);
        d.delivered = Some(f.frame_id);
        self.stats.delivered += 1;
        let timing = LaneTiming {
            first_at: f.first_at,
            assembled_at: f.assembled_at,
            lane_frame_id: f.lane_frame_id,
        };
        self.ready.push_back((f.vf, gdr_entry, timing));
    }

    /// Asks the host to stop the lane; the in-band STOP will still say what went over UDP.
    fn request_stop(&mut self, why: &str) -> Option<Message> {
        let lane_id = self
            .live
            .as_ref()
            .map(|l| l.lane_id)
            .or(self.client.as_ref().map(|c| c.lane_id))?;
        log::warn!(
            "UDPVIDEO viewer peer={} request stop lane={lane_id:016x}: {why}",
            self.peer
        );
        self.close(why);
        if let Some(l) = self.live.as_mut() {
            l.closed = true;
            // Held frames will never be shown: their displays are broken.
            for f in std::mem::take(&mut l.held) {
                l.disp(f.display).awaiting.get_or_insert_with(Instant::now);
            }
        }
        Some(control(
            udp_video_control::Kind::KindRequestStop,
            lane_id,
            why,
        ))
    }

    /// An event of the receive thread; returns a message to send to the host, if any.
    pub fn on_event(&mut self, ev: ViewerEvent) -> Option<Message> {
        let lane_id = self.client.as_ref()?.lane_id;
        match ev {
            ViewerEvent::HelloAck { after, hellos } => {
                // b30: echo the offered caps minus the veto (0: the b27 READY, byte for byte).
                let echo = self.ready_echo();
                log::info!(
                    "UDPVIDEO viewer peer={} ready lane={lane_id:016x} after_ms={} hellos={hellos} caps={echo:x}",
                    self.peer,
                    after.as_millis()
                );
                let mut msg = control(udp_video_control::Kind::KindReady, lane_id, "");
                if echo != 0 {
                    if let Some(message::Union::Misc(m)) = msg.union.as_mut() {
                        if let Some(base::message_proto::misc::Union::UdpVideoControl(c)) =
                            m.union.as_mut()
                        {
                            c.caps = echo;
                        }
                    }
                }
                Some(msg)
            }
            ViewerEvent::Candidate {
                port,
                mapped,
                after,
            } => {
                log::info!(
                    "UDPVIDEO viewer peer={} candidate lane={lane_id:016x} port={port} mapped={mapped} nat_ms={}",
                    self.peer,
                    after.as_millis()
                );
                let mut misc = Misc::new();
                misc.set_udp_video_control(UdpVideoControl {
                    kind: udp_video_control::Kind::KindCandidate.into(),
                    lane_id,
                    port: port as u32,
                    ..Default::default()
                });
                let mut msg = Message::new();
                msg.set_misc(misc);
                Some(msg)
            }
            ViewerEvent::HandshakeFailed(why) => {
                log::warn!(
                    "UDPVIDEO viewer peer={} handshake failed lane={lane_id:016x}: {why} \
                     (UDP from this viewer to the host, or back, is blocked; on an internet \
                     lane also a NAT that maps or filters per destination)",
                    self.peer
                );
                if let Some(i) = &self.input {
                    i.set_link(None);
                }
                self.client = None;
                // No READY went out, so the host never went live.
                self.live = None;
                // The detail (socket errors among it) stays in this log.
                Some(control(
                    udp_video_control::Kind::KindRequestStop,
                    lane_id,
                    "viewer handshake failed",
                ))
            }
            ViewerEvent::Frame(f) => {
                // Branch entry: the copy was parsed on the receive thread.
                let app = Instant::now();
                if let Some((display, pts)) = f.key {
                    self.matcher.on_udp(display, pts, f.completed_at, app);
                }
                None
            }
            ViewerEvent::Live(f) => {
                self.udp_bytes += f.bytes;
                // A hold overflow may break a display: asked for below.
                self.on_live_frame(f);
                self.next_request(lane_id, Instant::now())
            }
            ViewerEvent::Lost {
                display,
                from,
                to,
                repaired,
            } => {
                let now = Instant::now();
                let l = self.live.as_mut()?;
                if self.fb_lost.len() < FEEDBACK_LOST_MAX {
                    self.fb_lost.push(LostRange {
                        display,
                        from,
                        to,
                        repaired,
                    });
                }
                if repaired {
                    // The key frame behind it is the display's next event.
                    self.stats.lost_fixed += 1;
                    return None;
                }
                let d = l.disp(display);
                if d.awaiting.is_none() {
                    d.awaiting = Some(now);
                    d.lost = (from, to);
                }
                // A display already waiting asks nothing new: the key frame it asked for
                // repairs this loss too; `kf_retry` covers a lost key frame or request.
                self.next_request(lane_id, now)
            }
            ViewerEvent::Tick => self.next_request(lane_id, Instant::now()),
            ViewerEvent::Counts(c) => {
                self.fb_counts.add(&c);
                None
            }
            ViewerEvent::Failed(why) => self.request_stop(&why),
            ViewerEvent::Window(w) => {
                self.log_window(lane_id, *w);
                None
            }
            // The io_loop polls the lane input after every event.
            ViewerEvent::InputWake => None,
        }
    }

    /// b30 `h`: the holding rule is on (CAP_HOLD active on this internet lane).
    fn hold(&self) -> bool {
        self.active_caps() & CAP_HOLD != 0
    }

    /// Live: the key frame request due now, if any: a broken display that has not asked yet,
    /// or whose last request is `kf_retry` old. One per call (the next event or tick, 50 ms at
    /// most, takes the next display).
    ///
    /// b30 `h` (CAP_HOLD active): the repeats follow `HOLD_RETRY` (250, 500, 1000, then every
    /// 2000 ms) instead of `kf_retry`. b30 `u` (CAP_REPAIR active): the request also goes on the
    /// lane as a `Repair`, twice.
    fn next_request(&mut self, lane_id: u64, now: Instant) -> Option<Message> {
        let retry = kf_retry(self.rtt_p95);
        let hold = self.hold();
        let l = self.live.as_mut()?;
        if l.closed {
            return None;
        }
        let d = l.displays.iter_mut().find(|d| {
            let gap = if hold {
                hold_retry(d.reqs)
            } else {
                retry
            };
            d.awaiting.is_some()
                && !d.parked
                && d.last_req
                    .map_or(true, |t| now.saturating_duration_since(t) >= gap)
        })?;
        d.last_req = Some(now);
        d.reqs = d.reqs.saturating_add(1);
        self.stats.kf_req += 1;
        let (display, lost) = (d.display, d.lost);
        if let Some(c) = &self.client {
            c.shared.send_repair(display, lost.0, lost.1);
        }
        Some(keyframe_request(lane_id, display, lost.0, lost.1, self.gdr))
    }

    /// b23 GDR: the host advertised waves (Features.gdr > 0) and this viewer takes them; its key
    /// frame requests then say `gdr_ok`.
    pub fn set_gdr(&mut self, on: bool) {
        self.gdr = on;
    }

    /// b23 GDR: the decoder failed inside a wave of `display`: the display is broken again from
    /// the next frame on and asks for a new wave (a key frame where the host cannot). None when
    /// no live lane carries the display (the caller asks for a key frame on TCP).
    pub fn gdr_rerequest(&mut self, display: u8) -> Option<Message> {
        let lane_id = self.client.as_ref()?.lane_id;
        let now = Instant::now();
        let l = self.live.as_mut()?;
        if l.closed || !l.active || !l.displays.iter().any(|d| d.display == display) {
            return None;
        }
        let d = l.disp(display);
        if d.awaiting.is_none() {
            let next = d.delivered.map_or(0, |id| id.wrapping_add(1));
            d.awaiting = Some(now);
            d.lost = (next, next);
        }
        d.last_req = None;
        self.next_request(lane_id, now)
    }

    /// Every status tick (1 s): the live watchdog. Returns the stop request to send, if any.
    pub fn tick(&mut self) -> Option<Message> {
        let l = self.live.as_ref()?;
        if l.closed || self.client.is_none() {
            return None;
        }
        let now = Instant::now();
        if let Some(since) = l.held_since {
            let held = now.saturating_duration_since(since);
            if held >= WATCHDOG {
                let why = if l.active {
                    format!(
                        "UDP frames waited {} ms for the SwitchDisplay of their epoch (at {})",
                        held.as_millis(),
                        l.epoch
                    )
                } else {
                    format!("UDP frames waited {} ms for the ACTIVE marker", held.as_millis())
                };
                return self.request_stop(&why);
            }
        }
        if let Some(since) = l.stale_since {
            let stale = now.saturating_duration_since(since);
            if stale >= WATCHDOG {
                let why = format!(
                    "UDP frames arrive but only of an ended epoch, none shown for {} ms (at {})",
                    stale.as_millis(),
                    l.epoch
                );
                return self.request_stop(&why);
            }
        }
        // b30 `h`: a broken display is held up to HOLD_STOP before the lane is given up.
        let limit = if self.hold() { HOLD_STOP } else { WATCHDOG };
        let broken = l.displays.iter().filter(|d| !d.parked).find_map(|d| {
            d.awaiting
                .filter(|t| now.saturating_duration_since(*t) >= limit)
                .map(|t| (d.display, now.saturating_duration_since(t)))
        });
        if let Some((display, for_)) = broken {
            return self.request_stop(&format!(
                "display {display} without a key frame {} ms after a loss",
                for_.as_millis()
            ));
        }
        None
    }

    /// The next live frame for the decoder path; true: a wave start that ends a broken display
    /// (b23 GDR, the decoder hides the wave). b30: the io_loop and the simulator read
    /// `next_ready_timed`; kept for the tests.
    #[cfg(test)]
    #[inline]
    pub fn next_ready(&mut self) -> Option<(VideoFrame, bool)> {
        self.ready.pop_front().map(|(vf, gdr, _)| (vf, gdr))
    }

    /// b30: `next_ready` with the frame's lane timing (first fragment, assembled, lane frame
    /// id) for the per-frame feedback (`VideoFeedbackFrame` fields 7-9).
    #[allow(dead_code)] // for area 4 (io_loop)
    #[inline]
    pub fn next_ready_timed(&mut self) -> Option<ReadyFrame> {
        self.ready
            .pop_front()
            .map(|(vf, gdr_entry, timing)| ReadyFrame {
                vf,
                gdr_entry,
                timing,
            })
    }

    /// The per-frame feedback's share (M23): receiver counters and loss ranges since the last
    /// call.
    pub fn take_feedback(&mut self) -> (UdpCounts, Vec<LostRange>) {
        (
            std::mem::take(&mut self.fb_counts),
            std::mem::take(&mut self.fb_lost),
        )
    }

    /// Bytes of live frames received since the last call (the session's kB/s).
    #[inline]
    pub fn take_udp_bytes(&mut self) -> usize {
        std::mem::take(&mut self.udp_bytes)
    }

    /// The time `peer.next()` returned the TCP message about to be parsed and handled.
    #[inline]
    pub fn note_tcp_rx(&mut self, at: Instant) {
        self.tcp_rx_at = Some(at);
    }

    /// The TCP copy of a frame, as the io_loop handles it. Returns false when the frame must
    /// be dropped: after a live lane, a display whose UDP frames did not all arrive restarts
    /// on TCP from a key frame. Shadow: stamped with [`Self::note_tcp_rx`], taken before the
    /// message was parsed, like the UDP copy.
    #[inline]
    pub fn on_tcp_frame(&mut self, vf: &VideoFrame) -> bool {
        let at = self.tcp_rx_at.take();
        if self.client.is_some() && self.live.is_none() {
            if let Some(pts) = crate::client::latency::frame_pts(vf) {
                self.matcher
                    .on_tcp(vf.display, pts, at.unwrap_or_else(Instant::now));
            }
        }
        if self.live.is_none() && self.tcp_await_key.is_empty() {
            return true;
        }
        self.on_tcp_frame_live(vf)
    }

    fn on_tcp_frame_live(&mut self, vf: &VideoFrame) -> bool {
        if self.live.as_ref().map_or(false, |l| l.active) {
            // The host sends no TCP video while its live lane is active; one without the STOP
            // before it is out of order: take nothing that may reference a UDP frame.
            self.await_tcp_key(vf.display);
        }
        let Some(i) = self.tcp_await_key.iter().position(|d| *d == vf.display) else {
            return true;
        };
        if super::host::has_key_frame(vf) {
            self.tcp_await_key.swap_remove(i);
            return true;
        }
        self.stats.tcp_drop += 1;
        false
    }

    fn log_window(&mut self, lane_id: u64, mut w: RecvWindow) {
        // b24: the key frame request's repeat follows the round trip (`kf_retry`).
        if let Some((_, p95, _, _)) = w.rtt.summary() {
            self.rtt_p95 = Some(Duration::from_micros(p95.max(0) as u64));
        }
        // b30: `prof= flags= caps=` and the lane feature counters, after the b27 fields.
        let b30 = {
            let input = self.input.as_ref().map(|i| i.stats()).unwrap_or_default();
            let over_p95 = w
                .rx_timeout_over
                .summary()
                .map_or("-".to_owned(), |(_, p95, _, _)| p95.to_string());
            format!(
                "{} nack={} nack_frames={} retx={}/{} retx_fix={} nack_exp={} nack_latch={} timing={} repair={} profiles={} profile_lost={} in={}/{} in_dg={}/{} in_ack={} in_sw={}/{} rx_timeout_over_p95_us={}",
                self.profile_field(),
                w.nacks,
                w.loss.nack_frames,
                w.loss.retx_received,
                w.loss.retx_late,
                w.loss.retx_repaired,
                w.loss.nack_expired,
                w.nack_latch,
                w.timings,
                w.repairs,
                w.profiles,
                w.profile_lost,
                input.lane_events,
                input.tcp_events,
                input.datagrams,
                input.resends,
                w.input_acks,
                input.to_tcp,
                input.to_udp,
                over_p95,
            )
        };
        let l = &w.loss;
        let d = &w.drops;
        if self.live.is_some() {
            let s = std::mem::take(&mut self.stats);
            // Live is a transport, not a probe: its window lines only with enable-latency-log.
            // Harness (Tier R, edit 3/3): agent `view` taps the window line without the option.
            if !crate::client::latency::is_log_enabled() && !super::shim::harness_tap() {
                return;
            }
            log::info!(
                "UDPVIDEO viewer peer={} lane={lane_id:016x} mode=live win_s={:.1} frames={} lost={} gated={} frag_miss={} dgrams={}/{} loss_pct={:.2} reorder={}/{} dup={} late={} bad={} drop={}/{}/{}/{} shown={} held={}/{} stale={} gated_app={} kf_req={} lost_fixed={} tcp_drop={} rp={} fix_ms={} owd_var_ms={} asm_ms={} rtt_ms={} pings={}/{} acks={} rx_err={} fec_rec={} fec_unrec={} fec_shards={} parity={} slow={} key_lost={} rx_gap_max_ms={} stall_wait={} stall_wait_max_ms={} {b30}",
                self.peer,
                w.span.as_secs_f64(),
                l.frames_completed,
                l.frames_lost,
                l.frames_gated,
                l.fragments_missing,
                l.datagrams_received,
                l.datagrams_expected,
                l.datagram_loss() * 100.0,
                l.reorder_events,
                l.reorder_max,
                l.fragments_duplicate,
                l.fragments_late,
                l.fragments_invalid,
                d.malformed,
                d.replayed,
                d.unauthenticated,
                d.bad_inner,
                s.delivered,
                s.held,
                s.held_max,
                s.stale,
                s.gated,
                s.kf_req,
                s.lost_fixed,
                s.tcp_drop,
                s.rp,
                { s.fix }.ms3(),
                w.transit.above_min().ms3(),
                w.assembly.ms3(),
                w.rtt.ms3(),
                w.pings,
                w.pongs,
                w.acks,
                w.recv_errors,
                l.fec_recovered,
                l.fec_unrecoverable,
                l.fec_shards,
                l.parity_received,
                l.frames_slow,
                l.key_lost,
                w.rx_gap_max.as_millis(),
                l.stall_wait,
                l.stall_wait_max_ms,
            );
            return;
        }
        let mut m = self.matcher.take_window();
        log::info!(
            "UDPVIDEO viewer peer={} lane={lane_id:016x} mode=shadow win_s={:.1} frames={} lost={} frag_miss={} dgrams={}/{} loss_pct={:.2} reorder={}/{} dup={} late={} bad={} drop={}/{}/{}/{} matched={} tcp_first={} unpaired={} ahead_net_ms={} ahead_app_ms={} owd_var_ms={} asm_ms={} rtt_ms={} pings={}/{} rx_err={} fec_rec={} fec_unrec={} fec_shards={} parity={} {}",
            self.peer,
            w.span.as_secs_f64(),
            l.frames_completed,
            l.frames_lost,
            l.fragments_missing,
            l.datagrams_received,
            l.datagrams_expected,
            l.datagram_loss() * 100.0,
            l.reorder_events,
            l.reorder_max,
            l.fragments_duplicate,
            l.fragments_late,
            l.fragments_invalid,
            d.malformed,
            d.replayed,
            d.unauthenticated,
            d.bad_inner,
            m.matched,
            m.tcp_first,
            m.udp_unpaired,
            m.ahead_net.ms4(),
            m.ahead_app.ms4(),
            w.transit.above_min().ms3(),
            w.assembly.ms3(),
            w.rtt.ms3(),
            w.pings,
            w.pongs,
            w.recv_errors,
            l.fec_recovered,
            l.fec_unrecoverable,
            l.fec_shards,
            l.parity_received,
            self.profile_field(),
        );
    }
}

fn parse_video(data: &[u8]) -> Option<VideoFrame> {
    match Message::parse_from_bytes(data).ok()?.union? {
        message::Union::VideoFrame(vf) => Some(vf),
        _ => None,
    }
}

#[cfg(test)]
mod latency_tests {
    use super::*;
    use crate::udp_video::host::{
        latency_tests::{counting_hooks, video},
        Mode, Params, UdpVideoHost, VideoTap,
    };
    use base::message_proto::UdpVideoLastFrame;

    fn offer() -> UdpVideoOffer {
        UdpVideoOffer {
            version: 1,
            mode: udp_video_offer::Mode::ModeShadow.into(),
            lane_id: 7,
            secret: vec![9u8; SECRET_LEN].into(),
            ip: vec![192, 168, 1, 5].into(),
            port: 40000,
            max_datagram: 1400,
            shadow_every: 2,
            ..Default::default()
        }
    }

    #[test]
    fn latency_check_offer_rules() {
        let local: SocketAddr = "192.168.1.9:50123".parse().unwrap();
        let a = check_offer(&offer(), local, None).unwrap();
        assert_eq!(a.local, "192.168.1.9".parse::<IpAddr>().unwrap());
        assert_eq!(a.host, "192.168.1.5:40000".parse().unwrap());
        assert_eq!((a.every, a.live, a.timeout, a.fec), (2, false, DEFAULT_TIMEOUT, 0));
        let mut fec_offer = offer();
        fec_offer.fec_percent = 20;
        assert_eq!(check_offer(&fec_offer, local, None).unwrap().fec, 20);
        fec_offer.fec_percent = 900;
        assert_eq!(check_offer(&fec_offer, local, None).unwrap().fec, fec::MAX_PERCENT);
        let mut live = offer();
        live.mode = udp_video_offer::Mode::ModeLive.into();
        // A live offer of lane v1 (the first M20 host, no EPOCH markers) is refused.
        assert!(check_offer(&live, local, None).is_err());
        live.version = LIVE_LANE_VERSION;
        live.timeout_ms = 400;
        let a = check_offer(&live, local, None).unwrap();
        assert_eq!((a.live, a.timeout), (true, Duration::from_millis(400)));
        live.timeout_ms = 50;
        assert_eq!(check_offer(&live, local, None).unwrap().timeout, DEFAULT_TIMEOUT);
        let bad = |f: &dyn Fn(&mut UdpVideoOffer)| {
            let mut o = offer();
            f(&mut o);
            check_offer(&o, local, None).is_err()
        };
        assert!(bad(&|o| o.version = 2));
        assert!(bad(&|o| o.mode = udp_video_offer::Mode::ModeOff.into()));
        assert!(bad(&|o| o.secret = vec![1u8; 16].into()));
        assert!(bad(&|o| o.ip = vec![8, 8, 8, 8].into()));
        assert!(bad(&|o| o.ip = vec![1, 2, 3].into()));
        assert!(bad(&|o| o.port = 0));
        assert!(bad(&|o| o.port = 70000));
        assert!(bad(&|o| o.max_datagram = 9000));
        assert!(check_offer(&offer(), "0.0.0.0:1".parse().unwrap(), None).is_err());
        assert!(check_offer(&offer(), "[fd00::1]:1".parse().unwrap(), None).is_err());
        // The offer must name the host the session stream reached.
        let host = |s: &str| Some(s.parse::<IpAddr>().unwrap());
        assert!(check_offer(&offer(), local, host("192.168.1.5")).is_ok());
        assert!(check_offer(&offer(), local, host("::ffff:192.168.1.5")).is_ok());
        assert!(check_offer(&offer(), local, host("192.168.1.1")).is_err());
    }

    fn next_event(rx: &mut mpsc::UnboundedReceiver<ViewerEvent>) -> ViewerEvent {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match rx.try_recv() {
                Ok(ev) => return ev,
                Err(_) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(2)),
                Err(e) => panic!("no event: {e:?}"),
            }
        }
    }

    fn params(mode: Mode) -> Params {
        Params::from_options(mode, "2", "", "", "")
    }

    /// Host and viewer ends over loopback (the LAN gate is bypassed: it refuses loopback):
    /// HELLO, HELLO_ACK, READY, then every 2nd frame arrives whole as the same message.
    #[test]
    fn loopback_handshake_and_shadow_frames() {
        let lo: IpAddr = "127.0.0.1".parse().unwrap();
        let tap = Arc::new(VideoTap::default());
        let (mut host, offer) =
            UdpVideoHost::start(1, tap.clone(), lo, lo, params(Mode::Shadow), None).unwrap();
        let a = Accepted {
            local: lo,
            host: SocketAddr::new(lo, offer.port as u16),
            secret: offer.secret.as_ref().try_into().unwrap(),
            every: offer.shadow_every,
            live: false,
            timeout: DEFAULT_TIMEOUT,
            fec: offer.fec_percent,
            wan: None,
        };
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (_client, _) = UdpVideoClient::start(&a, offer.lane_id, tx).unwrap();
        match next_event(&mut rx) {
            ViewerEvent::HelloAck { hellos, .. } => assert!(hellos >= 1),
            _ => panic!("expected HELLO_ACK"),
        }
        assert!(host.on_ready(offer.lane_id.wrapping_add(1)).is_err());
        host.on_ready(offer.lane_id).unwrap();
        let sent: Vec<_> = (0..6).map(|pts| video(0, pts * 1000, pts == 0)).collect();
        for m in &sent {
            assert!(tap.route(m, Instant::now()).tcp);
            // The queue holds 4; give the sender thread time so nothing is dropped.
            std::thread::sleep(Duration::from_millis(20));
        }
        let mut got = Vec::new();
        while got.len() < 3 {
            if let ViewerEvent::Frame(f) = next_event(&mut rx) {
                // Parsed on the receive thread.
                assert_eq!(f.key, Some((0, got.len() as i64 * 2000)));
                got.push(Message::parse_from_bytes(&f.data).unwrap());
            }
        }
        assert_eq!(got[0], *sent[0]);
        assert_eq!(got[1], *sent[2]);
        assert_eq!(got[2], *sent[4]);
        assert!(host.check().is_ok());
    }

    /// Live over loopback: frames go to UDP only (the first route carries the ACTIVE marker),
    /// arrive whole and in order with ids from 0, the viewer's ACKs settle the window so every
    /// frame is reported fetched, and shutting down leaves the in-band STOP with the last id.
    #[test]
    fn latency_loopback_live_frames_acks_and_stop() {
        let lo: IpAddr = "127.0.0.1".parse().unwrap();
        let tap = Arc::new(VideoTap::default());
        let (hooks, fetched) = counting_hooks();
        let (mut host, offer) =
            UdpVideoHost::start(2, tap.clone(), lo, lo, params(Mode::Live), Some(hooks)).unwrap();
        assert_eq!(offer.mode.enum_value(), Ok(udp_video_offer::Mode::ModeLive));
        let a = Accepted {
            local: lo,
            host: SocketAddr::new(lo, offer.port as u16),
            secret: offer.secret.as_ref().try_into().unwrap(),
            every: 1,
            live: true,
            timeout: DEFAULT_TIMEOUT,
            fec: 0,
            wan: None,
        };
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (_client, _) = UdpVideoClient::start(&a, offer.lane_id, tx).unwrap();
        match next_event(&mut rx) {
            ViewerEvent::HelloAck { .. } => {}
            _ => panic!("expected HELLO_ACK"),
        }
        host.on_ready(offer.lane_id).unwrap();
        assert!(host.is_live_active());
        let sent: Vec<_> = (0..8).map(|pts| video(0, pts * 500, pts == 0)).collect();
        for (i, m) in sent.iter().enumerate() {
            let r = tap.route(m, Instant::now());
            assert!(!r.tcp);
            assert_eq!(r.before.len(), (i == 0) as usize);
            std::thread::sleep(Duration::from_millis(10));
        }
        let mut got = Vec::new();
        while got.len() < sent.len() {
            match next_event(&mut rx) {
                ViewerEvent::Live(f) => {
                    assert_eq!(f.frame_id, got.len() as u32);
                    assert_eq!(f.key, f.frame_id == 0);
                    got.push(f.vf);
                }
                ViewerEvent::Lost { .. } => panic!("loss on loopback"),
                _ => {}
            }
        }
        for (m, vf) in sent.iter().zip(got) {
            let mut msg = Message::new();
            msg.set_video_frame(vf);
            assert_eq!(msg, **m);
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        while fetched.lock().unwrap().len() < sent.len() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(fetched.lock().unwrap().len(), sent.len());
        assert!(host.acks_seen() > 0);
        assert!(host.check().is_ok());
        assert!(host.qos_delay(3).is_some());
        let info = host.shutdown("test");
        assert!(info.in_band && info.was_live);
        let r = tap.route(&video(0, 9_000, true), Instant::now());
        assert!(r.tcp);
        let Some(message::Union::Misc(m)) = &r.before[0].union else {
            panic!("no marker");
        };
        let Some(base::message_proto::misc::Union::UdpVideoControl(c)) = &m.union else {
            panic!("no control");
        };
        assert_eq!(c.last_frames[0].frame_id, 7);
    }

    /// Internet lane offers (M24): the host IP comes from the session, the bind address is the
    /// wildcard of its family, the datagram budget is capped by the WAN one; LAN and internet
    /// offers never pass each other's check.
    #[test]
    fn latency_check_wan_offer_rules() {
        let wan = WanRound {
            host: Some("81.2.3.4".parse().unwrap()),
            rendezvous: "rs.example".to_owned(),
        };
        let mut o = offer();
        o.ip = Default::default();
        o.wan = true;
        o.max_datagram = 1024;
        let a = check_wan_offer(&o, &wan).unwrap();
        assert_eq!(a.host, "81.2.3.4:40000".parse().unwrap());
        assert_eq!(a.local, "0.0.0.0".parse::<IpAddr>().unwrap());
        assert_eq!(a.wan.as_deref(), Some("rs.example"));
        assert!(check_offer(&o, "192.168.1.9:50123".parse().unwrap(), None).is_err());
        assert!(check_wan_offer(&offer(), &wan).is_err());
        o.max_datagram = 1400;
        assert!(check_wan_offer(&o, &wan).is_err());
        let v6 = WanRound {
            host: Some("2001:db8::2".parse().unwrap()),
            ..wan.clone()
        };
        o.max_datagram = 1184;
        let a = check_wan_offer(&o, &v6).unwrap();
        assert!(a.local.is_ipv6());
        assert_eq!(a.host, "[2001:db8::2]:40000".parse().unwrap());
        let lan = WanRound {
            host: Some("192.168.1.5".parse().unwrap()),
            ..wan.clone()
        };
        assert!(check_wan_offer(&o, &lan).is_err());
        o.port = 0;
        assert!(check_wan_offer(&o, &v6).is_err());
        // b30: v8 (lane caps) toward a host off the LAN or with no known address (relay) while
        // internet lanes are allowed; b27's v5 toward a LAN host (review: no internet or
        // forwarded offer the viewer would refuse or hairpin); nothing for file transfer.
        let on = crate::client::VIEWER_LATENCY_DEFAULTS && enabled();
        let expect = |wan: bool| match (on, wan && wan_allowed()) {
            (false, _) => 0,
            (true, true) => VIEWER_CAPS_VERSION,
            (true, false) => VIEWER_RFI_VERSION,
        };
        assert_eq!(
            advertised_version(ConnType::DEFAULT_CONN, Some("192.168.1.5".parse().unwrap())),
            expect(false)
        );
        assert_eq!(advertised_version(ConnType::DEFAULT_CONN, None), expect(true));
        assert_eq!(
            advertised_version(ConnType::DEFAULT_CONN, Some("81.2.3.4".parse().unwrap())),
            expect(true)
        );
        assert_eq!(
            advertised_version(ConnType::FILE_TRANSFER, Some("81.2.3.4".parse().unwrap())),
            0
        );
    }

    /// Forwarded offers: the host's public address comes from the offer, also on relay (no host
    /// address known), and must be a public unicast address; no NAT query (empty server).
    #[test]
    fn latency_check_forwarded_offer_rules() {
        let relay = WanRound {
            host: None,
            rendezvous: "rs.example".to_owned(),
        };
        let mut o = offer();
        o.wan = true;
        o.max_datagram = 1024;
        o.ip = vec![81, 2, 3, 9].into();
        let a = check_wan_offer(&o, &relay).unwrap();
        assert_eq!(a.host, "81.2.3.9:40000".parse().unwrap());
        assert_eq!(a.local, "0.0.0.0".parse::<IpAddr>().unwrap());
        assert_eq!(a.wan.as_deref(), Some(""));
        // The offer's address wins over the session's on a direct session.
        let direct = WanRound {
            host: Some("81.2.3.4".parse().unwrap()),
            ..relay.clone()
        };
        assert_eq!(
            check_wan_offer(&o, &direct).unwrap().host,
            "81.2.3.9:40000".parse().unwrap()
        );
        for bad in [
            vec![192, 168, 0, 128],
            vec![127, 0, 0, 1],
            vec![224, 0, 0, 1],
            vec![0, 0, 0, 0],
            vec![1, 2, 3],
        ] {
            o.ip = bad.clone().into();
            assert!(check_wan_offer(&o, &relay).is_err(), "{bad:?}");
        }
        // An M24 offer (no address) needs the session's host address.
        o.ip = Default::default();
        assert!(check_wan_offer(&o, &relay).is_err());
    }

    /// An internet lane end to end over loopback (the WAN address checks are bypassed: they
    /// refuse loopback): the host's offer comes through `deliver`, the viewer's thread reports
    /// its candidate before any HELLO, the host takes it and punches, HELLO_ACK, READY, and live
    /// frames arrive whole in WAN-sized datagrams.
    #[test]
    fn latency_loopback_wan_candidate_and_live_frames() {
        let lo: IpAddr = "127.0.0.1".parse().unwrap();
        let tap = Arc::new(VideoTap::default());
        let (hooks, _fetched) = counting_hooks();
        let (offer_tx, offer_rx) = std::sync::mpsc::channel();
        let mut host = UdpVideoHost::start_wan(
            5,
            tap.clone(),
            lo,
            params(Mode::Live),
            Some(hooks),
            String::new(),
            Box::new(move |o| {
                let _ = offer_tx.send(o);
            }),
        )
        .unwrap();
        let offer = offer_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(offer.wan);
        assert_eq!(offer.max_datagram, 1024);
        let a = Accepted {
            local: lo,
            host: SocketAddr::new(lo, offer.port as u16),
            secret: offer.secret.as_ref().try_into().unwrap(),
            every: 1,
            live: true,
            timeout: DEFAULT_TIMEOUT,
            fec: offer.fec_percent,
            wan: Some(String::new()),
        };
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (_client, bound) = UdpVideoClient::start(&a, offer.lane_id, tx).unwrap();
        match next_event(&mut rx) {
            ViewerEvent::Candidate { port, mapped, .. } => {
                assert!(!mapped);
                assert_eq!(port, bound.port());
                host.on_candidate(offer.lane_id, port as u32).unwrap();
            }
            _ => panic!("expected the candidate first"),
        }
        match next_event(&mut rx) {
            ViewerEvent::HelloAck { .. } => {}
            _ => panic!("expected HELLO_ACK"),
        }
        host.on_ready(offer.lane_id).unwrap();
        // Big enough for several WAN datagrams each.
        let sent: Vec<_> = (0..4).map(|pts| video(0, pts * 500, pts == 0)).collect();
        for m in &sent {
            assert!(!tap.route(m, Instant::now()).tcp);
            std::thread::sleep(Duration::from_millis(10));
        }
        let mut got = 0u32;
        while got < sent.len() as u32 {
            match next_event(&mut rx) {
                ViewerEvent::Live(f) => {
                    assert_eq!(f.frame_id, got);
                    got += 1;
                }
                ViewerEvent::Lost { .. } => panic!("loss on loopback"),
                _ => {}
            }
        }
        assert!(host.check().is_ok());
        host.shutdown("test");
    }

    fn live_frame(display: u8, frame_id: u32, epoch: u8, key: bool) -> LiveFrame {
        let m = video(display as i32, frame_id as i64, key);
        let Some(message::Union::VideoFrame(vf)) = m.union.clone() else {
            unreachable!()
        };
        let now = Instant::now();
        LiveFrame {
            vf,
            display,
            frame_id,
            epoch,
            key,
            recovery: false,
            gdr_start: false,
            bytes: 100,
            first_at: now,
            assembled_at: now,
            lane_frame_id: frame_id,
        }
    }

    fn ready_ids(lane: &mut ViewerLane) -> Vec<i64> {
        std::iter::from_fn(|| lane.next_ready())
            .map(|(vf, _)| crate::client::latency::frame_pts(&vf).unwrap())
            .collect()
    }

    fn ctl(kind: udp_video_control::Kind, epoch: u32) -> UdpVideoControl {
        UdpVideoControl {
            kind: kind.into(),
            lane_id: 5,
            epoch,
            ..Default::default()
        }
    }

    /// The io_loop side of a live lane: hold until ACTIVE, epochs and SwitchDisplay, the gate
    /// after a loss, and the in-band STOP deciding which TCP frames may be decoded.
    #[test]
    fn latency_viewer_live_hold_epoch_gate_and_stop() {
        let mut lane = ViewerLane::default();
        lane.live = Some(LiveLane::new(5));
        // Before ACTIVE: held.
        lane.on_live_frame(live_frame(0, 0, 3, true));
        lane.on_live_frame(live_frame(0, 1, 3, false));
        assert!(ready_ids(&mut lane).is_empty());
        lane.on_control(&ctl(udp_video_control::Kind::KindActive, 3));
        assert_eq!(ready_ids(&mut lane), vec![0, 1]);
        // A frame of the next epoch waits for the SwitchDisplay; a stale one is dropped.
        lane.on_live_frame(live_frame(0, 2, 4, true));
        lane.on_live_frame(live_frame(0, 3, 2, false));
        assert!(ready_ids(&mut lane).is_empty());
        assert!(lane.live.as_ref().unwrap().stale_since.is_some());
        // A SwitchDisplay without an EPOCH marker (sent outside the video stream, which the
        // host's tap never counts) leaves the epoch alone.
        lane.on_switch_display();
        assert!(ready_ids(&mut lane).is_empty());
        assert_eq!(lane.live.as_ref().unwrap().epoch, 3);
        lane.on_control(&ctl(udp_video_control::Kind::KindEpoch, 4));
        assert!(ready_ids(&mut lane).is_empty());
        lane.on_switch_display();
        assert_eq!(ready_ids(&mut lane), vec![2]);
        assert!(lane.live.as_ref().unwrap().stale_since.is_none());
        // The marker is used once.
        lane.on_switch_display();
        assert_eq!(lane.live.as_ref().unwrap().epoch, 4);
        assert_eq!((lane.stats.stale, lane.stats.held), (1, 3));
        // A loss on display 0: P-frames are dropped until a key frame.
        lane.live.as_mut().unwrap().disp(0).awaiting = Some(Instant::now());
        lane.on_live_frame(live_frame(0, 5, 4, false));
        lane.on_live_frame(live_frame(0, 6, 4, true));
        lane.on_live_frame(live_frame(1, 0, 4, true));
        assert_eq!(ready_ids(&mut lane), vec![6, 0]);
        assert_eq!(lane.stats.gated, 1);
        // In-band STOP: display 0's last UDP frame (7) never came, display 1's did.
        let mut stop = ctl(udp_video_control::Kind::KindStop, 0);
        stop.in_band = true;
        stop.last_frames = vec![
            UdpVideoLastFrame {
                display: 0,
                frame_id: 7,
                ..Default::default()
            },
            UdpVideoLastFrame {
                display: 1,
                frame_id: 0,
                ..Default::default()
            },
        ];
        lane.on_control(&stop);
        assert!(lane.live.is_none());
        assert_eq!(lane.tcp_await_key, vec![0]);
        let tcp = |d: i32, key: bool| {
            let m = video(d, 1, key);
            let Some(message::Union::VideoFrame(vf)) = m.union.clone() else {
                unreachable!()
            };
            vf
        };
        assert!(lane.on_tcp_frame(&tcp(1, false)));
        assert!(!lane.on_tcp_frame(&tcp(0, false)));
        assert!(lane.on_tcp_frame(&tcp(0, true)));
        assert!(lane.on_tcp_frame(&tcp(0, false)));
        assert_eq!(lane.stats.tcp_drop, 1);
    }

    /// A display broken when a SwitchDisplay starts a new epoch asks for nothing until a frame
    /// of it comes in that epoch (the session may have left it).
    #[test]
    fn latency_viewer_live_switch_parks_a_left_display() {
        let mut lane = ViewerLane::default();
        lane.live = Some(LiveLane::new(5));
        lane.on_control(&ctl(udp_video_control::Kind::KindActive, 0));
        lane.on_live_frame(live_frame(0, 0, 0, true));
        lane.live.as_mut().unwrap().disp(0).awaiting = Some(Instant::now() - WATCHDOG);
        lane.on_control(&ctl(udp_video_control::Kind::KindEpoch, 1));
        lane.on_switch_display();
        let now = Instant::now();
        assert!(lane.next_request(5, now).is_none());
        // Display 1 is the new one; display 0 stays parked.
        lane.on_live_frame(live_frame(1, 0, 1, true));
        assert!(lane.next_request(5, now).is_none());
        // A P-frame of display 0 in the new epoch: still gated, and now it asks.
        lane.on_live_frame(live_frame(0, 1, 1, false));
        assert_eq!(ready_ids(&mut lane), vec![0, 0]);
        assert!(lane.next_request(5, Instant::now()).is_some());
    }

    /// M22: a broken display resumes at a RECOVERY_POINT frame as at a key frame, and the
    /// window counts it and the time to repair.
    #[test]
    fn latency_viewer_live_recovery_point_resumes() {
        let mut lane = ViewerLane::default();
        lane.live = Some(LiveLane::new(5));
        lane.on_control(&ctl(udp_video_control::Kind::KindActive, 0));
        lane.on_live_frame(live_frame(0, 0, 0, true));
        lane.live.as_mut().unwrap().disp(0).awaiting = Some(Instant::now());
        lane.live.as_mut().unwrap().disp(0).last_req = Some(Instant::now());
        lane.on_live_frame(live_frame(0, 1, 0, false));
        let mut rp = live_frame(0, 2, 0, false);
        rp.recovery = true;
        lane.on_live_frame(rp);
        lane.on_live_frame(live_frame(0, 3, 0, false));
        assert_eq!(ready_ids(&mut lane), vec![0, 2, 3]);
        let d = lane.live.as_mut().unwrap().disp(0);
        assert!(d.awaiting.is_none() && d.last_req.is_none());
        assert_eq!((lane.stats.gated, lane.stats.rp), (1, 1));
        assert!(lane.stats.fix.summary().is_some());
        // A recovery point on a display that is not broken is just the next frame.
        let mut rp = live_frame(0, 4, 0, false);
        rp.recovery = true;
        lane.on_live_frame(rp);
        assert_eq!(ready_ids(&mut lane), vec![4]);
        assert_eq!(lane.stats.rp, 1);
    }

    /// The watchdog asks to stop a live lane whose display stays broken; frames that come
    /// after the request are not shown, and the in-band STOP then marks the display.
    #[test]
    fn latency_viewer_live_watchdog() {
        let lo: IpAddr = "127.0.0.1".parse().unwrap();
        let a = Accepted {
            local: lo,
            host: SocketAddr::new(lo, 9),
            secret: [1u8; SECRET_LEN],
            every: 1,
            live: true,
            timeout: DEFAULT_TIMEOUT,
            fec: 0,
            wan: None,
        };
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut lane = ViewerLane::default();
        let (client, _) = UdpVideoClient::start(&a, 5, tx).unwrap();
        lane.client = Some(client);
        lane.live = Some(LiveLane::new(5));
        lane.on_control(&ctl(udp_video_control::Kind::KindActive, 0));
        assert!(lane.tick().is_none());
        // A loss a key frame right behind it repaired asks nothing and breaks nothing.
        let lost = |from: u32, to: u32, repaired: bool| ViewerEvent::Lost {
            display: 0,
            from,
            to,
            repaired,
        };
        assert!(lane.on_event(lost(1, 1, true)).is_none());
        assert!(lane.live.as_mut().unwrap().disp(0).awaiting.is_none());
        assert_eq!(lane.stats.lost_fixed, 1);
        // A loss: one key frame request at once; a later loss while waiting asks nothing.
        let req = lane.on_event(lost(3, 4, false)).expect("request");
        let Some(message::Union::Misc(m)) = &req.union else {
            panic!("no misc")
        };
        let Some(base::message_proto::misc::Union::UdpVideoFeedback(f)) = &m.union else {
            panic!("no feedback")
        };
        assert_eq!((f.display, f.lost_from, f.lost_to), (0, 3, 4));
        assert!(lane.on_event(lost(6, 6, false)).is_none());
        assert!(lane.on_event(ViewerEvent::Tick).is_none());
        // No key frame within the repeat (b24: 400 ms without a round trip estimate): the next
        // tick asks again, still for the first loss.
        let d = lane.live.as_mut().unwrap().disp(0);
        d.last_req = Some(Instant::now() - KF_RETRY);
        assert!(lane.on_event(ViewerEvent::Tick).is_none());
        let d = lane.live.as_mut().unwrap().disp(0);
        d.last_req = Some(Instant::now() - KF_RETRY_NO_RTT);
        assert!(lane.on_event(ViewerEvent::Tick).is_some());
        assert!(lane.on_event(ViewerEvent::Tick).is_none());
        assert_eq!(lane.stats.kf_req, 2);
        // The per-frame feedback (M23) gets every range, repaired or not, and the counters.
        let counts = UdpCounts {
            datagrams_expected: 10,
            datagrams_received: 9,
            ..Default::default()
        };
        assert!(lane.on_event(ViewerEvent::Counts(counts)).is_none());
        let (c, ranges) = lane.take_feedback();
        assert_eq!(c, counts);
        assert_eq!(
            ranges
                .iter()
                .map(|r| (r.from, r.to, r.repaired))
                .collect::<Vec<_>>(),
            vec![(1, 1, true), (3, 4, false), (6, 6, false)]
        );
        assert!(lane.take_feedback().1.is_empty());
        // The key frame ends the wait; a new loss then asks at once.
        lane.on_live_frame(live_frame(0, 7, 0, true));
        assert_eq!(ready_ids(&mut lane), vec![7]);
        assert!(lane.on_event(lost(8, 8, false)).is_some());
        lane.live.as_mut().unwrap().disp(0).awaiting = Some(Instant::now() - WATCHDOG);
        let stop = lane.tick().expect("watchdog");
        let Some(message::Union::Misc(m)) = &stop.union else {
            panic!("no misc")
        };
        let Some(base::message_proto::misc::Union::UdpVideoControl(c)) = &m.union else {
            panic!("no control")
        };
        assert_eq!(
            c.kind.enum_value(),
            Ok(udp_video_control::Kind::KindRequestStop)
        );
        assert!(lane.client.is_none() && lane.live.as_ref().unwrap().closed);
        lane.on_live_frame(live_frame(0, 9, 0, true));
        assert!(ready_ids(&mut lane).is_empty());
        let mut stop = ctl(udp_video_control::Kind::KindStop, 0);
        stop.in_band = true;
        stop.last_frames = vec![UdpVideoLastFrame {
            display: 0,
            frame_id: 9,
            ..Default::default()
        }];
        lane.on_control(&stop);
        assert_eq!(lane.tcp_await_key, vec![0]);
    }

    fn live_lane_with_client() -> ViewerLane {
        let lo: IpAddr = "127.0.0.1".parse().unwrap();
        let a = Accepted {
            local: lo,
            host: SocketAddr::new(lo, 9),
            secret: [1u8; SECRET_LEN],
            every: 1,
            live: true,
            timeout: DEFAULT_TIMEOUT,
            fec: 0,
            wan: None,
        };
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut lane = ViewerLane::default();
        let (client, _) = UdpVideoClient::start(&a, 5, tx).unwrap();
        lane.client = Some(client);
        lane.live = Some(LiveLane::new(5));
        lane
    }

    /// A full hold buffer drops its oldest frame as a loss and asks for a key frame for it.
    #[test]
    fn latency_viewer_live_hold_overflow_requests() {
        let mut lane = live_lane_with_client();
        for id in 0..HOLD_MAX as u32 {
            assert!(lane
                .on_event(ViewerEvent::Live(live_frame(0, id, 0, id == 0)))
                .is_none());
        }
        let req = lane
            .on_event(ViewerEvent::Live(live_frame(0, HOLD_MAX as u32, 0, false)))
            .expect("request for the dropped frame");
        let Some(message::Union::Misc(m)) = &req.union else {
            panic!("no misc")
        };
        let Some(base::message_proto::misc::Union::UdpVideoFeedback(f)) = &m.union else {
            panic!("no feedback")
        };
        assert_eq!((f.display, f.lost_from, f.lost_to), (0, 0, 0));
        // After ACTIVE the rest is gated until the key frame asked for.
        lane.on_control(&ctl(udp_video_control::Kind::KindActive, 0));
        assert!(ready_ids(&mut lane).is_empty());
        assert_eq!(lane.stats.gated, HOLD_MAX as u64);
    }

    /// Frames that arrive only of an ended epoch, or wait for a SwitchDisplay, for a second
    /// stop the lane.
    #[test]
    fn latency_viewer_live_stale_and_held_watchdog() {
        let mut lane = live_lane_with_client();
        lane.on_control(&ctl(udp_video_control::Kind::KindActive, 3));
        lane.on_live_frame(live_frame(0, 0, 2, true));
        assert!(lane.tick().is_none());
        lane.live.as_mut().unwrap().stale_since = Some(Instant::now() - WATCHDOG);
        assert!(lane.tick().is_some());
        assert!(lane.live.as_ref().unwrap().closed);

        let mut lane = live_lane_with_client();
        lane.on_control(&ctl(udp_video_control::Kind::KindActive, 3));
        lane.on_live_frame(live_frame(0, 0, 4, true));
        assert!(lane.tick().is_none());
        lane.live.as_mut().unwrap().held_since = Some(Instant::now() - WATCHDOG);
        assert!(lane.tick().is_some());
        assert!(lane.live.as_ref().unwrap().closed);
    }

    /// b24: the key frame request repeats after 2 x the round trip p95 + 100 ms, 250..=600 ms;
    /// 400 ms before the first estimate.
    #[test]
    fn latency_b24_kf_retry_follows_rtt() {
        let ms = |n: u64| Duration::from_millis(n);
        assert_eq!(kf_retry(None), ms(400));
        assert_eq!(kf_retry(Some(ms(60))), ms(250));
        assert_eq!(kf_retry(Some(ms(180))), ms(460));
        assert_eq!(kf_retry(Some(ms(400))), ms(600));
    }
}

/// Harness seams (`ViewerLane::accept`, `check_wan_offer_with`).
#[cfg(test)]
mod seam_tests;

/// b30 viewer lane (B30-SPEC 1.1-1.3, 2.2, 3 "Area 3").
#[cfg(test)]
mod b30_tests {
    use super::*;
    use crate::udp_video::{
        caps::CAP_ALL,
        fragment::{fragment, FrameMeta},
        opt,
        packet::{Profile, VideoHeader},
    };
    use base::message_proto::{EncodedVideoFrame, EncodedVideoFrames};

    const SECRET: [u8; SECRET_LEN] = [0x37; SECRET_LEN];

    fn lo() -> IpAddr {
        "127.0.0.1".parse().unwrap()
    }

    fn accepted(host: SocketAddr, wan: bool) -> Accepted {
        Accepted {
            local: lo(),
            host,
            secret: SECRET,
            every: 1,
            live: true,
            timeout: Duration::from_millis(1000),
            fec: 0,
            wan: wan.then(String::new),
        }
    }

    /// A round with a live lane toward `host` (nothing answers there unless the test does).
    fn lane_toward(
        host: SocketAddr,
        wan: bool,
    ) -> (ViewerLane, mpsc::UnboundedReceiver<ViewerEvent>) {
        let mut lane = ViewerLane::default();
        drop(lane.begin_round("b30", None, None, None));
        let (tx, rx) = mpsc::unbounded_channel();
        lane.accept(&accepted(host, wan), 5, tx).unwrap();
        (lane, rx)
    }

    fn control_of(m: &Message) -> UdpVideoControl {
        match &m.union {
            Some(message::Union::Misc(misc)) => match &misc.union {
                Some(base::message_proto::misc::Union::UdpVideoControl(c)) => c.clone(),
                _ => panic!("not a lane control"),
            },
            _ => panic!("not a misc"),
        }
    }

    fn hello_ack(lane: &mut ViewerLane) -> Message {
        lane.on_event(ViewerEvent::HelloAck {
            after: Duration::ZERO,
            hellos: 1,
        })
        .expect("READY")
    }

    fn shared(lane: &ViewerLane) -> Arc<LaneShared> {
        lane.client.as_ref().unwrap().shared.clone()
    }

    /// The READY echo is the offered caps minus `udp-video-viewer-caps-off`; a pre-b30 host
    /// (no caps) gets the b27 READY byte for byte, and so does a LAN lane.
    #[test]
    fn b30_viewer_ready_echo_and_veto() {
        let nine = SocketAddr::new(lo(), 9);
        let (mut lane, _rx) = lane_toward(nine, true);
        opt::set_local_override(OPTION_VIEWER_CAPS_OFF, "");
        assert_eq!(control_of(&hello_ack(&mut lane)), control_of(&control(udp_video_control::Kind::KindReady, 5, "")));
        lane.set_offered_caps(CAP_ALL);
        let r = control_of(&hello_ack(&mut lane));
        assert_eq!((r.kind.enum_value(), r.caps), (Ok(udp_video_control::Kind::KindReady), CAP_ALL));
        opt::set_local_override(OPTION_VIEWER_CAPS_OFF, "nK x");
        assert_eq!(control_of(&hello_ack(&mut lane)).caps, CAP_ALL & !(CAP_NACK | CAP_KEEPALIVE));
        // The host's Profile can only activate what was echoed.
        assert_eq!(shared(&lane).echo.load(Ordering::Relaxed), CAP_ALL & !(CAP_NACK | CAP_KEEPALIVE));
        // A LAN lane echoes nothing.
        let (mut lan, _rx2) = lane_toward(nine, false);
        lan.set_offered_caps(CAP_ALL);
        opt::set_local_override(OPTION_VIEWER_CAPS_OFF, "");
        assert_eq!(control_of(&hello_ack(&mut lan)).caps, 0);
        shared(&lan).active.store(CAP_ALL, Ordering::Relaxed);
        assert_eq!(lan.active_caps(), 0);
        opt::clear_local_override(OPTION_VIEWER_CAPS_OFF);
        lane.end_round();
        lan.end_round();
    }

    /// Viewer flags: unset is `p`, `-` none; profile B from the host's Profile when a b30 host
    /// sends one, otherwise from `udp-video-viewer-ab` on the local clock.
    #[test]
    fn b30_viewer_flags_follow_the_profile() {
        let o = ViewerOptions::from_strings("", "", "");
        assert_eq!(o.flags(None, 12345).letters(), "p");
        let o = ViewerOptions::from_strings("-", "jk", "60");
        assert_eq!(o.flags(None, 59).letters(), "");
        assert_eq!(o.flags(None, 60).letters(), "jk");
        assert_eq!(o.flags(Some(PROFILE_B), 0).letters(), "jk");
        assert_eq!(o.flags(Some(PROFILE_A), 60).letters(), "");
        assert_eq!(ViewerOptions::from_strings("pj", "", "x").ab_s, 0);
        // The lane: a fresh Profile from a b30 host decides; without one the local clock.
        let (mut lane, _rx) = lane_toward(SocketAddr::new(lo(), 9), true);
        opt::set_local_override(OPTION_VIEWER_FLAGS, "pk");
        opt::set_local_override(OPTION_VIEWER_FLAGS_B, "j");
        opt::set_local_override(OPTION_VIEWER_AB, "");
        assert_eq!(lane.viewer_flags().letters(), "pk");
        let s = shared(&lane);
        s.prof.store(PROFILE_B, Ordering::Relaxed);
        s.profile_fresh.store(true, Ordering::Relaxed);
        // A pre-b30 host sends no Profile: its prof is not taken.
        assert_eq!(lane.viewer_flags().letters(), "pk");
        lane.set_offered_caps(CAP_ALL);
        assert_eq!(lane.viewer_flags().letters(), "j");
        assert_eq!(lane.prof(), PROFILE_B);
        s.profile_fresh.store(false, Ordering::Relaxed);
        assert_eq!((lane.viewer_flags().letters().as_str(), lane.prof()), ("pk", PROFILE_A));
        for k in [OPTION_VIEWER_FLAGS, OPTION_VIEWER_FLAGS_B, OPTION_VIEWER_AB] {
            opt::clear_local_override(k);
        }
        lane.end_round();
    }

    /// `k`: pings every 20 ms only on a live internet lane with CAP_KEEPALIVE active, or with
    /// the viewer's own `k` against a pre-b30 host; otherwise every 200 ms.
    #[test]
    fn b30_viewer_keepalive_ping_interval() {
        let wan = LaneShared::new(&SECRET, 1, PathClass::WanV4, None);
        let lan = LaneShared::new(&SECRET, 1, PathClass::Lan, None);
        opt::set_local_override(OPTION_VIEWER_FLAGS, "p");
        assert_eq!(ping_every(&wan, true), PING_EVERY);
        opt::set_local_override(OPTION_VIEWER_FLAGS, "pk");
        assert_eq!(ping_every(&wan, true), KEEPALIVE_EVERY);
        assert_eq!(ping_every(&wan, false), PING_EVERY);
        assert_eq!(ping_every(&lan, true), PING_EVERY);
        // A b30 host: its profile decides, not the viewer's letter.
        wan.offered.store(CAP_ALL, Ordering::Relaxed);
        assert_eq!(ping_every(&wan, true), PING_EVERY);
        wan.active.store(CAP_KEEPALIVE, Ordering::Relaxed);
        opt::set_local_override(OPTION_VIEWER_FLAGS, "-");
        assert_eq!(ping_every(&wan, true), KEEPALIVE_EVERY);
        lan.offered.store(CAP_ALL, Ordering::Relaxed);
        lan.active.store(CAP_KEEPALIVE, Ordering::Relaxed);
        assert_eq!(ping_every(&lan, true), PING_EVERY);
        opt::clear_local_override(OPTION_VIEWER_FLAGS);
    }

    /// `h`: with CAP_HOLD active a broken display asks again after 250, 500, 1000, 2000, 2000 ms
    /// and the lane is given up only after 5 s; `u`: every request also goes on the lane. Without
    /// the caps it is the b27 rule (`kf_retry`, stop after 1 s, no lane repair).
    #[test]
    fn b30_viewer_watchdog_schedule() {
        let ms = |n: u64| Duration::from_millis(n);
        let (mut lane, _rx) = lane_toward(SocketAddr::new(lo(), 9), true);
        let s = shared(&lane);
        s.active.store(CAP_HOLD | CAP_REPAIR, Ordering::Relaxed);
        lane.on_control(&UdpVideoControl {
            kind: udp_video_control::Kind::KindActive.into(),
            lane_id: 5,
            ..Default::default()
        });
        let lost = ViewerEvent::Lost {
            display: 0,
            from: 3,
            to: 4,
            repaired: false,
        };
        assert!(lane.on_event(lost).is_some());
        assert_eq!(s.req_id.load(Ordering::Relaxed), 1);
        for (k, gap) in [250u64, 500, 1000, 2000, 2000].into_iter().enumerate() {
            let now = Instant::now();
            lane.live.as_mut().unwrap().disp(0).last_req = Some(now - ms(gap - 1));
            assert!(lane.next_request(5, now).is_none(), "step {k}");
            lane.live.as_mut().unwrap().disp(0).last_req = Some(now - ms(gap));
            assert!(lane.next_request(5, now).is_some(), "step {k}");
            assert_eq!(s.req_id.load(Ordering::Relaxed), k as u32 + 2);
        }
        lane.live.as_mut().unwrap().disp(0).awaiting = Some(Instant::now() - ms(4900));
        assert!(lane.tick().is_none());
        lane.live.as_mut().unwrap().disp(0).awaiting = Some(Instant::now() - HOLD_STOP);
        let stop = lane.tick().expect("stop after 5 s");
        assert_eq!(
            control_of(&stop).kind.enum_value(),
            Ok(udp_video_control::Kind::KindRequestStop)
        );
        // b27: no caps.
        let (mut b27, _rx2) = lane_toward(SocketAddr::new(lo(), 9), true);
        let s27 = shared(&b27);
        b27.on_control(&UdpVideoControl {
            kind: udp_video_control::Kind::KindActive.into(),
            lane_id: 5,
            ..Default::default()
        });
        assert!(b27
            .on_event(ViewerEvent::Lost {
                display: 0,
                from: 1,
                to: 1,
                repaired: false
            })
            .is_some());
        let now = Instant::now();
        b27.live.as_mut().unwrap().disp(0).last_req = Some(now - ms(250));
        assert!(b27.next_request(5, now).is_none());
        b27.live.as_mut().unwrap().disp(0).last_req = Some(now - KF_RETRY_NO_RTT);
        assert!(b27.next_request(5, now).is_some());
        assert_eq!(s27.req_id.load(Ordering::Relaxed), 0);
        b27.live.as_mut().unwrap().disp(0).awaiting = Some(Instant::now() - WATCHDOG);
        assert!(b27.tick().is_some());
        lane.end_round();
        b27.end_round();
    }

    /// The host end, by hand: answers HELLO and PING, sends what the test says, records what
    /// the viewer sends.
    struct FakeHost {
        sock: UdpSocket,
        tx: LaneSender,
        rx: LaneReceiver,
        peer: Option<SocketAddr>,
        got: Vec<Received>,
        pongs: u32,
        errors: Vec<String>,
    }

    impl FakeHost {
        fn new() -> Self {
            let sock = UdpSocket::bind(SocketAddr::new(lo(), 0)).unwrap();
            sock.set_read_timeout(Some(Duration::from_millis(1))).unwrap();
            Self {
                sock,
                tx: LaneSender::new(&SECRET, 5, Role::Host, PathClass::WanV4),
                rx: LaneReceiver::new(&SECRET, 5, Role::Host, Default::default()),
                peer: None,
                got: Vec::new(),
                pongs: 0,
                errors: Vec::new(),
            }
        }

        fn addr(&self) -> SocketAddr {
            self.sock.local_addr().unwrap()
        }

        fn send(&mut self, inner: &Inner) {
            let d = self.tx.seal(inner).unwrap();
            self.sock.send_to(&d, self.peer.unwrap()).unwrap();
        }

        fn poll_once(&mut self) {
            let mut buf = [0u8; 2048];
            let (n, from) = match self.sock.recv_from(&mut buf) {
                Ok(v) => v,
                Err(e) if net::is_timeout(&e) => return,
                Err(e) => {
                    self.errors.push(e.to_string());
                    return;
                }
            };
            let r = match self.rx.on_datagram(&mut buf[..n], Instant::now()) {
                Ok(r) => r,
                Err(e) => {
                    self.errors.push(format!("{e:?}"));
                    return;
                }
            };
            match &r {
                Received::Hello { lane_id } => {
                    self.peer = Some(from);
                    self.send(&Inner::HelloAck { lane_id: *lane_id });
                }
                Received::Ping { id, send_us } => {
                    self.send(&Inner::Pong {
                        id: *id,
                        echo_us: *send_us,
                    });
                    self.pongs += 1;
                }
                _ => {}
            }
            self.got.push(r);
        }

        fn nacks(&self) -> Vec<Nack> {
            self.got
                .iter()
                .filter_map(|r| match r {
                    Received::Nack(n) => Some(n.clone()),
                    _ => None,
                })
                .collect()
        }
    }

    fn video_msg(pts: i64, key: bool) -> Message {
        let mut frames = EncodedVideoFrames::new();
        frames.frames.push(EncodedVideoFrame {
            data: vec![(pts as u8).wrapping_mul(7); 2500 + pts as usize * 100].into(),
            key,
            pts,
            ..Default::default()
        });
        let mut vf = VideoFrame::new();
        vf.set_h265s(frames);
        let mut msg = Message::new();
        msg.set_video_frame(vf);
        msg
    }

    /// The viewer's side of a session against `FakeHost`.
    struct Run {
        host: FakeHost,
        lane: ViewerLane,
        rx: mpsc::UnboundedReceiver<ViewerEvent>,
        ready: Option<Message>,
        lost: u32,
        shown: Vec<(VideoFrame, LaneTiming)>,
    }

    impl Run {
        fn start(offered: u32) -> Self {
            let host = FakeHost::new();
            let (mut lane, rx) = lane_toward(host.addr(), true);
            if offered != 0 {
                lane.set_offered_caps(offered);
            }
            let mut run = Self {
                host,
                lane,
                rx,
                ready: None,
                lost: 0,
                shown: Vec::new(),
            };
            run.pump_until(Duration::from_secs(5), |r| r.ready.is_some());
            run.lane.on_control(&UdpVideoControl {
                kind: udp_video_control::Kind::KindActive.into(),
                lane_id: 5,
                ..Default::default()
            });
            // A round trip sample for the NACK gate.
            run.pump_until(Duration::from_secs(2), |r| r.host.pongs > 0);
            run.pump_for(Duration::from_millis(30));
            run
        }

        fn pump_once(&mut self) {
            self.host.poll_once();
            while let Ok(ev) = self.rx.try_recv() {
                let hello = matches!(ev, ViewerEvent::HelloAck { .. });
                if matches!(ev, ViewerEvent::Lost { .. }) {
                    self.lost += 1;
                }
                let out = self.lane.on_event(ev);
                if hello {
                    self.ready = out;
                }
            }
            while let Some(f) = self.lane.next_ready_timed() {
                self.shown.push((f.vf, f.timing));
            }
        }

        fn pump_until(&mut self, limit: Duration, done: impl Fn(&Self) -> bool) {
            let end = Instant::now() + limit;
            while !done(self) {
                assert!(
                    Instant::now() < end,
                    "timed out: lost={} shown={} caps={:x} pongs={} errors={:?} host got {:?}",
                    self.lost,
                    self.shown.len(),
                    self.lane.active_caps(),
                    self.host.pongs,
                    self.host.errors,
                    self.host
                        .got
                        .iter()
                        .map(|g| match g { Received::Ping { .. } => "P".to_owned(), Received::Ack(_) => "A".to_owned(), g => format!("{g:?}") })
                        .collect::<Vec<_>>()
                );
                self.pump_once();
            }
        }

        fn pump_for(&mut self, d: Duration) {
            let end = Instant::now() + d;
            while Instant::now() < end {
                self.pump_once();
            }
        }

        /// Sends frames 0..3, frame 1 without its fragment 1. Returns frame 1's missing
        /// fragment and the messages.
        fn send_frames(&mut self) -> ((VideoHeader, Vec<u8>), Vec<Message>) {
            let msgs: Vec<Message> = (0..3).map(|i| video_msg(i, i == 0)).collect();
            let mut missing = None;
            for (id, m) in msgs.iter().enumerate() {
                let bytes = m.write_to_bytes().unwrap();
                let meta = FrameMeta {
                    frame_id: id as u32,
                    flags: if id == 0 { FLAG_KEY } else { 0 },
                    send_us: id as u32 * 16_667,
                    ..Default::default()
                };
                let parts = fragment(&bytes, meta, PathClass::WanV4.max_fragment_payload())
                    .unwrap();
                assert!(parts.len() >= 3);
                for (h, p) in parts {
                    if id == 1 && h.frag_index == 1 {
                        missing = Some((h, p.to_vec()));
                        continue;
                    }
                    self.host.send(&Inner::Video(h, p));
                }
                self.pump_for(Duration::from_millis(2));
            }
            (missing.unwrap(), msgs)
        }

        fn shown_msgs(&self) -> Vec<Message> {
            self.shown
                .iter()
                .map(|(vf, _)| {
                    let mut m = Message::new();
                    m.set_video_frame(vf.clone());
                    m
                })
                .collect()
        }
    }

    fn is_b30_type(r: &Received) -> bool {
        matches!(
            r,
            Received::Nack(_)
                | Received::Input { .. }
                | Received::FrameTiming(_)
                | Received::Repair(_)
                | Received::InputAck(_)
                | Received::VideoRetx { .. }
                | Received::Profile(_)
        )
    }

    /// A pre-b30 host (no caps offered, no Profile): the b27 READY, no new datagram type from the
    /// viewer, and a hole is a loss after the b27 timer.
    #[test]
    fn b30_viewer_old_host_gets_no_new_types() {
        opt::set_local_override(OPTION_VIEWER_CAPS_OFF, "");
        opt::set_local_override(OPTION_VIEWER_FLAGS, "-");
        let mut run = Run::start(0);
        assert_eq!(
            run.ready.clone().unwrap(),
            control(udp_video_control::Kind::KindReady, 5, "")
        );
        run.send_frames();
        run.pump_until(Duration::from_secs(2), |r| r.lost > 0);
        run.pump_for(Duration::from_millis(400));
        assert_eq!(run.shown.len(), 1);
        assert_eq!(run.lane.active_caps(), 0);
        assert!(!run.host.got.iter().any(is_b30_type), "{:?}", run.host.got);
        // The key frame request went on TCP only.
        assert_eq!(shared(&run.lane).req_id.load(Ordering::Relaxed), 0);
        run.lane.end_round();
        opt::clear_local_override(OPTION_VIEWER_CAPS_OFF);
        opt::clear_local_override(OPTION_VIEWER_FLAGS);
    }

    /// A b30 host with `n` and `o` active: the hole is NACKed (twice), the retransmission
    /// completes the frame, every frame comes through byte-identical and in order with its lane
    /// timing, each is reported in a FrameTiming (the repaired one flagged); then, hearing the
    /// host 3 s without a Profile, the caps fall to 0.
    #[test]
    fn b30_viewer_nack_retx_timing_and_profile_timeout() {
        opt::set_local_override(OPTION_VIEWER_CAPS_OFF, "");
        let mut run = Run::start(CAP_ALL);
        assert_eq!(control_of(run.ready.as_ref().unwrap()).caps, CAP_ALL);
        run.host.send(&Inner::Profile(Profile {
            prof: PROFILE_B,
            active: CAP_NACK | CAP_TIMING,
            flags: 0,
        }));
        run.pump_until(Duration::from_secs(1), |r| {
            r.lane.active_caps() == CAP_NACK | CAP_TIMING
        });
        assert_eq!(run.lane.prof(), PROFILE_B);
        let ((h, payload), msgs) = run.send_frames();
        run.pump_until(Duration::from_secs(1), |r| !r.host.nacks().is_empty());
        let n = run.host.nacks()[0].clone();
        assert_eq!((n.frame_id, n.frag_count), (1, h.frag_count));
        assert_eq!(n.ranges.as_slice(), &[(1, 1)]);
        run.host.send(&Inner::VideoRetx {
            header: h,
            payload: &payload,
        });
        run.pump_until(Duration::from_secs(1), |r| r.shown.len() == 3);
        // The second copy follows (NACK_REPEAT, or the next timer tick without the 1 ms timer
        // resolution). A loaded loopback can drop one, so at least one is required, never more
        // than two, all the same.
        run.pump_for(Duration::from_millis(100));
        let nacks = run.host.nacks();
        assert!((1..=2).contains(&nacks.len()), "{nacks:?}");
        assert!(nacks.iter().all(|m| *m == n));
        assert_eq!(run.shown_msgs(), msgs);
        assert_eq!(run.lost, 0);
        for (i, (_, t)) in run.shown.iter().enumerate() {
            assert_eq!(t.lane_frame_id, i as u32);
            assert!(t.assembled_at >= t.first_at);
        }
        run.pump_until(Duration::from_secs(1), |r| {
            r.host
                .got
                .iter()
                .filter(|g| matches!(g, Received::FrameTiming(_)))
                .count()
                >= 3
        });
        let timings: Vec<FrameTiming> = run
            .host
            .got
            .iter()
            .filter_map(|g| match g {
                Received::FrameTiming(t) => Some(*t),
                _ => None,
            })
            .collect();
        assert_eq!(timings.iter().map(|t| t.frame_id).collect::<Vec<_>>(), vec![0, 1, 2]);
        assert_eq!(timings[1].flags, TIMING_RETX_USED);
        assert_eq!(timings[0].flags, 0);
        assert_eq!(timings[1].send_us, 16_667);
        // Nothing the profile did not activate.
        assert!(!run
            .host
            .got
            .iter()
            .any(|g| matches!(g, Received::Repair(_) | Received::Input { .. })));
        // Profile loss: still heard (pongs), no Profile for 3 s after this last one.
        run.host.send(&Inner::Profile(Profile {
            prof: PROFILE_B,
            active: CAP_NACK | CAP_TIMING,
            flags: 0,
        }));
        run.pump_for(Duration::from_millis(2500));
        assert_eq!(run.lane.active_caps(), CAP_NACK | CAP_TIMING);
        run.pump_until(Duration::from_secs(2), |r| r.lane.active_caps() == 0);
        assert_eq!(run.lane.prof(), PROFILE_A);
        run.lane.end_round();
        opt::clear_local_override(OPTION_VIEWER_CAPS_OFF);
    }

    /// `i` through the lane: the round's LaneInput takes the lane once CAP_INPUT is active and
    /// falls back to TCP when the lane closes.
    #[test]
    fn b30_viewer_lane_input_follows_the_lane() {
        let mut lane = ViewerLane::default();
        assert!(lane.lane_input().is_none());
        drop(lane.begin_round("b30", None, None, None));
        let input = lane.lane_input().expect("one per round");
        let mut m = Message::new();
        m.set_key_event(Default::default());
        assert_eq!(input.offer(&m), crate::udp_video::input::InputRoute::Tcp);
        let (tx, _rx) = mpsc::unbounded_channel();
        lane.accept(&accepted(SocketAddr::new(lo(), 9), true), 5, tx)
            .unwrap();
        let s = shared(&lane);
        assert!(Arc::ptr_eq(&lane.client.as_ref().unwrap().lane_input().unwrap(), &input));
        assert_eq!(input.poll(Instant::now()), None);
        s.acked.store(true, Ordering::Relaxed);
        s.active.store(CAP_INPUT, Ordering::Relaxed);
        // Review: active but the host not heard yet: input stays on TCP.
        assert_eq!(input.poll(Instant::now()), None);
        s.on_heard();
        // A round trip at 80 ms or more keeps it on TCP too.
        s.set_rtt_p95(Some(Duration::from_millis(80)));
        assert_eq!(input.poll(Instant::now()), None);
        s.set_rtt_p95(Some(Duration::from_millis(30)));
        assert!(matches!(
            input.poll(Instant::now()),
            Some(crate::udp_video::input::InputSwitch::ToUdp { first_seq: 1 })
        ));
        assert_eq!(input.offer(&m), crate::udp_video::input::InputRoute::Lane);
        lane.request_stop("test");
        match input.poll(Instant::now()) {
            Some(crate::udp_video::input::InputSwitch::ToTcp { first_seq, replay }) => {
                assert_eq!((first_seq, replay), (1, vec![m.clone()]));
            }
            s => panic!("expected ToTcp, got {s:?}"),
        }
        assert_eq!(input.offer(&m), crate::udp_video::input::InputRoute::Tcp);
        lane.end_round();
        assert!(lane.lane_input().is_none());
    }
}