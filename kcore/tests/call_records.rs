//! CALL2: a `channel_call`'s reply is made by id into the call's record on the caller's end, never through the caller's queue. The host tests of the record:
//! call, read (the id comes back), reply, delivered to the record; a reply after the call ended is CALLER_GONE, its handles closed and nothing queued anywhere;
//! a plain message whose first bytes are an old transaction id wakes nothing and answers nothing; ids are never reused (a million calls on one end).
//! Mutations (made by hand, each fails the test named): the reply also queued as a message (`the_reply_is_in_the_record_and_never_in_the_queue`); the call's
//! record made only when the caller goes to sleep (`a_reply_that_comes_before_the_caller_sleeps_finds_its_record`).
use abi::signals;
use abi::status::Status;
use abi::Handle;
use kcore::handle::HandleTable;
use kcore::ipc::*;
use kcore::job::Jobs;
use kcore::observe::{CallStart, Via};

const CALLER: u64 = 7;

struct World {
    reg: KOwned,
    caller: HandleTable,
    server: HandleTable,
    a: Handle,
    b: Handle,
    jobs: Jobs,
}

fn world() -> World {
    let mut reg = KOwned::new();
    reg.cx().obs_enable().unwrap();
    reg.cx().obs_admit(CALLER).unwrap();
    let mut caller = HandleTable::new(64);
    let (a, hb) = channel_create(&mut reg.cx(), &mut caller).unwrap();
    let mut server = HandleTable::new(64);
    let e = caller.remove_for_transfer(&mut reg, hb).unwrap();
    let b = server.insert(&mut reg, e.obj, e.rights).unwrap();
    World {
        reg,
        caller,
        server,
        a,
        b,
        jobs: Jobs::new(),
    }
}

impl World {
    /// The caller's call number `n`: the request queued, its record made and its wait registered (the thread's record, when `wait`).
    fn call(&mut self, n: u64, wait: bool) -> u64 {
        let rec = wait.then(|| self.reg.cx().obs_rec_of(CALLER).unwrap());
        let start = CallStart {
            tid: CALLER,
            call_no: n,
            rec,
            via: Via {
                table: self.caller.id(),
                handle: self.a.0,
            },
        };
        channel_write_from(
            &mut self.reg.cx(),
            &mut self.caller,
            self.a,
            b"ask",
            &[],
            &mut self.jobs,
            Some(start),
        )
        .unwrap()
    }

    /// The server's read of the oldest message: its reply id (0 for a plain message).
    fn serve(&mut self) -> u64 {
        let got = channel_read_in(
            &mut self.reg.cx(),
            &mut self.server,
            self.b,
            64,
            4,
            &mut self.jobs,
        )
        .unwrap();
        got.lent.map_or(0, |t| t.id)
    }

    fn reply(&mut self, id: u64, handles: &[Handle]) -> Result<(), Status> {
        channel_reply_in(
            &mut self.reg.cx(),
            &mut self.server,
            self.b,
            id,
            b"reply",
            handles,
            &mut self.jobs,
            &mut |_, _| {},
        )
    }

    fn end(&mut self, id: u64) {
        let end = self.caller.get(self.a).unwrap().obj;
        let mut c = self.reg.cx();
        call_end(&mut c.view(), end, id, &mut self.jobs);
        // (the references a staged reply's handles held are left to the full path to release)
        c.release_noted();
    }

    fn caller_queue_is_empty(&mut self) -> bool {
        matches!(
            channel_read_in(
                &mut self.reg.cx(),
                &mut self.caller,
                self.a,
                64,
                4,
                &mut self.jobs
            ),
            Err(ReadError::Status(Status::ShouldWait))
        )
    }
}

/// call, read (the id), reply: delivered to the call's record, the caller woken, and the caller's queue never holds it.
#[test]
fn the_reply_is_in_the_record_and_never_in_the_queue() {
    let mut w = world();
    let base = w.reg.cx().queued_bytes_scan();
    let id = w.call(1, true);
    assert_ne!(id, 0);
    let end = w.caller.get(w.a).unwrap().obj;
    assert!(
        w.reg.cx().obs_call_waits(end, id),
        "the wait was registered with the request"
    );
    // (a reply to a call whose request nobody has read is refused: CALLER_GONE is for calls that ended, but nothing is read yet to answer)
    assert_eq!(w.serve(), id, "the read returns the call's reply id");
    w.reply(id, &[]).unwrap();
    let n = w.reg.cx().take_notify();
    assert_eq!(
        n.threads.iter().copied().collect::<Vec<_>>(),
        vec![CALLER],
        "the reply woke the caller"
    );
    w.reg.cx().recycle_notify(n);
    assert!(
        w.reg.cx().obs_call_replied(end, id),
        "the reply is in the record"
    );
    assert!(w.caller_queue_is_empty(), "and not in the caller's queue");
    assert_eq!(
        signals_of(&w.reg.reg, &w.caller, w.a).unwrap() & signals::READABLE,
        0,
        "the caller's end is not readable"
    );
    // the caller takes it from the record, by its id
    let held = channel_take(&mut w.reg.cx(), &w.caller, w.a, Some(id), 64, 4).unwrap();
    let got = channel_finish_with(
        &mut w.reg.cx(),
        &mut w.caller,
        held,
        &mut w.jobs,
        |_, _| Ok(()),
        |j| j,
    )
    .unwrap();
    assert_eq!(got.data, b"reply");
    w.end(id);
    assert_eq!(
        w.reg.cx().queued_bytes_scan(),
        base,
        "everything charged was given back"
    );
    w.reg.cx().obs_audit().unwrap();
}

/// A reply to a call that has ended is CALLER_GONE, its handles are closed, nothing is queued at either end, and nothing stays charged.
#[test]
fn a_late_reply_is_caller_gone_with_its_handles_closed_and_nothing_queued() {
    let mut w = world();
    let base = w.reg.cx().queued_bytes_scan();
    let id = w.call(1, true);
    assert_eq!(w.serve(), id);
    // (the call times out: the caller forgets its wait, and the call ends)
    assert!(w.reg.cx().obs_forget(CALLER));
    w.end(id);
    let ev = event_create(&mut w.reg.cx(), &mut w.server).unwrap();
    let before = w.server.len();
    assert_eq!(w.reply(id, &[ev]), Err(Status::CallerGone));
    assert_eq!(
        w.server.len(),
        before - 1,
        "the reply's handle was closed with the refused reply"
    );
    assert!(w.server.get(ev).is_err());
    assert!(
        w.caller_queue_is_empty(),
        "nothing reached the caller's end"
    );
    assert_eq!(
        channel_read_in(&mut w.reg.cx(), &mut w.server, w.b, 64, 4, &mut w.jobs).err(),
        Some(ReadError::Status(Status::ShouldWait)),
        "nothing was queued at the server's end either"
    );
    assert_eq!(
        w.reg.cx().queued_bytes_scan(),
        base,
        "nothing stays charged"
    );
    // (a second reply to the same ended call: CALLER_GONE again)
    assert_eq!(w.reply(id, &[]), Err(Status::CallerGone));
    w.reg.cx().obs_audit().unwrap();
}

