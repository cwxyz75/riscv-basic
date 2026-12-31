//! The blocking syscalls: `object_wait`, `port_wait`, `futex_wait`, `channel_call`.

use super::*;
use kcore::observe::{ObsKind, Via};
use kcore::pifutex::Owner;

/// The room a woken call's section gave back for its sleep is made again, **once** (WN6): `Ok` at once for a thread's own section, which gave none
/// (WN3). No collector kick, no window, no sleep and no second try (CONCURRENCY rule 4): what the caller does when it is refused is to keep
/// what it could not take.
fn refit_once(objs: &mut ipc::Kobjs) -> Result<(), kcore::fmap::NoMem> {
    objs.obs_awake().map_err(|_| kcore::fmap::NoMem)
}

/// Negative control `fault-wake-waits-for-room`: the loop before WN6, which a woken `channel_call` waited for memory in.
#[cfg(feature = "fault-wake-waits-for-room")]
fn awake(objs: &mut ipc::Kobjs) {
    let mut tries = 0u32;
    while objs.obs_awake().is_err() {
        if super::lifecycle::killed_now().is_some() {
            return;
        }
        super::collector::kick();
        if tries < 256 {
            tries = tries.saturating_add(1);
            irq::window();
        } else {
            thread::sleep_ns(1_000_000);
        }
    }
}

/// The registration of thread `me`'s wait goes (it was woken another way, or its wait ended): its record from its own thread record (no map, ORG2).
fn forget_wait(objs: &mut ipc::Kobjs, me: Tid) {
    // (a wait runs on its thread's own section, WN3, which gave no room back: the refit cannot be refused. The negative control
    // `fault-wait-on-hart-section` runs waits elsewhere)
    debug_assert!(objs.on_own_section() || cfg!(feature = "fault-wait-on-hart-section"));
    let _ = refit_once(objs);
    if let Some(rec) = thread::obs_rec(me) {
        objs.obs_forget_rec(rec);
    }
}

/// Register `me` as an observer of the object the caller's handle `h` names (just before it sleeps, after the predicate was found false and the thread prepared to
/// block: PK1). The registration is made **through** the handle (the table's identity and the handle's value), so that the handle's removal wakes this waiter and
/// no other's. A handle that names nothing has no registration (its wait ended already: the predicate was true).
fn register_wait_kind(
    objs: &mut ipc::Kobjs,
    handles: &ksys::Handles<'_>,
    me: Tid,
    h: Handle,
    kind: ObsKind,
) -> thread::Registered {
    // (a user thread is made with its record, WN2)
    let Some(rec) = thread::obs_rec(me) else {
        debug_assert!(false, "a user thread has a wait record");
        return thread::Registered::Poll;
    };
    if matches!(
        kind,
        ObsKind::Mask(_) | ObsKind::Count(..) | ObsKind::Call(_)
    ) {
        // (CALL2: a call's wait is registered by the request's own take and kept until the call ends; the same look: registered, it stays)
        // (OLF5: a wait that goes round after a wake of another kind may still be listed: it stays listed, so no signal can fall between leaving and
        // joining again. The registration is still right: a match, a handle's removal and a destroyed object all unlink it)
        if objs.view().still_registered(rec) {
            objs.obs_idle();
            return thread::Registered::Yes;
        }
        // (unlinked: by a match since the look, whose word the registration below would clear? The next look takes it)
        if matches!(kind, ObsKind::Mask(_) | ObsKind::Count(..))
            && objs.view().shared().obs_matched(rec).is_some()
        {
            return thread::Registered::Met;
        }
    }
    let via = Via {
        table: kcore::hview::Lookup::id(handles),
        handle: h.0,
    };
    match ipc::resolve(objs, handles, h, None, abi::rights::Rights::NONE).map(|r| r.id) {
        // (a port's READABLE follows what it binds: its own stored word does, kept by every binding's settle)
        Ok(obj) => match objs.obs_register_rec(rec, obj, kind, via) {
            Ok(true) => {
                // (the thread sleeps: the room its section holds for wakes goes back until it wakes)
                objs.obs_idle();
                thread::Registered::Yes
            }
            // (the predicate holds already, or the object went: the look is made again, no sleep)
            Ok(false) => thread::Registered::Met,
            Err(_) => thread::Registered::Poll,
        },
        // (the handle no longer names anything: closed since the look, which said it did. The look is made again, and finds BAD_HANDLE)
        Err(_) => thread::Registered::Met,
    }
}

/// The vector route of the interrupt object `h` names in the caller's table (`None` for a wired source or anything else): one take of the object's own lock. A frame of
/// its own (KT13).
#[inline(never)]
fn interrupt_vector_of(
    cx: &mut super::call::CallCx,
    reg: &kcore::object::Registry<ipc::KObj>,
    h: u64,
) -> Option<ipc::VectorRef> {
    let handles = ksys::Handles::new(cx.ht());
    settled(cx.ht(), || {
        ipc::interrupt_kind_of(reg, &handles, Handle(h), abi::rights::Rights::WAIT)
    })
    .ok()
    .and_then(|(_, v)| v)
}

/// `look`, a look at the caller's table with no lock, made again under its `HT` when it answered BAD_HANDLE: a write that may still be refused takes the handles
/// it carries out of the table and puts them back (`HandleTable::detach_for_transfer`, `restore_transfer`), holding `HT` from the one to the other, so under `HT`
/// a handle that is missing is gone. A wait must not end on the other answer: its handle was never lost.
#[inline(never)]
fn settled<T>(
    ht: &klock::htcell::HtCell,
    look: impl Fn() -> Result<T, Status>,
) -> Result<T, Status> {
    match look() {
        Err(Status::BadHandle) => {
            let _held = ht.lock();
            look()
        }
        r => r,
    }
}

/// `object_wait`'s sleep (a frame of its own: KT13): the signal word that ended the wait, read in the same step that decided it, or `None` when the wait ended any
/// other way (the deadline, a kill, an interrupt).
#[inline(never)]
fn sleep_on_object(
    cx: &mut super::call::CallCx,
    reg: &kcore::object::Registry<ipc::KObj>,
    (h, mask, deadline): (Handle, u32, u64),
    min: u64,
) -> Result<Option<u32>, ReplyErr> {
    let me = thread::current();
    let (mut objs, caller) = cx.split();
    let handles = ksys::Handles::new(caller.handles);
    let aspace = caller.aspace;
    let (shared, rec) = (reg.shared(), thread::obs_rec(me));
    // (every blocking call leaves its record unlisted and its word taken: a registration left here would be kept as this wait's, `register_wait_kind`,
    // and a word left here would answer it; both looked at with no lock)
    debug_assert!(
        rec.is_none_or(|r| reg.obs_registration_of(r).is_none() && shared.obs_matched(r).is_none())
    );
    // The signal word that ended the wait, read in the same step that decided it: another thread may clear the signal (an `interrupt_ack`, a read) once
    // the step is over, and a wait whose condition held must not then report TIMED_OUT before its deadline (SYSCALLS.md: TIMED_OUT only when the deadline
    // arrived first). A mutation that woke the waiter wrote that word into its record (OLF5): it is the answer, with no look at the signal.
    let mut met: Option<u32> = None;
    loop {
        // (the handle did not resolve at the look: it is gone, **or** a sibling's write has it out of the table and may yet put it back)
        let mut lost = false;
        thread::wait_prepared(
            || {
                met = rec.and_then(|r| shared.obs_matched(r));
                if met.is_some() {
                    return true;
                }
                if aspace.killed().is_some() || interrupted_now() {
                    return true;
                }
                match ipc::signals_of_min(reg, &handles, h, min) {
                    Ok(s) if s & mask != 0 => {
                        met = Some(s);
                        true
                    }
                    Ok(_) => false,
                    Err(_) => {
                        lost = true;
                        true
                    }
                }
            },
            || {
                let kind = if min == 0 {
                    ObsKind::Mask(mask)
                } else {
                    ObsKind::Count(mask, min)
                };
                register_wait_kind(&mut objs, &handles, me, h, kind)
            },
            deadline,
        );
        // (still there once no transfer is in progress: the wait goes on, its registration kept, so that no signal falls between)
        if !lost
            || thread::now_ns() >= deadline
            || settled(caller.handles, || {
                ipc::signals_of_min(reg, &handles, h, min)
            })
            .is_err()
        {
            break;
        }
    }
    forget_wait(&mut objs, me);
    // (off every list now: a match that came at all, the deadline passing or a kill notwithstanding, has written its word, and it decides)
    if let Some(word) = rec.and_then(|r| shared.obs_take_matched(r)) {
        met = Some(word);
    }
    Ok(met)
}

/// The first wait on a vector (IOMMU-SPEC 8.5), when `h` names an interrupt object and some vector is unplaced (a frame of its own: KT13): the placement is
/// requested (one compare-and-swap) and the device worker makes it (ODV2); no lock of the interrupt table, no `OBJ0`.
#[inline(never)]
fn first_wait_gate(cx: &mut super::call::CallCx, reg: &kcore::object::Registry<ipc::KObj>, h: u64) {
    if crate::aia::vectors_unplaced() {
        if let Some(v) = interrupt_vector_of(cx, reg, h) {
            crate::iommu::request_placement(v);
        }
    }
}

