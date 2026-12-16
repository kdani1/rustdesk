//! Wire format of one UDP video datagram (version 1). See docs/UDP-VIDEO.md.
//!
//! ```text
//! outer, in the clear (10 B):   magic u8 | version u8 | seq u64 LE
//! sealed (16 B tag + inner):    tag[16] | inner (encrypted)
//! inner:                        type u8 | type-specific fields, little-endian
//! ```
//!
//! The seq is the nonce, so it is authenticated even though it travels in the clear; magic and
//! version only select how the rest is read, and the version is also bound into the key
//! derivation (`crypto::KDF_CONTEXT`), so a datagram of another version cannot open.

use std::fmt;

/// First byte of every datagram. Arbitrary, chosen to differ from a STUN header (0x00/0x01), a
/// DTLS record (20..=63) and the `punch_udp` probe bytes, so a stray packet on the same socket
/// is dropped before any crypto work.
pub const MAGIC: u8 = 0xD7;
pub const VERSION: u8 = 1;
/// magic + version + seq.
pub const OUTER_LEN: usize = 10;
/// Poly1305 tag of the secretbox (XSalsa20-Poly1305).
pub const TAG_LEN: usize = 16;
/// type + VideoHeader fields.
pub const VIDEO_HEADER_LEN: usize = 22;
/// Bytes a video datagram adds around its fragment payload.
pub const VIDEO_OVERHEAD: usize = OUTER_LEN + TAG_LEN + VIDEO_HEADER_LEN;

/// `VideoHeader::flags`: the frame is a keyframe (IDR).
pub const FLAG_KEY: u8 = 0x01;
/// The frame references only frames the viewer is known to have (RFI recovery, M22).
pub const FLAG_RECOVERY_POINT: u8 = 0x02;
/// Shadow copy (M19): the same frame also went over TCP; measure, never decode.
pub const FLAG_SHADOW: u8 = 0x04;
/// b23 GDR: the first frame of an intra-refresh wave that covers this viewer's loss: an entry
/// point for its running decoder, shown again from `FLAG_GDR_CLEAN` on.
pub const FLAG_GDR_START: u8 = 0x08;
/// b23 GDR: the clean frame of that wave (every area refreshed since `FLAG_GDR_START`).
pub const FLAG_GDR_CLEAN: u8 = 0x10;

/// Datagram size budgets. The numbers are whole UDP payloads, so the IP packet is the budget
/// plus 8 (UDP) and 20 or 40 (IP) bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PathClass {
    /// 1400 + 8 + 40 = 1448 <= 1500 even over IPv6; no PPPoE or VPN on a home LAN.
    Lan,
    /// Internet over IPv4: 1024, Moonlight's conservative value (tunnels, PPPoE, mobile).
    WanV4,
    /// Internet over IPv6: 1184 (1232 minimum-MTU-safe minus headers), Moonlight's value.
    WanV6,
}

impl PathClass {
    pub fn max_datagram(self) -> usize {
        match self {
            Self::Lan => 1400,
            Self::WanV4 => 1024,
            Self::WanV6 => 1184,
        }
    }

    /// The `path=` field of the lane log lines.
    pub fn label(self) -> &'static str {
        match self {
            Self::Lan => "lan",
            Self::WanV4 => "wan4",
            Self::WanV6 => "wan6",
        }
    }

    /// Fragment payload per video datagram.
    pub fn max_fragment_payload(self) -> usize {
        self.max_datagram() - VIDEO_OVERHEAD
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum PacketType {
    /// Viewer -> host, first datagram on the lane: opens the viewer's firewall/NAT state and
    /// tells the host where to send. Carries the lane id from the (TCP) offer.
    Hello = 1,
    HelloAck = 2,
    Video = 3,
    /// A Reed-Solomon parity shard of a frame (M21): `VideoHeader` fields as for `Video`, with
    /// `frag_index` the parity index within its block and `frag_count` the frame's data
    /// fragments. Sent only on a lane whose offer had `fec_percent` > 0.
    Fec = 4,
    Ping = 5,
    Pong = 6,
    /// Viewer -> host, live mode (M20): how far a display's frames are settled, and the
    /// timing of its last complete frame.
    Ack = 7,
    // b30 types (B30-SPEC 2.3). Each is sent only when its capability bit (`caps::CAP_*`) is in
    // the READY echo; types 1-7 above are unchanged.
    /// b30, viewer -> host (`CAP_NACK`): missing data fragments of one frame.
    Nack = 8,
    /// b30, viewer -> host (`CAP_INPUT`): input events (serialized protobuf `Message`s).
    Input = 9,
    /// b30, host -> viewer (`CAP_INPUT`): lane input applied up to a seq.
    InputAck = 10,
    /// b30, viewer -> host (`CAP_TIMING`): lane timing of one completed frame.
    FrameTiming = 11,
    /// b30, host -> viewer (`CAP_NACK`): a retransmitted data fragment, laid out as `Video`
    /// (the original `VideoHeader` and payload) under a new seq.
    VideoRetx = 12,
    /// b30, viewer -> host (`CAP_REPAIR`): a key frame or RFI request on the lane.
    Repair = 13,
    /// b30, host -> viewer (any cap negotiated): the A/B profile and the active cap set.
    Profile = 14,
}

impl PacketType {
    fn from_u8(v: u8) -> Option<Self> {
        Some(match v {
            1 => Self::Hello,
            2 => Self::HelloAck,
            3 => Self::Video,
            4 => Self::Fec,
            5 => Self::Ping,
            6 => Self::Pong,
            7 => Self::Ack,
            8 => Self::Nack,
            9 => Self::Input,
            10 => Self::InputAck,
            11 => Self::FrameTiming,
            12 => Self::VideoRetx,
            13 => Self::Repair,
            14 => Self::Profile,
            _ => return None,
        })
    }
}

/// Per-fragment header of a video frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct VideoHeader {
    /// Per display, +1 per encoded frame; compared with wrapping arithmetic.
    pub frame_id: u32,
    pub display: u8,
    /// Bumped by the host on every SwitchDisplay or video-service restart, so the viewer can
    /// hold frames that belong to a display change it has not read on TCP yet (M20).
    pub epoch: u8,
    /// FLAG_*.
    pub flags: u8,
    pub frag_index: u16,
    pub frag_count: u16,
    /// FEC (M21): `(block count << 4) | block index` of the Reed-Solomon block this shard
    /// belongs to (`fec::block_byte`); 0 = the frame has no FEC.
    pub fec_block: u8,
    /// FEC (M21): parity shards of this block; 0 without FEC.
    pub fec_parity: u8,
    /// Bytes of the whole frame (the serialized protobuf Message).
    pub frame_len: u32,
    /// Host monotonic microseconds (mod 2^32) when the frame was handed to the sender, for
    /// one-way-delay variation and the `udp_ahead` measurement.
    pub send_us: u32,
}

