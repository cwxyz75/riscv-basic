//! The blocking syscalls: `object_wait`, `port_wait`, `futex_wait`, `channel_call`.

use super::*;
use kcore::observe::{ObsKind, Via};
use kcore::pifutex::Owner;

/// The signal word of `h` in the calling process (0 if it names nothing). Interrupts off.
pub(super) fn signals_now(h: Handle) -> Result<u32, Status> {
    with_state(|s| {
        let pid = s.pid_of(thread::current()).ok_or(Status::BadState)?;
        let p = s.procs.get(&pid).ok_or(Status::BadState)?;
        ipc::signals_of(&s.reg, &p.handles, h)
    })
}

/// Register `thread` as an observer of the object the calling process's handle `h` names, waiting for any of `mask` (just before it sleeps; interrupts off,
/// lock held, after the predicate was found false and the thread prepared to block: PK1). The registration is made **through** the handle (the table's identity
/// and the handle's value), so that the handle's removal wakes this waiter and no other's. A handle that names nothing has no registration (its wait ended
/// already: the predicate was true). Whether the thread is registered or needs no registration (false: no room, `thread::wait_deadline_registered` polls).
pub(super) fn register_wait(thread: Tid, h: Handle, mask: u32) -> thread::Registered {
    register_wait_kind(thread, h, ObsKind::Mask(mask))
}

/// `register_wait` for a thread in `port_wait` or `port_wait_many`: it polls the port when it wakes, so the port wakes one such waiter at a time and relies on the
/// poll to pass the wake on (L21b). Any other wait on a port (`object_wait` on its READABLE) is released with the rest and takes no baton.
pub(super) fn register_poll_wait(thread: Tid, h: Handle) -> thread::Registered {
    register_wait_kind(thread, h, ObsKind::Poller(abi::signals::READABLE))
}

/// The port the calling process's handle `h` names (None when it names no port).
fn port_obj_of(h: Handle) -> Option<kcore::object::ObjId> {
    locked_state(|s| {
        let pid = caller_pid(s).ok()?;
        let p = s.procs.get(&pid)?;
        ipc::resolve(
            &s.reg,
            &p.handles,
            h,
            Some(abi::info::kind::PORT),
            abi::rights::Rights::NONE,
        )
        .ok()
        .map(|r| r.id)
    })
}

/// The port `obj`, settled again so that the waiters behind a woken poller are looked at: a thread woken by the baton that cannot poll (a bad buffer, a handle that
/// went, even this thread's own) must still pass it on (L21b). By the port's identity, not through a handle: the handle may be gone by now.
pub(super) fn touch_port_obj(obj: kcore::object::ObjId) {
    locked_state(|s| {
        if ipc::is_kind(&s.objs(), obj, abi::info::kind::PORT) {
            s.objs().settle_port(obj);
        }
    });
}

/// An R point of the blocking calls (T177): make the calling thread known to the observers, with room for everything it can register or be woken by.
/// Idempotent; no memory is `NoMemory` and nothing has changed.
pub(super) fn admit_caller() -> Result<(), ReplyErr> {
    locked_state(|s| {
        let me = thread::current();
        if thread::obs_rec(me).is_some() {
            return Ok(());
        }
        let rec = s.objs().obs_admit(me).map_err(|_| Status::NoMemory)?;
        // (OSP4 part 3: the record cached in the thread's own, for the hot calls' registrations, `user::hot`, and for the registrations here: ORG2 (K22)
        // keeps no map from a thread to its record; the section that admits writes it)
        thread::set_obs_rec(me, Some(rec));
        Ok(())
    })
    .map_err(|e| (e, None, None))
}

/// The registration of thread `me`'s wait goes (it was woken another way, or its wait ended): its record from its own thread record (no map, ORG2).
fn forget_wait(me: Tid) {
    if let Some(rec) = thread::obs_rec(me) {
        locked_state(|s| s.objs().obs_forget_rec(rec));
    }
}

fn register_wait_kind(thread: Tid, h: Handle, kind: ObsKind) -> thread::Registered {
    // (a thread admitted before it waits: `admit_caller`, an R point of every blocking call)
    let Some(rec) = thread::obs_rec(thread) else {
        debug_assert!(false, "a thread registers only after it is admitted");
        return thread::Registered::Poll;
    };
    with_state(|s| {
        let Some(pid) = s.pid_of(thread) else {
            return thread::Registered::Yes;
        };
        let Some(p) = s.procs.get(&pid) else {
            return thread::Registered::Yes;
        };
        let via = Via {
            table: kcore::hview::Lookup::id(&*p.handles),
            handle: h.0,
        };
        match ipc::resolve(&s.reg, &p.handles, h, None, abi::rights::Rights::NONE).map(|r| r.id) {
            // (a port's READABLE follows what it binds: its own stored word does, kept by every binding's settle)
            Ok(obj) => match kcore::ipc::Kobjs::new(&mut s.reg, &mut s.sec)
                .obs_register_rec(rec, obj, kind, via)
            {
                Ok(true) => thread::Registered::Yes,
                // (the predicate holds already, or the object went: the look is made again, no sleep)
                Ok(false) => thread::Registered::Met,
                Err(_) => thread::Registered::Poll,
            },
            Err(_) => thread::Registered::Yes,
        }
    })
}

/// Register `thread` to wait for the reply with `txid` on the channel end the calling process's handle `h` names (a `channel_call`, L21d): woken by that
/// reply (found through the end's map, not by a look at its queue) or by the peer going. Whether it is registered (false: no room for the map's entry).
pub(super) fn register_call_wait(thread: Tid, h: Handle, txid: u32) -> thread::Registered {
    register_wait_kind(thread, h, ObsKind::Call(txid))
}

/// The calling process alone, for a `ksys` function that touches no memory and no ledger (T304: no address space, none of the memory locks).
fn in_process<R>(f: impl FnOnce(&mut UserState, u64) -> Result<R, Status>) -> Result<R, ReplyErr> {
    locked_state(|s| {
        let me = caller_pid(s)?;
        f(s, me)
    })
    .map_err(|e| (e, None, None))
}

