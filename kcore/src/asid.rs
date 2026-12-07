//! The address-space identifier allocator (L18, KERNEL-V1-SPEC 5.4, SCHED-SMP-SPEC 3.10).
//!
//! An address space holds a [`AsTag`]: an ASID and the generation it was handed out in. ASIDs are unique among the tags of one generation
//! (0 belongs to the kernel and is never handed out) and are not reused within it: when the hart's ASID space is used up the generation
//! advances and ASIDs start again. A tag of an older generation is **stale**: its ASID may now belong to another address space, so the
//! holder must take a fresh tag ([`Asids::refresh`]) before it is next installed, and a hart that has not flushed since the generation
//! advanced must flush everything before it installs any tag of the new generation ([`HartGen`]). That is TLB1 per generation: an ASID is
//! in use by two address spaces on one hart only after that hart has flushed. There is no mode that flushes on every switch: a hart with a
//! short ASID field only advances generations more often.

/// An address space's identifier and the generation it was allocated in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AsTag {
    pub asid: u16,
    pub gen: u64,
}

impl AsTag {
    /// The kernel's own space: ASID 0, generation 0 (never stale: nothing else gets ASID 0).
    pub const KERNEL: AsTag = AsTag { asid: 0, gen: 0 };
}

/// The allocator: the ASIDs a hart implements, and where the current generation is up to.
#[derive(Debug)]
pub struct Asids {
    /// The highest ASID the harts implement (`2^bits - 1`, at most 0xffff).
    max: u16,
    gen: u64,
    /// The next ASID to hand out in this generation.
    next: u32,
    /// The generation, readable with no lock (`generation_cell`): a thread whose tag is of this generation may keep its ASID with no look at the allocator.
    published: alloc::sync::Arc<core::sync::atomic::AtomicU64>,
}

impl Asids {
    /// An allocator for harts whose ASID field is `bits` wide (1 to 16: probed at boot). The first generation is 1 (generation 0 is the
    /// kernel's).
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: bits is clamped to 1..=16 on the next line, so 16 - bits does not underflow
    pub fn new(bits: u32) -> Asids {
        let bits = bits.clamp(1, 16);
        Asids {
            max: u16::MAX >> (16 - bits), // (bits is 1 to 16: 2^bits - 1)
            gen: 1,
            next: 1,
            published: alloc::sync::Arc::new(core::sync::atomic::AtomicU64::new(1)),
        }
    }

    /// The cell that holds the current generation, for readers that do not hold the allocator's lock.
    pub fn generation_cell(&self) -> alloc::sync::Arc<core::sync::atomic::AtomicU64> {
        self.published.clone()
    }

    /// The generation ASIDs are being handed out in now.
    pub fn generation(&self) -> u64 {
        self.gen
    }

    /// The highest ASID.
    pub fn max_asid(&self) -> u16 {
        self.max
    }

    /// A fresh tag. When this generation's ASIDs are used up the generation advances first.
    pub fn alloc(&mut self) -> AsTag {
        if self.next > u32::from(self.max) {
            self.gen = self.gen.saturating_add(1); // (a u64 counter: it does not wrap in any lifetime)
            self.next = 1;
            self.published
                .store(self.gen, core::sync::atomic::Ordering::Release);
        }
        let asid = self.next as u16; // (<= max <= 0xffff)
        self.next = self.next.saturating_add(1);
        AsTag {
            asid,
            gen: self.gen,
        }
    }

    /// Is `tag` of the current generation (so its ASID is its own)?
    pub fn is_current(&self, tag: AsTag) -> bool {
        tag.gen == self.gen
    }

    /// Give a stale tag a fresh one. Returns whether it changed. The kernel's tag is never stale.
    pub fn refresh(&mut self, tag: &mut AsTag) -> bool {
        if *tag == AsTag::KERNEL || self.is_current(*tag) {
            return false;
        }
        *tag = self.alloc();
        true
    }
}

/// What one hart knows: the generation it last flushed for. Before a tag of a newer generation is installed on the hart it must flush
/// everything ([`HartGen::needs_flush`]), then record it ([`HartGen::flushed`]).
#[derive(Debug, Default)]
pub struct HartGen {
    seen: u64,
}

impl HartGen {
    pub const fn new() -> HartGen {
        HartGen { seen: 0 }
    }

    /// The newest generation the hart has flushed for.
    pub fn seen(&self) -> u64 {
        self.seen
    }

