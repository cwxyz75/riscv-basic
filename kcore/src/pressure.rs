//! Memory pressure (T320, KERNEL-V1-SPEC 3.5, 3.6 and 4.7 as amended 2026-12-01; OD236 (4)): the level the machine's free memory is at, NORMAL, LOW or
//! CRITICAL, as NT's memory resource notification reports it. The kernel only reports the level; the policy (trimming caches on LOW, ending a marked
//! job on CRITICAL) is a user service's (`memd`, T322).
//!
//! **The input** is the memory the machine can still give: the smaller of the free commit (the commit limit less what is committed, the ledger's
//! `Jobs::commit_room`) and the free frames the leaf allocator holds above the kernel's reserve. A commit is refused when the first runs out, a fault
//! cannot be served when the second does, and a user service acts before either.
//!
//! **The invariant of the input (OD308, T343): it is unchanged by any transfer between the heap's charged headroom and the free commit; only memory
//! entering or leaving use moves it.** The kernel heap keeps 512 to 2048 frames of ordinary headroom charged to the commit with no frames behind
//! it, and its rebalancing moves up to about a thousand frames between that headroom and the free commit in one step, which is no change of memory.
//! So the commit term is `room + ordinary_headroom - HEADROOM_TARGET` (saturating; `Jobs::pressure_commit`): the free commit as it would stand with
//! the heap at its target. The ledger writes the headroom (`Jobs::charge_heap_upto`, `credit_heap`, `set_heap_float`, all under `JOBS`) before the
//! charge or credit that moves the commit, so one note carries both and the level never sees a spike or a dip. The headroom is stale while the heap
//! uses it without `JOBS` (refreshed on each take of `JOBS`): the term then overstates by at most what was used since, which is real use (the
//! frames term sees it too), and understates by what was freed to the headroom since (harmless: no note fires, the next take raises it). Promised headroom (OD228) is not in it.
//!
//! **The thresholds** are derived from the machine's RAM and nothing else (2.5: no tuned constant per machine): the level is LOW below a sixteenth
//! of the RAM and CRITICAL below a sixty-fourth of it (NT's low-memory mark is a fixed fraction of RAM, too). **Hysteresis**: a level is left only
//! once the input is a quarter of the threshold above it (`Thresholds::for_ram`), so a charge and a credit of one page at a threshold cannot make the
//! level flap, and the signals of the object follow a change, not a wobble.
//!
//! **The cell** ([`PressureCell`]) is what the ledger and the frame allocator write and the kernel reads: three words (the free commit, the free
//! frames, the level), each a plain atomic, so no lock is taken to note a change and the object's signals follow at the next wake commit (the
//! signal update takes no lock of the ledger or the frames).

use core::sync::atomic::{AtomicU64, AtomicU8, Ordering};

/// The level of memory pressure. Ordered: a worse level is greater.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum Level {
    /// Enough memory: nothing to do.
    Normal = 0,
    /// Memory is getting short: user services should give back what they can spare (a cache, a pager's clean pages).
    Low = 1,
    /// Memory is nearly gone: a refusal is close.
    Critical = 2,
}

impl Level {
    /// The level a stored word names (anything above CRITICAL is CRITICAL, so a corrupt word is the safe answer).
    pub const fn from_u8(v: u8) -> Level {
        match v {
            0 => Level::Normal,
            1 => Level::Low,
            _ => Level::Critical,
        }
    }
}

/// The marks, in pages of available memory, for one machine: enter a level when the input falls below its `enter`, leave it when the input reaches
/// its `exit` (`exit > enter`: the hysteresis band).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Thresholds {
    pub low_enter: u64,
    pub low_exit: u64,
    pub critical_enter: u64,
    pub critical_exit: u64,
}

/// The part of the RAM below which memory is LOW: a sixteenth (as a shift).
const LOW_SHIFT: u32 = 4;
/// The part of the RAM below which memory is CRITICAL: a sixty-fourth (as a shift).
const CRITICAL_SHIFT: u32 = 6;

impl Thresholds {
    /// No marks: no input is below any of them, so the level is NORMAL (before the kernel has set the machine's).
    pub const NONE: Thresholds = Thresholds {
        low_enter: 0,
        low_exit: 0,
        critical_enter: 0,
        critical_exit: 0,
    };

