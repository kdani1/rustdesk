//! Splitting a frame into datagram-sized fragments, and putting it back together on the viewer
//! with a latency-first release rule and loss statistics.
//!
//! Release rule (no jitter buffer): frames leave in frame_id order as soon as they are complete.
//! The oldest missing frame is declared lost when a later frame completed more than
//! `gap_grace` ago (5 ms: reordering on a LAN is shorter than that), or when its first
//! fragment (or, if none arrived, the oldest later fragment) is older than `frame_timeout`
//! (50 ms). Both are estimates to tune from shadow data. With `rate_timeout` (live) a head frame
//! whose size is known gets `frame_timeout` or what its bytes need at the delivery rate of
//! recent complete frames, whichever is longer (key frames at least twice `frame_timeout`,
//! `RATE_TIMEOUT_MAX` at most): a large frame on a slow link is not lost for being slow.
//!
//! After a loss the decoder must not get a frame whose reference is missing, so with
//! `gate_after_loss` every frame up to the next KEY or RECOVERY_POINT frame is dropped and
//! counted; the `Lost` event is the caller's cue to request a keyframe.
//!
//! FEC (M21): parity shards (`push_parity`) are kept with their frame; as soon as a block has
//! as many parity shards as it misses data shards, the missing ones are rebuilt
//! (`fec::reconstruct`) and the frame completes at once, with no wait. A frame that completes
//! without loss is delivered before its parity arrives; that parity is then only counted.
//!
//! b30 `n` (NACK, B30-SPEC 1.3): `nack_candidates` names the holes that qualify (a later frame,
//! a later FEC block or the frame's last datagram arrived, 4 ms of reorder grace passed, FEC
//! cannot complete the block), at most once per frame. A frame so asked for waits until its
//! `nack_until` (`nack::nack_wait`) before `release` may lose it (neither `overtaken` nor its
//! timer apply before then; `next_deadline` mirrors this), and counts as settled meanwhile.
//! `push_retx` takes the retransmitted data fragments (type 12). Without a call to
//! `nack_candidates` nothing of this changes the b27 behaviour.

use super::{
    fec,
    nack::{nack_wait, NACK_GRACE, NACK_RTT_MAX},
    packet::{Nack, VideoHeader, FLAG_GDR_START, FLAG_KEY, FLAG_RECOVERY_POINT, NACK_MAX_RANGES},
};
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

/// Largest frame the lane carries: a 4K IDR at a high bitrate stays well below this.
pub const MAX_FRAME_LEN: usize = 16 * 1024 * 1024;
/// `rate_timeout`: the longest deadline a frame gets (below the viewer's 1 s watchdog).
pub const RATE_TIMEOUT_MAX: Duration = Duration::from_millis(400);
// `rate_timeout`: a frame's bytes at the delivery rate times this, plus `RATE_MARGIN`.
const RATE_HEADROOM: f64 = 1.5;
const RATE_MARGIN: Duration = Duration::from_millis(20);
// Rate samples come from complete frames of at least this many fragments that took at least
// `RATE_MIN_ASM` from first to last fragment (smaller ones say little about the path).
const RATE_MIN_FRAGS: u16 = 4;
const RATE_MIN_ASM: Duration = Duration::from_millis(1);
const RATE_EWMA: f64 = 0.25;
// A frame lost on its timeout whose last fragment came this recently was still arriving
// (`frames_slow`).
const SLOW_RECENT: Duration = Duration::from_millis(20);
/// b24 `stall_tolerant`: a head frame of which nothing newer arrived (the lane went silent after
/// its last shard) is lost on its timer only this long after its first fragment.
pub const STALL_CAP: Duration = RATE_TIMEOUT_MAX;
// b24 `stall_tolerant`: rate samples need this assembly time, and none come from a frame whose
// first fragment followed a receive gap longer than `STALL_GAP` and than the host's send spacing
// to the frame before (it waited in a stalled queue and was then read at the line rate).
const RATE_MIN_ASM_STALL: Duration = Duration::from_millis(2);
const STALL_GAP: Duration = Duration::from_millis(20);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FragmentError {
    TooLarge,
    /// Fragment payload budget of 0.
    NoRoom,
}

/// What the sender knows about a frame besides its bytes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FrameMeta {
    pub frame_id: u32,
    pub display: u8,
    pub epoch: u8,
    pub flags: u8,
    pub send_us: u32,
}

/// Splits `frame` into fragments of at most `max_payload` bytes. All but the last are exactly
/// `max_payload` long. An empty frame is one empty fragment.
pub fn fragment<'a>(
    frame: &'a [u8],
    meta: FrameMeta,
    max_payload: usize,
) -> Result<Vec<(VideoHeader, &'a [u8])>, FragmentError> {
    if max_payload == 0 {
        return Err(FragmentError::NoRoom);
    }
    if frame.len() > MAX_FRAME_LEN {
        return Err(FragmentError::TooLarge);
    }
    let count = frame.len().div_ceil(max_payload).max(1);
    if count > u16::MAX as usize {
        return Err(FragmentError::TooLarge);
    }
    let header = |i: usize| VideoHeader {
        frame_id: meta.frame_id,
        display: meta.display,
        epoch: meta.epoch,
        flags: meta.flags,
        frag_index: i as u16,
        frag_count: count as u16,
        fec_block: 0,
        fec_parity: 0,
        frame_len: frame.len() as u32,
        send_us: meta.send_us,
    };
    if frame.is_empty() {
        return Ok(vec![(header(0), frame)]);
    }
    Ok(frame
        .chunks(max_payload)
        .enumerate()
        .map(|(i, chunk)| (header(i), chunk))
        .collect())
}

/// `a` comes before `b` in wrapping frame_id order.
fn id_before(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) < 0
}

#[derive(Clone, Copy, Debug)]
pub struct ReassemblyConfig {
    pub frame_timeout: Duration,
    pub gap_grace: Duration,
    /// Frames ahead of the oldest undelivered one that are tracked at once. A fragment further
    /// ahead means the lane stalled: everything before it is declared lost.
    pub max_ahead: u32,
    pub max_frame_len: usize,
    pub gate_after_loss: bool,
    /// Where a display starts when its first fragment arrives. None: at that fragment's frame
    /// (shadow mode). Live mode starts every display at 0, the id of the first frame the host
    /// gives the lane, so a lost first frame is a loss like any other.
    pub first_frame_id: Option<u32>,
    /// Per-frame deadlines from the delivery rate (module doc). Off: `frame_timeout` for all.
    pub rate_timeout: bool,
    /// b23, with `rate_timeout` (internet lanes, whose host paces a frame over up to 60 ms):
    /// a P-frame of `LARGE_P_FRAGS` fragments or more gets a key frame's deadline rule.
    pub large_p_rate_deadline: bool,
    /// b24: a head frame is lost on its timer only when something arrived after its last shard;
    /// while the lane is silent it waits up to `STALL_CAP` (a cellular stall delivers late, not
    /// never). Rate samples skip frames read out of a stalled queue.
    pub stall_tolerant: bool,
}

/// b23: fragments from which a P-frame gets a key frame's deadline rule
/// (`large_p_rate_deadline`).
pub const LARGE_P_FRAGS: u16 = 16;
// b23: peak delivery rate kept over this long (`deliv_peak_kbps`), in 1 s buckets, from frames
// of at least two WAN pacing bursts (4 datagrams each): a frame that fits in one burst arrives at
// the line rate of the last hop and would read as capacity.
const PEAK_BUCKET: Duration = Duration::from_secs(1);
const PEAK_BUCKETS: usize = 10;
const PEAK_MIN_FRAGS: u16 = 8;

