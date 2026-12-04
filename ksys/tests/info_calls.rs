//! `object_get_info(handle, topic, buffer, size) -> actual, avail` (AC5, P7, OD260): for every (kind, topic), the record's fields against the
//! object's state, INSPECT needed (and not for HANDLE_BASIC), WRONG_TYPE for a topic of another kind, INVALID_ARGS for an unknown topic, a short
//! buffer gets a prefix with `avail` exact, a bad pointer writes nothing, and handle 0 works only for THREAD.
use abi::info::{self, HandleBasic, JobInfo, ProcessInfo, ThreadInfo, VmoInfo};
use abi::rights::{ProcessRights, Rights};
use abi::status::Status;
use abi::syscall as nr;
use kcore::aspace::{AddressSpace, Vmos};
use kcore::frame::FrameDb;
use kcore::handle::HandleTable;
use kcore::ipc::{self, Kobjs, Quota};
use kcore::job::{IoResource, JobId, Limits, Resource, SchedLimits};
use kcore::pagetable::PageTable;
use kcore::sched::Tid;
use kcore::Mm;
use ksys::{proc_call, Machine, PCtx, ProcState, Process, Reply, SchedReading};

mod common;
use common::FakeMem;

/// The calling thread's id in these tests.
const ME: Tid = 77;

/// A scheduler whose readings say whose they are: a thread's CPU time is a thousand nanoseconds per tid, its priorities follow its tid, a job's CPU
/// time is a million nanoseconds per job index.
#[derive(Default)]
struct Sched;
impl Machine for Sched {
    fn shootdown_batch(
        &mut self,
        _cell: &klock::aslock::AsCell,
        _batch: &kcore::unmapbatch::UnmapBatch,
        _remote: bool,
    ) -> u64 {
        0
    }
    fn thread_cpu_ns(&self, tid: Tid) -> u64 {
        tid * 1000
    }
    fn current_thread_cpu_ns(&self) -> u64 {
        ME * 1000
    }
    fn current_tid(&self) -> Tid {
        ME
    }
    fn process_clock_ns(&self, tag: kcore::cpuclock::ClockTag) -> Option<u64> {
        (tag != 77).then_some(u64::from(tag) * 1_000_000) // (the clock with tag 77 is a stale one)
    }
    fn thread_sched(&self, tid: Tid) -> Option<SchedReading> {
        Some(SchedReading {
            base: (tid % 60) as u8 + 1,
            effective: (tid % 60) as u8 + 2,
            flags: 1,
        })
    }
    fn harts_online(&self) -> u64 {
        3
    }
    fn job_cpu_ns(&self, job: JobId) -> u64 {
        u64::from(job.index()) * 1_000_000 + 1
    }
    fn job_rt_used(&self, job: JobId) -> u64 {
        u64::from(job.index()) * 7
    }
}

struct W {
    objs: Kobjs,
    procs: ksys::ProcTable,
    mm: Mm<FakeMem>,
    vmos: Vmos,
    jobs: kcore::job::Jobs,
    m: Sched,
}

fn process(mm: &mut Mm<FakeMem>, kernel: &PageTable, job: JobId, pid: u64) -> Process {
    let mut space = AddressSpace::new(PageTable::new_with_kernel_half(mm, kernel).unwrap());
    space.set_owner_fresh(pid);
    space.set_meter(job);
    Process {
        live_tids: Default::default(),
        aspace: std::sync::Arc::new(klock::aslock::AsCell::new(pid, space)),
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
        clock: 0,
    }
}

/// The caller's buffer: one page mapped read-write at `BUF`, nothing after it.
const BUF: u64 = 0x40_0000;
const SENTINEL: u8 = 0xa5;

