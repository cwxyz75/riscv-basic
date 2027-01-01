//! The committed pages of a VMO: page number to frame, **sparse** (T207 PR 1). The map is an `FMap` from a chunk number (`page / 64`) to a leaf
//! of 64 slots, so the cost is one leaf (`LEAF_BYTES`) per *touched* chunk and nothing per untouched page: a page at 2 GiB costs one leaf, not an
//! outer vector of 196 KiB. Growth is **fallible** (KT9: class R): an insert that needs a new leaf reserves its room first and returns
//! `NoMemory` with nothing changed; removal never allocates (a leaf whose last entry goes is freed).

use crate::fmap::FMap;
use crate::frame::Pfn;
use falloc::Reserved;

/// Pages in one leaf.
pub const CHUNK: u64 = 64;
const NONE: u64 = u64::MAX;
/// A page that is explicitly empty: it reads as zeros whatever an ancestor holds, and has no frame (MM8: a decommit in a VMO that inherits).
const HOLE: u64 = u64::MAX - 1;
/// The tag of a page that is **out on swap** (T323, KERNEL-V1-SPEC 4.3 as amended 2026-12-01): a slot with bit 62 set and bit 63 clear holds the swap
/// slot number in its low 62 bits. The two reserved encodings `NONE` and `HOLE` have bit 63 set and a frame number is below 2^52, so the three kinds of
/// value cannot meet. No page-table entry ever holds a swap location: it is this index that says where the page went (a page goes out only after
/// every mapping of it is removed), and a fault on it asks the family.
const SWAP_TAG: u64 = 1 << 62;
/// The swap slot numbers the tag can hold: `0 .. SWAP_SLOT_MAX`.
pub const SWAP_SLOT_MAX: u64 = 1 << 62;

/// STR16: a frame number is below 2^44 (RVA23: 56-bit physical addresses, 4 KiB pages), so bits 44 to 61 of a frame's slot are free for the pager's mark: `PAGER_HAS` (bit 44: the pager holds the
/// page's bytes as of its last write-back, so a reclaim leaves `Owed`, not `None`) and `z` (bits 45 to 57: the byte of the page from which the kernel zeroes a supply of it). One helper masks them
/// (`pfn_of`), and every place a slot's value leaves the map as a frame number goes through it.
pub const PFN_BITS: u32 = 44;
pub const PFN_MASK: u64 = (1 << PFN_BITS) - 1;
const PAGER_HAS: u64 = 1 << PFN_BITS;
const Z_SHIFT: u32 = PFN_BITS + 1;
const Z_FIELD: u64 = 0x1fff << Z_SHIFT;
/// `z` of a page the pager holds whole: no byte of a supply of it is zeroed.
pub const Z_WHOLE: u16 = 4096;
/// The tag of a page the pager holds that has **no frame** (STR16, `Entry::Owed`): bit 63 set, the value neither `NONE` nor `HOLE`: `OWED_TAG | z`, `z` in `0..=4096`.
const OWED_TAG: u64 = 1 << 63;

/// Is `v` a frame number (not `NONE`, `HOLE`, an owed page or a swap tag)? A frame's mark bits do not matter.
const fn is_frame(v: u64) -> bool {
    v & (SWAP_TAG | (1 << 63)) == 0
}
/// Is `v` a swap slot (the tag)?
const fn is_swap(v: u64) -> bool {
    v >> 62 == 1
}
/// Is `v` an owed page (STR16)?
const fn is_owed(v: u64) -> bool {
    v >> 62 == 2
}
/// The frame number of a frame's slot: the mark masked off.
const fn pfn_of(v: u64) -> u64 {
    v & PFN_MASK
}
/// The slot of frame `pfn` marked `PAGER_HAS` with `z`.
const fn marked(pfn: u64, z: u16) -> u64 {
    pfn | PAGER_HAS | ((z as u64) << Z_SHIFT)
}
/// The `z` of a marked frame's slot, `None` for one that is not marked.
const fn mark_of(v: u64) -> Option<u16> {
    if v & PAGER_HAS == 0 {
        None
    } else {
        Some(((v & Z_FIELD) >> Z_SHIFT) as u16)
    }
}
/// What one leaf costs the kernel heap, as the allocator charges it (T254, OD153 Q3): the block of its 64 slots at its size class, and its entry
/// (the key, the box and the count) at its share of the map's chunks (`fmap::entry_bytes`). The map's own first chunk is the VMO record's
/// (`job::VMO_RECORD_BYTES`).
pub const LEAF_BYTES: u64 = crate::job::charged_bytes(CHUNK * 8)
    + crate::fmap::entry_bytes(core::mem::size_of::<(u64, Leaf)>());

/// The heap's frame bytes one object of `request` bytes may hold: its slab class's share of a frame (the frame less the slab's header, divided
/// among the objects), or whole frames for a run. Above `LEAF_BYTES`' figure, which is what a job is charged in kernel bytes: this one is the
/// commit the heap needs for it (OD228).
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: evaluated at compile time over the fixed sizes below (an overflow or a zero divisor fails the build); a slab class holds at least one object past its header
const fn frame_share(request: u64) -> u64 {
    let size = crate::job::charged_bytes(request);
    let frame = crate::frame::PAGE_SIZE;
    if size > crate::slab::MAX_SMALL as u64 {
        return size.div_ceil(frame) * frame;
    }
    let objects = frame / size - (crate::slab::HEADER_BYTES as u64).div_ceil(size);
    frame.div_ceil(objects)
}

/// The bytes of one chunk of the map of leaves (`fmap::CHUNK` entries).
const MAP_CHUNK_BYTES: u64 = (crate::fmap::CHUNK * core::mem::size_of::<(u64, Leaf)>()) as u64;

/// What one **promised** leaf (a leaf a VMO's job paid for ahead, OD228) may take of the heap's frames when a page builds it: its slots at
/// their class's share of a frame, its entry's share of the map's chunks (at most `4n / CHUNK + 1` of them, `fmap::entry_bytes`), and its
/// share of the list of chunks (a `Vec` header of 24 bytes a chunk, in a block that grows by doubling: the blocks taken on the way, which a
/// run gives back as ordinary headroom, add up to at most twice the last, itself at most twice the list, so 96 bytes a chunk; OD229 review).
pub const PROMISE_LEAF_BYTES: u64 = frame_share(CHUNK * 8)
    + ((frame_share(MAP_CHUNK_BYTES) + 96) * 4).div_ceil(crate::fmap::CHUNK as u64);

/// What a map takes of the heap's frames with its first leaf whatever its size (OD228): its first chunk, the spare chunk it keeps, and the
/// first block of its list of chunks.
pub const PROMISE_MAP_BYTES: u64 = 2 * frame_share(MAP_CHUNK_BYTES) + frame_share(128);

/// Of `PROMISE_MAP_BYTES`, what stays promised once the map's first leaf is built: the spare chunk, which `FMap::reserve` takes with the
/// second (the first insert uses the spare it made). It goes with the second leaf, when the map takes it (OD230: the promise follows what
/// the builds take; released with the first leaf, the per-leaf rounding happens to cover it in `kcore/tests/promise_cover.rs`, but nothing
/// bounds that rounding to do so).
pub const PROMISE_MAP_SPARE_BYTES: u64 = frame_share(MAP_CHUNK_BYTES);

/// Promised builds under way (OD228): a leaf a VMO's job paid for ahead is being built (`Vmo::put`). The kernel heap pays for what such a
/// build allocates from the headroom kept for promises, and only the hart that holds the job ledger's lock builds (so the count is that
/// hart's), which the heap checks too.
pub static PROMISED_BUILDS: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

/// Run `f`, the build of a promised leaf: what it allocates is paid for by the promise (`PROMISED_BUILDS`).
pub fn promised_build<R>(f: impl FnOnce() -> R) -> R {
    PROMISED_BUILDS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    let r = f();
    PROMISED_BUILDS.fetch_sub(1, core::sync::atomic::Ordering::Relaxed);
    r
}

/// The bytes promised to the leaves promised builds have built since boot (OD229, `debug_stat` 260): `PROMISE_LEAF_BYTES` a leaf, and
/// `PROMISE_MAP_BYTES` with a map's first. What the heap's frames for them may be (within `promise_frames` of it and the slack) is counted
/// apart, by the heap.
static PROMISED_BYTES_BUILT: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// A promised build built a leaf, `first` of its map: counted (`promised_bytes_built`).
pub fn note_promised_built(first: bool) {
    let bytes = if first {
        PROMISE_LEAF_BYTES.saturating_add(PROMISE_MAP_BYTES)
    } else {
        PROMISE_LEAF_BYTES
    };
    PROMISED_BYTES_BUILT.fetch_add(bytes, core::sync::atomic::Ordering::Relaxed);
}

/// The bytes promised to the leaves promised builds have built since boot (`note_promised_built`).
pub fn promised_bytes_built() -> u64 {
    PROMISED_BYTES_BUILT.load(core::sync::atomic::Ordering::Relaxed)
}

/// Is a promised build under way (on the hart that holds the job ledger's lock)?
pub fn building_promised() -> bool {
    PROMISED_BUILDS.load(core::sync::atomic::Ordering::Relaxed) != 0
}

