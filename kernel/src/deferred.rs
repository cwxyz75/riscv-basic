//! Deferred work (ODV1, the obj0-registry epic): work that one call or interrupt begins and nobody has to wait for, run on a kernel thread of its own.
//!
//! Three machine-wide kinds, one thread each: [`DEVICE`] (the destructions of device domains, the revokes and moves of vectors, the charges of freed
//! vectors: `iommu::device_unit`), [`MEMORY`] (the dying VMOs' pages and the pagers' notices: OMM4) and [`TEARDOWN`] (the teardown of a process none of whose
//! threads will run one, a process that never started: OLF3). The threads run at [`DEFERRED_PRIO`], the collector's.
//!
//! * **An item** (`klock::workq::Item`) is part of what it is about (a static, or a record's own field) and is queued by a lock-free push: once at a time (a
//!   second queue of an item already queued does nothing), so the queue allocates nothing and a queue is legal in **any** context, with any lock held. The worker
//!   takes the whole queue, runs the items in the order they were queued, and puts an item that answers `More` back.
//! * **A kick without loss.** A queue wakes the worker at once when no lock is held; when one is (the wake takes the scheduler's locks, which come after
//!   every lock a queue can be made under), the kind's bit is set in this hart's `kicks` word, and [`kick_owed`] makes the wake at the next point where no lock
//!   is held: the end of an external interrupt's handling (`trap.rs`) and the worker's own windows.
//!   The worker looks at its queue **after** it prepares to sleep (`thread::wait_prepared`), so a wake that arrives between the look and the sleep is not lost.
//! * **A wait for the worker's completions** ([`Worker::wait_completion`]): the caller reads [`Worker::completions`] **before** it looks at what it waits for,
//!   puts a node on the worker's list, and sleeps (prepare-first) until the count has moved or the node is woken. The caller lends the worker its priority
//!   (the lift: `kcore::deferred::Lift`) for as long as it waits. A kind is **helpable** when a waiter may run a unit itself (memory, OMM4); the device kind is not.
//!
//! Checked by the models of `klock/tests/workq.rs` and `kcore/tests/deferred_model.rs` (loom, shuttle, Miri; negative controls), the kernel test
//! `census_device_worker_has_its_own_path` and the suite's `device_teardown_is_off_other_calls` and `iodomain_destroy_terminates`.

use crate::thread::{self, Registered};
use alloc::boxed::Box;
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU64, Ordering};
use kcore::deferred::{Lift, Unit, KIND_DEVICE, KIND_MEMORY, KIND_TEARDOWN};
use kcore::fbox::FBox;
use kcore::ipc::DeferredClose;
use kcore::job::JobId;
use kcore::kwindow::BootKthread;
use kcore::observe::Section;
use kcore::sched::Prio;
use klock::workq::{CompletionNode, Item, Queue, Waiters};

/// The priority of the worker threads: the collector's, below a default user thread. A caller that waits for one lends its own (the lift).
pub const DEFERRED_PRIO: Prio = crate::user::collector::COLLECTOR_PRIO;

/// One kind of deferred work: its queue, its thread, the callers waiting for its completions and its counters.
pub struct Worker {
    name: &'static str,
    kind: u8,
    q: Queue,
    waiters: Waiters,
    lift: Lift,
    tid: AtomicU64,
    /// Items newly queued (`debug_stat` 360), items run (361), waits made on the completion list (362).
    queued: AtomicU64,
    ran: AtomicU64,
    waits: AtomicU64,
    /// When the queue last went from empty to not empty, in `thread::now_ns` time (0: nothing waits unserved); read by the timer tick for the starvation bound.
    since: AtomicU64,
    /// The worker is lifted to `BOOST_PRIO` by the starvation bound (one raise of the lift, lowered when it has run a batch).
    boosted: AtomicBool,
    /// The thread is running a batch (set before it takes the queue, down after it has run it).
    busy: AtomicBool,
    /// Batches the worker has ended and ends of destructions on a call's own path: a counter that only grows, the completion a waiter sleeps for.
    completions: AtomicU64,
    /// Vector moves that have ended, on any thread ([`Worker::wait_move_until`]; the device worker's alone), and the callers waiting for one:
    /// apart from `completions`, whose waiters count each as progress of a destruction or a give-back.
    moves: AtomicU64,
    move_waiters: Waiters,
}

