//! Jobs and resource limits (S4.5, decisions OD56-OD58): a tree of accounts. A job has limits on
//! six resources (live processes, live threads, committed memory pages, live child jobs, live
//! kernel objects, bytes queued in channels, sockets and ports); a charge against a
//! job is applied to the job **and every ancestor**, so a child can never use more than its
//! parent allows however its own limits are set.
//!
//! This is only the ledger: it knows nothing about processes or pages. The kernel charges it
//! when it creates a process or thread or commits a VMO page, and credits it back when they go.
//!
//! Every holder of a job id (a job object, a process, a VMO, a child job) holds one *use* of
//! it; a record is freed when its last use is released, and releasing a child's last use
//! releases the use it held on its parent. A charge is always held by something that holds a
//! use, so a record with usage is never freed (`debug_assert`ed, and tested).
#![allow(clippy::len_without_is_empty)]

use alloc::vec::Vec;

/// Most jobs alive at once (the records live in kernel memory).
pub const MAX_JOBS: usize = 256;

/// "No limit" for any resource.
pub const UNLIMITED: u64 = u64::MAX;

/// The kernel heap one thread record holds beyond its kernel stack (the thread, its scheduler entry, its node in the donation graph, start
/// state, wait and handle bookkeeping, and the kernel crate's own entry, `KERNEL_THREAD_BYTES`), charged to the thread's job as `KernelBytes` for
/// as long as the thread lives (T294). The heap is counted as the allocator charges it (`charged_bytes`), amortised over the tables' growth.
/// Held by `ksys/tests/record_bytes.rs` (a counting allocator, with the threads pinned, the worst case of the run queue's index, T339: 4096 fails it at 32 threads, which held 5752 each) and, on the machine, by the suite's
/// `kernel_records_are_charged_for_what_they_hold` (T254).
pub const THREAD_RECORD_BYTES: u64 = 6144;
/// The part of `THREAD_RECORD_BYTES` the kernel crate holds itself and the host cannot build: the thread's entry in the kernel's thread table
/// (a `BTreeMap` of `KThread`s) and its boxed context. `kernel/src/thread.rs` asserts at compile time that the two fit (`btree_entry_bytes`,
/// `charged_bytes`); `ksys/tests/record_bytes.rs` adds it to what the host measures.
pub const KERNEL_THREAD_BYTES: u64 = 1024;
/// The same for one process record (the record, its handle table, its address space and the first chunk and spare of its map of regions),
/// charged with the process; its page tables are kernel frames (`charge_frames`). Held by `ksys/tests/record_bytes.rs` (1024 fails it).
pub const PROCESS_RECORD_BYTES: u64 = 2048;
/// The same for one VMO record (its slot in the store, and what its page index and its list of mappings hold with their first entries: the
/// first chunk and spare of each), charged with the VMO object; each leaf of its index is `pagemap::LEAF_BYTES` more. Since T305 B a VMO made
/// is a family made, so it pays for the family's own heap too (its chunk of slots and the kernel's cell, `vmofam::FAMILY_CELL_BYTES`; a child
/// joins its source's family and pays the same, a bound). Held by `kcore/tests/record_bytes.rs` (3072 fails it), which since OF6 gives every VMO it measures a
/// 32-byte display name, the cell the name is kept in (`Vmos::set_name`) being part of what the record pays for.
pub const VMO_RECORD_BYTES: u64 = 3712;
/// The same for one region of an address space, charged to the process's job while the region exists (T297): its entry in the space's map of
/// regions and its entry in its VMO's list of mappings, each its share of its map's chunks (`fmap::entry_bytes`, T254), from the entries' types.
/// What a map holds with its first entry (its first chunk and spare) is the owner's: the process's record and the VMO's.
pub const REGION_RECORD_BYTES: u64 = crate::aspace::REGION_ENTRIES_BYTES;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct JobId(u32);

impl JobId {
    /// The root job: unlimited, ancestor of every job, never freed.
    pub const ROOT: JobId = JobId(0);

    pub fn index(self) -> u32 {
        self.0
    }

    /// The job with index `i`: for a tag that went out as `index()` and came back (KSC4, the log of dead exception-channel peers). It need not name a live job;
    /// the caller's own lookup says.
    pub fn from_index(i: u32) -> JobId {
        JobId(i)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Resource {
    Processes,
    Threads,
    Pages,
    /// Jobs below this one (children, grandchildren, ...).
    Jobs,
    /// Kernel objects (channels, events, sockets, ports, VMOs, processes, threads, jobs) alive that
    /// were created by processes of this job.
    Objects,
    /// Bytes queued in the channels, sockets and ports created by this job's processes.
    IpcBytes,
    /// Kernel memory the job causes beyond pages it maps (MM5, KERNEL-V1-SPEC 4.7): kernel stacks and page tables (OD152, charged with
    /// `Jobs::charge_frames`, which also takes the machine's commit), object bodies, handle tables, register state and records, each at the
    /// allocator's size for it (`charged_bytes`, OD153), in bytes. Its limit is `Limits::kernel_bytes`, or by default an eighth of the page limit
    /// in bytes (OD213 (8)).
    KernelBytes,
    /// Pages of LARGE VMOs the job's processes made (T318, OD235 (6), NT's large pages: non-pageable, so a job may hold them only within a limit of its own, the
    /// stand-in for `SeLockMemoryPrivilege`). Counted on the job and every ancestor like the pages they are also charged as; the limit is
    /// `Limits::large_pages`, 0 for none.
    LargePages,
}

/// The two device resources of IOMMU-SPEC 5.3 (OD166 point 4), kept apart from `Resource` and `Limits` because they are set by a call of
/// their own (`Limits::io_pages` and `io_vectors`, AC3) and have no default: a job on which none is set, and none of whose ancestors has one, is unlimited (as
/// the region limit). Usage is counted on the job and every ancestor (J1), and the smallest limit along the ancestors applies, so a child
/// inherits its parent's cap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IoResource {
    /// Pages mapped into device domains whose job this is (one per page per mapping).
    MappedPages,
    /// Live interrupt vectors of device domains whose job this is (charged by IOMMU7).
    Vectors,
}

const IO_RESOURCES: usize = 2;

impl IoResource {
    const fn index(self) -> usize {
        match self {
            IoResource::MappedPages => 0,
            IoResource::Vectors => 1,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    pub processes: u64,
    pub threads: u64,
    pub pages: u64,
    pub jobs: u64,
    pub objects: u64,
    pub ipc_bytes: u64,
    /// The job's own limit on kernel bytes (OD213 (8), as NT's quota limits carry a pool limit apart from the page-file limit), or
    /// [`KERNEL_BYTES_DERIVED`] (0) for the default: an eighth of the page limit in bytes (none without a page limit).
    pub kernel_bytes: u64,
    /// The pages of LARGE VMOs the job may hold (T318): 0 none, [`UNLIMITED`] no limit of its own (the smallest along the ancestors applies).
    pub large_pages: u64,
    /// The most regions one address space of a process of the job may hold (PL8; AC3: a field of the limits record, it was `job_set_region_limit`):
    /// [`UNLIMITED`] none of its own (the smallest along the ancestors applies, and `MAX_REGIONS` caps it).
    pub regions: u64,
    /// The job's own limit on I/O-mapped pages (IOMMU-SPEC 5.3; AC3: it was `job_set_io_limits`): [`UNLIMITED`] none of its own.
    pub io_pages: u64,
    /// The job's own limit on interrupt vectors (IOMMU-SPEC 5.3): [`UNLIMITED`] none of its own.
    pub io_vectors: u64,
    /// The kinds of object the job and every job below it may not create (AC4, `abi::deny`): the job's own mask. The effective mask of a job is its own OR every
    /// ancestor's ([`Jobs::effective_deny`]); [`Jobs::set_limits`] may add bits and never clears one ([`JobError::Widened`]).
    pub deny: u64,
}

/// Hand-written (a derive over twelve fields builds a frame past KT13's 1 KiB): the fields as one list, in declaration order.
impl core::fmt::Debug for Limits {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("Limits")?;
        f.debug_list()
            .entries([
                self.processes,
                self.threads,
                self.pages,
                self.jobs,
                self.objects,
                self.ipc_bytes,
                self.kernel_bytes,
                self.large_pages,
                self.regions,
                self.io_pages,
                self.io_vectors,
                self.deny,
            ])
            .finish()
    }
}

/// `Limits::kernel_bytes` for "the default": an eighth of the page limit, in bytes.
pub const KERNEL_BYTES_DERIVED: u64 = 0;

impl Limits {
    /// No limit on anything (the kernel-bytes limit is the derived one, which is none when pages have none).
    pub const UNLIMITED: Limits = Limits {
        processes: UNLIMITED,
        threads: UNLIMITED,
        pages: UNLIMITED,
        jobs: UNLIMITED,
        objects: UNLIMITED,
        ipc_bytes: UNLIMITED,
        kernel_bytes: KERNEL_BYTES_DERIVED,
        large_pages: UNLIMITED,
        regions: UNLIMITED,
        io_pages: UNLIMITED,
        io_vectors: UNLIMITED,
        deny: 0,
    };

    /// The own limit on a device resource (IOMMU-SPEC 5.3).
    const fn io(&self, r: IoResource) -> u64 {
        match r {
            IoResource::MappedPages => self.io_pages,
            IoResource::Vectors => self.io_vectors,
        }
    }

    fn get(&self, r: Resource) -> u64 {
        match r {
            Resource::Processes => self.processes,
            Resource::Threads => self.threads,
            Resource::Pages => self.pages,
            Resource::Jobs => self.jobs,
            Resource::Objects => self.objects,
            Resource::IpcBytes => self.ipc_bytes,
            Resource::LargePages => self.large_pages,
            // the job's own (OD213 (8)), or an eighth of the pages the job may hold, in bytes (no limit on pages, no limit here)
            Resource::KernelBytes => match (self.kernel_bytes, self.pages) {
                (KERNEL_BYTES_DERIVED, UNLIMITED) => UNLIMITED,
                (KERNEL_BYTES_DERIVED, p) => p.saturating_mul(PAGE_BYTES / KERNEL_BYTES_FRACTION),
                (k, _) => k,
            },
        }
    }

