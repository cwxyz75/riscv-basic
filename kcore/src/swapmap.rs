//! The swap areas' slot maps with no lock (LGS2, OD313; T324, OD254; KLIM7, OD407 (7)): one bitmap per area with a summary tree over it, a slot claimed
//! and freed by a compare-and-swap on its word. `swap_done` answers every page written or read, so a lock here, even one per area, would be one instance
//! on a steady-state path.
//!
//! **An area** is one of [`SWAP_AREAS_MAX`] (32, Linux's `MAX_SWAPFILES`) places, each a **state word** (`gen << 57 | id << 37 | present << 36 | alive << 35 |
//! uses`: 7 + 20 + 1 + 1 + 35 bits), its slot count (up to 2^34), scope, payer and search hint, and its map, which lives in a [`SwapStore`] (the kernel's holds
//! the boxes it is given; the host's leaks them). `uses` counts the slots in use **and** the operations reading or writing the map at this moment (at most
//! 2^34 plus the operations in flight, far below the field's 2^35): every access to the map is made with a use held, taken by a compare-and-swap on the state
//! word that names the area's id and generation (so it never lands on an area attached later in the same place), and the map is taken out of the store only
//! after the compare-and-swap that takes `uses` to 0 on an area that is no longer alive (or the death's own when no use is held): that same compare-and-swap
//! clears `present`, so no use can be taken after it. So no map is freed while anyone can touch it, whatever a caller does wrong (a slot freed twice holds a
//! use of its own while it looks, finds the bit clear and answers `false`). **Seven bits of generation are enough**: the generation only guards a place's
//! reuse by a different area, and `attach` refuses an area number that was attached before, alive or dead with pages (`Exists`), so one id never meets a stale
//! use of itself; a stale use of a place would have to survive 128 reuses of it.
//!
//! **The map** ([`Layout`], [`Blocks`]) is the leaf bitmap (a bit a slot, set when in use) followed by its **summary tree**: level k has one bit per word of
//! level k-1 that has a free slot under it, 64 children a word, up to a root of one word (6 levels at 2^34 slots, the leaf included). It is in blocks of at
//! most 64 KiB (HP1: no long-lived table above the stated order) under directories of at most a block, made before the area is attached, outside any lock
//! and with a preemption point between blocks ([`Blocks::try_new`]), and charged to the job that attaches the area as kernel bytes ([`Blocks::bytes_for`]:
//! every block, directory and box of it as the allocator charges them).
//!
//! * **claim** (`alloc`): a use is taken if the area is alive, then the summary is descended from the root, at each level taking the child bit nearest the
//!   hint (the last leaf word claimed), to a leaf word, and a free bit of it is set by a compare-and-swap; the use stays with the slot. A word that the
//!   claim filled has its summary bit cleared (`fetch_and`), then the word is read again: if a free raced in, the bit is set again (the free sets its path
//!   after it cleared the leaf bit, so one of the two sees the other). A stale set bit over a full word is cleared the same way and the descent starts again
//!   from the root, at most 3 times; then the answer is `None`, as for a full area. **What bounds the work**: a descent is at most `levels` (6) words, a leaf
//!   takes at most [`CAS_TRIES`] compare-and-swaps (each failure is another claim's or free's progress on that word, which has 64 bits), and the clearing of a
//!   path is at most `levels` words and as many looks back, and a look back that finds a free sets the path again (at most `levels` looks and sets more). So a claim
//!   touches 6 + 1 words uncontended (plus the path's 12 when the word fills, 24 more when a free raced in) and at most 4 x (6 + 64 + 24) in continuous contention. No term depends on the area's size beyond its depth, `log64(slots)`.
//! * **free**: a use is taken, the leaf bit cleared (`fetch_and`); if it was set, the slot's use goes with this one's and the summary bits on the path are set
//!   (a look first, a `fetch_or` only when clear), from the leaf up, **after** the leaf bit. At most `levels` words. A bit set and stale costs only a look;
//!   a bit clear with a slot free under it cannot persist once the free that made the slot free has returned.
//! * **death** (`kill`): `alive` is cleared; with no use held, `present` too in the same compare-and-swap, and the place is **retired** at once.
//! * **retiring and reaping**: the last use of a dead area (or its death with none held) leaves the place retired: the state word no longer present, the id
//!   still set (so no attach takes the place and its number stays refused), a token in `retired` and the count `pending` raised. It frees nothing, so the
//!   frees of a last slot, which run under the memory locks, do no walk. The **reaper** (the collector's thread in the kernel; the host tests' attach reaps too) takes the
//!   token with one `swap` ([`SwapMap::claim_retired`]), takes the map out of the store, drops its blocks a few at a time with a preemption point between
//!   ([`Held::release`]), credits the payer, and gives the place back at the next generation ([`SwapMap::vacate`]). The token is the claim of the one
//!   reaper, a `swap` nobody waits for: no lock, no flag that is spun on; a place nobody reaps stays out of an attach's reach until someone does.
//! * **attach** (OMM1: no caller serialises attaches and deaths any more): a place that is empty is **reserved** by a compare-and-swap of its word to the
//!   area's id with neither `present` nor `alive` (no claim reaches it, no other attach takes it), then a second area of the same number reserved or present
//!   elsewhere makes the attach give the place back (`Exists`: two attaches of one number that meet may both give up; the reservation and the look are
//!   `SeqCst`, so of two that race at least one sees the other), then the map is put in the store and the word published `present | alive`.
//!
//! Counts read with no lock (`used`, `free_slots`, ...) are each exact for one area at one instant and summed over the areas without a common instant: exact
//! at rest, which is when the audit reads them (it waits out the swap's staging and holds the memory locks).

#![allow(clippy::arithmetic_side_effects)]
// INVARIANT: word indices are below the area's words (at most 2^28 + 2^22 + ..., far below u64::MAX) and levels below MAX_LEVELS; sizes are blocks'
#![allow(clippy::indexing_slicing)] // INVARIANT: a level index is below `levels`, which is at most MAX_LEVELS (the arrays' length)

use crate::fbox::FBox;
use crate::job::{charged_bytes, JobId, SWAP_AREA_SHIFT, SWAP_SLOTS_MAX};
use crate::sync::{AtomicU64, Ordering};
use alloc::vec::Vec;

