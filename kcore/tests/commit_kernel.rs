//! T255 (OD216; KERNEL-V1-SPEC 4.7, the amendment of 2026-11-30 (3)), T271 PR B (OD223, OD225): the machine's commit with the kernel's own
//! charge. The kernel heap pays for every frame it takes before it takes it (`kcore::heapacct`): with a unit of **headroom** (`Own::Heap`
//! charged ahead, at a safe point or by the allocation itself when it may enter the ledger's gate), or, for an allocation that must not fail (class N)
//! with neither, from the **class-N reserve** the leaf allocator keeps below its floor, outside the commit; a class-R allocation with neither
//! is refused. Jobs commit pages that a later touch takes a frame for. A random sequence of commits, touches, releases, heap takes of both
//! classes (one frame, as a slab's refill, or a run), heap frees, safe points (repaying the reserve, topping the headroom up, crediting what is
//! above the high mark) and the kernel's own uncharged use of the rest of the reserve (its tables), over a leaf allocator of `FRAMES` frames
//! whose commit limit leaves the kernel's reserve out. After every step: what is committed never passes the limit; the heap is charged exactly
//! its frames and headroom less what it drew from the reserve (J6 L7); every page committed and not yet touched, every unit of headroom and
//! the unused parts of the reserve have a free frame waiting (L4 as an identity, not a report); and **no touch of committed memory, no paid
//! heap take and no class-N take within the reserve ever finds the leaf refusing** (its floor is the reserve less what was drawn).
//!
//! OD228: a VMO's index leaves are **promised** when it is made (the commit is charged for their heap frames, `Jobs::charge_heap_grant`, and the
//! grant becomes the heap's promised headroom at the section's end), and built later by a touch with no charge of its own. The sequences make
//! and forsake promises and build promised leaves; **every promised build is paid from its promise** (never refused, never from the reserve
//! or another take's headroom), at any fullness of the commit.
//!
//! Four mutations must each break one of those within the same sequences: a heap take that skips its charge, a class-R take below the floor
//! (an unpaid class-R take served from the reserve as if it were class N), a promise made without its grant, and a promised build paid as an
//! ordinary class-R take.
use kcore::heapacct::{HeapAccount, Paid};
use kcore::job::{JobError, JobId, Jobs, Own, Resource};
use kcore::palloc::{Class, Palloc};

mod common;
use common::{Rng, SEEDS};

const FRAMES: usize = 600;
/// The reserve's part for the kernel's tables (uncharged, class R).
const TABLES: u64 = 30;
/// The class-N reserve: the leaf's floor.
const CLASS_N: u64 = 24;
const RESERVE: u64 = TABLES + CLASS_N;
const LIMIT: u64 = FRAMES as u64 - RESERVE;
/// The headroom marks (`heap::HEADROOM_TARGET`, `HEADROOM_HIGH`), small so the sequences meet them.
const TARGET: u64 = 16;
const HIGH: u64 = 48;
const STEPS: usize = 5000;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mutation {
    None,
    /// The heap takes its frames without the charge.
    SkipCharge,
    /// A class-R heap take with no headroom and no commit takes the reserve, as class N would.
    ClassRBelowFloor,
    /// A VMO's index is promised without the grant (the commit is not charged for the heap's frames of its leaves).
    SkipGrant,
    /// A promised build pays as an ordinary class-R take (`pay`, not `pay_promised`).
    BuildAsOrdinary,
}

struct World {
    leaf: Palloc,
    jobs: Jobs,
    acct: HeapAccount,
    /// pages committed and not yet touched
    unbacked: u64,
    /// frames backing touched pages
    touched: Vec<u64>,
    /// the heap's frames (slabs' and runs' alike)
    heap: Vec<u64>,
    /// the kernel's own uncharged frames (its tables): at most their part of the reserve
    tables: Vec<u64>,
    /// the oracle's own count of the class-N takes the reserve serves (a take is within it while this stays at most `CLASS_N`)
    class_n_out: u64,
    /// leaves promised and not yet built (OD228), in frames
    promises: u64,
    m: Mutation,
}