/// The frames of commit the heap needs for `bytes` of promised index (`PROMISE_LEAF_BYTES` a leaf, `PROMISE_MAP_BYTES` a map): what
/// `Jobs::charge_heap_grant` charges.
pub const fn promise_frames(bytes: u64) -> u64 {
    bytes.div_ceil(crate::frame::PAGE_SIZE)
}

/// What the map says about a page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Entry {
    /// Nothing: an ancestor may show a page.
    None,
    /// Explicitly zero, no frame, shadows the ancestors.
    Hole,
    Frame(Pfn),
    /// The page is out on swap at this slot (T323): it has a place in the VMO's index and no frame.
    Swap(u64),
    /// STR16: a page of a file a pager made that the **pager holds** and the kernel has no frame for (a reclaim or a decommit took it): the pager is asked for it; the kernel zeroes the bytes
    /// of a supply of it from `z`. **Never a hole**: a hole reads as zeros. Counted as neither a frame nor a hole.
    Owed(u16),
}

impl Entry {
    /// The frame, if the entry is one.
    pub fn frame(self) -> Option<Pfn> {
        match self {
            Entry::Frame(p) => Some(p),
            _ => None,
        }
    }

    /// The swap slot, if the entry is one.
    pub fn swap_slot(self) -> Option<u64> {
        match self {
            Entry::Swap(n) => Some(n),
            _ => None,
        }
    }
}

/// A leaf's 64 slots, all `NONE`, or `None` when there is no memory (nothing is allocated then). The room is reserved exactly, so the box is
/// the vector's own allocation (no shrink, which could not fail softly).
fn new_slots() -> Option<alloc::boxed::Box<[u64; CHUNK as usize]>> {
    let mut v: alloc::vec::Vec<u64> = alloc::vec::Vec::new();
    v.try_reserve_exact(CHUNK as usize).ok()?;
    v.resize(CHUNK as usize, NONE);
    // (the box of a slice of exactly 64 is the array's: no copy, and a thin pointer, so that a leaf with its block of payers is the 56 bytes it was, STR5)
    alloc::boxed::Box::<[u64; CHUNK as usize]>::try_from(v.into_boxed_slice()).ok()
}

/// The state of a page of a pager's VMO (T317, KERNEL-V1-SPEC 4.4 as amended): **clean** when it is supplied, **dirty** once something wrote it
/// (a store through a mapping, a `vmo_write`), **in transit** from the pager's `pager_writeback_begin` until its `pager_writeback_done`; a page
/// written meanwhile is dirty again (NT's mapped page writer and Zircon's `ZX_PAGER_OP_WRITEBACK_BEGIN`/`END` have the same three states: clean,
/// dirty, and dirty-being-written). The two bits live in the page's leaf, so reclaim (T321) reads them with no mapping, a page takes no memory
/// for its state, and a slot's encodings stay the three they were (a frame, `NONE`, `HOLE`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PageState {
    Clean,
    Dirty,
    Transit,
}

/// One chunk: 64 slots and how many of them are not `NONE` (a frame or a hole). A leaf with `used == 0` exists only where a removal kept it
/// (`clear_keeping`).
#[derive(Debug)]
struct Leaf {
    /// (a boxed slice filled in place, not a boxed array: the array would be built on the stack first, half a KiB, KT13)
    slots: alloc::boxed::Box<[u64; CHUNK as usize]>,
    used: u8,
    /// Bit `i` is set when the page in slot `i` is dirty (T317). Only a frame has a bit.
    dirty: u64,
    /// Bit `i` is set when the page in slot `i` is in transit: written back and not yet confirmed (T317). Never both bits of a slot.
    transit: u64,
    /// Bit `i` is set when the page in slot `i` was used since the reclaim sweep last passed it (T321): supplied, read, faulted on, written. The sweep
    /// clears it (a second chance, as a clock's reference bit); a clean page whose bit is clear when the sweep comes is the next to be dropped. Only a
    /// frame has a bit.
    recent: u64,
    /// Bit `i` is set when the server has **granted** page `i` (STR4, OD394): the page may go from clean to dirty, or come into being by growth, once, in a pager's VMO. Going dirty
    /// spends the bit; a cut, the server's own decommit and `pager_revoke` clear it; a kernel reclaim of the clean page leaves it (the server is not told of a reclaim). Unlike the other masks it
    /// belongs to the slot, not to a frame: a bit may be set where the slot holds nothing, and a leaf that holds a bit is not freed.
    granted: u64,
    /// Who pays for each page's frame, when it is not the VMO's job (STR5, OD394: the writer pays): entry `i` is for the page in slot `i`, 0 for the VMO's job and otherwise the **index of the job plus one**. Made when the first
    /// page of the leaf is charged to a writer, and dropped, with its charge, when the last nonzero entry goes (`payers` counts them): a leaf with no payer but the VMO's job holds nothing here. A nonzero entry is
    /// only ever for a slot that holds a frame.
    payer: Option<PayerBlock>,
    /// How many entries of `payer` are not 0.
    payers: u8,
    /// The job (index plus one) whose kernel bytes the block was charged to, and that holds a use of it while the block lives: given back when the block goes (`take_payer`, `drop_empty_block`). 0 with no block.
    owner: u32,
}

// (a leaf with its block of payers is as big as it was: a map's chunk of leaves is one 512-byte class, which the slab's tests and the promise's sums count on)
const _: () = assert!(core::mem::size_of::<(u64, Leaf)>() == 64);

/// A leaf's block of payers (STR5): 64 entries of a `u32`, `PAYER_BYTES` of the kernel heap.
pub type PayerBlock = falloc::FBox<[u32; CHUNK as usize]>;

/// What a leaf's block of payers costs the kernel heap, as the allocator charges it (the job of the page that makes the block pays it in kernel bytes).
pub const PAYER_BYTES: u64 = crate::job::charged_bytes(CHUNK * 4);

/// What the removal of the payer of a page gave up (`PageMap::take_payer`): the job (index plus one) that paid for the page, and the owner (index plus one) of the block, when this was its
/// last entry and the block went with it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Unpaid {
    pub payer: u32,
    pub owner: Option<u32>,
}

impl Leaf {
    /// The bits of slot `slot` cleared (its frame went, or a new one came: the page is clean, whatever it was, and has not been used since).
    fn forget(&mut self, slot: usize) {
        let m = !(1u64 << (slot & 63));
        self.dirty &= m;
        self.transit &= m;
        self.recent &= m;
    }

    /// One step of the reclaim sweep in this leaf (`PageMap::reclaim_scan`; `base` is the page of slot 0, `start` the slot to begin at): the clean pages
    /// from `start` that were used since the sweep last passed are aged (their `recent` bit cleared), up to the end of the first run of pages that were
    /// not, which is returned with the slot the step ended at. `None` when the leaf has no clean frame from `start` on. A frame of its own (KT13).
    #[inline(never)]
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: slot indices are below CHUNK = 64; base + slot is a page number far below 2^64
    fn sweep(&mut self, base: u64, start: u64) -> Option<SweepStep> {
        let clean = self.frames() & !(self.dirty | self.transit);
        if clean & (!0u64 << start) == 0 {
            return None;
        }
        let (mut aged, mut run, mut stop) = (0u64, None::<(u64, u64)>, CHUNK);
        for slot in start..CHUNK {
            let bit = 1u64 << slot;
            if clean & bit == 0 {
                if run.is_some() {
                    stop = slot;
                    break;
                }
                continue;
            }
            if self.recent & bit != 0 {
                if run.is_some() {
                    stop = slot; // (not aged yet: the next step starts at it)
                    break;
                }
                self.recent &= !bit;
                aged |= bit;
            } else {
                run = Some(match run {
                    Some((a, _)) => (a, base + slot + 1),
                    None => (base + slot, base + slot + 1),
                });
            }
        }
        Some((aged, run, stop))
    }

    /// The slots that hold a frame, as a mask.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: the shift is below 64
    fn frames(&self) -> u64 {
        let mut m = 0u64;
        for (i, &v) in self.slots.iter().enumerate().take(CHUNK as usize) {
            if is_frame(v) {
                m |= 1u64 << i;
            }
        }
        m
    }
}

/// What one step of the reclaim sweep found in a leaf (`PageMap::reclaim_scan`, T321).
/// What one leaf's sweep found: the pages aged (a mask), the run of victims `(first page, end page)` if any, and the slot it ended at.
type SweepStep = (u64, Option<(u64, u64)>, u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Scan {
    /// The page number of the leaf's slot 0.
    pub base: u64,
    /// The clean pages the step passed that had been used since the last sweep: their `recent` bit is clear now (a second chance), as a mask over the
    /// leaf's slots from `base`. The caller takes the accessed flag from their mappings, so that a later use is seen.
    pub aged: u64,
    /// The first run of clean pages that had not been used: `(first page, end page)`, the victims. At most one run a step; it lies in the leaf.
    pub run: Option<(u64, u64)>,
    /// Where the next step begins.
    pub next: u64,
}

/// `PageMap::len`'s top bit: an entry changed since `take_changed` last said so.
const CHANGED: u32 = 1 << 31;

#[derive(Debug, Default)]
pub struct PageMap {
    leaves: FMap<u64, Leaf>,
    /// Frames (not holes, not slots), in the low 31 bits. A `u32` (a VMO has at most `USER_TOP / PAGE_SIZE` pages, far below 2^31): the two counts share the 8 bytes one
    /// `usize` had, so a VMO slot does not grow (the slot table builds one in a frame of its own, KT13). The top bit is `CHANGED`: an entry was put, removed or
    /// changed in kind (a frame, a hole, a swap slot, nothing) since `take_changed` last said so (VID4, OD418 (3)), which is what the family's shape counter is bumped
    /// by (`Vmos::vmo_in` reads it as the borrow of the node ends). Set by every method that changes what `entry` answers for a page, and by none that changes only a
    /// page's bits (dirty, in transit, recent).
    len: u32,
    /// Pages out on swap (T323), likewise.
    swapped: u32,
}

/// The runs of dirty pages `PageMap::dirty_runs` is building: those written to the caller's buffer, those counted, and the one still open (its first
/// page and the page after its last).
struct Runs<'a> {
    out: &'a mut [(u64, u64)],
    written: usize,
    total: usize,
    open: Option<(u64, u64)>,
}

