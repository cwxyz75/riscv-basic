//! R, the receive buffer (S9-SPEC 5.6): a ring addressed by sequence number from `RCV.NXT`, holding the in-order bytes the
//! application has not read and out-of-order ranges (at most `max_ranges(size)`, the farthest pruned). First copy wins;
//! nothing is stored beyond the reservation. The ring is the buffer's current size plus the window-scale slack
//! (`2^shift - 1` bytes, so that an advertised edge rounded up to the scale unit is backed), and it can grow.
//!
//! The ranges are a map of stream offsets (the low 32 bits of the bytes since the first one R was given, ordered as sequence
//! numbers are), so advancing `RCV.NXT` rewrites nothing, and an insert reads only the ranges it touches (`ranges_visited`
//! counts them): `O(log n + touched)`.
//!
//! **Memory** (FA11): the ring and the map's room for `max_ranges(size)` ranges are made together when the buffer is made or
//! grown, all or nothing, so `insert` allocates nothing and cannot be refused.
use crate::footprint::block_footprint;
use core::cmp::Ordering;
use core::ops::Bound::{Excluded, Included};
use falloc::fmap::{blocks_for, CHUNK};
use falloc::{ChunkVec, FMap, FVec};

/// The most out-of-order ranges a buffer of `cap` bytes keeps: one per KiB (the analogue of Linux charging each out-of-order
/// buffer to the receive buffer, so the bookkeeping stays under 2% of R), and never fewer than eight.
pub const fn max_ranges(cap: usize) -> usize {
    let n = cap / 1024;
    if n > 8 {
        n
    } else {
        8
    }
}

/// A stream offset as the map's key: compared as sequence numbers are (RFC 1982), which is a total order on offsets within
/// 2^31 of one another. Every range lies within a ring's length beyond `RCV.NXT`, and a ring is shorter than [`RING_MAX`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Off(u32);

impl Ord for Off {
    fn cmp(&self, o: &Off) -> Ordering {
        (self.0.wrapping_sub(o.0) as i32).cmp(&0)
    }
}
impl PartialOrd for Off {
    fn partial_cmp(&self, o: &Off) -> Option<Ordering> {
        Some(self.cmp(o))
    }
}

/// The range starting at the key and ending before the value.
type Ranges = FMap<Off, u32>;

/// A ring (size and slack) is shorter than this, so that the offsets in it have an order.
const RING_MAX: usize = 1 << 31;

/// What the room for `entries` ranges costs the heap ([`FMap::fit_for`]): its chunks, the list of the chunks in use and
/// the list of the spare ones (each with a slot a chunk), and the box of the latter.
pub const fn ranges_footprint(entries: usize) -> usize {
    type Chunk = FVec<(Off, u32)>;
    let blocks = blocks_for(entries);
    let slot = core::mem::size_of::<Chunk>();
    let leaf = ChunkVec::<Chunk>::LEAF;
    let list = if blocks <= leaf {
        block_footprint(blocks * slot)
    } else {
        // (a list past one block, a buffer of over 10 MiB: the head and leaves of a block each, and a page for the box
        // and the directories of the leaves)
        (1 + (blocks - leaf).div_ceil(leaf)) * block_footprint(leaf * slot)
            + block_footprint(crate::footprint::DIRECTORIES)
    };
    blocks * block_footprint(CHUNK * core::mem::size_of::<(Off, u32)>())
        + 2 * list
        + block_footprint(core::mem::size_of::<ChunkVec<Chunk>>())
}

/// The map's room for a buffer of `cap` bytes: all the ranges it may hold, or `None`.
fn range_room(cap: usize) -> Option<Ranges> {
    let mut m = Ranges::new();
    m.fit_for(max_ranges(cap)).ok()?;
    Some(m)
}

