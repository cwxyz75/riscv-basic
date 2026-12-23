//! T321 (PG3, TLB2, J6, COW1, K5) review 4: the reclaim passes of `ksys::reclaim` on the host, over a store per family (`kcore::vmofam::Families`) and real
//! processes with address spaces, as the kernel runs them: several families (a round of the sweep visits each), pages mapped in two processes and in a
//! PRIVATE child (the aging walks every space that maps a node below the VMO and asks one shootdown for each that changed), pages that are used (kept), the
//! drop giving the pager VMO's job its pages back, and the frames and the families going back with the VMOs.
use abi::rights::Rights;
use abi::syscall as nr;
use kcore::aspace::AddressSpace;
use kcore::frame::FrameDb;
use kcore::ipc::{self, Quota};
use kcore::job::{JobId, Jobs, Resource};
use kcore::pagetable::PageTable;
use kcore::vmofam::{Families, MemAccess};
use kcore::Mm;
use ksys::reclaim::{reclaim_all, reclaim_pick, Picked};
use ksys::{proc_call, Machine, PCtx, Process, UserState};

mod common;
use common::FakeMem;

#[derive(Default)]
struct Tlb {
    /// The shootdowns asked for, in order (one for each space that changed).
    asked: u32,
}
impl Machine for Tlb {
    fn shootdown_batch(
        &mut self,
        cell: &klock::aslock::AsCell,
        _batch: &kcore::unmapbatch::UnmapBatch,
        _remote: bool,
    ) -> usize {
        self.asked += 1;
        cell.ran_on().targets_after_change().count()
    }
}

struct W {
    mm: Mm<FakeMem>,
    fams: Families,
    jobs: Jobs,
    us: UserState,
    pager: u64,
    tlb: Tlb,
    /// The anonymous VMOs the pages were supplied from (emptied by the supply).
    srcs: Vec<u64>,
    /// The job the anonymous source VMOs are charged to (the root's, unless a test sets it).
    src_job: JobId,
}

fn process(mm: &mut Mm<FakeMem>, kernel: &PageTable, pid: u64) -> Process {
    let mut space = AddressSpace::new(PageTable::new_with_kernel_half(mm, kernel).unwrap());
    space.set_owner_fresh(pid);
    space.set_meter(JobId::ROOT);
    ksys::Process::new(
        ksys::ProcParts {
            aspace: std::sync::Arc::new(klock::aslock::AsCell::new(pid, space)),
            handles: kcore::fbox::FBox::try_new(klock::htcell::HtCell::standalone(0, 64))
                .expect("a handle table"),
            job: JobId::ROOT,
            obj: None,
            detached: false,
            clock: 0,
        },
        ksys::ProcInner {
            ..Default::default()
        },
    )
    .started_with(
        kcore::asid::AsTag { asid: 1, gen: 1 },
        ksys::ProcState::Running,
    )
}

/// Process 1 is the caller and the pager's; process 2 maps too.
fn world() -> W {
    let mut mm = Mm {
        db: FrameDb::new(3000, 1200),
        mem: FakeMem::default(),
    };
    let kernel = PageTable::new(&mut mm).unwrap();
    let mut us = UserState::new();
    ksys::put_process(&us.shared.procs, 1, process(&mut mm, &kernel, 1));
    ksys::put_process(&us.shared.procs, 2, process(&mut mm, &kernel, 2));
    let mut jobs = Jobs::new();
    let mut fams = Families::new();
    fams.ensure_zero(&mut mm);
    let (pager, _chan) = ksys::pager::pager_create(&mut us, &mut jobs, 1, [0; 6]).unwrap();
    W {
        mm,
        fams,
        jobs,
        us,
        pager,
        tlb: Tlb::default(),
        srcs: Vec::new(),
        src_job: JobId::ROOT,
    }
}

const VA: u64 = 0x40_0000;
const R: u64 = 1;

