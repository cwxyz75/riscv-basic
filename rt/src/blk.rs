//! A client of the block protocol (`proto::blk`): a filesystem's 4 KiB blocks to a block driver, by two ways (SIO3).
//!
//! **A call that waits** ([`fsfmt::Device`]) is a `channel_call`: the driver is the one thread waited for, so it is lent the
//! caller's priority (DC1; CONCURRENCY rule 3).
//!
//! **A read left outstanding** ([`BlkDevice::start_read`], [`BlkDevice::completion`]) goes by a ring (`rt::ring`), with its data
//! in a VMO of this client's own, and lends nothing (OD380): for a caller that has other work meanwhile.
//!
//! A wait ends with the answer or with the driver's death, never by a deadline (the driver bounds its own wait for the device).
//! Any failure of the channel, the ring or the driver is an I/O error: the filesystem above never retries (FS-SPEC section 3).
//! The two ways are not ordered against each other: a read outstanding across a write may bring either bytes, and the caller
//! drops it (`doofs::bcache`).
//!
//! **A side that waits for the completion event with reads outstanding** (a service loop): call `completion(false, ..)` until it
//! answers false. That call has then announced itself to the driver, which raises [`BlkDevice::completion_event`] at the next
//! completion.

extern crate alloc;

use crate::ring::{Consumer, EventBell, Kind, Mapping, Producer, Shape, Wait};
use crate::sys;
use abi::rights::{Rights, VmoRights};
use abi::status::Status as Sys;
use alloc::vec::Vec;
use fsfmt::{DevError, Device, BLOCK};
use proto::blk::{self, ring::Entry, Op, Status, SECTOR};

/// Sectors in one filesystem block.
const PER_BLOCK: u32 = (BLOCK / SECTOR) as u32;

/// The data bytes of a client's ring (SIO3): 64 blocks, of which one request takes neighbours.
pub const DATA_BYTES: u32 = 256 * 1024;
const UNITS: u32 = DATA_BYTES / BLOCK as u32;
const SLOTS: usize = blk::ring::ENTRIES as usize;
/// The bits of a request id that name its slot. Bit 31 stays clear (OD379).
const SLOT_BITS: u32 = 5;
const SEQ_MASK: u32 = 0x7fff_ffff >> SLOT_BITS;
const MAP_READ: u64 = 1;
const MAP_WRITE: u64 = 2;
/// The largest reply to a request on the channel: a block read.
const REPLY_MAX: usize = blk::REPLY_HEADER + BLOCK;

/// Where the blocks of a completed read go: each block's number, and its bytes or the failure.
pub type Sink<'a> = dyn FnMut(u64, Result<&[u8; BLOCK], DevError>) + 'a;

/// The submission ring's shape (the client produces, the driver consumes) and the completion ring's (the other way).
pub fn sq_shape() -> Option<Shape> {
    Shape::new(Kind::Spsc, blk::ring::ENTRIES, blk::ring::REQ_WORDS)
}

pub fn cq_shape() -> Option<Shape> {
    Shape::new(Kind::Spsc, blk::ring::ENTRIES, blk::ring::CPL_WORDS)
}

/// The mapping of the rings and the data area, and the two events.
struct Area {
    va: u64,
    sq_event: u64,
    cq_event: u64,
}

impl Area {
    fn new(vmo: u64, bytes: usize) -> Option<Area> {
        let me = sys::process_self();
        if me.status != 0 {
            return None;
        }
        let m = sys::process_map_anywhere(me.a1 as u64, vmo, 0, bytes as u64, MAP_READ | MAP_WRITE);
        sys::handle_close(me.a1 as u64);
        if m.status != 0 {
            return None;
        }
        let mut area = Area {
            va: m.a1 as u64,
            sq_event: 0,
            cq_event: 0,
        };
        let (sq, cq) = (sys::event_create(), sys::event_create());
        if sq.status == 0 {
            area.sq_event = sq.a1 as u64;
        }
        if cq.status == 0 {
            area.cq_event = cq.a1 as u64;
        }
        (sq.status == 0 && cq.status == 0).then_some(area)
    }

    fn data(&self, unit: u32) -> *mut u8 {
        (self.va as usize + blk::ring::DATA_OFFSET + unit as usize * BLOCK) as *mut u8
    }

