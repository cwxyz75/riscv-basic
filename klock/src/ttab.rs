//! The thread table (TTB1, OD315 (8), SCHED-SMP-SPEC amendment of 2026-12-06 (e)): one table of thread records, read under the epoch with no lock,
//! written under a lock **per shard** (class [`Class::Tt`], one instance per shard).
//!
//! The shape is the process table's ([`crate::ptab`], OD276): `shards` shards (a power of two; the kernel's rule is four per hart, rounded up), thread
//! `tid` in shard `tid & (shards - 1)` (thread ids come from one counter, so consecutive spawns land on consecutive shards), [`BUCKETS`] lists per shard,
//! a bucket chosen by the next bits of the id. **Thread ids do not change** (the table is a sharded map, not a slot in the id: CNT1's counter, `MAX_TID`,
//! `ff=tid:` and the donation word's 62 bits stay as they are).
//!
//! **Readers** take no lock: [`Table::get`] inside an epoch read section. The reference lives as long as the section; a record removed meanwhile is
//! still whole (it is retired, not freed).
//!
//! **Writers** ([`Table::insert`], [`Table::remove_with`]) take the shard's lock, and under it take nothing and allocate nothing: the record's room is
//! made before ([`NodeBox::new`]), and a removed record is retired after the lock is let go ([`Table::retire`]). A record is made whole, then linked at
//! the head of its bucket with a `Release` store and read with `Acquire` at every link. A remove unlinks it (the predecessor's link gets the record's
//! successor, `Release`) and leaves the record's own link, so a reader standing on it walks on; the record is then retired through the epoch and freed when
//! every section that could have read its address has ended.
//!
//! **What the value is.** `V` is shared by every reader (`&V`): its fields are immutable from the insert, atomics, or cells with their own rule (the
//! kernel's `ThreadRec` says which). The table never hands out `&mut V` after the insert.
//!
//! The model checks are `tests/ttab_model.rs` (against a `BTreeMap`) and `tests/ttab_concurrency.rs` (loom and shuttle, with the negative controls
//! `fault-ttab-free-early` and `fault-ttab-publish-relaxed`).

use crate::ptab::{Erased, Retire, Section};
use crate::{Class, Machine, Spin};
use alloc::boxed::Box;
use alloc::vec::Vec;
use core::marker::PhantomData;
use kcore::sync::{AtomicUsize, Ordering};

/// Bucket lists per shard: a lookup walks one, of about `threads / (shards * BUCKETS)` records.
pub const BUCKETS: usize = 16;

/// A record: the thread id, the link to the next record of the bucket, and the value.
struct Node<V> {
    tid: u64,
    next: AtomicUsize,
    v: V,
}

/// How many bytes a record holding a `V` takes of the heap (before the allocator's rounding): for the kernel's accounting of what a thread's record costs.
pub const fn node_bytes<V>() -> usize {
    core::mem::size_of::<Node<V>>()
}

/// Free a record made by [`NodeBox::new`] (a leaked `Box<Node<V>>`).
///
/// # Safety
/// `p` is such a record, not freed, that no reader can hold.
unsafe fn drop_node<V>(p: usize) {
    // SAFETY: the caller's contract: `p` came from `Box::into_raw` of a `Box<Node<V>>` (`Table::insert`) and is freed here once.
    drop(unsafe { Box::from_raw(p as *mut Node<V>) });
}

/// A record made and not yet in the table: the room for it, taken before any lock. The value may still be changed ([`NodeBox::value_mut`]), for what
/// is known only when the thread's id is (the kernel puts the scheduler's cell in it).
pub struct NodeBox<V>(Box<Node<V>>);

impl<V> NodeBox<V> {
    /// Room for a record holding `v` (allocates).
    pub fn new(v: V) -> NodeBox<V> {
        NodeBox(Box::new(Node {
            tid: 0,
            next: AtomicUsize::new(0),
            v,
        }))
    }

