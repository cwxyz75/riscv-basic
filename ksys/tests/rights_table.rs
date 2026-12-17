//! AC2, P3: for every call that takes a per-kind right, the right it needs, written from SYSCALLS.md ("Rights" and each call's "Rights:" line), not read
//! from the code. Each row is probed twice on a fresh machine: a handle holding every other right of its kind (the kind's full default set less the one
//! right, so the generic rights are there too) is ACCESS_DENIED, and a handle holding that right and the generic rights the call also asks for is not.
//! A table that names a right no call needs, or a call with a right the kind lacks, fails the closing checks.
use abi::rights::{DomainRights, JobRights, ProcessRights, Rights, VmoRights, KIND_MASK};
use abi::status::Status;
use abi::syscall as nr;
use abi::Handle;
use kcore::aspace::{AddressSpace, Vmos};
use kcore::frame::FrameDb;
use kcore::ipc::{self, Quota};
use kcore::job::JobId;
use kcore::pagetable::{PageTable, Perms};
use kcore::Mm;
use ksys::exception::{self, Target};
use ksys::{Machine, PCtx, Process, UserState};

mod common;
use common::iohost::*;
use common::*;

const CODE: u64 = 0x40_0000;
/// The caller's record for `thread_spawn`, in a read-write page of process 1.
const REC: u64 = 0x50_0000;
const SP: u64 = CODE + 0x10_000 + 0x800;
const VA: u64 = 0x60_0000;

// ---- the process world: process 1 calls, process 2 is the target ----

#[derive(Default)]
struct Tlb;
impl Machine for Tlb {
    fn shootdown_batch(
        &mut self,
        _cell: &klock::aslock::AsCell,
        _batch: &kcore::unmapbatch::UnmapBatch,
        _remote: bool,
    ) -> usize {
        0
    }
    fn icache_sync(&mut self, _pages: u64) {}
    fn random_below(&mut self, _n: u64) -> u64 {
        0
    }
    fn thread_cpu_ns(&self, _tid: kcore::sched::Tid) -> u64 {
        0
    }
}

