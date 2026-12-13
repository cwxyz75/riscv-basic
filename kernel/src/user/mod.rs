//! User mode (S3b): processes, the program loader, the syscall dispatcher and the
//! handling of traps from U-mode. The logic that can be pure (ELF validation, user memory
//! copies, handle tables, channels) lives in `kcore` and is tested on the host; this file
//! wires it to the machine.
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::panic,
    clippy::unreachable
)] // KT3 (KERNEL-V1-SPEC 7.4): no panic a program can cause; remaining sites carry `#[allow] // INVARIANT:` (scripts/kernel_allows.py)

use crate::console::Console;
use crate::{irq, kmem, thread};
use abi::limits::{MAX_MSG_BYTES, MAX_MSG_HANDLES};
use abi::rights::Rights;
use abi::status::Status;
use abi::syscall as nr;
use abi::user::{MAX_DEBUG_WRITE, STACK_PAGES, STACK_TOP};
use abi::Handle;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Write;
use core::ptr::addr_of_mut;
use core::sync::atomic::{AtomicU64, Ordering};
use kcore::aspace::{Access, AddressSpace};
use kcore::elf;
use kcore::futex::Key;
use kcore::handle::MAX_SLOTS as MAX_HANDLES;
use kcore::ipc::{self, ReadError};
use kcore::job::{JobId, Resource};
use kcore::pagetable::{PageTable, Perms};
use kcore::sched::Tid;
use kcore::usercopy::copy_from_user_in;
use kcore::vmofam::MemAccess;
use ksys::{charge_thread, credit_thread};
use ksys::{ProcState, Process, UserState};

/// The embedded user programs (see build.rs); empty if they were not built.
pub static SUITE_ELF: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/suite.elf"));
pub static CRASH_ELF: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/crash.elf"));
/// The interactive supervisor (`init`, S4a): the first program of the interactive boot.
#[cfg_attr(not(feature = "interactive"), allow(dead_code))]
pub static INIT_ELF: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/init.elf"));
/// The boot image (S4-SPEC section 3): every user program and the fixture files, as one
/// archive that becomes a read-only VMO for `init`.
pub static BOOT_IMAGE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/bootimg.bin"));
/// The conformance program of the system library (AB9): started by the boot-time suite, not part of the boot image.
pub static ABI_CONFORMANCE_ELF: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/abi_conformance.elf"));
/// The guest syscall fuzzer (KT8): started by the boot-time suite in a limited job, not part of the boot image.
pub static KFUZZ_ELF: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/kfuzz.elf"));
pub static HELLO_ELF: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/hello.elf"));

/// Run `f` with the quota to charge new objects to: `payer` (the creating call's, admitted by its job's policy, or an unpoliced payer of the root for the
/// kernel's own objects), over the ledger reached lazily: its gate around each charge or credit alone (OSP4 part 2: `f` takes objects, which come first).
#[track_caller]
fn with_quota<R>(payer: kcore::job::Payer, f: impl FnOnce(&mut ipc::Quota<'_>) -> R) -> R {
    // (the ledger lazily, OSP4 part 2: `f` takes objects, and OBJ comes before the ledger's gate, so the gate is entered for each charge or credit alone)
    let mut jobs = kmem::lazy_jobs();
    f(&mut ipc::Quota::new(&mut jobs, payer))
}

static mut USER: Option<UserState> = None;

/// The kernel's store of object slots (OSP4): each slot in a cell of its own behind its own lock (`klock::objcells`), seen by the order checker
/// (`crate::bkl::Machine`): a slot is taken before `AS`, the memory locks, `JOB` and `IOMMU`, never under them (OSP4 part 2).
pub(crate) type ObjCells = klock::objcells::SpinCells<kcore::ipc::KObj, crate::bkl::Machine>;

// (who pays for a chunk of cells, KERNEL-V1-SPEC 4.7 and the amendment of 2026-11-30 (3): a cell that holds an object is the object's body, charged to its
// job with it at its size class, `OBJECT_BYTES`, so the charge covers the whole cell; a free cell is the heap's room, the kernel's own charge, `Own::Heap`)
const _: () = assert!(ObjCells::cell_bytes() as u64 <= kcore::ipc::OBJECT_BYTES);

/// The registry's shared part (OSP4 phase 2: the meter, the sweep's barrier, the observer records), kept for good once `fresh_state` sized it.
static OBJ_SHARED: core::sync::atomic::AtomicPtr<kcore::object::Shared<kcore::ipc::KObj>> =
    core::sync::atomic::AtomicPtr::new(core::ptr::null_mut());

/// The registry's shared part, once the user state is made: what a call that does not take `OBJ0` reaches (the slot cells, the meter, `Shared::shade`,
/// the observer records: the hot calls, `hot.rs`).
pub(crate) fn obj_shared() -> Option<&'static kcore::object::Shared<kcore::ipc::KObj>> {
    let p = OBJ_SHARED.load(core::sync::atomic::Ordering::Acquire);
    // SAFETY: the pointer is null or points into an `Arc` of which `fresh_state` leaked one share, so the shared part is never freed.
    unsafe { p.as_ref() }
}

/// The registry itself (ORG4), kept for good once `fresh_state` made it: what every call over objects holds, shared (`&Registry`: its methods are `&self`, the
/// per-call state is the call's own section). The user state keeps its own share of the same registry.
static REGISTRY: core::sync::atomic::AtomicPtr<kcore::object::Registry<kcore::ipc::KObj>> =
    core::sync::atomic::AtomicPtr::new(core::ptr::null_mut());

/// The registry, once the user state is made.
pub(crate) fn registry() -> Option<&'static kcore::object::Registry<kcore::ipc::KObj>> {
    let p = REGISTRY.load(core::sync::atomic::Ordering::Acquire);
    // SAFETY: the pointer is null or points into an `Arc` of which `fresh_state` leaked one share, so the registry is never freed.
    unsafe { p.as_ref() }
}

/// The kernel's own handle table (ORG4, U1): an `HtCell` of the last instance (`u32::MAX`) of class `HT`, inside the user state, which is never moved or freed once `fresh_state`
/// made it. What the kernel's ends (`kobjects.rs`, E1 to E15) and the collector's roots read, each under the cell's own lock.
static KTABLE: core::sync::atomic::AtomicPtr<klock::htcell::HtCell> =
    core::sync::atomic::AtomicPtr::new(core::ptr::null_mut());

/// The kernel's own handle table, once the user state is made.
#[allow(clippy::expect_used)] // INVARIANT: set by `fresh_state` before any caller runs (the user state is made at boot)
pub(crate) fn ktable() -> &'static klock::htcell::HtCell {
    let p = KTABLE.load(core::sync::atomic::Ordering::Acquire);
    // SAFETY: stored once by `fresh_state` from `Arc::into_raw` of a share that is never given back, so the cell is live for good and is never reached through the user state; callers come after boot.
    unsafe { p.as_ref() }.expect("the kernel's handle table is made at boot")
}

