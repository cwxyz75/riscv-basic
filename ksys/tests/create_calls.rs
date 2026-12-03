//! `process_create` on the host (TS3c): the job it is charged to, every failure giving back what it took, the process it records.
use abi::rights::Rights;
use abi::status::Status;
use kcore::aspace::Vmos;
use kcore::frame::FrameDb;
use kcore::handle::HandleTable;
use kcore::ipc::{self, Quota};
use kcore::job::{JobId, Limits, Resource};
use kcore::pagetable::PageTable;
use kcore::Mm;
use ksys::{ProcState, UserState};

mod common;
use common::FakeMem;

struct W {
    us: UserState,
    jobs: kcore::job::Jobs,
    mm: Mm<FakeMem>,
    kernel: PageTable,
}

/// Process 1 is the creator; the "kernel" has one page table.
fn world(frames: usize) -> W {
    let mut mm = Mm {
        db: FrameDb::new(3000, frames),
        mem: FakeMem::default(),
    };
    let kernel = PageTable::new(&mut mm).unwrap();
    let mut us = UserState::new();
    let mut vmos = Vmos::new();
    let mut jobs = kcore::job::Jobs::new();
    let _ = &mut vmos;
    let first = ksys::process_create(&mut us, &mut mm, &mut jobs, &kernel, true, 0, 0, [0; 6]);
    // (no creator yet: process 0 does not exist)
    assert_eq!(first, Err(Status::BadState));
    // (the creator is process 1 and has its object, as every process does: its id is that object's koid, the first the registry issues)
    let mut creator = blank(&mut mm, &kernel, JobId::ROOT);
    let (_, obj, pid) = ipc::process_object_create_own_in(
        &mut us.objs,
        &mut creator.handles,
        false,
        &mut Quota {
            jobs: &mut jobs,
            job: Some(JobId::ROOT),
        },
    )
    .unwrap();
    assert_eq!(pid, 1);
    creator.obj = Some(obj);
    ksys::put_process(&mut us.procs, pid, creator);
    W {
        us,
        jobs,
        mm,
        kernel,
    }
}

fn blank(mm: &mut Mm<FakeMem>, kernel: &PageTable, job: JobId) -> ksys::Process {
    ksys::Process {
        live_tids: Default::default(),
        aspace: std::sync::Arc::new(klock::aslock::AsCell::new(
            1,
            kcore::aspace::AddressSpace::new(PageTable::new_with_kernel_half(mm, kernel).unwrap()),
        )),
        handles: kcore::fbox::FBox::try_new(HandleTable::new(64))
            .ok()
            .expect("a handle table"),
        tag: kcore::asid::AsTag { asid: 1, gen: 1 },
        vmos: Vec::new(),
        entry: 0,
        arg: 0,
        exit_code: None,
        kernel_end: None,
        exc_channel: None,
        start_sp: 0,
        obj: None,
        state: ProcState::Running,
        detached: false,
        killed: None,
        stopped: false,
        threads_alive: 0,
        job,
        stacks: Default::default(),
        stack_hint: 0,
        libsys: Default::default(),
    }
}

impl W {
    fn create(&mut self, ok: bool, a: [u64; 6]) -> Result<u64, Status> {
        ksys::process_create(
            &mut self.us,
            &mut self.mm,
            &mut self.jobs,
            &self.kernel,
            ok,
            1,
            abi::user::STACK_ARENA_BASE,
            a,
        )
    }
    fn used(&self, job: JobId, r: Resource) -> u64 {
        self.jobs.usage(job).unwrap().get(r)
    }
    fn job_handle(&mut self, job: JobId, rights: Rights) -> u64 {
        let p = self.us.procs.get_mut(&1).unwrap();

        ipc::job_object_create(
            &mut self.us.objs,
            &mut p.handles,
            job,
            rights,
            &mut Quota {
                jobs: &mut self.jobs,
                job: Some(JobId::ROOT),
            },
        )
        .unwrap()
        .0
    }
}

#[test]
fn a_process_is_made_in_the_created_state_and_charged() {
    let mut w = world(400);
    let (procs, pages, frames) = (
        w.used(JobId::ROOT, Resource::Processes),
        w.used(JobId::ROOT, Resource::Pages),
        w.jobs.kernel_frames(),
    );
    let h = w.create(true, [0; 6]).unwrap();
    let e = w.us.procs[&1].handles.get(abi::Handle(h)).unwrap();
    assert!(
        e.rights.contains(Rights::PROCESS),
        "the creator holds the process's authority"
    );
    let pid = *w.us.procs.keys().max().unwrap();
    assert_ne!(pid, 1);
    let p = &w.us.procs[&pid];
    assert_eq!(
        (p.state, p.detached, p.exit_code, p.threads_alive, p.job),
        (ProcState::Created, true, None, 0, JobId::ROOT)
    );
    assert_eq!(
        p.aspace.held_ref().table_pages(),
        0,
        "a new process holds no table but its root, charged as one kernel frame"
    );
    assert_eq!(w.used(JobId::ROOT, Resource::Processes), procs + 1);
    assert_eq!(
        (w.used(JobId::ROOT, Resource::Pages), w.jobs.kernel_frames()),
        (pages, frames + 1),
        "the root table is a kernel frame, not a page (T254)"
    );
}

