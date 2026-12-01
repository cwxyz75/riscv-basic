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
    use kcore::ranon::{targets, RanOn};
    use std::collections::BTreeMap;

    const HARTS: usize = 4;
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
        mask: Option<u64>,
        step: u8,
    }

    /// A machine of harts that keep every translation they ever walked until a flush (the pessimistic TLB, L18: no flush at a switch), address spaces
    /// with a page table and a `RanOn` each, and a shootdown that goes to the harts of the mask only.
    struct Machine {
        tlb: Vec<BTreeMap<(usize, u64), u64>>,
        table: Vec<BTreeMap<u64, u64>>,
        ran: Vec<RanOn>,
        online: u64,
        next_frame: u64,
        fault: Fault,
        installing: Vec<Option<Install>>,
        unmapping: Option<Unmap>,
    }

    impl Machine {
        fn new(fault: Fault) -> Machine {
            Machine {
                tlb: vec![BTreeMap::new(); HARTS],
                table: vec![BTreeMap::new(); SPACES],
                ran: (0..SPACES).map(|_| RanOn::new()).collect(),
                online: (1 << HARTS) - 1,
                next_frame: 100,
                fault,
                installing: (0..HARTS).map(|_| None).collect(),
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
        fn read_mask(&self, s: usize, me: usize) -> u64 {
            let ran = if self.fault == Fault::ReadMaskThenClear {
                self.ran[s].peek()
            } else {
                self.ran[s].targets_after_change()
            };
            let mut harts = targets(ran, self.online, me);
            if self.fault == Fault::DropOne && harts != 0 {
                harts &= harts - 1;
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
                u.mask.unwrap_or(0)
            } else {
                self.read_mask(u.space, u.me)
            };
            self.ran[u.space].record_fence(harts);
            for (h, t) in self.tlb.iter_mut().enumerate() {
                if harts & (1 << h) != 0 || h == u.me {
                    t.clear();
                }
            }
            // (the frame is freed here)
            for (h, t) in self.tlb.iter().enumerate() {
                if let Some(f) = t.get(&(u.space, u.page)) {
                    return Some(format!(
                        "hart {h} still maps frame {f} (page {} of space {}, freed was {}), ran_on {:#b}",
                        u.page,
                        u.space,
                        u.frame,
                        self.ran[u.space].peek()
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
            self.online &= !(1 << h);
        }
        /// Hart `h` comes back with an empty TLB.
        fn online(&mut self, h: usize) {
            self.tlb[h].clear();
            self.online |= 1 << h;
        }
    }

    fn rounds(fault: Fault, seed: u64) -> Result<u32, String> {
        let mut rng = Lcg(seed);
        let mut m = Machine::new(fault);
        let mut checked = 0;
        for step in 0..900 {
            let h = (rng.next() as usize) % HARTS;
            let s = (rng.next() as usize) % SPACES;
            let page = rng.next() % PAGES;
            match rng.next() % 10 {
                0 | 1 => m.map(s, page),
                2..=4 => {
                    if m.online & (1 << h) != 0 {
                        let s = m.installing[h].as_ref().map_or(s, |i| i.space);
                        m.install_step(h, s)
                    }
                }
                5 => {
                    if m.online & (1 << h) != 0 && m.installing[h].is_none() {
                        m.switch_away(h, s)
                    }
                }
                6..=8 => {
                    if m.unmapping.is_some() {
                        if let Some(e) = m.unmap_step() {
                            return Err(format!("seed {seed} step {step}: {e}"));
                        }
                        checked += 1;
                    } else if m.online & (1 << h) != 0 && m.table[s].contains_key(&page) {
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
                    if m.online & (1 << h) != 0 {
                        let busy = m.unmapping.as_ref().is_some_and(|u| u.me == h);
                        if m.online.count_ones() > 1 && !busy {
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
            checked += rounds(Fault::Right, seed).unwrap_or_else(|e| panic!("{e}"));
        }
        assert!(checked > 1000, "the model unmapped {checked} pages");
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
                    rounds(fault, seed).is_err_and(|e| {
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
        let mut m = Machine::new(Fault::Right);
        m.map(0, 1);
        m.install_step(2, 0);
        m.install_step(2, 0);
        m.install_step(3, 0);
        m.install_step(3, 0);
        assert_eq!(m.ran[0].peek(), 0b1100);
        m.offline(2);
        assert_eq!(m.ran[0].peek(), 0b1000, "hart 2 left the set");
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
        assert_eq!(m.ran[0].last_reached(), 0b1000);
        // (back online it is empty, and not in the set until it runs the space again)
        m.online(2);
        assert_eq!(m.ran[0].peek(), 0b1000);
        m.map(0, 2);
        m.install_step(2, 0);
        m.install_step(2, 0);
        assert_eq!(m.ran[0].peek(), 0b1100);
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
        assert_eq!(m.ran[0].last_reached(), 0b1100);
    }

    #[test]
    fn the_targets_are_the_set_less_the_offline_and_the_caller() {
        assert_eq!(targets(0b1111, 0b1111, 0), 0b1110);
        assert_eq!(targets(0b1111, 0b0111, 0), 0b0110);
        assert_eq!(targets(0b0001, 0b1111, 0), 0, "a space that ran only here");
        assert_eq!(targets(0b0100, 0b1111, 3), 0b0100);
        assert_eq!(targets(u64::MAX, u64::MAX, 63), u64::MAX >> 1);
    }
}
