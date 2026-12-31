//! Per-hart state (S5, spec section 3). `tp` holds `&PerHart` in kernel code and is never
//! restored from a trap frame on a return to the kernel; the user's `tp` lives in the trap frame,
//! and `sscratch` holds `&PerHart` while a hart is in user mode (0 in the kernel). A `PerHart` is
//! read only with interrupts off (or by its own hart in the trap path), so a thread that
//! migrates between harts never sees another hart's record through a stale pointer.

use core::sync::atomic::{
    AtomicBool, AtomicU16, AtomicU32, AtomicU64, AtomicU8, AtomicUsize, Ordering,
};

/// A per-hart table sized at boot (OD279, KSC5): hart 0's element is in the image (the boot hart runs before there is a heap, and before the device tree's hart count
/// is known), and the other harts' are made once, by `init`, from the count the tree gave, on the heap, never freed. Nothing is a static array of 64 any more; an index
/// at or past the count is a bug (a panic), and a table before `init` has one element.
///
/// `init` runs on the boot hart before any other hart is started (`smp::size_for`), and the start of a hart (`hart_start`) orders it before that hart's first read:
/// the pointer is stored with release and read with acquire all the same, so a table is never seen half made.
pub struct Table<T: 'static> {
    first: T,
    rest: core::sync::atomic::AtomicPtr<T>,
    len: AtomicUsize,
    make: fn() -> T,
}

// SAFETY: `first` and the elements behind `rest` are shared by reference between harts like any static, and `T: Sync` is what that needs: no element is ever moved to
// another hart after `init` made it (on the boot hart, before the others exist), and none is dropped. `rest` is written once (release) before the other harts exist.
unsafe impl<T: Sync> Sync for Table<T> {}

impl<T: 'static> Table<T> {
    /// A table of one element (`first`, hart 0's); `make` makes each other hart's at `init`.
    pub const fn new(first: T, make: fn() -> T) -> Table<T> {
        Table {
            first,
            rest: core::sync::atomic::AtomicPtr::new(core::ptr::null_mut()),
            len: AtomicUsize::new(1),
            make,
        }
    }

    /// Make the elements of harts 1 to `harts - 1` (once, at boot, before the other harts start).
    #[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under (an element is built on it, then moved to the heap)
    pub fn init(&self, harts: usize) {
        assert!(
            self.len.load(Ordering::Relaxed) == 1 && self.rest.load(Ordering::Relaxed).is_null(),
            "a per-hart table is sized once"
        );
        let mut v: alloc::vec::Vec<T> = alloc::vec::Vec::with_capacity(harts.saturating_sub(1));
        for _ in 1..harts {
            v.push((self.make)());
        }
        let slice: &'static mut [T] = alloc::boxed::Box::leak(v.into_boxed_slice());
        self.rest.store(slice.as_mut_ptr(), Ordering::Release);
        self.len.store(harts.max(1), Ordering::Release);
    }

    /// How many harts the table has an element for (1 before `init`).
    pub fn len(&self) -> usize {
        self.len.load(Ordering::Acquire)
    }

    /// Hart `h`'s element.
    #[allow(clippy::panic, clippy::arithmetic_side_effects)] // INVARIANT: a hart index is below the count the table was sized for; h - 1 is below len - 1 there
    pub fn get(&self, h: usize) -> &T {
        if h == 0 {
            return &self.first;
        }
        assert!(
            h < self.len.load(Ordering::Acquire),
            "hart {h} is past the table's {} harts",
            self.len.load(Ordering::Relaxed)
        );
        // SAFETY: `len` was stored after `rest` (release, acquire above) and `h - 1` is below `len - 1`, so the slice `init` leaked has this element; it is never freed or moved.
        unsafe { &*self.rest.load(Ordering::Acquire).add(h - 1) }
    }

    /// Hart `h`'s element, or `None` past the count.
    pub fn try_get(&self, h: usize) -> Option<&T> {
        (h < self.len()).then(|| self.get(h))
    }

    /// Every hart's element, hart 0 first.
    pub fn iter(&self) -> impl Iterator<Item = &T> {
        (0..self.len()).map(move |h| self.get(h))
    }

    /// Is `p` the address of one of the table's elements?
    pub fn owns(&self, p: *const T) -> bool {
        if core::ptr::eq(p, &self.first) {
            return true;
        }
        let rest = self.rest.load(Ordering::Acquire);
        let n = self.len().saturating_sub(1);
        !rest.is_null()
            && (rest as usize
                ..(rest as usize).saturating_add(n.saturating_mul(core::mem::size_of::<T>())))
                .contains(&(p as usize))
    }
}

/// Why a hart was sent an IPI (bits of `PerHart::pending`).
pub const IPI_RESCHED: u32 = 1;
/// Open or retire interrupt identities in this hart's IMSIC file (IOMMU4, IOMMU-SPEC 8.1): the flag `aia::has_work` reads says what.
pub const IPI_IRQ: u32 = 4;
/// Stop here until the frame ledger's audit is done (MLK1, `quiesce`).
pub const IPI_PAUSE: u32 = 8;
/// (Test kernels) Hold the handler 6 ms with interrupts off: the planted delay of `a_late_timer_interrupt_names_what_held_it`.
pub const IPI_LATE_PLANT: u32 = 16;

/// The lock-order checker's record of what a hart holds. Touched only by its own hart with interrupts off (X6).
pub struct HeldCell(core::cell::UnsafeCell<klock::Held>);

// SAFETY: only the owning hart reads or writes it, with interrupts off, so there is never a concurrent access.
unsafe impl Sync for HeldCell {}

impl HeldCell {
    #[track_caller]
    pub fn with<R>(&self, f: impl FnOnce(&mut klock::Held) -> R) -> R {
        // (the cell is this hart's: a thread that is interrupted with interrupts on can resume on another hart and read that hart's, which
        // another thread is changing, so every use is made with interrupts off: the rule above, checked)
        debug_assert!(
            !crate::arch::irq::enabled(),
            "a hart's lock record is read with interrupts on (the thread may move to another hart and read that one's)"
        );
        // SAFETY: see the `Sync` impl: one hart, interrupts off, no re-entry (the closure takes no locks).
        f(unsafe { &mut *self.0.get() })
    }
}

