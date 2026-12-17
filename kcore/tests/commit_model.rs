//! T297 (OD187, OD192): the commit ledger against random calls. Memory is charged when it is committed, by the call that commits it, and no touch
//! of memory that was charged for fails for want of a frame. Random creates (ordinary and RESERVE), commits, writes, children (SNAPSHOT and PRIVATE),
//! decommits, resizes, pager supplies and closes, in two jobs with page limits under a machine commit limit smaller than their sum. After every call:
//! the machine's committed pages never pass its commit limit, a job's never pass its limit, the jobs' usage is exactly what the VMOs are charged, and
//! the frames held never pass the pages charged. Every few calls (and at the end) every page that is charged for is written, and **none of those
//! writes may be refused**: a refusal is at a call (QUOTA or NO_MEMORY), never at a touch. At the end everything is closed and nothing is left.
mod common;
use common::{FakeMem, Rng, SEEDS};
use kcore::aspace::{ChildMode, VmoError, Vmos};
use kcore::frame::FrameDb;
use kcore::job::{JobId, Jobs, Limits, Own, Resource};
use kcore::Mm;

const PAGE: u64 = 4096;
const LIMIT: u64 = 260;
const JOB_PAGES: [u64; 2] = [150, 200];

#[derive(Clone)]
struct Member {
    id: u64,
    job: usize,
    /// charged for what is committed (RESERVE, or a pager's): only committed pages may be touched
    tracked: bool,
}

struct World {
    mm: Mm<FakeMem>,
    vmos: Vmos,
    jobs: Jobs,
    job_ids: [JobId; 2],
    members: Vec<Member>,
    frames: usize,
    refused: [u64; 2],
}

impl World {
    fn new() -> World {
        let frames = LIMIT as usize + 12; // (a few over the limit: the kernel's own reserve)
        let jobs = Jobs::new();
        jobs.set_commit_limit(LIMIT);
        let job_ids = [0, 1].map(|i| {
            jobs.create(
                JobId::ROOT,
                Limits {
                    pages: JOB_PAGES[i],
                    ..Limits::UNLIMITED
                },
            )
            .unwrap()
        });
        World {
            mm: Mm {
                db: FrameDb::new(3000, frames),
                mem: FakeMem::default(),
            },
            vmos: Vmos::new(),
            jobs,
            job_ids,
            members: Vec::new(),
            frames,
            refused: [0, 0],
        }
    }

    /// The kernel heap's safe point (OD228): the grants the calls charged for their promised index leaves are the heap's, and what it does not
    /// need (here: all of it, the model builds leaves on the host heap) is credited back to the commit.
    /// Every call ends with its thread's copy syncs, as in the kernel: a store holds the frames merges kept only until the last of them (the model
    /// maps nothing, so a walk has nothing to visit).
    fn sync_copies(&mut self) {
        while self.vmos.copy_sync_begin(0).is_some() {
            while self.vmos.copy_sync_end(&mut self.mm) {}
        }
    }

    fn heap_safe_point(&mut self) {
        let g = self.jobs.take_heap_grant();
        self.jobs.credit_own(Own::Heap, g);
    }

    fn usage(&self, j: usize) -> u64 {
        self.jobs
            .usage(self.job_ids[j])
            .unwrap()
            .get(Resource::Pages)
    }

    /// A refusal at a call is QUOTA or NO_MEMORY, nothing else.
    fn refusal(&mut self, e: VmoError) {
        match e {
            VmoError::Quota => self.refused[0] += 1,
            VmoError::NoMemory => self.refused[1] += 1,
            e => panic!("a call was refused with {e:?}"),
        }
    }