/// Process 1 is the caller, with a page at `BUF`; process 2 is another.
fn world() -> W {
    let mut mm = Mm {
        db: FrameDb::new(3000, 400),
        mem: FakeMem::default(),
    };
    let kernel = PageTable::new(&mut mm).unwrap();
    let mut procs = kcore::fmap::FMap::new();
    ksys::put_process(&mut procs, 1, process(&mut mm, &kernel, JobId::ROOT, 1));
    ksys::put_process(&mut procs, 2, process(&mut mm, &kernel, JobId::ROOT, 2));
    let mut w = W {
        objs: Kobjs::new(),
        procs,
        mm,
        vmos: Vmos::new(),
        jobs: kcore::job::Jobs::new(),
        m: Sched,
    };
    let me = w.process_handle(1);
    let v = w.vmo(1, false);
    w.ok(nr::PROCESS_MAP, [me, v, BUF, 0, 4096, 1 | 2]);
    w
}

impl W {
    fn q(jobs: &mut kcore::job::Jobs) -> Quota<'_> {
        Quota::new(jobs, kcore::job::Payer::unpoliced(JobId::ROOT))
    }
    fn handles(&mut self) -> &mut HandleTable {
        &mut self.procs.get_mut(&1).unwrap().handles
    }
    fn process_handle(&mut self, pid: u64) -> u64 {
        let p = self.procs.get_mut(&1).unwrap();
        ipc::process_object_create_in(
            &mut self.objs,
            &mut p.handles,
            pid,
            false,
            &mut Self::q(&mut self.jobs),
        )
        .unwrap()
        .0
         .0
    }
    fn vmo(&mut self, pages: u64, reserve: bool) -> u64 {
        let id = self
            .vmos
            .create_with(&mut self.jobs, pages, JobId::ROOT, reserve)
            .unwrap();
        let p = self.procs.get_mut(&1).unwrap();
        ipc::vmo_object_create_in(
            &mut self.objs,
            &mut p.handles,
            id,
            &mut Self::q(&mut self.jobs),
        )
        .unwrap()
        .0
    }
    fn job_handle(&mut self, id: JobId) -> u64 {
        self.jobs.retain(id);
        let p = self.procs.get_mut(&1).unwrap();
        ipc::job_object_create(
            &mut self.objs,
            &mut p.handles,
            id,
            Rights::JOB,
            &mut Self::q(&mut self.jobs),
        )
        .unwrap()
        .0
    }
    /// A thread of process `pid`, live as `tid` (registered and among its process's live threads).
    fn thread(&mut self, pid: u64, tid: Tid) -> (u64, kcore::object::ObjId) {
        let p = self.procs.get_mut(&1).unwrap();
        let (h, o) = ipc::thread_object_create_in(
            &mut self.objs,
            &mut p.handles,
            pid,
            &mut Self::q(&mut self.jobs),
        )
        .unwrap();
        self.procs
            .get_mut(&pid)
            .unwrap()
            .live_tids
            .try_insert(tid)
            .unwrap();
        ipc::thread_set_tid(&mut self.objs, o, tid);
        (h.0, o)
    }
    /// A duplicate of `h` with `rights` only.
    fn narrowed(&mut self, h: u64, rights: Rights) -> u64 {
        let p = self.procs.get_mut(&1).unwrap();
        p.handles
            .duplicate(&mut self.objs, abi::Handle(h), rights)
            .unwrap()
            .0
    }
    fn call(&mut self, n: usize, a: [u64; 6]) -> Reply {
        let mut c = PCtx {
            objs: &mut self.objs,
            procs: &mut self.procs,
            me: 1,
            mem: &mut kcore::vmofam::Single::new(&mut self.mm, &mut self.vmos, &mut self.jobs),
            machine: &mut self.m,
        };
        proc_call(n, a, &mut c).expect("handled")
    }
    fn ok(&mut self, n: usize, a: [u64; 6]) -> (Option<u64>, Option<u64>) {
        self.call(n, a).expect("succeeds")
    }
    /// Fill the buffer page with the sentinel.
    fn clear(&mut self) {
        self.write(BUF, &[SENTINEL; 4096]);
    }
    fn write(&mut self, va: u64, b: &[u8]) {
        let t = self.procs.get_mut(&1).unwrap();
        kcore::usercopy::copy_to_user_in(
            t.aspace.held_mut(),
            &mut kcore::vmofam::Single::new(&mut self.mm, &mut self.vmos, &mut self.jobs),
            va,
            b,
        )
        .unwrap();
    }
    fn read(&mut self, va: u64, len: usize) -> Vec<u8> {
        let t = self.procs.get_mut(&1).unwrap();
        kcore::usercopy::copy_from_user_in(
            t.aspace.held_mut(),
            &mut kcore::vmofam::Single::new(&mut self.mm, &mut self.vmos, &mut self.jobs),
            va,
            len,
        )
        .unwrap()
    }
    /// `object_get_info(h, topic, BUF, size)`: the status, `actual`, `avail`, and the bytes it wrote (the buffer up to `size`).
    fn info(&mut self, h: u64, topic: u64, size: u64) -> Result<(u64, u64, Vec<u8>), Status> {
        self.clear();
        match self.call(nr::OBJECT_GET_INFO, [h, topic, BUF, size, 0, 0]) {
            Ok((a, v)) => {
                let (actual, avail) = (a.unwrap(), v.unwrap());
                let got = self.read(BUF, 4096);
                // nothing past `actual` was touched
                assert!(
                    got[actual as usize..].iter().all(|&b| b == SENTINEL),
                    "topic {topic}: nothing written past `actual`"
                );
                Ok((actual, avail, got[..actual as usize].to_vec()))
            }
            Err((s, _, _)) => {
                assert!(
                    self.read(BUF, 4096).iter().all(|&b| b == SENTINEL),
                    "topic {topic}: a refused call writes nothing"
                );
                Err(s)
            }
        }
    }
    /// The whole record of `topic`.
    fn record(&mut self, h: u64, topic: u64) -> Vec<u8> {
        let (actual, avail, bytes) = self.info(h, topic, 4096).expect("the record");
        assert_eq!(actual, avail, "a big buffer takes the whole record");
        bytes
    }
}

