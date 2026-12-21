//! The kernel's lock type and lock-order checker (SCHED-SMP-SPEC 3.3 and 3.4, OD95).
//!
//! * [`Class`] is the planned hierarchy: a hart holding class *n* may take only classes numbered above *n*. A class
//!   may be taken twice only where the table says so ([`Class::allows_two`]), in ascending instance order (strictly, but for one equality of `PI`: [`PI_SATURATED_INSTANCE`]).
//! * [`Held`] is the checker's per-hart stack (`MAX_HELD` deep: the sum of the classes' limits) of what the hart holds, and the pure rule
//!   [`Held::check`] that the kernel's lock sites call through [`Machine::acquired`]. A release of a lock the hart does not hold
//!   panics ([`Held::pop`]), for every class but the console's.
//! * [`Spin`] is a fair (ticket) spinlock over [`kcore::ticket`] that saves and restores the interrupt state through a
//!   [`Machine`], tells the checker, and hands out a guard. It is **not** reentrant (the console lock keeps its own
//!   reentrancy).
//!
//! This is the one pure-side crate that contains `unsafe` (the lock's `UnsafeCell`), run under Miri, loom and shuttle.
#![cfg_attr(
    not(test),
    deny(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::indexing_slicing,
        clippy::arithmetic_side_effects,
        clippy::panic,
        clippy::unreachable,
        clippy::undocumented_unsafe_blocks
    )
)] // KT3 (KERNEL-V1-SPEC 7.4); sites that remain carry `#[allow] // INVARIANT:`
#![no_std]
extern crate alloc;

pub mod aslock;
pub mod aspool;
pub mod census;
pub mod epoch;
pub mod famtab;
pub mod holdtab;
#[cfg(feature = "host-cell")]
pub mod hostcell;
pub mod htcell;
pub mod htdir;
pub mod iodir;
pub mod jobdir;
pub mod kdomain;
pub mod objcells;
pub mod owner;
pub mod ptab;
pub mod slotpool;
pub mod stats;
pub mod ttab;
pub mod waitlist;
pub mod workq;
use core::cell::UnsafeCell;
use core::marker::PhantomData;
use core::ops::{Deref, DerefMut};
use kcore::ticket::{Depth, Ticket};
pub use owner::{Mirrored, OwnerCell};

