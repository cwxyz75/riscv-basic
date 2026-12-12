//! The lock census (LA1, OD326): every lock take counted by class and by **path** (what the hart was doing when it took the lock), with a second column for
//! the takes a per-hart cache's refill or drain made. Its table is `klock::census::Census`, one per hart, allocated only when the kernel line has `census=on`.
//!
//! **No lock and no read-modify-write.** The hart's path tag (`PerHart::path`) and its refill depth (`PerHart::refilling`) are written by the owning hart
//! alone, with interrupts off, by plain stores; the table's words likewise (`klock::stats` explains why that is an atomic type and not a lock); other harts
//! read them to print.
//!
//! **The tag.** A system call is its number in `abi::syscall` (the ids `0..LIMIT`); then the traps, the return to user mode's tail, boot, the idle loop and
//! the kinds of kernel thread ([`path`]). The trap handler sets the trap's id on entry and puts the interrupted code's tag back before it returns, so an
//! interrupt over kernel code counts as the interrupt and leaves the interrupted path's tag as it was; `user::return_tail` does the same for its own;
//! `thread::reschedule` carries the tag with the thread across a switch (a local on the thread's own stack: it is back when the thread runs again, on
//! whichever hart), and `thread::switch_done` and `thread::reap_prev` count the switch's work after it (the thread table, the free of a dead thread) as [`path::SWITCH_REAP`], and the device worker's unit counts as [`path::DEVICE_WORKER`] (it is a thread of its own, named by `kthread_path`), each putting the tag it found back; a new thread's first instruction sets its own id (`thread_bootstrap`, the id in a saved register of its first context).
use crate::percpu;
use core::fmt;
use core::sync::atomic::Ordering;

/// The path ids.
pub mod path {
    /// System calls are `0..SYSCALLS`, by number (`abi::syscall::LIMIT`: the largest number plus one).
    pub const SYSCALLS: u16 = abi::syscall::LIMIT as u16;
    /// The supervisor timer interrupt.
    pub const TIMER: u16 = SYSCALLS;
    /// A device interrupt (the supervisor external interrupt: message-signalled devices and the inter-hart message).
    pub const DEVICE: u16 = SYSCALLS + 1;
    /// A page fault on the quiet way (`user::page_fault_quiet`: no object lock), and the attempt that decides.
    pub const FAULT_QUIET: u16 = SYSCALLS + 2;
    /// A page fault on the full way.
    pub const FAULT_FULL: u16 = SYSCALLS + 3;
    /// An illegal-instruction trap: the way the first use of the floating-point or vector unit arrives.
    pub const FP_TRAP: u16 = SYSCALLS + 4;
    /// Any other exception (and a call number that is no call).
    pub const OTHER_EXCEPTION: u16 = SYSCALLS + 5;
    /// The return to user mode's tail (`user::return_tail`, `return_tail_after`).
    pub const RETURN_TAIL: u16 = SYSCALLS + 6;
    /// Boot, before the first user thread runs (and the boot thread after it).
    pub const BOOT: u16 = SYSCALLS + 7;
    /// The idle loop.
    pub const IDLE: u16 = SYSCALLS + 8;
    /// The collector thread.
    pub const COLLECTOR: u16 = SYSCALLS + 9;
    /// The thread that carries the interactive console's bytes (`BootKthread::SerialBridge`).
    pub const SERIAL_BRIDGE: u16 = SYSCALLS + 10;
    /// The switch's own work after it: `thread::switch_done` (the scheduler's note that the switch ended) and `thread::reap_prev`, the free of the detached thread the hart replaced (its kernel stack and record). It is the work of the
    /// switch and of no thread, so it is not charged to the path of the thread that resumed (run 47968164690: a reap counted as a take of `process_create`).
    pub const SWITCH_REAP: u16 = SYSCALLS + 11;
    // (SYSCALLS + 12 was `call_tail_drain`, the deferred work at the tail of a call or a fault: deleted with it in OMM4, the dying VMOs' pages and the dirty
    // notices being the memory worker's. The number is not reused, so a census table of an older kernel reads the same)
    /// A reclaim or swap-out pass run by a thread that met memory pressure (`calls::reclaim_pass` and `calls::swap_pass`, from `retry_after_reclaim`, a fault's retry,
    /// `swap_make_room` and the swap wait): the sweep goes over every family's queue and works on other VMOs' pages, so it is not charged to the call's path. The idle
    /// loop's own passes keep the path `idle`.
    pub const RECLAIM_PASS: u16 = SYSCALLS + 13;
    /// The FP and vector slow ways at a trap's entry and return (`fp::entry_save`'s and `return_to_user_with`'s lock branches: the save of another thread's state from the unit
    /// and the claim of the thread's own). It is the trap's work on the units, not the call's (ORG5, SCHED-SMP-SPEC (g)'s "FP trap").
    pub const FP_SLOW: u16 = SYSCALLS + 14;
    /// A thread's end and a process's teardown, wherever they run (`lifecycle::leave`, `wake::run_deferred_teardowns`): the work of ending the process, not of the call
    /// the thread was in (ORG5, (j)).
    pub const THREAD_END: u16 = SYSCALLS + 15;
    /// The payment of a call's own destructions (`wake::pay_dying`: the references of the objects it destroyed, in slices, and the owners' cleanups, run with no lock held) and the reaps
    /// of the deaths of watched peers (`wake::reap_dead_peers`: the pagers and job exception channels), the object lock's acquisition for them included (ORG5, (j); ORG1: a call does
    /// no cleanup another call left, so this is the call's own work, kept off the path of the call proper; OD337's quarantine rows `AIA` and `IOMMU` are on it).
    pub const OBJECT_CLEANUP: u16 = SYSCALLS + 16;
    /// The device worker (ODV1, `deferred::DEVICE`): the destructions of device domains, the revokes and moves of vectors and the charges of freed vectors, other calls' work
    /// completed on a kernel thread of its own.
    pub const DEVICE_WORKER: u16 = SYSCALLS + 17;
    /// The memory worker (`deferred::MEMORY`, OMM4): the dying VMOs' pages and the pagers' dirty notices.
    pub const MEMORY_WORKER: u16 = SYSCALLS + 18;
    /// The teardown worker (`deferred::TEARDOWN`, OLF3): a process's teardown after its last thread.
    pub const TEARDOWN_WORKER: u16 = SYSCALLS + 19;
    /// A route change's second half on the identity's own hart (`aia::route_work`, ODV2): an identity opened or retired by the hart that owns its file, with the one `AIA` take for `opened` or
    /// `retired` (and the source's lock inside it): the work a route change left for that hart, counted apart from the interrupt (`device_interrupt`) it ran beside.
    pub const ROUTE_WORK: u16 = SYSCALLS + 20;
    /// A user thread's first run, from its first instruction to its first trap (`user::user_thread_main`, which holds `OBJ0` until OLF3): kept apart from
    /// the return's tail, which takes no `OBJ0` since OLF2.
    pub const FIRST_RUN: u16 = SYSCALLS + 21;
    /// A kernel thread whose name is in none of the lists above (the self-tests' threads and the demos): the census prints it, so a missing name is seen.
    pub const OTHER_THREAD: u16 = 255;
}
const _: () = assert!(path::FIRST_RUN < path::OTHER_THREAD);

