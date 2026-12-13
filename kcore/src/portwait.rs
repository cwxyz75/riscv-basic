//! IPF2: a port's concurrency limit, the threads associated with a port, the scheduler's hook on them, and the rule that says which waiters a port
//! wakes (W-SPEC amendment of 2026-12-04, item 4; SCHED-SMP-SPEC amendment of 2026-12-04, (c)).
//!
//! **No new lock.** A port's ready items and waiters are under its `PORTQ`. What the scheduler's hook needs is atomics in the slot's words
//! ([`PortGate`], in `object::Aux`: static storage, never freed), tagged with the object's generation, so an association with a port that is gone
//! changes nothing, and nothing has to keep a port alive for its sake. Only a port **with a limit** has associations and a running count. The hook also
//! runs for a waiter woken by a port without one, from the wake to the end of its take ([`Assoc`], held): a block there marks the port, so that another
//! waiter is woken for the item.
//!
//! **The running count** of a port is the threads counted against it and not blocked: the ones associated with it ([`Assoc`]: they last took items from
//! it), the ones its rule woke that have not taken yet (their unit is reserved as they are woken, or the rule would wake every waiter before one of them
//! had run) and the ones admitted to a take that is not over. A thread that blocks gives its unit up wherever it is, and has it back when it wakes, so
//! the count may pass the limit; it is never below zero.
//!
//! **The two store-then-load pairs.** An arrival (or a waiter filing itself), under `PORTQ`, stores the port's hints and then reads the running count;
//! the hook, under a run-queue lock and no port lock, lowers the running count and then reads the hints. Each side has a `SeqCst` fence between its two
//! accesses ([`PortGate::publish`], [`PortGate::block`]): acquire and release alone would let both read the old values, and the work would sit with
//! room, a waiter and nobody woken.
//!
//! **The hook marks, the drain wakes.** The hook cannot take `PORTQ` (no port lock under a run-queue lock), so it pushes the port's slot on a list of
//! its hart ([`PortHooks`]); the hart drains the list after its switch, holding no lock. A gate is on at most one hart's list (its `mark` word), so
//! the list is threaded through the gates and has no capacity to run out of.

use crate::object::ObjId;
use crate::sync::{fence, AtomicBool, AtomicU32, AtomicU64, Ordering};
use alloc::boxed::Box;
use alloc::sync::Arc;
use alloc::vec::Vec;

/// No slot.
pub const NIL: u32 = u32::MAX;

/// The bits of [`PortGate`]'s running word that count; the generation's low bits are above them.
const COUNT_BITS: u32 = 24;
const COUNT: u64 = (1 << COUNT_BITS) - 1;
const GEN: u64 = (1 << (64 - COUNT_BITS)) - 1;

/// What the scheduler's hook may read and change of the port in one slot, with no lock.
pub struct PortGate {
    /// The port's concurrency limit (0: none). Fixed for the port's life.
    limit: AtomicU32,
    /// `generation << 24 | running`.
    running: AtomicU64,
    /// Hints, written under `PORTQ`: there is ready work nobody was woken for; there is a waiter.
    work: AtomicU32,
    waiting: AtomicU32,
    /// 1 while the slot is on some hart's list of marked ports, and the list's next.
    mark: AtomicU32,
    link: AtomicU32,
}

#[allow(clippy::new_without_default)] // (a cell's words are made by `Aux::new`)
impl PortGate {
    pub fn new() -> PortGate {
        PortGate {
            limit: AtomicU32::new(0),
            running: AtomicU64::new(0),
            work: AtomicU32::new(0),
            waiting: AtomicU32::new(0),
            mark: AtomicU32::new(0),
            link: AtomicU32::new(NIL),
        }
    }

    /// A port of generation `gen` with limit `limit` was made in the slot (before any handle names it). The mark and its link are not touched: the
    /// slot may still be on a hart's list, and its drain looks at whatever port is here.
    pub fn reset(&self, gen: u64, limit: u32) {
        self.limit.store(limit, Ordering::Relaxed);
        self.work.store(0, Ordering::Relaxed);
        self.waiting.store(0, Ordering::Relaxed);
        self.running
            .store((gen & GEN) << COUNT_BITS, Ordering::Release);
    }