/// The lock classes in acquisition order (SCHED-SMP-SPEC 3.3, amended 2026-12-04 (b) and 2026-12-06 (e); OSP2, OD318).
///
/// The first class is the collector's (the old global object lock, `OBJ0`, was before it until ODL2 removed it); no lock is over all of the kernel's state.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
#[repr(u8)]
pub enum Class {
    /// The collector's own state (OSP6; OD316): taken by the collector thread, and by a creating call only when it is short of room. Before the
    /// tables and the objects: a pass takes them under it. One instance, never two.
    Collector = 1,
    /// One instance per process (its id): that process's handle table (insert, remove, replace; a lookup takes none, OD276). Two at once, ascending
    /// process id, for a call that moves handles between two tables. Never taken under an `Obj` (a handle moved out of a message is taken out of
    /// the channel under its object's lock, which is let go before the reader's table is taken).
    Ht = 2,
    /// One instance per process (its id): the body of the process's record (OLF1, OD335, SCHED-SMP-SPEC amendment of 2026-12-08 (i)): its live threads, their
    /// stacks, its VMO list and the kernel's ends of its bootstrap and exception channels (`ksys::ProcInner`). After `HT` and before `THREAD`, so before the
    /// objects, the job ledger, `PROCS`, `TT`, `RQ` and the heap, which a holder may take. Never two held; not taken in interrupt context.
    Proc = 3,
    /// One instance per user thread (TTB3, OD315 (8), OD335, SCHED-SMP-SPEC amendment of 2026-12-08 (i)): the thread's user part in its record of the thread table, which is
    /// its suspend state, its parking, its pending exception, its initial and pending registers and its exception room (`ksys::part::UserInner`). The instance is the
    /// thread id. After `HT` (a room's handle is put in a table before the part is taken) and before `AIA` and `OBJ` (SUSPENDED and the thread object's state are raised
    /// under it). Never two held (`allows_two` is false): no operation acts on two threads' user state at once; a walk takes one, lets go, takes the next. Not taken in
    /// interrupt context, but for the slow save of the interrupted thread's own FP and vector state at an interrupt from user mode (amendment (l)).
    Thread = 4,
    /// The interrupt controller's route table (OSP7, OD325): the identities of every interrupt file, each source's route and the vector routes. One
    /// instance, the controller's: a lock per hardware unit (SCHED-SMP-SPEC amendment of 2026-12-06 (e), exception 3). Taken only to **change** a route (ODV2:
    /// an interrupt, a notice, an acknowledgement and a wait read the identities' and the sources' words with no lock). After `HT` (in the order; the device-domain
    /// calls hold no caller's table around it since ODV3, H4) and before the source locks (`IrqSrc`), the objects (a vector's grant reaches its object under it), the ledger and the IOMMU. Never two.
    Aia = 5,
    /// One instance per wired or kernel-owned interrupt source (ODV2, OD325, SCHED-SMP-SPEC amendment of 2026-12-08 (i); the instance is the source number): the look at the
    /// source's route word, the aim of its APLIC target and its unmask, which a release (mask, then end), a move's aim and an install's end of an old route must not
    /// interleave with (LA4 P8, the one-hold property `AIA` gave by being held across all three). A lock per hardware line, not a single-instance lock. After `AIA`
    /// (writers of a route take `AIA` then the source's lock) and before the objects (a taker holds no `OBJ`, and nothing takes `AIA` under it). Taken in interrupt
    /// context (the kernel-source path). Never two held (`allows_two` is false): `evacuate` takes each source's lock in turn.
    IrqSrc = 6,
    /// One instance per object (its `ObjId`): that object's state, its stored signal word and its observers. Two at once, ascending `ObjId` (the two
    /// ends of a pair, an operation on two objects).
    Obj = 7,
    /// One instance per port: its ready list, its waiters, its running count and limit. Never two.
    Portq = 8,
    /// One instance per hart: that hart's timer queue. Never two.
    Timerq = 9,
    /// One instance per bucket of the CPU-clock timer list (K19, ORG2: its index, 64 buckets by a hash of the subject): the timers armed on a CPU clock whose subject
    /// hashes there, and the scheduler's alarm of those subjects, written under it. **Never two held** (`allows_two` is false): a walk takes one bucket, lets
    /// it go, takes the next. Taken from a `timer_set`, `timer_cancel`, `timer_take`, a timer's destruction, a thread's or a process's end, and from the timer
    /// interrupt (`cpu_tick`), with interrupts off, **under the timer's `OBJ`** (a timer's change and its record's sync are one hold: P17); under it the
    /// scheduler's `TT` and `RQ` (the alarm), the heap (a bucket grows at a plan) and nothing earlier. After `TIMERQ`, before `AS`.
    Cputimers = 10,
    As = 11,
    /// One instance per shard of the process table (its index; OLF1): the lock of a **writer** of that shard, `process_create`'s insert and a teardown's
    /// remove. A lookup and a walk take none. Between `AS` and `FUTEX`. Never two held; not taken in interrupt context; nothing is taken or
    /// allocated under it.
    Procs = 12,
    /// One instance per bucket (its index): two at once only in `futex_requeue`, ascending (`allows_two`).
    Futex = 13,
    /// One instance per VMO family (KERNEL-V1-SPEC 4.3, the amendment of 2026-11-30): never two held (`allows_two` is false), so no edge between two
    /// families exists; the instance is the family's tag.
    Vmo = 14,
    /// The VMO store's consumers' state (MLK3, OD347; T305 B, OD213 (7) before): the private lists of families taken off the drain, notice, reclaim and swap queues
    /// (the producers push with no lock, `famtab`), and the frame ledger's audit. Taken alone, never inside a family's lock; under it the epoch's retire (which may
    /// reclaim: the heap and `SLOTLIST`, a leaf) and the heap (the room of its
    /// lists; an allocation short of headroom may charge it, T271 PR B, OD227) and, in the frame ledger's audit alone,
    /// the kernel table's lock and `FRAME` (LGS3: the audit closes the ledger's gate, `kmem::audit_gate`, after it).
    VmoStore = 15,
    /// One instance per job (its index, LGS3, OD342): the job's structure (its limits as set, its own processes, its child jobs) and the read-mostly
    /// words beside it; a charge or a credit takes none (the ledger's counters are atomics). Never two held (`allows_two` is false): a walk of the
    /// job tree takes one job's lock at a time. Taken under an object's, a family's or the VMO store's lock; under it nothing is taken.
    Job = 16,
    /// One instance per thread (TTB2, OD352: the thread's id, `kcore::donate`): the thread's node in the donation graph, its base and effective priority, its one
    /// out-edge and the summary of its donors. An edge is made and ended under two of them, **the lower thread id first** (`allows_two`); a walk along a chain takes
    /// one, lets go, takes the next. Taken under a futex bucket's lock (a PI futex's lock, unlock and cancel), an object's (a `channel_call`'s read) and a VMO
    /// family's (a walk's fence sleeper lends to the walker in the hold that links it, OMM2); under it nothing is taken (thread records are found by an epoch read, and the scheduler is told after the lock is let go).
    Pi = 17,
    /// One instance per shard of the thread table (TTB1, OD315 (8): `klock::ttab`, the shard's index): the lock of a **writer** of that shard, an insert at a spawn or a
    /// remove at a reap. A lookup, a switch and a wake take none (records are read under the epoch). Never two held (`allows_two` is false). Under it only the run queue's
    /// lock (`RQ`, the reap removes the scheduler's record inside it) is taken; nothing is allocated.
    Tt = 18,
    Rq = 19,
    Kstack = 20,
    /// One instance per device domain (ODV4, OD335, SCHED-SMP-SPEC amendment of 2026-12-08 (i); the instance is the domain's slot in the store,
    /// `kcore::iodomain::DomainCell`): that domain's records (its state, page table, I/O address allocator, mappings, fault ring, vectors and files). After
    /// `KSTACK` and before `IOMMU`: a domain's step takes table frames and submits its commands while it holds it (`IODOM` then `IOMMU`); a vector's grant,
    /// move and revoke take it under `AIA`. Nothing takes `OBJ`, `AIA`, an `AS` lock or `VMO` under it. Taken in interrupt context (the fault interrupt
    /// stores a record in the domain's ring). **Never two held** (`allows_two` is false): no step touches two domains.
    Iodom = 21,
    /// The IOMMU unit (IOMMU-SPEC 11.1; ODV4: one instance per unit, `kcore::iodomain::IoUnit`): the device directory, the command and fault queues, the
    /// soft-context ids, the slots' free list and the index from device to domain. Taken to submit commands, write the directory, allocate a soft-context id
    /// or a slot, for a fault record and by an administrative read: never per poll of a fence or per page. After `OBJ` (the fault interrupt raises after it),
    /// `VMO`/`JOB` and `IODOM`, before `FRAME`.
    Iommu = 22,
    /// The object slot table's growth (OD316): taken once per chunk by a refill of a hart's cache of slots that finds the shared list empty, from
    /// wherever a creating call stands (under an object's or a table's lock too). Under it only the memory leaves (`FRAME`, `HEAP`, `PALLOC`) and
    /// the shared list ([`Class::SlotList`], to put the new chunk on it: `slotpool`, OSP5); the chunk's charge is made by the caller before it takes
    /// the lock (OSP5: the chunk's cells are the kernel's own heap, which charges no job under it). Never two.
    SlotGrow = 23,
    /// The frame database's records (reference counts, the IOMMU marks); the free lists are `Palloc`'s (T271, OD224).
    Frame = 24,
    Heap = 25,
    /// The leaf frame allocator (T271, OD224; SCHED-SMP-SPEC 3.3 as amended 2026-11-30): the free frame lists and the refill and drain of
    /// the per-hart frame caches. Taken with interrupts off (the heap refills a slab under it from an interrupt handler too); under it
    /// nothing takes another lock and nothing allocates.
    Palloc = 26,
    Entropy = 27,
    Uart = 28,
    /// The shared free list of object slots (OSP5): the per-hart caches of free slots refill from it and drain to it a batch at a time
    /// (`klock::slotpool`), and a growth of the slot table puts its new chunk on it. A **leaf**: nothing is taken and nothing is allocated under it
    /// (the list is linked through the slots' own cells, so it never needs room), so it may be taken under any lock, `SlotGrow` and `Uart` included.
    /// Never two.
    SlotList = 29,
}

