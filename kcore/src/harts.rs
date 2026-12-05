//! The harts of the machine (SC1, KERNEL-V1-SPEC 2.3): which firmware hart ids the device tree lists under `/cpus` (any values, in any
//! order) and the hart masks the firmware's remote-fence call wants. Pure: nodes and ids in, numbers out. A hart has a dense **index** (the
//! position in the list this module returns, the boot hart first) and a firmware **id**; only the SBI and AIA layers use ids.

use crate::fdt::Node;
use crate::sync::{AtomicU64, Ordering};
use alloc::boxed::Box;
use alloc::vec::Vec;

/// The most harts the kernel manages (OD279, KERNEL-V1-SPEC 5.2 as amended on 2026-12-04): the backstop, not the size of anything. Every hart set and every per-hart
/// table is sized once at boot from the device tree's hart count ([`checked_count`]); a tree that lists more is refused, never truncated.
pub const MAX_HARTS: usize = 4096;

/// A device tree that lists more harts than [`MAX_HARTS`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TooManyHarts {
    /// How many harts the tree lists.
    pub found: usize,
}

impl core::fmt::Display for TooManyHarts {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            f,
            "the device tree lists {} harts, more than the {MAX_HARTS} this kernel manages: the boot stops (no hart is left out)",
            self.found
        )
    }
}

/// The hart count the boot sizes everything for, from the number of harts the tree lists: at least one (the boot hart), at most [`MAX_HARTS`]; more is an error the
/// boot reports and stops on.
pub fn checked_count(listed: usize) -> Result<usize, TooManyHarts> {
    if listed > MAX_HARTS {
        Err(TooManyHarts { found: listed })
    } else {
        Ok(listed.max(1))
    }
}

/// The hart count the boot sized the machine for (0 until [`set_boot_harts`]): the size of the sets that live in pooled, boot-made cells (`klock::aslock::AsCell`'s `ran_on`),
/// which are made where no count is passed. A host test that never boots gets [`HOST_HARTS`].
static BOOT_HARTS: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

/// The count a host test that did not set one gets: one word of harts. A kernel never relies on it (`set_boot_harts` comes first in the boot).
pub const HOST_HARTS: usize = 64;

/// Record the machine's hart count, once, before anything that is sized from it is made. A second call with another count is a bug (it panics): every set of the
/// run must have the same size.
#[allow(clippy::panic)] // INVARIANT: the boot calls it once; a second, different count would leave sets of two sizes, and the boot stops
pub fn set_boot_harts(harts: usize) {
    use core::sync::atomic::Ordering::SeqCst;
    let harts = harts.clamp(1, MAX_HARTS);
    if let Err(was) = BOOT_HARTS.compare_exchange(0, harts, SeqCst, SeqCst) {
        assert!(
            was == harts,
            "the hart count was set to {was}, then to {harts}"
        );
    }
}

/// The count the machine was sized for ([`HOST_HARTS`] when none was set).
pub fn boot_harts() -> usize {
    match BOOT_HARTS.load(core::sync::atomic::Ordering::SeqCst) {
        0 => HOST_HARTS,
        n => n,
    }
}

/// How many 64-bit words a set of `harts` harts takes (none for none: such a set allocates nothing).
pub const fn words_for(harts: usize) -> usize {
    harts.div_ceil(64)
}

/// The bit of hart `h` in its word.
const fn bit(h: usize) -> u64 {
    1u64 << (h % 64)
}

/// Does the negative control (`fault-hartset-low-word`) drop hart `h`? A set that keeps only the harts below 64 (the 64-bit mask of before OD279): the 65-hart
/// walk of `sched2_kernel_walk` and the property test of `hartset` must fail with it.
const fn dropped(h: usize) -> bool {
    cfg!(feature = "fault-hartset-low-word") && h >= 64
}

