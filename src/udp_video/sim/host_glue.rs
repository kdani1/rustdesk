//! The host's connection side of one simulated session (harness/DESIGN.md 2.3): what
//! `server::connection` does around a live lane, copied call for call where it matters.
//!
//! - The video branch (`HostVideo::on_video`, on the capture thread): `VideoTap::route`, the
//!   send log, the fast ABR's lane or TCP hooks, markers and TCP video onto the relay model,
//!   "fetched" at dequeue for TCP frames.
//! - The connection loop (`HostSide::run`, its own thread): viewer messages from the relay
//!   model (READY, CANDIDATE, REQUEST_STOP, key frame requests, per-frame feedback, TestDelay
//!   replies), the 1 s timer (fast ABR gate and `on_second`, `udp_video_check`,
//!   `video_feedback_second` with the `VFB host` line), the 1 s TestDelay probe into the real
//!   `VIDEO_QOS`, lane stops and the retry backoff.
//! - The lane starts as the scenario says (`start`, `start_wan` or `start_fwd`) on 127.0.0.1;
//!   its datagrams go to the proxy, whose H port stands in for the viewer's NAT mapping (the
//!   CANDIDATE port).
//! - b30, as connection.rs: an internet or forwarded lane offers the caps of a viewer at
//!   `lane-sim-viewer-version` (default 8, `Params::with_offer_caps`; a LAN offer stays b27),
//!   registers `LiveHooksB30` once when it offered caps, stores the READY echo within the offer
//!   (`set_negotiated_caps`), takes lane `Repair`s through the same dedupe as the TCP request
//!   (`control::RepairDedupe`), applies lane and TCP input (`control::HostInput`, with the
//!   `InputAck`), restamps the send log on `first_tx`, and forgets the connection at the end.

use super::{
    control::{HostInput, Link, RepairDedupe, RepairFrom},
    metrics::{KbpsSample, Metrics},
    proxy::Proxy,
    scenario::LaneKind,
    source::{EncoderCtl, KBPS_PER_RATIO, DISPLAY},
};
use crate::{
    server::{
        video_qos::{fast, WanCaps},
        video_service::VIDEO_QOS,
    },
    udp_video::{
        caps::{CAP_ALL, CAP_REPAIR},
        host::{
            self as udp, LaneInputBatch, LaneRepair, LaneSignal, LaneTune, LiveHooks,
            LiveHooksB30, Mode, Params, Repair, UdpVideoHost, VideoTap,
        },
        opt,
    },
    video_feedback::host::{ConnFeedback, SendLog},
};
use base::{
    config::keys,
    message_proto::{
        message, misc, udp_video_control, Message, Misc, TestDelay, UdpVideoControl,
        UdpVideoFeedback, UdpVideoOffer, VideoFeedback,
    },
};
use hbb_common::{log, tokio::sync::mpsc};
use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

fn lo() -> IpAddr {
    IpAddr::V4(Ipv4Addr::LOCALHOST)
}

/// The viewer's login on the shared `VIDEO_QOS`, as connection.rs and the video service do it:
/// one display whose encoder takes kbps along the curve `KBPS_PER_RATIO` x ratio, custom quality
/// 100 (ratio 2.0, the logged 4804 kbps), custom fps 60, and for an internet viewer the default
/// `WanCaps` (`user_wan`).
pub fn setup_qos(conn_id: i32, internet: bool) {
    let mut q = VIDEO_QOS.lock().unwrap();
    q.new_display(DISPLAY.to_owned());
    q.set_support_changing_quality(DISPLAY, true);
    q.on_connection_open(conn_id);
    q.user_login_custom_fps(conn_id, 60);
    q.user_custom_fps(conn_id, 60);
    // Custom image quality 100: (100 << 8), `user_image_quality` reads bits 8..20.
    q.user_image_quality(conn_id, 100 << 8);
    q.user_wan(conn_id, internet.then(WanCaps::default));
    q.set_bitrate_curve(Some(Box::new(|r: f32| (r * KBPS_PER_RATIO).round().max(1.0) as u32)));
    q.set_kbps_encoder(true);
    let ratio = q.ratio();
    let kbps = q.curve_kbps(ratio).unwrap_or(4804);
    q.store_bitrate_at(kbps, ratio);
}

