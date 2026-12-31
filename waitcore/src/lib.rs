//! The pure parts of the C library's waiting: the bindings of a `poll` set (`bindset`), the choice of a thread for a signal (`choose`),
//! a signal's poke word (`sigpoke`), which waiter for a child an event wakes (`wake`), the `eventfd` (`evcount`), the `signalfd`'s edges (`sigfd`) and the flags of a shared open description
//! (`shared`), and what a thread has on its stacks that a signal handler can leave (`levels`).

#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod bindset;
pub mod choose;
pub mod evcount;
pub mod giveback;
pub mod levels;
pub mod record;
pub mod shared;
pub mod sigfd;
pub mod sigpoke;
pub mod table;
pub mod wake;

/// How binding an object to the port went.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Bound {
    Ok,
    /// The object cannot be bound (its handle is gone, say): the wait goes on without it.
    Gone,
    /// No room for the binding.
    NoRoom,
}

/// The flag in a count of [`wait_bytes`] that caps it at the end's low-water mark: the count `n` is then `min(n, mark)` as the kernel judges it (`abi::wait_flags::CAPPED`).
pub const CAPPED: u64 = 1 << 32;
