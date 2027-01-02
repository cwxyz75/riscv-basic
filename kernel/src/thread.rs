//! Kernel threads: per-thread kernel stacks, the context switch, and the glue between
//! the pure scheduler core (`kcore::sched_smp::Sched2`: one run queue per hart, SCHED-SMP-SPEC 4.4) and the machine
//! (OS-ARCHITECTURE.md, 8).
//!
//! All scheduler state lives in one `Kernel` value that is only touched with
//! interrupts disabled (`irq::off`). The core decides
//! which thread *should* run; [`reschedule`] compares that with the thread that *is*
//! running and switches stacks if they differ. A switch can happen
//!   * voluntarily (block, sleep, yield, exit, or waking something better), from
//!     ordinary code with interrupts off, or
//!   * on preemption, from the timer interrupt handler, in the middle of the
//!     interrupted thread's trap frame.
//!
//! Either way the thread that is switched out resumes exactly where it left off.
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::panic,
    clippy::unreachable
)] // KT3 (KERNEL-V1-SPEC 7.4): no panic a program can cause; remaining sites carry `#[allow] // INVARIANT:` (scripts/kernel_allows.py)

use crate::arch::Context;
use crate::{heap, irq};
use alloc::boxed::Box;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::cell::UnsafeCell;
use core::ptr::addr_of_mut;
use core::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};
use kcore::kwindow::BootKthread;
use kcore::sched::{Prio, State, Tid};
use kcore::sched2::{HartRq, Home, SchedAttr, DEFAULT_SLACK, MS};
use kcore::sched_smp::{Rqs, Sched2};
use klock::ptab::KernelRetire;
use klock::ttab::{NodeBox, Table};

#[cfg(not(feature = "sched-round-robin"))]
pub type Class = kcore::sched2::FixedPrio;
#[cfg(feature = "sched-round-robin")]
pub type Class = kcore::sched2::RoundRobin;

/// The scheduler: one run queue per hart, placement, push and pull (`kcore::sched_smp`, SCHED-SMP-SPEC 4.4).
type KSched = Sched2<Class, KRqs>;

/// The per-hart run queues, each behind its own lock of class `RQ` (instance: the hart), and the thread table (`klock::ttab`, TTB1): read under the epoch with
/// no lock, written under a lock per shard of class `TT` by the code that inserts a thread (`register_kthread_inner`, `init`, `join_scheduler`) or removes one
/// (`reap_thread`). `Sched2` takes at most two `RQ` locks, in ascending hart order, and never a table lock: a switch, a wake and a lookup take none.
struct KRqs {
    rq: Vec<klock::Spin<HartRq<Class>, crate::lockcheck::Machine>>,
    tab: &'static ThreadTable,
}

/// The kernel's thread table (class `TT`, one instance per shard).
type ThreadTable = Table<ThreadRec, crate::lockcheck::Machine, KernelRetire>;

impl Rqs<Class> for KRqs {
    type Guard<'a> = klock::Guard<'a, HartRq<Class>, crate::lockcheck::Machine>;
    fn len(&self) -> usize {
        self.rq.len()
    }
    #[allow(clippy::indexing_slicing)] // INVARIANT: x is a hart index below the hart count (callers pass harts they were given)
    fn lock(&self, x: usize) -> Self::Guard<'_> {
        self.rq[x].lock()
    }
    fn home(&self, tid: Tid) -> Option<usize> {
        // (an epoch read, no lock: the section is this lookup alone, with interrupts off so that the hart does not move or switch inside it)
        let was = irq::save_and_disable();
        let pin = klock::kdomain::pin();
        let h = self.tab.get(tid, &pin).map(|r| r.home.get());
        drop(pin);
        irq::restore(was);
        h
    }
    fn count(&self) -> usize {
        self.tab.count()
    }
    fn tids(&self) -> Vec<Tid> {
        let was = irq::save_and_disable();
        let pin = klock::kdomain::pin();
        let mut v = Vec::new();
        self.tab.for_each(&pin, |t, _| v.push(t));
        drop(pin);
        irq::restore(was);
        v
    }
}

fn new_class() -> Class {
    Class::default()
}

/// Kernel stack size per thread. 16 KiB since slice T: the deepest any stack went in the whole suite (debug
/// build, every test and the Lua test suite) was about 5.6 KiB (`stack_high_water`), and a test fails if one
/// ever passes three quarters of this.
pub const STACK_BYTES: usize = abi::layout::KSTACK_BYTES as usize;
const CANARY: u64 = 0xdead_c0de_5ca1_ab1e;
/// Words of guard pattern at the bottom of every stack (the overflow detector).
const GUARD_WORDS: usize = 8;

/// Are the guard words of `stack` all still the canary? Volatile reads (T253 item 1): the words are written by whatever overran the
/// stack, outside anything the compiler can see, and a check it could fold away or hoist would be no check.
fn guard_intact(stack: &[u64]) -> bool {
    (0..GUARD_WORDS.min(stack.len())).all(|i| word(stack, i) == CANARY)
}

/// `guard_intact` of the stack whose lowest address is `bottom` (the switch reads a record's bounds, not its `KStack`, so it never touches the cell the reap takes the
/// stack out of): the guard words are read volatile, the same words.
/// Panic if the stack guard of `r`'s thread was damaged (its own frame: the message's formatting stays out of `pick_next`'s).
#[inline(never)]
fn check_guard(r: &ThreadRec, what: &str) {
    if r.stack_bottom != 0 {
        assert!(guard_intact_at(r.stack_bottom), "{what} {}", r.name);
    }
}

fn guard_intact_at(bottom: usize) -> bool {
    (0..GUARD_WORDS).all(|i| {
        // SAFETY: `bottom` is the lowest address of a kernel stack that exists (the thread is alive: the running thread's own, or one that is runnable), whose
        // pages are mapped read-write while it does, and `i` is below the guard's words, inside the stack; the word is read volatile (it may be written by whatever
        // overran the stack).
        unsafe { core::ptr::read_volatile((bottom as *const u64).add(i)) == CANARY }
    })
}

/// Word `i` of a stack, read volatile (the stack may be written by a thread running on it, on this hart or another: T242, T253).
#[allow(clippy::indexing_slicing)] // INVARIANT: callers pass i below the stack's length
fn word(stack: &[u64], i: usize) -> u64 {
    // SAFETY: `&stack[i]` is a valid, aligned word of a mapped kernel stack (the bound is checked by the index).
    unsafe { core::ptr::read_volatile(&stack[i]) }
}

/// What a user thread's return to user mode needs, kept in the thread's own record so that the common return reads it with no big lock (L19):
/// the process, its address-space tag and token, and its address-space cell (as an address: it lives as long as the process, which is torn down
/// only when its last thread has gone). Set whenever the full path installs the thread's space.
#[derive(Clone, Copy)]
pub struct UserBinding {
    pub pid: u64,
    pub tag: kcore::asid::AsTag,
    pub token: u64,
    pub aspace: usize,
    /// The address of the process's handle-table cell (`klock::htcell::HtCell`, in the process's `FBox`): it lives as long as the process, as `aspace`
    /// does (OSP4 part 3: the hot calls take the caller's `HT` through it, `percpu::PerHart::cur_ht`).
    pub handles: usize,
    /// The library text range of the process (AB8).
    pub lib: (u64, u64),
}

/// A thread's record in the thread table (TTB1, OD315 (8)): one per thread, kernel and user, boxed, found by `klock::ttab` under the epoch. **Shared by every
/// reader** (`&ThreadRec`), so each field is one of: immutable from the insert; an atomic; or a cell with its own rule, said where it is. Invariant **TT1** (INVARIANTS):
/// a record is reachable from the table from its insert until its reap; a reader inside an epoch section never sees a freed record; only the record's own
/// thread writes its binding.
pub struct ThreadRec {
    /// The thread's id (set when the record is published, before it is visible).
    tid: Tid,
    name: &'static str,
    /// Nobody will `join` this thread: when it exits, the hart that switches away from it frees it (`finish_switch`).
    detached: bool,
    /// The thread's saved context (`arch::switch` writes it for the thread it switches away from and reads it for the one it switches to; nobody else switches
    /// either, TR1).
    ctx: Box<UnsafeCell<Context>>,
    /// The kernel stack (`None` for the boot thread, which runs on the boot stack, and for a thread that was reaped). Taken only by the reap, **under the
    /// shard's lock** (`reap_thread`), and read by the walks that hold it (`Table::for_each_locked`) and by the thread's own `exit` (`fault-early-reap`).
    stack: UnsafeCell<Option<crate::kstack::KStack>>,
    /// The stack's bounds (0: none), fixed when the record is made: the switch checks the guard words with them, and a trap from user mode starts at `stack_top`.
    stack_bottom: usize,
    stack_top: usize,
    /// The scheduler's cell for this thread (where its record is held, `Sched2`): the same `Arc` the run queue's record holds, so a lookup reads which hart holds
    /// the thread with no lock (`KRqs::home`) and a migration or pull updates it under the run-queue locks it already holds.
    home: Arc<Home>,
    /// What the thread's return to user mode needs (`bind_user`). **Written and read only by the thread itself** (its one writer is
    /// `activate_current_slow_held` for `thread::current()`, and every reader asks for it, through `PerHart::running_rec`), so a plain field, no lock, no atomics:
    /// the switch (which takes `RQ`) orders a write on one hart before a read on the next.
    user: UnsafeCell<Option<UserBinding>>,
    /// The process of `user`, mirrored for the one reader that is another hart's, the panic report (display only: it may see the old pid). 0: none.
    user_pid: AtomicU64,
    /// The thread's observer record (`Registry::obs_rec_of`): a user thread is made with one (WN2), bound where its id is assigned (`register_kthread_inner`) and cleared
    /// when it is retired at the thread's end; a wait registers by it with no look in any map. `u32::MAX`: none (a kernel thread, or a thread that has ended). `Relaxed`: the
    /// value is set before the record is published, and the retire writes it after the thread can make no call.
    obs_rec: AtomicU32,
    /// The thread's own section (WN2; `Section::new_own`), for its waits: made with a user thread, `None` for a kernel thread. **Taken and put back only by the thread
    /// itself** (`own_sec_take`, `own_sec_put`, interrupts off), as `user`; dropped with the record.
    own_sec: UnsafeCell<Option<kcore::fbox::FBox<kcore::observe::Section>>>,
    /// Debug builds: the thread's call holds a section of its hart's (`CallCx`), so it may not sleep for something a program controls. Written and read
    /// by the thread itself.
    #[cfg(debug_assertions)]
    hart_section: core::sync::atomic::AtomicBool,
    /// Debug builds: what the thread has in hand of what it is charged for once (HR2), in one byte so that a check is one load: the full sections taken
    /// and not given back (`SECTIONS`), a hot answer's buffers (`HOT_BUFS`), and that the charge has been given back (`UNCHARGED_BIT`). Written and
    /// read by the thread itself.
    #[cfg(debug_assertions)]
    holds: core::sync::atomic::AtomicU8,
    /// The list of destructions the thread's call has begun and not finished (ORG1, `kcore::dying::Dying`: head, ready, mask), kept between its sections: **the thread's
    /// own**, read and written only by the thread itself (a section installs it into the registry when it opens and takes it out when it ends, `user::call::with_section`),
    /// so no hart reads another thread's list. `Relaxed`: the switch orders one hart's write before the next hart's read.
    dying: [AtomicU32; 3],
    /// Debug builds: the last switch to this thread, for `exited_thread_runs_again`: the hart (plus one) in the high half, the thread it left in the low 48 bits.
    #[cfg(debug_assertions)]
    last_in: AtomicU64,
    /// The thread is inside `user::wake::pay_dying` (its cleanups run with no lock: one that pays again is a no-op, and the outer loop pays what it left).
    paying: core::sync::atomic::AtomicBool,
    /// The addresses of the thread's saved FP and vector copies (0: none), published by the locked paths of `fp` that make, replace or drop them, for the
    /// lock-free return that loads one (OSP4 part 3, `kcore::fp::claim_quiet`). Stored with `Release` by `set_fp_bufs`, loaded with `Acquire` by the switch that
    /// runs the thread.
    fp_bufs: [AtomicUsize; 2],
    /// The display name of a user thread (OF6, NM1: **for display only**): set by `object_set_name`, printed by the dumps, never decided by (the 32 bytes of a
    /// `kcore::name::DisplayName`, word by word, `Relaxed`). **A reader may see a name torn between an old one and a new one**: allowed, it is display only. Empty for a
    /// kernel thread (`name` is its label) and until a program sets one.
    user_name: [AtomicU64; 4],
    /// The thread that is waiting to `join` this one (0: none; a thread is joined once): set by `join` before it looks at the state, read by `exit` after it set
    /// it (`SeqCst` both, with a fence between: one of the two sees the other).
    joiner: AtomicU64,
    /// The user part of a user thread's record (TTB3, OD335): what the syscall layer keeps about it, made by its spawner and **immutable from the insert** (the
    /// part's own fields are atomics and the `THREAD` lock, `ksys::UserPart`). `None` for a kernel thread. Freed with the record at the reap.
    part: Option<kcore::fbox::FBox<ksys::UserPart>>,
    /// The thread's node in the donation graph and what other threads read of it with no lock (TTB2, OD352: `kcore::donate`; the node's lock is of class `PI`,
    /// instance the thread id). Made with the record and **reset at the insert** (`register_kthread_inner`), which knows the id and the base priority.
    pi: Box<PiSlot>,
    /// The thread's place in the futex table (NR10): its sleeper, plain or PI, is this node, so queueing allocates nothing and no futex call is refused for memory. It is
    /// linked only while the thread is inside `futex_wait` or `futex_lock_pi`, by the thread itself and under the bucket's lock, and never freed while linked
    /// (`FutexNode`'s drop stops the kernel on it): the record is reaped only after its thread has left its last call.
    futex: Box<kcore::futex::FutexNode>,
}

/// A thread's slot in the donation graph.
type PiSlot =
    kcore::donate::Slot<klock::Spin<kcore::donate::DonateNode, crate::lockcheck::Machine>>;

/// A slot for a thread at base priority `base` whose id is `tid`, made **in place** on the heap, a part at a time (the slot is 416 bytes: built whole by value it
/// would be on the stack three times over, and a thread record is made on the spawn paths, KT13).
fn pi_slot(tid: Tid, base: Prio) -> Box<PiSlot> {
    let mut b = Box::<PiSlot>::new_uninit();
    let p = b.as_mut_ptr();
    // SAFETY: `p` points to room for a `PiSlot`; each field is written once, through `addr_of_mut!` (no reference to uninitialised memory), and the box is
    // initialised when both are.
    unsafe {
        core::ptr::addr_of_mut!((*p).node).write(klock::Spin::new(
            klock::Class::Pi,
            pi_instance(tid),
            kcore::donate::DonateNode::new(base),
        ));
        core::ptr::addr_of_mut!((*p).side).write(kcore::donate::Side::new(base));
        b.assume_init()
    }
}

/// A free futex node on the heap, made in a frame of its own (NR10; KT13: the record's constructors are on the spawn paths and hold none of it). Made with the record, so a
/// futex call never allocates it.
#[inline(never)]
fn futex_node() -> Box<kcore::futex::FutexNode> {
    Box::new(kcore::futex::FutexNode::new())
}

/// The record's slot is the thread's own from its insert: its id (the lock's instance) and its base priority, set in place before the record is visible.
fn pi_reset(pi: &mut PiSlot, tid: Tid, base: Prio) {
    pi.node.set_instance(pi_instance(tid));
    *pi.node.get_mut() = kcore::donate::DonateNode::new(base);
    pi.side = kcore::donate::Side::new(base);
}

// SAFETY: every field is immutable from the insert, an atomic, or a cell whose rule is stated on it: `ctx` is touched only by the switch of its own thread (TR1),
// `user` and `own_sec` only by the thread itself, `stack` only under the shard's lock (or by the thread's own exit in a negative-control kernel).
unsafe impl Sync for ThreadRec {}
// SAFETY: as above; the record is made on one hart and freed on any (the epoch frees it).
unsafe impl Send for ThreadRec {}

impl ThreadRec {
    /// A record for a thread with this kernel stack (or none) and first context; it is made before the thread has an id (`register_kthread_inner` sets it).
    fn new(
        name: &'static str,
        detached: bool,
        ctx: Box<Context>,
        stack: Option<crate::kstack::KStack>,
    ) -> ThreadRec {
        let (stack_bottom, stack_top) = stack.as_ref().map_or((0, 0), |s| (s.bottom(), s.top()));
        // SAFETY: `UnsafeCell<T>` is `repr(transparent)` over `T`, so a `Box<Context>` is a `Box<UnsafeCell<Context>>`.
        let ctx = unsafe { Box::from_raw(Box::into_raw(ctx) as *mut UnsafeCell<Context>) };
        ThreadRec {
            tid: 0,
            name,
            detached,
            ctx,
            stack: UnsafeCell::new(stack),
            stack_bottom,
            stack_top,
            home: Arc::new(Home::new(0)),
            user: UnsafeCell::new(None),
            user_pid: AtomicU64::new(0),
            obs_rec: AtomicU32::new(u32::MAX),
            own_sec: UnsafeCell::new(None),
            #[cfg(debug_assertions)]
            hart_section: core::sync::atomic::AtomicBool::new(false),
            #[cfg(debug_assertions)]
            holds: core::sync::atomic::AtomicU8::new(0),
            paying: core::sync::atomic::AtomicBool::new(false),
            #[cfg(debug_assertions)]
            last_in: AtomicU64::new(0),
            dying: [
                AtomicU32::new(kcore::object::NIL),
                AtomicU32::new(kcore::object::NIL),
                AtomicU32::new(0),
            ],
            fp_bufs: [AtomicUsize::new(0), AtomicUsize::new(0)],
            user_name: [
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
            ],
            joiner: AtomicU64::new(0),
            part: None,
            pi: pi_slot(0, 1),
            futex: futex_node(),
        }
    }

    /// The context to switch to or from (the switch writes through it: TR1).
    fn ctx_ptr(&self) -> *mut Context {
        self.ctx.get()
    }

    /// The stack, for a reader that holds the shard's lock (or whose thread cannot be reaped: itself).
    ///
    /// # Safety
    /// No reap can take the stack meanwhile: the caller holds the shard's lock, or this is the running thread's own record.
    unsafe fn stack_ref(&self) -> Option<&crate::kstack::KStack> {
        // SAFETY: the caller's contract.
        unsafe { (*self.stack.get()).as_ref() }
    }

    /// Take the stack (the reap, under the shard's lock).
    ///
    /// # Safety
    /// The caller holds the shard's lock of this record.
    unsafe fn take_stack(&self) -> Option<crate::kstack::KStack> {
        // SAFETY: the caller's contract: no other reader or writer of the cell.
        unsafe { (*self.stack.get()).take() }
    }
}

// T254: what a thread's record in the thread table and its boxed context hold of the heap, as the allocator charges it, is paid by the thread's
// record (`kcore::job::KERNEL_THREAD_BYTES`, part of `THREAD_RECORD_BYTES`; the host measures the rest).
const _: () = assert!(
    kcore::job::charged_bytes(klock::ttab::node_bytes::<ThreadRec>() as u64)
        + kcore::job::charged_bytes(core::mem::size_of::<Context>() as u64)
        + kcore::job::charged_bytes(core::mem::size_of::<PiSlot>() as u64)
        + kcore::job::charged_bytes(core::mem::size_of::<kcore::futex::FutexNode>() as u64)
        + kcore::job::charged_bytes(
            (core::mem::size_of::<Home>() + 2 * core::mem::size_of::<usize>()) as u64
        )
        // (WN2: what is made with the thread: its own section, the two rooms of `OWN_NOTES` entries, and its set of kept calls)
        + kcore::job::charged_bytes(core::mem::size_of::<kcore::observe::Section>() as u64)
        + kcore::job::charged_bytes(
            (kcore::observe::OWN_NOTES * core::mem::size_of::<(kcore::object::ObjId, u64, u64)>())
                as u64
        )
        + kcore::job::charged_bytes(
            (kcore::observe::OWN_NOTES * core::mem::size_of::<kcore::object::ObjId>()) as u64
        )
        + kcore::job::charged_bytes(core::mem::size_of::<kcore::parkedset::ParkedSet>() as u64)
        <= kcore::job::KERNEL_THREAD_BYTES
);
// (HR2: the section of the call a thread is in, with its room, or a hot call's buffers, which are no bigger: one or the other wherever the thread can
// leave its hart (`assert_holds_one`), charged apart from the records; `kcore/tests/section_size.rs` measures its heap)
const _: () = assert!(
    kcore::job::charged_bytes(core::mem::size_of::<kcore::observe::Section>() as u64)
        <= kcore::job::THREAD_SECTION_BYTES
);

/// The thread table, set once by `init` (a leaked box: the table lives for good).
static TAB: core::sync::atomic::AtomicPtr<ThreadTable> =
    core::sync::atomic::AtomicPtr::new(core::ptr::null_mut());

/// The thread table.
#[allow(clippy::expect_used)] // INVARIANT: set by `init` before the first use (boot order)
fn tab() -> &'static ThreadTable {
    // SAFETY: the pointer is null or came from a leaked `Box<ThreadTable>` in `init`, which is never freed.
    unsafe { TAB.load(Ordering::Acquire).as_ref() }.expect("thread::init was not called")
}

/// The record of the thread this hart is running, with no lookup and no lock (`PerHart::running_rec`). Interrupts off.
///
/// The reference is as long as the thread runs here: the record is removed only by the reap of an exited thread that has been switched away from
/// (`reap_thread` checks both), and this hart runs the thread.
#[allow(clippy::expect_used)] // INVARIANT: a hart that runs a thread of the scheduler has published its record (`init`, `join_scheduler`, `pick_next`)
fn running_rec() -> &'static ThreadRec {
    running_rec_opt().expect("the hart runs no thread record")
}

fn running_rec_opt() -> Option<&'static ThreadRec> {
    let p = crate::percpu::this().running_rec.load(Ordering::Relaxed);
    // SAFETY: a non-zero value was stored by `publish_running_rec` or `pick_next` from a record of the table that stays whole while this hart runs its thread (see above).
    unsafe { (p as *const ThreadRec).as_ref() }
}

/// Publish the record of the thread `tid`, which this hart is about to run, as this hart's own (boot and the secondary harts' idle threads; `pick_next` does its own).
#[allow(clippy::expect_used)] // INVARIANT: the record was just inserted by the caller
fn publish_running_rec(tid: Tid) {
    let pin = klock::kdomain::pin();
    let r = tab().get(tid, &pin).expect("the record was just inserted");
    crate::percpu::this()
        .running_rec
        .store(r as *const ThreadRec as usize, Ordering::Relaxed);
    drop(pin);
}

/// Run `f` on thread `tid`'s record under the epoch, with no lock (`None`: no such thread). The thread itself (the common case) is found through the hart's
/// own pointer. `f` must not wait or switch (it runs inside a read section).
fn with_rec<T>(tid: Tid, f: impl FnOnce(&ThreadRec) -> T) -> Option<T> {
    let was = irq::save_and_disable();
    let r = if tid == running_here() {
        running_rec_opt().map(f)
    } else {
        let pin = klock::kdomain::pin();
        let r = tab().get(tid, &pin).map(f);
        drop(pin);
        r
    };
    irq::restore(was);
    r
}

/// The scheduler core: its run queues are behind their own per-hart locks (class `RQ`, SCHED-SMP-SPEC task 11), so it is shared by
/// every hart with no lock of its own; each call takes the locks it needs and says which. Set once, by `init`.
static mut SCHED: Option<KSched> = None;

/// What each job's threads have run (SCHED-SMP-SPEC 4.10): charged by the scheduler's run queues, read by `object_get_info`'s JOB topic. Set once, by `init`.
static mut JOB_SCHED: Option<alloc::sync::Arc<kcore::jobsched::JobSchedTable>> = None;

/// The hooks of the ports with a concurrency limit (IPF2), set once by [`set_port_hooks`] (null: no user state, so no port).
static PORT_HOOKS: core::sync::atomic::AtomicPtr<kcore::portwait::PortHooks> =
    core::sync::atomic::AtomicPtr::new(core::ptr::null_mut());

/// Tell `hooks` of every block, wake and exit (IPF2; boot, once, with the user state, before any user thread runs).
pub fn set_port_hooks(hooks: Arc<kcore::portwait::PortHooks>) {
    irq::off(|| sched().set_port_hooks(Arc::clone(&hooks)));
    PORT_HOOKS.store(Arc::into_raw(hooks).cast_mut(), Ordering::Release);
}

fn port_hooks() -> Option<&'static kcore::portwait::PortHooks> {
    // SAFETY: null, or one share of an `Arc` that `set_port_hooks` leaked, so the hooks are never freed.
    unsafe { PORT_HOOKS.load(Ordering::Acquire).as_ref() }
}

/// The running thread's association with a port that has a concurrency limit (IPF2): its own, which only it changes.
pub fn current_port_assoc() -> &'static kcore::portwait::Assoc {
    let was = irq::save_and_disable();
    let a = running_rec().home.port();
    irq::restore(was);
    a
}

/// What this hart's port hooks owe (IPF2): the ports the block hook marked, and the waiting threads whose priority changed. At a point where this hart
/// holds no lock (after a switch, or a `preempt_point`); one load each when nothing is owed. Where a lock is held the work stays listed and a
/// reschedule is asked for, whose switch point does it.
fn drain_port_work() {
    let Some(hooks) = port_hooks() else {
        return;
    };
    let was = irq::save_and_disable();
    let h = hart();
    if hooks.has_marked(h) || hooks.has_refile(h) {
        if crate::deferred::lock_free_here() {
            crate::user::drain_port_work(hooks, h);
        } else {
            crate::percpu::this()
                .need_resched
                .store(true, Ordering::Relaxed);
        }
    }
    irq::restore(was);
}

