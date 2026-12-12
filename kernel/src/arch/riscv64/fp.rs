//! Floating-point and vector state of user threads (slice A, OD76; PL2): the real FP and vector units behind `kcore::fp`'s protocol.
//!
//! The kernel itself does no floating point or vector work and runs with `sstatus.FS` and `sstatus.VS` Off (INVARIANTS C7, FP3): a unit is
//! switched on only inside `HartUnit`'s and `VecHartUnit`'s save and load, and every trap from user mode switches both off
//! again after saving what the user left in them. A user thread starts with both off; its first FP or vector
//! instruction traps as an illegal instruction and `first_use` enables the right unit (told apart by the instruction `stval` holds, or tried in
//! turn when it does not). A thread's saved state and what it was charged are fields of its own record's user part (`ksys::UThread`), under its `THREAD`
//! lock (OLF2); a hart's bookkeeping is in its `PerHart`, written by that hart alone with interrupts off; the token counters are atomics. No path here
//! takes the big kernel lock, and none holds two `THREAD` locks. A thread whose state is already in this hart's registers (the hart's *claim*, T166)
//! returns to user mode with no lock at all, and `light_save` saves dirty state on the lock-free trap paths.

use crate::trap::TrapFrame;
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicUsize, Ordering};
use kcore::fbox::FBox;
use kcore::fp::{FpHart, FpRegs, FpThread, Fs, Held, StateUnit, Tokens, VecRegs, VecThread};
use kcore::job::JobId;
use ksys::{PartDir, UThread, UserPart};

/// `sstatus.FS` (bits 14:13): Off 0, Initial 1, Clean 2, Dirty 3.
const FS_MASK: u64 = 3 << 13;
const FS_CLEAN: u64 = 2 << 13;
const FS_DIRTY: u64 = 3 << 13;
/// `sstatus.VS` (bits 10:9): the same four values.
const VS_MASK: u64 = 3 << 9;
const VS_CLEAN: u64 = 2 << 9;
const VS_DIRTY: u64 = 3 << 9;

/// The length of a vector register in bytes, read from `vlenb` on the boot hart (every other hart must agree: `check_hart`).
static VLENB: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

fn vlenb() -> usize {
    VLENB.load(core::sync::atomic::Ordering::Relaxed)
}

/// Read `vlenb` on the boot hart and keep it (boot, once). Panics for a vector length that is zero or not a power of two.
pub fn init_boot_hart() {
    let n = crate::arch::vlenb_read();
    assert!(
        n.is_power_of_two() && n <= 8192,
        "vlenb {n} is not a vector register length"
    );
    VLENB.store(n, core::sync::atomic::Ordering::Relaxed);
}

/// Enable `cbo.zero`, `cbo.clean`, `cbo.flush` and `cbo.inval` for user mode on this hart; the boot stops if a bit does not stick (PL3).
pub fn enable_cache_block_ops_or_stop() {
    assert!(
        crate::arch::enable_cache_block_ops(),
        "senvcfg: the cache-block bits (CBZE, CBCFE, CBIE) did not stick: M-mode must enable them (menvcfg) and the hart needs Zicbom and Zicboz"
    );
}

/// A secondary hart: its vector registers must be as long as the boot hart's, or the saved state of a thread would not fit.
pub fn check_hart() {
    let n = crate::arch::vlenb_read();
    assert!(
        n == vlenb(),
        "harts disagree on the vector register length: vlenb {n} here, {} on the boot hart",
        vlenb()
    );
}

/// The token counters of the two units (never a value twice: CNT1), one atomic each.
static TOKENS: Tokens = Tokens::starting_at(0);
static VTOKENS: Tokens = Tokens::starting_at(0);
/// The threads' FP and vector records that exist (the end-of-suite leak check: none may survive their process).
static RECORDS: AtomicUsize = AtomicUsize::new(0);

/// One hart's bookkeeping of one unit (`PerHart::fp_hart`, `PerHart::vec_hart`): written and read by that hart only, with interrupts off.
pub struct HartCell(UnsafeCell<FpHart>);
// SAFETY: every access is by the hart whose record holds it, with interrupts off (`with_hart`), so no two accesses are ever concurrent.
unsafe impl Sync for HartCell {}
impl HartCell {
    pub const fn new() -> HartCell {
        HartCell(UnsafeCell::new(FpHart::new()))
    }
}

/// Run `f` on this hart's bookkeeping of the FP unit (`fp`) or the vector unit. Interrupts are off, and `f` neither switches nor comes back here.
fn with_hart<T>(fp: bool, f: impl FnOnce(&mut FpHart) -> T) -> T {
    debug_assert!(
        !crate::irq::enabled(),
        "a hart's FP bookkeeping with interrupts on"
    );
    let me = crate::percpu::this();
    let cell = if fp { &me.fp_hart } else { &me.vec_hart };
    // SAFETY: this hart's own cell, interrupts off, and no caller of `with_hart` is reached from inside `f`, so this is the one reference to it.
    f(unsafe { &mut *cell.0.get() })
}

/// The token counters' first values, from the boot arguments (AB3: `ff=fptoken:` starts them near the 32-bit boundary): boot, one hart running.
pub fn init_tokens() {
    let n = crate::dtb::ff_value("fptoken").unwrap_or(0);
    TOKENS.start_at(n);
    VTOKENS.start_at(n);
}

/// This hart's FP registers.
struct HartUnit;

impl StateUnit for HartUnit {
    type Regs = FpRegs;
    fn save(&mut self) -> FpRegs {
        let mut r = FpRegs::ZERO;
        self.save_into(&mut r);
        r
    }

