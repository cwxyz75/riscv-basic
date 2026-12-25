//! The in-flight collector's pass (OSP6, OD297 layer 3, OD324; the design note `docs/records/notes/2026-12-05-object-collection-design.md`
//! section 5; INVARIANTS SW1 and IF1): a pass that looks only at the objects with a reference in a queued message, never at every live object.
//!
//! **Why that is enough.** Every counted reference to an object (`Slot::refs`) is held by a handle table (a process's, or the kernel's own, which holds
//! the kernel's holders: a process's hold, a pager's end, a job's exception channel), by an entry of a queued message, or for a moment by a call or the
//! release list (INVARIANTS IF1, the holder inventory). Reference counting frees an object when its last reference goes; what it cannot free is a cycle,
//! and a cycle closes only through queues (a table is not an object). So an object that is garbage has **every** reference in queued messages: its
//! in-flight count (`Aux::infl`, moved in the same step as each handle) equals its count of references.
//!
//! **The pass is trial deletion** over those candidates, in slices, never restarted:
//! 1. *gather*: the shared list of cells whose in-flight count rose from zero is taken whole and merged with the pass's own list (cells whose count is
//!    zero again are dropped); each object whose references are all in flight is marked a candidate (`epoch | CAND`) with its trial count = its
//!    references.
//! 2. *subtract*: for each candidate, each queued entry that names a candidate takes one from that candidate's count.
//! 3. *roots*: a candidate whose count is still above zero has a reference from outside the candidates' queues: it is made live and pushed.
//! 4. *flood*: what a live object's queue names that is a candidate is made live and pushed, until the stack is empty, no barrier is under way
//!    (`Shared::barriers_quiet`), and the pass's own list of objects to follow is empty: the decision.
//! 5. *free*: every candidate still marked is unreachable (it has no reference from a table, a call or the release list, and none from a live
//!    object's queue), and is destroyed; what it held that is not a candidate is released (owed, T206).
//!
//! **The barrier** (`Shared::shade` during the pass): a reference made outside the queues to a candidate makes it live, with the push, before the
//! lock under which the reference was taken is let go. The one that matters is a read's take-out (`ipc::hot::entries_out`): it lowers the count
//! first, then shades, both under the channel's lock, so either the gather saw the lower count (not a candidate) or the barrier sees the candidate's
//! mark. A copy from a table needs none: its source reference existed at the gather (and then the object was no candidate) or was made since by a
//! take-out, whose barrier made it live (OD324 has the argument). Objects made during a pass are born live.
//!
//! **Locks.** The pass takes one object's lock at a time (its own, to read its count, its references or its queue, or to doom it) and never two
//! nested; the rest is atomics in the cells. Its state is [`Collector`] (this struct and the whole-graph sweep's), which the kernel keeps under its own
//! lock (class `Collector`, exception 2: before `HT`), taken by the collector thread and by a creating call short of room, never by any other
//! call. The pass takes **no registry owner** (ORG3): it runs over a [`Cx`] of shared references (the cells, the barrier, the timers, the
//! ledger), a dying list and an answer of its own, so it needs no `OBJ0`. What calls read of the protocol (the threshold, the asked-for flag, the pass
//! numbers, the lift's asks) is [`Words`], atomics in the registry's shared part.
//!
//! **No allocation.** Every list is a chain through the cells' own words (`Aux::ilink`, `Aux::glink`), so a pass cannot fail for want of memory.

use crate::object::{at_in, Cx, Link, Object, Shared, SweepStep, CAND, INFL_COUNT, LISTED, NIL};
use crate::sync::{AtomicBool, AtomicU64, AtomicUsize, Ordering, Ordering::SeqCst};