impl Runs<'_> {
    /// The open run is over.
    fn flush(&mut self) {
        if let Some((a, b)) = self.open.take() {
            if let Some(slot) = self.out.get_mut(self.written) {
                *slot = (a, b.saturating_sub(a));
                self.written = self.written.saturating_add(1);
            }
            self.total = self.total.saturating_add(1);
        }
    }

    /// The dirty bits of leaf `key`, masked to the window: runs grow, join across leaves, and end at a clean page.
    #[inline(never)]
    fn leaf(&mut self, key: u64, bits: u64) {
        for slot in 0..CHUNK {
            let page = key.saturating_mul(CHUNK).saturating_add(slot);
            if bits >> slot & 1 == 0 {
                self.flush();
                continue;
            }
            match self.open {
                Some((a, next)) if next == page => self.open = Some((a, page.saturating_add(1))),
                _ => {
                    self.flush();
                    self.open = Some((page, page.saturating_add(1)));
                }
            }
        }
    }
}

impl PageMap {
    pub const fn new() -> PageMap {
        PageMap {
            leaves: FMap::new(),
            len: 0,
            swapped: 0,
        }
    }

    /// Say that something a climb reads changed in the node that owns this map but not in the map (its link or window): `take_changed` answers `true` next (`Vmo::set_parent`, `Vmo::set_inherit`).
    pub fn note_changed(&mut self) {
        self.len |= CHANGED;
    }

    /// Did an entry change since this was last asked (and clear the answer)? The family's shape counter is bumped when it did (VID4).
    pub fn take_changed(&mut self) -> bool {
        let changed = self.len & CHANGED != 0;
        self.len &= !CHANGED;
        changed
    }

    /// The whole map, leaving an empty one that says it changed: a node's index moved out (a SNAPSHOT's hidden node takes the source's, a node going), which
    /// changes what every lookup through the node sees (VID4).
    pub fn take_all(&mut self) -> PageMap {
        let old = core::mem::replace(self, PageMap::new());
        self.len |= CHANGED;
        old
    }

    /// The pages `0 .. pages` mapped to the frames `first ..` (the device and DMA VMOs, which are made once, with privilege).
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: first + pages is a frame range the caller checked
    pub fn from_run(pages: u64, first: Pfn) -> PageMap {
        let mut m = PageMap::new();
        for i in 0..pages {
            // (a privileged path that has always been infallible: a failure here aborts, as `Box::new` would; T177)
            assert!(
                m.put(i, first + i).is_ok(),
                "out of memory making a device or DMA VMO"
            );
        }
        m
    }

    /// Frames in the map.
    pub fn len(&self) -> usize {
        usize::try_from(self.len & !CHANGED).unwrap_or(usize::MAX)
    }

    pub fn is_empty(&self) -> bool {
        self.len & !CHANGED == 0
    }

    /// Leaves held, empty ones a removal kept included: the kernel bytes the index costs are `leaf_count() * LEAF_BYTES`.
    pub fn leaf_count(&self) -> usize {
        self.leaves.len()
    }

    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: the slot index is below CHUNK
    fn raw(&self, page: u64) -> u64 {
        match self.leaves.get(&(page / CHUNK)) {
            Some(l) => l.slots[(page % CHUNK) as usize],
            None => NONE,
        }
    }

    /// Pages out on swap (T323).
    pub fn swapped(&self) -> usize {
        usize::try_from(self.swapped).unwrap_or(usize::MAX)
    }

    pub fn get(&self, page: u64) -> Option<Pfn> {
        let v = self.raw(page);
        is_frame(v).then_some(pfn_of(v))
    }

    /// The swap slot of `page`, if it is out on swap (T323).
    pub fn swap_slot(&self, page: u64) -> Option<u64> {
        let v = self.raw(page);
        is_swap(v).then_some(v & !SWAP_TAG)
    }

    /// What the map says about `page`.
    pub fn entry(&self, page: u64) -> Entry {
        Self::decode(self.raw(page))
    }

    fn decode(v: u64) -> Entry {
        match v {
            NONE => Entry::None,
            HOLE => Entry::Hole,
            s if is_swap(s) => Entry::Swap(s & !SWAP_TAG),
            o if is_owed(o) => Entry::Owed((o & !OWED_TAG) as u16),
            pfn => Entry::Frame(pfn_of(pfn)),
        }
    }

    pub fn contains(&self, page: u64) -> bool {
        self.get(page).is_some()
    }

    /// Record that `page` is backed by `pfn`. `Err` if the memory for the bookkeeping cannot be had (nothing changed).
    pub fn insert(&mut self, page: u64, pfn: Pfn) -> Result<(), abi::status::Status> {
        // (STR16: a frame number leaves the mark bits free; RVA23's physical addresses are 56 bits)
        debug_assert!(pfn <= PFN_MASK, "a frame number above 2^44");
        self.put(page, pfn)
    }

    /// Record that `page` is explicitly empty (a frame it had is the caller's to free: `remove` or `get` it first). `Err` as `insert`.
    pub fn insert_hole(&mut self, page: u64) -> Result<(), abi::status::Status> {
        self.put(page, HOLE)
    }

    /// Record that `page` is out on swap at `slot` (T323; a frame it had is the caller's to free: `swap_out` it instead when the frame is the page's own,
    /// and take a slot it held first: `swap_slot`). `InvalidArgs` for a slot number the tag cannot hold (`SWAP_SLOT_MAX`), `NoMemory` as `insert`; nothing
    /// changed on an error.
    pub fn insert_swap(&mut self, page: u64, slot: u64) -> Result<(), abi::status::Status> {
        if slot >= SWAP_SLOT_MAX {
            return Err(abi::status::Status::InvalidArgs);
        }
        self.put(page, SWAP_TAG | slot)
    }

    /// The page's frame goes out to swap slot `slot` (T323): its entry becomes the slot, and the frame is returned (the caller frees it once the write is
    /// acknowledged and every translation of it was shot down). What the page's bits said (dirty, in transit, used) is gone with the frame. `None`, and
    /// nothing changed, when the page has no frame or the slot number is not one the tag can hold. Never allocates: the page has its place already.
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: the slot index is below CHUNK; len is at least 1 when a frame is replaced
    pub fn swap_out(&mut self, page: u64, slot: u64) -> Option<Pfn> {
        if slot >= SWAP_SLOT_MAX {
            return None;
        }
        let leaf = self.leaves.get_mut(&(page / CHUNK))?;
        let at = (page % CHUNK) as usize;
        let v = leaf.slots[at];
        if !is_frame(v) {
            return None;
        }
        leaf.slots[at] = SWAP_TAG | slot;
        leaf.forget(at);
        self.len -= 1;
        self.swapped += 1;
        self.len |= CHANGED;
        Some(pfn_of(v))
    }

    /// The page's slot is read back into frame `pfn` (T323): its entry becomes the frame, and the slot is returned (the caller frees it). The page counts as
    /// used (it was just faulted on). `None`, and nothing changed, when the page is not out on swap. Never allocates.
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: the slot index is below CHUNK; swapped is at least 1 when a slot is replaced
    pub fn swap_in(&mut self, page: u64, pfn: Pfn) -> Option<u64> {
        let leaf = self.leaves.get_mut(&(page / CHUNK))?;
        let at = (page % CHUNK) as usize;
        let v = leaf.slots[at];
        if !is_swap(v) || !is_frame(pfn) {
            return None;
        }
        leaf.slots[at] = pfn;
        leaf.forget(at);
        leaf.recent |= 1u64 << at;
        self.swapped -= 1;
        self.len += 1;
        self.len |= CHANGED;
        Some(v & !SWAP_TAG)
    }

