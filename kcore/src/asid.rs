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

/// The allocator: the ASIDs a hart implements, and where the current generation is up to, in one word (OLF1: no lock; LA6 P19).
#[derive(Debug)]
pub struct Asids {
    /// The highest ASID the harts implement (`2^bits - 1`, at most 0xffff).
    max: u16,
    /// The generation (high 32 bits) and the next ASID to hand out in it.
    word: core::sync::atomic::AtomicU64,
    /// The generation, readable through a share (`generation_cell`): a thread whose tag is of this generation may keep its ASID with no look at
    /// the allocator. At least the generation of every tag handed out (published before `alloc` returns).
    published: alloc::sync::Arc<core::sync::atomic::AtomicU64>,
}

impl Asids {
    /// An allocator for harts that implement `bits` bits of ASID (1 to 16; a hart may implement fewer than the 16 the format has).
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
    // INVARIANT: bits is clamped to 1..=16, so the shift is at most 15
    pub fn new(bits: u32) -> Asids {
        let bits = bits.clamp(1, 16);
        Asids {
            max: u16::MAX >> (16 - bits), // (bits is 1 to 16: 2^bits - 1)
            word: core::sync::atomic::AtomicU64::new((1 << 32) | 1),
            published: alloc::sync::Arc::new(core::sync::atomic::AtomicU64::new(1)),
        }
    }

    /// The cell that holds the current generation, for readers that have no share of the allocator.
    pub fn generation_cell(&self) -> alloc::sync::Arc<core::sync::atomic::AtomicU64> {
        self.published.clone()
    }

    /// The generation ASIDs are being handed out in now.
    pub fn generation(&self) -> u64 {
        self.word.load(core::sync::atomic::Ordering::Acquire) >> 32
    }

    /// The highest ASID.
    pub fn max_asid(&self) -> u16 {
        self.max
    }

    /// A fresh tag. When this generation's ASIDs are used up the generation advances first.
    pub fn alloc(&self) -> AsTag {
        use core::sync::atomic::Ordering;
        let mut word = self.word.load(Ordering::Acquire);
        loop {
            let (mut gen, mut next) = (word >> 32, word & 0xffff_ffff);
            if next > u64::from(self.max) {
                gen = gen.saturating_add(1); // (32 bits of generations of up to 65535 tags each: more than any run makes)
                next = 1;
            }
            let new = (gen << 32) | next.saturating_add(1);
            match self
                .word
                .compare_exchange(word, new, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => {
                    if self.published.load(Ordering::Acquire) < gen {
                        self.published.fetch_max(gen, Ordering::AcqRel);
                    }
                    return AsTag {
                        asid: next as u16, // (<= max <= 0xffff)
                        gen,
                    };
                }
                Err(now) => word = now,
            }
        }
    }

    /// Is `tag` of the current generation (so its ASID is its own)?
    pub fn is_current(&self, tag: AsTag) -> bool {
        tag.gen == self.generation()
    }

    /// Give a stale tag a fresh one. Returns whether it changed. The kernel's tag is never stale.
    pub fn refresh(&self, tag: &mut AsTag) -> bool {
        if *tag == AsTag::KERNEL || self.is_current(*tag) {
            return false;
        }
        *tag = self.alloc();
        true
    }
}

impl AsTag {
    /// The tag in one word (`gen << 16 | asid`): what a process's cell holds.
    #[must_use]
    pub fn to_word(self) -> u64 {
        (self.gen << 16) | u64::from(self.asid)
    }

    #[must_use]
    pub fn from_word(word: u64) -> AsTag {
        AsTag {
            asid: word as u16,
            gen: word >> 16,
        }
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
/// The bits of the old-ASIDs word that say what it holds; the rest is its change count.
const CONTENT: u64 = OVERFLOW | 0x0000_ffff_ffff_ffff;
const OLD_COUNT: u64 = !CONTENT;
const OLD_COUNT_ONE: u64 = 1 << 48;

/// The old-ASIDs word with `content`, one change after `before` (so that a swap made from `before` fails, whatever the content is now).
fn recounted(before: u64, content: u64) -> u64 {
    let count = if cfg!(feature = "fault-asid-uncounted-old") {
        0
    } else {
        before.wrapping_add(OLD_COUNT_ONE) & OLD_COUNT
    };
    content | count
}

/// The current-tag word of an [`AsidSet`]: the ASID in bits 0 to 15, a change count in 16 to 31, the generation in 32 to 63 (a generation beyond 32 bits
/// is held as the largest: a generation is 65535 allocations, and a set that reached it would only stop pruning). The count makes a swap made from
/// an earlier look fail though the same tag is current again.
fn current_word(tag: AsTag, before: u64) -> u64 {
    let count = ((before >> 16) as u16).wrapping_add(1);
    (held_gen(tag.gen) << 32) | (u64::from(count) << 16) | u64::from(tag.asid)
}

/// A generation as the current-tag word holds it.
fn held_gen(gen: u64) -> u64 {
    gen.min(u64::from(u32::MAX))
}

/// The tag a current-tag word holds.
fn current_tag(word: u64) -> AsTag {
    AsTag {
        asid: word as u16,
        gen: word >> 32,
    }
}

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
/// The protocol is `ranon`'s (a store-buffering shape): the installing hart puts itself in the space's `ran_on`, then calls [`AsidSet::note`] **before** it
/// writes `satp` with the space's tag, and the unmapper reads [`AsidSet::snapshot_after_change`] **after** it changed the table. Nothing here is a lock
/// (OLF2: a return to user mode holds none, so installs and prunes of one space run on several harts at once). Readers only load. A writer keeps one
/// thing true: **an ASID a hart may run under is in the current word or among the old ones**, and both words carry a change count.
/// * [`AsidSet::note`] of a tag that is not the current one puts the current ASID among the old ones **first** and then swaps the current word from the one
///   it read; if another writer changed it, it starts again. The old word is rewritten though the ASID is there already, so that a prune that looked
///   before fails.
/// * [`AsidSet::prune`] reads the old word, then the current one, then asks whether the old ASIDs are dead, and swaps the old word from the one it read.
///   It **keeps the ASID that is current** when it looked: a `note` that has put it among the old ones may not have swapped the current word yet, and a
///   hart that found it current wrote nothing. A hart that finds it current later, or makes it current again, does so through a change of one of the two
///   words that the swap, or a later `note`, sees.
#[derive(Debug)]
pub struct AsidSet {
    /// The space's current tag and its change count (`current_word`; ASID 0: none yet).
    cur: AtomicU64,
    /// The old ASIDs, 16 bits each (0: empty), the overflow bit, and a change count (`recounted`).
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
            old: AtomicU64::new(0),
            old_gen: AtomicU64::new(0),
        }
    }