/// The video branch of the connection, shared with the capture thread.
pub struct HostVideo {
    pub tap: Arc<VideoTap>,
    pub send_log: Arc<SendLog>,
    pub fast: Option<Arc<fast::ConnFastAbr>>,
    pub to_viewer: Arc<Link>,
}

impl HostVideo {
    /// One frame from the capture loop; true when it went to TCP.
    pub fn on_video(&self, msg: &Arc<Message>, queued: Instant, ctl: &EncoderCtl) -> bool {
        let route = self.tap.route(msg, queued);
        self.send_log.record(msg, Instant::now(), !route.tcp);
        for m in route.before {
            self.to_viewer.send_msg(m);
        }
        if !route.tcp {
            if let Some(f) = self.fast.as_ref() {
                f.on_lane(msg);
            }
            return false;
        }
        // As the loop's video branch: fetched at dequeue (the viewer does not ack frames).
        ctl.notify_fetched();
        if let Some(f) = self.fast.as_ref() {
            f.on_dequeue(msg, queued);
        }
        self.to_viewer.send(msg.clone());
        if let Some(f) = self.fast.as_ref() {
            f.on_sent(msg);
        }
        true
    }
}

pub struct HostSide {
    conn_id: i32,
    kind: LaneKind,
    internet: bool,
    game: bool,
    t0: Instant,
    video: Arc<HostVideo>,
    signal: Arc<LaneSignal>,
    hooks: Arc<LiveHooks>,
    fb: ConnFeedback,
    lane: Option<UdpVideoHost>,
    proxy: Arc<Proxy>,
    from_viewer: Arc<Link>,
    ctl: Arc<EncoderCtl>,
    metrics: Arc<Mutex<Metrics>>,
    backoff: &'static [Duration],
    retries: usize,
    retry_at: Option<Instant>,
    restart_kbps: Option<(u32, u32)>,
    last_test_delay: Option<Instant>,
    network_delay: u32,
    tdelay_n: u32,
    vfb_lane_tick: Option<u64>,
    stop: Arc<AtomicBool>,
    /// b30: the viewer's lane version (the offer gate's `version`).
    viewer_version: u32,
    /// b30: the caps the current lane offered (0: none, b27 READY).
    offered_caps: u32,
    /// b30: the receiving ends of `LiveHooksB30` (registered with the first lane that offers).
    lane_rx: Option<LaneRx>,
    repairs: RepairDedupe,
    /// b30: `gdr_ok` of the last TCP key frame request (a lane `Repair` carries none).
    gdr_ok: bool,
    input: HostInput,
    /// b30 `h`: as connection.rs `vfb_hold_quiet`.
    vfb_hold_quiet: (bool, u64),
}

struct LaneRx {
    input: mpsc::UnboundedReceiver<LaneInputBatch>,
    repair: mpsc::UnboundedReceiver<LaneRepair>,
}

pub struct HostCfg {
    pub conn_id: i32,
    pub kind: LaneKind,
    pub game: bool,
    pub t0: Instant,
    /// b30: the viewer's `udp_video_version` (8: lane caps; 7: a b27 viewer).
    pub viewer_version: u32,
}