/// The path id of the kernel thread `name` (the label `thread::spawn` and its siblings were given).
pub fn kthread_path(name: &str) -> u16 {
    match name {
        "idle" => path::IDLE,
        "collector" => path::COLLECTOR,
        "device_worker" => path::DEVICE_WORKER,
        "memory_worker" => path::MEMORY_WORKER,
        "teardown_worker" => path::TEARDOWN_WORKER,
        "serial" => path::SERIAL_BRIDGE,
        "user" => path::FIRST_RUN,
        _ => path::OTHER_THREAD,
    }
}

/// This hart's path tag. Interrupts must be off (the hart is the thread's own while they are).
#[inline(always)]
pub fn path_now() -> u16 {
    percpu::this().path.load(Ordering::Relaxed)
}

/// Set this hart's tag (interrupts off), counting the entry when the census is on; returns the tag it replaced, for the caller to put back.
#[inline(always)]
pub fn enter(id: u16) -> u16 {
    let me = percpu::this();
    let was = me.path.load(Ordering::Relaxed);
    me.path.store(id, Ordering::Relaxed);
    if let Some(c) = me.census.mine() {
        c.enter(usize::from(id));
    }
    was
}

/// Put a tag back (no entry counted): the end of a trap or a tail, and a thread's resume after a switch.
#[inline(always)]
pub fn set_path(id: u16) {
    percpu::this().path.store(id, Ordering::Relaxed);
}

/// [`enter`] with interrupts off for the read-and-write of the tag: for the code that may run with them on (a teardown on a kernel thread, the tail of a call), where a
/// tick between the hart's record and the store would move the thread to another hart and tag the wrong one. Interrupts are saved and restored by hand, not with
/// `irq::off`: that one ends in a preemption point when interrupts were on (a kernel thread's teardown or `block`; a call's tail runs with them off), and
/// the census must add no switch point to the paths it measures (a measurement changes no behaviour).
pub fn enter_off(id: u16) -> u16 {
    let was = crate::irq::save_and_disable();
    let r = enter(id);
    crate::irq::restore(was);
    r
}

/// [`set_path`] with interrupts off (see [`enter_off`]), with no preemption point.
pub fn set_path_off(id: u16) {
    let was = crate::irq::save_and_disable();
    set_path(id);
    crate::irq::restore(was);
}

/// A per-hart cache of this hart is about to take its shared lock to refill or drain (interrupts off): the takes until [`refill_end`] are in the refill column.
#[inline(always)]
pub fn refill_begin() {
    let me = percpu::this();
    me.refilling.store(
        me.refilling.load(Ordering::Relaxed).saturating_add(1),
        Ordering::Relaxed,
    );
}

