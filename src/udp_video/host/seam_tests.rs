//! Harness seam tests for the lane: `LaneTune` defaults equal the old constants (literal values
//! copied from the code before the seam), its `k=v` list, the tuned pacing copy, and the forced
//! internet gate.

use super::*;

#[test]
fn latency_harness_lane_tune_default_is_old_constants() {
    let t = LaneTune::default();
    assert_eq!(t.wan_burst, 4);
    assert_eq!(t.win_frames, 3);
    assert_eq!(t.win_wait_ms, 100);
    assert_eq!(t.win_frames_lan, 6);
    assert_eq!(t.win_wait_lan_ms, 35);
    assert_eq!(t.win_frames_wan_min, 6);
    assert_eq!(t.win_frames_wan_max, 12);
    assert_eq!(t.win_wait_wan_ms, 40);
    assert_eq!(t.win_frames_base_min, 3);
    assert_eq!(t.win_frames_base_max, 6);
    assert_eq!(t.spread_wan_ms, 60.0);
    assert_eq!(t.spread_wan_p_ms, 8.0);
    assert_eq!(t.fec_min, 10);
    assert_eq!(t.fec_max, 50);
    assert!(t.spreads_default());
    assert_eq!(LaneTune::from_text(""), t);
    // Params carry the default unless the option sets it.
    let p = Params::from_options(Mode::Live, "", "", "", "");
    assert_eq!(p.tune, t);
    assert_eq!(p.with_tune(LaneTune::from_text("")).tune, t);
}

#[test]
fn latency_harness_lane_tune_parse() {
    let t = LaneTune::from_text(
        "wan_burst=6; win_frames_lan=8; win_wait_wan_ms=55; spread_wan_p_ms=4.5; fec_max=40; \
         bogus=1; spread_wan_ms=abc; win_frames=0; wan_burst_x=2",
    );
    let d = LaneTune::default();
    assert_eq!(t.wan_burst, 6);
    assert_eq!(t.win_frames_lan, 8);
    assert_eq!(t.win_wait_wan_ms, 55);
    assert_eq!(t.spread_wan_p_ms, 4.5);
    assert_eq!(t.fec_max, 40);
    // Bad values and unknown keys leave the defaults.
    assert_eq!(t.spread_wan_ms, d.spread_wan_ms);
    assert_eq!(t.win_frames, d.win_frames);
    assert!(!t.spreads_default());
    let mut x = LaneTune::default();
    assert_eq!(x.set("wan_burst", "65"), Err(crate::udp_video::opt::KvError::Bad));
    assert_eq!(x.set("nope", "1"), Err(crate::udp_video::opt::KvError::Unknown));
    assert_eq!(x, d);
}

/// The WAN burst of `for_wan` follows the tune when the burst option is at its default.
#[test]
fn latency_harness_lane_tune_wan_burst() {
    let tune = LaneTune::from_text("wan_burst=2");
    let p = Params::from_options(Mode::Live, "", "", "", "").with_tune(tune);
    assert_eq!(p.for_wan(PathClass::WanV4).burst, 2);
    // An explicit udp-video-burst wins.
    let p = Params::from_options(Mode::Live, "", "9", "", "").with_tune(tune);
    assert_eq!(p.for_wan(PathClass::WanV4).burst, 9);
    let p = Params::from_options(Mode::Live, "", "", "", "");
    assert_eq!(p.for_wan(PathClass::WanV4).burst, WAN_BURST);
}

/// The tuned pacing copy with the default spreads is exactly `pacing::target_rate_wan`.
#[test]
fn latency_harness_lane_wan_rate_copy_matches_pacing() {
    let t = LaneTune::default();
    for bytes in [0usize, 900, 15_200, 120_000] {
        for iv_us in [0u64, 4_000, 16_667, 33_333, 100_000] {
            let iv = Duration::from_micros(iv_us);
            for ref_bps in [0.0, 5e6, 40e6] {
                for peak_bps in [0.0, 3e6, 80e6] {
                    for key in [false, true] {
                        let a = pacing::target_rate_wan(bytes, iv, ref_bps, 2.5, peak_bps, key);
                        let b = wan_rate_tuned(&t, bytes, iv, ref_bps, 2.5, peak_bps, key);
                        let c = wan_rate(&t, bytes, iv, ref_bps, 2.5, peak_bps, key);
                        assert!(
                            (a == b || (a - b).abs() <= 1e-9 * a.abs()) && a == c,
                            "bytes={bytes} iv={iv_us} ref={ref_bps} peak={peak_bps} key={key}: {a} {b} {c}"
                        );
                    }
                }
            }
        }
    }
    // A longer P-frame spread lowers the rate of a large P-frame.
    let mut slow = t;
    slow.spread_wan_p_ms = 16.0;
    let iv = Duration::from_micros(16_667);
    assert!(
        wan_rate(&slow, 15_200, iv, 5e6, 2.5, 80e6, false)
            < wan_rate(&t, 15_200, iv, 5e6, 2.5, 80e6, false)
    );
}