    /// The driver's handles of an attach, in its order: the VMO (no RESIZE), the event it waits on and the one it raises.
    fn handles(&self, vmo: u64) -> Option<[u64; blk::ATTACH_HANDLES]> {
        let vmo_rights = Rights::TRANSFER.0
            | Rights::READ.0
            | Rights::WRITE.0
            | Rights::INSPECT.0
            | VmoRights::MAP.bits();
        let event_rights = Rights::TRANSFER.0 | Rights::WAIT.0 | Rights::SIGNAL.0;
        let wanted = [
            (vmo, vmo_rights),
            (self.sq_event, event_rights),
            (self.cq_event, event_rights),
        ];
        let mut out = [0u64; blk::ATTACH_HANDLES];
        for (k, (h, rights)) in wanted.into_iter().enumerate() {
            let d = sys::handle_duplicate(h, rights);
            if d.status != 0 {
                for &h in &out[..k] {
                    sys::handle_close(h);
                }
                return None;
            }
            out[k] = d.a1 as u64;
        }
        Some(out)
    }
}

impl Drop for Area {
    fn drop(&mut self) {
        let me = sys::process_self();
        if me.status == 0 {
            sys::process_unmap(me.a1 as u64, self.va);
            sys::handle_close(me.a1 as u64);
        }
        for h in [self.sq_event, self.cq_event] {
            if h != 0 {
                sys::handle_close(h);
            }
        }
    }
}

#[derive(Clone, Copy)]
struct Slot {
    id: u32,
    /// The first filesystem block of the request, and how many.
    addr: u64,
    count: u32,
    unit: u32,
    /// Set by the completion.
    status: Option<Status>,
}

pub struct BlkDevice {
    ch: u64,
    blocks: u64,
    read_only: bool,
    sq: Producer<Mapping>,
    cq: Consumer<Mapping>,
    bell: EventBell,
    area: Area,
    slots: [Option<Slot>; SLOTS],
    /// Bit n: data block n is free.
    free: u64,
    seq: u32,
    dead: bool,
    /// A block taken out of the shared area: what a completion hands on.
    scratch: [u8; BLOCK],
    /// The channel's calls: the request and reply buffers, kept from call to call.
    txid: u32,
    req: Vec<u8>,
    rx: Vec<u8>,
}

/// `bits` (fewer than 64) ones from bit `at`.
fn run(at: u32, bits: u32) -> u64 {
    ((1u64 << bits) - 1) << at
}

impl BlkDevice {
    /// Ask the driver on `ch` for its size and attach a ring to it. The channel is used by this value from now on; it is not
    /// closed when the value is dropped (the caller may hand the device on: a later `open` replaces the ring).
    pub fn open(ch: u64) -> Option<BlkDevice> {
        let mut reply = [0u8; 64];
        let n = request(ch, 1, Op::Info, &[], &mut reply)?;
        let info = blk::decode_info(&reply[blk::REPLY_HEADER..n])?;
        if info.sector_size as usize != SECTOR {
            return None;
        }

        let (sq_shape, cq_shape) = (sq_shape()?, cq_shape()?);
        let bytes = blk::ring::DATA_OFFSET + DATA_BYTES as usize;
        let v = sys::vmo_create((bytes / BLOCK) as u64);
        if v.status != 0 {
            return None;
        }
        let vmo = v.a1 as u64;
        let area = Area::new(vmo, bytes);
        let Some(area) = area else {
            sys::handle_close(vmo);
            return None;
        };
        // the rings are made and the doorbell bound before the driver's handles are, so that a failure leaks none
        let rings = Self::rings(&area, ch, sq_shape, cq_shape);
        // the driver's duplicates are made before the VMO's handle is closed
        let sent = rings.as_ref().and_then(|_| area.handles(vmo));
        sys::handle_close(vmo);
        let (sq, cq, bell) = rings?;
        let sent = sent?;
        let mut reply = [0u8; 64];
        let attach = Op::Attach {
            data_bytes: DATA_BYTES,
        };
        let n = request(ch, 2, attach, &sent, &mut reply)?;
        let max = reply.get(blk::REPLY_HEADER..n)?;
        let max = u32::from_le_bytes(max.try_into().ok()?);
        // (a driver of the ring takes `MAX_IO_SECTORS`, which `start_read` keeps to)
        if max < blk::MAX_IO_SECTORS {
            return None;
        }
        Some(BlkDevice {
            ch,
            blocks: info.sectors / u64::from(PER_BLOCK),
            read_only: info.read_only,
            sq,
            cq,
            bell,
            area,
            slots: [None; SLOTS],
            free: u64::MAX,
            seq: 0,
            dead: false,
            scratch: [0; BLOCK],
            txid: 2,
            req: Vec::with_capacity(blk::REQ_HEADER + BLOCK),
            rx: alloc::vec![0u8; REPLY_MAX],
        })
    }

