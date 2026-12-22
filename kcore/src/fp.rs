//! Floating-point and vector state for user threads (slice A, OD76; PL2): who owns a hart's registers, when they
//! are saved and when they are loaded. Pure logic over an abstract register unit; the kernel supplies
//! the real ones (`fsd`/`fld` and the `fcsr`; whole-register vector stores and loads), the tests supply an array. The
//! protocol is one model with two instances: the FP unit (`FpThread`, `FpRegs`) and the vector unit (`VecThread`, `VecRegs`), each
//! with its own hart bookkeeping and tokens. The text below says "FP"; the vector unit follows it with `sstatus.VS` for `sstatus.FS`.
//!
//! The protocol, per thread and per hart:
//!
//! * A thread starts with the FP unit **off** (`sstatus.FS = Off`): it cannot read any FP register, so
//!   it cannot see another thread's values, and a thread that never uses FP pays nothing.
//! * The first FP instruction traps as an illegal instruction; the kernel then **enables** the thread
//!   (a zeroed register file) and retries the instruction.
//! * On **every trap entry from user mode**, if the unit says its state is *dirty*, the registers are
//!   saved into the thread, and the thread gets a new *token* (a unique id of this exact state).
//! * On **every return to user mode**, a thread with FP state gets it loaded unless this hart already
//!   holds exactly that state (the hart's `owner` token equals the thread's): a thread that is
//!   alone on a hart, or whose last switch was to a non-FP thread, loads nothing. A thread without FP
//!   state returns with the unit off.
//!
//! Tokens are unique and never reused, so a stale hart (the thread ran elsewhere and changed its
//! state in between) always reloads. The model's steps run under the thread's `THREAD` lock (OLF2); the kernel's lock-free paths (claims, `kernel/src/arch/riscv64/fp.rs`) only skip a load or save this model would have done as a no-op or do the save into the same buffer.
//!
//! **The claim decides (OSP4 part 3).** The kernel's return to user mode loads unless this hart's **claim** names the thread ([`FpHart::return_claimed`]):
//! a claim is set by the save or load that put the thread's latest state in the hart's registers and cleared on every other hart then ([`claim`],
//! [`claim_quiet`]), so it says exactly what a kept token said. A thread whose hart's claim names another thread (two threads taking turns on one hart, as a
//! `channel_call` pair does) loads its saved copy **with no lock** ([`claim_quiet`]: its copy is current, every trap from user mode saved what it dirtied,
//! and no other hart can touch it while it runs), so the token is no longer what a return goes by; it stays as the record of what the locked paths did.

use crate::fbox::FBox;

/// The architectural FP state of one thread: `f0`-`f31` (as raw 64-bit patterns) and `fcsr`.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct FpRegs {
    pub f: [u64; 32],
    pub fcsr: u32,
}

impl FpRegs {
    pub const ZERO: FpRegs = FpRegs {
        f: [0; 32],
        fcsr: 0,
    };
}

/// The architectural vector state of one thread: `v0`-`v31` (`32 * vlenb` bytes, register after register), `vstart`, `vcsr`, `vl` and
/// `vtype` (whose top bit, `vill`, says the last `vsetvl` was illegal).
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct VecRegs {
    pub v: alloc::vec::Vec<u8>,
    pub vstart: u64,
    pub vcsr: u64,
    pub vl: u64,
    pub vtype: u64,
}

impl VecRegs {
    /// A zeroed state for a unit whose registers are `vlenb` bytes long.
    pub fn zero(vlenb: usize) -> VecRegs {
        VecRegs {
            v: alloc::vec![0; vlenb.saturating_mul(32)],
            vstart: 0,
            vcsr: 0,
            vl: 0,
            vtype: 0,
        }
    }
}

/// A hart's register file (FP or vector), as the kernel can reach it.
pub trait StateUnit {
    type Regs: Clone;
    /// Read every register.
    fn save(&mut self) -> Self::Regs;
    /// Write every register.
    fn load(&mut self, regs: &Self::Regs);
    /// Read every register into `regs`, which already has the right shape (a unit whose registers are large saves in place: the trap path
    /// allocates nothing).
    fn save_into(&mut self, regs: &mut Self::Regs) {
        *regs = self.save();
    }
}