/// The most swap areas attached at once (Linux's `MAX_SWAPFILES`, OD407 (7)).
pub const SWAP_AREAS_MAX: usize = 32;

/// Words in a block of the map: 64 KiB, the stated order (HP1).
pub const BLOCK_WORDS: usize = 8192;
/// Blocks in a directory: a directory is at most a block of 16-byte entries (a box and its length).
pub const DIR_BLOCKS: usize = 4096;
/// The blocks one step of making or dropping a map covers (a preemption point follows each step).
pub const BLOCKS_PER_STEP: usize = 16;
/// The compare-and-swaps a claim makes on one leaf word before it starts again from the root: each failure is another claim's or free's progress on that
/// word, which has 64 bits.
pub const CAS_TRIES: usize = 64;
/// The descents a claim makes: the first and at most 3 restarts.
pub const CLAIM_ATTEMPTS: usize = 4;

/// The most levels of the map (the leaf included): 64^6 words is 2^36 slots, above the 2^34 of an area.
const MAX_LEVELS: usize = 7;

/// The shape of one area's map (a pure function of its slot count): the leaf level's words, then each summary level's, and where each starts in the map's
/// word numbering.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Layout {
    slots: u64,
    levels: usize,
    words: [u64; MAX_LEVELS],
    off: [u64; MAX_LEVELS],
}

impl Layout {
    /// The layout for `slots` slots (at least 1; above [`SWAP_SLOTS_MAX`] it is that of the most).
    pub fn new(slots: u64) -> Layout {
        let slots = slots.clamp(1, SWAP_SLOTS_MAX);
        let mut words = [0u64; MAX_LEVELS];
        let mut off = [0u64; MAX_LEVELS];
        let mut w = slots.div_ceil(64);
        let (mut n, mut o) = (0usize, 0u64);
        loop {
            words[n] = w;
            off[n] = o;
            o += w;
            n += 1;
            if w == 1 || n == MAX_LEVELS {
                break;
            }
            w = w.div_ceil(64);
        }
        Layout {
            slots,
            levels: n,
            words,
            off,
        }
    }

    /// The levels: the leaf and the summary's, the last being the root of one word.
    pub fn levels(&self) -> usize {
        self.levels
    }

    /// The words of the whole map: the leaf bitmap and every summary level.
    pub fn total_words(&self) -> u64 {
        self.off[self.levels - 1] + self.words[self.levels - 1]
    }

    /// The bits of leaf word `wi` that name a slot of the area (all of them but in the last word, whose tail is never handed out).
    fn valid(&self, wi: u64) -> u64 {
        let tail = self.slots % 64;
        if wi + 1 == self.words[0] && tail != 0 {
            (1u64 << tail) - 1
        } else {
            !0
        }
    }

    /// The value word `g` of the map starts with: 0 for the leaf, and for a summary word a bit for each child that exists (every leaf word has a free slot in a
    /// new area).
    fn initial(&self, g: u64) -> u64 {
        if g < self.words[0] {
            return 0;
        }
        let mut lvl = 1;
        while lvl < self.levels && g >= self.off[lvl] + self.words[lvl] {
            lvl += 1;
        }
        if lvl >= self.levels {
            return 0;
        }
        let first_child = (g - self.off[lvl]) * 64;
        let children = self.words[lvl - 1].saturating_sub(first_child).min(64);
        if children >= 64 {
            !0
        } else {
            (1u64 << children) - 1
        }
    }

    /// Word `idx` of level `lvl` in the map's numbering.
    fn at(&self, lvl: usize, idx: u64) -> u64 {
        self.off[lvl] + idx
    }
}

/// One block of the map: at most [`BLOCK_WORDS`] words.
type Block = alloc::boxed::Box<[AtomicU64]>;

/// A map's words in blocks (HP1): a directory of directories of blocks, every block [`BLOCK_WORDS`] words but the last. Made by [`Blocks::try_new`], read with
/// [`Blocks::get`], dropped a few blocks at a time by [`Blocks::release`].
pub struct Blocks {
    dirs: Vec<Vec<Block>>,
    words: u64,
}

impl Blocks {
    /// The blocks of a map of `words` words: how many, and the words of the last.
    fn shape(words: u64) -> (usize, usize) {
        let n = words.max(1).div_ceil(BLOCK_WORDS as u64) as usize;
        let last = (words.max(1) - (n as u64 - 1) * BLOCK_WORDS as u64) as usize;
        (n, last)
    }

    /// What a map of `words` words holds of the kernel heap, as the allocator charges it (`job::charged_bytes` of each allocation: a block's words, a
    /// directory's entries, the directory of directories and the box the store keeps the map in). **Every allocation the map makes is in this sum**
    /// ([`Blocks::heap_bytes`] measures the real one and a host test holds the two equal).
    pub fn bytes_for(words: u64) -> u64 {
        let (n, last) = Blocks::shape(words);
        let dirs = n.div_ceil(DIR_BLOCKS);
        let full = charged_bytes((BLOCK_WORDS * 8) as u64);
        let mut bytes = (n as u64 - 1).saturating_mul(full);
        bytes = bytes.saturating_add(charged_bytes((last * 8) as u64));
        for d in 0..dirs {
            let entries = (n - d * DIR_BLOCKS).min(DIR_BLOCKS);
            bytes = bytes.saturating_add(charged_bytes(
                (entries * core::mem::size_of::<Block>()) as u64,
            ));
        }
        bytes = bytes.saturating_add(charged_bytes(
            (dirs * core::mem::size_of::<Vec<Block>>()) as u64,
        ));
        bytes.saturating_add(charged_bytes(core::mem::size_of::<Blocks>() as u64))
    }

    /// What this map holds of the kernel heap now, as the allocator charges it, with the box the store keeps it in.
    pub fn heap_bytes(&self) -> u64 {
        let mut b =
            charged_bytes((self.dirs.capacity() * core::mem::size_of::<Vec<Block>>()) as u64);
        for d in &self.dirs {
            b = b.saturating_add(charged_bytes(
                (d.capacity() * core::mem::size_of::<Block>()) as u64,
            ));
            for blk in d {
                b = b.saturating_add(charged_bytes((blk.len() * 8) as u64));
            }
        }
        b.saturating_add(charged_bytes(core::mem::size_of::<Blocks>() as u64))
    }