/// A set of harts by dense index (OD279), sized at boot from the device tree's hart count: one word per 64 harts, at most [`MAX_HARTS`] harts. Plain (not shared):
/// a snapshot, a result, a set one hart owns. [`AtomicHartSet`] is the shared one. Indices at or above the size the set was made for are a caller's bug (the
/// operations panic on them); iteration is in ascending order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HartSet {
    harts: usize,
    words: Vec<u64>,
}

impl HartSet {
    /// The empty set of `harts` harts.
    pub fn new(harts: usize) -> HartSet {
        HartSet {
            harts,
            words: alloc::vec![0; words_for(harts)],
        }
    }

    /// The set of all `harts` harts.
    pub fn full(harts: usize) -> HartSet {
        let mut s = HartSet::new(harts);
        for h in 0..harts {
            s.insert(h);
        }
        s
    }

    /// The set of the given harts.
    pub fn of(harts: usize, members: impl IntoIterator<Item = usize>) -> HartSet {
        let mut s = HartSet::new(harts);
        for h in members {
            s.insert(h);
        }
        s
    }

    /// How many harts the set was made for.
    pub fn harts(&self) -> usize {
        self.harts
    }

    /// The set's words (hart `h` is bit `h % 64` of word `h / 64`).
    pub fn words(&self) -> &[u64] {
        &self.words
    }

    /// Word `i` (0 past the end): harts `64 * i` to `64 * i + 63`.
    pub fn word(&self, i: usize) -> u64 {
        self.words.get(i).copied().unwrap_or(0)
    }

    /// Add hart `h`; whether it was not in the set.
    #[allow(clippy::indexing_slicing)] // INVARIANT: h is below the size the set was made for (the contract above), so its word exists
    pub fn insert(&mut self, h: usize) -> bool {
        assert!(
            h < self.harts,
            "hart {h} is not in a set of {} harts",
            self.harts
        );
        if dropped(h) {
            return false;
        }
        let w = &mut self.words[h / 64];
        let was = *w & bit(h) != 0;
        *w |= bit(h);
        !was
    }

    /// Take hart `h` out; whether it was in the set.
    #[allow(clippy::indexing_slicing)] // INVARIANT: as `insert`
    pub fn remove(&mut self, h: usize) -> bool {
        assert!(
            h < self.harts,
            "hart {h} is not in a set of {} harts",
            self.harts
        );
        let w = &mut self.words[h / 64];
        let was = *w & bit(h) != 0;
        *w &= !bit(h);
        was
    }

    /// Is hart `h` in the set? (A hart past the size is not.)
    pub fn contains(&self, h: usize) -> bool {
        self.words.get(h / 64).is_some_and(|w| w & bit(h) != 0)
    }

    /// How many harts are in the set.
    pub fn count(&self) -> usize {
        self.words.iter().map(|w| w.count_ones() as usize).sum()
    }

    /// Is the set empty?
    pub fn is_empty(&self) -> bool {
        self.words.iter().all(|&w| w == 0)
    }

    /// Empty the set.
    pub fn clear(&mut self) {
        self.words.iter_mut().for_each(|w| *w = 0);
    }

    /// The members, lowest first.
    pub fn iter(&self) -> impl Iterator<Item = usize> + '_ {
        Bits::new(self.words.len(), move |i| self.word(i))
    }

    /// The lowest member.
    pub fn first(&self) -> Option<usize> {
        self.iter().next()
    }

    /// Keep only the members that are also in `other` (the same size).
    pub fn intersect(&mut self, other: &HartSet) {
        for (i, w) in self.words.iter_mut().enumerate() {
            *w &= other.word(i);
        }
    }

    /// Add every member of `other`.
    pub fn union_with(&mut self, other: &HartSet) {
        for (i, w) in self.words.iter_mut().enumerate() {
            *w |= other.word(i);
        }
    }

    /// Keep only the members `keep` says yes to.
    pub fn retain(&mut self, mut keep: impl FnMut(usize) -> bool) {
        for h in 0..self.harts {
            if self.contains(h) && !keep(h) {
                self.remove(h);
            }
        }
    }
}