impl HostSide {
    /// Builds the connection side: the fast ABR (when `fast::enabled`, as at login), the
    /// feedback with the fast ABR as its sink, the live hooks into the capture loop.
    pub fn new(
        cfg: HostCfg,
        proxy: Arc<Proxy>,
        to_viewer: Arc<Link>,
        from_viewer: Arc<Link>,
        ctl: Arc<EncoderCtl>,
        metrics: Arc<Mutex<Metrics>>,
        stop: Arc<AtomicBool>,
    ) -> Self {
        let signal: Arc<LaneSignal> = Default::default();
        let send_log: Arc<SendLog> = Default::default();
        send_log.enable();
        let mut fb = ConnFeedback::new(Instant::now());
        let fast = fast::enabled().then(|| {
            let f = fast::ConnFastAbr::new(cfg.conn_id, false);
            f.set_lane_signal(signal.clone());
            fb.sinks.push(Box::new(fast::FastAbrSink(f.clone())));
            f
        });
        let hooks = {
            let (c1, c2) = (ctl.clone(), ctl.clone());
            Arc::new(LiveHooks {
                fetched: Box::new(move |_display, _queued| c1.notify_fetched()),
                sent: Box::new(|_, _| {}),
                keyframe: Box::new(move |_display| c2.force_key.store(true, Ordering::Relaxed)),
                target_kbps: Box::new(crate::server::video_qos::stream_kbps),
                signal: signal.clone(),
            })
        };
        let video = Arc::new(HostVideo {
            tap: Arc::new(VideoTap::default()),
            send_log,
            fast,
            to_viewer,
        });
        Self {
            conn_id: cfg.conn_id,
            kind: cfg.kind,
            internet: cfg.kind.internet(),
            game: cfg.game,
            t0: cfg.t0,
            video,
            signal,
            hooks,
            fb,
            lane: None,
            proxy,
            from_viewer,
            ctl,
            metrics,
            backoff: &udp::RETRY_BACKOFF,
            retries: 0,
            retry_at: None,
            restart_kbps: None,
            last_test_delay: None,
            network_delay: 0,
            tdelay_n: 0,
            vfb_lane_tick: None,
            stop,
            viewer_version: cfg.viewer_version,
            offered_caps: 0,
            lane_rx: None,
            repairs: RepairDedupe::default(),
            gdr_ok: false,
            input: HostInput::default(),
            vfb_hold_quiet: (false, 0),
        }
    }

    /// b30: registers this connection's `LiveHooksB30` once (connection.rs `lane_hooks_b30`).
    fn lane_hooks_b30(&mut self) {
        if self.lane_rx.is_some() {
            return;
        }
        let (input, input_rx) = mpsc::unbounded_channel();
        let (repair, repair_rx) = mpsc::unbounded_channel();
        let send_log = self.video.send_log.clone();
        udp::set_live_hooks_b30(
            self.conn_id,
            LiveHooksB30 {
                input,
                repair: Box::new(move |r| {
                    let _ = repair.send(r);
                }),
                first_tx: Box::new(move |display, pts, at| send_log.restamp_udp(display, pts, at)),
            },
        );
        self.lane_rx = Some(LaneRx {
            input: input_rx,
            repair: repair_rx,
        });
    }

    /// b30: what the lane's receive thread handed over (the connection loop's `lane_rx` branch).
    fn drain_lane_rx(&mut self) {
        let (mut batches, mut repairs) = (Vec::new(), Vec::new());
        if let Some(rx) = self.lane_rx.as_mut() {
            while let Ok(b) = rx.input.try_recv() {
                batches.push(b);
            }
            while let Ok(r) = rx.repair.try_recv() {
                repairs.push(r);
            }
        }
        for b in batches {
            let msgs = self.input.on_batch(b);
            self.apply_input(msgs, true);
            if let Some(ack) = self.input.take_ack(Instant::now()) {
                udp::send_input_ack(self.conn_id, ack);
            }
        }
        for r in repairs {
            self.on_lane_repair(r);
        }
    }

    /// b30 `i`: input messages applied (the sim records them; nothing else uses them).
    fn apply_input(&mut self, msgs: Vec<Message>, lane: bool) {
        if msgs.is_empty() {
            return;
        }
        let t = self.t_us();
        if let Ok(mut m) = self.metrics.lock() {
            for msg in &msgs {
                if let Some(message::Union::MouseEvent(e)) = &msg.union {
                    m.input_applied(e.x, t, lane);
                }
            }
        }
    }

    /// b30 `u`: the live lane's id when it carries video and negotiated lane repairs.
    fn lane_repair_live(&self, lane_id: u64) -> Option<u64> {
        self.lane
            .as_ref()
            .filter(|l| {
                l.is_live_active()
                    && l.negotiated_caps() & CAP_REPAIR != 0
                    && (lane_id == 0 || l.lane_id() == lane_id)
            })
            .map(|l| l.lane_id())
    }

