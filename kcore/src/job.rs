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

use crate::sync::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use alloc::vec::Vec;
use falloc::Reserved;

/// How deep the job tree may be (SCHED-SMP-SPEC 3.11, OD407 (1)): the root is level 1, and a `job_create` whose job would be the 17th level is refused
/// ([`JobError::TooDeep`], NO_MEMORY). Every walk of a job's ancestors is bounded by it.
pub const JOB_DEPTH_MAX: u32 = 16;

/// The job slots one chunk of the table holds (the directory's growth: [`JobDir`]).
pub const JOB_CHUNK: u32 = 64;

/// The dead jobs' slots a refused creating call unlinks itself before it tries once more (KLIM1).
pub const JOB_INLINE_UNLINK: usize = 16;
/// The slots, heads or objects one step of a walk over the job table looks at (KW1: a bound on one call's work; OD407): a walk keeps its cursor and goes
/// on in the next step.
pub const JOB_WALK_BUDGET: usize = 256;

/// The most job slots any table can have: the stock cells' encoding names a job in 29 bits, one value being "no job" (`ledger`).
pub const JOB_SLOTS_MAX: u32 = crate::ledger::JOB_SLOTS_MAX;

/// "No limit" for any resource.
pub const UNLIMITED: u64 = u64::MAX;

/// The kernel heap one thread record holds beyond its kernel stack (the thread, its scheduler entry, start
/// state, wait and handle bookkeeping, and the kernel crate's own entry, `KERNEL_THREAD_BYTES`, which holds the thread's slot in the donation graph, TTB2, its futex node (NR10: the sleeper's place in the futex table, so that no futex call allocates), the section of the call the thread sleeps in, ORG4, with its room for wakes given back, `Section::idle`, and, WN2, what is made with the thread: its own section, `kcore::observe::Section::new_own` with its two rooms of `OWN_NOTES` entries, and its set of kept calls, `kcore::parkedset::ParkedSet`), charged to the thread's job as `KernelBytes` for
/// as long as the thread lives (T294). The heap is counted as the allocator charges it (`charged_bytes`), amortised over the tables' growth.
/// Held by `ksys/tests/record_bytes.rs` (a counting allocator, with the threads pinned, the worst case of the run queue's index, T339: 4096 fails it at 32 threads, which held 5852 each since TTB2) and, on the machine, by the suite's
/// `kernel_records_are_charged_for_what_they_hold` (T254).
pub const THREAD_RECORD_BYTES: u64 = THREAD_BASE_BYTES + THREAD_SECTION_BYTES;
/// The records' part of [`THREAD_RECORD_BYTES`].
pub const THREAD_BASE_BYTES: u64 = 7296;
/// The section a thread's call can hold, made or taken from its hart while the call runs or is preempted (HR2): the heap of a section fitted for a call,
/// as the allocator charges it. One per thread: a thread holds at most one full section, or a hot call's buffers (which are part of this size), wherever it can
/// leave its hart. Held by `kcore/tests/section_size.rs` against the measured heap.
pub const THREAD_SECTION_BYTES: u64 = 12_544;
/// What a thread's FP and vector register state costs (`fp::FP_STATE_BYTES` and `fp::vec_state_bytes(vlenb)`), charged with the thread when it is made and given back
/// when it ends, so that a thread's first use of either unit never meets a limit (T388): a job at its limit refuses the thread (QUOTA) and does not kill a thread that
/// is already running. The machine's vector register length is known only at boot: the kernel sets this once, before the first user thread (`set_thread_state_bytes`);
/// the host builds leave it at 0.
static THREAD_STATE_BYTES: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// Set what a thread's register state is charged (boot, once, before any user thread is made).
pub fn set_thread_state_bytes(bytes: u64) {
    THREAD_STATE_BYTES.store(bytes, core::sync::atomic::Ordering::Relaxed);
}

/// What a thread's register state is charged with the thread (`set_thread_state_bytes`).
pub fn thread_state_bytes() -> u64 {
    THREAD_STATE_BYTES.load(core::sync::atomic::Ordering::Relaxed)
}
/// The part of `THREAD_RECORD_BYTES` the kernel crate holds itself and the host cannot build: the thread's entry in the kernel's thread table
/// (its record in the thread table, the thread's slot in the donation graph (TTB2) and its boxed context). `kernel/src/thread.rs` asserts at compile time that the
/// parts fit (`klock::ttab::node_bytes`, `charged_bytes`); `ksys/tests/record_bytes.rs` adds it to what the host measures.
pub const KERNEL_THREAD_BYTES: u64 = 2176;
/// The same for one process record (the record, its handle table, its address space and the first chunk and spare of its map of regions),
/// charged with the process; its page tables are kernel frames (`charge_frames`). Held by `ksys/tests/record_bytes.rs` (1024 fails it). 2048 to 2560 (VID1: a
/// region holds a `VmoRef`, so the first chunk of the map of regions is bigger: the host test measured 3680 bytes held against 3224 charged), to 2688 (NR5, NR6: the
/// space holds its calls in flight and the ranges a REPLACE reserves, and the token of the last refusal: 3808 held against 3736 charged).
pub const PROCESS_RECORD_BYTES: u64 = 2688;
/// The same for one VMO record (its slot in the store, and what its page index and its list of mappings hold with their first entries: the
/// first chunk and spare of each), charged with the VMO object; each leaf of its index is `pagemap::LEAF_BYTES` more. Since T305 B a VMO made
/// is a family made, so it pays for the family's own heap too (its chunk of slots and the kernel's cell, `vmofam::FAMILY_CELL_BYTES`; a child
/// joins its source's family and pays the same, a bound). Held by `kcore/tests/record_bytes.rs` (3072 fails it), which since OF6 gives every VMO it measures a
/// 32-byte display name, the cell the name is kept in (`Vmos::set_name`) being part of what the record pays for. 3712 to 3776 (KLIM2: an `FMap`'s spare chunks moved into a list of their own behind a box, made at the first `reserve`, so each map of the VMO holds one more small block: 64 bytes a VMO, measured). 3776 to 4032 (VID1: the VMO's uid, and a `VmoRef` where each mapping and region held a bare id: with two regions of a one-page VMO in a family of its own the heap grew by 736 bytes a VMO and the old figure fell 193 short at 64 VMOs, measured).
/// 4032 to 4480 (STR1: a VMO's file record, made by the first content size: the content size, the time, the append hold with its counts of waiters and the map of streams, 384 bytes in a
/// 512-byte class, held by `kcore/tests/record_bytes.rs`, which gives every VMO it measures a content size).
/// 4480 to 4480 + [`HOLD_NODE_BYTES`] (STR14: the file record's append-hold node, a node of the donation graph; the node is made with the record, so a VMO pays for it whether or not its content size is set yet, a bound).
pub const VMO_RECORD_BYTES: u64 = 4480 + HOLD_NODE_BYTES;
/// What a stream's object is charged beyond the object itself (STR1): its record in the VMO's file (a box of the stream's words and its seek hold, 336 bytes in a 512-byte class)
/// and its place in the file's map of streams, as the map's chunks share it.
/// 1024 to 1024 + [`HOLD_NODE_BYTES`] (STR14: the stream's seek-hold node).
pub const STREAM_RECORD_BYTES: u64 = 1024 + HOLD_NODE_BYTES;
/// What a hold's node in the donation graph holds of the heap (STR14), as the allocator charges it: its slot in the graph (the node's lock and body, in a box of its own) and its record
/// in the table of hold nodes (`klock::holdtab::node_bytes`). The size as measured, which the kernel asserts equal at build time (`kernel/src/thread.rs`: the slot's charged size and the
/// record's, 512 and 16); the host's graph keeps its nodes elsewhere, so `kcore/tests/record_bytes.rs`
/// measures the records without them and this is the bound's own part.
pub const HOLD_NODE_BYTES: u64 = 528;
/// What the kernel's directory keeps for one job slot beyond the [`JobSlot`] itself: the job's lock and body (`klock::Spin<JobBody>`, class `JOB`), as an upper
/// bound the kernel asserts at build time (`kernel/src/kmem.rs`), as `kernel/src/vmofam.rs` does for a family's cell. KLIM1.
pub const KERNEL_JOB_SLOT_EXTRA: u64 = 448;
/// The kernel heap one job holds (KLIM1, OD407 (1)), charged to the job's payer as `KernelBytes` with the job's object, for as long as the job lives: its slot of the
/// directory (the record and the lock, as the heap's size class charges a slot) **twice over**, because a chunk of slots is made whole and is never
/// freed (so the table holds room for jobs at up to twice their number, as a family's table does, `klock::famtab`), and its place in its parent's list
/// of children (`fmap::entry_bytes`, the `u32` slot index). Held by `kcore/tests/record_bytes.rs` (a counting allocator over
/// the table's growth, `a_jobs_slot_and_place_in_its_parents_list_are_paid_for`) and, on the machine, by the kernel's build-time size asserts (`kernel/src/kmem.rs`).
pub const JOB_RECORD_BYTES: u64 =
    2 * charged_bytes(core::mem::size_of::<JobSlot>() as u64 + KERNEL_JOB_SLOT_EXTRA)
        + crate::fmap::entry_bytes(core::mem::size_of::<u32>());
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
    /// Bytes of the messages and packets queued in this job's channel ends and ports, and the buffers of its asynchronous read requests. A socket's data is not here: its pages are its maker's
    /// `KernelBytes` (OD429).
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
    /// No job slot is free and the table is full (at most the objects backstop), or no chunk could be made for one (NO_MEMORY, at once: a call waits
    /// for nothing; the collector's unlink gives the slots of dead jobs back, [`Jobs::unlink_pending`]).
    TooManyJobs,
    /// The new job would be the 17th level of the tree ([`JOB_DEPTH_MAX`]; NO_MEMORY, SCHED-SMP-SPEC 3.11).
    TooDeep,
    /// The charge is within every job's limit but would take the machine's committed pages past its commit limit (RAM less the kernel's
    /// reserve, OD192): the machine has no memory to give.
    NoCommit,
    /// The job's effective creation-policy mask (its own OR every ancestor's) has the kind of the object being made (AC4): ACCESS_DENIED, nothing charged or made.
    Denied,
    /// `set_limits` would clear a bit of the job's own creation-policy mask (AC4): a widening, as rights never grow back: ACCESS_DENIED, nothing changed.
    Widened,
}