    /// Must the hart flush before it installs a tag of generation `gen`?
    pub fn needs_flush(&self, gen: u64) -> bool {
        gen > self.seen
    }

    /// The hart has flushed everything and now has nothing cached from before `gen`.
    pub fn flushed(&mut self, gen: u64) {
        self.seen = self.seen.max(gen);
    }
}

// ---- the ASIDs an address space may be cached under (T312, T205 item 3) ----

use crate::sync::{fence, AtomicU64, Ordering};

/// How many old ASIDs a space remembers besides its current one; one more than that and the set says "overflow" (a flush of it is the whole TLB).
pub const OLD_SLOTS: usize = 3;
/// The most ASIDs a snapshot holds: the current one and the old ones.
pub const SET_MAX: usize = OLD_SLOTS + 1;
const OVERFLOW: u64 = 1 << 63;

/// Slot `i` (16 bits) of the packed old ASIDs `word` (0: empty).
fn slot_of(word: u64, i: usize) -> u64 {
    word.checked_shr((i as u32).saturating_mul(16)).unwrap_or(0) & 0xffff
}

/// `word` with `asid` in slot `i` (which was empty).
fn with_slot(word: u64, i: usize, asid: u64) -> u64 {
    word | asid.checked_shl((i as u32).saturating_mul(16)).unwrap_or(0)
}

/// What a shootdown of a space has to cover: the ASIDs the space may be cached under, read after the change ([`AsidSet::snapshot_after_change`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AsidSnapshot {
    slots: [u16; SET_MAX],
    n: u8,
    overflow: bool,
}

impl AsidSnapshot {
    /// A set of exactly these ASIDs (the host models; duplicates and 0 are dropped; more than [`SET_MAX`] is an overflow).
    pub fn of(asids: &[u16]) -> AsidSnapshot {
        let mut s = AsidSnapshot::default();
        for &a in asids {
            s.add(a);
        }
        s
    }

    /// The overflow: more ASIDs than a set holds, so a flush is of the whole TLB.
    pub fn overflowed() -> AsidSnapshot {
        AsidSnapshot {
            overflow: true,
            ..AsidSnapshot::default()
        }
    }

    fn add(&mut self, asid: u16) {
        if asid == 0 || self.asids().contains(&asid) {
            return;
        }
        match self.slots.get_mut(usize::from(self.n)) {
            Some(slot) => {
                *slot = asid;
                self.n = self.n.saturating_add(1);
            }
            None => self.overflow = true,
        }
    }

    /// The ASIDs.
    pub fn asids(&self) -> &[u16] {
        self.slots.get(..usize::from(self.n)).unwrap_or(&[])
    }

    /// Did the space hold more ASIDs than the set keeps?
    pub fn overflow(&self) -> bool {
        self.overflow
    }
}

/// The ASIDs one address space may have translations cached under, kept with the space's tag (SCHED-SMP-SPEC 3.10, T205 item 3). A thread can
/// run under its space's old ASID after the space took a fresh tag (the generation turned and another hart refreshed it: a hart runs on until its
/// next trap), and what it caches there is the space's own: a flush by ASID has to name every ASID the space held, not only its current one.
///
/// Normally the set is one ASID; after a refresh it is two, until every hart that ran the space has flushed since (the old one is then dead, and
/// [`AsidSet::prune`] drops it). It remembers at most [`SET_MAX`]; more is an overflow, which a flush answers with the whole TLB.
///
/// The protocol is `ranon`'s (a store-buffering shape): the installing hart calls [`AsidSet::note`] **before** it writes `satp` with the space's tag,
/// and the unmapper reads [`AsidSet::snapshot_after_change`] **after** it changed the table. Writers (`note`, `prune`) are serialised by the caller (the
/// object lock: the tag is changed there); readers need no lock.
#[derive(Debug)]
pub struct AsidSet {
    /// The space's current ASID (0: none yet).
    cur: AtomicU64,
    /// The generation `cur` was handed out in.
    cur_gen: AtomicU64,
    /// The old ASIDs, 16 bits each (0: empty), and the overflow bit.
    old: AtomicU64,
    /// The newest generation any old ASID belongs to: they are all dead once every hart that ran the space has flushed since then.
    old_gen: AtomicU64,
}

impl Default for AsidSet {
    fn default() -> Self {
        Self::new()
    }
}

