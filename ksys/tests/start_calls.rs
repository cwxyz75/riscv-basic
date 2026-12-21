//! `process_start` on the host (TS3c): the error rows in order, the channel end that moves into the new process as its handle 1, and nothing
//! changed on any failure.
use abi::rights::Rights;
use abi::status::Status;
use abi::user::{BASE, TOP};
use kcore::aspace::{AddressSpace, Vmos};
use kcore::frame::FrameDb;
use kcore::ipc::{self, Quota};
use kcore::job::{JobId, Limits, Resource};
use kcore::pagetable::{PageTable, Perms};
use kcore::Mm;
use ksys::{ProcState, Process, UserState};

mod common;
use common::FakeMem;

const CODE: u64 = 0x40_0000;
/// The caller's page for the `process_start` record (AC3: the arguments travel in a `(ptr, size)` record).
const REC: u64 = BASE + 0x30_000;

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
    jobs: kcore::job::Jobs,
    mm: Mm<FakeMem>,
    vmos: Vmos,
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
    let vr_2348 = vmos.vr(code);
    us.shared
        .procs
        .get(&2)
        .unwrap()
        .aspace
        .held_mut()
        .map_region(&mut vmos, CODE, 1, vr_2348, 0, Perms::RX.user())
        .unwrap();
    let data = vmos.create(&mut jobs, 1).id;
    let vr_2596 = vmos.vr(data);
    us.shared
        .procs
        .get(&2)
        .unwrap()
        .aspace
        .held_mut()
        .map_region(&mut vmos, CODE + 0x10_000, 1, vr_2596, 0, Perms::RW.user())
        .unwrap();
    // the caller's page for the record, committed now so that no test's measurements see it
    let recv = vmos.create(&mut jobs, 1).id;
    let vr_2925 = vmos.vr(recv);
    us.shared
        .procs
        .get(&1)
        .unwrap()
        .aspace
        .held_mut()
        .map_region(&mut vmos, REC, 1, vr_2925, 0, Perms::RW.user())
        .unwrap();
    kcore::usercopy::copy_to_user_in(
        us.shared.procs.get(&1).unwrap().aspace.held_mut(),
        &mut kcore::vmofam::Single::new(&mut mm, &mut vmos, &mut jobs),
        REC,
        &[0u8; 64],
    )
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
    us.shared
        .procs
        .get(&2)
        .unwrap()
        .aspace
        .life()
        .force(kcore::procstate::CREATED, None, None);
    // (process 2's region records are charged to its job from now on, as a real process's are: T297)
    us.shared
        .procs
        .get(&2)
        .unwrap()
        .aspace
        .held_mut()
        .set_meter(JobId::ROOT);
    // (and the two regions already there are paid for, so the tests below see only their own charges)
    us.shared
        .procs
        .get(&2)
        .unwrap()
        .aspace
        .held_mut()
        .reserve_regions(&mut jobs, 0)
        .unwrap();
    W {
        us,
        jobs,
        mm,
        vmos,
        ph: h.0,
    }
}

impl W {
    /// A bootstrap channel end in process 1 (both ends are its own), with the rights a creator holds.
    fn channel(&mut self) -> u64 {
        let p = self.us.shared.procs.get(&1).unwrap();
        let (a, _b) = ipc::channel_create_in(
            &mut kcore::ipc::Kobjs::new(&self.us.shared.reg, &mut self.us.sec),
            p.handles.held_mut(),
            &mut Quota::new(&mut self.jobs, kcore::job::Payer::unpoliced(JobId::ROOT)),
        )
        .unwrap();
        a.0
    }
    /// Write the record (`entry`, `sp`, `bootstrap`, `arg`, `features`) and give the call's arguments: `[process, record, size]`.
    fn args(&mut self, ph: u64, rec: [u64; 5]) -> [u64; 6] {
        let bytes: Vec<u8> = rec.iter().flat_map(|v| v.to_le_bytes()).collect();
        kcore::usercopy::copy_to_user_in(
            self.us.shared.procs.get(&1).unwrap().aspace.held_mut(),
            &mut kcore::vmofam::Single::new(&mut self.mm, &mut self.vmos, &mut self.jobs),
            REC,
            &bytes,
        )
        .unwrap();
        [ph, REC, abi::start_record::BYTES as u64, 0, 0, 0]
    }
    fn start(
        &mut self,
        ph: u64,
        entry: u64,
        sp: u64,
        bh: u64,
        arg: u64,
    ) -> Result<(ksys::ThreadStart, u8), Status> {
        self.start_with(ph, entry, sp, bh, arg, 0)
    }
    fn start_with(
        &mut self,
        ph: u64,
        entry: u64,
        sp: u64,
        bh: u64,
        arg: u64,
        features: u64,
    ) -> Result<(ksys::ThreadStart, u8), Status> {
        let a = self.args(ph, [entry, sp, bh, arg, features]);
        let mut s = ksys::process_start_sections(
            &mut self.us,
            &mut kcore::vmofam::Single::new(&mut self.mm, &mut self.vmos, &mut self.jobs),
            &mut ksys::NoMap,
            1,
            a,
        )?;
        // (the kernel's spawner gives the first thread its tid and registers it in the same section: that puts it in the process's set and its count)
        let tid = 1000 + self.us.parts.count() as u64;
        // (the start is read from the register image, which the registration moves into the thread's record)
        let start = s.start();
        ksys::thread_registered_by_spawner(&mut self.us, tid, &mut s);
        Ok((start, s.prio))
    }
    /// A handle in process 2 (the target), as `process_clone_handles` would leave one.
    fn target_handle(&mut self) -> abi::Handle {
        let t = self.us.shared.procs.get(&2).unwrap();
        ipc::event_create(
            &mut kcore::ipc::Kobjs::new(&self.us.shared.reg, &mut self.us.sec),
            t.handles.held_mut(),
        )
        .unwrap()
    }
    fn threads(&self, job: JobId) -> u64 {
        self.jobs.usage(job).unwrap().get(Resource::Threads)
    }
}

