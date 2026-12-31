//! Kernel traps. S1 handles page faults (the lazy-commit path through
//! `kcore::aspace`) and treats everything else as fatal. No user mode yet, so every
//! trap comes from the kernel itself, on the kernel stack.
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::panic,
    clippy::unreachable
)] // KT3 (KERNEL-V1-SPEC 7.4): no panic a program can cause; remaining sites carry `#[allow] // INVARIANT:` (scripts/kernel_allows.py)

use crate::arch::{Fault, FaultKind, UserTrap};
use crate::{finisher, kmem};
use core::arch::global_asm;
use core::sync::atomic::{AtomicU64, Ordering};
use kcore::aspace::{Access, FaultError};
use kcore::testlog;

/// Bytes of a saved trap frame: where a thread's frame sits below its kernel stack's top (`trap_entry`, `enter_user_frame`).
pub const FRAME_BYTES: u64 = 288;
const _: () = assert!(core::mem::size_of::<TrapFrame>() == FRAME_BYTES as usize);

/// Saved registers: x0 is unused (slot kept so the index is the register number),
/// then the trap CSRs.
#[repr(C)]
pub struct TrapFrame {
    x: [u64; 32],
    pub sepc: u64,
    pub scause: u64,
    pub stval: u64,
    pub sstatus: u64,
}

impl TrapFrame {
    /// An all-zero frame (a hart's scratch frame, before it is filled).
    pub const ZERO: TrapFrame = TrapFrame {
        x: [0; 32],
        sepc: 0,
        scause: 0,
        stval: 0,
        sstatus: 0,
    };

    /// Was this frame saved by a trap from user mode?
    #[inline(always)]
    pub fn is_from_user(&self) -> bool {
        self.sstatus & (1 << 8) == 0
    }

    /// Is this trap from user mode a system call? (The hot path: cheaper than building the whole decoded trap.)
    #[inline(always)]
    pub fn is_syscall(&self) -> bool {
        self.scause == 8
    }

    /// Decode a trap taken from user mode.
    pub fn decode_user(&self) -> UserTrap {
        let (kind, access) = match self.scause {
            8 => return UserTrap::Syscall,
            12 => (FaultKind::PageFault, Some(Access::Exec)),
            13 => (FaultKind::PageFault, Some(Access::Read)),
            15 => (FaultKind::PageFault, Some(Access::Write)),
            2 => (FaultKind::Illegal, None),
            3 => (FaultKind::Breakpoint, None),
            0 | 4 | 6 => (FaultKind::Misaligned, None),
            1 | 5 | 7 => (FaultKind::Access, None),
            _ => (FaultKind::Other, None),
        };
        UserTrap::Fault(Fault {
            kind,
            address: self.stval,
            pc: self.sepc,
            access,
            code: self.scause,
        })
    }

    /// Step past the instruction that trapped (a system call returns to the next instruction).
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: the program counter of a user trap is a user address, far from u64::MAX
    #[inline(always)]
    pub fn skip_trap_instruction(&mut self) {
        self.sepc += 4;
    }

    /// The address of the instruction that trapped.
    pub fn pc(&self) -> u64 {
        self.sepc
    }

    /// The user's register `x{n}` (a0 is 10, a7 is 17).
    #[allow(clippy::indexing_slicing)] // INVARIANT: n < 32, the register count of the trap frame (callers pass constants)
    pub fn arg(&self, n: usize) -> u64 {
        self.x[n]
    }

    /// The registers of a thread that has not run yet (or of a frame being built for one): the GENERAL layout of `abi::thread_state` (x1 to x31,
    /// then pc), user mode with interrupts on at the `sret`, the FP and vector units off.
    #[allow(clippy::indexing_slicing)] // INVARIANT: the layout has 32 words; word 31 is the pc, words 0 to 30 are x1 to x31 (x has 32 slots)
    pub fn from_general(words: &[u64; 32]) -> TrapFrame {
        let mut f = TrapFrame {
            x: [0; 32],
            sepc: words[31],
            scause: 0,
            stval: 0,
            sstatus: (1 << 5) | (2 << 32), // SPIE, and UXL 64-bit (a trap's own frame has it: a WARL field written as it reads)
        };
        f.x[1..].copy_from_slice(&words[..31]);
        f
    }

    /// The user's registers in the GENERAL layout (x1 to x31, then pc).
    pub fn general(&self) -> [u64; 32] {
        let mut w = [0u64; 32];
        w[..31].copy_from_slice(&self.x[1..]);
        w[31] = self.sepc;
        w
    }

    /// Replace the user's registers with the GENERAL layout (the caller has checked the pc).
    pub fn set_general(&mut self, words: &[u64; 32]) {
        self.x[1..].copy_from_slice(&words[..31]);
        self.sepc = words[31];
    }

    /// Put syscall results in a0 (and a1, a2 when given).
    /// The third result register, `a3` (CALL2: `channel_read` returns the reply id of the request it read, 0 for a plain message; no other call writes it).
    pub fn set_a3(&mut self, v: u64) {
        self.x[13] = v;
    }

    pub fn set_return(&mut self, a0: u64, a1: Option<u64>, a2: Option<u64>) {
        self.x[10] = a0;
        if let Some(v) = a1 {
            self.x[11] = v;
        }
        if let Some(v) = a2 {
            self.x[12] = v;
        }
    }
}

/// A trap was taken with `sp` in a kernel stack's guard: a kernel stack overflow. Runs on the hart's
/// emergency stack; reports through the panic handler (the structured `##PANIC` line the boot harness
/// reads) and ends the run.
#[no_mangle]
#[allow(clippy::panic)] // INVARIANT: a kernel stack overflow is fatal by design: this is the panic that reports it
extern "C" fn stack_overflow(sepc: u64, stval: u64, sp: u64) -> ! {
    if cfg!(all(feature = "release", not(feature = "release-suite"))) {
        panic!("kernel stack overflow in a guard page")
    }
    panic!(
        "kernel stack overflow: sp {sp:#x} in a guard page (sepc {:#x} minus the slide, stval {stval:#x})",
        sepc.wrapping_sub(super::boot::slide())
    )
}

