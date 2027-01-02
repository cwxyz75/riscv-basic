//! The rig of the read-request tests (AVR2): a process with a pager, VMOs, a job for the requests, and the calls and the steps run by hand (`HostEnv` hands the enders' steps to
//! the test). The tests that use it run one at a time (they read the counters of `kcore::aread::stats`).
#![allow(dead_code)]
use abi::rights::Rights;
use abi::status::Status;
use abi::Handle;
use kcore::aread::stats;
use kcore::aspace::{AddressSpace, Vmos};
use kcore::frame::FrameDb;
use kcore::ipc::{self, Quota};
use kcore::job::{JobId, Jobs};
use kcore::object::ObjId;
use kcore::pagetable::PageTable;
use kcore::Mm;
use ksys::pager::*;
use ksys::{Machine, Process, UserState};
use std::sync::{Mutex, MutexGuard};

use super::FakeMem;

pub static SERIAL: Mutex<()> = Mutex::new(());

#[derive(Default)]
pub struct Tlb;
impl Machine for Tlb {
    fn shootdown_batch(
        &mut self,
        cell: &klock::aslock::AsCell,
        _batch: &kcore::unmapbatch::UnmapBatch,
        _remote: bool,
    ) -> usize {
        cell.ran_on().targets_after_change().count()
    }
}

pub struct W {
    pub mm: Mm<FakeMem>,
    pub vmos: Vmos,
    pub jobs: Jobs,
    pub us: UserState,
    pub pager: u64,
    pub pid: u64,
    pub pobj: ObjId,
    pub env: HostEnv,
    pub tlb: Tlb,
    /// The requests made and not yet closed: (handle, record address).
    pub live: Vec<(u64, usize)>,
    /// A job made for the requests of a test, and a handle to it with MANAGE: its usage is the requests' alone.
    pub rj: (JobId, u64),
    pub _serial: MutexGuard<'static, ()>,
}

