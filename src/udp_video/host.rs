//! Host end of the UDP video lane: shadow probe (M19) and live video (M20).
//!
//! The connection offers a lane after a remote-control login when every gate passes
//! ([`offer_gate`]). [`UdpVideoHost`] owns the socket and two threads:
//!
//! - receive thread: answers the viewer's HELLO (only from the session's peer IP, only if it
//!   opens with the lane keys) with HELLO_ACK and then `connect()`s the socket to the viewer's
//!   address; answers PING with PONG; live mode: takes the viewer's ACKs (send window, round
//!   trip for the QoS signal) and notes when the viewer was last heard. Blocking `recv` with a
//!   100 ms timeout.
//! - sender thread: takes jobs from a bounded queue, serializes the frame once, seals and sends
//!   its datagrams (shadow: back to back; live: in bursts paced by a token bucket and a
//!   high-resolution timer), and logs a `UDPVIDEO host` line every 5 s.
//!
//! Both threads seal with one `LaneSender` and send each datagram while still holding its lock
//! ([`seal_send`]), one datagram at a time: the wire order is then the seq order, so a PONG sent
//! in the middle of a frame does not overtake the rest of the frame (which the viewer would count
//! as reorder, and, past the 1024-seq replay window, as replayed and lost fragments).
//!
//! The connection's video path asks [`VideoTap::route`] about every video item before its TCP
//! send. While no lane is active and no marker is pending that is one relaxed atomic load and
//! the item goes to TCP. Shadow: the item goes to TCP and every Nth frame is also copied to
//! UDP. Live: video frames go to UDP only, everything else (SwitchDisplay) to TCP; the ACTIVE,
//! EPOCH and STOP markers are written to TCP in the order of the video stream, so the viewer
//! knows exactly which frames came which way and which SwitchDisplay starts a new epoch. The tap never blocks: a full queue drops the frame
//! (`qdrop`; in live mode the viewer sees the gap as a loss and asks for a key frame).
//!
//! Live mode keeps the capture loop's "newest frame wins" back-pressure: the connection no
//! longer reports a UDP frame as fetched when it takes it off the video channel; the sender
//! does, once the frame is out and at most [`WINDOW_FRAMES`] frames of that display are not yet
//! settled by the viewer's ACKs (or after [`WINDOW_WAIT_MAX`]).
//!
//! Internet lanes (M24, [`UdpVideoHost::start_wan`]): the socket is bound to the wildcard of the
//! viewer's family; the receive thread first asks the rendezvous server for its public port and
//! hands the offer to the connection, then punches toward the viewer's candidate
//! (`KindCandidate`) every 20 ms until the viewer's HELLO comes, and later sends a keepalive PING
//! when it sent nothing for 500 ms. Datagrams follow the WAN budget; no DSCP.
//!
//! Dropping `UdpVideoHost` stops both threads (they exit within 100 ms; nothing joins them on
//! the async runtime) and closes the socket when the last thread lets go of it.

use super::{
    caps::{CAP_HOLD, CAP_INPUT, CAP_NACK, CAP_REPAIR, CAP_TIMING},
    crypto::{Role, SECRET_LEN},
    fec::{self, Shard},
    fragment::{fragment, FrameMeta},
    lane::{LaneReceiver, LaneSender, Received},
    net::{self, LaneClock},
    pacing::{self, Pacer, Waiter},
    gdr::{self, LaneWaves},
    packet::{
        Ack, FrameTiming, Inner, Nack, PathClass, Profile, ACK_NO_FRAME, FLAG_GDR_START,
        FLAG_KEY, FLAG_RECOVERY_POINT, FLAG_SHADOW, PROFILE_A, PROFILE_B,
    },
    retx::{Retx, RETX_DEADLINE},
    rfi,
    shadow::Samples,
};
use base::message_proto::{
    message, misc, udp_video_control, udp_video_offer, video_frame, Message, Misc, UdpVideoControl,
    UdpVideoFeedback, UdpVideoLastFrame, UdpVideoOffer, VideoFrame,
};
use hbb_common::{log, protobuf::Message as _};
use std::{
    collections::VecDeque,
    io,
    net::{IpAddr, SocketAddr, UdpSocket},
    sync::{
        atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TrySendError},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

/// Lane (wire and offer) version of a shadow offer.
pub const LANE_VERSION: u32 = 1;
/// Offer version of a live lane: v2 has the EPOCH marker (M20 review). The first M20 build
/// offered live lanes as v1 without it; this viewer refuses those.
pub const LIVE_LANE_VERSION: u32 = 2;
/// `LoginRequest.udp_video_version` of a viewer that takes live offers of [`LIVE_LANE_VERSION`]
/// (1: shadow only; 2: the first M20 build, which bumps its epoch on every SwitchDisplay and is
/// offered no live lane).
pub const VIEWER_LIVE_VERSION: u32 = 3;
/// `LoginRequest.udp_video_version` of a viewer that takes FEC parity shards (M21): it is
/// offered `fec_percent` (`udp-video-fec-percent`); older viewers get lanes without parity.
pub const VIEWER_FEC_VERSION: u32 = 4;
/// `LoginRequest.udp_video_version` of a viewer that resumes a broken display at a
/// `RECOVERY_POINT` frame too (M22): only its lanes get reference frame invalidation.
pub const VIEWER_RFI_VERSION: u32 = 5;
/// `LoginRequest.udp_video_version` of a viewer that takes internet lanes (M24): `wan` offers,
/// its public port in `KindCandidate`. A viewer advertises it only when its session is direct
/// and it knows the host's address.
pub const VIEWER_WAN_VERSION: u32 = 6;
/// `LoginRequest.udp_video_version` of a viewer that takes forwarded lanes: a `wan` offer that
/// names the host's public address in `ip`, also on a relay session, with no candidate and no
/// punch (the host's router forwards `udp-video-port`).
pub const VIEWER_FWD_VERSION: u32 = 7;
/// From the offer to the viewer's READY.
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(3);
/// The same for an internet lane: both ends ask the rendezvous server for their public port
/// (up to 1 s each) and the candidate crosses the session stream before the punch can work.
pub const HANDSHAKE_TIMEOUT_WAN: Duration = Duration::from_secs(6);
/// Internet lane: punch datagrams to the viewer's candidate this often until its HELLO came.
const PUNCH_EVERY: Duration = Duration::from_millis(20);
/// Internet lane: the receive thread sends a PING when it sent nothing for this long, so the
/// host side's NAT mapping and firewall state stay open also while the viewer's PINGs (every
/// 200 ms, each answered) are lost and no video goes out (roadmap: 500 ms heartbeat).
pub const WAN_KEEPALIVE: Duration = Duration::from_millis(500);
/// Default of `udp-video-shadow-every`: half the frames, so the extra Wi-Fi load stays at half
/// the video bitrate.
pub const DEFAULT_SHADOW_EVERY: u32 = 2;
/// Default of `udp-video-timeout-ms`.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_millis(1000);
/// Range of `udp-video-timeout-ms`.
pub const TIMEOUT_RANGE_MS: (u64, u64) = (200, 10_000);
/// Default of `udp-video-burst`.
pub const DEFAULT_BURST: usize = pacing::DEFAULT_BURST_PACKETS;
/// Frames of a display sent but not settled by the viewer, at most, before the sender stops
/// reporting new ones as fetched (roadmap: 2-3 unacknowledged frames).
pub const WINDOW_FRAMES: u32 = 3;
/// A frame held back by the window counts as fetched after this anyway (lost ACKs must not
/// stall the capture loop; silence ends the lane after `timeout`).
pub const WINDOW_WAIT_MAX: Duration = Duration::from_millis(100);
/// b25, LAN live lanes: a wider window and a shorter hold. A Wi-Fi ACK spike of 50-400 ms held
/// the capture loop for up to `WINDOW_WAIT_MAX` with 3 frames; a LAN lane's loss is repaired
/// by the viewer's report anyway.
pub const WINDOW_FRAMES_LAN: u32 = 6;
pub const WINDOW_WAIT_MAX_LAN: Duration = Duration::from_millis(35);
/// b26, internet live lanes: clamp(ceil(ACK RTT p95 / frame interval) + 2, MIN, MAX) frames and
/// a shorter hold. 3 frames were below a cellular path's ACK round trip and held the capture
/// loop 45-110 ms.
pub const WINDOW_FRAMES_WAN_MIN: u32 = 6;
pub const WINDOW_FRAMES_WAN_MAX: u32 = 12;
pub const WINDOW_WAIT_MAX_WAN: Duration = Duration::from_millis(40);
/// b27: internet live lanes without flag `w`: clamp(ceil(base RTT / interval) + 2, MIN, MAX)
/// frames and the `WINDOW_WAIT_MAX` hold. The base RTT holds no queue of ours.
pub const WINDOW_FRAMES_BASE_MIN: u32 = WINDOW_FRAMES;
pub const WINDOW_FRAMES_BASE_MAX: u32 = 6;
/// b26: ACK round trips the internet window's p95 is taken over (about 2 s at 60 fps).
const RTT_RECENT: usize = 128;
/// b24: more than this many real key frames for losses (key frame repairs, tail losses, RFI
/// fallbacks; not a repeated request for the same loss) within `IDR_WINDOW` end a live lane.
pub const IDR_MAX: usize = 6;
pub const IDR_WINDOW: Duration = Duration::from_secs(10);
/// b24: datagram loss (the viewer's feedback) above this over `LOSS_WINDOW`, with at least
/// `LOSS_MIN_DGRAMS` expected, ends a live lane.
pub const LOSS_STOP: f64 = 0.05;
pub const LOSS_WINDOW: Duration = Duration::from_secs(10);
pub const LOSS_MIN_DGRAMS: u64 = 200;
/// b24: the viewer still asks for the same first lost frame this long after its first request:
/// the lane ends.
pub const UNREPAIRED_MAX: Duration = Duration::from_secs(2);
/// b24: a live lane that ran this long before it stopped starts the retry backoff over.
pub const CLEAN_RUN: Duration = Duration::from_secs(60);
/// Added to the QoS delay sample when the viewer lost frames since the last sample.
pub const LOSS_PENALTY_MS: u32 = 150;
/// After a live lane fell back to TCP, the next offers come this long after each fallback;
/// b24: then every last value (`next_retry`).
pub const RETRY_BACKOFF: [Duration; 2] = [Duration::from_secs(30), Duration::from_secs(120)];
/// The same for an internet lane (roadmap M24: a new probe after 10 s).
pub const RETRY_BACKOFF_WAN: [Duration; 3] = [
    Duration::from_secs(10),
    Duration::from_secs(30),
    Duration::from_secs(120),
];
/// Datagram send errors in a row that end a live lane.
const SEND_ERRORS_MAX: u32 = 5;
const QUEUE: usize = 4;
/// Only reached when the capture loop's fetched wait timed out; a drop is a loss.
const LIVE_QUEUE: usize = 8;
/// The datagram budget of a LAN lane (internet lanes: `Params::path`).
const PATH: PathClass = PathClass::Lan;
/// Live: a display's newest frame not settled by the viewer's ACKs this long (plus the ACK round
/// trip baseline) after it went out, with nothing newer sent, is a tail loss: no later frame
/// shows the viewer the gap, so the host asks the capture loop for a key frame itself.
pub const TAIL_LOSS_AFTER: Duration = Duration::from_millis(200);
/// b27, internet live lanes without flag `t`: the tail loss threshold never exceeds this.
pub const TAIL_LOSS_MAX: Duration = Duration::from_secs(1);
/// b27, internet live lanes: loss-driven key frames (tail losses, the viewer's requests) at
/// least this far apart; requests in between are merged and served when it has passed.
pub const LOSS_KF_SPACING: Duration = Duration::from_millis(500);
const LOG_EVERY: Duration = Duration::from_secs(5);
/// The QoS baseline (minimum ACK round trip) is the lower of this window's and the last one's.
const BASE_WINDOW: Duration = Duration::from_secs(10);
/// RFI: lane frame ids remembered per lane with their pts (all displays), to name the first lost
/// frame to the encoder. 2 s at 60 fps; a loss reported later is repaired by a key frame.
const RFI_IDS: usize = 128;

/// b23: burst of an internet or forwarded live lane with WAN pacing when `udp-video-burst` is
/// empty or invalid.
pub const WAN_BURST: usize = 4;
/// Harness seam (`udp-video-lane-tune`, a `k=v;...` list; empty: every default): the live lane's
/// tunables. `Default` is the constants above and below; the product never sets the option.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LaneTune {
    /// `wan_burst`: [`WAN_BURST`].
    pub wan_burst: usize,
    /// `win_frames`, `win_wait_ms`: [`WINDOW_FRAMES`], [`WINDOW_WAIT_MAX`].
    pub win_frames: u32,
    pub win_wait_ms: u64,
    /// `win_frames_lan`, `win_wait_lan_ms`: [`WINDOW_FRAMES_LAN`], [`WINDOW_WAIT_MAX_LAN`].
    pub win_frames_lan: u32,
    pub win_wait_lan_ms: u64,
    /// `win_frames_wan_min`, `win_frames_wan_max`, `win_wait_wan_ms`: the flag `w` window.
    pub win_frames_wan_min: u32,
    pub win_frames_wan_max: u32,
    pub win_wait_wan_ms: u64,
    /// `win_frames_base_min`, `win_frames_base_max`: the b27 internet window.
    pub win_frames_base_min: u32,
    pub win_frames_base_max: u32,
    /// `spread_wan_ms`, `spread_wan_p_ms`: `pacing::MAX_SPREAD_WAN`, `pacing::MAX_SPREAD_WAN_P`.
    pub spread_wan_ms: f64,
    pub spread_wan_p_ms: f64,
    /// `fec_min`, `fec_max`: bounds of the adaptive FEC percentage
    /// (`video_feedback::host::FEC_MIN`, `FEC_MAX`).
    pub fec_min: u32,
    pub fec_max: u32,
}

impl Default for LaneTune {
    fn default() -> Self {
        Self {
            wan_burst: WAN_BURST,
            win_frames: WINDOW_FRAMES,
            win_wait_ms: WINDOW_WAIT_MAX.as_millis() as u64,
            win_frames_lan: WINDOW_FRAMES_LAN,
            win_wait_lan_ms: WINDOW_WAIT_MAX_LAN.as_millis() as u64,
            win_frames_wan_min: WINDOW_FRAMES_WAN_MIN,
            win_frames_wan_max: WINDOW_FRAMES_WAN_MAX,
            win_wait_wan_ms: WINDOW_WAIT_MAX_WAN.as_millis() as u64,
            win_frames_base_min: WINDOW_FRAMES_BASE_MIN,
            win_frames_base_max: WINDOW_FRAMES_BASE_MAX,
            spread_wan_ms: pacing::MAX_SPREAD_WAN.as_secs_f64() * 1000.0,
            spread_wan_p_ms: pacing::MAX_SPREAD_WAN_P.as_secs_f64() * 1000.0,
            fec_min: crate::video_feedback::host::FEC_MIN,
            fec_max: crate::video_feedback::host::FEC_MAX,
        }
    }
}

impl LaneTune {
    /// From the option text; unknown keys and bad values are ignored (logged once).
    pub fn from_text(text: &str) -> Self {
        let mut t = Self::default();
        super::opt::apply_kv(super::opt::OPTION_UDP_VIDEO_LANE_TUNE, text, &mut t, Self::set);
        t
    }

    /// `udp-video-lane-tune` (through the harness override).
    pub fn from_option() -> Self {
        Self::from_text(&super::opt::get(super::opt::OPTION_UDP_VIDEO_LANE_TUNE))
    }

    /// Sets one tunable by its key.
    pub fn set(&mut self, key: &str, v: &str) -> Result<(), super::opt::KvError> {
        use super::opt::{kv_f64, kv_int, KvError};
        let pos = |n: u32| if n >= 1 { Ok(n) } else { Err(KvError::Bad) };
        match key {
            "wan_burst" => {
                self.wan_burst = kv_int::<usize>(v)
                    .and_then(|n| if (1..=64).contains(&n) { Ok(n) } else { Err(KvError::Bad) })?
            }
            "win_frames" => self.win_frames = pos(kv_int(v)?)?,
            "win_wait_ms" => self.win_wait_ms = kv_int(v)?,
            "win_frames_lan" => self.win_frames_lan = pos(kv_int(v)?)?,
            "win_wait_lan_ms" => self.win_wait_lan_ms = kv_int(v)?,
            "win_frames_wan_min" => self.win_frames_wan_min = pos(kv_int(v)?)?,
            "win_frames_wan_max" => self.win_frames_wan_max = pos(kv_int(v)?)?,
            "win_wait_wan_ms" => self.win_wait_wan_ms = kv_int(v)?,
            "win_frames_base_min" => self.win_frames_base_min = pos(kv_int(v)?)?,
            "win_frames_base_max" => self.win_frames_base_max = pos(kv_int(v)?)?,
            "spread_wan_ms" => {
                self.spread_wan_ms = kv_f64(v).and_then(|x| if x > 0.0 { Ok(x) } else { Err(KvError::Bad) })?
            }
            "spread_wan_p_ms" => {
                self.spread_wan_p_ms = kv_f64(v).and_then(|x| if x > 0.0 { Ok(x) } else { Err(KvError::Bad) })?
            }
            "fec_min" => self.fec_min = kv_int::<u32>(v)?.min(fec::MAX_PERCENT),
            "fec_max" => self.fec_max = kv_int::<u32>(v)?.min(fec::MAX_PERCENT),
            _ => return Err(KvError::Unknown),
        }
        Ok(())
    }

    fn win_wait(&self) -> Duration {
        Duration::from_millis(self.win_wait_ms)
    }

    fn spreads_default(&self) -> bool {
        let d = Self::default();
        self.spread_wan_ms == d.spread_wan_ms && self.spread_wan_p_ms == d.spread_wan_p_ms
    }
}

/// b23: default of `udp-video-pace-kmax`, and its range.
pub const DEFAULT_PACE_KMAX: f64 = 2.5;
const PACE_KMAX_RANGE: (f64, f64) = (1.5, 10.0);
/// b23: the ACK round trip of a sent frame is measured from its first datagram; frames
/// remembered for that, all displays.
const TX_RING: usize = 128;
/// b23: the viewer's peak delivery rate counts for this long after its last report.
const DELIV_PEAK_FRESH: Duration = Duration::from_secs(10);

static LIVE_LANES: AtomicUsize = AtomicUsize::new(0);

/// b23: what a connection's live lane and its fast ABR estimator share without locks (the
/// estimator never calls into the lane, the lane never into the estimator). Times are kept as
/// milliseconds since a process epoch, plus one (0: never).
#[derive(Default)]
pub struct LaneSignal {
    /// The newest ACK round trip's excess over the lane's baseline, Âµs (high 32 bits), and when.
    rtt_excess: AtomicU64,
    /// The viewer's peak per-frame delivery rate over its last 10 s, kbit/s, and when reported.
    deliv_peak: AtomicU64,
    /// The connection's fast ABR sets the bitrate now: the lane's QoS sample leaves out its ACK
    /// excess and loss penalty (the estimator has them).
    fast_live: AtomicBool,
    /// b26: when the send window last held the capture loop (`signal_ms`; 0: never). The fast
    /// ABR tells a network-limited sender from light content by it.
    win_hold: AtomicU32,
    /// b30 `o` (B30-SPEC 3): the newest frame's one-way transit above its 10 s minimum, µs.
    owd_excess_us: AtomicU32,
    /// b30 `o`: the newest frame's spread at the viewer, first fragment to assembled, µs.
    asm_spread_us: AtomicU32,
    /// b30 `o`: the viewer's receive rate over the last second of frames, kbit/s (0: unknown).
    recv_rate_kbps: AtomicU32,
    /// b30 `o`: when the three above were last set (`signal_ms`; 0: never).
    owd_updated_ms: AtomicU32,
}

lazy_static::lazy_static! {
    static ref SIGNAL_EPOCH: Instant = Instant::now();
}

fn signal_ms(at: Instant) -> u32 {
    (at.saturating_duration_since(*SIGNAL_EPOCH).as_millis() as u64 + 1).min(u32::MAX as u64)
        as u32
}

fn signal_at(ms: u32) -> Option<Instant> {
    (ms != 0).then(|| *SIGNAL_EPOCH + Duration::from_millis(ms as u64 - 1))
}

impl LaneSignal {
    fn pack(v: u32, at: Instant) -> u64 {
        ((v as u64) << 32) | signal_ms(at) as u64
    }

    fn unpack(p: u64) -> Option<(u32, Instant)> {
        signal_at(p as u32).map(|at| ((p >> 32) as u32, at))
    }

    pub fn set_rtt_excess(&self, excess_us: u32, at: Instant) {
        self.rtt_excess
            .store(Self::pack(excess_us, at), Ordering::Relaxed);
    }

    /// The newest ACK excess (Âµs) and when it was measured.
    pub fn rtt_excess(&self) -> Option<(u32, Instant)> {
        Self::unpack(self.rtt_excess.load(Ordering::Relaxed))
    }

    pub fn set_deliv_peak(&self, kbps: u32, at: Instant) {
        self.deliv_peak.store(Self::pack(kbps, at), Ordering::Relaxed);
    }

    /// b24: a lane stopped; its peak says nothing about the next one.
    pub fn clear_deliv_peak(&self) {
        self.deliv_peak.store(0, Ordering::Relaxed);
    }

    /// The viewer's peak delivery rate, kbit/s, if reported within `DELIV_PEAK_FRESH`.
    pub fn deliv_peak(&self, now: Instant) -> Option<u32> {
        Self::unpack(self.deliv_peak.load(Ordering::Relaxed))
            .filter(|(_, at)| now.saturating_duration_since(*at) <= DELIV_PEAK_FRESH)
            .map(|(v, _)| v)
    }

    pub fn set_fast_live(&self, on: bool) {
        self.fast_live.store(on, Ordering::Relaxed);
    }

    pub fn fast_live(&self) -> bool {
        self.fast_live.load(Ordering::Relaxed)
    }

    /// b26: the send window held a frame (the capture loop waits for the network) at `at`.
    pub fn set_win_hold(&self, at: Instant) {
        self.win_hold.store(signal_ms(at), Ordering::Relaxed);
    }

    /// b26: when the send window last held a frame, if ever.
    pub fn win_hold(&self) -> Option<Instant> {
        signal_at(self.win_hold.load(Ordering::Relaxed))
    }

    /// b30 `o`: one frame's lane timing, from the host's receive thread.
    pub fn set_owd(&self, excess_us: u32, asm_spread_us: u32, recv_rate_kbps: u32, at: Instant) {
        self.owd_excess_us.store(excess_us, Ordering::Relaxed);
        self.asm_spread_us.store(asm_spread_us, Ordering::Relaxed);
        self.recv_rate_kbps.store(recv_rate_kbps, Ordering::Relaxed);
        self.owd_updated_ms.store(signal_ms(at), Ordering::Relaxed);
    }

    /// b30 `o`: the newest one-way excess (µs) and when it was set; None before the first
    /// `FrameTiming` of a lane that negotiated `CAP_TIMING`.
    pub fn owd_excess(&self) -> Option<(u32, Instant)> {
        self.owd_updated()
            .map(|at| (self.owd_excess_us.load(Ordering::Relaxed), at))
    }

    /// b30 `o`: the newest frame's assembly spread at the viewer, µs.
    #[allow(dead_code)] // area 5
    pub fn asm_spread_us(&self) -> u32 {
        self.asm_spread_us.load(Ordering::Relaxed)
    }

    /// b30 `o`: the viewer's receive rate, kbit/s (0: unknown yet).
    pub fn recv_rate_kbps(&self) -> u32 {
        self.recv_rate_kbps.load(Ordering::Relaxed)
    }

    /// b30 `o`: when the timing fields were last set, if ever.
    pub fn owd_updated(&self) -> Option<Instant> {
        signal_at(self.owd_updated_ms.load(Ordering::Relaxed))
    }

    /// b30 `o`: a lane stopped; its timing says nothing about the next one.
    pub fn clear_owd(&self) {
        self.owd_updated_ms.store(0, Ordering::Relaxed);
        self.recv_rate_kbps.store(0, Ordering::Relaxed);
    }
}

/// b30 `o` (B30-SPEC 1.3): one-way transit minimum filter and receive rate. Transit is
/// `first_rx_us - first_tx_us` across two unsynchronised wrapping microsecond clocks: only its
/// changes mean anything, so values are compared with wrapping arithmetic against the 10 s
/// windowed minimum (any constant clock offset and the 2^32 wrap cancel out).
#[derive(Default)]
pub(crate) struct OwdFilter {
    /// (when, transit) with transits increasing front to back: the front is the minimum.
    mins: VecDeque<(Instant, u32)>,
    /// (viewer first_rx_us, rx_bytes) of the frames of the last second (viewer clock).
    rx: VecDeque<(u32, u32)>,
}

/// b30 `o`: the minimum filter's window.
pub const OWD_WINDOW: Duration = Duration::from_secs(10);
/// b30 `o`: the receive rate's window (viewer clock), µs.
const RX_RATE_WINDOW_US: u32 = 1_000_000;
/// b30 `o`: no receive rate below this much viewer time between the first and last frame, µs.
const RX_RATE_MIN_SPAN_US: u32 = 100_000;

/// `a` is below `b` in wrapping order.
fn wrap_lt(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) < 0
}

impl OwdFilter {
    /// One frame's timing: (excess over the windowed minimum µs, receive rate kbit/s or 0).
    pub(crate) fn on_frame(
        &mut self,
        transit: u32,
        first_rx_us: u32,
        rx_bytes: u32,
        now: Instant,
    ) -> (u32, u32) {
        while self
            .mins
            .back()
            .is_some_and(|(_, t)| !wrap_lt(*t, transit))
        {
            self.mins.pop_back();
        }
        self.mins.push_back((now, transit));
        while self
            .mins
            .front()
            .is_some_and(|(at, _)| now.saturating_duration_since(*at) > OWD_WINDOW)
            && self.mins.len() > 1
        {
            self.mins.pop_front();
        }
        let min = self.mins.front().map_or(transit, |(_, t)| *t);
        let excess = (transit.wrapping_sub(min) as i32).max(0) as u32;
        // Receive rate: the bytes of the frames after the oldest in the last second, over the
        // viewer time they span.
        self.rx.push_back((first_rx_us, rx_bytes));
        if self.rx.len() > 1024 {
            self.rx.pop_front();
        }
        if self.mins.len() > 4096 {
            self.mins.pop_front();
        }
        // Signed differences: a timing that overtook an older one is not years old.
        while self.rx.front().is_some_and(|(t, _)| {
            first_rx_us.wrapping_sub(*t) as i32 > RX_RATE_WINDOW_US as i32
        }) {
            self.rx.pop_front();
        }
        let span = self
            .rx
            .front()
            .map_or(0, |(t, _)| (first_rx_us.wrapping_sub(*t) as i32).max(0) as u32);
        let kbps = if span >= RX_RATE_MIN_SPAN_US {
            let bytes: u64 = self.rx.iter().skip(1).map(|(_, b)| *b as u64).sum();
            (bytes * 8 * 1000 / span as u64).min(u32::MAX as u64) as u32
        } else {
            0
        };
        (excess, kbps)
    }
}

/// b24: the pause before the next offer after a fallback: `backoff` in turn, then its last
/// value again and again; a lane that ran `CLEAN_RUN` (`UdpVideoHost::ran_clean`) starts it
/// over. Advances `retries`.
pub fn next_retry(backoff: &[Duration], retries: &mut usize, ran_clean: bool) -> Option<Duration> {
    if ran_clean {
        *retries = 0;
    }
    let after = backoff.get(*retries).or(backoff.last()).copied()?;
    *retries += 1;
    Some(after)
}

/// Live lanes that are active now, all connections: the `LATENCY server` line's `qos_sig`.
pub fn live_lanes() -> usize {
    LIVE_LANES.load(Ordering::Relaxed)
}

/// b27: host options of the internet A/B switch: profile A's and B's flag letters
/// (`WanFlags::parse`), and the A/B period in seconds (empty, 0 or invalid: off, always A).
pub const OPTION_WAN_FLAGS: &str = "udp-video-wan-flags";
pub const OPTION_WAN_FLAGS_B: &str = "udp-video-wan-flags-b";
pub const OPTION_WAN_AB: &str = "udp-video-wan-ab";
/// b27: the options are read again after this long.
const WAN_OPTIONS_TTL_MS: u32 = 1000;

/// b30: host option `udp-video-wan-flags` when unset (B30-SPEC 1.1); the value `-` means no
/// flag at all (pure b27).
pub const WAN_FLAGS_DEFAULT: &str = "ahu";
/// b30 test hook (B30-SPEC 4.10): permille of an internet lane's data datagrams dropped before
/// the send (sealed, so the viewer sees the seq gap); unset, 0 or invalid: none.
pub const OPTION_TEST_LOSS: &str = "udp-video-test-loss";

/// b27: single b26 behaviours turned back on for internet lanes. All false is b27.
/// b30: the feature letters of B30-SPEC 1.2. The cap letters (`h u k n i o`) take effect only
/// with their capability negotiated (`wan_flags_now`, `UdpVideoHost` active caps).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct WanFlags {
    /// `w`: the b26 send window from the ACK RTT p95 (6-12 frames, 40 ms hold).
    pub rtt_window: bool,
    /// `f`: an internet frame is reported fetched before its paced send. b30: with the
    /// pending-data skip rule (`skip_pend`).
    pub early_fetched: bool,
    /// `s`: a P-frame takes `pacing::target_rate_wan_p` (8 ms spread, peak lift).
    pub short_spread: bool,
    /// `r`: the RFI restore restart (read by the video service).
    pub rfi_restore: bool,
    /// `t`: the b26 tail loss detector.
    pub old_tail: bool,
    /// b30 `a`: no ABR cut while app-limited (read by the fast ABR).
    pub abr_applim: bool,
    /// b30 `h`: hold the lane through outages (`CAP_HOLD`).
    pub hold: bool,
    /// b30 `u`: repair requests on the lane as well as TCP (`CAP_REPAIR`).
    pub repair_lane: bool,
    /// b30 `k`: the viewer's 20 ms radio keepalive (`CAP_KEEPALIVE`; nothing to do on the host).
    pub keepalive: bool,
    /// b30 `n`: single-retransmit NACK (`CAP_NACK`).
    pub nack: bool,
    /// b30 `i`: input over the lane (`CAP_INPUT`).
    pub input: bool,
    /// b30 `o`: per-frame lane timing, one-way delay as the ABR signal (`CAP_TIMING`).
    pub owd: bool,
    /// b30 `c`: bitrate ceiling (read by the video QoS).
    pub ceiling: bool,
    /// b30 `l`: live resolution ladder (read by the fast ABR and the video service).
    pub ladder: bool,
    /// b30 `e`: adaptive FEC bounded 10-20 %; minimum parity 1 under 4 shards while `n` is
    /// active.
    pub fec_adapt: bool,
    /// b30 `v`: virtual fps scale cap (read by the video service).
    pub vfps_cap: bool,
    /// b30 `d`: internet-lane DSCP (`windows_net_priority`).
    pub wan_dscp: bool,
}

/// b30: every flag letter in log order, and its bit in `Profile::flags` (bit = position).
const WAN_LETTERS: [char; 17] = [
    'a', 'h', 'u', 'k', 'n', 'i', 'o', 'c', 'l', 'e', 'v', 'd', 'w', 'f', 's', 'r', 't',
];

impl WanFlags {
    /// b27: `w`, `f`, `s`, `r`, `t`; b30: `a h u k n i o c l e v d` (either case); anything
    /// else (`-`, spaces) is ignored.
    pub fn parse(s: &str) -> Self {
        let mut f = Self::default();
        for c in s.chars() {
            if let Some(b) = f.slot(c.to_ascii_lowercase()) {
                *b = true;
            }
        }
        f
    }

    fn slot(&mut self, c: char) -> Option<&mut bool> {
        Some(match c {
            'w' => &mut self.rtt_window,
            'f' => &mut self.early_fetched,
            's' => &mut self.short_spread,
            'r' => &mut self.rfi_restore,
            't' => &mut self.old_tail,
            'a' => &mut self.abr_applim,
            'h' => &mut self.hold,
            'u' => &mut self.repair_lane,
            'k' => &mut self.keepalive,
            'n' => &mut self.nack,
            'i' => &mut self.input,
            'o' => &mut self.owd,
            'c' => &mut self.ceiling,
            'l' => &mut self.ladder,
            'e' => &mut self.fec_adapt,
            'v' => &mut self.vfps_cap,
            'd' => &mut self.wan_dscp,
            _ => return None,
        })
    }

    fn get(&self, c: char) -> bool {
        let mut me = *self;
        me.slot(c).map_or(false, |b| *b)
    }

    /// The letters set, in `ahukniocl evd wfsrt` order (b27's `wfsrt` keep their order).
    pub fn letters(&self) -> String {
        WAN_LETTERS.iter().filter(|c| self.get(**c)).collect()
    }

    /// b30: the letters as a bitset (`Profile::flags`, logs only): bit i is `WAN_LETTERS[i]`.
    pub fn bits(&self) -> u32 {
        WAN_LETTERS
            .iter()
            .enumerate()
            .filter(|(_, c)| self.get(**c))
            .fold(0, |acc, (i, _)| acc | 1 << i)
    }

    /// b30: the capability bits of the cap letters set (`h u k n i o`).
    pub fn caps(&self) -> u32 {
        super::caps::caps_of_letters(&self.letters())
    }

