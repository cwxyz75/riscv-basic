//! Processor-level operations the rest of the kernel needs, as plain functions: TLB maintenance, address-space
//! installation, idle, and the per-hart pointer (AR1, KERNEL-V1-SPEC 2.6). An address-space token is what the
//! hardware register holds for one root (on RISC-V, the `satp` value); outside `arch` it is an opaque `u64`.

use core::arch::asm;

/// The token for the address space whose top-level table is at physical address `root` (Sv39).
#[inline(always)]
pub fn aspace_token(root: u64) -> u64 {
    (8u64 << 60) | root
}

/// The token currently installed on this hart.
#[inline(always)]
pub fn aspace_current() -> u64 {
    let v: u64;
    // SAFETY: reads a CSR.
    unsafe { asm!("csrr {}, satp", out(reg) v) };
    v
}

/// Install `token` on this hart and drop the old translations.
///
/// # Safety
/// `token` names a live top-level table that maps everything the kernel executes from and touches.
#[inline(always)]
pub unsafe fn aspace_install(token: u64) {
    // SAFETY: the caller guarantees the table; the flush drops the translations of the table being left.
    unsafe { asm!("csrw satp, {}", "sfence.vma zero, zero", in(reg) token) };
}

/// How many bits of ASID this hart implements (1 to 16), probed by writing ones to `satp`'s ASID field and reading it back (L18). Writes the
/// current table back with the field unchanged; call it with interrupts off, on a hart that has a page table installed.
pub fn asid_bits() -> u32 {
    let old: u64;
    let back: u64;
    // SAFETY: the caller has interrupts off (nothing can trap while the probe value is installed) and a table is installed (the callers, `smp.rs`: the boot hart before the secondaries start and each secondary at its start, run with the kernel table in and interrupts off). Reads `satp`, writes the same mode and table with every ASID bit set, reads it back and restores the old value: the table is
    // the one already installed, so nothing the hart executes from or touches changes; the flush drops entries cached under the probe.
    unsafe {
        asm!("csrr {old}, satp", old = out(reg) old);
        let probe = old | (0xffffu64 << 44);
        asm!("csrw satp, {p}", "csrr {b}, satp", "csrw satp, {o}", "sfence.vma zero, zero", p = in(reg) probe, b = out(reg) back, o = in(reg) old);
    }
    ((back >> 44) & 0xffff).count_ones().clamp(1, 16)
}

/// Install the address space `token` **without flushing** (L18, KERNEL-V1-SPEC 5.4): translations are tagged with the ASID, so the ones
/// cached for the space being left stay out of the way, and the ones cached for another ASID are not this space's. What makes that sound
/// is outside this function: ASIDs are unique among live spaces of a generation (`kcore::asid`), a hart flushes everything before it
/// installs a tag of a newer generation (`user::install_token_of`), and every unmap, spawn-stack free and teardown flushes the harts that ran the space
/// before a frame is reused (`smp::flush_space`, by ASID and range; `smp::shootdown` for the kernel half). Also the way a hart goes back to the kernel's own table (ASID 0) when it leaves a
/// user space: the user entries stay cached under their ASID, and nothing runs under that ASID until its owner does.
///
/// # Safety
/// `token` names a live top-level table that maps everything the kernel executes from and touches; for a user space its ASID is the
/// allocator's (never 0) and of the current generation, and the caller has done the flush the hart owes for that generation.
#[inline(always)]
pub unsafe fn aspace_install_noflush(token: u64) {
    // SAFETY: the caller guarantees the table and the ASID rules above.
    unsafe { asm!("csrw satp, {}", in(reg) token) };
}

/// The ASID in this hart's `satp` right now (what a flush of one of the running space's pages must name).
#[inline(always)]
pub fn aspace_current_asid() -> u16 {
    ((aspace_current() >> 44) & 0xffff) as u16
}

