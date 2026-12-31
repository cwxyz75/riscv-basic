//! A process's handle table (OS-ARCHITECTURE.md, 5.1; SYSCALLS.md, "Handles").
//!
//! A handle value is 64 bits, `generation << 24 | (slot + 1)` (KERNEL-V1-SPEC 3.2, AB1): the slot plus one (24 bits, so up to 2^24 - 1
//! slots) so that 0 is never valid, and a 40-bit generation that changes each time the slot is
//! freed so a stale value fails instead of naming whatever reuses the slot (INVARIANTS H2). The table grows on demand. A
//! slot whose generation has used its whole range is retired, never reused, so a stale value
//! cannot become valid again by wrap-around. The table
//! maps a handle to an object id and a rights mask; rights only ever shrink (H3).
//!
//! Each live handle owns one reference to its object. Operations that create a handle
//! from a reference the caller already owns (`insert`) move it; `duplicate` takes a new
//! one from the registry; `close` and `drain` give them back.

use crate::chunkvec::ChunkVec;
use crate::hview::{CellDir, Lookup};
use crate::object::{Barrier, ObjId, Object};
use abi::rights::Rights;
use abi::status::Status;
use abi::Handle;
use falloc::Reserved;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Entry {
    pub obj: ObjId,
    pub rights: Rights,
}

/// Bits of a handle value that hold the slot number plus one.
pub(crate) const SLOT_BITS: u32 = 24;
pub(crate) const SLOT_MASK: u64 = (1 << SLOT_BITS) - 1;
/// The generations a slot goes through before it is retired (40 bits).
pub(crate) const GENERATIONS: u64 = 1 << (64 - SLOT_BITS);

/// The most handles a table can name.
pub const MAX_SLOTS: usize = SLOT_MASK as usize;

/// The bit of a slot's generation word that marks a **hidden** entry ([`HandleTable::insert_hidden`], IPF1): no handle value has it (a generation is 40
/// bits), so no lookup, close, duplicate or transfer of any value finds the slot, whoever asks.
const HIDDEN: u64 = 1 << 63;

/// The bit of a slot's generation word that marks a slot **held for a call's request** ([`HandleTable::hold_transfer`], CALL3): the entry left for the request, which
/// the server may not have read yet, so the call can still be withdrawn and the handle put back in its own slot ([`HandleTable::restore_held`]). The slot is no handle (no
/// value has the bit, the entry is empty), is not on the free list, and counts as live (the table's limit and room count it), until [`HandleTable::release_held`] frees
/// it, at the call's end or when the call is parked (a request the server has begun to read cannot be withdrawn).
const RESERVED: u64 = 1 << 62;

struct Slot {
    gen: u64,
    entry: Option<Entry>,
}

/// How many slots of a clone's room one reserving step makes (`HandleTable::clone_reserve`): a section's work, with a preemption point after it (KW1).
pub const CLONE_RESERVE: usize = 16384;

/// How many slots of a clone one section copies (`HandleTable::clone_slice`): a preemption point after it (KW1, OD407 (5)).
pub const CLONE_SLICE: usize = 256;

/// A clone of another table under way (`HandleTable::clone_begin`): the table's state until the last slot is copied. While it is set no handle can be
/// inserted and `process_start` is refused, and a second clone is refused as a table that has held handles is.
#[derive(Clone, Copy, Debug)]
struct Cloning {
    /// The slots the clone will have (the source's slot count when it began).
    len: usize,
    /// The slots there is room for so far (`clone_reserve`), then the whole `len` before the first slot is copied.
    reserved: usize,
    /// The slots copied so far: the table's slots are `0 .. next`.
    next: usize,
}

/// One handle table's growth record (MM5, KSC4): the slots the table has grown (`events`), the count the last settle with its job saw (`settled`) and whether
/// the table is clamped (its job could not pay). The kernel reads it with no lock at the end of every call, through the process's address-space cell
/// (which owns it; the table holds a share), so a call that grew nothing in its own process's table costs two loads, whatever any other table does.
/// It is the record of one table (OD275: a cost that follows the objects of the call, not those of the rest of the system).
// (`core`'s atomics, not `crate::sync`'s: the model checkers' atomics cannot be built in a static, and these counters are no part of a modelled protocol)
pub struct Growth {
    events: core::sync::atomic::AtomicU64,
    settled: core::sync::atomic::AtomicU64,
    clamped: core::sync::atomic::AtomicBool,
}

impl Growth {
    pub const fn new() -> Growth {
        Growth {
            events: core::sync::atomic::AtomicU64::new(0),
            settled: core::sync::atomic::AtomicU64::new(0),
            clamped: core::sync::atomic::AtomicBool::new(false),
        }
    }

    /// Does the table have growth its job has not been charged for, or is it clamped (every settle looks again until a grant)? Two loads.
    pub fn unsettled(&self) -> bool {
        use core::sync::atomic::Ordering::Acquire;
        self.events.load(Acquire) != self.settled.load(Acquire) || self.clamped.load(Acquire)
    }

    /// Slot growths of the table so far.
    pub fn events(&self) -> u64 {
        self.events.load(core::sync::atomic::Ordering::Acquire)
    }

    /// Is the table clamped now?
    pub fn is_clamped(&self) -> bool {
        self.clamped.load(core::sync::atomic::Ordering::Acquire)
    }
}

impl Default for Growth {
    fn default() -> Self {
        Growth::new()
    }
}

/// The next table's identity (L21c): a binding of a port names the table and handle it was made through.
static NEXT_TABLE: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(1);

pub struct HandleTable {
    /// This table's identity, never reused.
    id: u64,
    /// The slots and the free list are in blocks of the stated order (OD227 point 7): a table of 2^24 - 1 slots is megabytes.
    slots: ChunkVec<Slot>,
    free: ChunkVec<u32>,
    limit: usize,
    live: usize,
    /// The generation a new slot starts at (0; a test fast-forwards it to reach retirement without 2^40 reuses).
    first_gen: u64,
    /// The most slots the table may have (`MAX_SLOTS`; a test lowers it to fill the table cheaply).
    slot_cap: usize,
    /// The handle limit the table was made with: `limit` goes down to the slots it has while its job cannot pay for more (MM5).
    full_limit: usize,
    /// Bytes of the table's growth charged to its job's kernel bytes (MM5): what `settle_growth` has charged so far.
    charged: u64,
    /// Whether `settle_growth` has clamped `limit` (counted in `CLAMPED_TABLES`).
    clamped: bool,
    /// Where `drain_some` goes on (T206): the slots below it have been looked at.
    drain_next: usize,
    /// A clone of another table under way (`clone_begin`, KLIM5).
    cloning: Option<Cloning>,
    /// This table's growth record (KSC4); a process's table shares the one its address-space cell keeps (`with_growth`).
    growth: alloc::sync::Arc<Growth>,
    /// The cells readers look the table up in with no lock (OSP3, `kcore::hview`): every change to a slot is written to its cell too. `None`: a table
    /// nobody reads without owning it (the host tests of this crate).
    dir: Option<alloc::sync::Arc<dyn CellDir>>,
}

