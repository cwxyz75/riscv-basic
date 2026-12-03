//! The timer table (OF1, KERNEL-V1-SPEC 3.6 as amended 2026-12-03, SCHED-SMP-SPEC 4.11): the deadlines of the timer objects, each in the queue of one hart.
//!
//! **What a timer is.** A deadline with no thread attached: an absolute time on the monotonic clock (`clock` 0), an optional period, a slack. When it
//! passes, the timer's signal (`abi::signals::SIGNALED`, a level) goes up and stays up until the expiry count is taken (`take`), or the timer is set
//! or cancelled. A periodic timer does not fire again while it is signalled: the periods that pass meanwhile are **counted**, exactly, when the count
//! is taken (`count = floor((now - deadline) / period) + 1`, saturating; CNT1), so a storm of periods is one interrupt, never many.
//!
//! **Where the deadlines wait.** Each hart has a binary heap of the slots homed on it, ordered by *hard* expiry (the deadline plus the slack): the first
//! is when the hart's one-shot hardware timer must fire (`Hints::hard`, which `kernel::thread::program_timer` reads with the scheduler's own next event).
//! At each timer interrupt the hart fires every timer at the top whose *soft* expiry (the deadline) has passed (`expire`), as the scheduler's sleepers
//! do (SCHED-SMP-SPEC 4.11: an interrupt taken for another reason ends every wait that is already due, so waits and timers are coalesced). The table is
//! reached **only under the object lock** (`Registry::timers`): the tick takes the lock only when `Hints::soft` says a timer is due, so a hart with no
//! due timer takes no lock for them and no lock class is added.
//!
//! **What never allocates.** A slot and its entry in every hart's heap are made when the timer is made (`alloc`: the one place that can say NO_MEMORY);
//! after that `set`, `cancel`, `take`, `expire`, `migrate` and `destroy` only move indices inside room that was reserved, so expiry and a hart going
//! offline allocate nothing. (The heaps are indexed: a slot knows its position, so cancel and destroy are O(log n) and a periodic timer is re-queued in place.)
//!
//! **Work per call is bounded** (KW1): `expire` fires at most [`BATCH`] timers and returns; the rest stay due, the hart's hint says "now", and the next
//! interrupt takes the next batch. `migrate` moves a budget of entries.

use crate::chunkvec::ChunkVec;
use crate::object::ObjId;
use crate::sync::{AtomicU64, Ordering};
use abi::status::Status;
use alloc::vec::Vec;

/// The most harts (the hints are arrays of this size).
pub const MAX_HARTS: usize = 64;
/// A time that never comes: an unarmed or already signalled slot's key, and a `timer_set` deadline that disarms.
pub const NEVER: u64 = u64::MAX;
/// The most timers one `expire` fires (KW1: a storm is taken in batches).
pub const BATCH: usize = 16;
/// The most slack a timer takes (as a thread's: SCHED-SMP-SPEC 4.11).
pub const MAX_SLACK: u64 = crate::sched2::MAX_SLACK;
/// The slot of "no slot".
const NO_SLOT: u32 = u32::MAX;

/// What the other harts and the tick may read about a hart's timers **without the object lock**: the soft expiry of the first timer in its heap (the tick
/// asks "is anything due?" with one load) and its hard expiry (what `program_timer` arms the hardware for). Both are [`NEVER`] when nothing is queued. Written
/// under the object lock whenever a heap's first entry changes, **read only as hints**: the lock is taken before anything is believed (a stale `soft` costs a
/// lock taken for nothing; a stale `hard` an interrupt that finds nothing due).
pub struct Hints {
    soft: [AtomicU64; MAX_HARTS],
    hard: [AtomicU64; MAX_HARTS],
}

