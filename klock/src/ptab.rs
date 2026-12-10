//! The process table's lock-free index (OSP5 item 3, OD316, SCHED-SMP-SPEC amendment of 2026-12-06 (e)): read under an epoch, written under
//! by the owner alone.
//!
//! **Two halves.** A [`ProcTab`] owns the records' bodies (`V`, the process records) in an ordered map that only its owner reaches (`&self` and
//! `&mut self`: the full path, which the kernel still runs under `OBJ0`), and shares with every reader a [`Shared`] index of the records' **headers**
//! (`H`: what never changes while the process is in the table, set when it is put in). A reader that has only the shared part (a hart with no
//! `UserState`) finds a header by process id with no lock, inside an epoch read section ([`Shared::head`]); it can never reach a body, so a
//! lock-free reader never aliases the `&mut` the owner hands out.
//!
//! **Sharding.** `shards` shards (a power of two; the kernel's rule is four per hart, rounded up), process `pid` in shard `pid & (shards - 1)`
//! (process ids are koids, handed out in order: consecutive processes go to consecutive shards). Each shard has [`BUCKETS`] lists of header records, a
//! bucket chosen by the next bits of the id, and a count of its records. A shard's lists are written only through `&mut ProcTab` (the owner's, which
//! the kernel reaches under `OBJ0`: one writer at a time by the borrow, so the table has no lock of its own, LA1, OD326) and read with no lock.
//!
//! **Publication and reclamation.** A record is made whole, then linked at the head of its bucket with a `Release` store; a reader loads with
//! `Acquire` at every link. A remove unlinks the record (its predecessor's link gets the record's successor, `Release`), leaving the record's own link
//! as it was, so a reader that stands on it goes on to the rest of the list; the record is then **retired** through the epoch ([`Retire`]) and freed
//! only when every section that could have read its address has ended. Removing allocates nothing; inserting allocates only the record, whose room
//! [`ProcTab::reserve`] makes beforehand (KT9).
//!
//! A header's lifetime is the reader's section ([`Shared::head`] ties it to the section's borrow), never longer: what a header points at (an address
//! space's cell, a handle table's cell) is the reader's to keep alive by other means (see the kernel's `ProcHead`).

use crate::Machine;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::marker::PhantomData;
use kcore::fbox::{FBox, Room};
use kcore::fmap::{FMap, NoMem, MAX_RESERVE};
use kcore::sync::{AtomicUsize, Ordering};

/// Bucket lists per shard: a lookup walks one, of about `processes / (shards * BUCKETS)` records.
pub const BUCKETS: usize = 16;

/// A block retired through the epoch, typed only by the function that frees it: `Copy + Send` (an item of the epoch's bag).
#[derive(Clone, Copy, Debug)]
pub struct Erased {
    ptr: usize,
    drop: unsafe fn(usize),
}

impl Erased {
    /// A block at `ptr`, freed by `drop` (made for its type).
    pub(crate) fn new(ptr: usize, drop: unsafe fn(usize)) -> Erased {
        Erased { ptr, drop }
    }

    /// The block's address.
    pub fn addr(&self) -> usize {
        self.ptr
    }

    /// The function that frees it.
    pub fn dropper(&self) -> unsafe fn(usize) {
        self.drop
    }

    /// Free the block.
    ///
    /// # Safety
    /// It has not been freed, and no reader can hold a reference into it (it is out of every list and every section that could have read its
    /// address has ended).
    pub unsafe fn free(self) {
        // SAFETY: the caller's contract; `drop` is the function made for this block's type (`drop_rec`).
        unsafe { (self.drop)(self.ptr) }
    }
}

/// How a table gives back what it took out: through the epoch, or at once.
pub trait Retire {
    /// The record is out of every list: free it when no reader can hold it.
    fn retire(&self, e: Erased);
    /// The record is out of every list and no reader can reach it at all (the table's last share is gone): free it now.
    fn free_now(&self, e: Erased) {
        // SAFETY: the caller's contract: nothing can hold it.
        unsafe { e.free() }
    }
}

