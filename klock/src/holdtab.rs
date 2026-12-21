//! The table of the donation graph's hold nodes (STR14, OD444): a node is found by an **index and a generation** in its id, in constant work, with no lock; it is
//! made and retired with **no lock of the kernel's order**: the table has no lock class of its own (INVARIANTS ST2). The one allocation a make may do, a chunk of slots for a hart that
//! has used its own (4 KiB, once in 256 nodes of a hart, never freed before the table), is the heap's, taken under its lock with interrupts off like any allocation.
//!
//! **The id** (a raw 62-bit number; `kcore::donate::hold_id` tags it with bit 63): the hart that made it (bits 51 to 61), a generation (bits 32 to 50) and the index of
//! the node's slot in that hart's slots (bits 0 to 31). A lookup reads the slot at that index in the epoch section it is given, takes the address in it, and
//! checks that the node it finds has this very id: a retired node's id finds nothing (the slot is empty, or holds a later node with another generation). A
//! generation **wraps** (2^19 reuses of one slot, as the thread-table and family tags are places and not identifiers, VID2): a node is found only through an
//! id an edge of the graph holds, and every edge to or from a node is ended before the node is retired, so no id outlives its node by more than a walk's section.
//!
//! **The slots.** Each hart owns a directory of chunks of [`CHUNK`] slots (made by that hart alone, the address published with `Release`, never freed before the table),
//! a list of its free slots and a count of the slots it has handed out for the first time; all of them touched only by the hart, with its interrupts off. A **free** of
//! a slot is made by whoever retires the node, on any hart: it pushes the slot onto the owner's **remote stack** (a Treiber push, one compare-and-swap), and the owner
//! takes the whole stack with one swap when its own list is empty (so no pop is ever made against a head that others push on: no ABA). So a make takes a free slot of
//! this hart, or a slot of a chunk it makes (an allocation, fallible), and a retire is a swap of the slot's address and a push: **no lock is taken by either**, which
//! is why the table is no lock class (INVARIANTS ST2). The chunks are kernel heap, charged to no job: at most `max_per_hart` slots of 16 bytes for each hart (the bound the kernel sets at boot from the thread and object backstops), the slots of a hart never freed once made.
//!
//! **The node** is a record of its own (the id and the value), made before the slot is published and freed through the epoch ([`Retire`]) after the slot is emptied, so
//! a walk that read its address in a section stands on a whole record until the section ends.
//!
//! The model checks are `tests/holdtab_concurrency.rs` (loom and shuttle; negative controls `fault-holdtab-reuse-same-generation` and `fault-holdtab-free-early`) and
//! `tests/holdtab_model.rs` (against a map, with the count of probes a lookup makes).

use crate::ptab::{Erased, Retire, Section};
use crate::Machine;
use alloc::boxed::Box;
use alloc::vec::Vec;
use core::cell::UnsafeCell;
use core::marker::PhantomData;
use kcore::sync::{AtomicU32, AtomicUsize, Ordering};

/// Slots in a chunk of a hart's directory.
#[cfg(not(any(loom, shuttle)))]
pub const CHUNK: usize = 256;
/// (the model checkers count every atomic the table's drop visits as a step: a chunk of four keeps a model within their bounds)
#[cfg(any(loom, shuttle))]
pub const CHUNK: usize = 4;
/// The end of a list of slots (no slot has this index).
const NIL: u32 = u32::MAX;

/// Bits of the generation in an id.
pub const GEN_BITS: u32 = 19;
/// Bits of the hart in an id.
pub const HART_BITS: u32 = 11;
const GEN_MASK: u32 = (1 << GEN_BITS) - 1;
const HART_SHIFT: u32 = 32 + GEN_BITS;

/// A slot: the address of its node (0: none), its generation, and its link on a list of free slots.
struct Slot {
    addr: AtomicUsize,
    /// The generation the slot's next node gets. Written by the one who frees the slot (before it is pushed) and read by the owner (after it took it): the push and
    /// the swap order them.
    gen: AtomicU32,
    link: AtomicU32,
}

/// A node: its id and its value, immutable from the publish.
struct Node<V> {
    id: u64,
    v: V,
}

/// How many bytes a node's own record takes of the heap (before the allocator's rounding): for the kernel's accounting of what a hold's node costs.
pub const fn node_bytes<V>() -> usize {
    core::mem::size_of::<[Node<V>; 1]>()
}

