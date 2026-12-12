//! An exact system-wide ceiling with a per-hart stock (OLF1, obj0-lifecycle; LA6 P1, P4; owner answer 7).
//!
//! `used` counts the units that are out: live ones and the ones a hart holds in its stock. It never passes the limit (every add is a
//! compare-and-swap that refuses). A hart takes from its own stock first, then reserves a batch, then one unit, and only when that fails takes
//! every hart's stock back (a compare-and-swap per hart, from any hart, no interrupt) and tries again.
//!
//! **A refusal means the exact count is at the limit** (owner answer 7). Each hart's stock is one word, `version | pending | count`: a refill marks
//! itself pending before it adds its batch to `used` and clears the mark in the step that stocks the batch, and every change moves the version. A
//! refusal is given only after one pass saw every stock empty with no refill pending, then `used` at the limit, then every version unchanged: at the
//! instant `used` was read, no unit was in a stock or on its way to one. Otherwise it drains and tries again (somebody moved: lock-free).
//!
//! The limit is the caller's, passed to each call (it is a tunable of the machine's, `kcore::limits::Backstops`, which test builds lower).
//!
//! Negative control: `fault-backstop-no-drain` refuses without the drain (`backstop_model` must fail).

use crate::sync::{spin_loop, AtomicU64, Ordering};
use alloc::boxed::Box;
use alloc::vec::Vec;

/// One hart's stock, alone on its line: the count in the low 24 bits, the refills and drains in flight in the next 8, the version above.
#[repr(align(64))]
struct Stock(AtomicU64);

const COUNT: u64 = 0x00ff_ffff;
const PENDING_ONE: u64 = 1 << 24;
const PENDING: u64 = 0xff << 24;
const VERSION_ONE: u64 = 1 << 32;

pub struct Backstop {
    used: AtomicU64,
    /// The most a stock holds, and the size of a refill.
    batch: u32,
    stocks: Box<[Stock]>,
}

impl Backstop {
    /// A ceiling over `harts` harts, refilled `batch` at a time: a refill (and a stock) is at most `max(1, limit / (8 * harts))`.
    #[must_use]
    pub fn new(batch: u32, harts: usize) -> Backstop {
        let harts = harts.max(1);
        let mut stocks = Vec::new();
        stocks.reserve_exact(harts);
        for _ in 0..harts {
            stocks.push(Stock(AtomicU64::new(0)));
        }
        Backstop {
            used: AtomicU64::new(0),
            batch: batch.clamp(1, 1 << 16),
            stocks: stocks.into_boxed_slice(),
        }
    }

    fn cap(&self, limit: u64) -> u64 {
        let share = limit
            .checked_div(8u64.saturating_mul(self.stocks.len() as u64))
            .unwrap_or(0)
            .max(1);
        share.min(u64::from(self.batch))
    }

    fn stock(&self, hart: usize) -> Option<&AtomicU64> {
        self.stocks
            .get(hart.checked_rem(self.stocks.len()).unwrap_or(0))
            .map(|s| &s.0)
    }

    /// Add `n` to `used` unless that passes `limit`.
    fn add(&self, n: u64, limit: u64) -> bool {
        let mut cur = self.used.load(Ordering::SeqCst);
        loop {
            let new = cur.saturating_add(n);
            if new > limit {
                return false;
            }
            match self
                .used
                .compare_exchange(cur, new, Ordering::SeqCst, Ordering::SeqCst)
            {
                Ok(_) => return true,
                Err(now) => cur = now,
            }
        }
    }

    /// Change a stock word: `f` gives the new count and pending bits, or `None` to leave it. The version moves. The old word, if changed.
    fn update(s: &AtomicU64, f: impl Fn(u64) -> Option<u64>) -> Option<u64> {
        let mut cur = s.load(Ordering::SeqCst);
        loop {
            let low = f(cur)?;
            let new = (cur & !(VERSION_ONE - 1)).wrapping_add(VERSION_ONE) | low;
            match s.compare_exchange(cur, new, Ordering::SeqCst, Ordering::SeqCst) {
                Ok(_) => return Some(cur),
                Err(now) => cur = now,
            }
        }
    }