/// The collector's protocol words (ORG3; K2 `threshold`, K21 `wanted` and K26's `began_at`, `ended_at`, `last_freed`, `unfinished`, `unproductive`, `lift_for`
/// of the inventory): what a call reads or asks with no lock, kept in the registry's shared part. **Written by the collector** (under its own lock, with
/// `Release`): the threshold, the pass numbers and the lift's served mark; **written by calls**, one atomic step each: the asked-for flag
/// ([`Words::want`], a swap) and the lift's ask ([`Words::ask_lift`], an add). A reader sees `ended_at` new and `last_freed` old at worst: the collector stores
/// `last_freed` before `ended_at`, so a reader that loads `ended_at` first (`Acquire`) sees the `last_freed` of that pass or a later one ([`Words::results`]).
pub struct Words {
    /// The trigger's mark (`needs_sweep`): the objects in flight above which a pass is due.
    threshold: AtomicUsize,
    /// A pass is asked for (by a threshold, a teardown or a creation short of room) and none has begun since; cleared by a swap in the step that begins a pass,
    /// so a request made before that swap is covered by the pass and one made after it is not (KSC6).
    wanted: AtomicBool,
    /// `events` when the running or last pass began.
    began_at: AtomicU64,
    /// `began_at` of the last pass that ended (cleanly): a creation short of room that saw `events` = n is covered once this is n or more.
    ended_at: AtomicU64,
    /// The objects the last pass that ended freed (0 for one that ended unfinished, T177).
    last_freed: AtomicUsize,
    /// The passes that ended unfinished (T177: for want of memory), counted; a waiting creation is answered when one ends (KSC6).
    unfinished: AtomicU64,
    /// SFU7: the last pass that ended freed nothing (or ended unfinished): a lift is not asked for again until one frees something, so a program that refuses
    /// itself over and over cannot hold the collector above the ordinary threads (the asks stand; they run the pass at its own priority).
    unproductive: AtomicBool,
    /// SFU7, ORG3 (K26 `lift_for`, P11): the lifts asked for since boot, one add per ask (a refusal, CRITICAL memory). The collector thread alone turns them into
    /// its priority ([`Boost`]); `lift_began` is the count when the running or last pass began and `lift_served` the count of the last pass that ended, so a
    /// request is served by the pass that began after it and no request made while one is stored can be lost between the collector's reading and its clearing.
    lift_asks: AtomicU64,
    lift_began: AtomicU64,
    lift_served: AtomicU64,
}

/// The pass numbers a creating call's wait reads ([`Words::results`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PassResults {
    pub unfinished: u64,
    pub ended_at: u64,
    pub last_freed: usize,
}

impl Words {
    /// The words of a registry whose first threshold is `threshold`.
    pub fn new(threshold: usize) -> Words {
        Words {
            threshold: AtomicUsize::new(threshold),
            wanted: AtomicBool::new(false),
            began_at: AtomicU64::new(0),
            ended_at: AtomicU64::new(0),
            last_freed: AtomicUsize::new(0),
            unfinished: AtomicU64::new(0),
            unproductive: AtomicBool::new(false),
            lift_asks: AtomicU64::new(0),
            lift_began: AtomicU64::new(0),
            lift_served: AtomicU64::new(0),
        }
    }

    /// A copy (the registry's shared part is rebuilt while it has one owner).
    pub(crate) fn copy(&self) -> Words {
        let w = Words::new(self.threshold());
        w.wanted.store(self.wanted.load(SeqCst), SeqCst);
        w.began_at.store(self.began_at.load(SeqCst), SeqCst);
        w.ended_at.store(self.ended_at.load(SeqCst), SeqCst);
        w.last_freed.store(self.last_freed.load(SeqCst), SeqCst);
        w.unfinished.store(self.unfinished.load(SeqCst), SeqCst);
        w.unproductive.store(self.unproductive.load(SeqCst), SeqCst);
        w.lift_asks.store(self.lift_asks.load(SeqCst), SeqCst);
        w.lift_began.store(self.lift_began.load(SeqCst), SeqCst);
        w.lift_served.store(self.lift_served.load(SeqCst), SeqCst);
        w
    }