/// T294: the kernel's record of a process is charged to its job as kernel bytes, with the process, and given back with it (`PROCESS_RECORD_BYTES`,
/// beside the bytes of the process object and its root table's frame, T254); a job with too little kernel memory refuses the process and keeps
/// nothing of it.
#[test]
fn a_process_record_is_charged_as_kernel_bytes_and_a_short_job_refuses_it() {
    let mut w = world(400);
    let kb = w.used(JobId::ROOT, Resource::KernelBytes);
    w.create(true, [0; 6]).unwrap();
    assert_eq!(
        w.used(JobId::ROOT, Resource::KernelBytes) - kb,
        kcore::job::PROCESS_RECORD_BYTES + kcore::ipc::OBJECT_BYTES + 4096,
        "the record, the object body and the root table"
    );
    // room for the record and the root table, but not the object body as well
    let tiny = w
        .jobs
        .create(
            JobId::ROOT,
            Limits {
                kernel_bytes: kcore::job::PROCESS_RECORD_BYTES + 4096,
                ..Limits::UNLIMITED
            },
        )
        .unwrap();
    let th = w.job_handle(tiny, Rights::JOB);
    assert_eq!(w.create(true, [th, 0, 0, 0, 0, 0]), Err(Status::Quota));
    assert_eq!(
        (
            w.used(tiny, Resource::Processes),
            w.used(tiny, Resource::Pages),
            w.used(tiny, Resource::KernelBytes)
        ),
        (0, 0, 0),
        "a refusal keeps nothing"
    );
    // and the root table alone is refused too: room for the record and the body, a byte short of the frame
    w.jobs
        .set_limits(
            tiny,
            Limits {
                kernel_bytes: kcore::job::PROCESS_RECORD_BYTES + kcore::ipc::OBJECT_BYTES + 4095,
                ..Limits::UNLIMITED
            },
        )
        .unwrap();
    let frames = w.jobs.kernel_frames();
    assert_eq!(w.create(true, [th, 0, 0, 0, 0, 0]), Err(Status::Quota));
    assert_eq!(
        (w.used(tiny, Resource::KernelBytes), w.jobs.kernel_frames()),
        (0, frames)
    );
}

/// The koid of the object a handle of process 1 names (what `object_get_info`'s HANDLE_BASIC reports).
fn koid_of(w: &W, h: u64) -> u64 {
    let entry =
        w.us.procs
            .get(&1)
            .unwrap()
            .handles
            .get(abi::Handle(h))
            .unwrap();
    w.us.objs.koid(entry.obj).unwrap()
}

/// KERNEL-V1-SPEC 3.3, OD158 (5): the process id is the process object's koid: the key the process is held under is the koid `object_get_info`'s HANDLE_BASIC reports for
/// the creator's handle to it, and the process's record names that object.
#[test]
fn a_created_process_s_id_is_its_objects_koid() {
    let mut w = world(400);
    let mut seen = Vec::new();
    for _ in 0..3 {
        // (objects of other kinds between: the ids are koids, not a count of processes)
        w.job_handle(JobId::ROOT, Rights::JOB);
        let h = w.create(true, [0; 6]).unwrap();
        let koid = koid_of(&w, h);
        let p = w.us.procs.get(&1).unwrap();
        let (obj, pid, _, _) =
            ipc::process_of(&w.us.objs, &p.handles, abi::Handle(h), Rights::NONE).unwrap();
        assert_eq!(pid, koid, "the object names its process by its own koid");
        let rec =
            w.us.procs
                .get(&koid)
                .expect("the process is held under its koid");
        assert_eq!(rec.obj, Some(obj), "and its record names that object");
        assert!(!seen.contains(&koid), "no two processes share an id");
        seen.push(koid);
    }
    assert_eq!(w.us.procs.len(), 4, "the creator and three more");
}