impl Drop for HandleTable {
    fn drop(&mut self) {
        if self.clamped {
            self.growth
                .clamped
                .store(false, core::sync::atomic::Ordering::Release);
        }
    }
}

impl HandleTable {
    /// A table that holds at most `limit` handles (capped at 2^24 - 1 by the encoding). It grows on demand: nothing is sized for the limit.
    pub fn new(limit: usize) -> HandleTable {
        HandleTable::with_growth(limit, alloc::sync::Arc::new(Growth::new()))
    }

    /// `new`, with the growth record given (a process's table shares the record of its address-space cell, which the kernel reads with no lock, KSC4); allocates nothing.
    pub fn with_growth(limit: usize, growth: alloc::sync::Arc<Growth>) -> HandleTable {
        HandleTable {
            growth,
            id: NEXT_TABLE.fetch_add(1, core::sync::atomic::Ordering::Relaxed),
            slots: ChunkVec::new(),
            free: ChunkVec::new(),
            limit: limit.min(MAX_SLOTS),
            full_limit: limit.min(MAX_SLOTS),
            charged: 0,
            clamped: false,
            live: 0,
            first_gen: 0,
            slot_cap: MAX_SLOTS,
            drain_next: 0,
            cloning: None,
            dir: None,
        }
    }

    /// `with_growth`, with the directory of cells readers look the table up in (OSP3): the table writes every change of a slot to its cell, and its
    /// memory is part of the table's (`slot_bytes`). The directory is the table's alone.
    pub fn with_dir(
        limit: usize,
        growth: alloc::sync::Arc<Growth>,
        dir: alloc::sync::Arc<dyn CellDir>,
    ) -> HandleTable {
        let mut t = HandleTable::with_growth(limit, growth);
        t.dir = Some(dir);
        t
    }

    /// The table's growth record (KSC4).
    pub fn growth(&self) -> &alloc::sync::Arc<Growth> {
        &self.growth
    }

    /// The table's identity (L21c).
    pub fn id(&self) -> u64 {
        self.id
    }

    /// For tests: a table whose new slots start at generation `gen`, so that retirement (the generation reaching 2^40) can be reached in a
    /// few reuses of a slot instead of 2^40.
    pub fn starting_at_generation(limit: usize, gen: u64) -> HandleTable {
        let mut t = HandleTable::new(limit);
        t.first_gen = gen.min(GENERATIONS - 1);
        t
    }

    /// For tests: slots made from now on start at generation `gen` (the boot loader makes the bootstrap handle, value 1, first, then calls this).
    pub fn set_first_generation(&mut self, gen: u64) {
        self.first_gen = gen.min(GENERATIONS - 1);
    }

    /// For tests: lower the most slots the table may have (so a full table of retired slots is cheap to build).
    pub fn with_slot_cap(mut self, cap: usize) -> HandleTable {
        self.slot_cap = cap.min(MAX_SLOTS);
        self
    }

    /// Make room, in memory, for `n` more handles: the slots they may need and the free list that gives them back, so that neither growing nor
    /// closing a handle can fail for lack of memory after this returned `Ok` (KT9: a message must not be lost, nor a handle leaked, because an
    /// allocation failed half-way).
    pub fn reserve(&mut self, n: usize) -> Result<(), Status> {
        let before = self.slot_bytes();
        let r = self.reserve_room(n);
        // (KSC4: capacity that grew is growth to settle even if the call then fails before it pushes a slot)
        if self.slot_bytes() != before {
            self.growth
                .events
                .fetch_add(1, core::sync::atomic::Ordering::AcqRel);
        }
        r
    }

    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: free.len() <= slots.len(), and both are below the encoding's 8191 slots
    fn reserve_room(&mut self, n: usize) -> Result<(), Status> {
        let fresh = n.saturating_sub(self.free.len());
        self.slots
            .try_reserve(fresh)
            .map_err(|_| Status::NoMemory)?;
        // the free list can hold every slot there will be
        self.free
            .try_reserve(self.slots.len() + fresh - self.free.len())
            .map_err(|_| Status::NoMemory)?;
        // the readers' cells cover every slot there will be (OSP3: a cell is written where the slot is, so a slot made later finds its cell)
        if let Some(dir) = &self.dir {
            dir.extend(self.slots.len() + fresh)?;
        }
        Ok(())
    }

    /// The memory the table's two vectors hold, in bytes: their capacity, not their length (they grow by doubling, then a block at a time,
    /// and the memory is held whether or not it is used), each block as the allocator charges it (`job::charged_bytes`: its size class, or
    /// its run of frames; T254).
    pub fn slot_bytes(&self) -> u64 {
        self.slots
            .heap_bytes_with(crate::job::charged_bytes)
            .saturating_add(self.free.heap_bytes_with(crate::job::charged_bytes))
            .saturating_add(self.dir.as_ref().map_or(0, |d| d.bytes()))
    }

    /// Bytes of growth charged so far.
    pub fn charged(&self) -> u64 {
        self.charged
    }

    /// Settle the table's growth with its job (MM5): `charge(n)` asks the ledger for `n` more bytes and says whether it was granted. A
    /// refusal keeps the table from growing further (its handle limit drops to the slots it has: the free slots stay usable, a new one
    /// is QUOTA) until a later call is granted; the growth that already happened stays pending, so the overshoot is bounded by one
    /// call's insertions (per thread: threads of one process that each have an unsettled call add up, bounded by the thread limit). Called after the calls that can insert, never in the middle of one.
    pub fn settle_growth(&mut self, charge: impl FnOnce(u64) -> bool) {
        use core::sync::atomic::Ordering::{AcqRel, Acquire, Release};
        // (the growth the record counts now is the growth this settle sees: a slot is added only in a section that holds the table's lock, as this runs)
        let seen = self.growth.events.load(Acquire);
        let have = self.slot_bytes();
        let pending = have.saturating_sub(self.charged);
        if pending == 0 || charge(pending) {
            if pending > 0 {
                self.charged = have;
            }
            self.limit = self.full_limit;
            if self.clamped {
                self.clamped = false;
                self.growth.clamped.store(false, Release);
            }
        } else {
            self.limit = self.slots.len().max(self.live).min(self.full_limit);
            if !self.clamped {
                self.clamped = true;
                self.growth.clamped.store(true, Release);
            }
        }
        // (a refusal is not unsettled growth for the fast path to find: the table is clamped, which it reads, until a later settle is granted)
        self.growth.settled.fetch_max(seen, AcqRel);
    }

