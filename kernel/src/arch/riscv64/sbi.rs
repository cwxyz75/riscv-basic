//! Firmware (SBI) calls and the secondary harts' entry assembly (AR1).

use core::arch::{asm, global_asm};

pub const EID_HSM: usize = 0x48_534D;
pub const FID_HART_START: usize = 0;
pub const FID_HART_GET_STATUS: usize = 2;
pub const FID_HART_SUSPEND: usize = 3;
/// SBI error: the call is not supported.
pub const SBI_ERR_NOT_SUPPORTED: isize = -2;
pub const EID_RFENCE: usize = 0x5246_4E43;
pub const FID_REMOTE_FENCE_I: usize = 0;
pub const FID_REMOTE_SFENCE_VMA: usize = 1;
pub const FID_REMOTE_SFENCE_VMA_ASID: usize = 2;
pub const EID_IPI: usize = 0x73_5049;
/// The base extension (function 3 probes for another extension) and the legacy console putchar call.
pub const EID_BASE: usize = 0x10;
pub const FID_PROBE_EXTENSION: usize = 3;
pub const EID_LEGACY_PUTCHAR: usize = 1;
/// The debug console extension (DBCN), function write_byte.
pub const EID_DBCN: usize = 0x4442_434E;
pub const FID_DBCN_WRITE_BYTE: usize = 2;
/// The system reset extension (SRST), function system_reset (a0: 0 shutdown, 1 cold reboot; a1: 0 no reason, 1 system failure).
pub const EID_SRST: usize = 0x5352_5354;
pub const FID_SRST_RESET: usize = 0;
/// The system suspend extension (SUSP; PM3).
pub const EID_SUSP: usize = 0x5355_5350;

/// Does the firmware have the system suspend extension? Asked of the base extension's `probe_extension`.
pub fn system_suspend_present() -> bool {
    let probe = sbi(EID_BASE, FID_PROBE_EXTENSION, EID_SUSP, 0, 0);
    probe.error == 0 && probe.value != 0
}

/// `hart_get_status` result for a hart that exists and is waiting to be started.
pub const HSM_STOPPED: usize = 1;

pub struct SbiRet {
    pub error: isize,
    pub value: usize,
}

pub fn sbi(eid: usize, fid: usize, a0: usize, a1: usize, a2: usize) -> SbiRet {
    sbi5(eid, fid, [a0, a1, a2, 0, 0])
}

/// Calls made to the IPI extension: the kernel interrupts harts through the IMSIC (PL6), so this stays 0 (`debug_stat` 106).
static IPI_CALLS: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

pub fn ipi_calls() -> usize {
    IPI_CALLS.load(core::sync::atomic::Ordering::Relaxed)
}

pub fn sbi5(eid: usize, fid: usize, a: [usize; 5]) -> SbiRet {
    if eid == EID_IPI {
        IPI_CALLS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    }
    let (error, value): (isize, usize);
    // SAFETY: `ecall` from S-mode into OpenSBI with the standard calling convention (a7 =
    // extension, a6 = function, a0-a4 arguments, results in a0/a1). Callers pass fixed extension and function ids and arguments the kernel derived
    // itself (hart ids, addresses it owns), so firmware sees only requests the kernel means to make. The function itself takes any ids (`hart_start` names a start address): the argument is that every caller passes its own fixed ones (`smp.rs`, the probe, the console and reset paths: KT14).
    unsafe {
        asm!(
            "ecall",
            in("a7") eid,
            in("a6") fid,
            inlateout("a0") a[0] => error,
            inlateout("a1") a[1] => value,
            in("a2") a[2],
            in("a3") a[3],
            in("a4") a[4],
        );
    }
    SbiRet { error, value }
}