/// One object of each kind a topic reads, and their handles, in a world that also has a channel and an event.
struct Objects {
    vmo: u64,
    process: u64,
    thread: u64,
    job: u64,
    channel: u64,
    event: u64,
}

fn objects(w: &mut W) -> Objects {
    let vmo = w.vmo(3, false);
    let process = w.process_handle(2);
    let (thread, _) = w.thread(2, 9);
    let child = w.jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let job = w.job_handle(child);
    let (channel, _) = {
        let p = w.procs.get_mut(&1).unwrap();
        ipc::channel_create_in(&mut w.objs, &mut p.handles, &mut W::q(&mut w.jobs)).unwrap()
    };
    let event = {
        let p = w.procs.get_mut(&1).unwrap();
        ipc::event_create_in(&mut w.objs, &mut p.handles, &mut W::q(&mut w.jobs)).unwrap()
    };
    Objects {
        vmo,
        process,
        thread,
        job,
        channel: channel.0,
        event: event.0,
    }
}

/// The topic each object answers besides HANDLE_BASIC, with the size of its record.
fn table(o: &Objects) -> [(u64, u64, usize); 4] {
    [
        (o.vmo, info::VMO, VmoInfo::BYTES),
        (o.process, info::PROCESS, ProcessInfo::BYTES),
        (o.thread, info::THREAD, ThreadInfo::BYTES),
        (o.job, info::JOB, JobInfo::BYTES),
    ]
}

#[test]
fn the_old_calls_are_gone_and_the_new_one_is_in_the_table() {
    for gone in [
        "OBJECT_INFO",
        "VMO_GET_SIZE",
        "PROCESS_INFO",
        "THREAD_INFO",
        "JOB_INFO",
        "THREAD_GET_SCHED",
    ] {
        assert!(
            nr::TABLE.iter().all(|&(c, _)| c != gone),
            "{gone} is a call"
        );
    }
    assert!(nr::TABLE.iter().any(|&(c, _)| c == "OBJECT_GET_INFO"));
}