    fn check(&self, ctx: &str) {
        assert!(
            self.jobs.committed() <= self.jobs.commit_limit(),
            "{ctx}: the machine committed {} pages over its limit {}",
            self.jobs.committed(),
            self.jobs.commit_limit()
        );
        for (j, limit) in JOB_PAGES.iter().enumerate() {
            assert!(
                self.usage(j) <= *limit,
                "{ctx}: job {j} holds {} pages over its limit {limit}",
                self.usage(j)
            );
        }
        assert_eq!(
            self.usage(0) + self.usage(1),
            self.vmos.charged_pages(),
            "{ctx}: the jobs hold what the VMOs are charged"
        );
        assert_eq!(
            self.jobs.committed(),
            self.vmos.charged_pages(),
            "{ctx}: the machine's committed pages are the VMOs' charges"
        );
        assert!(
            self.vmos.frames_held() <= self.vmos.charged_pages(),
            "{ctx}: {} frames held, {} pages charged",
            self.vmos.frames_held(),
            self.vmos.charged_pages()
        );
        // (the frames in use never pass what the machine has: the limit is under the frames)
        assert!(self.mm.db.free_count() + self.vmos.frames_held() as usize <= self.frames);
    }

    /// Write every page that is charged for. None of them may be refused.
    fn touch_all(&mut self, ctx: &str) {
        for m in self.members.clone() {
            let pages = self.vmos.pages(m.id).unwrap();
            for p in 0..pages {
                if m.tracked && !self.vmos.is_committed(m.id, p, 1) {
                    continue;
                }
                if let Err(e) = self
                    .vmos
                    .write(&mut self.mm, &mut self.jobs, m.id, p * PAGE, &[1])
                {
                    // (a pager VMO's page nobody supplied is asked for, not written)
                    if e == VmoError::NeedPager {
                        continue;
                    }
                    panic!(
                        "{ctx}: a touch of page {p} of a charged VMO (job {}, tracked {}) was refused with {e:?}, {} frames free of {}",
                        m.job,
                        m.tracked,
                        self.mm.db.free_count(),
                        self.frames
                    );
                }
            }
            self.check(ctx);
        }
    }
}

