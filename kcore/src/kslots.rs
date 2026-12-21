//! The kernel-stack slot allocator's bookkeeping (T303, OD210): which slots of the stack window are in use, which are free with their frames
//! still mapped, and which were trimmed (their frames given back, the slot kept for a later stack). The kernel wires it to its page table and the
//! frame database through [`SlotPages`]; the logic is here, so a host model can run it against a reference (`kcore/tests/kslots_model.rs`).
//!
//! A slot is in exactly one of four states: **never made** (at or above [`SlotSet::next`]), **in use** (a stack is out), **free and mapped** (on the
//! free list, with the count of words its free poisoned) or **unmapped** (on the unmapped list: the tables under it stay, its stack pages have no
//! frames). [`SlotSet::mapped`] counts the slots that hold frames, in use or free. A trim ([`SlotSet::trim`]) takes free slots past the high mark
//! ([`SlotSet::keep`]: [`KEEP_MIN`], or a quarter of the stacks in use),
//! unmaps each, has every hart flush ([`SlotPages::flush`]) and only then gives the frames back ([`SlotPages::release`]): TLB2 for the kernel half,
//! as NT frees a kernel stack it no longer caches. A stack is handed out from the free list first, then from the unmapped list with fresh frames
//! mapped into it, then from a slot never made.
//!
//! Neither [`SlotSet::free`] nor [`SlotSet::trim`] allocates (KT9: a stack is freed in the reap's tail with interrupts off): both lists keep room for
//! every slot ever made, reserved by [`SlotSet::take_mapped`] before a new slot is made.

use crate::chunkvec::ChunkVec;
use alloc::vec::Vec;
use falloc::Reserved;

/// The free slots that are never trimmed: a burst of thread exits and creations reuses them with no map and no shootdown.
pub const KEEP_MIN: usize = 64;

/// The most slots one trim unmaps (one shootdown each batch; the caller holds the memory locks for one batch at a time).
pub const TRIM_BATCH: usize = 8;

/// What [`SlotPages::map`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mapped {
    /// The slot's stack pages are mapped to fresh frames.
    Yes,
    /// The tables are there (built now for a new slot, or kept from before), but not the frames: nothing else changed.
    NoFrames,
    /// A new slot's tables could not be built: nothing changed at all.
    NoTables,
}

/// Why [`SlotSet::take_mapped`] gave no slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refused {
    /// Every slot of the window is in use or free (none is unmapped, none is left to make).
    Full,
    /// No memory for the lists' room, the tables or the frames.
    NoMemory,
}

/// The machine side of a slot: its stack pages in the kernel's table.
pub trait SlotPages {
    /// Give the stack pages of `slot` fresh frames. `new`: the slot was never made, and the tables its pages need are built first, all or nothing
    /// ([`Mapped::NoTables`] when they cannot be). On [`Mapped::NoFrames`] the tables stay (kernel table frames are never freed) and no frame is held.
    fn map(&mut self, slot: u32, new: bool) -> Mapped;
    /// Take the frames out of the stack pages of the free slot `slot` (its tables stay), keeping them in hand until [`SlotPages::release`];
    /// `poisoned` is the count of words its free poisoned (T164), to check first.
    fn unmap(&mut self, slot: u32, poisoned: u32);
    /// Every hart forgets the translations of the pages unmapped since the last flush (this hart and every other online one: TLB2).
    fn flush(&mut self);
    /// Give back the frames in hand (they were flushed from every hart).
    fn release(&mut self);
}

/// Who a stack is for (OD294). The window has a part for each: user threads' stacks, as many as the thread backstop allows, and kernel threads' stacks,
/// as many as the kernel's own creators of threads need. Neither part can use the other's slots, so a stream of user threads cannot take the slot a
/// kernel thread needs, and a kernel thread's creation cannot fail for want of a slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    User,
    Kernel,
}