    pub fn len(&self) -> usize {
        self.live
    }

    pub fn is_empty(&self) -> bool {
        self.live == 0
    }

    /// How many more handles fit: the limit, and also the slots that can still be handed out
    /// (a slot that has been through every generation is retired for good, so a table can run out of
    /// slots while far below its limit; `insert` must then fail, and callers that checked `room`
    /// must not find it failing).
    pub fn room(&self) -> usize {
        // (a limit that dropped (a clamp) leaves `live` above it: no room)
        self.limit.saturating_sub(self.live).min(self.slots_left())
    }

    /// Slots that can still be handed out (free ones and unused ones).
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: the free list and the slot table are both at most SLOT_MASK long
    fn slots_left(&self) -> usize {
        self.free.len() + self.slot_cap.saturating_sub(self.slots.len())
    }

    fn decode(&self, h: Handle) -> Option<usize> {
        let value = h.0;
        let slot = (value & SLOT_MASK).checked_sub(1)? as usize;
        let gen = value >> SLOT_BITS;
        let s = self.slots.get(slot)?;
        (s.gen == gen && s.entry.is_some()).then_some(slot)
    }

    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: gen < GENERATIONS and slot < SLOT_MASK, so the encoded value fits in 64 bits
    fn encode(slot: usize, gen: u64) -> Handle {
        Handle((gen << SLOT_BITS) | (slot as u64 + 1))
    }

    /// Look up a handle.
    #[allow(clippy::expect_used, clippy::indexing_slicing)] // INVARIANT: the slot was decoded from a handle and bounds-checked against the table just above, and its entry was checked occupied before decoding succeeded
    pub fn get(&self, h: Handle) -> Result<Entry, Status> {
        let slot = self.decode(h).ok_or(Status::BadHandle)?;
        Ok(self.slots[slot].entry.expect("decoded slot is occupied"))
    }

    /// Add a handle that takes over the caller's reference to `obj`. The registry is a parameter so that the sweep's write barrier cannot be
    /// forgotten (MM10): while a sweep runs, a new handle shades its object, or a handle moved out of a queued message could hide the
    /// object from the marker.
    pub fn insert<B: Barrier + ?Sized>(
        &mut self,
        reg: &mut B,
        obj: ObjId,
        rights: Rights,
    ) -> Result<Handle, Status> {
        let h = self.insert_unpublished(reg, obj, rights)?;
        let gen = h.0 >> SLOT_BITS;
        self.publish_set(Self::slot_of(h), gen, Entry { obj, rights });
        Ok(h)
    }

    /// [`insert`](Self::insert) without the readers' cell.
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: s is a free slot index or the new last slot; live is at most the table's limit
    fn insert_unpublished<B: Barrier + ?Sized>(
        &mut self,
        reg: &mut B,
        obj: ObjId,
        rights: Rights,
    ) -> Result<Handle, Status> {
        if self.cloning.is_some() {
            return Err(Status::BadState);
        }
        if self.live >= self.limit {
            return Err(Status::Quota);
        }
        // (SW1: the new handle shades its object before the table holds it; a section that holds this table's `HT` and the registry's mark. The negative
        // control leaves it out: a handle moved out of a queued message mid-sweep then loses its object)
        // (the registry is in hand: `Registry::shade` marks the object black and puts it on the marker's work list, so it costs the marker no scan for greys.
        // `Shared::shade` (grey) is only for a barrier that has no registry)
        // (OSP6's negative control `fault-copy-no-barrier` leaves it out too: with the take-out's, the whole barrier of a handle moved out of a queue)
        if !cfg!(any(
            feature = "fault-insert-no-shade",
            feature = "fault-copy-no-barrier"
        )) {
            reg.shade(obj);
        }
        let entry = Some(Entry { obj, rights });
        let slot = match self.free.pop() {
            Some(s) => {
                self.slots[s as usize].entry = entry;
                s as usize
            }
            None => {
                // (retired slots stay in the vector, so the slot numbers must still fit)
                if self.slots.len() >= self.slot_cap {
                    return Err(Status::Quota);
                }
                self.reserve(1)?;
                self.growth
                    .events
                    .fetch_add(1, core::sync::atomic::Ordering::AcqRel);
                self.slots
                    .try_push(Slot {
                        gen: self.first_gen,
                        entry,
                    })
                    .reserved();
                self.slots.len() - 1
            }
        };
        self.live += 1;
        Ok(Self::encode(slot, self.slots[slot].gen))
    }

    /// [`insert`](Self::insert) of a handle that **nothing can name until [`publish`](Self::publish)**: the entry holds its reference and is a root of
    /// the collector's scan like any other (`objects`), and it counts against the limit, but no value finds it (`get`, `close`, `duplicate`, a transfer
    /// and the readers' cells answer as for a free slot), a clone does not copy it, and only [`take_hidden`](Self::take_hidden) gives it back. A read
    /// that has a message's handles to hand over while it copies the message's bytes with no lock (IPF1, OD326 (5)) puts them in so: a failed copy puts
    /// the message back with every one of them, whatever other threads of the process did meanwhile. The value returned is the one `publish` makes live.
    pub fn insert_hidden<B: Barrier + ?Sized>(
        &mut self,
        reg: &mut B,
        obj: ObjId,
        rights: Rights,
    ) -> Result<Handle, Status> {
        let h = self.insert_unpublished(reg, obj, rights)?;
        if let Some(s) = self.slots.get_mut(Self::slot_of(h)) {
            s.gen |= HIDDEN;
        }
        Ok(h)
    }

    /// Make a hidden handle live: its value now names it (the readers' cell included).
    pub fn publish(&mut self, h: Handle) {
        let slot = Self::slot_of(h);
        let Some(s) = self.slots.get_mut(slot) else {
            return;
        };
        if s.gen != (h.0 >> SLOT_BITS) | HIDDEN {
            debug_assert!(false, "a hidden handle");
            return;
        }
        s.gen &= !HIDDEN;
        let (gen, entry) = (s.gen, s.entry);
        if let Some(e) = entry {
            self.publish_set(slot, gen, e);
        }
    }