/// The calling process, its address space and the machine's memory (`AS`, then a family at a time, the ledger's gate, `FRAME`: a call's session, T305 B),
/// for a `ksys` function that copies user memory (interrupts off, lock held).
fn in_process_mem<R>(
    f: impl FnOnce(
        &mut UserState,
        &mut dyn kcore::usercopy::SpaceAt,
        &mut dyn MemAccess<kmem::DirectMap>,
        u64,
    ) -> Result<R, Status>,
) -> Result<R, ReplyErr> {
    locked_state(|s| {
        let me = caller_pid(s)?;
        let _ht = super::htlocks::TableLocks::one(s, me); // (the caller's table, for the calls that move handles: `HT` before `AS`)
                                                          // (the caller's address space, taken at each reach of its memory: after the object locks, before the memory locks, OSP4 part 2)
        let mut own = AsLocks::one(s, me);
        if !own.holds(me) {
            return Err(Status::BadState);
        }
        let mut mem = crate::vmofam::Session::call();
        f(s, &mut *own, &mut mem, me)
    })
    .map_err(|e| (e, None, None))
}

/// `in_process_mem` for a call that only looks its caller's handles up (the table's `HT` is not taken: no copy is made under it).
fn in_process_mem_no_table<R>(
    f: impl FnOnce(
        &mut UserState,
        &mut dyn kcore::usercopy::SpaceAt,
        &mut dyn MemAccess<kmem::DirectMap>,
        u64,
    ) -> Result<R, Status>,
) -> Result<R, ReplyErr> {
    locked_state(|s| {
        let me = caller_pid(s)?;
        // (the caller's address space, taken at each reach of its memory: after the object locks, before the memory locks, OSP4 part 2)
        let mut own = AsLocks::one(s, me);
        if !own.holds(me) {
            return Err(Status::BadState);
        }
        let mut mem = crate::vmofam::Session::call();
        f(s, &mut *own, &mut mem, me)
    })
    .map_err(|e| (e, None, None))
}

pub(super) fn object_wait(a: [u64; 6]) -> Reply {
    let w = in_process(|s, me| ksys::object_wait_check(s, me, a))?;
    let (h, mask, deadline) = (w.handle, w.mask, w.deadline);
    if deadline != 0 {
        admit_caller()?;
        // A handle that stops naming anything ends the wait (the report below then says so).
        let me = thread::current();
        // The signal word that ended the wait, read under the lock in the same step that decided it: another thread may clear the signal
        // (an `interrupt_ack`, a read) once the lock is let go, and a wait whose condition held must not then report TIMED_OUT before
        // its deadline (SYSCALLS.md: TIMED_OUT only when the deadline arrived first).
        let mut met: Option<u32> = None;
        thread::wait_deadline_registered(
            || {
                met = None;
                if killed_now().is_some() || interrupted_now() {
                    return true;
                }
                match signals_now(h) {
                    Ok(s) if s & mask != 0 => {
                        met = Some(s);
                        true
                    }
                    Ok(_) => false,
                    Err(_) => true,
                }
            },
            || register_wait(me, h, mask),
            deadline,
        );
        forget_wait(me);
        if let Some(s) = met {
            return ksys::object_wait_report(Ok(s), &w, take_interrupt);
        }
    }
    // The handle may have gone while we slept: BAD_HANDLE, not a wait that quietly times out.
    let seen = crate::bkl::section(|| signals_now(h));
    ksys::object_wait_report(seen, &w, take_interrupt)
}

/// The futex buckets (L14): `max(64, next_pow2(16 * harts))` locks of class `Futex` (OD298), made once at boot (`init_futex_buckets`, after the harts are
/// counted), a key to its bucket by hash. A bucket's lock is taken alone, except by `futex_requeue` (OF4), which holds two, the lower index first (the
/// lock's instance is the bucket's index, and the checker admits two of the class only in ascending order). The count of requeues that moved a sleeper
/// is beside them: a sleeper that looks for itself after one reads it (`kcore::futex`).
pub(super) struct KBuckets {
    locks: &'static [klock::Spin<kcore::futex::Futexes, crate::bkl::Machine>],
    epoch: kcore::sync::AtomicU64,
}

/// The table, once `init_futex_buckets` has made it (a leaked allocation: it lives as long as the kernel).
static FUTEX: core::sync::atomic::AtomicPtr<KBuckets> =
    core::sync::atomic::AtomicPtr::new(core::ptr::null_mut());

/// Make the buckets for a machine of `harts` harts (boot, once, before any thread can wait on a futex: the boot hart, with the harts started and the
/// heap up). The allocation is the boot's: a machine without the memory for it does not start.
#[allow(clippy::large_stack_frames)]
// KT13: boot or test only, on a stack nothing else is under (a bucket is built on the stack and moved into the table)
#[cold]
#[inline(never)]
pub(super) fn init_futex_buckets(harts: usize) {
    let n = kcore::futex::buckets_for(harts);
    let mut locks = alloc::vec::Vec::with_capacity(n);
    for i in 0..n as u32 {
        locks.push(klock::Spin::new(
            klock::Class::Futex,
            i,
            kcore::futex::Futexes::at(i),
        ));
    }
    let table = alloc::boxed::Box::leak(alloc::boxed::Box::new(KBuckets {
        locks: alloc::vec::Vec::leak(locks),
        epoch: kcore::sync::AtomicU64::new(0),
    }));
    let was = FUTEX.swap(table, Ordering::AcqRel);
    assert!(was.is_null(), "the futex buckets are made once");
}

impl kcore::futex::Buckets for &'static KBuckets {
    fn count(&self) -> usize {
        self.locks.len()
    }

    #[allow(clippy::indexing_slicing)] // INVARIANT: the table asks for b < count(), the slice's length
    fn with<R>(&self, b: usize, f: impl FnOnce(&mut kcore::futex::Futexes) -> R) -> R {
        f(&mut self.locks[b].lock())
    }

    fn requeue_epoch(&self) -> &kcore::sync::AtomicU64 {
        &self.epoch
    }
}

