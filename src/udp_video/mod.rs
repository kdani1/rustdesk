//! UDP video lane. M19 first half: the parts that need no live session; M19 second half: the
//! shadow probe (negotiation over the session stream, sockets and threads on both ends, the
//! host's copy of every Nth frame, the viewer's pairing with the TCP copy). M20: live mode,
//! video frames over UDP with paced bursts, a send window, key frames on loss and a fallback
//! to TCP video in the same session. M21: Reed-Solomon FEC per frame. M22: loss repaired by
//! reference frame invalidation. M24: the same lane over the internet on direct sessions (own
//! punched socket per end, public ports from the rendezvous server, WAN datagram sizes, no
//! DSCP). See docs/UDP-VIDEO.md.
//!
//! - `packet`: wire format (frame id, fragment index/count, FEC block fields and parity
//!   datagrams, epoch, flags).
//! - `crypto`: per-direction keys derived from the lane secret, seq nonces, replay window.
//! - `fragment`: fragmentation to MTU-safe sizes and reassembly with timeouts, a loss gate and
//!   loss statistics; parity shards rebuild lost fragments at once (M21).
//! - `fec`: Reed-Solomon erasure code over GF(256) (in-tree, SIMD on x86-64) and the frame's
//!   block layout (M21).
//! - `pacing`: token-bucket pacing, the target rate and a high-resolution waiter (live mode).
//! - `lane`: sender and receiver ends without sockets.
//! - `net`: LAN and internet address gates, socket setup, the NAT query, lane clock.
//! - `host`: offer gate, `UdpVideoHost` (socket, receive and sender threads), `VideoTap`.
//! - `viewer`: offer check, `UdpVideoClient` (socket, receive thread), `ViewerLane`.
//! - `shadow`: UDP/TCP pairing and window statistics.
//! - `rfi`: reference frame invalidation requests and recovery frames between the connections
//!   and the capture loops (M22).
//! - `gdr`: intra-refresh waves instead of key frames (b23): per-lane routing and the budget.
//! - `caps`: b30 lane capability bits and the viewer's flag letters (B30-SPEC 2.2).
//! - `retx`: b30 host retransmit ring for NACK; `nack`: b30 viewer NACK scheduling; `input`:
//!   b30 viewer input over the lane (stubs until their areas fill them in).
//!
//! Platform-neutral code; only socket options are Windows-specific. Hosts offer and viewers
//! advertise only on Windows, so other platforms compile it and never use it.

// Parts of these are staged for M21-M24 (WAN path classes, FEC fields, accessors); the shadow
// probe and the live lane use the rest.
#[allow(dead_code)]
pub mod caps;
#[allow(dead_code)]
pub mod crypto;
pub mod fec;
#[allow(dead_code)]
pub mod fragment;
pub mod gdr;
pub mod host;
#[allow(dead_code)]
pub mod input;
#[allow(dead_code)]
pub mod lane;
#[allow(dead_code)]
pub mod nack;
pub mod net;
#[allow(dead_code)]
pub mod netem;
#[allow(dead_code)]
pub mod opt;
#[allow(dead_code)]
pub mod pacing;
#[allow(dead_code)]
pub mod packet;
#[allow(dead_code)]
pub mod retx;
pub mod rfi;
pub mod shadow;
/// Tier R viewer netem shim (harness only; off unless `agent::view` installs it).
pub mod shim;
#[cfg(feature = "lane-sim")]
pub mod sim;
#[allow(dead_code)]
pub mod trace;
pub mod viewer;