/// Make this hart's instruction fetches see the stores it (and the kernel, through the direct map) has made to memory: `fence.i` (PL7).
#[inline(always)]
pub fn icache_flush_local() {
    // SAFETY: `fence.i` synchronises the instruction stream with this hart's earlier stores; no other effect.
    unsafe { asm!("fence.i") };
}

/// Flush the whole TLB of this hart.
#[inline(always)]
pub fn tlb_flush_all() {
    // SAFETY: `sfence.vma` with no operands flushes all translations; no other effect.
    unsafe { asm!("sfence.vma zero, zero") };
}

/// Flush every translation of address space `asid` on this hart (T312: the ranged form's whole-ASID case).
#[inline(always)]
pub fn tlb_flush_asid(asid: u16) {
    // SAFETY: `sfence.vma` with no address and an ASID drops the cached translations of that address space; no other effect.
    unsafe { asm!("sfence.vma zero, {}", in(reg) u64::from(asid)) };
}

/// Flush the translations of the page at `va` in address space `asid` on this hart.
#[inline(always)]
pub fn tlb_flush_page(va: u64, asid: u16) {
    // SAFETY: `sfence.vma` with an address and an ASID drops cached translations of that page; no other effect.
    unsafe { asm!("sfence.vma {}, {}", in(reg) va, in(reg) u64::from(asid)) };
}

/// Execute an illegal instruction in kernel mode (the `fatal-trap-demo` kernel, T150): the trap handler's fatal path reports it and ends the
/// run, so this never returns.
#[cfg(feature = "fatal-trap-demo")]
pub fn illegal_instruction() {
    // SAFETY: `unimp` is an illegal instruction: it traps to the kernel's own handler, whose fatal path reports it and ends the run; nothing after it
    // executes and no memory is touched.
    unsafe { asm!("unimp", options(nomem, nostack)) };
    unreachable!("the fatal trap returned")
}

/// Wait for an interrupt (returns when one is pending, even with interrupts masked).
#[inline(always)]
pub fn cpu_idle() {
    // SAFETY: `wfi` only waits.
    unsafe { asm!("wfi") };
}

/// One read of the `seed` CSR (Zkr): bits 31:30 say what the low 16 bits are (00 the entropy source is still testing itself, 01 it is gathering,
/// 10 they are 16 fresh entropy bits, 11 it has failed). Only on a hart whose ISA string has Zkr, and only if M-mode lets S-mode read it
/// (`mseccfg.SSEED`); otherwise the read is an illegal instruction.
pub fn seed_csr_read() -> usize {
    let v: usize;
    // SAFETY: `csrrw rd, seed, x0` reads the entropy source and writes nothing (rs1 = x0 makes the write an unused zero); the caller checked
    // that the hart has Zkr.
    unsafe { asm!("csrrw {}, 0x015, zero", out(reg) v) };
    v
}

/// This hart's retired-instruction counter (`rdinstret`; the suite reads it from user mode in test builds, and the collector's units bracket their work with it, KSC6).
pub fn instret() -> u64 {
    let v: u64;
    // SAFETY: `rdinstret` reads a counter CSR and writes nothing; firmware lets S-mode read it (the counter is enabled for user mode in test builds, which needs the S-mode read).
    unsafe { asm!("rdinstret {}", out(reg) v, options(nomem, nostack)) };
    v
}