/// CNT1: a process id is never issued twice and never wraps; it is a koid, so the refusal is the koid admission's. One koid before the end a creation
/// still succeeds and gets that koid; after it every creation is NO_MEMORY, leaving nothing charged and nothing held.
#[test]
fn creation_at_the_koid_end_is_refused_and_leaves_nothing() {
    let mut w = world(400);
    w.create(true, [0; 6]).unwrap();
    w.us.objs.fast_forward_koid(u64::MAX - 1);
    let h = w.create(true, [0; 6]).unwrap();
    assert_eq!(koid_of(&w, h), u64::MAX - 1, "the last koid but one");
    assert!(w.us.procs.contains_key(&(u64::MAX - 1)));
    let snapshot = |w: &W| {
        (
            w.us.procs.len(),
            w.used(JobId::ROOT, Resource::Processes),
            w.used(JobId::ROOT, Resource::KernelBytes),
            w.used(JobId::ROOT, Resource::Objects),
            w.jobs.kernel_frames(),
        )
    };
    let before = snapshot(&w);
    for _ in 0..2 {
        assert_eq!(w.create(true, [0; 6]), Err(Status::NoMemory));
    }
    assert_eq!(
        snapshot(&w),
        before,
        "the refused creations made no process and every charge was given back"
    );
    assert_eq!(
        w.us.objs.next_koid(),
        u64::MAX,
        "the counter did not move past the end"
    );
}

#[test]
fn the_job_handle_is_checked_and_the_new_process_is_charged_to_that_job() {
    let mut w = world(400);
    assert_eq!(
        w.create(true, [0x999, 0, 0, 0, 0, 0]),
        Err(Status::BadHandle)
    );
    let ev = w.us.procs.get_mut(&1).unwrap();
    let e = ipc::event_create_in(
        &mut w.us.objs,
        &mut ev.handles,
        &mut Quota {
            jobs: &mut w.jobs,
            job: Some(JobId::ROOT),
        },
    )
    .unwrap();
    assert_eq!(w.create(true, [e.0, 0, 0, 0, 0, 0]), Err(Status::WrongType));
    let weak = w.job_handle(JobId::ROOT, Rights::INSPECT);
    assert_eq!(
        w.create(true, [weak, 0, 0, 0, 0, 0]),
        Err(Status::AccessDenied),
        "MANAGE is needed"
    );
    let child = w.jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let ch = w.job_handle(child, Rights::JOB);
    w.create(true, [ch, 0, 0, 0, 0, 0]).unwrap();
    assert_eq!(
        (
            w.used(child, Resource::Processes),
            w.used(child, Resource::Pages),
            w.used(child, Resource::KernelBytes)
        ),
        (
            1,
            0,
            kcore::job::PROCESS_RECORD_BYTES + kcore::ipc::OBJECT_BYTES + 4096
        )
    );
}

#[test]
fn every_failure_gives_back_what_it_took() {
    let mut w = world(400);
    let snapshot = |w: &W| {
        (
            w.used(JobId::ROOT, Resource::Processes),
            w.used(JobId::ROOT, Resource::Pages),
            w.us.procs.len(),
            w.mm.db.free_count(),
        )
    };
    let before = snapshot(&w);
    // the kernel half no longer matches its snapshot, or too many processes exist
    assert_eq!(w.create(false, [0; 6]), Err(Status::NoMemory));
    // the job's process limit, then its page limit (the second charge: the first is given back)
    let procs = w
        .jobs
        .create(
            JobId::ROOT,
            Limits {
                processes: 0,
                ..Limits::UNLIMITED
            },
        )
        .unwrap();
    let ph = w.job_handle(procs, Rights::JOB);
    let before2 = snapshot(&w);
    assert_eq!(w.create(true, [ph, 0, 0, 0, 0, 0]), Err(Status::Quota));
    let pages = w
        .jobs
        .create(
            JobId::ROOT,
            Limits {
                pages: 0,
                ..Limits::UNLIMITED
            },
        )
        .unwrap();
    let pgh = w.job_handle(pages, Rights::JOB);
    assert_eq!(w.create(true, [pgh, 0, 0, 0, 0, 0]), Err(Status::Quota));
    assert_eq!(
        (
            w.used(procs, Resource::Processes),
            w.used(pages, Resource::Processes),
            w.used(pages, Resource::Pages)
        ),
        (0, 0, 0)
    );
    // no object may be charged to the creator's job: the page table is freed again, the charges given back
    let none = w
        .jobs
        .create(
            JobId::ROOT,
            Limits {
                objects: 0,
                ..Limits::UNLIMITED
            },
        )
        .unwrap();
    let nh = w.job_handle(none, Rights::JOB);
    assert_eq!(w.create(true, [nh, 0, 0, 0, 0, 0]), Err(Status::Quota));
    assert_eq!(
        (
            w.used(none, Resource::Processes),
            w.used(none, Resource::Pages)
        ),
        (0, 0)
    );
    assert_eq!(snapshot(&w).2, before2.2);
    assert_eq!(
        snapshot(&w).3,
        before2.3,
        "the page table made for the refused process went back"
    );
    let _ = before;
}

