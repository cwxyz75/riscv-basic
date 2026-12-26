//! `process_create` on the host (TS3c): the job it is charged to, every failure giving back what it took, the process it records.
use abi::rights::Rights;
use abi::status::Status;
use kcore::aspace::Vmos;
use kcore::frame::FrameDb;
use kcore::ipc::{self, Quota};
use kcore::job::{JobId, Limits, Resource};
use kcore::pagetable::PageTable;
use kcore::Mm;
use ksys::{ProcState, UserState};

mod common;
use common::procs::{world, ProcWorld as W};
use common::FakeMem;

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
        let p = self.us.shared.procs.get(&1).unwrap();
        common::job_handle_in(
            &mut kcore::ipc::Kobjs::new(&self.us.shared.reg, &mut self.us.sec),
            p.handles.held_mut(),
            &mut self.jobs,
            job,
            rights,
        )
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
    let e = w.us.procs[&1]
        .handles
        .held_ref()
        .get(abi::Handle(h))
        .unwrap();
    assert!(
        e.rights.contains(Rights::PROCESS),
        "the creator holds the process's authority"
    );
    let pid = w.us.procs.keys().max().unwrap();
    assert_ne!(pid, 1);
    let p = &w.us.shared.procs[&pid];
    assert_eq!(
        (
            p.state(),
            p.detached,
            p.exit_code(),
            p.threads_alive(),
            p.job
        ),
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
        w.us.shared
            .procs
            .get(&1)
            .unwrap()
            .handles
            .held_ref()
            .get(abi::Handle(h))
            .unwrap();
    w.us.reg.koid(entry.obj).unwrap()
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
        let p = w.us.shared.procs.get(&1).unwrap();
        let (obj, pid, _, _) = ipc::process_of(
            &kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
            &p.handles,
            abi::Handle(h),
            Rights::NONE,
        )
        .unwrap();
        assert_eq!(pid, koid, "the object names its process by its own koid");
        let rec =
            w.us.shared
                .procs
                .get(&koid)
                .expect("the process is held under its koid");
        assert_eq!(rec.obj(), Some(obj), "and its record names that object");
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
    w.us.reg.fast_forward_koid(u64::MAX - 1);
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
        w.us.reg.next_koid(),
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
    let ev = w.us.shared.procs.get(&1).unwrap();
    let e = ipc::event_create_in(
        &mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
        ev.handles.held_mut(),
        &mut Quota::new(&mut w.jobs, kcore::job::Payer::unpoliced(JobId::ROOT)),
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
        ) -> usize {
            0
        }
    }

    /// The machine of one case: process 1 (the caller, in job `a`), process 2 (in job `b`, with code to run), the handles the cases pass.
    pub struct R {
        us: UserState,
        pub vmos: Vmos,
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
        /// A handle to a VMO that has a content size (a file), the source of `stream_create`, `vmo_create_view` and `vmo_create_maker` (STR15: it has no maker).
        pub file: u64,
        /// A File over `file` that nothing counts (STR20).
        pub filef: u64,
        process2: u64,
        /// A handle to process 3, in job B, made and not started, with code at `CODE` (for `process_start`).
        process3: u64,
        /// The device windows `vmo_create_physical` is checked against (`WINDOWS`, or a larger table for a case that needs one).
        pub windows: &'static [(u64, u64)],
    }

    /// The calls of the table, by name.
    pub const CALLS: &[(&str, u64)] = &[
        ("channel_create", abi::deny::CHANNEL),
        ("socket_create", abi::deny::SOCKET),
        ("event_create", abi::deny::EVENT),
        ("port_create", abi::deny::PORT),
        ("timer_create", abi::deny::TIMER),
        ("vmo_create", abi::deny::VMO),
        ("vmo_create_large", abi::deny::VMO),
        ("vmo_create_child", abi::deny::VMO),
        ("file_create", abi::deny::VMO),
        ("file_copy", abi::deny::VMO),
        ("vmo_create_maker", abi::deny::VMO),
        ("stream_create", abi::deny::STREAM),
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
        ksys::Process::new(
            ksys::ProcParts {
                aspace: std::sync::Arc::new(klock::aslock::AsCell::new(
                    pid,
                    kcore::aspace::AddressSpace::new(
                        PageTable::new_with_kernel_half(mm, kernel).unwrap(),
                    ),
                )),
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

    fn q(jobs: &mut Jobs, job: JobId) -> Quota<'_> {
        Quota::new(jobs, kcore::job::Payer::unpoliced(job))
    }

    impl R {
        /// A machine where job B (a child of the root, as A is) has `deny_b` in its policy and A has `deny_a`.
        pub fn new(deny_a: u64, deny_b: u64) -> R {
            R::build(deny_a, deny_b, 0)
        }

        /// A machine where job B is the child of a job P whose policy is `deny_p` (B's own is empty: the denial in force is P's, J10's union), and A is a
        /// child of the root with nothing denied. P is a child of the root.
        pub fn below(deny_p: u64) -> R {
            R::build(0, 0, deny_p)
        }

        fn build(deny_a: u64, deny_b: u64, deny_p: u64) -> R {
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
            let above_b = if deny_p == 0 {
                JobId::ROOT
            } else {
                jobs.create(JobId::ROOT, lim(deny_p)).unwrap()
            };
            let b = jobs.create(above_b, lim(deny_b)).unwrap();
            let mut us = UserState::new();
            // (the state's job heads are the ledger's, as the kernel shares them, JBO2)
            us.job_heads = jobs.heads_shared().clone();
            ksys::put_process(&us.shared.procs, 1, process(&mut mm, &kernel, a, 1));
            ksys::put_process(&us.shared.procs, 2, process(&mut mm, &kernel, b, 2));
            let p3 = process(&mut mm, &kernel, b, 3);
            p3.aspace
                .life()
                .force(kcore::procstate::CREATED, None, None);
            ksys::put_process(&us.shared.procs, 3, p3);
            let mut vmos = Vmos::new();
            // (the setup is charged to the root: it is not what the cases measure)
            for pid in [2, 3] {
                let code = vmos.create(&mut jobs, 1).id;
                let vr_code = vmos.vr(code);
                us.shared
                    .procs
                    .get(&pid)
                    .unwrap()
                    .aspace
                    .held_mut()
                    .map_region(&mut vmos, CODE, 1, vr_code, 0, Perms::RX.user())
                    .unwrap();
            }
            let rec = vmos.create(&mut jobs, 1).id;
            let vr_rec = vmos.vr(rec);
            us.shared
                .procs
                .get(&1)
                .unwrap()
                .aspace
                .held_mut()
                .map_region(&mut vmos, REC, 1, vr_rec, 0, Perms::RW.user())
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
                file: 0,
                filef: 0,
                process2: 0,
                process3: 0,
                windows: &WINDOWS,
            };
            r.a_manage = r.job_handle(a, Rights::JOB);
            r.b_manage = r.job_handle(b, Rights::JOB);
            r.b_plain = r.job_handle(b, Rights(Rights::JOB.0 & !Rights::MANAGE.0));
            let p = r.us.shared.procs.get(&1).unwrap();
            r.wrong = ipc::event_create_in(
                &mut kcore::ipc::Kobjs::new(&r.us.shared.reg, &mut r.us.sec),
                p.handles.held_mut(),
                &mut q(&mut r.jobs, JobId::ROOT),
            )
            .unwrap()
            .0;
            r.resource = ipc::resource_object_create_in(
                &mut kcore::ipc::Kobjs::new(&r.us.shared.reg, &mut r.us.sec),
                p.handles.held_mut(),
                &mut q(&mut r.jobs, JobId::ROOT),
            )
            .unwrap()
            .0;
            let id = r
                .vmos
                .create_in(&mut r.jobs, 4, JobId::ROOT, r.vmos.host_uids(1))
                .unwrap();
            r.source = ipc::vmo_object_create_in(
                &mut kcore::ipc::Kobjs::new(&r.us.shared.reg, &mut r.us.sec),
                p.handles.held_mut(),
                id,
                &mut q(&mut r.jobs, JobId::ROOT),
            )
            .unwrap()
            .0;
            let fid = r
                .vmos
                .create_in(&mut r.jobs, 4, JobId::ROOT, r.vmos.host_uids(1))
                .unwrap();
            let mut at = kcore::aspace::FileAt::NEW;
            while !r
                .vmos
                .set_content_size_step(&mut r.mm, &mut r.jobs, fid.id, 100, 1, &mut at)
                .unwrap()
            {}
            r.file = ipc::vmo_object_create_in(
                &mut kcore::ipc::Kobjs::new(&r.us.shared.reg, &mut r.us.sec),
                p.handles.held_mut(),
                fid,
                &mut q(&mut r.jobs, JobId::ROOT),
            )
            .unwrap()
            .0;
            // (STR20: a File over it that nothing counts, the source of `file_copy`)
            r.vmos.retain(fid.id).unwrap();
            r.filef = ipc::file_object_create(
                &mut kcore::ipc::Kobjs::new(&r.us.shared.reg, &mut r.us.sec),
                p.handles.held_mut(),
                (fid, 0),
                Rights::FILE,
                &mut q(&mut r.jobs, JobId::ROOT),
            )
            .unwrap()
            .0;
            r.process2 = ipc::process_object_create_in(
                &mut kcore::ipc::Kobjs::new(&r.us.shared.reg, &mut r.us.sec),
                p.handles.held_mut(),
                2,
                false,
                &mut q(&mut r.jobs, JobId::ROOT),
            )
            .unwrap()
            .0
             .0;
            r.process3 = ipc::process_object_create_in(
                &mut kcore::ipc::Kobjs::new(&r.us.shared.reg, &mut r.us.sec),
                p.handles.held_mut(),
                3,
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
            let p = self.us.shared.procs.get(&1).unwrap();
            super::common::job_handle_in(
                &mut kcore::ipc::Kobjs::new(&self.us.shared.reg, &mut self.us.sec),
                p.handles.held_mut(),
                &mut self.jobs,
                job,
                rights,
            )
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
                self.us.reg.live(),
                self.us
                    .shared
                    .procs
                    .get(&1)
                    .unwrap()
                    .handles
                    .held_ref()
                    .room(),
                self.us.procs.len(),
                self.jobs.kernel_frames(),
            )
        }

        fn record(&mut self, words: &[u64]) {
            let bytes: Vec<u8> = words.iter().flat_map(|v| v.to_le_bytes()).collect();
            let p = self.us.shared.procs.get(&1).unwrap();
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
            let UserState {
                shared,
                sec: objs_sec,
                ..
            } = &mut self.us;
            let ksys::Shared {
                reg: objs_reg,
                procs,
                ..
            } = &**shared;
            let objs = kcore::ipc::Kobjs::new(objs_reg, objs_sec);
            let p = procs.get(&1).unwrap();
            let cell = p.aspace.clone();
            let mut c = Ctx {
                objs,
                handles: ksys::Handles::new(&p.handles),
                job: self.a,
                aspace: cell.held_mut(),
                mem: &mut kcore::vmofam::Single::new(&mut self.mm, &mut self.vmos, &mut self.jobs),
                faults: ksys::Faults::default(),
                timer: Default::default(),
                job_sched: &self.sched,
                windows: self.windows,
                defer_out: false,
                deferred: None,
                lent: None,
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

        /// A call of the process and memory calls (`ksys::proc_call`: `vmo_create_child`, `file_copy`) with process 1's context: its first result.
        pub fn proc_n(&mut self, n: usize, a: [u64; 6]) -> Result<u64, Status> {
            let mut held = ksys::Spaces::every(&self.us.shared.procs).unwrap();
            let UserState {
                shared,
                sec: objs_sec,
                ..
            } = &mut self.us;
            let ksys::Shared {
                reg: objs_reg,
                procs,
                ..
            } = &**shared;
            let objs = kcore::ipc::Kobjs::new(objs_reg, objs_sec);
            let mut m = kcore::vmofam::Single::new(&mut self.mm, &mut self.vmos, &mut self.jobs);
            let mut c = PCtx {
                objs,
                procs,
                spaces: &mut held,
                me: 1,
                mem: &mut m,
                machine: &mut NoTlb,
            };
            match ksys::proc_call(n, a, &mut c).expect("handled") {
                Ok((h, _)) => Ok(h.expect("a handle")),
                Err((st, _, _)) => Err(st),
            }
        }

        /// STR15: a call of the VMO calls (`ksys::vmo_call`) with process 1's context: its first result.
        pub fn vmo_call(&mut self, n: usize, a: [u64; 6]) -> Result<u64, Status> {
            let UserState {
                shared,
                sec: objs_sec,
                ..
            } = &mut self.us;
            let ksys::Shared {
                reg: objs_reg,
                procs,
                ..
            } = &**shared;
            let objs = kcore::ipc::Kobjs::new(objs_reg, objs_sec);
            let p = procs.get(&1).unwrap();
            let cell = p.aspace.clone();
            let mut c = Ctx {
                objs,
                handles: ksys::Handles::new(&p.handles),
                job: self.a,
                aspace: cell.held_mut(),
                mem: &mut kcore::vmofam::Single::new(&mut self.mm, &mut self.vmos, &mut self.jobs),
                faults: ksys::Faults::default(),
                timer: Default::default(),
                job_sched: &self.sched,
                windows: self.windows,
                defer_out: false,
                deferred: None,
                lent: None,
            };
            ksys::vmo_call(n, a, &mut c)
                .expect("a VMO call")
                .map(|r| r.0.unwrap())
                .map_err(|e| e.0)
        }

        /// `vmo_create_maker(h, job)`: the maker's handle.
        pub fn create_maker(&mut self, h: u64, job: u64) -> Result<u64, Status> {
            let p = self.us.shared.procs.get(&1).unwrap();
            let mut mem = kcore::vmofam::Single::new(&mut self.mm, &mut self.vmos, &mut self.jobs);
            ksys::stream::create_maker_in(
                &mut kcore::ipc::Kobjs::new(&self.us.shared.reg, &mut self.us.sec),
                (&p.handles, self.a),
                &mut mem,
                &[h, job, 0, 0, 0, 0],
            )
            .map(|h| h.0)
        }

        /// `file_create(h, rights, 0)`: a File's handle.
        pub fn create_view(&mut self, h: u64, rights: u64) -> Result<u64, Status> {
            let p = self.us.shared.procs.get(&1).unwrap();
            let mut mem = kcore::vmofam::Single::new(&mut self.mm, &mut self.vmos, &mut self.jobs);
            ksys::stream::create_file_in(
                &mut kcore::ipc::Kobjs::new(&self.us.shared.reg, &mut self.us.sec),
                (&p.handles, self.a),
                &mut mem,
                &[h, rights, 0, 0, 0, 0],
            )
            .map(|h| h.0)
        }

        /// STR21: `process_map` of `h` anywhere into process 2 (a process of job B that nothing runs), `len` bytes from 0 with `flags`: the address.
        pub fn map_into(&mut self, h: u64, flags: u64) -> Result<u64, Status> {
            let p2 = self.process2;
            self.proc_n(
                nr::PROCESS_MAP,
                [p2, h, 0, 0, 4096, flags | abi::map_flags::ANYWHERE],
            )
        }

        /// `pager_create_vmo(pager, 1, bytes, flags, 0)`: the handle (the caller's own pager).
        pub fn pager_vmo(&mut self, bytes: u64, flags: u64) -> Result<u64, Status> {
            let pager = self.pager;
            self.vmo_call(nr::PAGER_CREATE_VMO, [pager, 1, bytes, flags, 0, 0])
        }

        /// The rights of process 1's handle `h`.
        pub fn rights_of(&self, h: u64) -> Rights {
            let p = self.us.shared.procs.get(&1).unwrap();
            ipc::resolve_entry(&p.handles, abi::Handle(h), Rights::NONE)
                .expect("a handle")
                .rights
        }

        /// The VMO, the object and the flags behind handle `h`.
        pub fn behind(&self, h: u64) -> (kcore::aspace::VmoRef, kcore::object::ObjId, u8) {
            let p = self.us.shared.procs.get(&1).unwrap();
            let k = ipc::vmo_or_file_of(
                &self.us.shared.reg,
                &p.handles,
                abi::Handle(h),
                Rights::NONE,
            )
            .unwrap();
            (k.vmo, k.obj, k.flags)
        }

        /// The object of the maker of the file behind `h`.
        pub fn maker_of(&self, h: u64) -> Option<kcore::object::ObjId> {
            self.vmos.file_server(self.behind(h).0.id)
        }

        /// The level NO_HOLDERS of the object behind `h`.
        pub fn level_of(&self, h: u64) -> bool {
            ipc::signals_of_object(&self.us.shared.reg, self.behind(h).1).unwrap()
                & abi::signals::NO_HOLDERS
                != 0
        }

        /// A new object (a **view**, counted as one, if `view`) on the VMO behind `of`, with a handle carrying exactly `rights`: a handle that has fewer rights than the file's own.
        pub fn other_object(&mut self, of: u64, rights: Rights, view: bool) -> u64 {
            let id = self.behind(of).0;
            let p = self.us.shared.procs.get(&1).unwrap();
            if view {
                // (STR18: the file's record is made by what first needs it: here, the view)
                self.vmos.file_rec_ensure(id.id, &mut 1).unwrap();
                assert!(self.vmos.file_out_add(id.id, kcore::aspace::Hold::NONE));
            }
            self.vmos.retain(id.id).unwrap();
            if view {
                ipc::file_object_create(
                    &mut kcore::ipc::Kobjs::new(&self.us.shared.reg, &mut self.us.sec),
                    p.handles.held_mut(),
                    (id, ipc::file_obj::COUNTED),
                    rights,
                    &mut q(&mut self.jobs, JobId::ROOT),
                )
            } else {
                ipc::vmo_object_create_flags(
                    &mut kcore::ipc::Kobjs::new(&self.us.shared.reg, &mut self.us.sec),
                    p.handles.held_mut(),
                    (id, 0),
                    rights,
                    &mut q(&mut self.jobs, JobId::ROOT),
                )
            }
            .unwrap()
            .0
        }

        /// An object on the VMO `vr` made with no handle (the call's `vmo_object_make`, holding one reference it takes here), not claimed.
        pub fn make_unpublished(&mut self, vr: kcore::aspace::VmoRef) -> kcore::object::ObjId {
            let p = self.us.shared.procs.get(&1).unwrap();
            self.vmos.retain(vr.id).unwrap();
            ipc::vmo_object_make(
                &mut kcore::ipc::Kobjs::new(&self.us.shared.reg, &mut self.us.sec),
                p.handles.held_mut(),
                vr,
                &mut q(&mut self.jobs, JobId::ROOT),
            )
            .unwrap()
        }

        /// `ksys::stream::claim` of an unpublished object.
        pub fn claim_object(
            &mut self,
            vr: kcore::aspace::VmoRef,
            obj: kcore::object::ObjId,
        ) -> Result<(), Status> {
            let mut mem = kcore::vmofam::Single::new(&mut self.mm, &mut self.vmos, &mut self.jobs);
            ksys::stream::claim(
                &mut kcore::ipc::Kobjs::new(&self.us.shared.reg, &mut self.us.sec),
                &mut mem,
                vr,
                obj,
                &mut 1,
            )
        }

        /// The flags of the VMO object `obj`.
        pub fn flags_of(&mut self, obj: kcore::object::ObjId) -> u8 {
            let mut seen = 0;
            ipc::vmo_flags_settled(
                &mut kcore::ipc::Kobjs::new(&self.us.shared.reg, &mut self.us.sec).view(),
                obj,
                |fl| {
                    seen = *fl;
                    false
                },
            );
            seen
        }

        /// What the kernel does when a handle-less object is released (`Kobjs::release`, then the cleanup of its body: `vmofam::release_vmo_object`).
        pub fn release_unpublished(&mut self, obj: kcore::object::ObjId) {
            let mut objs = kcore::ipc::Kobjs::new(&self.us.shared.reg, &mut self.us.sec);
            objs.release(obj);
            for body in objs.take_cleanups() {
                if let ipc::KObj::Vmo(id, flags) = body {
                    if flags & ipc::vmo_obj::SERVER != 0 {
                        self.vmos.file_unclaim(id.id, Some(obj));
                    }
                    let _ = self.vmos.release(&mut self.mm, &mut self.jobs, id.id);
                }
            }
        }

        /// A new object on the VMO `vr` with exactly `flags` and a handle carrying `rights` (a test's way to every flag combination; the VMO gets a reference).
        pub fn object_with_flags(
            &mut self,
            vr: kcore::aspace::VmoRef,
            flags: u8,
            rights: Rights,
        ) -> u64 {
            self.vmos.retain(vr.id).unwrap();
            let p = self.us.shared.procs.get(&1).unwrap();
            ipc::vmo_object_create_flags(
                &mut kcore::ipc::Kobjs::new(&self.us.shared.reg, &mut self.us.sec),
                p.handles.held_mut(),
                (vr, flags),
                rights,
                &mut q(&mut self.jobs, JobId::ROOT),
            )
            .unwrap()
            .0
        }

        /// The signals the object behind handle `h` asserts.
        pub fn signals_of(&self, h: u64) -> u32 {
            ipc::signals_of_object(&self.us.shared.reg, self.behind(h).1).unwrap()
        }

        /// `object_signal` on handle `h`.
        pub fn event_signal_on(&mut self, h: u64, clear: u32, set: u32) -> Result<(), Status> {
            let p = self.us.shared.procs.get(&1).unwrap();
            ipc::object_signal(
                &mut kcore::ipc::Kobjs::new(&self.us.shared.reg, &mut self.us.sec),
                &p.handles,
                abi::Handle(h),
                clear,
                set,
            )
        }

        /// A VMO of `pages` pages with no content size (not a file), and a handle to it.
        pub fn plain_vmo(&mut self, pages: u64) -> u64 {
            let id = self
                .vmos
                .create_in(&mut self.jobs, pages, JobId::ROOT, self.vmos.host_uids(1))
                .unwrap();
            let p = self.us.shared.procs.get(&1).unwrap();
            ipc::vmo_object_create_in(
                &mut kcore::ipc::Kobjs::new(&self.us.shared.reg, &mut self.us.sec),
                p.handles.held_mut(),
                id,
                &mut q(&mut self.jobs, JobId::ROOT),
            )
            .unwrap()
            .0
        }

        /// `socket_create` with both words of its arguments (T409), answering the two handles.
        pub fn socket_create_words(
            &mut self,
            first: u64,
            second: u64,
        ) -> Result<(u64, u64), Status> {
            let p = self.us.shared.procs.get(&1).unwrap();
            let mut c = ksys::JobCtx {
                o: ksys::ObjCtx {
                    objs: kcore::ipc::Kobjs::new(&self.us.shared.reg, &mut self.us.sec),
                    handles: ksys::Handles::new(&p.handles),
                    job: self.a,
                    faults: ksys::Faults::default(),
                    timer: Default::default(),
                },
                jobs: &mut self.jobs,
                lent: None,
            };
            let call = ksys::ledger_call_of(nr::SOCKET_CREATE, None).unwrap();
            ksys::ledger_call(call, [first, second, 0, 0, 0, 0], &mut c)
                .map(|(x, y)| (x.unwrap(), y.unwrap()))
                .map_err(|e| e.0)
        }

        /// Run the call `name` with the job argument `job` (for `job_create` the parent; for `thread_spawn`, which has none, ignored: the target process is in B).
        pub fn run(&mut self, name: &str, job: u64) -> Result<(), Status> {
            let status = |r: Option<ksys::Reply>| {
                r.expect("a call of the table").map(|_| ()).map_err(|e| e.0)
            };
            match name {
                "channel_create" | "socket_create" | "event_create" | "port_create"
                | "timer_create" => {
                    let n = match name {
                        "channel_create" => nr::CHANNEL_CREATE,
                        "socket_create" => nr::SOCKET_CREATE,
                        "event_create" => nr::EVENT_CREATE,
                        "timer_create" => nr::TIMER_CREATE,
                        _ => nr::PORT_CREATE,
                    };
                    let p = self.us.shared.procs.get(&1).unwrap();
                    let mut c = ksys::JobCtx {
                        o: ksys::ObjCtx {
                            objs: kcore::ipc::Kobjs::new(&self.us.shared.reg, &mut self.us.sec),
                            handles: ksys::Handles::new(&p.handles),
                            job: self.a,
                            faults: ksys::Faults::default(),
                            timer: Default::default(),
                        },
                        jobs: &mut self.jobs,
                        lent: None,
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
                    let UserState {
                        shared,
                        sec: objs_sec,
                        ..
                    } = &mut self.us;
                    let ksys::Shared {
                        reg: objs_reg,
                        procs,
                        ..
                    } = &**shared;
                    let objs = kcore::ipc::Kobjs::new(objs_reg, objs_sec);
                    let p = procs.get(&1).unwrap();
                    let cell = p.aspace.clone();
                    let mut c = Ctx {
                        objs,
                        handles: ksys::Handles::new(&p.handles),
                        job: self.a,
                        aspace: cell.held_mut(),
                        mem: &mut kcore::vmofam::Single::new(
                            &mut self.mm,
                            &mut self.vmos,
                            &mut self.jobs,
                        ),
                        faults: ksys::Faults::default(),
                        timer: Default::default(),
                        job_sched: &self.sched,
                        windows: self.windows,
                        defer_out: false,
                        deferred: None,
                        lent: None,
                    };
                    status(ksys::vmo_call(n, a, &mut c).or_else(|| ksys::job_call(n, a, &mut c)))
                }
                "vmo_create_child"
                | "file_copy"
                | "memory_pressure_create"
                | "resource_swap"
                | "process_self" => {
                    let file_h = self.filef;
                    let (n, a) = match name {
                        "file_copy" => (nr::FILE_COPY, [file_h, 0, 4096, job, 0, 0]),
                        "vmo_create_child" => (
                            nr::VMO_CREATE_CHILD,
                            [self.source, 0, 4096, job, abi::child_flags::PRIVATE, 0],
                        ),
                        "memory_pressure_create" => {
                            (nr::MEMORY_PRESSURE_CREATE, [self.resource, job, 0, 0, 0, 0])
                        }
                        "process_self" => (nr::PROCESS_SELF, [0; 6]),
                        _ => (nr::RESOURCE_SWAP, [self.resource, job, 0, 0, 0, 0]),
                    };
                    let mut held = ksys::Spaces::every(&self.us.shared.procs).unwrap();
                    let UserState {
                        shared,
                        sec: objs_sec,
                        ..
                    } = &mut self.us;
                    let ksys::Shared {
                        reg: objs_reg,
                        procs,
                        ..
                    } = &**shared;
                    let objs = kcore::ipc::Kobjs::new(objs_reg, objs_sec);
                    let mut m =
                        kcore::vmofam::Single::new(&mut self.mm, &mut self.vmos, &mut self.jobs);
                    let mut c = PCtx {
                        objs,
                        procs,
                        spaces: &mut held,
                        me: 1,
                        mem: &mut m,
                        machine: &mut NoTlb,
                    };
                    status(ksys::proc_call(n, a, &mut c))
                }
                "vmo_read_async" => {
                    let p = self.us.shared.procs.get(&1).unwrap();
                    let mut mem =
                        kcore::vmofam::Single::new(&mut self.mm, &mut self.vmos, &mut self.jobs);
                    ksys::aread::create_in(
                        &mut kcore::ipc::Kobjs::new(&self.us.shared.reg, &mut self.us.sec),
                        (&p.handles, self.a),
                        &mut mem,
                        (7, 3),
                        &[self.source, 0, 8, job, 0, 0],
                    )
                    .map(|_| ())
                }
                "file_create" => {
                    let p = self.us.shared.procs.get(&1).unwrap();
                    let mut mem =
                        kcore::vmofam::Single::new(&mut self.mm, &mut self.vmos, &mut self.jobs);
                    ksys::stream::create_file_in(
                        &mut kcore::ipc::Kobjs::new(&self.us.shared.reg, &mut self.us.sec),
                        (&p.handles, self.a),
                        &mut mem,
                        &[self.file, Rights::SAME.0.into(), job, 0, 0, 0],
                    )
                    .map(|_| ())
                }
                "vmo_create_maker" => {
                    let p = self.us.shared.procs.get(&1).unwrap();
                    let mut mem =
                        kcore::vmofam::Single::new(&mut self.mm, &mut self.vmos, &mut self.jobs);
                    ksys::stream::create_maker_in(
                        &mut kcore::ipc::Kobjs::new(&self.us.shared.reg, &mut self.us.sec),
                        (&p.handles, self.a),
                        &mut mem,
                        &[self.file, job, 0, 0, 0, 0],
                    )
                    .map(|_| ())
                }
                "stream_create" => {
                    let p = self.us.shared.procs.get(&1).unwrap();
                    let mut mem =
                        kcore::vmofam::Single::new(&mut self.mm, &mut self.vmos, &mut self.jobs);
                    ksys::stream::create_in(
                        &mut kcore::ipc::Kobjs::new(&self.us.shared.reg, &mut self.us.sec),
                        (&p.handles, self.a),
                        &mut mem,
                        &[self.file, abi::stream::READ, 0, job, 0, 0],
                    )
                    .map(|_| ())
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
                    ksys::thread_spawn_sections(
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
                "process_start" => {
                    // (process 3, in B, made and not started; no bootstrap channel, so the record names none)
                    self.record(&[CODE, 0x10_0000, 0, 0, abi::start_features::NO_BOOTSTRAP]);
                    ksys::process_start_sections(
                        &mut self.us,
                        &mut kcore::vmofam::Single::new(
                            &mut self.mm,
                            &mut self.vmos,
                            &mut self.jobs,
                        ),
                        &mut ksys::NoMap,
                        1,
                        [self.process3, REC, abi::start_record::BYTES as u64, 0, 0, 0],
                    )
                    .map(|_| ())
                }
                // (the channel is charged to the job of what it serves: process 2, in B; or the job `job` names)
                "process_exception_channel" => ksys::exception::exception_channel(
                    &mut self.us,
                    &mut self.jobs,
                    1,
                    ksys::exception::Target::Process(self.process2),
                )
                .map(|_| ()),
                "job_exception_channel" => ksys::exception::exception_channel(
                    &mut self.us,
                    &mut self.jobs,
                    1,
                    ksys::exception::Target::Job(job),
                )
                .map(|_| ()),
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

/// T409: `socket_create`'s second word names the job the second end is charged to (0 or the first word: the one job, the old call). The first word's checks come first, then the second's
/// (BAD_HANDLE, WRONG_TYPE, ACCESS_DENIED for a job handle without MANAGE, ACCESS_DENIED for a creation policy), and a refusal of the second leaves the first job charged nothing.
#[test]
fn a_socket_pairs_two_ends_are_charged_to_the_two_jobs_the_words_name() {
    // one end each
    let mut r = R::new(0, 0);
    let (a0, b0) = (
        r.used(r.a, Resource::Objects),
        r.used(r.b, Resource::Objects),
    );
    let (kb_a, kb_b) = (
        r.used(r.a, Resource::KernelBytes),
        r.used(r.b, Resource::KernelBytes),
    );
    let bm = r.b_manage;
    r.socket_create_words(0, bm)
        .expect("a pair across two jobs");
    assert_eq!(
        r.used(r.a, Resource::Objects),
        a0 + 1,
        "the caller's own job pays for the first end"
    );
    assert_eq!(
        r.used(r.b, Resource::Objects),
        b0 + 1,
        "the named job for the second"
    );
    assert_eq!(
        r.used(r.a, Resource::KernelBytes) - kb_a,
        r.used(r.b, Resource::KernelBytes) - kb_b,
        "the same bytes each: an end's body and its reserved page"
    );
    // the second word the same as the first, or 0: one job pays for both
    for (first, second) in [(bm, 0), (bm, bm)] {
        let mut r = R::new(0, 0);
        let (a0, b0) = (
            r.used(r.a, Resource::Objects),
            r.used(r.b, Resource::Objects),
        );
        r.socket_create_words(first, second)
            .expect("one job for both ends");
        assert_eq!(r.used(r.b, Resource::Objects), b0 + 2, "{first} {second}");
        assert_eq!(r.used(r.a, Resource::Objects), a0);
    }
    // the second word's errors, in the order of the first's, with nothing charged or made
    for (label, pick, want) in [
        ("without MANAGE", 0, Status::AccessDenied),
        ("of another kind", 1, Status::WrongType),
        ("stale", 2, Status::BadHandle),
    ] {
        let mut r = R::new(0, 0);
        let h = [r.b_plain, r.wrong, r.stale][pick];
        let before = r.fingerprint();
        assert_eq!(
            r.socket_create_words(0, h).err(),
            Some(want),
            "second word {label}"
        );
        assert_eq!(r.fingerprint(), before, "{label}: nothing changed");
    }
    // a second job that cannot pay for an end: the pair is refused, and the first job is charged nothing
    let mut r = R::new(0, 0);
    let a_before = (
        r.used(r.a, Resource::Objects),
        r.used(r.a, Resource::KernelBytes),
    );
    r.jobs
        .set_limits(
            r.b,
            kcore::job::Limits {
                objects: 0,
                ..kcore::job::Limits::UNLIMITED
            },
        )
        .unwrap();
    let bm = r.b_manage;
    assert_eq!(r.socket_create_words(0, bm).err(), Some(Status::Quota));
    assert_eq!(
        (
            r.used(r.a, Resource::Objects),
            r.used(r.a, Resource::KernelBytes)
        ),
        a_before,
        "the first job's charge was given back"
    );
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

// ---- T329: the creation policy is carried by the charge; every creating call of the table is refused by a job that denies its kind ------------------------
//
// The calls are enumerated from `abi::syscall::TABLE`, so a new call fails `every_creating_call_is_refused_by_a_job_that_denies_its_kind` until it is put in
// `makes` (a kind, an unpoliced charge, or nothing), and a creating one until a runner here refuses it. The denial is a parent's (J10: the union along the
// ancestors), and each refusal is ACCESS_DENIED with nothing charged or made.

/// What a call of the table makes.
#[derive(Clone, Copy, Debug)]
enum Makes {
    /// Objects of these kinds (`abi::deny` bits), charged to a job whose policy is asked: run here, on the host machine of `R`.
    Kind(u64),
    /// The same, run on the device-domain host (`common::iohost`).
    IoKind(u64),
    /// The same, made by the kernel's own code (no host model): the suite's row for the call's ACCESS_DENIED must name a test (`syscall-tests.tsv`).
    KernelKind(u64),
    /// An object no creation policy covers (SYSCALLS.md "Creation policies": a kind with no bit), charged through `Payer::unpoliced`.
    Unpoliced,
    /// No object.
    Nothing,
}

fn makes(call: &str) -> Option<Makes> {
    use abi::deny as d;
    use Makes::*;
    Some(match call {
        "channel_create" => Kind(d::CHANNEL),
        "socket_create" => Kind(d::SOCKET),
        "event_create" => Kind(d::EVENT),
        "port_create" => Kind(d::PORT),
        "timer_create" => Kind(d::TIMER),
        "vmo_create" | "vmo_create_child" | "vmo_create_physical" | "pager_create_vmo" => {
            Kind(d::VMO)
        }
        // (STR7: a view is a second object on a file's VMO, charged as one; STR1: a stream is an object of its own kind)
        "file_create" | "file_copy" | "vmo_create_maker" => Kind(d::VMO),
        "stream_create" => Kind(d::STREAM),
        "process_create" => Kind(d::PROCESS),
        // (AVR2: the read request is the one object that has a kind of its own and no creating call in the dispatcher's tables: the kernel's call makes it with `ksys::aread::create_in`)
        "vmo_read_async" => Kind(d::READ_REQUEST),
        "job_create" => Kind(d::JOB),
        "thread_spawn" | "process_start" => Kind(d::THREAD),
        "pager_create" => Kind(d::PAGER | d::CHANNEL),
        "memory_pressure_create" => Kind(d::PRESSURE),
        "process_exception_channel" | "job_exception_channel" => Kind(d::CHANNEL),
        "vmo_create_dma_in" => IoKind(d::VMO),
        "iodomain_create" => IoKind(d::DEVICE_DOMAIN),
        "iodomain_grant_vector" => IoKind(d::INTERRUPT),
        "interrupt_create" => KernelKind(d::INTERRUPT),
        "resource_dtb" => KernelKind(d::VMO),
        // (the swap resource: a derived grant; a process's own view of itself)
        "resource_swap" | "process_self" => Unpoliced,
        "debug_write"
        | "process_exit"
        | "thread_yield"
        | "debug_stat"
        | "handle_close"
        | "handle_duplicate"
        | "handle_replace"
        | "channel_write"
        | "channel_read"
        | "channel_reply"
        | "channel_call"
        | "channel_call_resume"
        | "object_signal"
        | "object_signal_peer"
        | "timer_set"
        | "timer_cancel"
        | "timer_take"
        | "object_signals"
        | "object_wait"
        | "object_get_info"
        | "object_set_name"
        | "vmo_read"
        | "vmo_read_result"
        | "vmo_write"
        | "vmo_commit"
        | "vmo_decommit"
        | "vmo_set_size"
        // (STR1, STR2: the file and grant calls make no object)
        | "vmo_set_content_size"
        | "stream_readv"
        | "stream_writev"
        | "stream_seek"
        | "stream_set_flags"
        | "pager_attach_grants"
        | "pager_grant"
        | "pager_revoke"
        | "pager_fail_grant"
        // (STR4: the pager's writeback failure makes no object)
        | "pager_writeback_fail"
        | "vmo_seal"
        | "process_map"
        | "process_unmap"
        | "process_kill"
        | "process_suspend"
        | "process_resume"
        | "process_protect"
        | "thread_exit"
        | "thread_interrupt"
        | "thread_set_sched"
        | "process_map_info"
        | "process_sync_icache"
        | "process_clone_region"
        | "process_clone_handles"
        | "thread_suspend"
        | "thread_resume"
        | "thread_read_state"
        | "thread_write_state"
        | "exception_resume"
        | "pager_supply"
        | "pager_fail"
        | "pager_query_dirty"
        | "pager_writeback_done"
        | "pager_writeback_begin"
        | "socket_write"
        | "socket_writev"
        | "socket_read"
        | "socket_readv"
        | "socket_shutdown"
        | "channel_set_capacity"
        | "socket_set_capacity"
        | "socket_set_watermark"
        | "port_bind"
        | "port_unbind"
        | "port_rearm"
        | "port_queue"
        | "port_wait_many"
        | "channel_reply_wait"
        | "job_set_limits"
        | "job_set_sched"
        | "job_kill"
        | "futex_wait"
        | "futex_wake"
        | "futex_lock_pi"
        | "futex_unlock_pi"
        | "futex_requeue"
        | "swap_attach"
        | "swap_done"
        | "job_set_nonpaged"
        | "system_set_placement"
        | "hart_set_online"
        | "hart_info"
        | "system_suspend"
        | "interrupt_ack"
        | "iodomain_map"
        | "iodomain_unmap"
        | "iodomain_destroy"
        | "iodomain_fault_read"
        | "interrupt_deliver_here" => Nothing,
        _ => return None,
    })
}

/// A call run with a parent's denial: its status, and whether nothing changed.
type Runner = fn(&str, u64) -> (Result<(), Status>, bool);

/// The kinds in `mask`, one bit each.
fn bits(mask: u64) -> impl Iterator<Item = u64> {
    (0..64).map(|i| 1u64 << i).filter(move |b| mask & b != 0)
}

/// `call` on the machine of `R`, charged to B (the job argument names B; the calls with none charge B through what they act on), where B's parent denies `deny`.
fn run_below(call: &str, deny: u64) -> (Result<(), Status>, bool) {
    let mut r = R::below(deny);
    let before = r.fingerprint();
    let h = r.b_manage;
    let got = r.run(call, h);
    (got, r.fingerprint() == before)
}

mod io_runner {
    use super::*;
    use crate::common::iohost::{Host, IoMem};
    use crate::common::BASE;
    use abi::syscall as nr;

    /// A job made by `job_create` under `parent` (a handle), with the whole record and the creation policy `deny`: a MANAGE handle.
    fn job_under(h: &mut Host<'_>, parent: u64, deny: u64) -> u64 {
        let mut words = vec![kcore::job::UNLIMITED; 8];
        words.extend([0, 0, 0, 0, deny]);
        let bytes: Vec<u8> = words.iter().flat_map(|v| v.to_le_bytes()).collect();
        h.w.poke(BASE, &bytes);
        h.ok(nr::JOB_CREATE, [parent, BASE, 104, 0, 0, 0])
            .0
            .unwrap()
    }

    /// `call` on the device-domain host, charged to B (a job below P, whose policy is `deny`): the status, and whether nothing changed.
    pub fn run_below(call: &str, deny: u64) -> (Result<(), Status>, bool) {
        let mem = IoMem::default();
        let mut h = Host::new(&mem);
        let res = h.resource();
        let root = h.root_job(Rights::JOB);
        let p = job_under(&mut h, root, deny);
        let b = job_under(&mut h, p, 0);
        // (a grant needs a domain of B's: made before the snapshot, while the policy is P's own business)
        let dom = if call == "iodomain_grant_vector" {
            h.ok(nr::IODOMAIN_CREATE, [res, 1, b, 0, 0, 0]).0.unwrap()
        } else {
            0
        };
        h.settle();
        let jb = h.job_of(b);
        let snap = |h: &Host<'_>| {
            (
                h.w.jobs.usage(JobId::ROOT).unwrap(),
                h.w.jobs.usage(jb).unwrap(),
                h.w.objs.live(),
                h.w.jobs.kernel_frames(),
            )
        };
        let before = snap(&h);
        let (n, a) = match call {
            "vmo_create_dma_in" => (nr::VMO_CREATE_DMA_IN, [res, 1, b, 0, 0, 0]),
            "iodomain_create" => (nr::IODOMAIN_CREATE, [res, 2, b, 0, 0, 0]),
            "iodomain_grant_vector" => (nr::IODOMAIN_GRANT_VECTOR, [dom, 0, 0, 0, 0, 0]),
            other => panic!("no device-domain call {other}"),
        };
        let got = h.call(n, a).map(|_| ()).map_err(|e| e.0);
        (got, snap(&h) == before)
    }
}

#[test]
fn every_creating_call_is_refused_by_a_job_that_denies_its_kind() {
    let tsv = include_str!("../../docs/reference/syscall-tests.tsv");
    let mut unknown = Vec::new();
    let mut creating = 0;
    for &(name, _) in abi::syscall::TABLE {
        let call = name.to_ascii_lowercase();
        let Some(m) = makes(&call) else {
            unknown.push(call);
            continue;
        };
        let run: Runner = match m {
            Makes::Kind(_) => run_below,
            Makes::IoKind(_) => io_runner::run_below,
            Makes::KernelKind(k) => {
                // (the kernel's own code: the suite refuses it, and the table of errors says which test)
                assert!(k & abi::deny::KNOWN == k && k != 0, "{call}: a kind");
                let row = tsv
                    .lines()
                    .find(|l| l.starts_with(&format!("{call}\tACCESS_DENIED\t")))
                    .unwrap_or_else(|| panic!("{call}: no ACCESS_DENIED row in syscall-tests.tsv"));
                // (the row's test is the policy's: ACCESS_DENIED is also a job handle without MANAGE)
                assert!(
                    row.ends_with("\ta_job_policy_denies_a_kind_to_the_job_and_below"),
                    "{call}: its ACCESS_DENIED row is not the policy's test: {row}"
                );
                creating += 1;
                continue;
            }
            Makes::Unpoliced => {
                // (no bit stops it: every kind denied above B, and it is made)
                // (`process_self` is the caller's own view: its job, A, denies every kind)
                let got = if call == "process_self" {
                    R::new(abi::deny::KNOWN, 0).run(&call, 0)
                } else {
                    run_below(&call, abi::deny::KNOWN).0
                };
                assert_eq!(got, Ok(()), "{call}: no policy bit refuses it");
                continue;
            }
            Makes::Nothing => continue,
        };
        let kinds = match m {
            Makes::Kind(k) | Makes::IoKind(k) => k,
            _ => unreachable!(),
        };
        creating += 1;
        // every kind the call makes, denied by B's parent alone: refused, and nothing charged or made
        for k in bits(kinds) {
            let (got, same) = run(&call, k);
            assert_eq!(
                got,
                Err(Status::AccessDenied),
                "{call}: B's parent denies {k:#x}"
            );
            assert!(same, "{call}: the refused create charged or made something");
        }
        // every other kind denied: made (the refusal was the kind's; the device-domain host makes B with `job_create` under P, and a grant's domain needs its kind)
        let setup = match (m, call.as_str()) {
            (Makes::IoKind(_), "iodomain_grant_vector") => {
                abi::deny::JOB | abi::deny::DEVICE_DOMAIN
            }
            (Makes::IoKind(_), _) => abi::deny::JOB,
            _ => 0,
        };
        let (got, _) = run(&call, abi::deny::KNOWN & !kinds & !setup);
        assert_eq!(
            got,
            Ok(()),
            "{call}: the other kinds' denial leaves it alone"
        );
    }
    assert!(
        unknown.is_empty(),
        "calls of abi::syscall::TABLE that `makes` does not classify (a creating call needs a kind and a runner here): {unknown:?}"
    );
    assert_eq!(creating, 27, "the creating calls");
}

/// The code lines (a comment, whole or trailing, taken off) of every `.rs` file under `dirs` (relative to the workspace), by path relative to the workspace.
fn code_lines(dirs: &[&str]) -> Vec<(String, Vec<String>)> {
    let root = std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/.."));
    let mut stack: Vec<std::path::PathBuf> = dirs.iter().map(|d| root.join(d)).collect();
    let mut out = Vec::new();
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).unwrap() {
            let path = e.unwrap().path();
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            if path.extension().is_none_or(|x| x != "rs") {
                continue;
            }
            assert!(out.len() < 2000, "a bound on the walk");
            let text = std::fs::read_to_string(&path).unwrap();
            let lines = text
                .lines()
                .map(|l| l.split("//").next().unwrap_or("").to_string())
                .collect();
            let rel = path
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            out.push((rel, lines));
        }
    }
    out.sort();
    out
}

/// The files of `files` with lines that `hit` holds for, and how many.
fn count(files: &[(String, Vec<String>)], hit: impl Fn(&str) -> bool) -> Vec<(String, usize)> {
    files
        .iter()
        .map(|(f, ls)| (f.clone(), ls.iter().filter(|l| hit(l)).count()))
        .filter(|&(_, n)| n > 0)
        .collect()
}

fn listed(want: &[(&str, usize)]) -> Vec<(String, usize)> {
    want.iter().map(|&(f, n)| (f.to_string(), n)).collect()
}

/// T329: a charge no policy covers is made only where SYSCALLS.md "Creation policies" says (the kernel's own objects, charged to the root; `process_self`'s
/// view; the exception room and the thread object the kernel makes for an exception; the swap resource). A new unpoliced payer in the kernel's code (by any
/// spelling that names `unpoliced`) fails this until it is listed here and there.
#[test]
fn every_unpoliced_charge_is_a_listed_one() {
    let files = code_lines(&["kernel/src", "ksys/src", "kcore/src"]);
    assert_eq!(
        count(&files, |l| l.contains("unpoliced")),
        listed(&[
            ("kcore/src/job.rs", 1), // (the definition)
            ("kernel/src/user/kobjects.rs", 4),
            ("kernel/src/user/loader.rs", 3),
            ("kernel/src/user/mod.rs", 1), // (JBO1: `fresh_state` charges the root job's one object to the root, `ksys::roots::make_root_job_in`)
            ("kernel/src/user/timers.rs", 1), // (the boot self-test's timer in the kernel's own table: `probe::make`, charged to the root; `timer_create` itself is policed)
            ("ksys/src/exception.rs", 2),
            ("ksys/src/proc.rs", 2),
            ("ksys/src/roots.rs", 1), // (JBO1: the root job's one object, made once at boot, the kernel's own, charged to the root)
        ]),
        "the unpoliced charges of the kernel's code"
    );
}

/// T329: nothing in the syscall layer or the kernel makes or charges an object, a thread or a process around a payer: the object charge is `ipc::Quota`'s
/// alone (no uncharged quota, no convenience maker, no registry insert, no raw object charge outside kcore's `ipc`), and the thread and process counts are
/// charged only by `ksys::charge_thread`, `process_create`'s charge (both behind a payer) and the kernel's loader (the first process, the root's).
#[test]
fn no_object_thread_or_process_is_charged_around_a_payer() {
    let files = code_lines(&["kernel/src", "ksys/src"]);
    let makers = [
        "Quota::uncharged(",
        "ipc::channel_create(",
        "ipc::event_create(",
        "ipc::socket_create(",
        "ipc::port_create(",
        "ipc::vmo_object_create(",
        "ipc::process_object_create(",
        "ipc::thread_object_create(",
        "create_charged(",
        "create_promised(",
        "objs.create(",
        "objs.create_in(",
    ];
    assert_eq!(
        count(&files, |l| makers.iter().any(|m| l.contains(m))),
        listed(&[]),
        "an object made around ipc::Quota"
    );
    assert_eq!(
        count(&files, |l| l.contains("charge(")
            && l.contains("Resource::Objects")),
        listed(&[]),
        "an object count charged around ipc::Quota"
    );
    assert_eq!(
        count(&files, |l| l.contains("charge(")
            && (l.contains("Resource::Threads")
                || l.contains("Resource::Processes"))),
        listed(&[("kernel/src/user/loader.rs", 1), ("ksys/src/create.rs", 1)]),
        "a thread or process count charged around its payer"
    );
    // (LGS2: the thread count is charged with the thread's record and stack in one step, kcore's `Jobs::charge_thread`, which only
    // `ksys::charge_thread` calls, behind its payer)
    assert_eq!(
        count(&files, |l| l.contains(".charge_thread(")),
        listed(&[("ksys/src/thread.rs", 1)]),
        "a thread charged around ksys::charge_thread"
    );
}

/// T329: the thread charge asks the policy again: a payer admitted for THREAD before the job (or a job above it) denied threads is refused at the charge,
/// with nothing charged.
#[test]
fn the_thread_charge_asks_the_policy_again() {
    let mut jobs = kcore::job::Jobs::new();
    let p = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let j = jobs.create(p, Limits::UNLIMITED).unwrap();
    let payer = jobs.admit(j, abi::deny::THREAD).unwrap();
    jobs.set_limits(
        p,
        Limits {
            deny: abi::deny::THREAD,
            ..Limits::UNLIMITED
        },
    )
    .unwrap();
    let before = (jobs.usage(j).unwrap(), jobs.kernel_frames());
    assert_eq!(
        ksys::charge_thread(&mut jobs, payer),
        Err(kcore::job::JobError::Denied)
    );
    assert_eq!((jobs.usage(j).unwrap(), jobs.kernel_frames()), before);
}

/// The ledger as the kernel's memory section holds it once reached (`Session::jobs_mm`): inside the ledger's gate from the first use to the end
/// (LGS3: no lock; the section's `FRAME`, held beside it, is what the host's order oracle, `kcore::order`, panics at an object's take under).
struct KeptJobs<'a> {
    jobs: &'a kcore::job::Jobs,
}

impl kcore::job::JobsAt for KeptJobs<'_> {
    fn ledger(&mut self) -> &kcore::job::Jobs {
        self.jobs
    }

    fn heads(&self) -> &kcore::jobhead::JobHeads {
        self.jobs.heads()
    }

    fn machine(&self) -> &kcore::machine::Machine {
        self.jobs.machine()
    }

    fn processes(&self, id: kcore::job::JobId) -> u64 {
        self.jobs.processes(id)
    }
}

/// OSP4 part 2 (charge-then-publish): `process_create` as the kernel ran it, with its memory section's ledger and frames held across the whole
/// call, takes the payer's handle and the new process's object under `FRAME` (and inside the ledger's gate), and the order oracle panics; the kernel's three steps,
/// the memory locks held for the build alone, pass and make the process.
#[test]
fn process_create_takes_its_objects_with_no_memory_lock_held() {
    let mut w = world(400);
    let before = w.us.procs.len();
    let bad = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _frame = kcore::order::hold(kcore::order::After::Frame);
        let mut jobs = KeptJobs { jobs: &w.jobs };
        ksys::process_create(
            &mut w.us,
            &mut w.mm,
            &mut jobs,
            &w.kernel,
            true,
            1,
            abi::user::STACK_ARENA_BASE,
            [0; 6],
        )
    }));
    let msg = bad
        .err()
        .and_then(|e| e.downcast::<String>().ok())
        .map(|m| *m)
        .unwrap_or_default();
    // (LGS3: the job's lock, which the charge step takes for the room in the job's index, is the first take under `FRAME` now; an object's
    // slot lock follows it. Either is the oracle's report of the shape)
    assert!(
        msg.contains("slot lock") || msg.contains("Job taken while this thread holds Frame"),
        "an object or a job's lock taken under the section's FRAME panics with the oracle's report: {msg:?}"
    );
    // (the kernel's shape: the charge and the publish reach the ledger a use at a time, the build holds the section)
    let mut w = world(400);
    let payer = ksys::process_create_charge(&mut w.us, &mut w.jobs, true, 1, [0; 6]).unwrap();
    let built = {
        let _frame = kcore::order::hold(kcore::order::After::Frame);
        let mut jobs = KeptJobs { jobs: &w.jobs };
        ksys::process_create_build(
            &mut w.us,
            &mut w.mm,
            &mut jobs,
            &w.kernel,
            payer,
            abi::user::STACK_ARENA_BASE,
        )
        .unwrap()
    };
    let mm = &mut w.mm;
    let h = ksys::process_create_publish(
        &mut w.us,
        &mut w.jobs,
        &mut |t| PageTable::destroy_user(t, mm),
        1,
        built,
    );
    assert!(h.is_ok(), "the three steps make the process: {h:?}");
    assert_eq!(w.us.procs.len(), before + 1);
}

// ---- STR15: the file maker is claimed explicitly ----------------------------------------------------------------------------------------------------

/// `pager_create_vmo` makes the object, claims the file and then publishes the handle: when the call returns, the file's maker is that object and the level is up (the count is 0), with no
/// `vmo_set_content_size` ever. Its handle can wait (WAIT, on a new object handed to its caller alone) and cannot be sent (no TRANSFER, STR22).
#[test]
fn a_file_vmo_is_claimed_at_creation_and_its_handle_can_wait() {
    let mut r = R::new(0, 0);
    let h = r.pager_vmo(100, 0).unwrap();
    assert_eq!(r.rights_of(h), Rights::PAGER_FILE);
    assert!(r.rights_of(h).contains(Rights::WAIT));
    let (_, obj, flags) = r.behind(h);
    assert_eq!(flags, ipc::vmo_obj::SERVER | ipc::vmo_obj::NO_HOLDERS);
    assert_eq!(
        r.maker_of(h),
        Some(obj),
        "the maker is the object the call made"
    );
    assert!(
        r.level_of(h),
        "the level is up: nothing outside holds the file"
    );
    // (a view lowers it: the count is read under the maker's `OBJ`)
    let view = r.create_view(h, Rights::SAME.0.into()).unwrap();
    assert!(!r.level_of(h));
    assert_eq!(
        r.maker_of(view),
        Some(obj),
        "the view's file has the same maker"
    );
}

/// STR22: every VMO `pager_create_vmo` makes is a file VMO, and its one flag is WRITER_PAYS. The bits of the variants that went (RESIZABLE 1, the file bit 8, the dirty-trap bit 16) and any other bit are
/// INVALID_ARGS, alone and with WRITER_PAYS, and **nothing is made** (no object, no handle, no charge); flags 0 and WRITER_PAYS succeed and the handle has `Rights::PAGER_FILE`, which has no TRANSFER.
#[test]
fn pager_create_vmo_takes_only_writer_pays_and_its_handle_cannot_be_sent() {
    let mut r = R::new(0, 0);
    let before = r.fingerprint();
    // (RESIZABLE, then the bits of FILE and the dirty trap by value: the names are gone from the ABI; then an unassigned bit and the top bit)
    for bad in [1u64, 8, 16, 1 | 8 | 16, 4, 64, 1 << 20, 1 << 63] {
        for with_payer in [0, abi::vmo_flags::WRITER_PAYS] {
            assert_eq!(
                r.pager_vmo(100, bad | with_payer),
                Err(Status::InvalidArgs),
                "flags {:#x}",
                bad | with_payer
            );
            assert_eq!(
                r.fingerprint(),
                before,
                "flags {:#x}: nothing made",
                bad | with_payer
            );
        }
    }
    // (the content size past the user limit is INVALID_ARGS too, and makes nothing)
    assert_eq!(r.pager_vmo(abi::user::TOP + 1, 0), Err(Status::InvalidArgs));
    assert_eq!(r.fingerprint(), before);
    for flags in [0, abi::vmo_flags::WRITER_PAYS] {
        let h = r.pager_vmo(100, flags).unwrap();
        let rights = r.rights_of(h);
        assert_eq!(rights, Rights::PAGER_FILE, "flags {flags:#x}");
        assert!(!rights.contains(Rights::TRANSFER), "it cannot be sent");
        assert!(rights.contains(Rights::DUPLICATE) && rights.contains(Rights::WAIT));
        // (a file VMO: the largest size, the content size the call named, the writer pays as asked)
        let (vmo, ..) = r.behind(h);
        assert_eq!(r.vmos.pages(vmo.id), Some(abi::user::TOP / 4096));
        assert_eq!(r.vmos.file_content(vmo.id).map(|c| c.0), Some(100));
        assert_eq!(
            r.vmos.is_writer_pays(vmo.id),
            flags == abi::vmo_flags::WRITER_PAYS
        );
        assert!(r.vmos.is_pager(vmo.id));
    }
}

/// STR22 (H3's one more widening): a File over a **pager's** VMO may carry TRANSFER though the maker's handle has none (a server sends Files, never the VMO), and `SAME` gives it;
/// the widening is for the pager's VMO alone: a handle to an ordinary VMO that lacks TRANSFER makes no File that has it (naming TRANSFER is ACCESS_DENIED, `SAME` yields none).
#[test]
fn a_file_over_a_pagers_vmo_may_be_sent_but_over_an_ordinary_vmo_only_if_its_handle_may() {
    let mut r = R::new(0, 0);
    let transfer = u64::from(Rights::TRANSFER.0);
    let same = u64::from(Rights::SAME.0);
    let pv = r.pager_vmo(100, 0).unwrap();
    assert!(!r.rights_of(pv).contains(Rights::TRANSFER));
    let f = r
        .create_view(pv, transfer | u64::from(Rights::READ.0))
        .unwrap();
    assert!(r.rights_of(f).contains(Rights::TRANSFER), "named");
    let f = r.create_view(pv, same).unwrap();
    assert!(r.rights_of(f).contains(Rights::TRANSFER), "SAME");
    // (an ordinary VMO, its handle narrowed to lack TRANSFER)
    let plain = r.plain_vmo(1);
    let narrow = r.other_object(plain, Rights(Rights::VMO.0 & !Rights::TRANSFER.0), false);
    assert_eq!(
        r.create_view(narrow, transfer | u64::from(Rights::READ.0)),
        Err(Status::AccessDenied),
        "naming TRANSFER the handle lacks"
    );
    let f = r.create_view(narrow, same).unwrap();
    assert!(!r.rights_of(f).contains(Rights::TRANSFER), "SAME: none");
    // (and the one with TRANSFER makes a File with it)
    let f = r.create_view(plain, same).unwrap();
    assert!(r.rights_of(f).contains(Rights::TRANSFER));
}

/// `vmo_create_maker`: the errors in order, nothing made on any of them, the claim, and the handle's rights (the source's and WAIT, COMMIT kept for a RESERVE source).
#[test]
fn vmo_create_maker_claims_a_file_with_the_sources_rights_and_wait() {
    let mut r = R::new(0, 0);
    let file = r.file;
    let ro = |r: &R| r.fingerprint();
    // BAD_HANDLE, WRONG_TYPE, then ACCESS_DENIED: no RESIZE, no DUPLICATE, a view with both (a view is outside by definition)
    assert_eq!(r.create_maker(0xdead_beef, 0), Err(Status::BadHandle));
    let wrong = r.wrong;
    assert_eq!(r.create_maker(wrong, 0), Err(Status::WrongType));
    let no_resize = r.other_object(
        file,
        Rights(Rights::VMO.0 & !abi::rights::VmoRights::RESIZE.bits()),
        false,
    );
    let no_dup = r.other_object(file, Rights(Rights::VMO.0 & !Rights::DUPLICATE.0), false);
    let view = r.other_object(file, Rights::FILE, true);
    for (label, h) in [("no RESIZE", no_resize), ("no DUPLICATE", no_dup)] {
        let before = ro(&r);
        assert_eq!(r.create_maker(h, 0), Err(Status::AccessDenied), "{label}");
        assert_eq!(ro(&r), before, "{label}: nothing made");
    }
    // (STR20: a File is not a VMO: the claim of one is WRONG_TYPE, and nothing is made)
    let before = ro(&r);
    assert_eq!(r.create_maker(view, 0), Err(Status::WrongType), "a File");
    assert_eq!(ro(&r), before, "a File: nothing made");
    // the job's errors come before the state's
    let plain = r.plain_vmo(1);
    let (b_plain, stale) = (r.b_plain, r.stale);
    for (label, job, want) in [
        ("a job handle without MANAGE", b_plain, Status::AccessDenied),
        ("a stale job", stale, Status::BadHandle),
        ("a job of another kind", wrong, Status::WrongType),
    ] {
        let before = ro(&r);
        assert_eq!(r.create_maker(plain, job), Err(want), "{label}");
        assert_eq!(ro(&r), before, "{label}: nothing made");
    }
    // STR18: an ordinary VMO has a content size from its creation: it is claimed (its record is made by the claim), and a second claim is BAD_STATE
    let maker_plain = r.create_maker(plain, 0).unwrap();
    assert_eq!(r.create_maker(plain, 0), Err(Status::BadState));
    assert!(
        r.maker_of(plain).is_some(),
        "the claim made the record and the maker"
    );
    let _ = maker_plain;
    // a pager's VMO is claimed at creation: a second claim is BAD_STATE
    let pf = r.pager_vmo(100, 0).unwrap();
    let before = ro(&r);
    assert_eq!(r.create_maker(pf, 0), Err(Status::BadState));
    assert_eq!(ro(&r), before, "a claimed file: nothing made");
    // the claim of a file with no maker: the source's rights and WAIT, one object more, the level up at once
    assert_eq!(
        r.maker_of(file),
        None,
        "a size claims nothing: the file has no maker yet"
    );
    let objects = r.fingerprint().1;
    let maker = r.create_maker(file, 0).unwrap();
    assert_eq!(r.fingerprint().1, objects + 1, "one object, and no page");
    assert_eq!(r.rights_of(maker), Rights(Rights::VMO.0 | Rights::WAIT.0));
    let (_, obj, flags) = r.behind(maker);
    assert_ne!(obj, r.behind(file).1, "a new object on the same VMO");
    // (the `view` made above holds the file: the claim settles to the count its own section read, so the level is down)
    assert_eq!(flags, ipc::vmo_obj::SERVER);
    assert_eq!(r.maker_of(file), Some(obj));
    assert!(
        !r.level_of(maker),
        "a holder was out before the claim: the level is down"
    );
    assert!(
        !r.level_of(file),
        "the source object is not the maker: no level"
    );
    // a second claim while the maker lives
    let before = ro(&r);
    assert_eq!(r.create_maker(file, 0), Err(Status::BadState));
    assert_eq!(
        r.create_maker(no_dup, 0),
        Err(Status::AccessDenied),
        "the rights are checked first"
    );
    assert_eq!(ro(&r), before, "a second claim: nothing made");
    // a view of the maker lowers the level; the maker's handle can be the source of a view and a stream
    let v = r.create_view(maker, Rights::SAME.0.into()).unwrap();
    assert!(!r.level_of(maker));
    assert_eq!(
        r.create_maker(v, 0),
        Err(Status::WrongType),
        "a File is never a maker"
    );
}

/// A RESERVE VMO's handle has COMMIT: the maker made from it keeps COMMIT, as a duplicate does, and has WAIT.
#[test]
fn the_makers_handle_keeps_commit_of_a_reserve_source() {
    let mut r = R::new(0, 0);
    let file = r.file;
    let full = Rights(Rights::VMO.0 | abi::rights::VmoRights::COMMIT.bits());
    let src = r.other_object(file, full, false);
    let maker = r.create_maker(src, 0).unwrap();
    assert_eq!(r.rights_of(maker), Rights(full.0 | Rights::WAIT.0));
}

/// The lost-race path of `vmo_create_maker` (`maker_made`: the claim is refused after the object was made and charged): two objects made on one file with no maker, both claimed, the second is
/// BAD_STATE; releasing it (with the cleanup the kernel's graveyard does) leaves every count where it was before the second object: the job's charge, the object count, the VMO's references, the
/// file's maker and its counts, and the first maker's flags.
#[test]
fn a_claim_that_lost_the_race_unmakes_its_object_and_changes_nothing() {
    let mut r = R::new(0, 0);
    let file = r.file;
    let vr = r.behind(file).0;
    let first = r.make_unpublished(vr);
    let second = r.make_unpublished(vr);
    r.claim_object(vr, first).unwrap();
    let state = |r: &mut R| {
        (
            r.fingerprint(),
            r.vmos.refs(vr.id),
            r.vmos.file_server(vr.id),
            r.vmos.file_counts(vr.id),
            r.flags_of(first),
        )
    };
    // (everything but the second object: the reference it holds and its charge are the ones the release must give back)
    let with_second = state(&mut r);
    assert_eq!(r.claim_object(vr, second), Err(Status::BadState));
    assert_eq!(
        state(&mut r),
        with_second,
        "a refused claim changes nothing"
    );
    assert_eq!(
        r.vmos.file_server(vr.id),
        Some(first),
        "the maker is the first"
    );
    assert_eq!(r.flags_of(second), 0, "no SERVER, no level");
    r.release_unpublished(second);
    let after = state(&mut r);
    assert_eq!(after.1, with_second.1.map(|n| n - 1), "its reference went");
    assert!(
        after.0 .1 + 1 == with_second.0 .1,
        "its object went: {:?} {:?}",
        after.0,
        with_second.0
    );
    assert_eq!(
        (after.2, after.3, after.4),
        (with_second.2, with_second.3, with_second.4)
    );
    assert_eq!(r.vmos.file_server(vr.id), Some(first));
}

/// The argument that a maker's handle may carry WAIT (ST5): a VMO object **raises only NO_HOLDERS**, whatever its flags, so a handle with WAIT shows that one bit and nothing else; and no VMO handle
/// can set a signal (`object_signal` is for events: WRONG_TYPE), so no one but the kernel changes it.
#[test]
fn a_vmo_object_raises_only_no_holders_and_no_handle_sets_a_signal() {
    use ipc::vmo_obj::{NO_HOLDERS, SERVER};
    let mut r = R::new(0, 0);
    let file = r.file;
    let vr = r.behind(file).0;
    let rights = Rights(Rights::VMO.0 | Rights::WAIT.0 | Rights::SIGNAL.0);
    for flags in [0, SERVER, NO_HOLDERS, SERVER | NO_HOLDERS] {
        let h = r.object_with_flags(vr, flags, rights);
        let sig = r.signals_of(h);
        assert_eq!(
            sig & !abi::signals::NO_HOLDERS,
            0,
            "flags {flags:#x}: a VMO object raises only NO_HOLDERS (got {sig:#x})"
        );
        assert_eq!(sig != 0, flags & NO_HOLDERS != 0, "flags {flags:#x}");
        for (clear, set) in [(0, 1), (0, abi::signals::NO_HOLDERS), (u32::MAX, 0)] {
            assert_eq!(
                r.event_signal_on(h, clear, set),
                Err(Status::WrongType),
                "flags {flags:#x}: object_signal on a VMO handle"
            );
        }
    }
}

/// A maker's death leaves the file with **no** maker, and the only objects that could claim it again are non-view objects of the same VMO: a claim through a **view** is refused (BAD_STATE, nothing
/// changed) whether or not the file has a maker, so a FILE VMO (whose maker is its only non-view object, the view being all `vmo_create_view` makes) cannot be re-adopted. (The ABI cannot observe
/// `server == None`; the suite's `a_file_vmo_cannot_be_re_adopted` shows what a program can.)
#[test]
fn after_the_makers_death_only_a_non_view_object_can_claim_the_file() {
    let mut r = R::new(0, 0);
    let file = r.file;
    let vr = r.behind(file).0;
    let maker = r.make_unpublished(vr);
    r.claim_object(vr, maker).unwrap();
    assert_eq!(r.vmos.file_server(vr.id), Some(maker));
    r.release_unpublished(maker);
    assert_eq!(r.vmos.file_server(vr.id), None, "the file has no maker");
    assert_eq!(r.vmos.file_claimable(vr.id), Some(true));
    // a File (counted, as `file_create` counts it) cannot be handed to the claim call at all (WRONG_TYPE): the file is untouched
    let vh = r.other_object(file, Rights::FILE, true);
    let before = (r.fingerprint(), r.vmos.file_counts(vr.id));
    assert_eq!(r.create_maker(vh, 0), Err(Status::WrongType));
    assert_eq!(r.vmos.file_server(vr.id), None, "still no maker");
    assert_eq!((r.fingerprint(), r.vmos.file_counts(vr.id)), before);
    // a new non-view object claims it at once, reading the view's count (one holder outside: the level stays down)
    let next = r.make_unpublished(vr);
    r.claim_object(vr, next).unwrap();
    assert_eq!(r.vmos.file_server(vr.id), Some(next));
    assert_eq!(
        r.flags_of(next),
        ipc::vmo_obj::SERVER,
        "one outside: no level"
    );
}

/// STR20: a File is taken only by the calls that name it (`process_map`, `stream_create`, `vmo_read_async`, `file_copy`); `file_create`, `vmo_create_maker` and `vmo_create_child` refuse it WRONG_TYPE and make
/// nothing; `file_copy` refuses a VMO the same way. Every row of `SYSCALLS.md` is checked against this by `the_syscalls_table_names_the_calls_that_take_a_file` (below).
#[test]
fn a_file_is_taken_only_by_the_calls_that_name_it() {
    let mut r = R::new(0, 0);
    let (file, f) = (r.file, r.filef);
    let before = r.fingerprint();
    assert_eq!(
        r.create_view(f, Rights::SAME.0.into()),
        Err(Status::WrongType)
    );
    assert_eq!(r.create_maker(f, 0), Err(Status::WrongType));
    assert_eq!(
        r.proc_n(
            abi::syscall::VMO_CREATE_CHILD,
            [f, 0, 4096, 0, abi::child_flags::PRIVATE, 0]
        ),
        Err(Status::WrongType)
    );
    assert_eq!(
        r.proc_n(abi::syscall::FILE_COPY, [file, 0, 4096, 0, 0, 0]),
        Err(Status::WrongType),
        "a VMO is no source of a copy"
    );
    assert_eq!(r.fingerprint(), before, "nothing was made by a refusal");
    let c = r
        .proc_n(abi::syscall::FILE_COPY, [f, 0, 4096, 0, 0, 0])
        .unwrap();
    assert_eq!(r.fingerprint().1, before.1 + 1, "a copy is one object");
    let rights = r.rights_of(c);
    assert!(
        !rights.contains(Rights::WRITE),
        "a copy made without WRITABLE has no WRITE: {rights:?}"
    );
    // a File of a File's copy is a copy again, and a File's copy never is a VMO's child
    let cc = r
        .proc_n(abi::syscall::FILE_COPY, [c, 0, 4096, 0, 0, 0])
        .unwrap();
    assert_eq!(
        r.proc_n(
            abi::syscall::VMO_CREATE_CHILD,
            [cc, 0, 4096, 0, abi::child_flags::PRIVATE, 0]
        ),
        Err(Status::WrongType)
    );
    // (STR24: a copy, and a copy of a copy, which no `file_create` counted, are made through a File: the kernel marks both, so a stranger's mapping of either holds no cut off)
    assert!(r.vmos.is_file_copy(r.behind(c).0.id), "a copy");
    assert!(r.vmos.is_file_copy(r.behind(cc).0.id), "a copy of a copy");
}

/// The documented ABI table names, for every call whose first memory argument is `vmo`, whether it is "vmo" (a VMO only) or "vmo or file" (either), and `file_copy`'s source is "file": the rows
/// are what the dispatcher's resolvers do (`a_file_is_taken_only_by_the_calls_that_name_it` and the suite's `a_file_refuses_every_vmo_call`), so a call that began to accept a File without its row
/// changing, or a row that claims it, fails here. Every `nr` constant named `VMO_*` or `FILE_*` must have a row.
#[test]
fn the_syscalls_table_names_the_calls_that_take_a_file() {
    let doc = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../docs/reference/SYSCALLS.md"
    ))
    .expect("SYSCALLS.md");
    let abi_src =
        std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../abi/src/lib.rs"))
            .expect("abi");
    // the rows of the table "The functions: arguments and results": `| name | args | results | cost |`
    let rows: Vec<(&str, &str)> = doc
        .lines()
        .filter(|l| l.starts_with("| ") && l.matches('|').count() >= 4)
        .filter_map(|l| {
            let mut c = l.split('|').skip(1);
            Some((c.next()?.trim(), c.next()?.trim()))
        })
        .collect();
    let arg0_kind = |name: &str| -> Option<String> {
        let (_, args) = rows.iter().find(|(n, _)| *n == name)?;
        let a = args
            .split(", `a")
            .map(|p| p.trim_start_matches("`a"))
            .find(|p| p.contains(" vmo") || p.contains(" file"))?;
        let word = a.split_once(' ')?.1;
        let end = word.find(['(', ',']).unwrap_or(word.len());
        Some(word[..end].trim().to_string())
    };
    let takes_file = ["process_map", "stream_create", "vmo_read_async"];
    let vmo_only = [
        "vmo_read",
        "vmo_write",
        "vmo_commit",
        "vmo_decommit",
        "vmo_set_size",
        "vmo_set_content_size",
        "vmo_create_child",
        "vmo_seal",
        "vmo_create_maker",
        "file_create",
        "iodomain_map",
    ];
    for n in takes_file {
        assert_eq!(arg0_kind(n).as_deref(), Some("vmo or file"), "{n}");
    }
    for n in vmo_only {
        assert_eq!(arg0_kind(n).as_deref(), Some("vmo"), "{n}");
    }
    assert_eq!(arg0_kind("file_copy").as_deref(), Some("file"), "file_copy");
    // every call that takes a memory handle says which kind: a row whose arguments name a `vmo` or a `file` is "vmo" unless it is one of the three that take either and `file_copy`
    for (n, _) in rows.iter().filter(|(n, _)| {
        n.chars()
            .all(|c| c.is_ascii_lowercase() || c == '_' || c.is_ascii_digit())
    }) {
        if let Some(k) = arg0_kind(n) {
            // (a pager's call says "file VMO" or "VMO": a VMO)
            let k = if k.ends_with("VMO") || k.ends_with("vmo") {
                "vmo".to_string()
            } else {
                k
            };
            let want = match *n {
                "process_map" | "stream_create" | "vmo_read_async" => "vmo or file",
                "file_copy" => "file",
                _ => "vmo",
            };
            assert_eq!(k, want, "{n}: the kind its row names");
        }
    }
    // the pager calls and `swap_attach` name a VMO only
    for n in [
        "pager_create_vmo",
        "pager_supply",
        "pager_attach_grants",
        "pager_grant",
        "pager_revoke",
        "pager_query_dirty",
        "swap_attach",
    ] {
        assert!(rows.iter().any(|(r, _)| *r == n), "{n} has a row");
    }
    // every `VMO_*` and `FILE_*` number of `abi::syscall` has a row (a new call cannot forget to choose)
    let mut seen = 0;
    for l in abi_src.lines() {
        let l = l.trim();
        for p in ["VMO_", "FILE_"] {
            if let Some((name, num)) = l.split_once(" = ") {
                if name.starts_with(p)
                    && name.chars().all(|c| c.is_ascii_uppercase() || c == '_')
                    && num.trim_end_matches(',').parse::<usize>().is_ok()
                {
                    seen += 1;
                    let full = name.to_ascii_lowercase();
                    assert!(
                        rows.iter().any(|(n, _)| *n == full),
                        "{full} has no row in the table of SYSCALLS.md"
                    );
                }
            }
        }
    }
    assert!(
        seen >= 10,
        "the call numbers of the abi were found ({seen})"
    );
}

