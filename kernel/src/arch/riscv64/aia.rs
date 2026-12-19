//! The advanced interrupt architecture (OD75; QEMU `virt` with `aia=aplic-imsic`): the supervisor
//! domain's APLIC in MSI mode, and each hart's own IMSIC supervisor file, reached through the
//! indirect CSRs (`siselect`/`sireg`/`stopei`, the Ssaia extension).
//!
//! **Interrupt identities** (IOMMU-SPEC 8.1, IO12; IOMMU4). Every message a hart takes from its file carries an identity the kernel
//! allocated per hart (`kcore::msiid`: `riscv,num-ids` of them in each file), and every allocated identity has one route: identity 1 is
//! the inter-hart interrupt on every hart (`send_ipi` writes it to the target's `seteipnum_le`), and the others are wired APLIC sources
//! (behind an interrupt object, or owned by the kernel). No identity is derived from a source number.
//!
//! An identity is **opened** (its `eie` bit set) by its own hart only, when its route is installed, and a route is not used before
//! that: a source is aimed at an identity (the APLIC target word: hart index, identity) only once the identity is open. On the
//! calling hart that is at once; on another hart it is that hart's work, asked for with an inter-hart message (`IPI_IRQ`), and the
//! hart that opens it also aims the source and tells the old hart to retire the identity the route left. **Retire**: the old hart
//! closes the identity, reads and clears its pending bit (a message sent before the source was aimed elsewhere: delivered to the route
//! if it moved, dropped if it ended), and only then frees it. So an identity is never given to another route while a message for its
//! old owner can still arrive (T59's in-flight message at re-creation).
//!
//! A source a process may take (the tree's admitted devices' interrupts, `kcore::aiatree`) is delivered to the hart that created or
//! last acknowledged its object (`interrupt_create`, `interrupt_ack`), or, when that hart goes offline, to the hart with the fewest
//! routes (`evacuate`). A source that fires is **masked** at the APLIC by the trap handler and unmasked by `interrupt_ack`, so a
//! level-triggered line cannot storm. There is no claim to hold open: the message was consumed when `stopei` was read. After
//! unmasking, a source whose line is still high is re-pended with `setipnum`, so a level that outlived the handler fires again.
//!
//! The route table is under its own lock since OSP7 (`TABLE_LOCK`, class `AIA`: a lock per hardware unit, OD325; IOMMU-SPEC 11.1 had it under the object
//! lock): since ODV2 the claim path takes **no** lock to look an identity up (`act`: the identity words and the source words `AT` are atomics), and the interrupt
//! object's lock is taken alone (`irq_fired`, the object's `OBJ`); each wired or kernel source has its own lock (`IRQSRC`) for its look, aim and unmask; `interrupt_create`, `interrupt_ack`, an object's destruction and a hart going offline write it. Nothing here allocates
//! after boot.

use core::arch::asm;
use core::fmt::Write as _;
use core::ptr::{read_volatile, write_volatile};
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use kcore::iovec::{Harts, Vectors};
use kcore::msiid::{MsiIds, Place, Route, Slot};

/// What the device tree says about the interrupt controller (`discover`, called by `kmem::init` once the tree is parsed); `None` on a
/// machine without a message-signalled APLIC (PL5c).
static mut INFO: Option<kcore::aiatree::Aia> = None;

/// The APLIC and its IMSIC as the tree describes them.
pub fn info() -> Option<&'static kcore::aiatree::Aia> {
    // SAFETY: written once by `discover` at boot, before any other hart or thread runs; read-only afterwards.
    unsafe { (*core::ptr::addr_of!(INFO)).as_ref() }
}

/// Pages of the APLIC the kernel maps: domaincfg, sourcecfg, the set/clear banks and the targets.
pub const PAGE_COUNT: usize = 4;

/// The sources the kernel owns (IOMMU-SPEC 8.6: kernel-owned wired sources, never in the set `interrupt_create` admits), each with
/// its handler: the IOMMU's fault-queue and command-queue sources (IOMMU5, named by the tree and handed to `discover`). A `Kernel`
/// route is installed for each at boot; `deliver` masks the source, calls the handler and unmasks it again.
static mut KERNEL_SOURCES: alloc::vec::Vec<KernelSource> = alloc::vec::Vec::new();

/// A source the kernel owns: its number, whether the device signals it with an edge (the tree's trigger type; the IOMMU's lines are
/// pulsed: QEMU `qemu_irq_pulse`), and its handler, called with the source masked, with no lock of the route table held (ODV2). The handler returns
/// whether it left work behind (records it did not take): then the source is set pending again as it is unmasked. An edge source
/// is otherwise never set pending by the kernel (an edge latched while it was masked is kept by the APLIC; a `setipnum` would
/// always latch, and the handler would run once more for every time it ran).
#[derive(Clone, Copy)]
pub struct KernelSource {
    pub source: u32,
    pub edge: bool,
    pub handler: fn(u32) -> bool,
}

fn kernel_sources() -> &'static [KernelSource] {
    // SAFETY: written once by `discover` at boot, before any other hart or thread runs; read-only afterwards.
    unsafe { &*core::ptr::addr_of!(KERNEL_SOURCES) }
}

/// Is `s` a source the kernel owns that is edge-triggered?
fn kernel_edge(s: u32) -> bool {
    kernel_sources().iter().any(|k| k.source == s && k.edge)
}

/// The route table and what it needs, under its own lock (`TABLE_LOCK`, OSP7).
struct Table {
    ids: MsiIds,
    /// The vector routes (IOMMU7, `kcore::iovec`): a granted MSI vector's identities, its object and its file.
    vecs: Vectors,
}

static mut TABLE: Option<Table> = None;

/// Per source (wired or kernel-owned), the identity the APLIC aims it at (its Live identity), if it has a route (ODV2): bit 32 present, bits 26:11 the hart's file, bits 10:0 the
/// identity. Written only by a writer that holds `AIA` **and** the source's lock (`IRQSRC`); read with no lock. Sized once by `discover`.
static mut AT: alloc::vec::Vec<AtomicU64> = alloc::vec::Vec::new();
/// The source locks (`IRQSRC`, ODV2): one per source (up to the highest in use), taken after `AIA` and never two. They make the look at `AT[s]`, the aim and the unmask one
/// section against `release`, a move's aim and `install_here`'s end of an old route (P8).
static mut IRQSRC: alloc::vec::Vec<klock::Spin<(), crate::lockcheck::Machine>> =
    alloc::vec::Vec::new();
/// Per source: the file the last acknowledgement came from (the one a source move asked for), and the sources whose move is asked (the device worker takes them).
static mut SRC_WANTS: Option<kcore::deferred::Wants> = None;
/// Per file: the identities to open or retire (`MsiIds::work`, ODV2), taken by the file's hart in `deliver`.
static mut WORK_IDS: Option<alloc::sync::Arc<alloc::vec::Vec<kcore::deferred::PendingSet>>> = None;

fn at_word(s: u32) -> Option<&'static AtomicU64> {
    // SAFETY: sized once by `discover` at boot, before a second hart or a call exists; only the atomics inside change afterwards.
    unsafe { (&*core::ptr::addr_of!(AT)).get(s as usize) }
}

/// Where source `s` is aimed (its Live identity), with no lock.
fn at_get(s: u32) -> Option<Place> {
    let w = at_word(s)?.load(Ordering::Acquire);
    (w >> 32 & 1 != 0).then_some(Place {
        hart: (w >> 11 & 0xffff) as u16,
        id: (w & 0x7ff) as u16,
    })
}

