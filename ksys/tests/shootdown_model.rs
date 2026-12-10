//! TLB2 and SMP5 (INVARIANTS.md) for the calls that change a live mapping, on the host (T193, T283): a machine of several harts whose TLBs hold every
//! translation any thread could have walked, and lose one only when the call asks the machine to flush (`Machine::shootdown` for the
//! other harts, `Machine::flush_tlb` for the caller's). After every `process_unmap`, `process_protect` and `vmo_decommit` the model
//! checks that no hart caches a translation the page table no longer has (a page gone, a frame changed, a permission taken away). This
//! is the QEMU test `unmap_while_siblings_touch` without the emulator: there a stale entry shows only if the emulated TLB happens to
//! keep it (QEMU drops entries on its own schedule, T193); here every hart keeps everything, so a missing shootdown always shows.
//! The control `a_machine_that_skips_the_remote_flush_is_caught` runs the same rounds on a machine whose shootdown does nothing (the
//! `fault-skip-shootdown` kernel) and must be caught; the per-call controls skip only the decommit's or only the protect's shootdown
//! (`Machine::skip_shootdown`, as the `fault-decommit-no-shootdown` and `fault-protect-no-shootdown` kernels do).
//!
//! `process_map` with REPLACE (T306) has a model of its own (`replace_rounds`): random replacements over random layouts in a job of the
//! target's own, with refusals set up (the job's region limit and kernel bytes, the machine's commit), all or nothing, the old frames freed
//! only by a replacement that took their VMO whole, and no hart keeping an old translation; its control leaves out the replacement's shootdown.
//!
//! What it does not check: ASIDs and generations (TLB1: `kcore/tests/asid_model.rs`), process teardown (SMP5's second half: the QEMU
//! test `teardown_with_threads_on_other_harts`), and the order inside a call (it compares the state after the call, so a frame freed
//! before its shootdown within one locked section would not show; the kernel's argument for that is the locked region).
use abi::syscall as nr;
use kcore::aspace::{AddressSpace, Vmos};
use kcore::frame::FrameDb;
use kcore::ipc::{self, Quota};
use kcore::job::JobId;
use kcore::pagetable::{PageTable, Translation};
use kcore::usercopy::{copy_from_user, copy_to_user};
use kcore::Mm;
use ksys::{proc_call, Machine, PCtx, ProcState, Process};
use std::collections::BTreeMap;

mod common;
use common::FakeMem;

const R: u64 = 1;
const W: u64 = 2;
const HARTS: usize = 4;
/// The caller runs on hart 0.
const ME: usize = 0;

/// Every hart's TLB: (ASID, page) -> what it caches (the ASID of the process, `asid_of`).
struct Harts {
    tlb: Vec<BTreeMap<(u16, u64), Translation>>,
    /// The negative control: the remote flush does nothing (`fault-skip-shootdown`).
    skip_remote: bool,
    /// The per-call control: the call with this number leaves out its shootdown (`Machine::skip_shootdown`).
    skip_call: Option<usize>,
    shootdowns: u32,
    /// The harts that ran process 2's space in the round (the model's threads of it), and so cache its translations (a hart outside this set caches none).
    ran: Vec<usize>,
    /// The negative control of `ran_on` (OD158 (1)): a hart that runs the space does not put itself in its `ran_on` set before it caches (`note` left out).
    skip_note: bool,
    /// The harts the last shootdown reached.
    last_reached: u64,
    /// The flushes made, by what they named: ranges, whole ASIDs, the whole TLB (T312).
    steps: (u32, u32, u32),
    /// The negative controls of the ranged form (T312): the flush names the wrong pages (the page after each range), or the wrong ASID (one the space does
    /// not hold), or only the first ASID the space held.
    wrong_page: bool,
    wrong_asid: bool,
}

/// The ASID process `pid` runs under in this model.
fn asid_of(pid: u64) -> u16 {
    10 + pid as u16
}

impl Harts {
    fn new(skip_remote: bool) -> Self {
        Harts {
            tlb: (0..HARTS).map(|_| BTreeMap::new()).collect(),
            skip_remote,
            skip_call: None,
            shootdowns: 0,
            ran: (0..HARTS).collect(),
            skip_note: false,
            last_reached: 0,
            steps: (0, 0, 0),
            wrong_page: false,
            wrong_asid: false,
        }
    }
    /// One step of a flush on hart `h`'s TLB.
    fn apply(&mut self, h: usize, step: &kcore::unmapbatch::Step) {
        use kcore::unmapbatch::Step;
        let wrong_page = self.wrong_page;
        let wrong_asid = self.wrong_asid;
        let t = &mut self.tlb[h];
        match *step {
            Step::WholeTlb => t.clear(),
            Step::Asid(a) => {
                t.retain(|&(asid, _), _| asid != a.wrapping_add(u16::from(wrong_asid)))
            }
            Step::Range { asid, range } => {
                let shift = if wrong_page { range.bytes() } else { 0 };
                t.retain(|&(x, va), _| {
                    !(x == asid.wrapping_add(u16::from(wrong_asid))
                        && va >= range.start + shift
                        && va < range.end() + shift)
                })
            }
        }
    }
}

