//! S0, the virtual-time tier (harness/DESIGN.md 2.4): the real `FastEstimator` (with the
//! scenario's `FastTune`), the real per-frame feedback `Collector` and host `ConnFeedback`, the
//! real `Playout` (with `PlayoutTune`), the S1 frame source model and the same `Netem`, joined
//! by a simplified sender. Time steps of `STEP_US`; a 600 s trace takes well under 2 s.
//!
//! The simplified sender (what S0 does not model, by design; S0 ranks, it never promotes):
//! - one FEC block per frame (any k of k + parity datagrams complete it, at the k-th arrival);
//!   in-order delivery; a frame that cannot complete is lost when a later frame completes or
//!   `LOST_AFTER` after its last datagram; the viewer then waits for a key frame and asks for
//!   it over the relay model (again every `KF_RETRY`);
//! - pacing: LAN back to back; internet `pacing::target_rate_wan` at the encoder's kbps;
//! - the send window of the product (LAN `win_frames_lan`; internet from the base RTT, or with
//!   flag `w` from the ACK RTT p95), released by per-frame ACKs over `Netem::up`; a frame held
//!   past the window wait goes anyway; capture waits for "fetched" (LAN at the send, internet
//!   after the paced send unless flag `f`);
//! - the stream: 60 fps, the encoder's kbps set by the estimator's decisions as `on_fast` does
//!   for one viewer (cut to the target, increase by the factor, 100 ms apart, within 0.1 x and
//!   1 x the ratio-2.0 bitrate) when the estimator is live (`enable-fast-abr` Y, or auto on an
//!   internet lane); no legacy TestDelay QoS, no fps changes, no lane stops or TCP fallback;
//! - present: as S1 (`metrics::Presenter`).
//!
//! b30, what S0 models: the host flags in effect (`host::wan_flags`, default `ahu`) feed the
//! estimator's `a` and `o` (`FastEstimator::set_flags`; `o` with the frame's one-way delay over
//! its 10 s minimum, when the viewer does not veto `o`); the playout decision is the real
//! `playout::decide` with the received fps through `FpsGate` and the viewer flags `p` / `j`;
//! the feedback carries the frame's lane timing (fields 7-9). Not modelled: the lane protocol
//! features (`h u k n i`), `c` (the S0 ceiling stays the ratio-2.0 bitrate), `l`, `e`, `v`, `d`,
//! `fs`'s skip rule.

use super::{
    metrics::{record_presented, FrameRec, KbpsSample, Metrics, Presenter, UI_CALLBACK_US},
    scenario::Scenario,
    source::{video_msg, SourceModel, KBPS_PER_RATIO},
    Rng,
};
use crate::{
    client::playout::{self, FpsGate, Playout},
    server::video_qos::fast::{self, AbrFlags, Context, FastEstimator, FastTune, FeedbackSample, Step},
    udp_video::{
        caps::CAP_TIMING,
        fec,
        host::{LaneTune, DEFAULT_PACE_KMAX},
        netem::{Netem, Verdict},
        opt,
        packet::{PathClass, VIDEO_OVERHEAD},
        pacing,
        trace::Trace,
    },
    video_feedback::{
        host::{ConnFeedback, SendLog, Usage},
        viewer::{Collector, Done, UdpCounts},
    },
};
use base::{config::keys, message_proto::{message, misc, Message}};
use std::{
    collections::VecDeque,
    sync::Arc,
    time::{Duration, Instant},
};

const STEP_US: u64 = 250;
const FPS: u32 = 60;
const LOST_AFTER_US: u64 = 80_000;
const KF_RETRY_US: u64 = 600_000;
const DECODE_MEDIAN_US: f64 = 3000.0;
const ACK_BYTES: usize = 64;
/// b30 `o`: a FrameTiming datagram.
const TIMING_BYTES: usize = 48;

struct TxFrame {
    idx: u64,
    pts: i64,
    key: bool,
    bytes: u32,
    first_tx_us: u64,
    /// b30: its first datagram's arrival (the feedback's `first_rx_us`).
    first_rx_us: Option<u64>,
    complete_us: Option<u64>,
    detect_us: u64,
}