/// A hart's FP register file.
pub trait FpUnit: StateUnit<Regs = FpRegs> {}
impl<T: StateUnit<Regs = FpRegs>> FpUnit for T {}

/// A hart's vector register file.
pub trait VecUnit: StateUnit<Regs = VecRegs> {}
impl<T: StateUnit<Regs = VecRegs>> VecUnit for T {}

/// Is `insn` (the faulting instruction as the trap reported it in `stval`) one that only a vector unit executes? The OP-V major opcode
/// (`vsetvli`, `vadd`, ...), or a load or store whose width field is a vector element width (0, 5, 6, 7; the FP loads and stores use 1 to 4).
/// A CSR instruction naming a vector CSR (the program reading `vlenb` first) counts too. 0 (the trap gave no instruction) and compressed instructions are not vector instructions.
pub fn is_vector_insn(insn: u64) -> bool {
    if insn & 3 != 3 {
        return false;
    }
    match insn & 0x7f {
        0x57 => true,
        0x07 | 0x27 => matches!((insn >> 12) & 7, 0 | 5 | 6 | 7),
        // a CSR instruction on one of the vector CSRs: vstart, vxsat, vxrm, vcsr, vl, vtype, vlenb
        0x73 => {
            (insn >> 12) & 7 != 0
                && matches!(
                    (insn >> 20) & 0xfff,
                    0x008 | 0x009 | 0x00a | 0x00f | 0xc20 | 0xc21 | 0xc22
                )
        }
        _ => false,
    }
}

/// What the kernel must put in the returning thread's `sstatus.FS`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Fs {
    /// The unit is off: the thread has no FP state and any FP instruction traps.
    Off,
    /// The registers hold the thread's state and nothing has changed since it was saved or loaded.
    Clean,
}

/// A source of state tokens: each value from 1 to `u64::MAX` is handed out at most once (CNT1). After the last one every state gets
/// [`NO_TOKEN`] (0), which matches no hart (`FpHart::holds`, `return_to_user`): such a state is always reloaded, slower but never taken
/// for another's. A token is never repeated, so two states never share one (FP1, FP2, VS1).
#[derive(Default)]
pub struct Tokens {
    /// The last value handed out (OLF2: one atomic, so that two threads' saves need no lock between them).
    last: core::sync::atomic::AtomicU64,
}

impl Tokens {
    pub fn new() -> Tokens {
        Tokens::default()
    }

    /// For test builds (`ff=fptoken:<n>`): the next token is `n + 1`, so the counter's far end is reached in a few steps.
    pub const fn starting_at(n: u64) -> Tokens {
        Tokens {
            last: core::sync::atomic::AtomicU64::new(n),
        }
    }

    /// [`Tokens::starting_at`] for a counter already made (boot, before the first token is handed out).
    pub fn start_at(&self, n: u64) {
        self.last.store(n, core::sync::atomic::Ordering::Relaxed);
    }

    /// The next token, or [`NO_TOKEN`] once every value has been handed out (never a value twice: CNT1).
    fn next(&self) -> u64 {
        use core::sync::atomic::Ordering::Relaxed;
        let mut n = self.last.load(Relaxed);
        while let Some(next) = n.checked_add(1) {
            match self.last.compare_exchange_weak(n, next, Relaxed, Relaxed) {
                Ok(_) => return next,
                Err(now) => n = now,
            }
        }
        NO_TOKEN
    }

    /// Has every token been handed out (from now on every state gets [`NO_TOKEN`])?
    pub fn exhausted(&self) -> bool {
        self.last.load(core::sync::atomic::Ordering::Relaxed) == u64::MAX
    }
}

/// The token of a state made after the counter's end, and a hart's "holds nothing known": it never matches (a hart whose owner is
/// `NO_TOKEN` holds nothing it can name, and a state whose token is `NO_TOKEN` is never taken as held).
pub const NO_TOKEN: u64 = 0;