#[test]
fn the_commit_ledger_holds_through_random_calls_and_no_touch_is_refused() {
    let mut refused = [0u64; 2];
    for seed in 1..=SEEDS {
        let mut rng = Rng::new(seed);
        let mut w = World::new();
        for step in 0..300 {
            let ctx = format!("seed {seed} step {step}");
            let op = rng.below(14);
            let n = w.members.len() as u64;
            match op {
                0..=2 => {
                    // create: ordinary, or RESERVE
                    let j = rng.below(2) as usize;
                    let pages = 1 + rng.below(60);
                    let reserve = op == 2;
                    match w.vmos.create_with(
                        &mut w.jobs,
                        pages,
                        w.job_ids[j],
                        reserve,
                        w.vmos.host_uids(1),
                    ) {
                        Ok(id) => {
                            if rng.chance(30) {
                                w.vmos.set_resizable(id.id);
                            }
                            w.members.push(Member {
                                id: id.id,
                                job: j,
                                tracked: reserve,
                            });
                        }
                        Err(e) => w.refusal(e),
                    }
                }
                3 | 4 if n > 0 => {
                    // commit a range
                    let m = w.members[rng.below(n) as usize].clone();
                    let pages = w.vmos.pages(m.id).unwrap();
                    let first = rng.below(pages);
                    let len = 1 + rng.below((pages - first).min(24));
                    if let Err(e) = w.vmos.commit(&mut w.mm, &mut w.jobs, m.id, first, len) {
                        if e != VmoError::NeedPager {
                            w.refusal(e);
                        }
                    }
                }
                5..=7 if n > 0 => {
                    // a touch of a page that is charged for
                    let m = w.members[rng.below(n) as usize].clone();
                    let pages = w.vmos.pages(m.id).unwrap();
                    let p = rng.below(pages);
                    if m.tracked && !w.vmos.is_committed(m.id, p, 1) {
                        // (a touch of an uncommitted page of a RESERVE VMO is not backed: it ends the process, not a case here)
                        continue;
                    }
                    match w.vmos.write(&mut w.mm, &mut w.jobs, m.id, p * PAGE, &[7]) {
                        Ok(()) | Err(VmoError::NeedPager) => {}
                        Err(e) => panic!("{ctx}: a touch of a charged page was refused: {e:?}"),
                    }
                }
                8 if n > 0 => {
                    // a child
                    let m = w.members[rng.below(n) as usize].clone();
                    let pages = w.vmos.pages(m.id).unwrap();
                    let off = rng.below(pages);
                    let len = 1 + rng.below(pages - off);
                    let mode = if rng.chance(50) {
                        ChildMode::Snapshot
                    } else {
                        ChildMode::Private
                    };
                    w.vmos.reserve_n(2).unwrap();
                    match w.vmos.child_prepare(
                        &mut w.jobs,
                        m.id,
                        off,
                        len,
                        w.job_ids[m.job],
                        mode,
                        w.vmos.host_uids(2),
                    ) {
                        Ok(c) => {
                            w.vmos.child_attach(&mut w.jobs, c.id, m.id, off, len, mode);
                            w.members.push(Member {
                                id: c.id,
                                job: m.job,
                                tracked: false,
                            });
                        }
                        Err(VmoError::Quota | VmoError::NoMemory) => {
                            // (the refusal is at the call, and changed nothing: checked by `check`)
                            w.refused[0] += 0;
                        }
                        Err(
                            VmoError::NotCopyable
                            | VmoError::TooDeep
                            | VmoError::Busy
                            | VmoError::HasChildren,
                        ) => {}
                        Err(e) => panic!("{ctx}: child_prepare: {e:?}"),
                    }
                }
                9 if n > 0 => {
                    // decommit a range
                    let m = w.members[rng.below(n) as usize].clone();
                    let pages = w.vmos.pages(m.id).unwrap();
                    let first = rng.below(pages);
                    let len = 1 + rng.below(pages - first);
                    match w.vmos.decommit(&mut w.mm, &mut w.jobs, m.id, first, len) {
                        Ok(_) => {}
                        // (T317: a pager VMO kept its dirty pages; the rest went, and what is kept stays charged: `check` holds the ledger)
                        Err(
                            VmoError::Quota
                            | VmoError::NoMemory
                            | VmoError::Busy
                            | VmoError::Unclean,
                        ) => {}
                        Err(e) => panic!("{ctx}: decommit: {e:?}"),
                    }
                }
                10 if n > 0 => {
                    // a resize
                    let m = w.members[rng.below(n) as usize].clone();
                    let new = 1 + rng.below(70);
                    match w.vmos.set_size(&mut w.mm, &mut w.jobs, m.id, new) {
                        Ok(()) => {}
                        Err(e) => {
                            if !matches!(
                                e,
                                VmoError::Quota
                                    | VmoError::NoMemory
                                    | VmoError::NotResizable
                                    | VmoError::Busy
                                    | VmoError::HasChildren
                            ) {
                                panic!("{ctx}: set_size: {e:?}");
                            }
                            if matches!(e, VmoError::Quota | VmoError::NoMemory) {
                                w.refusal(e);
                            }
                        }
                    }
                }
                11 if n > 0 => {
                    // a pager VMO is supplied pages of a committed member
                    let src = w.members[rng.below(n) as usize].clone();
                    let sp = w.vmos.pages(src.id).unwrap();
                    let at = rng.below(sp);
                    let j = rng.below(2) as usize;
                    let pv = w.vmos.create_pager_in(
                        &mut w.jobs,
                        4,
                        w.job_ids[j],
                        (9, None),
                        seed,
                        w.vmos.host_uids(1),
                    );
                    w.members.push(Member {
                        id: pv.id,
                        job: j,
                        tracked: true,
                    });
                    match w
                        .vmos
                        .supply(&mut w.mm, &mut w.jobs, pv.id, 0, 1, src.id, at)
                    {
                        Ok(_) => {}
                        Err((_, VmoError::Quota | VmoError::NoMemory)) => {}
                        Err((_, VmoError::NotSuppliable | VmoError::Busy)) => {}
                        Err((_, e)) => panic!("{ctx}: supply: {e:?}"),
                    }
                }
                12 | 13 if n > 0 => {
                    // a close
                    let i = rng.below(n) as usize;
                    let m = w.members.swap_remove(i);
                    let _ = w.vmos.release(&mut w.mm, &mut w.jobs, m.id);
                    // (members that were closed under a family go on living through it: only the id goes)
                }
                _ => {}
            }
            w.sync_copies();
            // (a close may have taken the VMOs a child kept alive: only members that still exist are touched)
            w.vmos.drain_all(&mut w.mm, &mut w.jobs);
            w.heap_safe_point();
            w.members.retain(|m| w.vmos.exists(m.id));
            w.check(&ctx);
            if step % 20 == 19 {
                w.touch_all(&ctx);
            }
        }
        w.touch_all(&format!("seed {seed} end"));
        for m in std::mem::take(&mut w.members) {
            let _ = w.vmos.release(&mut w.mm, &mut w.jobs, m.id);
        }
        w.sync_copies();
        w.vmos.drain_all(&mut w.mm, &mut w.jobs);
        w.heap_safe_point();
        assert_eq!(w.vmos.count(), 0, "seed {seed}: a VMO was left");
        assert_eq!(
            w.usage(0) + w.usage(1),
            0,
            "seed {seed}: pages left charged"
        );
        assert_eq!(
            w.jobs.committed(),
            0,
            "seed {seed}: the machine is left committed"
        );
        assert_eq!(w.mm.db.free_count(), w.frames, "seed {seed}: frames left");
        refused[0] += w.refused[0];
        refused[1] += w.refused[1];
    }
    // (the run reached both refusals: a job's limit and the machine's)
    assert!(refused[0] > 0, "no call was ever refused by a job's limit");
    assert!(
        refused[1] > 0,
        "no call was ever refused by the machine's limit"
    );
}