    /// b30 `u`: a lane `Repair`, unless its TCP copy came first: the TCP request's path.
    fn on_lane_repair(&mut self, r: LaneRepair) {
        let Some(lane_id) = self.lane_repair_live(0) else {
            return;
        };
        if !self.repairs.admit(
            RepairFrom::Lane,
            r.display as i32,
            r.first_frame,
            r.last_frame,
            r.req_id,
            Instant::now(),
        ) {
            return;
        }
        if let Ok(mut m) = self.metrics.lock() {
            m.b30.repair_lane += 1;
        }
        let f = UdpVideoFeedback {
            lane_id,
            display: r.display as i32,
            request_keyframe: true,
            lost_from: r.first_frame,
            lost_to: r.last_frame,
            gdr_ok: self.gdr_ok,
            req_id: r.req_id,
            ..Default::default()
        };
        self.apply_lane_feedback(&f);
    }

    pub fn video(&self) -> Arc<HostVideo> {
        self.video.clone()
    }

    fn t_us(&self) -> u64 {
        Instant::now().saturating_duration_since(self.t0).as_micros() as u64
    }

    /// The connection loop: until `stop`.
    pub fn run(mut self) {
        let mut next_second = Instant::now() + Duration::from_secs(1);
        let mut next_test_delay = Instant::now();
        let mut late: Vec<u32> = Vec::with_capacity(4096);
        let mut want: Option<Instant> = None;
        self.offer();
        while !self.stop.load(Ordering::Relaxed) {
            if let Some(w) = want.take() {
                late.push(Instant::now().saturating_duration_since(w).as_micros().min(u32::MAX as u128) as u32);
                if late.len() >= 4096 {
                    if let Ok(mut m) = self.metrics.lock() {
                        m.loop_late_us.append(&mut late);
                    }
                }
            }
            let now = Instant::now();
            for m in self.from_viewer.poll(now) {
                self.on_msg(&m);
            }
            self.drain_lane_rx();
            if now >= next_test_delay {
                next_test_delay += Duration::from_secs(1);
                self.test_delay_tick();
            }
            if now >= next_second {
                next_second += Duration::from_secs(1);
                self.second();
            }
            want = Some(Instant::now() + Duration::from_millis(1));
            std::thread::sleep(Duration::from_millis(1));
        }
        if let Ok(mut m) = self.metrics.lock() {
            m.loop_late_us.append(&mut late);
        }
        if let Some(mut l) = self.lane.take() {
            l.shutdown("simulation ended");
        }
        let s = self.input.stats;
        if let Ok(mut m) = self.metrics.lock() {
            m.b30.repair_dup = self.repairs.dups;
            m.b30.host_input = Some(s);
        }
        udp::forget_conn(self.conn_id);
    }