    /// A batch of `cap` for the stock `s`: one unit to the caller and the rest stocked. False if `used` has no room for the batch.
    fn refill(&self, s: &AtomicU64, cap: u64, limit: u64) -> bool {
        const LOW: u64 = VERSION_ONE - 1;
        let marked = Self::update(s, |w| {
            (w & PENDING != PENDING).then(|| (w & LOW).wrapping_add(PENDING_ONE))
        });
        if marked.is_none() {
            return false;
        }
        let got = self.add(cap, limit);
        let more = if got { cap.saturating_sub(1) } else { 0 };
        let _ = Self::update(s, |w| {
            Some((w & LOW).wrapping_sub(PENDING_ONE).wrapping_add(more))
        });
        got
    }

    /// One unit for hart `hart` under the ceiling `limit`: false only when the units out are at it.
    #[must_use]
    pub fn reserve(&self, hart: usize, limit: u64) -> bool {
        const LOW: u64 = VERSION_ONE - 1;
        if let Some(s) = self.stock(hart) {
            if Self::update(s, |w| (w & COUNT > 0).then(|| (w & LOW).wrapping_sub(1))).is_some() {
                return true;
            }
            let cap = self.cap(limit);
            if cap > 1 && self.refill(s, cap, limit) {
                return true;
            }
        }
        loop {
            if self.add(1, limit) {
                return true;
            }
            if cfg!(feature = "fault-backstop-no-drain") {
                return false;
            }
            self.drain();
            if self.add(1, limit) {
                return true;
            }
            if self.full(limit) {
                return false;
            }
            spin_loop();
        }
    }

    /// Were the units out at `limit`, with none stocked and none on its way to a stock, at one instant?
    fn full(&self, limit: u64) -> bool {
        let mut before = 0u64;
        for s in &self.stocks {
            let w = s.0.load(Ordering::SeqCst);
            if w & (COUNT | PENDING) != 0 {
                return false;
            }
            before = before.wrapping_add(w >> 32);
        }
        if self.used.load(Ordering::SeqCst) < limit {
            return false;
        }
        // (versions only move up, so an equal sum means no stock changed in between)
        let after = self.stocks.iter().fold(0u64, |a, s| {
            a.wrapping_add(s.0.load(Ordering::SeqCst) >> 32)
        });
        before == after
    }

    /// Give one unit back on hart `hart`: to its stock up to the cap, else off `used`.
    pub fn release(&self, hart: usize, limit: u64) {
        const LOW: u64 = VERSION_ONE - 1;
        let cap = self.cap(limit);
        let stocked = self.stock(hart).is_some_and(|s| {
            Self::update(s, |w| (w & COUNT < cap).then(|| (w & LOW).wrapping_add(1))).is_some()
        });
        if !stocked {
            self.used.fetch_sub(1, Ordering::SeqCst);
        }
    }

    /// Take every hart's stock back. Between the update that empties a stock and the subtraction from `used` the units are in neither place, so the
    /// stock is marked in flight for that stretch, as a refill marks it: [`Backstop::full`] does not count it as settled.
    pub fn drain(&self) {
        const LOW: u64 = VERSION_ONE - 1;
        for s in &self.stocks {
            let old = Self::update(&s.0, |w| {
                (w & COUNT != 0 && w & PENDING != PENDING)
                    .then(|| (w & PENDING).wrapping_add(PENDING_ONE))
            });
            if let Some(w) = old {
                self.used.fetch_sub(w & COUNT, Ordering::SeqCst);
                let _ = Self::update(&s.0, |w| Some((w & LOW).wrapping_sub(PENDING_ONE)));
            }
        }
    }

    /// The units out: the live ones and the stocked ones (never above the limit it was reserved under).
    #[must_use]
    pub fn reserved(&self) -> u64 {
        self.used.load(Ordering::SeqCst)
    }

    /// The units in the stocks (a sum of loads: exact only while nothing moves).
    #[must_use]
    pub fn stocked(&self) -> u64 {
        self.stocks
            .iter()
            .map(|s| s.0.load(Ordering::SeqCst) & COUNT)
            .sum()
    }
}