/// The root job's one object (JBO1), published once by `fresh_state` for the collector's root step, which reads it with no lock (`user::root_job()`): the address
/// of a leaked copy of `UserState::root_job`, null until it is made.
static ROOT_JOB: core::sync::atomic::AtomicPtr<kcore::object::ObjId> =
    core::sync::atomic::AtomicPtr::new(core::ptr::null_mut());

/// The root job's object, once made at boot.
pub(crate) fn root_job() -> Option<kcore::object::ObjId> {
    let p = ROOT_JOB.load(core::sync::atomic::Ordering::Acquire);
    // SAFETY: null or the address of a leaked box `fresh_state` stored once with `Release` and never changes or frees.
    unsafe { p.as_ref() }.copied()
}

/// The owner of each interrupt source (OSP5 item 4), kept for good once `fresh_state` sized it: what the external-interrupt path reads with no lock
/// (`irq_fired`).
static IRQ_OWNERS: core::sync::atomic::AtomicPtr<kcore::irqown::IrqOwners> =
    core::sync::atomic::AtomicPtr::new(core::ptr::null_mut());

/// The owners of the interrupt sources, once the user state is made.
pub(crate) fn irq_owners() -> Option<&'static kcore::irqown::IrqOwners> {
    let p = IRQ_OWNERS.load(core::sync::atomic::Ordering::Acquire);
    // SAFETY: the pointer is null or points into an `Arc` of which `fresh_state` leaked one share, so the table is never freed (nor replaced: the user
    // state's share is the same table for good).
    unsafe { p.as_ref() }
}

/// The room of each hart's interrupt answer (`PerHart::irq_ans`): the wakes one external interrupt's fires collect before they are made. A device's
/// interrupt object is waited on by its driver's thread or bound to one port, so a fire wakes one or two threads; past this room a wake flags its record
/// owed and is made all the same (`Shared::take_owed`), so the bound costs only speed.
const IRQ_WAKES: usize = 32;
/// The ports one external interrupt's fires may name (a hint).
const IRQ_PORTS: usize = 8;

/// The process table's shared index (OSP5 item 3), kept for good once `fresh_state` made the table: what a path that holds no `UserState` reads a process's
/// header through ([`proc_head`]).
static PROCS_SHARED: core::sync::atomic::AtomicPtr<ksys::ProcShared> =
    core::sync::atomic::AtomicPtr::new(core::ptr::null_mut());

/// The process table's shared index, once the user state is made: what the collector's roots walk reads processes' tables through, under the epoch (ORG3).
pub(crate) fn proc_index() -> Option<&'static ksys::ProcShared> {
    let p = PROCS_SHARED.load(core::sync::atomic::Ordering::Acquire);
    // SAFETY: the pointer is null or points into an `Arc` of which `fresh_state` leaked one share, so the index is never freed.
    unsafe { p.as_ref() }
}

/// The part of the user state every hart reaches with no global lock (OLF1, `ksys::Shared`): the process table, the handle cells, the counters and the
/// words. Kept for good once `fresh_state` has written it; what a process or thread call with no `OBJ0` runs over.
static SHARED: core::sync::atomic::AtomicPtr<ksys::Shared> =
    core::sync::atomic::AtomicPtr::new(core::ptr::null_mut());

/// The shared part, once the user state is made.
#[allow(clippy::expect_used)] // INVARIANT: set by `fresh_state` before any caller runs (the user state is made at boot)
pub(crate) fn shared() -> &'static ksys::Shared {
    let p = SHARED.load(core::sync::atomic::Ordering::Acquire);
    // SAFETY: stored once by `fresh_state` from `Arc::into_raw` of a share that is never given back, so it is live for good; everything in it is written
    // before that store or is reached through locks and atomics of its own.
    unsafe { p.as_ref() }.expect("the user state is made at boot")
}

// (what a hart reaches through `shared()` it reaches beside every other hart)
const _: fn() = || {
    fn every_hart_reaches<T: Sync + Send>() {}
    every_hart_reaches::<ksys::Shared>();
};

/// Run `f` over process `pid`'s record, found with **no lock** in an epoch read section with interrupts off (`ksys::ProcTable::get`'s rule): `f` takes no
/// sleeping lock and returns nothing that borrows the record. `None`: no such process.
pub(crate) fn with_process<R>(pid: u64, f: impl FnOnce(&ksys::Process) -> R) -> Option<R> {
    let was = irq::save_and_disable();
    let r = {
        let _pin = klock::kdomain::pin();
        shared().procs.get(&pid).map(f)
    };
    irq::restore(was);
    r
}

/// The header of process `pid` (its id, its job, its address-space and handle-table cells), found with **no lock**, inside the epoch read section `s`
/// (`klock::kdomain::pin`); `None` when no such process is in the table, or before the table exists. The header lives as long as the section; what its
/// cells' addresses point at is alive only as `ProcHead::aspace` says.
pub(crate) fn proc_head(pid: u64, s: &klock::kdomain::Section) -> Option<&klock::ptab::ProcHead> {
    let p = PROCS_SHARED.load(core::sync::atomic::Ordering::Acquire);
    // SAFETY: the pointer is null or points into an `Arc` of which `fresh_state` leaked one share, so the index is never freed.
    let shared = unsafe { p.as_ref() }?;
    shared.head(pid, s).map(|r| &**r)
}

/// A share of process `pid`'s address-space cell, found with **no lock** (OSP5 item 3, INVARIANTS PT2): the header read in an epoch read section (with
/// interrupts off for its length: a pin needs them off) and the share taken inside it. `None`: no such process in the table. The share is a walker's:
/// the process's teardown, after it took the header out, waits for a grace period and for every such share to go before it vacates the cell
/// (`lifecycle::teardown_memory`, `klock::ptab::wait_walkers`), so the cell is the process's for as long as the share is held. Hold it for a section
/// (a visit, a call's `AS` locks), never across a sleep. Allocates nothing.
pub(crate) fn proc_space(pid: u64) -> Option<alloc::sync::Arc<klock::aslock::AsCell>> {
    let was = irq::save_and_disable();
    let cell = {
        let pin = klock::kdomain::pin();
        // SAFETY: the header was found by this section, which is still open, and the share is taken in it; the teardown waits for this section and
        // then for the share before it vacates the cell (`ProcHead::aspace_arc`'s contract, PT2).
        proc_head(pid, &pin).map(|h| unsafe { h.aspace_arc() })
    };
    irq::restore(was);
    cell
}

