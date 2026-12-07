//! The kernel's one epoch domain (OSP3, OD276, OD319): the participants are the harts, the items are what the kernel retires through it.
//!
//! [`crate::epoch::Domain`] is the scheme (OSP2); this is the one instance the kernel installs at boot ([`install`]) and the way the rest of the
//! system reaches it without naming the machine: [`pin`] (an epoch read section), [`retire_block`] (a block of a table's directory) and
//! [`retire_slot`] (an object slot, which the registry gives back to its free list only when the epoch says no reader can hold it), and
//! [`reclaim`] at a safe point. With no domain installed (the host tests, which run one thread of control) a pin is nothing and a retired block is
//! freed at once.

use crate::aslock::HookMachine;
use crate::epoch::{Domain, Full, Pin, Retired};
use alloc::boxed::Box;
use core::sync::atomic::{AtomicPtr, Ordering};
use kcore::hview::Cell;

/// What the directory of a handle table holds in a block, so that the block can be freed as what it is.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum BlockKind {
    /// A block of cells.
    Cells,
    /// A block of words (a middle directory's pointers).
    Words,
    /// A block of any type, freed by its own function, held as its address (OSP5: a process table's header record, `crate::ptab::Erased`; an address,
    /// not the pointer, so that the kinds compare as data); the length is unused.
    Erased(usize),
}

/// A block of a handle table's directory, taken out of the directory and waiting to be freed: where it is, how many elements it has and what they are.
/// A plain address and length, so that it is `Copy + Send` (the bag's item): it is freed once, by [`RawBlock::free`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct RawBlock {
    ptr: usize,
    len: usize,
    kind: BlockKind,
}

impl RawBlock {
    /// A block that was made as a `Box<[Cell]>` (or `Box<[usize-sized words]>`) of `len` elements and leaked with `Box::into_raw`, at `ptr`.
    pub(crate) fn new(ptr: usize, len: usize, kind: BlockKind) -> RawBlock {
        RawBlock { ptr, len, kind }
    }

    /// Free the block.
    ///
    /// # Safety
    /// The block was made by `Box::into_raw` of a boxed slice of `len` elements of its kind, has not been freed, and no reader can hold a reference into
    /// it: it is out of its directory and every epoch read section that could have read its address from there has ended (the domain's rule).
    pub(crate) unsafe fn free(self) {
        match self.kind {
            // SAFETY: the caller's contract: `ptr` and `len` are those of a leaked `Box<[Cell]>`, freed here once.
            BlockKind::Cells => drop(unsafe {
                Box::from_raw(core::ptr::slice_from_raw_parts_mut(
                    self.ptr as *mut Cell,
                    self.len,
                ))
            }),
            // SAFETY: as above, for a leaked `Box<[AtomicUsize]>`.
            BlockKind::Words => drop(unsafe {
                Box::from_raw(core::ptr::slice_from_raw_parts_mut(
                    self.ptr as *mut kcore::sync::AtomicUsize,
                    self.len,
                ))
            }),
            BlockKind::Erased(f) => {
                // SAFETY: `f` is the address of an `unsafe fn(usize)` (`retire_erased` made it from one), the function made for the block's type; the
                // caller's contract is that function's.
                unsafe { core::mem::transmute::<usize, unsafe fn(usize)>(f)(self.ptr) }
            }
        }
    }
}

/// What the kernel retires through the domain.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Item {
    /// A block of a handle table's directory.
    Block(RawBlock),
    /// An object slot of the registry that was freed: it may be handed out again once no reader can hold the object that was in it.
    Slot(u32),
}

/// The domain as the kernel instantiates it.
pub type KDomain = Domain<HookMachine, Item>;

static DOMAIN: AtomicPtr<KDomain> = AtomicPtr::new(core::ptr::null_mut());

/// Install the kernel's domain (once, at boot, before any table is read from two harts). The domain lives for good.
pub fn install(d: &'static KDomain) {
    DOMAIN.store(d as *const KDomain as *mut KDomain, Ordering::Release);
}

/// The installed domain, if any.
#[inline]
pub fn domain() -> Option<&'static KDomain> {
    let p = DOMAIN.load(Ordering::Acquire);
    // SAFETY: the pointer is null or was made from a `&'static KDomain` in `install`.
    unsafe { p.as_ref() }
}