/// `object_wait(handle, mask, deadline)` with no `OBJ0` (ORG4): the checks, then the wait on the protocol of `thread::wait_prepared` (prepare, look, register, sleep) with
/// `ready` reading the exact facts with no lock: the caller was killed (its cell's end word), a `thread_interrupt` is pending (its own flag), the signal word, the
/// deadline. The registration is made through the call's own section.
pub(super) fn object_wait(cx: &mut super::call::CallCx, a: [u64; 6]) -> Reply {
    let reg = super::registry().ok_or((Status::BadState, None, None))?;
    // (IOMMU-SPEC 8.5: the first wait on a vector moves it to this hart, with no lock held. Only for an interrupt object, and only while some vector is unplaced:
    // the request is one look at the object and a compare-and-swap, and every other wait would pay it, OSP4 part 3)
    first_wait_gate(cx, reg, a[0]);
    let w = wait_checked(cx, a, false)?;
    wait_checked_object(cx, reg, &w)
}

/// `object_wait_bytes(handle, mask, deadline, bytes)` (D32) with no `OBJ0`: `object_wait` of a stream socket end whose READABLE is the wait's own count of queued bytes. The
/// checks of `object_wait`, then the count and that the object is a socket end (WRONG_TYPE); the wait is the same protocol, registered as `ObsKind::Count`.
pub(super) fn object_wait_bytes(cx: &mut super::call::CallCx, a: [u64; 6]) -> Reply {
    let reg = super::registry().ok_or((Status::BadState, None, None))?;
    let w = wait_checked(cx, a, true)?;
    wait_count_kind(cx, reg, w.handle)?;
    wait_checked_object(cx, reg, &w)
}

/// The object `h` names is a stream socket end (a frame of its own: KT13).
#[inline(never)]
fn wait_count_kind(
    cx: &super::call::CallCx,
    reg: &kcore::object::Registry<ipc::KObj>,
    h: Handle,
) -> Result<(), ReplyErr> {
    let obj = settled(cx.ht(), || {
        let handles = ksys::Handles::new(cx.ht());
        ipc::resolve(reg, &handles, h, None, abi::rights::Rights::NONE).map(|r| r.id)
    })
    .map_err(|e| (e, None, None))?;
    ipc::wait_count_check(reg.with_obj(obj, |o| matches!(o, ipc::KObj::Socket(_))))
        .map_err(|e| (e, None, None))
}

/// `object_wait` once its arguments are checked: the sleep, then what it came to (a frame of its own: KT13).
#[inline(never)]
fn wait_checked_object(
    cx: &mut super::call::CallCx,
    reg: &kcore::object::Registry<ipc::KObj>,
    w: &ksys::ObjectWait,
) -> Reply {
    let (h, mask, deadline) = (w.handle, w.mask, w.deadline);
    if deadline != 0 {
        if let Some(s) = sleep_on_object(cx, reg, (h, mask, deadline), w.min)? {
            return wait_report(Ok(s), w);
        }
    }
    // The handle may have gone while we slept: BAD_HANDLE, not a wait that quietly times out.
    wait_report(signals_now(cx, reg, h, w.min), w)
}

/// `ksys::object_wait_check` over the caller's table (a frame of its own: KT13).
#[inline(never)]
fn wait_checked(
    cx: &super::call::CallCx,
    a: [u64; 6],
    bytes: bool,
) -> Result<ksys::ObjectWait, ReplyErr> {
    settled(cx.ht(), || {
        let handles = ksys::Handles::new(cx.ht());
        if bytes {
            ksys::object_wait_bytes_check(&handles, a)
        } else {
            ksys::object_wait_check(&handles, a)
        }
    })
    .map_err(|e| (e, None, None))
}

/// The signals of `h` in the caller's table, with no lock (a frame of its own: KT13).
#[inline(never)]
fn signals_now(
    cx: &super::call::CallCx,
    reg: &kcore::object::Registry<ipc::KObj>,
    h: Handle,
    min: u64,
) -> Result<u32, Status> {
    settled(cx.ht(), || {
        ipc::signals_of_min(reg, &ksys::Handles::new(cx.ht()), h, min)
    })
}

/// `ksys::object_wait_report` over this thread's interrupt flag (a frame of its own: KT13).
#[inline(never)]
fn wait_report(seen: Result<u32, Status>, w: &ksys::ObjectWait) -> Reply {
    ksys::object_wait_report(seen, w, take_interrupt)
}

/// The futex buckets (L14): `max(64, next_pow2(16 * harts))` locks of class `Futex` (OD298), made once at boot (`init_futex_buckets`, after the harts are
/// counted), a key to its bucket by hash. A bucket's lock is taken alone, except by `futex_requeue` (OF4), which holds two, the lower index first (the
/// lock's instance is the bucket's index, and the checker admits two of the class only in ascending order). A sleeper's place is a node in its thread's
/// record (the thread record's `futex` node), so queueing one allocates nothing (NR10).
pub(super) struct KBuckets {
    locks: &'static [klock::Spin<kcore::futex::Futexes, crate::lockcheck::Machine>],
}

/// The futex nodes, reached by their names (`kcore::futex::Nodes`): an address turned back into the node it was made from.
pub(super) struct KNodes;

static NODES: KNodes = KNodes;

impl kcore::futex::Nodes for KNodes {
    fn node(&self, id: kcore::futex::NodeId) -> &kcore::futex::FutexNode {
        // SAFETY: `id` names a node that is linked in a bucket whose lock the caller holds (or the one being linked or just unlinked in that hold): `FutexNode::id_of` exposed
        // the address of a node in a thread's record (a heap box, `ThreadRec::futex`) that stays where it is for as long as the thread's record lives. A thread's `futex_wait` and
        // `futex_lock_pi` do not return while their node is linked (the sleep ends only with the node unlinked, by a waker whose last touch is the node's state, or by the
        // thread's own leave under the bucket's lock), and the node's `Drop` stops a record that is freed while linked. So the node is alive for every look the table makes.
        unsafe { &*core::ptr::with_exposed_provenance::<kcore::futex::FutexNode>(id) }
    }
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
    }));
    let was = FUTEX.swap(table, Ordering::AcqRel);
    assert!(was.is_null(), "the futex buckets are made once");
}

impl kcore::futex::Buckets for &'static KBuckets {
    type N = KNodes;

    fn nodes(&self) -> &KNodes {
        &NODES
    }

    fn count(&self) -> usize {
        self.locks.len()
    }

    /// The longest walk of a bucket's list of key heads this hart has made (`debug_stat` 411): one atomic of the hart's own record, written only by it.
    fn walked(&self, steps: u32) {
        crate::percpu::this()
            .futex_walk_max
            .fetch_max(steps, Ordering::Relaxed);
    }

    #[allow(clippy::indexing_slicing)] // INVARIANT: the table asks for b < count(), the slice's length
    fn with<R>(&self, b: usize, f: impl FnOnce(&mut kcore::futex::Futexes) -> R) -> R {
        f(&mut self.locks[b].lock())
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

/// The calling process, by the caller's own record (no lock).
fn caller() -> Result<u64, Status> {
    super::own_pid().ok_or(Status::BadState)
}

/// The region of a futex call (OLF2): interrupts off and an epoch read section (the process's and the threads' records). Under it the call resolves its
/// word under its address space's `AS` lock and the word's family's `VMO` lock, and then makes its step under the bucket's lock. **No `OBJ0`, for a
/// private or a `SHARED` key** (IPF3): the mapping's VMO, `Vmos::futex_stable` and the writable check are address-space and family state, the VMO's id
/// is never used again (CNT1), and the `AS` lock, held from the resolution to the end of the step, keeps the word's frame the one the mapping shows
/// (every change of a translation takes it). A SNAPSHOT made meanwhile fences the source's writes until its walk has been through this `AS`, so no store
/// goes through a new frame before the step is done.
fn futex_region<R>(f: impl FnOnce() -> R) -> R {
    irq::off(|| {
        let _pin = klock::kdomain::pin();
        f()
    })
}

/// `futex_wait(addr, expected, deadline, flags, bitset)` (S7b, SYSCALLS.md): sleep on the 32-bit word at `addr`
/// if it still equals `expected`. The word is translated under the caller's `AS` lock and the thread queued (L14); the sleep holds nothing. The
/// word is read again under the key's bucket lock, with no memory lock held, and the thread is queued in the same step, so a wake that
/// follows a user-mode store (it takes the same bucket lock) is never lost. The thread's place in the table is its own node (the thread record's `futex` node), so queueing
/// allocates nothing and the call is never refused for memory (NR10); a requeue may move the node to another futex, and the node says where it is (`FutexTable::leave_at`).
pub(super) fn futex_wait(a: [u64; 6]) -> Reply {
    let who = thread::current() as u64;
    let deadline = a[2];
    let Some(node) = own_futex_node(who) else {
        return fail(Status::BadState); // (a kernel thread makes no futex call)
    };
    let key = match futex_region(|| futex_wait_queue(a, node)) {
        Ok(ksys::FutexCheck::Sleep { key }) => key,
        Ok(ksys::FutexCheck::Done(status)) => return fail(status),
        Err(e) => return fail(e),
    };
    // sleep until woken (removed from the table), killed, or the deadline: not on the global queue,
    // only `futex_wake` and a kill wake this thread (by id)
    thread::wait_prepared(
        || killed_now().is_some() || interrupted_now() || !node.is_queued(),
        || thread::Registered::Yes,
        deadline,
    );
    // still in the table: the deadline (or a kill) ended the wait: leave it
    irq::off(|| ksys::futex_wait_report(&futex_table(), key, node, take_interrupt))
}

/// The calling thread's futex node, armed for a wait (its record's, `None` for a kernel thread). The node is linked only while the thread is in a futex call, so
/// it is free here.
pub(super) fn own_futex_node(who: u64) -> Option<&'static kcore::futex::FutexNode> {
    let node = thread::own_futex()?;
    node.arm(who);
    Some(node)
}