/// The state of one unit for a thread.
pub struct UnitThread<R> {
    state: Option<(FBox<R>, u64)>,
    /// The block the first use (or a debugger's first write) takes for `state`, made with the thread (T388: a first use allocates nothing, so it cannot be refused for want of memory).
    spare: Option<FBox<R>>,
    /// The hart whose register file holds this thread's latest state, if any (the kernel's lock-free return path keeps a claim on that hart).
    holder: Option<usize>,
}

impl<R> Default for UnitThread<R> {
    fn default() -> Self {
        UnitThread {
            state: None,
            spare: None,
            holder: None,
        }
    }
}

/// The FP state of a thread.
pub type FpThread = UnitThread<FpRegs>;
/// The vector state of a thread.
pub type VecThread = UnitThread<VecRegs>;

/// The kernel heap one thread's FP state holds, charged to its job as kernel bytes with the thread (T388; MM5, T254 by the allocator's
/// classes) and made with it: its registers in a box and its record ([`FpThread`]) in one. What the thread's own record holds of it (two pointers) is
/// part of the thread. `kcore/tests/record_bytes.rs` makes them with a counting allocator.
pub const FP_STATE_BYTES: u64 = crate::job::charged_bytes(core::mem::size_of::<FpRegs>() as u64)
    + crate::job::charged_bytes(core::mem::size_of::<FpThread>() as u64);

/// The same for a thread's vector state on a machine whose vector registers are `vlenb` bytes: the boxed `VecRegs`, the block of its 32 registers,
/// and the record ([`VecThread`]).
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: `vlenb` is the machine's vector register length (at most 8 KiB by the ISA); the sum of three charges of compile-time sizes
pub const fn vec_state_bytes(vlenb: usize) -> u64 {
    crate::job::charged_bytes(core::mem::size_of::<VecRegs>() as u64)
        + crate::job::charged_bytes((vlenb * 32) as u64)
        + crate::job::charged_bytes(core::mem::size_of::<VecThread>() as u64)
}

impl<R> UnitThread<R> {
    pub fn new() -> UnitThread<R> {
        UnitThread::default()
    }

    /// A record with no state yet whose first state will be `block` (zeroed by the caller): the thread's record, made with the thread.
    pub fn with_spare(block: FBox<R>) -> UnitThread<R> {
        UnitThread {
            spare: Some(block),
            ..UnitThread::default()
        }
    }

    /// Does the record hold the block a first use takes?
    pub fn has_spare(&self) -> bool {
        self.spare.is_some()
    }

    /// The first use of the unit, with nothing allocated: the spare block becomes the thread's state, as it was made (zeroed), under a new token.
    /// False if the thread has state already (then an illegal instruction with the unit enabled is a real one) or the record has no spare.
    pub fn enable_spare(&mut self, tokens: &Tokens) -> bool {
        if self.state.is_some() {
            return false;
        }
        let Some(block) = self.spare.take() else {
            return false;
        };
        self.state = Some((block, tokens.next()));
        true
    }

    /// A debugger's write (EX1) with nothing allocated: `fill` rewrites the whole state in place (the spare block is taken for a thread with none), under a
    /// new token (so every hart that holds the old copy reloads) and with no holder. False when the thread has no state and no spare.
    pub fn write_regs(&mut self, tokens: &Tokens, fill: impl FnOnce(&mut R)) -> bool {
        let (regs, token) = match self.state.as_mut() {
            Some(s) => s,
            None => {
                let Some(block) = self.spare.take() else {
                    return false;
                };
                self.state.insert((block, NO_TOKEN))
            }
        };
        fill(regs);
        *token = tokens.next();
        self.holder = None;
        true
    }

    /// The hart that holds the thread's latest state in its registers, as the kernel last recorded it.
    pub fn holder(&self) -> Option<usize> {
        self.holder
    }

    pub fn set_holder(&mut self, hart: Option<usize>) {
        self.holder = hart;
    }

