//! `falloc`: the types that **can say no** (FA1, OD422, T379, T177, KT9). Rust's ordinary collections (`Vec::push`, `String`, `format!`,
//! `Box::new`, `BTreeMap::insert`, `collect`) cannot report a refused allocation: the allocator's answer is an abort. A daemon that aborts at
//! exhaustion loses its clients and its state, and the owner's rule is that **a daemon refuses with NO_MEMORY and keeps running**. This crate
//! is how: its types allocate only in calls that return `Result<_, NoMemory>`, and a refused call leaves the value as it was.
//!
//! # The rules (FA0)
//!
//! * **Only this crate declares `extern crate alloc`.** Code in a daemon or in a library a daemon runs on has no `Vec`, `String`, `Box`,
//!   `format!` or `vec!` in scope: they are absent, a plain compile error, not a lint. (A script, FA2, reads the manifests and `Cargo.lock`
//!   and fails the build if a crate in the daemons' dependency closure links `alloc` otherwise.)
//! * **Every allocation is in a `try_*` call.** [`FVec`], [`FString`], [`FBox`], [`ChunkVec`], [`FMap`] and [`FSet`] have no `push`, `insert`,
//!   `with_capacity`, `clone`, `extend`, `collect` or `to_vec` that allocates and cannot fail: they have [`FVec::try_push`], `try_insert`,
//!   `try_with_capacity`, `try_clone`, `try_extend_from_slice`, [`ChunkVec::try_collect`]. A function that makes one answers `Result<_, NoMemory>`,
//!   and `NoMemory` is `#[must_use]`, so a refusal cannot be dropped by accident. There is **no `FRc` or `FArc`** (a fallible `Arc` needs unstable
//!   or unsafe code): a type that is shared is restructured, not wrapped.
//! * **A refusal leaves the state as it was.** A call that returns `Err(NoMemory)` has changed nothing a caller can see (room it made stays as
//!   room). A multi-step operation reserves what it needs first (compute the worst case from the request, reserve it all), then runs steps that
//!   cannot fail; an undo log is for the cases where a worst case cannot be bounded.
//! * **Release paths never allocate.** Removal, close and free must not fail: the operation that made the thing keeps the room its release needs
//!   (`FMap::remove` never allocates; `FVec::pop`, `truncate` and `clear` never do).
//! * **No heap probes.** A path does not "ask the heap whether it has room, then allocate infallibly": that is a race and a stand-in. It makes
//!   the real `try_*` call.
//! * **Startup may abort, through one named helper.** Code that runs before a daemon has served anyone may turn a refusal into
//!   `##ABORT startup: <what>` with [`OrAbort::or_abort`]. It is the one sanctioned abort; the dependency check counts its uses per daemon, so a
//!   new one shows up in review. A restart or a login is not startup: it fails the one restart or login and keeps the daemon running.
//! * **Tests sweep the failure.** Every operation is run with its N-th allocation made to fail, for each N, in a host test (the `failalloc` crate):
//!   it answers `NoMemory` and the state equals the state before. A child process per (scenario, N) reports an infallible allocation left behind
//!   as an abort.
//!
//! The crate is `no_std` and `forbid(unsafe_code)`. Inside, a `Vec` is used where its room was reserved by a fallible call first.
#![no_std]
#![forbid(unsafe_code)]
#![deny(clippy::large_stack_frames)]
// KT13 (T289): no frame over 1 KiB (`clippy.toml`): this code runs on the kernel stack too
// KT3 (KERNEL-V1-SPEC 7.4): no panic a program can cause. As kcore's: the compiler finds the candidates; each remaining site carries an
// `#[allow] // INVARIANT: ...` naming why it cannot fire. Unit tests are exempt.
#![cfg_attr(
    not(test),
    deny(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::indexing_slicing,
        clippy::arithmetic_side_effects,
        clippy::panic,
        clippy::unreachable,
        clippy::undocumented_unsafe_blocks
    )
)]

extern crate alloc;

pub mod chunkvec;
pub mod fbox;
pub mod fdeque;
pub mod fmap;
pub mod fstring;
pub mod fvec;

pub use chunkvec::ChunkVec;
pub use fbox::FBox;
pub use fdeque::FDeque;
pub use fmap::{FMap, FSet};
pub use fstring::FString;
pub use fvec::FVec;

/// An allocation was refused. The call that returns it has changed nothing a caller can see.
#[must_use]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct NoMemory;

impl core::fmt::Display for NoMemory {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("out of memory")
    }
}

/// `or_abort` for a `Result<T, NoMemory>`: the one sanctioned abort, for startup code only (see the crate docs).
pub trait OrAbort<T> {
    /// The value, or an abort that says `##ABORT startup: <what>` (a panic in the program's runtime, whose handler prints it and ends the
    /// process). `what` names what could not be made.
    #[track_caller]
    fn or_abort(self, what: &str) -> T;
}

impl<T> OrAbort<T> for Result<T, NoMemory> {
    #[track_caller]
    #[allow(clippy::panic)] // INVARIANT: the one sanctioned abort: startup code only, counted per daemon by the dependency check (FA0, FA2)
    fn or_abort(self, what: &str) -> T {
        match self {
            Ok(v) => v,
            Err(NoMemory) => panic!("##ABORT startup: {what}"),
        }
    }
}

/// For a call into room that was made first (a push after a `try_reserve`, a release path whose operation kept the room): the call cannot fail, and
/// if it does the caller has a bug, which a debug build says loudly. In release the element is dropped and nothing else changes. Use it where a
/// refusal cannot be returned (a release path, a section under a spin lock); anywhere else, propagate the `Err`.
pub trait Reserved {
    /// Assert (in a debug build) that the call found its room.
    fn reserved(self);
}

impl<T> Reserved for Result<T, NoMemory> {
    #[track_caller]
    fn reserved(self) {
        debug_assert!(
            self.is_ok(),
            "a call into reserved room found none: the operation did not reserve what it needs"
        );
    }
}

/// Write formatted text onto the end of an [`FString`]: `try_format!(&mut s, "{}-{}", a, b)?`. Room is made before each piece is written; a refusal
/// (or a `Display` that fails) is `Err(NoMemory)` and the string is as it was.
#[macro_export]
macro_rules! try_format {
    ($dst:expr, $($arg:tt)*) => {
        $crate::fstring::write_fmt($dst, ::core::format_args!($($arg)*))
    };
}
