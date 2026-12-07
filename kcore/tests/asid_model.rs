//! L18: the ASID allocator across generation changes against TLB1 per generation, as a model of what the harts cache.
//!
//! The model is a TLB per hart: a set of (asid, owner) pairs, filled when an address space runs on the hart and emptied by a flush. The
//! rule the allocator and `HartGen` must keep: a hart never has two different owners cached under one ASID, because a hart that is about to
//! install a tag of a newer generation flushes first. Also: ASIDs are unique among current tags, never 0, not reused within a generation.
use kcore::asid::{AsTag, Asids, HartGen};
use std::collections::{BTreeMap, BTreeSet};

struct Lcg(u64);
impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.0 >> 33
    }
}

#[test]
fn asids_are_unique_in_a_generation_never_zero_and_a_new_generation_starts_afresh() {
    for bits in [1u32, 2, 3, 5, 16] {
        let mut a = Asids::new(bits);
        let per_gen = (1u64 << bits) - 1;
        let mut seen = BTreeSet::new();
        let g0 = a.generation();
        for i in 0..per_gen {
            let t = a.alloc();
            assert_eq!(t.gen, g0, "bits {bits}, alloc {i}");
            assert_ne!(t.asid, 0, "0 is the kernel's");
            assert!(seen.insert(t.asid), "no ASID twice in a generation");
        }
        let t = a.alloc();
        assert_eq!(t.gen, g0 + 1, "the space is used up: a new generation");
        assert_eq!(t.asid, 1, "and starts afresh");
    }
}

#[test]
fn a_stale_tag_is_refreshed_and_the_kernels_never_is() {
    let mut a = Asids::new(2); // 3 ASIDs per generation
    let mut t = a.alloc();
    assert!(!a.refresh(&mut t), "a current tag stays");
    for _ in 0..3 {
        a.alloc();
    }
    assert!(!a.is_current(t));
    let old = t;
    assert!(a.refresh(&mut t));
    assert!(a.is_current(t) && t != old);
    let mut k = AsTag::KERNEL;
    for _ in 0..10 {
        a.alloc();
    }
    assert!(!a.refresh(&mut k), "the kernel's space is never stale");
}

/// OSP7: the lock-free return installs a tag on a hart that has not run the space only when the set's current entry is that tag (`is_current`), so
/// that the locked return's `note` of it would change nothing; a new ASID, or the same ASID in another generation, is not current.
#[test]
fn a_set_names_its_current_tag_and_only_that() {
    let s = kcore::asid::AsidSet::new();
    let a = AsTag { asid: 5, gen: 2 };
    assert!(!s.is_current(a), "an empty set has no current tag");
    s.note(a);
    assert!(s.is_current(a));
    assert!(
        !s.is_current(AsTag { asid: 5, gen: 3 }),
        "the same ASID in another generation"
    );
    assert!(!s.is_current(AsTag { asid: 6, gen: 2 }), "another ASID");
    let b = AsTag { asid: 7, gen: 3 };
    s.note(b);
    assert!(
        s.is_current(b) && !s.is_current(a),
        "a note moves the current entry"
    );
}

#[test]
fn a_hart_never_caches_two_owners_under_one_asid_when_it_flushes_before_a_newer_generation() {
    for seed in 1..=40u64 {
        let mut rng = Lcg(seed);
        let bits = 1 + (rng.next() % 3) as u32; // 1 to 3 bits: generations turn over fast
        let mut a = Asids::new(bits);
        let harts = 3usize;
        let mut hg: Vec<HartGen> = (0..harts).map(|_| HartGen::new()).collect();
        // what each hart has cached: asid -> owner
        let mut tlb: Vec<BTreeMap<u16, u32>> = vec![BTreeMap::new(); harts];
        let mut spaces: Vec<(u32, AsTag)> = vec![];
        let mut next_owner = 1u32;
        for _ in 0..3000 {
            match rng.next() % 4 {
                0 => {
                    // a process is made
                    spaces.push((next_owner, a.alloc()));
                    next_owner += 1;
                }
                1 if !spaces.is_empty() => {
                    // a process ends
                    let i = (rng.next() as usize) % spaces.len();
                    spaces.swap_remove(i);
                }
                _ if !spaces.is_empty() => {
                    // an address space runs on a hart: the kernel's switch path
                    let h = (rng.next() as usize) % harts;
                    let i = (rng.next() as usize) % spaces.len();
                    let (owner, tag) = &mut spaces[i];
                    a.refresh(tag);
                    if hg[h].needs_flush(tag.gen) {
                        tlb[h].clear();
                        hg[h].flushed(tag.gen);
                    }
                    // the space fills the hart's TLB under its ASID: nobody else may be there
                    let had = tlb[h].insert(tag.asid, *owner);
                    assert!(
                        had.is_none_or(|o| o == *owner),
                        "seed {seed}: hart {h} cached owner {had:?} and owner {owner} under ASID {}",
                        tag.asid
                    );
                }
                _ => {}
            }
        }
    }
}