fn process(mm: &mut Mm<FakeMem>, kernel: &PageTable, job: JobId, pid: u64) -> Process {
    let mut space = AddressSpace::new(PageTable::new_with_kernel_half(mm, kernel).unwrap());
    space.set_owner_fresh(pid);
    ksys::Process::new(
        ksys::ProcParts {
            aspace: std::sync::Arc::new(klock::aslock::AsCell::new(pid, space)),
            handles: kcore::fbox::FBox::try_new(klock::htcell::HtCell::standalone(0, 64))
                .ok()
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

struct PW {
    us: UserState,
    vmos: Vmos,
    jobs: kcore::job::Jobs,
    mm: Mm<FakeMem>,
    tlb: Tlb,
}

fn map_region(w: &mut PW, pid: u64, va: u64, perms: Perms) {
    let v = w.vmos.create(&mut w.jobs, 1).id;
    let vr_v = w.vmos.vr(v);
    w.us.shared
        .procs
        .get(&pid)
        .unwrap()
        .aspace
        .held_mut()
        .map_region(&mut w.vmos, va, 1, vr_v, 0, perms.user())
        .unwrap();
}

fn pw() -> PW {
    let mut mm = Mm {
        db: FrameDb::new(3000, 600),
        mem: FakeMem::default(),
    };
    let kernel = PageTable::new(&mut mm).unwrap();
    let us = UserState::new();
    ksys::put_process(
        &us.shared.procs,
        1,
        process(&mut mm, &kernel, JobId::ROOT, 1),
    );
    ksys::put_process(
        &us.shared.procs,
        2,
        process(&mut mm, &kernel, JobId::ROOT, 2),
    );
    us.shared
        .procs
        .get(&2)
        .unwrap()
        .aspace
        .life()
        .force(kcore::procstate::CREATED, None, None);
    let mut w = PW {
        us,
        vmos: Vmos::new(),
        jobs: kcore::job::Jobs::new(),
        mm,
        tlb: Tlb,
    };
    // (the state's job heads are the ledger's, as the kernel shares them, JBO2)
    w.us.job_heads = w.jobs.heads_shared().clone();
    map_region(&mut w, 2, CODE, Perms::RX);
    map_region(&mut w, 2, CODE + 0x10_000, Perms::RW);
    map_region(&mut w, 1, REC, Perms::RW);
    map_region(&mut w, 2, VA, Perms::RW); // something for unmap and protect to find
                                          // (process 2's region records are charged to its job from now on, as a real process's are, and the ones already there are paid for: T297)
    let space = w.us.shared.procs.get(&2).unwrap().aspace.held_mut();
    space.set_meter(JobId::ROOT);
    space.reserve_regions(&mut w.jobs, 0).unwrap();
    w
}

impl PW {
    /// A handle in process 1 to process `pid` with exactly `rights` (made, as everything is, from a full one).
    fn handle_to(&mut self, pid: u64, rights: Rights) -> u64 {
        let p = self.us.shared.procs.get(&1).unwrap();
        let (h, _) = ipc::process_object_create_in(
            &mut kcore::ipc::Kobjs::new(&self.us.shared.reg, &mut self.us.sec),
            p.handles.held_mut(),
            pid,
            false,
            &mut Quota::new(&mut self.jobs, kcore::job::Payer::unpoliced(JobId::ROOT)),
        )
        .unwrap();
        let d = p
            .handles
            .held_mut()
            .duplicate(
                &mut kcore::ipc::Kobjs::new(&self.us.shared.reg, &mut self.us.sec),
                h,
                rights,
            )
            .unwrap();
        d.0
    }
    /// A VMO handle in process 1 with exactly `rights`.
    fn vmo_with(&mut self, rights: Rights) -> u64 {
        let id = self
            .vmos
            .create_in(&mut self.jobs, 2, JobId::ROOT, self.vmos.host_uids(1))
            .unwrap();
        let p = self.us.shared.procs.get(&1).unwrap();
        // (a RESIZABLE VMO, so that `vmo_set_size` reaches its right rather than a "not resizable" refusal that is the same status)
        self.vmos.set_resizable(id.id);
        ipc::vmo_object_create_with(
            &mut kcore::ipc::Kobjs::new(&self.us.shared.reg, &mut self.us.sec),
            p.handles.held_mut(),
            id,
            rights,
            &mut Quota::new(&mut self.jobs, kcore::job::Payer::unpoliced(JobId::ROOT)),
        )
        .unwrap()
        .0
    }
    fn job_handle(&mut self, rights: Rights) -> u64 {
        let p = self.us.shared.procs.get(&1).unwrap();
        common::job_handle_in(
            &mut kcore::ipc::Kobjs::new(&self.us.shared.reg, &mut self.us.sec),
            p.handles.held_mut(),
            &mut self.jobs,
            JobId::ROOT,
            rights,
        )
    }
    fn proc_call(&mut self, n: usize, a: [u64; 6]) -> Status {
        let mut c = PCtx {
            spaces: &mut ksys::Spaces::every(&self.us.shared.procs).unwrap(),
            objs: kcore::ipc::Kobjs::new(&self.us.shared.reg, &mut self.us.sec),
            procs: &self.us.shared.procs,
            me: 1,
            mem: &mut kcore::vmofam::Single::new(&mut self.mm, &mut self.vmos, &mut self.jobs),
            machine: &mut self.tlb,
        };
        match ksys::proc_call(n, a, &mut c).expect("handled") {
            Ok(_) => Status::Ok,
            Err(e) => e.0,
        }
    }
}

fn st<T>(r: Result<T, Status>) -> Status {
    match r {
        Ok(_) => Status::Ok,
        Err(e) => e,
    }
}

/// One row: the call, the kind, the right it needs, the generic rights it also asks of the handle, and how to make the call with a handle of exactly the
/// given rights in the place the row tests.
struct Row {
    call: &'static str,
    kind: &'static str,
    right: u32,
    also: Rights,
    probe: Box<dyn Fn(Rights) -> Status>,
}

fn row(
    call: &'static str,
    kind: &'static str,
    right: u32,
    also: Rights,
    probe: impl Fn(Rights) -> Status + 'static,
) -> Row {
    Row {
        call,
        kind,
        right,
        also,
        probe: Box::new(probe),
    }
}

fn process_rows() -> Vec<Row> {
    let none = Rights::NONE;
    let p = |r: ProcessRights| r.bits();
    let mut v = Vec::new();
    // process_map(process, vmo, vaddr, vmo_offset, length, flags): MAP_INTO on the process (and MAP|READ on the VMO)
    v.push(row(
        "process_map",
        "process",
        p(ProcessRights::MAP_INTO),
        none,
        |r| {
            let mut w = pw();
            let ph = w.handle_to(2, r);
            let vh = w.vmo_with(Rights::VMO);
            w.proc_call(nr::PROCESS_MAP, [ph, vh, VA + 0x10_0000, 0, 4096, 1])
        },
    ));
    v.push(row(
        "process_unmap",
        "process",
        p(ProcessRights::MAP_INTO),
        none,
        |r| {
            let mut w = pw();
            let ph = w.handle_to(2, r);
            w.proc_call(nr::PROCESS_UNMAP, [ph, VA, 4096, 0, 0, 0])
        },
    ));
    v.push(row(
        "process_protect",
        "process",
        p(ProcessRights::MAP_INTO),
        none,
        |r| {
            let mut w = pw();
            let ph = w.handle_to(2, r);
            w.proc_call(nr::PROCESS_PROTECT, [ph, VA, 4096, 1, 0, 0])
        },
    ));
    // process_clone_region(source, target, vaddr, mode): CLONE_FROM on the source, MAP_INTO on the target
    v.push(row(
        "process_clone_region (source)",
        "process",
        p(ProcessRights::CLONE_FROM),
        none,
        |r| {
            let mut w = pw();
            let src = w.handle_to(2, r);
            let tgt = w.handle_to(1, Rights::PROCESS);
            w.proc_call(
                nr::PROCESS_CLONE_REGION,
                [src, tgt, VA, abi::clone_mode::SHARE, 0, 0],
            )
        },
    ));
    v.push(row(
        "process_clone_region (target)",
        "process",
        p(ProcessRights::MAP_INTO),
        none,
        |r| {
            let mut w = pw();
            let src = w.handle_to(2, Rights::PROCESS);
            let tgt = w.handle_to(1, r);
            w.proc_call(
                nr::PROCESS_CLONE_REGION,
                [src, tgt, VA, abi::clone_mode::SHARE, 0, 0],
            )
        },
    ));
    // process_clone_handles(source, target): CLONE_FROM on the source, START on the target
    v.push(row(
        "process_clone_handles (source)",
        "process",
        p(ProcessRights::CLONE_FROM),
        none,
        |r| {
            let mut w = pw();
            let src = w.handle_to(1, r);
            let tgt = w.handle_to(2, Rights::PROCESS);
            w.proc_call(nr::PROCESS_CLONE_HANDLES, [src, tgt, 0, 0, 0, 0])
        },
    ));
    v.push(row(
        "process_clone_handles (target)",
        "process",
        p(ProcessRights::START),
        none,
        |r| {
            let mut w = pw();
            let src = w.handle_to(1, Rights::PROCESS);
            let tgt = w.handle_to(2, r);
            w.proc_call(nr::PROCESS_CLONE_HANDLES, [src, tgt, 0, 0, 0, 0])
        },
    ));
    // process_start(process, record, size): START
    v.push(row(
        "process_start",
        "process",
        p(ProcessRights::START),
        none,
        |r| {
            let mut w = pw();
            let ph = w.handle_to(2, r);
            let rec: Vec<u8> = [CODE, SP, 0, 0, abi::start_features::NO_BOOTSTRAP]
                .iter()
                .flat_map(|v| v.to_le_bytes())
                .collect();
            kcore::usercopy::copy_to_user_in(
                w.us.shared.procs.get(&1).unwrap().aspace.held_mut(),
                &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
                REC,
                &rec,
            )
            .unwrap();
            let mut mem = kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs);
            let r = st(ksys::process_start_sections(
                &mut w.us,
                &mut mem,
                &mut ksys::NoMap,
                1,
                [ph, REC, abi::start_record::BYTES as u64, 0, 0, 0],
            ));
            drop(mem);
            r
        },
    ));
    // thread_spawn(process, record, size): THREADS
    v.push(row(
        "thread_spawn",
        "process",
        p(ProcessRights::THREADS),
        none,
        |r| {
            let mut w = pw();
            let ph = w.handle_to(2, r);
            let rec: Vec<u8> = [CODE, 7, 0x1234, 0, 0, 0, 0]
                .iter()
                .flat_map(|v| v.to_le_bytes())
                .collect();
            kcore::usercopy::copy_to_user_in(
                w.us.shared.procs.get(&1).unwrap().aspace.held_mut(),
                &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
                REC,
                &rec,
            )
            .unwrap();
            // (the target runs, so that a spawn into it is not BAD_STATE for want of a first thread)
            w.us.shared.procs.get(&2).unwrap().aspace.life().force(
                kcore::procstate::RUNNING,
                None,
                None,
            );
            let mut mem = kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs);
            let r = st(ksys::thread_spawn_sections(
                &mut w.us,
                &mut mem,
                1,
                10,
                [ph, REC, abi::spawn::ARGS_BYTES as u64, 0, 0, 0],
            ));
            drop(mem);
            r
        },
    ));
    // process_kill(process, code): KILL
    v.push(row(
        "process_kill",
        "process",
        p(ProcessRights::KILL),
        none,
        |r| {
            let w = pw();
            let mut w = w;
            let ph = w.handle_to(2, r);
            st(ksys::kill_target(
                &kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
                &w.us.shared.procs,
                1,
                Handle(ph),
            ))
        },
    ));
    // process_suspend / process_resume(process): SUSPEND
    for (name, stop) in [("process_suspend", true), ("process_resume", false)] {
        v.push(row(
            name,
            "process",
            p(ProcessRights::SUSPEND),
            none,
            move |r| {
                let mut w = pw();
                let ph = w.handle_to(2, r);
                st(ksys::stop_target(
                    &mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
                    &w.us.shared.procs,
                    1,
                    Handle(ph),
                    stop,
                ))
            },
        ));
    }
    // process_exception_channel(process): EXCEPTION
    v.push(row(
        "process_exception_channel",
        "process",
        p(ProcessRights::EXCEPTION),
        none,
        |r| {
            let mut w = pw();
            let ph = w.handle_to(2, r);
            st(exception::exception_channel(
                &mut w.us,
                &mut w.jobs,
                1,
                Target::Process(ph),
            ))
        },
    ));
    v
}

fn vmo_rows() -> Vec<Row> {
    let v = |r: VmoRights| r.bits();
    let mut rows = Vec::new();
    // process_map: the VMO needs MAP and READ, with WRITE for a writable mapping and EXECUTE for an executable one
    rows.push(row(
        "process_map",
        "vmo",
        v(VmoRights::MAP),
        Rights::READ,
        |r| {
            let mut w = pw();
            let ph = w.handle_to(2, Rights::PROCESS);
            let vh = w.vmo_with(r);
            w.proc_call(nr::PROCESS_MAP, [ph, vh, VA + 0x10_0000, 0, 4096, 1])
        },
    ));
    rows.push(row(
        "process_map (executable)",
        "vmo",
        v(VmoRights::EXECUTE),
        VmoRights::MAP.rights().union(Rights::READ),
        |r| {
            let mut w = pw();
            let ph = w.handle_to(2, Rights::PROCESS);
            let vh = w.vmo_with(r);
            w.proc_call(nr::PROCESS_MAP, [ph, vh, VA + 0x10_0000, 0, 4096, 5])
        },
    ));
    // vmo_set_size(vmo, bytes) and vmo_decommit(vmo, offset, length): RESIZE with WRITE
    rows.push(row(
        "vmo_set_size",
        "vmo",
        v(VmoRights::RESIZE),
        Rights::WRITE,
        |r| {
            let mut w = pw();
            let vh = w.vmo_with(r);
            w.proc_call(nr::VMO_SET_SIZE, [vh, 8192, 0, 0, 0, 0])
        },
    ));
    rows.push(row(
        "vmo_decommit",
        "vmo",
        v(VmoRights::RESIZE),
        Rights::WRITE,
        |r| {
            let mut w = pw();
            let vh = w.vmo_with(r);
            w.proc_call(nr::VMO_DECOMMIT, [vh, 0, 4096, 0, 0, 0])
        },
    ));
    // vmo_commit(vmo, offset, length) of a RESERVE VMO: COMMIT (an ordinary VMO is committed with WRITE: `ksys::commit_right`)
    rows.push(row(
        "vmo_commit (reserve)",
        "vmo",
        v(VmoRights::COMMIT),
        none(),
        |r| {
            let mut w = pw();
            let id = w
                .vmos
                .create_with(&mut w.jobs, 2, JobId::ROOT, true, w.vmos.host_uids(1))
                .unwrap();
            let p = w.us.shared.procs.get(&1).unwrap();
            let h = ipc::vmo_object_create_with(
                &mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
                p.handles.held_mut(),
                id,
                r,
                &mut Quota::new(&mut w.jobs, kcore::job::Payer::unpoliced(JobId::ROOT)),
            )
            .unwrap();
            let (_, rights) = ksys::vmo_and_rights(
                &kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
                &w.us.shared.procs.get(&1).unwrap().handles,
                h,
            )
            .unwrap();
            let mut mem = kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs);
            match ksys::vmo_commit_resolved(&mut mem, id, rights, 0, 4096) {
                Ok(_) => Status::Ok,
                Err(e) => e.0,
            }
        },
    ));
    rows
}