/// What the thread running on this hart owes before it runs on (T335 slice E, OD285: `kcore::cowsync::Owed`, the families it logged copies into and
/// its own space's flush). The running thread's: `thread::reschedule` carries it on the thread's stack across a switch, as it does the window counts.
/// Touched only by its own hart with interrupts off.
pub struct OwedCell(core::cell::UnsafeCell<kcore::cowsync::Owed>);

// SAFETY: only the owning hart reads or writes it, with interrupts off, so there is never a concurrent access.
unsafe impl Sync for OwedCell {}

impl OwedCell {
    const fn new() -> OwedCell {
        OwedCell(core::cell::UnsafeCell::new(kcore::cowsync::Owed::new()))
    }
}

/// A hart's spare box of `T` (OSP4 part 3: the hot calls' answer; ORG4: a converted call's section): touched only by its own hart with interrupts off, and only
/// to take it out or put it back.
pub struct BoxCell<T>(core::cell::UnsafeCell<Option<kcore::fbox::FBox<T>>>);

/// A hart's spare answer for the hot calls.
pub type AnswerCell = BoxCell<kcore::observe::Answer>;

// SAFETY: only the owning hart reads or writes it, with interrupts off, so there is never a concurrent access; a box taken on one hart may be put back on another
// (a call that slept), so what it holds must be `Send`.
unsafe impl<T: Send> Sync for BoxCell<T> {}

impl<T> BoxCell<T> {
    const fn new() -> BoxCell<T> {
        BoxCell(core::cell::UnsafeCell::new(None))
    }

    /// Take this hart's box out (`None`: a call that sleeps holds it). Interrupts must be off (checked).
    pub fn take(&self) -> Option<kcore::fbox::FBox<T>> {
        debug_assert!(
            !crate::arch::irq::enabled(),
            "a hart's spare box is used with interrupts on"
        );
        // SAFETY: see the `Sync` impl: one hart, interrupts off, no re-entry.
        unsafe { (*self.0.get()).take() }
    }

    /// Put a box back if the hart has none; otherwise it is given back to the caller (to drop with no lock held).
    pub fn put(&self, a: kcore::fbox::FBox<T>) -> Option<kcore::fbox::FBox<T>> {
        debug_assert!(
            !crate::arch::irq::enabled(),
            "a hart's spare box is used with interrupts on"
        );
        // SAFETY: see the `Sync` impl: one hart, interrupts off, no re-entry.
        let slot = unsafe { &mut *self.0.get() };
        if slot.is_some() {
            return Some(a);
        }
        *slot = Some(a);
        None
    }
}

/// A hart's spare answer buffers (`kcore::observe::NoteBufs`): what a hot call that sleeps gave up, for the next answer that collects on the hart.
/// Touched only by its own hart with interrupts off.
pub struct BufsCell(core::cell::UnsafeCell<Option<kcore::observe::NoteBufs>>);

// SAFETY: only the owning hart reads or writes it, with interrupts off, so there is never a concurrent access; the buffers are of plain ids, made on one
// hart and freed on any.
unsafe impl Sync for BufsCell {}

impl BufsCell {
    const fn new() -> BufsCell {
        BufsCell(core::cell::UnsafeCell::new(None))
    }

    /// Take this hart's buffers out. Interrupts must be off (checked).
    pub fn take(&self) -> Option<kcore::observe::NoteBufs> {
        debug_assert!(
            !crate::arch::irq::enabled(),
            "a hart's spare buffers are used with interrupts on"
        );
        // SAFETY: see the `Sync` impl: one hart, interrupts off, no re-entry.
        unsafe { (*self.0.get()).take() }
    }

    /// Put buffers here if the hart has none; otherwise it is given back to the caller (to drop with no lock held).
    pub fn put(&self, r: kcore::observe::NoteBufs) -> Option<kcore::observe::NoteBufs> {
        debug_assert!(
            !crate::arch::irq::enabled(),
            "a hart's spare buffers are used with interrupts on"
        );
        // SAFETY: see the `Sync` impl: one hart, interrupts off, no re-entry.
        let slot = unsafe { &mut *self.0.get() };
        if slot.is_some() {
            return Some(r);
        }
        *slot = Some(r);
        None
    }
}

/// The running thread's record (`OwedCell`) and its id, with interrupts off **before** the hart is read, so the thread cannot move between the read and
/// the use (the closure takes no lock and does not switch).
pub fn owed<R>(f: impl FnOnce(u64, &mut kcore::cowsync::Owed) -> R) -> R {
    crate::arch::irq::off(|| {
        let me = this();
        // SAFETY: see `OwedCell`'s `Sync` impl: this hart's own record, interrupts off, no re-entry (the closure takes no locks).
        f(me.running.load(Ordering::Relaxed), unsafe {
            &mut *me.owed.0.get()
        })
    })
}

/// This hart's block of VMO uids (CNT1, OD415 (1): `kcore::vmofam::UidCursor`). Touched only by its own hart with interrupts off.
pub struct UidCell(core::cell::UnsafeCell<kcore::vmofam::UidCursor>);

// SAFETY: only the owning hart reads or writes it, with interrupts off, so there is never a concurrent access.
unsafe impl Sync for UidCell {}

impl UidCell {
    const fn new() -> UidCell {
        UidCell(core::cell::UnsafeCell::new(kcore::vmofam::UidCursor::new()))
    }
}

/// The first of `n` (1 or 2) consecutive VMO uids from this hart's block, refilled from `shared` a block at a time (`NoMemory` past the counter's limit,
/// nothing changed). No lock: the cursor is this hart's, with interrupts off, and the refill is one `Relaxed` `fetch_add`.
pub fn take_uids(shared: &AtomicU64, n: u64) -> Result<u64, abi::status::Status> {
    crate::arch::irq::off(|| {
        let me = this();
        // SAFETY: see `UidCell`'s `Sync` impl: this hart's own record, interrupts off, no re-entry (the closure takes no locks).
        unsafe { &mut *me.uids.0.get() }.take(shared, n)
    })
}

/// The states of a hart (PM1, KERNEL-V1-SPEC 5.3; the numbers are what `hart_info` returns).
pub const HART_OFFLINE: u8 = 0;
pub const HART_STARTING: u8 = 1;
pub const HART_ONLINE: u8 = 2;
pub const HART_DRAINING: u8 = 3;