pub struct Reasm {
    buf: FVec<u8>,
    /// The buffer's size as advertised from; `buf.len()` is this plus the slack.
    nominal: usize,
    /// Ring index of the first unread in-order byte.
    head: usize,
    /// In-order bytes waiting to be read.
    ready: usize,
    /// The stream offset of `RCV.NXT`.
    base: u32,
    /// Out-of-order ranges as stream offsets `[start, end)`: disjoint and not touching (touching ones are merged), all
    /// beyond `base`.
    ranges: Ranges,
    /// Ranges the inserts have read.
    visited: u64,
}

/// What `insert` did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Inserted {
    /// New in-order bytes (`RCV.NXT` advances by this much).
    pub advanced: usize,
    /// The segment needed a range past the bound, was not nearer than the farthest, and was dropped.
    pub dropped_ooo: bool,
    /// The segment needed a range past the bound and was nearer than the farthest: that range was dropped for it.
    pub pruned_ooo: bool,
    /// It filled (part of) a hole: an ACK is sent at once.
    pub filled_hole: bool,
}

/// Copy `src` into the ring `buf` starting at index `at` (wrapping).
fn ring_write(buf: &mut [u8], at: usize, src: &[u8]) {
    let first = src.len().min(buf.len() - at);
    buf[at..at + first].copy_from_slice(&src[..first]);
    buf[..src.len() - first].copy_from_slice(&src[first..]);
}

/// Copy `out.len()` bytes from the ring `buf` starting at index `at` (wrapping).
fn ring_read(buf: &[u8], at: usize, out: &mut [u8]) {
    let first = out.len().min(buf.len() - at);
    out[..first].copy_from_slice(&buf[at..at + first]);
    let rest = out.len() - first;
    out[first..].copy_from_slice(&buf[..rest]);
}

impl Reasm {
    pub fn new(cap: usize) -> Reasm {
        Reasm::with_slack(cap, 0)
    }

    /// A buffer of `cap` bytes with `slack` more behind it for an edge that was rounded up.
    pub fn with_slack(cap: usize, slack: usize) -> Reasm {
        Reasm::try_with_slack(cap, slack).expect("the heap has room")
    }

    /// As [`Reasm::with_slack`], or `None` when the heap has no room for the ring and its ranges (or the ring would not be
    /// shorter than 2^31). A buffer of nothing allocates nothing.
    pub fn try_with_slack(cap: usize, slack: usize) -> Option<Reasm> {
        let ring = cap.checked_add(slack).filter(|&n| n < RING_MAX)?;
        let buf = crate::footprint::try_zeroed(ring)?;
        let ranges = if ring == 0 {
            Ranges::new()
        } else {
            range_room(cap)?
        };
        Some(Reasm {
            buf,
            nominal: cap,
            head: 0,
            ready: 0,
            base: 0,
            ranges,
            visited: 0,
        })
    }

    /// Give an empty buffer its ring (`cap` bytes and `slack` behind them), or `false` with nothing changed when the heap has no room. For a
    /// buffer made with `try_with_slack(0, 0)`, whose bytes are provided later; one that holds anything is left alone.
    pub fn provision(&mut self, cap: usize, slack: usize) -> bool {
        if self.ready != 0 || !self.ranges.is_empty() {
            return false;
        }
        let Some(made) = Reasm::try_with_slack(cap, slack) else {
            return false;
        };
        self.buf = made.buf;
        self.ranges = made.ranges;
        self.nominal = cap;
        self.head = 0;
        true
    }

    /// What the buffer costs the heap, charged whole when it is made: the ring's footprint and the room for the most ranges
    /// it can hold (`max_ranges` of the nominal size), so what a peer's segments can make us keep is inside the charge.
    pub fn charged(&self) -> usize {
        Reasm::charge_of(self.nominal, self.buf.len() - self.nominal)
    }