/// A plain message, whatever its first bytes (a transaction id as the old protocol wrote them, a call's reply id as a number), answers no call and wakes
/// nobody: the kernel reads no message's bytes.
#[test]
fn a_plain_message_with_old_txid_bytes_wakes_nothing() {
    let mut w = world();
    let id = w.call(1, true);
    let end = w.caller.get(w.a).unwrap().obj;
    let n = w.reg.cx().take_notify();
    w.reg.cx().recycle_notify(n);
    assert_eq!(w.serve(), id);
    for first in [1u32, 7, 0x8000_0001, id as u32] {
        let mut m = first.to_le_bytes().to_vec();
        m.extend_from_slice(&id.to_le_bytes());
        m.extend_from_slice(b"reply");
        channel_write_in(&mut w.reg.cx(), &mut w.server, w.b, &m, &[], &mut w.jobs).unwrap();
    }
    let n = w.reg.cx().take_notify();
    assert!(
        n.threads.is_empty(),
        "no thread was woken by a plain message: {:?}",
        n.threads.iter().collect::<Vec<_>>()
    );
    w.reg.cx().recycle_notify(n);
    assert!(w.reg.cx().obs_call_waits(end, id), "the call still waits");
    assert!(!w.reg.cx().obs_call_replied(end, id));
    // (the four are plain messages in the caller's queue, each with no reply id)
    for _ in 0..4 {
        let got = channel_read_in(&mut w.reg.cx(), &mut w.caller, w.a, 64, 4, &mut w.jobs).unwrap();
        assert_eq!(got.lent, None);
    }
    w.reg.cx().obs_audit().unwrap();
}

/// A reply that comes before the caller goes to sleep (the request was queued and its call registered nothing, the server answered at once) is found by the
/// caller in its record: the record is made with the request, not when the caller sleeps. Mutation: the record made at the sleep fails the reply.
#[test]
fn a_reply_that_comes_before_the_caller_sleeps_finds_its_record() {
    let mut w = world();
    let id = w.call(1, false);
    assert_eq!(w.serve(), id);
    w.reply(id, &[]).unwrap();
    let end = w.caller.get(w.a).unwrap().obj;
    assert!(
        w.reg.cx().obs_call_replied(end, id),
        "the record was there for the reply"
    );
    // (the caller now registers: a reply already there means it must not sleep)
    let rec = w.reg.cx().obs_rec_of(CALLER).unwrap();
    let v = Via {
        table: w.caller.id(),
        handle: w.a.0,
    };
    let registered = w
        .reg
        .cx()
        .obs_register(CALLER, end, kcore::observe::ObsKind::Call(id), v)
        .unwrap();
    assert!(!registered, "the reply is there: the caller does not wait");
    let _ = rec;
    w.end(id);
}

/// Ids are never reused: a million calls on one end, each its own id, strictly increasing, the first a call's, and a plain write has none.
#[test]
fn ids_are_unique_on_an_end_across_a_million_calls() {
    let mut w = world();
    let mut last = 0;
    for n in 0..1_000_000u64 {
        let id = w.call(n, false);
        assert!(id > last, "call {n}: id {id} after {last}");
        last = id;
        assert_eq!(w.serve(), id);
        w.reply(id, &[]).unwrap();
        w.end(id);
    }
    assert_eq!(
        channel_write_from(
            &mut w.reg.cx(),
            &mut w.caller,
            w.a,
            b"x",
            &[],
            &mut w.jobs,
            None
        ),
        Ok(0),
        "a plain write has no id"
    );
}

// ---------------------------------------------------------------------------------------------------------------------------------------------------------------
// CALL3 (OD421): an interrupted call is withdrawn with its handles when the server has not begun to read its request, and parked (and resumed, abandoned) when it has.
// Mutations (made by hand, each fails the test named): the withdraw of a message a read holds (`interrupt_take` without the `is_held` test: `an_interrupt_during_a_held_read_parks`);
// the handles' slots freed at the send (`commit_all` always `finish_all`: `an_unread_request_is_withdrawn_with_its_handles`).

use kcore::object::ObjId;
use kcore::parkedset::{ParkedRef, ParkedSet, PARKED_MAX};

impl World {
    /// A call made with `handles`, its wait registered: its reply id.
    fn call_with(&mut self, n: u64, handles: &[Handle]) -> u64 {
        let rec = Some(self.reg.cx().obs_rec_of(CALLER).unwrap());
        let start = CallStart {
            tid: CALLER,
            call_no: n,
            rec,
            via: Via {
                table: self.caller.id(),
                handle: self.a.0,
            },
        };
        channel_write_from(
            &mut self.reg.cx(),
            &mut self.caller,
            self.a,
            b"ask",
            handles,
            &mut self.jobs,
            Some(start),
        )
        .unwrap()
    }

    fn caller_end(&self) -> ObjId {
        self.caller.get(self.a).unwrap().obj
    }

    /// The caller's interrupt of call `id`, whose request carried `held`.
    fn interrupt(&mut self, id: u64, held: &[Handle]) -> Interrupt {
        self.interrupt_as(id, held, Unread::Park)
    }

    /// The same, as a timeout or a kill does it (`Unread::End`, IPK5).
    fn time_out(&mut self, id: u64, held: &[Handle]) -> Interrupt {
        self.interrupt_as(id, held, Unread::End)
    }

    fn interrupt_as(&mut self, id: u64, held: &[Handle], unread: Unread) -> Interrupt {
        let end = self.caller_end();
        let mut c = self.reg.cx();
        let r = call_interrupt(
            &mut c.view(),
            Some(&mut self.caller),
            (end, id),
            held,
            unread,
            &mut self.jobs,
        );
        c.release_noted();
        r
    }

    fn server_is_empty(&mut self) -> bool {
        matches!(
            channel_read_in(
                &mut self.reg.cx(),
                &mut self.server,
                self.b,
                64,
                4,
                &mut self.jobs
            ),
            Err(ReadError::Status(Status::ShouldWait))
        )
    }

    /// The caller takes call `id`'s reply from its record, if there is one.
    fn take_reply(&mut self, id: u64) -> Option<Vec<u8>> {
        let held = channel_take(&mut self.reg.cx(), &self.caller, self.a, Some(id), 64, 4).ok()?;
        let got = channel_finish_with(
            &mut self.reg.cx(),
            &mut self.caller,
            held,
            &mut self.jobs,
            |_, _| Ok(()),
            |j| j,
        )
        .ok()?;
        Some(got.data)
    }
}

/// Interrupt before the server reads: the request leaves its queue, the handle it carried is back **in the slot it left** (the same value), the call's record is gone,
/// every charge is given back, and nothing changed for the server. The call can be made again.
#[test]
fn an_unread_request_is_withdrawn_with_its_handles() {
    let mut w = world();
    let base = w.reg.cx().queued_bytes_scan();
    let ev = event_create(&mut w.reg.cx(), &mut w.caller).unwrap();
    let (live, len) = (w.reg.cx().live(), w.caller.len());
    let id = w.call_with(1, &[ev]);
    assert!(w.caller.get(ev).is_err(), "the handle left the table");
    assert_eq!(
        w.caller.held_slots(),
        1,
        "its slot is held for the withdraw"
    );
    assert_eq!(w.caller.len(), len, "and counts against the table");
    assert_eq!(w.interrupt(id, &[ev]), Interrupt::Withdrawn);
    assert_eq!(
        w.caller.held_slots(),
        0,
        "no slot is held after the withdraw"
    );
    w.audit("withdrawn");
    assert!(
        w.caller.get(ev).is_ok(),
        "the handle is back, the same value in the same slot"
    );
    assert_eq!(w.caller.len(), len);
    assert!(w.server_is_empty(), "the request left the server's queue");
    assert_eq!(
        w.reg.cx().queued_bytes_scan(),
        base,
        "its charge was given back"
    );
    assert_eq!(w.reg.cx().live(), live, "no object was lost");
    let end = w.caller_end();
    assert!(!w.reg.cx().obs_call_waits(end, id), "no wait is left");
    // (the record is gone: a reply to it would be CALLER_GONE; nothing to read at the server)
    assert_eq!(w.interrupt(id, &[ev]), Interrupt::Ended, "interrupt twice");
    // the call is made again, and replied to
    let id2 = w.call_with(2, &[ev]);
    assert_ne!(id2, id);
    assert_eq!(w.serve(), id2);
    w.reply(id2, &[]).unwrap();
    assert_eq!(w.take_reply(id2).as_deref(), Some(&b"reply"[..]));
    w.end(id2);
    // (the request's handle went to the server with the second call: its slot is freed with the end)
    assert!(
        w.caller.release_held(ev),
        "the slot is held for the second call"
    );
    assert_eq!(w.caller.held_slots(), 0);
    w.reg.cx().obs_audit().unwrap();
}