/// The layout of the first three fields is used by the trap assembly (`arch/riscv64/trap.rs`, `arch/riscv64/usermode.rs`).
#[repr(C)]
pub struct PerHart {
    /// Offset 0: the top of the kernel stack the next trap from user mode will use; written on
    /// every return to user mode.
    pub kstack_top: AtomicU64,
    /// Offset 8: scratch for the user's `sp` while the trap entry switches stacks.
    pub scratch_sp: AtomicU64,
    /// Offset 16: the top of this hart's emergency stack, which the trap entry switches to when a trap
    /// is taken with `sp` inside a kernel stack's guard region (a kernel stack overflow).
    pub emergency_top: AtomicU64,
    /// (T284, test kernels) The last return from a trap on this hart, written by `trap_epilogue`: the pc returned to, the `time`
    /// counter, and the frame's `scause` and `a7`. What a late timer interrupt is judged against (`kcore::pause::late_kind`).
    pub resume_pc: AtomicU64,
    pub resume_at: AtomicU64,
    pub resume_cause: AtomicU64,
    pub resume_a7: AtomicU64,
    pub resume_in: AtomicU64,
    /// (T284, test kernels) The hart's last switch: when, and the thread it left.
    pub switch_at: AtomicU64,
    pub switch_from: AtomicU64,
    /// (T284, test kernels) The idle loop's last halt: when it began and ended (`time` counter).
    pub halt_in: AtomicU64,
    pub halt_out: AtomicU64,
    /// Dense index of this hart (0 is the boot hart).
    pub index: AtomicUsize,
    /// The SBI hart id.
    pub hart_id: AtomicUsize,
    /// Set (release) once the hart is running kernel code.
    pub online: AtomicBool,
    /// The hart's state for `hart_info` (PM1): `HART_OFFLINE`, `HART_STARTING`, `HART_ONLINE`, `HART_DRAINING`. Only the hart itself finishes a transition.
    pub hart_state: AtomicU8,
    /// Timer interrupts this hart has taken.
    pub timer_ticks: AtomicU64,
    /// (IPF3) `SHARED` futex waits that slept on the quiet path on this hart, and `SHARED` quiet wakes that woke someone (`debug_stat` 381 and 382).
    pub quiet_shared_sleeps: AtomicU64,
    pub quiet_shared_wakes: AtomicU64,
    /// (NR10) The longest walk of a futex bucket's list of key heads this hart has made (`debug_stat` 411): the number of distinct futex keys that had sleepers in one
    /// bucket when this hart looked for a key's queue. A statistic: `fetch_max` by this hart's own calls, read by `debug_stat` from any hart.
    pub futex_walk_max: AtomicU32,
    /// Kernel timer objects whose expiry ran on this hart (OF1; the boot self-test reads it).
    pub timer_fired: AtomicU64,
    /// Inter-hart interrupts (IPIs) this hart has taken.
    pub ipis: AtomicU64,
    /// Is the hart in (or entering) user mode right now?
    pub in_user: AtomicBool,
    /// Set when this hart is part of the scheduler (its idle thread exists).
    pub in_sched: AtomicBool,
    /// Reschedule IPIs this hart has handled.
    pub resched_ipis: AtomicU64,
    /// Pending IPI reasons.
    pub pending: AtomicU32,
    /// The next timer deadline of this hart (`time` counter value).
    pub deadline: AtomicU64,
    /// The value of `tp` this hart saw when it bound itself (must equal this record's address).
    pub tp_seen: AtomicUsize,
    /// What this hart holds (a stack of lock classes), for the lock-order checker.
    pub held: HeldCell,
    /// The order test is probing on this hart (`lockcheck::order_check`): a violation the checker finds here is counted in
    /// `order_probe_hits` instead of panicking. Per hart, so a real violation on another hart still panics meanwhile.
    pub order_probing: core::sync::atomic::AtomicBool,
    pub order_probe_hits: AtomicU32,
    /// The device identities this hart claimed from its interrupt file and has not delivered yet (IOMMU4): here, not on the trap's stack
    /// (KT13). Only this hart touches it, in its trap path with interrupts off.
    pub claimed: kcore::msiid::IdSet,
    /// The address-space token last installed for user mode on this hart (so a switch is made only when needed).
    pub active_aspace: AtomicU64,
    /// The process id of the user thread this hart is running (0: none), published at every return to user mode before the process's marks are read
    /// (`kcore::attention::enter`, KSC2: a kill, stop or suspend kicks the harts that publish its process) and so true for every return to user mode:
    /// `futex_wake` (L14) reads it instead of the thread-to-process map.
    pub cur_pid: AtomicU64,
    /// The text range of that process's system library (AB8: zero when it has none): an `ecall` from user mode is allowed only from inside it.
    /// Written beside `cur_pid`.
    pub cur_lib_start: AtomicU64,
    pub cur_lib_end: AtomicU64,
    /// The address-space lock of that process (null: none): the page-fault path reaches the space through it (L17 part c).
    /// Valid while this hart runs a thread of the process, which keeps the process (and its `Arc`) alive.
    pub cur_as: core::sync::atomic::AtomicPtr<klock::aslock::AsCell>,
    /// The handle-table cell of that process (null: none; OSP4 part 3): the hot calls with no `OBJ0` (`user::hot`) take the caller's `HT` through it.
    /// Written beside `cur_as` (`publish_running`, `activate_current_quiet`); valid while this hart runs a thread of the process, as `cur_as` is.
    pub cur_ht: core::sync::atomic::AtomicPtr<klock::htcell::HtCell>,
    /// A hot call began on this hart's quiet path, **slept** (so the thread may have left the hart and come back to this one, or have woken on this one after another
    /// thread's process was published here and torn down), and fell back to the full path (MLK follow-up, smoke run 48292281023): `cur_as`, `cur_ht` and
    /// `attention_seen` are then another thread's, or a freed process's, so the full call must not read them (`user::syscall_entry_epoch`, `running_growth`).
    /// Set by `hot::hot_syscall_inner` as it returns false, read by the trap handler's full path and taken at the start of the call (`user::user_syscall`).
    pub quiet_moved: AtomicBool,
    /// The answer the hot calls on this hart collect into (OSP4 part 3, `user::hot`): taken out by a call before its locks and put back after (a call
    /// that sleeps keeps it, without its buffers, and the next call here makes another), so a call never shares one.
    pub hot_ans: AnswerCell,
    /// The buffers of a hot call that sleeps (`hot::give_bufs`): the next answer collected into on this hart takes them, so the heap holds one set a
    /// hart, not one a sleeper.
    pub hot_bufs: BufsCell,
    /// The answer the external-interrupt path collects its wakes into (OSP5 item 4, `user::irq_fired`): made at boot with a fixed room (`user::fresh_state`)
    /// and never fitted again, so an interrupt allocates nothing (X8). Taken out for a fire and put back with what it collected; its wakes are made after the
    /// interrupt's locks (`wake::deliver_irq_wakes`), which empty it.
    pub irq_ans: AnswerCell,
    /// The section a converted call collects its wakes, its removed-handle notes and its dying list in (ORG4: the calls that run with no `OBJ0`, `user::call`).
    /// The call takes it out at its start and puts it back at its end, on whatever hart it ends.
    pub cold_sec: BoxCell<kcore::observe::Section>,
    /// The longest hold of an object lock (`OBJ`, any instance; the outermost of a nested pair) on this hart since `debug_stat` 318 last read it, in
    /// the clock's units, and when the current hold began and how deep it is (OSP4 part 3: the suite's `a_big_message_is_copied_outside_the_lock`).
    pub obj_hold_max: AtomicU64,
    pub obj_hold_at: AtomicU64,
    pub obj_hold_depth: AtomicU32,
    /// Takes of the memory locks on this hart (T304): `VMO`, the outermost entries of the job ledger's gate (LGS3: `JOBS`'s takes until then; a job's
    /// own lock, `JOB`, is not counted here) and `FRAME`, in that order (`debug_stat` 241 to 243). The locks' takes are counted by the lock's own
    /// acquire hook (`lockcheck::Machine::acquired`), so a path that reaches a memory lock any way at all is seen, and the gate's by `kmem::ledger_gate`
    /// (`lockcheck::count_ledger_entry`); a release kernel without the suite counts nothing.
    pub mem_takes: [AtomicU64; 3],
    /// The lock-take counters of this hart, per class (KSC1: takes, contended takes and the time they waited; `debug_stat` 310 to 315). Written
    /// by this hart only, in every build.
    pub lock_stats: klock::stats::HartStats,
    /// What this hart is doing, for the lock census (LA1: a system call's number, a trap's id, a kernel thread's kind; `census::path`): written by this hart only,
    /// with interrupts off, by plain stores; a thread's own tag goes with it across a switch (`thread::reschedule`).
    pub path: AtomicU16,
    /// The wakes of the deferred workers this hart owes (ODV1: a bit per kind, `kcore::deferred::KIND_*`): a producer that queued work while it held a lock set the kind's
    /// bit, and `deferred::kick_owed` makes the wake at the next point where the hart holds no lock.
    pub kicks: kcore::deferred::KickWord,
    /// How deep this hart is in the refill or drain of a per-hart cache (LA1): a take made while it is above 0 is in the census's refill column. This hart only.
    pub refilling: AtomicU8,
    /// This hart's census table (`klock::census::Census`), null unless the kernel line has `census=on`: set once at boot, before the other harts start, and never freed.
    pub census: klock::census::Slot,
    /// The family whose section this hart has open in a memory session (`vmofam::Session`, T311): the address of its cell, 0 for none. A frame
    /// operation a section's view of the frame database makes for itself (`kmem::SectionLeaf`) publishes what it moved to this family's frames,
    /// with `FRAME` held. Written and read by this hart only.
    pub mem_open: AtomicUsize,
    /// The open section is a page fault's (`vmofam::Session::fault`): its waits and takes are counted apart (`debug_stat` 264 to 269).
    pub mem_fault: AtomicBool,
    /// How deep this hart is inside the build of a promised index leaf for a memory session (OD228, T311: `vmofam`'s ledger slot marks the
    /// hart, since builds of unrelated families run at once). Touched with the family's lock held (interrupts off).
    pub promise_build: AtomicU32,
    /// How deep this hart is inside `heap::nofail` (class N: the class-N reserve of frames may be used, KT9, OD223). Touched with interrupts off.
    pub nofail_depth: AtomicU32,
    /// Set while this hart takes a frame for a promised build (OD228) that its promise could not pay, so paid from the class-N reserve: the
    /// frame is taken as class N (below the leaf's floor, which `heap::settle` lowers for the draw after it), as the reserve was drawn for it.
    /// Touched with interrupts off, under `HEAP`.
    pub promise_draw: AtomicBool,
    /// This hart's cell of the machine's commit counter (LGS2, OD341, `kcore::commit`): its stock of commit in the low half, the stock as last
    /// counted in the high half. Changed by one compare-and-swap or swap, mostly by this hart; another hart's drain takes it whole.
    pub commit_stock: AtomicU64,
    /// Credits merging into this hart's cell now (LGS2, the Opus re-review: `kcore::commit`'s merge marks it, then looks for a summing refusal;
    /// the summer reads every hart's). Beside the cell, so a credit writes only this hart's line.
    pub commit_merging: AtomicU64,
    /// This hart's stock of the job ledger (LGS3, OD340, OD342, `kcore::ledger::Stock`): charges and credits of this hart taken from and put into it
    /// with no lock. Changed by this hart with interrupts off (`commit::Harts::pinned`), and drained whole by another hart's refusal or a job's death.
    pub ledger_stock: kcore::ledger::Stock,
    /// How deep this hart is inside the job ledger's gate (LGS3, OD342, `kmem::ledger_gate`): the frame ledger's audit waits for every hart's to be 0
    /// before it reads the books, as it took `JOBS` before. Changed by this hart with interrupts off; read by the auditor.
    pub ledger_open: AtomicU32,
    /// How deep this hart is inside an account path of the heap (LGS2: `heap::at_jobs`, `at_section_end`, `at_section_end_unledgered`, the
    /// rebalance), which take no `HEAP`: a take of `HEAP` inside one is counted (`heap::acct_takes`, `debug_stat` 354). Touched with
    /// interrupts off.
    pub acct_path: AtomicU32,
    /// How deep this hart is inside `heap::transient` (OD227 point 7: a run above the stated order is allowed there only; a debug kernel checks
    /// it). Touched with interrupts off.
    pub transient_depth: AtomicU32,
    /// The thread this hart is running (its context's id). Written only by this hart; read by it with no lock.
    pub running: AtomicU64,
    /// The record of the thread this hart is running (`thread::ThreadRec`, as an address; 0 before the hart runs a thread): written by the switch beside `running` (TTB1;
    /// `thread::pick_next`, interrupts off), so the running thread finds its own record (its binding, its observer record, its stack) with no lookup and no lock. It is valid
    /// while the thread runs here: a record is removed only by the reap of an exited thread that has been switched away from.
    pub running_rec: AtomicUsize,
    /// Where the running thread's saved FP and vector copies are (`thread::set_fp_bufs`, 0: none; OSP4 part 3, re-review B3): the lock-free return to
    /// user mode (`fp::return_to_user_with`) reads them here with no lock. Written with `running` (`thread::pick_next`, which loads the incoming thread's record's copy) and by
    /// `set_fp_bufs` for the thread that runs here (it is the thread itself that calls it, or it is parked and runs nowhere); a thread's boxes are freed by the thread itself on its way out (`thread_gone`, after `set_fp_bufs` cleared them; it never returns to user
    /// mode) or replaced for a parked thread (a debugger's write).
    pub run_fp_bufs: [AtomicUsize; 2],
    /// The thread this hart is switching away from (set just before the switch, taken by the `finish_switch` that completes it; 0:
    /// none): the thread that resumes here finds out whether the one it replaced has exited and must be reaped (SCHED-SMP-SPEC 3.6).
    pub prev: AtomicU64,
    /// A wake or priority change on this hart designated another thread to run here: the switch happens at the next defined point
    /// (`thread::preempt_point`), never inside the wake (SCHED-SMP-SPEC X7). Written and read by this hart only, interrupts off.
    pub need_resched: AtomicBool,
    /// This hart holds the others stopped (`quiesce::stop_others`): no thread is replaced here until the hold ends, because the right to stop them is the hart's, not the
    /// thread's, and a thread that runs here meanwhile asking for it again would find the hart its owner (a wake the reading's own section ends with, such as an owed
    /// worker's, asked for a switch at `thread::preempt_point`). Written and read by this hart only, interrupts off.
    pub stopping: AtomicBool,
    /// OMM4 (LA5 O2): this hart is inside a reclaim drop's stretch with interrupts off (`calls::reclaim_drop`), in which no switch point may come: `irq::window`
    /// and `thread::preempt_point` assert it is down (debug builds). Written and read by this hart only, interrupts off.
    pub no_switch: AtomicBool,
    /// T206: this hart is inside `irq::window()` (a syscall's interrupts-on gap); a trap taken then only sets `need_resched` (never switches or grows the heap on the syscall's stack).
    pub syscall_window: AtomicBool,
    /// AC6 (KW1): the `irq::window()` passes of the system call the running thread is in (reset as the call enters, `user::trap::user_syscall`),
    /// and of the last call it finished (`debug_stat` 300). Both are the running thread's: `thread::reschedule` carries them on the thread's
    /// stack across a switch, as it does the rest of its state, so a thread that moves to another hart takes them along. Touched with interrupts off.
    pub call_windows: AtomicU64,
    pub last_call_windows: AtomicU64,
    /// What the running thread owes before it runs on (`OwedCell`).
    pub owed: OwedCell,
    /// This hart's block of VMO uids (CNT1).
    pub uids: UidCell,
    /// Whether the wakes a call of this hart is about to make are a direct hand-off to this hart (a `channel_call` that queued its request and blocks next,
    /// L24): set by the call that decided it, read and cleared where its wakes are made (`user::call::wake_answer`).
    pub wake_sync: AtomicBool,
    /// Debug: the wakes this hart has claimed for an answer's chain and not yet made (`kcore::observe::Answer::drain_wakes`: none may be owed where the
    /// hart can be switched, take a preemption point or turn its interrupts on).
    #[cfg(debug_assertions)]
    pub chain_owed: core::sync::atomic::AtomicUsize,
    /// The slices of dying lists this hart's payers paid (`user::wake::pay_dying`, ORG1: a slice is at most `RELEASE_UNITS` references), and the part of them paid
    /// by the collector and the creating calls' rounds: plain words written by their own hart, summed at the read (`debug_stat` 333, 334).
    pub slices_paid: AtomicU64,
    pub slices_off_path: AtomicU64,
    /// The value of the running process's attention word (`AsCell::attention`, KSC2) this hart last saw at a return to user mode (0: none, a new
    /// thread's first entry): a trap from user mode that finds the word unchanged has no kill, stop or suspend to look for and needs no big lock
    /// (L12b). Published beside `cur_pid`, which says whose word it is (`kcore::attention`).
    pub attention_seen: AtomicU64,
    /// KSC2 (`debug_stat` 316 and 317): the attention kicks sent to this hart (a kill, stop or suspend of the process it was running), and the traps
    /// from user mode on this hart that found the running process's word moved since its last return, so took the full path.
    pub attention_kicks: AtomicU64,
    pub attention_full: AtomicU64,
    /// Idle accounting (PM2): entries into `wfi`, entries into the firmware's retentive suspend (a long idle), and the nanoseconds spent idle.
    pub idle_wfi: AtomicU64,
    pub idle_suspend: AtomicU64,
    pub idle_ns: AtomicU64,
    /// The thread whose latest FP (resp. vector) state this hart's register file holds, 0 for none (PL3, T166): set by the load and save paths of
    /// `arch::fp` (this hart's own), read by this hart alone on its way back to user mode, so a thread that has used a unit and is
    /// alone on its hart returns without taking a lock. A claim is cleared when another hart saves or loads the thread's state.
    pub fs_claim: AtomicU64,
    pub vs_claim: AtomicU64,
    /// Where the claimed thread's saved registers are (the address of its box), so the trap paths that take no lock can save into it.
    pub fs_buf: AtomicUsize,
    pub vs_buf: AtomicUsize,
    /// This hart's bookkeeping of the FP and vector units (`kcore::fp::FpHart`, OLF2): written and read by this hart alone, interrupts off.
    pub fp_hart: crate::fp::HartCell,
    pub vec_hart: crate::fp::HartCell,
    /// Spin iterations in the current wait for a lock (the deadlock detector's counter).
    pub spins: AtomicU64,
    /// The lock class this hart last asked for (diagnostics for the deadlock detector).
    pub last_class: AtomicU32,
    /// This hart's magazines of free slab objects, one per size class (MM4): touched only by this hart with interrupts off.
    pub magazines: Magazines,
    /// The newest ASID generation this hart has flushed for (L18, `kcore::asid::HartGen`): it flushes everything before it installs an address
    /// space of a newer generation.
    pub asid_seen: AtomicU64,
    /// The thread and the address-space tag (generation and ASID, packed) whose `UserBinding` this hart last wrote (L19): the full path's return writes it
    /// only when either changes, so a syscall that returns to the same thread under the same tag reads the thread's own record, no lock.
    pub bound_tid: AtomicU64,
    pub bound_tag: AtomicU64,
    /// This hart's cache of free frames (L16): touched only by this hart with interrupts off.
    pub frame_cache: FrameCacheCell,
    /// This hart's magazines of free objects of the promised builds' slab pool (MLK4, OD315 (5), OD229): small, and apart from `magazines`, which an object of
    /// the pool never enters.
    pub promise_mags: Magazines<PROMISE_MAGAZINE_SIZE>,
    /// This hart's cache of the heap's runs of orders 0 to 4 (MLK4, OD315 (5)): touched only by this hart with interrupts off; the length (in frames) is mirrored for
    /// the leak oracle, which counts a cached run as the heap's and not in use.
    pub run_cache: RunCacheCell,
    /// This hart's cache of free kernel-stack slots (MLK4, OD315 (6)); the length is mirrored for `debug_stat` 220.
    pub slot_cache: SlotCacheCell,
    /// Another hart wants this hart's kernel-stack slots back (a hart that found none free and the window short, or the trim): set by it, cleared by this hart at its
    /// next safe point (`kstack::flush_cache`).
    pub slot_flush: core::sync::atomic::AtomicBool,
    /// This hart's generator (MLK4, OD315 (7)): keyed from the entropy pool and rekeyed after a bounded output (`rngcore::hart`).
    pub rng: RngCell,
}