/// An epoch read section (nothing when no domain is installed). It ends when dropped, with preemption still disabled and before any switch point.
pub struct Section(#[allow(dead_code)] Option<Pin<'static, HookMachine, Item>>);

/// Enter an epoch read section on this hart (they nest).
#[track_caller]
pub fn pin() -> Section {
    Section(domain().map(|d| d.pin()))
}

/// Begin a grace period (SW1): the tag [`grace_over`] is asked with, `None` with no domain (one thread of control: no section is open elsewhere).
pub fn grace_begin() -> Option<u64> {
    domain().map(|d| d.grace_begin())
}

/// Has the grace period `tag` (from [`grace_begin`]) ended: every epoch read section that began before it has ended? True for `None`.
pub fn grace_over(tag: Option<u64>) -> bool {
    match (domain(), tag) {
        (Some(d), Some(t)) => d.grace_over(t),
        _ => true,
    }
}

/// Is this hart inside a read section? (`false` with no domain.)
pub fn pinned() -> bool {
    domain().is_some_and(|d| d.pinned())
}

/// Retire a block that has been taken out of its directory: freed when no reader can hold it (at once with no domain installed).
///
/// A full bag means a hart was pinned for as long as the bag takes to fill, or no safe point reclaimed: the bag is emptied of what needs no registry
/// (the blocks) here and the retire tried again; a second refusal is a kernel bug and panics with the bag's counters (the item is never dropped).
#[track_caller]
pub(crate) fn retire_block(b: RawBlock) {
    let Some(d) = domain() else {
        // SAFETY: with no domain there is one thread of control: nothing reads the block, and it is out of its directory.
        unsafe { b.free() };
        return;
    };
    retire(d, Item::Block(b));
}

/// Retire a block of any type (a process table's header record, OSP5): freed when no reader can hold it (at once with no domain installed). As
/// [`retire_block`].
#[track_caller]
pub(crate) fn retire_erased(e: crate::ptab::Erased) {
    retire_block(RawBlock::new(
        e.addr(),
        0,
        BlockKind::Erased(e.dropper() as usize),
    ));
}

/// Retire an object slot that the registry freed (its object is gone from it and its generation moved on): the registry takes it back to its
/// free list from [`reclaim`], two epochs later.
#[track_caller]
pub fn retire_slot(index: u32) -> bool {
    let Some(d) = domain() else {
        return false;
    };
    retire(d, Item::Slot(index));
    true
}

/// `retire_slot` for a caller that can wait: `false` (nothing retired) when the bag has no room, which the next safe point's reclaim makes.
#[track_caller]
pub fn try_retire_slot(index: u32) -> bool {
    let Some(d) = domain() else {
        return false;
    };
    let was = <HookMachine as crate::Machine>::irq_save();
    let ok = d.retire(Item::Slot(index)).is_ok();
    <HookMachine as crate::Machine>::irq_restore(was);
    ok
}

#[track_caller]
fn retire(d: &KDomain, item: Item) {
    // (a retire is made with this hart's preemption off: the bag is the hart's own, and a caller that holds no lock, a table's directory reset at a
    // teardown, is still on its thread)
    let was = <HookMachine as crate::Machine>::irq_save();
    retire_off(d, item);
    <HookMachine as crate::Machine>::irq_restore(was);
}

#[allow(clippy::panic)]
// INVARIANT: a refused retire after a reclaim is the epoch contract broken (a section held past its rules); the item cannot be dropped, so this names it
#[track_caller]
fn retire_off(d: &KDomain, item: Item) {
    match d.retire(item) {
        Ok(Retired::Queued | Retired::ReclaimDue) => {}
        Err(Full(item)) => {
            // (the blocks need no registry: free the due ones, then try again)
            d.reclaim(|it| {
                if let Item::Block(b) = it {
                    // SAFETY: the domain gives an item back only when it is two epochs old: no section that began before it was retired is open.
                    unsafe { b.free() }
                } else {
                    // (a slot is for the registry; put it back, there is room: it was just taken from this hart's bag)
                    let _ = d.retire(it);
                }
            });
            if d.retire(item).is_err() {
                panic!("the epoch bag is full: {:?}", d.bag_stats());
            }
        }
    }
}

/// Give back what is due on this hart's bag: blocks are freed, and a slot goes to `slot` (the registry's `reuse_slot`). Called from a safe point,
/// holding nothing of the epoch, with the object lock held where the registry is reached through it.
pub fn reclaim(mut slot: impl FnMut(u32)) -> usize {
    let Some(d) = domain() else {
        return 0;
    };
    d.reclaim(|it| match it {
        Item::Block(b) => {
            // SAFETY: the domain gives an item back only when it is two epochs old.
            unsafe { b.free() }
        }
        Item::Slot(i) => slot(i),
    })
}

/// Does this hart's bag hold anything? The safe point's quick look, on every state section: one load when no bag holds an item, and the hart's own
/// copy of its bag's length otherwise (no section entered, no interrupt state changed: the caller holds the object lock with interrupts off).
#[inline]
pub fn pending() -> bool {
    domain().is_some_and(|d| d.pending_anywhere() && d.pending_here())
}
