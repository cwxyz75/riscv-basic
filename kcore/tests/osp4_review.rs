//! OSP4 review of part 1: the shapes that must hold once `OBJ0` goes, on the host.
//!
//! - Finding 1: an object's list of the port bindings that name it, and the cascade's scratch, are kept in blocks of at most `BLOCK_BYTES` (OD227 point 7)
//!   however many bindings name the object; a removal leaves the rest in order.
//! - Finding 5: a read holds its message from its take to its commit (OSP4 part 3: `hot::HeldRead`), so another read of the same end skips it and takes
//!   the one behind it; each read finishes with its own message, and a failed write of the handle numbers puts them back.
//! - Finding 4: a registration that finds its predicate already true under the list's lock is not made (the caller does not sleep).

use abi::rights::Rights;
use abi::signals;
use abi::status::Status;
use kcore::chunkvec::BLOCK_BYTES;
use kcore::handle::HandleTable;
use kcore::ipc::*;
use kcore::job::{Jobs, JobsAt};
use kcore::observe::{ObsKind, Via};

#[test]
fn bindings_of_one_object_stay_in_blocks_of_the_stated_order() {
    let mut own_reg = kcore::ipc::KOwned::new();
    let mut reg = own_reg.cx();
    reg.obs_enable().unwrap();
    let mut t = HandleTable::new(4096);
    let event = event_create(&mut reg, &mut t).unwrap();
    let obj = t.get(event).unwrap().obj;
    // (a list of (port, slot) pairs past 64 KiB as one vector: 24 bytes an entry)
    let want = BLOCK_BYTES / 24 + 1000;
    let per_port = 512usize;
    let mut ports = Vec::new();
    let mut made = 0usize;
    while made < want {
        let port = port_create(&mut reg, &mut t).unwrap();
        for k in 0..per_port {
            port_bind(
                &mut reg,
                &t,
                port,
                event,
                u64::from(signals::USER_MASK),
                k as u64,
            )
            .unwrap();
            made += 1;
        }
        ports.push(port);
    }
    assert_eq!(reg.watch_count(obj) as usize, made);
    assert!(
        reg.bound_largest_block(obj) <= BLOCK_BYTES,
        "the object's bindings hold a block of {} bytes",
        reg.bound_largest_block(obj)
    );
    // a touch tells every binding, walking the object's own list under its lock (no scratch since OSP4 part 3)
    event_signal(&mut reg, &t, event, 0, 1 << 24).unwrap();
    assert_eq!(reg.bound_short_inserts(), 0);
    audit_bound_index(&reg).unwrap();
    // removals (one port's bindings, from the middle of the order) leave the others whole and in order
    let mid = ports[ports.len() / 2];
    for k in 0..per_port {
        port_unbind(&mut reg, &t, mid, k as u64).unwrap();
    }
    assert_eq!(reg.watch_count(obj) as usize, made - per_port);
    audit_bound_index(&reg).unwrap();
    let mut n = 0usize;
    let mut after = None;
    while let Some(b) = reg.bound_next(obj, after) {
        if let Some(a) = after {
            assert!(a < b, "the list is in order");
        }
        after = Some(b);
        n += 1;
    }
    assert_eq!(n, made - per_port);
}

/// A held read's end on the full path: the handles moved and their numbers written (`put` fails when `fail`), then the commit.
fn finish(
    reg: &mut kcore::ipc::Kobjs<'_>,
    t: &mut HandleTable,
    held: hot::HeldRead,
    jobs: &mut Jobs,
    fail: bool,
) -> Result<Received, Status> {
    let jobs: &mut dyn JobsAt = jobs;
    channel_finish_with(
        reg,
        t,
        held,
        jobs,
        |_, _| {
            if fail {
                Err(Status::InvalidArgs)
            } else {
                Ok(())
            }
        },
        as_ledger,
    )
}

