//! The data path between the network driver and the stack (NET-SPEC 5): two pools of 128 packet slots, four rings of
//! (slot, length) entries over a shared page, a control header, and the slot-ownership state machines each side keeps.
//! Pure: the shared memory is reached through the [`Mem`] trait (raw volatile accesses in the processes, atomics in
//! the tests), so the ring logic, the validation of everything read from shared memory and the ownership rules are
//! host-tested, with loom and shuttle for the doorbell handshake. `no_std`, no `unsafe`.
//!
//! The indices and the waiting-flag protocol are `rt::ring`'s (`kshared::ring`, SIO1); what is netring's own is the
//! layout of NET-SPEC 5.3 (two waiting flags, each over two rings), the entry, its validation and the slot states.
//!
//! **Nothing read from shared memory is trusted**: a slot number must be below [`SLOTS`], a length at most
//! [`FRAME_MAX`] (and at least 14 for a received frame), and the slot must be in the state the reader's table says is
//! legal for that ring; anything else is a [`Violation`], counted by the caller and answered by a restart (5.4).
#![no_std]
#![forbid(unsafe_code)]

pub const SLOTS: usize = 128;
pub const SLOT_SIZE: usize = 2048;
/// The virtio-net header in front of every frame.
pub const HDR_LEN: usize = 12;
pub const FRAME_MAX: usize = 1514;
/// Receive slots are numbered `0..SLOTS`; so are transmit slots (separate pools).
pub const CAPACITY: usize = SLOTS;
pub const ENTRY_BYTES: usize = 8;

/// Control header field offsets (page 0 of the ring VMO).
pub mod ctl {
    pub const MAGIC: usize = 0;
    pub const VERSION: usize = 4;
    pub const GENERATION: usize = 8; // u64: low word at 8, high at 12
    pub const STATE: usize = 16;
    pub const LINK_UP: usize = 20;
    pub const SLOTS: usize = 24;
    pub const SLOT_SIZE: usize = 28;
    pub const HDR_LEN: usize = 32;
    pub const FRAME_MAX: usize = 36;
    pub const MAC: usize = 40; // 6 bytes at 40, padded to 48
    pub const NET_WAITING: usize = 48;
    pub const DRV_WAITING: usize = 52;
    /// The 64-bit counters start here, 8 bytes each.
    pub const STATS: usize = 64;
    pub const STATS_END: usize = 256;
    /// The ring indices: ring `r`'s producer at `INDICES + r * 128`, its consumer 64 bytes later.
    pub const INDICES: usize = 256;
    pub const MAGIC_VALUE: u32 = 0x5254_454e; // "NETR"
    pub const VERSION_VALUE: u32 = 1;
}

/// Page 1 of the ring VMO holds the four rings, 1024 bytes each.
pub const RINGS_BASE: usize = 4096;

/// `state` in the control header.
pub mod state {
    pub const NONE: u32 = 0;
    pub const DRIVER_READY: u32 = 1;
    pub const STACK_ATTACHED: u32 = 2;
}

/// The counters in the control header (index = position; each 8 bytes from `ctl::STATS`).
pub mod stat {
    pub const RX_FRAMES: usize = 0;
    pub const RX_DROPPED_RING_FULL: usize = 1;
    pub const RX_BAD_HEADER: usize = 2;
    pub const RX_BAD_LEN: usize = 3;
    pub const TX_FRAMES: usize = 4;
    pub const TX_DROPPED_NO_SLOT: usize = 5;
    pub const TX_DROPPED_DEVICE: usize = 6;
    pub const DOORBELLS_SENT: usize = 7;
    pub const DOORBELLS_SUPPRESSED: usize = 8;
    pub const RING_VIOLATIONS: usize = 9;
    /// Device work the driver's safety poll found with no vector signalled (IOMMU11): every completion should arrive by its
    /// interrupt, so a quiet run counts none, and a broken vector shows here rather than hiding behind the poll.
    pub const POLL_FOUND: usize = 10;
    pub const COUNT: usize = 11;
}

pub use kshared::ring::Mem;
use kshared::ring::{self, Indices};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum RingId {
    RxUsed = 0,
    RxFree = 1,
    TxReady = 2,
    TxDone = 3,
}

