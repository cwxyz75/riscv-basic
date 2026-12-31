//! An ordered map with **fallible growth** (KT9, T177): the `PageMap` idea with keys. A `BTreeMap` allocates a node inside `insert` and cannot
//! say no; this map allocates only in `reserve`, which can, so the kernel decides whether it has the room *before* it commits to anything, and
//! the step that follows (`insert_reserved`) allocates nothing.
//!
//! Layout: an outer `Vec` of chunks, each a sorted `Vec<(K, V)>` made once with room for `CHUNK` entries and never grown. A lookup is two binary
//! searches. An insert into a full chunk splits it into a spare chunk; a removal that empties a chunk, or leaves two neighbours that fit in
//! one, gives a chunk back to the spare list (which keeps one: the rest are dropped), so **removal never allocates**. Chunks are never empty.
//! What removals leave in the vectors' capacity is given back by `trim` (and by the next `reserve`): the owner calls it where an allocation may
//! be made, so a map that shrank holds what `entry_bytes` charges its entries (T254). `forbid(unsafe_code)`.

#![allow(
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::unreachable
)] // INVARIANT: chunk and entry indices come from the map's own searches over non-empty chunks; counts are bounded by memory; a one-element vector is a one-element box

use crate::chunkvec::ChunkVec;
use crate::fbox::FBox;
use crate::NoMemory;
use alloc::vec::Vec;
use core::borrow::Borrow;
use core::ops::{Bound, RangeBounds};

/// Entries per chunk.
pub const CHUNK: usize = 16;
/// The room [`FMap::trim`] keeps whatever removals did: the outer vector and the spare list are cut back only when they hold more than this and
/// more than twice their length. (`reserve(n)` is for any `n`: it makes the room in as many chunks as it takes.)
pub const MAX_RESERVE: usize = 4;

/// The geometry an entry's heap share is priced from (the pricing itself is the owner's policy: the kernel's is `kcore::fmap::entry_bytes`, by its
/// allocator's size classes). A map of `n` entries keeps at most `4n / CHUNK + 1` chunks (`remove` merges neighbours that fit in half a chunk; a
/// split leaves two halves), each a block of [`chunk_block_bytes`]`(entry)` bytes and, in the outer vector (which at most doubles: `trim` keeps its room within twice the chunks, `MAX_RESERVE`
/// and one slot for each spare chunk; the spare chunks themselves are the room reserved and not yet used, see `kcore::fmap::entry_bytes`), [`OUTER_SLOT_BYTES`]. So an entry's share is `(price(chunk_block_bytes(entry))
/// + OUTER_SLOT_BYTES).div_ceil(CHUNK_SHARE)`.
pub const fn chunk_block_bytes(entry: usize) -> usize {
    CHUNK * entry
}

/// What a chunk costs in the outer vector at most: two slots (see [`chunk_block_bytes`]).
pub const OUTER_SLOT_BYTES: usize = 2 * core::mem::size_of::<Vec<()>>();

/// The divisor of a chunk's cost: a map of `n` entries keeps at most `4n / CHUNK + 1` chunks, so `CHUNK / 4` entries share one.
pub const CHUNK_SHARE: usize = CHUNK / 4;

/// The blocks (chunks in use plus spare ones) a map of up to `entries` entries needs at most so that no insert ever has to allocate a chunk: the
/// chunk count bound of [`entry_bytes`] (`4n / CHUNK + 1`) and one more for the split an insert makes before it counts.
pub const fn blocks_for(entries: usize) -> usize {
    entries.div_ceil(CHUNK / 4).saturating_add(2)
}

/// The entries every `FMap` iteration has stepped over on this thread since it began (feature `count-visits`, host tests): a lookup (`get`,
/// `range`'s start, `remove`) is a binary search and steps over none, a walk steps over every entry it passes. Per thread, not per process: the
/// tests of one binary run in parallel threads, and another test's walk must not count in this one's window.
#[cfg(feature = "count-visits")]
mod count {
    extern crate std;
    std::thread_local! {
        pub static VISITS: core::cell::Cell<u64> = const { core::cell::Cell::new(0) };
    }
}

/// See [`count::VISITS`].
#[cfg(feature = "count-visits")]
pub fn visits() -> u64 {
    count::VISITS.with(core::cell::Cell::get)
}