/// The futex table (`kcore::futex::FutexTable` over the bucket locks). Callable with interrupts on or off, with or without the big kernel
/// lock: each operation takes one bucket's lock.
pub(super) fn futex_table() -> kcore::futex::FutexTable<&'static KBuckets> {
    let p = FUTEX.load(Ordering::Acquire);
    assert!(!p.is_null(), "the futex buckets are made at boot");
    // SAFETY: `p` is the leaked box `init_futex_buckets` stored (never freed, never replaced), published by the swap's release.
    kcore::futex::FutexTable::new(unsafe { &*p })
}

/// `futex_wait(addr, expected, deadline, flags, bitset)` (S7b, SYSCALLS.md): sleep on the 32-bit word at `addr`
/// if it still equals `expected`. The big kernel lock is held only to translate the word and to queue; the sleep holds nothing (L14). The
/// word is read again under the key's bucket lock, with no memory lock held, and the thread is queued in the same step, so a wake that
/// follows a user-mode store (it takes the same bucket lock) is never lost. A requeue may move the sleeper to another futex: it keeps the
/// `mark` the queueing returned, by which the table finds it again (`FutexTable::still_queued`).
pub(super) fn futex_wait(a: [u64; 6]) -> Reply {
    let who = thread::current() as u64;
    let deadline = a[2];
    let (key, mark) = match locked_state(|s| -> Result<ksys::FutexCheck, Status> {
        let me = caller_pid(s)?;
        let mut own = AsLocks::one(s, me);
        let w = {
            let mut mem = crate::vmofam::Session::call();
            ksys::futex_wait_resolve(s, &mut own, &mut mem, me, (a, futex_table().bucket_count()))?
        }; // (the memory locks are let go: `FUTEX` is before them in the order)
        Ok(ksys::futex_wait_enqueue(
            &futex_table(),
            &kmem::DirectMap,
            me,
            who,
            &w,
        ))
    }) {
        Ok(ksys::FutexCheck::Sleep { key, mark }) => (key, mark),
        Ok(ksys::FutexCheck::Done(status)) => return fail(status),
        Err(e) => return fail(e),
    };
    // sleep until woken (removed from the table), killed, or the deadline: not on the global queue,
    // only `futex_wake` and a kill wake this thread (by id)
    thread::wait_deadline_futex(
        || {
            killed_now().is_some()
                || interrupted_now()
                || !futex_table().still_queued(key, mark, who)
        },
        deadline,
    );
    // still in the table: the deadline (or a kill) ended the wait: leave it
    crate::bkl::section(|| ksys::futex_wait_report(&futex_table(), key, mark, who, take_interrupt))
}

fn pi_status(e: kcore::pifutex::PiError) -> Status {
    match e {
        kcore::pifutex::PiError::BadState => Status::BadState,
        kcore::pifutex::PiError::NotOwner => Status::AccessDenied,
        kcore::pifutex::PiError::NoMemory => Status::NoMemory,
        // (the word changed under the call every time it looked: another hart keeps storing to it, SYSCALLS.md)
        kcore::pifutex::PiError::Unsettled => Status::ShouldWait,
    }
}

/// Is thread `t` a live thread that may own the PI futex `key` that a thread of process `me` locks? A private futex's owner is a thread of `me`. A shared
/// one's is a thread of a process that maps the word **writable** (OF4: the word is a lock the processes that write it share; a thread of one that
/// could not write it is not lent a priority by it), asked of that process's space, which the call holds beside its own (T335 slice D: the pair of
/// `pi_lock_section`). An owner in a process whose space is not held is `Recheck`: the call starts again holding that one.
fn pi_owner_live(s: &UserState, held: &ksys::Spaces, t: Tid, me: u64, key: Key) -> Owner {
    match key {
        Key::Private { .. } => (s.pid_of(t) == Some(me)).into(),
        Key::Shared { vmo, offset } => match s.pid_of(t) {
            None => Owner::Gone,
            Some(p) if held.holds(p) => ksys::futex_pi_maps_shared(held.get(p), vmo, offset).into(),
            Some(_) => Owner::Recheck,
        },
    }
}

/// The lock word of a PI futex, resolved for writing and made resident (the caller holds the big lock and the `AS` lock or locks; a frame of its own: the memory
/// locks' guards are let go on return, `FUTEX` is before them, and the caller stays within the frame budget).
#[inline(never)]
fn pi_resolve(
    (s, held): (&UserState, &mut ksys::Spaces),
    me: u64,
    addr: u64,
    flags: u64,
    lock: bool,
) -> Result<ksys::PiWord, Status> {
    let mut mem = crate::vmofam::Session::call();
    ksys::futex_pi_resolve(s, held, &mut mem, me, addr, flags, lock)
}

/// What the lock step of `futex_lock_pi` did.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PiStep {
    /// `Some(true)` acquired, `Some(false)` queued, `None` a poll that would have had to wait.
    Done(Option<bool>),
    /// The word names thread `t`, of a process whose space the step does not hold: nothing changed; start again holding its space.
    Recheck(Tid),
}

/// The lock step of `futex_lock_pi`, under the key's bucket lock and the donation graph's.
#[inline(never)]
fn pi_lock_step(
    (s, held): (&UserState, &ksys::Spaces),
    me: u64,
    w: &ksys::PiWord,
    who: Tid,
    deadline: u64,
) -> Result<PiStep, Status> {
    let word = kmem::PhysWord(w.pa);
    let key = w.key;
    let live = |t: Tid| pi_owner_live(s, held, t, me, key);
    let r = futex_table().with_key(key, |f| {
        let r = thread::pi_op(|d, sink| {
            match f.pi.lock(d, &word, key, who, live, deadline != 0, sink) {
                Ok(kcore::pifutex::Lock::Acquired) => Ok(PiStep::Done(Some(true))),
                Ok(kcore::pifutex::Lock::WouldBlock) => Ok(PiStep::Done(None)),
                Ok(kcore::pifutex::Lock::Blocked) => Ok(PiStep::Done(Some(false))),
                Ok(kcore::pifutex::Lock::Recheck(t)) => Ok(PiStep::Recheck(t)),
                Err(e) => Err(e),
            }
        });
        // (waiters the call ended because the word and the record had come apart: woken with the bucket lock held)
        f.pi.drain_wake_into(thread::wake_many_quiet);
        r
    });
    match r {
        Ok(outcome) => Ok(outcome),
        Err(e) => Err(pi_status(e)),
    }
}

