//! The blocking calls without the blocking (TS3d): what a wait checks before it sleeps, the test that ends the sleep, and how it reports on waking.
use abi::rights::Rights;
use abi::status::Status;
use abi::user::{BASE, TOP};
use kcore::aspace::{AddressSpace, Vmos};
use kcore::frame::FrameDb;
use kcore::ipc::{self, Quota};
use kcore::job::JobId;
use kcore::pagetable::{PageTable, Perms};
use kcore::Mm;
use ksys::{Process, UserState};
use std::cell::Cell;

mod common;
use common::FakeMem;

const MEM: u64 = 0x50_0000;

struct W {
    us: UserState,
    vmos: Vmos,
    jobs: kcore::job::Jobs,
    mm: Mm<FakeMem>,
    futexes: kcore::futex::FutexTable<kcore::futex::LocalBuckets>,
    /// The VMO process 1 maps at `MEM` (4 pages).
    vmo: u64,
}

/// `futex_wake` as the kernel runs it, collecting the ids it would wake.
fn wake(w: &W, pid: u64, a: [u64; 6]) -> Result<Vec<u64>, Status> {
    let mut ids = Vec::new();
    ksys::futex_wake(&w.futexes, pid, a, |t| ids.extend_from_slice(t))?;
    Ok(ids)
}

// ---- the calls of `ksys::wait` as the host world has them: one `UserState`, the caller's table in its process (ORG4 gave the functions their parts) ----

fn object_wait_check(us: &UserState, me: u64, a: [u64; 6]) -> Result<ksys::ObjectWait, Status> {
    let p = us.shared.procs.get(&me).ok_or(Status::BadState)?;
    ksys::object_wait_check(&p.handles, a)
}

#[allow(clippy::too_many_arguments)]
fn port_poll_many(
    us: &mut UserState,
    space: &mut dyn kcore::usercopy::SpaceAt,
    mem: &mut dyn kcore::vmofam::MemAccess<FakeMem>,
    me: u64,
    h: abi::Handle,
    buf: u64,
    cap: usize,
    rec: usize,
) -> Result<usize, Status> {
    let UserState { shared, sec, .. } = us;
    let ksys::Shared { reg, procs, .. } = &**shared;
    let objs = &mut kcore::ipc::Kobjs::new(reg, sec);
    let p = procs.get(&me).ok_or(Status::BadState)?;
    ksys::port_poll_many(objs, &p.handles, space, mem, h, buf, cap, rec)
}

fn channel_call_send(
    us: &mut UserState,
    (space, mem): (
        &mut dyn kcore::usercopy::SpaceAt,
        &mut dyn kcore::vmofam::MemAccess<FakeMem>,
    ),
    me: u64,
    (caller, call): (u64, u64),
    a: [u64; 6],
    take_interrupt: impl FnOnce() -> bool,
) -> Result<ksys::Call, Status> {
    let UserState { shared, sec, .. } = us;
    let ksys::Shared { reg, procs, .. } = &**shared;
    let objs = &mut kcore::ipc::Kobjs::new(reg, sec);
    let p = procs.get(&me).ok_or(Status::BadState)?;
    let mut handles = ksys::Handles::new(&p.handles);
    ksys::channel_call_send(
        objs,
        &mut handles,
        (space, mem),
        (caller, call, None),
        a,
        take_interrupt,
    )
}

fn channel_call_send_staged(
    us: &mut UserState,
    (space, mem): (
        &mut dyn kcore::usercopy::SpaceAt,
        &mut dyn kcore::vmofam::MemAccess<FakeMem>,
    ),
    me: u64,
    (caller, call): (u64, u64),
    a: [u64; 6],
    staged: Option<ksys::Staged>,
    take_interrupt: impl FnOnce() -> bool,
) -> Result<ksys::Call, Status> {
    let UserState { shared, sec, .. } = us;
    let ksys::Shared { reg, procs, .. } = &**shared;
    let objs = &mut kcore::ipc::Kobjs::new(reg, sec);
    let p = procs.get(&me).ok_or(Status::BadState)?;
    let mut handles = ksys::Handles::new(&p.handles);
    ksys::channel_call_send_staged(
        objs,
        &mut handles,
        (space, mem),
        (caller, call, None),
        a,
        staged,
        take_interrupt,
    )
}

#[allow(clippy::too_many_arguments)]
fn channel_call_reply_deferred(
    us: &mut UserState,
    (space, mem): (
        &mut dyn kcore::usercopy::SpaceAt,
        &mut dyn kcore::vmofam::MemAccess<FakeMem>,
    ),
    me: u64,
    c: &ksys::Call,
    deferred: &mut Option<ksys::Deferred>,
    defer_out: bool,
    take_interrupt: impl Fn() -> bool,
    ends: bool,
) -> ksys::Reply {
    let UserState { shared, sec, .. } = us;
    let ksys::Shared { reg, procs, .. } = &**shared;
    let objs = &mut kcore::ipc::Kobjs::new(reg, sec);
    let Some(p) = procs.get(&me) else {
        return Err((Status::BadState, None, None));
    };
    let mut handles = ksys::Handles::new(&p.handles);
    ksys::channel_call_reply_deferred(
        objs,
        &mut handles,
        (space, mem),
        c,
        deferred,
        defer_out,
        (&take_interrupt, &take_interrupt, move || ends),
    )
}

fn channel_call_reply(
    us: &mut UserState,
    (space, mem): (
        &mut dyn kcore::usercopy::SpaceAt,
        &mut dyn kcore::vmofam::MemAccess<FakeMem>,
    ),
    me: u64,
    c: &ksys::Call,
    take_interrupt: impl Fn() -> bool,
    ends: bool,
) -> ksys::Reply {
    let UserState { shared, sec, .. } = us;
    let ksys::Shared { reg, procs, .. } = &**shared;
    let objs = &mut kcore::ipc::Kobjs::new(reg, sec);
    let Some(p) = procs.get(&me) else {
        return Err((Status::BadState, None, None));
    };
    let mut handles = ksys::Handles::new(&p.handles);
    ksys::channel_call_reply(
        objs,
        &mut handles,
        (space, mem),
        c,
        (&take_interrupt, &take_interrupt, move || ends),
    )
}

fn channel_call_ready(us: &UserState, me: u64, c: &ksys::Call, interrupted: bool) -> bool {
    let Some(p) = us.shared.procs.get(&me) else {
        return true;
    };
    ksys::channel_call_ready(
        &us.shared.reg,
        p.handles.held_ref(),
        c,
        p.killed().is_some() || interrupted,
    )
}

fn channel_call_waits_again(
    us: &UserState,
    me: u64,
    c: &ksys::Call,
    r: &ksys::Reply,
    now_ns: u64,
) -> bool {
    let killed_or_gone = !us
        .shared
        .procs
        .get(&me)
        .is_some_and(|p| p.killed().is_none());
    ksys::channel_call_waits_again(killed_or_gone, c, r, now_ns)
}

fn process(pid: u64, aspace: AddressSpace) -> Process {
    ksys::Process::new(
        ksys::ProcParts {
            aspace: std::sync::Arc::new(klock::aslock::AsCell::new(pid, aspace)),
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
        kcore::asid::AsTag {
            asid: pid as u16,
            gen: 1,
        },
        ksys::ProcState::Running,
    )
}

fn world() -> W {
    let mut mm = Mm {
        db: FrameDb::new(3000, 400),
        mem: FakeMem::default(),
    };
    let kernel = PageTable::new(&mut mm).unwrap();
    let mut vmos = Vmos::new();
    let mut jobs = kcore::job::Jobs::new();
    let mut aspace = AddressSpace::new(PageTable::new_with_kernel_half(&mut mm, &kernel).unwrap());
    let v = vmos.create(&mut jobs, 4).id;
    let vr_6720 = vmos.vr(v);
    aspace
        .map_region(&mut vmos, MEM, 4, vr_6720, 0, Perms::RW.user())
        .unwrap();
    let p = process(1, aspace);
    let us = UserState::new();
    ksys::put_process(&us.shared.procs, 1, p);
    W {
        us,
        vmos,
        jobs,
        mm,
        futexes: kcore::futex::FutexTable::new(kcore::futex::LocalBuckets::new()),
        vmo: v,
    }
}

impl W {
    fn q(jobs: &mut kcore::job::Jobs) -> Quota<'_> {
        Quota::new(jobs, kcore::job::Payer::unpoliced(JobId::ROOT))
    }
    fn event(&mut self) -> u64 {
        let p = self.us.shared.procs.get(&1).unwrap();

        ipc::event_create_in(
            &mut kcore::ipc::Kobjs::new(&self.us.shared.reg, &mut self.us.sec),
            p.handles.held_mut(),
            &mut Self::q(&mut self.jobs),
        )
        .unwrap()
        .0
    }
    fn channel(&mut self) -> (u64, u64) {
        let p = self.us.shared.procs.get(&1).unwrap();
        let (a, b) = ipc::channel_create_in(
            &mut kcore::ipc::Kobjs::new(&self.us.shared.reg, &mut self.us.sec),
            p.handles.held_mut(),
            &mut Self::q(&mut self.jobs),
        )
        .unwrap();
        (a.0, b.0)
    }
    fn poke(&mut self, at: u64, d: &[u8]) {
        let p = self.us.shared.procs.get(&1).unwrap();
        kcore::usercopy::copy_to_user(
            p.aspace.held_mut(),
            &mut self.mm,
            &mut self.vmos,
            &mut self.jobs,
            at,
            d,
        )
        .unwrap();
    }
    fn peek(&mut self, at: u64, n: usize) -> Vec<u8> {
        let p = self.us.shared.procs.get(&1).unwrap();
        kcore::usercopy::copy_from_user(
            p.aspace.held_mut(),
            &mut self.mm,
            &mut self.vmos,
            &mut self.jobs,
            at,
            n,
        )
        .unwrap()
    }
}

// ---- object_wait ----

/// D32: `object_wait_bytes`' own checks, after `object_wait`'s: READ as well as WAIT, the count (1 to `u32::MAX`), READABLE in the mask and the flags word (`CAPPED` or none), and
/// the count and the cap as the wait carries them.
#[test]
fn object_wait_bytes_checks_the_count_the_right_and_the_flags() {
    let mut w = world();
    // (a channel end carries READ and WAIT: the kind of the object is the kernel's look, WRONG_TYPE, not this check's)
    let (e, _) = w.channel();
    let rd = abi::signals::READABLE as u64;
    let check = |us: &UserState, a: [u64; 6]| {
        let p = us.shared.procs.get(&1).ok_or(Status::BadState)?;
        ksys::object_wait_bytes_check(&p.handles, a)
    };
    let ok = check(&w.us, [e, rd, 5, 4, 0, 0]).unwrap();
    assert_eq!((ok.mask, ok.deadline, ok.min), (rd as u32, 5, 4));
    let capped = check(&w.us, [e, rd, 5, 4, abi::wait_flags::CAPPED, 0]).unwrap();
    assert_eq!(capped.min, 4 | kcore::object::CAPPED);
    for (a, want) in [
        ([e, rd, 5, 0, 0, 0], "a count of 0"),
        ([e, rd, 5, 1 << 32, 0, 0], "a count past u32::MAX"),
        (
            [e, abi::signals::PEER_CLOSED as u64, 5, 4, 0, 0],
            "no READABLE",
        ),
        ([e, rd, 5, 4, 2, 0], "an unknown flag"),
        (
            [e, rd, 5, 4, abi::wait_flags::CAPPED | 2, 0],
            "an unknown flag with a known one",
        ),
    ] {
        assert_eq!(check(&w.us, a), Err(Status::InvalidArgs), "{want}");
    }
    assert_eq!(
        check(&w.us, [e, rd, 5, u32::MAX as u64, 0, 0]).unwrap().min,
        u64::from(u32::MAX)
    );
    let wait_only =
        w.us.shared
            .procs
            .get(&1)
            .unwrap()
            .handles
            .held_mut()
            .duplicate(
                &mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
                abi::Handle(e),
                Rights::WAIT,
            )
            .unwrap();
    assert_eq!(
        check(&w.us, [wait_only.0, rd, 5, 4, 0, 0]),
        Err(Status::AccessDenied),
        "WAIT without READ"
    );
    assert!(
        check(&w.us, [wait_only.0, rd, 5, 0, 0, 0]).is_err(),
        "the right is looked at before the count"
    );
}

