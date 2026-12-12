//! A lock-free stack of the free slots of a fixed array (OLF1: the pool of address-space cells): the scheme of the process clocks' free list
//! (`cpuclock::ClockTable`). The head word holds the top slot in its low 32 bits and a count of changes in its high 32, so a pop whose view of the
//! top went stale (taken and put back meanwhile) fails its swap and starts again.

use crate::sync::{AtomicU32, AtomicU64, Ordering};
use alloc::boxed::Box;
use alloc::vec::Vec;

const NONE: u32 = u32::MAX;

#[derive(Debug)]
pub struct IndexStack {
    head: AtomicU64,
    next: Box<[AtomicU32]>,
}

fn word(top: u32, changes: u64) -> u64 {
    u64::from(top) | (changes << 32)
}

impl IndexStack {
    /// The slots `0..n`, all free (slot 0 on top). `None` without memory, or if `n` does not fit.
    #[must_use]
    pub fn try_full(n: usize) -> Option<IndexStack> {
        let n32 = u32::try_from(n).ok().filter(|&n| n < NONE)?;
        let mut next = Vec::new();
        next.try_reserve_exact(n).ok()?;
        for i in 0..n32 {
            let after = i.saturating_add(1);
            next.push(AtomicU32::new(if after == n32 { NONE } else { after }));
        }
        Some(IndexStack {
            head: AtomicU64::new(word(if n32 == 0 { NONE } else { 0 }, 0)),
            next: next.into_boxed_slice(),
        })
    }

    #[must_use]
    pub fn pop(&self) -> Option<u32> {
        let mut head = self.head.load(Ordering::Acquire);
        loop {
            let top = head as u32;
            if top == NONE {
                return None;
            }
            let below = self.next.get(top as usize)?.load(Ordering::Relaxed);
            let new = word(below, (head >> 32).wrapping_add(1));
            match self
                .head
                .compare_exchange(head, new, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => return Some(top),
                Err(now) => head = now,
            }
        }
    }

    /// Put slot `i` back: it was popped, by the caller.
    pub fn push(&self, i: u32) {
        let Some(link) = self.next.get(i as usize) else {
            return;
        };
        let mut head = self.head.load(Ordering::Relaxed);
        loop {
            link.store(head as u32, Ordering::Relaxed);
            let new = word(i, (head >> 32).wrapping_add(1));
            match self
                .head
                .compare_exchange(head, new, Ordering::AcqRel, Ordering::Relaxed)
            {
                Ok(_) => return,
                Err(now) => head = now,
            }
        }
    }
}
