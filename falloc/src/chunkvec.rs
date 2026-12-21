//! A vector in blocks of at most [`BLOCK_BYTES`] (T271 PR B, OD227 point 7, INVARIANTS HP1): the long-lived kernel tables (the object
//! registry's, the handle tables, the wait table, the pagers', the jobs', the VMO families', the kernel-stack slots', the PI futexes' queues,
//! a port's bindings, a VMO's children, the outer lists of `FMap` and of the VMO slot table) are this, not one `Vec`, so that none of them
//! asks the heap for a block above the stated order ([`BLOCK_ORDER`]) however large it grows. A `Vec` that doubles past it needs a run of
//! contiguous frames twice its size, which the leaf allocator may not have although the commit has room, and which inside the ledger's gate only the
//! heap's headroom can pay for.
//!
//! Layout: a `head` that grows by doubling like a `Vec` up to a block's worth of elements ([`ChunkVec::LEAF`]); after it, leaves of exactly
//! a block's worth each, held by middle directories of up to a block of leaf vectors ([`ChunkVec::MID`]), held by one top directory of up to
//! as many, behind one box made when the head is full. A table of up to `LEAF` elements is one vector, as before: nothing more is allocated
//! until it outgrows a block, and the vector is a word and a pointer larger than a `Vec`. A table of more has at most one partly used leaf,
//! so its capacity is at most its length plus a block (at most twice its length). The most elements is `LEAF * (1 + MID * MID)`: above 7
//! million for elements of a 64th of a block and above a billion for small ones.
//!
//! Elements fill the head, then the leaves in order; `pop` empties them from the end, and the blocks stay (as a `Vec`'s capacity does) until
//! `trim`. `forbid(unsafe_code)`, so `insert`, `remove` and `retain` move elements a leaf at a time with the leaves' own `insert`/`remove`.

#![allow(clippy::arithmetic_side_effects)] // INVARIANT: indices are below `len` or `capacity`, both at most LEAF * (1 + MID * MID), far below usize::MAX; sizes are a block's

use crate::fbox::FBox;
use crate::NoMemory;
use alloc::vec::Vec;

/// The most bytes one block of a [`ChunkVec`] holds: 64 KiB, a run of 16 frames (the kernel's stated order, OD227 point 7, INVARIANTS HP1: `kcore`
/// ties its `BLOCK_ORDER` to this with a compile-time check, and keeps the allocator's rule for a run above it, `RunBreak`).
pub const BLOCK_BYTES: usize = 4096 << 4;

/// Elements of `size` bytes that fit a block (at least one).
const fn per_block(size: usize) -> usize {
    if size == 0 {
        BLOCK_BYTES
    } else if size >= BLOCK_BYTES {
        1
    } else {
        BLOCK_BYTES / size
    }
}

/// A vector whose every block is at most [`BLOCK_BYTES`]. See the module comment.
pub struct ChunkVec<T> {
    head: Vec<T>,
    /// The leaves after the head (none until the head is a block; without them the length is the head's). Two words in all: a `ChunkVec` is
    /// one pointer larger than a `Vec` (KT13: tables of them are moved in frames).
    rest: Option<FBox<Rest<T>>>,
}

/// The leaves after the head: the top directory of middle directories of leaves, and the length of the whole.
struct Rest<T> {
    dir: Vec<Vec<Vec<T>>>,
    /// The leaves in `dir`, each with room for `LEAF` elements.
    leaves: usize,
    len: usize,
}

impl<T> Default for ChunkVec<T> {
    fn default() -> Self {
        ChunkVec::new()
    }
}

impl<T: core::fmt::Debug> core::fmt::Debug for ChunkVec<T> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_list().entries(self.iter()).finish()
    }
}

/// Where an element lives: the leaf (0 is the head, `n` is the `n - 1`th leaf of the directories) and its place in it.
type Place = (usize, usize);

impl<T> ChunkVec<T> {
    /// Elements in a block: the head's most, and every leaf's.
    pub const LEAF: usize = per_block(core::mem::size_of::<T>());
    /// Leaves in a middle directory, and middle directories in the top one.
    pub const MID: usize = per_block(core::mem::size_of::<Vec<T>>());
    /// The head's first room (as a `Vec`'s first growth: a few elements, one for large ones).
    const FIRST: usize = if core::mem::size_of::<T>() > 1024 {
        1
    } else {
        4
    };

    pub const fn new() -> ChunkVec<T> {
        // (an element larger than a block would make every leaf a run above the stated order)
        const {
            assert!(
                core::mem::size_of::<T>() <= BLOCK_BYTES,
                "a ChunkVec element larger than a block"
            )
        };
        ChunkVec {
            head: Vec::new(),
            rest: None,
        }
    }

    /// A vector with room for `n` elements, or no memory.
    pub fn try_with_capacity(n: usize) -> Result<ChunkVec<T>, NoMemory> {
        let mut v = ChunkVec::new();
        v.try_reserve(n)?;
        Ok(v)
    }

    // (`inline(always)` on the accessors the per-call paths use: a table of a crate built without optimisation (`ksys`, in the dev profile)
    // instantiates them there, where only an always-inline is inlined, and each layer of calls is counted on every probe of a search, KT5)
    #[inline(always)]
    pub fn len(&self) -> usize {
        match &self.rest {
            Some(r) => r.len,
            None => self.head.len(),
        }
    }

    #[inline(always)]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    // (`place`, `rest_leaf` and `rest_leaf_mut` are `inline(always)`: the kernel's dev profile builds this crate without optimisation, where
    // only an always-inline is inlined, and the paths past the head, a sweep's work list of tens of thousands, use them per element, KT5;
    // the others are not, as each always-inline grows the stack frame of every caller there)

    /// Record the length (kept in `rest` when there is one; else it is the head's, which the caller has just changed).
    fn set_len(&mut self, n: usize) {
        if let Some(r) = &mut self.rest {
            r.len = n;
        }
    }

    fn leaf_count(&self) -> usize {
        match &self.rest {
            Some(r) => r.leaves,
            None => 0,
        }
    }

    /// The elements it can hold without allocating.
    pub fn capacity(&self) -> usize {
        self.head.capacity().min(Self::LEAF) + self.leaf_count() * Self::LEAF
    }

    /// The most elements a `ChunkVec` of `T` can hold.
    pub const fn max_len() -> usize {
        Self::LEAF * (1 + Self::MID * Self::MID)
    }

    #[inline(always)]
    fn place(i: usize) -> Place {
        if i < Self::LEAF {
            (0, i)
        } else {
            let j = i - Self::LEAF;
            (1 + j / Self::LEAF, j % Self::LEAF)
        }
    }

