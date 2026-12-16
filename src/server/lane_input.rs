//! b30 `i`, host side: lane input put back in one ordered stream with the TCP input (B30-SPEC
//! 1.3 "`i` input over the lane", 2.4 `KindInputTcp` / `KindInputUdp`, 3 "Area 1").
//!
//! The lane's receive thread hands `LaneInputBatch`es to the connection; the connection asks
//! `on_batch` for the messages to apply, in order and deduplicated, and passes each to its
//! shared `on_input_message`, so permission, primary-viewer and audit checks stay in one place.
//! `on_control` handles the two switch kinds; `skip_tcp` says whether a TCP input message was
//! already applied from the lane.
//!
//! Rules (the viewer's side is `udp_video::input`):
//! - Every input message of the viewer (`udp_video::input::is_lane_input`) has a seq, on the lane
//!   and on TCP alike. The host starts on TCP and applies lane input only between a
//!   `KindInputUdp` and the next `KindInputTcp`.
//! - On the lane: events before `next_seq` are duplicates; the one at `next_seq` is applied;
//!   later ones wait for the gap (at most `EARLY_MAX` events, `EARLY_AGE` old).
//! - `KindInputTcp{input_seq}`: the TCP input messages after it start at `input_seq`; the first
//!   `next_seq - input_seq` of them were applied from the lane and are skipped. Lane input is
//!   held from then on (not applied) until `KindInputUdp`.
//! - `KindInputUdp{input_seq}`: `next_seq = input_seq`; held events from there on are applied.
//! - Nothing is lost by dropping a held event: the viewer forgets an event only on an
//!   `InputAck` past it, so it resends it on the lane or replays it on TCP.
//! - A lane event that is not an input message is counted (the viewer gave it a seq) and never
//!   applied.

use crate::udp_video::{input::is_lane_input, lane::LaneInputBatch, packet::InputAck};
use base::message_proto::{udp_video_control::Kind, Message};
use hbb_common::protobuf::Message as _;
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

/// Lane events held for a gap or for `KindInputUdp`, at most.
pub const EARLY_MAX: usize = 64;
/// A held lane event is dropped this long after it arrived.
pub const EARLY_AGE: Duration = Duration::from_millis(250);
/// A `KindInputTcp` claiming more lane events applied than this is a protocol error: nothing is
/// skipped (a repeated input is less harmful than a lost one, e.g. a key-up).
pub const SKIP_MAX: u32 = 4096;
/// A lane `Repair` and the TCP request of the same loss arrive within this of each other.
pub const REPAIR_PAIR_WINDOW: Duration = Duration::from_secs(1);
/// Unpaired repair requests remembered, at most.
const REPAIR_SEEN_MAX: usize = 64;

/// `a` comes before `b` in wrapping seq order.
fn seq_before(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) < 0
}

#[derive(Debug)]
struct Held {
    seq: u32,
    /// None: not an input message (counted, never applied).
    msg: Option<Message>,
    at: Instant,
}

/// Counters since the connection began.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LaneInputStats {
    /// Lane events applied.
    pub applied: u64,
    /// Lane events already applied (resends, duplicates).
    pub dup: u64,
    /// Held lane events dropped (age, limit, older than a `KindInputUdp`, a switch to TCP, a lane
    /// stop).
    pub dropped: u64,
    /// Lane events that were no input message (or did not parse).
    pub refused: u64,
    /// TCP input messages skipped after a `KindInputTcp`.
    pub skipped_tcp: u64,
    pub to_tcp: u64,
    pub to_udp: u64,
}

#[derive(Debug, Default)]
pub struct LaneInputState {
    /// Between `KindInputUdp` and the next `KindInputTcp`.
    lane: bool,
    next_seq: u32,
    /// TCP input messages still to skip after `KindInputTcp`.
    skip: u32,
    /// Sorted by seq (wrapping), no two alike.
    held: VecDeque<Held>,
    /// The ack due after the messages of the last `on_batch` / `on_control` are applied:
    /// `(next_seq, echo_us, received)`.
    ack: Option<(u32, u32, Instant)>,
    /// `send_us` and arrival of the newest batch, for the ack after `KindInputUdp`.
    last_batch: Option<(u32, Instant)>,
    stats: LaneInputStats,
}

impl LaneInputState {
    pub fn new() -> Self {
        Self::default()
    }