/// One hart's cache of heap runs (`kcore::runcache`), its frames mirrored.
pub type RunCacheCell = klock::OwnerCell<kcore::runcache::RunCache>;
/// One hart's cache of free kernel-stack slots (`kcore::slotcache`), its length mirrored.
pub type SlotCacheCell = klock::OwnerCell<kcore::slotcache::SlotCache>;
/// One hart's generator (`rngcore::hart`), the bytes since its last rekey mirrored.
pub type RngCell = klock::OwnerCell<rngcore::hart::HartRng>;

/// One hart's frame cache (`kcore::fcache`, L16): touched by the owning hart alone with interrupts off, its length mirrored in an atomic so the leak
/// oracle and the frame ledger on another hart can count the frames it holds (`klock::OwnerCell`, host-tested under Miri, T255).
pub type FrameCacheCell = klock::OwnerCell<kcore::fcache::FrameCache>;

/// Free objects a hart keeps per size class (MM4): the common allocation and free take no shared lock.
pub const MAGAZINE_SIZE: usize = 32;
/// Objects of the promise pool's slab a hart keeps per class (MLK4): few, because the spare objects a promise counted on are cached on one hart and cannot serve
/// a promised build on another (`heap::promise_slack` adds the frames that costs, for every hart, to the promised part).
pub const PROMISE_MAGAZINE_SIZE: usize = 4;
/// Size classes of the slab (`kcore::slab::CLASSES`).
const MAGAZINE_CLASSES: usize = kcore::slab::CLASSES;