impl W {
    fn handle(&mut self, id: u64, rights: Rights) -> u64 {
        let vr_id = {
            let mut acc = self.fams.access(&mut self.mm, &mut self.jobs);
            common::fam_by_id(&mut acc, id).vmos.vr(id)
        };
        let p = self.us.shared.procs.get(&1).unwrap();
        ipc::vmo_object_create_with(
            &mut kcore::ipc::Kobjs::new(&self.us.shared.reg, &mut self.us.sec),
            p.handles.held_mut(),
            vr_id,
            rights,
            &mut Quota::new(&mut self.jobs, kcore::job::Payer::unpoliced(JobId::ROOT)),
        )
        .unwrap()
        .0
    }
    fn process_handle(&mut self, pid: u64) -> u64 {
        let p = self.us.shared.procs.get(&1).unwrap();
        ipc::process_object_create_in(
            &mut kcore::ipc::Kobjs::new(&self.us.shared.reg, &mut self.us.sec),
            p.handles.held_mut(),
            pid,
            false,
            &mut Quota::new(&mut self.jobs, kcore::job::Payer::unpoliced(JobId::ROOT)),
        )
        .unwrap()
        .0
         .0
    }
    /// A pager's VMO of `pages` pages (a family of its own), with every page supplied from an anonymous VMO (clean). Returns (id, handle).
    fn pager_vmo(&mut self, key: u64, pages: u64) -> (u64, u64) {
        self.pager_vmo_in(JobId::ROOT, key, pages)
    }
    /// `pager_vmo`, charged to `job`.
    fn pager_vmo_in(&mut self, job: JobId, key: u64, pages: u64) -> (u64, u64) {
        let (id, vh, sh) = self.pager_vmo_bare(job, key, pages);
        self.supply(vh, sh, pages).unwrap();
        (id, vh)
    }
    /// A pager's VMO and its source, nothing supplied yet: (id, handle, the source's handle).
    fn pager_vmo_bare(&mut self, job: JobId, key: u64, pages: u64) -> (u64, u64, u64) {
        // (OMM1: the pager's number is the next of a counter every test shares, and its object is recorded with it)
        let pref = {
            let p = self.us.shared.procs.get(&1).unwrap();
            kcore::ipc::pager_ref_of(
                &self.us.shared.reg,
                &p.handles,
                abi::Handle(self.pager),
                Rights::NONE,
            )
            .unwrap()
        };
        let (id, src) = {
            let mut acc = self.fams.access(&mut self.mm, &mut self.jobs);
            let f = acc.fresh().unwrap();
            // (STR22: a file VMO whose content is `pages` pages)
            let id = f
                .vmos
                .create_pager_file_in(
                    f.jobs,
                    job,
                    (pref.0, Some(pref.1)),
                    key,
                    (pages * 4096, 1),
                    f.vmos.host_uids(1),
                    0,
                )
                .unwrap();
            let f = acc.fresh().unwrap();
            let src = f
                .vmos
                .create_in(f.jobs, pages, self.src_job, f.vmos.host_uids(1))
                .unwrap()
                .id;
            f.vmos
                .write(
                    f.mm,
                    f.jobs,
                    src,
                    0,
                    &vec![key as u8; pages as usize * 4096],
                )
                .unwrap();
            (id, src)
        };
        self.srcs.push(src);
        let (vh, sh) = (
            self.handle(id.id, Rights::PAGER_FILE),
            self.handle(src, Rights::VMO),
        );
        (id.id, vh, sh)
    }
    /// `pager_supply` of the first `pages` pages of `vh` from `sh`.
    fn supply(&mut self, vh: u64, sh: u64, pages: u64) -> Result<(), abi::status::Status> {
        let mut every = ksys::Spaces::every(&self.us.shared.procs).unwrap();
        let mut acc = self.fams.access(&mut self.mm, &mut self.jobs);
        // (no waiter: the waits the supply would end are none)
        ksys::pager::pager_supply(
            &mut self.us,
            &mut every,
            &mut acc,
            &mut self.tlb,
            1,
            [self.pager, vh, 0, pages * 4096, sh, 0],
        )
        .1
        .map(|_| ())
    }
    fn map_exec(&mut self, pid: u64, vh: u64, va: u64, pages: u64) {
        self.map_with(pid, vh, va, pages, R | 4);
    }
    fn map(&mut self, pid: u64, vh: u64, va: u64, pages: u64) {
        self.map_with(pid, vh, va, pages, R);
    }
    fn map_with(&mut self, pid: u64, vh: u64, va: u64, pages: u64, perms: u64) {
        let ph = self.process_handle(pid);
        let mut c = PCtx {
            spaces: &mut ksys::Spaces::every(&self.us.shared.procs).unwrap(),
            objs: kcore::ipc::Kobjs::new(&self.us.shared.reg, &mut self.us.sec),
            procs: &self.us.shared.procs,
            me: 1,
            mem: &mut self.fams.access(&mut self.mm, &mut self.jobs),
            machine: &mut self.tlb,
        };
        proc_call(
            nr::PROCESS_MAP,
            // (STR21: a pager's VMO is mapped by a caller that asks to wait for the pager)
            [
                ph,
                vh,
                va,
                0,
                pages * 4096,
                perms | abi::map_flags::MAY_WAIT,
            ],
            &mut c,
        )
        .expect("handled")
        .expect("maps");
    }
    /// A pass with no limit but `steps`.
    fn reclaim(&mut self, want: u64, steps: u64) -> u64 {
        let mut c = PCtx {
            spaces: &mut ksys::Spaces::every(&self.us.shared.procs).unwrap(),
            objs: kcore::ipc::Kobjs::new(&self.us.shared.reg, &mut self.us.sec),
            procs: &self.us.shared.procs,
            me: 1,
            mem: &mut self.fams.access(&mut self.mm, &mut self.jobs),
            machine: &mut self.tlb,
        };
        reclaim_all(&mut c, want, steps)
    }
    /// A load at `va` in process `pid` as the hardware makes it: the page fault of a page that is not mapped, or (Svade) of one whose flag is clear.
    fn load(&mut self, pid: u64, va: u64) {
        let p = &self.us.shared.procs[&pid];
        let mut acc = self.fams.access(&mut self.mm, &mut self.jobs);
        p.aspace
            .held_mut()
            .handle_fault_mapped_in(&mut acc, va, kcore::aspace::Access::Read)
            .expect("a load of a page the pager supplied");
    }
    fn pages_charged(&self) -> u64 {
        self.jobs.usage(JobId::ROOT).unwrap().get(Resource::Pages)
    }
    fn frames_held(&mut self) -> u64 {
        self.fams.totals().0.frames
    }
    fn mapped(&self, pid: u64, va: u64) -> Option<kcore::pagetable::Translation> {
        self.us.procs[&pid]
            .aspace
            .held_ref()
            .table()
            .translate(&self.mm, va)
    }
    fn state(&mut self, id: u64, page: u64) -> Option<kcore::pagemap::PageState> {
        let mut acc = self.fams.access(&mut self.mm, &mut self.jobs);
        common::fam_by_id(&mut acc, id).vmos.page_state(id, page)
    }
}

