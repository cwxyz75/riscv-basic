//! The buddy allocator over one range of frames (MM2, KERNEL-V1-SPEC 4.1): orders 0 (one frame) to 18 (1 GiB), a free list per order, split
//! and merge by buddy address. Its per-frame metadata is a slice of list links the caller provides ([`Link`]), so the kernel can carve it
//! out of boot memory before any allocator exists. The module is pure: it never touches memory but that slice, it allocates nothing but
//! the list `free_blocks` returns (T271, OD154: the leaf allocator, `crate::palloc`, is built on it), and it knows nothing of reference
//! counts or owners: those are the frame database's records (`crate::frame::Record`), a layer above.
//!
//! A block of order `k` starts at a frame number that is a multiple of `1 << k` (alignment is of the physical frame number, not of the
//! offset into the range, so a big block is a big aligned physical page: MM3 maps them as huge pages). Its buddy is `pfn ^ (1 << k)`.
//! Only the first frame of a free block is a *head*: it carries the block's order and the list links; the other frames of a free block
//! carry nothing. An allocated frame is never a head.

use crate::frame::Pfn;

/// The largest order: `1 << 18` frames, 1 GiB.
pub const MAX_ORDER: usize = 18;
const ORDERS: usize = MAX_ORDER + 1;
/// "No frame" in a link (links hold `index + 1`).
const NIL: u32 = 0;

/// The allocator's per-frame metadata: the list links of a free head and the head's order. All-zero is a valid, empty value (a frame
/// that is not a free head), so boot memory needs no initialisation but a clear.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[repr(C)]
pub struct Link {
    next: u32,
    prev: u32,
    /// 0: not a free head; `k + 1`: the head of a free block of order `k`.
    head: u8,
}

/// Bytes of the allocator's metadata per frame (the size of [`Link`]; the boot carve-out reads it).
pub const LINK_BYTES: usize = core::mem::size_of::<Link>();

/// What an audit of the free lists found wrong: the fault, and the numbers it names (a `Copy` value, so an audit allocates nothing: it runs
/// under the leaf lock, `PALLOC`, under which nothing allocates). `Display` says it in words.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AuditError {
    pub fault: Fault,
    /// The frame (or the first count) the fault names.
    pub a: u64,
    /// The order, or the second count.
    pub b: u64,
}

/// The kinds of [`AuditError`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    /// The order-`b` list loops.
    Loops,
    /// A link of the order-`b` list points outside the range.
    LinkOutside,
    /// Frame `a` is on the order-`b` list but is not its head.
    NotAHead,
    /// Frame `a`'s back link is wrong.
    BackLink,
    /// Frame `a` heads an order-`b` block but is not aligned to it.
    Unaligned,
    /// Frame `a`'s order-`b` block runs past the range.
    PastTheRange,
    /// Frame `a`, inside a free block, is held (the layer above counts it).
    HeldButFree,
    /// Frame `a`, inside a free block, is itself a head (two blocks overlap).
    HeadInside,
    /// Frame `a` and its buddy are free buddies of order `b` and were not merged.
    Unmerged,
    /// The free blocks hold `a` frames but the free count says `b`.
    FreeCount,
    /// `a` frames are held by nobody but the free blocks hold `b` (a frame no one holds is in no free block).
    Lost,
    /// `a` frames claim to head a free block but the lists hold `b` (a head on no list).
    StrayHeads,
}

fn fault(fault: Fault, a: u64, b: u64) -> AuditError {
    AuditError { fault, a, b }
}

impl core::fmt::Display for AuditError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let what = match self.fault {
            Fault::Loops => "the free list of order b loops",
            Fault::LinkOutside => "a link of the order-b list points outside the range",
            Fault::NotAHead => "frame a is on the order-b list but is not its head",
            Fault::BackLink => "frame a: the back link is wrong",
            Fault::Unaligned => "frame a heads an order-b block but is not aligned to it",
            Fault::PastTheRange => "frame a: an order-b block runs past the range",
            Fault::HeldButFree => "frame a is in a free block but has references",
            Fault::HeadInside => "frame a is inside a free block and is a head",
            Fault::Unmerged => "frame a and its buddy are free buddies of order b and were not merged",
            Fault::FreeCount => "the free blocks hold a frames but free_count says b",
            Fault::Lost => "a frames have no references but the free blocks hold b: a frame no one holds is in no free block",
            Fault::StrayHeads => "a frames claim to head a free block but the lists hold b",
        };
        // (one sentence a fault and its two numbers after it: a `write!` for each kind would make this frame large, KT13)
        write!(f, "{what} (a = {}, b = {})", self.a, self.b)
    }
}