    /// Turn a page that has a slot already (a frame, a hole or a swap slot) into a hole. Cannot fail; returns the frame it had (a swap slot it had is
    /// gone with the entry: read `swap_slot` first and free it).
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: the slot index is below CHUNK; len is at least 1 when a frame is replaced
    pub fn make_hole(&mut self, page: u64) -> Option<Pfn> {
        let leaf = self.leaves.get_mut(&(page / CHUNK))?;
        let slot = &mut leaf.slots[(page % CHUNK) as usize];
        if *slot == NONE {
            return None;
        }
        let old = core::mem::replace(slot, HOLE);
        leaf.forget((page % CHUNK) as usize);
        self.len |= CHANGED;
        match Self::decode(old) {
            Entry::Frame(pfn) => {
                self.len -= 1;
                Some(pfn)
            }
            Entry::Swap(_) => {
                self.swapped -= 1;
                None
            }
            _ => None,
        }
    }

    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: the slot index is below CHUNK; len counts frames; used counts non-NONE slots (at most 64)
    fn put(&mut self, page: u64, raw: u64) -> Result<(), abi::status::Status> {
        // (negative control `fault-pager-has-everywhere`: every frame is put with the mark set and a `z`, so that a decode that does not mask it is a bogus frame number)
        #[cfg(feature = "fault-pager-has-everywhere")]
        let raw = if is_frame(raw) && raw & PAGER_HAS == 0 {
            marked(raw, 0x155)
        } else {
            raw
        };
        let key = page / CHUNK;
        if !self.leaves.contains_key(&key) {
            self.leaves
                .reserve(1)
                .map_err(|_| abi::status::Status::NoMemory)?;
            let slots = new_slots().ok_or(abi::status::Status::NoMemory)?;
            self.leaves
                .insert_reserved(
                    key,
                    Leaf {
                        slots,
                        used: 0,
                        dirty: 0,
                        transit: 0,
                        recent: 0,
                        granted: 0,
                        payer: None,
                        payers: 0,
                        owner: 0,
                    },
                )
                .reserved();
        }
        self.len |= CHANGED;
        if let Some(leaf) = self.leaves.get_mut(&key) {
            let slot = &mut leaf.slots[(page % CHUNK) as usize];
            let was_frame = is_frame(*slot);
            let was_swap = is_swap(*slot);
            let was_none = *slot == NONE;
            let now_frame = is_frame(raw);
            let now_swap = is_swap(raw);
            *slot = raw;
            leaf.forget((page % CHUNK) as usize);
            if now_frame {
                leaf.recent |= 1u64 << (page % CHUNK);
            }
            if was_none {
                leaf.used += 1;
            }
            if now_frame && !was_frame {
                self.len += 1;
            } else if was_frame && !now_frame {
                self.len -= 1;
            }
            if now_swap && !was_swap {
                self.swapped += 1;
            } else if was_swap && !now_swap {
                self.swapped -= 1;
            }
        }
        Ok(())
    }

    // ---- STR16: what the pager holds of a page the kernel has no frame for, and of a frame ----

    /// The `z` of the page at `page` if its frame carries the mark `PAGER_HAS` (the pager holds the page's bytes as of its last write-back).
    pub fn mark(&self, page: u64) -> Option<u16> {
        let v = self.raw(page);
        if is_frame(v) {
            mark_of(v)
        } else {
            None
        }
    }

    /// The `z` of the page at `page` if the pager holds it and the kernel has no frame (`Entry::Owed`).
    pub fn owed(&self, page: u64) -> Option<u16> {
        match self.entry(page) {
            Entry::Owed(z) => Some(z),
            _ => None,
        }
    }

    /// Mark the frame at `page`: the pager holds its bytes, and a supply of it is zeroed from `z`. `false`, nothing changed, when the page has no frame. Changes no answer of a lookup (no `CHANGED`).
    /// Never allocates.
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: the slot index is below CHUNK
    pub fn set_mark(&mut self, page: u64, z: u16) -> bool {
        debug_assert!(z <= Z_WHOLE);
        let Some(leaf) = self.leaves.get_mut(&(page / CHUNK)) else {
            return false;
        };
        let slot = &mut leaf.slots[(page % CHUNK) as usize];
        if !is_frame(*slot) {
            return false;
        }
        *slot = marked(pfn_of(*slot), z.min(Z_WHOLE));
        true
    }

    /// Take the mark off the frame at `page`. Never allocates.
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: the slot index is below CHUNK
    pub fn clear_mark(&mut self, page: u64) {
        if let Some(leaf) = self.leaves.get_mut(&(page / CHUNK)) {
            let slot = &mut leaf.slots[(page % CHUNK) as usize];
            if is_frame(*slot) {
                *slot = pfn_of(*slot);
            }
        }
    }

    /// The pager's copy of the page at `page` keeps its bytes past `z` no longer in the kernel's eyes: a marked frame's or an owed page's `z` falls to `z` if it is higher. A page that is neither is left.
    /// Never allocates.
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: the slot index is below CHUNK
    pub fn lower_z(&mut self, page: u64, z: u16) {
        let Some(leaf) = self.leaves.get_mut(&(page / CHUNK)) else {
            return;
        };
        let bit = 1u64 << (page % CHUNK);
        let in_transit = leaf.transit & bit != 0;
        let slot = &mut leaf.slots[(page % CHUNK) as usize];
        let v = *slot;
        if is_frame(v) {
            if let Some(old) = mark_of(v) {
                *slot = marked(pfn_of(v), old.min(z));
            } else if in_transit && z < Z_WHOLE {
                // (a page in transit: the pager may have copied it already, and keeps the old bytes past `z`: the writeback's end must not take its copy for whole)
                *slot = marked(pfn_of(v), z);
            }
        } else if is_owed(v) {
            *slot = OWED_TAG | u64::from(((v & !OWED_TAG) as u16).min(z));
        }
    }

    /// The pager holds the page at `page` whole: a marked frame with `z` 4096, or an owed page with `z` 4096.
    pub fn held_whole(&self, page: u64) -> bool {
        match self.raw(page) {
            v if is_frame(v) => mark_of(v) == Some(Z_WHOLE),
            v if is_owed(v) => v & !OWED_TAG == u64::from(Z_WHOLE),
            _ => false,
        }
    }

    /// The marked frame at `page` becomes an owed page **in place** (a reclaim or a decommit of a page the pager holds, STR16): no leaf is freed, `used` is unchanged, the frame count is one
    /// less, the page's bits (dirty, in transit, used) go with its frame, and its grant stays when `keep_grant` (a reclaim: the server is not told). The frame is returned. `None`, nothing
    /// changed, when the page has no marked frame. The caller took the page's payer first (`take_payer`: a slot with no frame has none). Never allocates.
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: the slot index is below CHUNK; len is at least 1 when a frame is replaced
    pub fn frame_to_owed(&mut self, page: u64, keep_grant: bool) -> Option<Pfn> {
        let leaf = self.leaves.get_mut(&(page / CHUNK))?;
        let at = (page % CHUNK) as usize;
        let v = leaf.slots[at];
        let z = if is_frame(v) {
            mark_of(v)?
        } else {
            return None;
        };
        leaf.slots[at] = OWED_TAG | u64::from(z);
        leaf.forget(at);
        if !keep_grant {
            leaf.granted &= !(1u64 << at);
        }
        self.len -= 1;
        self.len |= CHANGED;
        Some(pfn_of(v))
    }

    /// Put frame `pfn` at `page` with the mark `z` (a supply into an owed page or a page the pager holds): as `insert`, and marked. Replaces an owed slot or nothing; `NoMemory` as `insert`.
    pub fn insert_marked(
        &mut self,
        page: u64,
        pfn: Pfn,
        z: u16,
    ) -> Result<(), abi::status::Status> {
        self.put(page, marked(pfn, z.min(Z_WHOLE)))
    }

    /// The pages `first .. end` (at most 64) that are in transit, as a mask (bit `i` is page `first + i`): what `end_writeback` is about to make clean.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: end - first is at most 64, so the shifts are below 64
    pub fn transit_mask(&self, first: u64, end: u64) -> u64 {
        debug_assert!(end.saturating_sub(first) <= CHUNK);
        let mut m = 0u64;
        let mut at = first;
        while at < end {
            let key = at / CHUNK;
            let stop = end.min((key + 1) * CHUNK);
            if let Some(leaf) = self.leaves.get(&key) {
                let w = Self::window(key, at, stop);
                let bits = (leaf.transit & w) >> (at - key * CHUNK);
                m |= bits << (at - first);
            }
            at = stop;
        }
        m
    }

    /// The rise of the watermark passes the page at `page`, which the pager holds whole (STR16): a marked frame loses its mark, and an owed page becomes nothing, in place. **No `CHANGED`**: the page
    /// is asked for before the rise as after it (below the watermark), so no climb's answer moved and the family's shape is not bumped. A leaf it empties is freed when the map holds more than `keep`
    /// leaves (the caller credits it by the difference in `leaf_count`). Never allocates.
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: the slot index is below CHUNK; used is at least 1 for a slot that is not NONE
    pub fn pass_whole(&mut self, page: u64, keep: u64) {
        let key = page / CHUNK;
        let Some(leaf) = self.leaves.get_mut(&key) else {
            return;
        };
        let at = (page % CHUNK) as usize;
        let v = leaf.slots[at];
        if is_frame(v) {
            if mark_of(v).is_some() {
                leaf.slots[at] = pfn_of(v);
            }
            return;
        }
        if !is_owed(v) {
            return;
        }
        leaf.slots[at] = NONE;
        leaf.used -= 1;
        let gone = leaf.used == 0
            && leaf.granted == 0
            && leaf.payers == 0
            && self.leaves.len() as u64 > keep;
        if gone {
            self.leaves.remove(&key);
        }
    }

    /// The state of the page at `page` (T317): `None` unless it has a frame. A VMO that is not a pager's never has a bit set, so its pages read `Clean`.
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: the slot index is below CHUNK
    pub fn state(&self, page: u64) -> Option<PageState> {
        let leaf = self.leaves.get(&(page / CHUNK))?;
        let slot = (page % CHUNK) as usize;
        let v = leaf.slots[slot];
        if !is_frame(v) {
            return None;
        }
        let bit = 1u64 << slot;
        Some(if leaf.dirty & bit != 0 {
            PageState::Dirty
        } else if leaf.transit & bit != 0 {
            PageState::Transit
        } else {
            PageState::Clean
        })
    }

