//! The directory of job slots (KLIM1, OD407 (1)): the memory `kcore::job::Jobs` finds a job's record in with no lock, and the job's lock beside it.
//!
//! **Layout.** Slot `s` is in chunk `s / 64` (`kcore::job::JOB_CHUNK`), at index `s % 64`; a chunk is 64 [`KSlot`]s, each a `kcore::job::JobSlot` (the ledger's
//! record, the hot words, the head, the CPU accounting record, the take count) and the job's body under its own `Spin` of class `Job` (instance `s`). The top
//! array holds each chunk's address, stored once with `Release` by the pool's growth (under its growth lock, [`Class::SlotGrow`]: one writer at a time) and
//! read with `Acquire` by any hart; a chunk is never freed, so a reader's `&JobSlot` stays good for as long as the directory lives (the kernel's for ever).
//! This is the shape of [`crate::iodir`] and [`crate::famtab`]. A reader reaches a slot only through an index it holds a use of (JBO1's reader rule), and
//! a chunk is published before `take` can return one of its indices, so the slot it finds is initialised.
//!
//! **Free slots** are a [`SlotPool`] (`PoolConfig::KERNEL`: caches of 32, batches of 16, chunks of 64): a create takes its slot from the hart's own cache,
//! which refills from the shared list ([`Class::SlotList`]) once a batch; the growth that makes a chunk runs under [`Class::SlotGrow`] (an allocation of the
//! kernel's heap, charged to no job under it: the jobs that fill the chunk pay for it with the job object, `kcore::job::JOB_RECORD_BYTES`). No new lock class.
//! A slot comes back through [`JobDir::give`] only after the collector's unlink took it out of its parent's child list (`kcore::job::Jobs::unlink_pending`).
//!
//! **The ceiling** is the objects backstop (RAM / 4096: every job is an object), clamped to what the stock cells name (`kcore::job::JOB_SLOTS_MAX`) and
//! rounded down to whole chunks; it sizes the top array at boot (4 GiB of RAM is 2^20 slots and a 128 KiB array).

use crate::slotpool::{Links, PoolConfig, SlotPool, NIL};
use crate::{Class, Machine, Spin};
use alloc::boxed::Box;
use alloc::vec::Vec;
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use kcore::fmap::NoMem;
use kcore::job::{JobBody, JobDir, JobSlot, JOB_CHUNK, JOB_SLOTS_MAX};

/// One slot as the kernel keeps it: the record and the job's lock.
pub struct KSlot<M: Machine> {
    slot: JobSlot,
    body: Spin<JobBody, M>,
}

/// The directory (see the module comment).
pub struct Dir<M: Machine> {
    /// The chunks' addresses, 0 until made.
    top: Box<[AtomicUsize]>,
    /// The most slots: a whole number of chunks.
    cap: u32,
    /// The slots made so far (a whole number of chunks), raised after a chunk's address is stored.
    published: AtomicU32,
    /// The free slots. In a cell only so that `size_for` can give it a cache for each hart once their number is known (boot, one hart, `&mut`-like).
    pool: UnsafeCell<SlotPool<M>>,
}

// SAFETY: everything in the directory is an atomic, a `Spin`, or the pool (whose own contract is that its caches are touched by their harts alone and
// its list under its lock); the cell around the pool is written only by `size_for`, whose caller promises no other hart is running.
unsafe impl<M: Machine> Sync for Dir<M> {}
// SAFETY: the directory owns plain memory and locks; moving it moves them.
unsafe impl<M: Machine> Send for Dir<M> {}

/// The most slots a directory made for a ceiling of `ceiling` jobs has: below `JOB_SLOTS_MAX`, a whole number of chunks, at least one chunk.
pub const fn capacity_for(ceiling: u64) -> u32 {
    let c = if ceiling < JOB_SLOTS_MAX as u64 {
        ceiling as u32
    } else {
        JOB_SLOTS_MAX
    };
    let whole = (c / JOB_CHUNK).saturating_mul(JOB_CHUNK);
    if whole < JOB_CHUNK {
        JOB_CHUNK
    } else {
        whole
    }
}

impl<M: Machine> Dir<M> {
    /// A directory for at most `capacity_for(ceiling)` slots, no chunk made, caches for `harts` harts. `None` without memory (the top array).
    pub fn new(harts: usize, ceiling: u64) -> Option<Dir<M>> {
        let cap = capacity_for(ceiling);
        let n = (cap / JOB_CHUNK) as usize;
        let mut v = Vec::new();
        v.try_reserve_exact(n).ok()?;
        v.resize_with(n, || AtomicUsize::new(0));
        Some(Dir {
            top: v.into_boxed_slice(),
            cap,
            published: AtomicU32::new(0),
            pool: UnsafeCell::new(SlotPool::new(
                harts,
                PoolConfig {
                    chunk: JOB_CHUNK as usize,
                    ..PoolConfig::KERNEL
                },
            )),
        })
    }