/// The admission of stacks (OD294; MLK4 moved it out of the slot set, which is under a lock, so that a thread's creation and its reap take none): how many stacks of
/// each [`Kind`] are out and the most of each. A user stack counts from its creation until it is freed, which is the reap of its thread: so the threads that live and
/// the threads that ended and are not reaped yet together never pass the user part, which is the thread backstop. [`Admission::admit`] counts a stack against its
/// part when it may (the caller then takes a slot, which exists: the parts add up to the window, and a slot is out only to a counted stack) and
/// [`Admission::release`] undoes it when the stack is freed or was not made. Each is one compare-and-swap loop on the part's word.
#[derive(Debug)]
pub struct Admission {
    user_out: core::sync::atomic::AtomicU32,
    user_cap: core::sync::atomic::AtomicU32,
    kernel_out: core::sync::atomic::AtomicU32,
    kernel_cap: core::sync::atomic::AtomicU32,
}

impl Admission {
    /// Nothing admitted and no room for anything (sized by [`Admission::set_caps`] at boot).
    pub const fn new() -> Admission {
        Admission {
            user_out: core::sync::atomic::AtomicU32::new(0),
            user_cap: core::sync::atomic::AtomicU32::new(0),
            kernel_out: core::sync::atomic::AtomicU32::new(0),
            kernel_cap: core::sync::atomic::AtomicU32::new(0),
        }
    }

    /// An admission of `user` stacks for user threads and `kernel` for kernel threads.
    pub const fn with_caps(user: u32, kernel: u32) -> Admission {
        Admission {
            user_out: core::sync::atomic::AtomicU32::new(0),
            user_cap: core::sync::atomic::AtomicU32::new(user),
            kernel_out: core::sync::atomic::AtomicU32::new(0),
            kernel_cap: core::sync::atomic::AtomicU32::new(kernel),
        }
    }

    /// Size the parts (boot, once, before any stack is admitted).
    pub fn set_caps(&self, user: u32, kernel: u32) {
        use core::sync::atomic::Ordering::Relaxed;
        self.user_cap.store(user, Relaxed);
        self.kernel_cap.store(kernel, Relaxed);
    }

    fn part(
        &self,
        kind: Kind,
    ) -> (
        &core::sync::atomic::AtomicU32,
        &core::sync::atomic::AtomicU32,
    ) {
        match kind {
            Kind::User => (&self.user_out, &self.user_cap),
            Kind::Kernel => (&self.kernel_out, &self.kernel_cap),
        }
    }

    /// May a stack for `kind` be taken? Counts it against its part when it may.
    pub fn admit(&self, kind: Kind) -> bool {
        use core::sync::atomic::Ordering::{AcqRel, Acquire, Relaxed};
        let (out, cap) = self.part(kind);
        let cap = cap.load(Relaxed);
        out.try_update(AcqRel, Acquire, |n| (n < cap).then(|| n.saturating_add(1)))
            .is_ok()
    }

    /// A counted stack of `kind` is freed, or was not made.
    pub fn release(&self, kind: Kind) {
        use core::sync::atomic::Ordering::{AcqRel, Acquire};
        let (out, _) = self.part(kind);
        let was = out.try_update(AcqRel, Acquire, |n| Some(n.saturating_sub(1)));
        debug_assert!(was != Ok(0), "a stack released that was not admitted");
    }

    /// The stacks counted out for `kind`.
    pub fn out(&self, kind: Kind) -> u32 {
        self.part(kind)
            .0
            .load(core::sync::atomic::Ordering::Acquire)
    }
}

impl Default for Admission {
    fn default() -> Self {
        Self::new()
    }
}

/// The slots of the window. See the module comment.
pub struct SlotSet {
    max: u32,
    next: u32,
    mapped: u32,
    /// The two lists, in blocks of the stated order (OD227 point 7), grown as slots are made (the window of a 4 GiB machine has 65,602 slots with the self-tests' part).
    free: ChunkVec<(u32, u32)>,
    unmapped: ChunkVec<u32>,
}

impl SlotSet {
    /// A window of `max` slots, none made, whose admissions (`admit`) allow `max` user stacks and no kernel one (a model that does not admit uses the
    /// slots directly).
    pub const fn new(max: u32) -> SlotSet {
        SlotSet::with_caps(max, 0)
    }