/// `ksys::reclaim::reclaim_all` over three families (a pager's VMO each, with sources that gave their frames away): the sweep visits the families in turn (each
/// step of the first round is a different family), the first round only ages (the pages were just supplied), the second drops everything, and what the VMOs
/// held goes back: the frames, the job's pages (J6), the families' records once the VMOs are closed. A pass over nothing is due drops nothing.
#[test]
fn a_pass_goes_round_the_families_and_gives_everything_back() {
    let mut w = world();
    let (frames0, pages0) = (w.frames_held(), w.pages_charged());
    let vmos: Vec<(u64, u64)> = (1..=3).map(|k| w.pager_vmo(k, 128)).collect();
    assert_eq!(w.frames_held(), frames0 + 3 * 128, "the pages are held");
    let held = w.pages_charged();
    assert!(held >= pages0 + 3 * 128, "the job pays for them: {held}");
    // three steps, three families: a pick of each (the sweep goes round)
    let mut seen = vec![];
    {
        let mut c = PCtx {
            spaces: &mut ksys::Spaces::every(&w.us.shared.procs).unwrap(),
            objs: kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
            procs: &w.us.shared.procs,
            me: 1,
            mem: &mut w.fams.access(&mut w.mm, &mut w.jobs),
            machine: &mut w.tlb,
        };
        for _ in 0..3 {
            match reclaim_pick(&mut c) {
                Picked::Step(s) => {
                    assert_eq!(
                        s.pick.aged,
                        u64::MAX,
                        "the leaf's pages were just supplied: used"
                    );
                    assert_eq!(s.pick.run, None, "so nothing is a victim yet");
                    seen.push(s.pick.vmo);
                }
                other => panic!("a step was due: {other:?}"),
            }
        }
    }
    seen.sort();
    seen.dedup();
    assert_eq!(
        seen.len(),
        3,
        "each step was a different family: no family is revisited while another waits"
    );
    // the rest of it: round two drops what is left, in as many steps as it takes
    let mut dropped = 0;
    for _ in 0..8 {
        dropped += w.reclaim(u64::MAX, 64);
    }
    assert_eq!(dropped, 3 * 128, "every page was dropped, none twice");
    assert_eq!(
        w.frames_held(),
        frames0,
        "the frames are the machine's again"
    );
    assert!(
        w.pages_charged() <= held - 3 * 128,
        "the pager VMOs' job was credited (J6)"
    );
    assert_eq!(
        w.reclaim(u64::MAX, 64),
        0,
        "nothing is due once everything is gone"
    );
    // closing the VMOs retires the families, with no reclaim pass needed to let them go (an emptied family leaves the reclaim list)
    let mut ids: Vec<u64> = vmos.iter().map(|&(id, _)| id).collect();
    ids.extend(w.srcs.clone());
    for id in ids {
        let mut acc = w.fams.access(&mut w.mm, &mut w.jobs);
        let f = common::fam_by_id(&mut acc, id);
        f.vmos.release(f.mm, f.jobs, id).unwrap();
    }
    {
        let mut acc = w.fams.access(&mut w.mm, &mut w.jobs);
        let _ = acc.fresh().map(|_| ());
    }
    assert!(
        w.fams.count() <= 8,
        "the pager VMOs' families are gone with them: {}",
        w.fams.count()
    );
}