impl Class {
    /// Every class, in order.
    pub const ALL: [Class; 29] = [
        Class::Collector,
        Class::Ht,
        Class::Proc,
        Class::Thread,
        Class::Aia,
        Class::IrqSrc,
        Class::Obj,
        Class::Portq,
        Class::Timerq,
        Class::Cputimers,
        Class::As,
        Class::Procs,
        Class::Futex,
        Class::Vmo,
        Class::VmoStore,
        Class::Job,
        Class::Pi,
        Class::Tt,
        Class::Rq,
        Class::Kstack,
        Class::Iodom,
        Class::Iommu,
        Class::SlotGrow,
        Class::Frame,
        Class::Heap,
        Class::Palloc,
        Class::Entropy,
        Class::Uart,
        Class::SlotList,
    ];

    /// The number `debug_stat` names this class by (`abi::lock_class`): its discriminant, which [`NUMBERED`] pins to the ABI's constant.
    pub const fn number(self) -> usize {
        self as usize
    }
}

/// Every class with its number in `abi::lock_class`, in order. The assertion below fails the build when a class is put into the order (or moved) and the
/// ABI's numbers, which the suite's counters and census readings use, were not moved with it (the obj0-devices smoke, run 48833193399: `IODOM` went in
/// before `PALLOC`, and a test read the heap's takes as the leaf allocator's).
const NUMBERED: [(Class, usize); abi::lock_class::COUNT] = {
    use abi::lock_class as n;
    [
        (Class::Collector, n::COLLECTOR),
        (Class::Ht, n::HT),
        (Class::Proc, n::PROC),
        (Class::Thread, n::THREAD),
        (Class::Aia, n::AIA),
        (Class::IrqSrc, n::IRQSRC),
        (Class::Obj, n::OBJ),
        (Class::Portq, n::PORTQ),
        (Class::Timerq, n::TIMERQ),
        (Class::Cputimers, n::CPUTIMERS),
        (Class::As, n::AS),
        (Class::Procs, n::PROCS),
        (Class::Futex, n::FUTEX),
        (Class::Vmo, n::VMO),
        (Class::VmoStore, n::VMOSTORE),
        (Class::Job, n::JOB),
        (Class::Pi, n::PI),
        (Class::Tt, n::TT),
        (Class::Rq, n::RQ),
        (Class::Kstack, n::KSTACK),
        (Class::Iodom, n::IODOM),
        (Class::Iommu, n::IOMMU),
        (Class::SlotGrow, n::SLOTGROW),
        (Class::Frame, n::FRAME),
        (Class::Heap, n::HEAP),
        (Class::Palloc, n::PALLOC),
        (Class::Entropy, n::ENTROPY),
        (Class::Uart, n::UART),
        (Class::SlotList, n::SLOTLIST),
    ]
};
#[allow(clippy::indexing_slicing, clippy::arithmetic_side_effects)] // INVARIANT: i < NUMBERED.len() == Class::ALL.len() (the first assertion), evaluated at compile time
const _: () = {
    assert!(Class::ALL.len() == abi::lock_class::COUNT);
    let mut i = 0;
    while i < NUMBERED.len() {
        let (class, number) = NUMBERED[i];
        assert!(
            class.number() == number,
            "a lock class's number is not abi::lock_class's"
        );
        assert!(
            Class::ALL[i] as usize == class as usize,
            "abi::lock_class is not in the order of Class::ALL"
        );
        i += 1;
    }
};

