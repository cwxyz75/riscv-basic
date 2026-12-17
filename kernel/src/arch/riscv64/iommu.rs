//! The platform IOMMU (IOMMU5; IOMMU-SPEC 2, 6.4, 7, 8.6, 11): required at boot, brought up with an **empty** device directory so
//! that every device id is denied for memory and messages alike (IO1), with no pass-through state ever written (IO2), and its faults
//! drained, counted and reported. The register sequences are `iommucore::driver`'s (host-tested against the simulated IOMMU in every
//! hand-over state); this file owns the register page, the frames, the lock, the clock and the console.
//!
//! * **Discovery** (`discover`, from `kmem::init` once the tree is parsed): `kcore::iommutree` finds the one `riscv,iommu` node, its
//!   sources and the PCI host behind it. A refusal is kept and raised by `init`, the first moment a panic can name it (2.5).
//! * **Bring-up** (`init`, after the interrupt controller and before any device window exists): the directory root, the command
//!   queue and the fault queue from boot-time frames that are never freed; `driver::bring_up` (hand-over, capabilities, `fctl`,
//!   `icvec`, the queues, `ddtp` once); then every cached context and translation is invalidated and fenced; then the boot line, and
//!   only then the device windows (`kmem::build_windows`, which asserts it).
//! * **Interrupts** (8.6): the fault-queue and command-queue sources are kernel-owned wired sources (`aia::KernelSource`), edge-
//!   triggered as the tree says. The fault handler runs with interrupts off (`aia::deliver`) and drains at most 64 records, each in two holds (ODV4,
//!   P19): `IOMMU` for the record and its domain, then the domain's `IODOM` for its ring; it prints at most 16 lines a second **after** releasing them (7.1, 7.2). The command queue is polled
//!   (6.4); its interrupt only acknowledges.
//! * **Locks** (ODV4): `IOMMU` (after `IODOM`, before `FRAME`; `FRAME` is the audit's alone since MLK1) is the unit's (`kcore::iodomain::IoUnit`: the directory,
//!   the command queue, the soft-context ids, the slots, the index from device to domain), the fault queue and the rate limit, taken only to submit, to write the
//!   directory, to allocate, for a fault record and by an administrative read. `IODOM` (one per domain slot, `klock::iodir`) is a domain's records. A fence is
//!   waited for with **no lock**: `PUSHED` (`IoShared`), stored as the unit's lock is let go after a submit, then `cqh` (`fence_seen`).
//! * **Device domains** (IOMMU6; IOMMU-SPEC 4, 6, 7.4): the calls are `ksys::iodomain`'s, run over this machine (`Kenv`): the caller's
//!   handles with no lock of its own, each domain under its `IODOM` and the unit under `IOMMU` (ODV4), the frames through the hart's frame guard (no lock), the waits with no lock held. A destruction begun
//!   by a handle close or a teardown (`closed`) is completed by `drain` with no lock held, at the tail of the
//!   call or fault that began it and at the end of a teardown.

use alloc::vec::Vec;
use core::fmt::Write as _;
use core::ptr::{read_volatile, write_volatile};
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use iommucore::cmdq::{CmdQueue, Command};
use iommucore::ddt::{Ddt, Format, Levels};
use iommucore::driver::{self, FaultLine, FenceTimeoutLine, Plan, RateLimit};
use iommucore::faultq::{FaultQueue, FaultRecord};
use iommucore::iopt::{Iopt, PtMode};
use iommucore::regs::{self, Caps, Required};
use iommucore::{PhysMem64, Regs};
use kcore::iodomain::{Fence, Io, IoShared, IoUnit, Ticket, UnitAt};
use kcore::iommutree::{Absent, Cause, Iommu};

/// The bound of every wait on the IOMMU (`IOMMU_FENCE_BOUND`, IOMMU-SPEC 6.4): 100 ms of the `time` counter.
const FENCE_BOUND_NS: u64 = 100_000_000;

/// What the tree said: the IOMMU, or why there is none usable (raised by `init`). Written once by `discover` at boot.
static mut TREE: Option<Result<Iommu, Refusal>> = None;

/// Why the boot stops (IOMMU-SPEC 2.5): the tree's refusals; the device's are `driver::Refusal`.
#[derive(Debug, Clone, Copy)]
enum Refusal {
    Absent(Absent),
    TooHigh,
    NotMappable,
}

impl core::fmt::Display for Refusal {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Refusal::Absent(a) => core::fmt::Display::fmt(a, f),
            Refusal::TooHigh => f.write_str("IOMMU: address map too high (the device tree names a physical address at or above IO_BASE)"),
            Refusal::NotMappable => f.write_str("no IOMMU: its register page overlaps RAM or lies beyond the direct map"),
        }
    }
}

fn tree() -> Option<&'static Iommu> {
    // SAFETY: written once by `discover` at boot, before any other hart or thread runs; read-only afterwards.
    unsafe { (*core::ptr::addr_of!(TREE)).as_ref() }.and_then(|r| r.as_ref().ok())
}

/// Read the IOMMU out of the parsed tree (`kmem::init`, before `aia::discover`, which is handed the IOMMU's sources). `ram` is every
/// range that is RAM or reserved.
pub fn discover(nodes: &[kcore::fdt::Node], ram: &[(u64, u64)]) {
    let r = match kcore::iommutree::discover(nodes) {
        Err(a) => Err(Refusal::Absent(a)),
        Ok(_)
            if kcore::iommutree::highest_address(nodes)
                .is_none_or(|top| top > kcore::iodomain::IO_BASE) =>
        {
            Err(Refusal::TooHigh)
        }
        Ok(i) => {
            let end = i.base.saturating_add(i.size);
            if end > abi::layout::DIRECT_MAP_PHYS_LIMIT
                || ram
                    .iter()
                    .any(|&(a, s)| i.base < a.saturating_add(s) && a < end)
            {
                Err(Refusal::NotMappable)
            } else {
                Ok(i)
            }
        }
    };
    // SAFETY: boot code, one hart, before anything reads it.
    unsafe { *core::ptr::addr_of_mut!(TREE) = Some(r) };
}

/// The IOMMU's sources the kernel owns (IOMMU-SPEC 8.6): the fault queue's and the command queue's. The performance-monitor and
/// page-request sources stay masked (no route is ever made for them).
pub fn kernel_sources() -> Vec<crate::aia::KernelSource> {
    let Some(t) = tree() else {
        return Vec::new();
    };
    let mut v = Vec::new();
    for (cause, handler) in [
        (Cause::FaultQueue, fault_interrupt as fn(u32) -> bool),
        (Cause::CommandQueue, command_interrupt as fn(u32) -> bool),
    ] {
        if let Some(s) = t.source(cause) {
            v.push(crate::aia::KernelSource {
                source: s.number,
                edge: s.trigger == 1 || s.trigger == 2,
                handler,
            });
        }
    }
    v
}

/// The register page, which the kernel maps and cuts from every device window (none without an IOMMU).
pub fn page() -> Option<u64> {
    tree().map(|t| t.base)
}

/// The register page through the direct map.
struct Mmio(u64);

impl Mmio {
    fn new() -> Option<Mmio> {
        tree().map(|t| Mmio(crate::kmem::direct_base() + t.base))
    }
}

impl Regs for Mmio {
    fn read32(&mut self, offset: usize) -> u32 {
        // SAFETY: the register page is direct-mapped device memory (`kmem::init` maps `page()`); `offset` is one of the IOMMU's
        // registers (`iommucore::regs`), inside the page and aligned to its width.
        unsafe { read_volatile((self.0 + offset as u64) as *const u32) }
    }
    fn write32(&mut self, offset: usize, value: u32) {
        // SAFETY: as `read32`.
        unsafe { write_volatile((self.0 + offset as u64) as *mut u32, value) }
    }
    fn read64(&mut self, offset: usize) -> u64 {
        // SAFETY: as `read32`, a 64-bit register.
        unsafe { read_volatile((self.0 + offset as u64) as *const u64) }
    }
    fn write64(&mut self, offset: usize, value: u64) {
        // SAFETY: as `read64`.
        unsafe { write_volatile((self.0 + offset as u64) as *mut u64, value) }
    }
}