global_asm!(
    r#"
    .section .text
    .balign 4
    .globl trap_entry
trap_entry:
    csrrw tp, sscratch, tp       # user mode: tp = &PerHart, sscratch = the user's tp
                                 # kernel: tp = 0 (sscratch is 0 in the kernel), sscratch = &PerHart
    bnez  tp, 2f                 # nonzero: we came from user mode
    csrrw tp, sscratch, tp       # from the kernel: undo (tp = &PerHart again, sscratch = 0)
    # Kernel stack overflow check (slice T): is sp inside the guard half of a kernel-stack slot? Arithmetic and two loads of the window's bounds
    # (KSTACK_WINDOW_LO and _HI, set once at boot: the window is sized and placed at boot, OD293); the bounds are zero until then, so no sp is in
    # the window (a kernel sp is negative, and below lo as a signed difference; any other is not below hi). A signed difference sp - lo or sp - hi is
    # exact: both are kernel addresses less than 2^63 apart. In a 32 KiB slot the lower 16 KiB are the unmapped guard (bit 14 of the address is
    # clear; the window starts on a GiB). t0 is parked in sscratch (0 in the kernel) while it is used.
    csrw sscratch, t0
    lla  t0, KSTACK_WINDOW_LO
    ld   t0, 0(t0)
    sub  t0, sp, t0
    bltz t0, 5f                  # below the window: a normal kernel trap
    lla  t0, KSTACK_WINDOW_HI
    ld   t0, 0(t0)
    sub  t0, sp, t0
    bgez t0, 5f                  # at or above its end: a normal kernel trap
    slli t0, sp, 49
    srli t0, t0, 63              # bit 14 of sp (0: guard half, 1: stack half)
    bnez t0, 5f
    # a kernel stack has overflowed: the stack cannot take a trap frame. Report on the emergency stack.
    csrw sscratch, zero          # (a trap from here on must still look like a kernel trap)
    csrr a0, sepc
    csrr a1, stval
    mv   a2, sp
    ld   sp, 16(tp)              # PerHart.emergency_top
    call stack_overflow
5:  csrr t0, sscratch
    csrw sscratch, zero
    addi sp, sp, -288
    sd   x1, 8(sp)
    sd   x3, 24(sp)
    sd   x5, 40(sp)
    sd   x6, 48(sp)
    sd   x7, 56(sp)
    sd   x8, 64(sp)
    sd   x9, 72(sp)
    sd   x10, 80(sp)
    sd   x11, 88(sp)
    sd   x12, 96(sp)
    sd   x13, 104(sp)
    sd   x14, 112(sp)
    sd   x15, 120(sp)
    sd   x16, 128(sp)
    sd   x17, 136(sp)
    sd   x18, 144(sp)
    sd   x19, 152(sp)
    sd   x20, 160(sp)
    sd   x21, 168(sp)
    sd   x22, 176(sp)
    sd   x23, 184(sp)
    sd   x24, 192(sp)
    sd   x25, 200(sp)
    sd   x26, 208(sp)
    sd   x27, 216(sp)
    sd   x28, 224(sp)
    sd   x29, 232(sp)
    sd   x30, 240(sp)
    sd   x31, 248(sp)
    sd   x4, 32(sp)              # (kept for the frame's sake; never restored on a return to the kernel)
    addi t0, sp, 288
    sd   t0, 16(sp)              # the interrupted sp
    j    3f
2:  # from user mode: tp = &PerHart; switch to this hart's kernel stack
    sd   sp, 8(tp)               # PerHart.scratch_sp = the user's sp
    ld   sp, 0(tp)               # PerHart.kstack_top
    addi sp, sp, -288
    sd   x1, 8(sp)
    sd   x3, 24(sp)
    sd   x5, 40(sp)
    sd   x6, 48(sp)
    sd   x7, 56(sp)
    sd   x8, 64(sp)
    sd   x9, 72(sp)
    sd   x10, 80(sp)
    sd   x11, 88(sp)
    sd   x12, 96(sp)
    sd   x13, 104(sp)
    sd   x14, 112(sp)
    sd   x15, 120(sp)
    sd   x16, 128(sp)
    sd   x17, 136(sp)
    sd   x18, 144(sp)
    sd   x19, 152(sp)
    sd   x20, 160(sp)
    sd   x21, 168(sp)
    sd   x22, 176(sp)
    sd   x23, 184(sp)
    sd   x24, 192(sp)
    sd   x25, 200(sp)
    sd   x26, 208(sp)
    sd   x27, 216(sp)
    sd   x28, 224(sp)
    sd   x29, 232(sp)
    sd   x30, 240(sp)
    sd   x31, 248(sp)
    csrr t0, sscratch
    sd   t0, 32(sp)              # the user's tp
    ld   t0, 8(tp)
    sd   t0, 16(sp)              # the user's sp
    csrw sscratch, zero          # in the kernel now: a trap here is a kernel trap
3:
    # (T284, test kernels: when this trap began, kept in its own frame's unused x0 slot, so that nested traps keep their own)
    .if {record}
    csrr t0, time
    sd   t0, 0(sp)
    .endif
    csrr t0, sepc
    sd   t0, 256(sp)
    csrr t0, scause
    sd   t0, 264(sp)
    csrr t0, stval
    sd   t0, 272(sp)
    csrr t0, sstatus
    sd   t0, 280(sp)
    mv   a0, sp
    call trap_handler
    .globl trap_epilogue
trap_epilogue:                   # a frame at sp (also entered by `enter_user_frame`): restore it and return
    ld   t0, 256(sp)
    csrw sepc, t0
    # (T284, test kernels: the return a late timer interrupt is judged against; t0 and t1 are restored from the frame below)
    .if {record}
    sd   t0, {resume_pc}(tp)
    csrr t1, time
    sd   t1, {resume_at}(tp)
    ld   t1, 264(sp)
    sd   t1, {resume_cause}(tp)
    ld   t1, 136(sp)
    sd   t1, {resume_a7}(tp)
    ld   t1, 0(sp)
    sd   t1, {resume_in}(tp)
    .endif
    ld   t0, 280(sp)
    csrw sstatus, t0
    andi t1, t0, 256             # SPP: was the trap taken from the kernel?
    bnez t1, 4f
    # returning to user mode: the next trap needs this hart's kernel stack top and its PerHart
    addi t1, sp, 288
    sd   t1, 0(tp)               # (tp is this hart's PerHart: kernel code never changes it)
    csrw sscratch, tp
    ld   x4, 32(sp)              # the user's tp
    ld   x1, 8(sp)
    ld   x3, 24(sp)
    ld   x5, 40(sp)
    ld   x6, 48(sp)
    ld   x7, 56(sp)
    ld   x8, 64(sp)
    ld   x9, 72(sp)
    ld   x10, 80(sp)
    ld   x11, 88(sp)
    ld   x12, 96(sp)
    ld   x13, 104(sp)
    ld   x14, 112(sp)
    ld   x15, 120(sp)
    ld   x16, 128(sp)
    ld   x17, 136(sp)
    ld   x18, 144(sp)
    ld   x19, 152(sp)
    ld   x20, 160(sp)
    ld   x21, 168(sp)
    ld   x22, 176(sp)
    ld   x23, 184(sp)
    ld   x24, 192(sp)
    ld   x25, 200(sp)
    ld   x26, 208(sp)
    ld   x27, 216(sp)
    ld   x28, 224(sp)
    ld   x29, 232(sp)
    ld   x30, 240(sp)
    ld   x31, 248(sp)
    ld   sp, 16(sp)
    sret
4:  # returning to the kernel: tp stays as it is (a thread may have moved to another hart)
    ld   x1, 8(sp)
    ld   x3, 24(sp)
    ld   x5, 40(sp)
    ld   x6, 48(sp)
    ld   x7, 56(sp)
    ld   x8, 64(sp)
    ld   x9, 72(sp)
    ld   x10, 80(sp)
    ld   x11, 88(sp)
    ld   x12, 96(sp)
    ld   x13, 104(sp)
    ld   x14, 112(sp)
    ld   x15, 120(sp)
    ld   x16, 128(sp)
    ld   x17, 136(sp)
    ld   x18, 144(sp)
    ld   x19, 152(sp)
    ld   x20, 160(sp)
    ld   x21, 168(sp)
    ld   x22, 176(sp)
    ld   x23, 184(sp)
    ld   x24, 192(sp)
    ld   x25, 200(sp)
    ld   x26, 208(sp)
    ld   x27, 216(sp)
    ld   x28, 224(sp)
    ld   x29, 232(sp)
    ld   x30, 240(sp)
    ld   x31, 248(sp)
    ld   sp, 16(sp)
    sret
"#,
    record = const cfg!(feature = "test-knobs") as usize,
    resume_pc = const core::mem::offset_of!(crate::percpu::PerHart, resume_pc),
    resume_at = const core::mem::offset_of!(crate::percpu::PerHart, resume_at),
    resume_cause = const core::mem::offset_of!(crate::percpu::PerHart, resume_cause),
    resume_a7 = const core::mem::offset_of!(crate::percpu::PerHart, resume_a7),
    resume_in = const core::mem::offset_of!(crate::percpu::PerHart, resume_in),
);