/// Free a node made by [`HoldTab::make`] (a leaked `Box<[Node<V>; 1]>`).
///
/// # Safety
/// `p` is such a node, not freed, that no reader can hold.
unsafe fn drop_node<V>(p: usize) {
    // SAFETY: the caller's contract: `p` came from `Box::into_raw` of a `Box<[Node<V>; 1]>` (`HoldTab::make`) and is freed here once.
    drop(unsafe { Box::from_raw(p as *mut [Node<V>; 1]) });
}

/// What one hart alone touches (interrupts off).
struct Local {
    /// The head of the hart's free slots (linked through [`Slot::link`]).
    head: u32,
    /// Slots handed out for the first time: the next one is `fresh`.
    fresh: u32,
    /// Chunks made.
    chunks: u32,
}

/// One hart's part (a cache line of its own).
#[repr(align(64))]
struct Part {
    /// The chunks' addresses (a leaked boxed slice of [`CHUNK`] slots each), 0 until made; written by the owner, `Release`.
    dir: Box<[AtomicUsize]>,
    local: UnsafeCell<Local>,
    /// Slots freed by other harts (or this one), a Treiber stack linked through [`Slot::link`]: pushed by anyone, taken whole by the owner.
    remote: AtomicU32,
}

/// The table (see the module comment).
pub struct HoldTab<V, M: Machine, R: Retire> {
    parts: Box<[Part]>,
    retire: R,
    live: AtomicUsize,
    _v: PhantomData<fn() -> (V, M)>,
}

// SAFETY: the only non-atomic state is `Part::local`, touched by its own hart with interrupts off (`with_local`) or through `&mut self`; a node's value is shared
// by readers as `&V` (so `V: Sync`) and made on one hart and freed by the epoch on any (so `V: Send`).
unsafe impl<V: Send + Sync, M: Machine, R: Retire + Send + Sync> Sync for HoldTab<V, M, R> {}
// SAFETY: as above.
unsafe impl<V: Send + Sync, M: Machine, R: Retire + Send + Sync> Send for HoldTab<V, M, R> {}

impl<V, M: Machine, R: Retire> HoldTab<V, M, R> {
    /// An empty table for `harts` harts, each with room for `max_per_hart` nodes in all (a make beyond it is refused: `None`), given back through `retire`.
    /// Allocates the directories (boot, and the host tests' worlds).
    pub fn new(harts: usize, max_per_hart: usize, retire: R) -> Self {
        debug_assert!(
            max_per_hart < (1 << 30),
            "a hart's slots are numbered below 2^32, and the table's room is far below it"
        );
        let chunks = max_per_hart.div_ceil(CHUNK).max(1);
        let parts = (0..harts.clamp(1, 1 << HART_BITS))
            .map(|_| {
                let mut dir = Vec::with_capacity(chunks);
                dir.resize_with(chunks, || AtomicUsize::new(0));
                Part {
                    dir: dir.into_boxed_slice(),
                    local: UnsafeCell::new(Local {
                        head: NIL,
                        fresh: 0,
                        chunks: 0,
                    }),
                    remote: AtomicU32::new(NIL),
                }
            })
            .collect();
        HoldTab {
            parts,
            retire,
            live: AtomicUsize::new(0),
            _v: PhantomData,
        }
    }

    /// Run `f` on this hart's local state, interrupts off; `None` for a hart the table has no part for.
    fn with_local<T>(&self, f: impl FnOnce(&Part, &mut Local) -> T) -> Option<T> {
        let was = M::irq_save();
        let r = self.parts.get(M::hart()).map(|p| {
            // SAFETY: part `h` is reached here by hart `h` alone (`M::hart()` cannot change with interrupts off) and `f` does not come back to `with_local`, so this is
            // the only reference to the cell while it lives; `&mut self` reaches it only when no hart can.
            let l = unsafe { &mut *p.local.get() };
            f(p, l)
        });
        M::irq_restore(was);
        r
    }

    /// The slot `idx` of hart `h`, if its chunk is made.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: CHUNK is a nonzero constant
    fn slot(&self, h: usize, idx: u32) -> Option<&Slot> {
        let part = self.parts.get(h)?;
        let c = part.dir.get(idx as usize / CHUNK)?.load(Ordering::Acquire);
        if c == 0 {
            return None;
        }
        // SAFETY: a published chunk address is a leaked boxed slice of CHUNK slots, never freed before the table, and `idx % CHUNK` is below CHUNK.
        let slots = unsafe { core::slice::from_raw_parts(c as *const Slot, CHUNK) };
        slots.get(idx as usize % CHUNK)
    }

