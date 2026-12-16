//! Harness seam tests: `PlayoutTune` defaults equal the old constants (literal values copied
//! from the code before the seam), its `k=v` list, and a playout built with it.

use super::*;

#[test]
fn latency_harness_playout_tune_default_is_old_constants() {
    let t = PlayoutTune::default();
    assert_eq!(t.default_max_ms, 50);
    assert_eq!(t.down_after_slots, 3);
    assert_eq!(t.up_late_frames, 1);
    assert_eq!(t.decode_margin_us, 3_000);
    assert!(t.stall_tolerant);
    assert!(t.late_grid);
    assert_eq!(PlayoutTune::from_text(""), t);
    // A playout with the default tune is the one `with_cap` builds.
    let a = Playout::<u32>::with_tune(50, t);
    let b = Playout::<u32>::with_cap(50);
    assert_eq!(a.depth.down_after_slots, b.depth.down_after_slots);
    assert_eq!(a.depth.up_late_frames, b.depth.up_late_frames);
    assert_eq!(a.depth.cap_us, b.depth.cap_us);
    assert_eq!(a.decode_margin_us, b.decode_margin_us);
    assert_eq!(a.late_grid, b.late_grid);
}

#[test]
fn latency_harness_playout_tune_parse() {
    let t = PlayoutTune::from_text(
        "default_max_ms=80; down_after_slots=5; up_late_frames=2; decode_margin_us=1500; \
         stall_tolerant=0; late_grid=N; nope=1; default_max_ms=999; up_late_frames=0",
    );
    assert_eq!(t.default_max_ms, 80);
    assert_eq!(t.down_after_slots, 5);
    assert_eq!(t.up_late_frames, 2);
    assert_eq!(t.decode_margin_us, 1500);
    assert!(!t.stall_tolerant);
    assert!(!t.late_grid);
    let mut x = PlayoutTune::default();
    assert_eq!(
        x.set("late_grid", "maybe"),
        Err(crate::udp_video::opt::KvError::Bad)
    );
    assert_eq!(x.set("x", "1"), Err(crate::udp_video::opt::KvError::Unknown));
    assert_eq!(x, PlayoutTune::default());
}

/// The tune reaches the depth controller and the decode lead.
#[test]
fn latency_harness_playout_with_tune() {
    let t = PlayoutTune {
        down_after_slots: 7,
        up_late_frames: 4,
        decode_margin_us: 10_000,
        late_grid: false,
        ..Default::default()
    };
    let mut p = Playout::<u32>::with_tune(100, t);
    assert_eq!(p.depth.down_after_slots, 7);
    assert_eq!(p.depth.up_late_frames, 4);
    assert!(!p.late_grid);
    p.on_decoded(Duration::from_millis(5));
    if SUPPORTED {
        assert_eq!(p.lead_us, 15_000);
    }
    let mut d = Playout::<u32>::with_cap(100);
    d.on_decoded(Duration::from_millis(5));
    if SUPPORTED {
        assert_eq!(d.lead_us, 8_000);
    }
}

/// `admit` and `pop_ready` are reachable for the simulator: a frame admitted in low mode comes
/// out at once.
#[test]
fn latency_harness_playout_admit_pop() {
    let mut p = Playout::<u32>::with_tune(50, PlayoutTune::default());
    let now = Instant::now();
    p.admit(7, true, Some(0), now, now);
    let mut got = None;
    for _ in 0..3 {
        if let Some((f, _)) = p.pop_ready(now + Duration::from_millis(100)) {
            got = Some(f);
            break;
        }
    }
    assert_eq!(got, Some(7));
}