    /// The charge of a buffer of `cap` bytes with `slack` behind it ([`Reasm::charged`] before it is made).
    pub const fn charge_of(cap: usize, slack: usize) -> usize {
        if cap + slack == 0 {
            return 0;
        }
        crate::footprint::heap_footprint(cap + slack) + ranges_footprint(max_ranges(cap))
    }

    /// Start the stream offsets at `base`, on an empty buffer (a test's way to the wrap of the offsets).
    #[doc(hidden)]
    pub fn start_at(&mut self, base: u32) {
        if self.ready == 0 && self.ranges.is_empty() {
            self.base = base;
        }
    }

    /// The buffer's size (what the window is measured against); the ring is `physical()`.
    pub fn capacity(&self) -> usize {
        self.nominal
    }
    /// The bytes held for the ring, the slack included.
    pub fn physical(&self) -> usize {
        self.buf.len()
    }
    /// In-order bytes the application can read now.
    pub fn readable(&self) -> usize {
        self.ready
    }
    /// Free space measured from `RCV.NXT` against the buffer's size: the window we may advertise.
    pub fn free(&self) -> usize {
        self.nominal.saturating_sub(self.ready)
    }
    /// Write the out-of-order ranges, as `[start, end)` offsets from `RCV.NXT` (offset 0 is the next byte expected), in
    /// order, to `out`, as many as fit; returns how many there are.
    pub fn ooo_ranges(&self, out: &mut [(usize, usize)]) -> usize {
        for (slot, (&a, &b)) in out.iter_mut().zip(self.ranges.iter()) {
            *slot = (self.rel(a.0) as usize, self.rel(b) as usize);
        }
        self.ranges.len()
    }
    /// The offset from `RCV.NXT` of stream offset `x`.
    fn rel(&self, x: u32) -> u32 {
        x.wrapping_sub(self.base)
    }
    pub fn has_ooo(&self) -> bool {
        !self.ranges.is_empty()
    }
    /// How many ranges the inserts have read so far (a test's step count: an insert reads the ranges it touches).
    #[doc(hidden)]
    pub fn ranges_visited(&self) -> u64 {
        self.visited
    }

    /// Make the buffer `cap` bytes (never smaller): the ring is copied into a larger one, in order, so nothing moves relative
    /// to `RCV.NXT`, and the ranges move into room for the larger bound. All or nothing.
    pub fn grow(&mut self, cap: usize) -> bool {
        if cap <= self.nominal {
            return true;
        }
        let slack = self.buf.len() - self.nominal;
        let Some(ring) = cap.checked_add(slack).filter(|&n| n < RING_MAX) else {
            return false;
        };
        let Some(mut bigger) = crate::footprint::try_zeroed(ring) else {
            return false;
        };
        // (a map is remade only when the larger bound needs more blocks than it has)
        if !self.ranges.fits(max_ranges(cap)) {
            let Some(mut ranges) = range_room(cap) else {
                return false;
            };
            for (&a, &b) in self.ranges.iter() {
                // (room was made for more ranges than there are)
                if ranges.insert_reserved(a, b).is_err() {
                    return false;
                }
            }
            self.ranges = ranges;
        }
        let n = self.buf.len();
        ring_read(&self.buf, self.head, &mut bigger[..n]);
        self.buf = bigger;
        self.nominal = cap;
        self.head = 0;
        true
    }