    /// The trigger's mark.
    pub fn threshold(&self) -> usize {
        self.threshold.load(Ordering::Acquire)
    }

    /// The collector sets the mark (under its lock).
    pub(crate) fn set_threshold(&self, t: usize) {
        self.threshold.store(t, Ordering::Release);
    }

    /// Is a pass asked for and not begun? (Sequentially consistent, like the swap that sets it and the park word's: the collector's prepare is a store and
    /// this a load after it, the requester's ask is a store and its kick a load after it; the loom model `collector_sleep` fails with anything weaker.)
    pub fn wanted(&self) -> bool {
        self.wanted.load(Ordering::SeqCst)
    }

    /// Ask for a pass: **one atomic step, no lock** (P10, P11 and the sleep's pair: the caller kicks the collector after its locks). True when the asking is new.
    pub fn want(&self) -> bool {
        !self.wanted.swap(true, Ordering::SeqCst)
    }

    /// The step that begins a pass clears the flag with a swap: what asked before it is covered by the pass, what asks after it stays for the next.
    pub fn take_wanted(&self) -> bool {
        self.wanted.swap(false, Ordering::SeqCst)
    }

    /// `events` when the running or last pass began.
    pub fn began_at(&self) -> u64 {
        self.began_at.load(Ordering::Acquire)
    }

    pub(crate) fn set_began_at(&self, n: u64) {
        self.began_at.store(n, Ordering::Release);
    }

    /// The objects the last pass that ended freed.
    pub fn last_freed(&self) -> usize {
        self.last_freed.load(Ordering::Acquire)
    }

    /// The passes that ended unfinished.
    pub fn unfinished(&self) -> u64 {
        self.unfinished.load(Ordering::Acquire)
    }

    /// Did the last pass free nothing (SFU7)?
    pub fn unproductive(&self) -> bool {
        self.unproductive.load(Ordering::Acquire)
    }

    /// The pass numbers a creating call's wait decides from, each loaded once, in the order `unfinished`, `ended_at`, `last_freed` (P10, b: the collector stores
    /// them in the reverse order, `last_freed` first with the pass's end last, so a call that sees a pass ended sees its freed count or a later pass's).
    pub fn results(&self) -> PassResults {
        let unfinished = self.unfinished.load(Ordering::Acquire);
        #[cfg(not(feature = "fault-room-read-last-first"))]
        {
            let ended_at = self.ended_at.load(Ordering::Acquire);
            let last_freed = self.last_freed.load(Ordering::Acquire);
            PassResults {
                unfinished,
                ended_at,
                last_freed,
            }
        }
        // (the negative control: `last_freed` read before `ended_at`, so a pass that ends between the two loads is seen ended with the freed count of the
        // one before it: a call answers early on a count of zero)
        #[cfg(feature = "fault-room-read-last-first")]
        {
            let last_freed = self.last_freed.load(Ordering::Acquire);
            let ended_at = self.ended_at.load(Ordering::Acquire);
            PassResults {
                unfinished,
                ended_at,
                last_freed,
            }
        }
    }

    /// A pass ended, having freed `freed` objects (the collector's): `last_freed` first, then the number that says a pass ended (`Release`).
    pub(crate) fn ended(&self, freed: usize) {
        self.last_freed.store(freed, Ordering::Release);
        self.unproductive.store(freed == 0, Ordering::Release);
        self.serve_lifts();
        self.ended_at
            .store(self.began_at.load(Ordering::Acquire), Ordering::Release);
    }

    /// A pass ended unfinished (T177: no memory to follow a reference): it saw nothing through, so the events it began at are not covered (`garbage_possible` stays
    /// true), it earns no lift, and the call waiting for it is answered (`unfinished` moved).
    pub(crate) fn unfinished_end(&self) {
        self.began_at
            .store(self.ended_at.load(Ordering::Acquire), Ordering::Release);
        self.unproductive.store(true, Ordering::Release);
        self.serve_lifts();
        self.unfinished.fetch_add(1, Ordering::AcqRel);
    }