extern "C" {
    fn trap_entry();
}

/// Point `stvec` at the trap entry (direct mode).
pub fn init() {
    let entry = trap_entry as *const () as usize;
    // SAFETY: writing stvec only changes where traps go; `trap_entry` is 4-byte
    // aligned code in the kernel text, valid at its upper-half address.
    unsafe { core::arch::asm!("csrw stvec, {}", "csrw sscratch, zero", in(reg) entry) };
    // AB7: user mode reads the `time` counter (bit 1): the system library computes `clock_get` from it, with no trap.
    // SAFETY: `scounteren` only selects which counters user mode may read; no memory is touched.
    unsafe {
        core::arch::asm!("csrs scounteren, {}", in(reg) 2usize);
    }
    // KT5: test builds let user mode read the retired-instruction counter (`rdinstret`, bit 2 of `scounteren`) so the suite can count the
    // instructions of a syscall path. The release build leaves it closed: a program has no use for it and it is a timing channel.
    #[cfg(any(not(feature = "release"), feature = "release-suite"))]
    // SAFETY: `scounteren` only selects which counters user mode may read; no memory is touched.
    unsafe {
        core::arch::asm!("csrs scounteren, {}", in(reg) 4usize);
    }
}

// A self-test can declare that the next fault is expected to be refused; the
// handler then records it and steps over the faulting instruction instead of
// dying. (The refusal itself is what is being tested.) The declaration names the
// thread that made it (its tid plus one; 0: none), so a fault of any other thread,
// on this hart or another, stays fatal while one thread waits for its own (T303).
static EXPECT: AtomicU64 = AtomicU64::new(0);

/// The kernel-stack window's first address and its end (OD293: sized and placed at boot, `kstack::init`), which `trap_entry` reads to tell a stack
/// pointer in a slot's guard from any other kernel one. Zero until the window is placed: nothing is in it then.
#[no_mangle]
static KSTACK_WINDOW_LO: AtomicU64 = AtomicU64::new(0);
#[no_mangle]
static KSTACK_WINDOW_HI: AtomicU64 = AtomicU64::new(0);

/// Tell the trap entry where the kernel-stack window is: `[lo, hi)`. Once, at boot on the first hart, before any stack of the window is in use and
/// before another hart runs.
pub fn set_stack_window(lo: u64, hi: u64) {
    KSTACK_WINDOW_HI.store(hi, Ordering::Relaxed);
    KSTACK_WINDOW_LO.store(lo, Ordering::Relaxed);
}

/// Per hart: the last kernel fault answered with a flush of a stale page (T241), to tell a second fault at the same place from a stale entry.
static STALE_RETRY: crate::percpu::Table<AtomicU64> =
    crate::percpu::Table::new(AtomicU64::new(0), || AtomicU64::new(0));

/// Size the per-hart table (OD279).
pub fn size_for(harts: usize) {
    STALE_RETRY.init(harts);
}
static LOG_ACCESS: AtomicU64 = AtomicU64::new(0);
static LOG_ADDR: AtomicU64 = AtomicU64::new(0);
static LOG_ERROR: AtomicU64 = AtomicU64::new(u64::MAX);

/// A refused fault, as the handler saw it.
#[derive(Debug, PartialEq, Eq)]
pub struct Refused {
    pub access: Access,
    pub addr: u64,
    pub error: FaultError,
}

fn error_code(e: FaultError) -> u64 {
    match e {
        FaultError::NoRegion => 0,
        FaultError::Denied => 1,
        FaultError::VmoGone => 2,
        FaultError::NoMemory => 3,
        FaultError::Quota => 6,
        FaultError::MapFailed(_) => 4,
        // (the kernel's own table has no pagers)
        FaultError::NeedPager(_) => 5,
        FaultError::Uncommitted => 7,
        FaultError::StackQuota => 9,
        FaultError::StackNoMemory => 10,
        // (the kernel's own VMOs are never snapshotted or supplied)
        FaultError::Fenced => 8,
        FaultError::PastEnd => 11,
    }
}