pub fn new_process(mm: &mut Mm<FakeMem>, kernel: &PageTable, pid: u64) -> Process {
    let mut space = AddressSpace::new(PageTable::new_with_kernel_half(mm, kernel).unwrap());
    space.set_owner_fresh(pid);
    ksys::Process::new(
        ksys::ProcParts {
            aspace: std::sync::Arc::new(klock::aslock::AsCell::new(pid, space)),
            handles: kcore::fbox::FBox::try_new(klock::htcell::HtCell::standalone(0, 1 << 18))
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

pub fn world() -> W {
    let serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut mm = Mm {
        db: FrameDb::new(3000, 400),
        mem: FakeMem::default(),
    };
    let kernel = PageTable::new(&mut mm).unwrap();
    let mut us = UserState::new();
    ksys::put_process(&us.shared.procs, 1, new_process(&mut mm, &kernel, 1));
    let mut jobs = Jobs::new();
    let (pager, _chan) = pager_create(&mut us, &mut jobs, 1, [0; 6]).unwrap();
    let p = us.shared.procs.get(&1).unwrap();
    let (pid, pobj) =
        ipc::pager_ref_of(&us.shared.reg, &p.handles, Handle(pager), Rights::NONE).unwrap();
    let env = HostEnv::new(&us, &jobs);
    let rjob = jobs.create(JobId::ROOT, lim()).unwrap();
    W {
        mm,
        vmos: Vmos::new(),
        jobs,
        us,
        pager,
        pid,
        pobj,
        env,
        tlb: Tlb,
        live: vec![],
        rj: (rjob, 0),
        _serial: serial,
    }
    .with_job_handle()
}

pub const PAGE: u64 = 4096;

impl W {
    pub fn with_job_handle(mut self) -> W {
        self.rj.1 = self.job_handle(self.rj.0, Rights::JOB);
        self
    }
    /// The charge of the requests of a test (`rj`'s usage): nothing but them is charged to it.
    pub fn rusage(&self) -> kcore::job::Usage {
        self.jobs.usage(self.rj.0).unwrap()
    }
    pub fn vmo_handle(&mut self, id: u64, rights: Rights) -> u64 {
        let vr_id = self.vmos.vr(id);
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
    /// A pager's VMO (a file VMO, STR22) of `pages` pages of content, and a handle to it.
    pub fn pager_vmo(&mut self, pages: u64) -> (u64, u64) {
        self.file_pager_vmo(pages * PAGE)
    }
    /// A pager's VMO (a file VMO: STR3, STR22) of `content` bytes, and a handle to it.
    pub fn file_pager_vmo(&mut self, content: u64) -> (u64, u64) {
        let id = self
            .vmos
            .create_pager_file_in(
                &mut self.jobs,
                JobId::ROOT,
                (self.pid, Some(self.pobj)),
                0x5a,
                (content, 1),
                self.vmos.host_uids(1),
                0,
            )
            .unwrap();
        (id.id, self.vmo_handle(id.id, Rights::PAGER_FILE))
    }
    /// A cut of the pager's VMO `vmo` to `bytes` of content (`vmo_set_content_size`, STR22: the only way its end moves), with the drop of the pages past it, and the waits it ends
    /// (`pager_shrunk`) ended: the pager's waiters look again and find the end.
    pub fn cut(&mut self, vmo: u64, bytes: u64) {
        use kcore::aspace::FileAt;
        let mut at = FileAt::NEW;
        while !self
            .vmos
            .set_content_size_step(&mut self.mm, &mut self.jobs, vmo, bytes, 7, &mut at)
            .unwrap()
        {}
        if at.cut_range().is_some() {
            self.vmos
                .file_cut_run(&mut self.mm, &mut self.jobs, vmo)
                .unwrap();
        }
        let vr = self.vmos.vr(vmo);
        let mut mem = kcore::vmofam::Single::new(&mut self.mm, &mut self.vmos, &mut self.jobs);
        let e = ksys::pager::pager_shrunk(&mut mem, vr).unwrap();
        drop(mem);
        ksys::pager::end_waits(&mut self.env, &e);
    }
    /// An anonymous VMO of `pages` pages, page `i` filled with `fill + i`.
    pub fn anon(&mut self, pages: u64, fill: u8) -> (u64, u64) {
        let id = self.vmos.create(&mut self.jobs, pages).id;
        for i in 0..pages {
            self.vmos
                .write(
                    &mut self.mm,
                    &mut self.jobs,
                    id,
                    i * PAGE,
                    &vec![fill.wrapping_add(i as u8); PAGE as usize],
                )
                .unwrap();
        }
        (id, self.vmo_handle(id, Rights::VMO))
    }
    pub fn job_handle(&mut self, job: JobId, rights: Rights) -> u64 {
        let p = self.us.shared.procs.get(&1).unwrap();
        let mut objs = kcore::ipc::Kobjs::new(&self.us.shared.reg, &mut self.us.sec);
        if self.jobs.heads().obj(job).is_some() {
            return ipc::job_handle_to(
                &mut objs,
                p.handles.held_mut(),
                self.jobs.heads(),
                job,
                rights,
            )
            .unwrap()
            .0;
        }
        if let Some(parent) = self.jobs.heads().parent(job) {
            ipc::job_direct_up(&mut objs, self.jobs.heads(), parent).unwrap();
        }
        self.jobs.retain(job);
        ipc::job_object_create(
            &mut objs,
            p.handles.held_mut(),
            job,
            rights,
            &mut Quota::new(&mut self.jobs, kcore::job::Payer::unpoliced(JobId::ROOT)),
        )
        .unwrap()
        .0
    }

    /// `vmo_read_async` by process 1 (thread 7, priority 3), then its first step: the request's handle.
    pub fn read_async(&mut self, a: [u64; 6]) -> Result<u64, Status> {
        let p = self.us.shared.procs.get(&1).unwrap();
        let made = {
            let mut mem = kcore::vmofam::Single::new(&mut self.mm, &mut self.vmos, &mut self.jobs);
            ksys::aread::create_in(
                &mut kcore::ipc::Kobjs::new(&self.us.shared.reg, &mut self.us.sec),
                (&p.handles, JobId::ROOT),
                &mut mem,
                (7, 3),
                &a,
            )?
        };
        self.live.push((made.handle.0, made.addr));
        self.first(made.addr);
        Ok(made.handle.0)
    }
    /// `vmo_read_async` with its first step **not** run (the request is STEPPING, its creator's): the handle and the record's address.
    pub fn create_only(&mut self, a: [u64; 6]) -> Result<(u64, usize), Status> {
        let p = self.us.shared.procs.get(&1).unwrap();
        let made = {
            let mut mem = kcore::vmofam::Single::new(&mut self.mm, &mut self.vmos, &mut self.jobs);
            ksys::aread::create_in(
                &mut kcore::ipc::Kobjs::new(&self.us.shared.reg, &mut self.us.sec),
                (&p.handles, JobId::ROOT),
                &mut mem,
                (7, 3),
                &a,
            )?
        };
        self.live.push((made.handle.0, made.addr));
        Ok((made.handle.0, made.addr))
    }
    pub fn first(&mut self, addr: usize) {
        let mut mem = kcore::vmofam::Single::new(&mut self.mm, &mut self.vmos, &mut self.jobs);
        ksys::aread::first_step(&mut self.env, &mut mem, addr, true);
    }
    /// Run the steps the enders handed over, in the order `pick` chooses (each step may hand over more).
    pub fn run_steps(&mut self, mut pick: impl FnMut(usize) -> usize) -> usize {
        let mut n = 0;
        loop {
            let mut v = self.env.take_steps();
            if v.is_empty() {
                return n;
            }
            while !v.is_empty() {
                let addr = v.remove(pick(v.len()));
                let mut mem =
                    kcore::vmofam::Single::new(&mut self.mm, &mut self.vmos, &mut self.jobs);
                ksys::aread::step_ended(&mut self.env, &mut mem, &[addr]);
                n += 1;
            }
        }
    }
    pub fn result(&self, h: u64, cap: u64) -> Result<ksys::aread::ResultOut, Status> {
        let p = self.us.shared.procs.get(&1).unwrap();
        ksys::aread::result_in(&self.us.shared.reg, &p.handles, Handle(h), cap)
    }
    pub fn signals(&self, h: u64) -> u32 {
        let p = self.us.shared.procs.get(&1).unwrap();
        ipc::signals_of(&self.us.shared.reg, &p.handles, Handle(h)).unwrap()
    }
    /// The handle closed (the cancel): the destroyed object's body goes to `ksys::aread::close`, as the kernel's `wake::destroyed` does.
    pub fn close(&mut self, h: u64) {
        let p = self.us.shared.procs.get(&1).unwrap();
        p.handles
            .held_mut()
            .close(
                &mut kcore::ipc::Kobjs::new(&self.us.shared.reg, &mut self.us.sec),
                Handle(h),
            )
            .unwrap();
        // (searched from the end: the tests that hold 100,000 requests close the newest first)
        if let Some(at) = self.live.iter().rposition(|&(x, _)| x == h) {
            self.live.remove(at);
        }
        for obj in self.us.objs().take_cleanups() {
            if let ipc::KObj::ReadRequest(r) = obj {
                ksys::aread::close(&mut self.env, r.addr);
            }
        }
    }
    pub fn supply(&mut self, vmo_h: u64, page: u64, src_h: u64) {
        let a = [self.pager, vmo_h, page * PAGE, PAGE, src_h, 0];
        let mut every = ksys::Spaces::every(&self.us.shared.procs).unwrap();
        let (ending, r) = pager_supply(
            &mut self.us,
            &mut every,
            &mut kcore::vmofam::Single::new(&mut self.mm, &mut self.vmos, &mut self.jobs),
            &mut self.tlb,
            1,
            a,
        );
        drop(every);
        r.unwrap();
        if let Some(e) = ending {
            end_waits(&mut self.env, &e);
        }
    }
    pub fn fail(&mut self, vmo_h: u64, page: u64, st: Status) {
        pager_fail(
            &mut self.us,
            &mut kcore::vmofam::Single::new(&mut self.mm, &mut self.vmos, &mut self.jobs),
            &mut self.env,
            1,
            [
                self.pager,
                vmo_h,
                page * PAGE,
                PAGE,
                st.code() as i64 as u64,
                0,
            ],
        )
        .unwrap();
    }
    pub fn usage(&self) -> kcore::job::Usage {
        self.jobs.usage(JobId::ROOT).unwrap()
    }
    pub fn state(&self, addr: usize) -> u64 {
        klock::waitlist::req_at(addr).word().state()
    }
}

/// A job's limits with no limit on anything (the kernel-bytes limit derived, so unlimited without a page limit).
pub fn lim() -> kcore::job::Limits {
    use kcore::job::UNLIMITED;
    kcore::job::Limits {
        processes: UNLIMITED,
        threads: UNLIMITED,
        pages: UNLIMITED,
        jobs: UNLIMITED,
        objects: UNLIMITED,
        ipc_bytes: UNLIMITED,
        kernel_bytes: 0,
        large_pages: UNLIMITED,
        regions: UNLIMITED,
        io_pages: UNLIMITED,
        io_vectors: UNLIMITED,
        deny: 0,
    }
}

pub fn counters() -> [u64; 8] {
    std::array::from_fn(|i| stats::read(i as u64))
}

impl W {
    pub fn vmos_ref(&self, id: u64) -> kcore::aspace::VmoRef {
        self.vmos.vr(id)
    }
    pub fn destroy_pager(&mut self) {
        let p = self.us.shared.procs.get(&1).unwrap();
        p.handles
            .held_mut()
            .close(
                &mut kcore::ipc::Kobjs::new(&self.us.shared.reg, &mut self.us.sec),
                Handle(self.pager),
            )
            .unwrap();
        for obj in self.us.objs().take_cleanups() {
            if let ipc::KObj::Pager(mut b) = obj {
                let end = pager_destroyed(
                    &mut self.env,
                    &mut kcore::vmofam::Single::new(&mut self.mm, &mut self.vmos, &mut self.jobs),
                    &mut b,
                );
                self.env.close_end(end);
            }
        }
    }
}

impl W {
    /// The last reference on VMO `vmo` goes, as the destruction of its object does (`kernel::vmofam::release_vmo`): the release leaves a note (`Vmos::release_last`), and the
    /// notice queue's consumer ends the waits for its pages BAD_HANDLE ([`W::drain_notices`]).
    pub fn destroy_vmo(&mut self, vmo: u64) {
        self.vmos
            .release(&mut self.mm, &mut self.jobs, vmo)
            .unwrap();
        self.drain_notices();
    }
    /// The memory worker's `NOTICE_WORK`: every family's owed notice (a pager VMO that went, a dirty notice) taken and told.
    pub fn drain_notices(&mut self) -> usize {
        let mut n = 0;
        loop {
            let mut mem = kcore::vmofam::Single::new(&mut self.mm, &mut self.vmos, &mut self.jobs);
            if !ksys::pager::pager_send_notice(&mut self.env, &mut mem) {
                return n;
            }
            n += 1;
        }
    }
    pub fn waits(&mut self) -> usize {
        pager_leftovers(&mut self.env).0
    }
}

/// A `MemAccess` over a `Single` that **ends a SNAPSHOT's walk when the second section opens** (the first is the read that met the fence; the second is the read after the
/// step's wait for the walk): the host has no walker thread, so the walk's end is made here, in the section the walker's last would make.
pub struct EndsTheWalk<'a, M: kcore::pagetable::PhysMem> {
    pub inner: kcore::vmofam::Single<'a, M>,
    pub walk: Option<(kcore::aspace::VmoRef, kcore::aspace::VmoRef)>,
    pub opened: usize,
}

impl<M: kcore::pagetable::PhysMem> kcore::vmofam::MemAccess<M> for EndsTheWalk<'_, M> {
    fn hold_nodes(&mut self) -> &mut dyn kcore::hold::HoldNodes {
        self.inner.hold_nodes()
    }
    fn fam_keyed(&mut self, r: kcore::aspace::VmoRef, key: u64) -> kcore::vmofam::Sec<'_, M> {
        self.opened += 1;
        if self.opened == 2 {
            if let Some((src, child)) = self.walk.take() {
                let s = self.inner.family_of(kcore::aspace::VmoRef::NONE);
                s.vmos.snapshot_unfence(s.mm, s.jobs, src, child);
            }
        }
        self.inner.fam_keyed(r, key)
    }
    fn family_of(&mut self, r: kcore::aspace::VmoRef) -> kcore::vmofam::Sec<'_, M> {
        self.inner.family_of(r)
    }
    fn uids(&mut self, n: u64) -> Result<u64, Status> {
        self.inner.uids(n)
    }
    fn fresh(&mut self) -> Result<kcore::vmofam::Sec<'_, M>, Status> {
        self.inner.fresh()
    }
    fn jobs(&mut self) -> &Jobs {
        self.inner.jobs()
    }
    fn ledger(&mut self) -> &mut dyn kcore::job::JobsAt {
        self.inner.ledger()
    }
    fn end(&mut self) {
        self.inner.end()
    }
    fn mm(&mut self) -> &mut kcore::Mm<M> {
        self.inner.mm()
    }
    fn jobs_mm(&mut self) -> (&mut dyn kcore::job::JobsAt, &mut kcore::Mm<M>) {
        self.inner.jobs_mm()
    }
    fn transit(&mut self, delta: i64) {
        self.inner.transit(delta)
    }
    fn notices(&mut self) -> Option<kcore::vmofam::Sec<'_, M>> {
        self.inner.notices()
    }
    fn reclaimable(&mut self) -> Option<kcore::vmofam::Sec<'_, M>> {
        self.inner.reclaimable()
    }
    fn swappable(&mut self) -> Option<kcore::vmofam::Sec<'_, M>> {
        self.inner.swappable()
    }
}