/// A handle in a withdrawn request: the order of several is kept, each in its own slot, and a slot another call freed is not touched.
#[test]
fn a_withdraw_puts_each_handle_back_in_its_own_slot() {
    let mut w = world();
    let evs: Vec<Handle> = (0..3)
        .map(|_| event_create(&mut w.reg.cx(), &mut w.caller).unwrap())
        .collect();
    let objs: Vec<_> = evs.iter().map(|&h| w.caller.get(h).unwrap().obj).collect();
    let id = w.call_with(1, &evs);
    assert_eq!(w.caller.held_slots(), 3);
    assert_eq!(w.interrupt(id, &evs), Interrupt::Withdrawn);
    w.audit("withdrawn, three handles");
    for (h, o) in evs.iter().zip(objs) {
        assert_eq!(w.caller.get(*h).unwrap().obj, o);
    }
    assert_eq!(w.caller.held_slots(), 0);
    w.reg.cx().obs_audit().unwrap();
}

/// IPK5: a deadline or a kill (`Unread::End`) takes back a request the server has not read, with its handles in their slots, as an interrupt does.
#[test]
fn a_timed_out_call_the_server_never_read_is_withdrawn_with_its_handles() {
    let mut w = world();
    let base = w.reg.cx().queued_bytes_scan();
    let ev = event_create(&mut w.reg.cx(), &mut w.caller).unwrap();
    let id = w.call_with(1, &[ev]);
    assert_eq!(w.time_out(id, &[ev]), Interrupt::Withdrawn);
    w.audit("timed out, withdrawn");
    assert!(w.caller.get(ev).is_ok(), "the handle is back in its slot");
    assert_eq!(w.caller.held_slots(), 0);
    assert!(w.server_is_empty(), "the server has nothing to act on");
    assert_eq!(w.reg.cx().queued_bytes_scan(), base);
    let end = w.caller_end();
    assert!(!w.reg.cx().view().call_is_parked(end, id));
    assert_eq!(
        w.time_out(id, &[ev]),
        Interrupt::Ended,
        "the record is gone"
    );
    w.reg.cx().obs_audit().unwrap();
}

/// IPK5: a killed caller with no table to put the handles back in (`None`: the call's section could not be made) still takes an unread request back, and its handles
/// are released, not leaked.
#[test]
fn a_withdraw_with_no_table_releases_the_handles() {
    let mut w = world();
    let base = w.reg.cx().queued_bytes_scan();
    let live = w.reg.cx().live();
    let ev = event_create(&mut w.reg.cx(), &mut w.caller).unwrap();
    let id = w.call_with(1, &[ev]);
    let end = w.caller_end();
    {
        let mut c = w.reg.cx();
        let r = call_interrupt(
            &mut c.view(),
            None,
            (end, id),
            &[ev],
            Unread::End,
            &mut w.jobs,
        );
        assert_eq!(r, Interrupt::Withdrawn);
        c.release_noted();
    }
    assert!(w.server_is_empty(), "the request left the server's queue");
    assert_eq!(w.reg.cx().queued_bytes_scan(), base);
    assert_eq!(
        w.reg.cx().live(),
        live,
        "the event was released with its last reference"
    );
    w.reg.cx().obs_audit().unwrap();
}

/// IPK5: a request the server has read is **delivered**: the call is not parked (its caller is not coming back), the record stays for the caller's `call_end`,
/// and the server's reply is CALLER_GONE once that has run.
#[test]
fn a_timed_out_call_the_server_read_is_delivered_and_not_parked() {
    let mut w = world();
    let id = w.call_with(1, &[]);
    assert_eq!(w.serve(), id);
    assert_eq!(w.time_out(id, &[]), Interrupt::Delivered);
    let end = w.caller_end();
    assert!(!w.reg.cx().view().call_is_parked(end, id), "not parked");
    w.end(id);
    assert_eq!(w.reply(id, &[]), Err(Status::CallerGone));
    w.reg.cx().obs_audit().unwrap();
}

/// IPK5: a request a read holds in place is read: delivered, not withdrawn.
#[test]
fn a_timeout_during_a_held_read_is_delivered() {
    let mut w = world();
    let id = w.call_with(1, &[]);
    let held = channel_take(&mut w.reg.cx(), &w.server, w.b, None, 64, 4).unwrap();
    assert_eq!(w.time_out(id, &[]), Interrupt::Delivered);
    channel_abort(&mut w.reg.cx(), held);
    w.end(id);
    w.reg.cx().obs_audit().unwrap();
}

/// IPK5: a resumed call holds no slot for the handles of its request (they were freed when it was parked). If the server's read failed and put the request back,
/// a withdraw would release every handle: with no slot for each, an interrupt parks the call and a timeout ends it as delivered, and the request stays queued.
#[test]
fn a_call_with_no_slots_for_its_handles_never_withdraws_them() {
    for unread in [Unread::Park, Unread::End] {
        let mut w = world();
        let ev = event_create(&mut w.reg.cx(), &mut w.caller).unwrap();
        let id = w.call_with(1, &[ev]);
        let held = channel_take(&mut w.reg.cx(), &w.server, w.b, None, 64, 4).unwrap();
        assert_eq!(w.interrupt(id, &[ev]), Interrupt::Parked);
        // (the call is resumed with no slots held: its request's handles are the server's to read again)
        channel_abort(&mut w.reg.cx(), held);
        let fate = w.interrupt_as(id, &[], unread);
        let want = match unread {
            Unread::Park => Interrupt::Parked,
            Unread::End => Interrupt::Delivered,
        };
        assert_eq!(fate, want, "{unread:?}: the request keeps its handles");
        assert!(
            !w.server_is_empty(),
            "{unread:?}: the request is still queued"
        );
        assert_eq!(w.caller.held_slots(), 1);
        w.reg.cx().obs_audit().unwrap();
    }
}

/// IPK5: a parked call whose request a failed read put back **unread** and that carries no handles is withdrawn by a timeout like any other (nothing is lost);
/// an interrupt parks it again.
#[test]
fn a_resumed_call_whose_request_came_back_unread_is_withdrawn_by_a_timeout() {
    let mut w = world();
    let base = w.reg.cx().queued_bytes_scan();
    let id = w.call_with(1, &[]);
    let held = channel_take(&mut w.reg.cx(), &w.server, w.b, None, 64, 4).unwrap();
    assert_eq!(w.interrupt(id, &[]), Interrupt::Parked);
    channel_abort(&mut w.reg.cx(), held);
    let end = w.caller_end();
    assert!(call_resume(&w.reg.cx().view(), end, id, CALLER).is_ok());
    assert_eq!(w.time_out(id, &[]), Interrupt::Withdrawn);
    assert!(w.server_is_empty());
    assert_eq!(w.reg.cx().queued_bytes_scan(), base);
    w.audit("withdrawn after a resume");
    w.reg.cx().obs_audit().unwrap();
}