    /// The batch's messages not applied yet, in seq order.
    pub fn on_batch(&mut self, b: LaneInputBatch) -> Vec<Message> {
        self.on_batch_at(b, Instant::now())
    }

    pub(crate) fn on_batch_at(&mut self, b: LaneInputBatch, now: Instant) -> Vec<Message> {
        self.prune(now);
        let mut out = Vec::new();
        let (first, send_us, recv_at) = (b.first_seq, b.send_us, b.recv_at);
        self.last_batch = Some((send_us, recv_at));
        for (k, bytes) in b.events.into_iter().enumerate() {
            let seq = first.wrapping_add(k as u32);
            if self.lane && seq_before(seq, self.next_seq) {
                self.stats.dup += 1;
                continue;
            }
            let msg = self.parse(&bytes);
            if self.lane && seq == self.next_seq {
                self.apply(msg, &mut out);
                self.release(&mut out);
            } else {
                self.hold(seq, msg, recv_at);
            }
        }
        if self.lane {
            self.ack = Some((self.next_seq, send_us, recv_at));
        }
        out
    }

    /// `KindInputTcp` / `KindInputUdp` with their `input_seq`: messages released by the switch.
    pub fn on_control(&mut self, kind: Kind, input_seq: u32) -> Vec<Message> {
        self.on_control_at(kind, input_seq, Instant::now())
    }

    pub(crate) fn on_control_at(
        &mut self,
        kind: Kind,
        input_seq: u32,
        now: Instant,
    ) -> Vec<Message> {
        match kind {
            Kind::KindInputTcp => {
                self.stats.to_tcp += 1;
                let applied = self.next_seq.wrapping_sub(input_seq);
                self.skip = if !self.lane {
                    // Already on TCP (a repeated marker): nothing came from the lane since.
                    0
                } else if applied as i32 >= 0 && applied <= SKIP_MAX {
                    applied
                } else {
                    hbb_common::log::warn!(
                        "UDPVIDEO host lane input to tcp at seq {input_seq} but next_seq {}: nothing skipped",
                        self.next_seq
                    );
                    0
                };
                self.lane = false;
                // Events past a gap are in the viewer's replay.
                self.drop_held(|_| true);
                self.ack = None;
                Vec::new()
            }
            Kind::KindInputUdp => {
                self.stats.to_udp += 1;
                self.prune(now);
                if self.skip != 0 {
                    hbb_common::log::debug!(
                        "UDPVIDEO host lane input to lane with {} TCP messages left to skip",
                        self.skip
                    );
                }
                self.skip = 0;
                self.lane = true;
                self.next_seq = input_seq;
                // Older ones are stale resends of an earlier lane period.
                self.drop_held(|seq| seq_before(seq, input_seq));
                let mut out = Vec::new();
                self.release(&mut out);
                self.ack = match self.last_batch {
                    Some((echo, at)) if !out.is_empty() => Some((self.next_seq, echo, at)),
                    _ => None,
                };
                out
            }
            _ => Vec::new(),
        }
    }

    /// Called for each TCP input message: true when it was already applied from the lane.
    pub fn skip_tcp(&mut self) -> bool {
        if self.skip > 0 {
            self.skip -= 1;
            self.stats.skipped_tcp += 1;
            true
        } else {
            false
        }
    }

    /// The next lane input seq the host expects.
    pub fn next_seq(&self) -> u32 {
        self.next_seq
    }

    /// Lane input is applied now (between `KindInputUdp` and `KindInputTcp`).
    pub fn on_lane(&self) -> bool {
        self.lane
    }

    /// The `InputAck` to send after the messages of the last `on_batch` (or of a
    /// `KindInputUdp`) are applied, once.
    pub fn take_ack(&mut self, now: Instant) -> Option<InputAck> {
        let (next_seq, echo_us, at) = self.ack.take()?;
        Some(InputAck {
            next_seq,
            echo_us,
            hold_us: now
                .saturating_duration_since(at)
                .as_micros()
                .min(u32::MAX as u128) as u32,
        })
    }

    /// The lane stopped: held events and a pending ack go (the viewer replays what it has not
    /// seen acked on TCP after its `KindInputTcp`).
    pub fn on_lane_stop(&mut self) {
        self.drop_held(|_| true);
        self.ack = None;
        self.last_batch = None;
    }