/// Take a list of waiting callers and wake each (interrupts off, for the node's rule).
fn finish(waiters: &Waiters) {
    if waiters.is_empty() {
        return;
    }
    let was = crate::irq::save_and_disable();
    waiters.finish(|tid| thread::wake_many_quiet(&[tid]));
    crate::irq::restore(was);
}

/// The device worker: `iommu::device_unit`.
pub static DEVICE: Worker = Worker::new("device_worker", KIND_DEVICE);
/// The memory worker: the drain of the dying VMOs and the pagers' dirty notices (OMM4, `DRAIN_WORK` and `NOTICE_WORK`).
/// Helpable: a call refused for room while a drain is pending runs the drain's units itself (`vmofam::help_drain`).
pub static MEMORY: Worker = Worker::new("memory_worker", KIND_MEMORY);
/// The teardown worker (OLF3): the teardowns that are no thread's own last act (a process killed before it started, a start that lost to a kill),
/// each an item in the process's record ([`queue_teardown`]).
pub static TEARDOWN: Worker = Worker::new("teardown_worker", KIND_TEARDOWN);

static WORKERS: [&Worker; 3] = [&DEVICE, &MEMORY, &TEARDOWN];

/// Some worker has an item queued or running: what it is still to free or credit is owed, not leaked (the boot's leak checks wait for it).
pub fn any_pending() -> bool {
    WORKERS.iter().any(|w| w.pending())
}

/// The device worker's one item (a static: it is queued by anything that leaves device work, and runs [`crate::iommu::device_unit`]).
static DEVICE_UNIT: Item = Item::new(run_device_unit);

/// The memory worker's census entries, for the suite (`debug_stat` 378: items run by the memory worker).
pub fn memory_ran() -> u64 {
    MEMORY.ran.load(Ordering::Relaxed)
}

/// The drain of the dying VMOs (OMM4): queued by a section's end that put a family on the drain list or counted a dead family's place for the scrub
/// (`vmofam::Session::end`), after the family's lock. Its run is up to [`DRAIN_UNITS_PER_RUN`] units of the drain (`vmofam::drain_unit`: each a pop under one
/// short hold of `VMOSTORE` and a step of `RANGE_STEP` pages with interrupts off), a preemption point between two; `More` after them, so it interleaves with
/// the other items, `Done` when nothing is left (a unit that leaves its family with more queues the item again at its section's end).
static DRAIN_WORK: Item = Item::new(run_drain);

/// The units one run of [`DRAIN_WORK`] makes at most.
const DRAIN_UNITS_PER_RUN: u32 = 16;

fn run_drain(_: *const Item) -> Unit {
    for _ in 0..DRAIN_UNITS_PER_RUN {
        match crate::vmofam::drain_unit(false, true) {
            crate::vmofam::DrainUnit::Ran => crate::irq::window(),
            // (the list is empty: units on other harts (helpers) put their families back and queue this again if they have more)
            crate::vmofam::DrainUnit::Busy | crate::vmofam::DrainUnit::Empty => return Unit::Done,
        }
    }
    Unit::More
}

/// Leave the drain to the memory worker (a section's end, after the family's lock). Legal in any context: no lock, no allocation.
pub fn queue_drain() {
    MEMORY.queue(&DRAIN_WORK);
}

/// The pagers' dirty notices (T317, OMM4): queued by a section's end that put a family on the notice list (`vmofam::Session::end`), after the family's lock.
/// Its run writes up to [`NOTICES_PER_RUN`] notices (`user::pagers::send_notice`: the pop under `VMOSTORE`, the family's section, then the pager's `OBJ` and the
/// channel's), each with interrupts off, a preemption point between two. Not helpable: nobody waits for a notice.
static NOTICE_WORK: Item = Item::new(run_notices);