    /// The page was written: it is dirty now, whatever it was (a page in transit that is written meanwhile is dirty again, and `writeback_done` leaves
    /// it so). Returns whether its state changed (it was not dirty); a page with no frame is left alone (false). Never allocates.
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: the slot index is below CHUNK
    pub fn mark_dirty(&mut self, page: u64) -> bool {
        let Some(leaf) = self.leaves.get_mut(&(page / CHUNK)) else {
            return false;
        };
        let slot = (page % CHUNK) as usize;
        let v = leaf.slots[slot];
        if !is_frame(v) {
            return false;
        }
        let bit = 1u64 << slot;
        let was = leaf.dirty & bit != 0;
        leaf.dirty |= bit;
        leaf.transit &= !bit;
        leaf.recent |= bit; // (a page that was written was used)
                            // (STR4: going dirty from clean or in transit spends the page's grant, whoever wrote it; a write to a page dirty already spends nothing)
        if !was {
            leaf.granted &= !bit;
        }
        !was
    }

    /// May the page at `page` become dirty now (STR4)? It is dirty already, or the server granted it: a store to a page of a pager's VMO needs this. A page in transit is not dirty:
    /// a store to it needs a new grant, since a file system that never overwrites a block has the old one on its way out.
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: the slot index is below CHUNK
    pub fn admits_dirty(&self, page: u64) -> bool {
        // (negative control `fault-trap-transit-keeps-grant`: a page in transit is admitted as it was, with the grant it spent before)
        #[cfg(feature = "fault-trap-transit-keeps-grant")]
        let extra = |l: &Leaf| l.transit;
        #[cfg(not(feature = "fault-trap-transit-keeps-grant"))]
        let extra = |_: &Leaf| 0;
        self.leaves
            .get(&(page / CHUNK))
            .is_some_and(|l| (l.dirty | l.granted | extra(l)) & (1u64 << (page % CHUNK)) != 0)
    }

    /// The first page of `first .. end` that may not become dirty now (`admits_dirty`), or `None`. One lookup of each leaf the range touches, not one of each page.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: the key range is the leaves the page range touches; a window is below 64 bits
    pub fn first_ungranted(&self, first: u64, end: u64) -> Option<u64> {
        let mut page = first;
        while page < end {
            let key = page / CHUNK;
            let have = self.leaves.get(&key).map_or(0, |l| l.dirty | l.granted);
            let missing = !have & Self::window(key, page, end);
            if missing != 0 {
                return Some(key * CHUNK + u64::from(missing.trailing_zeros()));
            }
            page = (key + 1) * CHUNK;
        }
        None
    }

    /// Make the leaf that holds `page` if the map has none (STR4: a grant makes the leaves of its range first, so that spending it never allocates). `Ok(true)` when one was made. `NoMemory`,
    /// nothing changed. The caller charged the leaf.
    pub fn make_leaf(&mut self, page: u64) -> Result<bool, abi::status::Status> {
        let key = page / CHUNK;
        if self.leaves.contains_key(&key) {
            return Ok(false);
        }
        self.leaves
            .reserve(1)
            .map_err(|_| abi::status::Status::NoMemory)?;
        let slots = new_slots().ok_or(abi::status::Status::NoMemory)?;
        self.leaves
            .insert_reserved(
                key,
                Leaf {
                    slots,
                    used: 0,
                    dirty: 0,
                    transit: 0,
                    recent: 0,
                    granted: 0,
                    payer: None,
                    payers: 0,
                    owner: 0,
                },
            )
            .reserved();
        Ok(true)
    }

    /// Grant the pages `first .. end` (STR4): their bits are set. Only the leaf of `first` is touched (the caller made it with `make_leaf`, and the range ends in it); returns how many bits
    /// were newly set. Never allocates.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: the window is below 64 bits
    pub fn grant(&mut self, first: u64, end: u64) -> u64 {
        let key = first / CHUNK;
        let Some(leaf) = self.leaves.get_mut(&key) else {
            return 0;
        };
        let add = Self::window(key, first, end) & !leaf.granted;
        leaf.granted |= add;
        u64::from(add.count_ones())
    }

    /// Take back the grants of `first .. end` (STR4: a cut, a decommit, a `pager_revoke`): returns how many bits were set. A leaf left with no page and no bit is freed when the map holds more than
    /// `keep` leaves (the caller credits it by the difference in `leaf_count`). Never allocates.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: as `begin_writeback`
    pub fn revoke(&mut self, first: u64, end: u64, keep: u64) -> u64 {
        if first >= end {
            return 0;
        }
        let mut n = 0u64;
        let mut at = first / CHUNK;
        while let Some(key) = self.next_leaf(at, (end - 1) / CHUNK) {
            let mut free = false;
            if let Some(leaf) = self.leaves.get_mut(&key) {
                let gone = leaf.granted & Self::window(key, first, end);
                leaf.granted &= !gone;
                n += u64::from(gone.count_ones());
                free = leaf.used == 0 && leaf.granted == 0 && leaf.payers == 0;
            }
            if free && self.leaves.len() as u64 > keep {
                self.leaves.remove(&key);
            }
            at = key + 1;
        }
        n
    }

    /// The page after the last page at or above `from` that holds a grant (0 if none): a cut's range reaches it, so that the grants ahead of the file's old end go with it (the caller's `from` is that
    /// end). It looks at the leaves from `from` on only, which are the grants ahead of the end and the kernel's own growth pages, so the look is as long as what the server granted ahead.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: a bit index is below 64; a leaf number is a page number / CHUNK
    pub fn grant_end(&self, from: u64) -> u64 {
        self.leaves
            .range(from / CHUNK..)
            .rev()
            .find(|(_, l)| l.granted != 0)
            .map_or(0, |(&k, l)| {
                k * CHUNK + u64::from(64 - l.granted.leading_zeros())
            })
    }

    /// Every page of `first .. end` that is in transit is dirty again (STR4, `pager_writeback_fail`): it keeps the reservation it spent. Returns how many, and the smallest span
    /// `lo .. hi` that holds them (`lo == hi` when none). Never allocates.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: as `begin_writeback`
    pub fn fail_writeback(&mut self, first: u64, end: u64) -> (u64, u64, u64) {
        if first >= end {
            return (0, 0, 0);
        }
        let (mut n, mut lo, mut hi) = (0u64, u64::MAX, 0u64);
        let mut at = first / CHUNK;
        while let Some(key) = self.next_leaf(at, (end - 1) / CHUNK) {
            if let Some(leaf) = self.leaves.get_mut(&key) {
                let moved = leaf.transit & Self::window(key, first, end);
                leaf.transit &= !moved;
                leaf.dirty |= moved;
                if moved != 0 {
                    n += u64::from(moved.count_ones());
                    lo = lo.min(key * CHUNK + u64::from(moved.trailing_zeros()));
                    hi = hi.max(key * CHUNK + u64::from(64 - moved.leading_zeros()));
                }
            }
            at = key + 1;
        }
        if n == 0 {
            return (0, 0, 0);
        }
        (n, lo, hi)
    }

    /// How many pages of the map hold a grant (a leak check).
    pub fn granted_count(&self) -> u64 {
        self.leaves
            .values()
            .map(|l| u64::from(l.granted.count_ones()))
            .sum()
    }

    /// Put a clean page in transit to swap (T324): its frame is being written out. `false`, and nothing changed, when the page has no frame or is dirty or in
    /// transit already. Never allocates.
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: the slot index is below CHUNK
    pub fn set_transit(&mut self, page: u64) -> bool {
        let Some(leaf) = self.leaves.get_mut(&(page / CHUNK)) else {
            return false;
        };
        let slot = (page % CHUNK) as usize;
        if !is_frame(leaf.slots[slot]) {
            return false;
        }
        let bit = 1u64 << slot;
        if (leaf.dirty | leaf.transit) & bit != 0 {
            return false;
        }
        leaf.transit |= bit;
        true
    }

    /// A page of an ordinary VMO that was in transit to swap is clean again (T324): it was used or written, or its write-out was given up. Returns whether it
    /// was in transit. A pager's page in transit (a writeback) is the pager's, and is never ended here: callers use this for VMOs with no pager. Never allocates.
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: the slot index is below CHUNK
    pub fn cancel_transit(&mut self, page: u64) -> bool {
        let Some(leaf) = self.leaves.get_mut(&(page / CHUNK)) else {
            return false;
        };
        let bit = 1u64 << (page % CHUNK);
        let was = leaf.transit & bit != 0;
        leaf.transit &= !bit;
        was
    }

    /// Every page in transit to swap is clean again (T324: a SNAPSHOT moved the whole index into a hidden node, where no write-out is under way for it). For an
    /// ordinary VMO's map only: a pager's pages in transit are a writeback. Never allocates.
    pub fn cancel_all_transit(&mut self) {
        for leaf in self.leaves.values_mut() {
            leaf.transit = 0;
        }
    }

