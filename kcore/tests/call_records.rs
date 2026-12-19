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
    let base = w.reg.cx().meter();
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
        w.reg.cx().meter(),
        base,
        "everything charged was given back"
    );
    w.reg.cx().obs_audit().unwrap();
}

/// A reply to a call that has ended is CALLER_GONE, its handles are closed, nothing is queued at either end, and nothing stays charged.
#[test]
fn a_late_reply_is_caller_gone_with_its_handles_closed_and_nothing_queued() {
    let mut w = world();
    let base = w.reg.cx().meter();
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
    assert_eq!(w.reg.cx().meter(), base, "nothing stays charged");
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
