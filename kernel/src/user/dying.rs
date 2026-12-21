//! The processes on their way out (T278): from the kill or the whole-process exit that ends one (`Ending`, still in the process table)
//! through its teardown (`Taken`: out of the table, its handles closing; `Iommu`: the destructions of its device domains begun (the device worker ends them: ODV1); `Memory`: its memory going back), until
//! its job is credited. A leak report reads this to say how long each surviving or vanished process has been ending and where its
//! teardown is, so a teardown that is slow is told from one that is stuck, and a process that is out of the table but still charged to
//! its job is named. Lock-free (a few atomics per slot), so any path can note a step whatever it holds; a diagnostic, never a decision.
//!
//! The record has a slot for each address-space cell of the pool (KLIM8, OD407), indexed by the cell: a process holds its cell from its creation to after
//! its teardown has credited its job, so the index is the process's own, with no scan and no limit but the process backstop, and every process ending is
//! listed.

use core::sync::atomic::{AtomicPtr, AtomicU64, Ordering};

/// Where a process is on its way out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Stage {
    /// Killed, or one of its threads ended the whole process; still in the table.
    Ending = 1,
    /// Out of the table (`teardown_take`): its handles are being closed and the unreachable objects swept.
    Taken = 2,
    /// The device domains it held quarantined and their destructions begun (the device worker ends them: ODV1).
    Iommu = 3,
    /// Its mappings, tables and VMOs going back (`teardown_memory`), then its job's credit.
    Memory = 4,
}

impl Stage {
    fn name(code: u64) -> &'static str {
        match code {
            1 => "ending",
            2 => "closing handles",
            3 => "draining devices",
            4 => "freeing memory",
            _ => "?",
        }
    }
}

struct Slot {
    /// The process (0: a free slot).
    pid: AtomicU64,
    /// The tick of the first note (the kill, the exit, or the teardown's start for a process that ended without either).
    since: AtomicU64,
    /// The tick the teardown took it out of the table (0: not yet).
    taken: AtomicU64,
    /// The stage, and the thread that noted it (`tid << 8 | stage`).
    stage: AtomicU64,
}

/// The slots, one for each address-space cell (made once at boot by `init`, and kept for good).
static RECORD: AtomicPtr<kcore::chunkvec::ChunkVec<Slot>> = AtomicPtr::new(core::ptr::null_mut());

/// The slots in use now, the most there have been at once, and the processes recorded since boot (`debug_stat` 388 and 389: counters the suite reads
/// without a race with the teardowns, KLIM8).
static LIVE: AtomicU64 = AtomicU64::new(0);
static PEAK: AtomicU64 = AtomicU64::new(0);
static CLAIMS: AtomicU64 = AtomicU64::new(0);

/// The most processes that have been on the record at once.
#[cfg(any(not(feature = "release"), feature = "release-suite"))]
pub(crate) fn peak() -> u64 {
    PEAK.load(Ordering::Relaxed)
}

/// The processes recorded since boot (each is counted when its first note finds its slot free).
#[cfg(any(not(feature = "release"), feature = "release-suite"))]
pub(crate) fn claims() -> u64 {
    CLAIMS.load(Ordering::Relaxed)
}

/// The record, `n` slots (one for each address-space cell). Boot, once, before any process is made.
#[allow(clippy::expect_used)] // INVARIANT: boot only: an allocation failure there is a failure to start
pub(crate) fn init(n: usize) {
    let mut table = kcore::chunkvec::ChunkVec::new();
    table
        .try_reserve(n)
        .expect("memory for the dying-process record");
    for _ in 0..n {
        table
            .try_push(Slot {
                pid: AtomicU64::new(0),
                since: AtomicU64::new(0),
                taken: AtomicU64::new(0),
                stage: AtomicU64::new(0),
            })
            .expect("room was reserved");
    }
    let old = RECORD.swap(
        alloc::boxed::Box::into_raw(alloc::boxed::Box::new(table)),
        Ordering::Release,
    );
    assert!(old.is_null(), "the dying-process record is made once");
}

fn record() -> Option<&'static kcore::chunkvec::ChunkVec<Slot>> {
    // SAFETY: the pointer is null or the box `init` leaked, which is never freed or changed after it is stored; it is read only through `&` (its
    // fields are atomics).
    unsafe { RECORD.load(Ordering::Acquire).as_ref() }
}