#[test]
fn a_machine_out_of_frames_refuses_with_no_memory_and_charges_nothing() {
    // a database too small to give a page table: the charge is given back
    let mut w = world(8);
    while w.mm.db.alloc().is_some() {}
    let before = (
        w.used(JobId::ROOT, Resource::Processes),
        w.used(JobId::ROOT, Resource::Pages),
    );
    assert_eq!(w.create(true, [0; 6]), Err(Status::NoMemory));
    assert_eq!(
        (
            w.used(JobId::ROOT, Resource::Processes),
            w.used(JobId::ROOT, Resource::Pages)
        ),
        before
    );
}

// ---- AC4: every creating call names the job it charges, and a job's policy may deny a kind -------------------------------------------------------------
//
// One table over every creating call the host can run (the interrupt and device-tree calls are the kernel's: the suite's `every_creating_call_names_its_payer`
// runs them; the device-domain calls are in `iodomain_calls.rs`'s own table). Each row is run on a fresh machine where the caller (process 1) is in job A, and
// another job B exists with a MANAGE handle, a handle without MANAGE, a stale value and a handle of another kind.

mod payer {
    use super::*;
    use abi::syscall as nr;
    use kcore::job::Jobs;
    use kcore::pagetable::Perms;
    use ksys::{Ctx, Machine, PCtx};

    const REC: u64 = 0x50_0000;
    const CODE: u64 = 0x40_0000;
    const PHYS: u64 = 0x10_1000;
    const WINDOWS: [(u64, u64); 1] = [(0x10_1000, 0x10_2000)];

    struct NoTlb;
    impl Machine for NoTlb {
        fn shootdown_batch(
            &mut self,
            _: &klock::aslock::AsCell,
            _: &kcore::unmapbatch::UnmapBatch,
            _: bool,
        ) -> u64 {
            0
        }
    }

    /// The machine of one case: process 1 (the caller, in job `a`), process 2 (in job `b`, with code to run), the handles the cases pass.
    pub struct R {
        us: UserState,
        vmos: Vmos,
        pub jobs: Jobs,
        mm: Mm<FakeMem>,
        kernel: PageTable,
        sched: kcore::jobsched::JobSchedTable,
        pub a: JobId,
        pub b: JobId,
        /// Job handles in process 1: A with MANAGE, B with MANAGE, B without it.
        pub a_manage: u64,
        pub b_manage: u64,
        pub b_plain: u64,
        /// A handle of another kind, and a value that names nothing.
        pub wrong: u64,
        pub stale: u64,
        resource: u64,
        pager: u64,
        source: u64,
        process2: u64,
        /// The device windows `vmo_create_physical` is checked against (`WINDOWS`, or a larger table for a case that needs one).
        pub windows: &'static [(u64, u64)],
    }

    /// The calls of the table, by name.
    pub const CALLS: &[(&str, u64)] = &[
        ("channel_create", abi::deny::CHANNEL),
        ("socket_create", abi::deny::SOCKET),
        ("event_create", abi::deny::EVENT),
        ("port_create", abi::deny::PORT),
        ("vmo_create", abi::deny::VMO),
        ("vmo_create_large", abi::deny::VMO),
        ("vmo_create_child", abi::deny::VMO),
        ("vmo_create_physical", abi::deny::VMO),
        ("pager_create_vmo", abi::deny::VMO),
        ("process_create", abi::deny::PROCESS),
        ("job_create", abi::deny::JOB),
        ("pager_create", abi::deny::PAGER),
        ("memory_pressure_create", abi::deny::PRESSURE),
        // (no bit: the swap resource is made only from the root resource; the table checks the payer, and that no policy bit stops it)
        ("resource_swap", 0),
        ("thread_spawn", abi::deny::THREAD),
    ];

    fn process(mm: &mut Mm<FakeMem>, kernel: &PageTable, job: JobId, pid: u64) -> ksys::Process {
        ksys::Process {
            live_tids: Default::default(),
            aspace: std::sync::Arc::new(klock::aslock::AsCell::new(
                pid,
                kcore::aspace::AddressSpace::new(
                    PageTable::new_with_kernel_half(mm, kernel).unwrap(),
                ),
            )),
            handles: kcore::fbox::FBox::try_new(HandleTable::new(64))
                .ok()
                .expect("a handle table"),
            tag: kcore::asid::AsTag { asid: 1, gen: 1 },
            vmos: Vec::new(),
            entry: 0,
            arg: 0,
            exit_code: None,
            kernel_end: None,
            exc_channel: None,
            start_sp: 0,
            obj: None,
            state: ProcState::Running,
            detached: false,
            killed: None,
            stopped: false,
            threads_alive: 0,
            job,
            stacks: Default::default(),
            stack_hint: 0,
            libsys: Default::default(),
        }
    }