const SP: u64 = BASE + 0x10_000;

#[test]
fn the_channel_end_moves_in_as_handle_one_and_the_process_runs() {
    let mut w = world();
    let bh = w.channel();
    let (token, prio) = w.start(w.ph, CODE, SP, bh, 99).unwrap();
    assert_eq!(prio, 10);
    let t = &w.us.shared.procs[&2];
    assert_eq!(
        (t.state(), t.threads_alive(), t.entry(), t.arg()),
        (ProcState::Running, 1, CODE, 99)
    );
    assert!(
        t.handles.held_ref().get(abi::BOOTSTRAP_HANDLE).is_ok(),
        "handle 1 of the new process"
    );
    assert!(
        w.us.procs[&1]
            .handles
            .held_ref()
            .get(abi::Handle(bh))
            .is_err(),
        "the caller no longer holds the end"
    );
    let st = &token;
    assert_eq!((st.pid, st.entry, st.sp, st.arg), (2, CODE, SP, 99));
    assert_eq!(w.threads(JobId::ROOT), 1);
    // a process is started once
    let bh2 = w.channel();
    assert_eq!(w.start(w.ph, CODE, SP, bh2, 0), Err(Status::BadState));
}

#[test]
fn the_error_rows_in_order() {
    let mut w = world();
    let bh = w.channel();
    assert_eq!(w.start(0x999, CODE, SP, bh, 0), Err(Status::BadHandle));
    assert_eq!(w.start(w.ph, CODE, SP, 0x999, 0), Err(Status::BadHandle));
    // a channel where a process is wanted, a process where a channel is wanted
    assert_eq!(w.start(bh, CODE, SP, bh, 0), Err(Status::WrongType));
    assert_eq!(w.start(w.ph, CODE, SP, w.ph, 0), Err(Status::WrongType));
    // rights: MANAGE on the process, TRANSFER on the channel end
    let weak_p =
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
    assert_eq!(
        w.start(weak_p.0, CODE, SP, bh, 0),
        Err(Status::AccessDenied)
    );
    let weak_c =
        w.us.shared
            .procs
            .get(&1)
            .unwrap()
            .handles
            .held_mut()
            .duplicate(
                &mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
                abi::Handle(bh),
                Rights::READ,
            )
            .unwrap();
    assert_eq!(
        w.start(w.ph, CODE, SP, weak_c.0, 0),
        Err(Status::AccessDenied)
    );
    // the entry and the stack
    assert_eq!(
        w.start(w.ph, CODE + 0x10_000, SP, bh, 0),
        Err(Status::InvalidArgs),
        "entry in a data page"
    );
    assert_eq!(
        w.start(w.ph, CODE, SP + 8, bh, 0),
        Err(Status::InvalidArgs),
        "sp unaligned"
    );
    assert_eq!(
        w.start(w.ph, CODE, TOP + 16, bh, 0),
        Err(Status::InvalidArgs),
        "sp above the range"
    );
    // a process that has been started, ended or killed
    w.us.shared.procs.get(&2).unwrap().aspace.set_killed(1);
    assert_eq!(w.start(w.ph, CODE, SP, bh, 0), Err(Status::BadState));
}

/// T315: a process whose handle table holds a handle (`process_clone_handles` fills it) cannot be started: the bootstrap channel must become handle 1, so
/// the call is BAD_STATE, as for a started process, and changes nothing (it never reaches the assertion that the first handle is value 1).
#[test]
fn a_process_whose_table_holds_handles_is_not_started() {
    let mut w = world();
    let bh = w.channel();
    let held = {
        let t = w.us.shared.procs.get(&2).unwrap();
        ipc::event_create(
            &mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
            t.handles.held_mut(),
        )
        .unwrap()
    };
    assert_eq!(w.start(w.ph, CODE, SP, bh, 0), Err(Status::BadState));
    assert_eq!(w.us.procs[&2].state(), ProcState::Created);
    assert!(
        w.us.procs[&1]
            .handles
            .held_ref()
            .get(abi::Handle(bh))
            .is_ok(),
        "the caller keeps the channel end"
    );
    assert_eq!(w.threads(JobId::ROOT), 0);
    // closing the handle again does not help: the slot has been used, and the next handle in it would not be value 1 (a kernel assertion once)
    w.us.shared
        .procs
        .get(&2)
        .unwrap()
        .handles
        .held_mut()
        .close(
            &mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
            held,
        )
        .unwrap();
    assert_eq!(w.start(w.ph, CODE, SP, bh, 0), Err(Status::BadState));
}

