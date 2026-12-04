//! The blocking calls without the blocking (TS3d): what a wait checks before it sleeps, the test that ends the sleep, and how it reports on waking.
use abi::rights::Rights;
use abi::status::Status;
use abi::user::{BASE, TOP};
use kcore::aspace::{AddressSpace, Vmos};
use kcore::frame::FrameDb;
use kcore::handle::HandleTable;
use kcore::ipc::{self, Quota};
use kcore::job::JobId;
use kcore::pagetable::{PageTable, Perms};
use kcore::Mm;
use ksys::{ProcState, Process, UserState};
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
}

/// `futex_wake` as the kernel runs it, collecting the ids it would wake.
fn wake(w: &W, pid: u64, a: [u64; 6]) -> Result<Vec<u64>, Status> {
    let mut ids = Vec::new();
    ksys::futex_wake(&w.futexes, pid, a, |t| ids.extend_from_slice(t))?;
    Ok(ids)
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
    let v = vmos.create(&mut jobs, 4);
    aspace
        .map_region(&mut vmos, MEM, 4, v, 0, Perms::RW.user())
        .unwrap();
    let p = Process {
        live_tids: Default::default(),
        aspace: std::sync::Arc::new(klock::aslock::AsCell::new(1, aspace)),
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
        job: JobId::ROOT,
        stacks: Default::default(),
        stack_hint: 0,
        libsys: Default::default(),
        clock: 0,
    };
    let mut us = UserState::new();
    ksys::put_process(&mut us.procs, 1, p);
    W {
        us,
        vmos,
        jobs,
        mm,
        futexes: kcore::futex::FutexTable::new(kcore::futex::LocalBuckets::new()),
    }
}