impl Default for ReassemblyConfig {
    fn default() -> Self {
        Self {
            frame_timeout: Duration::from_millis(50),
            gap_grace: Duration::from_millis(5),
            max_ahead: 64,
            max_frame_len: MAX_FRAME_LEN,
            gate_after_loss: true,
            first_frame_id: None,
            rate_timeout: false,
            large_p_rate_deadline: false,
            stall_tolerant: false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompleteFrame {
    pub display: u8,
    pub epoch: u8,
    pub frame_id: u32,
    pub flags: u8,
    pub send_us: u32,
    pub data: Vec<u8>,
    pub first_fragment_at: Instant,
    pub completed_at: Instant,
    /// FEC rebuilt part of the frame (b30 `FrameTiming` flag).
    pub fec_used: bool,
    /// A retransmitted fragment (b30 type 12) went into the frame.
    pub retx_used: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    Frame(CompleteFrame),
    /// Frames `from..=to` of `display` will never be delivered.
    Lost {
        display: u8,
        from: u32,
        to: u32,
    },
}

/// Counters since the last `take_stats`. Datagram-level loss comes from the lane seq, which is
/// shared by all displays and control packets, so `datagrams_expected` counts seqs the
/// receiver did not see as lost even if they were pings; on a video lane that is noise.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LossStats {
    pub fragments_received: u64,
    pub fragments_duplicate: u64,
    /// For a frame already delivered or declared lost.
    pub fragments_late: u64,
    /// Inconsistent with the other fragments of the frame, or a frame too large.
    pub fragments_invalid: u64,
    pub frames_completed: u64,
    pub frames_lost: u64,
    /// Fragments missing from frames that were declared lost (those whose count is known).
    pub fragments_missing: u64,
    /// Complete frames dropped because they followed a loss and were not KEY/RECOVERY_POINT.
    pub frames_gated: u64,
    /// Datagrams whose seq was below the highest seq seen before them.
    pub reorder_events: u64,
    /// Largest such distance in seqs.
    pub reorder_max: u64,
    /// Highest seq minus lowest seq plus one over the window: datagrams that should have come.
    pub datagrams_expected: u64,
    pub datagrams_received: u64,
    /// FEC (M21): parity shards received (also those of frames that needed none).
    pub parity_received: u64,
    /// FEC: delivered frames that completed only because missing data shards were rebuilt
    /// from parity. Counted on delivery: a rebuilt frame that is gated after a loss is counted
    /// in `frames_gated` only. A data fragment that was merely reordered behind the parity that
    /// rebuilt it also counts here (it completed the frame early) and then as a duplicate.
    pub fec_recovered: u64,
    /// FEC: data shards rebuilt.
    pub fec_shards: u64,
    /// FEC: frames declared lost although they carried FEC (at least one of their shards
    /// arrived and said so): more shards of a block were missing than parity arrived. Part of
    /// `frames_lost`; a frame of which nothing arrived is lost without being counted here.
    pub fec_unrecoverable: u64,
    /// Frames declared lost on their timeout while their fragments were still arriving (the
    /// last one within `SLOW_RECENT`): slow rather than lost. Part of `frames_lost`.
    pub frames_slow: u64,
    /// Frames declared lost whose header (of a fragment that arrived) carried FLAG_KEY. Part of
    /// `frames_lost`; a key frame of which nothing arrived is not known as one.
    pub key_lost: u64,
    /// b24 `stall_tolerant`: delivered frames that completed later than their timer (the rule
    /// without `stall_tolerant` would have lost them), and the longest such assembly, ms.
    pub stall_wait: u64,
    pub stall_wait_max_ms: u64,
    /// b30 `n`: frames a `Nack` was issued for (each at most once).
    pub nack_frames: u64,
    /// b30 `n`: retransmitted fragments taken, and those that came for a frame already released
    /// (or never asked for) and were dropped.
    pub retx_received: u64,
    pub retx_late: u64,
    /// b30 `n`: delivered frames a retransmission completed.
    pub retx_repaired: u64,
    /// b30 `n`: frames declared lost after their NACK wait.
    pub nack_expired: u64,
}

impl LossStats {
    /// Lost datagrams per expected, 0..=1.
    pub fn datagram_loss(&self) -> f64 {
        if self.datagrams_expected == 0 {
            return 0.0;
        }
        self.datagrams_expected
            .saturating_sub(self.datagrams_received) as f64
            / self.datagrams_expected as f64
    }
}

/// FEC state of one block of a pending frame.
#[derive(Clone, Default)]
struct FecBlock {
    /// Parity shards of the block (0: no shard of the block arrived yet).
    parity_count: u8,
    parity: Vec<Option<Vec<u8>>>,
    parity_received: u16,
    /// Length of the parity shards (0: none arrived yet).
    shard_len: usize,
}

struct PendingFrame {
    frame_id: u32,
    epoch: u8,
    flags: u8,
    frag_count: u16,
    frame_len: u32,
    send_us: u32,
    fragments: Vec<Option<Vec<u8>>>,
    received: u16,
    bytes: usize,
    corrupt: bool,
    first_at: Instant,
    /// When its newest shard (data or parity) arrived.
    last_at: Instant,
    completed_at: Option<Instant>,
    /// FEC block count of the frame (`fec_block >> 4`; 0: no FEC).
    fec_blocks: u8,
    fec: Vec<FecBlock>,
    /// Data shards rebuilt from parity.
    recovered: u16,
    /// b24: `Reassembler::rx_n` when its newest shard arrived.
    last_rx_n: u64,
    /// b24: its first fragment followed a stall-like receive gap (no rate sample).
    after_gap: bool,
    /// b30 `n`: the first shard (data or parity) of each FEC block (one entry without FEC).
    block_first_at: Vec<Option<Instant>>,
    /// b30 `n`: the frame's last datagram in send order arrived (without FEC its last data
    /// fragment, with FEC the last parity shard of its last block).
    tail_at: Option<Instant>,
    /// b30 `n`: a retransmitted fragment filled a slot.
    retx: bool,
}

impl PendingFrame {
    fn new(h: &VideoHeader, now: Instant) -> Self {
        let fec_blocks = h.fec_block >> 4;
        Self {
            block_first_at: vec![None; (fec_blocks as usize).max(1)],
            tail_at: None,
            retx: false,
            frame_id: h.frame_id,
            epoch: h.epoch,
            flags: h.flags,
            frag_count: h.frag_count,
            frame_len: h.frame_len,
            send_us: h.send_us,
            fragments: vec![None; h.frag_count as usize],
            received: 0,
            bytes: 0,
            corrupt: false,
            first_at: now,
            last_at: now,
            completed_at: None,
            fec_blocks,
            fec: vec![FecBlock::default(); fec_blocks as usize],
            recovered: 0,
            last_rx_n: 0,
            after_gap: false,
        }
    }

    fn matches(&self, h: &VideoHeader) -> bool {
        self.epoch == h.epoch
            && self.flags == h.flags
            && self.frag_count == h.frag_count
            && self.frame_len == h.frame_len
            && self.fec_blocks == h.fec_block >> 4
    }

    /// The FEC block a shard with this header belongs to, after checking that its FEC fields
    /// fit the frame: the block exists, holds `data_index` (data shards), and its parity count
    /// agrees with what earlier shards of the block said. None: inconsistent.
    fn fec_block_of(&mut self, h: &VideoHeader, data_index: Option<u16>) -> Option<usize> {
        let (count, b) = fec::split_block_byte(h.fec_block)?;
        let n = self.frag_count as usize;
        if count != self.fec_blocks as usize || count > n {
            return None;
        }
        let range = fec::block_range(n, count, b);
        if data_index.map_or(false, |i| !range.contains(&(i as usize)))
            || h.fec_parity == 0
            || range.len() + h.fec_parity as usize > fec::MAX_SHARDS
        {
            return None;
        }
        let blk = &mut self.fec[b];
        if blk.parity_count == 0 {
            blk.parity_count = h.fec_parity;
            blk.parity = vec![None; h.fec_parity as usize];
        } else if blk.parity_count != h.fec_parity {
            return None;
        }
        Some(b)
    }

    /// Rebuilds block `b`'s missing data shards if enough parity is there. False: the shards do
    /// not fit together (the frame is corrupt).
    fn try_recover(&mut self, b: usize, stats: &mut LossStats) -> bool {
        // Without parity there is nothing to do (and no need to count holes on every fragment).
        if self.fec[b].parity_received == 0 {
            return true;
        }
        let n = self.frag_count as usize;
        let range = fec::block_range(n, self.fec_blocks as usize, b);
        let missing = range
            .clone()
            .filter(|i| self.fragments[*i].is_none())
            .count();
        let blk = &self.fec[b];
        if missing == 0 || (blk.parity_received as usize) < missing {
            return true;
        }
        let shard_len = blk.shard_len;
        let mut data: Vec<Option<Vec<u8>>> = range
            .clone()
            .map(|i| self.fragments[i].take())
            .collect();
        let rebuilt = fec::reconstruct(&mut data, &blk.parity, shard_len);
        let single = range.len() == 1;
        let mut ok = rebuilt.is_ok();
        let rebuilt = rebuilt.unwrap_or_default();
        for k in rebuilt.iter().copied() {
            let i = range.start + k;
            // Every fragment but the frame's last is `shard_len` long (a block's first shard is
            // its longest, and only the last fragment is short); the last one is what is left of
            // the frame, or the whole shard when it is alone in its block.
            let len = if i + 1 == n && !single {
                (self.frame_len as usize).checked_sub((n - 1) * shard_len)
            } else {
                Some(shard_len)
            };
            match (len, data[k].as_mut()) {
                (Some(len), Some(d)) if len >= 1 && len <= shard_len => {
                    d.truncate(len);
                    self.received += 1;
                    self.bytes += len;
                }
                _ => ok = false,
            }
        }
        for (k, d) in data.into_iter().enumerate() {
            self.fragments[range.start + k] = d;
        }
        if ok {
            self.recovered += rebuilt.len() as u16;
            stats.fec_shards += rebuilt.len() as u64;
        }
        ok
    }

    /// b30 `n`: the data index range of block `b` (the whole frame without FEC).
    fn block_data(&self, b: usize) -> std::ops::Range<usize> {
        let n = self.frag_count as usize;
        if self.fec_blocks == 0 {
            0..n
        } else {
            fec::block_range(n, self.fec_blocks as usize, b)
        }
    }

    /// b30 `n`: a shard of block `b` arrived at `now`; `tail`: it is the frame's last datagram
    /// in send order.
    fn note_shard(&mut self, b: usize, tail: bool, now: Instant) {
        if let Some(at) = self.block_first_at.get_mut(b) {
            at.get_or_insert(now);
        }
        if tail {
            self.tail_at.get_or_insert(now);
        }
    }

    /// b30 `n`: the missing data fragments that qualify for a `Nack` now, as sorted indices, and
    /// when a hole that does not qualify yet will (its evidence plus the grace). `later_at`: the
    /// first fragment of a later frame of the display, if any arrived.
    fn nack_holes(&self, later_at: Option<Instant>, now: Instant) -> (Vec<usize>, Option<Instant>) {
        let blocks = self.block_first_at.len();
        let mut holes = Vec::new();
        let mut wake: Option<Instant> = None;
        for b in 0..blocks {
            let range = self.block_data(b);
            let missing = range
                .clone()
                .filter(|i| self.fragments.get(*i).map_or(false, |f| f.is_none()))
                .count();
            if missing == 0 {
                continue;
            }
            // FEC rebuilds a block as soon as its parity covers its holes.
            let parity = self.fec.get(b).map_or(0, |blk| blk.parity_received as usize);
            if parity >= missing {
                continue;
            }
            let later_block = self.block_first_at[b + 1..].iter().flatten().min().copied();
            let evidence = [later_block, self.tail_at, later_at]
                .into_iter()
                .flatten()
                .min();
            let Some(evidence) = evidence else {
                continue;
            };
            let due = evidence + NACK_GRACE;
            if now >= due {
                holes.extend(
                    range.filter(|i| self.fragments.get(*i).map_or(false, |f| f.is_none())),
                );
            } else {
                wake = Some(wake.map_or(due, |w: Instant| w.min(due)));
            }
        }
        (holes, wake)
    }

    /// Marks the frame complete (or corrupt) once every data fragment is there.
    fn check_complete(&mut self, now: Instant, stats: &mut LossStats) {
        if self.bytes > self.frame_len as usize {
            self.corrupt = true;
            stats.fragments_invalid += 1;
        } else if self.received == self.frag_count {
            if self.bytes == self.frame_len as usize {
                self.completed_at = Some(now);
            } else {
                self.corrupt = true;
                stats.fragments_invalid += 1;
            }
        }
    }
}

struct DisplayState {
    display: u8,
    /// Oldest frame not yet delivered or declared lost.
    next_id: u32,
    /// Sorted by frame_id (wrapping), all at or after `next_id`.
    pending: Vec<PendingFrame>,
    awaiting_recovery: bool,
    /// A frame was released (delivered, gated or declared lost), so `next_id - 1` is settled.
    released: bool,
    /// b30 `n`: frames a `Nack` went out for, at or after `next_id`, with the end of their wait.
    /// An entry stays until its frame is released, so a frame is never asked for twice.
    nacks: Vec<NackWait>,
}

/// b30 `n`: one frame's NACK wait.
#[derive(Clone, Copy, Debug)]
struct NackWait {
    frame_id: u32,
    until: Instant,
}

impl DisplayState {
    /// b30 `n`: the end of the NACK wait of `frame_id`, if one was issued.
    fn nack_until(&self, frame_id: u32) -> Option<Instant> {
        self.nacks
            .iter()
            .find(|n| n.frame_id == frame_id)
            .map(|n| n.until)
    }
}

pub struct Reassembler {
    config: ReassemblyConfig,
    /// `rate_timeout`: delivery rate of recent complete frames, bytes per ms.
    rate: Option<f64>,
    /// b23: the highest per-frame delivery rate (bytes per ms) per 1 s bucket, newest last.
    peaks: VecDeque<(Instant, f64)>,
    displays: Vec<DisplayState>,
    events: VecDeque<Event>,
    stats: LossStats,
    lowest_seq: Option<u64>,
    highest_seq: u64,
    /// b24: shards taken (data and parity), when the last one came, and the `send_us` of the
    /// newest frame started.
    rx_n: u64,
    last_rx_at: Option<Instant>,
    last_send_us: Option<u32>,
    /// b30 `n`: when a hole not qualified at the last `nack_candidates` will be.
    nack_wake: Option<Instant>,
    /// b30 `n`: frames lost after their NACK wait, never reset (the viewer's `n` latch).
    nack_expired_total: u64,
    /// b30 `n`: frames given up although a retransmitted fragment of them arrived: the
    /// retransmission did not repair them (the viewer's `n` latch counts these, B30-SPEC 4.7).
    nack_retx_lost_total: u64,
    /// b30 `n`: the round trip p95 the rule is armed with (None: b27 rule), and the `Nack`s
    /// `release` issued for heads, until `nack_candidates` hands them out.
    nack_rtt: Option<Duration>,
    nack_out: Vec<Nack>,
}

impl Reassembler {
    pub fn new(config: ReassemblyConfig) -> Self {
        Self {
            config,
            rate: None,
            peaks: VecDeque::new(),
            displays: Vec::new(),
            events: VecDeque::new(),
            stats: LossStats::default(),
            lowest_seq: None,
            highest_seq: 0,
            rx_n: 0,
            last_rx_at: None,
            last_send_us: None,
            nack_wake: None,
            nack_expired_total: 0,
            nack_retx_lost_total: 0,
            nack_rtt: None,
            nack_out: Vec::new(),
        }
    }

    /// Starts (or restarts) a display at `first_frame_id`, the id the host announces when the
    /// lane goes active. Pending state of that display is dropped. Without it, the first
    /// fragment seen starts the display.
    pub fn start_display(&mut self, display: u8, first_frame_id: u32) {
        self.displays.retain(|d| d.display != display);
        self.displays.push(DisplayState {
            display,
            next_id: first_frame_id,
            pending: Vec::new(),
            awaiting_recovery: false,
            released: false,
            nacks: Vec::new(),
        });
    }

    /// b23: the highest per-frame delivery rate (`rate_timeout` samples: frames of
    /// `PEAK_MIN_FRAGS` or more, first to last fragment) over the last 10 s, kbit/s; 0: none.
    pub fn deliv_peak_kbps(&self, now: Instant) -> u32 {
        let keep = PEAK_BUCKET * PEAK_BUCKETS as u32;
        self.peaks
            .iter()
            .filter(|(at, _)| now.saturating_duration_since(*at) < keep)
            .map(|(_, r)| *r)
            .fold(0.0f64, |m, r| m.max(r * 8.0))
            .min(u32::MAX as f64) as u32
    }

    /// The last frame of `display` that is settled: delivered, dropped behind a loss, or
    /// declared lost. None before the first.
    /// b30 `n`: a head frame in NACK wait counts as settled, and so does every frame right behind
    /// it that is complete or in NACK wait too, so the host's send window does not hold capture
    /// for the wait. Without a NACK wait on the head this is the b27 rule.
    pub fn settled(&self, display: u8) -> Option<u32> {
        let d = self.displays.iter().find(|d| d.display == display)?;
        let mut last = None;
        if d.nack_until(d.next_id).is_some() {
            let mut id = d.next_id;
            for _ in 0..self.config.max_ahead {
                let complete = d
                    .pending
                    .iter()
                    .any(|p| p.frame_id == id && p.completed_at.is_some());
                if !complete && d.nack_until(id).is_none() {
                    break;
                }
                last = Some(id);
                id = id.wrapping_add(1);
            }
        }
        last.or_else(|| d.released.then(|| d.next_id.wrapping_sub(1)))
    }

    /// Drops frames of `display` until a key or recovery-point frame, as after a loss: the
    /// caller could not use a frame that was delivered (it did not parse).
    pub fn force_recovery(&mut self, display: u8) {
        if let Some(d) = self.displays.iter_mut().find(|d| d.display == display) {
            d.awaiting_recovery = true;
        }
    }

    /// Whether `display` drops frames until a key or recovery-point frame.
    pub fn awaiting_recovery(&self, display: u8) -> bool {
        self.displays
            .iter()
            .any(|d| d.display == display && d.awaiting_recovery)
    }

    /// Records the lane seq of an authenticated datagram, for reorder and datagram loss.
    pub fn note_seq(&mut self, seq: u64) {
        self.stats.datagrams_received += 1;
        if self.lowest_seq.is_none() {
            self.lowest_seq = Some(seq);
        }
        if seq < self.highest_seq {
            let depth = self.highest_seq - seq;
            self.stats.reorder_events += 1;
            self.stats.reorder_max = self.stats.reorder_max.max(depth);
        } else {
            self.highest_seq = seq;
        }
        if let Some(lo) = self.lowest_seq {
            if seq < lo {
                self.lowest_seq = Some(seq);
            }
        }
        let lo = self.lowest_seq.unwrap_or(seq);
        self.stats.datagrams_expected = self.highest_seq - lo + 1;
    }

    /// The pending frame a shard with this header goes to, created if new; None if the frame
    /// was already delivered or declared lost (`late` then counts it).
    fn locate(&mut self, h: &VideoHeader, now: Instant, late: bool) -> Option<(usize, usize)> {
        let config = self.config;
        if !self.displays.iter().any(|d| d.display == h.display) {
            self.start_display(h.display, config.first_frame_id.unwrap_or(h.frame_id));
        }
        let di = self.displays.iter().position(|d| d.display == h.display)?;
        if id_before(h.frame_id, self.displays[di].next_id) {
            self.stats.fragments_late += late as u64;
            return None;
        }
        let after_gap = self.after_gap(h, now);
        let ahead = h.frame_id.wrapping_sub(self.displays[di].next_id);
        if ahead >= config.max_ahead {
            // The lane stalled or a burst was lost: give up on everything before this frame.
            let new_next = h.frame_id.wrapping_sub(config.max_ahead - 1);
            self.declare_lost_until(di, new_next);
        }
        let d = &mut self.displays[di];
        let pos = d
            .pending
            .iter()
            .position(|p| !id_before(p.frame_id, h.frame_id));
        let idx = match pos {
            Some(i) if d.pending[i].frame_id == h.frame_id => i,
            Some(i) => {
                d.pending.insert(i, PendingFrame::new(h, now));
                d.pending[i].after_gap = after_gap;
                self.last_send_us = Some(h.send_us);
                i
            }
            None => {
                d.pending.push(PendingFrame::new(h, now));
                let i = d.pending.len() - 1;
                d.pending[i].after_gap = after_gap;
                self.last_send_us = Some(h.send_us);
                i
            }
        };
        Some((di, idx))
    }

    /// b24: a frame starting with this shard now followed a receive gap over `STALL_GAP` that is
    /// longer than the host's send spacing to the frame started before.
    fn after_gap(&self, h: &VideoHeader, now: Instant) -> bool {
        let Some(last) = self.last_rx_at.filter(|_| self.config.stall_tolerant) else {
            return false;
        };
        let gap = now.saturating_duration_since(last);
        let send_gap = self.last_send_us.map_or(Duration::ZERO, |s| {
            Duration::from_micros((h.send_us.wrapping_sub(s) as i32).max(0) as u64)
        });
        gap > STALL_GAP && gap > send_gap
    }

    /// b24: a shard was taken.
    fn note_rx(&mut self, now: Instant) {
        self.rx_n += 1;
        self.last_rx_at = Some(now);
    }

    /// Adds one fragment. Complete frames and losses are queued for `poll`.
    pub fn push(&mut self, h: &VideoHeader, payload: &[u8], now: Instant) {
        if h.frag_count == 0
            || h.frag_index >= h.frag_count
            || h.frame_len as usize > self.config.max_frame_len
        {
            self.stats.fragments_invalid += 1;
            return;
        }
        let located = self.locate(h, now, true);
        self.note_rx(now);
        let Some((di, idx)) = located else {
            return;
        };
        self.push_located(di, idx, h, payload, now, false);
    }

    /// b30 `n`: one retransmitted data fragment (type 12, the original header). Taken only for
    /// a frame that is still pending or was asked for whole; otherwise counted in `retx_late`
    /// and dropped. A fragment already there counts as a duplicate.
    pub fn push_retx(&mut self, h: VideoHeader, payload: &[u8], now: Instant) {
        self.stats.retx_received += 1;
        if h.frag_count == 0
            || h.frag_index >= h.frag_count
            || h.frame_len as usize > self.config.max_frame_len
        {
            self.stats.fragments_invalid += 1;
            return;
        }
        let known = self.displays.iter().find(|d| d.display == h.display).map_or(false, |d| {
            !id_before(h.frame_id, d.next_id)
                && (d.pending.iter().any(|p| p.frame_id == h.frame_id)
                    || d.nack_until(h.frame_id).is_some())
        });
        if !known {
            self.stats.retx_late += 1;
            return;
        }
        // An old frame's `send_us` must not feed the stall rule's send spacing.
        let last_send_us = self.last_send_us;
        let located = self.locate(&h, now, true);
        self.last_send_us = last_send_us;
        self.note_rx(now);
        let Some((di, idx)) = located else {
            return;
        };
        self.push_located(di, idx, &h, payload, now, true);
    }

    /// `push` and `push_retx` once the fragment's frame is located.
    fn push_located(
        &mut self,
        di: usize,
        idx: usize,
        h: &VideoHeader,
        payload: &[u8],
        now: Instant,
        retx: bool,
    ) {
        let rx_n = self.rx_n;
        let stats = &mut self.stats;
        let p = &mut self.displays[di].pending[idx];
        if p.completed_at.is_some() || p.corrupt {
            stats.fragments_duplicate += (p.completed_at.is_some()) as u64;
            stats.fragments_invalid += (p.corrupt) as u64;
            return;
        }
        let block = if p.fec_blocks > 0 && p.matches(h) {
            p.fec_block_of(h, Some(h.frag_index))
        } else {
            None
        };
        if !p.matches(h) || (p.fec_blocks > 0 && block.is_none()) {
            p.corrupt = true;
            stats.fragments_invalid += 1;
            return;
        }
        let slot = &mut p.fragments[h.frag_index as usize];
        if slot.is_some() {
            stats.fragments_duplicate += 1;
            return;
        }
        // Every fragment but the last is the same size, so a frame can only fit if its bytes
        // add up; checked when complete.
        *slot = Some(payload.to_vec());
        p.last_at = now;
        p.last_rx_n = rx_n;
        p.received += 1;
        p.bytes += payload.len();
        stats.fragments_received += 1;
        p.retx |= retx;
        // Without FEC the last data fragment ends the frame in send order; with FEC its parity
        // follows.
        let tail = p.fec_blocks == 0 && h.frag_index + 1 == h.frag_count;
        p.note_shard(block.unwrap_or(0), tail, now);
        if let Some(b) = block {
            if !p.try_recover(b, stats) {
                p.corrupt = true;
                stats.fragments_invalid += 1;
            }
        }
        if !p.corrupt {
            p.check_complete(now, stats);
        }
        self.release(now);
    }

    /// Adds one parity shard (M21). A block that can be rebuilt is rebuilt at once.
    pub fn push_parity(&mut self, h: &VideoHeader, payload: &[u8], now: Instant) {
        self.stats.parity_received += 1;
        if h.frag_count == 0
            || h.fec_block == 0
            || payload.is_empty()
            || h.frame_len as usize > self.config.max_frame_len
        {
            self.stats.fragments_invalid += 1;
            return;
        }
        // Parity of a frame delivered without it is the normal case, not a late fragment.
        let located = self.locate(h, now, false);
        self.note_rx(now);
        let Some((di, idx)) = located else {
            return;
        };
        let rx_n = self.rx_n;
        let stats = &mut self.stats;
        let p = &mut self.displays[di].pending[idx];
        if p.completed_at.is_some() || p.corrupt {
            return;
        }
        let block = if p.matches(h) {
            p.fec_block_of(h, None)
        } else {
            None
        };
        let Some(b) = block.filter(|b| {
            let blk = &p.fec[*b];
            (h.frag_index as usize) < blk.parity.len()
                && (blk.shard_len == 0 || blk.shard_len == payload.len())
        }) else {
            p.corrupt = true;
            stats.fragments_invalid += 1;
            return;
        };
        let blk = &mut p.fec[b];
        let slot = &mut blk.parity[h.frag_index as usize];
        if slot.is_some() {
            stats.fragments_duplicate += 1;
            return;
        }
        *slot = Some(payload.to_vec());
        p.last_at = now;
        p.last_rx_n = rx_n;
        blk.parity_received += 1;
        blk.shard_len = payload.len();
        let tail = b + 1 == p.fec_blocks as usize && h.frag_index as usize + 1 == blk.parity.len();
        p.note_shard(b, tail, now);
        if !p.try_recover(b, stats) {
            p.corrupt = true;
            stats.fragments_invalid += 1;
            return;
        }
        p.check_complete(now, stats);
        self.release(now);
    }

    /// Applies the timeouts and returns everything ready, in order.
    pub fn poll(&mut self, now: Instant) -> Vec<Event> {
        self.release(now);
        self.events.drain(..).collect()
    }

    /// When `poll` next has something to do, if anything is pending. Computed exactly as
    /// `release` decides, so a `poll` at this instant always makes progress: a receive loop that
    /// sleeps until it never spins. An instant in the past means "poll now".
    pub fn next_deadline(&self) -> Option<Instant> {
        let c = self.config;
        self.displays
            .iter()
            .filter_map(|d| {
                let head = d.pending.first().filter(|p| p.frame_id == d.next_id);
                // A complete or corrupt head is released by the next poll, whatever the time.
                if let Some(h) = head.filter(|h| h.completed_at.is_some() || h.corrupt) {
                    return Some(h.first_at);
                }
                // Same start as `release`: the head's own first fragment when it is present,
                // otherwise the oldest later fragment.
                let started = match head {
                    Some(h) => h.first_at,
                    None => d.pending.iter().map(|p| p.first_at).min()?,
                };
                let mut at = started + self.head_limit(head);
                if let Some(done) = d
                    .pending
                    .iter()
                    .filter(|p| p.frame_id != d.next_id)
                    .filter_map(|p| p.completed_at)
                    .min()
                {
                    at = at.min(done + c.gap_grace);
                }
                // b30 `n`: `release` loses a head in NACK wait no earlier than its `until`.
                if let Some(until) = d.nack_until(d.next_id) {
                    at = at.max(until);
                }
                Some(at)
            })
            .min()
    }

    /// The head's timer as `release` applies it.
    fn head_limit(&self, head: Option<&PendingFrame>) -> Duration {
        if self.config.stall_tolerant {
            stall_limit(&self.config, self.rate, head, self.rx_n)
        } else {
            head_timeout(&self.config, self.rate, head)
        }
    }

    pub fn stats(&self) -> &LossStats {
        &self.stats
    }

    /// Returns the counters and starts a new window.
    pub fn take_stats(&mut self) -> LossStats {
        self.lowest_seq = None;
        self.highest_seq = 0;
        std::mem::take(&mut self.stats)
    }

    fn release(&mut self, now: Instant) {
        let c = self.config;
        let rate = self.rate;
        for di in 0..self.displays.len() {
            loop {
                let d = &mut self.displays[di];
                let next_id = d.next_id;
                let head_is_next = d.pending.first().map_or(false, |p| p.frame_id == next_id);
                if head_is_next && d.pending[0].completed_at.is_some() {
                    let p = d.pending.remove(0);
                    d.next_id = next_id.wrapping_add(1);
                    self.deliver(di, p);
                    continue;
                }
                if head_is_next && d.pending[0].corrupt {
                    self.declare_lost_until(di, next_id.wrapping_add(1));
                    continue;
                }
                // b30 `n`: a head in NACK wait is neither overtaken nor timed out before its
                // `until`; after it the b27 rule below runs.
                if d.nack_until(next_id).is_some_and(|until| now < until) {
                    break;
                }
                // The head frame is incomplete or entirely missing: lose it on a timeout.
                let started = if head_is_next {
                    Some(d.pending[0].first_at)
                } else {
                    d.pending.iter().map(|p| p.first_at).min()
                };
                let Some(started) = started else {
                    break;
                };
                let later_done = d
                    .pending
                    .iter()
                    .filter(|p| p.frame_id != next_id)
                    .filter_map(|p| p.completed_at)
                    .min();
                let head = d.pending.first().filter(|_| head_is_next);
                let limit = if c.stall_tolerant {
                    stall_limit(&c, rate, head, self.rx_n)
                } else {
                    head_timeout(&c, rate, head)
                };
                let timed_out = now.saturating_duration_since(started) >= limit;
                let overtaken =
                    later_done.map_or(false, |t| now.saturating_duration_since(t) >= c.gap_grace);
                if timed_out || overtaken {
                    let slow = !overtaken
                        && head.is_some_and(|h| {
                            h.received > 0 && now.saturating_duration_since(h.last_at) < SLOW_RECENT
                        });
                    // b30 `n`, armed: a head whose holes qualify is asked for and waits.
                    if self.nack_head(di, now) {
                        break;
                    }
                    if slow {
                        self.stats.frames_slow += 1;
                    }
                    self.declare_lost_until(di, next_id.wrapping_add(1));
                    continue;
                }
                break;
            }
        }
    }

    fn deliver(&mut self, di: usize, p: PendingFrame) {
        let d = &mut self.displays[di];
        d.released = true;
        // b30 `n`: its wait (if any) ends with it.
        d.nacks.retain(|n| n.frame_id != p.frame_id);
        if p.retx {
            self.stats.retx_repaired += 1;
        }
        if d.awaiting_recovery && self.config.gate_after_loss {
            // b23 GDR: the host flags a wave start only for a viewer that asked for one.
            if p.flags & (FLAG_KEY | FLAG_RECOVERY_POINT | FLAG_GDR_START) == 0 {
                self.stats.frames_gated += 1;
                return;
            }
            d.awaiting_recovery = false;
        }
        self.stats.frames_completed += 1;
        let asm_of = |p: &PendingFrame| {
            p.completed_at
                .map(|t| t.saturating_duration_since(p.first_at))
        };
        if self.config.stall_tolerant {
            if let Some(asm) =
                asm_of(&p).filter(|a| *a >= head_timeout(&self.config, self.rate, Some(&p)))
            {
                self.stats.stall_wait += 1;
                self.stats.stall_wait_max_ms =
                    self.stats.stall_wait_max_ms.max(asm.as_millis() as u64);
            }
        }
        let min_asm = if self.config.stall_tolerant {
            RATE_MIN_ASM_STALL
        } else {
            RATE_MIN_ASM
        };
        if self.config.rate_timeout && p.frag_count >= RATE_MIN_FRAGS && !p.after_gap {
            if let Some(asm) = asm_of(&p).filter(|a| *a >= min_asm) {
                let sample = p.frame_len as f64 / (asm.as_secs_f64() * 1000.0);
                self.rate = Some(match self.rate {
                    Some(r) => (1.0 - RATE_EWMA) * r + RATE_EWMA * sample,
                    None => sample,
                });
                if p.frag_count >= PEAK_MIN_FRAGS {
                    push_peak(&mut self.peaks, p.completed_at.unwrap_or(p.first_at), sample);
                }
            }
        }
        // Counted on delivery, not on completion: a rebuilt frame that is then gated behind a
        // loss saved nothing the decoder can use, and stays only in `frames_gated`.
        if p.recovered > 0 {
            self.stats.fec_recovered += 1;
        }
        let mut data = Vec::with_capacity(p.frame_len as usize);
        for f in p.fragments.into_iter().flatten() {
            data.extend_from_slice(&f);
        }
        self.events.push_back(Event::Frame(CompleteFrame {
            display: d.display,
            epoch: p.epoch,
            frame_id: p.frame_id,
            flags: p.flags,
            send_us: p.send_us,
            data,
            first_fragment_at: p.first_at,
            completed_at: p.completed_at.unwrap_or(p.first_at),
            fec_used: p.recovered > 0,
            retx_used: p.retx,
        }));
    }

    /// b30 `n`: the `Nack`s due now, one per frame and never twice for a frame, and starts each
    /// frame's NACK wait (`nack::nack_wait(rtt_p95)` from now). None while `rtt_p95` is above
    /// `NACK_RTT_MAX`, and none for a display gated waiting for a key or recovery frame. A
    /// frame of which something arrived asks for the holes of its blocks that qualify (module
    /// doc), merged into at most 8 ranges; a frame of which nothing arrived, once a later frame
    /// did, asks for the whole frame (`frag_count` 0). See `nack_wake` for the next check.
    ///
    /// It also arms the rule inside `release` (see `arm_nack`) with `rtt_p95`, and returns the
    /// `Nack`s `release` issued for a head it would otherwise have lost since the last call.
    pub fn nack_candidates(&mut self, now: Instant, rtt_p95: Duration) -> Vec<Nack> {
        self.arm_nack(Some(rtt_p95));
        self.nack_wake = None;
        let mut out = std::mem::take(&mut self.nack_out);
        if self.nack_rtt.is_none() {
            return out;
        }
        let until = now + nack_wait(rtt_p95);
        let max_ahead = self.config.max_ahead;
        let mut wake: Option<Instant> = None;
        for d in self.displays.iter_mut() {
            if d.awaiting_recovery || d.pending.is_empty() {
                continue;
            }
            let newest = d.pending.last().map_or(d.next_id, |p| p.frame_id);
            let span = newest.wrapping_sub(d.next_id).min(max_ahead);
            for k in 0..span.saturating_add(1) {
                let id = d.next_id.wrapping_add(k);
                if let Some(nack) = frame_nack(d, id, now, &mut wake) {
                    d.nacks.push(NackWait { frame_id: id, until });
                    self.stats.nack_frames += 1;
                    out.push(nack);
                }
            }
        }
        self.nack_wake = wake;
        out
    }

    /// b30 `n`: arms (`Some(rtt_p95)`, at most `NACK_RTT_MAX`) or disarms (None) the NACK rule
    /// inside `release`: an armed reassembler NACKs a head it would lose (overtaken or timed
    /// out) when its holes qualify, and waits instead. Disarmed (the default) is the b27 rule;
    /// waits already started run out.
    pub fn arm_nack(&mut self, rtt_p95: Option<Duration>) {
        self.nack_rtt = rtt_p95.filter(|r| *r <= NACK_RTT_MAX);
        if self.nack_rtt.is_none() {
            self.nack_wake = None;
        }
    }

    /// `release`, armed: NACKs display `di`'s head now if it qualifies. True: it waits.
    fn nack_head(&mut self, di: usize, now: Instant) -> bool {
        let Some(rtt) = self.nack_rtt else {
            return false;
        };
        let d = &mut self.displays[di];
        if d.awaiting_recovery {
            return false;
        }
        let id = d.next_id;
        let mut wake = None;
        let Some(nack) = frame_nack(d, id, now, &mut wake) else {
            return false;
        };
        d.nacks.push(NackWait {
            frame_id: id,
            until: now + nack_wait(rtt),
        });
        self.stats.nack_frames += 1;
        self.nack_out.push(nack);
        true
    }

    /// b30 `n`: when a hole that did not qualify at the last `nack_candidates` will (None:
    /// none pending). The receive loop wakes for it.
    pub fn nack_wake(&self) -> Option<Instant> {
        self.nack_wake
    }

    /// b30 `n`: frames declared lost after their NACK wait since the reassembler was made (not
    /// reset by `take_stats`).
    pub fn nack_expired_total(&self) -> u64 {
        self.nack_expired_total
    }

    /// b30 `n`: frames declared lost although a retransmission of theirs arrived (a NACK the
    /// host answered that still did not repair the frame); never reset. An expired wait the
    /// host did not answer (too late, evicted, over budget) is not counted.
    pub fn nack_retx_lost_total(&self) -> u64 {
        self.nack_retx_lost_total
    }

    /// Declares every frame from `next_id` up to (not including) `until` lost, merging with a
    /// `Lost` event for the frames just before, if that is the last event queued.
    fn declare_lost_until(&mut self, di: usize, until: u32) {
        let d = &mut self.displays[di];
        let from = d.next_id;
        if !id_before(from, until) {
            return;
        }
        let to = until.wrapping_sub(1);
        let lost = until.wrapping_sub(from) as u64;
        // Frames that completed in the range still count as lost: they were never delivered,
        // because an earlier frame held them back.
        while d
            .pending
            .first()
            .map_or(false, |p| id_before(p.frame_id, until))
        {
            let p = d.pending.remove(0);
            if p.completed_at.is_none() && p.retx {
                self.nack_retx_lost_total += 1;
            }
            if p.completed_at.is_none() && p.flags & FLAG_KEY != 0 {
                self.stats.key_lost += 1;
            }
            if p.completed_at.is_none() && !p.corrupt {
                self.stats.fragments_missing += (p.frag_count - p.received) as u64;
                if p.fec_blocks > 0 {
                    self.stats.fec_unrecoverable += 1;
                }
            }
        }
        d.next_id = until;
        d.awaiting_recovery = true;
        d.released = true;
        // b30 `n`: waits of the frames given up end here; each counts as an expired NACK.
        let before = d.nacks.len();
        d.nacks.retain(|n| !id_before(n.frame_id, until));
        let expired = (before - d.nacks.len()) as u64;
        self.stats.nack_expired += expired;
        self.nack_expired_total += expired;
        self.stats.frames_lost += lost;
        let display = d.display;
        if let Some(Event::Lost {
            display: last_display,
            to: last_to,
            ..
        }) = self.events.back_mut()
        {
            if *last_display == display && last_to.wrapping_add(1) == from {
                *last_to = to;
                return;
            }
        }
        self.events.push_back(Event::Lost { display, from, to });
    }
}

/// b30 `n`: the `Nack` frame `id` of display `d` qualifies for at `now`, if it was not asked
/// for yet; `wake` gets the earliest time a hole that does not qualify yet will.
fn frame_nack(
    d: &DisplayState,
    id: u32,
    now: Instant,
    wake: &mut Option<Instant>,
) -> Option<Nack> {
    if d.nack_until(id).is_some() {
        return None;
    }
    let later_at = d
        .pending
        .iter()
        .filter(|p| id_before(id, p.frame_id))
        .map(|p| p.first_at)
        .min();
    let mut note = |due: Instant| *wake = Some(wake.map_or(due, |w: Instant| w.min(due)));
    match d.pending.iter().find(|p| p.frame_id == id) {
        Some(p) => {
            if p.completed_at.is_some() || p.corrupt {
                return None;
            }
            let (holes, due) = p.nack_holes(later_at, now);
            if let Some(due) = due {
                note(due);
            }
            (!holes.is_empty()).then(|| Nack {
                display: d.display,
                frame_id: id,
                frag_count: p.frag_count,
                ranges: nack_ranges(&holes),
            })
        }
        // Nothing of it arrived: the whole frame, once a later one started arriving.
        None => {
            let due = later_at? + NACK_GRACE;
            if now < due {
                note(due);
                return None;
            }
            Some(Nack {
                display: d.display,
                frame_id: id,
                frag_count: 0,
                ranges: Default::default(),
            })
        }
    }
}

/// b30 `n`: sorted hole indices as `(start, len)` ranges, at most `NACK_MAX_RANGES`: beyond
/// that the two ranges with the smallest gap between them are merged (the gap's fragments are
/// asked for again; the host resends each fragment at most once and the viewer counts them as
/// duplicates).
fn nack_ranges(holes: &[usize]) -> crate::udp_video::packet::ArrayVec<(u16, u16), NACK_MAX_RANGES> {
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    for &i in holes {
        match ranges.last_mut() {
            Some((start, len)) if *start + *len == i => *len += 1,
            _ => ranges.push((i, 1)),
        }
    }
    while ranges.len() > NACK_MAX_RANGES {
        let k = (0..ranges.len() - 1)
            .min_by_key(|&k| ranges[k + 1].0 - (ranges[k].0 + ranges[k].1))
            .unwrap_or(0);
        let (start, _) = ranges[k];
        let (next_start, next_len) = ranges.remove(k + 1);
        ranges[k].1 = next_start + next_len - start;
    }
    ranges
        .into_iter()
        .map(|(s, l)| (s.min(u16::MAX as usize) as u16, l.min(u16::MAX as usize) as u16))
        .collect()
}

// b23: a delivery rate sample (bytes per ms) into the 1 s peak buckets.
fn push_peak(peaks: &mut VecDeque<(Instant, f64)>, at: Instant, bytes_per_ms: f64) {
    match peaks.back_mut() {
        Some((start, max)) if at.saturating_duration_since(*start) < PEAK_BUCKET => {
            *max = max.max(bytes_per_ms);
        }
        _ => {
            while peaks.len() >= PEAK_BUCKETS {
                peaks.pop_front();
            }
            peaks.push_back((at, bytes_per_ms));
        }
    }
}

/// The deadline of the oldest undelivered frame, from its first fragment (`head`: that frame,
/// when any of it arrived; otherwise the oldest later fragment starts `frame_timeout`).
fn head_timeout(c: &ReassemblyConfig, rate: Option<f64>, head: Option<&PendingFrame>) -> Duration {
    let Some(h) = head.filter(|_| c.rate_timeout) else {
        return c.frame_timeout;
    };
    let mut t = c.frame_timeout;
    if h.flags & FLAG_KEY != 0 || (c.large_p_rate_deadline && h.frag_count >= LARGE_P_FRAGS) {
        t = t.max(c.frame_timeout * 2);
    }
    if let Some(r) = rate.filter(|r| *r > 0.0) {
        let need_ms = RATE_HEADROOM * h.frame_len as f64 / r;
        t = t.max(Duration::from_secs_f64(need_ms.min(1e6) / 1000.0) + RATE_MARGIN);
    }
    t.min(RATE_TIMEOUT_MAX.max(c.frame_timeout))
}

/// b24 `stall_tolerant`: the head's timer, `STALL_CAP` at least while nothing arrived after its
/// newest shard (`rx_n`: shards taken so far).
fn stall_limit(
    c: &ReassemblyConfig,
    rate: Option<f64>,
    head: Option<&PendingFrame>,
    rx_n: u64,
) -> Duration {
    let t = head_timeout(c, rate, head);
    if head.is_some_and(|h| h.last_rx_n == rx_n) {
        t.max(STALL_CAP)
    } else {
        t
    }
}

#[cfg(test)]
mod latency_tests {
    use super::*;

    fn frame_bytes(len: usize, seed: u8) -> Vec<u8> {
        (0..len)
            .map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed))
            .collect()
    }

