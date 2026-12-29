//! The device manager's protocol (S6c): a client asks for a block device and gets a channel to a
//! driver for it.
//!
//! Request: `txid u32 | op u16 | index u16`. `index` names the block device: since IOMMU10 every disk is a `virtio-blk-pci`
//! function behind the IOMMU, and the index counts the claimable block functions of bus 0 in slot order (0 is the lowest slot;
//! slice DM: the manager serves every block device it finds, one driver each). Reply: `txid u32 | status i32`, and for `Ok` the
//! message carries one handle: the client's end of the block protocol channel (`proto::blk`). For each open the manager claims the
//! function afresh (a new domain, new grants) and starts `blkd` in a job of its own; when the driver ends, however it ends, the
//! claim is released (IOMMU-SPEC 10.1, 10.2), and an open of the device meanwhile is `Busy`.
//!
//! Every DMA device is a PCI function behind the IOMMU (IOMMU11: the network and entropy devices too; only the real-time clock, which
//! does no DMA, is still a page of device memory). Each claim (`ClaimPci`, `ClaimNet`, `ClaimRng`) is IOMMU-SPEC 9's: it names the
//! job that pays (carried with the request, or, for `ClaimRng`, the job the connection is bound to), its reply names no address, and
//! bus mastering comes on only after it, announced by a second message.

use crate::{new_buf, rd_u16, rd_u32, Enc};
use falloc::{FVec, NoMemory};