    fn leaf(&self, n: usize) -> Option<&Vec<T>> {
        if n == 0 {
            Some(&self.head)
        } else {
            match &self.rest {
                Some(r) => Self::rest_leaf(r, n),
                None => None,
            }
        }
    }

    fn leaf_mut(&mut self, n: usize) -> Option<&mut Vec<T>> {
        if n == 0 {
            Some(&mut self.head)
        } else {
            match &mut self.rest {
                Some(r) => Self::rest_leaf_mut(r, n),
                None => None,
            }
        }
    }

    /// Leaf `n` (at least 1) of the leaves after the head.
    #[inline(always)]
    fn rest_leaf(r: &Rest<T>, n: usize) -> Option<&Vec<T>> {
        r.dir.get((n - 1) / Self::MID)?.get((n - 1) % Self::MID)
    }

    #[inline(always)]
    fn rest_leaf_mut(r: &mut Rest<T>, n: usize) -> Option<&mut Vec<T>> {
        r.dir
            .get_mut((n - 1) / Self::MID)?
            .get_mut((n - 1) % Self::MID)
    }

    /// Make room for `n` more elements, so that the next `n` pushes (or inserts) allocate nothing. On failure what was allocated stays
    /// (as room) and nothing else changes.
    pub fn try_reserve(&mut self, n: usize) -> Result<(), NoMemory> {
        let want = self.len().checked_add(n).ok_or(NoMemory)?;
        if want > Self::max_len() {
            return Err(NoMemory);
        }
        while self.capacity() < want {
            self.grow(want)?;
        }
        Ok(())
    }

    /// One step of growth towards `want`: the head (doubling, up to a block), else one more leaf.
    fn grow(&mut self, want: usize) -> Result<(), NoMemory> {
        let hc = self.head.capacity();
        if hc < Self::LEAF {
            // (no leaves yet: every element is in the head)
            let target = want
                .max(hc.saturating_mul(2))
                .max(Self::FIRST)
                .min(Self::LEAF);
            return self
                .head
                .try_reserve_exact(target - self.head.len())
                .map_err(|_| NoMemory);
        }
        if self.rest.is_none() {
            let len = self.head.len();
            let rest = FBox::try_new(Rest {
                dir: Vec::new(),
                leaves: 0,
                len,
            })
            .map_err(|_| NoMemory)?;
            self.rest = Some(rest);
        }
        let Some(rest) = self.rest.as_mut() else {
            return Err(NoMemory); // (made above)
        };
        rest.add_leaf(Self::MID, Self::LEAF)
    }

    /// Add `x` at the end. It allocates only when no room was reserved, and then can say no (`Err`, `x` dropped, the vector as it was).
    #[inline]
    pub fn try_push(&mut self, x: T) -> Result<(), NoMemory> {
        // (the common case, a vector that is all head with room in it, as cheap as a `Vec`'s push: the counts of the hot paths, KT5)
        if self.rest.is_none() && self.head.len() < self.head.capacity().min(Self::LEAF) {
            self.head.push(x); // (room: no allocation)
            return Ok(());
        }
        self.push_slow(x)
    }

    fn push_slow(&mut self, x: T) -> Result<(), NoMemory> {
        // (past the head with room in the last leaf, the common case of a long list: one look at the leaves, no reserve)
        if let Some(r) = &mut self.rest {
            let r: &mut Rest<T> = r;
            let (n, _) = Self::place(r.len);
            if n > 0 {
                if let Some(leaf) = Self::rest_leaf_mut(r, n) {
                    if leaf.len() < leaf.capacity().min(Self::LEAF) {
                        leaf.push(x); // (room: no allocation)
                        r.len += 1;
                        return Ok(());
                    }
                }
            }
        }
        let len = self.len();
        if len == self.capacity() {
            self.try_reserve(1)?;
        }
        let (n, _) = Self::place(len);
        if let Some(leaf) = self.leaf_mut(n) {
            leaf.push(x); // (the leaf has room: no allocation)
            self.set_len(len + 1);
            Ok(())
        } else {
            Err(NoMemory)
        }
    }

    #[inline]
    pub fn pop(&mut self) -> Option<T> {
        let ChunkVec { head, rest } = self;
        let Some(r) = rest else {
            return head.pop();
        };
        let r: &mut Rest<T> = r;
        let len = r.len.checked_sub(1)?;
        let (n, _) = Self::place(len);
        let x = if n == 0 {
            head.pop()
        } else {
            Self::rest_leaf_mut(r, n)?.pop()
        };
        if x.is_some() {
            r.len = len;
        }
        x
    }

    /// The element at `i`. The head holds the first elements, so an index inside it is the head's (as cheap as a `Vec`'s: KT5). The rest
    /// is a call of its own, so that what a caller inlines is the head's test alone (a lookup that inlined `Vec::get` must not become a
    /// call because the leaves' arithmetic made it larger).
    #[inline(always)]
    pub fn get(&self, i: usize) -> Option<&T> {
        if i < self.head.len() {
            return self.head.get(i);
        }
        self.get_past_head(i)
    }

    #[inline(never)]
    #[allow(clippy::question_mark)] // (a match, not `as_ref()?`: a call per access in the unoptimised kernel build)
    fn get_past_head(&self, i: usize) -> Option<&T> {
        // (only `get`'s path past the head: with no leaves after the head, `i` is past every element)
        debug_assert!(i >= self.head.len());
        let r: &Rest<T> = match &self.rest {
            Some(r) => r,
            None => return None, // (all head, and `i` is past it)
        };
        if i >= r.len {
            return None;
        }
        let (n, k) = Self::place(i);
        if n == 0 {
            return self.head.get(k);
        }
        Self::rest_leaf(r, n)?.get(k)
    }

    #[inline(always)]
    pub fn get_mut(&mut self, i: usize) -> Option<&mut T> {
        if i < self.head.len() {
            return self.head.get_mut(i);
        }
        self.get_mut_past_head(i)
    }

    #[inline(never)]
    #[allow(clippy::question_mark)] // (a match, not `as_ref()?`: a call per access in the unoptimised kernel build)
    fn get_mut_past_head(&mut self, i: usize) -> Option<&mut T> {
        // (only `get_mut`'s path past the head, as `get_past_head`)
        debug_assert!(i >= self.head.len());
        let ChunkVec { head, rest } = self;
        let r: &mut Rest<T> = match rest {
            Some(r) => r,
            None => return None, // (all head, and `i` is past it)
        };
        if i >= r.len {
            return None;
        }
        let (n, k) = Self::place(i);
        if n == 0 {
            return head.get_mut(k);
        }
        Self::rest_leaf_mut(r, n)?.get_mut(k)
    }

    pub fn first(&self) -> Option<&T> {
        self.get(0)
    }

    pub fn last(&self) -> Option<&T> {
        self.get(self.len().checked_sub(1)?)
    }

