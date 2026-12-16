//! b23: the NV SDK driver's VBV, the bitrate in kbps with wan-max-kbps, and
//! enable-fast-abr=auto with its hand-back.
use super::*;
use fast::{auto_gate, Applied, LiveMode, Report, Step};

#[test]
fn latency_nv_vbv_bits_in_frames() {
    use scrap::codec::nv_vbv_bits;
    // Two frames at 6600 kbps: 440 kbit at 30 fps, 220 kbit at 60 fps.
    assert_eq!(nv_vbv_bits(6600, 30, 2), 440_000);
    assert_eq!(nv_vbv_bits(6600, 60, 2), 220_000);
    // Kept in frames when the bitrate or the frame rate changes.
    assert_eq!(nv_vbv_bits(3300, 60, 2), 110_000);
    assert_eq!(nv_vbv_bits(6600, 120, 2), 110_000);
    // At least one frame.
    assert_eq!(nv_vbv_bits(6000, 60, 0), 100_000);
    assert_eq!(nv_vbv_bits(6000, 60, 1), 100_000);
}

// One internet viewer at custom quality 2.0 (the WAN cap) on an encoder that takes kbps, whose
// curve is `per_ratio` kbps per unit of ratio (its size), with `wan-max-kbps` = `max_kbps`.
fn kbps_session(per_ratio: f32, max_kbps: Option<u32>) -> VideoQoS {
    let mut qos = super::smoke::session(60, Quality::Custom(2.0));
    qos.new_display("first".to_owned());
    qos.set_support_changing_quality("first", true);
    qos.abr_config = true;
    qos.set_bitrate_curve(Some(Box::new(move |r| (per_ratio * r) as u32)));
    qos.set_kbps_encoder(true);
    qos.user_wan(
        1,
        Some(WanCaps {
            max_kbps,
            ..Default::default()
        }),
    );
    qos.ratio = 2.0;
    let kbps = qos.curve_kbps(2.0).unwrap();
    qos.store_bitrate_at(kbps, 2.0);
    qos
}

#[test]
fn latency_wan_max_kbps_sets_the_ceiling_at_every_encode_size() {
    // 1440p and 1080p curves: without the option each has its own ceiling.
    assert_eq!(kbps_session(3300.0, None).curve_kbps(2.0), Some(6600));
    assert_eq!(kbps_session(2403.0, None).curve_kbps(2.0), Some(4806));
    // With it the quality cap stands for wan-max-kbps whatever the size, and lower ratios
    // scale with it.
    for per_ratio in [3300.0, 2403.0] {
        let qos = kbps_session(per_ratio, Some(8000));
        assert_eq!(qos.curve_kbps(2.0), Some(8000));
        assert_eq!(qos.curve_kbps(1.0), Some(4000));
        // The fast estimators convert at the same scale: the ceiling is 8000, the curve is
        // still trusted, a target in kbps maps back to its ratio.
        let ctx = qos.fast_context(1, true);
        assert_eq!((ctx.configured_kbps, ctx.ceil_kbps), (8000, 8000));
        assert!(qos.trusted_curve().is_some());
        assert!((qos.ratio_for_kbps(4000.0).unwrap() - 1.0).abs() < 1e-3);
    }
    // An encoder on the ratio path ignores the option.
    let mut qos = kbps_session(3300.0, Some(8000));
    qos.set_kbps_encoder(false);
    assert_eq!(qos.curve_kbps(2.0), Some(6600));
}

#[test]
fn latency_fast_auto_gate_truth_table() {
    for internet in [false, true] {
        for feedback in [false, true] {
            for game in [false, true] {
                let gate = auto_gate(internet, feedback, game);
                assert_eq!(gate, internet && feedback && game);
                assert_eq!(LiveMode::Auto.live(gate), gate);
                assert!(LiveMode::On.live(gate));
                assert!(!LiveMode::Off.live(gate));
            }
        }
    }
    assert_eq!(LiveMode::from_option(""), LiveMode::Auto);
    assert_eq!(LiveMode::from_option("auto"), LiveMode::Auto);
    assert_eq!(LiveMode::from_option("Y"), LiveMode::On);
    assert_eq!(LiveMode::from_option("N"), LiveMode::Off);
}

#[test]
fn latency_fast_auto_hand_back_freezes_the_ratio() {
    let mut qos = stable_qos();
    qos.new_display("test".to_owned());
    qos.set_support_changing_quality("test", true);
    qos.store_bitrate(4000);
    qos.first_reply_adjusts_ratio = true;
    qos.advance_ms(4000);
    let epoch = qos.fast_epoch;
    let report = |set_kbps: Option<f64>, step: Option<Step>| Report {
        epoch,
        set_kbps,
        step,
    };
    // Live (the gate open): a cut.
    assert_eq!(qos.on_fast(1, report(Some(4000.0), None)), Applied::Kept);
    let applied = qos.on_fast(1, report(Some(2000.0), Some(Step::Cut { react_ms: 50.0 })));
    assert!(matches!(applied, Applied::Ratio { .. }), "{applied:?}");
    let cut = qos.ratio();
    // The gate closes: shadow reports no target. The ratio stays where the cut left it and
    // the TestDelay loop drives again (it raises a dynamic screen's ratio).
    assert_eq!(qos.on_fast(1, report(None, None)), Applied::Kept);
    assert!(!qos.fast_live());
    assert_eq!(qos.ratio(), cut);
    qos.advance_ms(3100);
    qos.update_display_data("test", 30);
    assert!(qos.ratio() > cut, "{} {}", qos.ratio(), cut);
}