impl JobError {
    /// The status a refusal reports (OD188, KERNEL-V1-SPEC 4.7): a limit of the job or of an ancestor is QUOTA; a full table of job slots (the objects
    /// backstop) and a tree too deep are NO_MEMORY (the machine has no more to give; SCHED-SMP-SPEC 3.11); a job that is gone is BAD_STATE.
    pub const fn status(self) -> abi::status::Status {
        match self {
            JobError::Exceeded => abi::status::Status::Quota,
            JobError::TooManyJobs | JobError::TooDeep | JobError::NoCommit => {
                abi::status::Status::NoMemory
            }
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

/// One job's body (LGS3, OD313): what changes only with the job tree's structure, under the job's own lock (class `JOB`, one instance per job: the
/// record's index; after `OBJ`, `VMO` and `VMOSTORE` and before `PI` in the order, never two held). The counters are the ledger's
/// ([`crate::ledger::Ledger`], atomics with a per-hart stock) and the read-mostly words every charge and creation reads are atomics beside it
/// (`Hot`), each written under this lock: so a charge, a creation's admission and a process's end take no lock of any job.
pub struct JobBody {
    /// The limits as set (`job_set_limits`; the derived kernel-bytes limit kept as asked, `KERNEL_BYTES_DERIVED`): what the JOB topic reports
    /// and what a lowering's widening check compares with. The ledger holds the effective ones.
    limits: Limits,
    /// The ids of the job's **own** processes (T335 F, LGS3: not those of the jobs below it, so a process's create and end take its job's lock
    /// alone, never an ancestor's): what `job_kill` and a job's exception channel visit, by a cursor of the job and the process id ([`Walk`]).
    /// The job's child jobs are beside it, in `Hot::children`.
    members: crate::fmap::FSet<u64>,
    /// The memory-pressure objects this job pays for (ORG2, K18, LA3 O4): listed here by `memory_pressure_create` under this lock and unlisted by the
    /// object's destruction, so the walk that brings them to the level ([`Jobs::pressure_next`], the collector's) finds them with no list of the registry's.
    /// An object that is charged to no one is listed under the root job.
    pressure_objs: crate::fmap::FSet<crate::object::ObjId>,
    /// The pagers this job pays for (OMM1, LA5 review M4: what replaced the pager table for the dead-pager scan and the leak checks): listed by
    /// `pager_create` after the object exists (room made first, so the insert allocates nothing under this lock, KT9) and unlisted by the pager's
    /// destruction (`ksys::pager::pager_destroyed`). A walk copies a few under this lock, lets it go, and takes each pager's `OBJ` with its generation.
    pagers: crate::fmap::FSet<crate::object::ObjId>,
    /// The job's child jobs, by slot index (KLIM1, OD407 (1)): changed only under this job's lock. A child is put in by `create` (room made first,
    /// `FSet::reserve`, so a refusal changes nothing) in the take that stores its first use, and taken out by the collector's unlink
    /// ([`Jobs::unlink_pending`]) **before** its slot is used again: so a slot is never in two jobs' sets, and a walk under this lock that retains
    /// an entry holds this job's child. A child whose last use went stays in the set until then; the walks skip it (`Jobs::try_retain`).
    children: crate::fmap::FSet<u32>,
    /// Moves every time the job's scheduling limits are set or lowered ([`Jobs::set_sched`], OLF4, P28): a priority set against a maximum read
    /// with an older generation is looked at again. Under the job's lock, with the limits.
    sched_gen: u64,
}

impl JobBody {
    /// The body of a job slot with no job (and of the root job before its first change): unlimited, no process, no child.
    pub const fn new() -> JobBody {
        JobBody {
            limits: Limits::UNLIMITED,
            members: crate::fmap::FSet::new(),
            pressure_objs: crate::fmap::FSet::new(),
            pagers: crate::fmap::FSet::new(),
            children: crate::fmap::FSet::new(),
            sched_gen: 0,
        }
    }
}

impl Default for JobBody {
    fn default() -> Self {
        JobBody::new()
    }
}

/// The directory of job slots (KLIM1, OD407 (1); the shape of `iodomain::DomDir`): the table of every job's record, made of chunks of [`JOB_CHUNK`] slots that
/// **never move and are never freed**, so a reader's `&JobSlot` stays good for as long as the directory lives. One publish of a chunk (a `Release` store
/// of its address) covers every table at once (the ledger's counters, the hot words, the heads and the CPU accounting: all in the slot), and a lock-free
/// reader that holds a use of a job (JBO1's reader rule) finds its slot initialised: a slot's chunk is published before `take` can return its index.
/// The kernel's is `klock::jobdir`, the host's `HostJobDir`.
///
/// **Free slots.** `take` returns a free index (the directory grows by one chunk when none is free, the growth failing with no memory: `None`), `give`
/// takes one back. A slot is given back only after the collector's unlink took it out of its parent's child list ([`Jobs::unlink_pending`]), so a slot
/// in a parent's set is never also a free one.
pub trait JobDir: Send + Sync {
    /// Slot `i`, if its chunk is made.
    fn slot(&self, i: u32) -> Option<&JobSlot>;
    /// KLIM12: how many slot lookups there have been, where the directory counts them (the host's, for the tests that show what a call touches); 0 elsewhere.
    fn lookups(&self) -> u64 {
        0
    }
    /// A free slot's index, growing the directory by a chunk if none is free; `None` when the directory is full (its capacity, the objects backstop) or no
    /// chunk could be made. The slot is the caller's until `give`.
    fn take(&self) -> Option<u32>;
    /// Give slot `i` back (its record is reset, no reader holds it, it is in no job's child list).
    fn give(&self, i: u32);
    /// The slots made so far: the high-water mark. Every walk over the slots stops here, never at the capacity.
    fn published(&self) -> u32;
    /// The most slots the directory will ever have: below [`JOB_SLOTS_MAX`].
    fn capacity(&self) -> u32;
    /// Run `f` on slot `i`'s body with its lock held (nothing for a slot whose chunk is not made). The kernel's are `klock::Spin`s of class `JOB`,
    /// instance the index; the host's are mutexes. Never two at once: no path holds two (each walk takes one level at a time), and `f` takes no other
    /// lock.
    fn locks(&self, i: u32, f: &mut dyn FnMut(&mut JobBody));
}

#[cfg(feature = "std-cells")]
pub use crate::stdcells::HostJobDir;

/// One job slot (see [`JobDir`]): everything the table keeps for a job index, so that a job's parts are reached with one lookup.
pub struct JobSlot {
    /// The ledger's counters, limits and stock cells' count (`ledger::Ledger`).
    rec: crate::ledger::Rec,
    /// The read-mostly words every charge and creation reads.
    hot: Hot,
    /// The job head (JBO1).
    head: crate::jobhead::JobHead,
    /// The CPU accounting record (SCHED-SMP-SPEC 4.10).
    sched: crate::jobsched::JobSched,
    /// Takes of the slot's lock since boot (`debug_stat` 355: the suite's process churn below a job takes no lock of the jobs above it).
    takes: AtomicU64,
    /// The directory's free list word (`klock::slotpool::Links`), read and written only by the directory.
    link: AtomicU32,
}

impl JobSlot {
    /// A free slot: no job, unlimited, no use.
    pub fn new() -> JobSlot {
        JobSlot {
            rec: crate::ledger::Rec::new(),
            hot: Hot::new(),
            head: crate::jobhead::JobHead::new(),
            sched: crate::jobsched::JobSched::new(),
            takes: AtomicU64::new(0),
            link: AtomicU32::new(u32::MAX),
        }
    }

    /// The parent a freed job's slot is to be taken out of (`Hot::unlink_parent`), while it waits on the unlink stack.
    pub(crate) fn unlink_parent(&self) -> Option<u32> {
        self.hot
            .unlink_parent
            .load(Ordering::Acquire)
            .checked_sub(1)
    }

    pub(crate) fn rec(&self) -> &crate::ledger::Rec {
        &self.rec
    }

    pub(crate) fn head(&self) -> &crate::jobhead::JobHead {
        &self.head
    }

    pub(crate) fn sched(&self) -> &crate::jobsched::JobSched {
        &self.sched
    }

    /// The slot's lock was taken (the directory's `locks` counts it).
    pub fn note_take(&self) {
        self.takes.fetch_add(1, Ordering::Relaxed);
    }

    /// Takes of the slot's lock since boot.
    pub fn takes(&self) -> u64 {
        self.takes.load(Ordering::Relaxed)
    }

    /// The word the directory's free list is linked through.
    pub fn link(&self) -> &AtomicU32 {
        &self.link
    }
}

impl Default for JobSlot {
    fn default() -> Self {
        JobSlot::new()
    }
}

/// The end of the unlink stack ([`Jobs::unlink_pending`]): no slot has this index.
const UNLINK_NIL: u32 = u32::MAX;

/// The read-mostly words of one job slot (LGS3), read with no lock by every charge's policy check, a thread's priority clamp and the reclaim's
/// NONPAGED check; written under the job's lock (or, before the job is reachable, by its creator under its parent's lock).
struct Hot {
    /// Holders of this id (see the module comment): a job object, a process, a VMO, a child job, a charged object, a swap area's scope, a walk's
    /// cursor. Raised with no lock by a holder of a use (or, by a walk, only while it is not 0: [`Jobs::try_retain`]); the holder of the last frees
    /// the record.
    uses: AtomicU32,
    /// The job's own creation-policy mask (`Limits::deny`).
    deny: AtomicU64,
    /// The job's own limit on regions per address space (`Limits::regions`).
    regions: AtomicU64,
    /// The job's own NONPAGED flag (T323): never cleared while the job lives.
    nonpaged: AtomicBool,
    /// The scheduling limits, packed (`pack_sched`): one word, so a reader never sees two halves of two settings.
    sched: AtomicU64,
    /// The job's level in the tree (KLIM1, SCHED-SMP-SPEC 3.11): the root is 1, a child is its parent's plus 1, at most [`JOB_DEPTH_MAX`]. Written by
    /// `create` before the job is reachable, 0 while the slot is free.
    depth: AtomicU8,
    /// The next slot on the unlink stack ([`UNLINK_NIL`] at the bottom): written by `free_record` before it pushes the slot, read by `pop_unlink` of any consumer
    /// before its compare-and-swap (so possibly of a slot being popped by another, whose pop then fails on the count).
    unlink_next: AtomicU32,
    /// The parent the dead job's slot is to be taken out of (its index plus one), kept by `free_record` since the head's own `parent` is reset with the
    /// record. Only meaningful while the slot is on the unlink stack.
    unlink_parent: AtomicU32,
    /// STR6: the job's count of the dirty pages it pays for (`crate::dirty::Level`): its subtree's pages of pager's files it pays for.
    lvl: crate::dirty::Level,
}

impl Hot {
    fn new() -> Hot {
        Hot {
            uses: AtomicU32::new(0),
            deny: AtomicU64::new(0),
            regions: AtomicU64::new(UNLIMITED),
            nonpaged: AtomicBool::new(false),
            sched: AtomicU64::new(0),
            depth: AtomicU8::new(0),
            unlink_next: AtomicU32::new(UNLINK_NIL),
            unlink_parent: AtomicU32::new(0),
            lvl: crate::dirty::Level::new(),
        }
    }
}

/// `SchedLimits` in one word: `max_prio` (8 bits), `cpu_weight` (17 bits: at most 65536), `rt_budget` (the rest: at most `RT_WINDOW_NS`, 27 bits).
fn pack_sched(s: SchedLimits) -> u64 {
    u64::from(s.max_prio) | (u64::from(s.cpu_weight) & 0x1_ffff) << 8 | s.rt_budget << 25
}

fn unpack_sched(w: u64) -> SchedLimits {
    SchedLimits {
        max_prio: (w & 0xff) as u8,
        cpu_weight: ((w >> 8) & 0x1_ffff) as u32,
        rt_budget: w >> 25,
    }
}

const _: () = assert!(RT_WINDOW_NS < 1 << 39);

/// Where a walk of the listed memory-pressure objects ([`Jobs::pressure_next`]) or of the listed pagers ([`Jobs::pager_next`]) is: a job's index and the
/// object after which to go on in it. A step does no more than [`JOB_WALK_BUDGET`] looks at the index of the jobs that list something (KLIM11) and takes of a job's lock, and copies no more than the caller's room: `ended` says the walk
/// is over (a step that copied nothing is not necessarily the end).
#[derive(Debug, Clone, Copy, Default)]
pub struct PressureCursor {
    job: u32,
    after: Option<crate::object::ObjId>,
    ended: bool,
}

impl PressureCursor {
    /// The start of a walk.
    pub const fn start() -> PressureCursor {
        PressureCursor {
            job: 0,
            after: None,
            ended: false,
        }
    }

    /// The slot the walk stands on (the next step looks at it first).
    pub const fn slot(&self) -> u32 {
        self.job
    }

    /// Has the walk looked at every slot (to the high-water mark of the table when it last looked)?
    pub const fn ended(&self) -> bool {
        self.ended
    }
}

/// The job ledger (OD313, LGS3): the counters and the per-hart stock ([`crate::ledger::Ledger`]), the job tree's structure under per-job locks
/// ([`JobDir`], [`JobBody`]), the read-mostly words beside them, the job heads (JBO1) and a share of the machine's state (LGS2). Every
/// operation takes `&self`: a charge or a credit takes no lock at all, a change of the tree takes the lock of each job it changes, one at a time.
/// A `Jobs` is a handle (a clone is another handle to the same ledger): the registry keeps one to credit a destroyed object's job at once.
#[derive(Clone)]
pub struct Jobs(alloc::sync::Arc<Tree>);

/// What a [`Jobs`] handle names.
struct Tree {
    ledger: crate::ledger::Ledger,
    /// STR6: for each hart, the job (slot index plus one) that refused the last charge of pages or move of a writer's pages made on it, 0 for none: read and cleared by [`Jobs::take_refusal`] in the same
    /// non-preemptible stretch (the kernel's section, interrupts off), so that a stream write that is refused at a limit can read that job's count for its `a2` (STR25).
    ///
    /// (A cell is its hart's alone, written and read in one non-preemptible stretch of that hart, so it has no order to check against another thread's: it is a plain `core` atomic, which loom and shuttle
    /// do not track. A tracked one costs the checkers an object each, and there are `MAX_HARTS` of them in every `Jobs`: the in-flight, observer and hot-creation models ran 2 to 7 times as long,
    /// the streams epic's gate, 2026-12-25.)
    refusal: alloc::boxed::Box<[core::sync::atomic::AtomicU32]>,
    /// Every job's record: the ledger's counters, the hot words, the heads, the CPU accounting and the per-job locks (KLIM1: one directory of chunks that
    /// never move; the ledger, the heads and the CPU table are views of it).
    dir: alloc::sync::Arc<dyn JobDir>,
    /// KLIM12: what each hart has run for jobs and not yet added to their records (`jobsched::CpuCells`): a job that ends hands its share up its chain.
    cpu: alloc::sync::Arc<crate::jobsched::CpuCells>,
    live: AtomicUsize,
    /// What belongs to the machine and not to a job (LGS2, `crate::machine`): the commit and its limit, the frames of kernel memory jobs pay for,
    /// the kernel's own accounts, the stack slots' frames, the heap's account and grant, the swap areas' slot maps and the pressure cell. All
    /// atomics, shared: the kernel keeps a share for good (`kmem::machine`). A page charge is charged to the jobs first, then to the commit.
    machine: alloc::sync::Arc<crate::machine::Machine>,
    /// The job heads (JBO1, OD336 (3), `crate::jobhead`), one per slot: the ledger writes a head's `parent` before the record is reachable and
    /// its `obj` under the job's lock (`object_made`, `object_gone`), and resets it when the record is freed; every other reader and writer reaches
    /// the heads with no lock (`JobsAt::heads`; the kernel keeps a share for good, `kmem::job_heads`).
    heads: alloc::sync::Arc<crate::jobhead::JobHeads>,
    /// The unlink stack (KLIM1, KLIM13): a Treiber stack of the slots of jobs whose record was freed and that are still in their parents' child lists,
    /// linked through `Hot::unlink_next`. The word is `(pops << 32) | first slot` ([`UNLINK_NIL`] in the low half: none). A push (`free_record`, any hart, any
    /// lock held) is one compare-and-swap that keeps the count; a pop ([`Jobs::unlink_pending`], any number of consumers at once) reads the first slot's
    /// link and moves the head to it with one compare-and-swap that raises the count, so a pop that was delayed while its slot was taken, given back and
    /// pushed again finds the count moved and tries again (no ABA). A slot's link is read before the compare-and-swap that proves it still the head's: the
    /// slots' memory is never freed, so the read is of live memory. No lock, flag or busy bit: a consumer holds the one slot it popped and nothing else.
    unlink: AtomicU64,
}

pub use crate::swapmap::SWAP_AREAS_MAX;
/// A swap slot's number is `area << SWAP_AREA_SHIFT | local`, where `area` is the number the swap pager's pager has (never 0): the page index holds one word
/// (`pagemap::SWAP_SLOT_MAX`), and a fault on a page whose slot names an area that is gone is a pager's death.
pub const SWAP_AREA_SHIFT: u32 = 40;
/// The most slots one swap area has: 2^34, 64 TiB of 4 KiB pages (KLIM7, OD407 (7)). An encoding figure: a slot's local number is below `1 << SWAP_AREA_SHIFT`, and the
/// area's state word counts up to 2^35 uses (the slots in use and the operations in flight).
pub const SWAP_SLOTS_MAX: u64 = 1 << 34;

/// What a swap area's slot map answers (`Jobs::swap_attach`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SwapAttach {
    Ok,
    /// The area number is 0 or too large for the slot's encoding, the count is 0 or over `SWAP_SLOTS_MAX`.
    Invalid,
    /// An area of that number was attached already (alive or dead), or `SWAP_AREAS_MAX` areas are.
    Exists,
    NoMemory,
    /// The map's bytes would take the paying job or an ancestor past its kernel-bytes limit (QUOTA, KLIM7).
    Quota,
}

/// The job ledger as code that charges reaches it (T311, OD231; LGS3): the ledger itself (a `Jobs`, the host tests), or the kernel's way to it, which
/// takes no lock (`kmem::LazyJobs`, a memory section's ledger: they mark the hart as inside a ledger bracket for the frame ledger's audit, J6).
pub trait JobsAt {
    /// The ledger.
    fn ledger(&mut self) -> &Jobs;
    /// A preemption point between two steps of a walk over the job table (KLIM1, KW1: a step looks at [`JOB_WALK_BUDGET`] slots): the kernel's lets go of the
    /// ledger's gate if this holds it and passes `irq::window()`; the caller holds no lock and no gate of its own. The default does nothing (the host).
    fn step_point(&mut self) {}
    /// The ledger's counters for a change that **only moves** a charge between jobs or a use count and changes no frame and no commit (STR5: a store's fault that makes a clean page of a pager's
    /// VMO the storing job's, `Jobs::transfer`; the block of payers' bytes): reached **with no gate** in the kernel, so that a fault takes no `JOBS` for it (OD224 (2), OD231: a fault on
    /// committed memory takes neither `JOBS` nor `FRAME`). What keeps the frame ledger's audit exact is not that the totals do not move (a stock fill moves the root's pages counter by a batch, a payer
    /// block's charge its kernel bytes, a release may free a job's record) but that the caller is inside a family's section, **interrupts off**, which the audit's `quiesce` never stops in the middle: call it
    /// only there. The default is `ledger()` (the host).
    fn counters(&mut self) -> &Jobs {
        self.ledger()
    }
    /// Run `f` on the ledger (one bracket of the frame ledger's audit around it in the kernel, when the caller is not in one already). `f` takes no
    /// object's lock.
    fn with(&mut self, f: &mut dyn FnMut(&Jobs)) {
        f(self.ledger())
    }
    /// The job heads (JBO1), reached with no lock: the ledger's own (a `Jobs`), or the kernel's share of them (`kmem::job_heads`).
    fn heads(&self) -> &crate::jobhead::JobHeads;
    /// The machine's state (LGS2, `crate::machine`: the commit, the heap's account, the swap slot maps), reached with no lock: the ledger's own, or
    /// the kernel's share (`kmem::machine`).
    fn machine(&self) -> &crate::machine::Machine;
    /// The processes in job `id` and below it ([`Jobs::processes`]: one `SeqCst` load of the counter), read with no lock and outside the kernel's
    /// gate (LGS3: NO_PROCESSES's check, `crate::ipc::sync_job_signals`, reads it before and under a job object's `OBJ`, which is never taken inside
    /// the gate).
    fn processes(&self, id: JobId) -> u64;
    /// Run `f`, the build of an index leaf a VMO's job paid for ahead (OD228, `Vmo::put`): what it allocates is paid for by the promise. The
    /// ledger's own marks it in `crate::pagemap::PROMISED_BUILDS` (the host's sections build one at a time); the kernel's session marks the hart
    /// instead, since builds of unrelated families run at once.
    fn promised_build(&mut self, f: &mut dyn FnMut()) {
        crate::pagemap::promised_build(f)
    }
    /// The start of a page fault's commit of a grow-down stack (KLIM4, OD407 (4), amending OD192 point 3): the charges made until `growth_end` are the
    /// stack's and are not counted as a fault's charge (`debug_stat` 265, which counts what OD224 Q2(a) forbids: a fault that charges for anything else).
    /// The mark is the kernel's count of charges on this hart now; the host has none.
    fn growth_begin(&mut self) -> u64 {
        0
    }
    /// The end of what `growth_begin` marked.
    fn growth_end(&mut self, _mark: u64) {}
}

impl JobsAt for Jobs {
    fn ledger(&mut self) -> &Jobs {
        self
    }

    fn heads(&self) -> &crate::jobhead::JobHeads {
        &self.0.heads
    }

    fn machine(&self) -> &crate::machine::Machine {
        &self.0.machine
    }

    fn processes(&self, id: JobId) -> u64 {
        Jobs::processes(self, id)
    }

    fn with(&mut self, f: &mut dyn FnMut(&Jobs)) {
        // (the host's order oracle: `f` stands inside the kernel's ledger gate, which sits at `JOB`'s place in the order: nothing before it but
        // no lock of an earlier class is taken inside it, and it is not entered under `IOMMU` or `FRAME`, `crate::order`)
        crate::order::check_gate();
        let _h = crate::order::hold(crate::order::After::Job);
        f(self)
    }
}

/// A borrowed handle is a ledger too (LGS3: every method of `Jobs` takes `&self`), for a caller already where it may reach the ledger (inside
/// the kernel's gate, say) that must pass it as a `JobsAt`.
impl JobsAt for &Jobs {
    fn ledger(&mut self) -> &Jobs {
        self
    }

    fn heads(&self) -> &crate::jobhead::JobHeads {
        &self.0.heads
    }

    fn machine(&self) -> &crate::machine::Machine {
        &self.0.machine
    }

    fn processes(&self, id: JobId) -> u64 {
        Jobs::processes(self, id)
    }

    fn with(&mut self, f: &mut dyn FnMut(&Jobs)) {
        // (the host's order oracle: `f` stands inside the kernel's ledger gate, which sits at `JOB`'s place in the order: nothing before it but
        // no lock of an earlier class is taken inside it, and it is not entered under `IOMMU` or `FRAME`, `crate::order`)
        crate::order::check_gate();
        let _h = crate::order::hold(crate::order::After::Job);
        f(self)
    }
}

impl dyn JobsAt + '_ {
    /// Make a swap area's map for `slots` slots and charge it to `payer` (KLIM7): the bytes first, in the ledger's gate (QUOTA or NO_MEMORY with nothing made), then
    /// the blocks, **outside it** with no lock held and a preemption point ([`JobsAt::step_point`]) after each [`crate::swapmap::BLOCKS_PER_STEP`] blocks. **What
    /// bounds the work**: the blocks the area's slots need, which the payer's quota and the commit limit have admitted, and 2^34 slots are 33,289 blocks. The
    /// caller attaches the map ([`Jobs::swap_attach_with`]) or gives it up ([`dyn JobsAt::swap_discard`]).
    pub fn swap_prepare(
        &mut self,
        payer: JobId,
        slots: u64,
    ) -> Result<crate::swapmap::Held, SwapAttach> {
        use crate::swapmap::{Blocks, Held, Layout, BLOCKS_PER_STEP};
        let bytes = self.at(|j| j.swap_charge_map(payer, slots))?;
        let lay = Layout::new(slots);
        let made = Blocks::try_new(&lay, &mut || self.step_point());
        let made = match made {
            Ok(b) => crate::fbox::FBox::try_new_or_back(b),
            Err(b) => Err(b),
        };
        match made {
            Ok(map) => Ok(Held::prepared(map, bytes, payer)),
            Err(mut partial) => {
                while !partial.release(BLOCKS_PER_STEP) {
                    self.step_point();
                }
                self.at(|j| j.swap_given_back(Some(payer), bytes, false));
                Err(SwapAttach::NoMemory)
            }
        }
    }

    /// Give up a map (a prepared one an attach refused, or a retired place's): its blocks dropped a few at a time with a preemption point between, then the bytes
    /// credited to the payer in the ledger's gate and, for a map that was an area's, the use its place held of the payer's job released.
    pub fn swap_discard(&mut self, mut held: crate::swapmap::Held) {
        while !held.release(crate::swapmap::BLOCKS_PER_STEP) {
            self.step_point();
        }
        self.at(|j| j.swap_given_back(held.payer(), held.bytes(), held.was_attached()));
    }

    /// Reap every retired swap place (KLIM7; the collector's step, and an attach's before it makes a map): the map taken out and dropped a few blocks at a time
    /// with a preemption point between, the payer credited, the place given back. Holds no lock and no gate between steps. **What bounds the work**: the places
    /// retired (at most 32 at a time; one that retires meanwhile is found by the next call) and each one's blocks. Returns the places given back.
    pub fn swap_reap(&mut self) -> usize {
        let mut n = 0usize;
        while let Some(mut held) = self.machine().swap().claim_retired() {
            while !held.release(crate::swapmap::BLOCKS_PER_STEP) {
                self.step_point();
            }
            self.at(|j| {
                j.swap_given_back(held.payer(), held.bytes(), true);
                j.machine().swap().vacate(&held);
            });
            n = n.saturating_add(1);
        }
        n
    }

    /// `with`, returning what `f` gives.
    #[allow(clippy::expect_used)] // INVARIANT: `with` runs its closure once
    pub fn at<R>(&mut self, f: impl FnOnce(&Jobs) -> R) -> R {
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

/// A walk of a job's subtree (LGS3): the jobs in pre-order from the target, each child list read under its job's lock, one job at a time; in each job
/// its own processes by id. The cursor is the job and the last process id (`after`); the walk holds a use of the job it stands on (so the job, and
/// the chain above it to the target, cannot be freed under it: each job holds a use of its parent), which [`Jobs::walk_next`] moves along and gives
/// back at the end, and [`Jobs::walk_end`] gives back when the caller stops early. A job made below the target after the walk began is visited if the
/// cursor has not passed its place; a job that dies before the cursor reaches it is not (a dying job has no process: each holds a use).
#[derive(Debug)]
#[must_use = "a walk holds a use of the job it stands on: step it to its end or give it back with `Jobs::walk_end`"]
pub struct Walk {
    target: JobId,
    job: JobId,
    after: u64,
    /// The walk holds a use of `job` (false once it ended).
    held: bool,
    /// [`Jobs::sched_walk_step`] has clamped the job the walk stands on (the target's own limits are set before the walk begins).
    entered: bool,
}

/// One step of [`Jobs::sched_walk_step`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SchedStep {
    /// The next process of the subtree, with the `max_prio` its job now has (read once for the process: its threads are held to it).
    Process { pid: u64, job: JobId, max_prio: u8 },
    /// The step's budget of jobs is used: a preemption point, then step again.
    More,
    /// The walk has ended (its use given back).
    End,
}

impl Walk {
    /// Has the walk ended (its use given back)?
    pub fn ended(&self) -> bool {
        !self.held
    }

    /// The job whose subtree is walked.
    pub fn target(&self) -> JobId {
        self.target
    }
}

#[cfg(feature = "std-cells")]
impl Default for Jobs {
    fn default() -> Self {
        Jobs::new()
    }
}

mod dirty_acct;

impl Jobs {
    /// A ledger with only the root job (held by the kernel), on a machine of its own (`Machine::host`), with the host's directory ([`HostJobDir`]) and stocks.
    #[cfg(feature = "std-cells")]
    pub fn new() -> Jobs {
        Jobs::with_machine(alloc::sync::Arc::new(crate::machine::Machine::host()))
    }

    /// A ledger as [`Jobs::new`] whose directory holds at most `slots` jobs (the root's slot included): the tests that fill a table.
    #[cfg(feature = "std-cells")]
    pub fn with_capacity(slots: u32) -> Jobs {
        Jobs::with_machine_capacity(
            alloc::sync::Arc::new(crate::machine::Machine::host()),
            slots,
        )
    }

    /// A ledger with only the root job charging the machine `machine`, with the host's directory ([`HostJobDir`], its default capacity) and a stock for each
    /// of the machine's harts.
    #[cfg(feature = "std-cells")]
    pub fn with_machine(machine: alloc::sync::Arc<crate::machine::Machine>) -> Jobs {
        Jobs::with_machine_capacity(machine, HostJobDir::DEFAULT_CAPACITY)
    }

    /// [`Jobs::with_machine`] with a directory of at most `slots` jobs.
    #[cfg(feature = "std-cells")]
    pub fn with_machine_capacity(
        machine: alloc::sync::Arc<crate::machine::Machine>,
        slots: u32,
    ) -> Jobs {
        let harts = machine.commit().harts().count();
        Jobs::with_parts(
            machine,
            alloc::boxed::Box::new(crate::ledger::HostStocks::new(harts)),
            alloc::sync::Arc::new(HostJobDir::with_capacity(slots)),
        )
    }

    /// A ledger with only the root job charging `machine`, its harts' stocks in `stocks` and its job slots in `dir` (the kernel's: its per-hart records
    /// and the chunked directory with `klock` spinlocks of class `JOB`). The root takes the directory's first slot (index 0), whose body is unlimited, as
    /// `JobBody::new` makes it.
    #[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under (the one ledger is made once, at boot)
    pub fn with_parts(
        machine: alloc::sync::Arc<crate::machine::Machine>,
        stocks: alloc::boxed::Box<dyn crate::ledger::Stocks>,
        dir: alloc::sync::Arc<dyn JobDir>,
    ) -> Jobs {
        let harts = stocks.count();
        // (the ledger takes the root's slot, and the stock cells' encoding must name every slot the directory may ever have)
        let ledger = crate::ledger::Ledger::with_stocks(
            stocks,
            alloc::sync::Arc::clone(&dir),
            crate::ledger::Config::KERNEL,
        );
        if let Some(root) = dir.slot(0) {
            root.hot.uses.store(1, Ordering::Relaxed);
            root.hot.depth.store(1, Ordering::Relaxed);
            root.hot
                .sched
                .store(pack_sched(SchedLimits::ROOT), Ordering::Relaxed);
        }
        let heads =
            alloc::sync::Arc::new(crate::jobhead::JobHeads::on(alloc::sync::Arc::clone(&dir)));
        // (KLIM12: the harts' pending CPU time, 64 bytes a hart, boot memory)
        let cpu = alloc::sync::Arc::new(crate::jobsched::CpuCells::new(
            alloc::sync::Arc::clone(&dir),
            harts,
        ));
        Jobs(alloc::sync::Arc::new(Tree {
            // (every hart the machine can have, not the harts counted now: the harts come online after the ledger is made, and a refusal on one of them must not be lost: STR6)
            refusal: (0..harts.max(crate::harts::MAX_HARTS))
                .map(|_| core::sync::atomic::AtomicU32::new(0))
                .collect(),
            ledger,
            dir,
            cpu,
            live: AtomicUsize::new(1),
            machine,
            heads,
            unlink: AtomicU64::new(u64::from(UNLINK_NIL)),
        }))
    }

    /// The job slots made so far: the high-water mark of the table, where every walk over the slots stops (never the capacity).
    pub fn slots(&self) -> usize {
        self.0.dir.published() as usize
    }

    /// The most job slots the table will ever have.
    pub fn capacity(&self) -> usize {
        self.0.dir.capacity() as usize
    }

    /// The harts' pending CPU time (KLIM12): what `jobsched::JobSchedTable::over` shares.
    pub fn cpu_cells(&self) -> &alloc::sync::Arc<crate::jobsched::CpuCells> {
        &self.0.cpu
    }

    /// The directory of job slots: what the CPU accounting table (`jobsched::JobSchedTable::on`) and the kernel's debug reports share.
    pub fn dir(&self) -> &alloc::sync::Arc<dyn JobDir> {
        &self.0.dir
    }

    /// The machine's state (LGS2).
    pub fn machine(&self) -> &crate::machine::Machine {
        &self.0.machine
    }

    /// A share of the machine's state (the kernel keeps one for good at boot).
    pub fn machine_shared(&self) -> &alloc::sync::Arc<crate::machine::Machine> {
        &self.0.machine
    }

    /// The job heads (JBO1): the share the kernel keeps for good at boot (`kmem::job_heads`) and the host tests' `UserState` holds for its sweep's roots.
    pub fn heads_shared(&self) -> &alloc::sync::Arc<crate::jobhead::JobHeads> {
        &self.0.heads
    }

    /// The job heads (JBO1), as `JobsAt::heads` gives them.
    pub fn heads(&self) -> &crate::jobhead::JobHeads {
        &self.0.heads
    }

    /// The counters and the stock (LGS1): the models' and the reports' view.
    pub fn counters(&self) -> &crate::ledger::Ledger {
        &self.0.ledger
    }

    /// Is this handle the same ledger as `other`?
    pub fn same(&self, other: &Jobs) -> bool {
        alloc::sync::Arc::ptr_eq(&self.0, &other.0)
    }

    /// Run `f` with the calling hart's index, on that hart (`commit::Harts::pinned`: the kernel's with interrupts off), so that the ledger's stock is
    /// the hart's own for all of `f`.
    #[allow(clippy::expect_used)] // INVARIANT: `pinned` runs its closure once
    fn on_hart<R>(&self, f: impl FnOnce(usize) -> R) -> R {
        let mut f = Some(f);
        let mut out = None;
        self.0.machine.commit().harts().pinned(&mut |h| {
            if let Some(f) = f.take() {
                out = Some(f(h));
            }
        });
        out.expect("`Harts::pinned` runs its closure")
    }

    /// Run `f` on job `id`'s body under its lock (`None` for a slot whose chunk is not made).
    #[allow(clippy::expect_used)] // INVARIANT: `JobDir::locks` runs its closure once for a slot in a made chunk
    fn locked<R>(&self, id: JobId, f: impl FnOnce(&mut JobBody) -> R) -> Option<R> {
        let mut f = Some(f);
        let mut out = None;
        self.0.dir.locks(id.index(), &mut |b| {
            if let Some(f) = f.take() {
                out = Some(f(b));
            }
        });
        out
    }

    fn hot(&self, id: JobId) -> Option<&Hot> {
        self.0.dir.slot(id.index()).map(|s| &s.hot)
    }

    /// Job `id`'s one object was made (JBO1, OD336 (1)): its head names it from now on, before the object's first handle exists (under the job's lock).
    /// A job has one object: one made for a job that has one already is a caller's bug (debug-asserted). An object made for a job that already counts
    /// processes or child job objects (a host world's job made before its object; never the running kernel's, whose objects are made with their jobs
    /// and the root's before its first process) must take its structure reference at once: true says so, and the caller retains the object after this
    /// (no object is taken under a job's lock), before its first handle, so the rule "the object holds one reference on itself while `direct > 0`"
    /// holds from the object's first moment.
    #[must_use = "true: the caller takes the object's structure reference"]
    pub fn object_made(&self, id: JobId, obj: crate::object::ObjId) -> bool {
        let heads = &self.0.heads;
        let _ = self.locked(id, |_| {
            debug_assert!(heads.obj(id).is_none(), "a job has one object (JBO1)");
            heads.set_obj(id, Some(obj));
        });
        heads.direct(id) > 0
    }

    /// Job `id`'s object was destroyed (JBO1, the destruction's step (b)): its head names no object (under the job's lock), and the use of the record
    /// the object held goes (the record is freed here if that was the last, and its head reset).
    pub fn object_gone(&self, id: JobId) {
        let heads = &self.0.heads;
        let _ = self.locked(id, |_| heads.set_obj(id, None));
        self.release(id);
    }

    /// Job `id`'s object as its head names it, read under the job's lock (JBO1's scan rule: a scan that holds nothing reads it here, then takes the
    /// object's `OBJ` after letting the job's lock go, one lock at a time).
    pub fn object_of(&self, id: JobId) -> Option<crate::object::ObjId> {
        let heads = &self.0.heads;
        self.locked(id, |_| heads.obj(id)).flatten()
    }

    /// Charge the map of an area of `slots` slots to `payer` (KLIM7): its bytes ([`crate::swapmap::SwapMap::map_bytes`]) as kernel bytes to the job and every
    /// ancestor, all or nothing. The counters and the hart's stock, no lock. Returns the bytes. `Quota` when a job would pass its kernel-bytes limit, `NoMemory`
    /// for any other refusal; nothing changes on `Err`. The caller makes the map afterwards ([`dyn JobsAt::swap_prepare`]).
    pub fn swap_charge_map(&self, payer: JobId, slots: u64) -> Result<u64, SwapAttach> {
        if slots == 0 || slots > SWAP_SLOTS_MAX {
            return Err(SwapAttach::Invalid);
        }
        let bytes = crate::swapmap::SwapMap::map_bytes(slots);
        match self.charge(payer, Resource::KernelBytes, bytes) {
            Ok(()) => Ok(bytes),
            Err(JobError::Exceeded) => Err(SwapAttach::Quota),
            Err(_) => Err(SwapAttach::NoMemory),
        }
    }

    /// Give back what [`Jobs::swap_charge_map`] took (the map was dropped, or its place was reaped): the bytes credited to the payer, and the use the area held of
    /// the payer's job released if `held_use` (an attached area's map). The credit and the release take no lock; a release may free the payer's record.
    pub fn swap_given_back(&self, payer: Option<JobId>, bytes: u64, held_use: bool) {
        if let Some(j) = payer {
            self.credit(j, Resource::KernelBytes, bytes);
            if held_use {
                self.release(j);
            }
        }
    }

    /// Attach swap area `area` with `slots` slots (T324), its map (`held`, from [`dyn JobsAt::swap_prepare`]: made, and charged to its payer, outside this
    /// call) put in the area's place, the area's scope retained and the commit limit raised by `slots`. The payer's job is retained until the map is reaped
    /// (the area's death does not end it: its slots in use stay until their pages go). On a refusal `held` is left in place (the caller drops it, a few
    /// blocks at a time, [`dyn JobsAt::swap_discard`]) and nothing has changed. Attaches and deaths may run at once (OMM1: an attach reserves its place by a
    /// compare-and-swap, `crate::swapmap`); claims and frees of slots take no lock.
    pub fn swap_attach_with(
        &self,
        area: u64,
        slots: u64,
        scope: Option<JobId>,
        held: &mut Option<crate::swapmap::Held>,
    ) -> SwapAttach {
        if area == 0 || area >= 1 << 20 || slots == 0 || slots > SWAP_SLOTS_MAX {
            return SwapAttach::Invalid;
        }
        let m = &self.0.machine;
        let Some(mut h) = held.take() else {
            return SwapAttach::NoMemory;
        };
        let (payer, bytes) = (h.payer(), h.bytes());
        let Some(map) = h.take_map() else {
            *held = Some(h);
            return SwapAttach::NoMemory;
        };
        if let Some(j) = payer {
            self.retain(j);
        }
        match m
            .swap()
            .attach_map((area, slots), scope, (payer, bytes), map)
        {
            Ok(()) => {}
            Err((why, map)) => {
                if let Some(j) = payer {
                    self.release(j);
                }
                h.restore_map(map);
                *held = Some(h);
                return match why {
                    crate::swapmap::Attached::Exists => SwapAttach::Exists,
                    _ => SwapAttach::NoMemory,
                };
            }
        }
        if let Some(j) = scope {
            self.retain(j);
        }
        m.commit().add_swap(slots);
        crate::swap::set_on();
        m.note();
        SwapAttach::Ok
    }

    /// The host tests' attach: a map made here, charged to the root (no limit), the retired places reaped first.
    #[cfg(feature = "std-cells")]
    pub fn swap_attach(&self, area: u64, slots: u64, scope: Option<JobId>) -> SwapAttach {
        let mut jobs: &Jobs = self;
        let at: &mut dyn JobsAt = &mut jobs;
        at.swap_reap();
        let mut held = match at.swap_prepare(JobId::ROOT, slots) {
            Ok(h) => Some(h),
            Err(e) => return e,
        };
        let r = self.swap_attach_with(area, slots, scope, &mut held);
        if let Some(h) = held {
            at.swap_discard(h);
        }
        r
    }

    /// Swap area `area` died (its swap pager did, T324; KERNEL-V1-SPEC 4.7 as amended 2026-12-01): no slot is handed out from it any more and the commit
    /// limit falls by its slots. What is committed stays (a commit that no longer fits is refused from now on); the slots in use are given back, one by one, as
    /// their pages go. Returns the slots the area had; 0 for an area that is unknown or died before.
    pub fn swap_kill(&self, area: u64) -> u64 {
        let m = &self.0.machine;
        let Some((n, scope)) = m.swap().kill(area) else {
            return 0;
        };
        m.commit().remove_swap(n);
        if let Some(j) = scope {
            self.release(j);
        }
        m.note();
        n
    }

    /// A free slot of `area` (a global slot number), now in use; `None` when the area is full, dead or unknown. Never allocates; takes no lock
    /// (`crate::swapmap`: the swap paths reach it through `JobsAt::machine`).
    pub fn swap_alloc(&self, area: u64) -> Option<u64> {
        self.0.machine.swap().alloc(area)
    }

    /// Give back a slot (a global number) that is in use: its page went, or the write that reserved it was given up. Accepted for a dead area too. A slot that
    /// is not in use is a bug of the caller (`false`; nothing changes).
    pub fn swap_free(&self, slot: u64) -> bool {
        self.0.machine.swap().free(slot)
    }

    /// Is `slot` (a global number) in use?
    pub fn swap_in_use(&self, slot: u64) -> bool {
        self.0.machine.swap().in_use(slot)
    }

    /// The slots in use in all areas, dead ones too (the audit: pages on swap plus writes in flight, J6).
    pub fn swap_used(&self) -> u64 {
        self.0.machine.swap().used()
    }

    /// The slots the commit counts: those of the areas that are alive.
    pub fn swap_slots(&self) -> u64 {
        self.0.machine.commit().swap_limit()
    }

    /// Does the area exist and live?
    pub fn swap_alive(&self, area: u64) -> bool {
        self.0.machine.swap().alive(area)
    }

    /// Does the live area `area` take pages charged to `job`: it has no scope, or the job is the scope or below it.
    pub fn swap_covers(&self, area: u64, job: JobId) -> bool {
        self.0
            .machine
            .swap()
            .live_scopes()
            .any(|(a, s)| a == area && s.is_none_or(|s| self.is_within(job, s)))
    }

    /// Does any live area take pages charged to `job`? (A page of a job no area covers is never chosen for swap.)
    pub fn swap_any_covers(&self, job: JobId) -> bool {
        self.0
            .machine
            .swap()
            .live_scopes()
            .any(|(_, s)| s.is_none_or(|s| self.is_within(job, s)))
    }

    /// The slots of the areas that died, in all.
    pub fn swap_lost(&self) -> u64 {
        self.0.machine.swap().lost()
    }

    /// The free slots of the areas that are alive (they back committed pages not yet touched: the ledger's L4).
    pub fn swap_free_slots(&self) -> u64 {
        self.0.machine.swap().free_slots()
    }

    /// Does the live area `area` have a free slot?
    pub fn swap_has_room(&self, area: u64) -> bool {
        self.0.machine.swap().has_room(area)
    }

    /// Is `area` a swap area (alive, or dead with pages still on it)?
    pub fn swap_is_area(&self, area: u64) -> bool {
        self.0.machine.swap().is_area(area)
    }

    /// Is any swap area alive?
    pub fn swap_any_alive(&self) -> bool {
        self.0.machine.swap().any_alive()
    }

    /// The bits of an area's map agree with its count (the audit: the host tests', it reads every word).
    #[cfg(feature = "std-cells")]
    pub fn swap_audit(&self) -> Result<(), alloc::string::String> {
        self.0.machine.swap().audit()
    }

    /// The commit term of the pressure input (OD308): the free commit as it would stand with the heap's headroom at its target, `room + ordinary -
    /// target` (saturating), the heap's ordinary headroom read from its account (`crate::machine`). No limit set (`UNLIMITED`) stays unlimited.
    pub fn pressure_commit(&self) -> u64 {
        match self.commit_room() {
            UNLIMITED => UNLIMITED,
            room => room
                .saturating_add(self.0.machine.heap().ordinary())
                .saturating_sub(crate::heapacct::HEADROOM_TARGET),
        }
    }

    /// The heap's ordinary headroom (the pressure input's float, OD308: the heap's account itself, read with no lock).
    pub fn heap_float(&self) -> u64 {
        self.0.machine.heap().ordinary()
    }

    /// The level the pressure objects show (a new object starts at it: `kcore::pressure::PressureCell::shown`).
    pub fn pressure_shown(&self) -> crate::pressure::Level {
        self.0
            .machine
            .pressure()
            .map_or(crate::pressure::Level::Normal, |c| c.shown())
    }

    /// The level of memory pressure now (`Normal` where no cell is set).
    pub fn pressure_level(&self) -> crate::pressure::Level {
        self.0
            .machine
            .pressure()
            .map_or(crate::pressure::Level::Normal, |c| c.level())
    }

    /// Charges made since the ledger was made (`charge`, `charge_frames`, `charge_thread`, `charge_heap_grant`; T311), on every hart: a count only, so a
    /// holder can say whether a stretch of its work charged anything (a fault never charges, KERNEL-V1-SPEC 4.7 as amended 2026-11-30 and OD224 (2)).
    pub fn charges(&self) -> u64 {
        self.0.ledger.charges()
    }

    /// The charges counted on hart `hart` (a page fault's section reads its own hart's before and after: the section is not moved, its family's lock
    /// keeps interrupts off).
    pub fn charges_on(&self, hart: usize) -> u64 {
        self.0.ledger.charges_on(hart)
    }

    /// The calling hart's index, as the ledger counts it (`commit::Harts::here`).
    pub fn here(&self) -> usize {
        self.0.machine.commit().harts().here()
    }

    /// The machine's commit limit in pages: RAM less the kernel's reserve, plus the slots of the swap areas attached and alive (T324).
    pub fn commit_limit(&self) -> u64 {
        self.0.machine.commit_limit()
    }

    /// Set the machine's commit limit (at boot: RAM frames less the kernel's reserve). Usage above a new limit is not an error: later charges fail
    /// until usage is back under it.
    pub fn set_commit_limit(&self, pages: u64) {
        self.0.machine.set_commit_limit(pages);
    }

    /// Pages committed machine-wide: the root job's page usage, which holds every job's (J1), the frames of kernel stacks, page tables and IOMMU
    /// structures jobs pay for in kernel bytes (`kernel_frames`), the kernel's own charges: its heap and its IOMMU frames ([`Own`]), the stack
    /// slots' frames no thread pays for (`stack_own`) and the heap's grant: the commit counter's exact count (LGS2: `crate::commit`, its
    /// harts' stock not counted).
    pub fn committed(&self) -> u64 {
        self.0.machine.committed()
    }

    /// Charge `frames` of commit for the heap's frames of index leaves promised to a VMO (OD228: a VMO is charged its index when it is made, and a
    /// page touched later builds a leaf with no charge, so the heap's frames for it are committed here): `NoCommit` (nothing changes) when the
    /// machine would pass its limit. Held as a grant until the kernel hands it to the heap (`Machine::take_heap_grant`).
    pub fn charge_heap_grant(&self, frames: u64) -> Result<(), JobError> {
        self.on_hart(|h| {
            self.0.machine.charge_heap_grant(frames)?;
            self.0.ledger.note_charge(h);
            Ok(())
        })
    }

    /// The grant `charge_heap_grant` made, moved into `Own::Heap` alone: the caller adds it to its own model of the heap's promised headroom (the host
    /// tests; the kernel moves it into the machine's heap account in one move, `Machine::take_heap_grant`).
    pub fn take_heap_grant(&self) -> u64 {
        self.0.machine.take_heap_grant_own()
    }

    /// The grant not yet handed to the heap.
    pub fn heap_grant(&self) -> u64 {
        self.0.machine.heap_grant()
    }

    /// The kernel's own charge in account `a`.
    pub fn own(&self, a: Own) -> u64 {
        self.0.machine.own(a)
    }

    /// Charge `frames` to the kernel's own account `a` against the commit limit: `NoCommit` (nothing changes) when the machine would pass it. A heap
    /// growth or a frame of the IOMMU's own takes its commit here, so a commit and a growth can never both be promised the same frame (OD216).
    pub fn charge_own(&self, a: Own, frames: u64) -> Result<(), JobError> {
        self.on_hart(|_| self.0.machine.charge_own(a, frames))
    }

    /// As much of `frames` as the commit has room for, charged to account `a` (the heap's headroom, topped up as far as the commit allows); returns it.
    pub fn charge_own_upto(&self, a: Own, frames: u64) -> u64 {
        self.on_hart(|_| self.0.machine.charge_own_upto(a, frames))
    }

    /// Give back what `charge_own` took (J2: once, when the frames are freed).
    pub fn credit_own(&self, a: Own, frames: u64) {
        self.on_hart(|_| self.0.machine.credit_own(a, frames));
    }

    /// The frames the kernel-stack slots hold now (set by the stack allocator as it makes or returns a slot, under its slot lock): the part no thread
    /// pays for, and the commit, follow (`Machine::set_stack_frames`, lock-free).
    pub fn set_stack_frames(&self, frames: u64) {
        self.on_hart(|_| self.0.machine.set_stack_frames(frames));
    }

    /// [`Jobs::set_stack_frames`].
    pub fn stack_frames(&self) -> u64 {
        self.0.machine.stack_frames()
    }

    /// The stack frames no user thread pays for (free slots and kernel threads' stacks): the kernel's own charge. The threads pay for theirs from the
    /// moment they are charged (`charge_thread`, or `charge` of `Threads` before `charge_frames`), so the stack part of the commit is the larger of the
    /// slots' frames and the charged threads' (`max(stack_frames, STACK_FRAMES * threads)`): a slot's frames are counted once whoever holds it.
    /// A thread charged with [`Jobs::charge_thread`] moves a free slot's frames from this charge to its job's in one step of the commit, so it needs no
    /// room in the commit for them.
    pub fn stack_own(&self) -> u64 {
        self.0.machine.stack_own()
    }

    /// Would `frames` more fit the commit limit (a stack slot about to be made for a thread not yet charged)?
    pub fn commit_fits(&self, frames: u64) -> bool {
        frames <= self.commit_room()
    }

    /// The frames of kernel stacks and page tables charged with `charge_frames` and not yet credited (J6: the ledger's L6 holds them to the
    /// stacks of the user threads and the tables of the processes).
    pub fn kernel_frames(&self) -> u64 {
        self.0.machine.kernel_frames()
    }

    /// How many more pages the machine can commit (the commit limit less what is committed; `UNLIMITED` with no limit set).
    pub fn commit_room(&self) -> u64 {
        self.0.machine.commit_room()
    }

    /// How many jobs are alive (the root included).
    pub fn live(&self) -> usize {
        self.0.live.load(Ordering::Acquire)
    }

    /// Call `f` for every live job (the root included), lowest slot first; allocates nothing, takes no lock. **The whole table in one step**: for the
    /// audits and the tests only (KLIM12: no call, fault path or worker makes it, which is what the `_whole_table` of its name says).
    pub fn for_each_live_whole_table(&self, mut f: impl FnMut(JobId)) {
        self.0.heads.note_looks(self.slots());
        for i in 0..self.slots() as u32 {
            if self.exists(JobId(i)) {
                f(JobId(i));
            }
        }
    }

    /// The ids of the live jobs (the root included), lowest slot first: the whole table, for the audits and the tests.
    pub fn live_ids_whole_table(&self) -> Vec<JobId> {
        self.0.heads.note_looks(self.slots());
        (0..self.slots() as u32)
            .map(JobId)
            .filter(|&id| self.exists(id))
            .collect()
    }

    pub fn exists(&self, id: JobId) -> bool {
        self.0.ledger.exists(id)
    }

    /// A new child of `parent` with `limits`; the caller holds the one use of the new id (and the child holds one of the parent). Takes the parent's
    /// lock (room for the child in its child list, then the child's place in it with the inherited scheduling limits) and the child's (its body), one
    /// after the other; the counters' charge of one job to the parent's chain takes none. `NoSuchJob`, `TooDeep` (the job would be the 17th level),
    /// `NoCommit` (no room for the child in its parent's list, or the machine's commit, through the counters), `TooManyJobs` (no slot is free and the
    /// directory is full or could not grow: the call answers at once, the collector's unlink gives dead jobs' slots back), `Exceeded` (a job limit);
    /// nothing changes on `Err`.
    pub fn create(&self, parent: JobId, limits: Limits) -> Result<JobId, JobError> {
        if !self.exists(parent) {
            return Err(JobError::NoSuchJob);
        }
        let ph = self.hot(parent).ok_or(JobError::NoSuchJob)?;
        // (the parent's level is fixed while it lives: SCHED-SMP-SPEC 3.11, the 17th level is refused)
        if u32::from(ph.depth.load(Ordering::Acquire)) >= JOB_DEPTH_MAX {
            return Err(JobError::TooDeep);
        }
        // (the room first, under the parent's lock: a refusal changes nothing. Room reserved and not used stays reserved)
        self.locked(parent, |b| {
            b.children.reserve(1).map_err(|_| JobError::NoCommit)
        })
        .unwrap_or(Err(JobError::NoSuchJob))?;
        // (KLIM1: a refusal that dead jobs waiting for the collector's unlink may cause (a slot not yet given back; a job count not yet credited, the parent of a dead
        // job being freed by the unlink) is tried once more after a bounded unlink of the caller's own: no waiting, at most `JOB_INLINE_UNLINK` slots)
        let mut again = true;
        loop {
            let Some(i) = self.0.dir.take() else {
                if again && self.unlink_inline() {
                    again = false;
                    continue;
                }
                return Err(JobError::TooManyJobs);
            };
            let id = JobId(i);
            match self.create_in(id, parent, limits) {
                Ok(()) => return Ok(id),
                Err(e) => {
                    // (never reachable past `create_in`'s own undo: no use was ever stored, no list holds the slot)
                    self.0.dir.give(i);
                    if e == JobError::Exceeded && again && self.unlink_inline() {
                        again = false;
                        continue;
                    }
                    return Err(e);
                }
            }
        }
    }

    /// A bounded part of the collector's work done by a creating call that was refused: true if it gave back at least one slot (it runs beside the collector
    /// and other callers, each slot being held by one of them alone, KLIM13: a call waits for no one).
    fn unlink_inline(&self) -> bool {
        self.unlinks_pending() && self.unlink_pending(JOB_INLINE_UNLINK) > 0
    }

    /// `create`'s steps, slot `id` taken (a frame of its own: a `Limits` is a hundred bytes, KT13).
    #[inline(never)]
    fn create_in(&self, id: JobId, parent: JobId, limits: Limits) -> Result<(), JobError> {
        let hot = self.hot(id).ok_or(JobError::TooManyJobs)?;
        let parent_hot = self.hot(parent).ok_or(JobError::NoSuchJob)?;
        let depth = parent_hot.depth.load(Ordering::Acquire).saturating_add(1);
        // (the child's body and words, before it is reachable: no one else names the slot)
        let _ = self.locked(id, |b| {
            debug_assert!(b.members.is_empty(), "a free slot with processes");
            debug_assert!(b.children.is_empty(), "a free slot with child jobs");
            b.limits = limits;
        });
        hot.deny.store(limits.deny, Ordering::Release);
        hot.regions.store(limits.regions, Ordering::Release);
        hot.nonpaged.store(false, Ordering::Release);
        hot.depth.store(depth, Ordering::Release);
        // (KLIM12: the slot's accounting generation moves before the parent is written, so a flush of the job that held the slot before, still climbing, never takes the new chain)
        self.0.cpu.begin(id.index());
        // (JBO1: the head's parent, written before the record is reachable: the caller holds its only use)
        self.0.heads.set_parent(id, Some(parent));
        // (a job below `parent` counts against the parent's limit on jobs, and every ancestor's: the counters' charge, exact, no lock)
        if let Err(e) = self.on_hart(|h| self.0.ledger.create(h, id, parent, &limits)) {
            self.reset_words(id, hot);
            return Err(e);
        }
        // (the child joins its parent's list, with the parent's scheduling limits read in the same take: a `set_sched` of the parent writes the parent
        // before it reads its children under this lock, so the child either inherits the new limits or is in the list the walk reads. Its first use
        // is stored here, in the same take, so a walk that finds it in the list can retain it. The room was made first; another creation below the
        // same parent may have used it meanwhile, so it is made again here (nothing to do in the common case) and only a refusal of that, with the
        // kernel short of memory at this very moment, takes the charge back)
        let put = self.locked(parent, |b| {
            if b.children.reserve(1).is_err() {
                return Err(JobError::NoCommit);
            }
            hot.uses.store(1, Ordering::Release);
            b.children.insert_reserved(id.0).reserved();
            hot.sched
                .store(parent_hot.sched.load(Ordering::Acquire), Ordering::Release);
            parent_hot.uses.fetch_add(1, Ordering::AcqRel);
            Ok(())
        });
        match put {
            Some(Ok(())) => {}
            Some(Err(e)) => return self.undo_create(id, hot, e),
            None => return self.undo_create(id, hot, JobError::NoSuchJob),
        }
        self.0.live.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }

    /// Take back a creation whose charge was made and whose place in the parent's list could not be (the record is freed as `free_record` frees one: the
    /// counters' record and head, one job credited to the parent's chain; the words reset), and answer `e`.
    #[inline(never)]
    fn undo_create(&self, id: JobId, hot: &Hot, e: JobError) -> Result<(), JobError> {
        self.on_hart(|h| self.0.ledger.free(h, id, Some(&self.0.heads)));
        self.reset_words(id, hot);
        Err(e)
    }

    /// The hot words and the body's limits of a slot that holds no job: as `free_record` and a refused `create` leave them.
    fn reset_words(&self, id: JobId, hot: &Hot) {
        self.0.heads.set_parent(id, None);
        hot.deny.store(0, Ordering::Release);
        hot.regions.store(UNLIMITED, Ordering::Release);
        hot.nonpaged.store(false, Ordering::Release);
        hot.sched.store(0, Ordering::Release);
        hot.depth.store(0, Ordering::Release);
        let _ = self.locked(id, |b| b.limits = Limits::UNLIMITED);
    }

    /// One more holder of `id` (the caller holds a use of it, or of a job below it: the count is not 0). No lock.
    pub fn retain(&self, id: JobId) {
        if id == JobId::ROOT {
            return; // permanent: its use count is never touched
        }
        if let Some(h) = self.hot(id) {
            let was = h.uses.fetch_add(1, Ordering::AcqRel);
            debug_assert!(was > 0, "a use of a job nobody held");
        }
    }

    /// One more holder of `id` if it has one still (a walk that found it in its parent's child list, under the parent's lock): false for a job whose
    /// last use went (it is being freed or is freed, waiting for the collector's unlink, and has no process).
    pub fn try_retain(&self, id: JobId) -> bool {
        if id == JobId::ROOT {
            return true;
        }
        let Some(h) = self.hot(id) else { return false };
        let mut u = h.uses.load(Ordering::Acquire);
        while u > 0 {
            match h.uses.compare_exchange_weak(
                u,
                u.saturating_add(1),
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return true,
                Err(now) => u = now,
            }
        }
        false
    }

    /// One holder less; frees the record at the last one. The freeing takes no job's lock (the last release may come under any lock, `FRAME` too): the
    /// job's hot words are reset by stores, and the counters' record is freed with its stock drained on every hart (`Ledger::free`, which credits the
    /// parent's chain one job and resets the head). The job stays in its parent's child list, and holds its use of the parent, until the collector's
    /// unlink ([`Jobs::unlink_pending`]) takes it out, gives its slot back and releases the parent.
    pub fn release(&self, id: JobId) {
        if id == JobId::ROOT {
            return; // the kernel's own use is permanent
        }
        let Some(h) = self.hot(id) else { return };
        let was = h.uses.fetch_sub(1, Ordering::AcqRel);
        debug_assert!(was > 0, "a release of a job nobody held");
        if was == 1 {
            self.free_record(id, h);
        }
    }

    /// Free the record of `id`, whose last use just went, and leave its slot for the collector's unlink: neither its place in its parent's list, nor the
    /// parent's use it holds, nor the slot itself is given back here.
    #[inline(never)]
    fn free_record(&self, id: JobId, h: &Hot) {
        // (no job's lock: the last release may come under any lock, `FRAME` too (LGS3). The body is left as it is: a job with no use has no process
        // (each holds one) and no child (each holds one), and `create` writes the limits of the slot's next job under its lock and checks both sets are empty)
        let parent = self.0.heads.parent(id);
        // (the unlink's parent, kept before `Ledger::free` resets the head's)
        h.unlink_parent.store(
            parent.map_or(0, |p| p.0.saturating_add(1)),
            Ordering::Release,
        );
        // (that the job has no usage left is checked by `Ledger::free` below, once the stock is drained, on the counters themselves. A report made
        // here, each counter less the stock read after it, is not exact: another hart may be moving the job's stock back, by an eviction or a
        // drain, and what it moves between the two reads counts as usage, T355)
        debug_assert!(
            [IoResource::MappedPages, IoResource::Vectors]
                .iter()
                .all(|&r| self.0.ledger.io_usage(id, r).unwrap_or(0) == 0),
            "a freed job still has device usage"
        );
        // (KLIM12: the job's accounting ends here, **before** `Ledger::free` clears its parent: the slot's generation moves on, so a charge of the job that comes late is dropped
        // at its tag's check, and what the harts hold for the job goes up the chain, which is still whole)
        self.0.cpu.retire(id.index());
        // (the counters' record, its stock on every hart and its head: `Ledger::free` credits the parent's chain one job)
        self.on_hart(|h| self.0.ledger.free(h, id, Some(&self.0.heads)));
        h.deny.store(0, Ordering::Release);
        h.regions.store(UNLIMITED, Ordering::Release);
        h.nonpaged.store(false, Ordering::Release);
        h.sched.store(0, Ordering::Release);
        h.depth.store(0, Ordering::Release);
        self.0.live.fetch_sub(1, Ordering::AcqRel);
        // (last: once pushed, the collector may take the slot out and give it back at any moment, and nothing of this call touches it again)
        self.push_unlink(id.0, h);
        if cfg!(feature = "fault-job-unlink-early") {
            // (the negative control: the slot goes back at once, before the collector took it out of its old parent's set: the next `create` makes it
            // another job's child while a walk under the old parent's lock can still retain it; `unlink_one` then does not give it again)
            self.0.dir.give(id.0);
        }
    }

    /// Push slot `i` (record freed, hot words reset, `unlink_parent` stored) on the unlink stack: one compare-and-swap, any hart.
    fn push_unlink(&self, i: u32, h: &Hot) {
        let mut top = self.0.unlink.load(Ordering::Relaxed);
        loop {
            h.unlink_next.store(top as u32, Ordering::Relaxed);
            // (the count stays: only a pop raises it)
            let new = (top & !u64::from(u32::MAX)) | u64::from(i);
            match self.0.unlink.compare_exchange_weak(
                top,
                new,
                Ordering::Release,
                Ordering::Relaxed,
            ) {
                Ok(_) => return,
                Err(now) => top = now,
            }
        }
    }

    /// Take the first slot off the unlink stack: one compare-and-swap in the common case, any hart, any number at once; none if the stack is empty.
    fn pop_unlink(&self) -> Option<(u32, &Hot)> {
        let mut top = self.0.unlink.load(Ordering::Acquire);
        loop {
            let first = top as u32;
            if first == UNLINK_NIL {
                return None;
            }
            // (a pushed slot's chunk is made and never freed)
            let h = self.hot(JobId(first))?;
            // (read before the proof that `first` is still the head: if it was popped meanwhile the count moved and the compare-and-swap fails)
            let next = h.unlink_next.load(Ordering::Relaxed);
            let new = ((top >> 32).wrapping_add(1) << 32) | u64::from(next);
            if cfg!(feature = "fault-unlink-shared-consume") {
                // (the negative control: the head moved on by a store, as if one consumer only could look: two consumers meet the same slot)
                self.0.unlink.store(new, Ordering::Release);
                return Some((first, h));
            }
            match self
                .0
                .unlink
                .compare_exchange_weak(top, new, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => return Some((first, h)),
                Err(now) => top = now,
            }
        }
    }

    /// Are there dead jobs waiting for [`Jobs::unlink_pending`]? One atomic load: the collector's look before it sleeps and a call's trigger. False only when
    /// no slot is on the stack: a consumer holds one slot, the one it is unlinking (its unlink may push the parent after).
    pub fn unlinks_pending(&self) -> bool {
        self.0.unlink.load(Ordering::Acquire) as u32 != UNLINK_NIL
    }

    /// The collector's step (KLIM1, OD407 (1); KLIM13): take the dead jobs' slots out of their parents' child lists, give the slots back to the directory and
    /// release the parents' uses, **no more than `budget` slots** in all. Returns how many slots were given back.
    ///
    /// Each round pops one slot ([`Jobs::pop_unlink`]: a compare-and-swap with a pop count, so no ABA), which is then this caller's alone: two consumers never
    /// hold the same slot, and the collector and any number of creating calls run at once, none waiting for another. The parent's lock is taken alone
    /// (`children.remove` never allocates), let go, and then the slot is given back (so it is never free while a parent's list holds it) and the parent
    /// released, which may free the parent in turn: it is pushed on the stack and found by a later round, so a chain of dead jobs goes in one call. So a slot is
    /// out of the stack for the one slot's unlink, and the rest of the stack is always on it; there is no walk and no push-back. The order slots are unlinked
    /// in does not matter: a slot's unlink reads only its own `unlink_parent` and the parent's list, and a parent is alive until its last child's unlink
    /// releases it. The caller holds no lock and passes its preemption point between calls.
    pub fn unlink_pending(&self, budget: usize) -> usize {
        let mut done = 0usize;
        while done < budget {
            let Some((i, h)) = self.pop_unlink() else {
                break;
            };
            self.unlink_one(JobId(i), h);
            done = done.saturating_add(1);
        }
        done
    }

    /// Take dead job `id` out of its parent's child list, give its slot back and release the parent.
    fn unlink_one(&self, id: JobId, h: &Hot) {
        let parent = h
            .unlink_parent
            .load(Ordering::Acquire)
            .checked_sub(1)
            .map(JobId);
        h.unlink_parent.store(0, Ordering::Release);
        if let Some(p) = parent {
            // (the parent is alive: this job held a use of it until now)
            let _ = self.locked(p, |b| b.children.remove(&id.0));
        }
        if !cfg!(feature = "fault-job-unlink-early") {
            self.0.dir.give(id.0);
        }
        if let Some(p) = parent {
            self.release(p);
        }
    }

    /// Room for one more process in `job`'s own set (a process about to be charged to `job`): `NoCommit` (NO_MEMORY) when the kernel has none. Takes
    /// the job's lock alone (LGS3: never an ancestor's). Room reserved and not used stays reserved.
    pub fn reserve_member(&self, job: JobId) -> Result<(), JobError> {
        if !self.exists(job) {
            return Err(JobError::NoSuchJob);
        }
        self.locked(job, |b| {
            b.members.reserve(1).map_err(|_| JobError::NoCommit)
        })
        .unwrap_or(Err(JobError::NoSuchJob))
    }

    /// Process `pid` is in the process table, charged to `job`: it is a member of `job` (`reserve_member` made the room, so this allocates nothing and
    /// cannot fail). The job's lock alone.
    pub fn add_member(&self, job: JobId, pid: u64) {
        let _ = self.locked(job, |b| b.members.insert_reserved(pid).reserved());
    }

    /// Process `pid` has left the process table: it is a member of `job` no longer. The process still holds its use of `job`. The job's lock alone.
    pub fn remove_member(&self, job: JobId, pid: u64) {
        let _ = self.locked(job, |b| b.members.remove(&pid));
    }

    /// List memory-pressure object `obj` under `job` (ORG2, P16): the job's lock alone; `NoCommit` (NO_MEMORY) when the list cannot grow, an R point like
    /// `reserve_member`'s.
    pub fn pressure_add(&self, job: JobId, obj: crate::object::ObjId) -> Result<(), JobError> {
        self.locked(job, |b| {
            b.pressure_objs
                .try_insert(obj)
                .map(|_| {
                    self.0
                        .heads
                        .note_listed(job, crate::jobhead::Listed::Pressure)
                })
                .map_err(|_| JobError::NoCommit)
        })
        .unwrap_or(Err(JobError::NoSuchJob))
    }

    /// Unlist pressure object `obj` from `job` (its destruction; a removal never allocates). The job's lock alone.
    pub fn pressure_remove(&self, job: JobId, obj: crate::object::ObjId) {
        let _ = self.locked(job, |b| {
            b.pressure_objs.remove(&obj);
            if b.pressure_objs.is_empty() {
                self.0
                    .heads
                    .note_unlisted(job, crate::jobhead::Listed::Pressure);
            }
        });
    }

    /// The next of the listed pressure objects after `cursor`, up to `out.len()` of them, copied under one job's lock at a time and **the lock let go
    /// before this returns** (the caller settles each under its own `OBJ`, which the order puts before a job's lock). The cursor moves past what was
    /// copied; how many were copied (a step may copy none and not be the last: the walk is done when `cursor.ended()`, KLIM1: no more than [`JOB_WALK_BUDGET`] looks and takes a step). A job added or freed meanwhile is seen or not, as the walk's generation check and the
    /// creation's stamp (P16 (b)) make either right.
    pub fn pressure_next(
        &self,
        cursor: &mut PressureCursor,
        out: &mut [crate::object::ObjId],
    ) -> usize {
        self.listed_next(
            crate::jobhead::Listed::Pressure,
            |b| &b.pressure_objs,
            cursor,
            out,
        )
    }

    /// The walk [`Jobs::pressure_next`] and [`Jobs::pager_next`] are (KLIM11): the jobs are found through the head's index of the jobs whose list of `kind` is not
    /// empty ([`crate::jobhead::JobHeads::seek_listed`]), read with no lock, and each is then locked and its list read under the lock, which is what the
    /// walk acts on (an index that is stale, a job whose list emptied since, costs one take and copies nothing). **What bounds the work of a call**: the
    /// budget ([`JOB_WALK_BUDGET`]) counts every look at the index (a word of the index, its chunks' counts, a chunk of heads) and every take of a job's lock, and a whole pass
    /// costs the index's `published / 4096` words, the counts of the chunks under a word that has a listed job, the bytes of the chunks that have a listed job, and one take for each job whose list is not empty: it follows the
    /// jobs that hold entries, not the jobs.
    fn listed_next(
        &self,
        kind: crate::jobhead::Listed,
        set: impl Fn(&JobBody) -> &crate::fmap::FSet<crate::object::ObjId>,
        cursor: &mut PressureCursor,
        out: &mut [crate::object::ObjId],
    ) -> usize {
        use core::ops::Bound::{Excluded, Unbounded};
        let mut n = 0usize;
        // (KW1: a step does no more than a budget of looks and takes, as it copies no more than `out` holds; the cursor says where the next goes on)
        let mut budget = JOB_WALK_BUDGET;
        while n < out.len() && budget > 0 {
            // (in the middle of a job's list the walk goes on in that job; otherwise the index names the next job)
            if cursor.after.is_none()
                && !self.0.heads.seek_listed(kind, &mut cursor.job, &mut budget)
            {
                break;
            }
            if budget == 0 {
                break;
            }
            budget = budget.saturating_sub(1);
            let want = out.len().saturating_sub(n);
            let after = cursor.after;
            let got = self
                .locked(JobId(cursor.job), |b| {
                    let from = match after {
                        Some(a) => Excluded(a),
                        None => Unbounded,
                    };
                    let mut c = 0usize;
                    for &id in set(b).range((from, Unbounded)).take(want) {
                        if let Some(slot) = out.get_mut(n.saturating_add(c)) {
                            *slot = id;
                            c = c.saturating_add(1);
                            cursor.after = Some(id);
                        }
                    }
                    c
                })
                .unwrap_or(0);
            n = n.saturating_add(got);
            if got < want {
                // (this job has no more: the next slot)
                cursor.job = cursor.job.saturating_add(1);
                cursor.after = None;
            }
        }
        if cursor.job >= self.0.dir.published() {
            cursor.ended = true;
        }
        n
    }

    /// Room for one more pager in `job`'s list (OMM1: `pager_create`, before anything changes): `NoCommit` (NO_MEMORY) when the kernel has none. The job's
    /// lock alone. Room reserved and not used stays reserved.
    pub fn pager_reserve(&self, job: JobId) -> Result<(), JobError> {
        self.locked(job, |b| b.pagers.reserve(1).map_err(|_| JobError::NoCommit))
            .unwrap_or(Err(JobError::NoSuchJob))
    }

    /// List pager object `obj` under `job` (`pager_reserve` made the room: nothing is allocated). The job's lock alone. (The room reserved is one entry,
    /// used by the next insert: a caller that may race another creation in the same job uses [`Jobs::pager_reserve_add`], OMM3.)
    pub fn pager_add(&self, job: JobId, obj: crate::object::ObjId) {
        let _ = self.locked(job, |b| {
            b.pagers.insert_reserved(obj).reserved();
            self.0
                .heads
                .note_listed(job, crate::jobhead::Listed::Pagers);
        });
    }

    /// List pager object `obj` under `job`, the room made and the entry inserted in **one hold** of the job's lock (OMM3: `pager_create` runs with no `OBJ0`, so
    /// two creations in one job may list at once; `pager_reserve`, made earlier, leaves nothing to allocate here in the common case). `NoCommit` (NO_MEMORY) when
    /// the kernel has no room for the entry.
    pub fn pager_reserve_add(&self, job: JobId, obj: crate::object::ObjId) -> Result<(), JobError> {
        self.locked(job, |b| {
            b.pagers.reserve(1).map_err(|_| JobError::NoCommit)?;
            b.pagers.insert_reserved(obj).reserved();
            self.0
                .heads
                .note_listed(job, crate::jobhead::Listed::Pagers);
            Ok(())
        })
        .unwrap_or(Err(JobError::NoSuchJob))
    }

    /// Unlist pager object `obj` from `job` (its destruction; a removal never allocates). The job's lock alone.
    pub fn pager_remove(&self, job: JobId, obj: crate::object::ObjId) {
        let _ = self.locked(job, |b| {
            b.pagers.remove(&obj);
            if b.pagers.is_empty() {
                self.0
                    .heads
                    .note_unlisted(job, crate::jobhead::Listed::Pagers);
            }
        });
    }

    /// The next of the listed pagers after `cursor`, up to `out.len()` of them (with their generations: the caller checks each under its own `OBJ`),
    /// copied under one job's lock at a time and **the lock let go before this returns**. The cursor moves past what was copied; how many were copied
    /// (a step may copy none and not be the last: the walk is done when `cursor.ended()`; no more than [`JOB_WALK_BUDGET`] looks and takes a step). Jobs are walked by index, one job's lock at a time, never with a pager's `OBJ` held.
    pub fn pager_next(
        &self,
        cursor: &mut PressureCursor,
        out: &mut [crate::object::ObjId],
    ) -> usize {
        self.listed_next(crate::jobhead::Listed::Pagers, |b| &b.pagers, cursor, out)
    }

    /// Takes of job `id`'s lock since boot (`debug_stat` 355's count): a test's counter of the visits a walk makes.
    pub fn lock_takes(&self, id: JobId) -> u64 {
        self.0.dir.slot(id.index()).map_or(0, JobSlot::takes)
    }

    /// The ids of `job`'s own processes, ascending (not those of the jobs below it; a test's and a report's copy, under the job's lock).
    pub fn own_members(&self, job: JobId) -> Vec<u64> {
        if !self.exists(job) {
            return Vec::new();
        }
        self.locked(job, |b| b.members.iter().copied().collect())
            .unwrap_or_default()
    }

    /// A walk of `target`'s subtree (its processes and those of every job below it), from its start. The caller holds a use of `target` (its handle);
    /// the walk takes one more, given back when it ends.
    pub fn walk(&self, target: JobId) -> Walk {
        let held = self.try_retain(target);
        Walk {
            target,
            job: target,
            after: 0,
            held,
            entered: true,
        }
    }

    /// The next process of the walk's subtree, in pre-order of the jobs and by id within each (see [`Walk`]); `None` at the end, when the walk gives
    /// its use back. Each step takes one job's lock; a step costs the same however many other processes exist.
    pub fn walk_next(&self, w: &mut Walk) -> Option<u64> {
        if !w.held {
            return None;
        }
        loop {
            // (in the job the cursor stands on: a member after the cursor's id, else its first child that is not dying)
            let after = w.after;
            let step = self.locked(w.job, |b| {
                if let Some(&pid) = b.members.range(after.saturating_add(1)..).next() {
                    return Ok(pid);
                }
                Err(self.retain_child_from(b, 0))
            });
            match step {
                Some(Ok(pid)) => {
                    w.after = pid;
                    return Some(pid);
                }
                Some(Err(Some(child))) => {
                    let old = core::mem::replace(&mut w.job, child);
                    w.after = 0;
                    self.release(old);
                    continue;
                }
                _ => {}
            }
            // (up: the next sibling that is not dying, or further up; the target ends the walk)
            if !self.walk_up(w) {
                return None;
            }
        }
    }

    /// From a job whose processes and children are all visited, to the next job of the pre-order: true when the walk stands on one, false at the end
    /// (the walk's use given back).
    fn walk_up(&self, w: &mut Walk) -> bool {
        // (each round climbs one level or returns: at most the tree's depth)
        for _ in 0..=JOB_DEPTH_MAX {
            if w.job == w.target {
                self.walk_end(w);
                return false;
            }
            let Some(p) = self.0.heads.parent(w.job) else {
                self.walk_end(w);
                return false;
            };
            let at = w.job.0;
            let sibling = self
                .locked(p, |b| self.retain_child_from(b, at.checked_add(1)?))
                .flatten();
            let old = w.job;
            match sibling {
                Some(s) => {
                    w.job = s;
                    w.after = 0;
                    w.entered = false;
                    self.release(old);
                    return true;
                }
                None => {
                    // (the parent is held by the job's own use: a plain retain)
                    self.retain(p);
                    w.job = p;
                    w.after = u64::MAX;
                    self.release(old);
                }
            }
        }
        self.walk_end(w);
        false
    }

    /// End a walk early: its use is given back.
    pub fn walk_end(&self, w: &mut Walk) {
        if core::mem::replace(&mut w.held, false) {
            self.release(w.job);
        }
    }

    /// The first process id above `after` among `job`'s own processes (a search, not a walk; the job's lock).
    pub fn next_own_member(&self, job: JobId, after: u64) -> Option<u64> {
        self.locked(job, |b| {
            b.members.range(after.saturating_add(1)..).next().copied()
        })
        .flatten()
    }

    /// How many processes are `job`'s own (not those of the jobs below it).
    pub fn member_count(&self, job: JobId) -> usize {
        if !self.exists(job) {
            return 0;
        }
        self.locked(job, |b| b.members.len()).unwrap_or(0)
    }

    pub fn parent(&self, id: JobId) -> Option<JobId> {
        if !self.exists(id) {
            return None;
        }
        self.0.heads.parent(id)
    }

    /// The first child of the job whose body is `b` at slot `from` or above (ascending) that is not dying, one more use of it taken
    /// ([`Jobs::try_retain`]). Called under the parent's lock: a slot in its child list is its child until the collector's unlink takes it out, which
    /// takes this lock and happens before the slot is used again, so a use that is taken here is of this job's child, never of another job's in a reused
    /// slot. A child whose last use went (dying, or dead and waiting for the unlink) is skipped.
    fn retain_child_from(&self, b: &JobBody, mut from: u32) -> Option<JobId> {
        loop {
            let c = *b.children.range(from..).next()?;
            if self.try_retain(JobId(c)) {
                return Some(JobId(c));
            }
            from = c.checked_add(1)?;
        }
    }

    /// Is `id` equal to `ancestor` or below it? (A walk of the heads, no lock, bounded by the tree's depth.)
    pub fn is_within(&self, id: JobId, ancestor: JobId) -> bool {
        let mut cur = Some(id);
        for _ in 0..=JOB_DEPTH_MAX {
            let Some(c) = cur else { return false };
            if c == ancestor {
                return true;
            }
            cur = self.parent(c);
        }
        false
    }

    /// The chain from `id` up to the root (a walk of the heads, bounded by the tree's depth).
    fn chain(&self, id: JobId) -> impl Iterator<Item = JobId> + '_ {
        let mut cur = self.exists(id).then_some(id);
        let mut steps = 0u32;
        core::iter::from_fn(move || {
            let c = cur?;
            steps = steps.saturating_add(1);
            cur = if steps >= JOB_DEPTH_MAX {
                None
            } else {
                self.parent(c)
            };
            Some(c)
        })
    }

    /// The job's limits as set (the JOB topic; under the job's lock).
    pub fn limits(&self, id: JobId) -> Option<Limits> {
        if !self.exists(id) {
            return None;
        }
        self.locked(id, |b| b.limits)
    }

    /// The job's scheduling limits (no lock).
    pub fn sched(&self, id: JobId) -> Option<SchedLimits> {
        if !self.exists(id) {
            return None;
        }
        Some(unpack_sched(self.hot(id)?.sched.load(Ordering::Acquire)))
    }

    /// Run `f` on the job's scheduling limits and their generation in one take of its lock (OLF4): a `set_sched` comes before or after `f`, never
    /// during it. `None` for a job that is gone. `f` takes no lock.
    pub fn with_sched_locked<R>(
        &self,
        id: JobId,
        f: impl FnOnce(SchedLimits, u64) -> R,
    ) -> Option<R> {
        if !self.exists(id) {
            return None;
        }
        let hot = self.hot(id)?;
        self.locked(id, |b| {
            f(unpack_sched(hot.sched.load(Ordering::Acquire)), b.sched_gen)
        })
    }

    /// The job's highest base priority and the generation of its scheduling limits, read together under its lock (P28).
    pub fn max_prio_gen(&self, id: JobId) -> Option<(u8, u64)> {
        self.with_sched_locked(id, |s, gen| (s.max_prio, gen))
    }

    /// The most regions one address space of a process of `id` may hold: the smallest limit set on the job and its ancestors (`UNLIMITED` if none).
    /// No lock.
    pub fn region_limit(&self, id: JobId) -> u64 {
        self.chain(id)
            .filter_map(|c| self.hot(c))
            .map(|h| h.regions.load(Ordering::Acquire))
            .fold(UNLIMITED, u64::min)
    }

    /// The page limit in force for job `id` (KLIM9): the smallest `pages` limit set on the job and its ancestors (`UNLIMITED` if none). A walk of the
    /// ancestors like [`Jobs::region_limit`]: no lock, no allocation. The machine's commit limit is not in it (`ksys` takes the lesser).
    pub fn pages_in_force(&self, id: JobId) -> u64 {
        self.chain(id)
            .map(|c| self.0.ledger.limit(c, Resource::Pages))
            .fold(UNLIMITED, u64::min)
    }

    /// The pages job `id` may still commit under its own limit and its ancestors' (KLIM9): the smallest `limit - usage` along the chain, saturating,
    /// `UNLIMITED` where no job on it has a limit. No lock, no allocation.
    pub fn pages_room(&self, id: JobId) -> u64 {
        self.chain(id)
            .filter_map(|c| {
                let limit = self.0.ledger.limit(c, Resource::Pages);
                (limit != UNLIMITED).then(|| {
                    limit.saturating_sub(self.0.ledger.used(c, Resource::Pages).unwrap_or(0))
                })
            })
            .fold(UNLIMITED, u64::min)
    }

    /// The job's level in the tree (KLIM9): the root is 1, its children 2, and so on, at most [`JOB_DEPTH_MAX`]; 0 for a job that is gone. Read from
    /// the job's hot words (written once, by `create`), no lock.
    pub fn depth(&self, id: JobId) -> u64 {
        if !self.exists(id) {
            return 0;
        }
        self.hot(id)
            .map_or(0, |h| u64::from(h.depth.load(Ordering::Acquire)))
    }

    /// Is the job NONPAGED (T323): is the flag set on it or on any ancestor? The pages of the VMOs charged to such a job are never chosen for reclaim or swap.
    /// A walk of the ancestors (at most the depth of the job tree), no lock, no allocation; a job that is gone is not NONPAGED.
    pub fn is_nonpaged(&self, id: JobId) -> bool {
        self.chain(id)
            .filter_map(|c| self.hot(c))
            .any(|h| h.nonpaged.load(Ordering::Acquire))
    }

    /// Is the job's own NONPAGED flag set (T323; `is_nonpaged` also counts the ancestors')?
    pub fn is_nonpaged_own(&self, id: JobId) -> bool {
        self.exists(id)
            && self
                .hot(id)
                .is_some_and(|h| h.nonpaged.load(Ordering::Acquire))
    }

    /// Forbid new processes and threads in the job (`job_kill`'s first step): its limits on both become 0, in one take of its lock (a
    /// `job_set_limits` meanwhile comes before or after, never between the read and the write). `NoSuchJob` for a job that is gone.
    pub fn forbid_new(&self, id: JobId) -> Result<(), JobError> {
        if !self.exists(id) {
            return Err(JobError::NoSuchJob);
        }
        let hot = self.hot(id).ok_or(JobError::NoSuchJob)?;
        self.on_hart(|h| {
            self.locked(id, |b| {
                b.limits.processes = 0;
                b.limits.threads = 0;
                let limits = b.limits;
                hot.deny.store(limits.deny, Ordering::Release);
                self.0.ledger.set_limits(h, id, &limits)
            })
            .unwrap_or(Err(JobError::NoSuchJob))
        })
    }

    /// Set the job's own NONPAGED flag (T323; the caller has checked the swap resource). It is never cleared: the flag only ever adds pages to what reclaim
    /// and swap must leave alone. `NoSuchJob` for a job that is gone. Under the job's lock.
    pub fn set_nonpaged(&self, id: JobId) -> Result<(), JobError> {
        if !self.exists(id) {
            return Err(JobError::NoSuchJob);
        }
        let hot = self.hot(id).ok_or(JobError::NoSuchJob)?;
        self.locked(id, |_| hot.nonpaged.store(true, Ordering::Release))
            .ok_or(JobError::NoSuchJob)
    }

    /// Set the job's own limit on regions per address space (see `region_limit`; the calls set it through `Limits::regions`, AC3). Under the job's lock.
    pub fn set_region_limit(&self, id: JobId, regions: u64) -> Result<(), JobError> {
        if !self.exists(id) {
            return Err(JobError::NoSuchJob);
        }
        let hot = self.hot(id).ok_or(JobError::NoSuchJob)?;
        self.locked(id, |b| {
            b.limits.regions = regions;
            hot.regions.store(regions, Ordering::Release);
        })
        .ok_or(JobError::NoSuchJob)
    }

    /// Set a job's scheduling limits **and clamp every descendant in one go**: [`Jobs::set_sched_own`] and then [`Jobs::clamp_below_step`] to the end of the subtree. The host
    /// tests' form; a call in the kernel takes the steps itself, with a preemption point between them.
    pub fn set_sched(&self, id: JobId, s: SchedLimits) -> Result<(), SchedError> {
        self.set_sched_own(id, s)?;
        let mut w = self.walk(id);
        while self.clamp_below_step(&mut w, s, usize::MAX, |_| {}) {}
        Ok(())
    }

    /// Set a job's own scheduling limits (PR2, checked under the job's lock against the parent's word). Lowering one lowers it in every descendant too (PR1), which
    /// the caller does with [`Jobs::sched_walk_step`] on a [`Jobs::walk`] of the job (the kernel), which also gives the processes whose threads are then held to the maximum (T375).
    pub fn set_sched_own(&self, id: JobId, s: SchedLimits) -> Result<(), SchedError> {
        if !self.exists(id) {
            return Err(SchedError::NoSuchJob);
        }
        // (an RT budget is a share of a 100 ms window: more than the window is meaningless, and without this the
        // root, which has no parent to bound it, could be given anything)
        if !(1..=63).contains(&s.max_prio)
            || !(1..=65536).contains(&s.cpu_weight)
            || s.rt_budget > RT_WINDOW_NS
        {
            return Err(SchedError::Invalid);
        }
        let parent = self.parent(id);
        let hot = self.hot(id).ok_or(SchedError::NoSuchJob)?;
        let parent_hot = parent.and_then(|p| self.hot(p));
        self.locked(id, |b| {
            if let Some(p) = parent_hot {
                let ps = unpack_sched(p.sched.load(Ordering::Acquire));
                if s.max_prio > ps.max_prio || s.rt_budget > ps.rt_budget {
                    return Err(SchedError::AboveParent);
                }
            }
            hot.sched.store(pack_sched(s), Ordering::Release);
            b.sched_gen = b.sched_gen.wrapping_add(1);
            Ok(())
        })
        .unwrap_or(Err(SchedError::NoSuchJob))
    }

    /// One step of the clamp of the jobs below the walk's target (PR1, KLIM12): no more than `budget` jobs of the subtree's pre-order, each under its own lock alone,
    /// have their `max_prio` and `rt_budget` lowered to `s`'s where they are above it, and `f` is called on each after its lock is let go (the kernel mirrors the
    /// RT budget there). True while the walk has jobs left; the caller passes its preemption point between steps, holding the walk (a use of the job it stands on).
    ///
    /// **Ordering.** The target's own value is stored first ([`Jobs::set_sched_own`]), the descendants after it, top down: a job is clamped only after its parent
    /// has been, so the limits a reader sees along a chain are always some old values then some new, never a descendant newly clamped under an ancestor that is
    /// not yet. A job made below the walk meanwhile takes its parent's value in the take that links it (so one made under a clamped parent is clamped, one under a
    /// job not yet reached is visited by the walk, which reads the child lists live). Between two steps a job not yet reached still has the value it had before the
    /// call, a value that was legal then; the call is not atomic across jobs, as the unsliced walk, which also took one lock a job, was not; slicing widens the
    /// window and adds no state. A concurrent charge or priority check reads one job's word, and sees its old or its new value.
    pub fn clamp_below_step(
        &self,
        w: &mut Walk,
        s: SchedLimits,
        budget: usize,
        mut f: impl FnMut(JobId),
    ) -> bool {
        for _ in 0..budget {
            let Some(j) = self.walk_jobs_next(w) else {
                return false;
            };
            self.clamp_one(j, s);
            f(j);
        }
        !w.ended()
    }

    /// Job `j`'s `max_prio` and `rt_budget` lowered to `s`'s where they are above it, under its lock alone.
    fn clamp_one(&self, j: JobId, s: SchedLimits) {
        if let Some(h) = self.hot(j) {
            let _ = self.locked(j, |b| {
                let mut cur = unpack_sched(h.sched.load(Ordering::Acquire));
                cur.max_prio = cur.max_prio.min(s.max_prio);
                cur.rt_budget = cur.rt_budget.min(s.rt_budget);
                h.sched.store(pack_sched(cur), Ordering::Release);
                b.sched_gen = b.sched_gen.wrapping_add(1);
            });
        }
    }

    /// One step of the walk `job_set_sched` makes (T375): [`Jobs::clamp_below_step`]'s clamp **and** the processes, in one pre-order walk. A job below the target is clamped
    /// when the walk enters it, **before any of its processes is given**, so a thread of that process is never held to a figure its job does not have yet (PR1);
    /// the target's own limits were set before the walk (`set_sched_own`). Each process of the job the walk stands on is then given, by id (`SchedStep::Process`, with
    /// the job's `max_prio` read after its clamp), and the walk goes on to the children. No more than `budget` jobs are entered in a step (`More` when it is used),
    /// each under its own lock alone, and `f` is called on each after its lock is let go. The caller finds the process's threads through its own set and passes a
    /// preemption point between steps, holding the walk (a use of the job it stands on). A job or process made meanwhile below a place the cursor has not passed is visited;
    /// a thread made in the subtree meanwhile starts at or under its job's maximum, which the clamp went first.
    pub fn sched_walk_step(
        &self,
        w: &mut Walk,
        s: SchedLimits,
        budget: usize,
        mut f: impl FnMut(JobId),
    ) -> SchedStep {
        for _ in 0..budget {
            if !w.held {
                return SchedStep::End;
            }
            if !w.entered {
                self.clamp_one(w.job, s);
                f(w.job);
                w.entered = true;
            }
            let after = w.after;
            let step = self.locked(w.job, |b| {
                if let Some(&pid) = b.members.range(after.saturating_add(1)..).next() {
                    return Ok(pid);
                }
                Err(self.retain_child_from(b, 0))
            });
            match step {
                Some(Ok(pid)) => {
                    w.after = pid;
                    let max_prio = self.sched(w.job).map_or(s.max_prio, |l| l.max_prio);
                    return SchedStep::Process {
                        pid,
                        job: w.job,
                        max_prio,
                    };
                }
                Some(Err(Some(child))) => {
                    let old = core::mem::replace(&mut w.job, child);
                    w.after = 0;
                    w.entered = false;
                    self.release(old);
                    continue;
                }
                _ => {}
            }
            if !self.walk_up(w) {
                return SchedStep::End;
            }
        }
        SchedStep::More
    }

    /// The next job below the walk's target in pre-order (the target itself is not given), with no process visited: the walk's cursor moves from
    /// job to job as in `walk_next`.
    pub fn walk_jobs_next(&self, w: &mut Walk) -> Option<JobId> {
        if !w.held {
            return None;
        }
        // (a job-level walk stands on each job with `after` at the end of its members, so `walk_next`'s step goes to the children at once)
        let child = self
            .locked(w.job, |b| self.retain_child_from(b, 0))
            .flatten();
        if let Some(c) = child {
            let old = core::mem::replace(&mut w.job, c);
            self.release(old);
            return Some(c);
        }
        if self.walk_up(w) {
            Some(w.job)
        } else {
            None
        }
    }

    /// What `id` and everything below it use: each counter less the stock held for them on every hart (the JOB topic; exact when nothing runs at the
    /// same time, OD313; see `Ledger::usage` for what counts as running). No lock.
    pub fn usage(&self, id: JobId) -> Option<Usage> {
        self.0.ledger.usage(id)
    }

    /// The processes in `id` and below it (no lock: the counter, exact, never stocked; `SeqCst`, the NO_PROCESSES check's load).
    pub fn processes(&self, id: JobId) -> u64 {
        self.0.ledger.counted(id, Resource::Processes)
    }

    /// Change a job's limits. Usage above a new limit is not an error: later charges fail until usage is back under it. Under the job's lock, which
    /// serialises the changes of one job's limits (as the counters' `set_limits` asks: a lowering drains the stock of the job's subtree).
    ///
    /// The record replaces every limit the job has of its own, the region limit and the two I/O limits with the rest (AC3): a field the record did
    /// not set is [`UNLIMITED`], so a shorter record clears them.
    pub fn set_limits(&self, id: JobId, limits: Limits) -> Result<(), JobError> {
        if !self.exists(id) {
            return Err(JobError::NoSuchJob);
        }
        let hot = self.hot(id).ok_or(JobError::NoSuchJob)?;
        self.on_hart(|h| {
            self.locked(id, |b| {
                // (AC4: the creation-policy mask only grows; the whole call is refused, nothing changes)
                if b.limits.deny & !limits.deny != 0 {
                    return Err(JobError::Widened);
                }
                b.limits = limits;
                hot.deny.store(limits.deny, Ordering::Release);
                hot.regions.store(limits.regions, Ordering::Release);
                self.0.ledger.set_limits(h, id, &limits)
            })
            .unwrap_or(Err(JobError::NoSuchJob))
        })
    }

    /// The creation-policy mask that applies to `id` (AC4): its own `Limits::deny` OR every ancestor's, so a kind a job denies is denied to every job below it
    /// (J5: a child never has more than its parent allows). 0 for a job that does not exist. No lock.
    pub fn effective_deny(&self, id: JobId) -> u64 {
        self.chain(id)
            .filter_map(|c| self.hot(c))
            .fold(0, |m, h| m | h.deny.load(Ordering::Acquire))
    }

    /// Does the code-creation policy let `job` (and so a process of it, or an object charged to it) make executable memory (DL3, OD423, `abi::deny::MAKE_EXEC`)? True
    /// when no job from it up to the root has the bit. A read of the lock-free `deny` words ([`Jobs::effective_deny`]), taking nothing, so a creating call on a hot
    /// path may ask it. It is no part of [`Jobs::admit`]: a job that may not make code still makes VMOs, whose handles lack EXECUTE.
    pub fn may_make_exec(&self, job: JobId) -> bool {
        self.effective_deny(job) & abi::deny::MAKE_EXEC == 0
    }

    /// The payer of a creating call that charges `job` and makes objects of `kinds` (bits of `abi::deny`, never 0: every policed charge names what it makes; 0 is `Denied`),
    /// if the job's creation policy lets it (AC4, T329): [`JobError::Denied`] (ACCESS_DENIED) if the job's effective mask has any of the kinds. A [`Payer`] is
    /// the only way to charge a job for a new object (`ipc::Quota::new`), and the charge asks [`Jobs::policy`] again, so a creating call cannot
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
    /// [`Jobs::effective_deny`]). `kinds` 0 (an unpoliced charge, [`Payer::unpoliced`]) asks only that the job exists. Changes nothing; no lock.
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

    /// Charge `n` of `r` to `id` and every ancestor; all or nothing. No lock: the counters, from this hart's stock when it covers the charge
    /// (OD313); pages are then charged to the machine's commit (after the jobs': a caller that sees QUOTA can free its own memory, one that sees
    /// NO_MEMORY can only back off), and a refusal there gives the jobs' charge back.
    pub fn charge(&self, id: JobId, r: Resource, n: u64) -> Result<(), JobError> {
        self.on_hart(|h| {
            self.0.ledger.charge(h, id, r, n)?;
            if r == Resource::Pages {
                if let Err(e) = self.0.machine.charge(n) {
                    self.0.ledger.credit(h, id, r, n);
                    return Err(e);
                }
            }
            if r == Resource::Threads {
                // (the charged threads' stack frames: the part of the slots' frames no thread pays for, and the commit, follow)
                self.0
                    .machine
                    .stack_paid_move(n.saturating_mul(STACK_FRAMES), true);
            }
            self.0.ledger.note_charge(h);
            Ok(())
        })
    }

    /// [`charge`](Jobs::charge) of a resource that is not pages, **not counted** as a charge made in a fault (`charges_on`, OD224 (2)): the one kernel allocation a store's fault may make, the block of
    /// payers a writer pays for (STR5), is charged by it. Nothing else may use it.
    pub fn charge_unnoted(&self, id: JobId, r: Resource, n: u64) -> Result<(), JobError> {
        debug_assert!(r != Resource::Pages && r != Resource::Threads);
        self.on_hart(|h| self.0.ledger.charge(h, id, r, n))
    }

    /// Move `pages` pages charged to `from` onto `to` (STR5, OD394: the writer pays): `to` and the jobs above it up to, not including, the lowest job above both are charged, and
    /// then `from`'s side is credited; the common ancestor, everything above it and the machine's commit are not touched, because the pages stay committed. All or nothing: `Exceeded`
    /// (QUOTA) when a level below the common ancestor would pass its limit, and nothing changes. No lock. It is not a charge in the sense of a fault's (`charges_on`): the page was
    /// charged already, and only its payer changes.
    pub fn transfer(&self, from: JobId, to: JobId, pages: u64) -> Result<(), JobError> {
        self.on_hart(|h| self.0.ledger.transfer(h, from, to, Resource::Pages, pages))
    }

    /// [`Jobs::transfer`] that also notes which job refused (STR6, STR25: [`Jobs::take_refusal`]).
    pub fn transfer_lvl(&self, from: JobId, to: JobId, pages: u64) -> Result<(), JobError> {
        self.on_hart(|h| {
            self.0
                .ledger
                .transfer_lvl(h, from, to, Resource::Pages, pages)
                .map_err(|(e, at)| {
                    self.note_refusal(h, at);
                    e
                })
        })
    }

    fn note_refusal(&self, hart: usize, at: Option<u32>) {
        if let Some(c) = self.0.refusal.get(hart) {
            c.store(
                at.map_or(0, |i| i.saturating_add(1)),
                core::sync::atomic::Ordering::Relaxed,
            );
        }
    }

    /// The job that refused the last charge of pages or move of a writer's pages made on this hart, and none after (STR6). Call it in the stretch that made the refused charge: the hart cannot have
    /// run another one in between.
    pub fn take_refusal(&self) -> Option<JobId> {
        self.on_hart(|h| {
            let v = self
                .0
                .refusal
                .get(h)
                .map_or(0, |c| c.swap(0, core::sync::atomic::Ordering::Relaxed));
            v.checked_sub(1).map(JobId)
        })
    }

    /// [`Jobs::charge`] of pages that also notes which job refused (STR6, STR25: [`Jobs::take_refusal`]). A refusal of the machine's commit notes none (no job's limit: NO_MEMORY).
    pub fn charge_pages_lvl(&self, id: JobId, n: u64) -> Result<(), JobError> {
        self.on_hart(|h| {
            self.0
                .ledger
                .charge_lvl(h, id, Resource::Pages, n)
                .map_err(|(e, at)| {
                    self.note_refusal(h, at);
                    e
                })?;
            if let Err(e) = self.0.machine.charge(n) {
                self.0.ledger.credit(h, id, Resource::Pages, n);
                return Err(e);
            }
            self.0.ledger.note_charge(h);
            Ok(())
        })
    }

    /// Charge `frames` frames of kernel memory a job holds (its threads' kernel stacks, its processes' page tables: OD152) to `id`: their bytes
    /// (`FRAME_BYTES` each) as `KernelBytes` to the job and every ancestor, and the frames to the machine's commit (`kernel_frames`), all or
    /// nothing (J1). `Exceeded` (QUOTA) when a job would pass its kernel-bytes limit, `NoCommit` (NO_MEMORY) when the machine would pass its commit
    /// limit; nothing changes on `Err`.
    pub fn charge_frames(&self, id: JobId, frames: u64) -> Result<(), JobError> {
        self.charge_kernel_frames(id, frames, false)
    }

    fn charge_kernel_frames(&self, id: JobId, frames: u64, io: bool) -> Result<(), JobError> {
        let bytes = frames.saturating_mul(FRAME_BYTES);
        self.on_hart(|h| {
            self.0.ledger.charge(h, id, Resource::KernelBytes, bytes)?;
            if let Err(e) = self.0.machine.charge_kernel_frames(frames, io) {
                self.0.ledger.credit(h, id, Resource::KernelBytes, bytes);
                return Err(e);
            }
            self.0.ledger.note_charge(h);
            Ok(())
        })
    }

    /// Give back what `charge_frames` took (J2: once, by the caller's bookkeeping).
    pub fn credit_frames(&self, id: JobId, frames: u64) {
        self.on_hart(|h| {
            self.0.machine.credit_kernel_frames(frames, false);
            self.0.ledger.credit(
                h,
                id,
                Resource::KernelBytes,
                frames.saturating_mul(FRAME_BYTES),
            );
        });
    }

    /// `charge_frames` for the frames of the IOMMU's structures a job pays for (a domain's root and MSI table, its page tables, IOMMU-SPEC 5.3):
    /// the same charge, counted apart (`io_frames`) so the ledger can hold the rest of `kernel_frames` to the stacks and tables (J6 L6).
    pub fn charge_io_frames(&self, id: JobId, frames: u64) -> Result<(), JobError> {
        self.charge_kernel_frames(id, frames, true)
    }

    /// Give back what `charge_io_frames` took.
    pub fn credit_io_frames(&self, id: JobId, frames: u64) {
        self.on_hart(|h| {
            self.0.machine.credit_kernel_frames(frames, true);
            self.0.ledger.credit(
                h,
                id,
                Resource::KernelBytes,
                frames.saturating_mul(FRAME_BYTES),
            );
        });
    }

    /// The IOMMU frames jobs pay for (`charge_io_frames`), a part of `kernel_frames`.
    pub fn io_frames(&self) -> u64 {
        self.0.machine.io_frames()
    }

    /// Charge a new thread to `id` (`ksys::charge_thread`): one `Threads`, `record` kernel bytes for its record, and `frames` frames of kernel stack
    /// (kernel bytes to the job, frames of the commit), all or nothing. The thread takes its stack's frames from the kernel's own charge for the
    /// slots no thread pays for (`stack_own`) as far as it has them, and the commit moves by the difference in one step (`Machine::thread_stack`).
    /// `Exceeded` (QUOTA) when a job would pass a limit, `NoCommit` when the machine has no room for what is left; nothing changes on `Err`.
    pub fn charge_thread(&self, id: JobId, record: u64, frames: u64) -> Result<(), JobError> {
        let bytes = frames.saturating_mul(FRAME_BYTES).saturating_add(record);
        self.on_hart(|h| {
            let l = &self.0.ledger;
            l.charge(h, id, Resource::Threads, 1)?;
            if let Err(e) = l.charge(h, id, Resource::KernelBytes, bytes) {
                l.credit(h, id, Resource::Threads, 1);
                return Err(e);
            }
            if let Err(e) = self.0.machine.thread_stack(frames, STACK_FRAMES, true) {
                l.credit(h, id, Resource::KernelBytes, bytes);
                l.credit(h, id, Resource::Threads, 1);
                return Err(e);
            }
            l.note_charge(h);
            Ok(())
        })
    }

    /// Give back what `charge_thread` took (J2: once, when the thread ends), the commit moved in one step as for the charge.
    pub fn credit_thread(&self, id: JobId, record: u64, frames: u64) {
        let bytes = frames.saturating_mul(FRAME_BYTES).saturating_add(record);
        self.on_hart(|h| {
            self.0.ledger.credit(h, id, Resource::Threads, 1);
            self.0.ledger.credit(h, id, Resource::KernelBytes, bytes);
            let _ = self.0.machine.thread_stack(frames, STACK_FRAMES, false);
        });
    }

    /// How much more of `r` a charge to `id` could take right now: the smallest room along the chain (`u64::MAX` if nothing limits it), from the
    /// exact usage (the counters less the stock: a walk of every hart's cells, so not for a hot path).
    pub fn room(&self, id: JobId, r: Resource) -> u64 {
        let mut room = UNLIMITED;
        if r == Resource::Pages {
            room = self.commit_room();
        }
        if !self.exists(id) {
            return 0;
        }
        for c in self.chain(id) {
            let limit = self.0.ledger.limit(c, r);
            if limit != UNLIMITED {
                let used = self.usage(c).map_or(0, |u| u.get(r));
                room = room.min(limit.saturating_sub(used));
            }
        }
        room
    }

    /// Set the job's own limits on I/O-mapped pages and on interrupt vectors (IOMMU-SPEC 5.3; `UNLIMITED` for none; the calls set them through `Limits`, AC3, and this is for the host tests).
    /// Usage above a new limit is not an error: later charges fail until usage is back under it. Under the job's lock.
    pub fn set_io_limits(&self, id: JobId, io_pages: u64, vectors: u64) -> Result<(), JobError> {
        let mut limits = self.limits(id).ok_or(JobError::NoSuchJob)?;
        limits.io_pages = io_pages;
        limits.io_vectors = vectors;
        self.set_limits(id, limits)
    }

    /// The limit on `r` that applies to `id`: the smallest set on the job and its ancestors (`UNLIMITED` if none). No lock (the counters' limits).
    pub fn io_limit(&self, id: JobId, r: IoResource) -> u64 {
        self.chain(id)
            .map(|c| self.0.ledger.io_limit(c, r))
            .fold(UNLIMITED, u64::min)
    }

    /// The job's own limit on `r` as set (not inherited).
    pub fn io_own_limit(&self, id: JobId, r: IoResource) -> Option<u64> {
        self.exists(id).then(|| self.0.ledger.io_limit(id, r))
    }

    /// What the job and everything below it use of `r`.
    pub fn io_usage(&self, id: JobId, r: IoResource) -> Option<u64> {
        self.0.ledger.io_usage(id, r)
    }

    /// Charge `n` of `r` to `id` and every ancestor, all or nothing (J1): refused if the job or any ancestor would pass its own limit, which
    /// is the same as passing the smallest limit along the chain for the job's own usage. No lock (exact: not stocked).
    pub fn charge_io(&self, id: JobId, r: IoResource, n: u64) -> Result<(), JobError> {
        self.0.ledger.charge_io(id, r, n)
    }

    /// Give back what `charge_io` took (J2: exactly once, by the caller's bookkeeping).
    pub fn credit_io(&self, id: JobId, r: IoResource, n: u64) {
        self.0.ledger.credit_io(id, r, n);
    }

    /// Give back what `charge` took. No lock: into this hart's stock (or the counters), and pages to the machine's commit.
    pub fn credit(&self, id: JobId, r: Resource, n: u64) {
        self.on_hart(|h| {
            self.0.ledger.credit(h, id, r, n);
            if r == Resource::Pages {
                self.0.machine.credit(n);
            }
            if r == Resource::Threads {
                self.0
                    .machine
                    .stack_paid_move(n.saturating_mul(STACK_FRAMES), false);
            }
        });
    }
    /// Set the machine's pressure cell (at setup, before the ledger is shared: a registry bound to it holds a handle, `Registry::bind_ledger`).
    pub fn set_pressure(&mut self, cell: &'static crate::pressure::PressureCell) {
        match alloc::sync::Arc::get_mut(&mut self.0)
            .and_then(|t| alloc::sync::Arc::get_mut(&mut t.machine))
        {
            Some(m) => m.set_pressure(cell),
            None => debug_assert!(false, "set_pressure on a shared ledger or machine"),
        }
    }

    /// The ids of the processes in `job` or below it, in the walk's order (pre-order of the jobs, by id in each): a copy, for the host tests and
    /// the reports; the kernel's paths walk with a cursor ([`Jobs::walk`]).
    pub fn members(&self, job: JobId) -> Vec<u64> {
        let mut out = Vec::new();
        if !self.exists(job) {
            return out;
        }
        let mut w = self.walk(job);
        while let Some(pid) = self.walk_next(&mut w) {
            out.push(pid);
        }
        out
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
        let j = Jobs::new();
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
        let j = Jobs::new();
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
        let j = Jobs::new();
        assert_eq!(j.limits(JobId::ROOT), Some(Limits::UNLIMITED));
        assert_eq!(j.charge(JobId::ROOT, Resource::Pages, 1 << 40), Ok(()));
        j.credit(JobId::ROOT, Resource::Pages, 1 << 40);
        j.retain(JobId::ROOT);
        j.release(JobId::ROOT);
        j.release(JobId::ROOT); // (the kernel's own use is permanent: nothing changes it)
        assert!(j.exists(JobId::ROOT));
        assert_eq!(j.live(), 1);
    }

    /// A job freed while something is still charged to it is a bug of the caller, and the death's check finds it (T355: the check is made on the
    /// counters once the stock is drained, so a stock cell that holds a batch beside the leaked amount does not hide it). A stocked resource.
    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "a freed job still has usage: 1 on counter")]
    fn a_stocked_charge_never_credited_is_caught_at_the_jobs_death() {
        let j = Jobs::new();
        let a = j.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
        j.charge(a, Resource::Objects, 1).unwrap();
        j.release(a);
    }

    /// The same for a resource charged exactly, which has no stock.
    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "a freed job still has usage: 1 on counter")]
    fn an_exact_charge_never_credited_is_caught_at_the_jobs_death() {
        let j = Jobs::new();
        let a = j.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
        j.charge(a, Resource::Processes, 1).unwrap();
        j.release(a);
    }

    #[test]
    fn a_charge_stops_at_the_limit_and_changes_nothing_when_it_fails() {
        let j = Jobs::new();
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
        let j = Jobs::new();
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
        let j = Jobs::new();
        let top = j.create(JobId::ROOT, lim(UNLIMITED, UNLIMITED, 5)).unwrap();
        let low = j.create(top, Limits::UNLIMITED).unwrap();
        assert_eq!(j.charge(low, Resource::Pages, 6), Err(JobError::Exceeded));
        assert_eq!(j.usage(low).unwrap(), Usage::default());
        assert_eq!(j.usage(top).unwrap().pages, 0);
        assert_eq!(j.usage(top).unwrap().processes, 0);
    }

    #[test]
    fn lowering_a_limit_below_usage_blocks_new_charges_only() {
        let j = Jobs::new();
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
        let j = Jobs::new();
        let a = j.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
        let b = j.create(a, Limits::UNLIMITED).unwrap();
        assert_eq!(j.live(), 3);
        j.release(a); // a's creator lets go: b still holds a
        assert!(j.exists(a));
        j.retain(b); // a process in b
        j.release(b); // b's creator lets go: the process still holds it
        assert!(j.exists(b) && j.exists(a));
        j.release(b); // the process ends: b's record is freed
        assert!(
            !j.exists(b) && j.exists(a),
            "a stays until the unlink takes b out of its list"
        );
        j.unlink_pending(usize::MAX); // the collector's step: b's slot is given back, and b's hold on a goes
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
        let j = Jobs::new();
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
        j.unlink_pending(usize::MAX);
        assert_eq!(j.usage(top).unwrap().jobs, 0);
        assert!(j.create(top, Limits::UNLIMITED).is_ok());
    }

    #[test]
    fn within_follows_the_tree() {
        let j = Jobs::new();
        let a = j.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
        let b = j.create(a, Limits::UNLIMITED).unwrap();
        let c = j.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
        assert!(j.is_within(b, a) && j.is_within(b, JobId::ROOT) && j.is_within(a, a));
        assert!(!j.is_within(a, b) && !j.is_within(c, a) && !j.is_within(b, c));
    }

    /// KLIM1 (review): `create`'s late failure. The room reserved for the child in its parent's list was used by a racing sibling and could not be made
    /// again (the kernel short of memory at that moment), after the child's charge was made: `undo_create` takes the charge back, and the slot is as a
    /// free one is. Driven by the steps `create_in` takes up to that point (a scripted interleave: the race and the shortage cannot be made on the host).
    #[test]
    fn an_undone_creation_leaves_no_charge_no_use_and_no_list_entry() {
        let jobs = Jobs::new();
        let parent = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
        let before = jobs.usage(JobId::ROOT).unwrap();
        let live = jobs.live();
        let uses = jobs.hot(parent).unwrap().uses.load(Ordering::Acquire);
        // the creation up to its charge, as `create_in` makes it
        let i = jobs.0.dir.take().unwrap();
        let id = JobId(i);
        let hot = jobs.hot(id).unwrap();
        jobs.0.heads.set_parent(id, Some(parent));
        jobs.on_hart(|h| jobs.0.ledger.create(h, id, parent, &Limits::UNLIMITED))
            .unwrap();
        assert_eq!(
            jobs.usage(JobId::ROOT).unwrap().get(Resource::Jobs),
            before.get(Resource::Jobs) + 1,
            "the charge is made"
        );
        // the place in the parent's list is refused: the charge goes back
        assert_eq!(
            jobs.undo_create(id, hot, JobError::NoCommit),
            Err(JobError::NoCommit)
        );
        assert_eq!(
            jobs.usage(JobId::ROOT).unwrap().get(Resource::Jobs),
            before.get(Resource::Jobs),
            "the job count is back"
        );
        assert!(!jobs.exists(id), "the record is freed");
        assert_eq!(jobs.live(), live, "no live job was added");
        assert_eq!(
            jobs.hot(parent).unwrap().uses.load(Ordering::Acquire),
            uses,
            "the parent holds no use for it"
        );
        assert!(
            jobs.locked(parent, |b| !b.children.contains(&id.0))
                .unwrap(),
            "no list holds it"
        );
        // the slot is as a free one: given back, it is the next job
        jobs.0.dir.give(i);
        assert_eq!(jobs.create(parent, Limits::UNLIMITED).unwrap(), id);
    }

    /// KLIM1 (follow-up): a `create` refused for what dead jobs still hold is tried once more after a bounded unlink of its own. A parent kept alive only by a
    /// dead child is freed, and its job count credited, by the unlink: with room for one job below `top`, a nested job closed (its last use, then its child's)
    /// leaves the count at 1 until the unlink, and the next `create` below `top` is not refused.
    #[test]
    fn a_create_right_after_a_nested_close_is_not_refused_for_the_unlinks_lag() {
        let jobs = Jobs::new();
        let top = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
        let mid = jobs.create(top, Limits::UNLIMITED).unwrap();
        let leaf = jobs.create(mid, Limits::UNLIMITED).unwrap();
        let mut l = Limits::UNLIMITED;
        l.jobs = 1; // room for one job below `top`
        jobs.set_limits(top, l).unwrap();
        assert_eq!(
            jobs.create(top, Limits::UNLIMITED),
            Err(JobError::Exceeded),
            "the limit binds"
        );
        jobs.release(mid); // (the creator's use: the leaf's keeps the record)
        jobs.release(leaf); // (the leaf is freed at once; the mid, kept by it, waits for the unlink)
        assert!(jobs.unlinks_pending());
        let again = jobs.create(top, Limits::UNLIMITED);
        assert!(again.is_ok(), "refused for the lag: {again:?}");
        // a limit that really binds is still a refusal, after one bounded pass
        assert_eq!(jobs.create(top, Limits::UNLIMITED), Err(JobError::Exceeded));
    }

    #[test]
    fn the_number_of_jobs_is_bounded_by_the_directory() {
        let j = Jobs::with_capacity(70);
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
        assert_eq!(j.live(), 70);
        // (the freed job's slot is used again after the unlink, not before: the refused creation does it itself, once, and then has the slot)
        let gone = made.pop().unwrap();
        j.release(gone);
        assert!(j.unlinks_pending());
        let again = j.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
        assert_eq!(again.index(), gone.index());
        assert!(!j.unlinks_pending());
        assert_eq!(
            j.create(JobId::ROOT, Limits::UNLIMITED),
            Err(JobError::TooManyJobs)
        );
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
        let j = Jobs::new();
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
