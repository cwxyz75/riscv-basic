//! A value one hart owns (T255, from the PR 351 review of the per-hart frame caches): touched only by its owning hart with interrupts off, with
//! one number of it mirrored in an atomic that any hart may read (the frame ledger's audit and the leak oracles count every hart's cached frames).
//! The kernel's `PerHart` record holds its frame cache in one; here it is generic and host-tested, so Miri sees the `UnsafeCell` and the mirror.
//!
//! The mirror is stored after `f` has run, with the value still exclusively the caller's: a reader on another hart sees the number before or
//! after a whole operation, never a torn one, and never a reference to the value itself.

use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicUsize, Ordering};

/// The number of a value that other harts may read ([`OwnerCell::mirror`]).
pub trait Mirrored {
    fn mirror(&self) -> usize;
}

impl Mirrored for kcore::fcache::FrameCache {
    /// The frames the cache holds (free, but only for its own hart).
    fn mirror(&self) -> usize {
        self.len()
    }
}

impl Mirrored for kcore::runcache::RunCache {
    /// The frames the cached runs hold (the heap's: charged and counted in its runs, not free).
    fn mirror(&self) -> usize {
        self.frames()
    }
}

impl Mirrored for kcore::slotcache::SlotCache {
    /// The slots the cache holds (free and mapped, on no list of the slot set).
    fn mirror(&self) -> usize {
        self.len()
    }
}

impl Mirrored for rngcore::hart::HartRng {
    /// The bytes given since the last rekey.
    fn mirror(&self) -> usize {
        usize::try_from(self.since_rekey()).unwrap_or(usize::MAX)
    }
}

/// See the module comment.
pub struct OwnerCell<T> {
    value: UnsafeCell<T>,
    mirror: AtomicUsize,
}

// SAFETY: `value` is reached only through `with`, whose contract is that the one owning hart calls it with interrupts off (so no two `&mut` to it
// exist at once: no other hart calls it, and nothing on this hart re-enters it); `mirror` is atomic. `T: Send` because the owner may be any hart.
unsafe impl<T: Send> Sync for OwnerCell<T> {}

impl<T: Mirrored> OwnerCell<T> {
    /// A cell holding `value`, whose mirror starts at `mirror` (a `const` constructor cannot ask the value; the caller passes what it is).
    pub const fn new(value: T, mirror: usize) -> OwnerCell<T> {
        OwnerCell {
            value: UnsafeCell::new(value),
            mirror: AtomicUsize::new(mirror),
        }
    }

    /// The mirrored number as the last [`OwnerCell::with`] left it (any hart).
    pub fn mirror(&self) -> usize {
        self.mirror.load(Ordering::Relaxed)
    }

    /// Run `f` on the value, then mirror it.
    ///
    /// # Safety
    /// The calling hart must be the cell's owner, with interrupts off, and `f` must not call `with` on the same cell.
    pub unsafe fn with<R>(&self, f: impl FnOnce(&mut T) -> R) -> R {
        // SAFETY: the caller is the only hart that touches the value and cannot be interrupted or re-enter, so this is the only reference.
        let v = unsafe { &mut *self.value.get() };
        let r = f(v);
        self.mirror.store(v.mirror(), Ordering::Relaxed);
        r
    }
}