    /// The limit that applies to `r`: the stored one, or for `KernelBytes` without one of its own the one derived from the page limit.
    pub fn effective(&self, r: Resource) -> u64 {
        self.get(r)
    }
}

/// Bytes in a page, and the fraction of a job's page limit its kernel-memory limit is by default (one eighth).
const PAGE_BYTES: u64 = 4096;
const KERNEL_BYTES_FRACTION: u64 = 8;

/// Bytes in a frame: what one frame of a kernel stack or of a page table costs a job in kernel bytes (`Jobs::charge_frames`).
pub const FRAME_BYTES: u64 = PAGE_BYTES;

/// What a kernel-heap request of `request` bytes is charged as kernel bytes (OD153 Q3; KERNEL-V1-SPEC 4.7, "the slabs backing them by size
/// class"): the slab's class for it, the smallest of `slab::CLASS_SIZES` (16 bytes to 2 KiB) that holds it, or for a larger request the whole
/// run of frames the heap gives it (`slab::run_order`: a power of two of frames). Every kernel-bytes charge of a heap object is this of its size,
/// so the slack inside a slab slot is paid for by the job that holds the slot. 0 for 0 (nothing is allocated).
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: `i` counts the eight classes
pub const fn charged_bytes(request: u64) -> u64 {
    if request == 0 {
        return 0;
    }
    let mut i = 0;
    while i < crate::slab::CLASS_SIZES.len() {
        #[allow(clippy::indexing_slicing)] // INVARIANT: i < CLASS_SIZES.len()
        let class = crate::slab::CLASS_SIZES[i] as u64;
        if class >= request {
            return class;
        }
        i += 1;
    }
    match request.checked_next_power_of_two() {
        Some(b) if b < FRAME_BYTES => FRAME_BYTES,
        Some(b) => b,
        None => u64::MAX,
    }
}

/// What one entry of a `BTreeMap` with keys of `key` bytes and values of `value` bytes holds of the kernel heap at most, as the allocator charges it
/// (T254): its share of the nodes. The map (`alloc`'s, with B = 6) keeps up to 11 entries in a node and at least 5 in every node but the root; a
/// node is a parent pointer, its index and length and the keys and values, and an internal node also 12 edges; there is at most one internal node
/// for every 5 leaves. A quarter of an internal node per entry bounds all of that. The root's slack (a map of one entry holds a whole node) is the
/// map's own, like the map. `kcore/tests/record_bytes.rs` checks the bound against the real map.
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: compile-time sizes of map entries, far below usize::MAX / 11
pub const fn btree_entry_bytes(key: usize, value: usize) -> u64 {
    let leaf = 16 + 11 * (key + value);
    let internal = leaf + 12 * core::mem::size_of::<usize>();
    charged_bytes(internal as u64).div_ceil(4)
}

/// What a job (and everything below it) uses now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Usage {
    pub processes: u64,
    pub threads: u64,
    pub pages: u64,
    pub jobs: u64,
    pub objects: u64,
    pub ipc_bytes: u64,
    pub kernel_bytes: u64,
    pub large_pages: u64,
}

impl Usage {
    fn slot(&mut self, r: Resource) -> &mut u64 {
        match r {
            Resource::Processes => &mut self.processes,
            Resource::Threads => &mut self.threads,
            Resource::Pages => &mut self.pages,
            Resource::Jobs => &mut self.jobs,
            Resource::Objects => &mut self.objects,
            Resource::IpcBytes => &mut self.ipc_bytes,
            Resource::KernelBytes => &mut self.kernel_bytes,
            Resource::LargePages => &mut self.large_pages,
        }
    }

    pub fn get(&self, r: Resource) -> u64 {
        match r {
            Resource::Processes => self.processes,
            Resource::Threads => self.threads,
            Resource::Pages => self.pages,
            Resource::Jobs => self.jobs,
            Resource::Objects => self.objects,
            Resource::IpcBytes => self.ipc_bytes,
            Resource::KernelBytes => self.kernel_bytes,
            Resource::LargePages => self.large_pages,
        }
    }
}

/// Who a charge for new objects goes to, and the kinds of object the call makes (T329, AC4): the proof that the job's creation policy admitted them. Made only by
/// [`Jobs::admit`] (the policy check) or, for the charges no policy covers, [`Payer::unpoliced`]; `ipc::Quota` takes one, so an object is charged to a job only
/// through a payer that names its kinds, and the charge checks the policy again (`Jobs::policy`) before anything is taken.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Payer {
    job: JobId,
    /// (`abi::deny` bits, all below bit 32: eight bytes in all, as the frames of the creating calls are small, KT13)
    kinds: u32,
}

// (every kind fits the payer's 32 bits: a kind at bit 32 or above fails the build, not a charge)
const _: () = assert!(abi::deny::KNOWN <= u32::MAX as u64);

impl Payer {
    /// A charge to `job` that no creation policy covers (SYSCALLS.md, "Creation policies": a kind with no bit). The uses are listed and held by
    /// `ksys/tests/create_calls.rs` (`every_unpoliced_charge_is_a_listed_one`): the kernel's own objects (charged to the root), a process's own view
    /// (`process_self`), the thread object and the exception room the kernel makes for an exception, and the swap resource (`resource_swap`).
    pub const fn unpoliced(job: JobId) -> Payer {
        Payer { job, kinds: 0 }
    }

    /// The job charged.
    pub const fn job(self) -> JobId {
        self.job
    }

    /// The kinds the call makes (bits of `abi::deny`; 0 for an unpoliced charge).
    pub const fn kinds(self) -> u64 {
        self.kinds as u64
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobError {
    /// The id names no live job.
    NoSuchJob,
    /// A charge would take the job or an ancestor past its limit.
    Exceeded,
    /// `MAX_JOBS` jobs exist.
    TooManyJobs,
    /// The charge is within every job's limit but would take the machine's committed pages past its commit limit (RAM less the kernel's
    /// reserve, OD192): the machine has no memory to give.
    NoCommit,
    /// The job's effective creation-policy mask (its own OR every ancestor's) has the kind of the object being made (AC4): ACCESS_DENIED, nothing charged or made.
    Denied,
    /// `set_limits` would clear a bit of the job's own creation-policy mask (AC4): a widening, as rights never grow back: ACCESS_DENIED, nothing changed.
    Widened,
}

impl JobError {
    /// The status a refusal reports (OD188, KERNEL-V1-SPEC 4.7): a limit of the job or of an ancestor is QUOTA; the system-wide backstop
    /// on the number of jobs is NO_MEMORY (the machine has no more to give); a job that is gone is BAD_STATE.
    pub const fn status(self) -> abi::status::Status {
        match self {
            JobError::Exceeded => abi::status::Status::Quota,
            JobError::TooManyJobs | JobError::NoCommit => abi::status::Status::NoMemory,
            JobError::NoSuchJob => abi::status::Status::BadState,
            JobError::Denied | JobError::Widened => abi::status::Status::AccessDenied,
        }
    }
}

/// What a job may do with priority (SCHED-SMP-SPEC 4.9). Invariants (PR1, PR2): a job's values never exceed its
/// parent's, so a thread's base priority (bounded by its job's `max_prio`) is bounded by every ancestor's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SchedLimits {
    /// The highest base priority a thread of this job may have (0 to 63; above 31 is the real-time band).
    pub max_prio: u8,
    /// Real-time CPU nanoseconds per 100 ms window (0: none). Enforced (SCHED-SMP-SPEC 4.5).
    pub rt_budget: u64,
    /// Reserved for the fair class (1 to 65536); stored.
    pub cpu_weight: u32,
}

/// The real-time budget's window (100 ms): a budget is a share of it, so none may exceed it.
pub const RT_WINDOW_NS: u64 = 100_000_000;

impl SchedLimits {
    /// The root job's: everything.
    pub const ROOT: SchedLimits = SchedLimits {
        max_prio: 63,
        rt_budget: RT_WINDOW_NS,
        cpu_weight: 1024,
    };
}

/// Why `set_sched` refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SchedError {
    NoSuchJob,
    /// A value above the parent's (PR2).
    AboveParent,
    /// `max_prio` 0 or above 63, or `cpu_weight` outside 1 to 65536.
    Invalid,
}

struct Rec {
    parent: Option<JobId>,
    limits: Limits,
    sched: SchedLimits,
    // (the job's own limit on the regions of an address space, PL8, and on the two device resources, IOMMU-SPEC 5.3, are `limits.regions`, `limits.io_pages` and
    // `limits.io_vectors`: `UNLIMITED` unless set; hierarchical, the smallest along the ancestors applies)
    /// Usage of the two device resources by this job and everything below it (J1: counted on every ancestor).
    io_used: [u64; IO_RESOURCES],
    usage: Usage,
    /// Holders of this id (see the module comment).
    uses: u32,
    /// The job's own NONPAGED flag (T323, KERNEL-V1-SPEC 3.5 as amended 2026-12-01): none of the pages of the VMOs charged to this job is ever chosen for
    /// reclaim or swap. Set by a holder of the swap resource (`job_set_nonpaged`) and **never cleared** (a job's memory does not become pageable while it
    /// lives: a family the sweep found to have nothing it may take has left the reclaim list, and nothing would put it back); a job is NONPAGED when it or
    /// any ancestor is (`Jobs::is_nonpaged`), so a child made later, or earlier, is covered.
    nonpaged: bool,
}

pub struct Jobs {
    /// The records and the free list, in blocks of the stated order (OD227 point 7).
    recs: crate::chunkvec::ChunkVec<Option<Rec>>,
    /// For each record's slot, the ids of the processes in the process table that are charged to that job or to a job below it (T335 slice F, OD287): what
    /// `job_kill` and a job's exception channel visit, in id order, so that neither walks every process of the system. Kept by `add_member` and
    /// `remove_member`; beside the records (not in them), so that a record stays under the stack limit of KT13. Empty for a slot with no job.
    members: crate::chunkvec::ChunkVec<crate::fmap::FSet<u64>>,
    /// For each record's slot, the kernel's end of that job's exception channel (EX2; a handle in the kernel's own table), while the job has one: the
    /// job's own state, under the lock the job's record is under (OSP5 item 4, OD316: `JOBS` until `ledger-scale` gives each job its own). Beside the
    /// records like `members` (KT13); its slot is made with the record's, so arming and clearing it allocates nothing (KT9). The channel is charged to
    /// the job and holds a use of it, so the record outlives the handle.
    exc: crate::chunkvec::ChunkVec<Option<abi::Handle>>,
    free: crate::chunkvec::ChunkVec<u32>,
    live: usize,
    /// The machine's commit limit in pages (OD192): the most the root job's page usage may be, RAM frames less the kernel's own reserve (`UNLIMITED` until
    /// the kernel sets it from the frame database at boot). Every page charge, to any job, is also checked against it, and so is every frame a job
    /// pays for in kernel bytes (`charge_frames`).
    commit_limit: u64,
    /// The frames of kernel memory jobs pay for in kernel bytes (kernel stacks and page tables, OD152): kernel bytes to the job, and frames of the
    /// machine's commit, as the pages of a VMO are (KERNEL-V1-SPEC 4.7, the amendment of 2026-11-30: every frame in use is inside the commit). The
    /// ledger's own account: it is no job's usage, and `committed` adds it to the root job's pages.
    kernel_frames: u64,
    /// Of `kernel_frames`, the frames of the IOMMU's structures jobs pay for (a domain's root and MSI table, its page tables: `charge_io_frames`).
    io_frames: u64,
    /// The kernel's own charges against the commit (KERNEL-V1-SPEC 4.7, the amendment of 2026-11-30 (3); OD216), as NT charges its non-paged pool
    /// to the system commit: accounts of the ledger that are no job's usage and have no limit but the commit limit. See [`Own`].
    own: [u64; OWN_ACCOUNTS],
    /// The frames the kernel-stack slots hold (`set_stack_frames`): what the user threads do not pay for (a free slot's frames, a kernel thread's
    /// stack) is the kernel's own charge (`stack_own`).
    stack_frames: u64,
    /// Commit charged for index leaves promised to a VMO when it was made (OD228, `charge_heap_grant`) and not yet handed to the heap: the kernel
    /// takes it into `Own::Heap` and the heap's promised headroom (`take_heap_grant`) before it lets `JOBS` go.
    heap_grant: u64,
    /// The heap's ordinary charged headroom as the ledger last heard it (OD308, T343), the float of the pressure input: commit charged to `Own::Heap`
    /// with no frames behind it yet, which moves in and out of the free commit as the heap rebalances. Written only under `JOBS`, by
    /// `charge_heap_upto`, `credit_heap` and `set_heap_float`; starts at the heap's target, so a ledger with no heap is read as it is.
    heap_float: u64,
    /// Charges made since the ledger was made (`charge`, `charge_frames`, `charge_heap_grant`): a count only, so a holder can say whether a stretch
    /// of its work charged anything (T311: a fault never charges, KERNEL-V1-SPEC 4.7 as amended 2026-11-30 and OD224 (2)).
    charges: u64,
    /// Where the free commit is noted for the memory-pressure level (T320): a store of one word at every change of what is committed or of the
    /// limit, under the lock the change was made under. `None` until the kernel sets it (and in the host tests that do not look at pressure).
    pressure: Option<&'static crate::pressure::PressureCell>,
    /// The swap areas attached (T324, OD254): each one's slot map. The machine's commit limit is `commit_limit` plus the slots of the areas that are alive
    /// (`swap_commit`). The slot map is under this ledger's lock (`JOBS`), which every site that drops a slot with its page already holds, so swap adds no lock class.
    swap: Vec<SwapArea>,
    /// The slots of the areas that are alive: what the commit limit counts beyond RAM (KERNEL-V1-SPEC 4.7 as amended 2026-12-01).
    swap_commit: u64,
    /// How many jobs have an exception channel (`Rec::exc`): a fault's look up its job's ancestors is skipped when none has (EX2).
    exc_count: usize,
    /// The slots of the areas that died, in all (T324): the commit they backed may stand above the limit for ever (a later charge is refused), so the ledger's
    /// L4 allows that much unbacked commit.
    swap_lost: u64,
    /// The job heads (JBO1, OD336 (3), `crate::jobhead`): made with the ledger, outside it and outside any lock. The ledger writes a head's `parent` and
    /// `obj` under its own lock (`create`, `object_made`, `object_gone`) and resets it when the record is freed (`release`); every other reader and writer
    /// reaches the heads with no lock (`JobsAt::heads`; the kernel keeps a share for good, `kmem::job_heads`).
    heads: alloc::sync::Arc<crate::jobhead::JobHeads>,
}