    /// In place: the trap paths save into the thread's own copy and build no 264-byte temporary (the kernel's stack budget, KT13).
    fn save_into(&mut self, r: &mut FpRegs) {
        let (f, fcsr) = (r.f.as_mut_ptr(), &mut r.fcsr as *mut u32);
        // SAFETY: `f` points at the 32 u64s of the live `&mut FpRegs` and `fcsr` at its u32, and only those are written; the unit is switched on for exactly these instructions and goes
        // back to Off; interrupts are off across the block (every caller runs in a trap or a tail with interrupts off, so no switch can save another thread's registers between the `csrs` and the `csrc`, and this hart's registers hold the thread's state (T242).
        unsafe {
            core::arch::asm!(
                "csrs sstatus, {on}",
                "fsd f0, 0({p})", "fsd f1, 8({p})", "fsd f2, 16({p})", "fsd f3, 24({p})",
                "fsd f4, 32({p})", "fsd f5, 40({p})", "fsd f6, 48({p})", "fsd f7, 56({p})",
                "fsd f8, 64({p})", "fsd f9, 72({p})", "fsd f10, 80({p})", "fsd f11, 88({p})",
                "fsd f12, 96({p})", "fsd f13, 104({p})", "fsd f14, 112({p})", "fsd f15, 120({p})",
                "fsd f16, 128({p})", "fsd f17, 136({p})", "fsd f18, 144({p})", "fsd f19, 152({p})",
                "fsd f20, 160({p})", "fsd f21, 168({p})", "fsd f22, 176({p})", "fsd f23, 184({p})",
                "fsd f24, 192({p})", "fsd f25, 200({p})", "fsd f26, 208({p})", "fsd f27, 216({p})",
                "fsd f28, 224({p})", "fsd f29, 232({p})", "fsd f30, 240({p})", "fsd f31, 248({p})",
                "frcsr {t}",
                "csrc sstatus, {off}",
                "sw {t}, 0({c})",
                p = in(reg) f,
                c = in(reg) fcsr,
                t = out(reg) _,
                on = in(reg) 1u64 << 13,
                off = in(reg) FS_MASK,
                options(nostack),
            );
        }
    }

    fn load(&mut self, r: &FpRegs) {
        let (f, fcsr) = (r.f.as_ptr(), u64::from(r.fcsr));
        // SAFETY: as `save`: `f` points at the 32 u64s of the live `&FpRegs`, `c` holds its fcsr value, they are only read, and interrupts are off across the block (every caller runs in a trap or a tail with interrupts off, so no switch can save another thread's registers between the `csrs` and the `csrc`. The FP registers are deliberately *not*
        // declared clobbered: the kernel executes no FP instruction of its own (it runs with the unit
        // off, INVARIANTS FP3), so the compiler holds nothing in them; declaring them would make it
        // save and restore the callee-saved ones with FP instructions in this function's prologue,
        // which trap with the unit off (found the hard way).
        unsafe {
            core::arch::asm!(
                "csrs sstatus, {on}",
                "fld f0, 0({p})", "fld f1, 8({p})", "fld f2, 16({p})", "fld f3, 24({p})",
                "fld f4, 32({p})", "fld f5, 40({p})", "fld f6, 48({p})", "fld f7, 56({p})",
                "fld f8, 64({p})", "fld f9, 72({p})", "fld f10, 80({p})", "fld f11, 88({p})",
                "fld f12, 96({p})", "fld f13, 104({p})", "fld f14, 112({p})", "fld f15, 120({p})",
                "fld f16, 128({p})", "fld f17, 136({p})", "fld f18, 144({p})", "fld f19, 152({p})",
                "fld f20, 160({p})", "fld f21, 168({p})", "fld f22, 176({p})", "fld f23, 184({p})",
                "fld f24, 192({p})", "fld f25, 200({p})", "fld f26, 208({p})", "fld f27, 216({p})",
                "fld f28, 224({p})", "fld f29, 232({p})", "fld f30, 240({p})", "fld f31, 248({p})",
                "fscsr {c}",
                "csrc sstatus, {off}",
                p = in(reg) f,
                c = in(reg) fcsr,
                on = in(reg) 1u64 << 13,
                off = in(reg) FS_MASK,
                options(nostack),
            );
        }
    }
}

/// This hart's vector registers (`vlenb` bytes each). The kernel is compiled without V, so the instructions are assembled with the extension on for
/// these blocks only.
struct VecHartUnit;

impl StateUnit for VecHartUnit {
    type Regs = VecRegs;

    fn save(&mut self) -> VecRegs {
        let mut r = VecRegs::zero(vlenb());
        self.save_into(&mut r);
        r
    }

    /// Save into the thread's existing buffer: nothing is allocated in the trap path.
    fn save_into(&mut self, r: &mut VecRegs) {
        let n = vlenb();
        if r.v.len() != n.saturating_mul(32) {
            return; // (a buffer of another length would be written out of bounds: never made by `first_use`)
        }
        let mut csrs = [0u64; 4]; // vstart, vcsr, vl, vtype
        let stride = n.saturating_mul(8);
        // SAFETY: `r.v` is 32 * vlenb bytes (checked above; `vlenb` is the same on every hart, `check_hart`) and each `vs8r.v` stores eight registers
        // (8 * vlenb bytes) at the pointer, which steps by that stride; `csrs` is four u64s. The registers are deliberately not declared
        // clobbered (the kernel holds nothing in them, as for FP). `vstart` is saved, zeroed and restored, the vector registers are only read, whole-register stores do not
        // depend on `vtype`/`vill`, the unit goes back to Off, and interrupts are off across the block (every caller runs in a trap or a tail with interrupts off, so no switch can save another thread's registers between the `csrs` and the `csrc` (T242).
        unsafe {
            core::arch::asm!(
                "csrs sstatus, {on}",
                ".option push",
                ".option arch, +v",
                // `vstart` first, then cleared: the whole-register stores skip the elements below it
                "csrr {vs}, vstart",
                "sd {vs}, 0({c})",
                "csrw vstart, zero",
                "vs8r.v v0, ({p})",
                "add {p}, {p}, {s}",
                "vs8r.v v8, ({p})",
                "add {p}, {p}, {s}",
                "vs8r.v v16, ({p})",
                "add {p}, {p}, {s}",
                "vs8r.v v24, ({p})",
                "csrr {t}, vcsr",
                "sd {t}, 8({c})",
                "csrr {t}, vl",
                "sd {t}, 16({c})",
                "csrr {t}, vtype",
                "sd {t}, 24({c})",
                // the unit goes on holding the thread's state (the hart keeps its token): `vstart` as it was
                "csrw vstart, {vs}",
                ".option pop",
                "csrc sstatus, {off}",
                p = inout(reg) r.v.as_mut_ptr() => _,
                s = in(reg) stride,
                c = in(reg) csrs.as_mut_ptr(),
                t = out(reg) _,
                vs = out(reg) _,
                on = in(reg) 1u64 << 9,
                off = in(reg) VS_MASK,
                options(nostack),
            );
        }
        [r.vstart, r.vcsr, r.vl, r.vtype] = csrs;
    }

