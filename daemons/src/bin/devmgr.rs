//! `devmgr`: the device manager (S6c, S6-SPEC section 2; slice DM). It reads the device tree through the root resource, enumerates
//! bus 0 of the PCI host, and starts `blkd` for a client that asks for block device `index` (`OpenBlock`: the claimable
//! `virtio-blk-pci` functions in slot order, IOMMU10). Each device has its own driver, so two devices can be in use at once.
//!
//! **The block driver (IOMMU10; IOMMU-SPEC 4.1, 9, 10; OD164, OD166 point 2).** The manager is the supervisor: for each open it makes
//! the driver a job of its own (a child of the `Job` it was given), **claims the function for that job** exactly as `ClaimPci` does
//! (below: finite limits on the job, a new domain whose control handle it keeps, the DMA VMOs charged to the job, the vectors granted
//! and the MSI-X table programmed), turns bus mastering on and starts `blkd` in the job with the claim's handles and the claim as its
//! argument. It maps nothing into the domain: the driver maps its buffers itself. It watches the driver's process: when the driver
//! ends, however it ends (its client let go, it timed out on the device, it was killed), the claim is released at once (the
//! teardown below: bus mastering off, the device reset, a function-level reset where offered, **the domain destroyed**), and the
//! next open makes a new claim (a new domain, new grants) for a new driver. Until the manager acts the dead driver's mappings stay
//! with the domain and hold its buffers (IOMMU6): nothing is freed that the device may still reach. An open while a driver runs, or
//! while the function is claimed through `ClaimPci`, is `Busy`.
//!
//! Handles: `Resource` (the root resource), `BootImage` (to find `bin/blkd`), `Job` (the job it makes each driver's job under: MANAGE,
//! to make jobs in; the limits are set on each driver's own job), `ServiceDevmgr` (the channel it serves: `proto::devmgr`). It exits 0 when its last client closes its channel,
//! ending its drivers first (each killed and waited for; one that does not end is said on the console, and its claim is released
//! anyway: the destroyed domain leaves the device nothing to reach).
//!
//! **The network and entropy devices (IOMMU11; NET-SPEC amendment 2026-11-25).** They are PCI functions behind the IOMMU like the
//! disks; no DMA device of the system is on virtio-mmio any more, and the manager has no virtio-mmio code (the real-time clock, which
//! does no DMA, is the one device it hands out as a page of device memory). `ClaimNet` is the claim of the network **supervisor**
//! (`netsup`): the claim below for the job it names, the three DMA VMOs charged to that job, and handles fit for a supervisor (the
//! domain's control handle, interrupts it can duplicate for its driver); after a driver's death `ReclaimNet` tears that claim down
//! and claims the function afresh for the same job (a new domain, new grants, no new DMA VMO: the pools are the supervisor's).
//! `ClaimRng` is the entropy driver's own claim (`rngd`), exactly `ClaimPci`'s. The manager stays their supervisor for what only
//! it can do (configuration space: MSI-X, bus mastering, the reset), and releases each claim when its connection closes.
//!
//! **PCI (IOMMU8; IOMMU-SPEC sections 9 and 10).** The manager enumerates bus 0 of the ECAM host the device tree names (`resource_dtb`, `kcore::iommutree`), with `pcicore` for
//! every byte it reads: it sizes and assigns every function's memory BARs in the host's 32-bit window (no firmware does it on
//! QEMU `virt`), turns memory decoding on, **disables INTx in every function's command register** and leaves bus mastering off.
//! It never hands out configuration space. It maps each function's MSI-X table BAR (and pending-bit BAR) privately. It prints one
//! line per function, `## devmgr: pci <bb:dd.f> <vendor>:<device> class=<cccccc> <claimable msix=<entries>[ table-with-registers] |
//! not-claimable <why> | refused <why>>`, then `## devmgr: pci functions=<n>`, which the boot script checks against the devices it
//! put on the command line (`table-with-registers`: the MSI-X table or its pending bits share the BAR the driver is handed, so the
//! manager cannot keep them from the driver; the IOMMU confines the device either way, IOMMU-SPEC 9).
//!
//! **The class plan** (`pcicore::claim`, a table in the source): block, the configuration change and one queue; network, the
//! configuration change, receive and transmit; entropy, its one queue. Entry 0 of the MSI-X table is the configuration change and
//! entry `n + 1` queue `n`; a function whose table is smaller than its class needs is not claimable, and says so.
//!
//! **The order of bring-up and teardown** (IOMMU-SPEC 9 and 10; the kernel does not rely on it, IOMMU6 and IOMMU7 order the safe part
//! themselves; it keeps the fault log quiet). Up: the driver job's limits, the domain, the DMA VMOs, the vector grants, the MSI-X
//! table programmed and MSI-X enabled, the driver's handles, bus mastering last; the driver then maps and starts. Down: MSI-X
//! function mask and disable, bus mastering off, the device reset (and a function-level reset where offered), the domain destroyed
//! (vectors revoked and mappings removed by the kernel), the interrupt handles closed.
//!
//! **The claim**, in the specification's order, each step a precondition of the next (`ClaimPci`, which carries the driver's job):
//! 1. refuse, loudly, a function without MSI-X (8.6), a virtio function that does not offer `VIRTIO_F_ACCESS_PLATFORM` (15.1 L1),
//!    one whose configuration space `pcicore` refused, one of a class this manager has no plan for, or one whose MSI-X table is
//!    smaller than its class needs; bus mastering stays off; and refuse (`Busy`) a function already claimed, or a driver job that
//!    already holds a claim (one function per job);
//! 2. reset the device (10.4: it may have been left running; loud if it does not complete), set **finite limits of both kinds** on
//!    the driver's job (the I/O limits of the job's limits record: the pages of the class's DMA VMOs with a small margin, and exactly the class's vectors;
//!    hierarchical, so a job the driver makes is bound by them), then `iodomain_create` for the function's requester id, naming
//!    that job;
//! 3. create the driver's DMA VMOs (`vmo_create_dma_in`, charged to the driver's job);
//! 4. grant the class's vectors (`iodomain_grant_vector`, with the control handle), and program the MSI-X table with the pairs the
//!    kernel returned with the function masked, every other entry masked and cleared, INTx disabled, MSI-X enabled
//!    (`pcicore::msix_enable`); a claim gets every vector of its class or fails whole, with a loud line
//!    (`## devmgr: pci <bb:dd.f> claim failed <what>`), never a shared vector;
//! 5. hand the driver its authority: a VMO over the BAR with the virtio structures, its **duplicate of the domain handle with
//!    IO_MAP and IO_UNMAP only** (and TRANSFER), its DMA VMOs, and a duplicate of each interrupt handle that can wait and
//!    acknowledge only (and TRANSFER); no I/O address travels (the driver maps its buffers itself);
//! 6. **bus mastering last**, once the reply is sent; then a second message (`txid | Ok`) tells the driver it may start the device.
//!
//! The manager keeps the domain's control handle and its own interrupt handles, and maps nothing into the domain.
//!
//! **Teardown** when the claimant's connection closes (its driver exited or was killed: 10.1, 10.2): MSI-X masked and disabled and
//! the table cleared, bus mastering off, the device reset (virtio status 0, read back) and a function-level reset where the
//! function advertises one (waited for, and the BARs programmed again), then `iodomain_destroy`, which revokes every vector and
//! removes every mapping the driver made, and the manager's interrupt handles are closed. A reset that does not complete, or a
//! domain that cannot be destroyed, is said on the console (`## devmgr: pci <bb:dd.f> reset failed <what>`, `## devmgr: pci
//! <bb:dd.f> teardown failed <what>`), never passed over. Nothing is kept for the next driver: a re-claim makes a new domain and
//! grants afresh (10.4, OD166 point 2). None of this is a safety property (the kernel's ordering is, IOMMU-SPEC 6.3, 10.6); it
//! keeps the device working and the fault log quiet.
#![no_std]
#![no_main]

use core::fmt::Write;
use falloc::{FVec, NoMemory, OrAbort, Reserved};
use kshared::fdt::TreeNode;
use proto::devmgr::{self, Status};
use proto::startup::{Role, Startup, StartupError};
use rt::abi::rights::{DomainRights, Rights, VmoRights};
use rt::abi::signals;
use rt::service::{self, Core, Req, Service};
use rt::startup::{self, EXIT_BAD_STARTUP, EXIT_NO_STARTUP};
use rt::sys;

const PF_R: u64 = 1;
const PF_RW: u64 = 3;
/// Where the device tree is mapped in this process (while it is read).
const DTB_VA: u64 = 0x300_0000;
fn read_dtb(res: u64, me: u64) -> Option<FVec<u8>> {
    let r = sys::resource_dtb(res);
    if r.status != 0 {
        return None;
    }
    let (vmo, len) = (r.a1 as u64, r.a2);
    let ok =
        sys::process_map(me, vmo, DTB_VA, 0, (len as u64).div_ceil(4096) * 4096, PF_R).status == 0;
    sys::handle_close(vmo);
    if !ok {
        return None;
    }
    // SAFETY: DTB_VA was just mapped read-only for `len` bytes (rounded up to pages).
    let blob =
        FVec::try_from_slice(unsafe { core::slice::from_raw_parts(DTB_VA as *const u8, len) })
            .or_abort("the device tree");
    sys::process_unmap(me, DTB_VA);
    Some(blob)
}