#[inline(always)]
fn visit() {
    #[cfg(feature = "count-visits")]
    count::VISITS.with(|c| c.set(c.get().wrapping_add(1)));
}

/// An ordered map from `K` to `V` whose allocations are all in `reserve`.
#[derive(Debug)]
pub struct FMap<K, V> {
    /// The chunks in key order: the list itself in blocks of the stated order (OD227 point 7), so a map of a hundred thousand entries asks for
    /// no block above 64 KiB.
    chunks: ChunkVec<Vec<(K, V)>>,
    /// Empty chunks with room for `CHUNK` entries, for splits and the first insert.
    spare: Spares<K, V>,
    len: usize,
    /// Inserts that found no reserved room (a bug in the caller: the audits read it).
    short: u32,
    /// The blocks (chunks in use plus spares) the map keeps, whatever removals do ([`FMap::fit_for`]): `0` for a map whose owner promises nothing.
    floor: u32,
}

impl<K, V> Default for FMap<K, V> {
    fn default() -> Self {
        FMap::new()
    }
}

/// A position: chunk and index in it. `(chunks.len(), 0)` is the end.
type Pos = (usize, usize);

impl<K, V> FMap<K, V> {
    pub const fn new() -> FMap<K, V> {
        FMap {
            chunks: ChunkVec::new(),
            spare: Spares(None),
            len: 0,
            short: 0,
            floor: 0,
        }
    }
}

impl<K: Ord, V> FMap<K, V> {
    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The blocks the map keeps ([`FMap::fit_for`]).
    fn floor(&self) -> usize {
        self.floor as usize
    }

    /// Inserts that went on without reserved room (zero in a correct kernel).
    pub fn short_inserts(&self) -> u32 {
        self.short
    }

    /// The largest block it holds, in bytes (the tests hold it to `chunkvec::BLOCK_BYTES`, OD227 point 7): the list of chunks, a chunk, the
    /// spare list.
    pub fn largest_block(&self) -> usize {
        let entry = core::mem::size_of::<(K, V)>();
        let mut most = self.chunks.largest_block().max(self.spare.largest_block());
        for c in self.chunks.iter().chain(self.spare.iter()) {
            most = most.max(c.capacity().saturating_mul(entry));
        }
        most
    }

    /// The bytes the map's blocks hold as the caller's allocator charges them (`charge(n)`: what a block of `n` bytes costs): its chunks in use
    /// and spare, the list of chunks and the spare list. Not what the keys and values own.
    pub fn heap_bytes_with(&self, charge: impl Fn(u64) -> u64) -> u64 {
        let chunk = (CHUNK.saturating_mul(core::mem::size_of::<(K, V)>())) as u64;
        let blocks = self.chunks.len().saturating_add(self.spare.len()) as u64;
        let mut b = charge(chunk)
            .saturating_mul(blocks)
            .saturating_add(self.chunks.heap_bytes_with(&charge));
        if let Some(l) = self.spare.0.as_ref() {
            b = b
                .saturating_add(charge(core::mem::size_of::<SpareList<K, V>>() as u64))
                .saturating_add(l.heap_bytes_with(&charge));
        }
        b
    }

    /// Chunks in use (a test reads it: the bound is `4 * len / CHUNK + 1`).
    pub fn chunk_count(&self) -> usize {
        self.chunks.len()
    }

    /// Make sure the next `n` inserts cannot fail and allocate nothing (`n` of any size: the room is made chunk by chunk, so one operation reserves
    /// what it needs). On failure what was made stays as room and the entries are as they were.
    pub fn reserve(&mut self, n: usize) -> Result<(), NoMemory> {
        // (room removals left beyond what the model charges goes first: this is a place that may allocate)
        self.trim();
        // (the outer vector and the spare list have room for a split of each of the `n` inserts)
        self.chunks.try_reserve(n)?;
        // (the spare list: room for the `n` chunks, and for the one `give_back` keeps)
        self.spare
            .try_reserve(n.max(1).saturating_sub(self.spare.len()))?;
        while self.spare.len() < n {
            let mut c: Vec<(K, V)> = Vec::new();
            c.try_reserve_exact(CHUNK).map_err(|_| NoMemory)?;
            self.spare.push(c); // (room was reserved above)
        }
        Ok(())
    }