#[test]
fn object_wait_checks_in_order_and_reports_by_what_was_seen() {
    let mut w = world();
    let e = w.event();
    let ok = object_wait_check(&w.us, 1, [e, 1 << 24, 5, 0, 0, 0]).unwrap();
    assert_eq!((ok.mask, ok.deadline), (1 << 24, 5));
    assert_eq!(
        object_wait_check(&w.us, 1, [1 << 32, 1 << 24, 5, 0, 0, 0]),
        Err(Status::BadHandle)
    );
    assert_eq!(
        object_wait_check(&w.us, 1, [0x999, 1 << 24, 5, 0, 0, 0]),
        Err(Status::BadHandle)
    );
    let no_wait =
        w.us.shared
            .procs
            .get(&1)
            .unwrap()
            .handles
            .held_mut()
            .duplicate(
                &mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
                abi::Handle(e),
                Rights::SIGNAL,
            )
            .unwrap();
    assert_eq!(
        object_wait_check(&w.us, 1, [no_wait.0, 1 << 24, 5, 0, 0, 0]),
        Err(Status::AccessDenied)
    );
    for mask in [0u64, 1 << 32, 1 << 17, 1 << 14] {
        assert_eq!(
            object_wait_check(&w.us, 1, [e, mask, 5, 0, 0, 0]),
            Err(Status::InvalidArgs),
            "mask {mask:#x}"
        );
    }
    assert!(
        object_wait_check(&w.us, 1, [e, 0x7000_0000, 5, 0, 0, 0]).is_ok(),
        "the user signals are waitable"
    );
    // the report: signals seen win; a pending interrupt is taken only when a wait was made (deadline != 0); else TIMED_OUT with what was seen
    let w1 = ksys::ObjectWait {
        handle: abi::Handle(1),
        mask: 1 << 24,
        deadline: 5,
        min: 0,
    };
    let taken = Cell::new(0);
    let take = |v: bool| {
        taken.set(taken.get() + 1);
        v
    };
    assert_eq!(
        ksys::object_wait_report(Ok(1 << 24), &w1, || take(true)),
        Ok((Some(1 << 24), None))
    );
    assert_eq!(
        taken.get(),
        0,
        "a satisfied wait leaves the interrupt flag alone"
    );
    assert_eq!(
        ksys::object_wait_report(Ok(0), &w1, || take(true)),
        Err((Status::Interrupted, Some(0), None))
    );
    assert_eq!(
        ksys::object_wait_report(Ok(0), &w1, || take(false)),
        Err((Status::TimedOut, Some(0), None))
    );
    let poll = ksys::ObjectWait {
        handle: abi::Handle(1),
        mask: 1 << 24,
        deadline: 0,
        min: 0,
    };
    taken.set(0);
    assert_eq!(
        ksys::object_wait_report(Ok(0), &poll, || take(true)),
        Err((Status::TimedOut, Some(0), None))
    );
    assert_eq!(taken.get(), 0, "a poll never takes the interrupt");
    assert_eq!(
        ksys::object_wait_report(Err(Status::BadHandle), &w1, || false),
        Err((Status::BadHandle, None, None))
    );
}

// ---- port_wait_many (the system library's `port_wait` is a wrapper of one record, OD158 (3)) ----

#[test]
fn port_wait_many_takes_a_full_register_handle_and_reports() {
    assert_eq!(
        ksys::port_wait_many_check([1 << 32, MEM, 1, 7, 48, 0]),
        Ok((abi::Handle(1 << 32), MEM, 1, 7, 48))
    );
    assert_eq!(
        ksys::port_wait_many_check([3, MEM, 64, 7, 16, 0]),
        Ok((abi::Handle(3), MEM, 64, 7, 16))
    );
    for cap in [0, 65, 1 << 32] {
        assert_eq!(
            ksys::port_wait_many_check([3, MEM, cap, 7, 48, 0]),
            Err(Status::InvalidArgs),
            "capacity {cap}"
        );
    }
    // the record size (OF3): 16 to 4096
    for rec in [0u64, 1, 15, 4097, 1 << 32] {
        assert_eq!(
            ksys::port_wait_many_check([3, MEM, 4, 7, rec, 0]),
            Err(Status::InvalidArgs),
            "record size {rec}"
        );
    }
    for rec in [16u64, 48, 64, 4096] {
        assert!(
            ksys::port_wait_many_check([3, MEM, 4, 7, rec, 0]).is_ok(),
            "record size {rec}"
        );
    }
    assert_eq!(
        ksys::port_wait_many_report(1, 5, || false),
        Ok((Some(1), None))
    );
    assert_eq!(
        ksys::port_wait_many_report(0, 5, || true),
        Err((Status::Interrupted, None, None))
    );
    assert_eq!(
        ksys::port_wait_many_report(0, 5, || false),
        Err((Status::TimedOut, None, None))
    );
    assert_eq!(
        ksys::port_wait_many_report(0, 0, || true),
        Err((Status::TimedOut, None, None)),
        "a poll is never interrupted"
    );
}

#[test]
fn a_port_poll_finds_a_ready_binding() {
    let mut w = world();
    let p = w.us.shared.procs.get(&1).unwrap();
    let port = ipc::port_create_in(
        &mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
        p.handles.held_mut(),
        &mut W::q(&mut w.jobs),
    )
    .unwrap();
    let e = w.event();
    let p = w.us.shared.procs.get(&1).unwrap();
    ipc::port_bind_in(
        &mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
        &p.handles,
        port,
        abi::Handle(e),
        1 << 24,
        77,
        &mut w.jobs,
    )
    .unwrap();
    let poll = |w: &mut W, h: abi::Handle| {
        let mut own = ksys::Spaces::one(&w.us.shared.procs, 1);
        port_poll_many(
            &mut w.us,
            &mut own.of(1),
            &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
            1,
            h,
            MEM,
            1,
            48,
        )
    };
    assert_eq!(poll(&mut w, port), Ok(0));
    ipc::object_signal(
        &mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
        &w.us.shared.procs[&1].handles,
        abi::Handle(e),
        0,
        1 << 24,
    )
    .unwrap();
    assert_eq!(poll(&mut w, port), Ok(1));
    // the record: the key, the observed signals, the kind (SIGNAL) and a zero payload
    let rec = w.peek(MEM, 48);
    assert_eq!(u64::from_le_bytes(rec[..8].try_into().unwrap()), 77);
    assert_eq!(u32::from_le_bytes(rec[8..12].try_into().unwrap()), 1 << 24);
    assert_eq!(
        u32::from_le_bytes(rec[12..16].try_into().unwrap()),
        abi::port_packet::SIGNAL
    );
    assert_eq!(&rec[16..], &[0; 32]);
    assert_eq!(poll(&mut w, abi::Handle(0x999)), Err(Status::BadHandle));
}

/// OF3: the record's size decides what a poll may take. A 48-byte record carries a user packet (kind, key, payload) and a longer one is the same record and
/// zeros; a record of 16 bytes (the library's `port_wait`) has no room for the payload, so a packet is left queued, never lost: BUFFER_TOO_SMALL when it is
/// first, and in a batch the records before it are written and the call stops.
#[test]
fn a_port_poll_writes_user_packets_by_the_record_size() {
    let mut w = world();
    let p = w.us.shared.procs.get(&1).unwrap();
    let port = ipc::port_create_in(
        &mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
        p.handles.held_mut(),
        &mut W::q(&mut w.jobs),
    )
    .unwrap();
    let e = w.event();
    let post = |w: &mut W, key: u64, tag: u8| {
        let p = w.us.shared.procs.get(&1).unwrap();
        ipc::port_queue_in(
            &mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
            &p.handles,
            port,
            key,
            [tag; 32],
            &mut w.jobs,
        )
        .unwrap();
    };
    let poll = |w: &mut W, cap: usize, rec: usize| {
        let mut own = ksys::Spaces::one(&w.us.shared.procs, 1);
        port_poll_many(
            &mut w.us,
            &mut own.of(1),
            &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
            1,
            port,
            MEM,
            cap,
            rec,
        )
    };
    post(&mut w, 5, 0xab);
    // the 16-byte record: no room for the payload
    assert_eq!(poll(&mut w, 1, 16), Err(Status::BufferTooSmall));
    assert_eq!(poll(&mut w, 4, 16), Err(Status::BufferTooSmall));
    assert_eq!(
        poll(&mut w, 4, 47),
        Err(Status::BufferTooSmall),
        "47 is short as well"
    );
    // a 64-byte record: the 48 bytes and zeros
    w.poke(MEM, &[0xee; 256]);
    assert_eq!(poll(&mut w, 1, 64), Ok(1));
    let rec = w.peek(MEM, 64);
    assert_eq!(u64::from_le_bytes(rec[..8].try_into().unwrap()), 5);
    assert_eq!(u32::from_le_bytes(rec[8..12].try_into().unwrap()), 0);
    assert_eq!(
        u32::from_le_bytes(rec[12..16].try_into().unwrap()),
        abi::port_packet::USER
    );
    assert_eq!(&rec[16..48], &[0xab; 32]);
    assert_eq!(
        &rec[48..64],
        &[0; 16],
        "the tail of a longer record is zeros"
    );
    assert_eq!(
        w.peek(MEM + 64, 8),
        vec![0xee; 8],
        "and nothing past the records is written"
    );
    assert_eq!(poll(&mut w, 1, 48), Ok(0), "taken once");
    // a batch: a signal, a packet, a signal: with 16-byte records the call writes the first and stops at the packet
    let p = w.us.shared.procs.get(&1).unwrap();
    ipc::port_bind_in(
        &mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
        &p.handles,
        port,
        abi::Handle(e),
        1 << 24,
        9,
        &mut w.jobs,
    )
    .unwrap();
    ipc::object_signal(
        &mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
        &w.us.shared.procs[&1].handles,
        abi::Handle(e),
        0,
        1 << 24,
    )
    .unwrap();
    post(&mut w, 6, 1);
    assert_eq!(poll(&mut w, 4, 16), Ok(1), "the signal before the packet");
    assert_eq!(
        poll(&mut w, 4, 16),
        Err(Status::BufferTooSmall),
        "the packet is first now"
    );
    assert_eq!(poll(&mut w, 4, 48), Ok(2), "both, oldest first");
    let rec = w.peek(MEM, 96);
    assert_eq!(u64::from_le_bytes(rec[..8].try_into().unwrap()), 6);
    assert_eq!(u64::from_le_bytes(rec[48..56].try_into().unwrap()), 9);
}