// ---- PCI (IOMMU8) ---------------------------------------------------------------------------------------------------------------

use pcicore::{Assignment, Bdf, Function};
use virtio::Transport;

/// Where bus 0's ECAM pages are mapped in this process (32 devices of 8 functions, a page each).
const ECAM_VA: u64 = 0x700_0000;
const BUS0_BYTES: u64 =
    pcicore::DEVICES as u64 * pcicore::FUNCTIONS as u64 * pcicore::ECAM_FUNCTION_BYTES;
/// Where the BARs with virtio structures are mapped (for reading the features and for the reset), upwards.
const PCI_BAR_VA: u64 = 0x800_0000;
/// How long a virtio reset may take to read back 0 (ms).
const RESET_MS: u64 = 1000;

fn cfg_rd32(va: u64, off: u16) -> u32 {
    // SAFETY: `va` is a function's 4 KiB ECAM page inside the bus-0 window mapped at ECAM_VA; `off` is below 0x100 and aligned.
    unsafe { core::ptr::read_volatile((va + u64::from(off & 0xffc)) as *const u32) }
}
fn cfg_wr32(va: u64, off: u16, v: u32) {
    // SAFETY: as `cfg_rd32`.
    unsafe { core::ptr::write_volatile((va + u64::from(off & 0xffc)) as *mut u32, v) }
}
fn cfg_rd16(va: u64, off: u16) -> u16 {
    // SAFETY: as `cfg_rd32`, a 16-bit register (aligned to 2).
    unsafe { core::ptr::read_volatile((va + u64::from(off & 0xffe)) as *const u16) }
}
fn cfg_wr16(va: u64, off: u16, v: u16) {
    // SAFETY: as `cfg_rd16`.
    unsafe { core::ptr::write_volatile((va + u64::from(off & 0xffe)) as *mut u16, v) }
}
fn cfg_wr8(va: u64, off: u16, v: u8) {
    // SAFETY: as `cfg_rd32`, one byte.
    unsafe { core::ptr::write_volatile((va + u64::from(off & 0xfff)) as *mut u8, v) }
}

/// A copy of a function's conventional configuration space, read a doubleword at a time.
fn read_cfg(va: u64) -> [u8; pcicore::CFG_BYTES] {
    let mut cfg = [0u8; pcicore::CFG_BYTES];
    for (i, w) in cfg.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        *w = cfg_rd32(va, (4 * i) as u16).to_le_bytes();
    }
    cfg
}

/// A BAR mapped in this process (its address and its span): the virtio structures' registers, for `virtio::PciTransport`. An
/// access that would not lie wholly inside the span, or is not aligned to its width, is not made (a read gives all ones).
struct BarRegs {
    va: u64,
    span: u64,
}

impl BarRegs {
    /// The address of the `width`-byte register at `off`, if it is aligned and inside the mapping.
    fn at(&self, off: u64, width: u64) -> Option<u64> {
        (off.is_multiple_of(width) && off.checked_add(width)? <= self.span).then_some(self.va + off)
    }
}

impl virtio::Regs for BarRegs {
    fn read8(&self, off: u64) -> u8 {
        // SAFETY: `va` maps the whole BAR (`span` bytes) read-write in this process for as long as the manager runs, and `at` gives an
        // address only when the access lies inside it and is aligned.
        self.at(off, 1).map_or(u8::MAX, |a| unsafe {
            core::ptr::read_volatile(a as *const u8)
        })
    }
    fn read16(&self, off: u64) -> u16 {
        // SAFETY: as `read8`.
        self.at(off, 2).map_or(u16::MAX, |a| unsafe {
            core::ptr::read_volatile(a as *const u16)
        })
    }
    fn read32(&self, off: u64) -> u32 {
        // SAFETY: as `read8`.
        self.at(off, 4).map_or(u32::MAX, |a| unsafe {
            core::ptr::read_volatile(a as *const u32)
        })
    }
    fn write8(&mut self, off: u64, v: u8) {
        if let Some(a) = self.at(off, 1) {
            // SAFETY: as `read8`.
            unsafe { core::ptr::write_volatile(a as *mut u8, v) }
        }
    }
    fn write16(&mut self, off: u64, v: u16) {
        if let Some(a) = self.at(off, 2) {
            // SAFETY: as `read8`.
            unsafe { core::ptr::write_volatile(a as *mut u16, v) }
        }
    }
    fn write32(&mut self, off: u64, v: u32) {
        if let Some(a) = self.at(off, 4) {
            // SAFETY: as `read8`.
            unsafe { core::ptr::write_volatile(a as *mut u32, v) }
        }
    }
}

/// A live claim: the claimant's connection, the driver's job (its koid: one function per job), and what the manager keeps of it:
/// the domain's control handle (destroy, grant, faults) and its own interrupt handles (the DMA VMOs went to the driver).
struct PciClaimed {
    owner: Owner,
    job: u64,
    claim: pcicore::claim::Claim,
}

/// Who holds a claim: a `ClaimPci` client (its connection; the claim ends when it closes), or a driver the manager started for
/// `OpenBlock` (its process, watched on the port, and its job; the claim ends when the process does).
enum Owner {
    Conn(u64),
    Driver { process: u64, job: u64 },
}

/// Who a claim's handles are for (IOMMU-SPEC 4.1, 9; IOMMU11): the **driver** itself (`ClaimPci`, `ClaimRng`, `OpenBlock`'s
/// `blkd`) gets a domain handle that maps and unmaps only, and interrupts it can wait on and acknowledge; a **supervisor** that starts
/// its own driver (`ClaimNet`: `netsup`) gets the domain's control (map, unmap, destroy, its faults; never a grant, which stays here
/// with the MSI-X table) and interrupts it can duplicate for its driver.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Claimant {
    Driver,
    Supervisor,
}

impl Claimant {
    fn domain_rights(self) -> Rights {
        let driver = DomainRights::IO_MAP
            .rights()
            .union(DomainRights::IO_UNMAP.rights())
            .union(Rights::TRANSFER);
        match self {
            Claimant::Driver => driver,
            Claimant::Supervisor => driver
                .union(DomainRights::IO_DESTROY.rights())
                .union(Rights::WAIT)
                .union(Rights::INSPECT)
                .union(Rights::DUPLICATE),
        }
    }
    fn irq_rights(self) -> Rights {
        let driver = Rights::WAIT.union(Rights::MANAGE).union(Rights::TRANSFER);
        match self {
            Claimant::Driver => driver,
            Claimant::Supervisor => driver.union(Rights::DUPLICATE),
        }
    }
}

/// The claims made by a device class's index rather than a requester id (IOMMU11).
#[derive(Clone, Copy, PartialEq, Eq)]
enum ByClass {
    ClaimNet,
    ClaimRng,
    ReclaimNet,
}

/// The status a reply that could not be built is answered with.
fn status_of(e: devmgr::EncodeError) -> Status {
    match e {
        devmgr::EncodeError::NoMemory => Status::NoMemory,
        devmgr::EncodeError::Invalid => Status::Failed,
    }
}

/// The port key of the driver of function `i` (top bit set: the runtime's connection keys count up from 1).
const DRIVER_KEY: u64 = 1 << 63;

/// The kernel calls of a claim (`pcicore::claim::Kernel`), for one function and one driver job.
struct SysKernel {
    res: u64,
    rid: u16,
    job: u64,
    /// A call was refused for room (the job's quota, the machine's memory): the claim is answered `NoMemory`, so that a supervisor can tell it
    /// from a device that does not work.
    short: bool,
}

impl SysKernel {
    /// `r`, noting a refusal for room.
    fn seen(&mut self, r: rt::Ret) -> rt::Ret {
        self.short |= short_of_room(r.status);
        r
    }
}

fn short_of_room(status: i32) -> bool {
    status == rt::abi::status::Status::NoMemory.code()
        || status == rt::abi::status::Status::Quota.code()
}