/// The commit an ordinary VMO of `pages` charges for the heap's frames of its promised index (OD228, `aspace::charge_whole`).
fn grant_for(pages: u64) -> u64 {
    use kcore::pagemap::{promise_frames, CHUNK, PROMISE_LEAF_BYTES, PROMISE_MAP_BYTES};
    promise_frames(pages.div_ceil(CHUNK) * PROMISE_LEAF_BYTES + PROMISE_MAP_BYTES)
}

#[test]
fn memory_charged_to_a_job_cannot_be_used_up_by_another_job_and_a_refusal_is_at_the_call() {
    // two jobs fill the machine: the second finds NO_MEMORY at its create, not a fault later (the machine is made larger by the heap's frames
    // for the two VMOs' promised index leaves, which their creates commit too, OD228)
    let mut w = World::new();
    w.jobs
        .set_commit_limit(LIMIT + grant_for(150) + grant_for(110));
    let a = w
        .vmos
        .create_with(&mut w.jobs, 150, w.job_ids[0], false, w.vmos.host_uids(1))
        .unwrap();
    let b = w
        .vmos
        .create_with(&mut w.jobs, 110, w.job_ids[1], false, w.vmos.host_uids(1))
        .unwrap();
    assert_eq!(w.jobs.commit_room(), 0);
    assert_eq!(
        w.vmos
            .create_with(&mut w.jobs, 1, w.job_ids[1], false, w.vmos.host_uids(1)),
        Err(VmoError::NoMemory),
        "the machine is full: NO_MEMORY at the call"
    );
    assert_eq!(
        w.vmos
            .create_with(&mut w.jobs, 1, w.job_ids[0], false, w.vmos.host_uids(1)),
        Err(VmoError::Quota),
        "the job is at its limit too: QUOTA says it first"
    );
    // everything that was paid for can be touched, to the last page
    for (id, pages) in [(a, 150u64), (b, 110)] {
        for p in 0..pages {
            w.vmos
                .write(&mut w.mm, &mut w.jobs, id.id, p * PAGE, &[3])
                .unwrap();
        }
    }
    assert_eq!(w.vmos.frames_held(), 260);
    // and a RESERVE VMO commits nothing it cannot be given
    assert_eq!(w.vmos.release(&mut w.mm, &mut w.jobs, b.id), Ok(()));
    w.vmos.drain_all(&mut w.mm, &mut w.jobs);
    let r = w
        .vmos
        .create_with(&mut w.jobs, 200, w.job_ids[1], true, w.vmos.host_uids(1))
        .unwrap();
    assert_eq!(
        w.vmos.commit(&mut w.mm, &mut w.jobs, r.id, 0, 111),
        Err(VmoError::NoMemory)
    );
    w.vmos.commit(&mut w.mm, &mut w.jobs, r.id, 0, 110).unwrap();
    assert_eq!(w.jobs.commit_room(), 0);
}