/// KLIM5: a table a clone is filling is not started, with a bootstrap channel or without one (a table with no slot yet included: the room is being made), and
/// nothing changes. (The clone is begun by hand on the target's table: this harness has `process_start` and no clone steps.)
#[test]
fn start_during_a_clone_is_bad_state() {
    let mut w = world();
    let bh = w.channel();
    // a clone of a source of 600 slots begins in the target (no slot yet, then some): as `process_clone_handles` marks it
    let t = w.us.shared.procs.get(&2).unwrap();
    t.handles.held_mut().clone_begin(600, 64).unwrap();
    assert!(t.handles.held_ref().is_cloning());
    assert_eq!(w.start(w.ph, CODE, SP, bh, 0), Err(Status::BadState));
    assert_eq!(
        w.start_with(w.ph, CODE, SP, 0, 0, NB),
        Err(Status::BadState),
        "NO_BOOTSTRAP does not start a half-made table either"
    );
    assert_eq!(w.us.procs[&2].state(), ProcState::Created);
    assert_eq!(w.threads(JobId::ROOT), 0);
    assert!(
        w.us.procs[&1]
            .handles
            .held_ref()
            .get(abi::Handle(bh))
            .is_ok(),
        "the caller keeps the channel end"
    );
}

const NB: u64 = abi::start_features::NO_BOOTSTRAP;

/// OD238: with NO_BOOTSTRAP a process whose table has held a handle is started (BAD_STATE without it, above): its handles are what they were, no channel is
/// made or moved, and the bootstrap argument is 0.
#[test]
fn no_bootstrap_starts_a_process_whose_table_holds_handles_and_inserts_nothing() {
    let mut w = world();
    let held = w.target_handle();
    // a slot that was used and is free again counts too (the table "has held a handle")
    let used = w.target_handle();
    w.us.shared
        .procs
        .get(&2)
        .unwrap()
        .handles
        .held_mut()
        .close(
            &mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
            used,
        )
        .unwrap();
    let bh = w.channel();
    let (before_len, caller_len) = (
        w.us.procs[&2].handles.held_mut().len(),
        w.us.procs[&1].handles.held_mut().len(),
    );
    assert_eq!(w.start(w.ph, CODE, SP, bh, 0), Err(Status::BadState));
    let bytes_before = w.us.procs[&2].handles.held_mut().slot_bytes();
    let (token, prio) = w.start_with(w.ph, CODE, SP, 0, 77, NB).unwrap();
    assert_eq!(
        w.us.procs[&2].handles.held_mut().slot_bytes(),
        bytes_before,
        "no room was reserved for a bootstrap handle"
    );
    assert_eq!(prio, 10);
    let t = &w.us.shared.procs[&2];
    assert_eq!(
        (t.state(), t.threads_alive(), t.entry(), t.arg()),
        (ProcState::Running, 1, CODE, 77)
    );
    assert_eq!(
        t.handles.held_mut().len(),
        before_len,
        "nothing was inserted"
    );
    assert!(
        t.handles.held_ref().get(held).is_ok(),
        "the clone's handle keeps its value"
    );
    assert_eq!(
        w.us.procs[&1].handles.held_mut().len(),
        caller_len,
        "nothing left the caller"
    );
    let st = &token;
    assert_eq!((st.pid, st.entry, st.sp, st.arg), (2, CODE, SP, 77));
    assert_eq!(w.threads(JobId::ROOT), 1);
    // a process is started once, with the bit or without
    assert_eq!(
        w.start_with(w.ph, CODE, SP, 0, 0, NB),
        Err(Status::BadState)
    );
}

/// OD238: a NO_BOOTSTRAP start leaves the table's generations alone: the test hook that sets the first generation (a test kernel's AB3) is not applied
/// to a table that was cloned, so a handle made there afterwards has the generation the table's own history gives it.
#[test]
fn no_bootstrap_does_not_reset_the_first_generation() {
    let mut w = world();
    let held = w.target_handle();
    let want = w.target_handle(); // the next value the table hands out, learned by making and closing one
    w.us.shared
        .procs
        .get(&2)
        .unwrap()
        .handles
        .held_mut()
        .close(
            &mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
            want,
        )
        .unwrap();
    w.us.first_handle_gen = 12345;
    w.start_with(w.ph, CODE, SP, 0, 0, NB).unwrap();
    let t = w.us.shared.procs.get(&2).unwrap();
    assert!(t.handles.held_ref().get(held).is_ok());
    let next = ipc::event_create(
        &mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
        t.handles.held_mut(),
    )
    .unwrap();
    assert_ne!(next, want, "a closed slot's old value is never reused (H2)");
    // (the closed slot is reused first; the next handle needs a slot never used, which is where the hook's generation would show)
    let fresh = ipc::event_create(
        &mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
        t.handles.held_mut(),
    )
    .unwrap();
    assert!(
        (fresh.0 >> 24) < 12345,
        "the hook's generation was not applied: {:#x}",
        fresh.0
    );
}

/// OD238: the bit is accepted for a process with an empty table too: it then has no handles at all (not even a bootstrap channel).
#[test]
fn no_bootstrap_for_an_empty_table_leaves_it_empty() {
    let mut w = world();
    w.start_with(w.ph, CODE, SP, 0, 5, NB).unwrap();
    let t = &w.us.shared.procs[&2];
    assert_eq!(
        (t.state(), t.handles.held_mut().len()),
        (ProcState::Running, 0)
    );
    assert_eq!(
        t.handles.held_mut().slot_bytes(),
        0,
        "and no room was made for one"
    );
    assert!(t.handles.held_ref().get(abi::BOOTSTRAP_HANDLE).is_err());
}