/// Run `access` (which should touch memory the fault handler will refuse) and
/// report the refusal, or `None` if no fault was refused.
pub fn expect_refused(access: impl FnOnce()) -> Option<Refused> {
    LOG_ERROR.store(u64::MAX, Ordering::SeqCst);
    EXPECT.store(crate::thread::current().wrapping_add(1), Ordering::SeqCst);
    access();
    EXPECT.store(0, Ordering::SeqCst);
    let error = match LOG_ERROR.load(Ordering::SeqCst) {
        0 => FaultError::NoRegion,
        1 => FaultError::Denied,
        2 => FaultError::VmoGone,
        3 => FaultError::NoMemory,
        6 => FaultError::Quota,
        7 => FaultError::Uncommitted,
        9 => FaultError::StackQuota,
        10 => FaultError::StackNoMemory,
        8 => FaultError::Fenced,
        11 => FaultError::PastEnd,
        4 => FaultError::MapFailed(kcore::pagetable::MapError::AlreadyMapped),
        _ => return None,
    };
    Some(Refused {
        access: match LOG_ACCESS.load(Ordering::SeqCst) {
            1 => Access::Write,
            2 => Access::Exec,
            _ => Access::Read,
        },
        addr: LOG_ADDR.load(Ordering::SeqCst),
        error,
    })
}

/// Is the faulting thread (the one running on this hart) the one that declared the fault expected? If so the declaration is used up.
fn expected_here() -> bool {
    let me = crate::percpu::this()
        .running
        .load(Ordering::Relaxed)
        .wrapping_add(1);
    EXPECT
        .compare_exchange(me, 0, Ordering::SeqCst, Ordering::SeqCst)
        .is_ok()
}

/// Flush the whole TLB (after unmapping).
pub fn flush_tlb() {
    // SAFETY: `sfence.vma` with no operands orders and flushes all address
    // translations; it has no other effect.
    unsafe { core::arch::asm!("sfence.vma zero, zero") };
}

/// The path of a trap, from its frame: read before anything takes a lock. **A page fault taken from supervisor mode keeps the path of the code it interrupted**
/// (MLK4, census G3): the kernel's own handler for it (a self-test's lazy kernel region, an expected fault) is that code's work, not a user fault's, so its takes
/// (`KASPACE`, a frame, the heap) land on the path of the kernel thread (`other_kernel_thread`, `boot`) and no entry of a fault path is counted; the trap's path is
/// chosen by cause, so this is where the mode is looked at.
fn trap_path(frame: &TrapFrame) -> u16 {
    let cause = frame.scause;
    if kernel_fault(frame) {
        return crate::census::path_now();
    }
    if cause >> 63 != 0 {
        return match cause & !(1 << 63) {
            5 => crate::census::path::TIMER,
            9 => crate::census::path::DEVICE,
            _ => crate::census::path::OTHER_EXCEPTION,
        };
    }
    match cause {
        8 => {
            let n = frame.arg(17) as usize;
            if n < abi::syscall::LIMIT {
                n as u16
            } else {
                crate::census::path::OTHER_EXCEPTION
            }
        }
        12 | 13 | 15 => crate::census::path::FAULT_QUIET,
        2 => crate::census::path::FP_TRAP,
        _ => crate::census::path::OTHER_EXCEPTION,
    }
}

/// Is the trap a page fault taken from supervisor mode (`sstatus.SPP` set)?
fn kernel_fault(frame: &TrapFrame) -> bool {
    matches!(frame.scause, 12 | 13 | 15) && frame.sstatus & (1 << 8) != 0
}

/// Tag the hart with the trap's path and return the tag it replaced. A page fault from supervisor mode keeps the interrupted code's tag and counts no entry
/// ([`trap_path`]).
fn enter_trap_path(frame: &TrapFrame) -> u16 {
    if kernel_fault(frame) {
        return crate::census::path_now();
    }
    crate::census::enter(trap_path(frame))
}

#[no_mangle]
extern "C" fn trap_handler(frame: &mut TrapFrame) {
    // (a trap runs with interrupts off from entry to return, except where a thread sleeps inside it: the latency
    // trace closes the span at every context switch, so only the stretches really spent with interrupts off count)
    // (a fault taken where interrupts were off already (SPIE clear) begins none: the span under way goes on)
    let span = crate::latency::off_begin(frame.sstatus & (1 << 5) != 0);
    // (LA1: the trap's id in the lock census, set first, before anything takes a lock: a system call's is its number, read from the frame; the tag of the
    // code the trap interrupted is put back before the return, so an interrupt over kernel code counts as the interrupt and leaves that path's tag as it was)
    let interrupted = enter_trap_path(frame);
    let refilling = crate::percpu::this().refilling.swap(0, Ordering::Relaxed);
    trap_handler_inner(frame);
    crate::percpu::this()
        .refilling
        .store(refilling, Ordering::Relaxed);
    crate::census::set_path(interrupted);
    crate::latency::off_end(span, core::panic::Location::caller());
}

/// `debug_stat` 451 as the trap takes it (T284, OD501), ahead of every other way: the stamp and the return, with no section, no
/// tail and no heap service, so that only the thread's own time and these few instructions lie between two stamps. False: not that
/// call, or not from the watching process, or the return has something to look at: the full way, which stamps nothing.
#[cfg(all(
    feature = "test-knobs",
    not(all(feature = "release", not(feature = "release-suite")))
))]
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: sepc + 4 steps past an ecall
pub fn stamp_call(frame: &mut TrapFrame) -> bool {
    if frame.arg(17) as usize != abi::syscall::DEBUG_STAT || frame.arg(11) != 451 {
        return false;
    }
    let pid = crate::percpu::this().cur_pid.load(Ordering::Relaxed);
    if pid == 0
        || pid != crate::pause::STAMPER.load(Ordering::Relaxed)
        || !crate::fp::light_save(frame)
        || !crate::user::user_return_is_quiet_uncounted()
        || !crate::user::call_from_library(frame.pc())
    {
        return false;
    }
    if frame.arg(12) == 0 {
        crate::pause::ran_unbroken();
    } else {
        crate::pause::unstamp();
    }
    let hart = crate::percpu::this().index.load(Ordering::Relaxed) as u64;
    frame.sepc += 4;
    frame.set_return(0, Some(hart.wrapping_add(1)), None);
    true
}

#[cfg(not(all(
    feature = "test-knobs",
    not(all(feature = "release", not(feature = "release-suite")))
)))]
pub fn stamp_call(_: &mut TrapFrame) -> bool {
    false
}