    /// Is room made for the next `n` inserts (what `reserve(n)` makes), so that they allocate nothing? Allocates nothing itself (a caller under a lock
    /// asks it and leaves the reserve to a path that may allocate).
    pub fn has_room(&self, n: usize) -> bool {
        self.spare.len() >= n && self.chunks.capacity().saturating_sub(self.chunks.len()) >= n
    }

    /// Make the map able to take up to `entries` entries **with no allocation at all**, for as long as it is kept so: the blocks (chunks in use plus spares)
    /// are at least [`blocks_for`]`(entries)` and removals keep them (a removal that frees a chunk keeps it as a spare while the map is below the floor). So
    /// a caller that has promised `entries` and made room here may insert, remove and insert again (the moves between maps of an expiry, under a spin lock, in an
    /// interrupt) and never allocates, where `reserve` promises only the next few inserts. A smaller `entries` than before **lowers** the floor and gives the
    /// spares beyond it back (a free, no allocation). The call that grows it may allocate and can say no: nothing about the entries changes then.
    pub fn fit_for(&mut self, entries: usize) -> Result<(), NoMemory> {
        let want = blocks_for(entries);
        if want <= self.floor() {
            self.lower_for(entries);
            return Ok(());
        }
        self.chunks
            .try_reserve(want.saturating_sub(self.chunks.len()))?;
        self.spare
            .try_reserve(want.saturating_sub(self.spare.len()))?;
        while self.chunks.len() + self.spare.len() < want {
            let mut c: Vec<(K, V)> = Vec::new();
            c.try_reserve_exact(CHUNK).map_err(|_| NoMemory)?;
            self.spare.push(c); // (room was reserved above)
        }
        self.floor = u32::try_from(want).unwrap_or(u32::MAX);
        Ok(())
    }

    /// Is the map kept able to take `entries` entries with no allocation at all ([`FMap::fit_for`] of at least that many was made, and not lowered below it
    /// since)? Allocates nothing: a caller under a lock asks it, and leaves the `fit_for` to a path that may allocate.
    pub fn fits(&self, entries: usize) -> bool {
        self.floor() >= blocks_for(entries)
    }

    /// The lowering half of [`FMap::fit_for`]: the floor is the one `entries` needs if that is less than it was, and the spares beyond it are freed (one is
    /// kept). **Never allocates**, so a removal's caller (under a spin lock, in an interrupt) may make it.
    pub fn lower_for(&mut self, entries: usize) {
        let want = blocks_for(entries);
        if want < self.floor() {
            self.floor = u32::try_from(want).unwrap_or(u32::MAX);
        }
        while self.chunks.len() + self.spare.len() > self.floor() && self.spare.len() > 1 {
            self.spare.pop();
        }
    }

    /// `reserve(1)` and then the insert. Returns the value the key had.
    pub fn try_insert(&mut self, k: K, v: V) -> Result<Option<V>, NoMemory> {
        self.reserve(1)?;
        self.insert_reserved(k, v)
    }

    /// Insert using room `reserve` promised. **Never allocates**: an insert that needs a chunk or a slot of the outer list the reserve did not
    /// make is a bug in the caller (`debug_assert!`), and in release it is `Err(NoMemory)` with the map as it was (the entry is dropped; `short_inserts`
    /// counts the miss, which the audits read). Returns the value the key had.
    pub fn insert_reserved(&mut self, k: K, v: V) -> Result<Option<V>, NoMemory> {
        let Some(ci) = self.chunk_for(&k) else {
            // no chunks yet: the first one
            if !self.has_room(1) {
                return Err(self.missed());
            }
            let Some(mut c) = self.spare.pop() else {
                return Err(self.missed());
            };
            c.push((k, v));
            self.chunks.try_push(c)?; // (room was checked above)
            self.len += 1;
            return Ok(None);
        };
        let chunk = &mut self.chunks[ci];
        match chunk.binary_search_by(|e| e.0.cmp(&k)) {
            Ok(i) => Ok(Some(core::mem::replace(&mut chunk[i].1, v))),
            Err(i) => {
                if chunk.len() < CHUNK {
                    chunk.insert(i, (k, v)); // (room in the chunk: no allocation)
                    self.len += 1;
                    return Ok(None);
                }
                // split: the upper half goes to a spare chunk placed after this one
                if !self.has_room(1) {
                    return Err(self.missed());
                }
                let Some(mut upper) = self.spare.pop() else {
                    return Err(self.missed());
                };
                self.len += 1;
                let chunk = &mut self.chunks[ci];
                let half = CHUNK / 2;
                upper.extend(chunk.drain(half..));
                if i <= half {
                    chunk.insert(i, (k, v));
                } else {
                    upper.insert(i - half, (k, v));
                }
                self.chunks.try_insert(ci + 1, upper)?; // (room was checked above)
                Ok(None)
            }
        }
    }

