//! b30 lane capabilities (B30-SPEC 2.2) and the viewer's own flag letters (B30-SPEC 1.1).
//!
//! - A viewer at `udp_video_version >= VIEWER_CAPS_VERSION` gets `UdpVideoOffer.caps`: the bits
//!   the host supports. On `KindReady` it echoes them in `UdpVideoControl.caps`, minus its veto
//!   (`udp-video-viewer-caps-off`). The host keeps that echo as the negotiated set.
//! - The active set is the negotiated set AND `caps_of_letters` of the current profile's flag
//!   letters; the host sends it in the lane `Profile` datagram.
//! - A b30 datagram type goes out only when its bit is in the echo; a missing bit means the
//!   b27 path.

/// `LoginRequest.udp_video_version` from which a viewer understands caps.
pub const VIEWER_CAPS_VERSION: u32 = 8;

/// `n`: single-retransmit NACK (types 8 and 12).
pub const CAP_NACK: u32 = 0x01;
/// `i`: input over the lane with TCP fallback (types 9 and 10).
pub const CAP_INPUT: u32 = 0x02;
/// `o`: per-frame lane timing, one-way delay as the ABR signal (type 11).
pub const CAP_TIMING: u32 = 0x04;
/// `u`: repair requests on the lane as well as TCP (type 13).
pub const CAP_REPAIR: u32 = 0x08;
/// `h`: hold the lane through outages.
pub const CAP_HOLD: u32 = 0x10;
/// `k`: radio keepalive pings every 20 ms.
pub const CAP_KEEPALIVE: u32 = 0x20;
/// Every bit defined so far.
pub const CAP_ALL: u32 = CAP_NACK | CAP_INPUT | CAP_TIMING | CAP_REPAIR | CAP_HOLD | CAP_KEEPALIVE;

/// The cap letters in their log order, with their bits.
const LETTERS: [(char, u32); 6] = [
    ('n', CAP_NACK),
    ('i', CAP_INPUT),
    ('o', CAP_TIMING),
    ('u', CAP_REPAIR),
    ('h', CAP_HOLD),
    ('k', CAP_KEEPALIVE),
];

/// The cap bits named by `s`: `n i o u h k` (either case). Every other character (other flag
/// letters, `-`, spaces) is ignored, so a whole flag string such as `"ahu"` gives its caps.
pub fn caps_of_letters(s: &str) -> u32 {
    s.chars()
        .filter_map(|c| {
            let c = c.to_ascii_lowercase();
            LETTERS.iter().find(|(l, _)| *l == c).map(|(_, bit)| *bit)
        })
        .fold(0, |acc, bit| acc | bit)
}

/// The letters of `caps` in `niouhk` order; unknown bits are left out.
pub fn letters_of_caps(caps: u32) -> String {
    LETTERS
        .iter()
        .filter(|(_, bit)| caps & bit != 0)
        .map(|(c, _)| *c)
        .collect()
}

/// Viewer LocalConfig: profile A's flag letters (unset: `VIEWER_FLAGS_DEFAULT`; `-`: none).
pub const OPTION_VIEWER_FLAGS: &str = "udp-video-viewer-flags";
/// Viewer LocalConfig: profile B's flag letters.
pub const OPTION_VIEWER_FLAGS_B: &str = "udp-video-viewer-flags-b";
/// Viewer LocalConfig: the A/B period in seconds, used only with a host that sends no `Profile`.
pub const OPTION_VIEWER_AB: &str = "udp-video-viewer-ab";
/// Viewer LocalConfig: cap letters (`n i o u h k`) removed from the READY echo.
pub const OPTION_VIEWER_CAPS_OFF: &str = "udp-video-viewer-caps-off";
/// What an unset `udp-video-viewer-flags` means.
pub const VIEWER_FLAGS_DEFAULT: &str = "p";

/// b30 viewer-only flags.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ViewerFlags {
    /// `p`: smooth playout for every internet session at 40 fps or more.
    pub playout_all: bool,
    /// `j`: playout tuning (cap 33 ms, 3 late frames to raise).
    pub playout_tune: bool,
    /// `k`: radio keepalive, ping every 20 ms.
    pub keepalive: bool,
}

