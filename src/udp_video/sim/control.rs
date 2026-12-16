//! The relay TCP model (harness/DESIGN.md 2.3): the session stream between host and viewer.
//! In order, never lossy. The delay comes from the run's `Netem` (`relay_down` / `relay_up`,
//! semantics in `netem.rs` and the trace meta's `emulator_semantics`): a message waits out an
//! outage that drops the path (outage 2) and every stall of its direction (`fwd_stall` host to
//! viewer, `rev_stall` viewer to host; on the mobile profiles relay TCP crosses the same radio
//! link as the UDP lane), then arrives `relay_rtt / 2` of the slot later, never before the one
//! sent ahead of it (head-of-line blocking). Host to viewer, a message larger than
//! `netem::RELAY_SERIALIZE_ABOVE` (TCP video after a lane fallback) also takes its transmission
//! time on the downlink bottleneck it shares with the lane's datagrams (one `link_free`), so a
//! fallback neither escapes the holds nor gets a second link's worth of capacity.
//!
//! Lane control markers, offers, key frame requests, per-frame feedback batches, TestDelay and
//! TCP video all travel here, as the real session carries them.
//!
//! b30: the connection-side pieces `server::connection` keeps in modules the simulator cannot
//! reach (`server::lane_input` is private to `server`), rebuilt here with the same rules:
//! - [`RepairDedupe`]: `LaneRepairDedupe`, the lane `Repair` and its TCP `UdpVideoFeedback`
//!   copy acted on once;
//! - [`HostInput`]: `LaneInputState`, lane input applied in order and exactly once across the
//!   `KindInputTcp` / `KindInputUdp` switches, with the early hold and the `InputAck`.

use crate::udp_video::{lane::LaneInputBatch, netem::Netem, packet::InputAck};
use base::message_proto::{udp_video_control, Message};
use hbb_common::protobuf::Message as _;
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

pub struct Link {
    netem: Arc<Mutex<Netem>>,
    t0: Instant,
    /// Host to viewer (large messages take the downlink bottleneck).
    down: bool,
    q: Mutex<LinkState>,
}

#[derive(Default)]
struct LinkState {
    items: VecDeque<(Instant, Arc<Message>)>,
    last: Option<Instant>,
    sent: u64,
    /// Messages sent into a path that never came back before the trace end.
    lost: u64,
}

impl Link {
    /// `netem`: the run's emulator, shared with the proxy (one downlink bottleneck).
    pub fn new(netem: Arc<Mutex<Netem>>, t0: Instant, down: bool) -> Self {
        Self {
            netem,
            t0,
            down,
            q: Mutex::new(LinkState::default()),
        }
    }

    pub fn send(&self, msg: Arc<Message>) {
        let now = Instant::now();
        let bytes = msg.compute_size() as usize;
        let now_us = now.saturating_duration_since(self.t0).as_micros() as u64;
        let at_us = match self.netem.lock() {
            Ok(mut ne) => {
                if self.down {
                    ne.relay_down(now_us, bytes)
                } else {
                    ne.relay_up(now_us)
                }
            }
            Err(_) => return,
        };
        let Ok(mut q) = self.q.lock() else {
            return;
        };
        let Some(at_us) = at_us else {
            q.lost += 1;
            return;
        };
        let mut at = self.t0 + Duration::from_micros(at_us);
        if let Some(last) = q.last {
            at = at.max(last);
        }
        q.last = Some(at);
        q.sent += 1;
        q.items.push_back((at, msg));
    }

    pub fn send_msg(&self, msg: Message) {
        self.send(Arc::new(msg));
    }

    /// The messages that arrived by `now`, in order.
    pub fn poll(&self, now: Instant) -> Vec<Arc<Message>> {
        let Ok(mut q) = self.q.lock() else {
            return Vec::new();
        };
        let mut out = Vec::new();
        while q.items.front().is_some_and(|(at, _)| *at <= now) {
            if let Some((_, m)) = q.items.pop_front() {
                out.push(m);
            }
        }
        out
    }
}

// ---------------------------------------------------------------------------------------------
// b30 `u`: lane / TCP repair dedupe (`server::lane_input::LaneRepairDedupe`).

/// A request's copies are paired within this long (`REPAIR_PAIR_WINDOW`).
pub const REPAIR_PAIR_WINDOW: Duration = Duration::from_secs(1);
const REPAIR_SEEN_MAX: usize = 64;

/// Which way a repair request came.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RepairFrom {
    Lane,
    Tcp,
}

struct SeenRepair {
    from: RepairFrom,
    display: i32,
    first: u32,
    last: u32,
    req_id: u32,
    at: Instant,
}