pub const OP_OPEN_BLOCK: u16 = 1;
/// Connect another client: the request carries one handle, the new client's end of a channel, and the manager
/// serves it as one more connection (slice DM). Same layout as OpenBlock; `index` must be 0.
///
/// **A connection bound to a driver's job** (IOMMU11; IOMMU-SPEC 9 step 2): a second handle, a job (MANAGE, SET_LIMITS, INSPECT,
/// DUPLICATE), binds the new connection to it. The one who connects (the driver's starter) has made that job for the driver and
/// starts the driver in it; the driver gets only the connection, never a handle to its own job. A bound connection's claims carry
/// no handle and are made for the bound job, so the manager's finite limits and the charge fall on the job the driver runs in, and
/// a driver cannot name a side job of its own making instead; a claim that names a job (`ClaimPci`, `ClaimNet`, `ReclaimNet`) is
/// refused on a bound connection. The manager keeps the job handle as long as the connection. A claim that carries its job is
/// made by a supervisor trusted with that job (`netsup` for the network driver, which runs in it and holds no job handle); a driver
/// that claims for itself gets a bound connection, never a job handle.
pub const OP_CONNECT: u16 = 2;
/// Claim virtio network function number `index` (S8, NET-SPEC 4.3 as amended 2026-11-25; IOMMU11): `index` counts the claimable
/// `virtio-net-pci` functions of bus 0 in ascending requester id. Same request layout as `OpenBlock`, carrying exactly one handle:
/// **the job that pays** (MANAGE and SET_LIMITS), as `ClaimPci`'s driver job: the manager sets its finite I/O limits and charges it
/// the device's domain and the three DMA VMOs (`vmo_create_dma_in`), and the network driver runs in it. The claim is that of
/// IOMMU-SPEC 9 with one difference: the claimant is the network **supervisor** (`netsup`), not the driver, so the reply's domain
/// handle is the **control** handle (IO_MAP, IO_UNMAP, IO_DESTROY, WAIT and INSPECT for its faults, DUPLICATE, TRANSFER: never
/// IO_GRANT, which stays with the manager that programs the MSI-X table) and the interrupt
/// handles can be duplicated (the supervisor hands the driver duplicates). The reply is a [`PciClaim`] in `ClaimPci`'s encoding, the
/// handles in its order: the BAR VMO, the domain, the DMA VMOs in [`NET_DMA_QUEUE`], [`NET_DMA_RX`], [`NET_DMA_TX`] order (each with
/// every VMO right and `DMA`), one interrupt per vector (the configuration change, receive, transmit). Bus mastering comes on after
/// the reply, then the manager sends `txid | Ok` ([`decode_claim_pci_started`]). Released (bus mastering off, the device reset, the
/// domain destroyed) when the claimant's connection closes. A function claimed already is `Busy`, an index past the last
/// `NoDevice`.
pub const OP_CLAIM_NET: u16 = 3;
/// The DMA VMOs of a network claim, by position in [`PciClaim::dma_pages`] (`pcicore::claim::NET`): the virtqueues (two pages, one
/// per queue), the receive pool and the transmit pool (64 pages each).
pub const NET_DMA_QUEUE: usize = 0;
pub const NET_DMA_RX: usize = 1;
pub const NET_DMA_TX: usize = 2;
/// Claim virtio entropy function number `index` (S9 step 5; IOMMU11): `index` counts the claimable `virtio-rng-pci` functions in
/// ascending requester id. `OpenBlock`'s layout, **only on a connection bound to the driver's job** ([`OP_CONNECT`]) and carrying no
/// handle: the claim is made for the bound job, the one the driver runs in (anything else is `BadRequest`).
/// The claimant **is** the driver (`rngd`) and the manager its supervisor, so the reply is exactly `ClaimPci`'s: a [`PciClaim`] with the
/// BAR VMO, the driver's duplicate of the domain with IO_MAP and IO_UNMAP only, the two DMA VMOs (the queue page and the page the
/// device fills: `pcicore::claim::ENTROPY`) and the interrupt of queue 0; then `txid | Ok` once bus mastering is on. Released when the
/// claimant's connection closes.
pub const OP_CLAIM_RNG: u16 = 4;
/// Claim the real-time clock device number `index` (the wall clock, FS-SPEC section 7; a `google,goldfish-rtc` on QEMU `virt`):
/// same request layout. The reply is a plain [`Status`] reply and, for `Ok`, carries one handle: a **read-only** VMO of the
/// device's register page. Any number of clients may hold one (reading the time changes nothing).
pub const OP_CLAIM_RTC: u16 = 5;
/// List the PCI functions the manager enumerated on bus 0 (IOMMU8): request `txid u32 | op u16 | 0 u16`, no handle. The reply is
/// `txid u32 | status i32 | count u32` and `count` [`PciEntry`] records of [`PCI_ENTRY_LEN`] bytes, in requester-id order.
pub const OP_LIST_PCI: u16 = 6;
/// Claim the PCI function with requester id `rid` (IOMMU8; IOMMU-SPEC 9): request `txid u32 | op u16 | rid u16`, carrying exactly
/// one handle: the **driver's job** (a job handle with MANAGE and SET_LIMITS), which the manager limits (the I/O fields of its limits record, set to
/// this function's needs) and charges for the device's domain and its DMA VMOs: **one function per driver job**, so a job that holds
/// a live claim is refused (`Busy`). The reply is a [`PciClaim`] carrying, in order: a VMO over the BAR that holds the virtio
/// structures (never the MSI-X table's BAR when the table has a BAR of its own), the driver's duplicate of the device's domain
/// handle with IO_MAP and IO_UNMAP only (and TRANSFER, so a supervisor can pass it on), one DMA VMO per entry of
/// `dma_pages`, each with the `DMA` right, and one interrupt handle per entry of `irqs` (IOMMU9: the vectors of the driver's class,
/// granted and programmed into the MSI-X table by the manager; each handle can wait and acknowledge, and TRANSFER, nothing else). A
/// claim without its vectors fails: there is no claim without interrupts. No I/O address travels: the driver maps its buffers itself
/// with `iodomain_map`. The
/// manager enables bus mastering only after the reply is sent (IOMMU-SPEC 9, step 6), then sends a second message, the plain reply
/// `txid | Ok` ([`decode_claim_pci_started`]): the driver waits for it before its device's first DMA (a virtio-pci device does not
/// fetch from a queue while bus mastering is off, and nothing fetches again when it comes on). The claim is released (bus mastering
/// off, the device reset, the domain destroyed) when the claimant's connection closes.
/// **The claimed job's own limits are replaced** (AC3: the I/O limits are fields of the one `job_set_limits` record): pass a job made for the driver
/// with no limits of its own; the ancestors' limits still bound it.
pub const OP_CLAIM_PCI: u16 = 7;
/// **Re-claim** network function number `index` after its driver died (IOMMU-SPEC 10.2 and 10.4; NET-SPEC amendment 2026-11-25
/// part 4; OD166 point 2: nothing is mapped once and kept across driver lifetimes). Only on the connection that holds the function's
/// `ClaimNet`, and carrying exactly one handle: the same job (its koid must be the claim's). The manager tears the old claim down in
/// the order of a release (MSI-X masked and off, bus mastering off, the device reset, the old domain destroyed: its mappings and its
/// vectors go with it) and claims the function afresh for the same job: the same finite limits, a **new domain** and **new vector
/// grants**, the MSI-X table programmed again. It makes **no** DMA VMO: the pools are the supervisor's and survive, and the new driver
/// maps them into the new domain itself. The reply is a [`PciClaim`] like `ClaimNet`'s with an empty `dma_pages` (handles: the BAR
/// VMO, the new domain's control handle, the new interrupts), followed by `txid | Ok` once bus mastering is on again. A function the
/// connection does not hold is `BadRequest`; a re-claim that fails leaves the function released (`Failed`): the supervisor can claim
/// it again with `ClaimNet`.
///
/// (The shape is settled here, IOMMU11: an operation of its own rather than a drop and a `ClaimNet`, because the DMA VMOs, which the
/// claimant holds across driver lifetimes, are made once by the first claim and must not be made again, and the claim must not be
/// lost to another client between the drop and the new claim.)
pub const OP_RECLAIM_NET: u16 = 8;
pub const REQUEST_LEN: usize = 8;
pub const REPLY_LEN: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i32)]
pub enum Status {
    Ok = 0,
    /// The device tree lists no block device (or none could be probed).
    NoDevice = 1,
    /// The device's driver has not ended yet: one is in use, or its client just let go and it is
    /// winding down (poll). Closing the manager's channel ends the driver too.
    Busy = 2,
    /// The driver could not be started.
    Failed = 3,
    BadRequest = 4,
    /// The manager's connection limit is reached (`Connect`).
    Quota = 5,
    /// The PCI function exists and is never claimable: no MSI-X capability (IOMMU-SPEC 8.6), a virtio device that does not offer
    /// `VIRTIO_F_ACCESS_PLATFORM` (15.1 L1), no driver class this manager knows, or a configuration space it refused.
    Refused = 6,
    /// The manager's heap cannot grow by what the request needs (QDEF2, SV1): no account is full, the machine is. A refusal, never an abort.
    NoMemory = 7,
}

impl Status {
    pub fn from_i32(v: i32) -> Option<Status> {
        Some(match v {
            0 => Status::Ok,
            1 => Status::NoDevice,
            2 => Status::Busy,
            3 => Status::Failed,
            4 => Status::BadRequest,
            5 => Status::Quota,
            6 => Status::Refused,
            7 => Status::NoMemory,
            _ => return None,
        })
    }
}

