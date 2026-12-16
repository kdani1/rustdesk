//! The viewer's io_loop side of one simulated session (harness/DESIGN.md 2.3): the real
//! `ViewerLane` (offers taken through `ViewerLane::accept` with the proxy's V socket as the
//! host), the per-frame feedback `Collector`, the real `Playout` and a decode/present model.
//!
//! Two threads share the state: one blocks on the lane's events (as the io_loop's select wakes
//! on them), one handles the relay model's messages from the host, playout releases, the
//! feedback batches and the 1 s status tick, every millisecond.
//!
//! Decode: lognormal, median `DECODE_MEDIAN_US` (no logged viewer decode distribution exists;
//! NVDEC at 1440p). Present: the 60 Hz grid (`metrics::Presenter`).
//!
//! b30, as io_loop: the offer's caps go to the lane (`set_offered_caps`, so READY echoes them
//! minus `udp-video-viewer-caps-off`); live frames come with their lane timing
//! (`next_ready_timed`) into the feedback (`VideoFeedbackFrame` fields 7-9); the playout
//! decision is the real `playout::decide` with the received fps through `FpsGate` and the viewer
//! flags `p` / `j`, again on every 1 s tick; the 1 ms timer (`viewer_timer_guard`) is held while
//! the lane is live; with `lane-sim-input=Y` a mouse move every `INPUT_EVERY` goes through
//! `LaneInput` (lane or TCP, with the switch markers).

use super::{
    control::Link,
    metrics::{record_presented, Metrics, Presenter, UI_CALLBACK_US},
    scenario::LaneKind,
    Rng,
};
use crate::{
    client::playout::{self, FpsGate, Playout},
    platform::windows_net_priority::{viewer_timer_guard, TimerGuard},
    udp_video::{
        host::{DEFAULT_TIMEOUT, TIMEOUT_RANGE_MS},
        input::{InputRoute, InputSwitch},
        opt,
        viewer::{Accepted, LaneTiming, ViewerEvent, ViewerLane},
    },
    video_feedback::viewer::{Collector, Done},
};
use base::{
    config::keys,
    message_proto::{
        message, misc, udp_video_control, udp_video_offer, Message, Misc, MouseEvent,
        UdpVideoControl, UdpVideoOffer, VideoFrame,
    },
};
use hbb_common::{log, protobuf::Message as _, tokio::sync::mpsc};
use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

const DECODE_MEDIAN_US: f64 = 3000.0;
const DECODE_SIGMA: f64 = 0.3;
/// b30 `i` (`lane-sim-input=Y`): one mouse move this often (a 125 Hz mouse).
pub const INPUT_EVERY: Duration = Duration::from_millis(8);
/// io_loop releases the 1 ms timer after this long without lane traffic.
const TIMER_IDLE: Duration = Duration::from_secs(1);

struct Pend {
    pts: i64,
}

pub struct ViewerSide {
    lane: ViewerLane,
    collector: Collector,
    playout: Playout<Pend>,
    presenter: Presenter,
    rng: Rng,
    to_host: Arc<Link>,
    metrics: Arc<Mutex<Metrics>>,
    t0: Instant,
    kind: LaneKind,
    v_addr: SocketAddr,
    tx: mpsc::UnboundedSender<ViewerEvent>,
    /// Decoded frames waiting for their present (or decode) time before the feedback reports
    /// them: (when, entry).
    done_pending: Vec<(Instant, Done)>,
    game: bool,
    /// b30 `p`: frames that reached the decoder path since the last tick, the gate.
    rx_frames: u32,
    rx_since: Instant,
    fps_gate: FpsGate,
    rx_fps: f32,
    /// b30: the 1 ms timer while the lane is live, and the last lane traffic.
    timer: Option<TimerGuard>,
    lane_seen: Option<Instant>,
    /// b30 `i`: input on, the next move's time, its counter (the MouseEvent's x).
    input_on: bool,
    input_next: Instant,
    input_ctr: i32,
}