/// Viewer -> host, live mode: the state of one display's reassembly.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Ack {
    pub display: u8,
    /// Every frame up to this id (wrapping) was delivered, dropped behind a loss, or declared
    /// lost. Only valid with `has_settled`.
    pub settled: u32,
    pub has_settled: bool,
    /// `send_us` of the last complete frame (0 with `hold_us` u32::MAX: none yet).
    pub echo_send_us: u32,
    /// Viewer time from that frame's first fragment to this ack, so the host can take it out of
    /// its round trip.
    pub hold_us: u32,
    /// Frames of this display declared lost since the lane started (wrapping).
    pub lost_total: u32,
}

/// `Ack::hold_us` when no frame completed yet.
pub const ACK_NO_FRAME: u32 = u32::MAX;

/// A vector of at most `N` items stored inline: the subset of `arrayvec::ArrayVec` the lane
/// uses (that crate is not a direct dependency). Reads go through `Deref<Target = [T]>`
/// (`iter`, `len`, indexing); `push` and `collect` panic beyond `N`, as in arrayvec.
#[derive(Clone, Copy)]
pub struct ArrayVec<T: Copy + Default, const N: usize> {
    len: usize,
    items: [T; N],
}

impl<T: Copy + Default, const N: usize> ArrayVec<T, N> {
    pub fn new() -> Self {
        Self {
            len: 0,
            items: [T::default(); N],
        }
    }

    pub fn capacity(&self) -> usize {
        N
    }

    pub fn is_full(&self) -> bool {
        self.len == N
    }

    /// Panics when full.
    pub fn push(&mut self, item: T) {
        if self.try_push(item).is_err() {
            panic!("ArrayVec::push: capacity {N} exceeded");
        }
    }

    /// Gives the item back when full.
    pub fn try_push(&mut self, item: T) -> Result<(), T> {
        if self.len == N {
            return Err(item);
        }
        self.items[self.len] = item;
        self.len += 1;
        Ok(())
    }

    pub fn pop(&mut self) -> Option<T> {
        if self.len == 0 {
            return None;
        }
        self.len -= 1;
        Some(self.items[self.len])
    }

    pub fn clear(&mut self) {
        self.len = 0;
    }

    pub fn as_slice(&self) -> &[T] {
        &self.items[..self.len]
    }

    pub fn as_mut_slice(&mut self) -> &mut [T] {
        &mut self.items[..self.len]
    }
}

impl<T: Copy + Default, const N: usize> Default for ArrayVec<T, N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T: Copy + Default, const N: usize> std::ops::Deref for ArrayVec<T, N> {
    type Target = [T];
    fn deref(&self) -> &[T] {
        self.as_slice()
    }
}

impl<T: Copy + Default, const N: usize> std::ops::DerefMut for ArrayVec<T, N> {
    fn deref_mut(&mut self) -> &mut [T] {
        self.as_mut_slice()
    }
}

impl<T: Copy + Default + PartialEq, const N: usize> PartialEq for ArrayVec<T, N> {
    fn eq(&self, other: &Self) -> bool {
        self.as_slice() == other.as_slice()
    }
}

impl<T: Copy + Default + Eq, const N: usize> Eq for ArrayVec<T, N> {}

impl<T: Copy + Default + fmt::Debug, const N: usize> fmt::Debug for ArrayVec<T, N> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(self.as_slice()).finish()
    }
}

impl<T: Copy + Default, const N: usize> FromIterator<T> for ArrayVec<T, N> {
    /// Panics when the iterator yields more than `N` items.
    fn from_iter<I: IntoIterator<Item = T>>(iter: I) -> Self {
        let mut v = Self::new();
        for item in iter {
            v.push(item);
        }
        v
    }
}

impl<'a, T: Copy + Default, const N: usize> IntoIterator for &'a ArrayVec<T, N> {
    type Item = &'a T;
    type IntoIter = std::slice::Iter<'a, T>;
    fn into_iter(self) -> Self::IntoIter {
        self.as_slice().iter()
    }
}

impl<T: Copy + Default, const N: usize> TryFrom<&[T]> for ArrayVec<T, N> {
    type Error = ();
    fn try_from(s: &[T]) -> Result<Self, ()> {
        if s.len() > N {
            return Err(());
        }
        let mut v = Self::new();
        v.items[..s.len()].copy_from_slice(s);
        v.len = s.len();
        Ok(v)
    }
}

/// `Nack::ranges` holds at most this many ranges.
pub const NACK_MAX_RANGES: usize = 8;

/// b30 type 8, viewer -> host: the data fragments of one frame the viewer is missing.
/// Wire: `display u8, frame_id u32, frag_count u16, n u8, n x (start u16, len u16)`.
///
/// Strict form (enforced by `decode_inner`): `frag_count` 0 asks for the whole frame and then
/// carries no ranges; otherwise it is the frame's data fragment count (`VideoHeader::frag_count`)
/// and there are 1 to 8 ranges, each of `len >= 1` inside `0..frag_count`.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct Nack {
    pub display: u8,
    pub frame_id: u32,
    /// 0: the whole frame (no ranges).
    pub frag_count: u16,
    /// `(start, len)` in data fragment indices.
    pub ranges: ArrayVec<(u16, u16), NACK_MAX_RANGES>,
}