    /// Remove the element at `i`, the last one taking its place. `None` past the end.
    pub fn swap_remove(&mut self, i: usize) -> Option<T> {
        let last = self.len().checked_sub(1)?;
        if i > last {
            return None;
        }
        self.swap(i, last);
        self.pop()
    }

    /// The elements as slices, one a block, in order.
    pub fn slices(&self) -> impl Iterator<Item = &[T]> + '_ {
        core::iter::once(self.head.as_slice())
            .chain(
                self.rest
                    .iter()
                    .flat_map(|r| r.dir.iter())
                    .flatten()
                    .map(Vec::as_slice),
            )
            .filter(|s| !s.is_empty())
    }

    pub fn contains(&self, x: &T) -> bool
    where
        T: PartialEq,
    {
        self.iter().any(|y| y == x)
    }

    pub fn iter(&self) -> Iter<'_, T> {
        Iter {
            v: self,
            cur: self.head.iter(),
            front: 0,
            back: self.len(),
        }
    }

    /// The index of the first element at `from .. to` (`to` held to the length) that `pred` says yes to: a plain loop over each block's
    /// slice, so a scan of a large table (a sweep's pass over the registry) costs a slice's step and the predicate per element, KT5.
    pub fn position_in(
        &self,
        from: usize,
        to: usize,
        mut pred: impl FnMut(&T) -> bool,
    ) -> Option<usize> {
        let to = to.min(self.len());
        let mut at = from;
        while at < to {
            let (n, k) = Self::place(at);
            let block = self.leaf(n)?;
            // (the block's elements from `at` on, no further than `to`)
            let end = block.len().min(k + (to - at));
            // (an index into the slice, not its iterator: the slice's own indexing is built in, where an iterator's `next` is a
            // call per element in the kernel's unoptimised build)
            let s = block.get(k..end)?;
            let mut j = 0;
            #[allow(clippy::indexing_slicing)] // INVARIANT: j < s.len()
            while j < s.len() {
                if pred(&s[j]) {
                    return Some(at);
                }
                at += 1;
                j += 1;
            }
            if end <= k {
                return None; // (a block shorter than the length says: not a table's state; nothing more to look at)
            }
        }
        None
    }

    /// The elements at `from .. to` (`to` held to the length), in order: started where `from` is (no walk to it), then a block at a time.
    pub fn iter_range(&self, from: usize, to: usize) -> Iter<'_, T> {
        let back = to.min(self.len());
        let mut it = Iter {
            v: self,
            cur: [].iter(),
            front: from.min(back),
            back,
        };
        it.seek();
        it
    }

    pub fn iter_mut(&mut self) -> IterMut<'_, T> {
        let mids = match self.rest.as_mut() {
            Some(r) => r.dir.iter_mut(),
            None => Default::default(),
        };
        IterMut {
            cur: self.head.iter_mut(),
            leaves: Default::default(),
            mids,
        }
    }

    /// Empty it; the blocks stay.
    #[inline]
    pub fn clear(&mut self) {
        self.head.clear();
        if let Some(r) = self.rest.as_mut() {
            // (the elements fill the leaves in order: the first empty leaf has only empty ones after it, so a clear costs what was held,
            // not the room kept)
            if r.len != 0 {
                for leaf in r.dir.iter_mut().flatten() {
                    if leaf.is_empty() {
                        break;
                    }
                    leaf.clear();
                }
            }
        }
        self.set_len(0);
    }

    /// Keep the first `n` elements; the blocks stay.
    pub fn truncate(&mut self, n: usize) {
        while self.len() > n {
            if self.pop().is_none() {
                break;
            }
        }
    }

    /// Take every element out, in order; what the iterator does not reach is dropped. The blocks stay.
    pub fn drain_all(&mut self) -> Drain<'_, T> {
        let left = self.len();
        Drain {
            v: self,
            leaf: 0,
            started: false,
            left,
        }
    }

    /// Take the first `n` elements (all of them if there are fewer) out to `f`, oldest first, and move the rest down: two passes over the
    /// vector, nothing allocated (a queue's batch from its front, where `remove(0)` would move the rest once per element).
    pub fn drain_front(&mut self, n: usize, mut f: impl FnMut(T)) {
        let len = self.len();
        let n = n.min(len);
        if n == 0 {
            return;
        }
        // (front F then rest R; reversing R, then the whole, gives R in order followed by F reversed, which pops in order)
        self.reverse_range(n, len);
        self.reverse_range(0, len);
        for _ in 0..n {
            if let Some(x) = self.pop() {
                f(x);
            }
        }
    }

    /// Reverse the elements in `from..to` (within the length).
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: from < to on every step, both at most the length
    fn reverse_range(&mut self, mut from: usize, mut to: usize) {
        while from + 1 < to {
            to -= 1;
            self.swap(from, to);
            from += 1;
        }
    }

    /// Move every element of `other` to the end of this one, in order (`other` keeps its blocks). Room for all of them is made first (`Err`, and
    /// nothing moved, when there is none).
    pub fn try_append(&mut self, other: &mut ChunkVec<T>) -> Result<(), NoMemory> {
        self.try_reserve(other.len())?;
        for x in other.drain_all() {
            self.try_push(x)?; // (room was made above)
        }
        Ok(())
    }

    /// Put `x` at `i`, moving the elements from `i` on up by one. Allocates only if there is no room, and then can say no (`x` dropped, the
    /// vector as it was). `i` past the end puts it at the end.
    pub fn try_insert(&mut self, i: usize, x: T) -> Result<(), NoMemory> {
        let len = self.len();
        if i >= len {
            return self.try_push(x);
        }
        if len == self.capacity() {
            self.try_reserve(1)?;
        }
        // (each full leaf from `i`'s on gives its last element to the next; the leaf after the last full one has room, as reserved)
        let (mut n, mut k) = Self::place(i);
        let mut carry = x;
        while let Some(leaf) = self.leaf_mut(n) {
            if leaf.len() < Self::LEAF {
                leaf.insert(k, carry); // (k <= its length, and it has room: no allocation)
                self.set_len(len + 1);
                return Ok(());
            }
            let Some(out) = leaf.pop() else {
                return Err(NoMemory);
            };
            leaf.insert(k, carry); // (it just lost one: no allocation)
            carry = out;
            n += 1;
            k = 0;
        }
        Err(NoMemory)
    }

    /// Remove the element at `i` and return it, moving the ones after it down by one. `None` past the end.
    pub fn remove(&mut self, i: usize) -> Option<T> {
        let len = self.len();
        if i >= len {
            return None;
        }
        let (mut n, k) = Self::place(i);
        let leaf = self.leaf_mut(n)?;
        if k >= leaf.len() {
            return None;
        }
        let x = leaf.remove(k);
        // (each later leaf gives its first element to the one before it)
        while let Some(next) = self.leaf_mut(n + 1) {
            if next.is_empty() {
                break;
            }
            let y = next.remove(0);
            if let Some(leaf) = self.leaf_mut(n) {
                leaf.push(y); // (it just lost one: no allocation)
            }
            n += 1;
        }
        self.set_len(len - 1);
        Some(x)
    }

    /// Swap the elements at `i` and `j` (nothing happens if either is past the end).
    pub fn swap(&mut self, i: usize, j: usize) {
        let len = self.len();
        if i == j || i >= len || j >= len {
            return;
        }
        let (a, b) = if i < j { (i, j) } else { (j, i) };
        let (na, ka) = Self::place(a);
        let (nb, kb) = Self::place(b);
        if na == nb {
            if let Some(leaf) = self.leaf_mut(na) {
                leaf.swap(ka, kb);
            }
        } else if let Some((x, y)) = self.two_leaves(na, nb) {
            if let (Some(x), Some(y)) = (x.get_mut(ka), y.get_mut(kb)) {
                core::mem::swap(x, y);
            }
        }
    }

    /// Leaves `na` and `nb` (`na < nb`) together, mutably.
    #[inline(never)]
    fn two_leaves(&mut self, na: usize, nb: usize) -> Option<(&mut Vec<T>, &mut Vec<T>)> {
        // (`nb` is past the head, so it is in a directory; each case a frame of its own: KT13)
        let b = (nb - 1) / Self::MID;
        let eb = (nb - 1) % Self::MID;
        let dir = &mut self.rest.as_mut()?.dir;
        if na == 0 {
            return Some((&mut self.head, Self::leaf_of(dir, b, eb)?));
        }
        let a = (na - 1) / Self::MID;
        let ea = (na - 1) % Self::MID;
        if a == b {
            Self::two_in_one(dir.get_mut(a)?, ea, eb)
        } else {
            Self::two_in_two(dir, (a, ea), (b, eb))
        }
    }

    #[inline(never)]
    fn leaf_of(dir: &mut [Vec<Vec<T>>], m: usize, e: usize) -> Option<&mut Vec<T>> {
        dir.get_mut(m)?.get_mut(e)
    }

    /// Leaves `ea < eb` of one middle directory.
    #[inline(never)]
    fn two_in_one(mid: &mut [Vec<T>], ea: usize, eb: usize) -> Option<(&mut Vec<T>, &mut Vec<T>)> {
        let (lo, hi) = mid.split_at_mut(eb);
        Some((lo.get_mut(ea)?, hi.first_mut()?))
    }

    /// Leaves of middle directories `a.0 < b.0`.
    #[inline(never)]
    fn two_in_two(
        dir: &mut [Vec<Vec<T>>],
        a: (usize, usize),
        b: (usize, usize),
    ) -> Option<(&mut Vec<T>, &mut Vec<T>)> {
        let (lo, hi) = dir.split_at_mut(b.0);
        let x = lo.get_mut(a.0)?.get_mut(a.1)?;
        let y = hi.first_mut()?.get_mut(b.1)?;
        Some((x, y))
    }

    /// Keep the elements `f` says yes to, in order. Allocates nothing.
    pub fn retain(&mut self, mut f: impl FnMut(&T) -> bool) {
        let mut w = 0;
        for r in 0..self.len() {
            if self.get(r).is_some_and(&mut f) {
                self.swap(w, r);
                w += 1;
            }
        }
        self.truncate(w);
    }

    /// The first index whose element `pred` says no to, where `pred` says yes to a prefix (as `slice::partition_point`). A vector that is
    /// all head is searched as its slice (as cheap as a `Vec`'s, inlined where a `Vec`'s was: KT5); one with leaves a block at a time.
    #[inline(always)]
    pub fn partition_point(&self, pred: impl FnMut(&T) -> bool) -> usize {
        if self.rest.is_none() {
            return self.head.partition_point(pred);
        }
        self.partition_point_blocks(pred)
    }

    #[inline(never)]
    fn partition_point_blocks(&self, mut pred: impl FnMut(&T) -> bool) -> usize {
        // (a block at a time: a block whose last element is before the point is passed whole, and the point is in the first block whose
        // last is not, found by the slice's own search; a search probes slices, not the leaf arithmetic of `get`, KT5)
        if !self.head.last().is_some_and(&mut pred) {
            return self.head.partition_point(pred);
        }
        let mut before = self.head.len();
        if let Some(r) = &self.rest {
            for leaf in r.dir.iter().flatten() {
                match leaf.last() {
                    Some(x) if pred(x) => before += leaf.len(),
                    _ => return before + leaf.partition_point(pred),
                }
            }
        }
        before
    }

    /// Give back the room that removals left beyond `keep` more elements: leaves past the ones needed go, then middle directories left
    /// empty, then the box of them; a table back within its head gets a head of its length and `keep` when it holds more than that and more
    /// than twice its length (best effort: nothing changes if that block cannot be had).
    pub fn trim(&mut self, keep: usize) {
        let want = self.len().saturating_add(keep);
        while self.leaf_count() > 0 && self.capacity() - Self::LEAF >= want {
            if let Some(r) = self.rest.as_mut() {
                let m = (r.leaves - 1) / Self::MID;
                if let Some(mid) = r.dir.get_mut(m) {
                    mid.pop();
                }
                r.leaves -= 1;
                while r.dir.last().is_some_and(|m| m.is_empty()) {
                    r.dir.pop();
                }
            }
        }
        if self.leaf_count() == 0 {
            self.rest = None;
            let len = self.head.len();
            if self.head.capacity() > want.max(2 * len) {
                let mut smaller = Vec::new();
                if smaller.try_reserve_exact(want).is_ok() {
                    smaller.append(&mut self.head); // (room was reserved: no allocation)
                    self.head = smaller;
                }
            }
        }
    }

    /// The bytes its blocks hold as the caller's allocator charges them: `charge(n)` is what a block of `n` bytes costs (the kernel's is
    /// `job::charged_bytes`: its size class, or its run of frames; T254, `kcore::chunkvec::HeapBytes::heap_bytes`).
    pub fn heap_bytes_with(&self, charge: impl Fn(u64) -> u64) -> u64 {
        let block = |bytes: usize, cap: usize| charge((cap as u64).saturating_mul(bytes as u64));
        let mut b = block(core::mem::size_of::<T>(), self.head.capacity());
        if let Some(r) = self.rest.as_ref() {
            b = b
                .saturating_add(charge(core::mem::size_of::<Rest<T>>() as u64))
                .saturating_add(block(core::mem::size_of::<Vec<Vec<T>>>(), r.dir.capacity()));
            for mid in &r.dir {
                b = b.saturating_add(block(core::mem::size_of::<Vec<T>>(), mid.capacity()));
                // (every leaf is made with the same room, `add_leaf`: a middle directory costs its own size, not a look at each leaf; a
                // total is O(middle directories), which the step of a clone pays for each time)
                if let Some(first) = mid.first() {
                    b = b.saturating_add(
                        block(core::mem::size_of::<T>(), first.capacity())
                            .saturating_mul(mid.len() as u64),
                    );
                }
            }
        }
        b
    }

    /// The largest block it holds, in bytes (the tests hold it to [`BLOCK_BYTES`]).
    pub fn largest_block(&self) -> usize {
        fn bytes<V>(v: &Vec<V>) -> usize {
            v.capacity().saturating_mul(core::mem::size_of::<V>())
        }
        let mut most = bytes(&self.head);
        if let Some(r) = self.rest.as_ref() {
            most = most.max(bytes(&r.dir));
            for mid in &r.dir {
                most = most.max(bytes(mid));
                for leaf in mid {
                    most = most.max(bytes(leaf));
                }
            }
        }
        most
    }

    /// The middle directories (the tests' look at the layout).
    #[cfg(test)]
    fn mids(&self) -> usize {
        self.rest.as_ref().map_or(0, |r| r.dir.len())
    }
}