/// Record (or clear) where source `s` is aimed. The caller holds `AIA` and `IRQSRC(s)`.
fn at_set(s: u32, p: Option<Place>) {
    if let Some(w) = at_word(s) {
        let v = p.map_or(0, |p| 1 << 32 | u64::from(p.hart) << 11 | u64::from(p.id));
        w.store(v, Ordering::Release);
    }
}

/// The lock of source `s` (`None` for a source beyond the highest in use).
fn src_lock(s: u32) -> Option<&'static klock::Spin<(), crate::lockcheck::Machine>> {
    // SAFETY: sized once by `discover` at boot; the locks are only locked afterwards.
    unsafe { (&*core::ptr::addr_of!(IRQSRC)).get(s as usize) }
}

fn src_wants() -> Option<&'static kcore::deferred::Wants> {
    // SAFETY: written once by `discover`; `Wants` is atomics.
    unsafe { (&*core::ptr::addr_of!(SRC_WANTS)).as_ref() }
}

fn work_ids(file: usize) -> Option<&'static kcore::deferred::PendingSet> {
    // SAFETY: written once by `discover`; a `PendingSet` is atomics.
    unsafe { (&*core::ptr::addr_of!(WORK_IDS)).as_ref() }.and_then(|w| w.get(file))
}
/// The identities' words and the vector routes' words (ODV2): read with no lock by the interrupt path and the waits; set once at boot with the table, only read after.
static mut WORDS: Option<(
    alloc::sync::Arc<kcore::msiid::IdWords>,
    alloc::sync::Arc<kcore::iovec::RouteWords>,
)> = None;

/// The shared words of the identities and of the vector routes (`None` without a controller).
pub fn words() -> Option<(
    &'static kcore::msiid::IdWords,
    &'static kcore::iovec::RouteWords,
)> {
    // SAFETY: `WORDS` is written once at boot, before a second hart or a call exists, and only read after; the words are atomics.
    unsafe { (*core::ptr::addr_of!(WORDS)).as_ref() }.map(|(i, r)| (&**i, &**r))
}
/// The count of vector routes owed their give-back (`Vectors::owed_gauge`), read with no lock: set once at boot with the table, and only read after.
static mut OWED: Option<alloc::sync::Arc<core::sync::atomic::AtomicU64>> = None;

/// How many vector routes are owed their give-back (identities to retire, charges to credit), read with no lock (0 without interrupt identities).
pub fn vec_owed() -> u64 {
    // SAFETY: `OWED` is written once at boot, before a second hart or a call exists, and only read after; the count is an atomic.
    let gauge = unsafe { &*core::ptr::addr_of!(OWED) };
    gauge
        .as_ref()
        .map_or(0, |g| g.load(core::sync::atomic::Ordering::SeqCst))
}
/// Per interrupt file: the hart has work in its file (an identity to open or to retire). Set under the lock before the message that
/// says so; the hart takes the lock when it sees it.
static mut WORK: alloc::vec::Vec<AtomicBool> = alloc::vec::Vec::new();
/// Per interrupt file: the index (`percpu`) of the hart that owns it, once that hart brought it up (`usize::MAX` before).
static mut HART_OF_FILE: alloc::vec::Vec<AtomicUsize> = alloc::vec::Vec::new();
/// Per hart (`percpu` index): its interrupt file, once brought up (`usize::MAX` before).
static FILE_OF_HART: crate::percpu::Table<AtomicUsize> =
    crate::percpu::Table::new(AtomicUsize::new(usize::MAX), || {
        AtomicUsize::new(usize::MAX)
    });

/// Size the per-hart file table (OD279).
pub fn size_for(harts: usize) {
    FILE_OF_HART.init(harts);
}

/// The route table's lock (OSP7, OD325; class `AIA`): a lock per hardware unit, the interrupt controller's (SCHED-SMP-SPEC amendment of 2026-12-06 (e),
/// exception 3). Before OSP7 the old global lock covered the table.
static TABLE_LOCK: klock::Spin<(), crate::lockcheck::Machine> =
    klock::Spin::new(klock::Class::Aia, 0, ());

/// Run `f` on the route table under its lock (`TABLE_LOCK`, taken here with interrupts off). `None` without a controller. Never nested: a second take
/// on the hart is a violation the order checker panics on (the class is "never two"), so no two `&mut` of the table are live.
#[track_caller]
fn with_table<R>(f: impl FnOnce(&mut Table) -> R) -> Option<R> {
    let _g = TABLE_LOCK.lock();
    // SAFETY: `TABLE_LOCK` is held, so no other hart has the table; a nested take on this hart panics in the order checker before it could alias, and the
    // reference does not outlive the closure. The table is written only by `discover`, at boot, before any other hart runs.
    unsafe { (*core::ptr::addr_of_mut!(TABLE)).as_mut() }.map(f)
}

/// The calling hart's interrupt file (`None` before `init_hart` or for a hart the IMSIC does not list).
pub fn here_file() -> Option<u16> {
    this_file().and_then(|f| u16::try_from(f).ok())
}

/// Does a vector wait for its placement? (One load: the quick look of every `object_wait`, see `RouteWords::unplaced`.)
pub fn vectors_unplaced() -> bool {
    words().is_some_and(|(_, r)| r.unplaced() != 0)
}

fn work_flag(file: usize) -> Option<&'static AtomicBool> {
    // SAFETY: sized once by `discover` at boot; only the atomics inside change afterwards.
    unsafe { (&*core::ptr::addr_of!(WORK)).get(file) }
}

fn hart_of_file(file: usize) -> Option<usize> {
    // SAFETY: as `work_flag`.
    unsafe { (&*core::ptr::addr_of!(HART_OF_FILE)).get(file) }
        .map(|a| a.load(Ordering::Acquire))
        .filter(|&h| h != usize::MAX)
}

/// The interrupt file of the calling hart (`None` before `init_hart`, or for a hart the IMSIC does not list).
fn this_file() -> Option<usize> {
    let me = crate::percpu::this().index.load(Ordering::Relaxed);
    FILE_OF_HART
        .try_get(me)
        .map(|a| a.load(Ordering::Acquire))
        .filter(|&f| f != usize::MAX)
}

