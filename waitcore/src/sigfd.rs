//! What a `signalfd`'s event is told when the signal table changes (EPL2, EPL3). Pure; `libc/src/fdkinds.rs` signals it.

/// `before` and `now` are the pending signals of the descriptor's mask at the last publication and at this one. `Some(true)`: say
/// readable (an assertion an edge-triggered binding hears, so one for each signal that becomes pending, not only the first);
/// `Some(false)`: the last has been taken; `None`: nothing to say.
pub fn publication(before: u64, now: u64) -> Option<bool> {
    if now & !before != 0 {
        Some(true)
    } else if now == 0 && before != 0 {
        Some(false)
    } else {
        None
    }
}
