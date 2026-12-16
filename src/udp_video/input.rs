//! b30 `i`, viewer side: input over the lane with an exact TCP fallback (B30-SPEC 1.3 "`i`
//! input over the lane", 2.4 `KindInputTcp` / `KindInputUdp`, 3 "Area 3").
//!
//! The client offers every input `Message` (mouse, key, pointer device, gamepad; see
//! [`is_lane_input`]) before it would send it on TCP; `offer` says where it goes. Each loop pass
//! the client calls `poll`, and on a switch sends `UdpVideoControl{KindInputTcp, input_seq}`
//! followed by the `replay` messages over TCP, or `KindInputUdp` over TCP.
//!
//! Rules:
//! - Every input message gets the next seq, on the lane and on TCP alike, so the host's count
//!   of the TCP messages after `KindInputTcp` and this side's agree.
//! - On the lane each `Input` datagram carries every unacked event from the oldest; at most one
//!   datagram per `MIN_GAP` (2 ms), and the unacked ones again every `RESEND` (16 ms) until an
//!   `InputAck` covers them.
//! - Fallback to TCP when the oldest unacked event is `FALLBACK_AGE` (100 ms) old, the unacked
//!   events no longer fit one datagram (or 255 events), or the lane is not active (no lane,
//!   `CAP_INPUT` not active, the lane stopped). Events offered from the fallback decision until
//!   `poll` hands out the switch go into the replay, so nothing is lost, duplicated or
//!   reordered.
//! - Back to the lane only after `TCP_MIN` (2 s) on TCP; `LATCH_COUNT` (3) fallbacks within
//!   `LATCH_WINDOW` (60 s) keep input on TCP for the rest of the session round.
//!
//! The lane end ([`InputLink`]) is the viewer's lane (`viewer::LaneShared`); the receive thread
//! calls [`LaneInput::tick`] each pass (resends, fallback timing) and [`LaneInput::on_ack`].
//! No lock is held while a datagram is sent.

use super::packet::{InputAck, INPUT_EVENT_OVERHEAD, INPUT_HEADER_LEN, INPUT_MAX_EVENTS};
use base::message_proto::{cliprdr, message, misc, Message};
use hbb_common::protobuf::Message as _;
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

/// At most one `Input` datagram this often.
pub const MIN_GAP: Duration = Duration::from_millis(2);
/// Unacked events go again this long after the last datagram.
pub const RESEND: Duration = Duration::from_millis(16);
/// The oldest unacked event this old: fall back to TCP.
pub const FALLBACK_AGE: Duration = Duration::from_millis(100);
/// Review: until the first `InputAck` after a switch to the lane, the oldest event may be this
/// old: the host holds lane events until the `KindInputUdp` marker arrives on TCP, so the first
/// ack takes TCP one-way plus lane one-way, which a relayed TCP path pushes over 100 ms.
pub const SWITCH_ACK_AGE: Duration = Duration::from_millis(300);
/// After a fallback, input stays on TCP at least this long.
pub const TCP_MIN: Duration = Duration::from_secs(2);
/// This many fallbacks within `LATCH_WINDOW` keep input on TCP for the round.
pub const LATCH_COUNT: usize = 3;
pub const LATCH_WINDOW: Duration = Duration::from_secs(60);
/// One event's bytes at most (the wire length is a u16).
const EVENT_MAX: usize = u16::MAX as usize;

/// Where one input message goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputRoute {
    /// The lane took it; do not send it on TCP.
    Lane,
    /// Send it on TCP as today.
    Tcp,
}

/// A change of input route the client must announce on TCP.
#[derive(Clone, Debug, PartialEq)]
pub enum InputSwitch {
    /// Send `KindInputTcp` with `input_seq = first_seq`, then `replay` (unacked lane events,
    /// oldest first, and those offered since the decision) on TCP.
    ToTcp { first_seq: u32, replay: Vec<Message> },
    /// Send `KindInputUdp` with `input_seq = first_seq`.
    ToUdp { first_seq: u32 },
}

/// The input messages that take the lane, and that both ends count: `MouseEvent`, `KeyEvent`,
/// `PointerDeviceEvent` and `Misc.gamepad_state`. Everything else is not offered (`offer`
/// returns `Tcp` for it without counting it). The host's `server::lane_input` must count the
/// same set.
pub fn is_lane_input(msg: &Message) -> bool {
    match &msg.union {
        Some(message::Union::MouseEvent(_))
        | Some(message::Union::KeyEvent(_))
        | Some(message::Union::PointerDeviceEvent(_)) => true,
        Some(message::Union::Misc(m)) => {
            matches!(m.union, Some(misc::Union::GamepadState(_)))
        }
        _ => false,
    }
}