/// The refill or drain ended.
#[inline(always)]
pub fn refill_end() {
    let me = percpu::this();
    me.refilling.store(
        me.refilling.load(Ordering::Relaxed).saturating_sub(1),
        Ordering::Relaxed,
    );
}

/// Count one take of `class` by this hart (`bkl::count_take`, when the hart's table exists).
#[inline(never)]
pub fn note_take(me: &percpu::PerHart, census: &klock::census::Census, class: klock::Class) {
    census.take(
        usize::from(me.path.load(Ordering::Relaxed)),
        class,
        me.refilling.load(Ordering::Relaxed) > 0,
    );
}

/// Boot, after the heap and before the first other hart starts: with `census=on` on the kernel line, make a table for every hart the tree names.
pub fn init() {
    if !crate::dtb::boot_arg_present("census=on") {
        return;
    }
    for h in 0..percpu::count() {
        let table = alloc::boxed::Box::leak(alloc::boxed::Box::new(klock::census::Census::new()));
        percpu::hart(h).census.set(table);
    }
}

fn table(h: usize) -> Option<&'static klock::census::Census> {
    percpu::hart(h).census.get()
}

/// Is the census on?
pub fn on() -> bool {
    table(0).is_some()
}

/// The takes of class number `class` on path `path`, summed over the harts (`debug_stat` 351 and 352: the column outside refills, the refill column).
pub fn takes(path: usize, class: usize, refilling: bool) -> u64 {
    (0..percpu::count())
        .filter_map(table)
        .map(|t| t.takes(path, class, refilling))
        .fold(0, u64::wrapping_add)
}

/// The entries of `path` summed over the harts (`debug_stat` 353).
pub fn entries(path: usize) -> u64 {
    (0..percpu::count())
        .filter_map(table)
        .map(|t| t.entries(path))
        .fold(0, u64::wrapping_add)
}

/// A path's name, as a line prints it.
struct PathName(usize);

impl fmt::Display for PathName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let n = self.0;
        if n < abi::syscall::LIMIT {
            return match abi::syscall::name(n) {
                Some(name) => f.write_str(name),
                None => write!(f, "SYSCALL_{n}"),
            };
        }
        f.write_str(match n as u16 {
            path::TIMER => "timer_interrupt",
            path::DEVICE => "device_interrupt",
            path::FAULT_QUIET => "page_fault_quiet",
            path::FAULT_FULL => "page_fault_full",
            path::FP_TRAP => "fp_trap",
            path::OTHER_EXCEPTION => "other_exception",
            path::RETURN_TAIL => "return_tail",
            path::BOOT => "boot",
            path::IDLE => "idle",
            path::COLLECTOR => "collector",
            path::SERIAL_BRIDGE => "serial_bridge",
            path::SWITCH_REAP => "switch_reap",
            path::RECLAIM_PASS => "reclaim_pass",
            path::FP_SLOW => "fp_slow",
            path::THREAD_END => "thread_end",
            path::OBJECT_CLEANUP => "object_cleanup",
            path::DEVICE_WORKER => "device_worker",
            path::MEMORY_WORKER => "memory_worker",
            path::FIRST_RUN => "first_run",
            path::TEARDOWN_WORKER => "teardown_worker",
            path::ROUTE_WORK => "route_work",
            path::OTHER_THREAD => "other_kernel_thread",
            _ => return write!(f, "path_{n}"),
        })
    }
}

static DUMPED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// Print the whole table, summed over the harts, on the way to the exit device (`finisher::exit`: every run ends there, a panic too): one line per non-zero
/// cell, `LOCKCENSUS path=<name> class=<name> takes=<n> refill=<n>`, one per path with entries, `LOCKCENSUS path=<name> entries=<n>`, then `LOCKCENSUS end lines=<n>` (n: the lines before it, so a harness sees a garbled or lost one).
/// Does nothing when the census is off. Written without the console's lock (the run is over; a panic may have broken it already).
pub fn dump() {
    if !on() || DUMPED.swap(true, Ordering::SeqCst) {
        return;
    }
    use core::fmt::Write;
    let mut out = alloc::boxed::Box::new(crate::console::PanicConsole::new());
    let mut lines = 0u64;
    for p in 0..klock::census::PATHS {
        lines += dump_path(&mut out, p);
    }
    let _ = writeln!(out, "LOCKCENSUS end lines={lines}");
}

/// One path's lines (a frame of its own, KT13): the number printed.
#[inline(never)]
fn dump_path(out: &mut crate::console::PanicConsole, p: usize) -> u64 {
    use core::fmt::Write;
    let mut lines = 0;
    for &class in &klock::Class::ALL {
        let (t, r) = (
            takes(p, class as usize, false),
            takes(p, class as usize, true),
        );
        if t != 0 || r != 0 {
            let _ = writeln!(
                out,
                "LOCKCENSUS path={} class={class:?} takes={t} refill={r}",
                PathName(p)
            );
            lines += 1;
        }
    }
    let e = entries(p);
    if e != 0 {
        let _ = writeln!(out, "LOCKCENSUS path={} entries={e}", PathName(p));
        lines += 1;
    }
    lines
}