/// One function of a `ListPci` reply: `rid u16 | vendor u16 | device u16 | flags u16 | class u32` (class code, subclass,
/// programming interface: `0x00CCSSPP`).
pub const PCI_ENTRY_LEN: usize = 12;
/// The most functions on bus 0 (32 devices of 8 functions).
pub const MAX_PCI_ENTRIES: usize = 256;
/// `PciEntry::flags`: the function can be claimed.
pub const PCI_CLAIMABLE: u16 = 1;
/// It has an MSI-X capability.
pub const PCI_MSIX: u16 = 2;
/// It is a modern virtio function.
pub const PCI_VIRTIO: u16 = 4;
/// A virtio function that offers `VIRTIO_F_ACCESS_PLATFORM`.
pub const PCI_ACCESS_PLATFORM: u16 = 8;
/// Its configuration space was refused (`pcicore` found it malformed): listed, never configured.
pub const PCI_REFUSED: u16 = 16;
/// It is claimed now.
pub const PCI_CLAIMED: u16 = 32;

/// Why a reply was not built: it could not be said in this protocol (too many functions, handles or interrupts), or the heap refused its room.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EncodeError {
    Invalid,
    NoMemory,
}

impl From<NoMemory> for EncodeError {
    fn from(_: NoMemory) -> EncodeError {
        EncodeError::NoMemory
    }
}

/// Why a reply was not read: it is not a reply of this protocol, or the heap refused the room for what it holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecodeError {
    Malformed,
    NoMemory,
}

impl From<NoMemory> for DecodeError {
    fn from(_: NoMemory) -> DecodeError {
        DecodeError::NoMemory
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PciEntry {
    pub rid: u16,
    pub vendor: u16,
    pub device: u16,
    pub flags: u16,
    pub class: u32,
}

pub fn encode_list_pci(txid: u32) -> Result<FVec<u8>, NoMemory> {
    new_buf(|out| encode_list_pci_into(out, txid))
}

/// [`encode_list_pci`] into a buffer the caller keeps (appended to; `NoMemory` leaves it as it was).
pub fn encode_list_pci_into(out: &mut FVec<u8>, txid: u32) -> Result<(), NoMemory> {
    let mut e = Enc::new(out, REQUEST_LEN)?;
    e.u32(txid).u16(OP_LIST_PCI).u16(0);
    e.done()
}

/// `Ok(txid)` for a well-formed `ListPci` request.
pub fn decode_list_pci(b: &[u8]) -> Result<u32, Option<u32>> {
    let txid = rd_u32(b, 0);
    if b.len() != REQUEST_LEN || rd_u16(b, 4) != Some(OP_LIST_PCI) || rd_u16(b, 6) != Some(0) {
        return Err(txid);
    }
    txid.ok_or(None)
}

/// A `ListPci` reply; `Invalid` if there are more than [`MAX_PCI_ENTRIES`].
pub fn encode_list_pci_reply(txid: u32, entries: &[PciEntry]) -> Result<FVec<u8>, EncodeError> {
    let mut out = FVec::new();
    encode_list_pci_reply_into(&mut out, txid, entries)?;
    Ok(out)
}

/// [`encode_list_pci_reply`] into a buffer the caller keeps (appended to; a refusal leaves it as it was).
pub fn encode_list_pci_reply_into(
    out: &mut FVec<u8>,
    txid: u32,
    entries: &[PciEntry],
) -> Result<(), EncodeError> {
    list_pci_reply(out, txid, entries.len(), entries.iter().copied())
}

/// A `ListPci` reply of the `n` entries the iterator gives, with no list of them made first: one reservation and the reply is written.
pub fn encode_list_pci_reply_from(
    txid: u32,
    n: usize,
    entries: impl Iterator<Item = PciEntry>,
) -> Result<FVec<u8>, EncodeError> {
    let mut out = FVec::new();
    list_pci_reply(&mut out, txid, n, entries)?;
    Ok(out)
}

fn list_pci_reply(
    out: &mut FVec<u8>,
    txid: u32,
    n: usize,
    entries: impl Iterator<Item = PciEntry>,
) -> Result<(), EncodeError> {
    if n > MAX_PCI_ENTRIES {
        return Err(EncodeError::Invalid);
    }
    let mut b = Enc::new(out, 12 + PCI_ENTRY_LEN * n)?;
    b.u32(txid).i32(Status::Ok as i32).u32(n as u32);
    for e in entries.take(n) {
        b.u16(e.rid)
            .u16(e.vendor)
            .u16(e.device)
            .u16(e.flags)
            .u32(e.class);
    }
    Ok(b.done()?)
}

/// A `ListPci` reply, or the plain error reply (with no entries): an `Ok` is always the long form, an error always the short one. The entries are
/// read from the bytes ([`PciEntries`]): nothing is allocated.
pub fn decode_list_pci_reply(b: &[u8]) -> Option<(u32, Status, PciEntries<'_>)> {
    if b.len() == REPLY_LEN {
        let (t, s) = decode_reply(b)?;
        return (s != Status::Ok).then_some((t, s, PciEntries { rest: &[] }));
    }
    let n = rd_u32(b, 8)? as usize;
    if n > MAX_PCI_ENTRIES || b.len() != 12 + PCI_ENTRY_LEN * n {
        return None;
    }
    let status = Status::from_i32(rd_u32(b, 4)? as i32)?;
    if status != Status::Ok {
        return None;
    }
    Some((rd_u32(b, 0)?, status, PciEntries { rest: &b[12..] }))
}

/// The functions of a `ListPci` reply (the length was checked when the reply was decoded).
#[derive(Debug, Clone)]
pub struct PciEntries<'a> {
    rest: &'a [u8],
}

impl Iterator for PciEntries<'_> {
    type Item = PciEntry;