    /// b30: these flags with every cap letter whose bit is not in `caps` cleared.
    pub fn with_caps(mut self, caps: u32) -> Self {
        use super::caps::*;
        self.hold &= caps & CAP_HOLD != 0;
        self.repair_lane &= caps & CAP_REPAIR != 0;
        self.keepalive &= caps & CAP_KEEPALIVE != 0;
        self.nack &= caps & CAP_NACK != 0;
        self.input &= caps & CAP_INPUT != 0;
        self.owd &= caps & CAP_TIMING != 0;
        self
    }
}

/// b30: profile A's letters from the raw `udp-video-wan-flags`: unset (empty) is
/// `WAN_FLAGS_DEFAULT`, `-` (or any text without a flag letter) none.
fn wan_flags_a_text(raw: &str) -> &str {
    if raw.trim().is_empty() {
        WAN_FLAGS_DEFAULT
    } else {
        raw
    }
}

/// b30: `udp-video-test-loss` in permille (0..=1000); 0 when unset or invalid.
fn test_loss_permille(v: &str) -> u32 {
    v.trim().parse::<u32>().ok().filter(|p| *p <= 1000).unwrap_or(0)
}

/// b27: `udp-video-wan-ab` in seconds; None (off) when empty, 0 or invalid.
fn ab_period(v: &str) -> Option<u64> {
    v.trim().parse::<u64>().ok().filter(|s| *s > 0)
}

/// b27: profile B is active at `now_s` seconds since the epoch with an A/B period of `ab_s`
/// seconds (0: off, always A).
pub fn ab_profile_b(now_s: u64, ab_s: u64) -> bool {
    ab_s > 0 && (now_s / ab_s) % 2 == 1
}

/// b27: the A/B options as last read.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct WanOptions {
    a: WanFlags,
    b: WanFlags,
    /// Seconds; 0: off.
    ab_s: u64,
    /// b30: `udp-video-test-loss`, permille.
    test_loss: u32,
}

impl WanOptions {
    /// The letters as given (an empty A is no flag; `read` applies `WAN_FLAGS_DEFAULT`).
    fn from_strings(a: &str, b: &str, ab: &str) -> Self {
        Self {
            a: WanFlags::parse(a),
            b: WanFlags::parse(b),
            ab_s: ab_period(ab).unwrap_or(0),
            test_loss: 0,
        }
    }

    /// b30: from the raw option values: an unset `udp-video-wan-flags` is `WAN_FLAGS_DEFAULT`.
    fn from_options(a: &str, b: &str, ab: &str, test_loss: &str) -> Self {
        Self {
            test_loss: test_loss_permille(test_loss),
            ..Self::from_strings(wan_flags_a_text(a), b, ab)
        }
    }

    fn read() -> Self {
        Self::from_options(
            &super::opt::get(OPTION_WAN_FLAGS),
            &super::opt::get(OPTION_WAN_FLAGS_B),
            &super::opt::get(OPTION_WAN_AB),
            &super::opt::get(OPTION_TEST_LOSS),
        )
    }

    fn profile_b(&self, now_s: u64) -> bool {
        ab_profile_b(now_s, self.ab_s)
    }

    fn flags_at(&self, now_s: u64) -> WanFlags {
        if self.profile_b(now_s) {
            self.b
        } else {
            self.a
        }
    }

    /// "A" or "B", with ":letters" when flags are set; "-" when A/B is off and no flag is set.
    fn label_at(&self, now_s: u64) -> String {
        let letters = self.flags_at(now_s).letters();
        let profile = if self.profile_b(now_s) { "B" } else { "A" };
        match (self.ab_s, letters.is_empty()) {
            (0, true) => "-".to_owned(),
            (_, true) => profile.to_owned(),
            _ => format!("{profile}:{letters}"),
        }
    }
}

lazy_static::lazy_static! {
    static ref WAN_OPTIONS: Mutex<WanOptions> = Mutex::new(WanOptions::default());
}
/// b27: `signal_ms` of the last option read (0: never).
static WAN_OPTIONS_AT: AtomicU32 = AtomicU32::new(0);

/// b27: the A/B options, read at most about once a second.
fn wan_options() -> WanOptions {
    let now_ms = signal_ms(Instant::now());
    let at = WAN_OPTIONS_AT.load(Ordering::Relaxed);
    if at != 0 && now_ms.saturating_sub(at) < WAN_OPTIONS_TTL_MS {
        if let Ok(o) = WAN_OPTIONS.lock() {
            return *o;
        }
    }
    let o = WanOptions::read();
    if let Ok(mut g) = WAN_OPTIONS.lock() {
        *g = o;
    }
    WAN_OPTIONS_AT.store(now_ms, Ordering::Relaxed);
    o
}

/// b27: seconds since the process epoch; the A/B profile follows from it.
fn ab_now_s() -> u64 {
    Instant::now()
        .saturating_duration_since(*SIGNAL_EPOCH)
        .as_secs()
}

/// b27: the internet lane flags in effect now (process-wide).
pub fn wan_flags() -> WanFlags {
    wan_options().flags_at(ab_now_s())
}

/// b27: the active profile for the logs, e.g. "A" or "B:wfs"; "-" when A/B is off and no flag
/// is set.
pub fn wan_profile_label() -> String {
    wan_options().label_at(ab_now_s())
}

/// b30: profile B is in effect now (`Profile::prof`).
pub fn wan_profile_b() -> bool {
    wan_options().profile_b(ab_now_s())
}

/// b30: the `prof=A|B flags=<letters>` log fields of the profile in effect now (`flags=-` when
/// none is set). The host's lines add `caps=<hex>` (`log_fields`).
pub fn wan_prof_fields() -> String {
    let o = wan_options();
    let now = ab_now_s();
    let letters = o.flags_at(now).letters();
    format!(
        "prof={} flags={}",
        if o.profile_b(now) { "B" } else { "A" },
        if letters.is_empty() { "-" } else { letters.as_str() }
    )
}

/// b30: `prof=A|B flags=<letters> caps=<hex>` (B30-SPEC 1.1), `caps` the active set.
pub fn log_fields(active_caps: u32) -> String {
    format!("{} caps={active_caps:02x}", wan_prof_fields())
}

/// b30 (review, B30-SPEC 1.1): the `prof= flags= caps=` fields for a process-wide window line
/// (`LATENCY server`): `caps` is the union of the active caps of the connections' live lanes.
/// Not called yet: `server/latency_stats.rs` is outside the b30 files (see
/// `b30/finding16-latency-lines.patch` in the latency folder).
#[allow(dead_code)]
pub fn process_log_fields() -> String {
    let caps = CONN_LANES.lock().map_or(0, |m| {
        m.values()
            .filter_map(|e| e.lane.as_ref().and_then(|w| w.upgrade()))
            .filter_map(|l| l.shared.upgrade())
            .fold(0, |acc, s| acc | s.active())
    });
    log_fields(caps)
}

/// b30: `udp-video-test-loss` now, permille.
fn test_loss_now() -> u32 {
    wan_options().test_loss
}

/// b30, per connection: the caps the viewer echoed on READY (`set_negotiated_caps`) and the
/// connection's current lane, for `wan_flags_now`, `send_input_ack` and the Profile packet.
#[derive(Default)]
struct ConnLane {
    negotiated: u32,
    lane: Option<std::sync::Weak<LaneLink>>,
    hooks: Option<Arc<LiveHooksB30>>,
}

/// What a connection's lane lends to calls from outside its threads (`send_input_ack`).
#[allow(dead_code)] // read by `send_input_ack` (area 1)
struct LaneLink {
    lane_id: u64,
    socket: std::sync::Weak<UdpSocket>,
    sender: std::sync::Weak<Mutex<LaneSender>>,
    shared: std::sync::Weak<Shared>,
}

lazy_static::lazy_static! {
    static ref CONN_LANES: Mutex<std::collections::HashMap<i32, ConnLane>> = Default::default();
}

/// b30: the caps the viewer echoed in `UdpVideoControl.caps` on `KindReady` (B30-SPEC 2.2, 0
/// for a viewer below `caps::VIEWER_CAPS_VERSION`). Area 1 calls it on READY, before or after
/// `UdpVideoHost::on_ready`; it applies to the connection's current lane at once (the
/// receive thread sends `Profile` within 100 ms) and to its later lanes until set again.
/// `UdpVideoHost::set_negotiated_caps` does the same for one lane.
#[allow(dead_code)] // area 1
pub fn set_negotiated_caps(conn: i32, caps: u32) {
    let caps = caps & super::caps::CAP_ALL;
    let lane = {
        let Ok(mut m) = CONN_LANES.lock() else {
            return;
        };
        let e = m.entry(conn).or_default();
        e.negotiated = caps;
        e.lane.as_ref().and_then(|w| w.upgrade())
    };
    if let Some(shared) = lane.and_then(|l| l.shared.upgrade()) {
        shared.negotiated.store(caps, Ordering::Relaxed);
    }
}

/// b30: forgets a connection (its caps and lane link); call when the connection closes.
#[allow(dead_code)] // area 1
pub fn forget_conn(conn: i32) {
    if let Ok(mut m) = CONN_LANES.lock() {
        m.remove(&conn);
    }
    // b30 `d`: the connection's silence latch ends with it.
    crate::platform::windows_net_priority::forget_conn_dscp(conn);
}

fn conn_negotiated(conn: i32) -> u32 {
    CONN_LANES
        .lock()
        .ok()
        .and_then(|m| m.get(&conn).map(|e| e.negotiated))
        .unwrap_or(0)
}

/// b30: the internet lane flags in effect now for connection `conn`: the profile's letters,
/// with each cap letter (`h u k n i o`) kept only when the viewer negotiated its capability
/// (`set_negotiated_caps`). Area 5 reads `a o c l v` here. It does not look at the path:
/// callers also check that the session is not on a LAN lane (B30-SPEC 4.1).
pub fn wan_flags_now(conn: i32) -> WanFlags {
    wan_flags().with_caps(conn_negotiated(conn))
}

/// b30 `i`: sends `ack` (type 10) on connection `conn`'s live lane, if it has one whose viewer
/// negotiated `CAP_INPUT` (else nothing). One sealed datagram on the connected socket; it
/// never waits for the pacer. Area 1 calls it after applying a lane input batch.
#[allow(dead_code)] // area 1
pub fn send_input_ack(conn: i32, ack: super::packet::InputAck) {
    let link = CONN_LANES
        .lock()
        .ok()
        .and_then(|m| m.get(&conn).and_then(|e| e.lane.as_ref()?.upgrade()));
    let Some(link) = link else {
        return;
    };
    let (Some(socket), Some(sender), Some(shared)) = (
        link.socket.upgrade(),
        link.sender.upgrade(),
        link.shared.upgrade(),
    ) else {
        return;
    };
    if shared.stop.load(Ordering::Relaxed)
        || shared.negotiated.load(Ordering::Relaxed) & super::caps::CAP_INPUT == 0
        || shared.peer.lock().ok().and_then(|p| *p).is_none()
    {
        return;
    }
    match seal_send(&sender, &Inner::InputAck(ack), |d| socket.send(d)) {
        Ok(_) => {
            shared.b30.input_acks.fetch_add(1, Ordering::Relaxed);
        }
        Err(e) => log::debug!(
            "UDPVIDEO host conn={conn} lane={:016x} input ack send: {e}",
            link.lane_id
        ),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Shadow,
    Live,
}

impl Mode {
    pub fn label(self) -> &'static str {
        match self {
            Mode::Shadow => "shadow",
            Mode::Live => "live",
        }
    }
}

/// What the connection knows about its transport when it starts, for the offer gate.
#[derive(Clone, Copy, Debug)]
pub struct Gate {
    /// The session came in on a direct TCP path (intranet, direct IP access, TCP punch).
    pub direct_tcp: bool,
    /// The session runs on any direct path: direct TCP or KCP over a punched UDP socket (IPv4
    /// or IPv6), never relay or WebRTC. An internet lane (M24) needs it: the viewer's address
    /// the connection keys on is then the viewer's own public address.
    pub direct_any: bool,
    /// The session runs through the relay server (hbbr): `peer` is then the viewer's address as
    /// hbbs saw it (not hbbr's; on the LAN, its LAN address), not one the lane may key on.
    pub relay: bool,
    pub secured: bool,
    /// The session stream's local address (the host IP the viewer reached).
    pub local: SocketAddr,
    /// The viewer's address as the connection keys on it.
    pub peer: SocketAddr,
}

/// The host IP to bind and offer and the viewer IP HELLO must come from, or why there is no
/// offer. `video_ack_required` (web client) and the connection type are checked by the caller.
pub fn offer_gate(g: &Gate) -> Result<(IpAddr, IpAddr), String> {
    if !g.direct_tcp {
        return Err("transport is not direct TCP".to_owned());
    }
    if !g.secured {
        return Err("session stream not encrypted".to_owned());
    }
    let local = net::lane_ip(g.local.ip()).map_err(|e| format!("host address {}: {e}", g.local))?;
    let peer = net::lane_ip(g.peer.ip()).map_err(|e| format!("peer address {}: {e}", g.peer))?;
    if local.is_ipv4() != peer.is_ipv4() {
        return Err("address families differ".to_owned());
    }
    Ok((local, peer))
}

/// The viewer IP of an internet lane (M24), or why there is none. Checked after `offer_gate`
/// refused: a LAN session keeps its LAN lane. The host's own address does not matter: an
/// internet lane binds the wildcard of the viewer's family.
#[allow(dead_code)] // the connection calls `wan_gate_with`
pub fn wan_gate(g: &Gate) -> Result<IpAddr, String> {
    wan_gate_with(g, false)
}

/// `wan_gate`; with `sim_wan` (harness, host option `udp-video-sim-wan=Y`) a LAN viewer address
/// passes too, so a LAN session can run the internet lane.
pub fn wan_gate_with(g: &Gate, sim_wan: bool) -> Result<IpAddr, String> {
    if !g.direct_any {
        return Err("transport is not direct (relay or WebRTC)".to_owned());
    }
    if !g.secured {
        return Err("session stream not encrypted".to_owned());
    }
    net::wan_ip(g.peer.ip())
        .or_else(|e| {
            if sim_wan {
                net::lane_ip(g.peer.ip())
            } else {
                Err(e)
            }
        })
        .map_err(|e| format!("peer address {}: {e}", g.peer))
}

/// Whether a forwarded lane may be offered: an encrypted session on a direct path or through the
/// relay (the lane's address comes from `udp-video-public-host`, not from the session peer), never
/// WebRTC. Checked after `offer_gate` refused, before `wan_gate`.
pub fn fwd_gate(g: &Gate) -> Result<(), String> {
    if !(g.direct_any || g.relay) {
        return Err("transport is WebRTC or KCP over IPv6".to_owned());
    }
    if !g.secured {
        return Err("session stream not encrypted".to_owned());
    }
    Ok(())
}

/// The ports a forwarded lane must not take: RustDesk's own, `RENDEZVOUS_PORT` - 2 ..= + 3
/// (+ 3 is the LAN discovery broadcast, so binding it fails while discovery runs), and the
/// host's `direct-access-port` value `direct` (empty or not above 0: the default, + 2).
pub fn reserved_ports(direct: &str) -> Vec<u16> {
    let base = hbb_common::config::RENDEZVOUS_PORT;
    let mut ports = ((base - 2)..=(base + 3))
        .filter_map(|p| u16::try_from(p).ok())
        .collect::<Vec<_>>();
    if let Some(p) = direct
        .trim()
        .parse::<i32>()
        .ok()
        .filter(|p| *p > 0)
        .and_then(|p| u16::try_from(p).ok())
    {
        ports.push(p);
    }
    ports
}

/// The forwarded lane's `udp-video-port` from the option text, or why it cannot be used.
pub fn fwd_port(text: &str, reserved: &[u16]) -> Result<u16, String> {
    let base = hbb_common::config::RENDEZVOUS_PORT;
    let p = text
        .trim()
        .parse::<u16>()
        .ok()
        .filter(|p| *p >= 1024)
        .ok_or_else(|| format!("host option udp-video-port \"{text}\" is not 1024..=65535"))?;
    if reserved.contains(&p) {
        let name = match p as i32 - base {
            -2 => "API",
            -1 => "NAT test",
            0 => "rendezvous",
            1 => "relay",
            2 => "direct access, rendezvous WebSocket",
            3 => "LAN discovery, relay WebSocket",
            _ => "direct-access-port",
        };
        return Err(format!(
            "udp-video-port {p} is RustDesk's own port ({name}); use {}",
            base + 4
        ));
    }
    Ok(p)
}

/// The lane mode the host option asks for: "live" live; "shadow" or "Y" shadow (M19 used `Y`
/// for the probe, so a host set up for it does not go live with a newer build); anything else
/// none.
pub fn mode_from_option(v: &str) -> Option<Mode> {
    match v {
        "live" => Some(Mode::Live),
        "shadow" | "Y" => Some(Mode::Shadow),
        _ => None,
    }
}

/// Settings read from the host options at each offer.
#[derive(Clone, Copy, Debug)]
pub struct Params {
    pub mode: Mode,
    pub every: u32,
    /// Datagrams per burst, 0 = unpaced.
    pub burst: usize,
    pub timeout: Duration,
    /// FEC parity in percent of each block's data shards (M21); 0 = no FEC. The caller sets it
    /// to 0 for a viewer older than [`VIEWER_FEC_VERSION`].
    pub fec_percent: u32,
    /// Live: losses are repaired by reference frame invalidation where the encoder can (M22).
    /// The caller sets it for a viewer of [`VIEWER_RFI_VERSION`] with `enable-nvenc-rfi=Y`.
    pub rfi: bool,
    /// Datagram budget: LAN, or an internet lane's (set by [`UdpVideoHost::start_wan`]).
    pub path: PathClass,
    /// b23 (`udp-video-pace-wan`, `udp-video-pace-kmax`): internet and forwarded live lanes pace
    /// at the WAN rate (`pacing::target_rate_wan`) with at most `pace_kmax` x ref.
    pub pace_wan: bool,
    pub pace_kmax: f64,
    /// `udp-video-burst` was empty or invalid: an internet lane with `pace_wan` takes
    /// [`WAN_BURST`].
    pub burst_default: bool,
    /// Harness seam: `udp-video-lane-tune` (default: the constants).
    pub tune: LaneTune,
    /// b30 (B30-SPEC 2.2): `UdpVideoOffer.caps`, the capability bits offered (live lanes
    /// only). 0 (the default) for a viewer below `caps::VIEWER_CAPS_VERSION`: the offer has no
    /// caps and the lane sends no b30 type. Area 1 sets it with `with_offer_caps`.
    pub offer_caps: u32,
}

impl Params {
    /// From the option strings, each falling back to its default when empty or invalid.
    pub fn from_options(
        mode: Mode,
        every: &str,
        burst: &str,
        timeout_ms: &str,
        fec_percent: &str,
    ) -> Self {
        Self {
            mode,
            every: every
                .parse::<u32>()
                .ok()
                .filter(|n| (1..=60).contains(n))
                .unwrap_or(DEFAULT_SHADOW_EVERY),
            burst: burst
                .parse::<usize>()
                .ok()
                .filter(|n| *n <= 64)
                .unwrap_or(DEFAULT_BURST),
            timeout: timeout_ms
                .parse::<u64>()
                .ok()
                .filter(|n| (TIMEOUT_RANGE_MS.0..=TIMEOUT_RANGE_MS.1).contains(n))
                .map(Duration::from_millis)
                .unwrap_or(DEFAULT_TIMEOUT),
            fec_percent: fec_percent
                .parse::<u32>()
                .ok()
                .filter(|n| *n <= fec::MAX_PERCENT)
                .unwrap_or(fec::DEFAULT_PERCENT),
            rfi: false,
            path: PATH,
            pace_wan: true,
            pace_kmax: DEFAULT_PACE_KMAX,
            burst_default: burst.parse::<usize>().ok().filter(|n| *n <= 64).is_none(),
            tune: LaneTune::default(),
            offer_caps: 0,
        }
    }

    /// b30: the caps to offer a viewer of `viewer_version` (`LoginRequest.udp_video_version`):
    /// every cap the host supports (`caps::CAP_ALL`) from `caps::VIEWER_CAPS_VERSION` on, else
    /// none.
    #[allow(dead_code)] // area 1
    pub fn with_offer_caps(self, viewer_version: u32) -> Self {
        Self {
            offer_caps: if viewer_version >= super::caps::VIEWER_CAPS_VERSION {
                super::caps::CAP_ALL
            } else {
                0
            },
            ..self
        }
    }

    /// Harness seam: the lane tunables (`LaneTune::from_option`, `udp-video-lane-tune`).
    pub fn with_tune(self, tune: LaneTune) -> Self {
        Self { tune, ..self }
    }

    /// b23: `udp-video-pace-wan` (on unless "N") and `udp-video-pace-kmax` (1.5..=10, else 2.5).
    pub fn with_wan_pacing(self, pace_wan: &str, kmax: &str) -> Self {
        Self {
            pace_wan: pace_wan != "N",
            pace_kmax: kmax
                .trim()
                .parse::<f64>()
                .ok()
                .filter(|k| (PACE_KMAX_RANGE.0..=PACE_KMAX_RANGE.1).contains(k))
                .unwrap_or(DEFAULT_PACE_KMAX),
            ..self
        }
    }

    // b23: an internet or forwarded lane's params: its path, and the WAN burst when the option
    // left it at the default and WAN pacing is on.
    fn for_wan(self, path: PathClass) -> Self {
        let burst = if self.pace_wan && self.burst_default {
            self.tune.wan_burst
        } else {
            self.burst
        };
        Self {
            path,
            burst,
            ..self
        }
    }
}

/// Calls back into the server for frames that go over UDP in live mode.
pub struct LiveHooks {
    /// `notify_video_frame_fetched(display, conn, queued)`: the capture loop may go on.
    pub fetched: Box<dyn Fn(usize, Instant) + Send + Sync>,
    /// `latency_stats::on_video_send`: the `send` field of the `LATENCY server` line.
    pub sent: Box<dyn Fn(&Message, Duration) + Send + Sync>,
    /// A key frame of `display`, as for the viewer's request (`refresh_video_display`): called
    /// by the sender thread on a tail loss.
    pub keyframe: Box<dyn Fn(usize) + Send + Sync>,
    /// b23: the encoder's configured bitrate, kbps (WAN pacing's reference).
    pub target_kbps: Box<dyn Fn() -> u32 + Send + Sync>,
    /// b23: shared with the connection's fast ABR (ACK excess, the viewer's peak delivery rate,
    /// whether the fast ABR is live).
    pub signal: Arc<LaneSignal>,
}

/// b30 (B30-SPEC 3, "LiveHooks gains"): the three b30 hooks. They are a struct of their own,
/// registered per connection with [`set_live_hooks_b30`], so that the existing `LiveHooks`
/// literals (`server/connection.rs`, `sim/host_glue.rs`) keep compiling; the fields are the
/// spec's. Every lane of the connection uses them from the next datagram on; without them the
/// lane drops lane input and lane repairs (the TCP paths carry both) and calls no `first_tx`.
pub struct LiveHooksB30 {
    /// b30 `i`: the viewer's lane input, one batch per `Input` datagram, from the receive
    /// thread. The connection owns the receiver and drains it (or drops it when the lane
    /// stops); a closed receiver only drops batches.
    pub input: hbb_common::tokio::sync::mpsc::UnboundedSender<LaneInputBatch>,
    /// b30 `u`: a lane `Repair` (type 13), once per `req_id` on this lane (the viewer sends two
    /// copies); the connection deduplicates it against the TCP request with the same `req_id`.
    /// Called on the receive thread.
    pub repair: Box<dyn Fn(LaneRepair) + Send + Sync>,
    /// b30 `o`: `(display, pts, when the frame's first datagram left)`, on the sender thread,
    /// for every live frame of an internet lane while flag `o` is in the profile (the fast
    /// ABR restamps its send log with it).
    pub first_tx: Box<dyn Fn(usize, i64, Instant) + Send + Sync>,
}

/// b30: the connection's [`LiveHooksB30`], for its current lane and its later ones. Area 1
/// calls it once per connection (before or after the lane starts).
#[allow(dead_code)] // area 1
pub fn set_live_hooks_b30(conn: i32, hooks: LiveHooksB30) {
    let hooks = Arc::new(hooks);
    let lane = {
        let Ok(mut m) = CONN_LANES.lock() else {
            return;
        };
        let e = m.entry(conn).or_default();
        e.hooks = Some(hooks.clone());
        e.lane.as_ref().and_then(|w| w.upgrade())
    };
    if let Some(shared) = lane.and_then(|l| l.shared.upgrade()) {
        if let Ok(mut h) = shared.b30_hooks.lock() {
            *h = Some(hooks);
        }
    }
}

/// b30: the lane `Repair` datagram (type 13), named apart from [`Repair`] (what the connection
/// asks the capture loop for).
pub use super::packet::Repair as LaneRepair;
/// b30 `i`: defined in `lane.rs` so `server::lane_input` and the hooks share one type.
pub use super::lane::LaneInputBatch;

/// Reports a live frame as fetched when dropped, whichever way: sent and inside the window,
/// held past `WINDOW_WAIT_MAX`, dropped from a full queue, or left behind by a lane that ended.
/// So the capture loop never waits for a frame the lane lost track of.
struct Fetched {
    hooks: Arc<LiveHooks>,
    display: usize,
    queued: Instant,
}

impl Drop for Fetched {
    fn drop(&mut self) {
        (self.hooks.fetched)(self.display, self.queued);
    }
}

/// How a lost frame is repaired: what the connection asks the display's capture loop for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Repair {
    /// A key frame (the refresh path: M13 forced key frame or a capture restart).
    KeyFrame(usize),
    /// Reference frame invalidation from the frame with this pts on (M22), already asked of the
    /// capture loop (`rfi::request`); it falls back to a key frame when its encoder cannot.
    Rfi { display: usize, from_pts: i64 },
    /// b23 GDR: an intra-refresh wave (the viewer said it can resume on one); the capture loop
    /// forces a key frame instead when its encoder has none or its wave budget is spent.
    Wave(usize),
}

/// Where the connection writes a video channel item, and the markers to write before it.
#[derive(Debug, Default)]
pub struct Route {
    /// Lane control markers (ACTIVE, STOP) to write to TCP first, in this order.
    pub before: Vec<Message>,
    /// Write the item to TCP. False: it went to the UDP lane.
    pub tcp: bool,
}

impl Route {
    pub const TCP: Route = Route {
        before: Vec::new(),
        tcp: true,
    };
}

#[derive(Default)]
struct DispWin {
    display: u8,
    last_sent: Option<u32>,
    settled: Option<u32>,
    lost_total: Option<u32>,
    pending: Option<(Fetched, Instant)>,
    /// When the newest id went out (or was dropped by a full queue): the tail loss clock.
    newest_at: Option<Instant>,
    /// The newest id a tail loss key frame was already asked for.
    tail_fixed: Option<u32>,
    /// The tap epoch of the newest id: a display left at a SwitchDisplay gets no tail loss.
    newest_epoch: u8,
    /// b27, internet lanes: the tail repair this display waits for (`tail_losses_wan`).
    tail_repair: Option<TailRepair>,
}

/// b27: a tail loss key frame was asked for at `at`; `key`: the first key frame sent after
/// that. The stall ends once a frame at or after `key` is settled.
#[derive(Clone, Copy, Debug)]
struct TailRepair {
    key: Option<u32>,
    at: Instant,
}

impl DispWin {
    /// b27: a key frame `id` went out; the first one after a tail repair was asked is the repair.
    fn on_key_sent(&mut self, id: u32) {
        if let Some(r) = self.tail_repair.as_mut() {
            r.key.get_or_insert(id);
        }
    }

    /// Frames sent and not settled. Frame ids start at 0 on a live lane.
    fn inflight(&self) -> u32 {
        match (self.last_sent, self.settled) {
            (None, _) => 0,
            (Some(s), None) => s.wrapping_add(1),
            (Some(s), Some(t)) => (s.wrapping_sub(t) as i32).max(0) as u32,
        }
    }

    /// `id` is the newest frame of the display (sent, or dropped by a full queue). Never moves
    /// back: the sender may still finish an older id after the tap dropped a newer one.
    fn on_newest(&mut self, id: u32, now: Instant) {
        if self.last_sent.map_or(true, |s| id_after(id, s)) {
            self.last_sent = Some(id);
        }
        self.newest_at = Some(now);
    }

    /// `on_newest` for a frame of tap epoch `epoch`.
    fn on_newest_of(&mut self, id: u32, now: Instant, epoch: u8) {
        self.on_newest(id, now);
        if self.last_sent == Some(id) {
            self.newest_epoch = epoch;
        }
    }
}

/// Live mode: the send window and the round trip of the ACKs.
#[derive(Default)]
struct Live {
    displays: Vec<DispWin>,
    /// The tap's epoch (bumped at each SwitchDisplay of the video stream).
    epoch: u8,
    /// Frames that waited for the window, and how long.
    win_wait: Samples,
    win_timeouts: u64,
    inflight_max: u32,
    /// ACK round trip minus the viewer's hold time, microseconds, this log window.
    rtt: Samples,
    base_cur: Option<u32>,
    base_prev: Option<u32>,
    base_since: Option<Instant>,
    /// Largest excess over the baseline and frames the viewer lost since the last QoS sample.
    excess_max: u32,
    lost: u64,
    /// Frames the viewer reported lost, this log window.
    lost_win: u64,
    /// b23: (header `send_us`, lane clock when its first datagram left) of recent frames: the
    /// ACK round trip is measured from the first datagram, without the pacer's wait before it.
    tx_ring: VecDeque<(u32, u32)>,
    /// b25: a LAN lane (`WINDOW_FRAMES_LAN`, `WINDOW_WAIT_MAX_LAN`).
    lan: bool,
    /// b26: an internet live lane (`wan_window_frames`, `WINDOW_WAIT_MAX_WAN`).
    wan: bool,
    /// b26: the last `RTT_RECENT` ACK round trips (Âµs) and their p95.
    rtt_recent: VecDeque<u32>,
    rtt_p95_us: Option<u32>,
    /// b26: the sender's frame interval estimate (zero: none yet).
    interval: Duration,
    /// b27: the A/B flags of the last frame sent (`wan_flags`, set by the send loop).
    flags: WanFlags,
    /// Harness seam: the lane's tunables (`Params::tune`, set by the send loop).
    tune: LaneTune,
    /// Harness: total time the window held frames (the capture loop waited), this log window.
    win_blocked: Duration,
}

/// b27: an internet lane's window in frames without flag `w`,
/// clamp(ceil(base RTT / interval) + 2, `WINDOW_FRAMES_BASE_MIN`, `WINDOW_FRAMES_BASE_MAX`);
/// the minimum without both.
#[cfg(test)]
fn wan_window_frames_base(base_us: Option<u32>, interval: Duration) -> u32 {
    wan_window_frames_base_in(
        base_us,
        interval,
        WINDOW_FRAMES_BASE_MIN,
        WINDOW_FRAMES_BASE_MAX,
    )
}

/// `wan_window_frames_base` within `min..=max` frames (`LaneTune`).
fn wan_window_frames_base_in(base_us: Option<u32>, interval: Duration, min: u32, max: u32) -> u32 {
    let iv_us = interval.as_micros();
    let frames = match base_us {
        Some(base) if iv_us > 0 => (base as u128).div_ceil(iv_us).saturating_add(2),
        _ => 0,
    };
    frames.clamp(min as u128, max.max(min) as u128) as u32
}

/// b27: the tail loss threshold of an internet lane without flag `t`: max(`TAIL_LOSS_AFTER` +
/// base RTT, 2 x ACK RTT p95), at most `TAIL_LOSS_MAX`.
fn tail_after_b27(base_us: Option<u32>, rtt_p95_us: Option<u32>) -> Duration {
    let base = TAIL_LOSS_AFTER + Duration::from_micros(base_us.unwrap_or(0) as u64);
    let p95 = Duration::from_micros(rtt_p95_us.unwrap_or(0) as u64 * 2);
    base.max(p95).min(TAIL_LOSS_MAX)
}

/// b27: the send loop reports a frame fetched before its paced send (LAN, or flag `f`), else
/// after it (internet lanes, as b25).
fn fetched_before_send(lan: bool, flags: WanFlags) -> bool {
    lan || flags.early_fetched
}

/// b26: an internet lane's window in frames, clamp(ceil(rtt_p95 / interval) + 2,
/// `WINDOW_FRAMES_WAN_MIN`, `WINDOW_FRAMES_WAN_MAX`); the minimum without both.
#[cfg(test)]
fn wan_window_frames(rtt_p95_us: Option<u32>, interval: Duration) -> u32 {
    wan_window_frames_in(
        rtt_p95_us,
        interval,
        WINDOW_FRAMES_WAN_MIN,
        WINDOW_FRAMES_WAN_MAX,
    )
}

/// `wan_window_frames` within `min..=max` frames (`LaneTune`).
fn wan_window_frames_in(rtt_p95_us: Option<u32>, interval: Duration, min: u32, max: u32) -> u32 {
    let iv_us = interval.as_micros();
    let frames = match rtt_p95_us {
        Some(rtt) if iv_us > 0 => (rtt as u128).div_ceil(iv_us).saturating_add(2),
        _ => 0,
    };
    frames.clamp(min as u128, max.max(min) as u128) as u32
}

impl Live {
    /// b25: the send window, frames and longest hold.
    fn window(&self) -> (u32, Duration) {
        let t = &self.tune;
        if self.lan {
            (t.win_frames_lan, Duration::from_millis(t.win_wait_lan_ms))
        } else if self.wan && self.flags.rtt_window {
            (
                wan_window_frames_in(
                    self.rtt_p95_us,
                    self.interval,
                    t.win_frames_wan_min,
                    t.win_frames_wan_max,
                ),
                Duration::from_millis(t.win_wait_wan_ms),
            )
        } else if self.wan {
            // b27: from the base RTT, which holds no queue of ours.
            (
                wan_window_frames_base_in(
                    self.baseline(),
                    self.interval,
                    t.win_frames_base_min,
                    t.win_frames_base_max,
                ),
                t.win_wait(),
            )
        } else {
            (t.win_frames, t.win_wait())
        }
    }