/// The unlock step of `futex_unlock_pi`.
#[inline(never)]
fn pi_unlock_step(w: &ksys::PiWord, who: Tid) -> Result<(), Status> {
    let word = kmem::PhysWord(w.pa);
    let key = w.key;
    let r = futex_table().with_key(key, |f| {
        let r = thread::pi_op(|d, sink| match f.pi.unlock(d, &word, key, who, sink) {
            Ok(kcore::pifutex::Unlock::Handed { to }) => {
                // (the wake is issued with the bucket lock held, as `futex_wake` does)
                thread::wake_many_quiet(&[to]);
                Ok(())
            }
            Ok(kcore::pifutex::Unlock::Free) => Ok(()),
            Err(e) => Err(e),
        });
        f.pi.drain_wake_into(thread::wake_many_quiet);
        r
    });
    r.map_err(pi_status)
}

/// `futex_lock_pi`'s section under the big lock (a frame of its own: KT13): the word translated (for writing), then the lock step. A private futex's
/// owner is a thread of the caller's process: the caller's space alone. A shared one's may be a thread of another process, whose mapping of the word
/// the step asks about (F5): the word's owner is read first through the caller's space, then the caller's space and the owner's process's are held as
/// a pair, ascending (T335 slice D, SCHED-SMP-SPEC amendment of 2026-12-04 (a)); if under the bucket lock the word names an owner of a third process,
/// the step changes nothing and the call starts again with that one; the `ksys::PI_RECHECKS`th such recheck answers RETRY (`ksys::pi_lock_rechecking`).
#[inline(never)]
fn pi_lock_section(
    s: &mut UserState,
    a: [u64; 6],
    who: Tid,
) -> Result<(Key, Option<bool>), Status> {
    let me = caller_pid(s)?;
    if a[2] & abi::futex_flags::SHARED == 0 {
        // (a private futex's owner is asked of the caller's process only: never a recheck)
        return match pi_lock_pair(s, (me, None), a, who)? {
            (key, PiStep::Done(o)) => Ok((key, o)),
            (_, PiStep::Recheck(_)) => Err(Status::BadState),
        };
    }
    pi_lock_shared(s, me, a, who)
}

/// `pi_lock_section` of a shared futex: the owner read first, then the pair, the `ksys::PI_RECHECKS`th recheck answers RETRY (a frame of its own: KT13).
#[inline(never)]
fn pi_lock_shared(
    s: &mut UserState,
    me: u64,
    a: [u64; 6],
    who: Tid,
) -> Result<(Key, Option<bool>), Status> {
    let owner = pi_owner_now(s, me, a)?;
    ksys::pi_lock_rechecking(owner, |o| {
        Ok(match pi_lock_pair(s, (me, o), a, who)? {
            (key, PiStep::Done(x)) => ksys::PiTry::Done((key, x)),
            (_, PiStep::Recheck(t)) => ksys::PiTry::Recheck(s.pid_of(t)),
        })
    })
}

/// One try of a shared PI futex's lock: the caller's space and the owner's process's (`None`: the caller's alone) held as a pair, ascending, then the
/// step (a frame of its own: KT13).
#[inline(never)]
fn pi_lock_pair(
    s: &UserState,
    (me, owner): (u64, Option<u64>),
    a: [u64; 6],
    who: Tid,
) -> Result<(Key, PiStep), Status> {
    let mut held = AsLocks::pair(s, me, owner.unwrap_or(me));
    pi_lock_held((s, &mut held), me, a, who)
}

/// The process of the thread a shared PI futex's word names now (`None`: the word is free, poisoned or names no live thread), read through the caller's
/// space alone before the pair is taken (a frame of its own: KT13).
#[inline(never)]
fn pi_owner_now(s: &UserState, me: u64, a: [u64; 6]) -> Result<Option<u64>, Status> {
    let mut own = AsLocks::one(s, me);
    let w = pi_resolve((s, &mut own), me, a[0], a[2], true)?;
    let v = kcore::pifutex::Word::load(&kmem::PhysWord(w.pa));
    Ok(match v & kcore::pifutex::OWNER_MASK {
        0 => None,
        t => s.pid_of(t),
    })
}

/// `pi_lock_section` once the spaces are held (a frame of its own: KT13).
#[inline(never)]
fn pi_lock_held(
    (s, held): (&UserState, &mut ksys::Spaces),
    me: u64,
    a: [u64; 6],
    who: Tid,
) -> Result<(Key, PiStep), Status> {
    let w = pi_resolve((s, &mut *held), me, a[0], a[2], true)?;
    let outcome = pi_lock_step((s, &*held), me, &w, who, a[1])?;
    Ok((w.key, outcome))
}

/// `futex_lock_pi(addr, deadline, flags)` (L23, SYSCALLS.md): own the lock word at `addr`, or wait for it while lending the caller's priority to its owner.
/// With SHARED the futex is the VMO and the offset: the owner is then a thread of any process that maps the word writable (the one that wrote its id into it).
pub(super) fn futex_lock_pi(a: [u64; 6]) -> Reply {
    let who = thread::current();
    let deadline = a[1];
    // under the big lock: translate the word (for writing), then, under its bucket lock and the donation graph's, take it, queue, or (a poll)
    // find it held. A poll is decided here and nothing is queued, so a hand-over cannot land between a queue and a cancel.
    let step = locked_state(|s| pi_lock_section(s, a, who)).map_err(|e| (e, None, None))?;
    let (key, acquired) = step;
    match acquired {
        Some(true) => return Ok((None, None)),
        None => return fail(Status::TimedOut),
        Some(false) => {}
    }
    thread::wait_deadline_futex(
        || {
            killed_now().is_some()
                || interrupted_now()
                || !futex_table().with_key(key, |f| f.pi.still_waiting(who))
        },
        deadline,
    );
    // how it ended: the owner handed the lock over or died (an outcome waits for us), or we give up (a deadline, a kill, an interrupt)
    let ended = locked_state(|s| pi_ended(s, who, a[0], key));
    match ended {
        Some(kcore::pifutex::Outcome::Granted) => Ok((None, None)),
        Some(kcore::pifutex::Outcome::Died) => fail(Status::BadState),
        None if take_interrupt() => fail(Status::Interrupted),
        None => fail(Status::TimedOut),
    }
}