    /// A round could not be made for want of memory (no answer to collect its wakes in): the calls waiting for a pass are answered (`unfinished` moved), NO_MEMORY being
    /// true, and nothing else is touched: a pass that runs goes on (one add, no lock; the words of a pass are the collector's).
    pub(crate) fn round_unmade(&self) {
        self.unfinished.fetch_add(1, Ordering::AcqRel);
    }

    /// A pass ended: the lifts asked before it began are served; and when no pass is asked for, so are those asked since (a lift asked while a pass ran with no
    /// event since it began has no pass to hurry, and left pending it would lift the next, unrelated, pass). An ask that races the end with its pass's request
    /// not yet stored is served as well: a lift is a hurry, and `overdue` and CRITICAL lift on their own.
    fn serve_lifts(&self) {
        let began = self.lift_began.load(Ordering::Acquire);
        let asks = self.lift_asks.load(Ordering::Acquire);
        let served = if self.wanted.load(Ordering::SeqCst) {
            began
        } else {
            asks
        };
        // (never backwards: a pass that ended unfinished after one that served more must not make the difference an ask again)
        let mut cur = self.lift_served.load(Ordering::Acquire);
        while served > cur {
            match self.lift_served.compare_exchange_weak(
                cur,
                served,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => break,
                Err(c) => cur = c,
            }
        }
    }

    /// Ask for the collector to be lifted (a refusal, CRITICAL memory): one add, no lock. The collector thread reads it ([`Boost`]); nobody else sets its priority.
    pub fn ask_lift(&self) {
        self.lift_asks.fetch_add(1, Ordering::AcqRel);
    }

    /// The lifts asked for since boot.
    pub fn lift_asks(&self) -> u64 {
        self.lift_asks.load(Ordering::Acquire)
    }

    /// A pass begins (the collector's): the lifts asked so far are the ones it serves.
    pub(crate) fn begin_lift(&self) {
        self.lift_began
            .store(self.lift_asks.load(Ordering::Acquire), Ordering::Release);
    }

    /// Is a lift asked for that no pass that began after it has ended?
    pub fn lift_pending(&self) -> bool {
        self.lift_asks.load(Ordering::Acquire) != self.lift_served.load(Ordering::Acquire)
    }
}

/// Which thread runs a unit of the collector's work: the collector thread, or a creating call's thread that lends its time (`collector::help`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Collector,
    Helper,
}

/// The collector thread's own priority state (ORG3, P11): the lift is **asked** with an atomic ([`Words::ask_lift`], by any call) and **applied** by the
/// collector thread alone, at the start of each unit, to its own priority and only when it changes. One writer of the priority, so the flag and the priority
/// cannot drift (the old `lift_in_section` set a priority from the caller's thread against the collector's own lowering). A helper never sets a priority
/// (it would set its caller's).
#[derive(Clone, Copy, Debug, Default)]
pub struct Boost {
    boosted: bool,
}

impl Boost {
    pub const fn new() -> Boost {
        Boost { boosted: false }
    }

    /// Is the thread lifted now?
    pub fn boosted(&self) -> bool {
        self.boosted
    }

    /// The start of a unit: `want` is [`Shared::lift_wanted`] (a lift asked for a pass that is asked for or running, or garbage has outrun the passes, or memory is
    /// CRITICAL). Only the collector thread applies it: `set(true)` lifts, `set(false)` goes back to the base priority, each only when the state changes.
    /// True when it changed.
    pub fn apply<T: Object>(
        &mut self,
        role: Role,
        sh: &Shared<T>,
        level: crate::pressure::Level,
        set: &mut dyn FnMut(bool),
    ) -> bool {
        #[cfg(not(feature = "fault-lift-help-sets"))]
        if role != Role::Collector {
            return false;
        }
        #[cfg(feature = "fault-lift-help-sets")]
        let _ = role;
        let want = sh.lift_wanted(level);
        if want == self.boosted {
            return false;
        }
        self.boosted = want;
        set(want);
        true
    }
}