    /// An insert found no reserved room: a bug in the caller. Counted for the audits, and loud in a debug build.
    fn missed(&mut self) -> NoMemory {
        self.short = self.short.saturating_add(1);
        debug_assert!(false, "FMap::insert_reserved without a reserve");
        NoMemory
    }

    /// The chunk whose range holds or should hold `k`: the first whose last key is at least `k`, else the last chunk.
    fn chunk_for<Q: Ord + ?Sized>(&self, k: &Q) -> Option<usize>
    where
        K: Borrow<Q>,
    {
        if self.chunks.is_empty() {
            return None;
        }
        let ci = self
            .chunks
            .partition_point(|c| c.last().is_some_and(|e| e.0.borrow() < k));
        Some(ci.min(self.chunks.len() - 1))
    }

    /// First position whose key is `>= k` (`strict`: `> k`), `k` a borrowed form of the key.
    fn bound_pos<Q: Ord + ?Sized>(&self, k: &Q, strict: bool) -> Pos
    where
        K: Borrow<Q>,
    {
        let ci = self.chunks.partition_point(|c| {
            c.last().is_some_and(|e| {
                if strict {
                    e.0.borrow() <= k
                } else {
                    e.0.borrow() < k
                }
            })
        });
        // (past the last chunk said without a lookup: the table's out-of-line path costs a call, KT5)
        if ci >= self.chunks.len() {
            return (self.chunks.len(), 0);
        }
        match self.chunks.get(ci) {
            None => (self.chunks.len(), 0),
            Some(c) => (
                ci,
                c.partition_point(|e| {
                    if strict {
                        e.0.borrow() <= k
                    } else {
                        e.0.borrow() < k
                    }
                }),
            ),
        }
    }

    fn find<Q: Ord + ?Sized>(&self, k: &Q) -> Option<(usize, usize)>
    where
        K: Borrow<Q>,
    {
        let ci = self.chunk_for(k)?;
        let i = self
            .chunks
            .get(ci)?
            .binary_search_by(|e| e.0.borrow().cmp(k))
            .ok()?;
        Some((ci, i))
    }

    /// The value for `k`, found by a borrowed form of the key (`map.get(&[1u8, 2][..])` for a map keyed by `FVec<u8>`), as `BTreeMap::get`.
    pub fn get<Q: Ord + ?Sized>(&self, k: &Q) -> Option<&V>
    where
        K: Borrow<Q>,
    {
        let (c, i) = self.find(k)?;
        Some(&self.chunks[c][i].1)
    }

    pub fn get_mut<Q: Ord + ?Sized>(&mut self, k: &Q) -> Option<&mut V>
    where
        K: Borrow<Q>,
    {
        let (c, i) = self.find(k)?;
        Some(&mut self.chunks[c][i].1)
    }

    pub fn contains_key<Q: Ord + ?Sized>(&self, k: &Q) -> bool
    where
        K: Borrow<Q>,
    {
        self.find(k).is_some()
    }

    /// Remove `k`. Never allocates. Not O(log n) overall: the search is O(log n), the shift inside the chunk at most `CHUNK` entries, and a removal that
    /// frees or merges a chunk shifts the list of chunks too, O(n / CHUNK) (the commit message of 36212b4e said "O(log n) removal": this is the cost).
    pub fn remove<Q: Ord + ?Sized>(&mut self, k: &Q) -> Option<V>
    where
        K: Borrow<Q>,
    {
        let (ci, i) = self.find(k)?;
        let (_, v) = self.chunks[ci].remove(i);
        self.len -= 1;
        if self.chunks[ci].is_empty() {
            if let Some(c) = self.chunks.remove(ci) {
                self.give_back(c);
            }
        } else {
            self.merge_at(ci);
        }
        Some(v)
    }