/// The host acts on the first copy of a repair request; the other route's copy (same display
/// and frame range, same `req_id` when both carry one, within `REPAIR_PAIR_WINDOW`) is dropped.
/// Each request absorbs one copy only, so the viewer's later re-requests are acted on.
#[derive(Default)]
pub struct RepairDedupe {
    seen: VecDeque<SeenRepair>,
    pub dups: u64,
}

impl RepairDedupe {
    /// True: act on the request.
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

    /// Forgets the requests seen (a lane stop); `dups` stays a run total.
    pub fn clear(&mut self) {
        self.seen.clear();
    }
}

// ---------------------------------------------------------------------------------------------
// b30 `i`: the host's lane input state (`server::lane_input::LaneInputState`, B30-SPEC 2.4).

/// Lane events that came before `KindInputUdp`: at most this many ...
pub const EARLY_MAX: usize = 64;
/// ... and this old.
pub const EARLY_AGE: Duration = Duration::from_millis(250);
/// A `KindInputTcp` skip above this is refused (nothing skipped).
pub const SKIP_MAX: u32 = 4096;

#[derive(Clone, Copy, Debug, Default)]
pub struct HostInputStats {
    pub applied_lane: u64,
    pub applied_tcp: u64,
    pub dup: u64,
    pub skipped_tcp: u64,
    pub dropped: u64,
    pub acks: u64,
    pub to_tcp: u64,
    pub to_udp: u64,
}

/// One input stream of a connection: seq `next_seq` is the next to apply. On TCP each input
/// message is the next seq (after the `skip` ones a `KindInputTcp` says the lane already
/// brought); on the lane each batch's events are `first_seq ..`, applied in order, duplicates
/// dropped, a gap held until the viewer's resend fills it.
#[derive(Default)]
pub struct HostInput {
    on_lane: bool,
    next_seq: u32,
    skip: u32,
    early: VecDeque<(Instant, u32, Vec<u8>)>,
    /// (send_us, recv_at) of the newest batch not yet acked.
    ack_due: Option<(u32, Instant)>,
    pub stats: HostInputStats,
}

fn seq_before(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) < 0
}

impl HostInput {
    /// An input message that came on TCP: Some when it is to be applied.
    pub fn on_tcp(&mut self, msg: Message) -> Option<Message> {
        if self.skip > 0 {
            self.skip -= 1;
            self.stats.skipped_tcp += 1;
            return None;
        }
        self.next_seq = self.next_seq.wrapping_add(1);
        self.stats.applied_tcp += 1;
        Some(msg)
    }

    /// `KindInputTcp` / `KindInputUdp` with `input_seq`: the messages to apply now.
    pub fn on_control(&mut self, kind: udp_video_control::Kind, input_seq: u32, now: Instant) -> Vec<Message> {
        match kind {
            udp_video_control::Kind::KindInputTcp => {
                self.stats.to_tcp += 1;
                let skip = self.next_seq.wrapping_sub(input_seq);
                self.skip = if skip <= SKIP_MAX { skip } else { 0 };
                self.on_lane = false;
                self.stats.dropped += self.early.len() as u64;
                self.early.clear();
                self.ack_due = None;
                Vec::new()
            }
            udp_video_control::Kind::KindInputUdp => {
                self.stats.to_udp += 1;
                self.on_lane = true;
                self.skip = 0;
                self.next_seq = input_seq;
                self.release(now)
            }
            _ => Vec::new(),
        }
    }

    /// One lane `Input` datagram: the events to apply now, in order.
    pub fn on_batch(&mut self, b: LaneInputBatch) -> Vec<Message> {
        let now = b.recv_at;
        for (i, ev) in b.events.into_iter().enumerate() {
            let seq = b.first_seq.wrapping_add(i as u32);
            if self.on_lane && seq_before(seq, self.next_seq) {
                self.stats.dup += 1;
                continue;
            }
            if self.early.iter().any(|e| e.1 == seq) {
                self.stats.dup += 1;
                continue;
            }
            if self.early.len() >= EARLY_MAX {
                self.early.pop_front();
                self.stats.dropped += 1;
            }
            self.early.push_back((now, seq, ev));
        }
        if self.on_lane {
            self.ack_due = Some((b.send_us, b.recv_at));
        }
        self.release(now)
    }