    /// A window of `user` slots for user threads' stacks and `kernel` for kernel threads', none made.
    pub const fn with_caps(user: u32, kernel: u32) -> SlotSet {
        SlotSet {
            max: user.saturating_add(kernel),
            next: 0,
            mapped: 0,
            free: ChunkVec::new(),
            unmapped: ChunkVec::new(),
        }
    }

    /// Size the window: `user` slots for user threads' stacks and `kernel` for kernel threads' (the kernel sets them once at boot, when it has found the
    /// memory and placed the window, before any slot is made; the admissions are [`Admission`]'s, set from the same two numbers).
    pub fn set_caps(&mut self, user: u32, kernel: u32) {
        debug_assert!(self.next == 0, "the window is sized before its first slot");
        self.max = user.saturating_add(kernel);
    }

    /// Slots the window holds beyond what can be admitted (MLK4): the free slots the harts' caches hold, which no other hart can reach, never leave an
    /// admitted stack without a slot.
    pub fn add_spare(&mut self, n: u32) {
        debug_assert!(self.next == 0, "the window is sized before its first slot");
        self.max = self.max.saturating_add(n);
    }

    /// The slots ever made (the tables under the window cover slots `0..next`, and stay).
    pub fn next(&self) -> u32 {
        self.next
    }

    /// The slots that hold frames: in use, or free and mapped.
    pub fn mapped(&self) -> u32 {
        self.mapped
    }

    /// The free slots that hold frames.
    pub fn free_len(&self) -> usize {
        self.free.len()
    }

    /// The slots made whose frames were given back.
    pub fn unmapped_len(&self) -> usize {
        self.unmapped.len()
    }

    /// The free slots, each with the count of words its free poisoned (for the host model's checks).
    pub fn free_slots(&self) -> Vec<(u32, u32)> {
        self.free.iter().copied().collect()
    }

    /// The unmapped slots (for the host model's checks).
    pub fn unmapped_slots(&self) -> Vec<u32> {
        self.unmapped.iter().copied().collect()
    }

    /// Both lists have room for every slot made, so a free or a trim never allocates (KT9).
    pub fn has_room(&self) -> bool {
        let made = self.next as usize;
        self.free.capacity() >= made && self.unmapped.capacity() >= made
    }

    /// A free slot with its frames still mapped (the most recently freed), with its count of poisoned words; `None` if there is none.
    pub fn take_free(&mut self) -> Option<(u32, u32)> {
        self.free.pop()
    }

    /// A slot with fresh frames mapped into it, for a stack: an unmapped slot if there is one, else a new one. Room on both lists for every slot
    /// that will then be made is reserved first. On a refusal nothing the caller can see changed, except that a new slot whose tables were built
    /// and whose frames were not is made and unmapped.
    pub fn take_mapped(&mut self, pages: &mut impl SlotPages) -> Result<u32, Refused> {
        if let Some(slot) = self.unmapped.pop() {
            return match pages.map(slot, false) {
                Mapped::Yes => {
                    self.mapped = self.mapped.saturating_add(1);
                    Ok(slot)
                }
                Mapped::NoFrames | Mapped::NoTables => {
                    // (no allocation: the slot was just popped)
                    self.unmapped.try_push(slot).reserved();
                    Err(Refused::NoMemory)
                }
            };
        }
        if self.next >= self.max {
            return Err(Refused::Full);
        }
        let made = self.next as usize + 1;
        if self
            .free
            .try_reserve(made.saturating_sub(self.free.len()))
            .is_err()
            || self
                .unmapped
                .try_reserve(made.saturating_sub(self.unmapped.len()))
                .is_err()
        {
            return Err(Refused::NoMemory);
        }
        let slot = self.next;
        match pages.map(slot, true) {
            Mapped::Yes => {
                self.next = slot.saturating_add(1);
                self.mapped = self.mapped.saturating_add(1);
                Ok(slot)
            }
            Mapped::NoFrames => {
                // (its tables were built and stay: the slot is made, with no frames)
                self.next = slot.saturating_add(1);
                self.unmapped.try_push(slot).reserved();
                Err(Refused::NoMemory)
            }
            Mapped::NoTables => Err(Refused::NoMemory),
        }
    }