/// Physical memory through the direct map, one aligned doubleword at a time (the IOMMU reads the directory and the tables while
/// the kernel writes them: single-copy-atomic accesses).
struct Direct;

impl Direct {
    fn word(pa: u64) -> &'static AtomicU64 {
        // SAFETY: every address the IOMMU structures name is a frame the kernel allocated for them (the directory, the queues, the
        // tables): RAM in the direct map, 8-byte aligned (the formats are doublewords); the frame outlives every access (it is freed
        // only after the fence that ends the IOMMU's use of it).
        unsafe { AtomicU64::from_ptr((crate::kmem::direct_base() + pa) as *mut u64) }
    }
}

impl PhysMem64 for Direct {
    fn read(&self, pa: u64) -> u64 {
        Direct::word(pa).load(Ordering::Acquire)
    }
    fn write(&self, pa: u64, value: u64) {
        Direct::word(pa).store(value, Ordering::Release);
    }
    fn fetch_or(&self, pa: u64, bits: u64) -> u64 {
        Direct::word(pa).fetch_or(bits, Ordering::AcqRel)
    }
    fn fetch_and(&self, pa: u64, bits: u64) -> u64 {
        Direct::word(pa).fetch_and(bits, Ordering::AcqRel)
    }
}

/// What `IOMMU` protects.
struct State {
    /// The unit: the directory, the command queue (every command is queued through it), the soft-context ids, the slots and the device index (ODV4).
    unit: IoUnit,
    fq: FaultQueue,
    rate: RateLimit,
    /// The fault records the rate limit admitted and nobody has printed yet: printed one at a time with the lock released
    /// (`fault_interrupt`), kept here rather than on the interrupt stack.
    lines: [Option<FaultRecord>; driver::LINES_PER_SECOND as usize],
}

static STATE: klock::Spin<Option<State>, crate::lockcheck::Machine> =
    klock::Spin::new(klock::Class::Iommu, 0, None);

/// The domains' cells (`IODOM`, one lock per slot).
type KDir = klock::iodir::Dir<crate::lockcheck::Machine>;

/// What the unit and the domains share with no lock (ODV4: `PUSHED`, the counters, the dying slots) and the domains' cells: made once at boot by `init`,
/// before a second hart or a call exists, and only read after.
static mut CELLS: Option<(&'static IoShared, &'static KDir)> = None;

fn cells() -> Option<(&'static IoShared, &'static KDir)> {
    // SAFETY: `CELLS` is written once by `init` on the boot hart before any other hart or call runs, and only read after; what it names is leaked (never freed)
    // and is atomics or behind locks.
    unsafe { *core::ptr::addr_of!(CELLS) }
}

/// The waiter's order (ODV4): the load of `PUSHED` before the read of `cqh` (`fence r, i`: a memory read before a device read).
fn fence_r_i() {
    // SAFETY: a fence instruction; it orders the hart's own accesses and touches no memory.
    unsafe { core::arch::asm!("fence r, i") };
}

/// A look at fence `t` with no lock (ODV4, IOMMU-SPEC 6.4): `PUSHED`, then `cqh`, then (not done) `cqcsr`.
fn look(t: Ticket) -> Fence {
    let (Some((sh, _)), Some(mut h), Some(mut c)) = (cells(), Mmio::new(), Mmio::new()) else {
        return Fence::Failed;
    };
    sh.fence_look(
        t,
        || {
            fence_r_i();
            h.read32(regs::CQH)
        },
        || c.read32(regs::CQCSR),
    )
}

/// The directory is written and every device is denied (step 5 done): the device windows may be built.
static ON: AtomicBool = AtomicBool::new(false);
/// The counters of IOMMU-SPEC 7.3 this slice has (`debug_stat` 150 to 157, SYSCALLS.md).
static FAULTS: AtomicU64 = AtomicU64::new(0);
static DROPPED: AtomicU64 = AtomicU64::new(0);
static OVERFLOWS: AtomicU64 = AtomicU64::new(0);
static LAST_DID: AtomicU64 = AtomicU64::new(0);
static LAST_IOVA: AtomicU64 = AtomicU64::new(0);
static LAST_CAUSE: AtomicU64 = AtomicU64::new(0);
static FENCE_TIMEOUTS: AtomicU64 = AtomicU64::new(0);

/// Is the IOMMU on, every device denied (IOMMU-SPEC 2.4 step 5)?
pub fn is_on() -> bool {
    ON.load(Ordering::Acquire)
}

/// A zeroed frame for an IOMMU structure, by physical address: boot-time ones are never freed.
fn zeroed_frame() -> Option<u64> {
    // (`frame_alloc` zeroes the frame it hands out)
    Some(crate::kmem::frame_alloc()? * 4096)
}