pub struct S0Result {
    pub metrics: Metrics,
    pub trace: Arc<Trace>,
}

/// One S0 run on `trace`. The overrides must already be applied (`Scenario::apply_opts`).
pub fn run_trace(sc: &Scenario, trace: Arc<Trace>) -> Result<S0Result, String> {
    let internet = sc.lane.internet();
    let mut netem = Netem::new(trace.clone(), sc.seed, sc.cap_scale, trace.buffer_ms);
    let tune = FastTune::from_option();
    let lt = LaneTune::from_option();
    // b30: the profile's letters (unset: `ahu`); `o` only when the viewer does not veto it.
    let flags = crate::udp_video::host::wan_flags();
    let vflags = crate::udp_video::viewer::viewer_flags_local();
    let owd_on = flags.owd && internet && crate::udp_video::viewer::caps_veto() & CAP_TIMING == 0;
    let live = match fast::live_mode() {
        fast::LiveMode::On => true,
        fast::LiveMode::Auto => internet,
        fast::LiveMode::Off => false,
    };
    let fec_pct = opt::get(keys::OPTION_UDP_VIDEO_FEC_PERCENT)
        .trim()
        .parse::<u32>()
        .ok()
        .filter(|p| *p <= fec::MAX_PERCENT)
        .unwrap_or(fec::DEFAULT_PERCENT);
    let kmax = opt::get(keys::OPTION_UDP_VIDEO_PACE_KMAX)
        .trim()
        .parse::<f64>()
        .ok()
        .filter(|k| (1.5..=10.0).contains(k))
        .unwrap_or(DEFAULT_PACE_KMAX);
    let path = if internet { PathClass::WanV4 } else { PathClass::Lan };
    let shard = path.max_datagram() - VIDEO_OVERHEAD;

    // Virtual clock: `vbase + t_us` (after the playout and feedback bases).
    let mut playout = Playout::<(i64, bool)>::new();
    let game = sc.sim_flag(super::scenario::SIM_GAME, true);
    let choice = opt::get_local(keys::OPTION_VIEWER_PLAYOUT);
    // io_loop `sync_playout`: the received fps through the 40/30 gate, flags `p` and `j`.
    let decide = |rx_fps: f32| {
        let code = playout::decide(playout::SUPPORTED, &choice, game, internet, rx_fps, vflags.playout_all);
        if vflags.playout_tune {
            code | playout::CODE_TUNE_J
        } else {
            code
        }
    };
    playout.sync(decide(0.0), 0);
    let mut fps_gate = FpsGate::default();
    let mut rx_frames = 0u32;
    let vbase = Instant::now() + Duration::from_secs(1);
    let at = |us: u64| vbase + Duration::from_micros(us);
    let mut metrics = Metrics::new(vbase);
    let mut presenter = Presenter::new();
    let mut collector = Collector::new(vbase);
    let mut conn_fb = ConnFeedback::new(vbase);
    let send_log = SendLog::default();
    send_log.enable();
    let mut est = FastEstimator::with_tune(false, tune);
    est.set_internet(internet);
    est.set_flags(AbrFlags {
        applim: flags.abr_applim,
        owd: owd_on,
        ..Default::default()
    });
    // b30 `o`: (window start, min) of the frames' one-way delay, this 10 s and the last.
    let mut owd_cur: Option<(u64, u64)> = None;
    let mut owd_prev: Option<u64> = None;
    let mut model = SourceModel::new(sc.seed, internet);
    let mut rng = Rng::new(sc.seed ^ 0xdec0_de00_0000_0003);

    let ceil = (2.0 * KBPS_PER_RATIO) as f64;
    let floor = (0.1 * KBPS_PER_RATIO) as f64;
    let mut kbps = ceil;
    let mut last_change: Option<u64> = None;
    let spf_us = 1_000_000 / FPS as u64;
    let dur_us = (sc.dur_s * 1e6) as u64;

    let mut tx: VecDeque<TxFrame> = VecDeque::new(); // sent, not yet resolved at the viewer
    let mut acks: VecDeque<(u64, u64, u64)> = VecDeque::new(); // (arrival, idx, first_tx)
    // b30 `o`: FrameTiming at the host: (arrival, one-way delay Âµs).
    let mut timings: VecDeque<(u64, u64)> = VecDeque::new();
    let mut to_host: VecDeque<(u64, Message)> = VecDeque::new(); // relay model, in order
    let mut relay_last = 0u64;
    let mut next_idx = 0u64;
    let mut acked_upto: Option<u64> = None;
    let mut pending: Option<(u64, u64, i64, u32, bool)> = None; // (queued, captured, pts, bytes, key)
    let mut cap_next = 0u64;
    let mut fetched = true;
    let mut fetch_at: Option<u64> = None;
    let mut force_key = true;
    let mut broken = false;
    let mut kf_req_at: Option<u64> = None;
    let mut last_pts = -1i64;
    let mut rtt_cur: Option<(u64, u64)> = None; // (window start, min)
    let mut rtt_prev: Option<u64> = None;
    let mut rtt_recent: VecDeque<u64> = VecDeque::new();
    let mut next_second = 1_000_000u64;
    let mut done_pending: Vec<(u64, Done)> = Vec::new();
    let mut counts = UdpCounts::default();
    let mut hold_since: Option<u64> = None;
    metrics.lane_event(0, true, "s0");

    // Viewer -> host over the relay model (`Netem::relay_up`: waits out outage 2 and the reverse
    // stalls), in order.
    let relay = |netem: &mut Netem, t: u64, last: &mut u64| -> Option<u64> {
        let a = netem.relay_up(t)?.max(*last);
        *last = a;
        Some(a)
    };

    let mut t = 0u64;
    while t < dur_us {
        // ACKs at the host.
        while acks.front().is_some_and(|a| a.0 <= t) {
            let (a_us, idx, first_tx) = acks.pop_front().unwrap();
            acked_upto = Some(acked_upto.map_or(idx, |u| u.max(idx)));
            let rtt = a_us.saturating_sub(first_tx);
            metrics.s0_ack.push((a_us, rtt as f64 / 1000.0));
            match rtt_cur {
                Some((since, _)) if a_us.saturating_sub(since) >= 10_000_000 => {
                    rtt_prev = rtt_cur.map(|c| c.1);
                    rtt_cur = Some((a_us, rtt));
                }
                Some((since, m)) => rtt_cur = Some((since, m.min(rtt))),
                None => rtt_cur = Some((a_us, rtt)),
            }
            if rtt_recent.len() >= 128 {
                rtt_recent.pop_front();
            }
            rtt_recent.push_back(rtt);
            let base = rtt_cur.map(|c| c.1).into_iter().chain(rtt_prev).min().unwrap_or(rtt);
            est.on_lane_rtt(a_us, rtt.saturating_sub(base) as f64 / 1000.0);
        }
        // b30 `o`: FrameTiming at the host, the one-way excess over its 10 s minimum.
        while timings.front().is_some_and(|x| x.0 <= t) {
            let (a_us, owd) = timings.pop_front().unwrap();
            match owd_cur {
                Some((since, _)) if a_us.saturating_sub(since) >= 10_000_000 => {
                    owd_prev = owd_cur.map(|c| c.1);
                    owd_cur = Some((a_us, owd));
                }
                Some((since, m)) => owd_cur = Some((since, m.min(owd))),
                None => owd_cur = Some((a_us, owd)),
            }
            let base = owd_cur.map(|c| c.1).into_iter().chain(owd_prev).min().unwrap_or(owd);
            est.on_lane_owd(a_us, owd.saturating_sub(base) as f64 / 1000.0, None);
        }
        // Relay messages at the host: key requests and feedback batches.
        while to_host.front().is_some_and(|m| m.0 <= t) {
            let (_, msg) = to_host.pop_front().unwrap();
            match &msg.union {
                Some(message::Union::Misc(m)) => match &m.union {
                    Some(misc::Union::UdpVideoFeedback(_)) => force_key = true,
                    Some(misc::Union::VideoFeedback(f)) => {
                        if let Some(input) = conn_fb.on_batch(f, &send_log, at(t)) {
                            if let Some(q) = input.q_owd_ms {
                                metrics.s0_q.push((t, q));
                            }
                            let d = est.on_feedback(FeedbackSample {
                                at_us: t,
                                q_owd_ms: input.q_owd_ms,
                                overuse: input.usage == Usage::Overuse,
                                recv_kbps: input.recv_kbps,
                                viewer_ms: input.viewer_ms,
                                loss: input.loss,
                            });
                            apply(&est, d, live, t, &mut kbps, &mut last_change, floor, ceil);
                        }
                    }
                    _ => {}
                },
                _ => {}
            }
        }
        // The viewer: in-order resolution of sent frames.
        loop {
            let Some(f) = tx.front() else { break };
            let next_done = tx.get(1).and_then(|n| n.complete_us).is_some_and(|c| c <= t);
            let resolved = match f.complete_us {
                Some(c) => c <= t,
                None => t >= f.detect_us || next_done,
            };
            if !resolved {
                break;
            }
            let f = tx.pop_front().unwrap();
            match f.complete_us {
                Some(c) => {
                    counts.frames_completed += 1;
                    // The ACK of a completed frame (its arrival settles the window).
                    if let Verdict::Deliver { at_us } = netem.up(c, ACK_BYTES) {
                        acks.push_back((at_us, f.idx, f.first_tx_us));
                    }
                    // b30 `o`: the viewer's FrameTiming of the completed frame.
                    if owd_on {
                        if let (Some(rx), Verdict::Deliver { at_us }) =
                            (f.first_rx_us, netem.up(c, TIMING_BYTES))
                        {
                            timings.push_back((at_us, rx.saturating_sub(f.first_tx_us)));
                        }
                    }
                    if f.key {
                        broken = false;
                        kf_req_at = None;
                    }
                    if broken {
                        continue;
                    }
                    let vf_msg = video_msg(f.pts, f.bytes, f.key);
                    if let Some(message::Union::VideoFrame(vf)) = &vf_msg.union {
                        collector.on_arrival(
                            vf,
                            at(t),
                            0,
                            true,
                            f.first_rx_us.map(|r| at(r)),
                            Some(at(c)),
                            Some(f.idx as u32),
                        );
                    }
                    rx_frames += 1;
                    if let Some(r) = metrics.frame(f.pts) {
                        r.arrived_us = Some(t);
                    }
                    playout.admit((f.pts, f.key), f.key, Some(f.pts), at(t), at(t));
                }
                None => {
                    counts.frames_lost += 1;
                    metrics.frames_lost += 1;
                    if !broken {
                        broken = true;
                        kf_req_at = None;
                    }
                }
            }
        }
        if broken && kf_req_at.map_or(true, |r| t >= r + KF_RETRY_US) {
            kf_req_at = Some(t);
            let mut misc = base::message_proto::Misc::new();
            misc.set_udp_video_feedback(Default::default());
            let mut m = Message::new();
            m.set_misc(misc);
            if let Some(a) = relay(&mut netem, t, &mut relay_last) {
                to_host.push_back((a, m));
            }
        }
        // Playout, decode, present (as S1's viewer: the release from playout's due time, the
        // feedback without the playout hold and the release wait, as the product reports it).
        while let Some(((pts, _), _)) = playout.pop_ready(at(t)) {
            let hold = playout.hold();
            let rel = playout.current_release();
            let dec = (DECODE_MEDIAN_US * rng.lognormal(0.3)).clamp(800.0, 30_000.0) as u64;
            let end_us = presenter.decode(t, dec);
            playout.on_decoded(Duration::from_micros(dec));
            let mut show = playout.want_output();
            if show {
                show = playout.recheck(at(end_us));
            }
            let paced = rel.filter(|r| r.1).map(|(due, _, half)| {
                (due.saturating_duration_since(vbase).as_micros() as u64, half.as_micros() as u64)
            });
            let pr = presenter.present(pts, end_us, show, paced);
            record_presented(&mut metrics, &pr, t);
            let hold_us = hold.as_micros() as u64;
            done_pending.push((
                pr.present_us.unwrap_or(pr.decoded_us),
                Done {
                    pts,
                    decoded: at(pr.decoded_us.saturating_sub(hold_us)),
                    presented: pr.release_us.map(|r| {
                        let wait = r.saturating_sub(pr.decoded_us);
                        at((r + UI_CALLBACK_US).saturating_sub(hold_us + wait))
                    }),
                },
            ));
        }
        // Feedback batch every 50 ms.
        if collector.due(at(t)) {
            collector.on_udp(&std::mem::take(&mut counts), &[]);
            let mut ready = Vec::new();
            done_pending.retain(|(d, e)| {
                if *d <= t {
                    ready.push(*e);
                    false
                } else {
                    true
                }
            });
            let done = if ready.is_empty() { Vec::new() } else { vec![(0, ready)] };
            if let Some(m) = collector.build(at(t), done) {
                if let Some(a) = relay(&mut netem, t, &mut relay_last) {
                    to_host.push_back((a, m));
                }
            }
        }
        // The sender: the window, then the frame's datagrams through the emulator.
        if let Some((queued, captured, pts, bytes, key)) = pending {
            let inflight = next_idx - acked_upto.map_or(0, |u| u + 1);
            let interval = Duration::from_micros(spf_us);
            let (win, wait) = if !internet {
                (lt.win_frames_lan, lt.win_wait_lan_ms)
            } else if flags.rtt_window {
                let mut v: Vec<u64> = rtt_recent.iter().copied().collect();
                v.sort_unstable();
                let p95 = v.get(((v.len() * 95).div_ceil(100)).saturating_sub(1)).copied();
                (
                    frames_for(p95, spf_us).clamp(lt.win_frames_wan_min as u64, lt.win_frames_wan_max.max(lt.win_frames_wan_min) as u64) as u32,
                    lt.win_wait_wan_ms,
                )
            } else {
                let base = rtt_cur.map(|c| c.1).into_iter().chain(rtt_prev).min();
                (
                    frames_for(base, spf_us).clamp(lt.win_frames_base_min as u64, lt.win_frames_base_max.max(lt.win_frames_base_min) as u64) as u32,
                    lt.win_wait_ms,
                )
            };
            let room = inflight < win as u64;
            if !room && hold_since.is_none() && t >= queued {
                hold_since = Some(t);
                est.on_lane_hold(t);
            }
            if t >= queued && (room || t >= queued + wait * 1000) {
                hold_since = None;
                pending = None;
                let k = (bytes as usize).div_ceil(shard).max(1);
                let p = if fec_pct > 0 { (k * fec_pct as usize).div_ceil(100) } else { 0 };
                let rate_bps = if internet {
                    pacing::target_rate_wan(bytes as usize, interval, kbps * 1000.0, kmax, 0.0, key)
                } else {
                    f64::INFINITY
                };
                let mut arr: Vec<u64> = Vec::with_capacity(k + p);
                let mut ts = t;
                for i in 0..k + p {
                    let size = if i + 1 == k {
                        bytes as usize - shard * (k - 1) + VIDEO_OVERHEAD
                    } else {
                        shard + VIDEO_OVERHEAD
                    };
                    if let Verdict::Deliver { at_us } = netem.down(ts, size) {
                        arr.push(at_us);
                        metrics.on_wire(at_us, size);
                    }
                    ts += if rate_bps.is_finite() && rate_bps > 0.0 {
                        (size as f64 / rate_bps * 1e6) as u64
                    } else {
                        2
                    };
                }
                counts.datagrams_expected += (k + p) as u64;
                counts.datagrams_received += arr.len() as u64;
                arr.sort_unstable();
                let complete = (arr.len() >= k).then(|| arr[k - 1]);
                if complete.is_some() && arr.len() < k + p {
                    counts.fec_recovered += 1;
                    metrics.fec_rec += 1;
                }
                let detect = arr.last().copied().unwrap_or(ts) + LOST_AFTER_US;
                let msg = video_msg(pts, bytes, key);
                send_log.record(&msg, at(t), true);
                est.on_lane_frame(t, bytes, 0);
                let d = est.on_lane_tick(t);
                apply(&est, d, live, t, &mut kbps, &mut last_change, floor, ceil);
                metrics.on_frame(FrameRec {
                    pts,
                    captured_us: captured,
                    queued_us: queued,
                    bytes,
                    key,
                    ..Default::default()
                });
                tx.push_back(TxFrame {
                    idx: next_idx,
                    pts,
                    key,
                    bytes,
                    first_tx_us: t,
                    first_rx_us: arr.first().copied(),
                    complete_us: complete,
                    detect_us: detect,
                });
                next_idx += 1;
                fetch_at = Some(if !internet || flags.early_fetched { t } else { ts });
            }
        }
        if let Some(fa) = fetch_at {
            if t >= fa {
                fetch_at = None;
                fetched = true;
                cap_next = (cap_next + spf_us).max(t);
            }
        }
        // Capture.
        if pending.is_none() && fetched && t >= cap_next {
            fetched = false;
            let key = std::mem::take(&mut force_key);
            let b = model.frame_bytes(t, kbps, key, false);
            let enc = model.encode_us(t);
            let pts = ((t / 1000) as i64).max(last_pts + 1);
            last_pts = pts;
            pending = Some((t + enc, t, pts, b, key));
        }
        // Once a second.
        if t >= next_second {
            next_second += 1_000_000;
            let ctx = Context {
                configured_kbps: kbps.round() as u32,
                fps: FPS,
                floor_kbps: floor as u32,
                ceil_kbps: ceil as u32,
                quality: 2.0,
                vbr: true,
                stream_kbps: kbps.round() as u32,
                epoch: 0,
                displays: 1,
                live,
                custom_fps: FPS,
                auto_fps: 0,
            };
            let d = est.on_second(t, ctx);
            apply(&est, d, live, t, &mut kbps, &mut last_change, floor, ceil);
            // b30 `p` / `j`: the status tick's playout decision.
            let rx_fps = fps_gate.update(std::mem::take(&mut rx_frames) as f32, at(t));
            playout.sync(decide(rx_fps), 0);
            metrics.kbps.push(KbpsSample {
                t_us: t,
                set_kbps: kbps.round() as u32,
                fps: FPS,
            });
        }
        t += STEP_US;
    }
    metrics.netem = Some(netem.stats());
    metrics.notes.push(
        "S0: simplified sender (one FEC block per frame, no lane stops, no legacy QoS, 60 fps)"
            .to_owned(),
    );
    Ok(S0Result { metrics, trace })
}