#[test]
fn a_message_held_by_one_read_is_skipped_and_each_read_takes_its_own() {
    let mut own_reg = kcore::ipc::KOwned::new();
    let mut reg = own_reg.cx();
    reg.obs_enable().unwrap();
    let mut t = HandleTable::new(64);
    let mut jobs = Jobs::new();
    let (a, b) = channel_create(&mut reg, &mut t).unwrap();
    let ev = event_create(&mut reg, &mut t).unwrap();
    channel_write(&mut reg, &mut t, a, b"one", &[ev]).unwrap();
    channel_write(&mut reg, &mut t, a, b"two", &[]).unwrap();
    let live_before = t.len();
    // the first read's take: the message is held, its bytes out
    let first = channel_take(&mut reg, &t, b, None, 64, 4).unwrap();
    assert_eq!((first.data(), first.handles()), (&b"one"[..], 1));
    // another read between the first's take and its commit skips the held message and takes the one behind it
    let second = channel_take(&mut reg, &t, b, None, 64, 4).unwrap();
    assert_eq!((second.data(), second.handles()), (&b"two"[..], 0));
    // and a third finds nothing it may take
    assert_eq!(
        channel_take(&mut reg, &t, b, None, 64, 4).unwrap_err(),
        ReadError::Status(Status::ShouldWait)
    );
    let got = finish(&mut reg, &mut t, second, &mut jobs, false).unwrap();
    assert_eq!((got.data.as_slice(), got.handles.len()), (&b"two"[..], 0));
    assert_eq!(t.len(), live_before, "a message with no handles adds none");
    let got = finish(&mut reg, &mut t, first, &mut jobs, false).unwrap();
    assert_eq!((got.data.as_slice(), got.handles.len()), (&b"one"[..], 1));
    assert_eq!(
        t.len(),
        live_before + 1,
        "the first read's handle is in the table"
    );
    assert_eq!(
        channel_read(&mut reg, &mut t, b, 64, 4).unwrap_err(),
        ReadError::Status(Status::ShouldWait),
        "each message was delivered once"
    );
    audit_bound_index(&reg).unwrap();
    reg.obs_audit().unwrap();
}

#[test]
fn a_registration_whose_predicate_already_holds_is_not_made() {
    let mut own_reg = kcore::ipc::KOwned::new();
    let mut reg = own_reg.cx();
    reg.obs_enable().unwrap();
    let mut t = HandleTable::new(64);
    let ev = event_create(&mut reg, &mut t).unwrap();
    let obj = t.get(ev).unwrap().obj;
    reg.obs_admit(1).unwrap();
    let via = Via {
        table: t.id(),
        handle: ev.0,
    };
    let bit = 1u32 << 24;
    // the signal goes up between the caller's look and its registration: the registration sees it under the list's lock
    event_signal(&mut reg, &t, ev, 0, bit).unwrap();
    assert_eq!(
        reg.obs_register(1, obj, ObsKind::Mask(bit), via),
        Ok(false),
        "the predicate holds: no registration, no sleep"
    );
    assert!(reg.obs_registration(1).is_none());
    // a predicate that does not hold registers, and the change wakes it
    assert_eq!(
        reg.obs_register(1, obj, ObsKind::Mask(1 << 25), via),
        Ok(true)
    );
    event_signal(&mut reg, &t, ev, 0, 1 << 25).unwrap();
    let n = reg.take_notify();
    assert_eq!(n.threads.to_vec(), vec![1]);
    reg.recycle_notify(n);
    let _ = Rights::NONE;
}