    /// `remove`, the value dropped in place (nothing is returned: a large value is not moved through the caller's frame, KT13).
    pub fn discard<Q: Ord + ?Sized>(&mut self, k: &Q)
    where
        K: Borrow<Q>,
    {
        let _ = self.remove(k);
    }

    /// Merge chunk `ci` with a neighbour when both fit in half a chunk (keeps the chunk count within 4n / CHUNK + 1). A frame of its own (KT13).
    #[inline(never)]
    fn merge_at(&mut self, ci: usize) {
        let half = CHUNK / 2;
        if ci + 1 < self.chunks.len() && self.chunks[ci].len() + self.chunks[ci + 1].len() <= half {
            if let Some(mut next) = self.chunks.remove(ci + 1) {
                self.chunks[ci].append(&mut next);
                self.give_back(next);
            }
        } else if ci > 0 && self.chunks[ci - 1].len() + self.chunks[ci].len() <= half {
            if let Some(mut cur) = self.chunks.remove(ci) {
                self.chunks[ci - 1].append(&mut cur);
                self.give_back(cur);
            }
        }
    }

    fn give_back(&mut self, mut c: Vec<(K, V)>) {
        c.clear();
        // (one spare is kept, the rest dropped, so a map that shrank does not keep the chunks of its peak; a spare a `reserve` made is never
        // dropped here, so its promise holds; freeing allocates nothing)
        if (self.spare.is_empty() || self.chunks.len() + self.spare.len() < self.floor())
            && self.spare.len() < self.spare.capacity()
        {
            self.spare.push(c);
        }
    }

    /// Give back the room removals left in the outer vector and the spare list: each is cut to its length and `MAX_RESERVE` when it has more
    /// than that and more than twice its length (T254: so the map holds what `entry_bytes` charges its entries and its owner's record). A pending reservation of up to
    /// `MAX_RESERVE` inserts is kept. **It may allocate** (the smaller vector), so it is not part of a removal (KT9): the owner calls it after
    /// removals, where an allocation may be made. Best effort and never fails: if the smaller vector cannot be had, the room stays until the next
    /// `trim` or `reserve`.
    pub fn trim(&mut self) {
        let floor = self.floor();
        // (the outer list keeps a slot for a split of every spare chunk a `reserve` made: `reserve(n)` for n above `MAX_RESERVE` is not cut back by a later
        // `trim` or `reserve(1)`)
        self.chunks.trim(
            MAX_RESERVE
                .max(floor.saturating_sub(self.chunks.len()))
                .max(self.spare.len()),
        );
        self.spare
            .trim(MAX_RESERVE.max(floor.saturating_sub(self.spare.len())));
    }

    /// Change the key of an entry in place (never allocates). `new` must keep the order: it lies between the keys on either side of `old`, as when
    /// a region's start moves up inside its own gap. Returns false (nothing changed) if `old` is absent or `new` would break the order.
    pub fn rekey<Q: Ord + ?Sized>(&mut self, old: &Q, new: K) -> bool
    where
        K: Borrow<Q>,
    {
        let Some((ci, i)) = self.find(old) else {
            return false;
        };
        let prev = if i > 0 {
            self.chunks[ci].get(i - 1).map(|e| &e.0)
        } else if ci > 0 {
            self.chunks[ci - 1].last().map(|e| &e.0)
        } else {
            None
        };
        let next = self.chunks[ci].get(i + 1).map(|e| &e.0).or_else(|| {
            self.chunks
                .get(ci + 1)
                .and_then(|c| c.first())
                .map(|e| &e.0)
        });
        if prev.is_some_and(|p| *p >= new) || next.is_some_and(|n| *n <= new) {
            return false;
        }
        self.chunks[ci][i].0 = new;
        true
    }

    /// Every entry, mutably, in key order.
    pub fn iter_mut(&mut self) -> impl Iterator<Item = (&K, &mut V)> {
        self.chunks.iter_mut().flat_map(|c| {
            c.iter_mut().map(|e| {
                visit();
                (&e.0, &mut e.1)
            })
        })
    }

    pub fn values_mut(&mut self) -> impl Iterator<Item = &mut V> {
        self.iter_mut().map(|(_, v)| v)
    }