pub struct ViewerCfg {
    pub kind: LaneKind,
    pub game: bool,
    pub seed: u64,
    pub t0: Instant,
    pub v_addr: SocketAddr,
    /// b30 `i`: send synthetic input (`lane-sim-input`).
    pub input: bool,
}

impl ViewerSide {
    /// io_loop `sync_playout`: the real decision, with the received fps through the 40/30 fps
    /// gate and the viewer flags `p` and `j` (profile A/B from the host's `Profile`).
    fn sync_playout(&mut self) {
        let flags = self.lane.viewer_flags();
        let mut code = playout::decide(
            playout::SUPPORTED,
            &opt::get_local(keys::OPTION_VIEWER_PLAYOUT),
            self.game,
            self.kind.internet(),
            self.rx_fps,
            flags.playout_all,
        );
        if flags.playout_tune {
            code |= playout::CODE_TUNE_J;
        }
        self.playout.sync(code, 0);
    }

    /// Lane traffic seen: the 1 ms timer is held (io_loop's `LaneTrack`).
    fn lane_traffic(&mut self, now: Instant) {
        self.lane_seen = Some(now);
        if self.timer.is_none() {
            self.timer = viewer_timer_guard();
        }
    }

    /// b30 `i`: the next synthetic mouse move when due, offered to the lane input first.
    fn input_tick(&mut self, now: Instant) {
        if !self.input_on {
            return;
        }
        let Some(li) = self.lane.lane_input() else {
            return;
        };
        while now >= self.input_next {
            self.input_next += INPUT_EVERY;
            let x = self.input_ctr;
            self.input_ctr += 1;
            let mut msg = Message::new();
            msg.set_mouse_event(MouseEvent {
                x,
                ..Default::default()
            });
            let route = li.offer(&msg);
            let t = self.us(now);
            if let Ok(mut m) = self.metrics.lock() {
                m.input_sent(x, t, route == InputRoute::Lane);
            }
            if route == InputRoute::Tcp {
                self.send(msg);
            }
        }
        self.poll_input(now);
    }

    /// b30 `i`: a pending route switch goes to the host on TCP (io_loop `poll_lane_input`).
    fn poll_input(&mut self, now: Instant) {
        let Some(li) = self.lane.lane_input() else {
            return;
        };
        let Some(switch) = li.poll(now) else {
            return;
        };
        let control = |kind: udp_video_control::Kind, input_seq: u32| {
            let mut misc = Misc::new();
            misc.set_udp_video_control(UdpVideoControl {
                kind: kind.into(),
                input_seq,
                ..Default::default()
            });
            let mut msg = Message::new();
            msg.set_misc(misc);
            msg
        };
        match switch {
            InputSwitch::ToTcp { first_seq, replay } => {
                self.send(control(udp_video_control::Kind::KindInputTcp, first_seq));
                for m in replay {
                    self.send(m);
                }
            }
            InputSwitch::ToUdp { first_seq } => {
                self.send(control(udp_video_control::Kind::KindInputUdp, first_seq));
            }
        }
    }
    fn us(&self, t: Instant) -> u64 {
        t.saturating_duration_since(self.t0).as_micros() as u64
    }

    fn at(&self, us: u64) -> Instant {
        self.t0 + Duration::from_micros(us)
    }

    fn send(&self, msg: Message) {
        self.to_host.send_msg(msg);
    }

    /// A lane event (the io_loop's `udp_rx` branch).
    fn on_lane_event(&mut self, ev: ViewerEvent) {
        let now = Instant::now();
        match &ev {
            ViewerEvent::Counts(c) => {
                if let Ok(mut m) = self.metrics.lock() {
                    m.frames_lost += c.frames_lost;
                    m.fec_rec += c.fec_recovered;
                }
                if c.datagrams_received > 0 {
                    self.lane_traffic(now);
                }
            }
            ViewerEvent::Live(_) | ViewerEvent::Tick => self.lane_traffic(now),
            ViewerEvent::Window(w) => {
                if let Ok(mut m) = self.metrics.lock() {
                    m.b30.viewer.add(w);
                }
            }
            _ => {}
        }
        if let Some(msg) = self.lane.on_event(ev) {
            self.send(msg);
        }
        // io_loop polls the lane input after every lane event (`InputWake` among them).
        self.poll_input(now);
        self.feed();
        self.flush_feedback(Instant::now());
    }