/// Interrupt after the server read the request: the call is parked (its reply is kept), the handle stays gone, and the reply that comes is staged and taken by a
/// resume. A second interrupt of the same parked call (it is waiting again) parks it again.
#[test]
fn an_interrupt_after_the_read_parks_the_call_and_the_reply_is_kept() {
    let mut w = world();
    let base = w.reg.cx().queued_bytes_scan();
    let ev = event_create(&mut w.reg.cx(), &mut w.caller).unwrap();
    let id = w.call_with(1, &[ev]);
    assert_eq!(w.serve(), id);
    assert_eq!(w.interrupt(id, &[ev]), Interrupt::Parked);
    let end = w.caller_end();
    assert!(w.reg.cx().view().call_is_parked(end, id));
    assert!(
        !w.reg.cx().obs_call_waits(end, id),
        "a parked call has no waiter"
    );
    assert!(
        w.caller.get(ev).is_err(),
        "the request was read: its handle stays gone"
    );
    // (the caller frees the held slots once the call can no longer be withdrawn)
    assert!(w.caller.release_held(ev));
    assert_eq!(w.caller.held_slots(), 0);
    // the reply comes while it is parked
    w.reply(id, &[]).unwrap();
    assert!(
        w.reg.cx().obs_call_replied(end, id),
        "the reply is kept in the record"
    );
    w.reg.cx().obs_audit().unwrap();
    // a resume by its thread; another thread's resume, or an id it does not keep, is BAD_STATE
    assert_eq!(
        call_resume(&w.reg.cx().view(), end, id, CALLER + 1),
        Err(Status::BadState)
    );
    assert_eq!(
        call_resume(&w.reg.cx().view(), end, 999, CALLER),
        Err(Status::BadState)
    );
    let r = call_resume(&w.reg.cx().view(), end, id, CALLER).unwrap();
    assert_eq!(r.call_no, 1);
    assert_eq!(
        call_resume(&w.reg.cx().view(), end, id, CALLER),
        Err(Status::BadState),
        "a resumed call is not parked any more"
    );
    assert_eq!(w.take_reply(id).as_deref(), Some(&b"reply"[..]));
    w.end(id);
    assert_eq!(w.reg.cx().queued_bytes_scan(), base);
    w.reg.cx().obs_audit().unwrap();
}

/// A call parked **before** its reply, resumed, waits again and is woken by the reply (the wait is registered again on the record).
#[test]
fn a_resumed_call_waits_again_and_the_reply_wakes_it() {
    let mut w = world();
    let id = w.call_with(1, &[]);
    assert_eq!(w.serve(), id);
    assert_eq!(w.interrupt(id, &[]), Interrupt::Parked);
    let end = w.caller_end();
    let r = call_resume(&w.reg.cx().view(), end, id, CALLER).unwrap();
    assert_eq!(r.call_no, 1);
    let v = Via {
        table: w.caller.id(),
        handle: w.a.0,
    };
    assert!(w
        .reg
        .cx()
        .obs_register(CALLER, end, kcore::observe::ObsKind::Call(id), v)
        .unwrap());
    let n = w.reg.cx().take_notify();
    w.reg.cx().recycle_notify(n);
    w.reply(id, &[]).unwrap();
    let n = w.reg.cx().take_notify();
    assert_eq!(n.threads.iter().copied().collect::<Vec<_>>(), vec![CALLER]);
    w.reg.cx().recycle_notify(n);
    assert_eq!(w.take_reply(id).as_deref(), Some(&b"reply"[..]));
    w.end(id);
    w.reg.cx().obs_audit().unwrap();
}

/// The reader recorded in the record by the read is the thread whose read it was (`Answer::set_reader`), and a resume gives it back.
#[test]
fn a_resume_names_the_reader_of_the_request() {
    let mut w = world();
    let id = w.call_with(1, &[]);
    w.reg.cx().view().answer().set_reader(42);
    assert_eq!(w.serve(), id);
    assert_eq!(w.interrupt(id, &[]), Interrupt::Parked);
    let end = w.caller_end();
    let r = call_resume(&w.reg.cx().view(), end, id, CALLER).unwrap();
    assert_eq!(r.reader, Some(42));
    w.end(id);
}

/// A request a read holds in place (its bytes out, a copy in progress) has been read: the interrupt parks. When that read fails and puts the message back,
/// the call is still parked and the server reads again and replies to it.
#[test]
fn an_interrupt_during_a_held_read_parks() {
    let mut w = world();
    let id = w.call_with(1, &[]);
    let held = channel_take(&mut w.reg.cx(), &w.server, w.b, None, 64, 4).unwrap();
    assert_eq!(
        w.interrupt(id, &[]),
        Interrupt::Parked,
        "a held message is not withdrawn"
    );
    channel_abort(&mut w.reg.cx(), held);
    // the request is in the server's queue again, the call is parked: the server reads it and answers
    assert_eq!(w.serve(), id);
    w.reply(id, &[]).unwrap();
    let end = w.caller_end();
    assert!(call_resume(&w.reg.cx().view(), end, id, CALLER).is_ok());
    assert_eq!(w.take_reply(id).as_deref(), Some(&b"reply"[..]));
    w.end(id);
    w.reg.cx().obs_audit().unwrap();
}

/// The one-section read that took the request whole and then fails (`OnceRead::restore`): **either** the interrupt came first and withdrew it (the read
/// then finds nothing), **or** the read came first, the interrupt parked the call, and the restore leaves it parked with the request back in the queue.
#[test]
fn a_withdraw_against_a_one_section_read_that_fails_is_exactly_one_outcome() {
    use kcore::ipc::hot::{once_end, read_once, OnceAsk, OnceRead};
    // read first
    let mut w = world();
    let id = w.call_with(1, &[]);
    let mut c = w.reg.cx();
    let mut v = c.view();
    let (me, peer) = once_end(&v, &w.server, w.b).unwrap();
    let mut once = OnceRead::new();
    let ask = OnceAsk {
        reply: None,
        max: (64, 4),
        calls_only: true,
    };
    read_once(&mut v, None, (me, peer), &ask, &mut w.jobs, &mut once).unwrap();
    assert_eq!(
        w.interrupt(id, &[]),
        Interrupt::Parked,
        "the read took it whole"
    );
    {
        let mut c = w.reg.cx();
        once.restore(&mut c.view(), None, &mut w.jobs);
        c.release_noted();
    }
    assert_eq!(
        w.serve(),
        id,
        "the request is back in the queue, and the call is still parked"
    );
    w.reply(id, &[]).unwrap();
    let end = w.caller_end();
    assert!(call_resume(&w.reg.cx().view(), end, id, CALLER).is_ok());
    assert_eq!(w.take_reply(id).as_deref(), Some(&b"reply"[..]));
    w.end(id);
    w.reg.cx().obs_audit().unwrap();
    // interrupt first
    let mut w = world();
    let id = w.call_with(1, &[]);
    assert_eq!(w.interrupt(id, &[]), Interrupt::Withdrawn);
    let mut c = w.reg.cx();
    let mut v = c.view();
    let (me, peer) = once_end(&v, &w.server, w.b).unwrap();
    let mut once = OnceRead::new();
    let r = read_once(&mut v, None, (me, peer), &ask, &mut w.jobs, &mut once);
    assert!(
        r.is_err() && !once_live(&once),
        "nothing to read after the withdraw"
    );
}

fn once_live(o: &kcore::ipc::hot::OnceRead) -> bool {
    !o.data().is_empty() || !o.handles().is_empty()
}

/// A thread keeps four parked calls: a fifth abandons the oldest, whose record is removed, a reply to it is CALLER_GONE, and its charge is given back.
#[test]
fn a_fifth_parked_call_abandons_the_oldest() {
    let mut w = world();
    let base = w.reg.cx().queued_bytes_scan();
    let end = w.caller_end();
    let mut set = ParkedSet::new();
    let mut ids = vec![];
    for n in 1..=PARKED_MAX as u64 + 1 {
        let id = w.call_with(n, &[]);
        assert_eq!(w.serve(), id);
        assert_eq!(w.interrupt(id, &[]), Interrupt::Parked);
        if let Some(old) = set.push(ParkedRef { end, id }) {
            assert_eq!(n, PARKED_MAX as u64 + 1, "only the fifth evicts");
            assert_eq!(old.id, ids[0], "the oldest");
            let mut c = w.reg.cx();
            call_end(&mut c.view(), old.end, old.id, &mut w.jobs);
            c.release_noted();
        }
        ids.push(id);
    }
    assert_eq!(set.len(), PARKED_MAX);
    assert_eq!(
        w.reply(ids[0], &[]),
        Err(Status::CallerGone),
        "the abandoned call"
    );
    for &id in &ids[1..] {
        w.reply(id, &[]).unwrap();
    }
    assert_eq!(
        call_resume(&w.reg.cx().view(), end, ids[0], CALLER),
        Err(Status::BadState)
    );
    for &id in &ids[1..] {
        assert!(call_resume(&w.reg.cx().view(), end, id, CALLER).is_ok());
        w.end(id);
    }
    assert_eq!(w.reg.cx().queued_bytes_scan(), base);
    w.reg.cx().obs_audit().unwrap();
}