/// OSP4 re-review finding 1: an object sent in a message has exactly as many references as holders at every step a host can see: the sender's table
/// before the write, the message after, the reader's table after the read; a refused write, a refused copy of the handle numbers and a commit that lost
/// its message to another read each leave the count as it was. Once OBJ0 goes, a reader can take the message between its enqueue and the sender's
/// removal of the handles, so neither may stand on a reference the other holds.
#[test]
fn a_sent_object_has_one_reference_per_holder_at_every_step() {
    let mut own_reg = kcore::ipc::KOwned::new();
    let mut reg = own_reg.cx();
    reg.obs_enable().unwrap();
    let mut t = HandleTable::new(64);
    let mut jobs = Jobs::new();
    let (a, b) = channel_create(&mut reg, &mut t).unwrap();
    let ev = event_create(&mut reg, &mut t).unwrap();
    let obj = t.get(ev).unwrap().obj;
    assert_eq!(reg.refs(obj), Some(1), "the table");
    // a write the peer's queue refuses: nothing moved, the count as it was
    let big = vec![0u8; 1024];
    let mut filled = 0;
    while channel_write(&mut reg, &mut t, a, &big, &[]).is_ok() {
        filled += 1;
        assert!(filled < 100_000, "the queue fills");
    }
    assert_eq!(
        channel_write(&mut reg, &mut t, a, b"x", &[ev]).unwrap_err(),
        Status::ShouldWait
    );
    assert!(t.get(ev).is_ok(), "the handle stays in the table");
    assert_eq!(
        reg.refs(obj),
        Some(1),
        "a refused write gives its reference back"
    );
    for _ in 0..filled {
        channel_read(&mut reg, &mut t, b, 1024, 0).unwrap();
    }
    // the write: the message holds the one reference, the sender's table none
    channel_write(&mut reg, &mut t, a, b"one", &[ev]).unwrap();
    assert!(t.get(ev).is_err(), "the handle left the table");
    assert_eq!(reg.refs(obj), Some(1), "the message");
    // a read whose copy of the handle numbers fails: the message keeps it, the count as it was
    let held = channel_take(&mut reg, &t, b, None, 64, 4).unwrap();
    assert_eq!(
        reg.refs(obj),
        Some(1),
        "a held message keeps its entries until the move"
    );
    let r = finish(&mut reg, &mut t, held, &mut jobs, true);
    assert_eq!(r.unwrap_err(), Status::InvalidArgs);
    assert_eq!(
        reg.refs(obj),
        Some(1),
        "a failed copy gives the reader's reference back"
    );
    // a read holds the message: a second read finds nothing it may take, and the first takes it: one holder, one reference
    let held = channel_take(&mut reg, &t, b, None, 64, 4).unwrap();
    assert_eq!(
        channel_take(&mut reg, &t, b, None, 64, 4).unwrap_err(),
        ReadError::Status(Status::ShouldWait)
    );
    assert_eq!(reg.refs(obj), Some(1), "the held message");
    let got = finish(&mut reg, &mut t, held, &mut jobs, false).unwrap();
    assert_eq!(reg.refs(obj), Some(1), "the reader's table");
    // the reader closes it: the last reference, the object goes
    t.close(&mut reg, got.handles[0]).unwrap();
    assert_eq!(reg.refs(obj), None, "destroyed with its last holder");
    // a held message whose end is destroyed before the move goes with the end, its reference with it; the read's end finds it gone (BAD_HANDLE) and
    // releases nothing twice
    let ev3 = event_create(&mut reg, &mut t).unwrap();
    let obj3 = t.get(ev3).unwrap().obj;
    channel_write(&mut reg, &mut t, a, b"three", &[ev3]).unwrap();
    let b2 = t.duplicate(&mut reg, b, Rights::CHANNEL).unwrap();
    let held = channel_take(&mut reg, &t, b2, None, 64, 4).unwrap();
    t.close(&mut reg, b2).unwrap();
    t.close(&mut reg, b).unwrap();
    assert_eq!(
        reg.refs(obj3),
        None,
        "the destroyed end's message released it"
    );
    assert_eq!(
        finish(&mut reg, &mut t, held, &mut jobs, false).unwrap_err(),
        Status::BadHandle
    );
    assert_eq!(reg.refs(obj3), None);
    // a message that is dropped with its channel releases its reference too
    let (a, b) = channel_create(&mut reg, &mut t).unwrap();
    let ev2 = event_create(&mut reg, &mut t).unwrap();
    let obj2 = t.get(ev2).unwrap().obj;
    channel_write(&mut reg, &mut t, a, b"two", &[ev2]).unwrap();
    assert_eq!(reg.refs(obj2), Some(1));
    t.close(&mut reg, b).unwrap();
    assert_eq!(reg.refs(obj2), None, "the queue's message released it");
    audit_bound_index(&reg).unwrap();
    reg.obs_audit().unwrap();
}

/// OSP4 re-review finding 1, the table's half: a handle on its way into a message is out of the table from the first step (no lookup finds it, so no
/// other thread of the sender can use it while a reader may already hold it), comes back as the same value when the write is refused, and stops working
/// for good once the write is made.
#[test]
fn a_handle_in_transfer_is_out_of_the_table_until_restored_or_finished() {
    let mut own_reg = kcore::ipc::KOwned::new();
    let mut reg = own_reg.cx();
    let mut t = HandleTable::new(64);
    let ev = event_create(&mut reg, &mut t).unwrap();
    let e = t.detach_for_transfer(&mut reg, ev).unwrap();
    assert_eq!(
        t.get(ev).unwrap_err(),
        Status::BadHandle,
        "out while in flight"
    );
    assert_eq!(
        t.close(&mut reg, ev).unwrap_err(),
        Status::BadHandle,
        "a close finds nothing to close"
    );
    let other = event_create(&mut reg, &mut t).unwrap();
    assert_ne!(other, ev, "the held slot is not handed out");
    t.restore_transfer(ev, e);
    assert_eq!(
        t.get(ev).unwrap(),
        e,
        "a refused transfer gives the same handle back"
    );
    let e = t.detach_for_transfer(&mut reg, ev).unwrap();
    t.finish_transfer(&mut reg, ev, e.obj);
    assert_eq!(t.get(ev).unwrap_err(), Status::BadHandle, "gone for good");
    assert_eq!(
        reg.refs(e.obj),
        Some(1),
        "the reference went with the entry"
    );
    reg.release(e.obj);
}