    fn next(&mut self) -> Option<PciEntry> {
        let b = self.rest;
        let e = PciEntry {
            rid: rd_u16(b, 0)?,
            vendor: rd_u16(b, 2)?,
            device: rd_u16(b, 4)?,
            flags: rd_u16(b, 6)?,
            class: rd_u32(b, 8)?,
        };
        self.rest = b.get(PCI_ENTRY_LEN..)?;
        Some(e)
    }
}

pub fn encode_claim_pci(txid: u32, rid: u16) -> Result<FVec<u8>, NoMemory> {
    new_buf(|out| encode_claim_pci_into(out, txid, rid))
}

/// [`encode_claim_pci`] into a buffer the caller keeps (appended to; `NoMemory` leaves it as it was).
pub fn encode_claim_pci_into(out: &mut FVec<u8>, txid: u32, rid: u16) -> Result<(), NoMemory> {
    let mut e = Enc::new(out, REQUEST_LEN)?;
    e.u32(txid).u16(OP_CLAIM_PCI).u16(rid);
    e.done()
}

/// `Ok((txid, rid))` for a well-formed `ClaimPci` request.
pub fn decode_claim_pci(b: &[u8]) -> Result<(u32, u16), Option<u32>> {
    let txid = rd_u32(b, 0);
    if b.len() != REQUEST_LEN || rd_u16(b, 4) != Some(OP_CLAIM_PCI) {
        return Err(txid);
    }
    match (txid, rd_u16(b, 6)) {
        (Some(t), Some(r)) => Ok((t, r)),
        _ => Err(None),
    }
}

/// (A claim reply has no count of DMA VMOs or interrupts of its own: the handles it carries, 2 + DMA + interrupts, are bounded by what one
/// message may carry, `abi::limits::MAX_MSG_HANDLES`; IOL4.)
/// A `ClaimPci` reply without its lists: `txid u32 | status i32 | vendor u16 | device u16 | bar_bytes u64 | common (offset u32,
/// length u32) | notify (offset u32, length u32) | notify_multiplier u32 | isr (offset u32, length u32) | device configuration
/// (offset u32, length u32: 0 if none) | dma_count u32`, then `dma_count` page counts (u32), one per DMA VMO in handle order, then
/// `irq_count u32` and `irq_count` [`PciIrq`] records of 4 bytes (`entry u16 | what u16`), one per interrupt handle in handle order.
pub const PCI_CLAIM_FIXED_LEN: usize = 60;
/// The longest `ClaimPci` reply: the fixed part, both counts and a 4-byte record for each of the most handles one message carries.
pub const MAX_CLAIM_REPLY: usize = PCI_CLAIM_FIXED_LEN + 4 + 4 * abi::limits::MAX_MSG_HANDLES;
/// `PciIrq::what` for the configuration-change interrupt; any other value is a queue's index.
pub const IRQ_CONFIG: u16 = 0xffff;

/// What one interrupt handle of a claim is for (VIRTIO 1.x 4.1.5.1.2): the device's configuration change, or queue `n`'s used
/// buffers. The driver maps that event to MSI-X table entry `entry` (`config_msix_vector`, `queue_msix_vector`): the entry the
/// manager programmed with this vector's pair. By the manager's rule the entry is 0 for the configuration change and `n + 1` for
/// queue `n` ([`irq_entry`]), so a role alone names it ([`crate::startup::Role::DeviceIrqConfig`] and the queue roles).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PciIrq {
    pub entry: u16,
    /// [`IRQ_CONFIG`], or the queue's index.
    pub what: u16,
}

/// The MSI-X entry of the interrupt that means `what` ([`IRQ_CONFIG`] or a queue's index).
pub fn irq_entry(what: u16) -> u16 {
    if what == IRQ_CONFIG {
        0
    } else {
        what.saturating_add(1)
    }
}

/// Interrupt records as `devmgr` makes them: each at the entry its meaning has ([`irq_entry`]), no meaning twice. Both directions
/// refuse anything else.
fn irqs_consistent(irqs: &[PciIrq]) -> bool {
    irqs.iter()
        .enumerate()
        .all(|(i, r)| r.entry == irq_entry(r.what) && !irqs[..i].iter().any(|o| o.what == r.what))
}

/// What a driver is handed with its handles (IOMMU-SPEC 9). Offsets are inside the BAR VMO.
#[derive(Debug, PartialEq, Eq)]
pub struct PciClaim {
    pub vendor: u16,
    pub device: u16,
    /// The BAR VMO's size in bytes.
    pub bar_bytes: u64,
    pub common: (u32, u32),
    pub notify: (u32, u32),
    pub notify_multiplier: u32,
    pub isr: (u32, u32),
    pub device_cfg: (u32, u32),
    /// The pages of each DMA VMO, in handle order.
    pub dma_pages: FVec<u32>,
    /// What each interrupt handle is for, in handle order (after the DMA VMOs).
    pub irqs: FVec<PciIrq>,
}

impl PciClaim {
    /// A copy, or `NoMemory`.
    pub fn try_clone(&self) -> Result<PciClaim, NoMemory> {
        Ok(PciClaim {
            vendor: self.vendor,
            device: self.device,
            bar_bytes: self.bar_bytes,
            common: self.common,
            notify: self.notify,
            notify_multiplier: self.notify_multiplier,
            isr: self.isr,
            device_cfg: self.device_cfg,
            dma_pages: self.dma_pages.try_clone()?,
            irqs: self.irqs.try_clone()?,
        })
    }

    /// The handles the reply carries: the BAR VMO, the domain, the DMA VMOs, the interrupts.
    pub fn handles(&self) -> usize {
        2 + self.dma_pages.len() + self.irqs.len()
    }