    /// The marks of a machine of `ram_pages` pages: LOW below a sixteenth, CRITICAL below a sixty-fourth, each left a quarter of its mark higher (at
    /// least one page, so the band exists on the smallest machine).
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: a mark is at most RAM / 16 and its band at most a quarter of it, far below u64::MAX
    pub const fn for_ram(ram_pages: u64) -> Thresholds {
        let low = ram_pages >> LOW_SHIFT;
        let critical = ram_pages >> CRITICAL_SHIFT;
        Thresholds {
            low_enter: low,
            low_exit: low + band(low),
            critical_enter: critical,
            critical_exit: critical + band(critical),
        }
    }

    /// The same marks with no hysteresis: a level is left at the mark it was entered at. **The negative control** of the tests: the property
    /// tests must fail on it (a charge and a credit of one page at a mark flap the level).
    pub const fn without_hysteresis(self) -> Thresholds {
        Thresholds {
            low_enter: self.low_enter,
            low_exit: self.low_enter,
            critical_enter: self.critical_enter,
            critical_exit: self.critical_enter,
        }
    }

    /// Are the marks in order (`critical_enter < critical_exit <= low_enter < low_exit`, or all zero)?
    pub const fn is_ordered(&self) -> bool {
        (self.low_enter == 0
            && self.critical_enter == 0
            && self.low_exit == 0
            && self.critical_exit == 0)
            || (self.critical_enter < self.critical_exit
                && self.critical_exit <= self.low_enter
                && self.low_enter < self.low_exit)
    }
}

/// The hysteresis band above a mark: a quarter of it, at least one page.
const fn band(mark: u64) -> u64 {
    let q = mark >> 2;
    if q == 0 {
        1
    } else {
        q
    }
}

/// The level after the machine has `avail` pages of available memory, when it was at `prev`: a pure function of the three, **monotone in
/// `avail`** (more memory is never a worse level, for a given `prev`) and with hysteresis (a level is left only at its `exit` mark).
pub fn next_level(t: &Thresholds, prev: Level, avail: u64) -> Level {
    if avail < t.critical_enter {
        return Level::Critical;
    }
    match prev {
        Level::Normal => {
            if avail < t.low_enter {
                Level::Low
            } else {
                Level::Normal
            }
        }
        Level::Low => {
            if avail >= t.low_exit {
                Level::Normal
            } else {
                Level::Low
            }
        }
        Level::Critical => {
            if avail < t.critical_exit {
                Level::Critical
            } else if avail >= t.low_exit {
                Level::Normal
            } else {
                Level::Low
            }
        }
    }
}

/// The available memory a reading of the two inputs is: the smaller of the free commit and the free frames above the reserve.
pub const fn available(free_commit: u64, free_frames: u64) -> u64 {
    if free_commit < free_frames {
        free_commit
    } else {
        free_frames
    }
}

/// "Not known yet" for an input: it never lowers the available memory.
const UNKNOWN: u64 = u64::MAX;

/// The words the ledger and the frame allocator write and the kernel reads (see the module comment). A `static` of the kernel's, or a leaked box
/// of a host test's, shared by reference with the ledger (`Jobs::set_pressure`).
pub struct PressureCell {
    /// The marks, set once the machine's RAM is known (`set_thresholds`).
    marks: [AtomicU64; 4],
    /// The free commit, as the ledger last noted it (a charge or a credit of commit).
    room: AtomicU64,
    /// The commit term of the input (OD308): the free commit with the heap's headroom at its target. The level follows this; `room` is what a
    /// commit can still be given.
    commit: AtomicU64,
    /// The leaf's free frames above the kernel's reserve, as the allocator last noted it.
    frames: AtomicU64,
    /// The level, as of the last note.
    level: AtomicU8,
    /// How many times the level has changed since the cell was made.
    changes: AtomicU64,
    /// Bumped by every change of an input, after its store: a settle that finds it moved while it worked starts again (so a settle that read old inputs
    /// can never leave a stale level behind).
    seq: AtomicU64,
    /// The level the pressure objects show (the kernel's wake commit, under the object lock, brings them to the level and sets this): an object made
    /// between two commits starts at this level, so the next commit's comparison with `level` is exact.
    shown: AtomicU8,
}

impl Default for PressureCell {
    fn default() -> Self {
        PressureCell::new()
    }
}

impl PressureCell {
    pub const fn new() -> PressureCell {
        PressureCell {
            marks: [const { AtomicU64::new(0) }; 4],
            room: AtomicU64::new(UNKNOWN),
            commit: AtomicU64::new(UNKNOWN),
            frames: AtomicU64::new(UNKNOWN),
            level: AtomicU8::new(Level::Normal as u8),
            changes: AtomicU64::new(0),
            seq: AtomicU64::new(0),
            shown: AtomicU8::new(Level::Normal as u8),
        }
    }

