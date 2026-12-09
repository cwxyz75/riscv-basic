//! The pool of free object slots (OSP5, OD316; SCHED-SMP-SPEC amendment of 2026-12-06 (e), exception 1): where a create takes a slot index and a
//! destroy gives one back, with no lock on the common path.
//!
//! **Per-hart caches.** Each hart keeps a small stack of free slot indices (at most [`PoolConfig::cache`]); a take pops it and a give pushes it, with
//! the hart's interrupts off for the touch (so a handler on the hart never finds it half changed, and the thread cannot move to another hart in the
//! middle). Only hart `h` touches cache `h`.
//!
//! **The shared list.** An empty cache refills [`PoolConfig::batch`] indices from the shared list in one take of its lock ([`Class::SlotList`]); a full
//! one drains its **oldest** `batch` indices to it in one take. So on one hart the pool hands slots back last-freed-first, as the registry's single
//! free list did. The list is linked through a word per slot ([`Links`]: the kernel keeps it in the slot's own cell), so it never needs room: nothing
//! is allocated under its lock, which is a leaf.
//!
//! **Growth.** A take that finds its cache and the list empty grows the table by one chunk ([`PoolConfig::chunk`] slots) under the growth lock
//! ([`Class::SlotGrow`]), taken once per chunk: the caller's `make` builds the chunk's cells (an allocation, under the growth lock, before the chunk is
//! counted), the first slot of the chunk is the caller's and the rest go on the list. Two harts that find the list empty at once each grow a chunk
//! (no look again under the growth lock), so every take of the growth lock that succeeds makes exactly one chunk.
//!
//! **Who pays for a chunk** (KERNEL-V1-SPEC 4.7 and its amendment of 2026-11-30 (3)): a cell that holds an object is the object's body, charged to the
//! object's job at its size class with the object and credited when it is destroyed (`kcore::ipc::OBJECT_BYTES` covers the whole cell: the kernel checks
//! it at build time, `tests/objcells.rs` on the host); a free cell is the kernel heap's room, the kernel's own charge against the commit (`Own::Heap`:
//! the chunk is an allocation of the heap, paid from its charged headroom or refused, NO_MEMORY, never taken unpaid), for the table's lifetime (a chunk
//! is never freed). A job's creations can grow the table only as far as its live objects, each of which it pays for.
//!
//! **Reuse through the epoch.** A slot that held an object is not given back at once: [`SlotPool::retire`] passes it to the caller's epoch retire,
//! which gives it to [`SlotPool::give`] on the hart that reclaims it, two epochs later (the kernel: `kdomain`'s slot sink). A slot that was taken and
//! never published (a create that gave up) needs no epoch and is given back at once.
//!
//! The model checks are `klock/tests/slot_pool_concurrency.rs` (loom and shuttle; negative controls `fault-slot-reuse-no-epoch`,
//! `fault-slot-list-unlocked` and `fault-slot-drain-unlocked`).

use crate::{Class, Machine, Spin};
use alloc::boxed::Box;
use alloc::vec::Vec;
use core::cell::UnsafeCell;
use kcore::sync::{AtomicUsize, Ordering};

/// The end of the shared list (no slot has this index: the pool never grows past it).
pub const NIL: u32 = u32::MAX;

/// The words the shared list is linked through: one per slot, read and written only under the list's lock (and, for a chunk not on the list yet, by
/// the hart that grew it, before it puts the chunk there).
pub trait Links {
    /// The slot after `i` on the list ([`NIL`] for none).
    fn next(&self, i: u32) -> u32;
    /// Link `next` after `i`.
    fn set_next(&self, i: u32, next: u32);
}

/// The pool's sizes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PoolConfig {
    /// Indices a hart's cache holds at most.
    pub cache: usize,
    /// Indices moved between a cache and the list in one take of the list's lock (at least 1, at most `cache`).
    pub batch: usize,
    /// Slots one growth makes (the kernel: one block of `objcells::SpinCells`, `objcells::BLOCK`).
    pub chunk: usize,
}