fn frames_for(rtt_us: Option<u64>, spf_us: u64) -> u64 {
    match rtt_us {
        Some(r) if spf_us > 0 => r.div_ceil(spf_us) + 2,
        _ => 0,
    }
}

/// `VideoQoS::on_fast` for one viewer, in kbps: a cut goes down to the target at once, an
/// increase by its factor at most every 100 ms and never above the target.
#[allow(clippy::too_many_arguments)]
fn apply(
    est: &FastEstimator,
    d: Option<fast::Decision>,
    live: bool,
    t: u64,
    kbps: &mut f64,
    last_change: &mut Option<u64>,
    floor: f64,
    ceil: f64,
) {
    let Some(d) = d else { return };
    if !live {
        return;
    }
    let r = est.report(Some(&d));
    let (Some(target), Some(step)) = (r.set_kbps, r.step) else {
        return;
    };
    let to = match step {
        Step::Cut { .. } if target < *kbps => target,
        Step::Cut { .. } => return,
        Step::Increase { factor } => {
            if last_change.is_some_and(|l| t < l + 100_000) {
                return;
            }
            (*kbps * factor).min(target)
        }
    }
    .clamp(floor, ceil);
    if (to - *kbps).abs() > 0.5 {
        *kbps = to;
        *last_change = Some(t);
    }
}
