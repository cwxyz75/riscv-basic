//! `blkd`: the virtio-blk driver (S6b, S6-SPEC section 4), a user-mode server for the block protocol (`proto::blk`), on a
//! `virtio-blk-pci` function behind the IOMMU (IOMMU10; IOMMU-SPEC 9 and 10).
//!
//! Authority, all of it handed over in the startup message by its supervisor (`devmgr`, which claimed the function for this driver's
//! job): a VMO over the BAR that holds the virtio structures (`BlkMmio`), a duplicate of the device's domain handle with IO_MAP and
//! IO_UNMAP only (`DeviceDomain`), its queue memory and its data buffer (`BlkQueueDma`, `BlkDma`: DMA VMOs with the `DMA` right,
//! charged to its job), the interrupt of the configuration change and of the request queue (`DeviceIrqConfig`, `DeviceIrqQueue(0)`:
//! wait and acknowledge, nothing else), and the channel it serves (`ServiceBlk`). Its second argument is the claim
//! (`proto::devmgr::encode_claim_arg`): where the virtio structures are inside the BAR and what each interrupt is for. No address
//! travels: the driver maps its two buffers into the domain itself and programs the device with the I/O addresses `iodomain_map`
//! returns, every time it starts (a restarted driver has a new domain, whose addresses it learns afresh). It holds no control right
//! on the domain, no MSI-X table, no configuration space and no physical address (Q-IOMMU-MODEL 3, Q-IOMMU-MSI 6).
//!
//! A request completes by **interrupt** only: the used ring is read after the queue's interrupt fired (there is no polling mode,
//! PL6). One request in flight at the device. A device that does not answer within two seconds gets TIMEOUT back to the client
//! and the driver exits, so its supervisor tears the claim down and a new driver gets the device afresh (IOMMU-SPEC 10.2).
//!
//! **The ring** (SIO3): a client that attaches (`OP_ATTACH`) gives two events and gets back a VMO holding a submission ring, a completion ring and
//! its data (OD380, OD383). Its submissions are served in order, a ring's worth at a time between the channels; the data is
//! copied between the ring's VMO and the data buffer. A ring lends this process no priority. Nothing in the VMO is trusted
//! (`kshared::ring`, `blk::ring::Entry::judge`): a ring that breaks the protocol ends its connection. **The VMO is this process's own** (OD383):
//! made and committed here, charged to the driver's job, and handed to the client without RESIZE, so nothing the client can do takes a page from
//! under this process or makes a touch of one wait (a client's own VMO could have been a pager's, or a child of one). A new one is made at every
//! attach, so that a holder of an earlier one sees nothing of the next; a connection attaches `blk::MAX_ATTACHES` times at most.
#![no_std]
#![no_main]

extern crate alloc;

use alloc::boxed::Box;
use alloc::vec::Vec;
use proto::blk::{self, ring::Entry, Op, Status};
use proto::devmgr::{self, PciClaim};
use proto::startup::Role;
use rt::abi::rights::{Rights, VmoRights};
use rt::abi::signals;
use rt::abi::status::Status as Sys;
use rt::ring::{ChannelBell, Consumer, Mapping, Producer, DOORBELL};
use rt::service::{self, Core, Req, Service};
use rt::startup::{self, EXIT_BAD_STARTUP, EXIT_NO_STARTUP};
use rt::sys;
use virtio::Transport;

/// Where the BAR, the queue page and the data buffer are mapped in this process.
const BAR_VA: u64 = 0x600_0000;
const RINGS_VA: u64 = 0x5f0_0000;
const DMA_VA: u64 = 0x500_0000;
const PF_RW: u64 = 3;
/// The largest BAR this driver maps (a virtio-blk-pci BAR is 16 KiB on QEMU).
const MAX_BAR: u64 = 1 << 20;
/// `iodomain_map`'s access: the device may read and write.
const IO_RW: u64 = 3;

// the data buffer's layout: the request header and the status byte in page 0, the data in the pages after it
const HDR: u64 = 0;
const STATUS_BYTE: u64 = 512;
const DATA: u64 = 4096;
/// The data buffer must hold the header page and the largest request.
const DMA_PAGES_MIN: u64 = 1 + (blk::MAX_IO_SECTORS as u64 * blk::SECTOR as u64).div_ceil(4096);