/// Is process `pid` in the table? Asked with **no lock** (the index, in an epoch read section).
pub(crate) fn proc_present(pid: u64) -> bool {
    let was = irq::save_and_disable();
    let there = {
        let pin = klock::kdomain::pin();
        proc_head(pid, &pin).is_some()
    };
    irq::restore(was);
    there
}

/// The process table's index as a walk's visit asks it (`ksys::Owners`, PT2): with no lock.
pub(crate) struct Index;

impl ksys::Owners for Index {
    fn present(&self, pid: u64) -> bool {
        proc_present(pid)
    }
}

/// The other processes as a memory call reads them with no `OBJ0` (OMM3, PT2): each answer an epoch read of the process's header (its job is immutable), or a
/// walker's share of its cell.
impl ksys::Procs for Index {
    fn job_of(&self, pid: u64) -> Option<JobId> {
        // (a pin with interrupts off for its length; a pin is no lock and is in no order: the stranger look asks this inside a family's lock, P5)
        let was = irq::save_and_disable();
        let job = {
            let pin = klock::kdomain::pin();
            proc_head(pid, &pin).map(|h| h.job())
        };
        irq::restore(was);
        job
    }

    fn space_of(&self, pid: u64) -> Option<alloc::sync::Arc<klock::aslock::AsCell>> {
        proc_space(pid)
    }
}

/// The process of the calling thread, with **no lock** (OSP5 item 3): the hart's publication when it answers (`current_pid`), else the thread's own
/// record (`thread::user_binding`, written by its returns to user mode: the thread's own record through the hart), else its user part, which every
/// user thread has from its spawn (OLF2: a thread on its first run that faults and then sleeps for its pager has neither of the other two, and its
/// exception's delivery asks here). `None`: a kernel thread. Like `current_pid`, it still names the process after the thread left the thread table
/// (its exit, its process's teardown): a caller that needs the process looks it up and finds it gone (process ids are never reused).
pub(crate) fn own_pid() -> Option<u64> {
    current_pid()
        .or_else(|| thread::user_binding().map(|b| b.pid))
        .or_else(|| thread::own_part().map(|p| p.pid()))
}

/// The process of the thread running on this hart, with **no lock** (OSP5 item 3, `pid_of` for the running thread): the hart's published `cur_pid`. The
/// hart publishes it at every return to user mode, for the thread it returns with (`trap::publish_running`), and clears it at every switch
/// (`thread::reschedule`'s `kcore::attention::leave`), so a value that is not 0 is the running thread's own: the thread has not been switched since it
/// was published (a trap from user mode, a fault, a call before it slept). `None` (0): the thread was switched since, or is a kernel thread; the caller
/// asks the thread's own record (`own_pid`). Read with interrupts off (the thread cannot move between the read and the use).
pub(crate) fn current_pid() -> Option<u64> {
    let was = crate::irq::save_and_disable();
    let pid = crate::percpu::this()
        .cur_pid
        .load(core::sync::atomic::Ordering::Relaxed);
    crate::irq::restore(was);
    (pid != 0).then_some(pid)
}

/// Set once the user state exists (`state()` made it): the commit-on-drop of `bkl::section` looks at it before touching the state (L20).
pub(crate) static USER_READY: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

/// Run `f` on the user state with the object lock held (L20): the only way in. The lock is the outermost-aware critical section of `bkl::section` (reentrant:
/// a helper may take it again), and ending the outermost one commits what `f` touched to the waiters (W1'). The reference does not outlive the closure.
#[track_caller]
pub(crate) fn with_state<R>(f: impl FnOnce(&mut UserState) -> R) -> R {
    // (T239, debug builds: the object lock makes this one flag, and a closure that opens `with_state` again would alias the `&mut`)
    #[cfg(debug_assertions)]
    let _one = StateOpen::enter();
    let s = state();
    install_dying(s);
    let r = in_read_section(s, f);
    remove_dying(s);
    epoch_safe_point();
    r
}

/// The closure of an object-lock section, inside an epoch read section (OLF3): a process leaves the table with no object lock (its teardown), so a
/// section that reads a process's header or body is one of the readers the reclaim waits for. Its closure reaches no switch point (which the pin
/// would refuse): it holds the state for itself.
#[inline]
fn in_read_section<R>(s: &mut UserState, f: impl FnOnce(&mut UserState) -> R) -> R {
    let _pin = klock::kdomain::pin();
    f(s)
}

/// The section opens: the running thread's own list of destructions (`kcore::dying`, ORG1) goes into the registry for the section, so the references the
/// section releases are the thread's to pay and no other call's (`Registry::install_dying`).
#[inline]
fn install_dying(s: &mut UserState) {
    let prev = s.objs().install_dying(thread::dying_get());
    debug_assert!(
        prev.is_empty(),
        "a section opened with a list of destructions installed: another call's was left in the registry"
    );
}

/// The section ends: the list goes back to the thread (the registry holds the empty one between sections).
#[inline]
fn remove_dying(s: &mut UserState) {
    thread::dying_put(s.objs().install_dying(kcore::dying::Dying::new()));
}

/// A safe point of the epoch domain (OSP3, OD319; OSP5): this hart holds the object lock and is inside no read section (a section is one lookup, and
/// ends in it). The slots and the blocks that are two epochs old are given back: a slot to this hart's cache of free slots (`kdomain`'s slot sink,
/// [`slot_sink`]), so one slot is not handed out again while a reader that began before it was freed could still hold it. A destroyed object's slot
/// was retired by its destruction (`SlotCells::retire_free`). Two loads when nothing waits.
#[inline]
fn epoch_safe_point() {
    if !klock::kdomain::pending() {
        return;
    }
    epoch_work();
}

#[cold]
#[inline(never)]
fn epoch_work() {
    klock::kdomain::reclaim_slots();
}

/// `kdomain`'s slot sink (OSP5): a slot the epoch reclaimed goes to the calling hart's cache of the kernel's one store of object slots.
fn slot_sink(i: u32) {
    if let Some(sh) = obj_shared() {
        sh.cells().give_free(i);
    }
}

/// Debug builds: a `with_state` closure is open (the flag is the object lock's, so one for the machine).
#[cfg(debug_assertions)]
static STATE_OPEN: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
/// The line of the open section and its hart (T309: a second open names both, so that the trace can tell a nested open on one hart from a lock let go
/// with a section open). The hart is kept as its record's address (`tp`, one register read on every open) and turned into a number only for the report.
#[cfg(debug_assertions)]
static STATE_SITE: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
#[cfg(debug_assertions)]
static STATE_HART: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

#[cfg(debug_assertions)]
struct StateOpen;

