//! A cell for the **host tests' one thread of control** (TTB3): a `RefCell` that may be named in a `Sync` type. The syscall layer's host directory of thread parts
//! (`ksys::part::HostParts`) is a map that its callers read through shared borrows nested inside each other (a part's lock is held while the directory is asked
//! about another thread), which a lock would deadlock on, and that is changed only between those reads. The kernel never uses it.

use core::cell::{Ref, RefCell, RefMut};

/// A `RefCell` that is `Sync`. Sound only while one thread of control uses it (the host tests' worlds); `ksys::part::HostParts` is its only user.
pub struct Single<T>(RefCell<T>);

// SAFETY: used only by the host tests' directory, whose worlds run one thread of control at a time (a test's own thread); the kernel has its own directory and
// never builds one (`UserState::with_cells` is given its directory, `UserState::new` makes the host's). The borrow flag is not atomic, so two threads using it at once would be a data race: the type is for that one use.
unsafe impl<T: Send> Sync for Single<T> {}

impl<T> Single<T> {
    pub const fn new(v: T) -> Single<T> {
        Single(RefCell::new(v))
    }
    pub fn borrow(&self) -> Ref<'_, T> {
        self.0.borrow()
    }
    pub fn borrow_mut(&self) -> RefMut<'_, T> {
        self.0.borrow_mut()
    }
}