    pub fn limit(&self) -> u32 {
        self.limit.load(Ordering::Relaxed)
    }

    /// The limit of the port of generation `gen`: 0 (none) when the slot holds no port of that generation (a slot used again by another kind of
    /// object keeps the words of the port that had it, under that port's generation).
    pub fn limit_of(&self, gen: u64) -> u32 {
        if self.running.load(Ordering::Acquire) & !COUNT == (gen & GEN) << COUNT_BITS {
            self.limit()
        } else {
            0
        }
    }

    /// The threads counted against the port.
    #[allow(clippy::cast_possible_truncation)] // INVARIANT: the count's bits are 24
    pub fn running(&self) -> u32 {
        (self.running.load(Ordering::Acquire) & COUNT) as u32
    }

    /// Are the words here the port's of generation `gen`?
    fn is_of(&self, gen: u64) -> bool {
        self.running.load(Ordering::Acquire) & !COUNT == (gen & GEN) << COUNT_BITS
    }

    /// `f` on the count of the port of generation `gen`: the new count, or `None` to leave it. Whether it changed (false too when the port is gone).
    fn update(&self, gen: u64, f: impl Fn(u64) -> Option<u64>) -> bool {
        let tag = (gen & GEN) << COUNT_BITS;
        let mut cur = self.running.load(Ordering::Acquire);
        loop {
            if cur & !COUNT != tag {
                return false;
            }
            let Some(n) = f(cur & COUNT) else {
                return false;
            };
            match self.running.compare_exchange(
                cur,
                tag | (n & COUNT),
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return true,
                Err(now) => cur = now,
            }
        }
    }

    /// One more, if the limit leaves room (under `PORTQ`: the only increments that the limit bounds are made there).
    pub fn reserve(&self, gen: u64) -> bool {
        let limit = u64::from(self.limit());
        self.update(gen, |n| (n < limit).then(|| n.saturating_add(1)))
    }

    /// One less.
    pub fn sub(&self, gen: u64) {
        let _ = self.update(gen, |n| n.checked_sub(1));
    }

    /// One more, limit or no limit (a counted thread that was blocked runs again; a port with no limit counts nothing).
    pub fn add(&self, gen: u64) {
        if self.limit() == 0 {
            return;
        }
        // (the count's bits are full only with more threads than the machine can hold: it stops there)
        let _ = self.update(gen, |n| (n < COUNT).then(|| n.saturating_add(1)));
    }

    /// The port's hints, stored (under `PORTQ`), then the fence before the running count is read.
    pub fn publish(&self, work: bool, waiting: bool) {
        self.work.store(u32::from(work), Ordering::Relaxed);
        self.waiting.store(u32::from(waiting), Ordering::Relaxed);
        if !cfg!(feature = "fault-port-publish-no-fence") {
            fence(Ordering::SeqCst);
        }
    }

    /// A thread that holds a unit, or a claim, of the port of generation `gen` blocks: whether a waiter could now be woken and nobody has marked the
    /// port yet (the caller puts it on its hart's list). With a limit the count goes down first.
    ///
    /// Without a limit there is no count: the thread ran to take what it was woken for (`View::port_waiter_leave`, which gave its claim up and ran no
    /// rule) and blocks before the take ended, so the rule must run now; the port is marked, the rule's take of `PORTQ` looks. No fence: the leave's
    /// section of `PORTQ` and the drain's are ordered by the lock, so a mark found set here is one whose drain looks after the leave.
    pub fn block(&self, gen: u64) -> bool {
        if self.limit() == 0 {
            return self.is_of(gen) && !cfg!(feature = "fault-port-claim-unmarked") && self.claim();
        }
        if cfg!(feature = "fault-port-hook-late-count") {
            // (negative control: the room is looked for before the count goes down)
            let wake = self.wakeable();
            self.sub(gen);
            return wake && self.claim();
        }
        self.sub(gen);
        if !cfg!(feature = "fault-port-hook-no-fence") {
            fence(Ordering::SeqCst);
        }
        self.wakeable() && self.claim()
    }

    fn wakeable(&self) -> bool {
        self.work.load(Ordering::Relaxed) != 0
            && self.waiting.load(Ordering::Relaxed) != 0
            && self.running() < self.limit()
    }