/// How the wait of `who` on the PI futex `key` (the word at `addr`) ended, under the big lock; if it gives up, it leaves the queue, and the last to leave
/// clears the word's `WAITERS` bit (T258): the word is found first, **translated only**, under the caller's `AS` lock (the caller of a process that is
/// going finds none: the bit stays, and the owner's next unlock falls to the kernel once), and the bucket lock and the donation graph's come after it.
#[inline(never)]
fn pi_ended(s: &mut UserState, who: Tid, addr: u64, key: Key) -> Option<kcore::pifutex::Outcome> {
    let me = caller_pid(s).ok();
    let own = me.map(|m| AsLocks::one(s, m));
    let word = match (&own, me) {
        (Some(own), Some(me)) => {
            let mut mem = crate::vmofam::Session::local();
            // (the caller's space before the frames: `AS` comes first, OSP4 part 2)
            own.hold_before(&mut mem);
            ksys::futex_pi_peek(own, mem.mm(), me, addr, key)
        } // (the memory locks are let go: `FUTEX` is before them)
        _ => None,
    };
    let word = word.map(|w| kmem::PhysWord(w.pa));
    irq::off(|| {
        futex_table().with_key(key, |f| {
            if f.pi.still_waiting(who) {
                thread::pi_op(|d, sink| f.pi.cancel(d, who, word.as_ref(), sink));
                None
            } else {
                f.pi.take_outcome(who)
            }
        })
    })
}

/// `futex_unlock_pi(addr, flags)`: hand the lock to the waiter with the best effective priority (waking it), or free it.
pub(super) fn futex_unlock_pi(a: [u64; 6]) -> Reply {
    let who = thread::current();
    let addr = a[0];
    locked_state(|s| -> Reply {
        let me = caller_pid(s).map_err(|e| (e, None, None))?;
        let mut own = AsLocks::one(s, me);
        let w = pi_resolve((s, &mut own), me, addr, a[1], false).map_err(|e| (e, None, None))?;
        pi_unlock_step(&w, who)
            .map(|()| (None, None))
            .map_err(|e| (e, None, None))
    })
}

/// The lock word of the PI futex `key` that a thread of process `pid` owned, found for the poisoning at its end (the big lock and `pid`'s `AS` lock held; no
/// allocation unless the word's page must be faulted in, which only a private word's can need).
#[inline(never)]
fn pi_word_of(s: &UserState, own: &mut ksys::Spaces, pid: u64, key: Key) -> Option<ksys::PiWord> {
    // (a local session, so the memory locks are let go on return, before the bucket lock: a page of a pager's VMO that is not there is a need this thread,
    // which is leaving, does not wait for)
    let mut mem = crate::vmofam::Session::local();
    // (the owner's space before the frames: `AS` comes first, OSP4 part 2)
    own.hold_before(&mut mem);
    match key {
        // (T257: a lookup first, which allocates nothing; the full resolve, which may fault the page in and may be refused for want of
        // memory, only for a word whose page is not there: then the word is not poisoned, and the waiters still get OWNER_DIED from the record)
        Key::Private { addr, .. } => ksys::futex_pi_word_present(s, own, mem.mm(), pid, addr)
            .ok_or(Status::InvalidArgs)
            .or_else(|_| ksys::futex_pi_resolve(s, own, &mut mem, pid, addr, 0, false))
            .ok(),
        // a shared word is found through the dying owner's own process (its space alone: T335 slice D), by its writable mapping with the page
        // present, or else in the VMO, a page the VMO owns; nothing is faulted in or allocated. With neither, the word is not poisoned here, and the
        // next lock of it poisons it (`PiFutexes::lock` finds the owner not live)
        Key::Shared { vmo, offset } => {
            ksys::futex_pi_word_of_owner(own, &mut mem, pid, (vmo, offset))
        }
    }
}

/// One PI futex that dead thread `tid` of process `pid` owned, which `donor` waits for: the record ends under its bucket's lock (its waiters get
/// BAD_STATE), and the word is poisoned **inside the owner's `AS` region** (T258: the page cannot go between the lookup and the write; what the word says
/// now is read outside the bucket lock, the memory locks being after it).
#[inline(never)]
fn pi_owner_ended(s: &mut UserState, (tid, pid): (Tid, u64), donor: Tid, key: Key) {
    let mut own = AsLocks::one(s, pid);
    let word = pi_word_of(s, &mut own, pid, key);
    let value = word.map(|w| kcore::pifutex::Word::load(&kmem::PhysWord(w.pa)));
    let poison = futex_table().with_key(key, |f| {
        let p = thread::pi_op(|d, sink| f.pi.owner_died_one(d, (tid, donor), key, value, sink));
        f.pi.drain_wake_into(thread::wake_many_quiet);
        p
    });
    if let (true, Some(w)) = (poison, word) {
        // (a word found in the VMO, with no mapping, has its page written first: a write-out ends, a pager's page is dirty. The big lock and the
        // `AS` lock are held from the lookup to here, so the frame is the one looked up)
        ksys::futex_pi_word_poisoned(&mut crate::vmofam::Session::local(), &w);
        kcore::pifutex::PiFutexes::poison(&kmem::PhysWord(w.pa));
    }
}

/// A user thread has gone (big lock held): the PI futexes it owned that had waiters are poisoned (`OWNER_DIED`) and their waiters woken to report
/// BAD_STATE; and it leaves the donation graph. The futexes it owned are found through its donors (a waiter's edge names the futex it waits for), one at
/// a time and nothing collected; a thread nobody lends to is not looked up at all, and no bucket is visited for it (KSC3, PF1).
pub(super) fn pi_thread_gone(s: &mut UserState, tid: Tid, pid: u64) {
    // (no edge is made to or from it from here: a waiter that comes to a futex it owned meanwhile is refused, not stranded)
    thread::pi_leaving(tid);
    // (T70, hazard 7: each turn looks at the head of the donors' list with the nodes' locks alone and lets them go before `pi_owner_ended` takes the
    // address-space and bucket locks; a donor that left meanwhile is simply not found next time. A donor of a PI futex is ended by `owner_died_one`, which
    // revokes one that did not end; any other (a call's, a held-off fault's) is ended here, so the loop ends)
    while let Some((donor, kind)) =
        irq::off(|| thread::pi_op(|g, _| kcore::donate::first_donor(g, tid)))
    {
        match kind {
            kcore::donate::Kind::Pi(key) => pi_owner_ended(s, (tid, pid), donor, key),
            _ => irq::off(|| {
                thread::pi_op(|g, sink| {
                    kcore::donate::revoke_to(g, donor, tid, sink);
                })
            }),
        }
    }
    thread::pi_gone(tid);
}

