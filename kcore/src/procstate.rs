//! A process's lifecycle words (OLF1, obj0-lifecycle; LA6 5.1; P3, P5, P7, P10, P11, P31): the state, the two marks of its end, and the count of its
//! live threads. They live in the process's address-space cell (`klock::aslock::AsCell`), so a thread reads them through its binding with no lock.
//!
//! The state moves only by compare-and-swap. The thread count and the `Running -> Ending` step are written under the process's `PROC` lock, and a
//! spawn looks at [`Life::may_spawn`] under it: a spawn after the last thread's end is refused. A kill takes no lock: a process never started goes
//! `Created -> Dead` by the swap; otherwise it sets the `killed` mark (the first code wins), which a start's commit reads under `PROC` and a thread
//! reads at its next look.

use crate::sync::{fence, AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};

pub const CREATED: u8 = 0;
pub const STARTING: u8 = 1;
pub const RUNNING: u8 = 2;
pub const ENDING: u8 = 3;
pub const DEAD: u8 = 4;

/// A code word: 0 none, else bit 63 and the code.
const SET: u64 = 1 << 63;

fn word_of(code: Option<i32>) -> u64 {
    code.map_or(0, |c| SET | u64::from(c as u32))
}

fn code_of(word: u64) -> Option<i32> {
    (word & SET != 0).then_some(word as u32 as i32)
}

/// What a kill found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Killed {
    /// The process had never started: it is `Dead` now and the killer tears it down.
    NeverStarted,
    /// The mark is set (by this kill or an earlier one): the process's threads end at their next look.
    Marked,
}

#[derive(Debug)]
pub struct Life {
    state: AtomicU8,
    /// The whole-process kill code.
    killed: AtomicU64,
    /// The exit code (set at `Running -> Ending`, or by a never-started process's kill).
    exit_code: AtomicU64,
    stopped: AtomicBool,
    threads: AtomicU32,
    /// A start left the process `Dead` for a kill and nobody has taken its teardown yet.
    owed: AtomicBool,
}

impl Default for Life {
    fn default() -> Self {
        Self::new()
    }
}

impl Life {
    #[must_use]
    pub fn new() -> Life {
        Life {
            state: AtomicU8::new(CREATED),
            killed: AtomicU64::new(0),
            exit_code: AtomicU64::new(0),
            stopped: AtomicBool::new(false),
            threads: AtomicU32::new(0),
            owed: AtomicBool::new(false),
        }
    }

    /// A new process's words (the cell is reused: nothing of the last one stays). Called while nothing reaches the cell.
    pub fn reset(&self) {
        self.killed.store(0, Ordering::Release);
        self.exit_code.store(0, Ordering::Release);
        self.stopped.store(false, Ordering::Release);
        self.threads.store(0, Ordering::Release);
        self.owed.store(false, Ordering::Release);
        self.state.store(CREATED, Ordering::Release);
    }

    #[must_use]
    pub fn state(&self) -> u8 {
        self.state.load(Ordering::SeqCst)
    }