impl Nack {
    /// The strict form described on the type.
    pub fn is_valid(&self) -> bool {
        if self.frag_count == 0 {
            return self.ranges.is_empty();
        }
        !self.ranges.is_empty()
            && self
                .ranges
                .iter()
                .all(|&(start, len)| len > 0 && start as u32 + len as u32 <= self.frag_count as u32)
    }
}

/// Inner bytes of an `Input` datagram before its events: type, first_seq, send_us, count.
pub const INPUT_HEADER_LEN: usize = 10;
/// Inner bytes each `Input` event adds besides its own bytes (the u16 length).
pub const INPUT_EVENT_OVERHEAD: usize = 2;
/// Events per `Input` datagram at most (`count` is a u8).
pub const INPUT_MAX_EVENTS: usize = u8::MAX as usize;

/// Inner length of an `Input` datagram carrying `events` (for sizing against
/// `PathClass::max_datagram() - OUTER_LEN - TAG_LEN`).
pub fn input_inner_len<E: AsRef<[u8]>>(events: &[E]) -> usize {
    INPUT_HEADER_LEN
        + events
            .iter()
            .map(|e| INPUT_EVENT_OVERHEAD + e.as_ref().len())
            .sum::<usize>()
}

/// b30 type 10, host -> viewer: lane input applied up to (not including) `next_seq`.
/// Wire: `next_seq u32, echo_us u32, hold_us u32`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct InputAck {
    pub next_seq: u32,
    /// `send_us` of the `Input` datagram this answers.
    pub echo_us: u32,
    /// Host time between receiving that datagram and sending this ack.
    pub hold_us: u32,
}

/// `FrameTiming::flags`: FEC rebuilt part of the frame.
pub const TIMING_FEC_USED: u8 = 0x01;
/// `FrameTiming::flags`: a retransmission (type 12) completed the frame.
pub const TIMING_RETX_USED: u8 = 0x02;
const TIMING_FLAGS_KNOWN: u8 = TIMING_FEC_USED | TIMING_RETX_USED;

/// b30 type 11, viewer -> host: lane timing of one completed frame.
/// Wire: `display u8, frame_id u32, send_us u32, first_rx_us u32, asm_us u32, rx_bytes u32,
/// flags u8`. Unknown flag bits are refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct FrameTiming {
    pub display: u8,
    pub frame_id: u32,
    /// The frame's `VideoHeader::send_us` (host clock).
    pub send_us: u32,
    /// Viewer lane clock (mod 2^32) when the first fragment arrived.
    pub first_rx_us: u32,
    /// First fragment to assembled, microseconds.
    pub asm_us: u32,
    pub rx_bytes: u32,
    /// `TIMING_*`.
    pub flags: u8,
}

/// `Repair::kind`: a key frame.
pub const REPAIR_KEY: u8 = 0;
/// `Repair::kind`: reference frame invalidation.
pub const REPAIR_RFI: u8 = 1;

/// b30 type 13, viewer -> host: a repair request on the lane (also sent on TCP; the host
/// deduplicates by `req_id`). Wire: `display u8, req_id u32, kind u8, first_frame u32,
/// last_frame u32`. `kind` other than 0 or 1 is refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Repair {
    pub display: u8,
    pub req_id: u32,
    /// `REPAIR_KEY` or `REPAIR_RFI`.
    pub kind: u8,
    /// Lost lane frame ids, inclusive, wrapping.
    pub first_frame: u32,
    pub last_frame: u32,
}

/// `Profile::prof`: profile A.
pub const PROFILE_A: u8 = 0;
/// `Profile::prof`: profile B.
pub const PROFILE_B: u8 = 1;

/// b30 type 14, host -> viewer: the host's A/B profile and the active cap set (negotiated AND
/// the profile's letters). Wire: `prof u8, active u32, flags u32`. `prof` other than 0 or 1
/// is refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Profile {
    /// `PROFILE_A` or `PROFILE_B`.
    pub prof: u8,
    /// `caps::CAP_*` bits active now.
    pub active: u32,
    /// The host's flag letters as a bitset, for logs only.
    pub flags: u32,
}

/// The decrypted inner part of a datagram.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Inner<'a> {
    Hello { lane_id: u64 },
    HelloAck { lane_id: u64 },
    Video(VideoHeader, &'a [u8]),
    /// A parity shard (M21); the header as for `Video`, see `PacketType::Fec`.
    Fec(VideoHeader, &'a [u8]),
    Ping { id: u32, send_us: u32 },
    Pong { id: u32, echo_us: u32 },
    Ack(Ack),
    /// b30 type 8.
    Nack(Nack),
    /// b30 type 9: events `first_seq`, `first_seq + 1`, ... (1 to 255, each 1 to 65535 bytes).
    Input {
        first_seq: u32,
        send_us: u32,
        events: Vec<Vec<u8>>,
    },
    /// b30 type 10.
    InputAck(InputAck),
    /// b30 type 11.
    FrameTiming(FrameTiming),
    /// b30 type 12: checked as `Video` (frag_index < frag_count).
    VideoRetx {
        header: VideoHeader,
        payload: &'a [u8],
    },
    /// b30 type 13.
    Repair(Repair),
    /// b30 type 14.
    Profile(Profile),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PacketError {
    TooShort,
    BadMagic,
    BadVersion(u8),
    UnknownType(u8),
    /// Fields that cannot be valid: frag_index >= frag_count, frag_count 0, trailing bytes, a
    /// parity shard without FEC fields or with frag_index >= fec_parity; b30: a `Nack` not in
    /// its strict form (`Nack::is_valid`, more than 8 ranges), an `Input` with no event or an
    /// empty one, unknown `FrameTiming` flags, a `Repair` kind or `Profile` prof out of range.
    BadHeader,
}

impl fmt::Display for PacketError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}", self)
    }
}

impl std::error::Error for PacketError {}

/// Writes the clear outer header.
pub fn write_outer(seq: u64, out: &mut Vec<u8>) {
    out.push(MAGIC);
    out.push(VERSION);
    out.extend_from_slice(&seq.to_le_bytes());
}