/// Record what the calling thread's return to user mode needs (the full path). **Only the thread itself writes its binding** (TTB1, TT1): its own record, found through
/// the hart, no lock.
pub fn bind_user(b: UserBinding) {
    let was = irq::save_and_disable();
    if let Some(r) = running_rec_opt() {
        // SAFETY: only the thread itself writes its binding and reads it, and this is that thread, running here with interrupts off (see `ThreadRec::user`).
        unsafe { *r.user.get() = Some(b) };
        r.user_pid.store(b.pid, Ordering::Relaxed);
    }
    irq::restore(was);
}

/// The futex node of the thread this hart is running (`None`: a kernel thread), with no lookup and no lock. The reference lasts as long as the thread runs here (the
/// record is reaped only after the thread has exited and been switched away from).
pub fn own_futex() -> Option<&'static kcore::futex::FutexNode> {
    let was = irq::save_and_disable();
    let n = running_rec_opt()
        .filter(|r| r.part.is_some())
        .map(|r| &*r.futex);
    irq::restore(was);
    n
}

/// The user part of the thread this hart is running, with no lookup and no lock (`None`: a kernel thread). The reference lasts as long as the thread runs here
/// (the record is reaped only after the thread has exited and been switched away from).
pub fn own_part() -> Option<&'static ksys::UserPart> {
    let was = irq::save_and_disable();
    let p = running_rec_opt().and_then(|r| r.part.as_deref());
    irq::restore(was);
    p
}

/// Has a `thread_interrupt` reached the calling thread? Its own flag: no lookup, no lock (TTB3).
pub fn interrupt_pending_own() -> bool {
    own_part().is_some_and(|p| p.interrupt_pending())
}

/// Take the calling thread's interrupt flag (`swap(false, Acquire)`): true if it was set.
pub fn take_interrupt_own() -> bool {
    own_part().is_some_and(|p| p.take_interrupt())
}

/// Does the calling thread owe a stop (its suspend state exists)? Its own flag, no lock.
pub fn stop_owed_own() -> bool {
    own_part().is_some_and(|p| p.stop_owed())
}

/// Has the calling thread register writes to apply to its own frame? Its own flag, no lock.
pub fn regs_owed_own() -> bool {
    own_part().is_some_and(|p| p.regs_owed())
}

/// Set (or clear) thread `tid`'s interrupt flag, then wake it (`wake_id`): in this order, so a sleeper that prepared its park before it looked at the flag
/// either sees it or is woken (PK1, `kcore/tests/thread_flags_concurrency.rs`). True: the thread exists. The store is `SeqCst`-fenced against the wake's
/// compare-and-swap of the park word.
pub fn interrupt_thread(tid: Tid) -> bool {
    let found = with_rec(tid, |r| {
        r.part.as_deref().is_some_and(|p| {
            p.interrupt.store(true, Ordering::Release);
            true
        })
    })
    .unwrap_or(false);
    if found {
        core::sync::atomic::fence(Ordering::SeqCst);
        wake(tid);
    }
    found
}

/// The kernel's directory of user parts (`ksys::PartDir`): the thread table.
pub struct KernelParts;

/// How many user threads have a part that has not left (the backstop's count: `UserState::reserve_thread`, `ksys::total_threads`).
static USER_PARTS: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

/// The one directory.
pub static KERNEL_PARTS: KernelParts = KernelParts;

impl ksys::PartDir for KernelParts {
    fn reserve(&self) -> bool {
        true
    }
    fn with(&self, tid: Tid, f: &mut dyn FnMut(&ksys::UserPart)) -> bool {
        with_rec(tid, |r| match r.part.as_deref() {
            Some(p) => {
                f(p);
                true
            }
            None => false,
        })
        .unwrap_or(false)
    }
    fn each(&self, f: &mut dyn FnMut(Tid, &ksys::UserPart)) {
        let was = irq::save_and_disable();
        let pin = klock::kdomain::pin();
        tab().for_each(&pin, |tid, r| {
            if let Some(p) = r.part.as_deref() {
                f(tid, p);
            }
        });
        drop(pin);
        irq::restore(was);
    }
    fn count(&self) -> usize {
        USER_PARTS.load(Ordering::Acquire)
    }
    fn adopt(&self, _tid: Tid, _part: kcore::fbox::FBox<ksys::UserPart>) {
        // (the kernel's part went into the record at the spawn, `spawn_prepared`)
    }
    fn forget(&self, _tid: Tid) {
        USER_PARTS.fetch_sub(1, Ordering::AcqRel);
    }
}

/// The display name of thread `tid` (OF6, an epoch read, no lock; `None`: no such thread). **For display only (NM1)**; a name being replaced may be read torn.
pub fn user_name(tid: Tid) -> Option<kcore::name::DisplayName> {
    with_rec(tid, |r| {
        kcore::name::DisplayName::from_words(core::array::from_fn(|i| {
            r.user_name.get(i).map_or(0, |w| w.load(Ordering::Relaxed))
        }))
    })
}

/// Replace the display name of thread `tid` (OF6, an epoch read, no lock; `false`: no such thread). Allocates nothing. Word by word: a reader may see the
/// old name and the new one mixed, which is allowed for a display name.
pub fn set_user_name(tid: Tid, name: kcore::name::DisplayName) -> bool {
    let words = name.to_words();
    with_rec(tid, |r| {
        for (cell, w) in r.user_name.iter().zip(words) {
            cell.store(w, Ordering::Relaxed);
        }
    })
    .is_some()
}

/// The panicking hart's thread, if it is a user thread: its display name and its process id, for a report written by the panic handler. **No lock, no look at the
/// table, no check** (TTB1): the hart's own record and its mirrored pid; a name or pid may be stale or torn (display only). `None` for a kernel thread (no process).
pub fn try_user_label() -> Option<(kcore::name::DisplayName, u64)> {
    let r = running_rec_opt()?;
    let pid = r.user_pid.load(Ordering::Relaxed);
    (pid != 0).then(|| {
        (
            kcore::name::DisplayName::from_words(core::array::from_fn(|i| {
                r.user_name.get(i).map_or(0, |w| w.load(Ordering::Relaxed))
            })),
            pid,
        )
    })
}

/// Forget thread `tid`'s observer record (no lock): where the thread's end retires it (the thread can make no call by then).
pub fn clear_obs_rec(tid: Tid) {
    let _ = with_rec(tid, |r| {
        r.obs_rec.store(u32::MAX, Ordering::Relaxed);
    });
}

/// Publish where thread `tid`'s saved FP and vector copies are (`fp`, under the thread's lock): in its record, and on this hart if the thread is the one it runs.
/// The callers are the thread itself (its first use, its slow save or load, `thread_gone`) or a parked thread (`write_fp`, `write_vec` of `thread_write_state`,
/// which require the target stopped and parked: a flag, so the thread may already be switched in on another hart, waiting for its own lock). The switch that runs it loads the record's copy
/// (`pick_next`, `Acquire`), and a thread that was written for reloads its hart's copy before it uses it (`refresh_running_fp_bufs`, from `fp::apply_written` and `fp::mark_present`).
/// P23 of LA6: the claim names the thread, and the box is freed only by the thread's own `thread_gone`, after it cleared the pointer here.
pub fn set_fp_bufs(tid: Tid, bufs: [usize; 2]) {
    let was = irq::save_and_disable();
    let _ = with_rec(tid, |r| {
        for (cell, &b) in r.fp_bufs.iter().zip(bufs.iter()) {
            cell.store(b, Ordering::Release);
        }
    });
    if tid == running_here() {
        publish_run_fp_bufs(crate::percpu::this(), bufs);
    }
    irq::restore(was);
}

/// Reload this hart's copy of where the running thread's saved FP and vector copies are from its record (`fp`, where a write made for a thread that was already
/// switched in elsewhere, waiting for its own lock, has replaced them: its own hart's copy named the old boxes). Interrupts off, called by the thread itself.
pub fn refresh_running_fp_bufs() {
    irq::off(|| {
        if let Some(r) = running_rec_opt() {
            publish_run_fp_bufs(
                crate::percpu::this(),
                [
                    r.fp_bufs[0].load(Ordering::Acquire),
                    r.fp_bufs[1].load(Ordering::Acquire),
                ],
            );
        }
    });
}

/// Hart `h`'s copy of where its running thread's saved FP and vector copies are (`PerHart::run_fp_bufs`). A frame of its own (KT13).
#[inline(never)]
fn publish_run_fp_bufs(h: &crate::percpu::PerHart, bufs: [usize; 2]) {
    for (cell, &b) in h.run_fp_bufs.iter().zip(bufs.iter()) {
        cell.store(b, Ordering::Relaxed);
    }
}

/// Where the thread running on this hart keeps its saved FP and vector copies, as `set_fp_bufs` published them: this hart's own copy, no lock (OSP4
/// part 3, re-review B3). Interrupts off (the caller's thread cannot move between the read and the use).
pub fn running_fp_bufs() -> [usize; 2] {
    let h = crate::percpu::this();
    [
        h.run_fp_bufs[0].load(Ordering::Relaxed),
        h.run_fp_bufs[1].load(Ordering::Relaxed),
    ]
}

/// The running thread's list of destructions (ORG1; no lock): empty for a hart that runs no thread record yet (boot).
pub fn dying_get() -> kcore::dying::Dying {
    let was = irq::save_and_disable();
    let d = running_rec_opt().map_or(kcore::dying::Dying::new(), |r| {
        kcore::dying::Dying::from_words([
            r.dying[0].load(Ordering::Relaxed),
            r.dying[1].load(Ordering::Relaxed),
            r.dying[2].load(Ordering::Relaxed),
        ])
    });
    irq::restore(was);
    d
}

/// Store the running thread's list of destructions (`dying_get`). A hart that runs no record keeps nothing: the list was empty (boot).
pub fn dying_put(d: kcore::dying::Dying) {
    let was = irq::save_and_disable();
    if let Some(r) = running_rec_opt() {
        let w = d.to_words();
        for (cell, v) in r.dying.iter().zip(w) {
            cell.store(v, Ordering::Relaxed);
        }
    }
    irq::restore(was);
}

/// The threads that are paying a dying list now, between `paying_enter` and `paying_leave`. A destruction's body is counted as ended (`Shared::note_shell_ended`)
/// when the payer takes it out for its owner's cleanup, and the cleanup then runs with no lock held: for that stretch nothing else shows the destruction as
/// unfinished (the pager's table entry and its kernel end go in it, a VMO's family release, a job's record), so the leak checks and the settle waits
/// (`collector::busy`) read this too (the red `no_process_or_vmo_survives_init`, runs 48601921010 and after: a pager still in its table when the check looked).
static PAYING: AtomicU64 = AtomicU64::new(0);

/// Is any thread paying a dying list (and so running the cleanups of the bodies it took out)? No lock.
pub fn payers_active() -> bool {
    PAYING.load(Ordering::SeqCst) != 0
}

/// Enter the payment of the running thread's dying list: false if the thread is paying already (further up its stack).
pub fn paying_enter() -> bool {
    let was = irq::save_and_disable();
    let ok = running_rec_opt().is_some_and(|r| !r.paying.swap(true, Ordering::Relaxed));
    if ok {
        PAYING.fetch_add(1, Ordering::SeqCst);
    }
    irq::restore(was);
    ok
}

/// Leave the payment (`paying_enter`).
pub fn paying_leave() {
    let was = irq::save_and_disable();
    if let Some(r) = running_rec_opt() {
        if r.paying.swap(false, Ordering::Relaxed) {
            PAYING.fetch_sub(1, Ordering::SeqCst);
        }
    }
    irq::restore(was);
}

/// Thread `tid`'s cached observer record (`None`: not admitted; no lock).
pub fn obs_rec(tid: Tid) -> Option<u32> {
    with_rec(tid, |r| r.obs_rec.load(Ordering::Relaxed)).filter(|&r| r != u32::MAX)
}

/// What the calling thread's return to user mode needs, if the full path has recorded it: its own record, found through the hart, **no lookup and no lock**
/// (TTB1: the four takes of every full-path call of census gap G2 were this read).
pub fn user_binding() -> Option<UserBinding> {
    let was = irq::save_and_disable();
    // SAFETY: only the thread itself writes its binding and reads it, and this is that thread, running here with interrupts off (see `ThreadRec::user`).
    let b = running_rec_opt().and_then(|r| unsafe { *r.user.get() });
    irq::restore(was);
    b
}

/// The job accounting table.
#[allow(clippy::expect_used)] // INVARIANT: set by `init` before any user thread exists
pub fn job_sched() -> &'static kcore::jobsched::JobSchedTable {
    // SAFETY: written once, by `init` (never again), so after that only shared references exist. The write is not before the other harts start: the other harts are already online and parked, but none of them calls `sched()` or `job_sched()` before it observes `SCHEDULER_READY` (stored with Release after both writes) or has entered the scheduler itself (`in_sched`): a parked hart's timer takes the light path, its IPI handler touches no scheduler state, and every scheduler branch of the trap handler is gated on `scheduler_ready()`; no reader can see it
    // half-written (T242).
    unsafe {
        (*core::ptr::addr_of!(JOB_SCHED))
            .as_deref()
            .expect("thread::init was not called")
    }
}

/// CPU nanoseconds thread `tid` has run so far (0 for a thread the scheduler no longer knows). Callers read it after `charge_running`.
pub fn cpu_ns(tid: Tid) -> u64 {
    let was = irq::save_and_disable();
    let ns = sched().cpu_of(tid).unwrap_or(0);
    irq::restore(was);
    ns
}

/// The calling thread's CPU nanoseconds with its last interval charged (a thread that is ending asks for its final figure; one run-queue lock).
pub fn charge_and_cpu_ns() -> u64 {
    let was = irq::save_and_disable();
    let ns = sched()
        .charge_and_cpu_on(hart(), running_here())
        .unwrap_or(0);
    irq::restore(was);
    ns
}

/// Bring every hart's running thread's accounting up to now (a reader of the accounts calls it first: no tick does it).
pub fn charge_running() {
    let was = irq::save_and_disable();
    sched().charge_all();
    irq::restore(was);
}

/// The user thread `tid` belongs to job `job` from now on: its CPU time is charged there (needs interrupts off, like the rest).
pub fn set_job(tid: Tid, job: u64) {
    let _ = sched().set_job(tid, job);
}

/// The placement policy of wakes (PM4): 0 spread, 1 pack. `false`: the code names no policy.
pub fn set_placement(code: u64) -> bool {
    let Some(policy) = kcore::sched_smp::Policy::from_code(code) else {
        return false;
    };
    sched().set_policy(policy);
    true
}

/// The processes' CPU clocks (OF2): the scheduler's table, which `UserState::clocks` shares.
pub fn clock_table() -> alloc::sync::Arc<kcore::cpuclock::ClockTable> {
    sched().clock_table().clone()
}

/// The scheduler as the CPU clocks' source for the timer table (OF2).
pub fn cpu_source() -> &'static dyn kcore::cpuclock::CpuSource {
    sched()
}

/// The scheduler (every method takes `&self`; interrupts must be off).
#[allow(clippy::expect_used)] // INVARIANT: SCHED is set by `init` before any other hart starts or any scheduler call is made
fn sched() -> &'static KSched {
    // SAFETY: written once, by `init` (called once, from `kmain`), and never again; after that it is only read through a shared reference (`KSched` is internally locked). The
    // write is not before the other harts start: the other harts are already online and parked, but none of them calls `sched()` or `job_sched()` before it observes `SCHEDULER_READY` (stored with Release after both writes) or has entered the scheduler itself (`in_sched`): a parked hart's timer takes the light path, its IPI handler touches no scheduler state, and every scheduler branch of the trap handler is gated on `scheduler_ready()` (T242).
    unsafe {
        (*core::ptr::addr_of!(SCHED))
            .as_ref()
            .expect("thread::init was not called")
    }
}

/// The thread this hart is running (its own record: only this hart writes it).
fn running_here() -> Tid {
    crate::percpu::this().running.load(Ordering::Relaxed)
}
fn set_running(tid: Tid) {
    crate::percpu::this().running.store(tid, Ordering::Relaxed);
}
/// Counts iterations of the idle loop (so a test can see that idle ran).
pub static IDLE_SPINS: AtomicU64 = AtomicU64::new(0);

/// Turn the code that is running (the boot thread) into a thread (its id follows the harts' idle ids) and start the idle
/// thread. Needs the heap. Interrupts must still be off.
#[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under
#[allow(clippy::expect_used)]
// INVARIANT: boot code: the boot thread's priority is valid and the idle and boot records are created once
pub fn init(boot_prio: Prio) {
    // The kernel does no floating point and thread switches do not save FP state:
    // keep the FPU off (sstatus.FS = 0) so any accidental use traps instead of
    // silently corrupting another thread's registers.
    // The same for the vector unit (sstatus.VS, bits 10:9; mandatory in RVA23, OD47): no vector
    // state is saved per thread, so user mode must not be able to use it either.
    // SAFETY: boot, before any user thread has run.
    unsafe { crate::arch::lazy_units_off() };
    let harts = crate::smp::started();
    // (TTB1: four shards per hart, rounded up to a power of two, as the process table's rule; a thread's shard is its id's low bits, so consecutive spawns take
    // consecutive shards' locks)
    let table: &'static ThreadTable = Box::leak(Box::new(ThreadTable::new(
        harts.saturating_mul(4).next_power_of_two(),
        KernelRetire,
    )));
    TAB.store(
        table as *const ThreadTable as *mut ThreadTable,
        Ordering::Release,
    );
    // (STR14: the table of the donation graph's hold nodes: each hart makes its own, room for as many as the objects backstop allows twice over, a file's and a stream's for
    // every object that could be one)
    let hold_max = kcore::limits::Backstops::for_ram(
        crate::kmem::stats().memory_frames.saturating_mul(4096),
        crate::kstack::max_slots() as usize,
    )
    .objects
    .saturating_mul(2);
    let hold_table: &'static HoldTable =
        Box::leak(Box::new(HoldTable::new(harts, hold_max, KernelRetire)));
    HOLDS.store(
        hold_table as *const HoldTable as *mut HoldTable,
        Ordering::Release,
    );
    let sched = KSched::over(KRqs {
        rq: (0..harts)
            .map(|h| klock::Spin::new(klock::Class::Rq, h as u32, HartRq::new(new_class())))
            .collect(),
        tab: table,
    })
    .with_process_clocks({
        // (T335 F: a clock record for every process the backstop allows, and for the slots a dead process's threads still hold until the scheduler reaps them: at most one for each
        // kernel-stack slot, which bounds the scheduler's records; the backstop is the one `user::fresh_state` derives)
        let b = kcore::limits::Backstops::for_ram(
            crate::kmem::stats().memory_frames.saturating_mul(4096),
            crate::kstack::max_slots() as usize,
        );
        b.processes
            .saturating_add(crate::kstack::max_slots() as usize)
    })
    .with_clock(crate::timer::now_ns); // (charge the running thread at every settle: no tick does it)
                                       // a wake never switches: the hart looks at its queues at its next defined point (`preempt_point`, SCHED-SMP-SPEC X7)
                                       // (KLIM1: the CPU accounting records are the job directory's slots', a view of the ledger's)
    let job_table =
        alloc::sync::Arc::new(kcore::jobsched::JobSchedTable::over(crate::kmem::ledger()));
    sched.set_job_table(job_table.clone());
    // SAFETY: the one write (see `job_sched`): `init` runs once, with interrupts off on the boot hart, and no other hart reads `JOB_SCHED` until `SCHEDULER_READY` is set.
    unsafe { *addr_of_mut!(JOB_SCHED) = Some(job_table) };
    sched.set_deferred(true);
    // only hart 0 is part of the scheduler until the others join (`join_scheduler`)
    for h in 1..harts {
        sched.set_online(h, false);
    }
    // hart 0's clock starts now, as a secondary's does when it joins (the clock runs: `dtb::init_timebase` set its rate): the boot thread's
    // first charge is then for the time since here, not for the whole boot since the clock's zero (T168 (3); with RT budgets enforced that would
    // book the boot to the boot thread's real-time share)
    let now = now_ns();
    INIT_NS.store(now, Ordering::Relaxed);
    sched.set_clock(0, now);
    // (the boot thread's record is in the table before its scheduler record exists, as every thread's is: `adopt_current_published`)
    let boot_thread = ThreadRec::new("boot", false, Box::default(), None);
    let boot_home = boot_thread.home.clone();
    let mut boot_rec = Some(NodeBox::new(boot_thread));
    let boot = sched
        .adopt_current_published(
            0,
            SchedAttr {
                prio: boot_prio,
                rr: false,
            },
            Some(0),
            &boot_home,
            |tid| {
                if let Some(mut n) = boot_rec.take() {
                    n.value_mut().tid = tid;
                    pi_reset(&mut n.value_mut().pi, tid, boot_prio);
                    table.insert(tid, n);
                }
            },
        )
        .expect("boot thread");
    if let Some(n) = crate::dtb::ff_value("tid") {
        sched.fast_forward_tid(n); // (AB3, test builds)
    }
    let idle0 = sched.idle(0);
    // hart 0's idle thread (the other harts use their own boot context when they join): the scheduler made its id and its cell, this gives it a stack, a first
    // instruction and its record in the table
    let mut idle_thread = new_boot_kthread(BootKthread::BootIdle, "idle", idle_main, 0);
    if let Some(home) = sched.idle_home(0) {
        idle_thread.home = home;
    }
    let mut idle_node = NodeBox::new(idle_thread);
    idle_node.value_mut().tid = idle0;
    pi_reset(&mut idle_node.value_mut().pi, idle0, 0);
    table.insert(idle0, idle_node);
    // SAFETY: the one write (see `sched`): `init` runs once, with interrupts off on the boot hart, and no other hart reads `SCHED` until `SCHEDULER_READY` is set.
    unsafe { *addr_of_mut!(SCHED) = Some(sched) };
    set_running(boot);
    publish_running_rec(boot);
    crate::percpu::this()
        .in_sched
        .store(true, Ordering::Release);
    SCHEDULER_READY.store(true, Ordering::Release);
}

/// The clock when `init` built the scheduler (hart 0's scheduler clock starts there).
static INIT_NS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// The clock when the scheduler was built (`init`).
pub fn init_ns() -> u64 {
    INIT_NS.load(Ordering::Relaxed)
}

/// Hart `h`'s scheduler clock (the time of its last settle).
pub fn sched_clock_on(h: usize) -> u64 {
    let was = irq::save_and_disable();
    let t = sched().now_on(h);
    irq::restore(was);
    t
}

/// Set once `init` has finished: the secondary harts then join the scheduler.
static SCHEDULER_READY: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
/// How many harts have joined (hart 0 counts from the start).
static JOINED: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(1);

/// The dense index of the calling hart.
fn hart() -> usize {
    crate::percpu::this().index.load(Ordering::Relaxed)
}

/// Is the calling hart part of the scheduler (it has an idle thread and may run threads)?
pub fn scheduler_ready() -> bool {
    crate::percpu::this().in_sched.load(Ordering::Acquire)
}

/// Has the boot hart finished `init` (so the other harts may join)?
pub fn scheduler_exists() -> bool {
    SCHEDULER_READY.load(Ordering::Acquire)
}

pub fn joined() -> usize {
    JOINED.load(Ordering::SeqCst)
}

/// A secondary hart joins the scheduler: its boot context becomes its idle thread (pinned to it)
/// and it never returns.
#[allow(clippy::unreachable)] // INVARIANT: a secondary hart that cannot join the scheduler cannot run; the loop never returns
pub fn join_scheduler() -> ! {
    irq::off(|| {
        let h = hart();
        // the hart's boot context becomes its idle thread (the scheduler made the id and its cell when it was built)
        let tid = sched().idle(h);
        sched().set_clock(h, now_ns());
        sched().set_online(h, true);
        let mut idle = ThreadRec::new("idle", false, Box::default(), None);
        if let Some(home) = sched().idle_home(h) {
            idle.home = home;
        }
        let mut node = NodeBox::new(idle);
        node.value_mut().tid = tid;
        pi_reset(&mut node.value_mut().pi, tid, 0);
        tab().insert(tid, node);
        set_running(tid);
        publish_running_rec(tid);
        crate::percpu::this()
            .in_sched
            .store(true, Ordering::Release);
        JOINED.fetch_add(1, Ordering::SeqCst);
        // Anything that became runnable for this hart while it was starting (its poke was forgotten or
        // arrived before it was ready) is looked at now, not at the next tick (T65).
        reschedule_this_hart();
    });
    irq::enable();
    idle_main(0);
    unreachable!()
}

/// The idle loop of SCHED-SMP-SPEC 3.9: with interrupts off, look at the hart's queues; if anything is queued or a mark is set,
/// switch; otherwise `wfi`, which returns when an enabled interrupt is pending even with `sstatus.SIE` clear, so a wake that
/// lands after the check (it has enqueued and sent its IPI) cannot be slept through, and then enable interrupts, which takes
/// the interrupt that woke the hart. (Today's 1 ms tick would end the sleep anyway; with no tick, L13, this is the whole protocol.)
/// A hart whose next timer event is further away than this (or has none) suspends through the firmware instead of `wfi` (PM2).
const SUSPEND_AFTER: u64 = MS;

/// `debug_stat` 209 to 213 (T213): sums over every hart of the counters a benchmark reads before and after (209 reschedule IPIs received, 210 retentive
/// suspends, 211 halt idles, 212 nanoseconds idle), and 213 the idle policy a boot argument asked for.
#[inline(never)]
fn idle_stat(which: u64) -> u64 {
    use core::sync::atomic::Ordering::Relaxed;
    if which == 213 {
        return u64::from(idle_mode());
    }
    // (T206: 214 interrupts taken inside a syscall's `irq::window()` since boot, 215 the windows made)
    if which == 214 {
        return crate::trap::WINDOW_TRAPS.load(Relaxed);
    }
    if which == 215 {
        return crate::irq::WINDOWS.load(Relaxed);
    }
    (0..crate::percpu::count())
        .map(|h| {
            let p = crate::percpu::hart(h);
            match which {
                209 => p.resched_ipis.load(Relaxed),
                210 => p.idle_suspend.load(Relaxed),
                211 => p.idle_wfi.load(Relaxed),
                _ => p.idle_ns.load(Relaxed),
            }
        })
        .sum()
}