/// Read the interrupt controller out of the parsed tree and size the per-source state and the route table (needs the heap). `ram` is
/// every range that is RAM or reserved: a controller whose registers lie in it, or beyond the direct map, is not used (it would alias
/// memory the kernel owns). `kernel` are the sources the kernel itself owns (IOMMU-SPEC 8.6).
#[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under
pub fn discover(
    nodes: &[kcore::fdt::Node],
    intc: &kcore::fdt::IntcHarts,
    ram: &[(u64, u64)],
    kernel: alloc::vec::Vec<KernelSource>,
) {
    let Some(aia) = kcore::aiatree::discover_with(nodes, intc) else {
        return;
    };
    let imsic_bytes = aia.hart_order.len() as u64 * 0x1000;
    for span in [
        (aia.aplic_base, PAGE_COUNT as u64 * 0x1000),
        (aia.imsic_base, imsic_bytes),
    ] {
        let end = span.0.saturating_add(span.1);
        if end > abi::layout::DIRECT_MAP_PHYS_LIMIT
            || ram
                .iter()
                .any(|&(a, s)| span.0 < a.saturating_add(s) && a < end)
        {
            return;
        }
    }
    let files = aia.hart_order.len();
    // (twice the identities: a route whose identities are all free waits for its charge to be given back by a drain; `Vectors` has the same number)
    let routes = files * aia.num_ids as usize * 2;
    let Some(ids) = MsiIds::with_routes(files, aia.num_ids, routes) else {
        return;
    };
    // (T183: the per-source state is sized by the highest source in use, not by the controller's source count)
    let top = aia
        .sources
        .iter()
        .copied()
        .chain(kernel.iter().map(|k| k.source))
        .filter(|&s| s <= aia.num_sources)
        .max()
        .unwrap_or(0);
    let Some(vecs) = Vectors::new(routes) else {
        return;
    };
    let table = Table { ids, vecs };
    // SAFETY: boot code, one hart, before anything reads them.
    unsafe {
        *core::ptr::addr_of_mut!(OWED) = Some(table.vecs.owed_gauge());
        *core::ptr::addr_of_mut!(WORDS) = Some((table.ids.words(), table.vecs.words()));
        *core::ptr::addr_of_mut!(WORK_IDS) = Some(table.ids.work());
        *core::ptr::addr_of_mut!(AT) = (0..=top as usize).map(|_| AtomicU64::new(0)).collect();
        *core::ptr::addr_of_mut!(IRQSRC) = (0..=top)
            .map(|s| klock::Spin::new(klock::Class::IrqSrc, s, ()))
            .collect();
        *core::ptr::addr_of_mut!(SRC_WANTS) = Some(kcore::deferred::Wants::new(top as usize + 1));
        *core::ptr::addr_of_mut!(TABLE) = Some(table);
        *core::ptr::addr_of_mut!(WORK) = (0..files).map(|_| AtomicBool::new(false)).collect();
        *core::ptr::addr_of_mut!(HART_OF_FILE) =
            (0..files).map(|_| AtomicUsize::new(usize::MAX)).collect();
        *core::ptr::addr_of_mut!(INFO) = Some(aia);
        *core::ptr::addr_of_mut!(KERNEL_SOURCES) = kernel;
    }
}

/// The physical pages of the interrupt controller the kernel maps: the APLIC's and every hart's IMSIC supervisor file (none without them).
pub fn pages() -> impl Iterator<Item = u64> {
    let aplic = info().map(|i| i.aplic_base);
    let imsic = info().map(|i| (i.imsic_base, i.hart_order.len() as u64));
    (0..PAGE_COUNT as u64)
        .filter_map(move |i| aplic.map(|b| b + i * 0x1000))
        .chain((0..imsic.map_or(0, |m| m.1)).filter_map(move |i| imsic.map(|m| m.0 + i * 0x1000)))
}

/// The identity of the inter-hart interrupt on every hart.
pub const IPI_ID: u32 = kcore::msiid::IPI as u32;

/// Does the IMSIC list hart `hart_id` (can it be sent a message)?
pub fn lists_hart(hart_id: usize) -> bool {
    info().is_some_and(|i| i.hart_order.iter().any(|&h| h as usize == hart_id))
}

/// Interrupt `hart_id` (the firmware's id): write the inter-hart id to its IMSIC file's `seteipnum_le`. The caller has recorded the reason.
pub fn send_ipi(hart_id: usize) {
    let Some(i) = info() else {
        return;
    };
    let Some(index) = i.hart_order.iter().position(|&h| h as usize == hart_id) else {
        return;
    };
    // SAFETY: the target's IMSIC supervisor-file page is direct-mapped device memory (`pages`, `kmem::init`); `seteipnum_le` is its first
    // register and writing an id to it only sets that id pending.
    unsafe {
        write_volatile(
            (crate::kmem::direct_base() + i.imsic_base + index as u64 * 0x1000) as *mut u32,
            IPI_ID,
        );
    }
}

/// The number of slots an interrupt-object table needs: one per source up to the highest a process may take, plus the unused 0 (zero
/// without a controller).
pub fn slots() -> usize {
    info().map_or(0, |i| i.sources.last().map_or(0, |&s| s as usize + 1))
}

/// May a process take source `irq`? Only the sources the admitted devices name in the tree (the RTC alone on `virt`, IOMMU12).
pub fn irq_allowed(irq: u32) -> bool {
    info().is_some_and(|i| i.sources.binary_search(&irq).is_ok())
}

static PRESENT: AtomicBool = AtomicBool::new(false);
/// Device interrupts taken, taken on a hart other than the boot hart, and taken on an identity that is not the one its source is aimed
/// at nor one it is moving away from (must stay 0). Read through `debug_stat` 3, 4 and 5.
static TAKEN: AtomicUsize = AtomicUsize::new(0);
static TAKEN_OFF_BOOT: AtomicUsize = AtomicUsize::new(0);
static MISROUTED: AtomicUsize = AtomicUsize::new(0);
/// Messages taken on an identity with no route (`debug_stat` 140; must stay 0), and whether the console was told about the first.
static NO_ROUTE: AtomicU64 = AtomicU64::new(0);
static NO_ROUTE_SAID: AtomicBool = AtomicBool::new(false);
/// The highest identity a device message was taken on (`debug_stat` 142: the suite walks every `eie` register with it).
static TOP_ID: AtomicU64 = AtomicU64::new(0);
/// Identities retired after their route moved (`debug_stat` 143).
static MOVES: AtomicU64 = AtomicU64::new(0);
/// Notices taken on a vector's identity (IOMMU7: `debug_stat` 162), and the ones that fired its object (163).
static NOTICES: AtomicU64 = AtomicU64::new(0);
static NOTICES_FIRED: AtomicU64 = AtomicU64::new(0);
/// The delivery counters: `which` 3 taken, 4 taken off the boot hart, 5 misrouted; 140 messages with no route, 141 the free identities of
/// every file together (read under the table's lock), 142 the highest identity a device message was taken on,
/// 143 identities retired after a move, 144 the identities of a file (`riscv,num-ids`).
pub fn stat(which: u64) -> u64 {
    match which {
        3 => TAKEN.load(Ordering::Relaxed) as u64,
        4 => TAKEN_OFF_BOOT.load(Ordering::Relaxed) as u64,
        5 => MISROUTED.load(Ordering::Relaxed) as u64,
        140 => NO_ROUTE.load(Ordering::Relaxed),
        141 => with_table(|t| t.ids.free_total()).unwrap_or(0),
        142 => TOP_ID.load(Ordering::Relaxed),
        143 => MOVES.load(Ordering::Relaxed),
        144 => info().map_or(0, |i| u64::from(i.num_ids)),
        // (IOMMU7) 146 live vectors (granted, being revoked, or with identities still retiring), 147 stray bits taken at
        // acknowledgement (the store's, at revoke and release, are added by `iommu::stat`), 149 vectors leaked by fence timeouts
        146 | 147 | 149 => with_table(|t| {
            let c = t.vecs.counts();
            match which {
                146 => c.live,
                147 => c.strays,
                _ => c.leaked,
            }
        })
        .unwrap_or(0),
        // (ODV2) 371 placements the device worker made, 372 the ones it could not (asked again at the next first wait or acknowledgement)
        371 => words().map_or(0, |(_, r)| r.placements().0),
        372 => words().map_or(0, |(_, r)| r.placements().1),
        162 => NOTICES.load(Ordering::Relaxed),
        163 => NOTICES_FIRED.load(Ordering::Relaxed),
        _ => 0,
    }
}