/// `futex_wait`'s translation under the memory locks (a session of its own, let go on return). A frame of its own (KT13).
#[inline(never)]
fn futex_wait_resolved(
    s: &ksys::Shared,
    own: &mut AsLocks,
    me: u64,
    a: [u64; 6],
) -> Result<ksys::FutexWord, Status> {
    let mut mem = crate::vmofam::Session::call();
    ksys::futex_wait_resolve(s, own, &mut mem, me, a)
}

/// `futex_wait`'s translation and queueing (a frame of its own: KT13).
#[inline(never)]
fn futex_wait_queue(
    a: [u64; 6],
    node: &kcore::futex::FutexNode,
) -> Result<ksys::FutexCheck, Status> {
    let s = super::shared();
    let me = caller()?;
    let mut own = AsLocks::one(s, me);
    let w = futex_wait_resolved(s, &mut own, me, a)?; // (the memory locks are let go: `FUTEX` is before them in the order)
    Ok(ksys::futex_wait_enqueue(
        &futex_table(),
        &kmem::DirectMap,
        node,
        &w,
    ))
}

fn pi_status(e: kcore::pifutex::PiError) -> Status {
    match e {
        kcore::pifutex::PiError::BadState => Status::BadState,
        kcore::pifutex::PiError::NotOwner => Status::AccessDenied,
        // (a word that kept changing under the call is no answer: the step is made again, `futex_lock_pi`'s and `futex_unlock_pi`'s loops, NR7)
        kcore::pifutex::PiError::Unsettled => {
            debug_assert!(false, "an unsettled word is made again, never answered");
            Status::BadState
        }
    }
}

/// The process of thread `t`, if it is alive: the thread table's (Q10 of LA6). A thread whose user part has ended, or whose process is `Dead`, owns
/// nothing. No lock (an epoch read section).
fn pi_owner_pid(s: &ksys::Shared, t: Tid) -> Option<u64> {
    let _pin = klock::kdomain::pin();
    let p = s.pid_of(t)?;
    let dead = s
        .procs
        .get(&p)
        .is_none_or(|r| r.state() == ksys::ProcState::Dead);
    (!dead).then_some(p)
}

/// Is thread `t` a live thread that may own the PI futex `key` that a thread of process `me` locks? A private futex's owner is a thread of `me`. A shared
/// one's is a thread of a process that maps the word **writable** (OF4: the word is a lock the processes that write it share; a thread of one that
/// could not write it is not lent a priority by it). That is read from the VMO's list of mappings under the family's lock (NR7, F5): the owner's thread
/// names its process with no lock (`pi_owner_pid`), and no `AS` but the caller's is held, so there is no pair and no third process to recheck against.
/// Called under the key's bucket lock (`FUTEX` is before `VMO` in the order).
#[inline(never)]
fn pi_owner_live(s: &ksys::Shared, t: Tid, me: u64, key: Key) -> Owner {
    match key {
        Key::Private { .. } => (pi_owner_pid(s, t) == Some(me)).into(),
        Key::Shared { vmo, offset } => match pi_owner_pid(s, t) {
            None => Owner::Gone,
            Some(p) => {
                let mut mem = crate::vmofam::Session::local();
                ksys::futex_pi_maps_shared(&mut mem, p, (vmo, offset)).into()
            }
        },
    }
}

/// The lock word of a PI futex, resolved for writing and made resident (the caller holds the `AS` lock or locks; a frame of its own: the memory
/// locks' guards are let go on return, `FUTEX` is before them, and the caller stays within the frame budget).
#[inline(never)]
fn pi_resolve(
    (s, held): (&ksys::Shared, &mut ksys::Spaces),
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
    /// The word changed under every try of the step (other threads kept storing to it): nothing changed; the call lets its locks go and makes the step again.
    Unsettled,
}

/// The lock step of `futex_lock_pi`, under the key's bucket lock and the donation graph's.
#[inline(never)]
fn pi_lock_step(
    s: &ksys::Shared,
    me: u64,
    w: &ksys::PiWord,
    who: Tid,
    deadline: u64,
) -> Result<PiStep, Status> {
    let Some(node) = own_futex_node(who) else {
        return Err(Status::BadState);
    };
    let word = kmem::PhysWord(w.pa);
    let key = w.key;
    // (the answer for the owner the word names is asked once a step, not once a try: the step may go round its tries sixteen times against a word that keeps
    // changing, and `refused` asks again; each ask opens the VMO family's section under the bucket lock)
    let known = core::cell::Cell::new(None::<(Tid, Owner)>);
    let live = |t: Tid| match known.get() {
        Some((k, o)) if k == t => o,
        _ => {
            let o = pi_owner_live(s, t, me, key);
            known.set(Some((t, o)));
            o
        }
    };
    // (waiters the call ends because the word and the record have come apart are woken as it goes, with the bucket lock held)
    let r = futex_table().with_key(key, |f, n| {
        thread::pi_op(|d, sink| {
            let out = (sink, &mut thread::wake_many_quiet as &mut dyn FnMut(&[Tid]));
            match f
                .pi
                .lock((n, d), &word, key, node, live, deadline != 0, out)
            {
                Ok(kcore::pifutex::Lock::Acquired) => Ok(PiStep::Done(Some(true))),
                Ok(kcore::pifutex::Lock::WouldBlock) => Ok(PiStep::Done(None)),
                Ok(kcore::pifutex::Lock::Blocked) => Ok(PiStep::Done(Some(false))),
                Err(kcore::pifutex::PiError::Unsettled) => Ok(PiStep::Unsettled),
                Err(e) => Err(e),
            }
        })
    });
    r.map_err(pi_status)
}

/// The unlock step of `futex_unlock_pi`: `Ok(false)` when the word changed under every try (nothing changed: the call makes the step again).
#[inline(never)]
fn pi_unlock_step(w: &ksys::PiWord, who: Tid) -> Result<bool, Status> {
    let word = kmem::PhysWord(w.pa);
    let key = w.key;
    let r = futex_table().with_key(key, |f, n| {
        thread::pi_op(|d, sink| {
            let out = (sink, &mut thread::wake_many_quiet as &mut dyn FnMut(&[Tid]));
            match f.pi.unlock((n, d), &word, key, who, out) {
                Ok(kcore::pifutex::Unlock::Handed { to }) => {
                    // (the wake is issued with the bucket lock held, as `futex_wake` does)
                    thread::wake_many_quiet(&[to]);
                    Ok(true)
                }
                Ok(kcore::pifutex::Unlock::Free) => Ok(true),
                Err(kcore::pifutex::PiError::Unsettled) => Ok(false),
                Err(e) => Err(e),
            }
        })
    });
    r.map_err(pi_status)
}

/// `futex_lock_pi`'s lock region (a frame of its own: KT13): the caller's space held alone, the word translated (for writing), then the lock step. A private
/// futex's owner is a thread of the caller's process; a shared one's may be a thread of any process that maps the word writable, which the step asks of the
/// VMO's list of mappings (F5, NR7): the owner's space is never taken, so there is no pair and no recheck. `None`: the word kept changing under the step
/// (`PiStep::Unsettled`) and nothing changed.
#[inline(never)]
fn pi_lock_section(a: [u64; 6], who: Tid) -> Result<Option<(Key, Option<bool>)>, Status> {
    let s = super::shared();
    let me = caller()?;
    let mut held = AsLocks::one(s, me);
    let w = pi_resolve((s, &mut held), me, a[0], a[2], true)?;
    Ok(match pi_lock_step(s, me, &w, who, a[1])? {
        PiStep::Done(o) => Some((w.key, o)),
        PiStep::Unsettled => None,
    })
}

/// A PI call whose step found the word changing under every try changed nothing: it posts the need to settle (`Need::Settle`, with its deadline) and answers the
/// refusal carrier, and the trap's one remake loop passes a preemption point, ends the call on a kill, an interrupt or the deadline, and makes it again (NR7, NR9).
#[inline(never)]
fn pi_unsettled(deadline: Option<u64>) -> Reply {
    crate::vmofam::put_need(ksys::settle_need(deadline));
    fail(ksys::refuse())
}