// ---- futex ----

use kcore::futex::Key;
use ksys::FutexCheck;

/// `futex_wait` of `who` in process `pid`, by the kernel's two halves.
fn wait_in(w: &mut W, pid: u64, who: u64, a: [u64; 6]) -> Result<FutexCheck, Status> {
    let mut own = ksys::Spaces::one(&w.us.shared.procs, pid);
    ksys::futex_wait_check(
        (&w.us, &mut own),
        &w.futexes,
        &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
        pid,
        w.futexes.node_of(who),
        a,
    )
}

/// The key of a wait that went to sleep.
fn slept(c: Result<FutexCheck, Status>) -> Key {
    match c.unwrap() {
        FutexCheck::Sleep { key } => key,
        other => panic!("not asleep: {other:?}"),
    }
}

#[test]
fn futex_wait_compares_polls_and_enqueues() {
    let mut w = world();
    w.poke(MEM, &5u32.to_le_bytes());
    let who = 42;
    let check = |w: &mut W, addr: u64, expected: u64, deadline: u64| {
        wait_in(w, 1, who, [addr, expected, deadline, 0, 0, 0])
    };
    assert_eq!(
        check(&mut w, MEM, 1 << 32, 9),
        Err(Status::InvalidArgs),
        "expected is 32 bits"
    );
    assert_eq!(
        check(&mut w, MEM + 1, 5, 9),
        Err(Status::InvalidArgs),
        "an unaligned word"
    );
    assert_eq!(
        check(&mut w, 0x10, 5, 9),
        Err(Status::InvalidArgs),
        "an unmapped word"
    );
    assert_eq!(
        check(&mut w, MEM, 6, 9).unwrap(),
        FutexCheck::Done(Status::ShouldWait),
        "the word changed: do not sleep"
    );
    assert_eq!(
        check(&mut w, MEM, 5, 0).unwrap(),
        FutexCheck::Done(Status::TimedOut),
        "a poll"
    );
    let key = Key::private(1, MEM);
    assert!(!w.futexes.contains(who), "neither refusal enqueued");
    let k = slept(check(&mut w, MEM, 5, 9));
    assert_eq!(k, key);
    assert!(w.futexes.contains(who));
    // woken by futex_wake: removed from the table, so the report is a plain success
    let ids = wake(&w, 1, [MEM, 1, 0, 0, 0, 0]).unwrap();
    assert_eq!(ids, vec![who]);
    assert_eq!(
        ksys::futex_wait_report(&w.futexes, key, w.futexes.node_of(who), || true),
        Ok((None, None))
    );
    // a sleeper whose deadline passed is still in the table: the report removes it
    slept(check(&mut w, MEM, 5, 9));
    assert_eq!(
        ksys::futex_wait_report(&w.futexes, key, w.futexes.node_of(who), || false),
        Err((Status::TimedOut, None, None))
    );
    assert!(!w.futexes.contains(who));
    slept(check(&mut w, MEM, 5, 9));
    assert_eq!(
        ksys::futex_wait_report(&w.futexes, key, w.futexes.node_of(who), || true),
        Err((Status::Interrupted, None, None))
    );
}

#[test]
fn futex_wake_checks_the_address_and_counts() {
    let mut w = world();
    for addr in [BASE - 4, BASE + 2, TOP - 2, u64::MAX - 1, 0] {
        assert_eq!(
            wake(&w, 1, [addr, 1, 0, 0, 0, 0]),
            Err(Status::InvalidArgs),
            "{addr:#x}"
        );
    }
    w.poke(MEM, &5u32.to_le_bytes());
    for who in [1u64, 2, 3] {
        slept(wait_in(&mut w, 1, who, [MEM, 5, 9, 0, 0, 0]));
    }
    assert_eq!(
        wake(&w, 1, [MEM, 2, 0, 0, 0, 0]).unwrap(),
        vec![1, 2],
        "oldest first, at most count"
    );
    assert_eq!(wake(&w, 1, [MEM, 9, 0, 0, 0, 0]).unwrap(), vec![3]);
    assert_eq!(
        wake(&w, 1, [MEM, 9, 0, 0, 0, 0]).unwrap(),
        Vec::<u64>::new()
    );
}

/// A second process that maps pages `first .. first + 4 - first` of the first one's VMO at `at` with `perms` (OF4: two processes that share a VMO).
fn share(w: &mut W, pid: u64, at: u64, first: u64, perms: Perms) {
    let kernel = PageTable::new(&mut w.mm).unwrap();
    let mut space = AddressSpace::new(PageTable::new_with_kernel_half(&mut w.mm, &kernel).unwrap());
    let vr_vmo = w.vmos.vr(w.vmo);
    space
        .map_region(&mut w.vmos, at, 4 - first, vr_vmo, first, perms.user())
        .unwrap();
    ksys::put_process(&w.us.shared.procs, pid, process(pid, space));
}

const SHARED: u64 = abi::futex_flags::SHARED;
const BITSET: u64 = abi::futex_flags::BITSET;
const OTHER: u64 = 0x70_0000;

#[test]
fn a_shared_futex_is_the_vmo_and_the_offset() {
    let mut w = world();
    // process 2 maps the VMO's pages 1.. at OTHER: its word at OTHER is the byte 0x1000 of the VMO, which process 1 has at MEM + 0x1000
    share(&mut w, 2, OTHER, 1, Perms::RW);
    w.poke(MEM + 0x1000, &7u32.to_le_bytes());
    let k = slept(wait_in(&mut w, 2, 20, [OTHER, 7, 9, SHARED, 0, 0]));
    assert_eq!(k, Key::shared(w.vmos.vr(w.vmo), 0x1000));
    // a private sleeper on the same word does not meet it, and one on another word of the VMO neither
    slept(wait_in(&mut w, 1, 10, [MEM + 0x1000, 7, 9, 0, 0, 0]));
    w.poke(MEM + 0x1004, &7u32.to_le_bytes());
    slept(wait_in(&mut w, 1, 11, [MEM + 0x1004, 7, 9, SHARED, 0, 0]));
    let mut ids = Vec::new();
    let n = ksys::futex_wake_in(
        &w.futexes,
        w.us.shared.procs.get(&1).unwrap().aspace.held_ref(),
        &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
        1,
        [MEM + 0x1000, 9, SHARED, 0, 0, 0],
        |t| ids.extend_from_slice(t),
    )
    .unwrap();
    assert_eq!(
        (n, ids),
        (1, vec![20]),
        "the wake from process 1 reaches process 2's sleeper only"
    );
    assert_eq!(
        wake(&w, 1, [MEM + 0x1000, 9, 0, 0, 0, 0]).unwrap(),
        vec![10]
    );
}

#[test]
fn a_shared_wake_needs_a_writable_mapping() {
    let mut w = world();
    share(&mut w, 2, OTHER, 0, Perms::R);
    w.poke(MEM, &1u32.to_le_bytes());
    slept(wait_in(&mut w, 2, 20, [OTHER, 1, 9, SHARED, 0, 0]));
    let mut ids = Vec::new();
    let mut try_wake = |w: &mut W, pid: u64, addr: u64| {
        ksys::futex_wake_in(
            &w.futexes,
            w.us.shared.procs.get(&pid).unwrap().aspace.held_ref(),
            &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
            pid,
            [addr, 9, SHARED, 0, 0, 0],
            |t| ids.extend_from_slice(t),
        )
    };
    // a reader may sleep (above) but not wake (OD151); an unmapped word is INVALID_ARGS before the permission
    assert_eq!(try_wake(&mut w, 2, OTHER), Err(Status::AccessDenied));
    assert_eq!(try_wake(&mut w, 2, 0x10), Err(Status::InvalidArgs));
    assert_eq!(try_wake(&mut w, 1, MEM), Ok(1));
    assert_eq!(ids, vec![20]);
}

#[test]
fn a_private_or_cow_mapping_refuses_the_shared_flag() {
    use kcore::aspace::ChildMode;
    let mut w = world();
    w.poke(MEM, &1u32.to_le_bytes());
    // a PRIVATE child and a SNAPSHOT child of the VMO, each mapped by process 2
    for (mode, at) in [
        (ChildMode::Private, OTHER),
        (ChildMode::Snapshot, OTHER + 0x10_0000),
    ] {
        w.vmos.reserve_n(2).unwrap();
        let c = w
            .vmos
            .child_prepare(
                &mut w.jobs,
                w.vmo,
                0,
                4,
                JobId::ROOT,
                mode,
                w.vmos.host_uids(2),
            )
            .unwrap();
        w.vmos.child_attach(&mut w.jobs, c.id, w.vmo, 0, 4, mode);
        if w.us.shared.procs.get(&2).is_none() {
            share(&mut w, 2, 0x90_0000, 0, Perms::R);
        }
        let space = w.us.shared.procs.get(&2).unwrap().aspace.held_mut();
        space
            .map_region(&mut w.vmos, at, 4, c, 0, Perms::RW.user())
            .unwrap();
        w.poke(MEM, &1u32.to_le_bytes());
        assert_eq!(
            wait_in(&mut w, 2, 30, [at, 0, 9, SHARED, 0, 0]),
            Err(Status::BadState),
            "{mode:?} child: its page can be replaced by a write"
        );
        // (a private wait on the child's word is fine)
        assert!(matches!(
            wait_in(&mut w, 2, 30, [at, 5, 9, 0, 0, 0]),
            Ok(FutexCheck::Done(Status::ShouldWait))
        ));
    }
    // the source of the children has children now (or a hidden node under it): it is refused too
    assert_eq!(
        wait_in(&mut w, 1, 31, [MEM, 1, 9, SHARED, 0, 0]),
        Err(Status::BadState),
        "a VMO with children"
    );
    // a plain mapping of a VMO of its own is fine; the refusal is made before the page is read
    let v2 = w.vmos.create(&mut w.jobs, 1).id;
    let space = w.us.shared.procs.get(&1).unwrap().aspace.held_mut();
    let vr_26378 = w.vmos.vr(v2);
    space
        .map_region(&mut w.vmos, 0x80_0000, 1, vr_26378, 0, Perms::RW.user())
        .unwrap();
    assert!(matches!(
        wait_in(&mut w, 1, 32, [0x80_0000, 0, 9, SHARED, 0, 0]),
        Ok(FutexCheck::Sleep { .. })
    ));
}