/// Reads the clear outer header: the seq, and the sealed rest (tag + ciphertext).
pub fn read_outer(datagram: &[u8]) -> Result<(u64, &[u8]), PacketError> {
    if datagram.len() < OUTER_LEN + TAG_LEN + 1 {
        return Err(PacketError::TooShort);
    }
    if datagram[0] != MAGIC {
        return Err(PacketError::BadMagic);
    }
    if datagram[1] != VERSION {
        return Err(PacketError::BadVersion(datagram[1]));
    }
    let mut seq = [0u8; 8];
    seq.copy_from_slice(&datagram[2..10]);
    Ok((u64::from_le_bytes(seq), &datagram[OUTER_LEN..]))
}

/// The type byte and `VideoHeader` fields of a `Video`, `Fec` or `VideoRetx` datagram.
fn put_video_header(t: PacketType, h: &VideoHeader, out: &mut Vec<u8>) {
    out.push(t as u8);
    out.extend_from_slice(&h.frame_id.to_le_bytes());
    out.push(h.display);
    out.push(h.epoch);
    out.push(h.flags);
    out.extend_from_slice(&h.frag_index.to_le_bytes());
    out.extend_from_slice(&h.frag_count.to_le_bytes());
    out.push(h.fec_block);
    out.push(h.fec_parity);
    out.extend_from_slice(&h.frame_len.to_le_bytes());
    out.extend_from_slice(&h.send_us.to_le_bytes());
}

/// Appends the inner (plaintext) encoding of `inner` to `out`.
///
/// b30 types are written as given; a value outside its strict form (see `decode_inner`) is a
/// caller bug and is refused by the receiver. `Input` writes at most `INPUT_MAX_EVENTS` events
/// and debug-asserts that each fits a u16 length.
pub fn encode_inner(inner: &Inner, out: &mut Vec<u8>) {
    match inner {
        Inner::Hello { lane_id } => {
            out.push(PacketType::Hello as u8);
            out.extend_from_slice(&lane_id.to_le_bytes());
        }
        Inner::HelloAck { lane_id } => {
            out.push(PacketType::HelloAck as u8);
            out.extend_from_slice(&lane_id.to_le_bytes());
        }
        Inner::Video(h, payload) | Inner::Fec(h, payload) => {
            let t = if matches!(inner, Inner::Fec(..)) {
                PacketType::Fec
            } else {
                PacketType::Video
            };
            put_video_header(t, h, out);
            out.extend_from_slice(payload);
        }
        Inner::VideoRetx { header, payload } => {
            put_video_header(PacketType::VideoRetx, header, out);
            out.extend_from_slice(payload);
        }
        Inner::Nack(n) => {
            debug_assert!(n.is_valid(), "{n:?}");
            out.push(PacketType::Nack as u8);
            out.push(n.display);
            out.extend_from_slice(&n.frame_id.to_le_bytes());
            out.extend_from_slice(&n.frag_count.to_le_bytes());
            out.push(n.ranges.len() as u8);
            for &(start, len) in n.ranges.iter() {
                out.extend_from_slice(&start.to_le_bytes());
                out.extend_from_slice(&len.to_le_bytes());
            }
        }
        Inner::Input {
            first_seq,
            send_us,
            events,
        } => {
            let count = events.len().min(INPUT_MAX_EVENTS);
            debug_assert!(count == events.len(), "{} input events", events.len());
            out.push(PacketType::Input as u8);
            out.extend_from_slice(&first_seq.to_le_bytes());
            out.extend_from_slice(&send_us.to_le_bytes());
            out.push(count as u8);
            for e in &events[..count] {
                debug_assert!(!e.is_empty() && e.len() <= u16::MAX as usize);
                out.extend_from_slice(&(e.len() as u16).to_le_bytes());
                out.extend_from_slice(e);
            }
        }
        Inner::InputAck(a) => {
            out.push(PacketType::InputAck as u8);
            out.extend_from_slice(&a.next_seq.to_le_bytes());
            out.extend_from_slice(&a.echo_us.to_le_bytes());
            out.extend_from_slice(&a.hold_us.to_le_bytes());
        }
        Inner::FrameTiming(t) => {
            out.push(PacketType::FrameTiming as u8);
            out.push(t.display);
            out.extend_from_slice(&t.frame_id.to_le_bytes());
            out.extend_from_slice(&t.send_us.to_le_bytes());
            out.extend_from_slice(&t.first_rx_us.to_le_bytes());
            out.extend_from_slice(&t.asm_us.to_le_bytes());
            out.extend_from_slice(&t.rx_bytes.to_le_bytes());
            out.push(t.flags);
        }
        Inner::Repair(r) => {
            out.push(PacketType::Repair as u8);
            out.push(r.display);
            out.extend_from_slice(&r.req_id.to_le_bytes());
            out.push(r.kind);
            out.extend_from_slice(&r.first_frame.to_le_bytes());
            out.extend_from_slice(&r.last_frame.to_le_bytes());
        }
        Inner::Profile(p) => {
            out.push(PacketType::Profile as u8);
            out.push(p.prof);
            out.extend_from_slice(&p.active.to_le_bytes());
            out.extend_from_slice(&p.flags.to_le_bytes());
        }
        Inner::Ping { id, send_us } => {
            out.push(PacketType::Ping as u8);
            out.extend_from_slice(&id.to_le_bytes());
            out.extend_from_slice(&send_us.to_le_bytes());
        }
        Inner::Pong { id, echo_us } => {
            out.push(PacketType::Pong as u8);
            out.extend_from_slice(&id.to_le_bytes());
            out.extend_from_slice(&echo_us.to_le_bytes());
        }
        Inner::Ack(a) => {
            out.push(PacketType::Ack as u8);
            out.push(a.display);
            out.push(a.has_settled as u8);
            out.extend_from_slice(&a.settled.to_le_bytes());
            out.extend_from_slice(&a.echo_send_us.to_le_bytes());
            out.extend_from_slice(&a.hold_us.to_le_bytes());
            out.extend_from_slice(&a.lost_total.to_le_bytes());
        }
    }
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], PacketError> {
        if self.0.len() < n {
            return Err(PacketError::TooShort);
        }
        let (head, rest) = self.0.split_at(n);
        self.0 = rest;
        Ok(head)
    }
    fn u8(&mut self) -> Result<u8, PacketError> {
        Ok(self.take(1)?[0])
    }
    fn u16(&mut self) -> Result<u16, PacketError> {
        let b = self.take(2)?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    }
    fn u32(&mut self) -> Result<u32, PacketError> {
        let b = self.take(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }
    fn u64(&mut self) -> Result<u64, PacketError> {
        let mut a = [0u8; 8];
        a.copy_from_slice(self.take(8)?);
        Ok(u64::from_le_bytes(a))
    }
    fn end(&self) -> Result<(), PacketError> {
        if self.0.is_empty() {
            Ok(())
        } else {
            Err(PacketError::BadHeader)
        }
    }
}