impl ViewerFlags {
    /// `p`, `j`, `k` (either case); anything else, `-` included, is ignored. An empty string is
    /// no flags; the unset-means-default rule is `from_option`.
    pub fn parse(s: &str) -> Self {
        let mut f = Self::default();
        for c in s.chars() {
            match c.to_ascii_lowercase() {
                'p' => f.playout_all = true,
                'j' => f.playout_tune = true,
                'k' => f.keepalive = true,
                _ => {}
            }
        }
        f
    }

    /// An option value as read: empty (unset) is `VIEWER_FLAGS_DEFAULT`, `-` is none, anything
    /// else is `parse`d.
    pub fn from_option(v: &str) -> Self {
        let v = v.trim();
        if v.is_empty() {
            Self::parse(VIEWER_FLAGS_DEFAULT)
        } else {
            Self::parse(v)
        }
    }

    /// The letters set, in `pjk` order.
    pub fn letters(&self) -> String {
        [
            (self.playout_all, 'p'),
            (self.playout_tune, 'j'),
            (self.keepalive, 'k'),
        ]
        .iter()
        .filter(|(on, _)| *on)
        .map(|(_, c)| *c)
        .collect()
    }
}

#[cfg(test)]
mod b30_tests {
    use super::*;

    #[test]
    fn b30_proto_caps_of_letters() {
        assert_eq!(CAP_ALL, 0x3F);
        assert_eq!(caps_of_letters(""), 0);
        assert_eq!(caps_of_letters("-"), 0);
        assert_eq!(caps_of_letters("n"), CAP_NACK);
        assert_eq!(caps_of_letters("i"), CAP_INPUT);
        assert_eq!(caps_of_letters("o"), CAP_TIMING);
        assert_eq!(caps_of_letters("u"), CAP_REPAIR);
        assert_eq!(caps_of_letters("h"), CAP_HOLD);
        assert_eq!(caps_of_letters("k"), CAP_KEEPALIVE);
        assert_eq!(caps_of_letters("nioUHK"), CAP_ALL);
        // The host default "ahu": a has no cap.
        assert_eq!(caps_of_letters("ahu"), CAP_HOLD | CAP_REPAIR);
        // Host-only and viewer-only letters carry no cap; repeats are harmless.
        assert_eq!(caps_of_letters("fsclevdwrtpj"), 0);
        assert_eq!(caps_of_letters("nn n,k"), CAP_NACK | CAP_KEEPALIVE);
        for bits in 0..=CAP_ALL {
            assert_eq!(caps_of_letters(&letters_of_caps(bits)), bits);
        }
        assert_eq!(letters_of_caps(CAP_ALL), "niouhk");
        assert_eq!(letters_of_caps(0x40 | CAP_HOLD), "h");
    }

    #[test]
    fn b30_proto_viewer_flags_parse() {
        assert_eq!(ViewerFlags::parse(""), ViewerFlags::default());
        assert_eq!(ViewerFlags::parse("-"), ViewerFlags::default());
        let all = ViewerFlags {
            playout_all: true,
            playout_tune: true,
            keepalive: true,
        };
        assert_eq!(ViewerFlags::parse("kjp"), all);
        assert_eq!(ViewerFlags::parse("PJK"), all);
        assert_eq!(all.letters(), "pjk");
        assert_eq!(
            ViewerFlags::parse("j"),
            ViewerFlags {
                playout_tune: true,
                ..Default::default()
            }
        );
        // Host and cap letters other than k mean nothing here.
        assert_eq!(ViewerFlags::parse("ahunio"), ViewerFlags::default());
        assert_eq!(ViewerFlags::parse("ahunio").letters(), "");
        // Unset is the default `p`; `-` is none.
        assert_eq!(ViewerFlags::from_option("").letters(), "p");
        assert_eq!(ViewerFlags::from_option("  ").letters(), "p");
        assert_eq!(ViewerFlags::from_option("-").letters(), "");
        assert_eq!(ViewerFlags::from_option(" jk ").letters(), "jk");
        for s in ["", "p", "j", "k", "pj", "pk", "jk", "pjk"] {
            assert_eq!(ViewerFlags::parse(s).letters(), s);
        }
    }
}