impl pcicore::claim::Kernel for SysKernel {
    fn set_io_limits(&mut self, pages: u64, vectors: u64) -> bool {
        // (the record replaces ALL of the job's own limits (the claim sets the driver job's limits; the job is the claimant's own, which could set them itself, and
        // the ancestors' limits still bound it): the claimed driver job is made for the driver and is documented to carry no limits of its own)
        let r = sys::job_set_limits_with(
            self.job,
            &sys::JobLimits::new(sys::NO_LIMITS).with_io(pages, vectors),
        );
        self.seen(r).status == 0
    }
    fn domain_create(&mut self) -> Option<u64> {
        let r = sys::iodomain_create(self.res, u64::from(self.rid), self.job);
        let r = self.seen(r);
        (r.status == 0).then_some(r.a1 as u64)
    }
    fn dma_create(&mut self, pages: u32) -> Option<u64> {
        let r = sys::vmo_create_dma_in(self.res, u64::from(pages), self.job);
        let r = self.seen(r);
        (r.status == 0).then_some(r.a1 as u64)
    }
    fn grant(&mut self, domain: u64, index: u16) -> Option<(u64, u64)> {
        let r = sys::iodomain_grant_vector(domain, u64::from(index));
        let r = self.seen(r);
        (r.status == 0).then_some((r.a1 as u64, r.a2 as u64))
    }
    fn domain_destroy(&mut self, domain: u64) -> bool {
        sys::iodomain_destroy(domain).status == 0
    }
    fn close(&mut self, h: u64) {
        sys::handle_close(h);
    }
}

/// The answer to a call the kernel refused with `status`.
fn failed_or_short(status: i32) -> Status {
    if short_of_room(status) {
        Status::NoMemory
    } else {
        Status::Failed
    }
}

/// A BAR mapped in this process: (its register index, where, its span).
type MappedBar = (u8, u64, u64);

/// The function's configuration page and its mapped BARs, for `pcicore`'s MSI-X sequence. A BAR access outside a mapping, or not
/// aligned, is not made (a read gives all ones): `pcicore` checks the table against the BAR's size first, so this is a backstop.
struct DevAccess<'a> {
    cfg: u64,
    maps: &'a [MappedBar],
}

impl DevAccess<'_> {
    fn at(&self, bar: u8, off: u64) -> Option<u64> {
        let &(_, va, span) = self.maps.iter().find(|m| m.0 == bar)?;
        (off.is_multiple_of(4) && off.checked_add(4)? <= span).then_some(va + off)
    }
}

impl pcicore::MsixAccess for DevAccess<'_> {
    fn cfg_read16(&mut self, off: u16) -> u16 {
        cfg_rd16(self.cfg, off)
    }
    fn cfg_write16(&mut self, off: u16, v: u16) {
        cfg_wr16(self.cfg, off, v)
    }
    fn bar_read32(&mut self, bar: u8, off: u64) -> u32 {
        // SAFETY: `at` gives an address only inside a BAR this process mapped read-write for as long as the manager runs, aligned.
        self.at(bar, off).map_or(u32::MAX, |a| unsafe {
            core::ptr::read_volatile(a as *const u32)
        })
    }
    fn bar_write32(&mut self, bar: u8, off: u64, v: u32) {
        if let Some(a) = self.at(bar, off) {
            // SAFETY: as `bar_read32`.
            unsafe { core::ptr::write_volatile(a as *mut u32, v) }
        }
    }
}

/// One enumerated function.
struct PciDev {
    bdf: Bdf,
    vendor: u16,
    device: u16,
    class: u32,
    /// The ECAM page of the function, mapped here.
    cfg: u64,
    /// What `pcicore` made of it, or why it was refused.
    desc: Result<Function, pcicore::Error>,
    bars: FVec<Assignment>,
    /// For a virtio function: its virtio BAR mapped here (address, span), and whether it offers ACCESS_PLATFORM.
    regs: Option<(u64, u64)>,
    access_platform: bool,
    /// The BARs mapped here: the virtio structures', the MSI-X table's and the pending bits' (each once).
    maps: FVec<MappedBar>,
    claim: Option<PciClaimed>,
    /// A re-claim released the old claim and could not make the new one: the connection (and job koid) that may ask `ReclaimNet` again (FA9).
    lapsed: Option<(u64, u64)>,
}

/// Why a function is not claimable.
enum Why {
    Text(&'static str),
    Table {
        entries: u16,
        class: &'static str,
        needs: u16,
    },
}

impl core::fmt::Display for Why {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Why::Text(t) => f.write_str(t),
            Why::Table {
                entries,
                class,
                needs,
            } => write!(
                f,
                "MSI-X table of {entries} entries, the {class} class needs {needs}"
            ),
        }
    }
}

impl PciDev {
    /// The plan of the driver class of this function, or why it is not claimable.
    fn plan(&self) -> Result<&'static pcicore::claim::Plan, Why> {
        let f = self
            .desc
            .as_ref()
            .map_err(|_| Why::Text("its configuration space was refused"))?;
        let Some(m) = f.msix else {
            return Err(Why::Text("no MSI-X capability"));
        };
        let Some((id, _)) = f.virtio else {
            return Err(Why::Text("no driver class"));
        };
        if self.regs.is_none() || !self.access_platform {
            return Err(Why::Text("no VIRTIO_F_ACCESS_PLATFORM"));
        }
        let plan = pcicore::claim::for_virtio(id).ok_or(Why::Text("no driver class"))?;
        if m.table_size < plan.table_needed() {
            return Err(Why::Table {
                entries: m.table_size,
                class: plan.class,
                needs: plan.table_needed(),
            });
        }
        if !self.maps.iter().any(|b| b.0 == m.table_bar) {
            return Err(Why::Text("its MSI-X table could not be mapped"));
        }
        Ok(plan)
    }

    fn flags(&self) -> u16 {
        let mut fl = 0;
        if self.plan().is_ok() {
            fl |= devmgr::PCI_CLAIMABLE;
        }
        match &self.desc {
            Ok(f) => {
                if f.msix.is_some() {
                    fl |= devmgr::PCI_MSIX;
                }
                if f.virtio.is_some() {
                    fl |= devmgr::PCI_VIRTIO;
                }
            }
            Err(_) => fl |= devmgr::PCI_REFUSED,
        }
        if self.access_platform {
            fl |= devmgr::PCI_ACCESS_PLATFORM;
        }
        if self.claim.is_some() {
            fl |= devmgr::PCI_CLAIMED;
        }
        fl
    }

    /// The virtio BAR's assignment.
    fn virtio_bar(&self) -> Option<&Assignment> {
        let (_, l) = self.desc.as_ref().ok()?.virtio?;
        self.bars.iter().find(|a| a.index == l.bar)
    }

    /// Write the BARs and the command register of an enumerated, unclaimed function (also after a function-level reset).
    fn program(&self) {
        let cmd = cfg_rd16(self.cfg, pcicore::reg::COMMAND);
        cfg_wr16(
            self.cfg,
            pcicore::reg::COMMAND,
            pcicore::command_for_sizing(cmd),
        );
        for a in &self.bars {
            for (off, v) in pcicore::bar_writes(a) {
                cfg_wr32(self.cfg, off, v);
            }
        }
        let cmd = if self.desc.is_ok() {
            pcicore::command_enabled(cmd)
        } else {
            pcicore::command::INTX_DISABLE
        };
        cfg_wr16(self.cfg, pcicore::reg::COMMAND, cmd);
    }

    fn transport(&self) -> Option<virtio::PciTransport<BarRegs>> {
        let (_, l) = self.desc.as_ref().ok()?.virtio?;
        Some(virtio::PciTransport::new(
            BarRegs {
                va: self.regs?.0,
                span: self.regs?.1,
            },
            virtio::PciLocations {
                common: l.common.offset,
                notify: l.notify.offset,
                notify_len: l.notify.len,
                notify_multiplier: l.notify_multiplier,
                isr: l.isr.offset,
                device: l.device.map(|d| (d.offset, d.len)),
            },
        ))
    }
}

fn virtio_reset(t: &mut virtio::PciTransport<BarRegs>) -> Result<(), virtio::Error> {
    let until = sys::clock_get() + RESET_MS;
    t.reset(&mut || {
        sys::thread_yield();
        sys::clock_get() < until
    })
}

/// Bus 0 of the ECAM host, enumerated.
struct Pci {
    devs: FVec<PciDev>,
    /// An event nothing signals: `sleep` waits on it until a deadline.
    nap: u64,
    /// The service's port, where the drivers' processes are watched (`DRIVER_KEY`).
    port: u64,
    /// A wait on `nap` failed (WN7): the manager ends, the orderly way.
    wait_failed: bool,
}

/// The exit code for a wait that failed (WN7).
const EXIT_WAIT: i32 = 9;

/// A timed wait on an event nobody signals. `false`: the wait failed (said here), a defect; what is under way is finished without the pause (every
/// loop it paces has its own time limit) and the manager ends ([`Service::tick`]), the drivers first.
fn sleep(nap: u64, ms: u64) -> bool {
    let w = sys::object_wait(nap, 1 << 24, sys::clock_get() + ms);
    let failed = supervise::wait::woken(w.status).err();
    if let Some(status) = failed {
        rt::println!("devmgr: a wait failed: status {status}");
    }
    failed.is_none()
}