/// How a teardown waits for the walkers of a record it removed ([`wait_walkers`], INVARIANTS PT2): the grace period of the epoch domain the table's
/// records are retired through, and a pause between two looks.
pub trait Quiesce {
    /// Begin a grace period (`None`: no domain, one thread of control, nothing to wait for).
    fn grace_begin(&mut self) -> Option<u64>;
    /// Has the grace period `tag` ended: has every epoch read section that began before [`Quiesce::grace_begin`] ended?
    fn grace_over(&mut self, tag: Option<u64>) -> bool;
    /// The pause between two looks, the `round`th (from 1): a yield, then a sleep; never with a lock held.
    fn pause(&mut self, round: u64);
}

/// The kernel's: [`crate::kdomain`]'s grace period, and the caller's pause.
pub struct KernelQuiesce<P: FnMut(u64)>(pub P);

impl<P: FnMut(u64)> Quiesce for KernelQuiesce<P> {
    fn grace_begin(&mut self) -> Option<u64> {
        crate::kdomain::grace_begin()
    }
    fn grace_over(&mut self, tag: Option<u64>) -> bool {
        crate::kdomain::grace_over(tag)
    }
    fn pause(&mut self, round: u64) {
        (self.0)(round)
    }
}

/// A wait for walkers that passed its bound: where it got to (the kernel prints it and waits again, then gives up loudly).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stuck {
    /// Had the grace period ended?
    pub grace_over: bool,
    /// The shares still out at the last look.
    pub shares: usize,
    /// The looks made.
    pub rounds: u64,
}

/// **The teardown's wait for walkers** (OSP5 item 3, INVARIANTS PT2). A walker finds a process's header with no lock ([`Shared::head`], in an epoch
/// read section) and takes a share of what the header points at (an address-space cell: [`ProcHead::aspace_arc`]) **inside that section**. The
/// teardown, after it removed the record from the index (no lookup that begins later can find it), calls this before it takes what the header points
/// at back (`AsCell::vacate`, which re-arms nothing but needs the cell unshared; a pooled cell is armed for another process only after it):
///
/// 1. a grace period: every section that began before this call has ended, so every walker that read the header has taken its share (or never
///    will), and no new share can be taken (the header is unreachable);
/// 2. then `shares()` (the shares other than the owner's) falls to 0: each walker drops its share at the end of its visit, which is one section of
///    the `AS` and memory locks (the shares only go down now).
///
/// Between two looks it pauses (`Quiesce::pause`: the caller holds no lock, so a walker it waits for can take what it needs: the walker holds no lock
/// the teardown holds). Gives up after `bound` looks with [`Stuck`] (a diagnostic; the caller may wait again). Allocates nothing (KT9). The model is
/// `klock/tests/ptab_concurrency.rs` (`a_walk_concurrent_with_exit_never_sees_a_vacated_cell`; the negative control `fault-ptab-vacate-no-wait` skips
/// the wait).
pub fn wait_walkers<Q: Quiesce>(
    q: &mut Q,
    shares: impl Fn() -> usize,
    bound: u64,
) -> Result<u64, Stuck> {
    // (the negative control: the cell is taken back while a walker may hold a share of it; the model check must catch it)
    if cfg!(feature = "fault-ptab-vacate-no-wait") {
        return Ok(0);
    }
    let tag = q.grace_begin();
    let mut rounds = 0u64;
    let mut over = false;
    loop {
        over = over || q.grace_over(tag);
        let out = if over { shares() } else { usize::MAX };
        if over && out == 0 {
            return Ok(rounds);
        }
        rounds = rounds.saturating_add(1);
        if rounds > bound {
            return Err(Stuck {
                grace_over: over,
                shares: if over { out } else { shares() },
                rounds,
            });
        }
        q.pause(rounds);
    }
}

/// The kernel's: the epoch domain it installed ([`crate::kdomain`]; at once when none is, on the host, with one thread of control).
#[derive(Clone, Copy, Debug, Default)]
pub struct KernelRetire;

impl Retire for KernelRetire {
    #[track_caller]
    fn retire(&self, e: Erased) {
        crate::kdomain::retire_erased(e);
    }
}