/// OD238: with the bit the bootstrap argument must be 0 (INVALID_ARGS: a channel passed would have nowhere to go), whatever it names, and the call
/// changes nothing; the checks that come before it keep their places.
#[test]
fn no_bootstrap_refuses_a_bootstrap_argument_and_keeps_the_other_rows() {
    let mut w = world();
    let bh = w.channel();
    let _held = w.target_handle();
    assert_eq!(
        w.start_with(w.ph, CODE, SP, bh, 0, NB),
        Err(Status::InvalidArgs)
    );
    assert_eq!(
        w.start_with(w.ph, CODE, SP, 0x999, 0, NB),
        Err(Status::InvalidArgs),
        "a bad handle value is not looked at: the argument is simply not 0"
    );
    assert!(
        w.us.procs[&1]
            .handles
            .held_ref()
            .get(abi::Handle(bh))
            .is_ok(),
        "the caller keeps the channel end"
    );
    // the process handle: BAD_HANDLE, WRONG_TYPE, ACCESS_DENIED come first
    assert_eq!(
        w.start_with(0x999, CODE, SP, 0, 0, NB),
        Err(Status::BadHandle)
    );
    assert_eq!(w.start_with(bh, CODE, SP, 0, 0, NB), Err(Status::WrongType));
    let weak_p =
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
    assert_eq!(
        w.start_with(weak_p.0, CODE, SP, 0, 0, NB),
        Err(Status::AccessDenied)
    );
    // (a bootstrap argument that is not 0 comes after the feature rows: NOT_SUPPORTED and an unknown bit win over it)
    assert_eq!(
        w.start_with(
            w.ph,
            CODE,
            SP,
            bh,
            0,
            NB | abi::start_features::LANDING_PADS
        ),
        Err(Status::NotSupported)
    );
    assert_eq!(
        w.start_with(w.ph, CODE, SP, bh, 0, NB | 16),
        Err(Status::InvalidArgs)
    );
    // the other feature bits: the named ones NOT_SUPPORTED, the rest INVALID_ARGS, with or without NO_BOOTSTRAP
    for (f, want) in [
        (NB | abi::start_features::LANDING_PADS, Status::NotSupported),
        (NB | abi::start_features::ALL, Status::NotSupported),
        (NB | 16, Status::InvalidArgs),
        (NB | (1 << 63), Status::InvalidArgs),
        (
            NB | 16 | abi::start_features::LANDING_PADS,
            Status::InvalidArgs,
        ),
    ] {
        assert_eq!(w.start_with(w.ph, CODE, SP, 0, 0, f), Err(want), "{f:#x}");
    }
    // the entry and the stack, the process's state
    assert_eq!(
        w.start_with(w.ph, CODE + 0x10_000, SP, 0, 0, NB),
        Err(Status::InvalidArgs)
    );
    assert_eq!(
        w.start_with(w.ph, CODE, SP + 8, 0, 0, NB),
        Err(Status::InvalidArgs)
    );
    w.us.shared.procs.get(&2).unwrap().aspace.set_killed(1);
    assert_eq!(
        w.start_with(w.ph, CODE, SP, 0, 0, NB),
        Err(Status::BadState)
    );
    w.us.shared
        .procs
        .get(&2)
        .unwrap()
        .aspace
        .life()
        .force(kcore::procstate::CREATED, None, None);
    assert_eq!(w.us.procs[&2].state(), ProcState::Created);
    assert_eq!(w.threads(JobId::ROOT), 0);
    // and none of the refusals spent anything: the start still works
    w.start_with(w.ph, CODE, SP, 0, 0, NB).unwrap();
}

/// OD238: a refused no-bootstrap start (a thread limit) changes nothing and can be retried.
#[test]
fn a_refused_no_bootstrap_start_changes_nothing() {
    let mut w = world();
    let held = w.target_handle();
    let tight = w
        .jobs
        .create(
            JobId::ROOT,
            Limits {
                threads: 0,
                ..Limits::UNLIMITED
            },
        )
        .unwrap();
    w.us.procs.get_mut(&2).unwrap().job = tight;
    assert_eq!(w.start_with(w.ph, CODE, SP, 0, 0, NB), Err(Status::Quota));
    assert_eq!(w.threads(tight), 0);
    assert_eq!(w.us.procs[&2].state(), ProcState::Created);
    assert!(w.us.procs[&2].handles.held_ref().get(held).is_ok());
    w.us.procs.get_mut(&2).unwrap().job = JobId::ROOT;
    w.start_with(w.ph, CODE, SP, 0, 0, NB).unwrap();
}