    pub fn clear(&mut self) {
        while let Some(c) = self.chunks.pop() {
            self.give_back(c);
        }
        self.len = 0;
    }

    pub fn iter(&self) -> Range<'_, K, V> {
        self.range(..)
    }

    pub fn keys(&self) -> impl DoubleEndedIterator<Item = &K> {
        self.iter().map(|(k, _)| k)
    }

    pub fn values(&self) -> impl DoubleEndedIterator<Item = &V> {
        self.iter().map(|(_, v)| v)
    }

    pub fn first_key_value(&self) -> Option<(&K, &V)> {
        self.chunks.first()?.first().map(|e| (&e.0, &e.1))
    }

    pub fn last_key_value(&self) -> Option<(&K, &V)> {
        self.chunks.last()?.last().map(|e| (&e.0, &e.1))
    }

    /// Entries whose keys lie in `r`, in key order (double-ended).
    pub fn range<R: RangeBounds<K>>(&self, r: R) -> Range<'_, K, V> {
        let front = match r.start_bound() {
            Bound::Unbounded => (0, 0),
            Bound::Included(k) => self.bound_pos(k, false),
            Bound::Excluded(k) => self.bound_pos(k, true),
        };
        let back = match r.end_bound() {
            Bound::Unbounded => (self.chunks.len(), 0),
            Bound::Included(k) => self.bound_pos(k, true),
            Bound::Excluded(k) => self.bound_pos(k, false),
        };
        // (an inverted range is empty)
        let back = if back < front { front } else { back };
        Range {
            map: self,
            front,
            back,
        }
    }
}

/// The impl of `range_from` (kept beside `range`).
impl<K: Ord, V> FMap<K, V> {
    /// Entries from `from` to the end, in key order, where `from` is a bound on a **borrowed** form of the key (`Excluded(&b"abc"[..])` for a map keyed by
    /// `FVec<u8>`): a search to the first entry, not a walk from the start. (`range` takes bounds of the key type itself, which an owned key cannot make
    /// without an allocation.)
    pub fn range_from<Q: Ord + ?Sized>(&self, from: Bound<&Q>) -> Range<'_, K, V>
    where
        K: Borrow<Q>,
    {
        let front = match from {
            Bound::Unbounded => (0, 0),
            Bound::Included(k) => self.bound_pos(k, false),
            Bound::Excluded(k) => self.bound_pos(k, true),
        };
        Range {
            map: self,
            front,
            back: (self.chunks.len(), 0),
        }
    }
}

/// The iterator of `range` and `iter`.
pub struct Range<'a, K, V> {
    map: &'a FMap<K, V>,
    front: Pos,
    back: Pos,
}

impl<'a, K, V> Iterator for Range<'a, K, V> {
    type Item = (&'a K, &'a V);

    fn next(&mut self) -> Option<Self::Item> {
        if self.front >= self.back {
            return None;
        }
        visit();
        let (ci, i) = self.front;
        let e = &self.map.chunks[ci][i];
        self.front = if i + 1 < self.map.chunks[ci].len() {
            (ci, i + 1)
        } else {
            (ci + 1, 0)
        };
        Some((&e.0, &e.1))
    }
}

impl<K, V> DoubleEndedIterator for Range<'_, K, V> {
    fn next_back(&mut self) -> Option<Self::Item> {
        if self.front >= self.back {
            return None;
        }
        visit();
        let (ci, i) = self.back;
        self.back = if i > 0 {
            (ci, i - 1)
        } else {
            (ci - 1, self.map.chunks[ci - 1].len() - 1)
        };
        let e = &self.map.chunks[self.back.0][self.back.1];
        Some((&e.0, &e.1))
    }
}

/// An ordered set with fallible growth.
#[derive(Debug, Default)]
pub struct FSet<K>(FMap<K, ()>);

impl<K: Ord> FSet<K> {
    /// See [`FMap::has_room`].
    pub fn has_room(&self, n: usize) -> bool {
        self.0.has_room(n)
    }

    /// See [`FMap::heap_bytes_with`].
    pub fn heap_bytes_with(&self, charge: impl Fn(u64) -> u64) -> u64 {
        self.0.heap_bytes_with(charge)
    }