    /// Store `data` that starts `off` bytes after `RCV.NXT` (0 for the next expected byte). Bytes beyond the ring are cut
    /// off; bytes already held (in order or in a range) are not replaced. Allocates nothing.
    pub fn insert(&mut self, off: usize, data: &[u8]) -> Inserted {
        let mut r = Inserted {
            advanced: 0,
            dropped_ooo: false,
            pruned_ooo: false,
            filled_hole: false,
        };
        let room = self.buf.len() - self.ready;
        if off >= room || data.is_empty() {
            return r;
        }
        let data = &data[..data.len().min(room - off)];
        // (offsets from RCV.NXT, all within the ring; `key` gives the map's form of one)
        let base = self.base;
        let key = |x: u32| Off(base.wrapping_add(x));
        let s = off as u32;
        let e = s + data.len() as u32;
        // the ranges this segment touches, and nothing else: the one before it if it reaches `s`, then those that start
        // inside the segment or at its end
        let mut pred = None;
        if let Some((&a, &b)) = self.ranges.range(..=key(s)).next_back() {
            self.visited += 1;
            let (a, b) = (self.rel(a.0), self.rel(b));
            if b >= s {
                pred = Some((a, b));
            }
        }
        if pred.is_some_and(|(_, b)| b >= e) {
            return r; // (all of it is held already)
        }
        let after = (Excluded(key(s)), Included(key(e)));
        let touches = pred.is_some() || self.ranges.range(after).next().is_some();
        // (every range starts beyond RCV.NXT, so only a segment at it makes in-order bytes)
        let in_order = s == 0;
        if !touches && !in_order && self.ranges.len() >= max_ranges(self.nominal) {
            // a new range past the bound: the farthest goes if this one is nearer to RCV.NXT, else this one is dropped
            self.visited += 1;
            let far = self.ranges.last_key_value().map(|(&a, _)| a);
            match far {
                Some(far) if s < self.rel(far.0) => {
                    self.ranges.remove(&far);
                    r.pruned_ooo = true;
                }
                _ => {
                    r.dropped_ooo = true;
                    return r;
                }
            }
        }
        // write the parts of [s, e) no range covers, and find what the merged range spans
        let origin = self.head + self.ready;
        let ring = self.buf.len();
        let put = |buf: &mut [u8], from: u32, to: u32| {
            let at = (origin + from as usize) % ring;
            ring_write(buf, at, &data[(from - s) as usize..(to - s) as usize]);
        };
        let (ms, mut me) = pred.map_or((s, e), |(a, b)| (a, b.max(e)));
        let mut cur = pred.map_or(s, |(_, b)| b.max(s));
        for (&a, &b) in self.ranges.range(after) {
            self.visited += 1;
            let (a, b) = (a.0.wrapping_sub(base), b.wrapping_sub(base));
            if cur < a.min(e) {
                put(&mut self.buf, cur, a.min(e));
            }
            cur = cur.max(b);
            me = me.max(b);
        }
        if cur < e {
            put(&mut self.buf, cur, e);
        }
        let had_ooo = !self.ranges.is_empty();
        // (the touched ranges are those starting in the merged span: the next one begins past its end)
        while let Some(k) = self.ranges.range(key(ms)..=key(me)).next().map(|(&k, _)| k) {
            self.ranges.remove(&k);
        }
        if in_order {
            // the merged range starts at RCV.NXT: it joins the ready bytes
            self.ready += me as usize;
            self.base = base.wrapping_add(me);
            r.advanced = me as usize;
            r.filled_hole = had_ooo;
        } else if self
            .ranges
            .insert_reserved(key(ms), base.wrapping_add(me))
            .is_err()
        {
            // (cannot happen: the room for `max_ranges` was made with the ring; the bytes are forgotten, and sent again)
            r.dropped_ooo = true;
        }
        r
    }

    /// Copy up to `out.len()` in-order bytes without removing them; returns how many.
    pub fn peek(&self, out: &mut [u8]) -> usize {
        let n = out.len().min(self.ready);
        ring_read(&self.buf, self.head, &mut out[..n]);
        n
    }

    /// Drop `n` in-order bytes the caller has taken (after `peek`).
    pub fn consume(&mut self, n: usize) {
        let n = n.min(self.ready);
        self.head = (self.head + n) % self.buf.len().max(1);
        self.ready -= n;
    }

    /// Copy up to `out.len()` in-order bytes out; returns how many.
    pub fn read(&mut self, out: &mut [u8]) -> usize {
        let n = self.peek(out);
        self.consume(n);
        n
    }
}