impl W {
    fn q(jobs: &mut kcore::job::Jobs) -> Quota<'_> {
        Quota::new(jobs, kcore::job::Payer::unpoliced(JobId::ROOT))
    }
    fn event(&mut self) -> u64 {
        let p = self.us.procs.get_mut(&1).unwrap();

        ipc::event_create_in(
            &mut self.us.objs,
            &mut p.handles,
            &mut Self::q(&mut self.jobs),
        )
        .unwrap()
        .0
    }
    fn channel(&mut self) -> (u64, u64) {
        let p = self.us.procs.get_mut(&1).unwrap();
        let (a, b) = ipc::channel_create_in(
            &mut self.us.objs,
            &mut p.handles,
            &mut Self::q(&mut self.jobs),
        )
        .unwrap();
        (a.0, b.0)
    }
    fn poke(&mut self, at: u64, d: &[u8]) {
        let p = self.us.procs.get_mut(&1).unwrap();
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
        let p = self.us.procs.get_mut(&1).unwrap();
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

#[test]
fn object_wait_checks_in_order_and_reports_by_what_was_seen() {
    let mut w = world();
    let e = w.event();
    let ok = ksys::object_wait_check(&w.us, 1, [e, 1 << 24, 5, 0, 0, 0]).unwrap();
    assert_eq!((ok.mask, ok.deadline), (1 << 24, 5));
    assert_eq!(
        ksys::object_wait_check(&w.us, 1, [1 << 32, 1 << 24, 5, 0, 0, 0]),
        Err(Status::BadHandle)
    );
    assert_eq!(
        ksys::object_wait_check(&w.us, 1, [0x999, 1 << 24, 5, 0, 0, 0]),
        Err(Status::BadHandle)
    );
    let no_wait =
        w.us.procs
            .get_mut(&1)
            .unwrap()
            .handles
            .duplicate(&mut w.us.objs, abi::Handle(e), Rights::SIGNAL)
            .unwrap();
    assert_eq!(
        ksys::object_wait_check(&w.us, 1, [no_wait.0, 1 << 24, 5, 0, 0, 0]),
        Err(Status::AccessDenied)
    );
    for mask in [0u64, 1 << 32, 1 << 14] {
        assert_eq!(
            ksys::object_wait_check(&w.us, 1, [e, mask, 5, 0, 0, 0]),
            Err(Status::InvalidArgs),
            "mask {mask:#x}"
        );
    }
    assert!(
        ksys::object_wait_check(&w.us, 1, [e, 0x7000_0000, 5, 0, 0, 0]).is_ok(),
        "the user signals are waitable"
    );
    // the report: signals seen win; a pending interrupt is taken only when a wait was made (deadline != 0); else TIMED_OUT with what was seen
    let w1 = ksys::ObjectWait {
        handle: abi::Handle(1),
        mask: 1 << 24,
        deadline: 5,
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
    let p = w.us.procs.get_mut(&1).unwrap();
    let port = ipc::port_create_in(&mut w.us.objs, &mut p.handles, &mut W::q(&mut w.jobs)).unwrap();
    let e = w.event();
    let p = w.us.procs.get(&1).unwrap();
    ipc::port_bind_in(
        &mut w.us.objs,
        &p.handles,
        port,
        abi::Handle(e),
        1 << 24,
        77,
        &mut w.jobs,
    )
    .unwrap();
    let poll = |w: &mut W, h: abi::Handle| {
        ksys::port_poll_many(
            &mut w.us,
            &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
            1,
            h,
            MEM,
            1,
            48,
        )
    };
    assert_eq!(poll(&mut w, port), Ok(0));
    ipc::event_signal(
        &mut w.us.objs,
        &w.us.procs[&1].handles,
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
    let p = w.us.procs.get_mut(&1).unwrap();
    let port = ipc::port_create_in(&mut w.us.objs, &mut p.handles, &mut W::q(&mut w.jobs)).unwrap();
    let e = w.event();
    let post = |w: &mut W, key: u64, tag: u8| {
        let p = w.us.procs.get(&1).unwrap();
        ipc::port_queue_in(
            &mut w.us.objs,
            &p.handles,
            port,
            key,
            [tag; 32],
            &mut w.jobs,
        )
        .unwrap();
    };
    let poll = |w: &mut W, cap: usize, rec: usize| {
        ksys::port_poll_many(
            &mut w.us,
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
    let p = w.us.procs.get(&1).unwrap();
    ipc::port_bind_in(
        &mut w.us.objs,
        &p.handles,
        port,
        abi::Handle(e),
        1 << 24,
        9,
        &mut w.jobs,
    )
    .unwrap();
    ipc::event_signal(
        &mut w.us.objs,
        &w.us.procs[&1].handles,
        abi::Handle(e),
        0,
        1 << 24,
    )
    .unwrap();
    ipc::sync_ports(&mut w.us.objs); // (the kernel's commit at the end of the signal's critical section)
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

#[test]
fn futex_wait_compares_polls_and_enqueues() {
    let mut w = world();
    w.poke(MEM, &5u32.to_le_bytes());
    let who = 42;
    let check = |w: &mut W, addr: u64, expected: u64, deadline: u64| {
        ksys::futex_wait_check(
            &mut w.us,
            &w.futexes,
            &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
            1,
            who,
            [addr, expected, deadline, 0, 0, 0],
        )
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
        ksys::FutexCheck::Done(Status::ShouldWait),
        "the word changed: do not sleep"
    );
    assert_eq!(
        check(&mut w, MEM, 5, 0).unwrap(),
        ksys::FutexCheck::Done(Status::TimedOut),
        "a poll"
    );
    assert!(
        !w.futexes.contains((1, MEM), who),
        "neither refusal enqueued"
    );
    assert_eq!(check(&mut w, MEM, 5, 9).unwrap(), ksys::FutexCheck::Sleep);
    assert!(w.futexes.contains((1, MEM), who));
    // woken by futex_wake: removed from the table, so the report is a plain success
    let ids = wake(&w, 1, [MEM, 1, 0, 0, 0, 0]).unwrap();
    assert_eq!(ids, vec![who]);
    assert_eq!(
        ksys::futex_wait_report(&w.futexes, (1, MEM), who, || true),
        Ok((None, None))
    );
    // a sleeper whose deadline passed is still in the table: the report removes it
    assert_eq!(check(&mut w, MEM, 5, 9).unwrap(), ksys::FutexCheck::Sleep);
    assert_eq!(
        ksys::futex_wait_report(&w.futexes, (1, MEM), who, || false),
        Err((Status::TimedOut, None, None))
    );
    assert!(!w.futexes.contains((1, MEM), who));
    assert_eq!(check(&mut w, MEM, 5, 9).unwrap(), ksys::FutexCheck::Sleep);
    assert_eq!(
        ksys::futex_wait_report(&w.futexes, (1, MEM), who, || true),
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
        assert_eq!(
            ksys::futex_wait_check(
                &mut w.us,
                &w.futexes,
                &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
                1,
                who,
                [MEM, 5, 9, 0, 0, 0]
            )
            .unwrap(),
            ksys::FutexCheck::Sleep
        );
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

fn send(w: &mut W, a: [u64; 6], interrupted: bool) -> Result<ksys::Call, Status> {
    ksys::channel_call_send(
        &mut w.us,
        &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
        1,
        7,
        a,
        |_, _| interrupted,
    )
}

#[test]
fn a_call_sends_waits_for_its_transaction_id_and_takes_the_reply() {
    let mut w = world();
    let (client, server) = w.channel();
    let a = call_record(&mut w, client, 8, 9);
    let call = send(&mut w, a, false).unwrap();
    assert_eq!((call.txid, call.deadline), (7, 9));
    // the request is on the server's end; nothing is ready for the client yet
    assert!(!ksys::channel_call_ready(&w.us, 1, &call, false));
    assert!(
        ksys::channel_call_ready(&w.us, 1, &call, true),
        "an interrupt ends the sleep"
    );
    w.us.procs.get_mut(&1).unwrap().killed = Some(1);
    assert!(
        ksys::channel_call_ready(&w.us, 1, &call, false),
        "so does a kill"
    );
    w.us.procs.get_mut(&1).unwrap().killed = None;
    assert!(
        ksys::channel_call_ready(&w.us, 9, &call, false),
        "and a process that is gone"
    );
    // an unrelated reply does not end it; the one with the transaction id does
    let ph =
        w.us.procs
            .get(&1)
            .unwrap()
            .handles
            .get(abi::Handle(server))
            .unwrap();
    let _ = ph;
    let mut other = vec![8u8, 0, 0, 0];
    other.extend_from_slice(b"no");
    ipc::channel_write_in(
        &mut w.us.objs,
        &mut w.us.procs.get_mut(&1).unwrap().handles,
        abi::Handle(server),
        &other,
        &[],
        &mut w.jobs,
    )
    .unwrap();
    assert!(!ksys::channel_call_ready(&w.us, 1, &call, false));
    let mut mine = vec![7u8, 0, 0, 0];
    mine.extend_from_slice(b"yes");
    ipc::channel_write_in(
        &mut w.us.objs,
        &mut w.us.procs.get_mut(&1).unwrap().handles,
        abi::Handle(server),
        &mine,
        &[],
        &mut w.jobs,
    )
    .unwrap();
    assert!(ksys::channel_call_ready(&w.us, 1, &call, false));
    let r = ksys::channel_call_reply(
        &mut w.us,
        &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
        1,
        &call,
        |_, _| false,
    );
    assert_eq!(r, Ok((Some(7), Some(0))));
    assert_eq!(w.peek(MEM + 0x400, 7), mine);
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
    assert_eq!(
        send(&mut w, a, false),
        Err(Status::InvalidArgs),
        "a request needs its transaction id"
    );
    let a = call_record(&mut w, client, 8, 9);
    assert_eq!(
        send(&mut w, a, true),
        Err(Status::Interrupted),
        "an interrupt ends it before anything is sent"
    );
    let a = call_record(&mut w, client, 8, 0);
    assert!(send(&mut w, a, true).is_ok(), "a poll is not interrupted");
    let a = call_record(&mut w, 0x999, 8, 9);
    assert_eq!(send(&mut w, a, false), Err(Status::BadHandle));
    let e = w.event();
    let a = call_record(&mut w, e, 8, 9);
    assert_eq!(send(&mut w, a, false), Err(Status::WrongType));
    let ro =
        w.us.procs
            .get_mut(&1)
            .unwrap()
            .handles
            .duplicate(&mut w.us.objs, abi::Handle(client), Rights::READ)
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
        ksys::channel_call_reply(
            &mut w.us,
            &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
            1,
            &call,
            |_, _| false
        ),
        Err((Status::TimedOut, None, None))
    );
    assert_eq!(
        ksys::channel_call_reply(
            &mut w.us,
            &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
            1,
            &call,
            |_, _| true
        ),
        Err((Status::Interrupted, None, None))
    );
    // a reply too big for the buffer: the sizes come back, the message stays
    let mut big = vec![7u8, 0, 0, 0];
    big.extend_from_slice(&[0u8; 100]);
    ipc::channel_write_in(
        &mut w.us.objs,
        &mut w.us.procs.get_mut(&1).unwrap().handles,
        abi::Handle(server),
        &big,
        &[],
        &mut w.jobs,
    )
    .unwrap();
    assert_eq!(
        ksys::channel_call_reply(
            &mut w.us,
            &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
            1,
            &call,
            |_, _| false
        ),
        Err((Status::BufferTooSmall, Some(104), Some(0)))
    );
    // a bad reply buffer loses nothing: the checks come before the message is taken
    let mut c2 = ksys::Call {
        rd_bytes: 0x10,
        ..call
    };
    c2.rd_max_bytes = 200;
    assert_eq!(
        ksys::channel_call_reply(
            &mut w.us,
            &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
            1,
            &c2,
            |_, _| false
        ),
        Err((Status::InvalidArgs, None, None))
    );
    c2.rd_bytes = MEM + 0x400;
    assert_eq!(
        ksys::channel_call_reply(
            &mut w.us,
            &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
            1,
            &c2,
            |_, _| false
        ),
        Ok((Some(104), Some(0))),
        "the message was still there"
    );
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
    let call = ksys::channel_call_send_staged(
        &mut w.us,
        &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
        1,
        7,
        a,
        Some(staged),
        |_, _| false,
    )
    .expect("the staged bytes are used, not the pointer");
    assert_eq!(call.txid, 7);
    // a reply of 2 KiB is left for the caller to copy out; the destination was checked and the message taken. (the call's own record is read again for the
    // reply, from the `Call` it made: its reply buffer is 64 bytes, so a bigger `Call` is made by hand)
    let big = ksys::Call {
        rd_max_bytes: 4096,
        rd_bytes: MEM + 0x1000,
        ..call
    };
    let mut reply = vec![7u8, 0, 0, 0];
    reply.extend((0..2044u32).map(|i| (i % 241) as u8));
    ipc::channel_write_in(
        &mut w.us.objs,
        &mut w.us.procs.get_mut(&1).unwrap().handles,
        abi::Handle(server),
        &reply,
        &[],
        &mut w.jobs,
    )
    .unwrap();
    let mut deferred = None;
    let r = ksys::channel_call_reply_deferred(
        &mut w.us,
        &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
        1,
        &big,
        &mut deferred,
        true,
        |_, _| false,
    );
    assert_eq!(r, Ok((Some(2048), Some(0))));
    let d = deferred.expect("a big reply is left for the caller");
    assert_eq!((d.bytes_at, &d.data), (MEM + 0x1000, &reply));
    assert_eq!(
        w.peek(MEM + 0x1000, 4),
        vec![0; 4],
        "nothing was copied in the call"
    );
    // (OD161) nothing was taken either: the reply is queued until the caller has copied it out and committed
    let still = |w: &W| {
        let p = w.us.procs.get(&1).unwrap();
        ipc::channel_peek(
            &w.us.objs,
            &p.handles,
            abi::Handle(client),
            Some(7),
            4096,
            4,
        )
    };
    assert_eq!(still(&w), Ok((2048, 0)));
    {
        let ksys::UserState { objs, procs, .. } = &mut w.us;
        let p = procs.get_mut(&1).unwrap();
        ksys::deferred_copy(
            p.aspace.held_mut(),
            &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
            &d,
            0,
            d.data.len(),
        )
        .unwrap();
        assert_eq!(still_queued(objs, &p.handles, client), Ok((2048, 0)));
        let p = &mut **p;
        let done = ksys::deferred_commit(
            objs,
            &mut p.handles,
            p.aspace.held_mut(),
            &mut kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs),
            &d,
        );
        assert!(matches!(
            done,
            ksys::Committed::Done(Ok((Some(2048), Some(0))))
        ));
    }
    assert_eq!(w.peek(MEM + 0x1000, 2048), reply);
    assert_eq!(
        still(&w),
        Err(ipc::ReadError::Status(Status::ShouldWait)),
        "the commit took it"
    );
}

fn still_queued(
    objs: &ipc::Kobjs,
    handles: &kcore::handle::HandleTable,
    client: u64,
) -> Result<(usize, usize), ipc::ReadError> {
    ipc::channel_peek(objs, handles, abi::Handle(client), Some(7), 4096, 4)
}