    pub const fn new() -> FSet<K> {
        FSet(FMap::new())
    }
    pub fn len(&self) -> usize {
        self.0.len()
    }
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    pub fn contains<Q: Ord + ?Sized>(&self, k: &Q) -> bool
    where
        K: Borrow<Q>,
    {
        self.0.contains_key(k)
    }
    pub fn reserve(&mut self, n: usize) -> Result<(), NoMemory> {
        self.0.reserve(n)
    }
    /// See [`FMap::fit_for`].
    pub fn fit_for(&mut self, entries: usize) -> Result<(), NoMemory> {
        self.0.fit_for(entries)
    }
    pub fn try_insert(&mut self, k: K) -> Result<bool, NoMemory> {
        Ok(self.0.try_insert(k, ())?.is_none())
    }
    /// See [`FMap::insert_reserved`]: `Ok(true)` when the key was new.
    pub fn insert_reserved(&mut self, k: K) -> Result<bool, NoMemory> {
        Ok(self.0.insert_reserved(k, ())?.is_none())
    }
    pub fn remove<Q: Ord + ?Sized>(&mut self, k: &Q) -> bool
    where
        K: Borrow<Q>,
    {
        self.0.remove(k).is_some()
    }
    pub fn iter(&self) -> impl DoubleEndedIterator<Item = &K> {
        self.0.keys()
    }
    /// The keys in `r`, in order, from the first of them found by a search (not a walk from the start: a cursor over the set, KW1).
    pub fn range<R: RangeBounds<K>>(&self, r: R) -> impl Iterator<Item = &K> {
        self.0.range(r).map(|(k, _)| k)
    }
    pub fn clear(&mut self) {
        self.0.clear()
    }
    /// The keys from a bound on a borrowed form of the key to the end (see [`FMap::range_from`]).
    pub fn range_from<Q: Ord + ?Sized>(&self, from: Bound<&Q>) -> impl Iterator<Item = &K>
    where
        K: Borrow<Q>,
    {
        self.0.range_from(from).map(|(k, _)| k)
    }
}

impl<K: Ord + Borrow<Q>, Q: Ord + ?Sized, V> core::ops::Index<&Q> for FMap<K, V> {
    type Output = V;
    /// The value for `k`; panics if there is none (as `BTreeMap`'s index does).
    #[allow(clippy::expect_used)] // INVARIANT: the documented contract of an index
    fn index(&self, k: &Q) -> &V {
        self.get(k).expect("no entry for the key")
    }
}

/// The spare chunks, in blocks of their own (OD227 point 7: a list of a hundred thousand is no one block), and behind a box so the map itself stays small (KT13):
/// the list is made on the first `try_reserve`, which is where allocation is allowed.
#[derive(Debug)]
struct Spares<K, V>(Option<FBox<SpareList<K, V>>>);

type SpareList<K, V> = ChunkVec<Vec<(K, V)>>;

impl<K, V> Spares<K, V> {
    fn len(&self) -> usize {
        self.0.as_ref().map_or(0, |l| l.len())
    }
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
    fn capacity(&self) -> usize {
        self.0.as_ref().map_or(0, |l| l.capacity())
    }
    fn largest_block(&self) -> usize {
        self.0.as_ref().map_or(0, |l| l.largest_block())
    }
    fn iter(&self) -> impl Iterator<Item = &Vec<(K, V)>> {
        self.0.iter().flat_map(|l| l.iter())
    }
    fn pop(&mut self) -> Option<Vec<(K, V)>> {
        self.0.as_mut().and_then(|l| l.pop())
    }
    /// (room was reserved: with none, the chunk is dropped, as a `try_push` past its room would have to allocate)
    fn push(&mut self, c: Vec<(K, V)>) {
        if let Some(l) = self.0.as_mut() {
            let _ = l.try_push(c);
        }
    }
    fn try_reserve(&mut self, n: usize) -> Result<(), NoMemory> {
        if self.0.is_none() {
            self.0 = Some(FBox::try_new(ChunkVec::new())?);
        }
        match self.0.as_mut() {
            Some(l) => l.try_reserve(n),
            None => Err(NoMemory),
        }
    }
    fn trim(&mut self, keep: usize) {
        if let Some(l) = self.0.as_mut() {
            l.trim(keep);
        }
    }
}