#[cfg(debug_assertions)]
impl StateOpen {
    #[track_caller]
    #[inline]
    fn enter() -> StateOpen {
        // (T239 for the domains of OSP4 part 3: an epoch read section is a hot call's, over the shared part and a handle table under its own lock;
        // `&mut UserState` opened inside one would be the registry's whole state reached around the domain the section reads, and its safe point
        // (`epoch_safe_point`) would reclaim under a reader's own pin)
        if klock::kdomain::pinned() {
            Self::in_pin(core::panic::Location::caller());
        }
        if STATE_OPEN.swap(true, Ordering::Relaxed) {
            Self::nested(core::panic::Location::caller());
        }
        STATE_SITE.store(core::panic::Location::caller().line(), Ordering::Relaxed);
        STATE_HART.store(crate::arch::thread_pointer(), Ordering::Relaxed);
        StateOpen
    }

    /// The report of an open inside an epoch read section (T239, OSP4 part 3).
    #[cold]
    #[inline(never)]
    #[allow(clippy::panic)]
    // INVARIANT: only a kernel bug reaches it: the hot calls (`hot.rs`) take `with_state` only after their sections end, and the check exists only in debug builds
    fn in_pin(at: &'static core::panic::Location<'static>) -> ! {
        panic!("with_state opened at {at} inside an epoch read section (T239, OSP4 part 3)");
    }

    /// The report of a second open (a frame of its own, off the path of every open).
    #[cold]
    #[inline(never)]
    #[allow(clippy::panic)]
    // INVARIANT: only a kernel bug reaches it: `with_state` is called by kernel paths alone, none of which calls it again inside its closure whatever a program passes, and the check exists only in debug builds
    fn nested(at: &'static core::panic::Location<'static>) -> ! {
        let outer_line = STATE_SITE.load(Ordering::Relaxed);
        let outer = STATE_HART.load(Ordering::Relaxed);
        // (the outer open's hart: the record whose address it kept, when it is one; `tp` points at a `PerHart` in kernel code, `percpu::bind`)
        let outer_hart = crate::percpu::index_of(outer);
        panic!(
            "with_state opened at {at} on hart {} inside the one opened at line {outer_line} of the same file or another on hart {outer_hart:?}: two live `&mut UserState` (T239, T309)",
            crate::percpu::this().index.load(Ordering::Relaxed)
        );
    }
}

#[cfg(debug_assertions)]
impl Drop for StateOpen {
    fn drop(&mut self) {
        STATE_OPEN.store(false, Ordering::Relaxed);
    }
}

/// `with_state` for a helper that is reached both with the object lock held and without it (see `bkl::ensure`).
#[track_caller]
pub(crate) fn any_state<R>(f: impl FnOnce(&mut UserState) -> R) -> R {
    if crate::bkl::holds() {
        with_state(f)
    } else {
        locked_state(f)
    }
}

/// `with_state` for the code that does not hold the object lock yet (a kernel thread, a boot-time check): it takes the lock for the closure.
#[track_caller]
pub(crate) fn locked_state<R>(f: impl FnOnce(&mut UserState) -> R) -> R {
    crate::bkl::section(|| {
        // (KT14: the debug guard of `with_state` covers this entry too, so a closure of either kind that opens the other is caught)
        #[cfg(debug_assertions)]
        let _one = StateOpen::enter();
        let s = state();
        install_dying(s);
        let r = in_read_section(s, f);
        remove_dying(s);
        epoch_safe_point();
        r
    })
}

#[track_caller]
fn state() -> &'static mut UserState {
    debug_assert!(
        !irq::enabled() && crate::bkl::held(),
        "user state touched without the big kernel lock"
    );
    let slot = addr_of_mut!(USER);
    // SAFETY: the object lock is held (checked above in the debug and the release-checked builds: `debug_assert!` is on in both, KT12, T285), so no other hart has the state; every caller drops the reference before any context switch, and
    // `with_state` and `locked_state` never nest (a debug guard panics on a second open of either while one is live: T239, KT14), so no two live `&mut` alias.
    // The two uses of the slot are one after the other: the first reference has ended when the second is made.
    unsafe {
        if let Some(s) = (*slot).as_mut() {
            return s;
        }
        fresh_state(&mut *slot)
    }
}

/// Make the user state now (boot, from `kmain`, before the first user thread: its first touch would make it, and it is made where nothing else
/// is on the stack).
pub fn init_state() {
    locked_state(|_| {});
}