impl World {
    fn new(m: Mutation) -> World {
        let jobs = Jobs::new();
        jobs.set_commit_limit(LIMIT);
        let mut leaf = Palloc::new(0, FRAMES);
        leaf.set_floor(CLASS_N as usize);
        World {
            leaf,
            jobs,
            acct: HeapAccount::new(),
            unbacked: 0,
            touched: vec![],
            heap: vec![],
            tables: vec![],
            class_n_out: 0,
            promises: 0,
            m,
        }
    }

    fn set_floor(&mut self) {
        self.leaf.set_floor(self.acct.floor(CLASS_N) as usize);
    }

    /// A heap take of `n` frames of `class` (`heap::large_alloc`, or a slab's refill for one): charge the shortfall first when the take may
    /// enter the ledger's gate, then pay (headroom, or the reserve for class N), then take the frames; a class-R take with no payment takes nothing.
    fn heap_take(&mut self, n: u64, class: Class, may_charge: bool) -> Result<(), String> {
        let short = self.acct.shortfall(n);
        if may_charge && short > 0 {
            if self.m == Mutation::SkipCharge {
                self.acct.top_up(short);
            } else {
                match self.jobs.charge_own(Own::Heap, short) {
                    Ok(()) => self.acct.top_up(short),
                    Err(JobError::NoCommit) => {}
                    Err(e) => return Err(format!("{e:?}")),
                }
            }
        }
        let pay_as = if self.m == Mutation::ClassRBelowFloor {
            Class::N
        } else {
            class
        };
        let Some(paid) = self.acct.pay(n, pay_as) else {
            return Ok(()); // (class R with nothing to pay with: refused, nothing taken)
        };
        if paid == Paid::Reserve && class == Class::N {
            if self.class_n_out + n > CLASS_N {
                // (more than the reserve holds: the model does not ask that of the kernel)
                self.acct.unpay(n, paid);
                return Ok(());
            }
            self.class_n_out += n;
        }
        self.set_floor();
        for _ in 0..n {
            let leaf_class = if paid == Paid::Reserve {
                Class::N
            } else {
                class
            };
            let f = self.leaf.alloc(0, leaf_class).ok_or_else(|| {
                format!("a paid heap take ({paid:?}, {:?}) found no frame", class)
            })?;
            self.heap.push(f);
        }
        Ok(())
    }

    /// The heap gives `n` frames back (an empty slab, a freed run).
    fn heap_give(&mut self, n: u64) {
        let n = n.min(self.heap.len() as u64);
        for _ in 0..n {
            let f = self.heap.pop().unwrap();
            self.leaf.free(f, 0);
        }
        self.acct.give_back(n);
        self.class_n_out = self.class_n_out.saturating_sub(n);
        self.set_floor();
    }

    /// `heap::rebalance_headroom`: what was drawn from the reserve is charged as far as the commit allows, the headroom topped up to its target
    /// or what is above the high mark credited.
    fn safe_point(&mut self) {
        let skip = self.m == Mutation::SkipCharge;
        let drawn = self.acct.drawn();
        if drawn > 0 {
            let paid = if skip {
                drawn
            } else {
                self.jobs.charge_own_upto(Own::Heap, drawn)
            };
            self.acct.repay(paid);
            self.class_n_out = self.class_n_out.saturating_sub(paid);
        }
        let h = self.acct.headroom();
        if h < TARGET {
            let got = if skip {
                TARGET - h
            } else {
                self.jobs.charge_own_upto(Own::Heap, TARGET - h)
            };
            self.acct.top_up(got);
        } else if h > HIGH {
            let over = self.acct.surplus(TARGET);
            // (the mutation charged nothing for its top-ups, so it credits only what was charged: the grants of promises given back)
            let over = if skip {
                over.min(self.jobs.own(Own::Heap))
            } else {
                over
            };
            self.jobs.credit_own(Own::Heap, over);
        }
        self.set_floor();
    }

