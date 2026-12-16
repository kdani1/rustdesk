use super::*;

// An internet viewer (id 1) asking for the Quest's custom quality 200 (ratio 4.0) at 90 fps:
// classified at authorization (user_wan), then its login image quality applies.
fn wan_session() -> VideoQoS {
    let mut qos = super::smoke::session(90, Quality::Custom(4.0));
    qos.new_display("first".to_owned());
    qos.user_wan(1, Some(WanCaps::default()));
    qos.user_image_quality(1, 200 << 8);
    qos
}

#[test]
fn latency_wan_caps_custom_quality_and_fps() {
    let mut qos = wan_session();
    assert_eq!(qos.latest_quality(), Quality::Custom(2.0));
    assert_eq!(qos.ratio(), 2.0);
    assert_eq!(qos.highest_fps(), 60);
}

#[test]
fn latency_wan_cap_divides_by_displays_and_keeps_ratio_on_restart() {
    let mut qos = wan_session();
    qos.new_display("second".to_owned());
    assert_eq!(qos.latest_quality(), Quality::Custom(1.0));
    assert_eq!(qos.ratio(), 1.0);
    // A display's encoder restart (remove, then new) does not raise the ratio meanwhile.
    qos.remove_display("second");
    assert_eq!(qos.ratio(), 1.0);
    qos.new_display("second".to_owned());
    assert_eq!(qos.ratio(), 1.0);
}

#[test]
fn latency_wan_presets_and_lan_viewers_are_not_capped() {
    let mut qos = super::smoke::session(30, Quality::Best);
    qos.new_display("first".to_owned());
    qos.user_wan(1, Some(WanCaps::default()));
    assert_eq!(qos.latest_quality(), Quality::Best);

    let mut lan = super::smoke::session(90, Quality::Custom(4.0));
    lan.new_display("first".to_owned());
    lan.new_display("second".to_owned());
    assert_eq!(lan.latest_quality(), Quality::Custom(4.0));
    assert_eq!(lan.highest_fps(), 90);
}

#[test]
fn latency_wan_viewer_leaving_lifts_the_cap() {
    let mut qos = wan_session();
    qos.users.insert(
        2,
        UserData {
            custom_fps: Some(90),
            quality: Some((1, Quality::Custom(4.0))),
            ..Default::default()
        },
    );
    assert_eq!(qos.latest_quality(), Quality::Custom(2.0));
    qos.on_connection_close(1);
    assert_eq!(qos.latest_quality(), Quality::Custom(4.0));
    assert_eq!(qos.ratio(), 4.0);
}

#[test]
fn latency_wan_caps_off_when_options_say_zero() {
    let caps = WanCaps {
        max_ratio: None,
        max_fps: None,
        max_kbps: None,
    };
    let mut qos = super::smoke::session(90, Quality::Custom(4.0));
    qos.new_display("first".to_owned());
    qos.user_wan(1, Some(caps));
    assert_eq!(qos.latest_quality(), Quality::Custom(4.0));
    assert_eq!(qos.highest_fps(), 90);
}

#[test]
fn latency_wan_join_never_raises_a_cut_ratio() {
    // A LAN viewer at custom 4.0 whose ratio the delay control has cut to 1.2.
    let mut qos = super::smoke::session(90, Quality::Custom(4.0));
    qos.new_display("first".to_owned());
    qos.ratio = 1.2;
    let epoch = qos.fast_epoch;
    // An internet viewer joins: the cap (2.0) is above the running ratio, so nothing changes.
    qos.users.insert(2, UserData::default());
    qos.user_wan(2, Some(WanCaps::default()));
    assert_eq!(qos.latest_quality(), Quality::Custom(2.0));
    assert_eq!(qos.ratio(), 1.2);
    assert_eq!(qos.fast_epoch, epoch);
}

#[test]
fn latency_wan_fps_cap_holds_for_a_viewer_the_primary_rule_does_not_count() {
    // A LAN primary viewer at 90 fps and an internet viewer the rule does not count.
    let mut qos = super::smoke::session(90, Quality::Custom(1.0));
    qos.new_display("first".to_owned());
    qos.users.insert(
        2,
        UserData {
            custom_fps: Some(90),
            ..Default::default()
        },
    );
    qos.user_wan(2, Some(WanCaps::default()));
    for (id, primary) in [(1, true), (2, false)] {
        let u = qos.users.get_mut(&id).unwrap();
        u.rule = true;
        u.policy.primary = primary;
    }
    assert!(!qos.users[&2].counts());
    assert_eq!(qos.highest_fps(), 60);
}
