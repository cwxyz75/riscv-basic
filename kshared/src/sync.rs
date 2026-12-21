//! The atomics everything in this crate uses. Normally `core`'s; under
//! `--cfg loom` or `--cfg shuttle` the model checker's, so the same code can be
//! explored over all (or many random) interleavings on the host.

#[cfg(not(any(loom, shuttle)))]
pub use core::sync::atomic::{
    fence, AtomicBool, AtomicPtr, AtomicU32, AtomicU64, AtomicU8, AtomicUsize, Ordering,
};
#[cfg(loom)]
pub use loom::sync::atomic::{
    fence, AtomicBool, AtomicPtr, AtomicU32, AtomicU64, AtomicU8, AtomicUsize, Ordering,
};
#[cfg(shuttle)]
pub use shuttle::sync::atomic::{
    fence, AtomicBool, AtomicPtr, AtomicU32, AtomicU64, AtomicU8, AtomicUsize, Ordering,
};

/// A spin-wait hint: the model checker's under `--cfg loom` or `--cfg shuttle`, so a wait for another thread lets it run.
#[cfg(not(any(loom, shuttle)))]
pub use core::hint::spin_loop;
#[cfg(loom)]
pub use loom::hint::spin_loop;
#[cfg(shuttle)]
pub use shuttle::hint::spin_loop;
