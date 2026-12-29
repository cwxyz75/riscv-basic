//! The frame slab (FA12): every frame the stack holds (the transmit queue, the packets waiting for a neighbour, the two loopback queues) is one
//! fixed slot of one pool, and the queues are lists threaded through the slots. So putting a frame in a queue, moving it to another and freeing it
//! never allocate, and a send builds its frame **in place**: Ethernet header, IP header and transport at their offsets, the payload copied once.
//! With no free slot the frame is dropped and counted (NET-SPEC 7.2: a datagram is dropped, never waited for).
//!
//! Layout of a slot's bytes: the Ethernet header at 0, the IP packet (or ARP message) at [`ETH`]. A loopback frame has no Ethernet header written
//! and holds its transport bytes at `ETH + IP`.

use crate::{EpId, Ip};
use core::mem::size_of;
use falloc::{ChunkVec, NoMemory};
use netwire::{eth, ipv4};

/// No slot (the end of a list).
pub(crate) const NONE: u32 = u32::MAX;
/// The Ethernet header's length: where the IP packet starts.
pub(crate) const ETH: usize = eth::HEADER;
/// Where the transport bytes start.
pub(crate) const L4: usize = eth::HEADER + ipv4::HEADER;

pub(crate) struct Slot {
    /// The next and previous slot of the queue it is in (a free slot: `next` is the next free one).
    next: u32,
    prev: u32,
    /// The next and previous of the packets of one endpoint that wait for a neighbour.
    pub own_next: u32,
    pub own_prev: u32,
    /// The bytes used of `data`.
    pub len: u16,
    /// The neighbour it waits for.
    pub hop: Ip,
    /// The send it belongs to (endpoint and the client's cookie), while it waits for a neighbour.
    pub owner: Option<(EpId, u32)>,
    pub data: [u8; eth::FRAME_MAX],
}

/// What one slot costs: the frame budget is a number of slots of this size.
pub const FRAME_SLOT_BYTES: usize = core::mem::size_of::<Slot>();

/// A queue of slots, oldest first.
#[derive(Clone, Copy)]
pub(crate) struct Queue {
    head: u32,
    tail: u32,
    len: u32,
}

impl Queue {
    pub const fn new() -> Queue {
        Queue {
            head: NONE,
            tail: NONE,
            len: 0,
        }
    }
    pub fn len(&self) -> usize {
        self.len as usize
    }
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
    pub fn front(&self) -> Option<u32> {
        (self.head != NONE).then_some(self.head)
    }
}

/// What the directories of the slot list past one leaf are charged: a page, as `nettcp` charges its lists'.
const DIRECTORY: usize = 4096;

/// How many slots `bytes` of heap pays for, at most `max`, and what they cost it (NET13: what the heap commits, not the slots' sum). The slots
/// are a `ChunkVec`: one vector up to a leaf, then whole leaves and a directory.
pub(crate) fn plan(bytes: usize, max: usize) -> (usize, usize) {
    use nettcp::footprint::heap_footprint;
    let leaf = ChunkVec::<Slot>::LEAF;
    let leaf_cost = heap_footprint(leaf * size_of::<Slot>());
    if bytes >= leaf_cost {
        let mut leaves = (bytes / leaf_cost).min(max / leaf);
        // (past one leaf there are directories, a page)
        if leaves > 1 && leaves * leaf_cost + DIRECTORY > bytes {
            leaves -= 1;
        }
        let dir = if leaves > 1 { DIRECTORY } else { 0 };
        return (leaves * leaf, leaves * leaf_cost + dir);
    }
    let mut n = (bytes / size_of::<Slot>()).min(max).min(leaf);
    while n > 0 && heap_footprint(n * size_of::<Slot>()) > bytes {
        n -= 1;
    }
    (n, heap_footprint(n * size_of::<Slot>()))
}

pub(crate) struct Slab {
    slots: ChunkVec<Slot>,
    free: u32,
    used: usize,
    /// The most slots there may be.
    limit: usize,
}