    fn q(jobs: &mut Jobs, job: JobId) -> Quota<'_> {
        Quota {
            jobs,
            job: Some(job),
        }
    }

    impl R {
        /// A machine where job B (a child of the root, as A is) has `deny_b` in its policy and A has `deny_a`.
        pub fn new(deny_a: u64, deny_b: u64) -> R {
            let mut mm = Mm {
                db: FrameDb::new(3000, 600),
                mem: FakeMem::default(),
            };
            let kernel = PageTable::new(&mut mm).unwrap();
            let mut jobs = Jobs::new();
            let lim = |d| Limits {
                deny: d,
                ..Limits::UNLIMITED
            };
            let a = jobs.create(JobId::ROOT, lim(deny_a)).unwrap();
            let b = jobs.create(JobId::ROOT, lim(deny_b)).unwrap();
            let mut us = UserState::new();
            ksys::put_process(&mut us.procs, 1, process(&mut mm, &kernel, a, 1));
            ksys::put_process(&mut us.procs, 2, process(&mut mm, &kernel, b, 2));
            let mut vmos = Vmos::new();
            // (the setup is charged to the root: it is not what the cases measure)
            let code = vmos.create(&mut jobs, 1);
            us.procs
                .get_mut(&2)
                .unwrap()
                .aspace
                .held_mut()
                .map_region(&mut vmos, CODE, 1, code, 0, Perms::RX.user())
                .unwrap();
            let rec = vmos.create(&mut jobs, 1);
            us.procs
                .get_mut(&1)
                .unwrap()
                .aspace
                .held_mut()
                .map_region(&mut vmos, REC, 1, rec, 0, Perms::RW.user())
                .unwrap();
            let mut r = R {
                us,
                vmos,
                jobs,
                mm,
                kernel,
                sched: kcore::jobsched::JobSchedTable::new(),
                a,
                b,
                a_manage: 0,
                b_manage: 0,
                b_plain: 0,
                wrong: 0,
                stale: 0xdead_beef_0000_0001,
                resource: 0,
                pager: 0,
                source: 0,
                process2: 0,
                windows: &WINDOWS,
            };
            r.a_manage = r.job_handle(a, Rights::JOB);
            r.b_manage = r.job_handle(b, Rights::JOB);
            r.b_plain = r.job_handle(b, Rights(Rights::JOB.0 & !Rights::MANAGE.0));
            let p = r.us.procs.get_mut(&1).unwrap();
            r.wrong = ipc::event_create_in(
                &mut r.us.objs,
                &mut p.handles,
                &mut q(&mut r.jobs, JobId::ROOT),
            )
            .unwrap()
            .0;
            r.resource = ipc::resource_object_create_in(
                &mut r.us.objs,
                &mut p.handles,
                &mut q(&mut r.jobs, JobId::ROOT),
            )
            .unwrap()
            .0;
            let id = r.vmos.create_in(&mut r.jobs, 4, JobId::ROOT).unwrap();
            r.source = ipc::vmo_object_create_in(
                &mut r.us.objs,
                &mut p.handles,
                id,
                &mut q(&mut r.jobs, JobId::ROOT),
            )
            .unwrap()
            .0;
            r.process2 = ipc::process_object_create_in(
                &mut r.us.objs,
                &mut p.handles,
                2,
                false,
                &mut q(&mut r.jobs, JobId::ROOT),
            )
            .unwrap()
            .0
             .0;
            // a pager of the caller's own (made through the call, with no policy in the way: the setup runs before a denial can matter, and is charged to the root)
            let root = r.root_handle();
            let (pg, _) =
                ksys::pager::pager_create(&mut r.us, &mut r.jobs, 1, [root, 0, 0, 0, 0, 0])
                    .unwrap();
            r.pager = pg;
            r
        }

        fn job_handle(&mut self, job: JobId, rights: Rights) -> u64 {
            self.jobs.retain(job);
            let p = self.us.procs.get_mut(&1).unwrap();
            ipc::job_object_create(
                &mut self.us.objs,
                &mut p.handles,
                job,
                rights,
                &mut q(&mut self.jobs, JobId::ROOT),
            )
            .unwrap()
            .0
        }

        /// A MANAGE handle to the root job (setup only: the kernel gives one to `init`).
        fn root_handle(&mut self) -> u64 {
            self.job_handle(JobId::ROOT, Rights::JOB)
        }

        pub fn used(&self, job: JobId, r: Resource) -> u64 {
            self.jobs.usage(job).unwrap().get(r)
        }

        /// Everything a refusal must leave alone: every job's usage, the object count, the caller's room for handles, the processes.
        pub fn fingerprint(&self) -> (Vec<kcore::job::Usage>, usize, usize, usize, u64) {
            let ids = [JobId::ROOT, self.a, self.b];
            (
                ids.iter().map(|&j| self.jobs.usage(j).unwrap()).collect(),
                self.us.objs.live(),
                self.us.procs.get(&1).unwrap().handles.room(),
                self.us.procs.len(),
                self.jobs.kernel_frames(),
            )
        }

        fn record(&mut self, words: &[u64]) {
            let bytes: Vec<u8> = words.iter().flat_map(|v| v.to_le_bytes()).collect();
            let p = self.us.procs.get_mut(&1).unwrap();
            kcore::usercopy::copy_to_user_in(
                p.aspace.held_mut(),
                &mut kcore::vmofam::Single::new(&mut self.mm, &mut self.vmos, &mut self.jobs),
                REC,
                &bytes,
            )
            .unwrap();
        }

        /// `vmo_create_physical(resource, pa, bytes, job)`, with the caller's resource.
        pub fn physical(&mut self, pa: u64, bytes: u64, job: u64) -> Result<(), Status> {
            let UserState { objs, procs, .. } = &mut self.us;
            let p = procs.get_mut(&1).unwrap();
            let cell = p.aspace.clone();
            let mut c = Ctx {
                objs,
                handles: &mut p.handles,
                job: self.a,
                aspace: cell.held_mut(),
                mem: &mut kcore::vmofam::Single::new(&mut self.mm, &mut self.vmos, &mut self.jobs),
                faults: ksys::Faults::default(),
                job_sched: &self.sched,
                windows: self.windows,
                defer_out: false,
                deferred: None,
            };
            ksys::vmo_call(
                nr::VMO_CREATE_PHYSICAL,
                [self.resource, pa, bytes, job, 0, 0],
                &mut c,
            )
            .expect("a call of the table")
            .map(|_| ())
            .map_err(|e| e.0)
        }

        /// Run the call `name` with the job argument `job` (for `job_create` the parent; for `thread_spawn`, which has none, ignored: the target process is in B).
        pub fn run(&mut self, name: &str, job: u64) -> Result<(), Status> {
            let status = |r: Option<ksys::Reply>| {
                r.expect("a call of the table").map(|_| ()).map_err(|e| e.0)
            };
            match name {
                "channel_create" | "socket_create" | "event_create" | "port_create" => {
                    let n = match name {
                        "channel_create" => nr::CHANNEL_CREATE,
                        "socket_create" => nr::SOCKET_CREATE,
                        "event_create" => nr::EVENT_CREATE,
                        _ => nr::PORT_CREATE,
                    };
                    let p = self.us.procs.get_mut(&1).unwrap();
                    let mut c = ksys::JobCtx {
                        o: ksys::ObjCtx {
                            objs: &mut self.us.objs,
                            handles: &mut p.handles,
                            job: self.a,
                            faults: ksys::Faults::default(),
                        },
                        jobs: &mut self.jobs,
                    };
                    let call = ksys::ledger_call_of(n, None).unwrap();
                    status(Some(ksys::ledger_call(call, [job, 0, 0, 0, 0, 0], &mut c)))
                }
                "vmo_create"
                | "vmo_create_large"
                | "vmo_create_physical"
                | "pager_create_vmo"
                | "job_create" => {
                    let (n, a) = match name {
                        "vmo_create" => (nr::VMO_CREATE, [4096, job, 0, 0, 0, 0]),
                        "vmo_create_large" => (
                            nr::VMO_CREATE,
                            [
                                abi::vmo_flags::LARGE_BLOCK_BYTES,
                                job,
                                abi::vmo_flags::LARGE,
                                0,
                                0,
                                0,
                            ],
                        ),
                        "vmo_create_physical" => (
                            nr::VMO_CREATE_PHYSICAL,
                            [self.resource, PHYS, 4096, job, 0, 0],
                        ),
                        "pager_create_vmo" => {
                            (nr::PAGER_CREATE_VMO, [self.pager, 1, 4096, 0, job, 0])
                        }
                        _ => {
                            self.record(&[u64::MAX; 8]);
                            (nr::JOB_CREATE, [job, REC, 64, 0, 0, 0])
                        }
                    };
                    let UserState { objs, procs, .. } = &mut self.us;
                    let p = procs.get_mut(&1).unwrap();
                    let cell = p.aspace.clone();
                    let mut c = Ctx {
                        objs,
                        handles: &mut p.handles,
                        job: self.a,
                        aspace: cell.held_mut(),
                        mem: &mut kcore::vmofam::Single::new(
                            &mut self.mm,
                            &mut self.vmos,
                            &mut self.jobs,
                        ),
                        faults: ksys::Faults::default(),
                        job_sched: &self.sched,
                        windows: self.windows,
                        defer_out: false,
                        deferred: None,
                    };
                    status(ksys::vmo_call(n, a, &mut c).or_else(|| ksys::job_call(n, a, &mut c)))
                }
                "vmo_create_child" | "memory_pressure_create" | "resource_swap" => {
                    let (n, a) = match name {
                        "vmo_create_child" => (
                            nr::VMO_CREATE_CHILD,
                            [self.source, 0, 4096, job, abi::child_flags::PRIVATE, 0],
                        ),
                        "memory_pressure_create" => {
                            (nr::MEMORY_PRESSURE_CREATE, [self.resource, job, 0, 0, 0, 0])
                        }
                        _ => (nr::RESOURCE_SWAP, [self.resource, job, 0, 0, 0, 0]),
                    };
                    let UserState { objs, procs, .. } = &mut self.us;
                    let mut m =
                        kcore::vmofam::Single::new(&mut self.mm, &mut self.vmos, &mut self.jobs);
                    let mut c = PCtx {
                        objs,
                        procs,
                        me: 1,
                        mem: &mut m,
                        machine: &mut NoTlb,
                    };
                    status(ksys::proc_call(n, a, &mut c))
                }
                "process_create" => ksys::process_create(
                    &mut self.us,
                    &mut self.mm,
                    &mut self.jobs,
                    &self.kernel,
                    true,
                    1,
                    abi::user::STACK_ARENA_BASE,
                    [job, 0, 0, 0, 0, 0],
                )
                .map(|_| ()),
                "pager_create" => {
                    ksys::pager::pager_create(&mut self.us, &mut self.jobs, 1, [job, 0, 0, 0, 0, 0])
                        .map(|_| ())
                }
                "thread_spawn" => {
                    self.record(&[CODE, 7, 0x1234, 0, 0, 0, 0]);
                    ksys::thread_spawn(
                        &mut self.us,
                        &mut kcore::vmofam::Single::new(
                            &mut self.mm,
                            &mut self.vmos,
                            &mut self.jobs,
                        ),
                        1,
                        10,
                        [self.process2, REC, 56, 0, 0, 0],
                    )
                    .map(|_| ())
                }
                other => panic!("no call {other}"),
            }
        }
    }
}