#[test]
fn the_flags_word_and_the_bitset_are_checked() {
    let mut w = world();
    w.poke(MEM, &1u32.to_le_bytes());
    let mut c = |a3: u64, a4: u64| wait_in(&mut w, 1, 50, [MEM, 1, 9, a3, a4, 0]);
    assert_eq!(c(4, 0), Err(Status::InvalidArgs), "an undefined bit");
    assert_eq!(c(1 << 40, 0), Err(Status::InvalidArgs));
    assert_eq!(c(BITSET, 0), Err(Status::InvalidArgs), "a bitset of 0");
    assert_eq!(
        c(BITSET, 1 << 32),
        Err(Status::InvalidArgs),
        "a bitset over 32 bits"
    );
    // without BITSET the register is not looked at
    assert!(matches!(c(0, 0), Ok(FutexCheck::Sleep { .. })));
    let mut w2 = world();
    w2.poke(MEM, &1u32.to_le_bytes());
    assert_eq!(wake(&w2, 1, [MEM, 1, 4, 0, 0, 0]), Err(Status::InvalidArgs));
    assert_eq!(
        wake(&w2, 1, [MEM, 1, BITSET, 0, 0, 0]),
        Err(Status::InvalidArgs)
    );
    assert_eq!(
        wake(&w2, 1, [MEM, 1, BITSET, 1 << 32, 0, 0]),
        Err(Status::InvalidArgs)
    );
    // the private wake of the quiet path does not take SHARED
    assert_eq!(
        wake(&w2, 1, [MEM, 1, SHARED, 0, 0, 0]),
        Err(Status::BadState)
    );
}

#[test]
fn a_bitset_wake_leaves_the_sleepers_it_does_not_name() {
    let mut w = world();
    w.poke(MEM, &1u32.to_le_bytes());
    slept(wait_in(&mut w, 1, 1, [MEM, 1, 9, BITSET, 0b0011, 0]));
    slept(wait_in(&mut w, 1, 2, [MEM, 1, 9, BITSET, 0b0100, 0]));
    slept(wait_in(&mut w, 1, 3, [MEM, 1, 9, 0, 0, 0])); // every bit
    assert_eq!(
        wake(&w, 1, [MEM, 9, BITSET, 0b1000, 0, 0]).unwrap(),
        vec![3],
        "only the plain sleeper answers to bit 3"
    );
    assert_eq!(
        wake(&w, 1, [MEM, 9, BITSET, 0b0110, 0, 0]).unwrap(),
        vec![1, 2]
    );
}

/// `futex_requeue` in process `pid`, by the kernel's two halves.
fn requeue(w: &mut W, pid: u64, a: [u64; 6]) -> Result<(usize, usize, Vec<u64>), Status> {
    let mut own = ksys::Spaces::one(&w.us.shared.procs, pid);
    let r = ksys::futex_requeue_resolve(
        &w.us,
        &mut own,
        &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
        pid,
        a,
    )?;
    let mut ids = Vec::new();
    let (n, m) = ksys::futex_requeue(&w.futexes, &w.mm.mem, &r, |t| ids.extend_from_slice(t))?;
    Ok((n, m, ids))
}

#[test]
fn requeue_moves_waiters_and_checks_in_order() {
    let mut w = world();
    let (a1, a2) = (MEM, MEM + 8);
    w.poke(a1, &5u32.to_le_bytes());
    let keys: Vec<_> = (1..=4u64)
        .map(|who| slept(wait_in(&mut w, 1, who, [a1, 5, 9, 0, 0, 0])))
        .collect();
    // errors, each by itself
    assert_eq!(
        requeue(&mut w, 1, [a1, a2, 1, 1, 1 << 32, 0]),
        Err(Status::InvalidArgs),
        "expected is 32 bits"
    );
    assert_eq!(
        requeue(&mut w, 1, [a1, a2, 1, 1, 5, 4]),
        Err(Status::InvalidArgs),
        "a flag not defined"
    );
    assert_eq!(
        requeue(&mut w, 1, [a1, a2, 1, 1, 5, BITSET]),
        Err(Status::InvalidArgs),
        "a requeue has no bitset"
    );
    assert_eq!(
        requeue(&mut w, 1, [a1 + 1, a2, 1, 1, 5, 0]),
        Err(Status::InvalidArgs)
    );
    assert_eq!(
        requeue(&mut w, 1, [a1, 0x10, 1, 1, 5, 0]),
        Err(Status::InvalidArgs),
        "the second word is unmapped"
    );
    assert_eq!(
        requeue(&mut w, 1, [a1, a1, 1, 1, 5, 0]),
        Err(Status::InvalidArgs),
        "one futex twice"
    );
    assert_eq!(
        requeue(&mut w, 1, [a1, a2, 1, 1, 6, 0]),
        Err(Status::ShouldWait),
        "the word changed: nothing is done"
    );
    assert_eq!(w.futexes.len(), 4);
    // wake 1, move 2: the oldest wakes, the next two go to a2, the last stays
    assert_eq!(
        requeue(&mut w, 1, [a1, a2, 1, 2, 5, 0]),
        Ok((1, 2, vec![1]))
    );
    assert!(w.futexes.contains(2) && w.futexes.contains(3) && w.futexes.contains(4));
    assert_eq!(
        w.futexes.node_of(2).bucket(),
        w.futexes.bucket_of(Key::private(1, a2))
    );
    assert_eq!(
        w.futexes.node_of(4).bucket(),
        w.futexes.bucket_of(Key::private(1, a1))
    );
    // the moved sleepers answer to a wake of the new word and report by the mark they hold
    assert_eq!(wake(&w, 1, [a2, 9, 0, 0, 0, 0]).unwrap(), vec![2, 3]);
    let key = keys[3];
    assert_eq!(
        ksys::futex_wait_report(&w.futexes, key, w.futexes.node_of(4), || false),
        Err((Status::TimedOut, None, None))
    );
    assert!(w.futexes.is_empty());
    // a sleeper that was moved and then times out is found where it went
    let k = slept(wait_in(&mut w, 1, 7, [a1, 5, 9, 0, 0, 0]));
    assert_eq!(requeue(&mut w, 1, [a1, a2, 0, 9, 5, 0]), Ok((0, 1, vec![])));
    assert_eq!(
        ksys::futex_wait_report(&w.futexes, k, w.futexes.node_of(7), || false),
        Err((Status::TimedOut, None, None))
    );
    assert!(w.futexes.is_empty());
}

#[test]
fn a_shared_requeue_needs_both_words_writable_and_shared_keys() {
    let mut w = world();
    share(&mut w, 2, OTHER, 0, Perms::RW);
    w.poke(MEM, &5u32.to_le_bytes());
    slept(wait_in(&mut w, 2, 20, [OTHER, 5, 9, SHARED, 0, 0]));
    slept(wait_in(&mut w, 2, 21, [OTHER, 5, 9, SHARED, 0, 0]));
    // a private requeue of the same words does not see them
    assert_eq!(
        requeue(&mut w, 1, [MEM, MEM + 8, 9, 9, 5, 0]),
        Ok((0, 0, vec![]))
    );
    assert_eq!(
        requeue(&mut w, 1, [MEM, MEM + 8, 1, 9, 5, SHARED]),
        Ok((1, 1, vec![20]))
    );
    assert_eq!(
        wake(&w, 1, [MEM + 8, 9, SHARED, 0, 0, 0]).unwrap_or_default(),
        Vec::<u64>::new()
    );
    let mut ids = Vec::new();
    let n = ksys::futex_wake_in(
        &w.futexes,
        w.us.shared.procs.get(&2).unwrap().aspace.held_ref(),
        &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
        2,
        [OTHER + 8, 9, SHARED, 0, 0, 0],
        |t| ids.extend_from_slice(t),
    );
    assert_eq!((n, ids), (Ok(1), vec![21]));
    // a reader's mapping may not requeue
    share(&mut w, 3, 0x91_0000, 0, Perms::R);
    assert_eq!(
        requeue(&mut w, 3, [0x91_0000, 0x91_0008, 1, 1, 5, SHARED]),
        Err(Status::AccessDenied)
    );
}

#[test]
fn a_child_made_after_the_wait_does_not_strand_the_sleeper() {
    use kcore::aspace::ChildMode;
    for mode in [ChildMode::Private, ChildMode::Snapshot] {
        let mut w = world();
        share(&mut w, 2, OTHER, 0, Perms::RW);
        w.poke(MEM, &1u32.to_le_bytes());
        slept(wait_in(&mut w, 2, 20, [OTHER, 1, 9, SHARED, 0, 0]));
        w.vmos.reserve_n(2).unwrap();
        let c = w
            .vmos
            .child_prepare(
                &mut w.jobs,
                w.vmo,
                0,
                4,
                JobId::ROOT,
                mode,
                w.vmos.host_uids(2),
            )
            .unwrap();
        w.vmos.child_attach(&mut w.jobs, c.id, w.vmo, 0, 4, mode);
        // the wake, the requeue and the sleeper's own report go by the key: the VMO has a child now, and none of them is refused
        let mut ids = Vec::new();
        let n = ksys::futex_wake_in(
            &w.futexes,
            w.us.shared.procs.get(&1).unwrap().aspace.held_ref(),
            &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
            1,
            [MEM + 8, 9, SHARED, 0, 0, 0],
            |t| ids.extend_from_slice(t),
        );
        assert_eq!(
            (n, ids.len()),
            (Ok(0), 0),
            "{mode:?}: a wake of another word is fine"
        );
        let mut ids = Vec::new();
        let n = ksys::futex_wake_in(
            &w.futexes,
            w.us.shared.procs.get(&1).unwrap().aspace.held_ref(),
            &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
            1,
            [MEM, 9, SHARED, 0, 0, 0],
            |t| ids.extend_from_slice(t),
        );
        assert_eq!((n, ids), (Ok(1), vec![20]), "{mode:?}");
        // a new sleeper is refused, as the VMO is not stable
        assert_eq!(
            wait_in(&mut w, 2, 21, [OTHER, 1, 9, SHARED, 0, 0]),
            Err(Status::BadState)
        );
    }
}

#[test]
fn a_shared_requeue_reports_its_arguments_before_its_rights() {
    let mut w = world();
    share(&mut w, 3, 0x91_0000, 0, Perms::R);
    let (a1, a2) = (0x91_0000, 0x91_0008);
    // one futex twice and an unmapped second word are INVALID_ARGS even where the mapping is a reader's
    assert_eq!(
        requeue(&mut w, 3, [a1, a1, 1, 1, 5, SHARED]),
        Err(Status::InvalidArgs)
    );
    assert_eq!(
        requeue(&mut w, 3, [a1, 0x10, 1, 1, 5, SHARED]),
        Err(Status::InvalidArgs)
    );
    assert_eq!(
        requeue(&mut w, 3, [a1, a2, 1, 1, 5, SHARED]),
        Err(Status::AccessDenied)
    );
}

// ---- channel_call ----

/// A call record at MEM: request bytes at MEM+0x100 (a transaction id then a body), reply buffer at MEM+0x400.
fn call_record(w: &mut W, ch: u64, nbytes: u32, deadline: u64) -> [u64; 6] {
    let mut rec = Vec::new();
    for v in [MEM + 0x100, MEM + 0x200] {
        rec.extend_from_slice(&v.to_le_bytes());
    }
    rec.extend_from_slice(&nbytes.to_le_bytes());
    rec.extend_from_slice(&0u32.to_le_bytes());
    for v in [MEM + 0x400, MEM + 0x500] {
        rec.extend_from_slice(&v.to_le_bytes());
    }
    rec.extend_from_slice(&64u32.to_le_bytes());
    rec.extend_from_slice(&4u32.to_le_bytes());
    rec.extend_from_slice(&deadline.to_le_bytes());
    w.poke(MEM, &rec);
    w.poke(MEM + 0x100, &[7, 0, 0, 0, 1, 2, 3, 4]);
    [ch, MEM, 0, 0, 0, 0]
}