/// Parses a decrypted inner part.
pub fn decode_inner(bytes: &[u8]) -> Result<Inner<'_>, PacketError> {
    let mut r = Reader(bytes);
    let t = r.u8()?;
    let t = PacketType::from_u8(t).ok_or(PacketError::UnknownType(t))?;
    let inner = match t {
        PacketType::Hello | PacketType::HelloAck => {
            let lane_id = r.u64()?;
            r.end()?;
            if t == PacketType::Hello {
                Inner::Hello { lane_id }
            } else {
                Inner::HelloAck { lane_id }
            }
        }
        PacketType::Video | PacketType::Fec | PacketType::VideoRetx => {
            let h = VideoHeader {
                frame_id: r.u32()?,
                display: r.u8()?,
                epoch: r.u8()?,
                flags: r.u8()?,
                frag_index: r.u16()?,
                frag_count: r.u16()?,
                fec_block: r.u8()?,
                fec_parity: r.u8()?,
                frame_len: r.u32()?,
                send_us: r.u32()?,
            };
            if t == PacketType::Fec {
                if h.frag_count == 0 || h.fec_block == 0 || h.frag_index >= h.fec_parity as u16 {
                    return Err(PacketError::BadHeader);
                }
                Inner::Fec(h, r.0)
            } else {
                if h.frag_count == 0 || h.frag_index >= h.frag_count {
                    return Err(PacketError::BadHeader);
                }
                if t == PacketType::VideoRetx {
                    Inner::VideoRetx {
                        header: h,
                        payload: r.0,
                    }
                } else {
                    Inner::Video(h, r.0)
                }
            }
        }
        PacketType::Nack => {
            let display = r.u8()?;
            let frame_id = r.u32()?;
            let frag_count = r.u16()?;
            let n = r.u8()? as usize;
            if n > NACK_MAX_RANGES {
                return Err(PacketError::BadHeader);
            }
            let mut ranges = ArrayVec::new();
            for _ in 0..n {
                ranges.push((r.u16()?, r.u16()?));
            }
            r.end()?;
            let nack = Nack {
                display,
                frame_id,
                frag_count,
                ranges,
            };
            if !nack.is_valid() {
                return Err(PacketError::BadHeader);
            }
            Inner::Nack(nack)
        }
        PacketType::Input => {
            let first_seq = r.u32()?;
            let send_us = r.u32()?;
            let count = r.u8()?;
            if count == 0 {
                return Err(PacketError::BadHeader);
            }
            let mut events = Vec::with_capacity(count as usize);
            for _ in 0..count {
                let len = r.u16()? as usize;
                if len == 0 {
                    return Err(PacketError::BadHeader);
                }
                events.push(r.take(len)?.to_vec());
            }
            r.end()?;
            Inner::Input {
                first_seq,
                send_us,
                events,
            }
        }
        PacketType::InputAck => {
            let a = InputAck {
                next_seq: r.u32()?,
                echo_us: r.u32()?,
                hold_us: r.u32()?,
            };
            r.end()?;
            Inner::InputAck(a)
        }
        PacketType::FrameTiming => {
            let t = FrameTiming {
                display: r.u8()?,
                frame_id: r.u32()?,
                send_us: r.u32()?,
                first_rx_us: r.u32()?,
                asm_us: r.u32()?,
                rx_bytes: r.u32()?,
                flags: r.u8()?,
            };
            r.end()?;
            if t.flags & !TIMING_FLAGS_KNOWN != 0 {
                return Err(PacketError::BadHeader);
            }
            Inner::FrameTiming(t)
        }
        PacketType::Repair => {
            let rep = Repair {
                display: r.u8()?,
                req_id: r.u32()?,
                kind: r.u8()?,
                first_frame: r.u32()?,
                last_frame: r.u32()?,
            };
            r.end()?;
            if rep.kind > REPAIR_RFI {
                return Err(PacketError::BadHeader);
            }
            Inner::Repair(rep)
        }
        PacketType::Profile => {
            let p = Profile {
                prof: r.u8()?,
                active: r.u32()?,
                flags: r.u32()?,
            };
            r.end()?;
            if p.prof > PROFILE_B {
                return Err(PacketError::BadHeader);
            }
            Inner::Profile(p)
        }
        PacketType::Ping | PacketType::Pong => {
            let id = r.u32()?;
            let us = r.u32()?;
            r.end()?;
            if t == PacketType::Ping {
                Inner::Ping { id, send_us: us }
            } else {
                Inner::Pong { id, echo_us: us }
            }
        }
        PacketType::Ack => {
            let display = r.u8()?;
            let has_settled = match r.u8()? {
                0 => false,
                1 => true,
                _ => return Err(PacketError::BadHeader),
            };
            let a = Ack {
                display,
                has_settled,
                settled: r.u32()?,
                echo_send_us: r.u32()?,
                hold_us: r.u32()?,
                lost_total: r.u32()?,
            };
            r.end()?;
            Inner::Ack(a)
        }
    };
    Ok(inner)
}

#[cfg(test)]
mod latency_tests {
    use super::*;