    /// Make the map of `lay`, all of it: the leaf bits clear, the summary's bits set for every word that has a free slot under it. `step` runs after each
    /// [`BLOCKS_PER_STEP`] blocks (a preemption point: the caller holds no lock). Without memory the blocks made so far come back as the error, for the caller
    /// to drop a few at a time ([`Blocks::release`]) with its own preemption points. **The work is the map's words**, one store each, in as many blocks as the
    /// area's slots need, which the caller has charged to a job first.
    pub fn try_new(lay: &Layout, step: &mut dyn FnMut()) -> Result<Blocks, Blocks> {
        let mut map = Blocks {
            dirs: Vec::new(),
            words: lay.total_words(),
        };
        if map.fill(lay, step) {
            Ok(map)
        } else {
            Err(map)
        }
    }

    /// Make the directories and blocks of `self` (empty, with its `words` set): false if memory ran out, with what was made kept.
    fn fill(&mut self, lay: &Layout, step: &mut dyn FnMut()) -> bool {
        let map = self;
        let (n, last) = Blocks::shape(map.words);
        let ndirs = n.div_ceil(DIR_BLOCKS);
        if map.dirs.try_reserve_exact(ndirs).is_err() {
            return false;
        }
        for d in 0..ndirs {
            let mut dir: Vec<Block> = Vec::new();
            if dir
                .try_reserve_exact((n - d * DIR_BLOCKS).min(DIR_BLOCKS))
                .is_err()
            {
                return false;
            }
            map.dirs.push(dir);
        }
        for b in 0..n {
            let count = if b + 1 == n { last } else { BLOCK_WORDS };
            let Some(v) = Blocks::make_block(lay, b as u64 * BLOCK_WORDS as u64, count) else {
                return false;
            };
            if let Some(d) = map.dirs.get_mut(b / DIR_BLOCKS) {
                d.push(v);
            }
            if b % BLOCKS_PER_STEP == BLOCKS_PER_STEP - 1 {
                step();
            }
        }
        true
    }

    /// One block of `count` words from word `first`, as the layout starts them; `None` without memory.
    #[inline(never)]
    fn make_block(lay: &Layout, first: u64, count: usize) -> Option<Block> {
        let mut v: Vec<AtomicU64> = Vec::new();
        v.try_reserve_exact(count).ok()?;
        for k in 0..count {
            v.push(AtomicU64::new(lay.initial(first + k as u64)));
        }
        Some(v.into_boxed_slice())
    }

    /// Word `w` of the map.
    pub fn get(&self, w: u64) -> Option<&AtomicU64> {
        if w >= self.words {
            return None;
        }
        let b = (w / BLOCK_WORDS as u64) as usize;
        self.dirs
            .get(b / DIR_BLOCKS)?
            .get(b % DIR_BLOCKS)?
            .get((w % BLOCK_WORDS as u64) as usize)
    }

    /// Drop up to `n` blocks (or a directory with none left) from the end: true once nothing is left. The reaper's step (a preemption point follows each).
    pub fn release(&mut self, n: usize) -> bool {
        for _ in 0..n {
            match self.dirs.last_mut() {
                None => return true,
                Some(d) => {
                    if d.pop().is_none() {
                        self.dirs.pop();
                    }
                }
            }
        }
        self.dirs.is_empty()
    }
}

/// Where an area's map lives: the boxes it is given at an attach, read under a use, taken back by the reaper once the area's last use is gone.
pub trait SwapStore: Send + Sync {
    /// Keep `map` as place `i`'s; the map is given back if the place has one.
    fn put(&self, i: usize, map: FBox<Blocks>) -> Result<(), FBox<Blocks>>;
    /// Word `w` of place `i`'s map. Only while the caller holds a use of the area there (see the module comment), so the map is not taken meanwhile; `None` if
    /// there is none.
    fn word(&self, i: usize, w: u64) -> Option<&AtomicU64>;
    /// Take place `i`'s map out of the store (the reaper: the area's last use is gone, so no one else can reach it). The host's does not give it back.
    fn take(&self, i: usize) -> Option<FBox<Blocks>>;
}

/// A store that has no memory (a ledger with no swap: the kernel's own store is installed with its ledger, the host tests' with `std-cells`).
pub struct NoStore;

impl SwapStore for NoStore {
    fn put(&self, _: usize, map: FBox<Blocks>) -> Result<(), FBox<Blocks>> {
        Err(map)
    }
    fn word(&self, _: usize, _: u64) -> Option<&AtomicU64> {
        None
    }
    fn take(&self, _: usize) -> Option<FBox<Blocks>> {
        None
    }
}