/// The harts in the order of their firmware ids (`rfence_order`'s table: hart indices, the lowest id first), which is the order `remote_rfence` walks them in, so that the
/// harts of one group of 64 ids come together. Made once after the harts are started (`set_rfence_order`); until then every hart index in turn (correct, with a call for each
/// run of equal groups).
static RFENCE_ORDER: core::sync::atomic::AtomicPtr<u32> =
    core::sync::atomic::AtomicPtr::new(core::ptr::null_mut());
static RFENCE_LEN: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

/// Record the order of the `started` harts by firmware id (the boot, after the harts are started: indices below `started` are the harts that exist). One allocation, never
/// freed; `remote_rfence` then makes one call for each group of 64 ids whatever order the tree listed them in, in time proportional to the harts, not to their squares.
pub fn set_rfence_order(started: usize) {
    use core::sync::atomic::Ordering;
    let mut order: alloc::vec::Vec<u32> = (0..started as u32).collect();
    order.sort_by_key(|&i| {
        crate::percpu::hart(i as usize)
            .hart_id
            .load(Ordering::Relaxed)
    });
    let order: &'static mut [u32] = alloc::boxed::Box::leak(order.into_boxed_slice());
    RFENCE_LEN.store(order.len(), Ordering::Relaxed);
    RFENCE_ORDER.store(order.as_mut_ptr(), Ordering::Release);
}

/// One SBI RFENCE call (`fid`) for the harts in `set` (every one already known to be online and not the caller), as the groups the firmware wants: one call per group of 64
/// hart ids sharing a base, not per hart. No array: the walk is over the order the boot made (`set_rfence_order`), the first hart of a group opening it and the last
/// closing it with the call. This runs on the deepest kernel path, the reap on a fresh thread (T173). Synchronous in M-mode, so it reaches a hart that spins with interrupts
/// off. `start` and `size` are bytes (both 0: everything); `asid` is for function 2.
fn remote_rfence(fid: usize, in_set: &dyn Fn(usize) -> bool, start: u64, size: u64, asid: u16) {
    use core::sync::atomic::Ordering;
    let id_of = |i: usize| crate::percpu::hart(i).hart_id.load(Ordering::Relaxed);
    let call = |mask: usize, base: usize| {
        let r = sbi5(
            EID_RFENCE,
            fid,
            [mask, base, start as usize, size as usize, usize::from(asid)],
        );
        assert!(r.error == 0, "SBI remote fence {fid} failed ({})", r.error);
    };
    let order = RFENCE_ORDER.load(Ordering::Acquire);
    let n = if order.is_null() {
        crate::smp::started()
    } else {
        RFENCE_LEN.load(Ordering::Relaxed)
    };
    // (the group being built: its base and the harts in it as a mask; no hart yet: `open` is false)
    let (mut open, mut base, mut mask) = (false, 0usize, 0usize);
    for k in 0..n {
        let i = if order.is_null() {
            k
        } else {
            // SAFETY: `k` is below the `n` entries of the leaked order `set_rfence_order` made and stored (release, acquire above); it is never freed or moved.
            unsafe { *order.add(k) as usize }
        };
        if !in_set(i) {
            continue;
        }
        let id = id_of(i);
        if open && id & !63usize != base {
            call(mask, base);
            mask = 0;
        }
        open = true;
        base = id & !63usize;
        mask |= 1usize << (id & 63);
    }
    if open {
        call(mask, base);
    }
}

/// Have the harts for which `in_set` holds (a hart index; no allocation, it runs under locks) drop cached translations (T312, SCHED-SMP-SPEC 3.10): those of address space `asid` (`None`: of every ASID), for the byte range
/// `(start, length)` (`None`: all of it). `remote_sfence_vma_asid` for an ASID, `remote_sfence_vma` for none. Every hart of the set has been fenced when it returns.
pub fn tlb_shootdown(in_set: &dyn Fn(usize) -> bool, asid: Option<u16>, range: Option<(u64, u64)>) {
    let (start, size) = range.unwrap_or((0, 0));
    match asid {
        Some(a) => remote_rfence(FID_REMOTE_SFENCE_VMA_ASID, in_set, start, size, a),
        None => remote_rfence(FID_REMOTE_SFENCE_VMA, in_set, start, size, 0),
    }
}