    /// The page was used (a read, a fault, a mapping made): it will not be taken by the sweep that comes next (T321). Returns whether its bit changed; a
    /// page with no frame is left alone (false). Never allocates.
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: the slot index is below CHUNK
    pub fn touch(&mut self, page: u64) -> bool {
        let Some(leaf) = self.leaves.get_mut(&(page / CHUNK)) else {
            return false;
        };
        let slot = (page % CHUNK) as usize;
        let v = leaf.slots[slot];
        if !is_frame(v) {
            return false;
        }
        let bit = 1u64 << slot;
        let was = leaf.recent & bit != 0;
        leaf.recent |= bit;
        !was
    }

    /// `touch`, and for an ordinary VMO's map (`ordinary`: no pager) `cancel_transit` too, in the one lookup a use costs (T324: the fault path's hot spot): `None`
    /// when the page has no frame (nothing changed); otherwise `Some(whether a write-out of it was under way and is ended)`. Never allocates.
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: the slot index is below CHUNK
    pub fn used(&mut self, page: u64, ordinary: bool) -> Option<bool> {
        let leaf = self.leaves.get_mut(&(page / CHUNK))?;
        let slot = (page % CHUNK) as usize;
        if !is_frame(leaf.slots[slot]) {
            return None;
        }
        let bit = 1u64 << slot;
        leaf.recent |= bit;
        let was = ordinary && leaf.transit & bit != 0;
        if was {
            leaf.transit &= !bit;
        }
        Some(was)
    }

    /// The frames of the pages `first .. first + out.len()` (at most 64 pages), each in its place in `out`, with which have one, which are in transit and which
    /// are dirty (bit `i` is page `first + i`): one lookup of each leaf the window touches. A fault-around's whole window at once.
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: at most 64 pages, so every shift is below 64; a slot index is below CHUNK
    #[inline(never)]
    pub fn frames_in(&self, first: u64, out: &mut [Pfn]) -> (u64, u64, u64) {
        let end = first.saturating_add((out.len() as u64).min(64));
        let (mut mask, mut transit, mut dirty, mut p) = (0u64, 0u64, 0u64, first);
        while p < end {
            let base = p - p % CHUNK;
            let stop = end.min(base + CHUNK);
            if let Some(leaf) = self.leaves.get(&(base / CHUNK)) {
                for pg in p..stop {
                    let (slot, i) = ((pg - base) as usize, pg - first);
                    let v = leaf.slots[slot];
                    if is_frame(v) {
                        out[i as usize] = pfn_of(v);
                        mask |= 1u64 << i;
                        transit |= (leaf.transit >> slot & 1) << i;
                        dirty |= (leaf.dirty >> slot & 1) << i;
                    }
                }
            }
            p = stop;
        }
        (mask, transit, dirty)
    }

    /// Was the page used since the sweep last passed it (T321)? False for a page with no frame.
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: the slot index is below CHUNK
    pub fn is_recent(&self, page: u64) -> bool {
        self.leaves.get(&(page / CHUNK)).is_some_and(|l| {
            l.recent >> (page % CHUNK) & 1 != 0 && l.frames() >> (page % CHUNK) & 1 != 0
        })
    }

    /// One step of the reclaim sweep (T321): from page `from`, the first leaf (at or after it) that has a clean frame at or after `from`. Every clean
    /// page of it up to the end of the first run of victims is looked at: a page that was used since the sweep last passed (`recent`) is **aged** (the
    /// bit cleared, the page left in place, in the mask), and the first run of pages that were not used is returned as the victims; a page that is
    /// not clean (dirty, in transit) or has no frame ends a run and is never named. The step ends at the run, or at the end of the leaf when there was
    /// none, and `next` says where to go on. `None` when no clean frame is left from `from` on. Never allocates.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: slot indices are below CHUNK; the page of a slot is its leaf's base plus the index, far below 2^64
    pub fn reclaim_scan(&mut self, from: u64) -> Option<Scan> {
        let mut at = from;
        loop {
            let key = self.leaf_at_or_after(at / CHUNK)?;
            let start = if key == at / CHUNK { at % CHUNK } else { 0 };
            let leaf = self.leaves.get_mut(&key)?;
            let base = key * CHUNK;
            if let Some((aged, run, stop)) = leaf.sweep(base, start) {
                return Some(Scan {
                    base,
                    aged,
                    run,
                    next: base + stop,
                });
            }
            at = key.checked_add(1)?.checked_mul(CHUNK)?;
        }
    }

    /// The number of the first leaf at or after `key` (a frame of its own: KT13).
    #[inline(never)]
    fn leaf_at_or_after(&self, key: u64) -> Option<u64> {
        self.leaves.range(key..).next().map(|(&k, _)| k)
    }

    /// The bits of the pages `first .. end` that `leaf` (number `key`) holds, as a mask over its slots.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: lo < hi <= CHUNK = 64, so the shifts are below 64 and the range arithmetic cannot wrap
    fn window(key: u64, first: u64, end: u64) -> u64 {
        let base = key * CHUNK;
        let lo = first.max(base) - base;
        let hi = end.min(base + CHUNK) - base;
        if hi <= lo {
            return 0;
        }
        let upto = if hi >= 64 { u64::MAX } else { (1u64 << hi) - 1 };
        upto & !((1u64 << lo) - 1)
    }

    /// Begin a writeback of the pages `first .. end`: each dirty page is in transit now. Returns how many changed. Never allocates.
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: the key range is the leaves the page range touches; a set bit of a 64-bit mask is a slot index
    pub fn begin_writeback(&mut self, first: u64, end: u64) -> u64 {
        if first >= end {
            return 0;
        }
        let mut n = 0u64;
        let mut at = first / CHUNK;
        while let Some(key) = self.next_leaf(at, (end - 1) / CHUNK) {
            if let Some(leaf) = self.leaves.get_mut(&key) {
                let moved = leaf.dirty & Self::window(key, first, end);
                leaf.dirty &= !moved;
                leaf.transit |= moved;
                n += u64::from(moved.count_ones());
                // (STR16: the pager copies the page as it is now, whole: what a mark said of an older copy is not about this one)
                let mut m = moved;
                while m != 0 {
                    let slot = &mut leaf.slots[m.trailing_zeros() as usize];
                    if is_frame(*slot) {
                        *slot = pfn_of(*slot);
                    }
                    m &= m - 1;
                }
            }
            at = key + 1;
        }
        n
    }

    /// The number of the first leaf from `at` to `last` (inclusive) that the map holds (a cursor: the leaves are mutated one at a time).
    fn next_leaf(&self, at: u64, last: u64) -> Option<u64> {
        if at > last {
            return None;
        }
        self.leaves.range(at..=last).next().map(|(&k, _)| k)
    }

    /// End a writeback of the pages `first .. end`: each page still in transit is clean; a page written meanwhile (dirty again) stays dirty. Returns
    /// how many became clean. Never allocates.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: as `begin_writeback`
    pub fn end_writeback(&mut self, first: u64, end: u64) -> u64 {
        if first >= end {
            return 0;
        }
        let mut n = 0u64;
        let mut at = first / CHUNK;
        while let Some(key) = self.next_leaf(at, (end - 1) / CHUNK) {
            if let Some(leaf) = self.leaves.get_mut(&key) {
                let moved = leaf.transit & Self::window(key, first, end);
                leaf.transit &= !moved;
                leaf.recent |= moved; // (it was written a moment ago: it starts its life clean as a used page)
                n += u64::from(moved.count_ones());
            }
            at = key + 1;
        }
        n
    }

    /// Is any page of `first .. end` dirty or in transit (a page that must not be dropped)? Never allocates.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: as `begin_writeback`
    pub fn any_unclean(&self, first: u64, end: u64) -> bool {
        if first >= end {
            return false;
        }
        self.leaves
            .range(first / CHUNK..=(end - 1) / CHUNK)
            .any(|(&key, leaf)| (leaf.dirty | leaf.transit) & Self::window(key, first, end) != 0)
    }

    /// How many pages of the map are dirty or in transit (a leak check, and what reclaim must skip).
    pub fn unclean_count(&self) -> u64 {
        self.leaves
            .values()
            .map(|l| u64::from((l.dirty | l.transit).count_ones()))
            .sum()
    }

    /// The runs of dirty pages (not those in transit) inside `first .. end`, in order, as (first page, pages): up to `out.len()` of them go to `out`.
    /// Returns (runs written, runs in all), so a caller whose buffer was short knows how many there were (Zircon's `actual` and `avail`). A run stops
    /// at a page that is not dirty, and at the end of the window. The cost is the leaves the window touches. Never allocates.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: first < end, so end - 1 does not wrap
    pub fn dirty_runs(&self, first: u64, end: u64, out: &mut [(u64, u64)]) -> (usize, usize) {
        if first >= end {
            return (0, 0);
        }
        let mut runs = Runs {
            out,
            written: 0,
            total: 0,
            open: None,
        };
        for (&key, leaf) in self.leaves.range(first / CHUNK..=(end - 1) / CHUNK) {
            runs.leaf(key, leaf.dirty & Self::window(key, first, end));
        }
        runs.flush();
        (runs.written, runs.total)
    }