    /// Undo an [`insert_hidden`](Self::insert_hidden): the slot is freed (its generation moves on: the value was written for the caller and must never
    /// name anything) and the reference moves back to the caller. The object is shaded as it leaves (SW1's deletion barrier). Nothing was registered
    /// through a handle nothing could name, so no `handle_gone`.
    pub fn take_hidden<B: Barrier + ?Sized>(&mut self, reg: &mut B, h: Handle) -> Option<Entry> {
        let slot = Self::slot_of(h);
        let s = self.slots.get_mut(slot)?;
        if s.gen != (h.0 >> SLOT_BITS) | HIDDEN || s.entry.is_none() {
            debug_assert!(false, "a hidden handle");
            return None;
        }
        s.gen &= !HIDDEN;
        let entry = self.remove(slot);
        reg.shade(entry.obj);
        Some(entry)
    }

    /// The slot a handle value of this table's making names.
    fn slot_of(h: Handle) -> usize {
        ((h.0 & SLOT_MASK) as usize).saturating_sub(1)
    }

    /// The cell of `slot` holds `entry` at `gen` (the readers' copy, OSP3).
    fn publish_set(&self, slot: usize, gen: u64, entry: Entry) {
        if let Some(cell) = self.dir.as_ref().and_then(|d| d.cell(slot)) {
            cell.set(gen, entry);
        }
    }

    /// The cell of `slot` is free and the next handle to name it has generation `next_gen` (`GENERATIONS`: retired).
    fn publish_clear(&self, slot: usize, next_gen: u64) {
        if let Some(cell) = self.dir.as_ref().and_then(|d| d.cell(slot)) {
            cell.clear(next_gen);
        }
    }