/// OSP4 re-review finding 1, the read's half: a read holds its message while it copies; a read whose copy of the bytes fails gives the bytes back, and
/// one whose write of the handle numbers fails takes the handles out of its table and puts them back, so the next read gets the message whole and in its
/// place.
#[test]
fn a_read_whose_copy_fails_puts_the_handles_back_in_the_message() {
    let mut own_reg = kcore::ipc::KOwned::new();
    let mut reg = own_reg.cx();
    reg.obs_enable().unwrap();
    let mut t = HandleTable::new(64);
    let mut jobs = Jobs::new();
    let (a, b) = channel_create(&mut reg, &mut t).unwrap();
    let ev = event_create(&mut reg, &mut t).unwrap();
    channel_write(&mut reg, &mut t, a, b"first", &[ev]).unwrap();
    channel_write(&mut reg, &mut t, a, b"second", &[]).unwrap();
    let live = t.len();
    // a copy of the bytes that fails: the read ends with nothing taken
    let held = channel_take(&mut reg, &t, b, None, 64, 4).unwrap();
    channel_abort(&mut reg, held);
    // a write of the handle numbers that fails, looked at from inside: the handles were in the table while it ran
    let held = channel_take(&mut reg, &t, b, None, 64, 4).unwrap();
    let mut seen = None;
    let jobs_dyn: &mut dyn JobsAt = &mut jobs;
    let r = channel_finish_with(
        &mut reg,
        &mut t,
        held,
        jobs_dyn,
        |hs, _| {
            seen = Some(hs.len());
            Err(Status::InvalidArgs)
        },
        as_ledger,
    );
    assert_eq!(r.unwrap_err(), Status::InvalidArgs);
    assert_eq!(seen, Some(1));
    assert_eq!(t.len(), live, "the handles left the table again");
    // the first message is whole again: the next read gets it, handle and all
    let got = channel_read(&mut reg, &mut t, b, 64, 4).unwrap();
    assert_eq!(got.data, b"first");
    assert_eq!(got.handles.len(), 1);
    let got2 = channel_read(&mut reg, &mut t, b, 64, 4).unwrap();
    assert_eq!(got2.data, b"second");
}

/// OSP4 re-review (second), finding 5: between its take and its commit a read alone holds the message. Seen from a second read of the same end: the held
/// message is skipped (it gets the one behind it), and the object has exactly one reference, the message's (its entries stay in it until the move). An
/// abort puts the message back first, bytes and all.
#[test]
fn a_message_held_by_a_read_is_skipped_by_every_other_read() {
    let mut own_reg = kcore::ipc::KOwned::new();
    let mut reg = own_reg.cx();
    reg.obs_enable().unwrap();
    let mut t = HandleTable::new(64);
    let mut jobs = Jobs::new();
    let (a, b) = channel_create(&mut reg, &mut t).unwrap();
    let ev = event_create(&mut reg, &mut t).unwrap();
    let obj = t.get(ev).unwrap().obj;
    channel_write(&mut reg, &mut t, a, b"first", &[ev]).unwrap();
    channel_write(&mut reg, &mut t, a, b"second", &[]).unwrap();
    let held = channel_take(&mut reg, &t, b, None, 64, 4).unwrap();
    assert_eq!((held.data().len(), held.handles()), (5, 1));
    assert_eq!(reg.refs(obj), Some(1), "one holder while the read holds it");
    // another read skips the held message
    let other = channel_take(&mut reg, &t, b, None, 64, 4).unwrap();
    assert_eq!(
        (other.data().len(), other.handles()),
        (6, 0),
        "the message behind the held one"
    );
    // and a txid read of the held one does not find it either
    assert_eq!(
        channel_take(&mut reg, &t, b, Some(u32::from_le_bytes(*b"firs")), 64, 4).unwrap_err(),
        ReadError::Status(Status::ShouldWait)
    );
    channel_abort(&mut reg, held);
    assert_eq!(reg.refs(obj), Some(1), "back in the message");
    // the message the other read holds is taken; the aborted one is first again, whole
    let got = finish(&mut reg, &mut t, other, &mut jobs, false).unwrap();
    assert_eq!(got.data, b"second");
    let got = channel_read(&mut reg, &mut t, b, 64, 4).unwrap();
    assert_eq!(got.data, b"first");
    assert_eq!(t.get(got.handles[0]).unwrap().obj, obj);
    reg.obs_audit().unwrap();
}