    /// The handle index of the interrupt that means `what` ([`IRQ_CONFIG`] or a queue's index), and its entry.
    pub fn irq(&self, what: u16) -> Option<(usize, u16)> {
        self.irqs
            .iter()
            .position(|i| i.what == what)
            .map(|k| (2 + self.dma_pages.len() + k, self.irqs[k].entry))
    }
}

/// `Invalid` if the claim's handles (the BAR, the domain, the DMA VMOs and the interrupts: [`PciClaim::handles`]) are more than one message
/// carries (`abi::limits::MAX_MSG_HANDLES`), or its interrupts are not consistent.
pub fn encode_claim_pci_reply(txid: u32, c: &PciClaim) -> Result<FVec<u8>, EncodeError> {
    let mut out = FVec::new();
    encode_claim_pci_reply_into(&mut out, txid, c)?;
    Ok(out)
}

/// [`encode_claim_pci_reply`] into a buffer the caller keeps (appended to; a refusal leaves it as it was).
pub fn encode_claim_pci_reply_into(
    out: &mut FVec<u8>,
    txid: u32,
    c: &PciClaim,
) -> Result<(), EncodeError> {
    if c.handles() > abi::limits::MAX_MSG_HANDLES || !irqs_consistent(&c.irqs) {
        return Err(EncodeError::Invalid);
    }
    let mut b = Enc::new(
        out,
        PCI_CLAIM_FIXED_LEN + 4 * c.dma_pages.len() + 4 + 4 * c.irqs.len(),
    )?;
    b.u32(txid)
        .i32(Status::Ok as i32)
        .u16(c.vendor)
        .u16(c.device)
        .u64(c.bar_bytes);
    for (o, l) in [c.common, c.notify] {
        b.u32(o).u32(l);
    }
    b.u32(c.notify_multiplier);
    for (o, l) in [c.isr, c.device_cfg] {
        b.u32(o).u32(l);
    }
    b.u32(c.dma_pages.len() as u32);
    for p in &c.dma_pages {
        b.u32(*p);
    }
    b.u32(c.irqs.len() as u32);
    for i in &c.irqs {
        b.u16(i.entry).u16(i.what);
    }
    Ok(b.done()?)
}

/// A `ClaimPci` reply, or the plain error reply (`None` claim): an `Ok` is always the long form, an error always the short one. `Malformed` is a
/// message that is not one; `NoMemory` is the heap refusing the room for the claim's lists (nothing is kept).
pub fn decode_claim_pci_reply(b: &[u8]) -> Result<(u32, Status, Option<PciClaim>), DecodeError> {
    if b.len() == REPLY_LEN {
        let (t, s) = decode_reply(b).ok_or(DecodeError::Malformed)?;
        return if s != Status::Ok {
            Ok((t, s, None))
        } else {
            Err(DecodeError::Malformed)
        };
    }
    let bad = DecodeError::Malformed;
    let n = rd_u32(b, 56).ok_or(bad)? as usize;
    // (the counts are checked against the handles one message carries before anything is sized from them)
    if n > abi::limits::MAX_MSG_HANDLES {
        return Err(bad);
    }
    let at_irqs = PCI_CLAIM_FIXED_LEN + 4 * n;
    let m = rd_u32(b, at_irqs).ok_or(bad)? as usize;
    if m > abi::limits::MAX_MSG_HANDLES
        || 2 + n + m > abi::limits::MAX_MSG_HANDLES
        || b.len() != at_irqs + 4 + 4 * m
    {
        return Err(bad);
    }
    let pair = |at: usize| Some((rd_u32(b, at)?, rd_u32(b, at + 4)?));
    // (everything is read and checked before the first allocation: a malformed reply costs none)
    let status = Status::from_i32(rd_u32(b, 4).ok_or(bad)? as i32).ok_or(bad)?;
    if status != Status::Ok {
        return Err(bad);
    }
    let rec = |i: usize| {
        let at = at_irqs + 4 + 4 * i;
        Some(PciIrq {
            entry: rd_u16(b, at)?,
            what: rd_u16(b, at + 2)?,
        })
    };
    for i in 0..m {
        let r = rec(i).ok_or(bad)?;
        // (the same rule as `irqs_consistent`, without a vector)
        if r.entry != irq_entry(r.what) || (0..i).any(|j| rec(j).is_some_and(|o| o.what == r.what))
        {
            return Err(bad);
        }
    }
    let txid = rd_u32(b, 0).ok_or(bad)?;
    let claim = PciClaim {
        vendor: rd_u16(b, 8).ok_or(bad)?,
        device: rd_u16(b, 10).ok_or(bad)?,
        bar_bytes: u64::from(rd_u32(b, 12).ok_or(bad)?)
            | (u64::from(rd_u32(b, 16).ok_or(bad)?) << 32),
        common: pair(20).ok_or(bad)?,
        notify: pair(28).ok_or(bad)?,
        notify_multiplier: rd_u32(b, 36).ok_or(bad)?,
        isr: pair(40).ok_or(bad)?,
        device_cfg: pair(48).ok_or(bad)?,
        dma_pages: {
            let mut v = FVec::try_with_capacity(n)?;
            for i in 0..n {
                v.try_push(rd_u32(b, PCI_CLAIM_FIXED_LEN + 4 * i).ok_or(bad)?)?;
            }
            v
        },
        irqs: {
            let mut v = FVec::try_with_capacity(m)?;
            for i in 0..m {
                v.try_push(rec(i).ok_or(bad)?)?;
            }
            v
        },
    };
    Ok((txid, status, Some(claim)))
}

/// The message that follows a successful `ClaimPci` reply once bus mastering is on: its `txid`, or `None` if `b` is not that.
pub fn decode_claim_pci_started(b: &[u8]) -> Option<u32> {
    match decode_reply(b)? {
        (t, Status::Ok) if b.len() == REPLY_LEN => Some(t),
        _ => None,
    }
}