/// The idle policy (T213 M4, controls that separate the emulator's halt cost from the kernel's): 0 the normal one, 1 `idle=nosuspend` (never the firmware's
/// suspend), 2 `idle=spin` (never halt). Read from the command line once.
fn idle_mode() -> u8 {
    static MODE: core::sync::atomic::AtomicU8 = core::sync::atomic::AtomicU8::new(255);
    let m = MODE.load(Ordering::Relaxed);
    if m != 255 {
        return m;
    }
    let m = if crate::dtb::boot_arg_present("idle=spin") {
        2
    } else {
        u8::from(crate::dtb::boot_arg_present("idle=nosuspend"))
    };
    MODE.store(m, Ordering::Relaxed);
    m
}

fn idle_main(_: usize) {
    // (LA1: this hart's idle loop; the other threads' tags come back with them at a switch, so this one does after each)
    {
        let was = irq::save_and_disable();
        crate::census::set_path(crate::census::path::IDLE);
        irq::restore(was);
    }
    loop {
        IDLE_SPINS.fetch_add(1, Ordering::Relaxed);
        crate::stalldiag::idle_pass(hart());
        let was = irq::save_and_disable();
        if hart_idle_step() {
            // (a hart going offline spins until it is empty, so a late `switched` or a record in transit is noticed)
            irq::restore(was);
            core::hint::spin_loop();
            continue;
        }
        // (ODV1: a wake this hart owes a deferred-work worker, made where no lock is held: idle entry is one of the points, and before the looks below, so the worker it wakes is seen)
        crate::deferred::kick_owed();
        // (a switch that a tick or a reschedule IPI over this thread found owed and left to this loop, `idle_interrupted`: made here, with no lock;
        // the interrupt's handler makes it itself, OD322)
        if sched().current_on(hart()) != running_here() {
            irq::restore(was);
            irq::off(reschedule);
            continue;
        }
        // (negative control `fault-skip-poke`: the idle hart's only wake is a poke, which that kernel drops; a tick must not rescue it)
        if !cfg!(feature = "fault-skip-poke") && sched().idle_has_work(hart()) {
            irq::restore(was);
            irq::off(reschedule_this_hart);
            continue;
        }
        if crate::heap::needs_service()
            && crate::percpu::this().hart_state.load(Ordering::Acquire)
                == crate::percpu::HART_ONLINE
        {
            irq::off(crate::heap::service); // an idle hart is a safe point too
        }
        // (OSP5, review finding 9: the object slots and blocks this hart retired come back here too, so a hart that destroyed a burst and then idles does
        // not strand them in its epoch bag; a safe point: no lock held, no read section open. Interrupts stay off, as `reclaim_slots` needs nothing
        // else; a look that gave nothing back, because a section elsewhere still holds the epoch, goes on to the halt rather than spinning)
        if klock::kdomain::pending()
            && crate::percpu::this().hart_state.load(Ordering::Acquire)
                == crate::percpu::HART_ONLINE
            && klock::kdomain::reclaim_slots() > 0
        {
            irq::restore(was);
            continue;
        }
        // (T303, OD210: free kernel-stack slots past the mark are trimmed at this safe point, with no lock held: one batch, a shootdown each,
        // then a fresh look, so that work which arrived meanwhile runs before the next batch)
        // (nothing more this hart can do for the trim: the slots past the mark are cached on other harts, asked for them: go on to the halt)
        if crate::kstack::needs_trim()
            && crate::percpu::this().hart_state.load(Ordering::Acquire)
                == crate::percpu::HART_ONLINE
            && irq::off(crate::kstack::trim_step)
        {
            irq::restore(was);
            continue;
        }
        // (the debug build's audit of the books, asked for by every sixteenth process teardown: made here, where it costs no call its time, T335)
        #[cfg(debug_assertions)]
        if crate::ledger::debug_asked()
            && crate::percpu::this().hart_state.load(Ordering::Acquire)
                == crate::percpu::HART_ONLINE
        {
            irq::restore(was);
            crate::ledger::debug_audit_if_asked();
            continue;
        }
        // (T321, OD251, the shape of OD218's batch: while the memory-pressure level is LOW or worse, an idle hart drops clean pages of pagers' VMOs, a leaf of
        // a page index at a time, each batch under the locks it needs with a shootdown for each address space it changed, then a fresh look)
        if kcore::reclaim::RECLAIM_PENDING.load(Ordering::Acquire)
            && crate::ledger::PRESSURE.level() >= kcore::pressure::Level::Low
            && kcore::reclaim::IDLE.due(now_ns())
            && crate::percpu::this().hart_state.load(Ordering::Acquire)
                == crate::percpu::HART_ONLINE
        {
            irq::restore(was);
            let dropped = crate::user::reclaim_pass(
                kcore::reclaim::IDLE_BATCH,
                kcore::reclaim::IDLE_STEPS,
                crate::user::Between::Nothing,
            );
            // (a batch that dropped nothing backs the idle harts off: the pages were aged or are in use, and doing it again at once is work for nothing)
            kcore::reclaim::IDLE.done(now_ns(), dropped);
            if dropped > 0 {
                continue;
            }
            // (nothing dropped: the pages were aged, or are in use. Interrupts go off again and this look at the idle state goes on to the halt; the next
            // wake takes another batch)
            let _ = irq::save_and_disable();
        }
        // (T324, OD254: the same for the anonymous pages, with a swap area attached: an idle hart queues the write-out of pages nothing used, a leaf at a time)
        if kcore::swap::SWAP_PENDING.load(Ordering::Acquire)
            && kcore::swap::on()
            && crate::ledger::PRESSURE.level() >= kcore::pressure::Level::Low
            && kcore::swap::IDLE.due(now_ns())
            && crate::percpu::this().hart_state.load(Ordering::Acquire)
                == crate::percpu::HART_ONLINE
        {
            irq::restore(was);
            let queued = crate::user::swap_pass(
                kcore::reclaim::IDLE_BATCH,
                kcore::reclaim::IDLE_STEPS,
                crate::user::Between::Nothing,
            );
            kcore::swap::IDLE.done(now_ns(), queued);
            if queued > 0 {
                continue;
            }
            let _ = irq::save_and_disable();
        }
        // (MLK3: the places dead families hold on the notice, reclaim and swap queues, which the call tails left for want of enough dead ones to be worth a sweep:
        // an idle hart takes them back, a bounded step at a time)
        if crate::vmofam::scrub_due()
            && crate::percpu::this().hart_state.load(Ordering::Acquire)
                == crate::percpu::HART_ONLINE
        {
            irq::restore(was);
            if crate::vmofam::scrub_idle() {
                continue;
            }
            let _ = irq::save_and_disable();
        }
        // (again, interrupts off to the halt: a tick or IPI taken during a pass above, with interrupts on, may have left a switch to this loop)
        if sched().current_on(hart()) != running_here() {
            irq::restore(was);
            irq::off(reschedule);
            continue;
        }
        let ev = program_timer(); // (an idle hart with nothing queued and no sleeper arms nothing: no timer interrupt at all)
        if idle_mode() == 2 {
            // (`idle=spin`: look again at once, never halting)
            irq::restore(was);
            core::hint::spin_loop();
            continue;
        }
        let idle_from = now_ns();
        let me = crate::percpu::this();
        // A long idle (the next event more than `SUSPEND_AFTER` away, or none) goes through the firmware's retentive suspend; a short
        // one, or firmware without it, uses `wfi` (PM2, KERNEL-V1-SPEC 5.5). Both return when an interrupt is pending, with interrupts
        // off, which is the point of the protocol above (the architecture resumes on any pending and individually enabled interrupt).
        let long = ev.is_none_or(|e| e > idle_from.saturating_add(SUSPEND_AFTER));
        // (a hart about to halt for a long idle, in a suspend or a `wfi`, gives its frame cache, its runs and its kernel-stack slots back first, but only while frames
        // are tight (FC1, T255, MLK4): a hart that sleeps between two calls would otherwise give them back and take them again at every call, the take per call
        // the caches are there to avoid (smoke run 48283487358: 500 threads made and ended on four harts took `PALLOC` 332 to 397 times, nearly all on `idle`, as each child
        // ran on a sleeping hart that flushed its frames when the child ended and refilled them for the next). They are bounded (the frames' mark leaves room for
        // every hart's cache, `fcache::tight_marks`), counted as free by the ledger, and given back at the next safe point when frames become tight and when
        // the hart goes offline in `hart_idle_step`)
        if long && crate::kmem::frames_tight() {
            if me.frame_cache.mirror() != 0 {
                crate::kmem::flush_frame_cache();
            }
            if me.run_cache.mirror() != 0 {
                crate::heap::flush_run_cache();
            }
            if me.slot_cache.mirror() != 0 {
                crate::kstack::flush_cache();
            }
        }
        crate::stalldiag::before_halt(hart(), idle_from, ev);
        // (the latency trace: the span ends before the halt, which an interrupt ends at once, and another begins after it)
        crate::latency::interrupts_on();
        crate::pause::halting();
        if idle_mode() == 0 && long && crate::smp::suspend_retentive() {
            me.idle_suspend.fetch_add(1, Ordering::Relaxed);
        } else {
            me.idle_wfi.fetch_add(1, Ordering::Relaxed);
            crate::arch::cpu_idle();
        }
        crate::pause::halted();
        crate::latency::switch_in();
        crate::stalldiag::after_halt(hart(), now_ns(), || sched().idle_has_work(hart()));
        me.idle_ns
            .fetch_add(now_ns().saturating_sub(idle_from), Ordering::Relaxed);
        irq::restore(was);
    }
}

/// The hart's own part of going offline and coming back (PM1), taken by its idle loop with interrupts off. Returns whether the hart must look again at once
/// (it is draining). Draining: move the records homed here away (`evacuate`); when none are left, give back what is cached per hart (frames, heap magazines),
/// flush the TLB and leave the shootdown and poke sets. Starting: flush the TLB, rejoin the scheduler with the current clock, then enter the shootdown set.
fn hart_idle_step() -> bool {
    use crate::percpu::{HART_DRAINING, HART_OFFLINE, HART_ONLINE, HART_STARTING};
    let me = crate::percpu::this();
    match me.hart_state.load(Ordering::Acquire) {
        HART_DRAINING => {
            if sched().is_scheduler_online(hart()) {
                return false; // (the call has published Draining but `offline_commit` has not been made, or the call was refused: nothing to drain yet)
            }
            // (OF1) the kernel timer objects homed here go to an online hart too: they fire there from now on
            let timers_left = crate::user::timers::evacuate(hart());
            let left = sched().evacuate(hart()).saturating_add(timers_left);
            // (what moved away may be a sleeper whose timer is now on a hart asleep with nothing armed, or a thread queued there: those harts are marked and must look)
            send_pokes(hart());
            if left != 0 {
                return true;
            }
            // (the epoch bag, which no other hart can empty: what is due goes back, a part at a time, before the caches it frees into are returned)
            // (nothing given back and items left: another hart is inside a read section, and the next round looks again)
            if klock::kdomain::reclaim_slots() > 0 || klock::kdomain::pending() {
                return true;
            }
            // (the magazines first: an emptied slab's frame goes to this hart's frame cache since T271, so the cache is flushed after them, FC1)
            crate::heap::return_magazines();
            crate::heap::flush_run_cache();
            crate::kstack::flush_cache();
            crate::kmem::flush_frame_cache();
            // (LGS2: this hart's stock of commit goes back to the counter; a refusal would sum it anyway, but an offline hart keeps none)
            crate::kmem::machine().drain_hart(crate::percpu::this().index.load(Ordering::Relaxed));
            crate::arch::tlb_flush_all();
            // (KERNEL-V1-SPEC 5.3: this hart is out of every address space's `ran_on` before it is out of `online`: it has no translation of any, and a hart
            // that returns flushes again before it installs one, so a shootdown that skips it in between loses nothing)
            // (`forget_hart` has preemption points: nothing here relies on staying on this hart's run state across it, and the hart is draining)
            crate::user::forget_hart(crate::percpu::this().index.load(Ordering::Relaxed));
            me.online.store(false, Ordering::SeqCst);
            crate::user::publish_harts_online(); // (T236: the data page's count, after the flag and before the caller sees Offline)
            crate::pause::forget_armed(); // (T287: what it armed before going offline must not read as overdue when it comes back)
            me.hart_state.store(HART_OFFLINE, Ordering::Release);
            false
        }
        HART_STARTING => {
            crate::arch::tlb_flush_all();
            crate::arch::icache_flush_local(); // (code may have changed while this hart was out of the `fence.i` set)
            sched().finish_online(hart(), now_ns());
            me.online.store(true, Ordering::SeqCst);
            crate::quiesce::park_if_held(); // (MLK1: the frame ledger's audit may have read the online flags before this one was set)
            crate::user::publish_harts_online(); // (T236: as above, before the caller sees Online)
            me.hart_state.store(HART_ONLINE, Ordering::Release);
            false
        }
        _ => false,
    }
}

/// `hart_set_online` (PM1): take hart `v` out of the scheduler or bring it back, and return when it has got there. `BadState`: it is the last online hart, a thread is
/// pinned to it, or it is in the middle of the other change; `TimedOut`: it did not get there (a bug: the call leaves it as it is).
pub fn hart_set_online(v: u64, online: bool) -> Result<(), abi::status::Status> {
    use crate::percpu::{HART_DRAINING, HART_OFFLINE, HART_ONLINE, HART_STARTING};
    use abi::status::Status;
    let v = usize::try_from(v).map_err(|_| Status::InvalidArgs)?;
    if v >= crate::smp::started() {
        return Err(Status::InvalidArgs);
    }
    let st = crate::percpu::hart(v);
    let (from, through, to) = if online {
        (HART_OFFLINE, HART_STARTING, HART_ONLINE)
    } else {
        (HART_ONLINE, HART_DRAINING, HART_OFFLINE)
    };
    if st.hart_state.load(Ordering::Acquire) == to {
        return Ok(());
    }
    // One change of a hart at a time (IOMMU4): an offline call reads the other harts' states to choose where the interrupt routes go,
    // and a second call making one of them Draining in the meantime would leave none to choose. A call while another runs: BAD_STATE.
    static CHANGING: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
    if CHANGING
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return Err(Status::BadState);
    }
    let r = hart_change(st, v, online, (from, through, to));
    CHANGING.store(false, Ordering::Release);
    r
}

fn hart_change(
    st: &crate::percpu::PerHart,
    v: usize,
    online: bool,
    (from, through, to): (u8, u8, u8),
) -> Result<(), abi::status::Status> {
    use crate::percpu::HART_ONLINE;
    use abi::status::Status;
    if st
        .hart_state
        .compare_exchange(from, through, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return Err(Status::BadState);
    }
    if !online {
        // IOMMU-SPEC 8.5: every interrupt route on it moves first, to the online hart with the fewest routes, and only if the hart may
        // go at all. A refusal changes nothing: BAD_STATE (the last hart, a pinned thread), NO_MEMORY (the others have too few free
        // identities). A hart that is Draining is no target, so nothing moves back to it.
        // (OLF4, P34, P35: `AIA` is held across the three steps, so no route is placed in between, and the hart's idle step starts to
        // drain only once it is out of the scheduler, after its routes moved. The pin is held by the hart's run-queue lock: the
        // reservation closes the door on a new pinned thread under it)
        let r = crate::aia::with_routes_held(|routes| {
            sched().offline_reserve(v).map_err(|_| Status::BadState)?;
            if let Err(e) = routes.evacuate(v) {
                sched().offline_cancel(v);
                return Err(e);
            }
            sched().offline_commit(v);
            Ok(())
        });
        if let Err(e) = r {
            st.hart_state.store(HART_ONLINE, Ordering::Release);
            return Err(e);
        }
        // (IOMMU7: a vector that moved has its entry rewritten to the new identity and fenced, with no lock held; the old identity
        // keeps taking messages on this hart, which still takes its file's, until the fence)
        crate::iommu::settle_moves();
    }
    crate::smp::send_ipi(v, crate::percpu::IPI_RESCHED);
    let give_up = now_ns().saturating_add(2_000_000_000);
    while st.hart_state.load(Ordering::Acquire) != to {
        if now_ns() > give_up {
            return Err(Status::TimedOut);
        }
        crate::smp::send_ipi(v, crate::percpu::IPI_RESCHED);
        // (the hart leaves by the scheduler's own work)
        bounded_sleep(|| sleep_ns(100_000));
    }
    if !online {
        // (ODV1, defensive: an offline hart stays in its idle loop and keeps arming and serving the starvation bound itself, so nothing is lost here; the other online
        // harts also re-program their timers now, so a worker still waiting is looked at by more than one. A reschedule interrupt ends in `program_timer`, which includes
        // `deferred::starve_deadline`)
        if crate::deferred::starve_deadline().is_some() {
            for i in (0..crate::smp::started()).filter(|&i| i != v) {
                if crate::percpu::hart(i).hart_state.load(Ordering::Acquire)
                    == crate::percpu::HART_ONLINE
                {
                    crate::smp::send_ipi(i, crate::percpu::IPI_RESCHED);
                }
            }
        }
    }
    Ok(())
}

/// The state of hart `v` for `hart_info`: 0 offline, 1 starting, 2 online, 3 draining. `None`: no such hart.
pub fn hart_state_of(v: u64) -> Option<u64> {
    let v = usize::try_from(v)
        .ok()
        .filter(|&v| v < crate::smp::started())?;
    Some(u64::from(
        crate::percpu::hart(v).hart_state.load(Ordering::Acquire),
    ))
}

/// First Rust code of every new thread (called from the assembly trampoline).
#[no_mangle]
extern "C" fn thread_bootstrap(entry: usize, arg: usize, path: usize) -> ! {
    // (LA1: the thread's id in the lock census, before anything takes a lock: it was carried here in a saved register of its first context)
    let _ = crate::census::enter(path as u16);
    // A new thread starts inside a context switch, with interrupts off and no lock held by the thread that switched here (G4); its first
    // run takes no object lock (OSP7): the switch's finish and the reap of the thread before it take the scheduler's and the thread table's own locks.
    crate::latency::switch_in();
    switch_done();
    reap_prev();
    irq::enable();
    // SAFETY: `entry` is the `fn(usize)` that `spawn` stored, round-tripped through
    // a register as an address.
    let entry: fn(usize) = unsafe { core::mem::transmute(entry) };
    entry(arg);
    exit()
}

/// (self-test; the boot's kernel threads come through `spawn_boot`) Create a thread. It runs `entry(arg)` and then exits. It may preempt the caller
/// at once if it has a higher priority.
#[cfg_attr(feature = "release", allow(dead_code))]
pub fn spawn(name: &'static str, prio: Prio, entry: fn(usize), arg: usize) -> Tid {
    spawn_with(name, prio, entry, arg, false)
}

/// A thread nobody joins: when it exits, the hart that switches away from it frees its stack and record.
#[allow(dead_code)]
pub fn spawn_detached(name: &'static str, prio: Prio, entry: fn(usize), arg: usize) -> Tid {
    spawn_with(name, prio, entry, arg, true)
}

/// The affinity new threads get unless asked otherwise: hart 0 (S5c1; S5c2 lets them migrate).
pub static DEFAULT_AFFINITY: core::sync::atomic::AtomicUsize =
    core::sync::atomic::AtomicUsize::new(0);

fn default_affinity() -> Option<usize> {
    let a = DEFAULT_AFFINITY.load(Ordering::Relaxed);
    (a != usize::MAX).then_some(a)
}

/// Is there room to create a user thread (CNT1)? Checked before the creation commits anything; the margin is far above the number of
/// creations that can be in flight between the check and the spawn (one per hart).
pub fn user_thread_ids_left() -> bool {
    sched().tid_headroom(4096)
}

/// (self-test, the end-of-range boot, T261 A5) Is there room for `margin` more thread ids of any kind?
#[cfg(not(feature = "release"))]
pub fn tid_headroom(margin: u64) -> bool {
    sched().tid_headroom(margin)
}

/// Create one of the boot's kernel threads (SFU2): it takes the [`BootKthread`] it is, so the window's slot for it is counted (`kwindow::BOOT_THREADS`).
/// `scripts/check_docs.py` refuses the creation of a kernel thread outside this file and the self-tests that does not come through here.
pub fn spawn_boot(
    kind: BootKthread,
    name: &'static str,
    prio: Prio,
    entry: fn(usize),
    arg: usize,
) -> Tid {
    let thread = new_boot_kthread(kind, name, entry, arg);
    register_kthread(boxed(thread), prio, default_affinity(), 0, DEFAULT_SLACK)
}

/// `spawn_boot` for a thread born with its process's CPU clock (OF2): the first thread of a program the boot loader starts, with what a user thread is
/// made with (`prepare_wait_state`).
pub fn spawn_boot_clocked(
    kind: BootKthread,
    name: &'static str,
    prio: Prio,
    entry: fn(usize),
    arg: usize,
    clock: kcore::cpuclock::ClockTag,
    (mut part, wait): (Option<kcore::fbox::FBox<ksys::UserPart>>, WaitState),
) -> Tid {
    let mut thread = new_boot_kthread(kind, name, entry, arg);
    wait.give(&mut thread, part.as_deref_mut());
    if part.is_some() {
        USER_PARTS.fetch_add(1, Ordering::AcqRel);
    }
    thread.part = part;
    register_kthread(boxed(thread), prio, None, clock, DEFAULT_SLACK)
}

/// (self-test; the boot's kernel threads come through `spawn_boot`) Create a thread that may run on any hart, whatever the default is.
#[cfg_attr(feature = "release", allow(dead_code))]
pub fn spawn_free(name: &'static str, prio: Prio, entry: fn(usize), arg: usize) -> Tid {
    spawn_with_affinity(name, prio, entry, arg, false, None)
}

/// (self-test) `spawn_free` for a process's thread: born with its process's CPU clock (OF2), so its first charge is already the process's.
#[cfg_attr(feature = "release", allow(dead_code))]
pub fn spawn_free_clocked(
    name: &'static str,
    prio: Prio,
    entry: fn(usize),
    arg: usize,
    clock: kcore::cpuclock::ClockTag,
) -> Tid {
    let thread = new_kthread(name, entry, arg, false);
    register_kthread(boxed(thread), prio, None, clock, DEFAULT_SLACK)
}

/// (self-test) Create a thread that runs only on hart `hart`.
#[cfg(any(not(feature = "release"), feature = "release-suite"))]
pub fn spawn_on(name: &'static str, prio: Prio, entry: fn(usize), arg: usize, hart: usize) -> Tid {
    spawn_with_affinity(name, prio, entry, arg, false, Some(hart))
}

/// (self-test) Create a detached thread that runs only on hart `hart`.
#[cfg(not(feature = "release"))]
pub fn spawn_detached_on(
    name: &'static str,
    prio: Prio,
    entry: fn(usize),
    arg: usize,
    hart: usize,
) -> Tid {
    spawn_with_affinity(name, prio, entry, arg, true, Some(hart))
}

fn spawn_with(name: &'static str, prio: Prio, entry: fn(usize), arg: usize, detached: bool) -> Tid {
    spawn_with_affinity(name, prio, entry, arg, detached, default_affinity())
}

fn spawn_with_affinity(
    name: &'static str,
    prio: Prio,
    entry: fn(usize),
    arg: usize,
    detached: bool,
    affinity: Option<usize>,
) -> Tid {
    let thread = new_kthread(name, entry, arg, detached);
    register_kthread(boxed(thread), prio, affinity, 0, DEFAULT_SLACK)
}

/// A thread's record in its table node. **A record goes down the spawn path as this, never by value:** the path is the deepest the
/// kernel has (the scheduler's maps grow and split under it, KT13), and each frame a record passed through by value held a copy of it.
#[inline(never)]
fn boxed(thread: ThreadRec) -> NodeBox<ThreadRec> {
    heap::nofail(|| NodeBox::new(thread))
}

#[allow(clippy::expect_used)] // INVARIANT: the priority passed by kernel code is valid (it was chosen in this crate)
fn register_kthread(
    thread: NodeBox<ThreadRec>,
    prio: Prio,
    affinity: Option<usize>,
    clock: kcore::cpuclock::ClockTag,
    slack: u64,
) -> Tid {
    // (class N: the scheduler's queues, timers and maps grow here, and a thread that has been made cannot be refused; `prepare_user_thread` made the
    // room that can be refused: the stack. The one refusal left is a pin to a hart that is offline or going offline, which the kernel's own threads
    // and the test-only pin do not ask for)
    register_kthread_inner(thread, prio, affinity, clock, slack)
        .expect("valid priority, an online hart")
}