/// A thread's exit ends every call it keeps (its set drained): replies staged in them are freed with their handles, late replies are CALLER_GONE.
#[test]
fn a_threads_exit_abandons_its_parked_calls() {
    let mut w = world();
    let base = w.reg.cx().queued_bytes_scan();
    let live0 = w.reg.cx().live();
    let end = w.caller_end();
    let mut set = ParkedSet::new();
    let mut ids = vec![];
    for n in 1..=3u64 {
        let id = w.call_with(n, &[]);
        assert_eq!(w.serve(), id);
        assert_eq!(w.interrupt(id, &[]), Interrupt::Parked);
        set.push(ParkedRef { end, id });
        ids.push(id);
    }
    // one has its reply, with a handle
    let ev = event_create(&mut w.reg.cx(), &mut w.server).unwrap();
    w.reply(ids[0], &[ev]).unwrap();
    for r in set.drain().collect::<Vec<_>>() {
        let mut c = w.reg.cx();
        call_end(&mut c.view(), r.end, r.id, &mut w.jobs);
        c.release_noted();
    }
    assert!(set.is_empty());
    assert_eq!(w.reply(ids[1], &[]), Err(Status::CallerGone));
    assert_eq!(w.reply(ids[2], &[]), Err(Status::CallerGone));
    assert_eq!(
        w.reg.cx().queued_bytes_scan(),
        base,
        "the staged reply was given back"
    );
    assert_eq!(w.reg.cx().live(), live0, "and its handle's object with it");
    w.reg.cx().obs_audit().unwrap();
}

/// Closing the handle a parked call was made through abandons it (and only the calls made through that handle): the end stays, held by another handle.
#[test]
fn closing_the_handle_a_call_was_made_through_abandons_its_parked_calls() {
    let mut w = world();
    let base = w.reg.cx().queued_bytes_scan();
    let other = w
        .caller
        .duplicate(&mut w.reg.cx(), w.a, abi::rights::Rights::SAME)
        .unwrap();
    // two calls through `a` (parked, one with a reply), one through `other` (parked)
    let mut ids = vec![];
    for n in 1..=2u64 {
        let id = w.call_with(n, &[]);
        assert_eq!(w.serve(), id);
        assert_eq!(w.interrupt(id, &[]), Interrupt::Parked);
        ids.push(id);
    }
    w.reply(ids[0], &[]).unwrap();
    let through_other = {
        let start = CallStart {
            tid: CALLER,
            call_no: 3,
            rec: None,
            via: Via {
                table: w.caller.id(),
                handle: other.0,
            },
        };
        let id = channel_write_from(
            &mut w.reg.cx(),
            &mut w.caller,
            other,
            b"ask",
            &[],
            &mut w.jobs,
            Some(start),
        )
        .unwrap();
        assert_eq!(w.serve(), id);
        assert_eq!(w.interrupt(id, &[]), Interrupt::Parked);
        id
    };
    let end = w.caller_end();
    // close `a`: its two parked calls go, the third stays
    let a = w.a;
    {
        let mut c = w.reg.cx();
        w.caller.close(&mut c, a).unwrap();
        c.release_noted();
        let gone = c.take_gone();
        end_bindings_made_through(&mut c, &mut w.jobs, &gone);
        c.put_gone(gone);
        c.release_noted();
    }
    assert_eq!(
        w.reply(ids[1], &[]),
        Err(Status::CallerGone),
        "abandoned with its handle"
    );
    assert_eq!(
        call_resume(&w.reg.cx().view(), end, ids[0], CALLER),
        Err(Status::BadState)
    );
    w.reply(through_other, &[]).unwrap();
    assert!(call_resume(&w.reg.cx().view(), end, through_other, CALLER).is_ok());
    assert!(channel_take(
        &mut w.reg.cx(),
        &w.caller,
        other,
        Some(through_other),
        64,
        4
    )
    .map(|h| channel_abort(&mut w.reg.cx(), h))
    .is_ok());
    let mut c = w.reg.cx();
    call_end(&mut c.view(), end, through_other, &mut w.jobs);
    c.release_noted();
    assert_eq!(w.reg.cx().queued_bytes_scan(), base);
    w.reg.cx().obs_audit().unwrap();
}

/// A reply staged in a call's record that carries a handle meets the call's end, and then the end's destruction: nothing leaks (the reviewer's attack of CALL2).
#[test]
fn a_staged_reply_with_a_handle_meets_call_end_and_the_ends_destruction() {
    for destroy in [false, true] {
        let mut w = world();
        let base = w.reg.cx().queued_bytes_scan();
        let live0 = w.reg.cx().live();
        let id = w.call_with(1, &[]);
        assert_eq!(w.serve(), id);
        let ev = event_create(&mut w.reg.cx(), &mut w.server).unwrap();
        w.reply(id, &[ev]).unwrap();
        assert_eq!(w.reg.cx().live(), live0 + 1);
        if destroy {
            let a = w.a;
            w.caller.close(&mut w.reg.cx(), a).unwrap();
            w.reg.cx().release_noted();
            assert_eq!(w.reg.cx().live(), 1, "only the server's end is left");
        } else {
            w.reg.cx().obs_forget(CALLER);
            w.end(id);
            assert_eq!(
                w.reg.cx().live(),
                live0,
                "the event went with the freed reply"
            );
        }
        assert_eq!(
            w.reg.cx().queued_bytes_scan(),
            base,
            "everything charged was given back"
        );
        w.reg.cx().obs_audit().unwrap();
    }
}

/// A reply whose copy failed is kept (a `call_keep`): the call is parked with the reply staged, and a resume takes it.
#[test]
fn a_reply_that_failed_to_copy_is_kept_and_resumed() {
    let mut w = world();
    let base = w.reg.cx().queued_bytes_scan();
    let id = w.call_with(1, &[]);
    assert_eq!(w.serve(), id);
    w.reply(id, &[]).unwrap();
    let end = w.caller_end();
    assert!(call_keep(&mut w.reg.cx().view(), end, id));
    assert!(!call_keep(&mut w.reg.cx().view(), end, 999), "no such call");
    assert!(call_resume(&w.reg.cx().view(), end, id, CALLER).is_ok());
    assert_eq!(w.take_reply(id).as_deref(), Some(&b"reply"[..]));
    // (taken: no reply is staged now, so nothing is kept)
    assert!(!call_keep(&mut w.reg.cx().view(), end, id));
    w.end(id);
    assert_eq!(w.reg.cx().queued_bytes_scan(), base);
    w.reg.cx().obs_audit().unwrap();
}

/// A slot held for a call's request is a handle that stays behind in a clone (the clone has no such handle and its value is spent there), and a table's drain frees
/// it (the process is ending: the call can no longer be withdrawn); the table's `len` counts it until then.
#[test]
fn a_held_slot_stays_behind_in_a_clone_and_a_drain_frees_it() {
    let mut w = world();
    let ev = event_create(&mut w.reg.cx(), &mut w.caller).unwrap();
    let _id = w.call_with(1, &[ev]);
    assert_eq!(w.caller.held_slots(), 1);
    let mut clone = HandleTable::new(w.caller.handle_limit());
    clone
        .clone_begin(w.caller.slot_count(), w.caller.handle_limit())
        .unwrap();
    while !clone.clone_reserve(|_| Ok(())).unwrap() {}
    {
        let mut c = w.reg.cx();
        while !clone.clone_slice(&w.caller, &mut c, None).unwrap() {}
    }
    assert!(clone.get(ev).is_err(), "the clone has no such handle");
    assert_eq!(clone.held_slots(), 0, "and no slot held for it");
    // the source's table drains: the held slot is freed with the rest
    {
        let mut c = w.reg.cx();
        w.caller.drain(&mut c);
        c.release_noted();
    }
    assert_eq!(w.caller.held_slots(), 0);
    assert_eq!(w.caller.len(), 0);
}