    #[test]
    fn video_header_round_trip_and_size() {
        let h = VideoHeader {
            frame_id: 0xDEAD_BEEF,
            display: 2,
            epoch: 7,
            flags: FLAG_KEY | FLAG_SHADOW,
            frag_index: 3,
            frag_count: 9,
            fec_block: 0x21,
            fec_parity: 4,
            frame_len: 123_456,
            send_us: 42,
        };
        let payload = [1u8, 2, 3, 4, 5];
        let mut out = Vec::new();
        encode_inner(&Inner::Video(h, &payload), &mut out);
        assert_eq!(out.len(), VIDEO_HEADER_LEN + payload.len());
        assert_eq!(decode_inner(&out).unwrap(), Inner::Video(h, &payload[..]));
        // The same header as a parity shard (index 3 of 4 in block 1 of 2).
        let mut out = Vec::new();
        encode_inner(&Inner::Fec(h, &payload), &mut out);
        assert_eq!(out[0], PacketType::Fec as u8);
        assert_eq!(decode_inner(&out).unwrap(), Inner::Fec(h, &payload[..]));
    }

    #[test]
    fn control_round_trip() {
        for inner in [
            Inner::Hello { lane_id: 77 },
            Inner::HelloAck { lane_id: u64::MAX },
            Inner::Ping { id: 1, send_us: 2 },
            Inner::Pong { id: 3, echo_us: 4 },
            Inner::Ack(Ack {
                display: 1,
                settled: 0xFFFF_FFFE,
                has_settled: true,
                echo_send_us: 5,
                hold_us: ACK_NO_FRAME,
                lost_total: 6,
            }),
        ] {
            let mut out = Vec::new();
            encode_inner(&inner, &mut out);
            assert_eq!(decode_inner(&out).unwrap(), inner);
        }
    }

    #[test]
    fn rejects_malformed() {
        assert_eq!(decode_inner(&[]), Err(PacketError::TooShort));
        assert_eq!(decode_inner(&[99]), Err(PacketError::UnknownType(99)));
        assert_eq!(
            decode_inner(&[PacketType::Fec as u8]),
            Err(PacketError::TooShort)
        );
        // Parity without FEC fields, or with an index beyond the block's parity count.
        for (fec_block, fec_parity, frag_index) in [(0u8, 2u8, 0u16), (0x10, 2, 2), (0x10, 0, 0)] {
            let h = VideoHeader {
                frag_count: 3,
                fec_block,
                fec_parity,
                frag_index,
                ..Default::default()
            };
            let mut out = Vec::new();
            encode_inner(&Inner::Fec(h, &[1, 2]), &mut out);
            assert_eq!(decode_inner(&out), Err(PacketError::BadHeader));
        }
        // Trailing byte after a Hello.
        let mut out = Vec::new();
        encode_inner(&Inner::Hello { lane_id: 1 }, &mut out);
        out.push(0);
        assert_eq!(decode_inner(&out), Err(PacketError::BadHeader));
        // frag_index == frag_count.
        let h = VideoHeader {
            frag_index: 2,
            frag_count: 2,
            ..Default::default()
        };
        let mut out = Vec::new();
        encode_inner(&Inner::Video(h, &[]), &mut out);
        assert_eq!(decode_inner(&out), Err(PacketError::BadHeader));
        // Truncated video header.
        let h = VideoHeader {
            frag_count: 1,
            ..Default::default()
        };
        let mut out = Vec::new();
        encode_inner(&Inner::Video(h, &[]), &mut out);
        assert_eq!(
            decode_inner(&out[..VIDEO_HEADER_LEN - 1]),
            Err(PacketError::TooShort)
        );
    }

    #[test]
    fn outer_header() {
        let mut out = Vec::new();
        write_outer(0x0102_0304_0506_0708, &mut out);
        assert_eq!(out.len(), OUTER_LEN);
        out.extend_from_slice(&[0u8; TAG_LEN + 1]);
        let (seq, rest) = read_outer(&out).unwrap();
        assert_eq!(seq, 0x0102_0304_0506_0708);
        assert_eq!(rest.len(), TAG_LEN + 1);
        out[0] = 0;
        assert_eq!(read_outer(&out), Err(PacketError::BadMagic));
        out[0] = MAGIC;
        out[1] = 9;
        assert_eq!(read_outer(&out), Err(PacketError::BadVersion(9)));
        assert_eq!(read_outer(&out[..OUTER_LEN]), Err(PacketError::TooShort));
    }

    #[test]
    fn budgets_fit_the_mtu() {
        assert_eq!(PathClass::Lan.max_fragment_payload(), 1400 - 48);
        for p in [PathClass::Lan, PathClass::WanV4, PathClass::WanV6] {
            assert_eq!(p.max_fragment_payload() + VIDEO_OVERHEAD, p.max_datagram());
        }
        // IPv6 + UDP headers on a 1500 B Ethernet MTU.
        assert!(PathClass::Lan.max_datagram() + 48 <= 1500);
    }
}

#[cfg(test)]
mod b30_tests {
    use super::*;

    fn enc(inner: &Inner) -> Vec<u8> {
        let mut out = Vec::new();
        encode_inner(inner, &mut out);
        out
    }

    /// Every strict prefix is TooShort, one trailing byte is BadHeader.
    fn assert_strict_length(bytes: &[u8]) {
        for cut in 0..bytes.len() {
            assert_eq!(
                decode_inner(&bytes[..cut]),
                Err(PacketError::TooShort),
                "prefix {cut} of {bytes:?}"
            );
        }
        let mut long = bytes.to_vec();
        long.push(0);
        assert_eq!(decode_inner(&long), Err(PacketError::BadHeader), "{bytes:?}");
    }

    fn nack(frag_count: u16, ranges: &[(u16, u16)]) -> Nack {
        Nack {
            display: 3,
            frame_id: 0xFFFF_FFF0,
            frag_count,
            ranges: ArrayVec::try_from(ranges).unwrap(),
        }
    }

    fn nack_bytes(frag_count: u16, n: u8, ranges: &[(u16, u16)]) -> Vec<u8> {
        let mut b = vec![PacketType::Nack as u8, 1];
        b.extend_from_slice(&7u32.to_le_bytes());
        b.extend_from_slice(&frag_count.to_le_bytes());
        b.push(n);
        for (s, l) in ranges {
            b.extend_from_slice(&s.to_le_bytes());
            b.extend_from_slice(&l.to_le_bytes());
        }
        b
    }