impl RingId {
    pub const ALL: [RingId; 4] = [
        RingId::RxUsed,
        RingId::RxFree,
        RingId::TxReady,
        RingId::TxDone,
    ];
    fn indices(self) -> Indices {
        let tail = ctl::INDICES + self as usize * 128;
        Indices {
            tail,
            head: tail + 64,
            records: RINGS_BASE + self as usize * CAPACITY * ENTRY_BYTES,
            capacity: CAPACITY as u32,
            words: ENTRY_BYTES / 4,
        }
    }
}

/// One ring entry: a slot and the frame length in it (without the virtio header).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Entry {
    pub slot: u32,
    pub len: u16,
}

/// Why a read from shared memory was refused.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Violation {
    SlotOutOfRange,
    LenTooBig,
    LenTooSmall,
    /// The slot is not in a state that allows this ring to carry it.
    WrongState,
    /// A producer found its ring full: impossible with 128 slots and honest peers.
    RingOverflow,
    /// An index claims more entries than the capacity.
    BadIndices,
}

/// A view of one ring over shared memory.
pub struct Ring<'a, M: Mem> {
    mem: &'a M,
    id: RingId,
}

impl<'a, M: Mem> Ring<'a, M> {
    pub fn new(mem: &'a M, id: RingId) -> Self {
        Ring { mem, id }
    }

    /// Entries waiting (producer less consumer), or `BadIndices` if the peer's index is nonsense.
    pub fn len(&self) -> Result<usize, Violation> {
        let ix = self.id.indices();
        ix.used(self.mem.load(ix.tail), self.mem.load(ix.head))
            .map(|n| n as usize)
            .map_err(|_| Violation::BadIndices)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == Ok(0)
    }

    /// Publish an entry (the producer).
    pub fn push(&self, e: Entry) -> Result<(), Violation> {
        let ix = self.id.indices();
        match ix.put(
            self.mem,
            self.mem.load(ix.tail),
            &[e.slot, u32::from(e.len)],
        ) {
            Ok(true) => Ok(()),
            _ => Err(Violation::RingOverflow),
        }
    }

    /// Take the next entry (the consumer), without validating it: the caller does (`validate`).
    pub fn pop(&self) -> Result<Option<Entry>, Violation> {
        let ix = self.id.indices();
        let mut w = [0u32; 2];
        match ix.take(self.mem, self.mem.load(ix.head), &mut w) {
            Ok(true) => Ok(Some(Entry {
                slot: w[0],
                len: w[1].min(u32::from(u16::MAX)) as u16,
            })),
            Ok(false) => Ok(None),
            Err(_) => Err(Violation::BadIndices),
        }
    }

    /// Reset both indices to zero (attach: the rings start empty). Only legal when the peer is not running.
    pub fn reset(&self) {
        let ix = self.id.indices();
        self.mem.store(ix.tail, 0);
        self.mem.store(ix.head, 0);
    }
}

/// The producer's half of the doorbell (5.5), **after** `Ring::push`: must the consumer be signalled? Only if the ring
/// consumer's waiting flag (at `waiting_off`) is set, whatever the ring held before (an earlier rule, "and only if the
/// ring was empty", loses a wakeup when it holds an entry the consumer has not seen). The doorbell is an event, which
/// latches, and the flag is the consumer's to clear.
pub fn must_signal<M: Mem>(mem: &M, waiting_off: usize) -> bool {
    ring::rung(mem, waiting_off)
}

/// Validate an entry read from `ring` (5.4): the slot in range, the length plausible.
pub fn validate(ring: RingId, e: Entry) -> Result<Entry, Violation> {
    if e.slot as usize >= SLOTS {
        return Err(Violation::SlotOutOfRange);
    }
    if usize::from(e.len) > FRAME_MAX {
        return Err(Violation::LenTooBig);
    }
    if ring == RingId::RxUsed && usize::from(e.len) < 14 {
        return Err(Violation::LenTooSmall);
    }
    Ok(e)
}

/// Where a slot is (5.4). Each side tracks the states it can know and treats the rest as "the peer's".
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Slot {
    /// The device has it (receive: posted; transmit: being sent).
    DeviceHas,
    /// The driver holds it (between device and ring).
    DriverHas,
    /// In a ring, waiting for the reader.
    InRing(RingId),
    /// The stack holds it (a received frame being processed, or a transmit frame being filled).
    StackHas,
    /// A transmit slot in the stack's free list.
    StackFree,
}

/// The slot table of one pool (receive or transmit): every slot's state, with the transitions of 5.4 as methods that
/// refuse an illegal one. Both sides keep one per pool and apply only the transitions they perform or observe.
pub struct Pool {
    state: [Slot; SLOTS],
}