    fn claim(&self) -> bool {
        self.mark
            .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }
}

/// The store of the gates: the slot cells' (`Registry::port_gates`), or a model's own.
pub trait PortGates: Send + Sync {
    fn with_gate(&self, index: u32, f: &mut dyn FnMut(&PortGate));
}

/// A port and whether a unit of its count is held for the thread now.
struct Slot {
    index: AtomicU32,
    gen: AtomicU64,
    counted: AtomicBool,
}

impl Slot {
    fn new() -> Slot {
        Slot {
            index: AtomicU32::new(NIL),
            gen: AtomicU64::new(0),
            counted: AtomicBool::new(false),
        }
    }

    fn port(&self) -> Option<ObjId> {
        let index = self.index.load(Ordering::Relaxed);
        (index != NIL).then(|| ObjId::from_parts(index, self.gen.load(Ordering::Relaxed)))
    }

    fn set(&self, port: ObjId) {
        self.gen.store(port.gen(), Ordering::Relaxed);
        self.index.store(port.index(), Ordering::Relaxed);
        self.counted.store(true, Ordering::Relaxed);
    }

    fn take(&self) -> Option<(ObjId, bool)> {
        let port = self.port()?;
        self.index.store(NIL, Ordering::Relaxed);
        Some((port, self.counted.swap(false, Ordering::Relaxed)))
    }
}

/// What a thread holds of ports: its **association** (the port with a limit it last took items from) and, from a wake or an admission until the take
/// ends, what is **held** for a take in progress: a unit of a limited port's count (which may be of another port than the association's, and ends in it
/// or not at all), or, for a waiter woken by a port with no limit, its claim (nothing counted: a block only marks the port). The ports are
/// changed only by the thread itself, while it runs; whether each unit is counted also by the scheduler's hooks, under the run-queue lock that holds the
/// thread, while it does not: **a blocked thread holds no unit**, wherever it blocked.
pub struct Assoc {
    taken: Slot,
    held: Slot,
}

#[allow(clippy::new_without_default)] // (made with a thread's record)
impl Assoc {
    pub fn new() -> Assoc {
        Assoc {
            taken: Slot::new(),
            held: Slot::new(),
        }
    }

    /// The port the thread is associated with.
    pub fn port(&self) -> Option<ObjId> {
        self.taken.port()
    }

    /// The thread took items from `port`: the unit it holds is the association's now.
    pub fn join(&self, port: ObjId) {
        self.taken.set(port);
    }

    /// The association ends: the port there was, and whether a unit of its count is the caller's to give back.
    pub fn take(&self) -> Option<(ObjId, bool)> {
        self.taken.take()
    }

    /// A unit of `port`'s count, reserved, is the thread's for the take it goes on to.
    pub fn hold(&self, port: ObjId) {
        debug_assert!(self.held.port().is_none(), "one take at a time");
        if !cfg!(feature = "fault-port-grant-not-held") {
            self.held.set(port);
        }
    }

    /// The take is over: the port whose unit was held, and whether it is still counted.
    pub fn release(&self) -> Option<(ObjId, bool)> {
        self.held.take()
    }
}

/// The scheduler's side: the gates, and each hart's list of the ports its hook marked.
pub struct PortHooks {
    gates: Arc<dyn PortGates>,
    /// The head of each hart's list (a slot index; [`NIL`]: empty). Only the hart itself pushes and pops, with interrupts off.
    marked: Box<[AtomicU32]>,
    /// The head of each hart's list of waiting threads' records whose priority changed (IPF2: a refile is owed; `obsrec`'s links). As `marked`.
    refile: Box<[AtomicU32]>,
}

impl PortHooks {
    pub fn new(gates: Arc<dyn PortGates>, harts: usize) -> PortHooks {
        let marked: Vec<AtomicU32> = (0..harts).map(|_| AtomicU32::new(NIL)).collect();
        let refile: Vec<AtomicU32> = (0..harts).map(|_| AtomicU32::new(NIL)).collect();
        PortHooks {
            gates,
            marked: marked.into_boxed_slice(),
            refile: refile.into_boxed_slice(),
        }
    }

    /// `hart`'s list of refiles owed.
    pub(crate) fn refile_head(&self, hart: usize) -> Option<&AtomicU32> {
        self.refile.get(hart)
    }