    fn step(&self, from: u8, to: u8) -> bool {
        self.state
            .compare_exchange(from, to, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    }

    #[must_use]
    pub fn killed(&self) -> Option<i32> {
        code_of(self.killed.load(Ordering::SeqCst))
    }

    #[must_use]
    pub fn exit_code(&self) -> Option<i32> {
        code_of(self.exit_code.load(Ordering::Acquire))
    }

    /// Bit 0: killed; bit 1: an exit code.
    #[must_use]
    pub fn ending(&self) -> u8 {
        u8::from(self.killed().is_some()) | (u8::from(self.exit_code().is_some()) << 1)
    }

    /// Set the kill mark: the first code wins. True if this call set it.
    pub fn set_killed(&self, code: i32) -> bool {
        self.killed
            .compare_exchange(
                0,
                SET | u64::from(code as u32),
                Ordering::SeqCst,
                Ordering::SeqCst,
            )
            .is_ok()
    }

    /// Set the exit code: the first wins.
    pub fn set_exit_code(&self, code: i32) -> bool {
        self.exit_code
            .compare_exchange(
                0,
                SET | u64::from(code as u32),
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }

    #[must_use]
    pub fn stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }

    pub fn set_stopped(&self, on: bool) {
        self.stopped.store(on, Ordering::Release);
    }

    #[must_use]
    pub fn threads(&self) -> u32 {
        self.threads.load(Ordering::Acquire)
    }

    /// The count of live threads, after a change of the set (under `PROC`).
    pub fn set_threads(&self, n: u32) {
        self.threads.store(n, Ordering::Release);
    }

    /// A start takes the process: `Created -> Starting`. False if it is not `Created` (another start has it, or it ran or was killed).
    #[must_use]
    pub fn start_begin(&self) -> bool {
        self.step(CREATED, STARTING)
    }

    /// A start that failed before its commit: `Starting -> Created`. A kill that landed while it was `Starting` set the mark alone: the process is then
    /// `Created -> Dead` here, and its teardown is owed ([`Life::take_owed`]).
    pub fn start_undo(&self) {
        self.step(STARTING, CREATED);
        // (this side writes the state and then looks at the mark; the kill writes the mark and then looks at the state: a fence on each side, so
        // at least one of the two sees the other's write)
        fence(Ordering::SeqCst);
        if let Some(code) = self.killed() {
            self.set_exit_code(code);
            if self.step(CREATED, DEAD) {
                self.owed.store(true, Ordering::SeqCst);
            }
        }
    }

    /// Take the teardown a start left owed (true once).
    #[must_use]
    pub fn take_owed(&self) -> bool {
        self.owed.swap(false, Ordering::SeqCst)
    }

    /// A start's commit (under `PROC`, after the first thread is in the set): `Starting -> Running`. False if a kill landed: `Dead`, and the
    /// caller queues the teardown.
    #[must_use]
    pub fn start_commit(&self) -> bool {
        if self.killed().is_some() {
            if self.step(STARTING, DEAD) {
                self.owed.store(true, Ordering::SeqCst);
            }
            return false;
        }
        self.step(STARTING, RUNNING)
    }

    /// May a thread join (under `PROC`)?
    #[must_use]
    pub fn may_spawn(&self) -> bool {
        self.state() == RUNNING && self.killed().is_none()
    }

    /// The last thread ended (under `PROC`, `threads` 0): `code` is the exit code, `Running -> Ending`. True if this call moved it.
    pub fn last_thread_ended(&self, code: i32) -> bool {
        self.set_exit_code(code);
        self.step(RUNNING, ENDING)
    }

    /// Kill the whole process with `code` (no lock). The mark is set before the caller bumps the attention word.
    pub fn kill(&self, code: i32) -> Killed {
        if self.state() == CREATED {
            // (the code is set before the swap: whoever sees `Dead` sees why)
            self.set_exit_code(code);
            if self.step(CREATED, DEAD) {
                return Killed::NeverStarted;
            }
        }
        self.set_killed(code);
        fence(Ordering::SeqCst);
        // (a start that failed may have put the process back to `Created` between the look and the mark, and not seen the mark)
        if self.state() == CREATED {
            self.set_exit_code(code);
            if self.step(CREATED, DEAD) {
                return Killed::NeverStarted;
            }
        }
        Killed::Marked
    }

    /// The teardown takes the process (under `PROC`): `Ending`, `Starting` or a killed never-started `Dead` become `Dead`.
    /// Make the words say a state no call leads to (tests that build a world by hand; nothing else calls it).
    pub fn force(&self, state: u8, killed: Option<i32>, exit_code: Option<i32>) {
        self.state.store(state, Ordering::SeqCst);
        self.killed.store(word_of(killed), Ordering::SeqCst);
        self.exit_code.store(word_of(exit_code), Ordering::SeqCst);
    }

    pub fn teardown(&self) {
        if !self.step(ENDING, DEAD) && !self.step(STARTING, DEAD) {
            self.step(RUNNING, DEAD);
            self.step(CREATED, DEAD);
        }
    }
}