impl Class {
    /// May a hart hold two locks of this class at once (in ascending instance order: strictly, but for [`PI_SATURATED_INSTANCE`] twice)? The run queues (migration,
    /// pull), the address spaces (a call that names a target process takes the caller's and the target's, ascending by process id), the handle
    /// tables (a call that moves handles between two processes, ascending by process id), the objects (the two ends of a pair, ascending `ObjId`)
    /// the futex buckets (`futex_requeue` moves sleepers from one bucket to another with both locked, the lower index first, OF4) and the donation nodes (an edge's two
    /// threads, the lower id first, TTB2); every other
    /// class "never two" (3.3).
    pub fn allows_two(self) -> bool {
        matches!(
            self,
            Class::Rq
                | Class::As
                | Class::Kstack
                | Class::Futex
                | Class::Ht
                | Class::Obj
                | Class::Pi
        )
    }

    /// How many locks of this class one hart may hold at once, when `allows_two`: two run queues, two address spaces (a call that names a
    /// target process takes the caller's and the target's, ascending by process id; no call takes more, however many processes there are:
    /// SCHED-SMP-SPEC 3.3 and its amendment of 2026-12-04 (a), T335), two futex buckets, and so on.
    pub const fn most_at_once(self) -> usize {
        match self {
            Class::Kstack => 3, // (the slots, the kernel page table's edits, the kernel's address space: T224)
            _ => 2,
        }
    }

    /// Is a recursive take by the holding hart legal? Only of the console line (a panic breaks it); every other class panics on a recursive take.
    pub fn reentrant(self) -> bool {
        matches!(self, Class::Uart)
    }
}

/// An order violation: taking `taking` (instance `instance`) while holding `held`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Violation {
    pub held: Class,
    pub held_instance: u32,
    pub taking: Class,
    pub instance: u32,
}

/// A switch point was reached inside an epoch read section ([`Held::check_switch_point`]).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Pinned {
    /// The nesting depth of the pins the hart held.
    pub pins: u32,
}

/// The `PI` instance of every thread whose id does not fit below it (ids go to 2^62 - 1, the instance is a `u32`): the ids from `u32::MAX - 1` up all map here, so an edge between two
/// such threads takes two `PI` locks of **equal** instance, which the check accepts for this one instance alone (STR14 review). The order of the two is enforced on the full id by
/// the donation graph (the lower thread id first); the hold nodes' reserved instance is `u32::MAX`, above it. Taking the same lock twice is still refused (the lock's own recursion check).
pub const PI_SATURATED_INSTANCE: u32 = u32::MAX - 1;

/// The instance of the kernel's own handle table, the last of class `HT` (after every process's): a hart may hold it **besides** the two tables the class allows
/// (a call that moves handles between two processes and makes an exception room under an address-space section: `process_start`, ORG4).
pub const KERNEL_HT_INSTANCE: u32 = u32::MAX;

/// The most locks one hart may hold at once: the sum of every class's limit (a bound: most classes allow one, and the order forbids holding more
/// than the classes in a chain).
#[cfg(not(kani))]
#[allow(clippy::indexing_slicing, clippy::arithmetic_side_effects)] // INVARIANT: evaluated at build time: `i` is below `ALL`'s length and the sum is a few dozen
pub const MAX_HELD: usize = {
    let mut n = 0;
    let mut i = 0;
    while i < Class::ALL.len() {
        n += Class::ALL[i].most_at_once();
        i += 1;
    }
    n + 1 // (the kernel's handle table, beside the two `HT` the class allows)
};
/// (Under Kani the stack is 8 deep: the proofs' sequences hold at most five locks, so the capacity never decides an outcome, and
/// the smaller array keeps every symbolic index into it small.)
#[cfg(kani)]
pub const MAX_HELD: usize = 8;

/// What one hart holds: a stack of `(class, instance)`.
#[derive(Clone, Copy, Debug)]
pub struct Held {
    stack: [(Class, u32); MAX_HELD],
    len: usize,
    /// How many epoch read sections ([`epoch`]) the hart is inside (they nest). A pin is in no order and takes no place on the stack: it is held
    /// "like a lock" for one rule, that no switch point is reached inside it ([`Held::switch_point`]).
    pins: u32,
}

impl Default for Held {
    fn default() -> Self {
        Self::new()
    }
}