/// Enumerate bus 0 (see the header comment). `None` if the tree names no PCI host or its windows cannot be mapped.
fn pci_enumerate(res: u64, me: u64, tree: &kshared::fdt::Fdt<'_>) -> Option<Pci> {
    // (a tree with no IOMMU names no host to use; no memory to read it ends the manager at its start, as below)
    let discovered = match kshared::iommutree::discover(tree) {
        Err(kshared::iommutree::Absent::NoMemory) => {
            Err(NoMemory).or_abort("the device tree's PCI hosts")
        }
        r => r.ok()?,
    };
    let host = discovered.pci.first()?;
    let window = host
        .memory
        .iter()
        .copied()
        .find(|&(base, len)| base.checked_add(len).is_some_and(|e| e <= 1 << 32))?;
    if host.ecam.1 < BUS0_BYTES {
        return None;
    }
    let ecam = sys::vmo_create_physical(res, host.ecam.0, BUS0_BYTES);
    if ecam.status != 0 {
        return None;
    }
    let ecam = ecam.a1 as u64;
    let mapped = sys::process_map(me, ecam, ECAM_VA, 0, BUS0_BYTES, PF_RW).status == 0;
    sys::handle_close(ecam);
    if !mapped {
        return None;
    }
    let nap = sys::event_create();
    if nap.status != 0 {
        return None;
    }
    let mut devs: FVec<PciDev> = FVec::new();
    for dev in 0..pcicore::DEVICES {
        for func in 0..pcicore::FUNCTIONS {
            let Some(bdf) = Bdf::new(0, dev, func) else {
                continue;
            };
            let va = ECAM_VA + bdf.ecam_offset();
            let cfg = read_cfg(va);
            let Ok(Some(h)) = pcicore::header(&cfg) else {
                if func == 0 {
                    break; // no device here: no other function either
                }
                continue;
            };
            // size the BARs with decoding off (a type-0 header only: a bridge is listed and never configured)
            cfg_wr16(
                va,
                pcicore::reg::COMMAND,
                pcicore::command_for_sizing(h.command),
            );
            let mut masks = [0u32; 6];
            if h.header_type == 0 {
                for (i, m) in masks.iter_mut().enumerate() {
                    let off = pcicore::reg::BAR0 + 4 * i as u16;
                    let orig = cfg_rd32(va, off);
                    cfg_wr32(va, off, pcicore::SIZING_VALUE);
                    *m = cfg_rd32(va, off);
                    cfg_wr32(va, off, orig);
                }
            }
            let desc = whole(pcicore::describe(bdf, &cfg, &masks))
                .and_then(|f| f.ok_or(pcicore::Error::Short));
            // (all of the enumeration's room is taken here, at the manager's start: a function has at most three BARs mapped)
            devs.try_reserve(1).or_abort("the list of functions");
            let maps = FVec::try_with_capacity(MAPS).or_abort("a function's mapped BARs");
            devs.try_push(PciDev {
                bdf,
                vendor: h.vendor,
                device: h.device,
                class: h.class,
                cfg: va,
                desc,
                bars: FVec::new(),
                regs: None,
                access_platform: false,
                maps,
                claim: None,
                lapsed: None,
            })
            .reserved();
            if func == 0 && !h.multifunction {
                break;
            }
        }
    }
    // one assignment for the whole bus (largest first, deterministic: the suite's hand-driven tests compute the same one)
    let all: FVec<(Bdf, pcicore::Bar)> = FVec::try_collect(
        devs.iter()
            .filter_map(|d| d.desc.as_ref().ok())
            .flat_map(|f| f.bars.iter().map(move |b| (f.bdf, *b))),
    )
    .or_abort("the bus's BARs");
    match whole(pcicore::assign(window, &all)) {
        Ok(assigned) => {
            for d in &mut devs {
                d.bars = FVec::try_collect(assigned.iter().filter(|a| a.bdf == d.bdf).copied())
                    .or_abort("a function's BARs");
            }
        }
        Err(e) => {
            for d in &mut devs {
                if d.desc.is_ok() {
                    d.desc = Err(e);
                }
            }
        }
    }
    let mut next_va = PCI_BAR_VA;
    for d in &mut devs {
        d.program();
        // the BARs this manager touches, mapped here: the MSI-X table's and the pending bits' (kept from every driver where they
        // have a BAR of their own), and a virtio function's structures
        let Ok(f) = &d.desc else {
            continue;
        };
        let want = [
            f.virtio.map(|(_, l)| l.bar),
            f.msix.map(|m| m.table_bar),
            f.msix.map(|m| m.pba_bar),
        ];
        for idx in want.into_iter().flatten() {
            if d.maps.iter().any(|m| m.0 == idx) {
                continue;
            }
            let Some(&bar) = d.bars.iter().find(|a| a.index == idx) else {
                continue;
            };
            let vmo = sys::vmo_create_physical(res, bar.addr, bar.span);
            if vmo.status != 0 {
                continue;
            }
            let vmo = vmo.a1 as u64;
            let ok = sys::process_map(me, vmo, next_va, 0, bar.span, PF_RW).status == 0;
            sys::handle_close(vmo);
            if ok {
                d.maps.try_push((idx, next_va, bar.span)).reserved();
                next_va += bar.span;
            }
        }
        // a virtio function: ask whether it offers ACCESS_PLATFORM (reset, acknowledge, read the features, reset again: nothing
        // is accepted and the device never runs)
        let Some(&bar) = d.virtio_bar() else {
            continue;
        };
        let Some(&(_, va, span)) = d.maps.iter().find(|m| m.0 == bar.index) else {
            continue;
        };
        d.regs = Some((va, span));
        if let Some(mut t) = d.transport() {
            if virtio_reset(&mut t).is_ok() {
                t.set_status(virtio::status::ACKNOWLEDGE);
                t.set_status(virtio::status::ACKNOWLEDGE | virtio::status::DRIVER);
                d.access_platform = t.device_features() & virtio::feature::ACCESS_PLATFORM != 0;
            }
            if virtio_reset(&mut t).is_err() {
                d.access_platform = false;
                print_reset_failed(d.bdf, "virtio status did not read back 0");
            }
        }
    }
    for d in &devs {
        // (a line is put together on the stack: nothing that is printed asks for memory)
        let mut line = Line::new();
        let _ = write!(
            line,
            "## devmgr: pci {} {:04x}:{:04x} class={:06x} ",
            d.bdf, d.vendor, d.device, d.class
        );
        let _ = match (&d.desc, d.plan()) {
            (Err(e), _) => writeln!(line, "refused {e:?}"),
            (Ok(f), Ok(_)) => {
                let m = f.msix.map_or(0, |m| m.table_size);
                let regs = f.virtio.map(|(_, l)| l.bar);
                let shared = f
                    .msix
                    .is_some_and(|m| Some(m.table_bar) == regs || Some(m.pba_bar) == regs);
                writeln!(
                    line,
                    "claimable msix={m}{}",
                    if shared { " table-with-registers" } else { "" }
                )
            }
            (Ok(_), Err(why)) => writeln!(line, "not-claimable {why}"),
        };
        sys::debug_write(line.as_bytes());
    }
    say(format_args!("## devmgr: pci functions={}\n", devs.len()));
    Some(Pci {
        devs,
        nap: nap.a1 as u64,
        port: 0,
        wait_failed: false,
    })
}

/// The most BARs of one function this manager maps: the virtio structures', the MSI-X table's, the pending bits'.
const MAPS: usize = 3;

/// One line of the console, put together on the stack.
type Line = rt::Buf<200>;

fn say(args: core::fmt::Arguments<'_>) {
    let mut line = Line::new();
    let _ = line.write_fmt(args);
    sys::debug_write(line.as_bytes());
}

/// `pcicore`'s answer at the manager's start, where no memory ends the process (every other error is the function's).
fn whole<T>(r: Result<T, pcicore::Error>) -> Result<T, pcicore::Error> {
    if let Err(pcicore::Error::NoMemory) = r {
        Err::<(), _>(NoMemory).or_abort("the PCI enumeration");
    }
    r
}

fn print_claim_failed(bdf: Bdf, what: core::fmt::Arguments<'_>) {
    say(format_args!("## devmgr: pci {bdf} claim failed {what}\n"));
}

/// The end of a `claim failed` line that is answered NO_MEMORY for want of quota or memory (a kernel call's, or the manager's heap): the harness tells such a refusal, which a test
/// may provoke, from a failure for any other reason (a domain the function still has, say).
fn no_room(short: bool) -> &'static str {
    if short {
        " (no room)"
    } else {
        ""
    }
}

fn print_reset_failed(bdf: Bdf, what: &str) {
    say(format_args!("## devmgr: pci {bdf} reset failed {what}\n"));
}