impl PoolConfig {
    /// The kernel's: a cache of 32 and batches of 16 (as the frame caches, `kcore::fcache`), chunks of 64 slots (one block of cells).
    pub const KERNEL: PoolConfig = PoolConfig {
        cache: 32,
        batch: 16,
        chunk: 64,
    };
}

/// The shared list: its first slot and its length.
struct List {
    head: u32,
    len: usize,
}

/// One hart's cache (a cache line of its own: harts write their own caches all the time).
#[repr(align(64))]
struct HartCache(UnsafeCell<Vec<u32>>);

/// The pool (see the module comment).
pub struct SlotPool<M: Machine> {
    cfg: PoolConfig,
    caches: Box<[HartCache]>,
    list: Spin<List, M>,
    grow: Spin<(), M>,
    /// Chunks made so far (written under the growth lock with `Release`, after the chunk's cells exist).
    chunks: AtomicUsize,
    /// Drains made so far (a statistic).
    drains: AtomicUsize,
}

// SAFETY: the caches are the only part that is not a lock or an atomic; cache `h` is touched only by hart `h` with its interrupts off
// (`with_cache`), or through `&mut self`.
unsafe impl<M: Machine> Sync for SlotPool<M> {}
// SAFETY: the pool owns plain indices; moving it moves them.
unsafe impl<M: Machine> Send for SlotPool<M> {}

impl<M: Machine> SlotPool<M> {
    /// An empty pool (no chunk) for `harts` harts (at least one; a hart at or past `harts` takes and gives through the list directly).
    pub fn new(harts: usize, cfg: PoolConfig) -> SlotPool<M> {
        let cfg = PoolConfig {
            cache: cfg.cache.max(1),
            batch: cfg.batch.clamp(1, cfg.cache.max(1)),
            chunk: cfg.chunk.max(1),
        };
        let caches = (0..harts.max(1))
            .map(|_| HartCache(UnsafeCell::new(Vec::with_capacity(cfg.cache))))
            .collect();
        SlotPool {
            cfg,
            caches,
            list: Spin::new(Class::SlotList, 0, List { head: NIL, len: 0 }),
            grow: Spin::new(Class::SlotGrow, 0, ()),
            chunks: AtomicUsize::new(0),
            drains: AtomicUsize::new(0),
        }
    }

    /// Make caches for `harts` harts in all (at least the ones there are): a table made at boot before the machine's hart count was known (the kernel's
    /// families', `kmem::init`) is sized here once it is. The caches there are kept as they are, the new ones are empty. `&mut self`: no hart is using the pool.
    pub fn size_for(&mut self, harts: usize) {
        let mut v = core::mem::take(&mut self.caches).into_vec();
        let cache = self.cfg.cache;
        while v.len() < harts {
            v.push(HartCache(UnsafeCell::new(Vec::with_capacity(cache))));
        }
        self.caches = v.into_boxed_slice();
    }

    /// The caches there are (one per hart the pool was made or sized for).
    pub fn harts(&self) -> usize {
        self.caches.len()
    }

    /// The sizes in force.
    pub fn config(&self) -> PoolConfig {
        self.cfg
    }

    /// Chunks made so far (machine-wide; `debug_stat` 342).
    pub fn chunks(&self) -> usize {
        self.chunks.load(Ordering::Acquire)
    }

    /// Run `f` on this hart's cache, interrupts off; `None` (and `f` not run) for a hart the pool has no cache for.
    fn with_cache<R>(&self, f: impl FnOnce(&mut Vec<u32>) -> R) -> Option<R> {
        let was = M::irq_save();
        let r = self.caches.get(M::hart()).map(|c| {
            // SAFETY: cache `h` is reached only here, by hart `h` (`M::hart()`, which cannot change while interrupts are off: the thread is not
            // moved), with interrupts off for the length of `f` (no handler on this hart runs `f` again inside it), and `f` does not re-enter
            // `with_cache` (refill and drain take only the list's lock); `&mut self` reaches the caches only when no hart can. So this is the only
            // reference to the vector while it lives.
            let v = unsafe { &mut *c.0.get() };
            f(v)
        });
        M::irq_restore(was);
        r
    }