    /// `udp_video_offer` for a live lane.
    fn offer(&mut self) {
        let id = self.conn_id;
        let mut params = Params::from_options(
            Mode::Live,
            &opt::get(keys::OPTION_UDP_VIDEO_SHADOW_EVERY),
            &opt::get(keys::OPTION_UDP_VIDEO_BURST),
            &opt::get(keys::OPTION_UDP_VIDEO_TIMEOUT_MS),
            &opt::get(keys::OPTION_UDP_VIDEO_FEC_PERCENT),
        )
        .with_wan_pacing(
            &opt::get(keys::OPTION_UDP_VIDEO_PACE_WAN),
            &opt::get(keys::OPTION_UDP_VIDEO_PACE_KMAX),
        )
        .with_tune(LaneTune::from_option());
        if params.tune != LaneTune::default() {
            log::info!("UDPVIDEO host conn={id} lane tune {:?}", params.tune);
        }
        params.rfi = opt::get(keys::OPTION_ENABLE_NVENC_RFI) == "Y";
        // b30 (connection.rs `lane_offer_params`): caps for a v8 viewer on an internet or
        // forwarded lane; a LAN offer stays as it was.
        if self.kind != LaneKind::Lan {
            params = params.with_offer_caps(self.viewer_version);
        }
        self.offered_caps = params.offer_caps & CAP_ALL;
        if self.offered_caps != 0 {
            self.lane_hooks_b30();
        }
        if let Ok(mut m) = self.metrics.lock() {
            m.b30.offered = self.offered_caps;
        }
        let hooks = Some(self.hooks.clone());
        let started = match self.kind {
            LaneKind::Lan => UdpVideoHost::start(id, self.video.tap.clone(), lo(), lo(), params, hooks)
                .map(|(lane, offer)| {
                    self.proxy.set_host(SocketAddr::new(lo(), offer.port as u16));
                    self.send_offer(offer);
                    lane
                }),
            kind => {
                let (link, proxy) = (self.video.to_viewer.clone(), self.proxy.clone());
                let deliver: udp::DeliverOffer = Box::new(move |offer: UdpVideoOffer| {
                    proxy.set_host(SocketAddr::new(lo(), offer.port as u16));
                    let mut misc = Misc::new();
                    misc.set_udp_video_offer(offer);
                    let mut msg = Message::new();
                    msg.set_misc(misc);
                    link.send_msg(msg);
                });
                if kind == LaneKind::Forwarded {
                    UdpVideoHost::start_fwd(
                        id,
                        self.video.tap.clone(),
                        lo(),
                        params,
                        hooks,
                        0,
                        // Only written into the offer (the viewer here takes the proxy's
                        // address); it must pass `wan_ip`: TEST-NET-1, never routed.
                        "192.0.2.1".to_owned(),
                        deliver,
                    )
                } else {
                    UdpVideoHost::start_wan(
                        id,
                        self.video.tap.clone(),
                        lo(),
                        params,
                        hooks,
                        String::new(),
                        deliver,
                    )
                }
            }
        };
        match started {
            Ok(lane) => {
                self.fb.lane_started();
                self.lane = Some(lane);
            }
            Err(why) => {
                log::warn!("UDPVIDEO host conn={id} not offered: {why}");
                if let Ok(mut m) = self.metrics.lock() {
                    m.notes.push(format!("lane not offered: {why}"));
                }
                self.schedule_retry(false);
            }
        }
    }

    fn send_offer(&self, offer: UdpVideoOffer) {
        let mut misc = Misc::new();
        misc.set_udp_video_offer(offer);
        let mut msg = Message::new();
        msg.set_misc(misc);
        self.video.to_viewer.send_msg(msg);
    }

    fn on_msg(&mut self, msg: &Message) {
        match &msg.union {
            Some(message::Union::Misc(m)) => match &m.union {
                Some(misc::Union::UdpVideoControl(c)) => self.on_control(c),
                Some(misc::Union::UdpVideoFeedback(f)) => self.on_lane_feedback(f),
                Some(misc::Union::VideoFeedback(f)) => self.on_video_feedback(f),
                Some(misc::Union::GamepadState(_)) => self.on_tcp_input(msg),
                _ => {}
            },
            Some(message::Union::TestDelay(t)) if !t.from_client => self.on_test_delay_reply(),
            Some(message::Union::MouseEvent(_))
            | Some(message::Union::KeyEvent(_))
            | Some(message::Union::PointerDeviceEvent(_)) => self.on_tcp_input(msg),
            _ => {}
        }
    }

    /// b30 `i`: an input message on TCP (`skip_tcp` after a `KindInputTcp`).
    fn on_tcp_input(&mut self, msg: &Message) {
        if let Some(m) = self.input.on_tcp(msg.clone()) {
            self.apply_input(vec![m], false);
        }
    }