/// `channel_call`'s reply half in process 1, holding its space (as the kernel does).
fn call_reply(w: &mut W, call: &ksys::Call, interrupted: bool) -> ksys::Reply {
    call_reply_ends(w, call, interrupted, false)
}

/// The same, with the call over by its deadline or its caller's kill (`ends`, IPK5).
fn call_reply_ends(w: &mut W, call: &ksys::Call, interrupted: bool, ends: bool) -> ksys::Reply {
    let mut own = ksys::Spaces::one(&w.us.shared.procs, 1);
    channel_call_reply(
        &mut w.us,
        (
            &mut own.of(1),
            &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
        ),
        1,
        call,
        || interrupted,
        ends,
    )
}

/// The server's read of the oldest message at `server` (a call's request, which marks its call read), as process 1 does it.
fn server_reads(w: &mut W, server: u64) -> ipc::Received {
    ipc::channel_read_in(
        &mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
        w.us.shared.procs.get(&1).unwrap().handles.held_mut(),
        abi::Handle(server),
        4096,
        8,
        &mut w.jobs,
    )
    .unwrap()
}

/// The server's answer to call `id` from `server`, by its id: staged in the call's record (CALL2), never queued.
fn server_replies(w: &mut W, server: u64, id: u64, bytes: &[u8]) -> Result<(), Status> {
    ipc::channel_reply_in(
        &mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
        w.us.shared.procs.get(&1).unwrap().handles.held_mut(),
        abi::Handle(server),
        id,
        bytes,
        &[],
        &mut w.jobs,
        &mut |_, _| {},
    )
}

fn send(w: &mut W, a: [u64; 6], interrupted: bool) -> Result<ksys::Call, Status> {
    send_as(w, a, interrupted, 1)
}

/// `send` for the call numbered `w_next` (the kernel's counter is a static: the number is the caller's).
fn send_as(w: &mut W, a: [u64; 6], interrupted: bool, w_next: u64) -> Result<ksys::Call, Status> {
    let mut own = ksys::Spaces::one(&w.us.shared.procs, 1);
    channel_call_send(
        &mut w.us,
        (
            &mut own.of(1),
            &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
        ),
        1,
        (7, w_next),
        a,
        || interrupted,
    )
}

#[test]
fn a_call_sends_waits_for_its_reply_id_and_takes_the_reply_from_its_record() {
    let mut w = world();
    let (client, server) = w.channel();
    let a = call_record(&mut w, client, 8, 9);
    let call = send(&mut w, a, false).unwrap();
    assert_eq!(call.deadline, 9);
    assert_ne!(call.id, 0, "the call has a reply id");
    // the request is on the server's end; nothing is ready for the client yet
    assert!(!channel_call_ready(&w.us, 1, &call, false));
    assert!(
        channel_call_ready(&w.us, 1, &call, true),
        "an interrupt ends the sleep"
    );
    w.us.shared.procs.get(&1).unwrap().aspace.set_killed(1);
    assert!(channel_call_ready(&w.us, 1, &call, false), "so does a kill");
    w.us.shared
        .procs
        .get(&1)
        .unwrap()
        .aspace
        .life()
        .force(kcore::procstate::RUNNING, None, None);
    assert!(
        channel_call_ready(&w.us, 9, &call, false),
        "and a process that is gone"
    );
    // a plain message the other way does not end it (a message is never a reply); the reply by the call's id does
    let mut other = vec![7u8, 0, 0, 0];
    other.extend_from_slice(b"no");
    ipc::channel_write_in(
        &mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
        w.us.shared.procs.get(&1).unwrap().handles.held_mut(),
        abi::Handle(server),
        &other,
        &[],
        &mut w.jobs,
    )
    .unwrap();
    assert!(!channel_call_ready(&w.us, 1, &call, false));
    let req = server_reads(&mut w, server);
    assert_eq!(
        req.lent.map(|t| t.id),
        Some(call.id),
        "the request names its call"
    );
    assert_eq!(
        server_replies(&mut w, server, call.id + 1000, b"x"),
        Err(Status::CallerGone),
        "an id that names no call"
    );
    assert!(!channel_call_ready(&w.us, 1, &call, false));
    server_replies(&mut w, server, call.id, b"yes").unwrap();
    assert!(channel_call_ready(&w.us, 1, &call, false));
    let r = call_reply(&mut w, &call, false);
    assert_eq!(r, Ok((Some(3), Some(0))));
    assert_eq!(w.peek(MEM + 0x400, 3), b"yes");
}

#[test]
fn the_request_half_checks_in_order() {
    let mut w = world();
    let (client, _server) = w.channel();
    let good = call_record(&mut w, client, 8, 9);
    assert_eq!(
        send(&mut w, [1 << 32, MEM, 0, 0, 0, 0], false),
        Err(Status::BadHandle)
    );
    assert_eq!(
        send(&mut w, [client, 0x10, 0, 0, 0, 0], false),
        Err(Status::InvalidArgs),
        "the record is read first"
    );
    let a = call_record(&mut w, client, abi::limits::MAX_MSG_BYTES as u32 + 1, 9);
    assert_eq!(send(&mut w, a, false), Err(Status::TooBig));
    let a = call_record(&mut w, client, 3, 9);
    assert!(
        send(&mut w, a, false).is_ok(),
        "a request may be any length: the kernel reads no message's bytes"
    );
    let a = call_record(&mut w, client, 8, 9);
    assert_eq!(
        send(&mut w, a, true),
        Err(Status::NotDelivered),
        "an interrupt ends it before anything is sent: nothing happened (CALL3)"
    );
    let a = call_record(&mut w, client, 8, 0);
    assert_eq!(
        send(&mut w, a, true),
        Err(Status::InvalidArgs),
        "a deadline of 0 is refused (IPK5), before the interrupt is looked at"
    );
    let a = call_record(&mut w, 0x999, 8, 9);
    assert_eq!(send(&mut w, a, false), Err(Status::BadHandle));
    let e = w.event();
    let a = call_record(&mut w, e, 8, 9);
    assert_eq!(send(&mut w, a, false), Err(Status::WrongType));
    let ro =
        w.us.shared
            .procs
            .get(&1)
            .unwrap()
            .handles
            .held_mut()
            .duplicate(
                &mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
                abi::Handle(client),
                Rights::READ,
            )
            .unwrap();
    let a = call_record(&mut w, ro.0, 8, 9);
    assert_eq!(send(&mut w, a, false), Err(Status::AccessDenied));
    let _ = good;
}

#[test]
fn the_reply_half_reports_by_what_is_there() {
    let mut w = world();
    let (client, server) = w.channel();
    let a = call_record(&mut w, client, 8, 9);
    let call = send(&mut w, a, false).unwrap();
    // nothing came: TIMED_OUT, or INTERRUPTED when an interrupt ended the wait (the request stays queued)
    assert_eq!(
        call_reply(&mut w, &call, false),
        Err((Status::TimedOut, Some(0), None))
    );
    // an interrupt before the server read the request withdraws it: NOT_DELIVERED, the queue is as it was (CALL3)
    assert_eq!(
        call_reply(&mut w, &call, true),
        Err((Status::NotDelivered, None, None))
    );
    let a = call_record(&mut w, client, 8, 9);
    let call = send(&mut w, a, false).unwrap();
    let req = server_reads(&mut w, server);
    assert_eq!(req.lent.map(|t| t.id), Some(call.id));
    // an interrupt after the server read it parks the call: INTERRUPTED with the call's id in `a1`, kept for a resume
    assert_eq!(
        call_reply(&mut w, &call, true),
        Err((Status::Interrupted, Some(call.id), None))
    );
    assert!(call.kept.get());
    call.kept.set(false);
    // a reply too big for the buffer: the sizes come back, the reply stays in the record
    server_replies(&mut w, server, call.id, &[0u8; 100]).unwrap();
    assert_eq!(
        call_reply(&mut w, &call, false),
        Err((Status::BufferTooSmall, Some(100), Some(0)))
    );
    assert!(
        call.kept.get(),
        "a reply that did not fit is kept for a resume (CALL3)"
    );
    // a bad reply buffer loses nothing: the checks come before the message is taken
    let mut c2 = ksys::Call {
        rd_bytes: 0x10,
        ..call
    };
    c2.rd_max_bytes = 200;
    assert_eq!(
        call_reply(&mut w, &c2, false),
        Err((Status::InvalidArgs, None, None))
    );
    c2.rd_bytes = MEM + 0x400;
    assert_eq!(
        call_reply(&mut w, &c2, false),
        Ok((Some(100), Some(0))),
        "the reply was still there"
    );
}

/// OSP4 part 3, review m3 (DC1): the kernel enters the call in the donation graph **before** the send queues its request, under the number the kernel's
/// counter gave it (`waits::call_send_free`: `pi_call_begin(me, id)`, then the send), so a read that commits the request with no `OBJ0` at
/// once finds the call begun. That needs the send to give the call exactly the number it is passed, and the request to carry it. The
/// kernel's order itself (begin, then send) is straight-line code in one section and is not reachable from the host; its debug assertion checks the
/// numbers match. Mutation: the send numbering the call with another number than it was passed fails the assert.
#[test]
fn a_call_is_numbered_by_the_number_it_is_given() {
    let mut w = world();
    let (client, server) = w.channel();
    let before = 41u64;
    let a = call_record(&mut w, client, 8, 9);
    send_as(&mut w, a, false, before).unwrap();
    let mut lent = None;
    {
        let p = w.us.shared.procs.get(&1).unwrap();
        let mut oc = kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec);
        let mut v = oc.view();
        let r = kcore::ipc::hot::read_begin(
            &mut v,
            p.handles.held_ref(),
            abi::Handle(server),
            None,
            (64, 0),
            usize::MAX,
        )
        .unwrap();
        let _ = r.commit(&mut v, &mut w.jobs, &mut |x| lent = Some(x));
    }
    assert_eq!(
        lent.map(|t| (t.tid, t.call_no)),
        Some((7, before)),
        "m3: the request's reader lends to the call numbered as `next_call` was before the send (the number the kernel began the call under)"
    );
}