#[test]
fn every_refusal_changes_nothing() {
    let mut w = world();
    let bh = w.channel();
    let snapshot = |w: &W| {
        (
            w.threads(JobId::ROOT),
            w.us.procs[&1].handles.held_mut().len(),
            w.us.procs[&2].handles.held_mut().len(),
            w.us.procs[&2].state(),
        )
    };
    let before = snapshot(&w);
    // the job's thread limit
    let tight = w
        .jobs
        .create(
            JobId::ROOT,
            Limits {
                threads: 0,
                ..Limits::UNLIMITED
            },
        )
        .unwrap();
    w.us.procs.get_mut(&2).unwrap().job = tight;
    assert_eq!(w.start(w.ph, CODE, SP, bh, 0), Err(Status::Quota));
    assert_eq!((w.threads(tight), w.threads(JobId::ROOT)), (0, before.0));
    // the system-wide thread limit
    w.us.procs.get_mut(&2).unwrap().job = JobId::ROOT;
    let mut fake = Vec::new();
    for t in 0..abi::limits::MAX_USER_THREADS as u64 {
        w.us.add_thread(1_000_000 + t, 1, None).unwrap();
        fake.push(1_000_000 + t);
    }
    assert_eq!(w.start(w.ph, CODE, SP, bh, 0), Err(Status::NoMemory));
    for t in fake {
        w.us.unregister_thread(t, &mut w.jobs).unwrap();
    }
    assert_eq!(
        snapshot(&w),
        before,
        "the channel end is still the caller's and the process is as it was"
    );
    // and the retry succeeds: handle 1 was not taken
    w.start(w.ph, CODE, SP, bh, 0).unwrap();
}

/// AC4 (P5): the first thread is a thread of the process's job: a job whose creation policy denies threads (itself or above it) refuses the start with
/// ACCESS_DENIED, and the process is as it was (the end is still the caller's, and the retry in a job that allows them succeeds).
#[test]
fn a_job_that_denies_threads_refuses_the_start_and_changes_nothing() {
    let mut w = world();
    let bh = w.channel();
    let denying = w
        .jobs
        .create(
            JobId::ROOT,
            Limits {
                deny: abi::deny::THREAD,
                ..Limits::UNLIMITED
            },
        )
        .unwrap();
    let below = w.jobs.create(denying, Limits::UNLIMITED).unwrap();
    for j in [denying, below] {
        w.us.procs.get_mut(&2).unwrap().job = j;
        let held = w.us.procs[&1].handles.held_mut().len();
        assert_eq!(w.start(w.ph, CODE, SP, bh, 0), Err(Status::AccessDenied));
        assert_eq!(w.threads(j), 0, "no thread was charged");
        assert_eq!(w.us.procs[&2].state(), ProcState::Created);
        assert_eq!(
            w.us.procs[&1].handles.held_mut().len(),
            held,
            "the end stayed"
        );
    }
    w.us.procs.get_mut(&2).unwrap().job = JobId::ROOT;
    w.start(w.ph, CODE, SP, bh, 0).unwrap();
}

/// AB7: a stand-in for the kernel's mapper of the system library: it maps a text and a data segment for real (`ksys::lib_map`, the code the kernel's
/// mapper is made of), so the records and tables the mapping charges, and what a failure gives back, are tested here (T297).
struct FakeLib {
    segs: Vec<ksys::LibSeg>,
    maps: u32,
    unmaps: u32,
    fail: Option<Status>,
}

const LIB_BASE: u64 = 0x4_0000_0000;
/// (the data page is a gigabyte after the text, so that the two need tables of their own)
const LIB_SPAN: u64 = (0x4_0000 + 1) * 4096;

fn lib_segs(vmos: &mut Vmos, jobs: &mut kcore::job::Jobs) -> Vec<ksys::LibSeg> {
    let v3 = vmos.create(jobs, 3).id;
    let vr3 = vmos.vr(v3);
    let v1 = vmos.create(jobs, 1).id;
    let vr1 = vmos.vr(v1);
    vec![
        ksys::LibSeg {
            vmo: vr3,
            first: 0,
            pages: 3,
            perms: Perms::RX.user(),
        },
        ksys::LibSeg {
            vmo: vr1,
            first: 0x4_0000,
            pages: 1,
            perms: Perms::R.user(),
        },
    ]
}

impl ksys::StartMap<FakeMem> for FakeLib {
    fn map(
        &mut self,
        aspace: &mut AddressSpace,
        mem: &mut dyn kcore::vmofam::MemAccess<FakeMem>,
        job: JobId,
    ) -> Result<(ksys::LibRange, u64), Status> {
        if let Some(e) = self.fail {
            return Err(e);
        }
        ksys::lib_map(mem, job, aspace, (LIB_BASE, LIB_SPAN, &self.segs))?;
        self.maps += 1;
        Ok((
            ksys::LibRange {
                base: LIB_BASE,
                text_start: LIB_BASE,
                text_end: LIB_BASE + 0x3000,
            },
            LIB_SPAN,
        ))
    }
    fn unmap(
        &mut self,
        aspace: &mut AddressSpace,
        mem: &mut dyn kcore::vmofam::MemAccess<FakeMem>,
        job: JobId,
        range: ksys::LibRange,
        span: u64,
    ) {
        ksys::lib_unmap(mem, job, aspace, (range.base, span, &self.segs));
        self.unmaps += 1;
    }
}

impl W {
    /// What the job and the space of process 2 hold: (pages, kernel bytes, tables, records paid, regions, free frames).
    fn held(&self, job: JobId) -> (u64, u64, u64, u64, usize, usize) {
        let a = self.us.procs[&2].aspace.held_ref();
        (
            self.jobs.usage(job).unwrap().get(Resource::Pages),
            self.jobs.usage(job).unwrap().get(Resource::KernelBytes),
            a.table_pages(),
            a.regions_paid(),
            a.region_count(),
            self.mm.db.free_count(),
        )
    }
}