    fn on_control(&mut self, c: &UdpVideoControl) {
        // b30 `i`: the input route switches are not tied to a lane.
        if let Ok(
            kind @ (udp_video_control::Kind::KindInputTcp | udp_video_control::Kind::KindInputUdp),
        ) = c.kind.enum_value()
        {
            let msgs = self.input.on_control(kind, c.input_seq, Instant::now());
            self.apply_input(msgs, true);
            if let Some(ack) = self.input.take_ack(Instant::now()) {
                udp::send_input_ack(self.conn_id, ack);
            }
            return;
        }
        let offered = self.offered_caps;
        let Some(lane) = self.lane.as_mut() else {
            return;
        };
        if c.lane_id != lane.lane_id() {
            return;
        }
        match c.kind.enum_value() {
            Ok(udp_video_control::Kind::KindReady) => {
                // b30: the viewer's echo, within what this lane offered.
                if offered != 0 {
                    lane.set_negotiated_caps(c.caps & offered);
                    if let Ok(mut m) = self.metrics.lock() {
                        m.b30.negotiated = c.caps & offered;
                    }
                }
                if let Err(why) = lane.on_ready(c.lane_id) {
                    self.stop_lane(&why, true);
                } else if lane.is_live_active() {
                    let t = self.t_us();
                    if let Ok(mut m) = self.metrics.lock() {
                        m.lane_event(t, true, "active");
                    }
                    self.restart_rate();
                }
            }
            Ok(udp_video_control::Kind::KindRequestStop) => {
                let why = format!("viewer asked: {}", c.reason);
                self.stop_lane(&why, false);
            }
            Ok(udp_video_control::Kind::KindCandidate) => {
                // The proxy's H port is the viewer's mapping as the host sees it.
                let port = self.proxy.h_addr.port() as u32;
                if let Err(why) = lane.on_candidate(c.lane_id, port) {
                    self.stop_lane(&why, true);
                }
            }
            _ => {}
        }
    }

    /// `on_udp_video_feedback`: b30 `u`, with lane repairs negotiated, the TCP copy of a request
    /// the lane already brought is dropped.
    fn on_lane_feedback(&mut self, f: &UdpVideoFeedback) {
        if f.request_keyframe {
            self.gdr_ok = f.gdr_ok;
            if self.lane_repair_live(f.lane_id).is_some()
                && !self.repairs.admit(
                    RepairFrom::Tcp,
                    f.display,
                    f.lost_from,
                    f.lost_to,
                    f.req_id,
                    Instant::now(),
                )
            {
                return;
            }
            if let Ok(mut m) = self.metrics.lock() {
                m.b30.repair_tcp += 1;
            }
        }
        self.apply_lane_feedback(f);
    }

    fn apply_lane_feedback(&mut self, f: &UdpVideoFeedback) {
        let Some(lane) = self.lane.as_mut() else {
            return;
        };
        match lane.on_feedback(f) {
            Ok(Some(Repair::KeyFrame(_))) | Ok(Some(Repair::Wave(_))) => {
                self.ctl.force_key.store(true, Ordering::Relaxed)
            }
            // The lane already asked the capture loop (`rfi::request`).
            Ok(Some(Repair::Rfi { .. })) | Ok(None) => {}
            Err(why) => self.stop_lane(&why, true),
        }
    }

    /// `on_video_feedback`.
    fn on_video_feedback(&mut self, f: &VideoFeedback) {
        let now = Instant::now();
        if let (Some(lane), Some(u)) = (self.lane.as_mut(), f.udp.as_ref()) {
            lane.on_udp_counts(u.datagrams_expected, u.datagrams_received, now);
        }
        let Some(input) = self.fb.on_batch(f, &self.video.send_log, now) else {
            return;
        };
        if let Some(kbps) = input.deliv_peak_kbps {
            self.signal.set_deliv_peak(kbps, now);
        }
        let Some(lane) = self.lane.as_ref().filter(|l| l.is_live_active()) else {
            return;
        };
        if let Some(percent) = self.fb.fec_for(&input, lane.fec_configured(), now) {
            if lane.set_fec_percent(percent) {
                log::info!(
                    "UDPVIDEO host conn={} fec {}% (datagram loss {:.1}% over 1 s, adaptive)",
                    self.conn_id,
                    percent,
                    input.loss.unwrap_or(0.0) * 100.0
                );
            }
        }
    }