    pub fn stats(&self) -> LaneInputStats {
        self.stats
    }

    fn parse(&mut self, bytes: &[u8]) -> Option<Message> {
        match Message::parse_from_bytes(bytes) {
            Ok(m) if is_lane_input(&m) => Some(m),
            _ => {
                self.stats.refused += 1;
                if self.stats.refused == 1 {
                    hbb_common::log::warn!(
                        "UDPVIDEO host lane input: an event that is no input message ({} bytes) is not applied",
                        bytes.len()
                    );
                }
                None
            }
        }
    }

    /// The event at `next_seq`.
    fn apply(&mut self, msg: Option<Message>, out: &mut Vec<Message>) {
        self.next_seq = self.next_seq.wrapping_add(1);
        if let Some(m) = msg {
            self.stats.applied += 1;
            out.push(m);
        }
    }

    /// Held events from `next_seq` on, while consecutive.
    fn release(&mut self, out: &mut Vec<Message>) {
        while let Some(h) = self.held.front() {
            if seq_before(h.seq, self.next_seq) {
                self.held.pop_front();
                self.stats.dup += 1;
            } else if h.seq == self.next_seq {
                let h = self.held.pop_front().expect("front");
                self.apply(h.msg, out);
            } else {
                break;
            }
        }
    }

    fn hold(&mut self, seq: u32, msg: Option<Message>, at: Instant) {
        let pos = self
            .held
            .iter()
            .position(|h| !seq_before(h.seq, seq))
            .unwrap_or(self.held.len());
        if self.held.get(pos).is_some_and(|h| h.seq == seq) {
            self.stats.dup += 1;
            return;
        }
        self.held.insert(pos, Held { seq, msg, at });
        if self.held.len() > EARLY_MAX {
            // On the lane keep what is nearest the gap; on TCP the newest (the oldest are the
            // likeliest stale resends of the last lane period).
            if self.lane {
                self.held.pop_back();
            } else {
                self.held.pop_front();
            }
            self.stats.dropped += 1;
        }
    }

    fn prune(&mut self, now: Instant) {
        let before = self.held.len();
        self.held
            .retain(|h| now.saturating_duration_since(h.at) <= EARLY_AGE);
        self.stats.dropped += (before - self.held.len()) as u64;
    }

    fn drop_held(&mut self, which: impl Fn(u32) -> bool) {
        let before = self.held.len();
        self.held.retain(|h| !which(h.seq));
        self.stats.dropped += (before - self.held.len()) as u64;
    }
}

/// Which way a repair request came.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RepairFrom {
    Lane,
    Tcp,
}

#[derive(Debug)]
struct SeenRepair {
    from: RepairFrom,
    display: i32,
    first: u32,
    last: u32,
    req_id: u32,
    at: Instant,
}

/// b30 `u`: the viewer sends each repair request twice, on the lane (`Repair`, already
/// deduplicated there by `req_id`) and on TCP (`UdpVideoFeedback`). The host acts on the first
/// copy to arrive; the other route's copy of the same request (same display and frame range,
/// same `req_id` when both carry one, within `REPAIR_PAIR_WINDOW`) is dropped. Each request
/// absorbs one copy only, so a later request for the same range (the viewer asking again) is
/// acted on.
#[derive(Debug, Default)]
pub struct LaneRepairDedupe {
    seen: VecDeque<SeenRepair>,
    dups: u64,
}

impl LaneRepairDedupe {
    /// True: act on the request. False: it is the other route's copy of one acted on.
    pub fn admit(
        &mut self,
        from: RepairFrom,
        display: i32,
        first: u32,
        last: u32,
        req_id: u32,
        now: Instant,
    ) -> bool {
        self.seen
            .retain(|s| now.saturating_duration_since(s.at) <= REPAIR_PAIR_WINDOW);
        if let Some(i) = self.seen.iter().position(|s| {
            s.from != from
                && s.display == display
                && s.first == first
                && s.last == last
                && (s.req_id == 0 || req_id == 0 || s.req_id == req_id)
        }) {
            self.seen.remove(i);
            self.dups += 1;
            return false;
        }
        if self.seen.len() >= REPAIR_SEEN_MAX {
            self.seen.pop_front();
        }
        self.seen.push_back(SeenRepair {
            from,
            display,
            first,
            last,
            req_id,
            at: now,
        });
        true
    }