/// Note that process `pid`, which holds address-space cell `index`, has reached `stage` (a later stage replaces an earlier one; an earlier one never
/// replaces a later, so a second kill of a process already in teardown changes nothing).
#[inline(never)] // (KT13: a frame of its own, not inlined into `teardown`, which is on the deepest chain of the kernel's stacks)
pub(crate) fn note(index: usize, pid: u64, stage: Stage) {
    let now = crate::thread::ticks();
    let word = (crate::thread::current() << 8) | stage as u64;
    let Some(slot) = record().and_then(|r| r.get(index)) else {
        return;
    };
    // (the cell is the process's, so the slot is free or this process's: a free slot's other fields were cleared by `done` before it was freed; the
    // first note claims it, and a note racing with it finds the pid there)
    if slot
        .pid
        .compare_exchange(0, pid, Ordering::AcqRel, Ordering::Acquire)
        .is_ok()
    {
        slot.since.store(now, Ordering::Release);
        CLAIMS.fetch_add(1, Ordering::Relaxed);
        PEAK.fetch_max(
            LIVE.fetch_add(1, Ordering::Relaxed).saturating_add(1),
            Ordering::Relaxed,
        );
    }
    if stage as u64 >= Stage::Taken as u64 {
        let _ = slot
            .taken
            .compare_exchange(0, now.max(1), Ordering::AcqRel, Ordering::Acquire);
    }
    let mut old = slot.stage.load(Ordering::Acquire);
    while old & 0xff <= stage as u64 {
        match slot
            .stage
            .compare_exchange(old, word, Ordering::AcqRel, Ordering::Acquire)
        {
            Ok(_) => break,
            Err(now) => old = now,
        }
    }
}

/// The process in cell `index` is gone: its teardown has credited its job (before the cell goes back to the pool, so the next holder finds a free slot).
pub(crate) fn done(index: usize) {
    if let Some(s) = record().and_then(|r| r.get(index)) {
        s.since.store(0, Ordering::Release);
        s.taken.store(0, Ordering::Release);
        s.stage.store(0, Ordering::Release);
        if s.pid.swap(0, Ordering::AcqRel) != 0 {
            LIVE.fetch_sub(1, Ordering::Relaxed);
        }
    }
}

/// One line per process on its way out, for a leak report: `in_table` says whether the process is still in the table (the caller holds
/// the state to know). Times are in milliseconds (ticks) before now.
#[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under (a leak test's report, on the boot thread after init has ended)
pub(crate) fn report(in_table: impl Fn(u64) -> bool) -> alloc::vec::Vec<alloc::string::String> {
    let now = crate::thread::ticks();
    let mut out = alloc::vec::Vec::new();
    for s in record().into_iter().flat_map(|r| r.iter()) {
        let pid = s.pid.load(Ordering::Acquire);
        if pid == 0 {
            continue;
        }
        let (since, taken, stage) = (
            s.since.load(Ordering::Acquire),
            s.taken.load(Ordering::Acquire),
            s.stage.load(Ordering::Acquire),
        );
        if since == 0 {
            continue; // (being claimed or freed this instant)
        }
        out.push(alloc::format!(
            "leak: dying {pid}: {} (in the table: {}), noted by thread {}, ending for {} ms, out of the table for {}",
            Stage::name(stage & 0xff),
            in_table(pid),
            stage >> 8,
            now.saturating_sub(since),
            if taken == 0 {
                alloc::string::String::from("-")
            } else {
                alloc::format!("{} ms", now.saturating_sub(taken))
            }
        ));
    }
    out
}

/// How many processes are on their way out (for the line a failed leak check prints after its wait).
#[cfg(any(not(feature = "release"), feature = "release-suite"))] // (the leak checks of `user_tests`)
pub(crate) fn count() -> usize {
    record()
        .into_iter()
        .flat_map(|r| r.iter())
        .filter(|s| s.pid.load(Ordering::Acquire) != 0)
        .count()
}

/// How many processes the leak report lists now (`debug_stat` 387: the suite reads it while a job of hundreds is torn down, to see that the record holds
/// them all).
pub(crate) fn listed() -> usize {
    report(|_| true).len()
}