impl Hints {
    /// Hints for no timers.
    #[cfg(not(any(loom, shuttle)))]
    #[allow(clippy::large_stack_frames, clippy::new_without_default)] // KT13: a const fn that builds a static at compile time
    pub const fn new() -> Hints {
        Hints {
            soft: [const { AtomicU64::new(NEVER) }; MAX_HARTS],
            hard: [const { AtomicU64::new(NEVER) }; MAX_HARTS],
        }
    }
    /// Hints for no timers (the model checkers' atomics are not `const`).
    #[cfg(any(loom, shuttle))]
    pub fn new() -> Hints {
        Hints {
            soft: core::array::from_fn(|_| AtomicU64::new(NEVER)),
            hard: core::array::from_fn(|_| AtomicU64::new(NEVER)),
        }
    }

    /// Is a timer of hart `hart` due at `now`? One load.
    pub fn due(&self, hart: usize, now: u64) -> bool {
        self.soft
            .get(hart)
            .is_some_and(|s| s.load(Ordering::Acquire) <= now)
    }

    /// When hart `hart`'s hardware timer must fire for its timers (`None`: never).
    pub fn hard(&self, hart: usize) -> Option<u64> {
        let h = self.hard.get(hart)?.load(Ordering::Acquire);
        (h != NEVER).then_some(h)
    }
}

/// One timer's record. `live` slots are in exactly one hart's heap, at `pos`; a slot that is unarmed or signalled has key [`NEVER`] and sits where it falls.
#[derive(Clone, Copy)]
struct Slot {
    live: bool,
    /// The object the slot belongs to (bound once, right after the object is made).
    obj: Option<ObjId>,
    /// The deadline is waiting to pass (a one-shot is unarmed from the moment it fires; a periodic timer stays armed).
    armed: bool,
    /// An expiry has been seen and not taken: the signal is up.
    pending: bool,
    clock: u64,
    /// The next expiry not yet counted (soft). For a periodic timer, the first of the periods that `take` has not counted.
    deadline: u64,
    period: u64,
    slack: u64,
    hart: u32,
    pos: u32,
    next_free: u32,
}

impl Slot {
    const EMPTY: Slot = Slot {
        live: false,
        obj: None,
        armed: false,
        pending: false,
        clock: 0,
        deadline: NEVER,
        period: 0,
        slack: 0,
        hart: 0,
        pos: 0,
        next_free: NO_SLOT,
    };

    /// The hard expiry that orders the heap: [`NEVER`] for a slot that is not waiting for its deadline.
    fn key(&self) -> u64 {
        if self.live && self.armed && !self.pending {
            self.deadline.saturating_add(self.slack)
        } else {
            NEVER
        }
    }

    /// The expirations not yet taken at `now` (the count `take` would return).
    fn count_at(&self, now: u64) -> u64 {
        let due = self.pending || (self.armed && self.deadline <= now);
        if !due {
            return 0;
        }
        if self.period == 0 || !self.armed {
            return 1;
        }
        // (a periodic timer: the periods that have started since `deadline`, the first included; a `deadline` still ahead of `now` was fired by a clock that
        // read later than ours, so it counts as the one expiry it is)
        match now.checked_sub(self.deadline) {
            Some(elapsed) => elapsed
                .checked_div(self.period)
                .unwrap_or(0)
                .saturating_add(1),
            None => 1,
        }
    }
}

/// What a timer call needs to know of the machine (read inside the section the call runs in): the monotonic time now, the hart the call runs on, and the
/// timer slack of the calling thread (the default of a new timer, SCHED-SMP-SPEC 4.11).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Env {
    pub now: u64,
    pub hart: usize,
    pub slack: u64,
}

/// The kernel bytes a timer holds beyond its object body, charged to its job with the object (`Object::record_bytes`): its slot and its entry in each hart's
/// queue (at the most harts there can be).
pub const RECORD_BYTES: u64 =
    crate::job::charged_bytes((core::mem::size_of::<Slot>() + 4 * MAX_HARTS) as u64);

/// What `timer_set` asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Spec {
    pub clock: u64,
    /// Absolute nanoseconds; [`NEVER`] disarms.
    pub deadline: u64,
    /// 0 one-shot.
    pub period: u64,
    /// `None`: keep the timer's own slack.
    pub slack: Option<u64>,
}

/// A timer as `object_get_info` shows it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reading {
    pub clock: u64,
    pub deadline: u64,
    pub period: u64,
    pub slack: u64,
    pub armed: bool,
    /// The expirations not yet taken at the time of the reading.
    pub expirations: u64,
}