/// OSP4 part 3, review m4 and re-review A1, CALL2: the full path's reply half that finds no reply in its call's record reports TIMED_OUT from its one take,
/// never SHOULD_WAIT, and the kernel's reply half waits again for that only before the deadline and only for a caller that is not killed (a killed caller's
/// wait ends at once: waiting again would loop for ever). Mutations: `call_reply_read` without its SHOULD_WAIT-to-TIMED_OUT mapping fails the first assert;
/// `channel_call_waits_again` without its `killed` check fails the kill assert.
#[test]
fn the_reply_half_meeting_no_reply_times_out_and_a_killed_caller_does_not_wait_again() {
    let mut w = world();
    let (client, server) = w.channel();
    let a = call_record(&mut w, client, 8, 1_000);
    let call = send(&mut w, a, false).unwrap();
    let r = call_reply(&mut w, &call, false);
    assert_eq!(
        r,
        Err((Status::TimedOut, Some(0), None)),
        "m4: the record holds no reply: TIMED_OUT (the reply half waits again), not SHOULD_WAIT"
    );
    assert!(
        channel_call_waits_again(&w.us, 1, &call, &r, 10),
        "before the deadline the reply half waits again"
    );
    assert!(
        !channel_call_waits_again(&w.us, 1, &call, &r, 1_000),
        "not at the deadline"
    );
    assert!(
        !channel_call_waits_again(&w.us, 9, &call, &r, 10),
        "nor for a process that is gone"
    );
    assert!(
        !channel_call_waits_again(
            &w.us,
            1,
            &call,
            &Err((Status::BufferTooSmall, Some(7), Some(0))),
            10
        ),
        "nor for any other answer"
    );
    w.us.shared.procs.get(&1).unwrap().aspace.set_killed(9);
    assert!(
        channel_call_ready(&w.us, 1, &call, false),
        "a kill ends the wait at once"
    );
    assert!(
        !channel_call_waits_again(&w.us, 1, &call, &r, 10),
        "A1: so a killed caller leaves with the TIMED_OUT instead of waiting again for ever"
    );
    w.us.shared
        .procs
        .get(&1)
        .unwrap()
        .aspace
        .life()
        .force(kcore::procstate::RUNNING, None, None);
    // the server answers, by the call's id: the reply half takes it
    let req = server_reads(&mut w, server);
    assert_eq!(req.lent.map(|t| t.id), Some(call.id));
    server_replies(&mut w, server, call.id, b"yes").unwrap();
    assert_eq!(call_reply(&mut w, &call, false), Ok((Some(3), Some(0))));
    assert_eq!(w.peek(MEM + 0x400, 3), b"yes");
}

// ---- T215: the copies of a big channel_call are outside the object lock ----

#[test]
fn a_big_call_takes_its_request_staged_and_leaves_its_reply_to_copy_out() {
    let mut w = world();
    let (client, server) = w.channel();
    // the request: 2 KiB the caller copied in before the section; its record names a source nothing is mapped at
    let mut a = call_record(&mut w, client, 2048, 9);
    let nowhere = 0x7000_0000u64;
    let mut rec = w.peek(MEM, 56);
    rec[0..8].copy_from_slice(&nowhere.to_le_bytes());
    w.poke(MEM, &rec);
    a[1] = MEM;
    let mut body = vec![7u8, 0, 0, 0];
    body.extend((0..2044u32).map(|i| (i % 251) as u8));
    let staged = ksys::Staged {
        data: body.clone(),
        handles: Vec::new(),
    };
    let mut own = ksys::Spaces::one(&w.us.shared.procs, 1);
    let call = channel_call_send_staged(
        &mut w.us,
        (
            &mut own.of(1),
            &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
        ),
        1,
        (7, 1),
        a,
        Some(staged),
        || false,
    )
    .expect("the staged bytes are used, not the pointer");
    drop(own);
    assert_ne!(call.id, 0);
    // a reply of 2 KiB is left for the caller to copy out; the destination was checked and the message taken. (the call's own record is read again for the
    // reply, from the `Call` it made: its reply buffer is 64 bytes, so a bigger `Call` is made by hand)
    let big = ksys::Call {
        rd_max_bytes: 4096,
        rd_bytes: MEM + 0x1000,
        ..call
    };
    let mut reply = vec![7u8, 0, 0, 0];
    reply.extend((0..2044u32).map(|i| (i % 241) as u8));
    let req = server_reads(&mut w, server);
    assert_eq!(
        (req.data, req.lent.map(|t| t.id)),
        (body.clone(), Some(call.id))
    );
    server_replies(&mut w, server, call.id, &reply).unwrap();
    let mut deferred = None;
    let mut own = ksys::Spaces::one(&w.us.shared.procs, 1);
    let r = channel_call_reply_deferred(
        &mut w.us,
        (
            &mut own.of(1),
            &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
        ),
        1,
        &big,
        &mut deferred,
        true,
        || false,
        false,
    );
    drop(own);
    assert_eq!(r, Ok((Some(2048), Some(0))));
    let d = deferred.expect("a big reply is left for the caller");
    assert_eq!((d.bytes_at, d.data()), (MEM + 0x1000, &reply[..]));
    assert_eq!(
        w.peek(MEM + 0x1000, 4),
        vec![0; 4],
        "nothing was copied in the call"
    );
    // (OD161) nothing was taken either: the reply is in the call's record (held by the read) and charged until the caller has copied it out and
    // committed
    let charged = |w: &W| w.us.shared.reg.queued_bytes_scan();
    let held = charged(&w);
    assert!(held >= 2048, "the reply is still charged: {held}");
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
        ksys::deferred_copy(
            p.aspace.held_mut(),
            &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
            &d,
            0,
            d.data().len(),
        )
        .unwrap();
        let _ = objs;
        let done = ksys::deferred_commit(
            objs,
            p.handles.held_mut(),
            p.aspace.held_mut(),
            &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
            d,
            &mut None,
        );
        assert!(matches!(
            done,
            ksys::Committed::Done(Ok((Some(2048), Some(0))))
        ));
    }
    assert_eq!(w.peek(MEM + 0x1000, 2048), reply);
    assert!(
        charged(&w) + 2048 <= held,
        "the commit took it: {} of {held} left",
        charged(&w)
    );
}

/// NR7 (F5): the owner of a shared PI futex is asked of the VMO's list of mappings (`ksys::futex_pi_maps_shared`), under the family's lock, for any process:
/// three processes passing one PI lock never see RETRY or SHOULD_WAIT (there is no recheck to count and the settle limit is the kernel's own loop), and the
/// answer follows each process's permissions.
#[test]
fn the_owner_of_a_shared_pi_lock_is_asked_of_the_index_for_any_process() {
    let mut w = world();
    let vmo = w.vmos.vr(w.vmo);
    // processes 2 and 3 map the same VMO (the world's process 1 maps it already, writable); 3 read-only
    let mut spaces = Vec::new();
    for (pid, perms) in [(2u64, Perms::RW.user()), (3, Perms::R.user())] {
        let mut a = AddressSpace::new(PageTable::new(&mut w.mm).unwrap());
        a.set_owner_fresh(pid);
        a.map_region(&mut w.vmos, MEM + 0x10_0000 * pid, 4, vmo, 0, perms)
            .unwrap();
        spaces.push(a);
    }
    let word = 0x40u64;
    // (the world's process 1 was built with `AddressSpace::new`, which gives a space an owner id of no process, from a counter: the one the list has besides 2 and 3)
    let first = w
        .vmos
        .mappings(w.vmo)
        .iter()
        .map(|((o, _), _)| *o)
        .find(|o| *o != 2 && *o != 3)
        .expect("the first process's mapping");
    let mut mem = kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs);
    for pid in [first, 2, 3] {
        // (the lock passes around the processes: each in turn is the owner a locker in another one asks about)
        let answer = ksys::futex_pi_maps_shared(&mut mem, pid, (vmo, word));
        assert_eq!(
            answer,
            pid != 3,
            "process {pid} maps the word writable: {answer}"
        );
    }
    assert!(
        !ksys::futex_pi_maps_shared(&mut mem, 4, (vmo, word)),
        "a process that maps nothing"
    );
    assert!(
        !ksys::futex_pi_maps_shared(&mut mem, 2, (vmo, 5 * 4096)),
        "a word past the mapping"
    );
}

/// NR7, NR9: a PI call whose step found the word changing every time posts `Need::Settle` (`ksys::settle_need`) and the kernel's one remake loop asks
/// `ksys::settle_step` before it makes the call again, after a preemption point: no interrupt and the deadline not reached is `Ok` (again); `thread_interrupt` is
/// INTERRUPTED, taken once; the deadline is TIMED_OUT, checked before the call is made again, and no deadline (`None`) never is; the loop below is the trap's, driven
/// by a step that settles on a round, so the rounds, the points between them and each way out are counted.
#[test]
fn a_pi_call_whose_word_keeps_changing_is_made_again_until_it_settles_a_signal_or_the_deadline() {
    use kcore::aspace::NeedKind;
    use ksys::{settle_need, settle_step, SettleStep};
    use std::cell::Cell;
    // the need names the deadline, and none is the largest word
    assert_eq!(
        settle_need(Some(77)).kind(),
        NeedKind::Settle { deadline: 77 }
    );
    assert_eq!(
        settle_need(None).kind(),
        NeedKind::Settle { deadline: u64::MAX }
    );
    // the loop of `need_restart`: the call refuses with the need until `settles_on`, a point between two rounds, the verdict before the next
    let run =
        |deadline: Option<u64>, settles_on: u32, interrupt_on: u32, clock: &dyn Fn(u32) -> u64| {
            let (rounds, points) = (Cell::new(0u32), Cell::new(0u32));
            let r = loop {
                rounds.set(rounds.get() + 1);
                if rounds.get() == settles_on {
                    break Ok(());
                }
                let NeedKind::Settle { deadline } = settle_need(deadline).kind() else {
                    unreachable!()
                };
                points.set(points.get() + 1);
                match settle_step(
                    deadline,
                    false,
                    || rounds.get() == interrupt_on,
                    || clock(points.get()),
                ) {
                    SettleStep::End(e) => break Err(e),
                    SettleStep::Again => {}
                    SettleStep::Killed => unreachable!(),
                }
            };
            (r, rounds.get(), points.get())
        };
    // settles on the fifth round: four points between
    assert_eq!(run(None, 5, 0, &|_| 0), (Ok(()), 5, 4));
    // an interrupt after the second round ends it, and is asked once a round
    assert_eq!(
        run(Some(u64::MAX), 99, 2, &|_| 0),
        (Err(Status::Interrupted), 2, 2)
    );
    // the deadline: checked after the point and before the call is made again; a poll (0) is over at once
    assert_eq!(
        run(Some(3), 99, 0, &|p| u64::from(p)),
        (Err(Status::TimedOut), 3, 3)
    );
    assert_eq!(run(Some(0), 99, 0, &|_| 0), (Err(Status::TimedOut), 1, 1));
    // a kill is checked first: nothing is taken, the interrupt stays for the thread's end
    let taken = Cell::new(false);
    assert_eq!(
        settle_step(
            0,
            true,
            || {
                taken.set(true);
                true
            },
            || u64::MAX
        ),
        SettleStep::Killed
    );
    assert!(!taken.get(), "a killed thread's interrupt is not taken");
    // no deadline: the clock is not asked
    assert_eq!(
        settle_step(u64::MAX, false, || false, || unreachable!("no clock")),
        SettleStep::Again
    );
    // no deadline never ends it
    assert_eq!(
        run(None, 1000, 0, &|p| u64::from(p) << 40),
        (Ok(()), 1000, 999)
    );
}