/// `thread_yield` (L12c), `futex_wake` (L14) and `futex_wait` (L19) from user mode with no lock over the kernel's state (`clock_get` makes no kernel entry:
/// the system library computes it, and the kernel answers its old number BAD_SYSCALL, OD158 (3)). False: not one of those, or the return is not
/// quiet (a kill or stop to look for) or dirty FP or vector registers could not be saved without the lock (`fp::light_save`): the full path.
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: sepc + 4 steps past an ecall
fn lock_free_syscall(frame: &mut TrapFrame) -> bool {
    use abi::syscall as nr;
    let n = frame.arg(17) as usize;
    // (IPF3: a `futex_wait` or `futex_wake` is taken here whatever its flags: a SHARED one reads the word's mapping under the running process's `AS`
    // lock and, for a wait, the VMO's family under its own)
    let hot = crate::user::is_hot(n);
    if (n != nr::THREAD_YIELD && n != nr::FUTEX_WAKE && n != nr::FUTEX_WAIT && !hot)
        || !crate::fp::light_save(frame)
        || !crate::user::user_return_is_quiet_uncounted()
        || !crate::user::call_from_library(frame.pc())
    {
        return false;
    }
    frame.sepc += 4; // past the ecall
    if hot {
        // (OSP4 part 3: the hot ipc calls with no OBJ0; false: nothing was done, and the call starts again on the full path)
        if !crate::user::hot_syscall(frame) {
            frame.sepc -= 4;
            return false;
        }
    } else if n == nr::FUTEX_WAIT {
        // L19, T213: the whole call with no big lock, from the translation of the word to the wake; false: nothing was done (or the wait ended
        // for a reason the full path reports), and the call starts again there
        if !crate::user::futex_wait_quiet(frame) {
            frame.sepc -= 4;
            return false;
        }
    } else if n == nr::FUTEX_WAKE {
        // L14: the bucket lock and the scheduler's own locks, no big lock (IPF3: a SHARED wake takes the process's `AS` lock first; false: nothing was
        // done, and the call starts again on the full path)
        if !crate::user::futex_wake_quiet(frame) {
            frame.sepc -= 4;
            return false;
        }
        if crate::thread::need_resched_pending() {
            // (OSP7: the switch and the return with no lock)
            crate::user::return_tail_after(frame, crate::thread::switch_if_designated);
        }
    } else {
        frame.set_return(0, None, None);
        if crate::thread::yield_fast() {
            // (OSP7: the switch and the return with no lock)
            crate::user::return_tail_after(frame, crate::thread::switch_if_designated);
        }
    }
    true
}