impl Machine for Harts {
    fn shootdown_batch(
        &mut self,
        cell: &klock::aslock::AsCell,
        batch: &kcore::unmapbatch::UnmapBatch,
        remote: bool,
    ) -> usize {
        // (what the kernel's `smp::flush_space` does: nothing for no change; else the harts and the ASIDs, read after the change, and the plan's steps on
        // the harts reached and on the caller; every hart is online in this model)
        if batch.is_empty() {
            return 0;
        }
        self.shootdowns += 1;
        let harts = cell.ran_on().targets_after_change();
        let asids = cell.asids().snapshot_after_change();
        let reached = if remote && !self.skip_remote {
            kcore::ranon::targets(&harts, &kcore::harts::HartSet::full(HARTS), ME)
        } else {
            kcore::harts::HartSet::new(HARTS)
        };
        let mut steps = Vec::new();
        batch.plan(&asids, |s| steps.push(s));
        for s in &steps {
            cell.ran_on().record_step(s);
            match s {
                kcore::unmapbatch::Step::Range { .. } => self.steps.0 += 1,
                kcore::unmapbatch::Step::Asid(_) => self.steps.1 += 1,
                kcore::unmapbatch::Step::WholeTlb => self.steps.2 += 1,
            }
            for h in 0..HARTS {
                if reached.contains(h) || h == ME {
                    self.apply(h, s);
                }
            }
        }
        cell.ran_on().record_fence(&reached);
        self.last_reached = reached.word(0);
        reached.count()
    }
    fn skip_shootdown(&self, call: usize) -> bool {
        self.skip_call == Some(call)
    }
}

struct World {
    objs: kcore::ipc::KOwned,
    procs: ksys::ProcTable,
    mm: Mm<FakeMem>,
    vmos: Vmos,
    jobs: kcore::job::Jobs,
    harts: Harts,
}

fn process(mm: &mut Mm<FakeMem>, kernel: &PageTable, pid: u64) -> Process {
    let mut space = AddressSpace::new(PageTable::new_with_kernel_half(mm, kernel).unwrap());
    space.set_owner_fresh(pid);
    Process {
        live_tids: Default::default(),
        aspace: std::sync::Arc::new(klock::aslock::AsCell::new(pid, space)),
        handles: kcore::fbox::FBox::try_new(klock::htcell::HtCell::standalone(0, 256))
            .ok()
            .expect("a handle table"),
        tag: kcore::asid::AsTag {
            asid: asid_of(pid),
            gen: 1,
        },
        vmos: Vec::new(),
        entry: 0,
        arg: 0,
        exit_code: None,
        teardown_deferred: false,
        teardown_next: None,
        kernel_end: None,
        exc_channel: None,
        start_sp: 0,
        obj: None,
        state: ProcState::Running,
        detached: false,
        killed: None,
        stopped: false,
        job: JobId::ROOT,
        stacks: Default::default(),
        stack_hint: 0,
        libsys: Default::default(),
        clock: 0,
    }
}

/// Process 1 calls; process 2 is the one whose threads, on every hart, touch the pages (the caller holds a MANAGE handle to it).
fn world(skip_remote: bool) -> (World, u64) {
    let mut mm = Mm {
        db: FrameDb::new(3000, 400),
        mem: FakeMem::default(),
    };
    let kernel = PageTable::new(&mut mm).unwrap();
    let mut procs = ksys::ProcTable::new();
    ksys::put_process(&mut procs, 1, process(&mut mm, &kernel, 1));
    ksys::put_process(&mut procs, 2, process(&mut mm, &kernel, 2));
    let mut w = World {
        objs: ksys::host_kobjs(),
        procs,
        mm,
        vmos: Vmos::new(),
        jobs: kcore::job::Jobs::new(),
        harts: Harts::new(skip_remote),
    };
    let p = w.procs.get_mut(&1).unwrap();
    let (h, _) = ipc::process_object_create_in(
        &mut w.objs.cx(),
        p.handles.held_mut(),
        2,
        false,
        &mut Quota::new(&mut w.jobs, kcore::job::Payer::unpoliced(JobId::ROOT)),
    )
    .unwrap();
    (w, h.0)
}