    /// Make the chunk `n` of this hart's directory (fallibly), publish it.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: `n` is below the directory's length
    fn grow(part: &Part, l: &mut Local) -> Option<()> {
        let n = l.chunks as usize;
        let cell = part.dir.get(n)?;
        let mut v: Vec<Slot> = Vec::new();
        v.try_reserve_exact(CHUNK).ok()?;
        for _ in 0..CHUNK {
            v.push(Slot {
                addr: AtomicUsize::new(0),
                gen: AtomicU32::new(0),
                link: AtomicU32::new(NIL),
            });
        }
        let b = v.into_boxed_slice();
        cell.store(Box::into_raw(b) as *mut Slot as usize, Ordering::Release);
        l.chunks += 1;
        Some(())
    }

    /// A free slot of this hart: its own list, else what others freed, else a fresh one (in a chunk made now when the last is used).
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: `fresh` counts slots of made chunks, below 2^32 (the directory is sized below it)
    fn take_slot(&self, h: usize, part: &Part, l: &mut Local) -> Option<u32> {
        if l.head == NIL {
            // (everything the others freed, in one swap: no pop against a pushed-on head)
            // (the negative control `fault-holdtab-push-relaxed`: both ends of the stack Relaxed, so the owner may read a slot's generation and link from before the free)
            #[cfg(not(feature = "fault-holdtab-push-relaxed"))]
            let order = Ordering::Acquire;
            #[cfg(feature = "fault-holdtab-push-relaxed")]
            let order = Ordering::Relaxed;
            l.head = part.remote.swap(NIL, order);
        }
        if l.head != NIL {
            let i = l.head;
            l.head = self.slot(h, i)?.link.load(Ordering::Relaxed);
            return Some(i);
        }
        if (l.fresh as usize) >= (l.chunks as usize) * CHUNK {
            Self::grow(part, l)?;
        }
        let i = l.fresh;
        l.fresh += 1;
        Some(i)
    }

    /// Put a node holding `value` in the table: its id (raw: the caller tags it). `None`: no memory, or the hart's slots are used up; nothing is changed. No lock is
    /// taken.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: the shifts place values masked to their field widths
    pub fn make(&self, value: V) -> Option<u64> {
        let (h, i, gen) = self.with_local(|part, l| {
            let h = M::hart();
            let i = self.take_slot(h, part, l)?;
            let g = self.slot(h, i)?.gen.load(Ordering::Relaxed);
            Some((h, i, g))
        })??;
        let id = ((h as u64) << HART_SHIFT) | (u64::from(gen & GEN_MASK) << 32) | u64::from(i);
        // (the node's room, fallibly: a vector of exactly one element is a box of one)
        let mut room: Vec<Node<V>> = Vec::new();
        if room.try_reserve_exact(1).is_err() {
            self.free_slot(h, i, gen);
            return None;
        }
        room.push(Node { id, v: value });
        let Ok(node): Result<Box<[Node<V>; 1]>, _> = room.into_boxed_slice().try_into() else {
            // (cannot happen: the length is one)
            self.free_slot(h, i, gen);
            return None;
        };
        let slot = self.slot(h, i)?;
        // (the node is whole before its address is: a reader's `Acquire` of the slot sees every write above)
        slot.addr.store(
            Box::into_raw(node) as *mut Node<V> as usize,
            Ordering::Release,
        );
        self.live.fetch_add(1, Ordering::Relaxed);
        Some(id)
    }

    /// The slot `i` of hart `h` is free: push it on the owner's remote stack, its generation moved on first (unless the negative control keeps it).
    fn free_slot(&self, h: usize, i: u32, gen: u32) {
        let (Some(part), Some(slot)) = (self.parts.get(h), self.slot(h, i)) else {
            return;
        };
        #[cfg(not(feature = "fault-holdtab-reuse-same-generation"))]
        slot.gen
            .store(gen.wrapping_add(1) & GEN_MASK, Ordering::Relaxed);
        #[cfg(feature = "fault-holdtab-reuse-same-generation")]
        slot.gen.store(gen, Ordering::Relaxed);
        let mut head = part.remote.load(Ordering::Relaxed);
        #[cfg(not(feature = "fault-holdtab-push-relaxed"))]
        let order = Ordering::Release;
        #[cfg(feature = "fault-holdtab-push-relaxed")]
        let order = Ordering::Relaxed;
        loop {
            slot.link.store(head, Ordering::Relaxed);
            match part
                .remote
                .compare_exchange(head, i, order, Ordering::Relaxed)
            {
                Ok(_) => return,
                Err(now) => head = now,
            }
        }
    }