#[test]
fn without_the_flush_two_owners_do_share_an_asid_so_the_flush_is_what_the_rule_needs() {
    // the negative control of the model: a hart that never flushes at a generation change caches two owners under one ASID
    let mut a = Asids::new(1); // one ASID per generation
    let mut tlb: BTreeMap<u16, u32> = BTreeMap::new();
    let first = a.alloc();
    tlb.insert(first.asid, 1);
    let second = a.alloc(); // a new generation, the same ASID
    assert_eq!(first.asid, second.asid);
    assert_ne!(first.gen, second.gen);
    assert!(
        tlb.insert(second.asid, 2).is_some(),
        "stale entry of owner 1 under owner 2's ASID"
    );
}

// ---- OD158 (1), TLB2: `ran_on`, the masked shootdown ----

mod ran_on {
    use super::Lcg;
    use kcore::harts::HartSet;
    use kcore::ranon::{targets, RanOn};
    use std::collections::BTreeMap;

    const SPACES: usize = 3;
    const PAGES: u64 = 4;

    /// What is wrong with the machine (the mutations the model must catch; `Right` is the kernel's protocol).
    #[derive(Clone, Copy, PartialEq, Debug)]
    enum Fault {
        Right,
        /// A hart runs a space without putting itself in its `ran_on`.
        SkipNote,
        /// The hart's walk comes before it notes itself (the bit set after the `satp` write).
        WalkThenNote,
        /// The bit is cleared when the hart switches away from the space, though its entries stay cached (L18).
        ClearAtSwitchAway,
        /// The unmapper reads the set before it clears the entry.
        ReadMaskThenClear,
        /// The shootdown leaves the lowest hart of the mask out.
        DropOne,
    }

    /// An install in two steps (the note and the walk, in the order the fault says), so that an unmap can fall between them.
    struct Install {
        space: usize,
        step: u8,
    }

    /// An unmap in two steps (the clear and the mask read, in the order the fault says), so that an install can fall between them.
    struct Unmap {
        me: usize,
        space: usize,
        page: u64,
        frame: u64,
        mask: Option<HartSet>,
        step: u8,
    }

    /// A machine of harts that keep every translation they ever walked until a flush (the pessimistic TLB, L18: no flush at a switch), address spaces
    /// with a page table and a `RanOn` each, and a shootdown that goes to the harts of the mask only.
    struct Machine {
        tlb: Vec<BTreeMap<(usize, u64), u64>>,
        table: Vec<BTreeMap<u64, u64>>,
        harts: usize,
        ran: Vec<RanOn>,
        online: HartSet,
        next_frame: u64,
        fault: Fault,
        installing: Vec<Option<Install>>,
        unmapping: Option<Unmap>,
    }