/// `futex_lock_pi(addr, deadline, flags)` (L23, SYSCALLS.md): own the lock word at `addr`, or wait for it while lending the caller's priority to its owner.
/// With SHARED the futex is the VMO and the offset: the owner is then a thread of any process that maps the word writable (the one that wrote its id into it).
pub(super) fn futex_lock_pi(a: [u64; 6]) -> Reply {
    let who = thread::current();
    let deadline = a[1];
    // translate the word (for writing), then, under its bucket lock and the donation graph's, take it, queue, or (a poll)
    // find it held. A poll is decided here and nothing is queued, so a hand-over cannot land between a queue and a cancel.
    // (a word that other threads keep storing to is made again by the trap's remake loop, with every lock let go and a preemption point between the tries; NR7, NR9)
    let (key, acquired) = match futex_region(|| pi_lock_section(a, who)) {
        Ok(Some(step)) => step,
        Ok(None) => return pi_unsettled(Some(deadline)),
        Err(e) => return fail(e),
    };
    match acquired {
        Some(true) => return Ok((None, None)),
        None => return fail(Status::TimedOut),
        Some(false) => {}
    }
    // (queued by the step, which armed it)
    let Some(node) = thread::own_futex() else {
        return fail(Status::BadState);
    };
    loop {
        thread::wait_prepared(
            || {
                killed_now().is_some()
                    || interrupted_now()
                    || !node.is_queued()
                    // (NR10: a change of this thread's effective priority marked its node: it files itself again, below)
                    || node.is_stale()
            },
            || thread::Registered::Yes,
            deadline,
        );
        // (woken to be filed again, with the wait not over: file, and sleep again for the same deadline)
        // (the wait is over only if the node is out of the table or the call is ended: a mark that another thread's unlock has taken meanwhile is no end)
        if !node.is_queued()
            || killed_now().is_some()
            || interrupted_now()
            || thread::now_ns() >= deadline
        {
            break;
        }
        futex_region(|| pi_refile(key, node));
    }
    // how it ended: the owner handed the lock over or died (an outcome waits for us), or we give up (a deadline, a kill, an interrupt)
    let ended = futex_region(|| pi_ended(node, a[0], key));
    match ended {
        Some(kcore::pifutex::Outcome::Granted) => Ok((None, None)),
        Some(kcore::pifutex::Outcome::Died) => fail(Status::BadState),
        None if take_interrupt() => fail(Status::Interrupted),
        None => fail(Status::TimedOut),
    }
}

/// A queued PI waiter files itself again at its effective priority now (NR10): its node was marked when a change of priority reached the thread. Its own bucket's
/// lock and the donation graph's, nothing else, so a change of priority never takes a second bucket lock.
#[inline(never)]
fn pi_refile(key: Key, node: &kcore::futex::FutexNode) {
    futex_table().with_key(key, |f, n| thread::pi_op(|d, _| f.pi.refile((n, d), node)));
}

/// How the wait of `who` on the PI futex `key` (the word at `addr`) ended, with no `OBJ0` (a `SHARED` word too: it is only translated); if it gives up, it leaves the queue, and the last to leave
/// clears the word's `WAITERS` bit (T258): the word is found first, **translated only**, under the caller's `AS` lock (the caller of a process that is
/// going finds none: the bit stays, and the owner's next unlock falls to the kernel once), and the bucket lock and the donation graph's come after it.
#[inline(never)]
fn pi_ended(
    node: &kcore::futex::FutexNode,
    addr: u64,
    key: Key,
) -> Option<kcore::pifutex::Outcome> {
    let s = super::shared();
    let me = caller().ok();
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
    futex_table().with_key(key, |f, n| {
        if node.is_queued() {
            thread::pi_op(|d, sink| f.pi.cancel((n, d), node, word.as_ref(), sink));
            None
        } else {
            kcore::pifutex::PiFutexes::take_outcome(node)
        }
    })
}

/// `futex_unlock_pi(addr, flags)`: hand the lock to the waiter with the best effective priority (waking it), or free it. A word that other threads keep
/// storing to is made again by the trap's remake loop (NR7, NR9), with every lock let go and a preemption point between the tries; a kill or `thread_interrupt` ends the call.
pub(super) fn futex_unlock_pi(a: [u64; 6]) -> Reply {
    let who = thread::current();
    match futex_region(|| pi_unlock(a, who)) {
        Ok(true) => Ok((None, None)),
        Ok(false) => pi_unsettled(None),
        Err(e) => fail(e),
    }
}

/// `futex_unlock_pi`'s step (a frame of its own: KT13). `false`: the word kept changing and nothing changed.
#[inline(never)]
fn pi_unlock(a: [u64; 6], who: Tid) -> Result<bool, Status> {
    let s = super::shared();
    let me = caller()?;
    let mut own = AsLocks::one(s, me);
    let w = pi_resolve((s, &mut own), me, a[0], a[1], false)?;
    pi_unlock_step(&w, who)
}

/// The lock word of the PI futex `key` that a thread of process `pid` owned, found for the poisoning at its end (`pid`'s `AS` lock held; no
/// allocation unless the word's page must be faulted in, which only a private word's can need).
#[inline(never)]
fn pi_word_of(
    s: &ksys::Shared,
    own: &mut ksys::Spaces,
    pid: u64,
    key: Key,
) -> Option<ksys::PiWord> {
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
fn pi_owner_ended(s: &ksys::Shared, (tid, pid): (Tid, u64), donor: Tid, key: Key) {
    let mut own = AsLocks::one(s, pid);
    let word = pi_word_of(s, &mut own, pid, key);
    let value = word.map(|w| kcore::pifutex::Word::load(&kmem::PhysWord(w.pa)));
    let poison = futex_table().with_key(key, |f, n| {
        thread::pi_op(|d, sink| {
            let out = (sink, &mut thread::wake_many_quiet as &mut dyn FnMut(&[Tid]));
            f.pi.owner_died_one((n, d), (tid, donor), key, value, out)
        })
    });
    if let (true, Some(w)) = (poison, word) {
        // (a word found in the VMO, with no mapping, has its page written first: a write-out ends, a pager's page is dirty. The `AS` lock is held
        // from the lookup to here, so a mapped word's frame is the one looked up)
        ksys::futex_pi_word_poisoned(&mut crate::vmofam::Session::local(), &w);
        kcore::pifutex::PiFutexes::poison(&kmem::PhysWord(w.pa), tid);
    }
}

/// A user thread is ending (no `OBJ0`, OLF3: its own process, which it is still one of the threads of): the PI futexes it owned that had waiters are poisoned (`OWNER_DIED`) and their waiters woken to report
/// BAD_STATE; and it leaves the donation graph. The futexes it owned are found through its donors (a waiter's edge names the futex it waits for), one at
/// a time and nothing collected; a thread nobody lends to is not looked up at all, and no bucket is visited for it (KSC3, PF1).
pub(super) fn pi_thread_gone(s: &ksys::Shared, tid: Tid, pid: u64) {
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
            kind => {
                // (STR14: a hold's node never lends to a thread that is leaving: a holder lets go of every hold before its call returns, killed or not, so a thread that reaches
                // the end of its life holds none. This arm would end that edge silently, before `donate::gone` runs)
                debug_assert!(
                    kind != kcore::donate::Kind::HoldOwner && !kcore::donate::is_hold(donor),
                    "a thread ended while it had a hold"
                );
                irq::off(|| {
                    thread::pi_op(|g, sink| {
                        kcore::donate::revoke_to(g, donor, tid, sink);
                    })
                })
            }
        }
    }
    thread::pi_gone(tid);
}

/// `futex_wake(addr, count, flags, bitset)` of a private futex for the thread of process `pid`: wake up to `count` sleepers on `addr` that answer to the
/// bitset, oldest first, the wakes issued with the bucket lock held. Needs no big kernel lock (L14); interrupts off. The quiet path takes it for a private
/// wake (a bitset is read from the registers as the full path reads it; a `SHARED` wake reads the word's mapping first: `futex_wake_in_cell`).
pub fn futex_wake(pid: u64, a: [u64; 6]) -> Reply {
    if pid == 0 {
        return fail(Status::BadState);
    }
    match ksys::futex_wake(&futex_table(), pid, a, thread::wake_many_quiet) {
        Ok(n) => Ok((Some(n as u64), None)),
        Err(e) => fail(e),
    }
}

/// The first half of a `futex_wake` of either kind that looks at the space: the arguments and the futex they name (the space's `AS` lock held by the
/// caller; a shared word's mapping alone says its key, and a wake needs no look at the VMO's family). Its own frame.
#[inline(never)]
fn wake_resolve(
    space: &kcore::aspace::AddressSpace,
    me: u64,
    a: [u64; 6],
) -> Result<(Key, ksys::WakeArgs), Status> {
    let mut mem = crate::vmofam::Session::local();
    ksys::futex_wake_resolve(space, &mut mem, me, a)
}

/// The second half: the sleepers of `key` woken, under its bucket's lock alone.
fn wake_keyed(key: Key, w: &ksys::WakeArgs) -> Reply {
    let n = ksys::futex_wake_keyed(&futex_table(), key, w, thread::wake_many_quiet);
    Ok((Some(n as u64), None))
}

