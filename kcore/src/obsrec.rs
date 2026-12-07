//! The observer records (OSP4 phase 2, SCHED-SMP-SPEC amendment of 2026-12-04 (b)): one per admitted thread, in a table of **fixed capacity** that lives
//! in a registry's [`crate::object::Shared`], so a call reaches them with a shared reference. Each field is an atomic: a record is read and written only by
//! the holder of the lock of the object whose list it is on (or, for a record on no list, by its own thread's admission and registration, under the
//! registry's owner), so the atomics need no ordering stronger than `Relaxed` of their own; the lock that is held orders them.
//!
//! The capacity is set when the table is made (the kernel: the thread backstop, at boot, before the table is shared; the host tests: a small default,
//! grown while the registry is its only owner). A record is handed out at a thread's admission and given back at its retirement.

use crate::object::ObjId;
use crate::observe::{ObsKind, Tid, Via};
use alloc::boxed::Box;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed};

/// No record (the end of a list or a chain).
pub const NIL: u32 = u32::MAX;

/// An object's list of observers (arrival order): its first and last records, `NIL` for none. Kept where the object's waiters are locked: in its slot
/// (under `OBJ`), or, for a port, with its ready list (under `PORTQ`, `Object::q_list`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ObsList {
    pub head: u32,
    pub tail: u32,
}

impl ObsList {
    pub const EMPTY: ObsList = ObsList {
        head: NIL,
        tail: NIL,
    };
}

impl Default for ObsList {
    fn default() -> Self {
        ObsList::EMPTY
    }
}

/// What a registered record waits on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct On {
    pub obj: ObjId,
    pub kind: ObsKind,
    pub via: Via,
}

/// A copy of one record.
#[derive(Clone, Copy, Debug)]
pub struct Rec {
    pub thread: Tid,
    pub on: Option<On>,
    /// The next and the previous record on the object's list (arrival order).
    pub next: u32,
    pub prev: u32,
    /// The next waiter for the same call (same end, same transaction id): the chain of a call entry.
    pub cnext: u32,
    /// The record is on a list kept under the object's second lock (a port's waiters, `PORTQ`), not in its slot.
    pub q: bool,
}

impl Rec {
    pub const fn fresh(thread: Tid) -> Rec {
        Rec {
            thread,
            on: None,
            next: NIL,
            prev: NIL,
            cnext: NIL,
            q: false,
        }
    }
}

/// One record's cell.
struct Cell {
    thread: AtomicU64,
    on: AtomicBool,
    q: AtomicBool,
    obj_index: AtomicU32,
    obj_gen: AtomicU64,
    /// The kind's tag in the high half, its mask or transaction id in the low.
    kind: AtomicU64,
    via_table: AtomicU64,
    via_handle: AtomicU64,
    next: AtomicU32,
    prev: AtomicU32,
    cnext: AtomicU32,
    /// A wake of this record found no room in a caller's answer (`Shared::take_owed`).
    owed: AtomicBool,
}

impl Cell {
    fn new() -> Cell {
        Cell {
            thread: AtomicU64::new(u64::MAX),
            on: AtomicBool::new(false),
            q: AtomicBool::new(false),
            obj_index: AtomicU32::new(0),
            obj_gen: AtomicU64::new(0),
            kind: AtomicU64::new(0),
            via_table: AtomicU64::new(0),
            via_handle: AtomicU64::new(0),
            next: AtomicU32::new(NIL),
            prev: AtomicU32::new(NIL),
            cnext: AtomicU32::new(NIL),
            owed: AtomicBool::new(false),
        }
    }
}

fn kind_word(k: ObsKind) -> u64 {
    match k {
        ObsKind::Mask(m) => u64::from(m),
        ObsKind::Poller(m) => (1u64 << 32) | u64::from(m),
        ObsKind::Call(t) => (2u64 << 32) | u64::from(t),
    }
}

fn kind_of(w: u64) -> ObsKind {
    let arg = w as u32;
    match w >> 32 {
        0 => ObsKind::Mask(arg),
        1 => ObsKind::Poller(arg),
        _ => ObsKind::Call(arg),
    }
}

/// The records (see the module comment).
pub struct RecArena {
    /// Blocks of at most a block's bytes each (`chunkvec::BLOCK_BYTES`, OD227 point 7: no table grows as one run past the stated order), made
    /// once with the arena; they never move or grow, so a record is reached with `&self` from any hart.
    blocks: Box<[Box<[Cell]>]>,
    len: usize,
}

/// Records in one block of the arena.
const PER_BLOCK: usize = {
    let n = crate::chunkvec::BLOCK_BYTES / core::mem::size_of::<Cell>();
    if n == 0 {
        1
    } else {
        n
    }
};