    fn load(&mut self, r: &VecRegs) {
        let n = vlenb();
        if r.v.len() != n.saturating_mul(32) {
            return; // (as in `save_into`: the four `vl8re8.v` read 32 * vlenb bytes; every `VecRegs` has that length, and the length is now checked here too, T242)
        }
        let stride = n.saturating_mul(8);
        // a saved `vill` (the user's last vsetvl was illegal) is restored by an illegal vtype again: a reserved bit set
        let vtype = if r.vtype >> 63 != 0 { 1 << 8 } else { r.vtype };
        // SAFETY: as `save`, reading instead of writing. `vstart` is cleared first (a whole-register load skips elements below it), the length
        // and type are restored by `vsetvl` (it keeps the saved `vl`: that was already at most the maximum for this type), the registers by
        // `vl8re8.v` and the user's `vcsr` and `vstart` last. `r.v` is 32 * vlenb bytes (checked above); the user-written `vl`/`vtype`/`vcsr`/`vstart` go through `vsetvl` and WARL CSR
        // writes, which cannot trap in S-mode (a bad `vtype` only sets `vill`); interrupts are off across the block (every caller runs in a trap or a tail with interrupts off, so no switch can save another thread's registers between the `csrs` and the `csrc` (T242).
        unsafe {
            core::arch::asm!(
                "csrs sstatus, {on}",
                ".option push",
                ".option arch, +v",
                "csrw vstart, zero",
                "vsetvl zero, {vl}, {vt}",
                "vl8re8.v v0, ({p})",
                "add {p}, {p}, {s}",
                "vl8re8.v v8, ({p})",
                "add {p}, {p}, {s}",
                "vl8re8.v v16, ({p})",
                "add {p}, {p}, {s}",
                "vl8re8.v v24, ({p})",
                "csrw vcsr, {cs}",
                "csrw vstart, {st}",
                ".option pop",
                "csrc sstatus, {off}",
                p = inout(reg) r.v.as_ptr() => _,
                s = in(reg) stride,
                vl = in(reg) r.vl,
                vt = in(reg) vtype,
                cs = in(reg) r.vcsr,
                st = in(reg) r.vstart,
                on = in(reg) 1u64 << 9,
                off = in(reg) VS_MASK,
                options(nostack),
            );
        }
    }
}

fn hart() -> usize {
    crate::percpu::this()
        .index
        .load(core::sync::atomic::Ordering::Relaxed)
}

/// The per-hart claim cells of the FP unit, in the hart's record (`kcore::fp::ClaimCells`; the protocol is modelled in `kcore/tests/fp_claim_model.rs`).
struct FpCells;
/// The same for the vector unit.
struct VecCells;

impl kcore::fp::ClaimCells for FpCells {
    fn claim(&self, hart: usize) -> u64 {
        crate::percpu::hart(hart)
            .fs_claim
            .load(core::sync::atomic::Ordering::Acquire)
    }
    fn buf(&self, hart: usize) -> usize {
        crate::percpu::hart(hart)
            .fs_buf
            .load(core::sync::atomic::Ordering::Acquire)
    }
    fn set(&self, hart: usize, tid: u64, buf: usize) {
        let p = crate::percpu::hart(hart);
        p.fs_buf.store(buf, core::sync::atomic::Ordering::Release);
        // (a swap, not a store: a lock-free claim's write and another hart's `clear_if` are both read-modify-writes, as the loom model has them)
        let _ = p.fs_claim.swap(tid, core::sync::atomic::Ordering::AcqRel);
    }
    fn clear(&self, hart: usize) {
        let p = crate::percpu::hart(hart);
        p.fs_claim.store(0, core::sync::atomic::Ordering::Release);
        p.fs_buf.store(0, core::sync::atomic::Ordering::Release);
    }
    fn harts(&self) -> usize {
        crate::percpu::count()
    }
    fn clear_if(&self, hart: usize, tid: u64) -> bool {
        crate::percpu::hart(hart)
            .fs_claim
            .compare_exchange(
                tid,
                0,
                core::sync::atomic::Ordering::AcqRel,
                core::sync::atomic::Ordering::Relaxed,
            )
            .is_ok()
    }
}

impl kcore::fp::ClaimCells for VecCells {
    fn claim(&self, hart: usize) -> u64 {
        crate::percpu::hart(hart)
            .vs_claim
            .load(core::sync::atomic::Ordering::Acquire)
    }
    fn buf(&self, hart: usize) -> usize {
        crate::percpu::hart(hart)
            .vs_buf
            .load(core::sync::atomic::Ordering::Acquire)
    }
    fn set(&self, hart: usize, tid: u64, buf: usize) {
        let p = crate::percpu::hart(hart);
        p.vs_buf.store(buf, core::sync::atomic::Ordering::Release);
        // (a swap, not a store: a lock-free claim's write and another hart's `clear_if` are both read-modify-writes, as the loom model has them)
        let _ = p.vs_claim.swap(tid, core::sync::atomic::Ordering::AcqRel);
    }
    fn clear(&self, hart: usize) {
        let p = crate::percpu::hart(hart);
        p.vs_claim.store(0, core::sync::atomic::Ordering::Release);
        p.vs_buf.store(0, core::sync::atomic::Ordering::Release);
    }
    fn harts(&self) -> usize {
        crate::percpu::count()
    }
    fn clear_if(&self, hart: usize, tid: u64) -> bool {
        crate::percpu::hart(hart)
            .vs_claim
            .compare_exchange(
                tid,
                0,
                core::sync::atomic::Ordering::AcqRel,
                core::sync::atomic::Ordering::Relaxed,
            )
            .is_ok()
    }
}