/// Review: messages that later input depends on (the clipboard a paste reads, the display or
/// resolution a click is mapped to). They always go on TCP; while input is on the lane, the
/// client moves input to TCP first (`LaneInput::barrier`), so no lane event overtakes them.
pub fn is_input_barrier(msg: &Message) -> bool {
    match &msg.union {
        Some(message::Union::Clipboard(_)) | Some(message::Union::MultiClipboards(_)) => true,
        Some(message::Union::Cliprdr(c)) => {
            matches!(c.union, Some(cliprdr::Union::FormatList(_)))
        }
        Some(message::Union::Misc(m)) => matches!(
            m.union,
            Some(misc::Union::SwitchDisplay(_))
                | Some(misc::Union::ChangeResolution(_))
                | Some(misc::Union::CaptureDisplays(_))
        ),
        _ => false,
    }
}

/// The lane end the input goes out on.
pub trait InputLink: Send + Sync {
    /// Lane input may be used now: the lane runs, is an internet lane and `CAP_INPUT` is active.
    fn active(&self) -> bool;
    /// Input may return to the lane now (review): `active`, and the host heard recently with a
    /// round trip that lets an ack come within `FALLBACK_AGE` (not during a held outage).
    fn ready(&self) -> bool {
        self.active()
    }
    /// Inner bytes an `Input` datagram may have.
    fn max_inner(&self) -> usize;
    /// Seals and sends one `Input` datagram (events `first_seq`, `first_seq + 1`, ...).
    fn send(&self, first_seq: u32, events: &[Vec<u8>]);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Tcp,
    Lane,
    /// Fallback decided; `poll` hands out the `ToTcp`.
    Switching,
}

struct Unacked {
    seq: u32,
    bytes: Vec<u8>,
    msg: Message,
    at: Instant,
}

/// Counters for the window line.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct InputStats {
    pub lane_events: u64,
    pub tcp_events: u64,
    pub datagrams: u64,
    pub resends: u64,
    pub acks: u64,
    pub to_tcp: u64,
    pub to_udp: u64,
}

struct State {
    mode: Mode,
    next_seq: u32,
    unacked: VecDeque<Unacked>,
    /// Inner bytes of an `Input` datagram carrying `unacked`.
    unacked_len: usize,
    last_send: Option<Instant>,
    /// Some unacked event was in no datagram yet.
    dirty: bool,
    replay_first: u32,
    replay: Vec<Message>,
    /// Why the last fallback happened (log).
    why: &'static str,
    tcp_since: Option<Instant>,
    fallbacks: VecDeque<Instant>,
    latched: bool,
    /// An `InputAck` arrived since input last switched to the lane.
    acked_since_switch: bool,
    /// The pending fallback is a TCP barrier's, not the lane's fault (not counted for the latch).
    barrier: bool,
    stats: InputStats,
}

impl Default for State {
    fn default() -> Self {
        Self {
            mode: Mode::Tcp,
            next_seq: 0,
            unacked: VecDeque::new(),
            unacked_len: INPUT_HEADER_LEN,
            last_send: None,
            dirty: false,
            replay_first: 0,
            replay: Vec::new(),
            why: "",
            tcp_since: None,
            fallbacks: VecDeque::new(),
            latched: false,
            acked_since_switch: false,
            barrier: false,
            stats: InputStats::default(),
        }
    }
}

/// `a` comes before `b` in wrapping seq order.
fn seq_before(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) < 0
}

impl State {
    /// Moves the unacked events into the replay and waits for `poll` to hand out `ToTcp`.
    fn fall_back(&mut self, why: &'static str) {
        self.replay_first = self.unacked.front().map_or(self.next_seq, |u| u.seq);
        self.replay = self.unacked.drain(..).map(|u| u.msg).collect();
        self.unacked_len = INPUT_HEADER_LEN;
        self.dirty = false;
        self.mode = Mode::Switching;
        self.why = why;
        self.barrier = false;
    }

    /// The datagram of every unacked event from the oldest.
    fn compose(&mut self, now: Instant, resend: bool) -> Option<(u32, Vec<Vec<u8>>)> {
        let first = self.unacked.front()?.seq;
        let events = self.unacked.iter().map(|u| u.bytes.clone()).collect();
        self.last_send = Some(now);
        self.dirty = false;
        self.stats.datagrams += 1;
        self.stats.resends += resend as u64;
        Some((first, events))
    }