impl Pci {
    /// Undo a claim (IOMMU-SPEC 10.1 and 10.2, the supervisor's steps; the order of the header comment): MSI-X masked and off and
    /// the table cleared, bus mastering off, the device reset (and a function-level reset where offered), then the domain destroyed
    /// and the manager's interrupt handles closed.
    fn release(&mut self, i: usize, res: u64) {
        let nap = self.nap;
        let Some(d) = self.devs.get_mut(i) else {
            return;
        };
        let Some(c) = d.claim.take() else {
            return;
        };
        if let Ok(f) = &d.desc {
            if let Some(m) = f.msix {
                let mut acc = DevAccess {
                    cfg: d.cfg,
                    maps: &d.maps,
                };
                if let Err(e) = pcicore::msix_disable(&m, &f.bars, &mut acc) {
                    print_teardown_failed(d.bdf, format_args!("MSI-X off: {e:?}"));
                }
            }
        }
        let cmd = cfg_rd16(d.cfg, pcicore::reg::COMMAND);
        cfg_wr16(
            d.cfg,
            pcicore::reg::COMMAND,
            (cmd & !pcicore::command::BUS_MASTER) | pcicore::command::INTX_DISABLE,
        );
        if let Some(mut t) = d.transport() {
            if virtio_reset(&mut t).is_err() {
                print_reset_failed(d.bdf, "virtio status did not read back 0");
            }
        }
        if let Some(flr) = d.desc.as_ref().ok().and_then(|f| f.flr) {
            match flr {
                pcicore::Flr::Pcie { devctl } => {
                    let (off, v) = flr.start(cfg_rd16(d.cfg, devctl));
                    cfg_wr16(d.cfg, off, v);
                }
                pcicore::Flr::Af { .. } => {
                    let (off, v) = flr.start(0);
                    cfg_wr8(d.cfg, off, v as u8);
                }
            }
            let mut waits = sleep(nap, pcicore::FLR_WAIT_MS);
            let until = sys::clock_get() + pcicore::FLR_READY_MS;
            while cfg_rd16(d.cfg, pcicore::reg::VENDOR) == pcicore::NO_VENDOR
                && sys::clock_get() < until
            {
                // (a failed wait is said once, and not tried again)
                waits = waits && sleep(nap, 10);
            }
            self.wait_failed |= !waits;
            if cfg_rd16(d.cfg, pcicore::reg::VENDOR) == pcicore::NO_VENDOR {
                print_reset_failed(d.bdf, "the function-level reset did not complete");
            }
            // the reset cleared the BARs and the command register: program them again (bus mastering stays off)
            d.program();
        }
        let mut k = SysKernel {
            res,
            rid: d.bdf.rid(),
            job: 0,
            short: false,
        };
        if !pcicore::claim::release(c.claim, &mut k) {
            print_teardown_failed(d.bdf, format_args!("iodomain_destroy"));
        }
        if let Owner::Driver { process, job } = c.owner {
            // (anything left in the driver's job goes with it: nothing of the old driver outlives its domain)
            let _ = sys::job_kill(job, -1);
            let _ = sys::port_unbind(self.port, DRIVER_KEY | i as u64);
            sys::handle_close(process);
            sys::handle_close(job);
        }
    }

    /// The claimable functions of a driver class, in requester-id order (the enumeration's): `OpenBlock` serves the block ones,
    /// `ClaimNet` and `ClaimRng` count the network and entropy ones.
    fn of_class<'a>(&'a self, class: &'a pcicore::claim::Plan) -> impl Iterator<Item = usize> + 'a {
        (0..self.devs.len()).filter(move |&i| {
            self.devs
                .get(i)
                .is_some_and(|d| d.plan().is_ok_and(|p| p.class == class.class))
        })
    }
}

fn print_teardown_failed(bdf: Bdf, what: core::fmt::Arguments<'_>) {
    say(format_args!(
        "## devmgr: pci {bdf} teardown failed {what}\n"
    ));
}

/// The service's total pool (OD84): a supervisor and a few more.
const POOL: svc::Limits = svc::Limits::NONE;
/// A reply the client has no room for is kept this long (ticks) before the connection is dropped.
const HOLD_TIMEOUT: u64 = 30_000;

struct DevMgr {
    core: Core<u64>,
    res: u64,
    /// The job each driver's job is made under.
    drivers: u64,
    /// The real-time clocks: one VMO of each register page (claimed read-only, by any number of clients).
    rtcs: FVec<u64>,
    image: Option<rt::spawn::ImageRef>,
    /// Bus 0 of the PCI host (IOMMU8), if the tree names one.
    pci: Option<Pci>,
    /// The connections bound to a driver's job (`Connect` with a job, IOMMU11): connection key, the job. Closed with the connection.
    bound: FVec<(u64, u64)>,
}

impl DevMgr {
    fn reply(&mut self, rq: Req, txid: u32, status: Status, handle: Option<u64>) {
        let _ = self
            .core
            .reply_copy(rq, &devmgr::reply_bytes(txid, status), handle);
    }
}

impl Service for DevMgr {
    /// A connection's own key (so `closed` can tell which claim to release).
    type Conn = u64;

    fn core(&mut self) -> &mut Core<u64> {
        &mut self.core
    }

    fn tick(&mut self) {
        if self.pci.as_ref().is_some_and(|p| p.wait_failed) {
            self.core.exit_with(EXIT_WAIT);
        }
    }

