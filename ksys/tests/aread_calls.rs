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

fn outcome_is_bad_handle(w: &mut W, h: u64) -> bool {
    w.result(h, PAGE).unwrap().outcome == Status::BadHandle.code() as i64 as u64
}

/// The destruction of the VMO a request waits on ends it BAD_HANDLE (the spec's item 8), through the pager's index by the VMO's key range; a VMO that other references keep ends
/// nothing. The path is the object's destruction: the last reference is the creator's.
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
        assert!(outcome_is_bad_handle(&mut w, h));
    }
    assert_eq!(w.waits(), 0);
    w.close(a);
    w.close(b);
}

/// The last reference of a pager VMO may be a **mapping's**: the creator's went first (the object's close), and the VMO lives on while a region maps it; the unmap (or the
/// process's end) drops the last reference, in `Vmos::release`, far from the object's destruction. The requests waiting for its pages end BAD_HANDLE then, and not before.
#[test]
fn the_last_reference_dropped_by_an_unmap_ends_the_requests_waiting() {
    use kcore::aspace::AddressSpace;
    use kcore::pagetable::{PageTable, Perms};
    const BASE: u64 = 0x10_0000_0000;
    let mut w = world();
    let (vmo, vh) = w.pager_vmo(4);
    let vr = w.vmos_ref(vmo);
    let mut a = AddressSpace::new(PageTable::new(&mut w.mm).unwrap());
    a.set_owner_fresh(9);
    a.map_region(&mut w.vmos, BASE, 4, vr, 0, Perms::RW)
        .unwrap();
    let h = w.read_async([vh, PAGE, PAGE, 0, 0, 0]).unwrap();
    assert_eq!(w.result(h, PAGE).unwrap_err(), Status::ShouldWait);
    // (the object's destruction: the creator's reference goes, the region's stays: nothing ends)
    w.destroy_vmo(vmo);
    w.run_steps(|_| 0);
    assert_eq!(w.result(h, PAGE).unwrap_err(), Status::ShouldWait);
    assert_eq!(w.drain_notices(), 0, "no note while a reference is held");
    // (the unmap drops the last reference)
    a.unmap_range(&mut w.mm, &mut w.vmos, &mut w.jobs, BASE, 4 * PAGE)
        .unwrap();
    assert_eq!(
        w.waits(),
        1,
        "nothing has ended the wait yet: the note is queued"
    );
    assert_eq!(w.drain_notices(), 1, "one note, told once");
    w.run_steps(|_| 0);
    assert!(outcome_is_bad_handle(&mut w, h));
    assert_eq!(w.waits(), 0);
    w.close(h);
}

/// A family's last VMO is released by a **cascade**: a PRIVATE child holds a reference on its pager parent, so the parent goes when the child's close drops the last. A request
/// on the child waits for the page under the **parent's** key (the pager VMO is the root the access went through) and ends BAD_HANDLE when the parent goes.
#[test]
fn a_childs_close_freeing_its_pager_parent_ends_the_requests_waiting() {
    use kcore::aspace::ChildMode;
    let mut w = world();
    let (vmo, _vh) = w.pager_vmo(4);
    w.vmos.reserve_n(2).unwrap();
    let child = w
        .vmos
        .child_prepare(
            &mut w.jobs,
            vmo,
            0,
            4,
            JobId::ROOT,
            ChildMode::Private,
            w.vmos.host_uids(2),
        )
        .unwrap();
    w.vmos
        .child_attach(&mut w.jobs, child.id, vmo, 0, 4, ChildMode::Private);
    let ch = w.vmo_handle(child.id, Rights::VMO);
    let h = w.read_async([ch, PAGE, PAGE, 0, 0, 0]).unwrap();
    assert_eq!(w.result(h, PAGE).unwrap_err(), Status::ShouldWait);
    let parent_key = klock::waitlist::req_at(w.live[0].1).node.key().0.uid;
    assert_eq!(
        parent_key,
        w.vmos_ref(vmo).uid,
        "the request on the child waits under the pager VMO's key"
    );
    // (the pager VMO's creator reference goes: the child still holds it)
    w.destroy_vmo(vmo);
    w.run_steps(|_| 0);
    assert_eq!(w.result(h, PAGE).unwrap_err(), Status::ShouldWait);
    // (the child's last reference goes: its parent's last goes with it)
    w.destroy_vmo(child.id);
    w.run_steps(|_| 0);
    assert!(outcome_is_bad_handle(&mut w, h));
    assert_eq!(w.waits(), 0);
    w.close(h);
}