    /// Room for a record holding `v`, or `None` when the heap has none (a table whose records are made on a caller's behalf: the call answers NO_MEMORY).
    pub fn try_new(v: V) -> Option<NodeBox<V>> {
        let layout = core::alloc::Layout::new::<Node<V>>();
        // SAFETY: `Node<V>` has a non-zero size (it holds a tid and a link), so the layout is valid for `alloc`.
        let p = unsafe { alloc::alloc::alloc(layout) } as *mut Node<V>;
        if p.is_null() {
            return None;
        }
        // SAFETY: `p` is room for one `Node<V>` from the global allocator with its layout, not yet initialised: it is written whole before it is read, and `Box::from_raw` frees it
        // with the same layout (as `NodeBox::new`'s `Box::new` allocates it).
        unsafe {
            p.write(Node {
                tid: 0,
                next: AtomicUsize::new(0),
                v,
            });
            Some(NodeBox(Box::from_raw(p)))
        }
    }

    /// The value, to change before the record is published.
    pub fn value_mut(&mut self) -> &mut V {
        &mut self.0.v
    }
}

/// A record taken out of its shard and not yet retired: still whole (it is retired, not freed), so its value can be read once more by the remover.
/// Give it to [`Table::retire`]; dropped without that, it is leaked (never freed under a reader).
#[must_use]
pub struct Detached<V> {
    ptr: usize,
    _v: PhantomData<fn() -> V>,
}

impl<V> Detached<V> {
    /// The value of the record taken out.
    pub fn value(&self) -> &V {
        // SAFETY: `ptr` is a record that was linked and has been unlinked here; it is freed only through `Table::retire` (which consumes `self`), so it is
        // whole for as long as this borrow of `self`.
        unsafe { &(*(self.ptr as *const Node<V>)).v }
    }
}

/// One shard: its lock (class `Tt`, the instance is the shard's index: it orders the writers of this shard alone), the count of its records and its buckets.
struct Shard<M: Machine> {
    lock: Spin<(), M>,
    count: AtomicUsize,
    buckets: Box<[AtomicUsize]>,
}

/// The table (see the module comment).
pub struct Table<V, M: Machine, R: Retire> {
    shards: Box<[Shard<M>]>,
    /// `shards.len() - 1` (a power of two less one), and its bit count.
    mask: u64,
    bits: u32,
    retire: R,
    _v: PhantomData<fn() -> V>,
}

// SAFETY: the lists hold addresses of `Node<V>` that readers on any hart read as `&V` (so `V: Sync`), and that a writer on any hart makes and the epoch
// frees on any hart (so `V: Send`); the counts are atomics and the shards' locks are `Sync`.
unsafe impl<V: Send + Sync, M: Machine, R: Retire + Send + Sync> Sync for Table<V, M, R> {}
// SAFETY: as above.
unsafe impl<V: Send + Sync, M: Machine, R: Retire + Send + Sync> Send for Table<V, M, R> {}

impl<V, M: Machine, R: Retire> Table<V, M, R> {
    /// An empty table of `shards` shards (rounded up to a power of two, at least one), giving back what it removes through `retire`. Allocates the
    /// shards' buckets (boot, and the host tests' worlds).
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: `n` is a power of two at least 1: `n - 1` cannot wrap; the shard index is below `n`
    pub fn new(shards: usize, retire: R) -> Self {
        Self::with_class(shards, retire, Class::Tt)
    }

    /// [`Table::new`] with the shards' lock of another class (STR14: the table of hold nodes is its own class, `HoldNodes`, so its writers are not the thread table's on the census).
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: as `new`
    pub fn with_class(shards: usize, retire: R, class: Class) -> Self {
        let n = shards.max(1).next_power_of_two();
        let shards: Vec<Shard<M>> = (0..n)
            .map(|i| Shard {
                lock: Spin::new(class, i as u32, ()),
                count: AtomicUsize::new(0),
                buckets: (0..BUCKETS).map(|_| AtomicUsize::new(0)).collect(),
            })
            .collect();
        Table {
            shards: shards.into_boxed_slice(),
            mask: (n - 1) as u64,
            bits: n.trailing_zeros(),
            retire,
            _v: PhantomData,
        }
    }

    /// How many shards.
    pub fn shards(&self) -> usize {
        self.shards.len()
    }

    /// The shard and the bucket of thread `tid`.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: a shift of a u64 by at most 63 bits (the shard count is at most 2^63), and a mask
    fn place(&self, tid: u64) -> (usize, usize) {
        let shard = (tid & self.mask) as usize;
        let bucket = ((tid >> self.bits) as usize) & (BUCKETS - 1);
        (shard, bucket)
    }