    /// The first run of dirty pages (not those in transit) inside `first .. end`, as (first page, pages), stopping at the end of that run: the cost is
    /// the leaves up to it, not the whole window (the notice to a pager). Never allocates.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: first < end, so end - 1 does not wrap; a run lies inside the window
    pub fn first_dirty_run(&self, first: u64, end: u64) -> Option<(u64, u64)> {
        if first >= end {
            return None;
        }
        let mut open: Option<(u64, u64)> = None;
        for (&key, leaf) in self.leaves.range(first / CHUNK..=(end - 1) / CHUNK) {
            let bits = leaf.dirty & Self::window(key, first, end);
            if let Some((_, next)) = open {
                // (a run continues only into the next page, in this leaf or the one after)
                if next != key.saturating_mul(CHUNK) {
                    break;
                }
            }
            for slot in 0..CHUNK {
                if bits >> slot & 1 == 0 {
                    if open.is_some() {
                        return open.map(|(a, b)| (a, b - a));
                    }
                    continue;
                }
                let page = key * CHUNK + slot;
                open = Some(match open {
                    Some((a, _)) => (a, page + 1),
                    None => (page, page + 1),
                });
            }
        }
        open.map(|(a, b)| (a, b - a))
    }

    /// The first page at or after `from` with an entry (a frame or a hole), and what it is (an allocation-free walk over the map).
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: the slot index is below CHUNK; the key times CHUNK is a page number below 2^64 / 64 * 64
    pub fn next_entry_at_or_after(&self, from: u64) -> Option<(u64, Entry)> {
        let first_key = from / CHUNK;
        for (&key, leaf) in self.leaves.range(first_key..) {
            let start = if key == first_key {
                (from % CHUNK) as usize
            } else {
                0
            };
            for slot in start..CHUNK as usize {
                let v = leaf.slots[slot];
                if v != NONE {
                    return Some((key * CHUNK + slot as u64, Self::decode(v)));
                }
            }
        }
        None
    }

    /// Frames (not holes) in the pages `first .. end`, without allocating: the cost is the leaves the range touches, not its length.
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: the slot index is below CHUNK; lo and hi are inside the range, so hi - lo is at most 64
    pub fn count_frames_in(&self, first: u64, end: u64) -> u64 {
        self.count_in(first, end, is_frame)
    }

    /// `count_frames_in` in a slice (T208, KW1): the frames of at most `max_leaves` leaves of `first .. end` (the leaves that exist, holes of the range
    /// are skipped at no cost), and the page to go on from (`end` when the range is done). The work is `max_leaves` leaves, whatever the range.
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: as `count_frames_in`; `next` is at most `end`
    pub fn count_frames_slice(&self, first: u64, end: u64, max_leaves: usize) -> (u64, u64) {
        if first >= end {
            return (0, end);
        }
        let mut n = 0;
        for (seen, (&key, leaf)) in self
            .leaves
            .range(first / CHUNK..=(end - 1) / CHUNK)
            .enumerate()
        {
            if seen == max_leaves {
                // (this leaf is the first of the next slice)
                return (n, (key * CHUNK).max(first));
            }
            let lo = first.max(key * CHUNK) - key * CHUNK;
            let hi = end.min(key * CHUNK + CHUNK) - key * CHUNK;
            n += leaf.slots[lo as usize..hi as usize]
                .iter()
                .filter(|&&v| is_frame(v))
                .count() as u64;
        }
        (n, end)
    }

    /// Pages out on swap in the pages `first .. end` (T323), as `count_frames_in` counts frames.
    pub fn count_swapped_in(&self, first: u64, end: u64) -> u64 {
        self.count_in(first, end, is_swap)
    }

    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: as `count_frames_in`
    fn count_in(&self, first: u64, end: u64, which: fn(u64) -> bool) -> u64 {
        if first >= end {
            return 0;
        }
        let mut n = 0;
        for (&key, leaf) in self.leaves.range(first / CHUNK..=(end - 1) / CHUNK) {
            let lo = first.max(key * CHUNK) - key * CHUNK;
            let hi = end.min(key * CHUNK + CHUNK) - key * CHUNK;
            n += leaf.slots[lo as usize..hi as usize]
                .iter()
                .filter(|&&v| which(v))
                .count() as u64;
        }
        n
    }

    /// Remove the frames of `first .. end`, up to `out.len()` of them, into `out` (in page order); returns how many, and the page to continue from
    /// (`end` when the range is done). Holes in the range stay. Never allocates: the batch is the caller's (a chunked decommit takes 64 at a time).
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: n < out.len() when a frame is stored; the page numbers are below end
    pub fn take_frames_in(&mut self, first: u64, end: u64, out: &mut [Pfn]) -> (usize, u64) {
        let mut n = 0;
        let mut at = first;
        while at < end {
            let Some((pg, e)) = self.next_entry_at_or_after(at) else {
                return (n, end);
            };
            if pg >= end {
                return (n, end);
            }
            if let Entry::Frame(_) = e {
                if n == out.len() {
                    return (n, pg);
                }
                if let Some(pfn) = self.remove(pg) {
                    out[n] = pfn;
                    n += 1;
                }
            }
            at = pg + 1;
        }
        (n, end)
    }

    /// Does the leaf that holds `page` exist (an insert there needs no new leaf)?
    pub fn has_leaf(&self, page: u64) -> bool {
        self.leaves.contains_key(&(page / CHUNK))
    }

    /// Remove whatever the map says about `page`, a frame or a hole, and return it. A leaf left empty is freed (`leaf_count` falls). Never
    /// allocates.
    pub fn clear(&mut self, page: u64) -> Entry {
        self.clear_keeping(page, 0, false)
    }

    /// `clear`, except that a leaf left empty stays, empty, in the map while the map holds no more than `keep` leaves (OD229: a VMO keeps
    /// the leaves of its floor once built, as a page table outlives the pages of a committed range, so a removal never makes it promise a leaf
    /// again). Never allocates.
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: the slot index is below CHUNK; len is at least 1 when a frame is removed; used is at least 1 when a slot is not NONE
    pub fn clear_keeping(&mut self, page: u64, keep: u64, keep_grant: bool) -> Entry {
        let key = page / CHUNK;
        let Some(leaf) = self.leaves.get_mut(&key) else {
            return Entry::None;
        };
        let slot = &mut leaf.slots[(page % CHUNK) as usize];
        let v = *slot;
        if v == NONE {
            return Entry::None;
        }
        *slot = NONE;
        leaf.forget((page % CHUNK) as usize);
        // (STR4: removing the entry takes the page's grant with it: a decommit, a cut, a drop of the page; the kernel's reclaim of a clean frame (`keep_grant`) leaves it)
        if !keep_grant {
            leaf.granted &= !(1u64 << (page % CHUNK));
        }
        leaf.used -= 1;
        self.len |= CHANGED;
        let gone = leaf.used == 0
            && leaf.granted == 0
            && leaf.payers == 0
            && self.leaves.len() as u64 > keep;
        if is_frame(v) {
            self.len -= 1;
        } else if is_swap(v) {
            self.swapped -= 1;
        }
        if gone {
            self.leaves.remove(&key);
        }
        Self::decode(v)
    }

    /// Take every grant back, and free the leaves that held nothing else (a dying VMO's: nobody will ever store to it). Never allocates.
    pub fn drop_grants(&mut self) {
        let mut from = 0u64;
        while let Some(key) = self
            .leaves
            .range(from..)
            .find(|(_, l)| l.granted != 0)
            .map(|(k, _)| *k)
        {
            let empty = self.leaves.get_mut(&key).is_none_or(|l| {
                l.granted = 0;
                l.used == 0 && l.payers == 0
            });
            if empty {
                self.leaves.remove(&key);
            }
            from = key.saturating_add(1);
        }
    }

    /// Remove the frame at `page` (a hole stays). Never allocates.
    pub fn remove(&mut self, page: u64) -> Option<Pfn> {
        self.remove_keeping(page, 0)
    }

    /// `remove`, keeping an emptied leaf while the map holds no more than `keep` leaves, as `clear_keeping` does. Never allocates.
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: the slot index is below CHUNK; len is at least 1 when a frame is removed; used is at least 1 in a leaf with a frame
    pub fn remove_keeping(&mut self, page: u64, keep: u64) -> Option<Pfn> {
        let key = page / CHUNK;
        let leaf = self.leaves.get_mut(&key)?;
        let slot = &mut leaf.slots[(page % CHUNK) as usize];
        let v = *slot;
        if !is_frame(v) {
            return None;
        }
        *slot = NONE;
        leaf.forget((page % CHUNK) as usize);
        leaf.used -= 1;
        self.len |= CHANGED;
        // (STR4: the frame goes and the page's grant stays; a leaf that holds a grant is not freed)
        let gone = leaf.used == 0
            && leaf.granted == 0
            && leaf.payers == 0
            && self.leaves.len() as u64 > keep;
        self.len -= 1;
        if gone {
            self.leaves.remove(&key);
        }
        Some(pfn_of(v))
    }

    /// The payer of the page at `page` (STR5): 0 for the VMO's job, else the index of a job plus one. Never allocates.
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: the slot index is below CHUNK
    pub fn payer(&self, page: u64) -> u32 {
        self.leaves
            .get(&(page / CHUNK))
            .and_then(|l| l.payer.as_ref())
            .map_or(0, |b| b[(page % CHUNK) as usize])
    }

    /// Does the leaf that holds `page` have a block of payers?
    pub fn has_payer_block(&self, page: u64) -> bool {
        self.leaves
            .get(&(page / CHUNK))
            .is_some_and(|l| l.payer.is_some())
    }