    /// `feed_udp_video`, b30: with the lane timing.
    fn feed(&mut self) {
        while let Some(r) = self.lane.next_ready_timed() {
            self.on_video_frame(r.vf, true, Some(r.timing));
        }
    }

    /// `handle_video_frame` up to the decoder: the feedback arrival, then playout.
    fn on_video_frame(&mut self, vf: VideoFrame, udp: bool, timing: Option<LaneTiming>) {
        let now = Instant::now();
        let Some(pts) = crate::client::latency::frame_pts(&vf) else {
            return;
        };
        self.rx_frames += 1;
        let key = crate::udp_video::host::has_key_frame(&vf);
        self.collector.on_arrival(
            &vf,
            now,
            0,
            udp,
            timing.map(|t| t.first_at),
            timing.map(|t| t.assembled_at),
            timing.map(|t| t.lane_frame_id),
        );
        let t = self.us(now);
        if let Ok(mut m) = self.metrics.lock() {
            if let Some(f) = m.frame(pts) {
                f.arrived_us = Some(t);
            }
        }
        self.playout.admit(Pend { pts }, key, Some(pts), now, now);
        self.drain(now);
    }

    /// Takes what playout releases now through decode and present, as the io_loop does:
    /// decode, `recheck`, `wait_release` (modelled by `Presenter` from playout's own due time),
    /// the UI callback. The feedback reports the times the product reports (client.rs):
    /// `decode_end - hold` and `present_end - (hold + release_wait)`, so the host's
    /// `ConnFeedback` and fast estimator see the decoder and the UI, not the playout depth.
    fn drain(&mut self, now: Instant) {
        while let Some((p, _key)) = self.playout.pop_ready(now) {
            let hold = self.playout.hold();
            let rel = self.playout.current_release();
            let decode_us =
                (DECODE_MEDIAN_US * self.rng.lognormal(DECODE_SIGMA)).clamp(800.0, 30_000.0) as u64;
            let pop_us = self.us(now);
            let end_us = self.presenter.decode(pop_us, decode_us);
            self.playout.on_decoded(Duration::from_micros(decode_us));
            let mut show = self.playout.want_output();
            if show {
                show = self.playout.recheck(self.at(end_us));
            }
            let paced = rel
                .filter(|r| r.1)
                .map(|(due, _, half)| (self.us(due), half.as_micros() as u64));
            let pr = self.presenter.present(p.pts, end_us, show, paced);
            if let Ok(mut m) = self.metrics.lock() {
                record_presented(&mut m, &pr, pop_us);
            }
            let decoded = self.at(pr.decoded_us);
            let presented_tick = pr.present_us.map(|p| self.at(p));
            let fb_decoded = decoded.checked_sub(hold).unwrap_or(decoded);
            let fb_presented = pr.release_us.map(|r| {
                let release_wait = Duration::from_micros(r.saturating_sub(pr.decoded_us));
                let present_end = self.at(r + UI_CALLBACK_US);
                present_end
                    .checked_sub(hold + release_wait)
                    .unwrap_or(present_end)
            });
            self.done_pending.push((
                presented_tick.unwrap_or(decoded),
                Done {
                    pts: p.pts,
                    decoded: fb_decoded,
                    presented: fb_presented,
                },
            ));
        }
    }

    /// `flush_video_feedback`: a batch at most every 50 ms, with the frames decoded and shown
    /// by now.
    fn flush_feedback(&mut self, now: Instant) {
        if !self.collector.due(now) {
            return;
        }
        let (counts, lost) = self.lane.take_feedback();
        self.collector.on_udp(&counts, &lost);
        let mut ready = Vec::new();
        self.done_pending.retain(|(at, d)| {
            if *at <= now {
                ready.push(*d);
                false
            } else {
                true
            }
        });
        let done = if ready.is_empty() {
            Vec::new()
        } else {
            vec![(0, ready)]
        };
        if let Some(msg) = self.collector.build(now, done) {
            self.send(msg);
        }
    }