/// The notices one run of [`NOTICE_WORK`] writes at most.
const NOTICES_PER_RUN: u32 = 16;

fn run_notices(_: *const Item) -> Unit {
    for _ in 0..NOTICES_PER_RUN {
        if !crate::user::send_notice() {
            return Unit::Done;
        }
        crate::irq::window();
    }
    Unit::More
}

/// Leave the dirty notices to the memory worker. Legal in any context: no lock, no allocation.
pub fn queue_notices() {
    MEMORY.queue(&NOTICE_WORK);
}

/// `SWAP_STARVED` (AVR6, OD417): a read of a page out on swap found no frame with no write in flight, in a flush that was no waiter's thread (a swap pager's answer, the
/// pager's read of its channel). Its run is one swap-out pass and then the flush of every area marked starved (`user::pagers::starved_unit`): a write the pass queued is
/// answered by the swap pager, whose answer flushes the areas; with none to queue, the reads that find no frame are ended NO_MEMORY. Once at a time like every item
/// (a second queue while it is queued does nothing: its run looks at every mark). **Lifted** (CONCURRENCY rule 3: one known thread does the work, so it inherits the
/// priority of whom it works for): a queue raises the memory worker's lift to the best starved waiter's priority, and the run lowers every raise it was queued
/// for when it is over. Not helpable: nobody waits on its completion.
static STARVED_WORK: Item = Item::new(run_starved);

/// The raises of the memory worker's lift made by queues of [`STARVED_WORK`] that its run has not lowered yet.
static STARVED_LIFTS: AtomicU64 = AtomicU64::new(0);

fn run_starved(_: *const Item) -> Unit {
    // (every raise counted before this run took the count is lowered after it; a raise made after the swap is for the queue that follows the run, which pushed the item
    // again since `begin_run` put it back to idle before this ran)
    let lifts = STARVED_LIFTS.swap(0, Ordering::SeqCst);
    crate::user::pagers::starved_unit();
    for _ in 0..lifts {
        MEMORY.lift.lower();
    }
    if lifts != 0 {
        MEMORY.apply_lift();
    }
    Unit::Done
}

/// Queue `SWAP_STARVED`, lifting the memory worker to priority `prio` (the best of the starved waiters') until the unit has run. Legal in any context with no lock
/// held by the caller that wants the lift applied at once (the flush's callers hold none); allocates nothing.
pub fn queue_starved(prio: u8) {
    MEMORY.lift.raise(prio);
    STARVED_LIFTS.fetch_add(1, Ordering::SeqCst);
    MEMORY.apply_lift();
    MEMORY.queue(&STARVED_WORK);
}

const _: () = assert!(
    kcore::job::charged_bytes(core::mem::size_of::<PagerCloseNode>() as u64)
        + kcore::job::charged_bytes(core::mem::size_of::<kcore::ipc::PagerClose>() as u64)
        <= kcore::ipc::PAGER_CLOSE_BYTES
);

/// A pager's queued close of its channel's kernel end (HR1): made with the pager, queued on the memory worker when the close's context cannot be had, and
/// freed by its own run. Once queued it waits for nothing but the worker's turn: the close takes the kernel table's `HT` and the end's object, and the
/// destructions it begins are paid on the section below.
pub struct PagerCloseNode {
    item: Item,
    end: abi::Handle,
    job: JobId,
    paid: bool,
}

impl PagerCloseNode {
    /// `None`: no memory.
    pub fn try_new() -> Option<Box<dyn DeferredClose>> {
        let node = FBox::try_new(PagerCloseNode {
            item: Item::new(run_pager_close),
            end: abi::Handle(0),
            job: JobId::ROOT,
            paid: false,
        })
        .ok()?;
        // SAFETY: a `Box<[T; 1]>` and a `Box<T>` have the same allocation (size and alignment of `T`), so the pointer is the one a `Box<T>` frees.
        let node =
            unsafe { Box::from_raw(Box::into_raw(node.into_box()).cast::<PagerCloseNode>()) };
        Some(node)
    }
}