/// A `FakeLib` over the world's own memory and a fresh pair of library segments.
macro_rules! fake_lib {
    ($w:expr, $segs:expr, $fail:expr) => {{
        FakeLib {
            segs: $segs,
            maps: 0,
            unmaps: 0,
            fail: $fail,
        }
    }};
}

#[test]
fn the_system_library_is_mapped_recorded_charged_and_passed_in_a2() {
    let mut w = world();
    let bh = w.channel();
    let segs = lib_segs(&mut w.vmos, &mut w.jobs);
    let before = w.held(JobId::ROOT);
    let frames0 = w.jobs.kernel_frames();
    let mut lib = fake_lib!(w, segs, None);
    let a = w.args(w.ph, [CODE, SP, bh, 0, 0]);
    let token = ksys::process_start_sections(
        &mut w.us,
        &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
        &mut lib,
        1,
        a,
    )
    .unwrap()
    .start();
    assert_eq!((lib.maps, lib.unmaps), (1, 0));
    let t = &w.us.shared.procs[&2];
    assert_eq!(t.libsys().base, 0x4_0000_0000);
    assert_eq!(t.libsys().text_end, 0x4_0000_3000);
    assert_eq!(
        token.a2, 0x4_0000_0000,
        "the first thread gets the base in a2"
    );
    // two regions, and the tables of two walks: the text's and the data page's (a leaf, a middle and the top-level slot's table each, the root's being
    // the process's own); each page of tables and each record is charged to the job, exactly (T297), the tables in kernel bytes (T254)
    let after = w.held(JobId::ROOT);
    let tables = after.2 - before.2;
    assert_eq!(tables, 4, "{tables} tables for two far-apart segments");
    assert_eq!(after.3 - before.3, 2, "two records paid");
    assert_eq!(after.4 - before.4, 2, "two regions");
    assert_eq!(after.0 - before.0, 0, "pages: none (T254)");
    assert_eq!(
        w.jobs.kernel_frames() - frames0,
        ksys::KSTACK_PAGES + tables,
        "kernel frames: the kernel stack and the tables"
    );
    // (the same start with no library, in a world of its own, says what the thread alone costs in kernel bytes)
    let mut bare = world();
    let bbh = bare.channel();
    let b0 = bare.held(JobId::ROOT);
    bare.start(bare.ph, CODE, SP, bbh, 0).unwrap();
    let b1 = bare.held(JobId::ROOT);
    assert_eq!(
        (after.1 - before.1) - (b1.1 - b0.1),
        2 * kcore::job::REGION_RECORD_BYTES + tables * 4096,
        "kernel bytes: the two records and the tables, and nothing else but what a start costs"
    );
    assert_eq!(
        before.5 - after.5,
        usize::try_from(tables).unwrap(),
        "and the frames the tables took"
    );
}

#[test]
fn a_library_that_cannot_be_mapped_leaves_the_process_as_it_was() {
    let mut w = world();
    let bh = w.channel();
    let segs = lib_segs(&mut w.vmos, &mut w.jobs);
    let before = w.held(JobId::ROOT);
    let mut lib = fake_lib!(w, segs, Some(Status::NoMemory));
    let a = w.args(w.ph, [CODE, SP, bh, 0, 0]);
    let r = ksys::process_start_sections(
        &mut w.us,
        &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
        &mut lib,
        1,
        a,
    );
    assert_eq!(r.err(), Some(Status::NoMemory));
    assert_eq!(w.us.procs[&2].state(), ProcState::Created);
    assert!(
        w.us.procs[&1]
            .handles
            .held_ref()
            .get(abi::Handle(bh))
            .is_ok(),
        "the caller still holds the end"
    );
    assert_eq!(w.threads(JobId::ROOT), 0, "no thread is charged");
    assert_eq!(w.held(JobId::ROOT), before);
}

/// T297: the records of a library's segments are charged, the first segment is mapped and its tables built, and then the second segment's tables are
/// refused (the job's kernel-bytes limit, T254): the first segment is unmapped, its tables and both records given back, and nothing is left charged
/// or built.
#[test]
fn a_library_whose_second_segment_is_refused_gives_everything_back() {
    // what a start with no library costs in kernel bytes, in a world of its own
    let mut bare = world();
    let bbh = bare.channel();
    let b0 = bare.held(JobId::ROOT);
    bare.start(bare.ph, CODE, SP, bbh, 0).unwrap();
    let start = bare.held(JobId::ROOT).1 - b0.1;
    let mut w = world();
    let bh = w.channel();
    // a job with room for the start, the two records, the first segment's three tables, and a byte short of the second segment's table
    let tight = w
        .jobs
        .create(
            JobId::ROOT,
            Limits {
                kernel_bytes: start + 2 * kcore::job::REGION_RECORD_BYTES + 4 * 4096 - 1,
                ..Limits::UNLIMITED
            },
        )
        .unwrap();
    w.us.procs.get_mut(&2).unwrap().job = tight;
    w.us.shared
        .procs
        .get(&2)
        .unwrap()
        .aspace
        .held_mut()
        .set_meter(tight);
    let segs = lib_segs(&mut w.vmos, &mut w.jobs);
    let before = w.held(tight);
    let mut lib = fake_lib!(w, segs, None);
    let a = w.args(w.ph, [CODE, SP, bh, 0, 0]);
    let r = ksys::process_start_sections(
        &mut w.us,
        &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
        &mut lib,
        1,
        a,
    );
    assert_eq!(r.err(), Some(Status::Quota));
    assert_eq!((lib.maps, lib.unmaps), (0, 0));
    assert_eq!(
        w.held(tight),
        before,
        "no record, table or frame is left charged or built, and no region is left"
    );
    assert_eq!(w.us.procs[&2].state(), ProcState::Created);
    assert!(w.us.procs[&1]
        .handles
        .held_ref()
        .get(abi::Handle(bh))
        .is_ok());
    assert_eq!(w.threads(tight), 0);
}