    /// Free a slot, returning its entry (the reference moves to the caller).
    #[allow(
        clippy::arithmetic_side_effects,
        clippy::expect_used,
        clippy::indexing_slicing
    )] // INVARIANT: the slot was resolved by `decode` a few lines above (in range and occupied); gen is reset before it can reach GENERATIONS
    fn remove(&mut self, slot: usize) -> Entry {
        let s = &mut self.slots[slot];
        let entry = s.entry.take().expect("occupied");
        s.gen += 1;
        // A slot that has gone through every generation is retired: reusing it would wrap the
        // generation round to values stale handles still hold.
        if s.gen < GENERATIONS {
            self.free.try_push(slot as u32).reserved();
        }
        let next = s.gen;
        self.live -= 1;
        self.publish_clear(slot, next);
        entry
    }

    /// [`close`](Self::close) for a handle **whose value only the kernel's own code holds** (an exception room's handle to its thread): no wait was
    /// registered through it and no binding was made through it, each of which names the value, so its removal is told to nobody and needs no room
    /// for a note (T417: a thread that ends with every allocation refused has none).
    pub fn close_private<T: Object>(
        &mut self,
        reg: &mut crate::object::ObjsCx<'_, T>,
        h: Handle,
    ) -> Result<(), Status> {
        let slot = self.decode(h).ok_or(Status::BadHandle)?;
        let entry = self.remove(slot);
        reg.release(entry.obj);
        Ok(())
    }

    /// Close a handle and release its reference.
    pub fn close<T: Object>(
        &mut self,
        reg: &mut crate::object::ObjsCx<'_, T>,
        h: Handle,
    ) -> Result<(), Status> {
        let slot = self.decode(h).ok_or(Status::BadHandle)?;
        let entry = self.remove(slot);
        reg.handle_gone(entry.obj, self.id, h.0);
        reg.release(entry.obj);
        Ok(())
    }

    /// `close`, but the cascade a last reference starts is paid in bounded slices (T206): this call looks at no more than `RELEASE_UNITS` references and
    /// leaves the rest owed on the registry (`release_step` pays it).
    pub fn close_bounded<T: Object>(
        &mut self,
        reg: &mut crate::object::ObjsCx<'_, T>,
        h: Handle,
    ) -> Result<(), Status> {
        let entry = self.close_entry(reg, h)?;
        reg.release_bounded(entry.obj, crate::object::RELEASE_UNITS);
        Ok(())
    }

    /// The first half of a close (OSP5: `handle_close` with no `OBJ0`, `ipc::hot::close`): the handle out of the table and its removal told to `reg`
    /// (the observers registered through it are woken, and its bindings noted for ending, `Barrier::handle_gone`); the entry, whose reference is now the
    /// caller's to release. BAD_HANDLE, and nothing changed, for a handle the table does not hold.
    pub fn close_entry<B: Barrier + ?Sized>(
        &mut self,
        reg: &mut B,
        h: Handle,
    ) -> Result<Entry, Status> {
        let slot = self.decode(h).ok_or(Status::BadHandle)?;
        let entry = self.remove(slot);
        reg.handle_gone(entry.obj, self.id, h.0);
        Ok(entry)
    }

    /// The rights of a duplicate or a replacement: `SAME`, or a subset of the source's that the object's kind may hold (H3, AC2). A source holds only
    /// bits valid for its kind, so a bit of another kind is a widening and is refused with ACCESS_DENIED like any other.
    fn resolve_rights(old: Rights, requested: Rights, kind_mask: u32) -> Result<Rights, Status> {
        if requested == Rights::SAME {
            Ok(old)
        } else if requested.is_valid_for(kind_mask) && requested.is_subset_of(old) {
            Ok(requested)
        } else {
            Err(Status::AccessDenied)
        }
    }

    /// A second handle to the same object. Needs DUPLICATE; rights can only shrink.
    pub fn duplicate<T: Object>(
        &mut self,
        reg: &mut crate::object::ObjsCx<'_, T>,
        h: Handle,
        rights: Rights,
    ) -> Result<Handle, Status> {
        let entry = self.get(h)?;
        if !entry.rights.contains(Rights::DUPLICATE) {
            return Err(Status::AccessDenied);
        }
        // (SAME keeps the source's rights, which its kind already allows: the object's kind is asked, under its lock, only for a narrowing; OD322)
        let rights = if rights == Rights::SAME {
            entry.rights
        } else {
            Self::resolve_rights(entry.rights, rights, reg.kind_rights_mask_of(entry.obj))?
        };
        if self.room() == 0 {
            return Err(Status::Quota);
        }
        // (the room in memory before the reference is taken, so a failure leaves nothing to undo: KT9)
        self.reserve(1)?;
        if !reg.retain(entry.obj) {
            return Err(Status::BadHandle); // cannot happen: a live handle owns a reference
        }
        self.insert(reg, entry.obj, rights)
    }

    /// The first step of cloning another table into this one (`process_clone_handles`, OD235 (5), OD407 (5), KLIM5): this table, which must never have held a
    /// handle (BAD_STATE: it has slots, or a clone is under way; so no value of this table is ever reused, H2), becomes the clone of a table of `n` slots (the
    /// source's slot count now: a slot the source makes later is not copied, as if it had been opened after the fork). It changes nothing else and allocates
    /// nothing; the steps that follow are [`clone_reserve`](Self::clone_reserve) until it says the room is made and then [`clone_slice`](Self::clone_slice)
    /// until it says the copy is whole. `source_limit` is the most handles the source may hold. `Quota`: the table may not have `n` slots, or holds fewer
    /// handles than the source may. With no slots to copy (`n` is 0) there is nothing to do and the table stays as it is.
    pub fn clone_begin(&mut self, n: usize, source_limit: usize) -> Result<(), Status> {
        if self.live != 0 || !self.slots.is_empty() || self.cloning.is_some() {
            return Err(Status::BadState);
        }
        if n == 0 {
            return Ok(());
        }
        if n > self.slot_cap || self.limit < n.min(source_limit) {
            return Err(Status::Quota);
        }
        self.cloning = Some(Cloning {
            len: n,
            reserved: 0,
            next: 0,
        });
        Ok(())
    }

    /// Is a clone of another table under way in this one (`clone_begin` has run and `clone_slice` has not said the copy is whole)? Nothing can be inserted
    /// and the process cannot start until it is over.
    pub fn is_cloning(&self) -> bool {
        self.cloning.is_some()
    }

    /// The most handles the table may hold (what it was made with: the clamp that follows a refused charge is not counted).
    pub fn handle_limit(&self) -> usize {
        self.full_limit
    }

    /// The second step of a clone: make room, [`CLONE_RESERVE`] slots at most a call, for the slots the clone will have (their vector, the free list and the readers'
    /// cells, OSP3), so that [`clone_slice`](Self::clone_slice) allocates nothing and can fail for nothing. **Every step pays for what it made**: it asks
    /// `charge(n)` for the bytes the table holds beyond what it is charged for, as kernel bytes of the table's job, so a clone abandoned part way (its
    /// process ended, the caller was killed) holds nothing the ledger does not know, and a table's teardown credits what it was charged. `Ok(true)`: the room
    /// is made and paid for; `Ok(false)`: call again. On an error (`NoMemory`; or `charge`'s) the step's room is given back (by blocks, at most the step's), the
    /// clone is over, and the table keeps the room the earlier steps made and paid for (it is empty and may be cloned into again, or used as any table whose
    /// capacity is paid for); the readers' cells of the failed step stay (that memory never shrinks): they are pending growth, at most the step's, which the
    /// table's own next settle charges (KSC4). The work of a step is bounded by [`CLONE_RESERVE`] slots (a table's bytes are a sum over its middle
    /// directories, not its leaves), whatever the size of the clone.
    pub fn clone_reserve(
        &mut self,
        mut charge: impl FnMut(u64) -> Result<(), Status>,
    ) -> Result<bool, Status> {
        let Some(c) = self.cloning else {
            return Err(Status::BadState);
        };
        if c.reserved >= c.len {
            return Ok(true);
        }
        let upto = c.len.min(c.reserved.saturating_add(CLONE_RESERVE));
        // (the vectors are empty until the first slice: a reserve of `upto` slots in all)
        let made = self
            .slots
            .try_reserve(upto)
            .and_then(|()| self.free.try_reserve(upto))
            .map_err(|_| Status::NoMemory)
            .and_then(|()| match &self.dir {
                Some(dir) => dir.extend(upto),
                None => Ok(()),
            });
        let paid = made.and_then(|()| {
            let more = self.slot_bytes().saturating_sub(self.charged);
            if more > 0 {
                charge(more)?;
                self.charged = self.charged.saturating_add(more);
            }
            Ok(())
        });
        if let Err(e) = paid {
            self.clone_abort(c.reserved);
            return Err(e);
        }
        self.cloning = Some(Cloning {
            reserved: upto,
            ..c
        });
        Ok(upto >= c.len)
    }

    /// Give up a clone whose room is being made (nothing is copied yet): the table is empty and may be cloned into again; the room made so far, which is paid for,
    /// stays. `BadState` once the copy has begun (the table then holds handles of the source's, and stays as it is until its teardown) or when no clone is under way.
    pub fn clone_cancel(&mut self) -> Result<(), Status> {
        match self.cloning {
            Some(c) if c.next == 0 => {
                self.cloning = None;
                Ok(())
            }
            _ => Err(Status::BadState),
        }
    }

    /// A clone given up during its reserve (nothing was copied, no reference taken): the step's room goes back, down to `keep` slots, which the earlier steps made and paid
    /// for stay.
    fn clone_abort(&mut self, keep: usize) {
        self.cloning = None;
        self.slots.trim(keep);
        self.free.trim(keep);
        // (cells made by the step stay, and are bytes the table holds that its job has not been charged for: growth to settle, KSC4)
        if self.slot_bytes() > self.charged {
            self.growth
                .events
                .fetch_add(1, core::sync::atomic::Ordering::AcqRel);
        }
    }

    /// The third step, repeated: copy the next [`CLONE_SLICE`] slots of `src` (the source, whose lock the caller holds as this table's) into this table's, which
    /// has the room for them (`clone_reserve` said so). **Nothing here can fail**: the room is made, a handle that is kept has an object that is there
    /// (the source's handle owns a reference, and the lock keeps it), and the history rule below needs no refusal. Every handle of `src` that has DUPLICATE keeps
    /// its slot, its generation and its rights (and takes a new reference of its object, shaded as any handle is made, SW1); every other slot is empty in the
    /// clone, and a slot whose handle is not copied starts at the generation after it, so the value of a handle that was not copied can never become valid in the
    /// clone by a later insert (H2). A handle to `skip` is not copied either (the clone's own kill-on-close process handle: a copy in its own table would keep it
    /// alive after every outside handle is closed), nor is a hidden entry (it is not a handle yet; its value is spent in the clone as a handle left behind is).
    /// `Ok(true)` when the last slot was copied (the clone is whole and the table is an ordinary one), `Ok(false)` when more remain.
    ///
    /// The clone is **not a snapshot**: each slice is the source as it was when the slice was taken, so a handle closed in the source after its slot was
    /// copied stays here and one opened in a slot not reached yet is copied. No authority is made: every handle copied was held with DUPLICATE at some instant of
    /// the call. The work of a call is bounded by [`CLONE_SLICE`] slots.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: counts are at most MAX_SLOTS; next <= len
    pub fn clone_slice<T: Object>(
        &mut self,
        src: &HandleTable,
        reg: &mut crate::object::ObjsCx<'_, T>,
        skip: Option<crate::object::ObjId>,
    ) -> Result<bool, Status> {
        let Some(mut c) = self.cloning else {
            return Err(Status::BadState);
        };
        if c.reserved < c.len {
            return Err(Status::BadState);
        }
        let end = c.len.min(c.next + CLONE_SLICE);
        for i in c.next..end {
            let from = src
                .slots
                .get(i)
                .map_or((self.first_gen, None), |s| (s.gen, s.entry));
            self.clone_slot(i, from, reg, skip);
        }
        c.next = end;
        if end >= c.len {
            self.cloning = None;
            self.drain_next = 0;
            return Ok(true);
        }
        self.cloning = Some(c);
        Ok(false)
    }

    /// One slot of `clone_slice` (a frame of its own: KT13): slot `i` of the clone, from the source's slot's generation word and entry.
    #[inline(never)]
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: live is at most the slots pushed, at most MAX_SLOTS
    fn clone_slot<T: Object>(
        &mut self,
        i: usize,
        (sgen, entry): (u64, Option<Entry>),
        reg: &mut crate::object::ObjsCx<'_, T>,
        skip: Option<crate::object::ObjId>,
    ) {
        let held = sgen & RESERVED != 0;
        let gen = sgen & !(HIDDEN | RESERVED);
        // (a slot of a first generation above the source's cannot hold a handle here: its value would be one this table could already have issued)
        let keep = entry.filter(|e| {
            sgen & HIDDEN == 0
                && e.rights.contains(Rights::DUPLICATE)
                && Some(e.obj) != skip
                && gen >= self.first_gen
        });
        // (a live handle owns a reference, so the object is there to be retained; a handle that could not be would be one left behind)
        let keep = keep.filter(|e| {
            let held = reg.retain(e.obj);
            debug_assert!(held, "a live handle's object was gone");
            held
        });
        // (a slot held for a call's request is a handle that stays behind too: the clone has no such handle, and the value is spent in it)
        let gen = if (entry.is_some() && keep.is_none()) || held {
            // (a handle that stays behind: its value is spent in the clone, as if it had been closed there)
            gen.saturating_add(1).min(GENERATIONS)
        } else {
            gen
        }
        .max(self.first_gen);
        self.slots.try_push(Slot { gen, entry: keep }).reserved();
        match keep {
            Some(e) => {
                reg.shade(e.obj);
                self.live += 1;
                self.publish_set(i, gen, e);
            }
            None => {
                if gen < GENERATIONS {
                    self.free.try_push(i as u32).reserved();
                }
                self.publish_clear(i, gen);
            }
        }
    }

    /// Swap a handle for one with fewer rights; the old value stops working. On an
    /// error the handle is untouched.
    #[allow(
        clippy::arithmetic_side_effects,
        clippy::expect_used,
        clippy::indexing_slicing
    )] // INVARIANT: the slot was resolved by `decode` just above (in range and occupied); the generation test keeps gen + 1 below GENERATIONS
    pub fn replace<T: Object>(
        &mut self,
        reg: &mut crate::object::ObjsCx<'_, T>,
        h: Handle,
        rights: Rights,
    ) -> Result<Handle, Status> {
        let slot = self.decode(h).ok_or(Status::BadHandle)?;
        let old = self.slots[slot].entry.expect("occupied");
        let mask = reg.kind_rights_mask_of(old.obj);
        let rights = Self::resolve_rights(old.rights, rights, mask)?;
        // Removing may retire this slot (its last generation); then the new handle needs another
        // one, and if there is none the replace must fail with the old handle untouched.
        if self.slots[slot].gen + 1 >= GENERATIONS && self.slots_left() == 0 {
            return Err(Status::Quota);
        }
        // (the room in memory first: the new handle goes into the slot the old one frees, or into a new slot if that one retires)
        self.reserve(1)?;
        let entry = self.remove(slot);
        // the old value stops working: the waiters registered through it are woken (`handle_gone`), and bindings made through it end (L21c)
        reg.handle_gone(entry.obj, self.id, h.0);
        Ok(self
            .insert(reg, entry.obj, rights)
            .expect("a slot was just freed"))
    }

    /// Take a handle out of the table to send it somewhere (needs TRANSFER). The
    /// reference goes with the returned entry.
    #[allow(clippy::expect_used, clippy::indexing_slicing)] // INVARIANT: the slot was resolved by `decode` just above (in range and occupied)
    pub fn remove_for_transfer<B: Barrier + ?Sized>(
        &mut self,
        reg: &mut B,
        h: Handle,
    ) -> Result<Entry, Status> {
        let slot = self.decode(h).ok_or(Status::BadHandle)?;
        if !self.slots[slot]
            .entry
            .expect("occupied")
            .rights
            .contains(Rights::TRANSFER)
        {
            return Err(Status::AccessDenied);
        }
        let entry = self.remove(slot);
        // (the deletion barrier of a sliced sweep, T206: the handle is on its way into a message, perhaps of a queue the marker has already passed, and the
        // table it left may be one whose roots the sweep has not shaded yet; the registry is in hand: black and on the work list)
        reg.shade(entry.obj);
        reg.note_transfer();
        reg.handle_gone(entry.obj, self.id, h.0);
        Ok(entry)
    }

    /// The first step of a transfer that may still be refused (OSP4 re-review finding 1): take `h` out of the table (needs TRANSFER) so that nothing
    /// else can use it, and give its entry, with its reference, to the caller. The slot is held for it: no lookup finds the handle (the readers' cell is
    /// cleared, and `get` answers BAD_HANDLE), no insert takes the slot, and its generation is unchanged, so `restore_transfer` puts the same handle back.
    /// `finish_transfer` ends it. The caller holds this table's lock (`HT`) from here to the end, which is what keeps every other path off the held slot.
    /// The object is shaded as it leaves (SW1's deletion barrier, as `remove_for_transfer`).
    #[allow(clippy::expect_used, clippy::indexing_slicing)] // INVARIANT: the slot was resolved by `decode` just above (in range and occupied)
    pub fn detach_for_transfer<B: Barrier + ?Sized>(
        &mut self,
        reg: &mut B,
        h: Handle,
    ) -> Result<Entry, Status> {
        let slot = self.decode(h).ok_or(Status::BadHandle)?;
        let s = &mut self.slots[slot];
        if !s.entry.expect("occupied").rights.contains(Rights::TRANSFER) {
            return Err(Status::AccessDenied);
        }
        let entry = s.entry.take().expect("occupied");
        let gen = s.gen;
        self.publish_clear(slot, gen);
        reg.shade(entry.obj);
        Ok(entry)
    }

    /// A call's request carrying the handle was queued (CALL3): as [`finish_transfer`](Self::finish_transfer) for what the handle was (`handle_gone`: the waits and
    /// bindings made through it end), but the **slot stays held** (marked [`RESERVED`]), not freed: the request may be withdrawn, which puts the entry back here
    /// ([`restore_held`](Self::restore_held)). The slot is freed by [`release_held`](Self::release_held).
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: `h` was detached from this table, so its slot is in range
    pub fn hold_transfer<B: Barrier + ?Sized>(&mut self, reg: &mut B, h: Handle, obj: ObjId) {
        let slot = ((h.0 & SLOT_MASK) as usize).saturating_sub(1);
        let s = &mut self.slots[slot];
        debug_assert!(
            s.entry.is_none() && s.gen == h.0 >> SLOT_BITS,
            "a detached slot"
        );
        s.gen |= RESERVED;
        reg.note_transfer();
        reg.handle_gone(obj, self.id, h.0);
    }

    /// The slot `hold_transfer` held for `h` is freed (its generation moves on, so the value never names anything again): the call's request can no longer be
    /// withdrawn (it ended, or the server began to read it). False, and nothing changed, for a slot that is not held for `h` (it was freed or restored already: the
    /// call of this is made once per handle of a call, whatever way it went).
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: the slot is in range when `get_mut` found it and live is counted for it; gen is below GENERATIONS while the slot is in use
    pub fn release_held(&mut self, h: Handle) -> bool {
        let slot = Self::slot_of(h);
        let Some(s) = self.slots.get_mut(slot) else {
            return false;
        };
        if s.entry.is_some() || s.gen != (h.0 >> SLOT_BITS) | RESERVED {
            return false;
        }
        s.gen = (s.gen & !RESERVED) + 1;
        if s.gen < GENERATIONS {
            self.free.try_push(slot as u32).reserved();
        }
        let next = s.gen;
        self.live -= 1;
        self.publish_clear(slot, next);
        true
    }

    /// A call's request was withdrawn (CALL3): the entry comes back to the slot `hold_transfer` held for `h`, the same value, with its reference (the message's, given
    /// back). False, and nothing changed, for a slot that is not held for `h`.
    pub fn restore_held(&mut self, h: Handle, entry: Entry) -> bool {
        let slot = Self::slot_of(h);
        let Some(s) = self.slots.get_mut(slot) else {
            return false;
        };
        if s.entry.is_some() || s.gen != (h.0 >> SLOT_BITS) | RESERVED {
            return false;
        }
        s.gen &= !RESERVED;
        s.entry = Some(entry);
        let gen = s.gen;
        self.publish_set(slot, gen, entry);
        true
    }

    /// Slots held for calls' requests ([`hold_transfer`](Self::hold_transfer)): a walk, for the tests and audits.
    pub fn held_slots(&self) -> usize {
        self.slots
            .iter()
            .filter(|s| s.gen & RESERVED != 0 && s.entry.is_none())
            .count()
    }

    /// A refused transfer: the handle `detach_for_transfer` took out is back, the same value with the same entry and its reference (the caller's).
    #[allow(clippy::indexing_slicing)] // INVARIANT: `h` was detached from this table, so its slot is in range
    pub fn restore_transfer(&mut self, h: Handle, entry: Entry) {
        let slot = ((h.0 & SLOT_MASK) as usize).saturating_sub(1);
        let s = &mut self.slots[slot];
        debug_assert!(
            s.entry.is_none() && s.gen == h.0 >> SLOT_BITS,
            "a detached slot"
        );
        s.entry = Some(entry);
        let gen = s.gen;
        self.publish_set(slot, gen, entry);
    }

    /// A transfer made: the slot `detach_for_transfer` held is freed (its generation moves on, so the value stops working), and the waiters and bindings
    /// made through the handle end (`handle_gone`, as for `remove_for_transfer`). The reference went with the message.
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: `h` was detached from this table, so its slot is in range and counted live; gen is below GENERATIONS while the slot is in use
    pub fn finish_transfer<B: Barrier + ?Sized>(&mut self, reg: &mut B, h: Handle, obj: ObjId) {
        let slot = ((h.0 & SLOT_MASK) as usize).saturating_sub(1);
        let s = &mut self.slots[slot];
        debug_assert!(
            s.entry.is_none() && s.gen == h.0 >> SLOT_BITS,
            "a detached slot"
        );
        s.gen += 1;
        if s.gen < GENERATIONS {
            self.free.try_push(slot as u32).reserved();
        }
        let next = s.gen;
        self.live -= 1;
        self.publish_clear(slot, next);
        reg.note_transfer();
        reg.handle_gone(obj, self.id, h.0);
    }

    /// Undo an `insert` whose handle the caller never saw (OD161: a read whose copy of the handle numbers failed puts the message's handles back):
    /// the slot is freed and its reference moves back to the caller, whatever the rights. The barriers are those of `remove_for_transfer`.
    pub fn take_back<B: Barrier + ?Sized>(
        &mut self,
        reg: &mut B,
        h: Handle,
    ) -> Result<Entry, Status> {
        let slot = self.decode(h).ok_or(Status::BadHandle)?;
        let entry = self.remove(slot);
        reg.shade(entry.obj);
        reg.handle_gone(entry.obj, self.id, h.0);
        Ok(entry)
    }

    /// Check that `h` is live and transferable without removing it.
    pub fn check_transferable(&self, h: Handle) -> Result<Entry, Status> {
        let entry = self.get(h)?;
        if entry.rights.contains(Rights::TRANSFER) {
            Ok(entry)
        } else {
            Err(Status::AccessDenied)
        }
    }

    /// The directory of cells readers look this table up in, if it has one (OSP3).
    pub fn dir(&self) -> Option<&alloc::sync::Arc<dyn CellDir>> {
        self.dir.as_ref()
    }

    /// Every object this table refers to (the roots for `Registry::sweep`).
    pub fn objects(&self) -> impl Iterator<Item = ObjId> + '_ {
        self.slots.iter().filter_map(|s| s.entry.map(|e| e.obj))
    }

    /// How many slots the table has (free ones included): the length a root scan in slices walks (T206).
    pub fn slot_count(&self) -> usize {
        self.slots.len()
    }

    /// The objects of the handles in slots `from .. to` (a root scan a slice at a time: a handle made or moved while it goes shades its own object,
    /// so a slot the scan has passed or not reached makes no difference).
    pub fn objects_in(&self, from: usize, to: usize) -> impl Iterator<Item = ObjId> + '_ {
        // (started at `from`'s place, no walk over the blocks before it, then a block at a time: KT5)
        self.slots
            .iter_range(from, to)
            .filter_map(|s| s.entry.map(|e| e.obj))
    }

    /// Every live handle value in this table (for tests and audits).
    pub fn handle_values(&self) -> impl Iterator<Item = Handle> + '_ {
        self.slots
            .iter()
            .enumerate()
            .filter(|(_, s)| s.entry.is_some() && s.gen & HIDDEN == 0)
            .map(|(i, s)| Self::encode(i, s.gen))
    }

    /// Close everything (process death).
    pub fn drain<T: Object>(&mut self, reg: &mut crate::object::ObjsCx<'_, T>) {
        while !self.drain_some(reg, usize::MAX) {}
    }

    /// Look at up to `budget` slots, closing the handles in them, going on from where the last call stopped (T206: a process's teardown closes a table of
    /// thousands in slices, with the lock let go between them; a table that was mostly holes costs as many slices as it has slots, never one long one).
    /// True when the whole table has been looked at, and then the cursor starts again (a drained table that gains handles drains again). The table must not
    /// gain handles between the slices of one drain (its process is gone).
    #[allow(clippy::indexing_slicing, clippy::arithmetic_side_effects)] // INVARIANT: slot < slots.len() (loop bound); looked <= budget
    pub fn drain_some<T: Object>(
        &mut self,
        reg: &mut crate::object::ObjsCx<'_, T>,
        budget: usize,
    ) -> bool {
        let mut looked = 0usize;
        // (what an earlier slice's release left owed is paid first)
        if !reg.release_step(budget.min(crate::object::RELEASE_UNITS)) {
            return false;
        }
        while self.drain_next < self.slots.len() {
            if looked >= budget {
                return false;
            }
            let slot = self.drain_next;
            self.drain_next += 1;
            looked += 1;
            // (a slot held for a call's request: the process is ending, so the call can no longer be withdrawn; the slot is freed, as `release_held` would)
            if self.slots[slot].entry.is_none() && self.slots[slot].gen & RESERVED != 0 {
                let h = Self::encode(slot, self.slots[slot].gen & !RESERVED);
                self.release_held(h);
            }
            if self.slots[slot].entry.is_some() {
                self.slots[slot].gen &= !HIDDEN;
                let gone = Self::encode(slot, self.slots[slot].gen);
                let entry = self.remove(slot);
                reg.handle_gone(entry.obj, self.id, gone.0);
                if !reg.release_bounded(entry.obj, crate::object::RELEASE_UNITS) {
                    return false;
                }
            }
        }
        self.drain_next = 0;
        true
    }
}