/// `futex_wake` of either kind for a thread of process `pid`, whose space's cell is `cell`: the quiet path's way for a `SHARED` wake (IPF3). The key is
/// resolved under the space's `AS` lock, which is let go before the bucket's lock is taken: a key names its VMO for ever (an id is never used again).
/// Interrupts off.
pub(super) fn futex_wake_in_cell(cell: &klock::aslock::AsCell, pid: u64, a: [u64; 6]) -> Reply {
    let found = {
        let _as = cell.lock();
        wake_resolve(cell.held_mut(), pid, a)
    };
    match found {
        Ok((key, w)) => wake_keyed(key, &w),
        Err(e) => fail(e),
    }
}

/// `futex_wake` of a `SHARED` word on the full path (a return that was not quiet): as `futex_wake_in_cell`, the space found by the process's id.
pub(super) fn futex_wake_full(a: [u64; 6]) -> Reply {
    futex_region(|| {
        let s = super::shared();
        let found = shared_wake_resolve(s, a).map_err(|e| (e, None, None))?;
        wake_keyed(found.0, &found.1)
    })
}

/// `futex_wake_full`'s resolution (a frame of its own: KT13): the `AS` lock is let go on return.
#[inline(never)]
fn shared_wake_resolve(s: &ksys::Shared, a: [u64; 6]) -> Result<(Key, ksys::WakeArgs), Status> {
    let me = caller()?;
    if !s.procs.contains_key(&me) {
        return Err(Status::BadState);
    }
    let own = AsLocks::one(s, me);
    wake_resolve(own.get(me), me, a)
}

/// The first half of `futex_requeue`: the arguments, the two futexes and the first word's frame.
#[inline(never)]
fn requeue_resolve(
    (s, own): (&ksys::Shared, &mut ksys::Spaces),
    me: u64,
    a: [u64; 6],
) -> Result<ksys::RequeueWord, Status> {
    let mut mem = crate::vmofam::Session::call();
    ksys::futex_requeue_resolve(s, own, &mut mem, me, a)
}

/// `futex_requeue(addr1, addr2, wake, requeue, expected, flags)` (OF4): if the word at `addr1` is still `expected`, wake up to `wake` of its sleepers and
/// move up to `requeue` of the rest to `addr2`, both buckets locked (in index order) for the whole step. Returns `(woken, requeued)`.
pub(super) fn futex_requeue(a: [u64; 6]) -> Reply {
    futex_region(|| {
        let s = super::shared();
        let me = caller()?;
        let mut own = AsLocks::one(s, me);
        requeue_step((s, &mut own), me, a)
    })
    .map(|(woken, moved)| (Some(woken as u64), Some(moved as u64)))
    .map_err(|e| (e, None, None))
}

/// Both halves of `futex_requeue` in a frame of their own (the memory locks are let go between them: `FUTEX` is before them).
#[inline(never)]
fn requeue_step(
    (s, own): (&ksys::Shared, &mut ksys::Spaces),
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

/// Wait for a page of a pager's VMO (MM9, KERNEL-V1-SPEC 4.5, PG1), or for what a need that is not a pager's page asks: a bounded look that ran out of
/// budget (a preemption point, then the call again), a walk's fence (sleep until a walk has ended). A pager's page is `pagers::pager_wait_page`'s, with no
/// any lock (OMM1). `Ok` when the page was supplied or the wait was cut short by a kill or an interrupt; `Err` with the pager's status when the page cannot
/// be had.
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
    super::pagers::pager_wait_page(need, in_call)
}

/// Whether a port wait that found nothing ready sleeps: a deadline that has not passed, and no kill or interrupt pending.
#[inline(never)]
fn port_may_wait(aspace: &klock::aslock::AsCell, deadline: u64) -> bool {
    deadline != 0 && thread::now_ns() < deadline && aspace.killed().is_none() && !interrupted_now()
}

/// The port a handle names, when the caller may wait on it (the limit and the association are by the port's identity; a frame of its own: KT13).
#[inline(never)]
fn port_of(
    cx: &super::call::CallCx,
    reg: &kcore::object::Registry<ipc::KObj>,
    h: Handle,
) -> Option<kcore::object::ObjId> {
    settled(cx.ht(), || {
        let handles = ksys::Handles::new(cx.ht());
        ipc::resolve(
            reg,
            &handles,
            h,
            Some(abi::info::kind::PORT),
            abi::rights::Rights::WAIT,
        )
        .map(|r| r.id)
    })
    .ok()
}

/// One sleep of `port_wait_many` on port `h`, until the port wakes it, the thread is killed or interrupted, or the deadline. Whether the port woke it
/// (a grant, which the next poll uses; given back here if the thread will not poll).
#[inline(never)]
fn port_block(
    cx: &mut super::call::CallCx,
    h: Handle,
    port: kcore::object::ObjId,
    deadline: u64,
) -> Result<bool, ReplyErr> {
    let reg = super::registry().ok_or((Status::BadState, None, None))?;
    let me = thread::current();
    let (mut objs, caller) = cx.split();
    let handles = ksys::Handles::new(caller.handles);
    let aspace = caller.aspace;
    let rec = thread::obs_rec(me);
    let waited = port_sleep(&mut objs, &handles, reg, aspace, (me, rec, h), deadline);
    // (first, before anything that can block: the woken waiter gives its claim on an item up, and holds its unit where a block gives it up)
    let mut granted = rec.is_some_and(|r| {
        objs.view()
            .port_waiter_leave(r, thread::current_port_assoc())
    });
    // (as `forget_wait`: the port wait is on its thread's own section, WN3)
    debug_assert!(objs.on_own_section() || cfg!(feature = "fault-wait-on-hart-section"));
    let _ = refit_once(&mut objs);
    let gone = aspace.killed().is_some() || interrupted_now();
    if granted && (gone || waited == thread::Waited::Stop) {
        objs.view()
            .port_finish(port, thread::current_port_assoc(), true, true, false);
        granted = false;
    }
    cx.wake_now();
    if waited == thread::Waited::Stop {
        // (a suspended waiter stops here, its registration gone and its grant given back above, so the port's other waiters are served while it is
        // stopped; the caller polls again when it is resumed)
        super::lifecycle::suspend_blocks();
    }
    Ok(granted)
}

/// [`port_block`]'s sleep, a frame of its own (KT13): woken, killed, interrupted, or the handle stopped naming anything (the poll then says so). The
/// thread is filed as one of the port's waiters; the filing and the check of what there is to take are one step, under the port's lock, so what
/// becomes ready after the poll wakes it.
#[inline(never)]
fn port_sleep(
    objs: &mut ipc::Kobjs,
    handles: &ksys::Handles<'_>,
    reg: &kcore::object::Registry<ipc::KObj>,
    aspace: &klock::aslock::AsCell,
    (me, rec, h): (Tid, Option<u32>, Handle),
    deadline: u64,
) -> thread::Waited {
    let filed = core::cell::Cell::new(false);
    // (the thread could not be filed, `Registered::Poll`: the sleep in slices then ends when there is something to take. Never for a filed thread or
    // one not yet filed: a port at its limit is readable, and the wait must sleep all the same)
    let unfiled = core::cell::Cell::new(false);
    thread::wait_leaving(
        || {
            aspace.killed().is_some()
                || interrupted_now()
                || (filed.get() && rec.is_some_and(|r| !reg.shared().port_waiting(r)))
                // (the handle names nothing any more)
                || ipc::signals_of(reg, handles, h)
                    .map_or(true, |s| unfiled.get() && s & abi::signals::READABLE != 0)
        },
        || {
            let r = register_port_wait(objs, handles, reg, (me, rec, h), &filed);
            unfiled.set(matches!(r, thread::Registered::Poll));
            r
        },
        deadline,
    )
}

/// [`port_block`]'s registration: thread `me` (record `rec`) filed at the port `h` names, under its effective priority, and the wakes the port's
/// rule made delivered before it sleeps (the rule may have woken another waiter, or this one: then it does not sleep).
fn register_port_wait(
    objs: &mut ipc::Kobjs,
    handles: &ksys::Handles<'_>,
    reg: &kcore::object::Registry<ipc::KObj>,
    (me, rec, h): (Tid, Option<u32>, Handle),
    filed: &core::cell::Cell<bool>,
) -> thread::Registered {
    let Some(rec) = rec else {
        debug_assert!(false, "a user thread has a wait record");
        return thread::Registered::Poll;
    };
    // (a wait that goes round while still filed stays where it is: filing again would make it the most recent)
    if filed.get() && reg.shared().port_waiting(rec) {
        return thread::Registered::Yes;
    }
    let via = Via {
        table: kcore::hview::Lookup::id(handles),
        handle: h.0,
    };
    let Ok(obj) = ipc::resolve(objs, handles, h, None, abi::rights::Rights::NONE).map(|r| r.id)
    else {
        return thread::Registered::Met;
    };
    let priority = || thread::effective_priority_of(me).unwrap_or(0);
    match objs.view().port_waiter_register(rec, obj, via, priority) {
        Ok(true) => {
            filed.set(true);
            super::call::wake_answer(reg, objs.answer());
            if reg.shared().port_waiting(rec) {
                thread::Registered::Yes
            } else {
                thread::Registered::Met
            }
        }
        Ok(false) => thread::Registered::Met,
        Err(_) => thread::Registered::Poll,
    }
}