use payer::{CALLS, R};

/// What the call `name` charged to `job`: its objects (and, for a process, the process; for a thread, the thread).
fn charged(r: &R, job: JobId, name: &str) -> u64 {
    match name {
        "process_create" => r.used(job, Resource::Processes),
        "thread_spawn" => r.used(job, Resource::Threads),
        _ => r.used(job, Resource::Objects),
    }
}

#[test]
fn every_creating_call_names_its_payer_and_a_denied_kind_charges_nothing() {
    for &(name, kind) in CALLS {
        let has_job_arg = name != "thread_spawn";
        // job argument 0: the caller's own job pays (A), not the other job
        let mut r = R::new(0, 0);
        let (a0, b0) = (charged(&r, r.a, name), charged(&r, r.b, name));
        if name == "job_create" {
            // (a parent is named: 0 is no handle)
            assert_eq!(
                r.run(name, 0),
                Err(Status::BadHandle),
                "{name}: 0 names no parent"
            );
        } else if has_job_arg {
            assert_eq!(r.run(name, 0), Ok(()), "{name} with job 0");
            assert!(
                charged(&r, r.a, name) > a0,
                "{name}: 0 charges the caller's own job"
            );
            assert_eq!(charged(&r, r.b, name), b0, "{name}: and not the other job");
        }
        // the caller's own job by handle
        if has_job_arg {
            let mut r = R::new(0, 0);
            let (a0, b0) = (charged(&r, r.a, name), charged(&r, r.b, name));
            let h = r.a_manage;
            assert_eq!(r.run(name, h), Ok(()), "{name} with its own job's handle");
            assert!(charged(&r, r.a, name) > a0, "{name}: A is charged");
            assert_eq!(charged(&r, r.b, name), b0, "{name}: B is not");
        }
        // another job with MANAGE: that job is charged, the caller's is not
        let mut r = R::new(0, 0);
        let (a0, b0) = (charged(&r, r.a, name), charged(&r, r.b, name));
        let h = r.b_manage;
        assert_eq!(r.run(name, h), Ok(()), "{name} with another job's handle");
        assert!(
            charged(&r, r.b, name) > b0,
            "{name}: the named job is charged"
        );
        assert_eq!(
            charged(&r, r.a, name),
            a0,
            "{name}: the caller's job is not"
        );
        if !has_job_arg {
            continue; // thread_spawn charges the target process's job (B); it has no argument to vary
        }
        // the handle errors, in the order BAD_HANDLE, WRONG_TYPE, ACCESS_DENIED, with nothing charged or made
        for (label, pick, want) in [
            ("without MANAGE", 0, Status::AccessDenied),
            ("of another kind", 1, Status::WrongType),
            ("stale", 2, Status::BadHandle),
        ] {
            let mut r = R::new(0, 0);
            let h = [r.b_plain, r.wrong, r.stale][pick];
            let before = r.fingerprint();
            assert_eq!(
                r.run(name, h),
                Err(want),
                "{name} with a job handle {label}"
            );
            assert_eq!(r.fingerprint(), before, "{name} {label}: nothing changed");
        }
        // a denied kind: ACCESS_DENIED from the named job's policy, nothing charged or made (the caller's own job is not asked when another is named)
        if kind != 0 {
            let mut r = R::new(0, kind);
            let before = r.fingerprint();
            let h = r.b_manage;
            assert_eq!(
                r.run(name, h),
                Err(Status::AccessDenied),
                "{name}: B denies it"
            );
            assert_eq!(
                r.fingerprint(),
                before,
                "{name}: a denied create charged and made nothing"
            );
            // the caller's job denying it does not stop a create that names another job
            let mut r = R::new(kind, 0);
            let h = r.b_manage;
            assert_eq!(
                r.run(name, h),
                Ok(()),
                "{name}: A's policy does not bind a charge to B"
            );
            // and with job 0 it does (the caller's own job denies it)
            if name != "job_create" {
                let mut r = R::new(kind, 0);
                let before = r.fingerprint();
                assert_eq!(
                    r.run(name, 0),
                    Err(Status::AccessDenied),
                    "{name}: A denies it, job 0"
                );
                assert_eq!(r.fingerprint(), before, "{name}: nothing changed");
            }
            // another kind denied: this call is not affected (a policy is by kind)
            // (`pager_create` makes a pager and a channel: it is refused when either is denied)
            let extra = if name == "pager_create" {
                abi::deny::CHANNEL
            } else {
                0
            };
            let mut r = R::new(0, abi::deny::KNOWN & !kind & !extra);
            let h = r.b_manage;
            if name != "resource_swap" {
                assert_eq!(
                    r.run(name, h),
                    Ok(()),
                    "{name}: the other kinds' denial leaves it alone"
                );
            }
        }
    }
}