impl Slab {
    pub const fn new() -> Slab {
        Slab {
            slots: ChunkVec::new(),
            free: NONE,
            used: 0,
            limit: NONE as usize,
        }
    }

    /// The slots held by a queue.
    pub fn used(&self) -> usize {
        self.used
    }

    /// The most slots there may be.
    pub fn limit_slots(&self) -> usize {
        self.limit
    }

    pub fn limit(&mut self, slots: usize) {
        self.limit = slots.min(NONE as usize);
    }

    /// Is a slot to be had (one free, or room under the limit to make one)?
    pub fn has_free(&self) -> bool {
        self.used < self.limit
    }

    /// Make every slot up to `slots` now, so that no later [`Slab::alloc`] allocates. On a refusal the slots made stay as free ones.
    pub fn reserve(&mut self, slots: usize) -> Result<(), NoMemory> {
        self.limit(slots);
        self.slots
            .try_reserve(self.limit.saturating_sub(self.slots.len()))?;
        while self.slots.len() < self.limit {
            let i = self.make()?;
            self.slots[i as usize].next = self.free;
            self.free = i;
        }
        Ok(())
    }

    fn make(&mut self) -> Result<u32, NoMemory> {
        let i = self.slots.len() as u32;
        self.slots.try_push(Slot {
            next: NONE,
            prev: NONE,
            own_next: NONE,
            own_prev: NONE,
            len: 0,
            hop: [0; 4],
            owner: None,
            data: [0; eth::FRAME_MAX],
        })?;
        Ok(i)
    }

    /// A slot with `len` zeroed bytes, in no queue. `None`: the budget is spent, or the heap has none (only where no `reserve` was made).
    pub fn alloc(&mut self, len: usize) -> Option<u32> {
        if len > eth::FRAME_MAX || !self.has_free() {
            return None;
        }
        let i = if self.free != NONE {
            let i = self.free;
            self.free = self.slots[i as usize].next;
            i
        } else {
            self.make().ok()?
        };
        self.used += 1;
        let s = &mut self.slots[i as usize];
        (s.next, s.prev, s.own_next, s.own_prev) = (NONE, NONE, NONE, NONE);
        s.len = len as u16;
        s.owner = None;
        s.data[..len].fill(0);
        Some(i)
    }

    /// Give a slot that is in no queue back. Never allocates.
    pub fn release(&mut self, i: u32) {
        self.slots[i as usize].next = self.free;
        self.free = i;
        self.used -= 1;
    }

    pub fn get(&self, i: u32) -> &Slot {
        &self.slots[i as usize]
    }

    pub fn get_mut(&mut self, i: u32) -> &mut Slot {
        &mut self.slots[i as usize]
    }

    /// The bytes in use of slot `i`.
    pub fn frame(&self, i: u32) -> &[u8] {
        let s = &self.slots[i as usize];
        &s.data[..usize::from(s.len)]
    }

    pub fn push_back(&mut self, q: &mut Queue, i: u32) {
        let s = &mut self.slots[i as usize];
        s.prev = q.tail;
        s.next = NONE;
        match q.tail {
            NONE => q.head = i,
            t => self.slots[t as usize].next = i,
        }
        q.tail = i;
        q.len += 1;
    }

    /// Take slot `i` out of `q`, which it is in.
    pub fn unlink(&mut self, q: &mut Queue, i: u32) {
        let (prev, next) = {
            let s = &self.slots[i as usize];
            (s.prev, s.next)
        };
        match prev {
            NONE => q.head = next,
            p => self.slots[p as usize].next = next,
        }
        match next {
            NONE => q.tail = prev,
            n => self.slots[n as usize].prev = prev,
        }
        q.len -= 1;
    }

    pub fn pop_front(&mut self, q: &mut Queue) -> Option<u32> {
        let i = q.front()?;
        self.unlink(q, i);
        Some(i)
    }

    /// The slot after `i` in its queue.
    #[cfg(any(test, feature = "oracle"))]
    pub fn next(&self, i: u32) -> u32 {
        self.slots[i as usize].next
    }
}