/// The timers of the machine.
pub struct TimerSet {
    slots: ChunkVec<Slot>,
    free_head: u32,
    /// One heap of slot indices per hart (every live slot is in exactly one, at the position it records).
    heaps: Vec<ChunkVec<u32>>,
    live: usize,
    hints: Option<&'static Hints>,
}

impl Default for TimerSet {
    fn default() -> Self {
        TimerSet::new()
    }
}

fn reserve_to<V>(v: &mut ChunkVec<V>, want: usize) -> Result<(), Status> {
    if v.capacity() < want {
        v.try_reserve(want.saturating_sub(v.len()))
            .map_err(|_| Status::NoMemory)?;
    }
    Ok(())
}

fn key_of(slots: &ChunkVec<Slot>, i: u32) -> (u64, u32) {
    (slots.get(i as usize).map_or(NEVER, Slot::key), i)
}

fn set_pos(slots: &mut ChunkVec<Slot>, i: u32, pos: usize) {
    if let Some(s) = slots.get_mut(i as usize) {
        s.pos = u32::try_from(pos).unwrap_or(u32::MAX);
    }
}

/// Swap two heap positions and record the new positions in the slots.
fn swap_entries(heap: &mut ChunkVec<u32>, slots: &mut ChunkVec<Slot>, a: usize, b: usize) {
    let (Some(&x), Some(&y)) = (heap.get(a), heap.get(b)) else {
        return;
    };
    heap.swap(a, b);
    set_pos(slots, x, b);
    set_pos(slots, y, a);
}

fn sift_up(heap: &mut ChunkVec<u32>, slots: &mut ChunkVec<Slot>, mut pos: usize) {
    while pos > 0 {
        let parent = pos.saturating_sub(1) / 2;
        let (Some(&x), Some(&p)) = (heap.get(pos), heap.get(parent)) else {
            return;
        };
        if key_of(slots, x) < key_of(slots, p) {
            swap_entries(heap, slots, pos, parent);
            pos = parent;
        } else {
            return;
        }
    }
}

fn sift_down(heap: &mut ChunkVec<u32>, slots: &mut ChunkVec<Slot>, mut pos: usize) {
    let n = heap.len();
    loop {
        let l = pos.saturating_mul(2).saturating_add(1);
        if l >= n {
            return;
        }
        let r = l.saturating_add(1);
        let mut m = l;
        if let (true, Some(&rr), Some(&ll)) = (r < n, heap.get(r), heap.get(l)) {
            if key_of(slots, rr) < key_of(slots, ll) {
                m = r;
            }
        }
        let (Some(&mm), Some(&pp)) = (heap.get(m), heap.get(pos)) else {
            return;
        };
        if key_of(slots, mm) < key_of(slots, pp) {
            swap_entries(heap, slots, pos, m);
            pos = m;
        } else {
            return;
        }
    }
}

/// Put slot `i` in the heap (room was reserved).
fn heap_push(heap: &mut ChunkVec<u32>, slots: &mut ChunkVec<Slot>, i: u32) {
    debug_assert!(heap.len() < heap.capacity(), "a timer heap with no room");
    let pos = heap.len();
    heap.push(i);
    set_pos(slots, i, pos);
    sift_up(heap, slots, pos);
}

/// Take the entry at `pos` out of the heap.
fn heap_remove(heap: &mut ChunkVec<u32>, slots: &mut ChunkVec<Slot>, pos: usize) {
    let Some(last) = heap.len().checked_sub(1) else {
        return;
    };
    if pos > last {
        return;
    }
    heap.swap(pos, last);
    let gone = heap.pop();
    if pos != last {
        if let Some(&moved) = heap.get(pos) {
            set_pos(slots, moved, pos);
            sift_up(heap, slots, pos);
            // (the entry may have gone up; whatever is at `pos` now goes down if it must)
            sift_down(heap, slots, pos);
        }
    }
    let _ = gone;
}