    fn overfull(&self, max_inner: usize) -> bool {
        self.unacked.len() > INPUT_MAX_EVENTS || self.unacked_len > max_inner
    }

    /// How old the oldest unacked event may get on the lane.
    fn fallback_age(&self) -> Duration {
        if self.acked_since_switch {
            FALLBACK_AGE
        } else {
            SWITCH_ACK_AGE
        }
    }

    /// Lane mode: falls back when the lane is not active or the oldest unacked event is
    /// `FALLBACK_AGE` old.
    fn check_fallback(&mut self, now: Instant, active: bool) {
        if self.mode != Mode::Lane {
            return;
        }
        if !active {
            self.fall_back("lane not active");
        } else if self
            .unacked
            .front()
            .is_some_and(|u| now.saturating_duration_since(u.at) >= self.fallback_age())
        {
            self.fall_back(if self.acked_since_switch {
                "unacked for 100 ms"
            } else {
                "no ack 300 ms after the switch"
            });
        }
    }

    /// Lane mode: the fallback checks, then a datagram if one is due. Returns the datagram.
    fn lane_tick(&mut self, now: Instant, active: bool) -> Option<(u32, Vec<Vec<u8>>)> {
        self.check_fallback(now, active);
        if self.mode != Mode::Lane || self.unacked.is_empty() {
            return None;
        }
        let since = self
            .last_send
            .map_or(Duration::MAX, |t| now.saturating_duration_since(t));
        if (self.dirty && since >= MIN_GAP) || since >= RESEND {
            let resend = !self.dirty;
            return self.compose(now, resend);
        }
        None
    }

    /// When the receive thread must look again (lane mode with unacked events).
    fn next_due(&self) -> Option<Instant> {
        if self.mode != Mode::Lane {
            return None;
        }
        let oldest = self.unacked.front()?;
        let age = oldest.at + self.fallback_age();
        let send = self
            .last_send
            .map(|t| t + if self.dirty { MIN_GAP } else { RESEND });
        Some(send.map_or(age, |s| s.min(age)))
    }
}

/// What a receive-thread pass gets back from [`LaneInput::tick`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct InputTick {
    /// A switch waits for `poll`: wake the io_loop.
    pub wake: bool,
    /// When to call `tick` again.
    pub next: Option<Instant>,
}

/// The viewer's lane input sender (shared, `&self` methods), one per session round.
#[derive(Default)]
pub struct LaneInput {
    link: Mutex<Option<Arc<dyn InputLink>>>,
    state: Mutex<State>,
}

impl std::fmt::Debug for LaneInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (mode, next_seq, unacked) = self
            .state
            .lock()
            .map(|s| (s.mode, s.next_seq, s.unacked.len()))
            .unwrap_or((Mode::Tcp, 0, 0));
        f.debug_struct("LaneInput")
            .field("mode", &mode)
            .field("next_seq", &next_seq)
            .field("unacked", &unacked)
            .finish()
    }
}

impl LaneInput {
    pub fn new() -> Self {
        Self::default()
    }

    /// The lane end input goes out on (None: no lane; input falls back to TCP).
    pub fn set_link(&self, link: Option<Arc<dyn InputLink>>) {
        if let Ok(mut l) = self.link.lock() {
            *l = link;
        }
    }

    fn link(&self) -> Option<Arc<dyn InputLink>> {
        self.link.lock().ok().and_then(|l| l.clone())
    }

    /// Called by the client before `peer.send` of an input message.
    pub fn offer(&self, msg: &Message) -> InputRoute {
        self.offer_at(msg, Instant::now())
    }