impl Held {
    pub const fn new() -> Held {
        Held {
            stack: [(Class::Collector, 0); MAX_HELD],
            len: 0,
            pins: 0,
        }
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[allow(clippy::indexing_slicing)] // INVARIANT: len <= MAX_HELD, the stack's length, by `push`
    pub fn holds(&self, class: Class) -> bool {
        self.stack[..self.len].iter().any(|&(c, _)| c == class)
    }

    /// Is the lock `(class, instance)` held?
    #[allow(clippy::indexing_slicing)] // INVARIANT: as `holds`
    pub fn holds_instance(&self, class: Class, instance: u32) -> bool {
        self.stack[..self.len].contains(&(class, instance))
    }

    /// Is a lock of class `a` or of class `b` held? One pass over the stack (the allocator asks on every request, KT5).
    #[allow(clippy::indexing_slicing)] // INVARIANT: as `holds`
    pub fn holds_either(&self, a: Class, b: Class) -> bool {
        self.stack[..self.len]
            .iter()
            .any(|&(c, _)| c == a || c == b)
    }

    /// Would taking `class` (instance 0) now break the order (a held class has a higher number, or it is held already)?
    pub fn violates(&self, class: Class) -> bool {
        self.check(class, 0).is_err()
    }

    /// Would taking `(class, instance)` now be legal? Legal when nothing is held, or the new class is greater than
    /// the top's, or the classes are equal and the table allows two and the instance is greater (or, for `PI`, equal at [`PI_SATURATED_INSTANCE`]), or the class is
    /// reentrant and the hart already holds it (a recursive take: it is not pushed again).
    #[allow(clippy::indexing_slicing)] // INVARIANT: len <= MAX_HELD; the slice is of the entries in use
    pub fn check(&self, class: Class, instance: u32) -> Result<(), Violation> {
        let Some(&(top, top_instance)) = self.stack[..self.len].last() else {
            return Ok(());
        };
        let bad = Violation {
            held: top,
            held_instance: top_instance,
            taking: class,
            instance,
        };
        // the whole stack, not only its top: a reentrant take of a class lower down is still checked against what is
        // held above it
        if class.reentrant() && self.holds(class) {
            // a recursive take of an outer lock while a later one is held is the wrong order too, unless the later
            // classes are the same class (the console re-taken by itself)
            return if top <= class { Ok(()) } else { Err(bad) };
        }
        // ("two" means two: a third lock of the class is refused; the stack is counted only for a second take of a class, every take pays the comparison)
        if class > top
            || (class == top
                && class.allows_two()
                && (instance > top_instance
                    || (class == Class::Pi
                        && instance == top_instance
                        && instance == PI_SATURATED_INSTANCE))
                && self.stack[..self.len]
                    .iter()
                    .filter(|&&(c, _)| c == class)
                    .count()
                    < class.most_at_once().saturating_add(usize::from(
                        class == Class::Ht && instance == KERNEL_HT_INSTANCE,
                    )))
        {
            Ok(())
        } else {
            Err(bad)
        }
    }

    /// Record an acquisition (after `check`). A recursive take of a reentrant class is not pushed again. Panics when
    /// more than [`MAX_HELD`] locks are held.
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: `push` asserts len < MAX_HELD first (a kernel bug panics, with a message): the index and the increment are in range
    pub fn push(&mut self, class: Class, instance: u32) {
        if class.reentrant() && self.holds(class) {
            return;
        }
        assert!(self.len < MAX_HELD, "more than {MAX_HELD} locks held");
        self.stack[self.len] = (class, instance);
        self.len += 1;
    }

    /// Enter an epoch read section (a pin; they nest). It changes no answer of [`Held::check`].
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: the depth of nested pins is a handful; a wrap would need four billion
    pub fn pin(&mut self) {
        self.pins += 1;
    }

    /// Leave an epoch read section. Leaving one that was not entered is a bug and panics, in every build.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: `pins` is at least 1 here, by the assert
    pub fn unpin(&mut self) {
        assert!(self.pins > 0, "left an epoch read section: not pinned");
        self.pins -= 1;
    }

    /// How many epoch read sections the hart is inside.
    pub fn pins(&self) -> u32 {
        self.pins
    }

    /// May the hart reach a switch point now? Not inside a pin: `irq::window()` and `schedule()` each ask (OSP2: a pin never
    /// spans one, so a hart that is pinned and gone for a long time cannot hold back the epoch's advance for ever).
    pub fn check_switch_point(&self) -> Result<(), Pinned> {
        if self.pins == 0 {
            Ok(())
        } else {
            Err(Pinned { pins: self.pins })
        }
    }

    /// [`Held::check_switch_point`], and a panic (in every build, as the order checker's) naming the switch point when the hart is pinned.
    #[track_caller]
    pub fn switch_point(&self, what: &'static str) {
        if let Err(p) = self.check_switch_point() {
            #[allow(clippy::panic)]
            // INVARIANT: a switch point inside an epoch read section is a kernel bug, caught here in every build
            {
                panic!(
                    "{what} reached inside an epoch read section ({} pins held)",
                    p.pins
                );
            }
        }
    }

    /// Record a release. Locks are normally released in reverse order, but any held lock may go (a guard can be
    /// dropped out of order); a lock that is not held (never taken, released twice, or another instance) is a bug and
    /// panics, for every class but the console.
    pub fn pop(&mut self, class: Class, instance: u32) {
        assert!(
            self.release(class, instance),
            "released a {class:?} lock the hart does not hold"
        );
    }

    /// The release `pop` makes: removes `(class, instance)` if held. False (and nothing changed) when it is not held and the class
    /// is not the console's. (A reentrant class is released only at its outermost take, so it is held then too. The console is the
    /// one lenient class: a panic breaks its lock (`console::break_lock`) while another hart may be inside it, and that hart's nested
    /// take then counts as an outermost one and releases the entry early, so its outer release finds nothing: T85 (5).)
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: i is the position of a held entry, below len; len >= 1 when an entry was found
    fn release(&mut self, class: Class, instance: u32) -> bool {
        let at = self.stack[..self.len]
            .iter()
            .rposition(|&(c, i)| c == class && i == instance);
        match at {
            Some(i) => {
                self.stack.copy_within(i + 1..self.len, i);
                self.len -= 1;
                true
            }
            None => class == Class::Uart,
        }
    }
}

/// What the lock needs from the machine. The kernel implements it; host tests use a std, loom or shuttle one.
pub trait Machine {
    /// Disable interrupts; return whether they were on.
    fn irq_save() -> bool;
    /// Restore the state `irq_save` returned.
    fn irq_restore(was: bool);
    /// This hart's index (below the kernel's `MAX_HARTS`).
    fn hart() -> usize;
    /// Between looks at a held lock.
    fn relax();
    /// The checker: the hart is about to take `(class, instance)` (it panics on a violation) ...
    #[track_caller]
    fn acquired(class: Class, instance: u32);
    /// ... and has released it.
    fn released(class: Class, instance: u32);
    /// The machine's clock, for the time a contended take waits (KSC1). The default has none (waits are counted, not timed).
    fn cycles() -> u64 {
        0
    }
    /// The hart took a lock of `class` (KSC1): `contended` says it found the lock held, `waited` is the clock units from its first wait step
    /// to the lock being its own (0 when not contended). The kernel adds them to the hart's [`stats::HartStats`]. Called once per take, with
    /// the lock held and interrupts off.
    fn counted(_class: Class, _contended: bool, _waited: u64) {}
    /// May the hart be moved to another or switched away by the scheduler right now? `epoch::Domain::pin` asserts it is not (a pin stores to the hart's own
    /// record). The kernel answers "interrupts are off" (a thread that is interrupted with them on may resume on another hart, `irq::window`).
    fn preemption_disabled() -> bool {
        true
    }
    /// Does "preemption disabled" mean "interrupts off" on this machine? Then a section that has asserted [`Machine::preemption_disabled`] needs no
    /// [`Machine::irq_save`] of its own to keep a handler on the hart out (the kernel's answer: yes; the default, for a machine that preempts otherwise: no).
    fn preemption_disabled_masks_irqs() -> bool {
        false
    }
    /// The hart is about to take the shared lock of a per-hart cache to refill or drain it (the lock census's refill column, LA1); depth, nested
    /// calls pair up. Interrupts are off. The default counts nothing.
    fn refill_begin() {}
    /// The refill or drain ended ([`Machine::refill_begin`]).
    fn refill_end() {}
    /// The hart entered an epoch read section (every nesting level): the kernel tells its held-lock checker ([`Held::pin`]).
    fn pinned() {}
    /// The hart left one ([`Held::unpin`]).
    fn unpinned() {}
}

/// The calling hart's index as the ticket lock's owner id (`kcore::ticket` keeps `id + 1` in a `u32`, 0 meaning free). Panics
/// on an index that does not fit, which no machine with `MAX_HARTS` harts has: two harts must never share an id (T135, T155).
fn owner_id<M: Machine>() -> u32 {
    let hart = M::hart();
    match u32::try_from(hart) {
        Ok(id) if id < u32::MAX => id,
        #[allow(clippy::panic)]
        // INVARIANT: hart indices are below MAX_HARTS (4096, OD279); an index past u32::MAX - 1 is a kernel bug
        _ => panic!("hart index {hart} has no ticket owner id"),
    }
}

/// A spinlock of a class, protecting a `T`.
pub struct Spin<T, M: Machine> {
    ticket: Ticket,
    class: Class,
    instance: u32,
    value: UnsafeCell<T>,
    _m: PhantomData<fn() -> M>,
}

// SAFETY: `value` is reached only through a guard, and a guard exists only while the ticket lock is held, so there is
// never more than one reference; `T: Send` because the holder may be any hart.
unsafe impl<T: Send, M: Machine> Sync for Spin<T, M> {}
// SAFETY: moving the lock moves the value, which is `Send`.
unsafe impl<T: Send, M: Machine> Send for Spin<T, M> {}

impl<T, M: Machine> Spin<T, M> {
    #[cfg(not(any(loom, shuttle)))]
    pub const fn new(class: Class, instance: u32, value: T) -> Self {
        Spin {
            ticket: Ticket::new(),
            class,
            instance,
            value: UnsafeCell::new(value),
            _m: PhantomData,
        }
    }
    #[cfg(any(loom, shuttle))]
    pub fn new(class: Class, instance: u32, value: T) -> Self {
        Spin {
            ticket: Ticket::new(),
            class,
            instance,
            value: UnsafeCell::new(value),
            _m: PhantomData,
        }
    }