fn none() -> Rights {
    Rights::NONE
}

fn job_rows() -> Vec<Row> {
    let j = |r: JobRights| r.bits();
    let mut rows = Vec::new();
    // job_kill(job, code): KILL
    rows.push(row("job_kill", "job", j(JobRights::KILL), none(), |r| {
        let mut w = pw();
        let jh = w.job_handle(r);
        st(ksys::job_kill_begin(
            &kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
            &w.us.shared.procs,
            &mut w.jobs,
            1,
            Handle(jh),
        ))
    }));
    // job_set_sched(job, max_prio, rt_budget_ns, cpu_weight): SET_LIMITS
    rows.push(row(
        "job_set_sched",
        "job",
        j(JobRights::SET_LIMITS),
        none(),
        |r| {
            let mut w = pw();
            let jh = w.job_handle(r);
            st(ksys::job_set_sched(
                &kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
                &w.us.shared.procs,
                &mut w.jobs,
                1,
                [jh, 10, 0, 100, 0, 0],
            ))
        },
    ));
    // job_set_limits(job, record, size), job_set_nonpaged(swap, job): SET_LIMITS
    let on_host = |n: usize, args: fn(u64) -> [u64; 6]| {
        move |r: Rights| {
            let mem = IoMem::default();
            let mut h = Host::new(&mem);
            let jh = h.root_job(r);
            h.w.poke(BASE, &[0xff; 64]);
            match h.call(n, args(jh)) {
                Ok(_) => Status::Ok,
                Err(e) => e.0,
            }
        }
    };
    rows.push(row(
        "job_set_limits",
        "job",
        j(JobRights::SET_LIMITS),
        none(),
        on_host(nr::JOB_SET_LIMITS, |jh| [jh, BASE, 64, 0, 0, 0]),
    ));
    rows.push(row(
        "job_set_nonpaged",
        "job",
        j(JobRights::SET_LIMITS),
        none(),
        |r| {
            let mem = IoMem::default();
            let mut h = Host::new(&mem);
            let jh = h.root_job(r);
            let w = &mut h.w;
            let sw = ipc::swap_object_create_in(
                &mut w.objs.cx(),
                &mut w.handles,
                &mut Quota::new(&mut w.jobs, kcore::job::Payer::unpoliced(JobId::ROOT)),
            )
            .unwrap()
            .0;
            match h.call(nr::JOB_SET_NONPAGED, [sw, jh, 0, 0, 0, 0]) {
                Ok(_) => Status::Ok,
                Err(e) => e.0,
            }
        },
    ));
    rows
}