    /// The end of a section (`heap::at_section_end`): the grant the section charged is the heap's, and the promised part is what is promised now.
    fn section_end(&mut self) {
        let g = self.jobs.take_heap_grant();
        self.acct.grant(g);
        self.acct.set_promised(self.promises);
        self.set_floor();
    }

    /// A VMO is made with `n` frames of index promised (`aspace::charge_whole`): its grant charged, or the VMO refused.
    fn promise(&mut self, n: u64) {
        if self.m != Mutation::SkipGrant && self.jobs.charge_heap_grant(n).is_err() {
            return;
        }
        self.promises += n;
        self.section_end();
    }

    /// A touch builds a promised leaf (one frame, inside the ledger's gate): it must be paid from the promise.
    fn build(&mut self) -> Result<(), String> {
        if self.promises == 0 {
            return Ok(());
        }
        let paid = if self.m == Mutation::BuildAsOrdinary {
            self.acct
                .pay(1, Class::R)
                .ok_or("a promised build was refused")?
        } else {
            self.acct.pay_promised(1)
        };
        if paid != Paid::Promised(1) && self.m != Mutation::BuildAsOrdinary {
            return Err(format!(
                "a promised build was not paid from its promise: {paid:?}"
            ));
        }
        let leaf_class = if paid == Paid::Reserve {
            self.class_n_out += 1;
            Class::N
        } else {
            Class::R
        };
        self.set_floor();
        let f = self
            .leaf
            .alloc(0, leaf_class)
            .ok_or("a promised build found no frame")?;
        self.heap.push(f);
        self.promises -= 1;
        self.section_end();
        Ok(())
    }

    /// VMOs whose leaves were promised and not built go: the promise is ordinary headroom again.
    fn forsake(&mut self, n: u64) {
        self.promises -= n.min(self.promises);
        self.section_end();
    }

    /// The end of every sequence: a promise made with the heap's ordinary headroom gone and the commit then filled with touched pages, and
    /// every promised leaf built. Every promise must still be paid from itself (the random steps alone may never empty the ordinary headroom
    /// while a promise is outstanding).
    fn finale(&mut self) -> Result<(), String> {
        self.release(u64::MAX);
        let h = self.heap.len() as u64;
        self.heap_give(h);
        self.safe_point();
        let ordinary = self.acct.ordinary();
        if ordinary > 0 {
            self.heap_take(ordinary, Class::R, false)?;
        }
        self.promise(8);
        self.commit(LIMIT.saturating_sub(self.jobs.committed()));
        while self.unbacked > 0 {
            self.touch()?;
        }
        while self.promises > 0 {
            self.build()?;
        }
        Ok(())
    }

    fn commit(&mut self, n: u64) {
        if self.jobs.charge(JobId::ROOT, Resource::Pages, n).is_ok() {
            self.unbacked += n;
        }
    }

    fn touch(&mut self) -> Result<(), String> {
        if self.unbacked == 0 {
            return Ok(());
        }
        let f = self
            .leaf
            .alloc(0, Class::R)
            .ok_or("a touch of committed memory found no frame")?;
        self.touched.push(f);
        self.unbacked -= 1;
        Ok(())
    }

    fn release(&mut self, n: u64) {
        for _ in 0..n {
            if let Some(f) = self.touched.pop() {
                self.leaf.free(f, 0);
            } else if self.unbacked > 0 {
                self.unbacked -= 1;
            } else {
                return;
            }
            self.jobs.credit(JobId::ROOT, Resource::Pages, 1);
        }
    }

    /// The kernel's tables: outside the commit, class R, from their part of the reserve, never more than it.
    fn table(&mut self) -> Result<(), String> {
        if (self.tables.len() as u64) < TABLES {
            let f = self
                .leaf
                .alloc(0, Class::R)
                .ok_or("the reserve has no frame for the kernel's table")?;
            self.tables.push(f);
        }
        Ok(())
    }

