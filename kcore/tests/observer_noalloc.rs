//! WOB1 (KT9): notifying allocates nothing. The room of an observer is paid when it registers (a thread's admission; a binding's charge; a call's map
//! entry), so a mutation that wakes waiters, a handle removal that wakes the observers registered through it, the destruction of an object that
//! wakes all of its, a reply that wakes its call, and the ports a binding lists, make no allocation: a counting allocator over each, with the answer
//! given back (`recycle_notify`) as the kernel gives it back.

use abi::rights::Rights;
use abi::signals;
use abi::Handle;
use kcore::handle::HandleTable;
use kcore::ipc::*;
use kcore::observe::{CallStart, ObsKind, Via};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

thread_local! {
    static COUNT: Cell<usize> = const { Cell::new(0) };
}
struct Counting;
// SAFETY: forwards to the system allocator; the counter is per thread.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        COUNT.with(|c| c.set(c.get() + 1));
        System.alloc(l)
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        System.dealloc(p, l)
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 {
        COUNT.with(|c| c.set(c.get() + 1));
        System.realloc(p, l, n)
    }
}
#[global_allocator]
static A: Counting = Counting;

fn allocs() -> usize {
    COUNT.with(|c| c.get())
}

const MASK: u32 = 1 << 24;

struct Rig {
    reg: kcore::ipc::KOwned,
    t: HandleTable,
    event: Handle,
    port: Handle,
    chan: (Handle, Handle),
    /// The reply id of the call waiting on `chan.0` (thread 5), 0 before `register`.
    call: u64,
}

fn rig() -> Rig {
    let mut own_reg = kcore::ipc::KOwned::new();
    let mut reg = own_reg.cx();
    let mut t = HandleTable::new(64);
    let event = event_create(&mut reg, &mut t).unwrap();
    let port = port_create(&mut reg, &mut t).unwrap();
    let chan = channel_create(&mut reg, &mut t).unwrap();
    // a binding of the event to the port: the event's signal lists it, which notifies the port's observers
    port_bind(&mut reg, &t, port, event, u64::from(MASK), 7).unwrap();
    for th in 1..=8u64 {
        reg.obs_admit(th).unwrap();
    }
    Rig {
        reg: own_reg,
        t,
        event,
        port,
        chan,
        call: 0,
    }
}

fn via(t: &HandleTable, h: Handle) -> Via {
    Via {
        table: t.id(),
        handle: h.0,
    }
}

/// Register the observers the measured step will wake: two waiters on the event (one through each of two handles), a port's poller and a plain waiter on
/// the port, and a call on the channel's end.
fn register(r: &mut Rig, dup: Handle) {
    let (eo, po, co) = (
        r.t.get(r.event).unwrap().obj,
        r.t.get(r.port).unwrap().obj,
        r.t.get(r.chan.0).unwrap().obj,
    );
    let v = |h| via(&r.t, h);
    assert!(r
        .reg
        .cx()
        .obs_register(1, eo, ObsKind::Mask(MASK), v(r.event))
        .unwrap());
    assert!(r
        .reg
        .cx()
        .obs_register(2, eo, ObsKind::Mask(MASK), v(dup))
        .unwrap());
    assert!(r
        .reg
        .cx()
        .obs_register(3, po, ObsKind::Poller(signals::READABLE), v(r.port))
        .unwrap());
    assert!(r
        .reg
        .cx()
        .obs_register(4, po, ObsKind::Mask(signals::READABLE), v(r.port))
        .unwrap());
    // (a call by thread 5: its request queued on the peer, its record made and its wait registered in the one take; an earlier call of the rig's ends first)
    let mut jobs = kcore::job::Jobs::new();
    if r.call != 0 {
        let mut c = r.reg.cx();
        kcore::ipc::call_end(&mut c.view(), co, r.call, &mut jobs);
    }
    let rec = r.reg.cx().obs_rec_of(5).unwrap();
    let start = CallStart {
        tid: 5,
        call_no: 1,
        rec: Some(rec),
        via: via(&r.t, r.chan.0),
    };
    r.call = channel_write_from(
        &mut r.reg.cx(),
        &mut r.t,
        r.chan.0,
        b"ask",
        &[],
        &mut jobs,
        Some(start),
    )
    .unwrap();
    // (the server's read of the request, so the call's record is `Read`: only then does a reply find it)
    channel_read_in(&mut r.reg.cx(), &mut r.t, r.chan.1, 64, 0, &mut jobs).unwrap();
    assert_eq!(r.reg.cx().obs_len(), 5);
}

/// The server's reply to the rig's call (by its id, on the call's peer end).
fn reply(r: &mut Rig) -> Result<(), abi::status::Status> {
    let mut jobs = kcore::job::Jobs::new();
    channel_reply_in(
        &mut r.reg.cx(),
        &mut r.t,
        r.chan.1,
        r.call,
        b"reply",
        &[],
        &mut jobs,
        &mut |_, _| {},
    )
}