/// The send window follows the tune; the default is the constants.
#[test]
fn latency_harness_lane_tune_window() {
    let iv = Duration::from_micros(16_667);
    let mut l = Live {
        lan: true,
        ..Default::default()
    };
    assert_eq!(l.window(), (WINDOW_FRAMES_LAN, WINDOW_WAIT_MAX_LAN));
    l.tune.win_frames_lan = 9;
    l.tune.win_wait_lan_ms = 20;
    assert_eq!(l.window(), (9, Duration::from_millis(20)));
    let mut l = Live::default();
    assert_eq!(l.window(), (WINDOW_FRAMES, WINDOW_WAIT_MAX));
    l.tune.win_frames = 5;
    assert_eq!(l.window(), (5, WINDOW_WAIT_MAX));
    // Flag `w`: the window from the ACK RTT, in the tuned bounds.
    let mut l = Live {
        wan: true,
        interval: iv,
        flags: WanFlags {
            rtt_window: true,
            ..Default::default()
        },
        ..Default::default()
    };
    assert_eq!(l.window(), (WINDOW_FRAMES_WAN_MIN, WINDOW_WAIT_MAX_WAN));
    l.tune.win_frames_wan_min = 2;
    l.tune.win_frames_wan_max = 4;
    l.tune.win_wait_wan_ms = 70;
    assert_eq!(l.window(), (2, Duration::from_millis(70)));
    // The b27 window (no flag `w`), base RTT unknown: its minimum.
    let mut l = Live {
        wan: true,
        interval: iv,
        ..Default::default()
    };
    assert_eq!(l.window(), (WINDOW_FRAMES_BASE_MIN, WINDOW_WAIT_MAX));
    l.tune.win_frames_base_min = 5;
    assert_eq!(l.window(), (5, WINDOW_WAIT_MAX));
    // A held frame's time counts into `win_blocked`.
    l.on_win_release(Duration::from_millis(7));
    l.on_win_release(Duration::from_millis(5));
    assert_eq!(l.win_blocked, Duration::from_millis(12));
}

/// `udp-video-sim-wan`: a LAN viewer passes the internet gate only when forced.
#[test]
fn latency_harness_lane_sim_wan_gate() {
    let lan_peer = Gate {
        direct_tcp: true,
        direct_any: true,
        relay: false,
        secured: true,
        local: "192.168.1.9:21118".parse().unwrap(),
        peer: "192.168.1.5:50000".parse().unwrap(),
    };
    assert!(wan_gate(&lan_peer).is_err());
    assert!(wan_gate_with(&lan_peer, false).is_err());
    assert_eq!(
        wan_gate_with(&lan_peer, true).unwrap(),
        "192.168.1.5".parse::<IpAddr>().unwrap()
    );
    // Still not over relay, unencrypted or loopback.
    let relay = Gate {
        direct_any: false,
        relay: true,
        ..lan_peer
    };
    assert!(wan_gate_with(&relay, true).is_err());
    let plain = Gate {
        secured: false,
        ..lan_peer
    };
    assert!(wan_gate_with(&plain, true).is_err());
    let lo = Gate {
        peer: "127.0.0.1:50000".parse().unwrap(),
        ..lan_peer
    };
    assert!(wan_gate_with(&lo, true).is_err());
    // An internet viewer passes either way.
    let wan = Gate {
        peer: "81.2.3.4:50000".parse().unwrap(),
        ..lan_peer
    };
    assert_eq!(wan_gate(&wan), wan_gate_with(&wan, true));
}