/// Where source `s` is delivered: its Live identity as (interrupt file << 16) | identity (`debug_stat` 145). No lock.
pub fn route_of(s: u32) -> Option<u64> {
    let (ids, _) = words()?;
    at_get(s)
        .filter(|&p| matches!(ids.slot(p), Some(Slot::Live { .. })))
        .map(|p| (u64::from(p.hart) << 16) | u64::from(p.id))
}

const DOMAINCFG: u64 = 0x0000;
const SOURCECFG: u64 = 0x0004; // + 4 * (source - 1)
const SETIPNUM: u64 = 0x1cdc;
const SETIENUM: u64 = 0x1edc;
const CLRIENUM: u64 = 0x1fdc;
const TARGET: u64 = 0x3004; // + 4 * (source - 1)

/// domaincfg: interrupt enable (bit 8) and MSI delivery mode (bit 2).
const DOMAINCFG_IE_MSI: u32 = (1 << 8) | (1 << 2);
/// sourcecfg: level-sensitive, active high (what the RTC asserts).
const SM_LEVEL_HIGH: u32 = 6;
/// sourcecfg: edge-sensitive, rising edge (the IOMMU's wired interrupts on `virt`: the tree's trigger type 1).
const SM_EDGE_RISE: u32 = 4;

fn reg(off: u64) -> *mut u32 {
    let base = info().map_or(0, |i| i.aplic_base);
    (crate::kmem::direct_base() + base + off) as *mut u32
}

pub fn present() -> bool {
    PRESENT.load(Ordering::Relaxed)
}

/// Switch the supervisor APLIC the tree described on in MSI mode with every source in use level-high and masked, bring up this hart's
/// IMSIC and install the kernel's own sources. Does nothing without a message-signalled APLIC (`discover` found none) or on an APLIC
/// that cannot do MSI mode.
pub fn init() {
    let Some(aia) = info() else {
        return;
    };
    for &s in &aia.dropped {
        let _ = writeln!(
            crate::console::Console,
            "aia: source {s}, named by a device, is not one of the APLIC's {} sources: not used",
            aia.num_sources
        );
    }
    let kernel = || {
        kernel_sources().iter().filter(|k| {
            let ok = (1..=aia.num_sources).contains(&k.source) && !irq_allowed(k.source);
            if !ok {
                let _ = writeln!(
                    crate::console::Console,
                    "aia: kernel source {} is not a source of the APLIC or is one a process may take: not used",
                    k.source
                );
            }
            ok
        })
    };
    // SAFETY: the APLIC pages are direct-mapped device memory (`kmem::init`); these are its
    // documented registers: per-source configuration (level high, or rising edge for a kernel source the tree says is edge-triggered),
    // the enable-clear number register (masked until a route owns the source), then the domain config.
    unsafe {
        for (s, mode) in
            aia.sources.iter().map(|&s| (s, SM_LEVEL_HIGH)).chain(
                kernel().map(|k| (k.source, if k.edge { SM_EDGE_RISE } else { SM_LEVEL_HIGH })),
            )
        {
            write_volatile(reg(SOURCECFG + 4 * (u64::from(s) - 1)), mode);
            write_volatile(reg(CLRIENUM), s);
        }
        write_volatile(reg(DOMAINCFG), DOMAINCFG_IE_MSI);
        // DM is read-only 0 on an APLIC that cannot do MSI mode: then there is nothing to use.
        if read_volatile(reg(DOMAINCFG)) & (1 << 2) == 0 {
            return;
        }
    }
    init_hart();
    if this_file().is_none() {
        return; // (the boot hart is not in the IMSIC's list: no interrupt can reach it)
    }
    PRESENT.store(true, Ordering::SeqCst);
    // the kernel's own sources, on the boot hart (the only one running): moved when it goes offline, like any route
    crate::irq::off(|| {
        for s in kernel().map(|k| k.source) {
            if install_here(s, Route::Kernel(s)).is_ok() {
                aim_and_unmask(s);
            } else {
                let _ = writeln!(
                    crate::console::Console,
                    "aia: no identity for kernel source {s}"
                );
            }
        }
    });
}

/// The `siselect` number of the `eip` (pending) and `eie` (enable) register that holds identity `id`: on RV64 the even-numbered ones,
/// 64 identities each.
fn eip_reg(id: u32) -> usize {
    0x80 + 2 * (id as usize / 64)
}
fn eie_reg(id: u32) -> usize {
    0xC0 + 2 * (id as usize / 64)
}

/// Bring up this hart's IMSIC supervisor file: delivery on, every identity passes the threshold, every identity closed and not pending
/// but the inter-hart one (opened here: the only identity that has a route before anything asks), then supervisor external interrupts
/// on. Records which file is this hart's.
pub fn init_hart() {
    let Some(i) = info() else {
        return;
    };
    let hart_id = crate::percpu::this().hart_id.load(Ordering::Relaxed);
    let me = crate::percpu::this().index.load(Ordering::Relaxed);
    let file = i.hart_order.iter().position(|&h| h as usize == hart_id);
    // SAFETY: Ssaia CSRs of this hart, with interrupts off (boot, or a secondary before it enables them): select the IMSIC's
    // `eidelivery` (0x70) and write 1, its `eithreshold` (0x72) and write 0 (everything passes), then every `eip` and `eie` register
    // up to `num-ids` and clear them, set the inter-hart identity's enable bit, and finally sie.SEIE. These touch only this hart's
    // interrupt-file state.
    unsafe {
        asm!(
            "csrw 0x150, {sel_del}",
            "csrw 0x151, {one}",
            "csrw 0x150, {sel_thr}",
            "csrw 0x151, zero",
            sel_del = in(reg) 0x70usize,
            sel_thr = in(reg) 0x72usize,
            one = in(reg) 1usize,
        );
        for r in 0..=(i.num_ids as usize / 64) {
            asm!(
                "csrw 0x150, {eip}",
                "csrw 0x151, zero",
                "csrw 0x150, {eie}",
                "csrw 0x151, zero",
                eip = in(reg) 0x80 + 2 * r,
                eie = in(reg) 0xC0 + 2 * r,
            );
        }
        asm!(
            "csrw 0x150, {sel_eie}",
            "csrs 0x151, {ipi}",
            "csrs sie, {seie}",
            sel_eie = in(reg) eie_reg(IPI_ID),
            ipi = in(reg) 1usize << IPI_ID,
            seie = in(reg) 1usize << 9,
        );
    }
    if let (Some(f), Some(slot)) = (file, FILE_OF_HART.try_get(me)) {
        // SAFETY: as `work_flag`.
        if let Some(h) = unsafe { (&*core::ptr::addr_of!(HART_OF_FILE)).get(f) } {
            h.store(me, Ordering::Release);
        }
        slot.store(f, Ordering::Release);
    }
}

/// Open identity `id` of this hart's file: clear a stale pending bit (a message that reached it while it had no route: counted), then
/// set its enable bit. Interrupts off.
fn open_here(id: u32) {
    debug_assert!(!crate::irq::enabled());
    let bit = 1usize << (id % 64);
    let old: usize;
    // SAFETY: this hart's own `eip` and `eie` registers through `siselect`/`sireg`, with interrupts off so nothing changes `siselect`
    // in between; `csrrc` clears the pending bit and returns the old register, `csrs` sets the enable bit.
    unsafe {
        asm!(
            "csrw 0x150, {eip}",
            "csrrc {old}, 0x151, {bit}",
            "csrw 0x150, {eie}",
            "csrs 0x151, {bit}",
            eip = in(reg) eip_reg(id),
            eie = in(reg) eie_reg(id),
            bit = in(reg) bit,
            old = out(reg) old,
        );
    }
    if old & bit != 0 {
        no_route(this_file().unwrap_or(usize::MAX), id);
    }
}