/// T324 (OD254): the attached swap slots are commit. A full machine refuses a create at the call; with an area attached the limit is the machine's plus its slots, so
/// a create the RAM alone could not back is accepted, up to the slots and not past them (and a job's own limit still says QUOTA first); a dead area takes its
/// slots off the limit again (usage above it is not an error, and later charges fail until it is back under), and a second area adds its own.
#[test]
fn attached_swap_slots_are_commit_and_a_dead_area_takes_them_off_again() {
    let mut w = World::new();
    let base = LIMIT + grant_for(150) + grant_for(110);
    w.jobs.set_commit_limit(base);
    let a = w
        .vmos
        .create_with(&mut w.jobs, 150, w.job_ids[0], false, w.vmos.host_uids(1))
        .unwrap();
    let b = w
        .vmos
        .create_with(&mut w.jobs, 110, w.job_ids[1], false, w.vmos.host_uids(1))
        .unwrap();
    assert_eq!(w.jobs.commit_room(), 0);
    assert_eq!(
        w.vmos
            .create_with(&mut w.jobs, 40, w.job_ids[1], false, w.vmos.host_uids(1)),
        Err(VmoError::NoMemory),
        "the full machine refuses at the call"
    );
    assert_eq!(w.jobs.swap_attach(1, 60, None), kcore::job::SwapAttach::Ok);
    assert_eq!(w.jobs.commit_limit(), base + 60, "the slots are commit");
    let c = w
        .vmos
        .create_with(&mut w.jobs, 40, w.job_ids[1], false, w.vmos.host_uids(1))
        .expect("a commit the RAM could not back, the slots can");
    // (20 pages of room are left: 30 are too many, and the job has the quota for them)
    assert_eq!(
        w.vmos
            .create_with(&mut w.jobs, 30, w.job_ids[1], false, w.vmos.host_uids(1)),
        Err(VmoError::NoMemory),
        "not past the slots"
    );
    assert_eq!(
        w.vmos
            .create_with(&mut w.jobs, 1, w.job_ids[0], false, w.vmos.host_uids(1)),
        Err(VmoError::Quota),
        "a job's own limit says QUOTA first"
    );
    // a second area adds its own, and a refused attach adds nothing
    assert_eq!(
        w.jobs.swap_attach(2, 0, None),
        kcore::job::SwapAttach::Invalid
    );
    assert_eq!(w.jobs.commit_limit(), base + 60);
    assert_eq!(w.jobs.swap_attach(2, 30, None), kcore::job::SwapAttach::Ok);
    assert_eq!(w.jobs.commit_limit(), base + 90);
    // the first area dies: its slots are off the limit, the usage above it stays, and a charge fails until the usage is back under
    w.jobs.swap_kill(1);
    assert_eq!(w.jobs.commit_limit(), base + 30);
    assert_eq!(
        w.vmos
            .create_with(&mut w.jobs, 1, w.job_ids[1], false, w.vmos.host_uids(1)),
        Err(VmoError::NoMemory),
        "over the limit: later charges fail"
    );
    assert_eq!(w.vmos.release(&mut w.mm, &mut w.jobs, c.id), Ok(()));
    w.vmos.drain_all(&mut w.mm, &mut w.jobs);
    w.heap_safe_point();
    let d = w
        .vmos
        .create_with(&mut w.jobs, 20, w.job_ids[1], false, w.vmos.host_uids(1))
        .expect("back under the limit, with the second area's slots");
    for id in [a, b, d] {
        assert_eq!(w.vmos.release(&mut w.mm, &mut w.jobs, id.id), Ok(()));
    }
    w.vmos.drain_all(&mut w.mm, &mut w.jobs);
    w.heap_safe_point();
    w.jobs.swap_kill(2);
    assert_eq!(w.jobs.commit_limit(), base);
    assert_eq!(w.jobs.committed(), 0, "nothing is left charged");
}