/// Objects a magazine of `class` holds at most, of at most `n` (the array's size): `n`, but only 4 (at most half of `n`) for the big classes (1024 and 2048 bytes),
/// whose objects take a quarter to a whole frame each, so an idle hart does not pin dozens of frames.
pub fn magazine_limit(class: usize, n: usize) -> usize {
    if class >= 6 {
        (n / 2).clamp(1, 4)
    } else {
        n
    }
}

/// One hart's magazines. The object addresses are touched by the owning hart alone, with interrupts off (so a timer interrupt cannot
/// re-enter); the counts are atomics so a leak check on another hart can read them.
pub struct Magazines<const N: usize = MAGAZINE_SIZE> {
    objects: core::cell::UnsafeCell<[[usize; N]; MAGAZINE_CLASSES]>,
    len: [AtomicU8; MAGAZINE_CLASSES],
}

// SAFETY: `objects` is accessed only through the `unsafe` methods below, whose contract is that the owning hart calls them with interrupts
// off; `len` is atomic.
unsafe impl<const N: usize> Sync for Magazines<N> {}

impl<const N: usize> Magazines<N> {
    #[allow(clippy::large_stack_frames)] // KT13: a const fn that builds a static at compile time; no run-time frame
    const fn new() -> Magazines<N> {
        Magazines {
            objects: core::cell::UnsafeCell::new([[0; N]; MAGAZINE_CLASSES]),
            len: [const { AtomicU8::new(0) }; MAGAZINE_CLASSES],
        }
    }