    fn pool(&self) -> &SlotPool<M> {
        // SAFETY: the cell is written only by `size_for` (boot, no other hart running, no reference to the pool in use), so a shared reference is good here.
        unsafe { &*self.pool.get() }
    }

    /// Give the free slots a cache for each of `harts` harts (`smp::size_for`: the directory was made at boot, when the count was 1).
    ///
    /// # Safety
    /// No other hart is running and no other reference to the directory's pool is in use (boot, before the other harts start).
    pub unsafe fn size_for(&self, harts: usize) {
        // SAFETY: the caller's promise: this is the only reference to the pool.
        unsafe { &mut *self.pool.get() }.size_for(harts);
    }

    /// The chunks made (`debug_stat`'s look: a statistic).
    pub fn chunks(&self) -> usize {
        self.pool().chunks()
    }

    /// The slot's cell, if its chunk is made.
    fn kslot(&self, i: u32) -> Option<&KSlot<M>> {
        let at = self
            .top
            .get((i / JOB_CHUNK) as usize)?
            .load(Ordering::Acquire);
        if at == 0 {
            return None;
        }
        let k = (i % JOB_CHUNK) as usize;
        // SAFETY: `at` is the address of a chunk of `JOB_CHUNK` cells that `make_chunk` made from a boxed slice and leaked (never freed, never moved), stored
        // with `Release` after the cells were written and loaded here with `Acquire`; `k` is below `JOB_CHUNK`, so the cell is inside the chunk; the reference
        // is shared (`&`), and everything mutable in a cell is an atomic or behind its `Spin`.
        Some(unsafe { &*(at as *const KSlot<M>).add(k) })
    }

    /// Make chunk `n` (the pool's growth, under its growth lock: one at a time and in order).
    fn make_chunk(&self, n: usize) -> Result<(), NoMem> {
        let w = self.top.get(n).ok_or(NoMem)?;
        let first = (n as u32).saturating_mul(JOB_CHUNK);
        let mut v: Vec<KSlot<M>> = Vec::new();
        v.try_reserve_exact(JOB_CHUNK as usize).map_err(|_| NoMem)?;
        for k in 0..JOB_CHUNK {
            push_slot(&mut v, first.saturating_add(k));
        }
        // (leaked for good: a reader's reference outlives any section)
        let at = Box::into_raw(v.into_boxed_slice()) as *mut KSlot<M> as usize;
        w.store(at, Ordering::Release);
        self.published
            .store(first.saturating_add(JOB_CHUNK), Ordering::Release);
        Ok(())
    }
}

/// A slot at the end of `v` (a frame of its own: a slot is about a kilobyte, KT13).
#[inline(never)]
fn push_slot<M: Machine>(v: &mut Vec<KSlot<M>>, index: u32) {
    v.push(KSlot {
        slot: JobSlot::new(),
        body: Spin::new(Class::Job, index, JobBody::new()),
    });
}

impl<M: Machine> Links for Dir<M> {
    fn next(&self, i: u32) -> u32 {
        self.kslot(i)
            .map_or(NIL, |s| s.slot.link().load(Ordering::Relaxed))
    }

    fn set_next(&self, i: u32, next: u32) {
        if let Some(s) = self.kslot(i) {
            s.slot.link().store(next, Ordering::Relaxed);
        }
    }
}

impl<M: Machine> JobDir for Dir<M> {
    fn slot(&self, i: u32) -> Option<&JobSlot> {
        self.kslot(i).map(|s| &s.slot)
    }

    fn take(&self) -> Option<u32> {
        // (a chunk past the ceiling is refused by the top array's length: `make_chunk` finds no word for it)
        self.pool().take(self, |n| self.make_chunk(n))
    }

    fn give(&self, i: u32) {
        self.pool().give(self, i);
    }

    fn published(&self) -> u32 {
        self.published.load(Ordering::Acquire)
    }

    fn capacity(&self) -> u32 {
        self.cap
    }

    fn locks(&self, i: u32, f: &mut dyn FnMut(&mut JobBody)) {
        let Some(s) = self.kslot(i) else { return };
        s.slot.note_take();
        let mut g = s.body.lock();
        f(&mut g);
    }
}