    /// The connection's 1 s timer.
    fn second(&mut self) {
        let lane_live = self.lane.as_ref().is_some_and(|l| l.is_live_active());
        if let Some(f) = self.video.fast.as_ref() {
            f.set_auto_gate(fast::auto_gate_lane(
                self.internet,
                self.fb.heard(),
                self.game,
                lane_live,
            ));
            f.on_second();
        }
        self.lane_check();
        self.video_feedback_second();
        let (set_kbps, fps) = {
            let q = VIDEO_QOS.lock().unwrap();
            (q.bitrate(), q.fps())
        };
        let t = self.t_us();
        if let Ok(mut m) = self.metrics.lock() {
            m.kbps.push(KbpsSample {
                t_us: t,
                set_kbps,
                fps,
            });
        }
    }

    /// `udp_video_check`.
    fn lane_check(&mut self) {
        if let Some(Err(why)) = self.lane.as_mut().map(|l| l.check()) {
            self.stop_lane(&why, true);
        }
        if self.lane.is_none() && self.retry_at.is_some_and(|at| Instant::now() >= at) {
            self.retry_at = None;
            log::info!(
                "UDPVIDEO host conn={} retry {} (backoff {} steps, then every {} s)",
                self.conn_id,
                self.retries,
                self.backoff.len(),
                self.backoff.last().map_or(0, |d| d.as_secs())
            );
            self.offer();
        }
    }

    /// `video_feedback_second`.
    fn video_feedback_second(&mut self) {
        self.fb.refresh_options();
        let now = Instant::now();
        let lane_tick = self
            .lane
            .as_ref()
            .filter(|l| l.is_live_active())
            .map(|l| l.window_ticks());
        let every = match lane_tick {
            Some(t) if self.vfb_lane_tick.is_some_and(|last| last != t) => Duration::ZERO,
            Some(_) if self.vfb_lane_tick.is_some() => Duration::MAX,
            _ => Duration::from_secs(5),
        };
        if opt::get(keys::OPTION_ENABLE_LATENCY_LOG) != "Y" {
            self.tdelay_n = 0;
        } else if let Some(line) = self.fb.take_window(now, every) {
            log::info!(
                "VFB host conn={} {} prof={} tdelay_n={}{}",
                self.conn_id,
                line,
                udp::wan_profile_label(),
                std::mem::take(&mut self.tdelay_n),
                opt::run_tag_field()
            );
        }
        if every == Duration::ZERO || lane_tick.is_none() || self.vfb_lane_tick.is_none() {
            self.vfb_lane_tick = lane_tick;
        }
        let Some((qdrop, quiet)) = self
            .lane
            .as_ref()
            .filter(|l| l.is_live_active())
            .map(|l| {
                (
                    l.qdrop_total(),
                    (l.held() || l.repair_suppressed(), l.resumes()),
                )
            })
        else {
            return;
        };
        // b30 `h`, as connection.rs: the frames an outage took while the lane held through it
        // (and the tick after its resume grace) are not the lane's frame loss.
        let (hold_quiet, resumes) = quiet;
        let was_quiet = std::mem::replace(&mut self.vfb_hold_quiet, (hold_quiet, resumes));
        if hold_quiet || was_quiet.0 || was_quiet.1 != resumes {
            self.fb.lane_started();
            return;
        }
        if let Some(why) = self.fb.lane_verdict(now, qdrop) {
            self.fb.lane_started();
            self.stop_lane(&format!("reason=frame_loss {why}"), true);
        }
    }

    /// The TestDelay timer (1 s).
    fn test_delay_tick(&mut self) {
        if self.last_test_delay.is_none() {
            self.last_test_delay = Some(Instant::now());
            let mut msg = Message::new();
            msg.set_test_delay(TestDelay {
                time: hbb_common::get_time(),
                last_delay: self.network_delay,
                target_bitrate: VIDEO_QOS.lock().unwrap().bitrate(),
                ..Default::default()
            });
            self.video.to_viewer.send_msg(msg);
        }
        if let Some(t) = self.last_test_delay {
            VIDEO_QOS
                .lock()
                .unwrap()
                .user_delay_response_elapsed(self.conn_id, t.elapsed().as_millis());
        }
    }

