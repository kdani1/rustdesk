//! Harness seam tests: `ViewerLane::accept` (the tail of `on_offer`) and the forced internet
//! offer check.

use super::*;

/// `accept` starts the client and a live lane's state for an `Accepted` the caller built
/// (loopback, which `on_offer` would refuse).
#[test]
fn latency_harness_viewer_accept() {
    let lo: IpAddr = "127.0.0.1".parse().unwrap();
    let a = Accepted {
        local: lo,
        host: SocketAddr::new(lo, 9),
        secret: [3u8; SECRET_LEN],
        every: 1,
        live: true,
        timeout: Duration::from_millis(1000),
        fec: 0,
        wan: None,
    };
    let mut lane = ViewerLane::default();
    let _rx = lane.begin_round("harness", None, None, None);
    let (tx, _rx2) = mpsc::unbounded_channel();
    let bound = lane.accept(&a, 11, tx).unwrap();
    assert_eq!(bound.ip(), lo);
    assert_ne!(bound.port(), 0);
    assert_eq!(lane.client.as_ref().map(|c| c.lane_id), Some(11));
    assert!(lane.live.is_some());
    assert!(lane.last_offer.is_some());
    // A shadow accept replaces it and has no live state.
    let shadow = Accepted { live: false, ..a };
    let (tx, _rx3) = mpsc::unbounded_channel();
    lane.accept(&shadow, 12, tx).unwrap();
    assert_eq!(lane.client.as_ref().map(|c| c.lane_id), Some(12));
    assert!(lane.live.is_none());
    lane.end_round();
    assert!(lane.client.is_none());
}

/// `udp-video-sim-wan`: an internet offer toward a LAN host passes only when forced.
#[test]
fn latency_harness_viewer_sim_wan_offer() {
    let o = UdpVideoOffer {
        version: 1,
        mode: udp_video_offer::Mode::ModeShadow.into(),
        lane_id: 7,
        secret: vec![9u8; SECRET_LEN].into(),
        port: 40000,
        max_datagram: 1024,
        shadow_every: 2,
        wan: true,
        ..Default::default()
    };
    let lan = WanRound {
        host: Some("192.168.1.5".parse().unwrap()),
        rendezvous: "rs.example".to_owned(),
    };
    assert!(check_wan_offer(&o, &lan).is_err());
    assert!(check_wan_offer_with(&o, &lan, false).is_err());
    let a = check_wan_offer_with(&o, &lan, true).unwrap();
    assert_eq!(a.host, "192.168.1.5:40000".parse().unwrap());
    assert_eq!(a.local, "0.0.0.0".parse::<IpAddr>().unwrap());
    // Loopback stays refused.
    let lo = WanRound {
        host: Some("127.0.0.1".parse().unwrap()),
        ..lan.clone()
    };
    assert!(check_wan_offer_with(&o, &lo, true).is_err());
    // A forwarded offer naming a LAN address.
    let mut fwd = o.clone();
    fwd.ip = vec![192, 168, 1, 7].into();
    assert!(check_wan_offer(&fwd, &lan).is_err());
    assert_eq!(
        check_wan_offer_with(&fwd, &lan, true).unwrap().host,
        "192.168.1.7:40000".parse().unwrap()
    );
}