impl DeferredClose for PagerCloseNode {
    fn queue(mut self: Box<Self>, end: abi::Handle, job: JobId, paid: bool) {
        (self.end, self.job, self.paid) = (end, job, paid);
        let node = Box::into_raw(self);
        // SAFETY: the node is alive and in place until the run of its item takes the box back; nothing else has the pointer.
        unsafe {
            (*node).item.set_arg(node as usize);
            MEMORY.queue_record(&(*node).item);
        }
    }
}

/// The section a queued pager close runs on (HR1), made and fitted at boot: **the memory worker's alone**, and one item at a time uses it (the worker runs
/// its items one after another), so it is there however many closes are queued. Null while an item has it.
static CLOSE_SECTION: AtomicPtr<[Section; 1]> = AtomicPtr::new(core::ptr::null_mut());

fn put_close_section(sec: FBox<Section>) {
    CLOSE_SECTION.store(Box::into_raw(sec.into_box()), Ordering::Release);
}

#[allow(clippy::panic)] // INVARIANT: one thread runs the items, one at a time, and each puts the section back
fn run_pager_close(item: *const Item) -> Unit {
    // (a `fault-alloc` kernel's test holds the close back, to look at a queued one)
    #[cfg(feature = "fault-alloc")]
    while crate::heap::faultalloc::closes_held() {
        thread::sleep_ns(1_000_000);
    }
    // SAFETY: `run` is given the queued item, alive until this run; its word is the node's own address, set by `queue`, which gave up the box.
    let node = unsafe { Box::from_raw((*item).arg() as *mut PagerCloseNode) };
    let sec = CLOSE_SECTION.swap(core::ptr::null_mut(), Ordering::Acquire);
    if sec.is_null() {
        panic!("the memory worker's close section is not there");
    }
    // SAFETY: a non-null value is the box `put_close_section` gave up, taken back once by the swap.
    let sec = FBox::from_box(unsafe { Box::from_raw(sec) });
    let mut sec = crate::user::pagers::close_queued(node.end, node.job, node.paid, sec);
    debug_assert!(
        sec.answer().has_bufs() && !sec.answer().has_wakes(),
        "the close section is empty and fitted"
    );
    put_close_section(sec);
    Unit::Done
}

/// The unit made progress since the worker last ended a batch (a batch that did nothing is no completion: a waiter woken by it would only queue the unit again).
static PROGRESS: AtomicBool = AtomicBool::new(false);

fn run_device_unit(_: *const Item) -> Unit {
    let (progress, more) = crate::iommu::device_unit();
    if progress {
        PROGRESS.store(true, Ordering::SeqCst);
    }
    if more {
        Unit::More
    } else {
        Unit::Done
    }
}

/// What a process's teardown item runs on the teardown worker: the teardown of the process whose id is its word.
fn run_teardown(pid: usize) -> Unit {
    let _ = crate::user::teardown(pid as u64);
    Unit::Done
}

/// Leave the teardown of the process `p` (id `pid`) to the teardown worker. Only the one side that owes it calls this (`kcore::procstate::Life`: the
/// kill of a process never started, or the start that lost to a kill), once. No allocation; legal in any context.
pub fn queue_teardown(pid: u64, p: &ksys::Process) {
    p.teardown_work.set_arg(pid as usize);
    // SAFETY: the item is a field of the process's record, which leaves the table only in the teardown this item runs (nothing else tears down a
    // process no thread of which ever ran), so it is alive and in place until the run has started.
    unsafe { TEARDOWN.queue_record(&p.teardown_work) };
}

/// Leave work for the device worker (a destruction begun, a vector revoked, moved or retired, a refused grant): queue its item and wake the thread, or owe the
/// wake (see the module's text). Legal in any context: no lock, no allocation.
pub fn queue_device_unit() {
    DEVICE.queue(&DEVICE_UNIT);
}

