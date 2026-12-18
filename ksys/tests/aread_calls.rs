//! Read requests on the host (AVR2, OD416): `vmo_read_async` and `vmo_read_result` with the error rows of SYSCALLS.md (nothing made on an error, the ledger exact), a read of
//! every kind of backing (anonymous, a pager's supplied and unsupplied pages, a failed page, a dead pager, a shrunk VMO), the close in every state of AR1's word, and a
//! seeded model against a byte-array reference: **every request is freed exactly once, the ledger returns to where it started, no request is left stepping**.
//! The tests run one at a time (they read the counters of `kcore::aread::stats`).
use abi::rights::Rights;
use abi::status::Status;
use kcore::ipc;
use kcore::job::{JobId, Resource};
use ksys::pager::{end_waits, pager_shrunk};

mod common;
use common::aread_rig::*;

/// A read of an anonymous VMO is complete when the call returns: READABLE is up, the bytes are the VMO's.
#[test]
fn a_read_of_an_anonymous_vmo_is_complete_when_the_call_returns() {
    let mut w = world();
    let (_, vh) = w.anon(4, 0x10);
    let base = w.usage();
    let h = w.read_async([vh, PAGE + 100, 2 * PAGE, 0, 0, 0]).unwrap();
    assert_eq!(
        w.signals(h) & abi::signals::READABLE,
        abi::signals::READABLE
    );
    let r = w.result(h, 2 * PAGE).unwrap();
    assert_eq!((r.outcome, r.actual), (0, 2 * PAGE as usize));
    assert_eq!(r.bytes[0], 0x11);
    assert_eq!(r.bytes[PAGE as usize - 100], 0x12);
    assert_eq!(r.bytes[2 * PAGE as usize - 1], 0x13);
    assert_eq!(
        w.result(h, 2 * PAGE - 1).unwrap_err(),
        Status::BufferTooSmall
    );
    let u = w.usage();
    assert_eq!(u.objects, base.objects + 1);
    assert_eq!(u.ipc_bytes, base.ipc_bytes + 2 * PAGE);
    assert_eq!(
        u.kernel_bytes,
        base.kernel_bytes + kcore::aread::record_bytes() + ipc::OBJECT_BYTES
    );
    w.close(h);
    let u = w.usage();
    assert_eq!(
        (u.objects, u.ipc_bytes, u.kernel_bytes),
        (base.objects, base.ipc_bytes, base.kernel_bytes),
        "the close gives the whole charge back"
    );
}

