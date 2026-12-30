//! The wall-clock page (FS-SPEC, the amendment of 2026-12-20 (second), section 7; SGN5): `{generation, offset, frequency correction}` under a
//! sequence count, written by `clockd` alone and read by every program with no system call, and the conversions between the monotonic clock and
//! the wall clock that such a reading gives. A page of zeros is a clock that has not been set: the wall clock is the monotonic one.
//!
//! Wall time = monotonic + offset + monotonic * correction / 10^9. Time goes back only at a step, which is a new generation.

#[cfg(not(loom))]
use core::hint::spin_loop;
#[cfg(not(loom))]
use core::sync::atomic::{fence, AtomicBool, AtomicU64, AtomicUsize, Ordering};
#[cfg(loom)]
use loom::hint::spin_loop;
#[cfg(loom)]
use loom::sync::atomic::{fence, AtomicBool, AtomicU64, AtomicUsize, Ordering};

const BILLION: i128 = 1_000_000_000;
/// The largest frequency correction believed, in parts per thousand million (Linux's `MAXFREQ` is 500 ppm).
pub const MAX_PPB: i64 = 500_000;

/// One reading of the page.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Params {
    /// The count of the steps: it changes exactly when the clock jumps.
    pub generation: u64,
    /// Nanoseconds: wall time at monotonic time 0.
    pub offset: i64,
    /// The frequency correction, parts per thousand million.
    pub ppb: i64,
}

fn clamp(v: i128) -> u64 {
    if v < 0 {
        0
    } else if v > i128::from(u64::MAX) {
        u64::MAX
    } else {
        v as u64
    }
}

impl Params {
    fn ppb(&self) -> i128 {
        i128::from(self.ppb.clamp(-MAX_PPB, MAX_PPB))
    }

    /// The wall time at monotonic time `mono`.
    pub fn wall(&self, mono: u64) -> u64 {
        let m = i128::from(mono);
        clamp(m + i128::from(self.offset) + m * self.ppb() / BILLION)
    }

    /// The first monotonic time at which the wall clock has reached `wall` (0 if it has from the start). `u64::MAX` (never) stays.
    pub fn mono_of(&self, wall: u64) -> u64 {
        if wall == u64::MAX {
            return u64::MAX;
        }
        let w = i128::from(wall) - i128::from(self.offset);
        if w <= 0 {
            return 0;
        }
        let rate = BILLION + self.ppb();
        let mut m = (w * BILLION + rate - 1) / rate;
        // (the division above and the one in `wall` round apart: at most a nanosecond or two)
        while m > 0 && self.wall(clamp(m - 1)) >= wall {
            m -= 1;
        }
        while m < i128::from(u64::MAX) && self.wall(clamp(m)) < wall {
            m += 1;
        }
        clamp(m)
    }

    /// The offset that makes the wall time at `mono` be `wall`, with this correction.
    pub fn offset_for(&self, wall: u64, mono: u64) -> i64 {
        let m = i128::from(mono);
        let o = i128::from(wall) - m - m * self.ppb() / BILLION;
        o.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64
    }
}

/// A monotonic deadline that stood for an absolute wall time under `old`, turned again under `new`: the conversion a step asks for.
pub fn reconvert(mono: u64, old: &Params, new: &Params) -> u64 {
    if mono == u64::MAX {
        return u64::MAX;
    }
    new.mono_of(old.wall(mono))
}

/// The page itself. Its layout is the shared memory's: four 8-byte words at its start.
#[repr(C)]
pub struct Page {
    /// Odd while the writer is between its two halves.
    seq: AtomicU64,
    generation: AtomicU64,
    offset: AtomicU64,
    ppb: AtomicU64,
}

impl Page {
    #[cfg(not(loom))]
    pub const fn new() -> Page {
        Page {
            seq: AtomicU64::new(0),
            generation: AtomicU64::new(0),
            offset: AtomicU64::new(0),
            ppb: AtomicU64::new(0),
        }
    }

    #[cfg(loom)]
    pub fn new() -> Page {
        Page {
            seq: AtomicU64::new(0),
            generation: AtomicU64::new(0),
            offset: AtomicU64::new(0),
            ppb: AtomicU64::new(0),
        }
    }