/// Close identity `id` of this hart's file and read and clear its pending bit: whether a message was waiting on it. Interrupts off.
fn close_here(id: u32) -> bool {
    debug_assert!(!crate::irq::enabled());
    let bit = 1usize << (id % 64);
    let old: usize;
    // SAFETY: as `open_here`: clear the enable bit first (nothing more is taken on it), then take the pending bit.
    unsafe {
        asm!(
            "csrw 0x150, {eie}",
            "csrc 0x151, {bit}",
            "csrw 0x150, {eip}",
            "csrrc {old}, 0x151, {bit}",
            eip = in(reg) eip_reg(id),
            eie = in(reg) eie_reg(id),
            bit = in(reg) bit,
            old = out(reg) old,
        );
    }
    old & bit != 0
}

fn no_route(file: usize, id: u32) {
    NO_ROUTE.fetch_add(1, Ordering::Relaxed);
    if !NO_ROUTE_SAID.swap(true, Ordering::Relaxed) {
        let _ = writeln!(
            crate::console::Console,
            "aia: a message on identity {id} of interrupt file {file}, which has no route (debug_stat 140 counts them; said once)"
        );
    }
}

/// Ask the hart of interrupt file `file` to do its work there (open or retire identities): the flag, then the message.
fn ask(file: usize) {
    if let Some(f) = work_flag(file) {
        f.store(true, Ordering::SeqCst);
    }
    if let Some(h) = hart_of_file(file) {
        crate::smp::send_ipi(h, crate::percpu::IPI_IRQ);
    }
}

/// Has this hart's file work to do (identities to open or retire)? The trap path then calls `deliver`, which does it under the route table's lock.
pub fn has_work() -> bool {
    this_file()
        .and_then(work_flag)
        .is_some_and(|f| f.load(Ordering::Acquire))
}

/// Aim source `s` at identity `p` (the APLIC target word: hart index in bits 31:18, identity in bits 10:0), and make sure the write
/// reached the APLIC before anything that follows (a message to the old identity's hart telling it to retire it).
fn aim(s: u32, p: Place) {
    // SAFETY: the controller exists and `s` is one of its sources (allowed, or a kernel source, checked against `num-sources` at boot),
    // so the target register is inside its mapped window. Reading it back completes the write at the APLIC; the fence orders it before
    // later device writes.
    unsafe {
        let r = reg(TARGET + 4 * (u64::from(s) - 1));
        write_volatile(r, u32::from(p.hart) << 18 | u32::from(p.id));
        let _ = read_volatile(r);
        asm!("fence iorw, iorw");
    }
}

/// End source `s`'s route, if it has one: its identities are Retiring (the hart of each retires them). Under `AIA` and `IRQSRC(s)`.
fn end_route(t: &mut Table, s: u32) {
    let old = at_get(s);
    at_set(s, None);
    if let Some(p) = old {
        if let Ok(cancelled) = t.ids.end(p) {
            ask(usize::from(p.hart));
            if let Some(c) = cancelled {
                ask(usize::from(c.hart));
            }
        }
    }
}

/// The harts' files as `kcore::iovec` sees them (IOMMU7), under the table's lock with interrupts off.
pub struct KHarts;

impl Harts for KHarts {
    fn here(&self) -> Option<u16> {
        this_file().and_then(|f| u16::try_from(f).ok())
    }
    fn usable(&self, f: u16) -> bool {
        usable_file(f)
    }
    fn leaving(&self, f: u16) -> bool {
        leaving(f)
    }
    fn open_here(&mut self, id: u16) {
        open_here(u32::from(id));
    }
    fn ask(&mut self, f: u16) {
        ask(usize::from(f));
    }
    fn file_page(&self, f: u16) -> u64 {
        info().map_or(0, |i| i.imsic_base + u64::from(f) * 0x1000)
    }
}

/// Run `f` on the identities and the vector routes (IOMMU7), with this hart's files: under the table's lock (OSP7), interrupts off. `None`
/// without a controller.
#[track_caller]
pub fn with_irq<R>(f: impl FnOnce(&mut MsiIds, &mut Vectors, &mut dyn Harts) -> R) -> Option<R> {
    with_table(|t| f(&mut t.ids, &mut t.vecs, &mut KHarts))
}

/// Where vector route `v`'s entry sends its notices: (interrupt file << 16) | identity, or `None` while it is not fenced
/// (`debug_stat` 148). Under the table's lock.
pub fn vector_route_of(v: kcore::ipc::VectorRef) -> Option<u64> {
    with_table(|t| {
        t.vecs
            .named(v)
            .map(|p| (u64::from(p.hart) << 16) | u64::from(p.id))
    })
    .flatten()
}

/// Is file `f` one routes may go to: its hart is started and online (not draining, offline or starting, IOMMU-SPEC 8.5)?
fn usable_file(f: u16) -> bool {
    hart_of_file(usize::from(f)).is_some_and(|h| {
        h < crate::smp::started()
            && crate::percpu::hart(h).hart_state.load(Ordering::Acquire)
                == crate::percpu::HART_ONLINE
    })
}

/// Is the hart of file `f` going offline or offline (`hart_set_online`, IOMMU-SPEC 8.5)? No route is placed on such a hart: its routes
/// were moved off before it left the scheduler, and a thread still finishing a call there must not bring one back.
fn leaving(f: u16) -> bool {
    hart_of_file(usize::from(f)).is_some_and(|h| {
        h < crate::smp::started()
            && matches!(
                crate::percpu::hart(h).hart_state.load(Ordering::Acquire),
                crate::percpu::HART_DRAINING | crate::percpu::HART_OFFLINE
            )
    })
}

/// Take an identity on this hart for `route` of source `s` (ending any route `s` still has: a destroyed object's), open it here and
/// record it as `s`'s. The source is not aimed yet. On a hart that is `leaving`, the identity is taken on the online hart with the
/// fewest routes instead: that hart opens it, then aims and unmasks the source (`deliver`'s work), and until then the source stays
/// masked. `Err`: no free identity, or the IMSIC does not list this hart.
fn install_here(s: u32, route: Route) -> Result<(), abi::status::Status> {
    let file = this_file().ok_or(abi::status::Status::NoMemory)?;
    let hart = u16::try_from(file).map_err(|_| abi::status::Status::NoMemory)?;
    with_table(|t| {
        // (the identity first: when there is none, nothing has changed, the old route included)
        let p = if !leaving(hart) {
            let id = t
                .ids
                .alloc(hart, route)
                .ok_or(abi::status::Status::NoMemory)?;
            let p = Place { hart, id };
            open_here(u32::from(id));
            let _ = t.ids.opened(p);
            p
        } else {
            let p = t
                .ids
                .alloc_any(route, usable_file)
                .ok_or(abi::status::Status::NoMemory)?;
            ask(usize::from(p.hart));
            p
        };
        // a route the source still has (a destroyed object whose cleanup has not run yet) ends: masked first, so the source cannot
        // fire into its old identity once that is retired and given to someone else
        let _src = src_lock(s).map(|l| l.lock());
        if at_get(s).is_some() {
            disable(s);
            end_route(t, s);
        }
        at_set(s, Some(p));
        Ok(())
    })
    .unwrap_or(Err(abi::status::Status::NotSupported))
}