    /// A message from the host over the relay model.
    fn on_host_msg(&mut self, msg: &Message) {
        match &msg.union {
            Some(message::Union::Misc(m)) => match &m.union {
                Some(misc::Union::UdpVideoOffer(o)) => self.on_offer(o),
                Some(misc::Union::UdpVideoControl(c)) => {
                    self.lane.on_control(c);
                    self.feed();
                }
                _ => {}
            },
            Some(message::Union::VideoFrame(vf)) => {
                let t = self.us(Instant::now());
                if let Ok(mut m) = self.metrics.lock() {
                    m.on_wire(t, msg.compute_size() as usize);
                }
                if self.lane.on_tcp_frame(vf) {
                    self.on_video_frame(vf.clone(), false, None);
                }
            }
            Some(message::Union::TestDelay(t)) if !t.from_client => {
                // The io_loop answers the host's probe at once.
                self.send(msg.clone());
            }
            _ => {}
        }
    }

    /// The offer, past the session checks (it is ours by construction): the lane through
    /// `accept` with the proxy's V socket as the host's address.
    fn on_offer(&mut self, o: &UdpVideoOffer) {
        let refuse = |me: &Self, why: String| {
            log::warn!("UDPVIDEO viewer peer=lane-sim refused lane={:016x}: {why}", o.lane_id);
            let mut misc = Misc::new();
            misc.set_udp_video_control(UdpVideoControl {
                kind: udp_video_control::Kind::KindRequestStop.into(),
                lane_id: o.lane_id,
                reason: format!("viewer refused: {why}"),
                ..Default::default()
            });
            let mut msg = Message::new();
            msg.set_misc(misc);
            me.send(msg);
        };
        let Ok(secret) = o.secret.as_ref().try_into() else {
            return refuse(self, format!("secret of {} bytes", o.secret.len()));
        };
        let timeout = Some(o.timeout_ms as u64)
            .filter(|ms| (TIMEOUT_RANGE_MS.0..=TIMEOUT_RANGE_MS.1).contains(ms))
            .map(Duration::from_millis)
            .unwrap_or(DEFAULT_TIMEOUT);
        let a = Accepted {
            local: IpAddr::V4(Ipv4Addr::LOCALHOST),
            host: self.v_addr,
            secret,
            every: o.shadow_every.max(1),
            live: o.mode.enum_value() == Ok(udp_video_offer::Mode::ModeLive),
            timeout,
            fec: o.fec_percent,
            // Internet and forwarded lanes: the candidate first (its local port; the host is
            // given the proxy's), then HELLOs to the proxy.
            wan: self.kind.internet().then(String::new),
        };
        match self.lane.accept(&a, o.lane_id, self.tx.clone()) {
            // b30 (`on_offer`): a b30 host offers its caps (0: a pre-b30 host).
            Ok(_) => self.lane.set_offered_caps(o.caps),
            Err(why) => refuse(self, format!("socket setup failed: {why}")),
        }
    }

    /// Every millisecond on the control thread.
    fn poll(&mut self) {
        let now = Instant::now();
        self.input_tick(now);
        self.drain(now);
        self.flush_feedback(now);
    }

    /// The 1 s status tick: the watchdog, b30 the received fps and the playout decision, the
    /// active caps, the timer guard.
    fn tick(&mut self) {
        let now = Instant::now();
        if let Some(msg) = self.lane.tick() {
            self.send(msg);
        }
        let elapsed = now.saturating_duration_since(self.rx_since).as_secs_f32().max(1e-3);
        let rx = std::mem::take(&mut self.rx_frames) as f32 / elapsed;
        self.rx_since = now;
        self.rx_fps = self.fps_gate.update(rx, now);
        self.sync_playout();
        let caps = self.lane.active_caps();
        if let Ok(mut m) = self.metrics.lock() {
            m.b30.active_last = caps;
            m.b30.active_any |= caps;
        }
        if self
            .lane_seen
            .is_some_and(|t| now.saturating_duration_since(t) >= TIMER_IDLE)
        {
            self.timer = None;
            self.lane_seen = None;
        }
        self.flush_feedback(now);
    }
}