/// What a frame's `sstatus` field says about a unit.
fn lazy_of(bits: u64, clean: u64, dirty: u64) -> kcore::fp::Lazy {
    if bits == 0 {
        kcore::fp::Lazy::Off
    } else if bits == dirty {
        kcore::fp::Lazy::Dirty
    } else if bits == clean {
        kcore::fp::Lazy::Clean
    } else {
        kcore::fp::Lazy::Initial
    }
}

/// Save what the user left dirty in the FP and vector units without the big lock, when this hart's claim names the running thread (so its
/// registers are in the unit and its saved copy is at a known address): the trap paths that take no lock (L12b, L12c) use it so that a thread
/// whose compiled code touches vector registers (the whole user build is RVA23U64) still gets the quiet path. Returns false if state is
/// dirty that it could not save: the caller takes the full path, whose `entry_save` saves under the thread's lock.
pub fn light_save(frame: &mut TrapFrame) -> bool {
    use core::sync::atomic::Ordering::Acquire;
    if frame.sstatus & (1 << 8) != 0 {
        return true;
    }
    let (fsb, vsb) = (frame.sstatus & FS_MASK, frame.sstatus & VS_MASK);
    if fsb != FS_DIRTY && vsb != VS_DIRTY {
        return true;
    }
    if cfg!(feature = "fault-skip-fp-save") {
        return false;
    }
    let tid = crate::thread::current();
    let me = crate::percpu::this();
    if vsb == VS_DIRTY {
        let Some(buf) = kcore::fp::light_target(&VecCells, me.index.load(Acquire), tid) else {
            return false;
        };
        // SAFETY: the claim names the thread running here (set by this hart: under the thread's lock together with the holder and `vs_buf`, or with no lock
        // when it loaded the thread's copy, `claim_quiet`, OSP4 part 3; another hart clears it only when it loads or saves the same thread, which cannot run in two places, and thread ids are never reused), so its registers are in this hart's unit and nothing else
        // touches its saved copy. `buf` is the address of that copy's box, which is freed or replaced only by `thread_gone` and `write_vec`'s replacement, each of which drops
        // the claim first under the thread's lock and runs only for a thread that is not running (T242).
        unsafe { VecHartUnit.save_into(&mut *(buf as *mut VecRegs)) };
        frame.sstatus = (frame.sstatus & !VS_MASK) | VS_CLEAN;
    }
    if fsb == FS_DIRTY {
        let Some(buf) = kcore::fp::light_target(&FpCells, me.index.load(Acquire), tid) else {
            return false;
        };
        // SAFETY: as above, for the FP unit's copy (`fs_claim`, `fs_buf`; `write_fp`'s replacement drops the claim first, for a parked target) (T242).
        unsafe { HartUnit.save_into(&mut *(buf as *mut FpRegs)) };
        frame.sstatus = (frame.sstatus & !FS_MASK) | FS_CLEAN;
    }
    true
}

/// The save at a trap's entry (OD316, OSP7), before anything else of a trap from user mode can use this hart's FP registers: what the user left dirty
/// is saved, and the units are off for the kernel (idempotent for one trap: the frame says Clean afterwards). `light_save` saves in place whenever
/// this hart's claim names the running thread, which it does for a thread whose state this hart's unit holds (every load and save of it here sets the
/// claim, with the thread's lock or without: T166, OSP4 part 3), so the steady paths take no lock. Only a unit dirty with no claim here takes the
/// thread's own lock (counted: `debug_stat` 343), interrupt context included (amendment (l) of 2026-12-08, OD337 (3): the one interrupt-context take
/// of the class, and the thread it interrupted was in user mode, so it holds no lock).
pub fn entry_save(frame: &mut TrapFrame) {
    if frame.sstatus & (1 << 8) != 0 {
        return; // from the kernel
    }
    if !light_save(frame) {
        SLOW_SAVES.fetch_add(1, Ordering::Relaxed);
        // (ORG5: the slow save is the trap's work on the unit, not the call's: what it takes is on the path `fp_slow`)
        let was = crate::census::enter_off(crate::census::path::FP_SLOW);
        // (the negative-control kernel forgets to save: the test that guards the save must then fail)
        if !cfg!(feature = "fault-skip-fp-save") {
            save_slow(frame);
        }
        crate::census::set_path_off(was);
    }
    // SAFETY: clears sstatus.FS and sstatus.VS only: the kernel runs with the FP and vector units off.
    unsafe { core::arch::asm!("csrc sstatus, {}", in(reg) FS_MASK | VS_MASK) };
}

/// The entries whose dirty state could not be saved with no lock (`entry_save`'s slow way), since boot: `debug_stat` 343.
pub static SLOW_SAVES: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// `entry_save`'s slow way: the running thread's dirty units saved into its own record and claimed, under its own lock (a frame of its own: KT13).
#[inline(never)]
#[allow(clippy::expect_used)] // INVARIANT: a trap from user mode is a user thread's, which has its part
fn save_slow(frame: &mut TrapFrame) {
    let dirty = frame.sstatus & FS_MASK == FS_DIRTY;
    let vdirty = frame.sstatus & VS_MASK == VS_DIRTY;
    if !dirty && !vdirty {
        return;
    }
    let tid = crate::thread::current();
    let part = crate::thread::own_part().expect("a user thread has its part");
    let mut g = part.lock();
    if vdirty {
        let ok = save_unit(g.vec.as_deref_mut(), &VTOKENS, tid, false, &mut VecHartUnit);
        assert!(
            ok,
            "the vector unit was dirty for a thread that never enabled it"
        );
        frame.sstatus = (frame.sstatus & !VS_MASK) | VS_CLEAN;
    }
    if dirty {
        let ok = save_unit(g.fp.as_deref_mut(), &TOKENS, tid, true, &mut HartUnit);
        assert!(
            ok,
            "the FP unit was dirty for a thread that never enabled it"
        );
        frame.sstatus = (frame.sstatus & !FS_MASK) | FS_CLEAN;
    }
}