/// A claim as a driver's startup argument (IOMMU10): the bytes of its `ClaimPci` reply (txid 0) in lower-case hexadecimal, since a
/// startup argument holds no NUL byte. It carries the layout of the virtio structures inside the BAR VMO, the DMA VMOs' sizes and what
/// each interrupt is for: offsets and sizes only, never an address. `Invalid` where the reply could not be encoded.
pub fn encode_claim_arg(c: &PciClaim) -> Result<FVec<u8>, EncodeError> {
    let b = encode_claim_pci_reply(0, c)?;
    let hex = b"0123456789abcdef";
    let mut out = FVec::try_with_capacity(2 * b.len())?;
    for &x in b.iter() {
        out.try_push(hex[usize::from(x >> 4)])?;
        out.try_push(hex[usize::from(x & 15)])?;
    }
    Ok(out)
}

/// The claim a driver's startup argument carries ([`encode_claim_arg`]); `Malformed` for anything else.
pub fn decode_claim_arg(a: &[u8]) -> Result<PciClaim, DecodeError> {
    if !a.len().is_multiple_of(2) {
        return Err(DecodeError::Malformed);
    }
    let nib = |c: u8| match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        _ => None,
    };
    let mut b = FVec::try_with_capacity(a.len() / 2)?;
    for [hi, lo] in a.as_chunks::<2>().0 {
        let byte = (nib(*hi).ok_or(DecodeError::Malformed)? << 4)
            | nib(*lo).ok_or(DecodeError::Malformed)?;
        b.try_push(byte)?;
    }
    match decode_claim_pci_reply(&b)? {
        (0, Status::Ok, Some(c)) => Ok(c),
        _ => Err(DecodeError::Malformed),
    }
}

/// Ask for the first block device.
pub fn encode_open_block(txid: u32) -> Result<FVec<u8>, NoMemory> {
    encode_open_block_at(txid, 0)
}

/// Ask for the block device number `index` (lowest slot address first).
pub fn encode_open_block_at(txid: u32, index: u16) -> Result<FVec<u8>, NoMemory> {
    new_buf(|out| encode_open_block_at_into(out, txid, index))
}

/// [`encode_open_block_at`] into a buffer the caller keeps (appended to; `NoMemory` leaves it as it was).
pub fn encode_open_block_at_into(
    out: &mut FVec<u8>,
    txid: u32,
    index: u16,
) -> Result<(), NoMemory> {
    let mut e = Enc::new(out, REQUEST_LEN)?;
    e.u32(txid).u16(OP_OPEN_BLOCK).u16(index);
    e.done()
}

/// A `Connect` request (the client's endpoint travels with it).
pub fn encode_connect(txid: u32) -> Result<FVec<u8>, NoMemory> {
    new_buf(|out| encode_connect_into(out, txid))
}

/// [`encode_connect`] into a buffer the caller keeps (appended to; `NoMemory` leaves it as it was).
pub fn encode_connect_into(out: &mut FVec<u8>, txid: u32) -> Result<(), NoMemory> {
    let mut e = Enc::new(out, REQUEST_LEN)?;
    e.u32(txid).u16(OP_CONNECT).u16(0);
    e.done()
}

/// The operation of a request, if the message is long enough to have one.
pub fn op_of(b: &[u8]) -> Option<u16> {
    rd_u16(b, 4)
}

/// `Ok(txid)` for a well-formed `Connect` request.
pub fn decode_connect(b: &[u8]) -> Result<u32, Option<u32>> {
    let txid = rd_u32(b, 0);
    if b.len() != REQUEST_LEN || rd_u16(b, 4) != Some(OP_CONNECT) || rd_u16(b, 6) != Some(0) {
        return Err(txid);
    }
    txid.ok_or(None)
}

/// `Ok((txid, index))` for an OpenBlock request; `Err(txid if there was one)` otherwise.
pub fn decode_request(b: &[u8]) -> Result<(u32, u16), Option<u32>> {
    let txid = rd_u32(b, 0);
    if b.len() != REQUEST_LEN || rd_u16(b, 4) != Some(OP_OPEN_BLOCK) {
        return Err(txid);
    }
    match (txid, rd_u16(b, 6)) {
        (Some(t), Some(i)) => Ok((t, i)),
        _ => Err(None),
    }
}

/// Ask for entropy function number `index` (the request carries the paying job: [`OP_CLAIM_RNG`]).
pub fn encode_claim_rng(txid: u32, index: u16) -> Result<FVec<u8>, NoMemory> {
    new_buf(|out| encode_claim_rng_into(out, txid, index))
}

/// [`encode_claim_rng`] into a buffer the caller keeps (appended to; `NoMemory` leaves it as it was).
pub fn encode_claim_rng_into(out: &mut FVec<u8>, txid: u32, index: u16) -> Result<(), NoMemory> {
    let mut e = Enc::new(out, REQUEST_LEN)?;
    e.u32(txid).u16(OP_CLAIM_RNG).u16(index);
    e.done()
}

pub fn decode_claim_rng(b: &[u8]) -> Result<(u32, u16), Option<u32>> {
    let txid = rd_u32(b, 0);
    if b.len() != REQUEST_LEN || rd_u16(b, 4) != Some(OP_CLAIM_RNG) {
        return Err(txid);
    }
    match (txid, rd_u16(b, 6)) {
        (Some(t), Some(i)) => Ok((t, i)),
        _ => Err(None),
    }
}

pub fn encode_claim_rtc(txid: u32, index: u16) -> Result<FVec<u8>, NoMemory> {
    new_buf(|out| encode_claim_rtc_into(out, txid, index))
}