/// For the kernel test of the kick points: queue the device unit as a producer holding a lock does (the item pushed, the wake only **owed** to this hart), so the
/// test can see which of the points where no lock is held makes it.
pub fn queue_device_unit_owed() {
    let was = crate::irq::save_and_disable();
    if DEVICE.q.queue_static(&DEVICE_UNIT) {
        DEVICE.queued.fetch_add(1, Ordering::Relaxed);
        crate::percpu::this().kicks.owe(DEVICE.kind);
    }
    crate::irq::restore(was);
}

impl Worker {
    const fn new(name: &'static str, kind: u8) -> Worker {
        Worker {
            name,
            kind,
            q: Queue::new(),
            waiters: Waiters::new(),
            lift: Lift::new(),
            tid: AtomicU64::new(0),
            queued: AtomicU64::new(0),
            ran: AtomicU64::new(0),
            waits: AtomicU64::new(0),
            since: AtomicU64::new(0),
            boosted: AtomicBool::new(false),
            busy: AtomicBool::new(false),
            completions: AtomicU64::new(0),
            moves: AtomicU64::new(0),
            move_waiters: Waiters::new(),
        }
    }

    /// Queue `item` (once at a time) and kick the thread.
    pub fn queue(&'static self, item: &'static Item) {
        // SAFETY: a static item lives for ever.
        unsafe { self.queue_record(item) }
    }

    /// [`Worker::queue`] of an item that is a record's own field (a process's teardown, OLF3).
    ///
    /// # Safety
    /// As [`Queue::queue`]: the item stays alive and in place until its `run` has started.
    pub unsafe fn queue_record(&'static self, item: &Item) {
        // SAFETY: the caller's contract is `queue`'s.
        if unsafe { self.q.queue(item) } {
            self.queued.fetch_add(1, Ordering::Relaxed);
            let _ = self.since.compare_exchange(
                0,
                thread::now_ns().max(1),
                Ordering::AcqRel,
                Ordering::Relaxed,
            );
            self.kick();
        }
    }

    /// Wake the thread, or owe the wake when a lock is held here.
    fn kick(&self) {
        let was = crate::irq::save_and_disable();
        if lock_free_here() {
            self.wake();
        } else {
            crate::percpu::this().kicks.owe(self.kind);
        }
        crate::irq::restore(was);
    }

    /// Wake the thread (interrupts off, no lock held).
    fn wake(&self) {
        let tid = self.tid.load(Ordering::Acquire);
        if tid != 0 {
            thread::wake_many_quiet(&[tid]);
        }
        // (the wake re-programs this hart's timer through `note_resched`, which now includes `starve_deadline`: the tick that looks at the bound)
    }

    /// How many completions the worker has made: a caller that waits for one reads this **before** it looks at what it waits for.
    pub fn completions(&self) -> u64 {
        self.completions.load(Ordering::SeqCst)
    }

    /// A completion: something the callers wait for ended (a batch, or a destruction a call finished itself). Wakes the callers on the list.
    pub fn note_completion(&self) {
        self.completions.fetch_add(1, Ordering::SeqCst);
        self.finish_waiters();
    }

    /// Take the completion list and wake each caller on it (interrupts off, for the node's rule: the caller may leave once its node says woken).
    fn finish_waiters(&self) {
        finish(&self.waiters);
    }

    /// How many vector moves have ended: a caller that waits for one reads this **before** it looks at the route.
    pub fn move_ends(&self) -> u64 {
        self.moves.load(Ordering::SeqCst)
    }

    /// A vector's move ended: wake the callers waiting for one.
    pub fn note_move_end(&self) {
        self.moves.fetch_add(1, Ordering::SeqCst);
        finish(&self.move_waiters);
    }

    /// Set the worker's priority to the larger of its own and the lift's (the waiters': `Lift::apply` sets, then looks at the word again).
    fn apply_lift(&self) {
        let tid = self.tid.load(Ordering::Acquire);
        if tid == 0 {
            return;
        }
        // (the waiters' lift and the starvation bound's boost, which is a flag and not a raiser of the lift: the priority is the larger of the two, set until the lift's word and
        // the flag are both what they were when it was set, so neither a late raise nor a late lowering is lost or left behind)
        loop {
            let (w, boosted) = (self.lift.word(), self.boosted.load(Ordering::SeqCst));
            let mut p = Lift::target(w, DEFERRED_PRIO);
            if boosted {
                p = p.max(crate::user::collector::BOOST_PRIO);
            }
            thread::set_priority(tid, p);
            kcore::sync::fence(Ordering::SeqCst);
            if self.lift.word() == w && self.boosted.load(Ordering::SeqCst) == boosted {
                return;
            }
        }
    }