#[test]
fn every_topic_of_its_own_kind_needs_inspect_and_handle_basic_needs_no_right() {
    let mut w = world();
    let o = objects(&mut w);
    for (h, topic, bytes) in table(&o) {
        // with INSPECT: the whole record
        assert_eq!(w.record(h, topic).len(), bytes, "topic {topic}");
        // without it: ACCESS_DENIED, nothing written
        let all = w.handles().get(abi::Handle(h)).unwrap().rights;
        let without = w.narrowed(h, Rights(all.0 & !Rights::INSPECT.0));
        assert_eq!(
            w.info(without, topic, 4096).unwrap_err(),
            Status::AccessDenied,
            "topic {topic} without INSPECT"
        );
        // HANDLE_BASIC on a handle with no right at all
        let none = w.narrowed(h, Rights::NONE);
        let b = HandleBasic::from_bytes(&w.record(none, info::HANDLE_BASIC));
        assert_eq!(b.rights, 0, "a handle with no right");
    }
}

#[test]
fn a_topic_of_another_kind_is_wrong_type_and_an_unknown_topic_is_invalid_args() {
    let mut w = world();
    let o = objects(&mut w);
    let mut handles: Vec<(u64, Option<u64>)> =
        table(&o).iter().map(|&(h, t, _)| (h, Some(t))).collect();
    handles.push((o.channel, None));
    handles.push((o.event, None));
    for &(h, own) in &handles {
        for topic in [info::VMO, info::PROCESS, info::THREAD, info::JOB] {
            if Some(topic) == own {
                continue;
            }
            assert_eq!(
                w.info(h, topic, 4096).unwrap_err(),
                Status::WrongType,
                "handle of topic {own:?} asked for topic {topic}"
            );
        }
        for topic in [info::TOPICS, info::TOPICS + 1, u64::MAX] {
            assert_eq!(w.info(h, topic, 4096).unwrap_err(), Status::InvalidArgs);
        }
        // and every kind answers HANDLE_BASIC
        assert_eq!(w.record(h, info::HANDLE_BASIC).len(), HandleBasic::BYTES);
    }
    // a handle that names nothing is BAD_HANDLE whatever the topic, an unknown one included
    for topic in [info::HANDLE_BASIC, info::VMO, info::JOB, u64::MAX] {
        assert_eq!(w.info(0x999, topic, 4096).unwrap_err(), Status::BadHandle);
    }
}

#[test]
fn handle_zero_is_the_calling_thread_for_the_thread_topic_only() {
    let mut w = world();
    let r = ThreadInfo::from_bytes(&w.record(0, info::THREAD));
    assert_eq!(
        r,
        ThreadInfo {
            state: info::state::RUNNING,
            exit_code: 0,
            cpu_ns: ME * 1000,
            tid: ME,
            base_priority: ME % 60 + 1,
            effective_priority: ME % 60 + 2,
            sched_flags: 1,
        }
    );
    for topic in [
        info::HANDLE_BASIC,
        info::VMO,
        info::PROCESS,
        info::JOB,
        info::TOPICS,
    ] {
        assert_eq!(
            w.info(0, topic, 4096).unwrap_err(),
            Status::BadHandle,
            "handle 0, topic {topic} (H5: no identity)"
        );
    }
}