/// The port `h` names, and the caller's association with it ended (IPF2: "associated until its next wait on that port").
#[inline(never)]
fn port_leave_named(cx: &mut super::call::CallCx, h: Handle) -> Option<kcore::object::ObjId> {
    let reg = super::registry()?;
    let port = port_of(cx, reg, h)?;
    let assoc = thread::current_port_assoc();
    if assoc.port() == Some(port) {
        // (no rule and so no wake: the caller asks to take next, `port_poll_admitted`)
        cx.objs().view().port_leave(assoc);
    }
    Some(port)
}

/// One poll under the port's concurrency limit (as `hot::poll_admitted`): how many records it wrote (none at the limit).
#[inline(never)]
fn port_poll_admitted(
    cx: &mut super::call::CallCx,
    h: Handle,
    shape: (u64, usize, usize),
    (port, granted): (Option<kcore::object::ObjId>, bool),
) -> Result<usize, ReplyErr> {
    let Some(port) = port else {
        // (a poll that met a port the look did not: what it woke is made before anything can wait, a chain crosses no preemption point)
        let r = port_poll_free(cx, h, shape);
        cx.wake_now();
        return r;
    };
    let admitted = cx
        .objs()
        .view()
        .port_admit(port, granted, thread::current_port_assoc());
    let r = if admitted {
        port_poll_free(cx, h, shape)
    } else {
        Ok(0)
    };
    let took = matches!(r, Ok(n) if n > 0);
    cx.objs()
        .view()
        .port_finish(port, thread::current_port_assoc(), granted, admitted, took);
    cx.wake_now();
    r
}

/// `port_wait_many(port, buffer, capacity, deadline, record_size)` (AB4, OF3): wait until something is ready (the port's READABLE signal: a binding or a user packet), then return up to
/// `capacity` items, oldest first, as records of `record_size` bytes in `buffer` and their count in `a1` (`port_wait` is the system library's wrapper of one
/// record, OD158 (3)). With no `OBJ0` (ORG4).
pub(super) fn port_wait_many(cx: &mut super::call::CallCx, a: [u64; 6]) -> Reply {
    let (h, buf, cap, deadline, rec) =
        ksys::port_wait_many_check(a).map_err(|e| (e, None, None))?;
    let got = port_wait_many_until(cx, h, (buf, cap, rec), deadline)?;
    ksys::port_wait_many_report(got, deadline, take_interrupt)
}

/// One poll of the port over the caller's table (no `HT`: the records are written holding none, OSP4 part 3) and space, made again when its BAD_HANDLE was
/// a sibling's write that had the handle out for a moment (`settled`; a poll that says BAD_HANDLE took nothing).
#[inline(never)]
fn port_poll_free(
    cx: &mut super::call::CallCx,
    h: Handle,
    shape: (u64, usize, usize),
) -> Result<usize, ReplyErr> {
    loop {
        let r = port_poll_once(cx, h, shape);
        let put_back = matches!(r, Err((Status::BadHandle, ..)))
            && settled(cx.ht(), || {
                ipc::resolve_entry(&ksys::Handles::new(cx.ht()), h, abi::rights::Rights::WAIT)
            })
            .is_ok();
        if !put_back {
            return r;
        }
    }
}

/// [`port_poll_free`]'s poll (a frame of its own: KT13).
#[inline(never)]
fn port_poll_once(
    cx: &mut super::call::CallCx,
    h: Handle,
    (buf, cap, rec): (u64, usize, usize),
) -> Result<usize, ReplyErr> {
    let (mut objs, caller) = cx.split();
    let handles = ksys::Handles::new(caller.handles);
    let mut space = ksys::Spaces::of_cell(caller.aspace);
    let mut mem = crate::vmofam::Session::call();
    ksys::port_poll_many(&mut objs, &handles, &mut space, &mut mem, h, buf, cap, rec)
        .map_err(|e| (e, None, None))
}

/// `port_wait_many`'s polls and sleeps: how many records it wrote.
#[inline(never)]
fn port_wait_many_until(
    cx: &mut super::call::CallCx,
    h: Handle,
    shape: (u64, usize, usize),
    deadline: u64,
) -> Result<usize, ReplyErr> {
    let port = port_leave_named(cx, h);
    let mut got = port_poll_admitted(cx, h, shape, (port, false))?;
    while got == 0 && port_may_wait(cx.aspace(), deadline) {
        // (a handle that names no port was reported by the poll)
        let Some(p) = port else {
            break;
        };
        let granted = port_block(cx, h, p, deadline)?;
        got = port_poll_admitted(cx, h, shape, (port, granted))?;
    }
    Ok(got)
}

/// `channel_reply_wait(record, size)` on the full path (IPF1, OD364): the record read, the message written as `channel_write` writes it, then the wait
/// of `port_wait_many` ([`reply_wait_wait`]). The write's errors come first and nothing is waited for; `a2` says whether the message was sent.
pub(super) fn channel_reply_wait(cx: &mut super::call::CallCx, a: [u64; 6]) -> Reply {
    let wait = reply_wait_send(cx, a)?;
    // (the message is queued and this thread waits next: whoever it woke runs on this hart, L24)
    super::wake::ask_sync_wake();
    cx.wake_now();
    // (WN3: the write half, which may have moved handles, ends here; the wait, which moves none, runs on the thread's own section)
    cx.go_to_own();
    reply_wait_wait(cx, wait)
}

/// `channel_reply_wait`'s record read and its write half made: the wait half's arguments. The errors say the message was not sent (`a1`, `a2` 0). A frame of its own
/// (KT13).
#[inline(never)]
fn reply_wait_send(cx: &mut super::call::CallCx, a: [u64; 6]) -> Result<[u64; 6], ReplyErr> {
    let (n, args, wait) = match reply_wait_halves(cx, a) {
        Ok(x) => x,
        Err(e) => return Err((e, Some(0), Some(0))),
    };
    let mut lent = None;
    if let Err((e, _, _)) = super::trap::dispatch_free(cx, n, args, &mut lent) {
        return Err((e, Some(0), Some(0)));
    }
    if let Some(tag) = lent {
        // (the reply is staged: what its reader was lent goes back)
        thread::pi_call_replied(tag.tid as Tid, tag.call_no);
    }
    Ok(wait)
}

/// The record of `channel_reply_wait` split in its halves: the write half's call and arguments, and the wait half's. A frame of its own (KT13).
#[inline(never)]
fn reply_wait_halves(
    cx: &mut super::call::CallCx,
    a: [u64; 6],
) -> Result<(usize, [u64; 6], [u64; 6]), Status> {
    match &reply_wait_read(cx, a) {
        // (CALL2: a record with a reply id answers that call: the write half is a `channel_reply`)
        Ok(rw) if rw.reply_id != 0 => Ok((nr::CHANNEL_REPLY, rw.reply_args(), rw.wait)),
        Ok(rw) => Ok((nr::CHANNEL_WRITE, rw.write, rw.wait)),
        Err(e) => Err(*e),
    }
}

/// The record of `channel_reply_wait` (a frame of its own: KT13).
#[inline(never)]
fn reply_wait_read(cx: &mut super::call::CallCx, a: [u64; 6]) -> Result<ksys::ReplyWait, Status> {
    let (_objs, caller) = cx.split();
    let mut space = ksys::Spaces::of_cell(caller.aspace);
    let mut mem = crate::vmofam::Session::call();
    ksys::reply_wait_record(&mut space, &mut mem, a[0], a[1])
}

/// The wait half of a `channel_reply_wait` whose message **was sent**: `port_wait_many`, its answer with `a2` 1. Nothing past this point may answer
/// a refusal (the call would be made again and the message sent twice): a page of the packet buffer that a pager has not supplied, or that a walk holds off,
/// is waited for **here** and the wait made again.
pub(super) fn reply_wait_wait(cx: &mut super::call::CallCx, a: [u64; 6]) -> Reply {
    #[cfg(feature = "fault-alloc")]
    crate::heap::faultalloc::at_wait_half();
    let r = loop {
        let r = port_wait_many(cx, a);
        if !refused_with_need(&r) {
            break r;
        }
        match need_wait_in_call() {
            Ok(()) => {}
            Err(e) => break Err((e, None, None)),
        }
    };
    thread::push_owed();
    match r {
        Ok((n, _)) => Ok((n, Some(1))),
        Err((e, _, _)) => Err((e, Some(0), Some(1))),
    }
}