    fn release(&mut self, now: Instant) -> Vec<Message> {
        let before = self.early.len();
        self.early
            .retain(|e| now.saturating_duration_since(e.0) <= EARLY_AGE);
        self.stats.dropped += (before - self.early.len()) as u64;
        let mut out = Vec::new();
        if !self.on_lane {
            return out;
        }
        loop {
            let Some(i) = self.early.iter().position(|e| e.1 == self.next_seq) else {
                break;
            };
            if let Some((_, _, bytes)) = self.early.remove(i) {
                self.next_seq = self.next_seq.wrapping_add(1);
                if let Ok(m) = Message::parse_from_bytes(&bytes) {
                    self.stats.applied_lane += 1;
                    out.push(m);
                }
            }
        }
        let next = self.next_seq;
        let before = self.early.len();
        self.early.retain(|e| !seq_before(e.1, next));
        self.stats.dup += (before - self.early.len()) as u64;
        out
    }

    /// The `InputAck` to send after applying a batch, if one is due.
    pub fn take_ack(&mut self, now: Instant) -> Option<InputAck> {
        let (send_us, at) = self.ack_due.take()?;
        self.stats.acks += 1;
        Some(InputAck {
            next_seq: self.next_seq,
            echo_us: send_us,
            hold_us: now.saturating_duration_since(at).as_micros().min(u32::MAX as u128) as u32,
        })
    }

    /// The lane stopped: its queued events go (the viewer replays them on TCP).
    pub fn on_lane_stop(&mut self) {
        self.stats.dropped += self.early.len() as u64;
        self.early.clear();
        self.ack_due = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base::message_proto::MouseEvent;

    fn mouse(x: i32) -> Message {
        let mut m = Message::new();
        m.set_mouse_event(MouseEvent {
            x,
            ..Default::default()
        });
        m
    }

    fn xs(v: &[Message]) -> Vec<i32> {
        v.iter().map(|m| m.mouse_event().x).collect()
    }

    fn batch(first_seq: u32, from_x: i32, n: i32, at: Instant) -> LaneInputBatch {
        LaneInputBatch {
            first_seq,
            send_us: 7,
            recv_at: at,
            events: (0..n)
                .map(|i| mouse(from_x + i).write_to_bytes().unwrap())
                .collect(),
        }
    }

    /// The sim's copy of the lane input rules: TCP then lane then TCP, every event once, in
    /// order, the replay's lane-applied head skipped, early lane events held for `KindInputUdp`.
    #[test]
    fn b30_sim_host_input_exact_across_switches() {
        let t = Instant::now();
        let mut h = HostInput::default();
        let mut got = Vec::new();
        for x in 0..3 {
            got.extend(h.on_tcp(mouse(x)));
        }
        // lane events 3.. arrive before the KindInputUdp marker
        got.extend(h.on_batch(batch(3, 3, 2, t)));
        assert!(got.len() == 3 && h.take_ack(t).is_none());
        got.extend(h.on_control(udp_video_control::Kind::KindInputUdp, 3, t));
        // a resend with one new event: 3, 4 dup, 5 new
        got.extend(h.on_batch(batch(3, 3, 3, t)));
        assert_eq!(h.take_ack(t).map(|a| a.next_seq), Some(6));
        // a gap (7 before 6) is held, then filled
        got.extend(h.on_batch(batch(7, 7, 1, t)));
        got.extend(h.on_batch(batch(6, 6, 2, t)));
        // fallback: the viewer replays from 6 (6, 7 already applied), then 8, 9 on TCP
        got.extend(h.on_control(udp_video_control::Kind::KindInputTcp, 6, t));
        for x in 6..10 {
            got.extend(h.on_tcp(mouse(x)));
        }
        assert_eq!(xs(&got), (0..10).collect::<Vec<_>>());
        assert_eq!(h.stats.skipped_tcp, 2);
    }

    #[test]
    fn b30_sim_repair_dedupe_pairs_once() {
        let t = Instant::now();
        let ms = |m: u64| t + Duration::from_millis(m);
        let mut d = RepairDedupe::default();
        assert!(d.admit(RepairFrom::Lane, 0, 5, 7, 1, ms(0)));
        assert!(!d.admit(RepairFrom::Tcp, 0, 5, 7, 0, ms(40)));
        // the viewer's re-request for the same range is acted on
        assert!(d.admit(RepairFrom::Tcp, 0, 5, 7, 2, ms(300)));
        assert!(!d.admit(RepairFrom::Lane, 0, 5, 7, 2, ms(301)));
        // too late to pair
        assert!(d.admit(RepairFrom::Lane, 3, 1, 1, 6, ms(700)));
        assert!(d.admit(RepairFrom::Tcp, 3, 1, 1, 0, ms(1_800)));
        assert_eq!(d.dups, 2);
    }
}