/// The host tests' store: each map a leaked block, its reference kept behind the standard library's mutex (the tests attach a handful of small areas;
/// nothing here is the kernel's, and a map taken out is not given back: it stays leaked). `touched` counts the words looked up, which the bound test reads.
#[cfg(feature = "std-cells")]
pub struct HostStore {
    blocks: std::sync::Mutex<[Option<&'static Blocks>; SWAP_AREAS_MAX]>,
    /// The words asked for by `word` so far.
    pub touched: core::sync::atomic::AtomicU64,
}

#[cfg(feature = "std-cells")]
extern crate std;

#[cfg(feature = "std-cells")]
impl Default for HostStore {
    fn default() -> Self {
        HostStore {
            blocks: std::sync::Mutex::new([None; SWAP_AREAS_MAX]),
            touched: core::sync::atomic::AtomicU64::new(0),
        }
    }
}

#[cfg(feature = "std-cells")]
impl SwapStore for HostStore {
    fn put(&self, i: usize, map: FBox<Blocks>) -> Result<(), FBox<Blocks>> {
        let mut b = self.blocks.lock().unwrap_or_else(|e| e.into_inner());
        match b.get_mut(i) {
            Some(slot) if slot.is_none() => {
                let leaked: &'static [Blocks; 1] = alloc::boxed::Box::leak(map.into_box());
                *slot = Some(&leaked[0]);
                Ok(())
            }
            _ => Err(map),
        }
    }
    fn word(&self, i: usize, w: u64) -> Option<&AtomicU64> {
        self.touched
            .fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        let b = self.blocks.lock().unwrap_or_else(|e| e.into_inner());
        b.get(i).copied().flatten().and_then(|m| m.get(w))
    }
    fn take(&self, i: usize) -> Option<FBox<Blocks>> {
        let mut b = self.blocks.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = b.get_mut(i) {
            *slot = None;
        }
        None
    }
}

const USES_BITS: u32 = 35;
const USES: u64 = (1 << USES_BITS) - 1;
const ALIVE: u64 = 1 << 35;
const PRESENT: u64 = 1 << 36;
const ID_SHIFT: u32 = 37;
const ID_MASK: u64 = (1 << 20) - 1;
const GEN_SHIFT: u32 = 57;

const fn uses(w: u64) -> u64 {
    w & USES
}
const fn id_of(w: u64) -> u64 {
    (w >> ID_SHIFT) & ID_MASK
}
const fn gen_of(w: u64) -> u64 {
    w >> GEN_SHIFT
}
const fn present(w: u64) -> bool {
    w & PRESENT != 0
}
const fn alive(w: u64) -> bool {
    w & ALIVE != 0
}

/// One place of the table.
struct Place {
    state: AtomicU64,
    /// The area's slot count (written before the state names the area).
    total: AtomicU64,
    /// Slots in use (bits set).
    used: AtomicU64,
    /// The scope's job index plus one, 0 for every job's.
    scope: AtomicU64,
    /// Where the next search starts (a leaf word index).
    hint: AtomicU64,
    /// The job index plus one that pays for the map, 0 for none, and the bytes it was charged (written before the state names the area, read by the reaper).
    payer: AtomicU64,
    charged: AtomicU64,
    /// 1 while the place is retired and no reaper has taken it (see the module comment).
    retired: AtomicU64,
}

impl Place {
    fn new() -> Place {
        Place {
            state: AtomicU64::new(0),
            total: AtomicU64::new(0),
            used: AtomicU64::new(0),
            scope: AtomicU64::new(0),
            hint: AtomicU64::new(0),
            payer: AtomicU64::new(0),
            charged: AtomicU64::new(0),
            retired: AtomicU64::new(0),
        }
    }
}

/// What an attach answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Attached {
    Ok,
    /// An area of that number is attached (alive, or dead with pages), or every place is taken.
    Exists,
    NoMemory,
}

/// A map that is no area's: made and charged but not attached (the prepared map), or taken out of a retired place and being dropped (the reaper's). Dropped
/// a few blocks at a time by [`Held::release`] with a preemption point between, then given back to the ledger (`Jobs::swap_given_back`).
pub struct Held {
    map: Option<FBox<Blocks>>,
    bytes: u64,
    payer: Option<JobId>,
    /// The retired place it came from (`None`: a map that never was an area's).
    place: Option<usize>,
}

impl Held {
    /// A prepared map: made, and charged `bytes` to `payer`.
    pub fn prepared(map: FBox<Blocks>, bytes: u64, payer: JobId) -> Held {
        Held {
            map: Some(map),
            bytes,
            payer: Some(payer),
            place: None,
        }
    }

    /// Drop up to `n` blocks of the map: true once nothing is left. A preemption point follows each call that returns false.
    pub fn release(&mut self, n: usize) -> bool {
        match self.map.as_mut() {
            None => true,
            Some(m) => {
                if m.release(n) {
                    self.map = None;
                    true
                } else {
                    false
                }
            }
        }
    }

    /// The map, taken out to be attached ([`Held::restore_map`] puts it back on a refusal).
    pub fn take_map(&mut self) -> Option<FBox<Blocks>> {
        self.map.take()
    }

    /// Put back the map an attach refused.
    pub fn restore_map(&mut self, map: FBox<Blocks>) {
        self.map = Some(map);
    }

    /// Is this a map that was an area's (taken out of a retired place; its payer's job is held for it)?
    pub fn was_attached(&self) -> bool {
        self.place.is_some()
    }

    /// The bytes the map was charged.
    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    /// The job that was charged them.
    pub fn payer(&self) -> Option<JobId> {
        self.payer
    }
}

/// The store-buffering pair of a clear and a free: the clear writes a summary bit and then looks at the word under it; the free writes the leaf bit and then looks
/// at the summary bit. A `SeqCst` fence between each write and its look makes one of the two see the other (a `SeqCst` access alone does not in the abstract
/// model, which loom implements: the fence is what the model has). The negative control `fault-swap-summary-weak-order` leaves the fences out: loom must show the
/// slot lost. On RISC-V it is one `fence rw,rw`, on a clear that fills a word and on a free that cleared a bit.
#[inline]
fn pair_fence() {
    #[cfg(not(feature = "fault-swap-summary-weak-order"))]
    crate::sync::fence(Ordering::SeqCst);
}

/// The table (see the module comment).
pub struct SwapMap {
    places: alloc::boxed::Box<[Place]>,
    store: alloc::boxed::Box<dyn SwapStore>,
    /// The slots of the areas that died, in all (their commit may stand above the limit for ever).
    lost: AtomicU64,
    /// Places retired and not yet taken by a reaper, at least: raised before the token is stored, lowered after it is taken, so it is never below the places
    /// that hold one (a spurious non-zero for an instant costs a scan of 32 words).
    pending: AtomicU64,
}

impl SwapMap {
    pub fn new(store: alloc::boxed::Box<dyn SwapStore>) -> SwapMap {
        SwapMap {
            places: (0..SWAP_AREAS_MAX).map(|_| Place::new()).collect(),
            store,
            lost: AtomicU64::new(0),
            pending: AtomicU64::new(0),
        }
    }

    /// What a map for `slots` slots is charged (the whole of it, [`Blocks::bytes_for`]).
    pub fn map_bytes(slots: u64) -> u64 {
        Blocks::bytes_for(Layout::new(slots).total_words())
    }

    /// The place whose state names area `area` and is present, with its state word now. At most [`SWAP_AREAS_MAX`] looks.
    fn find(&self, area: u64) -> Option<(usize, &Place, u64)> {
        self.places.iter().enumerate().find_map(|(i, p)| {
            let w = p.state.load(Ordering::Acquire);
            (present(w) && id_of(w) == area).then_some((i, p, w))
        })
    }

    /// Take a use of the area at `p` whose state was `w` (the same area: id and generation), if it is still there (and alive, if `live`).
    fn take_use(p: &Place, mut w: u64, live: bool) -> Option<u64> {
        let (id, gen) = (id_of(w), gen_of(w));
        loop {
            if !present(w)
                || id_of(w) != id
                || gen_of(w) != gen
                || live && !alive(w)
                || uses(w) == USES
            {
                return None;
            }
            // INVARIANT: uses < USES (checked), so the add stays in its field
            let next = w + 1;
            match p
                .state
                .compare_exchange_weak(w, next, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => return Some(next),
                Err(now) => w = now,
            }
        }
    }