/// Proof that the caller is inside an epoch read section: a header found in one lives as long as the borrow of the section.
///
/// # Safety
/// Implemented only by types that exist exactly while their hart is pinned in the domain the table's records are retired through.
pub unsafe trait Section {}
// SAFETY: a `kdomain::Section` is a pin of the kernel's domain for its whole life (or, with no domain installed, one thread of control frees at once
// only what no reader can hold).
unsafe impl Section for crate::kdomain::Section {}
// SAFETY: a `Pin` is a section of its domain for its whole life (the model checks' tables retire into it).
unsafe impl<M: Machine, T: Copy + Send> Section for crate::epoch::Pin<'_, M, T> {}

/// A header record: the process id, the link to the next record of the bucket, and the header.
struct Rec<H> {
    pid: u64,
    next: AtomicUsize,
    head: H,
}

/// Free a record made by `ProcTab` (a leaked `Box<[Rec<H>; 1]>`).
///
/// # Safety
/// `p` is such a record, not freed, that no reader can hold.
unsafe fn drop_rec<H>(p: usize) {
    // SAFETY: the caller's contract: `p` came from `Box::into_raw` of a `Box<[Rec<H>; 1]>` (`ProcTab::make_rec`) and is freed here once.
    drop(unsafe { alloc::boxed::Box::from_raw(p as *mut [Rec<H>; 1]) });
}

/// The header of a record that was retired and not yet freed (the model checks mark it before they give it back).
///
/// # Safety
/// `e` is a record of a table whose header type is `H`, not yet freed.
pub unsafe fn retired_head<H>(e: &Erased) -> &H {
    // SAFETY: the caller's contract: the address is a live `Rec<H>`.
    unsafe { &(*(e.ptr as *const Rec<H>)).head }
}

/// One shard: the count of its records (written by the owner alone, read by anyone) and its buckets.
struct Shard {
    count: AtomicUsize,
    buckets: alloc::boxed::Box<[AtomicUsize]>,
}

/// What every reader shares: the shards' lists (see the module comment).
pub struct Shared<H, M: Machine> {
    shards: alloc::boxed::Box<[Shard]>,
    /// `shards.len() - 1` (a power of two less one), and its bit count.
    mask: u64,
    bits: u32,
    _h: PhantomData<H>,
    _m: PhantomData<fn() -> M>,
}

// SAFETY: the lists hold addresses of `Rec<H>` that readers on any hart read as `&H` (so `H: Sync`), and that a writer on any hart makes and the
// epoch frees on any hart (so `H: Send`); the counts are atomics.
unsafe impl<H: Send + Sync, M: Machine> Sync for Shared<H, M> {}
// SAFETY: as above.
unsafe impl<H: Send + Sync, M: Machine> Send for Shared<H, M> {}

impl<H, M: Machine> Shared<H, M> {
    /// How many shards.
    pub fn shards(&self) -> usize {
        self.shards.len()
    }

    /// The shard and the bucket of process `pid`.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: a shift of a u64 by at most 63 bits (the shard count is at most 2^63), and a mask
    fn place(&self, pid: u64) -> (usize, usize) {
        let shard = (pid & self.mask) as usize;
        let bucket = ((pid >> self.bits) as usize) & (BUCKETS - 1);
        (shard, bucket)
    }

    #[allow(clippy::indexing_slicing)] // INVARIANT: `place` masks the shard below the shard count and the bucket below BUCKETS, each shard's length
    fn bucket(&self, pid: u64) -> (&Shard, &AtomicUsize) {
        let (s, b) = self.place(pid);
        let shard = &self.shards[s];
        (shard, &shard.buckets[b])
    }

    /// The header of process `pid`, if it is in the table, for the length of the section `_s`: no lock. A record removed while the section is open is
    /// still whole until the section ends (it is retired, not freed).
    pub fn head<'a, S: Section>(&'a self, pid: u64, _s: &'a S) -> Option<&'a H> {
        let (_, b) = self.bucket(pid);
        let mut p = b.load(Ordering::Acquire);
        while p != 0 {
            // SAFETY: `p` was published by an insert (a `Release` store after the record was made whole, read here with `Acquire`) and is freed only
            // through the epoch after it is unlinked, so it lives until this section ends; the reference is tied to the section's borrow.
            let r = unsafe { &*(p as *const Rec<H>) };
            if r.pid == pid {
                return Some(&r.head);
            }
            // (sorted: past the place it would be)
            if r.pid > pid {
                return None;
            }
            p = r.next.load(Ordering::Acquire);
        }
        None
    }

