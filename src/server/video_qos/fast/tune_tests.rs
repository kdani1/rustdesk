//! Harness seam tests: `FastTune` defaults equal the old constants (literal values copied from
//! the code before the seam), its `k=v` list, and `ConnFastAbr::on_second_with`.

use super::*;

#[test]
fn latency_harness_fast_tune_default_is_old_constants() {
    let t = FastTune::default();
    // LAN set.
    assert_eq!(t.t_hi_init_ms, 60.0);
    assert_eq!(t.t_hi_min_ms, 30.0);
    assert_eq!(t.t_hi_max_ms, 150.0);
    assert_eq!(t.t_hi_gain, 2.5);
    assert_eq!(t.beta, 0.85);
    assert_eq!(t.overuse_step, 0.9);
    assert_eq!(t.mult_increase_per_s, 1.08);
    // Internet set.
    assert_eq!(t.internet_t_hi_min_ms, 30.0);
    assert_eq!(t.internet_t_hi_max_ms, 60.0);
    assert_eq!(t.internet_t_hi_gain, 1.5);
    assert_eq!(t.internet_cut_step, 0.85);
    assert_eq!(t.internet_cut_spacing_us, 3_000_000);
    assert_eq!(t.internet_guard_q_ms, 60.0);
    assert_eq!(t.internet_guard_step, 0.78);
    assert_eq!(t.internet_guard_max_cuts, 3);
    assert_eq!(t.internet_mult_increase_per_s, 1.04);
    assert_eq!(t.internet_increase_q_max_ms, 35.0);
    assert_eq!(t.internet_increase_q_cap_ms, 50.0);
    assert_eq!(t.internet_increase_after_us, 3_000_000);
    assert_eq!(t.internet_c_expire_us, 10_000_000);
    assert_eq!(t.fb_loss_high, 0.10);
    assert_eq!(t.fb_loss_low, 0.02);
    assert_eq!(FastTune::from_text(""), t);
    // The estimator of `new` runs on it.
    let e = FastEstimator::new(false);
    assert_eq!(*e.tune(), t);
    assert_eq!(e.t_hi(), 60.0);
}

#[test]
fn latency_harness_fast_tune_parse() {
    let t = FastTune::from_text(
        "internet_t_hi_max_ms=80; BETA=0.8; internet_guard_max_cuts=5; \
         internet_cut_spacing_us=2000000; fb_loss_low=0.05; no_such=1; t_hi_gain=-2; \
         internet_guard_max_cuts=300",
    );
    let d = FastTune::default();
    assert_eq!(t.internet_t_hi_max_ms, 80.0);
    assert_eq!(t.beta, 0.8);
    // The later bad value leaves the earlier good one.
    assert_eq!(t.internet_guard_max_cuts, 5);
    assert_eq!(t.internet_cut_spacing_us, 2_000_000);
    assert_eq!(t.fb_loss_low, 0.05);
    assert_eq!(t.t_hi_gain, d.t_hi_gain);
    let mut x = FastTune::default();
    assert_eq!(
        x.set("unknown", "1"),
        Err(crate::udp_video::opt::KvError::Unknown)
    );
    assert_eq!(x.set("beta", "x"), Err(crate::udp_video::opt::KvError::Bad));
    assert_eq!(x, d);
}

/// `with_tune` starts from the tune's initial threshold.
#[test]
fn latency_harness_fast_with_tune() {
    let t = FastTune {
        t_hi_init_ms: 45.0,
        ..Default::default()
    };
    let e = FastEstimator::with_tune(true, t);
    assert_eq!(e.t_hi(), 45.0);
    assert!(e.is_ack());
    assert_eq!(*e.tune(), t);
}

/// `on_second_with` runs one second with the caller's context and gives back the report; the
/// epoch is the context's.
#[test]
fn latency_harness_fast_on_second_with() {
    let c = ConnFastAbr::new(-424_242, false);
    c.set_internet(true);
    let ctx = Context {
        configured_kbps: 8000,
        fps: 60,
        floor_kbps: 1000,
        ceil_kbps: 20_000,
        quality: 1.0,
        vbr: true,
        stream_kbps: 8000,
        epoch: 3,
        displays: 1,
        live: false,
        custom_fps: 0,
        auto_fps: 0,
    };
    let t0 = Instant::now();
    for i in 0..3u64 {
        let r = c.on_second_with(t0 + Duration::from_secs(i), ctx);
        assert_eq!(r.epoch, 3);
        if !c.live.load(Ordering::Relaxed) {
            assert!(r.set_kbps.is_none());
            assert!(r.step.is_none());
        }
    }
}