    /// The space's tag is about to be installed on some hart (before its `satp` write; the hart is in `ran_on` already). A tag the set holds as its current
    /// one, of this generation or a later one, changes nothing; anything else becomes the current one, the one before it going onto the old ones first,
    /// so that a reader never sees a set without the ASID a hart may still run under (it reads the current one first, then the old ones; this writes the
    /// old ones first). Lock-free: a swap of the current word fails only because another writer's succeeded.
    pub fn note(&self, tag: AsTag) {
        // (the hart's bit in `ran_on` is visible before the set is read: a pruner that did not see the bit changed a word before this reads it, or finds
        // the ASID current)
        fence(Ordering::SeqCst);
        let mut seen = self.cur.load(Ordering::SeqCst);
        loop {
            let cur = current_tag(seen);
            if cur.asid == tag.asid && cur.gen >= held_gen(tag.gen) {
                break;
            }
            if cur.asid != 0 && cur.asid != tag.asid {
                self.push_old(cur);
            }
            match self.cur.compare_exchange(
                seen,
                current_word(tag, seen),
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => break,
                Err(now) => seen = now,
            }
        }
        // (and what was read, or written, is ordered before this hart's walks: the unmapper reads the set after its change to the table)
        fence(Ordering::SeqCst);
    }

    /// Put `tag`'s ASID among the old ones (there already or not, the word changes), its generation first.
    fn push_old(&self, tag: AsTag) {
        self.old_gen.fetch_max(tag.gen, Ordering::SeqCst);
        let asid = u64::from(tag.asid);
        let mut old = self.old.load(Ordering::SeqCst);
        loop {
            let mut content = old & CONTENT;
            if !(0..OLD_SLOTS).any(|i| slot_of(content, i) == asid) {
                match (0..OLD_SLOTS).find(|&i| slot_of(content, i) == 0) {
                    Some(i) => content = with_slot(content, i, asid),
                    None => content |= OVERFLOW,
                }
            }
            match self.old.compare_exchange(
                old,
                recounted(old, content),
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => return,
                Err(now) => old = now,
            }
        }
    }

    /// Does the set hold old ASIDs (so a [`AsidSet::prune`] may have something to drop)? One load, for the install path.
    pub fn has_old(&self) -> bool {
        self.old.load(Ordering::Relaxed) & CONTENT != 0
    }

    /// Forget the old ASIDs if `dead(gen)` says no hart can still cache translations under an ASID of generation `gen` or older (every hart that ran
    /// the space has since flushed everything for a newer generation: `HartGen`). The ASID that is current stays. One try: if the set changed
    /// meanwhile, nothing is dropped and the next install asks again. `true` when something was dropped.
    pub fn prune(&self, dead: impl FnOnce(u64) -> bool) -> bool {
        let old = self.old.load(Ordering::SeqCst);
        if old & CONTENT == 0 {
            return false;
        }
        // (after the old word: see the type's account)
        let current = u64::from(current_tag(self.cur.load(Ordering::SeqCst)).asid);
        let holds_current =
            old & OVERFLOW != 0 || (0..OLD_SLOTS).any(|i| slot_of(old, i) == current);
        let keep =
            if current != 0 && holds_current && !cfg!(feature = "fault-asid-prune-drops-current") {
                with_slot(0, 0, current)
            } else {
                0
            };
        if keep == old & CONTENT {
            return false;
        }
        // (the set was read before `ran_on` is: see `note`)
        fence(Ordering::SeqCst);
        if !dead(self.old_gen.load(Ordering::SeqCst)) {
            return false;
        }
        self.old
            .compare_exchange(
                old,
                recounted(old, keep),
                Ordering::SeqCst,
                Ordering::SeqCst,
            )
            .is_ok()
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