    /// A free slot: from this hart's cache, refilled from the list when empty, or the first slot of a chunk grown now when the list is empty too.
    /// `make(n)` builds chunk `n`'s cells (called under the growth lock; `Err` leaves nothing changed). `None` only when the growth failed.
    pub fn take<L: Links + ?Sized>(
        &self,
        links: &L,
        make: impl FnOnce(usize) -> Result<(), kcore::fmap::NoMem>,
    ) -> Option<u32> {
        let got = self.with_cache(|c| {
            if c.is_empty() {
                M::refill_begin();
                self.refill(links, c);
                M::refill_end();
            }
            c.pop()
        });
        match got {
            Some(Some(i)) => return Some(i),
            Some(None) => {}
            None => {
                if let Some(i) = self.pop_list(links) {
                    return Some(i);
                }
            }
        }
        self.grow_one(links, make)
    }

    /// Give back a free slot that no reader can hold (never published, or reclaimed through the epoch): to this hart's cache, which drains a batch to
    /// the list first when full.
    pub fn give<L: Links + ?Sized>(&self, links: &L, i: u32) {
        let cached = self.with_cache(|c| {
            if c.len() >= self.cfg.cache {
                M::refill_begin();
                self.drain(links, c);
                M::refill_end();
            }
            // (below `cache` now: within the capacity made at construction, no allocation)
            c.push(i);
        });
        if cached.is_none() {
            self.push_list(links, i);
        }
    }

    /// A slot whose object is gone: `epoch(i)` retires it (true: it will come back through [`SlotPool::give`] when no reader can hold it); a slot the
    /// epoch did not take (`false`: no epoch domain, one thread of control) is given back at once.
    pub fn retire<L: Links + ?Sized>(&self, links: &L, i: u32, epoch: impl FnOnce(u32) -> bool) {
        // (the negative control `fault-slot-reuse-no-epoch`: a freed slot goes straight back to the cache, and the next take on the hart reuses it
        // under a reader that still holds the old object: `tests/slot_pool_concurrency.rs` must fail)
        if cfg!(feature = "fault-slot-reuse-no-epoch") || !epoch(i) {
            self.give(links, i);
        }
    }

    /// Refill the (empty) cache `c` with up to a batch from the list, in one take of its lock: the list's first slot is the cache's top.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: `got` counts slots taken off the list, at most its length
    fn refill<L: Links + ?Sized>(&self, links: &L, c: &mut Vec<u32>) {
        if cfg!(feature = "fault-slot-list-unlocked") {
            // the negative control: the list is read under one take and cut under a second, so a drain or another refill between the two is lost
            // or handed out twice
            let (at, got) = {
                let l = self.list.lock();
                self.walk(links, l.head, c)
            };
            let mut l = self.list.lock();
            l.head = at;
            l.len = l.len.saturating_sub(got);
        } else {
            let mut l = self.list.lock();
            let (at, got) = self.walk(links, l.head, c);
            l.head = at;
            l.len -= got;
        }
        c.reverse();
    }

    /// Push up to a batch of the list, from `head`, onto `c`: where the list goes on, and how many were pushed.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: `got` < batch
    fn walk<L: Links + ?Sized>(&self, links: &L, head: u32, c: &mut Vec<u32>) -> (u32, usize) {
        let (mut at, mut got) = (head, 0usize);
        while got < self.cfg.batch && at != NIL {
            c.push(at);
            at = links.next(at);
            got += 1;
        }
        (at, got)
    }