#[test]
fn a_short_buffer_gets_a_prefix_with_avail_exact() {
    let mut w = world();
    let o = objects(&mut w);
    let mut cases: Vec<(u64, u64, usize)> = table(&o).to_vec();
    cases.push((o.channel, info::HANDLE_BASIC, HandleBasic::BYTES));
    cases.push((0, info::THREAD, ThreadInfo::BYTES));
    for (h, topic, bytes) in cases {
        let whole = w.record(h, topic);
        for size in (0..=bytes + 9).chain([4096, u64::MAX as usize]) {
            let (actual, avail, got) = w.info(h, topic, size as u64).unwrap();
            assert_eq!(
                avail as usize, bytes,
                "topic {topic}: avail is the record's size"
            );
            assert_eq!(
                actual as usize,
                size.min(bytes),
                "topic {topic}, size {size}"
            );
            assert_eq!(got[..], whole[..actual as usize], "topic {topic}: a prefix");
        }
    }
    // a size of 0 never looks at the pointer: avail only
    assert_eq!(
        w.ok(nr::OBJECT_GET_INFO, [o.job, info::JOB, 0, 0, 0, 0]),
        (Some(0), Some(JobInfo::BYTES as u64))
    );
}

#[test]
fn a_bad_pointer_writes_nothing() {
    let mut w = world();
    let o = objects(&mut w);
    let mut cases: Vec<(u64, u64)> = table(&o).iter().map(|&(h, t, _)| (h, t)).collect();
    cases.push((o.event, info::HANDLE_BASIC));
    cases.push((0, info::THREAD));
    for (h, topic) in cases {
        w.clear();
        // the record starts in the mapped page and runs past it into nothing: the first bytes must not be written
        for at in [
            BUF + 4096 - 8,
            BUF + 4096,
            0,
            8,
            abi::user::TOP - 8,
            u64::MAX - 7,
        ] {
            assert_eq!(
                w.call(nr::OBJECT_GET_INFO, [h, topic, at, 4096, 0, 0])
                    .unwrap_err()
                    .0,
                Status::InvalidArgs,
                "topic {topic} at {at:#x}"
            );
            assert!(
                w.read(BUF, 4096).iter().all(|&b| b == SENTINEL),
                "topic {topic} at {at:#x}: nothing written"
            );
        }
    }
}

#[test]
fn handle_basic_names_the_object_its_peer_its_kind_and_the_rights() {
    let mut w = world();
    let o = objects(&mut w);
    let (a, b) = {
        let p = w.procs.get_mut(&1).unwrap();
        ipc::channel_create_in(&mut w.objs, &mut p.handles, &mut W::q(&mut w.jobs)).unwrap()
    };
    let ra = HandleBasic::from_bytes(&w.record(a.0, info::HANDLE_BASIC));
    let rb = HandleBasic::from_bytes(&w.record(b.0, info::HANDLE_BASIC));
    assert_ne!(ra.koid, 0);
    assert_eq!(ra.peer_koid, rb.koid, "the two ends name each other");
    assert_eq!(rb.peer_koid, ra.koid);
    assert_eq!(ra.kind, info::kind::CHANNEL);
    assert_eq!(ra.rights, u64::from(w.handles().get(a).unwrap().rights.0));
    // a duplicate names the same object; the peer is 0 once it is gone
    let dup = w.narrowed(a.0, Rights::NONE);
    assert_eq!(
        HandleBasic::from_bytes(&w.record(dup, info::HANDLE_BASIC)).koid,
        ra.koid
    );
    {
        let p = w.procs.get_mut(&1).unwrap();
        p.handles.close(&mut w.objs, b).unwrap();
    }
    assert_eq!(
        HandleBasic::from_bytes(&w.record(a.0, info::HANDLE_BASIC)).peer_koid,
        0
    );
    // every kind's number
    for (h, kind) in [
        (o.vmo, info::kind::VMO),
        (o.process, info::kind::PROCESS),
        (o.thread, info::kind::THREAD),
        (o.job, info::kind::JOB),
        (o.event, info::kind::EVENT),
        (o.channel, info::kind::CHANNEL),
    ] {
        let r = HandleBasic::from_bytes(&w.record(h, info::HANDLE_BASIC));
        assert_eq!(r.kind, kind);
        assert_eq!(
            r.peer_koid,
            if kind == info::kind::CHANNEL {
                r.peer_koid
            } else {
                0
            }
        );
    }
}

