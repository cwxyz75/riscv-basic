//! Attention per process (KSC2, INVARIANTS K6, KERNEL-V1-SPEC): how a kill, a stop or a suspend reaches a thread that is running user code
//! on another hart, and reaches **only** the harts that run that process.
//!
//! Each process has an attention [`Word`]. Each hart has two words of its own, **published** by it: the process whose thread it runs (`pid`)
//! and the value of that process's word it saw when it last returned to user mode (`seen`). The protocol is a store-buffering (Dekker) shape
//! with a fence on each side, as `ranon` is:
//!
//! * **The marker** (a kill, a stop, a suspend) **marks** the state first (`killed`, `stopped`, the suspend count, under the object lock), then
//!   **bumps** the process's word, then, behind a full fence, **kicks** every hart whose published `pid` is the process: [`raise`].
//! * **A hart returning to user mode** with a thread of the process **publishes** the process, behind a full fence reads the word (`seen`),
//!   and only then looks at the marks: [`enter`]. A quiet return (no lock: a call that slept and came back) publishes, fences and compares the word
//!   with the value its call began under: [`quiet_return`].
//! * **A trap from user mode** is quiet (needs no lock for a kill or stop) while the hart's `seen` equals the running process's word: [`is_quiet`].
//!
//! Two outcomes are forbidden, and each has a rule that keeps it out (each a mutation the model's tests must catch):
//! 1. A hart reads the new word (so its `seen` is new) but the marks too early: the hart would return quietly for good, though the mark is set.
//!    The bump comes **after** the mark, and the hart reads the word **before** the marks, so a hart that saw the new word finds the mark.
//! 2. A hart returns quietly on the strength of the old word while the marker's scan did not see it: the marker bumped and scanned between the
//!    hart's comparison and its publication. The hart **publishes before** it compares, and the marker **bumps before** it scans, behind a fence each.
//!
//! **The orderings are the least that the rules need, and the model checks those** (SFU3): the accesses are `Relaxed` or `Acquire`/`Release` and the two
//! store-buffering sides are ordered by a `SeqCst` fence each, as the kernel uses them (the kernel calls these functions; the loom model calls these
//! functions, with the marks as plain `Relaxed` accesses, which is what the object lock's data is to this protocol). Rule 1 is the release of the bump
//! (`fetch_add`) and the acquire of the word's load; rule 2 is the two fences, the one in [`kick_running`] and the one in [`enter`] and [`quiet_return`]
//! (each a mutation the model's tests catch: `fault-attention-weak-fence-scan` and `fault-attention-weak-fence-publish` make one a `Release`).
//!
//! No word is global: an unrelated process's kill moves no word the running process reads, and kicks no hart that does not run the target.

use crate::sync::{fence, AtomicU64, Ordering};

/// One process's attention word (it starts at 1, so a hart's `seen` of 0 never equals it: a new thread's first trap takes the full path).
#[derive(Debug)]
pub struct Word {
    value: AtomicU64,
}

impl Default for Word {
    fn default() -> Self {
        Word::new()
    }
}

impl Word {
    #[cfg(not(any(loom, shuttle)))]
    pub const fn new() -> Word {
        Word {
            value: AtomicU64::new(1),
        }
    }

    // The checkers' atomics are not const-constructible.
    #[cfg(any(loom, shuttle))]
    pub fn new() -> Word {
        Word {
            value: AtomicU64::new(1),
        }
    }

    /// The word now. An acquire: a reader that sees a bump sees the marks made before it.
    pub fn load(&self) -> u64 {
        self.value.load(Ordering::Acquire)
    }

    /// Say that something to look at was marked. After the mark, never before (see the module); the caller scans for harts to kick next. A release: the
    /// marks made before it are visible to whoever reads the new value.
    pub fn bump(&self) {
        self.value.fetch_add(1, Ordering::Release);
    }
}

/// The marker's side: `mark` the state, bump the process's word, and call `kick(hart)` for every hart of `0..harts` whose published process
/// (`published(hart)`) is `pid`. Returns what `mark` returned. A caller whose mark was made already passes a `mark` that does nothing.
///
/// The `fault-attention-bump-first` build bumps before it marks (the first forbidden outcome of the module's text): the model's tests must fail.
pub fn raise<R>(
    word: &Word,
    pid: u64,
    harts: usize,
    mark: impl FnOnce() -> R,
    published: impl Fn(usize) -> u64,
    kick: impl FnMut(usize),
) -> R {
    #[cfg(feature = "fault-attention-bump-first")]
    let r = {
        word.bump();
        mark()
    };
    #[cfg(not(feature = "fault-attention-bump-first"))]
    let r = {
        let r = mark();
        word.bump();
        r
    };
    kick_running(pid, harts, published, kick);
    r
}