#[test]
fn a_touch_of_an_uncommitted_reserve_page_is_a_fault_that_ends_the_process_and_a_decommit_gives_the_charge_back(
) {
    use kcore::aspace::{Access, AddressSpace, FaultError};
    use kcore::pagetable::{PageTable, Perms};
    let mut w = World::new();
    let r = w
        .vmos
        .create_with(&mut w.jobs, 8, w.job_ids[0], true, w.vmos.host_uids(1))
        .unwrap();
    assert_eq!(
        w.usage(0),
        0,
        "nothing is charged when a RESERVE VMO is made"
    );
    let mut a = AddressSpace::new(PageTable::new(&mut w.mm).unwrap());
    let va = 0xffff_ffd0_0000_0000u64;
    a.map_region(&mut w.vmos, va, 8, r, 0, Perms::RW).unwrap();
    for access in [Access::Read, Access::Write] {
        assert!(
            matches!(
                a.handle_fault(&mut w.mm, &mut w.vmos, &mut w.jobs, va + 3 * PAGE, access),
                Err(FaultError::Uncommitted)
            ),
            "{access:?}: a page nobody committed is not there to be touched"
        );
    }
    assert_eq!(
        (w.usage(0), w.vmos.committed_pages(r.id)),
        (0, Some(0)),
        "the refusal changed nothing"
    );
    w.vmos.commit(&mut w.mm, &mut w.jobs, r.id, 2, 3).unwrap();
    assert_eq!(w.usage(0), 3);
    a.handle_fault(
        &mut w.mm,
        &mut w.vmos,
        &mut w.jobs,
        va + 3 * PAGE,
        Access::Write,
    )
    .unwrap();
    assert_eq!(w.usage(0), 3, "a touch of a committed page charges nothing");
    // a decommit of a RESERVE VMO gives back the frames and the charge; of an ordinary one, only the frames
    a.unmap_region(&mut w.mm, &mut w.vmos, &mut w.jobs, va)
        .unwrap();
    assert_eq!(w.vmos.decommit(&mut w.mm, &mut w.jobs, r.id, 2, 2), Ok(2));
    assert_eq!((w.usage(0), w.vmos.committed_pages(r.id)), (1, Some(1)));
    let o = w
        .vmos
        .create_with(&mut w.jobs, 4, w.job_ids[0], false, w.vmos.host_uids(1))
        .unwrap();
    assert_eq!(w.usage(0), 5, "an ordinary VMO is charged whole");
    w.vmos.commit(&mut w.mm, &mut w.jobs, o.id, 0, 4).unwrap();
    assert_eq!(w.vmos.decommit(&mut w.mm, &mut w.jobs, o.id, 0, 4), Ok(4));
    assert_eq!(
        (w.usage(0), w.vmos.committed_pages(o.id)),
        (5, Some(0)),
        "the commit is kept"
    );
    // and it is touched again without a charge
    w.vmos.write(&mut w.mm, &mut w.jobs, o.id, 0, &[1]).unwrap();
    assert_eq!(w.usage(0), 5);
}

/// T297 review: a RESERVE VMO shrunk after a SNAPSHOT (its frames are in the hidden node, its own index is empty) is credited for the pages it lost,
/// at the shrink: its charge is what it still shows.
#[test]
fn a_reserve_vmo_shrunk_after_a_snapshot_gives_back_the_pages_it_lost() {
    let mut w = World::new();
    let r = w
        .vmos
        .create_with(&mut w.jobs, 8, w.job_ids[0], true, w.vmos.host_uids(1))
        .unwrap();
    w.vmos.set_resizable(r.id);
    w.vmos.commit(&mut w.mm, &mut w.jobs, r.id, 0, 8).unwrap();
    assert_eq!(w.usage(0), 8);
    w.vmos.reserve_n(2).unwrap();
    let c = w
        .vmos
        .child_prepare(
            &mut w.jobs,
            r.id,
            0,
            8,
            w.job_ids[0],
            ChildMode::Snapshot,
            w.vmos.host_uids(2),
        )
        .unwrap();
    w.vmos
        .child_attach(&mut w.jobs, c.id, r.id, 0, 8, ChildMode::Snapshot);
    let child_pays = w.usage(0) - 8;
    w.vmos.set_size(&mut w.mm, &mut w.jobs, r.id, 1).unwrap();
    assert_eq!(
        w.vmos.charge_of(r.id),
        Some(1),
        "the seven pages it no longer shows are credited"
    );
    assert_eq!(w.usage(0), 1 + child_pays);
}

