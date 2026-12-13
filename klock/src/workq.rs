//! The queue of deferred work (ODV1; SCHED-SMP-SPEC amendment 2026-12-06 (e), exception 2): **intrusive items on a lock-free stack**, taken whole by the one
//! consumer of a kind, and the **completion list** a caller that must wait for the work sleeps on. The pointers (and so the `unsafe`) are here; the rules
//! they follow are `kcore::deferred`.
//!
//! * An [`Item`] is embedded in what it is about: a static for the device and memory kinds, a field of a process's body for its teardown. **Queuing
//!   allocates nothing and never fails**, and is legal from any context (any lock held, interrupts off, an interrupt handler): a swap and a
//!   compare-and-swap loop.
//! * [`Queue::take_all`] is the consumer's `swap`; the batch it returns runs **in queue order** (the order of the successful pushes). Running an item
//!   reads its link, puts it `IDLE`, **then** runs it: a queue made during the run is a new entry, so no work is lost, and the consumer never touches the
//!   item after `run` returns (a teardown frees its body at the end of its own run) unless `run` said [`Unit::More`], in which case the item promises
//!   to be alive and it is queued again.
//! * [`Waiters`] is the completion list: a waiter pushes a [`CompletionNode`] that lives on its own stack; a finisher takes the whole list and, for each
//!   node, copies what it needs, stores `woken` and only then wakes the thread, and never touches the node after the store.
//!
//! The model checks are `tests/workq.rs` (loom, shuttle and Miri; negative controls `fault-workq-idle-after-run` and `fault-workq-no-guard`).
use core::marker::PhantomData;
use core::ptr::null_mut;
pub use kcore::deferred::Unit;
use kcore::deferred::{begin_run, try_queue, IDLE};
use kcore::sync::{AtomicBool, AtomicPtr, AtomicU8, AtomicUsize, Ordering};

/// An item of deferred work: its place on a queue, its state and the function that does it.
pub struct Item {
    next: AtomicPtr<Item>,
    state: AtomicU8,
    run: fn(*const Item) -> Unit,
    /// A word of the owner's: the address of what the item is about (a teardown's body), which `run` reads back with [`Item::arg`]. A `run` is given
    /// only the item, whose reference reaches no further than the item's own bytes, so the owner's address is kept as a number (set once, before the item is
    /// first queued).
    arg: AtomicUsize,
}

impl Item {
    /// An item that runs `run` (idle, on no queue).
    #[cfg(not(any(loom, shuttle)))]
    pub const fn new(run: fn(*const Item) -> Unit) -> Item {
        Item {
            next: AtomicPtr::new(null_mut()),
            state: AtomicU8::new(IDLE),
            run,
            arg: AtomicUsize::new(0),
        }
    }

    /// An item that runs `run` (the model checkers' atomics are not `const`).
    #[cfg(any(loom, shuttle))]
    pub fn new(run: fn(*const Item) -> Unit) -> Item {
        Item {
            next: AtomicPtr::new(null_mut()),
            state: AtomicU8::new(IDLE),
            run,
            arg: AtomicUsize::new(0),
        }
    }

    /// The item of a process record's teardown (OLF3): runs the kernel's hook ([`set_teardown_hook`]) with the word set before the queue.
    #[cfg(not(any(loom, shuttle)))]
    pub const fn teardown() -> Item {
        Item::new(run_teardown)
    }

    /// As the `const` one (the model checkers' atomics are not `const`).
    #[cfg(any(loom, shuttle))]
    pub fn teardown() -> Item {
        Item::new(run_teardown)
    }

    /// Set the owner's word (before the item is queued).
    pub fn set_arg(&self, arg: usize) {
        self.arg.store(arg, Ordering::Release);
    }

    /// The owner's word.
    pub fn arg(&self) -> usize {
        self.arg.load(Ordering::Acquire)
    }

    /// Is the item on a queue (or in a batch not started)?
    pub fn is_queued(&self) -> bool {
        self.state.load(Ordering::Acquire) != IDLE
    }
}

/// The kernel's function behind [`Item::teardown`] (null: none installed): a process record is made by code that cannot name the kernel.
static TEARDOWN_HOOK: core::sync::atomic::AtomicPtr<()> =
    core::sync::atomic::AtomicPtr::new(null_mut());

/// Install what a [`Item::teardown`] item runs (the kernel's, once, at boot): `f(arg)` with the item's word.
pub fn set_teardown_hook(f: fn(usize) -> Unit) {
    TEARDOWN_HOOK.store(f as *mut (), core::sync::atomic::Ordering::Release);
}

fn run_teardown(item: *const Item) -> Unit {
    // SAFETY: `run` is given the address of a queued item, alive until its run has started (`Queue::queue`); the reference ends with this read.
    let arg = unsafe { &*item }.arg();
    let f = TEARDOWN_HOOK.load(core::sync::atomic::Ordering::Acquire);
    if f.is_null() {
        return Unit::Done;
    }
    // SAFETY: a non-null value was stored by `set_teardown_hook` from a `fn(usize) -> Unit`, which has the size and representation of a pointer.
    let f = unsafe { core::mem::transmute::<*mut (), fn(usize) -> Unit>(f) };
    f(arg)
}