/// The scan of [`raise`] on its own: behind a full fence (the bump, a store, is visible before the loads of the published words), `kick(hart)` for
/// every hart of `0..harts` whose published process is `pid`.
pub fn kick_running(
    pid: u64,
    harts: usize,
    published: impl Fn(usize) -> u64,
    mut kick: impl FnMut(usize),
) {
    // (the fault build's fence orders nothing between the bump, a store, and the loads that follow)
    #[cfg(feature = "fault-attention-weak-fence-scan")]
    fence(Ordering::Release);
    #[cfg(not(feature = "fault-attention-weak-fence-scan"))]
    fence(Ordering::SeqCst);
    for hart in 0..harts {
        if published(hart) == pid {
            kick(hart);
        }
    }
}

/// A hart's activation for a thread of process `pid` whose word is `word`: publish the process, fence, read the word and keep it as `seen`. The
/// caller reads the marks **after** this returns. Returns the value seen.
pub fn enter(pid_slot: &AtomicU64, seen_slot: &AtomicU64, pid: u64, word: &Word) -> u64 {
    pid_slot.store(pid, Ordering::Relaxed);
    publish_fence();
    let seen = word.load();
    seen_slot.store(seen, Ordering::Relaxed);
    seen
}

/// The fence between a hart's publication and its read of the word (the hart's side of rule 2). The `fault-attention-weak-fence-publish` build makes it a `Release`.
#[inline]
fn publish_fence() {
    #[cfg(feature = "fault-attention-weak-fence-publish")]
    fence(Ordering::Release);
    #[cfg(not(feature = "fault-attention-weak-fence-publish"))]
    fence(Ordering::SeqCst);
}

/// The process a hart has published (0: none). The marker's scan reads it with this function (the kernel's and the model's both): the fence of [`kick_running`]
/// orders it, so it is a `Relaxed` load.
#[inline]
pub fn published_pid(pid_slot: &AtomicU64) -> u64 {
    pid_slot.load(Ordering::Relaxed)
}

/// A hart leaves the process (it switches to the idle thread or to a kernel thread: SFU3): it publishes that it runs none, so that a kill or a stop of the
/// process does not kick it. A marker that read the old value before this store kicks a hart that runs nothing of the process: an extra kick, never a lost
/// one, because a thread of the process that returns to user mode on this hart publishes again first ([`enter`], [`quiet_return`]) and reads the marks
/// after the fence.
#[inline]
pub fn leave(pid_slot: &AtomicU64) {
    pid_slot.store(0, Ordering::Relaxed);
}

/// Has the hart seen the process's word as it is now? (A trap from user mode that finds so has no mark to look for and needs no lock.)
pub fn is_quiet(seen_slot: &AtomicU64, word: &Word) -> bool {
    seen_slot.load(Ordering::Relaxed) == word.load()
}

/// A return to user mode with no lock for a thread that was in a call that began under the value `seen` of its process's word: publish the process,
/// fence, and compare. True: the word has not moved, nothing marked since the call began is outstanding, and a marker that moves it after this
/// finds the hart published and kicks it. (The `fault-attention-publish-late` build compares first and publishes after: the second forbidden
/// outcome of the module's text, which the model's tests must catch.)
pub fn quiet_return(pid_slot: &AtomicU64, pid: u64, word: &Word, seen: u64) -> bool {
    #[cfg(feature = "fault-attention-publish-late")]
    {
        let same = word.load() == seen;
        fence(Ordering::SeqCst);
        pid_slot.store(pid, Ordering::Relaxed);
        same
    }
    #[cfg(not(feature = "fault-attention-publish-late"))]
    {
        pid_slot.store(pid, Ordering::Relaxed);
        publish_fence();
        word.load() == seen
    }
}

#[cfg(all(test, not(any(loom, shuttle))))]
mod tests {
    use super::*;

    #[test]
    fn a_word_starts_where_a_first_trap_never_matches() {
        let w = Word::new();
        let seen = AtomicU64::new(0);
        assert!(!is_quiet(&seen, &w));
    }

    #[test]
    fn raise_marks_then_bumps_then_kicks_only_the_target() {
        let (a, b) = (Word::new(), Word::new());
        let pids = [AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0)];
        let seen = [AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0)];
        enter(&pids[1], &seen[1], 7, &a);
        enter(&pids[2], &seen[2], 9, &b);
        let mut kicked = alloc::vec::Vec::new();
        let marked = core::cell::Cell::new(false);
        let r = raise(
            &a,
            7,
            3,
            || {
                marked.set(true);
                5
            },
            |h| published_pid(&pids[h]),
            |h| kicked.push(h),
        );
        assert_eq!(r, 5);
        assert!(marked.get());
        assert_eq!(kicked, [1]);
        // the target's hart finds its word moved, the other process's does not
        assert!(!is_quiet(&seen[1], &a));
        assert!(is_quiet(&seen[2], &b));
    }
}