    impl Machine {
        fn new(fault: Fault, harts: usize) -> Machine {
            Machine {
                harts,
                tlb: vec![BTreeMap::new(); harts],
                table: vec![BTreeMap::new(); SPACES],
                ran: (0..SPACES).map(|_| RanOn::new(harts)).collect(),
                online: HartSet::full(harts),
                next_frame: 100,
                fault,
                installing: (0..harts).map(|_| None).collect(),
                unmapping: None,
            }
        }
        fn walk(&mut self, h: usize, s: usize) {
            for (&page, &frame) in &self.table[s] {
                self.tlb[h].insert((s, page), frame);
            }
        }
        fn note(&mut self, h: usize, s: usize) {
            if self.fault != Fault::SkipNote {
                self.ran[s].note(h);
            }
        }
        /// One step of hart `h` installing space `s` (the kernel: note, then the walks the `satp` write lets it make).
        fn install_step(&mut self, h: usize, s: usize) {
            let step = self.installing[h].as_ref().map_or(0, |i| i.step);
            let walk_first = self.fault == Fault::WalkThenNote;
            match (step, walk_first) {
                (0, false) => self.note(h, s),
                (0, true) => self.walk(h, s),
                (_, false) => self.walk(h, s),
                (_, true) => self.note(h, s),
            }
            self.installing[h] = if step == 0 {
                Some(Install { space: s, step: 1 })
            } else {
                None
            };
        }
        /// Hart `h` switches away from the space it installed (its entries stay cached under the ASID).
        fn switch_away(&mut self, h: usize, s: usize) {
            if self.fault == Fault::ClearAtSwitchAway {
                self.ran[s].forget(h);
            }
        }
        fn map(&mut self, s: usize, page: u64) {
            self.next_frame += 1;
            self.table[s].insert(page, self.next_frame);
        }
        fn read_mask(&self, s: usize, me: usize) -> HartSet {
            let ran = if self.fault == Fault::ReadMaskThenClear {
                self.ran[s].peek()
            } else {
                self.ran[s].targets_after_change()
            };
            let mut harts = targets(&ran, &self.online, me);
            if self.fault == Fault::DropOne {
                if let Some(first) = harts.first() {
                    harts.remove(first);
                }
            }
            harts
        }
        /// One step of hart `me` taking page `page` of space `s` away: the clear and the read of the set (the other way round under `ReadMaskThenClear`),
        /// then the flush of the harts read, and only then may the frame go: no hart may still translate it. Returns the first stale translation.
        fn unmap_step(&mut self) -> Option<String> {
            let u = self.unmapping.take()?;
            let read_first = self.fault == Fault::ReadMaskThenClear;
            if u.step == 0 {
                let mut u = u;
                if read_first {
                    u.mask = Some(self.read_mask(u.space, u.me));
                } else {
                    self.table[u.space].remove(&u.page);
                }
                u.step = 1;
                self.unmapping = Some(u);
                return None;
            }
            let harts = if read_first {
                self.table[u.space].remove(&u.page);
                u.mask.unwrap_or_else(|| HartSet::new(self.harts))
            } else {
                self.read_mask(u.space, u.me)
            };
            self.ran[u.space].record_fence(&harts);
            for (h, t) in self.tlb.iter_mut().enumerate() {
                if harts.contains(h) || h == u.me {
                    t.clear();
                }
            }
            // (the frame is freed here)
            for (h, t) in self.tlb.iter().enumerate() {
                if let Some(f) = t.get(&(u.space, u.page)) {
                    return Some(format!(
                        "hart {h} still maps frame {f} (page {} of space {}, freed was {}), ran_on {:?}",
                        u.page,
                        u.space,
                        u.frame,
                        self.ran[u.space].peek().iter().collect::<Vec<_>>()
                    ));
                }
            }
            None
        }
        /// Hart `h` goes offline: it flushes, leaves every space's `ran_on`, and is not asked any more.
        fn offline(&mut self, h: usize) {
            self.tlb[h].clear();
            self.installing[h] = None;
            for r in &self.ran {
                r.forget(h);
            }
            self.online.remove(h);
        }
        /// Hart `h` comes back with an empty TLB.
        fn online(&mut self, h: usize) {
            self.tlb[h].clear();
            self.online.insert(h);
        }
    }

    fn rounds(fault: Fault, seed: u64, harts: usize) -> Result<u32, String> {
        let mut rng = Lcg(seed);
        let mut m = Machine::new(fault, harts);
        let mut checked = 0;
        for step in 0..900 {
            let h = (rng.next() as usize) % harts;
            let s = (rng.next() as usize) % SPACES;
            let page = rng.next() % PAGES;
            match rng.next() % 10 {
                0 | 1 => m.map(s, page),
                2..=4 => {
                    if m.online.contains(h) {
                        let s = m.installing[h].as_ref().map_or(s, |i| i.space);
                        m.install_step(h, s)
                    }
                }
                5 => {
                    if m.online.contains(h) && m.installing[h].is_none() {
                        m.switch_away(h, s)
                    }
                }
                6..=8 => {
                    if m.unmapping.is_some() {
                        if let Some(e) = m.unmap_step() {
                            return Err(format!("seed {seed} step {step}: {e}"));
                        }
                        checked += 1;
                    } else if m.online.contains(h) && m.table[s].contains_key(&page) {
                        let frame = m.table[s][&page];
                        m.unmapping = Some(Unmap {
                            me: h,
                            space: s,
                            page,
                            frame,
                            mask: None,
                            step: 0,
                        });
                        if let Some(e) = m.unmap_step() {
                            return Err(format!("seed {seed} step {step}: {e}"));
                        }
                    }
                }
                _ => {
                    // a hart goes offline (never the last, and not the one in the middle of an unmap) or comes back
                    if m.online.contains(h) {
                        let busy = m.unmapping.as_ref().is_some_and(|u| u.me == h);
                        if m.online.count() > 1 && !busy {
                            m.offline(h);
                        }
                    } else {
                        m.online(h);
                    }
                }
            }
        }
        Ok(checked)
    }