impl World {
    fn vmo(&mut self, pages: u64) -> u64 {
        let id = self
            .vmos
            .create_in(&mut self.jobs, pages, JobId::ROOT)
            .unwrap();
        let p = self.procs.get_mut(&1).unwrap();
        ipc::vmo_object_create_in(
            &mut self.objs.cx(),
            p.handles.held_mut(),
            id,
            &mut Quota::new(&mut self.jobs, kcore::job::Payer::unpoliced(JobId::ROOT)),
        )
        .unwrap()
        .0
    }
    fn call(&mut self, n: usize, a: [u64; 6]) {
        let mut c = PCtx {
            spaces: &mut ksys::Spaces::every(&self.procs).unwrap(),
            objs: self.objs.cx(),
            procs: &mut self.procs,
            me: 1,
            mem: &mut kcore::vmofam::Single::new(&mut self.mm, &mut self.vmos, &mut self.jobs),
            machine: &mut self.harts,
        };
        proc_call(n, a, &mut c)
            .expect("handled")
            .unwrap_or_else(|e| panic!("call {n} {a:x?} failed: {e:?}"));
    }
    /// A thread of process 2 touches page `va` (read, or write when `write`): the page is faulted in as the kernel would.
    fn touch(&mut self, va: u64, write: bool) {
        let t = self.procs.get_mut(&2).unwrap();
        if write {
            copy_to_user(
                t.aspace.held_mut(),
                &mut self.mm,
                &mut self.vmos,
                &mut self.jobs,
                va,
                b"t",
            )
            .unwrap();
        } else {
            copy_from_user(
                t.aspace.held_mut(),
                &mut self.mm,
                &mut self.vmos,
                &mut self.jobs,
                va,
                1,
            )
            .unwrap();
        }
    }
    /// Every hart that runs process 2 (`harts.ran`) installs its space, which puts it in the space's `ran_on` first, then walks its table and caches every
    /// translation in it (the pessimistic TLB: it keeps whatever it ever saw). A hart outside `ran` never runs it and caches nothing.
    fn every_hart_caches_everything(&mut self) {
        // (each round starts from a clean slate, as if every hart had gone offline and come back: flushed, and out of the set. Otherwise the set is sticky
        // and the rounds drift to every hart in it, and the model stops telling a narrow set from a broadcast)
        for h in 0..HARTS {
            self.harts.tlb[h].clear();
            self.procs[&2].aspace.ran_on().forget(h);
        }
        if !self.harts.skip_note {
            for &h in &self.harts.ran {
                self.procs[&2].aspace.ran_on().note(h);
            }
            // (the install notes the tag's ASID in the space's set too, before the walks)
            self.procs[&2].aspace.asids().note(self.procs[&2].tag);
        }
        let mut leaves = Vec::new();
        self.procs[&2]
            .aspace
            .held_ref()
            .table()
            .for_each_leaf(&self.mm, &mut |va, t, _| leaves.push((va, t)));
        for &h in &self.harts.ran {
            for &(va, tr) in &leaves {
                self.harts.tlb[h].insert((asid_of(2), va), tr);
            }
        }
    }
    /// TLB1 and TLB2 after a call: every translation a hart caches is still in the table, to the same frame, with no permission the
    /// table no longer gives. Returns the first stale one.
    fn stale(&self) -> Option<String> {
        let table = self.procs[&2].aspace.held_ref();
        for (h, t) in self.harts.tlb.iter().enumerate() {
            for (&(asid, va), cached) in t {
                assert_eq!(asid, asid_of(2));
                let now = table.table().translate(&self.mm, va);
                let ok = now.is_some_and(|n| {
                    n.pfn == cached.pfn
                        && (n.perms.read || !cached.perms.read)
                        && (n.perms.write || !cached.perms.write)
                        && (n.perms.exec || !cached.perms.exec)
                });
                if !ok {
                    return Some(format!(
                        "hart {h} caches {va:#x} -> {cached:?}, the table has {now:?}"
                    ));
                }
            }
        }
        None
    }
}

const X: u64 = 0x40_0000;

/// The harts that run process 2 in a round: a random nonempty set of the other harts, and the caller's own half the time (`ran_on` is by hart; a hart
/// outside it never walks the space, so it caches none of it, and the shootdown need not reach it).
fn pick_ran(next: &mut impl FnMut(u64) -> u64) -> Vec<usize> {
    let others = 1 + next((1 << (HARTS - 1)) - 1);
    let mut ran: Vec<usize> = (1..HARTS)
        .filter(|h| others & (1 << (h - 1)) != 0)
        .collect();
    if next(2) == 0 {
        ran.insert(0, ME);
    }
    ran
}