/// The free lists of one range. The metadata lives in the slice passed to each call (index = frame number - `base`).
#[derive(Debug)]
pub struct Buddy {
    base: Pfn,
    count: usize,
    heads: [u32; ORDERS],
    free: usize,
}

/// `floor(log2(n))` for `n >= 1`.
fn floor_log2(n: u64) -> usize {
    63usize.saturating_sub(n.leading_zeros() as usize)
}

impl Buddy {
    /// Manage frames `base .. base + count`, all free. `meta` (at least `count` entries) is cleared and becomes this range's metadata.
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: p stays below end = base + count (a range the boot code derived from the memory map); order is at most MAX_ORDER, below ORDERS
    pub fn new(base: Pfn, count: usize, meta: &mut [Link]) -> Buddy {
        for m in meta.iter_mut().take(count) {
            *m = Link::default();
        }
        let mut b = Buddy {
            base,
            count,
            heads: [NIL; ORDERS],
            free: 0,
        };
        // Cut the range into the largest aligned blocks, low addresses first, so that lists hold what is aligned best.
        let end = base + count as u64;
        let mut p = base;
        while p < end {
            let align = (p.trailing_zeros() as usize).min(MAX_ORDER);
            let fit = floor_log2(end - p);
            let order = align.min(fit);
            b.push(meta, p, order);
            b.free += 1usize << order;
            p += 1u64 << order;
        }
        b
    }

    pub fn base(&self) -> Pfn {
        self.base
    }

    pub fn count(&self) -> usize {
        self.count
    }

    /// Frames in free blocks.
    pub fn free_count(&self) -> usize {
        self.free
    }

    /// The index of `pfn` in this range's metadata, if it is in the range.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: the subtraction is checked by checked_sub
    pub fn index(&self, pfn: Pfn) -> Option<usize> {
        pfn.checked_sub(self.base)
            .filter(|&i| i < self.count as u64)
            .map(|i| i as usize)
    }

    /// Put the block at `pfn` (order `order`) on the free list. Does not touch `free`.
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: pfn is in the range (checked by every caller) and order is at most MAX_ORDER; links hold index + 1 of frames of the range
    fn push(&mut self, meta: &mut [Link], pfn: Pfn, order: usize) {
        let Some(i) = self.index(pfn) else { return };
        let old = self.heads[order];
        meta[i].head = order as u8 + 1;
        meta[i].prev = NIL;
        meta[i].next = old;
        if old != NIL {
            meta[(old - 1) as usize].prev = i as u32 + 1;
        }
        self.heads[order] = i as u32 + 1;
    }

    /// Take the block whose head is frame index `i` (order `order`) off its list.
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: i is the index of a free head of that order, so its links are indexes of frames of the range
    fn unlink(&mut self, meta: &mut [Link], i: usize, order: usize) {
        let (prev, next) = (meta[i].prev, meta[i].next);
        if prev == NIL {
            self.heads[order] = next;
        } else {
            meta[(prev - 1) as usize].next = next;
        }
        if next != NIL {
            meta[(next - 1) as usize].prev = prev;
        }
        meta[i].head = 0;
        meta[i].prev = NIL;
        meta[i].next = NIL;
    }

    /// Is a block of `order` or larger free?
    #[allow(clippy::indexing_slicing)] // INVARIANT: k ranges over the orders
    pub fn has_order(&self, order: usize) -> bool {
        (order.min(ORDERS)..ORDERS).any(|k| self.heads[k] != NIL)
    }

    /// Take a block of `order` (split from a larger one if needed). What the frames are for is the caller's.
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: order <= MAX_ORDER; the head index came off a free list, so it is a frame of the range
    pub fn alloc(&mut self, meta: &mut [Link], order: usize) -> Option<Pfn> {
        if order > MAX_ORDER {
            return None;
        }
        let mut k = (order..ORDERS).find(|&k| self.heads[k] != NIL)?;
        let i = (self.heads[k] - 1) as usize;
        self.unlink(meta, i, k);
        let pfn = self.base + i as u64;
        // Split: keep the low half, put the high half on the next list down.
        while k > order {
            k -= 1;
            self.push(meta, pfn + (1u64 << k), k);
        }
        self.free -= 1usize << order;
        Some(pfn)
    }

    /// Return a block to the free lists, merging with its buddy while the buddy is a free head of the same order. **Precondition** (the
    /// caller, the database layer above the leaf, guarantees it): the block was allocated from this range, is aligned to its order, and is
    /// not already free; a frame outside the range or a block freed twice corrupts the lists.
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: pfn is a frame of the range and the block lies inside it; order is at most MAX_ORDER
    pub fn free_block(&mut self, meta: &mut [Link], pfn: Pfn, order: usize) {
        self.free += 1usize << order;
        let (mut pfn, mut order) = (pfn, order);
        while order < MAX_ORDER {
            let buddy = pfn ^ (1u64 << order);
            let Some(bi) = self.index(buddy) else { break };
            if meta[bi].head != order as u8 + 1 {
                break;
            }
            self.unlink(meta, bi, order);
            pfn = pfn.min(buddy);
            order += 1;
        }
        self.push(meta, pfn, order);
    }