    #[test]
    fn a_shootdown_to_the_harts_that_ran_the_space_leaves_no_stale_translation() {
        let mut checked = 0;
        for seed in 1..=80 {
            checked += rounds(Fault::Right, seed, 4).unwrap_or_else(|e| panic!("{e}"));
        }
        assert!(checked > 1000, "the model unmapped {checked} pages");
        // (KSC5, OD279: the same machine with a set that spans two words: 65 harts, and 130 with three)
        for harts in [65usize, 130] {
            let mut checked = 0;
            for seed in 1..=40 {
                checked += rounds(Fault::Right, seed, harts).unwrap_or_else(|e| panic!("{e}"));
            }
            assert!(
                checked > 100,
                "the model unmapped {checked} pages at {harts} harts"
            );
        }
    }

    #[test]
    fn every_way_to_get_the_protocol_wrong_shows_a_stale_translation() {
        // the mutations: the bit missing (never set, set after the walk, cleared at a switch away), the mask read before the entry is cleared, and a
        // shootdown that misses a hart of the mask. Each is caught on a good many seeds (a quarter at least), and the kernel's own order on none.
        for fault in [
            Fault::SkipNote,
            Fault::WalkThenNote,
            Fault::ClearAtSwitchAway,
            Fault::ReadMaskThenClear,
            Fault::DropOne,
        ] {
            let caught = (1..=80)
                .filter(|&seed| {
                    rounds(fault, seed, 4).is_err_and(|e| {
                        assert!(e.contains("still maps"), "{fault:?}: {e}");
                        true
                    })
                })
                .count();
            assert!(caught >= 20, "{fault:?} was caught on {caught} of 80 seeds");
        }
    }

    #[test]
    fn a_hart_that_went_offline_is_out_of_every_set_and_comes_back_clean() {
        let mut m = Machine::new(Fault::Right, 4);
        m.map(0, 1);
        m.install_step(2, 0);
        m.install_step(2, 0);
        m.install_step(3, 0);
        m.install_step(3, 0);
        assert_eq!(m.ran[0].peek(), HartSet::of(4, [2, 3]));
        m.offline(2);
        assert_eq!(m.ran[0].peek(), HartSet::of(4, [3]), "hart 2 left the set");
        assert!(m.tlb[2].is_empty());
        // (a shootdown while hart 2 is out reaches hart 3 only; hart 2 is not online and has nothing)
        m.unmapping = Some(Unmap {
            me: 0,
            space: 0,
            page: 1,
            frame: 0,
            mask: None,
            step: 0,
        });
        assert_eq!(m.unmap_step(), None);
        assert_eq!(m.unmap_step(), None);
        assert_eq!(m.ran[0].last_reached(), HartSet::of(4, [3]));
        // (back online it is empty, and not in the set until it runs the space again)
        m.online(2);
        assert_eq!(m.ran[0].peek(), HartSet::of(4, [3]));
        m.map(0, 2);
        m.install_step(2, 0);
        m.install_step(2, 0);
        assert_eq!(m.ran[0].peek(), HartSet::of(4, [2, 3]));
        m.unmapping = Some(Unmap {
            me: 0,
            space: 0,
            page: 2,
            frame: 0,
            mask: None,
            step: 0,
        });
        assert_eq!(m.unmap_step(), None);
        assert_eq!(m.unmap_step(), None);
        assert_eq!(m.ran[0].last_reached(), HartSet::of(4, [2, 3]));
    }