/// Save one dirty unit into the running thread's state and claim it (false: the thread has no state). The thread's own lock is held.
fn save_unit<U: StateUnit>(
    t: Option<&mut kcore::fp::UnitThread<U::Regs>>,
    tokens: &Tokens,
    tid: u64,
    fp: bool,
    unit: &mut U,
) -> bool {
    debug_assert!(
        crate::bkl::thread_held(tid),
        "a save without the thread's lock"
    );
    let Some(t) = t else {
        return false;
    };
    let h = hart();
    with_hart(fp, |own| {
        let ok = own.trap_entry(t, true, tokens, unit);
        claim_unit(fp, t, own, tid, h);
        ok
    })
}

/// This hart's register file now holds `tid`'s latest FP (`fp`) or vector state: record the claim, and drop the one the thread's previous holder
/// hart had (that copy is stale now). Under the thread's lock.
fn claim_unit<R>(fp: bool, t: &mut kcore::fp::UnitThread<R>, own: &FpHart, tid: u64, h: usize) {
    if fp {
        kcore::fp::claim(&FpCells, t, own, tid, h);
    } else {
        kcore::fp::claim(&VecCells, t, own, tid, h);
    }
}

/// About to return to user mode: put the thread's FP and vector state in the units (if it has any) and set the
/// returned `sstatus.FS` and `sstatus.VS` accordingly. Interrupts off.
pub fn return_to_user(frame: &mut TrapFrame) {
    return_to_user_with(frame);
}

/// One unit's half of the slow return under the thread's lock: the claim decides whether the unit already holds the thread's latest registers; it holds
/// them afterwards, and the hart claims the thread.
fn return_unit<U: StateUnit>(
    t: Option<&mut kcore::fp::UnitThread<U::Regs>>,
    tid: u64,
    fp: bool,
    dirty: bool,
    unit: &mut U,
) -> Fs {
    debug_assert!(
        crate::bkl::thread_held(tid),
        "a load without the thread's lock"
    );
    let Some(t) = t else {
        return Fs::Off;
    };
    // (the claim decides, OSP4 part 3: it names the thread while its registers are the thread's latest, saved or not (a trap that
    // skipped `trap_entry` left them dirty). A lock-free return, `kcore::fp::claim_quiet`, moves claims without the hart's token, so the token
    // decides nothing)
    let here = if fp {
        kcore::fp::ClaimCells::claim(&FpCells, hart()) == tid
    } else {
        kcore::fp::ClaimCells::claim(&VecCells, hart()) == tid
    };
    debug_assert!(
        !dirty || here,
        "returning to a thread with unsaved dirty state that is not in this hart's unit"
    );
    let h = hart();
    with_hart(fp, |own| {
        let fs = own.return_claimed(t, unit, here);
        claim_unit(fp, t, own, tid, h);
        fs
    })
}

/// The slow way of `return_to_user_with`, under the running thread's own lock (a frame of its own: KT13).
#[inline(never)]
fn return_slow(tid: u64, fsb: u64, vsb: u64) -> (Option<Fs>, Option<Fs>) {
    let Some(part) = crate::thread::own_part() else {
        return (None, None);
    };
    let mut g = part.lock();
    let fs = (fsb != 0).then(|| {
        return_unit(
            g.fp.as_deref_mut(),
            tid,
            true,
            fsb == FS_DIRTY,
            &mut HartUnit,
        )
    });
    let vs = (vsb != 0).then(|| {
        return_unit(
            g.vec.as_deref_mut(),
            tid,
            false,
            vsb == VS_DIRTY,
            &mut VecHartUnit,
        )
    });
    (fs, vs)
}

/// The returns that loaded a thread's saved copy with no lock (`kcore::fp::claim_quiet`, OSP4 part 3): `debug_stat` 337.
pub static QUIET_LOADS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// The returns to user mode that took the thread's lock for the FP or vector state (a first load, a thread whose saved copy is not current):
/// `debug_stat` 338.
pub static LOCKED_RETURNS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// Publish where thread `tid`'s saved copies live (`thread::set_fp_bufs`) for the lock-free return (`return_to_user_with`), after a path that holds the
/// thread's lock made or replaced a box (0: none).
fn publish_bufs(t: &mut UThread, tid: u64) {
    let fp =
        t.fp.as_deref_mut()
            .and_then(|t| t.regs_ptr())
            .map_or(0, |p| p as usize);
    let vec = t
        .vec
        .as_deref_mut()
        .and_then(|t| t.regs_ptr())
        .map_or(0, |p| p as usize);
    crate::thread::set_fp_bufs(tid, [fp, vec]);
}