    /// Return `n` frames starting at `pfn` (the unused tail of a rounded-up allocation) as the largest aligned blocks that fit.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: p stays at most end, a frame number inside the range
    pub fn free_run(&mut self, meta: &mut [Link], pfn: Pfn, n: usize) {
        let end = pfn + n as u64;
        let mut p = pfn;
        while p < end {
            let align = (p.trailing_zeros() as usize).min(MAX_ORDER);
            let order = align.min(floor_log2(end - p));
            self.free_block(meta, p, order);
            p += 1u64 << order;
        }
    }

    /// The free blocks as `(first frame, order)`, lowest address first (tests and diagnostics: it allocates the list).
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: list links are indexes of frames of the range, as `audit` checks
    pub fn free_blocks(&self, meta: &[Link]) -> alloc::vec::Vec<(Pfn, usize)> {
        let mut out = alloc::vec::Vec::new();
        for order in 0..ORDERS {
            let mut at = self.heads[order];
            while at != NIL {
                let i = (at - 1) as usize;
                out.push((self.base + i as u64, order));
                at = meta[i].next;
            }
        }
        out.sort();
        out
    }

    /// Check the free lists and the metadata against each other and against `held` (the layer above's word for which frames are in use,
    /// by index in this range): every list entry is a head of that order, aligned, inside the range, with every frame of its block not
    /// held and no other head inside it; no list loops; no two free buddies of the same order sit unmerged; `free_count` is the total of
    /// the blocks; the frames nobody holds are exactly as many as the blocks hold; and every frame that claims to be a head is on a list.
    /// Together these say no frame is in two blocks (a block inside another puts a head inside it, and an entry listed twice makes its
    /// list loop) and every frame nobody holds is in a block. Allocates nothing (it runs under the leaf lock).
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: every index is checked against the range before use
    #[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under (an invariant check of the tests and the boot self-tests)
    pub fn audit(&self, meta: &[Link], held: &dyn Fn(usize) -> bool) -> Result<(), AuditError> {
        let mut total = 0usize;
        let mut listed = 0usize;
        for order in 0..ORDERS {
            let mut at = self.heads[order];
            let mut prev = NIL;
            let mut guard = 0usize;
            while at != NIL {
                guard += 1;
                if guard > self.count {
                    return Err(fault(Fault::Loops, 0, order as u64));
                }
                let i = (at - 1) as usize;
                if i >= self.count {
                    return Err(fault(Fault::LinkOutside, 0, order as u64));
                }
                let m = &meta[i];
                let pfn = self.base + i as u64;
                if m.head != order as u8 + 1 {
                    return Err(fault(Fault::NotAHead, pfn, order as u64));
                }
                if m.prev != prev {
                    return Err(fault(Fault::BackLink, pfn, 0));
                }
                if !pfn.is_multiple_of(1u64 << order) {
                    return Err(fault(Fault::Unaligned, pfn, order as u64));
                }
                if i + (1usize << order) > self.count {
                    return Err(fault(Fault::PastTheRange, pfn, order as u64));
                }
                for (j, link) in meta.iter().enumerate().skip(i).take(1usize << order) {
                    if held(j) {
                        return Err(fault(Fault::HeldButFree, self.base + j as u64, 0));
                    }
                    if j != i && link.head != 0 {
                        return Err(fault(Fault::HeadInside, self.base + j as u64, 0));
                    }
                }
                if order < MAX_ORDER {
                    let buddy = pfn ^ (1u64 << order);
                    if let Some(bi) = self.index(buddy) {
                        if meta[bi].head == order as u8 + 1 {
                            return Err(fault(Fault::Unmerged, pfn, order as u64));
                        }
                    }
                }
                total += 1usize << order;
                listed += 1;
                prev = at;
                at = m.next;
            }
        }
        if total != self.free {
            return Err(fault(Fault::FreeCount, total as u64, self.free as u64));
        }
        let mut unheld = 0usize;
        let mut heads = 0usize;
        for (j, m) in meta.iter().take(self.count).enumerate() {
            if !held(j) {
                unheld += 1;
            }
            if m.head != 0 {
                heads += 1;
            }
        }
        if unheld != total {
            return Err(fault(Fault::Lost, unheld as u64, total as u64));
        }
        if heads != listed {
            return Err(fault(Fault::StrayHeads, heads as u64, listed as u64));
        }
        Ok(())
    }
}