/// The IOMMU's bring-up (IOMMU-SPEC 2.4). Panics with the fixed lines of 2.5 when there is no usable IOMMU. Boot only, on the boot
/// hart, after `aia::init` (the sources are routed) and before any device window exists.
#[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under
pub fn init() {
    // SAFETY: as `tree`.
    let found = unsafe { (*core::ptr::addr_of!(TREE)).as_ref() };
    let t = match found {
        Some(Ok(t)) => t,
        Some(Err(r)) => panic!("{r}"),
        None => panic!("no IOMMU: the device tree could not be read"),
    };
    if t.device_ids > 1 << kcore_device_id_bits() {
        panic!("no IOMMU: the tree names device ids the directory cannot cover");
    }
    // step 4's registration (IOMMU-SPEC 2.4, 8.6): `aia::init` installed both kernel sources, or fault reporting would be dead
    for cause in [Cause::FaultQueue, Cause::CommandQueue] {
        let s = t.source(cause).map(|s| s.number);
        // (the route table is read with interrupts off, as `aia::init` reaches it at the same point of boot)
        if s.and_then(crate::aia::route_of).is_none() {
            panic!("no IOMMU: its {cause:?} interrupt (source {s:?}) could not be registered with the interrupt controller");
        }
    }
    let (Some(root), Some(cqf), Some(fqf)) = (zeroed_frame(), zeroed_frame(), zeroed_frame())
    else {
        panic!("no IOMMU: no frames for its directory and queues");
    };
    // the quarantine table (Q-IOMMU-MODEL 6): one empty second-stage table, 16 KiB aligned, that every device a destroyed domain
    // leaves behind translates through; never freed
    let Some(qpa) = crate::kmem::frame_ops()
        .mm()
        .db
        .alloc_contiguous(kcore::iodomain::ROOT_FRAMES as usize)
        .map(|p| p * 4096)
    else {
        panic!("no IOMMU: no frames for its quarantine table");
    };
    // SAFETY: an order-2 block the database just gave us (nobody else's), direct-mapped RAM, ROOT_FRAMES pages.
    unsafe {
        core::ptr::write_bytes(
            (crate::kmem::direct_base() + qpa) as *mut u8,
            0,
            (kcore::iodomain::ROOT_FRAMES * 4096) as usize,
        )
    };
    let mem = Direct;
    let ddt = Ddt::new(&mem, root, Levels::Three, Format::Extended)
        .unwrap_or_else(|_| panic!("no IOMMU: the directory root cannot be encoded"));
    let cq = CmdQueue::new(cqf, driver::CQ_ENTRIES)
        .unwrap_or_else(|_| panic!("no IOMMU: the command queue cannot be encoded"));
    let fq = FaultQueue::new(fqf, driver::FQ_RECORDS)
        .unwrap_or_else(|_| panic!("no IOMMU: the fault queue cannot be encoded"));
    let quarantine = Iopt::new(&mem, qpa, PtMode::Sv39x4)
        .unwrap_or_else(|_| panic!("no IOMMU: the quarantine table cannot be encoded"));
    let top = crate::kmem::usable_ranges()
        .iter()
        .map(|&(first, count)| (first + count as u64) * 4096)
        .max()
        .unwrap_or(0);
    let cycles = crate::timer::cycles_from_ns(FENCE_BOUND_NS);
    let mut r = Mmio::new().unwrap_or_else(|| panic!("no IOMMU"));
    let plan = Plan {
        ddt: &ddt,
        cq: &cq,
        fq: &fq,
        required: Required::covering(top),
        // the wired line of each cause is its position in the tree's `interrupts` (`kcore::iommutree::Cause`)
        icvec: regs::icvec(
            Cause::CommandQueue as u8,
            Cause::FaultQueue as u8,
            Cause::PerfMonitor as u8,
            Cause::PageRequest as u8,
        ),
    };
    let up = match driver::bring_up(&mut r, &plan, &mut crate::timer::now, cycles) {
        Ok(up) => up,
        Err(e) => panic!("{e}"),
    };
    #[cfg(feature = "fault-iommu-bare")]
    driver::write_bare(&mut r); // the negative control: pass-through, the state IO2 forbids
                                // (the mapping index's priorities are seeded from the clock and the entropy pool: its depth stays logarithmic whatever a driver keeps)
    let mut pool = [0u8; 8];
    let _ = crate::entropy::fill(&mut pool); // (not yet seeded: the clock alone)
    let seed = crate::timer::now() ^ u64::from_le_bytes(pool);
    let entries = cq.entries();
    let (Some(unit), Some(dir)) = (
        IoUnit::new(ddt, cq, &quarantine, seed, kcore::iodomain::MAX_SLOTS),
        KDir::new(),
    ) else {
        panic!("no IOMMU: no memory for the domain store");
    };
    let sh: &'static IoShared = alloc::boxed::Box::leak(alloc::boxed::Box::new(IoShared::new(
        entries,
        kcore::iodomain::MAX_SLOTS,
    )));
    let dir: &'static KDir = alloc::boxed::Box::leak(alloc::boxed::Box::new(dir));
    // SAFETY: the boot hart, before any other hart or call exists (`cells`); written once.
    unsafe { *core::ptr::addr_of_mut!(CELLS) = Some((sh, dir)) };
    *STATE.lock() = Some(State {
        unit,
        fq,
        rate: RateLimit::new(),
        lines: [None; driver::LINES_PER_SECOND as usize],
    });
    // whatever a previous owner left cached is dropped before anything relies on the empty directory
    if fence(&driver::invalidate_everything(), None).is_err() {
        panic!("IOMMU: refused cqcsr (the boot invalidation did not complete)");
    }
    let read_back = regs::decode_ddtp(r.read64(regs::DDTP)).mode;
    let caps: Caps = up.caps;
    let (major, minor) = caps.version();
    let mut line = alloc::format!(
        "kernel: iommu version={major}.{minor} mode={} caps={:#x}",
        driver::mode_name(read_back),
        caps.0
    );
    if up.handover != regs::DdtpMode::Off {
        let _ = write!(line, " handover={}", driver::mode_name(up.handover));
    }
    let _ = writeln!(crate::console::Console, "{line}");
    ON.store(true, Ordering::Release);
}

/// The widest device id the directory covers (3 levels, extended contexts: 24 bits).
fn kcore_device_id_bits() -> u32 {
    iommucore::ddt::device_id_bits(Levels::Three, Format::Extended)
}

/// Queue the kernel's own `cmds` (and a fence) through the unit and wait for them with no lock (ODV4: `look`), bounded by
/// `IOMMU_FENCE_BOUND` (IOMMU-SPEC 6.4); a full queue is queued again within the same bound. A fence that does not complete is counted
/// and reported (`device` names the device it was for); the caller leaks what it guarded.
fn fence(cmds: &[Command], device: Option<u32>) -> Result<(), ()> {
    let queue = || {
        let sh = cells()?.0;
        let mut g = STATE.lock();
        match (g.as_mut(), Mmio::new()) {
            (Some(s), Some(mut r)) => {
                let t = s.unit.queue(&Direct, &mut r, cmds, sh);
                // (`PUSHED` before the lock goes: ODV4)
                s.unit.publish(sh);
                Some(t)
            }
            _ => None,
        }
    };
    let Some(mut ticket) = queue() else {
        return Err(());
    };
    let t0 = crate::timer::now();
    let bound = crate::timer::cycles_from_ns(FENCE_BOUND_NS);
    // (a full queue is tried again only after `PUSHED` or `cqh` moved since the last try: ODV4)
    let mut tried = None;
    loop {
        // (the clock is read before the look, so the last look is taken after the bound passed: a thread held off between a look
        // and the clock does not time out a fence that completed meanwhile)
        let expired = crate::timer::now().wrapping_sub(t0) > bound;
        // (ODV4: the look takes no lock)
        let state = look(ticket);
        match state {
            Fence::Done => return Ok(()),
            Fence::Unqueued if !expired => {
                let stamp = cq_stamp();
                if tried != Some(stamp) {
                    tried = Some(stamp);
                    if let Some(t) = queue() {
                        ticket = t;
                    }
                }
            }
            Fence::Waiting if !expired => core::hint::spin_loop(),
            _ => {
                timed_out(device);
                return Err(());
            }
        }
    }
}

/// A fence that did not complete within the bound, or a queue that failed (6.4): counted, and one line.
fn timed_out(device: Option<u32>) {
    FENCE_TIMEOUTS.fetch_add(1, Ordering::Relaxed);
    let _ = writeln!(crate::console::Console, "{}", FenceTimeoutLine(device));
}