fn trap_handler_inner(frame: &mut TrapFrame) {
    let from_user = frame.sstatus & (1 << 8) == 0;
    if from_user {
        crate::user::user_mode_left();
        // The kernel runs with the FP unit off (INVARIANTS FP3) on every path, including the light
        // IPI one that saves nothing: the frame keeps the user's FS for the return.
        // SAFETY: clears sstatus.FS and sstatus.VS (bits 14:13 and 10:9) only, turning the FP and vector units off for the kernel; the user's values stay in the frame.
        unsafe { core::arch::asm!("csrc sstatus, {}", in(reg) (3usize << 13) | (3usize << 9)) };
    }
    // No trap takes a lock over all harts (OSP7, OLF2, ODL1; INVARIANTS K6), from user mode or from kernel mode
    // does either: there is no object lock. Interrupts are off (the trap cleared SIE).
    //
    let cause = frame.scause;
    let ready = crate::thread::scheduler_ready();
    if !from_user
        && ready
        && (cause == (1 << 63) | 5 || cause == (1 << 63) | 9)
        && crate::percpu::this().syscall_window.load(Ordering::SeqCst)
    {
        window_trap(frame, cause);
        return;
    }
    // An inter-hart interrupt (an external one carrying only message 1, `external_trap`) takes the lock only when it has scheduling to do; a secondary
    // hart's timer before the scheduler exists touches nothing shared.
    let light = cause == (1 << 63) | 5 && !ready;
    // L12c, L14, L19: `thread_yield`, `futex_wake` and `futex_wait` from user mode need no big lock (a yield takes it only to switch), when the return is quiet
    // (no kill or stop recorded) and the user's FP state is not dirty.
    // (T284, OD501: an exception from user mode, a page fault, is the kernel's time: no thread's stamp may span it)
    if cfg!(feature = "test-knobs") && from_user && ready && cause != 8 && cause >> 63 == 0 {
        crate::pause::unstamp();
    }
    if from_user && cause == 8 && ready && stamp_call(frame) {
        // (a test kernel's stamp, with nothing else between it and the return)
    } else if from_user && cause == 8 && ready && lock_free_syscall(frame) {
        // handled
    } else if from_user
        && ready
        && matches!(cause, 12 | 13 | 15)
        && crate::fp::light_save(frame)
        && crate::user::user_return_is_quiet()
        && crate::user::page_fault_quiet(frame)
    {
        // L17 part c: a page fault resolved under the process's AS lock and the memory locks, with no big lock; anything else takes the full path
    } else if cause == (1 << 63) | 5 && ready {
        // The scheduler's tick (SCHED-SMP-SPEC task 12). Its work is done under the scheduler's own lock. A tick that
        // interrupted **kernel code** (an idle hart, a kernel thread) switches threads only if the hart has to. A tick that
        // interrupted **user mode** takes the full return only when something needs it (L12b, below): that return is where a
        // killed process dies (`activate_current`), so a kill moves the process's attention word, which the tick looks at (KSC2).
        // (A thread whose state is in this hart's FP or vector registers returns with no lock: `fp::return_to_user`, T166.)
        crate::percpu::this()
            .timer_ticks
            .fetch_add(1, core::sync::atomic::Ordering::SeqCst);
        // (T284: how late this hart took its timer, measured before any lock is waited for)
        crate::pause::timer_taken(&interrupted_at(frame));
        // L12b: a tick that interrupted user mode does more only when something needs it: the user's FP registers are dirty
        // (saving them touches the FP tables), the hart must switch threads, a kill or stop was recorded since this hart last
        // returned to user mode, or the heap is low. Otherwise the thread resumes with no lock at all.
        if from_user && crate::fp::light_save(frame) {
            let switch = crate::thread::timer_interrupt();
            if !switch
                && crate::user::user_return_is_quiet()
                && !crate::heap::needs_service()
                && !crate::thread::need_resched_pending()
            {
                // nothing to do under the lock
            } else {
                // (OSP7: the switch and the return with no lock: the thread's space from its own record, the marks looked at only when its
                // process's attention word moved)
                crate::user::return_tail_after(frame, crate::thread::switch_if_designated);
            }
        } else if from_user {
            // (dirty state this hart has no claim for: the save's slow way takes the FP bookkeeping's lock for itself, `fp::entry_save`)
            crate::fp::entry_save(frame);
            let _ = crate::thread::timer_interrupt();
            crate::user::return_tail_after(frame, crate::thread::switch_if_designated);
        } else if crate::thread::timer_interrupt() && !crate::thread::idle_interrupted() {
            // (over the idle thread the switch is its loop's, with no lock: `thread::idle_interrupted`; over any other kernel code the switch takes
            // no lock either: the interrupted code holds none, or interrupts would be off, `thread::reschedule`)
            crate::thread::switch_if_designated();
            crate::heap::service();
        }
    } else if cause == (1 << 63) | 9 {
        external_trap(frame, from_user);
    } else if light {
        trap_body(frame);
    } else if from_user && cause == 8 && ready {
        // L20: a syscall takes each lock where it touches the state the lock covers (there is no big kernel
        // lock, ODL1). OSP7 (OD316): the FP save at entry and the tail take none either in the steady state (`fp::entry_save`,
        // `user::return_tail`)
        crate::fp::entry_save(frame);
        // (KSC2: a `futex_wait` that began on the quiet path may have slept and woken on another hart, whose `cur_as` and `attention_seen` belong to another
        // thread: its tail takes the full path, which is where the call that did not finish quietly ends anyway. So does a hot call that slept and fell back,
        // `user::quiet_call_moved`: the hart's published process may be gone)
        let entry_epoch = if frame.arg(17) as usize == abi::syscall::FUTEX_WAIT
            || crate::user::quiet_call_moved()
        {
            None
        } else {
            crate::user::syscall_entry_epoch()
        };
        trap_body(frame);
        // (OMM4: a memory section of the call that ended under an `AS` lock may have queued the memory worker's item with its wake owed: made here, no lock held;
        // one load when nothing is owed. A quiet return makes no other point where it would be)
        crate::deferred::kick_owed();
        // The tail takes the lock only when there is something to do under it: a switch a wake asked for, the heap below its mark, or a return that is
        // not quiet (a kill, a stop or a suspend recorded, the thread's space not installed on this hart). What the call touched was committed to the
        // waiters at the end of the call (`call::call_end`), so there is nothing to commit here.
        if crate::thread::need_resched_pending()
            || crate::heap::needs_service()
            || !crate::user::return_to_user_is_quiet(entry_epoch)
        {
            crate::user::return_tail(frame);
        }
    } else if from_user && ready && matches!(cause, 12 | 13 | 15) {
        // OMM3 (M30): a page fault from user mode that the quiet path refused runs as the system call does, with **no big kernel lock**: the FP save at
        // entry and the tail take none, and the fault's own path (`user_page_fault`: the resolve, a reclaim pass, a pager's or a fence's
        // wait, the copy sync) holds none across it and takes no window (X7: its points are switch points). Nor does an unresolved fault's exception
        // delivery (`raise_fault`, OLF2).
        // (LA1: the quiet way was tried and refused: the full way's page fault)
        let _ = crate::census::enter(crate::census::path::FAULT_FULL);
        crate::fp::entry_save(frame);
        // (X7: the thread's waits on this path, a pager's or a fence's, take switch points and no window: `user::cow_sync`)
        crate::user::fault_path(true);
        trap_body(frame);
        crate::user::fault_path(false);
        // (OMM4: as the system call's: a wake owed to the memory worker by a section that ended under the fault's `AS` lock)
        crate::deferred::kick_owed();
        // (the tail with no lock: a switch a wake asked for, the heap below its mark, or the return's look at the thread's marks)
        if crate::thread::need_resched_pending()
            || crate::heap::needs_service()
            || !crate::user::return_to_user_is_quiet(None)
        {
            crate::user::return_tail(frame);
        }
    } else if from_user {
        // OLF2: every other trap from user mode (a first FP or vector use, an illegal instruction, a breakpoint, a misaligned or refused access) runs
        // with **no object lock**, as a page fault does: the FP save at entry, the trap's own work, then the tail.
        crate::fp::entry_save(frame);
        trap_body(frame);
        crate::deferred::kick_owed();
        crate::user::return_tail(frame);
    } else {
        // (a trap from kernel mode, ODL1: no lock; the `AS` fault of the kernel's own space takes its own, and anything else is a panic)
        // (and no safe point: a fault is met at any instruction, inside a per-hart cache's or a frame operation's own stretch too (`stale_entry`), where
        // `heap::service` would open the same cache again)
        trap_body(frame);
    }
    // (the trap exit returns to user mode if this frame came from it)
    if from_user {
        crate::fp::return_to_user(frame);
        crate::user::user_mode_entered();
    }
}

/// What a timer interrupt interrupted, for the pause detector's record of a late one.
fn interrupted_at(frame: &TrapFrame) -> crate::pause::Interrupted {
    crate::pause::Interrupted {
        pc: frame.sepc,
        ra: frame.arg(1),
        user: frame.sstatus & (1 << 8) == 0,
    }
}

/// T206: an interrupt taken inside `irq::window()` of a syscall (or of a teardown its thread makes on its way out; never on a page fault's path, KW1), on the user thread's kernel stack above its ecall frame. It never switches, never takes the
/// heap's service and never touches the FP unit (a kernel frame); it records what the interrupt asked for in `need_resched` and returns with interrupts off
/// (SPIE cleared), so the window sees exactly this trap and then makes the switch itself at its own depth.
/// Interrupts taken inside a syscall's window since boot (T206: a guest test reads it with `debug_stat(214)`).
pub static WINDOW_TRAPS: AtomicU64 = AtomicU64::new(0);

#[inline(never)]
fn window_trap(frame: &mut TrapFrame, cause: u64) {
    WINDOW_TRAPS.fetch_add(1, Ordering::Relaxed);
    if cause == (1 << 63) | 5 {
        crate::percpu::this()
            .timer_ticks
            .fetch_add(1, Ordering::SeqCst);
        crate::pause::timer_taken(&interrupted_at(frame));
        if crate::thread::timer_interrupt() {
            crate::percpu::this()
                .need_resched
                .store(true, Ordering::SeqCst);
        }
        // (ODV1: a wake the hart still owes, from a queue made where no wake could be: one load when nothing is owed)
        crate::deferred::kick_owed();
    } else {
        crate::pause::interrupted();
        let (ipi, devices) = claim_file();
        let reasons = if ipi { crate::smp::ipi_interrupt() } else { 0 };
        let mut ask = reasons & crate::percpu::IPI_RESCHED != 0 && crate::thread::reschedule_fast();
        if devices || crate::aia::has_work() {
            // (no object lock: the route table's own lock, then each interrupt object's, OSP7)
            crate::aia::deliver(crate::user::irq_fired);
            // (ODV1: the device worker's wake a queue made under the route table's lock owed)
            crate::deferred::kick_owed();
            ask = true;
        }
        if ask {
            crate::percpu::this()
                .need_resched
                .store(true, Ordering::SeqCst);
        }
    }
    frame.sstatus &= !(1 << 5); // SPIE: return with interrupts off
}