/// `futex_wake(addr, count, flags, bitset)` of a private futex for the thread of process `pid`: wake up to `count` sleepers on `addr` that answer to the
/// bitset, oldest first, the wakes issued with the bucket lock held. Needs no big kernel lock (L14); interrupts off. The quiet path takes it for a private
/// wake (a bitset is read from the registers as the full path reads it; a SHARED wake, which needs the address space, takes the full path).
pub fn futex_wake(pid: u64, a: [u64; 6]) -> Reply {
    if pid == 0 {
        return fail(Status::BadState);
    }
    match ksys::futex_wake(&futex_table(), pid, a, thread::wake_many_quiet) {
        Ok(n) => Ok((Some(n as u64), None)),
        Err(e) => fail(e),
    }
}

/// The first half of `futex_wake` of either kind: the arguments and the futex they name (the big lock held, the caller's `AS` lock taken at the lookup's
/// reach; the memory locks of the lookup and the space are let go on return: `FUTEX` is before them). Its own frame: the space's record is not the caller's.
#[inline(never)]
fn wake_resolve(s: &UserState, me: u64, a: [u64; 6]) -> Result<(Key, ksys::WakeArgs), Status> {
    if !s.procs.contains_key(&me) {
        return Err(Status::BadState);
    }
    let own = AsLocks::one(s, me);
    let mut mem = crate::vmofam::Session::call();
    ksys::futex_wake_resolve(own.get(me), &mut mem, me, a)
}

/// `futex_wake` of either kind, in the full path: a SHARED wake finds the word's mapping in the caller's address space (which must be writable: OD151).
pub(super) fn futex_wake_full(a: [u64; 6]) -> Reply {
    locked_state(|s| -> Reply {
        let me = caller_pid(s).map_err(|e| (e, None, None))?;
        let (key, w) = wake_resolve(s, me, a).map_err(|e| (e, None, None))?;
        let n = ksys::futex_wake_keyed(&futex_table(), key, &w, thread::wake_many_quiet);
        Ok((Some(n as u64), None))
    })
}

/// The first half of `futex_requeue`: the arguments, the two futexes and the first word's frame.
#[inline(never)]
fn requeue_resolve(
    (s, own): (&UserState, &mut ksys::Spaces),
    me: u64,
    a: [u64; 6],
) -> Result<ksys::RequeueWord, Status> {
    let mut mem = crate::vmofam::Session::call();
    ksys::futex_requeue_resolve(s, own, &mut mem, me, a)
}

/// `futex_requeue(addr1, addr2, wake, requeue, expected, flags)` (OF4): if the word at `addr1` is still `expected`, wake up to `wake` of its sleepers and
/// move up to `requeue` of the rest to `addr2`, both buckets locked (in index order) for the whole step. Returns `(woken, requeued)`.
pub(super) fn futex_requeue(a: [u64; 6]) -> Reply {
    locked_state(|s| -> Reply {
        let me = caller_pid(s).map_err(|e| (e, None, None))?;
        let mut own = AsLocks::one(s, me);
        requeue_step((s, &mut own), me, a)
            .map(|(woken, moved)| (Some(woken as u64), Some(moved as u64)))
            .map_err(|e| (e, None, None))
    })
}

/// Both halves of `futex_requeue` in a frame of their own (the memory locks are let go between them: `FUTEX` is before them).
#[inline(never)]
fn requeue_step(
    (s, own): (&UserState, &mut ksys::Spaces),
    me: u64,
    a: [u64; 6],
) -> Result<(usize, usize), Status> {
    let w = requeue_resolve((s, own), me, a)?;
    ksys::futex_requeue(
        &futex_table(),
        &kmem::DirectMap,
        &w,
        thread::wake_many_quiet,
    )
}

/// Wake the threads a pager step ended the wait of, in batches: each batch is taken under the state lock and woken after it (the wake takes the
/// scheduler's locks, which come after it). A wake cannot be refused: class N.
pub(super) fn wake_pager_waiters() {
    loop {
        let mut batch = [0; 16];
        let n = any_state(|s| s.pagers.take_woken(&mut batch));
        let Some(w) = batch.get(..n).filter(|w| !w.is_empty()) else {
            return;
        };
        // (T324: `wake_ids` makes them with interrupts off for the whole of the section, so that a woken thread that preempts this one does so after it, not inside it, and
        // with no object lock held: a fault holds it, and lets it go for the wakes)
        super::wake::wake_ids(w);
    }
}