fn return_to_user_with(frame: &mut TrapFrame) {
    if frame.sstatus & (1 << 8) != 0 {
        return;
    }
    // A thread with no FP or vector state has `FS` and `VS` Off in its frame (a thread that has state always returns
    // with Clean or Dirty, and `first_use` sets Initial), so the common case takes no lock at all:
    // taking the big lock on every return to user mode made syscalls with many live processes at four
    // harts several times slower (found by `syscalls_stay_fast_with_many_live_processes` in CI).
    let (fsb, vsb) = (frame.sstatus & FS_MASK, frame.sstatus & VS_MASK);
    if fsb | vsb == 0 {
        return;
    }
    // A thread that has used a unit takes no lock either while this hart's registers still hold its latest state (T166; with the user build on
    // RVA23U64 nearly every thread has used the vector unit): the frame says Clean or Dirty (not Initial: no load is owed) and this hart's claim
    // names the thread. The claim is set where the state is saved or loaded and is cleared when another hart saves or loads the thread's state.
    let tid = crate::thread::current();
    let me = crate::percpu::this();
    let h = me.index.load(core::sync::atomic::Ordering::Relaxed);
    let mut fs_ok = kcore::fp::quiet_return(&FpCells, h, tid, lazy_of(fsb, FS_CLEAN, FS_DIRTY));
    let mut vs_ok = kcore::fp::quiet_return(&VecCells, h, tid, lazy_of(vsb, VS_CLEAN, VS_DIRTY));
    // (OSP4 part 3: a thread whose saved copy is current (its frame says Clean) and whose hart's claim names another thread, two threads taking turns on
    // one hart, loads its copy here with no lock: `kcore::fp::claim_quiet`. a frame that says Initial goes the slow way)
    if !(fs_ok && vs_ok) {
        let bufs = crate::thread::running_fp_bufs();
        if !fs_ok && lazy_of(fsb, FS_CLEAN, FS_DIRTY) == kcore::fp::Lazy::Clean && bufs[0] != 0 {
            // SAFETY: `bufs[0]` is the address of this thread's boxed FP copy, published by the locked paths that make or replace the box (`publish_bufs`)
            // and cleared before it is freed, read from this hart's copy (`PerHart::run_fp_bufs`, written with `running` when the thread was switched in
            // and by `set_fp_bufs` while it runs here, so it is the running thread's); it is freed only by the thread itself on its way out (`thread_gone`, after its copy here was cleared, and it
            // never returns to user mode) or replaced for a parked thread (a debugger's write), and this thread is running here with interrupts off, so the box is alive and nothing else writes it (every trap from user
            // mode saved what the thread dirtied into it). Read only.
            let regs = unsafe { &*(bufs[0] as *const FpRegs) };
            kcore::fp::claim_quiet(&FpCells, &mut HartUnit, regs, tid, h);
            fs_ok = true;
        }
        if !vs_ok && lazy_of(vsb, VS_CLEAN, VS_DIRTY) == kcore::fp::Lazy::Clean && bufs[1] != 0 {
            // SAFETY: as above, for the thread's boxed vector copy.
            let regs = unsafe { &*(bufs[1] as *const VecRegs) };
            kcore::fp::claim_quiet(&VecCells, &mut VecHartUnit, regs, tid, h);
            vs_ok = true;
        }
        if fs_ok && vs_ok {
            QUIET_LOADS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            return;
        }
    }
    if fs_ok && vs_ok {
        return;
    }
    // (ORG5: the slow way's work on the units is the trap's, not the call's: what it takes is on the path `fp_slow`)
    let was = crate::census::enter_off(crate::census::path::FP_SLOW);
    LOCKED_RETURNS.fetch_add(1, Ordering::Relaxed);
    let (fs, vs) = return_slow(tid, fsb, vsb);
    crate::census::set_path_off(was);
    match fs {
        None => {}
        Some(Fs::Off) => frame.sstatus &= !FS_MASK,
        // (a trap that did not go through `trap_entry`, a light IPI, leaves dirty state in the unit:
        // it stays dirty so the next trap saves it)
        Some(Fs::Clean) if frame.sstatus & FS_MASK != FS_DIRTY => {
            frame.sstatus = (frame.sstatus & !FS_MASK) | FS_CLEAN
        }
        Some(Fs::Clean) => {}
    }
    match vs {
        None => {}
        Some(Fs::Off) => frame.sstatus &= !VS_MASK,
        Some(Fs::Clean) if frame.sstatus & VS_MASK != VS_DIRTY => {
            frame.sstatus = (frame.sstatus & !VS_MASK) | VS_CLEAN
        }
        Some(Fs::Clean) => {}
    }
}

/// An illegal instruction from user mode: this may be the first use of the FP unit or of the vector unit by this thread. The instruction the
/// trap reports (`stval`) says which; when it says nothing (0) the units are tried in turn. The unit is enabled, from zeros, and
/// true is returned (the instruction is then retried; if it traps again its unit is on and the trap is a real illegal instruction).
pub fn first_use(frame: &mut TrapFrame) -> bool {
    if kcore::fp::is_vector_insn(frame.stval) {
        // (a vector-FP instruction such as `vfadd.vv` is a vector instruction that is also the thread's first FP use, with the vector unit already on)
        return match vec_first_use(frame) {
            Some(on) => on || fp_first_use(frame),
            None => false, // (the job is at its kernel-memory limit: the instruction faults; the FP unit is not tried)
        };
    }
    fp_first_use(frame) || (frame.stval == 0 && vec_first_use(frame).unwrap_or(false))
}

/// The first FP use: the record made and charged, the zero state enabled, loaded and claimed, in **one hold** of the thread's own lock (P22 of LA6).
#[inline(never)]
fn fp_first_use(frame: &mut TrapFrame) -> bool {
    if frame.sstatus & FS_MASK != 0 {
        return false;
    }
    let Some(part) = crate::thread::own_part() else {
        return false;
    };
    let tid = crate::thread::current();
    let job = crate::user::job_of_own(part);
    let Ok(rec) = FBox::try_new(FpThread::new()) else {
        return false;
    };
    let mut g = part.lock();
    let g: &mut UThread = &mut g;
    if g.fp.is_some() {
        return false;
    }
    // (the state is the job's kernel memory: a job at its limit cannot give a thread more; the instruction then faults like any illegal one)
    if !charge_state(&mut g.fp_charge, job, kcore::fp::FP_STATE_BYTES) {
        return false;
    }
    let t = g.fp.insert(rec);
    RECORDS.fetch_add(1, Ordering::Relaxed);
    t.enable(&TOKENS);
    return_unit(Some(&mut **t), tid, true, false, &mut HartUnit);
    frame.sstatus = (frame.sstatus & !FS_MASK) | FS_CLEAN;
    publish_bufs(g, tid);
    true
}