/// T297: `lib_map` then `lib_unmap` (what `undo_lib` does when the start fails after the library is mapped) leaves the space and the job as they were, and
/// the tables freed were never reachable from a hart's walk: the process has not run, and the space's own count and the frames agree.
#[test]
fn an_unmapped_library_gives_back_its_tables_records_and_frames() {
    let mut w = world();
    let segs = lib_segs(&mut w.vmos, &mut w.jobs);
    let before = w.held(JobId::ROOT);
    let aspace = w.us.shared.procs.get(&2).unwrap().aspace.held_mut();
    ksys::lib_map(
        &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
        JobId::ROOT,
        aspace,
        (LIB_BASE, LIB_SPAN, &segs),
    )
    .unwrap();
    assert_ne!(w.held(JobId::ROOT), before);
    let aspace = w.us.shared.procs.get(&2).unwrap().aspace.held_mut();
    ksys::lib_unmap(
        &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
        JobId::ROOT,
        aspace,
        (LIB_BASE, LIB_SPAN, &segs),
    );
    assert_eq!(w.held(JobId::ROOT), before);
}

/// T297: the first segment's place is taken (its region cannot be made, which is not a refusal of tables): nothing was mapped, and the records reserved
/// for both segments are all given back.
#[test]
fn a_library_whose_first_segment_overlaps_something_gives_everything_back() {
    let mut w = world();
    let bh = w.channel();
    let segs = lib_segs(&mut w.vmos, &mut w.jobs);
    let squat = w.vmos.create(&mut w.jobs, 1).id;
    let vr_squat = w.vmos.vr(squat);
    let aspace = w.us.shared.procs.get(&2).unwrap().aspace.held_mut();
    aspace.reserve_regions(&mut w.jobs, 1).unwrap();
    aspace
        .map_region(
            &mut w.vmos,
            LIB_BASE + 4096,
            1,
            vr_squat,
            0,
            Perms::R.user(),
        )
        .unwrap();
    let before = w.held(JobId::ROOT);
    let mut lib = fake_lib!(w, segs, None);
    let a = w.args(w.ph, [CODE, SP, bh, 0, 0]);
    let r = ksys::process_start_sections(
        &mut w.us,
        &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
        &mut lib,
        1,
        a,
    );
    assert!(r.is_err());
    assert_eq!(
        w.held(JobId::ROOT),
        before,
        "no record, table or frame of the library is left, and the squatter's own are as they were"
    );
}