    /// Change the lock's instance (the owner's: `&mut self`, no one else can hold it).
    pub fn set_instance(&mut self, instance: u32) {
        self.instance = instance;
    }

    #[track_caller]
    /// Take the lock: save and disable interrupts, run the order check, spin for the ticket.
    pub fn lock(&self) -> Guard<'_, T, M> {
        let was = M::irq_save();
        M::acquired(self.class, self.instance);
        let me = owner_id::<M>();
        assert!(
            !self.ticket.held_by(me),
            "recursive take of a {:?} lock",
            self.class
        );
        let depth = Depth::new();
        // (KSC1: a take that never has to look twice is uncontended; the wait is timed from its first look)
        let first_wait = core::cell::Cell::new(None::<u64>);
        self.ticket.lock(me, &depth, || {
            if first_wait.get().is_none() {
                first_wait.set(Some(M::cycles()));
            }
            M::relax()
        });
        match first_wait.get() {
            Some(t0) => M::counted(self.class, true, M::cycles().saturating_sub(t0)),
            None => M::counted(self.class, false, 0),
        }
        Guard {
            lock: self,
            depth,
            was,
            _not_send: PhantomData,
        }
    }

    /// Take the lock only if it is free right now.
    pub fn try_lock(&self) -> Option<Guard<'_, T, M>> {
        let was = M::irq_save();
        let me = owner_id::<M>();
        let depth = Depth::new();
        if self.ticket.held_by(me) || !self.ticket.try_lock(me, &depth) {
            M::irq_restore(was);
            return None;
        }
        // (a successful try_lock is a take like any other: the checker sees it after the fact, which is as good for
        // order violations because the violation is a property of the sequence, not of the wait)
        M::acquired(self.class, self.instance);
        M::counted(self.class, false, 0);
        Some(Guard {
            lock: self,
            depth,
            was,
            _not_send: PhantomData,
        })
    }

    /// Does the calling hart hold the lock?
    pub fn held_by_this_hart(&self) -> bool {
        self.ticket.held_by(owner_id::<M>())
    }

    /// The lock's instance (the process id of a handle table's, OSP3).
    pub fn instance(&self) -> u32 {
        self.instance
    }

    /// The value's address, for a holder that proved it holds the lock (`aslock`).
    pub(crate) fn value_ptr(&self) -> *mut T {
        self.value.get()
    }

    /// The value, consuming the lock: no one else can hold it.
    pub fn into_inner(self) -> T {
        self.value.into_inner()
    }

    /// The value, through `&mut self`: no other reference to the lock exists, so no one can hold it.
    pub fn get_mut(&mut self) -> &mut T {
        self.value.get_mut()
    }

    /// Is nobody holding or waiting for the lock?
    pub fn is_free(&self) -> bool {
        self.ticket.is_free()
    }
}

