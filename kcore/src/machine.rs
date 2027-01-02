//! What the job ledger held that belongs to the machine, not to a job (LGS2, OD313; KERNEL-V1-SPEC 4.7 and its amendment of 2026-12-06 item 1):
//! the commit and its limit ([`crate::commit::Commit`]), the frames of kernel memory jobs pay for (`kernel_frames`, of them the IOMMU's,
//! `io_frames`), the kernel's own accounts ([`Own`]: the heap's and the IOMMU's), the stack slots' frames and the part of them no thread pays
//! for, the heap's account ([`AtomicHeapAccount`]) and the commit charged for promised index leaves not yet handed to it (the grant, OD228),
//! the swap areas' slot maps ([`SwapMap`]) and the pressure cell's input. Every word is an atomic, so the heap and the swap paths reach it
//! with no lock: the kernel keeps a share for good (`kmem::machine`), as it does the job heads, and the job ledger (`kcore::job::Jobs`) keeps
//! another and charges through it.
//!
//! **What is committed** is the root job's pages, `kernel_frames`, the kernel's own charges, the stack slots' frames no thread pays for and the
//! grant: each is charged to the commit when it rises and credited when it falls, so the commit's count is their sum (plus the harts' stock).
//! The accounts themselves are kept beside it, for the reports and the frame ledger's audit (J6).
//!
//! **The pressure input** (OD308, `kcore::pressure`): `room + ordinary headroom - HEADROOM_TARGET`, where the room is the commit's
//! [`Commit::input_room`] and the ordinary headroom is the heap account's own word, read at the same instant: a transfer between the heap's
//! headroom and the free commit is one **move** (the commit's charge or credit and the account's change together: [`Machine::heap_top_up`],
//! [`Machine::heap_credit`], [`Machine::take_heap_grant`]), and the input is read only when no move is under way, so it never sees one half of
//! a transfer. A note stores the reading in the cell and reads again; a reading that changed meanwhile is stored again (two notes on two
//! harts can store in either order, and the later reading wins). A note that meets a move marks it ([`Commit::miss`]) and leaves the reading
//! to the mover if the move is still under way, and every operation here that may have moved takes the mark after it and notes
//! ([`Commit::take_missed`]; a `SeqCst` pair, see `kcore::commit`): no note waits for a move (a move may be under way on the noting hart
//! itself, beneath an interrupt), and none is lost, so at rest the cell holds what the books say.

use crate::commit::{Charged, Commit, Harts};
use crate::heapacct::{AtomicHeapAccount, HEADROOM_TARGET};
use crate::job::{JobError, Own, UNLIMITED};
use crate::pressure::PressureCell;
use crate::swapmap::{SwapMap, SwapStore};
use crate::sync::{AtomicU64, Ordering};

/// The machine's state (see the module comment).
pub struct Machine {
    commit: Commit,
    heap: AtomicHeapAccount,
    swap: SwapMap,
    pressure: Option<&'static PressureCell>,
    kernel_frames: AtomicU64,
    io_frames: AtomicU64,
    own: [AtomicU64; 2],
    /// The stack slots' frames (low 32 bits) and the frames the charged threads pay for (high 32 bits, `STACK_FRAMES` a thread), in one word
    /// (LGS3): the part no thread pays for is `frames - paid`, and every change of either moves the commit by the change of that part, computed
    /// from the pair the change's compare-and-swap replaced, so two changes on two harts (a slot made, a thread charged) move it by their own
    /// differences in either order, with no lock between them.
    stack: AtomicU64,
    grant: AtomicU64,
    /// The RAM pages the kernel manages (KLIM9): written once at boot beside the commit limit, read with no lock; 0 until then.
    ram_pages: AtomicU64,
    /// The most `charged` has stood at, seen at the counter's moves (a charge from a hart's stock moves nothing, and the stock was counted when it
    /// was taken): what the boot's report takes its lowest commit room from.
    most_charged: AtomicU64,
}