/// T297 round 2 (PR1 finding 6): the hidden node of a SNAPSHOT is charged for exactly the frames it holds, whatever happened to the source's frames
/// between `child_prepare` (which charges the child for the frames it expects to take over) and `child_attach` (which cannot fail). In the kernel the
/// two run in one hold of the memory locks, so nothing happens between; here it does, to pin both directions. A surplus is credited, a shortfall is
/// charged, and after everything is closed no page is charged and no frame held.
#[test]
fn a_hidden_nodes_frames_are_charged_exactly_when_the_source_changed_between_prepare_and_attach() {
    for (committed, after) in [(6u64, 3u64), (2, 5), (4, 4)] {
        let mut w = World::new();
        let src = w
            .vmos
            .create_in(&mut w.jobs, 8, w.job_ids[0], w.vmos.host_uids(1))
            .expect("an ordinary VMO");
        w.vmos
            .commit(&mut w.mm, &mut w.jobs, src.id, 0, committed)
            .unwrap();
        assert_eq!(w.usage(0), 8, "an ordinary VMO is charged whole");
        w.vmos.reserve_n(2).unwrap();
        let c = w
            .vmos
            .child_prepare(
                &mut w.jobs,
                src.id,
                0,
                8,
                w.job_ids[0],
                ChildMode::Snapshot,
                w.vmos.host_uids(2),
            )
            .unwrap();
        let paid = w.usage(0) - 8;
        assert_eq!(
            paid,
            8 + committed,
            "the child's pages, a page for each frame the hidden node will take over"
        );
        // the source's frames change in the window (an ordinary VMO's commit and decommit cost no pages)
        if after < committed {
            assert_eq!(
                w.vmos
                    .decommit(&mut w.mm, &mut w.jobs, src.id, after, committed - after),
                Ok(committed - after)
            );
        } else if after > committed {
            w.vmos
                .commit(&mut w.mm, &mut w.jobs, src.id, committed, after - committed)
                .unwrap();
        }
        let held = w.vmos.committed_pages(src.id).unwrap();
        w.vmos
            .child_attach(&mut w.jobs, c.id, src.id, 0, 8, ChildMode::Snapshot);
        assert_eq!(
            w.usage(0),
            8 + 8 + held,
            "the source, the child, and the node: exactly one page for each frame it holds ({committed} then {after})"
        );
        assert_eq!(w.vmos.release(&mut w.mm, &mut w.jobs, c.id), Ok(()));
        assert_eq!(w.vmos.release(&mut w.mm, &mut w.jobs, src.id), Ok(()));
        assert_eq!(
            w.usage(0),
            0,
            "nothing is left charged ({committed} then {after})"
        );
        assert_eq!(
            w.mm.db.free_count(),
            LIMIT as usize + 12,
            "and no frame is held"
        );
    }
}