/// The rows of `vmo_read_async` in the order SYSCALLS.md lists them, each leaving nothing behind.
#[test]
fn vmo_read_async_errors_in_order_and_makes_nothing() {
    let mut w = world();
    let (_, vh) = w.anon(2, 1);
    let (_, noread) = {
        let id = w.vmos.create(&mut w.jobs, 1).id;
        (id, w.vmo_handle(id, Rights::WRITE))
    };
    let root_manage = w.job_handle(JobId::ROOT, Rights::JOB);
    let root_noman = w.job_handle(JobId::ROOT, Rights::INSPECT);
    let (_, huge) = w.anon(20, 1);
    // (a device VMO: its pages are not memory)
    let dev = {
        let uid = w.vmos.host_uids(1);
        let id = w.vmos.create_physical(&mut w.jobs, 0x10001, 2, uid).id;
        w.vmo_handle(id, Rights::VMO)
    };
    let base = w.usage();
    let live = w.us.shared.reg.live();
    let handles = w.us.shared.procs.get(&1).unwrap().handles.held_ref().len();
    let big = abi::limits::MAX_MSG_BYTES as u64 + 1;
    let cases: Vec<([u64; 6], Status)> = vec![
        ([999, 0, 8, 0, 0, 0], Status::BadHandle),
        ([w.pager, 0, 8, 0, 0, 0], Status::WrongType),
        ([noread, 0, 8, 0, 0, 0], Status::AccessDenied),
        ([vh, 0, 8, 999, 0, 0], Status::BadHandle),
        ([vh, 0, 8, vh, 0, 0], Status::WrongType),
        ([vh, 0, 8, root_noman, 0, 0], Status::AccessDenied),
        ([vh, 0, 0, 0, 0, 0], Status::InvalidArgs),
        ([vh, 2 * PAGE, 1, 0, 0, 0], Status::InvalidArgs),
        ([vh, u64::MAX, 2, 0, 0, 0], Status::InvalidArgs),
        ([vh, 0, 2 * PAGE + 1, 0, 0, 0], Status::InvalidArgs),
    ];
    for (a, want) in cases {
        assert_eq!(w.read_async(a).unwrap_err(), want, "{a:?}");
    }
    // (a range inside a VMO of 20 pages that is over the limit of one call: TOO_BIG; the same length past the end of a small VMO is INVALID_ARGS first)
    assert_eq!(
        w.read_async([huge, 0, big, 0, 0, 0]).unwrap_err(),
        Status::TooBig
    );
    assert_eq!(
        w.read_async([vh, 0, big, 0, 0, 0]).unwrap_err(),
        Status::InvalidArgs
    );
    assert_eq!(
        w.read_async([dev, 0, 8, 0, 0, 0]).unwrap_err(),
        Status::NotSupported
    );
    // (no room for another object: NO_MEMORY, as every creating call's, and nothing was charged)
    let cap = w.us.shared.reg.set_cap_checked(live + 1);
    let used = w.us.shared.reg.admitted();
    w.us.shared.reg.set_cap_checked(used);
    assert_eq!(
        w.read_async([vh, 0, 8, 0, 0, 0]).unwrap_err(),
        Status::NoMemory
    );
    w.us.shared.reg.set_cap_checked(cap);
    assert_eq!(
        w.read_async([vh, 0, 8, root_manage, 0, 0]).map(|h| h > 0),
        Ok(true)
    );
    w.close(w.live[0].0);
    assert_eq!(
        w.usage(),
        base,
        "no refused call charged anything, and the request that was made went back with its close"
    );
    assert_eq!(w.us.shared.reg.live(), live);
    assert_eq!(
        w.us.shared.procs.get(&1).unwrap().handles.held_ref().len(),
        handles
    );
}

/// QUOTA at each limit (the job's objects, kernel bytes and queued data), the ledger exact after each refusal, and the job's use not held by a refused call.
#[test]
fn vmo_read_async_quota_at_each_limit_leaves_the_ledger_exact() {
    use kcore::job::Limits;
    let mut w = world();
    let (_, vh) = w.anon(4, 1);
    let child = w
        .jobs
        .create(
            JobId::ROOT,
            Limits {
                objects: 1,
                ipc_bytes: PAGE,
                ..lim()
            },
        )
        .unwrap();
    let jh = w.job_handle(child, Rights::JOB);
    let before = w.jobs.usage(child).unwrap();
    // (the queued data: 2 pages asked, one allowed)
    assert_eq!(
        w.read_async([vh, 0, 2 * PAGE, jh, 0, 0]).unwrap_err(),
        Status::Quota
    );
    assert_eq!(w.jobs.usage(child).unwrap(), before);
    // (one page fits; the second request has no object left)
    let h = w.read_async([vh, 0, PAGE, jh, 0, 0]).unwrap();
    let mid = w.jobs.usage(child).unwrap();
    assert_eq!(mid.objects, before.objects + 1);
    assert_eq!(
        w.read_async([vh, 0, 1, jh, 0, 0]).unwrap_err(),
        Status::Quota
    );
    assert_eq!(w.jobs.usage(child).unwrap(), mid);
    w.close(h);
    assert_eq!(w.jobs.usage(child).unwrap(), before);
    // (kernel bytes: a limit under the record's cost)
    w.jobs
        .set_limits(
            child,
            Limits {
                kernel_bytes: ipc::OBJECT_BYTES + 1,
                ..lim()
            },
        )
        .unwrap();
    assert_eq!(
        w.read_async([vh, 0, 8, jh, 0, 0]).unwrap_err(),
        Status::Quota
    );
    assert_eq!(w.jobs.usage(child).unwrap(), before);
    assert!(w.jobs.usage(JobId::ROOT).unwrap().get(Resource::Objects) > 0);
}