    /// Give back `n` uses of the area at place `i`; the one who takes them to 0 on a dead area clears `present` in the same compare-and-swap (no use can
    /// be taken after it) and retires the place.
    fn drop_uses(&self, _i: usize, p: &Place, n: u64) {
        #[cfg(feature = "fault-swapmap-sub-then-empty")]
        {
            // (the negative control: the uses taken to 0 with a subtraction, the place emptied after it: a use taken between the two reads a freed
            // map and its give-back borrows through the word)
            let now = p.state.fetch_sub(n, Ordering::AcqRel).wrapping_sub(n);
            if uses(now) == 0 && !alive(now) {
                crate::sync::spin_loop();
                self.empty_now(_i, p, now);
            }
        }
        #[cfg(not(feature = "fault-swapmap-sub-then-empty"))]
        let mut w = p.state.load(Ordering::Acquire);
        #[cfg(not(feature = "fault-swapmap-sub-then-empty"))]
        loop {
            debug_assert!(uses(w) >= n, "swap map: a use given back that was not held");
            let mut next = w.saturating_sub(n.min(uses(w)));
            let last = uses(next) == 0 && !alive(next);
            if last {
                next &= !PRESENT;
            }
            match p
                .state
                .compare_exchange_weak(w, next, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => {
                    if last {
                        self.retire(p);
                    }
                    return;
                }
                Err(now) => w = now,
            }
        }
    }

    /// The area at a place (dead, no use, no longer present, its id still set so no attach takes the place) is gone: the place is retired, for a reaper to
    /// take its map out and give the place back. Frees nothing.
    fn retire(&self, p: &Place) {
        self.pending.fetch_add(1, Ordering::AcqRel);
        p.retired.store(1, Ordering::Release);
    }

    /// (the negative control's inline emptying: the map taken out and the place given back at once, by the one that gave the last use back)
    #[cfg(feature = "fault-swapmap-sub-then-empty")]
    fn empty_now(&self, i: usize, p: &Place, w: u64) {
        let _ = self.store.take(i);
        p.used.store(0, Ordering::Relaxed);
        p.scope.store(0, Ordering::Relaxed);
        p.payer.store(0, Ordering::Relaxed);
        p.charged.store(0, Ordering::Relaxed);
        let gen = (gen_of(w) + 1) & ((1 << (64 - GEN_SHIFT)) - 1);
        p.state.store(gen << GEN_SHIFT, Ordering::Release);
    }

    /// Is the place empty (no area, none being retired or reaped)? Its word is the generation alone.
    const fn vacant(w: u64) -> bool {
        w & ((1 << GEN_SHIFT) - 1) == 0
    }

    /// Are there places retired and not reaped? One load: the collector's look before it sleeps and a call's trigger. False only when none holds a token.
    pub fn reaps_pending(&self) -> bool {
        self.pending.load(Ordering::Acquire) != 0
    }

    /// Take one retired place for reaping: the token taken (one `swap`: two reapers never hold the same place), the map taken out of the store, the payer and the
    /// bytes read. The place stays out of every attach's reach until [`SwapMap::vacate`]. At most [`SWAP_AREAS_MAX`] looks; `None` when there is none.
    pub fn claim_retired(&self) -> Option<Held> {
        if !self.reaps_pending() {
            return None;
        }
        for (i, p) in self.places.iter().enumerate() {
            if p.retired.load(Ordering::Acquire) == 0 || p.retired.swap(0, Ordering::AcqRel) == 0 {
                continue;
            }
            self.pending.fetch_sub(1, Ordering::AcqRel);
            let payer = match p.payer.load(Ordering::Relaxed) {
                0 => None,
                #[allow(clippy::arithmetic_side_effects)] // INVARIANT: s >= 1 here
                s => Some(JobId::from_index((s - 1) as u32)),
            };
            return Some(Held {
                map: self.store.take(i),
                bytes: p.charged.load(Ordering::Relaxed),
                payer,
                place: Some(i),
            });
        }
        None
    }

    /// Give the retired place `held` came from back, at the next generation (the reaper has dropped the map and credited the payer).
    pub fn vacate(&self, held: &Held) {
        let Some(p) = held.place.and_then(|i| self.places.get(i)) else {
            return;
        };
        let w = p.state.load(Ordering::Acquire);
        p.used.store(0, Ordering::Relaxed);
        p.scope.store(0, Ordering::Relaxed);
        p.payer.store(0, Ordering::Relaxed);
        p.charged.store(0, Ordering::Relaxed);
        let gen = (gen_of(w) + 1) & ((1 << (64 - GEN_SHIFT)) - 1);
        p.state.store(gen << GEN_SHIFT, Ordering::Release);
    }

    /// Reap every retired place, dropping its map whole and crediting no one (the host tests' reaper for a map with no payer: the models).
    #[cfg(feature = "std-cells")]
    pub fn reap_all_host(&self) -> usize {
        let mut n = 0;
        while let Some(mut h) = self.claim_retired() {
            while !h.release(usize::MAX) {}
            self.vacate(&h);
            n += 1;
        }
        n
    }