impl<T> Rest<T> {
    /// One more leaf of `leaf` elements' room, in the last middle directory (of at most `mid` leaves) or a new one.
    fn add_leaf(&mut self, mid: usize, leaf: usize) -> Result<(), NoMemory> {
        let m = self.leaves / mid;
        if m == self.dir.len() {
            if m >= mid {
                return Err(NoMemory);
            }
            if self.dir.len() == self.dir.capacity() {
                let target = (self.dir.capacity() * 2).clamp(4, mid);
                self.dir
                    .try_reserve_exact(target - self.dir.len())
                    .map_err(|_| NoMemory)?;
            }
            self.dir.push(Vec::new()); // (room was reserved: no allocation)
        }
        let Some(dir) = self.dir.get_mut(m) else {
            return Err(NoMemory); // (pushed above)
        };
        if dir.len() == dir.capacity() {
            // (the first middle directory doubles, as the head does; a later one is made whole: the one before it is full)
            let target = if m == 0 {
                (dir.capacity() * 2).clamp(4, mid)
            } else {
                mid
            };
            dir.try_reserve_exact(target - dir.len())
                .map_err(|_| NoMemory)?;
        }
        let mut block = Vec::new();
        block.try_reserve_exact(leaf).map_err(|_| NoMemory)?;
        dir.push(block); // (room was reserved: no allocation)
        self.leaves += 1;
        Ok(())
    }
}

