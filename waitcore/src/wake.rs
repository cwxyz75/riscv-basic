//! SGN7: which of the threads asleep for a child an event wakes. The caller holds the lock the list and the children are under.

use alloc::vec::Vec;

/// What a waiter would be told if it looked now.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Say {
    /// Nothing yet: it sleeps on.
    Wait,
    /// It has no child to wait for.
    None,
    /// There is a child for it, which it will take (`takes`), or only be told of.
    Found { takes: bool },
}

/// Take off `waiters` and wake each that has something to hear: every one with no child left and every one that only looks, and of those
/// that take, one. **The one woken looks again with the lock and, having taken a child, calls this again**; one that leaves without
/// looking (a jump out of a handler, its thread's end) must have this called again for it.
pub fn wake<W>(waiters: &mut Vec<W>, mut say: impl FnMut(&W) -> Say, mut woken: impl FnMut(W)) {
    let (mut i, mut given) = (0, false);
    while let Some(w) = waiters.get(i) {
        let mine = match say(w) {
            Say::Wait => false,
            Say::None | Say::Found { takes: false } => true,
            Say::Found { takes: true } => !core::mem::replace(&mut given, true),
        };
        if mine {
            woken(waiters.swap_remove(i));
        } else {
            i += 1;
        }
    }
}