    /// The two rings made in the area's mapping, and the doorbell of this side.
    fn rings(
        area: &Area,
        ch: u64,
        sq_shape: Shape,
        cq_shape: Shape,
    ) -> Option<(Producer<Mapping>, Consumer<Mapping>, EventBell)> {
        // SAFETY: `area` maps `DATA_OFFSET` bytes and more read-write until it is dropped; the two mappings live in the same
        // `BlkDevice` as it (or go out of scope before it in `open`), and the rings' words are touched through them only.
        let (sq_map, cq_map) = unsafe {
            (
                Mapping::new(area.va as usize, blk::ring::CQ_OFFSET),
                Mapping::new(
                    area.va as usize + blk::ring::CQ_OFFSET,
                    blk::ring::CQ_OFFSET,
                ),
            )
        };
        sq_shape.create(&sq_map).ok()?;
        cq_shape.create(&cq_map).ok()?;
        let sq = Producer::attach(sq_map, sq_shape).ok()?;
        let cq = Consumer::attach(cq_map, cq_shape).ok()?;
        let bell = EventBell::bind(area.sq_event, area.cq_event, ch).ok()?;
        Some((sq, cq, bell))
    }

    pub fn read_only(&self) -> bool {
        self.read_only
    }

    /// The channel, to hand the device back (or close it).
    pub fn channel(&self) -> u64 {
        self.ch
    }

    /// The event the driver raises ([`crate::ring::DOORBELL`]) when it has completed a request: see the module's last paragraph.
    pub fn completion_event(&self) -> u64 {
        self.area.cq_event
    }

    /// Submit a request in `slot` with its data at block `unit` of the area.
    fn submit(
        &mut self,
        slot: usize,
        op: u16,
        addr: u64,
        count: u32,
        unit: u32,
    ) -> Result<(), DevError> {
        self.seq = self.seq.wrapping_add(1) & SEQ_MASK;
        let id = (self.seq << SLOT_BITS) | slot as u32;
        let entry = Entry {
            id,
            op,
            sector: addr * u64::from(PER_BLOCK),
            count: count * PER_BLOCK,
            data_off: unit * BLOCK as u32,
        };
        // (never full: there are no more requests out than the ring has entries)
        if self.sq.try_send(&entry.words(), &self.bell).is_err() {
            self.dead = true;
            return Err(DevError::Io);
        }
        self.slots[slot] = Some(Slot {
            id,
            addr,
            count,
            unit,
            status: None,
        });
        Ok(())
    }

    /// Take every completion the ring holds; true if there was one.
    fn drain(&mut self) -> Result<bool, DevError> {
        let mut any = false;
        loop {
            let mut words = [0u32; blk::ring::CPL_WORDS];
            match self.cq.try_recv(&mut words, &self.bell) {
                Ok(true) => {}
                Ok(false) => return Ok(any),
                Err(_) => break,
            }
            let Some((id, status)) = blk::ring::decode_completion(&words) else {
                break;
            };
            match &mut self.slots[id as usize % SLOTS] {
                Some(s) if s.id == id && s.status.is_none() => s.status = Some(status),
                _ => break,
            }
            any = true;
        }
        // a driver that answers what was not asked: nothing it says is believed again
        self.dead = true;
        Err(DevError::Io)
    }

    /// Take completions, sleeping for one if `wait`. `Ok(false)`: there is none, and the driver will raise the completion event
    /// at the next (the caller has a request out if `wait`).
    fn pump(&mut self, wait: bool) -> Result<bool, DevError> {
        if self.dead {
            return Err(DevError::Io);
        }
        loop {
            if self.drain()? {
                return Ok(true);
            }
            self.bell.clear();
            if !self.cq.announce() {
                continue;
            }
            if !wait {
                return Ok(false);
            }
            let slept = self.bell.sleep(u64::MAX);
            self.cq.awake();
            if !matches!(slept, Ok(Wait::Woken)) {
                // the driver has gone: what it completed before it went is still taken
                if self.drain()? {
                    return Ok(true);
                }
                self.dead = true;
                return Err(DevError::Io);
            }
        }
    }

    /// Start reading `count` neighbouring blocks from `addr`. `Ok(false)`: there is no room until a completion is taken;
    /// nothing was started.
    pub fn start_read(&mut self, addr: u64, count: u32) -> Result<bool, DevError> {
        if count == 0 || count > blk::MAX_IO_SECTORS / PER_BLOCK {
            return Err(DevError::Range);
        }
        if addr >= self.blocks || u64::from(count) > self.blocks - addr {
            return Err(DevError::Range);
        }
        if self.dead {
            return Err(DevError::Io);
        }
        let Some(slot) = self.slots.iter().position(Option::is_none) else {
            return Ok(false);
        };
        let Some(unit) = (0..=UNITS - count).find(|&u| self.free & run(u, count) == run(u, count))
        else {
            return Ok(false);
        };
        self.submit(slot, blk::OP_READ, addr, count, unit)?;
        self.free &= !run(unit, count);
        Ok(true)
    }