fn register_kthread_inner(
    thread: NodeBox<ThreadRec>,
    prio: Prio,
    affinity: Option<usize>,
    clock: kcore::cpuclock::ClockTag,
    slack: u64,
) -> Option<Tid> {
    irq::off(|| {
        heap::nofail(|| {
            // (the record's room is made here, before any lock: nothing is allocated under the shard's lock, KT9; the thread's own cell is the one its record
            // holds, which the scheduler's record shares)
            let mut thread = thread;
            let home = thread.value_mut().home.clone();
            let mut node = Some(thread);
            let table = tab();
            // (P6 of LA6, TTB1: the record goes into the table **before the thread can run**: `spawn_published` calls the first closure after it chose the id and
            // before it made the scheduler's record and queued it, so a hart that pulls or wakes the new thread finds its record, and the insert moved from the
            // `TT` hold the spawn used to be made under to the shard's lock)
            let tid = sched()
                .spawn_published(
                    hart(),
                    SchedAttr { prio, rr: false },
                    affinity,
                    clock,
                    slack,
                    &home,
                    |tid| {
                        if let Some(mut n) = node.take() {
                            n.value_mut().tid = tid;
                            pi_reset(&mut n.value_mut().pi, tid, prio);
                            // (WN2: a user thread's wait record is its own from here, before it can run)
                            let rec = n.value_mut().obs_rec.load(Ordering::Relaxed);
                            if rec != u32::MAX {
                                if let Some(shared) = crate::user::obj_shared() {
                                    shared.obs_bind(rec, tid);
                                }
                            }
                            if let Some(p) = n.value_mut().part.as_deref_mut() {
                                p.published(tid);
                                p.set_slack_default(slack);
                            }
                            table.insert(tid, n);
                        }
                    },
                    |tid| {
                        if let Some((d, (stack, rec))) = table.remove_with(tid, |r| {
                            // SAFETY: inside `remove_with`, the shard's lock is held, and the thread never ran: nothing else takes the stack.
                            let stack = unsafe { r.take_stack() };
                            Some((stack, r.obs_rec.load(Ordering::Relaxed)))
                        }) {
                            drop(stack); // (after the shard's lock, as the reap does)
                            if let Some(shared) = crate::user::obj_shared() {
                                shared.obs_retire(rec); // (bound above; no record, `u32::MAX`, is left alone)
                            }
                            table.retire(d);
                        }
                    },
                )
                .ok()?;
            note_resched();
            Some(tid)
        })
    })
}

/// The pinned thread of `debug_stat` 380 (OLF4; test kernels): its id, 0 for none, and the word that tells it to end.
#[cfg(not(all(feature = "release", not(feature = "release-suite"))))]
static PIN_PROBE: AtomicU64 = AtomicU64::new(0);
#[cfg(not(all(feature = "release", not(feature = "release-suite"))))]
static PIN_PROBE_END: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

#[cfg(not(all(feature = "release", not(feature = "release-suite"))))]
fn pin_probe(_arg: usize) {
    loop {
        prepare_block(); // (before the look: a wake that comes after it counts)
        if PIN_PROBE_END.load(Ordering::SeqCst) {
            irq::off(|| {
                let _ = sched().cancel_block_on(hart());
            });
            return;
        }
        block();
    }
}

/// Make a kernel thread pinned to hart `h` that waits until `end_pin_probe` (`debug_stat` 380: a suite test's only way to name a hart in a
/// creation). Whether it was made: false when the hart is offline or going offline (the refusal `spawn_published` decides under that hart's run-queue
/// lock), there is no such hart, or one is there already. No lock is held.
#[cfg(not(all(feature = "release", not(feature = "release-suite"))))]
pub fn start_pin_probe(h: usize) -> bool {
    if h >= crate::smp::started() || PIN_PROBE.load(Ordering::SeqCst) != 0 {
        return false;
    }
    PIN_PROBE_END.store(false, Ordering::SeqCst);
    let thread = new_kthread("pin_probe", pin_probe, 0, false);
    match register_kthread_inner(boxed(thread), 20, Some(h), 0, DEFAULT_SLACK) {
        Some(tid) => {
            PIN_PROBE.store(tid, Ordering::SeqCst);
            true
        }
        None => false,
    }
}

/// End the probe and wait until it is gone. Whether there was one.
#[cfg(not(all(feature = "release", not(feature = "release-suite"))))]
pub fn end_pin_probe() -> bool {
    let tid = PIN_PROBE.swap(0, Ordering::SeqCst);
    if tid == 0 {
        return false;
    }
    PIN_PROBE_END.store(true, Ordering::SeqCst);
    wake(tid);
    join(tid)
}

/// What a user thread's waits need, made with the thread (WN2): its wait record, its own section and its set of kept calls. No wait admits or
/// allocates any of them. Dropping it frees them and gives the record back.
pub struct WaitState {
    obs: kcore::observe::ObsHold<'static, kcore::ipc::KObj>,
    sec: kcore::fbox::FBox<kcore::observe::Section>,
    calls: kcore::fbox::FBox<kcore::parkedset::ParkedSet>,
}

impl WaitState {
    /// Into the record and the user part of a thread that is not published yet; the record index is bound where the id is assigned.
    fn give(self, thread: &mut ThreadRec, part: Option<&mut ksys::UserPart>) {
        *thread.obs_rec.get_mut() = self.obs.keep();
        *thread.own_sec.get_mut() = Some(self.sec);
        debug_assert!(part.is_some(), "a user thread has its user part");
        if let Some(part) = part {
            part.set_calls(self.calls);
        }
    }
}

/// `None`: no memory, with nothing kept. (A record is never the shortage: the table has one for every kernel-stack slot.)
pub fn prepare_wait_state() -> Option<WaitState> {
    let obs = crate::user::obj_shared()?.obs_hold();
    debug_assert!(obs.is_some(), "a wait record for every kernel-stack slot");
    Some(WaitState {
        obs: obs?,
        sec: kcore::observe::Section::new_own().ok()?,
        calls: kcore::fbox::FBox::try_new(kcore::parkedset::ParkedSet::new()).ok()?,
    })
}

/// The calling thread's own section, taken out for a call (WN3 is the first to run one on it). `None`: a kernel thread, or it is out already.
pub fn own_sec_take() -> Option<kcore::fbox::FBox<kcore::observe::Section>> {
    irq::off(|| {
        // SAFETY: the running thread's own record, with interrupts off: only the thread itself reads or writes `own_sec` once the record is published.
        unsafe { (*running_rec().own_sec.get()).take() }
    })
}

/// Note that the calling thread's call holds (`true`) or no longer holds a section of its hart's (`call::CallCx`). Debug builds only.
pub fn hold_hart_section(held: bool) {
    #[cfg(debug_assertions)]
    crate::irq::off(|| {
        running_rec()
            .hart_section
            .store(held, core::sync::atomic::Ordering::Relaxed)
    });
    #[cfg(not(debug_assertions))]
    let _ = held;
}

/// `ThreadRec::holds`: a hot answer's buffers are held.
#[cfg(debug_assertions)]
const HOT_BUFS: u8 = 0x80;
/// `ThreadRec::holds`: the thread has given its charge back and not yet ended.
#[cfg(debug_assertions)]
const UNCHARGED_BIT: u8 = 0x40;
/// `ThreadRec::holds`: the full sections held.
#[cfg(debug_assertions)]
const SECTIONS: u8 = 0x3f;

/// Change the calling thread's `holds` and give what it was before (`None`: no thread yet). The thread's own record, which it alone writes, so a load
/// and a store; interrupts off only to stay on the hart while the record is found.
#[cfg(debug_assertions)]
fn change_holds(f: impl FnOnce(u8) -> u8) -> Option<u8> {
    let was = irq::save_and_disable();
    let held = running_rec_opt().map(|r| {
        let held = r.holds.load(Ordering::Relaxed);
        r.holds.store(f(held), Ordering::Relaxed);
        held
    });
    irq::restore(was);
    held
}

/// A take that the rule refuses. What is counted is cleared first, because the panic's own path turns interrupts on and switches.
#[cfg(debug_assertions)]
#[cold]
#[inline(never)]
#[track_caller]
#[allow(clippy::panic)] // INVARIANT: a debug kernel's check of a rule the thread's charge stands on
fn refuse_holds(held: u8, what: &str) -> ! {
    let _ = change_holds(|_| 0);
    let (sections, bufs) = (held & SECTIONS, held & HOT_BUFS != 0);
    if held & UNCHARGED_BIT != 0 {
        panic!("a thread that has given its charge back is at {what}");
    }
    panic!("{sections} full sections and {bufs} hot buffers held at {what}");
}

/// Note that the calling thread took (`true`) or gave back a full section (not its own). **A take is wrong in a thread that already holds one, or a hot
/// answer's buffers**, whether or not a switch follows: the takes that are legal beside another say so ([`note_section_beside`]). Debug builds only.
#[inline]
#[track_caller]
pub fn note_full_section(taken: bool) {
    #[cfg(debug_assertions)]
    if !taken {
        let _ = change_holds(|h| {
            if h & SECTIONS == 0 {
                h
            } else {
                h.saturating_sub(1)
            }
        });
    } else if let Some(held) = change_holds(|h| h.saturating_add(1)) {
        if held != 0 {
            refuse_holds(held, "a take of a full section");
        }
    }
    let _ = taken;
}

/// A take beside what the thread holds (HR2), by a caller that keeps interrupts off from the take to the give back: no window and no block is in between
/// (`call::with_section`, `CallCx::new_with`). One closure opens a window inside it, `lifecycle::cpu_subject_gone`, on paths where the thread holds nothing
/// else; the check at the window is what would catch another. Debug builds only.
#[inline]
#[track_caller]
pub fn note_section_beside() {
    #[cfg(debug_assertions)]
    {
        debug_assert!(
            !irq::enabled(),
            "a section taken beside another with interrupts on"
        );
        let _ = change_holds(|h| h.saturating_add(1));
    }
}

/// Does the calling thread hold a full section? Debug builds know; a release `fault-alloc` kernel answers yes (`faultalloc::reap_left`).
#[cfg(feature = "fault-alloc")]
pub fn holds_full_section() -> bool {
    #[cfg(debug_assertions)]
    return change_holds(|h| h).is_some_and(|h| h & SECTIONS != 0);
    #[cfg(not(debug_assertions))]
    true
}

/// Note that the calling thread holds (`true`) or no longer holds the buffers of a hot call's answer; taken while it holds a section is wrong, as
/// [`note_full_section`]. Debug builds only: `held` is not asked otherwise (a release kernel pays nothing for the note).
#[inline]
#[track_caller]
pub fn note_hot_bufs(held: impl FnOnce() -> bool) {
    #[cfg(debug_assertions)]
    if !held() {
        let _ = change_holds(|h| h & !HOT_BUFS);
    } else if let Some(was) = change_holds(|h| h | HOT_BUFS) {
        if was & !HOT_BUFS != 0 {
            refuse_holds(was, "a take of a hot answer's buffers");
        }
    }
    let _ = held;
}

/// **A thread has one full section or one set of a hot answer's buffers, never two of these, wherever it can leave its hart** (HR2): what lets the
/// charge made at its creation be for one section. And a thread that has given its charge back does not leave its hart before it ends. Asked where a
/// debug kernel's thread can leave its hart: at a block, at a window, at a preemption point that switches, and (`calls::switch_point`) on a fault's
/// path. One load. Interrupts off.
#[cfg(debug_assertions)]
#[track_caller]
pub fn assert_holds_one(what: &str) {
    let Some(r) = running_rec_opt() else { return };
    let held = r.holds.load(Ordering::Relaxed);
    if held > 1 && held != HOT_BUFS {
        refuse_holds(held, what);
    }
}

/// The threads between giving their charge back and ending, and the most there have been at once (debug builds; `debug_stat` 457).
#[cfg(debug_assertions)]
static UNCHARGED: AtomicU64 = AtomicU64::new(0);
#[cfg(debug_assertions)]
static UNCHARGED_PEAK: AtomicU64 = AtomicU64::new(0);

/// The calling thread has given its charge back (HR2, `lifecycle::thread_over`): from here to its end it is not switched out, so there is at most one such
/// thread a hart. Debug builds only (`assert_holds_one`).
pub fn note_uncharged() {
    #[cfg(debug_assertions)]
    {
        debug_assert!(!crate::irq::enabled(), "uncharged with interrupts on");
        if change_holds(|h| h | UNCHARGED_BIT).is_some() {
            let now = UNCHARGED.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
            UNCHARGED_PEAK.fetch_max(now, Ordering::Relaxed);
        }
    }
}

/// The most threads there have been at once with their charge given back (0 in a release build).
pub fn uncharged_peak() -> u64 {
    #[cfg(debug_assertions)]
    return UNCHARGED_PEAK.load(Ordering::Relaxed);
    #[cfg(not(debug_assertions))]
    0
}

/// **No call sleeps holding a section of its hart's** (`CallCx::park`): such a section has room for a wake of every thread there is, and a program decides
/// how long the sleep is and how many threads are in it. Asked at every point a thread blocks.
#[track_caller]
fn assert_no_hart_section() {
    #[cfg(debug_assertions)]
    crate::irq::off(|| assert_holds_one("a block"));
    // (two negative controls keep the hart's section through a sleep on purpose, for their own test to catch)
    #[cfg(debug_assertions)]
    if !cfg!(any(
        feature = "fault-wait-on-hart-section",
        feature = "fault-wake-waits-for-room"
    )) {
        let held = crate::irq::off(|| {
            running_rec()
                .hart_section
                .load(core::sync::atomic::Ordering::Relaxed)
        });
        assert!(!held, "a call sleeps holding a section of its hart's");
    }
}

/// Run `f`, whose sleeps end by the kernel's own work or the machine's (a deferred worker's completion, a device's answer) and not when a program
/// likes: a call holding a section of its hart's may make them.
pub fn bounded_sleep<R>(f: impl FnOnce() -> R) -> R {
    #[cfg(debug_assertions)]
    let held = crate::irq::off(|| {
        running_rec()
            .hart_section
            .swap(false, core::sync::atomic::Ordering::Relaxed)
    });
    let r = f();
    #[cfg(debug_assertions)]
    hold_hart_section(held);
    r
}

/// The section [`own_sec_take`] gave goes back to the calling thread's record.
pub fn own_sec_put(s: kcore::fbox::FBox<kcore::observe::Section>) {
    let old = irq::off(|| {
        // SAFETY: as in `own_sec_take`.
        unsafe { (*running_rec().own_sec.get()).replace(s) }
    });
    debug_assert!(old.is_none(), "a thread has one own section");
}

/// A user thread's kernel stack, its spare FP and vector records and its wait state, made before the call that creates the thread changes anything (KT9, T177, T388: running out
/// of stack or register-state memory is `NO_MEMORY` for `thread_spawn` and `process_start`, with nothing done, and the thread's first use of either unit
/// allocates nothing). Dropping it frees them.
pub struct PreparedThread(kcore::fbox::FBox<Prepared>);

/// What a `PreparedThread` holds (in a box of its own: the value is passed down the spawn's frames, KT13).
struct Prepared {
    stack: crate::kstack::KStack,
    spares: crate::fp::Spares,
    wait: WaitState,
}

pub fn prepare_user_thread() -> Option<PreparedThread> {
    let stack = crate::kstack::alloc_for_user()?;
    let spares = crate::fp::make_spares()?;
    let wait = prepare_wait_state()?;
    kcore::fbox::FBox::try_new(Prepared {
        stack,
        spares,
        wait,
    })
    .ok()
    .map(PreparedThread)
}

/// Spawn a detached thread that may run on any hart, on the stack `prepare_user_thread` made.
pub fn spawn_prepared(
    p: PreparedThread,
    name: &'static str,
    prio: Prio,
    entry: fn(usize),
    arg: usize,
    pin: Option<usize>,
    (clock, mut part): (
        kcore::cpuclock::ClockTag,
        Option<kcore::fbox::FBox<ksys::UserPart>>,
    ),
) -> Tid {
    // (class N from here: the stack and the register-state records were the room that could be refused)
    heap::nofail(|| {
        // (the record is built in a frame of its own, which is gone before the spawn goes down: KT13, [`boxed`])
        let thread = user_record(p, name, entry, arg, part.take());
        // (a thread made by another has its creator's timer slack, as Linux's; the creator is the thread running here, in `thread_spawn` or `process_start`)
        let slack = irq::off(|| sched().timer_slack_of(running_here())).unwrap_or(DEFAULT_SLACK);
        register_kthread(thread, prio, pin, clock, slack)
    })
}

/// The record of the user thread [`spawn_prepared`] spawns, complete, in its table node.
#[inline(never)]
fn user_record(
    p: PreparedThread,
    name: &'static str,
    entry: fn(usize),
    arg: usize,
    mut part: Option<kcore::fbox::FBox<ksys::UserPart>>,
) -> NodeBox<ThreadRec> {
    let Prepared {
        stack,
        spares,
        wait,
    } = p.0.into_inner();
    // (before the record is published, nobody else can see the part: the spares go in with no lock)
    if let Some(part) = part.as_deref_mut() {
        part.set_spares(spares.fp, spares.vec);
    }
    let mut thread = kthread_on(stack, name, entry, arg, true);
    wait.give(&mut thread, part.as_deref_mut());
    // (TTB3, P6: the user part goes into the record **before** it is published, complete: the record is in the table with it before the thread can run)
    if part.is_some() {
        USER_PARTS.fetch_add(1, Ordering::AcqRel);
    }
    thread.part = part;
    boxed(thread)
}

/// Where the timers of `tids` sit, for a failure message (T287, T49: a stopped vCPU shows every deadline on an online hart that has
/// not taken it; a timer left behind shows a deadline on the offline hart): per thread its home hart, its state and its deadline
/// relative to now (microseconds; negative: overdue), then per hart its next event relative to now ("none": nothing).
#[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under (an SMP test's failure message)
pub fn timer_report(tids: &[Tid]) -> alloc::string::String {
    use core::fmt::Write as _;
    let rel = |t: u64, now: u64| -> i64 {
        if t >= now {
            (t.saturating_sub(now) / 1000) as i64
        } else {
            0i64.saturating_sub((now.saturating_sub(t) / 1000) as i64)
        }
    };
    let mut out = alloc::string::String::new();
    let was = irq::save_and_disable();
    let now = now_ns();
    {
        let sc = sched();
        for &t in tids {
            match sc.record(t) {
                Some(r) => {
                    let _ = write!(
                        out,
                        " thread {t}: hart {} {:?} deadline {};",
                        r.home.get(),
                        r.state,
                        r.deadline
                            .map_or(alloc::string::String::from("none"), |d| alloc::format!(
                                "{:+}",
                                rel(d, now)
                            ))
                    );
                }
                None => {
                    let _ = write!(out, " thread {t}: gone;");
                }
            }
        }
        let _ = write!(out, " next events:");
        for h in 0..crate::smp::started() {
            match sc.next_event_on(h) {
                Some(e) => {
                    let _ = write!(out, " {h}: {:+}", rel(e, now));
                }
                None => {
                    let _ = write!(out, " {h}: none");
                }
            }
        }
    }
    irq::restore(was);
    out
}

/// The test-only pin (T226, OD160; `debug_stat` 219, test kernels): the next user thread that thread `creator` creates is placed only on the hart
/// the creator runs on when it creates it: (creator tid + 1) << 8, or 0 for none. One slot: the suite is the only caller.
static SPAWN_PIN: AtomicU64 = AtomicU64::new(0);

/// Pin the next user thread the calling thread creates to the hart it creates it on (`debug_stat` 219).
#[cfg_attr(
    all(feature = "release", not(feature = "release-suite")),
    allow(dead_code)
)] // (a release kernel answers 219 with 0)
pub fn pin_next_spawn() {
    SPAWN_PIN.store(current().saturating_add(1) << 8, Ordering::SeqCst);
}

/// The affinity of a user thread the current thread's creating call (`thread_spawn`, `process_start`) makes: its hart if the creator asked
/// for the pin, free placement otherwise. Called first in the call, so the slot is consumed by it whatever its outcome (a refused call
/// leaves no pin for a later one; so the call made again after a refusal for room helped a pending drain, OMM4's `help_after_refusal`, is
/// not pinned: a test that pins a spawn does not make it at its job's limit with a drain pending).
pub fn take_spawn_pin() -> Option<usize> {
    let want = current().saturating_add(1) << 8;
    (SPAWN_PIN.load(Ordering::Relaxed) == want
        && SPAWN_PIN
            .compare_exchange(want, 0, Ordering::SeqCst, Ordering::Relaxed)
            .is_ok())
    .then(hart)
}

/// A kernel thread's stack and first context. The stack comes from frames, not the heap, and has a guard page below it
/// (`kstack.rs`).
///
/// **This cannot fail for want of a slot (OD294).** The window's kernel part (`kcore::kwindow::kernel_slots`) has a slot for each kernel thread the kernel's
/// own code makes (the boot hart's idle thread, the boot loader's first program and the serial bridge beside it, the collector, and in a test kernel the self-tests' threads), a user thread's stack is
/// counted against the other part (the thread backstop, until it is reaped), and no call a program can make creates a kernel thread. What is left is memory
/// for the stack's four frames, which these callers have at boot or, in a test kernel, from the kernel's reserve (`limits::RESERVE_KERNEL_THREADS`); a kernel
/// that has none cannot run, and a debug kernel says which of the two it was.
#[allow(clippy::panic)] // INVARIANT: see above: not reachable from a program; frames for a kernel thread's stack at boot (or from the reserve): running out is the kernel's own bug
fn new_kthread(name: &'static str, entry: fn(usize), arg: usize, detached: bool) -> ThreadRec {
    let Some(stack) = crate::kstack::alloc() else {
        panic!("no stack for a kernel thread (the window's kernel slots, `kwindow::BOOT_THREADS`, or the memory for its frames, ran out)");
    };
    kthread_on(stack, name, entry, arg, detached)
}

/// A boot kernel thread's stack and first context: `new_kthread` for one of [`BootKthread`] (the kind is the creator's statement of which slot of the window's
/// kernel part it takes: `kcore::kwindow::BOOT_THREADS`).
fn new_boot_kthread(
    _kind: BootKthread,
    name: &'static str,
    entry: fn(usize),
    arg: usize,
) -> ThreadRec {
    new_kthread(name, entry, arg, false)
}

/// Check that the kernel threads alive are exactly those the boot makes (SFU2, OD303): called once the collector is in place and before the first user thread,
/// by a kernel whose self-tests have ended, and again when the console's bridge exists. Every kernel stack in use is one of the boot's own (a self-test thread left alive or a creation
/// that did not come through `spawn_boot` is a count that the window was not sized for), and `kwindow::BOOT_THREADS` is the number of variants of `BootKthread`.
#[allow(clippy::panic)] // INVARIANT: a boot check of the kernel's own construction, in every kernel: the count of kernel stacks is the window's own sizing (not reachable from a program)
pub fn check_boot_kthreads(with_first_user: bool) {
    let expect = if with_first_user {
        kcore::kwindow::BOOT_THREADS
    } else {
        kcore::kwindow::BOOT_THREADS_BEFORE_FIRST_USER
    };
    let used = crate::kstack::kernel_in_use();
    if used != expect {
        panic!(
            "boot: {used} kernel threads' stacks in use, the window counts {expect} (`kcore::kwindow::BootKthread`; a thread left by a self-test, or one made without a `BootKthread`)"
        );
    }
}

#[allow(clippy::indexing_slicing)] // INVARIANT: GUARD_WORDS is far below the stack's length
fn kthread_on(
    mut stack: crate::kstack::KStack,
    name: &'static str,
    entry: fn(usize),
    arg: usize,
    detached: bool,
) -> ThreadRec {
    stack[..GUARD_WORDS].fill(CANARY);
    let top = stack.top();
    let ctx = Context::new(entry, arg, top, crate::census::kthread_path(name));
    ThreadRec::new(name, detached, ctx, Some(stack))
}

/// This hart's context switch is complete (the thread it left has been saved), or it decided not to switch: the thread it
/// left, if any, is now available to the other harts (`Sched2::switched`). Interrupts are off.
fn finish_switch() {
    switch_done();
    reap_prev();
}

/// The switch on this hart is complete: the thread it left is available to every hart, and the pokes that owes are sent. Needs no
/// lock but the scheduler's own (interrupts off), so the resumed thread runs it before anything else.
fn switch_done() {
    let h = hart();
    // (LA1: the switch's own take of the thread table, `home_of`, is the switch's, not the resumed thread's call's)
    let was = crate::census::enter(crate::census::path::SWITCH_REAP);
    sched().switched(h);
    crate::census::set_path(was);
    // (IPF2: the ports the block of the thread left behind marked are served now, no lock held, before the pokes its wakes owe are sent)
    drain_port_work();
    send_pokes(h);
    program_timer();
    // (ODV1: the switch is a point where this hart holds no lock: a wake it owes a deferred-work worker is made here)
    crate::deferred::kick_owed();
    // a mark that is still set (a wake that came after this hart's last settle) must not be left without its flag
    if sched().resched_pending(h) {
        crate::percpu::this()
            .need_resched
            .store(true, Ordering::Relaxed);
    }
}

/// The thread this hart replaced, if it has exited and nobody will join it, is dead now: its context is saved, so its stack is in
/// nobody's use (SCHED-SMP-SPEC 3.6: `Dead`, then reap by the hart; the reaper thread this replaced needed a wake and a switch for
/// every thread that ended). Called after the switch, the thread table is
/// locked inside, and what the reap frees is dropped after it is let go.
#[inline(never)]
fn reap_prev() {
    let prev = crate::percpu::this().prev.swap(0, Ordering::Relaxed);
    if prev != 0 {
        // (LA1: the free of a dead thread is the switch's work, not the resumed thread's: its takes are counted under their own path, and the tag found here
        // is put back, whichever of the three callers this is)
        let was = crate::census::enter(crate::census::path::SWITCH_REAP);
        reap_if_dead(prev);
        crate::census::set_path(was);
    }
}

/// Free `tid` if it is an exited detached thread (a joined one is freed by its joiner). The caller has completed the switch away from it; no lock is
/// held or not. **The look is lock-free** (TTB1: an epoch read of the record, the scheduler's state): every switch asks it of the thread it replaced, and only a
/// dead detached thread goes on to take its shard's lock (`reap_thread`).
#[inline(never)]
fn reap_if_dead(tid: Tid) {
    // (not while it is in transit: `prev` is consumed after the lock is taken again, which can wait, and by then the thread may have
    // resumed on another hart and exited there; the thread that replaces it on that hart reaps it once that switch is done: PR 266 review)
    let dead = with_rec(tid, |r| r.detached) == Some(true)
        && sched().state(tid) == Some(State::Exited)
        && !sched().is_in_transit(tid);
    if dead {
        let reaped = reap_thread(tid, true);
        // (a failure would leak the thread's stack, so it is loud in a debug build; the one allowed miss: another hart that switched away from the same thread reaped it
        // first, so the record is gone)
        debug_assert!(
            reaped || with_rec(tid, |_| ()).is_none(),
            "reap of exited thread {tid} failed"
        );
    }
}