    fn request(&mut self, rq: Req, msg: &[u8], hs: &[u64]) {
        let key = rq.key;
        let txid_of = |m: &[u8]| {
            m.get(..4)
                .map_or(0, |b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
        };
        // Connect carries the new client's end and, to bind the new connection to a driver's job, that job (IOMMU11); OpenBlock and
        // ClaimRng carry none. Anything else is refused, and whatever came is closed (authority we did not ask for).
        if devmgr::op_of(msg) == Some(devmgr::OP_CONNECT) {
            let Ok(txid) = devmgr::decode_connect(msg) else {
                for &h in hs {
                    sys::handle_close(h);
                }
                return self.reply(rq, txid_of(msg), Status::BadRequest, None);
            };
            // (a second handle binds the new connection to a driver's job: it must be a job, which we inspect and duplicate for each
            // claim; MANAGE and SET_LIMITS are checked by the claim itself, which fails cleanly without them)
            let job_ok = |j: u64| {
                let d = sys::handle_duplicate(j, Rights::SAME.0);
                if d.status == 0 {
                    sys::handle_close(d.a1 as u64);
                }
                sys::job_usage(j, sys::Reading::IoPages).status == 0 && d.status == 0
            };
            if hs.is_empty() || hs.len() > 2 || (hs.len() == 2 && !job_ok(hs[1])) {
                for &h in hs {
                    sys::handle_close(h);
                }
                return self.reply(rq, txid, Status::BadRequest, None);
            }
            let account = self.core.account_of(key).unwrap_or(svc::ROOT);
            // (the binding's room before the connection is made: nothing after the connection can fail)
            if hs.len() == 2 && self.bound.try_reserve(1).is_err() {
                for &h in hs {
                    sys::handle_close(h);
                }
                return self.reply(rq, txid, Status::NoMemory, None);
            }
            return match self.core.try_add_conn(hs[0], account, 0) {
                Ok(k) => {
                    if let Some(c) = self.core.conn_mut(k) {
                        *c = k;
                    }
                    if let Some(&j) = hs.get(1) {
                        self.bound.try_push((k, j)).reserved();
                    }
                    self.reply(rq, txid, Status::Ok, None)
                }
                Err(e) => {
                    for &h in hs {
                        sys::handle_close(h);
                    }
                    let st = match e {
                        svc::Refuse::NoMemory => Status::NoMemory,
                        svc::Refuse::Quota => Status::Quota,
                        _ => Status::BadRequest,
                    };
                    self.reply(rq, txid, st, None)
                }
            };
        }
        // a connection bound to a driver's job claims only for that job: a claim that names a job there is refused (IOMMU11)
        let bound_here = self.bound.iter().any(|b| b.0 == key);
        // ClaimPci carries exactly one handle: the driver's job
        if devmgr::op_of(msg) == Some(devmgr::OP_CLAIM_PCI) {
            return match (devmgr::decode_claim_pci(msg), hs) {
                (Ok((txid, rid)), &[job]) if !bound_here => self.claim_pci(rq, txid, rid, job),
                (r, _) => {
                    for &h in hs {
                        sys::handle_close(h);
                    }
                    match r {
                        Ok((t, _)) | Err(Some(t)) => self.reply(rq, t, Status::BadRequest, None),
                        Err(None) => {}
                    }
                }
            };
        }
        // ClaimNet and ReclaimNet carry exactly one handle too: the job that pays (IOMMU11); ClaimRng none (the bound job)
        let by_class = match devmgr::op_of(msg) {
            Some(devmgr::OP_CLAIM_NET) => Some((devmgr::decode_claim_net(msg), ByClass::ClaimNet)),
            Some(devmgr::OP_CLAIM_RNG) => Some((devmgr::decode_claim_rng(msg), ByClass::ClaimRng)),
            Some(devmgr::OP_RECLAIM_NET) => {
                Some((devmgr::decode_reclaim_net(msg), ByClass::ReclaimNet))
            }
            _ => None,
        };
        // ClaimRng carries none: it is made for the job its connection is bound to (the job the driver runs in)
        if let Some((r, ByClass::ClaimRng)) = by_class {
            let bound = self.bound.iter().find(|b| b.0 == key).map(|b| b.1);
            let job = bound.and_then(|j| {
                let d = sys::handle_duplicate(j, Rights::SAME.0);
                (d.status == 0).then_some(d.a1 as u64)
            });
            return match (r, hs, job) {
                (Ok((txid, index)), &[], Some(job)) => {
                    self.claim_by_class(rq, txid, index, job, ByClass::ClaimRng)
                }
                (r, _, job) => {
                    for &h in hs.iter().chain(job.iter()) {
                        sys::handle_close(h);
                    }
                    match r {
                        Ok((t, _)) | Err(Some(t)) => self.reply(rq, t, Status::BadRequest, None),
                        Err(None) => {}
                    }
                }
            };
        }
        if let Some((r, what)) = by_class {
            return match (r, hs) {
                (Ok((txid, index)), &[job]) if !bound_here => {
                    self.claim_by_class(rq, txid, index, job, what)
                }
                (r, _) => {
                    for &h in hs {
                        sys::handle_close(h);
                    }
                    match r {
                        Ok((t, _)) | Err(Some(t)) => self.reply(rq, t, Status::BadRequest, None),
                        Err(None) => {}
                    }
                }
            };
        }
        for &h in hs {
            sys::handle_close(h);
        }
        if !hs.is_empty() {
            return self.reply(rq, txid_of(msg), Status::BadRequest, None);
        }
        if devmgr::op_of(msg) == Some(devmgr::OP_LIST_PCI) {
            return match devmgr::decode_list_pci(msg) {
                Ok(txid) => {
                    let devs = self.pci.as_ref().map_or(&[][..], |p| &p.devs[..]);
                    let entries = devs.iter().map(|d| devmgr::PciEntry {
                        rid: d.bdf.rid(),
                        vendor: d.vendor,
                        device: d.device,
                        flags: d.flags(),
                        class: d.class,
                    });
                    match devmgr::encode_list_pci_reply_from(txid, devs.len(), entries) {
                        Ok(b) => {
                            let _ = self.core.reply(rq, b, None);
                        }
                        Err(e) => self.reply(rq, txid, status_of(e), None),
                    }
                }
                Err(Some(t)) => self.reply(rq, t, Status::BadRequest, None),
                Err(None) => {}
            };
        }
        if devmgr::op_of(msg) == Some(devmgr::OP_CLAIM_RTC) {
            return match devmgr::decode_claim_rtc(msg) {
                Ok((txid, index)) => {
                    let Some(&vmo) = self.rtcs.get(usize::from(index)) else {
                        return self.reply(rq, txid, Status::NoDevice, None);
                    };
                    // read-only: the claimant can map and read the time, nothing else
                    let d = sys::handle_duplicate(
                        vmo,
                        Rights::READ.0
                            | VmoRights::MAP.bits()
                            | Rights::TRANSFER.0
                            | Rights::INSPECT.0,
                    );
                    if d.status != 0 {
                        return self.reply(rq, txid, Status::Failed, None);
                    }
                    self.reply(rq, txid, Status::Ok, Some(d.a1 as u64))
                }
                Err(Some(t)) => self.reply(rq, t, Status::BadRequest, None),
                Err(None) => {}
            };
        }
        match devmgr::decode_request(msg) {
            Err(Some(t)) => self.reply(rq, t, Status::BadRequest, None),
            Err(None) => {}
            Ok((txid, index)) => match self.open_block(index) {
                Ok(h) => self.reply(rq, txid, Status::Ok, Some(h)),
                Err(st) => self.reply(rq, txid, st, None),
            },
        }
    }

    fn closed(&mut self, conn: u64) {
        self.drop_claims_of(conn);
        self.bound.retain(|&(k, j)| {
            if k == conn {
                sys::handle_close(j);
            }
            k != conn
        });
    }

    /// A driver's process ended: release its claim at once (IOMMU-SPEC 10.2).
    fn other_event(&mut self, key: u64, observed: u32) {
        if key & DRIVER_KEY == 0 || observed & signals::TERMINATED == 0 {
            return;
        }
        let i = (key & !DRIVER_KEY) as usize;
        let res = self.res;
        if let Some(pci) = self.pci.as_mut() {
            // (the packet may be older than the claim: one wait takes several packets, and a claim made while handling an earlier one of them
            // binds the same key for a new driver. So the process of the claim that is there now is asked)
            if pci
                .devs
                .get(i)
                .and_then(|d| d.claim.as_ref())
                .is_some_and(|c| {
                    matches!(c.owner, Owner::Driver { process, .. }
                        if sys::process_exit_code(process).status == 0)
                })
            {
                pci.release(i, res);
            }
        }
    }
}

impl DevMgr {
    /// `ClaimPci` (IOMMU-SPEC 9; the order is the header comment's). `job` is the driver's job, which is closed here whatever
    /// happens (the domain and the DMA VMOs hold what they need of it).
    fn claim_pci(&mut self, rq: Req, txid: u32, rid: u16, job: u64) {
        let key = rq.key;
        let r = self
            .pci
            .as_ref()
            .and_then(|p| p.devs.iter().position(|d| d.bdf.rid() == rid))
            .ok_or(Status::NoDevice)
            .and_then(|i| {
                self.claim_function(i, job, Owner::Conn(key), Claimant::Driver, false)
                    .map(|c| (i, c))
            });
        sys::handle_close(job);
        self.send_claim(rq, txid, r, false);
    }

    /// Answer a claim: the reply with its handles, then (step 6) bus mastering on and the second message that says the device may
    /// start; or the status of a claim that failed.
    fn send_claim(
        &mut self,
        rq: Req,
        txid: u32,
        r: Result<(usize, (devmgr::PciClaim, FVec<u64>)), Status>,
        reclaim: bool,
    ) {
        match r {
            Err(st) => self.reply(rq, txid, st, None),
            Ok((i, (claim, handles))) => {
                // (both messages are built before the first is sent: a claimant that gets its handles gets the word to start)
                let reply = devmgr::encode_claim_pci_reply(txid, &claim);
                let notice = FVec::try_from_slice(&devmgr::reply_bytes(txid, Status::Ok))
                    .map_err(devmgr::EncodeError::from);
                let (reply, notice) = match reply.and_then(|r| Ok((r, notice?))) {
                    Ok(both) => both,
                    Err(e) => {
                        for &h in handles.iter() {
                            sys::handle_close(h);
                        }
                        self.undo_claim(i, reclaim);
                        return self.reply(rq, txid, status_of(e), None);
                    }
                };
                let sent = self.core.reply_handles(rq, reply, handles);
                if sent == rt::service::Sent::Refused {
                    // (the claimant was told QUOTA or NO_MEMORY and holds nothing: the claim is undone and the connection stays)
                    self.undo_claim(i, reclaim);
                } else if sent == rt::service::Sent::Sent {
                    // 6. bus mastering last, then the claimant is told the device may start
                    // (a notice after the reply, not a second reply: the call is answered, so this goes through the claimant's queue)
                    self.bus_master(i);
                    let _ = self.core.send(rq.key, notice, None);
                }
                // (not delivered: the connection is closed, and `closed` releases the claim)
            }
        }
    }

    /// `ClaimNet`, `ClaimRng` and `ReclaimNet` (IOMMU11): function number `index` of the class, for the job that pays (closed here
    /// whatever happens). A network claim is the supervisor's (`netsup`): the domain's control handle and duplicable interrupts. An
    /// entropy claim is the driver's own (`rngd`), as `ClaimPci`. A re-claim is allowed only on the connection that holds the
    /// network function's claim and with the claim's own job: the old claim is released (the release's order: MSI-X off, bus
    /// mastering off, the device reset, the domain destroyed) and the function claimed afresh with no DMA VMO made.
    fn claim_by_class(&mut self, rq: Req, txid: u32, index: u16, job: u64, what: ByClass) {
        let key = rq.key;
        let res = self.res;
        let plan = match what {
            ByClass::ClaimRng => &pcicore::claim::ENTROPY,
            ByClass::ClaimNet | ByClass::ReclaimNet => &pcicore::claim::NET,
        };
        let r = (|| {
            let pci = self.pci.as_mut().ok_or(Status::NoDevice)?;
            let i = pci
                .of_class(plan)
                .nth(usize::from(index))
                .ok_or(Status::NoDevice)?;
            if what == ByClass::ReclaimNet {
                let koid = sys::koids(job);
                if koid.status != 0 {
                    return Err(Status::BadRequest);
                }
                let job_koid = koid.a1 as u64;
                let dev = pci.devs.get(i);
                let held = dev.and_then(|d| d.claim.as_ref()).is_some_and(|c| {
                    matches!(c.owner, Owner::Conn(k) if k == key) && c.job == job_koid
                });
                // (or the claim an earlier re-claim of this connection released and could not remake)
                let lapsed =
                    dev.is_some_and(|d| d.claim.is_none() && d.lapsed == Some((key, job_koid)));
                if !(held || lapsed) {
                    return Err(Status::BadRequest);
                }
                // the old claim goes first, in the release's order: nothing of it is kept (OD166 point 2)
                pci.release(i, res);
                if let Some(d) = pci.devs.get_mut(i) {
                    d.lapsed = Some((key, job_koid));
                }
            }
            let who = match what {
                ByClass::ClaimRng => Claimant::Driver,
                ByClass::ClaimNet | ByClass::ReclaimNet => Claimant::Supervisor,
            };
            self.claim_function(i, job, Owner::Conn(key), who, what == ByClass::ReclaimNet)
                .map(|c| (i, c))
        })();
        sys::handle_close(job);
        self.send_claim(rq, txid, r, what == ByClass::ReclaimNet);
    }