/// The queue size we would like; the device's own is taken when it is smaller (IOL4).
const QUEUE_SIZE: u16 = 8;
/// The least queue that serves one request (it takes three descriptors: 4 is the smallest power of two above three).
const QUEUE_LEAST: u16 = 4;
const PAGE: u64 = 4096;

/// VIRTIO_BLK_F_RO and VIRTIO_BLK_F_FLUSH (VIRTIO 1.x 5.2.3).
const F_RO: u64 = 1 << 5;
const F_FLUSH: u64 = 1 << 9;
const T_FLUSH: u32 = 4;

/// How long the device may take (ticks).
const TIMEOUT: u64 = 2000;
/// How long a reset may take to read back 0 (ticks).
const RESET_MS: u64 = 1000;

/// The BAR's registers, mapped at BAR_VA for `span` bytes: an access outside it, or not aligned, is not made (a read gives all
/// ones).
struct Bar {
    span: u64,
}

impl Bar {
    fn at(&self, off: u64, width: u64) -> Option<u64> {
        (off.is_multiple_of(width) && off.checked_add(width)? <= self.span).then_some(BAR_VA + off)
    }
}

impl virtio::Regs for Bar {
    fn read8(&self, off: u64) -> u8 {
        // SAFETY: BAR_VA maps the BAR VMO (`span` bytes, device memory) read-write for as long as the driver runs (`app_main`), and
        // `at` gives an address only when the access lies inside it and is aligned.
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

/// The queue page, mapped read-write at RINGS_VA: every offset is kept inside it.
struct Rings;

impl Rings {
    fn at(off: u64) -> u64 {
        RINGS_VA + (off % PAGE)
    }
}

impl virtio::Mem for Rings {
    fn read16(&self, off: u64) -> u16 {
        // SAFETY: `at` keeps the address inside the page mapped read-write at RINGS_VA (`app_main`); the queue layout aligns it.
        unsafe { core::ptr::read_volatile(Self::at(off & !1) as *const u16) }
    }
    fn read32(&self, off: u64) -> u32 {
        // SAFETY: as `read16`.
        unsafe { core::ptr::read_volatile(Self::at(off & !3) as *const u32) }
    }
    fn write16(&mut self, off: u64, v: u16) {
        // SAFETY: as `read16`.
        unsafe { core::ptr::write_volatile(Self::at(off & !1) as *mut u16, v) }
    }
    fn write32(&mut self, off: u64, v: u32) {
        // SAFETY: as `read16`.
        unsafe { core::ptr::write_volatile(Self::at(off & !3) as *mut u32, v) }
    }
    fn write64(&mut self, off: u64, v: u64) {
        // SAFETY: as `read16`.
        unsafe { core::ptr::write_volatile(Self::at(off & !7) as *mut u64, v) }
    }
}

/// The data buffer, mapped read-write at DMA_VA for `pages` pages: every access stays inside it.
fn dma_write(off: u64, bytes: &[u8], pages: u64) {
    for (i, b) in bytes.iter().enumerate() {
        let at = off + i as u64;
        if at < pages * PAGE {
            // SAFETY: DMA_VA maps the data buffer read-write for `pages` pages (`app_main`), and `at` is inside it.
            unsafe { core::ptr::write_volatile((DMA_VA + at) as *mut u8, *b) };
        }
    }
}

fn dma_read(off: u64, out: &mut [u8], pages: u64) {
    for (i, b) in out.iter_mut().enumerate() {
        let at = off + i as u64;
        *b = if at < pages * PAGE {
            // SAFETY: as `dma_write`.
            unsafe { core::ptr::read_volatile((DMA_VA + at) as *const u8) }
        } else {
            0
        };
    }
}

struct Dev {
    t: virtio::PciTransport<Bar>,
    q: virtio::SplitQueue,
    /// The data buffer's I/O address (what `iodomain_map` returned) and its pages.
    data_io: u64,
    data_pages: u64,
    config_irq: u64,
    queue_irq: u64,
    sectors: u64,
    read_only: bool,
    flush: bool,
}

impl Dev {
    /// The capacity, re-read when the device said its configuration changed (its interrupt fired since the last request).
    fn config_changed(&mut self) {
        if sys::object_signals(self.config_irq).a1 as u32 & signals::INTERRUPT != 0 {
            sys::interrupt_ack(self.config_irq);
            self.sectors = capacity(&self.t);
        }
    }

    /// Run one request: `kind` with `data_len` bytes of data already in (writes) or to come back (reads) at `DATA`. `Err` only for
    /// a device that never answered, or answered with something that is not this request.
    fn run(&mut self, kind: u32, sector: u64, data_len: u64) -> Result<Status, ()> {
        let pages = self.data_pages;
        dma_write(HDR, &virtio::blk::header(kind, sector), pages);
        dma_write(STATUS_BYTE, &[0xff], pages);
        // (a fixed array: a request allocates nothing)
        let mut chain = [virtio::Buf {
            addr: 0,
            len: 0,
            device_writes: false,
        }; 3];
        let mut n = 0;
        chain[n] = virtio::Buf {
            addr: self.data_io + HDR,
            len: virtio::blk::HEADER_BYTES,
            device_writes: false,
        };
        n += 1;
        if data_len > 0 {
            chain[n] = virtio::Buf {
                addr: self.data_io + DATA,
                len: data_len as u32,
                device_writes: kind == virtio::blk::T_IN,
            };
            n += 1;
        }
        chain[n] = virtio::Buf {
            addr: self.data_io + STATUS_BYTE,
            len: 1,
            device_writes: true,
        };
        n += 1;
        let head = self.q.add(&mut Rings, &chain[..n], true).map_err(|_| ())?;
        self.t.notify(0);
        // the used ring is read only once the queue's interrupt fired (a spurious one, or a stale one, finds nothing and waits on)
        let deadline = sys::clock_get() + TIMEOUT;
        loop {
            let r = sys::object_wait(self.queue_irq, signals::INTERRUPT, deadline);
            if r.status() != Some(Sys::Ok) {
                return Err(());
            }
            sys::interrupt_ack(self.queue_irq);
            match self.q.take_used(&Rings) {
                Ok(Some((id, _))) if id == head => break,
                Ok(Some(_)) | Err(_) => return Err(()),
                Ok(None) => {}
            }
        }
        let mut st = [0xffu8];
        dma_read(STATUS_BYTE, &mut st, pages);
        Ok(if st[0] == virtio::blk::S_OK {
            Status::Ok
        } else {
            Status::IoError
        })
    }

    /// One submission of a ring whose data area (`data_bytes` bytes) is mapped at `data`. `Err` as for `run`.
    fn ring_request(&mut self, e: &Entry, data: u64, data_bytes: u32) -> Result<Status, ()> {
        self.config_changed();
        let st = e.judge(self.sectors, self.read_only, data_bytes);
        if st != Status::Ok {
            return Ok(st);
        }
        // (`judge` keeps the range inside the data area)
        let shared = data + u64::from(e.data_off);
        let len = u64::from(e.count) * blk::SECTOR as u64;
        match e.op {
            blk::OP_READ => {
                let st = self.run(virtio::blk::T_IN, e.sector, len)?;
                if st == Status::Ok {
                    copy(DMA_VA + DATA, shared, len);
                }
                Ok(st)
            }
            blk::OP_WRITE => {
                copy(shared, DMA_VA + DATA, len);
                self.run(virtio::blk::T_OUT, e.sector, len)
            }
            // (`judge` lets only a flush through besides)
            _ if self.flush => self.run(T_FLUSH, 0, 0),
            _ => Ok(Status::Ok),
        }
    }

    fn serve(&mut self, req: &blk::Request<'_>) -> Result<(Status, Vec<u8>), ()> {
        self.config_changed();
        match &req.op {
            Op::Info => {
                let info = blk::Info {
                    sectors: self.sectors,
                    sector_size: blk::SECTOR as u32,
                    read_only: self.read_only,
                    max_io: blk::CHANNEL_IO_SECTORS,
                };
                // (built without an abort: a heap that cannot hold the 20 bytes answers NO_MEMORY)
                let bytes = blk::info_bytes(&info);
                let mut body = Vec::new();
                if body.try_reserve_exact(bytes.len()).is_err() {
                    return Ok((Status::NoMemory, Vec::new()));
                }
                body.extend_from_slice(&bytes);
                Ok((Status::Ok, body))
            }
            // (an attach is the server's: it comes with handles, `BlkServer::request`)
            Op::Attach { .. } => Ok((Status::BadRequest, Vec::new())),
            Op::Flush => {
                if self.read_only {
                    return Ok((Status::ReadOnly, Vec::new()));
                }
                if !self.flush {
                    return Ok((Status::Ok, Vec::new())); // a device with no cache to flush
                }
                Ok((self.run(T_FLUSH, 0, 0)?, Vec::new()))
            }
            Op::Read { sector, count } => {
                let st = blk::check(
                    self.sectors,
                    self.read_only,
                    false,
                    *sector,
                    *count,
                    blk::CHANNEL_IO_SECTORS,
                );
                if st != Status::Ok {
                    return Ok((st, Vec::new()));
                }
                let len = u64::from(*count) * blk::SECTOR as u64;
                let st = self.run(virtio::blk::T_IN, *sector, len)?;
                if st != Status::Ok {
                    return Ok((st, Vec::new()));
                }
                // (the heap's refusal is a plain NO_MEMORY: the device read is not repeated wrongly by a retry, QDEF0)
                let mut data = Vec::new();
                if data.try_reserve_exact(len as usize).is_err() {
                    return Ok((Status::NoMemory, Vec::new()));
                }
                data.resize(len as usize, 0);
                dma_read(DATA, &mut data, self.data_pages);
                Ok((Status::Ok, data))
            }
            Op::Write {
                sector,
                count,
                data,
            } => {
                let st = blk::check(
                    self.sectors,
                    self.read_only,
                    true,
                    *sector,
                    *count,
                    blk::CHANNEL_IO_SECTORS,
                );
                if st != Status::Ok {
                    return Ok((st, Vec::new()));
                }
                dma_write(DATA, data, self.data_pages);
                Ok((
                    self.run(virtio::blk::T_OUT, *sector, data.len() as u64)?,
                    Vec::new(),
                ))
            }
        }
    }
}

/// Copy `len` bytes (a multiple of 8) between the data buffer and a client's shared data, both 8-aligned, a word at a time:
/// the client's side of the copy is memory another process can write whenever it likes.
fn copy(from: u64, to: u64, len: u64) {
    for at in (0..len).step_by(8) {
        // SAFETY: the callers give a range inside the data buffer (`DMA_PAGES_MIN` covers the largest request) and one inside a
        // ring's mapped data area (`blk::ring::Entry::judge`), both aligned to 8 (sector offsets), mapped read-write.
        unsafe {
            core::ptr::write_volatile(
                (to + at) as *mut u64,
                core::ptr::read_volatile((from + at) as *const u64),
            )
        };
    }
}

/// One client's ring: its VMO mapped here, and the connection's channel, whose signal bit is the doorbell both ways (OD397).
struct Ring {
    va: u64,
    data_bytes: u32,
    sq: Consumer<Mapping>,
    cq: Producer<Mapping>,
    /// This side's end of the connection (the connection's: not closed here). The client rings its bit when it has submitted; this process
    /// rings its own bit too, to come back to a ring with more in it; and it rings the client's when it has completed.
    channel: u64,
    port: u64,
    key: u64,
}

impl Ring {
    /// Make the ring's VMO and both rings' headers, and watch the connection's `channel` for the client's doorbell (EDGE) on `port` under `key`:
    /// the ring and the handle the client gets.
    fn attach(channel: u64, data_bytes: u32, port: u64, key: u64) -> Option<(Ring, u64)> {
        let built = Ring::make(data_bytes).and_then(|(va, theirs)| {
            // SAFETY: the mapping of at least `DATA_OFFSET` bytes made just now; it is unmapped when the `Ring` is dropped (or
            // below, if there is none), and the rings' words are touched through these two only.
            let (sq, cq) = unsafe {
                (
                    Mapping::new(va as usize, blk::ring::CQ_OFFSET),
                    Mapping::new(va as usize + blk::ring::CQ_OFFSET, blk::ring::CQ_OFFSET),
                )
            };
            let shapes = rt::blk::sq_shape().zip(rt::blk::cq_shape());
            let ends = shapes.and_then(|(s, c)| {
                s.create(&sq).ok()?;
                c.create(&cq).ok()?;
                Some((Consumer::attach(sq, s).ok()?, Producer::attach(cq, c).ok()?))
            });
            match ends {
                Some((sq, cq)) => Some((va, sq, cq, theirs)),
                None => {
                    unmap(va);
                    sys::handle_close(theirs);
                    None
                }
            }
        });
        let (va, sq, cq, theirs) = built?;
        let ring = Ring {
            va,
            data_bytes,
            sq,
            cq,
            channel,
            port,
            key,
        };
        // (empty: the client's first submission rings; the binding comes first, so that a ring is an edge it sees)
        let _ = ring.sq.announce();
        if sys::port_bind_flags(port, channel, DOORBELL, key, rt::abi::port_flags::EDGE).status != 0
        {
            sys::handle_close(theirs);
            return None;
        }
        Some((ring, theirs))
    }

    /// The VMO of a ring with `data_bytes` of data, committed and mapped here: its address and the client's handle to it (READ, WRITE, MAP and
    /// TRANSFER: no RESIZE, no DUPLICATE).
    fn make(data_bytes: u32) -> Option<(u64, u64)> {
        if data_bytes == 0 || data_bytes > blk::ring::MAX_DATA || !data_bytes.is_multiple_of(4096) {
            return None;
        }
        let bytes = blk::ring::DATA_OFFSET as u64 + u64::from(data_bytes);
        let v = sys::vmo_create(bytes / PAGE);
        if v.status != 0 {
            return None;
        }
        let vmo = v.a1 as u64;
        // (a stranger's job maps it, so it is committed now: V1. At most 258 pages, one call)
        let me = sys::process_self().a1 as u64;
        let mut mapped = None;
        if sys::vmo_commit(vmo, 0, bytes).status == 0 {
            let m = sys::process_map_anywhere(me, vmo, 0, bytes, PF_RW);
            mapped = (m.status == 0).then_some(m.a1 as u64);
        }
        sys::handle_close(me);
        let rights = Rights::READ.0 | Rights::WRITE.0 | VmoRights::MAP.bits() | Rights::TRANSFER.0;
        let theirs = mapped.and_then(|va| {
            let d = sys::handle_duplicate(vmo, rights);
            if d.status != 0 {
                unmap(va);
                return None;
            }
            Some((va, d.a1 as u64))
        });
        sys::handle_close(vmo);
        theirs
    }

    /// Serve what has been submitted, at most a ring's worth: the rest is come back to by the port. `Ok(false)`: the client
    /// broke the protocol. `Err`: the device never answered (its submission has its TIMEOUT).
    fn serve(&mut self, dev: &mut Dev) -> Result<bool, ()> {
        self.sq.awake();
        let bell = ChannelBell::ringer(self.channel, DOORBELL);
        for _ in 0..blk::ring::ENTRIES {
            let mut words = [0u32; blk::ring::REQ_WORDS];
            match self.sq.try_recv(&mut words, &bell) {
                Ok(true) => {}
                Ok(false) if self.sq.announce() => return Ok(true),
                Ok(false) => continue,
                Err(_) => return Ok(false),
            }
            let entry = Entry::from_words(&words);
            let data = self.va + blk::ring::DATA_OFFSET as u64;
            let done = dev.ring_request(&entry, data, self.data_bytes);
            let status = done.unwrap_or(Status::Timeout);
            // (never full for a client that keeps to the protocol: it has no more out than the ring holds)
            let sent = self
                .cq
                .try_send(&blk::ring::completion(entry.id, status), &bell);
            done?;
            if sent.is_err() {
                return Ok(false);
            }
        }
        // (more may be waiting: an edge for our own binding brings the port back to this ring)
        bell.ring_self();
        Ok(true)
    }
}

fn unmap(va: u64) {
    let me = sys::process_self().a1 as u64;
    sys::process_unmap(me, va);
    sys::handle_close(me);
}

impl Drop for Ring {
    fn drop(&mut self) {
        sys::port_unbind(self.port, self.key);
        unmap(self.va);
    }
}

/// The device's capacity in sectors (its configuration's first field).
fn capacity(t: &virtio::PciTransport<Bar>) -> u64 {
    let lo = t.config_read32(virtio::blk::CONFIG_CAPACITY).unwrap_or(0);
    let hi = t
        .config_read32(virtio::blk::CONFIG_CAPACITY + 4)
        .unwrap_or(0);
    u64::from(lo) | (u64::from(hi) << 32)
}

fn map(process: u64, vmo: u64, va: u64, bytes: u64) -> bool {
    sys::process_map(process, vmo, va, 0, bytes, PF_RW).status() == Some(Sys::Ok)
}

/// The pages of a VMO, if it is a whole number of them.
fn pages_of(vmo: u64) -> Option<u64> {
    let r = sys::vmo_size(vmo);
    let bytes = r.a1 as u64;
    (r.status() == Some(Sys::Ok) && bytes > 0 && bytes.is_multiple_of(PAGE)).then_some(bytes / PAGE)
}

/// Bring the device up from its handles (see the header comment); `Err` is the exit code.
fn bring_up(
    claim: &PciClaim,
    (bar, dom, rings, data, config_irq, queue_irq): (u64, u64, u64, u64, u64, u64),
) -> Result<Dev, i32> {
    if (claim.vendor, claim.device) != (0x1af4, 0x1042) {
        return Err(20); // not a modern virtio-blk-pci function
    }
    let (Some((_, config_entry)), Some((_, queue_entry))) =
        (claim.irq(devmgr::IRQ_CONFIG), claim.irq(0))
    else {
        return Err(3);
    };
    if claim.bar_bytes == 0 || claim.bar_bytes > MAX_BAR || !claim.bar_bytes.is_multiple_of(PAGE) {
        return Err(3);
    }
    let (Some(rings_pages), Some(data_pages)) = (pages_of(rings), pages_of(data)) else {
        return Err(3);
    };
    // (the data buffer must fit below the queue page's mapping)
    if !(DMA_PAGES_MIN..=(RINGS_VA - DMA_VA) / PAGE).contains(&data_pages) {
        return Err(3);
    }
    let me = sys::process_self().a1 as u64;
    let mapped = map(me, bar, BAR_VA, claim.bar_bytes)
        && map(me, rings, RINGS_VA, PAGE)
        && map(me, data, DMA_VA, data_pages * PAGE);
    sys::handle_close(me);
    if !mapped || rings_pages < 1 {
        return Err(4);
    }
    // the buffers go into the domain here, at addresses the kernel chooses: the device is programmed with what came back
    let rings_io = sys::iodomain_map(dom, rings, 0, 1, IO_RW);
    let data_io = sys::iodomain_map(dom, data, 0, data_pages, IO_RW);
    if rings_io.status() != Some(Sys::Ok) || data_io.status() != Some(Sys::Ok) {
        return Err(5);
    }
    let (rings_io, data_io) = (rings_io.a1 as u64, data_io.a1 as u64);
    let mut t = virtio::PciTransport::new(
        Bar {
            span: claim.bar_bytes,
        },
        virtio::PciLocations {
            common: u64::from(claim.common.0),
            notify: u64::from(claim.notify.0),
            notify_len: u64::from(claim.notify.1),
            notify_multiplier: claim.notify_multiplier,
            isr: u64::from(claim.isr.0),
            device: (claim.device_cfg.1 != 0)
                .then(|| (u64::from(claim.device_cfg.0), u64::from(claim.device_cfg.1))),
        },
    );
    // the supervisor reset the device at the claim; reset again (a driver starts from a known state) and wait for it: only then is
    // nothing of an earlier driver's queue in use
    let until = sys::clock_get() + RESET_MS;
    if t.reset(&mut || sys::clock_get() < until).is_err() {
        return Err(24);
    }
    // zero the queue page: the ring indexes start at 0
    for i in 0..PAGE / 8 {
        virtio::Mem::write64(&mut Rings, 8 * i, 0);
    }
    let features = t.negotiate(F_RO | F_FLUSH).map_err(|_| 21)?;
    t.set_config_vector(config_entry).map_err(|_| 22)?;
    // the device's size when it is smaller than ours (IOL4); one request takes three descriptors, so four is the least
    let size = virtio::queue_size(QUEUE_SIZE, t.queue_max(0), QUEUE_LEAST).ok_or(23)?;
    let q = virtio::SplitQueue::new(size, rings_io, PAGE).map_err(|_| 23)?;
    t.setup_queue(0, size, q.addresses(), queue_entry)
        .map_err(|_| 23)?;
    t.driver_ok();
    let sectors = capacity(&t);
    Ok(Dev {
        t,
        q,
        data_io,
        data_pages,
        config_irq,
        queue_irq,
        sectors,
        read_only: features & F_RO != 0,
        flush: features & F_FLUSH != 0,
    })
}

/// The exit code of a driver that could not take the pager's priority ceiling (OD395).
const EXIT_NO_CEILING: i32 = 60;

#[no_mangle]
pub fn app_main() -> i32 {
    // (OD395: the pager's priority ceiling, first thing, before anything is read. No job of a launch caps below 21 (see `fsd`): a refusal is a fault of the setup, so the driver says so and stops)
    if let Err(st) = rt::sys::raise_to_pager_ceiling() {
        rt::println!(
            "blkd: exit {EXIT_NO_CEILING}: thread_set_sched(0, {}, 0) refused (status {st}): a request would wait behind busy programs",
            rt::sys::PAGER_CEILING
        );
        return EXIT_NO_CEILING;
    }
    let env = match startup::read() {
        Ok(e) => e,
        Err(startup::EnvError::NoMessage) => return EXIT_NO_STARTUP,
        Err(_) => return EXIT_BAD_STARTUP,
    };
    let Some(claim) = env
        .startup
        .args
        .get(1)
        .and_then(|a| devmgr::decode_claim_arg(a).ok())
    else {
        return 3;
    };
    let h = |r| env.handle(r);
    let (
        Some(bar),
        Some(dom),
        Some(rings),
        Some(data),
        Some(config_irq),
        Some(queue_irq),
        Some(chan),
    ) = (
        h(Role::BlkMmio),
        h(Role::DeviceDomain),
        h(Role::BlkQueueDma),
        h(Role::BlkDma),
        h(Role::DeviceIrqConfig),
        h(Role::DeviceIrqQueue(0)),
        h(Role::ServiceBlk),
    )
    else {
        return 3;
    };
    let dev = match bring_up(&claim, (bar, dom, rings, data, config_irq, queue_irq)) {
        Ok(d) => d,
        Err(c) => return c,
    };
    // room for any message the kernel can queue, handles included: nothing a client sends can be left stuck at the head of the
    // queue
    let p = sys::port_create();
    if p.status != 0 {
        return 7;
    }
    let mut server = BlkServer {
        core: Core::new(
            p.a1 as u64,
            POOL,
            rt::abi::limits::MAX_MSG_BYTES,
            rt::abi::limits::MAX_MSG_HANDLES,
            HOLD_TIMEOUT,
            rt::service::Frame::Blk,
        ),
        dev,
    };
    if server
        .core
        .add_conn(chan, svc::ROOT, Conn::default())
        .is_none()
    {
        return 9;
    }
    service::run(&mut server)
}

/// The service's total pool: one client, with room for a supervisor's probe.
const POOL: svc::Limits = svc::Limits {
    conns: 4,
    held_bytes: 1024 * 1024,
    inflight: 1,
    stream_bytes: 0,
    file_bytes: u32::MAX,
};
/// A reply the client has no room for is kept this long (ticks) before the connection is dropped.
const HOLD_TIMEOUT: u64 = 30_000;

/// The port key of the ring of connection `key`.
const RING_KEY: u64 = 1 << 63;

/// A connection's ring, and how often it has asked for one.
#[derive(Default)]
struct Conn {
    ring: Option<Box<Ring>>,
    attaches: u32,
}

struct BlkServer {
    core: Core<Conn>,
    dev: Dev,
}

impl BlkServer {
    /// Give connection `key` a new ring (in place of any it had): the handle of its VMO, for the reply. An attach brings no handle.
    fn attach(&mut self, key: u64, data_bytes: u32, hs: &[u64]) -> Result<u64, Status> {
        let refuse = |hs: &[u64]| {
            for &h in hs {
                sys::handle_close(h);
            }
            Err(Status::BadRequest)
        };
        if !hs.is_empty() {
            return refuse(hs);
        }
        let port = self.core.port();
        let Some(channel) = self.core.channel_of(key) else {
            return refuse(hs);
        };
        let Some(conn) = self.core.conn_mut(key) else {
            return refuse(hs);
        };
        if conn.attaches >= blk::MAX_ATTACHES {
            return refuse(hs);
        }
        conn.attaches += 1;
        conn.ring = None; // (unbinds the old ring's key first)
        match Ring::attach(channel, data_bytes, port, RING_KEY | key) {
            Some((ring, theirs)) => match try_box(ring) {
                Ok(b) => {
                    conn.ring = Some(b);
                    Ok(theirs)
                }
                // (no room for the ring's record: dropping it unbinds and unmaps, and the client's handle is closed; the reply is NO_MEMORY and the
                // connection lives)
                Err(ring) => {
                    drop(ring);
                    sys::handle_close(theirs);
                    Err(Status::NoMemory)
                }
            },
            None => Err(Status::BadRequest),
        }
    }
}

/// `Box::new` that reports a refused allocation: the value comes back.
fn try_box<T>(v: T) -> Result<Box<T>, T> {
    let layout = core::alloc::Layout::new::<T>();
    if layout.size() == 0 {
        return Ok(Box::new(v));
    }
    // SAFETY: the layout has a non-zero size; on success the block is written once with `v` and handed to `Box::from_raw`, which owns it and frees it
    // with the same layout (the global allocator's, as `Box::new` uses).
    unsafe {
        let p = alloc::alloc::alloc(layout) as *mut T;
        if p.is_null() {
            return Err(v);
        }
        p.write(v);
        Ok(Box::from_raw(p))
    }
}

/// A reply built without an abort (`proto::blk::try_encode_reply`): the reply, or the header with NO_MEMORY, or nothing.
fn reply_bytes(txid: u32, st: Status, body: &[u8]) -> Option<falloc::FVec<u8>> {
    blk::try_encode_reply(txid, st, body)
}

impl Service for BlkServer {
    type Conn = Conn;

    fn core(&mut self) -> &mut Core<Conn> {
        &mut self.core
    }

    fn other_event(&mut self, event_key: u64, _observed: u32) {
        let key = event_key & !RING_KEY;
        let Some(ring) = self.core.conn_mut(key).and_then(|c| c.ring.as_mut()) else {
            return;
        };
        match ring.serve(&mut self.dev) {
            Ok(true) => {}
            Ok(false) => self.core.close_conn(key),
            // the device is not answering: end, so the supervisor tears the claim down and restarts us
            Err(()) => self.core.exit_with(10),
        }
    }

    fn request(&mut self, rq: Req, msg: &[u8], hs: &[u64]) {
        let key = rq.key;
        if let Ok(blk::Request {
            txid,
            op: Op::Attach { data_bytes },
        }) = blk::decode_request(msg)
        {
            let (st, vmo) = match self.attach(key, data_bytes, hs) {
                Ok(vmo) => (Status::Ok, Some(vmo)),
                Err(st) => (st, None),
            };
            let max = blk::MAX_IO_SECTORS.to_le_bytes();
            let body: &[u8] = if vmo.is_some() { &max } else { &[] };
            match reply_bytes(txid, st, body) {
                // (the full reply, or the header alone with NO_MEMORY: a refusal that carries a VMO would hand over what the client did not get an
                // answer for, so the attach is undone: the handle is closed and the connection ends)
                Some(b) if b.len() == blk::REPLY_HEADER + body.len() => {
                    let _ = self.core.reply(rq, b, vmo);
                }
                Some(_) | None if vmo.is_some() => {
                    if let Some(v) = vmo {
                        sys::handle_close(v);
                    }
                    self.core.close_conn(key);
                }
                Some(b) => {
                    let _ = self.core.reply(rq, b, None);
                }
                None => {
                    if let Some(v) = vmo {
                        sys::handle_close(v);
                    }
                    self.core.close_conn(key);
                }
            }
            return;
        }
        // no other request carries handles: close whatever came (authority we did not ask for)
        for &h in hs {
            sys::handle_close(h);
        }
        let decoded = if hs.is_empty() {
            blk::decode_request(msg)
        } else {
            Err(blk::Malformed {
                txid: msg
                    .get(..4)
                    .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]])),
            })
        };
        let reply = match decoded {
            Ok(req) => match self.dev.serve(&req) {
                Ok((st, body)) => reply_bytes(req.txid, st, &body),
                Err(()) => {
                    if let Some(b) = reply_bytes(req.txid, Status::Timeout, &[]) {
                        let _ = self.core.reply(rq, b, None);
                    }
                    // the device is not answering: end, so the supervisor tears the claim down and restarts us
                    self.core.exit_with(10);
                    return;
                }
            },
            Err(m) => match m.txid {
                Some(t) => reply_bytes(t, Status::BadRequest, &[]),
                None => return,
            },
        };
        // (out of memory even for the header: the connection ends, the server does not)
        match reply {
            Some(b) => {
                let _ = self.core.reply(rq, b, None);
            }
            None => self.core.close_conn(key),
        }
    }

    fn closed(&mut self, _conn: Conn) {}
}
