//! The machine's commit as a per-hart batched counter (LGS2, OD313; KERNEL-V1-SPEC 4.7 and its amendment of 2026-12-06 item 1): Linux's
//! `percpu_counter` for `vm_committed_as`, with the stock of memcg's per-CPU charge cache, so that a charge is exact near the limit.
//!
//! **The counter.** `charged` is one word: every page the machine has committed **plus** the stock the harts hold (commit charged ahead of
//! use, as memcg's `memcg_stock` is). Each hart has a cell of stock ([`Harts::cell`]); a charge of less than a batch takes from its hart's
//! cell with one compare-and-swap on a line no other hart writes, and touches nothing shared. A miss charges the request **plus a batch**
//! to `charged` (a compare-and-swap that refuses to pass the limit) and keeps the batch as the cell's stock; a credit of less than a batch
//! goes into the cell, and a cell past twice the batch gives the rest back to `charged`. So `charged` is always at least what is committed,
//! and a charge that `charged` admits under the limit can never take the machine past it: **no charge is admitted that the exact count
//! would refuse**.
//!
//! **Exact near the limit** (`__percpu_counter_compare`'s rule). The cheap estimate is `charged`; while it is more than the batch slack (a
//! batch for each cell) below the limit, a miss may stock a batch. Within the slack no stock is made: a charge is added to `charged` for
//! itself alone, and one that `charged` refuses **sums the per-hart parts**: every cell is drained into `charged` (its stock credited) and the
//! charge is tried again, so it is refused only when the commit itself, with no stock anywhere, has no room for it: **every refusal is a
//! refusal of the exact count**. A refusal holds the counter's `summing` mark while it sums: no fill starts and no credit merges into a cell
//! while it is up (a fill marks itself in `filling`, a merge in its hart's own `merging` word beside its cell, and then each looks at `summing`;
//! the summer marks `summing` and then looks at `filling` and every hart's word: a `SeqCst` pair, so one of the two sees the other; a merge
//! writes only its hart's line). A drain marks itself in `draining` before it takes a cell and unmarks after `charged` has the cell's stock
//! back, so a cell read empty while its stock is not yet back is seen as a drain under way. Each turn of the summer drains every cell, then
//! looks: if no fill, merge or drain is under way and no stock is left, none can appear any more (any fill or merge that starts from here sees
//! the mark and stays out), so the add that follows sees the exact count, and the charge is refused only if that add fails. Otherwise the turn's add is tried all the same and, if it
//! fails, the summer drains and looks again: so stock that existed at a failed add can never make a refusal, and a refusal is the exact
//! count's at the instant of its add. The mark is what ends the retries: a fill or merge that started before it ends, its stock is drained on
//! the next turn, and no new stock is made. No one waits on anyone: the summer retries while fills finish, and fills and merges never look for
//! the summer's end. The summer's retries are not bounded: what it waits out is a fill, merge or drain of a few instructions, each run with
//! interrupts off in the kernel (under a spinlock or `irq::off`), so it never waits on its own hart, and a hart stopped by its host in the middle
//! of one stalls the summer as it would stall a spinlock's next holder.
//!
//! **A lowered limit** (a swap area's death, OD254; a boot's setting). The limit is stored, a `SeqCst` fence, and every cell drained: a stock
//! held below a limit that fell under `charged` would otherwise serve charges the exact count refuses. A fill (or a credit's merge into a cell)
//! fences and looks at the limit again after it, and gives its own cell back if `charged` is now above it: the store-load pair with the
//! lowering's, so either the fill sees the new limit or the lowering's drain sees the cell (LGS1's `recheck`, OD340 (6)). A charge from stock
//! does not look at the limit: a stock exists only where `charged`, which counts it, was within the limit.
//!
//! **Who writes a cell.** A cell's word is the stock (low half) and the stock as `stocked` last counted it (high half): every change is one
//! compare-and-swap or swap on the word, by any hart (a thread moved to another hart between reading its index and its operation acts on the
//! other hart's cell, which costs a line, never correctness); a drain takes the whole word with a swap. No cell is busy and no one waits.
//!
//! **The pressure input** (OD308, `kcore::pressure`) must be unchanged by any transfer of commit that is no memory entering or leaving use,
//! and a stock's fill or drain is such a transfer. `stocked` is the stock as last counted (at each fill, flush and drain of a cell, the times
//! `charged` moves), so `charged - stocked` is what is committed with every hart's stock as it was at its cell's last change: exact for the
//! transfers, stale by at most a cell's stock for each hart in the direction of real use (a take from stock is use the input sees at the
//! cell's next change, as it saw the heap's use only at the next take of the ledger before). The two words move in one **move**
//! ([`Commit::begin_move`]), and a cell's counted half changes only inside one (a fill's, a flush's or a drain's): the input is read only when
//! no move is under way and none ended while it was read (`moving` and `gen`, a sequence lock), so a reading never sees one word changed
//! without the other. A reading that meets a move leaves a mark ([`Commit::miss`]) that the mover takes after its move ends
//! ([`Commit::take_missed`], `kcore::machine`'s note): a `SeqCst` pair (the reader marks, then looks at `moving`; the mover leaves `moving`, then
//! looks at the mark), so a reading given up for a move is always made again by someone once no move is under way. The heap's transfers between its headroom and the free commit use the
//! same moves (`kcore::machine`).
//!
//! **Exact report.** [`Commit::committed`] is `charged` less every cell's stock: exact when nothing runs at the same time (the frame ledger's
//! audit, which holds the locks that every charge but the heap's needs, and waits out the heap's moves).
//!
//! Pure and allocation-free after construction; `tests/commit_counter_model.rs` checks it against an exact count, `tests/commit_concurrency.rs`
//! under loom and shuttle.