/// A clean page mapped in two processes and in a PRIVATE child of the pager's VMO (COW1: the child reads the pager's page): the first pass takes the
/// accessed flag from the pages in every one of the three mappings, one shootdown for each of the three visits that changed a space (TLB2: a downgrade); a page
/// whose mapping has the flag set again (Svadu hardware) is a use, and keeps its run; the next pass drops, and every mapping goes with the page.
#[test]
fn aging_and_dropping_reach_every_mapping_of_a_page_including_a_private_childs() {
    let mut w = world();
    let (v, vh) = w.pager_vmo(7, 64);
    let ch = {
        let mut c = PCtx {
            spaces: &mut ksys::Spaces::every(&w.us.shared.procs).unwrap(),
            objs: kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
            procs: &w.us.shared.procs,
            me: 1,
            mem: &mut w.fams.access(&mut w.mm, &mut w.jobs),
            machine: &mut w.tlb,
        };
        // (STR20: a private copy is of a File over the pager's VMO)
        let file = ksys::stream::create_file_in(
            &mut c.objs,
            (&c.procs.get(&1).unwrap().handles, JobId::ROOT),
            c.mem,
            &[vh, u64::from(Rights::SAME.0), 0, 0, 0, 0],
        )
        .expect("a File");
        proc_call(nr::FILE_COPY, [file.0, 0, 64 * 4096, 0, 0, 0], &mut c)
            .expect("handled")
            .expect("a private child")
            .0
            .unwrap()
    };
    w.map(1, vh, VA, 64);
    w.map(2, vh, VA, 64);
    // process 1 also reads the child (the pager's pages through a node below)
    w.map(1, ch, VA + 0x100_0000, 64);
    // (a mapping is filled by the faults of the loads)
    for (pid, va) in [(1, VA), (2, VA), (1, VA + 0x100_0000)] {
        for p in 0..64 {
            w.load(pid, va + p * 4096);
        }
    }
    for va in [VA, VA + 0x100_0000] {
        let t = w
            .mapped(1, va)
            .expect("a clean page of the pager is mapped");
        assert!(
            t.accessed && !t.perms.write,
            "read-only, flag set (PG2, Svade)"
        );
    }
    assert!(w.mapped(2, VA).is_some());
    let frames = w.frames_held();
    let asked = w.tlb.asked;
    // round one: aged, nothing dropped, each space that had a flag set shot down once
    assert_eq!(
        w.reclaim(u64::MAX, 1),
        0,
        "a page just supplied is aged, not dropped"
    );
    assert_eq!(
        w.tlb.asked - asked,
        3,
        "one shootdown for each visit that changed a space (the walk is node-major, T335 A: process 1 maps the VMO and its child, two visits)"
    );
    for (pid, va) in [(1, VA), (2, VA), (1, VA + 0x100_0000)] {
        let t = w.mapped(pid, va).expect("the page is still mapped");
        assert!(
            !t.accessed,
            "the flag of process {pid}'s mapping at {va:#x} was taken (aged)"
        );
    }
    assert_eq!(w.frames_held(), frames, "nothing was dropped");
    // process 2 uses a page after the aging: its load takes the fault the cleared flag makes (Svade), which sets the flag and touches the page
    w.load(2, VA + 5 * 4096);
    assert!(
        w.mapped(2, VA + 5 * 4096).expect("still mapped").accessed,
        "the fault set the flag again"
    );
    let before = w.frames_held();
    // (two steps: the first finds the end of the family's pages and goes round, the second takes the run)
    let d = w.reclaim(u64::MAX, 2);
    assert_eq!(
        d, 5,
        "the pages before the used one went; the used page was aged again, not dropped"
    );
    assert_eq!(w.frames_held(), before - 5);
    assert!(w.state(v, 5).is_some(), "the used page is still there");
    assert!(w.state(v, 4).is_none(), "and its neighbours are gone");
    // the next rounds go on: the flag was seen and the page is recent again, so it takes the sweep two more rounds, and then everything goes
    let mut dropped = 0;
    for _ in 0..6 {
        dropped += w.reclaim(u64::MAX, 8);
    }
    assert_eq!(dropped, 64 - 5, "the rest of the leaf went in the end");
    for (pid, va) in [(1, VA), (2, VA), (1, VA + 0x100_0000)] {
        assert!(
            w.mapped(pid, va).is_none(),
            "process {pid}'s mapping at {va:#x} went with the page, before the frame was freed"
        );
    }
    assert_eq!(w.frames_held(), frames - 64);
    assert!(w.state(v, 5).is_none());
}