    /// Undo the claim of function `i`, whose answer could not be delivered: the claimant holds nothing of it. After a re-claim the function is left
    /// lapsed for that connection and job, so that `ReclaimNet` can be asked again, as after a re-claim that could not be made.
    fn undo_claim(&mut self, i: usize, reclaim: bool) {
        let res = self.res;
        let Some(p) = self.pci.as_mut() else {
            return;
        };
        let held = p
            .devs
            .get(i)
            .and_then(|d| d.claim.as_ref())
            .and_then(|c| match c.owner {
                Owner::Conn(k) => Some((k, c.job)),
                _ => None,
            });
        p.release(i, res);
        if reclaim {
            if let Some(d) = p.devs.get_mut(i) {
                d.lapsed = held;
            }
        }
    }

    /// Turn bus mastering on for function `i` (step 6 of the claim), INTx staying disabled.
    fn bus_master(&self, i: usize) {
        if let Some(d) = self.pci.as_ref().and_then(|p| p.devs.get(i)) {
            let cmd = cfg_rd16(d.cfg, pcicore::reg::COMMAND);
            cfg_wr16(
                d.cfg,
                pcicore::reg::COMMAND,
                cmd | pcicore::command::BUS_MASTER | pcicore::command::INTX_DISABLE,
            );
        }
    }

    /// Steps 1 to 5 of a claim of function `i` for the driver job `job` (which stays the caller's), recorded for `owner`: the claim's
    /// description and the driver's handles in the reply's order (the BAR, the domain, the DMA VMOs, the interrupts). Bus mastering
    /// stays off: the caller turns it on once the driver has its handles.
    fn claim_function(
        &mut self,
        i: usize,
        job: u64,
        owner: Owner,
        who: Claimant,
        reclaim: bool,
    ) -> Result<(devmgr::PciClaim, FVec<u64>), Status> {
        let res = self.res;
        let pci = self.pci.as_mut().ok_or(Status::NoDevice)?;
        let d = pci.devs.get(i).ok_or(Status::NoDevice)?;
        let rid = d.bdf.rid();
        // 1. refuse what is not claimable (said at enumeration, and again here)
        let plan = match d.plan() {
            Ok(p) => p,
            Err(why) => {
                print_claim_failed(d.bdf, format_args!("{why}"));
                return Err(Status::Refused);
            }
        };
        if d.claim.is_some() {
            return Err(Status::Busy);
        }
        // one function per driver job: its limits are this function's (`job_set_limits` replaces them)
        let job_koid = sys::koids(job);
        if job_koid.status != 0 {
            return Err(Status::BadRequest);
        }
        let job_koid = job_koid.a1 as u64;
        if pci
            .devs
            .iter()
            .any(|o| o.claim.as_ref().is_some_and(|c| c.job == job_koid))
        {
            return Err(Status::Busy);
        }
        let d = pci.devs.get_mut(i).ok_or(Status::NoDevice)?;
        let (Ok(f), Some(&bar)) = (&d.desc, d.virtio_bar()) else {
            return Err(Status::Refused);
        };
        let (Some(m), Some((_, l))) = (f.msix, f.virtio) else {
            return Err(Status::Refused);
        };
        // 2. the device reset (it may have been left running: 10.4)
        let Some(mut t) = d.transport() else {
            return Err(Status::Refused);
        };
        if virtio_reset(&mut t).is_err() {
            print_reset_failed(d.bdf, "virtio status did not read back 0");
            return Err(Status::Failed);
        }
        // (all the room the claim's answer needs is taken before the job or the device is changed: a refusal leaves both as they were. One more handle
        // than the claim's: the service channel a driver the manager starts is given)
        let no_memory = |_: NoMemory| Status::NoMemory;
        let handles = 2 + plan.dma_pages.len() + plan.irqs.len();
        let mut give: FVec<u64> = FVec::try_with_capacity(handles + 1).map_err(no_memory)?;
        let mut waits: FVec<u64> = FVec::try_with_capacity(plan.irqs.len()).map_err(no_memory)?;
        let mut irqs: FVec<devmgr::PciIrq> =
            FVec::try_with_capacity(plan.irqs.len()).map_err(no_memory)?;
        let dma_pages = if reclaim {
            FVec::new()
        } else {
            FVec::try_from_slice(plan.dma_pages).map_err(no_memory)?
        };
        // 2 to 4: the job's limits, the domain, the DMA VMOs, the vectors and the MSI-X table (all or nothing)
        let mut k = SysKernel {
            res,
            rid,
            job,
            short: false,
        };
        let mut acc = DevAccess {
            cfg: d.cfg,
            maps: &d.maps,
        };
        let claim_or_reclaim = if reclaim {
            pcicore::claim::reclaim
        } else {
            pcicore::claim::claim
        };
        let mut c = match claim_or_reclaim(
            plan,
            &m,
            &f.bars,
            rt::abi::iodomain::MSI_DATA as u32,
            &mut k,
            &mut acc,
        ) {
            Ok(c) => c,
            Err(e) => {
                let short = k.short || matches!(e, pcicore::claim::Failed::NoMemory);
                print_claim_failed(d.bdf, format_args!("{e:?}{}", no_room(short)));
                return Err(if short {
                    Status::NoMemory
                } else {
                    Status::Failed
                });
            }
        };
        // 5. the driver's handles: the BAR with the virtio structures, its duplicate of the domain, its DMA VMOs (moved), and a
        // duplicate of each interrupt handle that waits and acknowledges only
        let mut short = false;
        let made = (|| {
            let bar_vmo = sys::vmo_create_physical(res, bar.addr, bar.span);
            short |= short_of_room(bar_vmo.status);
            if bar_vmo.status != 0 {
                return Err("the BAR VMO");
            }
            give.try_push(bar_vmo.a1 as u64).reserved();
            let drv = sys::handle_duplicate(c.domain, who.domain_rights().0);
            short |= short_of_room(drv.status);
            if drv.status != 0 {
                return Err("the claimant's domain handle");
            }
            give.try_push(drv.a1 as u64).reserved();
            for &(_, h) in &c.irqs {
                let r = sys::handle_duplicate(h, who.irq_rights().0);
                short |= short_of_room(r.status);
                if r.status != 0 {
                    return Err("an interrupt handle");
                }
                waits.try_push(r.a1 as u64).reserved();
            }
            Ok(())
        })();
        if let Err(e) = made {
            print_claim_failed(d.bdf, format_args!("{e}{}", no_room(short)));
            for &h in give.iter().chain(waits.iter()) {
                sys::handle_close(h);
            }
            let _ = pcicore::msix_disable(&m, &f.bars, &mut acc);
            pcicore::claim::release(c, &mut k);
            return Err(if short {
                Status::NoMemory
            } else {
                Status::Failed
            });
        }
        irqs.try_extend(c.irqs.iter().map(|&(q, _)| devmgr::PciIrq {
            entry: q.entry(),
            what: match q {
                pcicore::claim::Irq::Config => devmgr::IRQ_CONFIG,
                pcicore::claim::Irq::Queue(n) => n,
            },
        }))
        .reserved();
        let claim = devmgr::PciClaim {
            vendor: d.vendor,
            device: d.device,
            bar_bytes: bar.span,
            common: (l.common.offset as u32, l.common.len as u32),
            notify: (l.notify.offset as u32, l.notify.len as u32),
            notify_multiplier: l.notify_multiplier,
            isr: (l.isr.offset as u32, l.isr.len as u32),
            device_cfg: l.device.map_or((0, 0), |r| (r.offset as u32, r.len as u32)),
            dma_pages,
            irqs,
        };
        // (the handle order of the reply: the BAR, the domain, the DMA VMOs, the interrupts)
        give.try_extend_from_slice(&c.dma).reserved();
        c.dma.clear();
        give.try_extend_from_slice(&waits).reserved();
        d.claim = Some(PciClaimed {
            owner,
            job: job_koid,
            claim: c,
        });
        d.lapsed = None;
        Ok((claim, give))
    }

