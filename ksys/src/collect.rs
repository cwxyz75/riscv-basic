//! One unit of the collector's work over what it reaches with no owner of the object registry (ORG3, OD316 exception 2): the in-flight pass or the whole-graph
//! sweep (MM10, the reference model and the leak recovery), their roots walked **under the epoch** (the process table's one ordered walk,
//! `klock::ptab::Shared::next_at_or_after`, INVARIANTS SW1 and PT2) and the kernel's own references.
//!
//! The kernel's collector runs this under its own lock alone: a [`Cx`] built over the registry's shared part, its dying list and its answer, the process
//! table's shared index, and (for the one step that reads the kernel's own handle table, under its own `HT`, ORG4) a `kernel` callback that the
//! caller provides (its order is `COLLECTOR` before the table's `HT`); without one the unit says [`Unit::NeedKernel`] and the caller comes
//! back with it. The host worlds call the same functions from `UserState`.

use crate::state::Unit;
use kcore::collect::{Collector, Role};
use kcore::ipc::KObj;
use kcore::object::{Cx, ObjId, Shared, SweepStep, RELEASE_UNITS};
use kcore::sweep::Sweep;

/// Where the root walk of a sweep stands after a slice.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Roots {
    /// More of the processes' tables to shade.
    Walking,
    /// The processes are done: the kernel's own references are next.
    Kernel,
}

/// The kernel's own roots: its handle table, the root job's object and the job objects the ledger's structure holds (JBO1).
pub struct KernelRoots<'a> {
    pub ktable: &'a klock::htcell::HtCell,
    pub root_job: Option<ObjId>,
    pub job_heads: &'a kcore::jobhead::JobHeads,
}

/// The kernel's step of a root walk: its own table, `budget` slots at a time, then the references it holds with no handle. True when it is done.
pub fn scan_kernel(sw: &mut Sweep, sh: &Shared<KObj>, k: &KernelRoots<'_>, budget: usize) -> bool {
    if sw.root_heads.is_none() {
        // (the kernel's own table: `u64::MAX`, which no process id is, owns the offset)
        let from = if sw.root_next == u64::MAX {
            sw.root_slot
        } else {
            0
        };
        sw.root_next = u64::MAX;
        // (ORG4, U1: the kernel's table is read under its own `HT`, the last instance)
        let g = k.ktable.lock();
        let len = g.slot_count();
        let to = len.min(from.saturating_add(budget));
        for o in g.objects_in(from, to) {
            sw.shade_root(sh, o);
        }
        drop(g);
        if to < len {
            sw.root_slot = to;
            return false;
        }
        sw.root_slot = 0;
        // (JBO1: the kernel's own references, the last roots: the root job's object, and each job object its structure reference holds, a job with a process or a
        // live child job object; a walk of the heads to the table's high-water mark, `JOB_WALK_BUDGET` of them a slice like the tables, after every table)
        if let Some(r) = k.root_job {
            sw.shade_root(sh, r);
        }
        sw.root_heads = Some(0);
        return false;
    }
    let mut at = sw.root_heads.unwrap_or(0);
    let more = k.job_heads.held_objects_step(&mut at, budget, |o| {
        sw.shade_root(sh, o);
    });
    if more {
        sw.root_heads = Some(at);
        return false;
    }
    sw.root_heads = None;
    true
}

/// One slice of the roots' walk over the processes: under one epoch read section, the next process at or above the cursor, its table's slots from the
/// cursor on (`budget` at most), shaded under its `HT`. A process made meanwhile has its handles shaded as they are made (SW1), one that has gone is skipped.
/// (Its own function: the frame of the unit stays under the stack bound.)
#[inline(never)]
pub fn scan_procs(
    sw: &mut Sweep,
    sh: &Shared<KObj>,
    procs: &crate::ProcShared,
    budget: usize,
) -> Roots {
    if sw.root_next == u64::MAX {
        return Roots::Kernel;
    }
    let pin = klock::kdomain::pin();
    let Some(head) = procs.next_at_or_after(sw.root_next, &pin) else {
        sw.root_next = u64::MAX;
        sw.root_slot = 0;
        return Roots::Kernel;
    };
    let pid = head.pid();
    // (the slot offset belongs to the process it was made for: `root_next` names that process while its table is part-way; if it went between slices, the
    // next process starts at its first slot)
    let from = if pid == sw.root_next { sw.root_slot } else { 0 };
    // (the table is alive until the section ends: `ProcHead::handles_in`'s protocol, PT2)
    let cell = head.handles_in(&pin);
    let (len, to) = cell.with_table(|t| {
        let len = t.slot_count();
        let to = len.min(from.saturating_add(budget));
        // (under the table's lock: a handle inserted meanwhile shades its object itself, SW1)
        for o in t.objects_in(from, to) {
            sw.shade_root(sh, o);
        }
        (len, to)
    });
    if to >= len {
        sw.root_next = pid.saturating_add(1);
        sw.root_slot = 0;
    } else {
        sw.root_next = pid;
        sw.root_slot = to;
    }
    Roots::Walking
}