/// `Some(enabled)`, or `None` when the job could not be charged for the state. As `fp_first_use`.
#[inline(never)]
fn vec_first_use(frame: &mut TrapFrame) -> Option<bool> {
    if frame.sstatus & VS_MASK != 0 {
        return Some(false);
    }
    let Some(part) = crate::thread::own_part() else {
        return Some(false);
    };
    let tid = crate::thread::current();
    let job = crate::user::job_of_own(part);
    let rec = FBox::try_new(VecThread::new()).ok()?;
    let zero = VecRegs::zero(vlenb());
    let mut g = part.lock();
    let g: &mut UThread = &mut g;
    if g.vec.is_some() {
        return Some(false);
    }
    if !charge_state(&mut g.vec_charge, job, kcore::fp::vec_state_bytes(vlenb())) {
        return None;
    }
    let t = g.vec.insert(rec);
    RECORDS.fetch_add(1, Ordering::Relaxed);
    t.enable_with(&VTOKENS, zero);
    return_unit(Some(&mut **t), tid, false, false, &mut VecHartUnit);
    frame.sstatus = (frame.sstatus & !VS_MASK) | VS_CLEAN;
    publish_bufs(g, tid);
    Some(true)
}

/// Charge `bytes` of register state to the job `job` of a user thread, once (a thread already charged pays nothing more); `false` when the job is at its
/// kernel-memory limit. Kernel threads are not charged. Under the thread's lock; the ledger's charge takes no lock (LGS3).
///
/// `job` is the thread's job (`None` for a kernel thread), named by the caller (KT14: this function opens no state).
fn charge_state(book: &mut Option<(JobId, u64)>, job: Option<JobId>, bytes: u64) -> bool {
    if book.is_some() {
        return true;
    }
    let Some(job) = job else {
        return true;
    };
    let mut j_g = crate::kmem::jobs();
    let j = j_g.parts();
    if j.jobs
        .charge(job, kcore::job::Resource::KernelBytes, bytes)
        .is_err()
    {
        return false;
    }
    j.jobs.retain(job);
    *book = Some((job, bytes));
    true
}

/// Give back what `charge_state` charged.
fn credit_state(book: Option<(JobId, u64)>) {
    if let Some((job, bytes)) = book {
        let mut j_g = crate::kmem::jobs();
        let j = j_g.parts();
        j.jobs.credit(job, kcore::job::Resource::KernelBytes, bytes);
        j.jobs.release(job);
    }
}

/// A thread's FP state behind its own lock (`kcore::fp::Held`); a thread with none is an empty one.
struct FpOf<'a>(&'a UserPart);
struct VecOf<'a>(&'a UserPart);

impl Held<FpRegs> for FpOf<'_> {
    fn hold<X>(&self, f: impl FnOnce(&mut FpThread) -> X) -> X {
        match self.0.lock().fp.as_deref_mut() {
            Some(t) => f(t),
            None => f(&mut FpThread::new()),
        }
    }
}

impl Held<VecRegs> for VecOf<'_> {
    fn hold<X>(&self, f: impl FnOnce(&mut VecThread) -> X) -> X {
        match self.0.lock().vec.as_deref_mut() {
            Some(t) => f(t),
            None => f(&mut VecThread::new()),
        }
    }
}

/// A thread has ended (or never ran and never will): forget its FP and vector state. By the thread itself on its way out, or by the teardown of its
/// process for a thread that is on no hart.
pub fn thread_gone(tid: u64) {
    // (first: a debugger's write or read holds this lock alone, and one that comes after this hold finds the thread gone, so that it makes no
    // record, charge or retain that nothing would give back, and publishes no copy after the clearing below)
    crate::thread::KERNEL_PARTS.with(tid, &mut |part| part.lock().regs_gone = true);
    // (the lock-free return's copies go before the boxes do)
    crate::thread::set_fp_bufs(tid, [0, 0]);
    crate::thread::KERNEL_PARTS.with(tid, &mut |part| {
        // (a claim must not outlive the state it names: `retire` drops it and takes the registers in one hold)
        let regs = kcore::fp::retire(&FpCells, &FpOf(part), tid);
        let vregs = kcore::fp::retire(&VecCells, &VecOf(part), tid);
        let (rec, vrec, charge, vcharge) = {
            let mut g = part.lock();
            (
                g.fp.take(),
                g.vec.take(),
                g.fp_charge.take(),
                g.vec_charge.take(),
            )
        };
        let n = usize::from(rec.is_some()) + usize::from(vrec.is_some());
        RECORDS.fetch_sub(n, Ordering::Relaxed);
        drop((regs, vregs, rec, vrec)); // (freed with no lock held)
        credit_state(charge);
        credit_state(vcharge);
    });
}

/// (the end-of-range boot, T261 A5) Have the FP and the vector token counters handed out their last token (`kcore::fp::Tokens::exhausted`)?
#[cfg(not(feature = "release"))]
pub fn tokens_exhausted() -> (bool, bool) {
    (TOKENS.exhausted(), VTOKENS.exhausted())
}

/// How many FP and vector records threads hold (the end-of-suite leak check: none may survive their process).
pub fn entry_count() -> usize {
    RECORDS.load(Ordering::Relaxed)
}

// ---- EX1: reading and writing a stopped thread's FP and vector state ----

/// The vector register length in bytes, or `None` when this machine has no vector unit.
pub fn vector_vlenb() -> Option<usize> {
    let n = vlenb();
    (n > 0).then_some(n)
}

/// The thread's FP state in the layout of `abi::thread_state::FP` (f0 to f31, then fcsr), zeros for a thread that never used the unit, appended to
/// `out`, whose capacity holds it (the caller reserves it before it takes the thread's lock). `t` is the thread's locked part; the thread is stopped:
/// its last trap saved what it had in the unit.
pub fn read_fp(t: &UThread, out: &mut alloc::vec::Vec<u8>) {
    match t.fp.as_deref().and_then(|t| t.regs()) {
        Some(r) => {
            for w in &r.f {
                out.extend_from_slice(&w.to_le_bytes());
            }
            out.extend_from_slice(&u64::from(r.fcsr).to_le_bytes());
        }
        None => out.resize(FP_STATE_LEN, 0),
    }
}