    /// A frame the window held for `held` left it (ACK, newer frame, or timeout).
    fn on_win_release(&mut self, held: Duration) {
        self.win_wait.push_duration(held);
        self.win_blocked += held;
    }

    /// b26: keeps the p95 of the recent ACK round trips (nearest rank).
    fn on_recent_rtt(&mut self, rtt_us: u32) {
        if self.rtt_recent.len() >= RTT_RECENT {
            self.rtt_recent.pop_front();
        }
        self.rtt_recent.push_back(rtt_us);
        let mut v: Vec<u32> = self.rtt_recent.iter().copied().collect();
        let n = v.len();
        let at = (n * 95).div_ceil(100).saturating_sub(1).min(n - 1);
        let (_, p95, _) = v.select_nth_unstable(at);
        self.rtt_p95_us = Some(*p95);
    }

    /// b23: frame `send_us`'s first datagram left at `first_tx_us`.
    fn on_first_tx(&mut self, send_us: u32, first_tx_us: u32) {
        if self.tx_ring.len() >= TX_RING {
            self.tx_ring.pop_front();
        }
        self.tx_ring.push_back((send_us, first_tx_us));
    }

    /// b23: when the first datagram of the frame stamped `send_us` left.
    fn first_tx(&self, send_us: u32) -> Option<u32> {
        self.tx_ring
            .iter()
            .rev()
            .find(|(s, _)| *s == send_us)
            .map(|(_, t)| *t)
    }

    fn disp(&mut self, display: u8) -> &mut DispWin {
        let i = match self.displays.iter().position(|d| d.display == display) {
            Some(i) => i,
            None => {
                self.displays.push(DispWin {
                    display,
                    ..Default::default()
                });
                self.displays.len() - 1
            }
        };
        &mut self.displays[i]
    }

    fn baseline(&self) -> Option<u32> {
        match (self.base_cur, self.base_prev) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    /// b27: the tail loss threshold in use (log): `tail_after_b27` on an internet lane without
    /// flag `t`, else `TAIL_LOSS_AFTER` plus the baseline.
    fn tail_after(&self) -> Duration {
        if self.wan && !self.flags.old_tail {
            tail_after_b27(self.baseline(), self.rtt_p95_us)
        } else {
            TAIL_LOSS_AFTER + Duration::from_micros(self.baseline().unwrap_or(0) as u64)
        }
    }

    /// Takes a round trip; returns its excess over the baseline (b23: for the fast ABR).
    fn on_rtt(&mut self, rtt_us: u32, now: Instant) -> Option<u32> {
        self.rtt.push(rtt_us as i64);
        self.on_recent_rtt(rtt_us);
        let since = *self.base_since.get_or_insert(now);
        if now.saturating_duration_since(since) >= BASE_WINDOW {
            self.base_prev = self.base_cur.take();
            self.base_since = Some(now);
        }
        self.base_cur = Some(self.base_cur.map_or(rtt_us, |b| b.min(rtt_us)));
        let excess = self.baseline().map(|base| rtt_us.saturating_sub(base));
        if let Some(excess) = excess {
            self.excess_max = self.excess_max.max(excess);
        }
        excess
    }
}

/// `a` comes after `b` in wrapping frame id order.
fn id_after(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) > 0
}

/// Counters the tap and both threads share; the sender thread logs and resets the windowed
/// ones.
struct Shared {
    stop: AtomicBool,
    clock: LaneClock,
    peer: Mutex<Option<SocketAddr>>,
    hellos: AtomicU64,
    pings: AtomicU64,
    acks: AtomicU64,
    /// Datagrams refused before or by the crypto (foreign source, bad tag, replay).
    refused: AtomicU64,
    skipped: AtomicU64,
    qdrop: AtomicU64,
    /// Live: frames the tap dropped since the lane started (never reset; the per-frame
    /// feedback's fallback rule takes them off the viewer's lost frames).
    qdrop_live: AtomicU64,
    kf_req: AtomicU64,
    /// Live, M22: loss reports turned into an RFI request (a subset of `kf_req`), and frames
    /// flagged RECOVERY_POINT for this viewer.
    rfi_req: AtomicU64,
    rp: AtomicU64,
    /// Live: key frames asked for on a tail loss; `tail_new` is drained by `check` into the
    /// sustained-loss count, `tail_kf` by the log line.
    tail_kf: AtomicU64,
    tail_new: AtomicU64,
    /// b24, live (log): real key frames counted against `IDR_MAX`, RFI repairs the capture loop
    /// made for this lane, and repeated requests for a loss already being repaired.
    idr_real: AtomicU64,
    rfi_ok: AtomicU64,
    retry_dup: AtomicU64,
    /// Lane clock, ms + 1, of the last datagram from the viewer that opened (0: none yet).
    last_rx_ms: AtomicU64,
    /// b23, live: shared with the connection's fast ABR (`LiveHooks::signal`).
    signal: std::sync::OnceLock<Arc<LaneSignal>>,
    /// Set by the sender when the socket keeps failing: the lane must end.
    fatal: Mutex<Option<String>>,
    live: Mutex<Live>,
    /// FEC percentage set by the adaptive FEC of the per-frame feedback (M23); `FEC_UNSET`:
    /// the lane's `Params::fec_percent`.
    fec_now: AtomicU32,
    /// Internet lane (M24): the viewer's candidate (its IP as the session sees it, the port
    /// from `KindCandidate`), punched toward until its HELLO comes; and the punches sent.
    punch_to: Mutex<Option<SocketAddr>>,
    punches: AtomicU64,
    /// Internet lane: the offer is out (after the NAT query).
    offered: AtomicBool,
    /// Internet lane: when the offer went to the connection (after the DNS lookup and NAT
    /// query); the handshake timeout and `after_ms` count from it.
    offer_sent: Mutex<Option<Instant>>,
    /// b27, internet live lanes: `LOSS_KF_SPACING` between loss-driven key frames.
    kf_spacing: Mutex<KfSpacing>,
    /// Harness: log windows the send loop closed (`UdpVideoHost::window_ticks`), so the
    /// connection's `VFB host` line follows the same 5 s clock.
    win_ticks: AtomicU64,
    /// b30: the caps the viewer echoed on READY (`set_negotiated_caps`); 0: none, the b27 path.
    negotiated: AtomicU32,
    /// b30: the active caps, `negotiated` AND the profile's letters (0 on a LAN lane, without
    /// `n` while the retransmit latch is on); kept by the receive thread, sent in `Profile`.
    active: AtomicU32,
    /// b30 `h`: video sends are paused (the viewer was silent for `HOLD_AFTER`).
    held: AtomicBool,
    /// b30 `h`: lane clock ms + 1 when the last hold ended with its one repair (0: never).
    resumed_ms: AtomicU64,
    /// b30 `h`: what that repair covers: the display it asked for and the last frame id sent
    /// to it before the outage (the resume grace merges only those losses).
    resume_scope: Mutex<Option<(usize, u32)>>,
    /// b30 `h`: holds that ended (a generation; `on_feedback` restarts its unrepaired clocks,
    /// the connection its frame-loss window).
    resumes: AtomicU64,
    /// b30 `n`: NACKs the receive thread took, for the send loop (at most `NACK_QUEUE`).
    nacks: Mutex<VecDeque<(Nack, Instant)>>,
    /// b30 `n`: the retransmit ring, budget and latch; its own lock, never inside `live`.
    retx: Mutex<Retx>,
    /// b30 `f`: live jobs queued for the send loop and not yet taken (`skip_pend`).
    queued_jobs: std::sync::atomic::AtomicI64,
    /// b30 counters of the window line.
    b30: B30Counters,
    /// b30: the connection's `LiveHooksB30` (`set_live_hooks_b30`).
    b30_hooks: Mutex<Option<Arc<LiveHooksB30>>>,
}

/// b30: datagrams and events of the b30 features, per log window (drained by `log_window`).
#[derive(Default)]
struct B30Counters {
    profiles: AtomicU64,
    holds: AtomicU64,
    repair_rx: AtomicU64,
    repair_dup: AtomicU64,
    repair_merged: AtomicU64,
    timing_rx: AtomicU64,
    nack_rx: AtomicU64,
    retx_lost: AtomicU64,
    input_rx: AtomicU64,
    input_acks: AtomicU64,
}

/// b30 `h`: the viewer silent this long pauses the video sends (and is the `d` silence).
pub const HOLD_AFTER: Duration = Duration::from_secs(1);
/// b30 `h`: the lane stops after this much silence (instead of `udp-video-timeout-ms`).
pub const HOLD_MAX: Duration = Duration::from_secs(5);
/// b30 `h`: after a hold's repair, loss reports this soon are merged into it (one repair per
/// resume, B30-SPEC 4.5).
pub const RESUME_GRACE: Duration = Duration::from_secs(1);
/// b30: `Profile` at least this often while caps are negotiated (and on every change).
pub const PROFILE_EVERY: Duration = Duration::from_secs(1);
/// b30 `n`: NACKs waiting for the send loop, at most (the oldest go).
const NACK_QUEUE: usize = 64;
/// b30 `u`: lane repair ids remembered for the duplicate check.
const REPAIR_IDS: usize = 32;

/// b27: what becomes of a loss-driven key frame request (`KfSpacing::admit`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KfAdmit {
    /// Ask the capture loop now.
    Now,
    /// Asked when `LOSS_KF_SPACING` has passed (`KfSpacing::due`): one more key frame.
    Deferred,
    /// That display already waits: no extra key frame.
    Merged,
}

/// b27: loss-driven key frames of a lane at least `LOSS_KF_SPACING` apart.
#[derive(Default)]
struct KfSpacing {
    /// When the last one was asked.
    last: Option<Instant>,
    /// Displays whose request waits.
    deferred: Vec<usize>,
}

impl KfSpacing {
    fn eligible(&self, now: Instant) -> bool {
        self.last
            .map_or(true, |t| now.saturating_duration_since(t) >= LOSS_KF_SPACING)
    }

    fn admit(&mut self, display: usize, now: Instant) -> KfAdmit {
        if self.deferred.contains(&display) {
            return KfAdmit::Merged;
        }
        // b27 review: while other displays wait, a new one joins them (served together by `due`)
        // rather than taking the slot and pushing theirs back another spacing.
        if self.eligible(now) && self.deferred.is_empty() {
            self.last = Some(now);
            return KfAdmit::Now;
        }
        self.deferred.push(display);
        KfAdmit::Deferred
    }

    /// The waiting displays, once `LOSS_KF_SPACING` has passed; they are asked now.
    fn due(&mut self, now: Instant) -> Vec<usize> {
        if self.deferred.is_empty() || !self.eligible(now) {
            return Vec::new();
        }
        self.last = Some(now);
        std::mem::take(&mut self.deferred)
    }
}

/// `Shared::fec_now` before any adaptive change.
const FEC_UNSET: u32 = u32::MAX;

impl Shared {
    fn new(clock: LaneClock) -> Self {
        Self {
            stop: AtomicBool::new(false),
            clock,
            peer: Mutex::new(None),
            hellos: AtomicU64::new(0),
            pings: AtomicU64::new(0),
            acks: AtomicU64::new(0),
            refused: AtomicU64::new(0),
            skipped: AtomicU64::new(0),
            qdrop: AtomicU64::new(0),
            qdrop_live: AtomicU64::new(0),
            kf_req: AtomicU64::new(0),
            rfi_req: AtomicU64::new(0),
            rp: AtomicU64::new(0),
            tail_kf: AtomicU64::new(0),
            tail_new: AtomicU64::new(0),
            idr_real: AtomicU64::new(0),
            rfi_ok: AtomicU64::new(0),
            retry_dup: AtomicU64::new(0),
            last_rx_ms: AtomicU64::new(0),
            signal: std::sync::OnceLock::new(),
            fatal: Mutex::new(None),
            live: Mutex::new(Live::default()),
            fec_now: AtomicU32::new(FEC_UNSET),
            punch_to: Mutex::new(None),
            punches: AtomicU64::new(0),
            offered: AtomicBool::new(false),
            offer_sent: Mutex::new(None),
            kf_spacing: Mutex::new(KfSpacing::default()),
            win_ticks: AtomicU64::new(0),
            negotiated: AtomicU32::new(0),
            active: AtomicU32::new(0),
            held: AtomicBool::new(false),
            resumed_ms: AtomicU64::new(0),
            resume_scope: Mutex::new(None),
            resumes: AtomicU64::new(0),
            nacks: Mutex::new(VecDeque::new()),
            retx: Mutex::new(Retx::new(0)),
            queued_jobs: std::sync::atomic::AtomicI64::new(0),
            b30: B30Counters::default(),
            b30_hooks: Mutex::new(None),
        }
    }

    /// b30: the connection's b30 hooks, if registered.
    fn b30_hooks(&self) -> Option<Arc<LiveHooksB30>> {
        self.b30_hooks.lock().ok().and_then(|h| h.clone())
    }

    /// b30: the active caps now.
    fn active(&self) -> u32 {
        self.active.load(Ordering::Relaxed)
    }

    /// b30 `h`: a hold ended with its repair within `RESUME_GRACE`: a loss report now is
    /// repaired by it.
    fn in_resume_grace(&self) -> bool {
        match self.resumed_ms.load(Ordering::Relaxed) {
            0 => false,
            ms => {
                self.clock
                    .elapsed()
                    .saturating_sub(Duration::from_millis(ms - 1))
                    < RESUME_GRACE
            }
        }
    }

    /// b30 `h`: a loss report of `display` from `lost_from` is covered by the repair the hold's
    /// end just asked for: within `RESUME_GRACE`, for that display, and for a frame sent
    /// before the outage. Another display's loss, or a later frame's, is a loss of its own.
    fn resume_covers(&self, display: usize, lost_from: u32) -> bool {
        if !self.in_resume_grace() {
            return false;
        }
        self.resume_scope.lock().ok().and_then(|s| *s).is_some_and(|(d, last)| {
            d == display && !id_after(lost_from, last)
        })
    }

    /// b30 `n`: the viewer reports frames `first..=last` of `display` lost; a frame that had a
    /// retransmission counts toward the latch (B30-SPEC 4.7). True when the latch fired.
    fn on_reported_loss(&self, display: u8, first: u32, last: u32, now: Instant) -> bool {
        let Ok(mut r) = self.retx.lock() else {
            return false;
        };
        if !r.ring.lost_after_resend(display, first, last) {
            return false;
        }
        self.b30.retx_lost.fetch_add(1, Ordering::Relaxed);
        r.latch.on_lost(now)
    }

    /// The FEC percentage for the next frame.
    fn fec_percent(&self, configured: u32) -> u32 {
        match self.fec_now.load(Ordering::Relaxed) {
            FEC_UNSET => configured,
            p => p,
        }
    }

    fn heard(&self) {
        let ms = self.clock.elapsed().as_millis() as u64 + 1;
        self.last_rx_ms.store(ms, Ordering::Relaxed);
    }

    /// How long since the viewer was last heard, if ever.
    fn silent_for(&self) -> Option<Duration> {
        match self.last_rx_ms.load(Ordering::Relaxed) {
            0 => None,
            ms => Some(
                self.clock
                    .elapsed()
                    .saturating_sub(Duration::from_millis(ms - 1)),
            ),
        }
    }

    /// The viewer's ACK: settle frames, release a frame held by the window, take a round trip.
    fn on_ack(&self, a: &Ack, now_us: u32, now: Instant) {
        self.acks.fetch_add(1, Ordering::Relaxed);
        let Ok(mut live) = self.live.lock() else {
            return;
        };
        let (win_frames, _) = live.window();
        let d = live.disp(a.display);
        if a.has_settled && d.settled.map_or(true, |s| id_after(a.settled, s)) {
            // Never past what was sent: a forged-free but confused ACK cannot open the window.
            let settled = match d.last_sent {
                Some(s) if id_after(a.settled, s) => s,
                _ => a.settled,
            };
            d.settled = Some(settled);
        }
        let lost = match d.lost_total {
            Some(prev) => a.lost_total.wrapping_sub(prev) as u64,
            None => a.lost_total as u64,
        };
        d.lost_total = Some(a.lost_total);
        let released = if d.inflight() <= win_frames {
            d.pending.take()
        } else {
            None
        };
        live.lost += lost;
        live.lost_win += lost;
        if let Some((fetched, since)) = released {
            live.on_win_release(now.saturating_duration_since(since));
            drop(fetched);
        }
        let mut excess = None;
        if a.hold_us != ACK_NO_FRAME {
            // b23: from the frame's first datagram (the viewer's hold runs from its first
            // fragment), never from `send_us`, which is stamped before the pacer's wait.
            if let Some(first_tx) = live.first_tx(a.echo_send_us) {
                let rtt = net::us_diff(now_us, first_tx) - a.hold_us as i64;
                if (0..=u32::MAX as i64).contains(&rtt) {
                    excess = live.on_rtt(rtt as u32, now);
                }
            }
        }
        drop(live);
        if let (Some(excess), Some(signal)) = (excess, self.signal.get()) {
            signal.set_rtt_excess(excess, now);
        }
    }
}

struct Job {
    msg: Arc<Message>,
    display: u8,
    epoch: u8,
    flags: u8,
    queued: Instant,
    /// Live: the lane frame id the tap gave it. Shadow: None, the sender numbers what it sends.
    frame_id: Option<u32>,
    /// Live: reported as fetched when the window allows (or when dropped).
    fetched: Option<Fetched>,
}

enum TapMode {
    Off,
    Shadow {
        tx: SyncSender<Job>,
        shared: Arc<Shared>,
        every: u32,
        /// Video items seen per display while active, for the every-Nth choice.
        seen: Vec<(i32, u32)>,
    },
    Live {
        tx: SyncSender<Job>,
        shared: Arc<Shared>,
        hooks: Arc<LiveHooks>,
        lane_id: u64,
        /// Next lane frame id per display, from 0.
        ids: Vec<(u8, u32)>,
        /// The ACTIVE marker went out (with the first UDP frame).
        announced: bool,
        /// M22: the lane's reference frame invalidation state (None: losses get key frames).
        rfi: Option<RfiTap>,
    },
}

/// M22, per live lane: the pts of the recent lane frames, and per display the pts of the first
/// frame its viewer lost while it still waits for a key frame or a recovery point.
struct RfiTap {
    /// This lane's id for its requests to the capture loops.
    lane: u64,
    /// (display, lane frame id, pts), oldest first, at most `RFI_IDS`.
    sent: VecDeque<(u8, u32, i64)>,
    /// (display, pts of the first lost frame).
    pending: Vec<(u8, i64)>,
    /// b23 GDR: displays whose viewer waits for an intra-refresh wave.
    waves: LaneWaves,
}

impl RfiTap {
    fn new() -> Self {
        Self {
            lane: rfi::new_lane(),
            sent: VecDeque::new(),
            pending: Vec::new(),
            waves: LaneWaves::default(),
        }
    }

    /// A frame given to the lane. A key frame repairs every earlier loss of its display, so the
    /// frames before it are forgotten (also the pts of an earlier capture loop, which restarts
    /// with a key frame and pts from 0).
    fn on_frame(&mut self, display: u8, frame_id: u32, pts: i64, key: bool) {
        if key {
            self.sent.retain(|(d, _, _)| *d != display);
        }
        self.sent.push_back((display, frame_id, pts));
        while self.sent.len() > RFI_IDS {
            self.sent.pop_front();
        }
    }

    /// The viewer lost frames of `display` from `frame_id` on: that frame's pts, now pending and
    /// asked of the capture loop (under the tap's lock, so `route` withdraws it when the wait
    /// ends before the loop took it).
    fn on_loss(&mut self, display: u8, frame_id: u32, gdr_ok: bool) -> Option<i64> {
        let pts = self
            .sent
            .iter()
            .rev()
            .find(|(d, id, _)| *d == display && *id == frame_id)
            .map(|(_, _, pts)| *pts)?;
        match self.pending.iter_mut().find(|(d, _)| *d == display) {
            Some((_, p)) => *p = (*p).min(pts),
            None => self.pending.push((display, pts)),
        }
        rfi::request_gdr(display as usize, self.lane, pts, gdr_ok);
        if gdr_ok {
            self.waves.ask(display);
        }
        Some(pts)
    }

    fn take_pending(&mut self, display: u8) -> Option<i64> {
        let i = self.pending.iter().position(|(d, _)| *d == display)?;
        Some(self.pending.swap_remove(i).1)
    }

    /// The flags a frame of `display` with `pts` gets: a key frame ends the wait; a recovery
    /// frame ends it when it references nothing from the first lost frame on (Some: the pending
    /// pts it ended, to restore if the frame is not sent).
    fn route(&mut self, display: u8, pts: i64, key: bool, mark: u32) -> (u8, Option<i64>) {
        // b23 GDR: the wave flags of this lane (none unless its viewer asked for a wave).
        let wave = self.waves.route(display, mark, key);
        if key {
            if self.take_pending(display).is_some() {
                rfi::withdraw(display as usize, self.lane);
            }
            return (FLAG_KEY, None);
        }
        let first_lost = self
            .pending
            .iter()
            .find(|(d, _)| *d == display)
            .map(|(_, p)| *p);
        if let Some(first_lost) = first_lost {
            // b23 GDR: before a wave start, as the same frame can be both (an invalidation
            // restarts a running wave), and a recovery point is shown at once.
            if rfi::recovery_bound(display as usize, pts).is_some_and(|b| b <= first_lost) {
                self.take_pending(display);
                rfi::withdraw(display as usize, self.lane);
                self.waves.clear(display);
                return (FLAG_RECOVERY_POINT, Some(first_lost));
            }
        }
        if wave & FLAG_GDR_START != 0 {
            // The wave covers the loss: the invalidation wait ends too.
            let ended = self.take_pending(display);
            if ended.is_some() {
                rfi::withdraw(display as usize, self.lane);
            }
            return (wave, ended);
        }
        (wave, None)
    }

    /// A flagged frame was not sent: the wait goes on, and so does the request.
    fn restore(&mut self, display: u8, pts: i64) {
        if !self.pending.iter().any(|(d, _)| *d == display) {
            self.pending.push((display, pts));
            // b23 GDR: a viewer still waiting for a wave (its start was not sent) takes one.
            rfi::request_gdr(display as usize, self.lane, pts, self.waves.waiting(display));
        }
    }
}

/// The pts of a video frame (its first encoded frame's).
fn frame_pts(vf: &VideoFrame) -> Option<i64> {
    use video_frame::Union::*;
    match vf.union.as_ref() {
        Some(Vp8s(f)) | Some(Vp9s(f)) | Some(Av1s(f)) | Some(H264s(f)) | Some(H265s(f)) => {
            f.frames.first().map(|e| e.pts)
        }
        _ => None,
    }
}

struct TapInner {
    mode: TapMode,
    epoch: u8,
    /// Markers to write before the next video item.
    pending: Vec<Message>,
}

impl Default for TapInner {
    fn default() -> Self {
        Self {
            mode: TapMode::Off,
            epoch: 0,
            pending: Vec::new(),
        }
    }
}

/// What ending a lane left to do: displays that had UDP frames (their TCP stream restarts with
/// a key frame), and whether the STOP marker waits in the tap for the next video item.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct StopInfo {
    pub displays: Vec<i32>,
    pub in_band: bool,
    /// The lane was live and active (worth a retry later).
    pub was_live: bool,
    /// An internet lane that ended in its handshake (timeout, the viewer's handshake failure
    /// or refusal): also worth a retry, a lost punch or NAT reply is often transient.
    pub wan_handshake: bool,
}

/// The connection's hook in front of every TCP video send (whole or split session).
#[derive(Default)]
pub struct VideoTap {
    /// A mode is on or a marker is pending: `route` takes the lock.
    busy: AtomicBool,
    inner: Mutex<TapInner>,
}

/// Any key frame in it (the lane's KEY flag; the viewer's TCP restart after a live lane).
pub(crate) fn has_key_frame(vf: &VideoFrame) -> bool {
    use video_frame::Union::*;
    match vf.union.as_ref() {
        Some(Vp8s(f)) | Some(Vp9s(f)) | Some(Av1s(f)) | Some(H264s(f)) | Some(H265s(f)) => {
            f.frames.iter().any(|e| e.key)
        }
        _ => false,
    }
}

fn control_msg(c: UdpVideoControl) -> Message {
    let mut misc = Misc::new();
    misc.set_udp_video_control(c);
    let mut msg = Message::new();
    msg.set_misc(misc);
    msg
}

impl VideoTap {
    /// A video channel item (VideoFrame or SwitchDisplay), before its TCP send.
    #[inline]
    pub fn route(&self, msg: &Arc<Message>, queued: Instant) -> Route {
        if self.busy.load(Ordering::Relaxed) {
            self.route_busy(msg, queued)
        } else {
            Route::TCP
        }
    }