/// A thread's donation node behind a `PI` lock is what `kcore::donate` locks (TTB2).
impl<M: Machine> kcore::donate::NodeMutex for Spin<kcore::donate::DonateNode, M> {
    type Guard<'a>
        = Guard<'a, kcore::donate::DonateNode, M>
    where
        Self: 'a;
    fn lock(&self) -> Self::Guard<'_> {
        Spin::lock(self)
    }
    fn set_instance(&mut self, tid: u64) {
        // (the order check compares instances as `u32`: thread ids are handed out in sequence and stay far below 2^32)
        Spin::set_instance(self, tid as u32);
    }
}

/// The lock is held while this exists.
pub struct Guard<'a, T, M: Machine> {
    lock: &'a Spin<T, M>,
    depth: Depth,
    was: bool,
    /// A guard belongs to the hart (and `Held` stack) that took it: not `Send`.
    _not_send: PhantomData<*mut ()>,
}

// SAFETY: `&Guard` gives `&T` only, so sharing a guard shares `&T`: sound exactly when `T: Sync`.
unsafe impl<T: Sync, M: Machine> Sync for Guard<'_, T, M> {}

impl<T, M: Machine> Deref for Guard<'_, T, M> {
    type Target = T;
    fn deref(&self) -> &T {
        // SAFETY: the guard holds the lock, so no other reference to the value exists.
        unsafe { &*self.lock.value.get() }
    }
}

impl<T, M: Machine> DerefMut for Guard<'_, T, M> {
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: as above, and `&mut self` makes this the only reference through this guard.
        unsafe { &mut *self.lock.value.get() }
    }
}

impl<T, M: Machine> Drop for Guard<'_, T, M> {
    fn drop(&mut self) {
        let me = owner_id::<M>();
        M::released(self.lock.class, self.lock.instance);
        self.lock.ticket.unlock(me, &self.depth);
        M::irq_restore(self.was);
    }
}

/// Bounded proofs of the order table and the held stack (T288; `cargo kani -p klock`, by hand: OD177, OD182). The host tests in
/// `tests/order.rs` check every pair and chain of three at chosen instances; these check every class, every instance below a bound
/// and every interleaving of takes and out-of-order releases up to a depth.
#[cfg(kani)]
#[allow(
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::unwrap_used,
    clippy::panic
)] // INVARIANT: proof harnesses over bounded values (indices below the class count and the stack's length)
mod proofs {
    use super::*;

