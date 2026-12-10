//! Deferred work (ODV1, the obj0-registry epic): work that one call or interrupt begins and nobody has to wait for, run on a kernel thread of its own.
//!
//! Three machine-wide kinds, one thread each: [`DEVICE`] (the destructions of device domains, the revokes and moves of vectors, the charges of freed
//! vectors: `iommu::device_unit`), [`MEMORY`] (the dying VMOs' pages and the pagers' notices: OMM4) and [`TEARDOWN`] (a process's teardown after its last
//! thread: OLF3). The threads run at [`DEFERRED_PRIO`], the collector's.
//!
//! * **An item** (`klock::workq::Item`) is part of what it is about (a static, or a record's own field) and is queued by a lock-free push: once at a time (a
//!   second queue of an item already queued does nothing), so the queue allocates nothing and a queue is legal in **any** context, with any lock held. The worker
//!   takes the whole queue, runs the items in the order they were queued, and puts an item that answers `More` back.
//! * **A kick without loss.** A queue wakes the worker at once when no lock is held; when one is (the wake takes the scheduler's locks, which come after
//!   every lock a queue can be made under), the kind's bit is set in this hart's `kicks` word, and [`kick_owed`] makes the wake at the next point where no lock
//!   is held: the end of the outermost object-lock section (`bkl::unlock`), the end of an external interrupt's handling (`trap.rs`) and the worker's own windows.
//!   The worker looks at its queue **after** it prepares to sleep (`thread::wait_prepared`), so a wake that arrives between the look and the sleep is not lost.
//! * **A wait for the worker's completions** ([`Worker::wait_completion`]): the caller reads [`Worker::completions`] **before** it looks at what it waits for,
//!   puts a node on the worker's list, and sleeps (prepare-first) until the count has moved or the node is woken. The caller lends the worker its priority
//!   (the lift: `kcore::deferred::Lift`) for as long as it waits. A kind is **helpable** when a waiter may run a unit itself (memory, OMM4); the device kind is not.
//!
//! Checked by the models of `klock/tests/workq.rs` and `kcore/tests/deferred_model.rs` (loom, shuttle, Miri; negative controls), the kernel test
//! `census_device_worker_has_its_own_path` and the suite's `device_teardown_is_off_other_calls` and `iodomain_destroy_terminates`.

use crate::thread::{self, Registered};
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use kcore::deferred::{Lift, Unit, KIND_DEVICE, KIND_MEMORY, KIND_TEARDOWN};
use kcore::kwindow::BootKthread;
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
    /// The thread is running a batch (set before it takes the queue, down after it has run it).
    busy: AtomicBool,
    /// Batches the worker has ended and ends of destructions on a call's own path: a counter that only grows, the completion a waiter sleeps for.
    completions: AtomicU64,
}

/// The device worker: `iommu::device_unit`.
pub static DEVICE: Worker = Worker::new("device_worker", KIND_DEVICE);
/// The memory worker (OMM4): no unit is queued to it yet.
pub static MEMORY: Worker = Worker::new("memory_worker", KIND_MEMORY);
/// The teardown worker (OLF3): no unit is queued to it yet.
pub static TEARDOWN: Worker = Worker::new("teardown_worker", KIND_TEARDOWN);

static WORKERS: [&Worker; 3] = [&DEVICE, &MEMORY, &TEARDOWN];

/// The device worker's one item (a static: it is queued by anything that leaves device work, and runs [`crate::iommu::device_unit`]).
static DEVICE_UNIT: Item = Item::new(run_device_unit);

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