    /// Sleep until the worker's completions differ from `seen` (read by the caller before it looked at what it waits for), lending the worker the caller's
    /// priority, but no later than `deadline` (`thread::now_ns` time; `u64::MAX`: no bound). Called with no lock held. A completion that happened already ends the wait at once.
    pub fn wait_completion_until(&'static self, seen: u64, deadline: u64) {
        self.waits.fetch_add(1, Ordering::Relaxed);
        self.sleep_until(&self.completions, &self.waiters, seen, deadline);
    }

    /// [`Worker::wait_completion_until`] for the end of a vector move ([`Worker::move_ends`]). The worker may be the caller: a placement that finds its route
    /// being moved by a call.
    pub fn wait_move_until(&'static self, seen: u64, deadline: u64) {
        self.sleep_until(&self.moves, &self.move_waiters, seen, deadline);
    }

    fn sleep_until(&'static self, ends: &AtomicU64, waiters: &Waiters, seen: u64, deadline: u64) {
        let me = thread::current();
        // (the worker lends itself nothing: a lift of its own priority would keep a boost it has now for as long as others wait)
        let lends = me != self.tid.load(Ordering::Acquire);
        if lends {
            let prio = thread::effective_priority_of(me).unwrap_or(DEFERRED_PRIO);
            self.lift.raise(prio);
            self.apply_lift();
        }
        let node = CompletionNode::new(me);
        // SAFETY: the node stays on this stack frame until `woken()` reads true: the loop at the end of this function does not return before.
        unsafe { waiters.push(&node) };
        // (the item may be queued with its wake owed to a hart that has not made it yet: wake the worker ourselves, no lock is held here)
        if !self.q.is_empty() {
            crate::irq::off(|| self.wake());
        }
        // (prepare first, then the look: an end, or a finisher that took the node, after the look finds the thread prepared)
        // (a worker's end is the kernel's own or a device's, on a deadline: a call may hold its section through it)
        thread::bounded_sleep(|| {
            let _ = thread::wait_unstopping(
                || node.woken() || ends.load(Ordering::SeqCst) != seen,
                || Registered::Yes,
                deadline,
            );
        });
        if !node.woken() {
            // (leaving early: take the list ourselves, which ends our node, then wait for a finisher that took it first to be done with it)
            finish(waiters);
        }
        while !node.woken() {
            core::hint::spin_loop();
        }
        if lends {
            self.lift.lower();
            self.apply_lift();
        }
    }

    /// 1 while the queue is not empty or an item is running (`debug_stat` 363).
    pub fn pending(&self) -> bool {
        // (the queue first: the worker sets `busy` before it takes the queue, so a look that finds the queue already taken finds `busy` set, or the
        // items it took run)
        !self.q.is_empty() || self.busy.load(Ordering::SeqCst)
    }
}

/// No lock is held here (none of the hart's held set): a wake may be made. Interrupts must be off.
pub(crate) fn lock_free_here() -> bool {
    crate::percpu::this().held.with(|h| h.is_empty())
}

/// Make the wakes this hart owes (a queue made with a lock held): at a point where no lock is held, and a no-op anywhere else. One load when nothing is owed.
pub fn kick_owed() {
    let was = crate::irq::save_and_disable();
    let me = crate::percpu::this();
    if me.kicks.owed() && lock_free_here() {
        let bits = me.kicks.take();
        for w in WORKERS {
            if bits & w.kind != 0 {
                w.wake();
            }
        }
    }
    crate::irq::restore(was);
}

/// Lifts the starvation bound has made (`debug_stat` 364).
static BOOSTS: AtomicU64 = AtomicU64::new(0);