    fn meta(frame_id: u32, flags: u8) -> FrameMeta {
        FrameMeta {
            frame_id,
            display: 0,
            epoch: 0,
            flags,
            send_us: frame_id.wrapping_mul(16_667),
        }
    }

    fn delivered_ids(events: &[Event]) -> Vec<u32> {
        events
            .iter()
            .filter_map(|e| match e {
                Event::Frame(f) => Some(f.frame_id),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn fragment_sizes() {
        let f = frame_bytes(1000, 1);
        let parts = fragment(&f, meta(1, 0), 300).unwrap();
        assert_eq!(parts.len(), 4);
        assert!(parts[..3].iter().all(|(_, p)| p.len() == 300));
        assert_eq!(parts[3].1.len(), 100);
        assert!(parts
            .iter()
            .all(|(h, _)| h.frag_count == 4 && h.frame_len == 1000));
        assert_eq!(fragment(&[], meta(1, 0), 300).unwrap().len(), 1);
        assert_eq!(fragment(&f, meta(1, 0), 1000).unwrap().len(), 1);
        assert_eq!(fragment(&f, meta(1, 0), 0), Err(FragmentError::NoRoom));
        let big = vec![0u8; MAX_FRAME_LEN + 1];
        assert_eq!(
            fragment(&big, meta(1, 0), 1352),
            Err(FragmentError::TooLarge)
        );
        let many = vec![0u8; 70_000];
        assert_eq!(fragment(&many, meta(1, 0), 1), Err(FragmentError::TooLarge));
    }

    #[test]
    fn in_order_round_trip() {
        let mut r = Reassembler::new(Default::default());
        let now = Instant::now();
        let mut sent = Vec::new();
        for id in 0..5u32 {
            let f = frame_bytes(5_000 + id as usize * 333, id as u8);
            for (h, p) in fragment(&f, meta(id, FLAG_KEY * (id == 0) as u8), 1352).unwrap() {
                r.push(&h, p, now);
            }
            sent.push(f);
        }
        let ev = r.poll(now);
        assert_eq!(delivered_ids(&ev), vec![0, 1, 2, 3, 4]);
        for (e, f) in ev.iter().zip(&sent) {
            match e {
                Event::Frame(c) => assert_eq!(&c.data, f),
                _ => panic!(),
            }
        }
        assert_eq!(r.stats().frames_completed, 5);
        assert_eq!(r.stats().frames_lost, 0);
    }

    #[test]
    fn reorder_within_and_across_frames() {
        let mut r = Reassembler::new(Default::default());
        r.start_display(0, 10);
        let now = Instant::now();
        let a = frame_bytes(4_000, 1);
        let b = frame_bytes(3_000, 2);
        let mut parts: Vec<_> = fragment(&a, meta(10, FLAG_KEY), 1000).unwrap();
        parts.extend(fragment(&b, meta(11, 0), 1000).unwrap());
        // Frame 11 first, then frame 10 backwards.
        let order = [4usize, 5, 6, 3, 2, 1, 0];
        for (n, &i) in order.iter().enumerate() {
            let (h, p) = parts[i];
            r.note_seq(i as u64 + 1);
            r.push(&h, p, now + Duration::from_micros(n as u64 * 100));
        }
        let ev = r.poll(now + Duration::from_millis(1));
        assert_eq!(delivered_ids(&ev), vec![10, 11]);
        let s = r.stats();
        assert_eq!(s.frames_lost, 0);
        assert_eq!(s.reorder_events, 4);
        assert_eq!(s.reorder_max, 6);
        assert_eq!(s.datagrams_expected, 7);
        assert_eq!(s.datagram_loss(), 0.0);
    }

    /// Live mode: every display starts at frame 0, so a first frame that never arrives is lost
    /// and the P-frame after it is gated; `settled` follows every release.
    #[test]
    fn live_start_at_zero_and_settled() {
        let mut r = Reassembler::new(ReassemblyConfig {
            first_frame_id: Some(0),
            ..Default::default()
        });
        let t0 = Instant::now();
        assert_eq!(r.settled(0), None);
        let f = frame_bytes(1_500, 1);
        for (h, p) in fragment(&f, meta(1, 0), 1000).unwrap() {
            r.push(&h, p, t0);
        }
        // Frame 0 never came: frame 1 completed, so after the grace 0 is lost and 1 is gated.
        let ev = r.poll(t0 + Duration::from_millis(6));
        assert_eq!(
            ev,
            vec![Event::Lost {
                display: 0,
                from: 0,
                to: 0
            }]
        );
        assert_eq!(r.settled(0), Some(1));
        assert!(r.awaiting_recovery(0));
        assert_eq!(r.stats().frames_gated, 1);
        for (h, p) in fragment(&f, meta(2, FLAG_KEY), 1000).unwrap() {
            r.push(&h, p, t0 + Duration::from_millis(7));
        }
        assert_eq!(
            delivered_ids(&r.poll(t0 + Duration::from_millis(7))),
            vec![2]
        );
        assert_eq!(r.settled(0), Some(2));
        assert!(!r.awaiting_recovery(0));
        assert_eq!(r.settled(1), None);
    }

    /// `rate_timeout`: a large key frame crossing a slow link at the rate recent frames showed
    /// is not lost for being slow; one far slower than that rate is lost at its deadline while
    /// still arriving and counts as slow. A lost key frame counts in `key_lost`.
    #[test]
    fn latency_rate_timeout_gives_large_frames_their_time() {
        let mut r = Reassembler::new(ReassemblyConfig {
            first_frame_id: Some(0),
            frame_timeout: Duration::from_millis(80),
            rate_timeout: true,
            ..Default::default()
        });
        let t0 = Instant::now();
        let ms = |n: u64| t0 + Duration::from_millis(n);
        // Frame 0: 20 KB in 10 ms, 2 KB/ms.
        let f = frame_bytes(20_000, 1);
        for (i, (h, p)) in fragment(&f, meta(0, 0), 1000).unwrap().into_iter().enumerate() {
            r.push(&h, p, t0 + Duration::from_micros(500 * i as u64));
        }
        assert_eq!(delivered_ids(&r.poll(ms(10))), vec![0]);
        // Frame 1: a 250 KB key frame at the same 2 KB/ms takes 125 ms, beyond 80 ms.
        let key = frame_bytes(250_000, 2);
        let parts = fragment(&key, meta(1, FLAG_KEY), 1000).unwrap();
        let start = 20u64;
        for (i, (h, p)) in parts.iter().enumerate() {
            r.push(h, p, ms(start) + Duration::from_micros(500 * i as u64));
            if i == 200 {
                assert!(r.poll(ms(start + 100)).is_empty());
            }
        }
        assert_eq!(delivered_ids(&r.poll(ms(start + 126))), vec![1]);
        assert_eq!(r.stats().frames_lost, 0);
        // Frame 2: the same key frame at a quarter of that rate.
        let parts = fragment(&key, meta(2, FLAG_KEY), 1000).unwrap();
        let start = 200u64;
        for (i, (h, p)) in parts.iter().enumerate() {
            r.push(h, p, ms(start) + Duration::from_micros(2_000 * i as u64));
        }
        let ev = r.poll(ms(start + 500));
        assert!(ev.iter().any(|e| matches!(e, Event::Lost { from: 2, .. })), "{ev:?}");
        assert_eq!((r.stats().frames_slow, r.stats().key_lost), (1, 1));
    }

    #[test]
    fn duplicate_fragments_are_counted_not_delivered_twice() {
        let mut r = Reassembler::new(Default::default());
        let now = Instant::now();
        let f = frame_bytes(2_500, 3);
        let parts = fragment(&f, meta(0, FLAG_KEY), 1000).unwrap();
        r.push(&parts[0].0, parts[0].1, now);
        r.push(&parts[0].0, parts[0].1, now);
        for (h, p) in &parts[1..] {
            r.push(h, p, now);
        }
        r.push(&parts[2].0, parts[2].1, now);
        let ev = r.poll(now);
        assert_eq!(delivered_ids(&ev), vec![0]);
        // One duplicate before completion; the one after delivery is late.
        assert_eq!(r.stats().fragments_duplicate, 1);
        assert_eq!(r.stats().fragments_late, 1);
    }

    #[test]
    fn loss_by_timeout_then_gate_until_keyframe() {
        let mut r = Reassembler::new(Default::default());
        r.start_display(0, 0);
        let t0 = Instant::now();
        let push_all =
            |r: &mut Reassembler, id: u32, flags: u8, skip: Option<usize>, t: Instant| {
                let f = frame_bytes(3_000, id as u8);
                for (i, (h, p)) in fragment(&f, meta(id, flags), 1000)
                    .unwrap()
                    .into_iter()
                    .enumerate()
                {
                    if Some(i) != skip {
                        r.push(&h, p, t);
                    }
                }
            };
        push_all(&mut r, 0, FLAG_KEY, None, t0);
        // Frame 1 loses its middle fragment; it is the only thing pending.
        push_all(&mut r, 1, 0, Some(1), t0 + Duration::from_millis(16));
        let ev = r.poll(t0 + Duration::from_millis(20));
        assert_eq!(delivered_ids(&ev), vec![0]);
        assert_eq!(r.next_deadline(), Some(t0 + Duration::from_millis(66)));
        let ev = r.poll(t0 + Duration::from_millis(66));
        assert_eq!(
            ev,
            vec![Event::Lost {
                display: 0,
                from: 1,
                to: 1
            }]
        );
        // A complete P-frame after the loss is gated; the next keyframe goes through.
        push_all(&mut r, 2, 0, None, t0 + Duration::from_millis(70));
        push_all(&mut r, 3, FLAG_KEY, None, t0 + Duration::from_millis(80));
        push_all(&mut r, 4, 0, None, t0 + Duration::from_millis(90));
        let ev = r.poll(t0 + Duration::from_millis(91));
        assert_eq!(delivered_ids(&ev), vec![3, 4]);
        let s = r.take_stats();
        assert_eq!(s.frames_lost, 1);
        assert_eq!(s.fragments_missing, 1);
        assert_eq!(s.frames_gated, 1);
        assert_eq!(s.frames_completed, 3);
        assert_eq!(r.stats(), &LossStats::default());
    }

    // Reordered first fragments: frame 11 starts before frame 10, the head. The deadline must
    // follow the head's own start, as `release` does, or a loop sleeping until it would spin.
    #[test]
    fn deadline_follows_head_start_when_reordered() {
        let mut r = Reassembler::new(Default::default());
        r.start_display(0, 10);
        let t0 = Instant::now();
        let first_only = |r: &mut Reassembler, id: u32, t: Instant| {
            let f = frame_bytes(3_000, id as u8);
            let (h, p) = fragment(&f, meta(id, 0), 1000)
                .unwrap()
                .into_iter()
                .next()
                .unwrap();
            r.push(&h, p, t);
        };
        first_only(&mut r, 11, t0);
        first_only(&mut r, 10, t0 + Duration::from_millis(3));
        assert_eq!(r.next_deadline(), Some(t0 + Duration::from_millis(53)));
        assert!(r.poll(t0 + Duration::from_millis(50)).is_empty());
        // Every poll at the deadline makes progress or moves the deadline forward.
        let mut now = t0 + Duration::from_millis(50);
        let mut rounds = 0;
        while let Some(at) = r.next_deadline() {
            rounds += 1;
            assert!(rounds < 10, "poll at next_deadline made no progress");
            now = now.max(at);
            let ev = r.poll(now);
            assert!(!ev.is_empty() || r.next_deadline().map_or(true, |n| n > at));
        }
        assert_eq!(r.stats().frames_lost, 2);
    }

    #[test]
    fn overtaken_by_a_later_frame_after_grace() {
        let mut r = Reassembler::new(Default::default());
        r.start_display(0, 0);
        let t0 = Instant::now();
        // Frame 0 never arrives at all; frame 1 completes.
        let f = frame_bytes(800, 9);
        for (h, p) in fragment(&f, meta(1, FLAG_RECOVERY_POINT), 1000).unwrap() {
            r.push(&h, p, t0);
        }
        assert!(delivered_ids(&r.poll(t0 + Duration::from_millis(4))).is_empty());
        let ev = r.poll(t0 + Duration::from_millis(5));
        assert_eq!(
            ev[0],
            Event::Lost {
                display: 0,
                from: 0,
                to: 0
            }
        );
        // Recovery point lifts the gate.
        assert_eq!(delivered_ids(&ev), vec![1]);
        assert_eq!(r.stats().fragments_missing, 0);
    }

    #[test]
    fn consecutive_losses_merge_and_far_jump_resets() {
        let mut r = Reassembler::new(Default::default());
        r.start_display(0, 0);
        let t0 = Instant::now();
        let f = frame_bytes(500, 1);
        for (h, p) in fragment(&f, meta(100, FLAG_KEY), 1000).unwrap() {
            r.push(&h, p, t0);
        }
        // 100 is >= max_ahead (64) past 0: frames 0..=36 are given up at once, 37..=99 later.
        let ev = r.poll(t0 + Duration::from_millis(10));
        assert_eq!(
            ev[0],
            Event::Lost {
                display: 0,
                from: 0,
                to: 99
            }
        );
        assert_eq!(delivered_ids(&ev), vec![100]);
        assert_eq!(r.stats().frames_lost, 100);
    }

    #[test]
    fn inconsistent_fragments_lose_the_frame() {
        let mut r = Reassembler::new(Default::default());
        r.start_display(0, 0);
        let t0 = Instant::now();
        let f = frame_bytes(2_000, 1);
        let parts = fragment(&f, meta(0, FLAG_KEY), 1000).unwrap();
        r.push(&parts[0].0, parts[0].1, t0);
        let mut bad = parts[1].0;
        bad.frame_len = 2_001;
        r.push(&bad, parts[1].1, t0);
        let ev = r.poll(t0);
        assert_eq!(
            ev,
            vec![Event::Lost {
                display: 0,
                from: 0,
                to: 0
            }]
        );
        assert!(r.stats().fragments_invalid >= 1);
        // Oversized declared length is rejected outright.
        let mut huge = parts[0].0;
        huge.frame_id = 1;
        huge.frame_len = (MAX_FRAME_LEN + 1) as u32;
        let before = r.stats().fragments_invalid;
        r.push(&huge, parts[0].1, t0);
        assert_eq!(r.stats().fragments_invalid, before + 1);
    }

    #[test]
    fn displays_are_independent_and_ids_wrap() {
        let mut r = Reassembler::new(Default::default());
        let t0 = Instant::now();
        r.start_display(0, u32::MAX);
        r.start_display(1, 5);
        for (display, id) in [(0u8, u32::MAX), (1, 5), (0, 0), (1, 6)] {
            let f = frame_bytes(1_500, id as u8);
            let m = FrameMeta {
                display,
                ..meta(id, FLAG_KEY)
            };
            for (h, p) in fragment(&f, m, 1000).unwrap() {
                r.push(&h, p, t0);
            }
        }
        let ev = r.poll(t0);
        let got: Vec<(u8, u32)> = ev
            .iter()
            .filter_map(|e| match e {
                Event::Frame(f) => Some((f.display, f.frame_id)),
                _ => None,
            })
            .collect();
        assert_eq!(got, vec![(0, u32::MAX), (1, 5), (0, 0), (1, 6)]);
        assert_eq!(r.stats().frames_lost, 0);
    }

    #[test]
    fn datagram_loss_from_seq_gaps() {
        let mut r = Reassembler::new(Default::default());
        for seq in [1u64, 2, 4, 5, 8] {
            r.note_seq(seq);
        }
        let s = r.stats();
        assert_eq!(s.datagrams_expected, 8);
        assert_eq!(s.datagrams_received, 5);
        assert!((s.datagram_loss() - 3.0 / 8.0).abs() < 1e-9);
    }

    fn stall_config() -> ReassemblyConfig {
        ReassemblyConfig {
            first_frame_id: Some(0),
            frame_timeout: Duration::from_millis(80),
            rate_timeout: true,
            stall_tolerant: true,
            ..Default::default()
        }
    }

    /// b24: frame 0 of three fragments without its last one, at `t0`.
    fn head_missing_last(r: &mut Reassembler, t0: Instant) -> (VideoHeader, Vec<u8>) {
        let f = frame_bytes(3_000, 7);
        let parts = fragment(&f, meta(0, 0), 1000).unwrap();
        for (h, p) in &parts[..2] {
            r.push(h, p, t0);
        }
        (parts[2].0, parts[2].1.to_vec())
    }

    /// b24: the lane goes silent after the head's fragments: the head waits (no loss at 80 ms)
    /// and completes when the rest arrives 300 ms later.
    #[test]
    fn latency_b24_stall_tolerant_waits_for_a_silent_lane() {
        let mut r = Reassembler::new(stall_config());
        let t0 = Instant::now();
        let ms = |n: u64| t0 + Duration::from_millis(n);
        let (h, p) = head_missing_last(&mut r, t0);
        assert_eq!(r.next_deadline(), Some(ms(400)));
        assert!(r.poll(ms(300)).is_empty());
        r.push(&h, &p, ms(300));
        assert_eq!(delivered_ids(&r.poll(ms(300))), vec![0]);
        let s = r.stats();
        assert_eq!((s.frames_lost, s.stall_wait, s.stall_wait_max_ms), (0, 1, 300));
    }

    /// b24: something arrived after the head's last fragment (the sender moved on): the head is
    /// lost at its 80 ms timer, or by a complete later frame after the grace; a silent lane
    /// loses it exactly at `STALL_CAP`. `next_deadline` is the instant `release` acts on.
    #[test]
    fn latency_b24_stall_tolerant_loses_real_holes() {
        let lost0 = |ev: &[Event]| ev.iter().any(|e| matches!(e, Event::Lost { from: 0, .. }));
        let t0 = Instant::now();
        let ms = |n: u64| t0 + Duration::from_millis(n);
        let f1 = frame_bytes(3_000, 8);
        let parts1 = fragment(&f1, meta(1, 0), 1000).unwrap();
        // The next frame's first fragment only: the 80 ms timer.
        let mut r = Reassembler::new(stall_config());
        head_missing_last(&mut r, t0);
        r.push(&parts1[0].0, parts1[0].1, ms(16));
        assert_eq!(r.next_deadline(), Some(ms(80)));
        assert!(!lost0(&r.poll(ms(79))));
        assert!(lost0(&r.poll(ms(80))));
        // The next frame complete: overtaken after the grace.
        let mut r = Reassembler::new(stall_config());
        head_missing_last(&mut r, t0);
        for (h, p) in &parts1 {
            r.push(h, p, ms(16));
        }
        assert_eq!(r.next_deadline(), Some(ms(21)));
        assert!(lost0(&r.poll(ms(21))));
        // Silent: the stall cap.
        let mut r = Reassembler::new(stall_config());
        head_missing_last(&mut r, t0);
        assert_eq!(r.next_deadline(), Some(t0 + STALL_CAP));
        assert!(r.poll(t0 + STALL_CAP - Duration::from_millis(1)).is_empty());
        assert!(lost0(&r.poll(t0 + STALL_CAP)));
        assert_eq!(r.stats().frames_lost, 1);
    }

    /// b24: a frame read out of a stalled queue (after a 150 ms gap) changes neither the rate
    /// nor the peak, whether it took 0.5 ms or 3 ms; the same frame after a normal gap does.
    #[test]
    fn latency_b24_rate_skips_frames_after_a_stall() {
        let mut r = Reassembler::new(stall_config());
        let t0 = Instant::now();
        let push_over = |r: &mut Reassembler, id: u32, start: Instant, step_us: u64| {
            let f = frame_bytes(20_000, id as u8);
            for (i, (h, p)) in fragment(&f, meta(id, 0), 1000).unwrap().into_iter().enumerate() {
                r.push(&h, p, start + Duration::from_micros(step_us * i as u64));
            }
            r.poll(start + Duration::from_millis(20));
        };
        // 20 KB in 9.5 ms: about 2.1 KB/ms.
        push_over(&mut r, 0, t0, 500);
        let (rate, peak) = (r.rate, r.deliv_peak_kbps(t0 + Duration::from_millis(20)));
        assert!(rate.is_some() && peak > 0);
        let later = t0 + Duration::from_millis(160);
        push_over(&mut r, 1, later, 25);
        push_over(&mut r, 2, later + Duration::from_millis(170), 150);
        assert_eq!(r.rate, rate);
        assert_eq!(r.deliv_peak_kbps(later + Duration::from_millis(200)), peak);
        // 16.7 ms after the last datagram (the host's frame spacing): a sample.
        push_over(&mut r, 3, later + Duration::from_millis(190), 300);
        assert_ne!(r.rate, rate);
        assert_eq!(r.stats().frames_lost, 0);
    }
}

/// b30 `n` (B30-SPEC 1.3): the viewer's NACK rules on the reassembler.
#[cfg(test)]
mod b30_tests {
    use super::*;

    const RTT: Duration = Duration::from_millis(20);
    // nack_wait(20 ms) = 30 ms.
    const WAIT: Duration = Duration::from_millis(30);

    fn bytes(len: usize, seed: u8) -> Vec<u8> {
        (0..len)
            .map(|i| (i as u8).wrapping_mul(29).wrapping_add(seed))
            .collect()
    }

    fn meta(frame_id: u32, flags: u8) -> FrameMeta {
        FrameMeta {
            frame_id,
            flags,
            send_us: frame_id * 16_667,
            ..Default::default()
        }
    }

    fn live() -> Reassembler {
        Reassembler::new(ReassemblyConfig {
            first_frame_id: Some(0),
            frame_timeout: Duration::from_millis(80),
            rate_timeout: true,
            ..Default::default()
        })
    }

    fn ms(t0: Instant, n: u64) -> Instant {
        t0 + Duration::from_millis(n)
    }

    fn frames(ev: &[Event]) -> Vec<(u32, Vec<u8>, bool)> {
        ev.iter()
            .filter_map(|e| match e {
                Event::Frame(f) => Some((f.frame_id, f.data.clone(), f.retx_used)),
                _ => None,
            })
            .collect()
    }

    /// Frame 0 whole at t0, frame 1 (5 fragments) without 1 and 3 at t0 + 1 ms, frame 2 whole at
    /// t0 + 2 ms. Returns frame 1's bytes and its fragments.
    fn three_frames(r: &mut Reassembler, t0: Instant) -> (Vec<u8>, Vec<(VideoHeader, Vec<u8>)>) {
        let f0 = bytes(3000, 1);
        for (h, p) in fragment(&f0, meta(0, FLAG_KEY), 1000).unwrap() {
            r.push(&h, p, t0);
        }
        let f1 = bytes(5000, 2);
        let parts: Vec<(VideoHeader, Vec<u8>)> = fragment(&f1, meta(1, 0), 1000)
            .unwrap()
            .into_iter()
            .map(|(h, p)| (h, p.to_vec()))
            .collect();
        for (i, (h, p)) in parts.iter().enumerate() {
            if i != 1 && i != 3 {
                r.push(h, p, ms(t0, 1));
            }
        }
        let f2 = bytes(2000, 3);
        for (h, p) in fragment(&f2, meta(2, 0), 1000).unwrap() {
            r.push(&h, p, ms(t0, 2));
        }
        (f1, parts)
    }

    /// A hole qualifies 4 ms after the evidence (here the frame's last fragment); the frame
    /// then waits (neither overtaken nor timed out) and counts as settled, the retransmitted
    /// fragments complete it byte-identical, and it is never asked for twice.
    #[test]
    fn b30_viewer_nack_repaired_frame_reassembles_byte_identical() {
        let t0 = Instant::now();
        let mut r = live();
        let (f1, parts) = three_frames(&mut r, t0);
        assert!(r.nack_candidates(ms(t0, 4), RTT).is_empty());
        assert_eq!(r.nack_wake(), Some(ms(t0, 5)));
        let n = r.nack_candidates(ms(t0, 5), RTT);
        assert_eq!(n.len(), 1);
        assert_eq!((n[0].display, n[0].frame_id, n[0].frag_count), (0, 1, 5));
        assert_eq!(n[0].ranges.as_slice(), &[(1, 1), (3, 1)]);
        assert!(n[0].is_valid());
        assert_eq!(r.settled(0), Some(2));
        // Frame 2 completed at t0 + 2 ms: overtaken would lose frame 1 at t0 + 7 ms.
        let ev = r.poll(ms(t0, 20));
        assert_eq!(frames(&ev).iter().map(|f| f.0).collect::<Vec<_>>(), vec![0]);
        assert!(!ev.iter().any(|e| matches!(e, Event::Lost { .. })));
        assert_eq!(r.next_deadline(), Some(ms(t0, 5) + WAIT));
        assert!(r.nack_candidates(ms(t0, 20), RTT).is_empty());
        r.push_retx(parts[1].0, &parts[1].1, ms(t0, 21));
        assert!(frames(&r.poll(ms(t0, 21))).is_empty());
        r.push_retx(parts[3].0, &parts[3].1, ms(t0, 22));
        let got = frames(&r.poll(ms(t0, 22)));
        assert_eq!(got.iter().map(|f| f.0).collect::<Vec<_>>(), vec![1, 2]);
        assert_eq!(got[0].1, f1);
        assert!(got[0].2 && !got[1].2);
        // A retransmission of a released frame is late and dropped.
        r.push_retx(parts[1].0, &parts[1].1, ms(t0, 23));
        let s = r.stats();
        assert_eq!((s.nack_frames, s.retx_received, s.retx_late, s.retx_repaired), (1, 3, 1, 1));
        assert_eq!((s.frames_lost, s.nack_expired), (0, 0));
        assert_eq!(r.settled(0), Some(2));
        assert_eq!(r.next_deadline(), None);
    }

    /// Review: the viewer's latch counts a frame lost although a retransmission of it arrived,
    /// not a wait that simply expired.
    #[test]
    fn b30_viewer_nack_latch_counts_lost_retransmissions_only() {
        let t0 = Instant::now();
        let mut r = live();
        let (_, parts) = three_frames(&mut r, t0);
        let n = r.nack_candidates(ms(t0, 5), RTT);
        assert_eq!(n.len(), 1);
        // One of the two asked fragments is resent; the other never comes.
        r.push_retx(parts[1].0, &parts[1].1, ms(t0, 10));
        let ev = r.poll(ms(t0, 5) + WAIT);
        assert!(ev.iter().any(|e| matches!(e, Event::Lost { from: 1, .. })));
        assert_eq!((r.nack_expired_total(), r.nack_retx_lost_total()), (1, 1));
    }

    /// The wait ends at `now + nack_wait(rtt_p95)`; `next_deadline` says exactly that, and at
    /// that instant the b27 loss rule runs. The frame is never asked for (nor extended) again.
    #[test]
    fn b30_viewer_nack_deadline_never_extended_twice() {
        let t0 = Instant::now();
        let mut r = live();
        three_frames(&mut r, t0);
        // Armed, `release` itself asks for a head it would lose (overtaken at t0 + 7 ms).
        r.arm_nack(Some(RTT));
        assert!(r.poll(ms(t0, 7)).iter().all(|e| matches!(e, Event::Frame(_))));
        let until = ms(t0, 7) + WAIT;
        assert_eq!(r.next_deadline(), Some(until));
        let n = r.nack_candidates(ms(t0, 7), RTT);
        assert_eq!(n.len(), 1);
        assert_eq!(n[0].frame_id, 1);
        assert!(r.nack_candidates(ms(t0, 8), RTT).is_empty());
        assert!(r.poll(until - Duration::from_micros(1)).is_empty());
        assert_eq!(r.next_deadline(), Some(until));
        // Expired: lost (and frame 2 gated behind it), no second NACK, no new deadline.
        let ev = r.poll(until);
        assert_eq!(
            ev,
            vec![Event::Lost {
                display: 0,
                from: 1,
                to: 1
            }]
        );
        assert!(r.nack_candidates(until, RTT).is_empty());
        let s = r.stats();
        assert_eq!((s.nack_frames, s.nack_expired, s.frames_lost, s.frames_gated), (1, 1, 1, 1));
        assert_eq!(r.nack_expired_total(), 1);
        // The host sent nothing for it: no lost retransmission for the latch.
        assert_eq!(r.nack_retx_lost_total(), 0);
        assert_eq!(r.next_deadline(), None);
        // Disarmed (the default), the same loss is the b27 rule at t0 + 7 ms.
        let mut b27 = live();
        three_frames(&mut b27, t0);
        assert_eq!(b27.next_deadline(), Some(ms(t0, 7)));
        assert!(b27
            .poll(ms(t0, 7))
            .contains(&Event::Lost { display: 0, from: 1, to: 1 }));
    }

    /// No NACK above 90 ms of round trip or while the display waits for a key frame; FEC that
    /// can still complete a block asks nothing; a frame of which nothing came is asked for whole
    /// and rebuilt from its retransmission; more than 8 holes merge into 8 ranges.
    #[test]
    fn b30_viewer_nack_gates_fec_whole_frame_and_ranges() {
        let t0 = Instant::now();
        let mut r = live();
        three_frames(&mut r, t0);
        assert!(r.nack_candidates(ms(t0, 6), Duration::from_millis(91)).is_empty());
        assert_eq!(r.nack_wake(), None);
        r.force_recovery(0);
        assert!(r.nack_candidates(ms(t0, 6), RTT).is_empty());

        // Whole frame: 0 and 2 arrive, nothing of 1.
        let mut r = live();
        let f0 = bytes(1500, 4);
        for (h, p) in fragment(&f0, meta(0, FLAG_KEY), 1000).unwrap() {
            r.push(&h, p, t0);
        }
        let f1 = bytes(2500, 5);
        let parts1 = fragment(&f1, meta(1, 0), 1000).unwrap();
        let f2 = bytes(800, 6);
        for (h, p) in fragment(&f2, meta(2, 0), 1000).unwrap() {
            r.push(&h, p, ms(t0, 1));
        }
        assert!(r.nack_candidates(ms(t0, 4), RTT).is_empty());
        let n = r.nack_candidates(ms(t0, 5), RTT);
        assert_eq!(n.len(), 1);
        assert_eq!((n[0].frame_id, n[0].frag_count, n[0].ranges.len()), (1, 0, 0));
        assert!(n[0].is_valid());
        let got = frames(&r.poll(ms(t0, 20)));
        assert_eq!(got.iter().map(|f| f.0).collect::<Vec<_>>(), vec![0]);
        for (h, p) in &parts1 {
            r.push_retx(*h, p, ms(t0, 21));
        }
        let got = frames(&r.poll(ms(t0, 21)));
        assert_eq!(got.iter().map(|f| f.0).collect::<Vec<_>>(), vec![1, 2]);
        assert_eq!(got[0].1, f1);
        assert_eq!(r.stats().frames_lost, 0);

        // FEC: one block of 10 data shards with 2 parity. One hole: rebuilt, nothing asked.
        // Three holes: FEC cannot complete them, all three are asked for.
        for (lost, want) in [(vec![4usize], 0usize), (vec![1, 4, 7], 1)] {
            let mut r = live();
            let f = bytes(10_000, 7);
            let parts = fragment(&f, meta(0, FLAG_KEY), 1000).unwrap();
            let (shards, blocks) = fec::protect(parts, 20);
            assert_eq!(blocks, 1);
            let mut data_i = 0usize;
            for s in &shards {
                match s {
                    fec::Shard::Data(h, p) => {
                        if !lost.contains(&data_i) {
                            r.push(h, p, t0);
                        }
                        data_i += 1;
                    }
                    fec::Shard::Parity(h, p) => r.push_parity(h, p, t0),
                }
            }
            let n = r.nack_candidates(ms(t0, 4), RTT);
            assert_eq!(n.len(), want, "lost {lost:?}");
            if want == 1 {
                assert_eq!(n[0].ranges.as_slice(), &[(1, 1), (4, 1), (7, 1)]);
            } else {
                assert_eq!(frames(&r.poll(t0)).len(), 1);
            }
        }

        // Ten single holes in 30 fragments: 8 ranges, the closest ones merged, all covered.
        let holes: Vec<usize> = (0..10).map(|k| 1 + k * 3).collect();
        let ranges = nack_ranges(&holes);
        assert_eq!(ranges.len(), NACK_MAX_RANGES);
        for h in &holes {
            assert!(ranges
                .iter()
                .any(|&(s, l)| (s as usize..(s + l) as usize).contains(h)));
        }
        assert_eq!(nack_ranges(&[2, 3, 4, 9]).as_slice(), &[(2, 3), (9, 1)]);
    }
}