    pub(crate) fn offer_at(&self, msg: &Message, now: Instant) -> InputRoute {
        if !is_lane_input(msg) {
            return InputRoute::Tcp;
        }
        let link = self.link();
        let mut out = None;
        let route = {
            let Ok(mut s) = self.state.lock() else {
                return InputRoute::Tcp;
            };
            match s.mode {
                Mode::Tcp => {
                    s.next_seq = s.next_seq.wrapping_add(1);
                    s.stats.tcp_events += 1;
                    InputRoute::Tcp
                }
                Mode::Switching => {
                    // Goes on TCP right after the marker, in order.
                    s.next_seq = s.next_seq.wrapping_add(1);
                    s.replay.push(msg.clone());
                    s.stats.tcp_events += 1;
                    InputRoute::Lane
                }
                Mode::Lane => {
                    let active = link.as_ref().map_or(false, |l| l.active());
                    s.check_fallback(now, active);
                    if s.mode == Mode::Switching {
                        s.next_seq = s.next_seq.wrapping_add(1);
                        s.replay.push(msg.clone());
                        s.stats.tcp_events += 1;
                    } else {
                        let bytes = msg.write_to_bytes().unwrap_or_default();
                        let seq = s.next_seq;
                        s.next_seq = seq.wrapping_add(1);
                        s.unacked_len += INPUT_EVENT_OVERHEAD + bytes.len();
                        let bad = bytes.is_empty() || bytes.len() > EVENT_MAX;
                        s.unacked.push_back(Unacked {
                            seq,
                            bytes,
                            msg: msg.clone(),
                            at: now,
                        });
                        let max_inner = link.as_ref().map_or(0, |l| l.max_inner());
                        if bad {
                            s.fall_back("event not sendable");
                        } else if s.overfull(max_inner) {
                            s.fall_back("backlog over one datagram");
                        } else {
                            s.stats.lane_events += 1;
                            let since = s
                                .last_send
                                .map_or(Duration::MAX, |t| now.saturating_duration_since(t));
                            if since >= MIN_GAP {
                                out = s.compose(now, false);
                            } else {
                                s.dirty = true;
                            }
                        }
                        if s.mode == Mode::Switching {
                            // The event went into the replay with the others.
                            out = None;
                        }
                    }
                    InputRoute::Lane
                }
            }
        };
        if let (Some(l), Some((first, events))) = (link, out) {
            l.send(first, &events);
        }
        route
    }

    /// Called by the client on each loop pass: the route switch to announce on TCP, if any.
    pub fn poll(&self, now: Instant) -> Option<InputSwitch> {
        let link = self.link();
        let active = link.as_ref().map_or(false, |l| l.active());
        let ready = link.as_ref().map_or(false, |l| l.ready());
        let (out, switch) = {
            let Ok(mut s) = self.state.lock() else {
                return None;
            };
            let out = s.lane_tick(now, active);
            let switch = match s.mode {
                Mode::Switching => {
                    s.mode = Mode::Tcp;
                    s.tcp_since = Some(now);
                    if !std::mem::take(&mut s.barrier) {
                        s.fallbacks.push_back(now);
                    }
                    while s
                        .fallbacks
                        .front()
                        .is_some_and(|t| now.saturating_duration_since(*t) > LATCH_WINDOW)
                    {
                        s.fallbacks.pop_front();
                    }
                    s.stats.to_tcp += 1;
                    let first_seq = s.replay_first;
                    let replay = std::mem::take(&mut s.replay);
                    let latch = !s.latched && s.fallbacks.len() >= LATCH_COUNT;
                    if latch {
                        s.latched = true;
                    }
                    hbb_common::log::info!(
                        "UDPVIDEO viewer input to tcp first_seq={first_seq} replay={} why=\"{}\"{}",
                        replay.len(),
                        s.why,
                        if latch { " latched" } else { "" }
                    );
                    Some(InputSwitch::ToTcp { first_seq, replay })
                }
                Mode::Tcp
                    if ready
                        && !s.latched
                        && s
                            .tcp_since
                            .map_or(true, |t| now.saturating_duration_since(t) >= TCP_MIN) =>
                {
                    s.mode = Mode::Lane;
                    s.last_send = None;
                    s.dirty = false;
                    s.acked_since_switch = false;
                    s.stats.to_udp += 1;
                    let first_seq = s.next_seq;
                    hbb_common::log::info!("UDPVIDEO viewer input to lane first_seq={first_seq}");
                    Some(InputSwitch::ToUdp { first_seq })
                }
                _ => None,
            };
            (out, switch)
        };
        if let (Some(l), Some((first, events))) = (link, out) {
            l.send(first, &events);
        }
        switch
    }

    /// Review: a message `is_input_barrier` says later input depends on is about to go on
    /// TCP. While input is on the lane it moves to TCP now (the switch `poll` hands out goes
    /// before that message), not counted toward the latch. True when it did.
    pub fn barrier(&self, _now: Instant) -> bool {
        let Ok(mut s) = self.state.lock() else {
            return false;
        };
        if s.mode != Mode::Lane {
            return false;
        }
        s.fall_back("tcp barrier");
        s.barrier = true;
        true
    }