    fn route_busy(&self, msg: &Arc<Message>, queued: Instant) -> Route {
        let Ok(mut guard) = self.inner.lock() else {
            return Route::TCP;
        };
        let t = &mut *guard;
        let mut route = Route {
            before: std::mem::take(&mut t.pending),
            tcp: true,
        };
        match &msg.union {
            Some(message::Union::VideoFrame(vf)) => match &mut t.mode {
                TapMode::Off => {}
                TapMode::Shadow {
                    tx,
                    shared,
                    every,
                    seen,
                } => {
                    let every = (*every).max(1);
                    let i = match seen.iter().position(|(d, _)| *d == vf.display) {
                        Some(i) => i,
                        None => {
                            seen.push((vf.display, 0));
                            seen.len() - 1
                        }
                    };
                    let n = seen[i].1;
                    seen[i].1 = n.wrapping_add(1);
                    if n % every != 0 {
                        shared.skipped.fetch_add(1, Ordering::Relaxed);
                    } else {
                        let job = Job {
                            msg: msg.clone(),
                            display: vf.display.clamp(0, u8::MAX as i32) as u8,
                            epoch: t.epoch,
                            flags: FLAG_SHADOW | if has_key_frame(vf) { FLAG_KEY } else { 0 },
                            queued,
                            frame_id: None,
                            fetched: None,
                        };
                        if let Err(TrySendError::Full(_)) = tx.try_send(job) {
                            shared.qdrop.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
                TapMode::Live {
                    tx,
                    shared,
                    hooks,
                    lane_id,
                    ids,
                    announced,
                    rfi,
                } => {
                    if !*announced {
                        *announced = true;
                        route.before.push(control_msg(UdpVideoControl {
                            kind: udp_video_control::Kind::KindActive.into(),
                            lane_id: *lane_id,
                            epoch: t.epoch as u32,
                            ..Default::default()
                        }));
                    }
                    let display = vf.display.clamp(0, u8::MAX as i32) as u8;
                    let frame_id = match ids.iter_mut().find(|(d, _)| *d == display) {
                        Some((_, next)) => {
                            let id = *next;
                            *next = next.wrapping_add(1);
                            id
                        }
                        None => {
                            ids.push((display, 1));
                            0
                        }
                    };
                    let key = has_key_frame(vf);
                    let (flags, ended) = match (rfi.as_mut(), frame_pts(vf)) {
                        (Some(r), Some(pts)) => {
                            r.on_frame(display, frame_id, pts, key);
                            r.route(display, pts, key, gdr::mark_of(vf))
                        }
                        _ => (if key { FLAG_KEY } else { 0 }, None),
                    };
                    let job = Job {
                        msg: msg.clone(),
                        display,
                        epoch: t.epoch,
                        flags,
                        queued,
                        frame_id: Some(frame_id),
                        fetched: Some(Fetched {
                            hooks: hooks.clone(),
                            display: vf.display.max(0) as usize,
                            queued,
                        }),
                    };
                    // A refused job drops its `Fetched`, which reports the frame as fetched;
                    // its id is never sent, so the viewer sees a loss when a later frame comes,
                    // and the tail loss check repairs it when none does.
                    if tx.try_send(job).is_err() {
                        shared.qdrop.fetch_add(1, Ordering::Relaxed);
                        shared.qdrop_live.fetch_add(1, Ordering::Relaxed);
                        if let Ok(mut live) = shared.live.lock() {
                            live.disp(display)
                                .on_newest_of(frame_id, Instant::now(), t.epoch);
                        }
                        // A recovery point that is not sent repairs nothing.
                        if let Some(r) = rfi.as_mut() {
                            r.waves.restore(display, flags);
                        }
                        if let (Some(r), Some(first_lost)) = (rfi.as_mut(), ended) {
                            r.restore(display, first_lost);
                        }
                    } else {
                        // b30 `f`: the send loop's backlog (`skip_pend`).
                        shared.queued_jobs.fetch_add(1, Ordering::Relaxed);
                        if ended.is_some() && flags & FLAG_RECOVERY_POINT != 0 {
                            shared.rp.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    route.tcp = false;
                }
            },
            Some(message::Union::Misc(m))
                if matches!(m.union, Some(misc::Union::SwitchDisplay(_))) =>
            {
                // Live: the viewer holds UDP frames of the new epoch until it read this
                // SwitchDisplay on TCP. Shadow: it only travels along. The connection also
                // sends SwitchDisplay outside the video channel (display switch, message query),
                // which never passes here, so an active live lane writes EPOCH right before
                // this one: the viewer bumps its epoch only for a SwitchDisplay after that
                // marker. Before ACTIVE no marker is needed: ACTIVE carries the bumped epoch.
                t.epoch = t.epoch.wrapping_add(1);
                if let TapMode::Live { shared, .. } = &t.mode {
                    // A display this connection no longer receives must not raise a tail loss
                    // key frame for its last frame.
                    if let Ok(mut live) = shared.live.lock() {
                        live.epoch = t.epoch;
                    }
                }
                if let TapMode::Live {
                    lane_id,
                    announced: true,
                    ..
                } = &t.mode
                {
                    route.before.push(control_msg(UdpVideoControl {
                        kind: udp_video_control::Kind::KindEpoch.into(),
                        lane_id: *lane_id,
                        epoch: t.epoch as u32,
                        ..Default::default()
                    }));
                }
            }
            _ => {}
        }
        self.update_busy(t);
        route
    }

    fn update_busy(&self, t: &TapInner) {
        let busy = !matches!(t.mode, TapMode::Off) || !t.pending.is_empty();
        self.busy.store(busy, Ordering::Relaxed);
    }

    fn activate_shadow(&self, tx: SyncSender<Job>, shared: Arc<Shared>, every: u32) {
        if let Ok(mut t) = self.inner.lock() {
            t.mode = TapMode::Shadow {
                tx,
                shared,
                every,
                seen: Vec::new(),
            };
            t.epoch = 0;
            self.update_busy(&t);
        }
    }

    fn activate_live(
        &self,
        tx: SyncSender<Job>,
        shared: Arc<Shared>,
        hooks: Arc<LiveHooks>,
        lane_id: u64,
        rfi: bool,
    ) {
        if let Ok(mut t) = self.inner.lock() {
            if let Ok(mut live) = shared.live.lock() {
                live.epoch = t.epoch;
            }
            t.mode = TapMode::Live {
                tx,
                shared,
                hooks,
                lane_id,
                ids: Vec::new(),
                announced: false,
                rfi: rfi.then(RfiTap::new),
            };
            self.update_busy(&t);
        }
    }

    /// M22: the viewer lost frames of `display` from lane frame `frame_id` on. The frame's pts
    /// (now this display's first lost frame until a key frame or a recovery point for it), or
    /// None when the lane has no RFI or no longer knows the frame.
    #[cfg(test)]
    fn rfi_loss(&self, display: u8, frame_id: u32) -> Option<i64> {
        self.rfi_loss_gdr(display, frame_id, false)
    }

    /// As `rfi_loss`; b23: with `gdr_ok` the viewer also waits for a wave of `display`.
    fn rfi_loss_gdr(&self, display: u8, frame_id: u32, gdr_ok: bool) -> Option<i64> {
        let mut t = self.inner.lock().ok()?;
        match &mut t.mode {
            TapMode::Live { rfi: Some(r), .. } => r.on_loss(display, frame_id, gdr_ok),
            _ => None,
        }
    }

    /// b24: the lane id of this tap's RFI requests, if it has RFI.
    fn rfi_lane(&self) -> Option<u64> {
        let t = self.inner.lock().ok()?;
        match &t.mode {
            TapMode::Live { rfi: Some(r), .. } => Some(r.lane),
            _ => None,
        }
    }

    /// b23 GDR: the viewer waits for a wave of `display` (no invalidation possible). False when
    /// the lane has no RFI state (then a key frame repairs it).
    fn gdr_ask(&self, display: u8) -> bool {
        let Ok(mut t) = self.inner.lock() else {
            return false;
        };
        match &mut t.mode {
            TapMode::Live { rfi: Some(r), .. } => {
                r.waves.ask(display);
                true
            }
            _ => false,
        }
    }

    /// Ends the mode. A live lane that announced itself leaves a STOP marker for the next video
    /// item, with the id of the last frame given to UDP per display.
    fn stop(&self, reason: &str) -> StopInfo {
        let Ok(mut t) = self.inner.lock() else {
            return StopInfo::default();
        };
        let mut info = StopInfo::default();
        if let TapMode::Live {
            lane_id,
            ids,
            announced,
            ..
        } = &t.mode
        {
            info.was_live = *announced;
            if *announced {
                let last_frames = ids
                    .iter()
                    .map(|(d, next)| UdpVideoLastFrame {
                        display: *d as i32,
                        frame_id: next.wrapping_sub(1),
                        ..Default::default()
                    })
                    .collect::<Vec<_>>();
                info.displays = ids.iter().map(|(d, _)| *d as i32).collect();
                info.in_band = true;
                let marker = control_msg(UdpVideoControl {
                    kind: udp_video_control::Kind::KindStop.into(),
                    lane_id: *lane_id,
                    reason: reason.to_owned(),
                    last_frames,
                    in_band: true,
                    ..Default::default()
                });
                t.pending.push(marker);
            }
        }
        t.mode = TapMode::Off;
        self.update_busy(&t);
        info
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Offered,
    Active,
    Stopped,
}

/// One connection's lane: socket, threads, and the tap it feeds while active.
pub struct UdpVideoHost {
    conn_id: i32,
    lane_id: u64,
    params: Params,
    state: State,
    offered_at: Instant,
    tap: Arc<VideoTap>,
    shared: Arc<Shared>,
    job_tx: Option<SyncSender<Job>>,
    hooks: Option<Arc<LiveHooks>>,
    kf_reqs: VecDeque<Instant>,
    /// b24: (display, first lost frame, first request) of the repair each display waits for.
    repairs: Vec<(i32, u32, Instant)>,
    /// b30 `h`: `Shared::resumes` when `repairs` was last restarted.
    seen_resumes: u64,
    retries: u64,
    /// b24: the viewer's datagrams (when, expected, received), last `LOSS_WINDOW`.
    dgrams: VecDeque<(Instant, u64, u64)>,
    active_at: Option<Instant>,
    live_counted: bool,
    /// Internet lane (M24): the viewer's IP (the punch goes to it at the candidate port).
    wan: Option<IpAddr>,
    /// Forwarded lane: the fixed `udp-video-port` (no candidate, no punch).
    fwd: Option<u16>,
    /// b30: what `send_input_ack` reaches this lane through (registered per connection).
    link: Arc<LaneLink>,
    /// b30 `e`: the lane's own adaptive FEC (when `udp-video-fec-adaptive` is not on).
    fec_e: FecE,
}

/// b30 `e`: adaptive FEC bounded `FEC_E_MIN..=FEC_E_MAX` from the viewer's datagram counts.
#[derive(Default)]
struct FecE {
    adapt: Option<crate::video_feedback::host::FecAdapt>,
    /// (when, expected, received) of the last second.
    counts: VecDeque<(Instant, u64, u64)>,
    /// `e` set this lane's percentage (to undo it when `e` goes off).
    applied: bool,
}

/// b30 `e`: the bounds of the adaptive FEC percentage.
pub const FEC_E_MIN: u32 = 10;
pub const FEC_E_MAX: u32 = 20;
/// b30 `e`: the loss of this much recent feedback drives the percentage.
const FEC_E_WINDOW: Duration = Duration::from_secs(1);

/// Hands an internet lane's offer to the connection, which sends it over the session stream.
pub type DeliverOffer = Box<dyn FnOnce(UdpVideoOffer) + Send>;

/// Internet lane setup the receive thread runs before its loop: the NAT query, then the offer.
struct WanSetup {
    /// The rendezvous server's UDP address for the NAT query; None: offer the local port.
    rendezvous: Option<SocketAddr>,
    /// Forwarded lane: `udp-video-public-host`, resolved before the offer goes out (no NAT
    /// query).
    public: Option<String>,
    offer: UdpVideoOffer,
    deliver: DeliverOffer,
}

impl UdpVideoHost {
    /// Binds the lane socket on `local`, starts the threads, and returns the offer to send.
    /// Live mode needs `hooks`.
    pub fn start(
        conn_id: i32,
        tap: Arc<VideoTap>,
        local: IpAddr,
        viewer: IpAddr,
        params: Params,
        hooks: Option<Arc<LiveHooks>>,
    ) -> Result<(Self, UdpVideoOffer), String> {
        let params = Params { path: PATH, ..params };
        let (lane, offer) =
            Self::start_inner(conn_id, tap, local, viewer, params, hooks, None, None)?;
        Ok((lane, offer.ok_or("no offer")?))
    }

    /// An internet lane (M24): binds the wildcard of the viewer's family, starts the threads,
    /// and returns at once. The receive thread first asks `rendezvous` (the server's host name
    /// or address; empty or IPv6: none) for the socket's public port, for up to 1 s, then hands
    /// the offer (`wan`, that port or the local one) to `deliver`, which sends it over the
    /// session stream. The connection must not wait for the query: it runs the session.
    pub fn start_wan(
        conn_id: i32,
        tap: Arc<VideoTap>,
        viewer: IpAddr,
        params: Params,
        hooks: Option<Arc<LiveHooks>>,
        rendezvous: String,
        deliver: DeliverOffer,
    ) -> Result<Self, String> {
        let path = if viewer.is_ipv4() {
            PathClass::WanV4
        } else {
            PathClass::WanV6
        };
        let params = params.for_wan(path);
        let (lane, _) = Self::start_inner(
            conn_id,
            tap,
            net::any_of_family(viewer),
            viewer,
            params,
            hooks,
            Some((rendezvous, deliver)),
            None,
        )?;
        Ok(lane)
    }

    /// A forwarded lane: an internet lane on the fixed UDP `port` (IPv4 wildcard), which the
    /// host's router forwards to this PC. Starts the threads and returns at once; the receive
    /// thread resolves `public_host` (bounded DNS), puts that address and `port` in the offer
    /// and hands it to `deliver`. No NAT query, no candidate, no punch: the viewer sends first,
    /// and the first HELLO that opens with the lane keys, from any source, fixes the viewer's
    /// address. `viewer`: the session peer, for the log only (on relay, the viewer's address as
    /// hbbs saw it).
    /// Err when the port cannot be bound (another lane holds it).
    #[allow(clippy::too_many_arguments)]
    pub fn start_fwd(
        conn_id: i32,
        tap: Arc<VideoTap>,
        viewer: IpAddr,
        params: Params,
        hooks: Option<Arc<LiveHooks>>,
        port: u16,
        public_host: String,
        deliver: DeliverOffer,
    ) -> Result<Self, String> {
        let params = params.for_wan(PathClass::WanV4);
        let (lane, _) = Self::start_inner(
            conn_id,
            tap,
            IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED),
            viewer,
            params,
            hooks,
            Some((String::new(), deliver)),
            Some((port, public_host)),
        )?;
        Ok(lane)
    }

    #[allow(clippy::too_many_arguments)]
    fn start_inner(
        conn_id: i32,
        tap: Arc<VideoTap>,
        local: IpAddr,
        viewer: IpAddr,
        params: Params,
        hooks: Option<Arc<LiveHooks>>,
        wan: Option<(String, DeliverOffer)>,
        fwd: Option<(u16, String)>,
    ) -> Result<(Self, Option<UdpVideoOffer>), String> {
        if params.mode == Mode::Live && hooks.is_none() {
            return Err("live mode without hooks".to_owned());
        }
        let (socket, notes) = match &fwd {
            None => {
                net::bind(local, 0, net::HOST_SNDBUF).map_err(|e| format!("bind {local}: {e}"))?
            }
            Some((p, _)) => net::bind_port(local, *p, 0, net::HOST_SNDBUF).map_err(|e| {
                format!(
                    "udp-video-port {p} in use (another lane?) or reserved by Windows \
                     (netsh int ipv4 show excludedportrange protocol=udp): bind {local}:{p}: {e}"
                )
            })?,
        };
        for n in notes {
            log::warn!("UDPVIDEO host conn={conn_id} socket option failed: {n}");
        }
        let port = socket
            .local_addr()
            .map_err(|e| format!("local_addr: {e}"))?
            .port();
        let secret: [u8; SECRET_LEN] = hbb_common::sodiumoxide::crypto::secretbox::gen_key().0;
        let lane_id: u64 = hbb_common::rand::random();
        let socket = Arc::new(socket);
        let clock = LaneClock::new();
        let shared = Arc::new(Shared::new(clock));
        if let Some(h) = hooks.as_ref() {
            let _ = shared.signal.set(h.signal.clone());
            h.signal.clear_owd();
        }
        // b30: offered only on live lanes; the echo (and so every b30 type) follows from it.
        let offer_caps = if params.mode == Mode::Live {
            params.offer_caps & super::caps::CAP_ALL
        } else {
            0
        };
        if let Ok(mut r) = shared.retx.lock() {
            *r = Retx::new(params.path.max_fragment_payload());
        }
        let sender = Arc::new(Mutex::new(LaneSender::new(
            &secret,
            lane_id,
            Role::Host,
            params.path,
        )));
        let queue = match params.mode {
            Mode::Shadow => QUEUE,
            Mode::Live => LIVE_QUEUE,
        };
        let (job_tx, job_rx) = mpsc::sync_channel::<Job>(queue);
        let mode = match params.mode {
            Mode::Shadow => udp_video_offer::Mode::ModeShadow,
            Mode::Live => udp_video_offer::Mode::ModeLive,
        };
        let is_wan = wan.is_some();
        let offer = UdpVideoOffer {
            version: match params.mode {
                Mode::Shadow => LANE_VERSION,
                Mode::Live => LIVE_LANE_VERSION,
            },
            mode: mode.into(),
            lane_id,
            secret: secret.to_vec().into(),
            // An internet lane's host does not know its public address: the viewer uses the
            // one it reached the session on.
            ip: if is_wan {
                Default::default()
            } else {
                net::ip_to_bytes(local).into()
            },
            port: port as u32,
            max_datagram: params.path.max_datagram() as u32,
            shadow_every: params.every,
            timeout_ms: params.timeout.as_millis() as u32,
            fec_percent: params.fec_percent,
            wan: is_wan,
            caps: offer_caps,
            ..Default::default()
        };
        // b30: the connection's lane for `send_input_ack`, and the caps it already negotiated
        // (none until READY; `set_negotiated_caps` updates both).
        let link = Arc::new(LaneLink {
            lane_id,
            socket: Arc::downgrade(&socket),
            sender: Arc::downgrade(&sender),
            shared: Arc::downgrade(&shared),
        });
        if let Ok(mut m) = CONN_LANES.lock() {
            let e = m.entry(conn_id).or_default();
            // A new offer: the viewer echoes again on its READY.
            e.negotiated = 0;
            e.lane = Some(Arc::downgrade(&link));
            if let Ok(mut h) = shared.b30_hooks.lock() {
                *h = e.hooks.clone();
            }
        }
        let fwd_port = fwd.as_ref().map(|(p, _)| *p);
        let public = fwd.map(|(_, host)| host);
        let wan = wan.map(|(server, deliver)| (server, offer.clone(), deliver));
        {
            let (socket, sender, shared) = (socket.clone(), sender.clone(), shared.clone());
            let hooks = hooks.clone();
            std::thread::Builder::new()
                .name("udp-video-host-rx".to_owned())
                .spawn(move || {
                    // b30 (B30-SPEC 1.4): THREAD_PRIORITY_HIGHEST while the loop runs.
                    let _boost = crate::platform::windows_net_priority::lane_thread_boost(
                        "udp-video-host-rx",
                    );
                    // Blocking DNS on this thread, never on the connection's.
                    let wan = wan.map(|(server, offer, deliver)| WanSetup {
                        rendezvous: if public.is_some() {
                            None
                        } else {
                            net::rendezvous_udp(&server, viewer)
                        },
                        public,
                        offer,
                        deliver,
                    });
                    recv_loop(
                        &socket, &sender, &shared, &secret, lane_id, viewer, conn_id, params,
                        wan, hooks,
                    )
                })
                .map_err(|e| format!("spawn: {e}"))?;
        }
        let tx_shared = shared.clone();
        let tx_hooks = hooks.clone();
        let spawned = std::thread::Builder::new()
            .name("udp-video-host-tx".to_owned())
            .spawn(move || {
                let _boost =
                    crate::platform::windows_net_priority::lane_thread_boost("udp-video-host-tx");
                send_loop(
                    &socket, &sender, &tx_shared, job_rx, conn_id, lane_id, params, tx_hooks,
                )
            });
        if let Err(e) = spawned {
            // The receive thread is already running: stop it.
            shared.stop.store(true, Ordering::Relaxed);
            return Err(format!("spawn: {e}"));
        }
        // An internet lane logs its offer line once the NAT query is done.
        if !is_wan {
            log_offer(conn_id, lane_id, &params, SocketAddr::new(local, port), viewer, "");
        }
        Ok((
            Self {
                conn_id,
                lane_id,
                params,
                state: State::Offered,
                offered_at: Instant::now(),
                tap,
                shared,
                job_tx: Some(job_tx),
                hooks,
                kf_reqs: VecDeque::new(),
                repairs: Vec::new(),
                seen_resumes: 0,
                retries: 0,
                dgrams: VecDeque::new(),
                active_at: None,
                live_counted: false,
                wan: is_wan.then_some(viewer),
                fwd: fwd_port,
                link,
                fec_e: FecE::default(),
            },
            (!is_wan).then_some(offer),
        ))
    }

    /// b30: the caps the viewer echoed on this lane's READY (`set_negotiated_caps` for the
    /// connection does the same and also covers its later lanes).
    #[allow(dead_code)] // area 1
    pub fn set_negotiated_caps(&self, caps: u32) {
        set_negotiated_caps(self.conn_id, caps);
        self.shared
            .negotiated
            .store(caps & super::caps::CAP_ALL, Ordering::Relaxed);
    }

    /// b30: the caps the viewer echoed (0: none).
    #[allow(dead_code)] // area 1
    pub fn negotiated_caps(&self) -> u32 {
        self.shared.negotiated.load(Ordering::Relaxed)
    }

    /// b30: the active caps (negotiated AND the profile's letters; 0 on a LAN lane), as last
    /// sent in `Profile`.
    #[allow(dead_code)] // areas 1 and 5
    pub fn active_caps(&self) -> u32 {
        self.shared.active()
    }

    /// b30: the `prof=A|B flags=<letters> caps=<hex>` fields for this lane's log lines.
    #[allow(dead_code)] // areas 1 and 5
    pub fn log_fields(&self) -> String {
        log_fields(self.shared.active())
    }

    /// b30 `h`: a repair now would duplicate the one a hold's end just asked for.
    #[allow(dead_code)] // area 1
    pub fn repair_suppressed(&self) -> bool {
        self.shared.in_resume_grace()
    }

    /// An internet lane (M24).
    pub fn is_wan(&self) -> bool {
        self.wan.is_some()
    }

    /// The pauses before the next offers after a live lane fell back.
    pub fn retry_backoff(&self) -> &'static [Duration] {
        if self.is_wan() {
            &RETRY_BACKOFF_WAN
        } else {
            &RETRY_BACKOFF
        }
    }

    /// Internet lane: the viewer's public lane port (`KindCandidate`). The receive thread
    /// punches toward the viewer's IP at that port until the viewer's HELLO comes in. Err for a
    /// LAN lane or port 0 (the lane must end); ignored for another lane or after the handshake.
    pub fn on_candidate(&mut self, lane_id: u64, port: u32) -> Result<(), String> {
        let Some(viewer) = self.wan else {
            return Err("candidate for a LAN lane".to_owned());
        };
        if lane_id != self.lane_id || self.state != State::Offered || self.fwd.is_some() {
            return Ok(());
        }
        let port = u16::try_from(port)
            .ok()
            .filter(|p| *p != 0)
            .ok_or_else(|| format!("candidate port {port}"))?;
        let to = SocketAddr::new(viewer, port);
        if let Ok(mut p) = self.shared.punch_to.lock() {
            *p = Some(to);
        }
        log::info!(
            "UDPVIDEO host conn={} candidate lane={:016x} viewer={to} after_ms={}",
            self.conn_id,
            self.lane_id,
            self.offer_out_at().elapsed().as_millis()
        );
        Ok(())
    }

    /// When the offer went out: at the start for a LAN lane, after the NAT query for an
    /// internet lane (the start until then). The handshake timeout and `after_ms` count from it.
    fn offer_out_at(&self) -> Instant {
        self.shared
            .offer_sent
            .lock()
            .ok()
            .and_then(|at| *at)
            .unwrap_or(self.offered_at)
    }

    fn handshake_timeout(&self) -> Duration {
        if self.is_wan() {
            HANDSHAKE_TIMEOUT_WAN
        } else {
            HANDSHAKE_TIMEOUT
        }
    }

    pub fn lane_id(&self) -> u64 {
        self.lane_id
    }

    #[cfg(test)]
    pub(crate) fn acks_seen(&self) -> u64 {
        self.shared.acks.load(Ordering::Relaxed)
    }

    pub fn mode(&self) -> Mode {
        self.params.mode
    }

    /// Live and carrying video now.
    pub fn is_live_active(&self) -> bool {
        self.params.mode == Mode::Live && self.state == State::Active
    }

    /// The viewer's READY: start copying (shadow) or carrying (live) frames. Err when it does
    /// not fit this lane.
    pub fn on_ready(&mut self, lane_id: u64) -> Result<(), String> {
        if lane_id != self.lane_id {
            return Err(format!("READY for another lane {lane_id:016x}"));
        }
        if self.state == State::Active {
            return Ok(());
        }
        let peer = self.shared.peer.lock().ok().and_then(|p| *p);
        let Some(peer) = peer else {
            return Err("READY before any HELLO".to_owned());
        };
        let Some(tx) = self.job_tx.take() else {
            return Err("lane already used".to_owned());
        };
        match (self.params.mode, &self.hooks) {
            (Mode::Live, Some(hooks)) => {
                self.tap.activate_live(
                    tx,
                    self.shared.clone(),
                    hooks.clone(),
                    self.lane_id,
                    self.params.rfi,
                );
                LIVE_LANES.fetch_add(1, Ordering::Relaxed);
                self.live_counted = true;
                // The viewer is heard from now on (pings, ACKs); silence counts from here.
                self.shared.heard();
            }
            _ => self
                .tap
                .activate_shadow(tx, self.shared.clone(), self.params.every),
        }
        self.state = State::Active;
        self.active_at = Some(Instant::now());
        log::info!(
            "UDPVIDEO host conn={} active lane={:016x} mode={} peer={} every={} after_ms={}",
            self.conn_id,
            self.lane_id,
            self.params.mode.label(),
            peer,
            self.params.every,
            self.offer_out_at().elapsed().as_millis()
        );
        Ok(())
    }

    /// Called every second: Err(reason) when the lane must end (handshake timeout; live: the
    /// viewer silent for `timeout`, the socket failing, sustained tail losses).
    pub fn check(&mut self) -> Result<(), String> {
        // A forwarded lane whose public host did not resolve: no offer went out.
        if self.state == State::Offered && self.fwd.is_some() {
            if let Some(e) = self.shared.fatal.lock().ok().and_then(|f| f.clone()) {
                return Err(e);
            }
        }
        match self.state {
            State::Offered if self.offer_out_at().elapsed() >= self.handshake_timeout() => {}
            State::Active if self.params.mode == Mode::Live => {
                if let Some(e) = self.shared.fatal.lock().ok().and_then(|f| f.clone()) {
                    return Err(e);
                }
                let now = Instant::now();
                let tails = self.shared.tail_new.swap(0, Ordering::Relaxed);
                if tails > 0 {
                    if let Some(n) = self.count_kf(tails as usize, now) {
                        return Err(self.stop_reason(
                            "idr_budget",
                            &format!(
                                "sustained loss: {n} key frames in {} s (last: tail losses)",
                                IDR_WINDOW.as_secs()
                            ),
                            now,
                        ));
                    }
                }
                if let Some(lane) = self.tap.rfi_lane() {
                    let (ok, fallbacks) = rfi::take_results(lane);
                    self.shared.rfi_ok.fetch_add(ok, Ordering::Relaxed);
                    if fallbacks > 0 {
                        if let Some(n) = self.count_kf(fallbacks as usize, now) {
                            return Err(self.stop_reason(
                                "idr_budget",
                                &format!(
                                    "sustained loss: {n} key frames in {} s (last: RFI fell back to a key frame)",
                                    IDR_WINDOW.as_secs()
                                ),
                                now,
                            ));
                        }
                    }
                }
                if let Some(loss) = self.dgram_loss(now) {
                    if loss > LOSS_STOP {
                        return Err(self.stop_reason(
                            "loss_pct",
                            &format!(
                                "datagram loss above {:.0}% over {} s",
                                LOSS_STOP * 100.0,
                                LOSS_WINDOW.as_secs()
                            ),
                            now,
                        ));
                    }
                }
                // b30 `e`: off again without its letter.
                self.fec_e_check(now);
                if let Some(silent) = self.shared.silent_for() {
                    if silent >= silence_limit(self.shared.active(), self.params.timeout) {
                        return Err(self.stop_reason(
                            "silence",
                            &format!("no datagram from the viewer in {} ms", silent.as_millis()),
                            now,
                        ));
                    }
                }
                return Ok(());
            }
            _ => return Ok(()),
        }
        let hellos = self.shared.hellos.load(Ordering::Relaxed);
        if let (Some(port), 0) = (self.fwd, hellos) {
            return Err(format!(
                "forwarded lane: no HELLO in {} s: check the UDP {port} forward to this PC \
                 (offered={} refused={}): refused=0, nothing reached this PC (router forward, \
                 firewall, or the viewer's network drops UDP); refused>0, datagrams arrived but \
                 failed authentication (the viewer's, or internet noise on the open port)",
                HANDSHAKE_TIMEOUT_WAN.as_secs(),
                self.shared.offered.load(Ordering::Relaxed),
                self.shared.refused.load(Ordering::Relaxed)
            ));
        }
        if let (Some(viewer), 0) = (self.wan, hellos) {
            let candidate = self.shared.punch_to.lock().ok().and_then(|p| *p);
            return Err(format!(
                "internet lane: no HELLO from the viewer {viewer} in {} s (offered={} \
                 candidate={} punches={} refused={}): without a candidate the viewer never got \
                 that far; with punches, a NAT on either side maps or filters per destination \
                 (symmetric NAT, CGNAT) or the path drops UDP",
                HANDSHAKE_TIMEOUT_WAN.as_secs(),
                self.shared.offered.load(Ordering::Relaxed),
                candidate.map_or_else(|| "none".to_owned(), |c| c.to_string()),
                self.shared.punches.load(Ordering::Relaxed),
                self.shared.refused.load(Ordering::Relaxed)
            ));
        }
        if hellos == 0 {
            Err(format!(
                "no HELLO from the viewer in {} s: inbound UDP to this host looks blocked \
                 (installed={}; the installer's \"{} Service\" firewall rule allows the \
                 installed exe on every protocol, so suspect a third-party firewall, a \
                 portable exe without a rule, or a network that drops UDP; refused={})",
                HANDSHAKE_TIMEOUT.as_secs(),
                installed(),
                crate::get_app_name(),
                self.shared.refused.load(Ordering::Relaxed)
            ))
        } else {
            Err(format!(
                "{hellos} HELLO answered but no READY over TCP in {} s \
                 (HELLO_ACK lost on the way back?)",
                self.handshake_timeout().as_secs()
            ))
        }
    }

    /// The viewer's loss report. Ok(Some(repair)): what to ask the capture loop of that display
    /// for. Err: sustained loss, the lane must end.
    pub fn on_feedback(&mut self, f: &UdpVideoFeedback) -> Result<Option<Repair>, String> {
        if f.lane_id != self.lane_id || !self.is_live_active() || !f.request_keyframe {
            return Ok(None);
        }
        self.shared.kf_req.fetch_add(1, Ordering::Relaxed);
        let now = Instant::now();
        // b30 `n`: a frame lost although it was resent counts toward the retransmit latch.
        if self.shared.negotiated.load(Ordering::Relaxed) & CAP_NACK != 0 {
            let display = f.display.clamp(0, u8::MAX as i32) as u8;
            if self
                .shared
                .on_reported_loss(display, f.lost_from, f.lost_to, now)
            {
                log::warn!(
                    "UDPVIDEO host conn={} lane={:016x} nack latched off for {} s: {} lost retransmissions in {} s",
                    self.conn_id,
                    self.lane_id,
                    super::retx::LATCH_OFF.as_secs(),
                    super::retx::LATCH_LOSSES,
                    super::retx::LATCH_WINDOW.as_secs()
                );
            }
        }
        // b30 `h`: while held nothing is sent, so a key frame now would be dropped; the
        // resume's one repair covers this loss. The unrepaired clocks restart after a resume.
        let resumes = self.shared.resumes.load(Ordering::Relaxed);
        if self.held() || resumes != self.seen_resumes {
            self.seen_resumes = resumes;
            self.repairs.clear();
        }
        if self.held() {
            self.shared.b30.repair_merged.fetch_add(1, Ordering::Relaxed);
            return Ok(None);
        }
        // b30 `h`: the hold's end just asked for a repair, which covers this loss.
        if self
            .shared
            .resume_covers(f.display.max(0) as usize, f.lost_from)
        {
            self.shared.b30.repair_merged.fetch_add(1, Ordering::Relaxed);
            return Ok(None);
        }
        // b24: a repeated request for the loss being repaired asks again but is not counted; a
        // request for a later loss means the earlier one was repaired.
        let first = match self.repairs.iter_mut().find(|(d, _, _)| *d == f.display) {
            Some((_, from, at)) if *from == f.lost_from => Some(*at),
            Some(r) => {
                *r = (f.display, f.lost_from, now);
                None
            }
            None => {
                self.repairs.push((f.display, f.lost_from, now));
                None
            }
        };
        let retry = first.is_some();
        if let Some(first) = first {
            self.retries += 1;
            self.shared.retry_dup.fetch_add(1, Ordering::Relaxed);
            if now.saturating_duration_since(first) >= UNREPAIRED_MAX {
                return Err(self.stop_reason(
                    "unrepaired",
                    &format!(
                        "display {} frames {}..={} still lost {} ms after the first request",
                        f.display,
                        f.lost_from,
                        f.lost_to,
                        now.saturating_duration_since(first).as_millis()
                    ),
                    now,
                ));
            }
        }
        let display = f.display.max(0) as usize;
        // b30 `u` (internet lanes): every new loss is noted for its episode; only the first
        // repair of an episode skips `LOSS_KF_SPACING` (and the capture loop's
        // `MIN_KEY_INTERVAL`, `key_refresh::take_episode_skip`).
        let episode_first = !retry
            && self.params.path != PathClass::Lan
            && self.shared.active() & CAP_REPAIR != 0
            && episode_first(display, now);
        // b23 GDR: only a lane with RFI state can route a wave to its viewer.
        let gdr_ok = f.gdr_ok && self.params.rfi;
        if self.params.rfi {
            let lane_display = f.display.clamp(0, u8::MAX as i32) as u8;
            if let Some(from_pts) = self.tap.rfi_loss_gdr(lane_display, f.lost_from, gdr_ok) {
                self.shared.rfi_req.fetch_add(1, Ordering::Relaxed);
                return Ok(Some(Repair::Rfi { display, from_pts }));
            }
            if gdr_ok && self.tap.gdr_ask(lane_display) {
                return Ok(Some(Repair::Wave(display)));
            }
        }
        // b27: a request merged into a waiting one makes no key frame of its own.
        let admit = if episode_first {
            self.admit_episode_kf(display, now)
        } else {
            self.admit_loss_kf(display, now)
        };
        if !retry && admit != KfAdmit::Merged {
            if let Some(n) = self.count_kf(1, now) {
                return Err(self.stop_reason(
                    "idr_budget",
                    &format!(
                        "sustained loss: {n} key frames in {} s (last: request for display {} frames {}..={})",
                        IDR_WINDOW.as_secs(),
                        f.display,
                        f.lost_from,
                        f.lost_to
                    ),
                    now,
                ));
            }
        }
        // b27: a deferred request is asked by the send loop when the spacing has passed.
        if admit != KfAdmit::Now {
            return Ok(None);
        }
        Ok(Some(Repair::KeyFrame(display)))
    }

    /// b27: a loss-driven key frame of `display` on an internet lane waits for
    /// `LOSS_KF_SPACING`; a LAN lane's always goes now.
    fn admit_loss_kf(&self, display: usize, now: Instant) -> KfAdmit {
        if self.params.path == PathClass::Lan {
            return KfAdmit::Now;
        }
        self.shared
            .kf_spacing
            .lock()
            .map_or(KfAdmit::Now, |mut s| s.admit(display, now))
    }

    /// b30 `u`: the first repair of a loss episode goes now, whatever `LOSS_KF_SPACING` says
    /// (a deferred request of that display is served by it).
    fn admit_episode_kf(&self, display: usize, now: Instant) -> KfAdmit {
        if let Ok(mut s) = self.shared.kf_spacing.lock() {
            s.deferred.retain(|d| *d != display);
            s.last = Some(now);
        }
        KfAdmit::Now
    }

    /// b30 `h`: video sends are paused by a hold.
    pub fn held(&self) -> bool {
        self.shared.held.load(Ordering::Relaxed)
    }

    /// b30 `h`: holds that ended on this lane (a generation number).
    pub fn resumes(&self) -> u64 {
        self.shared.resumes.load(Ordering::Relaxed)
    }

    /// b24: the viewer's datagram counters of one feedback batch.
    pub fn on_udp_counts(&mut self, expected: u64, received: u64, now: Instant) {
        if !self.is_live_active() {
            return;
        }
        // b30 `h`: the datagrams lost to an outage the lane held through are reported while
        // held or just after the resume; they are not the lane's loss rate.
        if self.held() || self.shared.in_resume_grace() {
            return;
        }
        self.dgrams
            .push_back((now, expected, received.min(expected)));
        while self
            .dgrams
            .front()
            .is_some_and(|(t, _, _)| now.saturating_duration_since(*t) > LOSS_WINDOW)
        {
            self.dgrams.pop_front();
        }
        self.fec_e_counts(expected, received.min(expected), now);
    }

    /// b30 `e` is in effect for this lane: an internet live lane with parity, the letter in
    /// the profile, and the connection's own adaptive FEC (`udp-video-fec-adaptive=Y`) off.
    fn fec_e_on(&self) -> bool {
        self.params.path != PathClass::Lan
            && self.params.fec_percent > 0
            && wan_flags().fec_adapt
            && !crate::video_feedback::host::fec_adaptive_option()
    }

    /// b30 `e`: one feedback batch's datagram counts; the percentage follows the loss of the
    /// last second, `FecAdapt`'s rule bounded to `FEC_E_MIN..=FEC_E_MAX`.
    fn fec_e_counts(&mut self, expected: u64, received: u64, now: Instant) {
        if !self.fec_e_on() {
            self.fec_e_check(now);
            return;
        }
        let e = &mut self.fec_e;
        e.counts.push_back((now, expected, received));
        while e
            .counts
            .front()
            .is_some_and(|(t, _, _)| now.saturating_duration_since(*t) > FEC_E_WINDOW)
        {
            e.counts.pop_front();
        }
        let (ex, rx) = e
            .counts
            .iter()
            .fold((0u64, 0u64), |(a, b), (_, x, r)| (a + x, b + r));
        if ex == 0 {
            return;
        }
        let loss = ex.saturating_sub(rx) as f64 / ex as f64;
        let start = self.params.fec_percent.clamp(FEC_E_MIN, FEC_E_MAX);
        let adapt = e
            .adapt
            .get_or_insert_with(|| crate::video_feedback::host::FecAdapt::new(start));
        let first = !e.applied;
        let changed = adapt.on_loss(loss, now);
        let percent = adapt.current().clamp(FEC_E_MIN, FEC_E_MAX);
        if first || changed.is_some() {
            e.applied = true;
            let before = self.shared.fec_percent(self.params.fec_percent);
            self.shared.fec_now.store(percent, Ordering::Relaxed);
            if before != percent {
                log::info!(
                    "UDPVIDEO host conn={} fec {percent}% (datagram loss {:.1}% over 1 s, flag e)",
                    self.conn_id,
                    loss * 100.0
                );
            }
        }
    }

    /// b30 `e`: once the letter is gone (or the connection's adapter took over), the lane's
    /// configured percentage again.
    fn fec_e_check(&mut self, _now: Instant) {
        if self.fec_e.applied && !self.fec_e_on() {
            self.fec_e = FecE::default();
            if !crate::video_feedback::host::fec_adaptive_option() {
                self.shared.fec_now.store(FEC_UNSET, Ordering::Relaxed);
            }
        }
    }

    /// b24: datagram loss over `LOSS_WINDOW`, None below `LOSS_MIN_DGRAMS` expected.
    fn dgram_loss(&self, now: Instant) -> Option<f64> {
        let (expected, received) = self
            .dgrams
            .iter()
            .filter(|(t, _, _)| now.saturating_duration_since(*t) <= LOSS_WINDOW)
            .fold((0u64, 0u64), |(e, r), (_, ex, rx)| {
                (e.saturating_add(*ex), r.saturating_add(*rx))
            });
        (expected >= LOSS_MIN_DGRAMS)
            .then(|| expected.saturating_sub(received) as f64 / expected as f64)
    }

    /// b24: a stop reason with the lane's loss state, for the `stop` log line.
    fn stop_reason(&mut self, reason: &str, detail: &str, now: Instant) -> String {
        let idr = self
            .kf_reqs
            .iter()
            .filter(|t| now.saturating_duration_since(**t) <= IDR_WINDOW)
            .count();
        format!(
            "reason={reason} idr_10s={idr} loss_pct={} retries={}: {detail}",
            self.dgram_loss(now)
                .map_or("-".to_owned(), |l| format!("{:.1}", l * 100.0)),
            self.retries
        )
    }

    /// b24: the lane was active for `CLEAN_RUN` when it stopped (call before `shutdown`).
    pub fn ran_clean(&self) -> bool {
        self.active_at
            .is_some_and(|t| t.elapsed() >= CLEAN_RUN)
    }

    /// Live with RFI (M22).
    pub fn rfi(&self) -> bool {
        self.params.rfi
    }

    /// Counts `n` real key frames for losses; Some(count within `IDR_WINDOW`) when that is
    /// above `IDR_MAX`.
    fn count_kf(&mut self, n: usize, now: Instant) -> Option<usize> {
        self.shared.idr_real.fetch_add(n as u64, Ordering::Relaxed);
        for _ in 0..n.min(IDR_MAX + 1) {
            self.kf_reqs.push_back(now);
        }
        while let Some(t) = self.kf_reqs.front() {
            if now.saturating_duration_since(*t) > IDR_WINDOW {
                self.kf_reqs.pop_front();
            } else {
                break;
            }
        }
        (self.kf_reqs.len() > IDR_MAX).then_some(self.kf_reqs.len())
    }

    /// The delay sample for `video_qos` while the lane is live: the TCP probe's own delay plus
    /// the largest queueing excess the ACK round trips showed since the last sample, plus
    /// `LOSS_PENALTY_MS` if the viewer lost frames since; the flag says whether it was added.
    /// None when not live (TCP decides).
    pub fn qos_delay(&self, tcp_ms: u32) -> Option<(u32, bool)> {
        if !self.is_live_active() {
            return None;
        }
        let mut live = self.shared.live.lock().ok()?;
        let excess_ms = std::mem::take(&mut live.excess_max) / 1000;
        let lost = std::mem::take(&mut live.lost) > 0;
        // b23: the connection's fast ABR is live on this lane: it has the ACK excess (as a queue
        // term) and the loss (as a rate); counting them here too would cut twice.
        if self.shared.signal.get().is_some_and(|s| s.fast_live()) {
            return Some((tcp_ms, false));
        }
        Some((
            tcp_ms
                .saturating_add(excess_ms)
                .saturating_add(if lost { LOSS_PENALTY_MS } else { 0 }),
            lost,
        ))
    }

    /// Live: frames the tap dropped on a full queue since the lane started.
    pub fn qdrop_total(&self) -> u64 {
        self.shared.qdrop_live.load(Ordering::Relaxed)
    }

    /// The FEC percentage the lane started with (0: no parity, e.g. a viewer below lane v4).
    pub fn fec_configured(&self) -> u32 {
        self.params.fec_percent
    }

    /// Adaptive FEC (M23): the parity percentage from the next frame on. Refused (false) for a
    /// lane without parity: its viewer may not take parity datagrams at all.
    pub fn set_fec_percent(&self, percent: u32) -> bool {
        if self.params.fec_percent == 0 {
            return false;
        }
        // Harness seam: the adaptive bounds of `LaneTune` (default: the adapter's own, so
        // nothing changes).
        let t = &self.params.tune;
        let mut percent = percent.clamp(t.fec_min.min(t.fec_max), t.fec_max);
        // b30 `e` on an internet lane: the connection's adapter within 10-20 % too.
        if self.params.path != PathClass::Lan && wan_flags().fec_adapt {
            percent = percent.clamp(FEC_E_MIN, FEC_E_MAX);
        }
        self.shared
            .fec_now
            .store(percent.min(fec::MAX_PERCENT), Ordering::Relaxed);
        true
    }

    /// Harness: log windows the send loop has closed so far (every 5 s, `LOG_EVERY`).
    pub fn window_ticks(&self) -> u64 {
        self.shared.win_ticks.load(Ordering::Relaxed)
    }

    /// Ends the lane (the threads stop when it is dropped). Idempotent.
    pub fn shutdown(&mut self, why: &str) -> StopInfo {
        if self.state == State::Stopped {
            return StopInfo::default();
        }
        let active = self.state == State::Active;
        let wan_handshake = self.state == State::Offered && self.is_wan();
        self.state = State::Stopped;
        let mut info = if active {
            self.tap.stop(why)
        } else {
            StopInfo::default()
        };
        info.wan_handshake = wan_handshake;
        if self.live_counted {
            self.live_counted = false;
            LIVE_LANES.fetch_sub(1, Ordering::Relaxed);
        }
        self.shared.stop.store(true, Ordering::Relaxed);
        self.shared.held.store(false, Ordering::Relaxed);
        if let Some(s) = self.shared.signal.get() {
            s.clear_owd();
        }
        if let Ok(mut r) = self.shared.retx.lock() {
            r.ring.clear();
        }
        // b30: `send_input_ack` no longer reaches this lane.
        if let Ok(mut m) = CONN_LANES.lock() {
            let me = Arc::downgrade(&self.link);
            if let Some(e) = m.get_mut(&self.conn_id) {
                if e.lane.as_ref().is_some_and(|w| w.ptr_eq(&me)) {
                    e.lane = None;
                }
            }
        }
        self.job_tx = None;
        info
    }
}

/// b30 `h`: how long the viewer may be silent before the lane stops: `HOLD_MAX` (at least
/// `timeout`) while `CAP_HOLD` is active, else `timeout` (b27).
fn silence_limit(active: u32, timeout: Duration) -> Duration {
    if active & CAP_HOLD != 0 {
        HOLD_MAX.max(timeout)
    } else {
        timeout
    }
}

/// b30 `u`: `key_refresh::first_of_episode` (the capture loop's episode bookkeeping).
#[cfg(windows)]
fn episode_first(display: usize, now: Instant) -> bool {
    crate::server::video_qos::first_of_episode(display, now)
}

/// key_refresh is Windows-only (server.rs), so other hosts never merge a lane key into an episode.
#[cfg(not(windows))]
fn episode_first(_display: usize, _now: Instant) -> bool {
    false
}

/// b30 `h`: the hold state of the receive thread.
#[derive(Default)]
struct Hold {
    /// The silence of the current outage was handled (`d` latch, the hold if active).
    noted: bool,
}

/// b30 `h`: what the receive thread does on a pass.
#[derive(Debug, PartialEq, Eq)]
enum HoldEvent {
    None,
    /// The viewer has been silent for `HOLD_AFTER`; `held`: video sends pause.
    Silent { held: bool },
    /// The viewer was heard again after a hold: ask for exactly one repair.
    Resume,
}

impl Hold {
    /// A pass without a datagram: `silent` since the viewer was last heard.
    fn on_pass(&mut self, shared: &Shared, silent: Option<Duration>) -> HoldEvent {
        if self.noted || silent.map_or(true, |s| s < HOLD_AFTER) {
            return HoldEvent::None;
        }
        self.noted = true;
        let held = shared.active() & CAP_HOLD != 0;
        if held {
            shared.held.store(true, Ordering::Relaxed);
            shared.b30.holds.fetch_add(1, Ordering::Relaxed);
        }
        HoldEvent::Silent { held }
    }

    /// A datagram from the viewer.
    fn on_heard(&mut self, shared: &Shared) -> HoldEvent {
        self.noted = false;
        if shared.held.swap(false, Ordering::Relaxed) {
            // The resume grace starts only with the repair `hold_resume` asks for.
            shared.resumes.fetch_add(1, Ordering::Relaxed);
            HoldEvent::Resume
        } else {
            HoldEvent::None
        }
    }
}

/// b30 `h`: the hold ended; one repair for the displays with frames on the lane (the newest
/// display that got frames, normally the only one), through the loss key frame spacing; the
/// frames left unsettled before the outage raise no tail loss of their own.
fn hold_resume(shared: &Shared, hooks: &LiveHooks, now: Instant) -> Option<usize> {
    let (display, last) = {
        let mut live = shared.live.lock().ok()?;
        let epoch = live.epoch;
        for d in live.displays.iter_mut() {
            d.tail_fixed = d.last_sent;
        }
        live.displays
            .iter()
            .filter(|d| d.newest_epoch == epoch && d.last_sent.is_some())
            .max_by_key(|d| d.newest_at)
            .and_then(|d| Some((d.display as usize, d.last_sent?)))?
    };
    let admit = shared
        .kf_spacing
        .lock()
        .map_or(KfAdmit::Now, |mut s| s.admit(display, now));
    if admit == KfAdmit::Now {
        (hooks.keyframe)(display);
    }
    // The grace covers this display's frames sent before the outage, only when a repair
    // was asked (a deferred one is asked by `KfSpacing::due`).
    if let Ok(mut s) = shared.resume_scope.lock() {
        *s = Some((display, last));
    }
    let ms = shared.clock.elapsed().as_millis() as u64 + 1;
    shared.resumed_ms.store(ms, Ordering::Relaxed);
    Some(display)
}

impl Drop for UdpVideoHost {
    fn drop(&mut self) {
        let state = self.state;
        self.shutdown("lane dropped");
        log::info!(
            "UDPVIDEO host conn={} closed lane={:016x} mode={} state={:?}",
            self.conn_id,
            self.lane_id,
            self.params.mode.label(),
            state
        );
    }
}

fn installed() -> bool {
    #[cfg(windows)]
    {
        crate::platform::is_installed()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// The `UDPVIDEO host ... offer` line; `extra` is appended (an internet lane's NAT fields).
fn log_offer(
    conn_id: i32,
    lane_id: u64,
    params: &Params,
    addr: SocketAddr,
    viewer: IpAddr,
    extra: &str,
) {
    log::info!(
        "UDPVIDEO host conn={conn_id} offer lane={lane_id:016x} mode={} addr={addr} every={} burst={} timeout_ms={} fec={} rfi={} viewer={viewer} installed={}{extra}",
        params.mode.label(),
        params.every,
        params.burst,
        params.timeout.as_millis(),
        params.fec_percent,
        params.rfi,
        installed()
    );
}

/// Internet lane, on the receive thread before its loop: asks the rendezvous server for the
/// socket's public port, puts it in the offer (the local port when there is no answer) and
/// hands the offer to the connection. False when the lane was stopped meanwhile.
#[allow(clippy::too_many_arguments)]
fn wan_offer(
    socket: &UdpSocket,
    shared: &Shared,
    conn_id: i32,
    lane_id: u64,
    viewer: IpAddr,
    params: &Params,
    w: WanSetup,
) -> bool {
    let w = match w {
        WanSetup {
            public: Some(public),
            offer,
            deliver,
            ..
        } => {
            return fwd_offer(
                socket, shared, conn_id, lane_id, viewer, params, &public, offer, deliver,
            )
        }
        w => w,
    };
    let local = socket.local_addr().ok();
    let started = Instant::now();
    let mapped = w
        .rendezvous
        .and_then(|server| net::nat_port(socket, server, net::NAT_QUERY_FOR));
    // Later NAT replies would only count as refused datagrams.
    net::drain(socket);
    if shared.stop.load(Ordering::Relaxed) {
        return false;
    }
    let mut offer = w.offer;
    if let Some(port) = mapped {
        offer.port = port as u32;
    }
    log_offer(
        conn_id,
        lane_id,
        params,
        local.unwrap_or_else(|| SocketAddr::new(net::any_of_family(viewer), 0)),
        viewer,
        &format!(
            " path={} public_port={} mapped={} nat_ms={} rendezvous={}",
            params.path.label(),
            offer.port,
            mapped.is_some(),
            started.elapsed().as_millis(),
            w.rendezvous
                .map_or_else(|| "none".to_owned(), |a| a.to_string())
        ),
    );
    shared.offered.store(true, Ordering::Relaxed);
    if let Ok(mut at) = shared.offer_sent.lock() {
        *at = Some(Instant::now());
    }
    (w.deliver)(offer);
    true
}

/// Forwarded lane, on the receive thread before its loop: resolves the public host, puts its
/// IPv4 address and the fixed port in the offer and hands it to the connection. False when the
/// lane was stopped meanwhile or the name does not resolve to a public IPv4 address (then
/// `fatal` says why and the connection's next `check` ends the lane).
#[allow(clippy::too_many_arguments)]
fn fwd_offer(
    socket: &UdpSocket,
    shared: &Shared,
    conn_id: i32,
    lane_id: u64,
    viewer: IpAddr,
    params: &Params,
    public: &str,
    mut offer: UdpVideoOffer,
    deliver: DeliverOffer,
) -> bool {
    let local = socket
        .local_addr()
        .unwrap_or_else(|_| SocketAddr::new(net::any_of_family(viewer), 0));
    let started = Instant::now();
    let resolved = net::resolve_v4(public);
    if shared.stop.load(Ordering::Relaxed) {
        return false;
    }
    let ip = match resolved.map(net::wan_ip) {
        Some(Ok(ip)) => ip,
        found => {
            let why = format!(
                "forwarded lane: udp-video-public-host \"{public}\" {}",
                match found {
                    Some(Err(e)) => format!("is {e}"),
                    _ => format!("did not resolve to IPv4 in {} ms", net::DNS_FOR.as_millis()),
                }
            );
            if let Ok(mut f) = shared.fatal.lock() {
                *f = Some(why);
            }
            return false;
        }
    };
    offer.ip = net::ip_to_bytes(ip).into();
    offer.port = local.port() as u32;
    log_offer(
        conn_id,
        lane_id,
        params,
        local,
        viewer,
        &format!(
            " path={} forwarded=1 public={} public_host={public} dns_ms={}",
            params.path.label(),
            SocketAddr::new(ip, local.port()),
            started.elapsed().as_millis()
        ),
    );
    shared.offered.store(true, Ordering::Relaxed);
    if let Ok(mut at) = shared.offer_sent.lock() {
        *at = Some(Instant::now());
    }
    deliver(offer);
    true
}

#[allow(clippy::too_many_arguments)]
fn recv_loop(
    socket: &UdpSocket,
    sender: &Mutex<LaneSender>,
    shared: &Shared,
    secret: &[u8; SECRET_LEN],
    lane_id: u64,
    viewer: IpAddr,
    conn_id: i32,
    params: Params,
    wan: Option<WanSetup>,
    hooks: Option<Arc<LiveHooks>>,
) {
    // Live on the LAN: qWAVE AudioVideo marking (DSCP 40, WMM video) once the socket is
    // connected; dropped at the end of this function, while the socket is still open. Never on
    // an internet lane: DSCP is bleached or misread by the providers on the way.
    #[cfg(windows)]
    let mut _qos: Option<crate::platform::windows_qos::UdpQos> = None;
    // b30 (B30-SPEC 1.4): the internet lane's `d` mark and the TOS report; dropped at the end
    // of this function, before the socket (the closures' Arc) goes.
    let mut netprio =
        crate::platform::windows_net_priority::LaneNetPriority::host(socket, params.path, conn_id);
    let clock = shared.clock;
    let is_wan = wan.is_some();
    // b30: the lane features run on internet live lanes only (B30-SPEC 4.1).
    let b30_lane = params.mode == Mode::Live && params.path != PathClass::Lan;
    let mut b30 = RecvB30::default();
    // Forwarded lane: the viewer's address is unknown until its HELLO (a CGNAT may map the UDP
    // flow to another public IP than the TCP one hbbs saw on relay); the lane keys are the only
    // gate.
    let fwd = wan.as_ref().map_or(false, |w| w.public.is_some());
    if let Some(w) = wan {
        if !wan_offer(socket, shared, conn_id, lane_id, viewer, &params, w) {
            return;
        }
    }
    let mut rx = LaneReceiver::new(secret, lane_id, Role::Host, Default::default());
    let mut timeout = net::ReadTimeout::new();
    let mut buf = [0u8; 2048];
    let mut connected = false;
    let mut first_error_logged = false;
    // Internet lane: the next punch, and when this thread last sent anything (keepalive).
    let mut next_punch = Instant::now();
    let mut last_tx = Instant::now();
    let mut keepalive_id = 0u32;
    while !shared.stop.load(Ordering::Relaxed) {
        // b30 (B30-SPEC 4.3): the thread boost follows its option within 1 s.
        crate::platform::windows_net_priority::refresh_lane_thread_boost();
        let punch_to = if is_wan && !connected {
            shared.punch_to.lock().ok().and_then(|p| *p)
        } else {
            None
        };
        let now = Instant::now();
        if let Some(to) = punch_to {
            // A HELLO sealed with the host's keys: it opens this side's NAT mapping and
            // filter toward the viewer's candidate; the viewer ignores it if it gets through.
            if now >= next_punch {
                if seal_send(sender, &Inner::Hello { lane_id }, |d| socket.send_to(d, to)).is_ok()
                {
                    shared.punches.fetch_add(1, Ordering::Relaxed);
                    last_tx = now;
                }
                next_punch = now + PUNCH_EVERY;
            }
        } else if is_wan && connected && now.saturating_duration_since(last_tx) >= WAN_KEEPALIVE {
            keepalive_id = keepalive_id.wrapping_add(1);
            let ping = Inner::Ping {
                id: keepalive_id,
                send_us: clock.now_us(),
            };
            if let Err(e) = seal_send(sender, &ping, |d| socket.send(d)) {
                log::debug!("UDPVIDEO host conn={conn_id} keepalive send: {e}");
            }
            last_tx = now;
        }
        if b30_lane && connected {
            if b30.pass(socket, sender, shared, &mut netprio, conn_id, now) {
                last_tx = now;
            }
        }
        // An internet lane polls at the punch period through its handshake, so the first punch
        // follows the candidate within 20 ms.
        timeout.set(
            socket,
            if is_wan && !connected {
                PUNCH_EVERY
            } else {
                net::RECV_TIMEOUT_IDLE
            },
        );
        let (n, src) = match netprio.recv_from(socket, &mut buf) {
            Ok(v) => v,
            Err(e) if net::is_timeout(&e) => continue,
            Err(e) => {
                if !first_error_logged {
                    first_error_logged = true;
                    log::warn!("UDPVIDEO host conn={conn_id} recv error: {e}");
                }
                std::thread::sleep(Duration::from_millis(10));
                continue;
            }
        };
        if !connected && !fwd && hbb_common::try_into_v4(src).ip() != viewer {
            shared.refused.fetch_add(1, Ordering::Relaxed);
            continue;
        }
        let now = Instant::now();
        let received = rx.on_datagram(&mut buf[..n], now);
        if received.is_ok() && connected {
            shared.heard();
            // b30 `h`: the first datagram after a hold asks for exactly one repair.
            if b30.hold.on_heard(shared) == HoldEvent::Resume {
                let display = hooks.as_ref().and_then(|h| hold_resume(shared, h, now));
                log::info!(
                    "UDPVIDEO host conn={conn_id} lane={lane_id:016x} hold end: viewer heard again, repair display={}",
                    display.map_or("-".to_owned(), |d| d.to_string())
                );
            }
        }
        let reply = match received {
            Ok(Received::Hello { lane_id: l }) if l == lane_id => {
                shared.hellos.fetch_add(1, Ordering::Relaxed);
                if !connected {
                    if let Err(e) = socket.connect(src) {
                        log::warn!("UDPVIDEO host conn={conn_id} connect {src}: {e}");
                        continue;
                    }
                    connected = true;
                    if let Ok(mut p) = shared.peer.lock() {
                        *p = Some(src);
                    }
                    #[cfg(windows)]
                    if params.mode == Mode::Live && params.path == PathClass::Lan {
                        match crate::platform::windows_qos::mark_udp(socket) {
                            Some(Ok(q)) => {
                                _qos = Some(q);
                                log::info!(
                                    "UDPVIDEO host conn={conn_id} qWAVE AudioVideo flow added"
                                );
                            }
                            Some(Err(e)) => {
                                log::warn!("UDPVIDEO host conn={conn_id} qWAVE marking failed: {e}")
                            }
                            None => {}
                        }
                    }
                    log::info!(
                        "UDPVIDEO host conn={conn_id} HELLO from {src} lane={lane_id:016x} at_us={} path={} punches={} {}",
                        clock.now_us(),
                        params.path.label(),
                        shared.punches.load(Ordering::Relaxed),
                        netprio.label()
                    );
                }
                Inner::HelloAck { lane_id }
            }
            // b30 `k`: every authenticated PING gets its PONG, at any rate (the viewer's 20 ms
            // keepalive is 50 per second); nothing here limits them.
            Ok(Received::Ping { id, send_us }) => {
                shared.pings.fetch_add(1, Ordering::Relaxed);
                Inner::Pong {
                    id,
                    echo_us: send_us,
                }
            }
            Ok(Received::Ack(a)) => {
                shared.on_ack(&a, clock.us(now), now);
                continue;
            }
            Ok(other) if b30_lane => {
                b30.on_received(other, shared, conn_id, now);
                continue;
            }
            Ok(_) => continue,
            Err(_) => {
                shared.refused.fetch_add(1, Ordering::Relaxed);
                continue;
            }
        };
        match seal_send(sender, &reply, |d| socket.send(d)) {
            Ok(_) => last_tx = Instant::now(),
            Err(e) => log::debug!("UDPVIDEO host conn={conn_id} reply send: {e}"),
        }
    }
}

/// b30: the receive thread's part of the lane features (internet live lanes only).
#[derive(Default)]
struct RecvB30 {
    hold: Hold,
    /// (prof, active, when) of the last `Profile` sent.
    profile_sent: Option<(u8, u32, Instant)>,
    /// `Repair::req_id`s seen on the lane, newest last (the viewer sends each twice).
    repair_ids: VecDeque<u32>,
    owd: OwdFilter,
}

/// b30: the `Profile` the lane sends now, if one is due: on a change of profile or active set,
/// else once per `PROFILE_EVERY`; never while nothing is negotiated.
fn profile_due(
    last: Option<(u8, u32, Instant)>,
    negotiated: u32,
    prof: u8,
    active: u32,
    now: Instant,
) -> bool {
    if negotiated == 0 {
        return false;
    }
    match last {
        None => true,
        Some((p, a, at)) => {
            p != prof || a != active || now.saturating_duration_since(at) >= PROFILE_EVERY
        }
    }
}

impl RecvB30 {
    /// One receive pass (at least every 100 ms) of a connected internet live lane: the active
    /// caps and their `Profile`, the `d` mark, the silence (hold, `d` latch). True when it sent
    /// a datagram.
    fn pass(
        &mut self,
        socket: &UdpSocket,
        sender: &Mutex<LaneSender>,
        shared: &Shared,
        netprio: &mut crate::platform::windows_net_priority::LaneNetPriority,
        conn_id: i32,
        now: Instant,
    ) -> bool {
        let flags = wan_flags();
        let prof = if wan_profile_b() { PROFILE_B } else { PROFILE_A };
        let negotiated = shared.negotiated.load(Ordering::Relaxed);
        let mut active = negotiated & flags.caps();
        if shared.retx.lock().map_or(false, |r| r.latch.off(now)) {
            active &= !CAP_NACK;
        }
        let before = shared.active.swap(active, Ordering::Relaxed);
        if before != active {
            log::info!(
                "UDPVIDEO host conn={conn_id} lane caps negotiated={negotiated:02x} {}",
                log_fields(active)
            );
        }
        netprio.set_wan_dscp(flags.wan_dscp);
        let silent = shared.silent_for();
        if let HoldEvent::Silent { held } = self.hold.on_pass(shared, silent) {
            let silent = silent.unwrap_or_default();
            netprio.on_silence(now.checked_sub(silent).unwrap_or(now));
            if held {
                log::info!(
                    "UDPVIDEO host conn={conn_id} hold start: viewer silent {} ms, video paused, stop after {} s",
                    silent.as_millis(),
                    HOLD_MAX.as_secs()
                );
            }
        }
        if !profile_due(self.profile_sent, negotiated, prof, active, now) {
            return false;
        }
        self.profile_sent = Some((prof, active, now));
        let p = Inner::Profile(Profile {
            prof,
            active,
            flags: flags.bits(),
        });
        match seal_send(sender, &p, |d| socket.send(d)) {
            Ok(_) => {
                shared.b30.profiles.fetch_add(1, Ordering::Relaxed);
                true
            }
            Err(e) => {
                log::debug!("UDPVIDEO host conn={conn_id} profile send: {e}");
                false
            }
        }
    }

    /// A b30 datagram from the viewer; each type only with its capability negotiated. Lane
    /// repairs and input go to the connection's `LiveHooksB30` (dropped without them).
    fn on_received(&mut self, r: Received, shared: &Shared, conn_id: i32, now: Instant) {
        let negotiated = shared.negotiated.load(Ordering::Relaxed);
        match r {
            Received::Nack(n) if negotiated & CAP_NACK != 0 => {
                shared.b30.nack_rx.fetch_add(1, Ordering::Relaxed);
                // Served only while `n` is active (latched off or out of the profile: counted).
                if shared.active() & CAP_NACK == 0 {
                    return;
                }
                if let Ok(mut q) = shared.nacks.lock() {
                    if q.len() >= NACK_QUEUE {
                        q.pop_front();
                    }
                    q.push_back((n, now));
                }
            }
            Received::Repair(r) if negotiated & CAP_REPAIR != 0 => {
                if self.repair_ids.contains(&r.req_id) {
                    shared.b30.repair_dup.fetch_add(1, Ordering::Relaxed);
                    return;
                }
                if self.repair_ids.len() >= REPAIR_IDS {
                    self.repair_ids.pop_front();
                }
                self.repair_ids.push_back(r.req_id);
                shared.b30.repair_rx.fetch_add(1, Ordering::Relaxed);
                if negotiated & CAP_NACK != 0
                    && shared.on_reported_loss(r.display, r.first_frame, r.last_frame, now)
                {
                    log::warn!(
                        "UDPVIDEO host conn={conn_id} nack latched off for {} s: {} lost retransmissions in {} s",
                        super::retx::LATCH_OFF.as_secs(),
                        super::retx::LATCH_LOSSES,
                        super::retx::LATCH_WINDOW.as_secs()
                    );
                }
                if shared.resume_covers(r.display as usize, r.first_frame) {
                    shared.b30.repair_merged.fetch_add(1, Ordering::Relaxed);
                    return;
                }
                if let Some(h) = shared.b30_hooks() {
                    (h.repair)(r);
                }
            }
            Received::FrameTiming(t) if negotiated & CAP_TIMING != 0 => {
                shared.b30.timing_rx.fetch_add(1, Ordering::Relaxed);
                self.on_timing(&t, shared, now);
            }
            Received::Input {
                first_seq,
                send_us,
                events,
            } if negotiated & CAP_INPUT != 0 => {
                shared.b30.input_rx.fetch_add(1, Ordering::Relaxed);
                if let Some(h) = shared.b30_hooks() {
                    // A closed receiver (the connection is gone) drops the batch.
                    let _ = h.input.send(LaneInputBatch {
                        first_seq,
                        send_us,
                        recv_at: now,
                        events,
                    });
                }
            }
            _ => {}
        }
    }

    /// b30 `o`: transit = viewer `first_rx_us` - host first datagram (lane clocks), its excess
    /// over the 10 s minimum, the assembly spread and the receive rate, into `LaneSignal`.
    fn on_timing(&mut self, t: &FrameTiming, shared: &Shared, now: Instant) {
        let Some(first_tx) = shared.live.lock().ok().and_then(|l| l.first_tx(t.send_us)) else {
            return;
        };
        let transit = t.first_rx_us.wrapping_sub(first_tx);
        let (excess, kbps) = self.owd.on_frame(transit, t.first_rx_us, t.rx_bytes, now);
        if let Some(s) = shared.signal.get() {
            s.set_owd(excess, t.asm_us, kbps, now);
        }
    }
}

/// Seals one datagram and sends it before letting go of the sender, so that the seq order of
/// the two threads' datagrams is their wire order. Returns the bytes sent.
fn seal_send(
    sender: &Mutex<LaneSender>,
    inner: &Inner,
    send: impl FnOnce(&[u8]) -> io::Result<usize>,
) -> Result<usize, String> {
    let mut s = sender
        .lock()
        .map_err(|_| "lane sender lock poisoned".to_owned())?;
    let d = s.seal(inner).map_err(|e| format!("seal: {e:?}"))?;
    send(&d).map_err(|e| e.to_string())
}

#[derive(Default)]
struct Window {
    frames: u64,
    keys: u64,
    dgrams: u64,
    bytes: u64,
    errors: u64,
    first_error: Option<String>,
    send: Samples,
    lag: Samples,
    /// Live: time spent waiting for the pacer per frame.
    paced: Samples,
    /// FEC (M21): frames sent with parity, parity datagrams among `dgrams`, frames too large
    /// for 4 blocks sent without, and the encode time per protected frame.
    fec_frames: u64,
    fec_dgrams: u64,
    fec_off: u64,
    fec_enc: Samples,
    /// b23, WAN pacing: frames, their pacing rate (sum and largest, kbps), the newest reference
    /// (kbps) and the burst.
    wan_frames: u64,
    pace_kbps_sum: f64,
    pace_kbps_max: f64,
    pace_ref_kbps: f64,
    pace_burst: usize,
    /// b24: the viewer's peak delivery rate (kbps), for the log only.
    deliv_peak_kbps: f64,
    /// b30 `n`: fragments resent (type 12) and their bytes; NACKs too late, for frames not
    /// held, fragments asked again, left out by the budget, and NACKs while `n` was off.
    retx_dgrams: u64,
    retx_bytes: u64,
    retx_late: u64,
    retx_missing: u64,
    retx_dup: u64,
    retx_over: u64,
    retx_off: u64,
    /// b30 `f`: capture ticks skipped by the pending-data rule.
    skip_pend: u64,
    /// b30 `h`: frames not sent while held.
    hold_drop: u64,
    /// b30 test hook: data datagrams dropped, and the permille in effect.
    test_drop: u64,
    test_loss: u32,
    /// b30: an internet live lane (the b30 fields of the window line).
    b30_lane: bool,
}

impl Window {
    /// The frame's shards with parity at `percent` (0: none), counted. Parity is encoded lazily
    /// as the shards are taken (each block's after its data shards), so the first datagram does
    /// not wait for it; pass the iterator to `protected` once it is drained.
    /// b30: `small_min` (flag `e` with `n` active): frames under 4 fragments take 1 parity
    /// shard at least (`fec::Protect::new_small_min`); false is exactly `fec::Protect::new`.
    fn protect<'a>(
        &mut self,
        parts: Vec<(super::packet::VideoHeader, &'a [u8])>,
        percent: u32,
        small_min: bool,
    ) -> fec::Protect<'a> {
        let shards = fec::Protect::new_small_min(parts, percent, small_min);
        if shards.blocks() > 0 {
            self.fec_frames += 1;
        } else if percent > 0 {
            self.fec_off += 1;
        }
        shards
    }

    /// Records the encode time of a drained `protect` iterator.
    fn protected(&mut self, shards: &fec::Protect<'_>) {
        if shards.blocks() > 0 {
            self.fec_enc.push_duration(shards.encode_time());
        }
    }
}

/// Live pacing state of the sender thread.
struct Pacing {
    burst: usize,
    /// b25: a LAN lane (`pacing::target_rate_lan`); an internet lane without WAN pacing keeps
    /// the b22 rule.
    lan: bool,
    pacer: Pacer,
    waiter: Waiter,
    /// Frame interval estimate from the jobs' queue times (EWMA).
    interval: Duration,
    last_queued: Option<Instant>,
    /// Bytes sent since `rate_since`, for the bitrate term.
    rate_bytes: u64,
    rate_since: Instant,
    rate_bps: u64,
    /// Datagram send errors in a row.
    errors_in_row: u32,
    /// b23: WAN pacing (`Params::pace_wan` on an internet or forwarded lane): its kmax; None:
    /// the LAN rule.
    wan_kmax: Option<f64>,
    /// b23, WAN: bytes handed to the lane (parity included) by queue time, last second.
    enq: VecDeque<(Instant, u64)>,
    /// b23, WAN: the encoder's bitrate with FEC and the viewer's peak delivery rate, bits per
    /// second, for the next frame (`set_wan_ref`).
    wan_target_bps: f64,
    wan_peak_bps: f64,
    /// b23, WAN: the last frame's rate and reference, bytes per second (log).
    last_rate: f64,
    last_ref: f64,
    /// b23: the last frame's header `send_us` and when its first datagram left (lane clock).
    last_first_tx: Option<(u32, u32)>,
    /// b27, WAN: flag `s` (set per frame by the send loop); off, a P-frame keeps the b23 rule.
    short_spread: bool,
    /// Harness seam: the WAN spreads (`LaneTune`; default: `pacing`'s constants).
    tune: LaneTune,
    /// b30 `o`: when the last frame's first datagram left (the `first_tx` hook).
    last_first_tx_at: Option<Instant>,
    /// b30 `f`: wire bytes of the recent frames (EWMA), for the backlog estimate.
    avg_wire: f64,
    /// b30 test hook: the permille accumulator of `udp-video-test-loss`.
    test_loss_acc: u32,
}

/// b30, per live frame: what the send loop decided for it (all default: b27).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct FrameB30 {
    /// `udp-video-test-loss` permille (internet lanes only).
    test_loss: u32,
    /// `e` with `n` active: frames under 4 fragments take 1 parity shard at least.
    small_min_parity: bool,
    /// `n` active: the frame goes into the retransmit ring.
    retx: bool,
}

impl FrameB30 {
    /// An internet live frame's b30 settings from the profile's flags, the lane's active caps
    /// and the test hook's permille.
    fn of(flags: &WanFlags, active: u32, test_loss: u32) -> Self {
        let nack = active & CAP_NACK != 0;
        Self {
            test_loss,
            small_min_parity: flags.fec_adapt && nack,
            retx: nack,
        }
    }
}

/// b30 `f` (B30-SPEC 1.3): the capture tick is skipped (the frame is reported fetched only
/// after its paced send) when the unsent bytes would take more than two frame intervals at the
/// pacing rate. `rate` in bytes per second (0 or less: unknown, no skip).
fn skip_pend(pend_bytes: f64, rate: f64, interval: Duration) -> bool {
    rate > 0.0 && rate.is_finite() && pend_bytes / rate > 2.0 * interval.as_secs_f64()
}

impl Pacing {
    fn new(burst: usize, path: PathClass) -> Self {
        let now = Instant::now();
        Self {
            burst,
            lan: path == PathClass::Lan,
            pacer: Pacer::new(0.0, burst.max(1) * path.max_datagram(), now),
            waiter: Waiter::new(),
            interval: Duration::from_micros(16_667),
            last_queued: None,
            rate_bytes: 0,
            rate_since: now,
            rate_bps: 0,
            errors_in_row: 0,
            wan_kmax: None,
            enq: VecDeque::new(),
            wan_target_bps: 0.0,
            wan_peak_bps: 0.0,
            last_rate: 0.0,
            last_ref: 0.0,
            last_first_tx: None,
            short_spread: false,
            tune: LaneTune::default(),
            last_first_tx_at: None,
            avg_wire: 0.0,
            test_loss_acc: 0,
        }
    }

    /// b30 `f`: the bytes the sender still has to pace when a frame comes: the frames queued
    /// behind it and the frame itself, each at the recent average.
    fn pend_bytes(&self, queued: u64) -> f64 {
        (queued as f64 + 1.0) * self.avg_wire
    }

    /// b30 test hook: drop this data datagram (`permille` of them, evenly spread).
    fn test_drop(&mut self, permille: u32) -> bool {
        if permille == 0 {
            return false;
        }
        self.test_loss_acc += permille.min(1000);
        if self.test_loss_acc >= 1000 {
            self.test_loss_acc -= 1000;
            return true;
        }
        false
    }

    /// b23: a live lane of `params`: WAN pacing on an internet or forwarded lane with
    /// `pace_wan`.
    fn for_params(params: &Params) -> Self {
        let mut p = Self::new(params.burst, params.path);
        p.tune = params.tune;
        if params.pace_wan && params.path != PathClass::Lan {
            p.wan_kmax = Some(params.pace_kmax);
        }
        p
    }

    /// b23, WAN: the encoder's configured kbps, the FEC percentage the frame goes with, and the
    /// viewer's peak delivery rate (kbps) if fresh.
    fn set_wan_ref(&mut self, target_kbps: u32, fec_percent: u32, peak_kbps: Option<u32>) {
        self.wan_target_bps = target_kbps as f64 * 1000.0 * (100 + fec_percent) as f64 / 100.0;
        self.wan_peak_bps = peak_kbps.map_or(0.0, |k| k as f64 * 1000.0);
    }

    /// b23, WAN: the pacing reference, bits per second: the larger of the encoder's bitrate
    /// with FEC and the bytes queued to the lane over the last second. b24: not the viewer's
    /// peak delivery rate (logged only): it measures how fast a stalled queue was read out, and
    /// with the 1.5 x floor it fed on its own pacing. b26: the peak only caps a non-key frame's
    /// pace (`pacing::target_rate_wan_p`).
    fn wan_ref_bps(&self) -> f64 {
        let out_1s = self.enq.iter().map(|(_, b)| *b).sum::<u64>() as f64 * 8.0;
        self.wan_target_bps.max(out_1s)
    }

    /// Updates the rate for a frame of `bytes` queued at `queued`; b26: `key` for a key frame
    /// (WAN pacing).
    fn on_frame(&mut self, bytes: usize, queued: Instant, now: Instant, key: bool) {
        if let Some(last) = self.last_queued {
            let dt = queued.saturating_duration_since(last);
            if dt > Duration::ZERO {
                let dt = dt.clamp(Duration::from_millis(4), Duration::from_millis(100));
                self.interval = (self.interval * 7 + dt) / 8;
            }
        }
        self.last_queued = Some(queued);
        let span = now.saturating_duration_since(self.rate_since);
        if span >= Duration::from_secs(1) {
            self.rate_bps = (self.rate_bytes as f64 * 8.0 / span.as_secs_f64()) as u64;
            self.rate_bytes = 0;
            self.rate_since = now;
        }
        self.rate_bytes += bytes as u64;
        if let Some(kmax) = self.wan_kmax {
            // Measured at enqueue: while the pacer is backlogged, a rate measured at send would
            // equal the pacing rate and follow itself.
            while self.enq.front().is_some_and(|(t, _)| {
                queued.saturating_duration_since(*t) >= Duration::from_secs(1)
            }) {
                self.enq.pop_front();
            }
            let reference = self.wan_ref_bps();
            self.enq.push_back((queued, bytes as u64));
            if self.burst > 0 {
                // b27: without flag `s` a P-frame is paced as a key frame (b23/b25h: 0.75 x
                // interval, no 8 ms cap, no peak lift).
                let rate = wan_rate(
                    &self.tune,
                    bytes,
                    self.interval,
                    reference,
                    kmax,
                    self.wan_peak_bps,
                    key || !self.short_spread,
                );
                self.last_rate = rate;
                self.last_ref = reference / 8.0;
                self.pacer.set_rate(rate, now);
            }
            return;
        }
        if self.burst > 0 {
            let rate = if self.lan {
                pacing::target_rate_lan(self.rate_bps, bytes, self.interval)
            } else {
                pacing::target_rate(self.rate_bps, bytes, self.interval)
            };
            self.pacer.set_rate(rate, now);
        }
    }
}

/// `pacing::target_rate_wan` with the spreads of `t`: with the default spreads exactly that
/// function; otherwise the same rule with `spread_wan_ms` in place of `MAX_SPREAD_WAN` and
/// `spread_wan_p_ms` in place of `MAX_SPREAD_WAN_P` (harness tuning only).
fn wan_rate(
    t: &LaneTune,
    frame_bytes: usize,
    frame_interval: Duration,
    ref_bps: f64,
    kmax: f64,
    peak_bps: f64,
    key: bool,
) -> f64 {
    if t.spreads_default() {
        return pacing::target_rate_wan(frame_bytes, frame_interval, ref_bps, kmax, peak_bps, key);
    }
    wan_rate_tuned(t, frame_bytes, frame_interval, ref_bps, kmax, peak_bps, key)
}

/// The tuned copy of `pacing::target_rate_wan` (`pacing::target_rate_wan_p` for `!key`).
fn wan_rate_tuned(
    t: &LaneTune,
    frame_bytes: usize,
    frame_interval: Duration,
    ref_bps: f64,
    kmax: f64,
    peak_bps: f64,
    key: bool,
) -> f64 {
    let bytes = frame_bytes as f64;
    let floor = bytes / (t.spread_wan_ms / 1000.0);
    let reference = ref_bps.max(0.0) / 8.0;
    let lo = 1.5 * reference;
    let span = if key {
        frame_interval.as_secs_f64() * 0.75
    } else {
        (frame_interval.as_secs_f64() * 0.5).min(t.spread_wan_p_ms / 1000.0)
    };
    let by_frame = if span > 0.0 {
        bytes / span
    } else {
        f64::INFINITY
    };
    if key {
        let rate = if reference > 0.0 {
            by_frame.clamp(lo, (kmax * reference).max(lo))
        } else {
            by_frame
        };
        return floor.max(rate);
    }
    let peak = peak_bps.max(0.0) / 8.0;
    let hi = match (peak > 0.0, reference > 0.0) {
        (true, true) => (pacing::WAN_PEAK_SHARE * peak).max(kmax * reference),
        (true, false) => pacing::WAN_PEAK_SHARE * peak,
        (false, true) => kmax * reference,
        (false, false) => f64::INFINITY,
    };
    floor.max(by_frame.clamp(lo, hi.max(lo)))
}

#[allow(clippy::too_many_arguments)]
fn send_loop(
    socket: &UdpSocket,
    sender: &Mutex<LaneSender>,
    shared: &Shared,
    jobs: Receiver<Job>,
    conn_id: i32,
    lane_id: u64,
    params: Params,
    hooks: Option<Arc<LiveHooks>>,
) {
    let clock = shared.clock;
    // Shadow: next lane frame id per display, consecutive over the frames actually sent, so a
    // copy the tap dropped is not counted as loss by the viewer. Live ids come from the tap.
    let mut ids: Vec<(u8, u32)> = Vec::new();
    let mut w = Window::default();
    let mut pacing = (params.mode == Mode::Live).then(|| Pacing::for_params(&params));
    // b25: on a LAN lane the frame is reported fetched before its paced send, so the capture
    // loop grabs and encodes the next frame while this one goes out; and the window is wider.
    // b26: every live lane reports it before the send; an internet lane's window follows the
    // ACK round trip.
    // b27: an internet lane reports fetched after the paced send again unless flag `f`.
    let lan = pacing.as_ref().is_some_and(|p| p.lan);
    let wan_live = pacing.is_some() && !lan;
    if let Ok(mut live) = shared.live.lock() {
        live.tune = params.tune;
    }
    if lan {
        if let Ok(mut live) = shared.live.lock() {
            live.lan = true;
        }
    }
    if pacing.is_some() && !lan {
        if let Ok(mut live) = shared.live.lock() {
            live.wan = true;
        }
    }
    if let Some(p) = &pacing {
        log::info!(
            "UDPVIDEO host conn={conn_id} lane={lane_id:016x} pacing burst={} hires_timer={} wan={}",
            p.burst,
            p.waiter.high_resolution(),
            p.wan_kmax
                .map_or_else(|| "off".to_owned(), |k| format!("kmax={k}"))
        );
    }
    let mut last_log = Instant::now();
    loop {
        // b30 (B30-SPEC 4.3): the thread boost follows its option within 1 s.
        crate::platform::windows_net_priority::refresh_lane_thread_boost();
        // A frame held by the window is checked every 5 ms for WINDOW_WAIT_MAX.
        let wait = if pacing.is_some() {
            Duration::from_millis(5)
        } else {
            Duration::from_secs(1)
        };
        match jobs.recv_timeout(wait) {
            Ok(mut job) => match (&mut pacing, job.frame_id) {
                (Some(_), Some(_)) if shared.held.load(Ordering::Relaxed) => {
                    // b30 `h`: video sends pause while the viewer is silent; the frame is
                    // reported fetched (dropped) and the hold's end asks for one repair.
                    take_queued(shared);
                    w.hold_drop += 1;
                    drop(job);
                }
                (Some(p), Some(frame_id)) => {
                    let queued = take_queued(shared);
                    let mut fetched = job.fetched.take();
                    // b27: this frame's A/B flags (internet lanes only).
                    let flags = if wan_live {
                        wan_flags()
                    } else {
                        WanFlags::default()
                    };
                    p.short_spread = flags.short_spread;
                    // b30: the frame's lane features (all off on a LAN lane).
                    let fb30 = if wan_live {
                        FrameB30::of(&flags, shared.active(), test_loss_now())
                    } else {
                        FrameB30::default()
                    };
                    // b30 `f`: the pending-data skip rule (an internet lane with `f` only).
                    let mut early = fetched_before_send(p.lan, flags);
                    if early
                        && !p.lan
                        && skip_pend(p.pend_bytes(queued), p.last_rate, p.interval)
                    {
                        early = false;
                        w.skip_pend += 1;
                    }
                    // Before the first datagram: an ACK for this frame may come back while its
                    // last bursts are still being paced, and must not be clamped below it.
                    if let Ok(mut live) = shared.live.lock() {
                        // b26: the internet window counts the ACK round trip in this interval.
                        live.interval = p.interval;
                        live.flags = flags;
                        let d = live.disp(job.display);
                        if d.last_sent.map_or(true, |s| id_after(frame_id, s)) {
                            d.last_sent = Some(frame_id);
                        }
                        if job.flags & FLAG_KEY != 0 {
                            d.on_key_sent(frame_id);
                        }
                    }
                    // b26: on every live lane (b25: LAN only). b27: LAN, or flag `f`.
                    if early {
                        on_live_sent(shared, job.display, frame_id, job.epoch, fetched.take());
                    }
                    let fec_percent = shared.fec_percent(params.fec_percent);
                    if p.wan_kmax.is_some() {
                        p.set_wan_ref(
                            hooks.as_ref().map_or(0, |h| (h.target_kbps)()),
                            fec_percent,
                            shared
                                .signal
                                .get()
                                .and_then(|s| s.deliv_peak(Instant::now())),
                        );
                    }
                    let sent = send_live(
                        sender,
                        p,
                        &mut w,
                        &job,
                        frame_id,
                        clock,
                        fec_percent,
                        fb30,
                        fb30.retx.then_some(&shared.retx),
                        |d| socket.send(d),
                    );
                    // b27: an internet lane without flag `f`: after the paced send, as b25.
                    if !early {
                        on_live_sent(shared, job.display, frame_id, job.epoch, fetched.take());
                    }
                    if let Some((send_us, first_tx)) = p.last_first_tx.take() {
                        if let Ok(mut live) = shared.live.lock() {
                            live.on_first_tx(send_us, first_tx);
                        }
                    }
                    // b30 `o`: the fast ABR restamps its send log with the first datagram,
                    // only while `o` is active for this viewer (in the profile and echoed).
                    if let Some(at) = p
                        .last_first_tx_at
                        .take()
                        .filter(|_| flags.owd && shared.active() & CAP_TIMING != 0)
                    {
                        if let (Some(h), Some((display, pts))) =
                            (shared.b30_hooks(), job_display_pts(&job.msg))
                        {
                            (h.first_tx)(display, pts, at);
                        }
                    }
                    if let (true, Some(hooks)) = (sent.is_some(), &hooks) {
                        (hooks.sent)(&job.msg, sent.unwrap_or_default());
                    }
                    if p.errors_in_row >= SEND_ERRORS_MAX {
                        if let Ok(mut f) = shared.fatal.lock() {
                            f.get_or_insert_with(|| {
                                format!(
                                    "{} datagram sends failed in a row: {}",
                                    p.errors_in_row,
                                    w.first_error.clone().unwrap_or_default()
                                )
                            });
                        }
                    }
                }
                _ => send_job(
                    sender,
                    &mut ids,
                    &mut w,
                    job,
                    clock,
                    shared.fec_percent(params.fec_percent),
                    |d| socket.send(d),
                ),
            },
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        if shared.stop.load(Ordering::Relaxed) {
            break;
        }
        // b30 `n`: the NACKs the receive thread took, between frames, through the pacer.
        if let (Some(p), true) = (&mut pacing, wan_live) {
            let target = || hooks.as_ref().map_or(0, |h| (h.target_kbps)());
            serve_nacks(shared, sender, p, &mut w, target, |d| socket.send(d));
        }
        if pacing.is_some() {
            expire_window(shared);
            // b30 `h`: no loss-driven key frame while held; the hold's end asks for one.
            let held = shared.held.load(Ordering::Relaxed);
            if let Some(hooks) = hooks.as_ref().filter(|_| !held) {
                if wan_live {
                    wan_tail_and_spacing(shared, hooks, Instant::now());
                } else {
                    for display in tail_losses(shared, Instant::now()) {
                        shared.tail_kf.fetch_add(1, Ordering::Relaxed);
                        shared.tail_new.fetch_add(1, Ordering::Relaxed);
                        (hooks.keyframe)(display as usize);
                    }
                }
            }
        }
        if last_log.elapsed() >= LOG_EVERY {
            w.b30_lane = wan_live;
            log_window(
                conn_id,
                lane_id,
                params.mode,
                shared,
                &mut w,
                last_log.elapsed(),
            );
            last_log = Instant::now();
        }
    }
    if w.frames > 0 {
        w.b30_lane = wan_live;
        log_window(
            conn_id,
            lane_id,
            params.mode,
            shared,
            &mut w,
            last_log.elapsed(),
        );
    }
    // A frame still held by the window is reported fetched as the lane state goes.
    if let Ok(mut live) = shared.live.lock() {
        for d in live.displays.iter_mut() {
            d.pending = None;
        }
    }
}

/// b30 `f`: a live job left the queue; the jobs still queued behind it.
fn take_queued(shared: &Shared) -> u64 {
    // The tap counts a job just after handing it over, so the count may dip below 0 briefly.
    (shared.queued_jobs.fetch_sub(1, Ordering::Relaxed) - 1).max(0) as u64
}

/// b30 `o`: the display and pts of a live video job (the `first_tx` hook's arguments).
fn job_display_pts(msg: &Message) -> Option<(usize, i64)> {
    match &msg.union {
        Some(message::Union::VideoFrame(vf)) => Some((vf.display.max(0) as usize, frame_pts(vf)?)),
        _ => None,
    }
}

/// b30 `n`: resends what the queued NACKs ask for (B30-SPEC 1.3): data fragments only, each
/// at most once, as type 12 with the original header and a new seq, through the pacer; within
/// 10 % of the target per second; only while the frame's age plus the lane's minimum RTT is
/// under `RETX_DEADLINE`. No lock is held across a send.
fn serve_nacks(
    shared: &Shared,
    sender: &Mutex<LaneSender>,
    p: &mut Pacing,
    w: &mut Window,
    target_kbps: impl FnOnce() -> u32,
    mut send: impl FnMut(&[u8]) -> io::Result<usize>,
) {
    let nacks: Vec<(Nack, Instant)> = match shared.nacks.lock() {
        Ok(mut q) if !q.is_empty() => q.drain(..).collect(),
        _ => return,
    };
    if shared.active() & CAP_NACK == 0 {
        w.retx_off += nacks.len() as u64;
        return;
    }
    let target = target_kbps();
    let base_us = shared
        .live
        .lock()
        .ok()
        .and_then(|l| l.baseline())
        .unwrap_or(0);
    let max_age = RETX_DEADLINE.saturating_sub(Duration::from_micros(base_us as u64));
    for (nack, _) in nacks {
        let now = Instant::now();
        let taken = {
            let Ok(mut r) = shared.retx.lock() else {
                return;
            };
            let mut budget = r.budget.available(target, now);
            let t = r.ring.take_within(&nack, now, max_age, &mut budget);
            r.budget.settle(budget);
            t
        };
        w.retx_late += taken.late as u64;
        w.retx_missing += taken.missing as u64;
        w.retx_dup += taken.dup as u64;
        w.retx_over += taken.over_budget as u64;
        let Some(bytes) = taken.bytes else {
            continue;
        };
        for (header, range) in taken.parts {
            if p.burst > 0 {
                let at = Instant::now();
                let delay = p
                    .pacer
                    .schedule(range.len() + super::packet::VIDEO_OVERHEAD, at);
                if delay > Duration::ZERO {
                    p.waiter.wait_until(at + delay);
                }
            }
            let inner = Inner::VideoRetx {
                header,
                payload: &bytes[range],
            };
            match seal_send(sender, &inner, &mut send) {
                Ok(n) => {
                    w.retx_dgrams += 1;
                    w.retx_bytes += n as u64;
                }
                Err(e) => {
                    w.errors += 1;
                    w.first_error.get_or_insert(e);
                }
            }
        }
    }
}

/// A live frame is out: report it fetched now if the window allows, else hold it.
fn on_live_sent(
    shared: &Shared,
    display: u8,
    frame_id: u32,
    epoch: u8,
    fetched: Option<Fetched>,
) {
    let Ok(mut live) = shared.live.lock() else {
        return;
    };
    let (win_frames, _) = live.window();
    let d = live.disp(display);
    d.on_newest_of(frame_id, Instant::now(), epoch);
    let inflight = d.inflight();
    // An older held frame goes now: only the newest waits.
    let older = d.pending.take();
    if inflight > win_frames {
        if fetched.is_some() {
            if let Some(s) = shared.signal.get() {
                s.set_win_hold(Instant::now());
            }
        }
        d.pending = fetched.map(|f| (f, Instant::now()));
    } else {
        drop(fetched);
    }
    live.inflight_max = live.inflight_max.max(inflight);
    if let Some((f, since)) = older {
        live.on_win_release(since.elapsed());
        drop(f);
    }
}

/// Displays with a tail loss: the newest frame went out `TAIL_LOSS_AFTER` (plus the ACK round
/// trip baseline) ago, nothing newer followed, and the viewer has not settled it. Each newest id
/// is reported once; the key frame that repairs it is a newer id.
fn tail_losses(shared: &Shared, now: Instant) -> Vec<u8> {
    let Ok(mut live) = shared.live.lock() else {
        return Vec::new();
    };
    let after = TAIL_LOSS_AFTER + Duration::from_micros(live.baseline().unwrap_or(0) as u64);
    let epoch = live.epoch;
    let mut out = Vec::new();
    for d in live.displays.iter_mut() {
        if d.newest_epoch != epoch {
            // Its newest frame is from before a SwitchDisplay: the display may be one the
            // connection left, and a display it still receives has newer frames coming.
            continue;
        }
        let (Some(newest), Some(at)) = (d.last_sent, d.newest_at) else {
            continue;
        };
        let unsettled = d.settled.map_or(true, |s| id_after(newest, s));
        if unsettled && d.tail_fixed != Some(newest) && now.saturating_duration_since(at) >= after
        {
            d.tail_fixed = Some(newest);
            out.push(d.display);
        }
    }
    out
}

/// b27, internet live lanes: the tail losses (`tail_losses_wan`, or `tail_losses` with flag
/// `t`) and the key frames they ask for, at least `LOSS_KF_SPACING` apart with the viewer's
/// requests; then the requests that waited for the spacing.
fn wan_tail_and_spacing(shared: &Shared, hooks: &LiveHooks, now: Instant) {
    let tails: Vec<(u8, bool)> = if wan_flags().old_tail {
        tail_losses(shared, now)
            .into_iter()
            .map(|d| (d, true))
            .collect()
    } else {
        tail_losses_wan(shared, now, shared.silent_for())
    };
    for (display, counts) in tails {
        shared.tail_kf.fetch_add(1, Ordering::Relaxed);
        let admit = shared
            .kf_spacing
            .lock()
            .map_or(KfAdmit::Now, |mut s| s.admit(display as usize, now));
        // `tail_new` counts toward `IDR_MAX`: one per stall, none for a merged request.
        if counts && admit != KfAdmit::Merged {
            shared.tail_new.fetch_add(1, Ordering::Relaxed);
        }
        if admit == KfAdmit::Now {
            (hooks.keyframe)(display as usize);
        }
    }
    let due = shared
        .kf_spacing
        .lock()
        .map_or_else(|_| Vec::new(), |mut s| s.due(now));
    for display in due {
        (hooks.keyframe)(display);
    }
}

/// b27, internet live lanes without flag `t`: as `tail_losses`, with the threshold
/// `tail_after_b27`; none while the viewer has sent nothing since the newest frame left
/// (`silent`: `Shared::silent_for`); and no re-arm on the display's own repair: after a tail
/// loss the display waits until a frame at or after the next key frame is settled, re-armed
/// only `UNREPAIRED_MAX` after the last ask. The flag is true for the first tail loss of a
/// stall only (it counts toward `IDR_MAX`).
fn tail_losses_wan(shared: &Shared, now: Instant, silent: Option<Duration>) -> Vec<(u8, bool)> {
    let Ok(mut live) = shared.live.lock() else {
        return Vec::new();
    };
    let after = tail_after_b27(live.baseline(), live.rtt_p95_us);
    let epoch = live.epoch;
    let mut out = Vec::new();
    for d in live.displays.iter_mut() {
        if let (Some(TailRepair { key: Some(key), .. }), Some(s)) = (d.tail_repair, d.settled) {
            if s == key || id_after(s, key) {
                d.tail_repair = None;
            }
        }
        if d.newest_epoch != epoch {
            continue;
        }
        let (Some(newest), Some(at)) = (d.last_sent, d.newest_at) else {
            continue;
        };
        let unsettled = d.settled.map_or(true, |s| id_after(newest, s));
        let age = now.saturating_duration_since(at);
        if !unsettled || d.tail_fixed == Some(newest) || age < after {
            continue;
        }
        // Nothing heard since the newest frame left: the viewer's uplink stalls, not our frame.
        if silent.map_or(true, |s| s >= age) {
            continue;
        }
        let counts = match d.tail_repair {
            None => true,
            Some(r) if now.saturating_duration_since(r.at) >= UNREPAIRED_MAX => false,
            Some(_) => continue,
        };
        d.tail_repair = Some(TailRepair {
            key: d.tail_repair.and_then(|r| r.key),
            at: now,
        });
        d.tail_fixed = Some(newest);
        out.push((d.display, counts));
    }
    out
}

/// Releases frames the window held longer than `WINDOW_WAIT_MAX`.
fn expire_window(shared: &Shared) {
    let Ok(mut live) = shared.live.lock() else {
        return;
    };
    let (_, wait_max) = live.window();
    let mut expired = Vec::new();
    for d in live.displays.iter_mut() {
        if d.pending
            .as_ref()
            .map_or(false, |(_, since)| since.elapsed() >= wait_max)
        {
            expired.extend(d.pending.take());
        }
    }
    for (f, since) in expired {
        live.win_timeouts += 1;
        live.on_win_release(since.elapsed());
        drop(f);
    }
}

/// Seals and sends one live frame in paced bursts, with parity at `fec_percent` (0: none).
/// Returns the send time (first datagram to last, pacing included) if the frame got to the
/// socket.
/// b30: `b30` default (every flag off) sends exactly what b27 sent; `retx` (flag `n` active)
/// keeps the frame for retransmission after its send.
#[allow(clippy::too_many_arguments)]
fn send_live(
    sender: &Mutex<LaneSender>,
    p: &mut Pacing,
    w: &mut Window,
    job: &Job,
    frame_id: u32,
    clock: LaneClock,
    fec_percent: u32,
    b30: FrameB30,
    retx: Option<&Mutex<Retx>>,
    mut send: impl FnMut(&[u8]) -> io::Result<usize>,
) -> Option<Duration> {
    let begin = Instant::now();
    w.lag
        .push_duration(begin.saturating_duration_since(job.queued));
    let bytes = match job.msg.write_to_bytes() {
        Ok(b) => b,
        Err(e) => {
            w.errors += 1;
            w.first_error
                .get_or_insert_with(|| format!("serialize: {e}"));
            return None;
        }
    };
    let meta = FrameMeta {
        frame_id,
        display: job.display,
        epoch: job.epoch,
        flags: job.flags,
        send_us: clock.now_us(),
    };
    let payload = sender.lock().map_or(PATH, |s| s.path()).max_fragment_payload();
    let parts = match fragment(&bytes, meta, payload) {
        Ok(p) => p,
        Err(e) => {
            w.errors += 1;
            w.first_error
                .get_or_insert_with(|| format!("fragment: {e:?}"));
            return None;
        }
    };
    let mut shards = w.protect(parts, fec_percent, b30.small_min_parity);
    // The pacer spreads the whole frame, parity included, within half a frame interval.
    let wire = shards.wire_len();
    p.on_frame(wire, job.queued, begin, job.flags & FLAG_KEY != 0);
    // b30 `f`: the backlog estimate of `skip_pend`.
    p.avg_wire = if p.avg_wire > 0.0 {
        (p.avg_wire * 7.0 + wire as f64) / 8.0
    } else {
        wire as f64
    };
    w.test_loss = b30.test_loss;
    // Unpaced: one datagram at a time, so no parity is encoded ahead of the data before it.
    let burst = if p.burst == 0 { 1 } else { p.burst };
    let mut paced = Duration::ZERO;
    let mut any_sent = false;
    let mut first_tx = None;
    let mut first_at = None;
    let mut chunk: Vec<Shard> = Vec::with_capacity(burst);
    loop {
        chunk.clear();
        chunk.extend(shards.by_ref().take(burst));
        if chunk.is_empty() {
            break;
        }
        if p.burst > 0 {
            let chunk_bytes = chunk
                .iter()
                .map(|s| s.payload_len() + super::packet::VIDEO_OVERHEAD)
                .sum();
            let now = Instant::now();
            let delay = p.pacer.schedule(chunk_bytes, now);
            if delay > Duration::ZERO {
                p.waiter.wait_until(now + delay);
                paced += delay;
            }
        }
        for shard in &chunk {
            first_tx.get_or_insert_with(|| clock.now_us());
            first_at.get_or_insert_with(Instant::now);
            // b30 test hook: a data datagram sealed (its seq used) but not sent.
            if !shard.is_parity() && p.test_drop(b30.test_loss) {
                if seal_send(sender, &shard.inner(), |d| Ok(d.len())).is_ok() {
                    w.test_drop += 1;
                }
                continue;
            }
            match seal_send(sender, &shard.inner(), &mut send) {
                Ok(n) => {
                    w.dgrams += 1;
                    w.fec_dgrams += shard.is_parity() as u64;
                    w.bytes += n as u64;
                    p.errors_in_row = 0;
                    any_sent = true;
                }
                Err(e) => {
                    w.errors += 1;
                    p.errors_in_row += 1;
                    w.first_error.get_or_insert(e);
                }
            }
        }
    }
    w.protected(&shards);
    w.frames += 1;
    if job.flags & FLAG_KEY != 0 {
        w.keys += 1;
    }
    let took = begin.elapsed();
    w.send.push_duration(took);
    w.paced.push_duration(paced);
    if let Some(first_tx) = first_tx.filter(|_| any_sent) {
        p.last_first_tx = Some((meta.send_us, first_tx));
        p.last_first_tx_at = first_at;
    }
    // b30 `n`: the frame's data fragments as sent, for a NACK (never inside `live`).
    if let Some(retx) = retx {
        let headers = shards.data_headers();
        let bytes: Arc<[u8]> = Arc::from(&bytes[..]);
        if let Ok(mut r) = retx.lock() {
            r.ring
                .store(job.display, frame_id, headers, bytes, Instant::now());
        }
    }
    if p.wan_kmax.is_some() {
        w.wan_frames += 1;
        w.pace_kbps_sum += p.last_rate * 8.0 / 1000.0;
        w.pace_kbps_max = w.pace_kbps_max.max(p.last_rate * 8.0 / 1000.0);
        w.pace_ref_kbps = p.last_ref * 8.0 / 1000.0;
        w.pace_burst = p.burst;
        w.deliv_peak_kbps = p.wan_peak_bps / 1000.0;
    }
    any_sent.then_some(took)
}

#[allow(clippy::too_many_arguments)]
fn send_job(
    sender: &Mutex<LaneSender>,
    ids: &mut Vec<(u8, u32)>,
    w: &mut Window,
    job: Job,
    clock: LaneClock,
    fec_percent: u32,
    mut send: impl FnMut(&[u8]) -> io::Result<usize>,
) {
    let begin = Instant::now();
    w.lag
        .push_duration(begin.saturating_duration_since(job.queued));
    let bytes = match job.msg.write_to_bytes() {
        Ok(b) => b,
        Err(e) => {
            w.errors += 1;
            w.first_error
                .get_or_insert_with(|| format!("serialize: {e}"));
            return;
        }
    };
    let id = match ids.iter_mut().find(|(d, _)| *d == job.display) {
        Some((_, next)) => {
            let id = *next;
            *next = next.wrapping_add(1);
            id
        }
        None => {
            ids.push((job.display, 1));
            0
        }
    };
    // Stamped after serialization, right before the first datagram is sealed and sent: the
    // viewer measures one-way delay from here to its first fragment's arrival.
    let meta = FrameMeta {
        frame_id: id,
        display: job.display,
        epoch: job.epoch,
        flags: job.flags,
        send_us: clock.now_us(),
    };
    let payload = sender.lock().map_or(PATH, |s| s.path()).max_fragment_payload();
    let parts = match fragment(&bytes, meta, payload) {
        Ok(p) => p,
        Err(e) => {
            w.errors += 1;
            w.first_error
                .get_or_insert_with(|| format!("fragment: {e:?}"));
            return;
        }
    };
    let mut shards = w.protect(parts, fec_percent, false);
    for shard in shards.by_ref() {
        match seal_send(sender, &shard.inner(), &mut send) {
            Ok(n) => {
                w.dgrams += 1;
                w.fec_dgrams += shard.is_parity() as u64;
                w.bytes += n as u64;
            }
            Err(e) => {
                w.errors += 1;
                w.first_error.get_or_insert(e);
            }
        }
    }
    w.protected(&shards);
    w.frames += 1;
    if job.flags & FLAG_KEY != 0 {
        w.keys += 1;
    }
    w.send.push_duration(begin.elapsed());
}

fn log_window(
    conn_id: i32,
    lane_id: u64,
    mode: Mode,
    shared: &Shared,
    w: &mut Window,
    span: Duration,
) {
    let take = |c: &AtomicU64| c.swap(0, Ordering::Relaxed);
    shared.win_ticks.fetch_add(1, Ordering::Relaxed);
    let live = if mode == Mode::Live {
        match shared.live.lock() {
            Ok(mut guard) => {
                let l = &mut *guard;
                let base = l.baseline();
                let s = format!(
                    " paced_ms={} win_wait_ms={} win_to={} inflight_max={} acks={} ack_rtt_ms={} base_ms={} vlost={} kf_req={} tail_kf={} rfi_req={} rp={} idr_real={} rfi_ok={} retry_dup={}",
                    w.paced.ms3(),
                    l.win_wait.ms3(),
                    l.win_timeouts,
                    l.inflight_max,
                    take(&shared.acks),
                    l.rtt.ms3(),
                    base.map_or("-".to_owned(), |b| format!("{:.1}", b as f64 / 1000.0)),
                    l.lost_win,
                    take(&shared.kf_req),
                    take(&shared.tail_kf),
                    take(&shared.rfi_req),
                    take(&shared.rp),
                    take(&shared.idr_real),
                    take(&shared.rfi_ok),
                    take(&shared.retry_dup),
                );
                l.win_wait = Samples::default();
                l.rtt = Samples::default();
                l.win_timeouts = 0;
                l.inflight_max = 0;
                l.lost_win = 0;
                s
            }
            Err(_) => String::new(),
        }
    } else {
        String::new()
    };
    let fec = if w.fec_frames + w.fec_off > 0 {
        // The adaptive percentage (M23), once it changed the lane's.
        let adapted = match shared.fec_now.load(Ordering::Relaxed) {
            FEC_UNSET => String::new(),
            p => format!(" fec_pct={p}"),
        };
        format!(
            " fec_frames={} fec_dgrams={} fec_off={} fec_ms={}{}",
            w.fec_frames,
            w.fec_dgrams,
            w.fec_off,
            w.fec_enc.ms3(),
            adapted
        )
    } else {
        String::new()
    };
    let pace = if w.wan_frames > 0 {
        format!(
            " pace_kbps={:.0}/{:.0} pace_ref={:.0} spread_ms={} burst={} pace_wait_ms={} deliv_peak={:.0}",
            w.pace_kbps_sum / w.wan_frames as f64,
            w.pace_kbps_max,
            w.pace_ref_kbps,
            w.send.ms3(),
            w.pace_burst,
            w.paced.ms3(),
            w.deliv_peak_kbps
        )
    } else {
        String::new()
    };
    // b26: the send window in use, frames (appended last for the existing parsers). Harness:
    // and how long it held the capture loop over this window, ms.
    let win_frames = if mode == Mode::Live {
        shared.live.lock().map_or(String::new(), |mut l| {
            let blocked = std::mem::take(&mut l.win_blocked);
            format!(
                " win_frames={} win_blocked_ms={:.1}",
                l.window().0,
                blocked.as_secs_f64() * 1000.0
            )
        })
    } else {
        String::new()
    };
    // b30, internet live lanes: the test hook (always), then the feature counters that moved.
    let b30 = if mode == Mode::Live && w.b30_lane {
        let c = &shared.b30;
        let mut s = format!(" test_loss={}", test_loss_now());
        let fields: [(&str, u64); 19] = [
            ("test_drop", w.test_drop),
            ("retx", w.retx_dgrams),
            ("retx_kB", w.retx_bytes / 1024),
            ("retx_late", w.retx_late),
            ("retx_dup", w.retx_dup),
            ("retx_over", w.retx_over),
            ("retx_miss", w.retx_missing),
            ("retx_off", w.retx_off),
            ("retx_lost", take(&c.retx_lost)),
            ("nack_rx", take(&c.nack_rx)),
            ("repair_rx", take(&c.repair_rx)),
            ("repair_dup", take(&c.repair_dup)),
            ("repair_merged", take(&c.repair_merged)),
            ("timing_rx", take(&c.timing_rx)),
            ("input_rx", take(&c.input_rx)),
            ("input_acks", take(&c.input_acks)),
            ("holds", take(&c.holds)),
            ("hold_drop", w.hold_drop),
            ("skip_pend", w.skip_pend),
        ];
        for (k, v) in fields {
            if v > 0 {
                s.push_str(&format!(" {k}={v}"));
            }
        }
        let profiles = take(&c.profiles);
        if profiles > 0 {
            s.push_str(&format!(" profiles={profiles}"));
        }
        s
    } else {
        String::new()
    };
    // b27: the tail loss threshold in use and, on an internet lane, the A/B profile (last).
    // b30: as `prof=A|B flags=<letters> caps=<hex>` (B30-SPEC 1.1).
    let b27 = if mode == Mode::Live {
        let prof = log_fields(shared.active());
        shared.live.lock().map_or(String::new(), |l| {
            format!(
                " tail_thr_ms={}{}",
                l.tail_after().as_millis(),
                if l.wan {
                    format!(" {prof}")
                } else {
                    String::new()
                }
            )
        })
    } else {
        String::new()
    };
    // Live is a transport, not a probe: its window lines only with enable-latency-log=Y (a
    // window with a send error is always logged). Shadow exists only to measure.
    let quiet = mode == Mode::Live
        && w.first_error.is_none()
        && super::opt::get(base::config::keys::OPTION_ENABLE_LATENCY_LOG) != "Y";
    let line = format!(
        "UDPVIDEO host conn={} lane={:016x} mode={} win_s={:.1} frames={} keys={} skipped={} qdrop={} dgrams={} kB={} send_ms={} lag_ms={} err={} pings={} refused={}{}{}{}{}{}{}{}{}",
        conn_id,
        lane_id,
        mode.label(),
        span.as_secs_f64(),
        w.frames,
        w.keys,
        take(&shared.skipped),
        take(&shared.qdrop),
        w.dgrams,
        w.bytes / 1024,
        w.send.ms3(),
        w.lag.ms3(),
        w.errors,
        take(&shared.pings),
        take(&shared.refused),
        fec,
        live,
        pace,
        b30,
        w.first_error
            .as_ref()
            .map(|e| format!(" first_err=\"{e}\""))
            .unwrap_or_default(),
        win_frames,
        b27,
        // Harness: `latency-run-tag`, after `prof=`.
        super::opt::run_tag_field()
    );
    if !quiet {
        log::info!("{line}");
    }
    *w = Window::default();
}

#[cfg(test)]
pub(crate) mod latency_tests {
    use super::*;
    use base::message_proto::{EncodedVideoFrame, EncodedVideoFrames, SwitchDisplay};

    pub(crate) fn video(display: i32, pts: i64, key: bool) -> Arc<Message> {
        let mut frames = EncodedVideoFrames::new();
        frames.frames.push(EncodedVideoFrame {
            data: vec![0x42; 3000 + pts as usize].into(),
            key,
            pts,
            ..Default::default()
        });
        let mut vf = VideoFrame::new();
        vf.set_h265s(frames);
        vf.display = display;
        let mut msg = Message::new();
        msg.set_video_frame(vf);
        Arc::new(msg)
    }

    pub(crate) fn switch_display() -> Arc<Message> {
        let mut sd = Misc::new();
        sd.set_switch_display(SwitchDisplay::new());
        let mut m = Message::new();
        m.set_misc(sd);
        Arc::new(m)
    }

    /// Live hooks that count fetched reports per display.
    pub(crate) fn counting_hooks() -> (Arc<LiveHooks>, Arc<Mutex<Vec<usize>>>) {
        let fetched = Arc::new(Mutex::new(Vec::new()));
        let f2 = fetched.clone();
        let hooks = Arc::new(LiveHooks {
            fetched: Box::new(move |d, _| f2.lock().unwrap().push(d)),
            sent: Box::new(|_, _| {}),
            keyframe: Box::new(|_| {}),
            target_kbps: Box::new(|| 0),
            signal: Default::default(),
        });
        (hooks, fetched)
    }

    fn control_of(m: &Message) -> &UdpVideoControl {
        match &m.union {
            Some(message::Union::Misc(misc)) => match &misc.union {
                Some(misc::Union::UdpVideoControl(c)) => c,
                _ => panic!("not a lane control"),
            },
            _ => panic!("not a misc"),
        }
    }

    fn gate(local: &str, peer: &str) -> Gate {
        Gate {
            direct_tcp: true,
            direct_any: true,
            relay: false,
            secured: true,
            local: local.parse().unwrap(),
            peer: peer.parse().unwrap(),
        }
    }

    /// Internet lane gate (M24): any direct path (KCP too), encrypted, a viewer address off the
    /// LAN; the host's own address does not matter (KCP streams report an unspecified one).
    #[test]
    fn latency_wan_gate_rules() {
        let kcp = Gate {
            direct_tcp: false,
            ..gate("0.0.0.0:0", "81.2.3.4:40000")
        };
        assert_eq!(wan_gate(&kcp), Ok("81.2.3.4".parse().unwrap()));
        assert_eq!(
            wan_gate(&gate("[::]:0", "[::ffff:81.2.3.4]:1")),
            Ok("81.2.3.4".parse().unwrap())
        );
        assert_eq!(
            wan_gate(&gate("[::]:0", "[2001:db8::7]:1")),
            Ok("2001:db8::7".parse().unwrap())
        );
        assert!(wan_gate(&Gate {
            direct_any: false,
            ..kcp
        })
        .is_err());
        assert!(wan_gate(&Gate {
            secured: false,
            ..kcp
        })
        .is_err());
        // A LAN peer belongs to the LAN gate; loopback and link-local never get a lane.
        assert!(wan_gate(&gate("192.168.1.5:1", "192.168.1.9:1")).is_err());
        assert!(wan_gate(&gate("127.0.0.1:1", "127.0.0.1:2")).is_err());
        assert!(wan_gate(&gate("[fe80::1]:1", "[fe80::2]:1")).is_err());
        assert_eq!(
            Params::from_options(Mode::Live, "", "", "", "").path,
            PathClass::Lan
        );
    }

    /// The internet lane's handshake over loopback: the offer comes through `deliver` with
    /// `wan` set, no host address and the WAN datagram budget; the viewer's candidate starts the
    /// punch (HELLOs from the host's keys arrive at the candidate) until its own HELLO came;
    /// then HELLO_ACK, and the lane goes live on READY. A candidate for a LAN lane is refused.
    #[test]
    fn latency_wan_offer_candidate_and_punch() {
        let lo: IpAddr = "127.0.0.1".parse().unwrap();
        let tap = Arc::new(VideoTap::default());
        let (hooks, _) = counting_hooks();
        let (offer_tx, offer_rx) = mpsc::channel();
        let params = Params::from_options(Mode::Live, "", "", "", "");
        let mut host = UdpVideoHost::start_wan(
            3,
            tap,
            lo,
            params,
            Some(hooks),
            String::new(),
            Box::new(move |o| {
                let _ = offer_tx.send(o);
            }),
        )
        .unwrap();
        assert!(host.is_wan());
        assert_eq!(host.retry_backoff(), &RETRY_BACKOFF_WAN);
        let offer = offer_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(offer.wan);
        assert!(offer.ip.is_empty());
        assert_eq!(offer.max_datagram as usize, PathClass::WanV4.max_datagram());
        assert_ne!(offer.port, 0);
        // The handshake clock and after_ms count from the offer's delivery, not the lane start.
        let sent = host.shared.offer_sent.lock().unwrap().expect("offer time");
        assert!(sent >= host.offered_at);
        assert_eq!(host.offer_out_at(), sent);
        let secret: [u8; SECRET_LEN] = offer.secret.as_ref().try_into().unwrap();
        // The viewer's lane socket; its port is the candidate.
        let viewer = UdpSocket::bind("127.0.0.1:0").unwrap();
        viewer
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        assert!(host.on_candidate(offer.lane_id, 0).is_err());
        host.on_candidate(offer.lane_id, viewer.local_addr().unwrap().port() as u32)
            .unwrap();
        let mut rx = LaneReceiver::new(&secret, offer.lane_id, Role::Viewer, Default::default());
        let mut buf = [0u8; 2048];
        let (n, _) = viewer.recv_from(&mut buf).unwrap();
        let lane_id = offer.lane_id;
        assert!(matches!(
            rx.on_datagram(&mut buf[..n], Instant::now()),
            Ok(Received::Hello { lane_id: l }) if l == lane_id
        ));
        let mut tx = LaneSender::new(&secret, offer.lane_id, Role::Viewer, PathClass::Lan);
        let host_addr = SocketAddr::new(lo, offer.port as u16);
        let hello = tx
            .seal(&Inner::Hello {
                lane_id: offer.lane_id,
            })
            .unwrap();
        viewer.send_to(&hello, host_addr).unwrap();
        let acked = (0..50).any(|_| match viewer.recv_from(&mut buf) {
            Ok((n, _)) => matches!(
                rx.on_datagram(&mut buf[..n], Instant::now()),
                Ok(Received::HelloAck { .. })
            ),
            Err(_) => false,
        });
        assert!(acked, "no HELLO_ACK");
        assert!(host.shared.punches.load(Ordering::Relaxed) >= 1);
        host.on_ready(offer.lane_id).unwrap();
        assert!(host.is_live_active());
        // Live, connected, silent: the keepalive PING comes within WAN_KEEPALIVE (+ timeout).
        let deadline = Instant::now() + WAN_KEEPALIVE + Duration::from_millis(500);
        let mut ping = false;
        while !ping && Instant::now() < deadline {
            if let Ok((n, _)) = viewer.recv_from(&mut buf) {
                ping = matches!(
                    rx.on_datagram(&mut buf[..n], Instant::now()),
                    Ok(Received::Ping { .. })
                );
            }
        }
        assert!(ping, "no keepalive");
        let info = host.shutdown("test");
        // Active (no video went through, so not announced): no handshake failure.
        assert!(!info.wan_handshake);
        let lan = Params::from_options(Mode::Shadow, "", "", "", "");
        let (mut lan_host, lan_offer) =
            UdpVideoHost::start(4, Arc::new(VideoTap::default()), lo, lo, lan, None).unwrap();
        assert!(!lan_offer.wan);
        assert!(!lan_host.is_wan());
        assert_eq!(lan_host.retry_backoff(), &RETRY_BACKOFF);
        assert!(lan_host.on_candidate(lan_offer.lane_id, 5).is_err());
        // A LAN handshake failure is final; an internet one is retried (StopInfo::wan_handshake).
        assert!(!lan_host.shutdown("no HELLO").wan_handshake);
    }

    /// Forwarded lane gate: relay or any direct path, encrypted; never WebRTC.
    #[test]
    fn latency_fwd_gate_rules() {
        let relay = Gate {
            direct_tcp: false,
            direct_any: false,
            relay: true,
            ..gate("192.168.0.128:21118", "192.168.0.149:21117")
        };
        assert_eq!(fwd_gate(&relay), Ok(()));
        assert_eq!(fwd_gate(&gate("0.0.0.0:0", "81.2.3.4:1")), Ok(()));
        assert!(fwd_gate(&Gate {
            secured: false,
            ..relay
        })
        .is_err());
        // WebRTC: neither direct nor relay.
        assert!(fwd_gate(&Gate {
            relay: false,
            ..relay
        })
        .is_err());
    }

    /// The forwarded lane's port: RustDesk's own ports (21119 is LAN discovery) and the
    /// direct-access port are refused with the port to use instead.
    #[test]
    fn latency_fwd_port_refuses_rustdesk_ports() {
        let reserved = reserved_ports("30000");
        assert_eq!(fwd_port("21120", &reserved), Ok(21120));
        assert_eq!(fwd_port(" 21120 ", &reserved_ports("")), Ok(21120));
        let e = fwd_port("21119", &reserved).unwrap_err();
        assert!(
            e.contains("LAN discovery") && e.contains("use 21120"),
            "{e}"
        );
        assert!(fwd_port("21116", &reserved)
            .unwrap_err()
            .contains("rendezvous"));
        assert!(fwd_port("30000", &reserved)
            .unwrap_err()
            .contains("direct-access-port"));
        assert!(fwd_port("80", &reserved)
            .unwrap_err()
            .contains("1024..=65535"));
        assert!(fwd_port("abc", &reserved).is_err());
    }

    /// A forwarded lane binds its fixed port (a held port refuses the lane at once), and a public
    /// host that is no public IPv4 address sends no offer and ends the lane at the next check.
    #[test]
    fn latency_fwd_lane_port_and_public_host() {
        let lo: IpAddr = "127.0.0.1".parse().unwrap();
        let params = Params::from_options(Mode::Shadow, "", "", "", "");
        let held = UdpSocket::bind("0.0.0.0:0").unwrap();
        let port = held.local_addr().unwrap().port();
        let busy = UdpVideoHost::start_fwd(
            6,
            Arc::new(VideoTap::default()),
            lo,
            params,
            None,
            port,
            "81.2.3.4".to_owned(),
            Box::new(|_| {}),
        );
        assert!(matches!(busy, Err(e) if e.contains("in use")));
        drop(held);
        let (offer_tx, offer_rx) = mpsc::channel::<UdpVideoOffer>();
        let mut host = UdpVideoHost::start_fwd(
            7,
            Arc::new(VideoTap::default()),
            lo,
            params,
            None,
            port,
            "127.0.0.1".to_owned(),
            Box::new(move |o| {
                let _ = offer_tx.send(o);
            }),
        )
        .unwrap();
        assert!(host.is_wan());
        assert!(offer_rx.recv_timeout(Duration::from_millis(500)).is_err());
        assert!(matches!(host.check(), Err(e) if e.contains("udp-video-public-host")));
        // No punch toward the session peer for a candidate.
        assert_eq!(host.on_candidate(host.lane_id(), 5), Ok(()));
        assert!(host.shared.punch_to.lock().unwrap().is_none());
        assert!(host.shutdown("test").wan_handshake);
    }

    #[test]
    fn latency_wan_handshake_failure_is_retried() {
        let lo: IpAddr = "127.0.0.1".parse().unwrap();
        let params = Params::from_options(Mode::Shadow, "", "", "", "");
        let mut host = UdpVideoHost::start_wan(
            5,
            Arc::new(VideoTap::default()),
            lo,
            params,
            None,
            String::new(),
            Box::new(|_| {}),
        )
        .unwrap();
        let info = host.shutdown("internet lane: no HELLO");
        assert!(info.wan_handshake && !info.was_live);
        assert_eq!(host.retry_backoff(), &RETRY_BACKOFF_WAN);
        // A second stop says nothing more.
        assert_eq!(host.shutdown("again"), StopInfo::default());
    }

    #[test]
    fn offer_gate_rules() {
        let ok = gate("192.168.1.5:21118", "192.168.1.9:50000");
        assert_eq!(
            offer_gate(&ok),
            Ok((
                "192.168.1.5".parse().unwrap(),
                "192.168.1.9".parse().unwrap()
            ))
        );
        let mapped = gate("[::ffff:10.0.0.2]:21118", "10.0.0.3:1");
        assert_eq!(
            offer_gate(&mapped).map(|v| v.0),
            Ok("10.0.0.2".parse().unwrap())
        );
        assert!(offer_gate(&Gate {
            direct_tcp: false,
            ..ok
        })
        .is_err());
        assert!(offer_gate(&Gate {
            secured: false,
            ..ok
        })
        .is_err());
        assert!(offer_gate(&gate("0.0.0.0:1", "192.168.1.9:1")).is_err());
        assert!(offer_gate(&gate("192.168.1.5:1", "8.8.8.8:1")).is_err());
        assert!(offer_gate(&gate("[fe80::1]:1", "[fe80::2]:1")).is_err());
        assert!(offer_gate(&gate("192.168.1.5:1", "[fd00::2]:1")).is_err());
    }

    #[test]
    fn latency_params_and_mode_options() {
        assert_eq!(mode_from_option("live"), Some(Mode::Live));
        assert_eq!(mode_from_option("shadow"), Some(Mode::Shadow));
        // M19's value keeps meaning shadow: a newer build never goes live without a new opt-in.
        assert_eq!(mode_from_option("Y"), Some(Mode::Shadow));
        assert_eq!(mode_from_option(""), None);
        assert_eq!(mode_from_option("N"), None);
        let p = Params::from_options(Mode::Live, "", "", "", "");
        assert_eq!(
            (p.every, p.burst, p.timeout, p.fec_percent),
            (DEFAULT_SHADOW_EVERY, DEFAULT_BURST, DEFAULT_TIMEOUT, 20)
        );
        let p = Params::from_options(Mode::Live, "5", "0", "300", "0");
        assert_eq!(
            (p.every, p.burst, p.timeout, p.fec_percent),
            (5, 0, Duration::from_millis(300), 0)
        );
        let p = Params::from_options(Mode::Live, "61", "65", "100", "101");
        assert_eq!(
            (p.every, p.burst, p.timeout, p.fec_percent),
            (DEFAULT_SHADOW_EVERY, DEFAULT_BURST, DEFAULT_TIMEOUT, 20)
        );
        assert_eq!(
            Params::from_options(Mode::Live, "", "", "", "35").fec_percent,
            35
        );
    }

    #[test]
    fn tap_every_nth_per_display_and_epoch() {
        let tap = VideoTap::default();
        let (tx, rx) = mpsc::sync_channel(64);
        let shared = Arc::new(Shared::new(LaneClock::new()));
        let now = Instant::now();
        // Inactive: nothing is taken, everything goes to TCP.
        assert!(tap.route(&video(0, 1, true), now).tcp);
        tap.activate_shadow(tx, shared.clone(), 2);
        for pts in 0..6 {
            assert!(tap.route(&video(0, pts, pts == 0), now).tcp);
            assert!(tap.route(&video(1, pts, false), now).tcp);
        }
        assert!(tap.route(&switch_display(), now).tcp);
        tap.route(&video(0, 6, false), now);
        let jobs: Vec<Job> = rx.try_iter().collect();
        let got: Vec<(u8, i64, u8, u8)> = jobs
            .iter()
            .map(|j| {
                let Some(message::Union::VideoFrame(vf)) = &j.msg.union else {
                    panic!("not a video frame")
                };
                let pts = crate::client::latency::frame_pts(vf).unwrap();
                (j.display, pts, j.flags, j.epoch)
            })
            .collect();
        assert_eq!(
            got,
            vec![
                (0, 0, FLAG_SHADOW | FLAG_KEY, 0),
                (1, 0, FLAG_SHADOW, 0),
                (0, 2, FLAG_SHADOW, 0),
                (1, 2, FLAG_SHADOW, 0),
                (0, 4, FLAG_SHADOW, 0),
                (1, 4, FLAG_SHADOW, 0),
                (0, 6, FLAG_SHADOW, 1),
            ]
        );
        assert_eq!(shared.skipped.load(Ordering::Relaxed), 6);
        // A shadow lane leaves no marker behind.
        assert_eq!(tap.stop("test"), StopInfo::default());
        let r = tap.route(&video(0, 8, false), now);
        assert!(r.tcp && r.before.is_empty());
        assert!(rx.try_recv().is_err());
        assert!(!tap.busy.load(Ordering::Relaxed));
    }

    /// Live: the first UDP frame brings the ACTIVE marker (in the video order, on TCP), frames
    /// go to UDP only with ids from 0 per display, SwitchDisplay stays on TCP and bumps the
    /// epoch, and stopping leaves an in-band STOP with the last ids for the next item, which
    /// goes to TCP again.
    #[test]
    fn latency_live_tap_routes_and_markers() {
        let tap = VideoTap::default();
        let (tx, rx) = mpsc::sync_channel(64);
        let shared = Arc::new(Shared::new(LaneClock::new()));
        let (hooks, fetched) = counting_hooks();
        let now = Instant::now();
        tap.activate_live(tx, shared, hooks, 77, false);
        let r = tap.route(&video(0, 0, true), now);
        assert!(!r.tcp);
        assert_eq!(r.before.len(), 1);
        let c = control_of(&r.before[0]);
        assert_eq!(
            (c.kind.enum_value(), c.lane_id, c.epoch),
            (Ok(udp_video_control::Kind::KindActive), 77, 0)
        );
        let r = tap.route(&video(0, 1, false), now);
        assert!(!r.tcp && r.before.is_empty());
        // The SwitchDisplay stays on TCP, right after an EPOCH marker with the new epoch.
        let r = tap.route(&switch_display(), now);
        assert!(r.tcp);
        assert_eq!(r.before.len(), 1);
        let c = control_of(&r.before[0]);
        assert_eq!(
            (c.kind.enum_value(), c.lane_id, c.epoch),
            (Ok(udp_video_control::Kind::KindEpoch), 77, 1)
        );
        assert!(!tap.route(&video(1, 2, true), now).tcp);
        assert!(!tap.route(&video(0, 3, false), now).tcp);
        let jobs: Vec<(u8, Option<u32>, u8, u8)> = rx
            .try_iter()
            .map(|j| (j.display, j.frame_id, j.epoch, j.flags))
            .collect();
        assert_eq!(
            jobs,
            vec![
                (0, Some(0), 0, FLAG_KEY),
                (0, Some(1), 0, 0),
                (1, Some(0), 1, FLAG_KEY),
                (0, Some(2), 1, 0),
            ]
        );
        // The jobs (and their fetched guards) were dropped with the iterator: all reported.
        assert_eq!(fetched.lock().unwrap().len(), 4);
        let info = tap.stop("test stop");
        assert!(info.in_band && info.was_live);
        assert_eq!(info.displays, vec![0, 1]);
        assert!(tap.busy.load(Ordering::Relaxed));
        let r = tap.route(&video(0, 4, true), now);
        assert!(r.tcp);
        assert_eq!(r.before.len(), 1);
        let c = control_of(&r.before[0]);
        assert_eq!(c.kind.enum_value(), Ok(udp_video_control::Kind::KindStop));
        assert!(c.in_band);
        let last: Vec<(i32, u32)> = c
            .last_frames
            .iter()
            .map(|l| (l.display, l.frame_id))
            .collect();
        assert_eq!(last, vec![(0, 2), (1, 0)]);
        assert!(!tap.busy.load(Ordering::Relaxed));
    }

    /// M22: a lane with RFI maps the viewer's lost frame id to its pts, and flags a recovery
    /// frame RECOVERY_POINT only when it references nothing from that frame on; a key frame ends
    /// the wait too, and a lane without RFI never flags one.
    #[test]
    fn latency_live_rfi_recovery_point_per_lane() {
        // Display 7: the registry is shared with the other tests of the binary.
        let tap = VideoTap::default();
        let (tx, rx) = mpsc::sync_channel(64);
        let shared = Arc::new(Shared::new(LaneClock::new()));
        let (hooks, _) = counting_hooks();
        let now = Instant::now();
        tap.activate_live(tx, shared.clone(), hooks, 3, true);
        // Lane ids 0..=4 carry pts 100..=104.
        for pts in 100..=104 {
            assert!(!tap.route(&video(7, pts, pts == 100), now).tcp);
        }
        assert_eq!(tap.rfi_loss(7, 9), None);
        assert_eq!(tap.rfi_loss(7, 3), Some(103));
        // A recovery frame of another lane's later loss (bound 104 > 103) is not ours.
        rfi::register(7, 105, 104);
        tap.route(&video(7, 105, false), now);
        // Ours: references nothing from 103 on; the lane's request, not taken yet, is withdrawn.
        rfi::register(7, 106, 103);
        tap.route(&video(7, 106, false), now);
        assert_eq!(rfi::take_request(7), None);
        // Only once: the wait has ended.
        rfi::register(7, 107, 100);
        tap.route(&video(7, 107, false), now);
        // A new loss ends with a key frame, not with a recovery point registered later.
        assert_eq!(tap.rfi_loss(7, 7), Some(107));
        tap.route(&video(7, 108, true), now);
        rfi::register(7, 109, 107);
        tap.route(&video(7, 109, false), now);
        // Frames before a key frame are forgotten: a loss among them gets a key frame.
        assert_eq!(tap.rfi_loss(7, 7), None);
        assert_eq!(tap.rfi_loss(7, 9), Some(109));
        assert_eq!(rfi::take_request(7), Some(109));
        let flags: Vec<(Option<u32>, u8)> = rx.try_iter().map(|j| (j.frame_id, j.flags)).collect();
        assert_eq!(
            flags,
            vec![
                (Some(0), FLAG_KEY),
                (Some(1), 0),
                (Some(2), 0),
                (Some(3), 0),
                (Some(4), 0),
                (Some(5), 0),
                (Some(6), FLAG_RECOVERY_POINT),
                (Some(7), 0),
                (Some(8), FLAG_KEY),
                (Some(9), 0),
            ]
        );
        assert_eq!(shared.rp.load(Ordering::Relaxed), 1);
        rfi::reset_display(7);

        // Without RFI: no mapping, no flag.
        let tap = VideoTap::default();
        let (tx, rx) = mpsc::sync_channel(64);
        let (hooks, _) = counting_hooks();
        tap.activate_live(tx, Arc::new(Shared::new(LaneClock::new())), hooks, 4, false);
        tap.route(&video(8, 200, true), now);
        assert_eq!(tap.rfi_loss(8, 0), None);
        rfi::register(8, 201, 0);
        tap.route(&video(8, 201, false), now);
        let flags: Vec<u8> = rx.try_iter().map(|j| j.flags).collect();
        assert_eq!(flags, vec![FLAG_KEY, 0]);
        rfi::reset_display(8);
    }

    /// b23 GDR: a viewer that takes waves gets RECOVERY_POINT for a frame that also starts a
    /// wave (an invalidation restarted it), else GDR_START at the next wave start and GDR_CLEAN
    /// at its clean frame; the wave start also ends the invalidation wait.
    #[test]
    fn latency_live_gdr_routing() {
        use super::super::packet::FLAG_GDR_CLEAN;
        let tap = VideoTap::default();
        let (tx, rx) = mpsc::sync_channel(64);
        let shared = Arc::new(Shared::new(LaneClock::new()));
        let (hooks, _) = counting_hooks();
        let now = Instant::now();
        tap.activate_live(tx, shared.clone(), hooks, 6, true);
        let marked = |pts: i64, mark: u32| {
            let mut m = (*video(21, pts, false)).clone();
            if let Some(message::Union::VideoFrame(vf)) = m.union.as_mut() {
                if let Some(video_frame::Union::H265s(f)) = vf.union.as_mut() {
                    f.frames[0].gdr = mark;
                }
            }
            Arc::new(m)
        };
        // Lane ids 0..=4 carry pts 300..=304.
        for pts in 300..=304 {
            tap.route(&video(21, pts, pts == 300), now);
        }
        assert_eq!(tap.rfi_loss_gdr(21, 3, true), Some(303));
        rfi::register(21, 305, 302);
        tap.route(&marked(305, gdr::MARK_START), now);
        tap.route(&marked(306, gdr::MARK_CLEAN), now);
        assert_eq!(rfi::take_request_gdr(21), None);
        // Too late for an invalidation: the wave asked for covers it.
        assert_eq!(tap.rfi_loss_gdr(21, 6, true), Some(306));
        assert_eq!(rfi::take_request_gdr(21), Some((306, true)));
        tap.route(&marked(307, gdr::MARK_START), now);
        tap.route(&marked(308, 0), now);
        tap.route(&marked(309, gdr::MARK_CLEAN), now);
        let flags: Vec<u8> = rx.try_iter().map(|j| j.flags).collect();
        assert_eq!(
            flags,
            vec![
                FLAG_KEY,
                0,
                0,
                0,
                0,
                FLAG_RECOVERY_POINT,
                0,
                FLAG_GDR_START,
                0,
                FLAG_GDR_CLEAN,
            ]
        );
        assert_eq!(shared.rp.load(Ordering::Relaxed), 1);
        rfi::reset_display(21);
    }

    /// Live: a full queue drops the frame, reports it fetched at once and leaves its id unused.
    #[test]
    fn latency_live_full_queue_drops_and_reports_fetched() {
        let tap = VideoTap::default();
        let (tx, rx) = mpsc::sync_channel(1);
        let shared = Arc::new(Shared::new(LaneClock::new()));
        let (hooks, fetched) = counting_hooks();
        tap.activate_live(tx, shared.clone(), hooks, 1, false);
        for pts in 0..3 {
            assert!(!tap.route(&video(2, pts, false), Instant::now()).tcp);
        }
        assert_eq!(shared.qdrop.load(Ordering::Relaxed), 2);
        assert_eq!(*fetched.lock().unwrap(), vec![2, 2]);
        let job = rx.try_recv().unwrap();
        assert_eq!(job.frame_id, Some(0));
        drop(job);
        assert_eq!(fetched.lock().unwrap().len(), 3);
    }

    /// The send window: past WINDOW_FRAMES unsettled frames the newest is held (not fetched)
    /// until an ACK settles enough, or until WINDOW_WAIT_MAX.
    #[test]
    fn latency_live_window_holds_until_ack() {
        let shared = Shared::new(LaneClock::new());
        let (hooks, fetched) = counting_hooks();
        let guard = |d: usize| {
            Some(Fetched {
                hooks: hooks.clone(),
                display: d,
                queued: Instant::now(),
            })
        };
        for id in 0..WINDOW_FRAMES {
            on_live_sent(&shared, 0, id, 0, guard(0));
        }
        assert_eq!(fetched.lock().unwrap().len(), 3);
        // The fourth unsettled frame waits.
        on_live_sent(&shared, 0, 3, 0, guard(0));
        assert_eq!(fetched.lock().unwrap().len(), 3);
        let ack = |settled: u32, lost_total: u32| Ack {
            display: 0,
            settled,
            has_settled: true,
            echo_send_us: 0,
            hold_us: ACK_NO_FRAME,
            lost_total,
        };
        // Settling frame 0 leaves 3 in flight: released.
        shared.on_ack(&ack(0, 1), 0, Instant::now());
        assert_eq!(fetched.lock().unwrap().len(), 4);
        // An ACK can never settle past what was sent.
        shared.on_ack(&ack(100, 1), 0, Instant::now());
        assert_eq!(shared.live.lock().unwrap().displays[0].settled, Some(3));
        // Held again, then released by the timeout.
        for id in 4..8 {
            on_live_sent(&shared, 0, id, 0, guard(0));
        }
        assert_eq!(fetched.lock().unwrap().len(), 7);
        std::thread::sleep(WINDOW_WAIT_MAX + Duration::from_millis(5));
        expire_window(&shared);
        assert_eq!(fetched.lock().unwrap().len(), 8);
        let l = shared.live.lock().unwrap();
        assert_eq!((l.win_timeouts, l.lost, l.inflight_max), (1, 1, 4));
    }

    /// b25: the tight LAN rule only on a LAN lane; an internet lane without WAN pacing keeps the
    /// b22 rule.
    #[test]
    fn latency_b25_lan_rule_only_on_lan() {
        let t0 = Instant::now();
        let t1 = t0 + Duration::from_micros(16_667);
        for (path, lan) in [(PathClass::Lan, true), (PathClass::WanV4, false)] {
            let mut p = Pacing::new(8, path);
            assert_eq!(p.lan, lan);
            p.on_frame(10_000, t0, t0, false);
            p.on_frame(10_000, t1, t1, false);
            let want = if lan {
                pacing::target_rate_lan(p.rate_bps, 10_000, p.interval)
            } else {
                pacing::target_rate(p.rate_bps, 10_000, p.interval)
            };
            let mut q = Pacer::new(want, 8 * path.max_datagram(), t1);
            assert_eq!(p.pacer.schedule(50_000, t1), q.schedule(50_000, t1));
        }
    }

    /// b25: a LAN lane holds only past `WINDOW_FRAMES_LAN` frames, and for at most
    /// `WINDOW_WAIT_MAX_LAN`.
    #[test]
    fn latency_b25_lan_window() {
        let shared = Shared::new(LaneClock::new());
        shared.live.lock().unwrap().lan = true;
        let (hooks, fetched) = counting_hooks();
        let guard = || {
            Some(Fetched {
                hooks: hooks.clone(),
                display: 0,
                queued: Instant::now(),
            })
        };
        for id in 0..WINDOW_FRAMES_LAN {
            on_live_sent(&shared, 0, id, 0, guard());
        }
        assert_eq!(fetched.lock().unwrap().len(), WINDOW_FRAMES_LAN as usize);
        on_live_sent(&shared, 0, WINDOW_FRAMES_LAN, 0, guard());
        assert_eq!(fetched.lock().unwrap().len(), WINDOW_FRAMES_LAN as usize);
        std::thread::sleep(WINDOW_WAIT_MAX_LAN + Duration::from_millis(5));
        expire_window(&shared);
        assert_eq!(fetched.lock().unwrap().len(), WINDOW_FRAMES_LAN as usize + 1);
        assert!(WINDOW_WAIT_MAX_LAN < WINDOW_WAIT_MAX);
    }

    /// The QoS signal: excess over the baseline round trip and a loss penalty, once per sample.
    /// A newest frame the viewer never settles is a tail loss once it is `TAIL_LOSS_AFTER` old,
    /// reported once per newest id; a settled one is not; an older id finishing late (the tap
    /// dropped a newer one meanwhile) never moves the newest back.
    #[test]
    fn latency_live_tail_loss_once_per_newest() {
        let shared = Shared::new(LaneClock::new());
        let t0 = Instant::now();
        {
            let mut live = shared.live.lock().unwrap();
            let d = live.disp(0);
            d.on_newest(4, t0);
            d.settled = Some(3);
            d.on_newest(3, t0);
            assert_eq!(d.last_sent, Some(4));
            let d = live.disp(1);
            d.on_newest(0, t0);
            d.settled = Some(0);
            // Display 2's first frame never arrived: no ACK settles anything.
            live.disp(2).on_newest(0, t0);
        }
        assert!(tail_losses(&shared, t0 + TAIL_LOSS_AFTER / 2).is_empty());
        assert_eq!(tail_losses(&shared, t0 + TAIL_LOSS_AFTER), vec![0, 2]);
        assert!(tail_losses(&shared, t0 + TAIL_LOSS_AFTER * 3).is_empty());
        // The repairing key frame is a newer id: its own tail is watched again.
        shared.live.lock().unwrap().disp(0).on_newest(5, t0);
        assert_eq!(tail_losses(&shared, t0 + TAIL_LOSS_AFTER), vec![0]);
        // A SwitchDisplay: the display left behind raises none; one of the new epoch does.
        {
            let mut live = shared.live.lock().unwrap();
            live.epoch = 1;
            live.disp(0).on_newest(6, t0);
            live.disp(1).on_newest_of(1, t0, 1);
        }
        assert_eq!(tail_losses(&shared, t0 + TAIL_LOSS_AFTER), vec![1]);
    }

    #[test]
    fn latency_live_qos_excess() {
        let mut l = Live::default();
        let t0 = Instant::now();
        l.on_rtt(2_000, t0);
        l.on_rtt(30_000, t0);
        l.on_rtt(5_000, t0);
        assert_eq!(l.baseline(), Some(2_000));
        assert_eq!(l.excess_max, 28_000);
        // The baseline window rotates: the old minimum is kept one more window.
        l.on_rtt(9_000, t0 + BASE_WINDOW);
        assert_eq!(l.baseline(), Some(2_000));
        l.on_rtt(9_000, t0 + BASE_WINDOW * 2);
        assert_eq!(l.baseline(), Some(9_000));
    }

    /// b23: the ACK round trip runs from the frame's first datagram, so the pacer's wait before
    /// it is no queue; the excess goes to the fast ABR's cell; an ACK for a frame not in the
    /// ring takes no sample.
    #[test]
    fn latency_ack_rtt_from_first_datagram() {
        let shared = Shared::new(LaneClock::new());
        let signal = Arc::new(LaneSignal::default());
        let _ = shared.signal.set(signal.clone());
        let ack = |echo: u32| Ack {
            display: 0,
            settled: 0,
            has_settled: false,
            echo_send_us: echo,
            hold_us: 1_000,
            lost_total: 0,
        };
        // Stamped at 0, its first datagram left 20 ms later (pacer debt): RTT 10 ms, not 30.
        shared.live.lock().unwrap().on_first_tx(0, 20_000);
        shared.on_ack(&ack(0), 31_000, Instant::now());
        // The next frame waited 40 ms: RTT 12 ms, an excess of 2 ms over the 10 ms baseline.
        shared.live.lock().unwrap().on_first_tx(16_000, 56_000);
        shared.on_ack(&ack(16_000), 69_000, Instant::now());
        assert_eq!(shared.live.lock().unwrap().baseline(), Some(10_000));
        assert_eq!(signal.rtt_excess().map(|(e, _)| e), Some(2_000));
        shared.on_ack(&ack(99), 200_000, Instant::now());
        assert_eq!(shared.live.lock().unwrap().excess_max, 2_000);
    }

    /// b23: WAN pacing is on for internet lanes only, takes a 4-datagram burst when the option
    /// left it empty, and its reference falls back to the encoder's bitrate without a peak.
    #[test]
    fn latency_wan_pacing_params_and_reference() {
        let p = Params::from_options(Mode::Live, "", "", "", "").with_wan_pacing("", "");
        assert!(p.pace_wan && p.burst_default);
        assert_eq!(p.pace_kmax, DEFAULT_PACE_KMAX);
        assert!(Pacing::for_params(&p).wan_kmax.is_none());
        let wan = p.for_wan(PathClass::WanV4);
        assert_eq!(wan.burst, WAN_BURST);
        assert_eq!(Pacing::for_params(&wan).wan_kmax, Some(DEFAULT_PACE_KMAX));
        // An explicit burst, or WAN pacing off ("N": the b22 rule and burst).
        let p = Params::from_options(Mode::Live, "", "8", "", "").with_wan_pacing("", "3");
        assert_eq!((p.for_wan(PathClass::WanV4).burst, p.pace_kmax), (8, 3.0));
        let off = Params::from_options(Mode::Live, "", "", "", "").with_wan_pacing("N", "");
        let off = off.for_wan(PathClass::WanV4);
        assert_eq!(off.burst, DEFAULT_BURST);
        assert!(Pacing::for_params(&off).wan_kmax.is_none());
        // The reference: the encoder's 6600 kbps with 20 % FEC; b24: the viewer's peak (150 Mbps
        // read out of a stalled queue) does not raise it; queued output above it wins.
        let mut pacing = Pacing::for_params(&wan);
        pacing.set_wan_ref(6600, 20, None);
        assert_eq!(pacing.wan_ref_bps(), 7_920_000.0);
        pacing.set_wan_ref(6600, 20, Some(150_000));
        assert_eq!(pacing.wan_ref_bps(), 7_920_000.0);
        assert_eq!(pacing.wan_peak_bps, 150_000_000.0);
        let t0 = Instant::now();
        // b26: key frames, which keep this rule; a P-frame's cap is 0.5 x the peak
        // (`latency_b26_wan_pacing_key_and_peak`).
        for i in 0..10 {
            pacing.on_frame(150_000, t0 + Duration::from_millis(i * 16), t0, true);
        }
        // 10 x 150 KB queued within the last second.
        assert_eq!(pacing.wan_ref_bps(), 12_000_000.0);
        // The pace of the last frame stays within 1.5..=2.5 x its reference.
        let reference = pacing.last_ref;
        assert!(
            pacing.last_rate >= 1.5 * reference - 1.0
                && pacing.last_rate <= 2.5 * reference + 1.0,
            "{} {}",
            pacing.last_rate,
            reference
        );
    }

    /// b26: on an internet lane a P-frame goes out within 8 ms under the viewer's peak; a key
    /// frame keeps the b23 rule (60 ms floor here), the peak notwithstanding.
    #[test]
    fn latency_b26_wan_pacing_key_and_peak() {
        let wan = Params::from_options(Mode::Live, "", "", "", "")
            .with_wan_pacing("", "")
            .for_wan(PathClass::WanV4);
        let mut p = Pacing::for_params(&wan);
        // b27: the b26 P-frame spread is flag `s` now (`latency_b27_flags_change_window_and_pace`).
        p.short_spread = true;
        // conn=1188: 4804 kbps with 20 % FEC, peak 65 Mbps.
        p.set_wan_ref(4804, 20, Some(65_000));
        let t0 = Instant::now();
        p.on_frame(15_200, t0, t0, false);
        let ms = 15_200.0 / p.last_rate * 1000.0;
        assert!((ms - 8.0).abs() < 0.01, "{ms}");
        let t1 = t0 + Duration::from_micros(16_667);
        p.on_frame(120_000, t1, t1, true);
        let ms = 120_000.0 / p.last_rate * 1000.0;
        assert!((ms - 60.0).abs() < 0.01, "{ms}");
    }

    /// b26: an internet lane's window is clamp(ceil(ACK RTT p95 / interval) + 2, 6, 12) frames
    /// with a 40 ms hold; a LAN lane keeps its b25 window.
    #[test]
    fn latency_b26_wan_window_from_ack_rtt() {
        let iv = Duration::from_micros(16_667);
        assert_eq!(wan_window_frames(None, iv), WINDOW_FRAMES_WAN_MIN);
        assert_eq!(wan_window_frames(Some(100_000), Duration::ZERO), 6);
        assert_eq!(wan_window_frames(Some(34_000), iv), 6);
        assert_eq!(wan_window_frames(Some(100_000), iv), 8);
        assert_eq!(wan_window_frames(Some(160_000), iv), 12);
        assert_eq!(wan_window_frames(Some(400_000), iv), WINDOW_FRAMES_WAN_MAX);
        // The p95 of the recent round trips: 5 spikes in 105 do not count, older ones age out.
        // b27: the b26 window is flag `w` now; without it the window follows the base RTT.
        let t0 = Instant::now();
        let w_flag = WanFlags {
            rtt_window: true,
            ..Default::default()
        };
        let mut l = Live {
            wan: true,
            interval: iv,
            flags: w_flag,
            ..Default::default()
        };
        for _ in 0..100 {
            l.on_rtt(20_000, t0);
        }
        for _ in 0..5 {
            l.on_rtt(300_000, t0);
        }
        assert_eq!(l.rtt_p95_us, Some(20_000));
        for _ in 0..RTT_RECENT {
            l.on_rtt(100_000, t0);
        }
        assert_eq!(l.rtt_p95_us, Some(100_000));
        assert_eq!(l.window(), (8, WINDOW_WAIT_MAX_WAN));
        l.lan = true;
        assert_eq!(l.window(), (WINDOW_FRAMES_LAN, WINDOW_WAIT_MAX_LAN));
        // Held past 8 frames in flight, released after the 40 ms hold.
        let shared = Shared::new(LaneClock::new());
        {
            let mut live = shared.live.lock().unwrap();
            live.wan = true;
            live.interval = iv;
            live.flags = w_flag;
            for _ in 0..20 {
                live.on_rtt(100_000, t0);
            }
        }
        let (hooks, fetched) = counting_hooks();
        let guard = || {
            Some(Fetched {
                hooks: hooks.clone(),
                display: 0,
                queued: Instant::now(),
            })
        };
        for id in 0..8 {
            on_live_sent(&shared, 0, id, 0, guard());
        }
        assert_eq!(fetched.lock().unwrap().len(), 8);
        on_live_sent(&shared, 0, 8, 0, guard());
        assert_eq!(fetched.lock().unwrap().len(), 8);
        std::thread::sleep(WINDOW_WAIT_MAX_WAN + Duration::from_millis(5));
        expire_window(&shared);
        assert_eq!(fetched.lock().unwrap().len(), 9);
        assert_eq!(shared.live.lock().unwrap().win_timeouts, 1);
    }

    /// b27: without flag `w` an internet lane's window is clamp(ceil(base RTT / interval) + 2,
    /// 3, 6) frames with the 100 ms hold; queued round trips do not widen it.
    #[test]
    fn latency_b27_window_from_baseline() {
        let iv = Duration::from_micros(16_667);
        assert_eq!(wan_window_frames_base(Some(17_000), iv), 4);
        assert_eq!(wan_window_frames_base(Some(1_000), iv), 3);
        assert_eq!(wan_window_frames_base(None, iv), 3);
        assert_eq!(wan_window_frames_base(Some(17_000), Duration::ZERO), 3);
        assert_eq!(wan_window_frames_base(Some(200_000), iv), 6);
        let t0 = Instant::now();
        let mut l = Live {
            wan: true,
            interval: iv,
            ..Default::default()
        };
        l.on_rtt(17_000, t0);
        for _ in 0..50 {
            l.on_rtt(100_000, t0);
        }
        assert_eq!(l.window(), (4, WINDOW_WAIT_MAX));
    }

    /// b27: flag `w` brings back the b26 window, `s` the b26 P-frame spread, `f` the early
    /// fetched report; a LAN lane ignores them.
    #[test]
    fn latency_b27_flags_change_window_and_pace() {
        let iv = Duration::from_micros(16_667);
        let t0 = Instant::now();
        let mut l = Live {
            wan: true,
            interval: iv,
            ..Default::default()
        };
        l.on_rtt(17_000, t0);
        for _ in 0..50 {
            l.on_rtt(100_000, t0);
        }
        assert_eq!(l.window(), (4, WINDOW_WAIT_MAX));
        l.flags = WanFlags::parse("w");
        assert_eq!(l.window(), (8, WINDOW_WAIT_MAX_WAN));
        l.lan = true;
        assert_eq!(l.window(), (WINDOW_FRAMES_LAN, WINDOW_WAIT_MAX_LAN));
        // conn=1188: 4804 kbps with 20 % FEC, peak 65 Mbps.
        let wan = Params::from_options(Mode::Live, "", "", "", "")
            .with_wan_pacing("", "")
            .for_wan(PathClass::WanV4);
        let spread_ms = |short: bool, key: bool, bytes: usize| {
            let mut p = Pacing::for_params(&wan);
            p.short_spread = short;
            p.set_wan_ref(4804, 20, Some(65_000));
            p.on_frame(bytes, t0, t0, key);
            bytes as f64 / p.last_rate * 1000.0
        };
        // Without `s`: the b23/b25h rule, 0.75 x interval; with it, 8 ms.
        let b27 = spread_ms(false, false, 15_200);
        assert!((b27 - 12.5).abs() < 0.01, "{b27}");
        let b26 = spread_ms(true, false, 15_200);
        assert!((b26 - 8.0).abs() < 0.01, "{b26}");
        assert!((spread_ms(false, true, 120_000) - spread_ms(true, true, 120_000)).abs() < 1e-9);
        assert!(fetched_before_send(true, WanFlags::default()));
        assert!(!fetched_before_send(false, WanFlags::default()));
        assert!(fetched_before_send(false, WanFlags::parse("f")));
    }

    /// b27: the internet tail threshold is max(200 ms + base, 2 x RTT p95), at most 1 s; flag
    /// `t` and other lanes keep 200 ms + base.
    #[test]
    fn latency_b27_tail_threshold() {
        let ms = Duration::from_millis;
        assert_eq!(tail_after_b27(None, None), TAIL_LOSS_AFTER);
        assert_eq!(tail_after_b27(Some(17_000), Some(50_000)), ms(217));
        assert_eq!(tail_after_b27(Some(17_000), Some(150_000)), ms(300));
        assert_eq!(tail_after_b27(Some(17_000), Some(800_000)), TAIL_LOSS_MAX);
        let t0 = Instant::now();
        let mut l = Live {
            wan: true,
            ..Default::default()
        };
        l.on_rtt(17_000, t0);
        for _ in 0..50 {
            l.on_rtt(150_000, t0);
        }
        assert_eq!(l.tail_after(), ms(300));
        l.flags = WanFlags::parse("t");
        assert_eq!(l.tail_after(), ms(217));
        l.flags = WanFlags::default();
        l.wan = false;
        assert_eq!(l.tail_after(), ms(217));
    }

    /// b27: no tail loss while the viewer has sent nothing since the newest frame left.
    #[test]
    fn latency_b27_no_tail_loss_while_silent() {
        let shared = Shared::new(LaneClock::new());
        let t0 = Instant::now();
        shared.live.lock().unwrap().disp(0).on_newest(4, t0);
        let at = t0 + TAIL_LOSS_AFTER;
        let young = t0 + TAIL_LOSS_AFTER / 2;
        assert!(tail_losses_wan(&shared, young, Some(Duration::ZERO)).is_empty());
        assert!(tail_losses_wan(&shared, at, None).is_empty());
        assert!(tail_losses_wan(&shared, at, Some(TAIL_LOSS_AFTER)).is_empty());
        assert!(tail_losses_wan(&shared, at, Some(TAIL_LOSS_AFTER * 2)).is_empty());
        // Heard 20 ms ago, after the frame left: a tail loss, the first of its stall.
        assert_eq!(
            tail_losses_wan(&shared, at, Some(Duration::from_millis(20))),
            vec![(0, true)]
        );
    }

    /// b27: the repair key frame of a tail loss raises no tail loss of its own until it is
    /// settled; after `UNREPAIRED_MAX` it is asked again, uncounted; a new stall counts again.
    #[test]
    fn latency_b27_no_rearm_on_own_repair() {
        let shared = Shared::new(LaneClock::new());
        let heard = Some(Duration::ZERO);
        let t0 = Instant::now();
        shared.live.lock().unwrap().disp(0).on_newest(4, t0);
        let t1 = t0 + TAIL_LOSS_AFTER;
        assert_eq!(tail_losses_wan(&shared, t1, heard), vec![(0, true)]);
        {
            let mut live = shared.live.lock().unwrap();
            let d = live.disp(0);
            d.on_newest(5, t1);
            d.on_key_sent(5);
        }
        // b26 fired again here (a newer unsettled id past the threshold).
        assert!(tail_losses_wan(&shared, t1 + TAIL_LOSS_AFTER * 2, heard).is_empty());
        let t3 = t1 + UNREPAIRED_MAX;
        assert_eq!(tail_losses_wan(&shared, t3, heard), vec![(0, false)]);
        {
            let mut live = shared.live.lock().unwrap();
            let d = live.disp(0);
            d.settled = Some(5);
            d.on_newest(6, t3);
        }
        assert_eq!(
            tail_losses_wan(&shared, t3 + TAIL_LOSS_AFTER, heard),
            vec![(0, true)]
        );
    }

    /// b27: loss-driven key frames at least 500 ms apart; requests in between are merged and
    /// served at the next eligible time; the viewer's requests on an internet lane follow it
    /// (counted once per key frame), a LAN lane's never wait.
    #[test]
    fn latency_b27_loss_kf_spacing() {
        let mut s = KfSpacing::default();
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        assert_eq!(s.admit(0, t0), KfAdmit::Now);
        assert_eq!(s.admit(0, at(100)), KfAdmit::Deferred);
        assert_eq!(s.admit(0, at(200)), KfAdmit::Merged);
        assert_eq!(s.admit(1, at(300)), KfAdmit::Deferred);
        assert!(s.due(at(499)).is_empty());
        assert_eq!(s.due(at(500)), vec![0, 1]);
        assert_eq!(s.admit(0, at(600)), KfAdmit::Deferred);
        assert!(s.due(at(999)).is_empty());
        assert_eq!(s.due(at(1000)), vec![0]);
        assert_eq!(s.admit(0, at(1500)), KfAdmit::Now);

        let mut host = live_lane(false);
        host.params.path = PathClass::WanV4;
        let id = host.lane_id();
        assert!(matches!(
            host.on_feedback(&feedback(id, 5)),
            Ok(Some(Repair::KeyFrame(0)))
        ));
        // Pinned ahead, so the test does not depend on how fast it runs.
        host.shared.kf_spacing.lock().unwrap().last =
            Some(Instant::now() + Duration::from_secs(60));
        assert!(matches!(host.on_feedback(&feedback(id, 20)), Ok(None)));
        assert!(matches!(host.on_feedback(&feedback(id, 40)), Ok(None)));
        assert_eq!(host.kf_reqs.len(), 2);
        assert_eq!(host.shared.kf_spacing.lock().unwrap().deferred, vec![0]);
        host.shutdown("test");
        let mut lan = live_lane(false);
        let id = lan.lane_id();
        for from in [5, 20] {
            assert!(matches!(
                lan.on_feedback(&feedback(id, from)),
                Ok(Some(Repair::KeyFrame(0)))
            ));
        }
        lan.shutdown("test");
    }

    /// b27: the A/B profile follows from the time: ((seconds since the epoch) / ab) % 2, 1 = B.
    #[test]
    fn latency_b27_ab_profile_from_time() {
        assert!(!ab_profile_b(0, 60));
        assert!(!ab_profile_b(59, 60));
        assert!(ab_profile_b(60, 60));
        assert!(ab_profile_b(119, 60));
        assert!(!ab_profile_b(120, 60));
        assert!((0..1000).all(|s| !ab_profile_b(s, 0)));
        let o = WanOptions::from_strings("", "wfs", "60");
        assert_eq!(o.flags_at(30), WanFlags::default());
        assert_eq!(o.flags_at(90), WanFlags::parse("sfw"));
        assert_eq!(o.label_at(30), "A");
        assert_eq!(o.label_at(90), "B:wfs");
        // A/B off: always A; "-" without flags.
        let off = WanOptions::from_strings("t", "wfs", "0");
        assert_eq!(off.flags_at(90), WanFlags::parse("t"));
        assert_eq!(off.label_at(90), "A:t");
        assert_eq!(WanOptions::from_strings("", "wfs", "").label_at(90), "-");
    }

    /// b27: flag letters and the A/B period option.
    #[test]
    fn latency_b27_flag_parsing() {
        assert_eq!(WanFlags::parse(""), WanFlags::default());
        let all = WanFlags::parse("wfsrt");
        assert_eq!(
            all,
            WanFlags {
                rtt_window: true,
                early_fetched: true,
                short_spread: true,
                rfi_restore: true,
                old_tail: true,
                ..Default::default()
            }
        );
        assert_eq!(all.letters(), "wfsrt");
        assert_eq!(WanFlags::parse(" T, w x").letters(), "wt");
        assert_eq!(
            WanFlags::parse("r"),
            WanFlags {
                rfi_restore: true,
                ..Default::default()
            }
        );
        assert_eq!(ab_period("60"), Some(60));
        assert_eq!(ab_period(" 90 "), Some(90));
        for v in ["", "0", "-5", "abc", "1.5"] {
            assert_eq!(ab_period(v), None, "{v}");
        }
    }

    /// b24: a live loopback lane forced active (no viewer), for the stop rules.
    fn live_lane(rfi: bool) -> UdpVideoHost {
        let lo: IpAddr = "127.0.0.1".parse().unwrap();
        let (hooks, _) = counting_hooks();
        let params = Params::from_options(Mode::Live, "", "", "", "");
        let (mut host, _) =
            UdpVideoHost::start(9, Arc::new(VideoTap::default()), lo, lo, params, Some(hooks.clone()))
                .unwrap();
        if rfi {
            let (tx, _rx) = mpsc::sync_channel(8);
            host.tap
                .activate_live(tx, host.shared.clone(), hooks, host.lane_id, true);
        }
        host.state = State::Active;
        host
    }

    fn feedback(lane_id: u64, lost_from: u32) -> UdpVideoFeedback {
        UdpVideoFeedback {
            lane_id,
            display: 0,
            lost_from,
            lost_to: lost_from,
            request_keyframe: true,
            ..Default::default()
        }
    }

    /// b24: a repeated request for the same loss asks again but is counted once; a loss the
    /// viewer still reports `UNREPAIRED_MAX` after its first request ends the lane.
    #[test]
    fn latency_b24_retries_are_counted_once() {
        let mut host = live_lane(false);
        let id = host.lane_id();
        for _ in 0..10 {
            assert!(matches!(
                host.on_feedback(&feedback(id, 5)),
                Ok(Some(Repair::KeyFrame(0)))
            ));
        }
        assert_eq!(host.kf_reqs.len(), 1);
        assert_eq!(host.retries, 9);
        assert_eq!(host.shared.retry_dup.load(Ordering::Relaxed), 9);
        assert!(host.check().is_ok());
        // The first request of that loss is 2 s old: unrepaired.
        let old = Instant::now() - UNREPAIRED_MAX;
        host.repairs[0].2 = old;
        let e = host.on_feedback(&feedback(id, 5)).unwrap_err();
        assert!(e.starts_with("reason=unrepaired "), "{e}");
        host.shutdown("test");
    }

    /// b24: more than `IDR_MAX` real key frames in `IDR_WINDOW` end the lane (`idr_budget`);
    /// successful RFI repairs never count; datagram loss over 5 % does (`loss_pct`).
    #[test]
    fn latency_b24_stop_rules() {
        let mut host = live_lane(false);
        let id = host.lane_id();
        for from in 0..IDR_MAX as u32 {
            assert!(host.on_feedback(&feedback(id, from * 10)).is_ok());
        }
        let e = host.on_feedback(&feedback(id, 100)).unwrap_err();
        assert!(e.starts_with("reason=idr_budget idr_10s=7 "), "{e}");
        host.shutdown("test");

        let mut host = live_lane(true);
        let lane = host.tap.rfi_lane().unwrap();
        for _ in 0..8 {
            rfi::report(&[lane], true);
        }
        assert!(host.check().is_ok());
        assert_eq!(host.shared.rfi_ok.load(Ordering::Relaxed), 8);
        assert!(host.kf_reqs.is_empty());
        // RFI fell back to key frames: those count.
        for _ in 0..IDR_MAX + 1 {
            rfi::report(&[lane], false);
        }
        let e = host.check().unwrap_err();
        assert!(e.starts_with("reason=idr_budget "), "{e}");
        host.shutdown("test");

        let mut host = live_lane(false);
        let now = Instant::now();
        // Below the minimum count: no verdict.
        host.on_udp_counts(150, 100, now);
        assert!(host.check().is_ok());
        // 5.0 % over 1000: not above.
        host.on_udp_counts(850, 850, now);
        assert!(host.check().is_ok());
        // 5.5 % over 2000.
        host.on_udp_counts(1000, 940, now);
        let e = host.check().unwrap_err();
        assert!(e.starts_with("reason=loss_pct "), "{e}");
        host.shutdown("test");
    }

    /// b24: offers after a fallback come after 10, 30, 120 s, then every 120 s; a lane that ran
    /// `CLEAN_RUN` starts the schedule over.
    #[test]
    fn latency_b24_retry_schedule() {
        let mut retries = 0;
        let secs: Vec<u64> = (0..5)
            .map(|_| {
                next_retry(&RETRY_BACKOFF_WAN, &mut retries, false)
                    .unwrap()
                    .as_secs()
            })
            .collect();
        assert_eq!(secs, vec![10, 30, 120, 120, 120]);
        assert_eq!(
            next_retry(&RETRY_BACKOFF_WAN, &mut retries, true),
            Some(Duration::from_secs(10))
        );
        assert_eq!(
            next_retry(&RETRY_BACKOFF_WAN, &mut retries, false),
            Some(Duration::from_secs(30))
        );
        let signal = LaneSignal::default();
        signal.set_deliv_peak(150_000, Instant::now());
        signal.clear_deliv_peak();
        assert_eq!(signal.deliv_peak(Instant::now()), None);
    }

    /// A PONG sealed by the receive thread while the sender thread is in the middle of a frame
    /// goes out between two of the frame's datagrams, never ahead of datagrams sealed before
    /// it: the viewer sees no reorder, no loss and the whole frame, also for a frame longer than
    /// the 1024-seq replay window.
    #[test]
    fn pong_mid_frame_keeps_seq_order() {
        use crate::udp_video::{fragment::Event, lane::LaneReceiver};
        use std::sync::Barrier;
        let secret = [3u8; SECRET_LEN];
        let sender = Arc::new(Mutex::new(LaneSender::new(&secret, 11, Role::Host, PATH)));
        let wire = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
        let barrier = Arc::new(Barrier::new(2));
        let pong = {
            let (sender, wire, barrier) = (sender.clone(), wire.clone(), barrier.clone());
            std::thread::spawn(move || {
                barrier.wait();
                seal_send(&sender, &Inner::Pong { id: 1, echo_us: 2 }, |d| {
                    wire.lock().unwrap().push(d.to_vec());
                    Ok(d.len())
                })
                .unwrap();
            })
        };
        // About 1.6 MB: more fragments than the replay window holds.
        let msg = video(0, 1_600_000, true);
        let bytes = msg.write_to_bytes().unwrap();
        let job = Job {
            msg,
            display: 0,
            epoch: 0,
            flags: FLAG_SHADOW | FLAG_KEY,
            queued: Instant::now(),
            frame_id: None,
            fetched: None,
        };
        let (mut ids, mut w) = (Vec::new(), Window::default());
        let mut n = 0usize;
        send_job(&sender, &mut ids, &mut w, job, LaneClock::new(), 0, |d| {
            wire.lock().unwrap().push(d.to_vec());
            n += 1;
            if n == 10 {
                // The ping arrives now: the receive thread wants the sender mid-frame.
                barrier.wait();
                std::thread::sleep(Duration::from_millis(5));
            }
            Ok(d.len())
        });
        pong.join().unwrap();
        let wire = std::mem::take(&mut *wire.lock().unwrap());
        assert!(wire.len() > 1100);
        assert_eq!((w.errors, w.dgrams as usize), (0, wire.len() - 1));
        let mut rx = LaneReceiver::new(&secret, 11, Role::Viewer, Default::default());
        let now = Instant::now();
        let mut pongs = 0;
        for mut d in wire.iter().cloned() {
            if let Received::Pong { .. } = rx.on_datagram(&mut d, now).unwrap() {
                pongs += 1;
            }
        }
        assert_eq!(pongs, 1);
        let frames: Vec<_> = rx
            .poll(now)
            .into_iter()
            .filter_map(|e| match e {
                Event::Frame(f) => Some(f.data),
                _ => None,
            })
            .collect();
        assert_eq!(frames, vec![bytes]);
        let (loss, drops) = rx.take_stats();
        assert_eq!((loss.reorder_events, drops.replayed), (0, 0));
        assert_eq!(loss.datagrams_expected, wire.len() as u64);
        assert_eq!(loss.datagrams_received, wire.len() as u64);
    }

    /// Live sending in paced bursts with 20% FEC: every datagram of a frame goes out in order,
    /// parity after the data, the bursts are spaced by the pacer, and the frame is whole on
    /// the other end although three data datagrams are lost.
    #[test]
    fn latency_live_paced_bursts() {
        use crate::udp_video::{fragment::Event, lane::LaneReceiver};
        let secret = [4u8; SECRET_LEN];
        let sender = Mutex::new(LaneSender::new(&secret, 12, Role::Host, PATH));
        let msg = video(0, 60_000, true);
        let bytes = msg.write_to_bytes().unwrap();
        let job = Job {
            msg,
            display: 0,
            epoch: 0,
            flags: FLAG_KEY,
            queued: Instant::now(),
            frame_id: Some(0),
            fetched: None,
        };
        let mut p = Pacing::new(4, PATH);
        let mut w = Window::default();
        let mut wire: Vec<(Instant, Vec<u8>)> = Vec::new();
        let took = send_live(
            &sender,
            &mut p,
            &mut w,
            &job,
            0,
            LaneClock::new(),
            20,
            FrameB30::default(),
            None,
            |d| {
                wire.push((Instant::now(), d.to_vec()));
                Ok(d.len())
            },
        );
        assert!(took.is_some());
        let n = bytes.len().div_ceil(PATH.max_fragment_payload());
        let parity = fec::parity_for(n, 20);
        assert_eq!(wire.len(), n + parity);
        assert_eq!((w.fec_frames, w.fec_dgrams, w.fec_off), (1, parity as u64, 0));
        // 63 KB at the frame term (whole frame within ~8.3 ms): bursts of 4 datagrams are
        // spaced, so the frame took a few milliseconds, not microseconds.
        let span = wire.last().unwrap().0 - wire[0].0;
        assert!(span >= Duration::from_millis(3), "{span:?}");
        assert!(span <= Duration::from_millis(100), "{span:?}");
        let mut rx = LaneReceiver::new(&secret, 12, Role::Viewer, Default::default());
        let now = Instant::now();
        for (i, (_, mut d)) in wire.into_iter().enumerate() {
            if ![0, 5, n - 1].contains(&i) {
                rx.on_datagram(&mut d, now).unwrap();
            }
        }
        let frames: Vec<_> = rx
            .poll(now)
            .into_iter()
            .filter_map(|e| match e {
                Event::Frame(f) => Some(f.data),
                _ => None,
            })
            .collect();
        assert_eq!(frames, vec![bytes]);
        assert_eq!(w.errors, 0);
        let (loss, _) = rx.take_stats();
        assert_eq!((loss.fec_recovered, loss.fec_shards), (1, 3));
    }

    #[test]
    fn tap_full_queue_drops() {
        let tap = VideoTap::default();
        let (tx, _rx) = mpsc::sync_channel(1);
        let shared = Arc::new(Shared::new(LaneClock::new()));
        tap.activate_shadow(tx, shared.clone(), 1);
        for pts in 0..3 {
            tap.route(&video(0, pts, false), Instant::now());
        }
        assert_eq!(shared.qdrop.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn latency_feedback_fec_percent_adapts() {
        let shared = Shared::new(LaneClock::new());
        assert_eq!(shared.fec_percent(20), 20);
        shared.fec_now.store(35, Ordering::Relaxed);
        assert_eq!(shared.fec_percent(20), 35);
    }
}

/// Harness seams (`LaneTune`, `wan_rate`, `wan_gate_with`).
#[cfg(test)]
mod seam_tests;

/// b30 host lane (B30-SPEC 1.3, 3, 4): flags, caps, Profile, hold, repair, NACK, timing, input,
/// skip rule, test hook, and flags off = b27.
#[cfg(test)]
mod b30_tests;