    /// The header with the lowest pid at or above `pid`, over every shard and bucket (ORG3: the plan's one ordered walk of the process table; the roots'
    /// walk, the report of the processes). No lock; for the length of the section `_s`. Each bucket's list is sorted, so each yields its first record at or
    /// above `pid` and the lowest of those is the answer: a pass costs the buckets and the records below `pid` in them. A record inserted or removed
    /// meanwhile is seen or not; one that is in the table throughout the walk is seen. The walker takes `pid + 1` of what it was given for the next step.
    pub fn next_at_or_after<'a, S: Section>(&'a self, pid: u64, _s: &'a S) -> Option<&'a H> {
        let mut best: Option<(u64, &'a H)> = None;
        for shard in self.shards.iter() {
            for b in shard.buckets.iter() {
                let mut p = b.load(Ordering::Acquire);
                while p != 0 {
                    // SAFETY: as `head`: published by an insert, freed only through the epoch after it is unlinked, so alive until the section ends.
                    let r = unsafe { &*(p as *const Rec<H>) };
                    if r.pid >= pid {
                        if best.is_none_or(|(k, _)| r.pid < k) {
                            best = Some((r.pid, &r.head));
                        }
                        break;
                    }
                    p = r.next.load(Ordering::Acquire);
                }
            }
        }
        best.map(|(_, h)| h)
    }

    /// How many records the shards hold (each shard's count: an administrative look).
    pub fn count(&self) -> usize {
        self.shards
            .iter()
            .map(|s| s.count.load(Ordering::Relaxed))
            .fold(0usize, usize::saturating_add)
    }
}

/// The table (see the module comment): the bodies in pid order for the owner, the headers in the shared index for everyone.
pub struct ProcTab<H, V, M: Machine, R: Retire> {
    index: FMap<u64, V>,
    shared: Arc<Shared<H, M>>,
    /// Rooms for header records that `reserve` made, so that `insert_reserved` allocates nothing.
    rooms: Vec<Room<Rec<H>>>,
    retire: R,
    /// Inserts that found no room reserved (a caller's bug: read by the audits, as `FMap::short_inserts`).
    short: u32,
}

impl<H: Send + Sync, V, M: Machine, R: Retire> ProcTab<H, V, M, R> {
    /// An empty table of `shards` shards (rounded up to a power of two, at least one), giving back what it removes through `retire`. Allocates the
    /// shards' buckets (boot, and the host tests' worlds: an allocation failure there is a failure to start).
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: `n` is a power of two at least 1: `n - 1` cannot wrap
    pub fn new(shards: usize, retire: R) -> Self {
        let n = shards.max(1).next_power_of_two();
        let shards: Vec<Shard> = (0..n)
            .map(|_| Shard {
                count: AtomicUsize::new(0),
                buckets: (0..BUCKETS).map(|_| AtomicUsize::new(0)).collect(),
            })
            .collect();
        ProcTab {
            index: FMap::new(),
            shared: Arc::new(Shared {
                shards: shards.into_boxed_slice(),
                mask: (n - 1) as u64,
                bits: n.trailing_zeros(),
                _h: PhantomData,
                _m: PhantomData,
            }),
            rooms: Vec::new(),
            retire,
            short: 0,
        }
    }

    /// The shared index (a reader's share: `Arc::clone` it to keep it).
    pub fn shared(&self) -> &Arc<Shared<H, M>> {
        &self.shared
    }

    /// The bodies, in pid order (the owner's read path).
    pub fn index(&self) -> &FMap<u64, V> {
        &self.index
    }