/// How long a queued item may wait for the worker before the timer tick lifts the worker over the ordinary threads (the collector's rule: a busy machine cannot starve
/// a background pass that something waits for, here a destruction's TERMINATED and the charges a dead job still holds).
const STARVE_NS: u64 = 20_000_000;

/// When the next timer tick must look at the workers: the earliest moment a queued item will have waited [`STARVE_NS`] while the worker is not boosted yet.
/// `None` when no worker has an item waiting. The hart's timer is armed for it (`thread::program_timer`), so the bound holds on a machine where every hart runs a
/// thread nothing preempts and nothing else would make a tick.
pub fn starve_deadline() -> Option<u64> {
    // (the collector's bound, `collector::starve_deadline`, is armed by the same word)
    let mut at: Option<u64> = crate::user::collector::starve_deadline();
    if cfg!(feature = "fault-deferred-no-boost") {
        return at; // (that control has no lift of the workers, so no tick to arm for them)
    }
    for w in WORKERS {
        let since = w.since.load(Ordering::Acquire);
        if since != 0
            && !w.boosted.load(Ordering::SeqCst)
            && (!w.q.is_empty() || w.busy.load(Ordering::SeqCst))
        {
            let t = since.saturating_add(STARVE_NS);
            at = Some(at.map_or(t, |a| a.min(t)));
        }
    }
    at
}

/// The timer tick's look (every hart, interrupts off, no lock held): a worker whose queue has waited more than [`STARVE_NS`] unserved is lifted to the top of the
/// ordinary priorities until it has run its batch. One load per worker when nothing waits. (Negative control `fault-deferred-no-boost`: no lift.)
pub fn tick() -> bool {
    let mut lifted = crate::user::collector::tick();
    if cfg!(feature = "fault-deferred-no-boost") {
        return lifted;
    }
    let now = thread::now_ns();
    for w in WORKERS {
        let since = w.since.load(Ordering::Acquire);
        if since != 0
            && now.wrapping_sub(since) >= STARVE_NS
            && (!w.q.is_empty() || w.busy.load(Ordering::SeqCst))
            && !w.boosted.swap(true, Ordering::AcqRel)
        {
            w.apply_lift();
            lifted = true;
            BOOSTS.fetch_add(1, Ordering::Relaxed);
        }
    }
    lifted
}

/// The worker thread: sleep until its queue has something, run the batch (a window between the items), tell the callers that wait.
fn worker_main(i: usize) {
    let Some(&w) = WORKERS.get(i) else { return };
    loop {
        // (prepare first, then look at the queue: a queue made after the look finds the thread prepared)
        thread::wait_prepared(|| !w.q.is_empty(), || Registered::Yes, u64::MAX);
        w.busy.store(true, Ordering::SeqCst);
        // (a batch is an entry of the worker's census path: its takes are counted there anyway, and the entries say how often it ran, OMM4)
        let _ = crate::census::enter_off(crate::census::kthread_path(w.name));
        w.since.store(0, Ordering::Release);
        let mut batch = w.q.take_all();
        while batch.run_next().is_some() {
            w.ran.fetch_add(1, Ordering::Relaxed);
            kick_owed();
            // (KLIM7: an item that freed a swap area's last slot (a dead pager's death, a dying VMO's drain, a teardown) left its place retired for the collector's reap;
            // no call end follows it, so the worker wakes the collector, as `call_end` does for the job slots waiting for the unlink)
            if crate::user::collector::unlinks_pending() {
                crate::user::collector::kick();
            }
            // (a batch left unfinished is waiting too: timed from here, so the bound sees a worker that a thread preempts in the middle of its work)
            if !w.q.is_empty() {
                let _ = w.since.compare_exchange(
                    0,
                    thread::now_ns().max(1),
                    Ordering::AcqRel,
                    Ordering::Relaxed,
                );
            }
            // (a preemption point between two items)
            crate::irq::window();
        }
        w.busy.store(false, Ordering::SeqCst);
        // (a unit that answered `More` is queued again, which sets no time: its wait is timed from here, and the boost, if any, stays until the queue is empty)
        if !w.q.is_empty() {
            let _ = w.since.compare_exchange(
                0,
                thread::now_ns().max(1),
                Ordering::AcqRel,
                Ordering::Relaxed,
            );
        } else {
            // (nothing waits: a time left by a queue that came between the clearing and the take must not age the next one)
            w.since.store(0, Ordering::Release);
            if !w.q.is_empty() {
                let _ = w.since.compare_exchange(
                    0,
                    thread::now_ns().max(1),
                    Ordering::AcqRel,
                    Ordering::Relaxed,
                );
            }
        }
        if w.q.is_empty() && w.boosted.swap(false, Ordering::AcqRel) {
            // (the starvation bound's boost ends with the work it was for)
            w.apply_lift();
        }
        // (a completion only when the batch did something: a worker that finds nothing to do makes none, so a waiter for a destruction another thread is finishing sleeps on)
        if !core::ptr::eq(w, &DEVICE) || PROGRESS.swap(false, Ordering::SeqCst) {
            w.note_completion();
        }
    }
}