/// Wait for a page of a pager's VMO (MM9, KERNEL-V1-SPEC 4.5, PG1): register as a waiter (the request goes to the pager once per page), let go of every
/// lock, and sleep until the pager supplies the page, fails it, dies, or this thread is killed or interrupted. `Ok` when the page was supplied
/// (the caller tries again) or the wait was cut short by a kill or an interrupt (the return to user mode ends the process, or the access is
/// tried again); `Err` with the pager's status when the page cannot be had.
pub(super) fn pager_wait(need: kcore::aspace::PagerNeed, in_call: bool) -> Result<(), Status> {
    // (ASF1, OD291: not a pager's page but a bounded look that ran out of budget: a preemption point, then try again)
    if need.pager == kcore::aspace::LOOK_PAGER {
        // (a point only where a call has one: a fault makes no bounded look of this kind)
        if in_call {
            irq::window();
        }
        return Ok(());
    }
    // (T335 C: not a pager's page but a walk's fence: sleep until a walk has ended, then try again)
    if need.pager == kcore::aspace::FENCE_PAGER {
        // (a killed thread gives up: `channel_call` stops taking its reply again; the kill ends the thread on its way out)
        return if super::fence::wait(need) {
            Ok(())
        } else {
            Err(Status::BadState)
        };
    }
    let me = thread::current();
    // (the room for this thread's wait was made when it was: T248; a pager found dead while registering ends the others' waits too)
    let begun = any_state(|s| {
        let mut mem = crate::vmofam::Session::call();
        ksys::pager::pager_wait_begin(s, &mut mem, me, need)
    });
    wake_pager_waiters();
    begun?;
    // (the page came in since the call found it missing: nothing was registered)
    if !any_state(|s| s.pagers.waiting(me)) {
        return Ok(());
    }
    // (the request is in the pager's channel: its reader must see it, so what this fault's handling made is woken before the thread sleeps: a fault holds the lock)
    crate::bkl::flush_wakes();
    loop {
        // a request that did not fit in a full channel is tried again every 10 ms, by the waiters of that pager
        // (T324: a swap area's requests that were built and not written count too)
        let unsent =
            any_state(|s| s.pagers.has_unsent(need.pager) || s.swap.has_unsent(need.pager));
        let deadline = if unsent {
            thread::now_ns().saturating_add(10_000_000)
        } else {
            u64::MAX
        };
        thread::wait_deadline_private(
            || {
                killed_now().is_some()
                    || (in_call && interrupted_now())
                    || any_state(|s| ksys::pager::pager_wait_done(s, me))
            },
            deadline,
        );
        let ended = any_state(|s| {
            ksys::pager::pager_wait_done(s, me)
                || killed_in(s).is_some()
                || (in_call && interrupted_now())
        });
        if ended {
            break;
        }
        // (T324: a read of a page out on swap that waits for a frame or a window page: pages are written out, so that one comes free)
        if kcore::swap::on()
            && need.vmo != kcore::swap::ROOM_VMO
            && any_state(|s| s.swap.is_area(need.pager))
        {
            // (a page fault waits here with the big lock held at depth 1, a call with none: the pass takes its own sections, so it is entered with nothing held)
            crate::bkl::released(|| {
                super::calls::swap_pass(
                    kcore::reclaim::IDLE_BATCH,
                    kcore::reclaim::IDLE_STEPS,
                    if in_call {
                        super::calls::Between::Window
                    } else {
                        super::calls::Between::Switch
                    },
                )
            });
        }
        any_state(|s| {
            let mut mem = crate::vmofam::Session::call();
            ksys::pager::pager_flush(s, &mut mem, need.pager);
        });
        wake_pager_waiters();
        crate::bkl::flush_wakes();
    }
    // a fault ignores `thread_interrupt` (the flag stays for the next blocking call); a call that was interrupted or killed while it waited
    // reports INTERRUPTED and takes the flag
    let stopped = in_call && (crate::bkl::ensure(|| killed_now().is_some()) || take_interrupt());
    match any_state(|s| ksys::pager::pager_wait_end(s, me)) {
        Some(Err(e)) => Err(e),
        Some(Ok(())) => Ok(()),
        None if stopped => Err(Status::Interrupted),
        None => Ok(()),
    }
}

/// After a call that failed with RETRY because a page of a pager's VMO was not there (MM9): wait for the page, and make the call's answer
/// what the wait came to: RETRY (the page is there now: nothing changed, call again; AC6) or the pager's failure status.
pub(super) fn pager_after_call(frame: &mut crate::trap::TrapFrame) {
    // (one load when no pager page was missing: the common case takes no lock)
    if !crate::vmofam::need_pending() {
        return;
    }
    let need = crate::bkl::section(crate::vmofam::take_need);
    let Some(need) = need else {
        return;
    };
    if frame.arg(10) as i64 != i64::from(Status::Retry.code()) {
        return; // (the call went on without the page: nothing to wait for)
    }
    if let Err(status) = pager_wait(need, true) {
        status_ret(frame, status);
    }
}

/// Whether a port wait that found nothing ready sleeps: a deadline that has not passed, and no kill or interrupt pending.
#[inline(never)]
fn port_may_wait(deadline: u64) -> bool {
    deadline != 0
        && thread::now_ns() < deadline
        && crate::bkl::section(killed_now).is_none()
        && !crate::bkl::section(interrupted_now)
}

/// One sleep of `port_wait_many` on port `h`, until it is ready, the thread is killed or interrupted, or the deadline.
#[inline(never)]
fn port_block(h: Handle, deadline: u64) -> Result<(), ReplyErr> {
    admit_caller()?;
    let port = port_obj_of(h);
    // Ready, killed, or the handle stopped naming a port (the poll then says so). The thread is registered as a poller of the port, an observer of its stored
    // word (which follows its bindings, kept by every binding's settle: L21a); the check and the registration are one section, so a binding made ready
    // after the poll wakes it.
    let me = thread::current();
    thread::wait_deadline_registered(
        || {
            killed_now().is_some()
                || interrupted_now()
                || signals_now(h).map_or(true, |s| s & abi::signals::READABLE != 0)
        },
        || register_poll_wait(me, h),
        deadline,
    );
    forget_wait(me);
    if let Some(port) = port {
        touch_port_obj(port); // (the wake may have been the baton: it is passed on whatever the poll does, and whatever became of the handle)
    }
    Ok(())
}

/// `port_wait_many(port, buffer, capacity, deadline, record_size)` (AB4, OF3): wait until something is ready (the port's READABLE signal: a binding or a user packet), then return up to
/// `capacity` items, oldest first, as records of `record_size` bytes in `buffer` and their count in `a1` (`port_wait` is the system library's wrapper of one
/// record, OD158 (3)).
pub(super) fn port_wait_many(a: [u64; 6]) -> Reply {
    let (h, buf, cap, deadline, rec) =
        ksys::port_wait_many_check(a).map_err(|e| (e, None, None))?;
    let got = port_wait_many_until(h, buf, cap, rec, deadline)?;
    ksys::port_wait_many_report(got, deadline, take_interrupt)
}

