//! b30 host lane tests (area 2): flags and caps, `Profile` cadence, hold, lane repair, NACK
//! retransmission, one-way timing, lane input, the pending-data skip rule, the test-loss hook,
//! and flags off = b27 (B30-SPEC 4.2).

use super::latency_tests::video;
use super::*;
use crate::udp_video::{
    caps::{CAP_ALL, CAP_KEEPALIVE},
    crypto::LaneCipher,
    opt,
    packet::{decode_inner, ArrayVec, InputAck, VideoHeader, REPAIR_KEY},
};
use hbb_common::tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver};

const SECRET: [u8; SECRET_LEN] = [0x33; SECRET_LEN];
const LANE: u64 = 0x5150_0b30;

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

/// Tests only: the A/B options as given (empty A: `WAN_FLAGS_DEFAULT`), read at once.
fn force_flags(a: &str) {
    opt::set_override(OPTION_WAN_FLAGS, a);
    opt::set_override(OPTION_WAN_FLAGS_B, "");
    opt::set_override(OPTION_WAN_AB, "");
    opt::set_override(OPTION_TEST_LOSS, "");
    WAN_OPTIONS_AT.store(0, Ordering::Relaxed);
}

fn clear_flags() {
    for k in [OPTION_WAN_FLAGS, OPTION_WAN_FLAGS_B, OPTION_WAN_AB, OPTION_TEST_LOSS] {
        opt::clear_override(k);
    }
    WAN_OPTIONS_AT.store(0, Ordering::Relaxed);
}

/// Live hooks that record what the lane asks of the connection.
struct Probe {
    hooks: Arc<LiveHooks>,
    b30: Arc<LiveHooksB30>,
    keyframes: Arc<Mutex<Vec<usize>>>,
    repairs: Arc<Mutex<Vec<LaneRepair>>>,
    #[allow(dead_code)]
    first_tx: Arc<Mutex<Vec<(usize, i64)>>>,
    input: UnboundedReceiver<LaneInputBatch>,
}

fn probe(target_kbps: u32) -> Probe {
    let keyframes = Arc::new(Mutex::new(Vec::new()));
    let repairs = Arc::new(Mutex::new(Vec::new()));
    let first_tx = Arc::new(Mutex::new(Vec::new()));
    let (input_tx, input) = unbounded_channel();
    let (k, r, f) = (keyframes.clone(), repairs.clone(), first_tx.clone());
    let hooks = Arc::new(LiveHooks {
        fetched: Box::new(|_, _| {}),
        sent: Box::new(|_, _| {}),
        keyframe: Box::new(move |d| k.lock().unwrap().push(d)),
        target_kbps: Box::new(move || target_kbps),
        signal: Default::default(),
    });
    let b30 = Arc::new(LiveHooksB30 {
        input: input_tx,
        repair: Box::new(move |x| r.lock().unwrap().push(x)),
        first_tx: Box::new(move |d, pts, _| f.lock().unwrap().push((d, pts))),
    });
    Probe {
        hooks,
        b30,
        keyframes,
        repairs,
        first_tx,
        input,
    }
}

/// The probe's b30 hooks on `shared`, as `set_live_hooks_b30` puts them on a lane.
fn attach(shared: &Shared, pr: &Probe) {
    *shared.b30_hooks.lock().unwrap() = Some(pr.b30.clone());
}