impl W {
    /// A SNAPSHOT with **its fence up** (shallow: VID5): a root of 8 pages (page `p` filled with `0x40 + p`) that has been snapshotted once (so its parent is a hidden node) and then
    /// written on pages 0..4 (`0x10 + p`, its own), and a second SNAPSHOT of those four pages whose frames are staged in the child's index and not filled until the walk ends:
    /// a read of the child is held off (`Fenced`) until `snapshot_unfence`. The source, the child and the handle to the child.
    pub fn fenced_snapshot(&mut self) -> (kcore::aspace::VmoRef, kcore::aspace::VmoRef, u64) {
        use kcore::aspace::ChildMode;
        self.vmos.reserve_one().unwrap();
        let root = self
            .vmos
            .create_in(&mut self.jobs, 8, JobId::ROOT, self.vmos.host_uids(1))
            .unwrap();
        for p in 0..8u64 {
            self.vmos
                .write(
                    &mut self.mm,
                    &mut self.jobs,
                    root.id,
                    p * PAGE,
                    &[0x40 + p as u8],
                )
                .unwrap();
        }
        // (the first SNAPSHOT, whole: the root's parent is a hidden node from now on)
        let first = self.snapshot_step(root, 0, 8, true);
        let _ = first;
        for p in 0..4u64 {
            self.vmos
                .write(
                    &mut self.mm,
                    &mut self.jobs,
                    root.id,
                    p * PAGE,
                    &[0x10 + p as u8],
                )
                .unwrap();
        }
        let child = self.snapshot_step(root, 0, 4, false);
        let _ = ChildMode::Snapshot;
        let ch = self.vmo_handle(child.id, Rights::VMO);
        (root, child, ch)
    }