/// The collector's state (ORG3: **under the collector's own lock alone**): the in-flight pass, the whole-graph sweep (MM10, run for leaked references and by
/// the test kernels' audit) and the thread's priority state. A host world keeps one beside its registry.
pub struct Collector {
    pub pass: Pass,
    pub sweep: crate::sweep::Sweep,
    pub boost: Boost,
}

impl Default for Collector {
    fn default() -> Self {
        Collector::new()
    }
}

impl Collector {
    pub const fn new() -> Collector {
        Collector {
            pass: Pass::new(),
            sweep: crate::sweep::Sweep::new(),
            boost: Boost::new(),
        }
    }

    /// The slices a pass or a sweep did since the collector was made (the tests bound a pass's slices and a creator's help by it).
    pub fn slice_count(&self) -> u64 {
        self.pass.slices.wrapping_add(self.sweep.slice_count())
    }
}

/// Where a pass is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
    Idle,
    Gather,
    Subtract,
    Roots,
    Flood,
    Free,
}

/// The in-flight collector's state (see the module comment): the pass's own list of cells with references in flight, kept from one pass to the
/// next, and where the running pass is.
pub struct Pass {
    /// The head of the pass's own list (through `Aux::ilink`): the cells it took from the shared list and found still in flight.
    own: u32,
    stage: Stage,
    /// The gather's inputs: what is left of the shared list taken at the start, and of the own list of the last pass.
    from_new: u32,
    from_old: u32,
    /// The own list being built by the gather.
    built: u32,
    /// The cursor of the subtract, roots and free stages in the own list.
    cur: u32,
    /// Live objects whose queues the flood has yet to follow (through `Aux::glink`).
    work: u32,
    /// The cell whose queue the subtract is partway through, and where its next slice resumes (IPK4: a queue is followed in slices of `HELD_SLICE_MSGS` messages,
    /// `NIL` when none is).
    sub_cell: u32,
    sub_from: Option<u64>,
    /// The same for the flood's object.
    flood_cell: u32,
    flood_from: Option<u64>,
    /// The pass's epoch.
    epoch: u64,
    /// Candidates marked, and objects freed, by the running pass.
    cands: usize,
    freed: usize,
    /// The slices run since the pass state was made (`Collector::slice_count`).
    pub(crate) slices: u64,
}

impl Default for Pass {
    fn default() -> Self {
        Pass::new()
    }
}

impl Pass {
    /// No pass, an empty list.
    pub const fn new() -> Pass {
        Pass {
            own: NIL,
            stage: Stage::Idle,
            from_new: NIL,
            from_old: NIL,
            built: NIL,
            cur: NIL,
            work: NIL,
            sub_cell: NIL,
            sub_from: None,
            flood_cell: NIL,
            flood_from: None,
            epoch: 0,
            cands: 0,
            freed: 0,
            slices: 0,
        }
    }

    /// Is a pass running?
    pub fn active(&self) -> bool {
        self.stage != Stage::Idle
    }

    /// Is the running pass flooding (its roots taken, the candidates not decided yet)? For the tests that put an operation at that point.
    pub fn flooding(&self) -> bool {
        self.stage == Stage::Flood
    }

    /// Is the running pass freeing its garbage? Meanwhile a candidate still to be freed keeps the in-flight count of the entries of those freed before it
    /// (its own count goes with it), so an audit of the counts waits for the end.
    pub fn freeing(&self) -> bool {
        self.stage == Stage::Free
    }

    /// The candidates the running (or last) pass marked.
    pub fn candidates(&self) -> usize {
        self.cands
    }

