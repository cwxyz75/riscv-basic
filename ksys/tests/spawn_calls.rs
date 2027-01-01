//! `thread_spawn` on the host (TS3c): the error rows of SYSCALLS.md in order, the stack it maps, the ledger on every failure, and the start it registers.
use abi::rights::Rights;
use abi::spawn as sp;
use abi::status::Status;
use abi::user::{BASE, STACK_ARENA_BASE, STACK_ARENA_END, TOP};
use kcore::aspace::{AddressSpace, Vmos};
use kcore::frame::FrameDb;
use kcore::ipc::{self, Quota};
use kcore::job::{JobId, Limits, Resource, SchedLimits};
use kcore::pagetable::{PageTable, Perms};
use kcore::Mm;
use ksys::{Process, UserState};

mod common;
use common::FakeMem;

const CODE: u64 = 0x40_0000;
/// The caller's record, in a read-write page of process 1.
const REC: u64 = 0x50_0000;

fn process(mm: &mut Mm<FakeMem>, kernel: &PageTable, job: JobId) -> Process {
    ksys::Process::new(
        ksys::ProcParts {
            aspace: std::sync::Arc::new(klock::aslock::AsCell::new(
                1,
                AddressSpace::new(PageTable::new_with_kernel_half(mm, kernel).unwrap()),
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

struct W {
    us: UserState,
    vmos: Vmos,
    jobs: kcore::job::Jobs,
    mm: Mm<FakeMem>,
    /// A handle in process 1 to process 2, with every right.
    ph: u64,
}

/// Process 1 is the caller, process 2 the target, with an executable page at `CODE`.
fn world() -> W {
    let mut mm = Mm {
        db: FrameDb::new(3000, 400),
        mem: FakeMem::default(),
    };
    let kernel = PageTable::new(&mut mm).unwrap();
    let mut us = UserState::new();
    ksys::put_process(&us.shared.procs, 1, process(&mut mm, &kernel, JobId::ROOT));
    ksys::put_process(&us.shared.procs, 2, process(&mut mm, &kernel, JobId::ROOT));
    let mut vmos = Vmos::new();
    let mut jobs = kcore::job::Jobs::new();
    let code = vmos.create(&mut jobs, 1).id;
    let vr_2338 = vmos.vr(code);
    us.shared
        .procs
        .get(&2)
        .unwrap()
        .aspace
        .held_mut()
        .map_region(&mut vmos, CODE, 1, vr_2338, 0, Perms::RX.user())
        .unwrap();
    let data = vmos.create(&mut jobs, 1).id;
    let vr_2586 = vmos.vr(data);
    us.shared
        .procs
        .get(&2)
        .unwrap()
        .aspace
        .held_mut()
        .map_region(&mut vmos, CODE + 0x10_000, 1, vr_2586, 0, Perms::RW.user())
        .unwrap();
    let rec = vmos.create(&mut jobs, 1).id;
    let vr_2821 = vmos.vr(rec);
    us.shared
        .procs
        .get(&1)
        .unwrap()
        .aspace
        .held_mut()
        .map_region(&mut vmos, REC, 1, vr_2821, 0, Perms::RW.user())
        .unwrap();
    let p = us.shared.procs.get(&1).unwrap();
    let (h, _) = ipc::process_object_create_in(
        &mut kcore::ipc::Kobjs::new(&us.shared.reg, &mut us.sec),
        p.handles.held_mut(),
        2,
        false,
        &mut Quota::new(&mut jobs, kcore::job::Payer::unpoliced(JobId::ROOT)),
    )
    .unwrap();
    W {
        us,
        vmos,
        jobs,
        mm,
        ph: h.0,
    }
}

impl W {
    fn record(&mut self, w: [u64; 7]) {
        let bytes: Vec<u8> = w.iter().flat_map(|v| v.to_le_bytes()).collect();
        let p = self.us.shared.procs.get(&1).unwrap();
        kcore::usercopy::copy_to_user_in(
            p.aspace.held_mut(),
            &mut kcore::vmofam::Single::new(&mut self.mm, &mut self.vmos, &mut self.jobs),
            REC,
            &bytes,
        )
        .unwrap();
    }
    /// A record: entry, arg, tp, stack bytes, guard bytes, prio | flags << 32, caller sp (56 bytes, `abi::spawn::ARGS_BYTES`).
    fn spawn(&mut self, rec: [u64; 7]) -> Result<ksys::Spawn, Status> {
        self.record(rec);
        ksys::thread_spawn_sections(
            &mut self.us,
            &mut kcore::vmofam::Single::new(&mut self.mm, &mut self.vmos, &mut self.jobs),
            1,
            10,
            [self.ph, REC, 56, 0, 0, 0],
        )
    }
    /// `spawn`, then what the kernel's spawner does in the same section: the thread gets its tid and is registered, which puts it in its process's set
    /// (and so in its count of threads).
    fn register(&mut self, s: &mut ksys::Spawn) {
        let tid = 1000 + self.us.parts.count() as u64;
        ksys::thread_registered_by_spawner(&mut self.us, tid, s);
    }
    fn plain(&self) -> [u64; 7] {
        [CODE, 7, 0x1234, 0, 0, 0, 0]
    }
    fn pages_used(&self, job: JobId) -> u64 {
        self.jobs.usage(job).unwrap().get(Resource::Pages)
    }
    fn threads_charged(&self, job: JobId) -> u64 {
        self.jobs.usage(job).unwrap().get(Resource::Threads)
    }
}

#[test]
fn a_thread_gets_a_stack_between_guards_in_the_arena() {
    let mut w = world();
    let mut s = w.spawn(w.plain()).unwrap();
    // (the start is read from the register image, which the registration moves into the thread's record)
    let st = s.start();
    let stack = s.stack.expect("the kernel provisioned a stack");
    w.register(&mut s);
    assert!((STACK_ARENA_BASE..STACK_ARENA_END).contains(&stack.region));
    assert_eq!(
        st.sp,
        stack.region + sp::DEFAULT_STACK,
        "the thread starts at the top of the default stack"
    );
    assert_eq!(
        (st.tp, st.arg, st.entry, st.spawned, s.rr, st.pid),
        (0x1234, 7, CODE, true, false, 2)
    );
    assert!(
        w.us.procs[&1]
            .handles
            .held_ref()
            .get(abi::Handle(s.handle))
            .is_ok(),
        "a joinable thread has a handle"
    );
    let t = &w.us.shared.procs[&2];
    assert_eq!(t.threads_alive(), 1);
    assert!(
        t.aspace.held_ref().table_pages() > 0,
        "the stack's page tables were built and charged"
    );
    assert_eq!(t.lock().stack_hint, stack.region + sp::DEFAULT_STACK);
    // the guard below the stack and the guard above are not mapped: the next stack is not flush
    assert!(t
        .aspace
        .held_ref()
        .region_perms_at(stack.region - 4096)
        .is_none());
    assert!(t
        .aspace
        .held_ref()
        .region_perms_at(stack.region + sp::DEFAULT_STACK)
        .is_none());
    let s2 = w.spawn(w.plain()).unwrap();
    let r2 = s2.stack.unwrap().region;
    assert!(
        r2 >= stack.region + sp::DEFAULT_STACK + 4096,
        "a guard page lies between two stacks"
    );
}

#[test]
fn flags_detached_round_robin_and_a_stack_of_the_callers_own() {
    let mut w = world();
    let mut r = w.plain();
    r[5] = u64::from(sp::DETACHED | sp::ROUND_ROBIN) << 32;
    let s = w.spawn(r).unwrap();
    assert_eq!(s.handle, 0, "a detached thread has no handle");
    assert!(s.rr && s.obj.is_none());
    let mut r = w.plain();
    r[5] = u64::from(sp::CALLER_STACK) << 32;
    r[6] = BASE + 0x10_000;
    let s = w.spawn(r).unwrap();
    let st = &s.start();
    assert!(
        s.stack.is_none(),
        "nothing provisioned for a caller's stack"
    );
    assert_eq!(st.sp, BASE + 0x10_000);
}

#[test]
fn the_error_rows_in_order() {
    let mut w = world();
    // the record is read first: a bad pointer beats a bad handle
    let r = w.plain();
    w.record(r);
    assert_eq!(
        ksys::thread_spawn_sections(
            &mut w.us,
            &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
            1,
            10,
            [0x999, 0x10, 56, 0, 0, 0]
        ),
        Err(Status::InvalidArgs)
    );
    assert_eq!(
        ksys::thread_spawn_sections(
            &mut w.us,
            &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
            1,
            10,
            [0x999, REC, 56, 0, 0, 0]
        ),
        Err(Status::BadHandle)
    );
    let weak =
        w.us.shared
            .procs
            .get(&1)
            .unwrap()
            .handles
            .held_mut()
            .duplicate(
                &mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
                abi::Handle(w.ph),
                Rights::INSPECT,
            )
            .unwrap();
    w.record(r);
    assert_eq!(
        ksys::thread_spawn_sections(
            &mut w.us,
            &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
            1,
            10,
            [weak.0, REC, 56, 0, 0, 0]
        ),
        Err(Status::AccessDenied)
    );
    // a priority above the job's maximum is refused, not clamped
    let low = w.jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    w.jobs
        .set_sched(
            low,
            SchedLimits {
                max_prio: 4,
                ..w.jobs.sched(low).unwrap()
            },
        )
        .unwrap();
    w.us.procs.get_mut(&2).unwrap().job = low;
    let mut r2 = w.plain();
    r2[5] = 5;
    assert_eq!(w.spawn(r2), Err(Status::AccessDenied));
    r2[5] = 4;
    assert_eq!(w.spawn(r2).unwrap().prio, 4);
    w.us.procs.get_mut(&2).unwrap().job = JobId::ROOT;
    // state
    w.us.shared.procs.get(&2).unwrap().aspace.set_killed(1);
    assert_eq!(w.spawn(w.plain()), Err(Status::BadState));
    w.us.shared
        .procs
        .get(&2)
        .unwrap()
        .aspace
        .life()
        .force(kcore::procstate::RUNNING, None, None);
    for (name, mutate) in [
        ("entry not executable", (0usize, CODE + 0x10_000)),
        ("priority over 63", (5, 64)),
        ("unknown flag", (5, 16u64 << 32)),
        ("a stack pointer without CALLER_STACK", (6, 16)),
    ] {
        let mut r = w.plain();
        r[mutate.0] = mutate.1;
        assert_eq!(w.spawn(r), Err(Status::InvalidArgs), "{name}");
    }
    // KLIM4 (OD407 (4)): a stack has no maximum but the stack arena's size: a length the arena cannot hold is the answer for "no gap", NO_MEMORY, whatever the
    // lengths (a sum or a rounding of them cannot overflow); 128 MiB is no refusal at all (it is the quota's to refuse, and the host's job has no limit)
    let arena = abi::user::STACK_ARENA_END - abi::user::STACK_ARENA_BASE;
    for (name, word, bytes) in [
        ("a stack of the arena and a page", 3, arena + 1),
        ("a guard of the arena and a page", 4, arena + 1),
        ("a stack of u64::MAX", 3, u64::MAX),
        ("a guard of u64::MAX", 4, u64::MAX),
        (
            "a stack of the whole arena (no room for its guards)",
            3,
            arena,
        ),
    ] {
        let mut r = w.plain();
        r[word] = bytes;
        assert_eq!(w.spawn(r), Err(Status::NoMemory), "{name}");
    }
    let mut r = w.plain();
    r[3] = 128 << 20;
    assert!(w.spawn(r).is_ok(), "a 128 MiB stack");
    // CALLER_STACK: sp aligned and in range, and no sizes
    let own = u64::from(sp::CALLER_STACK) << 32;
    for (name, sp_v, bytes) in [
        ("unaligned", BASE + 8, 0),
        ("below the range", BASE - 16, 0),
        ("above it", TOP + 16, 0),
        ("with a size", BASE + 0x10_000, 4096),
    ] {
        let mut r = w.plain();
        r[5] = own;
        r[6] = sp_v;
        r[3] = bytes;
        assert_eq!(w.spawn(r), Err(Status::InvalidArgs), "{name}");
    }
}

#[test]
fn every_failure_after_the_checks_gives_back_what_it_took() {
    let mut w = world();
    let r = w.plain();
    w.record(r); // (the first write commits the record's page, which is charged: measure after it)
    let (threads, pages) = (w.threads_charged(JobId::ROOT), w.pages_used(JobId::ROOT));
    // the kernel stack fits, and the stack's page tables do not (T254: both are kernel bytes)
    let tight = w
        .jobs
        .create(
            JobId::ROOT,
            Limits {
                kernel_bytes: kcore::job::THREAD_RECORD_BYTES + ksys::KSTACK_PAGES * 4096,
                ..Limits::UNLIMITED
            },
        )
        .unwrap();
    w.us.procs.get_mut(&2).unwrap().job = tight;
    assert_eq!(w.spawn(w.plain()), Err(Status::Quota));
    assert_eq!(
        (
            w.threads_charged(tight),
            w.pages_used(tight),
            w.jobs.usage(tight).unwrap().get(Resource::KernelBytes)
        ),
        (0, 0, 0),
        "the thread charge and the table charge both went back"
    );
    // the target process's job has no room for the thread's object (AC4: the thread's object is charged to the job of the process it belongs to, not the caller's)
    w.us.procs.get_mut(&2).unwrap().job = JobId::ROOT;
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
    w.us.procs.get_mut(&2).unwrap().job = none;
    assert_eq!(w.spawn(w.plain()), Err(Status::Quota));
    w.us.procs.get_mut(&2).unwrap().job = JobId::ROOT;
    assert_eq!(
        (w.threads_charged(JobId::ROOT), w.pages_used(JobId::ROOT)),
        (threads, pages)
    );
    assert_eq!(w.threads_charged(none), 0, "the thread's charge went back");
    assert_eq!(w.us.procs[&2].threads_alive(), 0);
    assert!(w.us.procs[&2].lock().stacks.is_empty());
    // the job's region limit: the stack's mapping does not fit, QUOTA (OD188), and nothing is left behind
    let few = w.jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    w.jobs.set_region_limit(few, 0).unwrap();
    w.us.procs.get_mut(&2).unwrap().job = few;
    assert_eq!(w.spawn(w.plain()), Err(Status::Quota));
    assert_eq!((w.threads_charged(few), w.pages_used(few)), (0, 0));
    w.us.procs.get_mut(&2).unwrap().job = JobId::ROOT;
    assert!(w.us.procs[&2].lock().stacks.is_empty());
    // (no per-process constant any more, PL8: the job's thread level and the system-wide backstop bound the threads)
    // (the system's count of threads is the registry's own, kept with each process's `live_tids`: T335 F)
    for t in 0..w.us.backstops.user_threads as u64 {
        w.us.add_thread(1_000_000 + t, 2, None).unwrap();
    }
    assert_eq!(w.spawn(w.plain()), Err(Status::NoMemory));
}

#[test]
fn the_priority_is_inherited_and_clamped_to_the_job() {
    // (moved from the retired `thread_create` tests, AB5: with priority 0 in the record the thread takes its creator's base priority)
    let mut w = world();
    let low = w.jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    w.jobs
        .set_sched(
            low,
            SchedLimits {
                max_prio: 4,
                ..w.jobs.sched(low).unwrap()
            },
        )
        .unwrap();
    w.us.procs.get_mut(&2).unwrap().job = low;
    let mut prio_of = |creator: u8| {
        let rec = w.plain();
        w.record(rec);
        ksys::thread_spawn_sections(
            &mut w.us,
            &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
            1,
            creator,
            [w.ph, REC, 56, 0, 0, 0],
        )
        .unwrap()
        .prio
    };
    assert_eq!(prio_of(10), 4, "clamped to the job's maximum");
    assert_eq!(prio_of(2), 2, "inherited below the maximum");
    // (a job's maximum is at least 1, OD185, so no clamp reaches 0, the idle priority: `clamp_prio` asserts it)
    assert_eq!(
        ksys::clamp_prio(&mut w.jobs, JobId::ROOT, 200),
        63.min(w.jobs.sched(JobId::ROOT).unwrap().max_prio)
    );
}

#[test]
fn a_full_handle_table_refuses_with_quota_and_charges_nothing() {
    // (AB1: a process's table has no fixed size any more, so the guest cannot fill it: the host table has a limit of 64)
    let mut w = world();
    let mut held = Vec::new();
    {
        let ksys::UserState {
            shared,
            sec: objs_sec,
            ..
        } = &mut w.us;
        let ksys::Shared {
            reg: objs_reg,
            procs,
            ..
        } = &**shared;
        let objs = &mut kcore::ipc::Kobjs::new(objs_reg, objs_sec);
        let p = procs.get(&1).unwrap();
        while let Ok(h) = kcore::ipc::event_create(objs, p.handles.held_mut()) {
            held.push(h);
        }
        assert!(held.len() >= 50, "the table filled up");
    }
    let plain = w.plain();
    assert_eq!(w.spawn(plain).map(|_| ()), Err(Status::Quota));
    assert_eq!(w.us.procs[&2].threads_alive(), 0, "nothing was started");
    assert_eq!(w.threads_charged(JobId::ROOT), 0, "nothing was charged");
    let ksys::UserState {
        shared,
        sec: objs_sec,
        ..
    } = &mut w.us;
    let ksys::Shared {
        reg: objs_reg,
        procs,
        ..
    } = &**shared;
    let objs = &mut kcore::ipc::Kobjs::new(objs_reg, objs_sec);
    let p = procs.get(&1).unwrap();
    p.handles
        .held_mut()
        .close(objs, held.pop().unwrap())
        .unwrap();
    assert!(w.spawn(plain).is_ok());
}

#[test]
fn a_suspended_thread_is_made_with_its_object_stopped_and_a_register_image() {
    use abi::signals;
    let mut w = world();
    // SUSPENDED with DETACHED could never be resumed
    let mut r = w.plain();
    r[5] = u64::from(sp::SUSPENDED | sp::DETACHED) << 32;
    assert_eq!(w.spawn(r), Err(Status::InvalidArgs));
    let mut r = w.plain();
    r[5] = u64::from(sp::SUSPENDED) << 32;
    let mut s = w.spawn(r).unwrap();
    assert!(s.suspended);
    // the object says SUSPENDED from the start, and the image is the entry, the stack and the argument (a1 is filled with the tid later)
    let obj = s.obj.unwrap();
    assert_eq!(
        ipc::signals_of_object(&w.us.shared.reg, obj).unwrap() & signals::SUSPENDED,
        signals::SUSPENDED
    );
    let image = s.image.as_ref().unwrap();
    assert_eq!(image[31], CODE, "the pc is the entry");
    assert_eq!(image[9], 7, "a0 is the argument");
    assert_eq!(image[3], 0x1234, "tp");
    // the spawner records the stopped state once it has the tid; suspend, resume and state then work on it
    ksys::thread_registered_by_spawner(&mut w.us, 77, &mut s);
    assert!(w
        .us
        .with_suspend(77, |x| x.stopped() && x.parked())
        .unwrap_or(false));
    assert_eq!(
        w.us.with_thread(77, |t| t.initial_regs.as_deref().map(|g| g[10]))
            .flatten(),
        Some(77),
        "a1 is the tid"
    );
    // a resume lowers it to 0: SUSPENDED falls and the parked thread is to be woken
    let (tid, wake) = ksys::thread_resume(&mut w.us, 1, 5, s.handle, 0).unwrap();
    assert_eq!((tid, wake), (77, true));
    assert_eq!(
        ipc::signals_of_object(&w.us.shared.reg, obj).unwrap() & signals::SUSPENDED,
        0
    );
    assert_eq!(
        ksys::thread_resume(&mut w.us, 1, 5, s.handle, 0),
        Err(Status::BadState),
        "not suspended any more"
    );
}

#[test]
fn a_resume_before_a_suspended_thread_first_runs_is_not_lost() {
    let mut w = world();
    let mut r = w.plain();
    r[5] = u64::from(sp::SUSPENDED) << 32;
    let mut s = w.spawn(r).unwrap();
    // the spawner's half, and a resume at once (the fork-child sequence with no pause)
    ksys::thread_registered_by_spawner(&mut w.us, 77, &mut s);
    let (tid, wake) = ksys::thread_resume(&mut w.us, 1, 5, s.handle, 0).unwrap();
    assert_eq!((tid, wake), (77, true));
    // the thread's own registration, when it first runs: the image the spawner made says that the stopped state was registered, and a resume
    // has used it up, so the thread does not make it again (the kernel's `user_thread_main` tests this)
    assert!(w
        .us
        .with_thread(77, |t| t.initial_regs.is_some())
        .unwrap_or(false));
    assert!(
        w.us.with_thread(77, |t| t.suspend().is_none())
            .unwrap_or(false),
        "not suspended again"
    );
}

#[test]
fn a_thread_asleep_in_the_park_at_the_return_counts_as_parked_not_blocked_in_a_call() {
    let mut w = world();
    let mut s = w.spawn(w.plain()).unwrap();
    ksys::thread_registered_by_spawner(&mut w.us, 88, &mut s);
    // the thread is asleep in the park of a stopped process: a suspend finds it stopped there
    w.us.with_thread(88, |t| t.parked = true).unwrap();
    ksys::thread_suspend(&mut w.us, 1, 5, s.handle, 0).unwrap();
    assert!(
        ksys::thread_state_target(&w.us, 1, 5, s.handle, true).is_ok(),
        "its registers can be written: it is parked at the return to user mode"
    );
    // a thread that is blocked in a call and not parked there: nothing until it reaches its stop point, then a read, no write (OLF4: strict)
    let mut s2 = w.spawn(w.plain()).unwrap();
    ksys::thread_registered_by_spawner(&mut w.us, 89, &mut s2);
    let (_, parked) = ksys::thread_suspend(&mut w.us, 1, 5, s2.handle, 0).unwrap();
    assert!(!parked);
    assert_eq!(
        ksys::thread_state_target(&w.us, 1, 5, s2.handle, false),
        Err(Status::BadState),
        "it has not stopped yet"
    );
    assert!(
        ksys::thread_blocks(&mut w.us, 1, 89),
        "it stops in its call"
    );
    assert!(ksys::thread_state_target(&w.us, 1, 5, s2.handle, false).is_ok());
    assert_eq!(
        ksys::thread_state_target(&w.us, 1, 5, s2.handle, true),
        Err(Status::BadState)
    );
    let (_, wake) = ksys::thread_resume(&mut w.us, 1, 5, s2.handle, 0).unwrap();
    assert!(wake, "a thread stopped in its call is woken by the resume");
}

#[test]
fn a_suspend_that_finds_a_thread_still_asleep_in_the_park_raises_suspended() {
    // (resume, then suspend again before the woken thread has run to leave the park: the signal the resume dropped must rise again)
    let mut w = world();
    let mut s = w.spawn(w.plain()).unwrap();
    ksys::thread_registered_by_spawner(&mut w.us, 90, &mut s);
    w.us.with_thread(90, |t| t.parked = true).unwrap();
    let stopped = |w: &mut W| {
        w.us.with_thread(90, |t| t.suspend().is_some_and(|s| s.stopped()))
            .unwrap()
    };
    ksys::thread_suspend(&mut w.us, 1, 5, s.handle, 0).unwrap();
    assert!(
        stopped(&mut w),
        "parked at the return: stopped, SUSPENDED up"
    );
    let (_, wake) = ksys::thread_resume(&mut w.us, 1, 5, s.handle, 0).unwrap();
    assert!(wake);
    // the thread has not run: it is still parked
    ksys::thread_suspend(&mut w.us, 1, 5, s.handle, 0).unwrap();
    assert!(
        stopped(&mut w),
        "suspended again while still in the park: SUSPENDED rises again"
    );
}

/// The rule `thread_stacks_are_charged_to_the_job_and_credited_back` checks in the guest, on the host (T238, rule 8: an accounting rule
/// belongs on the host; T254): one more thread costs exactly one slot and its record and `KSTACK_PAGES` frames in kernel bytes, which are kernel
/// frames of the machine, and no pages; all or nothing. Over many prior uses, in a child job and with a limit on the parent too: one byte short of
/// room the charge is refused and nothing moves on either job or the machine; with no thread slot left nothing moves either; with exactly the room
/// it fits (the job is then full); and the credit puts every count back.
#[test]
fn a_thread_costs_exactly_its_kernel_stack_and_one_slot_all_or_nothing() {
    use kcore::job::{Jobs, Usage, THREAD_RECORD_BYTES};
    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
    let mut next = |n: u64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed % n
    };
    let cost = THREAD_RECORD_BYTES + ksys::KSTACK_PAGES * 4096;
    let state = |jobs: &Jobs, a: JobId, b: JobId| {
        (
            jobs.usage(a).unwrap(),
            jobs.usage(b).unwrap(),
            jobs.kernel_frames(),
            jobs.committed(),
        )
    };
    let limited = |kernel_bytes: u64, threads: u64| Limits {
        kernel_bytes,
        threads,
        ..Limits::UNLIMITED
    };
    for round in 0..500 {
        let mut jobs = Jobs::new();
        let parent = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
        let j = jobs.create(parent, Limits::UNLIMITED).unwrap();
        let (pages, bytes, threads) = (next(10_000), next(1 << 20), next(50));
        jobs.charge(j, Resource::Pages, pages).unwrap();
        jobs.charge(j, Resource::KernelBytes, bytes).unwrap();
        jobs.charge(j, Resource::Threads, threads).unwrap();
        // (the parent holds some of its own, so its use is not the child's)
        let own = next(100_000);
        jobs.charge(parent, Resource::KernelBytes, own).unwrap();
        let before = state(&jobs, j, parent);
        // the child's limit, then the parent's, one byte short: refused, nothing charged anywhere
        for on_parent in [false, true] {
            let (who, used) = if on_parent {
                (parent, bytes + own)
            } else {
                (j, bytes)
            };
            jobs.set_limits(who, limited(used + cost - 1, u64::MAX))
                .unwrap();
            assert_eq!(
                ksys::charge_thread(&mut jobs, kcore::job::Payer::unpoliced(j)),
                Err(kcore::job::JobError::Exceeded),
                "round {round}: one byte short (parent: {on_parent})"
            );
            assert_eq!(
                state(&jobs, j, parent),
                before,
                "round {round}: a refusal moves nothing (parent: {on_parent})"
            );
            jobs.set_limits(who, Limits::UNLIMITED).unwrap();
        }
        // no thread slot left: nothing else is charged either
        jobs.set_limits(j, limited(u64::MAX, threads)).unwrap();
        assert!(ksys::charge_thread(&mut jobs, kcore::job::Payer::unpoliced(j)).is_err());
        assert_eq!(
            state(&jobs, j, parent),
            before,
            "round {round}: no slot, no bytes"
        );
        // the machine's commit one frame short: NO_MEMORY's error, and nothing moves
        jobs.set_limits(j, Limits::UNLIMITED).unwrap();
        let committed = jobs.committed();
        jobs.set_commit_limit(committed + ksys::KSTACK_PAGES - 1);
        assert_eq!(
            ksys::charge_thread(&mut jobs, kcore::job::Payer::unpoliced(j)),
            Err(kcore::job::JobError::NoCommit),
            "round {round}: the commit refuses the stack"
        );
        assert_eq!(
            state(&jobs, j, parent),
            before,
            "round {round}: a commit refusal moves nothing"
        );
        jobs.set_commit_limit(u64::MAX);
        // exactly the room: it fits, and takes all of it, in kernel bytes and no pages
        jobs.set_limits(j, limited(bytes + cost, threads + 1))
            .unwrap();
        ksys::charge_thread(&mut jobs, kcore::job::Payer::unpoliced(j)).unwrap();
        let (u, p, frames, _): (Usage, Usage, u64, u64) = state(&jobs, j, parent);
        assert_eq!(
            (u.pages, u.threads, u.get(Resource::KernelBytes)),
            (pages, threads + 1, bytes + cost),
            "round {round}"
        );
        assert_eq!(
            (p.pages, p.threads, p.get(Resource::KernelBytes)),
            (pages, threads + 1, bytes + own + cost),
            "round {round}: the parent too"
        );
        assert_eq!(
            frames,
            ksys::KSTACK_PAGES,
            "round {round}: the stack is the machine's kernel frames"
        );
        assert!(
            ksys::charge_thread(&mut jobs, kcore::job::Payer::unpoliced(j)).is_err(),
            "round {round}: the job is full"
        );
        ksys::credit_thread(&mut jobs, j);
        assert_eq!(
            state(&jobs, j, parent),
            before,
            "round {round}: the credit puts it all back"
        );
    }
}

/// T254 acceptance: a spawn's kernel stack and page tables are kernel bytes, not pages. A job whose pages are full (exactly what the spawn's
/// own user stack takes, and not a page more) but whose kernel bytes have room spawns; the reverse, pages to spare and kernel bytes one short,
/// is QUOTA and changes nothing; and a spawn the machine's commit refuses is NO_MEMORY and changes nothing.
#[test]
fn a_spawn_takes_kernel_bytes_not_pages_and_a_refusal_changes_nothing() {
    // what one spawn takes, measured in an unlimited job of its own
    let mut w = world();
    let r = w.plain();
    w.record(r);
    let probe = w.jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    w.us.procs.get_mut(&2).unwrap().job = probe;
    let frames0 = w.jobs.kernel_frames();
    let grant0 = w.jobs.heap_grant();
    w.spawn(w.plain()).unwrap();
    let u = w.jobs.usage(probe).unwrap();
    let (pages, bytes) = (u.pages, u.get(Resource::KernelBytes));
    let frames = w.jobs.kernel_frames() - frames0;
    // (and the heap's frames for the index leaves its VMOs promise, which their creates commit too: OD228)
    let grant = w.jobs.heap_grant() - grant0;
    assert!(grant > 0, "the stack VMO promises its index");
    assert!(
        frames >= ksys::KSTACK_PAGES && bytes >= frames * 4096 + kcore::job::THREAD_RECORD_BYTES,
        "the stack and the tables are kernel frames, in kernel bytes ({frames} frames, {bytes} bytes)"
    );
    assert_eq!(
        pages,
        sp::DEFAULT_STACK / 4096,
        "the pages are the user stack's, and no more: not the kernel stack, not the tables"
    );

    let snapshot = |w: &mut W, j: JobId| {
        // (AC4: the thread's object is charged to the process's job, so the credit of the one a refused spawn made and closed is applied here, as the next charge or reading would)
        (
            w.jobs.usage(j).unwrap(),
            w.jobs.kernel_frames(),
            // (less a grant for promised index leaves the refused spawn's stack VMO charged and its release left for the kernel heap, which
            // credits at its safe point what it does not need: OD228)
            w.jobs.committed() - w.jobs.heap_grant(),
            w.mm.db.free_count(),
            w.us.procs[&2].threads_alive(),
            w.us.procs[&2].lock().stacks.len(),
        )
    };
    // pages full, kernel bytes with room: it spawns
    let mut w = world();
    w.record(r);
    let full = w
        .jobs
        .create(
            JobId::ROOT,
            Limits {
                pages,
                kernel_bytes: bytes,
                ..Limits::UNLIMITED
            },
        )
        .unwrap();
    w.us.procs.get_mut(&2).unwrap().job = full;
    w.spawn(w.plain()).unwrap();
    let u = w.jobs.usage(full).unwrap();
    assert_eq!(
        (u.pages, u.get(Resource::KernelBytes)),
        (pages, bytes),
        "the job is full on both"
    );

    // pages to spare, kernel bytes one short: QUOTA, and nothing changed
    let mut w = world();
    w.record(r);
    let short = w
        .jobs
        .create(
            JobId::ROOT,
            Limits {
                pages: u64::MAX - 1,
                kernel_bytes: bytes - 1,
                ..Limits::UNLIMITED
            },
        )
        .unwrap();
    w.us.procs.get_mut(&2).unwrap().job = short;
    let before = snapshot(&mut w, short);
    assert_eq!(w.spawn(w.plain()).map(|_| ()), Err(Status::Quota));
    assert_eq!(
        snapshot(&mut w, short),
        before,
        "a QUOTA spawn changed nothing"
    );

    // the machine's commit one frame short of the spawn: NO_MEMORY, and nothing changed
    let mut w = world();
    w.record(r);
    let open = w.jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    w.us.procs.get_mut(&2).unwrap().job = open;
    let before = snapshot(&mut w, open);
    let committed = w.jobs.committed();
    let pages = pages + grant;
    w.jobs.set_commit_limit(committed + frames + pages - 1);
    assert_eq!(w.spawn(w.plain()).map(|_| ()), Err(Status::NoMemory));
    assert_eq!(
        snapshot(&mut w, open),
        before,
        "a NO_MEMORY spawn changed nothing"
    );
    // and with the commit's room exactly, it spawns (after the kernel heap's safe point, which credits a grant the refused spawn's stack VMO
    // left it and no leaf needed: OD228)
    let g = w.jobs.take_heap_grant();
    w.jobs.credit_own(kcore::job::Own::Heap, g);
    w.jobs.set_commit_limit(committed + frames + pages);
    w.spawn(w.plain()).unwrap();
}

/// T294: a thread's record is charged as kernel bytes with the thread and given back with it (`THREAD_RECORD_BYTES`); a job with room for the slot and the
/// stack's frames but not the record refuses the thread and moves nothing.
#[test]
fn a_thread_record_is_charged_as_kernel_bytes_all_or_nothing() {
    use kcore::job::{Jobs, THREAD_RECORD_BYTES};
    let mut jobs = Jobs::new();
    let stack = ksys::KSTACK_PAGES * 4096;
    let j = jobs
        .create(
            JobId::ROOT,
            Limits {
                kernel_bytes: stack + THREAD_RECORD_BYTES - 1,
                ..Limits::UNLIMITED
            },
        )
        .unwrap();
    assert!(
        ksys::charge_thread(&mut jobs, kcore::job::Payer::unpoliced(j)).is_err(),
        "not room for the record"
    );
    let u = jobs.usage(j).unwrap();
    assert_eq!(
        (
            u.threads,
            u.pages,
            u.get(Resource::KernelBytes),
            jobs.kernel_frames()
        ),
        (0, 0, 0, 0),
        "nothing moved"
    );
    jobs.set_limits(j, Limits::UNLIMITED).unwrap();
    ksys::charge_thread(&mut jobs, kcore::job::Payer::unpoliced(j)).unwrap();
    assert_eq!(
        jobs.usage(j).unwrap().get(Resource::KernelBytes),
        THREAD_RECORD_BYTES + stack
    );
    ksys::credit_thread(&mut jobs, j);
    assert_eq!(jobs.usage(j).unwrap().get(Resource::KernelBytes), 0);
}

/// T388: a thread's register state is charged with the thread (the record, the stack and the state, all or nothing) and given back with it: a job with room for
/// everything but the state refuses the thread and moves nothing; with the state's room the thread is charged exactly its three parts, and the credit
/// puts every count back. (The state's amount is passed in: the kernel's is a boot-time static, `kcore::job::thread_state_bytes`, 0 on the host.)
#[test]
fn a_threads_register_state_is_charged_with_the_thread_and_credited_back() {
    use kcore::job::{Jobs, Payer, THREAD_RECORD_BYTES};
    let state = 1_472u64;
    let mut jobs = Jobs::new();
    let stack = ksys::KSTACK_PAGES * 4096;
    let j = jobs
        .create(
            JobId::ROOT,
            Limits {
                kernel_bytes: stack + THREAD_RECORD_BYTES + state - 1,
                ..Limits::UNLIMITED
            },
        )
        .unwrap();
    assert!(
        ksys::charge_thread_sized(&mut jobs, Payer::unpoliced(j), state).is_err(),
        "a byte short of the state"
    );
    let u = jobs.usage(j).unwrap();
    assert_eq!(
        (
            u.threads,
            u.get(Resource::KernelBytes),
            jobs.kernel_frames()
        ),
        (0, 0, 0),
        "nothing moved"
    );
    assert!(
        ksys::charge_thread_sized(&mut jobs, Payer::unpoliced(j), 0).is_ok(),
        "the same job takes a thread with no state"
    );
    ksys::credit_thread_sized(&mut jobs, j, 0);
    jobs.set_limits(
        j,
        Limits {
            kernel_bytes: stack + THREAD_RECORD_BYTES + state,
            ..Limits::UNLIMITED
        },
    )
    .unwrap();
    ksys::charge_thread_sized(&mut jobs, Payer::unpoliced(j), state).unwrap();
    assert_eq!(
        jobs.usage(j).unwrap().get(Resource::KernelBytes),
        stack + THREAD_RECORD_BYTES + state,
        "record, stack and state"
    );
    assert!(
        ksys::charge_thread_sized(&mut jobs, Payer::unpoliced(j), state).is_err(),
        "no room for a second"
    );
    ksys::credit_thread_sized(&mut jobs, j, state);
    let u = jobs.usage(j).unwrap();
    assert_eq!(
        (
            u.threads,
            u.get(Resource::KernelBytes),
            jobs.kernel_frames()
        ),
        (0, 0, 0),
        "the credit puts every count back"
    );
}

/// Every live spawned stack of process 2, registered (as the kernel's spawner does in the same section), with its guard: (start, end, guard).
fn live_stacks(w: &W) -> Vec<(u64, u64, u64)> {
    w.us.procs[&2]
        .lock()
        .stacks
        .values()
        .map(|s| (s.region, s.region + s.len, s.guard))
        .collect()
}

/// Spawn into process 2 with `stack` and `guard` bytes (detached: no handle, so the caller's table never fills) and register the thread as
/// `tid`. The stack's (start, end).
fn spawn_guarded(w: &mut W, tid: u64, stack: u64, guard: u64) -> Result<(u64, u64), Status> {
    let mut r = w.plain();
    r[3] = stack;
    r[4] = guard;
    r[5] = u64::from(sp::DETACHED) << 32;
    let mut s = w.spawn(r)?;
    let st = s.stack.expect("a provisioned stack");
    ksys::thread_registered_by_spawner(&mut w.us, tid, &mut s);
    Ok((st.region, st.region + st.len))
}

/// No live stack lies inside another live stack's own guard, below or above it (T83 (8)): a later stack with a small guard must not sit in an
/// earlier stack's larger one, or an overflow of the earlier stack by less than its guard runs into the later one instead of faulting.
fn assert_guards_hold(w: &W, what: &str) {
    let live = live_stacks(w);
    for &(s, e, g) in &live {
        for &(s2, e2, _) in &live {
            if (s2, e2) == (s, e) {
                continue;
            }
            assert!(
                e2 <= s - g || s2 >= e + g,
                "{what}: the stack [{s2:#x}, {e2:#x}) is inside the {g:#x}-byte guard of [{s:#x}, {e:#x})"
            );
        }
        // and nothing else is mapped there either
        let a = w.us.procs[&2].aspace.held_ref();
        assert!(
            !a.has_region_in(s - g, s) && !a.has_region_in(e, e + g),
            "{what}: a mapping in the guard of [{s:#x}, {e:#x})"
        );
    }
}

#[test]
fn a_stack_with_a_small_guard_never_sits_in_a_neighbours_large_guard() {
    const BIG: u64 = 64 * 1024;
    // above: the next stack starts at the hint, just above the first: it must clear the first's 64 KiB guard, not only its own 4 KiB one
    let mut w = world();
    let (_, a_end) = spawn_guarded(&mut w, 101, 0, BIG).unwrap();
    let (b_start, _) = spawn_guarded(&mut w, 102, 0, 0).unwrap();
    assert!(
        b_start >= a_end + BIG,
        "a 4 KiB-guarded stack at {b_start:#x} sits {:#x} bytes above a 64 KiB-guarded one",
        b_start - a_end
    );
    assert_guards_hold(&w, "above");
    // below: a hint that puts the small stack's gap (guard, stack, guard) just under the big stack's start, inside its guard
    let mut w = world();
    let (a_start, _) = spawn_guarded(&mut w, 101, 0, BIG).unwrap();
    w.us.shared.procs.get(&2).unwrap().lock().stack_hint = a_start - BIG - sp::DEFAULT_STACK - 4096;
    let (_, b_end) = spawn_guarded(&mut w, 102, 0, 0).unwrap();
    assert!(
        b_end <= a_start - BIG || b_end > a_start,
        "a 4 KiB-guarded stack ends {:#x} bytes below a 64 KiB-guarded one",
        a_start - b_end
    );
    assert_guards_hold(&w, "below");
}

#[test]
fn stacks_of_random_sizes_and_guards_at_random_hints_keep_every_guard() {
    let mut seed = 0x2545_F491_4F6C_DD1Du64;
    let mut next = |n: u64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed % n
    };
    for round in 0..20u64 {
        let mut w = world();
        for i in 0..40u64 {
            let stack = (1 + next(16)) * 16 * 1024;
            let guard = [0, 4096, 16 * 1024, 64 * 1024, 1024 * 1024][next(5) as usize];
            // the hint lands anywhere near the stacks already there (inside one, in a guard, in a gap), as a random start would
            let live = live_stacks(&w);
            if let Some(&(s, e, _)) = live.get(next(live.len() as u64 + 1) as usize) {
                let span = e - s + 2 * 1024 * 1024;
                w.us.shared.procs.get(&2).unwrap().lock().stack_hint =
                    (s - 1024 * 1024 + next(span)) & !4095;
            }
            spawn_guarded(&mut w, 1000 + round * 100 + i, stack, guard).unwrap();
            assert_guards_hold(&w, &format!("round {round}, stack {i}"));
        }
    }
}

/// AC3 (SYSCALLS.md "Versioned records"): `thread_spawn`'s record is a `(ptr, size)` record whose first and only version is `abi::spawn::ARGS_BYTES` (56)
/// bytes: a shorter size is INVALID_ARGS, so is a size over 4096 or a bad pointer, a longer record is accepted with a zero tail and refused with
/// NOT_SUPPORTED when any byte past the 56 is set, a record may cross a page boundary, and every refusal changes nothing.
#[test]
fn the_spawn_record_is_a_versioned_ptr_size_record() {
    let mut w = world();
    // a second page after the record's, so that a record can cross the boundary
    let more = w.vmos.create(&mut w.jobs, 1).id;
    let vr_more = w.vmos.vr(more);
    w.us.shared
        .procs
        .get(&1)
        .unwrap()
        .aspace
        .held_mut()
        .map_region(&mut w.vmos, REC + 4096, 1, vr_more, 0, Perms::RW.user())
        .unwrap();
    let bytes = |w: &W, n: usize| -> Vec<u8> {
        let mut v: Vec<u8> = w.plain().iter().flat_map(|x| x.to_le_bytes()).collect();
        v.resize(n.max(56), 0);
        v.truncate(n);
        v
    };
    let put = |w: &mut W, at: u64, data: &[u8]| {
        let p = w.us.shared.procs.get(&1).unwrap();
        kcore::usercopy::copy_to_user_in(
            p.aspace.held_mut(),
            &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
            at,
            data,
        )
        .unwrap();
    };
    let call = |w: &mut W, at: u64, size: u64| -> Result<ksys::Spawn, Status> {
        ksys::thread_spawn_sections(
            &mut w.us,
            &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
            1,
            10,
            [w.ph, at, size, 0, 0, 0],
        )
    };
    let threads = |w: &W| w.threads_charged(JobId::ROOT);
    let b = bytes(&w, 4096);
    put(&mut w, REC, &b);
    let before = threads(&w);
    // below the first version, above the largest record: INVALID_ARGS before the pointer is read
    for size in [0, 1, 8, 55, 4097, 1 << 20, u64::MAX] {
        assert_eq!(
            call(&mut w, REC, size).err(),
            Some(Status::InvalidArgs),
            "size {size}"
        );
        assert_eq!(
            call(&mut w, 0, size).err(),
            Some(Status::InvalidArgs),
            "size {size}, no pointer"
        );
    }
    // a bad pointer, and a record that runs off the end of the mapping
    for at in [0, 0x10, REC - 8, REC + 2 * 4096 - 8] {
        assert_eq!(
            call(&mut w, at, 56).err(),
            Some(Status::InvalidArgs),
            "pointer {at:#x}"
        );
    }
    assert_eq!(
        call(&mut w, REC + 2 * 4096 - 64, 128).err(),
        Some(Status::InvalidArgs),
        "a zero tail past the end"
    );
    // a byte set past the 56, wherever it is
    for (size, at) in [
        (57, 56),
        (64, 56),
        (64, 63),
        (200, 199),
        (4096, 4095),
        (4096, 100),
    ] {
        let mut r = bytes(&w, size);
        r[at] = 1;
        put(&mut w, REC, &r);
        assert_eq!(
            call(&mut w, REC, size as u64).err(),
            Some(Status::NotSupported),
            "size {size}, byte {at}"
        );
    }
    assert_eq!(threads(&w), before, "the refusals charged no thread");
    // exactly the record, and longer with a zero tail
    for size in [56usize, 57, 64, 200, 4096] {
        let r = bytes(&w, size);
        put(&mut w, REC, &r);
        assert!(call(&mut w, REC, size as u64).is_ok(), "size {size}");
    }
    // across a page boundary
    let r = bytes(&w, 56);
    put(&mut w, REC + 4096 - 24, &r);
    assert!(
        call(&mut w, REC + 4096 - 24, 56).is_ok(),
        "a record across a page boundary"
    );
    assert_eq!(threads(&w), before + 6);
}

/// T335 slice B (ASC2): `thread_spawn` copies its record in holding the caller's space alone, then resolves its handle and holds the target's alone.
#[test]
fn a_spawn_reads_its_record_holding_the_callers_space_then_holds_the_targets_alone() {
    let mut w = world();
    let plain = w.plain();
    w.record(plain);
    let a = [w.ph, REC, 56, 0, 0, 0];
    let mut own = ksys::Spaces::one(&w.us.shared.procs, 1);
    let rec = ksys::thread_spawn_record(
        &w.us,
        &mut own,
        &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
        1,
        a,
    )
    .expect("the record");
    assert_eq!(
        own.pids(),
        vec![1],
        "the record section holds the caller's space alone"
    );
    drop(own);
    let t = ksys::spawn_target(
        &kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
        &w.us.shared.procs,
        1,
        a[0],
    );
    assert_eq!(t, Some(2), "the handle resolved to the target first");
    let mut target = ksys::Spaces::one(&w.us.shared.procs, 2);
    assert_eq!(
        target.pids(),
        vec![2],
        "the rest holds the target's space alone"
    );
    let s = ksys::thread_spawn(
        &mut w.us,
        &mut target,
        &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
        (1, 10),
        a,
        &rec,
    )
    .expect("the thread is made");
    assert_eq!(s.pid, 2);
    assert!(
        s.stack.is_some(),
        "its stack was mapped in the target, under the target's lock alone"
    );
}

/// KLIM4 follow-up: a stack of more than `TABLE_CHUNK_PAGES` pages has its page tables built before the call's own section, a slice at a time, by the kernel's
/// caller (`thread_spawn_plan`): the section that maps it builds none when what was built is whole and at its place, says RETRY (and changes nothing) when it
/// is not, or when the caller slices and none was built, and builds them itself only for a caller that does not slice (0: this file's other tests).
#[test]
fn a_stack_longer_than_a_slice_has_its_tables_built_before_the_call() {
    let mut w = world();
    let big = (ksys::TABLE_CHUNK_PAGES + 512) * 4096;
    w.record([CODE, 7, 0x1234, big, 0, 0, 0]);
    let a = [w.ph, REC, 56, 0, 0, 0];
    let rec = {
        let mut own = ksys::Spaces::one(&w.us.shared.procs, 1);
        ksys::thread_spawn_record(
            &w.us,
            &mut own,
            &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
            1,
            a,
        )
        .expect("the record")
    };
    macro_rules! mem {
        () => {
            &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs)
        };
    }
    macro_rules! spawn {
        ($pre:expr) => {{
            let mut t = ksys::Spaces::one(&w.us.shared.procs, 2);
            ksys::thread_spawn_pre(&mut w.us, &mut t, mem!(), (1, 10), (a, $pre), &rec)
        }};
    }
    macro_rules! plan {
        ($rec:expr) => {{
            let mut t = ksys::Spaces::one(&w.us.shared.procs, 2);
            ksys::thread_spawn_planned(&mut w.us, &mut t, mem!(), (1, 10), a, $rec)
        }};
    }
    let tables = |w: &W| w.us.shared.procs[&2].aspace.held_ref().table_pages();
    // the plan: the stack's place and size, and the job to charge
    let plan = plan!(&rec).expect("a stack of more than a slice is planned");
    assert_eq!(plan.pages, big / 4096);
    assert!((STACK_ARENA_BASE..STACK_ARENA_END).contains(&plan.start));
    assert_eq!((plan.tpid, plan.done), (2, 0));
    assert_eq!(tables(&w), 0, "planning builds nothing");
    assert_eq!(
        w.us.shared.procs[&2].threads_alive(),
        0,
        "planning makes no thread"
    );
    // a small stack is not planned (its call builds its tables itself)
    let plain = w.plain();
    w.record(plain);
    let rec_small = {
        let mut own = ksys::Spaces::one(&w.us.shared.procs, 1);
        ksys::thread_spawn_record(&w.us, &mut own, mem!(), 1, a).expect("the record")
    };
    assert!(
        plan!(&rec_small).is_none(),
        "a default stack is not planned"
    );
    let used = w.pages_used(JobId::ROOT);
    // the caller slices and built none: RETRY, nothing made or charged
    let r = spawn!(ksys::SPAWN_SLICED);
    assert_eq!(r.err(), Some(ksys::SpawnErr::Stale));
    // tables that were built at another place, or at another generation of the space, are not the ones the call needs
    let gen = w.us.shared.procs[&2].aspace.held_ref().prune_gen();
    for pre in [
        ksys::spawn_pre(plan.start + 4096, plan.pages, gen),
        ksys::spawn_pre(plan.start, plan.pages, gen.wrapping_add(1)),
        ksys::spawn_pre(plan.start, plan.pages - 1, gen),
    ] {
        let r = spawn!(pre);
        assert_eq!(
            r.err(),
            Some(ksys::SpawnErr::Stale),
            "stale tables: the type, not a status"
        );
    }
    assert_eq!(
        (
            tables(&w),
            w.pages_used(JobId::ROOT),
            w.threads_charged(JobId::ROOT)
        ),
        (0, used, 0),
        "a refusal leaves nothing built or charged"
    );
    assert_eq!(w.us.shared.procs[&2].threads_alive(), 0);
    // whole tables at the stack's place: the call builds none (the slices were the caller's)
    let pre = ksys::spawn_pre(plan.start, plan.pages, gen);
    let mut s = spawn!(pre).expect("the stack is mapped");
    w.register(&mut s);
    assert_eq!(s.stack.unwrap().region, plan.start);
    assert_eq!(tables(&w), 0, "the call built no table of its own");
    // a caller that does not slice has the call build them whole
    let s2 = spawn!(0).expect("a second stack");
    assert!(
        tables(&w) >= big / (512 * 4096),
        "the call built the second stack's tables itself ({})",
        tables(&w)
    );
    drop(s2);
}

/// T372: the section that maps a stack finds the caller's tables stale only when a table of the stack's own range was freed since (the space's ring of frees,
/// `pruned_in`), says RETRY then to the kernel's caller, which builds what went and asks again with the new generation: ten stale rounds in a row, and the
/// eleventh spawns. A table freed elsewhere does not matter (up to the ring's eight; the ninth anywhere is stale).
#[test]
fn a_stack_whose_tables_a_sibling_frees_again_and_again_is_spawned_in_the_end() {
    let mut w = world();
    let big = (ksys::TABLE_CHUNK_PAGES + 512) * 4096;
    w.record([CODE, 7, 0x1234, big, 0, 0, 0]);
    let a = [w.ph, REC, 56, 0, 0, 0];
    let rec = {
        let mut own = ksys::Spaces::one(&w.us.shared.procs, 1);
        ksys::thread_spawn_record(
            &w.us,
            &mut own,
            &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
            1,
            a,
        )
        .expect("the record")
    };
    macro_rules! mem {
        () => {
            &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs)
        };
    }
    let plan = {
        let mut t = ksys::Spaces::one(&w.us.shared.procs, 2);
        ksys::thread_spawn_planned(&mut w.us, &mut t, mem!(), (1, 10), a, &rec)
            .expect("a large stack is planned")
    };
    let (start, pages) = (plan.start, plan.pages);
    // the caller's slices: every table of the stack's range built
    macro_rules! build {
        () => {{
            let sp = w.us.shared.procs[&2].aspace.held_mut();
            sp.reserve_tables(&mut w.mm, &mut w.jobs, JobId::ROOT, start, pages)
                .expect("tables");
            sp.prune_gen()
        }};
    }
    // another thread frees a table: `at` is a page of a range of its own that holds a table and no region
    macro_rules! free_at {
        ($at:expr) => {{
            let sp = w.us.shared.procs[&2].aspace.held_mut();
            sp.reserve_tables(&mut w.mm, &mut w.jobs, JobId::ROOT, $at, 1)
                .expect("a table to free");
            let g = sp.prune_gen();
            assert!(sp.release_tables(&mut w.mm, &mut w.jobs, JobId::ROOT, $at, 1) > 0);
            assert_eq!(sp.prune_gen(), g.wrapping_add(1));
        }};
    }
    macro_rules! spawn {
        ($pre:expr) => {{
            let mut t = ksys::Spaces::one(&w.us.shared.procs, 2);
            ksys::thread_spawn_pre(&mut w.us, &mut t, mem!(), (1, 10), (a, $pre), &rec)
        }};
    }
    let mut gen = build!();
    for round in 0..10u64 {
        // (a table inside the stack's range goes: the tables are stale, and the call says RETRY to the kernel, changing nothing)
        free_at!(start + (round * 3 + 1) * 512 * 4096);
        let r = spawn!(ksys::spawn_pre(start, pages, gen));
        assert_eq!(r.err(), Some(ksys::SpawnErr::Stale), "round {round}: stale");
        gen = build!();
    }
    // (frees elsewhere, as many as the ring holds: the tables are whole)
    for i in 0..8u64 {
        free_at!(start + pages * 4096 + (i + 4) * (2 << 20));
    }
    let r = spawn!(ksys::spawn_pre(start, pages, gen));
    let mut s = r.expect("the stack is mapped: a free elsewhere is no reason to refuse");
    w.register(&mut s);
    assert_eq!(s.stack.unwrap().region, start);
    // (one more free anywhere than the ring holds: stale again, a conservative answer that other threads' progress makes)
    let gen = build!();
    for i in 0..9u64 {
        free_at!(start + pages * 4096 + (i + 40) * (2 << 20));
    }
    let r = spawn!(ksys::spawn_pre(start, pages, gen));
    assert_eq!(
        r.err(),
        Some(ksys::SpawnErr::Stale),
        "nine frees since: stale"
    );
}

/// A `thread_spawn` that is refused gives the thread backstop's unit back exactly once, whichever step refused it: the checks of the record (a bad flag, a stack
/// the arena cannot hold, both of which release it themselves) and the steps after them (the job's pages: QUOTA at the stack's VMO). A unit given back twice
/// lets one thread too many in (the backstop test of the suite saw 4097 where 4096 is the limit).
///
/// Mutation check (by hand): release the unit again around `spawn_args` in `thread_spawn_locked` and the first two rows fail.
#[test]
fn a_refused_spawn_gives_its_thread_slot_back_exactly_once() {
    let mut w = world();
    let reserved = |w: &W| w.us.shared.thread_count.reserved() - w.us.shared.thread_count.stocked();
    let before = reserved(&w);
    let mut bad_flag = w.plain();
    bad_flag[5] = 1u64 << 63;
    assert_eq!(w.spawn(bad_flag), Err(Status::InvalidArgs));
    assert_eq!(reserved(&w), before, "a refusal of the flags");
    let mut huge = w.plain();
    huge[3] = abi::user::STACK_ARENA_END - abi::user::STACK_ARENA_BASE + 4096;
    assert_eq!(w.spawn(huge), Err(Status::NoMemory));
    assert_eq!(reserved(&w), before, "a stack the arena cannot hold");
    w.jobs
        .set_limits(
            JobId::ROOT,
            Limits {
                pages: w.pages_used(JobId::ROOT),
                ..Limits::UNLIMITED
            },
        )
        .unwrap();
    let plain = w.plain();
    assert_eq!(w.spawn(plain), Err(Status::Quota));
    assert_eq!(reserved(&w), before, "a refusal after the checks");
    w.jobs.set_limits(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let mut s = w.spawn(plain).expect("room again");
    w.register(&mut s);
    assert_eq!(reserved(&w), before + 1, "a thread holds its unit");
}

/// SGN1: `thread_self` names the one object the thread has, a new handle each call with [`Rights::THREAD_SELF`], and is refused (QUOTA) with nothing made
/// when the caller's table has no slot; `thread_suspend`'s flags word is checked, and the two counts are resumed each on its own.
#[test]
fn thread_self_names_the_one_object_and_the_two_counts_are_their_own() {
    let mut w = world();
    let mut s = w.spawn(w.plain()).unwrap();
    ksys::thread_registered_by_spawner(&mut w.us, 91, &mut s);
    assert_eq!(
        ksys::thread_suspend(&mut w.us, 1, 5, s.handle, 2),
        Err(Status::InvalidArgs)
    );
    ksys::thread_suspend(&mut w.us, 1, 5, s.handle, abi::suspend_flags::AT_USER).unwrap();
    assert_eq!(
        ksys::thread_resume(&mut w.us, 1, 5, s.handle, 0),
        Err(Status::BadState),
        "the plain count is 0"
    );
    ksys::thread_resume(&mut w.us, 1, 5, s.handle, abi::suspend_flags::AT_USER).unwrap();
    let own = |w: &mut W| {
        let p = w.us.shared.procs.get(&2).unwrap();
        let parts = w.us.parts;
        let objs = &mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec);
        ksys::thread_self(parts, objs, &p.handles, &mut w.jobs, (2, p.job), 91)
    };
    let a = own(&mut w).unwrap();
    let b = own(&mut w).unwrap();
    assert_ne!(a, b);
    let mut fill = 0;
    let p = w.us.shared.procs.get(&2).unwrap();
    while p.handles.held_ref().room() > 0 {
        p.handles
            .held_mut()
            .duplicate(
                &mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
                abi::Handle(a),
                abi::rights::Rights::THREAD_SELF,
            )
            .unwrap();
        fill += 1;
        assert!(fill <= 1 << 20, "the table has a limit");
    }
    assert_eq!(own(&mut w), Err(Status::Quota));
}

/// WN2: the order the kernel's spawner makes a thread in: the record is taken before the call, bound where the thread gets its id (before the thread is
/// registered, so before it can run), and it names the thread with nothing registered and no word matched. This is the `kcore` half, the steps made by
/// hand: that the kernel's spawner makes them is seen only on the machine (the suite's `a_threads_first_wait_admits_nothing`: a new thread has its
/// record, bound to it, before its first blocking call).
#[test]
fn a_spawned_thread_has_its_wait_record_before_it_runs() {
    let mut w = world();
    let reg = w.us.shared.reg.shared().clone();
    let free = reg.recs().free_len();
    let hold = reg.obs_hold().expect("a free record");
    assert_eq!(reg.recs().free_len(), free - 1);
    let mut s = w.spawn(w.plain()).unwrap();
    let tid = 1000 + w.us.parts.count() as u64;
    let rec = hold.keep();
    reg.obs_bind(rec, tid);
    w.register(&mut s);
    assert_eq!(reg.recs().thread(rec), Some(tid));
    assert_eq!(reg.obs_matched(rec), None);
    assert!(w.us.shared.reg.obs_registration_of(rec).is_none());
    reg.obs_retire(rec);
    assert_eq!(reg.recs().free_len(), free);
}

/// WN2: a record held for a spawn that is then refused goes back when the hold is dropped (`kcore::observe::ObsHold`, what `PreparedThread` holds).
#[test]
fn a_refused_spawn_gives_its_wait_record_back() {
    let mut w = world();
    let reg = w.us.shared.reg.shared().clone();
    let free = reg.recs().free_len();
    {
        let _hold = reg.obs_hold().expect("a free record");
        // (an entry that is not executable: refused after the record was taken)
        let mut rec = w.plain();
        rec[0] = CODE + 0x10_000;
        assert!(w.spawn(rec).is_err());
    }
    assert_eq!(reg.recs().free_len(), free);
}

/// A record rewritten since the plan, from a stack to the caller's own, is stale: nothing stays of the call, neither the handle it had made nor the
/// thread's charge (the next round makes both again).
#[test]
fn a_record_that_lost_its_stack_since_the_plan_leaves_no_handle_and_no_charge() {
    let mut w = world();
    let mut r = w.plain();
    r[5] = u64::from(sp::CALLER_STACK) << 32;
    r[6] = BASE + 0x10_000;
    w.record(r);
    let a = [w.ph, REC, 56, 0, 0, 0];
    let rec = {
        let mut own = ksys::Spaces::one(&w.us.shared.procs, 1);
        ksys::thread_spawn_record(
            &w.us,
            &mut own,
            &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
            1,
            a,
        )
        .expect("the record")
    };
    let room = |w: &W| w.us.shared.procs[&1].handles.with_table(|t| t.room());
    let before = (room(&w), w.threads_charged(JobId::ROOT));
    let pre = ksys::spawn_pre(STACK_ARENA_BASE, 16, 0);
    let r = {
        let mut t = ksys::Spaces::one(&w.us.shared.procs, 2);
        ksys::thread_spawn_pre(
            &mut w.us,
            &mut t,
            &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
            (1, 10),
            (a, pre),
            &rec,
        )
    };
    assert_eq!(r.err(), Some(ksys::SpawnErr::Stale));
    assert_eq!((room(&w), w.threads_charged(JobId::ROOT)), before);
}

/// HR2 (acceptance): a thread is charged, when it is made, for the section its calls can hold. A job whose kernel-bytes limit admitted eight threads by
/// the record and stack alone admits fewer, the refusal is the limit's (QUOTA), and when the threads are gone the job has all its bytes back.
#[test]
fn a_threads_section_is_charged_when_it_is_made() {
    use kcore::job::{Jobs, Payer};
    let mut jobs = Jobs::new();
    let without = kcore::job::THREAD_BASE_BYTES + ksys::KSTACK_PAGES * 4096;
    let j = jobs
        .create(
            JobId::ROOT,
            Limits {
                kernel_bytes: 8 * without,
                ..Limits::UNLIMITED
            },
        )
        .unwrap();
    let mut admitted = 0u64;
    let refusal = loop {
        match ksys::charge_thread(&mut jobs, Payer::unpoliced(j)) {
            Ok(()) => admitted += 1,
            Err(e) => break e,
        }
    };
    assert_eq!(refusal, kcore::job::JobError::Exceeded, "the job's limit");
    // (fewer, by what the section adds: as many as the limit holds of a thread's whole cost)
    let cost = without + kcore::job::THREAD_SECTION_BYTES;
    assert_eq!(admitted, 8 * without / cost, "the section is paid for");
    assert!(admitted < 8);
    for _ in 0..admitted {
        ksys::credit_thread(&mut jobs, j);
    }
    assert_eq!(jobs.usage(j).unwrap().get(Resource::KernelBytes), 0);
}