/// Take `tid` out of the table and the scheduler if it is exited and its switch is done (and, with `only_detached`, nobody will join it): **under its shard's
/// lock** (class `TT`: the one take of a reap), which the scheduler's record is taken out inside (`TT` before `RQ`, `reap_record`) and the table's record unlinked
/// before it is let go; then, with no lock, the stack use is noted, the stack freed and the record retired through the epoch (a reader that holds it ends its section
/// first). `false`: it was not there, was not dead, or someone else reaped it first (two joiners, a joiner and the hart that switched away).
fn reap_thread(tid: Tid, only_detached: bool) -> bool {
    debug_assert!(
        klock::kdomain::domain().is_some(),
        "a record is retired before the epoch domain exists"
    );
    let table = tab();
    let taken = table.remove_with(tid, |r| {
        if only_detached && !r.detached {
            return None;
        }
        // (the state is read again under the shard's lock: a joiner and the hart that switched away both reach here, and only one finds the thread whole)
        if sched().state(tid) != Some(State::Exited) || sched().is_in_transit(tid) {
            return None;
        }
        sched().reap_record(tid).ok()?;
        // SAFETY: the shard's lock is held (this is inside `remove_with`), and the thread is dead: nothing else takes the stack.
        Some(unsafe { r.take_stack() })
    });
    let Some((gone, stack)) = taken else {
        return false;
    };
    // (the stack is freed after the shard's lock is let go: freeing it takes the frames' and the slots' locks, which come after `TT` in the order, but nothing
    // here needs to hold the table while it does)
    drop_reaped(tid, gone.value(), stack);
    table.retire(gone);
    true
}

/// Record the stack use of a reaped thread and free its stack, in a frame of its own (the stack pages and their tables are released here).
#[inline(never)]
fn drop_reaped(tid: Tid, rec: &ThreadRec, stack: Option<crate::kstack::KStack>) {
    note_stack_use(tid, rec.name, stack.as_deref());
    drop(stack);
}

/// A wake (or a priority change, or a new thread) may have designated another thread for this hart: send the pokes it owes, and if
/// the designation is no longer the thread that is running, remember it (`need_resched`). **A wake never switches** (SCHED-SMP-SPEC
/// X7): the switch happens at the next defined point, `preempt_point`: the end of the outermost critical section (`irq::off`),
/// the return to user mode, or the thread's own block, yield or exit. Interrupts are off. The wakes a section owes (an observer's) are made after its locks
/// are let go (WOB2, K4); the futex's quiet path (L14) wakes under a bucket lock only.
fn note_resched() {
    let h = hart();
    let switch = sched().resched_pending(h);
    send_pokes(h);
    if switch {
        crate::percpu::this()
            .need_resched
            .store(true, Ordering::Relaxed);
    }
    program_timer(); // (a wake or an enqueue here can make a slice end an event)
}

/// Is a switch asked for on this hart (a wake marked it)? Lock-free: the per-hart flag.
pub fn need_resched_pending() -> bool {
    crate::percpu::this().need_resched.load(Ordering::Relaxed)
}

/// A defined point at which a thread may be replaced (X7): switch if a wake asked for it. Cheap when nothing did. Interrupts off. No lock is held: `irq::off`
/// calls it at the end of the outermost critical section, and `irq::window` and the trap exits call it too.
#[inline]
pub fn preempt_point() {
    // (OMM4: never inside a reclaim drop's stretch with no switch point; read with interrupts off, the hart's own flag)
    #[cfg(debug_assertions)]
    {
        let was = irq::save_and_disable();
        crate::percpu::check_switch_allowed("thread::preempt_point");
        crate::percpu::check_no_owed_wakes("thread::preempt_point");
        irq::restore(was);
    }
    let me = crate::percpu::this();
    // (a hart that holds the others stopped keeps its thread: the switch is made at the first point after the hold, `need_resched` stays set)
    if me.need_resched.load(Ordering::Relaxed) && !me.stopping.load(Ordering::Relaxed) {
        // (HR2: the thread leaves its hart here; a point that switches nothing asks nothing)
        #[cfg(debug_assertions)]
        {
            let was = irq::save_and_disable();
            assert_holds_one("a switch at a preemption point");
            irq::restore(was);
        }
        // (the hart makes its own designation right, then switches: the settle a wake deferred)
        reschedule_this_hart();
    } else {
        // (nothing asked for: then nothing is owed either, or the flag was lost)
        #[cfg(debug_assertions)]
        {
            let was = irq::save_and_disable();
            assert_no_switch_owed("a preemption point with no switch asked for");
            irq::restore(was);
        }
    }
    // (IPF2: a change of a waiting thread's priority made under a lock is refiled here, with none held)
    drain_port_work();
}

/// The contexts to switch between, or `None` when the scheduler's choice is the thread already running. **No lock** (TTB1): the outgoing record is the running
/// thread's own (through the hart's pointer), the incoming one is read from the table under an epoch section taken and dropped here. The incoming thread's record
/// outlives the section: it is runnable (the scheduler chose it), and a record is removed only by `reap_thread`, which requires an exited thread that is not in
/// transit; the running thread's own cannot be reaped while it runs. A frame of its own (the checks would push `reschedule` over the stack budget).
#[allow(clippy::expect_used)]
// INVARIANT: the running and the next thread are threads the scheduler knows and the thread table holds (every scheduler thread has a record: the same insert)
#[inline(never)]
fn pick_next() -> Option<(*mut Context, *const Context)> {
    let h = hart();
    let next = sched().current_on(h);
    send_pokes(h);
    let running = running_here();
    if next == running {
        return None;
    }
    // (a double dispatch would panic here instead of running one thread on two harts)
    debug_assert!(
        (0..crate::smp::started())
            .all(|y| y == h || crate::percpu::hart(y).running.load(Ordering::Relaxed) != next),
        "thread {next} is already running on another hart"
    );
    let outgoing = running_rec();
    debug_assert_eq!(
        outgoing.tid, running,
        "the hart's record is not its running thread's"
    );
    check_guard(outgoing, "stack overflow in thread");
    let old: *mut Context = outgoing.ctx_ptr();
    let me = crate::percpu::this();
    let pin = klock::kdomain::pin();
    let incoming = tab().get(next, &pin).expect("next thread exists");
    set_running(next);
    me.running_rec
        .store(incoming as *const ThreadRec as usize, Ordering::Relaxed);
    me.prev.store(running, Ordering::Relaxed);
    #[cfg(debug_assertions)]
    incoming.last_in.store(
        ((h as u64).wrapping_add(1) << 48) | (running & 0xffff_ffff_ffff),
        Ordering::Relaxed,
    );
    // (the lock-free FP return's copy of where the incoming thread's saved state is, B3: the record's, as `set_fp_bufs` stored it, for a thread that was parked)
    publish_run_fp_bufs(
        me,
        [
            incoming.fp_bufs[0].load(Ordering::Acquire),
            incoming.fp_bufs[1].load(Ordering::Acquire),
        ],
    );
    check_guard(incoming, "stack overwritten while it slept, thread");
    let new: *const Context = incoming.ctx_ptr();
    drop(pin);
    Some((old, new))
}

/// Switch to whichever thread the core says should run, if it is not this one.
/// Interrupts must be off. Returns whether it switched away (and has now been switched back to); `false`: the designation is the running thread.
#[allow(clippy::expect_used)] // INVARIANT: the running and the next thread are threads the scheduler knows and the thread table holds (every scheduler thread has a record: the same insert)
fn reschedule() -> bool {
    crate::lockcheck::switch_point("schedule");
    debug_assert!(
        !crate::percpu::this().stopping.load(Ordering::Relaxed),
        "a switch while this hart holds the others stopped"
    );
    // (a class-N scope, `heap::nofail`, never switches: its count is the hart's, and would follow it to the next thread, smoke 4)
    debug_assert_eq!(
        crate::percpu::this().nofail_depth.load(Ordering::Relaxed),
        0,
        "a switch inside a `nofail` scope"
    );
    crate::chaos::point(crate::chaos::Point::Schedule);
    crate::percpu::this()
        .need_resched
        .store(false, Ordering::Relaxed);
    // First, tell the harts that should look at the run queues (a wake or a priority change on
    // this hart found something better for them). They are poked, never changed from here.
    let leaving = crate::percpu::this().running.load(Ordering::Relaxed);
    let Some((old, new)) = pick_next() else {
        finish_switch();
        return false;
    };
    // A hart must never keep a user process's page table in `satp` across a switch: another hart
    // may tear that process down and free (and reuse) the root while this one is idle or running
    // a thread of some other process. Back to the kernel's own table; the return to user mode
    // loads the right one (`user::activate_current`).
    crate::kmem::use_kernel_table_if_needed();
    // (SFU3, K6: this hart stops running the thread's process, whatever runs next (the idle thread, a kernel thread, a thread of another process), so a kill or a stop
    // of that process kicks it no more: `kcore::attention::leave`. A thread of the process that returns to user mode on this hart publishes it again at its own return
    // and reads the process's marks after that; a kick that is over-sent is harmless, and none is lost)
    kcore::attention::leave(&crate::percpu::this().cur_pid);
    crate::latency::switch_out();
    crate::pause::switching(leaving);
    // The thread it leaves is in transit (`Sched2::displaced`: any state) until the incoming thread's `switch_done`, so no other hart can wake-and-run it, pull
    // it or reap it before its context is saved.
    // (AC6: the window counts of this thread's call stay with the thread, on its stack; the hart starts the next thread at 0)
    let windows = {
        let me = crate::percpu::this();
        (
            me.call_windows.swap(0, Ordering::Relaxed),
            me.last_call_windows.swap(0, Ordering::Relaxed),
        )
    };
    // (T335 slice E: what the thread owes before it runs on, its copies to sync, goes with it too; moved, nothing allocated)
    let owed = crate::percpu::owed(|_, o| core::mem::take(o));
    // (LA1: the thread's lock-census path tag goes with it, on its own stack)
    let path = crate::census::path_now();
    // SAFETY: `old` and `new` point into boxed contexts that stay alive and in
    // place (threads are only reaped once exited and switched away from); the
    // switch saves this thread's state and resumes the other's, as `context_switch`
    // documents. Interrupts are off, no lock is held (`switch_point` above checks it in debug builds), and no
    // reference to KERNEL is live.
    unsafe { crate::arch::switch(old, new) };
    // (LA1: the thread's path tag came back with it, onto whichever hart it runs on now, before anything takes a lock)
    crate::census::set_path(path);
    // (resumed: on whichever hart now runs this thread, the switch that brought it here has finished saving the one before)
    switch_done();
    {
        let me = crate::percpu::this();
        me.call_windows.store(windows.0, Ordering::Relaxed);
        me.last_call_windows.store(windows.1, Ordering::Relaxed);
        crate::percpu::owed(|_, o| {
            debug_assert!(!o.is_pending(), "a hart starts a thread owing nothing");
            *o = owed;
        });
    }
    reap_prev();
    crate::latency::switch_in();
    true
}

/// What `exit` knows when its `reschedule` comes back, formatted a few words at a time (KT13: no large frame).
struct ScheduledAgain {
    /// The hart, and the thread in transit there, read just before `exit_on`: one in transit means that `exit_on` acted on another thread.
    exit_hart: usize,
    transit_at_exit: Option<Tid>,
    /// Whether that `reschedule` switched away.
    switched: bool,
}

impl core::fmt::Display for ScheduledAgain {
    /// Takes no lock that the scheduler's own lookups do not (the kernel is broken here, and no lock is held).
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        self.exit(f)?;
        ScheduledAgain::hart_now(f)?;
        ScheduledAgain::thread_now(f)?;
        ScheduledAgain::last_switch(f)
    }
}

impl ScheduledAgain {
    #[inline(never)]
    fn exit(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let (running, h) = (running_here(), hart());
        write!(
            f,
            "thread {running} on hart {h} (exit on hart {}",
            self.exit_hart
        )?;
        write!(
            f,
            ", in transit there before it: {:?})",
            self.transit_at_exit
        )?;
        f.write_str(if self.switched {
            "; the pick switched away, and the thread was switched back to"
        } else {
            "; the pick was the running thread: no switch"
        })
    }

    #[inline(never)]
    fn hart_now(f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let h = hart();
        let (designated, transit) = (sched().current_on(h), sched().in_transit(h));
        let need = crate::percpu::this().need_resched.load(Ordering::Relaxed);
        write!(f, "; designated {designated} in transit {transit:?}")?;
        write!(f, " need_resched {need}")
    }

    #[inline(never)]
    fn thread_now(f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let running = running_here();
        let state = sched().state(running);
        write!(f, "; the thread's state {state:?}")?;
        let home = sched().home(running);
        let there = home.map(|g| sched().current_on(g));
        write!(f, ", home hart {home:?}")?;
        write!(f, " (which has {there:?} designated)")
    }

    /// Debug builds: who switched to the thread last.
    #[inline(never)]
    fn last_switch(f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        #[cfg(debug_assertions)]
        {
            let last = running_rec().last_in.load(Ordering::Relaxed);
            let (on, from) = ((last >> 48).wrapping_sub(1), last & 0xffff_ffff_ffff);
            write!(f, "; last switched to on hart {on}")?;
            write!(f, " from thread {from}")?;
        }
        let _ = f;
        Ok(())
    }
}

#[cold]
#[inline(never)]
#[allow(clippy::unreachable)] // INVARIANT: an exited thread is never scheduled again
fn exited_thread_runs_again(report: ScheduledAgain) -> ! {
    unreachable!("an exited thread was scheduled again: {report}");
}

/// Switch threads if the scheduler core has designated another one for this hart (no lock held, OSP7).
pub fn switch_if_designated() {
    reschedule();
}

/// Send a reschedule IPI to every hart the scheduler owes a poke (a set by dense index, taken here: `Sched2::drain_pokes` hands each hart to one taker, a word at a
/// time, allocating nothing), except `me` unless the poke is for this hart itself.
fn send_pokes(me: usize) {
    #[cfg(feature = "fault-skip-poke")]
    {
        let _ = me;
        sched().drain_pokes(|_| {}); // negative control (L11d): every poke is lost
        return;
    }
    #[cfg(not(feature = "fault-skip-poke"))]
    {
        sched().drain_pokes(|i| {
            if i == me {
                // A poke for this hart itself (another hart marked it after this hart's own settle began, and this hart took the set first):
                // the mark is real and `pending` is set, so the hart must look again: an IPI to itself, taken as soon as interrupts are on.
                crate::smp::send_ipi(me, crate::percpu::IPI_RESCHED);
            } else if i < crate::smp::started()
                && crate::percpu::hart(i).online.load(Ordering::Acquire)
            {
                // (the scheduler marks only harts that have joined it, so every poke is for a hart that is up)
                crate::smp::send_ipi(i, crate::percpu::IPI_RESCHED);
            }
        });
    }
}

/// The reschedule IPI (or any other reason to look again): this hart makes its own designation
/// right, then switches if needed. Interrupts off and no lock held.
pub fn reschedule_this_hart() {
    let h = hart();
    sched().reschedule_on(h);
    reschedule();
}

/// The reschedule IPI's scheduler work **without the big kernel lock** (SCHED-SMP-SPEC task 12): the hart makes its own
/// designation right under the scheduler lock and sends the pokes that owes. Returns whether it must now switch threads
/// (the caller then calls `reschedule`); most of the time it need not.
pub fn reschedule_fast() -> bool {
    let h = hart();
    let switch = {
        let sc = sched();
        sc.reschedule_on(h);
        let switch = sc.current_on(h) != running_here();
        if !switch {
            sc.switched(h); // no switch after all: nothing is in transit
        }
        switch
    };
    send_pokes(h);
    program_timer();
    switch
}

/// Did the interrupt come in over this hart's idle thread? Its loop switches with no lock (`idle_main`: `irq::off(reschedule_this_hart)` once it sees
/// the work, right after the interrupt returns), so a tick or a reschedule IPI that finds a switch owed leaves it to the loop instead of taking the big
/// lock for it: a hart woken to run a thread takes no lock on the way (OD312: no global lock on a wake or a switch in steady state; a `channel_call`
/// pair whose reply wakes its client onto an idle hart, OSP4). Interrupts off.
pub fn idle_interrupted() -> bool {
    sched().idle(hart()) == running_here()
}

/// Print what the scheduler knows (for `debug_stat` 132: `user::trap::debug_stat_call`, which prints the user state too).
/// Interrupts off (`sched()` requires it).
#[cfg(debug_assertions)]
pub(crate) fn dump_sched() {
    for i in 0..crate::smp::started() {
        dump_hart(i);
    }
    let sc = sched();
    for t in sc.tids() {
        if (0..crate::smp::started()).any(|i| sc.idle(i) == t) {
            continue;
        }
        dump_thread(t);
    }
}

/// `dump_sched`'s line for hart `i` (each line a frame of its own: KT13).
#[cfg(debug_assertions)]
#[inline(never)]
fn dump_hart(i: usize) {
    use core::fmt::Write;
    let sc = sched();
    let _ = writeln!(
        crate::console::Console,
        "##SCHED hart {i}: current {} queued {} marked {} in transit {:?} next event {:?}",
        sc.current_on(i),
        sc.queued_on(i),
        sc.resched_pending(i),
        sc.in_transit(i),
        sc.next_event_on(i)
    );
}

/// `dump_sched`'s line for thread `t`.
#[cfg(debug_assertions)]
#[inline(never)]
fn dump_thread(t: Tid) {
    use core::fmt::Write;
    let _ = writeln!(
        crate::console::Console,
        "##SCHED thread {t}: {:?}",
        sched().record(t)
    );
}

/// The starvation watchdog (SCHED-SMP-SPEC 3.9; debug builds), now a timer entry (L13): a hart with queued work arms an event every
/// 100 ms (`program_timer`), and at each timer interrupt after that long a thread queued for more than 500 ms while a hart that may
/// run it idles is a lost wake, not a slow system: the report is a panic (`##PANIC starved thread`). The same thread must be found in
/// three samples in a row: the check reads other harts' idleness from hints at one instant, and a thread preempted after a long run is
/// queued, "late" and briefly in front of an idle hart that is on its way to pull it (PR 264 review). An idle hart with nothing queued
/// arms nothing: it takes no timer interrupt.
///
/// T266 (T197): a sample counts only when the hart the thread is queued on has taken an interrupt (timer or IPI) since the previous
/// one that counted (`kcore::watchdog`): a hart the host did not run (an oversubscribed host, the host-stall injector) is not the
/// scheduler's fault, and the sample is void. A hart that shows no progress for 10 s while the thread waits is reported as stalled.
#[cfg(debug_assertions)]
fn starvation_watchdog(h: usize, now: u64) {
    use kcore::watchdog::{Verdict, Watchdog};
    let wd_at = WD_AT.get(h);
    if now.saturating_sub(wd_at.load(Ordering::Relaxed)) < WATCHDOG_PERIOD {
        return;
    }
    wd_at.store(now, Ordering::Relaxed);
    let found = sched().starved(now, 500 * MS);
    let row = WD_STATE.get(h);
    #[allow(clippy::indexing_slicing)] // INVARIANT: `from_fn` indexes the row's own length
    let mut w = Watchdog::from_words(core::array::from_fn(|i| row[i].load(Ordering::Relaxed)));
    let started = crate::smp::started();
    let verdict = w.sample(now, found, |x| {
        // (a hart's progress: the interrupts it took, read racily from another hart: a hint, used for this rule only)
        if x < started {
            let p = crate::percpu::hart(x);
            p.timer_ticks
                .load(Ordering::Relaxed)
                .wrapping_add(p.ipis.load(Ordering::Relaxed))
        } else {
            0
        }
    });
    for (slot, v) in row.iter().zip(w.to_words()) {
        slot.store(v, Ordering::Relaxed);
    }
    if !matches!(verdict, Verdict::Quiet) {
        starvation_report(verdict, w.tid, started);
    }
}

/// The watchdog's report, a panic (`##PANIC starved thread` or `stalled hart`), with every hart's scheduler state and the thread's record. A frame of
/// its own, out of the timer interrupt's path (KT13).
#[cfg(debug_assertions)]
#[allow(clippy::panic)] // INVARIANT: the panic is the detector's report
#[cold]
#[inline(never)]
fn starvation_report(verdict: kcore::watchdog::Verdict, tid: Tid, started: usize) -> ! {
    let what = verdict_text(verdict);
    let harts = hart_states(started);
    panic!(
        "{what} (per hart: current, queued, marked, in transit, next event: {harts}; the thread: {})",
        thread_record_text(tid)
    );
}

/// The most threads, and the most thread names, that the stall report lists; the rest are counted. A report allocates a bounded amount however large the
/// system is (a list that grew with it would be one block past the heap's stated order, and the report would stop the kernel it reports on).
const STALL_THREADS: usize = 256;
const STALL_NAMES: usize = 64;

/// The first `cap` values given to it, and how many came after.
pub struct Capped<T> {
    pub kept: Vec<T>,
    pub left: usize,
    cap: usize,
}

impl<T> Capped<T> {
    pub fn new(cap: usize) -> Capped<T> {
        Capped {
            kept: Vec::with_capacity(cap),
            left: 0,
            cap,
        }
    }

    pub fn push(&mut self, v: T) {
        if self.kept.len() < self.cap {
            self.kept.push(v);
        } else {
            self.left = self.left.saturating_add(1);
        }
    }
}

/// The scheduler's half of the stall report (`stalldiag`): every hart's current thread, queue and next event, and the record of the first
/// [`STALL_THREADS`] threads (state, deadline, park word), one line each.
#[cold]
#[inline(never)]
pub fn stall_lines(started: usize) -> alloc::vec::Vec<alloc::string::String> {
    let sc = sched();
    let mut v = alloc::vec::Vec::new();
    v.push(alloc::format!(
        "harts (current, queued, marked, in transit, next event): {}",
        hart_states_text(started)
    ));
    let tids = stall_tids();
    for &tid in &tids.kept {
        if let Some(line) = sc.stall_line(tid) {
            v.push(line);
        }
    }
    if tids.left > 0 {
        v.push(alloc::format!("{} more threads not listed", tids.left));
    }
    stall_names(&mut v);
    v
}

/// The threads of the report (a walk of the table under an epoch section, no lock, as `stall_names`). A frame of its own (KT13).
#[inline(never)]
fn stall_tids() -> Capped<Tid> {
    let mut tids = Capped::new(STALL_THREADS);
    let was = irq::save_and_disable();
    let pin = klock::kdomain::pin();
    tab().for_each(&pin, |tid, _| tids.push(tid));
    drop(pin);
    irq::restore(was);
    tids
}

/// The names the programs gave their threads, as stall lines, to read the lines above by (OF6; display only). A frame of its own (KT13).
#[inline(never)]
fn stall_names(v: &mut alloc::vec::Vec<alloc::string::String>) {
    // (a walk of the table under an epoch section, no lock: a stall report may be written from an interrupt, and a thread inserted or removed meanwhile may be missed)
    let was = irq::save_and_disable();
    let pin = klock::kdomain::pin();
    let mut named: Capped<(Tid, kcore::name::DisplayName)> = Capped::new(STALL_NAMES);
    tab().for_each(&pin, |tid, t| {
        let name = kcore::name::DisplayName::from_words(core::array::from_fn(|i| {
            t.user_name.get(i).map_or(0, |w| w.load(Ordering::Relaxed))
        }));
        if !name.as_bytes().is_empty() {
            named.push((tid, name));
        }
    });
    drop(pin);
    irq::restore(was);
    for (tid, name) in named.kept {
        v.push(alloc::format!("thread {tid} is named {name:?}"));
    }
    if named.left > 0 {
        v.push(alloc::format!(
            "{} more named threads not listed",
            named.left
        ));
    }
}

/// `hart_states` in every build.
#[cold]
#[inline(never)]
fn hart_states_text(started: usize) -> alloc::string::String {
    let sc = sched();
    let harts: alloc::vec::Vec<_> = (0..started)
        .map(|i| {
            (
                sc.current_on(i),
                sc.queued_on(i),
                sc.resched_pending(i),
                sc.in_transit(i),
                sc.peek_event_on(i),
            )
        })
        .collect();
    alloc::format!("{harts:?}")
}

/// The watchdog's verdict as the first words of its report.
#[cfg(debug_assertions)]
#[cold]
#[inline(never)]
fn verdict_text(verdict: kcore::watchdog::Verdict) -> alloc::string::String {
    use kcore::watchdog::Verdict;
    match verdict {
        Verdict::Starved { tid, on, idle } => alloc::format!(
            "starved thread {tid}: queued on hart {on} for more than 500 ms while hart {idle} idles, and hart {on} took interrupts meanwhile"
        ),
        Verdict::Stalled { tid, on, quiet_ns } => alloc::format!(
            "stalled hart {on}: it took no interrupt for {} ms while thread {tid} was queued on it (interrupts off, or a lost poke on a hart with nothing armed)",
            quiet_ns / MS
        ),
        Verdict::Quiet => alloc::string::String::new(),
    }
}

/// Every hart's scheduler state (current, queued, marked, in transit, next event), as text.
#[cfg(debug_assertions)]
#[cold]
#[inline(never)]
fn hart_states(started: usize) -> alloc::string::String {
    let sc = sched();
    let harts: alloc::vec::Vec<_> = (0..started)
        .map(|i| {
            (
                sc.current_on(i),
                sc.queued_on(i),
                sc.resched_pending(i),
                sc.in_transit(i),
                sc.next_event_on(i),
            )
        })
        .collect();
    alloc::format!("{harts:?}")
}

/// A thread's scheduler record, as text.
#[cfg(debug_assertions)]
#[cold]
#[inline(never)]
fn thread_record_text(tid: Tid) -> alloc::string::String {
    alloc::format!("{:?}", sched().record(tid))
}

#[cfg(debug_assertions)]
const WATCHDOG_PERIOD: u64 = 100 * MS;