/// T323: no page of a VMO charged to a NONPAGED job is chosen. Two pager VMOs, one charged to a job with the flag (an ancestor's) and one to a job without:
/// the passes drop every page of the second and none of the first, however many rounds go by. (Mutation: `Vmos::reclaim_scan` without the `nonpaged` test drops the first one's pages.)
#[test]
fn a_nonpaged_jobs_pages_are_never_dropped() {
    let mut w = world();
    let frames0 = w.frames_held();
    let parent = w
        .jobs
        .create(JobId::ROOT, kcore::job::Limits::UNLIMITED)
        .unwrap();
    let held_job = w
        .jobs
        .create(parent, kcore::job::Limits::UNLIMITED)
        .unwrap();
    let plain_job = w
        .jobs
        .create(JobId::ROOT, kcore::job::Limits::UNLIMITED)
        .unwrap();
    // (the flag is on the parent: the child that holds the pages is NONPAGED by it)
    w.jobs.set_nonpaged(parent).unwrap();
    assert!(w.jobs.is_nonpaged(held_job) && !w.jobs.is_nonpaged(plain_job));
    let (kept, _) = w.pager_vmo_in(held_job, 1, 128);
    let (taken, _) = w.pager_vmo_in(plain_job, 2, 128);
    assert_eq!(w.frames_held(), frames0 + 256);
    let mut dropped = 0;
    for _ in 0..12 {
        dropped += w.reclaim(u64::MAX, 64);
    }
    assert_eq!(
        dropped, 128,
        "the plain job's pages went, the NONPAGED job's did not"
    );
    assert_eq!(w.frames_held(), frames0 + 128);
    assert!(w.state(kept, 0).is_some() && w.state(kept, 127).is_some());
    assert!(w.state(taken, 0).is_none() && w.state(taken, 127).is_none());
    // the flag set on the job whose pages went covers what it holds next
    w.jobs.set_nonpaged(plain_job).unwrap();
    let (late, _) = w.pager_vmo_in(plain_job, 3, 64);
    for _ in 0..12 {
        dropped += w.reclaim(u64::MAX, 64);
    }
    assert_eq!(dropped, 128, "nothing more went");
    assert!(w.state(late, 0).is_some() && w.state(late, 63).is_some());
    assert_eq!(w.frames_held(), frames0 + 128 + 64);
}