    /// The receive thread, each pass: resends and the fallback timing. No-op off the lane.
    pub fn tick(&self, now: Instant) -> InputTick {
        let link = self.link();
        let active = link.as_ref().map_or(false, |l| l.active());
        let ready = link.as_ref().map_or(false, |l| l.ready());
        let (out, tick) = {
            let Ok(mut s) = self.state.lock() else {
                return InputTick::default();
            };
            let out = s.lane_tick(now, active);
            let tick = InputTick {
                wake: s.mode == Mode::Switching
                    || (s.mode == Mode::Tcp
                        && ready
                        && !s.latched
                        && s.tcp_since.map_or(true, |t| {
                            now.saturating_duration_since(t) >= TCP_MIN
                        })),
                next: s.next_due(),
            };
            (out, tick)
        };
        if let (Some(l), Some((first, events))) = (link, out) {
            l.send(first, &events);
        }
        tick
    }

    /// The host applied lane input up to (not including) `ack.next_seq`.
    pub fn on_ack(&self, ack: InputAck, _now: Instant) {
        let Ok(mut s) = self.state.lock() else {
            return;
        };
        s.stats.acks += 1;
        if s.mode != Mode::Lane {
            return;
        }
        s.acked_since_switch = true;
        while s
            .unacked
            .front()
            .is_some_and(|u| seq_before(u.seq, ack.next_seq))
        {
            if let Some(u) = s.unacked.pop_front() {
                s.unacked_len -= INPUT_EVENT_OVERHEAD + u.bytes.len();
            }
        }
        if s.unacked.is_empty() {
            s.dirty = false;
        }
    }

    /// Counters since the round began.
    pub fn stats(&self) -> InputStats {
        self.state.lock().map(|s| s.stats).unwrap_or_default()
    }

    /// Input stays on TCP for the rest of the round.
    pub fn latched(&self) -> bool {
        self.state.lock().map(|s| s.latched).unwrap_or(false)
    }

    /// Input goes over the lane now.
    pub fn on_lane(&self) -> bool {
        self.state.lock().map(|s| s.mode == Mode::Lane).unwrap_or(false)
    }
}

#[cfg(test)]
mod b30_tests {
    use super::*;
    use base::message_proto::{KeyEvent, MouseEvent};
    use std::{
        collections::BTreeMap,
        sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    };

    #[derive(Default)]
    struct FakeLink {
        active: AtomicBool,
        max_inner: AtomicUsize,
        sent: Mutex<Vec<(u32, Vec<Vec<u8>>)>>,
    }

    impl FakeLink {
        fn new(active: bool, max_inner: usize) -> Arc<Self> {
            let l = Self::default();
            l.active.store(active, Ordering::Relaxed);
            l.max_inner.store(max_inner, Ordering::Relaxed);
            Arc::new(l)
        }

        fn take(&self) -> Vec<(u32, Vec<Vec<u8>>)> {
            std::mem::take(&mut *self.sent.lock().unwrap())
        }
    }

    impl InputLink for FakeLink {
        fn active(&self) -> bool {
            self.active.load(Ordering::Relaxed)
        }
        fn max_inner(&self) -> usize {
            self.max_inner.load(Ordering::Relaxed)
        }
        fn send(&self, first_seq: u32, events: &[Vec<u8>]) {
            self.sent.lock().unwrap().push((first_seq, events.to_vec()));
        }
    }

    fn mouse(x: i32) -> Message {
        let mut m = Message::new();
        m.set_mouse_event(MouseEvent {
            x,
            ..Default::default()
        });
        m
    }

    fn key(down: bool) -> Message {
        let mut m = Message::new();
        m.set_key_event(KeyEvent {
            down,
            ..Default::default()
        });
        m
    }

    fn x_of(m: &Message) -> i32 {
        match &m.union {
            Some(message::Union::MouseEvent(e)) => e.x,
            _ => panic!("not a mouse event"),
        }
    }

    /// The host's side as B30-SPEC 2.4 describes it (`server::lane_input` is another area's).
    #[derive(Default)]
    struct Host {
        lane: bool,
        next_seq: u32,
        skip: u32,
        early: BTreeMap<u32, Vec<u8>>,
        applied: Vec<Message>,
    }

    impl Host {
        fn on_lane(&mut self, first: u32, events: &[Vec<u8>]) -> Option<u32> {
            for (k, e) in events.iter().enumerate() {
                let seq = first.wrapping_add(k as u32);
                if !self.lane {
                    if self.early.len() < 64 {
                        self.early.insert(seq, e.clone());
                    }
                } else if seq == self.next_seq {
                    self.applied.push(Message::parse_from_bytes(e).unwrap());
                    self.next_seq += 1;
                }
            }
            self.lane.then_some(self.next_seq)
        }