    /// The viewer's TestDelay reply: the QoS delay sample (lane signal, feedback), as
    /// connection.rs does.
    fn on_test_delay_reply(&mut self) {
        let Some(tm) = self.last_test_delay.take() else {
            return;
        };
        self.tdelay_n = self.tdelay_n.saturating_add(1);
        let new_delay = tm.elapsed().as_millis() as u32;
        let (qos_delay, penalised) = self
            .lane
            .as_ref()
            .and_then(|l| l.qos_delay(new_delay))
            .unwrap_or((new_delay, false));
        let qos_delay = self.fb.qos_delay(qos_delay, penalised);
        VIDEO_QOS
            .lock()
            .unwrap()
            .user_network_delay(self.conn_id, qos_delay);
        self.network_delay = new_delay;
    }

    /// `udp_restart_rate`.
    fn restart_rate(&mut self) {
        let Some((kbps, epoch)) = self.restart_kbps.take() else {
            return;
        };
        if let Some((from, to)) = fast::lane_restart(self.conn_id, kbps, epoch) {
            log::info!(
                "UDPVIDEO host conn={} restart rate kbps={} ratio={:.3}->{:.3}",
                self.conn_id,
                kbps,
                from,
                to
            );
        }
    }

    fn schedule_retry(&mut self, ran_clean: bool) {
        if let Some(after) = udp::next_retry(self.backoff, &mut self.retries, ran_clean) {
            self.retry_at = Some(Instant::now() + after);
        }
    }

    /// `udp_video_stop`.
    fn stop_lane(&mut self, why: &str, tell_viewer: bool) {
        let Some(mut lane) = self.lane.take() else {
            return;
        };
        let lane_id = lane.lane_id();
        let backoff = lane.retry_backoff();
        let ran_clean = lane.ran_clean();
        let active = lane.is_live_active();
        let info = lane.shutdown(why);
        // b30 (connection.rs `udp_video_stop`): queued lane input and repairs go (the viewer
        // replays unacked input on TCP); the next lane offers again.
        self.offered_caps = 0;
        self.repairs.clear();
        self.input.on_lane_stop();
        if let Some(rx) = self.lane_rx.as_mut() {
            while rx.input.try_recv().is_ok() {}
            while rx.repair.try_recv().is_ok() {}
        }
        if info.was_live && self.internet {
            self.restart_kbps = fast::lane_stop_kbps(self.conn_id);
        }
        self.signal.clear_deliv_peak();
        log::warn!(
            "UDPVIDEO host conn={} stop lane={:016x} mode={}: {} (in_band={} displays={:?})",
            self.conn_id,
            lane_id,
            lane.mode().label(),
            why,
            info.in_band,
            info.displays
        );
        drop(lane);
        let t = self.t_us();
        let reason = why
            .split_whitespace()
            .find_map(|w| w.strip_prefix("reason="))
            .map(|r| r.to_owned())
            .unwrap_or_else(|| why.chars().take(80).collect());
        if let Ok(mut m) = self.metrics.lock() {
            if active {
                m.lane_event(t, false, &reason);
            } else {
                m.notes.push(format!("lane ended before active at {} ms: {why}", t / 1000));
            }
        }
        if tell_viewer && !info.in_band {
            let mut misc = Misc::new();
            misc.set_udp_video_control(UdpVideoControl {
                kind: udp_video_control::Kind::KindStop.into(),
                lane_id,
                reason: why.to_owned(),
                ..Default::default()
            });
            let mut msg = Message::new();
            msg.set_misc(misc);
            self.video.to_viewer.send_msg(msg);
        }
        if !info.displays.is_empty() {
            self.ctl.force_key.store(true, Ordering::Relaxed);
        }
        // As the product: a live lane that fell back, or an internet lane whose handshake
        // failed, is offered again after the backoff; a LAN handshake failure is not.
        if info.was_live || info.wan_handshake {
            self.backoff = backoff;
            self.schedule_retry(ran_clean);
        }
    }
}