    /// Begin a pass (false when one of either kind runs): a new epoch and the phase that turns the barrier to this pass's; the shared list taken whole.
    pub fn begin<T: Object>(&mut self, cx: &mut Cx<'_, T>) -> bool {
        if self.active() || !cx.shared().inflight_begin() {
            return false;
        }
        self.epoch = cx.shared().epoch();
        self.from_new = cx.shared().take_listed();
        self.from_old = self.own;
        self.own = NIL;
        self.built = NIL;
        self.cur = NIL;
        self.work = NIL;
        self.sub_cell = NIL;
        self.flood_cell = NIL;
        self.sub_from = None;
        self.flood_from = None;
        self.cands = 0;
        self.freed = 0;
        self.stage = Stage::Gather;
        true
    }

    /// One slice of the running pass, of `budget` units (a cell looked at in a stage, an object followed: what the whole-graph sweep's marker counts, an
    /// object's queue read in slices of at most `HELD_SLICE_MSGS` messages with handles, one slice a unit): `More`
    /// until the last slice, which says how many objects the pass freed. References an earlier slice left owed are paid first (T206), a bounded number.
    pub fn step<T: Object>(&mut self, cx: &mut Cx<'_, T>, budget: usize) -> SweepStep {
        if !self.active() {
            return SweepStep::Done(0);
        }
        self.slices = self.slices.wrapping_add(1);
        if !cx.release_step(crate::object::RELEASE_UNITS) {
            return SweepStep::More;
        }
        let budget = budget.max(1);
        let mut units = 0usize;
        while units < budget {
            match self.stage {
                Stage::Idle => break,
                Stage::Gather => {
                    let Some(i) = self.next_gather(cx) else {
                        self.own = self.built;
                        self.cur = self.own;
                        self.stage = Stage::Subtract;
                        continue;
                    };
                    units = units.saturating_add(1);
                    self.gather(cx, i);
                }
                Stage::Subtract => {
                    // (a cell whose queue is partway through goes on first)
                    let i = if self.sub_cell != NIL {
                        self.sub_cell
                    } else {
                        let Some(i) = self.next_own(cx) else {
                            self.cur = self.own;
                            self.stage = Stage::Roots;
                            continue;
                        };
                        i
                    };
                    units = units.saturating_add(1);
                    let from = self.sub_from.take();
                    self.sub_from = self.subtract(cx, i, from);
                    self.sub_cell = if self.sub_from.is_some() { i } else { NIL };
                }
                Stage::Roots => {
                    let Some(i) = self.next_own(cx) else {
                        // (the flood begins with the next slice: a point the tests can put an operation at, its roots taken and nothing followed)
                        self.stage = Stage::Flood;
                        break;
                    };
                    units = units.saturating_add(1);
                    self.root(cx, i);
                }
                Stage::Flood => {
                    // (an object whose queue is partway through goes on first)
                    let i = if self.flood_cell != NIL {
                        self.flood_cell
                    } else {
                        if self.work == NIL {
                            self.work = cx.shared().take_greys();
                        }
                        if self.work == NIL {
                            // (the decision: nothing to follow, nothing pushed, no barrier between its look and its push)
                            if !cx.shared().barriers_quiet() {
                                return SweepStep::More;
                            }
                            self.cur = self.own;
                            self.stage = Stage::Free;
                            continue;
                        }
                        let i = self.work;
                        self.work = cx.shared().link(i, Link::Grey);
                        i
                    };
                    units = units.saturating_add(1);
                    let from = self.flood_from.take();
                    self.flood_from = self.follow(cx, i, from);
                    self.flood_cell = if self.flood_from.is_some() { i } else { NIL };
                }
                Stage::Free => {
                    let Some(i) = self.next_own(cx) else {
                        // (a candidate made live since the decision, between two slices of the freeing, is on the barrier's stack: IF1's one way, a
                        // weak link made strong (a thread's or a process's own object put in the kernel's table), whose object holds no queue. The
                        // stack is followed and emptied before the pass ends, so the next pass finds none of this one's, and the freeing looks again;
                        // the doom skips it, its mark being live)
                        if !cx.shared().barriers_quiet() {
                            self.stage = Stage::Flood;
                            continue;
                        }
                        self.stage = Stage::Idle;
                        cx.shared().inflight_end(self.freed);
                        return SweepStep::Done(self.freed);
                    };
                    units = units.saturating_add(1);
                    self.free_one(cx, i);
                }
            }
        }
        SweepStep::More
    }