/// The debug kernel's watchdog tick is not armed (a test of a timer arm, `debug_stat` 369).
static WD_TICK_OFF: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// Stop or restore the debug kernel's own watchdog tick (`debug_stat` 369); answers the old setting as 0 or 1. It is only a timer arm: the watchdog still looks at every
/// tick that comes. A release kernel has no such tick, and the call changes nothing there.
pub fn set_watchdog_tick_off(off: bool) -> u64 {
    u64::from(WD_TICK_OFF.swap(off, Ordering::Relaxed))
}
#[cfg(debug_assertions)]
static WD_AT: crate::percpu::Table<AtomicU64> =
    crate::percpu::Table::new(AtomicU64::new(0), || AtomicU64::new(0));
/// Each sampling hart's `kcore::watchdog::Watchdog`, as its five words; only that hart touches its row (in its timer handler, interrupts off).
#[cfg(debug_assertions)]
static WD_STATE: crate::percpu::Table<[AtomicU64; 5]> =
    crate::percpu::Table::new([const { AtomicU64::new(0) }; 5], || {
        [const { AtomicU64::new(0) }; 5]
    });

/// Size the scheduler's per-hart tables for `harts` harts (OD279, `smp::size_for`).
pub fn size_for(harts: usize) {
    #[cfg(debug_assertions)]
    {
        WD_AT.init(harts);
        WD_STATE.init(harts);
    }
    let _ = harts;
}

/// When this hart must wake for an idle reclaim or swap batch that is only waiting for its backoff (the idle loop's conditions, less the backoff): the earlier of the
/// two ends, `None` when nothing waits.
#[inline(never)]
fn idle_reclaim_wake() -> Option<u64> {
    if crate::percpu::this().hart_state.load(Ordering::Acquire) != crate::percpu::HART_ONLINE
        || crate::ledger::PRESSURE.level() < kcore::pressure::Level::Low
    {
        return None;
    }
    let now = now_ns();
    let mut at = None;
    if kcore::reclaim::RECLAIM_PENDING.load(Ordering::Acquire) {
        at = kcore::reclaim::IDLE.wake_at(now);
    }
    if kcore::swap::SWAP_PENDING.load(Ordering::Acquire) && kcore::swap::on() {
        if let Some(t) = kcore::swap::IDLE.wake_at(now) {
            at = Some(at.map_or(t, |a| a.min(t)));
        }
    }
    at
}

/// Arm this hart's one-shot timer (L13: there is no periodic tick) for the earliest of its scheduler's next event (a sleeper's hard
/// expiry, a slice end when an equal peer waits) and, in debug builds while the hart has queued work, the next watchdog sample. Called
/// wherever the answer can change: after a timer interrupt, at the end of a switch, after a wake or enqueue here, before idling.
/// Interrupts off.
pub fn program_timer() -> Option<u64> {
    let h = hart();
    let mut ev = sched().next_event_on(h);
    // (OF1) a kernel timer object's hard expiry on this hart, read from the hints with no lock
    if let Some(t) = crate::user::timers::next_hard(h) {
        ev = Some(ev.map_or(t, |e| e.min(t)));
    }
    // (the debug kernel's watchdog arms a tick of its own while anything is queued on the hart, which would serve a starvation bound whether or not the timer is armed for
    // it: a test of the arm stops it for its duration, `set_watchdog_tick_off`, as the release kernel has none)
    #[cfg(debug_assertions)]
    if sched().queued_on(h) > 0 && !WD_TICK_OFF.load(Ordering::Relaxed) {
        let at = WD_AT
            .try_get(h)
            .map_or(0, |a| a.load(Ordering::Relaxed))
            .saturating_add(WATCHDOG_PERIOD);
        ev = Some(ev.map_or(at, |e| e.min(at)));
    }
    // (ODV1: the deferred-work workers' starvation bound is looked at by the tick, which a hart running a thread nothing preempts would never take)
    if !cfg!(feature = "fault-deferred-no-tick-arm") {
        if let Some(t) = crate::deferred::starve_deadline() {
            ev = Some(ev.map_or(t, |e| e.min(t)));
        }
    }
    // (T321, T324: an idle hart's reclaim and swap batches wait out a backoff after a batch that took nothing; the hart that finds one waiting arms its end, or it halts with
    // nothing armed and the batch never runs: T382)
    if let Some(t) = idle_reclaim_wake() {
        ev = Some(ev.map_or(t, |e| e.min(t)));
    }
    let ev = crate::pause::cap(ev); // (T284: a heartbeat while a timing test watches for pauses of the host)
    crate::timer::program(ev);
    ev
}

/// The timer interrupt's scheduler work **without the big kernel lock** (SCHED-SMP-SPEC task 12, 13): read the clock, expire the due
/// timers, account the running thread's slice, make the designation right, arm the next event. Returns whether the hart must now switch
/// threads (a rotation, a timer wake that outranks the running thread, a mark served): the caller then calls
/// `reschedule`. An interrupt that changes nothing needs no lock but the scheduler's own.
pub fn timer_interrupt() -> bool {
    let h = hart();
    let now = now_ns();
    #[cfg(debug_assertions)]
    starvation_watchdog(h, now);
    // (OF1) expire the kernel timer objects due on this hart first: their waiters are woken before the designation below is made. One look at the hint, and
    // more only when something is due.
    if crate::user::timers::due(h, now) {
        crate::user::timers::tick(h, now);
    }
    // (ODV1: the deferred-work workers' starvation bound, and a wake this hart still owes one, at every tick on every hart: before the designation below, so a worker
    // lifted over the running thread is the one it picks)
    crate::deferred::kick_owed();
    let _ = crate::deferred::tick();
    // (OF2) a CPU clock at its alarm: `cpu_poll` charges the running thread up to now, and if that, or a switch since the last interrupt, found a thread's or a process's
    // clock at its alarm, the CPU timers are expired the same way (in one batch). A thread with no CPU timer costs this one take of its
    // own hart's queue lock and a flag test.
    let hits = sched().cpu_poll(h);
    if hits.any() {
        crate::user::timers::cpu_tick(h, hits);
    }
    let switch = {
        let sc = sched();
        sc.tick_on(h, now);
        let switch = sc.current_on(h) != running_here();
        if !switch {
            sc.switched(h); // the designation came back to the running thread: nothing is in transit
        }
        switch
    };
    send_pokes(h);
    program_timer();
    switch
}

/// The CPU timers of this hart had more due than one interrupt fires (a full batch of a subject's, or a walk of the subjects not finished: KLIM2): `again` is put
/// on the hart, whose next event is now (OF2).
pub fn raise_cpu_hits(h: usize, again: kcore::cpuclock::CpuHits) {
    sched().raise_cpu_hits(h, again);
}

/// A timer call that may have changed what the harts must be armed for (`timer_set`, `timer_take`) is over: send the pokes it owes (a CPU timer's alarm changed:
/// the hart that runs the subject looks again) and arm this hart's timer (OF1, OF2).
pub fn timer_call_done() {
    irq::off(note_resched);
}

/// The timers of `hart` were re-keyed by another call (`clock_set`, CLK1): it must arm its hardware timer again.
pub fn timers_changed_on(hart_ix: usize) {
    irq::off(|| {
        if hart_ix == hart() {
            note_resched();
        } else if crate::smp::is_online(hart_ix) {
            crate::smp::send_ipi(hart_ix, crate::percpu::IPI_RESCHED);
        }
    });
}

/// What the timer calls need to know about their caller (OF1): the clock, the hart the timer will be homed on and the calling thread's timer slack. Only
/// `timer_create`, `timer_set` and `timer_take` look at it, so every other call gets the empty environment and pays nothing (no clock read, no record lookup).
pub fn timer_env(call: usize) -> kcore::timer::Env {
    use abi::syscall::{TIMER_CREATE, TIMER_SET, TIMER_TAKE};
    if !matches!(call, TIMER_CREATE | TIMER_SET | TIMER_TAKE) {
        return kcore::timer::Env::default();
    }
    irq::off(|| kcore::timer::Env {
        now: now_ns(),
        hart: hart(),
        slack: if call == TIMER_CREATE {
            sched().timer_slack_of(running_here()).unwrap_or(0)
        } else {
            0
        },
    })
}

/// Nanoseconds since boot (the clock user mode sees; AB2).
pub fn now_ns() -> u64 {
    crate::timer::now_ns()
}

/// Milliseconds since boot (what a 1 ms tick count used to be: the clock rounded down).
pub fn ticks() -> u64 {
    now_ns() / MS
}

pub fn current() -> Tid {
    // (interrupts off so the thread cannot be moved to another hart between reading `tp` and the record; no lock)
    let was = irq::save_and_disable();
    let t = running_here();
    irq::restore(was);
    t
}

/// This hart, for a call that acts on the thread the hart **designates** (`prepare_block`, block, sleep, yield, exit), which must be the caller: a designation
/// moved by an interrupt is followed by its switch before the thread runs on (INVARIANTS X7). One load in debug builds (nothing displaced is in transit).
#[inline]
fn my_hart() -> usize {
    let h = hart();
    debug_assert!(
        sched().in_transit(h).is_none(),
        "X7: a switch is owed, and the calling thread is about to block, yield or end"
    );
    h
}

/// Is a switch owed on this hart: its designation has moved from the running thread and the switch is not made (X7; a boot test's look). Interrupts off.
pub fn switch_owed() -> bool {
    sched().in_transit(hart()).is_some()
}

/// Debug builds: no switch is owed on this hart (INVARIANTS X7). A designation moves without its switch only under an interrupt taken in a window
/// ([`irq::window`], [`irq::kept`]), whose caller switches before it goes on; so the points that follow ask this (T428). A hart that holds the others
/// stopped is left out: it keeps its thread until the hold ends. So is the idle thread: its traps leave the switch to its loop, and it is never in
/// transit itself, so a second move of the designation puts the first thread, which never ran, in transit with nothing asked. Interrupts off.
#[cfg(debug_assertions)]
#[track_caller]
pub fn assert_no_switch_owed(what: &str) {
    if !scheduler_ready() || crate::percpu::this().stopping.load(Ordering::Relaxed) {
        return;
    }
    // (the lock-free look first: these sites are on every system call's path, and `idle` takes the hart's run-queue lock)
    let h = hart();
    let Some(left) = sched().in_transit(h) else {
        return;
    };
    if sched().idle(h) != running_here() {
        switch_still_owed(what, h, left);
    }
}

#[cfg(debug_assertions)]
#[cold]
#[inline(never)]
#[track_caller]
#[allow(clippy::panic)] // INVARIANT: X7
fn switch_still_owed(what: &str, h: usize, left: Tid) -> ! {
    panic!(
        "X7: a switch is still owed at {what}: hart {h} designates {} while thread {left} runs",
        sched().current_on(h)
    );
}

/// Give up the rest of the time slice.
#[allow(clippy::expect_used)] // INVARIANT: the caller is a running thread, which the scheduler always has on its hart
pub fn yield_now() {
    irq::off(|| {
        sched().yield_on(my_hart()).expect("running thread");
        reschedule();
    });
}

/// `yield_now` for a trap from user mode without the big lock (L12b/L12c): the scheduler's own locks make the designation; the
/// big lock is needed only to switch. Returns whether the hart must now switch (the caller then calls
/// `switch_if_designated`). Interrupts off.
#[allow(clippy::expect_used)] // INVARIANT: the caller is a running thread, which the scheduler always has on its hart
pub fn yield_fast() -> bool {
    let h = my_hart();
    let switch = {
        let sc = sched();
        sc.yield_on(h).expect("running thread");
        let switch = sc.current_on(h) != running_here();
        if !switch {
            sc.switched(h); // nothing in transit when the thread stays
        }
        switch
    };
    send_pokes(h);
    program_timer();
    switch
}

/// About to wait (SCHED-SMP-SPEC 3.7 step 1): from now on a wake counts. Call it before registering anywhere; end the
/// wait with `block` (which returns at once if a wake arrived meanwhile).
#[allow(clippy::expect_used)] // INVARIANT: the caller is a running thread, which the scheduler always has on its hart
pub fn prepare_block() {
    irq::off(|| {
        sched().prepare_block_on(my_hart()).expect("running thread");
    });
}

/// The park word of a thread (a test hook).
pub fn park_state(tid: Tid) -> Option<kcore::park::ParkState> {
    irq::off(|| sched().park_state(tid))
}

/// Block until woken (or return at once if a wake already arrived after `prepare_block`). Returns whether it blocked: false when
/// the wake had already arrived (a test reads it, `wake_before_block_is_not_lost`: a fact about the call, not about the clock).
#[allow(clippy::expect_used)] // INVARIANT: the caller is a running thread, which the scheduler always has on its hart
pub fn block() -> bool {
    assert_no_hart_section();
    // (MM8) a page the call made visible or replaced may be shown stale through other mappings until the call ends; a thread that sleeps
    // inside it would leave them so for as long as it sleeps
    crate::user::cow_sync();
    irq::off(|| {
        let blocked = sched().block_on(my_hart()).expect("running thread");
        if blocked {
            reschedule();
        }
        blocked
    })
}

/// Wake a thread: a blocked one runs again; one that has prepared to wait will not block; otherwise nothing happens
/// (a wake is never remembered).
pub fn wake(tid: Tid) {
    irq::off(|| {
        let _ = sched().wake_on(hart(), tid);
        note_resched();
    });
}

/// `wake`, saying whether the wake counted: the thread was blocked (now runnable) or prepared (now notified). A test hook
/// (`wake_before_block_is_not_lost`: a waker that repeats only the wakes that found nobody waiting).
pub fn wake_counted(tid: Tid) -> bool {
    irq::off(|| {
        let counted = sched().wake_counted_on(hart(), tid) == Ok(true);
        note_resched();
        counted
    })
}

/// Sleep until the clock reads `deadline` (or until woken). A loop: a stale entry on a wait queue can wake a sleeper early, and the sleep must not
/// end before its deadline.
#[allow(clippy::expect_used)] // INVARIANT: the caller is a running thread, which the scheduler always has on its hart
fn sleep_until(deadline: u64) {
    assert_no_hart_section();
    loop {
        let done = irq::off(|| {
            if now_ns() >= deadline {
                return true;
            }
            if sched()
                .sleep_until_on(my_hart(), deadline)
                .expect("running thread")
            {
                reschedule();
            }
            false
        });
        if done {
            return;
        }
    }
}

/// Sleep for `ns` nanoseconds (or until woken). (The kernel's tests sleep in milliseconds as `sleep_ns(n * MS)`: the tick-count shims went with
/// the tick, T168 (2).)
pub fn sleep_ns(ns: u64) {
    sleep_until(now_ns().saturating_add(ns));
    #[cfg(feature = "fault-rt-wake-late")]
    if priority_of(current()).is_some_and(|p| p > crate::MAIN_PRIO) {
        // (T284's planted delay: the kernel holds a real-time wake back 5 ms, in steps of 1 ms so that every timer it arms is
        // near: a timer armed far ahead is one the emulator delivers late on some hosts, which the pause detector would rightly
        // call the host's)
        for _ in 0..5 {
            sleep_until(now_ns().saturating_add(MS));
        }
    }
    #[cfg(feature = "fault-rt-wake-late-irqoff")]
    if priority_of(current()).is_some_and(|p| p > crate::MAIN_PRIO) {
        // (the twin: the kernel holds the hart 5 ms with interrupts off at every real-time wake, which delays this hart's timer
        // interrupts too; seen on one hart only, it is not a pause of the host)
        irq::off(|| {
            let until = now_ns().saturating_add(5 * MS);
            while now_ns() < until {
                core::hint::spin_loop();
            }
        });
    }
}

/// The donation graph (L23, SCHED-SMP-SPEC 4.8; TTB2, OD352): a node and a lock of class `PI` **per thread**, in the thread's record (`ThreadRec::pi`); every thread
/// has one from its insert. An edge exists only while the donor waits (a PI futex, a `channel_call`, a held-off fault). This is the graph as `kcore::donate`
/// sees the records: a lookup under the epoch, no lock. It holds the epoch section, so a record it reached stays whole while it lives; **interrupts are off
/// while one exists** (the section is the hart's).
pub struct KGraph {
    pin: klock::kdomain::Section,
}

impl KGraph {
    fn new() -> KGraph {
        debug_assert!(!irq::enabled(), "the donation graph needs interrupts off");
        KGraph {
            pin: klock::kdomain::pin(),
        }
    }
}

impl kcore::donate::Graph for KGraph {
    type M = klock::Spin<kcore::donate::DonateNode, crate::lockcheck::Machine>;
    fn slot(&self, tid: Tid) -> Option<&PiSlot> {
        // (STR14: a tagged id is a hold's node and is found only in the table of hold nodes, by a lookup of its number under the epoch; the thread table never answers for it,
        // and an id is never a node's address, so a forged one finds nothing)
        if kcore::donate::is_hold(tid) {
            return holds()
                .get(tid & !kcore::donate::HOLD_TAG, &self.pin)
                .map(|b| &**b);
        }
        tab().get(tid, &self.pin).map(|r| &*r.pi)
    }
}

/// The instance of the `PI` lock of every hold's node (STR14): one reserved number, the highest, so that an edge's two locks, a thread's and a hold's, are taken thread first
/// (the checker compares instances strictly ascending). Two hold nodes are never locked together, and a thread's instance is [`pi_instance`], which is never this one.
const HOLD_NODE_INSTANCE: u32 = u32::MAX;

/// The `PI` lock's instance of thread `tid`: the id as a `u32`, **saturated at [`klock::PI_SATURATED_INSTANCE`]**, one below [`HOLD_NODE_INSTANCE`], so that no thread's instance equals a
/// hold node's whatever the id (thread ids stop at `kcore::sched::MAX_TID`, 2^62 - 1). Monotone in the id: two threads of ids from `u32::MAX - 1` up share the saturated instance, and
/// the order check accepts that one equality for `PI` (the donation graph orders the pair on the full id).
const fn pi_instance(tid: Tid) -> u32 {
    if tid >= klock::PI_SATURATED_INSTANCE as Tid {
        klock::PI_SATURATED_INSTANCE
    } else {
        tid as u32
    }
}

/// The table of the donation graph's hold nodes (STR14): `klock::holdtab`, found by an index and a generation in the node's id, read under the epoch with no lock
/// (`KGraph::slot`), made and retired with **no lock** (a hart's own slots and a remote stack for the slots others free) by `HoldNodeTable::make` and `retire`, which the
/// calls that make and drop a stream's or a file's record run outside the family's section.
type HoldTable =
    klock::holdtab::HoldTab<kcore::fbox::FBox<PiSlot>, crate::lockcheck::Machine, KernelRetire>;

static HOLDS: core::sync::atomic::AtomicPtr<HoldTable> =
    core::sync::atomic::AtomicPtr::new(core::ptr::null_mut());

/// The table of hold nodes (set once by `init`).
#[allow(clippy::expect_used)] // INVARIANT: set by `init` before the first use (boot order)
fn holds() -> &'static HoldTable {
    // SAFETY: the pointer is null or came from a leaked `Box<HoldTable>` in `init`, which is never freed.
    unsafe { HOLDS.load(Ordering::Acquire).as_ref() }.expect("thread::init was not called")
}

/// Hold nodes made and not retired (`debug_stat`, and the leak baseline of the suite).
pub fn hold_nodes_live() -> usize {
    holds().live()
}

// STR14: a hold's node, as the allocator charges it, is paid by the record it belongs to (`kcore::job::HOLD_NODE_BYTES`, part of `VMO_RECORD_BYTES` and `STREAM_RECORD_BYTES`): its slot
// in the graph (a box of its own) and its record in the table of nodes, to the byte of the allocator's classes.
const _: () = assert!(
    kcore::job::charged_bytes(core::mem::size_of::<PiSlot>() as u64)
        + kcore::job::charged_bytes(
            klock::holdtab::node_bytes::<kcore::fbox::FBox<PiSlot>>() as u64
        )
        == kcore::job::HOLD_NODE_BYTES
);

/// The lock and body of a hold node, written to `p` (a frame of its own: KT13).
///
/// # Safety
/// `p` points to room for one such lock, not yet holding a value.
#[inline(never)]
unsafe fn hold_write_node(
    p: *mut klock::Spin<kcore::donate::DonateNode, crate::lockcheck::Machine>,
) {
    // SAFETY: the caller's contract.
    unsafe {
        p.write(klock::Spin::new(
            klock::Class::Pi,
            HOLD_NODE_INSTANCE,
            kcore::donate::DonateNode::new(0),
        ));
    }
}

/// A hold node's slot (a node with base priority 0 and its one reserved lock instance), made **in place** in a box that can say no (the slot is 432 bytes: built whole by value it
/// would be on the stack three times over, KT13, and `stream_create` runs on a syscall's stack), or `None` without memory.
#[inline(never)]
fn hold_slot() -> Option<kcore::fbox::FBox<PiSlot>> {
    let mut v: Vec<PiSlot> = Vec::new();
    v.try_reserve_exact(1).ok()?;
    let p = v.as_mut_ptr();
    // SAFETY: `p` points to room for one `PiSlot` (just reserved); each field is written once, through `addr_of_mut!` (no reference to uninitialised memory), by a function of
    // its own (the node is the large part: a frame each, KT13), and the length is set only when both are.
    unsafe {
        hold_write_node(core::ptr::addr_of_mut!((*p).node));
        core::ptr::addr_of_mut!((*p).side).write(kcore::donate::Side::new(0));
        v.set_len(1);
    }
    let b: Box<[PiSlot; 1]> = v.into_boxed_slice().try_into().ok()?;
    Some(kcore::fbox::FBox::from_box(b))
}

/// What the kernel gives `kcore` to make and retire hold nodes (`kcore::hold::HoldNodes`): used outside every section.
pub struct HoldNodeTable;

impl kcore::hold::HoldNodes for HoldNodeTable {
    fn make(&mut self) -> Option<Tid> {
        let slot = hold_slot()?;
        // (this hart's own slots: no lock, no global counter; the id is the hart, the slot's generation and its index)
        holds().make(slot).map(kcore::donate::hold_id)
    }

    fn retire(&mut self, id: Tid) {
        // (marked gone first: no edge is made to or from it, and a walk that reaches it stops. Its edges were ended by the record's owner)
        irq::off(|| kcore::donate::leaving(&KGraph::new(), id));
        // (the slot is emptied and freed; the node goes through the epoch, freed once no walk can stand on it. No lock. In a read section, as a lookup: the slot's node is read to
        // check its id, and the id is the record's own, ended once)
        let ended = irq::off(|| {
            let pin = klock::kdomain::pin();
            holds().remove(id & !kcore::donate::HOLD_TAG, &pin)
        });
        debug_assert!(ended, "a hold node retired that was not live (or twice)");
    }
}

/// Apply what a donation changed to the scheduler: the thread's effective priority **as the graph has it now** (the change told a value, but another hart may
/// have moved it since, and its own apply may come before or after this one: each reads the mirror after it wrote, and goes again if it moved, so the last
/// write is the current value), and a reschedule where one is owed. Interrupts off; no `PI` lock is held (the walk let go of the node before it told).
fn pi_apply(g: &KGraph, c: kcore::donate::Change) {
    // (STR14: a hold's node is not a thread: it has no run queue, port filing or futex mark; what it lends reaches the holder by the walk's next step)
    if kcore::donate::is_hold(c.tid) {
        return;
    }
    let mut eff = c.eff;
    loop {
        let _ = sched().set_effective_on(hart(), c.tid, eff);
        match kcore::donate::eff(g, c.tid) {
            Some(now) if now != eff => eff = now,
            _ => break,
        }
    }
    // (IPF2: a thread that waits at a port is filed by its priority: it is refiled with no lock held, `drain_port_work`, at this hart's next
    // defined point, which `need_resched` brings: the return of the call that changed the priority, at the latest)
    let refile = port_hooks().is_some_and(|hooks| {
        obs_rec(c.tid).is_some_and(|rec| crate::user::port_priority_changed(hooks, hart(), rec))
    });
    note_resched();
    if refile {
        crate::percpu::this()
            .need_resched
            .store(true, Ordering::Relaxed);
    }
    // (NR10: a thread that waits for a PI futex is filed in the lock's queue at the priority it had; its node is marked and the thread is woken to file itself again,
    // under its own bucket's lock and no other: this change is told with whatever locks its maker holds, and a second bucket's lock is not one of them to take)
    if tab()
        .get(c.tid, &g.pin)
        .is_some_and(|r| r.futex.mark_stale())
    {
        wake_many_quiet(&[c.tid]);
    }
}

/// The priority a thread waiting at a port is filed under (IPF2): its effective priority as the donation graph has it (a load: it is read under
/// `PORTQ`). Interrupts off.
pub fn waiter_priority(tid: Tid) -> Prio {
    kcore::donate::eff(&KGraph::new(), tid).unwrap_or(0)
}

/// Run `f` on the donation graph; `f` hands each priority change it makes to the sink, which applies it to the run queues once the changed thread's lock is let
/// go. Interrupts must be off, and no other lock is needed (the PI futex calls this with a futex bucket's lock held: `FUTEX` is before `PI`). Nothing is
/// collected and nothing allocated.
pub fn pi_op<R>(f: impl FnOnce(&KGraph, &mut dyn FnMut(kcore::donate::Change)) -> R) -> R {
    let g = KGraph::new();
    f(&g, &mut |c| pi_apply(&g, c))
}

/// Donations the graph refused because a cycle of blocked calls or a chain too long would have followed: the diagnostic of SCHED-SMP-SPEC 4.8 (L22),
/// `debug_stat` selector 20.
pub static DONATIONS_REFUSED: AtomicU64 = AtomicU64::new(0);

/// The registrations of a wait that found the predicate already true (`Registered::Met`), and the times a run of [`MET_RUN`] of them in a row fell
/// back to a poll of a millisecond (OSP4 re-review finding 4): `debug_stat` 335 and 336.
pub static WAIT_MET: AtomicU64 = AtomicU64::new(0);
pub static WAIT_MET_POLLS: AtomicU64 = AtomicU64::new(0);