// ---- STR21: a wait on another program is asked for ----------------------------------------------------------------------------------------------

/// A model over random families of VMOs, Files and copies (through the calls that make them): an object whose chain reaches a user pager is always a File or that pager's own VMO (no VMO handle
/// names memory with a pager above it), and `process_map` without MAY_WAIT is refused with NOT_SUPPORTED for exactly a File and a pager's VMO, and always works with it. Every handle is checked
/// after every step. Mutation check (in the PR): let `vmo_create_child` take a pager's VMO and this finds a VMO that waits.
#[test]
fn only_a_file_or_a_pagers_own_vmo_can_wait_and_the_map_asks_for_it() {
    use abi::rights::VmoRights;
    use abi::syscall as nr;
    let want = Rights::READ.0 | VmoRights::MAP.bits();
    let mut refusals = 0u32;
    let mut maps = 0u32;
    for seed in 1..=40u64 {
        let mut x = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
        let mut next = move |n: u64| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x % n
        };
        let mut r = R::new(0, 0);
        // (handle, is a File)
        let mut hs: Vec<(u64, bool)> = vec![(r.file, false), (r.filef, true)];
        for step in 0..24 {
            let (h, is_file) = hs[next(hs.len() as u64) as usize];
            let made: Result<(u64, bool), Status> = match next(7) {
                0 => r
                    .vmo_call(nr::VMO_CREATE, [4096, 0, 0, 0, 0, 0])
                    .map(|v| (v, false)),
                1 => r.pager_vmo(4096, 0).map(|v| (v, false)),
                2 => r.create_view(h, Rights::SAME.0.into()).map(|v| (v, true)),
                3 => r
                    .proc_n(nr::FILE_COPY, [h, 0, 4096, 0, 0, 0])
                    .map(|v| (v, true)),
                4 | 5 => {
                    let mode = if next(2) == 0 {
                        abi::child_flags::PRIVATE
                    } else {
                        abi::child_flags::SNAPSHOT
                    };
                    r.proc_n(nr::VMO_CREATE_CHILD, [h, 0, 4096, 0, mode, 0])
                        .map(|v| (v, false))
                }
                _ => Err(Status::InvalidArgs),
            };
            if let Ok(m) = made {
                hs.push(m);
            }
            for &(h, is_file) in &hs {
                let (vmo, _, _) = r.behind(h);
                let chain = r.vmos.pager_in_chain(vmo.id);
                let own = r.vmos.is_pager(vmo.id);
                assert!(
                    is_file || !chain || own,
                    "seed {seed} step {step}: a VMO handle {h} names memory with a pager above it"
                );
                if r.rights_of(h).0 & want != want {
                    continue;
                }
                let waits = is_file || own;
                let plain = r.map_into(h, 1);
                if waits {
                    assert_eq!(plain, Err(Status::NotSupported), "seed {seed} step {step}: handle {h} (File {is_file}, pager {own}) maps with no flag");
                    refusals += 1;
                } else {
                    assert!(
                        plain.is_ok(),
                        "seed {seed} step {step}: handle {h} needs no flag: {plain:?}"
                    );
                    maps += 1;
                }
                assert!(
                    r.map_into(h, 1 | abi::map_flags::MAY_WAIT).is_ok(),
                    "seed {seed} step {step}: handle {h} maps with the flag"
                );
            }
            let _ = is_file;
        }
    }
    assert!(
        refusals > 200 && maps > 200,
        "the model saw both: {refusals} refused, {maps} mapped"
    );
}