    /// Attach area `area` with `slots` slots, scoped to `scope` (validated by the caller: `area` in 1..2^20, `slots` in 1..=SWAP_SLOTS_MAX), its map `map`
    /// made for `slots` slots by the caller (`Blocks::try_new`) and charged `bytes` to `payer`, who holds a use of its job that stays until the map is
    /// reaped. Attaches and deaths may run at once (see the module comment: the place is reserved by a compare-and-swap first). On a refusal the map is given
    /// back with the answer. At most 3 scans of the 32 places.
    #[allow(clippy::type_complexity)]
    pub fn attach_map(
        &self,
        (area, slots): (u64, u64),
        scope: Option<JobId>,
        (payer, bytes): (Option<JobId>, u64),
        map: FBox<Blocks>,
    ) -> Result<(), (Attached, FBox<Blocks>)> {
        if self.find(area).is_some() {
            return Err((Attached::Exists, map));
        }
        // the reservation: a vacant place's word to the area's id, neither present nor alive
        let Some((i, p, w)) = self.places.iter().enumerate().find_map(|(i, p)| {
            let w = p.state.load(Ordering::Acquire);
            let reserved = gen_of(w) << GEN_SHIFT | (area & ID_MASK) << ID_SHIFT;
            (Self::vacant(w)
                && p.state
                    .compare_exchange(w, reserved, Ordering::SeqCst, Ordering::Acquire)
                    .is_ok())
            .then_some((i, p, w))
        }) else {
            return Err((Attached::Exists, map));
        };
        // (another place of the same number, reserved or present: this attach gives up; of two that race, at least one sees the other)
        let twin = self.places.iter().enumerate().any(|(j, q)| {
            let x = q.state.load(Ordering::SeqCst);
            j != i && !Self::vacant(x) && id_of(x) == area
        });
        if twin {
            p.state.store(w, Ordering::Release);
            return Err((Attached::Exists, map));
        }
        if let Err(map) = self.store.put(i, map) {
            p.state.store(w, Ordering::Release);
            return Err((Attached::NoMemory, map));
        }
        p.total.store(slots, Ordering::Relaxed);
        p.used.store(0, Ordering::Relaxed);
        p.hint.store(0, Ordering::Relaxed);
        p.scope.store(
            scope.map_or(0, |j| u64::from(j.index()) + 1),
            Ordering::Relaxed,
        );
        p.payer.store(
            payer.map_or(0, |j| u64::from(j.index()) + 1),
            Ordering::Relaxed,
        );
        p.charged.store(bytes, Ordering::Relaxed);
        p.state.store(
            gen_of(w) << GEN_SHIFT | (area & ID_MASK) << ID_SHIFT | PRESENT | ALIVE,
            Ordering::Release,
        );
        Ok(())
    }

    /// Attach with a map made here, charged to no one (the host tests': `slots` small). The reaped places are given back first.
    #[cfg(feature = "std-cells")]
    pub fn attach(&self, area: u64, slots: u64, scope: Option<JobId>) -> Attached {
        self.reap_all_host();
        let lay = Layout::new(slots);
        let Some(map) = Blocks::try_new(&lay, &mut || {})
            .ok()
            .and_then(|b| FBox::try_new(b).ok())
        else {
            return Attached::NoMemory;
        };
        match self.attach_map((area, slots), scope, (None, 0), map) {
            Ok(()) => Attached::Ok,
            Err((a, _)) => a,
        }
    }

    /// Area `area` died: no slot is handed out from it any more; with no slot in use it is retired at once. Returns its slot count and scope (`None`: no live
    /// area of that number).
    pub fn kill(&self, area: u64) -> Option<(u64, Option<JobId>)> {
        let (_i, p, mut w) = self.find(area)?;
        // (read before the death: the place keeps its scope until it is vacated, so a reader of the live scopes never sees a live area unscoped)
        let n = p.total.load(Ordering::Relaxed);
        let scope = match p.scope.load(Ordering::Relaxed) {
            0 => None,
            #[allow(clippy::arithmetic_side_effects)] // INVARIANT: s >= 1 here
            s => Some(JobId::from_index((s - 1) as u32)),
        };
        // (with no use held, `present` goes in the same compare-and-swap: no use is taken between the death and the retiring)
        let next = loop {
            if !alive(w) || !present(w) || id_of(w) != area {
                return None;
            }
            let next = if uses(w) == 0 && cfg!(not(feature = "fault-swapmap-sub-then-empty")) {
                w & !ALIVE & !PRESENT
            } else {
                w & !ALIVE
            };
            match p
                .state
                .compare_exchange_weak(w, next, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => break next,
                Err(now) => w = now,
            }
        };
        self.lost.fetch_add(n, Ordering::Relaxed);
        if !present(next) {
            self.retire(p);
        }
        // (the negative control: the death clears `alive` alone and empties the place after it: a use taken between the two reads a freed map)
        #[cfg(feature = "fault-swapmap-sub-then-empty")]
        if uses(next) == 0 {
            crate::sync::spin_loop();
            self.empty_now(_i, p, next);
        }
        Some((n, scope))
    }

    /// Word `idx` of level `lvl` of place `i`'s map.
    fn word(&self, i: usize, lay: &Layout, lvl: usize, idx: u64) -> Option<&AtomicU64> {
        self.store.word(i, lay.at(lvl, idx))
    }

    /// Does word `idx` of level `lvl` have a free slot under it? Leaf: a clear bit among the area's own; a summary word: a set bit.
    fn has_free(&self, i: usize, lay: &Layout, lvl: usize, idx: u64) -> bool {
        match self.word(i, lay, lvl, idx) {
            None => false,
            Some(w) => {
                let v = w.load(Ordering::Acquire);
                if lvl == 0 {
                    !v & lay.valid(idx) != 0
                } else {
                    v != 0
                }
            }
        }
    }

    /// Clear the summary bits above leaf word `wi`, which is full (or found full): from the bottom up, each level's bit cleared (`fetch_and`) and the child
    /// looked at again, the bit set again if a free got in between (and the bits above it with `set_path`, and the climb ends); the climb ends at the first level whose word still has a bit
    /// set. At most `levels` clears and as many looks, and after a restore at most `levels` looks and sets.
    fn clear_path(&self, i: usize, lay: &Layout, wi: u64) {
        let (mut lvl, mut idx) = (1usize, wi);
        while lvl < lay.levels {
            let Some(word) = self.word(i, lay, lvl, idx / 64) else {
                return;
            };
            let bit = 1u64 << (idx % 64);
            let old = word.fetch_and(!bit, Ordering::AcqRel);
            pair_fence();
            if self.has_free(i, lay, lvl - 1, idx) {
                // (a free reached the child after it was seen full: its path may have been set before our clear; so the bits above are set again as the free
                // would have, for another claimer may have cleared them on seeing this word empty meanwhile)
                word.fetch_or(bit, Ordering::AcqRel);
                pair_fence();
                self.set_path_from(i, lay, lvl + 1, idx / 64);
                return;
            }
            if old & !bit != 0 {
                return;
            }
            idx /= 64;
            lvl += 1;
        }
    }

    /// Set the summary bits above leaf word `wi`, which has a free slot: from the leaf up, every level's bit, a `fetch_or` only where it is clear. At most
    /// `levels` looks and as many `fetch_or`s.
    fn set_path(&self, i: usize, lay: &Layout, wi: u64) {
        self.set_path_from(i, lay, 1, wi);
    }