    #[test]
    fn b30_proto_type_numbers_and_old_types_unchanged() {
        assert_eq!(VERSION, 1);
        for (t, v) in [
            (PacketType::Nack, 8u8),
            (PacketType::Input, 9),
            (PacketType::InputAck, 10),
            (PacketType::FrameTiming, 11),
            (PacketType::VideoRetx, 12),
            (PacketType::Repair, 13),
            (PacketType::Profile, 14),
        ] {
            assert_eq!(t as u8, v);
            assert_eq!(PacketType::from_u8(v), Some(t));
        }
        assert_eq!(decode_inner(&[15]), Err(PacketError::UnknownType(15)));
        // Types 1-7: the exact bytes of b27.
        let h = VideoHeader {
            frame_id: 0x0403_0201,
            display: 5,
            epoch: 6,
            flags: 7,
            frag_index: 0x0908,
            frag_count: 0x0B0A,
            fec_block: 0x0C,
            fec_parity: 0x0D,
            frame_len: 0x1110_0F0E,
            send_us: 0x1514_1312,
        };
        let header = [
            1u8, 2, 3, 4, 5, 6, 7, 8, 9, 0x0A, 0x0B, 0x0C, 0x0D, 0x0E, 0x0F, 0x10, 0x11, 0x12, 0x13,
            0x14, 0x15,
        ];
        let mut video = vec![3u8];
        video.extend_from_slice(&header);
        video.extend_from_slice(&[0xAA, 0xBB]);
        assert_eq!(enc(&Inner::Video(h, &[0xAA, 0xBB])), video);
        let mut fec = video.clone();
        fec[0] = 4;
        assert_eq!(enc(&Inner::Fec(h, &[0xAA, 0xBB])), fec);
        assert_eq!(
            enc(&Inner::Hello { lane_id: 0x0807_0605_0403_0201 }),
            vec![1, 1, 2, 3, 4, 5, 6, 7, 8]
        );
        assert_eq!(
            enc(&Inner::HelloAck { lane_id: 1 }),
            vec![2, 1, 0, 0, 0, 0, 0, 0, 0]
        );
        assert_eq!(
            enc(&Inner::Ping { id: 0x0403_0201, send_us: 0x0807_0605 }),
            vec![5, 1, 2, 3, 4, 5, 6, 7, 8]
        );
        assert_eq!(
            enc(&Inner::Pong { id: 1, echo_us: 2 }),
            vec![6, 1, 0, 0, 0, 2, 0, 0, 0]
        );
        assert_eq!(
            enc(&Inner::Ack(Ack {
                display: 9,
                settled: 0x0403_0201,
                has_settled: true,
                echo_send_us: 0x0807_0605,
                hold_us: 0x0C0B_0A09,
                lost_total: 0x100F_0E0D,
            })),
            vec![7, 9, 1, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16]
        );
        // VideoRetx: the Video layout under type 12.
        let mut retx = video.clone();
        retx[0] = 12;
        assert_eq!(
            enc(&Inner::VideoRetx {
                header: h,
                payload: &[0xAA, 0xBB]
            }),
            retx
        );
    }

    #[test]
    fn b30_proto_nack_round_trip_and_strict() {
        for n in [
            nack(0, &[]),
            nack(1, &[(0, 1)]),
            nack(40, &[(0, 2), (5, 1), (39, 1)]),
            nack(
                u16::MAX,
                &[(0, 1), (2, 1), (4, 1), (6, 1), (8, 1), (10, 1), (12, 1), (u16::MAX - 1, 1)],
            ),
        ] {
            let b = enc(&Inner::Nack(n.clone()));
            assert_eq!(b.len(), 9 + 4 * n.ranges.len());
            assert_eq!(decode_inner(&b), Ok(Inner::Nack(n)));
            assert_strict_length(&b);
        }
        // Little-endian layout.
        let b = enc(&Inner::Nack(nack(0x1102, &[(0x0403, 0x0605)])));
        assert_eq!(
            b,
            vec![8, 3, 0xF0, 0xFF, 0xFF, 0xFF, 0x02, 0x11, 1, 0x03, 0x04, 0x05, 0x06]
        );
        // More than 8 ranges.
        let nine: Vec<(u16, u16)> = (0..9).map(|i| (i * 2, 1)).collect();
        assert_eq!(
            decode_inner(&nack_bytes(100, 9, &nine)),
            Err(PacketError::BadHeader)
        );
        assert_eq!(
            decode_inner(&nack_bytes(100, 255, &[])),
            Err(PacketError::BadHeader)
        );
        // n says 2, one range present: truncated.
        assert_eq!(
            decode_inner(&nack_bytes(100, 2, &[(0, 1)])),
            Err(PacketError::TooShort)
        );
        // Whole frame with ranges; known count without ranges; empty range; beyond the count.
        for bad in [
            nack_bytes(0, 1, &[(0, 1)]),
            nack_bytes(10, 0, &[]),
            nack_bytes(10, 1, &[(3, 0)]),
            nack_bytes(10, 1, &[(9, 2)]),
            nack_bytes(10, 1, &[(10, 1)]),
            nack_bytes(10, 2, &[(0, 1), (u16::MAX, 2)]),
        ] {
            assert_eq!(decode_inner(&bad), Err(PacketError::BadHeader), "{bad:?}");
        }
        assert!(decode_inner(&nack_bytes(10, 1, &[(9, 1)])).is_ok());
    }