    /// Hand on the blocks of one completed read started by [`BlkDevice::start_read`], each to `block` with its number. False:
    /// none has completed (with `wait`: none is outstanding). A dead driver completes every outstanding read with an error.
    pub fn completion(&mut self, wait: bool, block: &mut Sink<'_>) -> bool {
        loop {
            let dead = self.dead;
            let done = self
                .slots
                .iter()
                .position(|s| matches!(s, Some(s) if s.status.is_some() || dead));
            if let Some(slot) = done {
                let Some(s) = self.slots[slot].take() else {
                    return false;
                };
                for k in 0..s.count {
                    if s.status == Some(Status::Ok) {
                        self.take(s.unit + k);
                        block(s.addr + u64::from(k), Ok(&self.scratch));
                    } else {
                        block(s.addr + u64::from(k), Err(DevError::Io));
                    }
                }
                self.free |= run(s.unit, s.count);
                return true;
            }
            if self.slots.iter().all(Option::is_none) {
                // nothing to wait for; the event must not stay raised under a loop that waits for it
                self.bell.clear();
                return false;
            }
            // (an error marks the device dead, and the next turn fails the reads)
            if matches!(self.pump(wait), Ok(false)) {
                return false;
            }
        }
    }

    /// The channel says the driver has gone (a service loop is told by its port): what it completed before it went is still
    /// handed on, and every other read fails.
    pub fn driver_gone(&mut self) {
        let _ = self.drain();
        self.dead = true;
    }

    /// Copy a block of the data area into `scratch`.
    fn take(&mut self, unit: u32) {
        // SAFETY: `unit` is a block of the data area, mapped while `area` lives. The driver wrote it before it published the
        // completion (release/acquire on the ring) and writes it no more. `scratch` is a block of this process's own.
        unsafe {
            core::ptr::copy_nonoverlapping(self.area.data(unit), self.scratch.as_mut_ptr(), BLOCK)
        }
    }

    /// One request on the channel, to its answer: the reply's body.
    fn call(&mut self, op: Op<'_>) -> Result<&[u8], DevError> {
        // (bit 31 stays clear, OD379)
        self.txid = self.txid.wrapping_add(1) & 0x7fff_ffff;
        blk::Request {
            txid: self.txid,
            op,
        }
        .encode_into(&mut self.req);
        let n = match channel_call(self.ch, &self.req, &[], &mut self.rx) {
            Ok(n) => n,
            Err(st) => {
                if st == Sys::PeerClosed.code() {
                    self.driver_gone();
                }
                return Err(DevError::Io);
            }
        };
        match self.rx.get(..n).and_then(blk::decode_reply) {
            Some((_, Status::Ok, body)) => Ok(body),
            _ => Err(DevError::Io),
        }
    }
}

/// `channel_call` with no deadline, the driver answering or dying: the reply's length.
fn channel_call(ch: u64, req: &[u8], send: &[u64], reply: &mut [u8]) -> Result<usize, i32> {
    let mut r = Err(Sys::Retry.code());
    // (RETRY: nothing was taken, call again now, KW1; the conflict is another call that is itself bounded)
    for _ in 0..1000 {
        r = crate::rpc::call(ch, req, send, reply, &mut [], u64::MAX);
        if r != Err(Sys::Retry.code()) {
            break;
        }
    }
    r.map(|(n, _)| n)
}

/// One request on the channel (the size question and the attach): the reply's length, if it says Ok. No deadline: the driver
/// answers or dies. The handles of `send` are gone when this returns, whatever it returns.
fn request(ch: u64, txid: u32, op: Op<'_>, send: &[u64], reply: &mut [u8]) -> Option<usize> {
    let bytes = blk::Request { txid, op }.encode();
    let Ok(n) = channel_call(ch, &bytes, send, reply) else {
        for &h in send {
            sys::handle_close(h);
        }
        return None;
    };
    let (_, status, _) = blk::decode_reply(&reply[..n])?;
    (status == Status::Ok).then_some(n)
}

impl Device for BlkDevice {
    fn blocks(&self) -> u64 {
        self.blocks
    }

    fn read(&mut self, addr: u64, buf: &mut [u8; BLOCK]) -> Result<(), DevError> {
        if addr >= self.blocks {
            return Err(DevError::Range);
        }
        let body = self.call(Op::Read {
            sector: addr * u64::from(PER_BLOCK),
            count: PER_BLOCK,
        })?;
        if body.len() != BLOCK {
            return Err(DevError::Io);
        }
        buf.copy_from_slice(body);
        Ok(())
    }

    fn write(&mut self, addr: u64, data: &[u8; BLOCK]) -> Result<(), DevError> {
        if addr >= self.blocks {
            return Err(DevError::Range);
        }
        self.call(Op::Write {
            sector: addr * u64::from(PER_BLOCK),
            count: PER_BLOCK,
            data,
        })
        .map(|_| ())
    }

    fn flush(&mut self) -> Result<(), DevError> {
        self.call(Op::Flush).map(|_| ())
    }
}