impl Lookup for HandleTable {
    fn get(&self, h: Handle) -> Result<Entry, Status> {
        Self::get(self, h)
    }

    fn id(&self) -> u64 {
        self.id
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ipc::event_create;

    /// A table whose slot vector is full of retired slots (the state `handle_replace` can drive a
    /// table to after 2^31 calls, review 2026-11-14): `room` must say so and nothing that checked it
    /// may panic; a replace that would retire the last usable slot fails with the handle untouched.
    #[test]
    fn a_table_out_of_slots_refuses_instead_of_panicking() {
        let mut own_reg = crate::ipc::KOwned::new();
        let mut reg = own_reg.cx();
        let mut t = HandleTable::new(64).with_slot_cap(8);
        // slot 0 is free but on its last generation; every other slot is retired
        t.slots
            .try_push(Slot {
                gen: GENERATIONS - 1,
                entry: None,
            })
            .unwrap();
        t.free.try_push(0).unwrap();
        for _ in 1..8 {
            t.slots
                .try_push(Slot {
                    gen: GENERATIONS,
                    entry: None,
                })
                .unwrap();
        }
        assert_eq!(t.room(), 1, "one usable slot, far below the limit");
        let h = event_create(&mut reg, &mut t).unwrap();
        assert_eq!(t.room(), 0, "no slot left");
        assert_eq!(event_create(&mut reg, &mut t), Err(Status::Quota), "create");
        assert_eq!(
            t.duplicate(&mut reg, h, Rights::SAME),
            Err(Status::Quota),
            "duplicate"
        );
        assert_eq!(
            t.replace(&mut reg, h, Rights::SAME),
            Err(Status::Quota),
            "replace would retire the slot with nowhere to go"
        );
        assert!(t.get(h).is_ok(), "the handle survived the failed replace");
        let live_before = reg.live();
        let _ = t.duplicate(&mut reg, h, Rights::SAME);
        assert_eq!(reg.live(), live_before, "no object leaked");
        t.drain(&mut reg);
    }

    /// IPF1: a hidden handle has a value that names nothing until it is published; it is in the collector's roots and counts against the table; a
    /// clone does not copy it; taken back, its value is spent.
    #[test]
    fn a_hidden_handle_names_nothing_until_it_is_published() {
        let mut own_reg = crate::ipc::KOwned::new();
        let mut reg = own_reg.cx();
        let mut t = HandleTable::new(64);
        let e = event_create(&mut reg, &mut t).unwrap();
        let obj = t.get(e).unwrap().obj;
        let h = t.insert_hidden(&mut reg, obj, Rights::EVENT).unwrap();
        assert_eq!(t.get(h), Err(Status::BadHandle));
        assert_eq!(t.close(&mut reg, h), Err(Status::BadHandle));
        assert_eq!(
            t.duplicate(&mut reg, h, Rights::SAME),
            Err(Status::BadHandle)
        );
        assert_eq!(t.len(), 2, "it counts");
        assert_eq!(t.objects().count(), 2, "it is a root");
        assert!(t.handle_values().eq([e]), "it is not a handle yet");
        t.publish(h);
        assert_eq!(t.get(h).unwrap().obj, obj);
        let gone = t.insert_hidden(&mut reg, obj, Rights::EVENT).unwrap();
        assert_eq!(t.take_hidden(&mut reg, gone).unwrap().obj, obj);
        assert_eq!((t.len(), t.get(gone)), (2, Err(Status::BadHandle)));
        let next = t.insert(&mut reg, obj, Rights::EVENT).unwrap();
        assert_ne!(next, gone, "the value is spent");
        // (a clone does not copy a hidden handle, and its value is spent there; a drain gives its reference back)
        let held = t.insert_hidden(&mut reg, obj, Rights::EVENT).unwrap();
        let mut dst = HandleTable::new(64);
        dst.clone_begin(t.slot_count(), 64).unwrap();
        while !dst.clone_reserve(|_| Ok(())).unwrap() {}
        while !dst.clone_slice(&t, &mut reg, None).unwrap() {}
        assert_eq!(dst.len(), 3, "the three live handles, not the hidden one");
        assert_eq!(dst.get(held), Err(Status::BadHandle));
        dst.drain(&mut reg);
        t.drain(&mut reg);
    }
}