/// The seeds each test runs, and the rounds of each seed. Under Miri the file is the same model, smaller (T283): it is deterministic
/// and loops on nothing but its rounds, but a round is about 1.5 ms of the host's debug build (the fake memory's every word is a
/// map lookup, and a fault zeroes a frame word by word) and some 6000 times that under Miri, so the host's 40 seeds of 60 rounds
/// would take Miri most of a day. Three seeds of 12 rounds still run every call kind (each round picks unmap, protect or decommit),
/// and each control must still catch its kernel on every seed: on these seeds within the 12 rounds (the slowest takes 6).
const SEEDS: u64 = if cfg!(miri) { 3 } else { 40 };
const ROUNDS: u32 = if cfg!(miri) { 12 } else { 60 };

/// The rounds of `unmap_while_siblings_touch` and its two siblings (decommit, protect), with a seeded mix of sizes and offsets. Returns
/// how many rounds of each call (unmap, protect, decommit) were checked, or the first stale translation found after a call, with the
/// round and the call.
fn rounds(skip_remote: bool, seed: u64) -> Result<[u32; 3], String> {
    rounds_with(skip_remote, None, seed)
}

fn rounds_with(skip_remote: bool, skip_call: Option<usize>, seed: u64) -> Result<[u32; 3], String> {
    rounds_full(skip_remote, skip_call, false, seed)
}

/// `rounds_with` and, when `skip_note`, harts that cache the space without having put themselves in its `ran_on` first.
fn rounds_full(
    skip_remote: bool,
    skip_call: Option<usize>,
    skip_note: bool,
    seed: u64,
) -> Result<[u32; 3], String> {
    rounds_cfg(
        skip_remote,
        &|h| {
            h.skip_call = skip_call;
            h.skip_note = skip_note;
        },
        seed,
    )
}

/// The rounds with the machine set up by `cfg` (the controls of the ranged form set `wrong_page` and `wrong_asid`).
fn rounds_cfg(skip_remote: bool, cfg: &dyn Fn(&mut Harts), seed: u64) -> Result<[u32; 3], String> {
    let (mut w, ph) = world(skip_remote);
    cfg(&mut w.harts);
    // (mixed, not `seed | 1`: that made seed 2k the same sequence as 2k + 1, so half the seeds repeated the other half)
    let mut rng = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    let mut next = |n: u64| {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        rng % n
    };
    let mut checked = [0u32; 3];
    for round in 1..=ROUNDS {
        let pages = 1 + next(8);
        let v = w.vmo(pages);
        w.call(nr::PROCESS_MAP, [ph, v, X, 0, pages * 4096, R | W]);
        // (each round's VMO stays open, so no frame of an earlier round comes back as this round's: the check compares frames)
        for p in 0..pages {
            if next(3) != 0 {
                w.touch(X + p * 4096, next(2) == 0);
            }
        }
        w.harts.ran = pick_ran(&mut next);
        w.every_hart_caches_everything();
        let kind = next(3);
        let (what, n, a) = match kind {
            // take the whole mapping away
            0 => ("unmap", nr::PROCESS_UNMAP, [ph, X, 0, 0, 0, 0]),
            // take write away from a part of it
            1 => {
                let first = next(pages);
                let len = 1 + next(pages - first);
                (
                    "protect",
                    nr::PROCESS_PROTECT,
                    [ph, X + first * 4096, len * 4096, R, 0, 0],
                )
            }
            // give some of its pages back
            _ => {
                let first = next(pages);
                let len = 1 + next(pages - first);
                (
                    "decommit",
                    nr::VMO_DECOMMIT,
                    [v, first * 4096, len * 4096, 0, 0, 0],
                )
            }
        };
        w.call(n, a);
        checked[kind as usize] += 1;
        if let Some(s) = w.stale() {
            return Err(format!("round {round}, after {what} {a:x?}: {s}"));
        }
        // every hart now drops what it held (the threads were switched out): the next round starts clean, so a stale entry is this round's
        for t in w.harts.tlb.iter_mut() {
            t.clear();
        }
        if what != "unmap" {
            // (a protect of a part split the mapping: the whole span goes)
            w.call(nr::PROCESS_UNMAP, [ph, X, pages * 4096, 0, 0, 0]);
        }
    }
    assert!(w.harts.shootdowns > 0);
    Ok(checked)
}