/// `port_wait_many`'s polls and sleeps: how many records it wrote.
#[inline(never)]
fn port_wait_many_until(
    h: Handle,
    buf: u64,
    cap: usize,
    rec: usize,
    deadline: u64,
) -> Result<usize, ReplyErr> {
    // (the poll only looks the caller's handle up: no `HT`, so the records are written holding none, OSP4 part 3)
    let poll = || {
        in_process_mem_no_table(|s, space, mem, me| {
            ksys::port_poll_many(s, space, mem, me, h, buf, cap, rec)
        })
    };
    let mut got = poll()?;
    while got == 0 && port_may_wait(deadline) {
        port_block(h, deadline)?;
        got = poll()?;
    }
    Ok(got)
}

pub(super) fn channel_call(a: [u64; 6]) -> Reply {
    // (T215: a big request is copied in before the object lock, a big reply is copied out after it)
    let staged = super::trap::stage_call_in(a);
    let r = channel_call_inner(a, staged);
    // the call is over, whichever way: the priority it lent to the server that read its request goes back, and the record of its wait goes (L22)
    let me = thread::current();
    thread::push_owed(); // (the server the request woke for a hand-off is on this hart: if the caller did not block, other harts are offered it, L24)
    locked_state(|s| {
        // (one section with the server's donation, `lend_to_reader`: after it, no donation for this call can be made)
        let _ = &s;
        thread::pi_call_end(me);
    });
    r
}

fn channel_call_inner(a: [u64; 6], staged: Option<ksys::Staged>) -> Reply {
    admit_caller()?; // (before anything is sent: the wait below registers without allocating)
                     // the request: read the record, check it, send (an interrupt already pending ends the call before anything is sent)
    let call = in_process_mem(|s, space, mem, me| {
        // (DC1, OSP4 part 3 review m3: the call is this thread's in the donation graph **before** its request is queued: a hot read takes no `OBJ0`, so it
        // could take and commit the request between the enqueue and a begin made after it, and lend nothing. The number is the one the send gives the
        // call (`next_call`, under this section). A refused send ends it: `channel_call`'s `pi_call_end`, whichever way the call ends)
        thread::pi_call_begin(thread::current(), s.next_call);
        let sent = ksys::channel_call_send_staged(
            s,
            (space, mem),
            me,
            thread::current() as u64,
            a,
            staged,
            take_interrupt,
        );
        match &sent {
            Ok(_) => {
                // (the request is queued and this thread blocks next: the server it wakes, at the end of this section, runs on this hart, L24)
                super::wake::ask_sync_wake();
            }
            Err(_) => thread::pi_call_end(thread::current()),
        }
        sent
    })?;
    notify_sync(); // (the cleanup the send owes)
                   // Wait for the reply with that transaction id (or the peer closing, or the deadline).
    call_reply(&call)
}

/// A big reply's copy and commit (`trap::finish_read`; a frame of its own, KT13). A held message is never taken by another read: the commit always
/// answers.
#[inline(never)]
fn finish_reply(d: ksys::Deferred) -> Reply {
    super::trap::finish_read(d, &mut None).unwrap_or(Err((Status::BadState, None, None)))
}

/// The wait for `channel_call`'s reply and its taking: a reply that came wins; an interrupt that ended the wait reports INTERRUPTED, and the request
/// stays queued.
#[inline(never)]
pub(super) fn call_reply(call: &ksys::Call) -> Reply {
    let me = thread::current();
    let ready = || {
        with_state(|s| {
            let Some(pid) = s.pid_of(thread::current()) else {
                return true;
            };
            let interrupted = s.interrupt_pending(thread::current());
            // (the peek reads the table's room, which only its writer knows: its lock, taken for the look)
            let _ht = super::htlocks::TableLocks::one(s, pid);
            ksys::channel_call_ready(s, pid, call, interrupted)
        })
    };
    let mut wait = true;
    loop {
        if core::mem::take(&mut wait) {
            thread::wait_deadline_registered(
                &ready,
                || register_call_wait(me, call.ch, call.txid),
                call.deadline,
            );
            forget_wait(me);
        }
        let mut deferred = None;
        // (OSP4 part 3, review m4: nothing to take before the deadline: the reply the wait saw was taken or is held by another read of the end (a hot read,
        // with no `OBJ0`, between the wait's look and this take): wait again, as the call's TIMED_OUT is for the deadline only)
        // (never for a killed caller, whose wait ends at once: it would loop here for ever, re-review A1; `ksys::channel_call_waits_again`)
        // (the choice is made in the take's own section, on the state the take saw: this half runs with no lock held between its sections, so a look of
        // its own would need a section of its own; the smoke of 2026-12-07 caught one opened with `with_state` here, with no lock at all)
        let (mut r, again) = locked_state(|s| {
            let pid = match caller_pid(s) {
                Ok(pid) => pid,
                Err(e) => return (Err((e, None, None)), false),
            };
            let _ht = super::htlocks::TableLocks::one(s, pid); // (the reply's handles go into the caller's table: `HT` before `AS`)
            let mut own = AsLocks::one(s, pid);
            if !own.holds(pid) {
                return (Err((Status::BadState, None, None)), false);
            }
            let mut mem = crate::vmofam::Session::call();
            let r = ksys::channel_call_reply_deferred(
                s,
                (&mut *own, &mut mem),
                pid,
                call,
                &mut deferred,
                true,
                take_interrupt,
            );
            let again = ksys::channel_call_waits_again(s, pid, call, &r, thread::now_ns());
            (r, again)
        });
        if let Some(d) = deferred {
            // (OD161, as in `trap.rs`: the reply is held by this read, not taken; the copy and the commit follow. A held message is never taken by another
            // read, so the commit always answers)
            crate::chaos::point(crate::chaos::Point::CopyOut);
            r = finish_reply(d);
        } else if again {
            wait = true;
            continue;
        }
        // (MM9) a reply buffer in a page of a pager's VMO that is not there: the reply stays queued; wait for the page here and take the reply
        // again, since a retry by the caller would send the request a second time
        if matches!(&r, Err((Status::Retry, _, _))) {
            if let Some(need) = crate::bkl::section(crate::vmofam::take_need) {
                // (the server has replied: its lend from this call ends here, so that the wait below lends to whoever it waits for, a walker, OD284)
                let me = thread::current();
                locked_state(|_| thread::pi_call_end(me));
                match pager_wait(need, true) {
                    Ok(()) => continue,
                    Err(e) => return Err((e, None, None)),
                }
            }
        }
        return r;
    }
}