/// T323: a page whose frame is pinned is never dropped, whatever it is: a pass drops the others and leaves it where it is, clean and in the index, with its
/// mappings as they were; the pass that follows the unpin takes it. (Mutation: `clear_step` without the pinned test drops the page, and the frame stays
/// allocated under the pin: this test's frame counts find it.)
#[test]
fn a_pinned_page_is_never_dropped() {
    let mut w = world();
    let frames0 = w.frames_held();
    let (v, vh) = w.pager_vmo(5, 64);
    w.map(1, vh, VA, 64);
    // the pinned page: pinned by its holder under the family's lock, as the write-out path does
    let pfn = {
        let mut acc = w.fams.access(&mut w.mm, &mut w.jobs);
        let f = common::fam_by_id(&mut acc, v);
        let pfn = f.vmos.own_frame(v, 20).expect("the page is supplied");
        f.mm.db.pin(pfn).unwrap();
        pfn
    };
    let mut dropped = 0;
    for _ in 0..12 {
        dropped += w.reclaim(u64::MAX, 64);
    }
    assert_eq!(dropped, 63, "every page but the pinned one");
    assert!(w.state(v, 20).is_some(), "it is in the index, clean");
    assert!(w.state(v, 19).is_none() && w.state(v, 21).is_none());
    assert!(w.mm.db.is_pinned(pfn) && w.mm.db.refs(pfn) == Some(2));
    assert_eq!(w.frames_held(), frames0 + 1);
    w.mm.db.audit().unwrap();
    // unpinned, the page is an ordinary victim
    assert_eq!(w.mm.db.unpin(pfn), Ok(false));
    for _ in 0..12 {
        dropped += w.reclaim(u64::MAX, 64);
    }
    assert_eq!(dropped, 64);
    assert_eq!(w.frames_held(), frames0);
    w.mm.db.audit().unwrap();
}

/// ASF1 (KW1, OD290): the drop of a run is a state machine of holds (`ksys::reclaim::reclaim_drop_hold`, which the kernel runs with a switch point between
/// holds). With 140 children below the VMO (more slots than one walk budget) the walk of part B answers `NotYet`, and with `max_visits` 1 the visit limit
/// ends a hold; either way the drop goes on from where it was, ends exactly once with the VMO free again, and drops what the one-hold drop does.
#[test]
fn a_drop_whose_walk_needs_a_second_hold_goes_on_and_ends_the_same_as_one_that_does_not() {
    for (max_visits, children) in [(u32::MAX, 140u64), (1, 0), (u32::MAX, 0)] {
        let mut w = world();
        let (v, vh) = w.pager_vmo(7, 64);
        {
            let mut acc = w.fams.access(&mut w.mm, &mut w.jobs);
            for _ in 0..children {
                let f = common::fam_by_id(&mut acc, v);
                f.vmos.reserve_n(2).unwrap();
                let c = f
                    .vmos
                    .child_prepare(
                        f.jobs,
                        v,
                        0,
                        64,
                        JobId::ROOT,
                        kcore::aspace::ChildMode::Private,
                        f.vmos.host_uids(2),
                    )
                    .unwrap();
                f.vmos
                    .child_attach(f.jobs, c.id, v, 0, 64, kcore::aspace::ChildMode::Private);
            }
        }
        w.map(1, vh, VA, 64);
        w.map(2, vh, VA, 64);
        for pid in [1, 2] {
            for p in 0..64 {
                w.load(pid, VA + p * 4096);
            }
        }
        // (round one ages everything: the pages were just supplied)
        assert_eq!(w.reclaim(u64::MAX, 1), 0);
        let frames = w.frames_held();
        let (holds, run) = {
            let mut c = PCtx {
                spaces: &mut ksys::Spaces::every(&w.us.shared.procs).unwrap(),
                objs: kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
                procs: &w.us.shared.procs,
                me: 1,
                mem: &mut w.fams.access(&mut w.mm, &mut w.jobs),
                machine: &mut w.tlb,
            };
            let step = (0..6)
                .find_map(|_| match reclaim_pick(&mut c) {
                    Picked::Step(s) if s.pick.run.is_some() => Some(s),
                    _ => None,
                })
                .expect("a step with a run to drop");
            let mut run = ksys::reclaim::DropRun::new();
            let mut batch = ksys::RangeBatch::EMPTY;
            let mut sections = ksys::reclaim::OneSection(&mut c);
            let mut holds = 1u32;
            while !ksys::reclaim::reclaim_drop_hold(
                &mut sections,
                &step,
                &mut run,
                &mut batch,
                max_visits,
            ) {
                holds += 1;
                assert!(holds < 10_000, "the drop makes no progress");
            }
            (holds, run)
        };
        if children > 0 || max_visits == 1 {
            assert!(
                holds > 1,
                "children {children}, max_visits {max_visits}: one hold"
            );
        } else {
            assert_eq!(holds, 1, "a walk that fits its budget is the one hold");
        }
        assert!(run.dropped > 0, "the run was dropped");
        assert_eq!(run.at, ksys::reclaim::DropAt::Over);
        let dropped = run.dropped;
        for pid in [1, 2] {
            for p in 0..dropped {
                assert!(
                    w.mapped(pid, VA + p * 4096).is_none(),
                    "process {pid} still maps dropped page {p}"
                );
            }
        }
        assert_eq!(
            frames - w.frames_held(),
            dropped,
            "the frames of the run went back"
        );
        // (the VMO is free again: a later pass can take it up)
        assert!(w.reclaim(u64::MAX, 8) > 0 || w.state(v, 63).is_none());
    }
}