/// `interrupt_create`, first half: an identity on the calling hart for source `irq` (the caller checked it is allowed and that no live
/// object owns it). `NoMemory`: the calling hart's file has no free identity (or the IMSIC does not list it: such a hart is never
/// started, PL6). Then the object is made, and `enable` aims and unmasks the source, or `release` gives the identity back.
pub fn take(irq: u32) -> Result<(), abi::status::Status> {
    install_here(irq, Route::Wired(irq))
}

/// `interrupt_create`, second half: aim source `irq` at its identity on the calling hart and unmask it, only if `still` holds when looked at under the source's lock (ODV3 follow-up review, finding 3: `interrupt_create` asks whether the source's owner word
/// still names its object; a burial that ended the route and a newer creator's claim, which change the word, are then wholly before the look, or the burial's mask is
/// wholly after the unmask, as the burial's `release` takes the same lock).
pub fn enable_if(irq: u32, still: impl Fn() -> bool) {
    aim_and_unmask_if(irq, &still);
}

/// `interrupt_ack`: move the source's route to the acknowledging hart (if it is elsewhere, and this hart has a free identity: else it
/// stays where it is) and unmask it; a level that is still asserted fires again.
pub fn reenable(irq: u32) {
    #[cfg(feature = "fault-aia-no-unmask")]
    {
        let _ = irq;
        return; // negative control: an acknowledged source stays masked for good
    }
    #[cfg(not(feature = "fault-aia-no-unmask"))]
    {
        aim_and_unmask(irq);
        // (the source follows the acknowledging hart a little later: the device worker moves it, ODV2)
        if let (Some(here), Some(at)) = (this_file(), at_get(irq)) {
            if usize::from(at.hart) != here {
                request_source_move(irq, here);
            }
        }
    }
}

/// Ask the device worker to move source `irq` to file `file` (the acknowledging hart's): a request, made with no lock (ODV2).
fn request_source_move(irq: u32, file: usize) {
    if src_wants().is_some_and(|w| w.ask(irq as usize, file)) {
        crate::deferred::queue_device_unit();
    }
}

/// Are source moves asked and not made (the device worker's queue)?
pub fn source_moves_pending() -> bool {
    src_wants().is_some_and(|m| m.any())
}

/// The device worker's source moves (ODV2, at most `max`): each asked source whose route is Live on another file than the one asked for moves there, when that file's
/// hart is usable and has a free identity (a new identity there, Opening; its hart opens it and aims the source: the evacuation's path). Otherwise nothing: the next
/// acknowledgement from another hart asks again. Returns how many it looked at.
pub fn run_source_moves(max: usize) -> usize {
    let Some(wants) = src_wants() else { return 0 };
    let mut did = 0usize;
    while did < max {
        let Some((s, want)) = wants.take() else { break };
        did = did.saturating_add(1);
        let Ok(irq) = u32::try_from(s) else { continue };
        let Some(Ok(f)) = want.map(u16::try_from) else {
            continue; // (withdrawn: an explicit move came since)
        };
        with_table(|t| {
            let _src = src_lock(irq).map(|l| l.lock());
            let Some(at) = at_get(irq) else { return };
            // (the want is read again inside the section: `move_here` withdraws it under these same two locks, so an explicit move that came after
            // the take is the later word and this one does nothing)
            if !wants.still(s, usize::from(f)) {
                return;
            }
            if at.hart == f
                || !usable_file(f)
                || leaving(f)
                || !matches!(t.ids.slot(at), Some(Slot::Live { to: None, .. }))
                || t.ids.free_on(f) == 0
            {
                return;
            }
            if t.ids.move_to(at, f).is_some() {
                ask(usize::from(f));
            }
        });
    }
    did
}

/// Move wired source `irq`'s route to the calling hart (an acknowledgement, or `interrupt_deliver_here`: IOMMU-SPEC 8.5), and aim
/// the source there; its mask stays as it is. It stays where it is on its own hart, from a hart that is leaving, or when its
/// identity is not live; `NoMemory`, staying, when this hart has no free identity.
pub fn move_here(irq: u32) -> Result<(), abi::status::Status> {
    let Some(hart) = this_file().and_then(|f| u16::try_from(f).ok()) else {
        return Ok(());
    };
    with_table(|t| {
        let _src = src_lock(irq).map(|l| l.lock());
        let Some(at) = at_get(irq) else {
            return Ok(());
        };
        // (the route stays where it is, and a move under way with it, unless this call moves it: not on its own hart, not onto a hart
        // that is leaving (the evacuation chose where its routes go), not without a free identity here)
        if at.hart == hart || leaving(hart) || !matches!(t.ids.slot(at), Some(Slot::Live { .. })) {
            return Ok(());
        }
        if t.ids.free_on(hart) == 0 {
            return Err(abi::status::Status::NoMemory);
        }
        move_locked(t, irq, at, hart);
        // (this call is the later word: an earlier acknowledgement's request for another file is withdrawn, the worker finds no file)
        if let Some(w) = src_wants() {
            w.withdraw(irq as usize);
        }
        Ok(())
    })
    .unwrap_or(Ok(()))
}

/// Move wired source `irq`'s Live identity `at` to a new identity on this hart (`hart`), opened here, and aim the source at it. Under `AIA` and `IRQSRC(irq)`.
fn move_locked(t: &mut Table, irq: u32, at: Place, hart: u16) {
    // a move under way (a hart going offline asked another to open one) gives way to this one
    if let Some(Slot::Live { to: Some(next), .. }) = t.ids.slot(at) {
        if t.ids.end(next).is_ok() {
            ask(usize::from(next.hart));
        }
    }
    let Some(id) = t.ids.move_to(at, hart) else {
        return; // (refused: the source stays where it is)
    };
    let p = Place { hart, id };
    open_here(u32::from(id));
    let old = t.ids.opened(p).and_then(|o| o.retiring);
    at_set(irq, Some(p));
    aim(irq, p);
    if let Some(o) = old {
        ask(usize::from(o.hart));
    }
}

/// Aim source `irq` at its identity and unmask it.
fn aim_and_unmask(irq: u32) {
    aim_and_unmask_if(irq, &|| true);
}

/// [`aim_and_unmask`], with `still` looked at first under the source's lock (nothing done if it is false).
fn aim_and_unmask_if(irq: u32, still: &dyn Fn() -> bool) {
    // (no route, or one whose identity its hart has not opened yet, which aims and unmasks it when it does: the source stays masked)
    // (the look, the aim and the unmask in one section of the table's lock: a delivery calls this with no other lock since OSP7, and an `opened`, a
    // move or a `release` (whose mask and end are one section too) on another hart in between would otherwise be overwritten with the identity it
    // retires, or the source unmasked after its route ended, OSP7 review finding 4 and its re-review. The writes are MMIO and take no lock)
    // (an edge-triggered kernel source is not re-pended: `setipnum` latches an edge source whatever its line, so it would fire once
    // more for every time it was unmasked; an edge that came while it was masked is already pending)
    let repend = !kernel_edge(irq);
    let Some((ids, _)) = words() else { return };
    let Some(lock) = src_lock(irq) else { return };
    {
        let _src = lock.lock();
        if !still() {
            return;
        }
        let Some(p) = at_get(irq).filter(|&p| matches!(ids.slot(p), Some(Slot::Live { .. })))
        else {
            return;
        };
        aim(irq, p);
        // SAFETY: the controller exists (the caller found it in the tree) and `irq` is one of its sources (checked by the caller against the
        // allow list in user/trap.rs, or a kernel source), so the two registers are inside its mapped window. The set-pending and enable-set
        // number registers of the supervisor APLIC. Pending goes first: set while masked it is forwarded exactly once when the enable
        // follows (the reverse order could forward twice). Setting pending on a level source whose line is low is ignored by the hardware.
        unsafe {
            #[cfg(not(feature = "fault-aia-no-repend"))]
            if repend {
                write_volatile(reg(SETIPNUM), irq);
            }
            #[cfg(feature = "fault-aia-no-repend")]
            let _ = repend;
            write_volatile(reg(SETIENUM), irq);
        }
    }
}