/// Leave work for the device worker (a destruction begun, a vector revoked, moved or retired, a refused grant): queue its item and wake the thread, or owe the
/// wake (see the module's text). Legal in any context: no lock, no allocation.
pub fn queue_device_unit() {
    DEVICE.queue(&DEVICE_UNIT);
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
            busy: AtomicBool::new(false),
            completions: AtomicU64::new(0),
        }
    }

    /// Queue `item` (once at a time) and kick the thread.
    pub fn queue(&'static self, item: &'static Item) {
        if self.q.queue_static(item) {
            self.queued.fetch_add(1, Ordering::Relaxed);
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
        if self.waiters.is_empty() {
            return;
        }
        let was = crate::irq::save_and_disable();
        self.waiters.finish(|tid| thread::wake_many_quiet(&[tid]));
        crate::irq::restore(was);
    }

    /// Set the worker's priority to the larger of its own and the lift's (the waiters': `Lift::apply` sets, then looks at the word again).
    fn apply_lift(&self) {
        let tid = self.tid.load(Ordering::Acquire);
        if tid != 0 {
            self.lift
                .apply(DEFERRED_PRIO, |p| thread::set_priority(tid, p));
        }
    }

    /// Sleep until the worker's completions differ from `seen` (read by the caller before it looked at what it waits for), lending the worker the caller's
    /// priority. Called with no lock held. A completion that happened already ends the wait at once.
    pub fn wait_completion(&'static self, seen: u64) {
        self.wait_completion_until(seen, u64::MAX);
    }

    /// [`Worker::wait_completion`], but no later than `deadline` (`thread::now_ns` time).
    pub fn wait_completion_until(&'static self, seen: u64, deadline: u64) {
        self.waits.fetch_add(1, Ordering::Relaxed);
        let me = thread::current();
        let prio = thread::effective_priority_of(me).unwrap_or(DEFERRED_PRIO);
        self.lift.raise(prio);
        self.apply_lift();
        let node = CompletionNode::new(me);
        // SAFETY: the node stays on this stack frame until `woken()` reads true: the loop at the end of this function does not return before.
        unsafe { self.waiters.push(&node) };
        // (the item may be queued with its wake owed to a hart that has not made it yet: wake the worker ourselves, no lock is held here)
        if !self.q.is_empty() {
            crate::irq::off(|| self.wake());
        }
        // (prepare first, then the look: a completion, or a finisher that took the node, after the look finds the thread prepared)
        let _ = thread::wait_prepared(
            || node.woken() || self.completions() != seen,
            || Registered::Yes,
            deadline,
        );
        if !node.woken() {
            // (leaving early: take the list ourselves, which ends our node, then wait for a finisher that took it first to be done with it)
            self.finish_waiters();
        }
        while !node.woken() {
            core::hint::spin_loop();
        }
        self.lift.lower();
        self.apply_lift();
    }

    /// 1 while the queue is not empty or an item is running (`debug_stat` 363).
    pub fn pending(&self) -> bool {
        self.busy.load(Ordering::SeqCst) || !self.q.is_empty()
    }
}

/// No lock is held here (the big lock, and every lock of the hart's held set): a wake may be made. Interrupts must be off.
fn lock_free_here() -> bool {
    !crate::bkl::holds() && crate::percpu::this().held.with(|h| h.is_empty())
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

/// The worker thread: sleep until its queue has something, run the batch (a window between the items), tell the callers that wait.
fn worker_main(i: usize) {
    let Some(&w) = WORKERS.get(i) else { return };
    loop {
        // (prepare first, then look at the queue: a queue made after the look finds the thread prepared)
        thread::wait_prepared(|| !w.q.is_empty(), || Registered::Yes, u64::MAX);
        w.busy.store(true, Ordering::SeqCst);
        let mut batch = w.q.take_all();
        while batch.run_next().is_some() {
            w.ran.fetch_add(1, Ordering::Relaxed);
            kick_owed();
            // (a preemption point between two items)
            crate::irq::window();
        }
        w.busy.store(false, Ordering::SeqCst);
        // (a completion only when the batch did something: a worker that finds nothing to do makes none, so a waiter for a destruction another thread is finishing sleeps on)
        if !core::ptr::eq(w, &DEVICE) || PROGRESS.swap(false, Ordering::SeqCst) {
            w.note_completion();
        }
    }
}

/// Make the three worker threads (boot, once the scheduler runs and before the first user thread: they live as long as the kernel, so they are part of the
/// threads' baseline the end-of-suite check compares with). Does nothing the second time.
pub fn start() {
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
        // (work queued before the thread existed: its first look at the queue finds it)
    }
}

/// `debug_stat` 360 to 363 (the device worker): items newly queued, items run, completion waits made by `iodomain_create`, and 1 while the queue is not
/// empty or an item is running. `None` for any other selector.
pub fn stat(which: u64) -> Option<u64> {
    Some(match which {
        360 => DEVICE.queued.load(Ordering::Relaxed),
        361 => DEVICE.ran.load(Ordering::Relaxed),
        362 => DEVICE.waits.load(Ordering::Relaxed),
        363 => u64::from(DEVICE.pending() || crate::iommu::device_outstanding()),
        _ => return None,
    })
}