    #[test]
    fn the_targets_are_the_set_less_the_offline_and_the_caller() {
        let set = |harts: usize, of: &[usize]| HartSet::of(harts, of.iter().copied());
        let t = |ran: &HartSet, on: &HartSet, me| targets(ran, on, me).iter().collect::<Vec<_>>();
        let all4 = HartSet::full(4);
        assert_eq!(t(&all4, &all4, 0), [1, 2, 3]);
        assert_eq!(t(&all4, &set(4, &[0, 1, 2]), 0), [1, 2]);
        assert!(
            t(&set(4, &[0]), &all4, 0).is_empty(),
            "a space that ran only here"
        );
        assert_eq!(t(&set(4, &[2]), &all4, 3), [2]);
        // two words and more: the last hart of the first word, the first of the second, the last of the third
        let all130 = HartSet::full(130);
        assert_eq!(t(&all130, &all130, 63).len(), 129);
        assert_eq!(t(&set(130, &[63, 64, 129]), &all130, 64), [63, 129]);
        assert_eq!(
            t(&set(130, &[63, 64, 129]), &set(130, &[64, 129]), 0),
            [64, 129]
        );
    }
}

// ---- T312: the ranged and per-ASID flush, with generations and a refresh that leaves a hart under the old ASID ----

mod ranged {
    use super::Lcg;
    use kcore::asid::{AsTag, AsidSet, AsidSnapshot, Asids, HartGen};
    use kcore::harts::HartSet;
    use kcore::ranon::{targets, RanOn};
    use kcore::unmapbatch::{Change, Step, UnmapBatch, BATCH_PAGES, PAGE};
    use std::collections::BTreeMap;

    const HARTS: usize = 3;
    const SPACES: usize = 3;
    const PAGES: u64 = 90;
    const BASE: u64 = 0x4000_0000;

    /// What is wrong with the machine (`Right` is the kernel's protocol).
    #[derive(Clone, Copy, PartialEq, Debug)]
    enum Fault {
        Right,
        /// The flush names only the space's current ASID: a hart that runs on under the ASID a refresh replaced keeps its translations (T205 item 3).
        OnlyCurrentAsid,
        /// The frames are given back before the flush is made (TLB2).
        FreeBeforeFlush,
        /// A batch of more than 64 pages is flushed as ranges (the first 64 pages) instead of as the whole ASID.
        BigBatchAsRanges,
        /// The old ASIDs are forgotten at once, not when every hart that ran the space has flushed since.
        PruneAtOnce,
        /// The quiet return path installs on any hart, also one the space has not run on (the review of T312).
        QuietAnywhere,
    }

    /// An unmap in three steps (clear and note the pages; read the harts and the ASIDs; flush and free), so that installs and walks fall between them.
    struct Unmap {
        me: usize,
        space: usize,
        pages: Vec<u64>,
        frames: Vec<u64>,
        batch: UnmapBatch,
        read: Option<(HartSet, AsidSnapshot)>,
        step: u8,
    }

    struct Machine {
        asids: Asids,
        hg: Vec<HartGen>,
        tag: Vec<AsTag>,
        set: Vec<AsidSet>,
        ran: Vec<RanOn>,
        table: Vec<BTreeMap<u64, u64>>,
        /// What each hart caches: (ASID, page) -> (the space that walked it, the frame).
        tlb: Vec<BTreeMap<(u16, u64), (usize, u64)>>,
        /// What each hart is running: the space and the tag it installed (it walks under that tag until it installs again, whatever the space's tag is now).
        running: Vec<Option<(usize, AsTag)>>,
        next_frame: u64,
        fault: Fault,
        unmapping: Option<Unmap>,
        ranged: u64,
        whole_asid: u64,
    }

    impl Machine {
        fn new(fault: Fault, bits: u32) -> Machine {
            let mut asids = Asids::new(bits);
            let tag: Vec<AsTag> = (0..SPACES).map(|_| asids.alloc()).collect();
            Machine {
                asids,
                hg: (0..HARTS).map(|_| HartGen::new()).collect(),
                tag,
                set: (0..SPACES).map(|_| AsidSet::new()).collect(),
                ran: (0..SPACES).map(|_| RanOn::new(HARTS)).collect(),
                table: vec![BTreeMap::new(); SPACES],
                tlb: vec![BTreeMap::new(); HARTS],
                running: vec![None; HARTS],
                next_frame: 1000,
                fault,
                unmapping: None,
                ranged: 0,
                whole_asid: 0,
            }
        }

