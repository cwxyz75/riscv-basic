//! What a supervisor's wait came to (WN7). `object_wait` and `port_wait` are never refused for memory (WN3), so a status that is neither OK nor
//! TIMED_OUT says that the wait itself is broken (a handle that is closed, or without WAIT): a defect. The supervisor ends with a line and a code of its
//! own; going round again would spin, since the next wait fails the same way at once.

use abi::status::Status;

/// What a wait that worked brought.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Woken {
    Ready,
    TimedOut,
}

/// `status` is the wait's own. `Err` gives it back: the wait failed.
pub fn woken(status: i32) -> Result<Woken, i32> {
    if status == Status::Ok.code() {
        Ok(Woken::Ready)
    } else if status == Status::TimedOut.code() {
        Ok(Woken::TimedOut)
    } else {
        Err(status)
    }
}