/// The section of [`CLOSE_SECTION`], made and fitted (boot, before the memory worker).
#[allow(clippy::panic)] // INVARIANT: boot, with the whole heap free
fn make_close_section() {
    let Ok(mut sec) = FBox::try_new_with(Section::new) else {
        panic!("the memory worker's close section");
    };
    if sec.fit_call().is_err() {
        panic!("the memory worker's close section");
    }
    put_close_section(sec);
}

/// Make the three worker threads (boot, once the scheduler runs and before the first user thread: they live as long as the kernel, so they are part of the
/// threads' baseline the end-of-suite check compares with). Does nothing the second time.
pub fn start() {
    klock::workq::set_teardown_hook(run_teardown);
    if MEMORY.tid.load(Ordering::Acquire) == 0 {
        make_close_section();
    }
    let kinds = [
        BootKthread::DeviceWorker,
        BootKthread::MemoryWorker,
        BootKthread::TeardownWorker,
    ];
    for ((i, w), kind) in WORKERS.iter().enumerate().zip(kinds) {
        if w.tid.load(Ordering::Acquire) != 0 {
            continue;
        }
        let tid = thread::spawn_boot(kind, w.name, DEFERRED_PRIO, worker_main, i);
        w.tid.store(tid, Ordering::Release);
        // (a boost made before the thread existed: applied now)
        w.apply_lift();
        // (work queued before the thread existed: its first look at the queue finds it)
    }
}

/// `debug_stat` 360 to 363 (the device worker), 364 (the starvation lifts) and 365 (a diagnostic word: bit 0 queue not empty, 1 busy, 2 boosted, 3 blocked, 4 outstanding,
/// 5 `since` set, from bit 8 the thread's effective priority): items newly queued, items run, completion waits made by `iodomain_create`, and 1 while the queue is not
/// empty or an item is running. `None` for any other selector.
pub fn stat(which: u64) -> Option<u64> {
    Some(match which {
        360 => DEVICE.queued.load(Ordering::Relaxed),
        361 => DEVICE.ran.load(Ordering::Relaxed),
        362 => DEVICE.waits.load(Ordering::Relaxed),
        363 => u64::from(DEVICE.pending() || crate::iommu::device_outstanding()),
        364 => BOOSTS.load(Ordering::Relaxed),
        365 => {
            let tid = DEVICE.tid.load(Ordering::Acquire);
            u64::from(!DEVICE.q.is_empty())
                | u64::from(DEVICE.busy.load(Ordering::SeqCst)) << 1
                | u64::from(DEVICE.boosted.load(Ordering::SeqCst)) << 2
                | u64::from(thread::is_blocked(tid)) << 3
                | u64::from(crate::iommu::device_outstanding()) << 4
                | u64::from(DEVICE.since.load(Ordering::SeqCst) != 0) << 5
                | thread::effective_priority_of(tid).map_or(0, u64::from) << 8
        }
        _ => return None,
    })
}
