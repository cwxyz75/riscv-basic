//! The atomics everything in this crate uses. Normally `core`'s; under `--cfg loom` or `--cfg shuttle` the model checker's, so the same code can be
//! explored over all (or many random) interleavings on the host. They are `kshared`'s (FA3), so that the protocols that moved there (`usync`, `ring`) and
//! the ones that stayed here use one set of types.

pub use kshared::sync::*;
