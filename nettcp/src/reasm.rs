//! R, the receive buffer (S9-SPEC 5.6): a ring addressed by sequence number from `RCV.NXT`, holding the in-order bytes the
//! application has not read and out-of-order ranges (at most `max_ranges(size)`, the farthest pruned). First copy wins;
//! nothing is stored beyond the reservation. The ring is the buffer's current size plus the window-scale slack
//! (`2^shift - 1` bytes, so that an advertised edge rounded up to the scale unit is backed), and it can grow.
//!
//! The ranges are a map of absolute stream offsets (bytes since the first one R was given), so advancing `RCV.NXT` rewrites
//! nothing, and an insert reads only the ranges it touches (`ranges_visited` counts them): `O(log n + touched)`.
use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use core::ops::Bound::{Excluded, Included};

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

/// What one out-of-order range costs the heap: a slot of an ordered map of two `u32`s (the node shared over its fill and the nodes above:
/// the owner's `btree_slot_bytes(8)`).
pub const RANGE_SLOT_BYTES: usize = 48;

pub struct Reasm {
    buf: Vec<u8>,
    /// The buffer's size as advertised from; `buf.len()` is this plus the slack.
    nominal: usize,
    /// Ring index of the first unread in-order byte.
    head: usize,
    /// In-order bytes waiting to be read.
    ready: usize,
    /// The absolute offset of `RCV.NXT`.
    base: u64,
    /// Out-of-order ranges as absolute `[start, end)`: disjoint and not touching (touching ones are merged), all beyond `base`.
    ranges: BTreeMap<u64, u64>,
    /// Ranges the inserts have read.
    visited: u64,
    /// The probe of the heap asked before a new range is kept (`None`: no probe).
    room: Option<crate::room::NodeRoom>,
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

    /// As [`Reasm::with_slack`], or `None` when the heap has no room for the ring.
    pub fn try_with_slack(cap: usize, slack: usize) -> Option<Reasm> {
        Some(Reasm {
            buf: crate::footprint::try_zeroed(cap + slack)?,
            nominal: cap,
            head: 0,
            ready: 0,
            base: 0,
            ranges: BTreeMap::new(),
            visited: 0,
            room: None,
        })
    }

    /// Ask this probe before a new out-of-order range is kept: a heap with no room for it drops the segment (counted as dropped), as one
    /// past the bound.
    pub fn set_room(&mut self, room: Option<crate::room::NodeRoom>) {
        self.room = room;
    }

    /// Give an empty buffer its ring (`cap` bytes and `slack` behind them), or `false` with nothing changed when the heap has no room. For a
    /// buffer made with `try_with_slack(0, 0)`, whose bytes are provided later; one that holds anything is left alone.
    pub fn provision(&mut self, cap: usize, slack: usize) -> bool {
        if self.ready != 0 || !self.ranges.is_empty() {
            return false;
        }
        let Some(buf) = crate::footprint::try_zeroed(cap + slack) else {
            return false;
        };
        self.buf = buf;
        self.nominal = cap;
        self.head = 0;
        true
    }

    /// What the buffer costs the heap, charged whole when it is made: the ring's footprint and the most the out-of-order ranges can hold
    /// (`max_ranges` of the nominal size, a B-tree slot each), so what a peer's segments can make us keep is inside the charge.
    pub fn charged(&self) -> usize {
        Reasm::charge_of(self.nominal, self.buf.len() - self.nominal)
    }