/// The user state as the machine makes it, made in its slot: the backstops derived from the RAM it has, the address-space pool, the ASID field, the counters
/// `ff=` moves. Built once, by the first touch of the state, which is `init_state` in `kmain` (or a boot self-test before it).
#[allow(clippy::large_stack_frames)]
// KT13: boot or test only, on a stack nothing else is under (the state is built on the boot stack, once)
#[allow(clippy::panic)]
// INVARIANT: no memory for the observer records at boot is a failure to start, before any program runs
#[cold]
#[inline(never)]
fn fresh_state(slot: &'static mut Option<UserState>) -> &'static mut UserState {
    // (KSC3, OD298: the futex buckets, sized by the harts started, before any thread can wait)
    waits::init_futex_buckets(crate::smp::started());
    // (OSP4) the registry's slots in the kernel's store (the registry's shared part holds them; its share kept for good below, `obj_shared`, keeps
    // them for good)
    // (OSP5: a cache of free slots for each hart the kernel was sized for)
    let cells = alloc::sync::Arc::new(ObjCells::with_harts(crate::percpu::count()));
    // (TTB3: the user threads' parts are in their records in the thread table)
    let mut s = UserState::with_cells(cells, crate::aia::slots(), &thread::KERNEL_PARTS);
    // (OSP5 item 3: the process table sharded for the harts there are, `ksys::PROC_SHARDS_PER_HART` each, before any process is in it; one share of its
    // index kept for good, `proc_head`)
    s.boot_mut().procs = ksys::ProcTable::for_harts(crate::percpu::count());
    PROCS_SHARED.store(
        alloc::sync::Arc::into_raw(alloc::sync::Arc::clone(s.procs.shared())).cast_mut(),
        core::sync::atomic::Ordering::Release,
    );
    // the backstops (PL8): derived from the RAM the machine has, the kernel-stack window's slots bounding the threads
    let b = kcore::limits::Backstops::for_ram(
        kmem::stats().memory_frames.saturating_mul(4096),
        crate::kstack::max_slots() as usize,
    );
    s.boot_mut().backstops = b;
    // (OLF1: the backstops' stocks, one per hart)
    s.boot_mut().process_count =
        kcore::backstop::Backstop::new(ksys::PROCESS_BATCH, crate::percpu::count());
    s.boot_mut().thread_count =
        kcore::backstop::Backstop::new(ksys::THREAD_BATCH, crate::percpu::count());
    // (OF2) the processes' CPU clocks are the scheduler's table: its accounting of a thread adds to the record of the thread's process
    s.boot_mut().clocks = thread::clock_table();
    // (KT9, T177: the address-space cells `process_create` arms, one per process the backstop allows)
    s.fill_as_pool(b.processes);
    s.objs().set_caps(b.objects, b.ipc_bytes);
    // (OSP4 phase 2) an observer record for every thread the kernel-stack window can hold (user and kernel): sized now, while the registry owns its shared part
    // alone, then one share is kept for good (`obj_shared`)
    if s.reg_boot()
        .set_obs_capacity(crate::kstack::max_slots() as usize)
        .is_err()
    {
        panic!("the observer records");
    }
    let shared = alloc::sync::Arc::clone(s.objs().shared());
    OBJ_SHARED.store(
        alloc::sync::Arc::into_raw(shared).cast_mut(),
        core::sync::atomic::Ordering::Release,
    );
    // (IPF2) the scheduler's hook for the ports with a concurrency limit, over the slots' own words, before any user thread runs
    thread::set_port_hooks(alloc::sync::Arc::new(kcore::portwait::PortHooks::new(
        s.objs().shared().port_gates(),
        crate::percpu::count(),
    )));
    // (OSP5 item 4) the interrupt sources' owners, one share kept for good for the external-interrupt path, and each hart's interrupt answer, made once
    // here so that an interrupt allocates nothing (X8)
    IRQ_OWNERS.store(
        alloc::sync::Arc::into_raw(alloc::sync::Arc::clone(&s.irq_owners)).cast_mut(),
        core::sync::atomic::Ordering::Release,
    );
    for h in 0..crate::percpu::count() {
        let Ok(room) = kcore::observe::Answer::with_room(IRQ_WAKES, IRQ_PORTS) else {
            panic!("the interrupt answers");
        };
        let Ok(a) = kcore::fbox::FBox::try_new_with(move || room) else {
            panic!("the interrupt answers");
        };
        irq::off(|| drop(crate::percpu::hart(h).irq_ans.put(a)));
    }
    // (OSP3, OD319: the epoch domain the handle tables' readers pin in, one participant per hart the tables are sized for, made once and kept for good; from here
    // an object slot is handed out again only after the epoch says no reader that began before it was freed is left)
    // (the bags are fixed rings made here once, each above the stated order of a run: `transient`, as a one-off buffer, not a table that grows)
    let domain = crate::heap::transient(|| {
        klock::epoch::Domain::new(crate::percpu::count(), klock::epoch::Config::KERNEL)
    });
    klock::kdomain::install(alloc::boxed::Box::leak(alloc::boxed::Box::new(domain)));
    // (OSP5) a destroyed object's slot is retired through the domain from here, and comes back to the reclaiming hart's cache through the sink
    klock::kdomain::set_slot_sink(slot_sink);
    // (OSP4 part 3) the hot calls' empty timer set
    hot::init();
    // (the kernel's own table holds one end per process and job: bounded by the object backstop, like the rest)
    // (the kernel's table is the last instance of `HT`)
    s.boot_mut().ktable = alloc::sync::Arc::new(klock::htcell::HtCell::new(
        u64::from(u32::MAX),
        b.objects,
        alloc::sync::Arc::new(kcore::handle::Growth::new()),
        alloc::sync::Arc::new(klock::htdir::Dir::new()),
    ));
    // the ASID field the harts implement (L18): the allocator hands out ASIDs from it and turns the generation when they are used up
    s.boot_mut().asids = kcore::asid::Asids::new(if cfg!(feature = "fault-asid-reuse-no-flush") {
        1
    } else {
        crate::smp::asid_bits() // (the boot hart's, which every hart matches: T205 (4))
    });
    // (L19) the generation, for the return to user mode that holds no big lock
    trap::publish_asid_generation(s.asids.generation_cell());
    // AB3 (test builds): counters that start near a boundary, `ff=koid:..,objgen:..,handlegen:..`
    if let Some(n) = crate::dtb::ff_value("koid") {
        s.objs().fast_forward_koid(n);
    }
    if let Some(n) = crate::dtb::ff_value("objgen") {
        s.objs().set_first_generation(n);
    }
    if let Some(n) = crate::dtb::ff_value("handlegen") {
        s.boot_mut().first_handle_gen = n;
    }
    // (JBO1, OD336 (1)) the job heads the sweep reads the kernel-held job objects from (the ledger's own), and the root job's one object, made once
    // with a reference the kernel keeps for good, before any process counts in the root and after the `ff=` counters (so its koid and slot generation are theirs); every program the kernel starts gets a new handle to it
    // (`Roots::make`)
    s.boot_mut().job_heads = kmem::job_heads_shared();
    // (LGS3, OD342: a destroyed object's charges go back to the kernel's ledger at once, from wherever its last reference went)
    s.reg_boot().bind_ledger(kmem::ledger());
    // (a destruction's credit inside the ledger's gate, as every charge and credit: the frame ledger's audit reads between none of its steps)
    s.reg_boot().bind_ledger_bracket(|f| {
        let _gate = kmem::ledger_gate(false);
        f();
    });
    match with_quota(kcore::job::Payer::unpoliced(JobId::ROOT), |q| {
        ksys::roots::make_root_job_in(&mut s.objs(), q)
    }) {
        Ok(root) => {
            s.root_job = Some(root);
            ROOT_JOB.store(
                alloc::boxed::Box::into_raw(alloc::boxed::Box::new(root)),
                core::sync::atomic::Ordering::Release,
            );
        }
        Err(_) => panic!("no memory for the root job's object at boot"),
    }
    timers::init(s.reg_boot());
    // (ORG4: the registry, kept for good: every call over it holds `&Registry`, `registry()`)
    REGISTRY.store(
        alloc::sync::Arc::into_raw(alloc::sync::Arc::clone(&s.shared.reg)).cast_mut(),
        core::sync::atomic::Ordering::Release,
    );
    // (the kernel's table, kept for good through its own share: `ktable()` never reaches into the user state, which a section holds `&mut`)
    KTABLE.store(
        alloc::sync::Arc::into_raw(alloc::sync::Arc::clone(&s.shared.ktable)).cast_mut(),
        core::sync::atomic::Ordering::Release,
    );
    // (OLF1: the last write through `boot_mut` is behind: one share of the shared part is kept for good, `shared()`)
    SHARED.store(
        alloc::sync::Arc::into_raw(alloc::sync::Arc::clone(&s.shared)).cast_mut(),
        core::sync::atomic::Ordering::Release,
    );
    let st = slot.insert(s);
    USER_READY.store(true, Ordering::Release);
    st
}

/// The backstops in force (a test hook: `debug_stat` 120 to 124).
pub fn backstops() -> kcore::limits::Backstops {
    any_state(|s| s.backstops)
}

/// The `##TEST` results user programs have reported so far (pass, fail).
pub fn reported() -> (u32, u32) {
    (
        REPORTED_PASS.load(core::sync::atomic::Ordering::Relaxed),
        REPORTED_FAIL.load(core::sync::atomic::Ordering::Relaxed),
    )
}

/// The verdicts user programs have written (`##TEST name PASS` and `FAIL` lines of `debug_write`): counted with no lock (ORG4).
pub(crate) static REPORTED_PASS: core::sync::atomic::AtomicU32 =
    core::sync::atomic::AtomicU32::new(0);
/// See [`REPORTED_PASS`].
pub(crate) static REPORTED_FAIL: core::sync::atomic::AtomicU32 =
    core::sync::atomic::AtomicU32::new(0);

/// How many processes exist right now (a leak counter for tests).
/// (jobs alive including the root, and the root job's live processes, threads, objects, queued
/// IPC bytes and kernel bytes): `(1, 0, 0, 0, 0, 0)` when nothing is left (a leak oracle for the ledger, INVARIANTS
/// J2). A destroyed object's credits are already in (LGS3: credited at once). The kernel bytes exclude the page-index leaves of the VMOs that are alive (T249: each VMO's
/// index is charged to its job while it lives; the tests count the surviving VMOs themselves), so a leaf charge that outlives its VMO shows.
pub fn job_ledger() -> (usize, u64, u64, u64, u64, u64) {
    // (OMM4, M48: no `OBJ0`: each family under its own lock, the root job's object from its published copy, the ledger's own counters)
    {
        // (the memory locks before the job ledger's: the lock order)
        let mut index = 0u64;
        crate::vmofam::each_family(|v| {
            index = index.saturating_add(v.index_bytes_of_job(JobId::ROOT))
        });
        // (JBO1: the root job's one object is the kernel's for good, charged to the root at boot: not a leak, so not counted)
        let (root_objects, root_bytes) = if root_job().is_some() {
            (1, ipc::OBJECT_BYTES)
        } else {
            (0, 0)
        };
        let mut jobs_g = kmem::jobs();
        let jobs = jobs_g.jobs();
        let u = jobs.usage(JobId::ROOT).unwrap_or_default();
        (
            jobs.live(),
            u.processes,
            u.threads,
            u.objects.saturating_sub(root_objects),
            u.ipc_bytes,
            u.kernel_bytes
                .saturating_sub(index)
                .saturating_sub(root_bytes),
        )
    }
}

pub fn process_count() -> usize {
    // (the shards' counts, with no lock; also read inside `wait_for_teardowns`'s condition, which runs with the big lock held, T308)
    shared().procs.len()
}

/// The number of the last reachability sweep begun (a leak report's count of the sweeps a teardown storm ran, T265).
#[cfg(any(not(feature = "release"), feature = "release-suite"))] // (the leak checks of `user_tests`)
pub fn sweep_epoch() -> u64 {
    locked_state(|s| s.objs().sweep_epoch())
}

/// The kinds of kernel object a leak report counts, by [`kind_index`] (the last: a handle whose object is gone).
const KIND_NAMES: [&str; 18] = [
    "channel",
    "event",
    "vmo",
    "process",
    "thread",
    "exception",
    "pager",
    "socket",
    "port",
    "job",
    "interrupt",
    "resource",
    "iodomain",
    "debug",
    "pressure",
    "swap",
    "timer",
    "gone",
];

/// [`KIND_NAMES`]'s index for a handle whose object is gone.
const KIND_GONE: usize = 17;

/// Run `f` over the registry and the process table with **no `OBJ0`**, interrupts off and inside an epoch read section (the rule on
/// `ksys::ProcTable`): what the two diagnostic reports read. The stall report runs on a hart's idle loop, which takes `OBJ0` for nothing
/// (OLF4). `f` reaches no switch point. `None` before the user state exists.
fn report_read<R>(
    f: impl FnOnce(&kcore::object::Registry<kcore::ipc::KObj>, &ksys::ProcTable) -> R,
) -> Option<R> {
    if !USER_READY.load(Ordering::Acquire) {
        return None;
    }
    let reg = registry()?;
    let was = irq::save_and_disable();
    let r = {
        let _pin = klock::kdomain::pin();
        f(reg, &shared().procs)
    };
    irq::restore(was);
    Some(r)
}

/// Print every process that exists (a leak test's failure report, T278): what it is waiting for to be torn down. The report is built
/// first and printed after it. No `OBJ0` ([`report_read`]): each object and process is read under its own lock, so what is printed is
/// not one instant's picture.
#[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under (a leak test's report, on the boot thread after init has ended, and the harness-only stall report)
pub fn report_processes() {
    use core::fmt::Write as _;
    let lines: Option<alloc::vec::Vec<alloc::string::String>> = report_read(|reg, procs| {
        // (every live kernel object by kind, and each process object with the process it names and whether it ended: which process
        // handle is what keeps a process alive)
        let mut live = [0usize; KIND_NAMES.len()];
        let mut process_objs = alloc::vec::Vec::new();
        for o in reg.live_ids() {
            let Some(k) = ipc::kind_index_of(reg, o) else {
                continue;
            };
            if let Some(c) = live.get_mut(k) {
                *c = c.saturating_add(1);
            }
            if let Some((pid, ended)) = ipc::process_object_state(reg, o) {
                process_objs.push((o, pid, ended));
            }
        }
        let live: alloc::vec::Vec<(&str, usize)> = KIND_NAMES
            .iter()
            .zip(live)
            .filter(|&(_, n)| n > 0)
            .map(|(&k, n)| (k, n))
            .collect();
        let summary = alloc::format!(
            "leak: live objects {live:?}; process objects (object, pid, ended) {process_objs:?}"
        );
        // (T278: every process on its way out, in the table or not: how long it has been ending and where its teardown is)
        let dying = dying::report(|pid| procs.contains_key(&pid));
        core::iter::once(summary)
            .chain(dying)
            .chain(procs.iter()
            .map(|(pid, p)| {
                // (what its handles name, by kind: a fingerprint of which program it is, since a process has no name)
                // (counted under the table's lock, with no list of them: a table of thousands of handles would be one block past the heap's order)
                let kinds = p.handles.with_table(|t| {
                    let mut kinds = [0usize; KIND_NAMES.len()];
                    for o in t.objects() {
                        let k = ipc::kind_index_of(reg, o).unwrap_or(KIND_GONE);
                        if let Some(c) = kinds.get_mut(k) {
                            *c = c.saturating_add(1);
                        }
                    }
                    kinds
                });
                let held: alloc::vec::Vec<(&str, usize)> = KIND_NAMES
                    .iter()
                    .zip(kinds)
                    .filter(|&(_, n)| n > 0)
                    .map(|(&k, n)| (k, n))
                    .collect();
                // (OF6: the name the program gave it, if any; display only)
                let name = process_name(reg, p);
                // (the table's length is read before `PROC`: `HT` comes first)
                let named = p.handles.with_table(|t| t.len());
                let g = p.lock();
                alloc::format!(
                    "leak: proc {pid} named {name:?}: state {:?} detached {} killed {:?} exit {:?} stopped {} threads alive {} live {:?} \
                     handles {} {held:?} vmos {} job {:?} object {:?} bootstrap end {:?} exception channel {:?} entry {:#x}",
                    p.state(),
                    p.detached,
                    p.killed(),
                    p.exit_code(),
                    p.stopped(),
                    p.threads_alive(),
                    g.live_tids.iter().collect::<alloc::vec::Vec<_>>(),
                    named,
                    g.vmos.len(),
                    p.job,
                    p.obj(),
                    g.kernel_end,
                    g.exc_channel,
                    p.entry()
                )
            }))
            .collect()
    });
    let mut out = crate::console::Console;
    for l in lines.into_iter().flatten() {
        let _ = writeln!(out, "{l}");
    }
}

/// The user half of the stall report (`stalldiag`): the pager table (the waits, the requests not written, the wakes not yet issued), every thread registered
/// on an object's signals with the object's kind and **current signals** (a thread that waits for READABLE on an object that shows it is a lost wake), the
/// user threads' flags, and the futex sleepers. Built first, printed after. No `OBJ0`: the observer records are read from their own
/// atomics, and the threads are walked under a pin (H2, OLF4).
#[inline(never)]
pub fn report_stall() {
    use core::fmt::Write as _;
    let mut lines: alloc::vec::Vec<alloc::string::String> = alloc::vec::Vec::new();
    // (OMM1: the pagers' waits are read under each pager's `OBJ`, not under the state's)
    lines.push(pagers::pager_describe());
    report_read(|reg, _| stall_waits(reg, &mut lines));
    stall_threads(&mut lines);
    let mut out = crate::console::Console;
    for l in lines {
        let _ = writeln!(out, "stalldiag: {l}");
    }
    let _ = writeln!(out, "stalldiag: futex sleepers {}", futex_sleepers());
}

/// `report_stall`'s lines for the threads registered on an object (a frame of its own, KT13).
#[inline(never)]
fn stall_waits(
    reg: &kcore::object::Registry<kcore::ipc::KObj>,
    v: &mut alloc::vec::Vec<alloc::string::String>,
) {
    for (t, o, k, via) in reg.obs_registrations() {
        let kind = ipc::kind_index_of(reg, o)
            .map_or("gone", |k| KIND_NAMES.get(k).copied().unwrap_or("?"));
        let sig = ipc::signals_of_object(reg, o);
        v.push(alloc::format!(
            "waiter thread {t} on {kind} {o:?}: {k:?} through {via:?} (the object's signals now {sig:?})"
        ));
    }
}

/// The display name of process `p`, from its own object (empty when it has none or none was set). For the dumps; **display only (NM1)**.
fn process_name(
    reg: &kcore::object::Registry<kcore::ipc::KObj>,
    p: &ksys::Process,
) -> kcore::name::DisplayName {
    p.obj()
        .and_then(|o| ipc::display_name_of(reg, o))
        .unwrap_or_default()
}

/// The display name of process `pid` for the panic report: only when this hart holds no lock (the name is read under the process object's own lock,
/// which a closure up this stack may hold), so it never waits on itself. `None` otherwise. **Display only (NM1).**
pub fn try_process_name(pid: u64) -> Option<kcore::name::DisplayName> {
    // (interrupts off for the reads: the hart's lock record is read by its own hart with interrupts off alone)
    let was = irq::save_and_disable();
    let name = if !USER_READY.load(Ordering::Acquire)
        || !crate::percpu::this().held.with(|h| h.is_empty())
        || klock::kdomain::pinned()
    {
        None
    } else {
        let obj = with_process(pid, |p| p.obj()).flatten();
        Some(
            obj.and_then(|o| ipc::display_name_of(&shared().reg, o))
                .unwrap_or_default(),
        )
    };
    irq::restore(was);
    name
}
/// What `stall_threads` reads of one user thread: its process and, when its lock was free, `(parked, suspended, interrupted, stopped for exception)`.
struct StalledThread {
    tid: kcore::sched::Tid,
    pid: u64,
    state: Option<(bool, bool, bool, Option<u64>)>,
}

/// `report_stall`'s lines for the user threads that are parked, suspended, interrupted or stopped for an exception (H2, OLF4: the thread table walked
/// under a pin, a shard at a time, and each record's lock only tried: a thread whose lock is held is printed as busy, and nothing here waits for it).
/// The names are read after the walk (a frame of its own, KT13).
#[inline(never)]
fn stall_threads(v: &mut alloc::vec::Vec<alloc::string::String>) {
    let mut found = alloc::vec::Vec::new();
    for shard in 0..thread::shards() {
        thread::each_user_part_in(shard, |tid, p| stall_read(tid, p, &mut found));
    }
    for t in found {
        v.push(stall_line(t));
    }
}

#[inline(never)]
fn stall_read(
    tid: kcore::sched::Tid,
    p: &ksys::UserPart,
    found: &mut alloc::vec::Vec<StalledThread>,
) {
    let state = match p.try_lock() {
        None => None,
        Some(t) => {
            let interrupt = p.interrupt_pending();
            if !(t.parked || t.suspend().is_some() || interrupt || t.exc_pending.is_some()) {
                return;
            }
            Some((t.parked, t.suspend().is_some(), interrupt, t.exc_pending))
        }
    };
    found.push(StalledThread {
        tid,
        pid: p.pid(),
        state,
    });
}

/// One thread's line of `stall_threads` (frames of their own: KT13).
#[inline(never)]
fn stall_line(t: StalledThread) -> alloc::string::String {
    let mut line = stall_who(t.tid, t.pid);
    stall_what(&mut line, t.state);
    line
}

#[inline(never)]
fn stall_who(tid: kcore::sched::Tid, pid: u64) -> alloc::string::String {
    let name = alloc::format!("{:?}", thread::user_name(tid).unwrap_or_default());
    let process = stall_process(pid);
    alloc::format!("thread {tid} named {name} of process {pid} named {process}: ")
}

#[inline(never)]
fn stall_process(pid: u64) -> alloc::string::String {
    alloc::format!("{:?}", try_process_name(pid).unwrap_or_default())
}

#[inline(never)]
fn stall_what(line: &mut alloc::string::String, state: Option<(bool, bool, bool, Option<u64>)>) {
    use core::fmt::Write as _;
    let _ = match state {
        None => write!(line, "busy"),
        Some((parked, suspended, interrupt, exc)) => write!(
            line,
            "parked {parked} suspended {suspended} interrupt {interrupt} exc_pending {exc:?}"
        ),
    };
}

/// Threads sleeping on a futex (for leak checks).
pub fn futex_sleepers() -> usize {
    futex_table().len()
}

/// Threads waiting for a pager and pager objects still holding the kernel's end of their request channel (for leak checks, PG1): an end is held until its
/// object's destruction, so a leaked pager object, or one whose destruction never closed its end, is seen whether or not its pager has died. A walk of the
/// live objects: a leak check's. Returned by part: `(threads waiting for a pager, live pager objects holding the kernel's end, pagers listed under their
/// jobs)` (OMM1: the jobs' lists replaced the pager table). A failing leak check prints the three and the pagers' waits as text, so a leftover names what it
/// is (a wait not cancelled, an object not destroyed, or a pager not unlisted).
pub fn pager_leftover_parts() -> ((usize, usize, usize), alloc::string::String) {
    let ends = locked_state(|s| {
        s.objs()
            .live_ids()
            .iter()
            .filter(|&&o| ipc::pager_end(&s.objs(), o).is_some())
            .count()
    });
    let (waits, listed) = pagers::pager_leftovers();
    let parts = (waits, ends, listed);
    let text = if parts == (0, 0, 0) {
        alloc::string::String::new()
    } else {
        pagers::pager_describe()
    };
    (parts, text)
}

/// The leak oracle of the dying lists (ORG1, `debug_stat` 326 and 366): `(references owed, shells outstanding)` over every call's list. Both are 0 at rest.
pub fn dying_owed() -> (u64, u64) {
    // (read with no lock: the counters are atomics of the registry's shared part)
    obj_shared().map_or((0, 0), |sh| sh.dying_owed())
}

/// The number of live kernel objects (for leak checks), less the root job's one object, which is the kernel's for good (JBO1: not a leak, as
/// `job_ledger` leaves out its charge).
pub fn live_objects() -> usize {
    locked_state(|s| {
        s.objs()
            .live()
            .saturating_sub(usize::from(s.root_job.is_some()))
    })
}

/// Why a program could not be started (the detail is shown through `Debug` in test failures).
#[derive(Debug)]
#[allow(dead_code)]
pub enum LoadError {
    Elf(elf::ElfError),
    NoMemory,
    NoProgram,
    /// The kernel's top-level page-table slots changed since boot (new processes would not see them).
    KernelHalfChanged,
    /// The program carries no ABI note, a malformed one, or one for another ABI than this kernel's (AC1b, `abi::version`).
    Abi,
}

mod aslocks;
mod call;
pub(crate) use call::DevCx;
mod calls;
pub(crate) mod collector;
pub(crate) mod dying;
mod fence;
pub(crate) mod hot;
mod htlocks;
mod jobcalls;
mod kobjects;
mod lifecycle;
mod loader;
pub(crate) mod pagers;
mod proccalls;
mod syslib;
pub mod timers;
mod trap;
mod waits;
mod wake;
#[allow(unused_imports)]
pub use aslocks::*;
#[allow(unused_imports)]
pub use calls::*;
#[allow(unused_imports)]
pub use hot::{hot_syscall, is_hot};
#[allow(unused_imports)]
pub use kobjects::*;
#[allow(unused_imports)]
pub use lifecycle::*;
#[allow(unused_imports)]
pub use loader::*;
pub use syslib::publish_harts_online;
pub use trap::*;
pub(crate) use wake::{drain_port_work, port_priority_changed, with_irq_view};

#[allow(unused_imports)]
pub use waits::*;

/// Size the user layer's per-hart tables from the device tree's hart count (OD279; the timer hints are made later, at `init`, when the harts have started).
pub fn size_for(harts: usize) {
    lifecycle::size_for(harts);
}
#[allow(unused_imports)]
pub use wake::*;

/// Debug builds: what the user state says about the processes that are not finished (for `debug_stat` 132, which holds the state already:
/// `with_state` is not opened again, T239).
#[cfg(debug_assertions)]
pub(crate) fn dump_state(s: &UserState) {
    dump_state_header(s);
    for (pid, p) in s.procs.iter() {
        if p.threads_alive() == 0 && !p.stopped() && p.killed().is_none() {
            continue;
        }
        dump_process(pid, p);
    }
}

/// `dump_state`'s first line: the job exception channels, the suspended threads and the parked ones (each line a frame of its own: KT13).
#[cfg(debug_assertions)]
#[inline(never)]
fn dump_state_header(s: &UserState) {
    use core::fmt::Write;
    let _ = writeln!(
        crate::console::Console,
        "##SCHED user: job exception channels {:?}, suspends {:?}, parked {:?}, busy {:?}",
        // (JBO2: the jobs whose head has a channel, each end read through its object, a job at a time)
        ksys::exception::job_channels(s, &mut kmem::lazy_jobs())
            .into_iter()
            .map(|(j, _)| j)
            .collect::<alloc::vec::Vec<_>>(),
        dump_threads(|t| t.suspend().is_some()),
        dump_threads(|t| t.parked),
        dump_busy()
    );
}

/// The user threads whose guarded fields `f` says yes to, for `dump_state` (H2: the walk takes no lock; a thread whose lock is held is not looked at, and
/// `dump_busy` names it).
#[cfg(debug_assertions)]
fn dump_threads(f: impl Fn(&ksys::UThread) -> bool) -> alloc::vec::Vec<Tid> {
    let mut out = alloc::vec::Vec::new();
    for shard in 0..thread::shards() {
        thread::each_user_part_in(shard, |tid, p| {
            if p.try_lock().is_some_and(|t| f(&t)) {
                out.push(tid);
            }
        });
    }
    out
}

/// The user threads whose lock is held as `dump_state` looks.
#[cfg(debug_assertions)]
fn dump_busy() -> alloc::vec::Vec<Tid> {
    let mut out = alloc::vec::Vec::new();
    for shard in 0..thread::shards() {
        thread::each_user_part_in(shard, |tid, p| {
            if p.try_lock().is_none() {
                out.push(tid);
            }
        });
    }
    out
}

/// `dump_state`'s line for one process that is not finished.
#[cfg(debug_assertions)]
#[inline(never)]
fn dump_process(pid: u64, p: &Process) {
    use core::fmt::Write;
    let g = p.lock(); // (one take: two guards in one statement would be a recursive take)
    let _ = writeln!(
        crate::console::Console,
        "##SCHED proc {pid}: state {:?} stopped {} killed {:?} exc_channel {:?} threads {:?} job {:?}",
        p.state(),
        p.stopped(),
        p.killed(),
        g.exc_channel,
        g.live_tids,
        p.job
    );
}