/// A queue of items: the producers' side is a Treiber stack.
pub struct Queue {
    head: AtomicPtr<Item>,
}

impl Default for Queue {
    fn default() -> Self {
        Queue::new()
    }
}

impl Queue {
    /// An empty queue.
    #[cfg(not(any(loom, shuttle)))]
    pub const fn new() -> Queue {
        Queue {
            head: AtomicPtr::new(null_mut()),
        }
    }

    /// An empty queue (the model checkers' atomics are not `const`).
    #[cfg(any(loom, shuttle))]
    pub fn new() -> Queue {
        Queue {
            head: AtomicPtr::new(null_mut()),
        }
    }

    /// Is nothing pushed and not yet taken? `SeqCst`: a worker that prepares to sleep and then looks must not miss a push whose kick it is about to get
    /// (the prepare is a `SeqCst` store on the park word).
    pub fn is_empty(&self) -> bool {
        self.head.load(Ordering::SeqCst).is_null()
    }

    /// Queue a static item. True when it was newly queued (the caller kicks the consumer); false when it was queued already.
    pub fn queue_static(&self, item: &'static Item) -> bool {
        // SAFETY: a static item lives for ever, and is queued only through the guard.
        unsafe { self.queue(item) }
    }

    /// Queue `item`: true when newly queued, false when it was queued already (a no-op: the once-only guard).
    ///
    /// # Safety
    /// The item must stay alive (and in place) until its `run` has started, and after it for as long as its `run` returned [`Unit::More`]: its owner frees
    /// it only from its own `run` or after [`Item::is_queued`] reads false and its own rule says it will not be queued again.
    pub unsafe fn queue(&self, item: &Item) -> bool {
        if !try_queue_item(item) {
            return false;
        }
        let a = item as *const Item as *mut Item;
        let mut h = self.head.load(Ordering::Relaxed);
        loop {
            item.next.store(h, Ordering::Relaxed);
            match self
                .head
                .compare_exchange_weak(h, a, Ordering::SeqCst, Ordering::Relaxed)
            {
                Ok(_) => return true,
                Err(now) => h = now,
            }
        }
    }

    /// The consumer's take: every item queued so far, to be run in queue order. Only the kind's worker and helpers take.
    pub fn take_all(&self) -> Batch<'_> {
        let mut h = self.head.swap(null_mut(), Ordering::SeqCst);
        // (reversed: the stack's top is the latest push)
        let mut rev: *mut Item = null_mut();
        while !h.is_null() {
            // SAFETY: an address on the list is of an item that is QUEUED, so alive (`queue`'s contract), and its link is the consumer's until it runs.
            let it = unsafe { &*h };
            let n = it.next.load(Ordering::Relaxed);
            it.next.store(rev, Ordering::Relaxed);
            rev = h;
            h = n;
        }
        Batch {
            queue: self,
            cur: rev,
            _p: PhantomData,
        }
    }
}

#[inline]
fn try_queue_item(item: &Item) -> bool {
    // (the negative control: the guard looked at and set in two steps)
    if cfg!(feature = "fault-workq-no-guard") {
        if item.state.load(Ordering::Acquire) != IDLE {
            return false;
        }
        item.state.store(1, Ordering::Release);
        return true;
    }
    try_queue(&item.state)
}

/// The items a [`Queue::take_all`] took, in queue order.
pub struct Batch<'q> {
    queue: &'q Queue,
    cur: *mut Item,
    _p: PhantomData<&'q Queue>,
}

impl Batch<'_> {
    /// Is the batch used up?
    pub fn is_empty(&self) -> bool {
        self.cur.is_null()
    }

    /// Run the next item of the batch: its link is read first, then it is made `IDLE`, then its `run` is called, and an item that returns `More` is queued
    /// again (the next take finds it, after the items queued meanwhile). `None` when the batch is used up.
    pub fn run_next(&mut self) -> Option<Unit> {
        if self.cur.is_null() {
            return None;
        }
        let a = self.cur;
        // (The reference ends with this block's reads: `run` is given the item's address, not a reference, because it may free the item, which a
        // reference live across the call would forbid.)
        let (next, run) = {
            // SAFETY: the item is QUEUED (in this batch), so alive; nothing else touches its link while it is.
            let it = unsafe { &*a };
            (it.next.load(Ordering::Relaxed), it.run)
        };
        self.cur = next;
        let ptr = a as *const Item;
        // (the negative control: IDLE only after the run, so a queue made during it is a no-op and its work is lost)
        if cfg!(feature = "fault-workq-idle-after-run") {
            let u = run(ptr);
            // SAFETY: the control's items are not freed by their runs.
            unsafe { &*ptr }.state.store(IDLE, Ordering::Release);
            if u == Unit::More {
                // SAFETY: `More` promises the item is alive.
                let _ = unsafe { self.queue.queue(&*a) };
            }
            return Some(u);
        }
        // SAFETY: still queued, so alive; the reference ends at the call.
        begin_run(&unsafe { &*ptr }.state);
        let u = run(ptr);
        if u == Unit::More {
            // SAFETY: a `run` that returned `More` keeps the item alive.
            let _ = unsafe { self.queue.queue(&*a) };
        }
        Some(u)
    }
}