/// What the same reply allocates when its call has no waiter registered (the call made with no observer record): the wake's own allocation is the difference.
fn reply_allocs_without_a_waiter() -> usize {
    let mut r = rig();
    let mut jobs = kcore::job::Jobs::new();
    let start = CallStart {
        tid: 5,
        call_no: 1,
        rec: None,
        via: via(&r.t, r.chan.0),
    };
    r.call = channel_write_from(
        &mut r.reg.cx(),
        &mut r.t,
        r.chan.0,
        b"ask",
        &[],
        &mut jobs,
        Some(start),
    )
    .unwrap();
    channel_read_in(&mut r.reg.cx(), &mut r.t, r.chan.1, 64, 0, &mut jobs).unwrap();
    let (res, n) = count(|| reply(&mut r));
    res.unwrap();
    n
}

/// Count what `f` allocates.
fn count<R>(f: impl FnOnce() -> R) -> (R, usize) {
    let before = allocs();
    let r = f();
    (r, allocs() - before)
}

#[test]
fn a_mutation_that_wakes_observers_and_lists_a_binding_allocates_nothing() {
    let mut r = rig();
    let dup =
        r.t.duplicate(&mut r.reg.cx(), r.event, Rights::SAME)
            .unwrap();
    // one cycle first: the answer's room and the tables settle at their sizes
    register(&mut r, dup);
    object_signal(&mut r.reg.cx(), &r.t, r.event, 0, MASK).unwrap();
    let n = r.reg.cx().take_notify();
    r.reg.cx().recycle_notify(n);
    object_signal(&mut r.reg.cx(), &r.t, r.event, MASK, 0).unwrap();
    // (poll the binding off the port's list and clear the answer, as the first cycle left them)
    let _ = port_poll(&mut r.reg.cx(), &r.t, r.port);
    let n = r.reg.cx().take_notify();
    r.reg.cx().recycle_notify(n);
    for th in 1..=8 {
        r.reg.cx().obs_forget(th);
    }
    register(&mut r, dup);
    // the signal wakes both event waiters and lists the binding, which wakes the port's poller and its plain waiter
    let (res, a) = count(|| object_signal(&mut r.reg.cx(), &r.t, r.event, 0, MASK));
    res.unwrap();
    assert_eq!(a, 0, "a signal that wakes four waiters allocated {a} times");
    let (n, a) = count(|| r.reg.cx().take_notify());
    assert_eq!(a, 0, "taking the answer allocated");
    let mut woke: Vec<u64> = n.threads.iter().copied().collect();
    woke.sort();
    assert_eq!(
        woke,
        vec![1, 2, 3, 4],
        "(the call is not woken by a signal)"
    );
    assert_eq!(n.ports.len(), 1, "the port whose list changed");
    let ((), a) = count(|| r.reg.cx().recycle_notify(n));
    assert_eq!(a, 0);
    r.reg.cx().obs_audit().unwrap();
}