    /// Drain the oldest batch of the (full) cache `c` to the list, in one take of its lock.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: the list's length counts slots, below u32::MAX
    fn drain<L: Links + ?Sized>(&self, links: &L, c: &mut Vec<u32>) {
        let n = self.cfg.batch.min(c.len());
        if cfg!(feature = "fault-slot-drain-unlocked") {
            // the negative control: the head is read under one take and the batch linked in under a second, so a refill between the two hands out
            // the old head and the list keeps it too
            let mut head = self.list.lock().head;
            for &x in c.iter().take(n) {
                links.set_next(x, head);
                head = x;
            }
            let mut l = self.list.lock();
            l.head = head;
            l.len += n;
        } else {
            let mut l = self.list.lock();
            for &x in c.iter().take(n) {
                links.set_next(x, l.head);
                l.head = x;
                l.len += 1;
            }
        }
        self.drains.fetch_add(1, Ordering::Relaxed);
        c.drain(..n);
    }

    /// Drains made so far (a cache's batch to the list; the model checks count them).
    pub fn drains(&self) -> usize {
        self.drains.load(Ordering::Relaxed)
    }

    /// One slot off the list (a hart with no cache).
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: the list holds `head`, so its length is at least 1
    fn pop_list<L: Links + ?Sized>(&self, links: &L) -> Option<u32> {
        let mut l = self.list.lock();
        if l.head == NIL {
            return None;
        }
        let i = l.head;
        l.head = links.next(i);
        l.len -= 1;
        Some(i)
    }

    /// One slot onto the list (a hart with no cache).
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: the list's length counts slots, below u32::MAX
    fn push_list<L: Links + ?Sized>(&self, links: &L, i: u32) {
        let mut l = self.list.lock();
        links.set_next(i, l.head);
        l.head = i;
        l.len += 1;
    }

    /// Grow the table by one chunk under the growth lock: the chunk's first slot is the caller's, the others go on the list.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: `end` is checked below NIL, so every index and sum below fits
    fn grow_one<L: Links + ?Sized>(
        &self,
        links: &L,
        make: impl FnOnce(usize) -> Result<(), kcore::fmap::NoMem>,
    ) -> Option<u32> {
        let _g = self.grow.lock();
        let n = self.chunks.load(Ordering::Relaxed); // (written only under the growth lock, which this hart holds)
        let base = n.checked_mul(self.cfg.chunk)?;
        let end = base.checked_add(self.cfg.chunk)?;
        if end > NIL as usize {
            return None;
        }
        make(n).ok()?;
        // (the chunk's slots after the first, linked in order while only this hart knows them: the list will hand them out lowest first)
        for k in base.saturating_add(1)..end.saturating_sub(1) {
            links.set_next(k as u32, (k + 1) as u32);
        }
        self.chunks.store(n + 1, Ordering::Release);
        if self.cfg.chunk > 1 {
            let mut l = self.list.lock();
            links.set_next((end - 1) as u32, l.head);
            l.head = (base + 1) as u32;
            l.len += self.cfg.chunk - 1;
        }
        Some(base as u32)
    }

    /// Every free slot the pool holds, in the caches and on the list (`&mut self`: no hart is using the pool; a test's end, an audit).
    pub fn free_slots<L: Links + ?Sized>(&mut self, links: &L) -> Vec<u32> {
        let mut out = Vec::new();
        for c in self.caches.iter_mut() {
            out.extend_from_slice(c.0.get_mut());
        }
        let l = self.list.get_mut();
        let mut at = l.head;
        let mut n = 0usize;
        while at != NIL && n < l.len {
            out.push(at);
            at = links.next(at);
            n = n.saturating_add(1);
        }
        out
    }

    /// The length the list says it has (`&mut self`, as [`SlotPool::free_slots`]).
    pub fn list_len(&mut self) -> usize {
        self.list.get_mut().len
    }
}