/// OSP4 part 2 (review M1): the kernel makes a child's object between `child_prepare` and the attach with the family's section ended, so the
/// source may gain frames in the window (a fault or a `vmo_commit` on another hart). `child_attach_paid` charges the gain before anything changes:
/// with room the node is charged exactly what it holds; at the job's limit the attach is QUOTA, nothing changed, and the prepared child goes.
#[test]
fn a_snapshots_attach_pays_for_frames_the_source_gained_in_the_window_or_is_refused() {
    for room in [true, false] {
        let mut w = World::new();
        let src = w
            .vmos
            .create_in(&mut w.jobs, 8, w.job_ids[0], w.vmos.host_uids(1))
            .unwrap();
        w.vmos.commit(&mut w.mm, &mut w.jobs, src.id, 0, 2).unwrap();
        w.vmos.reserve_n(2).unwrap();
        let c = w
            .vmos
            .child_prepare(
                &mut w.jobs,
                src.id,
                0,
                8,
                w.job_ids[0],
                ChildMode::Snapshot,
                w.vmos.host_uids(2),
            )
            .unwrap();
        w.vmos.commit(&mut w.mm, &mut w.jobs, src.id, 2, 3).unwrap();
        let before = w.usage(0);
        if !room {
            // (a filler takes every page the job has left: the gain of three cannot be paid)
            let left = JOB_PAGES[0] - before;
            w.vmos
                .create_in(&mut w.jobs, left, w.job_ids[0], w.vmos.host_uids(1))
                .unwrap();
        }
        let r = w
            .vmos
            .child_attach_paid(&mut w.jobs, c.id, src.id, 0, 8, ChildMode::Snapshot);
        if room {
            assert_eq!(r, Ok(()));
            assert_eq!(
                w.usage(0),
                8 + 8 + 5,
                "the node pays for the five frames it holds"
            );
        } else {
            assert_eq!(r, Err(kcore::aspace::VmoError::Quota));
            assert_eq!(w.usage(0), JOB_PAGES[0], "nothing more was charged");
            assert_eq!(w.vmos.release(&mut w.mm, &mut w.jobs, c.id), Ok(()));
            assert_eq!(
                w.vmos.committed_pages(src.id),
                Some(5),
                "the source keeps its frames"
            );
        }
    }
}

/// OSP4 part 2 re-review: a SNAPSHOT of a source that hangs under a hidden node with no page of its own reuses that node; if the source gains a page
/// between the prepare and the attach the attach would need a new node, which the prepare neither paid nor reserved for. `child_attach_paid` refuses
/// it (BUSY, RETRY at the call) with nothing changed, and the prepared child goes with nothing left charged.
#[test]
fn a_snapshot_whose_choice_of_node_changed_in_the_window_is_refused_and_leaves_nothing() {
    let mut w = World::new();
    let src = w
        .vmos
        .create_in(&mut w.jobs, 8, w.job_ids[0], w.vmos.host_uids(1))
        .unwrap();
    w.vmos.commit(&mut w.mm, &mut w.jobs, src.id, 0, 2).unwrap();
    w.vmos.reserve_n(2).unwrap();
    let first = w
        .vmos
        .child_prepare(
            &mut w.jobs,
            src.id,
            0,
            8,
            w.job_ids[0],
            ChildMode::Snapshot,
            w.vmos.host_uids(2),
        )
        .unwrap();
    w.vmos
        .child_attach_paid(&mut w.jobs, first.id, src.id, 0, 8, ChildMode::Snapshot)
        .unwrap();
    // (the source now hangs under the hidden node with no page of its own: a second SNAPSHOT reuses the node)
    w.vmos.reserve_n(2).unwrap();
    let second = w
        .vmos
        .child_prepare(
            &mut w.jobs,
            src.id,
            0,
            8,
            w.job_ids[0],
            ChildMode::Snapshot,
            w.vmos.host_uids(2),
        )
        .unwrap();
    let before = w.usage(0);
    // (the window: the source gets a page of its own)
    w.vmos
        .write(&mut w.mm, &mut w.jobs, src.id, 0, &[7])
        .unwrap();
    let after_write = w.usage(0);
    assert_eq!(
        w.vmos
            .child_attach_paid(&mut w.jobs, second.id, src.id, 0, 8, ChildMode::Snapshot),
        Err(kcore::aspace::VmoError::Busy)
    );
    assert_eq!(
        w.usage(0),
        after_write,
        "nothing was charged by the refusal"
    );
    assert_eq!(w.vmos.release(&mut w.mm, &mut w.jobs, second.id), Ok(()));
    assert!(
        w.usage(0) < before.max(after_write),
        "the prepared child's charge came back"
    );
    assert_eq!(w.vmos.release(&mut w.mm, &mut w.jobs, first.id), Ok(()));
    assert_eq!(w.vmos.release(&mut w.mm, &mut w.jobs, src.id), Ok(()));
    assert_eq!(w.usage(0), 0, "nothing is left charged");
    assert_eq!(
        w.mm.db.free_count(),
        LIMIT as usize + 12,
        "and no frame is held"
    );
}