    /// Copies dropped so far.
    pub fn dups(&self) -> u64 {
        self.dups
    }

    pub fn clear(&mut self) {
        self.seen.clear();
    }
}

#[cfg(test)]
mod b30_tests {
    use super::*;
    use crate::udp_video::input::{InputLink, InputRoute, InputSwitch, LaneInput};
    use base::message_proto::{message, Clipboard, KeyEvent, MouseEvent};
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    };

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
            press: down,
            ..Default::default()
        });
        m
    }

    fn x_of(m: &Message) -> i32 {
        match &m.union {
            Some(message::Union::MouseEvent(e)) => e.x,
            _ => panic!("not a mouse event: {m:?}"),
        }
    }

    fn bytes(m: &Message) -> Vec<u8> {
        m.write_to_bytes().unwrap()
    }

    fn batch(first_seq: u32, msgs: &[Message], at: Instant) -> LaneInputBatch {
        LaneInputBatch {
            first_seq,
            send_us: first_seq * 10,
            recv_at: at,
            events: msgs.iter().map(bytes).collect(),
        }
    }

    /// The viewer's lane end: datagrams it sent, and whether the lane is up.
    struct Link {
        active: AtomicBool,
        sent: Mutex<Vec<(u32, Vec<Vec<u8>>)>>,
    }

    impl Link {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                active: AtomicBool::new(true),
                sent: Mutex::new(Vec::new()),
            })
        }
        fn take(&self) -> Vec<(u32, Vec<Vec<u8>>)> {
            std::mem::take(&mut *self.sent.lock().unwrap())
        }
    }

    impl InputLink for Link {
        fn active(&self) -> bool {
            self.active.load(Ordering::Relaxed)
        }
        fn max_inner(&self) -> usize {
            998
        }
        fn send(&self, first_seq: u32, events: &[Vec<u8>]) {
            self.sent.lock().unwrap().push((first_seq, events.to_vec()));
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

    /// The host side of the TCP stream: markers through `on_control`, input through
    /// `skip_tcp` (as `Connection::on_message` does).
    fn host_tcp(host: &mut LaneInputState, item: Tcp, now: Instant, applied: &mut Vec<Message>) {
        match item {
            Tcp::Switch(InputSwitch::ToTcp { first_seq, replay }) => {
                applied.extend(host.on_control_at(Kind::KindInputTcp, first_seq, now));
                for m in replay {
                    if !host.skip_tcp() {
                        applied.push(m);
                    }
                }
            }
            Tcp::Switch(InputSwitch::ToUdp { first_seq }) => {
                applied.extend(host.on_control_at(Kind::KindInputUdp, first_seq, now));
            }
            Tcp::Input(m) => {
                if !host.skip_tcp() {
                    applied.push(m);
                }
            }
        }
    }

    /// The viewer's real `LaneInput` against this host state: 25% loss both ways on the lane,
    /// the lane reordered (5..30 ms one way) and slower or faster than TCP (10..60 ms, in
    /// order), bursts of mouse events every 2 ms, blackouts that make the viewer fall back on
    /// age, and two lane deaths (the host's lane stops, in-flight datagrams are lost). Every
    /// event reaches the host exactly once and in order, through both switch directions (the
    /// viewer's latch, 3 fallbacks in 60 s, may end the switching early; the order holds
    /// either way).
    #[test]
    fn b30_conn_lane_input_no_loss_dup_or_reorder_across_switches() {
        for seed in [
            0x9E37_79B9_7F4A_7C15u64,
            0x1234_5678_9ABC_DEF1,
            0xDEAD_BEEF_CAFE_F00D,
        ] {
            let t0 = Instant::now();
            let ms = |n: u64| t0 + Duration::from_millis(n);
            let link = Link::new();
            let input = LaneInput::new();
            input.set_link(Some(link.clone()));
            let mut host = LaneInputState::new();
            let mut rng = Rng(seed);
            let mut lane_up: Vec<(u64, u32, Vec<Vec<u8>>)> = Vec::new();
            let mut lane_down: Vec<(u64, InputAck)> = Vec::new();
            let mut tcp: VecDeque<(u64, Tcp)> = VecDeque::new();
            let mut tcp_last = 0u64;
            let mut applied: Vec<Message> = Vec::new();
            let mut sent = 0i32;
            let mut on_lane = 0;
            let blackout = |t: u64| (3_000..3_250).contains(&t) || (9_000..9_300).contains(&t);
            let dead = |t: u64| (5_000..5_400).contains(&t) || (12_000..12_100).contains(&t);
            for t in 0..16_000u64 {
                let now = ms(t);
                let was_active = link.active.swap(!dead(t), Ordering::Relaxed);
                if was_active && dead(t) {
                    // The host's lane stops: what was on the way is gone with it.
                    host.on_lane_stop();
                    lane_up.clear();
                    lane_down.clear();
                }
                if t % 2 == 0 && t % 700 < 150 {
                    let m = mouse(sent);
                    sent += 1;
                    match input.offer_at(&m, now) {
                        InputRoute::Tcp => {
                            tcp_last = tcp_last.max(t + 10 + rng.next() % 50);
                            tcp.push_back((tcp_last, Tcp::Input(m)));
                        }
                        InputRoute::Lane => on_lane += 1,
                    }
                }
                if let Some(s) = input.poll(now) {
                    tcp_last = tcp_last.max(t + 10 + rng.next() % 50);
                    tcp.push_back((tcp_last, Tcp::Switch(s)));
                }
                input.tick(now);
                for (first, events) in link.take() {
                    if !rng.chance(250) && !blackout(t) && !dead(t) {
                        lane_up.push((t + 5 + rng.next() % 25, first, events));
                    }
                }
                lane_up.sort_by_key(|(at, _, _)| *at);
                while lane_up.first().is_some_and(|(at, _, _)| *at <= t) {
                    let (_, first, events) = lane_up.remove(0);
                    let b = LaneInputBatch {
                        first_seq: first,
                        send_us: t as u32,
                        recv_at: now,
                        events,
                    };
                    applied.extend(host.on_batch_at(b, now));
                    if let Some(ack) = host.take_ack(now) {
                        if !rng.chance(250) && !blackout(t) {
                            lane_down.push((t + 5 + rng.next() % 25, ack));
                        }
                    }
                }
                lane_down.sort_by_key(|(at, _)| *at);
                while lane_down.first().is_some_and(|(at, _)| *at <= t) {
                    let (_, ack) = lane_down.remove(0);
                    input.on_ack(ack, now);
                }
                while tcp.front().is_some_and(|(at, _)| *at <= t) {
                    let (_, item) = tcp.pop_front().unwrap();
                    host_tcp(&mut host, item, now, &mut applied);
                    if let Some(ack) = host.take_ack(now) {
                        lane_down.push((t + 10, ack));
                    }
                }
            }
            // Drain: the lane up, no loss, until everything is delivered.
            link.active.store(true, Ordering::Relaxed);
            for t in 16_000..20_000u64 {
                let now = ms(t);
                if let Some(s) = input.poll(now) {
                    host_tcp(&mut host, Tcp::Switch(s), now, &mut applied);
                }
                input.tick(now);
                for (first, events) in link.take() {
                    let b = LaneInputBatch {
                        first_seq: first,
                        send_us: 0,
                        recv_at: now,
                        events,
                    };
                    applied.extend(host.on_batch_at(b, now));
                    if let Some(ack) = host.take_ack(now) {
                        input.on_ack(ack, now);
                    }
                }
                while let Some((_, item)) = tcp.pop_front() {
                    host_tcp(&mut host, item, now, &mut applied);
                }
            }
            let xs: Vec<i32> = applied.iter().map(x_of).collect();
            let want: Vec<i32> = (0..sent).collect();
            assert_eq!(xs.len(), want.len(), "seed {seed:x}: count");
            assert_eq!(xs, want, "seed {seed:x}: every event once, in order");
            let v = input.stats();
            let h = host.stats();
            assert!(on_lane > 200, "seed {seed:x}: lane carried {on_lane}");
            assert!(
                v.to_tcp >= 2 && v.to_udp >= 2,
                "seed {seed:x}: switches {v:?}"
            );
            assert_eq!((h.to_tcp, h.to_udp), (v.to_tcp, v.to_udp), "seed {seed:x}");
            assert!(h.applied > 100 && h.dup > 0, "seed {seed:x}: host {h:?}");
            assert_eq!(h.refused, 0);
        }
    }

    /// A key held down over the lane when the lane dies: its key-up reaches the host over TCP
    /// (the viewer's replay), once, whether the lane copy of the key-up was lost or applied
    /// with its ack lost.
    #[test]
    fn b30_conn_key_held_at_lane_death_gets_key_up_over_tcp() {
        for up_applied_on_lane in [false, true] {
            let t0 = Instant::now();
            let ms = |n: u64| t0 + Duration::from_millis(n);
            let link = Link::new();
            let input = LaneInput::new();
            input.set_link(Some(link.clone()));
            let mut host = LaneInputState::new();
            let mut applied = Vec::new();
            let Some(InputSwitch::ToUdp { first_seq }) = input.poll(ms(0)) else {
                panic!("the viewer goes to the lane");
            };
            applied.extend(host.on_control_at(Kind::KindInputUdp, first_seq, ms(5)));
            assert_eq!(input.offer_at(&key(true), ms(10)), InputRoute::Lane);
            for (first, events) in link.take() {
                let b = LaneInputBatch {
                    first_seq: first,
                    send_us: 0,
                    recv_at: ms(20),
                    events,
                };
                applied.extend(host.on_batch_at(b, ms(20)));
                input.on_ack(host.take_ack(ms(20)).unwrap(), ms(30));
            }
            assert_eq!(applied, vec![key(true)]);
            assert_eq!(input.offer_at(&key(false), ms(500)), InputRoute::Lane);
            for (first, events) in link.take() {
                if up_applied_on_lane {
                    // Applied, but its ack is lost with the lane.
                    let b = LaneInputBatch {
                        first_seq: first,
                        send_us: 0,
                        recv_at: ms(510),
                        events,
                    };
                    applied.extend(host.on_batch_at(b, ms(510)));
                    let _ = host.take_ack(ms(510));
                }
            }
            // The lane dies with the key-up unacked.
            link.active.store(false, Ordering::Relaxed);
            host.on_lane_stop();
            input.tick(ms(520));
            let Some(InputSwitch::ToTcp { first_seq, replay }) = input.poll(ms(530)) else {
                panic!("the viewer falls back to TCP");
            };
            assert_eq!(replay, vec![key(false)]);
            applied.extend(host.on_control_at(Kind::KindInputTcp, first_seq, ms(560)));
            for m in replay {
                if !host.skip_tcp() {
                    applied.push(m);
                }
            }
            assert_eq!(
                applied,
                vec![key(true), key(false)],
                "key-up applied once (lane copy applied: {up_applied_on_lane})"
            );
            // Later input goes on TCP and is applied.
            assert_eq!(input.offer_at(&key(true), ms(600)), InputRoute::Tcp);
            assert!(!host.skip_tcp());
        }
    }

    #[test]
    fn b30_conn_lane_input_order_dedupe_and_bounds() {
        let t0 = Instant::now();
        let ms = |n: u64| t0 + Duration::from_millis(n);
        let mut h = LaneInputState::new();
        let m: Vec<Message> = (0..200).map(mouse).collect();
        // Before any KindInputUdp nothing on the lane is applied, only held.
        assert!(h
            .on_batch_at(batch(10, &m[10..12], ms(0)), ms(0))
            .is_empty());
        assert!(h.take_ack(ms(0)).is_none());
        // Early events (10, 11) are applied once the switch says the lane starts at 10.
        let out = h.on_control_at(Kind::KindInputUdp, 10, ms(5));
        assert_eq!(out.iter().map(x_of).collect::<Vec<_>>(), vec![10, 11]);
        assert_eq!(h.take_ack(ms(5)).map(|a| a.next_seq), Some(12));
        // A gap: 14 waits for 12 and 13; 11 is a duplicate.
        assert!(h
            .on_batch_at(batch(14, &m[14..15], ms(6)), ms(6))
            .is_empty());
        assert_eq!(h.take_ack(ms(6)).map(|a| a.next_seq), Some(12));
        let out = h.on_batch_at(batch(11, &m[11..14], ms(7)), ms(7));
        assert_eq!(out.iter().map(x_of).collect::<Vec<_>>(), vec![12, 13, 14]);
        let ack = h.take_ack(ms(9)).unwrap();
        assert_eq!((ack.next_seq, ack.echo_us, ack.hold_us), (15, 110, 2_000));
        assert_eq!(h.next_seq(), 15);
        assert_eq!(h.stats().dup, 1);
        // Held past a gap at most EARLY_MAX events and EARLY_AGE.
        for k in 0..(EARLY_MAX as u32 + 10) {
            let s = 20 + k as usize;
            h.on_batch_at(batch(s as u32, &m[s..s + 1], ms(10)), ms(10));
        }
        assert_eq!(h.held.len(), EARLY_MAX);
        assert_eq!(h.held.front().unwrap().seq, 20, "nearest the gap kept");
        h.on_batch_at(batch(15, &m[15..16], ms(300)), ms(300));
        assert!(h.held.is_empty(), "aged out");
        // A non-input message on the lane is counted, never applied.
        let mut clip = Message::new();
        clip.set_clipboard(Clipboard::default());
        let out = h.on_batch_at(batch(16, &[clip, mouse(17)], ms(301)), ms(301));
        assert_eq!(out.iter().map(x_of).collect::<Vec<_>>(), vec![17]);
        assert_eq!((h.next_seq(), h.stats().refused), (18, 1));
        let garbage = LaneInputBatch {
            first_seq: 18,
            send_us: 0,
            recv_at: ms(302),
            events: vec![vec![0xff, 0xff, 0xff]],
        };
        assert!(h.on_batch_at(garbage, ms(302)).is_empty());
        assert_eq!((h.next_seq(), h.stats().refused), (19, 2));
        // KindInputTcp: 19 applied from the lane, the replay starts at 17: skip two.
        let _ = h.on_control_at(Kind::KindInputTcp, 17, ms(310));
        assert!(h.skip_tcp() && h.skip_tcp() && !h.skip_tcp());
        // A marker that claims the future skips nothing.
        let mut h2 = LaneInputState::new();
        h2.on_control_at(Kind::KindInputUdp, 5, ms(0));
        h2.on_control_at(Kind::KindInputTcp, 9, ms(1));
        assert!(!h2.skip_tcp());
        // Wrapping seqs.
        let mut h3 = LaneInputState::new();
        h3.on_control_at(Kind::KindInputUdp, u32::MAX - 1, ms(0));
        let b = LaneInputBatch {
            first_seq: u32::MAX - 1,
            send_us: 0,
            recv_at: ms(1),
            events: m[0..4].iter().map(bytes).collect(),
        };
        assert_eq!(h3.on_batch_at(b, ms(1)).len(), 4);
        assert_eq!(h3.next_seq(), 2);
    }

    #[test]
    fn b30_conn_repair_dedupe_pairs_lane_and_tcp_once() {
        let t0 = Instant::now();
        let ms = |n: u64| t0 + Duration::from_millis(n);
        let mut d = LaneRepairDedupe::default();
        // Lane first, then the TCP copy (no req_id on TCP): one action.
        assert!(d.admit(RepairFrom::Lane, 0, 5, 7, 1, ms(0)));
        assert!(!d.admit(RepairFrom::Tcp, 0, 5, 7, 0, ms(40)));
        // The viewer asks again for the same range: acted on again, its copy dropped.
        assert!(d.admit(RepairFrom::Tcp, 0, 5, 7, 2, ms(300)));
        assert!(!d.admit(RepairFrom::Lane, 0, 5, 7, 2, ms(301)));
        // A different req_id on both sides is another request.
        assert!(d.admit(RepairFrom::Lane, 0, 9, 9, 3, ms(400)));
        assert!(d.admit(RepairFrom::Tcp, 0, 9, 9, 4, ms(401)));
        // Another display or range is another request.
        assert!(d.admit(RepairFrom::Lane, 1, 20, 21, 5, ms(500)));
        assert!(d.admit(RepairFrom::Tcp, 1, 20, 22, 0, ms(500)));
        // Same route twice (TCP asking again) is not paired with itself.
        assert!(d.admit(RepairFrom::Tcp, 2, 1, 1, 0, ms(600)));
        assert!(d.admit(RepairFrom::Tcp, 2, 1, 1, 0, ms(610)));
        // Too late to be a copy.
        assert!(d.admit(RepairFrom::Lane, 3, 1, 1, 6, ms(700)));
        assert!(d.admit(RepairFrom::Tcp, 3, 1, 1, 0, ms(1_800)));
        assert_eq!(d.dups(), 2);
    }
}