    /// Objects in the magazine of `class` (any hart may read it).
    pub fn len(&self, class: usize) -> usize {
        self.len
            .get(class)
            .map_or(0, |l| usize::from(l.load(Ordering::Relaxed)))
    }

    /// Take the most recently freed object of `class`.
    ///
    /// # Safety
    /// The calling hart must be the owner of this record, with interrupts off.
    pub unsafe fn pop(&self, class: usize) -> Option<usize> {
        let n = self.len(class).checked_sub(1)?;
        // SAFETY: the caller owns the magazines with interrupts off, so nothing else touches `objects`.
        let objects = unsafe { &mut *self.objects.get() };
        let p = *objects.get(class)?.get(n)?;
        self.len.get(class)?.store(n as u8, Ordering::Relaxed);
        Some(p)
    }

    /// Put a freed object in the magazine of `class`; `false` if it is full.
    ///
    /// # Safety
    /// As for [`Magazines::pop`].
    pub unsafe fn push(&self, class: usize, object: usize) -> bool {
        let n = self.len(class);
        if n >= magazine_limit(class, N) {
            return false;
        }
        // SAFETY: as in `pop`.
        let objects = unsafe { &mut *self.objects.get() };
        let Some(slot) = objects.get_mut(class).and_then(|m| m.get_mut(n)) else {
            return false;
        };
        *slot = object;
        if let Some(l) = self.len.get(class) {
            l.store((n + 1) as u8, Ordering::Relaxed);
        }
        true
    }
}

