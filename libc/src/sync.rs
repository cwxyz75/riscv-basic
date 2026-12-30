//! The C library's own locks: [`rt::sync::Mutex`] with what signals need of them (SGN2). A thread holds a count of them in its thread block: no
//! handler runs while it is above zero (a handler that called the library, or left by `longjmp`, would meet the lock held), and a debug build
//! panics when one is taken outside a library entry (`sig::enter`), which is how an entry that was missed shows itself.

use core::sync::atomic::Ordering;

pub struct Mutex<T>(rt::sync::Mutex<T>);

pub struct MutexGuard<'a, T>(rt::sync::MutexGuard<'a, T>);

/// Count a lock the thread holds, or is about to wait for: no handler runs on it until [`given`].
#[track_caller]
pub(crate) fn taken() {
    let me = crate::sig::me();
    // (a thread with no thread block runs no handler, and cannot be asked: a thread past `tls::set_current(None)` on its way out among them)
    debug_assert!(
        rt::tls::current().is_none() || me.depth.load(Ordering::Relaxed) > 0,
        "a C library lock is taken outside an entry (sig::enter)"
    );
    me.held.fetch_add(1, Ordering::Relaxed);
}

pub(crate) fn given() {
    crate::sig::me().held.fetch_sub(1, Ordering::Relaxed);
}

impl<T> Mutex<T> {
    pub const fn new(v: T) -> Self {
        Mutex(rt::sync::Mutex::new(v))
    }

    pub fn get_mut(&mut self) -> &mut T {
        self.0.get_mut()
    }

    #[track_caller]
    pub fn lock(&self) -> MutexGuard<'_, T> {
        taken();
        MutexGuard(self.0.lock())
    }

    /// The lock if it is free now.
    #[track_caller]
    pub fn try_lock(&self) -> Option<MutexGuard<'_, T>> {
        let g = self.0.try_lock()?;
        taken();
        Some(MutexGuard(g))
    }

    /// Let go of a lock whose guard was forgotten (`fork`).
    ///
    /// # Safety
    /// As [`rt::sync::Mutex::force_unlock`].
    pub unsafe fn force_unlock(&self) {
        given();
        self.0.force_unlock();
    }
}

impl<T> core::ops::Deref for MutexGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.0
    }
}

impl<T> core::ops::DerefMut for MutexGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        &mut self.0
    }
}

impl<T> Drop for MutexGuard<'_, T> {
    fn drop(&mut self) {
        given();
    }
}