/// How many `Registered::Met` in a row a wait looks again at once before it backs off to a poll of a millisecond: a predicate that is true at the
/// registration and false at the look (a waker and a taker in step with the waiter) must not keep the waiter spinning.
const MET_RUN: u32 = 8;

/// A `channel_call` has finished (L24): a thread it woke for a direct hand-off that is still queued on this hart (the caller did not block after all) is
/// offered to the other harts, which the hand-off had left unmarked.
pub fn push_owed() {
    irq::off(|| {
        sched().push_owed_on(hart());
        note_resched();
    });
}

/// `tid` begins a `channel_call` (DC1, OSP4 part 3): its number is the thread's own next (CALL2: a counter in its donation node, no global one), returned; from
/// here until [`pi_call_end`], a reader of its request lends it the priority ([`pi_donate_for_call`]). The thread's own node lock alone (`PI`); no big lock.
pub fn pi_call_begin(tid: Tid) -> u64 {
    irq::off(|| kcore::donate::call_next(&KGraph::new(), tid))
}

/// `tid` is in call `call` again (CALL3: `channel_call_resume`): the donation graph knows it as it knew it, and the thread that read the request, if there is one
/// (`reader`, 0 for none), is lent `tid`'s priority again. A call that was replied to meanwhile lends nothing more: its lend goes with `pi_call_end`.
pub fn pi_call_resume(tid: Tid, call: u64, reader: u64) {
    irq::off(|| kcore::donate::call_begin(&KGraph::new(), tid, call));
    if reader != 0 {
        pi_donate_for_call(tid, call, reader as Tid);
    }
}

/// What the calling thread was made with (`debug_stat` 442, WN2): its wait record, bound to it (1), its own section (2) and its set of kept calls (4).
pub fn wait_state() -> u64 {
    let me = current();
    let mut state = u64::from(obs_rec(me).is_some_and(|rec| {
        crate::user::obj_shared().is_some_and(|s| s.recs().thread(rec) == Some(me))
    }));
    if let Some(s) = own_sec_take() {
        state |= u64::from(s.own_of_thread()) << 1;
        own_sec_put(s);
    }
    state | u64::from(own_part().is_some_and(|p| p.lock().calls.is_some())) << 2
}

/// The calling thread keeps call `r` parked (CALL3): the oldest it keeps goes out of its array when the array is full, and is returned for the caller to end. Under the
/// thread's own lock, which comes before `OBJ`, and nothing else. The array is made with the thread (WN2): no memory is taken.
pub fn park_call(r: kcore::parkedset::ParkedRef) -> Option<kcore::parkedset::ParkedRef> {
    #[cfg(feature = "fault-alloc")]
    crate::heap::faultalloc::at_park();
    let p = own_part();
    let mut g = p.as_ref().map(|p| p.lock());
    let Some(calls) = g.as_mut().and_then(|g| g.calls.as_mut()) else {
        debug_assert!(false, "a thread that calls has its set of kept calls");
        return Some(r); // (nobody would hold it: the caller ends it)
    };
    calls.push(r)
}

/// Does the calling thread keep call `id` of end `end` parked (CALL3)?
pub fn keeps_call(end: kcore::object::ObjId, id: u64) -> bool {
    own_part().is_some_and(|p| p.lock().calls.as_ref().is_some_and(|c| c.contains(end, id)))
}

/// The calling thread no longer keeps call `id` of end `end` (resumed): whether it did.
pub fn unpark_call(end: kcore::object::ObjId, id: u64) -> bool {
    own_part().is_some_and(|p| p.lock().calls.as_mut().is_some_and(|c| c.take(end, id)))
}

/// The call the calling thread's last `channel_call` kept, for its reply's `a3` (0: none; CALL3).
pub fn take_kept() -> u64 {
    own_part().map_or(0, |p| p.take_kept())
}

/// The reply to `tid`'s call `call` was staged (CALL2): the priority its reader was lent goes back, if `tid` is still in that call.
pub fn pi_call_replied(tid: Tid, call: u64) {
    irq::off(|| pi_op(|g, sink| kcore::donate::call_replied(g, (tid, call), sink)));
}

/// The reader `to` of call `call`'s request, made by `from`, is lent `from`'s priority if that call is still `from`'s (DC1): the check and the edge under the
/// two nodes' locks, so a donation cannot outlive the call. Made under the channel's lock (`PI` after `OBJ`) by the read that takes the request.
pub fn pi_donate_for_call(from: Tid, call: u64, to: Tid) {
    irq::off(|| {
        pi_op(|g, sink| {
            if let Err(e) = kcore::donate::donate_for_call(g, (from, call), to, sink) {
                // (a cycle or a chain too long is a deadlock of blocked calls, which their deadlines will break: that is what is counted)
                if matches!(
                    e,
                    kcore::donate::DonateError::Cycle | kcore::donate::DonateError::TooDeep
                ) {
                    DONATIONS_REFUSED.fetch_add(1, Ordering::Relaxed);
                }
            }
        });
    });
}

/// `tid`'s `channel_call` ended (DC1): it is in no call, and the priority it lent goes back.
pub fn pi_call_end(tid: Tid) {
    irq::off(|| pi_op(|g, sink| kcore::donate::call_end(g, tid, sink)));
}

/// A thread is leaving: no edge is made to or from it from now on (the first step of its death, `pi_thread_gone`).
pub fn pi_leaving(tid: Tid) {
    irq::off(|| kcore::donate::leaving(&KGraph::new(), tid));
}

/// A user thread has exited and its PI futexes are settled: the donations it made and received lapse.
pub fn pi_gone(tid: Tid) {
    irq::off(|| pi_op(|g, sink| kcore::donate::gone(g, tid, sink)));
}

/// How many shards the thread table has.
pub fn shards() -> usize {
    tab().shards()
}

/// Run `f` on the user part of every thread in shard `shard` of the thread table, in one epoch read section with interrupts off (no lock): a walk of
/// the table with a preemption point between two shards is a call per shard.
pub fn each_user_part_in(shard: usize, mut f: impl FnMut(Tid, &ksys::UserPart)) {
    irq::off(|| {
        let pin = klock::kdomain::pin();
        tab().for_each_in(shard, &pin, |tid, r| {
            if let Some(p) = r.part.as_deref() {
                f(tid as Tid, p);
            }
        });
    });
}

/// A thread's current priority (its base: nothing donates yet).
pub fn priority_of(tid: Tid) -> Option<Prio> {
    irq::off(|| sched().priority(tid))
}

/// A thread's timer slack as set (nanoseconds; the THREAD topic's `timer_slack`).
pub fn timer_slack_of(tid: Tid) -> Option<u64> {
    irq::off(|| sched().timer_slack_of(tid))
}

/// `thread_set_sched`'s SLACK (T363, VID6): a thread's timer slack, applied from its next sleep; 0 sets what it was made with (its creator's, Linux's rule). The thread's
/// home hart's run-queue lock, as a change of priority takes it, and nothing else.
pub fn set_timer_slack(tid: Tid, slack: u64) {
    // (0 is the slack the thread was made with, which its user part keeps, a kernel thread's being the default: read with no lock, under the epoch)
    let slack = if slack == 0 {
        with_rec(tid, |r| r.part.as_deref().map(|p| p.slack_default()))
            .flatten()
            .unwrap_or(DEFAULT_SLACK)
    } else {
        slack
    };
    irq::off(|| {
        let _ = sched().set_timer_slack(tid, slack);
    });
}

pub fn set_priority(tid: Tid, prio: Prio) {
    irq::off(|| {
        set_priority_held(tid, prio);
        note_resched();
    });
}

/// A thread's base priority changes (interrupts off, no big lock needed): the scheduler's record first (it writes the base as the effective priority too), then the
/// graph (the effective priority is the larger of the new base and what is donated to it), then the effective priority the graph has, in every case: the
/// graph's change list is empty when the donated priority was already the larger one, and a boosted owner must not fall back to its base.
fn set_priority_held(tid: Tid, prio: Prio) {
    let _ = sched().set_priority_on(hart(), tid, prio);
    pi_op(|g, sink| {
        kcore::donate::set_base(g, tid, prio, sink);
        if let Some(eff) = kcore::donate::eff(g, tid) {
            pi_apply(g, kcore::donate::Change { tid, eff });
        }
    });
}

/// A thread's effective priority: its base raised by what is donated to it (the scheduler's priority for a thread that is not in the table).
pub fn effective_priority_of(tid: Tid) -> Option<Prio> {
    irq::off(|| {
        let g = KGraph::new();
        kcore::donate::eff(&g, tid).or_else(|| sched().priority(tid))
    })
}

/// End the calling thread. Its stack is freed by whoever `join`s it, or, if it is detached, by the hart that switches away from it
/// (`finish_switch`); `join` of a detached thread therefore returns false.
#[allow(clippy::expect_used, clippy::unreachable)] // INVARIANT: the caller is a running thread; an exited thread is never scheduled again
pub fn exit() -> ! {
    // (T335 slice E: a thread syncs what it owes before it ends, `user::lifecycle::leave`; nobody else could)
    // (and its record goes here, with any room it kept: the stack `reschedule` would carry it on is never resumed, OD285 (11))
    let owed = crate::percpu::owed(|_, o| core::mem::take(o));
    debug_assert!(!owed.is_pending(), "a thread ends owing a copy sync");
    debug_assert!(
        dying_get().is_quiet(),
        "a thread ends with destructions unpaid on its dying list (ORG1)"
    );
    // (a pager need it left and never took goes with it: the count of needs held goes down)
    if owed.has_need() {
        crate::vmofam::need_dropped();
    }
    drop(owed);
    irq::off(|| {
        let h = my_hart();
        let transit_at_exit = sched().in_transit(h);
        #[cfg(debug_assertions)]
        if change_holds(|h| h & !UNCHARGED_BIT).is_some_and(|h| h & UNCHARGED_BIT != 0) {
            UNCHARGED.fetch_sub(1, Ordering::Relaxed);
        }
        {
            let sc = sched();
            sc.exit_on(h).expect("running thread");
            // (the joiner, if one has claimed the slot: no lock. The exit is `Exited` under the run-queue lock before this load, and a joiner stored its claim before it
            // looked at the state, with a fence between each pair, so one of the two sees the other: a joiner that did not see `Exited` is seen here and woken, and its
            // wake counts whether it has blocked yet or only prepared to)
            core::sync::atomic::fence(Ordering::SeqCst);
            let joiner = running_rec().joiner.load(Ordering::SeqCst);
            if joiner != 0 {
                let _ = sc.wake_on(h, joiner);
            }
            // (a thread nobody joins is freed by the hart that switches away from it: `finish_switch`)
            // a joiner just woken on this hart marked it (deferred mode): the hart makes its own designation right before the
            // switch, or the mark would stay set with no flag and no poke owed (PR 263 review)
            sc.reschedule_on(h);
        }
        // negative control (L11d, T164): the stack is freed while this thread still runs on it, and the record is kept, as a premature
        // free would leave it. The poison of a freed stack (`kstack`, in every kernel with debug assertions) is then overwritten by the
        // frames this thread pushes on its way out, and the next hand-out of the slot stops the kernel ("kernel stack slot N was
        // written after it was freed")
        #[cfg(feature = "fault-early-reap")]
        {
            // SAFETY: a negative-control kernel only: the thread takes its own stack out of its own record (nothing reaps it while it runs), which only a diagnostic walk
            // under the shard's lock could read meanwhile.
            let freed = unsafe { running_rec().take_stack() };
            drop(freed);
            // (and the thread goes on running kernel code on the freed stack, as one freed early would: a few kilobytes of frames, past
            // the line the free left unpoisoned for its own frames; the switch alone is too shallow to reach it)
            core::hint::black_box(early_reap_frames(8));
            // (then the slot is handed out again at once, here: the free list is last in, first out, so this takes the slot just freed and
            // its check stops the kernel; left to another hart's next spawn, that hart could zero the stack under this thread first and
            // the kernel would die of a wild fault instead of the report)
            drop(crate::kstack::alloc());
        }
        let switched = reschedule();
        exited_thread_runs_again(ScheduledAgain {
            exit_hart: h,
            transit_at_exit,
            switched,
        });
    });
    unreachable!();
}

/// The `fault-early-reap` control's frames on a freed stack: `n + 1` frames of 256 bytes and more.
#[cfg(feature = "fault-early-reap")]
#[inline(never)]
#[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: a negative-control kernel only; n counts down from 8, and the index is below 256
fn early_reap_frames(n: u32) -> u64 {
    let pad = core::hint::black_box([n as u8; 256]);
    if n == 0 {
        u64::from(pad[0])
    } else {
        early_reap_frames(n - 1) + u64::from(pad[(n as usize * 97) % 256])
    }
}

/// Wait for `tid` to exit, then free its stack and record. Returns false, without
/// waiting, if there is nothing to join: the thread is the caller itself, unknown, or
/// already joined by someone else (a thread can be joined once).
///
/// No thread-table lock is held while waiting (TTB1): the joiner claims the target's `joiner` slot (an atomic of its record), prepares to block, and looks at the
/// state; `exit` wakes the claimant after it set the state (the pair of fences in the two makes a lost wake impossible). The removal takes the shard's lock.
#[allow(clippy::expect_used)] // INVARIANT: the caller is a running thread
pub fn join(tid: Tid) -> bool {
    loop {
        let result = irq::off(|| {
            let me = running_here();
            if tid == me {
                return Some(false);
            }
            // (claim the slot: a thread is joined once; a second joiner finds it taken. Our own claim from an earlier pass is ours still)
            let claimed = with_rec(tid, |r| {
                match r
                    .joiner
                    .compare_exchange(0, me, Ordering::SeqCst, Ordering::SeqCst)
                {
                    Ok(_) => true,
                    Err(who) => who == me,
                }
            });
            match claimed {
                None => return Some(false),        // (unknown, or reaped already)
                Some(false) => return Some(false), // (someone else is joining it)
                Some(true) => {}
            }
            core::sync::atomic::fence(Ordering::SeqCst);
            // (prepared before the look, as every wait: a wake that comes after it counts)
            sched().prepare_block_on(my_hart()).expect("running thread");
            // (the state is read first: a guard in the scrutinee would live through every arm)
            let state = sched().state(tid);
            match state {
                None => {
                    let _ = sched().cancel_block_on(hart());
                    Some(false)
                }
                // (an exited thread whose switch is not yet complete, G4, is still on its stack: look again)
                Some(State::Exited) if sched().is_in_transit(tid) => {
                    let _ = sched().cancel_block_on(hart());
                    None
                }
                Some(State::Exited) => {
                    let _ = sched().cancel_block_on(hart());
                    // (the stack is freed after the shard's lock is let go; two joiners cannot both reap: the second finds nothing)
                    Some(reap_thread(tid, false))
                }
                Some(_) => {
                    let blocked = sched().block_on(my_hart()).expect("running thread");
                    if blocked {
                        reschedule();
                    }
                    None
                }
            }
        });
        if let Some(joined) = result {
            return joined;
        }
    }
}

/// What a `wait_deadline_registered` registration did.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Registered {
    /// Registered: the thread sleeps until it is woken or its deadline.
    Yes,
    /// Not registered for want of memory (a `channel_call`'s map entry): the thread sleeps for a millisecond at most and looks again, as a poll.
    Poll,
    /// Not registered because the predicate holds already (or the object went), as the registration found it under the list's lock (OSP4 review
    /// finding 4): the thread does not sleep, and looks again at once.
    Met,
}

/// The futex wait of the quiet path of L19: **no big kernel lock** (the thread table is read under the epoch, the scheduler has its own locks, the switch
/// releases a lock the thread does not hold). Interrupts are off (it runs inside a trap). `ready` must be readable with no lock. The thread
/// prepares to block before it looks, as [`wait_prepared`] does; nothing else of [`wait_prepared`] is needed (the caller took the quiet path only
/// with no suspend state and no copy-on-write sync pending, and `ready` says when something else has happened: the running process's attention word moved).
#[allow(clippy::expect_used)] // INVARIANT: the caller is a running thread, which the scheduler always has on its hart
pub fn wait_deadline_futex_quiet(mut ready: impl FnMut() -> bool, deadline: u64) -> bool {
    assert_no_hart_section();
    let mut slept = false;
    loop {
        let _ = sched().prepare_block_on(my_hart());
        if ready() {
            let _ = sched().cancel_block_on(hart());
            return true;
        }
        if now_ns() >= deadline {
            let _ = sched().cancel_block_on(hart());
            return false;
        }
        count_sleep(&mut slept);
        if sched()
            .sleep_until_on(my_hart(), deadline)
            .expect("running thread")
        {
            reschedule();
        }
    }
}

/// The plan's one **prepare-first** sleep (ODV1, SCHED-SMP-SPEC 3.7), for a waiter whose condition and waker take **no object lock** (the deferred-work workers' idle
/// sleep and a caller's wait for their completions; lock-free waiters of later items use it too): the thread prepares to block, **then** looks at `ready`, then
/// registers (`register`, as `wait_deadline_registered`'s: `Met` looks again, `Poll` sleeps a millisecond at most), then sleeps until woken or `deadline`. A wake that
/// dequeues the thread after the look finds it prepared and is not lost. A thread that leaves cancels the preparation.
///
/// `ready` and `register` run with interrupts off and **no lock held by this function**. A user thread first syncs what it owes
/// (the copies' translations: `cow_sync`; and a `thread_suspend`: `suspend_blocks`, where it **stops and sleeps until resumed**, OLF4; with interrupts on,
/// before it prepares: they can block it); a kernel thread has none to sync. Returns whether `ready` held.
pub fn wait_prepared(
    ready: impl FnMut() -> bool,
    register: impl FnMut() -> Registered,
    deadline: u64,
) -> bool {
    wait_at(AtHead::Stop, ready, register, deadline) == Waited::Ready
}

/// [`wait_prepared`] that does not stop a suspended thread: for the stop itself (`suspend_blocks`, the park at the return to user mode) and for a wait that
/// is inside the kernel's own work and certain to end soon (the deferred workers' completions: the waiter lends the worker its priority, which a stop
/// would leave lent for as long as it lasts). The thread stops at its next wait or at its return.
pub fn wait_unstopping(
    ready: impl FnMut() -> bool,
    register: impl FnMut() -> Registered,
    deadline: u64,
) -> bool {
    wait_at(AtHead::Never, ready, register, deadline) == Waited::Ready
}

/// [`wait_prepared`] that comes back with [`Waited::Stop`] instead of stopping: for a wait that holds something another waiter needs (a port's poller, which
/// may hold the port's baton): the caller hands it on, calls `suspend_blocks` itself and waits again.
pub fn wait_leaving(
    ready: impl FnMut() -> bool,
    register: impl FnMut() -> Registered,
    deadline: u64,
) -> Waited {
    wait_at(AtHead::Leave, ready, register, deadline)
}

/// What a wait does at the head of its loop when its thread is to stop.
#[derive(Clone, Copy, PartialEq, Eq)]
enum AtHead {
    Stop,
    Never,
    Leave,
}

/// How a wait ended.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Waited {
    Ready,
    Deadline,
    /// A `thread_suspend` is pending ([`wait_leaving`] alone).
    Stop,
}

#[allow(clippy::expect_used)] // INVARIANT: the caller is a running thread, which the scheduler always has on its hart
fn wait_at(
    at_head: AtHead,
    mut ready: impl FnMut() -> bool,
    mut register: impl FnMut() -> Registered,
    deadline: u64,
) -> Waited {
    assert_no_hart_section();
    let mut slept = false;
    let mut met_run = 0u32;
    loop {
        // (1) what the thread owes, with interrupts on and before it prepares: a user thread's only
        if own_part().is_some() {
            match at_head {
                AtHead::Stop => crate::user::suspend_blocks(),
                AtHead::Leave if crate::user::suspend_unrecorded() => return Waited::Stop,
                AtHead::Leave | AtHead::Never => {}
            }
            crate::user::cow_sync();
        }
        let result = irq::off(|| {
            // (2) prepared, (3) then the look
            let _ = sched().prepare_block_on(my_hart());
            if at_head != AtHead::Never && own_part().is_some() && crate::user::suspend_unrecorded()
            {
                // (suspended after the look at the head of this wait: go round, the head stops the thread; a wake of the suspender's would be lost on a thread not yet prepared)
                let _ = sched().cancel_block_on(hart());
                return None;
            }
            if ready() {
                let _ = sched().cancel_block_on(hart());
                return Some(Waited::Ready);
            }
            if now_ns() >= deadline {
                let _ = sched().cancel_block_on(hart());
                return Some(Waited::Deadline);
            }
            // (4) the registration
            let mut registered = register();
            if registered == Registered::Met {
                WAIT_MET.fetch_add(1, Ordering::Relaxed);
                met_run = met_run.saturating_add(1);
                if met_run < MET_RUN {
                    let _ = sched().cancel_block_on(hart());
                    return None;
                }
                WAIT_MET_POLLS.fetch_add(1, Ordering::Relaxed);
                met_run = 0;
                registered = Registered::Poll;
            } else {
                met_run = 0;
            }
            // (5) the sleep
            count_sleep(&mut slept);
            let until = if registered == Registered::Yes {
                deadline
            } else {
                deadline.min(now_ns().saturating_add(MS))
            };
            if sched()
                .sleep_until_on(my_hart(), until)
                .expect("running thread")
            {
                reschedule();
            }
            None
        });
        if let Some(r) = result {
            return r;
        }
    }
}

/// Wake every thread in `tids` that is blocked, **then** reschedule once (SMP review finding 1, T62): all of
/// them are runnable before any of them can run, so a woken high-priority thread cannot preempt the waker
/// before the next one was woken (which, with a mid-priority hog on the hart, would leave the next one
/// blocked until the waker ran again). A thread that is not blocked is left alone (harmless to waiters that
/// re-check).
pub fn wake_many(tids: &[Tid]) {
    irq::off(|| {
        for &tid in tids {
            if sched().state(tid) == Some(State::Blocked) {
                WAKES.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            }
            let _ = sched().wake_on(hart(), tid);
        }
        note_resched();
    });
}

/// `wake_many` for a caller that already has interrupts off and holds no big kernel lock (L14: `futex_wake` wakes with its bucket lock held).
/// The same wakes, the same reschedule mark; the switch itself happens where the caller returns (a trap's exit, X7).
pub fn wake_many_quiet(tids: &[Tid]) {
    debug_assert!(!irq::enabled(), "a quiet wake needs interrupts off");
    for &tid in tids {
        if sched().state(tid) == Some(State::Blocked) {
            WAKES.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        }
        let _ = sched().wake_on(hart(), tid);
    }
    note_resched();
}

/// The wakes an answer collected ([`kcore::observe::Answer::drain_wakes`]), made as one batch: every woken thread is runnable before the reschedule
/// they ask for (T62, as `wake_many`). `sync`: by a thread that is about to block (a `channel_call` that queued its request, L24: the section that queued
/// it set the hart's `wake_sync` flag): each woken thread is placed on this hart with no IPI and runs here when the caller blocks. Interrupts off.
pub fn wake_chain_quiet(
    ans: &mut kcore::observe::Answer,
    recs: &kcore::obsrec::RecArena,
    sync: bool,
) {
    debug_assert!(!irq::enabled(), "a quiet wake needs interrupts off");
    if !ans.has_wakes() {
        return;
    }
    ans.drain_wakes(recs, |tid| {
        if sched().state(tid) == Some(State::Blocked) {
            WAKES.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        }
        let _ = if sync {
            sched().wake_sync_on(hart(), tid)
        } else {
            sched().wake_on(hart(), tid)
        };
    });
    note_resched();
}

/// [`wake_chain_quiet`] with interrupts turned off for it: the caller's collection was made with them off, or they are turned off from the collection on.
pub fn wake_chain(ans: &mut kcore::observe::Answer, recs: &kcore::obsrec::RecArena) {
    irq::off(|| wake_chain_quiet(ans, recs, false));
}

/// Is `tid` blocked right now (a test hook)?
pub fn is_blocked(tid: Tid) -> bool {
    irq::off(|| sched().state(tid) == Some(State::Blocked))
}

// Wake-path counters (slice W step 0): how often a thread blocks, how often it is woken and finds its
// condition still false (a spurious wake: what targeted wake removes), and how many threads are woken.
static SLEEPS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
static RESLEEPS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
static WAKES: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// A thread is about to block; `slept` says it already blocked once in this wait (so it was woken
/// without being satisfied).
fn count_sleep(slept: &mut bool) {
    use core::sync::atomic::Ordering::Relaxed;
    SLEEPS.fetch_add(1, Relaxed);
    if *slept {
        RESLEEPS.fetch_add(1, Relaxed);
    }
    *slept = true;
}

/// `debug_stat` 337 to 339 and 341 (OSP4 part 3): the lock-free returns that loaded a thread's FP or vector copy, the returns from a lock-free path that
/// went the slow way for that state, the hot calls that fell back to the full path, and those that ended on the full return; 342 (OSP5): the chunks of
/// the object slot table made since boot (each one take of `SLOTGROW`); 343 and 344 (OSP7): the trap entries whose FP or vector state could not be saved with
/// no lock (`fp::entry_save`), and the returns to user mode that went `user::activate_current`'s slow way; 356 (MLK follow-up): the calls the
/// full path made again after a hot call slept and fell back.
#[inline(never)]
fn lock_path_stat(which: u64) -> u64 {
    use core::sync::atomic::Ordering::Relaxed;
    match which {
        337 => crate::fp::QUIET_LOADS.load(Relaxed),
        338 => crate::fp::LOCKED_RETURNS.load(Relaxed),
        339 => crate::user::hot::FALLBACKS.load(Relaxed),
        341 => crate::user::hot::FULL_TAILS.load(Relaxed),
        342 => crate::user::obj_shared().map_or(0, |s| s.cells().chunks() as u64),
        343 => crate::fp::SLOW_SAVES.load(Relaxed),
        344 => crate::user::SLOW_RETURNS.load(Relaxed),
        345 => 0, // (ORG1 deleted the quiet-notify counter: a call has no cleaning to skip)
        346 => crate::user::timers::TICK_RAISES.load(Relaxed),
        356 => crate::user::QUIET_FALLBACKS_AFTER_SLEEP.load(Relaxed),
        _ => 0,
    }
}