/// Begin a whole-graph sweep with its roots to be walked a process table per slice: false if a pass or a sweep runs. (T335 F: no list of roots is made: the walk is
/// a cursor by process id, so a sweep allocates nothing and the kill of a process cannot be refused for it.)
pub fn sweep_start(sw: &mut Sweep, sh: &Shared<KObj>) -> bool {
    if sh.sweep_active() || !sw.begin_pending(sh) {
        return false;
    }
    sw.root_next = 0;
    sw.root_slot = 0;
    sw.root_heads = None;
    // (SW1 with no `OBJ0`: a hot read moves a handle from a message to its table inside one epoch read section; a section that began before the
    // phase was published may have taken a handle out unshaded, so the roots are read only once every such section has ended: the grace period)
    sw.grace = Some(klock::kdomain::grace_begin());
    true
}

/// One slice of the running sweep: what an earlier slice left owed on the list is paid first (T206, a bounded number), then while roots are pending the grace
/// period and the walk (the processes under the epoch, the kernel's own references through `kernel`), after that `Sweep::step`. A handle made or moved while
/// this runs shades its object (`HandleTable::insert`, `remove_for_transfer`). `None`: the kernel's references are next and `kernel` is not given.
#[allow(clippy::type_complexity)]
pub fn sweep_slice(
    col: &mut Collector,
    cx: &mut Cx<'_, KObj>,
    procs: &crate::ProcShared,
    kernel: Option<&KernelRoots<'_>>,
    budget: usize,
) -> Option<SweepStep> {
    if !cx.release_step(RELEASE_UNITS) {
        return Some(SweepStep::More);
    }
    let sw = &mut col.sweep;
    if cx.shared().sweep_active() && sw.roots_are_pending() {
        if let Some(tag) = sw.grace {
            if !klock::kdomain::grace_over(tag) {
                return Some(SweepStep::More);
            }
            sw.grace = None;
        }
        if scan_procs(sw, cx.shared(), procs, budget) == Roots::Kernel {
            let k = kernel?;
            if scan_kernel(sw, cx.shared(), k, budget) {
                sw.roots_done();
            }
        }
        return Some(SweepStep::More);
    }
    Some(sw.step(cx, budget))
}

/// One bounded unit of the collector's work (KSC6, OD297 layer 4; OSP6): for the collector thread (`Role::Collector`) begin a pass if none runs and one is
/// asked for, else one slice of the running pass or sweep, else pay what the freeing left owed; for a creating call's round (`Role::Helper`) begin a pass if
/// none runs (the call has asked for one, and the collector, which has the priority it has, may not have begun it), and **at most one slice** of a running one.
/// A unit is one critical section: the caller passes a preemption point (KW1) before the next.
pub fn unit(
    col: &mut Collector,
    cx: &mut Cx<'_, KObj>,
    procs: &crate::ProcShared,
    kernel: Option<&KernelRoots<'_>>,
    role: Role,
    budget: usize,
) -> Unit {
    if col.pass.active() {
        #[cfg(feature = "fault-collect-help-whole")]
        if role == Role::Helper {
            // (the negative control: the call finishes the pass itself, so its work between two preemption points is a pass)
            loop {
                if let SweepStep::Done(n) = col.pass.step(cx, budget) {
                    return Unit::Slice(SweepStep::Done(n));
                }
            }
        }
        return Unit::Slice(col.pass.step(cx, budget));
    }
    // (OSP6: a whole-graph sweep (MM10) that runs: one begun for leaked references)
    if cx.shared().sweep_active() {
        return match sweep_slice(col, cx, procs, kernel, budget) {
            Some(step) => Unit::Slice(step),
            None => Unit::NeedKernel,
        };
    }
    match role {
        Role::Collector => {
            if cx.shared().pass_wanted() && col.pass.begin(cx) {
                return Unit::Began;
            }
            // (ORG1: what a pass's freeing left owed is on the collector's own list, which the caller pays after the unit)
            if cx.dying.pending() {
                cx.release_step(RELEASE_UNITS);
                return Unit::Release;
            }
            Unit::Idle
        }
        Role::Helper => {
            if col.pass.begin(cx) {
                Unit::Began
            } else {
                Unit::Idle
            }
        }
    }
}

/// Finish a running in-flight pass, then run a whole-graph sweep (MM10, the reference model OSP6 keeps) from every root, to its end: the test kernels'
/// audit (`debug_stat` 205: a destruction that found no memory leaks its references, which only a sweep from the roots reclaims). The kernel's own
/// references come from `kernel`.
pub fn sweep_whole(
    col: &mut Collector,
    cx: &mut Cx<'_, KObj>,
    procs: &crate::ProcShared,
    kernel: &KernelRoots<'_>,
    budget: usize,
) {
    while col.pass.active() && !matches!(col.pass.step(cx, budget), SweepStep::Done(_)) {}
    let done = |s: Option<SweepStep>| matches!(s, Some(SweepStep::Done(_)));
    while cx.shared().sweep_active() && !done(sweep_slice(col, cx, procs, Some(kernel), budget)) {}
    sweep_start(&mut col.sweep, cx.shared());
    while cx.shared().sweep_active() && !done(sweep_slice(col, cx, procs, Some(kernel), budget)) {}
}