/// An inter-hart interrupt on its own (no device message came with it): the quiet paths of L12b, the lock only when the hart has scheduling to do.
#[inline(never)] // (a frame of its own: folded into `trap_handler_inner` it deepens every kernel path that starts with a trap, KT13)
fn ipi_trap(frame: &mut TrapFrame) {
    let reasons = crate::smp::ipi_interrupt();
    if reasons & crate::percpu::IPI_RESCHED != 0 && crate::thread::scheduler_ready() {
        if frame.sstatus & (1 << 8) == 0 {
            // interrupted user mode (L12b): no big lock when the hart need not switch and no kill or stop was recorded (the
            // kill IPI follows the epoch bump, so it takes the full path, where a killed process dies at the return to user mode)
            // (and, as for the tick, a heap below its mark is a reason for the lock: these are the safe points of HP1, L12 step 1 review finding 8, T150)
            if crate::fp::light_save(frame)
                && !crate::thread::reschedule_fast()
                && crate::user::user_return_is_quiet()
                && !crate::heap::needs_service()
                && !crate::thread::need_resched_pending()
            {
                return;
            }
            // (OSP7: the save, the switch and the return with no lock in the steady state)
            crate::fp::entry_save(frame);
            crate::user::return_tail_after(frame, crate::thread::reschedule_this_hart);
        } else if crate::thread::reschedule_fast() && !crate::thread::idle_interrupted() {
            // interrupted kernel code and the hart must switch (not over the idle thread, whose loop makes the switch with no lock as soon as this
            // returns: `thread::idle_interrupted`): with no lock either, OSP7 (`thread::reschedule`)
            crate::thread::switch_if_designated();
            crate::heap::service();
        }
    }
}

/// Take every message in this hart's IMSIC file: whether the inter-hart identity was among them, and whether others were (kept in the
/// hart's own `claimed` set, looked up under the route table's lock by `aia::deliver`; not in this frame, KT13).
#[inline(always)]
fn claim_file() -> (bool, bool) {
    let mut ipi = false;
    let mut devices = false;
    let claimed = &crate::percpu::this().claimed;
    crate::aia::claim(|id| {
        if id == crate::aia::IPI_ID {
            ipi = true;
        } else {
            claimed.insert(id);
            devices = true;
        }
    });
    (ipi, devices)
}

/// A supervisor external interrupt: take every message in this hart's IMSIC file. The inter-hart interrupt (message 1) is the hot one and needs
/// no lock unless the hart must switch; a device message goes to its interrupt object under that object's own lock (S6a-2, OSP7).
#[inline(never)] // (as `ipi_trap`)
fn external_trap(frame: &mut TrapFrame, from_user: bool) {
    crate::pause::interrupted();
    let (ipi, devices) = claim_file();
    let online =
        crate::percpu::this().hart_state.load(Ordering::Acquire) == crate::percpu::HART_ONLINE;
    if !devices && !crate::aia::has_work() {
        if ipi {
            ipi_trap(frame);
        }
        return;
    }
    if !online {
        // A hart that is going offline, or is offline, still takes its file's messages: the identities it retires after its routes
        // moved, and a message that reached one first (IOMMU4, IOMMU-SPEC 8.5). That is work under the route table's lock, and a thread it wakes is
        // placed on an online hart and poked like any wake; this hart does not schedule or service the heap from it (it is draining or
        // parked, and a switch made here left a runnable thread unserved). The inter-hart part then takes its usual path.
        crate::aia::deliver(crate::user::irq_fired);
        crate::deferred::kick_owed();
        if ipi {
            ipi_trap(frame);
        }
        return;
    }
    // (the inter-hart part first, with no lock: its test jobs probe the lock)
    let reasons = if ipi { crate::smp::ipi_interrupt() } else { 0 };
    // (OSP7: no object lock. The save is the thread's own, the delivery takes the route table's lock and then each interrupt object's, and the
    // switch and the return read per-thread and per-hart state: `fp::entry_save`, `aia::deliver`, `user::return_tail`)
    if from_user {
        crate::fp::entry_save(frame);
    }
    let any = crate::aia::deliver(crate::user::irq_fired);
    // (ODV1: the device worker's wake a queue made under the route table's lock owed: no lock is held here)
    crate::deferred::kick_owed();
    let switch =
        (any || reasons & crate::percpu::IPI_RESCHED != 0) && crate::thread::scheduler_ready();
    if from_user {
        crate::user::return_tail_after(frame, || {
            if switch {
                crate::thread::reschedule_this_hart();
            }
        });
    } else {
        // (not over the idle thread, as the timer's and the IPI's: its pass may hold a VMO with no thread to lend to across its points (NR2), and its loop makes the
        // switch itself as soon as the pass is over, `thread::idle_interrupted`)
        if switch && !crate::thread::idle_interrupted() {
            crate::thread::reschedule_this_hart();
        }
        crate::heap::service();
    }
}

#[allow(clippy::arithmetic_side_effects)] // INVARIANT: the kernel's own fault path: va steps over the pages a fault mapped; sepc plus an instruction length stays in kernel text
fn trap_body(frame: &mut TrapFrame) {
    let cause = frame.scause;
    if cause == (1 << 63) | 5 && !crate::thread::scheduler_ready() {
        // A secondary hart's timer before the scheduler exists: count and re-arm.
        crate::percpu::this()
            .timer_ticks
            .fetch_add(1, core::sync::atomic::Ordering::SeqCst);
        // (a hart parked until the scheduler exists polls for it once a millisecond: nothing else would wake it)
        crate::timer::program(Some(crate::timer::now_ns() + 1_000_000));
        return;
    }
    if frame.sstatus & (1 << 8) == 0 {
        // SPP = 0: the trap came from user mode.
        crate::user::user_trap(frame);
        crate::user::activate_current(frame);
        return;
    }
    let access = match cause {
        12 => Access::Exec,
        13 => Access::Read,
        15 => Access::Write,
        _ => fatal(frame, format_args!("unexpected trap")),
    };
    // A page the kernel's own table maps with the right permission is no fault: this hart cached the entry while it was invalid (a mapping
    // `kstack`'s `Map` made valid on another hart; QEMU never caches invalid entries, hardware without Svvptc may; T241). Flush that page here and retry;
    // a second fault at the same place with a valid entry is not stale (an access or dirty bit, say) and is reported as before. Checked with no lock, before
    // the lock check below (T82): a stale entry met while a memory lock is held (the first touch of a stack page another hart mapped, say) is retried, not fatal.
    if cause != 12 && stale_entry(frame, access) {
        return;
    }
    // (a fault taken while a lock of class VMO or later is held cannot be handled: the handler would take them again. Say what it was.)
    if crate::percpu::this()
        .held
        .with(|h| h.violates(klock::Class::Vmo))
    {
        fatal(
            frame,
            format_args!("kernel page fault with a memory lock held"),
        );
    }
    kernel_page_fault(frame, cause, access);
}