fn domain_rows() -> Vec<Row> {
    let d = |r: DomainRights| r.bits();
    let mut rows = Vec::new();
    // each call on a domain handle of exactly the given rights (the supervisor's own handle made them all): map, unmap, grant, destroy
    fn on_domain(
        r: Rights,
        f: impl FnOnce(&mut Host<'_>, u64, u64) -> (usize, [u64; 6]),
    ) -> Status {
        let mem = IoMem::default();
        let mut h = Host::new(&mem);
        let res = h.resource();
        let full = h.domain(res, 5);
        let v = h.dma(res, 2);
        let x = h.narrow(full, r);
        let (n, a) = f(&mut h, full, v);
        // (the call under test names `x` where the closure put 1)
        let a = a.map(|w| if w == 1 { x } else { w });
        match h.call(n, a) {
            Ok(_) => Status::Ok,
            Err(e) => e.0,
        }
    }
    let rw = abi::iodomain::READ | abi::iodomain::WRITE;
    rows.push(row(
        "iodomain_map",
        "domain",
        d(DomainRights::IO_MAP),
        none(),
        move |r| on_domain(r, |_, _, v| (nr::IODOMAIN_MAP, [1, v, 0, 1, rw, 0])),
    ));
    rows.push(row(
        "iodomain_unmap",
        "domain",
        d(DomainRights::IO_UNMAP),
        none(),
        move |r| {
            on_domain(r, |h, full, v| {
                let iova = h.map(full, v, 0, 1, rw);
                (nr::IODOMAIN_UNMAP, [1, iova, 1, 0, 0, 0])
            })
        },
    ));
    rows.push(row(
        "iodomain_grant_vector",
        "domain",
        d(DomainRights::IO_GRANT),
        none(),
        |r| on_domain(r, |_, _, _| (nr::IODOMAIN_GRANT_VECTOR, [1, 0, 0, 0, 0, 0])),
    ));
    rows.push(row(
        "iodomain_destroy",
        "domain",
        d(DomainRights::IO_DESTROY),
        none(),
        |r| on_domain(r, |_, _, _| (nr::IODOMAIN_DESTROY, [1, 0, 0, 0, 0, 0])),
    ));
    // iodomain_map's VMO: DMA (with READ, and WRITE for a writable mapping)
    rows.push(row(
        "iodomain_map (vmo)",
        "vmo",
        VmoRights::DMA.bits(),
        Rights::READ.union(Rights::WRITE),
        move |r| {
            let mem = IoMem::default();
            let mut h = Host::new(&mem);
            let res = h.resource();
            let dom = h.domain(res, 5);
            let v = h.dma(res, 2);
            // (the DMA VMO's handle has what `vmo_create_dma_in` gives it; the probe asks for the part of `r` it can narrow to)
            let held = h.w.handles.get(Handle(v)).unwrap().rights;
            let x = h.narrow(v, Rights(r.0 & held.0));
            match h.call(nr::IODOMAIN_MAP, [dom, x, 0, 1, rw, 0]) {
                Ok(_) => Status::Ok,
                Err(e) => e.0,
            }
        },
    ));
    rows
}

/// The full set of a kind (its default handle's rights, with what the creating call adds for the VMO).
fn full(kind: &str) -> Rights {
    match kind {
        "process" => Rights::PROCESS,
        "vmo" => Rights(Rights::VMO.0 | VmoRights::COMMIT.bits() | VmoRights::DMA.bits()),
        "job" => Rights::JOB,
        "domain" => Rights::IODOMAIN,
        k => panic!("{k}"),
    }
}

fn run(rows: &[Row]) {
    for r in rows {
        let all = full(r.kind);
        assert!(
            all.0 & r.right != 0,
            "{}: {} lacks the right",
            r.call,
            r.kind
        );
        // a handle with every right of the kind but this one: ACCESS_DENIED
        let without = Rights(all.0 & !r.right);
        assert_eq!(
            (r.probe)(without),
            Status::AccessDenied,
            "{}: every other right of the {} is not enough",
            r.call,
            r.kind
        );
        // the right and the generic rights it is asked with: not ACCESS_DENIED
        let only = Rights(r.right | r.also.0);
        assert_ne!(
            (r.probe)(only),
            Status::AccessDenied,
            "{}: {:#x} is enough",
            r.call,
            only.0
        );
        // everything: not ACCESS_DENIED
        assert_ne!(
            (r.probe)(all),
            Status::AccessDenied,
            "{}: all rights",
            r.call
        );
    }
}

#[test]
fn every_process_call_needs_exactly_its_process_right() {
    let rows = process_rows();
    run(&rows);
    // every process right is some call's (so a right nothing needs cannot hide), and the table names no bit outside the kind
    let used = rows.iter().fold(0, |a, r| a | r.right);
    assert_eq!(used, ProcessRights::MASK.bits());
}

#[test]
fn every_vmo_call_needs_exactly_its_vmo_right() {
    let mut rows = vmo_rows();
    rows.extend(domain_rows().into_iter().filter(|r| r.kind == "vmo"));
    run(&rows);
    let used = rows.iter().fold(0, |a, r| a | r.right);
    assert_eq!(used, VmoRights::MASK.bits());
}

#[test]
fn every_job_call_needs_exactly_its_job_right() {
    let rows = job_rows();
    run(&rows);
    let used = rows.iter().fold(0, |a, r| a | r.right);
    assert_eq!(used, JobRights::MASK.bits());
}

#[test]
fn every_domain_call_needs_exactly_its_domain_right() {
    let rows: Vec<Row> = domain_rows()
        .into_iter()
        .filter(|r| r.kind == "domain")
        .collect();
    run(&rows);
    let used = rows.iter().fold(0, |a, r| a | r.right);
    assert_eq!(used, DomainRights::MASK.bits());
}

#[test]
fn no_call_takes_manage_on_a_process() {
    // MANAGE is not a process right (T5, OD159): a process handle cannot be made to hold it, and a handle that held it by a mistake of the kernel's
    // own would still not open any process call (each row above is denied without its own right and allowed by it alone).
    let mut w = pw();
    let p = w.handle_to(2, Rights::PROCESS);
    let e = w.us.procs[&1].handles.held_ref().get(Handle(p)).unwrap();
    assert!(!e.rights.contains(Rights::MANAGE));
    let pr = w.us.shared.procs.get(&1).unwrap();
    assert_eq!(
        pr.handles.held_mut().duplicate(
            &mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
            Handle(p),
            Rights::MANAGE
        ),
        Err(Status::AccessDenied)
    );
    assert_eq!(KIND_MASK & Rights::MANAGE.0, 0);
}