/// The members of a set given as words, lowest first, reading one word at a time (the word is read when the iterator reaches it, so a shared set is looked
/// at as it changes: the readers of such a set take it as a hint).
struct Bits<F: Fn(usize) -> u64> {
    words: usize,
    next_word: usize,
    cur: u64,
    read: F,
}

impl<F: Fn(usize) -> u64> Bits<F> {
    fn new(words: usize, read: F) -> Bits<F> {
        Bits {
            words,
            next_word: 0,
            cur: 0,
            read,
        }
    }
}

impl<F: Fn(usize) -> u64> Iterator for Bits<F> {
    type Item = usize;
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: cur is not zero where it is cleared of its lowest bit; the index is below 64 times the word count
    fn next(&mut self) -> Option<usize> {
        while self.cur == 0 {
            if self.next_word >= self.words {
                return None;
            }
            self.cur = (self.read)(self.next_word);
            self.next_word += 1;
        }
        let low = self.cur.trailing_zeros() as usize;
        self.cur &= self.cur - 1;
        Some((self.next_word - 1) * 64 + low)
    }
}

/// A set of harts that harts change and read at the same time (OD279): `online`, `idle`, `overloaded`, the pokes, `ran_on`. One atomic word per 64 harts, sized at
/// boot. **Every operation is per word**: a bit's own read-modify-write is atomic and has the ordering the caller names, and no two words are ever read or changed
/// as one step. The users' ordering arguments are therefore made word by word (TLB1: the installing hart's `fetch_or` and fence and the unmapper's fence and load
/// of that hart's word are the same pair they were with one word: a hart's bit lives in exactly one word, which is all its argument looks at); a reader that wants "the set at one
/// instant" does not exist, and the readers that look at several words take them as a hint (`overloaded`, `idle`) or are made safe by a fence between the change
/// and the reads (`ran_on`).
#[derive(Debug)]
pub struct AtomicHartSet {
    harts: usize,
    words: Box<[AtomicU64]>,
}

impl AtomicHartSet {
    /// The empty set of `harts` harts.
    pub fn new(harts: usize) -> AtomicHartSet {
        AtomicHartSet {
            harts,
            words: (0..words_for(harts)).map(|_| AtomicU64::new(0)).collect(),
        }
    }

    /// The set of all `harts` harts.
    pub fn full(harts: usize) -> AtomicHartSet {
        let s = AtomicHartSet::new(harts);
        for h in 0..harts {
            s.insert(h, Ordering::Relaxed);
        }
        s
    }

    /// How many harts the set was made for.
    pub fn harts(&self) -> usize {
        self.harts
    }

    /// How many words the set has.
    pub fn word_count(&self) -> usize {
        self.words.len()
    }

    /// Word `i` (0 past the end), read with `order`.
    pub fn word(&self, i: usize, order: Ordering) -> u64 {
        self.words.get(i).map_or(0, |w| w.load(order))
    }

    /// Add hart `h` (one atomic read-modify-write of its word, with `order`); whether it was not in the set.
    #[allow(clippy::indexing_slicing)] // INVARIANT: h is below the size the set was made for, so its word exists
    pub fn insert(&self, h: usize, order: Ordering) -> bool {
        assert!(
            h < self.harts,
            "hart {h} is not in a set of {} harts",
            self.harts
        );
        if dropped(h) {
            return false;
        }
        self.words[h / 64].fetch_or(bit(h), order) & bit(h) == 0
    }

    /// Take hart `h` out (one atomic read-modify-write of its word); whether it was in the set.
    #[allow(clippy::indexing_slicing)] // INVARIANT: as `insert`
    pub fn remove(&self, h: usize, order: Ordering) -> bool {
        assert!(
            h < self.harts,
            "hart {h} is not in a set of {} harts",
            self.harts
        );
        self.words[h / 64].fetch_and(!bit(h), order) & bit(h) != 0
    }

    /// Is hart `h` in the set (its word read with `order`)? A hart past the size is not.
    pub fn contains(&self, h: usize, order: Ordering) -> bool {
        self.words
            .get(h / 64)
            .is_some_and(|w| w.load(order) & bit(h) != 0)
    }