impl Machine {
    /// A machine with nothing committed and no limit: the cells `harts` gives, stock taken `batch` pages at a time, the swap bitmaps in
    /// `store`, and the pressure noted in `pressure` (if any).
    #[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under (the one machine is made once, at boot)
    pub fn new(
        harts: alloc::boxed::Box<dyn Harts>,
        batch: u64,
        store: alloc::boxed::Box<dyn SwapStore>,
        pressure: Option<&'static PressureCell>,
    ) -> Machine {
        Machine {
            commit: Commit::new(harts, batch),
            heap: AtomicHeapAccount::new(),
            swap: SwapMap::new(store),
            pressure,
            kernel_frames: AtomicU64::new(0),
            io_frames: AtomicU64::new(0),
            own: [AtomicU64::new(0), AtomicU64::new(0)],
            stack: AtomicU64::new(0),
            grant: AtomicU64::new(0),
            ram_pages: AtomicU64::new(0),
            most_charged: AtomicU64::new(0),
        }
    }

    /// The host's machine: one hart's cell, the commit's batch, the host's swap store (with `std-cells`; none without), no pressure cell.
    pub fn host() -> Machine {
        #[cfg(feature = "std-cells")]
        let store: alloc::boxed::Box<dyn SwapStore> =
            alloc::boxed::Box::new(crate::swapmap::HostStore::default());
        #[cfg(not(feature = "std-cells"))]
        let store: alloc::boxed::Box<dyn SwapStore> =
            alloc::boxed::Box::new(crate::swapmap::NoStore);
        Machine::new(
            alloc::boxed::Box::new(crate::commit::HostHarts::new(1)),
            crate::commit::BATCH,
            store,
            None,
        )
    }

    /// The commit counter.
    pub fn commit(&self) -> &Commit {
        &self.commit
    }

    /// The heap's account.
    pub fn heap(&self) -> &AtomicHeapAccount {
        &self.heap
    }

    /// The swap areas' slot maps.
    pub fn swap(&self) -> &SwapMap {
        &self.swap
    }