/// The iterator of [`ChunkVec::iter`]: forwards a block at a time (a slice's iterator over the block it is in, the next block fetched
/// when it runs out: a scan costs what a `Vec`'s costs, not an index's arithmetic per element, KT5), backwards by index.
pub struct Iter<'a, T> {
    v: &'a ChunkVec<T>,
    /// What is left of the block `front` is in (it may run past `back`: `front < back` is what bounds the iteration).
    cur: core::slice::Iter<'a, T>,
    front: usize,
    back: usize,
}

impl<T> Clone for Iter<'_, T> {
    fn clone(&self) -> Self {
        Iter {
            v: self.v,
            cur: self.cur.clone(),
            front: self.front,
            back: self.back,
        }
    }
}

impl<T> Iter<'_, T> {
    /// Point `cur` at the element `front` (its block, from its place in it).
    fn seek(&mut self) {
        let (n, k) = ChunkVec::<T>::place(self.front);
        self.cur = self
            .v
            .leaf(n)
            .and_then(|b| b.get(k..))
            .unwrap_or(&[])
            .iter();
    }
}

impl<'a, T> Iterator for Iter<'a, T> {
    type Item = &'a T;
    #[inline]
    fn next(&mut self) -> Option<&'a T> {
        if self.front >= self.back {
            return None;
        }
        if let Some(x) = self.cur.next() {
            self.front += 1;
            return Some(x);
        }
        // (the block ran out: the one `front` is in, the next; no block index is kept, to keep the iterator small: it is held by value
        // in callers' frames, which clippy's stack-frame bound counts)
        self.seek();
        let x = self.cur.next()?;
        self.front += 1;
        Some(x)
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        let n = self.back.saturating_sub(self.front);
        (n, Some(n))
    }
    fn nth(&mut self, n: usize) -> Option<&'a T> {
        self.front = self.front.saturating_add(n).min(self.back);
        self.seek();
        self.next()
    }
}

impl<'a, T> DoubleEndedIterator for Iter<'a, T> {
    fn next_back(&mut self) -> Option<&'a T> {
        if self.front >= self.back {
            return None;
        }
        self.back -= 1;
        self.v.get(self.back)
    }
}

impl<T> ExactSizeIterator for Iter<'_, T> {}

/// The iterator of [`ChunkVec::iter_mut`]: the head, then each leaf of each middle directory.
pub struct IterMut<'a, T> {
    cur: core::slice::IterMut<'a, T>,
    leaves: core::slice::IterMut<'a, Vec<T>>,
    mids: core::slice::IterMut<'a, Vec<Vec<T>>>,
}

impl<'a, T> Iterator for IterMut<'a, T> {
    type Item = &'a mut T;
    fn next(&mut self) -> Option<&'a mut T> {
        loop {
            if let Some(x) = self.cur.next() {
                return Some(x);
            }
            if let Some(leaf) = self.leaves.next() {
                self.cur = leaf.iter_mut();
                continue;
            }
            self.leaves = self.mids.next()?.iter_mut();
        }
    }
}

/// The iterator of a `ChunkVec` by value: the head, then each leaf of each middle directory.
pub struct IntoIter<T> {
    cur: alloc::vec::IntoIter<T>,
    leaves: alloc::vec::IntoIter<Vec<T>>,
    mids: alloc::vec::IntoIter<Vec<Vec<T>>>,
}

impl<T> Iterator for IntoIter<T> {
    type Item = T;
    fn next(&mut self) -> Option<T> {
        loop {
            if let Some(x) = self.cur.next() {
                return Some(x);
            }
            if let Some(leaf) = self.leaves.next() {
                self.cur = leaf.into_iter();
                continue;
            }
            self.leaves = self.mids.next()?.into_iter();
        }
    }
}

impl<T> IntoIterator for ChunkVec<T> {
    type Item = T;
    type IntoIter = IntoIter<T>;
    fn into_iter(self) -> IntoIter<T> {
        let mids = match self.rest {
            Some(r) => r.into_inner().dir.into_iter(),
            None => Vec::new().into_iter(),
        };
        IntoIter {
            cur: self.head.into_iter(),
            leaves: Vec::new().into_iter(),
            mids,
        }
    }
}