// ---- the reviewer's attacks on CALL2 (adopted): a staged reply that carries a handle, held reads and the counts of references in flight ----

use std::collections::BTreeMap;

impl World {
    fn call_w(&mut self, n: u64, wait: bool) -> u64 {
        let rec = wait.then(|| self.reg.cx().obs_rec_of(CALLER).unwrap());
        let start = CallStart {
            tid: CALLER,
            call_no: n,
            rec,
            via: Via {
                table: self.caller.id(),
                handle: self.a.0,
            },
        };
        channel_write_from(
            &mut self.reg.cx(),
            &mut self.caller,
            self.a,
            b"ask",
            &[],
            &mut self.jobs,
            Some(start),
        )
        .unwrap()
    }

    /// Every object's in-flight count is the references the queues and the call records hold, and the objects in flight are those.
    fn audit(&self, what: &str) {
        let mut queued: BTreeMap<ObjId, u32> = BTreeMap::new();
        let live = self.reg.reg.live_ids();
        for &id in live.iter() {
            self.reg.reg.with_obj(id, |o| {
                use kcore::object::Object;
                o.held(&mut |r| *queued.entry(r).or_default() += 1);
            });
        }
        let shared = self.reg.reg.shared();
        let mut objs = 0;
        for &id in live.iter() {
            let want = queued.get(&id).copied().unwrap_or(0);
            assert_eq!(shared.infl(id), want, "{what}: in-flight count of {id:?}");
            if want > 0 {
                objs += 1;
            }
        }
        assert_eq!(shared.inflight(), objs, "{what}: objects in flight");
    }
}

#[test]
fn a_held_reply_aborted_then_put_back_then_taken_keeps_every_count() {
    let mut w = world();
    let base = w.reg.cx().queued_bytes_scan();
    let id = w.call_w(1, false);
    assert_eq!(w.serve(), id);
    let ev = event_create(&mut w.reg.cx(), &mut w.server).unwrap();
    w.reply(id, &[ev]).unwrap();
    let held = channel_take(&mut w.reg.cx(), &w.caller, w.a, Some(id), 64, 4).unwrap();
    // a second reply while held
    assert_eq!(w.reply(id, &[]), Err(Status::CallerGone));
    // a second take while held
    assert!(channel_take(&mut w.reg.cx(), &w.caller, w.a, Some(id), 64, 4).is_err());
    channel_abort(&mut w.reg.cx(), held);
    w.audit("aborted");
    let held = channel_take(&mut w.reg.cx(), &w.caller, w.a, Some(id), 64, 4).unwrap();
    // put fails: handles go back
    let r = channel_finish_with(
        &mut w.reg.cx(),
        &mut w.caller,
        held,
        &mut w.jobs,
        |_, _| Err(Status::InvalidArgs),
        |j| j,
    );
    assert!(r.is_err());
    w.audit("put failed");
    assert_eq!(w.caller.len(), 1);
    let held = channel_take(&mut w.reg.cx(), &w.caller, w.a, Some(id), 64, 4).unwrap();
    let got = channel_finish_with(
        &mut w.reg.cx(),
        &mut w.caller,
        held,
        &mut w.jobs,
        |_, _| Ok(()),
        |j| j,
    )
    .unwrap();
    assert_eq!(got.handles.len(), 1);
    w.audit("taken");
    assert_eq!(w.reply(id, &[]), Err(Status::CallerGone));
    w.end(id);
    assert_eq!(w.reg.cx().queued_bytes_scan(), base);
    w.reg.cx().obs_audit().unwrap();
}

#[test]
fn a_call_that_ends_under_a_held_read_of_its_reply_loses_nothing() {
    // the call ends (another path) while a HeldRead of the reply is out with its handles moved
    let mut w = world();
    let base = w.reg.cx().queued_bytes_scan();
    let id = w.call_w(1, false);
    assert_eq!(w.serve(), id);
    let ev = event_create(&mut w.reg.cx(), &mut w.server).unwrap();
    w.reply(id, &[ev]).unwrap();
    let held = channel_take(&mut w.reg.cx(), &w.caller, w.a, Some(id), 64, 4).unwrap();
    w.end(id);
    w.audit("ended under a held read");
    channel_abort(&mut w.reg.cx(), held);
    w.audit("aborted after");
    assert_eq!(w.reg.cx().queued_bytes_scan(), base, "meter");
}

#[test]
fn a_reply_to_an_unread_or_answered_call_is_caller_gone_and_the_peer_closing_keeps_the_reply() {
    let mut w = world();
    let base = w.reg.cx().queued_bytes_scan();
    let id = w.call_w(1, true);
    assert_eq!(w.reply(id, &[]), Err(Status::CallerGone), "unread");
    assert_eq!(w.reply(999, &[]), Err(Status::CallerGone));
    assert_eq!(w.reply(0, &[]), Err(Status::CallerGone));
    assert_eq!(w.serve(), id);
    w.reply(id, &[]).unwrap();
    assert_eq!(w.reply(id, &[]), Err(Status::CallerGone));
    let b = w.b;
    w.server.close(&mut w.reg.cx(), b).unwrap();
    w.reg.cx().release_noted();
    let held = channel_take(&mut w.reg.cx(), &w.caller, w.a, Some(id), 64, 4).unwrap();
    let got = channel_finish_with(
        &mut w.reg.cx(),
        &mut w.caller,
        held,
        &mut w.jobs,
        |_, _| Ok(()),
        |j| j,
    )
    .unwrap();
    assert_eq!(got.data, b"reply");
    w.end(id);
    assert_eq!(w.reg.cx().queued_bytes_scan(), base);
    w.reg.cx().obs_audit().unwrap();
}

#[test]
fn a_second_call_registers_the_threads_record_after_the_first_ended() {
    // one thread's record registered for call 1; the call ends WITHOUT forget; then a second call registers the same record
    let mut w = world();
    let id1 = w.call_w(1, true);
    w.end(id1);
    w.reg.cx().obs_audit().unwrap();
    let id2 = w.call_w(2, true);
    assert_ne!(id1, id2);
    assert_eq!(w.serve(), id1);
    assert_eq!(w.reply(id1, &[]), Err(Status::CallerGone));
    assert_eq!(w.serve(), id2);
    w.reply(id2, &[]).unwrap();
    let n = w.reg.cx().take_notify();
    assert_eq!(n.threads.iter().copied().collect::<Vec<_>>(), vec![CALLER]);
    w.reg.cx().recycle_notify(n);
    w.end(id2);
    w.reg.cx().obs_audit().unwrap();
}

#[test]
fn a_call_registers_over_a_live_registration_of_the_same_record() {
    // the full path's enqueue does not forget the record first: a record still registered elsewhere (a Mask wait on an event) is registered again as a Call
    let mut w = world();
    let ev = event_create(&mut w.reg.cx(), &mut w.caller).unwrap();
    let evo = w.caller.get(ev).unwrap().obj;
    let v = Via {
        table: w.caller.id(),
        handle: ev.0,
    };
    assert!(w
        .reg
        .cx()
        .obs_register(CALLER, evo, kcore::observe::ObsKind::Mask(1 << 24), v)
        .unwrap());
    let _id = w.call_w(1, true);
    w.reg.cx().obs_audit().unwrap();
}