/// OSP4 re-review finding 3: the system's queued-data budget is reserved where it is checked. Writes stop at the cap, never past it, and every refusal
/// gives back what it reserved: the meter after a refused write is what it was before it, and reading everything brings it back to zero.
#[test]
fn the_queued_data_budget_is_never_passed_and_a_refusal_gives_its_reservation_back() {
    let mut own_reg = kcore::ipc::KOwned::new();
    let mut reg = own_reg.cx();
    let cap = 10_000;
    let c0 = reg.cap();
    reg.set_caps(c0, cap);
    let mut t = HandleTable::new(64);
    let (a, b) = channel_create(&mut reg, &mut t).unwrap();
    let (c, d) = channel_create(&mut reg, &mut t).unwrap();
    let mut writes = 0;
    loop {
        let before = reg.meter();
        match channel_write(&mut reg, &mut t, a, &[7u8; 900], &[]) {
            Ok(()) => writes += 1,
            Err(st) => {
                assert_eq!(st, Status::NoMemory, "the system's budget");
                assert_eq!(reg.meter(), before, "a refusal gives its reservation back");
                break;
            }
        }
        assert!(reg.meter() <= cap, "never past the cap");
    }
    assert!(writes > 0);
    // a small write on another channel still fits in what is left, and none passes the cap
    while channel_write(&mut reg, &mut t, c, b"x", &[]).is_ok() {
        assert!(reg.meter() <= cap);
    }
    while channel_read(&mut reg, &mut t, b, 1024, 0).is_ok() {}
    while channel_read(&mut reg, &mut t, d, 1024, 0).is_ok() {}
    assert_eq!(reg.meter(), 0);
}

/// OSP4 re-review finding 3, the job's half: a write the receiving end's job refuses (QUOTA) gives back the system's reservation it made first and charges
/// the job nothing; so does a port post the port's job refuses.
#[test]
fn a_quota_refusal_gives_back_the_reservation_and_charges_nothing() {
    use kcore::job::{JobId, Limits, Payer};
    let mut own_reg = kcore::ipc::KOwned::new();
    let mut reg = own_reg.cx();
    let mut jobs = Jobs::new();
    let j = jobs
        .create(
            JobId::ROOT,
            Limits {
                ipc_bytes: 2000,
                ..Limits::UNLIMITED
            },
        )
        .unwrap();
    let mut t = HandleTable::new(64);
    let (a, _b) = channel_create_in(
        &mut reg,
        &mut t,
        &mut Quota::new(&mut jobs, Payer::unpoliced(j)),
    )
    .unwrap();
    let port = port_create_in(
        &mut reg,
        &mut t,
        &mut Quota::new(&mut jobs, Payer::unpoliced(j)),
    )
    .unwrap();
    let used = |jobs: &Jobs| jobs.usage(j).unwrap().ipc_bytes;
    let mut sent = 0;
    loop {
        let (m, u) = (reg.meter(), used(&jobs));
        match channel_write_in(&mut reg, &mut t, a, &[1u8; 700], &[], &mut jobs) {
            Ok(()) => sent += 1,
            Err(st) => {
                assert_eq!(st, Status::Quota);
                assert_eq!(reg.meter(), m, "the reservation given back");
                assert_eq!(used(&jobs), u, "nothing charged");
                break;
            }
        }
    }
    assert!(sent > 0);
    let mut posted = 0;
    loop {
        let (m, u) = (reg.meter(), used(&jobs));
        match port_queue_in(
            &mut reg,
            &t,
            port,
            1,
            [0; abi::port_packet::PAYLOAD_BYTES],
            &mut jobs,
        ) {
            Ok(()) => posted += 1,
            Err(st) => {
                assert_eq!(st, Status::Quota);
                assert_eq!(reg.meter(), m, "the reservation given back");
                assert_eq!(used(&jobs), u, "nothing charged");
                break;
            }
        }
        assert!(posted < 1000);
    }
}