#[test]
fn no_hart_keeps_a_translation_the_table_lost() {
    let mut seen = [0u32; 3];
    for seed in 1..=SEEDS {
        let checked = rounds(false, seed).unwrap_or_else(|e| panic!("seed {seed}: {e}"));
        assert_eq!(checked.iter().sum::<u32>(), ROUNDS);
        for (k, n) in checked.iter().enumerate() {
            seen[k] += n;
        }
    }
    // (the Miri-sized run is short: it must still have checked every call kind)
    assert!(
        seen.iter().all(|&n| n > 0),
        "rounds of unmap, protect, decommit: {seen:?}"
    );
}

#[test]
fn a_machine_that_skips_the_remote_flush_is_caught() {
    // the model must be able to fail: with the shootdown a no-op (the `fault-skip-shootdown` kernel), every seed finds a stale translation
    for seed in 1..=SEEDS {
        let e = rounds(true, seed)
            .expect_err("a machine without the remote flush keeps stale translations");
        assert!(e.contains("caches"), "{e}");
    }
}

#[test]
fn a_decommit_or_a_protect_without_its_shootdown_is_caught() {
    // the two kernels that leave out one call's shootdown: every seed has rounds of that call, and one of them is caught there
    for (call, what) in [
        (nr::VMO_DECOMMIT, "decommit"),
        (nr::PROCESS_PROTECT, "protect"),
    ] {
        for seed in 1..=SEEDS {
            let e = rounds_with(false, Some(call), seed)
                .expect_err("a call without its shootdown leaves a stale translation");
            assert!(e.contains(&format!("after {what}")), "seed {seed}: {e}");
        }
    }
}

#[test]
fn a_flush_of_the_wrong_pages_or_the_wrong_asid_is_caught() {
    // the controls of the ranged form (T312): a flush that names the page after each range, or an ASID the space does not hold, leaves the translation
    // in the other harts' TLBs; every seed is caught (the ranges are read after the change, from the pages the table lost)
    for seed in 1..=SEEDS {
        let e = rounds_cfg(false, &|h| h.wrong_page = true, seed)
            .expect_err("a flush of the wrong pages keeps a stale translation");
        assert!(e.contains("caches"), "seed {seed}: {e}");
        let e = rounds_cfg(false, &|h| h.wrong_asid = true, seed)
            .expect_err("a flush of the wrong ASID keeps a stale translation");
        assert!(e.contains("caches"), "seed {seed}: {e}");
    }
}

#[test]
fn a_page_is_flushed_by_range_and_a_hundred_pages_in_the_calls_steps() {
    // an unmap of one page is one ranged flush and no whole-ASID or whole-TLB one; one of 100 pages is two (the call clears 64 entries a step and flushes each
    // step before the frames of what went are given back, so a step's batch is never more than 64 pages: the ASID whole is for the changes that name more
    // than 64 pages or 4 ranges, a SNAPSHOT's write-protect of a big VMO or a step over a scatter of pages, `kcore/tests/unmapbatch.rs`)
    let (mut w, ph) = world(false);
    let keep = w.vmo(1); // (a neighbour in the same table: the unmaps below free no table, which would be a flush of the ASID whole)
    w.call(nr::PROCESS_MAP, [ph, keep, X + 0x10_0000, 0, 4096, R]);
    w.harts.ran = vec![1, 2];
    for _ in 0..3 {
        let v = w.vmo(1);
        w.call(nr::PROCESS_MAP, [ph, v, X, 0, 4096, R]);
        w.touch(X, false);
        w.every_hart_caches_everything();
        let before = w.harts.steps;
        w.call(nr::PROCESS_UNMAP, [ph, X, 0, 0, 0, 0]);
        let after = w.harts.steps;
        assert_eq!(
            after,
            (before.0 + 1, before.1, before.2),
            "one ranged flush"
        );
        assert_eq!(w.stale(), None);
    }
    let v = w.vmo(100);
    w.call(nr::PROCESS_MAP, [ph, v, X, 0, 100 * 4096, R]);
    for p in 0..100 {
        w.touch(X + p * 4096, false);
    }
    w.every_hart_caches_everything();
    let before = w.harts.steps;
    w.call(nr::PROCESS_UNMAP, [ph, X, 0, 0, 0, 0]);
    let after = w.harts.steps;
    assert_eq!(
        after,
        (before.0 + 2, before.1, before.2),
        "100 pages: a step of 64 and a step of 36, each by range"
    );
    assert_eq!(
        w.procs[&2].aspace.ran_on().steps().3,
        3 + 100,
        "pages named"
    );
    assert_eq!(w.stale(), None);
}