impl TimerSet {
    /// An empty table for one hart (`set_harts` says how many there are).
    pub fn new() -> TimerSet {
        let heaps = alloc::vec![ChunkVec::new()];
        TimerSet {
            slots: ChunkVec::new(),
            free_head: NO_SLOT,
            heaps,
            live: 0,
            hints: None,
        }
    }

    /// Give the table the cells its heaps' first entries are published in (the kernel, once, at boot; the tests leak one).
    pub fn set_hints(&mut self, hints: &'static Hints) {
        self.hints = Some(hints);
        for h in 0..self.heaps.len() {
            self.publish(h);
        }
    }

    /// The table serves `harts` harts (at least 1, at most [`MAX_HARTS`]): called when the machine's hart count is known, before timers are made (a count
    /// that grows later makes room for the timers that exist). NO_MEMORY if the heaps cannot grow; nothing changes then.
    pub fn set_harts(&mut self, harts: usize) -> Result<(), Status> {
        let harts = harts.clamp(1, MAX_HARTS);
        let live = self.live;
        let mut add = Vec::new();
        while self.heaps.len().saturating_add(add.len()) < harts {
            let mut h = ChunkVec::new();
            reserve_to(&mut h, live)?;
            add.try_reserve(1).map_err(|_| Status::NoMemory)?;
            add.push(h);
        }
        if add.is_empty() {
            return Ok(());
        }
        self.heaps
            .try_reserve(add.len())
            .map_err(|_| Status::NoMemory)?;
        self.heaps.append(&mut add);
        Ok(())
    }

    /// The harts the table serves.
    pub fn harts(&self) -> usize {
        self.heaps.len()
    }

    /// Timers that exist.
    pub fn live(&self) -> usize {
        self.live
    }

    fn hart_ix(&self, hart: usize) -> usize {
        if hart < self.heaps.len() {
            hart
        } else {
            0
        }
    }

    /// Publish what hart `h`'s heap shows at its top.
    fn publish(&self, h: usize) {
        let Some(hints) = self.hints else { return };
        let top = self
            .heaps
            .get(h)
            .and_then(|heap| heap.first())
            .and_then(|&i| self.slots.get(i as usize));
        let (soft, hard) = match top {
            Some(s) if s.key() != NEVER => (s.deadline, s.key()),
            _ => (NEVER, NEVER),
        };
        if let (Some(a), Some(b)) = (hints.soft.get(h), hints.hard.get(h)) {
            a.store(soft, Ordering::Release);
            b.store(hard, Ordering::Release);
        }
    }

    /// Make a timer: a slot, homed on `hart`, with `slack`, unarmed. The one call that allocates: room is made for the slot and for its entry in **every**
    /// hart's heap (a timer moves to the hart that arms it, and off a hart that goes offline, without allocating). NO_MEMORY, with nothing changed (what
    /// was reserved stays as room), when it cannot.
    pub fn alloc(&mut self, hart: usize, slack: u64) -> Result<u32, Status> {
        let want = self.live.saturating_add(1);
        for heap in &mut self.heaps {
            reserve_to(heap, want)?;
        }
        let idx = if self.free_head != NO_SLOT {
            self.free_head
        } else {
            self.slots.try_reserve(1).map_err(|_| Status::NoMemory)?;
            let i = u32::try_from(self.slots.len()).map_err(|_| Status::NoMemory)?;
            if i == NO_SLOT {
                return Err(Status::NoMemory);
            }
            self.slots.push(Slot::EMPTY);
            i
        };
        let h = self.hart_ix(hart);
        let Some(s) = self.slots.get_mut(idx as usize) else {
            return Err(Status::NoMemory);
        };
        if self.free_head == idx {
            self.free_head = s.next_free;
        }
        *s = Slot {
            live: true,
            slack: slack.min(MAX_SLACK),
            hart: h as u32,
            ..Slot::EMPTY
        };
        self.live = want;
        if let Some(heap) = self.heaps.get_mut(h) {
            heap_push(heap, &mut self.slots, idx);
        }
        Ok(idx)
    }