/// The most swap areas attached at once.
pub const SWAP_AREAS_MAX: usize = 8;
/// A swap slot's number is `area << SWAP_AREA_SHIFT | local`, where `area` is the number the swap pager's pager has (never 0): the page index holds one word
/// (`pagemap::SWAP_SLOT_MAX`), and a fault on a page whose slot names an area that is gone is a pager's death.
pub const SWAP_AREA_SHIFT: u32 = 40;
/// The most slots one area has (a 16 GiB device): its bitmap is 512 KiB.
pub const SWAP_SLOTS_MAX: u64 = 1 << 22;

/// One swap area's slot map.
#[derive(Debug)]
struct SwapArea {
    id: u64,
    /// Bit `i` set: slot `i` is in use (holds a page, or is reserved for a write in flight).
    bits: Vec<u64>,
    total: u64,
    used: u64,
    /// Where the next search starts (a word index).
    hint: usize,
    /// False once the swap pager died: no slot is handed out, the commit no longer counts the area, and the slots in use are given back as their pages go.
    alive: bool,
    /// The job whose pages (and those of the jobs below it) the area takes, `None` for every job's (the job is retained while the area lives).
    scope: Option<JobId>,
}

/// What a swap area's slot map answers (`Jobs::swap_attach`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SwapAttach {
    Ok,
    /// The area number is 0 or too large for the slot's encoding, the count is 0 or over `SWAP_SLOTS_MAX`.
    Invalid,
    /// An area of that number was attached already (alive or dead), or `SWAP_AREAS_MAX` areas are.
    Exists,
    NoMemory,
}

/// The job ledger as a memory section reaches it (T311, OD231): a section takes the ledger's lock only when it charges or credits, so code
/// that may charge holds this and asks for the ledger itself ([`JobsAt::ledger`]) at the charge, not before. A `Jobs` is its own (the host
/// tests, and every holder of the lock already); the kernel's memory session takes `JOBS` at the first `ledger`.
pub trait JobsAt {
    /// The ledger, its lock taken now if it was not held.
    fn ledger(&mut self) -> &mut Jobs;
    /// Run `f` on the ledger with its lock held for `f` alone when it was not held already (OSP4 part 2: `OBJ` comes before `JOBS`, so code that takes
    /// objects between its charges charges here, and no slot is taken under the ledger). `f` takes no object's lock.
    fn with(&mut self, f: &mut dyn FnMut(&mut Jobs)) {
        f(self.ledger())
    }
    /// The job heads (JBO1), reached with no lock: the ledger's own (a `Jobs`), or the kernel's share of them (`kmem::job_heads`). Never takes the
    /// ledger's lock.
    fn heads(&self) -> &crate::jobhead::JobHeads;
    /// Run `f`, the build of an index leaf a VMO's job paid for ahead (OD228, `Vmo::put`): what it allocates is paid for by the promise. The
    /// ledger's own marks it in `crate::pagemap::PROMISED_BUILDS` (its holder holds the ledger, so only one build is under way); the kernel's
    /// session marks the hart instead, since builds of unrelated families run at once without the ledger.
    fn promised_build(&mut self, f: &mut dyn FnMut()) {
        crate::pagemap::promised_build(f)
    }
}

impl JobsAt for Jobs {
    fn ledger(&mut self) -> &mut Jobs {
        self
    }

    fn heads(&self) -> &crate::jobhead::JobHeads {
        &self.heads
    }

    fn with(&mut self, f: &mut dyn FnMut(&mut Jobs)) {
        // (the host's order oracle: `f` holds the ledger, `crate::order`)
        crate::order::check_take(crate::order::After::Jobs);
        let _h = crate::order::hold(crate::order::After::Jobs);
        f(self)
    }
}

impl dyn JobsAt + '_ {
    /// `with`, returning what `f` gives.
    #[allow(clippy::expect_used)] // INVARIANT: `with` runs its closure once
    pub fn at<R>(&mut self, f: impl FnOnce(&mut Jobs) -> R) -> R {
        let mut f = Some(f);
        let mut out = None;
        self.with(&mut |j| {
            if let Some(f) = f.take() {
                out = Some(f(j));
            }
        });
        out.expect("`JobsAt::with` runs its closure")
    }
}

/// Frames one user thread's kernel stack holds, paid for by the thread's job (`charge_frames`, OD152).
pub const STACK_FRAMES: u64 = abi::layout::KSTACK_BYTES / PAGE_BYTES;

/// The kernel's own accounts against the machine's commit (OD216): no job pays for these frames, and no limit but the commit limit bounds them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Own {
    /// The kernel heap's frames: its grown pages and its slabs (the free room in them included), and the headroom charged ahead of the slabs' frames (OD225).
    Heap,
    /// The IOMMU's frames no job pays for: the device directory's pages below its root (kept for good once made) and the frames of the domains'
    /// interrupt files (eight files to a frame, freed with the domain).
    Io,
}

const OWN_ACCOUNTS: usize = 2;

impl Own {
    const fn index(self) -> usize {
        match self {
            Own::Heap => 0,
            Own::Io => 1,
        }
    }
}

impl Default for Jobs {
    fn default() -> Self {
        Jobs::new()
    }
}

impl Jobs {
    /// A ledger with only the root job (held by the kernel).
    #[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under (the one ledger is made once, at boot)
    pub fn new() -> Jobs {
        let mut recs = crate::chunkvec::ChunkVec::with_capacity(MAX_JOBS);
        recs.push(Some(Rec {
            parent: None,
            limits: Limits::UNLIMITED,
            sched: SchedLimits::ROOT,
            io_used: [0; IO_RESOURCES],
            usage: Usage::default(),
            uses: 1,
            nonpaged: false,
        }));
        let mut members = crate::chunkvec::ChunkVec::with_capacity(MAX_JOBS);
        members.push(crate::fmap::FSet::new());
        let mut exc = crate::chunkvec::ChunkVec::with_capacity(MAX_JOBS);
        exc.push(None);
        Jobs {
            recs,
            members,
            exc,
            // (a release never allocates: the free list can hold every record there can be, KT9)
            free: crate::chunkvec::ChunkVec::with_capacity(MAX_JOBS),
            live: 1,
            commit_limit: UNLIMITED,
            kernel_frames: 0,
            io_frames: 0,
            own: [0; OWN_ACCOUNTS],
            stack_frames: 0,
            heap_grant: 0,
            heap_float: crate::heapacct::HEADROOM_TARGET,
            charges: 0,
            pressure: None,
            swap: Vec::new(),
            swap_commit: 0,
            swap_lost: 0,
            exc_count: 0,
            heads: alloc::sync::Arc::new(crate::jobhead::JobHeads::new()),
        }
    }

    /// The job heads (JBO1): the share the kernel keeps for good at boot (`kmem::job_heads`) and the host tests' `UserState` holds for its sweep's roots.
    pub fn heads_shared(&self) -> &alloc::sync::Arc<crate::jobhead::JobHeads> {
        &self.heads
    }

    /// The job heads (JBO1), as `JobsAt::heads` gives them.
    pub fn heads(&self) -> &crate::jobhead::JobHeads {
        &self.heads
    }

    /// Job `id`'s one object was made (JBO1, OD336 (1)): its head names it from now on, before the object's first handle exists. A job has one object:
    /// one made for a job that has one already is a caller's bug (debug-asserted). An object made for a job that already counts processes or child job
    /// objects (a host world's job made before its object; never the running kernel's, whose objects are made with their jobs and the root's before its
    /// first process) must take its structure reference at once: true says so, and the caller retains the object after this take of the ledger (no
    /// object is taken under it, OSP4 part 2), before its first handle, so the rule "the object holds one reference on itself while `direct > 0`" holds
    /// from the object's first moment.
    #[must_use = "true: the caller takes the object's structure reference"]
    pub fn object_made(&mut self, id: JobId, obj: crate::object::ObjId) -> bool {
        debug_assert!(self.heads.obj(id).is_none(), "a job has one object (JBO1)");
        self.heads.set_obj(id, Some(obj));
        self.heads.direct(id) > 0
    }

    /// Job `id`'s object was destroyed (JBO1, the destruction's step (b)): its head names no object, and the use of the record the object held goes
    /// (the record is freed here if that was the last, and its head reset).
    pub fn object_gone(&mut self, id: JobId) {
        self.heads.set_obj(id, None);
        self.release(id);
    }

    /// Attach swap area `area` with `slots` slots (T324): its slot map is made (all free) and the commit limit rises by `slots`. The map's memory is
    /// reserved first, so nothing changes on a refusal.
    pub fn swap_attach(&mut self, area: u64, slots: u64, scope: Option<JobId>) -> SwapAttach {
        if area == 0 || area >= 1 << 20 || slots == 0 || slots > SWAP_SLOTS_MAX {
            return SwapAttach::Invalid;
        }
        if self.swap.len() >= SWAP_AREAS_MAX || self.swap.iter().any(|a| a.id == area) {
            return SwapAttach::Exists;
        }
        let words = slots.div_ceil(64) as usize;
        let mut bits: Vec<u64> = Vec::new();
        if bits.try_reserve_exact(words).is_err() || self.swap.try_reserve(1).is_err() {
            return SwapAttach::NoMemory;
        }
        bits.resize(words, 0);
        self.swap.push(SwapArea {
            id: area,
            bits,
            total: slots,
            used: 0,
            hint: 0,
            alive: true,
            scope,
        });
        if let Some(j) = scope {
            self.retain(j);
        }
        self.swap_commit = self.swap_commit.saturating_add(slots);
        crate::swap::set_on();
        self.note_pressure();
        SwapAttach::Ok
    }

    /// Swap area `area` died (its swap pager did, T324; KERNEL-V1-SPEC 4.7 as amended 2026-12-01): no slot is handed out from it any more and the commit
    /// limit falls by its slots. What is committed stays (a commit that no longer fits is refused from now on); the slots in use are given back, one by one, as
    /// their pages go. Returns the slots the area had; 0 for an area that is unknown or died before.
    pub fn swap_kill(&mut self, area: u64) -> u64 {
        let Some(a) = self.swap.iter_mut().find(|a| a.id == area && a.alive) else {
            return 0;
        };
        a.alive = false;
        let n = a.total;
        let scope = a.scope.take();
        // (a dead area with no slot in use is gone: the table has room for the next, and what is left of one is its pages')
        if a.used == 0 {
            self.swap.retain(|a| a.id != area);
        }
        self.swap_commit = self.swap_commit.saturating_sub(n);
        self.swap_lost = self.swap_lost.saturating_add(n);
        if let Some(j) = scope {
            self.release(j);
        }
        self.note_pressure();
        n
    }