    #[test]
    fn b30_proto_input_round_trip_and_strict() {
        let events = vec![vec![1u8], vec![2, 3, 4], vec![0xEE; 300]];
        let inner = Inner::Input {
            first_seq: u32::MAX,
            send_us: 0x0102_0304,
            events: events.clone(),
        };
        let b = enc(&inner);
        assert_eq!(b.len(), input_inner_len(&events));
        assert_eq!(b.len(), INPUT_HEADER_LEN + 3 * INPUT_EVENT_OVERHEAD + 1 + 3 + 300);
        assert_eq!(&b[..12], &[9, 0xFF, 0xFF, 0xFF, 0xFF, 4, 3, 2, 1, 3, 1, 0]);
        assert_eq!(decode_inner(&b), Ok(inner));
        assert_strict_length(&b);
        // 255 events, the most a datagram can say.
        let many: Vec<Vec<u8>> = (0..INPUT_MAX_EVENTS).map(|i| vec![i as u8]).collect();
        let inner = Inner::Input {
            first_seq: 0,
            send_us: 0,
            events: many,
        };
        assert_eq!(decode_inner(&enc(&inner)), Ok(inner));
        // No event, or an empty one.
        let mut none = vec![9u8];
        none.extend_from_slice(&[0; 8]);
        none.push(0);
        assert_eq!(decode_inner(&none), Err(PacketError::BadHeader));
        let mut empty = none.clone();
        *empty.last_mut().unwrap() = 1;
        empty.extend_from_slice(&[0, 0]);
        assert_eq!(decode_inner(&empty), Err(PacketError::BadHeader));
        // An event length past the end.
        let mut over = none.clone();
        *over.last_mut().unwrap() = 1;
        over.extend_from_slice(&[5, 0, 1, 2]);
        assert_eq!(decode_inner(&over), Err(PacketError::TooShort));
    }

    #[test]
    fn b30_proto_fixed_types_round_trip_and_strict() {
        let cases = [
            Inner::InputAck(InputAck {
                next_seq: 0x0403_0201,
                echo_us: 0x0807_0605,
                hold_us: 0x0C0B_0A09,
            }),
            Inner::FrameTiming(FrameTiming {
                display: 2,
                frame_id: u32::MAX,
                send_us: 1,
                first_rx_us: 2,
                asm_us: 3,
                rx_bytes: 400_000,
                flags: TIMING_FEC_USED | TIMING_RETX_USED,
            }),
            Inner::Repair(Repair {
                display: 1,
                req_id: 77,
                kind: REPAIR_RFI,
                first_frame: u32::MAX,
                last_frame: 1,
            }),
            Inner::Repair(Repair {
                kind: REPAIR_KEY,
                ..Default::default()
            }),
            Inner::Profile(Profile {
                prof: PROFILE_B,
                active: 0x3F,
                flags: 0x8000_0001,
            }),
            Inner::Profile(Profile::default()),
        ];
        for (inner, len) in cases.into_iter().zip([13usize, 23, 15, 15, 10, 10]) {
            let b = enc(&inner);
            assert_eq!(b.len(), len, "{inner:?}");
            assert_eq!(decode_inner(&b), Ok(inner));
            assert_strict_length(&b);
        }
        assert_eq!(
            enc(&Inner::InputAck(InputAck {
                next_seq: 0x0403_0201,
                echo_us: 0,
                hold_us: 0x0C0B_0A09,
            })),
            vec![10, 1, 2, 3, 4, 0, 0, 0, 0, 9, 10, 11, 12]
        );
        assert_eq!(
            enc(&Inner::Profile(Profile {
                prof: 1,
                active: 0x0403_0201,
                flags: 0x0807_0605,
            })),
            vec![14, 1, 1, 2, 3, 4, 5, 6, 7, 8]
        );
        // Out-of-range enumerations and unknown flags.
        let mut t = enc(&Inner::FrameTiming(FrameTiming::default()));
        *t.last_mut().unwrap() = 0x04;
        assert_eq!(decode_inner(&t), Err(PacketError::BadHeader));
        let mut r = enc(&Inner::Repair(Repair::default()));
        r[6] = 2;
        assert_eq!(decode_inner(&r), Err(PacketError::BadHeader));
        let mut p = enc(&Inner::Profile(Profile::default()));
        p[1] = 2;
        assert_eq!(decode_inner(&p), Err(PacketError::BadHeader));
    }

    #[test]
    fn b30_proto_video_retx_round_trip_and_strict() {
        let h = VideoHeader {
            frame_id: 9,
            display: 1,
            epoch: 2,
            flags: FLAG_KEY,
            frag_index: 4,
            frag_count: 5,
            fec_block: 0x10,
            fec_parity: 1,
            frame_len: 5000,
            send_us: 123,
        };
        let payload = [7u8; 900];
        let inner = Inner::VideoRetx {
            header: h,
            payload: &payload,
        };
        let b = enc(&inner);
        assert_eq!(b.len(), VIDEO_HEADER_LEN + payload.len());
        assert_eq!(decode_inner(&b), Ok(inner));
        for cut in 0..VIDEO_HEADER_LEN {
            assert_eq!(decode_inner(&b[..cut]), Err(PacketError::TooShort));
        }
        for (frag_index, frag_count) in [(5u16, 5u16), (0, 0)] {
            let bad = Inner::VideoRetx {
                header: VideoHeader {
                    frag_index,
                    frag_count,
                    ..h
                },
                payload: &payload,
            };
            assert_eq!(decode_inner(&enc(&bad)), Err(PacketError::BadHeader));
        }
    }

    #[test]
    fn b30_proto_array_vec() {
        let mut v: ArrayVec<(u16, u16), 2> = ArrayVec::new();
        assert!(v.is_empty());
        v.push((1, 2));
        assert_eq!(v.try_push((3, 4)), Ok(()));
        assert!(v.is_full());
        assert_eq!(v.try_push((5, 6)), Err((5, 6)));
        assert_eq!(v.len(), 2);
        assert_eq!(&v[..], &[(1, 2), (3, 4)]);
        assert_eq!(v.iter().map(|r| r.0).sum::<u16>(), 4);
        assert_eq!(v.pop(), Some((3, 4)));
        let w: ArrayVec<(u16, u16), 2> = [(1, 2)].into_iter().collect();
        assert_eq!(v, w);
        assert!(ArrayVec::<u8, 2>::try_from(&[1u8, 2, 3][..]).is_err());
        v.clear();
        assert_eq!(v, ArrayVec::default());
    }
}