    /// Bind the slot to its object (the object is made right after `alloc`; an expiry names it).
    pub fn bind(&mut self, slot: u32, obj: ObjId) {
        if let Some(s) = self.slots.get_mut(slot as usize) {
            s.obj = Some(obj);
        }
    }

    /// Destroy the timer: it leaves its heap and its slot is free. Nothing allocates. A slot that is not live is left alone.
    pub fn destroy(&mut self, slot: u32) {
        let Some(s) = self.slots.get(slot as usize).copied() else {
            return;
        };
        if !s.live {
            return;
        }
        let h = self.hart_ix(s.hart as usize);
        if let Some(heap) = self.heaps.get_mut(h) {
            heap_remove(heap, &mut self.slots, s.pos as usize);
        }
        let head = self.free_head;
        if let Some(s) = self.slots.get_mut(slot as usize) {
            *s = Slot {
                next_free: head,
                ..Slot::EMPTY
            };
        }
        self.free_head = slot;
        self.live = self.live.saturating_sub(1);
        self.publish(h);
    }

    /// Re-key slot `slot` in its heap after its key changed.
    fn requeue(&mut self, slot: u32) {
        let Some(s) = self.slots.get(slot as usize) else {
            return;
        };
        let (h, pos) = (self.hart_ix(s.hart as usize), s.pos as usize);
        if let Some(heap) = self.heaps.get_mut(h) {
            sift_up(heap, &mut self.slots, pos);
            // (the slot may have gone up; wherever it is now it goes down if it must)
            let at = self
                .slots
                .get(slot as usize)
                .map_or(pos, |s| s.pos as usize);
            sift_down(heap, &mut self.slots, at);
        }
        self.publish(h);
    }

    /// The slot's expiry has been seen: signal up; a one-shot is no longer armed.
    fn fire(&mut self, slot: u32) {
        if let Some(s) = self.slots.get_mut(slot as usize) {
            s.pending = true;
            if s.period == 0 {
                s.armed = false;
            }
        }
        self.requeue(slot);
    }

    /// Does `slot` name a live timer?
    pub fn is_live(&self, slot: u32) -> bool {
        self.slots.get(slot as usize).is_some_and(|s| s.live)
    }

    /// Is the signal of the timer up (an expiry seen and not taken)?
    pub fn signaled(&self, slot: u32) -> bool {
        self.slots.get(slot as usize).is_some_and(|s| s.pending)
    }

    /// Move the slot to `hart`'s heap (room was reserved by `alloc` in every heap).
    fn rehome(&mut self, slot: u32, hart: usize) {
        let Some(s) = self.slots.get(slot as usize).copied() else {
            return;
        };
        let to = self.hart_ix(hart);
        let from = self.hart_ix(s.hart as usize);
        if to == from {
            return;
        }
        if let Some(heap) = self.heaps.get_mut(from) {
            heap_remove(heap, &mut self.slots, s.pos as usize);
        }
        if let Some(s) = self.slots.get_mut(slot as usize) {
            s.hart = to as u32;
        }
        if let Some(heap) = self.heaps.get_mut(to) {
            heap_push(heap, &mut self.slots, slot);
        }
        self.publish(from);
        self.publish(to);
    }

    /// `timer_set`: replace whatever the timer was doing, in one step: the signal and the count are cleared, the new deadline and period are armed on `hart`
    /// (a deadline at or before `now` fires at once). Returns whether the signal changed (it was up and is down, or it is up now).
    pub fn set(&mut self, slot: u32, hart: usize, now: u64, spec: Spec) -> bool {
        let Some(before) = self.slots.get(slot as usize).map(|s| s.pending) else {
            return false;
        };
        if let Some(s) = self.slots.get_mut(slot as usize) {
            s.clock = spec.clock;
            s.deadline = spec.deadline;
            s.period = spec.period;
            if let Some(sl) = spec.slack {
                s.slack = sl.min(MAX_SLACK);
            }
            s.armed = spec.deadline != NEVER;
            s.pending = false;
        }
        self.rehome(slot, hart);
        self.requeue(slot);
        let due = self
            .slots
            .get(slot as usize)
            .is_some_and(|s| s.armed && s.deadline <= now);
        if due {
            self.fire(slot);
        }
        before || due
    }