impl PerHart {
    #[allow(clippy::large_stack_frames)] // KT13: a const fn that builds a static at compile time; no run-time frame
    const fn new() -> PerHart {
        PerHart {
            kstack_top: AtomicU64::new(0),
            scratch_sp: AtomicU64::new(0),
            emergency_top: AtomicU64::new(0),
            resume_pc: AtomicU64::new(0),
            resume_at: AtomicU64::new(0),
            resume_cause: AtomicU64::new(0),
            resume_a7: AtomicU64::new(0),
            resume_in: AtomicU64::new(0),
            switch_at: AtomicU64::new(0),
            switch_from: AtomicU64::new(0),
            halt_in: AtomicU64::new(0),
            halt_out: AtomicU64::new(0),
            index: AtomicUsize::new(0),
            hart_id: AtomicUsize::new(0),
            online: AtomicBool::new(false),
            hart_state: AtomicU8::new(HART_OFFLINE),
            timer_ticks: AtomicU64::new(0),
            quiet_shared_sleeps: AtomicU64::new(0),
            quiet_shared_wakes: AtomicU64::new(0),
            futex_walk_max: AtomicU32::new(0),
            timer_fired: AtomicU64::new(0),
            ipis: AtomicU64::new(0),
            in_user: AtomicBool::new(false),
            in_sched: AtomicBool::new(false),
            resched_ipis: AtomicU64::new(0),
            pending: AtomicU32::new(0),
            deadline: AtomicU64::new(0),
            tp_seen: AtomicUsize::new(0),
            held: HeldCell(core::cell::UnsafeCell::new(klock::Held::new())),
            order_probing: core::sync::atomic::AtomicBool::new(false),
            order_probe_hits: AtomicU32::new(0),
            claimed: kcore::msiid::IdSet::new(),
            active_aspace: AtomicU64::new(0),
            cur_pid: AtomicU64::new(0),
            cur_lib_start: AtomicU64::new(0),
            cur_lib_end: AtomicU64::new(0),
            cur_as: core::sync::atomic::AtomicPtr::new(core::ptr::null_mut()),
            cur_ht: core::sync::atomic::AtomicPtr::new(core::ptr::null_mut()),
            quiet_moved: AtomicBool::new(false),
            hot_ans: AnswerCell::new(),
            hot_bufs: BufsCell::new(),
            irq_ans: AnswerCell::new(),
            cold_sec: BoxCell::new(),
            obj_hold_max: AtomicU64::new(0),
            obj_hold_at: AtomicU64::new(0),
            obj_hold_depth: AtomicU32::new(0),
            mem_takes: [const { AtomicU64::new(0) }; 3],
            lock_stats: klock::stats::HartStats::new(),
            path: AtomicU16::new(crate::census::path::BOOT),
            kicks: kcore::deferred::KickWord::new(),
            refilling: AtomicU8::new(0),
            census: klock::census::Slot::new(),
            mem_open: AtomicUsize::new(0),
            mem_fault: AtomicBool::new(false),
            promise_build: AtomicU32::new(0),
            nofail_depth: AtomicU32::new(0),
            promise_draw: AtomicBool::new(false),
            commit_stock: AtomicU64::new(0),
            commit_merging: AtomicU64::new(0),
            ledger_stock: kcore::ledger::Stock::new(),
            ledger_open: AtomicU32::new(0),
            acct_path: AtomicU32::new(0),
            transient_depth: AtomicU32::new(0),
            running: AtomicU64::new(0),
            running_rec: AtomicUsize::new(0),
            run_fp_bufs: [AtomicUsize::new(0), AtomicUsize::new(0)],
            prev: AtomicU64::new(0),
            need_resched: AtomicBool::new(false),
            no_switch: AtomicBool::new(false),
            stopping: AtomicBool::new(false),
            syscall_window: AtomicBool::new(false),
            call_windows: AtomicU64::new(0),
            last_call_windows: AtomicU64::new(0),
            owed: OwedCell::new(),
            uids: UidCell::new(),
            wake_sync: AtomicBool::new(false),
            #[cfg(debug_assertions)]
            chain_owed: core::sync::atomic::AtomicUsize::new(0),
            slices_paid: AtomicU64::new(0),
            slices_off_path: AtomicU64::new(0),
            attention_seen: AtomicU64::new(0),
            attention_kicks: AtomicU64::new(0),
            attention_full: AtomicU64::new(0),
            idle_wfi: AtomicU64::new(0),
            idle_suspend: AtomicU64::new(0),
            idle_ns: AtomicU64::new(0),
            fs_claim: AtomicU64::new(0),
            vs_claim: AtomicU64::new(0),
            fs_buf: AtomicUsize::new(0),
            vs_buf: AtomicUsize::new(0),
            fp_hart: crate::fp::HartCell::new(),
            vec_hart: crate::fp::HartCell::new(),
            spins: AtomicU64::new(0),
            last_class: AtomicU32::new(0),
            magazines: Magazines::new(),
            asid_seen: AtomicU64::new(0),
            bound_tid: AtomicU64::new(u64::MAX),
            bound_tag: AtomicU64::new(0),
            frame_cache: klock::OwnerCell::new(kcore::fcache::FrameCache::new(), 0),
            promise_mags: Magazines::new(),
            run_cache: klock::OwnerCell::new(kcore::runcache::RunCache::new(), 0),
            slot_cache: klock::OwnerCell::new(kcore::slotcache::SlotCache::new(), 0),
            slot_flush: core::sync::atomic::AtomicBool::new(false),
            rng: klock::OwnerCell::new(rngcore::hart::HartRng::new(), 0),
        }
    }
}