/// One record of the fault queue: the object of its domain to signal, if any, and whether records are left. `None` before the IOMMU is up. Two holds (ODV4,
/// P19): `IOMMU` for the record from the queue, its device's domain from the unit's index, the counters and the rate limit; then, `IOMMU` let go, `IODOM` of
/// that domain to store the record in its ring, if the slot is still the domain's and it is attached (a destruction, or a slot reused by a new domain, may come
/// between: the record is then dropped and counted, `debug_stat` 151, as one for a device with no live domain is not stored, IOMMU-SPEC 7.4).
fn fault_one() -> Option<(Option<(kcore::object::ObjId, u64)>, bool)> {
    let second = crate::timer::cycles_from_ns(1_000_000_000);
    let now = crate::timer::now();
    let (got, more) = {
        let mut g = STATE.lock();
        let (Some(s), Some(mut r)) = (g.as_mut(), Mmio::new()) else {
            return None;
        };
        let State {
            unit,
            fq,
            rate,
            lines,
        } = s;
        let mut got = None;
        let d = driver::drain_faults(&mut r, &Direct, fq, 1, |rec| {
            FAULTS.fetch_add(1, Ordering::Relaxed);
            let (domain, _) = unit.fault_lookup(&rec, now, second);
            got = Some((rec, domain));
            LAST_DID.store(u64::from(rec.device_id), Ordering::Relaxed);
            LAST_IOVA.store(rec.iotval, Ordering::Relaxed);
            LAST_CAUSE.store(
                u64::from(rec.cause) | (u64::from(rec.ttype.code()) << 32),
                Ordering::Relaxed,
            );
            // (a line admitted while the buffer is still full of another hart's unprinted ones is counted as dropped)
            match lines.iter_mut().find(|l| l.is_none()) {
                Some(slot) if rate.admit(now, second) => *slot = Some(rec),
                _ => {
                    DROPPED.fetch_add(1, Ordering::Relaxed);
                }
            }
        });
        if d.overflow {
            OVERFLOWS.fetch_add(1, Ordering::Relaxed);
        }
        (got, d.more)
    };
    let mut tag = None;
    if let Some((rec, Some(domain))) = got {
        let stored = with_io(|io| io.fault_store(domain, rec)).flatten();
        match stored {
            Some((seq, t)) => tag = kcore::object::ObjId::from_words(t).map(|o| (o, seq)),
            // (P19: the domain went, or began its destruction, between the two holds)
            None => {
                DROPPED.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
    Some((tag, more))
}

/// The fault-queue interrupt (IOMMU-SPEC 7.1, 7.2), with interrupts off: drain at most 64 records, one at a time under
/// `IOMMU`, count them, raise DEVICE_FAULT on the object of each record's domain once `IOMMU` is let go (OSP4 part 2: the object locks come before
/// it), and print the lines the rate limit admits once the lock is released. Returns whether records were left.
fn fault_interrupt(_source: u32) -> bool {
    let mut more = false;
    for _ in 0..driver::DRAIN_PER_INTERRUPT {
        let Some((tag, left)) = fault_one() else {
            return false;
        };
        // 7.4: the record went to the ring of the device's domain, if it has a live one, which raises DEVICE_FAULT on its object (a read of the ring may come between the record and the signal:
        // P11, the sequence numbers, make that safe: a read that finds the ring empty clears DEVICE_FAULT only when no record was added since it began)
        if let Some((obj, out_seq)) = tag {
            // (the waiters for DEVICE_FAULT are in the answer of this section: the settle is in the call, and the wake is made as the lock is let go)
            let seq = out_seq;
            let _ =
                crate::user::with_irq_view(|v| kcore::ipc::iodomain_fault_added_in(v, obj, seq));
        }
        more = left;
        if !left {
            break;
        }
    }
    // (IOMMU-SPEC 11.1: the console line is printed with `IOMMU` released, from a copy taken under it, one line at a time)
    loop {
        let rec = STATE
            .lock()
            .as_mut()
            .and_then(|s| s.lines.iter_mut().find_map(Option::take));
        let Some(rec) = rec else { break };
        let _ = writeln!(crate::console::Console, "{}", FaultLine(&rec));
    }
    more
}

/// The command-queue interrupt: the queue is polled (IOMMU-SPEC 6.4), so this only acknowledges `ipsr.cip` (an error stays in
/// `cqcsr` for the fence that is waiting to see).
fn command_interrupt(_source: u32) -> bool {
    let g = STATE.lock();
    if g.is_some() {
        if let Some(mut r) = Mmio::new() {
            r.write32(regs::IPSR, regs::IPSR_CIP);
        }
    }
    false
}

/// The frames the device directory holds (its root and the pages below). They are the kernel's for good once a device id has had a
/// domain: a destroyed domain's device keeps its quarantine context (IOMMU-SPEC 6.3), so the leak checks count them as accounted.
pub fn directory_frames() -> usize {
    let mut st = STATE.lock();
    let Some(s) = st.as_mut() else { return 0 };
    s.unit.directory().pages(&Direct) as usize
}

/// The counters (`debug_stat`, SYSCALLS.md): 150 faults taken, 151 fault lines dropped by the rate limit, 152 fault-queue overflows,
/// 153 the last fault's device id, 154 its address, 155 its cause (bits 11:0) and transaction type (bits 37:32), 156 commands
/// issued, 157 fence timeouts; IOMMU6: 158 frames leaked by fence timeouts (mapped pages and table frames), 159 live domains, 160
/// I/O-mapped pages, 161 mapping records leaked with their holds.
pub fn stat(which: u64) -> u64 {
    let c = match which {
        150 => &FAULTS,
        151 => &DROPPED,
        152 => &OVERFLOWS,
        153 => &LAST_DID,
        154 => &LAST_IOVA,
        155 => &LAST_CAUSE,
        157 => &FENCE_TIMEOUTS,
        // (156: every command the store queued, the calls' and the kernel's own, with their fences: IOMMU6)
        156 | 158..=161 | 147 => {
            // (ODV4: the shared counters, read with no lock)
            let Some((sh, _)) = cells() else { return 0 };
            let st = sh.stats();
            return match which {
                156 => st.commands,
                // (IOMMU7: the stray bits the store took at revoke and release, with the ones `aia` took at acknowledgement)
                147 => st.strays.saturating_add(crate::aia::stat(147)),
                158 => st.pages_leaked.saturating_add(st.tables_leaked),
                159 => st.domains,
                160 => st.io_pages,
                _ => st.holds_leaked,
            };
        }
        _ => return 0,
    };
    c.load(Ordering::Relaxed)
}

// ---- device domains (IOMMU6) -----------------------------------------------------------------------------------------------

/// This machine under the device-domain calls (`ksys::iodomain::IoEnv`): each lock a closure, the clock, the console. `cx` is the running call's context (ODV3: the
/// calls run with no `OBJ0`, over the registry with the call's section and the caller's table cell); with none (the worker, a hart's evacuation) the sections that
/// need a caller answer `None`, and the interrupt side runs with no objects.
struct Kenv<'a> {
    cx: Option<crate::user::DevCx<'a>>,
}

impl Kenv<'static> {
    /// No call: the machine's own work.
    fn none() -> Kenv<'static> {
        Kenv { cx: None }
    }
}