    /// Give the leaf of `page` a block of payers, owned by job `owner` (index plus one: the job that was charged the block's bytes). The block comes back (`Err`) when the leaf is not there or has
    /// one. Never allocates.
    pub fn install_payer_block(
        &mut self,
        page: u64,
        block: PayerBlock,
        owner: u32,
    ) -> Result<(), PayerBlock> {
        match self.leaves.get_mut(&(page / CHUNK)) {
            Some(leaf) if leaf.payer.is_none() => {
                leaf.payer = Some(block);
                leaf.payers = 0;
                leaf.owner = owner;
                Ok(())
            }
            _ => Err(block),
        }
    }

    /// Set the payer of the page at `page`, which holds a frame, to `who` (0: the VMO's job; else a job's index plus one); returns the entry it had. A nonzero entry needs the leaf's block
    /// (`install_payer_block`): without one, or for a slot with no frame, nothing is set and 0 is returned (the caller made the block first). Setting 0 leaves an empty block in place, which
    /// `drop_empty_block` takes. Never allocates.
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: the slot index is below CHUNK; payers is at most 64 and counts the nonzero entries
    pub fn set_payer(&mut self, page: u64, who: u32) -> u32 {
        let Some(leaf) = self.leaves.get_mut(&(page / CHUNK)) else {
            return 0;
        };
        let slot = (page % CHUNK) as usize;
        if !is_frame(leaf.slots[slot]) {
            return 0;
        }
        let Some(block) = leaf.payer.as_mut() else {
            debug_assert!(who == 0, "a payer set in a leaf with no block");
            return 0;
        };
        let was = block[slot];
        block[slot] = who;
        if was == 0 && who != 0 {
            leaf.payers += 1;
        } else if was != 0 && who == 0 {
            leaf.payers -= 1;
        }
        was
    }

    /// The block of the leaf that holds `page`, if it is empty (no nonzero entry): taken, and its owner (index plus one) returned for the caller to credit (the block's bytes and its use of the job).
    /// Never allocates.
    pub fn drop_empty_block(&mut self, page: u64) -> Option<u32> {
        let leaf = self.leaves.get_mut(&(page / CHUNK))?;
        if leaf.payers != 0 || leaf.payer.is_none() {
            return None;
        }
        leaf.payer = None;
        Some(core::mem::take(&mut leaf.owner))
    }

    /// The page at `page` is going: its payer entry, if it is not 0, is cleared and returned (the caller credits that job one page and gives back its use), with the block's owner when this was
    /// the block's last entry and the block went with it. `None` for a page the VMO's job pays for. **Every removal of a frame of a VMO that has a pager takes this first**, so that a leaf is
    /// never freed holding a block. Never allocates.
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: the slot index is below CHUNK; payers counts the nonzero entries and is at least 1 when one is cleared
    pub fn take_payer(&mut self, page: u64) -> Option<Unpaid> {
        let leaf = self.leaves.get_mut(&(page / CHUNK))?;
        let block = leaf.payer.as_mut()?;
        let slot = (page % CHUNK) as usize;
        let payer = core::mem::take(&mut block[slot]);
        if payer == 0 {
            return None;
        }
        leaf.payers -= 1;
        let owner = if leaf.payers == 0 {
            leaf.payer = None;
            Some(core::mem::take(&mut leaf.owner))
        } else {
            None
        };
        Some(Unpaid { payer, owner })
    }

    /// The first page at or after `from` and before `end` whose payer is not 0, and the payer. The cost is the leaves that hold a block up to it (a leaf with none is passed at once).
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: slot indices are below CHUNK; a leaf number is a page number / CHUNK
    pub fn next_payer(&self, from: u64, end: u64) -> Option<(u64, u32)> {
        if from >= end {
            return None;
        }
        for (&key, leaf) in self.leaves.range(from / CHUNK..=(end - 1) / CHUNK) {
            let Some(block) = leaf.payer.as_ref() else {
                continue;
            };
            let w = Self::window(key, from, end);
            for slot in 0..CHUNK as usize {
                if w >> slot & 1 != 0 && block[slot] != 0 {
                    return Some((key * CHUNK + slot as u64, block[slot]));
                }
            }
        }
        None
    }

    /// How many pages of the map are paid for by a job other than the VMO's (a leak check, and the audit's term), and how many blocks of payers it holds. One walk of the leaves.
    pub fn payer_counts(&self) -> (u64, u64) {
        self.leaves.values().fold((0u64, 0u64), |(p, b), l| {
            (
                p.saturating_add(u64::from(l.payers)),
                b.saturating_add(u64::from(l.payer.is_some())),
            )
        })
    }

    /// How many blocks of payers were charged to the job `owner` (its index plus one): the kernel bytes the map holds for it besides its leaves (an audit's term).
    pub fn payer_blocks_of(&self, owner: u32) -> u64 {
        self.leaves
            .values()
            .filter(|l| l.payer.is_some() && l.owner == owner)
            .count() as u64
    }

    /// Every payer entry, and every block, is given up and the blocks dropped (a map that goes whole: `Vmos::free_committed`): `each` is called with the payer (index plus one) of every
    /// page with one, and `block` with the owner of every block. The leaves and their pages stay for the drain that follows. No allocation.
    pub fn drain_payers(&mut self, mut each: impl FnMut(u32), mut block: impl FnMut(u32)) {
        for leaf in self.leaves.values_mut() {
            let Some(b) = leaf.payer.take() else {
                continue;
            };
            for &who in b.iter() {
                if who != 0 {
                    each(who);
                }
            }
            leaf.payers = 0;
            block(core::mem::take(&mut leaf.owner));
        }
    }

    /// Free the empty leaves (those a removal kept, `clear_keeping`) numbered `from` and above: a shrink's, past its new end, where no page can
    /// ever build them in place (OD230 review: kept, they would take floor places a touch inside the size needs). Returns how many went. Never
    /// allocates; one walk of the leaves from `from`.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: a leaf number is a page number / CHUNK, far below u64::MAX
    pub fn shed_empty_from(&mut self, from: u64) -> usize {
        let mut at = from;
        let mut gone = 0;
        loop {
            let Some(key) = self
                .leaves
                .range(at..)
                .find(|(_, l)| l.used == 0 && l.granted == 0 && l.payers == 0)
                .map(|(&k, _)| k)
            else {
                return gone;
            };
            self.leaves.remove(&key);
            gone += 1;
            at = key + 1;
        }
    }

    /// How many leaves the map holds numbered below `key` (a shrink's new end in leaves: those it keeps). One walk of the leaves from `key`.
    pub fn leaves_below(&self, key: u64) -> usize {
        self.leaves
            .len()
            .saturating_sub(self.leaves.range(key..).count())
    }

    /// Give back the room removals left in the map of leaves (`FMap::trim`: it may allocate, best effort, never fails). The VMO calls it after a
    /// removal freed a leaf (T254).
    pub fn trim(&mut self) {
        self.leaves.trim();
    }

    /// Call `f` with every frame, and empty the map. **Swap slots in the map are dropped with it, unreported**: a map that may hold some (a VMO's, once
    /// its pages can go out) is drained with `drain_entries`, which hands them over.
    pub fn drain_pfns(&mut self, f: impl FnMut(Pfn)) {
        self.drain_entries(f, |_| {});
    }

    /// Call `frame` with every frame and `slot` with every swap slot (T323), and empty the map.
    pub fn drain_entries(&mut self, mut frame: impl FnMut(Pfn), mut slot: impl FnMut(u64)) {
        for leaf in self.leaves.values() {
            for &v in leaf.slots.iter() {
                if is_frame(v) {
                    frame(pfn_of(v));
                } else if is_swap(v) {
                    slot(v & !SWAP_TAG);
                }
            }
        }
        self.leaves.clear();
        self.len &= CHANGED;
        self.swapped = 0;
        self.len |= CHANGED;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::collections::BTreeMap;
    use alloc::vec::Vec;

    #[test]
    fn it_behaves_like_a_map_of_page_to_frame() {
        let mut m = PageMap::new();
        let mut model: BTreeMap<u64, u64> = BTreeMap::new();
        let mut x = 12345u64;
        // (Miri runs this about forty times slower: the same operations, fewer of them)
        for _ in 0..if cfg!(miri) { 300 } else { 5000 } {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let page = x % 700;
            match (x >> 20) % 3 {
                0 | 1 => {
                    assert_eq!(m.insert(page, x >> 30), Ok(()));
                    model.insert(page, x >> 30);
                }
                _ => assert_eq!(m.remove(page), model.remove(&page)),
            }
            assert_eq!(m.len(), model.len());
            assert_eq!(m.get(page), model.get(&page).copied());
            assert_eq!(m.contains(page), model.contains_key(&page));
        }
        let mut seen = Vec::new();
        m.drain_pfns(|p| seen.push(p));
        seen.sort_unstable();
        let mut want: Vec<u64> = model.values().copied().collect();
        want.sort_unstable();
        assert_eq!(seen, want);
        assert!(m.is_empty());
    }

    #[test]
    fn a_run_maps_consecutive_frames() {
        let m = PageMap::from_run(130, 1000);
        assert_eq!(
            (m.len(), m.get(0), m.get(129), m.get(130)),
            (130, Some(1000), Some(1129), None)
        );
    }
}