    /// [`set_path`](Self::set_path) from level `lvl`, whose bit for child `idx` is the first: the levels below are the caller's, and a clear that the caller made
    /// there and did not undo stays (a restore sets the bits above the one it restored, not those under it).
    fn set_path_from(&self, i: usize, lay: &Layout, mut lvl: usize, mut idx: u64) {
        while lvl < lay.levels {
            let Some(word) = self.word(i, lay, lvl, idx / 64) else {
                return;
            };
            let bit = 1u64 << (idx % 64);
            if word.load(Ordering::Acquire) & bit == 0 {
                word.fetch_or(bit, Ordering::AcqRel);
                // (the pair again, one level up: this word's bit is written, then the bit above is looked at, against a clear of that bit and its look at this word)
                pair_fence();
            }
            idx /= 64;
            lvl += 1;
        }
    }

    /// The leaf word the summary points at, nearest the hint at every level: `Some(wi)`, or `None` when a summary word on the way says no word of the area has
    /// a free slot. At most `levels - 1` words.
    fn descend(&self, i: usize, lay: &Layout, hint: u64) -> Option<u64> {
        let mut idx = 0u64;
        // (the hint's digit at a level is where the search starts only while the path so far is the hint's own: once it left the hint's subtree it starts at the
        // first child, so the claims go on from the hint's word in order)
        let mut on_hint = true;
        for lvl in (1..lay.levels).rev() {
            let v = self.word(i, lay, lvl, idx)?.load(Ordering::Acquire);
            if v == 0 {
                return None;
            }
            let digit = ((hint >> (6 * (lvl - 1))) & 63) as u32;
            let d = if on_hint { digit } else { 0 };
            let bit = u64::from(d + v.rotate_right(d).trailing_zeros()) & 63;
            on_hint = on_hint && bit == u64::from(digit);
            idx = idx * 64 + bit;
        }
        Some(idx)
    }

    /// Claim a free slot of leaf word `wi`: `Some(local)`, or `None` when the word has none (a stale summary bit, cleared now) or [`CAS_TRIES`] swaps failed.
    fn claim_in(&self, i: usize, lay: &Layout, wi: u64) -> Option<u64> {
        let word = self.word(i, lay, 0, wi)?;
        let valid = lay.valid(wi);
        let mut v = word.load(Ordering::Acquire);
        for _ in 0..CAS_TRIES {
            let free = !v & valid;
            if free == 0 {
                self.clear_path(i, lay, wi);
                return None;
            }
            let bit = u64::from(free.trailing_zeros());
            match word.compare_exchange_weak(v, v | 1 << bit, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => {
                    if !(v | 1 << bit) & valid == 0 {
                        self.clear_path(i, lay, wi);
                    }
                    return Some(wi * 64 + bit);
                }
                Err(now) => v = now,
            }
        }
        None
    }

    /// A free slot of `area` (a global slot number), now in use; `None` when the area is full, dead or unknown. Never allocates; takes no lock; the work is
    /// bounded by the area's depth (see the module comment).
    pub fn alloc(&self, area: u64) -> Option<u64> {
        let (i, p, w) = self.find(area)?;
        Self::take_use(p, w, true)?;
        let lay = Layout::new(p.total.load(Ordering::Relaxed));
        let hint = p.hint.load(Ordering::Relaxed);
        for _ in 0..CLAIM_ATTEMPTS {
            let Some(wi) = self.descend(i, &lay, hint) else {
                break;
            };
            if let Some(local) = self.claim_in(i, &lay, wi) {
                p.used.fetch_add(1, Ordering::Relaxed);
                p.hint.store(wi, Ordering::Relaxed);
                return Some(area << SWAP_AREA_SHIFT | local);
            }
            if lay.levels == 1 {
                break;
            }
        }
        self.drop_uses(i, p, 1);
        None
    }

    /// Give back a slot (a global number) that is in use: its page went, or the write that reserved it was given up. Accepted for a dead area too. A slot
    /// that is not in use is a bug of the caller (`false`; nothing changes). At most `levels` words more than the leaf's.
    pub fn free(&self, slot: u64) -> bool {
        let (area, local) = (slot >> SWAP_AREA_SHIFT, slot & ((1 << SWAP_AREA_SHIFT) - 1));
        let Some((i, p, w)) = self.find(area) else {
            return false;
        };
        if Self::take_use(p, w, false).is_none() {
            return false;
        }
        let total = p.total.load(Ordering::Relaxed);
        let lay = Layout::new(total);
        let bit = 1u64 << (local % 64);
        // (the negative control: the summary set before the leaf bit is cleared: a claim that fills the word between the two clears the summary bit, and
        // the free that follows leaves a free slot under a clear bit)
        #[cfg(feature = "fault-swap-summary-before-leaf")]
        if local < total {
            self.set_path(i, &lay, local / 64);
        }
        let was = (local < total)
            .then(|| self.word(i, &lay, 0, local / 64))
            .flatten()
            .map(|word| {
                let was = word.fetch_and(!bit, Ordering::AcqRel) & bit != 0;
                pair_fence();
                was
            })
            .unwrap_or(false);
        if was {
            p.used.fetch_sub(1, Ordering::Relaxed);
            #[cfg(not(feature = "fault-swap-summary-before-leaf"))]
            self.set_path(i, &lay, local / 64);
        }
        self.drop_uses(i, p, if was { 2 } else { 1 });
        was
    }

    /// Is `slot` (a global number) in use?
    pub fn in_use(&self, slot: u64) -> bool {
        let (area, local) = (slot >> SWAP_AREA_SHIFT, slot & ((1 << SWAP_AREA_SHIFT) - 1));
        let Some((i, p, w)) = self.find(area) else {
            return false;
        };
        if Self::take_use(p, w, false).is_none() {
            return false;
        }
        let total = p.total.load(Ordering::Relaxed);
        let lay = Layout::new(total);
        let set = local < total
            && self
                .word(i, &lay, 0, local / 64)
                .is_some_and(|word| word.load(Ordering::Acquire) >> (local % 64) & 1 != 0);
        self.drop_uses(i, p, 1);
        set
    }