    #[allow(clippy::indexing_slicing)] // INVARIANT: `place` masks the shard below the shard count and the bucket below BUCKETS, each shard's length
    fn bucket(&self, tid: u64) -> (&Shard<M>, &AtomicUsize) {
        let (s, b) = self.place(tid);
        let shard = &self.shards[s];
        (shard, &shard.buckets[b])
    }

    /// The value of thread `tid`, if it is in the table, for the length of the section `_s`: no lock. A record removed while the section is open is still
    /// whole until the section ends.
    pub fn get<'a, S: Section>(&'a self, tid: u64, _s: &'a S) -> Option<&'a V> {
        let (_, b) = self.bucket(tid);
        let mut p = b.load(Ordering::Acquire);
        while p != 0 {
            // SAFETY: `p` was published by an insert (a `Release` store after the record was made whole, read here with `Acquire`) and is freed only
            // through the epoch after it is unlinked, so it lives until this section ends; the reference is tied to the section's borrow.
            let r = unsafe { &*(p as *const Node<V>) };
            if r.tid == tid {
                return Some(&r.v);
            }
            p = r.next.load(Ordering::Acquire);
        }
        None
    }

    /// Put thread `tid` in the table, under its shard's lock (class `Tt`): nothing is allocated or taken under it. A thread already there is a caller's
    /// bug (debug builds stop).
    pub fn insert(&self, tid: u64, mut node: NodeBox<V>) {
        node.0.tid = tid;
        let rec = Box::into_raw(node.0) as usize;
        let (shard, b) = self.bucket(tid);
        let _g = shard.lock.lock();
        debug_assert!(
            self.find_linked(b, tid).is_none(),
            "thread {tid} inserted twice"
        );
        let first = b.load(Ordering::Relaxed);
        // SAFETY: `rec` was made just above and is not published: this is its only reference.
        unsafe { &*(rec as *const Node<V>) }
            .next
            .store(first, Ordering::Relaxed);
        // (the record is whole before its address is: a reader's `Acquire` of the link sees every write above. The negative control publishes it
        // `Relaxed`, which the model check must catch)
        #[cfg(not(feature = "fault-ttab-publish-relaxed"))]
        b.store(rec, Ordering::Release);
        #[cfg(feature = "fault-ttab-publish-relaxed")]
        b.store(rec, Ordering::Relaxed);
        shard.count.store(
            shard.count.load(Ordering::Relaxed).saturating_add(1),
            Ordering::Relaxed,
        );
    }

    /// The linked record of `tid` in `b` (the shard's lock is held: no other writer).
    fn find_linked(&self, b: &AtomicUsize, tid: u64) -> Option<usize> {
        let mut p = b.load(Ordering::Relaxed);
        while p != 0 {
            // SAFETY: `p` is a record linked in this bucket, which only a writer holding the shard's lock unlinks: it lives.
            let r = unsafe { &*(p as *const Node<V>) };
            if r.tid == tid {
                return Some(p);
            }
            p = r.next.load(Ordering::Relaxed);
        }
        None
    }

    /// Take thread `tid` out of the table if `f` says so: under the shard's lock, `f` looks at the record (it may take the locks that come after `Tt`, the
    /// scheduler's run queue: the reap does) and answers `Some(t)` to have it removed (`None`: it stays, and this returns `None`). The record is
    /// unlinked before the lock is let go; give the result to [`Table::retire`] **after** it. `None` also when there is no such thread.
    pub fn remove_with<T>(
        &self,
        tid: u64,
        f: impl FnOnce(&V) -> Option<T>,
    ) -> Option<(Detached<V>, T)> {
        let (shard, b) = self.bucket(tid);
        let g = shard.lock.lock();
        let mut link: &AtomicUsize = b;
        loop {
            let p = link.load(Ordering::Relaxed);
            if p == 0 {
                return None;
            }
            // SAFETY: `p` is a record linked in this bucket, which only a writer holding the shard's lock (this one) unlinks: it lives.
            let r = unsafe { &*(p as *const Node<V>) };
            if r.tid == tid {
                let t = f(&r.v)?;
                // (the record's own link stays: a reader standing on it goes on to its successor; `Release`, so a reader that reads the new link sees
                // the successor whole, as the insert that published it made it)
                link.store(r.next.load(Ordering::Relaxed), Ordering::Release);
                shard.count.store(
                    shard.count.load(Ordering::Relaxed).saturating_sub(1),
                    Ordering::Relaxed,
                );
                drop(g);
                return Some((
                    Detached {
                        ptr: p,
                        _v: PhantomData,
                    },
                    t,
                ));
            }
            link = &r.next;
        }
    }

