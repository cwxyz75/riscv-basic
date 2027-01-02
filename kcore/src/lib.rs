//! Pure kernel logic for the OS track. Everything here is `no_std` (plus
//! `alloc`), forbids `unsafe`, and builds on the host, where it is tested
//! thoroughly (model-based tests against reference models, loom and shuttle for
//! interleavings, Miri). The hardware-facing kernel binary only wires these
//! pieces to the machine.
#![no_std]
#![forbid(unsafe_code)]
#![deny(clippy::large_stack_frames)]
// KT13 (T289): no frame over 1 KiB (`clippy.toml`): this code runs on the kernel stack too
// KT3 (KERNEL-V1-SPEC 7.4): no panic a program can cause. The compiler finds the candidates; each remaining site carries an
// `#[allow] // INVARIANT: ...` naming why it cannot fire (`scripts/kernel_allows.py` lists them). Unit tests are exempt.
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

/// The value a refusal returns up the kernel's stack while its **need** (a `PagerNeed` in the thread's record, or in the call's session until the section ends) is
/// what decides: the kernel's remake loop reads the need and never this value, which is always overwritten by the remake or by the wait's failure status (NR9, OD419).
/// A call that is refused with no need posted is an ordinary BAD_STATE, so no refusal site may return this without having posted its need first.
pub const fn refuse() -> abi::status::Status {
    abi::status::Status::BadState
}

pub mod aiatree;
pub mod aread;
pub mod arena;
pub mod asid;
pub mod aspace;
pub mod attention;
pub mod backstop;
pub mod buddy;
pub mod chaos;
pub mod chunkvec;
pub mod collect;
pub mod commit;
pub mod cowsync;
pub mod cpuclock;
pub mod deferred;
pub mod devwin;
pub mod donate;
pub mod dying;
pub use falloc::fbox;
pub use kshared::elf;
pub use kshared::ring;
pub use kshared::usync;
pub mod dirty;
pub mod fcache;
pub mod fdt;
pub mod fence;
pub mod fmap;
pub mod fp;
pub mod frame;
pub mod futex;
pub mod handle;
pub mod harts;
pub mod heapacct;
pub mod hold;
pub mod holders;
pub mod hview;
pub mod idxstack;
pub mod iodomain;
pub mod iommutree;
pub mod iov;
pub mod iovec;
pub mod ipc;
pub mod ipc_dev;
pub mod irqown;
pub mod isa;
pub mod job;
pub mod jobhead;
pub mod jobsched;
pub mod kaslr;
pub mod kids;
pub mod kslots;
pub mod kwindow;
pub mod latch;
pub mod latrace;
pub mod ledger;
pub mod limits;
pub mod linestate;
pub mod machine;
pub mod mapwalk;
pub mod memmap;
pub mod msiid;
pub mod name;
pub mod object;
pub mod observe;
pub mod obsrec;
pub mod order;
pub mod pagemap;
pub mod pager;
pub mod pagetable;
pub mod palloc;
pub mod park;
pub mod parkedset;
pub mod pause;
pub mod pifutex;
pub mod portwait;
pub mod powerseq;
pub mod pressure;
pub mod procstate;
pub mod quiesce;
pub mod ranon;
pub mod reclaim;
pub mod runcache;
pub mod sched;
pub mod sched2;
pub mod sched_smp;
pub mod slab;
pub mod slotcache;
pub mod sockbuf;
pub mod stackwalk;
pub mod starved;
#[cfg(feature = "std-cells")]
pub mod stdcells;
pub mod suspend;
pub mod swap;
pub mod swapmap;
pub mod sweep;
pub mod sync;
pub mod testlog;
pub mod ticket;
pub mod timebase;
pub mod timer;
pub mod unmapbatch;
pub mod usercopy;
pub mod vmofam;
pub mod wallclock;
pub mod watchdog;

use frame::FrameDb;
use pagetable::PhysMem;

/// Physical memory management: the frame database and access to frame contents.
/// On the host `M` is a fake memory; in the kernel it is the direct map.
pub struct Mm<M: PhysMem> {
    pub db: FrameDb,
    pub mem: M,
}