/// A call parked while a one-section read had its request, put back by the failed read, resumed, and interrupted again: it was read (claimed), so it parks.
#[test]
fn a_claimed_call_put_back_and_resumed_is_never_withdrawn() {
    use kcore::ipc::hot::{once_end, read_once, OnceAsk, OnceRead};
    let mut w = world();
    let id = w.call_with(1, &[]);
    let mut once = OnceRead::new();
    {
        let mut c = w.reg.cx();
        let mut v = c.view();
        let (me, peer) = once_end(&v, &w.server, w.b).unwrap();
        let ask = OnceAsk {
            reply: None,
            max: (64, 4),
            calls_only: true,
        };
        read_once(&mut v, None, (me, peer), &ask, &mut w.jobs, &mut once).unwrap();
    }
    assert_eq!(w.interrupt(id, &[]), Interrupt::Parked);
    {
        let mut c = w.reg.cx();
        once.restore(&mut c.view(), None, &mut w.jobs);
        c.release_noted();
    }
    let end = w.caller_end();
    assert!(call_resume(&w.reg.cx().view(), end, id, CALLER).is_ok());
    assert_eq!(
        w.interrupt(id, &[]),
        Interrupt::Parked,
        "a claimed call is not withdrawn"
    );
    w.end(id);
}

// ---- follow-up to the CALL3 review: audits, spent values, the job's credit, the handle a resume names ----

impl World {
    /// Every channel end's own audit (the parked list, its count, the staged replies' count: `CallMap::audit`) and the bound index's.
    fn audit_ends(&self, what: &str) {
        if let Err(e) = kcore::ipc::audit_bound_index(&self.reg.reg) {
            panic!("{what}: {e}");
        }
    }

    /// `h` closed, as the kernel's close does: its bindings end, and the parked calls made through it are abandoned.
    fn close_handle(&mut self, h: Handle) {
        let mut c = self.reg.cx();
        self.caller.close(&mut c, h).unwrap();
        c.release_noted();
        let gone = c.take_gone();
        end_bindings_made_through(&mut c, &mut self.jobs, &gone);
        c.put_gone(gone);
        c.release_noted();
    }
}

/// The end's list of parked calls, its count and the count of staged replies stay the records' own through park, reply, resume, end and abandon (the audit of
/// `CallMap`, reached through the channels' audit: a mutation that leaves a removed record on the list or in the count fails here).
#[test]
fn the_ends_audit_follows_a_call_through_park_reply_resume_end_and_abandon() {
    let mut w = world();
    let end = w.caller_end();
    w.audit_ends("start");
    let ids: Vec<u64> = (1..=3u64)
        .map(|n| {
            let id = w.call_with(n, &[]);
            assert_eq!(w.serve(), id);
            assert_eq!(w.interrupt(id, &[]), Interrupt::Parked);
            w.audit_ends("parked");
            id
        })
        .collect();
    w.reply(ids[0], &[]).unwrap();
    w.audit_ends("a parked call with its reply");
    // one resumed, one ended by hand (a fifth park's eviction), one abandoned by the close of its handle
    assert!(call_resume(&w.reg.cx().view(), end, ids[0], CALLER).is_ok());
    w.audit_ends("resumed");
    {
        let mut c = w.reg.cx();
        call_end(&mut c.view(), end, ids[0], &mut w.jobs);
        c.release_noted();
    }
    w.audit_ends("a resumed call ended");
    {
        let mut c = w.reg.cx();
        call_end(&mut c.view(), end, ids[1], &mut w.jobs);
        c.release_noted();
    }
    w.audit_ends("a parked call ended");
    let a = w.a;
    w.close_handle(a);
    w.audit_ends("a parked call abandoned by the close");
}

/// A held slot stays behind in a clone with its value **spent**: a handle made in the clone afterwards is never the value the source's call holds the slot for (H2).
#[test]
fn a_held_slots_value_is_spent_in_a_clone() {
    let mut w = world();
    let ev = event_create(&mut w.reg.cx(), &mut w.caller).unwrap();
    let _id = w.call_with(1, &[ev]);
    let mut clone = HandleTable::new(w.caller.handle_limit());
    clone
        .clone_begin(w.caller.slot_count(), w.caller.handle_limit())
        .unwrap();
    while !clone.clone_reserve(|_| Ok(())).unwrap() {}
    {
        let mut c = w.reg.cx();
        while !clone.clone_slice(&w.caller, &mut c, None).unwrap() {}
    }
    for _ in 0..8 {
        let h = event_create(&mut w.reg.cx(), &mut clone).unwrap();
        assert_ne!(h, ev, "the clone issued the value the source's call holds");
    }
}

/// A withdraw gives the queued request's charge back to the receiving end's job, as a read's take does.
#[test]
fn a_withdraw_credits_the_job_that_paid_for_the_queued_request() {
    use kcore::job::{JobId, Limits, Payer, Resource};
    let mut w = world();
    let j = w
        .jobs
        .create(
            JobId::ROOT,
            Limits {
                ..Limits::UNLIMITED
            },
        )
        .unwrap();
    // (both ends of a channel made in the job `j`: the receiving end's job pays for what is queued in it)
    let mut reg = KOwned::new();
    reg.cx().obs_enable().unwrap();
    reg.cx().obs_admit(CALLER).unwrap();
    let mut caller = HandleTable::new(64);
    let (a, hb) = {
        let mut q = Quota::new(&mut w.jobs, Payer::unpoliced(j));
        channel_create_in(&mut reg.cx(), &mut caller, &mut q).unwrap()
    };
    let mut server = HandleTable::new(64);
    let e = caller.remove_for_transfer(&mut reg, hb).unwrap();
    let b = server.insert(&mut reg, e.obj, e.rights).unwrap();
    w.reg = reg;
    w.caller = caller;
    w.server = server;
    w.a = a;
    w.b = b;
    let used = |w: &World| w.jobs.usage(j).unwrap().get(Resource::IpcBytes);
    assert_eq!(used(&w), 0);
    let id = w.call_with(1, &[]);
    assert!(used(&w) > 0, "the queued request is charged to the job");
    assert_eq!(w.interrupt(id, &[]), Interrupt::Withdrawn);
    assert_eq!(used(&w), 0, "the withdraw credited the job");
    w.audit_ends("withdrawn");
}

/// A resume through another handle of the end makes the call that handle's: closing the handle it was first made through leaves it, closing the one it was resumed
/// through (and parked again) abandons it.
#[test]
fn a_call_resumed_through_another_handle_is_abandoned_with_that_handle() {
    for close_resumed_handle in [false, true] {
        let mut w = world();
        let other = w
            .caller
            .duplicate(&mut w.reg.cx(), w.a, abi::rights::Rights::SAME)
            .unwrap();
        let end = w.caller_end();
        let id = w.call_with(1, &[]);
        assert_eq!(w.serve(), id);
        assert_eq!(w.interrupt(id, &[]), Interrupt::Parked);
        let via = Via {
            table: w.caller.id(),
            handle: other.0,
        };
        call_resume_via(&w.reg.cx().view(), end, id, CALLER, Some(via)).unwrap();
        assert_eq!(
            w.interrupt(id, &[]),
            Interrupt::Parked,
            "a resumed call that was read parks again, never withdrawn"
        );
        let (closed, kept) = if close_resumed_handle {
            (other, w.a)
        } else {
            (w.a, other)
        };
        w.close_handle(closed);
        w.audit_ends("closed");
        if close_resumed_handle {
            assert_eq!(w.reply(id, &[]), Err(Status::CallerGone));
        } else {
            w.reply(id, &[]).unwrap();
            assert!(call_resume(&w.reg.cx().view(), end, id, CALLER).is_ok());
        }
        let _ = kept;
    }
}