impl Pool {
    /// A receive pool at attach: every slot is the device's (the driver posted them all).
    pub fn rx_posted() -> Pool {
        Pool {
            state: [Slot::DeviceHas; SLOTS],
        }
    }

    /// A transmit pool at attach: every slot is in the stack's free list.
    pub fn tx_free() -> Pool {
        Pool {
            state: [Slot::StackFree; SLOTS],
        }
    }

    pub fn get(&self, slot: u32) -> Option<Slot> {
        self.state.get(slot as usize).copied()
    }

    pub fn count(&self, s: Slot) -> usize {
        self.state.iter().filter(|&&x| x == s).count()
    }

    /// Move `slot` from `from` to `to`; `WrongState` unless it is in `from` (and `SlotOutOfRange` for a bad number).
    pub fn mv(&mut self, slot: u32, from: Slot, to: Slot) -> Result<(), Violation> {
        let s = self
            .state
            .get_mut(slot as usize)
            .ok_or(Violation::SlotOutOfRange)?;
        if *s != from {
            return Err(Violation::WrongState);
        }
        *s = to;
        Ok(())
    }
}

/// The control channel between the stack and the driver (NET-SPEC 5.6): `txid u32 | op u16 | pad u16 | body`.
pub mod msg {
    pub const OP_READY: u16 = 1;
    pub const OP_LINK: u16 = 2;
    pub const OP_ATTACH: u16 = 3;
    pub const OP_DETACH: u16 = 4;

    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    pub enum Msg {
        Ready {
            generation: u64,
            mac: [u8; 6],
            link: bool,
        },
        Link {
            link: bool,
        },
        Attach {
            generation: u64,
        },
        Detach,
    }

    pub const READY_LEN: usize = 24;
    pub const LINK_LEN: usize = 12;
    pub const ATTACH_LEN: usize = 16;
    pub const DETACH_LEN: usize = 8;

    fn head(b: &mut [u8], txid: u32, op: u16) {
        b[0..4].copy_from_slice(&txid.to_le_bytes());
        b[4..6].copy_from_slice(&op.to_le_bytes());
        b[6..8].copy_from_slice(&[0, 0]);
    }

    pub fn encode_ready(txid: u32, generation: u64, mac: [u8; 6], link: bool) -> [u8; READY_LEN] {
        let mut b = [0u8; READY_LEN];
        head(&mut b, txid, OP_READY);
        b[8..16].copy_from_slice(&generation.to_le_bytes());
        b[16..22].copy_from_slice(&mac);
        b[22] = u8::from(link);
        b
    }

    pub fn encode_link(txid: u32, link: bool) -> [u8; LINK_LEN] {
        let mut b = [0u8; LINK_LEN];
        head(&mut b, txid, OP_LINK);
        b[8] = u8::from(link);
        b
    }

    pub fn encode_attach(txid: u32, generation: u64) -> [u8; ATTACH_LEN] {
        let mut b = [0u8; ATTACH_LEN];
        head(&mut b, txid, OP_ATTACH);
        b[8..16].copy_from_slice(&generation.to_le_bytes());
        b
    }

    pub fn encode_detach(txid: u32) -> [u8; DETACH_LEN] {
        let mut b = [0u8; DETACH_LEN];
        head(&mut b, txid, OP_DETACH);
        b
    }

    /// Decode a control message. Total: any other length, op or a non-zero padding is `None`.
    pub fn decode(b: &[u8]) -> Option<(u32, Msg)> {
        let txid = u32::from_le_bytes(b.get(0..4)?.try_into().ok()?);
        let op = u16::from_le_bytes(b.get(4..6)?.try_into().ok()?);
        if b.get(6..8)? != [0, 0] {
            return None;
        }
        let m = match (op, b.len()) {
            (OP_READY, READY_LEN) => Msg::Ready {
                generation: u64::from_le_bytes(b.get(8..16)?.try_into().ok()?),
                mac: b.get(16..22)?.try_into().ok()?,
                link: *b.get(22)? != 0,
            },
            (OP_LINK, LINK_LEN) => Msg::Link {
                link: *b.get(8)? != 0,
            },
            (OP_ATTACH, ATTACH_LEN) => Msg::Attach {
                generation: u64::from_le_bytes(b.get(8..16)?.try_into().ok()?),
            },
            (OP_DETACH, DETACH_LEN) => Msg::Detach,
            _ => return None,
        };
        Some((txid, m))
    }
}