    /// Room for `n` inserts (at most `kcore::fmap::MAX_RESERVE`): in the ordered map and for `n` header records.
    pub fn reserve(&mut self, n: usize) -> Result<(), NoMem> {
        self.index.reserve(n)?;
        let n = n.min(MAX_RESERVE);
        if self.rooms.capacity() < MAX_RESERVE {
            self.rooms
                .try_reserve_exact(MAX_RESERVE.saturating_sub(self.rooms.len()))
                .map_err(|_| NoMem)?;
        }
        while self.rooms.len() < n {
            self.rooms.push(FBox::room().ok_or(NoMem)?);
        }
        Ok(())
    }

    /// A header record for `pid`, made whole (not yet published): from a reserved room, or (a caller that did not reserve) a fresh box.
    #[allow(clippy::expect_used)] // INVARIANT: a caller that did not reserve is a bug counted in `short`; the allocation it then makes may fail as `Box::new` does
    fn make_rec(&mut self, pid: u64, head: H) -> usize {
        let make = move || Rec {
            pid,
            next: AtomicUsize::new(0),
            head,
        };
        let b = match self.rooms.pop() {
            Some(room) => room.fill_with(make),
            None => {
                self.short = self.short.saturating_add(1);
                FBox::try_new_with(make)
                    .ok()
                    .expect("memory for a process table record")
            }
        };
        alloc::boxed::Box::into_raw(b.into_box()) as usize
    }

    /// Put process `pid` in the table: the body in the ordered map, the header published in its shard. A process that was there
    /// already is replaced and its old body returned (its old header is retired). Allocates nothing when `reserve` made room.
    pub fn insert_reserved(&mut self, pid: u64, head: H, v: V) -> Option<V> {
        let old = self.remove(pid);
        let rec = self.make_rec(pid, head);
        let (shard, b) = self.shared.bucket(pid);
        {
            // (ORG3: every bucket list is kept sorted by pid, so `next_at_or_after` can stop at the first record at or above a pid. The record goes in before the
            // first one that is above it, found from the head: a process made later has a larger id, so it is the tail's neighbour and the walk is the
            // bucket's length. The writer is the owner alone, so no link changes under it; a reader that is standing on a record before the place goes on to the
            // new one or to the old successor, and either way meets every record above its place in order)
            let mut link: &AtomicUsize = b;
            loop {
                // (the negative control: the head, as before the walk was ordered; the model check of the walk must catch it)
                #[cfg(feature = "fault-ptab-insert-head")]
                break;
                #[allow(unreachable_code)]
                let p = link.load(Ordering::Relaxed);
                if p == 0 {
                    break;
                }
                // SAFETY: `p` is a record linked in this bucket, which only the owner (this `&mut`) unlinks: it lives.
                let r = unsafe { &*(p as *const Rec<H>) };
                if r.pid > pid {
                    break;
                }
                link = &r.next;
            }
            let first = link.load(Ordering::Relaxed);
            // SAFETY: `rec` was made just above and is not published: this is its only reference.
            unsafe { &*(rec as *const Rec<H>) }
                .next
                .store(first, Ordering::Relaxed);
            // (the record is whole before its address is: a reader's `Acquire` of the link sees every write above. The negative control publishes it
            // `Relaxed`, which the model check must catch)
            #[cfg(not(feature = "fault-ptab-publish-relaxed"))]
            link.store(rec, Ordering::Release);
            #[cfg(feature = "fault-ptab-publish-relaxed")]
            link.store(rec, Ordering::Relaxed);
            shard.count.store(
                shard.count.load(Ordering::Relaxed).saturating_add(1),
                Ordering::Relaxed,
            );
        }
        let _ = self.index.insert_reserved(pid, v);
        old
    }

    /// `reserve(1)` then `insert_reserved`.
    pub fn try_insert(&mut self, pid: u64, head: H, v: V) -> Result<Option<V>, NoMem> {
        self.reserve(1)?;
        Ok(self.insert_reserved(pid, head, v))
    }