    /// One SNAPSHOT of `src`'s pages `0 .. pages`: prepared, staged, settled and attached, with its fence up; `end` takes the fence down at once.
    fn snapshot_step(
        &mut self,
        src: kcore::aspace::VmoRef,
        off: u64,
        pages: u64,
        end: bool,
    ) -> kcore::aspace::VmoRef {
        use kcore::aspace::ChildMode;
        self.vmos.reserve_n(2).unwrap();
        let child = self
            .vmos
            .child_prepare_as(
                &mut self.jobs,
                src.id,
                off,
                pages,
                JobId::ROOT,
                ChildMode::Snapshot,
                true,
                self.vmos.host_uids(2),
            )
            .unwrap();
        self.vmos.child_stage(
            &mut self.mm,
            &mut self.jobs,
            (child.id, src.id),
            (off, pages),
        );
        self.vmos.child_settle(
            &mut self.mm,
            &mut self.jobs,
            (child.id, src.id),
            (off, pages),
        );
        self.vmos
            .child_attach_paid(
                &mut self.jobs,
                child.id,
                src.id,
                off,
                pages,
                ChildMode::Snapshot,
            )
            .unwrap();
        self.vmos.snapshot_fence(src.id, child.id);
        if end {
            self.vmos
                .snapshot_unfence(&mut self.mm, &mut self.jobs, src, child);
        }
        child
    }