        /// Hart `h` installs space `s` (`install_token_of`): a stale tag is refreshed, the tag's ASID and the hart are noted before the walks, the hart flushes
        /// everything if the generation turned, and the old ASIDs that no hart can hold any more are dropped.
        fn install(&mut self, h: usize, s: usize) {
            self.asids.refresh(&mut self.tag[s]);
            let tag = self.tag[s];
            self.set[s].note(tag);
            self.ran[s].note(h);
            if self.hg[h].needs_flush(tag.gen) {
                self.tlb[h].clear();
                self.hg[h].flushed(tag.gen);
            }
            if self.set[s].has_old() {
                let ran = self.ran[s].peek();
                let hg = &self.hg;
                let all = self.fault == Fault::PruneAtOnce;
                self.set[s]
                    .prune(|gen| all || (0..HARTS).all(|i| !ran.contains(i) || hg[i].seen() > gen));
            }
            self.running[h] = Some((s, tag));
        }

        /// The first half of the quiet return path (`activate_current_quiet`): the generation check, and the rule that the hart is already in the space's
        /// `ran_on` (a first run on a hart takes the full path). True: go on to `quiet_finish`.
        fn quiet_check(&self, h: usize, s: usize, bound: AsTag) -> bool {
            bound.gen == self.asids.generation()
                && (self.fault == Fault::QuietAnywhere || self.ran[s].contains(h))
        }

        /// The second half: note the hart and install the thread's bound tag, as it was (no refresh, no set note).
        fn quiet_finish(&mut self, h: usize, s: usize, bound: AsTag) {
            self.ran[s].note(h);
            if self.hg[h].needs_flush(bound.gen) {
                self.tlb[h].clear();
                self.hg[h].flushed(bound.gen);
            }
            self.running[h] = Some((s, bound));
        }

        /// Hart `h` walks the table of the space it runs and caches every translation under the tag it installed.
        fn walk(&mut self, h: usize) {
            if let Some((s, tag)) = self.running[h] {
                for (&page, &frame) in &self.table[s] {
                    self.tlb[h].insert((tag.asid, page), (s, frame));
                }
            }
        }

        fn map(&mut self, s: usize, page: u64) {
            self.next_frame += 1;
            self.table[s].insert(page, self.next_frame);
        }

        /// Another process takes an ASID: the generation turns now and then.
        fn churn(&mut self) {
            self.asids.alloc();
        }

        fn begin_unmap(&mut self, me: usize, space: usize, pages: Vec<u64>) {
            self.unmapping = Some(Unmap {
                me,
                space,
                pages,
                frames: vec![],
                batch: UnmapBatch::new(),
                read: None,
                step: 0,
            });
        }

        fn flush(&mut self, u: &Unmap) {
            let (harts, snap) = u.read.clone().expect("read before the flush");
            let reached = targets(&harts, &HartSet::full(HARTS), u.me);
            let mut batch = u.batch.clone();
            if self.fault == Fault::BigBatchAsRanges && batch.is_whole() {
                batch = UnmapBatch::new();
                for &p in u.pages.iter().take(BATCH_PAGES as usize) {
                    batch.note_page(BASE + p * PAGE, Change::Removal);
                }
            }
            let mut snap = snap;
            if self.fault == Fault::OnlyCurrentAsid {
                // (the ASID the space holds now, the one a refresh made, not the ones before)
                snap = AsidSnapshot::of(&[self.tag[u.space].asid]);
            }
            let mut steps = vec![];
            batch.plan(&snap, |s| steps.push(s));
            for s in steps {
                match s {
                    Step::Range { .. } => self.ranged += 1,
                    Step::Asid(_) => self.whole_asid += 1,
                    Step::WholeTlb => {}
                }
                #[allow(clippy::needless_range_loop)]
                // (the hart index is the bit in `reached` too)
                for h in 0..HARTS {
                    if !reached.contains(h) && h != u.me {
                        continue;
                    }
                    match s {
                        Step::WholeTlb => self.tlb[h].clear(),
                        Step::Asid(a) => self.tlb[h].retain(|&(x, _), _| x != a),
                        Step::Range { asid, range } => self.tlb[h].retain(|&(x, p), _| {
                            let va = BASE + p * PAGE;
                            !(x == asid && va >= range.start && va < range.end())
                        }),
                    }
                }
            }
        }

        /// The first stale translation of a frame that is being given back.
        fn stale(&self, u: &Unmap) -> Option<String> {
            for (h, t) in self.tlb.iter().enumerate() {
                for (&(asid, page), &(s, frame)) in t {
                    if s == u.space && u.pages.contains(&page) && u.frames.contains(&frame) {
                        return Some(format!(
                            "hart {h} still maps frame {frame} (page {page} of space {s}, under ASID {asid}), the space's tag is {:?}, its set {:?}",
                            self.tag[u.space],
                            self.set[u.space].peek()
                        ));
                    }
                }
            }
            None
        }

