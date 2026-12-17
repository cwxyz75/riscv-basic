//! The backstops (PL8, KERNEL-V1-SPEC 2.5): the system-wide ceilings that protect kernel memory, derived from the RAM the machine has. They sit
//! behind the job quotas (which are what a program meets first); a machine with more memory has higher backstops, and none of them reserves memory
//! up front.

use abi::limits::{
    MAX_DMA_TOTAL_PAGES, MAX_IPC_BYTES, MAX_OBJECTS, MAX_PROCESSES, MAX_USER_THREADS,
};

/// A page, for the DMA figure.
const PAGE: u64 = 4096;

/// The system-wide ceilings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Backstops {
    /// Live kernel objects: RAM / 4096.
    pub objects: usize,
    /// Bytes queued in all channels and sockets: RAM / 32.
    pub ipc_bytes: usize,
    /// Live processes: RAM / 1 MiB, at most 2^22 (Linux's `PID_MAX_LIMIT`; no call takes every process's address space: T335). The processes that have a thread are bounded by
    /// the user-thread backstop as well (`user_threads`).
    pub processes: usize,
    /// Live user threads: RAM / 64 KiB. The kernel-stack window is sized to hold a slot for each (`kwindow::user_slots`, OD294), so there is no second cap.
    pub user_threads: usize,
    /// Pages held by DMA VMOs: RAM / 16.
    pub dma_total_pages: u64,
}

impl Backstops {
    /// What the pure tests (and a kernel that has not read its memory map yet) use: the figures the constants of `abi::limits` have always had.
    pub const DEFAULT: Backstops = Backstops {
        objects: MAX_OBJECTS,
        ipc_bytes: MAX_IPC_BYTES,
        processes: MAX_PROCESSES,
        user_threads: MAX_USER_THREADS,
        dma_total_pages: MAX_DMA_TOTAL_PAGES,
    };

    /// The backstops of a machine with `ram` bytes of memory whose kernel-stack window has `stack_slots` slots (the table of KERNEL-V1-SPEC 2.5; the
    /// kernel's window always has room for every user thread, so `stack_slots` never lowers the backstop there, and a caller that has no window passes
    /// `usize::MAX`).
    /// Every figure is at least the old constant's value, so a small machine is not worse off than before.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: divisions by constants; the casts are of values far below the target's usize
    pub fn for_ram(ram: u64, stack_slots: usize) -> Backstops {
        let d = Backstops::DEFAULT;
        let objects = (ram / 4096) as usize;
        let ipc_bytes = (ram / 32) as usize;
        let processes = ((ram >> 20) as usize).min(1 << 22);
        let user_threads = ((ram >> 16) as usize).min(stack_slots);
        let dma_total_pages = ram / 16 / PAGE;
        Backstops {
            objects: objects.max(d.objects),
            ipc_bytes: ipc_bytes.max(d.ipc_bytes),
            processes: processes.max(d.processes),
            user_threads: user_threads.max(d.user_threads.min(stack_slots)),
            dma_total_pages: dma_total_pages.max(d.dma_total_pages),
        }
    }
}

/// The kernel threads the reserve has stack slots for beyond the boot's (a kernel thread's slot is made whatever the commit says: OD216).
pub const RESERVE_KERNEL_THREADS: u64 = 16;
/// What the reserve keeps besides its derived parts: the kernel's own address space's tables (its lazy regions, which the self-tests use),
/// and room for the page tables a mapping of the kernel's own can need while the commit is full (1 MiB).
pub const RESERVE_MARGIN_FRAMES: u64 = 256;
/// The class-N reserve's base (OD223): 1 MiB, the figure of the heap's byte reserve it replaces (T177), kept (T257's plan: not re-tuned
/// unmeasured; the reserve's use is measured, `debug_stat` 254).
pub const CLASS_N_BASE_FRAMES: u64 = 256;
/// The class-N reserve's share for every user thread the backstop allows (OD223): 256 bytes, the per-thread figure of the byte reserve it
/// replaces (the scheduler's records of a thread in its queues and timers, T247; T268 removes them).
pub const CLASS_N_BYTES_PER_THREAD: u64 = 256;

/// The class-N reserve (OD223, T271 PR B): frames the leaf allocator keeps below its floor for the allocations that must not fail (class N:
/// `heap::nofail`, the scheduler's locks), outside the commit, so a commit and a class-N allocation never compete for a frame. A base and a
/// share for every user thread the backstop allows (`user_threads`): what class N needs grows with the population, which the backstop bounds.
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: a thread count below 2^32 times a small constant
pub fn class_n_reserve_frames(user_threads: usize) -> u64 {
    CLASS_N_BASE_FRAMES + (user_threads as u64 * CLASS_N_BYTES_PER_THREAD).div_ceil(PAGE)
}

/// The kernel's reserve (OD192, OD216, OD223; KERNEL-V1-SPEC 4.7, the amendment of 2026-11-30 (3)): the frames below the commit limit that the
/// commit never promises, sized from the harts and the user-thread backstop (itself derived from RAM, `Backstops::for_ram`), for what the kernel takes that no account charges. Since T255 the heap, the IOMMU's structures and the kernel-stack
/// slots are inside the commit, so what is left is the kernel table's own growth, the frames the harts' caches hold and the class-N reserve:
///
/// * a hart's frame cache holds up to `fcache::CACHE_MAX` frames that the frame ledger counts as free and no other hart can take (FC1), until the
///   hart's next safe point flushes it when frames are tight (`FRAMES_TIGHT`): `CACHE_MAX` for every hart;
/// * the kernel-stack window's page tables: one level-1 table for each GiB of the window (made with it) and one level-0 table per 64 slots, for the slots the user-thread backstop allows
///   (`stack_slots`) and [`RESERVE_KERNEL_THREADS`] more, whose stacks too (a kernel thread's slot is made past the commit limit);
/// * the class-N reserve ([`class_n_reserve_frames`] of the same backstop): the leaf's floor, which only class N may take (T271 PR B; the
///   kernel heap has no window of its own since then, so no page tables);
/// * [`RESERVE_MARGIN_FRAMES`].
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: frame counts of a machine's RAM (below 2^52) and small constants
pub fn kernel_reserve_frames(harts: usize, stack_slots: usize) -> u64 {
    let caches = crate::fcache::CACHE_MAX as u64 * harts as u64;
    let slots = stack_slots as u64 + RESERVE_KERNEL_THREADS;
    let stack_tables =
        crate::kwindow::gibs(slots.saturating_add(crate::kwindow::kernel_slots(true)))
            + slots.div_ceil(64);
    let kernel_stacks = RESERVE_KERNEL_THREADS * crate::job::STACK_FRAMES;
    caches
        + stack_tables
        + kernel_stacks
        + class_n_reserve_frames(stack_slots)
        + RESERVE_MARGIN_FRAMES
}

/// The device backstops (IOMMU-SPEC 5.3) behind the two job limits of `kcore::job::IoResource`, which have no default: whatever a job's
/// limits are, a domain maps at most the DMA part of its window (`kcore::iodomain::IO_DMA_PAGES` pages, bounded again by the job's
/// kernel bytes, which pay for the mapping records and the tables), and a device has at most this many vectors (one MSI page-table
/// entry per page of the interrupt window). The pages DMA VMOs hold together stay behind `Backstops::dma_total_pages`.
pub const VECTORS_PER_DEVICE: u64 = 2048;