/// A private child that goes while its pager parent lives ends no wait: the request waits under the parent's key, and the index finds waiters by key range, never by the VMO
/// that reads (no act looks at another page's waiter). The request ends BAD_HANDLE at the page's event, when its step finds the child gone; it is cancelled by its owner's close at any time.
#[test]
fn a_child_going_alone_ends_its_request_at_the_pages_event() {
    use kcore::aspace::ChildMode;
    let mut w = world();
    let (vmo, vh) = w.pager_vmo(4);
    let src = w.anon(1, 0x33).1;
    w.vmos.reserve_n(2).unwrap();
    let child = w
        .vmos
        .child_prepare(
            &mut w.jobs,
            vmo,
            0,
            4,
            JobId::ROOT,
            ChildMode::Private,
            w.vmos.host_uids(2),
        )
        .unwrap();
    w.vmos
        .child_attach(&mut w.jobs, child.id, vmo, 0, 4, ChildMode::Private);
    let ch = w.vmo_handle(child.id, Rights::VMO);
    let h = w.read_async([ch, 0, PAGE, 0, 0, 0]).unwrap();
    w.destroy_vmo(child.id);
    assert_eq!(w.drain_notices(), 0, "the pager VMO still lives: no note");
    assert_eq!(w.result(h, PAGE).unwrap_err(), Status::ShouldWait);
    w.supply(vh, 0, src);
    w.run_steps(|_| 0);
    assert!(outcome_is_bad_handle(&mut w, h));
    w.close(h);
}

/// The buffer is charged as the allocator holds it (its class, or the run of frames: ticket item 7), and the record likewise; the close gives exactly that back. A job whose queued-data
/// limit is below the rounded size but above the length refuses the call QUOTA, nothing made.
#[test]
fn the_buffer_is_charged_rounded_to_the_allocators_class() {
    let mut w = world();
    let (_, vh) = w.anon(3, 0x10);
    let u0 = w.rusage();
    let rj = w.rj.1;
    for len in [1u64, 100, 2048, 2049, 5000, 3 * PAGE] {
        let h = w.read_async([vh, 0, len, rj, 0, 0]).unwrap();
        let u = w.rusage();
        assert_eq!(
            u.ipc_bytes - u0.ipc_bytes,
            kcore::job::charged_bytes(len),
            "length {len}"
        );
        assert!(kcore::job::charged_bytes(len) >= len);
        assert_eq!(
            u.kernel_bytes - u0.kernel_bytes,
            kcore::aread::record_bytes() + ipc::OBJECT_BYTES,
            "the record's charge"
        );
        w.close(h);
        assert_eq!(w.rusage(), u0);
    }
    // a limit of the length itself is not enough: the buffer is 8192 bytes for 5000
    let tight = w.jobs.create(JobId::ROOT, {
        let mut l = lim();
        l.ipc_bytes = 5000;
        l
    });
    let tight = tight.unwrap();
    let th = w.job_handle(tight, Rights::JOB);
    assert_eq!(
        w.read_async([vh, 0, 5000, th, 0, 0]).unwrap_err(),
        Status::Quota
    );
    assert_eq!(w.jobs.usage(tight).unwrap().ipc_bytes, 0);
}