#[test]
fn a_hart_that_caches_the_space_without_noting_itself_in_ran_on_is_caught() {
    // the negative control of `ran_on` (OD158 (1), TLB2): a hart that ran the space and is not in its set is not flushed, and shows a stale translation. The
    // kernel's `RanOn::note` before the `satp` write is what the model's `every_hart_caches_everything` stands for; with it left out every seed is caught.
    for seed in 1..=SEEDS {
        let e = rounds_full(false, None, true, seed)
            .expect_err("a hart missing from ran_on keeps a stale translation");
        assert!(e.contains("caches"), "seed {seed}: {e}");
    }
}

#[test]
fn an_unmap_reaches_the_harts_that_ran_the_space_and_only_those() {
    // the plain case of the QEMU test, step by step: harts 1 and 2 ran the space and hold the page; hart 3 never ran it. After the unmap neither holds it,
    // and the shootdown reached exactly harts 1 and 2 (not hart 3, which has nothing to drop, and not the caller, which flushes itself)
    let (mut w, ph) = world(false);
    let v = w.vmo(1);
    w.call(nr::PROCESS_MAP, [ph, v, X, 0, 4096, R]);
    w.touch(X, false);
    w.harts.ran = vec![1, 2];
    w.every_hart_caches_everything();
    assert!(w.harts.tlb[1].len() == 1 && w.harts.tlb[2].len() == 1 && w.harts.tlb[3].is_empty());
    assert_eq!(w.procs[&2].aspace.ran_on().peek().word(0), 0b0110);
    w.call(nr::PROCESS_UNMAP, [ph, X, 0, 0, 0, 0]);
    assert_eq!(w.stale(), None);
    assert!(
        w.harts.tlb.iter().all(|t| t.is_empty()),
        "every hart dropped the page"
    );
    assert_eq!(w.harts.last_reached, 0b0110, "the harts the space ran on");
    assert_eq!(
        w.procs[&2].aspace.ran_on().fenced(),
        2 * u64::from(w.harts.shootdowns),
        "two harts fenced by each shootdown, on the space's own account"
    );
}

#[test]
fn a_space_that_ran_on_one_hart_fences_nobody_else() {
    // the one-hart process: the caller's hart is the only one in the set, so nothing is sent
    let (mut w, ph) = world(false);
    let v = w.vmo(1);
    w.call(nr::PROCESS_MAP, [ph, v, X, 0, 4096, R]);
    w.touch(X, false);
    w.harts.ran = vec![ME];
    w.every_hart_caches_everything();
    w.call(nr::PROCESS_UNMAP, [ph, X, 0, 0, 0, 0]);
    assert_eq!(w.stale(), None);
    assert_eq!(w.harts.last_reached, 0);
    assert_eq!(w.procs[&2].aspace.ran_on().fenced(), 0);
}

// ---- T306: `process_map` with REPLACE ----

/// The replacement model's window: 1024 pages from `X`, two leaf tables, so a replacement into one may need a table the mappings so far did not.
const RWIN: u64 = 1024;

impl World {
    /// A VMO of `pages` pages in process 1's handle table: the handle, and the VMO's id.
    fn vmo_with_id(&mut self, pages: u64) -> (u64, u64) {
        let id = self
            .vmos
            .create_in(&mut self.jobs, pages, JobId::ROOT)
            .unwrap();
        let p = self.procs.get_mut(&1).unwrap();
        let h = ipc::vmo_object_create_in(
            &mut self.objs.cx(),
            p.handles.held_mut(),
            id,
            &mut Quota::new(&mut self.jobs, kcore::job::Payer::unpoliced(JobId::ROOT)),
        )
        .unwrap()
        .0;
        (h, id)
    }
    fn try_call(&mut self, n: usize, a: [u64; 6]) -> Result<(), abi::status::Status> {
        let mut c = PCtx {
            spaces: &mut ksys::Spaces::every(&self.procs).unwrap(),
            objs: self.objs.cx(),
            procs: &mut self.procs,
            me: 1,
            mem: &mut kcore::vmofam::Single::new(&mut self.mm, &mut self.vmos, &mut self.jobs),
            machine: &mut self.harts,
        };
        proc_call(n, a, &mut c)
            .expect("handled")
            .map(|_| ())
            .map_err(|e| e.0)
    }
    /// What a thread of process 2 reads at `va` (one byte), or `None` when the access faults (nothing mapped, or no access).
    fn peek(&mut self, va: u64) -> Option<u8> {
        let t = self.procs.get_mut(&2).unwrap();
        copy_from_user(
            t.aspace.held_mut(),
            &mut self.mm,
            &mut self.vmos,
            &mut self.jobs,
            va,
            1,
        )
        .ok()
        .map(|v| v[0])
    }
    fn poke(&mut self, va: u64, b: u8) {
        let t = self.procs.get_mut(&2).unwrap();
        copy_to_user(
            t.aspace.held_mut(),
            &mut self.mm,
            &mut self.vmos,
            &mut self.jobs,
            va,
            &[b],
        )
        .unwrap();
    }
    /// Process 1 closes handle `h`; a VMO whose last reference that was is freed.
    fn close(&mut self, h: u64) {
        let p = self.procs.get_mut(&1).unwrap();
        p.handles
            .held_mut()
            .close(&mut self.objs.cx(), abi::Handle(h))
            .unwrap();
        while let Some(o) = self.objs.cx().take_cleanup() {
            if let ipc::KObj::Vmo(id) = o {
                let _ = self.vmos.release(&mut self.mm, &mut self.jobs, id);
            }
        }
        let n = self.objs.cx().take_notify();
        self.objs.cx().recycle_notify(n);
    }
}