    /// The freeing of cell `i`: doomed when it is still a candidate of this pass (its own function: `step`'s frame stays under the stack bound).
    #[inline(never)]
    fn free_one<T: Object>(&mut self, cx: &mut Cx<'_, T>, i: u32) {
        if cx.shared().cells().mark(i) == self.epoch | CAND
            && cx.doom_candidate(i, self.epoch).is_some()
        {
            self.freed = self.freed.saturating_add(1);
        }
    }

    /// The next cell of the gather's inputs (the shared list's first, then the last pass's own list), taken off its list.
    fn next_gather<T: Object>(&mut self, cx: &Cx<'_, T>) -> Option<u32> {
        let s = cx.shared();
        if self.from_new != NIL {
            let i = self.from_new;
            self.from_new = s.link(i, Link::Infl);
            return Some(i);
        }
        if self.from_old != NIL {
            let i = self.from_old;
            self.from_old = s.link(i, Link::Infl);
            return Some(i);
        }
        None
    }

    /// The next cell of the own list from the cursor.
    fn next_own<T: Object>(&mut self, cx: &Cx<'_, T>) -> Option<u32> {
        if self.cur == NIL {
            return None;
        }
        let i = self.cur;
        self.cur = cx.shared().link(i, Link::Infl);
        Some(i)
    }

    /// The gather of cell `i` (this pass owns it: it is `LISTED` and on one of the inputs): kept on the own list while its count is above zero (else
    /// let go: its `LISTED` cleared, and taken back if a writer raised the count meanwhile and did not push it), and marked a candidate when every
    /// reference of its object is in flight.
    fn gather<T: Object>(&mut self, cx: &Cx<'_, T>, i: u32) {
        let s = cx.shared();
        let keep = crate::object::aux_do(cx.shared().cells(), i, |a| {
            if a.infl.load(SeqCst) & INFL_COUNT != 0 {
                return true;
            }
            a.infl.fetch_and(!LISTED, SeqCst);
            // (a writer that raised the count after the clear either set LISTED itself, and pushed the cell, or finds it set by this take-back)
            a.infl.load(SeqCst) & INFL_COUNT != 0 && a.infl.fetch_or(LISTED, SeqCst) & LISTED == 0
        })
        .unwrap_or(false);
        if !keep {
            return;
        }
        s.set_link(i, Link::Infl, self.built);
        self.built = i;
        let epoch = self.epoch;
        let shared = cx.shared();
        let cells = shared.cells();
        // (under the object's lock: its count of references, and the in-flight count, which a take-out lowers before its barrier)
        let marked = at_in(cells, i, |slot| {
            slot.obj.as_ref()?;
            let refs = slot.refs();
            let infl = crate::object::aux_do(cells, i, |a| a.infl.load(SeqCst) & INFL_COUNT)?;
            if infl == 0 || refs != infl {
                return None;
            }
            let m = cells.mark(i);
            if m == epoch || m == epoch | CAND {
                return None;
            }
            if !cells.cas_mark(i, m, epoch | CAND) {
                return None;
            }
            shared.mark_replaced(m);
            crate::object::aux_do(cells, i, |a| a.gc.store(refs, SeqCst));
            Some(())
        })
        .flatten();
        if marked.is_some() {
            self.cands = self.cands.saturating_add(1);
        }
    }