static HARTS: Table<PerHart> = Table::new(PerHart::new(), PerHart::new);

/// One emergency stack per hart (8 KiB: enough to print the overflow report and stop). The boot hart's is in the image; the others' are made by `size_for`.
pub const EMERGENCY_BYTES: usize = 8192;
#[repr(align(16))]
struct Emergency(#[allow(dead_code)] [u8; EMERGENCY_BYTES]);
// (`static mut`, so it lives in writable memory: an immutable all-zero static would be placed in `.rodata`)
static mut EMERGENCY_BOOT: Emergency = Emergency([0; EMERGENCY_BYTES]);

/// Size every per-hart table for `harts` harts (OD279): the machine's count from the device tree, at most `MAX_HARTS` (`kcore::harts::checked_count` refused more). Once,
/// on the boot hart, on the heap (`heap::init_frames` is done), before any other hart is started: it makes each other hart's record and its emergency stack.
pub fn size_for(harts: usize) {
    kcore::harts::set_boot_harts(harts);
    HARTS.init(harts);
    for h in 1..HARTS.len() {
        let layout = core::alloc::Layout::from_size_align(EMERGENCY_BYTES, 16);
        // (a layout of two constants that are valid)
        let Ok(layout) = layout else { continue };
        // SAFETY: the layout has a non-zero size; the stack is zeroed memory nothing else points at, and lives for ever.
        let base = unsafe { alloc::alloc::alloc_zeroed(layout) };
        assert!(!base.is_null(), "the emergency stack of hart {h}");
        hart(h)
            .emergency_top
            .store(base as u64 + EMERGENCY_BYTES as u64, Ordering::Relaxed);
    }
}

/// How many harts the tables are sized for (the device tree's count; 1 before `size_for`).
pub fn count() -> usize {
    HARTS.len()
}

/// The record of hart `index`.
pub fn hart(index: usize) -> &'static PerHart {
    HARTS.get(index)
}

/// The calling hart's record, through `tp`.
pub fn this() -> &'static PerHart {
    // `tp` holds `&PerHart` in kernel code (`bind`).
    let p = crate::arch::thread_pointer();
    debug_assert!(
        HARTS.owns(p as *const PerHart),
        "tp does not point at a PerHart"
    );
    // SAFETY: `tp` was set by `bind` to one of the `HARTS` entries, which live for ever.
    unsafe { &*(p as *const PerHart) }
}

/// Make the calling hart's `tp` point at its record and fill the record in. Called first thing on
/// every hart, before it can take a trap.
pub fn bind(index: usize, hart_id: usize) {
    let h = HARTS.get(index);
    h.index.store(index, Ordering::Relaxed);
    h.hart_id.store(hart_id, Ordering::Relaxed);
    if index == 0 {
        h.emergency_top.store(
            // (only the address of the boot hart's own emergency stack is taken; nothing is read or written)
            core::ptr::addr_of_mut!(EMERGENCY_BOOT) as u64 + EMERGENCY_BYTES as u64,
            Ordering::Relaxed,
        );
    } // (the others' were made by `size_for`)
      // SAFETY: `h` is this hart's own record, which lives for ever.
    unsafe { crate::arch::set_thread_pointer(h as *const PerHart as usize) };
}

/// A stretch in which no switch point may come begins on this hart (OMM4: a reclaim drop's, `calls::reclaim_drop`). Interrupts must be off.
pub fn no_switch_enter() {
    let was = this().no_switch.swap(true, Ordering::Relaxed);
    debug_assert!(!was, "a stretch with no switch point inside another");
}

/// The stretch ends (interrupts still off).
pub fn no_switch_leave() {
    this().no_switch.store(false, Ordering::Relaxed);
}

/// A switch point is about to be passed on this hart: it must not be inside a stretch with no switch point (debug builds; interrupts off).
#[inline(always)]
pub fn check_switch_allowed(what: &str) {
    debug_assert!(
        !this().no_switch.load(Ordering::Relaxed),
        "a switch point inside a reclaim drop's stretch: {what}"
    );
}

/// The debug kernel's count of the wakes a hart owes ([`kcore::obsrec::ChainWatch`]): a claim and a drain are both made on the hart that owes the wake,
/// with interrupts off.
pub struct ChainOwed;

/// Installed in the object registry at boot.
pub static CHAIN_OWED: ChainOwed = ChainOwed;

impl kcore::obsrec::ChainWatch for ChainOwed {
    fn claimed(&self) {
        #[cfg(debug_assertions)]
        this().chain_owed.fetch_add(1, Ordering::Relaxed);
    }
    fn drained(&self) {
        #[cfg(debug_assertions)]
        this().chain_owed.fetch_sub(1, Ordering::Relaxed);
    }
}

/// This hart's count of owed wakes, by one load through `tp`: the check is at every end of an `irq::off`, so it costs a load and a branch and no more
/// (`this()` and an atomic are calls in a debug kernel). Read with interrupts on, it may be another hart's: a caller then looks at `sstatus` next.
#[cfg(debug_assertions)]
#[inline(always)]
pub fn owed_wakes_here() -> usize {
    // SAFETY: `tp` holds `&PerHart` in kernel code (`bind`, as `this()` reads it), so `tp + offset` is that record's counter, an aligned word that
    // lives for ever.
    unsafe { crate::arch::word_at_thread_pointer(core::mem::offset_of!(PerHart, chain_owed)) }
}

/// A debug kernel stops here when this hart owes a wake: `what` is a preemption point, a switch or interrupts turned on. Interrupts off.
#[inline(always)]
#[track_caller]
pub fn check_no_owed_wakes(what: &str) {
    #[cfg(debug_assertions)]
    if owed_wakes_here() != 0 {
        owed_wakes_at(what);
    }
    let _ = what;
}

#[cfg(debug_assertions)]
#[inline(never)]
#[track_caller]
fn owed_wakes_at(what: &str) {
    // (read and cleared before the panic, whose own path turns interrupts on and switches)
    let owed = this().chain_owed.swap(0, Ordering::Relaxed);
    assert!(owed == 0, "{owed} wakes are on an answer's chain at {what}");
}