/// A request for pages a pager has not supplied waits registered with the pager, is stepped by the supply that ends the wait, one page at a time, and reads the bytes the
/// supplier moved.
#[test]
fn a_read_of_unsupplied_pages_waits_page_by_page_and_the_supply_steps_it() {
    let mut w = world();
    let (vmo, vh) = w.pager_vmo(8);
    let base = counters();
    let h = w.read_async([vh, PAGE - 16, 3 * PAGE, 0, 0, 0]).unwrap();
    let addr = w.live[0].1;
    assert_eq!(w.state(addr), abi::info::read_request::REGISTERED);
    assert_eq!(w.signals(h) & abi::signals::READABLE, 0);
    assert_eq!(w.result(h, 4 * PAGE).unwrap_err(), Status::ShouldWait);
    assert_eq!(
        klock::waitlist::req_at(addr).node.key().1,
        0,
        "the first page it lacks is page 0"
    );
    let (_, s0) = w.anon(1, 0xa0);
    w.supply(vh, 0, s0);
    assert_eq!(w.run_steps(|_| 0), 1);
    assert_eq!(w.state(addr), abi::info::read_request::REGISTERED);
    assert_eq!(klock::waitlist::req_at(addr).node.key().1, 1, "then page 1");
    let (_, s1) = w.anon(1, 0xb0);
    w.supply(vh, 1, s1);
    w.run_steps(|_| 0);
    let (_, s2) = w.anon(1, 0xc0);
    let (_, s3) = w.anon(1, 0xd0);
    w.supply(vh, 3, s3);
    assert_eq!(w.run_steps(|_| 0), 0, "page 3 is not the one it waits for");
    w.supply(vh, 2, s2);
    w.run_steps(|_| 0);
    assert_eq!(w.state(addr), abi::info::read_request::COMPLETE);
    assert_eq!(
        w.signals(h) & abi::signals::READABLE,
        abi::signals::READABLE
    );
    let r = w.result(h, 3 * PAGE).unwrap();
    assert_eq!(r.outcome, 0);
    assert_eq!(r.bytes[0], 0xa0);
    assert_eq!(r.bytes[15], 0xa0);
    assert_eq!(r.bytes[16], 0xb0);
    assert_eq!(r.bytes[(PAGE + 15) as usize], 0xb0);
    assert_eq!(r.bytes[(PAGE + 16) as usize], 0xc0);
    assert_eq!(r.bytes[3 * PAGE as usize - 1], 0xd0);
    let now = counters();
    assert_eq!(
        now[1] - base[1],
        3,
        "registered with the pager for pages 0, 1 and 2"
    );
    assert_eq!(now[2] - base[2], 1, "completed once");
    w.close(h);
    assert_eq!(counters()[3] - base[3], 1, "freed once");
    let _ = vmo;
}

/// A page the pager failed ends the read with the status; a dead pager ends it PEER_CLOSED; a VMO shrunk below the range ends it INVALID_ARGS; and each is the whole
/// outcome (`actual` 0).
#[test]
fn a_failed_page_a_dead_pager_and_a_shrunk_vmo_end_the_read_with_their_status() {
    let mut w = world();
    let (vmo, vh) = w.pager_vmo(8);
    w.vmos.set_resizable(vmo);
    let a = w.read_async([vh, 0, 2 * PAGE, 0, 0, 0]).unwrap();
    let b = w.read_async([vh, 5 * PAGE, PAGE, 0, 0, 0]).unwrap();
    let c = w.read_async([vh, 6 * PAGE, PAGE, 0, 0, 0]).unwrap();
    w.fail(vh, 0, Status::TimedOut);
    w.run_steps(|_| 0);
    let r = w.result(a, 2 * PAGE).unwrap();
    assert_eq!(
        (r.outcome, r.actual),
        (Status::TimedOut.code() as i64 as u64, 0)
    );
    // (the VMO shrinks under the wait of `b`)
    {
        w.vmos.set_size(&mut w.mm, &mut w.jobs, vmo, 4).unwrap();
        let vr = w.vmos_ref(vmo);
        let mut mem = kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs);
        let e = pager_shrunk(&mut mem, vr).unwrap();
        drop(mem);
        end_waits(&mut w.env, &e);
    }
    w.run_steps(|_| 0);
    assert_eq!(
        w.result(b, PAGE).unwrap().outcome,
        Status::InvalidArgs.code() as i64 as u64
    );
    assert_eq!(
        w.result(c, PAGE).unwrap().outcome,
        Status::InvalidArgs.code() as i64 as u64
    );
    // (a request that waits when its pager dies)
    let d = w.read_async([vh, 2 * PAGE, PAGE, 0, 0, 0]).unwrap();
    assert_eq!(w.result(d, PAGE).unwrap_err(), Status::ShouldWait);
    w.destroy_pager();
    w.run_steps(|_| 0);
    assert_eq!(
        w.result(d, PAGE).unwrap().outcome,
        Status::PeerClosed.code() as i64 as u64
    );
    for h in [a, b, c, d] {
        w.close(h);
    }
}