    /// The charge of a buffer of `cap` bytes with `slack` behind it ([`Reasm::charged`] before it is made).
    pub const fn charge_of(cap: usize, slack: usize) -> usize {
        crate::footprint::heap_footprint(cap + slack) + max_ranges(cap) * RANGE_SLOT_BYTES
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
    /// The out-of-order ranges as `[start, end)` offsets from `RCV.NXT` (offset 0 is the next byte expected), in order.
    pub fn ooo_ranges(&self) -> Vec<(usize, usize)> {
        self.ranges
            .iter()
            .map(|(&a, &b)| ((a - self.base) as usize, (b - self.base) as usize))
            .collect()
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
    /// to `RCV.NXT` and the ranges are unchanged.
    pub fn grow(&mut self, cap: usize) -> bool {
        if cap <= self.nominal {
            return true;
        }
        let slack = self.buf.len() - self.nominal;
        let Some(mut bigger) = crate::footprint::try_zeroed(cap + slack) else {
            return false;
        };
        let n = self.buf.len();
        ring_read(&self.buf, self.head, &mut bigger[..n]);
        self.buf = bigger;
        self.nominal = cap;
        self.head = 0;
        true
    }

    fn at(&self, off_from_nxt: usize) -> usize {
        (self.head + self.ready + off_from_nxt) % self.buf.len().max(1)
    }

    /// Store `data` that starts `off` bytes after `RCV.NXT` (0 for the next expected byte). Bytes beyond the ring are cut
    /// off; bytes already held (in order or in a range) are not replaced.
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
        let s = self.base + off as u64;
        let e = s + data.len() as u64;
        // the ranges this segment touches, and nothing else: the one before it if it reaches `s`, then those that start
        // inside the segment or at its end
        let mut touched: Vec<(u64, u64)> = Vec::new();
        // (the rows it can touch are counted first, so that the lists are made with room or the segment is dropped: no allocation aborts)
        let reach = self
            .ranges
            .range((Excluded(s), Included(e)))
            .count()
            .saturating_add(1);
        let mut parts: Vec<(u64, u64)> = Vec::new();
        if touched.try_reserve_exact(reach).is_err() || parts.try_reserve_exact(reach + 1).is_err()
        {
            r.dropped_ooo = true;
            return r;
        }
        if let Some((&a, &b)) = self.ranges.range(..=s).next_back() {
            self.visited += 1;
            if b >= s {
                touched.push((a, b));
            }
        }
        for (&a, &b) in self.ranges.range((Excluded(s), Included(e))) {
            self.visited += 1;
            touched.push((a, b));
        }
        // the parts of [s, e) no range covers
        let mut cur = s;
        for &(a, b) in &touched {
            let upto = a.min(e);
            if cur < upto {
                parts.push((cur, upto));
            }
            cur = cur.max(b);
        }
        if cur < e {
            parts.push((cur, e));
        }
        if parts.is_empty() {
            return r;
        }
        let ms = touched.first().map_or(s, |t| t.0.min(s));
        let me = touched.last().map_or(e, |t| t.1.max(e));
        // the range count after: the touched ones merge into one, which is not counted if it starts at RCV.NXT (it is ready)
        let in_order = ms == self.base;
        // a range kept is a row the map may have to allocate a node for: asked of the heap before anything changes
        if !in_order && !crate::room::tree_room(self.room, 16, self.ranges.len()) {
            r.dropped_ooo = true;
            return r;
        }
        if touched.is_empty() && !in_order && self.ranges.len() >= max_ranges(self.nominal) {
            // a new range past the bound: the farthest goes if this one is nearer to RCV.NXT, else this one is dropped
            self.visited += 1;
            let far = self.ranges.last_key_value().map(|(&a, _)| a);
            match far {
                Some(far) if s < far => {
                    self.ranges.remove(&far);
                    r.pruned_ooo = true;
                }
                _ => {
                    r.dropped_ooo = true;
                    return r;
                }
            }
        }
        for &(a, b) in &parts {
            let at = self.at((a - self.base) as usize);
            ring_write(&mut self.buf, at, &data[(a - s) as usize..(b - s) as usize]);
        }
        let had_ooo = !self.ranges.is_empty();
        for &(a, _) in &touched {
            self.ranges.remove(&a);
        }
        if in_order {
            // the merged range starts at RCV.NXT: it joins the ready bytes
            let n = (me - self.base) as usize;
            self.ready += n;
            self.base = me;
            r.advanced = n;
            r.filled_hole = had_ooo;
        } else {
            self.ranges.insert(ms, me);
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