    /// Publish `p`. There is one writer (`clockd`).
    pub fn write(&self, p: Params) {
        let s = self.seq.load(Ordering::Relaxed) | 1;
        self.seq.store(s, Ordering::Relaxed);
        fence(Ordering::Release);
        self.generation.store(p.generation, Ordering::Relaxed);
        self.offset.store(p.offset as u64, Ordering::Relaxed);
        self.ppb.store(p.ppb as u64, Ordering::Relaxed);
        self.seq.store(s.wrapping_add(1), Ordering::Release);
    }

    /// One look: the page as one generation left it, or `None` if the writer was in the middle of it. A reader writes nothing.
    pub fn try_read(&self) -> Option<Params> {
        self.try_read_at().map(|(_, p)| p)
    }

    /// [`try_read`](Self::try_read) with the sequence count the reading was made at. It only grows, a restarted writer's too (it goes on from
    /// the page's), so it says which of two readings is the newer.
    pub fn try_read_at(&self) -> Option<(u64, Params)> {
        let before = self.seq.load(Ordering::Acquire);
        if before & 1 != 0 {
            return None;
        }
        let p = Params {
            generation: self.generation.load(Ordering::Relaxed),
            offset: self.offset.load(Ordering::Relaxed) as i64,
            ppb: self.ppb.load(Ordering::Relaxed) as i64,
        };
        fence(Ordering::Acquire);
        (self.seq.load(Ordering::Relaxed) == before).then_some((before, p))
    }
}

#[cfg(not(loom))]
impl Default for Page {
    fn default() -> Page {
        Page::new()
    }
}

/// The newest reading a program's threads have made of the page, for one that finds the writer in the middle: two copies, the one not in use
/// written by one thread at a time. Nobody waits: a thread that finds another one keeping does not keep.
pub struct Last {
    seen: [Page; 2],
    /// The one of the two that holds a whole reading.
    at: AtomicUsize,
    /// The sequence count of that reading.
    seq: AtomicU64,
    keeping: AtomicBool,
}

impl Last {
    #[cfg(not(loom))]
    pub const fn new() -> Last {
        Last {
            seen: [Page::new(), Page::new()],
            at: AtomicUsize::new(0),
            seq: AtomicU64::new(0),
            keeping: AtomicBool::new(false),
        }
    }

    #[cfg(loom)]
    pub fn new() -> Last {
        Last {
            seen: [Page::new(), Page::new()],
            at: AtomicUsize::new(0),
            seq: AtomicU64::new(0),
            keeping: AtomicBool::new(false),
        }
    }

    /// Keep `p`, read at sequence count `seq`, unless what is kept is as new: a thread that was held up after its reading does not put it
    /// over a newer one.
    pub fn keep(&self, seq: u64, p: Params) {
        // (Acquire: a thread that finds its reading already kept by another must also see the slot it went to)
        if seq <= self.seq.load(Ordering::Acquire) || self.keeping.swap(true, Ordering::Acquire) {
            return;
        }
        if seq > self.seq.load(Ordering::Relaxed) {
            let other = 1 - self.at.load(Ordering::Relaxed);
            self.seen[other].write(p);
            self.at.store(other, Ordering::Release);
            self.seq.store(seq, Ordering::Release);
        }
        self.keeping.store(false, Ordering::Release);
    }

    /// The kept reading (the unset clock before the first).
    pub fn get(&self) -> Params {
        // (the slot in use is rewritten only after the other has taken its place, so a few looks find a whole one)
        (0..100)
            .find_map(|_| {
                let at = self.at.load(Ordering::Acquire);
                // (a slot read under an index that has moved on may hold a reading not yet published: the next look would go back from it)
                let p = self.seen[at]
                    .try_read()
                    .filter(|_| self.at.load(Ordering::Relaxed) == at);
                if p.is_none() {
                    spin_loop();
                }
                p
            })
            .unwrap_or_default()
    }
}

#[cfg(not(loom))]
impl Default for Last {
    fn default() -> Last {
        Last::new()
    }
}