    /// Is `r` (an id from a queue) a live candidate of this pass now?
    fn is_cand<T: Object>(cx: &Cx<'_, T>, r: crate::object::ObjId, cand: u64) -> bool {
        cx.shared().cells().published(r.index()) == Some(r.gen())
            && cx.shared().cells().mark(r.index()) == cand
    }

    /// The subtract of cell `i`, one slice of its queue (`Object::held_slice`, from where the last stopped): if it holds a candidate, each entry of the slice that
    /// names a candidate takes one from that candidate's trial count. Where the next slice resumes (`None`: the cell is done).
    ///
    /// **A queue that changes between slices loses nothing (IPK4, INVARIANTS SW1):** a message put on it after the pass began named its handles' objects to the
    /// write barrier at its send (`Shared::shade`: a candidate it names is live), and a message taken out was shaded at the read; so an entry that the cursor
    /// passes before or after it changes is for an object that is live either way, and the trial count of one that is not is lowered once for each entry that stays.
    fn subtract<T: Object>(&mut self, cx: &Cx<'_, T>, i: u32, from: Option<u64>) -> Option<u64> {
        let cand = self.epoch | CAND;
        if cx.shared().cells().mark(i) != cand {
            return None;
        }
        let shared = cx.shared();
        let cells = shared.cells();
        let mut next = None;
        let mut looked = 0usize;
        at_in(cx.shared().cells(), i, |slot| {
            let Some(o) = slot.obj.as_ref() else { return };
            (looked, next) = o.held_slice(from, &mut |r| {
                if Self::is_cand(cx, r, cand) {
                    crate::object::aux_do(cells, r.index(), |a| {
                        let g = a.gc.load(SeqCst);
                        a.gc.store(g.saturating_sub(1), SeqCst);
                    });
                }
            });
        });
        shared.held_visits_add(looked as u64);
        next
    }

    /// The roots stage for cell `i`: a candidate with a reference from outside the candidates' queues is made live and pushed.
    fn root<T: Object>(&mut self, cx: &Cx<'_, T>, i: u32) {
        let cand = self.epoch | CAND;
        if cx.shared().cells().mark(i) != cand {
            return;
        }
        let gc = crate::object::aux_do(cx.shared().cells(), i, |a| a.gc.load(SeqCst)).unwrap_or(0);
        if gc > 0 && cx.shared().cells().cas_mark(i, cand, self.epoch) {
            self.push(cx, i);
        }
    }

    /// Push `i` (made live by this pass's compare-and-swap) on the pass's list of objects to follow.
    fn push<T: Object>(&mut self, cx: &Cx<'_, T>, i: u32) {
        cx.shared().set_link(i, Link::Grey, self.work);
        self.work = i;
    }

    /// The flood from live object `i`, one slice of its queue: each candidate the slice names is made live and pushed. Where the next slice resumes (`None`: done).
    /// A queue that changes between slices loses nothing, as for [`Pass::subtract`].
    fn follow<T: Object>(&mut self, cx: &Cx<'_, T>, i: u32, from: Option<u64>) -> Option<u64> {
        let cand = self.epoch | CAND;
        let epoch = self.epoch;
        let shared = cx.shared();
        let cells = shared.cells();
        let mut found: u32 = NIL;
        let mut next = None;
        let mut looked = 0usize;
        at_in(cx.shared().cells(), i, |slot| {
            let Some(o) = slot.obj.as_ref() else { return };
            (looked, next) = o.held_slice(from, &mut |r| {
                if Self::is_cand(cx, r, cand) && cells.cas_mark(r.index(), cand, epoch) {
                    // (the swap's winner pushes: a chain through `glink`, joined to the work list below)
                    cx.shared().set_link(r.index(), Link::Grey, found);
                    found = r.index();
                }
            });
        });
        shared.held_visits_add(looked as u64);
        while found != NIL {
            let next = cx.shared().link(found, Link::Grey);
            self.push(cx, found);
            found = next;
        }
        next
    }
}