    fn check(&self) -> Result<(), String> {
        let committed = self.jobs.committed();
        if committed > LIMIT {
            return Err(format!("committed {committed} past the limit {LIMIT}"));
        }
        // (the mutations are to be caught by what they break, not by this bookkeeping)
        if self.m == Mutation::None
            && self.jobs.own(Own::Heap) != self.acct.charge_for(self.heap.len() as u64)
        {
            return Err(format!(
                "L7: the heap holds {} frames with {} headroom and {} drawn, and is charged {}",
                self.heap.len(),
                self.acct.headroom(),
                self.acct.drawn(),
                self.jobs.own(Own::Heap)
            ));
        }
        // L4: every committed page not yet backed and every unit of headroom has a free frame, and so do the reserve's unused parts
        let free = self.leaf.free_count() as u64;
        let tables_left = TABLES - self.tables.len() as u64;
        let class_n_left = CLASS_N.saturating_sub(self.class_n_out);
        if self.unbacked + self.acct.headroom() + tables_left + class_n_left > free {
            return Err(format!(
                "L4: {} pages committed and untouched, {} headroom, {tables_left} and {class_n_left} of the reserve unused, {free} frames free",
                self.unbacked,
                self.acct.headroom()
            ));
        }
        Ok(())
    }
}

/// One random run; the first step whose property fails, if any.
fn run(seed: u64, m: Mutation) -> Result<(), String> {
    let mut w = World::new(m);
    let mut rng = Rng(seed);
    for step in 0..STEPS {
        let n = 1 + rng.below(40);
        let r = match rng.below(13) {
            0 | 1 => {
                w.commit(n);
                Ok(())
            }
            2 | 3 => (0..n).try_for_each(|_| w.touch()),
            4 => {
                w.release(n);
                Ok(())
            }
            // a slab's refill (one frame) or a run (up to 16), class R, with or without the right to enter the ledger's gate
            5 => w.heap_take(1, Class::R, rng.chance(50)),
            6 => w.heap_take(1 << rng.below(5), Class::R, rng.chance(50)),
            // class N: from under a scheduler lock (no entry of the ledger's gate) or inside `nofail` (the ledger's gate may be entered)
            7 => w.heap_take(1 << rng.below(3), Class::N, rng.chance(30)),
            8 => {
                w.heap_give(n.min(16));
                Ok(())
            }
            9 => {
                w.safe_point();
                Ok(())
            }
            // OD228: a VMO made with its index promised, touches that build promised leaves, VMOs that go with leaves unbuilt
            10 => match rng.below(3) {
                0 => {
                    w.promise(1 + rng.below(8));
                    Ok(())
                }
                1 => (0..n.min(8)).try_for_each(|_| w.build()),
                _ => {
                    w.forsake(rng.below(6));
                    Ok(())
                }
            },
            _ => w.table(),
        };
        r.and_then(|()| w.check())
            .map_err(|e| format!("seed {seed} step {step}: {e}"))?;
    }
    w.finale()
        .and_then(|()| w.check())
        .map_err(|e| format!("seed {seed} finale: {e}"))?;
    // everything given back: nothing is charged, every frame but the tables is free
    w.forsake(u64::MAX);
    w.release(u64::MAX);
    let h = w.heap.len() as u64;
    w.heap_give(h);
    let over = w.acct.surplus(0);
    if m == Mutation::None {
        w.jobs.credit_own(Own::Heap, over);
        assert_eq!(w.jobs.committed(), 0, "seed {seed}");
        assert_eq!(w.acct.drawn(), 0, "seed {seed}");
    }
    assert_eq!(w.leaf.free_count(), FRAMES - w.tables.len(), "seed {seed}");
    Ok(())
}

#[test]
fn heap_takes_and_commits_never_promise_the_same_frame() {
    let mut drew = 0;
    for seed in 1..=SEEDS {
        run(seed, Mutation::None).unwrap();
        drew += 1;
    }
    assert_eq!(drew, SEEDS);
}