/// AC3 (SYSCALLS.md "Versioned records"): `process_start`'s record (`abi::start_record`: entry, sp, bootstrap, arg, features) is a `(ptr, size)` record
/// whose first and only version is 40 bytes: the process handle is checked first (BAD_HANDLE before a bad record), then the record (a shorter size, a size
/// over 4096 or a bad pointer is INVALID_ARGS, a set byte past the 40 NOT_SUPPORTED), then the bootstrap handle the record names; a longer record with a
/// zero tail is accepted, a record may cross a page boundary, and every refusal changes nothing (the process is still Created and the caller keeps the end).
#[test]
fn the_start_record_is_a_versioned_ptr_size_record() {
    // a second page after the record's page, in a world of its own, so that a record can cross the boundary
    fn world2() -> W {
        let mut w = world();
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
        w
    }
    // the record's bytes: the five words, padded with zeros to `size` bytes
    fn bytes(words: [u64; 5], size: usize) -> Vec<u8> {
        let mut v: Vec<u8> = words.iter().flat_map(|x| x.to_le_bytes()).collect();
        v.resize(size.max(40), 0);
        v.truncate(size);
        v
    }
    fn put(w: &mut W, at: u64, data: &[u8]) {
        kcore::usercopy::copy_to_user_in(
            w.us.shared.procs.get(&1).unwrap().aspace.held_mut(),
            &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
            at,
            data,
        )
        .unwrap();
    }
    fn call(w: &mut W, ph: u64, at: u64, size: u64) -> Result<(ksys::ThreadStart, u8), Status> {
        ksys::process_start_sections(
            &mut w.us,
            &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
            &mut ksys::NoMap,
            1,
            [ph, at, size, 0, 0, 0],
        )
        .map(|s| (s.start(), s.prio))
    }
    // the refusals, in one world: nothing changes
    let mut w = world2();
    let bh = w.channel();
    let words = [CODE, SP, bh, 7, 0];
    put(&mut w, REC, &bytes(words, 4096));
    let ph = w.ph;
    for size in [0, 1, 8, 39, 4097, 1 << 20, u64::MAX] {
        assert_eq!(
            call(&mut w, ph, REC, size),
            Err(Status::InvalidArgs),
            "size {size}"
        );
        assert_eq!(
            call(&mut w, ph, 0, size),
            Err(Status::InvalidArgs),
            "size {size}, no pointer"
        );
        // the process handle comes first
        assert_eq!(
            call(&mut w, 0x999, REC, size),
            Err(Status::BadHandle),
            "size {size}, a bad process handle"
        );
    }
    for at in [0, 0x10, REC - 8, REC + 2 * 4096 - 8] {
        assert_eq!(
            call(&mut w, ph, at, 40),
            Err(Status::InvalidArgs),
            "pointer {at:#x}"
        );
    }
    assert_eq!(
        call(&mut w, ph, REC + 2 * 4096 - 64, 128),
        Err(Status::InvalidArgs),
        "a zero tail past the end"
    );
    for (size, at) in [
        (41, 40),
        (48, 40),
        (48, 47),
        (200, 199),
        (4096, 4095),
        (4096, 100),
    ] {
        let mut r = bytes(words, size);
        r[at] = 1;
        put(&mut w, REC, &r);
        assert_eq!(
            call(&mut w, ph, REC, size as u64),
            Err(Status::NotSupported),
            "size {size}, byte {at}"
        );
    }
    // the record comes before the bootstrap handle it names
    put(&mut w, REC, &bytes([CODE, SP, 0x999, 0, 0], 40));
    assert_eq!(call(&mut w, ph, REC, 39), Err(Status::InvalidArgs));
    assert_eq!(
        call(&mut w, ph, REC, 40),
        Err(Status::BadHandle),
        "the bootstrap handle the record names"
    );
    assert_eq!(
        w.us.procs[&2].state(),
        ProcState::Created,
        "nothing started"
    );
    assert!(
        w.us.procs[&1]
            .handles
            .held_ref()
            .get(abi::Handle(bh))
            .is_ok(),
        "the caller still holds the end"
    );
    assert_eq!(w.threads(JobId::ROOT), 0);
    // the successes, each in a world of its own (a process starts once): exactly the record, longer with a zero tail, across a page boundary
    for (size, at) in [
        (40usize, REC),
        (41, REC),
        (64, REC),
        (200, REC),
        (4096, REC),
        (40, REC + 4096 - 16),
    ] {
        let mut w = world2();
        let bh = w.channel();
        put(&mut w, at, &bytes([CODE, SP, bh, 99, 0], size));
        let ph = w.ph;
        call(&mut w, ph, at, size as u64)
            .unwrap_or_else(|e| panic!("size {size} at {at:#x}: {e:?}"));
        let t = &w.us.shared.procs[&2];
        assert_eq!(
            (t.state(), t.entry(), t.arg()),
            (ProcState::Running, CODE, 99),
            "size {size}"
        );
        assert!(
            t.handles.held_ref().get(abi::BOOTSTRAP_HANDLE).is_ok(),
            "the end the record names is handle 1"
        );
    }
}

/// T335 slice B (ASC2): `process_start` resolves its handle and copies its record in holding the caller's space alone, then holds the target's alone.
#[test]
fn a_start_reads_its_record_holding_the_callers_space_then_holds_the_targets_alone() {
    let mut w = world();
    let bh = w.channel();
    let a = w.args(w.ph, [CODE, SP, bh, 0, 0]);
    let mut own = ksys::Spaces::one(&w.us.shared.procs, 1);
    let rec = ksys::process_start_record(
        &w.us,
        &mut own,
        &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
        1,
        a,
    )
    .expect("the handle and the record");
    assert_eq!(
        own.pids(),
        vec![1],
        "the record section holds the caller's space alone"
    );
    drop(own);
    assert_eq!(rec.target(), 2, "the handle resolved to the target first");
    assert_eq!(
        ksys::start_target(
            &kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
            &w.us.shared.procs,
            1,
            a[0]
        ),
        Some(2)
    );
    let mut target = ksys::Spaces::one(&w.us.shared.procs, rec.target());
    assert_eq!(
        target.pids(),
        vec![2],
        "the rest holds the target's space alone"
    );
    // (the room for the first thread in the process's sets: the caller of `process_start` makes this call first, `insert_reserved` allocates nothing)
    ksys::process_start_reserve(w.us.shared.procs.get(&2).unwrap()).unwrap();
    let mut sp = ksys::process_start(
        &mut w.us,
        &mut target,
        &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
        &mut ksys::NoMap,
        1,
        &rec,
    )
    .expect("the process starts");
    // (the commit is under `PROC`, taken after the target's space is let go)
    assert_eq!(w.us.procs[&2].state(), ProcState::Starting);
    {
        let mut cx = ksys::AsProcCx::proc_cx(&mut w.us);
        let target = cx.shared.procs.get(&2).unwrap();
        let _g = target.lock();
        ksys::process_start_commit(&mut cx, &mut w.jobs, (1, &rec), target, &mut sp).unwrap();
    }
    assert_eq!(w.us.procs[&2].state(), ProcState::Running);
    // (OSP4 part 2: the start lets the target's space go before it returns, the main stack noted; the kernel's spawner registers the thread
    // with the call's spaces still in scope, and the registration takes objects (the room for the thread's exceptions), which come before AS)
    assert!(
        !target.is_held(),
        "the target's space is let go before the thread is registered"
    );
    ksys::thread_registered_by_spawner(&mut w.us, 1000, &mut sp);
}