    /// A stack's slot is free again, its frames still mapped, with the count of words its free poisoned. Never allocates (the list has room for
    /// every slot made).
    pub fn free(&mut self, slot: u32, poisoned: u32) {
        debug_assert!(
            self.free.len() < self.free.capacity(),
            "the free list has room for every slot made"
        );
        self.free.try_push((slot, poisoned)).reserved();
    }

    /// How many free slots stay mapped: [`KEEP_MIN`], or a quarter of the stacks in use if that is more (a machine running many threads keeps a
    /// cache in proportion to them; one whose threads have gone gives the rest back).
    pub fn keep(&self) -> usize {
        let in_use = (self.mapped as usize).saturating_sub(self.free.len());
        KEEP_MIN.max(in_use / 4)
    }

    /// Are more slots free and mapped than [`SlotSet::keep`] says?
    pub fn wants_trim(&self) -> bool {
        self.free.len() > self.keep()
    }

    /// One trim: at most [`TRIM_BATCH`] free slots past [`SlotSet::keep`], the longest free first, are unmapped, flushed from every hart and their
    /// frames given back; the slots go on the unmapped list. Returns how many. Never allocates.
    pub fn trim(&mut self, pages: &mut impl SlotPages) -> usize {
        let n = self.free.len().saturating_sub(self.keep()).min(TRIM_BATCH);
        let mut batch = [(0u32, 0u32); TRIM_BATCH];
        // (the oldest first: from the front, in one pass)
        let mut at = batch.iter_mut();
        self.free.drain_front(n, |from| {
            if let Some(to) = at.next() {
                *to = from;
            }
        });
        self.trim_batch(pages, batch.get(..n).unwrap_or(&[]), true);
        n
    }

    /// Trim the free slot `slot` now, whatever the marks say, and park it: unmapped, flushed and its frames given back like a trimmed slot, but
    /// on no list, so nothing maps it again until [`SlotSet::unpark`] (the self-test of the shootdown, `fault-kstack-trim-no-shootdown`: a
    /// sibling hart keeps reading the slot's address after the trim, and a fresh mapping there would answer it). `false` if it is not free and
    /// mapped. The other free slots keep their order; never allocates.
    pub fn trim_slot_parked(&mut self, pages: &mut impl SlotPages, slot: u32) -> bool {
        let Some(i) = self.free.iter().position(|&(s, _)| s == slot) else {
            return false;
        };
        let Some(one) = self.free.remove(i) else {
            return false;
        };
        self.trim_batch(pages, &[one], false);
        true
    }

    /// A slot parked by [`SlotSet::trim_slot_parked`] goes on the unmapped list. Never allocates.
    pub fn unpark(&mut self, slot: u32) {
        debug_assert!(
            slot < self.next
                && !self.unmapped.contains(&slot)
                && !self.free.iter().any(|&(s, _)| s == slot),
            "slot {slot} parked"
        );
        debug_assert!(
            self.unmapped.len() < self.unmapped.capacity(),
            "the unmapped list has room for every slot made"
        );
        self.unmapped.try_push(slot).reserved();
    }

    /// Unmap every slot of `batch`, one flush for all of them, then the frames back and the slots onto the unmapped list (or onto none:
    /// `listed` false, a parked slot).
    fn trim_batch(&mut self, pages: &mut impl SlotPages, batch: &[(u32, u32)], listed: bool) {
        if batch.is_empty() {
            return;
        }
        for &(slot, poisoned) in batch {
            pages.unmap(slot, poisoned);
        }
        pages.flush();
        pages.release();
        for &(slot, _) in batch.iter().filter(|_| listed) {
            debug_assert!(
                self.unmapped.len() < self.unmapped.capacity(),
                "the unmapped list has room for every slot made"
            );
            self.unmapped.try_push(slot).reserved();
        }
        self.mapped = self
            .mapped
            .saturating_sub(u32::try_from(batch.len()).unwrap_or(u32::MAX));
    }
}