#[test]
fn the_vmo_topic_is_the_size_the_flags_and_the_pages_committed() {
    let mut w = world();
    let plain = w.vmo(3, false);
    let r = VmoInfo::from_bytes(&w.record(plain, info::VMO));
    assert_eq!(r.size, 3 * 4096);
    assert_eq!(r.flags, 0);
    assert_eq!(r.committed_pages, 0, "nothing touched yet");
    let reserve = w.vmo(5, true);
    let r = VmoInfo::from_bytes(&w.record(reserve, info::VMO));
    assert_eq!((r.size, r.flags), (5 * 4096, abi::vmo_flags::RESERVE));
    // the buffer's own VMO has its page committed (the test wrote it)
    let (bufvmo, id) = {
        let id = w.procs[&1]
            .aspace
            .held_ref()
            .region_at_or_after(BUF)
            .unwrap()
            .vmo;
        let p = w.procs.get_mut(&1).unwrap();
        let h = ipc::vmo_object_create_in(&mut w.objs, &mut p.handles, id, &mut W::q(&mut w.jobs))
            .unwrap();
        w.vmos.retain(id).unwrap();
        (h.0, id)
    };
    w.clear();
    let r = VmoInfo::from_bytes(&w.record(bufvmo, info::VMO));
    assert_eq!(r.committed_pages, w.vmos.committed_pages(id).unwrap());
    assert_eq!(r.committed_pages, 1);
    // RESIZABLE
    let id = w
        .vmos
        .create_with(&mut w.jobs, 2, JobId::ROOT, false)
        .unwrap();
    w.vmos.set_resizable(id);
    let h = {
        let p = w.procs.get_mut(&1).unwrap();
        ipc::vmo_object_create_in(&mut w.objs, &mut p.handles, id, &mut W::q(&mut w.jobs))
            .unwrap()
            .0
    };
    assert_eq!(
        VmoInfo::from_bytes(&w.record(h, info::VMO)).flags,
        abi::vmo_flags::RESIZABLE
    );
}

#[test]
fn the_process_topic_is_the_state_the_exit_code_and_the_cpu_time() {
    let mut w = world();
    let ph = w.process_handle(2);
    let (pobj, target, ..) = ipc::process_of(
        &w.objs,
        &w.procs[&1].handles,
        abi::Handle(ph),
        Rights::INSPECT,
    )
    .unwrap();
    let rec = |w: &mut W| ProcessInfo::from_bytes(&w.record(ph, info::PROCESS));
    // made, not started
    w.procs.get_mut(&target).unwrap().state = ProcState::Created;
    assert_eq!(
        rec(&mut w),
        ProcessInfo {
            state: info::state::NEW,
            exit_code: 0,
            cpu_ns: 0
        }
    );
    w.procs.get_mut(&target).unwrap().state = ProcState::Running;
    // two live threads: the sum of what the scheduler says
    let (_, o7) = w.thread(target, 7);
    w.thread(target, 9);
    assert_eq!(
        rec(&mut w),
        ProcessInfo {
            state: info::state::RUNNING,
            exit_code: 0,
            cpu_ns: 16_000
        }
    );
    // stopped
    ipc::process_set_stopped(&mut w.objs, pobj, true);
    assert_eq!(rec(&mut w).state, info::state::SUSPENDED);
    ipc::process_set_stopped(&mut w.objs, pobj, false);
    // thread 7 ends having run 5 us: ended plus live
    w.procs.get_mut(&target).unwrap().live_tids.remove(&7);
    ipc::thread_cpu_final(&mut w.objs, Some(o7), Some(pobj), 5000);
    assert_eq!(rec(&mut w).cpu_ns, 14_000);
    // a process with a CPU clock (OF2) reports the clock's total, which counts what the sum leaves out (a thread that ended before the process had an object); a stale
    // clock, or none, leaves the sum
    ipc::process_set_clock(&mut w.objs, pobj, 3);
    assert_eq!(rec(&mut w).cpu_ns, 3_000_000);
    ipc::process_set_clock(&mut w.objs, pobj, 77);
    assert_eq!(rec(&mut w).cpu_ns, 14_000);
    ipc::process_set_clock(&mut w.objs, pobj, 3);
    // over: the exit code (a negative one sign-extended), and the total the object keeps
    ipc::process_mark_terminated(&mut w.objs, pobj, -1001);
    assert_eq!(
        rec(&mut w),
        ProcessInfo {
            state: info::state::ENDED,
            exit_code: -1001i64 as u64,
            cpu_ns: 5000
        }
    );
    // the process handle `process_self` gives has INSPECT and no START: the topic needs only INSPECT
    let view = w.narrowed(ph, Rights::INSPECT);
    assert_eq!(
        rec(&mut w),
        ProcessInfo::from_bytes(&w.record(view, info::PROCESS))
    );
    let no_inspect = w.narrowed(ph, ProcessRights::START.rights());
    assert_eq!(
        w.info(no_inspect, info::PROCESS, 64).unwrap_err(),
        Status::AccessDenied
    );
}