    /// A free slot of `area` (a global slot number), now in use; `None` when the area is full, dead or unknown. Never allocates.
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: `hint` and the word index are below `bits.len()`; a slot is below `total` (the tail bits of the last word are never handed out)
    pub fn swap_alloc(&mut self, area: u64) -> Option<u64> {
        let a = self.swap.iter_mut().find(|a| a.id == area && a.alive)?;
        let n = a.bits.len();
        for k in 0..n {
            let w = (a.hint + k) % n;
            let free = !a.bits[w];
            if free == 0 {
                continue;
            }
            let bit = u64::from(free.trailing_zeros());
            let local = (w as u64) * 64 + bit;
            if local >= a.total {
                continue;
            }
            a.bits[w] |= 1 << bit;
            a.used += 1;
            a.hint = w;
            return Some(area << SWAP_AREA_SHIFT | local);
        }
        None
    }

    /// Give back a slot (a global number) that is in use: its page went, or the write that reserved it was given up. Accepted for a dead area too. A slot that
    /// is not in use is a bug of the caller (`false`; nothing changes).
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: the word index is checked against `bits.len()` first; `used` is at least 1 when a bit is set
    pub fn swap_free(&mut self, slot: u64) -> bool {
        let (area, local) = (slot >> SWAP_AREA_SHIFT, slot & ((1 << SWAP_AREA_SHIFT) - 1));
        let Some(a) = self.swap.iter_mut().find(|a| a.id == area) else {
            return false;
        };
        let w = (local / 64) as usize;
        if local >= a.total || a.bits.get(w).is_none_or(|b| b >> (local % 64) & 1 == 0) {
            return false;
        }
        a.bits[w] &= !(1 << (local % 64));
        a.used -= 1;
        if a.used == 0 && !a.alive {
            self.swap.retain(|a| a.id != area);
        }
        true
    }

    /// Is `slot` (a global number) in use?
    pub fn swap_in_use(&self, slot: u64) -> bool {
        let (area, local) = (slot >> SWAP_AREA_SHIFT, slot & ((1 << SWAP_AREA_SHIFT) - 1));
        self.swap.iter().find(|a| a.id == area).is_some_and(|a| {
            local < a.total
                && a.bits
                    .get((local / 64) as usize)
                    .is_some_and(|b| b >> (local % 64) & 1 != 0)
        })
    }

    /// The slots in use in all areas, dead ones too (the audit: pages on swap plus writes in flight, J6).
    pub fn swap_used(&self) -> u64 {
        self.swap.iter().map(|a| a.used).sum()
    }

    /// The slots the commit counts: those of the areas that are alive.
    pub fn swap_slots(&self) -> u64 {
        self.swap_commit
    }

    /// Does the area exist and live?
    pub fn swap_alive(&self, area: u64) -> bool {
        self.swap.iter().any(|a| a.id == area && a.alive)
    }

    /// Does the live area `area` take pages charged to `job`: it has no scope, or the job is the scope or below it.
    pub fn swap_covers(&self, area: u64, job: JobId) -> bool {
        self.swap
            .iter()
            .any(|a| a.id == area && a.alive && a.scope.is_none_or(|s| self.is_within(job, s)))
    }

    /// Does any live area take pages charged to `job`? (A page of a job no area covers is never chosen for swap.)
    pub fn swap_any_covers(&self, job: JobId) -> bool {
        self.swap
            .iter()
            .any(|a| a.alive && a.scope.is_none_or(|s| self.is_within(job, s)))
    }

    /// The slots of the areas that died, in all.
    pub fn swap_lost(&self) -> u64 {
        self.swap_lost
    }

    /// The free slots of the areas that are alive (they back committed pages not yet touched: the ledger's L4).
    pub fn swap_free_slots(&self) -> u64 {
        self.swap
            .iter()
            .filter(|a| a.alive)
            .map(|a| a.total.saturating_sub(a.used))
            .sum()
    }

    /// Does the live area `area` have a free slot?
    pub fn swap_has_room(&self, area: u64) -> bool {
        self.swap
            .iter()
            .any(|a| a.id == area && a.alive && a.used < a.total)
    }

    /// Is `area` a swap area (alive, or dead with pages still on it)?
    pub fn swap_is_area(&self, area: u64) -> bool {
        self.swap.iter().any(|a| a.id == area)
    }

    /// Is any swap area alive?
    pub fn swap_any_alive(&self) -> bool {
        self.swap.iter().any(|a| a.alive)
    }

    /// The bits of an area's map agree with its count (the audit).
    pub fn swap_audit(&self) -> Result<(), alloc::string::String> {
        for a in &self.swap {
            let set: u64 = a.bits.iter().map(|w| u64::from(w.count_ones())).sum();
            if set != a.used || a.used > a.total {
                return Err(alloc::format!(
                    "swap area {}: {} slots counted in use, {} bits set, {} slots",
                    a.id,
                    a.used,
                    set,
                    a.total
                ));
            }
        }
        Ok(())
    }

    /// Note the free commit in the pressure cell (T320). Called at the end of every change of what is committed or of the limit; one store, and no lock
    /// beyond the one the change holds.
    fn note_pressure(&self) {
        if let Some(c) = self.pressure {
            c.note_room(self.commit_room(), self.pressure_commit());
        }
    }

    /// The commit term of the pressure input (OD308): the free commit as it would stand with the heap's headroom at its target, `room + float -
    /// target` (saturating). A transfer between the heap's headroom and the free commit leaves it unchanged, so only memory entering or leaving use
    /// moves the level. No limit set (`UNLIMITED`) stays unlimited. Promised headroom (OD228) is not in the float.
    pub fn pressure_commit(&self) -> u64 {
        match self.commit_room() {
            UNLIMITED => UNLIMITED,
            room => room
                .saturating_add(self.heap_float)
                .saturating_sub(crate::heapacct::HEADROOM_TARGET),
        }
    }

    /// The heap's ordinary headroom is `ordinary` now (the kernel, on each take of `JOBS`, from the heap's hint: the heap uses headroom without
    /// `JOBS`, so between takes the float is stale and the input overstates by at most what was used, real use the frames term already sees).
    pub fn set_heap_float(&mut self, ordinary: u64) {
        if self.heap_float != ordinary {
            self.heap_float = ordinary;
            self.note_pressure();
        }
    }

    /// The heap's ordinary headroom, `ordinary` before this call, is topped up by as much of `frames` as the commit allows (`charge_own_upto` on
    /// `Own::Heap`); returns it. The float is set to `ordinary + paid` **before** the charge, so the charge's note carries both changes to one
    /// settle: no transient spike or dip (a dip into CRITICAL would make memd kill).
    pub fn charge_heap_upto(&mut self, ordinary: u64, frames: u64) -> u64 {
        let n = frames.min(self.commit_room());
        self.heap_float = ordinary.saturating_add(n);
        let _ = self.charge_own(Own::Heap, n);
        n
    }

    /// The heap's ordinary headroom, `ordinary` before this call, gives back `frames` (`credit_own` on `Own::Heap`); the float first, as for
    /// `charge_heap_upto`.
    pub fn credit_heap(&mut self, ordinary: u64, frames: u64) {
        self.heap_float = ordinary.saturating_sub(frames);
        self.credit_own(Own::Heap, frames);
    }

    /// The heap's ordinary headroom as the ledger last heard it.
    pub fn heap_float(&self) -> u64 {
        self.heap_float
    }

    /// Give the ledger the cell its free commit is noted in (the kernel, once, at the end of boot), and note it now.
    pub fn set_pressure(&mut self, cell: &'static crate::pressure::PressureCell) {
        self.pressure = Some(cell);
        self.note_pressure();
    }

    /// The level the pressure objects show (a new object starts at it: `kcore::pressure::PressureCell::shown`).
    pub fn pressure_shown(&self) -> crate::pressure::Level {
        self.pressure
            .map_or(crate::pressure::Level::Normal, |c| c.shown())
    }

    /// The level of memory pressure now (`Normal` where no cell is set).
    pub fn pressure_level(&self) -> crate::pressure::Level {
        self.pressure
            .map_or(crate::pressure::Level::Normal, |c| c.level())
    }

    /// Charges made since the ledger was made (`charge`, `charge_frames`, `charge_heap_grant`; T311).
    pub fn charges(&self) -> u64 {
        self.charges
    }

    /// The machine's commit limit in pages: RAM less the kernel's reserve, plus the slots of the swap areas attached and alive (T324).
    pub fn commit_limit(&self) -> u64 {
        self.commit_limit.saturating_add(self.swap_commit)
    }

    /// Set the machine's commit limit (at boot: RAM frames less the kernel's reserve). Usage above a new limit is not an error: later charges fail
    /// until usage is back under it.
    pub fn set_commit_limit(&mut self, pages: u64) {
        self.commit_limit = pages;
        self.note_pressure();
    }

    /// Pages committed machine-wide: the root job's page usage, which holds every job's (J1), the frames of kernel stacks, page tables and IOMMU
    /// structures jobs pay for in kernel bytes (`kernel_frames`), and the kernel's own charges: its heap and its IOMMU frames ([`Own`]) and the
    /// stack slots' frames no thread pays for (`stack_own`).
    pub fn committed(&self) -> u64 {
        self.rec(JobId::ROOT)
            .map_or(0, |r| r.usage.pages)
            .saturating_add(self.kernel_frames)
            .saturating_add(self.own_total())
            .saturating_add(self.stack_own())
            .saturating_add(self.heap_grant)
    }

    /// Charge `frames` of commit for the heap's frames of index leaves promised to a VMO (OD228: a VMO is charged its index when it is made, and a
    /// page touched later builds a leaf with no charge, so the heap's frames for it are committed here): `NoCommit` (nothing changes) when the
    /// machine would pass its limit. Held as a grant until the kernel hands it to the heap (`take_heap_grant`).
    pub fn charge_heap_grant(&mut self, frames: u64) -> Result<(), JobError> {
        if frames > self.commit_room() {
            return Err(JobError::NoCommit);
        }
        self.heap_grant = self.heap_grant.saturating_add(frames);
        self.charges = self.charges.wrapping_add(1);
        self.note_pressure();
        Ok(())
    }

    /// The grant `charge_heap_grant` made, moved into `Own::Heap`: the caller adds it to the heap's promised headroom in the same hold (J6 L7).
    pub fn take_heap_grant(&mut self) -> u64 {
        let n = core::mem::take(&mut self.heap_grant);
        if let Some(slot) = self.own.get_mut(Own::Heap.index()) {
            *slot = slot.saturating_add(n);
        }
        n
    }

    /// The grant not yet handed to the heap.
    pub fn heap_grant(&self) -> u64 {
        self.heap_grant
    }

    /// The kernel's own charge in account `a`.
    pub fn own(&self, a: Own) -> u64 {
        self.own.get(a.index()).copied().unwrap_or(0)
    }

    fn own_total(&self) -> u64 {
        self.own.iter().fold(0u64, |s, &n| s.saturating_add(n))
    }

    /// Charge `frames` to the kernel's own account `a` against the commit limit: `NoCommit` (nothing changes) when the machine would pass it. A heap
    /// growth or a frame of the IOMMU's own takes its commit here, so a commit and a growth can never both be promised the same frame (OD216).
    pub fn charge_own(&mut self, a: Own, frames: u64) -> Result<(), JobError> {
        if frames > self.commit_room() {
            return Err(JobError::NoCommit);
        }
        if let Some(slot) = self.own.get_mut(a.index()) {
            *slot = slot.saturating_add(frames);
        }
        self.note_pressure();
        Ok(())
    }

    /// As much of `frames` as the commit has room for, charged to account `a` (the heap's headroom, topped up as far as the commit allows); returns it.
    pub fn charge_own_upto(&mut self, a: Own, frames: u64) -> u64 {
        let n = frames.min(self.commit_room());
        let _ = self.charge_own(a, n);
        n
    }

    /// Give back what `charge_own` took (J2: once, when the frames are freed).
    pub fn credit_own(&mut self, a: Own, frames: u64) {
        if let Some(slot) = self.own.get_mut(a.index()) {
            debug_assert!(
                *slot >= frames,
                "credit of more of the kernel's own charge than was taken"
            );
            *slot = slot.saturating_sub(frames);
        }
        self.note_pressure();
    }