        fn on_switch(&mut self, s: &InputSwitch) -> Vec<Message> {
            match s {
                InputSwitch::ToTcp { first_seq, replay } => {
                    self.lane = false;
                    self.skip = self.next_seq.saturating_sub(*first_seq);
                    replay.clone()
                }
                InputSwitch::ToUdp { first_seq } => {
                    self.lane = true;
                    self.next_seq = *first_seq;
                    let early = std::mem::take(&mut self.early);
                    for (seq, e) in early {
                        if seq == self.next_seq {
                            self.applied.push(Message::parse_from_bytes(&e).unwrap());
                            self.next_seq += 1;
                        }
                    }
                    Vec::new()
                }
            }
        }

        fn on_tcp_input(&mut self, m: Message) {
            if self.skip > 0 {
                self.skip -= 1;
            } else {
                self.applied.push(m);
            }
        }
    }

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn chance(&mut self, permille: u64) -> bool {
            self.next() % 1000 < permille
        }
    }

    enum Tcp {
        Switch(InputSwitch),
        Input(Message),
    }

    /// 30% datagram loss both ways, reordering on the lane, bursts of an event every 3 ms (the
    /// first 100 ms of every 500 ms) for 12 s, and two lane blackouts: every event reaches the
    /// host once and in order, across resends, fallbacks and switches back.
    #[test]
    fn b30_viewer_input_loss_delivers_every_event_once_in_order() {
        let t0 = Instant::now();
        let ms = |n: u64| t0 + Duration::from_millis(n);
        let link = FakeLink::new(true, 998);
        let input = LaneInput::new();
        input.set_link(Some(link.clone()));
        let mut host = Host::default();
        let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
        // (arrival ms, payload)
        let mut lane_up: Vec<(u64, u32, Vec<Vec<u8>>)> = Vec::new();
        let mut lane_down: Vec<(u64, u32)> = Vec::new();
        let mut tcp: VecDeque<(u64, Tcp)> = VecDeque::new();
        let mut sent = 0i32;
        let (mut on_lane, mut on_tcp) = (0, 0);
        let blackout = |t: u64| (3_000..3_300).contains(&t) || (8_000..8_400).contains(&t);
        for t in 0..12_000u64 {
            let now = ms(t);
            if t % 3 == 0 && t % 500 < 100 {
                let m = mouse(sent);
                sent += 1;
                match input.offer_at(&m, now) {
                    InputRoute::Tcp => {
                        on_tcp += 1;
                        tcp.push_back((t + 15, Tcp::Input(m)));
                    }
                    InputRoute::Lane => on_lane += 1,
                }
            }
            if let Some(s) = input.poll(now) {
                tcp.push_back((t + 15, Tcp::Switch(s)));
            }
            input.tick(now);
            for (first, events) in link.take() {
                if !rng.chance(300) && !blackout(t) {
                    lane_up.push((t + 10 + rng.next() % 6, first, events));
                }
            }
            lane_up.sort_by_key(|(at, _, _)| *at);
            while lane_up.first().is_some_and(|(at, _, _)| *at <= t) {
                let (_, first, events) = lane_up.remove(0);
                if let Some(next) = host.on_lane(first, &events) {
                    if !rng.chance(300) && !blackout(t) {
                        lane_down.push((t + 10, next));
                    }
                }
            }
            while lane_down.first().is_some_and(|(at, _)| *at <= t) {
                let (_, next) = lane_down.remove(0);
                input.on_ack(
                    InputAck {
                        next_seq: next,
                        ..Default::default()
                    },
                    now,
                );
            }
            while tcp.front().is_some_and(|(at, _)| *at <= t) {
                match tcp.pop_front().unwrap().1 {
                    Tcp::Switch(s) => {
                        for m in host.on_switch(&s) {
                            host.on_tcp_input(m);
                        }
                    }
                    Tcp::Input(m) => host.on_tcp_input(m),
                }
            }
        }
        // Let everything in flight land: the lane goes quiet, TCP drains.
        link.active.store(false, Ordering::Relaxed);
        for t in 12_000..12_200u64 {
            let now = ms(t);
            if let Some(s) = input.poll(now) {
                tcp.push_back((t + 15, Tcp::Switch(s)));
            }
            link.take();
            while tcp.front().is_some_and(|(at, _)| *at <= t) {
                match tcp.pop_front().unwrap().1 {
                    Tcp::Switch(s) => {
                        for m in host.on_switch(&s) {
                            host.on_tcp_input(m);
                        }
                    }
                    Tcp::Input(m) => host.on_tcp_input(m),
                }
            }
        }
        let got: Vec<i32> = host.applied.iter().map(x_of).collect();
        assert_eq!(got, (0..sent).collect::<Vec<_>>());
        assert!(on_lane > 0 && on_tcp > 0, "lane {on_lane} tcp {on_tcp}");
        let st = input.stats();
        assert!(st.to_tcp >= 2 && st.to_udp >= 2, "{st:?}");
        assert!(st.resends > 0, "{st:?}");
    }

    /// Datagram pacing (2 ms), resend (16 ms), the 100 ms fallback, the 2 s minimum on TCP,
    /// the backlog fallback, lane death with a key held, and the latch after three fallbacks.
    #[test]
    fn b30_viewer_input_fallback_switch_and_latch() {
        let t0 = Instant::now();
        let ms = |n: u64| t0 + Duration::from_millis(n);
        let link = FakeLink::new(false, 998);
        let input = LaneInput::new();
        // Not an input message: TCP, not counted.
        let mut other = Message::new();
        other.set_misc(Default::default());
        assert_eq!(input.offer_at(&other, ms(0)), InputRoute::Tcp);
        // No lane: TCP, counted; no switch.
        assert_eq!(input.offer_at(&mouse(0), ms(0)), InputRoute::Tcp);
        assert_eq!(input.poll(ms(0)), None);
        input.set_link(Some(link.clone()));
        assert_eq!(input.offer_at(&mouse(1), ms(0)), InputRoute::Tcp);
        assert_eq!(input.poll(ms(0)), None);
        link.active.store(true, Ordering::Relaxed);
        assert!(input.tick(ms(0)).wake);
        assert_eq!(input.poll(ms(0)), Some(InputSwitch::ToUdp { first_seq: 2 }));
        // First event: a datagram at once; the second within 2 ms waits for the tick.
        assert_eq!(input.offer_at(&mouse(2), ms(10)), InputRoute::Lane);
        assert_eq!(link.take(), vec![(2, vec![mouse(2).write_to_bytes().unwrap()])]);
        assert_eq!(input.offer_at(&mouse(3), ms(11)), InputRoute::Lane);
        assert!(link.take().is_empty());
        assert_eq!(input.tick(ms(11)).next, Some(ms(12)));
        input.tick(ms(12));
        let d = link.take();
        assert_eq!(d.len(), 1);
        assert_eq!((d[0].0, d[0].1.len()), (2, 2));
        // Resend after 16 ms, from the oldest unacked.
        input.tick(ms(27));
        assert!(link.take().is_empty());
        input.tick(ms(28));
        assert_eq!(link.take().len(), 1);
        input.on_ack(
            InputAck {
                next_seq: 3,
                ..Default::default()
            },
            ms(30),
        );
        input.tick(ms(44));
        assert_eq!(link.take()[0].0, 3);
        // Event 3 (offered at 11 ms) unacked for 100 ms: fallback, replayed from seq 3.
        assert!(!input.tick(ms(110)).wake);
        assert!(input.tick(ms(111)).wake);
        // Offered between the decision and the poll: replayed after it, in order.
        assert_eq!(input.offer_at(&mouse(4), ms(112)), InputRoute::Lane);
        assert_eq!(
            input.poll(ms(113)),
            Some(InputSwitch::ToTcp {
                first_seq: 3,
                replay: vec![mouse(3), mouse(4)]
            })
        );
        assert_eq!(input.offer_at(&mouse(5), ms(120)), InputRoute::Tcp);
        // At least 2 s on TCP.
        assert_eq!(input.poll(ms(2112)), None);
        assert_eq!(input.poll(ms(2113)), Some(InputSwitch::ToUdp { first_seq: 6 }));
        // Backlog over one datagram: fallback with every unacked event, the last one too.
        link.max_inner.store(INPUT_HEADER_LEN + 3 * 10, Ordering::Relaxed);
        let mut offered = Vec::new();
        for k in 0..10 {
            let m = mouse(1000 + k);
            assert_eq!(input.offer_at(&m, ms(2200)), InputRoute::Lane);
            offered.push(m);
            if input.tick(ms(2200)).wake {
                break;
            }
        }
        match input.poll(ms(2201)) {
            Some(InputSwitch::ToTcp { first_seq, replay }) => {
                assert_eq!(first_seq, 6);
                assert_eq!(replay, offered);
                assert!(replay.len() >= 2);
            }
            s => panic!("expected ToTcp, got {s:?}"),
        }
        assert!(!input.latched());
        // Back on the lane; a key goes down and is acked; the lane dies; the key-up goes on
        // TCP right after the switch (third fallback in 60 s: latched).
        link.max_inner.store(998, Ordering::Relaxed);
        let first = match input.poll(ms(4300)) {
            Some(InputSwitch::ToUdp { first_seq }) => first_seq,
            s => panic!("expected ToUdp, got {s:?}"),
        };
        assert_eq!(input.offer_at(&key(true), ms(4301)), InputRoute::Lane);
        input.on_ack(
            InputAck {
                next_seq: first + 1,
                ..Default::default()
            },
            ms(4320),
        );
        input.set_link(None);
        assert_eq!(input.offer_at(&key(false), ms(4400)), InputRoute::Lane);
        assert_eq!(
            input.poll(ms(4401)),
            Some(InputSwitch::ToTcp {
                first_seq: first + 1,
                replay: vec![key(false)]
            })
        );
        assert!(input.latched());
        input.set_link(Some(link.clone()));
        assert_eq!(input.poll(ms(70_000)), None);
        assert_eq!(input.offer_at(&mouse(9), ms(70_001)), InputRoute::Tcp);
        assert!(!input.tick(ms(70_002)).wake);
    }

    /// A link whose `ready` is set apart from `active`.
    struct GateLink {
        inner: Arc<FakeLink>,
        ready: AtomicBool,
    }

    impl InputLink for GateLink {
        fn active(&self) -> bool {
            self.inner.active()
        }
        fn ready(&self) -> bool {
            self.active() && self.ready.load(Ordering::Relaxed)
        }
        fn max_inner(&self) -> usize {
            self.inner.max_inner()
        }
        fn send(&self, first_seq: u32, events: &[Vec<u8>]) {
            self.inner.send(first_seq, events)
        }
    }

    /// Review: (1) after a switch to the lane the first ack may take TCP one-way (the marker)
    /// plus lane one-way: 110 ms is no fallback; after that ack the 100 ms rule applies again.
    /// (2) Input returns to the lane only while the link is `ready` (host heard recently, round
    /// trip under 80 ms), so a held outage or a slow lane burns no fallbacks toward the latch.
    #[test]
    fn b30_viewer_input_switch_grace_and_ready_gate() {
        let t0 = Instant::now();
        let ms = |n: u64| t0 + Duration::from_millis(n);
        let fake = FakeLink::new(true, 998);
        let link = Arc::new(GateLink {
            inner: fake.clone(),
            ready: AtomicBool::new(false),
        });
        let input = LaneInput::new();
        input.set_link(Some(link.clone()));
        // Not ready: no switch to the lane, no wake.
        assert_eq!(input.poll(ms(0)), None);
        assert!(!input.tick(ms(0)).wake);
        assert_eq!(input.offer_at(&mouse(0), ms(1)), InputRoute::Tcp);
        link.ready.store(true, Ordering::Relaxed);
        assert!(input.tick(ms(2)).wake);
        assert_eq!(input.poll(ms(2)), Some(InputSwitch::ToUdp { first_seq: 1 }));
        // Mouse at 125 Hz; the first ack comes 110 ms after the first lane event.
        for k in 0..14u64 {
            assert_eq!(input.offer_at(&mouse(1 + k as i32), ms(10 + 8 * k)), InputRoute::Lane);
            assert_eq!(input.poll(ms(10 + 8 * k)), None, "k={k}");
            input.tick(ms(10 + 8 * k));
        }
        assert!(input.on_lane());
        input.on_ack(
            InputAck {
                next_seq: 15,
                ..Default::default()
            },
            ms(120),
        );
        fake.take();
        // From now on 100 ms unacked falls back.
        assert_eq!(input.offer_at(&mouse(100), ms(130)), InputRoute::Lane);
        assert!(!input.tick(ms(229)).wake);
        assert!(input.tick(ms(230)).wake);
        assert!(matches!(input.poll(ms(231)), Some(InputSwitch::ToTcp { .. })));
        // A held outage: the lane stays `active` but not `ready`: no return after 2 s.
        link.ready.store(false, Ordering::Relaxed);
        assert_eq!(input.poll(ms(2300)), None);
        assert_eq!(input.poll(ms(6000)), None);
        assert!(!input.latched());
        assert_eq!(input.stats().to_tcp, 1);
    }
}