/// OQ2 review: `channel_read` with PEEK and DUP **refuses** (BAD_STATE) a call's request that carries handles. The caller's slots for them are held for a withdraw, which gives the
/// handles back: a duplicate the server kept would outlive "a withdrawn request never reached the server". A request with no handles, and a plain message with handles, are
/// peeked with DUP as before; a peek without DUP reads the request as it always did.
#[test]
fn a_peek_with_dup_of_a_call_request_that_holds_the_callers_slots_is_refused() {
    let mut w = world();
    let ev = event_create(&mut w.reg.cx(), &mut w.caller).unwrap();
    let id = w.call_with(1, &[ev]);
    let mut buf = [0u8; 16];
    let mut dup = Vec::with_capacity(abi::limits::MAX_MSG_HANDLES);
    let r = channel_peek_dup(
        &mut w.reg.cx(),
        &w.server,
        w.b,
        16,
        &mut buf,
        &mut |_, _| Ok(()),
        &mut dup,
    );
    assert_eq!(
        r,
        Err(Status::BadState),
        "no duplicate of a held request's handle"
    );
    assert!(dup.is_empty());
    // (without DUP the request is peeked as before, and the withdraw still gives the handle back)
    let (len, nh, _) = channel_peek_copy(
        &mut w.reg.cx(),
        &w.server,
        w.b,
        16,
        &mut buf,
        &mut |_, _| Ok(()),
    )
    .unwrap();
    assert_eq!((len, nh), (3, 1));
    assert_eq!(w.interrupt(id, &[ev]), Interrupt::Withdrawn);
    assert!(w.caller.get(ev).is_ok());
    // (a request with no handle: DUP peeks it)
    let id2 = w.call_with(2, &[]);
    let (len, nh, _) = channel_peek_dup(
        &mut w.reg.cx(),
        &w.server,
        w.b,
        16,
        &mut buf,
        &mut |_, _| Ok(()),
        &mut dup,
    )
    .unwrap();
    assert_eq!((len, nh), (3, 0));
    let _ = id2;
}

/// OQ4: a peek from a serial looks at the first message no read holds whose serial is at least `from`, with the duplicates' entries of **that** message (its own objects) and its
/// serial returned; a message a read holds is passed over, and when the read puts it back a cursor that went past it does not see it again and never sees a message twice.
/// A call request that carries handles is refused (BAD_STATE) at any place, and nothing at or above `from` is SHOULD_WAIT.
#[test]
fn a_peek_from_a_serial_looks_at_the_message_there_and_passes_over_a_held_one() {
    let mut w = world();
    let ev0 = event_create(&mut w.reg.cx(), &mut w.caller).unwrap();
    let ev2 = event_create(&mut w.reg.cx(), &mut w.caller).unwrap();
    let (o0, o2) = (
        w.caller.get(ev0).unwrap().obj,
        w.caller.get(ev2).unwrap().obj,
    );
    for (m, hs) in [(&b"m0"[..], vec![ev0]), (b"m1", vec![]), (b"m2", vec![ev2])] {
        channel_write(&mut w.reg.cx(), &mut w.caller, w.a, m, &hs).unwrap();
    }
    let mut buf = [0u8; 16];
    let mut dup = Vec::with_capacity(abi::limits::MAX_MSG_HANDLES);
    let mut from = |w: &mut World, f: u64, dup: &mut Vec<_>| {
        channel_peek_dup_from(
            &mut w.reg.cx(),
            &w.server,
            w.b,
            (16, Some(f)),
            &mut buf,
            &mut |_, _| Ok(()),
            dup,
        )
    };
    // (the walk: each message once, its own objects, its serial returned)
    let (len, nh, k0) = from(&mut w, 0, &mut dup).unwrap();
    assert_eq!((len, nh, k0), (2, 1, 0));
    assert_eq!(dup.iter().map(|e| e.obj).collect::<Vec<_>>(), vec![o0]);
    let (len, nh, k1) = from(&mut w, k0 + 1, &mut dup).unwrap();
    assert_eq!((len, nh, k1), (2, 0, 1));
    assert!(dup.is_empty());
    let (_, nh, k2) = from(&mut w, k1 + 1, &mut dup).unwrap();
    assert_eq!((nh, k2), (1, 2));
    assert_eq!(dup.iter().map(|e| e.obj).collect::<Vec<_>>(), vec![o2]);
    assert_eq!(from(&mut w, k2 + 1, &mut dup), Err(Status::ShouldWait));
    // (a read holds message 0: the walk from 0 passes over it; put back, a cursor above it does not see it, nor message 1 twice)
    let held = channel_take(&mut w.reg.cx(), &w.server, w.b, None, 64, 4).unwrap();
    assert_eq!(
        from(&mut w, 0, &mut dup).unwrap().2,
        1,
        "the held message is passed over"
    );
    channel_abort(&mut w.reg.cx(), held);
    assert_eq!(
        from(&mut w, 2, &mut dup).unwrap().2,
        2,
        "message 2, not message 1 again"
    );
    assert_eq!(
        from(&mut w, 0, &mut dup).unwrap().2,
        0,
        "from 0 the put-back message is the front again"
    );
}

/// OQ4: a call request that holds the caller's slots is refused by a peek with DUP from a serial too (BAD_STATE), whatever its place.
#[test]
fn a_peek_from_a_serial_of_a_call_request_that_holds_slots_is_refused() {
    let mut w = world();
    let ev = event_create(&mut w.reg.cx(), &mut w.caller).unwrap();
    w.call_with(1, &[]);
    w.call_with(2, &[ev]);
    let mut buf = [0u8; 16];
    let mut dup = Vec::with_capacity(abi::limits::MAX_MSG_HANDLES);
    let mut from = |w: &mut World, f: u64| {
        channel_peek_dup_from(
            &mut w.reg.cx(),
            &w.server,
            w.b,
            (16, Some(f)),
            &mut buf,
            &mut |_, _| Ok(()),
            &mut dup,
        )
    };
    assert_eq!(from(&mut w, 0).unwrap().1, 0);
    assert_eq!(from(&mut w, 1), Err(Status::BadState));
}

/// WN5: `handle_close` makes nothing, so it runs on a thread's own section when the heap refuses one, and that section has room for 4 references
/// owed: the parked calls abandoned with the handle may hold replies that owe many more. Each is released as it is owed, and the room is still there.
#[test]
fn a_close_on_a_threads_own_section_abandons_parked_calls_with_more_replies_than_its_room() {
    let mut w = world();
    let base = w.reg.cx().queued_bytes_scan();
    let other = w
        .caller
        .duplicate(&mut w.reg.cx(), w.a, abi::rights::Rights::SAME)
        .unwrap();
    for n in 1..=2u64 {
        let id = w.call_with(n, &[]);
        assert_eq!(w.serve(), id);
        assert_eq!(w.interrupt(id, &[]), Interrupt::Parked);
        let events: Vec<Handle> = (0..6)
            .map(|_| event_create(&mut w.reg.cx(), &mut w.server).unwrap())
            .collect();
        w.reply(id, &events).unwrap();
    }
    let live = w.reg.cx().live();
    let mut own = kcore::observe::Section::new_own().unwrap();
    std::mem::swap(&mut w.reg.sec, &mut *own);
    for _ in 0..2 {
        // (twice over one section: what the first close leaves of its room serves the second)
        let h = w
            .caller
            .duplicate(&mut w.reg.cx(), other, abi::rights::Rights::SAME)
            .unwrap();
        let a = if w.caller.get(w.a).is_ok() { w.a } else { h };
        let mut c = w.reg.cx();
        w.caller.close(&mut c, a).unwrap();
        let gone = c.take_gone();
        end_bindings_made_through(&mut c, &mut w.jobs, &gone);
        c.put_gone(gone);
        c.release_noted();
        assert_eq!(c.answer().gone_short(), 0);
    }
    while w.reg.cx().take_cleanup().is_some() {}
    std::mem::swap(&mut w.reg.sec, &mut *own);
    assert_eq!(w.reg.cx().live(), live - 12, "the replies' events went");
    assert_eq!(w.reg.cx().queued_bytes_scan(), base);
    w.reg.cx().obs_audit().unwrap();
}