/// Class N really does reach the reserve in these sequences (else the floor would be untested): a machine whose commit is full meets a
/// class-N take with no headroom.
#[test]
fn class_n_draws_from_the_reserve_when_the_commit_is_full() {
    let mut w = World::new(Mutation::None);
    w.commit(LIMIT);
    for _ in 0..LIMIT {
        w.touch().unwrap();
    }
    w.heap_take(4, Class::R, true).unwrap();
    assert!(
        w.heap.is_empty(),
        "class R is refused with no headroom and no commit"
    );
    w.heap_take(4, Class::N, true).unwrap();
    assert_eq!((w.heap.len(), w.acct.drawn()), (4, 4), "class N draws");
    assert_eq!(
        w.leaf.floor() as u64,
        CLASS_N - 4,
        "and the floor falls with it"
    );
    w.check().unwrap();
    w.release(1);
    w.safe_point();
    assert_eq!(
        w.acct.drawn(),
        3,
        "a safe point charges what the commit has room for"
    );
    w.check().unwrap();
    w.heap_give(4);
    assert_eq!(w.acct.drawn(), 0, "a free pays the reserve back first");
    assert_eq!(w.acct.headroom(), 1);
    w.check().unwrap();
}

/// The mutation: a heap take that skips its charge. The same sequences must catch it by what it breaks (a touch of committed memory finds no
/// frame, or L4 does not hold), not by the heap's own bookkeeping.
#[test]
fn a_heap_take_that_skips_its_charge_is_caught() {
    let caught = (1..=SEEDS)
        .filter(|&s| run(s, Mutation::SkipCharge).is_err())
        .count() as u64;
    assert_eq!(caught, SEEDS, "every seed catches the uncharged take");
}

/// The mutation: a class-R take below the floor. The same sequences must catch it (a touch finds no frame, a class-N take within the reserve
/// finds none, or L4 does not hold).
#[test]
fn a_class_r_take_below_the_floor_is_caught() {
    let caught = (1..=SEEDS)
        .filter(|&s| run(s, Mutation::ClassRBelowFloor).is_err())
        .count() as u64;
    assert_eq!(
        caught, SEEDS,
        "every seed catches class R in the reserve: {caught}"
    );
}

/// OD228: a machine whose commit is full still builds every leaf a VMO was promised, from the promise, with no draw on the reserve.
#[test]
fn a_promised_build_on_a_full_commit_is_paid_from_its_promise() {
    let mut w = World::new(Mutation::None);
    w.promise(6);
    assert_eq!(w.acct.promised(), 6);
    w.commit(LIMIT - 6);
    for _ in 0..LIMIT - 6 {
        w.touch().unwrap();
    }
    assert_eq!(w.jobs.committed(), LIMIT, "the commit is full");
    w.heap_take(1, Class::R, true).unwrap();
    assert!(
        w.heap.is_empty(),
        "an ordinary take does not reach the promise"
    );
    for _ in 0..6 {
        w.build().unwrap();
    }
    assert_eq!((w.heap.len(), w.acct.drawn()), (6, 0));
    w.check().unwrap();
    w.promise(1);
    assert_eq!(
        w.promises, 0,
        "no room for another promise: the VMO is refused"
    );
}

/// The mutation: a promise without its grant. The same sequences must catch it (a promised build that has to draw the reserve, a touch that
/// finds no frame, or L4 broken).
#[test]
fn a_promise_without_its_grant_is_caught() {
    let caught = (1..=SEEDS)
        .filter(|&s| run(s, Mutation::SkipGrant).is_err())
        .count() as u64;
    assert_eq!(
        caught, SEEDS,
        "every seed catches the ungranted promise: {caught}"
    );
}

/// The mutation: a promised build paid as an ordinary class-R take. The same sequences must catch it (the build is refused on a full commit).
#[test]
fn a_promised_build_paid_as_an_ordinary_take_is_caught() {
    let caught = (1..=SEEDS)
        .filter(|&s| run(s, Mutation::BuildAsOrdinary).is_err())
        .count() as u64;
    assert_eq!(
        caught, SEEDS,
        "every seed catches the ordinary build: {caught}"
    );
}