/// The part of the suite the kernel line asks for (`shard=`; `debug_stat` 13), apart so that `wake_stat`'s frame stays small.
#[inline(never)]
fn shard_arg() -> u64 {
    if crate::dtb::boot_arg_present("shard=a") {
        1
    } else if crate::dtb::boot_arg_present("shard=b") {
        2
    } else if crate::dtb::boot_arg_present("shard=c") {
        7
    } else if crate::dtb::boot_arg_present("shard=d") {
        8
    } else if crate::dtb::boot_arg_present("shard=f") {
        9
    } else if crate::dtb::boot_arg_present("shard=g") {
        10
    } else if crate::dtb::boot_arg_present("shard=h") {
        11
    } else if crate::dtb::boot_arg_present("shard=i") {
        12
    } else if crate::dtb::boot_arg_present("shard=j") {
        13
    } else if crate::dtb::boot_arg_present("shard=l") {
        14
    } else if crate::dtb::boot_arg_present("shard=m") {
        15
    } else if crate::dtb::boot_arg_present("shard=x") {
        5 // (the exhaustion boot, T255: the suite runs its one test that fills the machine's commit)
    } else if crate::dtb::boot_arg_present("shard=e") {
        6 // (the end-of-range counter boot, T261 A5: the suite runs its one test that drives the counters to their ends)
    } else if crate::dtb::boot_arg_present("shard=k") {
        // 3: the kernel-only boot; 4: the same without the tests marked `slow` (`kfast`)
        if crate::dtb::boot_arg_present("kfast") {
            4
        } else {
            3
        }
    } else {
        0
    }
}

/// The slice of the run the kernel line asks for (`kslice=<i>/<n>`; `debug_stat` 440), apart so that `wake_stat`'s frame stays small.
#[inline(never)]
fn kslice_arg() -> u64 {
    crate::dtb::boot_arg_value("kslice=")
        .and_then(|v| {
            let (i, n) = v.split_once('/')?;
            let (i, n) = (i.parse::<u64>().ok()?, n.parse::<u64>().ok()?);
            ((2..=255).contains(&n) && i < n).then_some(n << 8 | i)
        })
        .unwrap_or(0)
}

/// The counter `which` (0 sleeps, 1 spurious wakes, 2 wakes); 0 for an unknown index.
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: the sums are on `which` in the arms that match a range (16..=23 and the like) and on a hart index below the hart count
pub fn wake_stat(which: u64) -> u64 {
    use core::sync::atomic::Ordering::Relaxed;
    match which {
        20 => DONATIONS_REFUSED.load(Relaxed),
        // 335 and 336: the registrations of waits that found the predicate already true, and the runs of them that fell back to a poll (OSP4)
        335 => WAIT_MET.load(Relaxed),
        336 => WAIT_MET_POLLS.load(Relaxed),
        // 337 to 339 and 341: what sends a quiet path the slow way (OSP4 part 3; a frame of its own, KT13); 342: the slot table's chunks (OSP5)
        // 343 and 344: the trap entries and the returns that went the slow way; 345: the calls' notifies that needed none; 346: the timers the tick
        // raised with no object lock (OSP7)
        337..=339 | 341..=346 | 356 => lock_path_stat(which),
        // 120 to 124: the backstops (PL8): objects, (121: gone, IPK4), processes, user threads, DMA pages
        120 => crate::user::backstops().objects as u64,
        122 => crate::user::backstops().processes as u64,
        123 => crate::user::backstops().user_threads as u64,
        124 => crate::user::backstops().dma_total_pages,
        // 125: the placement policy in force (PM4): 0 spread, 1 pack
        125 => sched().policy() as u64,
        // 126: whether the firmware has the system suspend extension (PM3): 1 yes, 0 no
        126 => u64::from(crate::arch::sbi::system_suspend_present()),
        // 127: 1 if the scheduling class is round-robin (the controls that need a thread starved by priority skip themselves)
        127 => u64::from(cfg!(feature = "sched-round-robin")),
        // (HD2: is `aslr=off` in force?)
        128 => u64::from(crate::entropy::aslr_off()),
        131 => crate::user::unknown_calls(),
        // (KT9: 1 when this kernel has the allocation-failure hooks, `debug_stat` 200 to 202)
        203 => u64::from(cfg!(feature = "fault-alloc")),
        // (132, the T243 report, is answered by `user::trap::debug_stat_call` itself: it prints the user state too)
        // (T213 M2: sums over every hart of the counters a benchmark reads before and after: 209 reschedule IPIs received, 210 retentive suspends,
        // 211 `wfi` idles, 212 nanoseconds idle; 213 the idle policy a boot argument asked for: 0 normal, 1 `idle=nosuspend`, 2 `idle=spin`)
        209..=215 => idle_stat(which),
        0 => SLEEPS.load(Relaxed),
        1 => RESLEEPS.load(Relaxed),
        2 => WAKES.load(Relaxed),
        // (IOMMU7: 146 live vectors, 149 vectors leaked, 162 vector notices, 163 notices that fired their object)
        3..=5 | 140..=144 | 146 | 149 | 162 | 163 | 371 | 372 => crate::aia::stat(which),
        // 150 to 157: the IOMMU's counters (IOMMU5, IOMMU-SPEC 7.3); 147: the stray identities taken (IOMMU7)
        147 | 150..=161 => crate::iommu::stat(which),
        // 6: the `time` counter (its rate is selector 105), so a benchmark need not depend on user-mode counter access
        // or on the 1 ms tick; 7: 1 if the kernel command line has `bench=full` (SCHED-SMP-SPEC 6.1)
        6 => crate::timer::now(),
        // 8: the longest interrupts-off span seen (cycles; 0 unless built with `latency-trace`)
        8 => crate::latency::irq_off_max().0,
        7 => u64::from(crate::dtb::boot_arg_present("bench=full")),
        // 14: the longest interrupts-off span since the last reading (in the units of 8), and the trace starts again from zero (the log says where the span ended) (T207 PR 4: a test measures what it does; 0 unless built with `latency-trace`)
        14 => crate::latency::take_window(),
        // 9: 1 if the kernel command line has `net=lossy` (the harness runs the guest behind the lossy relay, S9-SPEC Q30)
        9 => u64::from(crate::dtb::boot_arg_present("net=lossy")),
        // 15: the host ports of this boot's test fixtures (`hostports=<tcp>,<dns>,<http>,<refused>` on the kernel line, T195: the harness binds them where
        // the host has room, so two boots on one host do not collide), as `kcore::testlog::host_ports` packs them; 0 when the line has none
        15 => {
            crate::dtb::boot_arg_value("hostports=").map_or(0, |v| kcore::testlog::host_ports(&v))
        }
        // 340: which half of the 4 GiB kernel-only boot the kernel line asks for (`kpart=rest`: 1, every Kernel test but the harness's `BIG_SECOND_HALF`;
        // `kpart=threads`: 2, those alone; `kpart=noswap`: 3, every Kernel test but the heavy swap and lifecycle tests; `kpart=swap`: 4, those alone; 0 for any other boot: it runs with the rest). The 4 GiB boot outgrew its 300 s budget as one boot (TESTING.md, Budgets)
        340 => {
            if crate::dtb::boot_arg_present("kpart=rest") {
                1
            } else if crate::dtb::boot_arg_present("kpart=threads") {
                2
            } else if crate::dtb::boot_arg_present("kpart=noswap") {
                3
            } else if crate::dtb::boot_arg_present("kpart=swap") {
                4
            } else {
                0
            }
        }
        // 440: the slice of the suite the kernel line asks for (`kslice=<i>/<n>`: the tests whose name hashes to `i` of `n`, and the images the others fetch; TESTING.md,
        // Budgets): `n << 8 | i`, 0 for a boot that runs every slice (`n` is at least 2 and at most 255, `i` below it; anything else reads as 0, and the harness refuses it)
        440 => kslice_arg(),
        // 13: which part of the suite the kernel line asks for: 0 all of it, 1 `shard=a` (the larger part), 2
        // `shard=b` (the network tests and the heaviest stress tests; the list is in the suite), 3 `shard=k` (the kernel-only boot: the Kernel tests, `init/ktests.txt`), 5 `shard=x` (the exhaustion boot, T255: one test), 6 `shard=e` (the end-of-range counter boot, T261 A5: one test), 7 `shard=c` (the slowest tests of what was `a`; the list is in the suite), 8 `shard=d`, 9 `shard=f`, 10 `shard=g`, 11 `shard=h`, 12 `shard=i`, 13 `shard=j`, 14 `shard=l` and 15 `shard=m` (more of them, and half of `b`: the lists are in the suite); CI runs a, b, c, d, f, g, h, i, j, l and m as parallel jobs (TESTING.md, OD121, Budgets)
        13 => shard_arg(),
        // 100 and 101: the lowest byte address of RAM and the address after the highest (from the device tree, PL4); 102 and 103: the
        // frames of RAM the tree describes and the frames the allocator manages; 104: where the kernel image starts
        // 110 and 111: executable pages mapped by faults, and the times the instruction caches were synchronised for them (PL7)
        110 => crate::smp::icache_pages(),
        111 => crate::smp::icache_syncs(),
        // 109: the kernel heap's leak oracle (`heap::leak_oracle`, wrapping): taken before and after something, `before - after` is the heap
        // bytes it kept (MM5's acceptance test: what a confined program holds against what its job was charged)
        109 => heap_free() as u64,
        100..=104 => memory_stat(which),
        // 105: the frequency of the `time` counter (selector 6), in hertz, from the device tree
        105 => crate::timer::timebase(),
        // 107: the first eight bytes the entropy pool produced after it was keyed (test builds; 0 in release), different at every boot; 108: 1 if
        // the pool had a real seed (rng-seed, kaslr-seed or Zkr), 0 if not (then the kernel does not randomise addresses)
        107 => crate::entropy::first_output(),
        108 => u64::from(crate::entropy::seeded()),
        // 106: calls the kernel made to the SBI IPI extension (0: inter-hart interrupts are IMSIC messages, PL6)
        106 => crate::arch::sbi::ipi_calls() as u64,
        // 10 to 12: scheduler statistics (pulls, settles, marks)
        10..=12 => sched_stat(which),
        _ => 0,
    }
}

/// `wake_stat`'s 100 to 104 (PL4), apart so that its frame does not hold five copies of the memory statistics.
fn memory_stat(which: u64) -> u64 {
    let m = crate::kmem::stats();
    match which {
        100 => m.ram_first << 12,
        101 => m.ram_end << 12,
        102 => m.memory_frames,
        103 => m.managed_frames,
        _ => m.image_first << 12,
    }
}

/// Every thread's stack guard is intact.
pub fn stacks_intact() -> bool {
    irq::off(|| {
        // (under each shard's lock: a stack is read, and the reap takes it out under the same lock)
        let mut all = true;
        tab().for_each_locked(|_, t| {
            // SAFETY: the shard's lock is held (`for_each_locked`): no reap takes the stack meanwhile.
            if let Some(s) = unsafe { t.stack_ref() } {
                all &= guard_intact(s);
            }
        });
        all
    })
}

pub fn fp_off() -> bool {
    crate::arch::lazy_units_are_off()
}

/// The leak tests' oracle: equal before and after when nothing was kept (see `heap::leak_oracle`).
pub fn heap_free() -> usize {
    heap::leak_oracle()
}

pub fn thread_count() -> usize {
    irq::off(|| tab().count())
}

/// Threads that have exited and are still in the table (a detached one not yet reaped by the hart that switched away from it, or a joinable
/// one nobody has joined): each still holds its kernel stack (T227's leak report).
#[cfg(any(not(feature = "release"), feature = "release-suite"))] // (the leak checks of `user_tests` and the boot self-tests)
pub fn exited_unreaped() -> usize {
    irq::off(|| {
        let was = irq::save_and_disable();
        let pin = klock::kdomain::pin();
        let mut n = 0usize;
        tab().for_each(&pin, |t, _| {
            if sched().state(t) == Some(State::Exited) {
                n = n.saturating_add(1);
            }
        });
        drop(pin);
        irq::restore(was);
        n
    })
}

/// The ids of every thread in the table (a leak test's snapshot, for [`report_threads`]).
pub fn tids() -> Vec<Tid> {
    irq::off(|| sched().tids())
}

/// How many words of a stack [`report_threads`] prints that look like kernel return addresses.
const REPORT_TEXT_WORDS: usize = 24;

/// How many threads [`report_threads`] describes (the rest are counted): the scan runs with the thread table held and interrupts off,
/// so a mass leak must not hold it for long.
const REPORT_THREADS: usize = 32;

/// One thread, as a leak report shows it: its id, name, process, scheduler state, saved return address, whether it is running on a
/// hart or in transit (switched away from, its context not yet saved), and the words on its stack that are addresses in the kernel's
/// text (the callers of where it waits). They are printed as linked (KASLR's slide taken off), so `llvm-addr2line -e <kernel ELF>` or
/// `scripts/resolve_trace.py` names them as they are.
struct ThreadReport {
    tid: Tid,
    name: &'static str,
    user_name: kcore::name::DisplayName,
    pid: Option<u64>,
    state: Option<State>,
    ra: u64,
    on_hart: bool,
    in_transit: bool,
    text: Vec<u64>,
}

/// Print every thread not in `skip` (a leak test's failure report, T278: a thread that survived names itself and where it waits), at
/// most [`REPORT_THREADS`] of them. A thread running on a hart or in transit is named but its stack is not read (its saved context is
/// stale or half written).
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: addresses inside one kernel stack, read a word at a time; counts far below usize::MAX
#[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under (a leak test's report, on the boot thread after init has ended)
pub fn report_threads(skip: &[Tid]) {
    use core::fmt::Write as _;
    let (text_lo, text_hi) = crate::kmem::sections().text;
    let (reports, more): (Vec<ThreadReport>, usize) = irq::off(|| {
        let sc = sched();
        // (a hart sets its `running` word as it dispatches; a thread dispatched since the look below is read stale, as the report says of every thread it names)
        let running: Vec<Tid> = (0..crate::smp::started())
            .map(|h| crate::percpu::hart(h).running.load(Ordering::Acquire))
            .collect();
        let mut out = Vec::new();
        let mut more = 0usize;
        // (every shard under its lock: the stacks it reads are the ones a reap takes out under the same lock)
        tab().for_each_locked(|tid, t| {
            if skip.contains(&tid) {
                return;
            }
            if out.len() >= REPORT_THREADS {
                more += 1;
                return;
            }
            let on_hart = running.contains(&tid);
            let in_transit = sc.is_in_transit(tid);
            // SAFETY: the context of a thread that is not running or in transit is not being written (the switch writes it for the thread it leaves, before it is available);
            // one that is, is read as the report says: stale or half written.
            let (ra, sp) = unsafe { (*t.ctx.get()).saved() };
            let mut text = Vec::new();
            // SAFETY: the shard's lock is held (`for_each_locked`): no reap takes the stack meanwhile.
            if let (false, false, Some(stack)) = (on_hart, in_transit, unsafe { t.stack_ref() }) {
                let (bottom, top) = (stack.bottom() as u64, stack.top() as u64);
                let mut a = sp & !7;
                if a < bottom {
                    a = bottom;
                }
                while a < top && text.len() < REPORT_TEXT_WORDS {
                    // SAFETY: `a` is word-aligned and inside `[bottom, top)` of a kernel-stack slot, whose pages are mapped read-write while its
                    // `KStack` exists (a slot is unmapped only from the free list, by a trim, `kstack.rs`), and the stack is the thread record's,
                    // held under the shard's lock this walk holds, so the read is valid whatever the thread does. If the
                    // thread was dispatched since the checks above, a concurrent write only makes the word stale, which the report prints as it
                    // is; the aliasing caveat of reading a live stack is the one `kstack.rs` records under T242.
                    let w = unsafe { core::ptr::read_volatile(a as *const u64) };
                    if (text_lo..text_hi).contains(&w) {
                        text.push(w);
                    }
                    a += 8;
                }
            }
            out.push(ThreadReport {
                tid,
                name: t.name,
                user_name: kcore::name::DisplayName::from_words(core::array::from_fn(|i| {
                    t.user_name.get(i).map_or(0, |w| w.load(Ordering::Relaxed))
                })),
                pid: Some(t.user_pid.load(Ordering::Relaxed)).filter(|&p| p != 0),
                state: sc.state(tid),
                ra,
                on_hart,
                in_transit,
                text,
            });
        });
        (out, more)
    });
    let slide = crate::arch::slide();
    let mut con = crate::console::Console;
    for r in reports {
        // (one line, one print: the console lock is per print, and another hart's output must not land inside it)
        let mut line = alloc::format!(
            "leak: thread {} {:?} named {:?} pid {:?} state {:?} on a hart {} in transit {} ra {:#x} [stack",
            r.tid,
            r.name,
            r.user_name,
            r.pid,
            r.state,
            r.on_hart,
            r.in_transit,
            r.ra.wrapping_sub(slide)
        );
        for w in r.text {
            let _ = write!(line, " {:#x}", w.wrapping_sub(slide));
        }
        let _ = writeln!(con, "{line}]");
    }
    if more > 0 {
        let _ = writeln!(con, "leak: and {more} more threads");
    }
}

/// How many threads the scheduler core tracks (must equal `thread_count`).
pub fn sched_thread_count() -> usize {
    irq::off(|| sched().thread_count())
}

/// Test hook: damage (or repair) a thread's stack guard, to show the overflow
/// detector sees it.
#[allow(clippy::indexing_slicing)] // INVARIANT: a test hook: the thread's stack has at least one word
pub fn debug_set_guard(tid: Tid, intact: bool) {
    irq::off(|| {
        // (under the shard's lock, as the walks that read the stack: the reap takes it out under the same lock)
        tab().for_each_locked(|t, rec| {
            if t == tid {
                // SAFETY: the shard's lock is held (`for_each_locked`): no reap takes the stack meanwhile.
                if let Some(stack) = unsafe { rec.stack_ref() } {
                    // SAFETY: a test hook writes the first guard word of a live stack (mapped read-write while its `KStack` exists); the volatile write is for the
                    // reader that checks it with volatile reads.
                    unsafe {
                        core::ptr::write_volatile(
                            stack.bottom() as *mut u64,
                            if intact { CANARY } else { 0 },
                        )
                    };
                }
            }
        });
    });
}

/// The scheduling class in use.
pub fn class_name() -> &'static str {
    // (the names the tests and the boot banner know; the classes' own names are `fixed-prio` and `round-robin`)
    if cfg!(feature = "sched-round-robin") {
        "round-robin"
    } else {
        "fixed-priority"
    }
}

/// The top of the calling thread's kernel stack (where a trap from user mode starts).
#[allow(clippy::expect_used)] // INVARIANT: the running thread is in the kernel's table, with a stack unless it is the boot thread
pub fn current_stack_top() -> u64 {
    irq::off(|| {
        let t = running_rec();
        debug_assert!(t.stack_top != 0, "a user thread has its own kernel stack");
        (t.stack_top & !15) as u64
    })
}

/// Where the registers of a user thread's last trap from user mode are: the frame at the top of its kernel stack (EX1). `None` for a thread
/// that has no kernel stack of its own. The frame is meaningful while the thread is in the kernel after a trap from user mode (blocked in a
/// call, or parked at the return to user mode); the caller reads it only in a hold of the thread's own lock that shows the thread stopped (OLF2).
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: a kernel stack is far larger than the 288-byte frame
pub fn user_frame_ptr(tid: Tid) -> Option<*mut crate::trap::TrapFrame> {
    // (the stack's top is fixed when the record is made: an epoch read, no lock)
    let top = with_rec(tid, |t| t.stack_top)?;
    if top == 0 {
        return None;
    }
    Some(((top & !15) as u64 - crate::trap::FRAME_BYTES) as *mut crate::trap::TrapFrame)
}

/// The deepest any kernel stack has been, in bytes (a measurement for slice T: stacks start zeroed, so
/// the lowest non-zero word past the guard is the deepest write; a stack that held zeros there reads as
/// shallower, so this is a lower bound, close in practice).
static STACK_HIGH_WATER: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

/// The kernel stack budget (KT13): a stack is 16 KiB, and no thread may go deeper than half of it, in the debug build and the optimised one
/// alike, so the unmeasured worst case (an interrupt on top of the deepest call chain, a longer path than the suite takes) has as much room
/// again. Checked at every thread's exit in every boot (`kernel_stack_budget`); `scripts/stack_depth.py` bounds the paths no boot takes.
pub const STACK_BUDGET: usize = 8 * 1024;

/// The first thread seen over the budget: its stack use, or 0 while none is (the thread's id is in `OVER_BUDGET_TID`; atomics only, so the
/// check at a thread's exit is lock-free).
static OVER_BUDGET: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
/// That thread's id (a u64 since AB3; written with the name, before `OVER_BUDGET`).
static OVER_BUDGET_TID: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
/// The first 16 bytes of that thread's name, as two words (written before `OVER_BUDGET`, read after it).
static OVER_BUDGET_NAME: [core::sync::atomic::AtomicU64; 2] = [
    core::sync::atomic::AtomicU64::new(0),
    core::sync::atomic::AtomicU64::new(0),
];

/// What a stack has used: the bytes from the top down to the lowest word that is not zero (stacks start zeroed).
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: first < the stack's words (it is the index of a changed word)
fn stack_used(stack: &[u64]) -> usize {
    (GUARD_WORDS..stack.len())
        .find(|&i| word(stack, i) != 0)
        .map_or(0, |first| STACK_BYTES - first * 8)
}

/// Does `used` bytes of stack break the budget?
pub fn over_budget(used: usize) -> bool {
    used > STACK_BUDGET
}

/// The use of the calling thread's own stack so far (a test of the budget check reads it).
pub fn current_stack_use() -> usize {
    irq::off(|| {
        let t = running_rec();
        // SAFETY: the running thread's own record: it cannot be reaped while it runs.
        unsafe { t.stack_ref() }.map_or(0, |s| stack_used(s))
    })
}

/// Exempt the calling thread from the budget check when it ends (the test that recurses on purpose).
pub fn exempt_from_stack_budget() {
    EXEMPT.store(
        current().saturating_add(1),
        core::sync::atomic::Ordering::SeqCst,
    );
}
static EXEMPT: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

#[allow(clippy::arithmetic_side_effects)]
// INVARIANT: i is below 16 (take(16)), so i % 8 * 8 is below 64 and the shift cannot overflow; the byte is shifted into its own lane
#[inline(never)]
fn note_stack_use(tid: Tid, name: &'static str, stack: Option<&[u64]>) {
    if let Some(stack) = stack {
        let used = stack_used(stack);
        if EXEMPT.load(core::sync::atomic::Ordering::SeqCst) == tid.saturating_add(1) {
            return; // (the deliberate deep stack of the budget test: neither the high water nor the check counts it)
        }
        STACK_HIGH_WATER.fetch_max(used, core::sync::atomic::Ordering::Relaxed);
        if over_budget(used) {
            let mut words = [0u64; 2];
            for (i, b) in name.bytes().take(16).enumerate() {
                if let Some(w) = words.get_mut(i / 8) {
                    *w |= u64::from(b) << ((i % 8) * 8);
                }
            }
            for (slot, w) in OVER_BUDGET_NAME.iter().zip(words) {
                slot.store(w, core::sync::atomic::Ordering::SeqCst);
            }
            if OVER_BUDGET.load(core::sync::atomic::Ordering::SeqCst) == 0 {
                OVER_BUDGET_TID.store(tid, core::sync::atomic::Ordering::SeqCst);
                // (a later offender does not overwrite the first's id)
            }
            let _ = OVER_BUDGET.compare_exchange(
                0,
                used as u64,
                core::sync::atomic::Ordering::SeqCst,
                core::sync::atomic::Ordering::SeqCst,
            );
        }
    }
}

/// The deepest kernel stack use seen so far among threads that have ended (the exempt thread of the budget test left out).
pub fn stack_high_water() -> usize {
    STACK_HIGH_WATER.load(core::sync::atomic::Ordering::Relaxed)
}

/// The first thread that ended over the budget: the start of its name, its id and its use; `None` while every ended thread was
/// inside it.
pub fn stack_budget_violation() -> Option<(alloc::string::String, Tid, usize)> {
    let v = OVER_BUDGET.load(core::sync::atomic::Ordering::SeqCst);
    if v == 0 {
        return None;
    }
    let bytes: Vec<u8> = OVER_BUDGET_NAME
        .iter()
        .flat_map(|w| w.load(core::sync::atomic::Ordering::SeqCst).to_le_bytes())
        .take_while(|&b| b != 0)
        .collect();
    Some((
        alloc::string::String::from_utf8_lossy(&bytes).into_owned(),
        OVER_BUDGET_TID.load(core::sync::atomic::Ordering::SeqCst),
        v as usize,
    ))
}

/// The scheduler's view of a thread (diagnostics for the SMP tests).
pub fn debug_state(tid: Tid) -> alloc::string::String {
    irq::off(|| {
        let sc = sched();
        alloc::format!(
            "{:?} prio {:?} aff {:?} cur {:?} pending {:?}",
            sc.state(tid),
            sc.priority(tid),
            sc.affinity(tid),
            (0..sc.harts())
                .map(|h| Some(sc.current_on(h)))
                .collect::<Vec<_>>(),
            (0..sc.harts())
                .map(|h| sc.resched_pending(h))
                .collect::<Vec<_>>()
        )
    })
}

/// Scheduler statistics for the benchmarks: 10 pulls, 11 calls that make a hart's designation right, 12 marks.
fn sched_stat(which: u64) -> u64 {
    let sc = sched();
    match which {
        10 => sc.pulls(),
        11 => sc.settles(),
        _ => sc.marks(),
    }
}