/// The length of the FP state of `read_fp`: f0 to f31 and fcsr.
pub const FP_STATE_LEN: usize = 33 * 8;

/// Write the thread's FP state (the layout of `read_fp`; `fcsr` keeps its 8 defined bits). Allocates the state for a thread that has none,
/// charged to its job. `t` is the thread's locked part (`tid`'s). The return to user mode of the thread loads the state (`apply_written`; a thread that
/// has not run gets it at its first entry, `mark_present`). False when the job cannot be charged or there is no memory for the record.
pub fn write_fp(t: &mut UThread, tid: u64, job: Option<JobId>, w: &[u64; 33]) -> bool {
    debug_assert!(
        crate::bkl::thread_held(tid),
        "a write without the thread's lock"
    );
    let rec = match t.fp {
        Some(_) => None,
        None => match FBox::try_new(FpThread::new()) {
            Ok(rec) => Some(rec),
            Err(_) => return false,
        },
    };
    if !charge_state(&mut t.fp_charge, job, kcore::fp::FP_STATE_BYTES) {
        return false;
    }
    // (the claim goes: the hart that holds the old registers loads the new ones at the thread's next return there)
    kcore::fp::drop_claim(&FpCells, tid);
    if let Some(rec) = rec {
        t.fp = Some(rec);
        RECORDS.fetch_add(1, Ordering::Relaxed);
    }
    if let Some(u) = t.fp.as_deref_mut() {
        u.replace_regs_with(&TOKENS, |r| {
            r.f.copy_from_slice(&w[..32]);
            r.fcsr = (w[32] & 0xff) as u32;
        });
    }
    publish_bufs(t, tid);
    true
}

/// The length of the vector state of `read_vec`: 32 bytes of CSRs, then v0 to v31.
pub fn vec_state_len() -> usize {
    32usize.saturating_add(vlenb().saturating_mul(32))
}

/// The thread's vector state in the layout of `abi::thread_state::VECTOR`: vtype, vl, vstart, vcsr, then v0 to v31 (`vlenb` bytes each), into `out`,
/// whose capacity holds `vec_state_len` bytes (the caller reserves it before it takes the thread's lock). `t` as in `read_fp`.
pub fn read_vec(t: &UThread, out: &mut alloc::vec::Vec<u8>) {
    out.clear();
    match t.vec.as_deref().and_then(|t| t.regs()) {
        Some(r) => {
            for w in [r.vtype, r.vl, r.vstart, r.vcsr] {
                out.extend_from_slice(&w.to_le_bytes());
            }
            out.extend_from_slice(&r.v);
        }
        None => out.resize(vec_state_len(), 0),
    }
}

/// The registers `bytes` (the layout of `read_vec`, of exactly `vec_state_len` bytes) as a register file, made before the thread's lock is taken.
/// `None` when there is no memory.
pub fn vec_regs(bytes: &[u8]) -> Option<VecRegs> {
    let word = |i: usize| {
        let mut b = [0u8; 8];
        b.copy_from_slice(&bytes[i * 8..i * 8 + 8]);
        u64::from_le_bytes(b)
    };
    let mut v = alloc::vec::Vec::new();
    v.try_reserve_exact(bytes.len().saturating_sub(32)).ok()?;
    v.extend_from_slice(&bytes[32..]);
    Some(VecRegs {
        v,
        vtype: word(0),
        vl: word(1),
        vstart: word(2),
        vcsr: word(3),
    })
}

/// Write the thread's vector state. As `write_fp`.
pub fn write_vec(t: &mut UThread, tid: u64, job: Option<JobId>, regs: VecRegs) -> bool {
    debug_assert!(
        crate::bkl::thread_held(tid),
        "a write without the thread's lock"
    );
    let rec = match t.vec {
        Some(_) => None,
        None => match FBox::try_new(VecThread::new()) {
            Ok(rec) => Some(rec),
            Err(_) => return false,
        },
    };
    if !charge_state(&mut t.vec_charge, job, kcore::fp::vec_state_bytes(vlenb())) {
        return false;
    }
    kcore::fp::drop_claim(&VecCells, tid);
    if let Some(rec) = rec {
        t.vec = Some(rec);
        RECORDS.fetch_add(1, Ordering::Relaxed);
    }
    if let Some(u) = t.vec.as_deref_mut() {
        u.replace_regs(&VTOKENS, regs);
    }
    publish_bufs(t, tid);
    true
}

/// A thread's FP or vector state was written while it was parked: its frame says Initial so the return to user mode loads it (the thread does
/// this to its own frame when it wakes).
pub fn apply_written(tid: u64, frame: &mut TrapFrame, fp: bool, vec: bool) {
    if tid == crate::thread::current() {
        crate::thread::refresh_running_fp_bufs();
    }
    if fp {
        frame.sstatus = (frame.sstatus & !FS_MASK) | (1 << 13);
    }
    if vec {
        frame.sstatus = (frame.sstatus & !VS_MASK) | (1 << 9);
    }
}

/// A thread is about to run for the first time from a register image: if state was written for it beforehand, the units are to be loaded.
pub fn mark_present(tid: u64, frame: &mut TrapFrame) {
    if tid == crate::thread::current() {
        crate::thread::refresh_running_fp_bufs();
    }
    let Some(part) = crate::thread::own_part() else {
        return;
    };
    let g = part.lock();
    if g.fp.as_deref().is_some_and(|t| t.enabled()) {
        frame.sstatus = (frame.sstatus & !FS_MASK) | (1 << 13);
    }
    if g.vec.as_deref().is_some_and(|t| t.enabled()) {
        frame.sstatus = (frame.sstatus & !VS_MASK) | (1 << 9);
    }
}