    /// Split an id into hart, generation and index.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: shifts of a u64 by constants below 64, then masks
    fn split(id: u64) -> (usize, u32, u32) {
        (
            ((id >> HART_SHIFT) & ((1 << HART_BITS) - 1)) as usize,
            ((id >> 32) as u32) & GEN_MASK,
            id as u32,
        )
    }

    /// The value of node `id`, for the length of the section `_s`: no lock, one slot looked at (constant work, however many nodes there are). `None` for an id
    /// that names no live node: a retired one, or one never made.
    pub fn get<'a, S: Section>(&'a self, id: u64, s: &'a S) -> Option<&'a V> {
        self.get_probed(id, s).0
    }

    /// [`HoldTab::get`] with the number of slots it looked at (the tests' count of the work of a lookup).
    pub fn get_probed<'a, S: Section>(&'a self, id: u64, _s: &'a S) -> (Option<&'a V>, usize) {
        let (h, _, i) = Self::split(id);
        let Some(slot) = self.slot(h, i) else {
            return (None, 0);
        };
        let p = slot.addr.load(Ordering::Acquire);
        if p == 0 {
            return (None, 1);
        }
        // SAFETY: `p` was published by a make (a `Release` store after the node was whole, read here with `Acquire`) and is freed only through the epoch after the
        // slot was emptied, so it lives until this section ends; the reference is tied to the section's borrow.
        let n = unsafe { &*(p as *const Node<V>) };
        ((n.id == id).then_some(&n.v), 1)
    }

    /// Retire node `id` (the one who ends it calls it once, after every edge of the graph to and from it is ended), **in an epoch section `_s`** (as a lookup: the slot's node is
    /// read to check its id before it is taken, and a stale id may name a slot whose later node is being reclaimed): the slot is emptied and freed, and the node is given back
    /// through the epoch. Takes no lock of the covered classes. False for an id that names no live node (retired already, or never made).
    pub fn remove<S: Section>(&self, id: u64, _s: &S) -> bool {
        let (h, gen, i) = Self::split(id);
        let Some(slot) = self.slot(h, i) else {
            return false;
        };
        let p = slot.addr.load(Ordering::Acquire);
        if p == 0 {
            return false;
        }
        // SAFETY: as in `get_probed`: the node lives until the retire below is reclaimed, and this caller is the one that ends it.
        if unsafe { &*(p as *const Node<V>) }.id != id {
            return false;
        }
        if slot
            .addr
            .compare_exchange(p, 0, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return false;
        }
        self.live.fetch_sub(1, Ordering::Relaxed);
        self.free_slot(h, i, gen);
        let e = Erased::new(p, drop_node::<V>);
        // (the negative control: the node given back at once, while a reader may stand on it; the model check must catch it)
        #[cfg(not(feature = "fault-holdtab-free-early"))]
        self.retire.retire(e);
        #[cfg(feature = "fault-holdtab-free-early")]
        self.retire.free_now(e);
        true
    }

    /// Live nodes (made and not retired): a look, not a snapshot.
    pub fn live(&self) -> usize {
        self.live.load(Ordering::Relaxed)
    }
}

impl<V, M: Machine, R: Retire> Drop for HoldTab<V, M, R> {
    fn drop(&mut self) {
        for part in self.parts.iter_mut() {
            let made = part.local.get_mut().chunks as usize;
            for cell in part.dir.iter().take(made) {
                let c = cell.load(Ordering::Relaxed);
                if c == 0 {
                    continue;
                }
                // SAFETY: a published chunk address is a leaked boxed slice of CHUNK slots; the table is dropped, so no reader remains.
                let slots = unsafe { core::slice::from_raw_parts(c as *const Slot, CHUNK) };
                for s in slots {
                    let p = s.addr.load(Ordering::Relaxed);
                    if p != 0 {
                        // SAFETY: a live node of this table, freed once, with no reader.
                        unsafe { drop_node::<V>(p) };
                    }
                }
                // SAFETY: the chunk was made by `grow` as a boxed slice of CHUNK slots and is freed once, here.
                drop(unsafe {
                    Box::from_raw(core::ptr::slice_from_raw_parts_mut(c as *mut Slot, CHUNK))
                });
            }
        }
    }
}

/// The value of a retired node that was not yet freed (the model checks mark it before they give it back).
///
/// # Safety
/// `e` is a node of a table whose value type is `V`, not yet freed.
pub unsafe fn retired_value<V>(e: &Erased) -> &V {
    // SAFETY: the caller's contract: the address is a live `Node<V>`.
    unsafe { &(*(e.addr() as *const Node<V>)).v }
}