/// The kernel's own page fault, handled in the kernel's address space (`trap_body`'s last step). A frame of its own (KT13).
#[allow(clippy::arithmetic_side_effects)]
// INVARIANT: the kernel's own fault path: va steps over the pages a fault mapped; sepc plus an instruction length stays in kernel text
#[inline(never)]
fn kernel_page_fault(frame: &mut TrapFrame, cause: u64, access: Access) {
    let mut k_g = crate::vmofam::Session::kernel_as();
    let k = k_g.parts_as();
    match k
        .aspace
        .handle_fault_mapped(k.mm, k.vmos, k.jobs, frame.stval, access)
    {
        // (the kernel's own table: every ASID, the pages the fault mapped)
        Ok(m) => {
            let mut va = m.first;
            while va <= m.last {
                // SAFETY: `sfence.vma` with an address drops the cached translations of that page for every ASID; no other effect.
                unsafe { core::arch::asm!("sfence.vma {}, zero", in(reg) va) };
                va += 4096;
            }
        }
        // Only data faults can be stepped over: after an instruction-fetch fault
        // `sepc` is the unmapped target, not an instruction we can skip.
        Err(error) if cause != 12 && expected_here() => {
            LOG_ACCESS.store(
                match access {
                    Access::Read => 0,
                    Access::Write => 1,
                    Access::Exec => 2,
                },
                Ordering::SeqCst,
            );
            LOG_ADDR.store(frame.stval, Ordering::SeqCst);
            LOG_ERROR.store(error_code(error), Ordering::SeqCst);
            frame.sepc += instruction_length(frame.sepc);
        }
        Err(error) => fatal(frame, format_args!("page fault refused: {error:?}")),
    }
}

/// Whether a kernel fault is a stale invalid entry this hart cached (T241), answered with a flush of the page (the caller then retries the access).
/// Takes no lock (T82): the kernel's table is walked with plain reads (`PageTable::translate_unlocked` over [`kmem::RamOnly`]), so it may run with any lock held.
#[inline(never)] // (a frame of its own: folded into `trap_body` it deepens every kernel path that starts with a trap, KT13)
fn stale_entry(frame: &TrapFrame, access: Access) -> bool {
    let hart = crate::percpu::this().index.load(Ordering::Relaxed);
    // Why the walk is safe with no lock (it is safe code over `RamOnly`'s reads): the guarantee is `RamOnly`, which reads nothing outside the usable RAM
    // the direct map covers, where every table frame lives, so no entry the walk follows, however stale, makes it read an unmapped address, fault in the
    // fault handler or recurse. The root is the kernel's, set once at boot, and its top-level entries never change (OD41); a walk racing an edit reads each
    // entry once, an aligned 64-bit read: the entry before the edit or after it. The stack window's tables are kept for good (they are built when a slot is
    // first made, and a trim or a failed map takes leaves out with `PageTable::unmap_keep`, never a table: kernel
    // table frames are never freed, T303), but tables under
    // the kernel's lazy regions are pruned when the self-tests unmap them (`PageTable::unmap`): a walk that meets a table freed and reused under it gives a
    // wrong answer, nothing worse. A wrong "mapped" costs one needless flush and retry (the second fault at the same place is reported as before), a wrong
    // "not mapped" sends the fault on to the locked path, as before T82.
    let allowed = kmem::kernel_table()
        .translate_unlocked(&kmem::RamOnly, frame.stval)
        .is_some_and(|t| match access {
            Access::Read => t.perms.read,
            _ => t.perms.write,
        });
    let key = frame.sepc ^ frame.stval.rotate_left(17) | 1;
    let seen = STALE_RETRY
        .try_get(hart)
        .map(|s| s.swap(key, Ordering::Relaxed));
    if allowed && seen != Some(key) {
        // SAFETY: `sfence.vma` with an address drops this hart's cached translations of that page for every ASID; no other effect.
        unsafe { core::arch::asm!("sfence.vma {}, zero", in(reg) frame.stval) };
        return true;
    }
    if !allowed {
        if let Some(s) = STALE_RETRY.try_get(hart) {
            s.store(0, Ordering::Relaxed);
        }
    }
    false
}

/// 2 for a compressed instruction, 4 otherwise (RISC-V encodes it in the low bits).
fn instruction_length(pc: u64) -> u64 {
    // SAFETY: `pc` is the address of the instruction that just trapped, in
    // kernel text that is mapped and readable.
    let half = unsafe { core::ptr::read_volatile(pc as *const u16) };
    if half & 3 == 3 {
        4
    } else {
        2
    }
}

/// What a fatal trap prints of the registers (HD3): a test build prints `sepc` minus the image's slide (so a log is comparable between boots and
/// `scripts/resolve_trace.py`-style tools can use the link addresses) and `stval`; a release build prints the cause only, nothing that is an address.
struct FatalRegs<'a>(&'a TrapFrame);

impl core::fmt::Display for FatalRegs<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        if cfg!(all(feature = "release", not(feature = "release-suite"))) {
            write!(f, "scause={:#x}", self.0.scause)
        } else {
            write!(
                f,
                "scause={:#x} sepc={:#x} (slide {:#x}) stval={:#x}",
                self.0.scause,
                self.0.sepc.wrapping_sub(super::boot::slide()),
                super::boot::slide(),
                self.0.stval
            )
        }
    }
}

fn fatal(frame: &TrapFrame, what: core::fmt::Arguments) -> ! {
    crate::console::break_lock();
    // (the panic handler's writer: once the lock is broken a `Console` write prints nothing, `BROKEN`; T150, `make os-boot-test-overflow`'s fatal-trap boot)
    let _ = testlog::panic(
        &mut crate::console::PanicConsole::new(),
        &format_args!("{what}: {}", FatalRegs(frame)),
    );
    finisher::exit(false)
}