use crate::job::UNLIMITED;
use crate::sync::{fence, AtomicU64, Ordering};
use alloc::boxed::Box;
use alloc::vec::Vec;

/// Pages a hart stocks at a time (Linux's `MEMCG_CHARGE_BATCH`, LGS1's page batch).
pub const BATCH: u64 = 64;

/// The cells of stock, one a hart: the kernel's are in its per-hart records (sized when the device tree's hart count is known), the host's
/// in [`HostHarts`].
pub trait Harts: Send + Sync {
    /// The calling hart's index.
    fn here(&self) -> usize;
    /// Hart `i`'s cell, if there is such a hart.
    fn cell(&self, i: usize) -> Option<&AtomicU64>;
    /// Hart `i`'s count of credits merging into its cell (a word on the hart's own line, beside its cell: see the module comment).
    fn merging(&self, i: usize) -> Option<&AtomicU64>;
    /// How many harts have a cell (a drain visits `0..count`).
    fn count(&self) -> usize;
    /// Run `f` with the calling hart's index, on that hart for all of `f` (LGS3: the job ledger fills and takes its own hart's stock cells only,
    /// so a caller that takes no lock must not be moved or interrupted in the middle; the kernel's turns interrupts off around `f`). The host's
    /// has no harts to move between.
    fn pinned(&self, f: &mut dyn FnMut(usize)) {
        f(self.here())
    }
}

/// A cell and its merging count on a line of their own.
#[repr(align(64))]
struct Line(AtomicU64, AtomicU64);

/// The host's cells: `count` of them, each on its own line, the calling hart set by the test ([`HostHarts::set_here`]) or named per call.
pub struct HostHarts {
    cells: Box<[Line]>,
    here: AtomicU64,
}

impl HostHarts {
    pub fn new(count: usize) -> HostHarts {
        HostHarts {
            cells: (0..count.max(1))
                .map(|_| Line(AtomicU64::new(0), AtomicU64::new(0)))
                .collect::<Vec<_>>()
                .into_boxed_slice(),
            here: AtomicU64::new(0),
        }
    }