    /// The frames the kernel-stack slots hold now (set by the stack allocator as it makes or returns a slot, under `JOBS`).
    pub fn set_stack_frames(&mut self, frames: u64) {
        self.stack_frames = frames;
        self.note_pressure();
    }

    /// [`Jobs::set_stack_frames`].
    pub fn stack_frames(&self) -> u64 {
        self.stack_frames
    }

    /// The stack frames no user thread pays for (free slots and kernel threads' stacks): the kernel's own charge. The threads pay for theirs from the
    /// moment they are charged (`charge_thread`, before or after their slot is taken), so the stack part of the commit is the larger of the slots'
    /// frames and the charged threads' (`max(stack_frames, STACK_FRAMES * threads)`): a slot's frames are counted once whoever holds it. A thread
    /// is charged its `Threads` before its frames (`ksys::charge_thread`), so one that takes a free slot moves the slot's frames from this charge to
    /// its job's and needs no room in the commit.
    pub fn stack_own(&self) -> u64 {
        let paid = self
            .rec(JobId::ROOT)
            .map_or(0, |r| r.usage.threads)
            .saturating_mul(STACK_FRAMES);
        self.stack_frames.saturating_sub(paid)
    }

    /// Would `frames` more fit the commit limit (a stack slot about to be made for a thread not yet charged)?
    pub fn commit_fits(&self, frames: u64) -> bool {
        frames <= self.commit_room()
    }

    /// The frames of kernel stacks and page tables charged with `charge_frames` and not yet credited (J6: the ledger's L6 holds them to the
    /// stacks of the user threads and the tables of the processes).
    pub fn kernel_frames(&self) -> u64 {
        self.kernel_frames
    }

    /// How many more pages the machine can commit (the commit limit less what is committed; `UNLIMITED` with no limit set).
    pub fn commit_room(&self) -> u64 {
        match self.commit_limit() {
            UNLIMITED => UNLIMITED,
            l => l.saturating_sub(self.committed()),
        }
    }

    fn rec(&self, id: JobId) -> Option<&Rec> {
        self.recs.get(id.0 as usize)?.as_ref()
    }

    fn rec_mut(&mut self, id: JobId) -> Option<&mut Rec> {
        self.recs.get_mut(id.0 as usize)?.as_mut()
    }

    /// How many jobs are alive (the root included).
    pub fn live(&self) -> usize {
        self.live
    }

    /// Call `f` for every live job (the root included), lowest slot first; allocates nothing.
    pub fn for_each_live(&self, mut f: impl FnMut(JobId)) {
        for i in 0..MAX_JOBS as u32 {
            if self.exists(JobId(i)) {
                f(JobId(i));
            }
        }
    }

    /// The ids of the live jobs (the root included), lowest slot first.
    pub fn live_ids(&self) -> Vec<JobId> {
        (0..MAX_JOBS as u32)
            .map(JobId)
            .filter(|&id| self.exists(id))
            .collect()
    }

    pub fn exists(&self, id: JobId) -> bool {
        self.rec(id).is_some()
    }