    /// Where the saved registers live (the address of the box; stable until the thread's state is dropped), for a save made without a table lookup.
    pub fn regs_ptr(&mut self) -> Option<*mut R> {
        self.state.as_mut().map(|(r, _)| &mut **r as *mut R)
    }

    /// The token of the thread's state (`None`: it has none; [`NO_TOKEN`]: made after the token counter's end).
    pub fn token(&self) -> Option<u64> {
        self.state.as_ref().map(|(_, t)| *t)
    }

    /// Does the thread use the FP unit (has it been enabled)?
    pub fn enabled(&self) -> bool {
        self.state.is_some()
    }

    /// The saved registers, if enabled (for tests and for the kernel's checks).
    pub fn regs(&self) -> Option<&R> {
        self.state.as_ref().map(|(r, _)| &**r)
    }

    /// The first use of the unit: start from `zero`, a zeroed register file. Returns false if already enabled (then
    /// an illegal instruction with the unit enabled is a real one).
    pub fn enable_with(&mut self, tokens: &Tokens, zero: R) -> bool {
        if self.state.is_some() {
            return false;
        }
        let Ok(block) = FBox::try_new(zero) else {
            return false;
        };
        self.state = Some((block, tokens.next()));
        true
    }
}

impl<R> UnitThread<R> {
    /// Replace the saved registers (a debugger's write, EX1): the thread has state from now on, under a new token (so every hart that holds the
    /// old copy reloads) and with no holder.
    pub fn replace_regs(&mut self, tokens: &Tokens, regs: R) {
        if let Ok(block) = FBox::try_new(regs) {
            self.state = Some((block, tokens.next()));
            self.holder = None;
        }
    }
}

impl UnitThread<FpRegs> {
    /// `replace_regs` with the registers written in their box by `fill` (from zeros): no copy of the register file on the caller's stack (KT13).
    pub fn replace_regs_with(&mut self, tokens: &Tokens, fill: impl FnOnce(&mut FpRegs)) {
        let Ok(mut regs) = FBox::try_new(FpRegs::ZERO) else {
            return;
        };
        fill(&mut regs);
        self.state = Some((regs, tokens.next()));
        self.holder = None;
    }

    /// The first FP use: start from a zeroed register file.
    pub fn enable(&mut self, tokens: &Tokens) -> bool {
        self.enable_with(tokens, FpRegs::ZERO)
    }
}

/// One hart's FP bookkeeping: the token of the state its registers currently hold (0: none known). Written by its own hart only.
#[derive(Default)]
pub struct FpHart {
    owner: u64,
}

impl FpHart {
    pub const fn new() -> FpHart {
        FpHart { owner: 0 }
    }

    /// Does this hart's register file hold exactly `thread`'s current state?
    pub fn holds<R>(&self, thread: &UnitThread<R>) -> bool {
        thread
            .state
            .as_ref()
            .is_some_and(|(_, token)| *token != NO_TOKEN && *token == self.owner)
    }

    /// A trap from user mode: if the thread dirtied the registers, save them into the thread. Returns
    /// false if the unit claims dirty state for a thread that was never enabled (the hardware cannot
    /// do that; the kernel treats it as a bug).
    pub fn trap_entry<U: StateUnit>(
        &mut self,
        thread: &mut UnitThread<U::Regs>,
        dirty: bool,
        tokens: &Tokens,
        unit: &mut U,
    ) -> bool {
        if !dirty {
            return true;
        }
        let Some((regs, token)) = thread.state.as_mut() else {
            return false;
        };
        unit.save_into(regs);
        *token = tokens.next();
        self.owner = *token;
        true
    }

    /// Return to user mode: make the unit hold the thread's state (if it has any) and say what
    /// `sstatus.FS` must be.
    pub fn return_to_user<U: StateUnit>(
        &mut self,
        thread: &UnitThread<U::Regs>,
        unit: &mut U,
    ) -> Fs {
        self.return_to_user_unsaved(thread, unit, false)
    }