    /// Is a refile owed on `hart`? (one load)
    pub fn has_refile(&self, hart: usize) -> bool {
        self.refile_head(hart)
            .is_some_and(|h| h.load(Ordering::Relaxed) != NIL)
    }

    /// The thread of `a` blocks on `hart` (its run-queue lock held): it is counted no more, and a port that can now wake a waiter is marked.
    #[inline(never)] // KT13: kept out of the scheduler's frames
    pub fn blocked(&self, hart: usize, a: &Assoc) {
        for slot in [&a.taken, &a.held] {
            let (Some(port), Some(head)) = (slot.port(), self.marked.get(hart)) else {
                continue;
            };
            if !slot.counted.load(Ordering::Relaxed) || !slot.counted.swap(false, Ordering::Relaxed)
            {
                continue;
            }
            self.gates.with_gate(port.index(), &mut |g| {
                if g.block(port.gen()) {
                    g.link
                        .store(head.load(Ordering::Relaxed), Ordering::Relaxed);
                    head.store(port.index(), Ordering::Relaxed);
                }
            });
        }
    }

    /// The blocked thread of `a` is made runnable (its run-queue lock held): it is counted again.
    #[inline(never)] // KT13: kept out of the scheduler's frames
    pub fn woken(&self, a: &Assoc) {
        for slot in [&a.taken, &a.held] {
            let Some(port) = slot.port() else {
                continue;
            };
            if !slot.counted.swap(true, Ordering::Relaxed) {
                self.gates
                    .with_gate(port.index(), &mut |g| g.add(port.gen()));
            }
        }
    }

    /// The thread of `a` exits on `hart`: its unit is given back and the association ends.
    #[inline(never)] // KT13: kept out of the scheduler's frames
    pub fn exited(&self, hart: usize, a: &Assoc) {
        self.blocked(hart, a);
        let _ = (a.take(), a.release());
    }

    /// Is a port marked on `hart`? (one load)
    pub fn has_marked(&self, hart: usize) -> bool {
        self.marked
            .get(hart)
            .is_some_and(|h| h.load(Ordering::Relaxed) != NIL)
    }

    /// The next marked port of `hart` (its slot), unmarked: a block after this marks it again. The caller then takes its `PORTQ` and applies the rule
    /// (`View::port_drain`).
    pub fn take_marked(&self, hart: usize) -> Option<u32> {
        let head = self.marked.get(hart)?;
        let index = head.load(Ordering::Relaxed);
        if index == NIL {
            return None;
        }
        let mut popped = false;
        self.gates.with_gate(index, &mut |g| {
            head.store(g.link.load(Ordering::Relaxed), Ordering::Relaxed);
            // (a hook that finds the mark still set lowered its count before this store: the fence in the drain's `publish`, after it and before the
            // count is read, orders that look, `kcore/tests/port_hook_concurrency.rs`)
            g.mark.store(0, Ordering::Release);
            popped = true;
        });
        popped.then_some(index)
    }
}

/// A port's waiters, as the rule sees them: under `PORTQ`.
pub trait WaiterSet {
    fn is_empty(&self) -> bool;
    /// Take the waiter of the best priority that filed last, and wake it. False: there is none.
    fn wake_best(&mut self) -> bool;
}

/// **The rule** (under `PORTQ`): while there is ready work nobody has been woken for, a waiter, and (with a limit: `gate` and the port's generation)
/// room, the best waiter is woken and a unit of the count reserved for it. `ready` is the port's ready items, `inflight` the waiters woken that have
/// not taken yet.
pub fn wake_waiters(
    gate: Option<(&PortGate, u64)>,
    ready: usize,
    inflight: &mut u32,
    waiters: &mut impl WaiterSet,
) {
    loop {
        let work = ready > *inflight as usize;
        let waiting = !waiters.is_empty();
        if let Some((g, _)) = gate {
            g.publish(work, waiting);
        }
        if !work || !waiting {
            return;
        }
        if let Some((g, gen)) = gate {
            if !g.reserve(gen) {
                return;
            }
        }
        if !waiters.wake_best() {
            if let Some((g, gen)) = gate {
                g.sub(gen);
            }
            return;
        }
        *inflight = inflight.saturating_add(1);
    }
}