/// [`encode_claim_rtc`] into a buffer the caller keeps (appended to; `NoMemory` leaves it as it was).
pub fn encode_claim_rtc_into(out: &mut FVec<u8>, txid: u32, index: u16) -> Result<(), NoMemory> {
    let mut e = Enc::new(out, REQUEST_LEN)?;
    e.u32(txid).u16(OP_CLAIM_RTC).u16(index);
    e.done()
}

pub fn decode_claim_rtc(b: &[u8]) -> Result<(u32, u16), Option<u32>> {
    let txid = rd_u32(b, 0);
    if b.len() != REQUEST_LEN || rd_u16(b, 4) != Some(OP_CLAIM_RTC) {
        return Err(txid);
    }
    match (txid, rd_u16(b, 6)) {
        (Some(t), Some(i)) => Ok((t, i)),
        _ => Err(None),
    }
}

/// Ask for network function number `index` (the request carries the paying job: [`OP_CLAIM_NET`]).
pub fn encode_claim_net(txid: u32, index: u16) -> Result<FVec<u8>, NoMemory> {
    new_buf(|out| encode_claim_net_into(out, txid, index))
}

/// [`encode_claim_net`] into a buffer the caller keeps (appended to; `NoMemory` leaves it as it was).
pub fn encode_claim_net_into(out: &mut FVec<u8>, txid: u32, index: u16) -> Result<(), NoMemory> {
    let mut e = Enc::new(out, REQUEST_LEN)?;
    e.u32(txid).u16(OP_CLAIM_NET).u16(index);
    e.done()
}

/// `Ok((txid, index))` for a well-formed `ClaimNet` request; `Err(txid if there was one)` otherwise.
pub fn decode_claim_net(b: &[u8]) -> Result<(u32, u16), Option<u32>> {
    let txid = rd_u32(b, 0);
    if b.len() != REQUEST_LEN || rd_u16(b, 4) != Some(OP_CLAIM_NET) {
        return Err(txid);
    }
    match (txid, rd_u16(b, 6)) {
        (Some(t), Some(i)) => Ok((t, i)),
        _ => Err(None),
    }
}

/// Re-claim network function number `index` ([`OP_RECLAIM_NET`]; the request carries the claim's job).
pub fn encode_reclaim_net(txid: u32, index: u16) -> Result<FVec<u8>, NoMemory> {
    new_buf(|out| encode_reclaim_net_into(out, txid, index))
}

/// [`encode_reclaim_net`] into a buffer the caller keeps (appended to; `NoMemory` leaves it as it was).
pub fn encode_reclaim_net_into(out: &mut FVec<u8>, txid: u32, index: u16) -> Result<(), NoMemory> {
    let mut e = Enc::new(out, REQUEST_LEN)?;
    e.u32(txid).u16(OP_RECLAIM_NET).u16(index);
    e.done()
}

/// `Ok((txid, index))` for a well-formed `ReclaimNet` request; `Err(txid if there was one)` otherwise.
pub fn decode_reclaim_net(b: &[u8]) -> Result<(u32, u16), Option<u32>> {
    let txid = rd_u32(b, 0);
    if b.len() != REQUEST_LEN || rd_u16(b, 4) != Some(OP_RECLAIM_NET) {
        return Err(txid);
    }
    match (txid, rd_u16(b, 6)) {
        (Some(t), Some(i)) => Ok((t, i)),
        _ => Err(None),
    }
}

pub fn encode_reply(txid: u32, status: Status) -> Result<FVec<u8>, NoMemory> {
    FVec::try_from_slice(&reply_bytes(txid, status))
}

/// [`encode_reply`] into a buffer the caller keeps (appended to; `NoMemory` leaves it as it was).
pub fn encode_reply_into(out: &mut FVec<u8>, txid: u32, status: Status) -> Result<(), NoMemory> {
    out.try_reserve_exact(REPLY_LEN)?;
    out.try_extend_from_slice(&reply_bytes(txid, status))
}

/// The bytes of [`encode_reply`], with no allocation.
pub fn reply_bytes(txid: u32, status: Status) -> [u8; REPLY_LEN] {
    let mut b = [0u8; REPLY_LEN];
    b[0..4].copy_from_slice(&txid.to_le_bytes());
    b[4..8].copy_from_slice(&(status as i32).to_le_bytes());
    b
}