/// A page a SNAPSHOT's walk holds off is waited for **in the thread that runs the step**, whatever that thread's fate: the step has no way out of the wait but the walk's end (a request
/// is never ended by an interruption, the second amendment's item 8; the kernel's wait for it is not ended by a kill: `fence::wait_for_the_walk`), then reads again and completes
/// with the bytes. Here the host's wait returns at once and the walk's end is made by the memory accessor in the next section.
#[test]
fn a_step_that_met_a_fence_waits_for_the_walk_and_reads_on() {
    let mut w = world();
    let (src, child, ch) = w.fenced_snapshot();
    let (h, addr, waits) = w.read_async_over_a_walk([ch, PAGE - 4, 16, 0, 0, 0], (src, child));
    assert_eq!(waits, 1, "the step waited for the walk once");
    assert_eq!(w.state(addr), abi::info::read_request::COMPLETE);
    let r = w.result(h, 16).unwrap();
    assert_eq!(r.outcome, 0, "complete OK, not interrupted");
    // (the child's pages are the source's own, as the walk ended with them)
    assert_eq!(&r.bytes[..4], &[0; 4], "the end of page 0");
    assert_eq!(
        r.bytes[4], 0x11,
        "the first byte of page 1: the source's own, not the hidden node's 0x41"
    );
    assert!(r.bytes[5..].iter().all(|&b| b == 0));
    w.close(h);
}

/// The largest read (`MAX_MSG_BYTES`) goes into the buffer straight from the frames (a word at a time, in runs of `STEP_BYTES`) and out through the result's pieces (under one hold
/// of the request's `OBJ` each): every byte is where it was, an offset that is not aligned included.
#[test]
fn the_largest_read_is_copied_from_the_frames_and_in_pieces_byte_for_byte() {
    let mut w = world();
    let pages = abi::limits::MAX_MSG_BYTES as u64 / PAGE + 2;
    let (_, vh) = w.anon(pages, 0x10);
    let len = abi::limits::MAX_MSG_BYTES as u64;
    let h = w.read_async([vh, 77, len, 0, 0, 0]).unwrap();
    let r = w.result(h, len).unwrap();
    assert_eq!(r.actual, len as usize);
    for (i, b) in r.bytes.iter().enumerate() {
        let at = 77 + i as u64;
        // (page `p` of the VMO is filled with `0x10 + p`)
        assert_eq!(*b, 0x10u8.wrapping_add((at / PAGE) as u8), "byte {i}");
    }
    w.close(h);
}

/// The cost of a read, pinned (the launch-rate fix): a step takes a section of the VMO's family per `STEP_BYTES` (16 KiB, four pages) and not one per 512 bytes, so a read of
/// `MAX_MSG_BYTES` opens at most four sections and one of a page opens one, whatever the offset's alignment (a read that starts inside a page may touch one more).
#[test]
fn a_step_takes_one_section_per_run_not_one_per_chunk() {
    let mut w = world();
    let pages = abi::limits::MAX_MSG_BYTES as u64 / PAGE + 2;
    let (_, vh) = w.anon(pages, 0x10);
    let len = abi::limits::MAX_MSG_BYTES as u64;
    let (h, opened) = w.read_async_counting([vh, 0, len, 0, 0, 0]);
    assert!(opened <= 4, "{opened} sections for {len} bytes");
    assert_eq!(w.result(h, len).unwrap().actual, len as usize);
    w.close(h);
    let (h, opened) = w.read_async_counting([vh, 77, 4096, 0, 0, 0]);
    assert_eq!(opened, 1, "one run for one page");
    w.close(h);
}