impl<'a, T> IntoIterator for &'a ChunkVec<T> {
    type Item = &'a T;
    type IntoIter = Iter<'a, T>;
    fn into_iter(self) -> Iter<'a, T> {
        self.iter()
    }
}

impl<'a, T> IntoIterator for &'a mut ChunkVec<T> {
    type Item = &'a mut T;
    type IntoIter = IterMut<'a, T>;
    fn into_iter(self) -> IterMut<'a, T> {
        self.iter_mut()
    }
}

impl<T> ChunkVec<T> {
    /// Add every element of `it`, or none: room is made for the iterator's lower size bound first, then one element at a time, and a refusal cuts
    /// back what was added (the vector is as it was).
    pub fn try_extend<I: IntoIterator<Item = T>>(&mut self, it: I) -> Result<(), NoMemory> {
        let it = it.into_iter();
        let before = self.len();
        self.try_reserve(it.size_hint().0)?;
        for x in it {
            if let Err(e) = self.try_push(x) {
                self.truncate(before);
                return Err(e);
            }
        }
        Ok(())
    }

    /// A vector of the elements of `it`, or no memory.
    pub fn try_collect<I: IntoIterator<Item = T>>(it: I) -> Result<ChunkVec<T>, NoMemory> {
        let mut v = ChunkVec::new();
        v.try_extend(it)?;
        Ok(v)
    }
}

impl<T> core::ops::Index<usize> for ChunkVec<T> {
    type Output = T;
    #[allow(clippy::panic)]
    // INVARIANT: as a slice's indexing: an index past the end is the caller's bug, and the caller's own allow says why its index is in range
    #[inline(always)]
    fn index(&self, i: usize) -> &T {
        match self.get(i) {
            Some(x) => x,
            None => index_out_of_range(i, self.len()),
        }
    }
}

impl<T> core::ops::IndexMut<usize> for ChunkVec<T> {
    #[allow(clippy::panic)] // INVARIANT: as `index`
    #[inline(always)]
    fn index_mut(&mut self, i: usize) -> &mut T {
        let len = self.len();
        match self.get_mut(i) {
            Some(x) => x,
            None => index_out_of_range(i, len),
        }
    }
}

/// An index past the end (out of line: the indexing that inlines keeps only the test).
#[cold]
#[inline(never)]
#[allow(clippy::panic)] // INVARIANT: as a slice's indexing: an index past the end is the caller's bug
fn index_out_of_range(i: usize, len: usize) -> ! {
    panic!("ChunkVec index {i} out of range (length {len})")
}

/// The iterator of [`ChunkVec::drain_all`]: the elements in order (each leaf is reversed when it is reached, then popped). Dropping it
/// empties the vector.
pub struct Drain<'a, T> {
    v: &'a mut ChunkVec<T>,
    leaf: usize,
    started: bool,
    /// Elements not yet taken (an empty vector's drain looks at no leaf).
    left: usize,
}

impl<T> Iterator for Drain<'_, T> {
    type Item = T;
    fn next(&mut self) -> Option<T> {
        if self.left == 0 {
            return None;
        }
        loop {
            let started = self.started;
            let leaf = self.v.leaf_mut(self.leaf)?;
            if !started {
                leaf.reverse();
                self.started = true;
            }
            if let Some(x) = leaf.pop() {
                self.left -= 1;
                return Some(x);
            }
            self.leaf += 1;
            self.started = false;
        }
    }
}

impl<T> Drop for Drain<'_, T> {
    fn drop(&mut self) {
        if self.left == 0 {
            // (every element was taken: the leaves are empty, only the length is left to say so)
            self.v.set_len(0);
        } else {
            // (a drain stopped part-way has emptied the leaves before the one it was in, so the leaves are not filled in order: every one is
            // cleared, not only up to the first empty one as `clear` does)
            self.v.head.clear();
            if let Some(r) = self.v.rest.as_mut() {
                for leaf in r.dir.iter_mut().flatten() {
                    leaf.clear();
                }
            }
            self.v.set_len(0);
        }
    }
}

impl<T: PartialEq> PartialEq for ChunkVec<T> {
    fn eq(&self, other: &Self) -> bool {
        self.len() == other.len() && self.iter().eq(other.iter())
    }
}

impl<T: Eq> Eq for ChunkVec<T> {}

impl<T: PartialEq> PartialEq<Vec<T>> for ChunkVec<T> {
    fn eq(&self, other: &Vec<T>) -> bool {
        self.len() == other.len() && self.iter().eq(other.iter())
    }
}

impl<T: Clone> ChunkVec<T> {
    /// Add a copy of every element of `xs`, or none: room is made first, so a refusal leaves the vector as it was.
    pub fn try_extend_from_slice(&mut self, xs: &[T]) -> Result<(), NoMemory> {
        self.try_extend(xs.iter().cloned())
    }

    /// A copy, or no memory.
    pub fn try_clone(&self) -> Result<ChunkVec<T>, NoMemory> {
        let mut v = ChunkVec::new();
        v.try_reserve(self.len())?;
        for x in self.iter() {
            v.try_push(x.clone())?; // (room was made above)
        }
        Ok(v)
    }