    /// The live areas' places, with their state words.
    fn each(&self) -> impl Iterator<Item = (&Place, u64)> + '_ {
        self.places.iter().filter_map(|p| {
            let w = p.state.load(Ordering::Acquire);
            present(w).then_some((p, w))
        })
    }

    /// The slots in use in all areas, dead ones too.
    pub fn used(&self) -> u64 {
        self.each()
            .map(|(p, _)| p.used.load(Ordering::Relaxed))
            .fold(0, u64::saturating_add)
    }

    /// The free slots of the areas that are alive.
    pub fn free_slots(&self) -> u64 {
        self.each()
            .filter(|&(_, w)| alive(w))
            .map(|(p, _)| {
                p.total
                    .load(Ordering::Relaxed)
                    .saturating_sub(p.used.load(Ordering::Relaxed))
            })
            .fold(0, u64::saturating_add)
    }

    /// The slots of the areas that died, in all.
    pub fn lost(&self) -> u64 {
        self.lost.load(Ordering::Relaxed)
    }

    /// Does the area exist and live?
    pub fn alive(&self, area: u64) -> bool {
        self.find(area).is_some_and(|(_, _, w)| alive(w))
    }

    /// Is `area` a swap area (alive, or dead with pages still on it)?
    pub fn is_area(&self, area: u64) -> bool {
        self.find(area).is_some()
    }

    /// Is any swap area alive?
    pub fn any_alive(&self) -> bool {
        self.each().any(|(_, w)| alive(w))
    }

    /// Does the live area `area` have a free slot?
    pub fn has_room(&self, area: u64) -> bool {
        self.find(area).is_some_and(|(_, p, w)| {
            alive(w) && p.used.load(Ordering::Relaxed) < p.total.load(Ordering::Relaxed)
        })
    }

    /// The live areas, each with its scope (`None`: every job's).
    pub fn live_scopes(&self) -> impl Iterator<Item = (u64, Option<JobId>)> + '_ {
        self.each().filter(|&(_, w)| alive(w)).map(|(p, w)| {
            let scope = match p.scope.load(Ordering::Relaxed) {
                0 => None,
                #[allow(clippy::arithmetic_side_effects)] // INVARIANT: s >= 1 here
                s => Some(JobId::from_index((s - 1) as u32)),
            };
            (id_of(w), scope)
        })
    }

    /// The host tests' set-up of a big area without claiming every slot: area `area` made full but for the slots `free` (local numbers), its counts and summary
    /// bits made to agree. Only on a quiet area (no other operation runs).
    #[cfg(feature = "std-cells")]
    #[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under (a host test's set-up)
    pub fn preset_all_used_but(&self, area: u64, free: &[u64]) {
        let Some((i, p, w)) = self.find(area) else {
            return;
        };
        if Self::take_use(p, w, false).is_none() {
            return;
        }
        let total = p.total.load(Ordering::Relaxed);
        let lay = Layout::new(total);
        for wi in 0..lay.words[0] {
            let mut v = lay.valid(wi);
            for f in free {
                if f / 64 == wi {
                    v &= !(1u64 << (f % 64));
                }
            }
            if let Some(x) = self.word(i, &lay, 0, wi) {
                x.store(v, Ordering::Relaxed);
            }
        }
        for lvl in 1..lay.levels {
            for c in 0..lay.words[lvl - 1] {
                if let Some(x) = self.word(i, &lay, lvl, c / 64) {
                    let bit = 1u64 << (c % 64);
                    if self.has_free(i, &lay, lvl - 1, c) {
                        x.fetch_or(bit, Ordering::Relaxed);
                    } else {
                        x.fetch_and(!bit, Ordering::Relaxed);
                    }
                }
            }
        }
        let used = total - free.len() as u64;
        p.used.store(used, Ordering::Relaxed);
        // (the state's use count holds the slots in use)
        p.state.fetch_add(used, Ordering::AcqRel);
        self.drop_uses(i, p, 1);
    }

    /// The bits of each area's map agree with its count, and each summary bit with the word under it (the audit, at rest). **Not a kernel path**: it reads
    /// every word of every map (up to 2^28 words an area), so it is the host tests' alone.
    #[cfg(feature = "std-cells")]
    pub fn audit(&self) -> Result<(), alloc::string::String> {
        for (i, p) in self.places.iter().enumerate() {
            let w = p.state.load(Ordering::Acquire);
            if !present(w) || Self::take_use(p, w, false).is_none() {
                continue;
            }
            let (used, total) = (
                p.used.load(Ordering::Relaxed),
                p.total.load(Ordering::Relaxed),
            );
            let (set, bad) = self.audit_place(i, total);
            self.drop_uses(i, p, 1);
            Self::audit_verdict(id_of(w), (set, bad), used, total)?;
        }
        Ok(())
    }

    #[cfg(feature = "std-cells")]
    #[inline(never)]
    fn audit_verdict(
        id: u64,
        (set, bad): (u64, Option<(usize, u64, bool)>),
        used: u64,
        total: u64,
    ) -> Result<(), alloc::string::String> {
        if let Some((lvl, c, bit)) = bad {
            return Err(alloc::format!(
                "swap area {id}: the summary bit over word {c} of level {lvl} is {bit}, the word under it says the opposite",
            ));
        }
        if set != used || used > total {
            return Err(alloc::format!(
                "swap area {id}: {used} slots counted in use, {set} bits set, {total} slots",
            ));
        }
        Ok(())
    }

    /// The set bits of place `i`'s leaf and the first summary bit that disagrees with the word under it.
    #[cfg(feature = "std-cells")]
    #[inline(never)]
    fn audit_place(&self, i: usize, total: u64) -> (u64, Option<(usize, u64, bool)>) {
        {
            let lay = Layout::new(total);
            let mut set = 0u64;
            for wi in 0..lay.words[0] {
                set += self
                    .word(i, &lay, 0, wi)
                    .map_or(0, |x| u64::from(x.load(Ordering::Acquire).count_ones()));
            }
            let mut bad = None;
            for lvl in 1..lay.levels {
                for c in 0..lay.words[lvl - 1] {
                    let bit = self
                        .word(i, &lay, lvl, c / 64)
                        .is_some_and(|x| x.load(Ordering::Acquire) >> (c % 64) & 1 != 0);
                    if bit != self.has_free(i, &lay, lvl - 1, c) {
                        bad = Some((lvl - 1, c, bit));
                    }
                }
            }
            (set, bad)
        }
    }
}