    /// The hart the calls that name none act as.
    pub fn set_here(&self, i: usize) {
        self.here.store(i as u64, Ordering::Relaxed);
    }
}

impl Harts for HostHarts {
    fn here(&self) -> usize {
        self.here.load(Ordering::Relaxed) as usize
    }
    fn cell(&self, i: usize) -> Option<&AtomicU64> {
        self.cells.get(i).map(|l| &l.0)
    }
    fn merging(&self, i: usize) -> Option<&AtomicU64> {
        self.cells.get(i).map(|l| &l.1)
    }
    fn count(&self) -> usize {
        self.cells.len()
    }
}

/// A cell's word: the stock (low half) and the stock as `stocked` counts it (high half).
const fn amount(w: u64) -> u64 {
    w & 0xffff_ffff
}
const fn counted(w: u64) -> u64 {
    w >> 32
}
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: both halves are below 2^32 (a cell holds a batch for each fill aimed at it at once plus two, and the batch is at most 2^28: far below 2^32 for any hart count)
const fn word(amount: u64, counted: u64) -> u64 {
    counted << 32 | amount
}

/// A charge the machine has no room for (the exact count's refusal: `NoCommit` to the ledger).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Refused;

/// How a charge was served.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Charged {
    /// From the hart's stock: nothing shared moved.
    Stock,
    /// `charged` moved (a fill, an exact charge, or a charge after a drain).
    Counter,
}

/// The counter (see the module comment).
pub struct Commit {
    /// The RAM part of the limit (`UNLIMITED` until the kernel sets it from the frame database).
    ram: AtomicU64,
    /// The swap part: the slots of the areas that are alive (KERNEL-V1-SPEC 4.7 as amended 2026-12-01).
    swap: AtomicU64,
    /// What is committed plus every hart's stock.
    charged: AtomicU64,
    /// Every cell's stock as counted at its last fill, flush or drain (the pressure input's correction, see the module comment).
    stocked: AtomicU64,
    /// Refusals summing the per-hart parts (no fill starts and no credit merges while one is up: see the module comment).
    summing: AtomicU64,
    /// Fills under way (from before a fill's look at `summing` to after its cell is stocked; a merge marks its hart's `merging` word instead).
    filling: AtomicU64,
    /// Drains under way (from before a cell is taken to after its stock is back in `charged`).
    draining: AtomicU64,
    /// Moves under way (a sequence lock with `gen`: see the module comment).
    moving: AtomicU64,
    /// Moves ended.
    gen: AtomicU64,
    /// A reading of the pressure input was given up for a move (see the module comment).
    missed: AtomicU64,
    batch: u64,
    harts: Box<dyn Harts>,
}

impl Commit {
    /// A counter with nothing committed, no limit, the cells `harts` gives and stock taken `batch` at a time (0: no stock, every charge exact).
    pub fn new(harts: Box<dyn Harts>, batch: u64) -> Commit {
        Commit {
            ram: AtomicU64::new(UNLIMITED),
            swap: AtomicU64::new(0),
            charged: AtomicU64::new(0),
            stocked: AtomicU64::new(0),
            summing: AtomicU64::new(0),
            filling: AtomicU64::new(0),
            draining: AtomicU64::new(0),
            moving: AtomicU64::new(0),
            gen: AtomicU64::new(0),
            missed: AtomicU64::new(0),
            batch: batch.min(1 << 28),
            harts,
        }
    }

    /// The cells (the kernel's per-hart records, the host's array).
    pub fn harts(&self) -> &dyn Harts {
        &*self.harts
    }

    /// The batch.
    pub fn batch(&self) -> u64 {
        self.batch
    }

    /// The limit: RAM less the kernel's reserve, plus the slots of the live swap areas; `UNLIMITED` while RAM's part is.
    pub fn limit(&self) -> u64 {
        match self.ram.load(Ordering::SeqCst) {
            UNLIMITED => UNLIMITED,
            r => r.saturating_add(self.swap.load(Ordering::SeqCst)),
        }
    }