    /// Give a removed record back: through the epoch, so it is freed when every section that could have read its address has ended. Takes no lock of
    /// the table (call it with the shard's lock let go).
    pub fn retire(&self, d: Detached<V>) {
        let e = Erased::new(d.ptr, drop_node::<V>);
        // (the negative control: the record given back at once, while a reader may stand on it; the model check must catch it)
        #[cfg(not(feature = "fault-ttab-free-early"))]
        self.retire.retire(e);
        #[cfg(feature = "fault-ttab-free-early")]
        self.retire.free_now(e);
    }

    /// How many records the shards hold (each shard's count: a look, not a snapshot).
    pub fn count(&self) -> usize {
        self.shards
            .iter()
            .map(|s| s.count.load(Ordering::Relaxed))
            .fold(0usize, usize::saturating_add)
    }

    /// Visit every record in the section `_s` with no lock (a diagnostic: a walk may miss a thread inserted or removed meanwhile, and may see one that is
    /// removed meanwhile, whole).
    pub fn for_each<'a, S: Section>(&'a self, _s: &'a S, mut f: impl FnMut(u64, &'a V)) {
        for shard in self.shards.iter() {
            for b in shard.buckets.iter() {
                let mut p = b.load(Ordering::Acquire);
                while p != 0 {
                    // SAFETY: as in `get`: a published record lives until the section ends.
                    let r = unsafe { &*(p as *const Node<V>) };
                    f(r.tid, &r.v);
                    p = r.next.load(Ordering::Acquire);
                }
            }
        }
    }

    /// `for_each` of one shard (`shard` below [`Table::shards`]; none past it): a walk of the whole table with a preemption point between shards.
    pub fn for_each_in<'a, S: Section>(
        &'a self,
        shard: usize,
        _s: &'a S,
        mut f: impl FnMut(u64, &'a V),
    ) {
        let Some(shard) = self.shards.get(shard) else {
            return;
        };
        for b in shard.buckets.iter() {
            let mut p = b.load(Ordering::Acquire);
            while p != 0 {
                // SAFETY: as in `get`: a published record lives until the section ends.
                let r = unsafe { &*(p as *const Node<V>) };
                f(r.tid, &r.v);
                p = r.next.load(Ordering::Acquire);
            }
        }
    }

    /// Visit every record, one shard at a time **under that shard's lock** (a diagnostic that reads what only a remover changes under it, a thread's kernel
    /// stack: boot and the self-tests). Nothing that takes a lock before `Tt` may be taken in `f`.
    pub fn for_each_locked(&self, mut f: impl FnMut(u64, &V)) {
        for shard in self.shards.iter() {
            let _g = shard.lock.lock();
            for b in shard.buckets.iter() {
                let mut p = b.load(Ordering::Relaxed);
                while p != 0 {
                    // SAFETY: a record linked in the bucket, which only a writer holding the shard's lock (held here) unlinks: it lives.
                    let r = unsafe { &*(p as *const Node<V>) };
                    f(r.tid, &r.v);
                    p = r.next.load(Ordering::Relaxed);
                }
            }
        }
    }
}

impl<V, M: Machine, R: Retire> Drop for Table<V, M, R> {
    fn drop(&mut self) {
        // (the table is going, so no writer is: every record goes through the retire the table was given)
        for shard in self.shards.iter() {
            for b in shard.buckets.iter() {
                let mut p = b.swap(0, Ordering::AcqRel);
                while p != 0 {
                    // SAFETY: `p` is a record of this bucket, just taken out of it; its successor is read before it is retired.
                    let next = unsafe { &*(p as *const Node<V>) }
                        .next
                        .load(Ordering::Relaxed);
                    self.retire.retire(Erased::new(p, drop_node::<V>));
                    p = next;
                }
            }
            shard.count.store(0, Ordering::Relaxed);
        }
    }
}

/// The value of a retired record that was not yet freed (the model checks mark it before they give it back).
///
/// # Safety
/// `e` is a record of a table whose value type is `V`, not yet freed.
pub unsafe fn retired_value<V>(e: &Erased) -> &V {
    // SAFETY: the caller's contract: the address is a live `Node<V>`.
    unsafe { &(*(e.addr() as *const Node<V>)).v }
}