/// Have the harts for which `in_set` holds make their instruction fetches agree with memory (`remote_fence_i`).
pub fn icache_shootdown(in_set: &dyn Fn(usize) -> bool) {
    remote_rfence(FID_REMOTE_FENCE_I, in_set, 0, 0, 0)
}

/// Whether the firmware has the debug console extension: 0 not asked yet, 1 yes, 2 no (then the legacy console putchar call is used).
static DBCN: core::sync::atomic::AtomicU8 = core::sync::atomic::AtomicU8::new(0);

/// Write one byte to the firmware's console: SBI DBCN `write_byte` when the firmware has the extension (probed once), else the legacy
/// `console_putchar` call (SBI 0.1, which every firmware still answers). This is the console when the device tree names no UART the kernel
/// can drive. `false` if the firmware refused the byte; the console counts refusals.
pub fn debug_console_write_byte(byte: u8) -> bool {
    use core::sync::atomic::Ordering;
    let mut state = DBCN.load(Ordering::Relaxed);
    if state == 0 {
        // base extension, function 3: probe_extension(DBCN); a non-zero value means present
        let probe = sbi(EID_BASE, FID_PROBE_EXTENSION, EID_DBCN, 0, 0);
        state = if probe.error == 0 && probe.value != 0 {
            1
        } else {
            2
        };
        DBCN.store(state, Ordering::Relaxed);
    }
    if state == 1 {
        sbi(EID_DBCN, FID_DBCN_WRITE_BYTE, usize::from(byte), 0, 0).error == 0
    } else {
        // legacy call 1: console_putchar(a0); it answers in a0 (0 for success)
        sbi(EID_LEGACY_PUTCHAR, 0, usize::from(byte), 0, 0).error == 0
    }
}

/// Ask the firmware to end the run: a shutdown, or a cold reboot (SBI SRST). `failure` is the reason code the firmware may report.
/// Returns only if the firmware refuses (a machine without the extension).
pub fn system_reset(reboot: bool, failure: bool) {
    let _ = sbi(
        EID_SRST,
        FID_SRST_RESET,
        usize::from(reboot),
        usize::from(failure),
        0,
    );
}

global_asm!(
    r#"
    .section .text
    .globl secondary_entry
    .balign 4
secondary_entry:                 # a0 = hart id, a1 = dense hart index; paging off, interrupts off
    mv   s0, a0
    mv   s1, a1
    # The kernel's own table has no identity mapping, so first use the early boot table (still
    # intact in .bss: identity for RAM, plus the upper-half image), then jump to the upper half.
    lla   t1, KERNEL_DELTA        # where the image is linked minus where it is, worked out by the boot hart's `_start`
    ld   s2, 0(t1)               # (read with paging off: no mapping is needed to see it, wherever the image is)
    lla   t2, EARLY_ROOT
    srli t3, t2, 12
    li   t4, 8
    slli t4, t4, 60              # satp.MODE = 8 (Sv39)
    or   t3, t3, t4
    csrw satp, t3
    sfence.vma zero, zero
    lla   t0, 3f
    add  t0, t0, s2
    jr   t0
3:
    lla   t0, SECONDARY_STACK_TOPS   # the pointer to the array the boot made on the heap (the direct map, which the early table maps too)
    ld    t0, 0(t0)
    slli t1, s1, 3
    add  t0, t0, t1
    ld   sp, 0(t0)
    mv   a0, s0
    mv   a1, s1
    call secondary_main
4:
    wfi
    j    4b
"#
);

extern "C" {
    /// The entry point a secondary hart starts at (a0 = hart id, a1 = dense index; paging off).
    pub fn secondary_entry();
}