impl AsidSet {
    /// No ASID yet (a space nobody has installed).
    pub fn new() -> AsidSet {
        AsidSet {
            cur: AtomicU64::new(0),
            cur_gen: AtomicU64::new(0),
            old: AtomicU64::new(0),
            old_gen: AtomicU64::new(0),
        }
    }

    /// The space's tag is about to be installed on some hart (before its `satp` write). A tag whose ASID is the current one changes nothing but the
    /// generation recorded; a new ASID pushes the current one onto the old ones first, so that a reader never sees a set without the ASID a hart
    /// may still run under (it reads the current one first, then the old ones; this writes the old ones first).
    pub fn note(&self, tag: AsTag) {
        let cur = self.cur.load(Ordering::Relaxed);
        if cur == u64::from(tag.asid) {
            if self.cur_gen.load(Ordering::Relaxed) != tag.gen {
                self.cur_gen.store(tag.gen, Ordering::Relaxed);
            }
            return;
        }
        if cur != 0 {
            let mut old = self.old.load(Ordering::Relaxed);
            let present = (0..OLD_SLOTS).any(|i| slot_of(old, i) == cur);
            if !present {
                match (0..OLD_SLOTS).find(|&i| slot_of(old, i) == 0) {
                    Some(i) => old = with_slot(old, i, cur),
                    None => old |= OVERFLOW,
                }
            }
            let g = self.old_gen.load(Ordering::Relaxed);
            let cg = self.cur_gen.load(Ordering::Relaxed);
            if cg > g {
                self.old_gen.store(cg, Ordering::Relaxed);
            }
            self.old.store(old, Ordering::SeqCst);
        }
        self.cur_gen.store(tag.gen, Ordering::Relaxed);
        self.cur.store(u64::from(tag.asid), Ordering::SeqCst);
        fence(Ordering::SeqCst);
    }

    /// Is `tag` the set's current entry, ASID and generation both (so [`AsidSet::note`] of it would change nothing)? A reader: the lock-free return to
    /// user mode asks it before it installs the tag on a hart that has not run the space (OSP7), where the locked return would note the tag first.
    pub fn is_current(&self, tag: AsTag) -> bool {
        self.cur.load(Ordering::Acquire) == u64::from(tag.asid)
            && self.cur_gen.load(Ordering::Acquire) == tag.gen
    }

    /// Does the set hold old ASIDs (so a [`AsidSet::prune`] may have something to drop)? One load, for the install path.
    pub fn has_old(&self) -> bool {
        self.old.load(Ordering::Relaxed) != 0
    }

    /// Forget the old ASIDs if `dead(gen)` says no hart can still cache translations under an ASID of generation `gen` or older (every hart that ran
    /// the space has since flushed everything for a newer generation: `HartGen`). A writer: serialised with `note`.
    pub fn prune(&self, dead: impl FnOnce(u64) -> bool) -> bool {
        if self.old.load(Ordering::Relaxed) == 0 || !dead(self.old_gen.load(Ordering::Relaxed)) {
            return false;
        }
        self.old.store(0, Ordering::SeqCst);
        true
    }

    /// The ASIDs the space may be cached under, read **after** the caller changed the table (a full fence comes first, so the change is visible
    /// before the set is read).
    pub fn snapshot_after_change(&self) -> AsidSnapshot {
        fence(Ordering::SeqCst);
        // (the current ASID first, then the old ones: `note` writes them the other way round)
        let cur = self.cur.load(Ordering::SeqCst);
        let old = self.old.load(Ordering::SeqCst);
        let mut s = AsidSnapshot::default();
        s.add(u16::try_from(cur & 0xffff).unwrap_or(0));
        for i in 0..OLD_SLOTS {
            s.add(u16::try_from(slot_of(old, i)).unwrap_or(0));
        }
        s.overflow |= old & OVERFLOW != 0;
        s
    }

    /// The set with no ordering (statistics and the tests).
    pub fn peek(&self) -> AsidSnapshot {
        let cur = self.cur.load(Ordering::Relaxed);
        let old = self.old.load(Ordering::Relaxed);
        let mut s = AsidSnapshot::default();
        s.add(u16::try_from(cur & 0xffff).unwrap_or(0));
        for i in 0..OLD_SLOTS {
            s.add(u16::try_from(slot_of(old, i)).unwrap_or(0));
        }
        s.overflow |= old & OVERFLOW != 0;
        s
    }
}