/// What a refusal (the carrier, `ksys::refuse`, with its need posted) of a call that **cannot be made again** (its request was sent: `channel_call`'s reply half, `channel_reply_wait`'s wait half) asked for, waited for
/// with the thread's own need, as the trap's remake loop waits (`trap::need_restart`): a page of a pager's VMO, a walk's fence, a bounded look's preemption point,
/// the end of a REPLACE that holds the range a copy meets (NR6).
/// `Ok`: look again. `Err`: the call's answer (the pager's failure, INTERRUPTED for an interrupt or a kill). A refusal with **no need** is a bug (a copy that stops
/// for a page, a fence or a look always posts one, and the caller checks for one): it is BAD_STATE (the kernel has no IO_ERROR status) (NR1).
#[inline(never)]
fn need_wait_in_call() -> Result<(), Status> {
    let Some(need) = crate::vmofam::take_need() else {
        debug_assert!(
            false,
            "a refusal after a request was sent, with no need posted (NR1)"
        );
        return Err(Status::BadState);
    };
    match need.kind() {
        kcore::aspace::NeedKind::Look => {
            crate::irq::window();
            if super::lifecycle::killed_now().is_some() {
                super::calls::look_abandon(need.vmo, need.page);
                return Err(Status::Interrupted);
            }
            Ok(())
        }
        kcore::aspace::NeedKind::Fence => {
            if super::fence::wait(need) {
                Ok(())
            } else {
                Err(Status::Interrupted)
            }
        }
        kcore::aspace::NeedKind::Page => {
            pager_wait(need, true)?;
            // (a wait cut short by a kill is `Ok`: the thread is ending, and the call is not made again for it)
            if super::lifecycle::killed_now().is_some() {
                return Err(Status::Interrupted);
            }
            Ok(())
        }
        // (NR6: a copy into or out of a range a REPLACE of the caller's own space holds: wait for the REPLACE's end, lending it the priority, and copy again. A
        // kill ends the thread; an interrupt answers INTERRUPTED, as for any wait of the call)
        kcore::aspace::NeedKind::SpaceOp { pid, token } => {
            match super::spaceop::wait(pid, token, true) {
                super::spaceop::Waited::Remake => Ok(()),
                super::spaceop::Waited::Interrupted | super::spaceop::Waited::Killed => {
                    Err(Status::Interrupted)
                }
                // (the REPLACE is the caller's own call: never reached, and a sleep for itself would never end)
                super::spaceop::Waited::Own => Err(Status::BadState),
            }
        }
        // (a PI call's need: the futex calls send no request and wait for no reply, so none reaches this wait)
        kcore::aspace::NeedKind::Settle { .. } | kcore::aspace::NeedKind::Stale => {
            debug_assert!(
                false,
                "a settle or stale need after a request was sent (NR9)"
            );
            Err(Status::BadState)
        }
    }
}

/// Did a call that **cannot be made again** answer the refusal carrier with a need posted (`ksys::refuse`, NR9)? Then `need_wait_in_call` waits for it.
fn refused_with_need(r: &Reply) -> bool {
    matches!(r, Err((s, _, _)) if *s == ksys::refuse()) && crate::vmofam::need_pending_mine()
}

/// `channel_call(channel, record)` with no `OBJ0` (ORG4): the request sent, the reply waited for and taken.
pub(super) fn channel_call(cx: &mut super::call::CallCx, a: [u64; 6]) -> Reply {
    // (T215: a big request is copied in before the table's lock, a big reply is copied out after it)
    let staged = super::trap::stage_call_in(a);
    let mut call = None;
    let r = channel_call_inner(cx, a, staged, &mut call);
    // the call is over, whichever way: its record is removed from the caller's end (with the wait's registration, and a reply no read took freed: CALL2), and the
    // priority it lent to the server that read its request goes back (L22; DC1: one take of the donation graph, so after it no donation for this call can be made)
    if let Some(call) = call {
        call_finish(cx, &call);
    }
    let me = thread::current();
    thread::push_owed(); // (the server the request woke for a hand-off is on this hart: if the caller did not block, other harts are offered it, L24)
    thread::pi_call_end(me);
    r
}

/// `channel_call_resume(channel, id, record)` (CALL3): wait again for the reply of a call this thread kept (INTERRUPTED after its server read the request, or a
/// reply that could not be copied out), and take it into the record's reply buffers. Nothing is sent. BAD_STATE for an id the thread does not keep on that channel.
/// The call is the thread's in the donation graph again (at the number it had), and lends to the thread that read its request again; the end is `channel_call`'s.
pub(super) fn channel_call_resume(cx: &mut super::call::CallCx, a: [u64; 6]) -> Reply {
    let mut call = None;
    let r = resume_inner(cx, a, &mut call);
    // (a resumed call ends, or is kept again, as `channel_call`'s: only a call that was registered again is in `call`)
    if let Some(call) = call {
        call_finish(cx, &call);
    }
    let me = thread::current();
    thread::push_owed();
    thread::pi_call_end(me);
    r
}

/// The resume's work up to the reply (a frame of its own: KT13): the call found and registered again, the donation graph told, the reply waited for. The
/// wait registers on the record again, in the sleep, which also looks first: a reply that came while the call was parked is taken at once.
#[inline(never)]
fn resume_inner(cx: &mut super::call::CallCx, a: [u64; 6], call: &mut Option<ksys::Call>) -> Reply {
    let me = thread::current();
    let resumed = resume_begin(cx, me, a, call).map_err(|e| (e, None, None))?;
    thread::pi_call_resume(me, resumed.call_no, resumed.reader.unwrap_or(0));
    match call.as_ref() {
        Some(c) => call_reply(cx, c),
        None => Err((Status::BadState, None, None)),
    }
}

/// The first half of a resume: the record's reply buffers, the end the channel names, the thread's array and the end's list of parked calls (the call off both).
/// A frame of its own (KT13).
#[inline(never)]
fn resume_begin(
    cx: &mut super::call::CallCx,
    me: Tid,
    a: [u64; 6],
    call: &mut Option<ksys::Call>,
) -> Result<kcore::ipc::Resumed, Status> {
    let (mut objs, caller) = cx.split();
    let _ht = super::htlocks::TableLocks::of_cell(caller.handles);
    let mut handles = ksys::Handles::new(caller.handles);
    let mut space = ksys::Spaces::of_cell(caller.aspace);
    let mut mem = crate::vmofam::Session::call();
    let id = a[1];
    let mut ended = None;
    let resumed = ksys::channel_call_resume(
        (&mut objs, &mut handles),
        &mut space,
        &mut mem,
        (me, Handle(a[0]), id, a[2]),
        |end| {
            ended = Some(end);
            thread::keeps_call(end, id)
        },
        call,
    );
    // (the thread's array and the end's list agree: the end's said yes, so this call is no longer parked anywhere. An end that does not hold the call any more (a close of
    // the handle abandoned it) is a stale entry of the array: it goes too, so a live call is never pushed out for it)
    if let Some(end) = ended {
        if resumed.is_ok() || resumed == Err(Status::BadState) {
            thread::unpark_call(end, id);
        }
    }
    resumed
}

fn channel_call_inner(
    cx: &mut super::call::CallCx,
    a: [u64; 6],
    staged: Option<ksys::Staged>,
    made: &mut Option<ksys::Call>,
) -> Reply {
    let call = made.insert(call_send_free(cx, a, staged)?);
    // (the request is queued and this thread blocks next: the server it wakes, made now, runs on this hart, L24)
    super::wake::ask_sync_wake();
    cx.end_send();
    // Wait for the reply to this call (or the peer closing, or the deadline).
    call_reply(cx, call)
}

/// The call is over on the full path, whichever way (a frame of its own: KT13): a call that was **kept** (parked: INTERRUPTED after its server read the request, or
/// a reply that could not be copied out) stays in its end's map and in the thread's array of four, and its request's slots are freed (it can no longer be
/// withdrawn); the fifth the thread keeps ends the oldest. Any other call's record is removed.
#[inline(never)]
pub(super) fn call_finish(cx: &mut super::call::CallCx, call: &ksys::Call) {
    if !call.kept.get() {
        call_end_free(cx, call);
        return;
    }
    release_held(cx, call.held());
    let pushed = thread::park_call(kcore::parkedset::ParkedRef {
        end: call.end,
        id: call.id,
    });
    if let Some(old) = pushed {
        // (the call a fifth park pushed out: its record goes, its reply is freed with its handles closed, and a later reply to it is CALLER_GONE)
        let mut objs = cx.objs();
        let mut mem = crate::vmofam::Session::call();
        // (WN6: the oldest's unread reply may carry up to `MAX_MSG_HANDLES`, and a call kept after a refused refit has no room for a note: its
        // references go straight on the call's dying list)
        ipc::call_end_owed(&mut objs, old.end, old.id, mem.ledger());
        objs.release_noted();
    }
    if let Some(p) = thread::own_part() {
        p.set_kept(call.id);
    }
}

/// The call's end on the full path: its record out of the caller's end (`ksys::channel_call_end`), and its request's slots freed. A frame of its own (KT13).
#[inline(never)]
pub(super) fn call_end_free(cx: &mut super::call::CallCx, call: &ksys::Call) {
    {
        let mut objs = cx.objs();
        let mut mem = crate::vmofam::Session::call();
        ksys::channel_call_end(&mut objs, &mut mem, call);
    }
    release_held(cx, call.held());
}

/// The slots a call's request held for its handles, freed (the call can no longer be withdrawn: it ended or was parked). Under the caller's `HT` alone; a slot that was
/// restored (a withdraw) or is already free is left as it is. Nothing for a call with no handles.
#[inline(never)]
pub(super) fn release_held(cx: &mut super::call::CallCx, held: &[Handle]) {
    if held.is_empty() {
        return;
    }
    let (_, caller) = cx.split();
    caller.handles.with_table_mut(|t| {
        for &h in held {
            t.release_held(h);
        }
    });
}