/// The store as a step sees it (ODV4): the cells (each `IODOM`) and the shared words with no lock, and the unit (`IOMMU`) at a step's first reach of it. Present
/// after `init` (no call reaches here before user mode, which starts after it).
#[allow(clippy::expect_used)] // INVARIANT: `init` made the cells before any process runs
fn with_io<T>(f: impl FnOnce(&mut Io<'_, KDir, Mmio>) -> T) -> Option<T> {
    let (sh, dir) = cells()?;
    let mut u = LazyUnit { held: None };
    let mut io = Io {
        dir,
        sh,
        unit: &mut u,
    };
    Some(f(&mut io))
}

/// `with_io` with the frame guard (no lock) for table frames, for a section of the calls (`IoEnv::iommu`).
#[allow(clippy::expect_used)] // INVARIANT: `init` made the cells before any process runs
fn with_io_frames<T>(
    f: impl FnOnce(&mut Io<'_, KDir, Mmio>, &Direct, &mut kcore::frame::FrameDb) -> T,
) -> T {
    let (sh, dir) = cells().expect("the IOMMU is up before user mode");
    // (the frame guard first: it is no lock, and a step's `IODOM` and `IOMMU` are taken and let go inside it)
    let mut k_g = crate::kmem::frame_ops();
    let k = k_g.parts();
    let mut u = LazyUnit { held: None };
    let mut io = Io {
        dir,
        sh,
        unit: &mut u,
    };
    f(&mut io, &Direct, &mut k.mm.db)
}

/// The command queue's progress with no lock: (`PUSHED`, `cqh`).
fn cq_stamp() -> (u64, u32) {
    match (cells(), Mmio::new()) {
        (Some((sh, _)), Some(mut r)) => {
            let p = sh.pushed();
            fence_r_i();
            (p, r.read32(regs::CQH))
        }
        _ => (0, 0),
    }
}

/// May a grant's or a move's step of route `v` go on, as the words say with no lock (ODV4)?
fn aim_ready(v: kcore::ipc::VectorRef, idle: bool) -> bool {
    crate::aia::words().is_none_or(|(ids, rw)| rw.aim_ready(ids, v, idle))
}

impl ksys::iodomain::IoEnv for Kenv<'_> {
    type M = crate::kmem::DirectMap;
    type P = Direct;
    type R = Mmio;
    type D = KDir;
    fn obj<T>(&mut self, f: impl FnOnce(ksys::iodomain::IoObj<'_, Self::M>) -> T) -> Option<T> {
        let cx = self.cx.as_mut()?;
        let (mut objs, ht, job) = cx.parts();
        // (ODV3, section 1: no `OBJ0` and no `HT`: a view of the registry with the call's answer, a lookup that takes no lock, each object under its own; a handle is
        // made only in `create`'s stretch of `HT`)
        let mut mem = crate::vmofam::Session::call();
        Some(f(ksys::iodomain::IoObj {
            v: objs.view(),
            ht: ksys::Handles::new(ht),
            job,
            mem: &mut mem,
        }))
    }
    fn create<R>(
        &mut self,
        payer: kcore::job::Payer,
        hot: impl FnOnce(
            &mut kcore::observe::View<'_, kcore::ipc::KObj>,
            &mut kcore::handle::HandleTable,
            &mut kcore::ipc::hot::CreateRoom<'_>,
            &mut dyn kcore::job::JobsAt,
        ) -> Result<R, kcore::ipc::HotError>,
        full: impl FnOnce(
            &mut kcore::ipc::Kobjs,
            &mut kcore::handle::HandleTable,
            &mut kcore::ipc::Quota,
        ) -> Result<R, abi::status::Status>,
    ) -> Option<Result<R, abi::status::Status>> {
        let cx = self.cx.as_mut()?;
        let (mut objs, ht, _) = cx.parts();
        // (the ledger entered lazily, at each charge: no lock held for the section)
        let mut jobs = crate::kmem::lazy_jobs();
        let (r, _) = ksys::iodomain::make_object(
            &mut objs,
            &mut ksys::Handles::new(ht),
            &mut jobs,
            hot,
            full,
            payer,
        );
        Some(r)
    }
    fn close_new(&mut self, h: abi::Handle, obj: kcore::object::ObjId) {
        if let Some(cx) = self.cx.as_mut() {
            let (mut objs, ht, _) = cx.parts();
            ksys::iodomain::close_new(&mut objs, &mut ksys::Handles::new(ht), h, obj);
        }
    }
    fn obj_iommu<T>(
        &mut self,
        f: impl FnOnce(
            &mut kcore::observe::View<'_, kcore::ipc::KObj>,
            &dyn kcore::hview::Lookup,
            &Direct,
            &mut Io<'_, KDir, Mmio>,
        ) -> T,
    ) -> Option<T> {
        let cx = self.cx.as_mut()?;
        let (mut objs, ht, _) = cx.parts();
        // (each store step takes its `IODOM` (and `IOMMU` inside) and lets it go, after or before its object's takes: OSP4 part 2; no `HT`: a lookup takes none)
        let handles = ksys::Handles::new(ht);
        with_io(|io| f(&mut objs.view(), &handles, &Direct, io))
    }
    fn mem<T>(
        &mut self,
        f: impl FnOnce(&mut dyn kcore::vmofam::MemAccess<Self::M>, &Direct) -> T,
    ) -> T {
        let mut mem = crate::vmofam::Session::call();
        f(&mut mem, &Direct)
    }
    fn frame<T>(
        &mut self,
        f: impl FnOnce(&mut kcore::frame::FrameDb, &mut Self::M, &Direct) -> T,
    ) -> T {
        let mut k_g = crate::kmem::frame_ops();
        let k = k_g.parts();
        let kcore::Mm { db, mem } = k.mm;
        f(db, mem, &Direct)
    }
    fn iommu<T>(
        &mut self,
        f: impl FnOnce(&mut Io<'_, KDir, Mmio>, &Direct, &mut kcore::frame::FrameDb) -> T,
    ) -> T {
        with_io_frames(f)
    }
    fn fence_seen(&mut self, t: Ticket) -> Fence {
        look(t)
    }
    fn cq_stamp(&mut self) -> (u64, u32) {
        cq_stamp()
    }
    fn aim_ready(&self, v: kcore::ipc::VectorRef, idle: bool) -> bool {
        aim_ready(v, idle)
    }
    fn aim_busy(&self, v: kcore::ipc::VectorRef) -> bool {
        crate::aia::words().is_some_and(|(_, rw)| rw.moving(v))
    }
    fn device_ok(&self, device_id: u64) -> bool {
        tree().is_some_and(|t| t.covers(device_id))
    }
    fn now(&self) -> u64 {
        crate::timer::now()
    }
    fn fence_bound(&self) -> u64 {
        crate::timer::cycles_from_ns(FENCE_BOUND_NS)
    }
    fn caller_killed(&self) -> bool {
        self.cx.as_ref().is_some_and(crate::user::DevCx::killed)
    }
    fn relax(&mut self) {
        // (no lock is held: interrupts are taken and a switch may happen, as between the slices of any long call)
        crate::irq::window();
    }
    fn fence_timeout(&mut self, device: Option<u32>) {
        timed_out(device);
    }
    fn irq<T>(&mut self, f: impl FnOnce(ksys::iodomain::IrqCtx<'_>, &Direct) -> T) -> Option<T> {
        irq_section(self.cx.as_mut(), |c| f(c, &Direct))
    }
    fn irq_iommu<T>(
        &mut self,
        f: impl FnOnce(
            ksys::iodomain::IrqCtx<'_>,
            &Direct,
            &mut Io<'_, KDir, Mmio>,
            &mut dyn ksys::iodomain::FramesAt,
        ) -> T,
    ) -> Option<T> {
        // (`AIA`, then the objects' own locks, the ledger's gate, a domain's `IODOM` with `IOMMU` inside it, each store step taken and let go, and the frame guard at
        // its first reach, let go before a later charge: 11.1, OSP4 part 2, ODV4; no `HT`)
        irq_section(self.cx.as_mut(), |c| {
            let mut fr = LazyFrames { held: None };
            with_io(|io| f(c, &Direct, io, &mut fr))
        })
        .flatten()
    }
    fn queue_device_work(&mut self) {
        crate::deferred::queue_device_unit();
    }
    fn vec_owed(&self) -> u64 {
        super::aia::vec_owed()
    }
    fn device_completions(&self) -> u64 {
        crate::deferred::DEVICE.completions()
    }
    fn wait_device_completion(&mut self, seen: u64, within_ns: u64) {
        crate::deferred::DEVICE
            .wait_completion_until(seen, crate::thread::now_ns().saturating_add(within_ns));
    }
    fn destruction_ended(&mut self) {
        crate::deferred::DEVICE.note_completion();
    }
    fn move_ends(&self) -> u64 {
        crate::deferred::DEVICE.move_ends()
    }
    fn wait_move_end(&mut self, seen: u64, within_ns: u64) {
        crate::deferred::DEVICE
            .wait_move_until(seen, crate::thread::now_ns().saturating_add(within_ns));
    }
    fn note_move_end(&mut self) {
        crate::deferred::DEVICE.note_move_end();
    }
    fn terminated(&mut self, tag: [u64; 2]) {
        raise_terminated(tag);
    }
}

/// The interrupt side of a section (`ksys::iodomain::IrqCtx`): for a call (`cx`: ODV3, no `OBJ0`) the caller's table (looked up with no lock), its objects (each under its own lock),
/// the ledger's gate (held around each charge or credit only, so an object is never taken under it: OSP4 part 2) and the interrupt table's lock; for the device worker
/// (`cx` none: no caller, no objects: ODV1) the same without the first two.
fn irq_section<T>(
    cx: Option<&mut crate::user::DevCx<'_>>,
    f: impl FnOnce(ksys::iodomain::IrqCtx<'_>) -> T,
) -> Option<T> {
    fn run<T>(
        v: Option<kcore::observe::View<'_, kcore::ipc::KObj>>,
        caller: Option<(ksys::Handles<'_>, kcore::job::JobId)>,
        f: impl FnOnce(ksys::iodomain::IrqCtx<'_>) -> T,
    ) -> Option<T> {
        let mut jobs = crate::kmem::lazy_jobs();
        crate::aia::with_irq(|ids, vecs, harts| {
            f(ksys::iodomain::IrqCtx {
                v,
                caller,
                jobs: &mut jobs,
                ids,
                vecs,
                harts,
            })
        })
    }
    match cx {
        None => run(None, None, f),
        Some(cx) => {
            let (mut objs, ht, job) = cx.parts();
            // (no `HT` for the section, ODV3: a lookup takes none, and a handle is made outside it, never under `AIA`, H4)
            run(Some(objs.view()), Some((ksys::Handles::new(ht), job)), f)
        }
    }
}

/// TERMINATED on the device-domain object `tag` names, through the object slots' view (one take of the object's own lock: no `OBJ0`, no handle table).
/// An object that is gone is not an error: nobody is left to wait.
fn raise_terminated(tag: [u64; 2]) {
    if let Some(obj) = kcore::object::ObjId::from_words(tag) {
        // (the view's answer is this hart's own: interrupts off, as the timer tick's raise has them; no lock is held here)
        let _ = crate::irq::off(|| {
            crate::user::with_irq_view(|v| kcore::ipc::iodomain_terminated_in(v, obj))
        });
    }
}

/// The device worker's environment (ODV1, `device_unit`): the same machine as [`Kenv`] with **no caller and no object lock**: its `irq` sections take the interrupt
/// table, the ledger's gate and `IOMMU`, and its memory session is a local one (no pager slot: a kernel thread has no call). The two calls' sections
/// that read objects (`obj`, `obj_iommu`) are never asked of it: they answer `None`.
struct WorkEnv;

impl ksys::iodomain::IoEnv for WorkEnv {
    type M = crate::kmem::DirectMap;
    type P = Direct;
    type R = Mmio;
    type D = KDir;
    fn obj<T>(&mut self, _f: impl FnOnce(ksys::iodomain::IoObj<'_, Self::M>) -> T) -> Option<T> {
        None
    }
    fn create<R>(
        &mut self,
        _payer: kcore::job::Payer,
        _hot: impl FnOnce(
            &mut kcore::observe::View<'_, kcore::ipc::KObj>,
            &mut kcore::handle::HandleTable,
            &mut kcore::ipc::hot::CreateRoom<'_>,
            &mut dyn kcore::job::JobsAt,
        ) -> Result<R, kcore::ipc::HotError>,
        _full: impl FnOnce(
            &mut kcore::ipc::Kobjs,
            &mut kcore::handle::HandleTable,
            &mut kcore::ipc::Quota,
        ) -> Result<R, abi::status::Status>,
    ) -> Option<Result<R, abi::status::Status>> {
        None
    }
    fn close_new(&mut self, _h: abi::Handle, _obj: kcore::object::ObjId) {}
    fn obj_iommu<T>(
        &mut self,
        _f: impl FnOnce(
            &mut kcore::observe::View<'_, kcore::ipc::KObj>,
            &dyn kcore::hview::Lookup,
            &Direct,
            &mut Io<'_, KDir, Mmio>,
        ) -> T,
    ) -> Option<T> {
        None
    }
    fn mem<T>(
        &mut self,
        f: impl FnOnce(&mut dyn kcore::vmofam::MemAccess<Self::M>, &Direct) -> T,
    ) -> T {
        let mut mem = crate::vmofam::Session::local();
        f(&mut mem, &Direct)
    }
    fn frame<T>(
        &mut self,
        f: impl FnOnce(&mut kcore::frame::FrameDb, &mut Self::M, &Direct) -> T,
    ) -> T {
        ksys::iodomain::IoEnv::frame(&mut Kenv::none(), f)
    }
    fn iommu<T>(
        &mut self,
        f: impl FnOnce(&mut Io<'_, KDir, Mmio>, &Direct, &mut kcore::frame::FrameDb) -> T,
    ) -> T {
        with_io_frames(f)
    }
    fn fence_seen(&mut self, t: Ticket) -> Fence {
        look(t)
    }
    fn cq_stamp(&mut self) -> (u64, u32) {
        cq_stamp()
    }
    fn aim_ready(&self, v: kcore::ipc::VectorRef, idle: bool) -> bool {
        aim_ready(v, idle)
    }
    fn aim_busy(&self, v: kcore::ipc::VectorRef) -> bool {
        crate::aia::words().is_some_and(|(_, rw)| rw.moving(v))
    }
    fn device_ok(&self, device_id: u64) -> bool {
        ksys::iodomain::IoEnv::device_ok(&Kenv::none(), device_id)
    }
    fn now(&self) -> u64 {
        ksys::iodomain::IoEnv::now(&Kenv::none())
    }
    fn fence_bound(&self) -> u64 {
        ksys::iodomain::IoEnv::fence_bound(&Kenv::none())
    }
    fn caller_killed(&self) -> bool {
        false
    }
    fn relax(&mut self) {
        ksys::iodomain::IoEnv::relax(&mut Kenv::none());
    }
    fn fence_timeout(&mut self, device: Option<u32>) {
        timed_out(device);
    }
    fn irq<T>(&mut self, f: impl FnOnce(ksys::iodomain::IrqCtx<'_>, &Direct) -> T) -> Option<T> {
        irq_section(None, |c| f(c, &Direct))
    }
    fn irq_iommu<T>(
        &mut self,
        f: impl FnOnce(
            ksys::iodomain::IrqCtx<'_>,
            &Direct,
            &mut Io<'_, KDir, Mmio>,
            &mut dyn ksys::iodomain::FramesAt,
        ) -> T,
    ) -> Option<T> {
        irq_section(None, |c| {
            let mut fr = LazyFrames { held: None };
            with_io(|io| f(c, &Direct, io, &mut fr))
        })
        .flatten()
    }
    fn queue_device_work(&mut self) {
        crate::deferred::queue_device_unit();
    }
    fn vec_owed(&self) -> u64 {
        super::aia::vec_owed()
    }
    fn device_completions(&self) -> u64 {
        crate::deferred::DEVICE.completions()
    }
    fn wait_device_completion(&mut self, seen: u64, within_ns: u64) {
        crate::deferred::DEVICE
            .wait_completion_until(seen, crate::thread::now_ns().saturating_add(within_ns));
    }
    fn destruction_ended(&mut self) {
        crate::deferred::DEVICE.note_completion();
    }
    fn move_ends(&self) -> u64 {
        crate::deferred::DEVICE.move_ends()
    }
    fn wait_move_end(&mut self, seen: u64, within_ns: u64) {
        crate::deferred::DEVICE
            .wait_move_until(seen, crate::thread::now_ns().saturating_add(within_ns));
    }
    fn note_move_end(&mut self) {
        crate::deferred::DEVICE.note_move_end();
    }
    fn terminated(&mut self, tag: [u64; 2]) {
        raise_terminated(tag);
    }
}

/// The unit's lock as a store step reaches it (ODV4, `kcore::iodomain::UnitAt`): `IOMMU` and the register page at the first reach, let go by `let_go` (after
/// `PUSHED` is published, if a submit moved it: the stores are ordered by the lock) or when the step's section ends.
struct LazyUnit {
    held: Option<(
        klock::Guard<'static, Option<State>, crate::lockcheck::Machine>,
        Mmio,
    )>,
}

impl UnitAt<Mmio> for LazyUnit {
    #[allow(clippy::expect_used)] // INVARIANT: `init` filled the state and the tree names the register page before any process runs
    fn get(&mut self) -> (&mut IoUnit, &mut Mmio) {
        let (g, r) = self.held.get_or_insert_with(|| {
            let g = STATE.lock();
            (g, Mmio::new().expect("the IOMMU's register page"))
        });
        let s = g.as_mut().expect("the IOMMU is up before user mode");
        (&mut s.unit, r)
    }
    fn let_go(&mut self) {
        if let Some((mut g, _)) = self.held.take() {
            if let (Some(s), Some((sh, _))) = (g.as_mut(), cells()) {
                s.unit.publish(sh);
            }
            drop(g);
        }
    }
}

impl Drop for LazyUnit {
    fn drop(&mut self) {
        UnitAt::let_go(self);
    }
}

/// The frame guard (no lock) for a section of `irq_iommu`: taken at the first reach, let go by `let_go` (a later reach takes it again) or when the section ends.
/// The section takes its charges with it let go (OSP4 part 2).
struct LazyFrames {
    held: Option<crate::kmem::Frames>,
}

impl ksys::iodomain::FramesAt for LazyFrames {
    fn db(&mut self) -> &mut kcore::frame::FrameDb {
        let k = self.held.get_or_insert_with(crate::kmem::frame_ops);
        &mut k.mm().db
    }
    fn let_go(&mut self) {
        self.held = None;
    }
}

/// The device-domain calls (IOMMU-SPEC 4, 7.4): `iodomain_create`, `iodomain_map`, `iodomain_unmap`, `iodomain_destroy`,
/// `iodomain_fault_read` and `vmo_create_dma_in`, from the syscall path with no lock held. `None` for any other call.
pub(crate) fn call(cx: crate::user::DevCx<'_>, n: usize, a: [u64; 6]) -> Option<ksys::Reply> {
    use abi::syscall as nr;
    use ksys::iodomain as io;
    let e = &mut Kenv { cx: Some(cx) };
    let r = match n {
        nr::IODOMAIN_CREATE => io::iodomain_create(e, a),
        nr::IODOMAIN_MAP => io::iodomain_map(e, a),
        nr::IODOMAIN_UNMAP => io::iodomain_unmap(e, a),
        nr::IODOMAIN_DESTROY => io::iodomain_destroy(e, a),
        nr::IODOMAIN_FAULT_READ => io::iodomain_fault_read(e, a),
        nr::VMO_CREATE_DMA_IN => io::vmo_create_dma_in(e, a),
        nr::VMO_CREATE_PHYSICAL => io::vmo_create_physical(e, crate::kmem::device_windows(), a),
        nr::IODOMAIN_GRANT_VECTOR => io::iodomain_grant_vector(e, a),
        _ => return None,
    };
    Some(r)
}

/// A message on vector identity `p` of this hart's file (the interrupt path: one take of the object's lock, no `AIA`): the notice of IOMMU-SPEC 8.5 on
/// the vector's file, with atomic operations and no other lock. Whether its object fired.
pub fn vector_notice(p: kcore::msiid::Place) -> bool {
    let Some((ids, rw)) = crate::aia::words() else {
        return false;
    };
    // (no `OBJ0`, no table lock: the words, then one take of the object's own lock through a view over the registry's shared part, ODV2)
    crate::user::with_irq_view(|v| kcore::iovec::notice_in(rw, ids, v, &Direct, p))
        .flatten()
        .unwrap_or(false)
}

/// The last handle of a vector object went (its cleanup, under the object lock): revoke steps 1 to 3 under `IOMMU` (IOMMU-SPEC 8.5);
/// `drain` completes it with no lock held.
pub fn vector_closed(v: kcore::ipc::VectorRef) {
    // (`AIA`, then the domain's `IODOM` with `IOMMU` inside it to submit: ODV4)
    crate::aia::with_irq(|_, vecs, _| {
        with_io(|io| ksys::iodomain::vector_closed(vecs, io, &Direct, v));
    });
    // (the rest of the revoke, the fence and the retire, is the device worker's: ODV1)
    crate::deferred::queue_device_unit();
}

/// The first `object_wait` or `interrupt_ack` of a vector (IOMMU-SPEC 8.5, placement; ODV2): the request that it be placed on the calling hart's file, once, with one
/// compare-and-swap on its route's word, and the device worker's unit queued. No lock, no `OBJ0`; the worker makes the placement and asks again when it could not
/// (owner answer 4).
pub fn request_placement(v: kcore::ipc::VectorRef) {
    let (Some((_, rw)), Some(f)) = (crate::aia::words(), crate::aia::here_file()) else {
        return;
    };
    if rw.claim_place(v, f) {
        crate::deferred::queue_device_unit();
    }
}

/// `interrupt_ack` on vector `v` of interrupt object `obj`, over the call's view (ODV2: no `OBJ0`, no `AIA`, no `IOMMU`): one take of the object's own lock for the whole
/// of it ([`kcore::iovec::ack_call`]), then the placement request of a first acknowledgement.
pub fn interrupt_ack_vector(
    objs: &mut kcore::ipc::Kobjs,
    obj: kcore::object::ObjId,
    v: kcore::ipc::VectorRef,
) -> Result<u64, abi::status::Status> {
    let (_, rw) = crate::aia::words().ok_or(abi::status::Status::BadState)?;
    let (claims, requested) = kcore::iovec::ack_call(
        rw,
        &mut objs.view(),
        &Direct,
        obj,
        v,
        crate::aia::here_file(),
    )?;
    if requested {
        crate::deferred::queue_device_unit();
    }
    Ok(claims)
}

/// `interrupt_deliver_here` on vector `v` (IOMMU-SPEC 8.5), which stays synchronous (exception 4): the route is marked placed, then moved to this hart, the fence waited
/// for, with `AIA` and `IOMMU` taken for the move and no `OBJ0`. BAD_STATE for a vector that is not live, NO_MEMORY when this hart has no free identity.
pub fn deliver_here_vector(v: kcore::ipc::VectorRef) -> Result<(), abi::status::Status> {
    use abi::status::Status;
    let Some((_, rw)) = crate::aia::words() else {
        return Err(Status::BadState);
    };
    if !rw.read(v.n).is_some_and(|r| r.v == v) {
        return Err(Status::BadState); // (a dead vector: its route ended or is ending)
    }
    let cancelled = rw.mark_placed(v);
    let r = ksys::iodomain::deliver_here_move(&mut WorkEnv, v)
        .map(|_| ())
        .map_err(|e| e.0);
    if r.is_err() && cancelled {
        rw.restore_unplaced(v); // (nothing changed: the placement it cancelled is asked again by the next wait)
    }
    r
}

/// Finish the vector moves a hart's evacuation began (`hart_set_online`, with no lock held): the entries rewritten and fenced, the old
/// identities retired (IOMMU-SPEC 8.5, hart offline).
pub fn settle_moves() {
    ksys::iodomain::settle_moves(&mut Kenv::none());
}

/// Where the vector of interrupt handle `h` (the caller's) sends its notices: (interrupt file << 16) | identity of the fenced entry's
/// target, `None` for anything else (`debug_stat` 148). The caller is inside an epoch pin.
pub fn vector_route(
    objs: &kcore::object::Registry<kcore::ipc::KObj>,
    handles: &dyn kcore::hview::Lookup,
    h: u64,
) -> Option<u64> {
    let (_, v) =
        kcore::ipc::interrupt_kind_of(objs, handles, abi::Handle(h), abi::rights::Rights::WAIT)
            .ok()?;
    crate::aia::vector_route_of(v?)
}

/// The last handle of a device domain went (the object's cleanup, with no lock held): 6.3 step 1, in holds of the domain's `IODOM` (`IOMMU` inside the last, once: ODV4),
/// which allocate nothing and do not wait, a preemption point between two (IOL5); `drain` completes it.
pub fn closed(domain: u64) {
    ksys::iodomain::iodomain_closed(&mut Kenv::none(), domain);
    // (the rest of the destruction is the device worker's: ODV1)
    crate::deferred::queue_device_unit();
}

/// The device worker's unit (ODV1, `deferred::DEVICE_UNIT`), run on its own kernel thread with no lock held: the destructions begun under other locks (steps 2 to 4 of
/// IOMMU-SPEC 6.3, at most 4 domains), the moves a hart's evacuation began (at most 64), the revokes a close began and the charges of freed vectors. Nothing in it waits
/// for another hart. True when it made progress and a destruction is still unfinished, so its item is queued again (`More`).
pub fn device_unit() -> (bool, bool) {
    let (progress, capped) = ksys::iodomain::device_unit(&mut WorkEnv);
    // (ODV2: the wired sources an acknowledgement asked to follow its hart, at most 64 a unit)
    let moved = super::aia::run_source_moves(SOURCE_MOVES_PER_UNIT);
    let capped = capped || moved >= SOURCE_MOVES_PER_UNIT;
    let progress = progress || moved > 0;
    (progress, capped || progress && store_unfinished())
}

/// How many source moves one unit of the device worker makes.
const SOURCE_MOVES_PER_UNIT: usize = 64;

/// A destruction is begun and not ended (`IoShared::unfinished`: counters, no lock).
fn store_unfinished() -> bool {
    cells().is_some_and(|(sh, _)| sh.unfinished())
}

/// Is device work outstanding that no queued item stands for: a destruction unfinished, or a vector route waiting for a hart's retire or for its charge (`debug_stat` 363)?
pub fn device_outstanding() -> bool {
    store_unfinished()
        || super::aia::source_moves_pending()
        || ksys::iodomain::IoEnv::irq(&mut WorkEnv, |c, _| {
            c.vecs.settling() > 0 || c.vecs.words().requested()
        })
        .unwrap_or(false)
}

/// The device unit run in place on the calling thread's own path (the negative control `fault-deferred-on-tail`: the work that moved to the worker done at the tail of
/// a call again, which `device_teardown_is_off_other_calls` must catch).
#[cfg(feature = "fault-deferred-on-tail")]
pub fn device_unit_inline() {
    let _ = ksys::iodomain::device_unit(&mut Kenv::none());
}

/// Directory and table frames for the self-test: zeroed on the way in; on the way out kept off the free lists until the fence
/// that ends the IOMMU's use of them (`iommucore::TableFrames`), then given back.
#[cfg(not(feature = "release"))]
struct TestFrames {
    deferred: Vec<u64>,
}

#[cfg(not(feature = "release"))]
impl iommucore::TableFrames for TestFrames {
    fn alloc(&mut self) -> Option<u64> {
        zeroed_frame()
    }
    fn free(&mut self, pa: u64) {
        self.deferred.push(pa);
    }
}

/// The device id the self-test borrows: beyond every id the PCI host's map gives (0 to 0xffff), so no device can issue it, and
/// inside the directory's 24 bits. (Its fault lines print as `dev=00:00.0`: the line's bus:device.function shows 16 bits.)
#[cfg(not(feature = "release"))]
const SELFTEST_DID: u32 = 0x10_0000;

/// `iommu_translation_matches_the_tables` (IOMMU5; A11): a scratch second-stage table and a context for a device id no device has,
/// then QEMU's own walker, through the debug translation interface, must agree with `iommucore::iopt` for mapped, read-only and
/// unmapped addresses, read and write. Absent interface: a counted skip, said on the console (the boot script refuses it).
#[cfg(not(feature = "release"))]
#[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under
pub fn selftest() -> Result<(), alloc::string::String> {
    use alloc::format;
    use iommucore::ddt::DeviceContext;
    use iommucore::iopt::{Access, Iopt, Op, PtMode};
    let mut r = Mmio::new().ok_or("no IOMMU")?;
    if !Caps(r.read64(regs::CAPABILITIES)).dbg() {
        let _ = writeln!(
            crate::console::Console,
            "kernel: iommu self-test skipped: the debug translation interface is absent"
        );
        return Ok(());
    }
    let mem = Direct;
    let mut frames = TestFrames {
        deferred: Vec::new(),
    };
    // two data frames and the table's root (16 KiB, aligned); on a failure here, what was taken goes back (nothing has seen it)
    let rw = zeroed_frame().ok_or("data frames")?;
    let Some(ro) = zeroed_frame() else {
        crate::kmem::frame_free_sole(rw / 4096);
        return Err("data frames".into());
    };
    let give_back_root = |root: u64| {
        let mut k_g = crate::kmem::frame_ops();
        let k = k_g.parts();
        for i in 0..4 {
            let _ = k.mm.db.dec(root / 4096 + i);
        }
    };
    let Some(root_pfn) = crate::kmem::frame_ops().mm().db.alloc_contiguous(4) else {
        crate::kmem::frame_free_sole(rw / 4096);
        crate::kmem::frame_free_sole(ro / 4096);
        return Err("frames for the table root".into());
    };
    let root = root_pfn * 4096;
    let mut iopt = match Iopt::new(&mem, root, PtMode::Sv39x4) {
        Ok(t) => t,
        Err(e) => {
            give_back_root(root);
            crate::kmem::frame_free_sole(rw / 4096);
            crate::kmem::frame_free_sole(ro / 4096);
            return Err(format!("Iopt::new: {e:?}"));
        }
    };
    let base = kcore::iodomain::IO_BASE + (1 << 30);
    let soft_id = 0xfffe; // (no domain exists yet; this id is the self-test's, and every cached entry of it is dropped at the end)
    let mut result = (|| -> Result<(), alloc::string::String> {
        iopt.map(&mem, &mut frames, base, rw, Access::ReadWrite)
            .map_err(|e| format!("map: {e:?}"))?;
        iopt.map(&mem, &mut frames, base + 0x20_0000, ro, Access::Read)
            .map_err(|e| format!("map: {e:?}"))?;
        let ctx = DeviceContext::translate(iopt.context_root(soft_id).ok_or("context root")?, None);
        {
            let mut g = STATE.lock();
            let s = g.as_mut().ok_or("no state")?;
            s.unit
                .directory()
                .set(&mem, &mut frames, SELFTEST_DID, &ctx)
                .map_err(|e| format!("ddt set: {e:?}"))?;
        }
        fence(
            &[
                Command::iodir_inval_ddt(Some(SELFTEST_DID)),
                Command::fence(),
            ],
            Some(SELFTEST_DID),
        )
        .map_err(|()| "the fence after the context did not complete")?;
        let probes = [
            (base, Op::Read),
            (base + 0x123, Op::Write),
            (base + 0x20_0000, Op::Read),
            (base + 0x20_0000, Op::Write),
            (base + 0x40_0000, Op::Read),
            (base + 0x1000, Op::Write),
            (0x1000, Op::Read), // (below every window: unmapped)
        ];
        let bound = crate::timer::cycles_from_ns(FENCE_BOUND_NS);
        for (iova, op) in probes {
            let want = iopt.translate(&mem, iova, op).ok().map(|pa| pa & !0xfff);
            // (the request is written under the IOMMU's lock and waited for without it: nothing else uses the debug interface,
            // so its response is this request's)
            {
                let _g = STATE.lock();
                r.write64(regs::TR_REQ_IOVA, iova & !0xfff);
                r.write64(
                    regs::TR_REQ_CTL,
                    regs::tr_req_ctl(SELFTEST_DID, op == Op::Write),
                );
            }
            let t0 = crate::timer::now();
            while regs::tr_busy(r.read64(regs::TR_REQ_CTL)) {
                if crate::timer::now().wrapping_sub(t0) > bound {
                    return Err(format!(
                        "the debug translation of {iova:#x} never completed"
                    ));
                }
            }
            let raw = r.read64(regs::TR_RESPONSE);
            let got = regs::decode_tr_response(raw);
            if got != want {
                return Err(format!(
                    "{iova:#x} {op:?}: the IOMMU says {got:x?} (tr_response {raw:#x}), the tables say {want:x?}"
                ));
            }
        }
        Ok(())
    })();
    // the context goes, then everything of the self-test's soft-context id, fenced, before any frame is given back
    {
        let mut g = STATE.lock();
        if let Some(s) = g.as_mut() {
            s.unit.directory().clear(&mem, &mut frames, SELFTEST_DID);
        }
    }
    let fenced = fence(
        &[
            Command::iodir_inval_ddt(Some(SELFTEST_DID)),
            Command::iotinval_gvma(soft_id as u16, None),
            Command::fence(),
        ],
        Some(SELFTEST_DID),
    );
    if fenced.is_err() {
        // IO8: what the fence guarded is leaked, never reused
        return Err(
            "the fence after the clear did not complete: the self-test's frames are leaked".into(),
        );
    }
    give_back_root(iopt.destroy(&mem, &mut frames));
    for pa in frames.deferred.drain(..).chain([rw, ro]) {
        crate::kmem::frame_free_sole(pa / 4096);
    }
    if result.is_ok() && FENCE_TIMEOUTS.load(Ordering::Relaxed) != 0 {
        result = Err("a fence timed out".into());
    }
    result
}
