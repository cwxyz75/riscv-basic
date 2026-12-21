//! The pure core of the service runtime (slice R, R-SPEC.md): **accounts** (who may use how much of a
//! server), the **connection table** and **held replies** (the one backpressure policy). `no_std` +
//! `alloc`, `forbid(unsafe_code)`, no kernel access: the runtime in `rt` wraps it around a port and the
//! syscalls, and everything here is tested on the host.
//!
//! Servers cannot tell clients apart (INVARIANTS H5), so every server limit used to be a pool one client
//! could drain. An **account** is only "the set of connections descended from one root connection": it has
//! no identity, just limits (connections, held bytes, requests in flight). Accounts nest like jobs do: a
//! child's limits can only be tighter than its parent's, and everything the child uses is also charged to
//! the parent, so the root account is the server's total pool. A charge is all or nothing along the chain.
//!
//! Every table is a `falloc` type (FA4): an insert makes its room first with a call that can say no (`Refuse::NoMemory`, which the server
//! answers `NO_MEMORY`) and then runs steps that cannot fail; a removal never allocates. The crate links no `alloc`.
#![no_std]
#![forbid(unsafe_code)]

pub mod accounts;
pub mod aload;
pub mod aread;
pub mod closing;
pub mod conns;
pub mod cookies;
pub mod directory;
pub mod pipeline;
pub mod posted;
pub mod room;
pub mod waitq;
pub mod watch;

pub use accounts::{
    AccountId, Accounts, Limits, Subtree, ACCOUNT_BYTES, DEFAULT_LIMITS, MAX_ACCOUNT_DEPTH, ROOT,
};
pub use closing::Closing;
pub use conns::{conn_bytes, fmap_entry_bytes, ConnTable, Held};
pub use cookies::{CookieBegin, CookieTable};
pub use directory::{Directory, Gone, Lookup, Pass, Pending, Route, Sent, View};
pub use posted::PostedSet;
#[allow(deprecated)]
pub use room::{tree_ask, Always, Budget, Room};
pub use watch::DeliveryWatch;

/// Why the runtime refused something. Never a client's fault to retry blindly: it is a policy answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refuse {
    /// The account (or an ancestor) is at one of its limits.
    Quota,
    /// No such account (it was closed, or never existed).
    NoSuchAccount,
    /// No such connection.
    NoSuchConn,
    /// The request itself is malformed for the operation (for example a child limit above its parent's).
    Invalid,
    /// The server's heap refused what the new state needs (a `falloc` call answered `NoMemory`): nothing was changed, and the client gets `NO_MEMORY`.
    NoMemory,
}

impl From<falloc::NoMemory> for Refuse {
    fn from(_: falloc::NoMemory) -> Refuse {
        Refuse::NoMemory
    }
}