    /// The pressure cell, if one is set.
    pub fn pressure(&self) -> Option<&'static PressureCell> {
        self.pressure
    }

    /// The commit's limit.
    pub fn commit_limit(&self) -> u64 {
        self.commit.limit()
    }

    /// The RAM pages the kernel manages, the figure the backstops derive from (KLIM9; 0 before boot sets it).
    pub fn ram_pages(&self) -> u64 {
        self.ram_pages.load(Ordering::Acquire)
    }

    /// Record the RAM pages (once, at boot, beside [`Machine::set_commit_limit`]).
    pub fn set_ram_pages(&self, pages: u64) {
        self.ram_pages.store(pages, Ordering::Release);
    }

    /// Set the RAM part of the commit's limit.
    pub fn set_commit_limit(&self, pages: u64) {
        self.commit.set_ram(pages);
        self.note();
    }

    /// Hart `i`'s stock goes back to the commit (the hart goes offline).
    pub fn drain_hart(&self, i: usize) {
        self.commit.drain_hart(i);
        self.after();
    }

    /// What is committed (exact when nothing runs at the same time).
    pub fn committed(&self) -> u64 {
        self.commit.committed()
    }

    /// The room the commit has (exact when nothing runs at the same time; `UNLIMITED` with no limit).
    pub fn commit_room(&self) -> u64 {
        self.commit.room()
    }

    /// The least commit room there has been (the stock the harts held then counted as used); `UNLIMITED` with no limit. The limit is today's.
    pub fn lowest_room(&self) -> u64 {
        match self.commit.limit() {
            crate::job::UNLIMITED => crate::job::UNLIMITED,
            l => l.saturating_sub(self.most_charged.load(Ordering::Relaxed)),
        }
    }

    /// Charge `n` pages to the commit (a job's pages): `NoCommit` with nothing changed when the machine would pass its limit.
    pub fn charge(&self, n: u64) -> Result<(), JobError> {
        match self.commit.charge(n) {
            // (from stock: no move, and nothing shared touched)
            Ok(Charged::Stock) => Ok(()),
            Ok(Charged::Counter) => {
                self.note();
                Ok(())
            }
            Err(crate::commit::Refused) => {
                // (a refusal drained the cells: moves of its own)
                self.after();
                Err(JobError::NoCommit)
            }
        }
    }

    /// Give `n` pages back to the commit.
    pub fn credit(&self, n: u64) {
        if self.commit.credit(n) == Charged::Counter {
            self.note();
        } else {
            // (a merge's recheck may have drained its cell)
            self.after();
        }
    }

    /// The frames of kernel memory jobs pay for (OD152).
    pub fn kernel_frames(&self) -> u64 {
        self.kernel_frames.load(Ordering::Acquire)
    }

    /// Of those, the IOMMU's.
    pub fn io_frames(&self) -> u64 {
        self.io_frames.load(Ordering::Acquire)
    }

    /// `frames` of kernel memory a job pays for, charged to the commit: `NoCommit` (nothing changed) when the machine has no room.
    pub fn charge_kernel_frames(&self, frames: u64, io: bool) -> Result<(), JobError> {
        self.charge(frames)?;
        self.kernel_frames.fetch_add(frames, Ordering::AcqRel);
        if io {
            self.io_frames.fetch_add(frames, Ordering::AcqRel);
        }
        Ok(())
    }

    /// Give back what `charge_kernel_frames` took.
    pub fn credit_kernel_frames(&self, frames: u64, io: bool) {
        if io {
            sub(&self.io_frames, frames, "IOMMU frames");
        }
        sub(&self.kernel_frames, frames, "kernel frames");
        self.credit(frames);
    }

    /// The kernel's own charge in account `a`.
    pub fn own(&self, a: Own) -> u64 {
        self.own_cell(a).load(Ordering::Acquire)
    }

    fn own_cell(&self, a: Own) -> &AtomicU64 {
        match a {
            Own::Heap => &self.own[0],
            Own::Io => &self.own[1],
        }
    }

    /// Charge `frames` to the kernel's own account `a`: `NoCommit` (nothing changed) when the machine would pass its limit.
    pub fn charge_own(&self, a: Own, frames: u64) -> Result<(), JobError> {
        self.charge(frames)?;
        self.own_cell(a).fetch_add(frames, Ordering::AcqRel);
        Ok(())
    }

    /// As much of `frames` as the commit has room for, charged to account `a` (exactly: no stock); returns it.
    pub fn charge_own_upto(&self, a: Own, frames: u64) -> u64 {
        let n = self.commit.charge_upto(frames);
        self.own_cell(a).fetch_add(n, Ordering::AcqRel);
        if n != 0 {
            self.note();
        } else {
            self.after();
        }
        n
    }

    /// Give back what `charge_own` took.
    pub fn credit_own(&self, a: Own, frames: u64) {
        sub(
            self.own_cell(a),
            frames,
            "the kernel's own charge credited past what was taken",
        );
        self.credit(frames);
    }

    /// The heap's ordinary headroom is topped up by as much of `frames` as the commit allows, in one move (the commit's charge, `Own::Heap`
    /// and the account's headroom: the pressure input sees all or none of it); returns it.
    pub fn heap_top_up(&self, frames: u64) -> u64 {
        self.commit.begin_move();
        let n = self.commit.charge_upto(frames);
        self.own[0].fetch_add(n, Ordering::AcqRel);
        self.heap.top_up(n);
        self.commit.end_move();
        self.note();
        n
    }

    /// Up to `frames` of the heap's ordinary headroom go back to the free commit, in one move; how many (what the headroom had).
    pub fn heap_credit(&self, frames: u64) -> u64 {
        self.commit.begin_move();
        let n = self.heap.take(frames);
        sub(&self.own[0], n, "heap credit past its charge");
        self.commit.credit_exact(n);
        self.commit.end_move();
        self.note();
        n
    }

    /// The heap's ordinary headroom above `target` goes back to the free commit, in one move; how much.
    pub fn heap_surplus(&self, target: u64) -> u64 {
        self.commit.begin_move();
        let n = self.heap.surplus(target);
        sub(&self.own[0], n, "heap surplus past its charge");
        self.commit.credit_exact(n);
        self.commit.end_move();
        self.note();
        n
    }

    /// What the heap drew from the class-N reserve is charged to the commit as far as it allows (no longer the reserve's, OD223), in one
    /// move; how many frames were charged. (A give-back that repaid some of them meanwhile leaves their charge as headroom.)
    pub fn heap_repay(&self, frames: u64) -> u64 {
        self.commit.begin_move();
        let paid = self.commit.charge_upto(frames);
        self.own[0].fetch_add(paid, Ordering::AcqRel);
        let repaid = self.heap.repay(paid);
        if repaid < paid {
            self.heap.top_up(paid.saturating_sub(repaid));
        }
        self.commit.end_move();
        self.note();
        paid
    }

    /// Charge `frames` of commit for the heap's frames of index leaves promised to a VMO (OD228): `NoCommit` (nothing changes) when the machine
    /// would pass its limit. Held as the grant until [`Machine::take_heap_grant`].
    pub fn charge_heap_grant(&self, frames: u64) -> Result<(), JobError> {
        self.charge(frames)?;
        self.grant.fetch_add(frames, Ordering::AcqRel);
        Ok(())
    }

    /// The grant moved into `Own::Heap` and the heap's promised headroom, in one move; how much.
    pub fn take_heap_grant(&self) -> u64 {
        if self.grant.load(Ordering::Acquire) == 0 {
            return 0;
        }
        self.commit.begin_move();
        let n = self.grant.swap(0, Ordering::AcqRel);
        self.own[0].fetch_add(n, Ordering::AcqRel);
        self.heap.grant(n);
        self.commit.end_move();
        self.after();
        n
    }

    /// The grant moved into `Own::Heap` only (a ledger whose heap is the caller's own account: the host tests' models of the kernel's heap).
    pub fn take_heap_grant_own(&self) -> u64 {
        let n = self.grant.swap(0, Ordering::AcqRel);
        self.own[0].fetch_add(n, Ordering::AcqRel);
        n
    }

    /// The grant not yet handed to the heap.
    pub fn heap_grant(&self) -> u64 {
        self.grant.load(Ordering::Acquire)
    }

    /// The frames the kernel-stack slots hold.
    pub fn stack_frames(&self) -> u64 {
        stack_slots(self.stack.load(Ordering::Acquire))
    }

    /// The stack frames no thread pays for, as charged (`frames - paid`, at least 0).
    pub fn stack_own(&self) -> u64 {
        stack_unpaid(self.stack.load(Ordering::Acquire))
    }

    /// The frames the charged threads pay for (`STACK_FRAMES` a thread).
    pub fn stack_paid(&self) -> u64 {
        stack_paid_of(self.stack.load(Ordering::Acquire))
    }

    /// The stack slots now hold `frames` (the stack allocator, as it makes or trims a slot): the part no thread pays for moves the commit by its
    /// change (a rise is charged whatever the limit: the slots are there, OD216).
    pub fn set_stack_frames(&self, frames: u64) {
        let frames = frames.min(u64::from(u32::MAX));
        let mut w = self.stack.load(Ordering::Acquire);
        loop {
            let new = (w & !STACK_LOW) | frames;
            match self
                .stack
                .compare_exchange_weak(w, new, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => {
                    self.move_own(stack_unpaid(w), stack_unpaid(new));
                    return;
                }
                Err(now) => w = now,
            }
        }
    }

    /// The charged threads' frames move by `paid` frames (up: threads charged; down: credited) with no frames of kernel memory of their own (a
    /// charge of `Threads` made apart from `Jobs::charge_thread`): the part no thread pays for, and the commit, follow (a fall is credited, a rise
    /// charged whatever the limit: the slots are there).
    pub fn stack_paid_move(&self, paid: u64, up: bool) {
        let mut w = self.stack.load(Ordering::Acquire);
        loop {
            let new = with_paid(w, paid, up);
            match self
                .stack
                .compare_exchange_weak(w, new, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => {
                    self.move_own(stack_unpaid(w), stack_unpaid(new));
                    return;
                }
                Err(now) => w = now,
            }
        }
    }

    /// The part no thread pays for went from `was` to `own`: the commit moves by the difference.
    fn move_own(&self, was: u64, own: u64) {
        if own > was {
            self.commit.force(own.saturating_sub(was));
            self.note();
        } else if own < was {
            self.credit(was.saturating_sub(own));
        }
    }

    /// A thread charged (`up`) or credited: its stack's `frames` become frames of kernel memory its job pays for (or stop being), the threads'
    /// paid part moves by `paid` (`STACK_FRAMES`), and the part of the slots' frames no thread pays for follows; the commit moves by the net
    /// difference, in one charge (`NoCommit`, nothing changed, when it does not fit) or one credit. A thread that takes a free slot's frames from
    /// the kernel's own charge needs no room in the commit for them. The pair is changed by one compare-and-swap; a charge made for a pair that
    /// changed meanwhile is given back and made again for the new one (LGS3: no ledger lock orders a thread's charge against a slot's change).
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: the terms are frame counts, each below 2^33
    pub fn thread_stack(&self, frames: u64, paid: u64, up: bool) -> Result<(), JobError> {
        let mut w = self.stack.load(Ordering::Acquire);
        loop {
            let new = with_paid(w, paid, up);
            let (was, own) = (stack_unpaid(w), stack_unpaid(new));
            let (rise, fall) = if up {
                (frames + own, was)
            } else {
                (own, was + frames)
            };
            if rise > fall {
                self.charge(rise - fall)?;
            }
            match self
                .stack
                .compare_exchange(w, new, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => {}
                Err(now) => {
                    if rise > fall {
                        self.credit(rise - fall);
                    }
                    w = now;
                    continue;
                }
            }
            if up {
                self.kernel_frames.fetch_add(frames, Ordering::AcqRel);
            } else {
                sub(&self.kernel_frames, frames, "kernel frames");
            }
            if fall > rise {
                self.credit(fall - rise);
            }
            return Ok(());
        }
    }

    /// Set the pressure cell (a machine no one else holds yet: the host tests' ledgers).
    pub fn set_pressure(&mut self, cell: &'static PressureCell) {
        self.pressure = Some(cell);
        self.note();
    }

    /// The commit term of the pressure input (OD308) now: `room + ordinary - HEADROOM_TARGET` (saturating), `UNLIMITED` with no limit, `None`
    /// while a move is under way.
    pub fn pressure_input(&self) -> Option<(u64, u64)> {
        let (room, ordinary) = self.commit.input_room(|| self.heap.ordinary())?;
        let input = match room {
            UNLIMITED => UNLIMITED,
            r => r.saturating_add(ordinary).saturating_sub(HEADROOM_TARGET),
        };
        Some((room, input))
    }

    /// Note the input in the pressure cell (see the module comment): a reading that meets a move is left to the mover while the move is under
    /// way, and made again here if it has ended.
    pub fn note(&self) {
        // (read first: the line is written only on a new high-water mark)
        let charged = self.commit.charged();
        if charged > self.most_charged.load(Ordering::Relaxed) {
            self.most_charged.fetch_max(charged, Ordering::Relaxed);
        }
        let Some(cell) = self.pressure else { return };
        let mut stored = None;
        loop {
            match self.pressure_input() {
                Some(now) if stored == Some(now) => return,
                Some(now) => {
                    cell.note_room(now.0, now.1);
                    stored = Some(now);
                }
                None => {
                    // (the negative control: a note that meets a move gives up, trusting the move's end to note: not every move's does)
                    if cfg!(feature = "fault-machine-note-gives-up") || self.commit.miss() {
                        return;
                    }
                    stored = None;
                    crate::sync::spin_loop();
                }
            }
        }
    }

    /// After an operation that may have moved: a note given up for a move meanwhile is made now (see the module comment).
    fn after(&self) {
        if self.pressure.is_some() && self.commit.take_missed() {
            self.note();
        }
    }
}