    /// How many operations a sequence has, and the instances it uses (below the bound: equal, above and below each other).
    const STEPS: usize = 5;
    const INSTANCES: u32 = 3;

    fn any_class() -> Class {
        let i: usize = kani::any();
        kani::assume(i < Class::ALL.len());
        Class::ALL[i]
    }

    /// A legal stack: the classes never descend; equal neighbours are of a class that allows two, in ascending instance; no class is
    /// held more often than it may be. So the top is the greatest entry, which is why `check` may look at the top only.
    fn legal(h: &Held) -> bool {
        let s = &h.stack[..h.len];
        let mut ok = true;
        let mut k = 1;
        while k < s.len() {
            let ((a, ia), (b, ib)) = (s[k - 1], s[k]);
            ok &= a < b
                || (a == b
                    && a.allows_two()
                    && (ia < ib || (a == Class::Pi && ia == ib && ia == PI_SATURATED_INSTANCE)));
            k += 1;
        }
        for &(c, _) in s {
            let n = s.iter().filter(|&&(d, _)| d == c).count();
            ok &= n == 1 || (c.allows_two() && n <= c.most_at_once());
        }
        ok
    }

    /// The order on the classes is a strict total order, and `ALL` lists them in it, numbered 1 to the count (the kernel's masks rely on
    /// the numbers).
    #[kani::proof]
    fn the_classes_are_strictly_and_totally_ordered() {
        let (i, j, k): (usize, usize, usize) = (kani::any(), kani::any(), kani::any());
        let n = Class::ALL.len();
        kani::assume(i < n && j < n && k < n);
        let (a, b, c) = (Class::ALL[i], Class::ALL[j], Class::ALL[k]);
        assert_eq!(a as usize, i + 1);
        // trichotomy, irreflexivity, transitivity, and the order of `ALL`
        assert!(u8::from(a < b) + u8::from(a == b) + u8::from(b < a) == 1);
        assert!(!(a < a));
        if a < b && b < c {
            assert!(a < c);
        }
        assert_eq!(a < b, i < j);
    }

    /// Any sequence of takes (of any class and instance, pushed when `check` allows them) and releases (of any held entry, out of
    /// order too) keeps the stack legal, and no take that `check` accepts is below anything held: the checker never accepts a
    /// descending acquisition, whatever was released before it.
    #[kani::proof]
    #[kani::unwind(7)]
    fn the_held_stack_never_accepts_a_descending_acquisition() {
        let mut h = Held::new();
        let mut step = 0;
        while step < STEPS {
            if kani::any() || h.len == 0 {
                let class = any_class();
                let instance: u32 = kani::any();
                // (the small instances, and the one `PI` instance that may repeat)
                kani::assume(instance < INSTANCES || instance == PI_SATURATED_INSTANCE);
                let again = class.reentrant() && h.holds(class);
                if h.check(class, instance).is_ok() {
                    for &(c, i) in &h.stack[..h.len] {
                        if again {
                            // a recursive take of a reentrant class: nothing above it but itself
                            assert!(c <= class);
                        } else {
                            assert!(
                                c < class
                                    || (c == class
                                        && class.allows_two()
                                        && (i < instance
                                            || (class == Class::Pi
                                                && i == instance
                                                && i == PI_SATURATED_INSTANCE)))
                            );
                        }
                    }
                    let before = h.len;
                    h.push(class, instance);
                    assert_eq!(h.len, if again { before } else { before + 1 });
                }
            } else {
                let at: usize = kani::any();
                kani::assume(at < h.len);
                let (c, i) = h.stack[at];
                h.pop(c, i);
            }
            assert!(legal(&h));
            step += 1;
        }
    }

    /// A release of a lock the hart does not hold panics, for every class but the console, whatever is held (T85 (5)): for every
    /// stack the takes can build and every `(class, instance)`, `release` (which `pop` asserts) succeeds exactly when the entry is
    /// held or the class is the console's; a successful release of a held entry removes that one entry and keeps the rest in order,
    /// and a console release of nothing changes nothing.
    #[kani::proof]
    #[kani::unwind(6)]
    fn a_release_succeeds_exactly_for_a_held_lock_or_the_console() {
        let mut h = Held::new();
        let mut step = 0;
        while step < 4 {
            let (c, i): (Class, u32) = (any_class(), kani::any());
            kani::assume(i < INSTANCES);
            if h.check(c, i).is_ok() {
                h.push(c, i);
            }
            step += 1;
        }
        let (c, i): (Class, u32) = (any_class(), kani::any());
        let before = h;
        let mut held = false;
        let mut k = 0;
        while k < before.len {
            held |= before.stack[k] == (c, i);
            k += 1;
        }
        let ok = h.release(c, i);
        assert_eq!(ok, held || c == Class::Uart);
        if held {
            // the entry is gone (a legal stack holds it once), the others are as they were, in order
            assert_eq!(h.len, before.len - 1);
            let (mut x, mut y) = (0, 0);
            while x < before.len {
                if before.stack[x] != (c, i) {
                    assert!(h.stack[y] == before.stack[x]);
                    y += 1;
                }
                x += 1;
            }
            assert_eq!(y, h.len);
        } else {
            assert_eq!(h.len, before.len);
        }
    }
}