    /// The RAM part of the limit.
    pub fn ram_limit(&self) -> u64 {
        self.ram.load(Ordering::SeqCst)
    }

    /// The swap part of the limit.
    pub fn swap_limit(&self) -> u64 {
        self.swap.load(Ordering::SeqCst)
    }

    /// `charged`: what is committed plus every hart's stock (the cheap estimate).
    pub fn charged(&self) -> u64 {
        self.charged.load(Ordering::SeqCst)
    }

    /// Every hart's stock now (a walk of the cells).
    pub fn stock(&self) -> u64 {
        (0..self.harts.count())
            .filter_map(|i| self.harts.cell(i))
            .fold(0u64, |s, c| {
                s.saturating_add(amount(c.load(Ordering::SeqCst)))
            })
    }

    /// What is committed: `charged` less every cell's stock (exact when nothing runs at the same time).
    pub fn committed(&self) -> u64 {
        self.charged().saturating_sub(self.stock())
    }

    /// How many more pages the machine can commit, exactly when nothing runs at the same time (`UNLIMITED` with no limit).
    pub fn room(&self) -> u64 {
        match self.limit() {
            UNLIMITED => UNLIMITED,
            l => l.saturating_sub(self.committed()),
        }
    }

    /// The batch slack: a batch for each cell (`percpu_counter_compare`'s `batch * num_online_cpus`).
    fn slack(&self) -> u64 {
        self.batch.saturating_mul(self.harts.count() as u64)
    }

    /// Charge `n` pages on the calling hart: `Ok` if the machine has room (see the module comment), `Err` with nothing changed if not.
    pub fn charge(&self, n: u64) -> Result<Charged, Refused> {
        self.charge_on(self.harts.here(), n)
    }

    /// [`Commit::charge`] as hart `hart` (the models name the hart).
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: an amount is below 2^32 and at least `n` where it is subtracted
    pub fn charge_on(&self, hart: usize, n: u64) -> Result<Charged, Refused> {
        if n == 0 {
            return Ok(Charged::Stock);
        }
        let cell = self.harts.cell(hart);
        if let (Some(cell), true) = (cell, n < self.batch) {
            #[cfg_attr(feature = "fault-commit-take-store", allow(unused_mut))]
            let mut v = cell.load(Ordering::Acquire);
            loop {
                if amount(v) < n {
                    break;
                }
                #[cfg(feature = "fault-commit-take-store")]
                {
                    // (the negative control: the stock read, then stored less the request: a drain between the two is undone)
                    crate::sync::spin_loop();
                    cell.store(v - n, Ordering::Release);
                    return Ok(Charged::Stock);
                }
                #[cfg(not(feature = "fault-commit-take-store"))]
                match cell.compare_exchange_weak(v, v - n, Ordering::AcqRel, Ordering::Acquire) {
                    Ok(_) => return Ok(Charged::Stock),
                    Err(now) => v = now,
                }
            }
            // a miss: fill the cell with a batch beside the request while the estimate is clear of the slack and no refusal is summing
            if self.fill(cell, n) {
                return Ok(Charged::Counter);
            }
        }
        self.exact(n).map(|()| Charged::Counter)
    }

    /// Add `n` to `charged` if the sum is at most `limit`: one compare-and-swap that refuses to pass it (a sum past `u64::MAX` is refused).
    fn add(&self, n: u64, limit: u64) -> Result<(), Refused> {
        #[cfg_attr(feature = "fault-commit-check-then-add", allow(unused_mut))]
        let mut c = self.charged.load(Ordering::SeqCst);
        loop {
            let sum = c.checked_add(n).ok_or(Refused)?;
            if limit != UNLIMITED && sum > limit {
                return Err(Refused);
            }
            #[cfg(feature = "fault-commit-check-then-add")]
            {
                // (the negative control: looked at, then added: two charges pass the limit together)
                crate::sync::spin_loop();
                self.charged.fetch_add(n, Ordering::SeqCst);
                return Ok(());
            }
            #[cfg(not(feature = "fault-commit-check-then-add"))]
            match self
                .charged
                .compare_exchange_weak(c, sum, Ordering::SeqCst, Ordering::SeqCst)
            {
                Ok(_) => return Ok(()),
                Err(now) => c = now,
            }
        }
    }