    /// Take process `pid` out: its header unlinked and retired through the epoch, its body returned. Allocates nothing.
    pub fn remove(&mut self, pid: u64) -> Option<V> {
        let v = self.index.remove(&pid)?;
        if let Some(rec) = self.unlink(pid) {
            #[cfg(not(feature = "fault-ptab-free-early"))]
            self.retire.retire(rec);
            // (the negative control: the record given back at once, while a reader may stand on it; the model check must catch it)
            #[cfg(feature = "fault-ptab-free-early")]
            self.retire.free_now(rec);
        }
        Some(v)
    }

    /// Unlink the header of `pid` from its bucket (the owner's `&mut`: no other writer): the record, to retire.
    fn unlink(&mut self, pid: u64) -> Option<Erased> {
        let (shard, b) = self.shared.bucket(pid);
        let mut link: &AtomicUsize = b;
        loop {
            let p = link.load(Ordering::Relaxed);
            if p == 0 {
                return None;
            }
            // SAFETY: `p` is a record linked in this bucket, which only the owner (this `&mut`) unlinks: it lives.
            let r = unsafe { &*(p as *const Rec<H>) };
            if r.pid == pid {
                // (the record's own link stays: a reader standing on it goes on to its successor; `Release`, so a reader that reads the new link sees
                // the successor whole, as the insert that published it made it)
                link.store(r.next.load(Ordering::Relaxed), Ordering::Release);
                shard.count.store(
                    shard.count.load(Ordering::Relaxed).saturating_sub(1),
                    Ordering::Relaxed,
                );
                return Some(Erased {
                    ptr: p,
                    drop: drop_rec::<H>,
                });
            }
            link = &r.next;
        }
    }

    /// The body of process `pid`, to change (the owner's: `&mut self`).
    pub fn get_mut(&mut self, pid: &u64) -> Option<&mut V> {
        self.index.get_mut(pid)
    }

    /// Every body, to change, in pid order.
    pub fn values_mut(&mut self) -> impl Iterator<Item = &mut V> {
        self.index.values_mut()
    }

    /// Every entry, the bodies to change, in pid order.
    pub fn iter_mut(&mut self) -> impl Iterator<Item = (&u64, &mut V)> {
        self.index.iter_mut()
    }

    /// Inserts that found no room reserved.
    pub fn short_inserts(&self) -> u32 {
        self.short.saturating_add(self.index.short_inserts())
    }
}

impl<H, V, M: Machine, R: Retire> Drop for ProcTab<H, V, M, R> {
    fn drop(&mut self) {
        // (every header goes: through the epoch while a reader may still hold a share of the index, at once when this was the last)
        let alone = Arc::strong_count(&self.shared) == 1;
        for shard in self.shared.shards.iter() {
            for b in shard.buckets.iter() {
                let mut p = b.swap(0, Ordering::AcqRel);
                while p != 0 {
                    // SAFETY: `p` is a record of this bucket, just taken out of it; its successor is read before it is retired.
                    let next = unsafe { &*(p as *const Rec<H>) }
                        .next
                        .load(Ordering::Relaxed);
                    let e = Erased {
                        ptr: p,
                        drop: drop_rec::<H>,
                    };
                    if alone {
                        self.retire.free_now(e);
                    } else {
                        self.retire.retire(e);
                    }
                    p = next;
                }
            }
            shard.count.store(0, Ordering::Relaxed);
        }
    }
}

/// The header of a process's record (OSP5 item 3): what is fixed while the process is in the table, which a reader with no lock gets ([`Shared::head`]).
/// `Process::aspace`, `Process::handles` and `Process::job` are set when the record is made and never changed until it is out of the table (the cell is
/// armed before the insert and vacated after the remove).
///
/// The id and the job are plain values. The two cells are **addresses**: the record outlives the reader's section, but the cells live in the process
/// (its `Arc`, its `FBox`) and go when it is torn down, after the remove, and a pooled address-space cell is armed for another process. A reader
/// dereferences them only when it knows the process is alive for the use ([`ProcHead::aspace`]).
#[derive(Debug)]
pub struct ProcHead {
    pid: u64,
    job: kcore::job::JobId,
    aspace: *const crate::aslock::AsCell,
    handles: *const crate::htcell::HtCell,
}

// SAFETY: the header is never written after it is made; its two addresses are dereferenced only under `aspace`'s and `handles`' contracts, where the
// cells (`Sync`: their state is behind their locks and atomics) are alive.
unsafe impl Send for ProcHead {}
// SAFETY: as above.
unsafe impl Sync for ProcHead {}

impl ProcHead {
    /// The header of process `pid`, of job `job`, whose space is in `aspace` and whose handle table is `handles`.
    pub fn new(
        pid: u64,
        job: kcore::job::JobId,
        aspace: &Arc<crate::aslock::AsCell>,
        handles: &crate::htcell::HtCell,
    ) -> ProcHead {
        ProcHead {
            pid,
            job,
            aspace: Arc::as_ptr(aspace),
            handles,
        }
    }