    /// A new child of `parent` with `limits`; the caller holds the one use of the new id (and
    /// the child holds one of the parent).
    #[allow(
        clippy::arithmetic_side_effects,
        clippy::expect_used,
        clippy::indexing_slicing
    )] // INVARIANT: the parent was checked to exist just above
    pub fn create(&mut self, parent: JobId, limits: Limits) -> Result<JobId, JobError> {
        if !self.exists(parent) {
            return Err(JobError::NoSuchJob);
        }
        if self.live >= MAX_JOBS {
            return Err(JobError::TooManyJobs);
        }
        // a job below `parent` counts against the parent's limit on jobs, and every ancestor's
        self.charge(parent, Resource::Jobs, 1)?;
        let inherited = self.rec(parent).expect("checked").sched;
        let slot = self.free_slot();
        // (built in its slot, not passed by value: a record is half a KiB, KT13)
        self.recs[slot] = Some(Rec {
            parent: Some(parent),
            limits,
            sched: inherited,
            io_used: [0; IO_RESOURCES],
            usage: Usage::default(),
            uses: 1,
            nonpaged: false,
        });
        Ok(self.created(slot, parent))
    }

    /// `create`'s end, the record in its slot: its head's parent, the count of live jobs and the parent's use (a frame of its own: `create` builds a
    /// record in place, KT13).
    #[allow(clippy::arithmetic_side_effects, clippy::expect_used)] // INVARIANT: the parent was checked to exist by `create`; live is below MAX_JOBS
    #[inline(never)]
    fn created(&mut self, slot: usize, parent: JobId) -> JobId {
        let id = JobId(slot as u32);
        // (JBO1: the head's parent, written before the record is reachable: the caller holds its only use)
        self.heads.set_parent(id, Some(parent));
        self.live += 1;
        self.rec_mut(parent).expect("checked").uses += 1;
        id
    }

    /// A free slot of the table for a new job's record, or a new one at its end (empty until the caller fills it).
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: the table is not empty after a push
    fn free_slot(&mut self) -> usize {
        if let Some(i) = self.free.pop() {
            i as usize
        } else {
            self.recs.push(None);
            self.members.push(crate::fmap::FSet::new());
            self.exc.push(None);
            self.recs.len() - 1
        }
    }

    /// One more holder of `id`.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: uses is a count of live references, bounded by the object quota
    pub fn retain(&mut self, id: JobId) {
        if id == JobId::ROOT {
            return; // permanent: its use count is never touched
        }
        if let Some(r) = self.rec_mut(id) {
            r.uses += 1;
        }
    }

    /// One holder less; frees the record at the last one, and then releases the parent in turn.
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: uses >= 1 for a reference being released (every release pairs with a retain)
    pub fn release(&mut self, id: JobId) {
        let mut cur = Some(id);
        while let Some(id) = cur {
            cur = None;
            if id == JobId::ROOT {
                return; // the kernel's own use is permanent
            }
            let Some(r) = self.rec_mut(id) else { return };
            debug_assert!(r.uses > 0);
            r.uses -= 1;
            if r.uses == 0 {
                debug_assert_eq!(r.usage, Usage::default(), "a freed job still has usage");
                debug_assert_eq!(
                    r.io_used, [0; IO_RESOURCES],
                    "a freed job still has device usage"
                );
                cur = r.parent;
                self.recs[id.0 as usize] = None;
                debug_assert!(
                    self.members.get(id.0 as usize).is_none_or(|m| m.is_empty()),
                    "a freed job still has processes"
                );
                debug_assert!(
                    self.exc.get(id.0 as usize).is_none_or(|e| e.is_none()),
                    "a freed job still has an exception channel (its channel holds a use)"
                );
                // (JBO1: the head of a freed record is empty: its object went first, since it held a use)
                self.heads.reset(id);
                self.free.push(id.0);
                self.live -= 1;
                if let Some(parent) = cur {
                    self.credit(parent, Resource::Jobs, 1);
                }
            }
        }
    }

    /// Room for one more member in `job` and every job above it (a process about to be charged to `job`): `NoCommit` (NO_MEMORY) when the kernel has none. Nothing
    /// is kept in a set that did not need it; room reserved and not used stays reserved.
    pub fn reserve_member(&mut self, job: JobId) -> Result<(), JobError> {
        let mut cur = Some(job);
        while let Some(j) = cur {
            let parent = self.rec(j).ok_or(JobError::NoSuchJob)?.parent;
            let set = self
                .members
                .get_mut(j.0 as usize)
                .ok_or(JobError::NoSuchJob)?;
            set.reserve(1).map_err(|_| JobError::NoCommit)?;
            cur = parent;
        }
        Ok(())
    }

    /// Process `pid` is in the process table, charged to `job`: it is a member of `job` and of every job above it (`reserve_member` made the room, so this
    /// allocates nothing and cannot fail).
    pub fn add_member(&mut self, job: JobId, pid: u64) {
        let mut cur = Some(job);
        while let Some(j) = cur {
            let Some(r) = self.rec(j) else { return };
            let parent = r.parent;
            if let Some(set) = self.members.get_mut(j.0 as usize) {
                set.insert_reserved(pid);
            }
            cur = parent;
        }
    }

    /// Process `pid` has left the process table: it is a member of `job` and of the jobs above it no longer. The process still holds its use of `job`, so the
    /// chain is intact.
    pub fn remove_member(&mut self, job: JobId, pid: u64) {
        let mut cur = Some(job);
        while let Some(j) = cur {
            let Some(r) = self.rec(j) else { return };
            let parent = r.parent;
            if let Some(set) = self.members.get_mut(j.0 as usize) {
                set.remove(&pid);
            }
            cur = parent;
        }
    }

    /// The first process id above `after` in `job` or below it (a cursor by id: a search, not a walk), or `None`.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: saturating below
    pub fn next_member(&self, job: JobId, after: u64) -> Option<u64> {
        self.rec(job)?;
        self.members
            .get(job.0 as usize)?
            .range(after.saturating_add(1)..)
            .next()
            .copied()
    }

    /// The ids of the processes in `job` or below it, ascending.
    pub fn members(&self, job: JobId) -> impl Iterator<Item = u64> + '_ {
        self.rec(job)
            .and_then(|_| self.members.get(job.0 as usize))
            .into_iter()
            .flat_map(|m| m.iter().copied())
    }

    /// How many processes are in `job` or below it.
    pub fn member_count(&self, job: JobId) -> usize {
        self.rec(job)
            .and_then(|_| self.members.get(job.0 as usize))
            .map_or(0, |m| m.len())
    }

    pub fn parent(&self, id: JobId) -> Option<JobId> {
        self.rec(id)?.parent
    }

    /// The kernel's end of job `id`'s exception channel, if it has one (EX2, OSP5 item 4: the job's own state).
    pub fn exc_channel(&self, id: JobId) -> Option<abi::Handle> {
        self.rec(id)?;
        *self.exc.get(id.0 as usize)?
    }

    /// Give job `id` the exception channel whose kernel end is `h` (`None`: it has none any more); the end it had is returned, for the caller to close
    /// once it has let the ledger go. Allocates nothing (its slot was made with the record's, KT9). A job that does not exist keeps nothing and `h` is
    /// returned.
    pub fn set_exc_channel(&mut self, id: JobId, h: Option<abi::Handle>) -> Option<abi::Handle> {
        if self.rec(id).is_none() {
            return h;
        }
        let Some(e) = self.exc.get_mut(id.0 as usize) else {
            return h;
        };
        let old = core::mem::replace(e, h);
        let now = h.is_some();
        match (old.is_some(), now) {
            (false, true) => self.exc_count = self.exc_count.saturating_add(1),
            (true, false) => self.exc_count = self.exc_count.saturating_sub(1),
            _ => {}
        }
        old
    }

    /// Has any job an exception channel?
    pub fn any_exc_channel(&self) -> bool {
        self.exc_count > 0
    }

    /// Every job with an exception channel and its kernel end, in job order (the scan the KSC4 log replaced: the tests' oracle, the log's fallback, a
    /// stall report).
    pub fn exc_channels(&self) -> impl Iterator<Item = (JobId, abi::Handle)> + '_ {
        self.exc
            .iter()
            .enumerate()
            .filter_map(|(i, e)| Some((JobId(u32::try_from(i).ok()?), (*e)?)))
            .filter(|(j, _)| self.rec(*j).is_some())
    }

    /// Is `id` equal to `ancestor` or below it?
    pub fn is_within(&self, id: JobId, ancestor: JobId) -> bool {
        let mut cur = Some(id);
        while let Some(c) = cur {
            if c == ancestor {
                return true;
            }
            cur = self.parent(c);
        }
        false
    }

    pub fn limits(&self, id: JobId) -> Option<Limits> {
        Some(self.rec(id)?.limits)
    }

    pub fn sched(&self, id: JobId) -> Option<SchedLimits> {
        Some(self.rec(id)?.sched)
    }

    /// The most regions one address space of a process of `id` may hold: the smallest limit set on the job and its ancestors (`UNLIMITED` if none).
    pub fn region_limit(&self, id: JobId) -> u64 {
        let mut cur = Some(id);
        let mut lim = UNLIMITED;
        while let Some(c) = cur {
            match self.rec(c) {
                Some(r) => lim = lim.min(r.limits.regions),
                None => break,
            }
            cur = self.parent(c);
        }
        lim
    }

    /// Is the job NONPAGED (T323): is the flag set on it or on any ancestor? The pages of the VMOs charged to such a job are never chosen for reclaim or swap.
    /// A walk of the ancestors (at most the depth of the job tree), no allocation; a job that is gone is not NONPAGED.
    pub fn is_nonpaged(&self, id: JobId) -> bool {
        let mut cur = Some(id);
        while let Some(c) = cur {
            match self.rec(c) {
                Some(r) if r.nonpaged => return true,
                Some(_) => {}
                None => return false,
            }
            cur = self.parent(c);
        }
        false
    }

    /// Is the job's own NONPAGED flag set (T323; `is_nonpaged` also counts the ancestors')?
    pub fn is_nonpaged_own(&self, id: JobId) -> bool {
        self.rec(id).is_some_and(|r| r.nonpaged)
    }

    /// Set the job's own NONPAGED flag (T323; the caller has checked the swap resource). It is never cleared: the flag only ever adds pages to what reclaim
    /// and swap must leave alone. `NoSuchJob` for a job that is gone.
    pub fn set_nonpaged(&mut self, id: JobId) -> Result<(), JobError> {
        self.rec_mut(id).ok_or(JobError::NoSuchJob)?.nonpaged = true;
        Ok(())
    }

    /// Set the job's own limit on regions per address space (see `region_limit`; the calls set it through `Limits::regions`, AC3).
    pub fn set_region_limit(&mut self, id: JobId, regions: u64) -> Result<(), JobError> {
        let rec = self.rec_mut(id).ok_or(JobError::NoSuchJob)?;
        rec.limits.regions = regions;
        Ok(())
    }

    /// Set a job's scheduling limits. Each value may not exceed the parent's (PR2); lowering one lowers it in every
    /// descendant too (PR1), so the caller must then clamp the base priority of the threads in the subtree (see
    /// `is_within`).
    #[allow(clippy::indexing_slicing)] // INVARIANT: the job index was bounds-checked by the lookup
    pub fn set_sched(&mut self, id: JobId, s: SchedLimits) -> Result<(), SchedError> {
        let parent = self.rec(id).ok_or(SchedError::NoSuchJob)?.parent;
        // (an RT budget is a share of a 100 ms window: more than the window is meaningless, and without this the
        // root, which has no parent to bound it, could be given anything)
        if !(1..=63).contains(&s.max_prio)
            || !(1..=65536).contains(&s.cpu_weight)
            || s.rt_budget > RT_WINDOW_NS
        {
            return Err(SchedError::Invalid);
        }
        if let Some(p) = parent.and_then(|p| self.rec(p)) {
            if s.max_prio > p.sched.max_prio || s.rt_budget > p.sched.rt_budget {
                return Err(SchedError::AboveParent);
            }
        }
        for i in 0..self.recs.len() as u32 {
            let within = self.is_within(JobId(i), id);
            if let Some(r) = self.recs[i as usize].as_mut().filter(|_| within) {
                if JobId(i) == id {
                    r.sched = s;
                } else {
                    r.sched.max_prio = r.sched.max_prio.min(s.max_prio);
                    r.sched.rt_budget = r.sched.rt_budget.min(s.rt_budget);
                }
            }
        }
        Ok(())
    }

    pub fn usage(&self, id: JobId) -> Option<Usage> {
        Some(self.rec(id)?.usage)
    }

    /// Change a job's limits. Usage above a new limit is not an error: later charges fail until
    /// usage is back under it.
    ///
    /// The record replaces every limit the job has of its own, the region limit and the two I/O limits with the rest (AC3): a field the record did
    /// not set is [`UNLIMITED`], so a shorter record clears them.
    pub fn set_limits(&mut self, id: JobId, limits: Limits) -> Result<(), JobError> {
        let rec = self.rec_mut(id).ok_or(JobError::NoSuchJob)?;
        // (AC4: the creation-policy mask only grows; the whole call is refused, nothing changes)
        if rec.limits.deny & !limits.deny != 0 {
            return Err(JobError::Widened);
        }
        rec.limits = limits;
        Ok(())
    }

    /// The creation-policy mask that applies to `id` (AC4): its own `Limits::deny` OR every ancestor's, so a kind a job denies is denied to every job below it
    /// (J5: a child never has more than its parent allows). 0 for a job that does not exist.
    pub fn effective_deny(&self, id: JobId) -> u64 {
        let mut cur = Some(id);
        let mut mask = 0;
        while let Some(c) = cur {
            match self.rec(c) {
                Some(r) => mask |= r.limits.deny,
                None => break,
            }
            cur = self.parent(c);
        }
        mask
    }

    /// The payer of a creating call that charges `job` and makes objects of `kinds` (bits of `abi::deny`, never 0: every policed charge names what it makes; 0 is `Denied`),
    /// if the job's creation policy lets it (AC4, T329): [`JobError::Denied`] (ACCESS_DENIED) if the job's effective mask has any of the kinds. A [`Payer`] is
    /// the only way to charge a job for a new object (`ipc::Quota::new`), and the charge asks [`Jobs::policy`] again under the ledger, so a creating call cannot
    /// charge a job without naming its kind. It is the first of a creating call's charge checks, before anything is charged, reserved or allocated; it changes
    /// nothing. A job that does not exist is [`JobError::NoSuchJob`].
    pub fn admit(&self, job: JobId, kinds: u64) -> Result<Payer, JobError> {
        // (a policed charge names the kinds it makes: an admission of none would be an unpoliced payer no list holds, so it is refused)
        if kinds == 0 {
            return Err(JobError::Denied);
        }
        self.policy(job, kinds)?;
        // (a kind past bit 31 is no kind `abi::deny` has: refused as denied, never truncated)
        let kinds = u32::try_from(kinds).map_err(|_| JobError::Denied)?;
        Ok(Payer { job, kinds })
    }

    /// The one creation-policy check (T329): `Ok` when `job` exists and no job from it up to the root denies any of `kinds` (the union of the masks,
    /// [`Jobs::effective_deny`]). `kinds` 0 (an unpoliced charge, [`Payer::unpoliced`]) asks only that the job exists. Changes nothing.
    pub fn policy(&self, job: JobId, kinds: u64) -> Result<(), JobError> {
        if !self.exists(job) {
            return Err(JobError::NoSuchJob);
        }
        if self.effective_deny(job) & kinds != 0 {
            Err(JobError::Denied)
        } else {
            Ok(())
        }
    }

    /// Charge `n` of `r` to `id` and every ancestor; all or nothing.
    pub fn charge(&mut self, id: JobId, r: Resource, n: u64) -> Result<(), JobError> {
        self.check(id, r, n)?;
        // (the machine's own limit, after the jobs': a caller that sees QUOTA can free its own memory, one that sees NO_MEMORY can only back off)
        if r == Resource::Pages && n > self.commit_room() {
            return Err(JobError::NoCommit);
        }
        self.apply(id, r, n);
        self.charges = self.charges.wrapping_add(1);
        if matches!(r, Resource::Pages | Resource::Threads) {
            self.note_pressure();
        }
        Ok(())
    }

    /// Charge `frames` frames of kernel memory a job holds (its threads' kernel stacks, its processes' page tables: OD152) to `id`: their bytes
    /// (`FRAME_BYTES` each) as `KernelBytes` to the job and every ancestor, and the frames to the machine's commit (`kernel_frames`), all or
    /// nothing (J1). `Exceeded` (QUOTA) when a job would pass its kernel-bytes limit, `NoCommit` (NO_MEMORY) when the machine would pass its commit
    /// limit; nothing changes on `Err`.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: kernel_frames + frames <= commit_limit (checked) or the limit is UNLIMITED and the frames are bounded by RAM
    pub fn charge_frames(&mut self, id: JobId, frames: u64) -> Result<(), JobError> {
        let bytes = frames.saturating_mul(FRAME_BYTES);
        self.check(id, Resource::KernelBytes, bytes)?;
        if frames > self.commit_room() {
            return Err(JobError::NoCommit);
        }
        self.apply(id, Resource::KernelBytes, bytes);
        self.kernel_frames += frames;
        self.charges = self.charges.wrapping_add(1);
        self.note_pressure();
        Ok(())
    }

    /// Give back what `charge_frames` took (J2: once, by the caller's bookkeeping).
    pub fn credit_frames(&mut self, id: JobId, frames: u64) {
        debug_assert!(
            self.kernel_frames >= frames,
            "credit of more kernel frames than were charged"
        );
        self.kernel_frames = self.kernel_frames.saturating_sub(frames);
        self.credit(
            id,
            Resource::KernelBytes,
            frames.saturating_mul(FRAME_BYTES),
        );
        self.note_pressure();
    }

    /// `charge_frames` for the frames of the IOMMU's structures a job pays for (a domain's root and MSI table, its page tables, IOMMU-SPEC 5.3):
    /// the same charge, counted apart (`io_frames`) so the ledger can hold the rest of `kernel_frames` to the stacks and tables (J6 L6).
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: io_frames <= kernel_frames, bounded as charge_frames says
    pub fn charge_io_frames(&mut self, id: JobId, frames: u64) -> Result<(), JobError> {
        self.charge_frames(id, frames)?;
        self.io_frames += frames;
        Ok(())
    }

    /// Give back what `charge_io_frames` took.
    pub fn credit_io_frames(&mut self, id: JobId, frames: u64) {
        debug_assert!(
            self.io_frames >= frames,
            "credit of more IOMMU frames than were charged"
        );
        self.io_frames = self.io_frames.saturating_sub(frames);
        self.credit_frames(id, frames);
    }

    /// The IOMMU frames jobs pay for (`charge_io_frames`), a part of `kernel_frames`.
    pub fn io_frames(&self) -> u64 {
        self.io_frames
    }

    /// Would `n` more of `r` fit every limit along `id`'s chain? (`Exceeded`, `NoSuchJob`.)
    fn check(&self, id: JobId, r: Resource, n: u64) -> Result<(), JobError> {
        let mut cur = Some(id);
        while let Some(c) = cur {
            let rec = self.rec(c).ok_or(JobError::NoSuchJob)?;
            let limit = rec.limits.get(r);
            if limit != UNLIMITED && rec.usage.get(r).saturating_add(n) > limit {
                return Err(JobError::Exceeded);
            }
            cur = rec.parent;
        }
        Ok(())
    }

    /// Add `n` of `r` along `id`'s chain (after `check`).
    #[allow(clippy::arithmetic_side_effects, clippy::expect_used)] // INVARIANT: `check` found every record of the chain; a sum within a limit, or of an unlimited resource bounded by what exists
    fn apply(&mut self, id: JobId, r: Resource, n: u64) {
        let mut cur = Some(id);
        while let Some(c) = cur {
            let rec = self.rec_mut(c).expect("checked above");
            *rec.usage.slot(r) += n;
            cur = rec.parent;
        }
    }

    /// How much more of `r` a charge to `id` could take right now: the smallest room along the
    /// chain (`u64::MAX` if nothing limits it).
    pub fn room(&self, id: JobId, r: Resource) -> u64 {
        let mut room = UNLIMITED;
        if r == Resource::Pages {
            room = self.commit_room();
        }
        let mut cur = Some(id);
        while let Some(c) = cur {
            let Some(rec) = self.rec(c) else { return 0 };
            let limit = rec.limits.get(r);
            if limit != UNLIMITED {
                room = room.min(limit.saturating_sub(rec.usage.get(r)));
            }
            cur = rec.parent;
        }
        room
    }

    /// Set the job's own limits on I/O-mapped pages and on interrupt vectors (IOMMU-SPEC 5.3; `UNLIMITED` for none; the calls set them through `Limits`, AC3, and this is for the host tests).
    /// Usage above a new limit is not an error: later charges fail until usage is back under it.
    pub fn set_io_limits(
        &mut self,
        id: JobId,
        io_pages: u64,
        vectors: u64,
    ) -> Result<(), JobError> {
        let rec = self.rec_mut(id).ok_or(JobError::NoSuchJob)?;
        rec.limits.io_pages = io_pages;
        rec.limits.io_vectors = vectors;
        Ok(())
    }

    /// The limit on `r` that applies to `id`: the smallest set on the job and its ancestors (`UNLIMITED` if none).
    #[allow(clippy::indexing_slicing)] // INVARIANT: IoResource::index() < IO_RESOURCES
    pub fn io_limit(&self, id: JobId, r: IoResource) -> u64 {
        let mut cur = Some(id);
        let mut lim = UNLIMITED;
        while let Some(c) = cur {
            let Some(rec) = self.rec(c) else { break };
            lim = lim.min(rec.limits.io(r));
            cur = rec.parent;
        }
        lim
    }

    /// The job's own limit on `r` as set (not inherited).
    #[allow(clippy::indexing_slicing)] // INVARIANT: IoResource::index() < IO_RESOURCES
    pub fn io_own_limit(&self, id: JobId, r: IoResource) -> Option<u64> {
        Some(self.rec(id)?.limits.io(r))
    }

    /// What the job and everything below it use of `r`.
    #[allow(clippy::indexing_slicing)] // INVARIANT: IoResource::index() < IO_RESOURCES
    pub fn io_usage(&self, id: JobId, r: IoResource) -> Option<u64> {
        Some(self.rec(id)?.io_used[r.index()])
    }

    /// Charge `n` of `r` to `id` and every ancestor, all or nothing (J1): refused if the job or any ancestor would pass its own limit, which
    /// is the same as passing the smallest limit along the chain for the job's own usage.
    #[allow(
        clippy::indexing_slicing,
        clippy::arithmetic_side_effects,
        clippy::expect_used
    )] // INVARIANT: IoResource::index() < IO_RESOURCES; the record was checked to exist in the first pass; the first pass checked each sum against a limit below u64::MAX, or it is the unlimited case where usage is bounded by the window
    pub fn charge_io(&mut self, id: JobId, r: IoResource, n: u64) -> Result<(), JobError> {
        let i = r.index();
        let mut cur = Some(id);
        while let Some(c) = cur {
            let rec = self.rec(c).ok_or(JobError::NoSuchJob)?;
            let limit = rec.limits.io(r);
            if limit != UNLIMITED && rec.io_used[i].saturating_add(n) > limit {
                return Err(JobError::Exceeded);
            }
            cur = rec.parent;
        }
        let mut cur = Some(id);
        while let Some(c) = cur {
            let rec = self.rec_mut(c).expect("checked above");
            rec.io_used[i] = rec.io_used[i].saturating_add(n);
            cur = rec.parent;
        }
        Ok(())
    }

    /// Give back what `charge_io` took (J2: exactly once, by the caller's bookkeeping).
    #[allow(clippy::indexing_slicing)] // INVARIANT: IoResource::index() < IO_RESOURCES
    pub fn credit_io(&mut self, id: JobId, r: IoResource, n: u64) {
        let i = r.index();
        let mut cur = Some(id);
        while let Some(c) = cur {
            let Some(rec) = self.rec_mut(c) else { return };
            debug_assert!(rec.io_used[i] >= n, "credit of more than was charged");
            rec.io_used[i] = rec.io_used[i].saturating_sub(n);
            cur = rec.parent;
        }
    }

    /// Give back what `charge` took.
    pub fn credit(&mut self, id: JobId, r: Resource, n: u64) {
        let mut cur = Some(id);
        while let Some(c) = cur {
            let Some(rec) = self.rec_mut(c) else { return };
            let slot = rec.usage.slot(r);
            debug_assert!(*slot >= n, "credit of more than was charged");
            *slot = slot.saturating_sub(n);
            cur = rec.parent;
        }
        if matches!(r, Resource::Pages | Resource::Threads) {
            self.note_pressure();
        }
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;

    fn lim(p: u64, t: u64, g: u64) -> Limits {
        Limits {
            processes: p,
            threads: t,
            pages: g,
            ..Limits::UNLIMITED
        }
    }

    /// T254 (OD153 Q3): `charged_bytes` is the allocator's own answer for every request around every class edge and every run size: the class
    /// `slab::class_for` picks, or the run of frames `slab::run_order` gives. The two tables cannot drift apart.
    #[test]
    fn charged_bytes_is_the_allocators_class_or_run() {
        use crate::slab::{class_for, run_order, CLASS_SIZES};
        let mut sizes = std::vec![1u64, 2, 15];
        for &c in CLASS_SIZES.iter() {
            sizes.extend([c as u64 - 1, c as u64, c as u64 + 1]);
        }
        for order in 0..12u32 {
            let b = 4096u64 << order;
            sizes.extend([b - 1, b, b + 1]);
        }
        for size in sizes {
            let want = match class_for(size as usize, 1) {
                Some(i) => CLASS_SIZES[i] as u64,
                None => 4096u64 << run_order(size as usize, 1).unwrap(),
            };
            assert_eq!(charged_bytes(size), want, "a request of {size} bytes");
            assert!(charged_bytes(size) >= size);
        }
        assert_eq!(charged_bytes(0), 0, "no request, no allocation");
        assert_eq!(charged_bytes(u64::MAX), u64::MAX);
    }

    /// T254 (OD152, J1): a frame of kernel memory is kernel bytes to the job and a frame of the machine's commit, all or nothing: a job at its
    /// kernel-bytes limit is refused (`Exceeded`) whatever the commit, a machine at its commit limit is refused (`NoCommit`) whatever the job, and
    /// neither refusal moves either account. The pages of the job are not touched.
    #[test]
    fn kernel_frames_take_kernel_bytes_and_the_commit_all_or_nothing() {
        let mut j = Jobs::new();
        let a = j
            .create(
                JobId::ROOT,
                Limits {
                    kernel_bytes: 5 * FRAME_BYTES,
                    ..lim(UNLIMITED, UNLIMITED, 1)
                },
            )
            .unwrap();
        j.set_commit_limit(10);
        assert_eq!(j.charge_frames(a, 4), Ok(()));
        assert_eq!(j.usage(a).unwrap().kernel_bytes, 4 * FRAME_BYTES);
        assert_eq!(j.usage(a).unwrap().pages, 0, "no page of the job's");
        assert_eq!((j.kernel_frames(), j.committed()), (4, 4));
        // the job's limit: QUOTA, nothing moves
        assert_eq!(j.charge_frames(a, 2), Err(JobError::Exceeded));
        assert_eq!(
            (j.kernel_frames(), j.usage(a).unwrap().kernel_bytes),
            (4, 4 * FRAME_BYTES)
        );
        // the machine's: NO_MEMORY, nothing moves (the root job has no limit; the commit has six frames of room)
        assert_eq!(j.charge_frames(JobId::ROOT, 7), Err(JobError::NoCommit));
        assert_eq!(
            j.charge(JobId::ROOT, Resource::Pages, 7),
            Err(JobError::NoCommit),
            "pages and frames share the commit"
        );
        assert_eq!((j.kernel_frames(), j.committed()), (4, 4));
        assert_eq!(j.charge(JobId::ROOT, Resource::Pages, 6), Ok(()));
        assert_eq!(
            j.charge_frames(a, 1),
            Err(JobError::NoCommit),
            "the job has room, the machine has none"
        );
        j.credit(JobId::ROOT, Resource::Pages, 6);
        assert_eq!(j.charge_frames(a, 1), Ok(()));
        // a kernel-bytes limit of its own is not the derived one (a page limit of 1 would allow 512 bytes)
        assert_eq!(j.usage(a).unwrap().kernel_bytes, 5 * FRAME_BYTES);
        j.credit_frames(a, 5);
        assert_eq!((j.kernel_frames(), j.committed()), (0, 0));
        assert_eq!(j.usage(JobId::ROOT).unwrap().kernel_bytes, 0);
    }

    /// T255 (OD216): the kernel's own charges take the same commit as the jobs' pages and frames, all or nothing, with no job's usage moved; and
    /// the stack slots' frames count once, whether a charged thread or the kernel holds them.
    #[test]
    fn the_kernels_own_charges_and_idle_stacks_share_the_commit() {
        let mut j = Jobs::new();
        j.set_commit_limit(100);
        assert_eq!(j.charge_own(Own::Heap, 30), Ok(()));
        assert_eq!(j.charge_own(Own::Io, 10), Ok(()));
        assert_eq!(j.committed(), 40);
        assert_eq!(
            j.usage(JobId::ROOT).unwrap(),
            Usage::default(),
            "no job pays"
        );
        assert_eq!(
            j.charge(JobId::ROOT, Resource::Pages, 61),
            Err(JobError::NoCommit)
        );
        assert_eq!(j.charge_own(Own::Heap, 61), Err(JobError::NoCommit));
        assert_eq!(j.own(Own::Heap), 30, "a refusal changes nothing");
        assert_eq!(
            j.charge_own_upto(Own::Heap, 70),
            60,
            "the headroom takes what fits"
        );
        assert_eq!(j.commit_room(), 0);
        j.credit_own(Own::Heap, 60);
        // stack slots: 3 slots of frames, no thread: all the kernel's
        j.set_stack_frames(3 * STACK_FRAMES);
        assert_eq!(j.stack_own(), 3 * STACK_FRAMES);
        assert_eq!(j.committed(), 40 + 3 * STACK_FRAMES);
        // a thread charged takes its stack's frames from the kernel's charge: the commit does not move
        j.charge(JobId::ROOT, Resource::Threads, 1).unwrap();
        j.charge_frames(JobId::ROOT, STACK_FRAMES).unwrap();
        assert_eq!(j.stack_own(), 2 * STACK_FRAMES);
        assert_eq!(j.committed(), 40 + 3 * STACK_FRAMES);
        // more threads than slots (charged before their stacks are made): counted by the threads, never below zero for the kernel
        for _ in 0..3 {
            j.charge(JobId::ROOT, Resource::Threads, 1).unwrap();
            j.charge_frames(JobId::ROOT, STACK_FRAMES).unwrap();
        }
        assert_eq!(j.stack_own(), 0);
        assert_eq!(j.committed(), 40 + 4 * STACK_FRAMES);
        j.set_stack_frames(4 * STACK_FRAMES);
        assert_eq!(
            j.committed(),
            40 + 4 * STACK_FRAMES,
            "the new slot was paid for"
        );
        // the IOMMU's frames a job pays for are kernel frames, counted apart
        j.charge_io_frames(JobId::ROOT, 5).unwrap();
        assert_eq!(
            (j.io_frames(), j.kernel_frames()),
            (5, 4 * STACK_FRAMES + 5)
        );
        j.credit_io_frames(JobId::ROOT, 5);
        assert_eq!(j.io_frames(), 0);
        // a full commit with a free slot (a thread ended): a new thread takes it with no room in the commit, and the commit does not move
        j.credit(JobId::ROOT, Resource::Threads, 1);
        j.credit_frames(JobId::ROOT, STACK_FRAMES);
        let full = j.committed();
        j.set_commit_limit(full);
        assert_eq!((j.commit_room(), j.stack_own()), (0, STACK_FRAMES));
        j.charge(JobId::ROOT, Resource::Threads, 1).unwrap();
        j.charge_frames(JobId::ROOT, STACK_FRAMES)
            .expect("a thread that takes a free slot needs no room in the commit");
        assert_eq!(j.committed(), full);
        // with no free slot it does need room: NO_MEMORY
        j.charge(JobId::ROOT, Resource::Threads, 1).unwrap();
        assert_eq!(
            j.charge_frames(JobId::ROOT, STACK_FRAMES),
            Err(JobError::NoCommit)
        );
    }

    /// OD213 (8): the kernel-bytes limit is the job's own when set, and an eighth of the page limit when it is `KERNEL_BYTES_DERIVED`.
    #[test]
    fn the_kernel_bytes_limit_is_its_own_or_derived() {
        let derived = lim(UNLIMITED, UNLIMITED, 64);
        assert_eq!(derived.effective(Resource::KernelBytes), 64 * 512);
        assert_eq!(
            Limits::UNLIMITED.effective(Resource::KernelBytes),
            UNLIMITED
        );
        let own = Limits {
            kernel_bytes: 1 << 20,
            ..derived
        };
        assert_eq!(own.effective(Resource::KernelBytes), 1 << 20);
        let own_unlimited = Limits {
            kernel_bytes: UNLIMITED,
            ..derived
        };
        assert_eq!(own_unlimited.effective(Resource::KernelBytes), UNLIMITED);
    }

    #[test]
    fn the_root_is_unlimited_and_permanent() {
        let mut j = Jobs::new();
        assert_eq!(j.limits(JobId::ROOT), Some(Limits::UNLIMITED));
        assert_eq!(j.charge(JobId::ROOT, Resource::Pages, 1 << 40), Ok(()));
        j.credit(JobId::ROOT, Resource::Pages, 1 << 40);
        j.retain(JobId::ROOT);
        j.release(JobId::ROOT);
        j.release(JobId::ROOT); // (the kernel's own use is permanent: nothing changes it)
        assert!(j.exists(JobId::ROOT));
        assert_eq!(j.live(), 1);
    }

    #[test]
    fn a_charge_stops_at_the_limit_and_changes_nothing_when_it_fails() {
        let mut j = Jobs::new();
        let a = j.create(JobId::ROOT, lim(2, 4, 10)).unwrap();
        assert_eq!(j.charge(a, Resource::Processes, 2), Ok(()));
        assert_eq!(j.charge(a, Resource::Processes, 1), Err(JobError::Exceeded));
        assert_eq!(j.usage(a).unwrap().processes, 2);
        assert_eq!(j.charge(a, Resource::Pages, 10), Ok(()));
        assert_eq!(j.charge(a, Resource::Pages, 1), Err(JobError::Exceeded));
        j.credit(a, Resource::Pages, 4);
        assert_eq!(j.charge(a, Resource::Pages, 4), Ok(()));
        assert_eq!(j.charge(a, Resource::Pages, 1), Err(JobError::Exceeded));
        // the resources are independent
        assert_eq!(j.charge(a, Resource::Threads, 4), Ok(()));
        assert_eq!(j.charge(a, Resource::Threads, 1), Err(JobError::Exceeded));
    }

    #[test]
    fn a_child_is_bounded_by_every_ancestor() {
        let mut j = Jobs::new();
        let parent = j
            .create(JobId::ROOT, lim(UNLIMITED, UNLIMITED, 10))
            .unwrap();
        let child = j.create(parent, Limits::UNLIMITED).unwrap();
        let grand = j.create(child, lim(UNLIMITED, UNLIMITED, 100)).unwrap();
        assert_eq!(j.charge(grand, Resource::Pages, 10), Ok(()));
        // the grandchild's own limit (100) is no help: the grandparent allows 10 in all
        assert_eq!(j.charge(grand, Resource::Pages, 1), Err(JobError::Exceeded));
        assert_eq!(j.charge(child, Resource::Pages, 1), Err(JobError::Exceeded));
        // usage is visible at every level
        assert_eq!(j.usage(parent).unwrap().pages, 10);
        assert_eq!(j.usage(child).unwrap().pages, 10);
        assert_eq!(j.usage(grand).unwrap().pages, 10);
        // siblings share the parent's allowance
        let sibling = j.create(parent, Limits::UNLIMITED).unwrap();
        assert_eq!(
            j.charge(sibling, Resource::Pages, 1),
            Err(JobError::Exceeded)
        );
        j.credit(grand, Resource::Pages, 3);
        assert_eq!(j.charge(sibling, Resource::Pages, 3), Ok(()));
        assert_eq!(j.usage(parent).unwrap().pages, 10);
    }

    #[test]
    fn a_failed_charge_touches_no_level() {
        let mut j = Jobs::new();
        let top = j.create(JobId::ROOT, lim(UNLIMITED, UNLIMITED, 5)).unwrap();
        let low = j.create(top, Limits::UNLIMITED).unwrap();
        assert_eq!(j.charge(low, Resource::Pages, 6), Err(JobError::Exceeded));
        assert_eq!(j.usage(low).unwrap(), Usage::default());
        assert_eq!(j.usage(top).unwrap().pages, 0);
        assert_eq!(j.usage(top).unwrap().processes, 0);
    }

    #[test]
    fn lowering_a_limit_below_usage_blocks_new_charges_only() {
        let mut j = Jobs::new();
        let a = j.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
        j.charge(a, Resource::Pages, 8).unwrap();
        j.set_limits(a, lim(UNLIMITED, UNLIMITED, 4)).unwrap();
        assert_eq!(j.usage(a).unwrap().pages, 8);
        assert_eq!(j.charge(a, Resource::Pages, 1), Err(JobError::Exceeded));
        j.credit(a, Resource::Pages, 5); // 3 used
        assert_eq!(j.charge(a, Resource::Pages, 1), Ok(()));
        assert_eq!(j.charge(a, Resource::Pages, 1), Err(JobError::Exceeded));
    }

    #[test]
    fn records_live_until_their_last_use_and_free_their_parents_in_turn() {
        let mut j = Jobs::new();
        let a = j.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
        let b = j.create(a, Limits::UNLIMITED).unwrap();
        assert_eq!(j.live(), 3);
        j.release(a); // a's creator lets go: b still holds a
        assert!(j.exists(a));
        j.retain(b); // a process in b
        j.release(b); // b's creator lets go: the process still holds it
        assert!(j.exists(b) && j.exists(a));
        j.release(b); // the process ends: b goes, and with it b's hold on a
        assert!(!j.exists(b) && !j.exists(a));
        assert_eq!(j.live(), 1);
        // an old id never names a later job
        let c = j.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
        assert!(j.exists(c));
        assert_eq!(
            j.charge(JobId(77), Resource::Pages, 1),
            Err(JobError::NoSuchJob)
        );
        assert_eq!(
            j.create(JobId(77), Limits::UNLIMITED),
            Err(JobError::NoSuchJob)
        );
    }

    #[test]
    fn child_jobs_are_limited_and_counted_for_every_ancestor() {
        let mut j = Jobs::new();
        let top = j
            .create(
                JobId::ROOT,
                Limits {
                    jobs: 3,
                    ..Limits::UNLIMITED
                },
            )
            .unwrap();
        let a = j.create(top, Limits::UNLIMITED).unwrap();
        let b = j.create(a, Limits::UNLIMITED).unwrap(); // a grandchild counts for top too
        let c = j.create(top, Limits::UNLIMITED).unwrap();
        assert_eq!(j.usage(top).unwrap().jobs, 3);
        assert_eq!(j.create(a, Limits::UNLIMITED), Err(JobError::Exceeded));
        assert_eq!(j.create(top, Limits::UNLIMITED), Err(JobError::Exceeded));
        assert_eq!(j.live(), 5, "a refused job leaves no record");
        // a job's record goes when its last use does, and the count falls with it
        j.release(c);
        assert_eq!(j.usage(top).unwrap().jobs, 2);
        j.release(b);
        j.release(a);
        assert_eq!(j.usage(top).unwrap().jobs, 0);
        assert!(j.create(top, Limits::UNLIMITED).is_ok());
    }

    #[test]
    fn within_follows_the_tree() {
        let mut j = Jobs::new();
        let a = j.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
        let b = j.create(a, Limits::UNLIMITED).unwrap();
        let c = j.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
        assert!(j.is_within(b, a) && j.is_within(b, JobId::ROOT) && j.is_within(a, a));
        assert!(!j.is_within(a, b) && !j.is_within(c, a) && !j.is_within(b, c));
    }

    #[test]
    fn the_number_of_jobs_is_bounded() {
        let mut j = Jobs::new();
        let mut made = std::vec::Vec::new();
        loop {
            match j.create(JobId::ROOT, Limits::UNLIMITED) {
                Ok(id) => made.push(id),
                Err(e) => {
                    assert_eq!(e, JobError::TooManyJobs);
                    break;
                }
            }
        }
        assert_eq!(j.live(), MAX_JOBS);
        j.release(made.pop().unwrap());
        assert!(j.create(JobId::ROOT, Limits::UNLIMITED).is_ok());
    }

    /// An independent model: each job's usage is recomputed from per-job *own* charges by
    /// summing over its subtree, and a charge is allowed when every ancestor's recomputed total
    /// plus the new amount fits. Random operations on both, compared after every step.
    #[test]
    fn random_operations_agree_with_a_recomputing_model() {
        struct Model {
            parent: std::vec::Vec<Option<usize>>,
            alive: std::vec::Vec<bool>,
            limit: std::vec::Vec<u64>, // pages only (the other resources behave the same)
            own: std::vec::Vec<u64>,
        }
        impl Model {
            fn total(&self, i: usize) -> u64 {
                let mut t = self.own[i];
                for k in 0..self.parent.len() {
                    if k != i && self.alive[k] && self.below(k, i) {
                        t += self.own[k];
                    }
                }
                t
            }
            fn below(&self, mut k: usize, anc: usize) -> bool {
                while let Some(p) = self.parent[k] {
                    if p == anc {
                        return true;
                    }
                    k = p;
                }
                false
            }
            fn allows(&self, i: usize, n: u64) -> bool {
                let mut cur = Some(i);
                while let Some(c) = cur {
                    if self.limit[c] != UNLIMITED && self.total(c) + n > self.limit[c] {
                        return false;
                    }
                    cur = self.parent[c];
                }
                true
            }
        }
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut rnd = move |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        let mut j = Jobs::new();
        let mut ids = std::vec![JobId::ROOT];
        let mut m = Model {
            parent: std::vec![None],
            alive: std::vec![true],
            limit: std::vec![UNLIMITED],
            own: std::vec![0],
        };
        // (the model recomputes every total, which is slow under Miri: fewer steps there)
        let steps = if cfg!(miri) { 100 } else { 20_000 };
        for _ in 0..steps {
            let i = rnd(ids.len() as u64) as usize;
            match rnd(6) {
                0 if ids.len() < 40 => {
                    let limit = if rnd(3) == 0 { UNLIMITED } else { rnd(30) };
                    let id = j.create(ids[i], lim(UNLIMITED, UNLIMITED, limit)).unwrap();
                    ids.push(id);
                    m.parent.push(Some(i));
                    m.alive.push(true);
                    m.limit.push(limit);
                    m.own.push(0);
                }
                1 | 2 => {
                    let n = rnd(8);
                    let want = m.allows(i, n);
                    let got = j.charge(ids[i], Resource::Pages, n).is_ok();
                    assert_eq!(got, want, "charge {n} to job {i}");
                    if want {
                        m.own[i] += n;
                    }
                }
                3 => {
                    let n = rnd(m.own[i] + 1);
                    j.credit(ids[i], Resource::Pages, n);
                    m.own[i] -= n;
                }
                4 => {
                    let limit = if rnd(3) == 0 { UNLIMITED } else { rnd(30) };
                    j.set_limits(ids[i], lim(UNLIMITED, UNLIMITED, limit))
                        .unwrap();
                    m.limit[i] = limit;
                }
                _ => {}
            }
            for (k, &id) in ids.iter().enumerate() {
                assert_eq!(j.usage(id).unwrap().pages, m.total(k), "usage of job {k}");
            }
        }
    }
}