/// NR10: a wait makes nothing for its process (no index of buckets, no room to make): the sleepers of one process in two futexes queue, and a wake takes
/// the ones of its word.
#[test]
fn futex_wait_makes_nothing_for_its_process() {
    let mut w = world();
    w.poke(MEM, &5u32.to_le_bytes());
    w.poke(MEM + 0x40, &5u32.to_le_bytes());
    slept(wait_in(&mut w, 1, 40, [MEM, 5, 9, 0, 0, 0]));
    slept(wait_in(&mut w, 1, 41, [MEM, 5, 9, 0, 0, 0]));
    slept(wait_in(&mut w, 1, 42, [MEM + 0x40, 5, 9, 0, 0, 0]));
    assert_eq!(w.futexes.len(), 3);
    assert_eq!(wake(&w, 1, [MEM, 9, 0, 0, 0, 0]).unwrap().len(), 2);
    assert_eq!(w.futexes.len(), 1);
    assert_eq!(wake(&w, 1, [MEM + 0x40, 9, 0, 0, 0, 0]).unwrap(), vec![42]);
    assert!(w.futexes.is_empty());
}

/// KSC3 (T216 (1)): the lookup the give-up of a PI waiter makes finds the lock word of the futex only when it is translated now and the address still names
/// the futex, and commits nothing.
#[test]
fn the_pi_give_up_finds_its_word_by_translation_alone() {
    let mut w = world();
    let key = Key::private(1, MEM);
    // the page is not there (a lazily backed page nobody touched): nothing is found, and nothing is made
    {
        let own = ksys::Spaces::one(&w.us.shared.procs, 1);
        assert_eq!(ksys::futex_pi_peek(&own, &w.mm, 1, MEM, key), None);
    }
    // the lock call resolved it for writing (the page is committed)
    let word = {
        let mut own = ksys::Spaces::one(&w.us.shared.procs, 1);
        ksys::futex_pi_resolve(
            &w.us,
            &mut own,
            &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
            1,
            MEM,
            0,
            true,
        )
        .unwrap()
    };
    let frames_before = w.mm.db.free_count();
    let own = ksys::Spaces::one(&w.us.shared.procs, 1);
    let found = ksys::futex_pi_peek(&own, &w.mm, 1, MEM, key).expect("the page is there");
    assert_eq!((found.pa, found.key), (word.pa, key));
    assert_eq!(
        ksys::futex_pi_peek(&own, &w.mm, 1, MEM + 8, key),
        None,
        "another address does not name this futex"
    );
    assert_eq!(
        ksys::futex_pi_peek(&own, &w.mm, 1, MEM, Key::private(1, MEM + 8)),
        None,
        "nor another key at this address"
    );
    assert_eq!(
        ksys::futex_pi_peek(&own, &w.mm, 1, MEM + 0x1000, Key::private(1, MEM + 0x1000)),
        None,
        "a page nobody has touched is not there"
    );
    assert_eq!(
        ksys::futex_pi_peek(&own, &w.mm, 2, MEM, key),
        None,
        "a process the call does not hold"
    );
    drop(own);
    assert_eq!(
        w.mm.db.free_count(),
        frames_before,
        "the lookups made no frame"
    );
}

// ---- CALL3: the resume's checks, and what a withdrawn call keeps ----

/// `channel_call_resume`'s first half in process 1: the call the thread keeps as `id` on `ch`, found by the record `ptr` (`keeps`: whether the thread's own array has it).
fn resume(w: &mut W, (ch, id, ptr): (u64, u64, u64), keeps: bool) -> Result<ksys::Call, Status> {
    let mut own = ksys::Spaces::one(&w.us.shared.procs, 1);
    let UserState { shared, sec, .. } = &mut w.us;
    let ksys::Shared { reg, procs, .. } = &**shared;
    let objs = &mut kcore::ipc::Kobjs::new(reg, sec);
    let p = procs.get(&1).ok_or(Status::BadState)?;
    let mut handles = ksys::Handles::new(&p.handles);
    let mut call = None;
    ksys::channel_call_resume(
        (objs, &mut handles),
        &mut own.of(1),
        &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
        (7, abi::Handle(ch), id, ptr),
        |_| keeps,
        &mut call,
    )?;
    call.ok_or(Status::BadState)
}

#[test]
fn a_resume_finds_the_parked_call_by_its_id_and_reads_no_request_field() {
    let mut w = world();
    let (client, server) = w.channel();
    let a = call_record(&mut w, client, 8, 9);
    let call = send(&mut w, a, false).unwrap();
    let _ = server_reads(&mut w, server);
    assert_eq!(
        call_reply(&mut w, &call, true),
        Err((Status::Interrupted, Some(call.id), None))
    );
    // (the resume's record names a request of an impossible size: it is not read for anything)
    let _ = call_record(&mut w, client, u32::MAX, 9);
    w.poke(MEM + 20, &u32::MAX.to_le_bytes());
    // an id the thread does not keep is BAD_STATE, and the call stays parked
    assert_eq!(
        resume(&mut w, (client, call.id, MEM), false).err(),
        Some(Status::BadState)
    );
    assert_eq!(
        resume(&mut w, (client, call.id + 1000, MEM), true).err(),
        Some(Status::BadState),
        "an id the end has no parked call for"
    );
    let again = resume(&mut w, (client, call.id, MEM), true).unwrap();
    assert_eq!((again.id, again.end), (call.id, call.end));
    // the resumed call takes its reply
    server_replies(&mut w, server, call.id, &[9u8; 4]).unwrap();
    assert_eq!(call_reply(&mut w, &again, false), Ok((Some(4), Some(0))));
}

#[test]
fn a_resume_on_a_socket_with_read_and_write_is_wrong_type() {
    let mut w = world();
    let (client, _server) = w.channel();
    let p = w.us.shared.procs.get(&1).unwrap();
    let (s, _t) = ipc::socket_create_in(
        &mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
        p.handles.held_mut(),
        &mut W::q(&mut w.jobs),
    )
    .unwrap();
    let _ = call_record(&mut w, client, 8, 9);
    assert_eq!(
        resume(&mut w, (s.0, 1, MEM), true).err(),
        Some(Status::WrongType)
    );
}

#[test]
fn a_withdrawn_call_holds_no_slots_to_release() {
    let mut w = world();
    let (client, _server) = w.channel();
    let a = call_record(&mut w, client, 8, 9);
    let mut call = send(&mut w, a, false).unwrap();
    let ev = {
        let p = w.us.shared.procs.get(&1).unwrap();
        ipc::event_create(
            &mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
            p.handles.held_mut(),
        )
        .unwrap()
    };
    // (a call that carried a handle, made by hand: the slot is held for it)
    call.held = Some(
        kcore::fbox::FBox::try_new(ksys::HeldSlots(vec![ev])).unwrap_or_else(|_| panic!("no room")),
    );
    assert_eq!(call.held(), &[ev]);
    call.withdrawn.set(true);
    assert!(
        call.held().is_empty(),
        "a withdrawn call's slots are the table's again: a late release must not free them (a second call may hold the same slot)"
    );
}

/// IPK5: a call over by its deadline (or a kill) takes its request back when the server has not read it, with a1 = 1; one the server read says a1 = 0; a reply
/// that is there is taken.
#[test]
fn a_call_that_ends_takes_its_unread_request_back_and_says_so() {
    let mut w = world();
    let (client, server) = w.channel();
    let a = call_record(&mut w, client, 8, 9);
    let call = send(&mut w, a, false).unwrap();
    assert_eq!(
        call_reply_ends(&mut w, &call, false, true),
        Err((Status::TimedOut, Some(1), None)),
        "unread: taken back"
    );
    assert!(call.withdrawn.get());
    let a = call_record(&mut w, client, 8, 9);
    let call = send(&mut w, a, false).unwrap();
    let req = server_reads(&mut w, server);
    assert_eq!(req.lent.map(|t| t.id), Some(call.id));
    assert_eq!(
        call_reply_ends(&mut w, &call, false, true),
        Err((Status::TimedOut, Some(0), None)),
        "read: not taken back"
    );
    assert!(!call.withdrawn.get() && !call.kept.get());
    // a reply that is staged wins over the deadline
    let a = call_record(&mut w, client, 8, 9);
    let call = send(&mut w, a, false).unwrap();
    let req = server_reads(&mut w, server);
    assert_eq!(req.lent.map(|t| t.id), Some(call.id));
    server_replies(&mut w, server, call.id, b"ok").unwrap();
    assert!(call_reply_ends(&mut w, &call, false, true).is_ok());
}

// ---- WN6: a reply found on a section with no room for its notes ----

/// `n` new events of process 1, and their object ids.
fn events(w: &mut W, n: usize) -> (Vec<abi::Handle>, Vec<kcore::object::ObjId>) {
    let hs: Vec<abi::Handle> = (0..n).map(|_| abi::Handle(w.event())).collect();
    let p = w.us.shared.procs.get(&1).unwrap();
    let ids = hs
        .iter()
        .map(|&h| {
            kcore::hview::Lookup::get(p.handles.held_mut(), h)
                .unwrap()
                .obj
        })
        .collect();
    (hs, ids)
}

/// A call sent and read, then answered with `n` events: the client's end, the server's, the call and the events' object ids.
fn answered_call(
    w: &mut W,
    n: usize,
    w_next: u64,
) -> ((u64, u64), ksys::Call, Vec<kcore::object::ObjId>) {
    let (client, server) = w.channel();
    let a = call_record(w, client, 8, 1_000);
    let call = send_as(w, a, false, w_next).unwrap();
    let _ = server_reads(w, server);
    let ids = reply_with_events(w, server, call.id, n);
    ((client, server), call, ids)
}

fn reply_with_events(w: &mut W, server: u64, id: u64, n: usize) -> Vec<kcore::object::ObjId> {
    let (hs, ids) = events(w, n);
    ipc::channel_reply_in(
        &mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
        w.us.shared.procs.get(&1).unwrap().handles.held_mut(),
        abi::Handle(server),
        id,
        b"yes!",
        &hs,
        &mut w.jobs,
        &mut |_, _| {},
    )
    .unwrap();
    ids
}

/// What the kernel does with a reply take that was refused for room, with its one refit refused too.
fn refit_refused(w: &mut W, call: &ksys::Call, killed: bool) -> Option<ksys::Reply> {
    assert!(w.us.sec.answer().take_refused());
    w.us.sec.answer().clear_refused();
    let objs = &mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec);
    ksys::channel_call_unroomed(objs, call, killed)
}

/// The section's room is made again, as a refit does.
fn refit(w: &mut W) {
    w.us.sec.fit_call(w.us.shared.reg.shared()).unwrap();
}

/// The call's end, as the kernel's (`call_end_free`, a fifth keep's abandon).
fn end_call(w: &mut W, call: &ksys::Call) {
    let objs = &mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec);
    let mut mem = kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs);
    ksys::channel_call_end(objs, &mut mem, call);
}

fn pay_all(w: &mut W) {
    let mut objs = kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec);
    while !objs.release_step(kcore::object::RELEASE_UNITS) {}
}