    /// The return to user mode as the kernel makes it (OSP4 part 3): the unit loaded with the thread's saved copy unless `here` (this hart's claim names the
    /// thread: its registers are the thread's latest, saved or not), and this hart's token set to the thread's. A thread with no state: `Off`.
    pub fn return_claimed<U: StateUnit>(
        &mut self,
        thread: &UnitThread<U::Regs>,
        unit: &mut U,
        here: bool,
    ) -> Fs {
        let Some((regs, token)) = thread.state.as_ref() else {
            return Fs::Off;
        };
        if !here {
            unit.load(regs);
        }
        self.owner = *token;
        Fs::Clean
    }

    /// `return_to_user` for a return whose unit may still hold the thread's state unsaved (`unsaved_here`: the thread's frame says the unit
    /// is dirty, a trap that skipped `trap_entry`): that state is the thread's latest, so it is never overwritten by a load, whatever the
    /// token says (a state with no token, CNT1, would otherwise be reloaded over it).
    pub fn return_to_user_unsaved<U: StateUnit>(
        &mut self,
        thread: &UnitThread<U::Regs>,
        unit: &mut U,
        unsaved_here: bool,
    ) -> Fs {
        let Some((regs, token)) = thread.state.as_ref() else {
            return Fs::Off;
        };
        if unsaved_here {
            self.owner = *token;
            return Fs::Clean;
        }
        // (a state with no token, made after the counter's end, is loaded every time: it matches nothing, CNT1)
        if *token == NO_TOKEN || self.owner != *token {
            unit.load(regs);
            self.owner = *token;
        }
        Fs::Clean
    }
}

/// What a thread's frame says about a unit (`sstatus.FS` or `.VS`), as the lock-free return path reads it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Lazy {
    Off,
    Initial,
    Clean,
    Dirty,
}

/// The per-hart claim cells of one unit (T188): the thread (0: none) whose latest state this hart's register file holds, and the address of that
/// thread's saved copy. The kernel backs them with atomics in the hart's record; the model with plain cells. A hart's cells are set by that hart alone,
/// and cleared by it or by a holder of the claimed thread's lock, with a compare-and-swap ([`ClaimCells::clear_if`]); no lock covers the cells
/// themselves. The paths that take no lock read their own hart's cells with interrupts off.
pub trait ClaimCells {
    /// The thread this hart claims (0: none).
    fn claim(&self, hart: usize) -> u64;
    /// The address of the claimed thread's saved copy (0: none).
    fn buf(&self, hart: usize) -> usize;
    /// Claim: store `buf` first, then `claim` (a reader that sees the claim sees the address).
    fn set(&self, hart: usize, tid: u64, buf: usize);
    /// Drop the claim: store `claim` 0 first, then `buf` 0.
    fn clear(&self, hart: usize);
    /// How many harts have cells.
    fn harts(&self) -> usize;
    /// Drop `hart`'s claim if it names `tid` (one compare-and-swap of the claim; the address is left, and a reader goes by the claim): whether it did. A
    /// claim of another thread, set meanwhile by that hart, is left alone.
    fn clear_if(&self, hart: usize, tid: u64) -> bool {
        if self.claim(hart) == tid {
            self.clear(hart);
            true
        } else {
            false
        }
    }
}

/// Clear every claim of `tid` but `keep`'s (the copies they name are stale, or about to be). A thread runs on one hart at a time and only the hart it
/// runs on claims it, so no claim of `tid` can be set meanwhile: what this misses was never there.
fn clear_others<C: ClaimCells>(cells: &C, tid: u64, keep: Option<usize>) {
    for h in 0..cells.harts() {
        if Some(h) != keep {
            cells.clear_if(h, tid);
        }
    }
}