impl Drop for Batch<'_> {
    /// A batch dropped with items left (a consumer that stopped part-way) puts them back on its queue, still queued, in their order: none is left `QUEUED`
    /// on no list, which no later queue could ever move. (It makes no wake: the consumer that dropped the batch looks at its queue again, or the next queue wakes it.)
    fn drop(&mut self) {
        while !self.cur.is_null() {
            let a = self.cur;
            // SAFETY: the item is QUEUED (in this batch), so alive; its link is ours until it is pushed.
            let next = unsafe { &*a }.next.load(Ordering::Relaxed);
            self.cur = next;
            let mut h = self.queue.head.load(Ordering::Relaxed);
            loop {
                // SAFETY: as above; the push below publishes the link.
                unsafe { &*a }.next.store(h, Ordering::Relaxed);
                match self.queue.head.compare_exchange_weak(
                    h,
                    a,
                    Ordering::SeqCst,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => break,
                    Err(now) => h = now,
                }
            }
        }
    }
}

/// A waiter's place on the completion list: on its own stack, valid until [`CompletionNode::woken`] reads true.
pub struct CompletionNode {
    tid: u64,
    woken: AtomicBool,
    next: AtomicPtr<CompletionNode>,
}

impl CompletionNode {
    /// A node for the thread `tid`.
    pub fn new(tid: u64) -> CompletionNode {
        CompletionNode {
            tid,
            woken: AtomicBool::new(false),
            next: AtomicPtr::new(null_mut()),
        }
    }

    /// Has a finisher taken this node off the list and ended with it (`Acquire`: what it did before is seen)? The owner may leave only when it is true.
    pub fn woken(&self) -> bool {
        self.woken.load(Ordering::Acquire)
    }
}

/// The completion list of a kind of worker.
pub struct Waiters {
    head: AtomicPtr<CompletionNode>,
}

impl Default for Waiters {
    fn default() -> Self {
        Waiters::new()
    }
}

impl Waiters {
    /// An empty list.
    #[cfg(not(any(loom, shuttle)))]
    pub const fn new() -> Waiters {
        Waiters {
            head: AtomicPtr::new(null_mut()),
        }
    }

    /// An empty list (the model checkers' atomics are not `const`).
    #[cfg(any(loom, shuttle))]
    pub fn new() -> Waiters {
        Waiters {
            head: AtomicPtr::new(null_mut()),
        }
    }

    /// Is the list empty (one load)?
    pub fn is_empty(&self) -> bool {
        self.head.load(Ordering::SeqCst).is_null()
    }

    /// Put `node` on the list. A node is pushed at most once.
    ///
    /// # Safety
    /// The node must stay where it is until [`CompletionNode::woken`] reads true.
    pub unsafe fn push(&self, node: &CompletionNode) {
        let a = node as *const CompletionNode as *mut CompletionNode;
        let mut h = self.head.load(Ordering::Relaxed);
        loop {
            node.next.store(h, Ordering::Relaxed);
            match self
                .head
                .compare_exchange_weak(h, a, Ordering::SeqCst, Ordering::Relaxed)
            {
                Ok(_) => return,
                Err(now) => h = now,
            }
        }
    }

    /// A finisher's step: take the whole list and, for each node, copy its thread id and link, store `woken` (`Release`) and then call `wake` with the id.
    /// The node is not touched after its `woken` store (its owner may leave at once). Returns the number of nodes.
    pub fn finish(&self, mut wake: impl FnMut(u64)) -> usize {
        let mut h = self.head.swap(null_mut(), Ordering::SeqCst);
        let mut n = 0usize;
        while !h.is_null() {
            // SAFETY: a node on the list is alive until its `woken` is stored, which is after the reads below. They go through the raw address, and the store is a
            // reference to the one field that ends at the store: no reference to the node is live when its owner may free it.
            let (tid, next) = unsafe { ((*h).tid, (*h).next.load(Ordering::Relaxed)) };
            // SAFETY: as above; this is the last access to the node. (The one reference, to the one field, is the argument of the store: the shape of the known `Arc`
            // case, rust-lang/rust#55005, which the compilers accept; a reference to the whole node is never held across it.)
            unsafe { &*core::ptr::addr_of!((*h).woken) }.store(true, Ordering::Release);
            wake(tid);
            h = next;
            n = n.saturating_add(1);
        }
        n
    }
}