    /// Set the marks (the kernel, at the end of boot, from the machine's RAM) and settle the level against them.
    pub fn set_thresholds(&self, t: Thresholds) {
        let w = [t.low_enter, t.low_exit, t.critical_enter, t.critical_exit];
        for (m, v) in self.marks.iter().zip(w) {
            m.store(v, Ordering::Relaxed);
        }
        self.settle();
    }

    /// The marks now.
    pub fn thresholds(&self) -> Thresholds {
        let r = |i: usize| self.marks.get(i).map_or(0, |m| m.load(Ordering::Relaxed));
        Thresholds {
            low_enter: r(0),
            low_exit: r(1),
            critical_enter: r(2),
            critical_exit: r(3),
        }
    }

    /// The ledger's free commit changed: `free_commit` is the commit room, `input` the commit term of the input (`Jobs::pressure_commit`); two stores
    /// (the room first: only `input` is read by `available`), then the level is settled once.
    pub fn note_room(&self, free_commit: u64, input: u64) {
        if self.room.load(Ordering::Relaxed) != free_commit
            || self.commit.load(Ordering::Relaxed) != input
        {
            self.room.store(free_commit, Ordering::Relaxed);
            self.commit.store(input, Ordering::Relaxed);
            self.seq.fetch_add(1, Ordering::AcqRel);
            self.settle();
        }
    }

    /// The allocator's free frames above the reserve changed.
    pub fn note_frames(&self, free_frames: u64) {
        if self.frames.load(Ordering::Relaxed) != free_frames {
            self.frames.store(free_frames, Ordering::Relaxed);
            self.seq.fetch_add(1, Ordering::AcqRel);
            self.settle();
        }
    }

    /// The level the objects show now.
    pub fn shown(&self) -> Level {
        Level::from_u8(self.shown.load(Ordering::Acquire))
    }

    /// The objects were brought to `l`.
    pub fn set_shown(&self, l: Level) {
        self.shown.store(l as u8, Ordering::Release);
    }

    /// Has the level moved since the objects were brought up to date?
    pub fn moved(&self) -> bool {
        self.level.load(Ordering::Acquire) != self.shown.load(Ordering::Acquire)
    }

    /// The level now (a load of one word).
    pub fn level(&self) -> Level {
        Level::from_u8(self.level.load(Ordering::Acquire))
    }

    /// The free commit room the cell last saw (`u64::MAX` while unknown): a commit refused with room at least its size was refused for want of frames, not
    /// of commit (T324: only that is cured by writing pages out).
    pub fn room(&self) -> u64 {
        self.room.load(Ordering::Relaxed)
    }

    /// The available memory the cell's two inputs say (`u64::MAX` while neither is known).
    pub fn available(&self) -> u64 {
        available(
            self.commit.load(Ordering::Relaxed),
            self.frames.load(Ordering::Relaxed),
        )
    }

    /// The memory a commit can still be given as it is refused (T343): the smaller of the commit room itself and the free frames, with no allowance for
    /// the heap's headroom; what a reclaim pass is sized from and a test reads (`available` is the level's input).
    pub fn commit_available(&self) -> u64 {
        available(
            self.room.load(Ordering::Relaxed),
            self.frames.load(Ordering::Relaxed),
        )
    }

    /// The times the level has changed.
    pub fn changes(&self) -> u64 {
        self.changes.load(Ordering::Relaxed)
    }

    /// Recompute the level from the inputs now stored. Lock-free: every input store is followed by a bump of `seq` and then a settle; a settle that sees
    /// `seq` move while it worked (another writer stored an input it may have missed, or moved the level under its compare-and-swap) goes round again,
    /// so at quiescence the level is what the function says of the inputs.
    fn settle(&self) {
        loop {
            let s = self.seq.load(Ordering::Acquire);
            let t = self.thresholds();
            let prev = self.level.load(Ordering::Acquire);
            let now = next_level(&t, Level::from_u8(prev), self.available()) as u8;
            if now != prev {
                if self
                    .level
                    .compare_exchange(prev, now, Ordering::AcqRel, Ordering::Acquire)
                    .is_err()
                {
                    continue;
                }
                self.changes.fetch_add(1, Ordering::Relaxed);
            }
            if self.seq.load(Ordering::Acquire) == s {
                return;
            }
        }
    }
}