/// This hart's register file now holds `tid`'s latest state (`claim` follows the save or the load that made it so): record the claim, and drop the one
/// the thread's previous holder hart had (that copy is stale now). `own` is this hart's bookkeeping. Under the thread's own lock.
pub fn claim<R, C: ClaimCells>(cells: &C, t: &mut UnitThread<R>, own: &FpHart, tid: u64, h: usize) {
    // (every other hart that still claims this thread: a lock-free claim, `claim_quiet`, moves a claim without the holder, so every hart is looked at;
    // another thread's load there has replaced the claim already, and `clear_if` leaves that one)
    clear_others(cells, tid, Some(h));
    // (a state with no token, CNT1, is held all the same: the registers are the thread's; the token only says the next return reloads)
    debug_assert!(
        own.holds(t)
            || t.state
                .as_ref()
                .is_some_and(|(_, token)| *token == NO_TOKEN),
        "a claim for thread {tid} on hart {h} that does not hold its state"
    );
    t.set_holder(Some(h));
    cells.set(h, tid, t.regs_ptr().map_or(0, |p| p as usize));
}

/// The thread's state is going away or being replaced (it ended, or a debugger wrote its registers): a claim must not outlive the state it names. Only for
/// a thread that is on no hart. Under the thread's own lock.
pub fn drop_claim<C: ClaimCells>(cells: &C, tid: u64) {
    // (every hart: a lock-free claim moved it without the holder; another thread's load there has replaced the claim already, and is left)
    clear_others(cells, tid, None);
}

/// A thread's unit state behind the lock it is taken by (the kernel: the thread's `THREAD`).
pub trait Held<R> {
    /// Run `f` on the state with the lock held (on an empty state for a thread that has none).
    fn hold<X>(&self, f: impl FnOnce(&mut UnitThread<R>) -> X) -> X;
}

/// Thread `tid` ends: its claim is dropped and its saved registers are taken out of the record, in one hold of its lock (so whoever finds the claim
/// under that lock finds the registers). The registers are returned, to be freed with no lock. Only for a thread that is on no hart.
pub fn retire<R, C: ClaimCells>(cells: &C, rec: &impl Held<R>, tid: u64) -> Option<FBox<R>> {
    if cfg!(feature = "fault-fp-free-before-unclaim") {
        // (the negative control: the box is gone, and another holder of the lock can come in, while the claim still names it)
        let gone = rec.hold(|t| t.state.take());
        rec.hold(|_| ());
        drop_claim(cells, tid);
        return gone.map(|(r, _)| r);
    }
    rec.hold(|t| {
        drop_claim(cells, tid);
        t.holder = None;
        t.state.take().map(|(r, _)| r)
    })
}

/// The return to user mode of thread `tid` on hart `h` with **no lock** (OSP4 part 3), when its frame says Clean (it has state, saved) and `h`'s claim
/// names another thread or none: `regs`, the thread's saved copy (current: every trap from user mode saved what it dirtied, and nothing else writes it
/// while the thread runs), is loaded into the unit, every other hart's claim of `tid` is cleared (a thread is claimed by the one hart it runs on, and
/// this one claims it now) and `h` claims it. The locked paths go by the same claim ([`FpHart::return_claimed`]), so the hart's token, which this does not
/// set, decides nothing. Only the running thread on its own hart, interrupts off.
pub fn claim_quiet<C: ClaimCells, U: StateUnit>(
    cells: &C,
    unit: &mut U,
    regs: &U::Regs,
    tid: u64,
    h: usize,
) {
    unit.load(regs);
    clear_others(cells, tid, Some(h));
    cells.set(h, tid, regs as *const U::Regs as usize);
}

/// Where a trap that takes no lock may save the dirty unit: the address of `tid`'s saved copy, when this hart claims `tid` (the buffer is read first,
/// then the claim, as the cells were written).
pub fn light_target<C: ClaimCells>(cells: &C, h: usize, tid: u64) -> Option<usize> {
    let buf = cells.buf(h);
    if cells.claim(h) != tid || buf == 0 {
        return None;
    }
    Some(buf)
}

/// May the return to user mode skip the lock for this unit? Off: nothing is owed. Clean or Dirty: when this hart's claim names the thread (its registers
/// are the thread's). Initial never: the zero state is still to be loaded.
pub fn quiet_return<C: ClaimCells>(cells: &C, h: usize, tid: u64, frame: Lazy) -> bool {
    match frame {
        Lazy::Off => true,
        Lazy::Initial => false,
        Lazy::Clean | Lazy::Dirty => cells.claim(h) == tid,
    }
}