/// Enable the cache-block instructions for user mode on this hart (PL3): `senvcfg.CBZE` (`cbo.zero`), `CBCFE` (`cbo.clean` and `cbo.flush`) and `CBIE`
/// = 01 (`cbo.inval` executes as a flush). Returns whether every bit stuck: M-mode has to allow them first (`menvcfg`), and a hart without the
/// extensions keeps them zero.
pub fn enable_cache_block_ops() -> bool {
    const SENVCFG_CBIE_FLUSH: usize = 1 << 4;
    const SENVCFG_CBCFE: usize = 1 << 6;
    const SENVCFG_CBZE: usize = 1 << 7;
    // (the negative control `fault-skip-cbze`: `cbo.zero` is left disabled, so the user build's `cbo.zero` must trap and mode 98 of the vector test fail)
    #[cfg(feature = "fault-skip-cbze")]
    const WANT: usize = SENVCFG_CBIE_FLUSH | SENVCFG_CBCFE;
    #[cfg(not(feature = "fault-skip-cbze"))]
    const WANT: usize = SENVCFG_CBIE_FLUSH | SENVCFG_CBCFE | SENVCFG_CBZE;
    let v: usize;
    // SAFETY: sets bits of `senvcfg` (0x10a), the supervisor's environment configuration for user mode, and reads it back; nothing else changes.
    unsafe {
        asm!(
            "csrc 0x10a, {clear}",
            "csrs 0x10a, {want}",
            "csrr {v}, 0x10a",
            clear = in(reg) WANT | (3 << 4),
            want = in(reg) WANT,
            v = out(reg) v,
        )
    };
    v & (WANT | (3 << 4)) == WANT
}

/// This hart's vector register length in bytes (`vlenb`; the CSR is readable only with `sstatus.VS` on).
pub fn vlenb_read() -> usize {
    let v: usize;
    // SAFETY: switches the vector unit on for one CSR read and off again; it changes no other state and runs with interrupts as the caller has them
    // (boot, before any user thread), so no user state can be in the unit.
    unsafe {
        asm!(
            "csrs sstatus, {on}",
            "csrr {v}, 0xc22",
            "csrc sstatus, {on2}",
            v = out(reg) v,
            on = in(reg) 1usize << 9,
            on2 = in(reg) 3usize << 9,
        )
    };
    v
}

/// The per-hart pointer register's value.
#[inline(always)]
/// The stack pointer (for the panic handler's trace, T233).
pub fn stack_pointer() -> usize {
    let p: usize;
    // SAFETY: reads `sp`; no memory is touched.
    unsafe { asm!("mv {}, sp", out(reg) p, options(nomem, nostack, preserves_flags)) };
    p
}

/// Write `v` to each of the `n` words at `p`, every one of them (eight a turn, in one loop of the machine's own: the kernel stacks' poison, `kstack`,
/// which a debug build's word-at-a-time loop made a few instructions a word).
///
/// # Safety
/// The `n` words from `p` are writable, `p` is aligned to eight bytes, and nothing else uses them meanwhile.
#[inline(never)]
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: the caller's words, so p + 8n does not wrap
pub unsafe fn fill_words(p: *mut u64, n: usize, v: u64) {
    let start = p as usize;
    let end8 = start + (n & !7) * 8;
    let end = start + n * 8;
    // SAFETY: the caller's contract: `[start, end)` is the caller's writable, aligned words; the loop writes exactly those, nothing else.
    unsafe {
        asm!(
            "1: bgeu {p}, {e8}, 2f",
            "sd {v}, 0({p})", "sd {v}, 8({p})", "sd {v}, 16({p})", "sd {v}, 24({p})",
            "sd {v}, 32({p})", "sd {v}, 40({p})", "sd {v}, 48({p})", "sd {v}, 56({p})",
            "addi {p}, {p}, 64",
            "j 1b",
            "2: bgeu {p}, {e}, 3f",
            "sd {v}, 0({p})",
            "addi {p}, {p}, 8",
            "j 2b",
            "3:",
            p = inout(reg) start => _,
            e8 = in(reg) end8,
            e = in(reg) end,
            v = in(reg) v,
            options(nostack),
        );
    }
}