#[test]
fn a_handle_removal_a_reply_and_a_destruction_allocate_nothing() {
    let mut r = rig();
    let dup =
        r.t.duplicate(&mut r.reg.cx(), r.event, Rights::SAME)
            .unwrap();
    register(&mut r, dup);
    let n = r.reg.cx().take_notify();
    r.reg.cx().recycle_notify(n);
    // the reply of the call: its caller is woken through the end's map (the reply's own staging allocates the message; the wake adds nothing to it)
    let (woken, with) = count(|| reply(&mut r));
    woken.unwrap();
    assert_eq!(
        with,
        reply_allocs_without_a_waiter(),
        "the reply's wake allocated"
    );
    let n = r.reg.cx().take_notify();
    assert_eq!(n.threads.iter().copied().collect::<Vec<_>>(), vec![5]);
    r.reg.cx().recycle_notify(n);
    // a handle removed wakes only the waiter registered through it (an object no port binds: the removal's own note for the bindings made through
    // the handle is the registry's, and logs only for a bound object)
    let e3 = event_create(&mut r.reg.cx(), &mut r.t).unwrap();
    let e3d = r.t.duplicate(&mut r.reg.cx(), e3, Rights::SAME).unwrap();
    let e3o = r.t.get(e3).unwrap().obj;
    assert!(r
        .reg
        .cx()
        .obs_register(6, e3o, ObsKind::Mask(MASK), via(&r.t, e3))
        .unwrap());
    assert!(r
        .reg
        .cx()
        .obs_register(7, e3o, ObsKind::Mask(MASK), via(&r.t, e3d))
        .unwrap());
    let (_, a) = count(|| r.reg.cx().handle_gone(e3o, r.t.id(), e3d.0));
    assert_eq!(a, 0, "a handle removal's wake allocated");
    let n = r.reg.cx().take_notify();
    assert_eq!(n.threads.iter().copied().collect::<Vec<_>>(), vec![7]);
    r.reg.cx().recycle_notify(n);
    assert!(
        r.reg.cx().obs_registration(6).is_some(),
        "the other handle's waiter stays"
    );
    assert!(r.reg.cx().obs_forget(6));
    // the destruction of the event wakes the rest of its observers (the last handle and the binding's reference are released by the table)
    let (_, a) = count(|| r.t.close(&mut r.reg.cx(), r.event));
    // (the release of the last reference may use the registry's own work list, which grows once; the wake is what is measured: the answer is a
    // second round of the same, after this one has sized it)
    let _ = a;
    let n = r.reg.cx().take_notify();
    assert!(
        n.threads.contains(&1),
        "the event's last observer was woken"
    );
    r.reg.cx().recycle_notify(n);
    r.reg.cx().obs_audit().unwrap();
    // a second object destroyed with observers on it, with everything warmed: the wake and the removal of its bindings allocate nothing
    let e2 = event_create(&mut r.reg.cx(), &mut r.t).unwrap();
    let e2o = r.t.get(e2).unwrap().obj;
    port_bind(&mut r.reg.cx(), &r.t, r.port, e2, u64::from(MASK), 8).unwrap();
    assert!(r
        .reg
        .cx()
        .obs_register(6, e2o, ObsKind::Mask(MASK), via(&r.t, e2))
        .unwrap());
    assert!(r
        .reg
        .cx()
        .obs_register(7, e2o, ObsKind::Mask(1 << 25), via(&r.t, e2))
        .unwrap());
    let ((), a) = count(|| {
        r.reg.cx().handle_gone(e2o, 0, 0); // (no such handle: nobody woken)
        r.reg.cx().settle(e2o);
    });
    assert_eq!(a, 0);
    let n = r.reg.cx().take_notify();
    assert!(n.threads.is_empty());
    r.reg.cx().recycle_notify(n);
    let (_, a) = count(|| r.t.close(&mut r.reg.cx(), e2));
    assert_eq!(
        a, 0,
        "the destruction of an object with two observers and a binding allocated {a} times"
    );
    let n = r.reg.cx().take_notify();
    let mut woke: Vec<u64> = n.threads.iter().copied().collect();
    woke.sort();
    assert_eq!(
        woke,
        vec![6, 7],
        "both observers of a destroyed object are woken"
    );
    r.reg.cx().recycle_notify(n);
    r.reg.cx().obs_audit().unwrap();
}

#[test]
fn a_section_that_starts_while_an_answer_is_out_loses_nothing() {
    let mut r = rig();
    let dup =
        r.t.duplicate(&mut r.reg.cx(), r.event, Rights::SAME)
            .unwrap();
    register(&mut r, dup);
    object_signal(&mut r.reg.cx(), &r.t, r.event, 0, MASK).unwrap();
    // the first answer is out (its wakes not yet made); another section changes things and takes its own
    let first = r.reg.cx().take_notify();
    reply(&mut r).unwrap();
    let second = r.reg.cx().take_notify();
    assert_eq!(second.threads.iter().copied().collect::<Vec<_>>(), vec![5]);
    assert_eq!(first.threads.len(), 4);
    r.reg.cx().recycle_notify(first);
    r.reg.cx().recycle_notify(second);
    assert_eq!(r.reg.cx().obs_lost(), 0);
    r.reg.cx().obs_audit().unwrap();
}

#[test]
fn more_answers_out_than_eight_lose_nothing_and_a_second_reply_stays_counted() {
    let mut r = rig();
    let mut out = Vec::new();
    for _ in 0..12 {
        out.push(r.reg.cx().take_notify());
    }
    object_signal(&mut r.reg.cx(), &r.t, r.event, 0, MASK).unwrap();
    assert_eq!(r.reg.cx().obs_lost(), 0);
    for n in out {
        r.reg.cx().recycle_notify(n);
    }
    let n = r.reg.cx().take_notify();
    r.reg.cx().recycle_notify(n);
    // (the signal goes down again: a registration whose predicate already holds is not made, OSP4 review finding 4)
    object_signal(&mut r.reg.cx(), &r.t, r.event, MASK, 0).unwrap();
    let n = r.reg.cx().take_notify();
    r.reg.cx().recycle_notify(n);
    // a reply is staged in the call's record, and a second to the same call is refused (CALLER_GONE): the record holds one
    let dup =
        r.t.duplicate(&mut r.reg.cx(), r.event, Rights::SAME)
            .unwrap();
    register(&mut r, dup);
    let co = r.t.get(r.chan.0).unwrap().obj;
    reply(&mut r).unwrap();
    assert!(r.reg.cx().obs_call_replied(co, r.call));
    assert_eq!(reply(&mut r).err(), Some(abi::status::Status::CallerGone));
    r.reg.cx().obs_audit().unwrap();
}