    /// The members, lowest first, each word read (with `order`) when the iterator reaches it.
    pub fn iter(&self, order: Ordering) -> impl Iterator<Item = usize> + '_ {
        Bits::new(self.words.len(), move |i| self.word(i, order))
    }

    /// The members of the set that are also in `other`, lowest first (`self`'s word and `other`'s read together, one word at a time).
    pub fn iter_and<'a>(
        &'a self,
        other: &'a AtomicHartSet,
        order: Ordering,
    ) -> impl Iterator<Item = usize> + 'a {
        Bits::new(self.words.len(), move |i| {
            self.word(i, order) & other.word(i, order)
        })
    }

    /// Is the set empty, as the words read one after the other?
    pub fn is_empty(&self, order: Ordering) -> bool {
        self.words.iter().all(|w| w.load(order) == 0)
    }

    /// How many harts are in the set, as the words read one after the other.
    pub fn count(&self, order: Ordering) -> usize {
        self.words
            .iter()
            .map(|w| w.load(order).count_ones() as usize)
            .sum()
    }

    /// A copy of the set, as the words read one after the other (not one instant: see the type).
    pub fn snapshot(&self, order: Ordering) -> HartSet {
        HartSet {
            harts: self.harts,
            words: self.words.iter().map(|w| w.load(order)).collect(),
        }
    }

    /// Take every member out and call `each` with each, lowest first, a word at a time (one `swap` of each word with `order`): the harts a caller owes work,
    /// each handed to exactly one taker even when several take at once. Allocates nothing. Returns how many were taken.
    pub fn drain(&self, order: Ordering, mut each: impl FnMut(usize)) -> usize {
        let mut n = 0usize;
        for (i, w) in self.words.iter().enumerate() {
            let mut cur = w.swap(0, order);
            while cur != 0 {
                each(
                    i.saturating_mul(64)
                        .saturating_add(cur.trailing_zeros() as usize),
                );
                cur &= cur.wrapping_sub(1);
                n = n.saturating_add(1);
            }
        }
        n
    }

    /// Empty the set, word by word (it allocates nothing; no other hart may be using the set).
    pub fn clear(&self) {
        for w in self.words.iter() {
            w.store(0, Ordering::Relaxed);
        }
    }

    /// Store `set` as the whole content, word by word (a statistic's record, not a protocol).
    pub fn store_from(&self, set: &HartSet, order: Ordering) {
        for (i, w) in self.words.iter().enumerate() {
            w.store(set.word(i), order);
        }
    }
}

/// The usable harts, one `cpu` node at a time (T340: the boot reads the harts without keeping them): feed it every child of `/cpus` with [`HartScan::cpu`], then
/// [`HartScan::finish`] with the boot hart.
#[derive(Debug, Default)]
pub struct HartScan {
    ids: Vec<u32>,
}

impl HartScan {
    pub fn new() -> HartScan {
        HartScan::default()
    }

    /// One child of `/cpus`, named `name`: a hart if it is `cpu` or `cpu@*`, its `compatible` names a RISC-V hart, its `status` is not disabled and its `reg` is one cell.
    pub fn cpu(&mut self, name: &str, n: &(impl crate::fdt::Props + ?Sized)) {
        if !(name == "cpu" || name.starts_with("cpu@")) {
            return;
        }
        let riscv = n
            .prop("compatible")
            .is_some_and(|c| c.split(|&b| b == 0).any(|s| s.starts_with(b"riscv")));
        let usable = n
            .prop("status")
            .is_none_or(|s| s.starts_with(b"okay") || s.starts_with(b"ok"));
        // `reg` is one cell (the hart id) under `#address-cells = <1>`, which the RISC-V binding fixes
        let cells = n.cells("reg");
        let &[id] = cells.as_slice() else {
            return;
        };
        if riscv && usable && !self.ids.contains(&id) {
            self.ids.push(id);
        }
    }