/// `vmo_read_result` needs READ on the request's handle (ACCESS_DENIED): the one handle a request has carries it, so the machine cannot make the case (no DUPLICATE, no TRANSFER: the handle
/// has no weaker twin); the host puts a second handle with WAIT alone on the same object. And the handle's rights are WAIT and READ, no more.
#[test]
fn a_request_handle_without_read_is_access_denied_and_the_rights_are_wait_and_read() {
    let mut w = world();
    let (_, vh) = w.anon(1, 7);
    let h = w.read_async([vh, 0, 8, 0, 0, 0]).unwrap();
    let p = w.us.shared.procs.get(&1).unwrap();
    let obj = ipc::read_request_of(&w.us.shared.reg, &p.handles, abi::Handle(h)).unwrap();
    let weak = p
        .handles
        .held_mut()
        .insert(
            &mut kcore::ipc::Kobjs::new(&w.us.shared.reg, &mut w.us.sec),
            obj,
            Rights::WAIT,
        )
        .unwrap();
    assert_eq!(w.result(weak.0, 8).unwrap_err(), Status::AccessDenied);
    assert!(w.result(h, 8).is_ok());
    w.close(weak.0);
    w.close(h);
}

/// STR3: a read of a file VMO a pager made answers short at the content size (the bytes it moved are its length, `vmo_read_result`'s `actual`), a read at or past the end is empty and
/// complete, and a read waiting for a page that a cut then takes ends by looking again: it answers short, never INVALID_ARGS.
#[test]
fn a_read_of_a_file_vmo_answers_short_at_the_content_size_and_after_a_cut() {
    let mut w = world();
    let (vmo, vh) = w.file_pager_vmo(2 * PAGE + 100);
    for p in 0..3 {
        let (_, s) = w.anon(1, 0x40 + 0x10 * p as u8);
        w.supply(vh, p, s);
    }
    let h = w.read_async([vh, PAGE, 3 * PAGE, 0, 0, 0]).unwrap();
    let r = w.result(h, 3 * PAGE).unwrap();
    assert_eq!((r.outcome, r.actual), (0, (PAGE + 100) as usize), "short");
    assert_eq!(r.bytes[0], 0x50);
    assert_eq!(r.bytes[PAGE as usize], 0x60);
    w.close(h);
    let h = w.read_async([vh, 5 * PAGE, PAGE, 0, 0, 0]).unwrap();
    let r = w.result(h, PAGE).unwrap();
    assert_eq!(
        (r.outcome, r.actual),
        (0, 0),
        "past the end: empty, complete"
    );
    w.close(h);
    // a read waiting for page 2 of a longer file; a cut below it ends the wait, and the request is short
    let (vmo2, vh2) = w.file_pager_vmo(6 * PAGE);
    for p in 0..2 {
        let (_, s) = w.anon(1, 0x70 + 0x10 * p as u8);
        w.supply(vh2, p, s);
    }
    let h = w.read_async([vh2, 0, 6 * PAGE, 0, 0, 0]).unwrap();
    assert_eq!(w.result(h, 6 * PAGE).unwrap_err(), Status::ShouldWait);
    let mut at = kcore::aspace::FileAt::NEW;
    assert!(w
        .vmos
        .set_content_size_step(&mut w.mm, &mut w.jobs, vmo2, PAGE + 10, 9, &mut at)
        .unwrap());
    w.vmos.file_cut_run(&mut w.mm, &mut w.jobs, vmo2).unwrap();
    {
        let vr = w.vmos_ref(vmo2);
        let mut mem = kcore::vmofam::Single::new(&mut w.mm, &mut w.vmos, &mut w.jobs);
        let e = pager_shrunk(&mut mem, vr).unwrap();
        drop(mem);
        assert_eq!(
            (e.first, e.end),
            (2, 1 << 26),
            "from the new last page to the size"
        );
        end_waits(&mut w.env, &e);
    }
    w.run_steps(|_| 0);
    let _ = vmo;
    let r = w.result(h, 6 * PAGE).unwrap();
    // (the two pages it had read before the cut stay in its answer: they were the file's when it read them; the run after the cut finds the end and answers short)
    assert_eq!((r.outcome, r.actual), (0, (2 * PAGE) as usize));
    w.close(h);
}