/// The replacement model (T306): `ROUNDS` replacements of a random range over a random layout of mappings in process 2, which is in a job of
/// its own, with a refusal set up in most (the job's region limit at what the space holds, its kernel bytes at what it uses, the machine's
/// commit at what is committed), every hart caching every translation before each. After each: no hart keeps a translation the table lost
/// (TLB2), and either the replacement was made (the range reads the new VMO's zeros, or faults for no access; the rest reads as before; the
/// frames that went are exactly those of the old VMOs the range took whole, whose handles were closed) or it was refused with QUOTA or
/// NO_MEMORY and **nothing** changed (the regions, every byte process 2 reads, the job's usage, the frames). Returns how many were made and
/// how many refused.
fn replace_rounds(skip_call: Option<usize>, seed: u64) -> Result<[u32; 2], String> {
    use abi::status::Status as S;
    let (mut w, ph) = world(false);
    w.harts.skip_call = skip_call;
    let j = w
        .jobs
        .create(JobId::ROOT, kcore::job::Limits::UNLIMITED)
        .unwrap();
    {
        let p = w.procs.get_mut(&2).unwrap();
        p.job = j;
        p.aspace.held_mut().set_meter(j);
    }
    let commit = w.jobs.commit_limit();
    let mut rng = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    let mut next = |n: u64| {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        rng % n
    };
    let mut seen = [0u32; 2];
    for round in 1..=ROUNDS {
        // the layout: up to three mappings at random places, each of a VMO of its own, most pages written with a mark of the page
        let mut shown: Vec<Option<u8>> = vec![None; RWIN as usize];
        let mut old = Vec::new();
        for i in 0..1 + next(3) {
            let pages = 1 + next(12);
            // (the first, half the time, ends where the second leaf table begins: a range with an edge in it may need that table, and a
            // refusal of the table comes at the end, after the split at the edge, which the abort must merge back)
            let at = if i == 0 && next(2) == 0 {
                RWIN / 2 - pages
            } else {
                next(RWIN - pages)
            };
            if shown[at as usize..(at + pages) as usize]
                .iter()
                .any(Option::is_some)
            {
                continue;
            }
            let (v, id) = w.vmo_with_id(pages);
            w.call(
                nr::PROCESS_MAP,
                [ph, v, X + at * 4096, 0, pages * 4096, R | W],
            );
            for p in at..at + pages {
                let mark = (p % 250) as u8 + 1;
                if next(4) != 0 {
                    w.poke(X + p * 4096, mark);
                    shown[p as usize] = Some(mark);
                } else {
                    shown[p as usize] = Some(0);
                }
            }
            // (the handle goes: the region holds the VMO's last reference, so a replacement that takes it whole frees its frames)
            w.close(v);
            old.push((id, at, pages));
        }
        // the range: over one of the mappings (whole, or with an edge inside it), or anywhere
        let n = 1 + next(16);
        let s = if next(3) != 0 {
            let (_, at, pages) = old[next(old.len() as u64) as usize];
            let from = at.saturating_sub(next(3));
            if next(2) == 0 {
                from.min(RWIN - n)
            } else {
                (at + next(pages)).min(RWIN - n)
            }
        } else {
            next(RWIN - n)
        };
        let perms = [0, R, R | W][next(3) as usize];
        let (nv, _) = w.vmo_with_id(n);
        let refusal = next(4);
        let count = w.procs[&2].aspace.held_ref().region_count() as u64;
        let used = w.jobs.usage(j).unwrap();
        match refusal {
            1 => w.jobs.set_region_limit(j, count).unwrap(),
            2 => {
                let mut l = kcore::job::Limits::UNLIMITED;
                l.kernel_bytes = used.get(kcore::job::Resource::KernelBytes).max(1);
                w.jobs.set_limits(j, l).unwrap();
            }
            3 => {
                let c = w.jobs.committed();
                w.jobs.set_commit_limit(c);
            }
            _ => {}
        }
        let regions = w.procs[&2].aspace.held_ref().regions_info();
        let (free, held) = (w.mm.db.free_count(), w.vmos.frames_held());
        let tables = w.procs[&2].aspace.held_ref().table_pages();
        let freed: u64 = old
            .iter()
            .filter(|&&(_, at, pages)| at >= s && at + pages <= s + n)
            .map(|&(id, _, _)| w.vmos.committed_pages(id).unwrap())
            .sum();
        w.harts.ran = pick_ran(&mut next);
        w.every_hart_caches_everything();
        let a = [
            ph,
            nv,
            X + s * 4096,
            0,
            n * 4096,
            perms | abi::map_flags::REPLACE,
        ];
        let r = w.try_call(nr::PROCESS_MAP, a);
        let what = format!(
            "round {round}, replace [{s}, {}) {perms} (refusal {refusal})",
            s + n
        );
        // (the refusal goes before anything is looked at)
        w.jobs
            .set_region_limit(j, abi::limits::MAX_REGIONS as u64)
            .unwrap();
        w.jobs.set_limits(j, kcore::job::Limits::UNLIMITED).unwrap();
        w.jobs.set_commit_limit(commit);
        if let Some(st) = w.stale() {
            return Err(format!("{what}: {st}"));
        }
        for t in w.harts.tlb.iter_mut() {
            t.clear();
        }
        match r {
            Ok(()) => {
                seen[0] += 1;
                for p in s..s + n {
                    shown[p as usize] = if perms == 0 { None } else { Some(0) };
                }
                let gone = held - w.vmos.frames_held();
                if gone != freed {
                    return Err(format!(
                        "{what}: {gone} frames of VMOs went, the old mappings it took whole held {freed}"
                    ));
                }
                let built = w.procs[&2].aspace.held_ref().table_pages() - tables;
                if free as u64 + freed - built != w.mm.db.free_count() as u64 {
                    return Err(format!(
                        "{what}: the free frames went from {free} to {}, with {freed} given back and {built} tables built",
                        w.mm.db.free_count()
                    ));
                }
            }
            Err(st) => {
                seen[1] += 1;
                if refusal == 0 || !matches!(st, S::Quota | S::NoMemory) {
                    return Err(format!("{what}: refused with {st:?}"));
                }
                if w.procs[&2].aspace.held_ref().regions_info() != regions
                    || w.mm.db.free_count() != free
                    || w.vmos.frames_held() != held
                    || w.procs[&2].aspace.held_ref().table_pages() != tables
                    || w.jobs.usage(j).unwrap() != used
                {
                    return Err(format!(
                        "{what}: refused with {st:?}, and something changed"
                    ));
                }
            }
        }
        // (the pages of the layout and of the range, and two either side of it: the rest of the window is neither mapped nor in question,
        // and a read of each of its thousand pages would make the Miri run a slow one)
        let near = s.saturating_sub(2)..(s + n + 2).min(RWIN);
        for p in (0..RWIN).filter(|&p| {
            near.contains(&p)
                || old
                    .iter()
                    .any(|&(_, at, pages)| (at..at + pages).contains(&p))
        }) {
            let got = w.peek(X + p * 4096);
            if got != shown[p as usize] {
                return Err(format!(
                    "{what}: page {p} reads {got:?}, the model says {:?}",
                    shown[p as usize]
                ));
            }
        }
        // everything goes for the next round
        w.call(nr::PROCESS_UNMAP, [ph, X, RWIN * 4096, 0, 0, 0]);
        w.close(nv);
    }
    Ok(seen)
}

#[test]
fn a_replace_is_all_or_nothing_and_no_hart_keeps_an_old_translation() {
    let mut seen = [0u32; 2];
    for seed in 1..=SEEDS {
        let s = replace_rounds(None, seed).unwrap_or_else(|e| panic!("seed {seed}: {e}"));
        seen[0] += s[0];
        seen[1] += s[1];
    }
    assert!(
        seen.iter().all(|&n| n > 0),
        "replacements made and refused: {seen:?}"
    );
}

#[test]
fn a_replace_without_its_shootdown_is_caught() {
    // the kernel that leaves out the replacement's shootdown (`Machine::skip_shootdown` for PROCESS_MAP): some seed keeps an old translation
    let caught = (1..=SEEDS)
        .filter(|&seed| {
            replace_rounds(Some(nr::PROCESS_MAP), seed).is_err_and(|e| e.contains("caches"))
        })
        .count();
    assert!(
        caught > 0,
        "no seed caught a replacement without its shootdown"
    );
}