    /// `OpenBlock` of disk `index` (IOMMU10): claim the function for a new driver job, bus mastering on, and `blkd` started in the
    /// job with the claim's handles; the client's end of its service channel, or the status to answer.
    fn open_block(&mut self, index: u16) -> Result<u64, Status> {
        let i = self
            .pci
            .as_ref()
            .and_then(|p| p.of_class(&pcicore::claim::BLOCK).nth(usize::from(index)))
            .ok_or(Status::NoDevice)?;
        if self
            .pci
            .as_ref()
            .and_then(|p| p.devs.get(i))
            .is_none_or(|d| d.claim.is_some())
        {
            return Err(Status::Busy);
        }
        if self.image.is_none() {
            return Err(Status::Failed);
        }
        let job = sys::job_create(self.drivers, &sys::NO_LIMITS);
        if job.status != 0 {
            return Err(failed_or_short(job.status));
        }
        let job = job.a1 as u64;
        let (claim, handles) = match self.claim_function(
            i,
            job,
            Owner::Driver { process: 0, job },
            Claimant::Driver,
            false,
        ) {
            Ok(c) => c,
            Err(st) => {
                sys::handle_close(job);
                return Err(st);
            }
        };
        let r = self.start_blkd(i, job, &claim, handles);
        if r.is_err() {
            // (the claim's release kills the job and closes it)
            let res = self.res;
            if let Some(p) = self.pci.as_mut() {
                p.release(i, res);
            }
        }
        r
    }

    /// Start `blkd` in `job` for the claim of function `i`, with `handles` (consumed: they move into its startup message or are
    /// closed); the client's end of its service channel.
    fn start_blkd(
        &mut self,
        i: usize,
        job: u64,
        claim: &devmgr::PciClaim,
        mut handles: FVec<u64>,
    ) -> Result<u64, Status> {
        let fail = |hs: FVec<u64>, st: Status| {
            for h in hs {
                sys::handle_close(h);
            }
            Err(st)
        };
        // the roles of the claim's handles: the BAR, the domain, the queue memory, the data buffer, the interrupts
        if claim.dma_pages.len() != 2 || handles.len() != claim.handles() {
            return fail(handles, Status::Failed);
        }
        let Ok(mut roles) = FVec::try_with_capacity(5 + claim.irqs.len()) else {
            return fail(handles, Status::NoMemory);
        };
        for role in [
            (Role::BlkMmio, 0),
            (Role::DeviceDomain, 1),
            (Role::BlkQueueDma, 2),
            (Role::BlkDma, 3),
        ] {
            roles.try_push(role).reserved();
        }
        for (k, irq) in claim.irqs.iter().enumerate() {
            let Some(r) = Role::device_irq(irq.what) else {
                return fail(handles, Status::Failed);
            };
            roles.try_push((r, 4 + k as u32)).reserved();
        }
        roles
            .try_push((Role::ServiceBlk, handles.len() as u32))
            .reserved();
        // (the message is built before the channel is made: what can fail for memory fails first)
        let message = devmgr::encode_claim_arg(claim)
            .and_then(|arg| Ok(Startup::of(&[b"blkd", &arg], &roles)?.encode_inline()));
        let bytes = match message {
            Ok(Ok(b)) => b,
            Ok(Err(StartupError::NoMemory)) => return fail(handles, Status::NoMemory),
            Ok(Err(_)) => return fail(handles, Status::Failed),
            Err(e) => return fail(handles, status_of(e)),
        };
        let Some(image) = self.image else {
            return fail(handles, Status::Failed);
        };
        let pair = sys::channel_create();
        if pair.status != 0 {
            return fail(handles, failed_or_short(pair.status));
        }
        let (mine, theirs) = (pair.a1 as u64, pair.a2 as u64);
        // (`claim_function` left room for it)
        handles.try_push(theirs).reserved();
        // 6. bus mastering on before the driver runs (the device was reset at the claim and has no queue: it fetches nothing until
        // the driver, which maps its buffers itself, programs one)
        self.bus_master(i);
        // (exactly these handles: a driver gets no debug resource)
        let process = match image.spawn_exact(&bytes, &handles, job) {
            Ok(p) => p,
            Err(e) => {
                sys::handle_close(mine);
                return Err(match e {
                    rt::spawn::SpawnError::Sys(st) => failed_or_short(st),
                    rt::spawn::SpawnError::ProcessLimit => Status::NoMemory,
                    _ => Status::Failed,
                });
            }
        };
        let port = self.core.port();
        let Some(d) = self.pci.as_mut().and_then(|p| p.devs.get_mut(i)) else {
            sys::handle_close(mine);
            return Err(Status::Failed);
        };
        if let Some(c) = d.claim.as_mut() {
            c.owner = Owner::Driver { process, job };
        }
        let bound = sys::port_bind(port, process, signals::TERMINATED, DRIVER_KEY | i as u64);
        if bound.status != 0 {
            let _ = sys::process_kill(process, -1);
            sys::handle_close(mine);
            return Err(failed_or_short(bound.status));
        }
        Ok(mine)
    }

    /// A connection ended: release the claims it held.
    fn drop_claims_of(&mut self, key: u64) {
        if let Some(pci) = self.pci.as_mut() {
            for i in 0..pci.devs.len() {
                if let Some(d) = pci.devs.get_mut(i) {
                    if d.lapsed.is_some_and(|(k, _)| k == key) {
                        d.lapsed = None;
                    }
                }
                if pci
                    .devs
                    .get(i)
                    .and_then(|d| d.claim.as_ref())
                    .is_some_and(|c| matches!(c.owner, Owner::Conn(k) if k == key))
                {
                    pci.release(i, self.res);
                }
            }
        }
    }

    /// The manager is ending: each driver it started is killed and waited for (one that does not end in two seconds is said on the
    /// console: T42 hole (b), the wait's result used to be ignored), then every claim is released. A claim whose driver did not end
    /// is released all the same: its domain is destroyed, so the device can reach nothing of anyone's.
    fn end_drivers(&mut self) {
        let res = self.res;
        let Some(pci) = self.pci.as_mut() else {
            return;
        };
        for i in 0..pci.devs.len() {
            let Some(d) = pci.devs.get(i) else {
                continue;
            };
            if let Some(PciClaimed {
                owner: Owner::Driver { process, job },
                ..
            }) = d.claim
            {
                let _ = sys::job_kill(job, -1);
                let w = sys::object_wait(process, signals::TERMINATED, sys::clock_get() + 2000);
                if w.status != 0 {
                    print_teardown_failed(d.bdf, format_args!("the driver did not end"));
                }
            }
            pci.release(i, res);
        }
    }
}

#[no_mangle]
pub fn app_main() -> i32 {
    let env = match startup::read() {
        Ok(e) => e,
        Err(startup::EnvError::NoMessage) => return EXIT_NO_STARTUP,
        Err(_) => return EXIT_BAD_STARTUP,
    };
    let (Some(res), Some(bi), Some(chan)) = (
        env.handle(Role::Resource),
        env.handle(Role::BootImage),
        env.handle(Role::ServiceDevmgr),
    ) else {
        return 3;
    };
    // (with no job to make drivers in, the manager is for the real-time clock alone: it must not touch the bus, whose devices another manager may
    // be driving. Enumerating resets every one of them)
    let drivers = env.handle(Role::Job);
    let me = sys::process_self().a1 as u64;
    let Some(blob) = read_dtb(res, me) else {
        return 4;
    };
    let Ok(tree) = kshared::fdt::Fdt::new(&blob) else {
        return 5;
    };
    // the real-time clocks (a goldfish RTC on QEMU `virt`): a VMO of each one's register page, kept for claims
    let mut rtcs: FVec<u64> = FVec::new();
    for n in tree
        .nodes()
        .filter(|n| n.is_compatible("google,goldfish-rtc"))
    {
        if let Some((base, size)) = n.reg() {
            if size >= 4096 && base % 4096 == 0 {
                let v = sys::vmo_create_physical(res, base, 4096);
                if v.status == 0 {
                    rtcs.try_push(v.a1 as u64).or_abort("the list of clocks");
                }
            }
        }
    }
    let mut pci = drivers.and_then(|_| pci_enumerate(res, me, &tree));
    let image = rt::spawn::boot_entry(bi, b"bin/blkd");
    let p = sys::port_create();
    if p.status != 0 {
        return 7;
    }
    let port = p.a1 as u64;
    if let Some(pci) = pci.as_mut() {
        pci.port = port;
    }
    let mut mgr = DevMgr {
        core: Core::new(
            port,
            POOL,
            rt::abi::limits::MAX_MSG_BYTES,
            rt::abi::limits::MAX_MSG_HANDLES,
            HOLD_TIMEOUT,
            rt::service::Frame::Devmgr,
        ),
        res,
        drivers: drivers.unwrap_or(0),
        bound: FVec::new(),
        rtcs,
        image,
        pci,
    };
    match mgr.core.add_conn(chan, svc::ROOT, 0) {
        Some(k) => {
            if let Some(c) = mgr.core.conn_mut(k) {
                *c = k;
            }
        }
        None => return 3,
    }
    let code = service::run(&mut mgr);
    // the last client is gone (or the manager failed): the drivers end first, then every claim is released
    mgr.end_drivers();
    code
}