    /// `timer_cancel`: disarm, clear the signal and the count. Returns whether the signal changed.
    pub fn cancel(&mut self, slot: u32) -> bool {
        let Some(s) = self.slots.get_mut(slot as usize) else {
            return false;
        };
        let was = s.pending;
        s.armed = false;
        s.pending = false;
        self.requeue(slot);
        was
    }

    /// The take call: the expirations since the last set or take, at `now`; they are cleared (the signal goes down), and a periodic timer's deadline moves
    /// past them. Returns the count and whether the signal changed.
    pub fn take(&mut self, slot: u32, now: u64) -> (u64, bool) {
        let hart = self.hart_of(slot).unwrap_or(0);
        self.take_on(slot, hart, now)
    }

    /// `take`, by a caller on `hart`: a periodic timer that stays armed is re-homed there, so that the hart that runs the call (and re-arms its hardware timer
    /// after it) is the one that fires the next period, whichever hart armed the timer before.
    pub fn take_on(&mut self, slot: u32, hart: usize, now: u64) -> (u64, bool) {
        let Some(s) = self.slots.get(slot as usize).copied() else {
            return (0, false);
        };
        let n = s.count_at(now);
        if n == 0 {
            return (0, false);
        }
        if let Some(s) = self.slots.get_mut(slot as usize) {
            s.pending = false;
            if s.period == 0 || !s.armed {
                s.armed = false;
            } else {
                let next = s.deadline.saturating_add(n.saturating_mul(s.period));
                s.deadline = next;
                if next == NEVER {
                    s.armed = false;
                }
            }
        }
        if self.slots.get(slot as usize).is_some_and(|t| t.armed) {
            self.rehome(slot, hart);
        }
        self.requeue(slot);
        (n, s.pending)
    }

    /// What `object_get_info` shows of the timer at `now`.
    pub fn reading(&self, slot: u32, now: u64) -> Option<Reading> {
        let s = self.slots.get(slot as usize).filter(|s| s.live)?;
        Some(Reading {
            clock: s.clock,
            deadline: s.deadline,
            period: s.period,
            slack: s.slack,
            armed: s.armed,
            expirations: s.count_at(now),
        })
    }

    /// The timer interrupt of hart `hart` at `now`: fire the timers at the top of its heap whose deadline has passed (the soft expiry; the heap is ordered
    /// by the hard one, so a timer behind an earlier hard expiry waits for its own turn, as Linux's hrtimers do), at most `out.len()` (KW1), and name their
    /// objects in `out`. Returns how many. Allocates nothing.
    pub fn expire(&mut self, hart: usize, now: u64, out: &mut [Option<ObjId>]) -> usize {
        let h = self.hart_ix(hart);
        let mut n = 0;
        while n < out.len() {
            let Some(&top) = self.heaps.get(h).and_then(|heap| heap.first()) else {
                break;
            };
            let Some(s) = self.slots.get(top as usize).copied() else {
                break;
            };
            if s.key() == NEVER || s.deadline > now {
                break;
            }
            self.fire(top);
            if let (Some(o), Some(obj)) = (out.get_mut(n), s.obj) {
                *o = Some(obj);
                n = n.saturating_add(1);
            }
        }
        self.publish(h);
        n
    }

    /// Move up to `budget` timers from hart `from`'s heap to `to`'s (a hart going offline, PM1). Returns how many are left on `from`. Allocates nothing.
    pub fn migrate(&mut self, from: usize, to: usize, budget: usize) -> usize {
        let (f, t) = (self.hart_ix(from), self.hart_ix(to));
        if f == t {
            return self.heaps.get(f).map_or(0, ChunkVec::len);
        }
        for _ in 0..budget {
            let Some(&last) = self.heaps.get(f).and_then(|heap| heap.last()) else {
                break;
            };
            self.rehome_one(last, f, t);
        }
        self.publish(f);
        self.publish(t);
        self.heaps.get(f).map_or(0, ChunkVec::len)
    }

