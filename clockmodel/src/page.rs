//! The wall-clock page (FS-SPEC, the amendment of 2026-12-20 (second), section 7; SGN5): `{generation, offset, frequency correction}` under a
//! sequence count, written by `clockd` alone and read by every program with no system call, and the conversions between the monotonic clock and
//! the wall clock that such a reading gives. A page of zeros is a clock that has not been set: the wall clock is the monotonic one.
//!
//! Wall time = monotonic + offset + monotonic * correction / 10^9. Time goes back only at a step, which is a new generation.

#[cfg(not(loom))]
use core::hint::spin_loop;
#[cfg(not(loom))]
use core::sync::atomic::{fence, AtomicU64, Ordering};
#[cfg(loom)]
use loom::hint::spin_loop;
#[cfg(loom)]
use loom::sync::atomic::{fence, AtomicU64, Ordering};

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
        // (every time has reached 0; and with a negative offset the walk down below would take a step for each nanosecond of it)
        if wall == 0 {
            return 0;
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

/// One copy of the parameters in the page.
#[repr(C)]
struct Slot {
    generation: AtomicU64,
    offset: AtomicU64,
    ppb: AtomicU64,
}

impl Slot {
    #[cfg(not(loom))]
    const fn new() -> Slot {
        Slot {
            generation: AtomicU64::new(0),
            offset: AtomicU64::new(0),
            ppb: AtomicU64::new(0),
        }
    }

    #[cfg(loom)]
    fn new() -> Slot {
        Slot {
            generation: AtomicU64::new(0),
            offset: AtomicU64::new(0),
            ppb: AtomicU64::new(0),
        }
    }
}

/// The page itself. Its layout is the shared memory's: the sequence count and two copies of the parameters at its start. The count's low bit
/// says which copy is the published one; the writer fills the other and then publishes it by counting up. So there is a whole reading to be had
/// whatever the writer is doing, one that was stopped or died half way through included, and a reader keeps nothing of its own.
#[repr(C)]
pub struct Page {
    seq: AtomicU64,
    slots: [Slot; 2],
}

impl Page {
    #[cfg(not(loom))]
    pub const fn new() -> Page {
        Page {
            seq: AtomicU64::new(0),
            slots: [Slot::new(), Slot::new()],
        }
    }

    #[cfg(loom)]
    pub fn new() -> Page {
        Page {
            seq: AtomicU64::new(0),
            slots: [Slot::new(), Slot::new()],
        }
    }

    /// Publish `p`. There is one writer (`clockd`).
    pub fn write(&self, p: Params) {
        let next = self.fill(p);
        self.seq.store(next, Ordering::Release);
    }

    /// Put `p` in the copy that is not published, and say the count that publishes it.
    fn fill(&self, p: Params) -> u64 {
        let next = self.seq.load(Ordering::Relaxed).wrapping_add(1);
        let slot = &self.slots[(next & 1) as usize];
        // (a reader that sees any of these stores also sees that the count has left the one it read this copy under)
        fence(Ordering::Release);
        slot.generation.store(p.generation, Ordering::Relaxed);
        slot.offset.store(p.offset as u64, Ordering::Relaxed);
        slot.ppb.store(p.ppb as u64, Ordering::Relaxed);
        next
    }

    /// [`Page::read`] with the count the reading was published under: a later publication has a greater one.
    pub fn read_versioned(&self) -> (Params, u64) {
        loop {
            if let Some(p) = self.try_read_versioned() {
                return p;
            }
            spin_loop();
        }
    }

    /// One look: the published reading, or `None` if the writer published another during the look. A reader writes nothing.
    pub fn try_read(&self) -> Option<Params> {
        self.try_read_versioned().map(|(p, _)| p)
    }

    fn try_read_versioned(&self) -> Option<(Params, u64)> {
        let before = self.seq.load(Ordering::Acquire);
        let slot = &self.slots[(before & 1) as usize];
        let p = Params {
            generation: slot.generation.load(Ordering::Relaxed),
            offset: slot.offset.load(Ordering::Relaxed) as i64,
            ppb: slot.ppb.load(Ordering::Relaxed) as i64,
        };
        fence(Ordering::Acquire);
        (self.seq.load(Ordering::Relaxed) == before).then_some((p, before))
    }

    /// The published reading. It looks again only when the writer published during the look, so it waits for nobody: a writer that is stopped
    /// or dead costs it nothing.
    pub fn read(&self) -> Params {
        loop {
            if let Some(p) = self.try_read() {
                return p;
            }
            spin_loop();
        }
    }
}

#[cfg(not(loom))]
impl Default for Page {
    fn default() -> Page {
        Page::new()
    }
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;

    fn params(g: u64) -> Params {
        Params {
            generation: g,
            offset: g as i64,
            ppb: 0,
        }
    }

    #[test]
    fn a_writer_that_stops_half_way_leaves_the_last_reading() {
        let page = Page::new();
        assert_eq!(page.read(), Params::default());
        for g in 1..4 {
            page.write(params(g));
            // filled and never published: the writer died
            page.fill(params(g + 100));
            assert_eq!(page.try_read(), Some(params(g)));
        }
        // and a restarted writer goes on from the page
        page.write(params(9));
        assert_eq!(page.read(), params(9));
    }
}
