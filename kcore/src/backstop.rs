//! An exact system-wide ceiling with a per-hart stock (OLF1, obj0-lifecycle; LA6 P1, P4; owner answer 7).
//!
//! `used` counts the units that are out: live ones and the ones a hart holds in its stock. It never passes `limit` (every add is a
//! compare-and-swap that refuses). A hart takes from its own stock first, then reserves a batch, then one unit, and only when that fails takes
//! every hart's stock back (an atomic swap per hart, from any hart, no interrupt) and tries once more: a refusal means the exact count is at the
//! limit. (A hart that has added a batch to `used` and not yet stored it in its stock holds units no drain can see; another hart's reservation at
//! the limit in that instant is refused. Only a reservation that runs beside another at the limit can meet this.)
//!
//! Negative control: `fault-backstop-no-drain` refuses without the drain (`backstop_model` must fail).

use crate::sync::{AtomicU32, AtomicU64, Ordering};
use alloc::boxed::Box;
use alloc::vec::Vec;

/// One hart's stock, alone on its line.
#[repr(align(64))]
struct Stock(AtomicU32);

pub struct Backstop {
    limit: u64,
    used: AtomicU64,
    /// The most a stock holds, and the size of a refill.
    cap: u32,
    stocks: Box<[Stock]>,
}

impl Backstop {
    /// A ceiling of `limit` units over `harts` harts, refilled `batch` at a time: a refill (and a stock) is at most `max(1, limit / (8 * harts))`.
    #[must_use]
    pub fn new(limit: u64, batch: u32, harts: usize) -> Backstop {
        let harts = harts.max(1);
        let share = limit
            .checked_div(8u64.saturating_mul(harts as u64))
            .unwrap_or(0)
            .max(1);
        let cap = u32::try_from(share).unwrap_or(u32::MAX).min(batch.max(1));
        let mut stocks = Vec::new();
        stocks.reserve_exact(harts);
        for _ in 0..harts {
            stocks.push(Stock(AtomicU32::new(0)));
        }
        Backstop {
            limit,
            used: AtomicU64::new(0),
            cap,
            stocks: stocks.into_boxed_slice(),
        }
    }

    #[must_use]
    pub fn limit(&self) -> u64 {
        self.limit
    }

    fn stock(&self, hart: usize) -> Option<&AtomicU32> {
        self.stocks
            .get(hart.checked_rem(self.stocks.len()).unwrap_or(0))
            .map(|s| &s.0)
    }

    /// Add `n` to `used` unless that passes the limit.
    fn add(&self, n: u64) -> bool {
        let mut cur = self.used.load(Ordering::Relaxed);
        loop {
            let new = cur.saturating_add(n);
            if new > self.limit {
                return false;
            }
            match self
                .used
                .compare_exchange(cur, new, Ordering::AcqRel, Ordering::Relaxed)
            {
                Ok(_) => return true,
                Err(now) => cur = now,
            }
        }
    }

    /// One unit for hart `hart`: false at the limit.
    #[must_use]
    pub fn reserve(&self, hart: usize) -> bool {
        if let Some(s) = self.stock(hart) {
            let mut cur = s.load(Ordering::Relaxed);
            while cur > 0 {
                match s.compare_exchange(
                    cur,
                    cur.saturating_sub(1),
                    Ordering::AcqRel,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => return true,
                    Err(now) => cur = now,
                }
            }
            if self.cap > 1 && self.add(u64::from(self.cap)) {
                s.fetch_add(self.cap.saturating_sub(1), Ordering::AcqRel);
                return true;
            }
        }
        if self.add(1) {
            return true;
        }
        if cfg!(feature = "fault-backstop-no-drain") {
            return false;
        }
        self.drain();
        self.add(1)
    }

    /// Give one unit back on hart `hart`: to its stock up to the cap, else off `used`.
    pub fn release(&self, hart: usize) {
        if let Some(s) = self.stock(hart) {
            let mut cur = s.load(Ordering::Relaxed);
            while cur < self.cap {
                match s.compare_exchange(
                    cur,
                    cur.saturating_add(1),
                    Ordering::AcqRel,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => return,
                    Err(now) => cur = now,
                }
            }
        }
        self.used.fetch_sub(1, Ordering::AcqRel);
    }

    /// Take every hart's stock back.
    pub fn drain(&self) {
        for s in &self.stocks {
            let n = s.0.swap(0, Ordering::AcqRel);
            if n > 0 {
                self.used.fetch_sub(u64::from(n), Ordering::AcqRel);
            }
        }
    }

    /// The units out: the live ones and the stocked ones (never above the limit).
    #[must_use]
    pub fn reserved(&self) -> u64 {
        self.used.load(Ordering::Acquire)
    }

    /// The units in the stocks (a sum of loads: exact only while nothing moves).
    #[must_use]
    pub fn stocked(&self) -> u64 {
        self.stocks
            .iter()
            .map(|s| u64::from(s.0.load(Ordering::Acquire)))
            .sum()
    }
}