    fn rehome_one(&mut self, slot: u32, from: usize, to: usize) {
        let Some(pos) = self.slots.get(slot as usize).map(|s| s.pos as usize) else {
            return;
        };
        if let Some(heap) = self.heaps.get_mut(from) {
            heap_remove(heap, &mut self.slots, pos);
        }
        if let Some(s) = self.slots.get_mut(slot as usize) {
            s.hart = to as u32;
        }
        if let Some(heap) = self.heaps.get_mut(to) {
            heap_push(heap, &mut self.slots, slot);
        }
    }

    /// The timers homed on `hart`.
    pub fn homed(&self, hart: usize) -> usize {
        self.heaps.get(hart).map_or(0, ChunkVec::len)
    }

    /// The hard expiry of the first timer on `hart` (`None`: never): what its hardware timer must fire for.
    pub fn next_hard(&self, hart: usize) -> Option<u64> {
        let &top = self.heaps.get(hart)?.first()?;
        let k = self.slots.get(top as usize)?.key();
        (k != NEVER).then_some(k)
    }

    /// The hart a timer is homed on.
    pub fn hart_of(&self, slot: u32) -> Option<usize> {
        self.slots
            .get(slot as usize)
            .filter(|s| s.live)
            .map(|s| s.hart as usize)
    }

    /// The invariants (the tests and the kernel's debug audit): every live slot is in exactly one heap at the position it records, each heap is ordered,
    /// the free list holds exactly the slots that are not live, the live count is right and the hints show the tops.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: counts of the entries of one table
    #[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under (the tests' oracle, not called by the kernel)
    pub fn audit(&self) -> Result<(), alloc::string::String> {
        use alloc::format;
        let mut seen = 0usize;
        for (h, heap) in self.heaps.iter().enumerate() {
            for (p, &i) in heap.iter().enumerate() {
                let s = self
                    .slots
                    .get(i as usize)
                    .ok_or_else(|| format!("heap {h} names slot {i}, which is not there"))?;
                if !s.live || s.hart as usize != h || s.pos as usize != p {
                    return Err(format!(
                        "heap {h} position {p}: slot {i} records pos {} hart {} live {}",
                        s.pos, s.hart, s.live
                    ));
                }
                if p > 0 {
                    let parent = heap.get((p - 1) / 2).copied().unwrap_or(i);
                    if key_of(&self.slots, i) < key_of(&self.slots, parent) {
                        return Err(format!(
                            "heap {h}: slot {i} is below a parent that is later"
                        ));
                    }
                }
                seen += 1;
            }
        }
        let live = self.slots.iter().filter(|s| s.live).count();
        if seen != live || live != self.live {
            return Err(format!(
                "{seen} slots in heaps, {live} live, count says {}",
                self.live
            ));
        }
        let mut free = 0usize;
        let mut at = self.free_head;
        while at != NO_SLOT {
            let s = self
                .slots
                .get(at as usize)
                .ok_or_else(|| format!("the free list names slot {at}"))?;
            if s.live {
                return Err(format!("the free list holds live slot {at}"));
            }
            free += 1;
            at = s.next_free;
            if free > self.slots.len() {
                return Err("the free list loops".into());
            }
        }
        if free + live != self.slots.len() {
            return Err(format!(
                "{free} free and {live} live of {} slots",
                self.slots.len()
            ));
        }
        if let Some(hints) = self.hints {
            for h in 0..self.heaps.len() {
                let top = self
                    .heaps
                    .get(h)
                    .and_then(|heap| heap.first())
                    .and_then(|&i| self.slots.get(i as usize));
                let (soft, hard) = match top {
                    Some(s) if s.key() != NEVER => (s.deadline, s.key()),
                    _ => (NEVER, NEVER),
                };
                let got = (
                    hints.soft.get(h).map(|a| a.load(Ordering::Acquire)),
                    hints.hard.get(h).map(|a| a.load(Ordering::Acquire)),
                );
                if got != (Some(soft), Some(hard)) {
                    return Err(format!(
                        "hart {h}: hints {got:?}, the heap shows {soft} {hard}"
                    ));
                }
            }
        }
        Ok(())
    }
}