    /// `n` charged to `charged` for itself alone against the limit; refused, the per-hart parts summed (every cell drained) and tried again.
    fn exact(&self, n: u64) -> Result<(), Refused> {
        if self.add(n, self.limit()).is_ok() {
            return Ok(());
        }
        #[cfg(feature = "fault-commit-no-sum")]
        {
            // (the negative control: compared without summing the per-hart parts: a stock on another hart refuses a charge the exact count admits)
            return Err(Refused);
        }
        #[cfg(not(feature = "fault-commit-no-sum"))]
        {
            self.summing.fetch_add(1, Ordering::SeqCst);
            let r = loop {
                self.drain();
                // (looked at before the add: a refusal is made only by an add that no stock could have served, see the module comment)
                #[cfg(not(feature = "fault-commit-settle-after-add"))]
                let settled = self.settled();
                if self.add(n, self.limit()).is_ok() {
                    break Ok(());
                }
                // (the negative control: looked at after the failed add: stock that was there at the add is taken meanwhile, and the refusal
                // is one the exact count never makes)
                #[cfg(feature = "fault-commit-settle-after-add")]
                let settled = self.settled();
                if settled {
                    break Err(Refused);
                }
                crate::sync::spin_loop();
            };
            self.summing.fetch_sub(1, Ordering::SeqCst);
            r
        }
    }

    /// Under the `summing` mark, after a drain: no fill, merge or drain is under way and no stock is left, and none can appear until the mark is down,
    /// so an add made after this look sees the exact count (a fill or merge that was under way has stocked its cell by the time `filling` reads
    /// 0, and the cells are read after it).
    fn settled(&self) -> bool {
        self.filling.load(Ordering::SeqCst) == 0
            && (0..self.harts.count())
                .filter_map(|i| self.harts.merging(i))
                .all(|m| m.load(Ordering::SeqCst) == 0)
            && self.stock() == 0
            // (read after the cells: a cell read empty by a drain that has not yet given its stock back is a drain under way here)
            && self.draining.load(Ordering::SeqCst) == 0
    }