/// A kernel source's handler left work behind: set it pending, so it is taken again once it is unmasked (an edge source's line
/// only pulses on a new event).
fn repend(irq: u32) {
    // SAFETY: `irq` is a kernel source of the controller the tree described (`kernel_sources`), so the set-pending number register
    // is inside its mapped window; writing a source number only sets that source pending.
    unsafe { write_volatile(reg(SETIPNUM), irq) };
}

/// The source `irq`'s object is gone (and no newer one owns it): mask it and end its route; the identity is retired by its hart.
pub fn release(irq: u32) {
    // (the mask and the end in one section of the table's lock, so that a delivery's `aim_and_unmask` comes wholly before or wholly after them)
    with_table(|t| {
        let _src = src_lock(irq).map(|l| l.lock());
        disable(irq);
        // (the mask reaches the APLIC before the identity's hart is told to retire it, as `aim` makes sure of a new target)
        // SAFETY: a fence orders this hart's device writes; it touches no memory.
        unsafe { asm!("fence iorw, iorw") };
        end_route(t, irq);
    });
}

/// `AIA` held by a call that takes a hart offline (OLF4, P34; SCHED-SMP-SPEC amendment 2026-12-08 (l)): every route placement takes `AIA`, so none lands
/// between `evacuate` and the hart's leaving the scheduler. Made by [`with_routes_held`] alone, so a holder of one holds the lock.
pub struct Routes<'a>(Option<&'a mut Table>);

/// Run `f` with `AIA` held (interrupts off for as long as the lock is).
#[track_caller]
pub fn with_routes_held<R>(f: impl FnOnce(&mut Routes<'_>) -> R) -> R {
    let _g = TABLE_LOCK.lock();
    // SAFETY: as in `with_table`: `TABLE_LOCK` is held, and the reference does not outlive the closure.
    let table = unsafe { (*core::ptr::addr_of_mut!(TABLE)).as_mut() };
    f(&mut Routes(table))
}

impl Routes<'_> {
    /// Hart `v` (`percpu` index) goes offline (IOMMU-SPEC 8.5): move every route on its file to the online hart with the fewest routes.
    /// All or nothing: `NoMemory`, with nothing changed, when the other harts have too few free identities (or there is no other online
    /// hart and `v` has routes). The harts the routes move to open them and aim the sources; `v` retires the old identities (an offline
    /// hart still takes its file's messages).
    pub fn evacuate(&mut self, v: usize) -> Result<(), abi::status::Status> {
        let Some(file) = FILE_OF_HART
            .try_get(v)
            .map(|a| a.load(Ordering::Acquire))
            .filter(|&f| f != usize::MAX)
        else {
            return Ok(()); // (no file: no routes)
        };
        let Ok(from) = u16::try_from(file) else {
            return Ok(());
        };
        let Some(t) = self.0.as_deref_mut() else {
            return Ok(()); // (no controller)
        };
        let Table { ids, vecs } = t;
        ids.evacuate(from, usable_file, |c| {
            // (a vector's route may owe a move now: the settle stack)
            vecs.note_evacuated(&c);
            match c {
                kcore::msiid::Evacuated::Cancelled { at: p, .. } => ask(usize::from(p.hart)),
                kcore::msiid::Evacuated::Moved { to, .. } => ask(usize::from(to.hart)),
                // (a new route not opened yet is placed again: the source's record follows it, and both harts have work)
                kcore::msiid::Evacuated::Replaced { route, from, to } => {
                    if let Route::Wired(s) | Route::Kernel(s) = route {
                        // (one source's lock at a time, never nested: ODV2)
                        let _src = src_lock(s).map(|l| l.lock());
                        if at_get(s) == Some(from) {
                            at_set(s, Some(to));
                        }
                    }
                    ask(usize::from(from.hart));
                    ask(usize::from(to.hart));
                }
            }
        })
        .map_err(|()| abi::status::Status::NoMemory)
    }
}

/// Mask source `irq`.
pub fn disable(irq: u32) {
    // SAFETY: the controller exists and `irq` was allowed (an Interrupt object or the allow list) or is a kernel source before this is
    // reached; the enable-clear number register of the supervisor APLIC is inside its mapped window and writing a source number only
    // masks that source.
    unsafe { write_volatile(reg(CLRIENUM), irq) };
}

/// Take every message waiting in this hart's IMSIC file (reading `stopei` claims one at a time, lowest identity first: the inter-hart
/// one before any device's) and hand each identity to `took`. No lock: the routes are looked up afterwards, under it (`deliver`).
pub fn claim(mut took: impl FnMut(u32)) {
    loop {
        let top: usize;
        // SAFETY: `csrrw stopei, x0` reads the top pending-and-enabled id and clears its
        // pending bit (the claim); it changes no other state.
        unsafe { asm!("csrrw {}, 0x15c, zero", out(reg) top) };
        let id = ((top >> 16) & 0x7ff) as u32;
        if id == 0 {
            return;
        }
        took(id);
    }
}

/// What a message on an identity of this hart's file is for.
enum Act {
    /// A wired source behind an interrupt object: mask it, then the object fires. The flag: the identity is Live but not the one the
    /// source is aimed at (a misroute: must not happen). A message on an identity the source moved away from is not one: it was on
    /// its way before the move.
    Wired(u32, bool),
    /// A source the kernel owns.
    Kernel(u32),
    /// A vector's identity (IOMMU7): the notice of 8.5 on its file.
    Vector,
    /// An identity whose route ended: dropped.
    Ended,
    /// Nobody's.
    NoRoute,
}

/// [`act`], with a vector's identity (found by its word) told apart first: no lock.
fn classify(p: Place) -> Act {
    match words()
        .and_then(|(ids, _)| ids.slot(p))
        .and_then(kcore::iovec::vector_n)
    {
        Some(_) => Act::Vector,
        None => act(p),
    }
}

/// What a message on identity `p` is for, from its word and the source's: no lock (ODV2).
fn act(p: Place) -> Act {
    let Some((ids, _)) = words() else {
        return Act::NoRoute;
    };
    match ids.slot(p) {
        Some(Slot::Live {
            route: Route::Wired(s),
            ..
        }) => {
            // (a move that completes between the two loads is no misroute: the identity is looked at again before it is counted)
            let wrong = at_get(s) != Some(p)
                && matches!(
                    ids.slot(p),
                    Some(Slot::Live {
                        route: Route::Wired(t),
                        ..
                    }) if t == s
                )
                && at_get(s) != Some(p);
            Act::Wired(s, wrong)
        }
        Some(Slot::Retiring {
            route: Route::Wired(s),
            moved: true,
        }) => Act::Wired(s, false),
        Some(Slot::Live {
            route: Route::Kernel(s),
            ..
        })
        | Some(Slot::Retiring {
            route: Route::Kernel(s),
            moved: true,
        }) => Act::Kernel(s),
        Some(
            Slot::Live {
                route: Route::Vector(_),
                ..
            }
            | Slot::Moved {
                route: Route::Vector(_),
                ..
            }
            | Slot::Retiring {
                route: Route::Vector(_),
                moved: true,
            },
        ) => Act::Vector,
        Some(Slot::Retiring { moved: false, .. }) => Act::Ended,
        // (vectors have no identity before IOMMU7; a Free or Opening identity takes no message)
        _ => Act::NoRoute,
    }
}