/// T384: a `pager_supply` is a write into the pager's VMO of the bytes the source holds, so a source charged to a job under `MAKE_EXEC` marks the destination written
/// (`Vmos::code_written`), and a source of a job outside the policy leaves no mark.
#[test]
fn a_supply_from_a_source_under_the_code_policy_marks_the_pagers_vmo_written() {
    let mut w = world();
    let (plain, _) = w.pager_vmo(1, 2);
    let jail = w
        .jobs
        .create(
            JobId::ROOT,
            kcore::job::Limits {
                deny: abi::deny::MAKE_EXEC,
                ..kcore::job::Limits::UNLIMITED
            },
        )
        .unwrap();
    w.src_job = jail;
    let (marked, _) = w.pager_vmo(2, 2);
    let mut acc = w.fams.access(&mut w.mm, &mut w.jobs);
    assert!(!common::fam_by_id(&mut acc, plain).vmos.code_written(plain));
    assert!(common::fam_by_id(&mut acc, marked)
        .vmos
        .code_written(marked));
}

/// T384 (review F5): a supply of the bytes of a source under the code policy into a pager VMO that an executable mapping sees is ACCESS_DENIED, and supplies nothing.
#[test]
fn a_supply_from_a_source_under_the_code_policy_into_an_executable_vmo_is_refused() {
    let mut w = world();
    let jail = w
        .jobs
        .create(
            JobId::ROOT,
            kcore::job::Limits {
                deny: abi::deny::MAKE_EXEC,
                ..kcore::job::Limits::UNLIMITED
            },
        )
        .unwrap();
    for covered in [false, true] {
        w.src_job = if covered { jail } else { JobId::ROOT };
        let (id, vh, sh) = w.pager_vmo_bare(JobId::ROOT, 5, 1);
        let _ = vh;
        let xh = w.handle(id, abi::rights::Rights::VMO);
        w.map_exec(1, xh, VA + 0x20_0000 * u64::from(covered), 1);
        let r = w.supply(vh, sh, 1);
        if covered {
            assert_eq!(
                r,
                Err(abi::status::Status::AccessDenied),
                "the VMO is executable"
            );
            let mut acc = w.fams.access(&mut w.mm, &mut w.jobs);
            assert!(!common::fam_by_id(&mut acc, id).vmos.code_written(id));
        } else {
            r.expect("a source outside the policy supplies as ever");
        }
    }
}