        /// One step of the unmap in progress. `Some(error)` is a stale translation of a freed frame.
        fn unmap_step(&mut self) -> Option<String> {
            let mut u = self.unmapping.take()?;
            match u.step {
                0 => {
                    // the clear: the table loses the pages, the batch names them
                    for &p in &u.pages {
                        if let Some(f) = self.table[u.space].remove(&p) {
                            u.frames.push(f);
                            u.batch.note_page(BASE + p * PAGE, Change::Removal);
                        }
                    }
                    u.step = 1;
                    self.unmapping = Some(u);
                    None
                }
                1 => {
                    // the harts, then the ASIDs, read after the change
                    u.read = Some((
                        self.ran[u.space].targets_after_change(),
                        self.set[u.space].snapshot_after_change(),
                    ));
                    u.step = 2;
                    self.unmapping = Some(u);
                    None
                }
                _ => {
                    if u.batch.is_empty() {
                        return None;
                    }
                    if self.fault == Fault::FreeBeforeFlush {
                        // (the frames go first: the check at the free finds the translations the flush has not yet dropped)
                        let e = self.stale(&u);
                        self.flush(&u);
                        return e;
                    }
                    self.flush(&u);
                    // (the frames are given back here)
                    self.stale(&u)
                }
            }
        }
    }

    fn rounds(fault: Fault, seed: u64) -> Result<(u64, u64, u64), String> {
        let mut rng = Lcg(seed);
        let bits = 2 + (rng.next() % 2) as u32; // 3 or 7 ASIDs a generation: the generation turns often
        let mut m = Machine::new(fault, bits);
        let mut checked = 0u64;
        for step in 0..1500 {
            let h = (rng.next() as usize) % HARTS;
            let s = (rng.next() as usize) % SPACES;
            match rng.next() % 12 {
                0 | 1 => {
                    for _ in 0..(1 + rng.next() % 12) {
                        let page = rng.next() % PAGES;
                        m.map(s, page);
                    }
                }
                2..=4 => m.install(h, s),
                5..=6 => m.walk(h),
                7 => m.churn(),
                8..=10 => {
                    if m.unmapping.is_some() {
                        if let Some(e) = m.unmap_step() {
                            return Err(format!("seed {seed} step {step}: {e}"));
                        }
                        checked += 1;
                    } else {
                        // a batch of one page, a few, a run of 64, 65 or 80 pages, or a scatter
                        let first = rng.next() % 8;
                        let pages: Vec<u64> = match rng.next() % 6 {
                            0 => vec![rng.next() % PAGES],
                            1 => (first..first + 2 + rng.next() % 6).collect(),
                            2 => (first..first + 64).collect(),
                            3 => (first..first + 65).collect(),
                            4 => (0..PAGES)
                                .filter(|_| rng.next().is_multiple_of(2))
                                .take(30)
                                .collect(),
                            _ => (first..first + 80).collect(),
                        };
                        m.begin_unmap(h, s, pages);
                        if let Some(e) = m.unmap_step() {
                            return Err(format!("seed {seed} step {step}: {e}"));
                        }
                    }
                }
                _ => {}
            }
        }
        Ok((checked, m.ranged, m.whole_asid))
    }

    #[test]
    fn a_ranged_flush_by_every_asid_the_space_held_leaves_no_stale_translation() {
        let (mut checked, mut ranged, mut whole) = (0, 0, 0);
        for seed in 1..=120 {
            let (c, r, w) = rounds(Fault::Right, seed).unwrap_or_else(|e| panic!("{e}"));
            checked += c;
            ranged += r;
            whole += w;
        }
        assert!(checked > 2000, "the model unmapped {checked} times");
        assert!(
            ranged > 0 && whole > 0,
            "both forms ran: {ranged} ranges, {whole} whole ASIDs"
        );
    }

    #[test]
    fn every_way_to_flush_too_little_shows_a_stale_translation() {
        // the mutations the ticket lists: only the current ASID after a refresh, the frames freed before the flush, a 65-page batch counted as ranges; and
        // the old ASIDs forgotten too early. Each is caught on a good many seeds, the kernel's own order on none.
        for fault in [
            Fault::OnlyCurrentAsid,
            Fault::FreeBeforeFlush,
            Fault::BigBatchAsRanges,
            Fault::PruneAtOnce,
        ] {
            let caught = (1..=120)
                .filter(|&seed| {
                    rounds(fault, seed).is_err_and(|e| {
                        assert!(e.contains("still maps"), "{fault:?}: {e}");
                        true
                    })
                })
                .count();
            assert!(
                caught >= 12,
                "{fault:?} was caught on {caught} of 120 seeds"
            );
        }
    }