/// Starts the viewer: its state and both threads. Returns the shared state.
pub fn start(
    cfg: ViewerCfg,
    from_host: Arc<Link>,
    to_host: Arc<Link>,
    metrics: Arc<Mutex<Metrics>>,
    stop: Arc<AtomicBool>,
) -> Arc<Mutex<ViewerSide>> {
    let mut lane = ViewerLane::default();
    // A round so the lane has its peer name; its own event channel is not used (offers come
    // through `accept`).
    drop(lane.begin_round("lane-sim", None, None, None));
    let (tx, mut rx) = mpsc::unbounded_channel::<ViewerEvent>();
    let now = Instant::now();
    let mut side = ViewerSide {
        lane,
        collector: Collector::new(now),
        playout: Playout::<Pend>::new(),
        presenter: Presenter::new(),
        rng: Rng::new(cfg.seed ^ 0xdec0_de00_0000_0003),
        to_host,
        metrics,
        t0: cfg.t0,
        kind: cfg.kind,
        v_addr: cfg.v_addr,
        tx,
        done_pending: Vec::new(),
        game: cfg.game,
        rx_frames: 0,
        rx_since: now,
        fps_gate: FpsGate::default(),
        rx_fps: 0.0,
        timer: None,
        lane_seen: None,
        input_on: cfg.input,
        input_next: now + Duration::from_secs(1),
        input_ctr: 0,
    };
    side.sync_playout();
    let st = Arc::new(Mutex::new(side));
    {
        let st = st.clone();
        let _ = std::thread::Builder::new()
            .name("sim-viewer-events".to_owned())
            .spawn(move || {
                while let Some(ev) = rx.blocking_recv() {
                    match st.lock() {
                        Ok(mut v) => v.on_lane_event(ev),
                        Err(_) => return,
                    }
                }
            });
    }
    {
        let st = st.clone();
        let _ = std::thread::Builder::new()
            .name("sim-viewer-loop".to_owned())
            .spawn(move || {
                let mut next_tick = Instant::now() + Duration::from_secs(1);
                let mut late: Vec<u32> = Vec::with_capacity(4096);
                let mut want: Option<Instant> = None;
                let metrics = st.lock().ok().map(|v| v.metrics.clone());
                let flush = |late: &mut Vec<u32>| {
                    if let Some(m) = metrics.as_ref() {
                        if let Ok(mut m) = m.lock() {
                            m.loop_late_us.append(late);
                        }
                    }
                };
                while !stop.load(Ordering::Relaxed) {
                    let now = Instant::now();
                    if let Some(w) = want.take() {
                        late.push(now.saturating_duration_since(w).as_micros().min(u32::MAX as u128) as u32);
                        if late.len() >= 4096 {
                            flush(&mut late);
                        }
                    }
                    let msgs = from_host.poll(now);
                    if let Ok(mut v) = st.lock() {
                        for m in msgs {
                            v.on_host_msg(&m);
                        }
                        v.poll();
                        if now >= next_tick {
                            next_tick += Duration::from_secs(1);
                            v.tick();
                        }
                    }
                    want = Some(Instant::now() + Duration::from_millis(1));
                    std::thread::sleep(Duration::from_millis(1));
                }
                flush(&mut late);
                if let Ok(mut v) = st.lock() {
                    if let Some(s) = v.lane.lane_input().map(|i| i.stats()) {
                        if v.input_on {
                            if let Ok(mut m) = v.metrics.lock() {
                                m.b30.viewer_input = Some(s);
                            }
                        }
                    }
                    v.timer = None;
                    v.lane.end_round();
                }
            });
    }
    st
}