/// The request half of `channel_call`: the call is this thread's in the donation graph **before** its request is queued (a hot read takes no `OBJ0`, so it could
/// take and commit the request between the enqueue and a begin made after it, and lend nothing, DC1); a refused send ends it. The caller's table is held for the
/// send (`HT` before `AS`).
#[inline(never)]
fn call_send_free(
    cx: &mut super::call::CallCx,
    a: [u64; 6],
    staged: Option<ksys::Staged>,
) -> Result<ksys::Call, ReplyErr> {
    let me = thread::current();
    // (the call's number is the thread's own next: a counter in its donation node, CALL2)
    let id = thread::pi_call_begin(me);
    call_send_held(cx, (me, id), a, staged).inspect_err(|_| thread::pi_call_end(me))
}

/// `call_send_free`'s send, with the caller's table held (a frame of its own: KT13).
#[inline(never)]
fn call_send_held(
    cx: &mut super::call::CallCx,
    (me, id): (Tid, u64),
    a: [u64; 6],
    staged: Option<ksys::Staged>,
) -> Result<ksys::Call, ReplyErr> {
    let (mut objs, caller) = cx.split();
    let _ht = super::htlocks::TableLocks::of_cell(caller.handles);
    let mut handles = ksys::Handles::new(caller.handles);
    let mut space = ksys::Spaces::of_cell(caller.aspace);
    let mut mem = crate::vmofam::Session::call();
    ksys::channel_call_send_staged(
        &mut objs,
        &mut handles,
        (&mut space, &mut mem),
        // (the wait's record: the request's own take registers it on the caller's end, CALL2)
        (me, id, thread::obs_rec(me)),
        a,
        staged,
        take_interrupt,
    )
    .map_err(|e| (e, None, None))
}

/// The reply held for the caller, copied out and committed (OD161), a copy that failed after the claim kept for a resume (CALL3): the reply is back in the record
/// and the call parked. A frame of its own (KT13).
#[inline(never)]
fn call_copied(cx: &mut super::call::CallCx, call: &ksys::Call, d: ksys::Deferred) -> Reply {
    cx.wake_before_waiting(); // (before the yield a chaos kernel makes here)
    crate::chaos::point(crate::chaos::Point::CopyOut);
    let r = super::trap::finish_read_free(cx, d, &mut None).unwrap_or(Err((
        Status::BadState,
        None,
        None,
    )));
    ksys::channel_call_keep_failed(&mut cx.objs(), call, r)
}

/// The wait for `channel_call`'s reply and its taking: a reply that came wins; an interrupt, a deadline or a kill that ended the wait takes the request back if the
/// server has not read it (NOT_DELIVERED, or TIMED_OUT with `a1` 1), else INTERRUPTED (parked) or TIMED_OUT (`a1` 0).
#[inline(never)]
pub(super) fn call_reply(cx: &mut super::call::CallCx, call: &ksys::Call) -> Reply {
    let me = thread::current();
    let mut wait = true;
    loop {
        if core::mem::take(&mut wait) {
            call_sleep(cx, call, me);
        }
        let mut deferred = None;
        // (OSP4 part 3, review m4: nothing to take before the deadline: the reply the wait saw was taken or is held by another read of the end (a hot read,
        // with no `OBJ0`, between the wait's look and this take): wait again, as the call's TIMED_OUT is for the deadline only)
        // (never for a killed caller, whose wait ends at once: it would loop here for ever, re-review A1; `ksys::channel_call_waits_again`)
        let (mut r, again) = call_take(cx, call, &mut deferred);
        // (WN6: the reply was found and not taken, the section having no room for its notes)
        if cx.sec().answer().take_refused() {
            match call_unroomed(cx, call) {
                Unroomed::Take => continue,
                Unroomed::Wait => {
                    cx.end_send();
                    wait = true;
                    continue;
                }
                Unroomed::Over(r) => return r,
            }
        }
        if let Some(d) = deferred {
            // (OD161, as in `trap.rs`: the reply is held by this read, not taken; the copy and the commit follow. A held message is never taken by another
            // read, so the commit always answers)
            r = call_copied(cx, call, d);
        } else if again {
            // (what the take that found nothing woke and owes is settled before the sleep)
            cx.end_send();
            wait = true;
            continue;
        }
        // (MM9) a reply buffer in a page of a pager's VMO that is not there: the reply stays queued; wait for the page here and take the reply
        // again, since a retry by the caller would send the request a second time
        if refused_with_need(&r) {
            // (the server has replied: its lend from this call ends here, so that the wait below lends to whoever it waits for, a walker, OD284)
            thread::pi_call_end(me);
            // (the buffer's page is a pager's to supply: the call waits on its own section, and takes the reply there as after the sleep for it)
            let _ = cx.park();
            match need_wait_in_call() {
                Ok(()) => continue,
                // (the reply is staged: the call is parked for `channel_call_resume`, as for a copy that failed, so the request that was run is not lost, NR1)
                Err(e) => {
                    let parked = ksys::channel_call_park(&mut cx.objs(), call);
                    debug_assert!(
                        parked,
                        "a reply staged for the caller could not be kept (NR1)"
                    );
                    return Err((e, None, None));
                }
            }
        }
        return r;
    }
}

/// What [`call_reply`] does after a take that was refused for room (WN6).
enum Unroomed {
    /// The room is made: take the reply again.
    Take,
    /// The reply could not be kept either, another read of the end holding it: wait for that again.
    Wait,
    /// The call is over: kept (NO_MEMORY with its id), or its caller is being killed.
    Over(Reply),
}

/// The one refit for a reply found (WN6): a section that gave its room back for the sleep makes it again, and a thread's own section, which takes
/// no reply with a handle, is left for one that may. Refused, the call is kept with its reply (`ksys::channel_call_unroomed`). A frame of its own (KT13).
#[inline(never)]
fn call_unroomed(cx: &mut super::call::CallCx, call: &ksys::Call) -> Unroomed {
    cx.sec().answer().clear_refused();
    let made = if cx.sec().own_of_thread() {
        cx.go_to_full()
    } else {
        refit_once(&mut cx.objs())
    };
    if made.is_ok() {
        return Unroomed::Take;
    }
    let killed = super::lifecycle::killed_now().is_some();
    match ksys::channel_call_unroomed(&mut cx.objs(), call, killed) {
        Some(r) => Unroomed::Over(r),
        None => Unroomed::Wait,
    }
}

/// The sleep of `call_reply`: until the reply, the peer closing, a kill, an interrupt or the deadline. The look at the table takes its `HT` (the peek reads the
/// table's room, which only its writer knows).
#[inline(never)]
fn call_sleep(cx: &mut super::call::CallCx, call: &ksys::Call, me: Tid) {
    let Some(reg) = super::registry() else {
        return;
    };
    // (the reply is the server's to make: no section of the hart's is held through the sleep, or through a suspension at its head. A reply with no handle
    // is taken on the own section; one with handles finds no room there and `call_unroomed` makes a full one, WN6. The negative control keeps the
    // hart's, which its wait for room after the wake is about)
    if !cfg!(feature = "fault-wake-waits-for-room") {
        let _ = cx.park();
    }
    let (mut objs, caller) = cx.split();
    let handles = ksys::Handles::new(caller.handles);
    let (cell, aspace) = (caller.handles, caller.aspace);
    thread::wait_prepared(
        || {
            if aspace.killed().is_some() || interrupted_now() {
                return true;
            }
            let _g = cell.lock();
            ksys::channel_call_ready(reg, cell.held_ref(), call, false)
        },
        || register_wait_kind(&mut objs, &handles, me, call.ch, ObsKind::Call(call.id)),
        call.deadline,
    );
    // (the registration stays until the call ends: `call_end_free`. The room the sleep gave back is made again only when there is a reply to
    // take, WN6: `call_unroomed`)
    #[cfg(feature = "fault-alloc")]
    crate::heap::faultalloc::at_call_wake();
    #[cfg(feature = "fault-wake-waits-for-room")]
    awake(&mut objs);
}

/// The take of `call_reply`: the reply into the caller's buffers (or claimed for the copy after), and whether the wait goes round again.
#[inline(never)]
fn call_take(
    cx: &mut super::call::CallCx,
    call: &ksys::Call,
    deferred: &mut Option<ksys::Deferred>,
) -> (Reply, bool) {
    let (mut objs, caller) = cx.split();
    let _ht = super::htlocks::TableLocks::of_cell(caller.handles); // (the reply's handles go into the caller's table: `HT` before `AS`)
    let mut handles = ksys::Handles::new(caller.handles);
    let mut space = ksys::Spaces::of_cell(caller.aspace);
    let mut mem = crate::vmofam::Session::call();
    // (IPK5: nothing to take, and the call is over by its deadline or its caller's kill: the request is taken back if the server has not read it. The clock and
    // the kill are looked at once, so that the wait goes round again exactly when this does not end the call)
    let over = caller.aspace.killed().is_some() || thread::now_ns() >= call.deadline;
    let r = ksys::channel_call_reply_deferred(
        &mut objs,
        &mut handles,
        (&mut space, &mut mem),
        call,
        deferred,
        true,
        (interrupted_now, take_interrupt, || over),
    );
    let again = !over && ksys::channel_call_waits_again(false, call, &r, 0);
    (r, again)
}