/// The index of the first of the `n` words at `p` that is not `v`, or `n` when every one is (each word read: the check of a kernel stack's poison,
/// `kstack`; eight a turn, as [`fill_words`]).
///
/// # Safety
/// The `n` words from `p` are readable and `p` is aligned to eight bytes.
#[inline(never)]
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: the caller's words, so p + 8n does not wrap, and the scan stops inside them
pub unsafe fn first_word_not(p: *const u64, n: usize, v: u64) -> usize {
    let start = p as usize;
    let end8 = start + (n & !7) * 8;
    let end = start + n * 8;
    let at: usize;
    // SAFETY: the caller's contract: `[start, end)` is readable and aligned; the loop reads only those words. A mismatch inside a block of eight
    // goes to the one-word loop from the block's start, which stops at it.
    unsafe {
        asm!(
            "1: bgeu {p}, {e8}, 2f",
            "ld {t}, 0({p})", "bne {t}, {v}, 2f",
            "ld {t}, 8({p})", "bne {t}, {v}, 2f",
            "ld {t}, 16({p})", "bne {t}, {v}, 2f",
            "ld {t}, 24({p})", "bne {t}, {v}, 2f",
            "ld {t}, 32({p})", "bne {t}, {v}, 2f",
            "ld {t}, 40({p})", "bne {t}, {v}, 2f",
            "ld {t}, 48({p})", "bne {t}, {v}, 2f",
            "ld {t}, 56({p})", "bne {t}, {v}, 2f",
            "addi {p}, {p}, 64",
            "j 1b",
            "2: bgeu {p}, {e}, 3f",
            "ld {t}, 0({p})",
            "bne {t}, {v}, 3f",
            "addi {p}, {p}, 8",
            "j 2b",
            "3:",
            p = inout(reg) start => at,
            e8 = in(reg) end8,
            e = in(reg) end,
            v = in(reg) v,
            t = out(reg) _,
            options(nostack, readonly),
        );
    }
    (at - start) / 8
}

pub fn thread_pointer() -> usize {
    let p: usize;
    // SAFETY: reads `tp`; no memory is touched.
    unsafe { asm!("mv {}, tp", out(reg) p, options(nomem, nostack, preserves_flags)) };
    p
}

/// The word at `tp + offset`, by one load and no call: for a check made so often that reading `tp`, adding and loading through calls shows.
///
/// # Safety
/// `tp + offset` must be an aligned word that may be read.
#[inline(always)]
pub unsafe fn word_at_thread_pointer(offset: usize) -> usize {
    let n: usize;
    // SAFETY: the caller's: an aligned readable word, loaded once (a relaxed atomic load).
    unsafe {
        asm!(
            "add {n}, tp, {offset}",
            "ld {n}, 0({n})",
            offset = in(reg) offset,
            n = out(reg) n,
            options(nostack, readonly, preserves_flags),
        );
    }
    n
}

/// Set the per-hart pointer register.
///
/// # Safety
/// Kernel code reserves `tp` for the per-hart record; `p` must be that record's address.
#[inline(always)]
pub unsafe fn set_thread_pointer(p: usize) {
    // SAFETY: sets `tp`, which kernel code reserves for this purpose (LLVM never allocates it).
    unsafe { asm!("mv tp, {}", in(reg) p, options(nomem, nostack, preserves_flags)) };
}

/// The token for the address space `asid` whose top-level table is at physical address `root`.
#[inline(always)]
pub fn aspace_token_asid(root: u64, asid: u16) -> u64 {
    (8u64 << 60) | (u64::from(asid) << 44) | root
}

/// Turn the FP and vector units off on this hart, so any use traps (a thread starts with them off).
///
/// # Safety
/// Boot code only, before any user thread has run on this hart: the state of a unit left on is discarded behind the FP protocol (`fp.rs`).
#[inline(always)]
pub unsafe fn lazy_units_off() {
    // SAFETY: clears sstatus.FS and sstatus.VS only.
    unsafe { asm!("csrc sstatus, {}", in(reg) (3usize << 13) | (3usize << 9)) };
}

/// True when the FP and vector units are both off on this hart.
#[inline(always)]
pub fn lazy_units_are_off() -> bool {
    let v: usize;
    // SAFETY: reads a CSR.
    unsafe { asm!("csrr {}, sstatus", out(reg) v) };
    v >> 13 & 3 == 0 && v >> 9 & 3 == 0
}