impl RecArena {
    /// A table of `cap` records.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: PER_BLOCK is at least 1; the counts are at most `cap`
    pub fn new(cap: usize) -> RecArena {
        let nblocks = cap.div_ceil(PER_BLOCK);
        let mut blocks = alloc::vec::Vec::with_capacity(nblocks);
        let mut left = cap;
        while left > 0 {
            let n = left.min(PER_BLOCK);
            let mut v = alloc::vec::Vec::with_capacity(n);
            v.resize_with(n, Cell::new);
            blocks.push(v.into_boxed_slice());
            left -= n;
        }
        RecArena {
            blocks: blocks.into_boxed_slice(),
            len: cap,
        }
    }

    /// How many records the table holds.
    pub fn capacity(&self) -> usize {
        self.len
    }

    /// Record `i`'s cell.
    fn cell(&self, i: usize) -> Option<&Cell> {
        self.blocks.get(i / PER_BLOCK)?.get(i % PER_BLOCK)
    }

    /// A copy of record `i` (None past the capacity).
    pub fn get(&self, i: u32) -> Option<Rec> {
        let c = self.cell(i as usize)?;
        let on = c.on.load(Relaxed).then(|| On {
            obj: ObjId::from_parts(c.obj_index.load(Relaxed), c.obj_gen.load(Relaxed)),
            kind: kind_of(c.kind.load(Relaxed)),
            via: Via {
                table: c.via_table.load(Relaxed),
                handle: c.via_handle.load(Relaxed),
            },
        });
        Some(Rec {
            thread: c.thread.load(Relaxed),
            on,
            next: c.next.load(Relaxed),
            prev: c.prev.load(Relaxed),
            cnext: c.cnext.load(Relaxed),
            q: c.q.load(Relaxed),
        })
    }

    /// Store `r` as record `i` (nothing past the capacity).
    pub fn set(&self, i: u32, r: Rec) {
        let Some(c) = self.cell(i as usize) else {
            return;
        };
        c.thread.store(r.thread, Relaxed);
        self.set_on(i, r.on);
        c.next.store(r.next, Relaxed);
        c.prev.store(r.prev, Relaxed);
        c.cnext.store(r.cnext, Relaxed);
        c.q.store(r.q, Relaxed);
    }

    /// Whether record `i` is on a list under the object's second lock.
    pub fn set_q(&self, i: u32, q: bool) {
        if let Some(c) = self.cell(i as usize) {
            c.q.store(q, Relaxed);
        }
    }

    /// What record `i` waits on.
    pub fn set_on(&self, i: u32, on: Option<On>) {
        let Some(c) = self.cell(i as usize) else {
            return;
        };
        if let Some(on) = on {
            c.obj_index.store(on.obj.index(), Relaxed);
            c.obj_gen.store(on.obj.gen(), Relaxed);
            c.kind.store(kind_word(on.kind), Relaxed);
            c.via_table.store(on.via.table, Relaxed);
            c.via_handle.store(on.via.handle, Relaxed);
        }
        c.on.store(on.is_some(), Relaxed);
    }

    /// The thread of record `i`.
    pub fn thread(&self, i: u32) -> Option<Tid> {
        self.cell(i as usize).map(|c| c.thread.load(Relaxed))
    }

    /// The link fields of record `i`.
    pub fn next(&self, i: u32) -> u32 {
        self.cell(i as usize).map_or(NIL, |c| c.next.load(Relaxed))
    }
    pub fn set_next(&self, i: u32, v: u32) {
        if let Some(c) = self.cell(i as usize) {
            c.next.store(v, Relaxed);
        }
    }
    pub fn set_prev(&self, i: u32, v: u32) {
        if let Some(c) = self.cell(i as usize) {
            c.prev.store(v, Relaxed);
        }
    }
    pub fn cnext(&self, i: u32) -> u32 {
        self.cell(i as usize).map_or(NIL, |c| c.cnext.load(Relaxed))
    }
    pub fn set_cnext(&self, i: u32, v: u32) {
        if let Some(c) = self.cell(i as usize) {
            c.cnext.store(v, Relaxed);
        }
    }

    /// Flag record `i` owed (a wake that found no room in a caller's answer). Whether it already was.
    pub fn set_owed(&self, i: u32) -> bool {
        self.cell(i as usize)
            .is_some_and(|c| c.owed.swap(true, Relaxed))
    }

    /// Take record `i`'s owed flag: whether it was set.
    pub fn take_owed(&self, i: u32) -> bool {
        self.cell(i as usize)
            .is_some_and(|c| c.owed.swap(false, Relaxed))
    }

    /// Is record `i` flagged owed?
    pub fn is_owed(&self, i: u32) -> bool {
        self.cell(i as usize).is_some_and(|c| c.owed.load(Relaxed))
    }

    /// A table of `cap` records holding this one's first records (growth, while the registry is the table's only owner).
    pub fn grown(&self, cap: usize) -> RecArena {
        let a = RecArena::new(cap.max(self.capacity()));
        for i in 0..self.capacity() {
            let i = i as u32;
            if let Some(r) = self.get(i) {
                a.set(i, r);
            }
            if self.is_owed(i) {
                a.set_owed(i);
            }
        }
        a
    }
}