    /// How many distinct harts so far.
    pub fn count(&self) -> usize {
        self.ids.len()
    }

    /// The ids, the boot hart `boot_id` first and the others in tree order; `None` when the tree does not list the boot hart.
    pub fn finish(mut self, boot_id: u32) -> Option<Vec<u32>> {
        let at = self.ids.iter().position(|&i| i == boot_id)?;
        self.ids.remove(at);
        self.ids.insert(0, boot_id);
        Some(self.ids)
    }
}

/// The firmware ids of the harts the tree lists under `/cpus` (`cpu@*` nodes whose `compatible` names a RISC-V hart and whose `status` is not
/// disabled), the boot hart `boot_id` first and the others in tree order. `None` when the tree does not list the boot hart (the caller then
/// has only the boot hart).
pub fn hart_ids(nodes: &[Node], boot_id: u32) -> Option<Vec<u32>> {
    let mut scan = HartScan::new();
    for n in nodes {
        let Some(name) = n.path.strip_prefix("/cpus/") else {
            continue;
        };
        if !name.contains('/') {
            scan.cpu(name, n);
        }
    }
    scan.finish(boot_id)
}

/// [`hart_ids`] for the boot (OD279): the usable harts the tree lists, or `TooManyHarts` when there are more than [`MAX_HARTS`]. The boot stops with the
/// message; no hart is left out and none is silently dropped.
pub fn boot_ids(nodes: &[Node], boot_id: u32) -> Result<Option<Vec<u32>>, TooManyHarts> {
    let ids = hart_ids(nodes, boot_id);
    if let Some(v) = &ids {
        checked_count(v.len())?;
    }
    Ok(ids)
}

/// [`boot_ids`] read from the blob, a hart at a time (T340): the tree's harts are never held. `Err` (outer) is a tree [`crate::fdt::for_each_cpu`] cannot read;
/// the caller decides what that means (the boot refuses one that is too big and takes one hart for any other fault).
pub fn boot_ids_from_blob(
    blob: &[u8],
    boot_id: u32,
) -> Result<Result<Option<Vec<u32>>, TooManyHarts>, crate::fdt::FdtError> {
    let mut scan = HartScan::new();
    crate::fdt::for_each_cpu(blob, |cpu| scan.cpu(cpu.name, cpu))?;
    let ids = scan.finish(boot_id);
    Ok(match &ids {
        Some(v) => checked_count(v.len()).map(|_| ids),
        None => Ok(None),
    })
}

/// Call `each(hart_mask, hart_mask_base)` for the harts `ids`, the pairs the firmware's remote-fence calls want: one per group of 64
/// consecutive ids, the base being the first id of the group (a multiple of 64) and bit `k` of the mask hart `base + k`. Pairs come in
/// ascending base order; ids may repeat or come in any order (`ids` is sorted in place). A hart id above 63 therefore needs a call of its own
/// with a non-zero base, not a shifted mask. Allocation-free: the kernel calls it with a lock held.
pub fn for_each_hart_mask(ids: &mut [usize], mut each: impl FnMut(usize, usize)) {
    ids.sort_unstable();
    let mut cur: Option<(usize, usize)> = None; // (mask, base)
    for &id in ids.iter() {
        let base = id & !63usize;
        let bit = 1usize << (id & 63);
        cur = match cur {
            Some((mask, b)) if b == base => Some((mask | bit, b)),
            Some((mask, b)) => {
                each(mask, b);
                Some((bit, base))
            }
            None => Some((bit, base)),
        };
    }
    if let Some((mask, base)) = cur {
        each(mask, base);
    }
}

/// The pairs of [`for_each_hart_mask`] as a list.
pub fn sbi_hart_masks(ids: &[usize]) -> Vec<(usize, usize)> {
    let mut sorted: Vec<usize> = ids.to_vec();
    let mut out = Vec::new();
    for_each_hart_mask(&mut sorted, |mask, base| out.push((mask, base)));
    out
}