    /// The process id.
    pub fn pid(&self) -> u64 {
        self.pid
    }

    /// The job the process is charged to (fixed for its life).
    pub fn job(&self) -> kcore::job::JobId {
        self.job
    }

    /// The address of the process's address-space cell (an identity: comparable, not to be dereferenced).
    pub fn aspace_addr(&self) -> usize {
        self.aspace as usize
    }

    /// The process's address-space cell.
    ///
    /// # Safety
    /// The process is alive (not torn down) for as long as the reference is used: the caller is one of its threads (a process is torn down only after
    /// its last thread has ended), or holds what keeps the record in the table (the object lock, today, on the full path).
    pub unsafe fn aspace(&self) -> &crate::aslock::AsCell {
        // SAFETY: the caller's contract: the `Arc` the address was taken from is the process's, alive while the process is.
        unsafe { &*self.aspace }
    }

    /// A share of the process's address-space cell (its `Arc`), to hold past the section: a walker's (INVARIANTS PT2).
    ///
    /// # Safety
    /// `self` was found in the table's index ([`Shared::head`]) by the epoch read section the caller is still in, and the share is taken before that
    /// section ends: the process's teardown removes the header first and then, before it takes the cell back (`AsCell::vacate`), waits for a grace
    /// period and for every share to be dropped ([`wait_walkers`]), so the cell is the process's, armed, and its `Arc` alive here. The share is
    /// dropped at the end of the walker's use of it, which waits for nothing the teardown holds (the teardown waits holding no lock). Or, as
    /// [`ProcHead::aspace`]: the caller is one of the process's threads.
    pub unsafe fn aspace_arc(&self) -> Arc<crate::aslock::AsCell> {
        // SAFETY: the caller's contract: the address is of a live `Arc`'s value (`Arc::as_ptr` in `new`), so a count can be added and one share made.
        unsafe {
            Arc::increment_strong_count(self.aspace);
            Arc::from_raw(self.aspace)
        }
    }

    /// The process's handle-table cell, for the length of the epoch read section `_s` the header was found in (ORG3: the roots' walk takes the table's `HT`
    /// under it, `COLLECTOR` before `HT`). Safe because the header is found only through [`Shared::head`] and [`Shared::next_at_or_after`] inside such a section,
    /// and the process's teardown removes the header first and then waits for a grace period ([`wait_walkers`], PT2) before its table is dropped: so the cell
    /// is alive until the section ends. The caller must be a user of that protocol: a header of a table whose owner drops a process's cells without it is not
    /// safe to use here (the model checks keep the protocol).
    pub fn handles_in<'a, S: Section>(&'a self, _s: &'a S) -> &'a crate::htcell::HtCell {
        // SAFETY: as the doc comment: the section `_s` is open, so no teardown that removed the header after it began has dropped the table (it waits for the
        // section); a header found in the index belongs to a process that is in the table or was removed after the section began.
        unsafe { &*self.handles }
    }

    /// The process's handle-table cell.
    ///
    /// # Safety
    /// As [`ProcHead::aspace`]; and nothing holds the cell by `&mut` meanwhile (only the owner of a process not yet in the table does, `owned_table`).
    pub unsafe fn handles(&self) -> &crate::htcell::HtCell {
        // SAFETY: the caller's contract: the box the address was taken from is the process's, alive while the process is.
        unsafe { &*self.handles }
    }
}