    #[test]
    fn a_hart_that_runs_on_under_the_old_asid_is_flushed_by_it() {
        // the plain case: hart 1 installs space 0 (ASID a, generation 1) and caches a page; the generation turns; hart 2 installs space 0, which takes a
        // fresh tag; hart 1 walks on under the old ASID and caches the page again. An unmap by hart 0 must flush the old ASID on hart 1 too.
        let mut m = Machine::new(Fault::Right, 2);
        m.map(0, 5);
        m.install(1, 0);
        let old = m.tag[0];
        m.walk(1);
        for _ in 0..2 {
            m.churn();
        }
        m.install(2, 0);
        assert_ne!(
            m.tag[0].asid, old.asid,
            "the tag was refreshed, to another ASID"
        );
        assert!(m.set[0].peek().asids().contains(&old.asid));
        m.walk(1); // (hart 1 still runs under the old tag)
        assert!(m.tlb[1].contains_key(&(old.asid, 5)));
        m.install(0, 0);
        m.begin_unmap(0, 0, vec![5]);
        for _ in 0..3 {
            assert_eq!(m.unmap_step(), None);
        }
        assert!(
            m.tlb.iter().all(|t| t.keys().all(|&(_, p)| p != 5)),
            "no hart keeps the page, under either ASID"
        );
        // the old ASID is still in the set while hart 1 has not flushed since its generation, and is dropped when it has
        assert!(m.set[0].has_old());
        m.install(1, 0);
        m.install(2, 0);
        m.install(0, 0);
        assert!(
            !m.set[0].has_old(),
            "every hart that ran the space has flushed since"
        );
        assert_eq!(m.set[0].peek().asids(), &[m.tag[0].asid]);
    }

    /// A thread bound under tag `a` of space 0 wakes on hart 2, which has not run the space, and passes the quiet path's generation check; before it
    /// installs, the generation turns and hart 1, the only hart that ran the space, refreshes it and prunes `a`. Then hart 2 walks and an unmap runs.
    fn quiet_race(fault: Fault) -> Result<(), String> {
        let mut m = Machine::new(fault, 2);
        m.map(0, 5);
        m.install(1, 0);
        let bound = m.tag[0];
        let go_quiet = m.quiet_check(2, 0, bound);
        for _ in 0..2 {
            m.churn();
        }
        m.install(1, 0);
        if go_quiet {
            m.quiet_finish(2, 0, bound);
        } else {
            m.install(2, 0);
        }
        m.walk(2);
        m.install(0, 0);
        m.begin_unmap(0, 0, vec![5]);
        for _ in 0..3 {
            if let Some(e) = m.unmap_step() {
                return Err(e);
            }
        }
        Ok(())
    }

    #[test]
    fn the_quiet_return_path_only_installs_on_a_hart_the_space_has_run_on() {
        assert_eq!(quiet_race(Fault::Right), Ok(()));
        // the control: a quiet install on a hart the space has not run on runs under an ASID the flush no longer names
        assert!(
            quiet_race(Fault::QuietAnywhere).is_err(),
            "the quiet path anywhere leaves a stale translation"
        );
    }

    #[test]
    fn one_page_is_one_ranged_flush_and_a_big_batch_is_the_asid_whole() {
        let mut m = Machine::new(Fault::Right, 16);
        for p in 0..100 {
            m.map(0, p);
        }
        m.install(0, 0);
        m.install(1, 0);
        m.walk(1);
        m.begin_unmap(0, 0, vec![3]);
        for _ in 0..3 {
            assert_eq!(m.unmap_step(), None);
        }
        assert_eq!((m.ranged, m.whole_asid), (1, 0));
        m.begin_unmap(0, 0, (10..10 + 65).collect());
        for _ in 0..3 {
            assert_eq!(m.unmap_step(), None);
        }
        assert_eq!((m.ranged, m.whole_asid), (1, 1), "65 pages: the ASID whole");
        m.begin_unmap(0, 0, (80..80 + 20).collect());
        for _ in 0..3 {
            assert_eq!(m.unmap_step(), None);
        }
        assert_eq!((m.ranged, m.whole_asid), (2, 1), "20 pages: a range");
    }
}