#[test]
fn the_thread_topic_is_the_state_the_exit_code_the_cpu_time_the_tid_and_the_priorities() {
    let mut w = world();
    let (h, o) = w.thread(2, 9);
    let rec = |w: &mut W| ThreadInfo::from_bytes(&w.record(h, info::THREAD));
    assert_eq!(
        rec(&mut w),
        ThreadInfo {
            state: info::state::RUNNING,
            exit_code: 0,
            cpu_ns: 9000,
            tid: 9,
            base_priority: 10,
            effective_priority: 11,
            sched_flags: 1,
        }
    );
    ipc::thread_set_suspended(&mut w.objs, o, true);
    assert_eq!(rec(&mut w).state, info::state::SUSPENDED);
    ipc::thread_set_suspended(&mut w.objs, o, false);
    // it ends: its final time and code from the object, no priorities (the scheduler has forgotten it)
    w.procs.get_mut(&2).unwrap().live_tids.remove(&9);
    ipc::thread_cpu_final(&mut w.objs, Some(o), None, 4321);
    ipc::thread_mark_terminated(&mut w.objs, o, -3);
    assert_eq!(
        rec(&mut w),
        ThreadInfo {
            state: info::state::ENDED,
            exit_code: -3i64 as u64,
            cpu_ns: 4321,
            tid: 9,
            base_priority: 0,
            effective_priority: 0,
            sched_flags: 0,
        }
    );
}