pub fn decode_reply(b: &[u8]) -> Option<(u32, Status)> {
    if b.len() != REPLY_LEN {
        return None;
    }
    Some((rd_u32(b, 0)?, Status::from_i32(rd_u32(b, 4)? as i32)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn golden_and_round_trip() {
        assert_eq!(
            encode_open_block(7).unwrap().to_vec(),
            [7, 0, 0, 0, 1, 0, 0, 0]
        );
        assert_eq!(decode_request(&encode_open_block(7).unwrap()), Ok((7, 0)));
        assert_eq!(
            encode_open_block_at(7, 3).unwrap().to_vec(),
            [7, 0, 0, 0, 1, 0, 3, 0]
        );
        assert_eq!(
            decode_request(&encode_open_block_at(7, 3).unwrap()),
            Ok((7, 3))
        );
        assert_eq!(
            encode_reply(7, Status::Busy).unwrap().to_vec(),
            [7, 0, 0, 0, 2, 0, 0, 0]
        );
        assert_eq!(
            decode_reply(&encode_reply(9, Status::NoDevice).unwrap()),
            Some((9, Status::NoDevice))
        );
    }

    #[test]
    fn claim_rtc_golden_and_round_trip() {
        assert_eq!(
            encode_claim_rtc(7, 1).unwrap().to_vec(),
            [7, 0, 0, 0, 5, 0, 1, 0]
        );
        assert_eq!(
            decode_claim_rtc(&encode_claim_rtc(7, 1).unwrap()),
            Ok((7, 1))
        );
        assert_eq!(
            decode_claim_rtc(&encode_claim_rng(7, 1).unwrap()),
            Err(Some(7))
        );
        assert_eq!(
            decode_claim_rng(&encode_claim_rtc(7, 1).unwrap()),
            Err(Some(7))
        );
        assert_eq!(decode_claim_rtc(&[1, 2]), Err(None));
        assert_eq!(decode_claim_rtc(&[1, 0, 0, 0, 5, 0]), Err(Some(1)));
    }

    #[test]
    fn claim_rng_golden_and_round_trip() {
        assert_eq!(
            encode_claim_rng(7, 1).unwrap().to_vec(),
            [7, 0, 0, 0, 4, 0, 1, 0]
        );
        assert_eq!(
            decode_claim_rng(&encode_claim_rng(7, 1).unwrap()),
            Ok((7, 1))
        );
        assert_eq!(
            decode_claim_rng(&encode_claim_net(7, 1).unwrap()),
            Err(Some(7))
        );
        assert_eq!(
            decode_claim_net(&encode_claim_rng(7, 1).unwrap()),
            Err(Some(7))
        );
        assert_eq!(decode_claim_rng(&[1, 2]), Err(None));
    }

    #[test]
    fn claim_net_and_reclaim_golden_and_round_trip() {
        assert_eq!(
            encode_claim_net(7, 1).unwrap().to_vec(),
            [7, 0, 0, 0, 3, 0, 1, 0]
        );
        assert_eq!(
            decode_claim_net(&encode_claim_net(7, 1).unwrap()),
            Ok((7, 1))
        );
        assert_eq!(
            decode_claim_net(&encode_open_block(7).unwrap()),
            Err(Some(7)),
            "another op"
        );
        assert_eq!(
            decode_request(&encode_claim_net(7, 0).unwrap()),
            Err(Some(7)),
            "OpenBlock refuses it too"
        );
        assert_eq!(decode_claim_net(&[1, 2]), Err(None));
        assert_eq!(decode_claim_net(&[5, 0, 0, 0, 3, 0, 0, 0, 0]), Err(Some(5)));
        assert_eq!(
            encode_reclaim_net(9, 0).unwrap().to_vec(),
            [9, 0, 0, 0, 8, 0, 0, 0]
        );
        assert_eq!(
            decode_reclaim_net(&encode_reclaim_net(9, 2).unwrap()),
            Ok((9, 2))
        );
        assert_eq!(
            decode_reclaim_net(&encode_claim_net(9, 2).unwrap()),
            Err(Some(9))
        );
        assert_eq!(
            decode_claim_net(&encode_reclaim_net(9, 2).unwrap()),
            Err(Some(9))
        );
        assert_eq!(decode_reclaim_net(&[9, 0, 0, 0, 8, 0, 0]), Err(Some(9)));
        assert_eq!(decode_reclaim_net(&[9, 0]), Err(None));
        // the reply of a re-claim is a claim with no DMA VMO: the BAR, the domain and the interrupts
        let c = PciClaim {
            vendor: 0x1af4,
            device: 0x1041,
            bar_bytes: 0x4000,
            common: (0, 0x38),
            notify: (0x3000, 0x1000),
            notify_multiplier: 4,
            isr: (0x1000, 1),
            device_cfg: (0x2000, 0x20),
            dma_pages: FVec::new(),
            irqs: FVec::try_collect([
                PciIrq {
                    entry: 0,
                    what: IRQ_CONFIG,
                },
                PciIrq { entry: 1, what: 0 },
                PciIrq { entry: 2, what: 1 },
            ])
            .unwrap(),
        };
        let r = encode_claim_pci_reply(9, &c).unwrap();
        assert_eq!(
            decode_claim_pci_reply(&r),
            Ok((9, Status::Ok, Some(c.try_clone().unwrap())))
        );
        assert_eq!(c.handles(), 5);
        assert_eq!(
            c.irq(1),
            Some((4, 2)),
            "the transmit interrupt follows the domain"
        );
    }

    #[test]
    fn malformed_input_is_an_error_never_a_panic() {
        // Connect: same layout, its own op, index 0
        assert_eq!(decode_connect(&encode_connect(9).unwrap()), Ok(9));
        assert_eq!(op_of(&encode_connect(9).unwrap()), Some(OP_CONNECT));
        assert_eq!(
            decode_connect(&encode_open_block_at(9, 0).unwrap()),
            Err(Some(9))
        );
        assert_eq!(decode_request(&encode_connect(9).unwrap()), Err(Some(9)));
        let mut bad = encode_connect(9).unwrap().to_vec();
        bad[6] = 1; // a nonzero index
        assert_eq!(decode_connect(&bad), Err(Some(9)));
        assert_eq!(decode_connect(&[]), Err(None));
        assert_eq!(Status::from_i32(5), Some(Status::Quota));
        assert_eq!(Status::from_i32(7), Some(Status::NoMemory));
        assert_eq!(decode_request(&[]), Err(None));
        assert_eq!(decode_request(&[1, 2, 3, 4]), Err(Some(0x0403_0201)));
        assert_eq!(decode_request(&[5, 0, 0, 0, 9, 0, 0, 0]), Err(Some(5)));
        assert_eq!(decode_request(&[5, 0, 0, 0, 1, 0, 0, 0, 0]), Err(Some(5)));
        assert_eq!(decode_reply(&[0; 7]), None);
        assert_eq!(decode_reply(&[0, 0, 0, 0, 99, 0, 0, 0]), None);
    }
}