/// Deliver a message on identity `p` of this hart's file. Returns whether an interrupt object was signalled.
fn deliver_one(p: Place, fired: &mut impl FnMut(u32) -> bool) -> bool {
    // (a vector's identity is classified by its word: no lock of the route table, ODV2. `fault-aia-read-locked`, the negative control of
    // `interrupt_path_takes_no_global_lock`: the classification, of a vector's identity too, under the table's lock again)
    #[cfg(feature = "fault-aia-read-locked")]
    let a = with_table(|_| classify(p)).unwrap_or(Act::NoRoute);
    #[cfg(not(feature = "fault-aia-read-locked"))]
    let a = classify(p);
    match a {
        Act::Wired(s, misrouted) => {
            disable(s);
            let this = crate::percpu::this();
            TAKEN.fetch_add(1, Ordering::Relaxed);
            TOP_ID.fetch_max(u64::from(p.id), Ordering::Relaxed);
            if this.index.load(Ordering::Relaxed) != 0 {
                TAKEN_OFF_BOOT.fetch_add(1, Ordering::Relaxed);
            }
            if misrouted {
                MISROUTED.fetch_add(1, Ordering::Relaxed);
            }
            fired(s)
        }
        Act::Kernel(s) => {
            disable(s);
            // (a kernel source's handler reaches the user state: the IOMMU's fault queue raises DEVICE_FAULT through the object slots' view, one take of
            // the domain object's own lock, with no lock held here: ODV2)
            let more = kernel_sources()
                .iter()
                .find(|k| k.source == s)
                .is_some_and(|k| (k.handler)(s));
            if more {
                repend(s);
            }
            aim_and_unmask(s);
            false
        }
        Act::Vector => {
            TAKEN.fetch_add(1, Ordering::Relaxed);
            TOP_ID.fetch_max(u64::from(p.id), Ordering::Relaxed);
            if crate::percpu::this().index.load(Ordering::Relaxed) != 0 {
                TAKEN_OFF_BOOT.fetch_add(1, Ordering::Relaxed);
            }
            NOTICES.fetch_add(1, Ordering::Relaxed);
            // (a vector's notice reaches its object through the words and one take of the object's own lock, no `OBJ0` and no table lock: ODV2)
            let f = crate::iommu::vector_notice(p);
            if f {
                NOTICES_FIRED.fetch_add(1, Ordering::Relaxed);
            }
            f
        }
        Act::Ended => false,
        Act::NoRoute => {
            no_route(usize::from(p.hart), u32::from(p.id));
            false
        }
    }
}

/// Deliver the device messages a `claim` took on this hart (its `claimed` set, emptied here), then do this hart's work in its file (open the identities it was asked to
/// open and aim their sources; close, drain and free the ones it was asked to retire). Each device source is masked at the APLIC and
/// handed to `fired` (whether an interrupt object took it). Called with **no lock** (OSP7): each look at the table is a section of its own lock, let go
/// before a wired source's `fired` (which takes its interrupt object's `OBJ` alone, `user::irq_fired`); a kernel-owned source's handler and a vector's
/// notice take their own locks. Returns whether any object was signalled.
pub fn deliver(mut fired: impl FnMut(u32) -> bool) -> bool {
    let claimed = &crate::percpu::this().claimed;
    let Some((file, hart)) = this_file().and_then(|f| Some((f, u16::try_from(f).ok()?))) else {
        claimed.take(|_| {}); // (no file: nothing could have been claimed; the set is left empty all the same)
        return false;
    };
    let mut any = false;
    claimed.take(|id| {
        if id == IPI_ID {
            return;
        }
        if let Ok(id) = u16::try_from(id) {
            any |= deliver_one(Place { hart, id }, &mut fired);
        }
    });
    if work_flag(file).is_some_and(|f| f.swap(false, Ordering::AcqRel)) {
        // (a route change's second half, on the identity's own hart: counted on its own census path, not on the interrupt's, ODV2)
        let was = crate::census::enter_off(crate::census::path::ROUTE_WORK);
        any |= route_work(file, hart, &mut fired);
        crate::census::set_path_off(was);
    }
    any
}

/// The route work of file `file`, on its own hart: the identities its set names are opened (Opening) or closed, drained and retired (Retiring), one take of `AIA` each
/// for the second half (`opened`, `retired`). No scan: the writers set the identity in the file's set before they ask (`MsiIds`). P6 and P7 keep their tolerance:
/// `opened` answers `None` unless the slot is still Opening, and only this hart retires.
fn route_work(file: usize, hart: u16, fired: &mut impl FnMut(u32) -> bool) -> bool {
    let (Some(set), Some((ids, _))) = (work_ids(file), words()) else {
        return false;
    };
    let mut any = false;
    while let Some(i) = set.take_from(0) {
        let Ok(id) = u16::try_from(i) else { continue };
        let p = Place { hart, id };
        match ids.slot(p) {
            Some(Slot::Opening { route, .. }) => {
                open_here(u32::from(id));
                let fresh = with_table(|t| {
                    // (the source's lock from before the identity goes Live to after the aim: the old identity's retirement, the word and the aim are one section
                    // of it, so `aim_and_unmask` never sees the route between its old identity and its new one and leaves the source masked, ODV2 review)
                    let _src = match route {
                        Route::Wired(s) | Route::Kernel(s) => src_lock(s).map(|l| l.lock()),
                        _ => None,
                    };
                    let o = t.ids.opened(p)?;
                    if let Some(r) = o.retiring {
                        ask(usize::from(r.hart));
                    }
                    // (a vector a hart's evacuation moved here: its entry is rewritten and its old identity retired by the device worker, ODV1: queued
                    // here, under the table's lock, the wake owed until the lock is let go)
                    if o.held.is_some() {
                        crate::deferred::queue_device_unit();
                    }
                    let (Route::Wired(s) | Route::Kernel(s)) = o.route else {
                        return None;
                    };
                    at_set(s, Some(p));
                    aim(s, p);
                    // (a route that moved keeps its source's mask as it was; a new one, placed here by a leaving hart, is unmasked now)
                    o.retiring.is_none().then_some(s)
                })
                .flatten();
                if let Some(s) = fresh {
                    aim_and_unmask(s);
                }
            }
            Some(Slot::Retiring { moved, .. }) => {
                if close_here(u32::from(id)) {
                    // (a message found pending is the interrupt's work, counted as the interrupt's: a kernel source's handler takes what it takes on `device_interrupt`)
                    let back = crate::census::enter_off(crate::census::path::DEVICE);
                    any |= deliver_one(p, fired);
                    crate::census::set_path_off(back);
                }
                with_table(|t| {
                    // (a vector route's last identity: its charge is given back by the device worker, ODV1)
                    if let Some((Route::Vector(n), _)) = t.ids.retired(p) {
                        if t.vecs.retired(&t.ids, n) {
                            crate::deferred::queue_device_unit();
                        }
                    }
                });
                if moved {
                    MOVES.fetch_add(1, Ordering::Relaxed);
                }
            }
            _ => {}
        }
    }
    any
}