#[test]
fn a_call_whose_wake_is_refused_is_kept_and_resumes() {
    let mut w = world();
    let ((client, server), call, ids) = answered_call(&mut w, 2, 1);
    // the caller slept, so its section gave its room back, and the reply is found with none
    w.us.sec.idle();
    assert_eq!(
        call_reply(&mut w, &call, false),
        Err((Status::NoMemory, None, None))
    );
    assert!(!call.kept.get(), "one refit comes first");
    assert_eq!(
        refit_refused(&mut w, &call, false),
        Some(Err((Status::NoMemory, None, None)))
    );
    assert!(call.kept.get(), "kept, with its reply");
    refit(&mut w);
    let again = resume(&mut w, (client, call.id, MEM), true).unwrap();
    assert_eq!(
        call_reply(&mut w, &again, false),
        Ok((Some(4), Some(2))),
        "the reply is taken whole"
    );
    assert_eq!(w.peek(MEM + 0x400, 4), b"yes!");
    for id in ids {
        assert_eq!(
            w.us.shared.reg.refs(id),
            Some(1),
            "one reference: the caller's handle"
        );
    }
    let second = ipc::channel_read_in(
        &mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
        w.us.shared.procs.get(&1).unwrap().handles.held_mut(),
        abi::Handle(server),
        4096,
        8,
        &mut w.jobs,
    );
    assert!(second.is_err(), "the server saw one request");
}

#[test]
fn a_reply_with_no_handle_needs_no_room() {
    let mut w = world();
    let (_, call, _) = answered_call(&mut w, 0, 1);
    w.us.sec.idle();
    assert_eq!(call_reply(&mut w, &call, false), Ok((Some(4), Some(0))));
    assert!(!w.us.sec.answer().take_refused());
}

#[test]
fn a_threads_own_section_takes_no_reply_with_a_handle() {
    let mut w = world();
    let (_, call, _) = answered_call(&mut w, 1, 1);
    let mut own = kcore::observe::Section::new_own().unwrap();
    std::mem::swap(&mut w.us.sec, &mut *own);
    assert_eq!(
        call_reply(&mut w, &call, false),
        Err((Status::NoMemory, None, None))
    );
    assert!(w.us.sec.answer().take_refused() && !call.kept.get());
}

/// WN8: a reply with no handle leaves no note, so the own section takes it as it is (a resumed call with the heap refusing).
#[test]
fn a_threads_own_section_takes_a_reply_with_no_handle() {
    let mut w = world();
    let (_, call, _) = answered_call(&mut w, 0, 1);
    let mut own = kcore::observe::Section::new_own().unwrap();
    std::mem::swap(&mut w.us.sec, &mut *own);
    assert_eq!(call_reply(&mut w, &call, false), Ok((Some(4), Some(0))));
    assert!(!w.us.sec.answer().take_refused());
}

/// A reply another read holds cannot be kept: the caller waits for that read again. A killed caller's call ends and waits for nothing.
#[test]
fn an_unroomed_reply_that_a_read_holds_is_waited_for_again() {
    let mut w = world();
    let ((client, _), call, _) = answered_call(&mut w, 2, 1);
    w.us.sec.idle();
    let _ = call_reply(&mut w, &call, false);
    let held = {
        let mut sec = kcore::observe::Section::new();
        let p = w.us.shared.procs.get(&1).unwrap();
        ipc::channel_take(
            &mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut sec),
            p.handles.held_mut(),
            abi::Handle(client),
            Some(call.id),
            64,
            4,
        )
        .unwrap()
    };
    assert_eq!(refit_refused(&mut w, &call, false), None);
    assert!(!call.kept.get());
    let objs = &mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec);
    assert_eq!(
        ksys::channel_call_unroomed(objs, &call, true),
        Some(Err((Status::NoMemory, None, None))),
        "killed"
    );
    assert!(!call.kept.get());
    ipc::channel_abort(
        &mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
        held,
    );
}

/// A fifth kept call ends the oldest, whose reply was never read: every reference of its handles is given up, on a section with no room for a note.
#[test]
fn a_fifth_keep_after_a_refused_refit_gives_up_every_reference_of_the_oldest() {
    let mut w = world();
    let mut set = kcore::parkedset::ParkedSet::new();
    let mut calls = Vec::new();
    for i in 0..5u64 {
        let (_, call, ids) = answered_call(&mut w, if i == 0 { 8 } else { 1 }, i + 1);
        let objs = &mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec);
        assert!(ksys::channel_call_park(objs, &call));
        calls.push((call, ids));
    }
    // (a section with room for four notes, none of which may grow: the thread's own, as `call_cold` has)
    let mut own = kcore::observe::Section::new_own().unwrap();
    std::mem::swap(&mut w.us.sec, &mut *own);
    let mut oldest = None;
    for (i, (call, _)) in calls.iter().enumerate() {
        oldest = oldest.or(set.push(kcore::parkedset::ParkedRef {
            end: call.end,
            id: call.id,
        }));
        assert_eq!(oldest.is_some(), i == 4);
    }
    let oldest = oldest.unwrap();
    assert_eq!(oldest.id, calls[0].0.id);
    end_call(&mut w, &calls[0].0);
    assert_eq!(w.us.sec.gone_short(), 0);
    pay_all(&mut w);
    for &id in &calls[0].1 {
        assert_eq!(w.us.shared.reg.refs(id), None, "given up and destroyed");
    }
}

// ---- WN4: `port_wait_many` delivers in rounds of eight records ----

/// A port of process 1 (with room in the ledger), `n` user packets queued on it with keys `0..n`.
fn port_with_packets(w: &mut W, n: u64) -> abi::Handle {
    let p = w.us.shared.procs.get(&1).unwrap();
    let port = ipc::port_create_in(
        &mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
        p.handles.held_mut(),
        &mut W::q(&mut w.jobs),
    )
    .unwrap();
    for key in 0..n {
        let p = w.us.shared.procs.get(&1).unwrap();
        ipc::port_queue_in(
            &mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
            &p.handles,
            port,
            key,
            [key as u8; 32],
            &mut w.jobs,
        )
        .unwrap();
    }
    port
}

fn poll_port(w: &mut W, port: abi::Handle, cap: usize, rec: usize) -> Result<usize, Status> {
    let mut own = ksys::Spaces::one(&w.us.shared.procs, 1);
    port_poll_many(
        &mut w.us,
        &mut own.of(1),
        &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
        1,
        port,
        MEM,
        cap,
        rec,
    )
}

fn key_at(w: &mut W, i: usize, rec: usize) -> u64 {
    u64::from_le_bytes(w.peek(MEM + (i * rec) as u64, 8).try_into().unwrap())
}

#[test]
fn a_poll_of_twenty_packets_delivers_them_in_order() {
    for cap in [20usize, 64, 1] {
        let mut w = world();
        let port = port_with_packets(&mut w, 20);
        let mut next = 0u64;
        while next < 20 {
            let n = poll_port(&mut w, port, cap, 48).unwrap();
            assert_eq!(n, cap.min(20), "cap {cap}");
            for i in 0..n {
                assert_eq!(key_at(&mut w, i, 48), next, "cap {cap}");
                next += 1;
            }
        }
        assert_eq!(poll_port(&mut w, port, cap, 48), Ok(0), "all taken");
    }
}

/// A level binding stays ready and goes behind the others when it is reported: the rounds of one call still report each at most once.
#[test]
fn a_poll_reports_each_level_binding_once_across_rounds() {
    let mut w = world();
    let port = port_with_packets(&mut w, 0);
    for key in 0..10u64 {
        let e = w.event();
        let p = w.us.shared.procs.get(&1).unwrap();
        ipc::port_bind_in(
            &mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
            &p.handles,
            port,
            abi::Handle(e),
            1 << 24,
            key,
            &mut w.jobs,
        )
        .unwrap();
        ipc::object_signal(
            &mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
            &w.us.shared.procs[&1].handles,
            abi::Handle(e),
            0,
            1 << 24,
        )
        .unwrap();
    }
    for _ in 0..2 {
        assert_eq!(poll_port(&mut w, port, 64, 48), Ok(10));
        for i in 0..10 {
            assert_eq!(key_at(&mut w, i, 48), i as u64);
        }
    }
}

/// The caller's space, which is `after` once the first use of it (the check of the whole buffer) has ended: what a sibling's unmap between the check
/// and a later round's copy leaves.
struct Unmapping<'a> {
    before: &'a mut AddressSpace,
    after: &'a mut AddressSpace,
    checked: bool,
}

impl kcore::usercopy::SpaceAt for Unmapping<'_> {
    fn space(&mut self) -> &mut AddressSpace {
        if self.checked {
            self.after
        } else {
            self.before
        }
    }
    fn let_go(&mut self) {
        self.checked = true;
    }
}

#[test]
fn a_copy_that_fails_in_the_third_round_answers_sixteen_and_leaves_the_rest() {
    let mut w = world();
    let port = port_with_packets(&mut w, 20);
    // the same buffer with its first page only
    let kernel = PageTable::new(&mut w.mm).unwrap();
    let mut short = AddressSpace::new(PageTable::new_with_kernel_half(&mut w.mm, &kernel).unwrap());
    let vr = w.vmos.vr(w.vmo);
    short
        .map_region(&mut w.vmos, MEM, 1, vr, 0, Perms::RW.user())
        .unwrap();
    let mut mem = kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs);
    kcore::usercopy::verify_writable_in(&mut short, &mut mem, MEM, 4096).unwrap();
    // (records of 256 bytes: a round is 2 KiB, so the third begins on the second page)
    let shared = w.us.shared.clone();
    let got = {
        let ksys::Shared { reg, procs, .. } = &*shared;
        let objs = &mut kcore::ipc::Kobjs::new(reg, &mut w.us.sec);
        let p = procs.get(&1).unwrap();
        let mut space = Unmapping {
            before: p.aspace.held_mut(),
            after: &mut short,
            checked: false,
        };
        ksys::port_poll_many(objs, &p.handles, &mut space, &mut mem, port, MEM, 20, 256)
    };
    drop(mem);
    assert_eq!(got, Ok(16), "two rounds delivered, the third's copy failed");
    for i in 0..16 {
        assert_eq!(key_at(&mut w, i, 256), i as u64);
    }
    // the four left are still queued, in order
    assert_eq!(poll_port(&mut w, port, 20, 48), Ok(4));
    for i in 0..4 {
        assert_eq!(key_at(&mut w, i, 48), 16 + i as u64);
    }
}

#[test]
fn a_record_size_above_48_is_zero_filled() {
    for rec in [49usize, 64, 100, 113, 1024] {
        let mut w = world();
        let port = port_with_packets(&mut w, 10);
        let len = 10 * rec;
        assert!(len + 8 <= 4 * 4096);
        w.poke(MEM, &vec![0xee; len + 8]);
        assert_eq!(poll_port(&mut w, port, 10, rec), Ok(10), "record {rec}");
        let got = w.peek(MEM, len + 8);
        for (i, r) in got[..len].chunks(rec).enumerate() {
            assert_eq!(u64::from_le_bytes(r[..8].try_into().unwrap()), i as u64);
            assert_eq!(&r[16..48], &[i as u8; 32]);
            assert!(r[48..].iter().all(|&b| b == 0), "record {i} of {rec}");
        }
        assert_eq!(&got[len..], &[0xee; 8], "nothing past the records");
    }
}
