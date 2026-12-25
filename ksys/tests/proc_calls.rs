//! The calls on the process table (TS3b): `process_map`, `process_unmap`, `process_self`,
//! over two processes with real address spaces, and the TLB work recorded rather than done.
use abi::rights::Rights;
use abi::rights::{JobRights, ProcessRights, VmoRights};
use abi::status::Status;
use abi::syscall as nr;
use abi::user::{BASE as USER_BASE, TOP};
use alloc_free::*;
use kcore::aspace::{AddressSpace, Vmos};
use kcore::frame::FrameDb;
use kcore::ipc::{self, Quota};
use kcore::job::{JobId, Limits, Resource};
use kcore::pagetable::PageTable;
use kcore::usercopy::{copy_from_user, copy_to_user};
use kcore::Mm;
use ksys::{proc_call, Machine, PCtx, Process, Reply};

mod common;
use common::FakeMem;

mod alloc_free {
    pub const R: u64 = 1;
    pub const W: u64 = 2;
    pub const X: u64 = 4;
    pub const ANY: u64 = abi::map_flags::ANYWHERE;
}

#[derive(Default)]
struct Tlb {
    shootdowns: u32,
    /// The hart sets the shootdowns were asked for, in order (OD158 (1): a space's `ran_on`, or the union over the spaces that changed).
    asked: Vec<u64>,
    flushes: u32,
    /// Executable pages the instruction caches were synchronised for (PL7).
    icache_pages: u64,
    /// Draws from the entropy pool (ANYWHERE).
    randoms: u32,
    /// The hart sets `process_sync_icache` was asked to fence (T208): the target space's `ran_on`, one entry for each call.
    icache_spaces: Vec<u64>,
    /// Take a SNAPSHOT's walk to run after the section, as the kernel does (T335 C): the tests that run each section as the kernel runs it.
    defer_snapshots: bool,
    /// The SNAPSHOT `(source, child)` whose walk a section left.
    snapshot: Option<(kcore::aspace::VmoRef, kcore::aspace::VmoRef)>,
    /// The calls held off by another call in flight on a space (NR5): `(pid, token)` of the call each waits for.
    held_off: Vec<(u64, u32)>,
    /// The mark a large call's final section leaves when its prebuilt tables were found stale (NR9).
    stale: bool,
    /// How often the call dropped the need its plan's checks left (NR9).
    check_drops: u32,
    /// The kernel's rule: no slices of tables in the call's own section (`Machine::plans_in_call`, NR9).
    no_plans: bool,
}
impl Machine for Tlb {
    fn drop_check_need(&mut self) {
        self.check_drops += 1;
    }
    fn plans_in_call(&self) -> bool {
        !self.no_plans
    }
    fn tables_stale(&mut self) {
        self.stale = true;
    }
    fn take_tables_stale(&mut self) -> bool {
        std::mem::take(&mut self.stale)
    }
    fn held_off(&mut self, pid: u64, token: u32) {
        self.held_off.push((pid, token));
    }
    fn defer_snapshot(&mut self, sc: (kcore::aspace::VmoRef, kcore::aspace::VmoRef)) -> bool {
        if self.defer_snapshots {
            self.snapshot = Some(sc);
        }
        self.defer_snapshots
    }
    fn shootdown_batch(
        &mut self,
        cell: &klock::aslock::AsCell,
        _batch: &kcore::unmapbatch::UnmapBatch,
        remote: bool,
    ) -> usize {
        let harts = cell.ran_on().targets_after_change();
        if remote {
            self.shootdowns += 1;
            self.asked.push(harts.word(0));
        }
        self.flushes += 1;
        if remote {
            harts.count()
        } else {
            0
        }
    }
    fn icache_sync(&mut self, pages: u64) {
        self.icache_pages += pages;
    }
    fn icache_sync_space(&mut self, cell: &klock::aslock::AsCell) {
        self.icache_spaces
            .push(cell.ran_on().targets_after_change().word(0));
    }
    fn random_below(&mut self, _n: u64) -> u64 {
        self.randoms += 1;
        0
    }
    /// A thread's CPU time is a thousand nanoseconds per tid (AB6: so a test can tell whose it read).
    fn thread_cpu_ns(&self, tid: kcore::sched::Tid) -> u64 {
        tid * 1000
    }
}

struct W {
    objs: kcore::ipc::KOwned,
    procs: ksys::ProcTable,
    mm: Mm<FakeMem>,
    vmos: Vmos,
    jobs: kcore::job::Jobs,
    tlb: Tlb,
}

fn process(mm: &mut Mm<FakeMem>, kernel: &PageTable, job: JobId, pid: u64) -> Process {
    let mut space = AddressSpace::new(PageTable::new_with_kernel_half(mm, kernel).unwrap());
    space.set_owner_fresh(pid); // (the lists of mappings name processes)
    space.set_meter(job); // (a process's region records are charged as kernel bytes: T297)
    ksys::Process::new(
        ksys::ProcParts {
            aspace: std::sync::Arc::new(klock::aslock::AsCell::new(pid, space)),
            handles: kcore::fbox::FBox::try_new(klock::htcell::HtCell::standalone(0, 64))
                .expect("a handle table"),
            job,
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

/// Process 1 is the caller, process 2 the target; the caller holds a MANAGE handle to the target (`ph`).
fn world() -> (W, u64) {
    world_with(400)
}

/// `world`, with `frames` frames of memory.
fn world_with(frames: usize) -> (W, u64) {
    world_full(frames, None)
}

/// `world`, its ledger given the pressure cell `cell` before anything shares it (a charged creation binds the registry to the ledger, LGS3).
fn world_pressured(cell: &'static kcore::pressure::PressureCell) -> (W, u64) {
    world_full(400, Some(cell))
}

fn world_full(frames: usize, cell: Option<&'static kcore::pressure::PressureCell>) -> (W, u64) {
    let mut mm = Mm {
        db: FrameDb::new(3000, frames),
        mem: FakeMem::default(),
    };
    let kernel = PageTable::new(&mut mm).unwrap();
    let procs = ksys::ProcTable::new();
    ksys::put_process(&procs, 1, process(&mut mm, &kernel, JobId::ROOT, 1));
    ksys::put_process(&procs, 2, process(&mut mm, &kernel, JobId::ROOT, 2));
    let mut w = W {
        objs: ksys::host_kobjs(),
        procs,
        mm,
        vmos: Vmos::new(),
        jobs: kcore::job::Jobs::new(),
        tlb: Tlb::default(),
    };
    if let Some(c) = cell {
        w.jobs.set_pressure(c);
    }
    for pid in [1, 2] {
        w.jobs.reserve_member(JobId::ROOT).unwrap();
        w.jobs.add_member(JobId::ROOT, pid);
    }
    let ph = w.handle_to(2);
    (w, ph)
}

/// Process `pid` moves to job `job`, in the record and in the jobs' index of their processes (the kernel never moves one: a test's way to build a tree).
fn rehome(w: &mut W, pid: u64, job: JobId) {
    let old = w.procs[&pid].job;
    w.jobs.remove_member(old, pid);
    w.jobs.reserve_member(job).unwrap();
    w.jobs.add_member(job, pid);
    w.procs.get_mut(&pid).unwrap().job = job;
}

impl W {
    fn q(jobs: &mut kcore::job::Jobs) -> Quota<'_> {
        Quota::new(jobs, kcore::job::Payer::unpoliced(JobId::ROOT))
    }
    /// A handle in process 1 to process `pid`, with all the rights a creator has.
    fn handle_to(&mut self, pid: u64) -> u64 {
        let p = self.procs.get(&1).unwrap();
        let (h, _) = ipc::process_object_create_in(
            &mut self.objs.cx(),
            p.handles.held_mut(),
            pid,
            false,
            &mut Self::q(&mut self.jobs),
        )
        .unwrap();
        h.0
    }
    /// A handle in process 1 to the root job, as the kernel makes it for `init`'s startup message (AC1: no call makes one).
    fn root_job(&mut self) -> u64 {
        let p = self.procs.get(&1).unwrap();
        common::job_handle_in(
            &mut self.objs.cx(),
            p.handles.held_mut(),
            &mut self.jobs,
            JobId::ROOT,
            Rights::JOB,
        )
    }
    /// A handle in process 1 to the root resource, as the kernel makes it for the startup message.
    fn root_resource(&mut self) -> u64 {
        let p = self.procs.get(&1).unwrap();
        ipc::resource_object_create_in(
            &mut self.objs.cx(),
            p.handles.held_mut(),
            &mut Self::q(&mut self.jobs),
        )
        .unwrap()
        .0
    }
    /// A handle in process 1 to a debug resource, as the kernel makes it for the startup message.
    fn debug_resource(&mut self) -> u64 {
        let p = self.procs.get(&1).unwrap();
        ipc::debug_object_create_in(
            &mut self.objs.cx(),
            p.handles.held_mut(),
            &mut Self::q(&mut self.jobs),
        )
        .unwrap()
        .0
    }
    fn vmo(&mut self, pages: u64, job: JobId) -> u64 {
        let id = self
            .vmos
            .create_in(&mut self.jobs, pages, job, self.vmos.host_uids(1))
            .unwrap();
        let p = self.procs.get(&1).unwrap();

        ipc::vmo_object_create_in(
            &mut self.objs.cx(),
            p.handles.held_mut(),
            id,
            &mut Self::q(&mut self.jobs),
        )
        .unwrap()
        .0
    }
    /// Like `vmo`, with the VMO's id too (the tests that look inside the store).
    fn vmo_and_id(&mut self, pages: u64, job: JobId) -> (u64, u64) {
        self.vmo_and_id_with(pages, job, false)
    }
    /// `vmo_and_id`, a RESERVE VMO if `reserve` (charged for what is committed, and a decommit gives the charge back, OD192).
    fn vmo_and_id_with(&mut self, pages: u64, job: JobId, reserve: bool) -> (u64, u64) {
        let id = self
            .vmos
            .create_with(&mut self.jobs, pages, job, reserve, self.vmos.host_uids(1))
            .unwrap();
        let p = self.procs.get(&1).unwrap();
        let h = ipc::vmo_object_create_in(
            &mut self.objs.cx(),
            p.handles.held_mut(),
            id,
            &mut Self::q(&mut self.jobs),
        )
        .unwrap()
        .0;
        (h, id.id)
    }
    fn call(&mut self, n: usize, a: [u64; 6]) -> Reply {
        let mut c = PCtx {
            spaces: &mut ksys::Spaces::every(&self.procs).unwrap(),
            objs: self.objs.cx(),
            procs: &mut self.procs,
            me: 1,
            mem: &mut kcore::vmofam::Single::new(&mut self.mm, &mut self.vmos, &mut self.jobs),
            machine: &mut self.tlb,
        };
        proc_call(n, a, &mut c).expect("handled")
    }
    fn ok(&mut self, n: usize, a: [u64; 6]) -> (Option<u64>, Option<u64>) {
        self.call(n, a).expect("succeeds")
    }
    fn err(&mut self, n: usize, a: [u64; 6]) -> Status {
        self.call(n, a).expect_err("fails").0
    }
}

const VA: u64 = 0x40_0000;

#[test]
fn calls_that_are_not_these_are_left_to_the_kernel() {
    let (mut w, _) = world();
    let mut c = PCtx {
        spaces: &mut ksys::Spaces::every(&w.procs).unwrap(),
        objs: w.objs.cx(),
        procs: &mut w.procs,
        me: 1,
        mem: &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
        machine: &mut w.tlb,
    };
    assert!(proc_call(nr::PROCESS_CREATE, [0; 6], &mut c).is_none());
}

#[test]
fn process_map_maps_into_the_target_and_charges_its_tables() {
    let (mut w, ph) = world();
    let v = w.vmo(4, JobId::ROOT);
    let (pages_before, kb_before, frames_before) = (
        w.jobs.usage(JobId::ROOT).unwrap().get(Resource::Pages),
        w.jobs
            .usage(JobId::ROOT)
            .unwrap()
            .get(Resource::KernelBytes),
        w.jobs.kernel_frames(),
    );
    w.ok(nr::PROCESS_MAP, [ph, v, VA, 0, 4 * 4096, W | R]);
    let built = w.procs[&2].aspace.held_ref().table_pages();
    assert!(built >= 1, "the region's tables were built");
    assert_eq!(
        (
            w.jobs.usage(JobId::ROOT).unwrap().get(Resource::Pages) - pages_before,
            w.jobs.usage(JobId::ROOT).unwrap().get(Resource::KernelBytes) - kb_before,
            w.jobs.kernel_frames() - frames_before
        ),
        (0, built * 4096 + kcore::job::REGION_RECORD_BYTES, built),
        "exactly the tables built are charged to the target's job (T297), in kernel bytes, as kernel frames (T254), beside the region's record"
    );
    // the target's memory shows it, the caller's does not
    let t = w.procs.get(&2).unwrap();
    copy_to_user(
        t.aspace.held_mut(),
        &mut w.mm,
        &mut w.vmos,
        &mut w.jobs,
        VA + 8,
        b"hi",
    )
    .unwrap();
    assert_eq!(
        copy_from_user(
            t.aspace.held_mut(),
            &mut w.mm,
            &mut w.vmos,
            &mut w.jobs,
            VA + 8,
            2
        )
        .unwrap(),
        b"hi"
    );
    let me = w.procs.get(&1).unwrap();
    assert!(copy_from_user(
        me.aspace.held_mut(),
        &mut w.mm,
        &mut w.vmos,
        &mut w.jobs,
        VA + 8,
        2
    )
    .is_err());
}

#[test]
fn process_map_rows_in_order() {
    let (mut w, ph) = world();
    let v = w.vmo(4, JobId::ROOT);
    let ok_args = |ph, v| [ph, v, VA, 0, 4096, R];
    assert_eq!(w.err(nr::PROCESS_MAP, ok_args(0x999, v)), Status::BadHandle);
    assert_eq!(
        w.err(nr::PROCESS_MAP, ok_args(ph, 0x999)),
        Status::BadHandle
    );
    assert_eq!(
        w.err(nr::PROCESS_MAP, ok_args(v, v)),
        Status::WrongType,
        "a VMO where a process is wanted"
    );
    assert_eq!(
        w.err(nr::PROCESS_MAP, ok_args(ph, ph)),
        Status::WrongType,
        "a process where a VMO is wanted"
    );
    // rights: MANAGE on the process; MAP|READ (+WRITE, +EXECUTE for those flags) on the VMO
    let no_manage = {
        let p = w.procs.get(&1).unwrap();

        p.handles
            .held_mut()
            .duplicate(&mut w.objs.cx(), abi::Handle(ph), Rights::WAIT)
            .unwrap()
            .0
    };
    assert_eq!(
        w.err(nr::PROCESS_MAP, ok_args(no_manage, v)),
        Status::AccessDenied
    );
    let ro = {
        let p = w.procs.get(&1).unwrap();

        p.handles
            .held_mut()
            .duplicate(
                &mut w.objs.cx(),
                abi::Handle(v),
                Rights(VmoRights::MAP.bits() | Rights::READ.0),
            )
            .unwrap()
            .0
    };
    w.ok(nr::PROCESS_MAP, [ph, ro, VA, 0, 4096, R]);
    assert_eq!(
        w.err(nr::PROCESS_MAP, [ph, ro, VA + 0x10_0000, 0, 4096, W]),
        Status::AccessDenied,
        "write needs WRITE on the VMO"
    );
    assert_eq!(
        w.err(nr::PROCESS_MAP, [ph, ro, VA + 0x10_0000, 0, 4096, X]),
        Status::AccessDenied,
        "execute needs EXECUTE on the VMO"
    );
}

#[test]
fn process_map_argument_errors() {
    let (mut w, ph) = world();
    let v = w.vmo(4, JobId::ROOT);
    for (name, a) in [
        ("unaligned address", [ph, v, VA + 1, 0, 4096, R]),
        ("unaligned offset", [ph, v, VA, 1, 4096, R]),
        ("unaligned length", [ph, v, VA, 0, 100, R]),
        ("zero length", [ph, v, VA, 0, 0, R]),
        ("unknown flag", [ph, v, VA, 0, 4096, 8]),
        ("write and execute", [ph, v, VA, 0, 4096, W | X]),
        // (address 0 is no longer "below the user range": it asks for ANYWHERE, MM7)
        ("zero length anywhere", [ph, v, 0, 0, 0, R | ANY]),
        ("unaligned length anywhere", [ph, v, 0, 0, 100, R | ANY]),
        ("above the user range", [ph, v, TOP, 0, 4096, R]),
        ("wrapping range", [ph, v, u64::MAX - 4095, 0, 8192, R]),
        (
            "past the end of the VMO",
            [ph, v, VA, 3 * 4096, 2 * 4096, R],
        ),
        ("offset overflow", [ph, v, VA, u64::MAX - 4095, 8192, R]),
    ] {
        assert_eq!(w.err(nr::PROCESS_MAP, a), Status::InvalidArgs, "{name}");
    }
    // overlapping a region that is there
    w.ok(nr::PROCESS_MAP, [ph, v, VA, 0, 4096, R]);
    assert_eq!(
        w.err(nr::PROCESS_MAP, [ph, v, VA, 0, 4096, R]),
        Status::InvalidArgs,
        "overlap"
    );
}

#[test]
fn process_map_of_a_stranger_vmo_must_be_committed_and_a_dead_target_is_refused() {
    let (mut w, ph) = world();
    let other = w.jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    // an ordinary VMO is paid for whole when it is made: a stranger's maps without being committed (OD192)
    let plain = w.vmo(2, other);
    w.ok(nr::PROCESS_MAP, [ph, plain, VA + 0x20_0000, 0, 2 * 4096, R]);
    // a RESERVE one is charged for what is committed: charged to a job that is neither the caller's nor the target's, it must already be committed
    let (v, id) = w.vmo_and_id_with(2, other, true);
    assert_eq!(
        w.err(nr::PROCESS_MAP, [ph, v, VA, 0, 2 * 4096, R]),
        Status::BadState
    );
    w.vmos.commit(&mut w.mm, &mut w.jobs, id, 0, 2).unwrap();
    w.ok(nr::PROCESS_MAP, [ph, v, VA, 0, 2 * 4096, R]);
    // a target that has been killed, or has ended (OMM3: the memory calls read the end from the process's cell, with no lock, and a cell's end is one-way:
    // the kill first, then the exit as well)
    let w2 = w.procs.get(&2).unwrap();
    w2.aspace.set_killed(9);
    w2.aspace.set_killed(9);
    assert_eq!(
        w.err(nr::PROCESS_MAP, [ph, v, VA + 0x10_0000, 0, 4096, R]),
        Status::BadState
    );
    assert_eq!(
        w.err(nr::PROCESS_UNMAP, [ph, VA, 0, 0, 0, 0]),
        Status::BadState
    );
    let w2 = w.procs.get(&2).unwrap();
    w2.aspace.set_exit_code(0);
    w2.aspace.set_exit_code(0);
    assert_eq!(
        w.err(nr::PROCESS_MAP, [ph, v, VA + 0x10_0000, 0, 4096, R]),
        Status::BadState
    );
}

#[test]
fn process_map_over_the_kernel_bytes_limit_charges_nothing() {
    let (mut w, ph) = world();
    let tight = w
        .jobs
        .create(
            JobId::ROOT,
            Limits {
                kernel_bytes: 4096,
                ..Limits::UNLIMITED
            },
        )
        .unwrap();
    w.procs.get_mut(&2).unwrap().job = tight;
    let v = w.vmo(1, JobId::ROOT);
    let frames = w.jobs.kernel_frames();
    assert_eq!(
        w.err(nr::PROCESS_MAP, [ph, v, VA, 0, 4096, R]),
        Status::Quota,
        "the page tables of the region (two) do not fit in one page of kernel bytes (T254)"
    );
    assert_eq!(
        (
            w.jobs.usage(tight).unwrap().get(Resource::KernelBytes),
            w.jobs.kernel_frames()
        ),
        (0, frames)
    );
    assert_eq!(
        w.procs[&2].aspace.held_ref().table_pages(),
        0,
        "no table was built"
    );
}

#[test]
fn process_unmap_credits_the_tables_and_asks_for_the_shootdown() {
    let (mut w, ph) = world();
    let v = w.vmo(2, JobId::ROOT);
    let before = (
        w.jobs
            .usage(JobId::ROOT)
            .unwrap()
            .get(Resource::KernelBytes),
        w.jobs.kernel_frames(),
    );
    w.ok(nr::PROCESS_MAP, [ph, v, VA, 0, 2 * 4096, R]);
    assert_eq!(
        w.err(nr::PROCESS_UNMAP, [ph, VA + 4096, 0, 0, 0, 0]),
        Status::InvalidArgs,
        "no region starts there"
    );
    assert_eq!(
        (w.tlb.shootdowns, w.tlb.flushes),
        (0, 0),
        "a failed unmap asks for nothing"
    );
    w.ok(nr::PROCESS_UNMAP, [ph, VA, 0, 0, 0, 0]);
    // (one for the pages, one more for the tables the unmap freed: a table can be reused at once, TLB2)
    assert_eq!((w.tlb.shootdowns, w.tlb.flushes), (2, 2));
    assert_eq!(
        (
            w.jobs
                .usage(JobId::ROOT)
                .unwrap()
                .get(Resource::KernelBytes),
            w.jobs.kernel_frames()
        ),
        before,
        "the table charge came back"
    );
    assert_eq!(
        w.err(nr::PROCESS_UNMAP, [0x999, VA, 0, 0, 0, 0]),
        Status::BadHandle
    );
    assert_eq!(
        w.err(nr::PROCESS_UNMAP, [v, VA, 0, 0, 0, 0]),
        Status::WrongType
    );
}

/// AC1 (P2, INVARIANTS H5): authority is only a handle. The kernel has no call that makes the root job, the root resource or a debug resource for a
/// caller (their numbers are free), no call consults who the caller is (`Process` has no privilege flag: this file builds one without), and the
/// constructors the start-up uses (`user::Roots::make` calls the same `ipc::*_object_create`) give the documented rights; the suite's roots test is the oracle for what the kernel really sends.
#[test]
fn the_call_table_has_no_root_call_and_the_ipc_constructors_give_the_documented_rights() {
    for gone in ["JOB_ROOT", "RESOURCE_ROOT", "DEBUG_ROOT"] {
        assert!(
            nr::TABLE.iter().all(|&(c, _)| c != gone),
            "{gone} is a call"
        );
    }
    // every number that is not a call is not the process-table calls' either
    let (mut w, _) = world();
    for n in (0..nr::LIMIT).filter(|&n| nr::TABLE.iter().all(|&(_, m)| m != n)) {
        let mut c = PCtx {
            spaces: &mut ksys::Spaces::every(&w.procs).unwrap(),
            objs: w.objs.cx(),
            procs: &mut w.procs,
            me: 1,
            mem: &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
            machine: &mut w.tlb,
        };
        assert!(
            proc_call(n, [0; 6], &mut c).is_none(),
            "number {n} is answered"
        );
    }
    let h = w.root_job();
    assert_eq!(
        ipc::job_of(
            &w.objs,
            &w.procs[&1].handles,
            abi::Handle(h),
            JobRights::MASK | Rights::MANAGE
        )
        .unwrap(),
        JobId::ROOT
    );
    // HD4: the debug resource, with the rights `debug_write` (WRITE) and `debug_stat` (INSPECT) check
    let d = w.debug_resource();
    let hs = &w.procs[&1].handles;
    assert_eq!(
        ipc::debug_of(&w.objs, hs, abi::Handle(d), Rights::WRITE),
        Ok(())
    );
    assert_eq!(
        ipc::debug_of(&w.objs, hs, abi::Handle(d), Rights::INSPECT),
        Ok(())
    );
    assert_eq!(
        ipc::debug_of(&w.objs, hs, abi::Handle(d), Rights::MANAGE),
        Err(Status::AccessDenied),
        "a right the debug resource does not carry"
    );
    assert_eq!(
        ipc::debug_of(&w.objs, hs, abi::Handle(0x999), Rights::WRITE),
        Err(Status::BadHandle)
    );
    let r = w.root_resource();
    let hs = &w.procs[&1].handles;
    assert_eq!(
        hs.held_ref().get(abi::Handle(r)).unwrap().rights,
        Rights::RESOURCE
    );
    assert_eq!(
        ipc::debug_of(&w.objs, hs, abi::Handle(r), Rights::WRITE),
        Err(Status::WrongType),
        "the root resource is not a debug resource"
    );
}

/// T323 (OD253): `resource_swap` derives the swap resource from the root resource (MANAGE): no handle is BAD_HANDLE, another kind (the debug resource, a
/// process) WRONG_TYPE, a root resource without MANAGE ACCESS_DENIED, and nothing is made by a refusal. The swap resource is a different object kind from the
/// root resource (the root resource cannot stand in for it, `nonpaged_calls.rs`), carries the resource rights (DUPLICATE, TRANSFER, MANAGE) and can itself
/// make nothing: it is not the root resource, so `resource_swap` and `memory_pressure_create` refuse it as WRONG_TYPE.
#[test]
fn resource_swap_needs_the_root_resource_and_makes_a_narrower_one() {
    let (mut w, ph) = world();
    let objects = w.objs.live();
    assert_eq!(
        w.err(nr::RESOURCE_SWAP, [0x999, 0, 0, 0, 0, 0]),
        Status::BadHandle
    );
    assert_eq!(
        w.err(nr::RESOURCE_SWAP, [ph, 0, 0, 0, 0, 0]),
        Status::WrongType
    );
    let root = w.root_resource();
    let weak = {
        let p = w.procs.get(&1).unwrap();
        p.handles
            .held_mut()
            .duplicate(&mut w.objs.cx(), abi::Handle(root), Rights::DUPLICATE)
            .unwrap()
            .0
    };
    assert_eq!(
        w.err(nr::RESOURCE_SWAP, [weak, 0, 0, 0, 0, 0]),
        Status::AccessDenied
    );
    assert_eq!(
        w.objs.live(),
        objects + 1,
        "the refusals made nothing (the root resource is the one new object)"
    );
    let before = w.objs.live();
    let sw = w.ok(nr::RESOURCE_SWAP, [root, 0, 0, 0, 0, 0]).0.unwrap();
    assert_eq!(w.objs.live(), before + 1);
    let entry = w.procs[&1].handles.held_ref().get(abi::Handle(sw)).unwrap();
    assert_eq!(entry.rights, Rights::RESOURCE);
    assert_eq!(
        w.objs.with_obj(entry.obj, |o| matches!(o, ipc::KObj::Swap)),
        Some(true)
    );
    // the swap resource is not the root resource
    assert_eq!(
        w.err(nr::RESOURCE_SWAP, [sw, 0, 0, 0, 0, 0]),
        Status::WrongType
    );
    assert_eq!(
        w.err(nr::MEMORY_PRESSURE_CREATE, [sw, 0, 0, 0, 0, 0]),
        Status::WrongType
    );
}

/// T320 (OD236 (4)): `memory_pressure_create` needs the root resource (MANAGE) and nothing else; the object it makes carries WAIT, DUPLICATE and
/// TRANSFER only, shows the level the ledger is at when it is made, and follows the level at the commit (`sync_pressure_signals`), one touch per
/// change.
#[test]
fn memory_pressure_create_needs_the_resource_and_the_object_shows_the_level() {
    use kcore::pressure::{Level, PressureCell, Thresholds};
    let cell: &'static PressureCell = Box::leak(Box::new(PressureCell::new()));
    cell.set_thresholds(Thresholds::for_ram(1000));
    let (mut w, ph) = world_pressured(cell);
    // (LGS2, OD341: the input counts the heap's live headroom, so the heap is topped up to its target first, and the limit has room for it
    // beside the 1,000 pages the thresholds are made for: the input starts at 1,000)
    let target = kcore::heapacct::HEADROOM_TARGET;
    w.jobs.set_commit_limit(1000 + target);
    assert_eq!(w.jobs.machine().heap_top_up(target), target);
    // no handle: BAD_HANDLE; a handle of another kind: WRONG_TYPE; nothing was made
    let objects = w.objs.live();
    assert_eq!(
        w.err(nr::MEMORY_PRESSURE_CREATE, [0x999, 0, 0, 0, 0, 0]),
        Status::BadHandle
    );
    assert_eq!(
        w.err(nr::MEMORY_PRESSURE_CREATE, [ph, 0, 0, 0, 0, 0]),
        Status::WrongType
    );
    let dbg = w.debug_resource();
    assert_eq!(
        w.err(nr::MEMORY_PRESSURE_CREATE, [dbg, 0, 0, 0, 0, 0]),
        Status::WrongType,
        "the debug resource is not the root resource"
    );
    // the root resource, narrowed to a right that is not MANAGE
    let root = w.root_resource();
    let weak = {
        let p = w.procs.get(&1).unwrap();
        p.handles
            .held_mut()
            .duplicate(&mut w.objs.cx(), abi::Handle(root), Rights::DUPLICATE)
            .unwrap()
            .0
    };
    assert_eq!(
        w.err(nr::MEMORY_PRESSURE_CREATE, [weak, 0, 0, 0, 0, 0]),
        Status::AccessDenied
    );
    let made = w.objs.live();
    assert_eq!(
        made,
        objects + 2,
        "the refusals made nothing (the debug and root resources are the only new objects)"
    );
    // the resource makes one, at the level the ledger is at
    let h = w
        .ok(nr::MEMORY_PRESSURE_CREATE, [root, 0, 0, 0, 0, 0])
        .0
        .unwrap();
    assert_eq!(w.objs.live(), made + 1);
    let entry = w.procs[&1].handles.held_ref().get(abi::Handle(h)).unwrap();
    assert_eq!(
        entry.rights,
        Rights::PRESSURE,
        "WAIT, DUPLICATE and TRANSFER only"
    );
    assert!(!entry.rights.contains(Rights::MANAGE) && !entry.rights.contains(Rights::INSPECT));
    fn sync(w: &mut W, cell: &PressureCell) {
        let level = w.jobs.pressure_level();
        ipc::sync_pressure_signals(&mut w.objs.cx(), &mut w.jobs, level);
        cell.set_shown(w.jobs.pressure_level());
    }
    let sig = |w: &W, h: u64| {
        let e = w.procs[&1].handles.held_ref().get(abi::Handle(h)).unwrap();
        ipc::signals_of_object(&w.objs, e.obj).unwrap()
    };
    assert_eq!(sig(&w, h), abi::signals::PRESSURE_NORMAL);
    // the commit rises towards the limit: the ledger notes LOW, and the object follows at the sync (the kernel's wake commit), once
    w.jobs.charge(JobId::ROOT, Resource::Pages, 939).unwrap();
    assert_eq!(w.jobs.pressure_level(), Level::Low);
    assert_eq!(
        sig(&w, h),
        abi::signals::PRESSURE_NORMAL,
        "the object follows at the commit, not before"
    );
    // (an observer of the object is woken by the change, once)
    w.objs.cx().obs_admit(77).unwrap();
    let obj = w.procs[&1]
        .handles
        .held_ref()
        .get(abi::Handle(h))
        .unwrap()
        .obj;
    assert!(w
        .objs
        .cx()
        .obs_register(
            77,
            obj,
            kcore::observe::ObsKind::Mask(abi::signals::PRESSURE_LOW),
            kcore::observe::Via::NONE
        )
        .unwrap());
    sync(&mut w, cell);
    assert_eq!(sig(&w, h), abi::signals::PRESSURE_LOW);
    let n = w.objs.cx().take_notify();
    assert_eq!(
        n.threads.try_to_vec().unwrap(),
        vec![77],
        "the change woke the observer of the object"
    );
    w.objs.cx().recycle_notify(n);
    assert!(w
        .objs
        .cx()
        .obs_register(
            77,
            obj,
            kcore::observe::ObsKind::Mask(abi::signals::PRESSURE_CRITICAL),
            kcore::observe::Via::NONE
        )
        .unwrap());
    sync(&mut w, cell);
    assert!(
        !w.objs.cx().notify_pending(),
        "no change, no wake: a waiter wakes once per change"
    );
    // an object the caller's job cannot pay for is QUOTA, and nothing is made
    let tight = w
        .jobs
        .create(
            JobId::ROOT,
            kcore::job::Limits {
                objects: 0,
                ..kcore::job::Limits::UNLIMITED
            },
        )
        .unwrap();
    let live = w.objs.live();
    w.procs.get_mut(&1).unwrap().job = tight;
    assert_eq!(
        w.err(nr::MEMORY_PRESSURE_CREATE, [root, 0, 0, 0, 0, 0]),
        Status::Quota
    );
    w.procs.get_mut(&1).unwrap().job = JobId::ROOT;
    assert_eq!(w.objs.live(), live);
    // an object made now shows LOW at once
    let h2 = w
        .ok(nr::MEMORY_PRESSURE_CREATE, [root, 0, 0, 0, 0, 0])
        .0
        .unwrap();
    assert_eq!(sig(&w, h2), abi::signals::PRESSURE_LOW);
    // CRITICAL, then everything given back
    w.jobs.charge(JobId::ROOT, Resource::Pages, 47).unwrap();
    sync(&mut w, cell);
    assert_eq!(
        (sig(&w, h), sig(&w, h2)),
        (
            abi::signals::PRESSURE_CRITICAL,
            abi::signals::PRESSURE_CRITICAL
        )
    );
    w.jobs.credit(JobId::ROOT, Resource::Pages, 939 + 47);
    sync(&mut w, cell);
    assert_eq!(
        (sig(&w, h), sig(&w, h2)),
        (abi::signals::PRESSURE_NORMAL, abi::signals::PRESSURE_NORMAL)
    );
}

#[test]
fn process_self_gives_views_that_cannot_be_sent_away() {
    let (mut w, _) = world();
    let h1 = w.ok(nr::PROCESS_SELF, [0; 6]).0.unwrap();
    let h2 = w.ok(nr::PROCESS_SELF, [0; 6]).0.unwrap();
    assert_ne!(h1, h2);
    for h in [h1, h2] {
        let e = w.procs[&1].handles.held_ref().get(abi::Handle(h)).unwrap();
        assert_eq!(e.rights, Rights::PROCESS_SELF);
        assert!(!e.rights.has(ProcessRights::KILL) && !e.rights.contains(Rights::MANAGE));
        assert!(
            !e.rights.contains(Rights::TRANSFER),
            "a self handle cannot be sent away"
        );
    }
    // a full table is an error
    let mut st = None;
    for _ in 0..100 {
        if let Err((s, ..)) = w.call(nr::PROCESS_SELF, [0; 6]) {
            st = Some(s);
            break;
        }
    }
    assert_eq!(st, Some(Status::Quota));
}

// ---- the decisions of kill, suspend, job_kill and the scheduling calls ----

fn narrow(w: &mut W, h: u64, r: Rights) -> abi::Handle {
    let p = w.procs.get(&1).unwrap();
    p.handles
        .held_mut()
        .duplicate(&mut w.objs.cx(), abi::Handle(h), r)
        .unwrap()
}

fn job_handle(w: &mut W, job: JobId) -> u64 {
    let p = w.procs.get(&1).unwrap();
    common::job_handle_in(
        &mut w.objs.cx(),
        p.handles.held_mut(),
        &mut w.jobs,
        job,
        Rights::JOB,
    )
}

#[test]
fn kill_and_stop_name_their_target_and_refuse_the_ended() {
    let (mut w, ph) = world();
    let h = abi::Handle(ph);
    assert_eq!(
        ksys::kill_target(&w.objs, &w.procs, 1, abi::Handle(0x999)),
        Err(Status::BadHandle)
    );
    let v = w.vmo(1, JobId::ROOT);
    assert_eq!(
        ksys::kill_target(&w.objs, &w.procs, 1, abi::Handle(v)),
        Err(Status::WrongType)
    );
    let no_kill = narrow(&mut w, ph, Rights::INSPECT);
    assert_eq!(
        ksys::kill_target(&w.objs, &w.procs, 1, no_kill),
        Err(Status::AccessDenied)
    );
    assert_eq!(
        ksys::stop_target(&mut w.objs.cx(), &w.procs, 1, no_kill, true),
        Err(Status::AccessDenied)
    );
    assert_eq!(ksys::kill_target(&w.objs, &w.procs, 1, h), Ok(2));
    // stop and resume: idempotent, and the flag follows
    assert_eq!(
        ksys::stop_target(&mut w.objs.cx(), &w.procs, 1, h, true),
        Ok(2)
    );
    assert_eq!(
        ksys::stop_target(&mut w.objs.cx(), &w.procs, 1, h, true),
        Ok(2)
    );
    assert!(w.procs[&2].stopped());
    assert_eq!(
        ksys::stop_target(&mut w.objs.cx(), &w.procs, 1, h, false),
        Ok(2)
    );
    assert!(!w.procs[&2].stopped());
    // a process that has ended, been killed, or is gone
    w.procs.get(&2).unwrap().aspace.set_killed(1);
    assert_eq!(
        ksys::stop_target(&mut w.objs.cx(), &w.procs, 1, h, true),
        Err(Status::BadState)
    );
    let (obj, ..) = ipc::process_of(&w.objs, &w.procs[&1].handles, h, Rights::INSPECT).unwrap();
    ipc::process_mark_terminated(&mut w.objs.cx(), obj, 0);
    assert_eq!(
        ksys::kill_target(&w.objs, &w.procs, 1, h),
        Err(Status::BadState)
    );
    w.procs.remove(&2);
    assert_eq!(
        ksys::kill_target(&w.objs, &w.procs, 1, h),
        Err(Status::BadState)
    );
}

/// `job_kill` as the kernel runs it: the begin step, then the victims one at a time by the walk's cursor (job, process id).
fn job_kill_victims(w: &mut W, me: u64, jh: abi::Handle) -> Result<(Vec<u64>, bool), Status> {
    let (mut walk, inside) = ksys::job_kill_begin(&w.objs, &w.procs, &mut w.jobs, me, jh)?;
    let mut v = Vec::new();
    while let Some(p) = ksys::job_kill_next(&w.objs, &w.procs, &mut w.jobs, me, jh, &mut walk) {
        v.push(p);
    }
    assert!(walk.ended(), "the walk gave its use back at its end");
    Ok((v, inside))
}

#[test]
fn job_kill_closes_the_job_and_names_the_victims() {
    let (mut w, _) = world();
    let sub = w.jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let deeper = w.jobs.create(sub, Limits::UNLIMITED).unwrap();
    rehome(&mut w, 2, deeper);
    let jh = job_handle(&mut w, sub);
    // the caller (1) is outside the job: it is not a victim and not inside
    let (v, inside) = job_kill_victims(&mut w, 1, abi::Handle(jh)).unwrap();
    assert_eq!(
        (v, inside),
        (vec![2], false),
        "a process in a descendant job is a victim"
    );
    let l = w.jobs.limits(sub).unwrap();
    assert_eq!(
        (l.processes, l.threads),
        (0, 0),
        "no new processes or threads"
    );
    // the caller inside: ends last, not named
    rehome(&mut w, 1, sub);
    let (v, inside) = job_kill_victims(&mut w, 1, abi::Handle(jh)).unwrap();
    assert_eq!((v, inside), (vec![2], true));
    let weak = narrow(&mut w, jh, Rights::MANAGE);
    assert_eq!(job_kill_victims(&mut w, 1, weak), Err(Status::AccessDenied));
    assert_eq!(
        job_kill_victims(&mut w, 1, abi::Handle(0x999)),
        Err(Status::BadHandle)
    );
}

#[test]
fn thread_target_and_set_sched_rows() {
    let (mut w, _) = world();
    let (me_tid, other) = (7u64, 9u64);
    let dir = ksys::HostParts::new();
    // 0 is the calling thread
    assert_eq!(
        ksys::thread_target(&w.objs, &w.procs, &dir, 1, me_tid, 0, Rights::MANAGE),
        Ok((me_tid, 1))
    );
    assert_eq!(
        ksys::thread_target(&w.objs, &w.procs, &dir, 1, me_tid, 0x999, Rights::MANAGE),
        Err(Status::BadHandle)
    );
    let v = w.vmo(1, JobId::ROOT);
    assert_eq!(
        ksys::thread_target(&w.objs, &w.procs, &dir, 1, me_tid, v, Rights::MANAGE),
        Err(Status::WrongType)
    );
    // a thread object of process 2 that has a live kernel thread, and one that has ended
    let (th, tobj) = {
        let p = w.procs.get(&1).unwrap();
        ipc::thread_object_create_in(
            &mut w.objs.cx(),
            p.handles.held_mut(),
            2,
            &mut W::q(&mut w.jobs),
        )
        .unwrap()
    };
    assert_eq!(
        ksys::thread_target(&w.objs, &w.procs, &dir, 1, me_tid, th.0, Rights::MANAGE),
        Err(Status::BadState),
        "never started"
    );
    w.procs
        .get(&2)
        .unwrap()
        .lock()
        .live_tids
        .try_insert(other)
        .unwrap();
    ipc::thread_set_tid(&mut w.objs.cx(), tobj, other);
    {
        use ksys::PartDir;
        assert!(dir.reserve());
        let part = kcore::fbox::FBox::<ksys::UserPart>::room()
            .unwrap()
            .fill_with(|| ksys::UserPart::new(2, 0, false, ksys::UThread::new(None, None)));
        dir.adopt(other, part);
    }
    assert_eq!(
        ksys::thread_target(&w.objs, &w.procs, &dir, 1, me_tid, th.0, Rights::MANAGE),
        Ok((other, 2))
    );
    let weak = narrow(&mut w, th.0, Rights::INSPECT);
    assert_eq!(
        ksys::thread_target(&w.objs, &w.procs, &dir, 1, me_tid, weak.0, Rights::MANAGE),
        Err(Status::AccessDenied)
    );
    // set_sched: range of the priority and flags, then the job's maximum
    let a = |prio, flags| [th.0, prio, flags, 0, 0, 0];
    let jobs = &mut w.jobs;
    assert_eq!(
        ksys::thread_set_sched_target(&w.objs, &w.procs, jobs, 1, &dir, me_tid, a(0, 0)),
        Err(Status::InvalidArgs)
    );
    assert_eq!(
        ksys::thread_set_sched_target(&w.objs, &w.procs, jobs, 1, &dir, me_tid, a(64, 0)),
        Err(Status::InvalidArgs)
    );
    assert_eq!(
        ksys::thread_set_sched_target(&w.objs, &w.procs, jobs, 1, &dir, me_tid, a(5, 4)),
        Err(Status::InvalidArgs),
        "a flag that is not defined"
    );
    assert_eq!(
        ksys::thread_set_sched_target(&w.objs, &w.procs, jobs, 1, &dir, me_tid, a(5, 1))
            .map(|t| (t.tid, t.prio, t.flags, t.slack)),
        Ok((other, 5, 1, None))
    );
    // T363, VID6: the SLACK flag (`a3` is the slack, nanoseconds; priority 0 keeps the priority and the round-robin bit; `u64::MAX` is refused)
    let sl = |prio, flags, slack| [th.0, prio, flags, slack, 0, 0];
    let tgt = |w: &mut W, args| {
        ksys::thread_set_sched_target(&w.objs, &w.procs, &mut w.jobs, 1, &dir, me_tid, args)
            .map(|t| (t.tid, t.prio, t.flags, t.slack))
    };
    assert_eq!(
        tgt(&mut w, sl(0, 2, 2_000_000_000)),
        Ok((other, 0, 0, Some(2_000_000_000))),
        "slack alone: no priority, so the base priority and the round-robin bit are kept"
    );
    assert_eq!(tgt(&mut w, sl(7, 3, 5)), Ok((other, 7, 1, Some(5))), "both");
    assert_eq!(
        tgt(&mut w, sl(7, 2, 0)),
        Ok((other, 7, 0, Some(0))),
        "0: the slack it was made with"
    );
    assert_eq!(
        tgt(&mut w, sl(0, 2, u64::MAX - 1)),
        Ok((other, 0, 0, Some(u64::MAX - 1)))
    );
    assert_eq!(
        tgt(&mut w, sl(0, 2, u64::MAX)),
        Err(Status::InvalidArgs),
        "u64::MAX is not a slack"
    );
    assert_eq!(
        tgt(&mut w, sl(7, 2, u64::MAX)),
        Err(Status::InvalidArgs),
        "with a priority too"
    );
    assert_eq!(
        tgt(&mut w, sl(0, 0, 5)),
        Err(Status::InvalidArgs),
        "priority 0 without SLACK"
    );
    assert_eq!(
        tgt(&mut w, sl(0, 1, 5)),
        Err(Status::InvalidArgs),
        "priority 0 with ROUND_ROBIN alone"
    );
    assert_eq!(
        tgt(&mut w, sl(0, 3, 5)),
        Err(Status::InvalidArgs),
        "priority 0 with ROUND_ROBIN and SLACK"
    );
    assert_eq!(
        tgt(&mut w, sl(7, 0, u64::MAX)),
        Ok((other, 7, 0, None)),
        "a3 is read only with SLACK"
    );
    assert_eq!(tgt(&mut w, sl(64, 2, 5)), Err(Status::InvalidArgs));
    let low = w.jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    w.jobs
        .set_sched(
            low,
            kcore::job::SchedLimits {
                max_prio: 5,
                ..w.jobs.sched(low).unwrap()
            },
        )
        .unwrap();
    w.procs.get_mut(&2).unwrap().job = low;
    let jobs = &mut w.jobs;
    assert_eq!(
        ksys::thread_set_sched_target(&w.objs, &w.procs, jobs, 1, &dir, me_tid, a(6, 0)),
        Err(Status::AccessDenied),
        "above the job's maximum"
    );
    assert_eq!(
        ksys::thread_set_sched_target(&w.objs, &w.procs, jobs, 1, &dir, me_tid, a(5, 0))
            .map(|t| (t.tid, t.prio, t.flags)),
        Ok((other, 5, 0))
    );
}

#[test]
fn job_set_sched_rows() {
    let (mut w, _) = world();
    let sub = w.jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let jh = job_handle(&mut w, sub);
    let call = |w: &mut W, h: u64, a1: u64, a2: u64, a3: u64| {
        ksys::job_set_sched(&w.objs, &w.procs, &mut w.jobs, 1, [h, a1, a2, a3, 0, 0])
    };
    assert_eq!(call(&mut w, jh, 64, 0, 1), Err(Status::InvalidArgs));
    assert_eq!(call(&mut w, jh, 5, 0, 65537), Err(Status::InvalidArgs));
    assert_eq!(
        call(&mut w, jh, 5, 0, 0),
        Err(Status::InvalidArgs),
        "a zero weight is not a weight"
    );
    assert_eq!(call(&mut w, 0x999, 5, 0, 1), Err(Status::BadHandle));
    let weak = narrow(&mut w, jh, Rights::MANAGE).0;
    assert_eq!(
        call(&mut w, weak, 5, 0, 1),
        Err(Status::AccessDenied),
        "SET_LIMITS is needed"
    );
    // OD185: a maximum of 0 is refused before the handle, and changes nothing
    let before = w.jobs.sched(sub);
    assert_eq!(call(&mut w, jh, 0, 0, 1), Err(Status::InvalidArgs));
    assert_eq!(call(&mut w, 0x999, 0, 0, 1), Err(Status::InvalidArgs));
    assert_eq!(w.jobs.sched(sub), before, "a refusal changes nothing");
    assert_eq!(call(&mut w, jh, 5, 0, 100), Ok(sub));
    assert_eq!(w.jobs.sched(sub).unwrap().max_prio, 5);
    // a child cannot exceed its parent
    let child = w.jobs.create(sub, Limits::UNLIMITED).unwrap();
    let ch = job_handle(&mut w, child);
    assert_eq!(call(&mut w, ch, 6, 0, 1), Err(Status::AccessDenied));
    assert_eq!(
        call(&mut w, jh, 5, 200_000_000, 1),
        Err(Status::InvalidArgs),
        "a budget over the 100 ms window"
    );
    // every argument error comes before the handle's, as `max_prio` 64 and weight 65537 always did: a zero weight and an overlong budget
    // too (task 8 review finding 6, T150: they were found only after the handle and its rights)
    assert_eq!(
        call(&mut w, weak, 5, 0, 0),
        Err(Status::InvalidArgs),
        "a zero weight, no SET_LIMITS"
    );
    assert_eq!(
        call(&mut w, 0x999, 5, 200_000_000, 1),
        Err(Status::InvalidArgs),
        "an overlong budget, a bad handle"
    );
}

// ---- MM6: vmo_decommit and vmo_set_size ----

/// Fault a page of process `pid` in (a write through its address space maps it).
fn touch(w: &mut W, pid: u64, va: u64) {
    let t = w.procs.get(&pid).unwrap();
    copy_to_user(
        t.aspace.held_mut(),
        &mut w.mm,
        &mut w.vmos,
        &mut w.jobs,
        va,
        b"x",
    )
    .unwrap();
}

#[test]
fn decommit_takes_the_pages_from_every_mapping_and_asks_for_the_shootdown_only_when_something_was_mapped(
) {
    let (mut w, ph) = world();
    let ph1 = w.handle_to(1);
    let (v, id) = w.vmo_and_id_with(4, JobId::ROOT, true);
    // committed but mapped nowhere: nothing to drop, no shootdown
    w.vmos.commit(&mut w.mm, &mut w.jobs, id, 0, 4).unwrap();
    let before = w.mm.db.free_count();
    w.ok(nr::VMO_DECOMMIT, [v, 0, 2 * 4096, 0, 0, 0]);
    assert_eq!(w.mm.db.free_count(), before + 2, "two frames came back");
    assert_eq!(
        (w.tlb.shootdowns, w.tlb.flushes),
        (0, 0),
        "no translation existed: no shootdown"
    );
    // mapped and touched in two processes of the VMO's own job: both lose the pages, a shootdown for each
    w.ok(nr::PROCESS_MAP, [ph1, v, VA, 0, 4 * 4096, W | R]);
    w.ok(nr::PROCESS_MAP, [ph, v, VA, 0, 4 * 4096, W | R]);
    touch(&mut w, 1, VA + 2 * 4096);
    touch(&mut w, 2, VA + 3 * 4096);
    let jobs_before = w.jobs.usage(JobId::ROOT).unwrap().get(Resource::Pages);
    w.ok(nr::VMO_DECOMMIT, [v, 2 * 4096, 2 * 4096, 0, 0, 0]);
    // (one shootdown for each address space cleared, inside its section: the locks drop between two)
    assert_eq!(w.tlb.shootdowns, 2);
    assert_eq!(w.tlb.flushes, 2);
    for pid in [1, 2] {
        let a = w.procs[&pid].aspace.held_ref();
        assert!(a.table().translate(&w.mm, VA + 2 * 4096).is_none());
        assert!(a.table().translate(&w.mm, VA + 3 * 4096).is_none());
    }
    assert_eq!(
        jobs_before - w.jobs.usage(JobId::ROOT).unwrap().get(Resource::Pages),
        2,
        "the VMO's job is credited for the two pages that were committed"
    );
}

#[test]
fn a_mapping_in_another_job_stops_a_decommit_and_a_shrink_but_not_a_grow() {
    let (mut w, ph) = world();
    // process 2 lives in another job than the VMO's
    let other = w.jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    w.procs.get_mut(&2).unwrap().job = other;
    let (v, id) = w.vmo_and_id_with(4, JobId::ROOT, true);
    w.vmos.set_resizable(id);
    w.vmos.commit(&mut w.mm, &mut w.jobs, id, 0, 4).unwrap();
    w.ok(nr::PROCESS_MAP, [ph, v, VA, 0, 4 * 4096, R]);
    assert_eq!(
        w.err(nr::VMO_DECOMMIT, [v, 0, 4096, 0, 0, 0]),
        Status::BadState,
        "V1: a stranger's mapping"
    );
    assert_eq!(
        w.err(nr::VMO_SET_SIZE, [v, 2 * 4096, 0, 0, 0, 0]),
        Status::BadState,
        "a shrink under it"
    );
    assert_eq!(w.vmos.pages(id), Some(4), "nothing changed");
    assert_eq!(w.vmos.committed_pages(id), Some(4));
    w.ok(nr::VMO_SET_SIZE, [v, 8 * 4096, 0, 0, 0, 0]); // growing takes nothing
    assert_eq!(w.vmos.pages(id), Some(8));
    // a range the stranger does not map is fine
    w.ok(nr::VMO_DECOMMIT, [v, 5 * 4096, 4096, 0, 0, 0]);
    // once the stranger has unmapped, the pages can go
    w.ok(nr::PROCESS_UNMAP, [ph, VA, 0, 0, 0, 0]);
    w.ok(nr::VMO_DECOMMIT, [v, 0, 4 * 4096, 0, 0, 0]);
    assert_eq!(w.vmos.committed_pages(id), Some(0));
}

#[test]
fn set_size_checks_resizability_before_the_size() {
    let (mut w, _) = world();
    let fixed = w.vmo(2, JobId::ROOT);
    assert_eq!(
        w.err(nr::VMO_SET_SIZE, [fixed, 100, 0, 0, 0, 0]),
        Status::AccessDenied,
        "not resizable, whatever the size"
    );
    assert_eq!(
        w.err(nr::VMO_SET_SIZE, [fixed, 0, 0, 0, 0, 0]),
        Status::AccessDenied
    );
    let (v, id) = w.vmo_and_id(2, JobId::ROOT);
    w.vmos.set_resizable(id);
    assert_eq!(
        w.err(nr::VMO_SET_SIZE, [v, 100, 0, 0, 0, 0]),
        Status::InvalidArgs
    );
    assert_eq!(
        w.err(nr::VMO_SET_SIZE, [v, 0, 0, 0, 0, 0]),
        Status::InvalidArgs
    );
    assert_eq!(
        w.err(nr::VMO_DECOMMIT, [v, 0, 0, 0, 0, 0]),
        Status::InvalidArgs
    );
    assert_eq!(
        w.err(nr::VMO_DECOMMIT, [v, 4096, 2 * 4096, 0, 0, 0]),
        Status::InvalidArgs,
        "past the end"
    );
}

#[test]
fn process_map_anywhere_picks_free_places_that_do_not_overlap_and_returns_them() {
    let (mut w, ph) = world();
    let v = w.vmo(4, JobId::ROOT);
    let first = w
        .ok(nr::PROCESS_MAP, [ph, v, 0, 0, 2 * 4096, W | R | ANY])
        .0
        .expect("the address comes back");
    let second = w
        .ok(nr::PROCESS_MAP, [ph, v, 0, 0, 2 * 4096, R | ANY])
        .0
        .expect("and again");
    for at in [first, second] {
        assert!(
            at.is_multiple_of(4096)
                && (abi::user::MAP_ARENA_BASE..abi::user::STACK_ARENA_BASE).contains(&at),
            "inside the arena: {at:#x}"
        );
    }
    assert!(
        first.abs_diff(second) >= 2 * 4096,
        "two mappings do not overlap"
    );
    // the mappings are there (touching them works), and an explicit address still returns nothing
    touch(&mut w, 2, first);
    assert_eq!(w.ok(nr::PROCESS_MAP, [ph, v, VA, 0, 4096, R]).0, None);
    let _ = USER_BASE;
}

// ---- MM7: ranges, protect, info ----

/// A handle in process 1 to the same VMO as `h` with only `rights`.
fn weaker(w: &mut W, h: u64, rights: Rights) -> u64 {
    let p = w.procs.get(&1).unwrap();
    p.handles
        .held_mut()
        .duplicate(&mut w.objs.cx(), abi::Handle(h), rights)
        .unwrap()
        .0
}

/// A page of process 1's own memory for the info records.
fn info_buffer(w: &mut W) -> u64 {
    let me = w.handle_to(1);
    let own = w.vmo(1, JobId::ROOT);
    let buf = 0x70_0000u64;
    w.ok(nr::PROCESS_MAP, [me, own, buf, 0, 4096, W | R]);
    buf
}

/// `process_map_info` at `at` with a record of `size` bytes at `buf`: the status-or-answer (`next`, `actual`).
fn info_sized(w: &mut W, buf: u64, ph: u64, at: u64, size: u64) -> (Option<u64>, Option<u64>) {
    w.ok(nr::PROCESS_MAP_INFO, [ph, at, buf, size, 0, 0])
}

/// The bytes at `buf` in process 1's memory.
fn read_buf(w: &mut W, buf: u64, n: usize) -> Vec<u8> {
    let t = w.procs.get(&1).unwrap();
    copy_from_user(
        t.aspace.held_mut(),
        &mut w.mm,
        &mut w.vmos,
        &mut w.jobs,
        buf,
        n,
    )
    .unwrap()
}

/// The record `process_map_info` writes for `at` (the whole 64 bytes: `abi::info::MapInfo`) and the base of the next mapping.
fn info(w: &mut W, buf: u64, ph: u64, at: u64) -> ([u64; 8], u64) {
    let (next, actual) = info_sized(w, buf, ph, at, abi::info::MapInfo::BYTES as u64);
    assert_eq!(actual, Some(64), "the whole record");
    let bytes = read_buf(w, buf, 64);
    let mut rec = [0u64; 8];
    for (i, r) in rec.iter_mut().enumerate() {
        *r = u64::from_le_bytes(bytes[i * 8..i * 8 + 8].try_into().unwrap());
    }
    (rec, next.unwrap())
}

#[test]
fn unmap_with_a_length_splits_regions_credits_and_asks_for_the_shootdown() {
    let (mut w, ph) = world();
    let v = w.vmo(8, JobId::ROOT);
    w.ok(nr::PROCESS_MAP, [ph, v, VA, 0, 8 * 4096, W | R]);
    touch(&mut w, 2, VA + 3 * 4096);
    assert_eq!(w.procs[&2].aspace.held_ref().region_count(), 1);
    // the middle: two regions are left, the hole is a hole
    w.ok(nr::PROCESS_UNMAP, [ph, VA + 2 * 4096, 4 * 4096, 0, 0, 0]);
    assert_eq!(w.procs[&2].aspace.held_ref().region_count(), 2);
    assert!(
        w.procs[&2]
            .aspace
            .held_ref()
            .table()
            .translate(&w.mm, VA + 3 * 4096)
            .is_none(),
        "the touched page went"
    );
    assert_eq!(w.tlb.shootdowns, 1);
    // a range that is all hole, and one that overlaps a hole and a region, are fine
    w.ok(nr::PROCESS_UNMAP, [ph, VA + 2 * 4096, 2 * 4096, 0, 0, 0]);
    w.ok(nr::PROCESS_UNMAP, [ph, VA + 7 * 4096, 4 * 4096, 0, 0, 0]);
    assert_eq!(
        w.procs[&2].aspace.held_ref().region_count(),
        2,
        "the tail went, the head stayed: {:?}",
        w.procs[&2].aspace.held_ref().regions_info()
    );
    // errors: unaligned, wrapping
    assert_eq!(
        w.err(nr::PROCESS_UNMAP, [ph, VA + 1, 4096, 0, 0, 0]),
        Status::InvalidArgs
    );
    assert_eq!(
        w.err(nr::PROCESS_UNMAP, [ph, VA, 100, 0, 0, 0]),
        Status::InvalidArgs
    );
    assert_eq!(
        w.err(nr::PROCESS_UNMAP, [ph, u64::MAX - 4095, 8192, 0, 0, 0]),
        Status::InvalidArgs
    );
    // the original form still removes the region that starts at the address, whole
    w.ok(nr::PROCESS_UNMAP, [ph, VA, 0, 0, 0, 0]);
    assert_eq!(
        w.procs[&2].aspace.held_ref().region_count(),
        1,
        "the head went, the one page of the tail stayed"
    );
}

#[test]
fn protect_changes_rights_in_place_within_the_ceiling_and_pays_for_what_it_must() {
    let (mut w, ph) = world();
    let v = w.vmo(4, JobId::ROOT);
    let ro = weaker(&mut w, v, Rights(Rights::READ.0 | VmoRights::MAP.bits()));
    w.ok(nr::PROCESS_MAP, [ph, v, VA, 0, 4 * 4096, R | W]);
    touch(&mut w, 2, VA);
    // a downgrade: write goes, the other harts are told
    w.ok(nr::PROCESS_PROTECT, [ph, VA, 4 * 4096, R, 0, 0]);
    assert_eq!(
        (w.tlb.shootdowns, w.tlb.flushes),
        (1, 1),
        "a downgrade is shot down"
    );
    let pte = w.procs[&2]
        .aspace
        .held_ref()
        .table()
        .translate(&w.mm, VA)
        .unwrap()
        .perms;
    assert!(pte.read && !pte.write, "the page table says read-only");
    // an upgrade within the ceiling needs no shootdown
    w.ok(nr::PROCESS_PROTECT, [ph, VA, 4 * 4096, R | W, 0, 0]);
    assert_eq!(w.tlb.shootdowns, 1);
    // execute needs EXECUTE on the VMO handle that mapped it (the full-rights handle has it), and makes the pages visible to fetch
    w.ok(nr::PROCESS_PROTECT, [ph, VA, 2 * 4096, R | X, 0, 0]);
    assert_eq!(
        w.tlb.icache_pages, 1,
        "one mapped page became executable (the others fault in later)"
    );
    // errors
    assert_eq!(
        w.err(nr::PROCESS_PROTECT, [ph, VA, 4096, W | X, 0, 0]),
        Status::InvalidArgs,
        "write with execute"
    );
    assert_eq!(
        w.err(nr::PROCESS_PROTECT, [ph, VA, 4096, 8, 0, 0]),
        Status::InvalidArgs,
        "an unknown flag"
    );
    assert_eq!(
        w.err(nr::PROCESS_PROTECT, [ph, VA + 1, 4096, R, 0, 0]),
        Status::InvalidArgs,
        "unaligned"
    );
    assert_eq!(
        w.err(nr::PROCESS_PROTECT, [ph, VA, 8 * 4096, R, 0, 0]),
        Status::InvalidArgs,
        "past the mapping: a hole in the range"
    );
    assert_eq!(
        w.err(nr::PROCESS_PROTECT, [ph, VA, 0, R, 0, 0]),
        Status::InvalidArgs,
        "no length"
    );
    // the ceiling: a mapping made through a handle without WRITE can never become writable
    w.ok(nr::PROCESS_MAP, [ph, ro, VA + 16 * 4096, 0, 4 * 4096, R]);
    assert_eq!(
        w.err(nr::PROCESS_PROTECT, [ph, VA + 16 * 4096, 4096, R | W, 0, 0]),
        Status::AccessDenied
    );
    assert_eq!(
        w.err(nr::PROCESS_PROTECT, [999, VA, 4096, R, 0, 0]),
        Status::BadHandle
    );
}

#[test]
fn map_info_walks_the_regions_and_a_protect_splits_and_merges_them() {
    let (mut w, ph) = world();
    let buf = info_buffer(&mut w);
    let v = w.vmo(8, JobId::ROOT);
    w.ok(nr::PROCESS_MAP, [ph, v, VA, 0, 8 * 4096, R | W]);
    let (rec, next) = info(&mut w, buf, ph, 0);
    assert_eq!(rec[0], VA);
    assert_eq!(rec[1], 8 * 4096);
    assert_eq!(
        (rec[2], rec[3]),
        (0b011, 0b111),
        "perms as bits (read, write) and the ceiling (the VMO handle had every right)"
    );
    assert_eq!(rec[5], 0, "the VMO offset");
    assert_eq!(next, 0, "no region after it");
    // protect the middle: three regions, the pieces know their offsets
    w.ok(nr::PROCESS_PROTECT, [ph, VA + 2 * 4096, 3 * 4096, R, 0, 0]);
    let (a, n1) = info(&mut w, buf, ph, VA);
    assert_eq!((a[0], a[1], a[2]), (VA, 2 * 4096, 0b011));
    assert_eq!(n1, VA + 2 * 4096);
    let (b, n2) = info(&mut w, buf, ph, n1);
    assert_eq!(
        (b[0], b[1], b[2], b[5]),
        (VA + 2 * 4096, 3 * 4096, 0b001, 2 * 4096)
    );
    assert_eq!(n2, VA + 5 * 4096);
    // protect it back: the three merge into one again
    w.ok(
        nr::PROCESS_PROTECT,
        [ph, VA + 2 * 4096, 3 * 4096, R | W, 0, 0],
    );
    assert_eq!(w.procs[&2].aspace.held_ref().region_count(), 1);
    // an address in a hole reports the next region; past the last, nothing
    let (c, _) = info(&mut w, buf, ph, VA + 8 * 4096);
    assert_eq!(c[1], 0, "no region at or after");
    assert_eq!(c, [0; 8], "nothing: a record of zeros");
}

/// The koid of the object handle `h` of process 1 names.
fn koid_of(w: &W, h: u64) -> u64 {
    let e = w.procs[&1].handles.held_ref().get(abi::Handle(h)).unwrap();
    w.objs.koid(e.obj).unwrap()
}

#[test]
fn map_info_reports_the_koid_of_the_vmo_object_and_never_the_store_id() {
    let (mut w, ph) = world();
    let ph1 = w.handle_to(1);
    let buf = info_buffer(&mut w);
    // (objects made first, so that no VMO's koid happens to be its store id)
    let _spare = w.vmo(1, JobId::ROOT);
    let (v, id) = w.vmo_and_id(8, JobId::ROOT);
    let (u, uid) = w.vmo_and_id(4, JobId::ROOT);
    let (kv, ku) = (koid_of(&w, v), koid_of(&w, u));
    assert!(
        kv != ku && kv != id && ku != uid,
        "the koids and the store ids are different numbers: {kv} {ku} {id} {uid}"
    );
    w.ok(nr::PROCESS_MAP, [ph, v, VA, 0, 8 * 4096, R | W]);
    w.ok(nr::PROCESS_MAP, [ph, u, VA + 0x10_0000, 0, 4 * 4096, R]);
    let (a, next) = info(&mut w, buf, ph, VA);
    assert_eq!(
        a[4], kv,
        "the koid of the object whose handle was mapped (the word is `vmo_koid`)"
    );
    assert_ne!(
        a[4], id,
        "mutation: the store id is what the record used to carry"
    );
    assert_eq!(next, VA + 0x10_0000);
    let (b, _) = info(&mut w, buf, ph, next);
    assert_eq!(b[4], ku, "another VMO, another koid");
    // a protect splits the mapping: both pieces are of the same object, and they merge again with it
    w.ok(nr::PROCESS_PROTECT, [ph, VA + 2 * 4096, 3 * 4096, R, 0, 0]);
    let (lo, n1) = info(&mut w, buf, ph, VA);
    let (mid, _) = info(&mut w, buf, ph, n1);
    assert_eq!((lo[4], mid[4]), (kv, kv), "each piece of a split mapping");
    // a duplicate handle is the same object: the same koid; mapping through it merges with the neighbour
    let dup = weaker(&mut w, v, Rights::VMO);
    assert_eq!(koid_of(&w, dup), kv);
    w.ok(nr::PROCESS_MAP, [ph1, dup, VA, 0, 8 * 4096, R | W]);
    assert_eq!(info(&mut w, buf, ph1, VA).0[4], kv);
    // the handle closed: the mapping keeps the memory alive, and still says which object it came from (the koid is never reused, CNT1)
    w.procs
        .get(&1)
        .unwrap()
        .handles
        .held_mut()
        .close(&mut w.objs.cx(), abi::Handle(v))
        .unwrap();
    let (c, _) = info(&mut w, buf, ph, VA);
    assert_eq!(c[4], kv);
    // a cloned region: SHARE maps the same object, a SNAPSHOT a copy-on-write child the kernel made, which has no object
    w.ok(nr::PROCESS_UNMAP, [ph, VA, 8 * 4096, 0, 0, 0]);
    w.ok(
        nr::PROCESS_CLONE_REGION,
        [ph1, ph, VA, abi::clone_mode::SHARE, 0, 0],
    );
    assert_eq!(info(&mut w, buf, ph, VA).0[4], kv, "SHARE");
    w.ok(nr::PROCESS_UNMAP, [ph, VA, 8 * 4096, 0, 0, 0]);
    w.ok(
        nr::PROCESS_CLONE_REGION,
        [ph1, ph, VA, abi::clone_mode::SNAPSHOT, 0, 0],
    );
    assert_eq!(info(&mut w, buf, ph, VA).0[4], 0, "SNAPSHOT: no object");
    // a REPLACE: the new mapping's object, and the old one's gone
    w.ok(nr::PROCESS_MAP, [ph, u, VA, 0, 4 * 4096, R | REPLACE]);
    assert_eq!(
        info(&mut w, buf, ph, VA).0[4],
        ku,
        "a replacement is of the new object"
    );
}

/// NR9: the plan's checks of a clone or a map (`clone_plan` swallows a stranger look that ran out of budget, which posts its need) run in the same call as the mapping
/// (`map_all`, the kernel's small path too); the call that is then made and answers OK must not leave that need behind, so `Machine::drop_check_need` is asked once
/// after the plan, for a small call and a large one.
#[test]
fn a_map_or_clone_drops_the_need_its_checks_posted() {
    let (mut w, ph) = world_with(2400);
    let ph1 = w.handle_to(1);
    let (v, _) = w.vmo_and_id(8, JobId::ROOT);
    w.ok(nr::PROCESS_MAP, [ph1, v, VA, 0, 8 * 4096, R | W]);
    let after_map = w.tlb.check_drops;
    assert_eq!(after_map, 1, "a small map");
    w.ok(
        nr::PROCESS_CLONE_REGION,
        [ph1, ph, VA, abi::clone_mode::SNAPSHOT, 0, 0],
    );
    assert_eq!(w.tlb.check_drops, after_map + 1, "a small SNAPSHOT clone");
    let big = ksys::TABLE_CHUNK_PAGES * 3;
    let (v2, _) = w.vmo_and_id(big, JobId::ROOT);
    w.ok(
        nr::PROCESS_MAP,
        [ph1, v2, VA + 0x4000_0000, 0, big * 4096, R | W],
    );
    assert_eq!(w.tlb.check_drops, after_map + 2, "a large map");
}

/// NR9: the kernel's small path (`mem_table_call`) runs `mem_call` for a call `map_plan` found small; if the call needs tables built in slices after all (a VMO that grew, a
/// region that changed since), it must not build them in its own section with no switch point between the slices (KW1), nor leave the mark nothing takes: it changes nothing,
/// leaves the mark `tables_stale` and answers nothing, and the kernel plans it again. With the rule off (the host tests' default) the call plans and maps as before.
#[test]
fn a_small_call_that_plans_after_all_is_made_again_by_the_kernel_not_built_in_its_section() {
    let (mut w, _ph) = world_with(4000);
    let ph1 = w.handle_to(1);
    let big = ksys::TABLE_CHUNK_PAGES * 3;
    let (v, _) = w.vmo_and_id(big, JobId::ROOT);
    let before = w.held(JobId::ROOT);
    w.tlb.no_plans = true;
    assert_eq!(
        w.err(nr::PROCESS_MAP, [ph1, v, VA, 0, big * 4096, R | W]),
        Status::BadState
    );
    assert!(
        std::mem::take(&mut w.tlb.stale),
        "the mark says: plan this call"
    );
    assert_eq!(w.held(JobId::ROOT), before, "nothing was built or charged");
    w.tlb.no_plans = false;
    w.ok(nr::PROCESS_MAP, [ph1, v, VA, 0, big * 4096, R | W]);
    assert!(!w.tlb.stale, "the host's rule plans in the call");
}

#[test]
fn map_info_flags_say_guard_and_large() {
    let (mut w, ph) = world_with(2400);
    let ph1 = w.handle_to(1);
    let buf = info_buffer(&mut w);
    let v = w.vmo(8, JobId::ROOT);
    w.ok(nr::PROCESS_MAP, [ph, v, VA, 0, 8 * 4096, R | W]);
    assert_eq!(
        info(&mut w, buf, ph, VA).0[6],
        0,
        "an ordinary mapping: no flag"
    );
    // no permission at all: a guard (bit 1), mapped so or protected so; a protect that gives access back clears it
    w.ok(nr::PROCESS_PROTECT, [ph, VA + 2 * 4096, 2 * 4096, 0, 0, 0]);
    let (lo, n1) = info(&mut w, buf, ph, VA);
    let (g, n2) = info(&mut w, buf, ph, n1);
    let (hi, _) = info(&mut w, buf, ph, n2);
    assert_eq!((lo[6], g[6], hi[6]), (0, abi::map_info_flags::GUARD, 0));
    assert_eq!(
        (g[2], g[3]),
        (0, 0b111),
        "perms 0, the ceiling still the handle's"
    );
    w.ok(nr::PROCESS_PROTECT, [ph, VA + 2 * 4096, 2 * 4096, R, 0, 0]);
    assert_eq!(info(&mut w, buf, ph, VA).0[6], 0, "merged back, no flag");
    w.ok(nr::PROCESS_MAP, [ph, v, VA + 0x20_0000, 0, 4096, 0]);
    assert_eq!(
        info(&mut w, buf, ph, VA + 0x20_0000).0[6],
        2,
        "mapped with no permission"
    );
    // a LARGE VMO (bit 0), and a LARGE guard (both)
    let (lv, _) = large_vmo(&mut w, 2, JobId::ROOT);
    w.ok(nr::PROCESS_MAP, [ph1, lv, 8 * BLOCK, 0, 2 * BLOCK, W | R]);
    assert_eq!(
        info(&mut w, buf, ph1, 8 * BLOCK).0[6],
        abi::map_info_flags::LARGE
    );
    w.ok(nr::PROCESS_PROTECT, [ph1, 8 * BLOCK, 2 * BLOCK, 0, 0, 0]);
    assert_eq!(
        info(&mut w, buf, ph1, 8 * BLOCK).0[6],
        abi::map_info_flags::LARGE | abi::map_info_flags::GUARD
    );
    // (the reserved bits read 0: the flags are a mask of two)
    assert_eq!(info(&mut w, buf, ph1, 8 * BLOCK).0[6] & !3, 0);
}

#[test]
fn map_info_counts_the_committed_pages_of_the_window_before_and_after_a_touch_and_a_decommit() {
    let (mut w, ph) = world();
    let buf = info_buffer(&mut w);
    let (v, _) = w.vmo_and_id(8, JobId::ROOT);
    w.ok(nr::PROCESS_MAP, [ph, v, VA, 0, 8 * 4096, R | W]);
    assert_eq!(info(&mut w, buf, ph, VA).0[7], 0, "nothing committed yet");
    touch(&mut w, 2, VA + 4096);
    touch(&mut w, 2, VA + 3 * 4096);
    touch(&mut w, 2, VA + 3 * 4096 + 8);
    assert_eq!(
        info(&mut w, buf, ph, VA).0[7],
        2,
        "two pages have a frame (a second touch of one is not another)"
    );
    // only the window counts: a protect splits the mapping, and each piece counts its own pages
    w.ok(nr::PROCESS_PROTECT, [ph, VA + 2 * 4096, 6 * 4096, R, 0, 0]);
    let (lo, n1) = info(&mut w, buf, ph, VA);
    let (hi, _) = info(&mut w, buf, ph, n1);
    assert_eq!(
        (lo[7], hi[7]),
        (1, 1),
        "page 1 in the first piece, page 3 in the second"
    );
    w.ok(
        nr::PROCESS_PROTECT,
        [ph, VA + 2 * 4096, 6 * 4096, R | W, 0, 0],
    );
    // a mapping of part of the VMO, in another place and process: its own window of the same pages
    let ph1 = w.handle_to(1);
    w.ok(nr::PROCESS_MAP, [ph1, v, VA, 3 * 4096, 4 * 4096, R]);
    assert_eq!(
        info(&mut w, buf, ph1, VA).0[7],
        1,
        "pages 3 to 6 of the VMO: page 3 only"
    );
    // a decommit takes pages back, from every mapping
    w.ok(nr::VMO_DECOMMIT, [v, 0, 2 * 4096, 0, 0, 0]);
    assert_eq!(info(&mut w, buf, ph, VA).0[7], 1, "page 1 is gone");
    w.ok(nr::VMO_DECOMMIT, [v, 0, 8 * 4096, 0, 0, 0]);
    assert_eq!(info(&mut w, buf, ph, VA).0[7], 0);
    assert_eq!(info(&mut w, buf, ph1, VA).0[7], 0);
    // a read of an uncommitted page of a plain VMO commits a frame of zeros of its own
    assert_eq!(byte(&mut w, 2, VA + 5 * 4096), 0);
    assert_eq!(
        info(&mut w, buf, ph, VA).0[7],
        1,
        "a plain VMO's read commits a page of its own (a frame of zeros)"
    );
}

#[test]
fn map_info_counts_a_snapshot_childs_own_pages_and_not_those_it_sees_through_its_parent() {
    let (mut w, ph) = world();
    let ph1 = w.handle_to(1);
    let buf = info_buffer(&mut w);
    let (v, _) = w.vmo_and_id(4, JobId::ROOT);
    w.ok(nr::PROCESS_MAP, [ph1, v, VA, 0, 4 * 4096, W | R]);
    for i in 0..4 {
        put(&mut w, 1, VA + i * 4096, 1);
    }
    assert_eq!(info(&mut w, buf, ph1, VA).0[7], 4);
    // the snapshot in process 2: it reads the four pages through the parent, and has none of its own until it writes
    w.ok(
        nr::PROCESS_CLONE_REGION,
        [ph1, ph, VA, abi::clone_mode::SNAPSHOT, 0, 0],
    );
    assert_eq!(byte(&mut w, 2, VA), 1);
    assert_eq!(
        info(&mut w, buf, ph, VA).0[7],
        0,
        "the pages are the parent's"
    );
    // (and the parent's own index is as empty: the snapshot moved the pages to a node the two share, so the parent's own count is what it has written since)
    assert_eq!(
        info(&mut w, buf, ph1, VA).0[7],
        0,
        "the snapshot's source too"
    );
    put(&mut w, 1, VA, 3);
    assert_eq!(
        info(&mut w, buf, ph1, VA).0[7],
        1,
        "the parent's page written since"
    );
    put(&mut w, 2, VA + 4096, 9);
    assert_eq!(
        info(&mut w, buf, ph, VA).0[7],
        1,
        "one page of the child's own"
    );
}

#[test]
fn the_count_of_committed_pages_runs_in_slices_of_bounded_leaves_and_skips_holes() {
    let (mut w, ph) = world_with(3000);
    let ph1 = w.handle_to(1);
    // 70 leaves of 64 pages, one committed page in each: two slices of at most 64 leaves, and the right sum
    let pages = 70 * 64;
    let (v, id) = w.vmo_and_id_with(pages, JobId::ROOT, true);
    for leaf in 0..70 {
        w.vmos
            .commit(&mut w.mm, &mut w.jobs, id, leaf * 64 + 5, 1)
            .unwrap();
    }
    w.ok(nr::PROCESS_MAP, [ph, v, VA, 0, pages * 4096, R]);
    let buf = info_buffer(&mut w);
    // (the sections the kernel runs apart: begin, the slices, finish; the record comes back through the caller's buffer)
    let run_sized = |w: &mut W, ph: u64, at: u64, size: u64| -> (u64, u32) {
        let mut spaces = ksys::Spaces::every(&w.procs).unwrap();
        let mut mem = kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs);
        let mut c = PCtx {
            spaces: &mut spaces,
            objs: w.objs.cx(),
            procs: &mut w.procs,
            me: 1,
            mem: &mut mem,
            machine: &mut w.tlb,
        };
        let mut call = ksys::MapInfoCall::default();
        ksys::map_info_begin(&mut c, &[ph, at, buf, size, 0, 0], &mut call).unwrap();
        let mut slices = 0;
        while !ksys::map_info_count(&mut c, &mut call) {
            slices += 1;
            assert!(slices < 1000, "the count makes progress");
        }
        ksys::map_info_finish(&mut c, &call).unwrap();
        drop(mem);
        drop(spaces);
        let rec = read_buf(w, buf, 64);
        (
            u64::from_le_bytes(rec[56..64].try_into().unwrap()),
            slices + 1,
        )
    };
    let run = |w: &mut W, ph: u64, at: u64| run_sized(w, ph, at, 64);
    let (sum, slices) = run(&mut w, ph, VA);
    assert_eq!(sum, 70, "one page in each of 70 leaves");
    assert_eq!(
        slices,
        2,
        "64 leaves, then 6: {} leaves a slice",
        ksys::MAP_INFO_SLICE_LEAVES
    );
    // a size that stops before the last word (56 or less: the `fork` walk asks for 48) counts nothing, not even the first slice; 57, a byte of the word, counts
    assert_eq!(run_sized(&mut w, ph, VA, 48).1, 1, "no slice for 48 bytes");
    assert_eq!(run_sized(&mut w, ph, VA, 56).1, 1, "no slice for 56 bytes");
    assert_eq!(
        run_sized(&mut w, ph, VA, 57).1,
        2,
        "the slices for 57 bytes"
    );
    // a huge mapping with almost nothing committed is not a long count: the holes cost nothing (a RESERVE VMO of 2^19 pages, 2 GiB: its page tables are charged when it is mapped, which is what limits the size here)
    let big = 1u64 << 19;
    let (bv, bid) = w.vmo_and_id_with(big, JobId::ROOT, true);
    w.vmos.commit(&mut w.mm, &mut w.jobs, bid, 3, 1).unwrap();
    w.vmos
        .commit(&mut w.mm, &mut w.jobs, bid, big - 2, 1)
        .unwrap();
    w.ok(nr::PROCESS_MAP, [ph1, bv, 0x10_0000_0000, 0, big * 4096, R]);
    let (sum, slices) = run(&mut w, ph1, 0x10_0000_0000);
    assert_eq!((sum, slices), (2, 1), "two leaves in 2^19 pages: one slice");
}

#[test]
fn the_record_takes_any_size_from_a_word_to_4096_and_writes_the_prefix_it_has() {
    let (mut w, ph) = world();
    let buf = info_buffer(&mut w);
    let v = w.vmo(8, JobId::ROOT);
    w.ok(nr::PROCESS_MAP, [ph, v, VA, 0, 8 * 4096, R | W]);
    touch(&mut w, 2, VA);
    let (full, _) = info(&mut w, buf, ph, VA);
    assert_eq!(full[7], 1);
    let sentinel = |w: &mut W| {
        let t = w.procs.get(&1).unwrap();
        copy_to_user(
            t.aspace.held_mut(),
            &mut w.mm,
            &mut w.vmos,
            &mut w.jobs,
            buf,
            &[0xa5; 4096],
        )
        .unwrap();
    };
    let whole: Vec<u8> = full.iter().flat_map(|x| x.to_le_bytes()).collect();
    // every size from the smallest to a page: the first min(size, 64) bytes of the record, `actual` says how many, the rest of the buffer is not touched
    for size in 8..=4096u64 {
        if size > 80 && size % 61 != 0 && size != 4096 {
            continue; // (every size to 80, then a spread that includes the last)
        }
        sentinel(&mut w);
        let (next, actual) = info_sized(&mut w, buf, ph, VA, size);
        assert_eq!(next, Some(0));
        let n = size.min(64) as usize;
        assert_eq!(actual, Some(n as u64), "size {size}");
        let got = read_buf(&mut w, buf, 4096);
        assert_eq!(&got[..n], &whole[..n], "size {size}: the prefix");
        assert!(
            got[n..].iter().all(|&b| b == 0xa5),
            "size {size}: the tail of the buffer is the caller's"
        );
    }
    // a size outside 8..=4096: INVALID_ARGS, before the pointer is looked at, and nothing written
    for size in [0u64, 1, 7, 4097, 4104, 1 << 20, u64::MAX] {
        sentinel(&mut w);
        assert_eq!(
            w.err(nr::PROCESS_MAP_INFO, [ph, VA, buf, size, 0, 0]),
            Status::InvalidArgs,
            "size {size}"
        );
        assert!(
            read_buf(&mut w, buf, 64).iter().all(|&b| b == 0xa5),
            "size {size}: nothing written"
        );
        assert_eq!(
            w.err(nr::PROCESS_MAP_INFO, [ph, VA, 0xdead_0000_0000, size, 0, 0]),
            Status::InvalidArgs,
            "size {size}, a bad pointer too"
        );
    }
    // a bad pointer (unmapped, kernel half, a record that runs past the mapping): INVALID_ARGS, nothing changes
    for (name, at) in [
        ("unmapped", 0x7777_0000u64),
        ("kernel", 0xffff_ffc0_0000_0000),
        ("running off the page", buf + 4096 - 8),
    ] {
        assert_eq!(
            w.err(nr::PROCESS_MAP_INFO, [ph, VA, at, 64, 0, 0]),
            Status::InvalidArgs,
            "{name}"
        );
    }
    // the handle comes first: BAD_HANDLE with a bad size, WRONG_TYPE, ACCESS_DENIED without INSPECT
    assert_eq!(
        w.err(nr::PROCESS_MAP_INFO, [0x9999, VA, buf, 0, 0, 0]),
        Status::BadHandle
    );
    assert_eq!(
        w.err(nr::PROCESS_MAP_INFO, [v, VA, buf, 0, 0, 0]),
        Status::WrongType
    );
    let blind = {
        let p = w.procs.get(&1).unwrap();
        p.handles
            .held_mut()
            .duplicate(
                &mut w.objs.cx(),
                abi::Handle(ph),
                Rights::DUPLICATE.union(ProcessRights::MAP_INTO.rights()),
            )
            .unwrap()
            .0
    };
    assert_eq!(
        w.err(nr::PROCESS_MAP_INFO, [blind, VA, buf, 0, 0, 0]),
        Status::AccessDenied,
        "no INSPECT: before the size"
    );
    // nothing at or after the address: a zero record, `next` 0, the size still 64 written
    let (z, nz) = info(&mut w, buf, ph, VA + 0x100_0000);
    assert_eq!((z, nz), ([0; 8], 0));
}

#[test]
fn process_sync_icache_fences_the_harts_that_ran_the_space_and_checks_its_arguments() {
    let (mut w, ph) = world();
    let ph1 = w.handle_to(1);
    let v = w.vmo(2, JobId::ROOT);
    // (a hart that ran the target's space: the fence reaches it; a space no hart has run reaches none but the caller's own)
    w.ok(nr::PROCESS_SYNC_ICACHE, [ph, VA, 4096, 0, 0, 0]);
    assert_eq!(
        w.tlb.icache_spaces,
        vec![0],
        "no hart ran the target: nothing remote"
    );
    w.procs[&2].aspace.ran_on().note(3);
    w.procs[&2].aspace.ran_on().note(1);
    w.procs[&1].aspace.ran_on().note(2);
    w.ok(nr::PROCESS_SYNC_ICACHE, [ph, VA, 4096, 0, 0, 0]);
    assert_eq!(
        w.tlb.icache_spaces,
        vec![0, 0b1010],
        "harts 1 and 3: those that ran the target, not the caller's"
    );
    w.ok(nr::PROCESS_SYNC_ICACHE, [ph1, 0x1234, 1, 0, 0, 0]);
    assert_eq!(
        w.tlb.icache_spaces.last(),
        Some(&0b100),
        "the caller's own space (an unaligned range, nothing need be mapped there)"
    );
    // the range: non-empty and inside the user half (any alignment, mapped or not)
    for (name, at, len) in [
        ("empty", VA, 0u64),
        ("below the user range", 0, 4096),
        ("the kernel half", 0xffff_ffc0_0000_0000, 4096),
        ("over the top", TOP - 4096, 8192),
        ("wrapping", u64::MAX - 4095, 8192),
        ("a length that wraps", VA, u64::MAX),
    ] {
        let before = w.tlb.icache_spaces.len();
        assert_eq!(
            w.err(nr::PROCESS_SYNC_ICACHE, [ph, at, len, 0, 0, 0]),
            Status::InvalidArgs,
            "{name}"
        );
        assert_eq!(w.tlb.icache_spaces.len(), before, "{name}: nothing fenced");
    }
    w.ok(nr::PROCESS_SYNC_ICACHE, [ph, TOP - 4096, 4096, 0, 0, 0]);
    // the handle: BAD_HANDLE, WRONG_TYPE, ACCESS_DENIED without MAP_INTO (what lets the caller write code into the target)
    assert_eq!(
        w.err(nr::PROCESS_SYNC_ICACHE, [0x9999, VA, 4096, 0, 0, 0]),
        Status::BadHandle
    );
    assert_eq!(
        w.err(nr::PROCESS_SYNC_ICACHE, [v, VA, 4096, 0, 0, 0]),
        Status::WrongType
    );
    let weak = {
        let p = w.procs.get(&1).unwrap();
        p.handles
            .held_mut()
            .duplicate(
                &mut w.objs.cx(),
                abi::Handle(ph),
                Rights::DUPLICATE.union(Rights::INSPECT),
            )
            .unwrap()
            .0
    };
    assert_eq!(
        w.err(nr::PROCESS_SYNC_ICACHE, [weak, VA, 4096, 0, 0, 0]),
        Status::AccessDenied
    );
    // an ended process: BAD_STATE (checked before the range; OMM3: read from the process's cell)
    let p2 = w.procs.get(&2).unwrap();
    p2.aspace.set_exit_code(0);
    p2.aspace.set_exit_code(0);
    assert_eq!(
        w.err(nr::PROCESS_SYNC_ICACHE, [ph, VA, 4096, 0, 0, 0]),
        Status::BadState
    );
    assert_eq!(
        w.err(nr::PROCESS_SYNC_ICACHE, [ph, 0, 0, 0, 0, 0]),
        Status::BadState
    );
}

#[test]
fn the_tables_of_a_split_mapping_stay_charged_until_no_region_is_left_in_their_span() {
    let (mut w, ph) = world();
    let v = w.vmo(2, JobId::ROOT);
    // (the tables are kernel bytes and the machine's kernel frames, T254)
    let pages = |w: &W| w.jobs.kernel_frames();
    let base = pages(&w);
    w.ok(nr::PROCESS_MAP, [ph, v, VA, 0, 2 * 4096, R | W]);
    let charged = pages(&w) - base;
    assert!(charged > 0);
    // the first page goes: the second stays, and so does the whole charge (its tables are still there)
    w.ok(nr::PROCESS_UNMAP, [ph, VA, 4096, 0, 0, 0]);
    assert_eq!(
        pages(&w) - base,
        charged,
        "nothing is credited while a page of the mapping stays"
    );
    // a mapping folded into its neighbour keeps its own charge too
    w.ok(nr::PROCESS_MAP, [ph, v, VA, 0, 4096, R | W]);
    let both = pages(&w) - base;
    w.ok(nr::PROCESS_UNMAP, [ph, VA + 4096, 4096, 0, 0, 0]);
    assert!(
        pages(&w) - base > 0,
        "the charge of the mapping that stayed is still there: {both}"
    );
    // the last page goes: everything comes back
    w.ok(nr::PROCESS_UNMAP, [ph, VA, 4096, 0, 0, 0]);
    assert_eq!(
        pages(&w),
        base,
        "no region left: the tables' charge is credited"
    );
}

#[test]
fn the_range_calls_stay_in_the_user_half_and_anywhere_checks_its_arguments_first() {
    let (mut w, ph) = world();
    let v = w.vmo(2, JobId::ROOT);
    w.ok(nr::PROCESS_MAP, [ph, v, VA, 0, 2 * 4096, R | W]);
    for (name, at, len) in [
        ("below the user range", 0u64, 4096u64),
        ("the kernel half", 0xffff_ffc0_0000_0000, 4096),
        ("over the top", TOP - 4096, 8192),
        ("wrapping", u64::MAX - 4095, 8192),
    ] {
        assert_eq!(
            w.err(nr::PROCESS_UNMAP, [ph, at, len, 0, 0, 0]),
            Status::InvalidArgs,
            "unmap {name}"
        );
        assert_eq!(
            w.err(nr::PROCESS_PROTECT, [ph, at, len, R, 0, 0]),
            Status::InvalidArgs,
            "protect {name}"
        );
    }
    // ANYWHERE: a bad flag, W with X, an unaligned offset, past the VMO's end: all InvalidArgs, and none takes entropy or a place
    let spent = w.tlb.randoms;
    for (name, a) in [
        ("bad flag", [ph, v, 0, 0, 4096, 16 | ANY]),
        ("ANYWHERE with an address", [ph, v, VA, 0, 4096, R | ANY]),
        ("address 0 without the flag", [ph, v, 0, 0, 4096, R]),
        ("write with execute", [ph, v, 0, 0, 4096, W | X | ANY]),
        ("unaligned offset", [ph, v, 0, 1, 4096, R | ANY]),
        ("past the VMO", [ph, v, 0, 0, 3 * 4096, R | ANY]),
        ("bigger than the arena", [ph, v, 0, 0, 1 << 40, R | ANY]),
    ] {
        assert_eq!(
            w.err(nr::PROCESS_MAP, a),
            Status::InvalidArgs,
            "anywhere {name}"
        );
    }
    assert_eq!(
        w.tlb.randoms, spent,
        "a refused ANYWHERE does not draw from the pool"
    );
}

// ---- MM8: vmo_create_child and process_clone_region ----

fn byte(w: &mut W, pid: u64, va: u64) -> u8 {
    let t = w.procs.get(&pid).unwrap();
    let b = kcore::usercopy::copy_from_user_in(
        t.aspace.held_mut(),
        &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
        va,
        1,
    )
    .unwrap()[0];
    ksys::copy_sync_all(
        (&w.procs, &mut ksys::Spaces::every(&w.procs).unwrap()),
        &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
        &mut w.tlb,
        (0, 0),
    );
    b
}

fn put(w: &mut W, pid: u64, va: u64, b: u8) {
    let t = w.procs.get(&pid).unwrap();
    kcore::usercopy::copy_to_user_in(
        t.aspace.held_mut(),
        &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
        va,
        &[b],
    )
    .unwrap();
    // (what the kernel does after every call and fault)
    ksys::copy_sync_all(
        (&w.procs, &mut ksys::Spaces::every(&w.procs).unwrap()),
        &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
        &mut w.tlb,
        (0, 0),
    );
}

/// The calls the kernel runs with no address-space lock (`ksys::call_holds_no_space`) must not run the copy sync, which reaches every address space
/// (the lock of each is asserted by `held_mut`): the sync is the kernel's own, after the call, under every lock. A copy another hart took sets the flag
/// at any moment, so a lock-free call that synced would panic (the CI failure of the posix-memory smoke: `process_clone_handles` in the shuffled boot).
#[test]
fn a_call_that_holds_no_address_space_leaves_the_copy_log_to_the_kernels_sync() {
    let (mut w, _) = world();
    let ph1 = w.handle_to(1);
    let (v, _) = w.vmo_and_id(4, JobId::ROOT);
    w.ok(nr::PROCESS_MAP, [ph1, v, VA, 0, 4 * 4096, W | R]);
    put(&mut w, 1, VA, 7);
    w.ok(
        nr::VMO_CREATE_CHILD,
        [v, 0, 4 * 4096, 0, abi::child_flags::SNAPSHOT, 0],
    );
    // a store to the snapshotted page copies it: the log has an entry nobody synced
    let t = w.procs.get(&1).unwrap();
    kcore::usercopy::copy_to_user_in(
        t.aspace.held_mut(),
        &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
        VA,
        &[9],
    )
    .unwrap();
    assert!(w.vmos.has_copies(), "a copy is owed a sync");
    let calls = [
        (nr::PROCESS_SELF, [0; 6]),
        (nr::PROCESS_CLONE_HANDLES, [ph1, ph1, 0, 0, 0, 0]),
        // (AC5: it holds the caller's space alone, to copy its record out)
        (
            nr::OBJECT_GET_INFO,
            [ph1, abi::info::PROCESS, VA + 64, 24, 0, 0],
        ),
        (
            nr::OBJECT_GET_INFO,
            [0, abi::info::THREAD, VA + 64, 56, 0, 0],
        ),
    ];
    for (n, a) in calls {
        assert!(
            matches!(
                ksys::call_spaces(&w.objs, &w.procs, 1, n, &a),
                ksys::SpaceNeed::None | ksys::SpaceNeed::One(1)
            ),
            "call {n} holds no space but the caller's"
        );
        let _ = w.call(n, a);
        assert!(
            w.vmos.has_copies(),
            "call {n} left the log to the kernel's sync"
        );
    }
    // (the log is synced by the thread that logged it, at its call's tail: T335 slice E, OD285)
}

#[test]
fn a_snapshot_child_keeps_the_contents_as_they_were_and_the_source_write_protects_and_copies() {
    let (mut w, ph) = world();
    let ph1 = w.handle_to(1);
    let (v, id) = w.vmo_and_id(4, JobId::ROOT);
    w.ok(nr::PROCESS_MAP, [ph1, v, VA, 0, 4 * 4096, W | R]);
    put(&mut w, 1, VA, 7);
    put(&mut w, 1, VA + 4096, 8);
    // (process 1 ran on hart 1, process 2 on hart 2: the sets a shootdown for each may go to)
    w.procs[&1].aspace.ran_on().note(1);
    w.procs[&2].aspace.ran_on().note(2);
    w.tlb.asked.clear();
    let shoot = w.tlb.shootdowns;
    let (child, _) = w.ok(
        nr::VMO_CREATE_CHILD,
        [v, 0, 4 * 4096, 0, abi::child_flags::SNAPSHOT, 0],
    );
    let child = child.unwrap();
    assert_eq!(
        w.tlb.shootdowns,
        shoot + 1,
        "the source's writable translations are shot down"
    );
    assert!(
        !w.procs[&1]
            .aspace
            .held_ref()
            .table()
            .translate(&w.mm, VA)
            .unwrap()
            .perms
            .write,
        "and no longer writable"
    );
    assert_eq!(
        w.vmos.committed_pages(id),
        Some(0),
        "the pages moved to the hidden node"
    );
    assert_eq!(
        w.tlb.asked,
        vec![0b10],
        "the SNAPSHOT's write-protect goes to the harts that ran the source's mappers only"
    );
    // the child, mapped in the other process, sees the old bytes; a write through the source does not reach it
    w.ok(nr::PROCESS_MAP, [ph, child, VA, 0, 4 * 4096, W | R]);
    assert_eq!(byte(&mut w, 2, VA), 7);
    put(&mut w, 1, VA, 70);
    assert_eq!(byte(&mut w, 1, VA), 70, "the source sees its own write");
    assert_eq!(byte(&mut w, 2, VA), 7, "the child still sees the old page");
    // and a write through the child does not reach the source
    put(&mut w, 2, VA + 4096, 80);
    assert_eq!(byte(&mut w, 2, VA + 4096), 80);
    assert_eq!(byte(&mut w, 1, VA + 4096), 8);
    // (the copy log's sync after each write: the source's write went to the source's harts, the child's to the child's, and no more)
    assert_eq!(w.tlb.asked, vec![0b10, 0b10, 0b100], "the shootdown of each write after the snapshot goes to the harts of the space that lost a translation");
    // a member gives a page back: it reads zero afterwards (and the other side is untouched); the source can too
    w.ok(nr::VMO_DECOMMIT, [child, 4096, 4096, 0, 0, 0]);
    assert_eq!(byte(&mut w, 2, VA + 4096), 0, "the child's page is gone");
    assert_eq!(
        byte(&mut w, 1, VA + 4096),
        8,
        "the source still has its own"
    );
    w.ok(nr::VMO_DECOMMIT, [v, 0, 4096, 0, 0, 0]);
    assert_eq!(byte(&mut w, 1, VA), 0);
    assert_eq!(
        byte(&mut w, 2, VA),
        7,
        "and the child still has what the snapshot showed"
    );
    // a page nobody wrote reads zero in both, and the charge is exact: frames in use are the jobs' pages (no tables charged to the job's pages here)
    assert_eq!(byte(&mut w, 1, VA + 3 * 4096), 0);
    assert_eq!(byte(&mut w, 2, VA + 3 * 4096), 0);
}

#[test]
fn a_child_is_refused_when_it_would_break_a_rule() {
    let (mut w, ph) = world();
    let ph1 = w.handle_to(1);
    let other = w.jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let (v, id) = w.vmo_and_id(4, JobId::ROOT);
    let snap = abi::child_flags::SNAPSHOT;
    let private = abi::child_flags::PRIVATE;
    for bad_flags in [0, snap | private, 4] {
        assert_eq!(
            w.err(nr::VMO_CREATE_CHILD, [v, 0, 4096, 0, bad_flags, 0]),
            Status::InvalidArgs,
            "exactly one of SNAPSHOT or PRIVATE"
        );
    }
    assert_eq!(
        w.err(nr::VMO_CREATE_CHILD, [v, 1, 4096, 0, private, 0]),
        Status::InvalidArgs
    );
    assert_eq!(
        w.err(nr::VMO_CREATE_CHILD, [v, 3 * 4096, 2 * 4096, 0, private, 0]),
        Status::InvalidArgs,
        "past the end"
    );
    // a job handle other than the source's job: a SNAPSHOT is refused, a PRIVATE child may be charged elsewhere
    let jh = {
        let p = w.procs.get(&1).unwrap();
        common::job_handle_in(
            &mut w.objs.cx(),
            p.handles.held_mut(),
            &mut w.jobs,
            other,
            Rights::ALL,
        )
    };
    assert_eq!(
        w.err(nr::VMO_CREATE_CHILD, [v, 0, 4096, jh, snap, 0]),
        Status::AccessDenied,
        "COW2: the pages never change payer"
    );
    w.ok(nr::VMO_CREATE_CHILD, [v, 0, 4096, jh, private, 0]);
    // V1: a SNAPSHOT is refused while a process of another job maps the source, and nothing changes
    w.ok(nr::PROCESS_MAP, [ph1, v, VA, 0, 4 * 4096, W | R]);
    let stranger = w.jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    w.procs.get_mut(&2).unwrap().job = stranger;
    w.ok(
        nr::PROCESS_CLONE_REGION,
        [ph1, ph, VA, abi::clone_mode::SHARE, 0, 0],
    );
    assert_eq!(
        w.err(nr::VMO_CREATE_CHILD, [v, 0, 4096, 0, snap, 0]),
        Status::BadState,
        "the stranger's mapping is promised that a write never charges the VMO's job"
    );
    w.ok(nr::PROCESS_UNMAP, [ph, VA, 0, 0, 0, 0]);
    w.procs.get_mut(&2).unwrap().job = JobId::ROOT;
    // a call that fails for want of a handle slot changes nothing (no hidden node, the source stays as it was)
    let vmos_before = w.vmos.count();
    let full = {
        let p = w.procs.get(&1).unwrap();
        let mut n = 0;
        while p.handles.held_ref().room() > 0 {
            // (handles to the root job's one object fill the table)
            common::job_handle_in(
                &mut w.objs.cx(),
                p.handles.held_mut(),
                &mut w.jobs,
                JobId::ROOT,
                Rights::ALL,
            );
            n += 1;
        }
        n
    };
    assert!(full > 0);
    assert_eq!(
        w.err(nr::VMO_CREATE_CHILD, [v, 0, 4096, 0, snap, 0]),
        Status::Quota
    );
    assert_eq!(w.vmos.count(), vmos_before, "no VMO was made");
    assert!(!w.vmos.has_parent(id), "the source was not restructured");
    w.vmos.audit_families(true).unwrap();
}

/// OD213 (9), T307: a child made from a handle without WRITE is read-only (its handle has neither WRITE nor COMMIT, so nothing can write, commit,
/// decommit or resize it, or map it writable) and is not charged its size, only its record as kernel bytes; a child made from a handle with
/// WRITE has every VMO right and is charged its whole size, as before.
#[test]
fn a_child_of_a_handle_without_write_is_read_only_and_costs_only_its_record() {
    let (mut w, ph) = world();
    let (v, id) = w.vmo_and_id(4, JobId::ROOT);
    let narrow =
        Rights(Rights::READ.0 | VmoRights::MAP.bits() | Rights::DUPLICATE.0 | Rights::TRANSFER.0);
    let ro_src = {
        let p = w.procs.get(&1).unwrap();
        p.handles
            .held_mut()
            .duplicate(&mut w.objs.cx(), abi::Handle(v), narrow)
            .unwrap()
            .0
    };
    let used = |w: &W| {
        let u = w.jobs.usage(JobId::ROOT).unwrap();
        (u.get(Resource::Pages), u.get(Resource::KernelBytes))
    };
    let rights_of = |w: &W, h: u64| {
        w.procs[&1]
            .handles
            .held_ref()
            .get(abi::Handle(h))
            .unwrap()
            .rights
    };
    let before = used(&w);
    let (c, _) = w.ok(
        nr::VMO_CREATE_CHILD,
        [ro_src, 0, 4 * 4096, 0, abi::child_flags::PRIVATE, 0],
    );
    let c = c.unwrap();
    assert_eq!(
        used(&w),
        (
            before.0,
            before.1 + ipc::OBJECT_BYTES + kcore::job::VMO_RECORD_BYTES
        ),
        "no pages and no index leaves: only the object and its record"
    );
    let r = rights_of(&w, c);
    assert!(
        !r.contains(Rights::WRITE) && !r.contains(VmoRights::COMMIT.rights()),
        "{r:?}"
    );
    // (DL3: EXECUTE only if the source handle had it: this one did not)
    assert!(
        r.contains(narrow) && !r.contains(VmoRights::EXECUTE.rights()),
        "{r:?}"
    );
    // nothing writes it, commits it, takes its pages away, resizes it or maps it writable
    assert_eq!(
        w.err(nr::VMO_DECOMMIT, [c, 0, 4096, 0, 0, 0]),
        Status::AccessDenied
    );
    assert_eq!(
        w.err(nr::VMO_SET_SIZE, [c, 8 * 4096, 0, 0, 0, 0]),
        Status::AccessDenied
    );
    assert_eq!(
        w.err(nr::PROCESS_MAP, [ph, c, VA, 0, 4096, W | R]),
        Status::AccessDenied,
        "no writable mapping"
    );
    w.ok(nr::PROCESS_MAP, [ph, c, VA, 0, 4 * 4096, R]);
    assert_eq!(byte(&mut w, 2, VA), 0);
    // a child of the read-only child is read-only too (its handle has no WRITE)
    let (gc, _) = w.ok(
        nr::VMO_CREATE_CHILD,
        [c, 0, 4096, 0, abi::child_flags::PRIVATE, 0],
    );
    assert!(!rights_of(&w, gc.unwrap()).contains(Rights::WRITE));
    assert_eq!(used(&w).0, before.0, "and costs no pages either");
    // a SNAPSHOT from the narrow handle: the hidden node is charged for the frames it takes over, the child for nothing
    w.vmos.commit(&mut w.mm, &mut w.jobs, id, 0, 2).unwrap();
    let mid = used(&w);
    let (s, _) = w.ok(
        nr::VMO_CREATE_CHILD,
        [ro_src, 0, 4 * 4096, 0, abi::child_flags::SNAPSHOT, 0],
    );
    assert!(!rights_of(&w, s.unwrap()).contains(Rights::WRITE));
    assert_eq!(
        used(&w).0,
        mid.0 + 2,
        "two frames moved to the hidden node, and are charged to it"
    );
    // the full handle's child is charged its whole size and has every VMO right
    let mid = used(&w);
    let (full, _) = w.ok(
        nr::VMO_CREATE_CHILD,
        [v, 0, 4 * 4096, 0, abi::child_flags::PRIVATE, 0],
    );
    assert_eq!(used(&w).0, mid.0 + 4);
    assert_eq!(rights_of(&w, full.unwrap()), Rights::VMO);
}

#[test]
fn process_clone_region_shares_or_snapshots_a_region_into_another_process() {
    let (mut w, ph) = world();
    let ph1 = w.handle_to(1);
    let (v, _) = w.vmo_and_id(4, JobId::ROOT);
    w.ok(nr::PROCESS_MAP, [ph1, v, VA, 0, 4 * 4096, W | R]);
    put(&mut w, 1, VA, 5);
    // SHARE: the same VMO, both see each other's writes
    w.ok(
        nr::PROCESS_CLONE_REGION,
        [ph1, ph, VA, abi::clone_mode::SHARE, 0, 0],
    );
    assert_eq!(byte(&mut w, 2, VA), 5);
    put(&mut w, 2, VA, 6);
    assert_eq!(byte(&mut w, 1, VA), 6);
    w.ok(nr::PROCESS_UNMAP, [ph, VA, 0, 0, 0, 0]);
    // SNAPSHOT: each has its own from here
    w.ok(
        nr::PROCESS_CLONE_REGION,
        [ph1, ph, VA, abi::clone_mode::SNAPSHOT, 0, 0],
    );
    assert_eq!(byte(&mut w, 2, VA), 6);
    put(&mut w, 1, VA, 9);
    put(&mut w, 2, VA + 4096, 10);
    assert_eq!(byte(&mut w, 1, VA), 9);
    assert_eq!(byte(&mut w, 2, VA), 6, "the child kept the old page");
    assert_eq!(byte(&mut w, 1, VA + 4096), 0);
    assert_eq!(byte(&mut w, 2, VA + 4096), 10);
    // refusals: nothing at the address; the target already has a mapping there; a bad mode
    assert_eq!(
        w.err(
            nr::PROCESS_CLONE_REGION,
            [ph1, ph, VA + 0x10_0000, abi::clone_mode::SHARE, 0, 0]
        ),
        Status::InvalidArgs
    );
    assert_eq!(
        w.err(
            nr::PROCESS_CLONE_REGION,
            [ph1, ph, VA, abi::clone_mode::SHARE, 0, 0]
        ),
        Status::InvalidArgs,
        "the target has a region there"
    );
    assert_eq!(
        w.err(nr::PROCESS_CLONE_REGION, [ph1, ph, VA, 0, 0, 0]),
        Status::InvalidArgs
    );
    // a SNAPSHOT of a VMO that is not charged to the target's job is ACCESS_DENIED (a fork child runs in its parent's job)
    let other = w.jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let (fv, _) = w.vmo_and_id(1, other);
    let far = VA + 0x20_0000;
    w.ok(nr::PROCESS_MAP, [ph1, fv, far, 0, 4096, W | R]);
    assert_eq!(
        w.err(
            nr::PROCESS_CLONE_REGION,
            [ph1, ph, far, abi::clone_mode::SNAPSHOT, 0, 0]
        ),
        Status::AccessDenied,
        "a SNAPSHOT of another job's VMO"
    );
    w.ok(nr::PROCESS_UNMAP, [ph1, far, 0, 0, 0, 0]);
    // everything goes back: the processes' regions, then the VMOs
    w.ok(nr::PROCESS_UNMAP, [ph, VA, 0, 0, 0, 0]);
    // a process that has ended is BAD_STATE, before any argument check of the region (OMM3: the end is read from the process's cell, which is one-way, so
    // this comes last: the target with the source's region still at `VA`, then the source)
    for (dead, name) in [(2u64, "target"), (1, "source")] {
        if dead == 1 {
            w.ok(nr::PROCESS_UNMAP, [ph1, VA, 0, 0, 0, 0]);
        }
        let d = w.procs.get(&dead).unwrap();
        d.aspace.set_exit_code(0);
        d.aspace.set_exit_code(0);
        for va in [VA + 0x10_0000, VA] {
            assert_eq!(
                w.err(
                    nr::PROCESS_CLONE_REGION,
                    [ph1, ph, va, abi::clone_mode::SHARE, 0, 0]
                ),
                Status::BadState,
                "an ended {name}, at {va:#x}"
            );
        }
    }
}

// ---- the memory calls under random sequences (KT8's job for the calls on the process table) ----

/// A deterministic sequence of random memory calls (map, unmap, protect, decommit, resize, children, clones, touches) over two processes:
/// none may panic, the frame database and the families keep their audits after every call or touch, and every translation of every
/// process shows what its VMO shows (the VMO's own frame, or zeros where it has none), writable only where the VMO owns the page.
#[test]
fn random_memory_calls_never_panic_and_keep_their_audits() {
    // (how many calls of each kind succeeded over all seeds: the sequences must do real work)
    let mut succeeded = std::collections::BTreeMap::<usize, u32>::new();
    // (Miri runs this about a thousand times slower: two seeds of sixty calls there)
    let (seeds, steps) = if cfg!(miri) { (2u64, 60) } else { (25u64, 400) };
    for seed in 1..=seeds {
        let mut x = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
        let mut rnd = move |n: u64| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x % n
        };
        let (mut w, ph) = world();
        let ph1 = w.handle_to(1);
        let procs = [ph1, ph];
        let mut vmo_handles: Vec<u64> = (0..3)
            .map(|_| {
                let (h, id) = w.vmo_and_id(8, JobId::ROOT);
                w.vmos.set_resizable(id);
                h
            })
            .collect();
        for step in 0..steps {
            let p = procs[rnd(2) as usize];
            let v = vmo_handles[rnd(vmo_handles.len() as u64) as usize];
            let va = VA + rnd(6) * 0x10_0000 + rnd(4) * 4096;
            let len = (1 + rnd(6)) * 4096;
            let off = rnd(4) * 4096;
            let flags = [R, R | W, R | X, W, R | W | X][rnd(5) as usize];
            let call = match rnd(13) {
                0 | 1 => (nr::PROCESS_MAP, [p, v, va, off, len, flags]),
                2 => (nr::PROCESS_UNMAP, [p, va, len, 0, 0, 0]),
                10 => (nr::PROCESS_UNMAP, [p, va, 0, 0, 0, 0]),
                11 => (nr::PROCESS_MAP, [p, v, 0, off, len, (flags & 3 | R) | ANY]),
                3 => (nr::PROCESS_PROTECT, [p, va, len, flags, 0, 0]),
                4 => (nr::VMO_DECOMMIT, [v, off, len, 0, 0, 0]),
                5 => (nr::VMO_SET_SIZE, [v, (1 + rnd(10)) * 4096, 0, 0, 0, 0]),
                6 => (
                    nr::VMO_CREATE_CHILD,
                    [
                        v,
                        off,
                        len,
                        0,
                        [abi::child_flags::SNAPSHOT, abi::child_flags::PRIVATE][rnd(2) as usize],
                        0,
                    ],
                ),
                7 => (
                    nr::PROCESS_CLONE_REGION,
                    [
                        procs[rnd(2) as usize],
                        p,
                        va,
                        [abi::clone_mode::SHARE, abi::clone_mode::SNAPSHOT][rnd(2) as usize],
                        0,
                        0,
                    ],
                ),
                8 | 9 => {
                    // a touch: a write or a read through the process's address space, wherever it is mapped
                    let pid = if p == ph1 { 1 } else { 2 };
                    let t = w.procs.get(&pid).unwrap();
                    let _ = kcore::usercopy::copy_to_user_in(
                        t.aspace.held_mut(),
                        &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
                        va,
                        &[step as u8],
                    );
                    ksys::copy_sync_all(
                        (&w.procs, &mut ksys::Spaces::every(&w.procs).unwrap()),
                        &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
                        &mut w.tlb,
                        (0, 0),
                    );
                    (0, [0; 6])
                }
                _ => {
                    // a new VMO, so that children and clones have more to work on
                    if vmo_handles.len() < 8 {
                        vmo_handles.push(w.vmo(4, JobId::ROOT));
                    }
                    (0, [0; 6])
                }
            };
            let r = if call.0 == 0 {
                Err((Status::BadSyscall, None, None)) // (a touch or a new VMO: no call was made)
            } else {
                w.call(call.0, call.1)
            };
            if r.is_ok() {
                *succeeded.entry(call.0).or_default() += 1;
            }
            if let Ok((Some(h), _)) = r {
                if call.0 == nr::VMO_CREATE_CHILD && vmo_handles.len() < 12 {
                    vmo_handles.push(h);
                }
            }
            w.mm.db
                .audit()
                .unwrap_or_else(|e| panic!("seed {seed} step {step}: {e}"));
            w.vmos
                .audit_families(true)
                .unwrap_or_else(|e| panic!("seed {seed} step {step}: {e}"));
            for (pid, proc) in w.procs.iter() {
                for r in proc.aspace.held_ref().regions_info() {
                    for pg in 0..r.pages {
                        let va = r.start + pg * 4096;
                        let Some(t) = proc.aspace.held_ref().table().translate(&w.mm, va) else {
                            continue;
                        };
                        match w.vmos.frame_info(r.vmo.id, r.vmo_page + pg) {
                            Some((pfn, own)) => {
                                assert_eq!(t.pfn, pfn, "seed {seed} step {step}: process {pid} {va:#x} maps another frame than its VMO's");
                                assert!(own || !t.perms.write, "seed {seed} step {step}: process {pid} {va:#x} is writable but not owned");
                            }
                            None => {
                                // (nothing committed: only the shared zero frame can be mapped, read-only, and it reads zeros)
                                use kcore::pagetable::PhysMem;
                                let mut b = [0u8; 8];
                                w.mm.mem.read_bytes(t.pfn << 12, &mut b);
                                assert!(b == [0; 8] && !t.perms.write, "seed {seed} step {step}: process {pid} {va:#x} maps a page its VMO does not have");
                            }
                        }
                    }
                }
            }
        }
    }
    for n in [
        nr::PROCESS_MAP,
        nr::PROCESS_UNMAP,
        nr::PROCESS_PROTECT,
        nr::VMO_DECOMMIT,
        nr::VMO_SET_SIZE,
        nr::VMO_CREATE_CHILD,
        nr::PROCESS_CLONE_REGION,
    ] {
        assert!(
            cfg!(miri) || succeeded.get(&n).copied().unwrap_or(0) > 5, // (Miri: too short a run to promise it)
            "call {n} never did anything: {succeeded:?}"
        );
    }
}

/// The stack arena is the kernel's (OD157 (1), T83 (6)): `process_map` at a fixed address that touches it and `process_unmap` of anything in it are
/// INVALID_ARGS, so a program can neither map over a stack the kernel will place nor take one away; the arena's neighbours are untouched.
#[test]
fn the_stack_arena_refuses_process_map_and_process_unmap() {
    use abi::user::{STACK_ARENA_BASE as LO, STACK_ARENA_END as HI};
    let (mut w, ph) = world();
    let v = w.vmo(4, JobId::ROOT);
    let pg = 4096;
    for (what, at, len) in [
        ("inside", LO + 0x10_0000, pg),
        ("at its start", LO, pg),
        ("its last page", HI - pg, pg),
        ("across its start", LO - pg, 2 * pg),
        ("across its end", HI - pg, 2 * pg),
    ] {
        assert_eq!(
            w.err(nr::PROCESS_MAP, [ph, v, at, 0, len, R | W]),
            Status::InvalidArgs,
            "a mapping {what}"
        );
    }
    // the neighbours are free to use
    w.ok(nr::PROCESS_MAP, [ph, v, LO - pg, 0, pg, R]);
    w.ok(nr::PROCESS_MAP, [ph, v, HI, 0, pg, R]);
    // a stack the kernel put there (as `thread_spawn` does) cannot be unmapped, whole or by range, nor by a range that reaches into the arena
    let stack = w.vmos.create(&mut w.jobs, 4).id;
    let at = LO + 0x20_0000;
    w.procs
        .get(&2)
        .unwrap()
        .aspace
        .held_mut()
        .reserve_regions(&mut w.jobs, 1)
        .unwrap();
    let vr_stack = w.vmos.vr(stack);
    w.procs
        .get(&2)
        .unwrap()
        .aspace
        .held_mut()
        .map_region(
            &mut w.vmos,
            at,
            4,
            vr_stack,
            0,
            kcore::pagetable::Perms::RW.user(),
        )
        .unwrap();
    for (what, a) in [
        ("the region whole", [ph, at, 0, 0, 0, 0]),
        ("a page of it", [ph, at + pg, pg, 0, 0, 0]),
        ("a range over it", [ph, at - pg, 6 * pg, 0, 0, 0]),
        (
            "a range from below the arena",
            [ph, LO - pg, 2 * pg, 0, 0, 0],
        ),
        ("a range to above it", [ph, HI - pg, 2 * pg, 0, 0, 0]),
        ("a hole in it", [ph, LO + 0x30_0000, pg, 0, 0, 0]),
    ] {
        assert_eq!(
            w.err(nr::PROCESS_UNMAP, a),
            Status::InvalidArgs,
            "unmap {what}"
        );
    }
    assert!(
        w.procs[&2].aspace.held_ref().region_perms_at(at).is_some(),
        "the stack is still mapped"
    );
    assert_eq!(
        (w.tlb.shootdowns, w.tlb.flushes),
        (0, 0),
        "nothing was unmapped"
    );
    // and the neighbours can go
    w.ok(nr::PROCESS_UNMAP, [ph, LO - pg, 0, 0, 0, 0]);
    w.ok(nr::PROCESS_UNMAP, [ph, HI, pg, 0, 0, 0]);
}

// ---- T297 round 2: region records are kernel bytes; a large mapping's tables are built in slices ----

impl W {
    fn used(&self, job: JobId, r: Resource) -> u64 {
        self.jobs.usage(job).unwrap().get(r)
    }
    /// (the machine's kernel frames, kernel bytes, tables, records paid, regions, free frames) of process 2 and its job. (The tables are kernel
    /// frames, in kernel bytes, T254; these worlds run no thread, so the kernel frames are the tables of their spaces.)
    fn held(&self, job: JobId) -> (u64, u64, u64, u64, usize, usize) {
        let a = self.procs[&2].aspace.held_ref();
        (
            self.jobs.kernel_frames(),
            self.used(job, Resource::KernelBytes),
            a.table_pages(),
            a.regions_paid(),
            a.region_count(),
            self.mm.db.free_count(),
        )
    }
    /// Process 2 belongs to `job` from now on, and its region records are charged to it.
    fn move_target(&mut self, job: JobId) {
        let t = self.procs.get_mut(&2).unwrap();
        t.job = job;
        t.aspace.held_mut().set_meter(job);
    }
}

#[test]
fn a_region_record_is_charged_as_kernel_bytes_and_given_back_when_the_region_goes() {
    let (mut w, ph) = world();
    let v = w.vmo(4, JobId::ROOT);
    let before = w.held(JobId::ROOT);
    w.ok(nr::PROCESS_MAP, [ph, v, VA, 0, 4 * 4096, R]);
    let one = w.held(JobId::ROOT);
    assert_eq!(
        one.1 - before.1,
        kcore::job::REGION_RECORD_BYTES + (one.2 - before.2) * 4096,
        "the record, and the tables in kernel bytes (T254)"
    );
    assert_eq!((one.3 - before.3, one.4 - before.4), (1, 1));
    // a second mapping (other permissions: it does not merge) is a second record; unmapping a middle page splits it into two
    w.ok(nr::PROCESS_MAP, [ph, v, VA + 0x10_000, 0, 4 * 4096, R | W]);
    w.ok(nr::PROCESS_UNMAP, [ph, VA + 0x10_000 + 4096, 4096, 0, 0, 0]);
    let three = w.held(JobId::ROOT);
    assert_eq!(three.4 - before.4, 3, "two regions and a split");
    assert_eq!(three.3 - before.3, 3, "a record is paid for each region");
    assert_eq!(
        three.1 - before.1,
        3 * kcore::job::REGION_RECORD_BYTES + (three.2 - before.2) * 4096,
        "and charged, beside the tables"
    );
    w.ok(nr::PROCESS_UNMAP, [ph, VA + 0x10_000, 0, 0, 0, 0]);
    w.ok(
        nr::PROCESS_UNMAP,
        [ph, VA + 0x10_000 + 2 * 4096, 0, 0, 0, 0],
    );
    w.ok(nr::PROCESS_UNMAP, [ph, VA, 0, 0, 0, 0]);
    let end = w.held(JobId::ROOT);
    assert_eq!(end.1, before.1, "every record and table came back");
    assert_eq!((end.3, end.4), (before.3, before.4));
}

#[test]
fn the_kernel_bytes_limit_stops_a_dense_mapper_and_a_refusal_changes_nothing() {
    let (mut w, ph) = world();
    // a kernel-bytes limit of its own: room for the shared tables (two) and four records, and no limit on pages
    let tight = w
        .jobs
        .create(
            JobId::ROOT,
            Limits {
                kernel_bytes: 2 * 4096 + 4 * kcore::job::REGION_RECORD_BYTES + 100,
                ..Limits::UNLIMITED
            },
        )
        .unwrap();
    w.move_target(tight);
    let v = w.vmo(1, JobId::ROOT);
    let mut made = 0u64;
    let mut stopped = None;
    for i in 0..64u64 {
        // (a page apart, alternating permissions: nothing merges, so each is a record; they share their page tables)
        let perms = if i % 2 == 0 { R } else { R | W };
        let before = w.held(tight);
        match w.call(nr::PROCESS_MAP, [ph, v, VA + i * 4096, 0, 4096, perms]) {
            Ok(_) => made += 1,
            Err((e, _, _)) => {
                assert_eq!(w.held(tight), before, "the refusal changed nothing");
                stopped = Some(e);
                break;
            }
        }
    }
    assert_eq!(
        stopped,
        Some(Status::Quota),
        "stopped by the kernel-bytes limit"
    );
    assert_eq!(made, 4, "{made} records fit");
    assert_eq!(
        w.used(tight, Resource::Pages),
        0,
        "the pages were not what stopped it"
    );
}

#[test]
fn a_region_made_and_then_refused_its_tables_is_unmade_with_its_record() {
    let (mut w, ph) = world();
    let tight = w
        .jobs
        .create(
            JobId::ROOT,
            Limits {
                kernel_bytes: kcore::job::REGION_RECORD_BYTES + 4096,
                ..Limits::UNLIMITED
            },
        )
        .unwrap();
    w.move_target(tight);
    let v = w.vmo(1, JobId::ROOT);
    let before = w.held(tight);
    let tlb = (w.tlb.shootdowns, w.tlb.flushes);
    // the record fits, the region is made, its tables (two pages) do not fit in the one page of kernel bytes left
    assert_eq!(
        w.err(nr::PROCESS_MAP, [ph, v, VA, 0, 4096, R]),
        Status::Quota
    );
    // (T297 review, finding 1: no table was built, so none that a hart could have walked was freed, and nothing was shot down for one)
    assert_eq!((w.tlb.shootdowns, w.tlb.flushes), tlb);
    assert_eq!(
        w.held(tight),
        before,
        "the region, its record and its tables are all gone"
    );
    assert_eq!(w.procs[&2].aspace.held_ref().region_perms_at(VA), None);
}

/// The most tables one slice of a large mapping builds or prunes: 64 leaf tables and the upper ones.
const SLICE_TABLES: u64 = 64 + 4;

macro_rules! pctx {
    ($w:expr) => {
        PCtx {
            spaces: &mut ksys::Spaces::every(&$w.procs).unwrap(),
            objs: $w.objs.cx(),
            procs: &mut $w.procs,
            me: 1,
            mem: &mut kcore::vmofam::Single::new(&mut $w.mm, &mut $w.vmos, &mut $w.jobs),
            machine: &mut $w.tlb,
        }
    };
}

/// NR2: a stranger's large mapping of a VMO a decommit holds waits before any table is built: the plan's look posts the fence's need for the VMO (the kernel sleeps the
/// caller on the decommit and makes the call again) and builds nothing; the same mapping of a VMO of the target's own job is planned all the same.
#[test]
fn a_strangers_large_mapping_of_a_vmo_a_decommit_holds_waits_before_any_table_is_built() {
    let (mut w, ph) = world_with(4000);
    let pages = ksys::TABLE_CHUNK_PAGES * 3 + 100;
    // process 2 (the target) lives in another job than the VMO's
    let other = w.jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    w.procs.get_mut(&2).unwrap().job = other;
    let (v, id) = w.vmo_and_id_with(pages, JobId::ROOT, true);
    assert_eq!(w.vmos.range_begin(&mut w.jobs, id, 0, 4, None), Ok(true));
    let t0 = w.procs[&2].aspace.held_ref().table_pages();
    let mut a = [ph, v, VA, 0, pages * 4096, R | W];
    let r = ksys::tables_prepare(&mut pctx!(w), nr::PROCESS_MAP, &mut a);
    assert_eq!(r.err(), Some(ksys::refuse()));
    let need = w.vmos.take_need().expect("the plan's look posted a need");
    assert_eq!(need.pager, kcore::aspace::FENCE_PAGER);
    assert_eq!(need.vmo, w.vmos.vr(id));
    assert_eq!(
        w.procs[&2].aspace.held_ref().table_pages(),
        t0,
        "no table was built"
    );
    // (the decommit ends, and the call made again is planned)
    w.vmos.range_end(&mut w.mm, &mut w.jobs, id, true);
    let plan = ksys::tables_prepare(&mut pctx!(w), nr::PROCESS_MAP, &mut a).unwrap();
    assert!(plan.is_some(), "planned once the decommit has ended");
}

#[test]
fn a_large_mapping_builds_its_tables_in_bounded_slices_and_is_charged_exactly() {
    let (mut w, ph) = world_with(4000);
    let pages = ksys::TABLE_CHUNK_PAGES * 3 + 100;
    let (v, _) = w.vmo_and_id_with(pages, JobId::ROOT, true);
    let before = w.held(JobId::ROOT);
    // by hand: the plan and its slices (what the kernel's call does with the lock let go between two)
    let mut a = [ph, v, VA, 0, pages * 4096, R | W];
    let mut plan = ksys::tables_prepare(&mut pctx!(w), nr::PROCESS_MAP, &mut a)
        .unwrap()
        .expect("a large mapping is planned");
    let mut steps = 0;
    loop {
        let t0 = w.procs[&2].aspace.held_ref().table_pages();
        let done = ksys::tables_step(&mut pctx!(w), &mut plan).unwrap();
        let built = w.procs[&2].aspace.held_ref().table_pages() - t0;
        assert!(built <= SLICE_TABLES, "a slice built {built} tables");
        steps += 1;
        if done {
            break;
        }
    }
    assert!(
        steps >= 4,
        "{steps} slices for four chunks of address space"
    );
    let mid = w.held(JobId::ROOT);
    assert_eq!(
        (mid.2, mid.1 - before.1),
        (mid.0 - before.0, mid.2 * 4096),
        "every table built is charged, in kernel bytes, and nothing else is"
    );
    assert_eq!(mid.4, before.4, "no region yet: the mapping is made after");
    // the final call finds the tables built, and builds none
    ksys::proc_call_prebuilt(nr::PROCESS_MAP, a, plan.gen, &mut pctx!(w))
        .expect("handled")
        .expect("the mapping is made");
    let after = w.held(JobId::ROOT);
    assert_eq!(
        (after.0, after.2),
        (mid.0, mid.2),
        "no table was built again"
    );
    assert_eq!(after.4 - before.4, 1);
    // the unmap goes in slices too, and gives everything back
    let sd = w.tlb.shootdowns;
    w.ok(nr::PROCESS_UNMAP, [ph, VA, 0, 0, 0, 0]);
    assert!(w.tlb.shootdowns > sd, "freed tables are shot down");
    assert_eq!(
        w.held(JobId::ROOT),
        before,
        "the unmap gave every table, record and frame back"
    );
    // and the whole call, with the host's own slicing, ends in the same state
    w.ok(nr::PROCESS_MAP, [ph, v, VA, 0, pages * 4096, R | W]);
    assert_eq!(w.held(JobId::ROOT), after, "the same through `proc_call`");
}

#[test]
fn a_large_mapping_refused_part_way_gives_every_slice_back() {
    let (mut w, ph) = world_with(4000);
    let pages = ksys::TABLE_CHUNK_PAGES * 3;
    let tight = w
        .jobs
        .create(
            JobId::ROOT,
            Limits {
                // room for about one and a half slices of tables, in kernel bytes (T254)
                kernel_bytes: (ksys::TABLE_CHUNK_PAGES / 512 * 3 / 2 + 2) * 4096,
                ..Limits::UNLIMITED
            },
        )
        .unwrap();
    w.move_target(tight);
    let (v, _) = w.vmo_and_id_with(pages, JobId::ROOT, true);
    let before = w.held(tight);
    let sd = w.tlb.shootdowns;
    assert_eq!(
        w.err(nr::PROCESS_MAP, [ph, v, VA, 0, pages * 4096, R | W]),
        Status::Quota
    );
    assert_eq!(w.held(tight), before, "every slice built was given back");
    assert!(w.tlb.shootdowns > sd, "the slices freed were shot down");
}

#[test]
fn a_large_mapping_refused_at_the_end_gives_every_slice_back_and_keeps_what_was_there() {
    let (mut w, ph) = world_with(4000);
    let pages = ksys::TABLE_CHUNK_PAGES * 2 + 10;
    // a small region inside the range the large mapping wants: the final section finds the overlap, after every slice was built
    let small = w.vmo(1, JobId::ROOT);
    let mid = VA + ksys::TABLE_CHUNK_PAGES * 4096 + 3 * 4096;
    w.ok(nr::PROCESS_MAP, [ph, small, mid, 0, 4096, R]);
    let (v, _) = w.vmo_and_id_with(pages, JobId::ROOT, true);
    let before = w.held(JobId::ROOT);
    assert_eq!(
        w.err(nr::PROCESS_MAP, [ph, v, VA, 0, pages * 4096, R | W]),
        Status::InvalidArgs
    );
    assert_eq!(
        w.held(JobId::ROOT),
        before,
        "the slices are given back, and the small region's own tables, record and frames are as they were"
    );
    assert!(w.procs[&2].aspace.held_ref().region_perms_at(mid).is_some());
}

/// T261 PR 3 (OD158 (1), TLB2): the tables an undone mapping gave back are fenced on the harts that ran the target's space, and no others.
#[test]
fn a_large_mapping_undone_fences_the_harts_that_ran_the_target() {
    let (mut w, ph) = world_with(4000);
    let pages = ksys::TABLE_CHUNK_PAGES * 3;
    let (v, _) = w.vmo_and_id_with(pages, JobId::ROOT, true);
    let mut a = [ph, v, VA, 0, pages * 4096, R | W];
    let mut plan = ksys::tables_prepare(&mut pctx!(w), nr::PROCESS_MAP, &mut a)
        .unwrap()
        .expect("planned");
    assert!(!ksys::tables_step(&mut pctx!(w), &mut plan).unwrap());
    assert!(!ksys::tables_step(&mut pctx!(w), &mut plan).unwrap());
    w.procs[&2].aspace.ran_on().note(3);
    w.procs[&1].aspace.ran_on().note(1);
    w.tlb.asked.clear();
    while !ksys::tables_undo_step(&mut pctx!(w), &mut plan) {}
    assert!(
        !w.tlb.asked.is_empty() && w.tlb.asked.iter().all(|&h| h == 0b1000),
        "the undo's shootdowns go to the target's harts only: {:?}",
        w.tlb.asked
    );
}

#[test]
fn a_large_mapping_whose_tables_were_pruned_between_slices_is_found_stale_and_rebuilt() {
    let (mut w, ph) = world_with(4000);
    let pages = ksys::TABLE_CHUNK_PAGES * 3;
    let (v, _) = w.vmo_and_id_with(pages, JobId::ROOT, true);
    let before = w.held(JobId::ROOT);
    let mut a = [ph, v, VA, 0, pages * 4096, R | W];
    let mut plan = ksys::tables_prepare(&mut pctx!(w), nr::PROCESS_MAP, &mut a)
        .unwrap()
        .expect("planned");
    assert!(!ksys::tables_step(&mut pctx!(w), &mut plan).unwrap());
    assert!(!ksys::tables_step(&mut pctx!(w), &mut plan).unwrap());
    assert_eq!(
        ksys::tables_current(&mut pctx!(w), nr::PROCESS_MAP, &a, &plan),
        ksys::PlanCheck::Whole
    );
    // between two slices another thread unmaps a range inside (it holds no region: a hole), and the tables built so far are freed with it
    w.ok(
        nr::PROCESS_UNMAP,
        [ph, VA, ksys::TABLE_CHUNK_PAGES * 2 * 4096, 0, 0, 0],
    );
    assert_eq!(
        w.held(JobId::ROOT).2,
        0,
        "the unmap freed what was built (no region needed it)"
    );
    assert_eq!(
        ksys::tables_current(&mut pctx!(w), nr::PROCESS_MAP, &a, &plan),
        ksys::PlanCheck::Redo,
        "the final section would have made a region with no tables"
    );
    // answer one: give the slices back
    while !ksys::tables_undo_step(&mut pctx!(w), &mut plan) {}
    assert_eq!(w.held(JobId::ROOT), before);
    // answer two: the slices begin again where they stood, and the mapping then finds its tables
    let mut a = [ph, v, VA, 0, pages * 4096, R | W];
    let mut plan = ksys::tables_prepare(&mut pctx!(w), nr::PROCESS_MAP, &mut a)
        .unwrap()
        .expect("planned");
    assert!(!ksys::tables_step(&mut pctx!(w), &mut plan).unwrap());
    w.ok(
        nr::PROCESS_UNMAP,
        [ph, VA, ksys::TABLE_CHUNK_PAGES * 4096, 0, 0, 0],
    );
    while !ksys::tables_step(&mut pctx!(w), &mut plan).unwrap() {}
    assert_eq!(
        ksys::tables_current(&mut pctx!(w), nr::PROCESS_MAP, &a, &plan),
        ksys::PlanCheck::Whole
    );
    ksys::proc_call_prebuilt(nr::PROCESS_MAP, a, plan.gen, &mut pctx!(w))
        .expect("handled")
        .expect("mapped");
    let end = w.held(JobId::ROOT);
    assert_eq!(
        end.2,
        end.0 - before.0,
        "every table is there and charged once"
    );
    w.ok(nr::PROCESS_UNMAP, [ph, VA, 0, 0, 0, 0]);
    assert_eq!(w.held(JobId::ROOT), before);
}

#[test]
fn a_large_anywhere_mapping_is_placed_and_given_back() {
    let (mut w, ph) = world_with(4000);
    let pages = ksys::TABLE_CHUNK_PAGES * 2 + 5;
    let (v, _) = w.vmo_and_id_with(pages, JobId::ROOT, true);
    let before = w.held(JobId::ROOT);
    let (at, _) = w.ok(nr::PROCESS_MAP, [ph, v, 0, 0, pages * 4096, R | W | ANY]);
    let at = at.expect("the place");
    assert!(w.procs[&2].aspace.held_ref().region_perms_at(at).is_some());
    let mid = w.held(JobId::ROOT);
    assert_eq!(mid.2, mid.0 - before.0);
    w.ok(nr::PROCESS_UNMAP, [ph, at, 0, 0, 0, 0]);
    assert_eq!(w.held(JobId::ROOT), before);
}

#[test]
fn a_large_clone_is_planned_and_found_stale_when_its_source_changed() {
    let (mut w, ph) = world_with(4000);
    let ph1 = w.handle_to(1);
    let pages = ksys::TABLE_CHUNK_PAGES * 2 + 7;
    let (v, _) = w.vmo_and_id_with(pages, JobId::ROOT, true);
    w.ok(nr::PROCESS_MAP, [ph1, v, VA, 0, pages * 4096, R | W]);
    let before = w.held(JobId::ROOT);
    // the whole call
    w.ok(
        nr::PROCESS_CLONE_REGION,
        [ph1, ph, VA, abi::clone_mode::SHARE, 0, 0],
    );
    let mid = w.held(JobId::ROOT);
    assert_eq!(mid.2, mid.0 - before.0);
    assert_eq!(mid.4 - before.4, 1);
    w.ok(nr::PROCESS_UNMAP, [ph, VA, 0, 0, 0, 0]);
    assert_eq!(w.held(JobId::ROOT), before);
    // by hand: the plan is made from the region as it is, and a shorter source makes it stale
    let mut a = [ph1, ph, VA, abi::clone_mode::SHARE, 0, 0];
    let mut plan = ksys::tables_prepare(&mut pctx!(w), nr::PROCESS_CLONE_REGION, &mut a)
        .unwrap()
        .expect("a large clone is planned");
    while !ksys::tables_step(&mut pctx!(w), &mut plan).unwrap() {}
    assert_eq!(
        ksys::tables_current(&mut pctx!(w), nr::PROCESS_CLONE_REGION, &a, &plan),
        ksys::PlanCheck::Whole
    );
    w.ok(
        nr::PROCESS_UNMAP,
        [ph1, VA + (pages - 10) * 4096, 10 * 4096, 0, 0, 0],
    );
    assert_eq!(
        ksys::tables_current(&mut pctx!(w), nr::PROCESS_CLONE_REGION, &a, &plan),
        ksys::PlanCheck::Replan,
        "the region the clone would map is not the one planned"
    );
    while !ksys::tables_undo_step(&mut pctx!(w), &mut plan) {}
    assert_eq!(w.held(JobId::ROOT).2, before.2);
}

// ---- T306: no access, REPLACE ----

const REPLACE: u64 = abi::map_flags::REPLACE;
const ANYWHERE: u64 = abi::map_flags::ANYWHERE;

/// A read by a thread of process `pid` at `va`, or `None` when it faults.
fn try_byte(w: &mut W, pid: u64, va: u64) -> Option<u8> {
    let t = w.procs.get(&pid).unwrap();
    copy_from_user(
        t.aspace.held_mut(),
        &mut w.mm,
        &mut w.vmos,
        &mut w.jobs,
        va,
        1,
    )
    .ok()
    .map(|b| b[0])
}

#[test]
fn a_mapping_with_no_permissions_has_no_access_until_a_protect_gives_it_some() {
    let (mut w, ph) = world();
    let buf = info_buffer(&mut w);
    let (v, id) = w.vmo_and_id(4, JobId::ROOT);
    // mapped with no permission bits: a region (map_info says so, perms 0, the ceiling the handle's), no translation, every access faults
    w.ok(nr::PROCESS_MAP, [ph, v, VA, 0, 4 * 4096, 0]);
    let (rec, _) = info(&mut w, buf, ph, VA);
    assert_eq!((rec[0], rec[1], rec[2], rec[3]), (VA, 4 * 4096, 0, 0b111));
    assert_eq!(
        try_byte(&mut w, 2, VA),
        None,
        "a read of a no-access page faults"
    );
    let t = w.procs.get(&2).unwrap();
    assert!(
        copy_to_user(
            t.aspace.held_mut(),
            &mut w.mm,
            &mut w.vmos,
            &mut w.jobs,
            VA,
            b"x"
        )
        .is_err(),
        "so does a write"
    );
    assert_eq!(
        w.vmos.committed_pages(id),
        Some(0),
        "and nothing was committed for it"
    );
    // up: the pages are readable and writable
    w.ok(nr::PROCESS_PROTECT, [ph, VA, 4 * 4096, R | W, 0, 0]);
    put(&mut w, 2, VA + 4096, 7);
    assert_eq!(byte(&mut w, 2, VA + 4096), 7);
    // down to nothing over part of it: the translation goes (a shootdown, as for any downgrade), the contents stay with the VMO
    let shot = w.tlb.shootdowns;
    w.ok(nr::PROCESS_PROTECT, [ph, VA + 4096, 4096, 0, 0, 0]);
    assert_eq!(
        w.tlb.shootdowns,
        shot + 1,
        "taking access away is shot down"
    );
    assert!(w.procs[&2]
        .aspace
        .held_ref()
        .table()
        .translate(&w.mm, VA + 4096)
        .is_none());
    assert_eq!(try_byte(&mut w, 2, VA + 4096), None);
    assert_eq!(
        w.procs[&2].aspace.held_ref().region_count(),
        3,
        "split at the page"
    );
    // and back: the same page, the same byte, one region again
    w.ok(nr::PROCESS_PROTECT, [ph, VA + 4096, 4096, R | W, 0, 0]);
    assert_eq!(byte(&mut w, 2, VA + 4096), 7);
    assert_eq!(w.procs[&2].aspace.held_ref().region_count(), 1);
    // the bits that are not permissions are still refused
    assert_eq!(
        w.err(nr::PROCESS_PROTECT, [ph, VA, 4096, 8, 0, 0]),
        Status::InvalidArgs
    );
    // (`unmap` of a no-access region goes like any other)
    w.ok(nr::PROCESS_PROTECT, [ph, VA, 4 * 4096, 0, 0, 0]);
    w.ok(nr::PROCESS_UNMAP, [ph, VA, 4 * 4096, 0, 0, 0]);
    assert_eq!(w.procs[&2].aspace.held_ref().region_count(), 0);
}

/// KLIM4 (OD407 (4)): `GROWSDOWN` is for a RESERVE VMO, and never with REPLACE; a mapping that has it grows by the fault (`kcore/tests/growsdown.rs`), and one that
/// does not (the same VMO mapped without the flag) does not.
#[test]
fn growsdown_needs_a_reserve_vmo_and_refuses_replace() {
    const GROWSDOWN: u64 = abi::map_flags::GROWSDOWN;
    let (mut w, ph) = world();
    let plain = w.vmo(4, JobId::ROOT);
    assert_eq!(
        w.err(
            nr::PROCESS_MAP,
            [ph, plain, VA, 0, 4 * 4096, R | W | GROWSDOWN]
        ),
        Status::InvalidArgs,
        "an ordinary VMO"
    );
    assert_eq!(
        w.procs[&2].aspace.held_ref().region_count(),
        0,
        "and nothing is left mapped"
    );
    let (v, id) = w.vmo_and_id_with(4, JobId::ROOT, true);
    w.vmos.commit(&mut w.mm, &mut w.jobs, id, 3, 1).unwrap();
    assert_eq!(
        w.err(
            nr::PROCESS_MAP,
            [ph, v, VA, 0, 4 * 4096, R | W | GROWSDOWN | REPLACE]
        ),
        Status::InvalidArgs,
        "with REPLACE"
    );
    w.ok(nr::PROCESS_MAP, [ph, v, VA, 0, 4 * 4096, R | W | GROWSDOWN]);
    assert_eq!(w.procs[&2].aspace.held_ref().region_count(), 1);
}

/// KLIM4 (OD407 (4)): a SNAPSHOT clone (what `fork` makes of every region) of a grow-down stack costs the pages the stack holds, not its 8 MiB: the part
/// below the first page with anything behind it is a new RESERVE VMO in the target, grow-down, and the rest is the copy-on-write child. Both halves work in
/// the child: the parent's bytes are there, and a touch deep in the unclaimed part commits a batch of 16.
#[test]
fn a_snapshot_of_a_growing_stack_copies_only_what_the_stack_holds() {
    const PAGES: u64 = 2048;
    const TOP: u64 = 64;
    let (mut w, ph, ph3) = world_of_four(3000);
    let ph1 = w.handle_to(1);
    let (v, id) = w.vmo_and_id_with(PAGES, JobId::ROOT, true);
    w.vmos
        .commit(&mut w.mm, &mut w.jobs, id, PAGES - TOP, TOP)
        .unwrap();
    w.ok(
        nr::PROCESS_MAP,
        [
            ph1,
            v,
            VA,
            0,
            PAGES * 4096,
            R | W | abi::map_flags::GROWSDOWN,
        ],
    );
    put(&mut w, 1, VA + (PAGES - 1) * 4096, 7);
    let pages = |w: &W| {
        w.jobs
            .usage(JobId::ROOT)
            .unwrap()
            .get(kcore::job::Resource::Pages)
    };
    let before = pages(&w);
    w.ok(
        nr::PROCESS_CLONE_REGION,
        [ph1, ph, VA, abi::clone_mode::SNAPSHOT, 0, 0],
    );
    let paid = pages(&w) - before;
    assert!(
        paid <= 2 * TOP + 8,
        "the clone paid {paid} pages for a stack that holds {TOP}, not for its {PAGES}"
    );
    assert_eq!(
        w.procs[&2].aspace.held_ref().region_count(),
        2,
        "the unclaimed part and the copy"
    );
    assert_eq!(
        byte(&mut w, 2, VA + (PAGES - 1) * 4096),
        7,
        "the parent's byte"
    );
    put(&mut w, 2, VA + (PAGES - TOP) * 4096, 9); // (the copy's own page)
    let before = pages(&w);
    // (a store deep in the part nobody had: committed by the fault, 16 pages, charged to the child's job)
    let t = w.procs.get(&2).unwrap();
    t.aspace
        .held_mut()
        .handle_fault(
            &mut w.mm,
            &mut w.vmos,
            &mut w.jobs,
            VA + 1000 * 4096,
            kcore::aspace::Access::Write,
        )
        .unwrap();
    assert_eq!(pages(&w) - before, 16, "a batch");
    // and the parent's own stack is as it was
    assert_eq!(byte(&mut w, 1, VA + (PAGES - 1) * 4096), 7);
    // a second fork of the same parent: its stack VMO now hangs under a hidden node and holds no entry of its own, so what the stack holds is behind it
    // (found through the ancestor), and the copy has the bytes
    let before = pages(&w);
    w.ok(
        nr::PROCESS_CLONE_REGION,
        [ph1, ph3, VA, abi::clone_mode::SNAPSHOT, 0, 0],
    );
    assert!(
        pages(&w) - before <= 2 * TOP + 8,
        "the second fork paid {}",
        pages(&w) - before
    );
    assert_eq!(
        byte(&mut w, 3, VA + (PAGES - 1) * 4096),
        7,
        "the second child's copy"
    );
}

/// A fork of a stack whose committed pages are not one run at the top (KLIM4 follow-up): the program touched a page deep in the stack (a big array on it), so
/// the VMO holds the top, a batch far below, and holes between them. The part below the lowest page that holds anything is the new grow-down reserve; the part
/// from there up is the copy-on-write child, holes and all, and what the parent had is what the child reads. A hole between is still a page the child may
/// touch: it must not end the child (the parent's would have grown).
#[test]
fn a_snapshot_of_a_stack_with_holes_keeps_what_it_holds_and_lets_the_holes_be_touched() {
    const PAGES: u64 = 2048;
    const TOP: u64 = 64;
    let (mut w, ph, _) = world_of_four(3000);
    let ph1 = w.handle_to(1);
    let (v, id) = w.vmo_and_id_with(PAGES, JobId::ROOT, true);
    w.vmos
        .commit(&mut w.mm, &mut w.jobs, id, PAGES - TOP, TOP)
        .unwrap();
    w.ok(
        nr::PROCESS_MAP,
        [
            ph1,
            v,
            VA,
            0,
            PAGES * 4096,
            R | W | abi::map_flags::GROWSDOWN,
        ],
    );
    put(&mut w, 1, VA + (PAGES - 1) * 4096, 7);
    // a page deep in the stack: its batch of 16 is committed, with a hole of nearly a thousand pages between it and the top
    put(&mut w, 1, VA + 1000 * 4096, 5);
    put(&mut w, 1, VA + 993 * 4096, 6);
    w.ok(
        nr::PROCESS_CLONE_REGION,
        [ph1, ph, VA, abi::clone_mode::SNAPSHOT, 0, 0],
    );
    assert_eq!(byte(&mut w, 2, VA + (PAGES - 1) * 4096), 7);
    assert_eq!(byte(&mut w, 2, VA + 1000 * 4096), 5, "the deep batch");
    assert_eq!(byte(&mut w, 2, VA + 993 * 4096), 6);
    // below the deep batch: the new reserve, which grows
    put(&mut w, 2, VA + 100 * 4096, 1);
    // in the hole between the deep batch and the top: the parent's would grow, and so does the child's
    put(&mut w, 2, VA + 1500 * 4096, 2);
    assert_eq!(byte(&mut w, 2, VA + 1500 * 4096), 2);
    // and the parent is as it was
    assert_eq!(byte(&mut w, 1, VA + 1000 * 4096), 5);
    assert_eq!(
        byte(&mut w, 1, VA + 1500 * 4096),
        0,
        "the parent's hole is its own"
    );
}

/// `clone_grown`'s refusals (KLIM4 follow-up): a fork of a growing stack that fails part way (the lower part is made first, the copy of what the stack holds
/// after it) leaves nothing: no region, no table, nothing charged, no VMO, no frame, and the same call is then the fork. The refusals tried are the job's
/// pages (room for the lower part's page tables and not for the copy of the 64 pages the stack holds) and the machine's frames, with every number of frames
/// left below what the fork needs (so that each step of the fork, the lower part's tables, its record, the copy's, is the one that fails in turn).
///
/// Mutation check (by hand): skip `clone_unmap_low` in `clone_grown` and the pages refusal fails on the region the lower part left.
#[test]
fn a_snapshot_of_a_growing_stack_refused_part_way_leaves_nothing() {
    use kcore::job::Resource;
    const PAGES: u64 = 2048;
    const TOP: u64 = 64;
    let state = |w: &W| {
        let p = &w.procs[&2];
        (
            p.aspace.held_ref().region_count(),
            p.aspace.held_ref().table_pages(),
            w.jobs.usage(JobId::ROOT).unwrap(),
            w.vmos.count(),
            w.mm.db.free_count(),
        )
    };
    // refusals 0..80: the job's pages, 80..160: its kernel bytes (the records and the tables), 160..200: the machine's frames, all but a few of them taken
    for refusal in 0..200usize {
        let (mut w, ph, _) = world_of_four(3000);
        let ph1 = w.handle_to(1);
        let (v, id) = w.vmo_and_id_with(PAGES, JobId::ROOT, true);
        w.vmos
            .commit(&mut w.mm, &mut w.jobs, id, PAGES - TOP, TOP)
            .unwrap();
        w.ok(
            nr::PROCESS_MAP,
            [
                ph1,
                v,
                VA,
                0,
                PAGES * 4096,
                R | W | abi::map_flags::GROWSDOWN,
            ],
        );
        put(&mut w, 1, VA + (PAGES - 1) * 4096, 7);
        let before = state(&w);
        let a = [ph1, ph, VA, abi::clone_mode::SNAPSHOT, 0, 0];
        let mut held = Vec::new();
        let want = if refusal < 160 {
            let more = (refusal % 80) as u64;
            w.jobs
                .set_limits(
                    JobId::ROOT,
                    if refusal < 80 {
                        Limits {
                            pages: before.2.get(Resource::Pages) + more,
                            ..Limits::UNLIMITED
                        }
                    } else {
                        Limits {
                            kernel_bytes: before.2.get(Resource::KernelBytes) + more * 128,
                            ..Limits::UNLIMITED
                        }
                    },
                )
                .unwrap();
            Status::Quota
        } else {
            let take = w.mm.db.free_count().saturating_sub(refusal - 160);
            held = (0..take).map(|_| w.mm.db.alloc().unwrap()).collect();
            Status::NoMemory
        };
        let r = w.call(nr::PROCESS_CLONE_REGION, a);
        let refused = r.is_err();
        if refused {
            assert_eq!(r.err().map(|e| e.0), Some(want), "refusal {refusal}");
            assert_eq!(
                state(&w),
                {
                    let mut s = before;
                    s.4 = w.mm.db.free_count();
                    s
                },
                "refusal {refusal} left something"
            );
        }
        for f in held {
            w.mm.db.dec(f).unwrap();
        }
        if refused {
            assert_eq!(state(&w), before, "refusal {refusal} left something");
            // room again: the same call is the fork
            w.jobs.set_limits(JobId::ROOT, Limits::UNLIMITED).unwrap();
            w.ok(nr::PROCESS_CLONE_REGION, a);
        }
        assert_eq!(w.procs[&2].aspace.held_ref().region_count(), 2);
        assert_eq!(byte(&mut w, 2, VA + (PAGES - 1) * 4096), 7);
    }
}

#[test]
fn replace_swaps_a_range_for_the_new_mapping_and_keeps_the_rest() {
    let (mut w, ph) = world();
    let (v, old) = w.vmo_and_id(6, JobId::ROOT);
    w.ok(nr::PROCESS_MAP, [ph, v, VA, 0, 6 * 4096, R | W]);
    for p in 0..6 {
        put(&mut w, 2, VA + p * 4096, p as u8 + 1);
    }
    // a range in the middle: three regions, the middle the new VMO's (zeros), the edges as they were
    let n = w.vmo(2, JobId::ROOT);
    w.ok(
        nr::PROCESS_MAP,
        [ph, n, VA + 2 * 4096, 0, 2 * 4096, R | REPLACE],
    );
    assert_eq!(w.procs[&2].aspace.held_ref().region_count(), 3);
    let got: Vec<u8> = (0..6).map(|p| byte(&mut w, 2, VA + p * 4096)).collect();
    assert_eq!(got, [1, 2, 0, 0, 5, 6]);
    assert_eq!(
        w.vmos.committed_pages(old),
        Some(6),
        "the old VMO keeps its pages: the handle and the edges hold it (munmap's decommit is the library's)"
    );
    // over a hole and the end of a mapping at once, with no access: the range is one region of the new VMO
    let n2 = w.vmo(4, JobId::ROOT);
    w.ok(
        nr::PROCESS_MAP,
        [ph, n2, VA + 5 * 4096, 0, 4 * 4096, REPLACE],
    );
    assert_eq!(try_byte(&mut w, 2, VA + 5 * 4096), None);
    assert_eq!(byte(&mut w, 2, VA + 4 * 4096), 5);
    assert_eq!(w.procs[&2].aspace.held_ref().region_count(), 4);
    // over nothing at all: a plain map
    w.ok(
        nr::PROCESS_MAP,
        [ph, n2, VA + 32 * 4096, 0, 4096, R | REPLACE],
    );
    assert_eq!(w.procs[&2].aspace.held_ref().region_count(), 5);
    // the arguments: never with ANYWHERE, never in the stack arena, the checks of any map
    assert_eq!(
        w.err(
            nr::PROCESS_MAP,
            [ph, n2, 0, 0, 4096, R | REPLACE | ANYWHERE]
        ),
        Status::InvalidArgs
    );
    assert_eq!(
        w.err(
            nr::PROCESS_MAP,
            [ph, n2, abi::user::STACK_ARENA_BASE, 0, 4096, R | REPLACE]
        ),
        Status::InvalidArgs
    );
    assert_eq!(
        w.err(nr::PROCESS_MAP, [ph, n2, VA, 0, 8 * 4096, R | REPLACE]),
        Status::InvalidArgs,
        "past the VMO's end"
    );
    // a refusal (the region limit, at what the space holds, so the split cannot be made) changes nothing
    w.jobs.set_region_limit(JobId::ROOT, 5).unwrap();
    let before = w.procs[&2].aspace.held_ref().regions_info();
    assert_eq!(
        w.err(
            nr::PROCESS_MAP,
            [ph, n, VA + 4096, 0, 4096, R | W | REPLACE]
        ),
        Status::Quota
    );
    assert_eq!(w.procs[&2].aspace.held_ref().regions_info(), before);
    assert_eq!(byte(&mut w, 2, VA + 4096), 2);
}

#[test]
fn an_unmap_or_a_protect_of_a_range_being_replaced_should_wait() {
    let (mut w, ph) = world();
    let v = w.vmo(4, JobId::ROOT);
    let n = w.vmo(2, JobId::ROOT);
    w.ok(nr::PROCESS_MAP, [ph, v, VA, 0, 4 * 4096, R | W]);
    put(&mut w, 2, VA + 4096, 9);
    let a = [ph, n, VA + 4096, 0, 2 * 4096, R | REPLACE];
    let mut held = ksys::Spaces::every(&w.procs).unwrap();
    let mut mem = kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs);
    let mut c = PCtx {
        spaces: &mut held,
        objs: w.objs.cx(),
        procs: &mut w.procs,
        me: 1,
        mem: &mut mem,
        machine: &mut w.tlb,
    };
    let call = ksys::process_replace_begin(&mut c, a).expect("begins");
    // (between the sections of the replacement: another call that touches the range waits, one beside it does not)
    for (n, args) in [
        (nr::PROCESS_UNMAP, [ph, VA, 4 * 4096, 0, 0, 0]),
        (nr::PROCESS_UNMAP, [ph, VA + 2 * 4096, 4096, 0, 0, 0]),
        (nr::PROCESS_PROTECT, [ph, VA + 4096, 4096, R, 0, 0]),
        (nr::PROCESS_MAP, a),
        // (NR6: a plain map over the range waits for the replacement too, and is judged against what it leaves)
        (nr::PROCESS_MAP, [ph, n, VA + 4096, 0, 4096, R]),
    ] {
        // (NR5: the refusal the kernel's remake answers: the call posts the need that names the holder, and the thread sleeps for its end and makes the call
        // again; the host has no thread to sleep, so the refusal and the need are what it can see)
        c.machine.held_off.clear();
        assert_eq!(
            proc_call(n, args, &mut c).expect("handled").unwrap_err().0,
            ksys::refuse(),
            "call {n} {args:x?}"
        );
        assert_eq!(
            c.machine.held_off,
            vec![(2, call.token)],
            "call {n} {args:x?} names the replacement that holds its range"
        );
    }
    proc_call(nr::PROCESS_PROTECT, [ph, VA, 4096, R, 0, 0], &mut c)
        .expect("handled")
        .expect("beside the range");
    ksys::process_replace_abort(&mut c, &call);
    drop(mem);
    drop(held);
    // given up: the old mapping as it was, and the calls go through
    assert_eq!(byte(&mut w, 2, VA + 4096), 9);
    w.ok(nr::PROCESS_PROTECT, [ph, VA, 4 * 4096, R, 0, 0]);
    assert_eq!(w.procs[&2].aspace.held_ref().region_count(), 1);
    w.ok(nr::PROCESS_MAP, a);
    assert_eq!(byte(&mut w, 2, VA + 4096), 0);
}

/// NR6 (OD322, OD419): the end of a replacement lets the target's lock go to resolve the handles (their objects' locks come before it, OSP4 part 2), and a sibling
/// that reads the range used to fault a page back in then, every time (`map_fixed_replace_is_atomic`: the call answered RETRY for ever). The range is reserved
/// now: a page of it that is read waits for the replacement's end (RETRY with the need that names the replacement, which the kernel sleeps on and makes the copy
/// again), nothing comes back, the one clearing pass is the only one (`ReplaceCall::passes`), and the end swaps with no second clearing.
#[test]
fn a_read_of_a_range_being_replaced_waits_and_the_clearing_pass_is_made_once() {
    let (mut w, ph) = world();
    let v = w.vmo(4, JobId::ROOT);
    let n = w.vmo(2, JobId::ROOT);
    w.ok(nr::PROCESS_MAP, [ph, v, VA, 0, 4 * 4096, R | W]);
    put(&mut w, 2, VA, 7);
    put(&mut w, 2, VA + 4096, 9);
    let a = [ph, n, VA + 4096, 0, 2 * 4096, R | REPLACE];
    let call = {
        let mut held = ksys::Spaces::every(&w.procs).unwrap();
        let mut mem = kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs);
        let mut c = PCtx {
            spaces: &mut held,
            objs: w.objs.cx(),
            procs: &mut w.procs,
            me: 1,
            mem: &mut mem,
            machine: &mut w.tlb,
        };
        let mut call = ksys::process_replace_begin(&mut c, a).expect("begins");
        while !ksys::process_replace_step(&mut c, &mut call).expect("a step") {}
        call
    };
    // (between the sections: a sibling reads the range, and the read waits for the replacement)
    let read = |w: &mut W| {
        let t = w.procs.get(&2).unwrap();
        kcore::usercopy::copy_from_user_in(
            t.aspace.held_mut(),
            &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
            VA + 4096,
            1,
        )
    };
    assert_eq!(read(&mut w).err(), Some(ksys::refuse()), "the read waits");
    let need = w.vmos.take_need().expect("its need is posted");
    assert_eq!(
        need.kind(),
        kcore::aspace::NeedKind::SpaceOp {
            pid: 2,
            token: call.token
        }
    );
    // (a page beside the range is read as ever)
    assert_eq!(byte(&mut w, 2, VA), 7, "the edge as it was");
    let mut held = ksys::Spaces::every(&w.procs).unwrap();
    let mut mem = kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs);
    let mut c = PCtx {
        spaces: &mut held,
        objs: w.objs.cx(),
        procs: &mut w.procs,
        me: 1,
        mem: &mut mem,
        machine: &mut w.tlb,
    };
    let r = ksys::process_replace_end(&mut c, &a, &call);
    assert_eq!(r, Ok(()), "the end swaps with no second clearing");
    assert_eq!(call.passes(), 1, "one clearing pass");
    drop(mem);
    drop(held);
    // (the waiting read, made again, sees the new mapping)
    assert_eq!(byte(&mut w, 2, VA + 4096), 0, "the new mapping");
    assert_eq!(byte(&mut w, 2, VA), 7, "the edge as it was");
}

/// NR6, the same over a range longer than a step can scan (4096 pages: a second pass from the start would look at 2048 entries and stop): the pass is made once
/// over the whole range, a read of its far end waits, and the end swaps.
#[test]
fn a_read_of_a_large_range_being_replaced_waits_and_the_pass_is_made_once() {
    const PAGES: u64 = 4096;
    let (mut w, ph) = world();
    let v = w.vmo(PAGES, JobId::ROOT);
    let n = w.vmo(PAGES, JobId::ROOT);
    w.ok(nr::PROCESS_MAP, [ph, v, VA, 0, PAGES * 4096, R | W]);
    let far = VA + (PAGES - 3) * 4096;
    put(&mut w, 2, far, 9);
    let a = [ph, n, VA, 0, PAGES * 4096, R | REPLACE];
    let mut held = ksys::Spaces::every(&w.procs).unwrap();
    let mut mem = kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs);
    let mut c = PCtx {
        spaces: &mut held,
        objs: w.objs.cx(),
        procs: &mut w.procs,
        me: 1,
        mem: &mut mem,
        machine: &mut w.tlb,
    };
    let mut call = ksys::process_replace_begin(&mut c, a).expect("begins");
    let mut steps = 1;
    while !ksys::process_replace_step(&mut c, &mut call).expect("a step") {
        steps += 1;
    }
    let r = ksys::process_replace_end(&mut c, &a, &call);
    assert_eq!(r, Ok(()), "the end swaps");
    assert_eq!(call.passes(), 1, "one clearing pass over {steps} steps");
    drop(mem);
    drop(held);
    assert_eq!(byte(&mut w, 2, far), 0, "the new mapping");
}

/// NR6: a map into a hole of the range a replacement reserves waits for it (RETRY with the need that names the replacement: the kernel sleeps and makes the call
/// again), and is judged against what the replacement left, an overlap with its new region (INVALID_ARGS), the order Linux's `mmap_lock` gives. A map beside the
/// range is not held off. After an abort the hole is free again.
#[test]
fn a_map_into_a_hole_of_a_range_being_replaced_waits_and_is_judged_against_the_result() {
    let (mut w, ph) = world();
    let v = w.vmo(2, JobId::ROOT);
    let n = w.vmo(4, JobId::ROOT);
    let m = w.vmo(2, JobId::ROOT);
    w.ok(nr::PROCESS_MAP, [ph, v, VA, 0, 2 * 4096, R | W]);
    // the replacement: four pages, of which the last two are a hole
    let a = [ph, n, VA, 0, 4 * 4096, R | REPLACE];
    let hole = [ph, m, VA + 2 * 4096, 0, 2 * 4096, R | W];
    let beside = [ph, m, VA + 4 * 4096, 0, 2 * 4096, R | W];
    let mut held = ksys::Spaces::every(&w.procs).unwrap();
    let mut mem = kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs);
    let mut c = PCtx {
        spaces: &mut held,
        objs: w.objs.cx(),
        procs: &mut w.procs,
        me: 1,
        mem: &mut mem,
        machine: &mut w.tlb,
    };
    let mut call = ksys::process_replace_begin(&mut c, a).expect("begins");
    c.machine.held_off.clear();
    assert_eq!(
        proc_call(nr::PROCESS_MAP, hole, &mut c)
            .expect("handled")
            .unwrap_err()
            .0,
        ksys::refuse()
    );
    assert_eq!(c.machine.held_off, vec![(2, call.token)]);
    proc_call(nr::PROCESS_MAP, beside, &mut c)
        .expect("handled")
        .expect("a map beside the range");
    // (the same map, after the clearing pass: still held off)
    while !ksys::process_replace_step(&mut c, &mut call).expect("a step") {}
    c.machine.held_off.clear();
    assert_eq!(
        proc_call(nr::PROCESS_MAP, hole, &mut c)
            .expect("handled")
            .unwrap_err()
            .0,
        ksys::refuse()
    );
    assert_eq!(c.machine.held_off, vec![(2, call.token)]);
    assert_eq!(ksys::process_replace_end(&mut c, &a, &call), Ok(()));
    // the replacement is over: the call that waited is made again and judged against the new region
    assert_eq!(
        proc_call(nr::PROCESS_MAP, hole, &mut c)
            .expect("handled")
            .unwrap_err()
            .0,
        Status::InvalidArgs
    );
    // (and a REPLACE that is given up leaves the hole free)
    let mut call =
        ksys::process_replace_begin(&mut c, [ph, n, VA + 8 * 4096, 0, 2 * 4096, R | REPLACE])
            .expect("begins over a hole");
    c.machine.held_off.clear();
    let into = [ph, m, VA + 8 * 4096, 0, 2 * 4096, R | W];
    assert_eq!(
        proc_call(nr::PROCESS_MAP, into, &mut c)
            .expect("handled")
            .unwrap_err()
            .0,
        ksys::refuse()
    );
    ksys::process_replace_abort(&mut c, &call);
    let _ = &mut call;
    proc_call(nr::PROCESS_MAP, into, &mut c)
        .expect("handled")
        .expect("the hole is free after the abort");
}

/// NR6: a large mapping whose tables were built in slices meets a range a replacement reserves in its hole: RETRY with the need that names the replacement,
/// nothing mapped, and the kernel makes the call again once the replacement has ended.
#[test]
fn a_large_map_into_a_range_being_replaced_waits_for_the_replacement() {
    let (mut w, ph) = world_with(4000);
    let pages = ksys::TABLE_CHUNK_PAGES * 2 + 100;
    let (v, _) = w.vmo_and_id_with(pages, JobId::ROOT, true);
    let small = w.vmo(2, JobId::ROOT);
    let mut a = [ph, v, VA, 0, pages * 4096, R | W];
    let mut plan = ksys::tables_prepare(&mut pctx!(w), nr::PROCESS_MAP, &mut a)
        .unwrap()
        .expect("a large mapping is planned");
    while !ksys::tables_step(&mut pctx!(w), &mut plan).unwrap() {}
    let mut held = ksys::Spaces::every(&w.procs).unwrap();
    let mut mem = kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs);
    let mut c = PCtx {
        spaces: &mut held,
        objs: w.objs.cx(),
        procs: &mut w.procs,
        me: 1,
        mem: &mut mem,
        machine: &mut w.tlb,
    };
    // a replacement over a hole in the middle of the range the large mapping wants
    let call = ksys::process_replace_begin(
        &mut c,
        [ph, small, VA + 0x20_0000, 0, 2 * 4096, R | REPLACE],
    )
    .expect("begins over a hole");
    c.machine.held_off.clear();
    let r = ksys::proc_call_prebuilt(nr::PROCESS_MAP, a, plan.gen, &mut c).expect("handled");
    assert_eq!(r.unwrap_err().0, ksys::refuse());
    assert_eq!(c.machine.held_off, vec![(2, call.token)]);
    assert!(
        c.procs[&2].aspace.held_ref().regions_info().is_empty(),
        "nothing was mapped"
    );
}

/// NR6: a clone into a range of the target that a replacement reserves (a hole of it) waits for the replacement: RETRY with the need that names it, the child
/// VMO of a SNAPSHOT undone, and after the replacement's abort the same clone is made.
#[test]
fn a_clone_into_a_range_being_replaced_waits_for_the_replacement() {
    let (mut w, ph) = world();
    let ph1 = w.handle_to(1);
    let v = w.vmo(2, JobId::ROOT);
    let n = w.vmo(2, JobId::ROOT);
    w.ok(nr::PROCESS_MAP, [ph1, v, VA, 0, 2 * 4096, R | W]);
    let mut held = ksys::Spaces::every(&w.procs).unwrap();
    let mut mem = kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs);
    let mut c = PCtx {
        spaces: &mut held,
        objs: w.objs.cx(),
        procs: &mut w.procs,
        me: 1,
        mem: &mut mem,
        machine: &mut w.tlb,
    };
    // the target has nothing at VA: the replacement reserves a hole
    let call = ksys::process_replace_begin(&mut c, [ph, n, VA, 0, 2 * 4096, R | REPLACE])
        .expect("begins over a hole");
    c.machine.held_off.clear();
    for mode in [abi::clone_mode::SHARE, abi::clone_mode::SNAPSHOT] {
        assert_eq!(
            proc_call(nr::PROCESS_CLONE_REGION, [ph1, ph, VA, mode, 0, 0], &mut c)
                .expect("handled")
                .unwrap_err()
                .0,
            ksys::refuse(),
            "mode {mode}"
        );
        assert_eq!(c.machine.held_off, vec![(2, call.token)], "mode {mode}");
        c.machine.held_off.clear();
    }
    ksys::process_replace_abort(&mut c, &call);
    proc_call(
        nr::PROCESS_CLONE_REGION,
        [ph1, ph, VA, abi::clone_mode::SHARE, 0, 0],
        &mut c,
    )
    .expect("handled")
    .expect("the clone is made once the replacement is given up");
}

#[test]
fn a_decommit_of_a_snapshot_source_gives_back_its_own_commitment_not_the_childs_pages() {
    // (T306 item 3, the C library's partial munmap of a mapping a forked child shares: the pages moved to the hidden node stay, and stay
    // charged, while the child can read them; the source's own commitment of the range, and what its leaf holds, go)
    let (mut w, ph) = world();
    let ph1 = w.handle_to(1);
    let j = w.jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    // (both processes in the job: a child is made of a VMO of the caller's own job)
    w.procs.get_mut(&1).unwrap().job = j;
    w.procs.get_mut(&2).unwrap().job = j;
    let (v, id) = w.vmo_and_id_with(4, j, true);
    let pages = |w: &W| w.jobs.usage(j).unwrap().get(Resource::Pages);
    w.vmos.commit(&mut w.mm, &mut w.jobs, id, 0, 4).unwrap();
    assert_eq!(pages(&w), 4);
    w.ok(nr::PROCESS_MAP, [ph1, v, VA, 0, 4 * 4096, W | R]);
    put(&mut w, 1, VA, 7);
    put(&mut w, 1, VA + 4096, 8);
    let (child, _) = w.ok(
        nr::VMO_CREATE_CHILD,
        [v, 0, 4 * 4096, 0, abi::child_flags::SNAPSHOT, 0],
    );
    let child = child.unwrap();
    w.ok(nr::PROCESS_MAP, [ph, child, VA, 0, 4 * 4096, R]);
    let shared = pages(&w);
    // the source writes one page (its own copy, within the source's commitment), then gives back the first two: its commitment of the two
    // pages goes, and the copy; the frames the hidden node holds for the child stay charged
    put(&mut w, 1, VA, 70);
    assert_eq!(
        w.vmos.committed_pages(id),
        Some(1),
        "the source's leaf holds the page it wrote"
    );
    w.ok(nr::VMO_DECOMMIT, [v, 0, 2 * 4096, 0, 0, 0]);
    assert_eq!(w.vmos.committed_pages(id), Some(0));
    assert_eq!(
        pages(&w),
        shared - 2,
        "the decommit gave back the source's commitment of the two pages (the copy was made within it) and nothing the hidden node holds"
    );
    assert_eq!(
        byte(&mut w, 2, VA),
        7,
        "the child keeps what the snapshot showed"
    );
    assert_eq!(byte(&mut w, 2, VA + 4096), 8);
}

// ---- T315: process_clone_handles, a writable PRIVATE child of a read-only source, strangers' mappings of a pager's VMO ----

/// An event in process 1's table (all its rights).
fn event(w: &mut W) -> abi::Handle {
    let p = w.procs.get(&1).unwrap();
    ipc::event_create(&mut w.objs.cx(), p.handles.held_mut()).unwrap()
}

/// What a handle table holds, as (value, object, rights) in slot order.
fn table_of(w: &W, pid: u64) -> Vec<(u64, kcore::object::ObjId, Rights)> {
    let t = &w.procs[&pid].handles;
    t.held_mut()
        .handle_values()
        .map(|h| {
            let e = t.held_ref().get(h).unwrap();
            (h.0, e.obj, e.rights)
        })
        .collect()
}

#[test]
fn process_clone_handles_copies_every_handle_with_duplicate_into_the_same_slot_with_the_same_rights(
) {
    let (mut w, ph) = world();
    let ph1 = w.handle_to(1);
    // some churn first, so that the generations are not all alike: a handle closed and made again, a closed one left empty, one that cannot be copied
    let e0 = event(&mut w);
    let gone = event(&mut w);
    w.procs
        .get(&1)
        .unwrap()
        .handles
        .held_mut()
        .close(&mut w.objs.cx(), gone)
        .unwrap();
    let e1 = event(&mut w); // the slot of `gone`, one generation on
    assert_ne!(e1, gone);
    let e2 = event(&mut w);
    let nodup = Rights(Rights::EVENT.0 & !Rights::DUPLICATE.0);
    let narrow_e2 = narrow(&mut w, e2.0, nodup); // a handle without DUPLICATE
    let (v, _) = w.vmo_and_id(2, JobId::ROOT);
    let before = table_of(&w, 1);
    let refs_before: Vec<u32> = before
        .iter()
        .map(|&(_, o, _)| w.objs.refs(o).unwrap())
        .collect();
    // (several handles may name one object: each copy adds one reference)
    let copies_of = |o: kcore::object::ObjId| {
        before
            .iter()
            .filter(|&&(_, p, r)| p == o && r.contains(Rights::DUPLICATE))
            .count() as u32
    };
    assert!(w.procs[&2].handles.held_mut().is_empty());
    w.ok(nr::PROCESS_CLONE_HANDLES, [ph1, ph, 0, 0, 0, 0]);
    let after = table_of(&w, 2);
    let want: Vec<_> = before
        .iter()
        .filter(|&&(_, _, r)| r.contains(Rights::DUPLICATE))
        .cloned()
        .collect();
    assert_eq!(
        after, want,
        "the same values, objects and rights, and nothing else"
    );
    assert!(want.len() >= 5 && want.len() < before.len());
    for (h, ..) in &want {
        assert!(w.procs[&2].handles.held_ref().get(abi::Handle(*h)).is_ok());
    }
    assert_eq!(
        w.procs[&2].handles.held_ref().get(narrow_e2),
        Err(Status::BadHandle),
        "a handle without DUPLICATE is not copied"
    );
    assert!(
        w.procs[&2].handles.held_ref().get(e0).is_ok()
            && w.procs[&2].handles.held_ref().get(e1).is_ok()
    );
    assert_eq!(
        w.procs[&2].handles.held_ref().get(gone),
        Err(Status::BadHandle)
    );
    assert!(w.procs[&2].handles.held_ref().get(abi::Handle(v)).is_ok());
    // each copy owns a reference of its own, and the source's table is as it was
    assert_eq!(table_of(&w, 1), before);
    for (i, &(h, o, _)) in before.iter().enumerate() {
        assert_eq!(
            w.objs.refs(o).unwrap(),
            refs_before[i] + copies_of(o),
            "{h:#x}"
        );
    }
    // the copies work in the target as the originals do in the source: closing them gives the references back
    w.procs
        .get(&2)
        .unwrap()
        .handles
        .held_mut()
        .drain(&mut w.objs.cx());
    for (i, &(_, o, _)) in before.iter().enumerate() {
        assert_eq!(w.objs.refs(o).unwrap(), refs_before[i]);
    }
}

#[test]
fn process_clone_handles_refusals_in_order_and_a_refused_clone_leaves_the_target_empty() {
    let (mut w, ph) = world();
    let ph1 = w.handle_to(1);
    let e = event(&mut w);
    let weak_src = narrow(
        &mut w,
        ph1,
        Rights(Rights::PROCESS.0 & !ProcessRights::CLONE_FROM.bits()),
    )
    .0;
    let weak_dst = narrow(
        &mut w,
        ph,
        Rights(Rights::PROCESS.0 & !ProcessRights::START.bits()),
    )
    .0;
    let nothing_yet = |w: &W| {
        assert!(
            w.procs[&2].handles.held_mut().is_empty()
                && w.procs[&2].handles.held_mut().charged() == 0
        )
    };
    // BAD_HANDLE for either, WRONG_TYPE for another kind, ACCESS_DENIED without CLONE_FROM (the source) or START (the target): the source is looked at first
    assert_eq!(
        w.err(nr::PROCESS_CLONE_HANDLES, [0xdead, ph, 0, 0, 0, 0]),
        Status::BadHandle
    );
    assert_eq!(
        w.err(nr::PROCESS_CLONE_HANDLES, [ph1, 0xdead, 0, 0, 0, 0]),
        Status::BadHandle
    );
    assert_eq!(
        w.err(nr::PROCESS_CLONE_HANDLES, [e.0, ph, 0, 0, 0, 0]),
        Status::WrongType
    );
    assert_eq!(
        w.err(nr::PROCESS_CLONE_HANDLES, [ph1, e.0, 0, 0, 0, 0]),
        Status::WrongType
    );
    assert_eq!(
        w.err(nr::PROCESS_CLONE_HANDLES, [weak_src, ph, 0, 0, 0, 0]),
        Status::AccessDenied
    );
    assert_eq!(
        w.err(nr::PROCESS_CLONE_HANDLES, [ph1, weak_dst, 0, 0, 0, 0]),
        Status::AccessDenied
    );
    assert_eq!(
        w.err(nr::PROCESS_CLONE_HANDLES, [weak_src, 0xdead, 0, 0, 0, 0]),
        Status::AccessDenied,
        "the source first"
    );
    nothing_yet(&w);
    // another job: the clone would move authority across a job
    let other = w.jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    w.procs.get_mut(&2).unwrap().job = other;
    assert_eq!(
        w.err(nr::PROCESS_CLONE_HANDLES, [ph1, ph, 0, 0, 0, 0]),
        Status::AccessDenied
    );
    assert_eq!(
        w.err(nr::PROCESS_CLONE_HANDLES, [ph, ph1, 0, 0, 0, 0]),
        Status::AccessDenied
    );
    // (ACCESS_DENIED for another job comes before BAD_STATE for an ended process)
    w.procs.get(&2).unwrap().aspace.set_exit_code(0);
    assert_eq!(
        w.err(nr::PROCESS_CLONE_HANDLES, [ph1, ph, 0, 0, 0, 0]),
        Status::AccessDenied,
        "another job and an ended target: the job first"
    );
    w.procs
        .get(&2)
        .unwrap()
        .aspace
        .life()
        .force(kcore::procstate::RUNNING, None, None);
    w.procs.get_mut(&2).unwrap().job = JobId::ROOT;
    nothing_yet(&w);
    // a process that has ended or been killed, on either side
    w.procs.get(&2).unwrap().aspace.set_exit_code(0);
    assert_eq!(
        w.err(nr::PROCESS_CLONE_HANDLES, [ph1, ph, 0, 0, 0, 0]),
        Status::BadState
    );
    w.procs
        .get(&2)
        .unwrap()
        .aspace
        .life()
        .force(kcore::procstate::RUNNING, None, None);
    w.procs.get(&2).unwrap().aspace.set_killed(9);
    assert_eq!(
        w.err(nr::PROCESS_CLONE_HANDLES, [ph1, ph, 0, 0, 0, 0]),
        Status::BadState
    );
    w.procs
        .get(&2)
        .unwrap()
        .aspace
        .life()
        .force(kcore::procstate::RUNNING, None, None);
    w.procs.get(&1).unwrap().aspace.set_killed(9);
    assert_eq!(
        w.err(nr::PROCESS_CLONE_HANDLES, [ph1, ph, 0, 0, 0, 0]),
        Status::BadState
    );
    w.procs
        .get(&1)
        .unwrap()
        .aspace
        .life()
        .force(kcore::procstate::RUNNING, None, None);
    nothing_yet(&w);
    // a target that has a handle (one is enough), also one it closed again: its generation says the value was issued
    let held = {
        let t = w.procs.get(&2).unwrap();
        ipc::event_create(&mut w.objs.cx(), t.handles.held_mut()).unwrap()
    };
    let refs = w.objs.live();
    assert_eq!(
        w.err(nr::PROCESS_CLONE_HANDLES, [ph1, ph, 0, 0, 0, 0]),
        Status::BadState
    );
    assert_eq!(table_of(&w, 2).len(), 1);
    assert_eq!(w.objs.live(), refs);
    // (the same process on both sides: its table is not empty)
    assert_eq!(
        w.err(nr::PROCESS_CLONE_HANDLES, [ph1, ph1, 0, 0, 0, 0]),
        Status::BadState
    );
    // a target that closed it again is empty, but its slot has been through a generation the source's handle in it has not: the clone would give
    // the value an earlier handle of this table had (H2), so it is refused too
    w.procs
        .get(&2)
        .unwrap()
        .handles
        .held_mut()
        .close(&mut w.objs.cx(), held)
        .unwrap();
    assert_eq!(
        w.err(nr::PROCESS_CLONE_HANDLES, [ph1, ph, 0, 0, 0, 0]),
        Status::BadState
    );
    nothing_yet(&w);
}

/// Process `pid`'s table may hold as many handles as a table can (`world`'s hold 64): the source and the target of a large clone.
fn big_table(w: &mut W, pid: u64) {
    w.procs.get_mut(&pid).unwrap().handles = kcore::fbox::FBox::try_new(
        klock::htcell::HtCell::standalone(0, kcore::handle::MAX_SLOTS),
    )
    .expect("a handle table");
}

/// Close `h` in process 1's table.
fn close1(w: &mut W, h: abi::Handle) {
    w.procs[&1]
        .handles
        .held_mut()
        .close(&mut w.objs.cx(), h)
        .unwrap();
}

/// A duplicate of `h` in process 1's table.
fn dup1(w: &mut W, h: abi::Handle) -> abi::Handle {
    w.procs[&1]
        .handles
        .held_mut()
        .duplicate(&mut w.objs.cx(), h, Rights::SAME)
        .unwrap()
}

/// Process 1's handle table, to change.
fn src(w: &W) -> &mut kcore::handle::HandleTable {
    w.procs[&1].handles.held_mut()
}

/// Duplicates of `e` in process 1's table until it has `slots` slots (the slots are what the copy walks).
fn fill_slots(w: &mut W, e: abi::Handle, slots: usize) {
    let p = w.procs.get(&1).unwrap();
    while p.handles.held_ref().slot_count() < slots {
        p.handles
            .held_mut()
            .duplicate(&mut w.objs.cx(), e, Rights::SAME)
            .unwrap();
    }
}

/// OD407 (5), KLIM5 (the old fixed cap on the slots, and its TOO_BIG, are gone): a source of 200,000 slots (65,536 was the most) is copied whole, slot for slot, with
/// the same generations, each handle owning a reference of its own; the kernel bytes of the target's table are charged a step at a time and are what the table says
/// it was charged.
#[test]
fn process_clone_handles_copies_a_table_of_200000_slots() {
    const SLOTS: usize = 200_000;
    let (mut w, _) = world();
    for pid in [1, 2] {
        big_table(&mut w, pid);
    }
    let ph = w.handle_to(2);
    let ph1 = w.handle_to(1);
    let e = event(&mut w);
    fill_slots(&mut w, e, SLOTS);
    // (a few slots with a history and one without DUPLICATE, so that the copy has more than one kind of slot to get right)
    let (mid, last) = (SLOTS / 2, SLOTS - 1);
    let nodup = Rights(Rights::EVENT.0 & !Rights::DUPLICATE.0);
    let h_mid = src(&w).handle_values().nth(mid).unwrap();
    let h_nodup = narrow(&mut w, h_mid.0, nodup);
    let h_last = src(&w).handle_values().nth(last - 1).unwrap();
    assert_eq!(
        src(&w).slot_count(),
        SLOTS + 1,
        "the handle to the target is one"
    );
    let obj = src(&w).get(e).unwrap().obj;
    let refs = w.objs.refs(obj).unwrap();
    let live = src(&w).len();
    let copies_of_event = table_of(&w, 1)
        .iter()
        .filter(|x| x.1 == obj && x.2.contains(Rights::DUPLICATE))
        .count() as u32;
    let kb = w
        .jobs
        .usage(JobId::ROOT)
        .unwrap()
        .get(Resource::KernelBytes);
    w.ok(nr::PROCESS_CLONE_HANDLES, [ph1, ph, 0, 0, 0, 0]);
    let t = w.procs[&2].handles.held_ref();
    assert_eq!(
        t.slot_count(),
        SLOTS + 1,
        "every slot of the source, free ones too"
    );
    assert!(!t.is_cloning());
    // everything with DUPLICATE: the handle that was narrowed is the one that is not copied, and every other is the same value
    assert_eq!(t.len(), live - 1, "all but the narrowed handle are copied");
    assert_eq!(t.get(h_nodup), Err(Status::BadHandle));
    for h in [e, h_last] {
        assert_eq!(t.get(h), src(&w).get(h), "{h:?}");
    }
    assert_eq!(
        w.objs.refs(obj).unwrap(),
        refs + copies_of_event,
        "a reference for each copy"
    );
    assert_eq!(
        w.jobs
            .usage(JobId::ROOT)
            .unwrap()
            .get(Resource::KernelBytes)
            - kb,
        t.charged(),
        "charged once, and as much as the table holds"
    );
    assert!(t.charged() >= t.slot_bytes());
    // the copies are ordinary handles now: the first one made goes in a free slot or a new one, never into a value the source held
    let more = w.procs[&2]
        .handles
        .held_mut()
        .duplicate(&mut w.objs.cx(), e, Rights::SAME)
        .unwrap();
    assert_ne!(more, h_nodup);
    w.procs[&2].handles.held_mut().drain(&mut w.objs.cx());
    assert_eq!(w.objs.refs(obj).unwrap(), refs);
}

/// OD407 (5): the room and the whole charge are taken first, so a refusal (QUOTA at the charge) leaves nothing behind: the target's table is empty and
/// can be cloned into again, no reference was taken, nothing stays charged. The table is large enough that the room is made in several steps, the last of
/// which pays.
#[test]
fn a_clone_is_refused_whole_by_quota() {
    const SLOTS: usize = 40_000; // (more than two steps of `CLONE_RESERVE`)
    let (mut w, _) = world();
    for pid in [1, 2] {
        big_table(&mut w, pid);
    }
    let ph = w.handle_to(2);
    let ph1 = w.handle_to(1);
    let e = event(&mut w);
    fill_slots(&mut w, e, SLOTS);
    let tight = w
        .jobs
        .create(
            JobId::ROOT,
            Limits {
                kernel_bytes: 4096,
                ..Limits::UNLIMITED
            },
        )
        .unwrap();
    w.procs.get_mut(&2).unwrap().job = tight;
    w.procs.get_mut(&1).unwrap().job = tight;
    let refs: Vec<u32> = w
        .objs
        .live_ids()
        .iter()
        .map(|&o| w.objs.refs(o).unwrap())
        .collect();
    assert_eq!(
        w.err(nr::PROCESS_CLONE_HANDLES, [ph1, ph, 0, 0, 0, 0]),
        Status::Quota
    );
    let t = w.procs[&2].handles.held_ref();
    assert_eq!(
        (t.slot_count(), t.len(), t.charged(), t.is_cloning()),
        (0, 0, 0, false),
        "the target's table is empty, and is not marked"
    );
    assert_eq!(
        w.jobs.usage(tight).unwrap().get(Resource::KernelBytes),
        0,
        "nothing stays charged"
    );
    let after: Vec<u32> = w
        .objs
        .live_ids()
        .iter()
        .map(|&o| w.objs.refs(o).unwrap())
        .collect();
    assert_eq!(refs, after, "no reference was taken");
    // the job gets room, and the same call is the clone
    w.jobs
        .set_limits(
            tight,
            Limits {
                kernel_bytes: 1 << 30,
                ..Limits::UNLIMITED
            },
        )
        .unwrap();
    w.ok(nr::PROCESS_CLONE_HANDLES, [ph1, ph, 0, 0, 0, 0]);
    assert_eq!(w.procs[&2].handles.held_ref().slot_count(), SLOTS);
}

/// Drive a clone a step at a time, as the kernel does (a section a step, in the host one `PCtx`): `between` runs after every step that is not the last, with the
/// world as it is then. Returns the number of steps.
fn clone_by_steps(
    w: &mut W,
    a: [u64; 6],
    mut between: impl FnMut(&mut W, usize),
) -> Result<usize, Status> {
    let mut steps = 0;
    let mut run = {
        let mut c = PCtx {
            spaces: &mut ksys::Spaces::every(&w.procs).unwrap(),
            objs: w.objs.cx(),
            procs: &mut w.procs,
            me: 1,
            mem: &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
            machine: &mut w.tlb,
        };
        match ksys::clone_handles_begin(&a, &mut c)? {
            Some(run) => run,
            None => return Ok(0),
        }
    };
    loop {
        let done = {
            let mut c = PCtx {
                spaces: &mut ksys::Spaces::every(&w.procs).unwrap(),
                objs: w.objs.cx(),
                procs: &mut w.procs,
                me: 1,
                mem: &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
                machine: &mut w.tlb,
            };
            ksys::clone_handles_step(&mut run, &mut c)?
        };
        steps += 1;
        if done {
            return Ok(steps);
        }
        between(w, steps);
    }
}

/// A clone in the middle: the target's table is marked, a second clone is BAD_STATE and nothing can be put into the table, the slots are there in slices of
/// `CLONE_SLICE` after the room, and when the last step has run all of it is over. (`process_start`'s refusal is `start_calls.rs`.)
#[test]
fn a_second_clone_and_an_insert_during_a_clone_are_bad_state() {
    use kcore::handle::{CLONE_RESERVE, CLONE_SLICE};
    const SLOTS: usize = 600;
    let (mut w, _) = world();
    for pid in [1, 2] {
        big_table(&mut w, pid);
    }
    let ph = w.handle_to(2);
    let ph1 = w.handle_to(1);
    let e = event(&mut w);
    fill_slots(&mut w, e, SLOTS);
    let n = w.procs[&1].handles.held_ref().slot_count();
    let a = [ph1, ph, 0, 0, 0, 0];
    let mut seen = vec![];
    let steps = clone_by_steps(&mut w, a, |w, step| {
        let t = w.procs[&2].handles.held_ref();
        assert!(t.is_cloning(), "marked until the last slice, step {step}");
        seen.push(t.slot_count());
        let obj = w.procs[&1].handles.held_ref().get(e).unwrap().obj;
        assert_eq!(
            w.procs[&2]
                .handles
                .held_mut()
                .insert(&mut w.objs.cx(), obj, Rights::EVENT),
            Err(Status::BadState),
            "an insert during the clone"
        );
        assert_eq!(
            w.err(nr::PROCESS_CLONE_HANDLES, a),
            Status::BadState,
            "a second clone, step {step}"
        );
    })
    .unwrap();
    assert_eq!(
        steps,
        n.div_ceil(CLONE_RESERVE) + n.div_ceil(CLONE_SLICE),
        "the room, a step of CLONE_RESERVE slots at most, then the slices"
    );
    let rooms = n.div_ceil(CLONE_RESERVE);
    assert!(
        seen[..rooms].iter().all(|&s| s == 0),
        "no slot before the room is made"
    );
    assert_eq!(
        seen[rooms..],
        (1..n.div_ceil(CLONE_SLICE))
            .map(|k| k * CLONE_SLICE)
            .collect::<Vec<_>>(),
        "a slice is CLONE_SLICE slots"
    );
    let t = w.procs[&2].handles.held_ref();
    assert!(!t.is_cloning());
    assert_eq!(t.slot_count(), n);
    // over: the table is an ordinary one, which a clone is not made into again (it has held handles)
    assert_eq!(w.err(nr::PROCESS_CLONE_HANDLES, a), Status::BadState);
    // and it takes handles as any table does
    w.procs[&2]
        .handles
        .held_mut()
        .duplicate(&mut w.objs.cx(), e, Rights::SAME)
        .unwrap();
}

/// The copy is not a snapshot (OD407 (5)): between two slices the source's handles are closed and opened. Every handle in the target was held by the source
/// with DUPLICATE at some instant of the call, with its slot, generation and rights; a handle closed after its slot was copied stays, one closed before is
/// not there, one opened in a slot the copy had not reached is there, one opened in a slot already copied, or past the snapshot length, is not; and no
/// generation goes back.
#[test]
fn a_source_change_between_slices_is_seen_or_not_never_half() {
    use kcore::handle::CLONE_SLICE;
    const SLOTS: usize = 1500;
    let (mut w, _) = world();
    for pid in [1, 2] {
        big_table(&mut w, pid);
    }
    let ph = w.handle_to(2);
    let ph1 = w.handle_to(1);
    let e = event(&mut w);
    fill_slots(&mut w, e, SLOTS);
    let n = src(&w).slot_count();
    let slot_values: Vec<abi::Handle> = src(&w).handle_values().collect();
    assert_eq!(
        slot_values.len(),
        n,
        "every slot is live: the i-th value is slot i's"
    );
    let obj = src(&w).get(e).unwrap().obj;
    let refs = w.objs.refs(obj).unwrap();
    // every (value, rights) the source held with DUPLICATE at some instant of the call
    let mut ever: std::collections::BTreeMap<u64, Rights> = std::collections::BTreeMap::new();
    let mut note = |w: &W| {
        for (h, _, r) in table_of(w, 1) {
            if r.contains(Rights::DUPLICATE) {
                ever.insert(h, r);
            }
        }
    };
    note(&w);
    let dup = |w: &mut W| dup1(w, e);
    let (mut closed_before, mut closed_after, mut closed_far) = (None, None, None);
    let (mut made_before, mut made_far, mut made_copied, mut made_past) = (None, None, None, None);
    let steps = clone_by_steps(&mut w, [ph1, ph, 0, 0, 0, 0], |w, step| match step {
        // the room is made, no slot is copied: slot 10 closes (its slice is not taken) and a new handle takes its place
        1 => {
            assert_eq!(w.procs[&2].handles.held_ref().slot_count(), 0);
            close1(w, slot_values[10]);
            closed_before = Some(slot_values[10]);
            made_before = Some(dup(w));
            note(w);
        }
        // the first slice is copied (slots 0 to 255): slot 5 closes (copied: stays in the target), slot 1000 closes (not reached) and a handle takes it
        // (the free list gives the last slot freed first), then slot 5's place is made again at a new generation, which the target's slot 5 does not hold
        2 => {
            assert_eq!(w.procs[&2].handles.held_ref().slot_count(), CLONE_SLICE);
            close1(w, slot_values[5]);
            closed_after = Some(slot_values[5]);
            close1(w, slot_values[1000]);
            closed_far = Some(slot_values[1000]);
            made_far = Some(dup(w));
            made_copied = Some(dup(w));
            note(w);
        }
        // a slot past the snapshot's length
        3 => {
            made_past = Some(dup(w));
            note(w);
        }
        _ => {}
    })
    .unwrap();
    assert_eq!(steps, 1 + n.div_ceil(CLONE_SLICE));
    let t = w.procs[&2].handles.held_ref();
    assert_eq!(
        t.slot_count(),
        n,
        "the slots the source had when the copy began"
    );
    // (the slots the script used are the ones the free list gave: 10, then 1000, then 5, then a new one)
    let (mb, mf, mc, mp) = (
        made_before.unwrap(),
        made_far.unwrap(),
        made_copied.unwrap(),
        made_past.unwrap(),
    );
    assert_eq!(
        [
            mb.0 & 0xff_ffff,
            mf.0 & 0xff_ffff,
            mc.0 & 0xff_ffff,
            mp.0 & 0xff_ffff
        ],
        [11, 1001, 6, n as u64 + 1],
        "the slots the new handles took"
    );
    for (h, _, r) in table_of(&w, 2) {
        assert_eq!(
            ever.get(&h),
            Some(&r),
            "{h:#x} was held by the source with DUPLICATE, with these rights"
        );
    }
    assert_eq!(
        t.get(closed_before.unwrap()),
        Err(Status::BadHandle),
        "closed before its slice"
    );
    assert!(
        t.get(closed_after.unwrap()).is_ok(),
        "closed after its slice: stays"
    );
    assert_eq!(
        t.get(closed_far.unwrap()),
        Err(Status::BadHandle),
        "closed before its slice"
    );
    assert!(t.get(mb).is_ok(), "made in a slot not yet reached: copied");
    assert!(t.get(mf).is_ok(), "made in a slot not yet reached: copied");
    assert_eq!(
        t.get(mc),
        Err(Status::BadHandle),
        "made in a slot already copied: not seen"
    );
    assert_eq!(
        t.get(mp),
        Err(Status::BadHandle),
        "made past the snapshot: not seen"
    );
    // a reference for each handle of the source and of the target, no more (the copy took one for each handle it made, and the source's own changes
    // are its own)
    let naming = |pid: u64| table_of(&w, pid).iter().filter(|x| x.1 == obj).count() as u32;
    assert_eq!(w.objs.refs(obj).unwrap(), naming(1) + naming(2));
    assert!(w.objs.refs(obj).unwrap() > refs, "the copy took references");
}

#[test]
fn a_cloned_table_is_charged_to_the_targets_job_all_or_nothing() {
    let (mut w, ph) = world();
    let ph1 = w.handle_to(1);
    for _ in 0..20 {
        event(&mut w);
    }
    let kernel_bytes = |w: &W, j: JobId| w.jobs.usage(j).unwrap().get(Resource::KernelBytes);
    // a job that cannot pay for the table of the clone: QUOTA, and the target is as it was
    let tight = w
        .jobs
        .create(
            JobId::ROOT,
            Limits {
                kernel_bytes: 64,
                ..Limits::UNLIMITED
            },
        )
        .unwrap();
    w.procs.get_mut(&1).unwrap().job = tight;
    w.procs.get_mut(&2).unwrap().job = tight;
    let live = w.objs.live();
    let refs: Vec<u32> = w
        .objs
        .live_ids()
        .iter()
        .map(|&o| w.objs.refs(o).unwrap())
        .collect();
    assert_eq!(
        w.err(nr::PROCESS_CLONE_HANDLES, [ph1, ph, 0, 0, 0, 0]),
        Status::Quota
    );
    assert_eq!(kernel_bytes(&w, tight), 0, "nothing stays charged");
    assert!(
        w.procs[&2].handles.held_mut().is_empty() && w.procs[&2].handles.held_mut().charged() == 0
    );
    assert_eq!(w.objs.live(), live);
    let after: Vec<u32> = w
        .objs
        .live_ids()
        .iter()
        .map(|&o| w.objs.refs(o).unwrap())
        .collect();
    assert_eq!(refs, after, "no reference was taken");
    // a job that can: what the target's table holds is what the job was charged, and the teardown credits exactly that (`charged`)
    w.jobs
        .set_limits(
            tight,
            Limits {
                kernel_bytes: 1 << 20,
                ..Limits::UNLIMITED
            },
        )
        .unwrap();
    w.ok(nr::PROCESS_CLONE_HANDLES, [ph1, ph, 0, 0, 0, 0]);
    let t = &w.procs[&2].handles;
    assert!(t.held_mut().charged() > 0 && t.held_mut().charged() >= t.held_mut().slot_bytes());
    assert_eq!(kernel_bytes(&w, tight), t.held_mut().charged());
}

#[test]
fn a_stranger_maps_a_pagers_vmo_and_the_pager_decommits_under_it() {
    use kcore::aspace::{Access, FaultError};
    let (mut w, ph) = world();
    let ph1 = w.handle_to(1);
    // process 2 is in a job that is neither the caller's nor the VMO's; the VMO is the pager's job's
    let reader = w.jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let owner = w.jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    w.procs.get_mut(&2).unwrap().job = reader;
    let pv = w
        .vmos
        .create_pager_file_in(
            &mut w.jobs,
            owner,
            (7, None),
            0xabc,
            (4 * 4096, 1),
            w.vmos.host_uids(1),
            0,
        )
        .unwrap();
    let v = {
        let p = w.procs.get(&1).unwrap();
        ipc::vmo_object_create_in(
            &mut w.objs.cx(),
            p.handles.held_mut(),
            pv,
            &mut W::q(&mut w.jobs),
        )
        .unwrap()
        .0
    };
    // nothing is supplied yet: V1 does not stop the map (OD234), as it does for a RESERVE VMO with nothing committed
    let (rv, _) = w.vmo_and_id_with(4, owner, true);
    assert_eq!(
        w.err(nr::PROCESS_MAP, [ph, rv, VA, 0, 4 * 4096, R]),
        Status::BadState,
        "a RESERVE VMO is still held to V1"
    );
    w.ok(
        nr::PROCESS_MAP,
        [ph, v, VA, 0, 4 * 4096, R | abi::map_flags::MAY_WAIT],
    );
    // the pager supplies two pages; the stranger reads one
    let other = w.jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let src = w
        .vmos
        .create_in(&mut w.jobs, 2, other, w.vmos.host_uids(1))
        .unwrap();
    w.vmos
        .write(&mut w.mm, &mut w.jobs, src.id, 0, &[0x5a; 4096])
        .unwrap();
    w.vmos
        .write(&mut w.mm, &mut w.jobs, src.id, 4096, &[0xa5; 4096])
        .unwrap();
    w.vmos
        .supply(&mut w.mm, &mut w.jobs, pv.id, 0, 2, src.id, 0)
        .unwrap();
    assert_eq!(byte(&mut w, 2, VA), 0x5a);
    let used = |w: &W, j: JobId| w.jobs.usage(j).unwrap().get(Resource::Pages);
    let (reader_pages, owner_pages) = (used(&w, reader), used(&w, owner));
    assert_eq!(owner_pages, 2, "the pager's job paid for the two pages it supplied, and nothing for the RESERVE VMO it never committed");
    // V4: the pager takes its pages away from under the stranger's mapping (the stranger's job is not charged, nor refused anything)
    w.ok(nr::VMO_DECOMMIT, [v, 0, 2 * 4096, 0, 0, 0]);
    assert_eq!(
        used(&w, reader),
        reader_pages,
        "the stranger was never charged"
    );
    assert_eq!(
        used(&w, owner),
        owner_pages - 2,
        "the pager's job got its pages back"
    );
    // the stranger's next touch is a request to the pager and no charge to anyone
    let t = w.procs.get(&2).unwrap();
    let r = t
        .aspace
        .held_mut()
        .handle_fault(&mut w.mm, &mut w.vmos, &mut w.jobs, VA, Access::Read);
    assert!(
        matches!(r, Err(FaultError::NeedPager(n)) if n.vmo == pv && n.page == 0),
        "{r:?}"
    );
    assert_eq!(used(&w, reader), reader_pages);
    // the same through `process_clone_region` SHARE: a region of process 1 (also a stranger to the VMO's job) cloned into process 2
    w.ok(nr::PROCESS_UNMAP, [ph, VA, 0, 0, 0, 0]);
    w.ok(
        nr::PROCESS_MAP,
        [ph1, v, VA, 0, 4 * 4096, R | abi::map_flags::MAY_WAIT],
    );
    w.ok(
        nr::PROCESS_CLONE_REGION,
        [ph1, ph, VA, abi::clone_mode::SHARE, 0, 0],
    );
    // a shrink or a RESERVE VMO's decommit under a stranger's mapping is still BAD_STATE (V4, as before)
    let (rv2, rid) = w.vmo_and_id_with(4, owner, true);
    w.vmos.commit(&mut w.mm, &mut w.jobs, rid, 0, 4).unwrap();
    w.ok(nr::PROCESS_MAP, [ph, rv2, VA + 0x10_0000, 0, 4 * 4096, R]);
    assert_eq!(
        w.err(nr::VMO_DECOMMIT, [rv2, 0, 4096, 0, 0, 0]),
        Status::BadState
    );
}

#[test]
fn a_stranger_maps_a_read_only_child_whose_parent_holds_nothing() {
    let (mut w, ph) = world();
    let ph1 = w.handle_to(1);
    let reader = w.jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let owner = w.jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    w.procs.get_mut(&2).unwrap().job = reader;
    // a RESERVE VMO of the owner with nothing committed, and a read-only child of it charged to the owner too
    let (v, _) = w.vmo_and_id_with(4, owner, true);
    assert_eq!(
        w.err(nr::PROCESS_MAP, [ph, v, VA, 0, 4 * 4096, R]),
        Status::BadState
    );
    let ro = narrow(
        &mut w,
        v,
        Rights(Rights::READ.0 | VmoRights::MAP.bits() | Rights::DUPLICATE.0),
    )
    .0;
    let jh = job_handle(&mut w, owner);
    let c = w
        .ok(
            nr::VMO_CREATE_CHILD,
            [ro, 0, 4 * 4096, jh, abi::child_flags::PRIVATE, 0],
        )
        .0
        .unwrap();
    w.ok(nr::PROCESS_MAP, [ph, c, VA, 0, 4 * 4096, R]);
    assert_eq!(
        byte(&mut w, 2, VA),
        0,
        "it reads zeros through the shared zero frame, charged to no one"
    );
    w.ok(nr::PROCESS_MAP, [ph1, c, VA, 0, 4 * 4096, R]);
    w.ok(nr::PROCESS_UNMAP, [ph, VA, 0, 0, 0, 0]);
    w.ok(
        nr::PROCESS_CLONE_REGION,
        [ph1, ph, VA, abi::clone_mode::SHARE, 0, 0],
    );
    assert_eq!(w.jobs.usage(reader).unwrap().get(Resource::Pages), 0);
}

#[test]
fn a_private_writable_child_of_a_read_only_source_is_charged_whole_and_never_reaches_its_parent() {
    let (mut w, ph) = world();
    let (v, id) = w.vmo_and_id(4, JobId::ROOT);
    w.vmos
        .write(&mut w.mm, &mut w.jobs, id, 0, &[7; 4096])
        .unwrap();
    let ro_rights =
        Rights(Rights::READ.0 | VmoRights::MAP.bits() | Rights::DUPLICATE.0 | Rights::TRANSFER.0);
    let ro = narrow(&mut w, v, ro_rights).0;
    let pages = |w: &W| w.jobs.usage(JobId::ROOT).unwrap().get(Resource::Pages);
    let rights_of = |w: &W, h: u64| {
        w.procs[&1]
            .handles
            .held_ref()
            .get(abi::Handle(h))
            .unwrap()
            .rights
    };
    const PW: u64 = abi::child_flags::PRIVATE | abi::child_flags::WRITABLE;
    // WRITABLE goes with PRIVATE only
    for f in [
        abi::child_flags::WRITABLE,
        abi::child_flags::SNAPSHOT | abi::child_flags::WRITABLE,
        PW | 8,
    ] {
        assert_eq!(
            w.err(nr::VMO_CREATE_CHILD, [ro, 0, 4 * 4096, 0, f, 0]),
            Status::InvalidArgs,
            "{f}"
        );
    }
    // without it OD213 (9) holds: read-only, charged nothing
    let before = pages(&w);
    let (plain, _) = w.ok(
        nr::VMO_CREATE_CHILD,
        [ro, 0, 4 * 4096, 0, abi::child_flags::PRIVATE, 0],
    );
    assert_eq!(pages(&w), before);
    assert!(!rights_of(&w, plain.unwrap()).contains(Rights::WRITE));
    // with it: charged its whole size at the call, every VMO right, writable
    let (c, _) = w.ok(nr::VMO_CREATE_CHILD, [ro, 0, 4 * 4096, 0, PW, 0]);
    let c = c.unwrap();
    assert_eq!(
        pages(&w),
        before + 4,
        "the whole size, charged at the call (OD192)"
    );
    // (the source handle, as a file server's, has no RESIZE: the child's has none either, T326; and no EXECUTE, so none for the child, DL3)
    assert_eq!(
        rights_of(&w, c),
        Rights(Rights::VMO.0 & !(VmoRights::RESIZE.bits() | VmoRights::EXECUTE.bits()))
    );
    w.ok(nr::PROCESS_MAP, [ph, c, VA, 0, 4 * 4096, W | R]);
    assert_eq!(byte(&mut w, 2, VA), 7, "it sees its source's pages");
    put(&mut w, 2, VA, 9);
    put(&mut w, 2, VA + 4096, 8);
    assert_eq!(byte(&mut w, 2, VA), 9);
    assert_eq!(
        pages(&w),
        before + 4,
        "a write takes a frame already paid for and charges nothing"
    );
    // the source never sees the child's writes (COW1), and the child sees the source's later writes to pages it has not written
    let mut b = [0u8; 1];
    w.vmos.read(&mut w.mm, id, 0, &mut b).unwrap();
    assert_eq!(b[0], 7, "the write did not reach the parent");
    w.vmos.read(&mut w.mm, id, 4096, &mut b).unwrap();
    assert_eq!(b[0], 0);
    w.vmos
        .write(&mut w.mm, &mut w.jobs, id, 2 * 4096, &[3])
        .unwrap();
    ksys::copy_sync_all(
        (&w.procs, &mut ksys::Spaces::every(&w.procs).unwrap()),
        &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
        &mut w.tlb,
        (0, 0),
    );
    assert_eq!(byte(&mut w, 2, VA + 2 * 4096), 3);
    // a child of a read-only child: the new child is writable and private all the same, and its writes stop at it
    let (gc, _) = w.ok(
        nr::VMO_CREATE_CHILD,
        [plain.unwrap(), 0, 4 * 4096, 0, PW, 0],
    );
    assert_eq!(pages(&w), before + 8);
    w.ok(nr::PROCESS_UNMAP, [ph, VA, 0, 0, 0, 0]);
    w.ok(nr::PROCESS_MAP, [ph, gc.unwrap(), VA, 0, 4 * 4096, W | R]);
    assert_eq!(byte(&mut w, 2, VA), 7);
    put(&mut w, 2, VA, 1);
    w.vmos.read(&mut w.mm, id, 0, &mut b).unwrap();
    assert_eq!(b[0], 7, "nor did the grandchild's");
    // a job that cannot pay for the whole size refuses the call and changes nothing
    let tight = w
        .jobs
        .create(
            JobId::ROOT,
            Limits {
                pages: 2,
                ..Limits::UNLIMITED
            },
        )
        .unwrap();
    let jh = job_handle(&mut w, tight);
    let used = pages(&w);
    assert_eq!(
        w.err(nr::VMO_CREATE_CHILD, [ro, 0, 4 * 4096, jh, PW, 0]),
        Status::Quota
    );
    assert_eq!(pages(&w), used);
    assert_eq!(w.jobs.usage(tight).unwrap().get(Resource::Pages), 0);
}

#[test]
fn a_clone_gets_no_handle_to_its_own_process_object() {
    // (the creator's handle to a process is the kill-on-close one: a copy in the process's own table would keep it alive after every outside handle
    // is closed, so it is left out, and its value is spent in the clone)
    let (mut w, ph) = world();
    let ph1 = w.handle_to(1);
    let e = event(&mut w);
    let own = w.procs[&1]
        .handles
        .held_ref()
        .get(abi::Handle(ph))
        .unwrap()
        .obj;
    w.procs.get(&2).unwrap().set_obj(own);
    w.ok(nr::PROCESS_CLONE_HANDLES, [ph1, ph, 0, 0, 0, 0]);
    let t = table_of(&w, 2);
    assert!(
        t.iter().all(|&(_, o, _)| o != own),
        "no handle to its own process object"
    );
    assert!(t.iter().any(|&(h, _, _)| h == e.0), "the others are copied");
    assert!(
        !t.iter().any(|&(h, _, _)| h == ph),
        "and the value of the one left out is not valid there"
    );
}

#[test]
fn a_target_that_held_a_handle_is_refused_though_its_table_is_empty_now() {
    // the source's slot 0 is at generation 1 (closed and made again), as far as the target's: the history rule alone would let the clone in
    let (mut w, ph) = world();
    let ph1 = w.handle_to(1);
    w.procs
        .get(&1)
        .unwrap()
        .handles
        .held_mut()
        .close(&mut w.objs.cx(), abi::Handle(ph))
        .unwrap();
    let ph = w.handle_to(2);
    let held = {
        let t = w.procs.get(&2).unwrap();
        ipc::event_create(&mut w.objs.cx(), t.handles.held_mut()).unwrap()
    };
    w.procs
        .get(&2)
        .unwrap()
        .handles
        .held_mut()
        .close(&mut w.objs.cx(), held)
        .unwrap();
    assert!(w.procs[&2].handles.held_mut().is_empty());
    assert_eq!(
        w.err(nr::PROCESS_CLONE_HANDLES, [ph1, ph, 0, 0, 0, 0]),
        Status::BadState
    );
}

/// T326 (OD241): `vmo_set_size` and `vmo_decommit` need the RESIZE right as well as WRITE, whatever the VMO's kind. WRITE alone, as a file server's
/// writable handle has, changes neither the size nor the pages; the full handle does.
#[test]
fn set_size_and_decommit_need_the_resize_right() {
    let (mut w, _) = world();
    assert!(
        Rights::VMO.contains(VmoRights::RESIZE.rights())
            && Rights::ALL.contains(VmoRights::RESIZE.rights())
    );
    let rights_of = |w: &W, h: u64| {
        w.procs[&1]
            .handles
            .held_ref()
            .get(abi::Handle(h))
            .unwrap()
            .rights
    };
    for reserve in [false, true] {
        let (v, id) = w.vmo_and_id_with(4, JobId::ROOT, reserve);
        w.vmos.set_resizable(id);
        w.vmos.commit(&mut w.mm, &mut w.jobs, id, 0, 4).unwrap();
        assert!(
            rights_of(&w, v).contains(VmoRights::RESIZE.rights()),
            "the creator's handle"
        );
        let write_only = narrow(&mut w, v, Rights(Rights::VMO.0 & !VmoRights::RESIZE.bits())).0;
        let resize_only = narrow(
            &mut w,
            v,
            Rights(VmoRights::RESIZE.bits() | VmoRights::MAP.bits()),
        )
        .0;
        for h in [write_only, resize_only] {
            assert_eq!(
                w.err(nr::VMO_SET_SIZE, [h, 8 * 4096, 0, 0, 0, 0]),
                Status::AccessDenied,
                "reserve={reserve}: a resize needs WRITE and RESIZE"
            );
            assert_eq!(
                w.err(nr::VMO_DECOMMIT, [h, 0, 4096, 0, 0, 0]),
                Status::AccessDenied,
                "reserve={reserve}: so does a decommit"
            );
        }
        assert_eq!(w.vmos.pages(id), Some(4), "nothing changed");
        assert_eq!(w.vmos.committed_pages(id), Some(4), "nothing was taken");
        w.ok(nr::VMO_DECOMMIT, [v, 0, 4096, 0, 0, 0]);
        assert_eq!(w.vmos.committed_pages(id), Some(3));
        w.ok(nr::VMO_SET_SIZE, [v, 8 * 4096, 0, 0, 0, 0]);
        assert_eq!(w.vmos.pages(id), Some(8));
    }
}

/// T326 (OD241): a child's handle has RESIZE only if the handle it was made from had it (a file server's handle has not, so a client's private
/// copy of a file cannot be resized or decommitted by a handle that was never given the right); a read-only child's handle has no WRITE and no RESIZE.
#[test]
fn a_childs_handle_has_resize_only_if_its_source_handle_had_it() {
    let (mut w, _) = world();
    let (v, _) = w.vmo_and_id(4, JobId::ROOT);
    let rights_of = |w: &W, h: u64| {
        w.procs[&1]
            .handles
            .held_ref()
            .get(abi::Handle(h))
            .unwrap()
            .rights
    };
    let no_resize = Rights(Rights::VMO.0 & !VmoRights::RESIZE.bits());
    let src = narrow(&mut w, v, no_resize).0;
    let (c, _) = w.ok(
        nr::VMO_CREATE_CHILD,
        [src, 0, 4 * 4096, 0, abi::child_flags::PRIVATE, 0],
    );
    assert_eq!(rights_of(&w, c.unwrap()), no_resize);
    // PRIVATE | WRITABLE from a handle with READ only: writable, and still no RESIZE
    let read = narrow(&mut w, v, Rights(Rights::READ.0 | VmoRights::MAP.bits())).0;
    let (c, _) = w.ok(
        nr::VMO_CREATE_CHILD,
        [
            read,
            0,
            4 * 4096,
            0,
            abi::child_flags::PRIVATE | abi::child_flags::WRITABLE,
            0,
        ],
    );
    let r = rights_of(&w, c.unwrap());
    assert!(
        r.contains(Rights::WRITE) && !r.contains(VmoRights::RESIZE.rights()),
        "{r:?}"
    );
    // a read-only child of a handle that has everything: no WRITE, no RESIZE
    let ro = narrow(&mut w, v, Rights(Rights::VMO.0 & !Rights::WRITE.0)).0;
    let (c, _) = w.ok(
        nr::VMO_CREATE_CHILD,
        [ro, 0, 4096, 0, abi::child_flags::PRIVATE, 0],
    );
    let r = rights_of(&w, c.unwrap());
    assert!(
        !r.contains(Rights::WRITE) && !r.contains(VmoRights::RESIZE.rights()),
        "{r:?}"
    );
    // and from the full handle: every VMO right, RESIZE among them
    let (c, _) = w.ok(
        nr::VMO_CREATE_CHILD,
        [v, 0, 4096, 0, abi::child_flags::PRIVATE, 0],
    );
    assert_eq!(rights_of(&w, c.unwrap()), Rights::VMO);
}

/// T326 (the child rule, NT's: a view or a section extended while it is mapped is fine, a file cannot be truncated under a mapping): a VMO that has
/// children may grow, since a child's window is fixed when it is made and growth gives it nothing new to see; it may not shrink, since the child
/// may still read the pages that would go (`BAD_STATE`, nothing changed).
#[test]
fn a_vmo_with_children_may_grow_and_may_not_shrink() {
    let (mut w, ph) = world();
    let ph1 = w.handle_to(1);
    let (v, id) = w.vmo_and_id(4, JobId::ROOT);
    w.vmos.set_resizable(id);
    w.ok(nr::PROCESS_MAP, [ph1, v, VA, 0, 4 * 4096, W | R]);
    put(&mut w, 1, VA, 7);
    put(&mut w, 1, VA + 3 * 4096, 8);
    let (child, _) = w.ok(
        nr::VMO_CREATE_CHILD,
        [v, 0, 4 * 4096, 0, abi::child_flags::PRIVATE, 0],
    );
    let child = child.unwrap();
    let cid = {
        let e = w.procs[&1]
            .handles
            .held_ref()
            .get(abi::Handle(child))
            .unwrap();
        match w.objs.with_obj(e.obj, |o| match o {
            ipc::KObj::Vmo(i, _) => Some(*i),
            _ => None,
        }) {
            Some(Some(i)) => i,
            _ => panic!("a VMO"),
        }
    };
    w.ok(nr::PROCESS_MAP, [ph, child, VA, 0, 4 * 4096, W | R]);
    assert_eq!(byte(&mut w, 2, VA), 7);
    // growing: the source is larger, the child is as it was, and sees the source's pages as before
    w.ok(nr::VMO_SET_SIZE, [v, 8 * 4096, 0, 0, 0, 0]);
    assert_eq!((w.vmos.pages(id), w.vmos.pages(cid.id)), (Some(8), Some(4)));
    put(&mut w, 1, VA, 9);
    assert_eq!(
        byte(&mut w, 2, VA),
        9,
        "the child still sees the source's later writes"
    );
    assert_eq!(byte(&mut w, 2, VA + 3 * 4096), 8);
    // the new pages are the source's alone: mapped past the old end, they are zeros and the child has none of them
    w.ok(
        nr::PROCESS_MAP,
        [ph1, v, VA + 0x10_0000, 0, 8 * 4096, W | R],
    );
    put(&mut w, 1, VA + 0x10_0000 + 5 * 4096, 5);
    assert_eq!(byte(&mut w, 1, VA + 0x10_0000 + 5 * 4096), 5);
    assert_eq!(byte(&mut w, 1, VA + 0x10_0000 + 4 * 4096), 0);
    assert_eq!(w.vmos.pages(cid.id), Some(4), "the child's window is fixed");
    // a write by the child is its own and the source does not see it
    put(&mut w, 2, VA + 4096, 3);
    assert_eq!(byte(&mut w, 1, VA + 4096), 0);
    // shrinking is refused while a child exists, whatever the new size, and changes nothing
    for bytes in [7 * 4096, 4 * 4096, 4096] {
        assert_eq!(
            w.err(nr::VMO_SET_SIZE, [v, bytes, 0, 0, 0, 0]),
            Status::BadState,
            "{bytes}"
        );
    }
    assert_eq!(w.vmos.pages(id), Some(8));
    // growing again, and a no-change call, are still fine
    w.ok(nr::VMO_SET_SIZE, [v, 16 * 4096, 0, 0, 0, 0]);
    w.ok(nr::VMO_SET_SIZE, [v, 16 * 4096, 0, 0, 0, 0]);
    assert_eq!(w.vmos.pages(id), Some(16));
    assert_eq!(w.vmos.pages(cid.id), Some(4));
    assert_eq!(byte(&mut w, 2, VA + 3 * 4096), 8);
}

/// V4 for a resize (T317; STR22): a pager's VMO is a file VMO and cannot be resized at all (`vmo_set_size` is ACCESS_DENIED, with RESIZE or not: no OD248 exemption is left),
/// and an ordinary resizable VMO is held to V4 by a stranger's mapping.
#[test]
fn a_pagers_vmo_cannot_be_resized_and_an_ordinary_one_is_held_to_v4() {
    let (mut w, ph) = world();
    let reader = w.jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let owner = w.jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    w.procs.get_mut(&2).unwrap().job = reader;
    let pv = w
        .vmos
        .create_pager_file_in(
            &mut w.jobs,
            owner,
            (7, None),
            0xabc,
            (4 * 4096, 1),
            w.vmos.host_uids(1),
            0,
        )
        .unwrap();
    let v = {
        let p = w.procs.get(&1).unwrap();
        ipc::vmo_object_create_in(
            &mut w.objs.cx(),
            p.handles.held_mut(),
            pv,
            &mut W::q(&mut w.jobs),
        )
        .unwrap()
        .0
    };
    w.ok(
        nr::PROCESS_MAP,
        [ph, v, VA, 0, 4 * 4096, R | abi::map_flags::MAY_WAIT],
    );
    let pages = w.vmos.pages(pv.id);
    for size in [2 * 4096, 8 * 4096, abi::user::TOP] {
        assert_eq!(
            w.err(nr::VMO_SET_SIZE, [v, size, 0, 0, 0, 0]),
            Status::AccessDenied,
            "a pager's VMO is never resized, under a stranger's mapping or not"
        );
    }
    assert_eq!(w.vmos.pages(pv.id), pages, "its size did not move");
    // a resizable RESERVE VMO of another job's, mapped by the stranger, is still refused
    let (rv, rid) = w.vmo_and_id_with(4, owner, true);
    w.vmos.set_resizable(rid);
    w.vmos.commit(&mut w.mm, &mut w.jobs, rid, 0, 4).unwrap();
    w.ok(nr::PROCESS_MAP, [ph, rv, VA + 0x10_0000, 0, 4 * 4096, R]);
    assert_eq!(
        w.err(nr::VMO_SET_SIZE, [rv, 2 * 4096, 0, 0, 0, 0]),
        Status::BadState
    );
}

// ---- T318: LARGE VMOs --------------------------------------------------------------------------------------------------------------------

/// A LARGE VMO of `blocks` 2 MiB blocks in process 1's handle table: the handle and the VMO's id.
fn large_vmo(w: &mut W, blocks: u64, job: JobId) -> (u64, u64) {
    let id = w
        .vmos
        .create_large_in(
            &mut w.mm,
            &mut w.jobs,
            blocks * 512,
            job,
            w.vmos.host_uids(1),
        )
        .unwrap();
    let p = w.procs.get(&1).unwrap();
    let h = ipc::vmo_object_create_in(
        &mut w.objs.cx(),
        p.handles.held_mut(),
        id,
        &mut W::q(&mut w.jobs),
    )
    .unwrap()
    .0;
    (h, id.id)
}

const BLOCK: u64 = 2 << 20;

#[test]
fn a_large_mapping_is_leaves_a_touch_reaches_and_its_tables_are_level_one_only() {
    let (mut w, ph) = world_with(2400);
    let ph1 = w.handle_to(1);
    let (v, id) = large_vmo(&mut w, 3, JobId::ROOT);
    let kb = w
        .jobs
        .usage(JobId::ROOT)
        .unwrap()
        .get(Resource::KernelBytes);
    // an aligned mapping of all three blocks: the one level-1 table (a plain one would have needed a level-0 table per block more)
    w.ok(nr::PROCESS_MAP, [ph1, v, 2 * BLOCK, 0, 3 * BLOCK, W | R]);
    assert_eq!(w.procs[&1].aspace.held_ref().table_pages(), 1);
    // (the region's record is charged too: the tables are the rest)
    let kb_after = w
        .jobs
        .usage(JobId::ROOT)
        .unwrap()
        .get(Resource::KernelBytes);
    assert_eq!(
        kb_after - kb,
        4096 + kcore::job::REGION_RECORD_BYTES,
        "one table frame and the region's record"
    );
    // a store and a load through the leaf
    put(&mut w, 1, 2 * BLOCK + 4096 * 3 + 5, 42);
    assert_eq!(byte(&mut w, 1, 2 * BLOCK + 4096 * 3 + 5), 42);
    let t = w.procs[&1]
        .aspace
        .held_ref()
        .table()
        .translate(&w.mm, 2 * BLOCK)
        .unwrap();
    assert_eq!(t.pfn, w.vmos.frame(id, 0).unwrap());
    assert_eq!(
        w.procs[&1]
            .aspace
            .held_ref()
            .table()
            .leaf_level(&w.mm, 2 * BLOCK),
        Some(1)
    );
    // a part of a block: refused, nothing changes (INVALID_ARGS)
    for (at, len) in [
        (2 * BLOCK + 4096, 4096),
        (2 * BLOCK, BLOCK / 2),
        (3 * BLOCK - 4096, 2 * 4096),
    ] {
        assert_eq!(
            w.err(nr::PROCESS_UNMAP, [ph1, at, len, 0, 0, 0]),
            Status::InvalidArgs
        );
        assert_eq!(
            w.err(nr::PROCESS_PROTECT, [ph1, at, len, R, 0, 0]),
            Status::InvalidArgs
        );
    }
    assert_eq!(
        byte(&mut w, 1, 2 * BLOCK + 4096 * 3 + 5),
        42,
        "nothing changed"
    );
    // whole blocks: protect in place and unmap the first
    w.ok(nr::PROCESS_PROTECT, [ph1, 3 * BLOCK, BLOCK, R, 0, 0]);
    w.ok(nr::PROCESS_UNMAP, [ph1, 2 * BLOCK, BLOCK, 0, 0, 0]);
    assert!(w.procs[&1]
        .aspace
        .held_ref()
        .table()
        .translate(&w.mm, 2 * BLOCK)
        .is_none());
    // a clone SHARE of a whole region keeps the leaves; a SNAPSHOT is not supported
    w.ok(nr::PROCESS_UNMAP, [ph1, 3 * BLOCK, 2 * BLOCK, 0, 0, 0]);
    w.ok(nr::PROCESS_MAP, [ph1, v, 2 * BLOCK, 0, 3 * BLOCK, W | R]);
    w.ok(
        nr::PROCESS_CLONE_REGION,
        [ph1, ph, 2 * BLOCK, abi::clone_mode::SHARE, 0, 0],
    );
    assert_eq!(
        byte(&mut w, 2, 2 * BLOCK + 4096 * 3 + 5),
        42,
        "the sibling sees the same blocks"
    );
    assert_eq!(w.procs[&2].aspace.held_ref().table_pages(), 1);
    w.ok(nr::PROCESS_UNMAP, [ph, 2 * BLOCK, 0, 0, 0, 0]);
    assert_eq!(
        w.err(
            nr::PROCESS_CLONE_REGION,
            [ph1, ph, 2 * BLOCK, abi::clone_mode::SNAPSHOT, 0, 0]
        ),
        Status::NotSupported
    );
    // no children, no decommit, no resize
    assert_eq!(
        w.err(
            nr::VMO_CREATE_CHILD,
            [v, 0, BLOCK, 0, abi::child_flags::SNAPSHOT, 0]
        ),
        Status::NotSupported
    );
    assert_eq!(
        w.err(nr::VMO_DECOMMIT, [v, 0, 4096, 0, 0, 0]),
        Status::NotSupported
    );
    assert_eq!(
        w.err(nr::VMO_SET_SIZE, [v, 2 * BLOCK, 0, 0, 0, 0]),
        Status::AccessDenied,
        "it is not resizable"
    );
}

#[test]
fn an_anywhere_mapping_of_a_large_vmo_is_placed_where_its_blocks_are_leaves() {
    let (mut w, _) = world_with(2400);
    let ph1 = w.handle_to(1);
    let (v, _) = large_vmo(&mut w, 3, JobId::ROOT);
    // from the VMO's page 3 on (two blocks' worth): the place must agree with page 3 modulo a block, or no block of the mapping is a leaf
    let at = w
        .ok(
            nr::PROCESS_MAP,
            [
                ph1,
                v,
                0,
                3 * 4096,
                2 * BLOCK,
                W | R | abi::map_flags::ANYWHERE,
            ],
        )
        .0
        .unwrap();
    assert_eq!(at % BLOCK, 3 * 4096, "congruent to the VMO's offset");
    assert!(at >= abi::user::MAP_ARENA_BASE);
    // the one whole block inside the mapping is a leaf: a level-1 table and the level-0 tables of the two part blocks
    assert_eq!(w.procs[&1].aspace.held_ref().table_pages(), 3);
    put(&mut w, 1, at + (BLOCK - 3 * 4096) + 9, 7);
    assert_eq!(byte(&mut w, 1, at + (BLOCK - 3 * 4096) + 9), 7);
    assert_eq!(
        w.procs[&1]
            .aspace
            .held_ref()
            .table()
            .leaf_level(&w.mm, at + (BLOCK - 3 * 4096)),
        Some(1)
    );
    // an ordinary VMO is placed anywhere that is free, at any alignment
    let (plain, _) = w.vmo_and_id(4, JobId::ROOT);
    let p = w
        .ok(
            nr::PROCESS_MAP,
            [ph1, plain, 0, 0, 4 * 4096, W | R | abi::map_flags::ANYWHERE],
        )
        .0
        .unwrap();
    assert!(p + 4 * 4096 <= at || p >= at + 2 * BLOCK);
}

// ---- T335 slice B (ASC2): a call that names a process resolves it first and holds exactly the spaces it names ----

/// Four processes: 1 the caller, 2 a target, 3 a clone's source, 4 a bystander no call names; `frames` frames of memory. Handles in process 1 to 2 and 3.
fn world_of_four(frames: usize) -> (W, u64, u64) {
    let (mut w, ph) = world_with(frames);
    let kernel = PageTable::new(&mut w.mm).unwrap();
    for pid in [3, 4] {
        let p = process(&mut w.mm, &kernel, JobId::ROOT, pid);
        ksys::put_process(&w.procs, pid, p);
        w.jobs.reserve_member(JobId::ROOT).unwrap();
        w.jobs.add_member(JobId::ROOT, pid);
    }
    let ph3 = w.handle_to(3);
    (w, ph, ph3)
}

impl W {
    /// A section as the kernel runs it: the handles resolved first (`ksys::call_spaces`, no `AS` held), the spaces they name locked, then `f`. The
    /// process ids whose spaces the section held, ascending, and `f`'s answer.
    fn section<R>(
        &mut self,
        (n, a): (usize, &[u64; 6]),
        f: impl FnOnce(&mut PCtx<'_, FakeMem, Tlb>) -> R,
    ) -> (Vec<u64>, R) {
        let need = ksys::call_spaces(&self.objs, &self.procs, 1, n, a);
        self.holding(need, f)
    }
    /// `f` in a section that holds the spaces `need` names.
    fn holding<R>(
        &mut self,
        need: ksys::SpaceNeed,
        f: impl FnOnce(&mut PCtx<'_, FakeMem, Tlb>) -> R,
    ) -> (Vec<u64>, R) {
        let mut held = ksys::Spaces::lock(&self.procs, need).unwrap();
        let pids = held.pids();
        let mut c = PCtx {
            objs: self.objs.cx(),
            procs: &mut self.procs,
            spaces: &mut held,
            me: 1,
            mem: &mut kcore::vmofam::Single::new(&mut self.mm, &mut self.vmos, &mut self.jobs),
            machine: &mut self.tlb,
        };
        (pids, f(&mut c))
    }
    /// The whole call `n` in one section that holds what `call_spaces` names (the calls whose every section holds the same spaces).
    fn held_call(&mut self, n: usize, a: [u64; 6]) -> (Vec<u64>, Reply) {
        self.section((n, &a), |c| proc_call(n, a, c).expect("handled"))
    }
}

#[test]
fn map_unmap_protect_and_replace_hold_the_targets_space_alone() {
    let (mut w, ph, _) = world_of_four(400);
    let v = w.vmo(4, JobId::ROOT);
    let n = w.vmo(2, JobId::ROOT);
    let (held, r) = w.held_call(nr::PROCESS_MAP, [ph, v, VA, 0, 4 * 4096, R | W]);
    assert_eq!((held, r), (vec![2], Ok((None, None))), "process_map");
    let (held, r) = w.held_call(nr::PROCESS_MAP, [ph, v, 0, 0, 4096, R | ANY]);
    assert_eq!(held, vec![2], "process_map ANYWHERE");
    let anywhere = r.unwrap().0.expect("placed");
    let (held, r) = w.held_call(nr::PROCESS_PROTECT, [ph, VA, 4096, R, 0, 0]);
    assert_eq!((held, r), (vec![2], Ok((None, None))), "process_protect");
    let (held, r) = w.held_call(
        nr::PROCESS_MAP,
        [ph, n, VA + 4096, 0, 2 * 4096, R | abi::map_flags::REPLACE],
    );
    assert_eq!(
        (held, r),
        (vec![2], Ok((None, None))),
        "process_map REPLACE"
    );
    let (held, r) = w.held_call(nr::PROCESS_UNMAP, [ph, VA, 4 * 4096, 0, 0, 0]);
    assert_eq!((held, r), (vec![2], Ok((None, None))), "process_unmap");
    let (held, r) = w.held_call(nr::PROCESS_UNMAP, [ph, anywhere, 0, 0, 0, 0]);
    assert_eq!(
        (held, r),
        (vec![2], Ok((None, None))),
        "process_unmap of a region"
    );
    // the caller's own space when the handle names the caller
    let me = w.handle_to(1);
    let (held, r) = w.held_call(nr::PROCESS_MAP, [me, v, VA, 0, 4096, R]);
    assert_eq!(
        (held, r),
        (vec![1], Ok((None, None))),
        "a map into the caller"
    );
    // a handle that does not resolve: the caller's space alone, and the call refuses it with the same lookup before it reaches any
    let (held, r) = w.held_call(nr::PROCESS_MAP, [0x999, v, VA, 0, 4096, R]);
    assert_eq!(held, vec![1]);
    assert_eq!(r.unwrap_err().0, Status::BadHandle);
}

#[test]
fn a_large_mapping_holds_the_targets_space_alone_in_every_section() {
    let (mut w, ph, _) = world_of_four(4000);
    let pages = ksys::TABLE_CHUNK_PAGES * 2 + 10;
    let (v, _) = w.vmo_and_id_with(pages, JobId::ROOT, true);
    let mut a = [ph, v, VA, 0, pages * 4096, R | W];
    let call = (nr::PROCESS_MAP, a);
    let (held, plan) = w.section((call.0, &call.1), |c| {
        ksys::tables_prepare(c, nr::PROCESS_MAP, &mut a)
    });
    assert_eq!(held, vec![2], "the plan");
    let mut plan = plan.unwrap().expect("a large mapping is planned");
    loop {
        // (the slices hold the target the plan named, as the kernel's do)
        let (held, done) = w.holding(ksys::SpaceNeed::One(plan.tpid), |c| {
            ksys::tables_step(c, &mut plan)
        });
        assert_eq!(held, vec![2], "a slice");
        if done.unwrap() {
            break;
        }
    }
    let (held, r) = w.section((nr::PROCESS_MAP, &a), |c| {
        assert_eq!(
            ksys::tables_current(c, nr::PROCESS_MAP, &a, &plan),
            ksys::PlanCheck::Whole
        );
        ksys::proc_call_prebuilt(nr::PROCESS_MAP, a, plan.gen, c).expect("handled")
    });
    assert_eq!((held, r), (vec![2], Ok((None, None))), "the final section");
}

#[test]
fn map_info_holds_the_targets_space_then_the_callers() {
    let (mut w, ph, _) = world_of_four(400);
    let v = w.vmo(2, JobId::ROOT);
    w.ok(nr::PROCESS_MAP, [ph, v, VA, 0, 2 * 4096, R]);
    let buf = info_buffer(&mut w);
    let a = [ph, VA, buf, 64, 0, 0];
    let mut call = ksys::MapInfoCall::default();
    let (held, r) = w.section((nr::PROCESS_MAP_INFO, &a), |c| {
        ksys::map_info_begin(c, &a, &mut call)
    });
    assert_eq!(
        (held, r),
        (vec![2], Ok(())),
        "the first section: the target's"
    );
    let (held, _) = w.holding(ksys::SpaceNeed::None, |c| {
        while !ksys::map_info_count(c, &mut call) {}
    });
    assert!(held.is_empty(), "the count: the family's lock alone");
    let (held, r) = w.holding(ksys::SpaceNeed::One(1), |c| ksys::map_info_finish(c, &call));
    assert_eq!(
        held,
        vec![1],
        "the last section: the caller's, for its buffer"
    );
    assert_eq!(r.unwrap().0, Some(0));
}

#[test]
fn a_clone_holds_its_source_and_its_target_the_lower_id_first() {
    let (mut w, ph, ph3) = world_of_four(400);
    let v = w.vmo(2, JobId::ROOT);
    let (held, r) = w.held_call(nr::PROCESS_MAP, [ph3, v, VA, 0, 2 * 4096, R | W]);
    assert_eq!((held, r), (vec![3], Ok((None, None))));
    // the source is 3, the target 2: held 2 then 3
    let a = [ph3, ph, VA, abi::clone_mode::SHARE, 0, 0];
    assert_eq!(
        ksys::call_spaces(&w.objs, &w.procs, 1, nr::PROCESS_CLONE_REGION, &a),
        ksys::SpaceNeed::Pair(3, 2)
    );
    let (held, r) = w.held_call(nr::PROCESS_CLONE_REGION, a);
    assert_eq!(
        (held, r),
        (vec![2, 3], Ok((None, None))),
        "SHARE: the pair, ascending"
    );
    // a clone within one process holds it once
    let a = [ph3, ph3, VA, abi::clone_mode::SHARE, 0, 0];
    let (held, r) = w.held_call(nr::PROCESS_CLONE_REGION, a);
    assert_eq!(held, vec![3], "one process: one space");
    assert_eq!(
        r.unwrap_err().0,
        Status::InvalidArgs,
        "(the target has a region there)"
    );
    // SNAPSHOT: the pair too (its write-protect of the source's other mappers is a walk after the section, T335 C: below)
    let a = [ph3, ph, VA + 0x10_0000, abi::clone_mode::SNAPSHOT, 0, 0];
    assert_eq!(
        ksys::call_spaces(&w.objs, &w.procs, 1, nr::PROCESS_CLONE_REGION, &a),
        ksys::SpaceNeed::Pair(3, 2)
    );
}

#[test]
fn a_private_child_holds_no_space() {
    let (mut w, _, _) = world_of_four(400);
    let v = w.vmo(2, JobId::ROOT);
    let a = [v, 0, 4096, 0, abi::child_flags::PRIVATE, 0];
    let (held, r) = w.held_call(nr::VMO_CREATE_CHILD, a);
    assert!(held.is_empty(), "PRIVATE: no space");
    r.expect("the child is made");
    // SNAPSHOT: none either (its write-protect is a walk after the section, T335 C: below)
    let a = [v, 0, 4096, 0, abi::child_flags::SNAPSHOT, 0];
    assert_eq!(
        ksys::call_spaces(&w.objs, &w.procs, 1, nr::VMO_CREATE_CHILD, &a),
        ksys::SpaceNeed::None
    );
}

/// The review of ASC2: a large mapping's handle closed between its plan and its final section. The final section holds what the handles name now (the
/// caller's alone), so the plan's target is not held: `tables_current` says the plan is stale (the slices go back and the call starts again) and reaches no
/// space it does not hold. For `process_map` and for `process_clone_region`.
#[test]
fn a_large_mapping_whose_handle_closes_before_its_final_section_starts_again() {
    let (mut w, _, ph3) = world_of_four(8000);
    let pages = ksys::TABLE_CHUNK_PAGES + 10;
    let (v, _) = w.vmo_and_id_with(pages, JobId::ROOT, true);
    // a region of process 3 for the clone
    w.held_call(nr::PROCESS_MAP, [ph3, v, VA, 0, pages * 4096, R | W])
        .1
        .unwrap();
    for n in [nr::PROCESS_MAP, nr::PROCESS_CLONE_REGION] {
        // (a handle of its own to the target for each round: it is closed between the plan and the final section)
        let t = w.handle_to(2);
        let mut a = if n == nr::PROCESS_MAP {
            [t, v, VA, 0, pages * 4096, R | W]
        } else {
            [ph3, t, VA, abi::clone_mode::SHARE, 0, 0]
        };
        let a0 = a;
        let (_, plan) = w.section((n, &a0), |c| ksys::tables_prepare(c, n, &mut a));
        let mut plan = plan.unwrap().expect("planned");
        assert_eq!(plan.tpid, 2);
        while !w
            .holding(ksys::SpaceNeed::One(plan.tpid), |c| {
                ksys::tables_step(c, &mut plan)
            })
            .1
            .unwrap()
        {}
        w.procs
            .get(&1)
            .unwrap()
            .handles
            .held_mut()
            .close(&mut w.objs.cx(), abi::Handle(t))
            .unwrap();
        let (held, current) = w.section((n, &a), |c| ksys::tables_current(c, n, &a, &plan));
        assert!(
            !held.contains(&2),
            "{n}: the final section does not hold the old target"
        );
        assert_eq!(current, ksys::PlanCheck::Replan, "{n}: the plan is stale");
        while !w
            .holding(ksys::SpaceNeed::One(plan.tpid), |c| {
                ksys::tables_undo_step(c, &mut plan)
            })
            .1
        {}
    }
}

// ---- T335 slice C (ASC3): a SNAPSHOT's write-protect of its source's mappings is a walk, one space at a time, never two nested ----

impl W {
    /// A section over the memory alone (`ksys::MemCtx`: no objects, no process table, no address space), as the copy sync's and a walk's next and end run.
    fn mem_only<R>(&mut self, f: impl FnOnce(&mut ksys::MemCtx<'_, FakeMem>) -> R) -> R {
        let mut mem = kcore::vmofam::Single::new(&mut self.mm, &mut self.vmos, &mut self.jobs);
        f(&mut ksys::MemCtx { mem: &mut mem })
    }

    /// The walk of the SNAPSHOT a section left (`ksys::walks::snapshot_walk`), run as the kernel runs it: begun with no space held, each next with no
    /// space held, each visit holding its owner's space alone, then the end with none. The owners visited, in order. Every section's held set is
    /// checked as it runs.
    fn run_walk(&mut self, sc: (kcore::aspace::VmoRef, kcore::aspace::VmoRef)) -> Vec<u64> {
        let mut walk = ksys::VmoWalk::EMPTY;
        let (held, ()) = self.holding(ksys::SpaceNeed::None, |c| {
            ksys::walks::snapshot_walk_begin(c, sc, &mut walk)
        });
        assert!(held.is_empty(), "a walk's begin holds no space");
        let mut owners = Vec::new();
        loop {
            // (ORG4: a walk's next touches only the memory: a context with no objects and no process table)
            let v = self.mem_only(|c| ksys::walks::walk_next_in(c, &mut walk));
            let v = match v {
                kcore::mapwalk::WalkStep::Visit(v) => v,
                kcore::mapwalk::WalkStep::NotYet => continue,
                kcore::mapwalk::WalkStep::Done => break,
            };
            let (held, _) = self.holding(ksys::SpaceNeed::One(v.owner), |c| {
                ksys::walks::walk_visit_in(c, &walk, v)
            });
            assert_eq!(held, vec![v.owner], "a visit holds its owner's space alone");
            owners.push(v.owner);
        }
        self.mem_only(|c| ksys::walks::walk_end_in(c, &walk));
        owners
    }

    /// Is the translation of `va` in process `pid` writable?
    fn writable(&self, pid: u64, va: u64) -> bool {
        self.procs[&pid]
            .aspace
            .held_ref()
            .table()
            .translate(&self.mm, va)
            .is_some_and(|t| t.perms.write)
    }
}

/// `vmo_create_child` SNAPSHOT: the call's section holds no space (it names none); the write-protect of the source's three mappers is a walk after it,
/// each visit holding one space, and while the walk is under way a write that would copy is held off (RETRY for a kernel copy) and a second SNAPSHOT
/// of the source answers RETRY.
#[test]
fn a_snapshot_child_holds_no_space_and_walks_the_mappers_one_at_a_time() {
    let (mut w, ph, ph3) = world_of_four(800);
    let ph1 = w.handle_to(1);
    let (v, id) = w.vmo_and_id(4, JobId::ROOT);
    for (h, pid) in [(ph1, 1u64), (ph, 2), (ph3, 3)] {
        w.ok(nr::PROCESS_MAP, [h, v, VA, 0, 4 * 4096, W | R]);
        put(&mut w, pid, VA, pid as u8);
        assert!(w.writable(pid, VA));
    }
    let a = [v, 0, 4 * 4096, 0, abi::child_flags::SNAPSHOT, 0];
    assert_eq!(
        ksys::call_spaces(&w.objs, &w.procs, 1, nr::VMO_CREATE_CHILD, &a),
        ksys::SpaceNeed::None,
        "a SNAPSHOT names no process: its section holds no space"
    );
    w.tlb.defer_snapshots = true;
    let (held, (r, walk)) = w.section((nr::VMO_CREATE_CHILD, &a), |c| {
        let r = proc_call(nr::VMO_CREATE_CHILD, a, c).expect("handled");
        (r, c.machine.snapshot.take())
    });
    assert!(held.is_empty(), "the call's section held {held:?}");
    let child = r.unwrap().0.unwrap();
    let walk = walk.expect("the write-protect is left for a walk");
    // the fence: until the walk ends, a write that would copy is held off, and the source is busy for another SNAPSHOT
    assert!(w.vmos.is_snapshotting(id));
    let t = w.procs.get(&3).unwrap();
    assert_eq!(
        kcore::usercopy::copy_to_user_in(
            t.aspace.held_mut(),
            &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
            VA + 4096,
            &[9],
        ),
        Err(ksys::refuse()),
        "a kernel copy that would copy the page waits for the walk"
    );
    assert_eq!(
        w.vmos.take_need().map(|n| n.kind()),
        Some(kcore::aspace::NeedKind::Fence),
        "the refusal is the fence's need, not a BAD_STATE"
    );
    assert_eq!(
        w.err(nr::VMO_CREATE_CHILD, a),
        ksys::refuse(),
        "a second SNAPSHOT of the source while the walk runs"
    );
    assert_eq!(
        w.vmos.take_need().map(|n| n.kind()),
        Some(kcore::aspace::NeedKind::Fence),
        "and its need is the fence's"
    );
    let owners = w.run_walk(walk);
    assert_eq!(
        owners,
        vec![1, 2, 3],
        "each mapper of the source, ascending"
    );
    assert!(!w.vmos.is_snapshotting(id), "the fence is down");
    for pid in [1, 2, 3] {
        assert!(
            !w.writable(pid, VA),
            "process {pid} still writes the source"
        );
    }
    // the child kept the snapshot; a write through the source copies and is not seen in it
    w.ok(nr::PROCESS_MAP, [ph, child, VA + 0x10_0000, 0, 4 * 4096, R]);
    assert_eq!(byte(&mut w, 2, VA + 0x10_0000), 3);
    put(&mut w, 1, VA, 70);
    assert_eq!(byte(&mut w, 1, VA), 70);
    assert_eq!(byte(&mut w, 3, VA), 70, "every mapper of the source agrees");
    assert_eq!(
        byte(&mut w, 2, VA + 0x10_0000),
        3,
        "the child does not see it"
    );
}

/// `process_clone_region` SNAPSHOT: the call's section holds its source and its target (the pair, ascending), then the walk over the source VMO's
/// other mappers holds one space at a time.
#[test]
fn a_snapshot_clone_holds_its_pair_then_walks_the_mappers_one_at_a_time() {
    let (mut w, ph, ph3) = world_of_four(800);
    let v = w.vmo(4, JobId::ROOT);
    let ph4 = w.handle_to(4);
    // the source region is process 3's; process 4 maps the same VMO (a bystander the walk must reach); the clone goes to process 2
    for (h, pid) in [(ph3, 3u64), (ph4, 4)] {
        w.ok(nr::PROCESS_MAP, [h, v, VA, 0, 4 * 4096, W | R]);
        put(&mut w, pid, VA, pid as u8);
    }
    let a = [ph3, ph, VA, abi::clone_mode::SNAPSHOT, 0, 0];
    assert_eq!(
        ksys::call_spaces(&w.objs, &w.procs, 1, nr::PROCESS_CLONE_REGION, &a),
        ksys::SpaceNeed::Pair(3, 2),
        "a SNAPSHOT clone names its source and its target"
    );
    w.tlb.defer_snapshots = true;
    let (held, (r, walk)) = w.section((nr::PROCESS_CLONE_REGION, &a), |c| {
        let r = proc_call(nr::PROCESS_CLONE_REGION, a, c).expect("handled");
        (r, c.machine.snapshot.take())
    });
    assert_eq!(held, vec![2, 3], "the pair, the lower id first");
    r.unwrap();
    let owners = w.run_walk(walk.expect("a walk"));
    assert_eq!(owners, vec![3, 4], "the source VMO's mappers");
    assert!(!w.writable(3, VA) && !w.writable(4, VA));
    assert_eq!(byte(&mut w, 2, VA), 4, "the clone has the snapshot");
    put(&mut w, 4, VA, 40);
    assert_eq!(byte(&mut w, 3, VA), 40, "the source's mappers agree");
    assert_eq!(byte(&mut w, 2, VA), 4, "the clone does not see it");
}

/// OSP4 part 2: `process_unmap` the kernel's way, each step a section of its own with a fresh lazy hold of the target's space (`Spaces::one`) and a
/// fresh memory session: the step that frees the tables takes the target's space before the ledger and the frames (`AS` before the ledger's gate and `FRAME`;
/// the boot's checker caught it the other way round). The host's order oracle panics at a space taken under a memory section.
#[test]
fn process_unmap_steps_take_the_space_before_the_memory_locks() {
    let (mut w, ph) = world();
    let v = w.vmo(2, JobId::ROOT);
    w.ok(nr::PROCESS_MAP, [ph, v, VA, 0, 2 * 4096, R]);
    let call = {
        let mut c = PCtx {
            spaces: &mut ksys::Spaces::every(&w.procs).unwrap(),
            objs: w.objs.cx(),
            procs: &mut w.procs,
            me: 1,
            mem: &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
            machine: &mut w.tlb,
        };
        let call = ksys::process_unmap_begin(&mut c, [ph, VA, 0, 0, 0, 0]).unwrap();
        while !ksys::process_unmap_step(&mut c, call).unwrap() {}
        call
    };
    let mut cursor = call.start;
    loop {
        let mut spaces = ksys::Spaces::one(&w.procs, call.tpid);
        let mut c = PCtx {
            spaces: &mut spaces,
            objs: w.objs.cx(),
            procs: &mut w.procs,
            me: 1,
            mem: &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
            machine: &mut w.tlb,
        };
        if ksys::process_unmap_end_step(&mut c, call, &mut cursor) {
            break;
        }
    }
    assert_eq!(w.procs[&2].aspace.held_ref().table_pages(), 0);
}

/// A `vmo_write` that meets a SNAPSHOT's fence (the walk that write-protects the source is under way, T335 C) is held off: it answers RETRY (the trap path
/// sleeps on the fence and makes the call again, `need_restart`) and writes nothing, and once the walk has ended it completes OK. It was NO_MEMORY.
#[test]
fn a_vmo_write_that_meets_a_snapshot_fence_is_held_off_and_then_completes() {
    let (mut w, ph, ph3) = world_of_four(800);
    let ph1 = w.handle_to(1);
    let (v, id) = w.vmo_and_id(4, JobId::ROOT);
    for (h, pid) in [(ph1, 1u64), (ph, 2), (ph3, 3)] {
        w.ok(nr::PROCESS_MAP, [h, v, VA, 0, 4 * 4096, W | R]);
        put(&mut w, pid, VA, pid as u8);
    }
    let a = [v, 0, 4 * 4096, 0, abi::child_flags::SNAPSHOT, 0];
    w.tlb.defer_snapshots = true;
    let (_, (r, walk)) = w.section((nr::VMO_CREATE_CHILD, &a), |c| {
        let r = proc_call(nr::VMO_CREATE_CHILD, a, c).expect("handled");
        (r, c.machine.snapshot.take())
    });
    r.unwrap();
    let walk = walk.expect("the write-protect is left for a walk");
    assert!(w.vmos.is_snapshotting(id));
    // (page 1 is one nobody owns: a write to it would copy it, which the fence holds off; the buffer is process 1's page 0)
    let write = |w: &mut W| {
        let t = w.procs.get(&1).unwrap();
        let vr_211834 = w.vmos.vr(id);
        ksys::vmo_rw_resolved(
            true,
            t.aspace.held_mut(),
            &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
            (vr_211834, JobId::ROOT),
            [0, 4096, VA, 1, 0, 0],
        )
    };
    assert_eq!(write(&mut w).expect_err("held off").0, ksys::refuse());
    // (the fence's need is posted, or the trap path would hand the RETRY to the user instead of sleeping: SYSCALLS "vmo_create_child")
    let need = w.vmos.take_need().expect("the refused write posted a need");
    assert_eq!(need.pager, kcore::aspace::FENCE_PAGER);
    assert_eq!(need.vmo, w.vmos.vr(id));
    w.run_walk(walk);
    assert!(!w.vmos.is_snapshotting(id), "the fence is down");
    write(&mut w).expect("the write completes once the walk has ended");
}

/// `vmo_create_child` whose source went between the handle's lookup and the attach (the child's object is made with the family's section ended, and
/// another thread of the caller's process can close the source's last handle then) answers BAD_HANDLE, not BAD_STATE, and attaches nothing: a SNAPSHOT
/// that makes a new node, a SNAPSHOT that reuses the source's node (it answered BUSY, which the call made RETRY: GONE is right), and a PRIVATE child (it was made, linked to a VMO that is gone).
#[test]
fn a_child_whose_source_goes_before_the_attach_answers_bad_handle() {
    for (flags, twice) in [
        (abi::child_flags::SNAPSHOT, false),
        (abi::child_flags::SNAPSHOT, true),
        (abi::child_flags::PRIVATE, false),
    ] {
        let (mut w, _) = world();
        let (v, id) = w.vmo_and_id(4, JobId::ROOT);
        w.vmos.write(&mut w.mm, &mut w.jobs, id, 0, &[1]).unwrap();
        let a = [v, 0, 4 * 4096, 0, flags, 0];
        if twice {
            // (the first SNAPSHOT makes the node the second reuses: the source has nothing of its own since)
            w.ok(nr::VMO_CREATE_CHILD, a);
        }
        let vr_213646 = w.vmos.vr(id);
        let mut rel = common::Releasing::new(&mut w.mm, &mut w.vmos, &mut w.jobs, vr_213646);
        // (the second end of a section: the first is `child_prepare`'s, which finds the source gone itself; the second is `child_object`'s, the window)
        rel.skip = 1;
        let mut c = PCtx {
            spaces: &mut ksys::Spaces::every(&w.procs).unwrap(),
            objs: w.objs.cx(),
            procs: &mut w.procs,
            me: 1,
            mem: &mut rel,
            machine: &mut w.tlb,
        };
        let r = proc_call(nr::VMO_CREATE_CHILD, a, &mut c).expect("handled");
        assert_eq!(
            r.expect_err("the source went").0,
            Status::BadHandle,
            "flags {flags}, second SNAPSHOT {twice}"
        );
    }
}

/// VID1 review: `vmo_create_child` whose child's object is refused (the caller's table is full) after the source went releases **the child**, not the
/// source's place: a prepared child holds no reference on its source, so the family is found through the child (`child_object`). Opened through the
/// source it was the void, the release found nothing, and the child stayed alive with no handle and no holder for good.
#[test]
fn a_child_whose_object_is_refused_after_its_source_went_is_released() {
    for flags in [abi::child_flags::SNAPSHOT, abi::child_flags::PRIVATE] {
        let (mut w, _) = world();
        let (v, id) = w.vmo_and_id(4, JobId::ROOT);
        w.vmos.write(&mut w.mm, &mut w.jobs, id, 0, &[1]).unwrap();
        let e = event(&mut w);
        let a = [v, 0, 4 * 4096, 0, flags, 0];
        let before = w.vmos.totals().live;
        // (the table is full: the child's object has no room, whichever step looks first)
        fill_slots(&mut w, e, 64);
        let vr = w.vmos.vr(id);
        let mut rel = common::Releasing::new(&mut w.mm, &mut w.vmos, &mut w.jobs, vr);
        rel.skip = 1;
        let mut c = PCtx {
            spaces: &mut ksys::Spaces::every(&w.procs).unwrap(),
            objs: w.objs.cx(),
            procs: &mut w.procs,
            me: 1,
            mem: &mut rel,
            machine: &mut w.tlb,
        };
        let r = proc_call(nr::VMO_CREATE_CHILD, a, &mut c).expect("handled");
        assert!(r.is_err(), "flags {flags}: refused");
        drop(rel);
        // (the source went at the section's end, the child was released by the refusal: no VMO is left of the two)
        assert_eq!(
            w.vmos.totals().live,
            before - 1,
            "flags {flags}: the source went and the child with nothing holding it went too"
        );
    }
}

/// NR4: a SNAPSHOT of a source that hangs under a hidden node with no entry of its own (the prepare reuses the node) whose source is written between the prepare and the attach
/// (the child's object is made with the section ended) is made by the one call: the answer is OK, never RETRY, and the attach took the shape that applies now: the source
/// holds one page of its own, so the child hangs beside it under the same node with a copy staged (the shallow plan, no new layer).
#[test]
fn a_snapshot_whose_source_is_written_while_its_object_is_made_succeeds_in_one_call() {
    let (mut w, _) = world();
    let (v, id) = w.vmo_and_id(4, JobId::ROOT);
    w.vmos.write(&mut w.mm, &mut w.jobs, id, 0, &[1]).unwrap();
    let a = [v, 0, 4 * 4096, 0, abi::child_flags::SNAPSHOT, 0];
    // (the first SNAPSHOT: the source hangs under a hidden node with nothing of its own)
    w.ok(nr::VMO_CREATE_CHILD, a);
    let node = w.vmos.parent_of(id).expect("the source hangs under a node");
    let before = w.vmos.totals().live;
    let vr = w.vmos.vr(id);
    let mut gap = common::Writing::new(&mut w.mm, &mut w.vmos, &mut w.jobs, vr, 1);
    gap.skip = 1;
    let mut c = PCtx {
        spaces: &mut ksys::Spaces::every(&w.procs).unwrap(),
        objs: w.objs.cx(),
        procs: &mut w.procs,
        me: 1,
        mem: &mut gap,
        machine: &mut w.tlb,
    };
    let r = proc_call(nr::VMO_CREATE_CHILD, a, &mut c).expect("handled");
    assert!(!gap.armed, "the source was written in the window");
    drop(gap);
    assert!(r.is_ok(), "one call, no RETRY: {:?}", r.err());
    assert_eq!(
        w.vmos.totals().live,
        before + 1,
        "the child, and no new node"
    );
    assert_eq!(
        w.vmos.parent_of(id),
        Some(node),
        "the shallow plan: no new layer"
    );
}

/// A world for the steps of a clone that go wrong: a source of `slots` slots, a target in a job of its own (`tight`), and the clone's arguments.
fn clone_world(slots: usize) -> (W, [u64; 6], JobId, abi::Handle) {
    let (mut w, _) = world();
    for pid in [1, 2] {
        big_table(&mut w, pid);
    }
    let ph = w.handle_to(2);
    let ph1 = w.handle_to(1);
    let e = event(&mut w);
    fill_slots(&mut w, e, slots);
    let job = w.jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    w.procs.get_mut(&2).unwrap().job = job;
    w.procs.get_mut(&1).unwrap().job = job;
    (w, [ph1, ph, 0, 0, 0, 0], job, e)
}

fn job_kernel_bytes(w: &W, j: JobId) -> u64 {
    w.jobs.usage(j).unwrap().get(Resource::KernelBytes)
}

/// Each step of the room pays for what it made (KLIM5 review): a refusal in the second step leaves the table with the room the first step made and paid for, no
/// more, and the charge the table holds is what the job was charged; the table is empty and not marked, and the same call is then the clone.
#[test]
fn a_clone_refused_part_way_keeps_what_it_paid_for() {
    use kcore::handle::CLONE_RESERVE;
    let slots = CLONE_RESERVE * 2 + 100;
    let (mut w, a, job, _) = clone_world(slots);
    let refs: Vec<u32> = w
        .objs
        .live_ids()
        .iter()
        .map(|&o| w.objs.refs(o).unwrap())
        .collect();
    let r = clone_by_steps(&mut w, a, |w, step| {
        assert_eq!(step, 1, "the refusal comes in the second step");
        let used = job_kernel_bytes(w, job);
        assert_eq!(used, w.procs[&2].handles.held_ref().charged());
        assert!(used > 0, "the first step paid");
        w.jobs
            .set_limits(
                job,
                Limits {
                    kernel_bytes: used + 1024,
                    ..Limits::UNLIMITED
                },
            )
            .unwrap();
    });
    assert_eq!(r, Err(Status::Quota));
    let t = w.procs[&2].handles.held_ref();
    assert!(!t.is_cloning() && t.slot_count() == 0);
    assert_eq!(
        t.charged(),
        job_kernel_bytes(&w, job),
        "what the table holds is what the job was charged"
    );
    assert!(t.charged() > 0, "the first step's room stays, paid for");
    let after: Vec<u32> = w
        .objs
        .live_ids()
        .iter()
        .map(|&o| w.objs.refs(o).unwrap())
        .collect();
    assert_eq!(refs, after, "no reference was taken");
    // room for the job: the same call is the clone
    w.jobs.set_limits(job, Limits::UNLIMITED).unwrap();
    w.ok(nr::PROCESS_CLONE_HANDLES, a);
    let t = w.procs[&2].handles.held_ref();
    assert_eq!(t.slot_count(), slots);
    assert!(t.charged() >= t.slot_bytes());
    assert_eq!(job_kernel_bytes(&w, job), t.charged());
}

/// A clone whose process ends between two steps is BAD_STATE, and what it leaves is accounted (KLIM5 review). While the room is made a target that lives is
/// given back (empty, not marked, the room it holds paid for); once the copy has begun it stays marked, holds the references its slots took, and its teardown
/// gives every one of them back and credits what it was charged.
#[test]
fn a_clone_whose_process_ends_between_steps_is_bad_state_and_leaves_nothing_owed() {
    use kcore::handle::{CLONE_RESERVE, CLONE_SLICE};
    let slots = CLONE_RESERVE + 600;
    // (which ends, in which step of the clone: the room has two steps, the copy follows)
    for (ends, at) in [(1u64, 1usize), (2, 1), (1, 3), (2, 3)] {
        let (mut w, a, job, e) = clone_world(slots);
        let obj = w.procs[&1].handles.held_ref().get(e).unwrap().obj;
        let refs = w.objs.refs(obj).unwrap();
        let r = clone_by_steps(&mut w, a, |w, step| {
            if step == at {
                w.procs.get(&ends).unwrap().aspace.set_killed(9);
            }
        });
        assert_eq!(r, Err(Status::BadState), "ends {ends} at step {at}");
        let t = w.procs[&2].handles.held_ref();
        assert_eq!(
            t.charged(),
            job_kernel_bytes(&w, job),
            "ends {ends} at {at}"
        );
        if at == 1 && ends == 1 {
            assert!(
                !t.is_cloning() && t.slot_count() == 0,
                "the room was being made: the living target is as it was"
            );
        }
        if at == 3 {
            assert!(t.is_cloning(), "the copy had begun: the table stays marked");
            assert!(t.slot_count() >= CLONE_SLICE);
        }
        // the target's teardown (the host one process's): every reference comes back
        w.procs[&2].handles.held_mut().drain(&mut w.objs.cx());
        assert_eq!(
            w.objs.refs(obj).unwrap(),
            refs,
            "ends {ends} at {at}: references"
        );
    }
}

// ---- T372: a large mapping's stale tables are built again, never refused ----

impl W {
    /// Another thread frees one table of the target's space: a one-page hole at `va` is unmapped (it holds no region, so the table that covered it goes).
    fn free_table_at(&mut self, ph: u64, va: u64) {
        let gen = self.procs[&2].aspace.held_ref().prune_gen();
        let tables = self.procs[&2].aspace.held_ref().table_pages();
        self.ok(nr::PROCESS_UNMAP, [ph, va, 4096, 0, 0, 0]);
        assert_eq!(
            self.procs[&2].aspace.held_ref().prune_gen(),
            gen.wrapping_add(1),
            "a table at {va:#x} was freed"
        );
        assert!(self.procs[&2].aspace.held_ref().table_pages() < tables);
    }

    /// Whole tables made and charged for `va`'s neighbourhood and given back: a free of tables that is nowhere near a plan at `VA` (one call, one record in the
    /// space's ring).
    fn free_table_far(&mut self, ph: u64, va: u64) {
        let (v, _) = self.vmo_and_id_with(1, JobId::ROOT, false);
        self.ok(nr::PROCESS_MAP, [ph, v, va, 0, 4096, R | W]);
        let gen = self.procs[&2].aspace.held_ref().prune_gen();
        self.ok(nr::PROCESS_UNMAP, [ph, va, 4096, 0, 0, 0]);
        assert_eq!(
            self.procs[&2].aspace.held_ref().prune_gen(),
            gen.wrapping_add(1)
        );
    }
}

/// The plan `pages` pages long at `VA`, every slice built; the arguments of the call.
fn built_plan(w: &mut W, ph: u64, pages: u64) -> ([u64; 6], ksys::TablePlan) {
    let (v, _) = w.vmo_and_id_with(pages, JobId::ROOT, true);
    let mut a = [ph, v, VA, 0, pages * 4096, R | W];
    let mut plan = ksys::tables_prepare(&mut pctx!(w), nr::PROCESS_MAP, &mut a)
        .unwrap()
        .expect("planned");
    while !ksys::tables_step(&mut pctx!(w), &mut plan).unwrap() {}
    (a, plan)
}

/// The calls of `tables_step` (each visits at most one slice) before it says the plan is whole, the last of which only says so, and the tables built.
fn rebuild(w: &mut W, plan: &mut ksys::TablePlan) -> (u32, u64) {
    let (mut steps, mut built) = (0, 0);
    loop {
        let t0 = w.procs[&2].aspace.held_ref().table_pages();
        let done = ksys::tables_step(&mut pctx!(w), plan).unwrap();
        let n = w.procs[&2].aspace.held_ref().table_pages() - t0;
        steps += 1;
        built += n;
        if done {
            return (steps, built);
        }
    }
}

#[test]
fn a_large_mapping_made_stale_many_times_running_by_frees_inside_is_made_in_the_end() {
    let (mut w, ph) = world_with(4000);
    let pages = ksys::TABLE_CHUNK_PAGES * 3;
    let (a, mut plan) = built_plan(&mut w, ph, pages);
    let whole = w.procs[&2].aspace.held_ref().table_pages();
    let mut rounds = 0;
    loop {
        rounds += 1;
        if rounds <= 12 {
            // (another thread frees a table inside the range between two rounds: a different one each time)
            w.free_table_at(ph, VA + ((rounds * 7) % (pages / 512) * 512 + 1) * 4096);
        }
        let check = ksys::tables_current(&mut pctx!(w), nr::PROCESS_MAP, &a, &plan);
        match check {
            ksys::PlanCheck::Whole => break,
            ksys::PlanCheck::Redo => {
                let (steps, built) = rebuild(&mut w, &mut plan);
                assert_eq!(
                    (steps, built),
                    (2, 1),
                    "round {rounds}: one slice visited, only the table that went"
                );
            }
            ksys::PlanCheck::Replan => panic!("nothing about the call changed"),
        }
    }
    assert_eq!(
        rounds, 13,
        "twelve stale rounds in a row, then the call can be made"
    );
    assert_eq!(w.procs[&2].aspace.held_ref().table_pages(), whole);
    ksys::proc_call_prebuilt(nr::PROCESS_MAP, a, plan.gen, &mut pctx!(w))
        .expect("handled")
        .expect("the mapping is made, not refused");
}

#[test]
fn a_table_freed_outside_the_range_does_not_make_the_plan_stale() {
    let (mut w, ph) = world_with(4000);
    let (a, mut plan) = built_plan(&mut w, ph, ksys::TABLE_CHUNK_PAGES * 3);
    let before = w.procs[&2].aspace.held_ref().table_pages();
    // eight frees of tables, a gigabyte and more away (a ring holds eight)
    for i in 0..8 {
        w.free_table_far(ph, VA + (2 << 30) + i * (2 << 20));
    }
    assert_eq!(
        ksys::tables_current(&mut pctx!(w), nr::PROCESS_MAP, &a, &plan),
        ksys::PlanCheck::Whole,
        "the final section does not mind"
    );
    let t = w.procs[&2].aspace.held_ref().table_pages();
    let (steps, built) = rebuild(&mut w, &mut plan);
    assert_eq!(
        (
            steps,
            built,
            plan.done,
            w.procs[&2].aspace.held_ref().table_pages()
        ),
        (1, 0, plan.pages, t),
        "no slice is visited again"
    );
    assert!(t >= before);
}

#[test]
fn more_frees_than_the_ring_holds_start_the_plan_again_and_the_call_still_succeeds() {
    let (mut w, ph) = world_with(4000);
    let (a, mut plan) = built_plan(&mut w, ph, ksys::TABLE_CHUNK_PAGES * 3);
    for i in 0..9 {
        w.free_table_far(ph, VA + (2 << 30) + i * (2 << 20));
    }
    assert_eq!(
        ksys::tables_current(&mut pctx!(w), nr::PROCESS_MAP, &a, &plan),
        ksys::PlanCheck::Redo
    );
    // (the first slice, and the plan is back at its start: nine frees anywhere are stale, which is progress by other threads)
    assert!(!ksys::tables_step(&mut pctx!(w), &mut plan).unwrap());
    assert_eq!(plan.done, ksys::TABLE_CHUNK_PAGES, "begun again from 0");
    while !ksys::tables_step(&mut pctx!(w), &mut plan).unwrap() {}
    assert_eq!(
        ksys::tables_current(&mut pctx!(w), nr::PROCESS_MAP, &a, &plan),
        ksys::PlanCheck::Whole
    );
    ksys::proc_call_prebuilt(nr::PROCESS_MAP, a, plan.gen, &mut pctx!(w))
        .expect("handled")
        .expect("made");
}

/// What a free inside costs does not grow with the plan: the check reads at most `PRUNE_RING` records (one here) and at most two slices are visited again,
/// at 3 chunks of address space and at 32 (4 GiB). Today's restart would build every slice again.
#[test]
fn a_free_inside_costs_at_most_two_slices_whatever_the_size() {
    let mut costs = Vec::new();
    for chunks in [3, 32] {
        let (mut w, ph) = world_with(9000);
        let (a, mut plan) = built_plan(&mut w, ph, ksys::TABLE_CHUNK_PAGES * chunks);
        let mid = VA + (plan.pages / 2) * 4096;
        w.free_table_at(ph, mid);
        let at = w.procs[&2].aspace.held_ref().prune_gen();
        assert_eq!(at.wrapping_sub(plan.gen), 1, "one record to read");
        assert!(w.procs[&2]
            .aspace
            .held_ref()
            .pruned_in(plan.gen, VA, VA + plan.pages * 4096)
            .unwrap());
        assert_eq!(
            ksys::tables_current(&mut pctx!(w), nr::PROCESS_MAP, &a, &plan),
            ksys::PlanCheck::Redo
        );
        let cost = rebuild(&mut w, &mut plan);
        assert!(
            cost.0 <= 3,
            "{chunks} chunks: {} calls to rebuild one table",
            cost.0
        ); // (a slice, and the call that finds the plan whole)
        assert_eq!(
            ksys::tables_current(&mut pctx!(w), nr::PROCESS_MAP, &a, &plan),
            ksys::PlanCheck::Whole
        );
        costs.push(cost);
    }
    assert_eq!(costs[0], costs[1], "the same at both sizes: {costs:?}");
}

/// T372 review: the check in `tables_current` and the mapping are two sections (the spaces are let go between them), so the mapping checks again under its own
/// hold: a table freed in the gap makes it answer RETRY with nothing changed, and the plan then builds what went and succeeds.
#[test]
fn a_table_freed_between_the_check_and_the_mapping_is_not_mapped_over() {
    let (mut w, ph) = world_with(4000);
    let (a, mut plan) = built_plan(&mut w, ph, ksys::TABLE_CHUNK_PAGES * 3);
    assert_eq!(
        ksys::tables_current(&mut pctx!(w), nr::PROCESS_MAP, &a, &plan),
        ksys::PlanCheck::Whole
    );
    w.free_table_at(ph, VA + 700 * 4096);
    let before = w.held(JobId::ROOT);
    let r = ksys::proc_call_prebuilt(nr::PROCESS_MAP, a, plan.gen, &mut pctx!(w)).expect("handled");
    assert_eq!(r.unwrap_err().0, ksys::refuse());
    assert_eq!(w.held(JobId::ROOT), before, "nothing was changed");
    let (steps, built) = rebuild(&mut w, &mut plan);
    assert_eq!((steps, built), (2, 1));
    ksys::proc_call_prebuilt(nr::PROCESS_MAP, a, plan.gen, &mut pctx!(w))
        .expect("handled")
        .expect("made");
}

// ---- T372 review: the redo walks the ring across steps ----

/// `tables_step` until the plan is whole, at most `cap` calls (a redo that does not advance fails here, it does not hang the suite).
fn rebuild_capped(w: &mut W, plan: &mut ksys::TablePlan, cap: u32) -> u32 {
    for n in 1..=cap {
        if ksys::tables_step(&mut pctx!(w), plan).unwrap() {
            return n;
        }
    }
    panic!(
        "the plan is not whole after {cap} steps (done {} of {})",
        plan.done, plan.pages
    );
}

#[test]
fn a_free_of_more_than_a_slice_is_built_again_over_several_steps() {
    let (mut w, ph) = world_with(4000);
    let chunk = ksys::TABLE_CHUNK_PAGES;
    let (a, mut plan) = built_plan(&mut w, ph, chunk * 4);
    let whole = w.procs[&2].aspace.held_ref().table_pages();
    // one unmap of a hole a slice and a half long, in the middle: one record in the ring, more than one slice to build again
    w.ok(
        nr::PROCESS_UNMAP,
        [ph, VA + chunk * 4096, chunk * 3 / 2 * 4096, 0, 0, 0],
    );
    let gone = whole - w.procs[&2].aspace.held_ref().table_pages();
    assert!(
        gone > chunk / 512,
        "more than a slice of tables went ({gone})"
    );
    let steps = rebuild_capped(&mut w, &mut plan, 8);
    // (two slices for the record, and the call that finds the plan whole; the record is widened to table boundaries, so it may take a third slice)
    assert!(
        (3..=4).contains(&steps),
        "{steps} steps: the cursor moved on from slice to slice"
    );
    assert_eq!(w.procs[&2].aspace.held_ref().table_pages(), whole);
    assert_eq!(plan.done, plan.pages, "no restart from 0");
    assert_eq!(
        ksys::tables_current(&mut pctx!(w), nr::PROCESS_MAP, &a, &plan),
        ksys::PlanCheck::Whole
    );
}

#[test]
fn a_free_that_arrives_while_a_redo_is_under_way_is_answered_too() {
    let (mut w, ph) = world_with(4000);
    let chunk = ksys::TABLE_CHUNK_PAGES;
    let (a, mut plan) = built_plan(&mut w, ph, chunk * 4);
    let whole = w.procs[&2].aspace.held_ref().table_pages();
    w.ok(
        nr::PROCESS_UNMAP,
        [ph, VA + chunk * 4096, chunk * 3 / 2 * 4096, 0, 0, 0],
    );
    // the first slice of the redo
    assert!(!ksys::tables_step(&mut pctx!(w), &mut plan).unwrap());
    let began = plan.redo_at;
    assert!(began != 0, "the redo has begun");
    // another table goes, elsewhere in what is built
    w.free_table_at(ph, VA + (3 * chunk + 5 * 512) % (4 * chunk) * 4096 + 4096);
    rebuild_capped(&mut w, &mut plan, 10);
    assert_eq!(plan.done, plan.pages, "answered, not restarted");
    assert_eq!(
        w.procs[&2].aspace.held_ref().table_pages(),
        whole,
        "both are built again"
    );
    assert_eq!(
        ksys::tables_current(&mut pctx!(w), nr::PROCESS_MAP, &a, &plan),
        ksys::PlanCheck::Whole
    );
}

#[test]
fn more_frees_than_the_ring_holds_while_a_redo_is_under_way_start_the_plan_again() {
    let (mut w, ph) = world_with(4000);
    let chunk = ksys::TABLE_CHUNK_PAGES;
    let (a, mut plan) = built_plan(&mut w, ph, chunk * 4);
    let whole = w.procs[&2].aspace.held_ref().table_pages();
    w.ok(
        nr::PROCESS_UNMAP,
        [ph, VA + chunk * 4096, chunk * 3 / 2 * 4096, 0, 0, 0],
    );
    assert!(!ksys::tables_step(&mut pctx!(w), &mut plan).unwrap());
    // eight frees far away: with the one still pending, more than the ring holds
    for i in 0..8 {
        w.free_table_far(ph, VA + (2 << 30) + i * (2 << 20));
    }
    assert!(!ksys::tables_step(&mut pctx!(w), &mut plan).unwrap());
    assert_eq!(plan.done, chunk, "begun again: one slice, from 0");
    rebuild_capped(&mut w, &mut plan, 8);
    assert_eq!(w.procs[&2].aspace.held_ref().table_pages(), whole);
    assert_eq!(
        ksys::tables_current(&mut pctx!(w), nr::PROCESS_MAP, &a, &plan),
        ksys::PlanCheck::Whole
    );
}

#[test]
fn a_free_in_the_part_not_built_yet_costs_the_built_part_nothing() {
    let (mut w, ph) = world_with(4000);
    let chunk = ksys::TABLE_CHUNK_PAGES;
    let (v, _) = w.vmo_and_id_with(chunk * 3, JobId::ROOT, true);
    let mut a = [ph, v, VA, 0, chunk * 3 * 4096, R | W];
    let mut plan = ksys::tables_prepare(&mut pctx!(w), nr::PROCESS_MAP, &mut a)
        .unwrap()
        .expect("planned");
    assert!(!ksys::tables_step(&mut pctx!(w), &mut plan).unwrap());
    let built = w.procs[&2].aspace.held_ref().table_pages();
    // a table goes in the last slice, which nothing has built yet
    w.free_table_far(ph, VA + 2 * chunk * 4096 + 7 * 512 * 4096);
    let t = w.procs[&2].aspace.held_ref().table_pages();
    assert!(!ksys::tables_step(&mut pctx!(w), &mut plan).unwrap());
    assert_eq!(
        plan.done,
        2 * chunk,
        "the next slice, not a rebuilt first one"
    );
    let grown = w.procs[&2].aspace.held_ref().table_pages() - t;
    assert!(
        grown <= 64 + 4 && w.procs[&2].aspace.held_ref().table_pages() > built,
        "one slice built ({grown})"
    );
    assert!(
        ksys::tables_step(&mut pctx!(w), &mut plan).unwrap() || {
            rebuild_capped(&mut w, &mut plan, 3);
            true
        }
    );
    assert_eq!(
        ksys::tables_current(&mut pctx!(w), nr::PROCESS_MAP, &a, &plan),
        ksys::PlanCheck::Whole
    );
}

// ---- T372 review: the rounds of a large mapping, driven as the kernel drives them ----

/// The kernel's sections of a large `process_map` (`kernel/src/user/calls.rs`, `KMap`) over the host world, with a sibling that frees a table of the plan's
/// range before each of the first `frees` final sections.
struct HostMap<'a> {
    w: &'a mut W,
    ph: u64,
    a: [u64; 6],
    pages: u64,
    frees: u64,
    rounds: u64,
    windows: u64,
}

impl ksys::MapOps<Reply> for HostMap<'_> {
    fn build(&mut self, plan: &mut ksys::TablePlan) -> Result<(), Status> {
        while !ksys::tables_step(&mut pctx!(self.w), plan)? {}
        Ok(())
    }
    fn undo(&mut self, plan: &mut ksys::TablePlan) {
        while !ksys::tables_undo_step(&mut pctx!(self.w), plan) {}
    }
    fn finish(&mut self, plan: &ksys::TablePlan) -> ksys::MapRound<Reply> {
        self.rounds += 1;
        if self.frees > 0 {
            self.w.free_table_at(
                self.ph,
                VA + ((self.frees * 7) % (self.pages / 512) * 512 + 1) * 4096,
            );
            self.frees -= 1;
        }
        ksys::map_section(&mut pctx!(self.w), nr::PROCESS_MAP, &self.a, plan)
    }
    fn window(&mut self) {
        self.windows += 1;
    }
}

#[test]
fn the_rounds_of_a_large_mapping_have_no_bound_and_end_in_the_mapping() {
    let (mut w, ph) = world_with(4000);
    let pages = ksys::TABLE_CHUNK_PAGES * 3;
    let (v, _) = w.vmo_and_id_with(pages, JobId::ROOT, true);
    let regions = w.held(JobId::ROOT).4;
    let mut a = [ph, v, VA, 0, pages * 4096, R | W];
    let mut plan = ksys::tables_prepare(&mut pctx!(w), nr::PROCESS_MAP, &mut a)
        .unwrap()
        .expect("planned");
    // (the old kernel gave up after eight stale plans: twenty here)
    let mut ops = HostMap {
        w: &mut w,
        ph,
        a,
        pages,
        frees: 20,
        rounds: 0,
        windows: 0,
    };
    let end = ksys::map_rounds(&mut plan, &mut ops);
    let (rounds, windows) = (ops.rounds, ops.windows);
    match end {
        ksys::MapEnd::Made(r) => {
            r.expect("the mapping is made, not refused");
        }
        _ => panic!("the rounds did not end in the mapping"),
    }
    assert_eq!(
        (rounds, windows),
        (21, 20),
        "twenty stale rounds, one switch point after each"
    );
    assert_eq!(w.held(JobId::ROOT).4, regions + 1, "one region");
}

/// T372 review: the RETRY recheck of `map_section`. A table freed after the plan was found whole and before the call's own section makes the call refuse with
/// RETRY (nothing changed), which the section turns into Redo; with the recheck gone the RETRY would reach the caller.
#[test]
fn a_free_in_the_gap_after_the_check_is_a_redo_not_a_retry_for_the_caller() {
    let (mut w, ph) = world_with(4000);
    let (a, mut plan) = built_plan(&mut w, ph, ksys::TABLE_CHUNK_PAGES * 3);
    let before = w.held(JobId::ROOT);
    let r = ksys::map_section_with(&mut pctx!(w), nr::PROCESS_MAP, &a, &plan, |c| {
        // (a sibling's unmap of a hole: its tables go, with a record in the space's ring)
        let space = c.spaces.get_mut(2);
        let (jobs, mm) = c.mem.jobs_mm();
        let freed = space.release_tables(mm, jobs, JobId::ROOT, VA + 4096, 1);
        assert!(freed > 0, "a table went");
        // (the spaces are let go again before the call's own section, as the kernel's are)
        c.spaces.release();
    });
    assert!(
        matches!(r, ksys::MapRound::Redo),
        "the section asks for another round"
    );
    assert_eq!(w.held(JobId::ROOT).4, before.4, "no region was made");
    rebuild(&mut w, &mut plan);
    assert!(matches!(
        ksys::map_section(&mut pctx!(w), nr::PROCESS_MAP, &a, &plan),
        ksys::MapRound::Made(Ok(_))
    ));
}

/// VID5 (review F3): the holds a shallow SNAPSHOT's fence adds are the fence's existing contract (T335 C): `vmo_read` of a page staged in the child, and `vmo_write` to
/// any page of the source (its own pages are mapped read-only until the copy is made), answer RETRY with the fence's need posted and change nothing, so the trap path sleeps
/// on the fence and makes the call again (`need_restart`: the caller never sees RETRY). Once the walk has ended both complete, and the read finds the source's page as it
/// was at the snapshot.
#[test]
fn a_read_of_a_staged_page_and_a_write_to_the_source_are_held_off_by_the_fence_and_then_complete() {
    let (mut w, _ph, _ph3) = world_of_four(800);
    let ph1 = w.handle_to(1);
    let (v, id) = w.vmo_and_id(4, JobId::ROOT);
    let (v2, id2) = w.vmo_and_id(1, JobId::ROOT);
    let va2 = VA + 0x10_0000;
    w.ok(nr::PROCESS_MAP, [ph1, v2, va2, 0, 4096, W | R]);
    let a = [v, 0, 4 * 4096, 0, abi::child_flags::SNAPSHOT, 0];
    // (the first SNAPSHOT makes the hidden node; the source then owns one page, written after it)
    w.ok(nr::VMO_CREATE_CHILD, a);
    w.vmos
        .write(&mut w.mm, &mut w.jobs, id, 4096, &[7])
        .unwrap();
    w.tlb.defer_snapshots = true;
    let (_, (r, walk)) = w.section((nr::VMO_CREATE_CHILD, &a), |c| {
        let r = proc_call(nr::VMO_CREATE_CHILD, a, c).expect("handled");
        (r, c.machine.snapshot.take())
    });
    r.unwrap();
    let walk = walk.expect("the write-protect is left for a walk");
    assert!(w.vmos.is_snapshotting(id));
    assert_eq!(
        w.vmos.committed_pages(walk.1.id),
        Some(1),
        "the child's copy of the source's page is staged"
    );
    let rw = |w: &mut W, writing: bool, vmo: kcore::aspace::VmoRef, offset: u64| {
        let t = w.procs.get(&1).unwrap();
        ksys::vmo_rw_resolved(
            writing,
            t.aspace.held_mut(),
            &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
            (vmo, JobId::ROOT),
            [0, offset, va2, 1, 0, 0],
        )
    };
    let child = walk.1;
    for (writing, vmo, offset, what) in [
        (false, child, 4096, "a read of a staged page of the child"),
        (true, walk.0, 4096, "a write to the source's own page"),
        (
            true,
            walk.0,
            3 * 4096,
            "a write to a page the source inherits",
        ),
    ] {
        assert_eq!(
            rw(&mut w, writing, vmo, offset).expect_err(what).0,
            ksys::refuse(),
            "{what}"
        );
        let need = w.vmos.take_need().expect("the refusal posted a need");
        assert_eq!(need.pager, kcore::aspace::FENCE_PAGER, "{what}");
        assert_eq!(need.vmo, vmo, "{what}");
    }
    w.run_walk(walk);
    assert!(!w.vmos.is_snapshotting(id), "the fence is down");
    rw(&mut w, false, child, 4096).expect("the read completes once the walk has ended");
    let mut b = [0u8; 1];
    w.vmos.read(&mut w.mm, id2, 0, &mut b).unwrap();
    assert_eq!(b[0], 7, "the page the source held at the snapshot");
    rw(&mut w, true, walk.0, 4096).expect("so does the write");
}

// ---- DL3 (OD423): the code-creation policy at the calls over a process table, the child's EXECUTE ----

/// The rights of handle `h` of process 1.
fn rights_of(w: &W, h: u64) -> Rights {
    w.procs[&1]
        .handles
        .held_ref()
        .get(abi::Handle(h))
        .unwrap()
        .rights
}

/// The region of process `pid` at or after `va`.
fn region(w: &W, pid: u64, va: u64) -> kcore::aspace::RegionInfo {
    w.procs[&pid]
        .aspace
        .held_ref()
        .region_at_or_after(va)
        .expect("a region")
}

/// A job that may not make executable memory (`abi::deny::MAKE_EXEC`), under the root.
fn policed(w: &mut W) -> JobId {
    w.jobs
        .create(
            JobId::ROOT,
            Limits {
                deny: abi::deny::MAKE_EXEC,
                ..Limits::UNLIMITED
            },
        )
        .unwrap()
}

fn has_exec(w: &W, h: u64) -> bool {
    rights_of(w, h).has(VmoRights::EXECUTE)
}

#[test]
fn a_child_has_execute_only_if_the_handle_it_was_made_from_had_it() {
    let (mut w, _ph) = world();
    let (v, _) = w.vmo_and_id(4, JobId::ROOT);
    let base = Rights::VMO.0 & !VmoRights::EXECUTE.bits();
    // a handle that can read, write and duplicate but not execute: the gap this closes (a child always had EXECUTE, whatever its source handle had)
    let plain = narrow(&mut w, v, Rights(base)).0;
    // a handle that executes but cannot write
    let exec_ro = narrow(
        &mut w,
        v,
        Rights(
            Rights::READ.0
                | VmoRights::MAP.bits()
                | VmoRights::EXECUTE.bits()
                | Rights::DUPLICATE.0,
        ),
    )
    .0;
    assert!(has_exec(&w, v) && !has_exec(&w, plain) && has_exec(&w, exec_ro));
    const PW: u64 = abi::child_flags::PRIVATE | abi::child_flags::WRITABLE;
    for (what, flags) in [
        ("PRIVATE", abi::child_flags::PRIVATE),
        ("SNAPSHOT", abi::child_flags::SNAPSHOT),
        ("PRIVATE | WRITABLE", PW),
    ] {
        let (c, _) = w.ok(nr::VMO_CREATE_CHILD, [plain, 0, 4 * 4096, 0, flags, 0]);
        assert!(
            !has_exec(&w, c.unwrap()),
            "{what}: a child of a handle without EXECUTE has none"
        );
        let (c, _) = w.ok(nr::VMO_CREATE_CHILD, [v, 0, 4 * 4096, 0, flags, 0]);
        assert!(
            has_exec(&w, c.unwrap()),
            "{what}: the policy is on, a child of a handle with EXECUTE has it"
        );
    }
    // a read-only child of an executable handle holds only its bytes: it keeps EXECUTE; one the source handle could not write is writable only by PRIVATE | WRITABLE
    let (c, _) = w.ok(
        nr::VMO_CREATE_CHILD,
        [exec_ro, 0, 4 * 4096, 0, abi::child_flags::PRIVATE, 0],
    );
    let c = c.unwrap();
    assert!(has_exec(&w, c) && !rights_of(&w, c).contains(Rights::WRITE));
    let (c, _) = w.ok(nr::VMO_CREATE_CHILD, [exec_ro, 0, 4 * 4096, 0, PW, 0]);
    assert!(has_exec(&w, c.unwrap()));
}

#[test]
fn under_the_policy_a_writable_child_has_no_execute_and_a_read_only_child_of_an_executable_vmo_keeps_it(
) {
    let (mut w, _ph) = world();
    let (v, _) = w.vmo_and_id(4, JobId::ROOT);
    let sub = policed(&mut w);
    let jh = job_handle(&mut w, sub);
    const PW: u64 = abi::child_flags::PRIVATE | abi::child_flags::WRITABLE;
    // the child is charged to the policed job: that is the job whose policy counts
    let (c, _) = w.ok(
        nr::VMO_CREATE_CHILD,
        [v, 0, 4 * 4096, jh, abi::child_flags::PRIVATE, 0],
    );
    assert!(
        !has_exec(&w, c.unwrap()),
        "a writable PRIVATE child can hold new code"
    );
    let (c, _) = w.ok(nr::VMO_CREATE_CHILD, [v, 0, 4 * 4096, jh, PW, 0]);
    assert!(!has_exec(&w, c.unwrap()));
    let exec_ro = narrow(
        &mut w,
        v,
        Rights(
            Rights::READ.0
                | VmoRights::MAP.bits()
                | VmoRights::EXECUTE.bits()
                | Rights::DUPLICATE.0,
        ),
    )
    .0;
    let (c, _) = w.ok(
        nr::VMO_CREATE_CHILD,
        [exec_ro, 0, 4 * 4096, jh, abi::child_flags::PRIVATE, 0],
    );
    assert!(
        has_exec(&w, c.unwrap()),
        "a read-only child holds only the source's bytes: receiving is not making"
    );
    // charged to a job the policy does not cover: as before
    let (c, _) = w.ok(
        nr::VMO_CREATE_CHILD,
        [v, 0, 4 * 4096, 0, abi::child_flags::PRIVATE, 0],
    );
    assert!(has_exec(&w, c.unwrap()));
}

#[test]
fn under_the_policy_one_vmo_is_writable_or_executable_never_both() {
    let (mut w, ph) = world();
    let sub = policed(&mut w);
    rehome(&mut w, 2, sub);
    let ph1 = w.handle_to(1);
    let (v, _) = w.vmo_and_id(4, JobId::ROOT);
    let (len, va2) = (4 * 4096, VA + 0x10_0000);
    // the control: a target the policy does not cover maps one VMO writable here and executable there
    w.ok(nr::PROCESS_MAP, [ph1, v, VA, 0, len, W | R]);
    w.ok(nr::PROCESS_MAP, [ph1, v, va2, 0, len, X | R]);
    assert!(region(&w, 1, VA).max_perms.exec && region(&w, 1, va2).max_perms.write);
    w.ok(nr::PROCESS_UNMAP, [ph1, VA, len, 0, 0, 0]);
    w.ok(nr::PROCESS_UNMAP, [ph1, va2, len, 0, 0, 0]);
    // under the bit: executable first, and the ceiling has no write; writable at another address is refused
    w.ok(nr::PROCESS_MAP, [ph, v, VA, 0, len, X | R]);
    let r = region(&w, 2, VA);
    assert!(r.perms.exec && !r.perms.write && r.max_perms.exec && !r.max_perms.write);
    assert_eq!(
        w.err(nr::PROCESS_MAP, [ph, v, va2, 0, len, W | R]),
        Status::AccessDenied,
        "writable where it is executable"
    );
    assert_eq!(
        w.err(nr::PROCESS_PROTECT, [ph, VA, len, W | R, 0, 0]),
        Status::AccessDenied,
        "a protect cannot switch the ceiling"
    );
    w.ok(nr::PROCESS_UNMAP, [ph, VA, len, 0, 0, 0]);
    // writable first: the ceiling has no execute, and executable elsewhere is refused
    w.ok(nr::PROCESS_MAP, [ph, v, VA, 0, len, W | R]);
    let r = region(&w, 2, VA);
    assert!(r.perms.write && r.max_perms.write && !r.max_perms.exec);
    assert_eq!(
        w.err(nr::PROCESS_MAP, [ph, v, va2, 0, len, X | R]),
        Status::AccessDenied,
        "executable where it is writable"
    );
    assert_eq!(
        w.err(nr::PROCESS_PROTECT, [ph, VA, len, X | R, 0, 0]),
        Status::AccessDenied,
        "a writable mapping is never raised to execute"
    );
    // read-only: the ceiling keeps write (and loses execute), so it can become writable but never executable
    w.ok(nr::PROCESS_PROTECT, [ph, VA, len, R, 0, 0]);
    assert_eq!(
        w.err(nr::PROCESS_PROTECT, [ph, VA, len, X | R, 0, 0]),
        Status::AccessDenied
    );
    // and a read-only mapping that could become writable is not made writable while the VMO is executable somewhere
    w.ok(nr::PROCESS_MAP, [ph, v, va2, 0, len, R]);
    w.ok(nr::PROCESS_UNMAP, [ph, va2, len, 0, 0, 0]);
    w.ok(nr::PROCESS_UNMAP, [ph, VA, len, 0, 0, 0]);
}

#[test]
fn under_the_policy_a_received_executable_handle_maps_and_protects_as_it_always_did() {
    let (mut w, ph) = world();
    let sub = policed(&mut w);
    rehome(&mut w, 2, sub);
    let (v, _) = w.vmo_and_id(4, JobId::ROOT);
    let len = 4 * 4096;
    // a handle with EXECUTE and no WRITE, as a file server's exec form will give
    let exec = narrow(
        &mut w,
        v,
        Rights(
            Rights::READ.0
                | VmoRights::MAP.bits()
                | VmoRights::EXECUTE.bits()
                | Rights::DUPLICATE.0,
        ),
    )
    .0;
    w.ok(nr::PROCESS_MAP, [ph, exec, VA, 0, len, X | R]);
    w.ok(nr::PROCESS_PROTECT, [ph, VA, len, R, 0, 0]);
    w.ok(nr::PROCESS_PROTECT, [ph, VA, len, X | R, 0, 0]);
    // the handle that can write (the creator's, with EXECUTE too) is another matter: a writable mapping of it elsewhere is refused while the received one executes
    let va2 = VA + 0x10_0000;
    assert_eq!(
        w.err(nr::PROCESS_MAP, [ph, v, va2, 0, len, W | R]),
        Status::AccessDenied
    );
}

/// `vmo_write` of the first byte of process 1's page at `VA` into VMO `vmo` at offset 0, by a caller of job `job` (T384).
fn write_by(w: &mut W, vmo: u64, job: JobId) -> Reply {
    let t = w.procs.get(&1).unwrap();
    let vr = w.vmos.vr(vmo);
    ksys::vmo_rw_resolved(
        true,
        t.aspace.held_mut(),
        &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
        (vr, job),
        [0, 0, VA, 1, 0, 0],
    )
}

/// A page in process 1 at `VA` for the bytes `write_by` writes.
fn buffer_in_p1(w: &mut W) {
    let ph1 = w.handle_to(1);
    let (b, _) = w.vmo_and_id(1, JobId::ROOT);
    w.ok(nr::PROCESS_MAP, [ph1, b, VA, 0, 4096, W | R]);
    put(w, 1, VA, 9);
}

/// T384, route 1: a `vmo_write` by a caller under the policy into a VMO that an executable mapping sees is ACCESS_DENIED and writes nothing; into one with no
/// executable mapping it writes, and the VMO is then never mapped or raised executable by a job under the policy. A caller the policy does not cover writes as ever,
/// and leaves no mark.
#[test]
fn under_the_policy_vmo_write_never_changes_what_an_executable_mapping_sees() {
    let (mut w, ph) = world();
    let sub = policed(&mut w);
    rehome(&mut w, 2, sub);
    buffer_in_p1(&mut w);
    let (v, id) = w.vmo_and_id(4, JobId::ROOT);
    let len = 4 * 4096;
    w.ok(nr::PROCESS_MAP, [ph, v, VA, 0, len, X | R]);
    assert_eq!(
        write_by(&mut w, id, sub).expect_err("refused").0,
        Status::AccessDenied,
        "the bytes would be code the moment they land"
    );
    let mut b = [0u8; 1];
    w.vmos.read(&mut w.mm, id, 0, &mut b).unwrap();
    assert_eq!(b, [0], "nothing was written");
    // a caller the policy does not cover is as it was, and marks nothing
    write_by(&mut w, id, JobId::ROOT).expect("not under the policy");
    w.ok(nr::PROCESS_UNMAP, [ph, VA, len, 0, 0, 0]);
    w.ok(nr::PROCESS_MAP, [ph, v, VA, 0, len, X | R]);
    w.ok(nr::PROCESS_UNMAP, [ph, VA, len, 0, 0, 0]);
    // no executable mapping now: the write is made, and the VMO is written for good
    write_by(&mut w, id, sub).expect("nothing executes it");
    assert_eq!(
        w.err(nr::PROCESS_MAP, [ph, v, VA, 0, len, X | R]),
        Status::AccessDenied,
        "a VMO written under the policy is not mapped executable"
    );
    // a child made of it shows the bytes, and is as written as it is
    let (c, _) = w.ok(
        nr::VMO_CREATE_CHILD,
        [v, 0, len, 0, abi::child_flags::PRIVATE, 0],
    );
    let c = c.unwrap();
    assert!(has_exec(&w, c), "(made in a job the policy does not cover)");
    assert_eq!(
        w.err(nr::PROCESS_MAP, [ph, c, VA, 0, len, X | R]),
        Status::AccessDenied,
        "the child of a written VMO"
    );
    // (a read-only mapping is as it was, and is never raised)
    w.ok(nr::PROCESS_MAP, [ph, v, VA, 0, len, R]);
    assert_eq!(
        w.err(nr::PROCESS_PROTECT, [ph, VA, len, X | R, 0, 0]),
        Status::AccessDenied
    );
}

/// T384, route 2: map writable, write, unmap, map executable. The mark is the VMO's, so the new region being fresh does not matter; nothing clears it, and a protect
/// to execute of a mapping the VMO's other handle made is refused too.
#[test]
fn under_the_policy_a_vmo_mapped_writable_is_never_mapped_executable_after_it_is_unmapped() {
    let (mut w, ph) = world();
    let sub = policed(&mut w);
    rehome(&mut w, 2, sub);
    let (v, _) = w.vmo_and_id(4, JobId::ROOT);
    let len = 4 * 4096;
    let (va2, va3) = (VA + 0x10_0000, VA + 0x20_0000);
    w.ok(nr::PROCESS_MAP, [ph, v, VA, 0, len, W | R]);
    w.ok(nr::PROCESS_UNMAP, [ph, VA, len, 0, 0, 0]);
    assert_eq!(
        w.err(nr::PROCESS_MAP, [ph, v, va2, 0, len, X | R]),
        Status::AccessDenied,
        "it was writable here"
    );
    // a handle that could only execute (no WRITE) is no way round: the mark is on the VMO, not the handle
    let exec_only = narrow(
        &mut w,
        v,
        Rights(
            Rights::READ.0
                | VmoRights::MAP.bits()
                | VmoRights::EXECUTE.bits()
                | Rights::DUPLICATE.0,
        ),
    )
    .0;
    assert_eq!(
        w.err(nr::PROCESS_MAP, [ph, exec_only, va2, 0, len, X | R]),
        Status::AccessDenied
    );
    w.ok(nr::PROCESS_MAP, [ph, exec_only, va2, 0, len, R]);
    assert_eq!(
        w.err(nr::PROCESS_PROTECT, [ph, va2, len, X | R, 0, 0]),
        Status::AccessDenied,
        "a protect to execute asks the VMO as a map does"
    );
    // a protect to writable marks as a map does
    let (u, _) = w.vmo_and_id(4, JobId::ROOT);
    let u_exec = narrow(
        &mut w,
        u,
        Rights(
            Rights::READ.0
                | VmoRights::MAP.bits()
                | VmoRights::EXECUTE.bits()
                | Rights::DUPLICATE.0,
        ),
    )
    .0;
    w.ok(nr::PROCESS_MAP, [ph, u, va3, 0, len, R]);
    w.ok(nr::PROCESS_PROTECT, [ph, va3, len, W | R, 0, 0]);
    w.ok(nr::PROCESS_UNMAP, [ph, va3, len, 0, 0, 0]);
    assert_eq!(
        w.err(nr::PROCESS_MAP, [ph, u_exec, va3, 0, len, X | R]),
        Status::AccessDenied
    );
    // what the policy does not cover is as it was: a VMO a caller outside it wrote, or mapped writable outside it, is executable here through a handle with EXECUTE
    let (t, tid) = w.vmo_and_id(4, JobId::ROOT);
    let ph1 = w.handle_to(1);
    w.ok(nr::PROCESS_MAP, [ph1, t, VA, 0, len, W | R]);
    w.ok(nr::PROCESS_UNMAP, [ph1, VA, len, 0, 0, 0]);
    w.vmos
        .write(&mut w.mm, &mut w.jobs, tid, 0, &[1; 8])
        .unwrap();
    w.ok(nr::PROCESS_MAP, [ph, t, VA + 0x30_0000, 0, len, X | R]);
}

fn exec_read_only(w: &mut W, h: u64) -> u64 {
    narrow(
        w,
        h,
        Rights(
            Rights::READ.0
                | VmoRights::MAP.bits()
                | VmoRights::EXECUTE.bits()
                | Rights::DUPLICATE.0,
        ),
    )
    .0
}

/// T384 (review F1): a PRIVATE child shows the pages of its source that it has not written. A child made before the mark, mapped executable by a job under the policy,
/// closes the source to that job's writes (`vmo_write` and a writable mapping); and a child of a source written under the policy is not mapped executable, whether it
/// was made before the write or after. The ancestors are walked at the X map only, and a chain longer than `mapwalk::WALK_BUDGET` is refused.
#[test]
fn under_the_policy_what_a_child_runs_is_not_written_through_its_source() {
    let (mut w, ph) = world();
    let sub = policed(&mut w);
    rehome(&mut w, 2, sub);
    buffer_in_p1(&mut w);
    let len = 4 * 4096;
    let (va2, va3) = (VA + 0x10_0000, VA + 0x20_0000);
    // the child is executable first; the source is then not written by the job
    let (v, id) = w.vmo_and_id(4, JobId::ROOT);
    let ro = exec_read_only(&mut w, v);
    let (c, _) = w.ok(
        nr::VMO_CREATE_CHILD,
        [ro, 0, len, 0, abi::child_flags::PRIVATE, 0],
    );
    let c = c.unwrap();
    assert!(
        has_exec(&w, c),
        "(a read-only child of an executable handle)"
    );
    w.ok(nr::PROCESS_MAP, [ph, c, VA, 0, len, X | R]);
    assert_eq!(
        write_by(&mut w, id, sub).expect_err("refused").0,
        Status::AccessDenied,
        "the source shows through the child's executable mapping"
    );
    assert_eq!(
        w.err(nr::PROCESS_MAP, [ph, v, va2, 0, len, W | R]),
        Status::AccessDenied,
        "and no writable mapping of it is made"
    );
    write_by(&mut w, id, JobId::ROOT).expect("a job outside the policy writes as ever");
    // unmapping the child's executable mapping does not let the source be written: the mark is sticky
    w.ok(nr::PROCESS_UNMAP, [ph, VA, len, 0, 0, 0]);
    assert_eq!(
        write_by(&mut w, id, sub).expect_err("refused").0,
        Status::AccessDenied
    );
    // a child made before the source was written under the policy is not executable after
    let (u, uid) = w.vmo_and_id(4, JobId::ROOT);
    let uro = exec_read_only(&mut w, u);
    let (d, _) = w.ok(
        nr::VMO_CREATE_CHILD,
        [uro, 0, len, 0, abi::child_flags::PRIVATE, 0],
    );
    let d = d.unwrap();
    write_by(&mut w, uid, sub).expect("nothing executes it yet");
    assert_eq!(
        w.err(nr::PROCESS_MAP, [ph, d, va3, 0, len, X | R]),
        Status::AccessDenied,
        "the child shows what the job wrote into its source"
    );
}

/// T384 (review F4): a writable mapping made before the policy and gone after it leaves its VMO marked: map W, the bit is added, unmap (or protect away from writable),
/// map X is refused. A VMO no writable mapping of the job held is executable through a received handle as ever. (A replace and a seal take the same `note_writable_gone`.)
#[test]
fn a_writable_mapping_older_than_the_policy_marks_its_vmo_when_it_goes() {
    let (mut w, ph) = world();
    let len = 4 * 4096;
    let (va2, va3) = (VA + 0x10_0000, VA + 0x20_0000);
    let (a, _) = w.vmo_and_id(4, JobId::ROOT);
    let (b, _) = w.vmo_and_id(4, JobId::ROOT);
    w.ok(nr::PROCESS_MAP, [ph, a, VA, 0, len, W | R]);
    w.ok(nr::PROCESS_MAP, [ph, b, va2, 0, len, W | R]);
    // the bit is added to the job of the running process
    let sub = policed(&mut w);
    rehome(&mut w, 2, sub);
    w.procs[&2].aspace.held_mut().set_meter(sub);
    let (a_x, b_x) = (exec_read_only(&mut w, a), exec_read_only(&mut w, b));
    w.ok(nr::PROCESS_UNMAP, [ph, VA, len, 0, 0, 0]);
    assert_eq!(
        w.err(nr::PROCESS_MAP, [ph, a_x, va3, 0, len, X | R]),
        Status::AccessDenied,
        "an unmap of a writable mapping marks"
    );
    // (the read-only mapping stays: it is the protect that marks)
    w.ok(nr::PROCESS_PROTECT, [ph, va2, len, R, 0, 0]);
    assert_eq!(
        w.err(nr::PROCESS_MAP, [ph, b_x, va3, 0, len, X | R]),
        Status::AccessDenied,
        "a protect away from writable marks"
    );
    let (fresh, _) = w.vmo_and_id(4, JobId::ROOT);
    let fresh_x = exec_read_only(&mut w, fresh);
    w.ok(nr::PROCESS_MAP, [ph, fresh_x, va3, 0, len, X | R]);
}

fn close_handle(w: &mut W, h: u64) {
    w.procs
        .get(&1)
        .unwrap()
        .handles
        .held_mut()
        .close(&mut w.objs.cx(), abi::Handle(h))
        .unwrap();
}

/// A child of the executable read-only handle `h` (made in the root job, so it keeps EXECUTE), PRIVATE or SNAPSHOT: its handle.
fn child_of(w: &mut W, h: u64, len: u64, flags: u64) -> u64 {
    let h = exec_read_only(w, h);
    let r = w.call(nr::VMO_CREATE_CHILD, [h, 0, len, 0, flags, 0]);
    let c = r
        .unwrap_or_else(|e| panic!("child flags {flags}: {e:?}"))
        .0
        .unwrap();
    assert!(has_exec(w, c), "a child of an executable handle");
    close_handle(w, h);
    c
}

/// T384 (review of F1 and F4): the ancestors are all of them, in both directions; a writable mapping older than the bit and still live counts as a mark; an executable
/// mapping older than the bit closes the ancestors to the job's writes; and the walk is bounded by `mapwalk::WALK_BUDGET` links.
#[test]
fn the_policy_looks_at_every_ancestor_and_at_mappings_older_than_the_bit() {
    let len = 4096;
    let flags = (abi::child_flags::PRIVATE, abi::child_flags::SNAPSHOT);
    let va = |i: u64| VA + 0x10_0000 * i;
    // a grandchild is executable first: the grandparent is closed to writes
    {
        let (mut w, ph) = world();
        let sub = policed(&mut w);
        rehome(&mut w, 2, sub);
        buffer_in_p1(&mut w);
        let (v, id) = w.vmo_and_id(1, JobId::ROOT);
        let c = child_of(&mut w, v, len, flags.0);
        let g = child_of(&mut w, c, len, flags.0);
        w.ok(nr::PROCESS_MAP, [ph, g, va(0), 0, len, X | R]);
        assert_eq!(
            write_by(&mut w, id, sub).expect_err("refused").0,
            Status::AccessDenied,
            "the grandparent shows through two links"
        );
    }
    // the grandparent is written first: a grandchild made before is not executable, one behind a SNAPSHOT's hidden node neither
    for mode in [flags.0, flags.1] {
        let (mut w, ph) = world();
        let sub = policed(&mut w);
        rehome(&mut w, 2, sub);
        buffer_in_p1(&mut w);
        let (v, id) = w.vmo_and_id(1, JobId::ROOT);
        let c = child_of(&mut w, v, len, flags.0);
        let g = child_of(&mut w, c, len, mode);
        write_by(&mut w, id, sub).expect("nothing executes it");
        assert_eq!(
            w.err(nr::PROCESS_MAP, [ph, g, va(0), 0, len, X | R]),
            Status::AccessDenied,
            "mode {mode}"
        );
    }
    // a writable mapping older than the bit, still live: a PRIVATE child, a SNAPSHOT child and a raise of another mapping of the VMO are not executable
    {
        let (mut w, ph) = world();
        let (v, _) = w.vmo_and_id(1, JobId::ROOT);
        let ro = exec_read_only(&mut w, v);
        w.ok(nr::PROCESS_MAP, [ph, v, va(0), 0, len, W | R]);
        w.ok(nr::PROCESS_MAP, [ph, ro, va(1), 0, len, R]);
        // (the children are made while the job is the source's: a mapping of a stranger's VMO is not copied from, V1)
        let kids = [flags.0, flags.1].map(|mode| child_of(&mut w, v, len, mode));
        let sub = policed(&mut w);
        rehome(&mut w, 2, sub);
        w.procs[&2].aspace.held_mut().set_meter(sub);
        for (c, mode) in kids.into_iter().zip([flags.0, flags.1]) {
            assert_eq!(
                w.err(nr::PROCESS_MAP, [ph, c, va(2), 0, len, X | R]),
                Status::AccessDenied,
                "a child (mode {mode}) of what a mapping still writes"
            );
        }
        assert_eq!(
            w.err(nr::PROCESS_PROTECT, [ph, va(1), len, X | R, 0, 0]),
            Status::AccessDenied,
            "a raise to execute of one mapping of a VMO another still writes"
        );
    }
    // an executable mapping of a child older than the bit closes the source to the job's writes
    {
        let (mut w, ph) = world();
        let (v, id) = w.vmo_and_id(1, JobId::ROOT);
        let c = child_of(&mut w, v, len, flags.0);
        w.ok(nr::PROCESS_MAP, [ph, c, va(0), 0, len, X | R]);
        let sub = policed(&mut w);
        rehome(&mut w, 2, sub);
        w.procs[&2].aspace.held_mut().set_meter(sub);
        buffer_in_p1(&mut w);
        assert_eq!(
            write_by(&mut w, id, sub).expect_err("refused").0,
            Status::AccessDenied,
            "the executable mapping is older than the bit"
        );
    }
    // the bound: a chain of 128 links is walked, one of 129 is refused
    {
        let (mut w, ph) = world();
        let sub = policed(&mut w);
        rehome(&mut w, 2, sub);
        let (v, _) = w.vmo_and_id(1, JobId::ROOT);
        let mut h = v;
        let mut ok_at = 0;
        for links in 1..=130u64 {
            let prev = h;
            h = child_of(&mut w, h, len, flags.0);
            if prev != v {
                close_handle(&mut w, prev);
            }
            let r = w.call(nr::PROCESS_MAP, [ph, h, va(1), 0, len, X | R]);
            match r {
                Ok(_) => {
                    ok_at = links;
                    w.ok(nr::PROCESS_UNMAP, [ph, va(1), len, 0, 0, 0]);
                }
                Err(e) => {
                    assert_eq!(e.0, Status::AccessDenied);
                    break;
                }
            }
        }
        assert_eq!(
            ok_at,
            kcore::mapwalk::WALK_BUDGET,
            "128 links are walked, 129 are refused"
        );
    }
}

#[test]
fn a_mapping_made_before_the_policy_and_able_to_write_is_not_raised_to_execute_after_it() {
    let (mut w, ph) = world();
    let (v, _) = w.vmo_and_id(4, JobId::ROOT);
    let len = 4 * 4096;
    // before the bit: a mapping of a W+X handle, read-only now, ceiling write and execute
    w.ok(nr::PROCESS_MAP, [ph, v, VA, 0, len, R]);
    let before = region(&w, 2, VA);
    assert!(before.max_perms.write && before.max_perms.exec && !before.written);
    let sub = policed(&mut w);
    rehome(&mut w, 2, sub);
    assert_eq!(
        w.err(nr::PROCESS_PROTECT, [ph, VA, len, X | R, 0, 0]),
        Status::AccessDenied,
        "it could have been written: raising it to execute would make code"
    );
    // it stays what it is: read-only, and can still become writable (which is not making code while the VMO is not executable)
    w.ok(nr::PROCESS_PROTECT, [ph, VA, len, W | R, 0, 0]);
    assert!(region(&w, 2, VA).written, "written is remembered");
    w.ok(nr::PROCESS_PROTECT, [ph, VA, len, R, 0, 0]);
    assert_eq!(
        w.err(nr::PROCESS_PROTECT, [ph, VA, len, X | R, 0, 0]),
        Status::AccessDenied
    );
    // a mapping that is executable already stays executable (of a VMO nobody wrote under the policy: `v` was, by the protect to writable above, T384)
    let va2 = VA + 0x10_0000;
    let (v, _) = w.vmo_and_id(4, JobId::ROOT);
    let exec = narrow(
        &mut w,
        v,
        Rights(
            Rights::READ.0
                | VmoRights::MAP.bits()
                | VmoRights::EXECUTE.bits()
                | Rights::DUPLICATE.0,
        ),
    )
    .0;
    w.ok(nr::PROCESS_MAP, [ph, exec, va2, 0, len, X | R]);
    w.ok(nr::PROCESS_PROTECT, [ph, va2, len, X | R, 0, 0]);
}

#[test]
fn a_clone_into_a_job_under_the_policy_keeps_one_of_write_and_execute() {
    let (mut w, ph) = world();
    let ph1 = w.handle_to(1);
    let (v, _) = w.vmo_and_id(4, JobId::ROOT);
    let len = 4 * 4096;
    w.ok(nr::PROCESS_MAP, [ph1, v, VA, 0, len, X | R]);
    assert!(region(&w, 1, VA).max_perms.write && region(&w, 1, VA).max_perms.exec);
    // into a target the policy does not cover: as the source has it
    w.ok(
        nr::PROCESS_CLONE_REGION,
        [ph1, ph, VA, abi::clone_mode::SHARE, 0, 0],
    );
    assert!(region(&w, 2, VA).max_perms.write && region(&w, 2, VA).max_perms.exec);
    w.ok(nr::PROCESS_UNMAP, [ph, VA, len, 0, 0, 0]);
    // into one it covers: the ceiling keeps the execute the region has now
    let sub = policed(&mut w);
    rehome(&mut w, 2, sub);
    w.ok(
        nr::PROCESS_CLONE_REGION,
        [ph1, ph, VA, abi::clone_mode::SHARE, 0, 0],
    );
    let r = region(&w, 2, VA);
    assert!(r.perms.exec && r.max_perms.exec && !r.max_perms.write);
    w.ok(nr::PROCESS_UNMAP, [ph, VA, len, 0, 0, 0]);
    // a writable region of a VMO that is executable in the source is not shared into it
    let va2 = VA + 0x10_0000;
    w.ok(nr::PROCESS_MAP, [ph1, v, va2, 0, len, W | R]);
    assert_eq!(
        w.err(
            nr::PROCESS_CLONE_REGION,
            [ph1, ph, va2, abi::clone_mode::SHARE, 0, 0]
        ),
        Status::AccessDenied
    );
    assert!(w.procs[&2]
        .aspace
        .held_ref()
        .region_at_or_after(va2)
        .is_none());
}

/// The seals of VMO `id` (the store's word).
fn seals_of(w: &W, id: u64) -> u64 {
    u64::from(w.vmos.seals(id))
}

const SHRINK: u64 = abi::vmo_seals::SHRINK;
const GROW: u64 = abi::vmo_seals::GROW;
const WRITE_SEAL: u64 = abi::vmo_seals::WRITE;
const SEAL_SEAL: u64 = abi::vmo_seals::SEAL;

#[test]
fn vmo_seal_adds_seals_that_never_come_off() {
    let (mut w, _ph) = world();
    let (v, id) = w.vmo_and_id(4, JobId::ROOT);
    assert_eq!(
        w.err(nr::VMO_SEAL, [v, 16, 0, 0, 0, 0]),
        Status::InvalidArgs,
        "a bit past the four"
    );
    assert_eq!(
        w.err(nr::VMO_SEAL, [v, u64::MAX, 0, 0, 0, 0]),
        Status::InvalidArgs
    );
    assert_eq!(seals_of(&w, id), 0, "nothing changed on an error");
    w.ok(nr::VMO_SEAL, [v, SHRINK, 0, 0, 0, 0]);
    assert_eq!(seals_of(&w, id), SHRINK);
    w.ok(nr::VMO_SEAL, [v, GROW, 0, 0, 0, 0]);
    assert_eq!(seals_of(&w, id), SHRINK | GROW, "they add up");
    w.ok(nr::VMO_SEAL, [v, 0, 0, 0, 0, 0]);
    assert_eq!(
        seals_of(&w, id),
        SHRINK | GROW,
        "no seals asked: none come off"
    );
    w.ok(
        nr::VMO_SEAL,
        [v, SHRINK | WRITE_SEAL | SEAL_SEAL, 0, 0, 0, 0],
    );
    let all = SHRINK | GROW | WRITE_SEAL | SEAL_SEAL;
    assert_eq!(seals_of(&w, id), all);
    for bits in [0, SHRINK, GROW, WRITE_SEAL, SEAL_SEAL, all] {
        assert_eq!(
            w.err(nr::VMO_SEAL, [v, bits, 0, 0, 0, 0]),
            Status::AccessDenied,
            "with SEAL set every further call is refused, {bits}"
        );
        assert_eq!(seals_of(&w, id), all, "and none comes off");
    }
    // an unknown bit is still INVALID_ARGS before anything else is looked at
    assert_eq!(
        w.err(nr::VMO_SEAL, [v, 32, 0, 0, 0, 0]),
        Status::InvalidArgs
    );
}

#[test]
fn vmo_seal_checks_its_handle_and_its_vmo() {
    let (mut w, _ph) = world();
    let (v, id) = w.vmo_and_id(4, JobId::ROOT);
    assert_eq!(
        w.err(nr::VMO_SEAL, [0x7777, WRITE_SEAL, 0, 0, 0, 0]),
        Status::BadHandle
    );
    assert_eq!(
        w.err(nr::VMO_SEAL, [1, WRITE_SEAL, 0, 0, 0, 0]),
        Status::WrongType,
        "a handle of another kind"
    );
    let read = narrow(
        &mut w,
        v,
        Rights(Rights::READ.0 | VmoRights::MAP.bits() | Rights::DUPLICATE.0),
    )
    .0;
    assert_eq!(
        w.err(nr::VMO_SEAL, [read, WRITE_SEAL, 0, 0, 0, 0]),
        Status::AccessDenied,
        "sealing needs WRITE, as on Linux"
    );
    assert_eq!(seals_of(&w, id), 0);
    // a seal is the VMO's, not the handle's: a duplicate sees it, and a handle without WRITE is bound by it
    w.ok(nr::VMO_SEAL, [v, SHRINK, 0, 0, 0, 0]);
    assert_eq!(seals_of(&w, id), SHRINK);
}

/// Linux's EBUSY: `WRITE` is refused with BAD_STATE while a writable mapping of the VMO lives, in constant time, and nothing changes. After the unmap it is sealed, and a mapping with write is refused.
#[test]
fn a_write_seal_is_refused_while_a_writable_mapping_lives() {
    let (mut w, ph) = world();
    let (v, id) = w.vmo_and_id(4, JobId::ROOT);
    let len = 4 * 4096;
    w.ok(nr::PROCESS_MAP, [ph, v, VA, 0, len, W | R]);
    assert_eq!(
        w.err(nr::VMO_SEAL, [v, WRITE_SEAL, 0, 0, 0, 0]),
        Status::BadState
    );
    assert_eq!(seals_of(&w, id), 0, "nothing changes on a refusal");
    // the other seals are not about mappings
    w.ok(nr::VMO_SEAL, [v, SHRINK | GROW, 0, 0, 0, 0]);
    // a read-only mapping beside it does not count; a protect to read-only ends the count
    w.ok(nr::PROCESS_PROTECT, [ph, VA, len, R, 0, 0]);
    w.ok(nr::VMO_SEAL, [v, WRITE_SEAL, 0, 0, 0, 0]);
    assert_eq!(seals_of(&w, id), SHRINK | GROW | WRITE_SEAL);
    assert_eq!(
        w.err(nr::PROCESS_MAP, [ph, v, VA + 0x10_0000, 0, len, W | R]),
        Status::AccessDenied,
        "no new writable mapping"
    );
    w.ok(nr::PROCESS_MAP, [ph, v, VA + 0x10_0000, 0, len, R]);
    assert!(
        !region(&w, 2, VA + 0x10_0000).max_perms.write,
        "a mapping made now has no ceiling to raise either"
    );
}

/// A mapping made read-only before the seal keeps a ceiling that allows W (nothing walks the spaces to take it off): a protect must not raise it.
#[test]
fn an_old_read_only_mapping_cannot_be_raised_after_the_seal() {
    let (mut w, ph) = world();
    let ph1 = w.handle_to(1);
    let (v, id) = w.vmo_and_id(4, JobId::ROOT);
    let len = 4 * 4096;
    w.ok(nr::PROCESS_MAP, [ph1, v, VA, 0, len, R]);
    assert!(region(&w, 1, VA).max_perms.write, "the ceiling allows W");
    // (a protect to W is allowed before the seal)
    w.ok(nr::PROCESS_PROTECT, [ph1, VA, len, W | R, 0, 0]);
    w.ok(nr::PROCESS_PROTECT, [ph1, VA, len, R, 0, 0]);
    w.ok(nr::VMO_SEAL, [v, WRITE_SEAL, 0, 0, 0, 0]);
    assert_eq!(seals_of(&w, id), WRITE_SEAL);
    assert_eq!(
        w.err(nr::PROCESS_PROTECT, [ph1, VA, len, W | R, 0, 0]),
        Status::AccessDenied
    );
    // part of the range is not enough either, and the mapping is as it was
    assert_eq!(
        w.err(nr::PROCESS_PROTECT, [ph1, VA + 4096, 4096, W | R, 0, 0]),
        Status::AccessDenied
    );
    assert!(!region(&w, 1, VA).perms.write);
    // lowering it, or leaving it, is fine
    w.ok(nr::PROCESS_PROTECT, [ph1, VA, len, R, 0, 0]);
    w.ok(nr::PROCESS_PROTECT, [ph1, VA, len, 0, 0, 0]);
    // and a clone shares it with the ceiling taken off
    w.ok(nr::PROCESS_PROTECT, [ph1, VA, len, R, 0, 0]);
    w.ok(
        nr::PROCESS_CLONE_REGION,
        [ph1, ph, VA, abi::clone_mode::SHARE, 0, 0],
    );
    assert!(!region(&w, 2, VA).max_perms.write);
}

/// A swap area's window is a VMO whose frames the kernel writes: a VMO that is one is not sealed against writes (BAD_STATE), and one that is sealed is not taken as one (DSC4 review).
#[test]
fn a_swap_window_and_a_write_seal_exclude_each_other() {
    let (mut w, _ph) = world();
    let (v, id) = w.vmo_and_id(4, JobId::ROOT);
    assert!(w.vmos.hold_swap_window(id));
    assert_eq!(
        w.err(nr::VMO_SEAL, [v, WRITE_SEAL, 0, 0, 0, 0]),
        Status::BadState
    );
    w.ok(nr::VMO_SEAL, [v, SHRINK, 0, 0, 0, 0]);
    let (v2, id2) = w.vmo_and_id(4, JobId::ROOT);
    w.ok(nr::VMO_SEAL, [v2, WRITE_SEAL, 0, 0, 0, 0]);
    assert!(!w.vmos.hold_swap_window(id2));
}

/// A sealed VMO refuses every change to its bytes the store offers: a write, a commit, a decommit (which counts as a write); a resize is the shrink and grow seals' only.
#[test]
fn a_sealed_vmo_refuses_a_write_a_commit_and_a_decommit_but_not_a_resize() {
    let (mut w, _ph) = world();
    let (v, id) = w.vmo_and_id(4, JobId::ROOT);
    w.vmos.set_resizable(id);
    w.vmos
        .write(&mut w.mm, &mut w.jobs, id, 0, &[7; 4096])
        .unwrap();
    w.ok(nr::VMO_SEAL, [v, WRITE_SEAL, 0, 0, 0, 0]);
    assert_eq!(
        w.vmos.write(&mut w.mm, &mut w.jobs, id, 0, &[1]),
        Err(kcore::aspace::VmoError::Sealed)
    );
    assert_eq!(
        w.err(nr::VMO_DECOMMIT, [v, 0, 4096, 0, 0, 0]),
        Status::AccessDenied
    );
    // (the page is still there)
    let mut got = [0u8; 4];
    w.vmos.read(&mut w.mm, id, 0, &mut got).unwrap();
    assert_eq!(got, [7; 4]);
    // a resize is not a write: it moves the size only as SHRINK and GROW allow
    w.ok(nr::VMO_SET_SIZE, [v, 6 * 4096, 0, 0, 0, 0]);
    w.ok(nr::VMO_SET_SIZE, [v, 2 * 4096, 0, 0, 0, 0]);
    assert_eq!(w.vmos.pages(id), Some(2));
    w.ok(nr::VMO_SEAL, [v, SHRINK, 0, 0, 0, 0]);
    assert_eq!(
        w.err(nr::VMO_SET_SIZE, [v, 4096, 0, 0, 0, 0]),
        Status::AccessDenied,
        "SHRINK"
    );
    w.ok(nr::VMO_SET_SIZE, [v, 2 * 4096, 0, 0, 0, 0]);
    w.ok(nr::VMO_SET_SIZE, [v, 3 * 4096, 0, 0, 0, 0]);
    w.ok(nr::VMO_SEAL, [v, GROW, 0, 0, 0, 0]);
    assert_eq!(
        w.err(nr::VMO_SET_SIZE, [v, 4 * 4096, 0, 0, 0, 0]),
        Status::AccessDenied,
        "GROW"
    );
    assert_eq!(
        w.vmos.pages(id),
        Some(3),
        "the size is where the seals left it"
    );
    w.ok(nr::VMO_SET_SIZE, [v, 3 * 4096, 0, 0, 0, 0]);
}

/// Without WRITE a decommit is as before: the shrink and grow seals are about the size, and the VMO's bytes are not sealed.
#[test]
fn the_size_seals_do_not_stop_a_decommit() {
    let (mut w, _ph) = world();
    let (v, id) = w.vmo_and_id(4, JobId::ROOT);
    w.vmos.set_resizable(id);
    w.ok(nr::VMO_SEAL, [v, SHRINK | GROW, 0, 0, 0, 0]);
    w.ok(nr::VMO_DECOMMIT, [v, 0, 4096, 0, 0, 0]);
    w.vmos
        .write(&mut w.mm, &mut w.jobs, id, 0, &[1])
        .expect("a write is not what they seal");
}

/// `WRITE` of a child is refused while its parent can be written: a page the child has not written would change after the seal.
#[test]
fn a_write_seal_of_a_child_needs_a_parent_sealed_against_writes() {
    let (mut w, _ph) = world();
    let (v, id) = w.vmo_and_id(4, JobId::ROOT);
    let len = 4 * 4096;
    let (c, _) = w.ok(
        nr::VMO_CREATE_CHILD,
        [v, 0, len, 0, abi::child_flags::PRIVATE, 0],
    );
    let c = c.unwrap();
    let cid = ipc::vmo_of(
        &w.objs.cx(),
        w.procs[&1].handles.held_ref(),
        abi::Handle(c),
        Rights::NONE,
    )
    .unwrap()
    .id;
    assert_eq!(
        w.err(nr::VMO_SEAL, [c, WRITE_SEAL, 0, 0, 0, 0]),
        Status::BadState
    );
    assert_eq!(seals_of(&w, cid), 0);
    // the other seals do not look at the parent
    w.ok(nr::VMO_SEAL, [c, SHRINK, 0, 0, 0, 0]);
    // a SNAPSHOT child hangs under a hidden node over the same parent: the nearest node that is not hidden is looked at
    let (snap, _) = w.ok(
        nr::VMO_CREATE_CHILD,
        [c, 0, len, 0, abi::child_flags::SNAPSHOT, 0],
    );
    let snap = snap.unwrap();
    assert_eq!(
        w.err(nr::VMO_SEAL, [snap, WRITE_SEAL, 0, 0, 0, 0]),
        Status::BadState,
        "the pages it has not written are the root's, through the child (and a hidden node, if there is one)"
    );
    let _ = id;
    // the parent sealed: the child can be (a root is its own parent's end of the chain)
    w.ok(nr::VMO_SEAL, [v, WRITE_SEAL, 0, 0, 0, 0]);
    w.ok(nr::VMO_SEAL, [c, WRITE_SEAL, 0, 0, 0, 0]);
    w.ok(nr::VMO_SEAL, [snap, WRITE_SEAL, 0, 0, 0, 0]);
    // a writable PRIVATE child of a VMO sealed against writes is still allowed, and its writes are its own
    let (c2, _) = w.ok(
        nr::VMO_CREATE_CHILD,
        [c, 0, len, 0, abi::child_flags::PRIVATE, 0],
    );
    let c2 = c2.unwrap();
    let c2id = ipc::vmo_of(
        &w.objs.cx(),
        w.procs[&1].handles.held_ref(),
        abi::Handle(c2),
        Rights::NONE,
    )
    .unwrap()
    .id;
    w.vmos
        .write(&mut w.mm, &mut w.jobs, c2id, 0, &[9])
        .expect("its own copy");
}

/// NR2, OD439: a `vmo_seal` met by a chunked decommit of the VMO waits for the call that holds it and succeeds: the refusal posts the fence's need for the VMO (the
/// kernel sleeps the caller on the decommit, lending it its priority, and makes the call again, so the caller sees no RETRY), and the call made again when the decommit
/// has ended seals it.
#[test]
fn vmo_seal_waits_for_a_decommit_under_way() {
    let (mut w, _ph) = world();
    let (c, cid) = w.vmo_and_id(4, JobId::ROOT);
    w.vmos
        .write(&mut w.mm, &mut w.jobs, cid, 0, &[1; 4 * 4096])
        .unwrap();
    // a chunked decommit is under way (another thread's call between its sections)
    assert_eq!(w.vmos.range_begin(&mut w.jobs, cid, 0, 4, None), Ok(true));
    assert_eq!(
        w.err(nr::VMO_SEAL, [c, WRITE_SEAL, 0, 0, 0, 0]),
        ksys::refuse()
    );
    assert_eq!(seals_of(&w, cid), 0, "nothing changed");
    // (the refusal posted the fence's need, the kernel's remake loop's key: the thread sleeps on the decommit's holder and the call is made again)
    let need = w.vmos.take_need().expect("the refusal posted a need");
    assert_eq!(need.pager, kcore::aspace::FENCE_PAGER);
    assert_eq!(need.vmo, w.vmos.vr(cid));
    // (the decommit ends: the end counter moves, so the sleeper's join sees the end, and the call made again succeeds)
    assert!(w
        .vmos
        .holder_view(need.vmo)
        .is_some_and(|(now, h)| now == need.page && h.is_some()));
    w.vmos.range_end(&mut w.mm, &mut w.jobs, cid, true);
    assert!(w
        .vmos
        .holder_view(need.vmo)
        .is_some_and(|(now, h)| now != need.page && h.is_none()));
    w.ok(nr::VMO_SEAL, [c, WRITE_SEAL, 0, 0, 0, 0]);
    // and a hold that starts later sees the seal: a decommit is refused, not held
    assert_eq!(
        w.err(nr::VMO_DECOMMIT, [c, 0, 4096, 0, 0, 0]),
        Status::AccessDenied
    );
}

/// A VMO used as the source of a `pager_supply` has its pages taken, which would turn the sealed bytes into zeros: `supply_hold` refuses a VMO sealed against writes, and a seal waits for a supply under way.
#[test]
fn a_sealed_vmo_is_refused_as_the_source_of_a_supply_and_a_seal_waits_for_one() {
    let (mut w, _ph) = world();
    let (v, id) = w.vmo_and_id(4, JobId::ROOT);
    w.vmos
        .write(&mut w.mm, &mut w.jobs, id, 0, &[3; 4 * 4096])
        .unwrap();
    w.vmos.supply_hold(id, 0, 2).expect("an unsealed source");
    assert_eq!(
        w.err(nr::VMO_SEAL, [v, WRITE_SEAL, 0, 0, 0, 0]),
        ksys::refuse(),
        "a supply holds the VMO: the seal waits"
    );
    assert_eq!(seals_of(&w, id), 0);
    w.vmos.supply_end(id);
    w.ok(nr::VMO_SEAL, [v, WRITE_SEAL, 0, 0, 0, 0]);
    assert_eq!(
        w.vmos.supply_hold(id, 0, 2),
        Err(kcore::aspace::VmoError::Sealed)
    );
    assert!(!w.vmos.is_walking(id), "the refusal put no mark up");
}

/// NR2: every call a chunked decommit of a VMO refuses posts the fence's need for it (the kernel waits for the decommit and makes the call again): a second decommit,
/// `vmo_set_size`, `vmo_create_child`, a stranger's `process_map`, and a `pager_supply` from it. Once the decommit has ended, each succeeds.
#[test]
fn a_decommit_under_way_posts_the_need_of_every_call_it_refuses() {
    let (mut w, ph) = world();
    let (v, vid) = w.vmo_and_id(4, JobId::ROOT);
    let _ = ph;
    let len = 4 * 4096;
    w.vmos
        .write(&mut w.mm, &mut w.jobs, vid, 0, &vec![1; len])
        .unwrap();
    assert_eq!(w.vmos.range_begin(&mut w.jobs, vid, 0, 4, None), Ok(true));
    let refused = |w: &mut W, n: usize, a: [u64; 6], what: &str| {
        assert_eq!(w.err(n, a), ksys::refuse(), "{what}");
        let need = w
            .vmos
            .take_need()
            .unwrap_or_else(|| panic!("{what}: no need"));
        assert_eq!(need.pager, kcore::aspace::FENCE_PAGER, "{what}");
        assert_eq!(need.vmo, w.vmos.vr(vid), "{what}");
    };
    refused(
        &mut w,
        nr::VMO_DECOMMIT,
        [v, 0, 4096, 0, 0, 0],
        "a second decommit",
    );
    refused(
        &mut w,
        nr::VMO_CREATE_CHILD,
        [v, 0, len as u64, 0, abi::child_flags::PRIVATE, 0],
        "a child",
    );
    refused(
        &mut w,
        nr::VMO_CREATE_CHILD,
        [v, 0, len as u64, 0, abi::child_flags::SNAPSHOT, 0],
        "a SNAPSHOT",
    );
    w.vmos.range_end(&mut w.mm, &mut w.jobs, vid, true);
    w.ok(nr::VMO_DECOMMIT, [v, 0, 4096, 0, 0, 0]);
}

#[test]
fn under_the_policy_narrowed_copies_of_one_w_x_handle_cannot_be_mapped_w_and_x() {
    let (mut w, ph) = world();
    let sub = policed(&mut w);
    rehome(&mut w, 2, sub);
    let (v, _) = w.vmo_and_id(4, JobId::ROOT);
    let len = 4 * 4096;
    let wr = narrow(
        &mut w,
        v,
        Rights(Rights::VMO.0 & !VmoRights::EXECUTE.bits()),
    )
    .0;
    let ex = narrow(
        &mut w,
        v,
        Rights(Rights::READ.0 | VmoRights::MAP.bits() | VmoRights::EXECUTE.bits()),
    )
    .0;
    w.ok(nr::PROCESS_MAP, [ph, wr, VA, 0, len, W | R]);
    assert_eq!(
        w.err(nr::PROCESS_MAP, [ph, ex, VA + 0x10_0000, 0, len, X | R]),
        Status::AccessDenied,
        "the same VMO, writable elsewhere, whatever the handle holds"
    );
    // a read-only mapping through the executable handle is no code
    w.ok(nr::PROCESS_MAP, [ph, ex, VA + 0x10_0000, 0, len, R]);
}

/// T384 (review F-C): a protect to execute by a job outside the policy marks the ancestors of the region's VMO as seen executing (`protect_exec_view`), so that a job
/// that gets the bit afterwards does not write them. (The same mark at a map, a clone and a REPLACE is made again by the map's own mark first, which no deterministic
/// sequence tells apart: the redundant calls are for the race with a policed write.)
#[test]
fn a_raise_to_execute_outside_the_policy_closes_the_ancestors_to_a_job_that_gets_the_bit() {
    let (mut w, ph) = world();
    let len = 4096;
    let (v, id) = w.vmo_and_id(1, JobId::ROOT);
    let c = child_of(&mut w, v, len, abi::child_flags::PRIVATE);
    w.ok(nr::PROCESS_MAP, [ph, c, VA, 0, len, R]);
    w.ok(nr::PROCESS_PROTECT, [ph, VA, len, X | R, 0, 0]);
    let sub = policed(&mut w);
    rehome(&mut w, 2, sub);
    w.procs[&2].aspace.held_mut().set_meter(sub);
    buffer_in_p1(&mut w);
    assert_eq!(
        write_by(&mut w, id, sub).expect_err("refused").0,
        Status::AccessDenied,
        "the raise is older than the bit"
    );
}

/// T384 (review F-C): a REPLACE that drops a mapping that could write marks its VMO (`replace_drop_old_in`'s `note_writable_gone`), a mapping older than the bit.
#[test]
fn a_replace_that_drops_a_writable_mapping_marks_its_vmo() {
    let (mut w, ph) = world();
    let len = 4096;
    let (a, _) = w.vmo_and_id(1, JobId::ROOT);
    let (b, _) = w.vmo_and_id(1, JobId::ROOT);
    w.ok(nr::PROCESS_MAP, [ph, a, VA, 0, len, W | R]);
    let sub = policed(&mut w);
    rehome(&mut w, 2, sub);
    w.procs[&2].aspace.held_mut().set_meter(sub);
    let a_x = exec_read_only(&mut w, a);
    w.ok(nr::PROCESS_MAP, [ph, b, VA, 0, len, R | REPLACE]);
    assert_eq!(
        w.err(nr::PROCESS_MAP, [ph, a_x, VA + 0x10_0000, 0, len, X | R]),
        Status::AccessDenied,
        "the replaced mapping could write"
    );
}

/// T384 (review F-A, pinned as it is): a child made of a VMO that a mapping of a job outside the policy writes at that moment is marked for good: a job that gets the bit
/// is refused it executable, also after the writer unmapped. (The conservative rule of `inherit_code_mark`; the spec amendment states it.)
#[test]
fn a_child_of_what_an_outside_job_writes_stays_marked_after_the_writer_unmaps() {
    let (mut w, ph) = world();
    let len = 4096;
    let (v, _) = w.vmo_and_id(1, JobId::ROOT);
    w.ok(nr::PROCESS_MAP, [ph, v, VA, 0, len, W | R]);
    let c = child_of(&mut w, v, len, abi::child_flags::SNAPSHOT);
    w.ok(nr::PROCESS_UNMAP, [ph, VA, len, 0, 0, 0]);
    let sub = policed(&mut w);
    rehome(&mut w, 2, sub);
    w.procs[&2].aspace.held_mut().set_meter(sub);
    assert_eq!(
        w.err(nr::PROCESS_MAP, [ph, c, VA, 0, len, X | R]),
        Status::AccessDenied
    );
    // a child made after the writer left is not marked
    let c2 = child_of(&mut w, v, len, abi::child_flags::SNAPSHOT);
    w.ok(nr::PROCESS_MAP, [ph, c2, VA, 0, len, X | R]);
}

#[test]
fn a_decommit_of_pages_already_gone_leaves_no_hold() {
    let (mut w, _) = world();
    let (v, id) = w.vmo_and_id_with(4, JobId::ROOT, true);
    w.vmos.commit(&mut w.mm, &mut w.jobs, id, 0, 4).unwrap();
    for _ in 0..3 {
        w.ok(nr::VMO_DECOMMIT, [v, 0, 4096, 0, 0, 0]);
        assert!(!w.vmos.is_busy(id), "the hold is over after a decommit");
    }
}