    /// The elements in one `Vec` (the tests' and the audits' view: it is one block, so not for a table's own use), or no memory.
    pub fn try_to_vec(&self) -> Result<Vec<T>, NoMemory> {
        let mut v = Vec::new();
        v.try_reserve_exact(self.len()).map_err(|_| NoMemory)?;
        v.extend(self.iter().cloned());
        Ok(v)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;
    use alloc::vec::Vec as StdVec;

    /// A big element: a block holds 64 of them, so every level of the layout is reached with few elements.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    struct Big(u64, [u8; 1016]);

    fn big(i: u64) -> Big {
        Big(i, [0; 1016])
    }

    /// No block of a table of any size is above a block's bytes (the stated order), and above a block the capacity is at most the length
    /// plus a block.
    #[test]
    fn no_block_is_above_the_stated_order() {
        assert_eq!(BLOCK_BYTES, 64 * 1024);
        let mut v: ChunkVec<u32> = ChunkVec::new();
        let mut most = 0;
        for i in 0..200_000u32 {
            v.try_push(i).unwrap();
            most = most.max(v.largest_block());
            if v.len() > ChunkVec::<u32>::LEAF {
                assert!(v.capacity() <= v.len() + ChunkVec::<u32>::LEAF);
            }
        }
        assert!(most <= BLOCK_BYTES, "largest block {most}");
        assert!(most > BLOCK_BYTES / 2, "the leaves are a block's size");
        // big elements reach a second middle directory
        let per = ChunkVec::<Big>::LEAF;
        assert_eq!(per, 64);
        let n = per * (1 + ChunkVec::<Big>::MID + 5);
        let mut b: ChunkVec<Big> = ChunkVec::new();
        b.try_reserve(n).unwrap();
        assert!(b.capacity() >= n && b.capacity() < n + per);
        assert!(b.largest_block() <= BLOCK_BYTES);
        assert_eq!(b.mids(), 2, "a second middle directory");
        assert!(b.heap_bytes_with(|b| b) >= (b.capacity() * 1024) as u64);
    }

    /// The iterator a block at a time agrees with a slice's, from the front, from the back, both at once, through `nth`, and from any start
    /// (`iter_range`), at lengths that end inside the head, at a leaf's edge, inside a leaf and past a second middle directory.
    #[test]
    fn the_iterator_agrees_with_a_slice() {
        let per = ChunkVec::<Big>::LEAF;
        let mid = ChunkVec::<Big>::MID;
        for n in [
            0,
            1,
            per - 1,
            per,
            per + 1,
            3 * per,
            3 * per + 7,
            per * (1 + mid + 2) + 3,
        ] {
            let v: ChunkVec<Big> = ChunkVec::try_collect((0..n as u64).map(big)).unwrap();
            agrees_with_a_slice(&v, n);
        }
        // (vectors that kept their blocks after shrinking: a short head with leaves after it, empty leaves at the end, and after a trim)
        for n in [0, 1, per - 1, per, per + 1, 2 * per + 3] {
            let mut v: ChunkVec<Big> = ChunkVec::new();
            for i in 0..(3 * per + 7) as u64 {
                v.try_push(big(i)).unwrap();
            }
            v.truncate(n);
            assert!(v.rest.is_some());
            agrees_with_a_slice(&v, n);
            v.trim(0);
            agrees_with_a_slice(&v, n);
            for i in n as u64..(n + per + 2) as u64 {
                v.try_push(big(i)).unwrap(); // (and grown again into the blocks left)
            }
            agrees_with_a_slice(&v, n + per + 2);
        }
    }

    /// `v`, holding `0 .. n` in order, iterates, ranges, searches and skips as a slice of them does.
    fn agrees_with_a_slice(v: &ChunkVec<Big>, n: usize) {
        let per = ChunkVec::<Big>::LEAF;
        {
            let flat: Vec<u64> = (0..n as u64).collect();
            assert!(v.iter().map(|b| b.0).eq(flat.iter().copied()), "{n}");
            assert!(
                v.iter().rev().map(|b| b.0).eq(flat.iter().rev().copied()),
                "{n}"
            );
            assert_eq!(v.iter().len(), n);
            // (both ends at once: they meet in the middle, each element once)
            let mut it = v.iter();
            let mut got = Vec::new();
            loop {
                match (it.next(), it.next_back()) {
                    (Some(a), Some(b)) => got.extend([a.0, b.0]),
                    (Some(a), None) => got.push(a.0),
                    (None, Some(b)) => got.push(b.0),
                    (None, None) => break,
                }
            }
            got.sort_unstable();
            assert_eq!(got, flat, "{n}: both ends");
            for from in [0, 1, per - 1, per, per + 1, 2 * per + 5, n / 2, n] {
                for to in [from, from + 1, per + 3, n, n + 10] {
                    let want: Vec<u64> = flat
                        .get(from.min(n)..to.clamp(from.min(n), n))
                        .unwrap_or(&[])
                        .to_vec();
                    let have: Vec<u64> = v.iter_range(from, to).map(|b| b.0).collect();
                    assert_eq!(have, want, "{n}: {from}..{to}");
                    for m in [1, 3, per as u64, per as u64 + 1] {
                        let want = want.iter().position(|x| x % m == 0).map(|i| from + i);
                        assert_eq!(
                            v.position_in(from, to, |b| b.0 % m == 0),
                            want,
                            "{n}: the first multiple of {m} in {from}..{to}"
                        );
                    }
                }
                let mut it = v.iter();
                assert_eq!(
                    it.nth(from).map(|b| b.0),
                    flat.get(from).copied(),
                    "{n}: nth({from})"
                );
                assert_eq!(
                    it.next().map(|b| b.0),
                    flat.get(from + 1).copied(),
                    "{n}: after nth({from})"
                );
            }
        }
    }

    /// A small table is one vector, as before: no directory until it outgrows a block, and its charge is its one block's.
    #[test]
    fn a_small_table_is_one_vector() {
        let mut v: ChunkVec<u64> = ChunkVec::new();
        assert_eq!(v.heap_bytes_with(|b| b), 0);
        for i in 0..100 {
            v.try_push(i).unwrap();
        }
        assert!(v.rest.is_none());
        assert_eq!(v.head.capacity(), 128, "doubling, as a Vec");
        assert_eq!(v.heap_bytes_with(|b| b), 128 * 8);
    }

    /// Every operation agrees with a `Vec` (the model), over a random mix of operations at sizes that cross the levels.
    #[test]
    fn it_behaves_as_a_vec() {
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut rnd = move |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        let mut v: ChunkVec<Big> = ChunkVec::new();
        let mut m: StdVec<Big> = vec![];
        let mut next = 0u64;
        for step in 0..60_000 {
            let len = m.len() as u64;
            match rnd(14) {
                0..=4 => {
                    v.try_push(big(next)).unwrap();
                    m.push(big(next));
                    next += 1;
                }
                5 => assert_eq!(v.pop(), m.pop()),
                6 => {
                    let i = rnd(len + 1) as usize;
                    v.try_insert(i, big(next)).unwrap();
                    m.insert(i, big(next));
                    next += 1;
                }
                7 if len > 0 => {
                    let i = rnd(len) as usize;
                    assert_eq!(v.remove(i), Some(m.remove(i)));
                    assert_eq!(v.remove(m.len()), None);
                }
                8 if len > 1 => {
                    let (i, j) = (rnd(len) as usize, rnd(len) as usize);
                    v.swap(i, j);
                    m.swap(i, j);
                }
                9 if step % 50 == 0 => {
                    let k = rnd(7);
                    v.retain(|x| x.0 % 7 != k);
                    m.retain(|x| x.0 % 7 != k);
                }
                10 if step % 200 == 0 => {
                    v.trim(rnd(100) as usize);
                }
                11 if len > 0 => {
                    let i = rnd(len) as usize;
                    v[i].1[0] = 9;
                    m[i].1[0] = 9;
                    assert_eq!(v.get(i), m.get(i));
                    assert_eq!(v.get(m.len()), None);
                }
                12 if step % 500 == 0 => {
                    let k = rnd(len + 1) as usize;
                    v.truncate(k);
                    m.truncate(k);
                }
                13 if step % 997 == 0 => {
                    let got: StdVec<Big> = v.drain_all().collect();
                    assert_eq!(got, m);
                    m.clear();
                    assert!(v.is_empty());
                }
                _ => {}
            }
            assert_eq!(v.len(), m.len());
            assert!(v.capacity() >= v.len());
            if step % 1000 == 0 {
                assert!(v.iter().eq(m.iter()), "step {step}");
                assert!(v.largest_block() <= BLOCK_BYTES);
                assert_eq!(v.first(), m.first());
                assert_eq!(v.last(), m.last());
            }
        }
        assert!(v.iter().eq(m.iter()));
        assert!(v.iter().rev().eq(m.iter().rev()));
        let owned: StdVec<Big> = v.into_iter().collect();
        assert_eq!(owned, m);
    }

    /// Reserved room is used without allocating: pushes and inserts after `try_reserve` never grow it (an insert moves elements between
    /// leaves without growing them).
    #[test]
    fn reserved_room_is_kept() {
        let mut v: ChunkVec<Big> = ChunkVec::new();
        v.try_reserve(1000).unwrap();
        let cap = v.capacity();
        let bytes = v.heap_bytes_with(|b| b);
        for i in 0..999 {
            v.try_insert(i / 2, big(i as u64)).unwrap();
        }
        v.try_push(big(0)).unwrap();
        assert_eq!((v.capacity(), v.heap_bytes_with(|b| b)), (cap, bytes));
        assert!(v.largest_block() <= BLOCK_BYTES);
    }

    /// `trim` gives back the leaves removals emptied, keeping what it is asked to.
    #[test]
    fn trim_gives_back_what_removals_left() {
        let mut v: ChunkVec<Big> = ChunkVec::new();
        for i in 0..10_000 {
            v.try_push(big(i)).unwrap();
        }
        v.truncate(100);
        v.trim(4);
        assert!(
            v.capacity() >= 104 && v.capacity() < 104 + 64,
            "{}",
            v.capacity()
        );
        v.truncate(10);
        v.trim(4);
        assert!(v.rest.is_none());
        assert!(v.capacity() >= 14 && v.capacity() <= 20, "{}", v.capacity());
        assert!(v.iter().map(|b| b.0).eq(0..10));
    }

    /// Dropping a drain part way empties the vector; `append` keeps the order; `partition_point` finds a sorted prefix.
    #[test]
    fn drain_append_and_search() {
        let mut v: ChunkVec<u32> = ChunkVec::new();
        for i in 0..50_000 {
            v.try_push(i).unwrap();
        }
        assert_eq!(v.partition_point(|&x| x < 31_337), 31_337);
        // (a block at a time: every point, at a leaf's edges and inside, as the one block's search finds it)
        let flat = v.try_to_vec().unwrap();
        let leaf = ChunkVec::<u32>::LEAF as u32;
        for t in [
            0,
            1,
            leaf - 1,
            leaf,
            leaf + 1,
            2 * leaf,
            2 * leaf + 7,
            49_999,
            50_000,
            60_000,
        ] {
            assert_eq!(
                v.partition_point(|&x| x < t),
                flat.partition_point(|&x| x < t),
                "{t}"
            );
        }
        assert_eq!(ChunkVec::<u32>::new().partition_point(|_| true), 0);
        let mut d = v.drain_all();
        assert_eq!(d.next(), Some(0));
        drop(d);
        assert!(v.is_empty() && v.iter().next().is_none());
        let mut a: ChunkVec<u32> = ChunkVec::new();
        let mut b: ChunkVec<u32> = ChunkVec::new();
        for i in 0..20_000 {
            a.try_push(i).unwrap();
            b.try_push(20_000 + i).unwrap();
        }
        a.try_append(&mut b).unwrap();
        assert!(b.is_empty());
        assert!(a.iter().copied().eq(0..40_000));
    }

    /// A drain stopped in a later leaf leaves the leaves before it empty and the ones after it full; dropping it must still empty every one
    /// (`clear` stops at the first empty leaf, which only holds for leaves filled in order), and a full drain or a clear of a vector whose
    /// room is many leaves leaves it empty and reusable.
    #[test]
    fn a_drain_stopped_past_the_head_empties_every_leaf() {
        let leaf = ChunkVec::<u32>::LEAF as u32;
        let mut v: ChunkVec<u32> = ChunkVec::new();
        for i in 0..leaf * 4 {
            v.try_push(i).unwrap();
        }
        let mut d = v.drain_all();
        for i in 0..leaf * 2 + 3 {
            assert_eq!(d.next(), Some(i));
        }
        drop(d);
        assert!(v.is_empty());
        for i in 0..leaf * 3 {
            v.try_push(i).unwrap();
        }
        assert!(
            v.iter().copied().eq(0..leaf * 3),
            "no element of the old run is left behind"
        );
        assert_eq!(v.drain_all().count() as u32, leaf * 3);
        assert!(v.is_empty() && v.iter().next().is_none());
        v.try_push(7).unwrap();
        v.clear();
        assert!(v.is_empty());
        for i in 0..leaf + 5 {
            v.try_push(i).unwrap();
        }
        assert!(v.iter().copied().eq(0..leaf + 5));
        v.clear();
        assert_eq!(v.drain_all().next(), None);
    }

    /// The allocator's rules (OD227 points 3 and 7): above the stated order only in a transient scope; where `JOBS` cannot be taken, a
    /// refusable run no larger than the headroom's low mark (a class-N run is the one-frame rule's, not this one's). Every block of a
    /// `ChunkVec` passes both, wherever it is made.
    #[test]
    fn drain_front_takes_the_oldest_and_keeps_the_order() {
        let leaf = ChunkVec::<u64>::LEAF;
        for len in [0usize, 1, 5, leaf - 1, leaf, leaf + 3, 3 * leaf + 7] {
            for n in [0usize, 1, 2, leaf / 2, leaf, leaf + 1, len, len + 4] {
                let mut v: ChunkVec<u64> = ChunkVec::try_collect(0..len as u64).unwrap();
                let mut got = StdVec::new();
                v.drain_front(n, |x| got.push(x));
                let k = n.min(len);
                assert_eq!(got, (0..k as u64).collect::<StdVec<_>>(), "len {len} n {n}");
                assert_eq!(
                    v.try_to_vec().unwrap(),
                    (k as u64..len as u64).collect::<StdVec<_>>(),
                    "len {len} n {n}"
                );
            }
        }
    }

    /// Past the most it can hold, a reservation fails without changing the elements.
    #[test]
    fn past_the_most_a_reservation_fails() {
        let mut v: ChunkVec<u8> = ChunkVec::new();
        v.try_push(1).unwrap();
        assert_eq!(v.try_reserve(usize::MAX), Err(NoMemory));
        assert_eq!(v.try_reserve(ChunkVec::<u8>::max_len()), Err(NoMemory));
        assert_eq!(v.len(), 1);
    }
}
