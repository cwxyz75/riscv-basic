//! The `AS` locks a syscall takes (L17, SCHED-SMP-SPEC 3.3 and its amendment of 2026-12-04 (a), KERNEL-V1-SPEC 4.5): the address spaces it
//! touches, locked in ascending process order **before** the memory locks (`vmofam::Session`), because `AS` comes first in the order. A call that
//! names a process resolves its handle(s) first (`ksys::call_spaces`, under the object lock and before any `AS`) and locks only the spaces that
//! names: one, or a pair (T335 slice B). The pure code under them reaches a space through the holds (`ksys::Spaces`, handed to it in `PCtx`).
//!
//! While the big lock is held nothing else needs a process's address space except a page fault on another hart (L17 part c), which takes the
//! one lock and nothing else of the big lock's. A syscall never sleeps with these held: they are dropped (the value goes out of scope) before
//! any wait, as the memory locks are.

use super::*;

/// The vector `AsLocks::all` fills, made once at boot with room for the most processes there can be (`AS_HELD_MOST`), so that taking every address
/// space allocates nothing and cannot fail (KT9, T246: the copy-on-write sync after every call needs it). The big lock is held whenever it is taken or
/// put back, so there is one user at a time.
struct Scratch(core::cell::UnsafeCell<Vec<ksys::Held>>);

// SAFETY: touched only with the big (object) lock held (`AsLocks::all` and `Drop` run inside `locked_state` or `with_state`), so no two harts use it at
// once; a held address space is released by the hart that took it, before the lock is. An `AsLocks` is always a local of such a closure, dropped inside it, and never
// returned, stored or held across a sleep (KT14: that is what keeps `Drop`'s put-back inside the lock).
unsafe impl Sync for Scratch {}

static SCRATCH: Scratch = Scratch(core::cell::UnsafeCell::new(Vec::new()));

/// Make the scratch (once, at boot; an allocation failure there is a boot failure by design).
pub fn reserve_scratch() {
    // SAFETY: boot, one hart running, nothing holds the scratch.
    let v = unsafe { &mut *SCRATCH.0.get() };
    v.reserve_exact(kcore::limits::AS_HELD_MOST);
}

/// Take the scratch out (an empty vector, with no room, when it is already out: the caller then reserves with a fallible call).
fn take_scratch() -> Vec<ksys::Held> {
    // SAFETY: the big lock is held, see `Scratch`.
    core::mem::take(unsafe { &mut *SCRATCH.0.get() })
}

/// Put the (empty) vector back, keeping the larger room.
fn put_scratch(v: Vec<ksys::Held>) {
    // SAFETY: the big lock is held, see `Scratch`.
    let slot = unsafe { &mut *SCRATCH.0.get() };
    if v.capacity() >= slot.capacity() {
        *slot = v;
    }
}

/// Address spaces held until this is dropped (released last taken first, the order the checker and the saved interrupt state expect): a
/// `ksys::Spaces`, whose vector (every space: `AsLocks::all`) is the boot-time scratch, put back on the drop. One or two spaces are held inline (no
/// allocation: every call that names a process).
pub(super) struct AsLocks(ksys::Spaces);

impl Drop for AsLocks {
    fn drop(&mut self) {
        put_scratch(self.0.release());
    }
}

impl core::ops::Deref for AsLocks {
    type Target = ksys::Spaces;
    fn deref(&self) -> &ksys::Spaces {
        &self.0
    }
}

impl core::ops::DerefMut for AsLocks {
    fn deref_mut(&mut self) -> &mut ksys::Spaces {
        &mut self.0
    }
}

impl AsLocks {
    /// The address space of process `pid` (nothing when it is absent). The big lock is held. Allocates nothing.
    pub(super) fn one(s: &UserState, pid: u64) -> AsLocks {
        AsLocks(ksys::Spaces::one(&s.procs, pid))
    }

    /// The address spaces of processes `a` and `b`, the lower id first (equal ids take one; an absent process is left out): a call's source and
    /// target (SCHED-SMP-SPEC amendment of 2026-12-04 (a)). The big lock is held. Allocates nothing.
    pub(super) fn pair(s: &UserState, a: u64, b: u64) -> AsLocks {
        AsLocks(ksys::Spaces::pair(&s.procs, a, b))
    }

    /// No address space (a call that touches none).
    pub(super) fn none() -> AsLocks {
        AsLocks(ksys::Spaces::none())
    }

    /// The spaces `need` names (`ksys::call_spaces`: the call's handles resolved first). `NoMemory` only for every space (`AsLocks::all`).
    pub(super) fn need(s: &UserState, need: ksys::SpaceNeed) -> Result<AsLocks, Status> {
        Ok(match need {
            ksys::SpaceNeed::None => AsLocks::none(),
            ksys::SpaceNeed::One(p) => AsLocks::one(s, p),
            ksys::SpaceNeed::Pair(a, b) => AsLocks::pair(s, a, b),
            ksys::SpaceNeed::Every => AsLocks::all(s)?,
        })
    }

    /// The spaces the section of call `n` that resolves its handles holds (`ksys::call_spaces`, resolved now: the big lock is held and no `AS`).
    pub(super) fn of_call(
        s: &UserState,
        me: u64,
        n: usize,
        a: &[u64; 6],
    ) -> Result<AsLocks, Status> {
        AsLocks::need(s, ksys::call_spaces(&s.objs, &s.procs, me, n, a))
    }

    /// Every process's address space, ascending: only for the calls T335 has not yet moved (a SNAPSHOT's write-protect, a pager's supply and
    /// writeback, a shared PI futex's owner, the copy-on-write sync: slices C to E); they walk every space. `NoMemory` when the list cannot be made.
    pub(super) fn all(s: &UserState) -> Result<AsLocks, Status> {
        match ksys::Spaces::every_in(&s.procs, take_scratch()) {
            Ok(sp) => Ok(AsLocks(sp)),
            Err(many) => {
                put_scratch(many);
                Err(Status::NoMemory)
            }
        }
    }
}

/// The hooks the `AS` lock runs on: this machine's interrupt state, hart number, spin watchdog and order checker.
pub fn install_hooks() {
    use klock::Machine as _;
    fn acquired(c: klock::Class, i: u32) {
        crate::bkl::Machine::acquired(c, i)
    }
    static HOOKS: klock::aslock::Hooks = klock::aslock::Hooks {
        irq_save: crate::bkl::Machine::irq_save,
        irq_restore: crate::bkl::Machine::irq_restore,
        hart: crate::bkl::Machine::hart,
        relax: crate::bkl::Machine::relax,
        acquired,
        released: crate::bkl::Machine::released,
    };
    klock::aslock::install(&HOOKS);
}
