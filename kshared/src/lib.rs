//! `kshared`: the pure modules that the kernel and user space both run (FA3, OD422). `rt`, `netring`, the daemons and the libraries under them depend on
//! this crate, **not on `kcore`** (81,000 lines of kernel logic that links the allocator); `kcore` depends on it and re-exports each module at its
//! old path, so no kernel path changes.
//!
//! * [`sync`]: the atomics (core's, or the model checker's under `--cfg loom` or `--cfg shuttle`), so one set of types serves the protocols here and in `kcore`;
//! * [`usync`]: the protocols of `rt::sync`'s mutex, condition variable and semaphore and the C library's read-write lock, over a futex;
//! * [`ring`]: the user-space ring (SIO1) over shared memory;
//! * [`elf`] and [`perms`]: the static ELF64 parser (headers, program headers, relocations, the ABI note) over a [`elf::Source`];
//! * [`tls`]: the layout of ELF thread-local storage and of a thread's control block with it (DL5);
//! * [`fdt`]: the device-tree reader: scans that borrow the blob, and [`fdt::Fdt`], a cursor over its nodes that allocates nothing;
//! * [`iommutree`]: the platform IOMMU and the PCI hosts as the tree describes them.
//!
//! **This crate links no `alloc` of its own** (the dependency check of FA2 reads its manifest and source): what must be built and kept uses `falloc`'s types and answers `NoMemory`. The crate is `no_std`
//! and `forbid(unsafe_code)`, and keeps the kernel's lint wall (KT3), because `kcore` runs this code on the kernel's stack.
#![no_std]
#![forbid(unsafe_code)]
#![deny(clippy::large_stack_frames)]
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

// (the unit tests build blobs in `std` collections; the library itself links no `alloc`)
#[cfg(test)]
extern crate std;

pub mod elf;
pub mod fdt;
pub mod iommutree;
pub mod perms;
pub mod ring;
pub mod sync;
pub mod tls;
pub mod usync;