#[test]
fn the_job_topic_is_every_reading_of_the_job_in_one_record() {
    let mut w = world();
    let mut limits = Limits::UNLIMITED;
    limits.pages = 100;
    limits.processes = 4;
    limits.regions = 50;
    limits.io_pages = 6;
    limits.deny = abi::deny::SOCKET;
    let child = w.jobs.create(JobId::ROOT, limits).unwrap();
    let mut l2 = Limits::UNLIMITED;
    l2.deny = abi::deny::PORT;
    let grandchild = w.jobs.create(child, l2).unwrap();
    w.jobs
        .set_sched(
            child,
            SchedLimits {
                max_prio: 40,
                rt_budget: 1_000_000,
                cpu_weight: 7,
            },
        )
        .unwrap();
    w.jobs.set_nonpaged(child).unwrap();
    w.jobs.charge(grandchild, Resource::Pages, 12).unwrap();
    w.jobs
        .charge_io(grandchild, IoResource::MappedPages, 2)
        .unwrap();
    let h = w.job_handle(child);
    let r = JobInfo::from_bytes(&w.record(h, info::JOB));
    let u = w.jobs.usage(child).unwrap();
    assert_eq!(r.pages_used, 12, "a charge below counts");
    assert_eq!(r.pages_used, u.get(Resource::Pages));
    assert_eq!(r.pages_limit, 100);
    assert_eq!(
        (r.processes_used, r.processes_limit),
        (u.get(Resource::Processes), 4)
    );
    assert_eq!(
        (r.threads_used, r.threads_limit),
        (u.get(Resource::Threads), u64::MAX)
    );
    assert_eq!(r.jobs_used, 1, "the grandchild");
    assert_eq!(r.objects_used, u.get(Resource::Objects));
    assert_eq!(r.ipc_bytes_used, u.get(Resource::IpcBytes));
    assert_eq!(r.kernel_bytes_used, u.get(Resource::KernelBytes));
    assert_eq!(r.kernel_bytes_limit, 100 * 4096 / 8, "the derived default");
    assert_eq!((r.large_pages_used, r.large_pages_limit), (0, u64::MAX));
    assert_eq!((r.max_prio, r.rt_budget, r.cpu_weight), (40, 1_000_000, 7));
    assert_eq!(r.processors, 3);
    assert_eq!(r.rt_used, u64::from(child.index()) * 7);
    assert_eq!(
        r.cpu_ns,
        u64::from(child.index()) * 1_000_000 + 1 + u64::from(grandchild.index()) * 1_000_000 + 1,
        "the job and the jobs below it"
    );
    assert_eq!(r.regions_limit, 50);
    assert_eq!((r.io_pages_used, r.io_pages_limit), (2, 6));
    assert_eq!((r.io_vectors_used, r.io_vectors_limit), (0, u64::MAX));
    assert_eq!((r.nonpaged, r.nonpaged_own), (1, 1));
    assert_eq!(
        (r.deny_own, r.deny_effective),
        (abi::deny::SOCKET, abi::deny::SOCKET)
    );
    // the grandchild: inherited NONPAGED and policy, the smallest region limit along the ancestors
    let g = w.job_handle(grandchild);
    let r = JobInfo::from_bytes(&w.record(g, info::JOB));
    assert_eq!((r.nonpaged, r.nonpaged_own), (1, 0));
    assert_eq!(
        (r.deny_own, r.deny_effective),
        (abi::deny::PORT, abi::deny::PORT | abi::deny::SOCKET)
    );
    assert_eq!(r.regions_limit, 50);
    assert_eq!(r.io_pages_limit, 6);
    // the root job: no limit beyond the backstop
    let root = w.job_handle(JobId::ROOT);
    let r = JobInfo::from_bytes(&w.record(root, info::JOB));
    assert_eq!(r.regions_limit, abi::limits::MAX_REGIONS as u64);
}

/// J1: reading charges nothing, and a reading settles the credits owed first (the objects closed before it are not counted).
#[test]
fn reading_charges_nothing_and_settles_first() {
    let mut w = world();
    let o = objects(&mut w);
    let before = w.jobs.usage(JobId::ROOT).unwrap();
    for (h, topic, _) in table(&o) {
        w.record(h, topic);
        w.record(h, info::HANDLE_BASIC);
    }
    w.record(0, info::THREAD);
    ipc::settle(&mut w.objs, &mut w.jobs);
    for r in [
        Resource::Objects,
        Resource::Pages,
        Resource::KernelBytes,
        Resource::IpcBytes,
    ] {
        assert_eq!(
            w.jobs.usage(JobId::ROOT).unwrap().get(r),
            before.get(r),
            "{r:?}"
        );
    }
    // an event closed: the JOB reading of the root counts one object fewer at once
    let root = w.job_handle(JobId::ROOT);
    let n = JobInfo::from_bytes(&w.record(root, info::JOB)).objects_used;
    {
        let p = w.procs.get_mut(&1).unwrap();
        p.handles.close(&mut w.objs, abi::Handle(o.event)).unwrap();
    }
    assert_eq!(
        JobInfo::from_bytes(&w.record(root, info::JOB)).objects_used,
        n - 1
    );
}