    /// `vmo_read_async`, whose first step runs over a `MemAccess` that ends the SNAPSHOT walk `(src, child)` when the step has waited for it: the request's handle, the record's
    /// address, and how many times the step waited for the walk.
    pub fn read_async_over_a_walk(
        &mut self,
        a: [u64; 6],
        walk: (kcore::aspace::VmoRef, kcore::aspace::VmoRef),
    ) -> (u64, usize, usize) {
        let p = self.us.shared.procs.get(&1).unwrap();
        let made = {
            let mut mem = kcore::vmofam::Single::new(&mut self.mm, &mut self.vmos, &mut self.jobs);
            ksys::aread::create_in(
                &mut kcore::ipc::Kobjs::new(&self.us.shared.reg, &mut self.us.sec),
                (&p.handles, JobId::ROOT),
                &mut mem,
                (7, 3),
                &a,
            )
            .unwrap()
        };
        self.live.push((made.handle.0, made.addr));
        let before = self.env.fences;
        let mut mem = EndsTheWalk {
            inner: kcore::vmofam::Single::new(&mut self.mm, &mut self.vmos, &mut self.jobs),
            walk: Some(walk),
            opened: 0,
        };
        ksys::aread::first_step(&mut self.env, &mut mem, made.addr, true);
        (made.handle.0, made.addr, self.env.fences - before)
    }

    /// `vmo_read_async` whose first step runs over a `MemAccess` that counts the sections it opens: the request's handle and the number of sections the step took (AVR2: the
    /// launch-rate fix pins how many a read takes).
    pub fn read_async_counting(&mut self, a: [u64; 6]) -> (u64, usize) {
        let p = self.us.shared.procs.get(&1).unwrap();
        let made = {
            let mut mem = kcore::vmofam::Single::new(&mut self.mm, &mut self.vmos, &mut self.jobs);
            ksys::aread::create_in(
                &mut kcore::ipc::Kobjs::new(&self.us.shared.reg, &mut self.us.sec),
                (&p.handles, JobId::ROOT),
                &mut mem,
                (7, 3),
                &a,
            )
            .unwrap()
        };
        self.live.push((made.handle.0, made.addr));
        let mut mem = EndsTheWalk {
            inner: kcore::vmofam::Single::new(&mut self.mm, &mut self.vmos, &mut self.jobs),
            walk: None,
            opened: 0,
        };
        ksys::aread::first_step(&mut self.env, &mut mem, made.addr, true);
        (made.handle.0, mem.opened)
    }
}