/// A live loopback lane forced active on `path` (no viewer).
fn lane_with(conn: i32, hooks: Arc<LiveHooks>, path: PathClass) -> UdpVideoHost {
    let lo: IpAddr = "127.0.0.1".parse().unwrap();
    let params = Params::from_options(Mode::Live, "", "", "", "");
    let (mut host, _) =
        UdpVideoHost::start(conn, Arc::new(VideoTap::default()), lo, lo, params, Some(hooks))
            .unwrap();
    host.params.path = path;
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

/// A video frame message of about `len` bytes (`video` has 3000 at least).
fn small_video(len: usize) -> Arc<Message> {
    use base::message_proto::{EncodedVideoFrame, EncodedVideoFrames};
    let mut frames = EncodedVideoFrames::new();
    frames.frames.push(EncodedVideoFrame {
        data: vec![0x17; len].into(),
        pts: 5,
        ..Default::default()
    });
    let mut vf = VideoFrame::new();
    vf.set_h265s(frames);
    let mut msg = Message::new();
    msg.set_video_frame(vf);
    Arc::new(msg)
}

fn job_of(msg: Arc<Message>, frame_id: u32, key: bool) -> Job {
    Job {
        msg,
        display: 0,
        epoch: 0,
        flags: if key { FLAG_KEY } else { 0 },
        queued: Instant::now(),
        frame_id: Some(frame_id),
        fetched: None,
    }
}

fn wan_pacing() -> Pacing {
    let params = Params::from_options(Mode::Live, "", "", "", "")
        .with_wan_pacing("", "")
        .for_wan(PathClass::WanV4);
    let mut p = Pacing::for_params(&params);
    p.set_wan_ref(8000, 20, None);
    p
}

/// The sealed datagrams `send_live` sent for one key frame, and its window counters.
fn send_one(
    sender: &Mutex<LaneSender>,
    msg: &Arc<Message>,
    frame_id: u32,
    b30: FrameB30,
    retx: Option<&Mutex<Retx>>,
) -> (Vec<Vec<u8>>, Window) {
    let mut p = wan_pacing();
    let mut w = Window::default();
    let mut out = Vec::new();
    let job = job_of(msg.clone(), frame_id, true);
    let sent = send_live(
        sender,
        &mut p,
        &mut w,
        &job,
        frame_id,
        LaneClock::new(),
        20,
        b30,
        retx,
        |d| {
            out.push(d.to_vec());
            Ok(d.len())
        },
    );
    assert!(sent.is_some());
    (out, w)
}

/// (seq, inner bytes) of each datagram, opened as the viewer.
fn open_all(cipher: &mut LaneCipher, dgrams: &[Vec<u8>]) -> Vec<(u64, Vec<u8>)> {
    dgrams
        .iter()
        .map(|d| {
            let mut d = d.clone();
            let (seq, inner) = cipher.open(&mut d).unwrap();
            (seq, inner.to_vec())
        })
        .collect()
}

fn header_of(inner: &[u8]) -> VideoHeader {
    match decode_inner(inner).unwrap() {
        Inner::Video(h, _) | Inner::Fec(h, _) | Inner::VideoRetx { header: h, .. } => h,
        other => panic!("not video: {other:?}"),
    }
}

/// B30-SPEC 4.2: with every flag off (`udp-video-wan-flags=-`) `send_live` seals exactly the
/// b27 datagrams of a fixed frame: fragment, FEC protect, seal, in that order. The default
/// letters (`ahu`) and inactive caps do not touch the send either.
#[test]
fn b30_host_flags_off_send_live_byte_identical() {
    let off = WanOptions::from_options("-", "", "", "");
    assert_eq!(off.a, WanFlags::default());
    assert_eq!(off.test_loss, 0);
    for (flags, active) in [
        (WanFlags::default(), 0),
        (WanFlags::parse("ahu"), CAP_HOLD | CAP_REPAIR),
        (WanFlags::parse("e"), 0),
        (WanFlags::parse("n"), CAP_HOLD),
    ] {
        assert_eq!(FrameB30::of(&flags, active, 0), FrameB30::default(), "{flags:?}");
    }
    for (len, frame_id) in [(60_000usize, 3u32), (900, 4), (5_000, 5)] {
        let msg = video(0, len as i64, true);
        let sender = Mutex::new(LaneSender::new(&SECRET, LANE, Role::Host, PathClass::WanV4));
        let (got, w) = send_one(&sender, &msg, frame_id, FrameB30::default(), None);
        assert_eq!((w.test_drop, w.retx_dgrams), (0, 0));
        // The b27 reference with the same stamp.
        let mut viewer = LaneCipher::new(&SECRET, LANE, Role::Viewer);
        let send_us = header_of(&open_all(&mut viewer, &got[..1])[0].1).send_us;
        let bytes = msg.write_to_bytes().unwrap();
        let meta = FrameMeta {
            frame_id,
            display: 0,
            epoch: 0,
            flags: FLAG_KEY,
            send_us,
        };
        let parts = fragment(&bytes, meta, PathClass::WanV4.max_fragment_payload()).unwrap();
        let (shards, _) = fec::protect(parts, 20);
        let mut b27 = LaneSender::new(&SECRET, LANE, Role::Host, PathClass::WanV4);
        let expected: Vec<Vec<u8>> = shards.iter().map(|s| b27.seal(&s.inner()).unwrap()).collect();
        assert_eq!(got.len(), expected.len(), "len {len}");
        assert!(got == expected, "len {len}: sealed output differs from b27");
    }
}

/// Flag letters: defaults, `-`, order, bits, caps, masking by the negotiated caps.
#[test]
fn b30_host_flags_letters_and_caps() {
    let all = WanFlags::parse("tsrfwdvelcoinkuha");
    assert_eq!(all.letters(), "ahuknioclevdwfsrt");
    assert_eq!(all.bits(), (1 << 17) - 1);
    assert_eq!(WanFlags::parse("a").bits(), 1);
    assert_eq!(WanFlags::parse("t").bits(), 1 << 16);
    assert_eq!(WanFlags::parse("-"), WanFlags::default());
    assert_eq!(WanFlags::parse("ahu").caps(), CAP_HOLD | CAP_REPAIR);
    assert_eq!(all.caps(), CAP_ALL);
    assert_eq!(
        WanFlags::parse("ahunioke").with_caps(CAP_HOLD),
        WanFlags::parse("ahe")
    );
    assert_eq!(WanFlags::parse("k").with_caps(CAP_KEEPALIVE), WanFlags::parse("k"));
    // Unset A is the compiled default; `-` none; B and the hook as given.
    let d = WanOptions::from_options("", "nio", "60", " 25 ");
    assert_eq!(d.a, WanFlags::parse(WAN_FLAGS_DEFAULT));
    assert_eq!(d.b, WanFlags::parse("nio"));
    assert_eq!((d.ab_s, d.test_loss), (60, 25));
    assert_eq!(WanOptions::from_options("wf", "", "", "").a, WanFlags::parse("wf"));
    for bad in ["", "abc", "1001", "-3"] {
        assert_eq!(test_loss_permille(bad), 0, "{bad}");
    }
    assert_eq!(test_loss_permille("1000"), 1000);

    // Per connection: cap letters only with their negotiated bit.
    force_flags("ahunio");
    assert_eq!(wan_flags(), WanFlags::parse("ahunio"));
    assert_eq!(wan_prof_fields(), "prof=A flags=ahunio");
    assert_eq!(log_fields(0x19), "prof=A flags=ahunio caps=19");
    let conn = 424_242;
    assert_eq!(wan_flags_now(conn), WanFlags::parse("a"));
    set_negotiated_caps(conn, CAP_HOLD | CAP_TIMING | 0x4000);
    assert_eq!(conn_negotiated(conn), CAP_HOLD | CAP_TIMING);
    assert_eq!(wan_flags_now(conn), WanFlags::parse("aho"));
    forget_conn(conn);
    assert_eq!(wan_flags_now(conn), WanFlags::parse("a"));
    force_flags("-");
    assert_eq!(wan_prof_fields(), "prof=A flags=-");
    force_flags("");
    assert_eq!(wan_flags(), WanFlags::parse("ahu"));
    clear_flags();
}

/// `Profile` (type 14): sent on the first pass with caps negotiated, then once per second and
/// at once on a change of the active set; never without caps; the active set is negotiated
/// AND the letters, minus `n` while the retransmit latch is on.
#[test]
fn b30_host_profile_cadence() {
    let t0 = Instant::now();
    assert!(!profile_due(None, 0, PROFILE_A, 0, t0));
    assert!(profile_due(None, CAP_ALL, PROFILE_A, 0, t0));
    let last = Some((PROFILE_A, CAP_HOLD, t0));
    assert!(!profile_due(last, CAP_ALL, PROFILE_A, CAP_HOLD, t0 + ms(999)));
    assert!(profile_due(last, CAP_ALL, PROFILE_A, CAP_HOLD, t0 + ms(1000)));
    assert!(profile_due(last, CAP_ALL, PROFILE_B, CAP_HOLD, t0 + ms(10)));
    assert!(profile_due(last, CAP_ALL, PROFILE_A, 0, t0 + ms(10)));
    assert!(!profile_due(last, 0, PROFILE_B, 0, t0 + ms(5000)));

    // On a socket pair, as the viewer sees it.
    let host = UdpSocket::bind("127.0.0.1:0").unwrap();
    let view = UdpSocket::bind("127.0.0.1:0").unwrap();
    host.connect(view.local_addr().unwrap()).unwrap();
    view.set_read_timeout(Some(ms(500))).unwrap();
    let sender = Mutex::new(LaneSender::new(&SECRET, LANE, Role::Host, PathClass::WanV4));
    let shared = Shared::new(LaneClock::new());
    let mut netprio =
        crate::platform::windows_net_priority::LaneNetPriority::host(&host, PathClass::WanV4, 1);
    let mut rx = LaneReceiver::new(&SECRET, LANE, Role::Viewer, Default::default());
    let mut recv = || -> Profile {
        let mut buf = [0u8; 2048];
        let n = view.recv(&mut buf).unwrap();
        match rx.on_datagram(&mut buf[..n], Instant::now()) {
            Ok(Received::Profile(p)) => p,
            other => panic!("not a Profile: {other:?}"),
        }
    };
    let mut b = RecvB30::default();
    force_flags("ahun");
    assert!(!b.pass(&host, &sender, &shared, &mut netprio, 1, t0));
    shared.negotiated.store(CAP_ALL, Ordering::Relaxed);
    assert!(b.pass(&host, &sender, &shared, &mut netprio, 1, t0));
    let p = recv();
    assert_eq!(
        p,
        Profile {
            prof: PROFILE_A,
            active: CAP_HOLD | CAP_REPAIR | CAP_NACK,
            flags: WanFlags::parse("ahun").bits(),
        }
    );
    assert_eq!(shared.active(), CAP_HOLD | CAP_REPAIR | CAP_NACK);
    assert!(!b.pass(&host, &sender, &shared, &mut netprio, 1, t0 + ms(300)));
    assert!(b.pass(&host, &sender, &shared, &mut netprio, 1, t0 + ms(1000)));
    assert_eq!(recv().active, CAP_HOLD | CAP_REPAIR | CAP_NACK);
    // A flip goes out on the next pass.
    force_flags("ah");
    assert!(b.pass(&host, &sender, &shared, &mut netprio, 1, t0 + ms(1100)));
    assert_eq!(recv().active, CAP_HOLD);
    // The viewer vetoed `h`: only what both have.
    shared.negotiated.store(CAP_ALL & !CAP_HOLD, Ordering::Relaxed);
    assert!(b.pass(&host, &sender, &shared, &mut netprio, 1, t0 + ms(1200)));
    assert_eq!(recv().active, 0);
    // The latch takes `n` out of the active set.
    shared.negotiated.store(CAP_ALL, Ordering::Relaxed);
    force_flags("n");
    assert!(b.pass(&host, &sender, &shared, &mut netprio, 1, t0 + ms(1300)));
    assert_eq!(recv().active, CAP_NACK);
    for _ in 0..super::super::retx::LATCH_LOSSES {
        shared.retx.lock().unwrap().latch.on_lost(Instant::now());
    }
    assert!(b.pass(&host, &sender, &shared, &mut netprio, 1, t0 + ms(1400)));
    assert_eq!(recv().active, 0);
    assert_eq!(shared.active(), 0);
    clear_flags();
    drop(netprio);
}

/// `h`: 1 s of silence pauses the sends (once per outage); 1.5 s does not stop the lane and the
/// first datagram after it asks for exactly one repair, which the viewer's own loss reports
/// join; 6 s stops it. Without `CAP_HOLD` active the b27 timeout stays.
#[test]
fn b30_host_hold_resume_and_stop() {
    let pr = probe(0);
    let mut host = lane_with(31_001, pr.hooks.clone(), PathClass::WanV4);
    let shared = host.shared.clone();
    let timeout = host.params.timeout;
    assert_eq!(timeout, DEFAULT_TIMEOUT);
    shared.live.lock().unwrap().disp(0).on_newest(7, Instant::now());
    shared.active.store(CAP_HOLD, Ordering::Relaxed);
    let mut hold = Hold::default();
    assert_eq!(hold.on_pass(&shared, None), HoldEvent::None);
    assert_eq!(hold.on_pass(&shared, Some(ms(500))), HoldEvent::None);
    assert_eq!(
        hold.on_pass(&shared, Some(ms(1000))),
        HoldEvent::Silent { held: true }
    );
    assert!(shared.held.load(Ordering::Relaxed));
    assert_eq!(hold.on_pass(&shared, Some(ms(1500))), HoldEvent::None);
    // 1.5 s: no stop.
    assert!(ms(1500) < silence_limit(shared.active(), timeout));
    // Heard again: one repair.
    assert_eq!(hold.on_heard(&shared), HoldEvent::Resume);
    assert!(!shared.held.load(Ordering::Relaxed));
    let now = Instant::now();
    assert_eq!(hold_resume(&shared, &pr.hooks, now), Some(0));
    assert_eq!(*pr.keyframes.lock().unwrap(), vec![0]);
    assert_eq!(hold.on_heard(&shared), HoldEvent::None);
    // The viewer's requests for the outage join it; the old frame raises no tail loss.
    let id = host.lane_id();
    assert!(host.repair_suppressed());
    assert!(matches!(host.on_feedback(&feedback(id, 7)), Ok(None)));
    assert!(tail_losses_wan(&shared, now + ms(2000), Some(ms(10))).is_empty());
    assert_eq!(pr.keyframes.lock().unwrap().len(), 1);
    // 6 s: stop (`HOLD_MAX`); without `h`, the b27 timeout.
    assert_eq!(silence_limit(CAP_HOLD, timeout), HOLD_MAX);
    assert!(ms(6000) >= silence_limit(CAP_HOLD, timeout));
    assert_eq!(silence_limit(0, timeout), timeout);
    assert_eq!(silence_limit(CAP_HOLD, Duration::from_secs(8)), Duration::from_secs(8));
    // Without CAP_HOLD active the silence is noted (the `d` latch) but nothing is held.
    shared.active.store(0, Ordering::Relaxed);
    let mut h2 = Hold::default();
    assert_eq!(
        h2.on_pass(&shared, Some(ms(1000))),
        HoldEvent::Silent { held: false }
    );
    assert!(!shared.held.load(Ordering::Relaxed));
    assert_eq!(h2.on_heard(&shared), HoldEvent::None);
    host.shutdown("test");
}

/// `h` (review): while held a loss request asks for nothing (the send loop would drop the key
/// frame) and starts no unrepaired clock; the resume grace merges only the repaired display's
/// frames from before the outage; a resume without a repair starts no grace; after the resume
/// the same old loss is not "unrepaired" at once.
#[test]
fn b30_host_hold_requests_scope_and_unrepaired_clock() {
    let pr = probe(0);
    let mut host = lane_with(31_004, pr.hooks.clone(), PathClass::WanV4);
    let shared = host.shared.clone();
    let id = host.lane_id();
    shared.active.store(CAP_HOLD, Ordering::Relaxed);
    // A request before the outage (frame 7 lost), 3 s ago; then a hold with no request
    // reaching the host (TCP silent too) and a resume.
    shared.live.lock().unwrap().disp(0).on_newest(9, Instant::now());
    assert!(matches!(
        host.on_feedback(&feedback(id, 7)),
        Ok(Some(Repair::KeyFrame(0)))
    ));
    host.repairs[0].2 = Instant::now().checked_sub(ms(3000)).unwrap();
    let mut hold = Hold::default();
    assert_eq!(
        hold.on_pass(&shared, Some(ms(1000))),
        HoldEvent::Silent { held: true }
    );
    assert!(host.held());
    assert_eq!(hold.on_heard(&shared), HoldEvent::Resume);
    assert_eq!(host.resumes(), 1);
    assert_eq!(hold_resume(&shared, &pr.hooks, Instant::now()), Some(0));
    assert!(host.repair_suppressed());
    // In the grace: display 0's frames up to 9 are covered; a later frame is a new loss.
    assert!(shared.resume_covers(0, 9));
    assert!(shared.resume_covers(0, 7));
    assert!(!shared.resume_covers(0, 10));
    assert!(!shared.resume_covers(1, 7));
    // Another display's loss is its own: not merged away.
    let merged = shared.b30.repair_merged.load(Ordering::Relaxed);
    let other = UdpVideoFeedback {
        display: 1,
        ..feedback(id, 3)
    };
    let _ = host.on_feedback(&other);
    assert_eq!(shared.b30.repair_merged.load(Ordering::Relaxed), merged);
    assert!(matches!(host.on_feedback(&feedback(id, 7)), Ok(None)));
    assert_eq!(shared.b30.repair_merged.load(Ordering::Relaxed), merged + 1);
    // After the grace the old loss asks again: its unrepaired clock restarted at the resume
    // (b27 counted from the request 3 s before and stopped the lane).
    shared.resumed_ms.store(0, Ordering::Relaxed);
    assert!(host.on_feedback(&feedback(id, 7)).is_ok());
    // A second hold: requests while held ask for nothing and start no clock.
    let keys = pr.keyframes.lock().unwrap().len();
    hold.on_pass(&shared, Some(ms(1000)));
    assert!(host.held());
    for _ in 0..3 {
        assert!(matches!(host.on_feedback(&feedback(id, 7)), Ok(None)));
    }
    assert!(host.repairs.is_empty());
    assert_eq!(pr.keyframes.lock().unwrap().len(), keys);
    host.shutdown("test");

    // A resume that asks for no repair (no display with frames) starts no grace.
    let pr2 = probe(0);
    let host2 = lane_with(31_005, pr2.hooks.clone(), PathClass::WanV4);
    let s2 = host2.shared.clone();
    s2.active.store(CAP_HOLD, Ordering::Relaxed);
    let mut h2 = Hold::default();
    h2.on_pass(&s2, Some(ms(1000)));
    assert_eq!(h2.on_heard(&s2), HoldEvent::Resume);
    assert_eq!(hold_resume(&s2, &pr2.hooks, Instant::now()), None);
    assert!(!host2.repair_suppressed());
    drop(host2);
}

/// `u` (review): on an internet lane with `u` active the first repair of a loss episode skips
/// `LOSS_KF_SPACING`; a second loss inside the episode keeps it. Without `u` the spacing holds.
#[test]
fn b30_host_episode_first_repair_skips_spacing() {
    let pr = probe(0);
    let mut host = lane_with(31_006, pr.hooks.clone(), PathClass::WanV4);
    let shared = host.shared.clone();
    let id = host.lane_id();
    // Display 9: no other test notes losses for it.
    let fb = |lost: u32| UdpVideoFeedback {
        display: 9,
        ..feedback(id, lost)
    };
    // A key frame asked 0 s ago (e.g. by a hold's resume) without `u`: the spacing defers.
    shared.kf_spacing.lock().unwrap().last = Some(Instant::now());
    assert!(matches!(host.on_feedback(&fb(5)), Ok(None)));
    assert!(shared.kf_spacing.lock().unwrap().deferred.contains(&9));
    // With `u` active: a new episode (that loss was not noted) goes now.
    shared.kf_spacing.lock().unwrap().deferred.clear();
    shared.kf_spacing.lock().unwrap().last = Some(Instant::now());
    shared.active.store(CAP_REPAIR, Ordering::Relaxed);
    assert!(matches!(host.on_feedback(&fb(20)), Ok(Some(Repair::KeyFrame(9)))));
    // A second loss inside the episode keeps the spacing.
    assert!(matches!(host.on_feedback(&fb(30)), Ok(None)));
    assert!(shared.kf_spacing.lock().unwrap().deferred.contains(&9));
    host.shutdown("test");
}

/// `u`: the viewer's two lane copies (and any later one) of a `req_id` reach the connection
/// once; another id goes through; nothing without `CAP_REPAIR` negotiated.
#[test]
fn b30_host_repair_dedupe() {
    let pr = probe(0);
    let shared = Shared::new(LaneClock::new());
    let mut b = RecvB30::default();
    let now = Instant::now();
    // Without the connection's b30 hooks a lane repair is dropped (TCP carries it).
    shared.negotiated.store(CAP_REPAIR, Ordering::Relaxed);
    b.on_received(
        Received::Repair(LaneRepair {
            req_id: 7,
            ..Default::default()
        }),
        &shared,
        1,
        now,
    );
    shared.negotiated.store(0, Ordering::Relaxed);
    attach(&shared, &pr);
    let r = LaneRepair {
        display: 0,
        req_id: 41,
        kind: REPAIR_KEY,
        first_frame: 3,
        last_frame: 4,
    };
    b.on_received(Received::Repair(r), &shared, 1, now);
    assert!(pr.repairs.lock().unwrap().is_empty());
    shared.negotiated.store(CAP_REPAIR, Ordering::Relaxed);
    for _ in 0..3 {
        b.on_received(Received::Repair(r), &shared, 1, now);
    }
    assert_eq!(*pr.repairs.lock().unwrap(), vec![r]);
    let r2 = LaneRepair { req_id: 42, ..r };
    b.on_received(Received::Repair(r2), &shared, 1, now);
    assert_eq!(*pr.repairs.lock().unwrap(), vec![r, r2]);
    // Counted: the one without hooks, 41 and 42.
    assert_eq!(shared.b30.repair_rx.load(Ordering::Relaxed), 3);
    assert_eq!(shared.b30.repair_dup.load(Ordering::Relaxed), 2);
    // The ids are remembered for the last `REPAIR_IDS` repairs.
    for id in 100..100 + REPAIR_IDS as u32 {
        b.on_received(Received::Repair(LaneRepair { req_id: id, ..r }), &shared, 1, now);
    }
    b.on_received(Received::Repair(r), &shared, 1, now);
    assert_eq!(pr.repairs.lock().unwrap().len(), 2 + REPAIR_IDS + 1);
}

/// `n`: a NACK resends the asked data fragments once, as type 12 with the original header and
/// a new seq; a second NACK gets nothing; no budget (target 0) or `n` inactive sends nothing;
/// without `CAP_NACK` negotiated the NACK is not even queued (an old viewer never gets
/// type 12).
#[test]
fn b30_host_nack_retransmits_once() {
    let shared = Shared::new(LaneClock::new());
    *shared.retx.lock().unwrap() = Retx::new(PathClass::WanV4.max_fragment_payload());
    let sender = Mutex::new(LaneSender::new(&SECRET, LANE, Role::Host, PathClass::WanV4));
    let msg = video(0, 20_000, true);
    let fb30 = FrameB30::of(&WanFlags::parse("n"), CAP_NACK, 0);
    assert!(fb30.retx && !fb30.small_min_parity);
    let (sent, _) = send_one(&sender, &msg, 9, fb30, Some(&shared.retx));
    let mut viewer = LaneCipher::new(&SECRET, LANE, Role::Viewer);
    let opened = open_all(&mut viewer, &sent);
    let last_seq = opened.last().unwrap().0;
    let n = header_of(&opened[0].1).frag_count;
    assert_eq!(shared.retx.lock().unwrap().ring.len(), 1);

    let nack = Nack {
        display: 0,
        frame_id: 9,
        frag_count: n,
        ranges: ArrayVec::try_from(&[(1u16, 2u16)][..]).unwrap(),
    };
    let mut b = RecvB30::default();
    let now = Instant::now();
    // Not negotiated: dropped at once.
    b.on_received(Received::Nack(nack.clone()), &shared, 1, now);
    assert!(shared.nacks.lock().unwrap().is_empty());
    shared.negotiated.store(CAP_NACK, Ordering::Relaxed);
    // Negotiated but not active: counted, not served.
    b.on_received(Received::Nack(nack.clone()), &shared, 1, now);
    assert!(shared.nacks.lock().unwrap().is_empty());
    shared.active.store(CAP_NACK, Ordering::Relaxed);
    b.on_received(Received::Nack(nack.clone()), &shared, 1, now);
    assert_eq!(shared.nacks.lock().unwrap().len(), 1);

    let mut p = wan_pacing();
    let mut w = Window::default();
    let mut wire = Vec::new();
    serve_nacks(&shared, &sender, &mut p, &mut w, || 8000, |d| {
        wire.push(d.to_vec());
        Ok(d.len())
    });
    assert_eq!(w.retx_dgrams, 2);
    let resent = open_all(&mut viewer, &wire);
    for (k, (seq, inner)) in resent.iter().enumerate() {
        assert!(*seq > last_seq);
        let i = 1 + k;
        match decode_inner(inner).unwrap() {
            Inner::VideoRetx { header, payload } => {
                let (orig_h, orig_p) = match decode_inner(&opened[i].1).unwrap() {
                    Inner::Video(h, p) => (h, p.to_vec()),
                    other => panic!("{other:?}"),
                };
                assert_eq!(header, orig_h);
                assert_eq!(payload, &orig_p[..]);
            }
            other => panic!("not a retransmission: {other:?}"),
        }
    }
    // The same NACK again (the viewer's second copy): nothing more.
    shared.nacks.lock().unwrap().push_back((nack.clone(), now));
    let mut wire2 = Vec::new();
    serve_nacks(&shared, &sender, &mut p, &mut w, || 8000, |d| {
        wire2.push(d.to_vec());
        Ok(d.len())
    });
    assert!(wire2.is_empty());
    assert_eq!(w.retx_dup, 2);
    // No budget (target 0): nothing.
    let other = Nack {
        ranges: ArrayVec::try_from(&[(0u16, 1u16)][..]).unwrap(),
        ..nack.clone()
    };
    shared.nacks.lock().unwrap().push_back((other.clone(), now));
    serve_nacks(&shared, &sender, &mut p, &mut w, || 0, |d| {
        wire2.push(d.to_vec());
        Ok(d.len())
    });
    assert!(wire2.is_empty());
    assert_eq!(w.retx_over, 1);
    // `n` went inactive meanwhile (latch, profile): counted, nothing sent.
    shared.active.store(0, Ordering::Relaxed);
    shared.nacks.lock().unwrap().push_back((other, now));
    serve_nacks(&shared, &sender, &mut p, &mut w, || 8000, |d| {
        wire2.push(d.to_vec());
        Ok(d.len())
    });
    assert!(wire2.is_empty());
    assert_eq!(w.retx_off, 1);
    // A loss report for the resent frame counts toward the latch, once.
    assert!(!shared.on_reported_loss(0, 9, 9, now));
    assert_eq!(shared.b30.retx_lost.load(Ordering::Relaxed), 1);
    assert!(!shared.on_reported_loss(0, 9, 9, now));
    assert_eq!(shared.b30.retx_lost.load(Ordering::Relaxed), 1);
}

/// `o`: the 10 s minimum filter under a clock offset that makes the transit wrap, its expiry,
/// and the receive rate.
#[test]
fn b30_host_owd_min_filter_offset_and_wrap() {
    let t0 = Instant::now();
    let s = Duration::from_secs;
    for offset in [0u32, u32::MAX - 20_000, 0x8000_0000, 123_456_789] {
        let tr = |owd: u32| offset.wrapping_add(owd);
        let mut f = OwdFilter::default();
        assert_eq!(f.on_frame(tr(30_000), 0, 0, t0).0, 0);
        assert_eq!(f.on_frame(tr(25_000), 0, 0, t0).0, 0);
        assert_eq!(f.on_frame(tr(45_000), 0, 0, t0).0, 20_000);
        assert_eq!(f.on_frame(tr(35_000), 0, 0, t0 + s(5)).0, 10_000);
        // The minimum of 25 ms aged out; 35 ms (5 s old) is the new one.
        assert_eq!(f.on_frame(tr(40_000), 0, 0, t0 + s(11)).0, 5_000);
        // Below the minimum: no negative excess.
        assert_eq!(f.on_frame(tr(1_000), 0, 0, t0 + s(11)).0, 0);
    }
    // 20 kB frames every 16.667 ms on a viewer clock about to wrap: 9.6 Mbit/s.
    let mut f = OwdFilter::default();
    let mut kbps = 0;
    for i in 0..120u32 {
        let rx = (u32::MAX - 500_000).wrapping_add(i * 16_667);
        kbps = f.on_frame(5_000, rx, 20_000, t0).1;
        if i < 6 {
            assert_eq!(kbps, 0, "{i}");
        }
    }
    assert!((9_400..=9_800).contains(&kbps), "{kbps}");

    // Into `LaneSignal` from the receive path, against the frame's first datagram.
    let shared = Shared::new(LaneClock::new());
    let signal = Arc::new(LaneSignal::default());
    let _ = shared.signal.set(signal.clone());
    {
        let mut l = shared.live.lock().unwrap();
        l.on_first_tx(1_000, 5_000);
        l.on_first_tx(17_667, 21_667);
    }
    let mut b = RecvB30::default();
    let timing = |send_us: u32, first_rx_us: u32| {
        Received::FrameTiming(FrameTiming {
            display: 0,
            frame_id: 1,
            send_us,
            first_rx_us,
            asm_us: 700,
            rx_bytes: 3000,
            flags: 0,
        })
    };
    b.on_received(timing(1_000, 9_000_000), &shared, 1, t0);
    assert!(signal.owd_excess().is_none());
    shared.negotiated.store(CAP_TIMING, Ordering::Relaxed);
    b.on_received(timing(1_000, 9_000_000), &shared, 1, t0);
    assert_eq!(signal.owd_excess().map(|(e, _)| e), Some(0));
    assert_eq!(signal.asm_spread_us(), 700);
    b.on_received(timing(17_667, 9_019_667), &shared, 1, t0);
    assert_eq!(signal.owd_excess().map(|(e, _)| e), Some(3_000));
    // An unknown frame is ignored.
    b.on_received(timing(99, 9_100_000), &shared, 1, t0);
    assert_eq!(signal.owd_excess().map(|(e, _)| e), Some(3_000));
    signal.clear_owd();
    assert!(signal.owd_excess().is_none());
}

/// `i`: an `Input` datagram reaches the connection as one batch, only with `CAP_INPUT`;
/// `send_input_ack` reaches the connection's lane only with `CAP_INPUT` negotiated and a
/// viewer connected.
#[test]
fn b30_host_input_batches_and_ack() {
    let mut pr = probe(0);
    let shared = Shared::new(LaneClock::new());
    attach(&shared, &pr);
    let mut b = RecvB30::default();
    let now = Instant::now();
    let input = || Received::Input {
        first_seq: 10,
        send_us: 777,
        events: vec![vec![1, 2], vec![3]],
    };
    b.on_received(input(), &shared, 1, now);
    assert!(pr.input.try_recv().is_err());
    shared.negotiated.store(CAP_INPUT, Ordering::Relaxed);
    b.on_received(input(), &shared, 1, now);
    assert_eq!(
        pr.input.try_recv().unwrap(),
        LaneInputBatch {
            first_seq: 10,
            send_us: 777,
            recv_at: now,
            events: vec![vec![1, 2], vec![3]],
        }
    );

    let conn = 31_002;
    let mut host = lane_with(conn, pr.hooks.clone(), PathClass::WanV4);
    let view = UdpSocket::bind("127.0.0.1:0").unwrap();
    view.set_read_timeout(Some(ms(500))).unwrap();
    let ack = InputAck {
        next_seq: 12,
        echo_us: 777,
        hold_us: 40,
    };
    // No viewer yet, nothing negotiated: nothing.
    send_input_ack(conn, ack);
    assert_eq!(host.shared.b30.input_acks.load(Ordering::Relaxed), 0);
    let socket = host.link.socket.upgrade().unwrap();
    socket.connect(view.local_addr().unwrap()).unwrap();
    *host.shared.peer.lock().unwrap() = Some(view.local_addr().unwrap());
    send_input_ack(conn, ack);
    assert_eq!(host.shared.b30.input_acks.load(Ordering::Relaxed), 0);
    set_negotiated_caps(conn, CAP_INPUT);
    assert_eq!(host.negotiated_caps(), CAP_INPUT);
    send_input_ack(conn, ack);
    assert_eq!(host.shared.b30.input_acks.load(Ordering::Relaxed), 1);
    let mut buf = [0u8; 256];
    assert!(view.recv(&mut buf).unwrap() > 0);
    // The connection's b30 hooks reach its lane, and its next lanes.
    let hooks_b30 = || LiveHooksB30 {
        input: unbounded_channel().0,
        repair: Box::new(|_| {}),
        first_tx: Box::new(|_, _, _| {}),
    };
    assert!(host.shared.b30_hooks().is_none());
    set_live_hooks_b30(conn, hooks_b30());
    assert!(host.shared.b30_hooks().is_some());
    let mut next = lane_with(conn, pr.hooks.clone(), PathClass::WanV4);
    assert!(next.shared.b30_hooks().is_some());
    // A new lane is negotiated afresh on its READY.
    assert_eq!(next.negotiated_caps(), 0);
    next.shutdown("test");
    // `send_input_ack` reached the newest lane of the connection; the first one is still up.
    send_input_ack(conn, ack);
    assert_eq!(host.shared.b30.input_acks.load(Ordering::Relaxed), 1);
    // The lane gone: nothing.
    host.shutdown("test");
    drop(socket);
    send_input_ack(conn, ack);
    assert_eq!(host.shared.b30.input_acks.load(Ordering::Relaxed), 1);
    forget_conn(conn);
}

/// `f`: the skip rule and its backlog estimate; `o`: the `first_tx` hook's arguments.
#[test]
fn b30_host_skip_pend_rule() {
    let iv = Duration::from_micros(16_667);
    // 1 MB/s: 2 intervals are 33 kB.
    assert!(!skip_pend(30_000.0, 1e6, iv));
    assert!(skip_pend(40_000.0, 1e6, iv));
    assert!(!skip_pend(1e9, 0.0, iv));
    assert!(!skip_pend(1e9, f64::INFINITY, iv));
    let mut p = wan_pacing();
    p.avg_wire = 12_000.0;
    assert_eq!(p.pend_bytes(0), 12_000.0);
    assert_eq!(p.pend_bytes(2), 36_000.0);
    // A slow pacer and a queue: the capture tick waits (fetched after the send); without `f`
    // the rule never runs (the b27 path reports after the send anyway).
    assert!(skip_pend(p.pend_bytes(2), 1e6, iv));
    assert!(fetched_before_send(false, WanFlags::parse("fs")));
    assert!(!fetched_before_send(false, WanFlags::parse("ahu")));
    // The tap's queue count, as the send loop takes jobs.
    let shared = Shared::new(LaneClock::new());
    shared.queued_jobs.store(3, Ordering::Relaxed);
    assert_eq!(take_queued(&shared), 2);
    shared.queued_jobs.store(0, Ordering::Relaxed);
    assert_eq!(take_queued(&shared), 0);
    assert_eq!(job_display_pts(&video(2, 77, false)), Some((2, 77)));
    assert_eq!(job_display_pts(&super::latency_tests::switch_display()), None);
}

/// Test hook `udp-video-test-loss`: that permille of the data datagrams is sealed and not sent
/// (evenly spread), parity always goes; the frame still goes into the ring for a NACK.
#[test]
fn b30_host_test_loss_drops_data_datagrams() {
    let mut p = wan_pacing();
    let drops = (0..1000).filter(|_| p.test_drop(20)).count();
    assert_eq!(drops, 20);
    assert!((0..1000).all(|_| !p.test_drop(0)));

    let shared = Shared::new(LaneClock::new());
    *shared.retx.lock().unwrap() = Retx::new(PathClass::WanV4.max_fragment_payload());
    let sender = Mutex::new(LaneSender::new(&SECRET, LANE, Role::Host, PathClass::WanV4));
    let msg = video(0, 60_000, true);
    let all = FrameB30::of(&WanFlags::parse("n"), CAP_NACK, 250);
    let (sent, w) = send_one(&sender, &msg, 1, all, Some(&shared.retx));
    let data = msg
        .write_to_bytes()
        .unwrap()
        .len()
        .div_ceil(PathClass::WanV4.max_fragment_payload());
    assert_eq!(w.test_drop as usize, data / 4);
    assert_eq!(sent.len() as u64, w.dgrams);
    let mut viewer = LaneCipher::new(&SECRET, LANE, Role::Viewer);
    let opened = open_all(&mut viewer, &sent);
    // The dropped ones used their seqs: gaps in the sequence.
    let gaps = opened
        .windows(2)
        .map(|x| x[1].0 - x[0].0 - 1)
        .sum::<u64>();
    assert_eq!(gaps, w.test_drop);
    let parity = opened
        .iter()
        .filter(|(_, i)| matches!(decode_inner(i), Ok(Inner::Fec(..))))
        .count();
    assert_eq!(parity, fec::parity_for(data, 20));
    assert_eq!(shared.retx.lock().unwrap().ring.len(), 1);
    // `e` with `n`: a small frame (one fragment) takes one parity shard.
    let small = small_video(500);
    let fb = FrameB30::of(&WanFlags::parse("ne"), CAP_NACK, 0);
    assert!(fb.small_min_parity);
    let (sent, w) = send_one(&sender, &small, 2, fb, None);
    assert_eq!((sent.len(), w.fec_dgrams), (2, 1));
    let (sent, w) = send_one(&sender, &small, 3, FrameB30::default(), None);
    assert_eq!((sent.len(), w.fec_dgrams), (3, 2));
}

/// The `udp-video-test-loss` option is read with the flags and shown on the window line.
#[test]
fn b30_host_test_loss_option() {
    force_flags("-");
    opt::set_override(OPTION_TEST_LOSS, "30");
    WAN_OPTIONS_AT.store(0, Ordering::Relaxed);
    assert_eq!(test_loss_now(), 30);
    clear_flags();
    assert_eq!(test_loss_now(), test_loss_permille(&opt::get(OPTION_TEST_LOSS)));
}