    /// Charge as much of `n` as the machine has room for, exactly (no stock: the heap's top-ups and repays, which are a batch or more); how
    /// many. With no room left in `charged`, the stock is drained first and the room looked at again.
    pub fn charge_upto(&self, n: u64) -> u64 {
        if n == 0 {
            return 0;
        }
        let mut summing = false;
        let k = loop {
            // (short of room before: sum the per-hart parts, as a refusal does, and look before reading `charged`, so a room taken as exact
            // is one no stock could have added to)
            let settled = summing && {
                self.drain();
                self.settled()
            };
            let lim = self.limit();
            let c = self.charged.load(Ordering::SeqCst);
            let room = if lim == UNLIMITED {
                n
            } else {
                lim.saturating_sub(c)
            };
            let k = n.min(room);
            if k < n && !settled && cfg!(not(feature = "fault-commit-no-sum")) {
                if !summing {
                    summing = true;
                    self.summing.fetch_add(1, Ordering::SeqCst);
                } else {
                    crate::sync::spin_loop();
                }
                continue;
            }
            if k == 0 {
                break 0;
            }
            if self
                .charged
                .compare_exchange(c, c.saturating_add(k), Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
            {
                break k;
            }
        };
        if summing {
            self.summing.fetch_sub(1, Ordering::SeqCst);
        }
        k
    }

    /// Add `n` with no limit (a charge that is not refused: the stack slots mapped for kernel threads past the commit, OD216; the kernel's
    /// own charge that a thread's end gives back to it).
    ///
    /// Past the limit, the stock is drained (as a lowered limit drains it): a stock is room that was free when it was filled, and a forced
    /// charge may have taken that room since, so a stocked charge would otherwise pass a limit the exact count is over.
    pub fn force(&self, n: u64) {
        let c = self
            .charged
            .fetch_add(n, Ordering::SeqCst)
            .saturating_add(n);
        let lim = self.limit();
        if lim != UNLIMITED && c > lim {
            fence(Ordering::SeqCst);
            #[cfg(not(feature = "fault-commit-lower-no-drain"))]
            self.drain();
        }
    }

    /// Give back `n` pages on the calling hart (into its stock when small: see the module comment).
    pub fn credit(&self, n: u64) -> Charged {
        self.credit_on(self.harts.here(), n)
    }

    /// [`Commit::credit`] as hart `hart`.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: an amount is below three batches, far below 2^32
    pub fn credit_on(&self, hart: usize, n: u64) -> Charged {
        if n == 0 {
            return Charged::Stock;
        }
        // (a merge marks itself in its hart's `merging` word, on the hart's own line, and then looks at `summing`, as a fill does: while a
        // refusal sums, a credit goes to `charged` itself, and no stock is made behind the summer's look)
        if let (Some(cell), Some(mark), true) = (
            self.harts.cell(hart),
            self.harts.merging(hart),
            n < self.batch,
        ) {
            #[cfg(not(feature = "fault-commit-merge-unmarked"))]
            mark.fetch_add(1, Ordering::SeqCst);
            let clear = self.summing.load(Ordering::SeqCst) == 0;
            let r = clear.then(|| self.merge(cell, n));
            #[cfg(not(feature = "fault-commit-merge-unmarked"))]
            mark.fetch_sub(1, Ordering::SeqCst);
            #[cfg(feature = "fault-commit-merge-unmarked")]
            let _ = mark;
            if let Some(r) = r {
                if r == Charged::Stock {
                    // (a limit lowered under `charged` meanwhile: the stock is given back, as a fill's is)
                    self.recheck(cell);
                }
                return r;
            }
        }
        self.charged.fetch_sub(n, Ordering::SeqCst);
        Charged::Counter
    }

    /// A credit of `n` (below the batch) into `cell`: added to its stock, or, past twice the batch, the cell keeps a batch and the rest goes
    /// back to `charged` in one move (begun before the cell's counted half changes: see the module comment).
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: an amount is far below 2^32 (see `word`)
    fn merge(&self, cell: &AtomicU64, n: u64) -> Charged {
        let cap = 2 * self.batch;
        let keep = self.batch;
        let mut moving = false;
        let mut v = cell.load(Ordering::Acquire);
        let r = loop {
            let a = amount(v) + n;
            if a > cap {
                #[cfg(not(feature = "fault-commit-flush-outside-move"))]
                if !moving {
                    moving = true;
                    self.begin_move();
                }
                match cell.compare_exchange_weak(
                    v,
                    word(keep, keep),
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Ok(_) => {
                        // (the negative control: the cell's counted half published before the move begins: a drain between the two takes
                        // `stocked` below zero where a reading of the input can see it)
                        #[cfg(feature = "fault-commit-flush-outside-move")]
                        {
                            crate::sync::spin_loop();
                            moving = true;
                            self.begin_move();
                        }
                        self.charged.fetch_sub(a - keep, Ordering::SeqCst);
                        self.restock(counted(v), keep);
                        break Charged::Counter;
                    }
                    Err(now) => v = now,
                }
                continue;
            }
            match cell.compare_exchange_weak(
                v,
                word(a, counted(v)),
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => break Charged::Stock,
                Err(now) => v = now,
            }
        };
        if moving {
            self.end_move();
        }
        r
    }

    /// Give `n` back to `charged` itself (the heap's credits, a batch or more).
    pub fn credit_exact(&self, n: u64) {
        self.charged.fetch_sub(n, Ordering::SeqCst);
    }

    /// `stocked` follows a cell whose counted stock went from `was` to `now`.
    fn restock(&self, was: u64, now: u64) {
        if now >= was {
            self.stocked
                .fetch_add(now.saturating_sub(was), Ordering::SeqCst);
        } else {
            self.stocked
                .fetch_sub(was.saturating_sub(now), Ordering::SeqCst);
        }
    }

    /// A miss of `n`: charge `n` and a batch to `charged` and put the batch into `cell`, counted, in one move, then look at the limit again;
    /// `false` with nothing changed if a refusal is summing or the estimate is within the slack.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: the amount is below the batch (a miss) plus a batch
    fn fill(&self, cell: &AtomicU64, n: u64) -> bool {
        let fill_to = match self.limit() {
            UNLIMITED => UNLIMITED,
            l => l.saturating_sub(self.slack()),
        };
        self.filling.fetch_add(1, Ordering::SeqCst);
        // (a summing refusal retries until no fill is under way and no stock is left: the mark is what lets it get there)
        if self.summing.load(Ordering::SeqCst) != 0 {
            self.filling.fetch_sub(1, Ordering::SeqCst);
            return false;
        }
        // (the add is inside the move: the pressure input never sees `charged` with the batch and `stocked` without it)
        self.begin_move();
        if self.add(n + self.batch, fill_to).is_err() {
            self.end_move();
            self.filling.fetch_sub(1, Ordering::SeqCst);
            return false;
        }
        let mut v = cell.load(Ordering::Acquire);
        loop {
            let a = amount(v) + self.batch;
            match cell.compare_exchange_weak(v, word(a, a), Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => {
                    self.restock(counted(v), a);
                    break;
                }
                Err(now) => v = now,
            }
        }
        self.end_move();
        self.filling.fetch_sub(1, Ordering::SeqCst);
        self.recheck(cell);
        true
    }

    /// After a fill or a merge: if `charged` is now above the limit (lowered meanwhile), the cell is given back (the store-load pair with
    /// [`Commit::lower`]'s mark and drain).
    fn recheck(&self, cell: &AtomicU64) {
        fence(Ordering::SeqCst);
        if cfg!(not(feature = "fault-commit-no-recheck")) {
            let lim = self.limit();
            if lim != UNLIMITED && self.charged.load(Ordering::SeqCst) > lim {
                self.drain_cell(cell);
            }
        }
    }

    /// Empty one cell into `charged` (its stock credited), in one move.
    fn drain_cell(&self, cell: &AtomicU64) {
        if cell.load(Ordering::Acquire) == 0 {
            return;
        }
        // (marked before the cell is taken, unmarked once its stock is back in `charged`: a summer that reads the cell empty meanwhile sees the
        // drain under way, see the module comment)
        #[cfg(not(feature = "fault-commit-drain-unmarked"))]
        self.draining.fetch_add(1, Ordering::SeqCst);
        let v = cell.swap(0, Ordering::SeqCst);
        if v != 0 {
            self.begin_move();
            self.charged.fetch_sub(amount(v), Ordering::SeqCst);
            self.restock(counted(v), 0);
            self.end_move();
        }
        #[cfg(not(feature = "fault-commit-drain-unmarked"))]
        self.draining.fetch_sub(1, Ordering::SeqCst);
    }

    /// Sum the per-hart parts into `charged`: every cell drained.
    pub fn drain(&self) {
        for i in 0..self.harts.count() {
            if let Some(c) = self.harts.cell(i) {
                self.drain_cell(c);
            }
        }
    }

    /// Hart `i`'s stock goes back (the hart goes offline).
    pub fn drain_hart(&self, i: usize) {
        if let Some(c) = self.harts.cell(i) {
            self.drain_cell(c);
        }
    }

    /// Set the RAM part of the limit (lowered: the stock is drained, see the module comment).
    pub fn set_ram(&self, pages: u64) {
        let was = self.limit();
        self.ram.store(pages, Ordering::SeqCst);
        self.lowered(was);
    }

    /// The swap part of the limit rises by `n` (an area attached).
    pub fn add_swap(&self, n: u64) {
        self.swap.fetch_add(n, Ordering::SeqCst);
    }

    /// The swap part falls by `n` (an area died).
    pub fn remove_swap(&self, n: u64) {
        let was = self.limit();
        let mut s = self.swap.load(Ordering::SeqCst);
        while let Err(now) = self.swap.compare_exchange_weak(
            s,
            s.saturating_sub(n),
            Ordering::SeqCst,
            Ordering::SeqCst,
        ) {
            s = now;
        }
        self.lowered(was);
    }

    /// The limit was `was` before a change: if it fell, a fence and every cell drained (the other half of [`Commit::recheck`]'s pair).
    fn lowered(&self, was: u64) {
        // (`UNLIMITED` is the largest value, so "fell" is a plain comparison)
        if self.limit() >= was {
            return;
        }
        fence(Ordering::SeqCst);
        #[cfg(not(feature = "fault-commit-lower-no-drain"))]
        self.drain();
    }

    /// A move begins: the pressure input is not read until it ends (see the module comment). Moves nest and overlap.
    pub fn begin_move(&self) {
        self.moving.fetch_add(1, Ordering::SeqCst);
    }

    /// A move ends.
    pub fn end_move(&self) {
        self.gen.fetch_add(1, Ordering::SeqCst);
        self.moving.fetch_sub(1, Ordering::SeqCst);
    }

    /// A reading of the input was given up for a move: marked, then `true` if a move is still under way (its mover takes the mark after it,
    /// [`Commit::take_missed`]), `false` if none is (the reader reads again itself). See the module comment.
    pub fn miss(&self) -> bool {
        self.missed.store(1, Ordering::SeqCst);
        self.moving.load(Ordering::SeqCst) != 0
    }

    /// After a move (or an operation that may have made one) ended: was a reading given up for a move meanwhile? The mark is taken, and the
    /// caller reads the input again.
    pub fn take_missed(&self) -> bool {
        self.missed.load(Ordering::SeqCst) != 0 && self.missed.swap(0, Ordering::SeqCst) != 0
    }

    /// `(moves under way, moves ended)`: a reading that saw `(0, g)` before and after it saw no move (the frame ledger's audit, the input).
    ///
    /// `moving` is read before `gen`: a reading that saw a move's first write saw its `moving` mark (written before it), so a later look reads the
    /// mark or its removal, and its removal comes after the move's `gen` step, which the look then reads (a move ends with `gen` then
    /// `moving`).
    pub fn moves(&self) -> (u64, u64) {
        let m = self.moving.load(Ordering::SeqCst);
        (m, self.gen.load(Ordering::SeqCst))
    }

    /// The free commit the pressure input counts: the limit less `charged - stocked` (each hart's stock at its cell's last change), or
    /// `None` while a move is under way or one ended during the reading ([`Commit::miss`]). `UNLIMITED` with no limit.
    pub fn input_room(&self, extra: impl Fn() -> u64) -> Option<(u64, u64)> {
        let (m, g) = self.moves();
        if m != 0 {
            return None;
        }
        let lim = self.limit();
        let c = self.charged.load(Ordering::SeqCst);
        let s = self.stocked.load(Ordering::SeqCst);
        let x = extra();
        if self.moves() != (0, g) {
            return None;
        }
        let room = match lim {
            UNLIMITED => UNLIMITED,
            l => l.saturating_sub(c.saturating_sub(s)),
        };
        Some((room, x))
    }
}