#[test]
fn a_thread_is_denied_by_its_process_s_job_and_charges_nothing() {
    let mut r = R::new(0, abi::deny::THREAD);
    let before = r.fingerprint();
    assert_eq!(r.run("thread_spawn", 0), Err(Status::AccessDenied));
    assert_eq!(
        r.fingerprint(),
        before,
        "the denied spawn charged and made nothing"
    );
    // a job that denies something else spawns threads
    let mut r = R::new(0, abi::deny::KNOWN & !abi::deny::THREAD);
    assert_eq!(r.run("thread_spawn", 0), Ok(()));
    assert_eq!(
        r.used(r.b, Resource::Threads),
        1,
        "the thread is charged to the process's job"
    );
    assert_eq!(r.used(r.a, Resource::Threads), 0, "not to the caller's");
    assert!(
        r.used(r.b, Resource::Objects) >= 1,
        "the thread's object is charged there too"
    );
}

/// KW1 (AC7): a physical VMO's page index is built in the call, a page at a time, so the range is capped: more than `MAX_PHYSICAL_PAGES` pages is TOO_BIG,
/// after the window check (a range outside every window is INVALID_ARGS however large) and before the creation policy and any charge.
#[test]
fn a_physical_vmo_over_its_page_limit_is_too_big_before_any_effect() {
    const BIG: [(u64, u64); 1] = [(0x4000_0000, 0x8000_0000)];
    let cap = abi::limits::MAX_PHYSICAL_PAGES;
    let mut r = R::new(0, 0);
    r.windows = &BIG;
    let before = r.fingerprint();
    assert_eq!(
        r.physical(0x4000_0000, (cap + 1) * 4096, 0),
        Err(Status::TooBig)
    );
    assert_eq!(r.fingerprint(), before, "nothing was charged or made");
    assert_eq!(
        r.physical(0x1000_0000, (cap + 1) * 4096, 0),
        Err(Status::InvalidArgs),
        "outside every window: the window first"
    );
    assert_eq!(
        r.physical(0x4000_0000, cap * 4096, 0),
        Ok(()),
        "at the limit"
    );
    // (before the creation policy: a job that denies VMOs is told the size first)
    let mut d = R::new(abi::deny::VMO, 0);
    d.windows = &BIG;
    assert_eq!(
        d.physical(0x4000_0000, (cap + 1) * 4096, 0),
        Err(Status::TooBig)
    );
    assert_eq!(d.physical(0x4000_0000, 4096, 0), Err(Status::AccessDenied));
}