/// `a -= n`, stopping at 0 (a debug kernel stops at a credit past the charge).
fn sub(a: &AtomicU64, n: u64, what: &str) {
    let mut v = a.load(Ordering::Acquire);
    loop {
        match a.compare_exchange_weak(v, v.saturating_sub(n), Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => break,
            Err(now) => v = now,
        }
    }
    debug_assert!(v >= n, "{what}");
    let _ = what;
}

/// The stack word's low half: the slots' frames.
const STACK_LOW: u64 = 0xffff_ffff;

/// The slots' frames in a stack word.
const fn stack_slots(w: u64) -> u64 {
    w & STACK_LOW
}

/// The frames the charged threads pay for in a stack word.
const fn stack_paid_of(w: u64) -> u64 {
    w >> 32
}

/// The part of the slots' frames no thread pays for in a stack word.
const fn stack_unpaid(w: u64) -> u64 {
    stack_slots(w).saturating_sub(stack_paid_of(w))
}

/// A stack word with the paid half moved by `n` (`add`, or taken away, stopping at 0; a debug kernel stops at a credit past the charge).
fn with_paid(w: u64, n: u64, add: bool) -> u64 {
    let paid = stack_paid_of(w);
    let paid = if add {
        paid.saturating_add(n).min(STACK_LOW)
    } else {
        debug_assert!(
            paid >= n,
            "the threads' stack frames credited past their charge"
        );
        paid.saturating_sub(n)
    };
    (paid << 32) | stack_slots(w)
}