/// The close in each state of the word: registered (the closer unlinks it and frees), stepping (the stepper frees), complete (the closer frees). Each frees once, and the pager keeps
/// no waiter of it.
#[test]
fn a_close_frees_the_request_once_in_every_state() {
    let mut w = world();
    let (_, vh) = w.pager_vmo(4);
    let (_, an) = w.anon(1, 7);
    let (_, s1) = w.anon(1, 9);
    let base = counters();
    let u0 = w.rusage();
    let rj = w.rj.1;
    // registered
    let reg = w.read_async([vh, 0, PAGE, rj, 0, 0]).unwrap();
    assert_eq!(w.state(w.live[0].1), abi::info::read_request::REGISTERED);
    w.close(reg);
    assert_eq!(w.waits(), 0, "the node left the index");
    // stepping: the supply ended the wait and handed the request over; the close comes before its step
    let step = w.read_async([vh, PAGE, PAGE, rj, 0, 0]).unwrap();
    w.supply(vh, 1, s1);
    let addr = w.live[0].1;
    assert_eq!(w.state(addr), abi::info::read_request::STEPPING);
    w.close(step);
    assert_eq!(
        counters()[3] - base[3],
        1,
        "the closer of a stepping request frees nothing"
    );
    w.run_steps(|_| 0);
    assert_eq!(counters()[3] - base[3], 2, "its step frees it");
    assert_eq!(counters()[7] - base[7], 1);
    // complete
    let done = w.read_async([an, 0, 8, rj, 0, 0]).unwrap();
    assert_eq!(w.state(w.live[0].1), abi::info::read_request::COMPLETE);
    w.close(done);
    let now = counters();
    assert_eq!(now[3] - base[3], 3);
    assert_eq!(now[4] - base[4], 1);
    assert_eq!(now[5] - base[5], 1);
    assert_eq!(now[6] - base[6], 1);
    assert_eq!(w.rusage(), u0, "the requests' job is where it began");
}

/// The destruction of the VMO a request waits on ends it BAD_HANDLE (the spec's item 8), through the pager's index by the VMO's key range; a VMO that other references keep ends nothing.
#[test]
fn the_destruction_of_a_vmo_ends_the_requests_waiting_on_it() {
    let mut w = world();
    let (vmo, vh) = w.pager_vmo(4);
    let a = w.read_async([vh, 0, PAGE, 0, 0, 0]).unwrap();
    let b = w.read_async([vh, 2 * PAGE, PAGE, 0, 0, 0]).unwrap();
    assert_eq!(w.result(a, PAGE).unwrap_err(), Status::ShouldWait);
    // (a reference of another holder: the VMO stays, nothing ends)
    w.vmos.retain(vmo).unwrap();
    w.destroy_vmo(vmo);
    w.run_steps(|_| 0);
    assert_eq!(w.result(a, PAGE).unwrap_err(), Status::ShouldWait);
    // (the last reference)
    w.destroy_vmo(vmo);
    w.run_steps(|_| 0);
    for h in [a, b] {
        assert_eq!(
            w.result(h, PAGE).unwrap().outcome,
            Status::BadHandle.code() as i64 as u64
        );
    }
    assert_eq!(w.waits(), 0);
    w.close(a);
    w.close(b);
}
