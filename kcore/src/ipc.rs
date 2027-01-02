//! Channels and events: the kernel objects of S3a, and the operations on them that
//! take handles (SYSCALLS.md, "Channels" and "Events"). Pure logic over a
//! [`Registry`] and a [`HandleTable`]; the syscall layer only copies bytes in and out.

use crate::fmap::FMap;
use crate::handle::{Entry, HandleTable};
use crate::hview::Lookup;
use crate::job::{JobId, Jobs, JobsAt, Payer, Resource};
use crate::object::{
    Asserted, ObjId, Object, PairTo, Registry, Shown, SlotCells, SlotTicket, SlotTickets,
};
pub use crate::observe::CallTag;
use crate::observe::{Arrival, CallRec, CallStart, CallState, Settled, View};
use crate::sockbuf::{
    Claim, Page, Payload, SockBuf, Stage, WriteCx, WriteErr, PAGE, PAGE_COST, SMALL,
};
use crate::suspend::Words;
use abi::limits::{CHANNEL_CAPACITY_DEFAULT, MAX_MSG_BYTES, MAX_MSG_HANDLES, SOCKET_IO_MAX};
use abi::rights::{kind, Need, Rights};
use abi::signals;
use abi::status::Status;
use abi::Handle;
use alloc::vec::Vec;
use falloc::Reserved;

/// One queued message: bytes, and the handles that travel with it (each holding a
/// reference to its object).
pub struct Message {
    pub data: Vec<u8>,
    pub handles: Vec<Entry>,
    /// The call this is the request of, when it is a `channel_call`'s (CALL2, OD421): the thread that sent it and waits for the reply (L22), its number for the call
    /// (so that a request left queued by an earlier call, read later, is not mistaken for the live one) and the **reply id** the kernel issued for it, which a read
    /// of the request returns. The thread that reads it is lent the caller's priority. No byte of the message is read to make or match any of it.
    pub caller: Option<CallTag>,
    /// This message's number among those its endpoint has queued (OD161): a read that copies it out with no lock held names it by this, so
    /// its commit takes exactly the message it copied, or finds it gone.
    serial: u64,
    /// The handle entries a read in progress has taken out of this message (OSP4 re-review finding 1: from its look to its take, the reader alone holds
    /// them, in its table, so no two holders ever share a reference): 0 when no read holds it. A message with handles out is skipped by every other read,
    /// and its cost still counts them.
    out: usize,
    /// The data bytes a hot read has taken out of this message (`hot::channel_read`, OSP4 part 3: moved out under the end's lock, copied to the reader
    /// after it, then the message removed or its bytes put back): 0 when no hot read holds it. Counted as queued and in the cost while out.
    taken: usize,
    /// A hot read holds it (its bytes and handles are out: `taken` and `out` say how many), so every other read skips it, an empty message included.
    held: bool,
    /// AVR1: the kernel's own request (`hot::kernel_write`: a pager's, a swap area's, a dirty notice), which an end that kept room for it (`channel_reserve_queue`)
    /// takes **with no charge**: its bytes and its place are paid for by that room, so no job's limit and no system budget can refuse it. Set by the writer; the
    /// admission clears it when the end kept no room (then the message is charged as any other).
    pub(crate) free: bool,
}

/// A channel end's queue (KLIM6) and the list of its messages that carry handles (IPK4): the collector's pass follows a queue in slices, only through the
/// messages that carry handles, by serial (`Object::held_slice`), so a queue of a hundred thousand messages of which three carry handles costs a pass three
/// looks. `carriers` holds the serial of every queued message that has handles: **a superset** (the serial of a message whose handles a read holds out stays, and
/// its handles may come back: the read's put-back; a stale one is looked up and finds no handles or no message), kept by [`Channel::put`] (a message with handles
/// is listed) and [`Channel::take`] (a message out is not). Both maps are kept in room for the messages ([`Queue::fits`]), so a put allocates nothing.
/// The queue's own methods (`get`, `len`, `iter`...) are the messages' map's, by `Deref`; the room's and the removal's are this type's.
#[derive(Default)]
pub struct Queue {
    msgs: FMap<u64, Message>,
    carriers: FMap<u64, ()>,
}

impl core::ops::Deref for Queue {
    type Target = FMap<u64, Message>;
    fn deref(&self) -> &FMap<u64, Message> {
        &self.msgs
    }
}

impl core::ops::DerefMut for Queue {
    fn deref_mut(&mut self) -> &mut FMap<u64, Message> {
        &mut self.msgs
    }
}

impl Queue {
    /// Is room kept for `n` entries in both maps (no allocation under a lock)?
    fn fits(&self, n: usize) -> bool {
        self.msgs.fits(n) && self.carriers.fits(n)
    }

    /// Make room for `n` entries in both maps (allocates; nothing changes when it fails).
    fn fit_for(&mut self, n: usize) -> Result<(), crate::fmap::NoMem> {
        self.msgs.fit_for(n)?;
        self.carriers.fit_for(n)
    }

    /// Give back the room beyond `n` entries (allocates nothing).
    fn lower_for(&mut self, n: usize) {
        self.msgs.lower_for(n);
        self.carriers.lower_for(n);
    }

    /// Give back the room the maps' lists keep beyond need (may allocate).
    fn trim(&mut self) {
        self.msgs.trim();
        self.carriers.trim();
    }

    fn short_inserts(&self) -> u32 {
        self.msgs
            .short_inserts()
            .saturating_add(self.carriers.short_inserts())
    }

    fn largest_block(&self) -> usize {
        self.msgs.largest_block().max(self.carriers.largest_block())
    }

    /// Queue `m` under `serial` (room kept): listed as a carrier when it has handles.
    fn insert_reserved(&mut self, serial: u64, m: Message) {
        if !m.handles.is_empty() {
            self.carriers.insert_reserved(serial, ()).reserved();
        }
        self.msgs.insert_reserved(serial, m).reserved();
    }

    /// The message `serial` out of the queue, and off the list of carriers.
    fn remove(&mut self, serial: &u64) -> Option<Message> {
        let m = self.msgs.remove(serial)?;
        self.carriers.remove(serial);
        Some(m)
    }
}

/// What one queued message holds of the kernel heap beyond its bytes and its handle entries (KLIM6, OD407 (6)): its entry in the end's queue (the key, the `Message`),
/// its share of the map's chunks as the allocator charges them (`fmap::entry_bytes`, the worst case: a map of `n` entries keeps at most `n / 4 + 1` chunks). It is
/// what the receiving job is charged per message beyond the bytes and the handles (`Message::cost`), and the count of queued messages is bounded by the capacity
/// over it. The map's list of chunks is a block the allocator rounds up (a list that doubled to 12 KiB is charged 16 KiB), which `entry_bytes` does not count: one more
/// slot of the list (`size_of::<Vec<()>>()`) is added. (A reply staged in a call's record is charged the same: its record's entry is made with the call, in the
/// caller's own room, and the charge is the bound on what a server may stage.) Held by `kcore/tests/record_bytes.rs` against a counting allocator.
pub const MSG_OVERHEAD: usize = (crate::fmap::entry_bytes(core::mem::size_of::<(u64, Message)>())
    + crate::fmap::entry_bytes(core::mem::size_of::<(u64, ())>())
    + 2 * core::mem::size_of::<alloc::vec::Vec<()>>() as u64)
    as usize;
/// What one handle in a message costs: its entry (`Message::cost`).
pub const HANDLE_COST: usize = core::mem::size_of::<Entry>();
/// What a message of `data` bytes and `handles` handles is charged (IPK4: the heap it really holds, as the allocator charges it, `job::charged_bytes`): its data
/// block, its block of handle entries and its place in the queue (`MSG_OVERHEAD`). Both blocks are made at their exact size (`try_reserve_exact`), so the sum is the
/// heap the message holds; `kcore/tests/record_bytes.rs` holds it against a counting allocator. Each of the kernel's own messages is charged the same.
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: at most MAX_MSG_BYTES, MAX_MSG_HANDLES
pub const fn message_cost(data: usize, handles: usize) -> usize {
    (crate::job::charged_bytes(data as u64)
        + crate::job::charged_bytes((handles * HANDLE_COST) as u64)) as usize
        + MSG_OVERHEAD
}
/// The least capacity a channel end's queue can be given (KLIM14, OD406, OD407 (6)): one message of the largest size the ABI allows, its data bytes, all its
/// handles and its overhead. `channel_set_capacity` refuses less (INVALID_ARGS), so an empty queue takes every legal message and the peer's WRITABLE is plainly
/// room for this much cost (`Channel::writable`): a write after WRITABLE is never refused for room. A limit, not a reservation: nothing is charged for it.
pub const CHANNEL_CAPACITY_MIN: usize = message_cost(MAX_MSG_BYTES, MAX_MSG_HANDLES);
/// The exception messages the kernel keeps room for on the user end of an exception channel (T257): a kernel design figure, not a limit on programs. The room
/// is made once (`channel_reserve_queue`), so a message the kernel writes there never grows the queue.
pub const EXC_QUEUE_MSGS: usize = 128;
/// The messages of a destroyed channel end's queue a call of its dying list looks at (`Object::take_held`).
const DRAIN_VISIT: usize = 32;
/// The entries of room a queue keeps beyond what it needs when its maps are lowered: one block of each map (`fmap::blocks_for` steps every `CHUNK / 4`).
const LOWER_SLACK: usize = crate::fmap::CHUNK / 4;
/// The most messages a destroyed end's body frees with its drop (`Object::shell_units`): more go to the dying list in slices of `Object::shed`.
const INLINE_DROP_MSGS: usize = 128;
/// What a port's slot of the slab holds of the heap at most (IPK4): the slab is a vector that doubles (`ChunkVec`: a head that grows by doubling up to a block, then
/// blocks), so a slot's share is at most twice its size, and the allocator rounds a block up to a power of two (`job::charged_bytes`), at most twice again.
/// `kcore/tests/record_bytes.rs` holds it against a counting allocator.
const SLOT_BYTES: usize = 4 * core::mem::size_of::<PortSlot>();
/// What one port binding is charged to the port's job (IPK4): its slot, its entry in the port's index of keys and its entry in its object's list of bindings
/// (`Slot::binds`), each as the allocator charges it.
pub const BINDING_COST: usize = SLOT_BYTES
    + BINDS_FLOOR_BYTES
    + crate::fmap::entry_bytes(core::mem::size_of::<(u64, u32)>()) as usize
    + crate::fmap::entry_bytes(core::mem::size_of::<((ObjId, u32), bool)>()) as usize;
/// What one queued user packet is charged to the port's job (OF3, IPK4): a slot of the port (the key, the 32 bytes of payload and the links), as the slab
/// holds it.
pub const PACKET_COST: usize = SLOT_BYTES;
pub use abi::limits::MAX_BINDINGS_PER_OBJECT;
/// What the index of a port's keys holds of the heap before any entry (IPK4): its first chunk and the lists of its chunks. Charged to the port's job with the port's
/// first binding, and credited with the port (`PortQ::charge`).
pub const KEYS_FLOOR_BYTES: u64 =
    crate::job::charged_bytes((crate::fmap::CHUNK * core::mem::size_of::<(u64, u32)>()) as u64)
        + FMAP_FIXED_BYTES;
/// What an object's list of bindings holds of the heap before any entry (IPK4): its first chunk and the lists of its chunks. The list is made with the object's first
/// binding and kept until the object goes, so every binding is charged it, the worst case (an object bound once).
const BINDS_FLOOR_BYTES: usize = (crate::job::charged_bytes(
    (crate::fmap::CHUNK * core::mem::size_of::<((ObjId, u32), bool)>()) as u64,
) + FMAP_FIXED_BYTES / 4) as usize;

impl Message {
    /// What is left of a message moved out whole (`hot::OnceRead::restore`): nothing, and no allocation.
    pub(crate) fn empty() -> Message {
        Message {
            data: Vec::new(),
            handles: Vec::new(),
            caller: None,
            serial: 0,
            out: 0,
            taken: 0,
            held: false,
            free: false,
        }
    }

    /// Emptied in place: no bytes, no handles, no caller (what a reply taken out of its record leaves there). Moves nothing (KT13).
    pub(crate) fn clear(&mut self) {
        self.data = Vec::new();
        self.handles = Vec::new();
        self.caller = None;
        self.out = 0;
        self.taken = 0;
        self.held = false;
        self.free = false;
    }

    /// Its data bytes, those a hot read holds out included.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: at most MAX_MSG_BYTES
    fn len(&self) -> usize {
        self.data.len() + self.taken
    }

    /// Does a read in progress hold it (its handles or its bytes out)? Every other read skips it.
    pub(crate) fn is_held(&self) -> bool {
        self.out > 0 || self.held
    }

    /// What this message counts against the IPC budget: bytes, a fixed overhead, and its
    /// handle entries (they are kernel memory too: found by the trust-boundary audit).
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: message sizes are bounded by MAX_MSG_BYTES and MAX_MSG_HANDLES
    fn cost(&self) -> usize {
        message_cost(self.len(), self.handles.len() + self.out)
    }

    /// What this message is charged to the receiving end's job: its cost, or nothing for the kernel's own request on an
    /// end that kept room for it ([`Message::free`]).
    pub(crate) fn charged(&self) -> usize {
        if self.free {
            0
        } else {
            self.cost()
        }
    }
}

impl Channel {
    /// The cost of the messages queued here (KSC4: kept with the queue, so a signal evaluation and a write's room test are O(1); `queue_scan` is the sum it
    /// replaced, the oracle of the tests). A message a read is taking out whole (`hot::OnceRead`) is not counted: its cost is the read's until it ends.
    fn queued_cost(&self) -> usize {
        self.queued_cost
    }

    /// NR8: the count of held messages is the walk's, and READABLE's takeable count is the queue less them. A frame of its own (KT13).
    #[inline(never)]
    fn audit_takeable(&self) -> Result<(), alloc::string::String> {
        if self.held_msgs != self.queue.values().filter(|m| m.is_held()).count() {
            return Err("a channel's count of held messages is not the walk's".into());
        }
        if self.takeable() != self.queue.values().filter(|m| !m.is_held()).count() {
            return Err("a channel's takeable count is not the walk's".into());
        }
        Ok(())
    }

    /// The messages of the queue a read can take now (NR8): those no read holds. A message a one-section read took out is not in the queue, and the messages
    /// held where they are are counted by `held_msgs` (`Message::out` is set only on a held one), so this is exact and is never a walk. READABLE is `> 0`.
    pub(crate) fn takeable(&self) -> usize {
        self.queue.len().saturating_sub(self.held_msgs)
    }

    /// Whether a read that has just held a queued message changed this end's word: it held the last takeable message (READABLE goes down, and PEER_CLOSED of a
    /// closed peer's end, which stays up while a message is takeable).
    pub(crate) fn hold_changed_word(&self) -> bool {
        self.takeable() == 0
    }

    /// The message a read holds or would take: in the queue, or a call's reply staged in its record.
    pub(crate) fn msg_at(&mut self, src: Src) -> Option<&mut Message> {
        match src {
            Src::Queue(serial) => self.queue.get_mut(&serial),
            Src::Reply(id) => {
                let rec = self.calls.get_mut(&id)?;
                matches!(rec.state, CallState::Replied).then_some(&mut rec.reply)
            }
        }
    }

    /// What the replies staged in this end's call records are charged (CALL2): the sum over the records, which a destruction, an audit or a test asks for (a call's
    /// reply is charged when it is staged and given back when it is taken or its call ends: neither changes a stored count). A reply a one-section read has taken whole
    /// out of its record is the read's charge until it ends (its shell here is `free`, so it counts nothing).
    pub(crate) fn reply_charge(&self) -> usize {
        if self.calls.replied_count() == 0 {
            return 0;
        }
        self.calls
            .values()
            .filter_map(CallRec::reply)
            .map(Message::charged)
            .fold(0usize, usize::saturating_add)
    }

    /// The sum of the queue's costs, walked (the oracle of `queued_cost`).
    fn queue_scan(&self) -> usize {
        self.queue.values().map(Message::cost).sum()
    }

    /// Does this end's queue have room for one more message that costs `cost` (what `Message::cost` says, charged to this end's job: the bytes, the overhead
    /// of its two entries and its handles) under the end's capacity? The test of every write (`write_peer`), and, for the largest message, the peer's WRITABLE
    /// (OF3, `writable`): one rule, so the signal and the write agree. The places held for kernel messages count.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: the costs are bounded by the job's IPC bytes and the system meter, far below usize::MAX
    fn has_room_for(&self, cost: usize) -> bool {
        self.queued_cost
            .saturating_add(self.held_cost)
            .saturating_add(cost)
            <= self.capacity
    }

    /// A writer of the peer end is WRITABLE while this queue has room for [`CHANNEL_CAPACITY_MIN`] of cost: one message of the largest size the ABI allows, with
    /// every handle it may carry (KLIM14; as a pipe is writable for `PIPE_BUF`). The capacity is never below it, so an empty queue is always WRITABLE and a write
    /// after WRITABLE is never refused for room (another writer of the same end may take the room first). The queue only, not the quota of this end's job (QUOTA
    /// stays its own error, OD266 D3).
    fn writable(&self) -> bool {
        // (the negative control `fault-writable-some-room`: the rule before OF3, room for some message)
        let need = if cfg!(feature = "fault-writable-some-room") {
            1 + MSG_OVERHEAD
        } else {
            CHANNEL_CAPACITY_MIN
        };
        self.has_room_for(need)
    }

    /// The entries the two maps must be able to take with no allocation for one more message: the queued messages, the places held for the kernel's, the
    /// messages out with reads (`lent`, which go back to their places), and one more; at least the room kept for the kernel's own exception messages.
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: counts of messages in memory
    fn entries_for(&self, lent: usize) -> usize {
        let n = self.queue.len() + self.held + lent + 1;
        if self.reserved != 0 {
            n.max(EXC_QUEUE_MSGS)
        } else {
            n
        }
    }

    /// Are the maps kept with room for one more message ([`FMap::fits`]) and for every message out with a read to go back? Allocates nothing.
    fn maps_fit(&self, lent: usize) -> bool {
        let n = self.entries_for(lent);
        self.queue.fits(n)
    }

    /// Make the room [`Channel::maps_fit`] looks for (NO_MEMORY, nothing queued changes). **Allocates**: for a path that may allocate under the end's lock, or
    /// before any lock (`channel_create`).
    fn fit_maps(&mut self, lent: usize) -> Result<(), crate::fmap::NoMem> {
        let n = self.entries_for(lent);
        // (grown only when the maps do not fit, then lowered with the slack: `fit_for` alone would lower to the exact floor and undo `lower_maps`' slack)
        if !self.queue.fits(n) {
            self.queue.fit_for(n)?;
        }
        self.queue.lower_for(n.saturating_add(LOWER_SLACK));
        // (this path may allocate: the room the lists of chunks kept from a longer queue is given back too)
        self.queue.trim();
        Ok(())
    }

    /// Make the floor of an end that has none (KLIM15), at the write of its first message: the floor's bytes are charged to the end's job (`job`, the receiving end's:
    /// QUOTA, nothing changed) and the maps are made ([`Channel::fit_maps`]: NO_MEMORY, the charge undone and the maps given up whole, which holds nothing, for no message was
    /// ever queued, held or lent while the floor was none). An end that has the floor only has its room made again. **Allocates**: only on a path that may.
    fn make_floor(
        &mut self,
        lent: usize,
        (job, jobs): (Option<JobId>, &mut dyn JobsAt),
    ) -> Result<(), Status> {
        if self.floored {
            return self.fit_maps(lent).map_err(|_| Status::NoMemory);
        }
        if let Some(j) = job {
            jobs.at(|jl| jl.charge(j, Resource::KernelBytes, CHANNEL_FLOOR_BYTES))
                .map_err(|e| e.status())?;
        }
        if self.fit_maps(lent).is_err() {
            self.release_floor();
            if let Some(j) = job {
                jobs.at(|jl| jl.credit(j, Resource::KernelBytes, CHANNEL_FLOOR_BYTES));
            }
            return Err(Status::NoMemory);
        }
        self.floored = true;
        Ok(())
    }

    /// An end with no floor (and so no message queued, held or lent) gives back whatever a refused `fit_maps` made: its maps are empty again. Frees; allocates nothing.
    fn release_floor(&mut self) {
        debug_assert!(!self.floored && self.queue.is_empty() && self.held == 0);
        *self.queue = Queue::default();
    }

    /// Give back the room the maps keep beyond [`Channel::entries_for`] (never allocates): what a queue that shrank held is not kept, so that the maps hold what
    /// the messages are charged for (T254).
    fn lower_maps(&mut self, lent: usize) {
        // (one block more than the entries need, `LOWER_SLACK` entries' worth: a queue that moves across a boundary of `blocks_for` does not free a chunk and make
        // it again with each message; the block is part of `CHANNEL_FLOOR_BYTES`)
        let n = self.entries_for(lent).saturating_add(LOWER_SLACK);
        self.queue.lower_for(n);
    }

    /// Every queued message with handles is a carrier and every carrier is a queued message (a frame of its own: KT13).
    #[inline(never)]
    fn carriers_agree(&self) -> bool {
        !(self
            .queue
            .iter()
            .any(|(s, m)| !m.handles.is_empty() && !self.queue.carriers.contains_key(s))
            || self
                .queue
                .carriers
                .keys()
                .any(|s| !self.queue.msgs.contains_key(s)))
    }

    /// How many handles the replies staged in this end's call records hold.
    fn staged_handles(&self) -> usize {
        if self.calls.replied_count() == 0 {
            return 0;
        }
        self.calls
            .values()
            .filter_map(CallRec::reply)
            .map(|m| m.handles.len())
            .fold(0usize, usize::saturating_add)
    }

    /// The objects named by the replies staged in this end's call records (a frame of its own: KT13).
    #[inline(never)]
    fn staged_refs(&self, out: &mut dyn FnMut(ObjId)) {
        for rec in self.calls.values() {
            if let Some(m) = rec.reply() {
                for e in &m.handles {
                    out(e.obj);
                }
            }
        }
    }

    /// One slice of the queued messages that carry handles, from serial `from`: at most `HELD_SLICE_MSGS` messages and about `HELD_SLICE_REFS` references; the
    /// serial to go on from, if more remain (a frame of its own: KT13).
    #[inline(never)]
    fn carried_slice(&self, from: Option<u64>, out: &mut dyn FnMut(ObjId)) -> (usize, Option<u64>) {
        let (mut looked, mut refs) = (0usize, 0usize);
        let mut stop = None;
        for (&serial, _) in self.queue.carriers.range(from.unwrap_or(0)..) {
            if looked == crate::object::HELD_SLICE_MSGS || refs >= crate::object::HELD_SLICE_REFS {
                stop = Some(serial);
                break;
            }
            looked = looked.saturating_add(1);
            if let Some(m) = self.queue.get(&serial) {
                for e in &m.handles {
                    out(e.obj);
                    refs = refs.saturating_add(1);
                }
            }
        }
        (looked, stop)
    }

    /// The end's own audit (KLIM6): no insert found no room, the index is no bigger than the queue, the counters are
    /// the walk's, and the maps are kept for the messages out with reads (`lent`).
    fn audit(&self, lent: usize) -> Result<(), alloc::string::String> {
        if self.queue.short_inserts() != 0 || self.calls.short_inserts() != 0 {
            return Err("a channel's map took an insert with no room made".into());
        }
        if self.queued_handles != self.queue.values().map(|m| m.handles.len()).sum::<usize>() {
            return Err("a channel's count of queued handles is not the walk's".into());
        }
        // (IPK4: the collector follows the carriers only, so every queued message with handles is one, and a carrier is a queued message)
        if !self.carriers_agree() {
            return Err("a channel's list of messages with handles is not the queue's".into());
        }
        if self.queued_cost != self.queue_scan() {
            return Err("a channel's queued cost is not the walk's".into());
        }
        self.audit_takeable()?;
        self.calls.audit()?;
        // (the room for the one more message is made by the next write's admit: what must always hold is the places of what is queued, held and out)
        let n = self
            .queue
            .len()
            .saturating_add(self.held)
            .saturating_add(lent);
        if !self.floored {
            // (KLIM15: an end with no floor holds no block, so it holds no message, place or lent message either)
            if n != 0 || self.reserved != 0 || self.queue.largest_block() != 0 {
                return Err("a channel's end with no floor holds a message or a block".into());
            }
            return Ok(());
        }
        if !self.queue.fits(n) {
            return Err("a channel's queue is not kept for its messages and places".into());
        }
        Ok(())
    }

    /// Queue `m` (its `serial` set). Allocates nothing: the room was made ([`Channel::fit_maps`]).
    fn put(&mut self, m: Message) {
        self.queued_cost = self.queued_cost.saturating_add(m.cost());
        self.free_cost = self
            .free_cost
            .saturating_add(m.cost().saturating_sub(m.charged()));
        self.queued_handles = self.queued_handles.saturating_add(m.handles.len());
        self.queue.insert_reserved(m.serial, m);
    }

    /// Take the message `serial` out of the queue. Allocates nothing.
    fn take(&mut self, serial: u64) -> Option<Message> {
        let m = self.queue.remove(&serial)?;
        self.queued_cost = self.queued_cost.saturating_sub(m.cost());
        self.free_cost = self
            .free_cost
            .saturating_sub(m.cost().saturating_sub(m.charged()));
        self.queued_handles = self.queued_handles.saturating_sub(m.handles.len());
        Some(m)
    }
}

pub struct Channel {
    peer: Option<ObjId>,
    /// Messages written by the peer, waiting to be read from this end, by serial (KLIM6, OD407 (6)): the serials rise along the queue, so the oldest message is
    /// the first key and the message a call waits for (`calls`) is a lookup. A map with fallible growth (`fmap`): its blocks are of the stated order, and what
    /// it needs is made before anything changes (`fit_maps`: room for the queued messages, the places held and the messages a read has out, and one more).
    /// (Behind a box, so that a channel end's body stays within its size class: KT13, `kernel/src/user/mod.rs`.)
    queue: crate::fbox::FBox<Queue>,
    /// Whether the two maps hold their floor of blocks (KLIM15): none is made with the end (an end that never receives a message holds none), the first message
    /// (or the room kept for the kernel's, `channel_reserve_queue`) makes it, and it is kept until the end is destroyed (not given back at a drain: a channel that
    /// carries traffic would make and free it with each message). The floor's bytes ([`CHANNEL_FLOOR_BYTES`]) are charged then and credited with the object
    /// (`Object::record_bytes`). Once set, the maps are kept for what is queued, held and lent, so a message put back after a read never allocates.
    floored: bool,
    /// The cost of `queue` (`Message::cost`), kept with it (KSC4): added where a message is queued, taken off where one leaves.
    queued_cost: usize,
    /// The part of `queued_cost` that is **free** messages' (`Message::free`: not charged, paid for by the room the end kept).
    free_cost: usize,
    /// The handles in the messages of `queue` (those a read has not moved out): `held_count` is this, not a walk of the queue.
    queued_handles: usize,
    /// A destroyed end's walk over its queue for the handles it still holds ([`Object::take_held`]): the serial from which a message may still hold one.
    drain_from: u64,
    /// The capacity of the queue in the same bytes (`channel_set_capacity`; the reader sets it, SO_RCVBUF's meaning): [`CHANNEL_CAPACITY_DEFAULT`] to begin with.
    capacity: usize,
    /// The messages of `queue` a read holds where they are (`hot::HeldRead`: `Message::held`), so that "is one held?" is a count, not a scan.
    held_msgs: usize,
    peer_closed: bool,
    /// This end's user signals (bits 24 to 31, `signals::USER_MASK`): set by the other end (`object_signal_peer`) and cleared or set by this end's holder
    /// (`object_signal`), ORed into [`signal_word`]. Under this end's lock, so a set and a close of the pair are ordered by the pair's locks (K1-ORDER);
    /// kept when the peer closes.
    user: u32,
    /// The other end is the kernel's own (a pager's request channel, an exception channel, a process's bootstrap channel): `object_signal_peer` is NOT_SUPPORTED on this end.
    /// Set by `channel_reserve_queue` and `channel_mark_kernel_peer`, before the end leaves the kernel's table.
    kernel_peer: bool,
    /// The peer is closed and a message of this end's queue is out with a one-section read (`Shared::lent`): PEER_CLOSED is down until the last of them ends (NR8).
    /// Set under the end's lock where the lend is made or the peer's close is told, with the lent word's WANTED bit in the same atomic step (`Shared::lent_wanted`), so
    /// that the read that ends the last of them settles the end (`hot::end_of_stream`); cleared there, and by a put-back that ends the last.
    lent_hold: bool,
    /// The owner's watch of the death of this end's peer (KSC4): the kind and tag the registry counts when the peer is destroyed (`Shared::dead_peers_take`,
    /// ORG1). Armed until then.
    close_tag: Option<(usize, u64)>,
    /// The serial the next queued message gets (OD161).
    next_serial: u64,
    /// The kernel bytes charged for room kept on this end's queue (`channel_reserve_queue`: an exception channel's user end, T257), credited with
    /// the object (`Object::record_bytes`).
    reserved: u64,
    /// Places on the queue held for a message being made (`exception_hold`: the kernel's exception message, whose object is made between the take that holds the
    /// place and the take that fills it). They count as queued for the room of every write (`held_cost`).
    held: usize,
    /// The cost of the held places (`Message::cost` of the kernel's messages to come): counted in this end's `meter` and `charged_bytes`, so a
    /// destruction between the hold and the put gives the charge and the bytes back as it does a queued message's (OSP4 re-review finding 2).
    held_cost: usize,
    /// The calls this end has made, by reply id (CALL2, OD421): a record for each live call, made in the take that queues its request and removed when the call ends,
    /// the one place its reply goes to. Under the end's lock; room for a call's record is made before the take (`call_room`).
    calls: crate::observe::CallMap,
    /// The reply id the next call made from this end gets: a counter of this end (so, under the pair's locks the request's enqueue holds), from 1 (0 is the id of a
    /// message that is no call's request), never reused (CALL2: a u64 does not wrap in practice).
    next_call: u64,
    /// The display name (OF6, NM1: **for display only**).
    name: crate::name::DisplayName,
}

pub struct Event {
    signals: u32,
}

/// A process, as a kernel object: what a process handle names.
pub struct ProcessObj {
    pub pid: u64,
    pub terminated: bool,
    /// Stopped by `process_suspend`: raises STOPPED.
    pub stopped: bool,
    /// Resumed by `process_resume` after a stop, and not stopped since: raises RESUMED (NR13).
    pub resumed: bool,
    pub exit_code: i32,
    /// CPU nanoseconds run by the threads that have ended (the live ones are read from the scheduler when asked); the whole figure once
    /// the process is over (the PROCESS topic's CPU time, AB6).
    pub cpu_ns: u64,
    /// The process's CPU clock (OF2): its tag in the scheduler's `ClockTable`; 0 if the table had no free record (the process then has no CPU clock).
    pub clock: crate::cpuclock::ClockTag,
    /// Destroying this object (the last handle closing) kills a still-running process. False
    /// for processes the kernel itself started: their `process_self` handles are only views.
    pub kill_on_close: bool,
    /// For a process the loader started (no creator holds a handle to its object): the handle in the kernel's own table that keeps the object
    /// alive and reachable for the sweep while the process lives; the teardown closes it. `None` for a process a creator holds.
    pub kernel_hold: Option<Handle>,
    /// Its teardown took the record of a process that no `process_start` had committed (OLF1): the PROCESS topic reports NEW until ENDED.
    pub never_ran: bool,
    /// The display name (OF6, NM1: **for display only**, never compared, keyed or decided by).
    pub name: crate::name::DisplayName,
}

/// A user thread, as a kernel object: what a thread handle names.
pub struct ThreadObj {
    pub pid: u64,
    /// The kernel thread behind it, once the spawner has registered it (KT9: the lookup from a handle to its thread).
    pub tid: Option<u64>,
    pub terminated: bool,
    /// Stopped by `thread_suspend` (EX1): raises SUSPENDED.
    pub suspended: bool,
    /// Parked at the return to user mode by a suspend (SGN1): raises STOPPED_AT_USER.
    pub stopped_at_user: bool,
    pub exit_code: i32,
    /// CPU nanoseconds the thread ran, final once it has ended (the THREAD topic's CPU time, AB6).
    pub cpu_ns: u64,
    /// The thread ended with its process, which does not mark the object terminated (its handle may be held): a timer on its CPU clock is set on a subject that is gone (OF2).
    pub gone: bool,
}

/// Which level an exception was offered at (EX2): the process's own channel, then the job's and each ancestor's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExcLevel {
    Process,
    Job(JobId),
}

/// A thread's exception, as a kernel object: what the exception handle names. The thread stays stopped until it is resolved: retried, passed to the
/// next level, or ended with its process; closing the last handle passes it on.
#[derive(Clone)]
pub struct ExceptionObj {
    pub pid: u64,
    pub tid: u64,
    /// `abi::arch::fault` kind, the pc, the faulting address and the architecture's raw cause.
    pub kind: u32,
    pub pc: u64,
    pub address: u64,
    pub cause: u64,
    pub level: ExcLevel,
    /// Which exception of its thread this is (a counter the kernel keeps): a decision counts only for the one the thread is stopped for.
    pub serial: u64,
    /// `exception_resume` has acted on it (or the process ended): closing the handle then does nothing.
    pub resolved: bool,
}

/// One end of a byte-stream socket: what it holds is what its *peer* wrote, in pages (IPK2, `kcore::sockbuf`).
pub struct SocketEnd {
    peer: Option<ObjId>,
    buf: SockBuf,
    peer_closed: bool,
    /// This end called `socket_shutdown`: it writes no more, its peer reads end-of-stream.
    shut: bool,
    /// This end's user signals (bits 24 to 31): as `Channel::user`.
    user: u32,
    /// The free bytes of the last page of the queue this end's writes fill (its peer's `buf`), as of the last thing that changed it under the pair's locks: a
    /// write of this end, or a claim, commit or abort of a read of its peer. What this end's next write of many bytes is staged for, so that the bytes the tail
    /// page takes are staged apart and every page the write links is full (T409). A guess: the write checks it under the lock and is staged again when it does not hold.
    tail_hint: u32,
    /// The rights records queued for this end to read (OQ2, OD464): `Some` exactly for an end of a pair made with `abi::socket_create_flags::RIGHTS`, whose ring its maker paid
    /// for at creation ([`abi::limits::SOCKET_RIGHTS_BYTES`]); `None` for a plain pair, which never holds a record (INVARIANTS SR1) and pays one `Option` test on its paths.
    /// Each record's entry is a reference in flight (IF1).
    rights: Option<crate::fbox::FBox<crate::sockbuf::RightsQ<Entry>>>,
}

/// An interrupt object (IOMMU-SPEC 8.3): of the kind *wired source* (`irq`, an APLIC source: when it fires the kernel masks the source
/// and sets `fired`, the INTERRUPT signal; `interrupt_ack` clears it and unmasks), or of the kind *vector* of a device domain (`vector`,
/// `irq` 0: masked by its interrupt file's enable bit, `kcore::iovec`).
pub struct IrqObj {
    pub irq: u32,
    pub fired: bool,
    /// How many times the kernel claimed this source (a storm would show here).
    pub claims: u64,
    /// A vector's route in the kernel's vector table (`kcore::iovec`): its slot and the slot's generation (a stale one names a dead
    /// vector: it never fires and its acknowledgement is BAD_STATE).
    pub vector: Option<VectorRef>,
}

impl IrqObj {
    /// A notice of IOMMU-SPEC 8.5 for this object's vector `v`, in the one take of the object's lock that holds all of it (ODV2, P5 (a); LA4 Q1): `file_op` is
    /// the file protocol (`kcore::iovec::file_notice`), run only when the object is a vector interrupt of `v` that has not fired; when it took the pending
    /// bit, the claim is counted and `fired` is set. Whether the object fired now (so INTERRUPT is asserted). Neither the check of the object, the file's
    /// bits nor the fire may be split from the others: a split leaves the file's enable bit set while the object is fired (D5).
    pub fn vector_notice(&mut self, v: VectorRef, file_op: impl FnOnce() -> bool) -> bool {
        if self.vector != Some(v) || self.fired {
            return false; // (not this vector's, or a stale notice: the bit is the acknowledgement's to take)
        }
        if !file_op() {
            return false;
        }
        self.claims = self.claims.saturating_add(1);
        self.fired = true;
        true
    }

    /// The acknowledgement of this object's vector `v`, in one take of the object's lock (ODV2, P5 (a)): `BadState` unless it is a vector interrupt of `v`
    /// that fired; `fired` is cleared, then `file_op` (the stray bits counted and the file armed: `kcore::iovec::file_arm`) runs, and when it took a bit the
    /// object fires again at once. The claims so far, and whether it fired again (INTERRUPT is asserted then; else it is cleared).
    pub fn vector_ack(
        &mut self,
        v: VectorRef,
        file_op: impl FnOnce() -> bool,
    ) -> Result<(u64, bool), Status> {
        if self.vector != Some(v) || !self.fired {
            return Err(Status::BadState);
        }
        self.fired = false;
        let again = file_op();
        if again {
            self.claims = self.claims.saturating_add(1);
            self.fired = true;
        }
        Ok((self.claims, again))
    }
}

/// A vector object's name for its route: the slot of the kernel's vector table and its generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VectorRef {
    pub n: u32,
    pub gen: u32,
}

/// A device domain (IOMMU-SPEC 4): the domain's id in the kernel's store (`kcore::iodomain::DomainId::raw`), the job that pays for it
/// (the object holds a use of it until its last handle goes: 4.5), and whether a fault record waits in its ring (DEVICE_FAULT, 7.4).
/// The last handle destroys the domain (`needs_cleanup`).
/// A pager object (MM9; OSP5 item 4, OD316; OMM1): the pager's state, all of it under the object's own `OBJ` (SCHED-SMP-SPEC amendment 2026-12-06 (e):
/// "pagers ... are under their own objects' locks"; a swap area is a pager, so its state is here too).
///
/// * `id`: the pager's number (small, sequential: a swap slot carries an area's in its high bits), what its VMOs and needs name it by beside the object.
/// * `end`: the kernel's end of its request channel, a handle in the kernel's own table (the root that keeps the end alive), closed by the destruction
///   (`ksys::pager::pager_destroyed`); `end_obj` is that end's object, read once at creation: every write goes by it, with no table (F11).
/// * `job`: the job that pays for the pager, whose list of pagers names it (`kcore::job::Jobs::pager_add`); the object holds a use of it until its
///   destruction has taken it off the list.
/// * `alive`: false from the moment the pager is found dead or is destroyed; every path checks it first, under the lock (P15).
/// * `waiters`: the index of the threads waiting for its pages, by `(VMO uid, page)` (`klock::waitlist::WaitIndex`, nodes on the waiters' stacks; the rules are `kcore::pager`'s, AVR1).
/// * `area`: the swap area this pager is, once `swap_attach` made it one (T324).
/// * `own`: the object's own id, set by its creator once it is made (the destruction, which is handed the body, unlists it by this).
pub struct PagerObj {
    pub id: u64,
    pub own: Option<ObjId>,
    pub end: Handle,
    pub end_obj: ObjId,
    /// The user end of the request channel (AVR1): the end whose reader makes room, which carries the flush mark (`Shared::flush_mark_set`).
    pub user_end: ObjId,
    pub job: JobId,
    pub alive: bool,
    /// The attaches of file VMOs whose growth this pager allows that are made or under way (`pager_attach_grants`, STR2), under its `OBJ`: a pager with any is never made a swap area (a grant request would be claimed as a swap read). A refused attach gives its count back; a made one is never given back.
    pub grants: u32,
    pub waiters: crate::pager::PagerIndex,
    pub area: Option<alloc::boxed::Box<crate::swap::Area>>,
}

impl core::fmt::Debug for PagerObj {
    /// The fields that name the pager and its state (a derived `Debug` over every field has a frame over the kernel's budget: KT13).
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("PagerObj")
            .field("id", &self.id)
            .field("alive", &self.alive)
            .field("grants", &self.grants)
            .finish_non_exhaustive()
    }
}

impl PagerObj {
    /// A live pager with no waiter and no area.
    pub fn new(id: u64, end: Handle, end_obj: ObjId, job: JobId) -> PagerObj {
        PagerObj {
            id,
            own: None,
            end,
            end_obj,
            user_end: ObjId::NONE,
            job,
            alive: true,
            grants: 0,
            waiters: crate::pager::PagerIndex::new(),
            area: None,
        }
    }
}

/// A job object (S4.5): the ledger id, of which it holds one use, and whether the job and every job below it have no process (the level signal
/// NO_PROCESSES, T308), kept by `sync_job_signals` whenever a process is made or its teardown's last credit is done. **A job has one object** (JBO1,
/// OD336): every handle to the job names it, and so does its job's head (`crate::jobhead`); it lives while a handle names it or the job has a process
/// or a live child job object (its structure reference, `job_direct_up`). Its fields are under its own `OBJ`.
pub struct JobObj {
    pub id: JobId,
    pub no_processes: bool,
    /// The kernel's end of the job's exception channel (EX2; JBO2, Q-JOBEXC (b)): a handle in the kernel's table, so the KSC4 close watch, the peer test
    /// and the send are a channel's as before. Changed only under this object's `OBJ` ([`job_set_exc`], [`job_take_exc`]), with the head's mirror bit
    /// (`JobHeads::has_channel`) in the same take; taken out with the dead body by the destroyer ([`job_object_gone`]), which closes it. So the job's
    /// channel lives until its user end closes (the reap) or it is replaced, and never longer than the job's object.
    pub exc: Option<Handle>,
    /// The display name (OF6, NM1: **for display only**, never compared, keyed or decided by).
    pub name: crate::name::DisplayName,
}

/// A memory-pressure object (T320, OD236 (4)): the level the machine's free memory was at when the kernel last brought the object up to date
/// (`sync_pressure_signals`, at the wake commit): exactly one of the signals `PRESSURE_NORMAL`, `PRESSURE_LOW`, `PRESSURE_CRITICAL`.
pub struct PressureObj {
    pub level: crate::pressure::Level,
}

/// The key under which pressure objects are listed (`Object::track_key`; since JBO1 the only kind listed: a job's object is named by its job's head).
pub const PRESSURE_KEY: u64 = u64::MAX;

/// A clock object (D41, CLK1): what `clock_set` says is in its cell (`kcore::wallclock`), which the timers armed on the clock read.
pub struct ClockObj {
    pub cell: crate::wallclock::ClockRef,
    /// The clock has stepped: `STEPPED` is up.
    pub stepped: bool,
    /// What was last published in the cell, for a call that still holds the cell's name after the object ended.
    pub last: crate::wallclock::Setting,
}

/// A timer object (OF1, KERNEL-V1-SPEC 3.6): its own state (the deadline, the period, the slack, the count, the signal, its home hart and its arming's
/// generation), under the object's lock (OSP4); its entry waits in its hart's queue (`Registry::timers`, under the hart's `TIMERQ`). The registry takes the
/// entry out with the object (`Object::timer`).
pub struct TimerObj {
    pub timer: crate::timer::Timer,
    /// The display name (OF6, NM1: **for display only**, never compared, keyed or decided by).
    pub name: crate::name::DisplayName,
}

pub struct IoDomainObj {
    pub domain: u64,
    pub job: JobId,
    pub fault: bool,
    /// The number of the last fault record whose raise reached this object (`fault_added`): the sequence a clear of `fault` must not pass (ODV2, P11).
    pub fault_seq: u64,
    /// `iodomain_destroy` was called (maps are BAD_STATE from then on; a second destroy does nothing).
    pub destroyed: bool,
    /// The domain's destruction is over, its vectors' identities retired and their charges credited (ODV1): TERMINATED, level-triggered, never cleared.
    pub terminated: bool,
}

/// A resolved device-domain handle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IoDomainRef {
    pub obj: ObjId,
    pub domain: u64,
    pub job: JobId,
    pub destroyed: bool,
}

/// One binding of a port: watch `obj` for `mask`, report as `key`.
struct Binding {
    /// The table and handle the binding was made through (L21c): it ends when that handle is closed, replaced or sent away.
    via: (u64, u64),
    obj: ObjId,
    mask: u32,
    key: u64,
    /// Disarm on delivery (`port_flags::ONESHOT`).
    oneshot: bool,
    /// Edge-triggered (`port_flags::EDGE`, WOB3): ready while `pending` is not 0, whatever the object's level.
    edge: bool,
    /// An EDGE binding's bits asserted (and in the mask) since its last report.
    pending: u32,
    /// A disarmed binding is never ready until `port_rearm`.
    armed: bool,
    /// The bound object is gone (a touch of it found no signals): the binding is on the port's dead chain, waiting to be pruned and credited.
    dead: bool,
    /// The byte count of the binding (D32; 0: none): its READABLE means "at least this many bytes are queued, or the stream has ended, or the peer can add no more", the end's own
    /// low-water mark playing no part. Fixed for the binding's life.
    min: u64,
    /// The last poll call that reported it (`PortObj::polls`): a call's later rounds stop at a binding they reported already (WN4). It fills padding.
    seen: u32,
}

impl Binding {
    /// Is this binding ready, given its object's `signals` now (`None`: gone)? A level binding: a watched bit is up. An EDGE binding (P1, WOB3): a bit of its
    /// mask was asserted since its last report.
    fn is_ready(&self, signals: Option<Shown>) -> bool {
        self.armed
            && !self.dead
            && signals.is_some_and(|s| {
                if self.edge {
                    self.pending != 0
                } else {
                    s.for_min(self.min) & self.mask != 0
                }
            })
    }
}

/// A user packet a thread posted with `port_queue` (OF3): the caller's key and 32 bytes.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Packet {
    key: u64,
    payload: [u8; abi::port_packet::PAYLOAD_BYTES],
}

/// What a port's slot holds.
enum Item {
    Free,
    Binding(Binding),
    Packet(Packet),
}

/// The "no slot" of the links.
const NIL: u32 = u32::MAX;

/// One slot of a port (OF3): a binding or a packet, and its place in the port's **ready list**, the one first-come order of everything a poll can report.
/// A packet is always in the list; a binding is in it exactly while it is ready (armed, its object alive with a watched signal asserted: P1).
struct PortSlot {
    item: Item,
    /// The ready list's links (`NIL` when the slot is not in it).
    prev: u32,
    next: u32,
    listed: bool,
    /// A free slot's successor on the free list; a dead binding's successor on the dead chain.
    link: u32,
    /// A dead binding's predecessor on the dead chain (IPK4: the chain is doubly linked, so a binding leaves it in constant time, whoever ends it), and whether it is on it.
    dprev: u32,
    dchained: bool,
    /// How many times the slot was taken again after it was freed (wrapping): a poll that took a binding with no lock held after it names the binding
    /// by its slot and this, so an unbind and a new bind landing in the same slot meanwhile, even of the same object and key, is told apart (OSP4 part
    /// 3, re-review B4).
    pub(crate) gen: u32,
}

/// What a poll takes from a port's ready list.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PortItem {
    /// A bound object's signals: the binding's key and `signals & mask`.
    Signal { key: u64, observed: u32 },
    /// A packet posted with `port_queue`.
    User {
        key: u64,
        payload: [u8; abi::port_packet::PAYLOAD_BYTES],
    },
}

/// A wait set. Bindings hold no references: a destroyed object's binding is pruned.
///
/// **The ready list (OF3, W-SPEC 3, T220).** The slots are a slab (a binding keeps its slot for its life, so the registry's reverse index can name it); the ready
/// list threads through them, oldest first. A touch of a bound object (`binding_signals`) puts its bindings in the list when they become ready, at the tail,
/// and takes them out when they stop; a poll takes the head; a binding it reports that stays ready (level) goes to the tail, behind everything that was
/// waiting. So a poll costs O(1) per packet it reports, and a touch O(1) per binding of the touched object, whatever the number of bindings. The scan of the
/// bindings (`scan_ready`) is kept as the test oracle (P1).
pub struct PortObj {
    slots: crate::chunkvec::ChunkVec<PortSlot>,
    /// The slot of each binding by its key (T192: `port_bind`, `port_unbind` and `port_rearm` look a binding up by key, which was a scan of every slot). Kept
    /// in step by `take_slot` and `free_slot`; its room is made by `room`.
    keys: Option<crate::fbox::FBox<crate::fmap::FMap<u64, u32>>>,
    /// The first free slot.
    free: u32,
    /// Head (oldest) and tail of the ready list, and its length.
    head: u32,
    tail: u32,
    listed: usize,
    /// The number of the last poll call that began (never 0 once one has; WN4).
    polls: u32,
    /// How many slots hold a binding and how many a packet.
    bindings: usize,
    packets: usize,
    /// The chain of bindings whose object is gone (`binding_signals` found it dead) and that `prune_port` has yet to remove.
    dead: u32,
    /// Whether the port's job has paid for the index of keys (`KEYS_FLOOR_BYTES`, with the port's first binding): the index is kept until the port goes (IPK4).
    keys_paid: bool,
    /// The job the port is charged to (the port object's own, set when the port is made and never moved), kept here so that a binding or a packet is charged
    /// and credited **in the take of `PORTQ` that makes or ends it**. A destruction takes this state out under `PORTQ`, then credits what it still holds
    /// ([`PortQ::charge`]) and only then gives up the job's use, so every charge is credited exactly once. The object slot's copy is no use for that: a
    /// destruction empties it before it takes this state (a credit looked up there after the removal was lost: `port_concurrency`).
    pub(crate) job: Option<crate::job::JobId>,
    /// The concurrency limit (IPF2; 0: none), fixed for the port's life. The hook's copy is in the slot's words (`portwait::PortGate`).
    limit: u32,
    /// The threads waiting to take from the port, by priority (IPF2).
    waiters: crate::observe::PortWaiters,
}

/// What a port keeps under its second lock (`PORTQ`, OSP4 phase 2): its ready list and bindings (`port`, `None` in the cell of any other object), the
/// threads that wait on it and the word they were last told. A bound object's touch reaches here with no lock of the port's slot (`OBJ`), so a port's
/// waits and its bindings' cascade never take two slot locks.
#[derive(Default)]
pub struct PortQ {
    /// (Boxed: every object's cell holds a `PortQ`, and only a port's needs the port's state.)
    pub(crate) port: Option<crate::fbox::FBox<PortObj>>,
    ol: crate::obsrec::ObsList,
    sig: u32,
}

impl PortQ {
    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: binding and packet counts are bounded by the job quotas and MAX_BINDINGS_PER_OBJECT
    fn charge(&self) -> usize {
        self.port.as_ref().map_or(0, |p| {
            p.bindings * BINDING_COST
                + p.packets * PACKET_COST
                + if p.keys_paid {
                    KEYS_FLOOR_BYTES as usize
                } else {
                    0
                }
        })
    }
}

/// The slots a new port's slab has room for (`port_create_in`): a hot `port_queue` fills them with no allocation under `PORTQ`.
const PORT_FIRST: usize = 4;

impl PortObj {
    /// The checks and the charge of a new binding under `key` (nothing changes on a refusal): the key is free, the port holds fewer than `MAX_BINDINGS_PER_OBJECT`
    /// bindings (IPK4, OD406 (3): the bound of the work of the calls that walk its list), there is room for the slot and the index entry, and the port's job
    /// can be charged the binding's cost, a queued-data cost like a message's (a frame of its own: KT13).
    #[inline(never)]
    fn bind_admit(&mut self, key: u64, jobs: &mut dyn JobsAt) -> Result<(), Status> {
        if !cfg!(feature = "fault-bind-check-apart") {
            if self.find_key(key).is_some() {
                return Err(Status::InvalidArgs);
            }
            if self.bindings >= MAX_BINDINGS_PER_OBJECT {
                return Err(Status::Quota);
            }
        }
        // (the charge comes before the room: the index of keys is allocated, and kept for the life of the port, only for a bind the job has paid for)
        let cost = self.bind_charge();
        self.charge_ipc(cost, jobs)?;
        if !cfg!(feature = "fault-bind-check-apart") && self.room(true).is_err() {
            self.credit_ipc(cost, jobs);
            // (the index made for it, if this was the first, is not paid for: it goes)
            if !self.keys_paid && self.bindings == 0 {
                self.keys = None;
            }
            return Err(Status::NoMemory);
        }
        Ok(())
    }

    /// `cost` bytes of queued data charged to the port's job (the port's `PORTQ` held).
    fn charge_ipc(&self, cost: u64, jobs: &mut dyn JobsAt) -> Result<(), Status> {
        match self.job {
            Some(j) => jobs
                .at(|jl| jl.charge(j, Resource::IpcBytes, cost))
                .map_err(|e| e.status()),
            None => Ok(()),
        }
    }

    /// `cost` bytes of queued data given back to the port's job, in the take of `PORTQ` that ended what they paid for.
    pub(crate) fn credit_ipc(&self, cost: u64, jobs: &mut dyn JobsAt) {
        if let Some(j) = self.job {
            jobs.at(|jl| jl.credit(j, Resource::IpcBytes, cost));
        }
    }

    /// What the next binding is charged: its own cost, and the index of keys if the port has not paid for it yet.
    #[inline(never)]
    fn bind_charge(&self) -> u64 {
        (BINDING_COST as u64).saturating_add(if self.keys_paid { 0 } else { KEYS_FLOOR_BYTES })
    }

    /// A port's state, with concurrency limit `limit` (0: none) (NO_MEMORY).
    fn try_new(limit: u32) -> Result<crate::fbox::FBox<PortObj>, Status> {
        crate::fbox::FBox::try_new_with(move || PortObj {
            limit,
            waiters: crate::observe::PortWaiters::new(),
            slots: crate::chunkvec::ChunkVec::new(),
            keys: None,
            keys_paid: false,
            job: None,
            free: NIL,
            head: NIL,
            tail: NIL,
            listed: 0,
            polls: 0,
            bindings: 0,
            packets: 0,
            dead: NIL,
        })
        .map_err(|_| Status::NoMemory)
    }

    /// Room for one more slot (an R point: nothing has changed when it fails). A binding also needs room in the key index; a packet does not, so a
    /// port that only carries packets (every thread's exception port) holds no index.
    fn room(&mut self, binding: bool) -> Result<(), crate::fmap::NoMem> {
        if binding {
            // (a port with no binding holds no index; the first binding makes it: a port is a large object, and a map in it would be in every kernel object's slot)
            if self.keys.is_none() {
                self.keys = Some(
                    crate::fbox::FBox::try_new(crate::fmap::FMap::new())
                        .map_err(|_| crate::fmap::NoMem)?,
                );
            }
            if let Some(k) = self.keys.as_mut() {
                k.reserve(1)?;
            }
        }
        if self.free != NIL {
            return Ok(());
        }
        self.slots.try_reserve(1)
    }

    /// A slot holding `item`, not in the list (the room was made by `room`: this allocates nothing).
    fn take_slot(&mut self, item: Item) -> u32 {
        let key = match &item {
            Item::Binding(b) => Some(b.key),
            _ => None,
        };
        let i = self.take_slot_raw(item);
        if let Some(k) = key {
            if let Some(m) = self.keys.as_mut() {
                m.insert_reserved(k, i).reserved();
            }
        }
        i
    }

    fn take_slot_raw(&mut self, item: Item) -> u32 {
        if self.free != NIL {
            let i = self.free;
            if let Some(s) = self.slots.get_mut(i as usize) {
                self.free = s.link;
                *s = PortSlot {
                    item,
                    prev: NIL,
                    next: NIL,
                    listed: false,
                    link: NIL,
                    dprev: NIL,
                    dchained: false,
                    gen: s.gen.wrapping_add(1),
                };
            }
            return i;
        }
        self.slots
            .try_push(PortSlot {
                item,
                prev: NIL,
                next: NIL,
                listed: false,
                link: NIL,
                dprev: NIL,
                dchained: false,
                gen: 0,
            })
            .reserved();
        u32::try_from(self.slots.len().saturating_sub(1)).unwrap_or(NIL)
    }

    /// Give slot `i` back (it must not be in the list or the dead chain).
    fn free_slot(&mut self, i: u32) {
        if let Some(s) = self.slots.get_mut(i as usize) {
            if let Item::Binding(b) = &s.item {
                if let Some(m) = self.keys.as_mut() {
                    m.remove(&b.key);
                }
            }
            s.item = Item::Free;
            s.link = self.free;
            self.free = i;
        }
    }

    /// Slot `i` to the tail of the ready list (if it is not in it already).
    fn list_push(&mut self, i: u32) {
        let tail = self.tail;
        match self.slots.get_mut(i as usize) {
            Some(s) if !s.listed && !matches!(s.item, Item::Free) => {
                s.listed = true;
                s.prev = tail;
                s.next = NIL;
            }
            _ => return,
        }
        if let Some(t) = self.slots.get_mut(tail as usize) {
            t.next = i;
        } else {
            self.head = i;
        }
        self.tail = i;
        self.listed = self.listed.saturating_add(1);
    }

    /// Slot `i` to the head of the ready list (if it is not in it already): a hot poll's put-back of what it took (`hot::port_poll`).
    fn list_push_front(&mut self, i: u32) {
        let head = self.head;
        match self.slots.get_mut(i as usize) {
            // (a free slot is never listed: a put-back that names one is refused, OSP4 part 3 review M2)
            Some(s) if !s.listed && !matches!(s.item, Item::Free) => {
                s.listed = true;
                s.prev = NIL;
                s.next = head;
            }
            _ => return,
        }
        if let Some(h) = self.slots.get_mut(head as usize) {
            h.prev = i;
        } else {
            self.tail = i;
        }
        self.head = i;
        self.listed = self.listed.saturating_add(1);
    }

    /// Slot `i` out of the ready list (if it is in it).
    fn list_remove(&mut self, i: u32) {
        let (prev, next) = match self.slots.get_mut(i as usize) {
            Some(s) if s.listed => {
                s.listed = false;
                let r = (s.prev, s.next);
                s.prev = NIL;
                s.next = NIL;
                r
            }
            _ => return,
        };
        match self.slots.get_mut(prev as usize) {
            Some(p) => p.next = next,
            None => self.head = next,
        }
        match self.slots.get_mut(next as usize) {
            Some(n) => n.prev = prev,
            None => self.tail = prev,
        }
        self.listed = self.listed.saturating_sub(1);
    }

    /// Binding `i` off the dead chain, if it is on it (a doubly linked chain: constant work, whoever ends the binding: the pruner, a bind of its key, an unbind).
    fn dead_unlink(&mut self, i: u32) {
        let Some(s) = self.slots.get_mut(i as usize) else {
            return;
        };
        if !s.dchained {
            return;
        }
        let (prev, next) = (s.dprev, s.link);
        s.dchained = false;
        s.dprev = NIL;
        s.link = NIL;
        match self.slots.get_mut(prev as usize) {
            Some(pr) => pr.link = next,
            None => self.dead = next,
        }
        if let Some(n) = self.slots.get_mut(next as usize) {
            n.dprev = prev;
        }
    }

    fn binding(&self, i: u32) -> Option<&Binding> {
        match self.slots.get(i as usize) {
            Some(PortSlot {
                item: Item::Binding(b),
                ..
            }) => Some(b),
            _ => None,
        }
    }

    /// How many times slot `i` was taken again after it was freed (its generation, as a poll's take names it): a call that read a binding in one take and
    /// means to end it in another checks it, so a slot freed and taken by another binding meanwhile is told apart (ORG2, P2c).
    fn slot_gen(&self, i: u32) -> Option<u32> {
        self.slots.get(i as usize).map(|s| s.gen)
    }

    fn binding_mut(&mut self, i: u32) -> Option<&mut Binding> {
        match self.slots.get_mut(i as usize) {
            Some(PortSlot {
                item: Item::Binding(b),
                ..
            }) => Some(b),
            _ => None,
        }
    }

    /// The slot of the binding with `key`, if any (`port_bind`, `port_unbind` and `port_rearm` look bindings up by key: the index `keys`).
    fn find_key(&self, key: u64) -> Option<u32> {
        self.keys.as_ref().and_then(|m| m.get(&key)).copied()
    }

    /// The binding in `i` is ready now, given its object's `signals` (`None`: gone).
    fn ready_with(&self, i: u32, signals: Option<Shown>) -> bool {
        self.binding(i).is_some_and(|b| b.is_ready(signals))
    }

    /// Bring binding `i` into line with its object's signals: into the list when it is ready and is not in it, out when it is not and is; a dead one on the
    /// dead chain. The one step of the list's upkeep (every change of a binding's readiness goes through it).
    fn note(&mut self, i: u32, signals: Option<Shown>) -> bool {
        // (only a binding: a slot freed and taken again by a packet is not a binding's to unlist, whatever told it; the cascades tell slots by the
        // objects' lists, which a removal leaves before it frees the slot, and this is the second guard)
        if self.binding(i).is_none() && !cfg!(feature = "fault-unbind-frees-first") {
            return false;
        }
        if signals.is_none() {
            let dead = self.dead;
            if let Some(b) = self.binding_mut(i) {
                if !b.dead {
                    b.dead = true;
                    if let Some(s) = self.slots.get_mut(i as usize) {
                        s.link = dead;
                        s.dprev = NIL;
                        s.dchained = true;
                    }
                    if let Some(h) = self.slots.get_mut(dead as usize) {
                        h.dprev = i;
                    }
                    self.dead = i;
                }
            }
        }
        let ready = self.ready_with(i, signals);
        let listed = self.slots.get(i as usize).is_some_and(|s| s.listed);
        if ready && !listed {
            self.list_push(i);
            true
        } else if !ready && listed {
            self.list_remove(i);
            true
        } else {
            false
        }
    }

    /// Is the port readable (something in the ready list)?
    fn readable(&self) -> bool {
        self.listed > 0
    }
}

/// Every kernel object kind so far; later milestones add variants.
pub enum KObj {
    Channel(Channel),
    Event(Event),
    /// A memory object, by `VmoRef` (the id in the VMO store and the VMO's uid: OD415), and its flags (`vmo_obj`: the file's maker, the level NO_HOLDERS). **A VMO is memory** (STR20): its holder reads, writes,
    /// maps and resizes it with the `vmo_` calls, as its rights allow.
    Vmo(crate::aspace::VmoRef, u8),
    /// A **File** (STR20, OD445): what a file server lets others hold of a file's VMO, or a private copy of one (`file_copy`). A second object on the same VMO, with the flags of `file_obj` (what it is counted as, what it
    /// can do, whether it is a copy). It is mapped, streamed, copied and read by request; every `vmo_` call on it is WRONG_TYPE.
    File(crate::aspace::VmoRef, u8),
    Process(ProcessObj),
    Thread(ThreadObj),
    /// A thread's fault, offered to a handler (EX2).
    Exception(ExceptionObj),
    /// A pager (MM9): its number, its state (OMM1: its life, its waiters, its request channel's end, its swap area) under its own `OBJ`.
    Pager(PagerObj),
    Socket(SocketEnd),
    /// A port (its ready list, bindings and waiters are under its second lock: `PortQ`); the object keeps its display name.
    Port(crate::name::DisplayName),
    /// A job (S4.5): the ledger id (the object holds one use of it) and its NO_PROCESSES signal.
    Job(JobObj),
    /// An interrupt source (S6a-2): its PLIC source number and whether it fired and awaits `ack`.
    Interrupt(IrqObj),
    /// The root resource (S6): the authority to mint device memory, DMA buffers and interrupts.
    Resource,
    /// A device domain (IOMMU6).
    IoDomain(IoDomainObj),
    /// The debug resource (HD4): the authority to write to the kernel's console and read its counters.
    Debug,
    /// A memory-pressure object (T320): the level signals of the machine's free memory.
    Pressure(PressureObj),
    /// A timer (OF1): a deadline with no thread attached, and the level signal SIGNALED a port can bind.
    Timer(TimerObj),
    Clock(ClockObj),
    /// The swap resource (T323, S6-SPEC amendment 2026-12-01): a child of the root resource, the authority to set a job's NONPAGED flag (and, with the swap
    /// areas, to register one). Derived from the root resource with `resource_swap`; held by the swap pager and the service that attaches swap areas only.
    Swap,
    /// A read request (AVR2, OD416): the address of its record (`aread::ReadReq`, a heap cell that never moves, freed once by whoever its state word names, AR1) and whether
    /// READABLE has been raised.
    ReadRequest(ReadReqObj),
    /// A stream (STR1, OD394): a VMO reference and the key of the stream's words (its seek offset, append flag and seek hold) in the VMO's file record, under the VMO's family's lock.
    Stream(StreamObj),
    /// The body of a destroyed port whose slots are still to be freed (IPK4): `Dying::begin` leaves it in the port's slot, on the destroyer's list, when the port held
    /// more than `INLINE_DROP_MSGS` slots, and `Dying::pay` frees them in slices (`Object::take_watched`, `Object::shed`), each binding leaving its object's list as its slot
    /// goes. No id names it (the object is gone for every count): it is only the list's.
    PortShell(PortShell),
}

/// What a destroyed port's body keeps while its slots are freed in slices (`KObj::PortShell`).
pub struct PortShell {
    /// The port's id (the one its bindings are listed under in their objects' lists).
    id: ObjId,
    port: crate::fbox::FBox<PortObj>,
}

/// The flags of a File object (`KObj::File`, STR20, OD445). The bits are disjoint from [`vmo_obj`]'s, so that the one release of an object's reference (`vmofam::release_vmo_object`) reads either kind's flags.
pub mod file_obj {
    /// Made by `file_create`: what it holds is outside the maker's (the file's `outside` counts it). A copy (`file_copy`) is not counted in its own file: it is counted, as a PRIVATE child, in the file it was made from.
    pub const COUNTED: u8 = 1;
    /// A File made with EXECUTE (counted in `exec_out`).
    pub const EXEC: u8 = 2;
    /// A File made with WRITE (counted in `write_out`).
    pub const WRITE: u8 = 4;
    /// A private copy (`file_copy`): the FILE topic's COPY. Its writes are its holder's own, through a mapping only.
    pub const COPY: u8 = 32;
}

/// The flags of a VMO object (`KObj::Vmo`, STR7, OD396): the file's maker, and its level.
pub mod vmo_obj {
    /// The file's maker's object (`FileRec::server`): it carries the level NO_HOLDERS.
    pub const SERVER: u8 = 8;
    /// NO_HOLDERS is up (only on a SERVER object): the file's `outside` was 0 when it was last settled.
    pub const NO_HOLDERS: u8 = 16;
}

/// The body of a stream's object (STR1): the VMO it holds one reference on, and the key of its record in that VMO's file (`Vmos::stream_new`). The object's destruction
/// ends the stream's waiters and takes the record out (`kernel::user::hold::stream_destroyed`) and gives the VMO reference back. `view` (STR7): made from a File that `file_create` made, so the VMO's
/// `outside` counts it (and `write_out` if it can write); its destruction gives the count back in the section that gives the reference back. `file` (STR20): made from a **File** (a copy included), the side of the
/// server's clients: its writes are bound by the server's grants (a stream made from a VMO handle is the server's own side: it asks no grant and raises the limit).
#[derive(Debug, Clone, Copy)]
pub struct StreamObj {
    pub vmo: crate::aspace::VmoRef,
    pub key: u64,
    pub view: bool,
    pub write: bool,
    /// Made from a File (STR20): see above.
    pub file: bool,
    /// The handle the stream was made from had COMMIT (STR18, item 11, OD445): a write through it may commit and charge the pages of a RESERVE VMO nobody has committed. A stream made without it cannot spend
    /// the creator's quota (INVARIANTS V3), unless it was made from a File of a file that had a granter (`granted`: the server's grant bounds the write).
    pub commit: bool,
    /// The handle the stream was made from had RESIZE (STR18, review item 1): a write through it may grow a RESIZABLE VMO that has no granter, which charges the VMO's creator for the pages it gains (as
    /// `vmo_set_size` does). A stream made without it takes only the bytes that fit in the size the VMO has, unless it is made from a File of a file that has a granter (the server's grant bounds the growth).
    pub resize: bool,
    /// The stream was made from a File of a file that had a granter at the time (STR18, review item 2; STR20 narrows it to a File): only such a stream may commit a RESERVE VMO's pages without COMMIT, the server's grant
    /// bounding the write. A granter attached later does not widen a stream that exists, and a stream made from a VMO handle (whose holder with RESIZE and WRITE may attach a granter of its own) never has it.
    pub granted: bool,
}

/// The body of a read request's object: the record is not owned by it (a step in another thread may outlive the object's destruction, AR1).
#[derive(Debug)]
pub struct ReadReqObj {
    /// The record's address (`ReadReq::addr`).
    pub addr: usize,
    /// READABLE has been raised (set under the object's `OBJ`, by `read_request_done`).
    pub done: bool,
}

impl KObj {
    /// The object's index in the kernel's diagnostic tables of kinds (its dumps count live objects by kind): every variant is named.
    pub fn kind_index(&self) -> usize {
        match self {
            KObj::Channel(_) => 0,
            KObj::Event(_) => 1,
            KObj::Vmo(..) => 2,
            KObj::Process(_) => 3,
            KObj::Thread(_) => 4,
            KObj::Exception(_) => 5,
            KObj::Pager(_) => 6,
            KObj::Socket(_) => 7,
            KObj::Port(_) | KObj::PortShell(_) => 8,
            KObj::Job(_) => 9,
            KObj::Interrupt(_) => 10,
            KObj::Resource => 11,
            KObj::IoDomain(_) => 12,
            KObj::Debug => 13,
            KObj::Pressure(_) => 14,
            KObj::Swap => 15,
            KObj::Timer(_) => 16,
            KObj::ReadRequest(_) => 17,
            KObj::Stream(_) => 18,
            KObj::File(..) => 19,
            KObj::Clock(_) => 20,
        }
    }

    /// The object's kind as the ABI numbers it (`abi::info::kind`, `object_get_info`'s HANDLE_BASIC, AC5). Every variant is named: a new kind is given
    /// its number here, deliberately.
    pub fn kind_code(&self) -> u64 {
        use abi::info::kind;
        match self {
            KObj::Channel(_) => kind::CHANNEL,
            KObj::Event(_) => kind::EVENT,
            KObj::Vmo(..) => kind::VMO,
            KObj::Process(_) => kind::PROCESS,
            KObj::Thread(_) => kind::THREAD,
            KObj::Exception(_) => kind::EXCEPTION,
            KObj::Pager(_) => kind::PAGER,
            KObj::Socket(_) => kind::SOCKET,
            KObj::Port(_) | KObj::PortShell(_) => kind::PORT,
            KObj::Job(_) => kind::JOB,
            KObj::Interrupt(_) => kind::INTERRUPT,
            KObj::Resource => kind::RESOURCE,
            KObj::IoDomain(_) => kind::DEVICE_DOMAIN,
            KObj::Debug => kind::DEBUG,
            KObj::Pressure(_) => kind::PRESSURE,
            KObj::Timer(_) => kind::TIMER,
            KObj::Swap => kind::SWAP,
            KObj::ReadRequest(_) => kind::READ_REQUEST,
            KObj::Stream(_) => kind::STREAM,
            KObj::File(..) => kind::FILE,
            KObj::Clock(_) => kind::CLOCK,
        }
    }
}

impl KObj {
    /// The display name an object of this kind holds in its own record (OF6): the kinds that have a name and keep it here. A VMO's name is in the VMO store
    /// (`Vmos::name`, the object holds only its id), a thread's in the scheduler's record of it, and the other kinds have none (`None`). **For display only (NM1).**
    pub fn display_name(&self) -> Option<&crate::name::DisplayName> {
        match self {
            KObj::Channel(c) => Some(&c.name),
            KObj::Process(p) => Some(&p.name),
            KObj::Port(n) => Some(n),
            KObj::Job(j) => Some(&j.name),
            KObj::Timer(t) => Some(&t.name),
            _ => None,
        }
    }

    /// The same, to replace: the one place a name is written (`set_display_name`).
    fn display_name_mut(&mut self) -> Option<&mut crate::name::DisplayName> {
        match self {
            KObj::Channel(c) => Some(&mut c.name),
            KObj::Process(p) => Some(&mut p.name),
            KObj::Port(n) => Some(n),
            KObj::Job(j) => Some(&mut j.name),
            KObj::Timer(t) => Some(&mut t.name),
            _ => None,
        }
    }

    /// Whether `object_set_name` and the NAME topic accept this kind: a process, thread, VMO, job, channel, port or timer. (A thread's name is the scheduler's
    /// record's and a VMO's the store's: `display_name` is `None` for both.)
    pub fn is_nameable(&self) -> bool {
        matches!(self, KObj::Vmo(..) | KObj::Thread(_)) || self.display_name().is_some()
    }
}

/// Replace the display name of the object `obj` holds in its record, whole (OF6; `false`: the kind keeps none there, or the object is gone). **For display
/// only (NM1).** No allocation and nothing that can fail: the name was checked when its `DisplayName` was made, so the replacement is atomic.
pub fn set_display_name(reg: &mut Kobjs, obj: ObjId, name: crate::name::DisplayName) -> bool {
    reg.with_obj(obj, |o| match o.display_name_mut() {
        Some(slot) => {
            *slot = name;
            true
        }
        None => false,
    })
    .unwrap_or(false)
}

impl SocketEnd {
    /// A write that carried a handle to this end was refused for a full ring and no record has left it since: its writer's WRITABLE is low (OQ2).
    fn rights_held(&self) -> bool {
        self.rights
            .as_ref()
            .is_some_and(|q| q.wait() && q.is_full())
    }
}

impl Object for KObj {
    type Q = PortQ;

    fn kind_rights_mask(&self) -> u32 {
        use abi::rights::{DomainRights, JobRights, ProcessRights, TimerRights, VmoRights};
        match self {
            KObj::Timer(_) => TimerRights::MASK.bits(),
            KObj::Vmo(..) => VmoRights::MASK.bits(),
            KObj::File(..) => abi::rights::FileRights::MASK.bits(),
            KObj::Process(_) => ProcessRights::MASK.bits(),
            KObj::Job(_) => JobRights::MASK.bits(),
            KObj::IoDomain(_) => DomainRights::MASK.bits(),
            KObj::Clock(_) => abi::rights::ClockRights::MASK.bits(),
            _ => 0,
        }
    }

    fn clock_cell(&self) -> Option<crate::wallclock::ClockRef> {
        match self {
            KObj::Clock(c) => Some(c.cell),
            _ => None,
        }
    }

    fn timer(&self) -> Option<&crate::timer::Timer> {
        match self {
            KObj::Timer(t) => Some(&t.timer),
            _ => None,
        }
    }

    /// OSP5: the kinds a close destroys with no `OBJ0` (`object::release_hot`): a channel's and a socket's ends, an event, a port, a VMO (whose store
    /// reference the caller drops after its locks, `vmofam::release_vmo`, as the graveyard's cleanup does), and a timer on the monotonic clock. Not:
    /// a timer on a CPU clock (the CPU list is the registry's, `TimerSet::cpu`), and every kind whose going is the owner's work (a process, a job, an
    /// interrupt, a domain, an exception, a pager, a thread: the graveyard, a kill, a tracked list) or that the kernel holds for itself.
    fn hot_destroyable(&self) -> bool {
        match self {
            KObj::Channel(_)
            | KObj::Socket(_)
            | KObj::Event(_)
            | KObj::Port(_)
            | KObj::Vmo(..)
            | KObj::File(..) => true,
            KObj::Timer(t) => !t.timer.on_cpu_clock(),
            _ => false,
        }
    }

    fn track_key(&self) -> Option<u64> {
        match self {
            KObj::Pressure(_) => Some(PRESSURE_KEY),
            _ => None,
        }
    }

    fn q_for_each_watched(q: &PortQ, f: &mut dyn FnMut(ObjId, u32)) {
        if let Some(p) = &q.port {
            for (i, s) in p.slots.iter().enumerate() {
                if let Item::Binding(b) = &s.item {
                    f(b.obj, u32::try_from(i).unwrap_or(NIL));
                }
            }
        }
    }

    fn q_units(q: &PortQ) -> usize {
        q.port.as_ref().map_or(0, |p| p.slots.len())
    }

    fn adopt_q(&mut self, id: ObjId, q: &mut PortQ) -> bool {
        let Some(port) = q.port.take() else {
            return false;
        };
        *self = KObj::PortShell(PortShell { id, port });
        true
    }

    fn take_watched(&mut self, out: &mut [(ObjId, ObjId, u32)]) -> (usize, usize) {
        let KObj::PortShell(sh) = self else {
            return (0, 0);
        };
        let (mut examined, mut emitted) = (0usize, 0usize);
        // (the slab from its end: a binding's key leaves the index with it, and its entry leaves its object's list, which the caller does with no lock of the slot held)
        while examined < out.len() {
            let Some(slot) = sh.port.slots.pop() else {
                break;
            };
            examined = examined.saturating_add(1);
            if let Item::Binding(b) = slot.item {
                if let Some(m) = sh.port.keys.as_mut() {
                    m.remove(&b.key);
                }
                if let Some(o) = out.get_mut(emitted) {
                    *o = (
                        b.obj,
                        sh.id,
                        u32::try_from(sh.port.slots.len()).unwrap_or(NIL),
                    );
                    emitted = emitted.saturating_add(1);
                }
            }
        }
        (examined, emitted)
    }

    fn q_port(q: &mut PortQ) -> Option<crate::observe::PortRule<'_>> {
        let p = q.port.as_mut()?;
        Some(crate::observe::PortRule {
            ready: p.listed,
            limit: p.limit,
            waiters: &mut p.waiters,
        })
    }

    fn q_binding_signals(
        q: &mut PortQ,
        slot: u32,
        signals: Option<Shown>,
        asserted: Asserted,
    ) -> bool {
        let Some(p) = q.port.as_mut() else {
            return false;
        };
        // (WOB3: an armed EDGE binding accumulates what the mutation asserted of its mask; a disarmed one ignores it. D32: a binding with a byte count hears READABLE
        // as its count decides it)
        if let Some(b) = p.binding_mut(slot) {
            if b.edge && b.armed && !b.dead {
                if let Some(s) = signals {
                    b.pending |= asserted.heard_with(s, b.min) & b.mask;
                }
            }
        }
        p.note(slot, signals)
    }

    fn q_binding_counted(q: &PortQ, slot: u32) -> bool {
        q.port
            .as_ref()
            .and_then(|p| p.binding(slot))
            .is_some_and(|b| b.min > 0)
    }

    fn q_list(q: &mut PortQ) -> Option<(&mut crate::obsrec::ObsList, &mut u32)> {
        q.port.as_ref()?;
        Some((&mut q.ol, &mut q.sig))
    }

    fn q_word(q: &PortQ) -> Option<u32> {
        let p = q.port.as_ref()?;
        Some(if p.readable() { signals::READABLE } else { 0 })
    }

    fn q_charged(q: &PortQ) -> usize {
        q.charge()
    }

    fn call_map(&mut self) -> Option<&mut crate::observe::CallMap> {
        match self {
            KObj::Channel(c) => Some(&mut c.calls),
            _ => None,
        }
    }

    fn call_map_ref(&self) -> Option<&crate::observe::CallMap> {
        match self {
            KObj::Channel(c) => Some(&c.calls),
            _ => None,
        }
    }

    fn is_port(&self) -> bool {
        matches!(self, KObj::Port(_))
    }

    fn signal_word(&self, peer: Option<&KObj>) -> u32 {
        signal_word(self, peer)
    }

    fn fill(&self, peer: Option<&KObj>) -> u32 {
        fill_of(self, peer)
    }

    fn held_count(&self) -> usize {
        match self {
            KObj::Channel(c) => c
                .queued_handles
                .saturating_add(if c.calls.replied_count() == 0 {
                    0
                } else {
                    c.calls
                        .values()
                        .filter_map(CallRec::reply)
                        .map(|m| m.handles.len())
                        .fold(0usize, usize::saturating_add)
                }),
            // (OQ2, IF1: a socket end's rights records are references in flight, as a channel's queued handles are)
            KObj::Socket(s) => s.rights.as_ref().map_or(0, |q| q.len()),
            _ => 0,
        }
    }

    fn take_held(&mut self, out: &mut [ObjId]) -> usize {
        if let KObj::Socket(s) = self {
            // (a destroyed end's records, a few a call (ORG1): each is popped here, and the dying list lowers its in-flight count and releases it)
            let Some(q) = s.rights.as_mut() else { return 0 };
            let mut n = 0usize;
            while let Some(slot) = out.get_mut(n) {
                let Some(e) = q.pop() else { break };
                *slot = e.obj;
                n = n.saturating_add(1);
            }
            return n;
        }
        let KObj::Channel(c) = self else { return 0 };
        let mut n = 0usize;
        // (the replies staged in the end's call records hold handles as queued messages do: they are released the same way, a few a call)
        n = pop_reply_handles(&mut c.calls, out, n);
        if n >= out.len() {
            return n;
        }
        let from_replies = n;
        let mut resume = c.drain_from;
        // (from the first message that may still hold a handle, at most `DRAIN_VISIT` messages a call: the work of a call is bounded whatever the queue holds,
        // and the walk of all the calls is one pass, not one a call)
        let mut next = c.drain_from;
        let mut seen = 0usize;
        while seen < DRAIN_VISIT {
            let Some(serial) = c.queue.range(next..).next().map(|(k, _)| *k) else {
                break;
            };
            seen = seen.saturating_add(1);
            let Some(m) = c.queue.get_mut(&serial) else {
                break;
            };
            n = pop_handles(m, out, n);
            if n >= out.len() {
                resume = serial;
                break;
            }
            next = serial.saturating_add(1);
            resume = next;
        }
        if seen == 0 {
            // (nothing is left to look at: the count says so too, or the dying list would wait for a handle that is not there)
            debug_assert_eq!(c.queued_handles, 0, "the count of queued handles");
            c.queued_handles = 0;
        }
        c.drain_from = resume;
        c.queued_handles = c
            .queued_handles
            .saturating_sub(n.saturating_sub(from_replies));
        n
    }

    fn shell_units(&self) -> usize {
        match self {
            KObj::PortShell(sh) => sh.port.slots.len(),
            // (a queue of up to `INLINE_DROP_MSGS` messages is freed with the body, as the old bound of 128 was)
            KObj::Channel(c) if c.queue.len() > INLINE_DROP_MSGS => c.queue.len(),
            KObj::Socket(s) => s.buf.shell_units(),
            _ => 0,
        }
    }

    fn shed(&mut self, max: usize) -> bool {
        if let KObj::PortShell(sh) = self {
            // (the slots are gone, with their bindings (`take_watched`): what is left is the index and the slab's blocks, freed with the body)
            return !sh.port.slots.is_empty() && max > 0;
        }
        if let KObj::Socket(s) = self {
            return s.buf.shed(max);
        }
        let KObj::Channel(c) = self else { return false };
        for _ in 0..max {
            let Some(serial) = c.queue.first_key_value().map(|(k, _)| *k) else {
                break;
            };
            let Some(m) = c.queue.remove(&serial) else {
                break;
            };
            drop(m);
        }
        // (the room the emptier map does not need goes with it, a few blocks a call)
        let q = c.queue.len();
        c.queue.lower_for(q);
        !c.queue.is_empty()
    }

    fn held(&self, out: &mut dyn FnMut(ObjId)) {
        if let KObj::Socket(s) = self {
            if let Some(q) = s.rights.as_ref() {
                for r in q.iter() {
                    out(r.e.obj);
                }
            }
            return;
        }
        if let KObj::Channel(c) = self {
            for m in c.queue.values() {
                for e in &m.handles {
                    out(e.obj);
                }
            }
            for rec in c.calls.values() {
                if let Some(m) = rec.reply() {
                    for e in &m.handles {
                        out(e.obj);
                    }
                }
            }
        }
    }

    fn held_slice_count(&self, from: Option<u64>) -> usize {
        let KObj::Channel(c) = self else {
            return if from.is_none() { self.held_count() } else { 0 };
        };
        let staged = if from.is_none() {
            c.staged_handles()
        } else {
            0
        };
        // (a slice stops after the message that takes it to `HELD_SLICE_REFS`: at most that and one more message's handles)
        staged.saturating_add(
            c.queued_handles
                .min(crate::object::HELD_SLICE_REFS + abi::limits::MAX_MSG_HANDLES),
        )
    }

    fn held_slice(&self, from: Option<u64>, out: &mut dyn FnMut(ObjId)) -> (usize, Option<u64>) {
        if let KObj::Socket(_) = self {
            // (a ring holds at most `SOCKET_RIGHTS_MAX` records: all of them in the first slice, none after)
            if from.is_none() {
                self.held(out);
            }
            return (0, None);
        }
        let KObj::Channel(c) = self else {
            return (0, None);
        };
        if from.is_none() {
            // (the replies staged in the end's call records: at most one for each call the end has made, in the first slice)
            c.staged_refs(out);
        }
        c.carried_slice(from, out)
    }

    fn peer(&self) -> Option<ObjId> {
        match self {
            KObj::Channel(c) => c.peer,
            KObj::Socket(s) => s.peer,
            _ => None,
        }
    }

    fn needs_cleanup(&self) -> bool {
        matches!(
            self,
            KObj::Vmo(..)
                | KObj::File(..)
                | KObj::Process(_)
                | KObj::Job(_)
                | KObj::Interrupt(_)
                | KObj::IoDomain(_)
                | KObj::Exception(_)
                | KObj::Pager(_)
                | KObj::ReadRequest(_)
                | KObj::Stream(_)
        )
    }

    #[allow(clippy::arithmetic_side_effects)] // INVARIANT: queued costs are bounded by the job's IPC bytes and the machine's memory, far below usize::MAX
    fn charged_bytes(&self) -> usize {
        match self {
            KObj::Channel(c) => c
                .queued_cost
                .saturating_sub(c.free_cost)
                .saturating_add(c.held_cost)
                .saturating_add(c.reply_charge()),
            KObj::Socket(_) => 0,
            _ => 0,
        }
    }

    fn record_bytes(&self) -> u64 {
        match self {
            KObj::Vmo(..) | KObj::File(..) => crate::job::VMO_RECORD_BYTES,
            KObj::Stream(_) => crate::job::STREAM_RECORD_BYTES,
            // (KLIM1: the job's slot of the directory, twice over, and its place in its parent's list, charged with the job's object)
            KObj::Job(j) => job_record_bytes(j.id),
            KObj::Timer(_) => crate::timer::record_bytes(),
            KObj::Clock(_) => clock_record_bytes(),
            KObj::Port(_) | KObj::PortShell(_) => port_record_bytes(),
            KObj::Channel(c) => c
                .reserved
                .saturating_add(CHANNEL_RECORD_BYTES)
                .saturating_add(if c.floored { CHANNEL_FLOOR_BYTES } else { 0 }),
            // (IPK2: the queue's map, and every page the end owns: its reserve, its queue's pages, those a read holds out)
            KObj::Socket(s) => SOCKET_FLOOR_BYTES
                .saturating_add((s.buf.pages_owned() as u64).saturating_mul(PAGE_COST))
                // (OQ2: the ring of rights records, paid by the maker at creation)
                .saturating_add(if s.rights.is_some() {
                    abi::limits::SOCKET_RIGHTS_BYTES
                } else {
                    0
                }),
            _ => 0,
        }
    }

    fn close_watch(&self) -> Option<(usize, u64)> {
        match self {
            KObj::Channel(c) => c.close_tag,
            _ => None,
        }
    }

    fn peer_destroyed(&mut self, lent: bool) {
        match self {
            KObj::Channel(c) => {
                c.peer = None;
                c.peer_closed = true;
                c.lent_hold = lent;
                c.close_tag = None;
            }
            KObj::Socket(s) => {
                s.peer = None;
                s.peer_closed = true;
            }
            _ => {}
        }
    }
}

/// The registry of kernel objects with the answer its section collects in (ORG1, K22): what the object calls take.
pub type Kobjs<'a> = crate::object::ObjsCx<'a, KObj>;

/// The registry of kernel objects with its section answer, owned together (the user state's, a test's world).
pub type KOwned = crate::object::Owned<KObj>;

/// The hot calls over a [`View`] (OSP4 part 3): see the module.
#[path = "ipc_hot.rs"]
pub mod hot;

/// Run `f` on the body of a live object of one kind under its lock (`OBJ`, OSP4): `None` when `id` is not a live object of that kind (and `f` did not run).
macro_rules! with_kind {
    ($name:ident, $variant:ident, $ty:ty) => {
        #[allow(dead_code)]
        pub(crate) fn $name<R>(
            reg: &Registry<KObj>,
            id: ObjId,
            f: impl FnOnce(&mut $ty) -> R,
        ) -> Option<R> {
            reg.with_obj(id, |o| match o {
                KObj::$variant(x) => Some(f(x)),
                _ => None,
            })
            .flatten()
        }
    };
}
with_kind!(with_channel, Channel, Channel);
with_kind!(with_socket, Socket, SocketEnd);

/// Run `f` on a live port's ready list and bindings under its second lock (`PORTQ`, OSP4 phase 2): `None` when `id` is not a live port.
pub(crate) fn with_port<R>(
    reg: &Registry<KObj>,
    id: ObjId,
    f: impl FnOnce(&mut PortObj) -> R,
) -> Option<R> {
    reg.with_q(id, |q| q.port.as_mut().map(|p| f(p))).flatten()
}
with_kind!(with_event, Event, Event);
with_kind!(with_process, Process, ProcessObj);
with_kind!(with_thread, Thread, ThreadObj);
with_kind!(with_interrupt, Interrupt, IrqObj);
with_kind!(with_exception, Exception, ExceptionObj);
with_kind!(with_timer, Timer, TimerObj);
with_kind!(with_iodomain, IoDomain, IoDomainObj);

/// What a handle resolved to (OSP1, T70 section 3): the object it names and the handle's rights. **The one way from a handle to an object**: every
/// lookup in the kernel (`kcore::ipc`'s own `*_of` family included) goes through [`resolve`] or [`resolve_with`], which reads the object's body under
/// its own lock (`OBJ`, OSP4) after the table's lookup (the order is the table's, then the object's: `HT` then `OBJ`, OD276).
#[derive(Clone, Copy)]
pub struct ObjRef {
    /// The object's id.
    pub id: ObjId,
    /// The rights of the handle that named it.
    pub rights: Rights,
}

/// Resolve `h` in `table` to the object it names, of kind `kind` (`abi::info::kind`; `None` for any), through a handle that carries `need`. The errors come in
/// this order, which every call's documentation relies on: BAD_HANDLE (not a handle of the table, or the object is gone), WRONG_TYPE (the object is of
/// another kind), ACCESS_DENIED (the handle lacks `need`).
pub fn resolve(
    reg: &Registry<KObj>,
    table: &dyn Lookup,
    h: Handle,
    kind: Option<u64>,
    need: Rights,
) -> Result<ObjRef, Status> {
    resolve_with(reg, table, h, kind, need, |_| ()).map(|(r, ())| r)
}

/// `resolve_with` for a caller that wants only what `f` makes of the object (under its lock), `f`'s error coming after the handle's.
fn resolve_map<R>(
    reg: &Registry<KObj>,
    table: &dyn Lookup,
    h: Handle,
    kind: Option<u64>,
    need: Rights,
    f: impl FnOnce(&mut KObj) -> Result<R, Status>,
) -> Result<R, Status> {
    resolve_with(reg, table, h, kind, need, f).and_then(|(_, r)| r)
}

/// [`resolve`], and `f` run on the object under its lock in the same take (the errors and their order are `resolve`'s, decided before `f` runs).
pub fn resolve_with<R>(
    reg: &Registry<KObj>,
    table: &dyn Lookup,
    h: Handle,
    kind: Option<u64>,
    need: Rights,
    f: impl FnOnce(&mut KObj) -> R,
) -> Result<(ObjRef, R), Status> {
    resolve_with_id(reg, table, h, kind, need, |o, _| f(o))
}

/// [`resolve_with`], `f` given the object's id too (the table is looked at once).
fn resolve_with_id<R>(
    reg: &Registry<KObj>,
    table: &dyn Lookup,
    h: Handle,
    kind: Option<u64>,
    need: Rights,
    f: impl FnOnce(&mut KObj, ObjId) -> R,
) -> Result<(ObjRef, R), Status> {
    resolve_in(&**reg.cells(), table, h, kind, need, f)
}

/// [`resolve_with_id`] over the slot cells alone (a hot call's: OSP4 part 3).
pub(crate) fn resolve_in<R>(
    cells: &dyn SlotCells<KObj>,
    table: &dyn Lookup,
    h: Handle,
    kind: Option<u64>,
    need: Rights,
    f: impl FnOnce(&mut KObj, ObjId) -> R,
) -> Result<(ObjRef, R), Status> {
    let entry = table.get(h)?;
    let r = crate::object::with_obj_in(cells, entry.obj, |obj| {
        if kind.is_some_and(|k| obj.kind_code() != k) {
            return Err(Status::WrongType);
        }
        if !entry.rights.contains(need) {
            return Err(Status::AccessDenied);
        }
        Ok(f(obj, entry.obj))
    })
    .ok_or(Status::BadHandle)??;
    Ok((
        ObjRef {
            id: entry.obj,
            rights: entry.rights,
        },
        r,
    ))
}

/// [`resolve`], then `f` on the object (given the registry's timers and its id) and, **in the same take** of its lock, its word stored and its observers told (`Registry::with_pair_settled`, OSP4 review finding 4): a resolve, a mutation and its settle are one take. For an object with no peer. `f` answers `Some(asserted)` when it changed the object, `None` when
/// it changed nothing (nothing is settled). The id and `f`'s answer.
fn resolve_settled_id<R>(
    reg: &mut View<'_, KObj>,
    table: &dyn Lookup,
    h: Handle,
    kind: Option<u64>,
    need: Rights,
    f: impl FnOnce(&crate::timer::TimerSet, &mut KObj, ObjId) -> Result<(R, Option<u32>), Status>,
) -> Result<(ObjId, R), Status> {
    let entry = table.get(h)?;
    let id = entry.obj;
    reg.with_pair_settled(id, None, |cx, s, _| {
        let Some(obj) = s.obj.as_mut() else {
            return refused(Err(Status::BadHandle));
        };
        if kind.is_some_and(|k| obj.kind_code() != k) {
            return refused(Err(Status::WrongType));
        }
        if !entry.rights.contains(need) {
            return refused(Err(Status::AccessDenied));
        }
        match f(cx.timers, obj, id) {
            Ok((r, Some(asserted))) => Settled {
                out: Ok((id, r)),
                changed: true,
                asserted,
                arrived: None,
            },
            Ok((r, None)) => refused(Ok((id, r))),
            Err(e) => refused(Err(e)),
        }
    })
    .ok_or(Status::BadHandle)?
}

/// `f` on live object `id`'s body (an object with no peer), then its word stored and its observers told in the same take (as `resolve_settled_id`, for a
/// caller that holds the id). `f` answers `None` to change nothing (and settle nothing), or `Some((r, asserted))`. `None` when `id` is not live or `f`
/// changed nothing.
fn obj_settled<R>(
    reg: &mut Kobjs,
    id: ObjId,
    f: impl FnOnce(&mut KObj) -> Option<(R, u32)>,
) -> Option<R> {
    reg.with_pair_settled(id, None, |_, s, _| match s.obj.as_mut().and_then(f) {
        Some((r, asserted)) => Settled {
            out: Some(r),
            changed: true,
            asserted,
            arrived: None,
        },
        None => refused(None),
    })
    .flatten()
}

/// What a mutation that changed nothing answers (`Registry::with_pair_settled`): nothing is settled.
pub(crate) fn refused<R>(out: R) -> Settled<R> {
    Settled {
        out,
        changed: false,
        asserted: 0,
        arrived: None,
    }
}

/// The handle's own entry (its object and its rights) in `table`, through a handle that carries `need`: [`resolve`] without the object, for a caller that
/// holds a table and no registry. BAD_HANDLE, ACCESS_DENIED. [`resolve`] is this and then the object.
pub fn resolve_entry(table: &dyn Lookup, h: Handle, need: Rights) -> Result<Entry, Status> {
    let entry = table.get(h)?;
    if !entry.rights.contains(need) {
        return Err(Status::AccessDenied);
    }
    Ok(entry)
}

/// The kind of the object `id` is, if it is live (`abi::info::kind`): what a caller that holds an id (not a handle) asks instead of indexing the registry.
pub fn kind_of(reg: &Registry<KObj>, id: ObjId) -> Option<u64> {
    reg.with_obj(id, |o| o.kind_code())
}

/// Is `id` a live object of kind `kind` (`abi::info::kind`)?
pub fn is_kind(reg: &Registry<KObj>, id: ObjId, kind: u64) -> bool {
    kind_of(reg, id) == Some(kind)
}

/// The index of the object `id`'s kind in the kernel's diagnostic tables (`KObj::kind_index`), if it is live.
pub fn kind_index_of(reg: &Registry<KObj>, id: ObjId) -> Option<usize> {
    reg.with_obj(id, |o| o.kind_index())
}

/// The display name of the object `id` (OF6; display only, NM1), if it is live and its kind keeps one in its own record.
pub fn display_name_of(reg: &Registry<KObj>, id: ObjId) -> Option<crate::name::DisplayName> {
    reg.with_obj(id, |o| o.display_name().copied()).flatten()
}

/// The pid and whether it ended, of the process object `id` (None for anything else).
pub fn process_object_state(reg: &Registry<KObj>, id: ObjId) -> Option<(u64, bool)> {
    reg.with_obj(id, |o| match o {
        KObj::Process(p) => Some((p.pid, p.terminated)),
        _ => None,
    })
    .flatten()
}

/// Does the process object `id` die with its last handle (`kill_on_close`: the creator's view of a child)?
pub fn process_kill_on_close(reg: &Registry<KObj>, id: ObjId) -> bool {
    reg.with_obj(id, |o| matches!(o, KObj::Process(p) if p.kill_on_close))
        .unwrap_or(false)
}

/// The kernel thread the thread object `id` stands for, if it has one (`None` for anything else).
pub fn thread_object_tid(reg: &Registry<KObj>, id: ObjId) -> Option<u64> {
    reg.with_obj(id, |o| match o {
        KObj::Thread(t) => t.tid,
        _ => None,
    })
    .flatten()
}

/// Is `id` the live interrupt object of source `irq`?
pub fn interrupt_owns(reg: &Registry<KObj>, id: ObjId, irq: u32) -> bool {
    reg.with_obj(id, |o| matches!(o, KObj::Interrupt(i) if i.irq == irq))
        .unwrap_or(false)
}

/// The kernel memory one object body holds, in bytes (MM5): the size of the object (`KObj`) and the registry slot around it, at the allocator's
/// size for it (`job::charged_bytes`, T254: its size class, a power of two; the doubling of the registry's vector is not counted), charged to the
/// creating job's kernel bytes with the object and credited when the object is destroyed. Queued data has its own charge (`IpcBytes`); handle tables,
/// thread state and the rest are charged where they grow.
pub const OBJECT_BYTES: u64 =
    crate::job::charged_bytes((core::mem::size_of::<KObj>() + crate::object::SLOT_OVERHEAD) as u64);

/// The kernel heap an empty channel end holds beside its body (KLIM6, KLIM15), charged to the creating job's kernel bytes with the object and credited with it
/// (`Object::record_bytes`): the box its queue is in (the queue itself holds no block until the end's first message, [`CHANNEL_FLOOR_BYTES`]). Held by
/// `kcore/tests/record_bytes.rs` against a counting allocator.
pub const CHANNEL_RECORD_BYTES: u64 =
    crate::job::charged_bytes(core::mem::size_of::<Queue>() as u64);
/// The kernel heap a channel end's queue holds from its first message on (KLIM6, OD407 (6), KLIM15), charged to the end's job with that message and credited with the
/// object (`Object::record_bytes`, `Channel::floored`): what `fmap` says every map holds whatever its size is not an entry's, the owner's: the first chunk and the
/// two spare ones (`Channel::fit_maps` keeps room for the queued messages and one more, which is [`MSG_OVERHEAD`] each and these blocks beyond them, and
/// `Channel::lower_maps` leaves one more: four blocks), and the map's lists of chunks. Held by `kcore/tests/record_bytes.rs` against a counting allocator.
pub const CHANNEL_FLOOR_BYTES: u64 =
    4 * (crate::job::charged_bytes(
        (crate::fmap::CHUNK * core::mem::size_of::<(u64, Message)>()) as u64,
    ) + crate::job::charged_bytes(
        (crate::fmap::CHUNK * core::mem::size_of::<(u64, ())>()) as u64,
    )) + 2 * FMAP_FIXED_BYTES;
/// What an `FMap` holds of the heap in its two lists beyond its chunks, as the allocator charges them (the list of chunks' first block, the box of the spare list and
/// its first block).
const FMAP_FIXED_BYTES: u64 = 1024;

/// The kernel memory a port's state holds beside its body (IPF2: its bindings and packets have their own charge, the 64 lists of its waiters are here), at
/// the allocator's size for it: charged to the creating job's kernel bytes with the body and credited with it.
pub fn port_record_bytes() -> u64 {
    crate::job::charged_bytes(core::mem::size_of::<PortObj>() as u64)
}

/// The kind of an object no creating call makes and no policy bit covers (the root resource, the debug and swap resources, an exception object): any payer
/// may pay for one.
pub const NO_KIND: u64 = 0;

/// Who is charged for a new object, and the ledger (T329): the charge carries the [`Payer`], which names the job and the kinds of object the creating call
/// makes, and a payer exists only once the job's creation policy has admitted those kinds (`Jobs::admit`). The object charge asks the policy again
/// (`Jobs::policy`, the union of the denials from the job up to the root) under the ledger, before anything is charged, so no object is ever charged to a job
/// for a call whose kind it, or a job above it, denies (INVARIANTS J10). The fields are private: a charged quota is made only by [`Quota::new`].
pub struct Quota<'a> {
    /// The ledger, reached a charge at a time (OSP4 part 2: `JobsAt::with`, so no object is taken inside the ledger's gate).
    jobs: &'a mut dyn JobsAt,
    /// `None`: the objects are not charged to anyone (the pure tests' convenience calls).
    payer: Option<Payer>,
    /// The slots the call holds for the objects it is to make (ORG2, K1): taken with the admission by [`Quota::objects`] and used by [`Quota::make`]; what a
    /// refusal leaves is given back before the call answers.
    tickets: SlotTickets,
}

impl<'a> Quota<'a> {
    /// Charge the objects made to `payer` (its job and every ancestor).
    pub fn new(jobs: &'a mut dyn JobsAt, payer: Payer) -> Quota<'a> {
        Quota {
            jobs,
            payer: Some(payer),
            tickets: SlotTickets::new(),
        }
    }

    /// Charge nobody (the pure tests' convenience: the objects carry no job).
    pub fn uncharged(jobs: &'a mut dyn JobsAt) -> Quota<'a> {
        Quota {
            jobs,
            payer: None,
            tickets: SlotTickets::new(),
        }
    }

    /// The ledger, for the charges of a creating call that are not objects (a job's use, a VMO's pages).
    pub fn jobs(&mut self) -> &mut dyn JobsAt {
        &mut *self.jobs
    }

    /// The job charged (`None`: nobody).
    pub fn job(&self) -> Option<JobId> {
        self.payer.map(Payer::job)
    }

    /// Charge `n` new objects of `kind` (an `abi::deny` bit, or [`NO_KIND`]) to the job (after applying what destroyed objects gave back).
    fn objects(&mut self, reg: &mut Kobjs, n: u64, kind: u64) -> Result<(), Status> {
        self.objects_with(reg, n, 0, kind)
    }

    /// `objects`, each also holding `extra` bytes of its kind's record (`Object::record_bytes`). The payer must have been admitted for the object's `kind`
    /// (a policed payer for another kind is a kernel bug: ACCESS_DENIED, nothing made; an unpoliced payer and an object of no kind pass), then the creation
    /// policy is asked again (T329: ACCESS_DENIED, nothing charged or made), then the room and the charge.
    fn objects_with(
        &mut self,
        reg: &mut Kobjs,
        n: u64,
        extra: u64,
        kind: u64,
    ) -> Result<(), Status> {
        if let Some(p) = self.payer {
            payer_covers(p, kind)?;
        }
        // (the policy: no lock, LGS3; a charged object's destruction credits the ledger bound to the registry at once, so a host world binds its
        // ledger here, at its first charged creation)
        if let Some(p) = self.payer {
            self.jobs
                .at(|j| j.policy(p.job(), p.kinds()))
                .map_err(|e| e.status())?;
            // (through `at`, and only when none is bound: a `JobsAt::ledger` reach would keep the kernel's gate entered for the rest of the call,
            // and the kernel's registry is bound at boot)
            if reg.ledger().is_none() {
                self.jobs.at(|j| reg.bind_ledger_late(j));
            }
        }
        // (room for the object's destruction to record itself, before anything is charged or made: KT9. KSC6: a refusal for the registry's room, the job's
        // objects or its kernel bytes is for room that garbage may hold: the kernel waits for a pass before it answers)
        if let Err(e) = reg.reserve_for(&mut self.tickets, n as usize) {
            reg.note_short();
            return Err(e);
        }
        let Some(job) = self.job() else {
            return Ok(());
        };
        let r = self.jobs.at(|j| charge_objects(j, job, n, extra));
        if r.is_err() {
            reg.give_back(&mut self.tickets);
            reg.note_short();
        }
        r
    }

    /// Make `obj` in the next of the call's slots (`objects` took them), charged to the payer's job: the object's one reference is the caller's.
    pub fn make(&mut self, reg: &mut Kobjs, obj: KObj) -> ObjId {
        let job = self.job();
        reg.create_charged(&mut self.tickets, obj, job)
    }

    /// `make` for an object that holds its own koid (a process object's id is its koid).
    pub fn make_with(&mut self, reg: &mut Kobjs, make: impl FnOnce(u64) -> KObj) -> ObjId {
        let job = self.job();
        reg.create_charged_with(&mut self.tickets, make, job)
    }

    /// The call is refused after `objects` took its slots (a creating call that fails between): they go back.
    pub fn give_back(&mut self, reg: &mut Kobjs) {
        reg.give_back(&mut self.tickets);
    }

    /// `objects_with` undone, for a creating call that fails after it and before it makes anything: the charge and the slots go back.
    fn refund(&mut self, reg: &mut Kobjs, n: u64, extra: u64) {
        if let Some(job) = self.job() {
            self.jobs.at(|j| uncharge_objects(j, job, n, extra));
        }
        reg.give_back(&mut self.tickets);
    }

    /// The slots the call still holds (the tests' look).
    pub fn held(&self) -> usize {
        self.tickets.len()
    }

    /// One object paid for ahead of its making (the room of an exception, T257): its count and its body charged to the job and its room in `reg` promised,
    /// all or nothing (QUOTA, NO_MEMORY); the charge holds a use of the job, as a charged object's does. The policy first, as for any object. Given back by
    /// [`unpay_promised`]. A quota that charges nobody promises the room alone.
    pub fn pay_promised(&mut self, reg: &mut Kobjs) -> Result<SlotTicket, Status> {
        if let Some(p) = self.payer {
            self.jobs
                .at(|j| j.policy(p.job(), p.kinds()))
                .map_err(|e| e.status())?;
            // (through `at`, and only when none is bound: a `JobsAt::ledger` reach would keep the kernel's gate entered for the rest of the call,
            // and the kernel's registry is bound at boot)
            if reg.ledger().is_none() {
                self.jobs.at(|j| reg.bind_ledger_late(j));
            }
        }
        let ticket = reg.promise()?;
        let Some(job) = self.job() else {
            return Ok(ticket);
        };
        let r = self.jobs.at(|j| {
            j.charge(job, Resource::Objects, 1)
                .map_err(|e| e.status())?;
            if let Err(e) = j.charge(job, Resource::KernelBytes, OBJECT_BYTES) {
                j.credit(job, Resource::Objects, 1);
                return Err(e.status());
            }
            j.retain(job);
            Ok(())
        });
        if r.is_err() {
            reg.unpromise(ticket);
            return Err(r.err().unwrap_or(Status::Quota));
        }
        Ok(ticket)
    }
}

/// Is `payer` admitted for an object of `kind` (`Quota::objects_with`'s first check)? A policed payer for another kind is a kernel bug: ACCESS_DENIED,
/// nothing made; an unpoliced payer and an object of no kind pass.
pub(crate) fn payer_covers(p: Payer, kind: u64) -> Result<(), Status> {
    if p.kinds() != 0 && kind != NO_KIND && p.kinds() & kind == 0 {
        debug_assert!(
            false,
            "a payer admitted for {:#x} charged for a {kind:#x}",
            p.kinds()
        );
        return Err(Status::AccessDenied);
    }
    Ok(())
}

/// The ledger part of an object charge (`Quota::objects_with`, and a hot creation's, OSP5), the ledger held: `n` objects to `job` and their bodies'
/// kernel bytes (each `OBJECT_BYTES` and `extra` of its kind's record), all or nothing (QUOTA for the bytes), and a use of the job for each (each
/// charged object holds one until its credit is applied, so the record cannot be freed while it still has usage).
pub(crate) fn charge_objects(j: &Jobs, job: JobId, n: u64, extra: u64) -> Result<(), Status> {
    j.charge(job, Resource::Objects, n)
        .map_err(|e| e.status())?;
    // (the bodies' memory: all or nothing with the count)
    if j.charge(
        job,
        Resource::KernelBytes,
        n.saturating_mul(OBJECT_BYTES.saturating_add(extra)),
    )
    .is_err()
    {
        j.credit(job, Resource::Objects, n);
        return Err(Status::Quota);
    }
    for _ in 0..n {
        j.retain(job);
    }
    Ok(())
}

/// [`charge_objects`] given back (a hot creation that failed after its charge, OSP5), the ledger held.
pub(crate) fn uncharge_objects(j: &Jobs, job: JobId, n: u64, extra: u64) {
    j.credit(job, Resource::Objects, n);
    j.credit(
        job,
        Resource::KernelBytes,
        n.saturating_mul(OBJECT_BYTES.saturating_add(extra)),
    );
    for _ in 0..n {
        j.release(job);
    }
}

/// One destroyed object's credit (`(job, queued bytes, record bytes)`, as `Registry::credit_now` and `object::Destroyed::credit` give it, LGS3: at once,
/// no lock): its count, its body's kernel bytes, its queued bytes, and the use of the job it held.
pub(crate) fn credit_one(j: &Jobs, (job, bytes, record): (JobId, usize, u64)) {
    j.credit(job, Resource::Objects, 1);
    j.credit(
        job,
        Resource::KernelBytes,
        OBJECT_BYTES.saturating_add(record),
    );
    j.credit(job, Resource::IpcBytes, bytes as u64);
    j.release(job); // the use the object held (see `Quota::objects`)
}

/// A credit a hot destruction returned (`object::Destroyed::credit`, OSP5) applied to the ledger at once, after the caller's locks.
pub fn apply_credit(jobs: &mut dyn JobsAt, credit: (JobId, usize, u64)) {
    jobs.at(|j| credit_one(j, credit));
}

/// Give back what [`Quota::pay_promised`] took for `job`.
pub fn unpay_promised(reg: &mut Kobjs, jobs: &mut dyn JobsAt, job: JobId, ticket: SlotTicket) {
    reg.unpromise(ticket);
    jobs.at(|j| {
        j.credit(job, Resource::Objects, 1);
        j.credit(job, Resource::KernelBytes, OBJECT_BYTES);
        j.release(job);
    });
}

/// Room for `n` new objects with `n` handles each in `table` (OD188): QUOTA when the process's handle table is full (its own limit), NO_MEMORY
/// when the machine has none to give (the table cannot allocate, the kernel's object cap is reached, or the koids left would not cover `n`:
/// `Registry::admit`, CNT1). Nothing changes on `Err`.
fn create_room(reg: &mut Kobjs, table: &mut HandleTable, n: usize) -> Result<(), Status> {
    if table.room() < n {
        return Err(Status::Quota);
    }
    // (the promised objects count: their room is kept, T257; and so do the koids left, CNT1. KSC6: a refusal here is for room garbage may hold)
    if let Err(e) = reg.admit(n) {
        reg.note_short();
        return Err(e);
    }
    table.reserve(n).map_err(|_| Status::NoMemory)?;
    Ok(())
}

/// The kernel bytes `channel_reserve_queue` charges for room for `n` messages on a queue (their entries in the two maps, [`MSG_OVERHEAD`] and, since AVR1, [`KERNEL_MSG_BYTES`] each: a kernel request is paid for by that room).
pub const fn queue_room_bytes(n: usize) -> u64 {
    (n as u64).saturating_mul((MSG_OVERHEAD + KERNEL_MSG_BYTES) as u64)
}

/// The data bytes of a kernel message that an end with room kept takes free (AVR1: `Message::free`): a pager's request, a swap area's and a dirty notice are one request record (`abi::pager::REQUEST_BYTES`).
pub const KERNEL_MSG_BYTES: usize = abi::pager::REQUEST_BYTES;

/// Mark channel end `h` as one whose peer is the kernel's own (`object_signal_peer` on it is NOT_SUPPORTED): a process's bootstrap channel's user end. (`channel_reserve_queue` marks
/// the user end of a pager's and of an exception channel.)
pub fn channel_mark_kernel_peer(
    reg: &mut Kobjs,
    table: &dyn Lookup,
    h: Handle,
) -> Result<(), Status> {
    let me = channel_of(reg, table, h, Rights::NONE)?;
    let _ = with_channel(reg, me, |c| c.kernel_peer = true);
    Ok(())
}

/// Keep room for `EXC_QUEUE_MSGS` messages on the queue of channel end `h` (in `table`) for the end's life, charged as kernel bytes to the end's
/// job and credited with it (T257: an exception channel's user end, so that a message the kernel writes there never grows the queue). QUOTA or
/// NO_MEMORY with nothing changed. Room kept already: nothing more.
#[allow(clippy::expect_used, clippy::unreachable)] // INVARIANT: `channel_of` resolved a channel
pub fn channel_reserve_queue(
    reg: &mut Kobjs,
    table: &dyn Lookup,
    h: Handle,
    jobs: &mut dyn JobsAt,
) -> Result<(), Status> {
    let me = channel_of(reg, table, h, Rights::NONE)?;
    let _ = with_channel(reg, me, |c| c.kernel_peer = true);
    let job = reg.job_of(me);
    // (the end's state at the first look: reserved already, and whether it has its floor)
    let (done, floored) =
        with_channel(reg, me, |c| (c.reserved != 0, c.floored)).unwrap_or((true, true));
    if done {
        return Ok(());
    }
    let bytes = queue_room_bytes(EXC_QUEUE_MSGS);
    // (and the floor's, if the end has none yet: the room kept makes it, KLIM15; given back below if a write made it meanwhile)
    let floor = if floored { 0 } else { CHANNEL_FLOOR_BYTES };
    let charge = bytes.saturating_add(floor);
    let shared = reg.shared().clone();
    // (charge, room and what goes back in **one take** of the end: the end lives, so its use holds the job's record; a charge or a credit outside it could
    // meet a job another thread's close had freed. The look at `reserved` is made again: a keeper that came between the first look and this one has kept
    // it, and nothing is charged; OSP4 review finding 5)
    let kept = with_channel(reg, me, |c| {
        if c.reserved != 0 {
            return Ok(());
        }
        if let Some(job) = job {
            jobs.at(|jl| jl.charge(job, Resource::KernelBytes, charge))
                .map_err(|e| e.status())?;
        }
        // (read in the take that uses it: a read that lends a place meanwhile is counted)
        let lent = shared.lent(me) as usize;
        // (the room of the maps is made first, for the kept messages and those the reads in progress have out; `entries_for` counts the room once it is kept)
        let (was, had_floor) = (c.reserved, c.floored);
        c.reserved = bytes;
        let fitted = c.fit_maps(lent).is_ok();
        let back = if fitted {
            c.floored = true;
            if had_floor {
                floor
            } else {
                0
            }
        } else {
            c.reserved = was;
            if !had_floor {
                c.release_floor();
            }
            charge
        };
        if let (Some(job), true) = (job, back != 0) {
            jobs.at(|j| j.credit(job, Resource::KernelBytes, back));
        }
        if fitted {
            Ok(())
        } else {
            Err(Status::NoMemory)
        }
    });
    // (no channel end any more: nothing was charged)
    kept.unwrap_or(Err(Status::NoMemory))
}

/// What `exception_send` writes: the message's 40 bytes, the thread it is about, and the exception object (made by the send).
pub struct ExceptionMessage<'a> {
    pub words: &'a [u8; 40],
    /// The kernel's handle (in the table given) to the faulting thread's object.
    pub thread: Handle,
    pub exception: ExceptionObj,
    /// The job the exception object is charged to: its charge was paid in advance with the promise of its room (`Registry::promise`).
    pub job: Option<JobId>,
    /// The promise's slot (`Quota::pay_promised`): the exception object is made in it, and it is taken out of here when it is (a refused send leaves it).
    pub ticket: core::cell::Cell<Option<SlotTicket>>,
}

/// Write an exception's message on the peer of channel end `ch` (a handle in `table`, the kernel's) with **nothing allocated** (T257, OD155 (4)):
/// the bytes and the two handle entries go in `data` and `entries` (room made by the caller: at least 40 bytes and two entries, taken), the
/// exception object is made in a promised room, and the queue has room kept (`channel_reserve_queue`). The message carries a reference of its
/// own to the thread's object (THREAD rights) and the exception object's (EXCEPTION rights). The new object. Nothing changes on `Err`: SHOULD_WAIT
/// when the queue is full (its count, its bytes, room not kept, or the system's queued bytes), QUOTA when the receiving end's job is at its
/// IPC-byte limit, PEER_CLOSED, BAD_HANDLE, NO_MEMORY when the caller's room is short.
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: the sizes are fixed and small (40 bytes, two entries)
pub fn exception_send(
    reg: &mut Kobjs,
    table: &dyn Lookup,
    ch: Handle,
    m: &ExceptionMessage<'_>,
    (data, entries): (&mut Vec<u8>, &mut Vec<Entry>),
    jobs: &mut dyn JobsAt,
) -> Result<ObjId, Status> {
    let (me, peer) = exception_peer(reg, table, ch)?;
    let tobj = table.get(m.thread)?.obj;
    if !reg.is_alive(tobj) || m.ticket.get().is_none() {
        return Err(Status::BadHandle);
    }
    if data.capacity() < m.words.len() || entries.capacity() < 2 {
        return Err(Status::NoMemory);
    }
    let cost = message_cost(m.words.len(), 2);
    exception_hold_queue(reg, jobs, (me, peer, tobj, cost), m, (data, entries))
}

/// `exception_send`'s hold and put (a frame of its own: KT13).
#[inline(never)]
fn exception_hold_queue(
    reg: &mut Kobjs,
    jobs: &mut dyn JobsAt,
    (me, peer, tobj, cost): (ObjId, ObjId, ObjId, usize),
    m: &ExceptionMessage<'_>,
    (data, entries): (&mut Vec<u8>, &mut Vec<Entry>),
) -> Result<ObjId, Status> {
    let route = PairTo::new(me, peer);
    exception_hold(reg, jobs, &route, cost)?;
    Ok(exception_queue(
        reg,
        (&route, tobj, cost),
        m,
        (data, entries),
    ))
}

/// `exception_send`'s place on the peer's queue, held for it in **one take** of the pair's locks (the room is looked at where it is taken: OSP4 review
/// finding 5): a free place in the room kept (SHOULD_WAIT), and the receiving end's job charged `cost` (QUOTA). The message is made after (its exception object needs the registry) and put in
/// the held place (`exception_queue`); the held place's cost is the end's (`Channel::held_cost`) until then.
#[inline(never)]
fn exception_hold(
    reg: &mut Kobjs,
    jobs: &mut dyn JobsAt,
    route: &PairTo,
    cost: usize,
) -> Result<(), Status> {
    reg.with_pair_settled(route.to(), Some(route.from()), |cx, ps, _| {
        let job = ps.job();
        let Some(KObj::Channel(p)) = ps.obj.as_mut() else {
            return refused(Err(Status::PeerClosed));
        };
        // (the kernel's own message: it takes the room kept for it (`channel_reserve_queue`), whatever capacity the reader has set, and never grows the maps)
        if !p.maps_fit(lent_places(cx.shared, route.to())) {
            return refused(Err(Status::ShouldWait));
        }
        if let Some(j) = job {
            if let Err(e) = jobs.at(|jl| jl.charge(j, Resource::IpcBytes, cost as u64)) {
                return refused(Err(e.status()));
            }
        }
        p.held = p.held.saturating_add(1);
        p.held_cost = p.held_cost.saturating_add(cost);
        // (the place held counts against the writer's WRITABLE: the pair is settled)
        Settled {
            out: Ok(()),
            changed: true,
            asserted: 0,
            arrived: None,
        }
    })
    .unwrap_or(Err(Status::PeerClosed))
}

/// `exception_send` once its place is held and its charge made: nothing can fail from here (the references, the object, the message, all in room made
/// before). The message goes into the held place in one take of the pair's locks, settled there; a peer that died since dropped the place, and the
/// message's references are released (its charge and its bytes went back with the end's destruction, which counted the held place). A frame of its own (KT13).
#[inline(never)]
fn exception_queue(
    reg: &mut Kobjs,
    (route, tobj, cost): (&PairTo, ObjId, usize),
    m: &ExceptionMessage<'_>,
    (data, entries): (&mut Vec<u8>, &mut Vec<Entry>),
) -> ObjId {
    reg.retain(tobj);
    reg.shade(tobj);
    let eobj = exception_object(
        reg,
        &m.exception,
        m.job,
        m.ticket.take().unwrap_or_else(missing_ticket),
    );
    data.clear();
    data.extend_from_slice(m.words);
    entries.clear();
    entries.push(Entry {
        obj: tobj,
        rights: Rights::THREAD,
    });
    entries.push(Entry {
        obj: eobj,
        rights: Rights::EXCEPTION,
    });
    let mut msg = Some(Message {
        data: core::mem::take(data),
        handles: core::mem::take(entries),
        caller: None,
        serial: 0,
        out: 0,
        taken: 0,
        held: false,
        free: false,
    });
    let put = reg.with_pair_settled(route.to(), Some(route.from()), |cx, ps, _| {
        let (Some(KObj::Channel(p)), Some(mut mm)) = (ps.obj.as_mut(), msg.take()) else {
            return refused(false);
        };
        p.held = p.held.saturating_sub(1);
        // (the held cost becomes the queued message's: the job's charge stays as it is)
        p.held_cost = p.held_cost.saturating_sub(cost);
        let serial = p.next_serial;
        p.next_serial = serial.wrapping_add(1);
        mm.serial = serial;
        // (OSP6, IF1: the thread's and the exception's references are in flight from this step)
        for e in &mm.handles {
            cx.shared.infl_in(e.obj);
        }
        cx.shared.set_carries(route.to());
        p.put(mm); // (room kept: `channel_reserve_queue`, and the place held)
        Settled {
            out: true,
            changed: true,
            asserted: signals::READABLE,
            arrived: None,
        }
    });
    if put != Some(true) {
        // (the peer went between the hold and the put: its destruction gave back the held place's bytes and charge with its `meter` and `charged_bytes`,
        // so the dropped message only releases its references)
        reg.release(tobj);
        reg.release(eobj);
    }
    eobj
}

/// A promised room's ticket that is not there (a kernel bug: `exception_send` looked for it first).
#[cold]
#[allow(clippy::panic)] // INVARIANT: not reached: `exception_send` refuses a message with no ticket before anything is held
fn missing_ticket() -> SlotTicket {
    panic!("an exception object made with no promised slot")
}

/// The exception object, made in the room promised for it (a frame of its own: the object's value is built there, KT13).
#[inline(never)]
fn exception_object(
    reg: &mut Kobjs,
    e: &ExceptionObj,
    job: Option<JobId>,
    ticket: SlotTicket,
) -> ObjId {
    reg.create_promised(ticket, KObj::Exception(e.clone()), job)
}

/// The channel end `ch` names (WRITE) and its peer, in one take: BAD_HANDLE, WRONG_TYPE, ACCESS_DENIED, PEER_CLOSED. The peer's room is looked at where the
/// place is held (`exception_hold`).
#[inline(never)]
fn exception_peer(
    reg: &Registry<KObj>,
    table: &dyn Lookup,
    ch: Handle,
) -> Result<(ObjId, ObjId), Status> {
    let (r, peer) = resolve_with(
        reg,
        table,
        ch,
        Some(abi::info::kind::CHANNEL),
        Rights::WRITE,
        |o| match o {
            KObj::Channel(c) => c.peer,
            _ => None,
        },
    )?;
    Ok((r.id, peer.ok_or(Status::PeerClosed)?))
}

/// Where a read takes its message from (CALL2): the end's queue, by serial, or the reply staged in the end's record of call `id`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Src {
    Queue(u64),
    Reply(u64),
}

/// What `channel_read` returns.
#[derive(Debug, PartialEq, Eq)]
pub struct Received {
    pub data: Vec<u8>,
    pub handles: Vec<Handle>,
    /// The message was a `channel_call` request (L22, CALL2): the calling thread, its call number and the call's reply id. The reader's caller lends that thread's
    /// priority to the reader (DC1: the kernel checks the call is still live in the section that donates) and returns the reply id to the reader (`a3`).
    pub lent: Option<CallTag>,
}

/// Why a hot call (`ipc::hot`, OSP4 part 3) needs the full path: each is found before the call changed anything (but `ReleaseLeft`, a clean-up the
/// call hands over after it finished), and each is rare: the full path (on the full path, which may allocate under a lock and destroy) makes the room or
/// does the work, and the next hot call goes through.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Full {
    /// The registry does not observe (a registration needs it; the kernel's observes from `prealloc`).
    NotObserving,
    /// A channel end's queue is full to its capacity: growing it is an allocation under the end's lock.
    QueueRoom,
    /// A write routed by the peer hint ([`Shared::peer_hint`], IPF1) found under the lock that the hint does not hold: the full path reads the end
    /// under its lock and answers.
    Route,
    /// A channel end's call map has no room made for a `channel_call`'s entry.
    CallRoom,
    /// A socket end's queue map has no room made for the pages of a write (IPK2): making it is an allocation under the end's lock.
    SocketRoom,
    /// A small socket write needs a page of its own and the end's reserve is not free (IPK2): the caller makes one before any lock and writes again.
    SocketPage,
    /// A write of many bytes staged for a tail page with so many free bytes found another (T409): nothing changed, the caller stages it again with no head. Never leaves
    /// `socket_write_flow`.
    SocketTail,
    /// A port has no free slot and its slab is full to its capacity (`port_queue`).
    PortRoom,
    /// A port has bindings of destroyed objects to prune (freeing slots and index entries, and crediting their charge).
    Prune,
    /// A charged creation on a registry with no ledger bound yet (LGS3: a host world before its first charged creation; the kernel binds its ledger
    /// when it makes its state): the full path binds it (`Registry::bind_ledger`).
    Unbound,
    /// A creation the full path answers (OSP5): a full handle table, the cap or the lists' room (KT9, `Shared::list_room`) reached, the koids' end
    /// near, the job's quota or policy refusing, a port the answers have no room to name. The full path settles and decides, in its order, and a
    /// refusal for room waits for a pass (`room_restart`).
    Refused,
    /// A creation that would fire a collector trigger (the threshold, the overdue mark: `Shared::trigger_due`), or (OSP6) a write whose handles would
    /// carry the objects in flight past it (`Shared::inflight_due`): the full path asks for the pass.
    Collect,
}

/// What a hot call answers when it does not finish: the call's own error (as its `&mut Kobjs` entry point gives it), a read's buffers too small, or
/// [`Full`]: run the call on the full path (nothing changed).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HotError {
    Status(Status),
    TooSmall { bytes: usize, handles: usize },
    Full(Full),
}

impl From<Status> for HotError {
    fn from(s: Status) -> Self {
        HotError::Status(s)
    }
}

impl HotError {
    /// The error of a call made over the registry's own view (its `&mut Kobjs` entry point): it may allocate under a lock and has applied the credits,
    /// so it never needs the full path; `TooSmall` is a read's, said by its own entry point.
    pub(crate) fn own(self) -> Status {
        match self {
            HotError::Status(s) => s,
            HotError::TooSmall { .. } => Status::BufferTooSmall,
            HotError::Full(f) => {
                debug_assert!(false, "the registry's own path needed the full path: {f:?}");
                Status::NoMemory
            }
        }
    }
}

/// Why a read could not deliver, with the sizes needed when the buffers were too small.
#[derive(Debug, PartialEq, Eq)]
pub enum ReadError {
    Status(Status),
    TooSmall { bytes: usize, handles: usize },
}

impl From<Status> for ReadError {
    fn from(s: Status) -> Self {
        ReadError::Status(s)
    }
}

/// Resolve `h` to a channel object, checking the type and a right.
pub fn channel_of(
    reg: &Registry<KObj>,
    table: &dyn Lookup,
    h: Handle,
    need: Rights,
) -> Result<ObjId, Status> {
    resolve(reg, table, h, Some(abi::info::kind::CHANNEL), need).map(|r| r.id)
}

/// A new end's queue, empty (a hot write never makes room under an end's lock: the first message finds none and goes to the full path, which makes it,
/// [`Channel::make_floor`]). NO_MEMORY changes nothing.
pub struct Inbox {
    queue: crate::fbox::FBox<Queue>,
}

/// A new end's queue and index: empty maps in their boxes, holding no block (KLIM15: the first message makes the room, `Channel::make_floor`). NO_MEMORY.
pub fn first_queue() -> Result<Inbox, Status> {
    let queue = crate::fbox::FBox::try_new(Queue::default()).map_err(|_| Status::NoMemory)?;
    Ok(Inbox { queue })
}

/// One end of a new channel, with no peer yet, charged to `job` (the room was made: a frame of its own, KT13).
fn new_channel_end(reg: &mut Kobjs, q: &mut Quota, inbox: Inbox) -> ObjId {
    q.make(reg, channel_body(inbox))
}

/// A new channel end's body, with no peer yet, over `inbox` (made before any lock).
pub fn channel_body(inbox: Inbox) -> KObj {
    KObj::Channel(Channel {
        peer: None,
        queue: inbox.queue,
        floored: false,
        queued_cost: 0,
        free_cost: 0,
        queued_handles: 0,
        drain_from: 0,
        capacity: CHANNEL_CAPACITY_DEFAULT,
        held_msgs: 0,
        peer_closed: false,
        user: 0,
        kernel_peer: false,
        lent_hold: false,
        close_tag: None,
        next_serial: 0,
        reserved: 0,
        held: 0,
        held_cost: 0,
        name: crate::name::DisplayName::EMPTY,
        calls: crate::observe::CallMap::new(),
        next_call: 1,
    })
}

/// A connected pair of channel endpoints, both with the default channel rights.
#[allow(clippy::arithmetic_side_effects, clippy::expect_used)] // INVARIANT: live is below MAX_OBJECTS, so + 2 cannot overflow
pub fn channel_create_in(
    reg: &mut Kobjs,
    table: &mut HandleTable,
    q: &mut Quota,
) -> Result<(Handle, Handle), Status> {
    // (each end's two maps start empty and hold no block until its first message, KLIM15. Made first: a refusal changes nothing)
    let (qa, qb) = (first_queue()?, first_queue()?);
    create_room(reg, table, 2)?;
    q.objects_with(reg, 2, CHANNEL_RECORD_BYTES, abi::deny::CHANNEL)?;
    let a = new_channel_end(reg, q, qa);
    let b = new_channel_end(reg, q, qb);
    // (the two ends joined and their words settled in one take)
    reg.with_pair_settled(a, Some(b), |cx, x, y| {
        cx.shared.set_peer_hints(a, b);
        if let (Some(KObj::Channel(x)), Some(KObj::Channel(y))) =
            (x.obj.as_mut(), y.and_then(|y| y.obj.as_mut()))
        {
            x.peer = Some(b);
            y.peer = Some(a);
        }
        Settled {
            out: (),
            changed: true,
            asserted: 0,
            arrived: None,
        }
    });
    let ha = table
        .insert(reg, a, Rights::CHANNEL)
        .expect("room was checked");
    let hb = table
        .insert(reg, b, Rights::CHANNEL)
        .expect("room was checked");
    Ok((ha, hb))
}

/// Queue a message on the peer of `ch`, moving `handles` out of the caller's table
/// into it. Changes nothing unless it succeeds. The checks run in the order SYSCALLS.md
/// lists them: sizes first (they bound the work of everything after), then handles,
/// then the channel itself.
pub fn channel_write_in(
    reg: &mut Kobjs,
    table: &mut HandleTable,
    ch: Handle,
    data: &[u8],
    handles: &[Handle],
    jobs: &mut dyn JobsAt,
) -> Result<(), Status> {
    channel_write_from(reg, table, ch, data, handles, jobs, None).map(|_| ())
}

/// `channel_write_in` for the request of a `channel_call` (`caller`: L22, CALL2): the message carries the caller's tag, with the reply id the kernel issues
/// for the call; the call's record is made on the sender's end in the take that queues the request, and its wait registered there (`CallStart::rec`). The thread
/// that reads the request is lent the caller's priority until the call ends. The call's reply id (0 for a plain write).
#[allow(
    clippy::too_many_arguments,
    clippy::arithmetic_side_effects,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::unreachable
)] // INVARIANT: i < handles.len() (the duplicate check loop); the queue and byte counts are bounded by the per-channel limits checked first
pub fn channel_write_from(
    reg: &mut Kobjs,
    table: &mut HandleTable,
    ch: Handle,
    data: &[u8],
    handles: &[Handle],
    jobs: &mut dyn JobsAt,
    caller: Option<CallStart>,
) -> Result<u64, Status> {
    let route = channel_write_checks(&**reg.cells(), table, ch, data, handles)?;
    channel_enqueue(reg, table, &route, data, handles, jobs, caller)
}

/// `channel_write_from`'s checks, before anything changes: the sizes, the handles, the channel and its right, the transfers, and that the peer is
/// there. The two ends in `ObjId` order and the one the message goes to (the peer's) (a frame of its own: KT13). The peer's room is looked at where the
/// message goes in (`enqueue_message`), not here.
#[allow(
    clippy::arithmetic_side_effects,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::unreachable
)] // INVARIANT: as `channel_write_from`
pub(crate) fn channel_write_checks(
    cells: &dyn SlotCells<KObj>,
    table: &dyn Lookup,
    ch: Handle,
    data: &[u8],
    handles: &[Handle],
) -> Result<PairTo, Status> {
    if data.len() > MAX_MSG_BYTES || handles.len() > MAX_MSG_HANDLES {
        return Err(Status::TooBig);
    }
    // BAD_HANDLE: the channel, then each listed handle.
    let ch_entry = table.get(ch)?;
    handles_resolve(table, handles)?;
    // WRONG_TYPE (and the peer, in the same take).
    let peer = match crate::object::with_obj_in(cells, ch_entry.obj, |o| match o {
        KObj::Channel(c) => Some(c.peer),
        _ => None,
    }) {
        Some(Some(peer)) => peer,
        Some(None) => return Err(Status::WrongType),
        None => return Err(Status::BadHandle),
    };
    // ACCESS_DENIED: WRITE on the channel, TRANSFER on each listed handle.
    if !ch_entry.rights.contains(Rights::WRITE) {
        return Err(Status::AccessDenied);
    }
    handles_transferable(table, handles)?;
    let peer = write_peer(table, ch_entry.obj, peer, handles)?;
    Ok(PairTo::new(ch_entry.obj, peer))
}

/// Every handle of a message names something (`channel_write_checks`; each step a frame of its own: KT13).
fn handles_resolve(table: &dyn Lookup, handles: &[Handle]) -> Result<(), Status> {
    for &h in handles {
        table.get(h)?;
    }
    Ok(())
}

/// Every handle of a message may be transferred, and none appears twice.
#[allow(clippy::indexing_slicing)] // INVARIANT: i < handles.len()
fn handles_transferable(table: &dyn Lookup, handles: &[Handle]) -> Result<(), Status> {
    for &h in handles {
        table.check_transferable(h)?;
    }
    // (a handle sent twice would be moved twice)
    for (i, h) in handles.iter().enumerate() {
        if handles[..i].contains(h) {
            return Err(Status::InvalidArgs);
        }
    }
    Ok(())
}

/// The peer of channel `me` (`peer`, read with its kind) that a message with `handles` can go to: not itself or its peer among the handles, and the peer
/// still named.
#[allow(clippy::expect_used)] // INVARIANT: the handles were validated
fn write_peer(
    table: &dyn Lookup,
    me: ObjId,
    peer: Option<ObjId>,
    handles: &[Handle],
) -> Result<ObjId, Status> {
    // NOT_SUPPORTED: an endpoint of this very channel in the list. Sending either end
    // through the channel would put it in its own queue, a self-cycle.
    for &h in handles {
        let o = table.get(h).expect("validated").obj;
        if o == me || Some(o) == peer {
            return Err(Status::NotSupported);
        }
    }
    peer.ok_or(Status::PeerClosed)
}

/// `channel_write_from` once every check has passed: the message is made (its bytes and its handles' entries, in room made first), the handles are
/// taken out of the sender's table (`detach_for_transfer`: from here no other thread of the sender can use them, and the message alone holds their
/// references), the message is queued on `peer` in one take of the pair's locks that looks at the room, charges and settles (`enqueue_message`), and
/// then the handles' slots are freed (`finish_transfer`). A refused enqueue puts every handle back as it was (`restore_transfer`): the transfer is
/// exclusive at every step (OSP4 re-review finding 1: a reader that takes the message at once never shares a handle with the sender). The sender's
/// table is held (`HT`) throughout. A frame of its own (KT13).
#[allow(clippy::arithmetic_side_effects, clippy::expect_used)] // INVARIANT: as `channel_write_from`
fn channel_enqueue(
    reg: &mut Kobjs,
    table: &mut HandleTable,
    route: &PairTo,
    data: &[u8],
    handles: &[Handle],
    jobs: &mut dyn JobsAt,
    caller: Option<CallStart>,
) -> Result<u64, Status> {
    let (bytes, entries, gone) = stage_message(data, handles.len())?;
    let mut v = reg.view();
    call_forget(&mut v, caller);
    enqueue_staged(
        &mut v,
        table,
        route,
        (bytes, entries, gone),
        handles,
        jobs,
        caller,
    )
    .map_err(HotError::own)
}

/// A call's thread record is on no list when its registration is made (as the hot path's `call_enqueue` has it).
#[inline(never)]
fn call_forget(v: &mut View<'_, KObj>, caller: Option<CallStart>) {
    if let Some(rec) = caller.and_then(|c| c.rec) {
        v.forget(rec);
    }
}

/// `channel_enqueue` over a view (the one implementation of the registry's write and the hot write, OSP4 part 3), the bytes staged and the room for
/// the entries made (`stage_message`, before any lock): the handles detached from the sender's table (`HT`, held by the caller), the message queued in
/// one take of the pair's locks (or the handles restored), then the handles' slots freed. The `Full` refusals come before anything changed.
#[inline(never)]
pub(crate) fn enqueue_staged(
    v: &mut View<'_, KObj>,
    table: &mut HandleTable,
    route: &PairTo,
    (bytes, mut entries, mut gone): StagedMsg,
    handles: &[Handle],
    jobs: &mut dyn JobsAt,
    caller: Option<CallStart>,
) -> Result<u64, HotError> {
    // (OSP6: handles that would carry the objects in flight past the collector's trigger go to the full path, which asks for the pass after the call;
    // the registry's own view asks there itself. Before anything changed)
    if !handles.is_empty() && !v.may_grow() && v.shared().inflight_due(handles.len()) {
        return Err(HotError::Full(Full::Collect));
    }
    detach_all(v, table, handles, &mut entries, &mut gone);
    // (a call's request: the take that queues it makes the call's record on the sender's end, registers the wait and says the reply id: `Answer::call`)
    // (the thread's record is on no list when it makes the call's registration, as the hot path's `call_enqueue` has it)
    v.answer().call = caller;
    v.answer().call_id = 0;
    let queued = queue_or_restore(v, (table, handles), jobs, route, (bytes, entries));
    v.answer().call = None;
    queued?;
    let id = core::mem::take(&mut v.answer().call_id);
    // Commit: the waiters and bindings made through these handles end (`handle_gone`). The objects were shaded as they left (SW1's deletion barrier). A call's
    // request keeps its handles' slots **held** (CALL3): the call may be withdrawn, which puts the handles back in them; they are freed by `table.release_held` when
    // it no longer can be (it ended, or it was parked). Any other message frees them now.
    commit_all(v, table, handles, &gone, caller.is_some());
    Ok(id)
}

/// What a reply's take under the pair's locks found (CALL2).
enum ReplyTaken {
    /// The call is not live (its record is gone, or no read of its request marked it, or it has its reply): nothing was staged.
    Gone,
    /// The reply is staged in the call's record; the call's thread and its call number, for the donation edge to end.
    Staged(u64, u64),
}

/// `channel_reply(ch, id, data, handles)` over a view (CALL2, OD421): the reply to the call `id` of the peer end staged **in the call's record** (never in the
/// peer's queue), in one take of the pair's locks, the caller woken in the same take. The checks and the staging as for a write (`stage_message`, the handles
/// detached from the sender's table, held by the caller); QUOTA and NO_MEMORY answer at once with nothing changed (the handles back in the table). A call that
/// is not live (it ended, or it was never read) answers CALLER_GONE and **closes** the handles (the server's grant, which the caller never gets, comes back to
/// it as PEER_CLOSED on the other end). `revoke(tid, call_no)` is made after the take, with no object lock held, for the lend the reply ends (DC1).
#[inline(never)]
pub(crate) fn reply_staged(
    v: &mut View<'_, KObj>,
    (table, handles): (&mut HandleTable, &[Handle]),
    route: &PairTo,
    id: u64,
    staged: Result<StagedMsg, Status>,
    (jobs, revoke): (&mut dyn JobsAt, &mut dyn FnMut(u64, u64)),
) -> Result<(), HotError> {
    match staged {
        Ok(s) => reply_detached(v, (table, handles), route, id, s, (jobs, revoke)),
        Err(e) => Err(e.into()),
    }
}

/// `reply_staged` with the room made: the handles detached, the reply taken by its call and the end of it. A frame of its own (KT13).
#[inline(never)]
fn reply_detached(
    v: &mut View<'_, KObj>,
    (table, handles): (&mut HandleTable, &[Handle]),
    route: &PairTo,
    id: u64,
    (bytes, mut entries, mut gone): StagedMsg,
    (jobs, revoke): (&mut dyn JobsAt, &mut dyn FnMut(u64, u64)),
) -> Result<(), HotError> {
    if !handles.is_empty() && !v.may_grow() && v.shared().inflight_due(handles.len()) {
        return Err(HotError::Full(Full::Collect));
    }
    detach_all(v, table, handles, &mut entries, &mut gone);
    let mut msg = reply_message_of(bytes, entries);
    let taken = reply_message(v, jobs, route, id, &mut msg);
    reply_end(v, (table, handles, &gone), &mut msg, taken, revoke)
}

/// A reply's end, after its take: staged (the slots freed, the call's lend ended), or the call not live (the slots freed and the references left to the full path to
/// release, as a message's are when its end is destroyed: CALLER_GONE), or refused (the entries back where they came from). A frame of its own (KT13).
#[inline(never)]
fn reply_end(
    v: &mut View<'_, KObj>,
    (table, handles, gone): (&mut HandleTable, &[Handle], &[ObjId]),
    msg: &mut Option<Message>,
    taken: Result<ReplyTaken, HotError>,
    revoke: &mut dyn FnMut(u64, u64),
) -> Result<(), HotError> {
    match taken {
        Ok(ReplyTaken::Staged(tid, call_no)) => {
            finish_all(v, table, handles, gone);
            revoke(tid, call_no);
            Ok(())
        }
        Ok(ReplyTaken::Gone) => {
            finish_all(v, table, handles, gone);
            release_reply(v, msg);
            Err(Status::CallerGone.into())
        }
        Err(e) => {
            restore_all(table, handles, msg);
            Err(e)
        }
    }
}

/// The reply as a message (no caller, no serial). A frame of its own (KT13).
#[inline(never)]
fn reply_message_of(bytes: Vec<u8>, entries: Vec<Entry>) -> Option<Message> {
    Some(Message {
        data: bytes,
        handles: entries,
        caller: None,
        serial: 0,
        out: 0,
        taken: 0,
        held: false,
        free: false,
    })
}

/// A reply to no live call: its references left to the full path to release (`Answer::release`). A frame of its own (KT13).
#[inline(never)]
fn release_reply(v: &mut View<'_, KObj>, msg: &mut Option<Message>) {
    for e in msg.take().map(|m| m.handles).unwrap_or_default() {
        v.answer().push_release(e.obj);
    }
}

/// `reply_staged`'s take of the pair's locks (the caller's end, then the server's): a frame of its own (KT13).
#[inline(never)]
fn reply_message(
    reg: &mut View<'_, KObj>,
    jobs: &mut dyn JobsAt,
    route: &PairTo,
    id: u64,
    msg: &mut Option<Message>,
) -> Result<ReplyTaken, HotError> {
    let cost = msg.as_ref().map_or(0, Message::cost);
    let hint = route.from_hint().then_some(route.to());
    let to = route.to();
    let r = reg.with_pair_settled(to, Some(route.from()), |cx, ps, me| {
        reply_take(cx, (ps, me), msg, (jobs, id, cost), (to, hint.is_some()))
    });
    match r {
        Some(r) => r,
        None if hint.is_some() => Err(HotError::Full(Full::Route)),
        None => Err(Status::PeerClosed.into()),
    }
}

/// `reply_message`'s take: the record looked up in the caller's end by id (O(log n)), in `Read` state, and the reply staged in it. A frame of its own (KT13).
#[inline(never)]
fn reply_take(
    cx: &crate::observe::SettleCx<'_, KObj>,
    (ps, me): (
        &mut crate::object::Slot<KObj>,
        Option<&mut crate::object::Slot<KObj>>,
    ),
    msg: &mut Option<Message>,
    (jobs, id, cost): (&mut dyn JobsAt, u64, usize),
    (to, hinted): (ObjId, bool),
) -> Settled<Result<ReplyTaken, HotError>> {
    let r = reply_checked(cx, (ps, me), msg, (jobs, id, cost), (to, hinted));
    let staged = matches!(r, Ok(ReplyTaken::Staged(..)));
    Settled {
        out: r,
        changed: staged,
        asserted: 0,
        arrived: staged.then_some(Arrival::Reply(id)),
    }
}

/// Whether the call `id` is live to be answered, in the caller's end `ps`: the route's hint holds, the end is live and its peer's is there, and the record is in `Read`
/// state. A frame of its own (KT13).
#[inline(never)]
fn reply_live(
    me: Option<&mut crate::object::Slot<KObj>>,
    ps: &crate::object::Slot<KObj>,
    (to, hinted): (ObjId, bool),
    id: u64,
) -> Result<bool, HotError> {
    if hinted {
        let names = me.as_deref().and_then(|s| s.obj.as_ref());
        if !matches!(names, Some(KObj::Channel(c)) if c.peer == Some(to)) {
            return Err(HotError::Full(Full::Route));
        }
    }
    let Some(KObj::Channel(p)) = ps.obj.as_ref() else {
        return Err(Status::PeerClosed.into());
    };
    if p.peer_closed {
        // (the server's own end is gone: nothing to reply through, as for a write)
        return Err(Status::PeerClosed.into());
    }
    Ok(p.calls.get(&id).is_some_and(CallRec::is_read))
}

/// `reply_take`'s checks and staging: nothing changes unless the answer is `Staged`. A frame of its own (KT13).
#[inline(never)]
fn reply_checked(
    cx: &crate::observe::SettleCx<'_, KObj>,
    (ps, me): (
        &mut crate::object::Slot<KObj>,
        Option<&mut crate::object::Slot<KObj>>,
    ),
    msg: &mut Option<Message>,
    (jobs, id, cost): (&mut dyn JobsAt, u64, usize),
    (to, hinted): (ObjId, bool),
) -> Result<ReplyTaken, HotError> {
    if !reply_live(me, ps, (to, hinted), id)? {
        return Ok(ReplyTaken::Gone);
    }
    let job = ps.job();
    let Some(KObj::Channel(p)) = ps.obj.as_mut() else {
        return Err(Status::PeerClosed.into());
    };
    let carries = !msg.as_ref().ok_or(Status::BadState)?.handles.is_empty();
    // (charged as a queued message is, to the caller's end's job; no queue room: the call's record is the place, made with the call)
    let shared = cx.shared;
    if let Some(j) = job {
        if let Err(e) = jobs.at(|jl| jl.charge(j, Resource::IpcBytes, cost as u64)) {
            return Err(quota_or_full(cx, e.status()));
        }
    }
    let Some((tid, call_no)) = reply_stage(shared, p, id, msg, to, carries) else {
        unadmit_message((job, jobs), cost);
        return Err(Status::BadState.into());
    };
    Ok(ReplyTaken::Staged(tid, call_no))
}

/// The reply moved out of `msg` into the record `id` of the end `p` (the handles' references counted in flight), the call's thread and number. The message is moved
/// once, here, in a frame of its own (KT13); `None` (nothing moved) when the record or the message is not there.
#[inline(never)]
fn reply_stage(
    shared: &crate::object::Shared<KObj>,
    p: &mut Channel,
    id: u64,
    msg: &mut Option<Message>,
    to: ObjId,
    carries: bool,
) -> Option<(u64, u64)> {
    let rec = p.calls.get_mut(&id)?;
    // (swapped in, not moved: the message is not copied through this frame)
    core::mem::swap(&mut rec.reply, msg.as_mut()?);
    *msg = None;
    if carries {
        shared.set_carries(to);
    }
    for e in &rec.reply.handles {
        shared.infl_in(e.obj);
        shared.shade(e.obj);
    }
    rec.state = CallState::Replied;
    let who = (rec.tid, rec.call_no);
    p.calls.replied_add();
    Some(who)
}

/// The checks of `channel_reply` (the sizes, the handles, WRITE and the transfers, the peer there), as a write's: the two ends and the one the reply goes to.
#[allow(clippy::too_many_arguments)] // (a reply's arguments, and the registry's)
pub fn channel_reply_in(
    reg: &mut Kobjs,
    table: &mut HandleTable,
    ch: Handle,
    id: u64,
    data: &[u8],
    handles: &[Handle],
    jobs: &mut dyn JobsAt,
    revoke: &mut dyn FnMut(u64, u64),
) -> Result<(), Status> {
    let route = channel_write_checks(&**reg.cells(), table, ch, data, handles)?;
    let staged = stage_message(data, handles.len());
    let mut v = reg.view();
    let r = reply_staged(&mut v, (table, handles), &route, id, staged, (jobs, revoke))
        .map_err(HotError::own);
    // (a reply to a call that is gone leaves its handles' references for release)
    reg.release_noted();
    r
}

/// A `channel_call` is over, by any end (the reply taken, a deadline, an interrupt, a kill, the peer going, a reply too large for the caller's buffer): its record
/// is removed from the caller's end `end` in one take of the end's lock, with the waiter's registration (CALL2), and a reply staged in it that no read took is
/// freed: the end's job's charge given back, its handles released (left to the full path, `Answer::release`). A request still in the server's
/// queue stays there; the reply to it will say CALLER_GONE. Ending a call that has no record (it ended already, or its end went) does nothing.
pub fn call_end(v: &mut View<'_, KObj>, end: ObjId, id: u64, jobs: &mut dyn JobsAt) {
    for e in call_end_take(v, end, id, jobs, false) {
        v.answer().push_release(e.obj);
    }
}

/// [`call_end`] for a caller on the registry's own view (WN6): a freed reply's references go straight on the call's dying list, so no note is made and
/// the end needs no room, whatever the section has (a call ended after its refit was refused, the fifth kept call ending the oldest).
pub fn call_end_owed(reg: &mut Kobjs, end: ObjId, id: u64, jobs: &mut dyn JobsAt) {
    let owed = call_end_take(&mut reg.view(), end, id, jobs, false);
    release_each(reg, owed);
}

/// The references of `owed` (a freed reply's handles) given up: each destruction begins if the reference was the last, and what it frees waits on
/// the call's dying list for its payer, so no note room is needed and nothing is paid here (a frame of its own: KT13).
fn release_each(reg: &mut Kobjs, owed: Vec<Entry>) {
    for e in owed {
        reg.release_later(e.obj);
    }
}

/// [`call_end`]'s take: the record removed and the reply's charge given back; what it returns are the reply's entries, whose references are now owed.
/// `parked_only`: the call is ended only if it is parked when the record is taken out: the abandon of a handle close, whose list of ids was made in an
/// earlier take, finds a call a resume has taken back since still alive. A frame of its own (KT13).
#[inline(never)]
fn call_end_take(
    v: &mut View<'_, KObj>,
    end: ObjId,
    id: u64,
    jobs: &mut dyn JobsAt,
    parked_only: bool,
) -> Vec<Entry> {
    let mut ended = crate::observe::CallEnded::new();
    ended.parked_only = parked_only;
    let found = v.call_remove(end, id, &mut ended, &mut |j, cost| {
        // (the negative control `fault-call-end-leaks-reply`: the staged reply's charge is not given back)
        if !cfg!(feature = "fault-call-end-leaks-reply") {
            jobs.at(|jl| jl.credit(j, Resource::IpcBytes, cost as u64));
        }
    });
    if !found || ended.cost == 0 {
        return Vec::new();
    }
    let shared = v.shared();
    for e in &ended.reply.handles {
        shared.infl_out(e.obj);
        shared.shade(e.obj);
    }
    // (the bytes are freed here, after the end's lock: `call_remove` moved the reply out whole)
    core::mem::take(&mut ended.reply.handles)
}

/// What an interrupt of a `channel_call` found its call at (CALL3, OD421).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Interrupt {
    /// The server had not read the request: it left the server's queue and its handles are back in the slots held for them. The call's record is gone, and
    /// **nothing happened** (NOT_DELIVERED).
    Withdrawn,
    /// The server began to read the request (or it has read it): the call is parked, kept with its reply when one comes (INTERRUPTED, with the call's id).
    Parked,
    /// A reply is staged, or the peer is gone: the wait takes it as it always does, and the interrupt is not this call's to report.
    Take,
    /// The call has no record on the end (it ended already).
    Ended,
    /// (`Unread::End` only) The server has read the request, or its handles have no slot to go back to: nothing was withdrawn and the call is **not parked**; the
    /// caller's `call_end` follows (IPK5). The request, if it is still queued, stays there, and its reply will say CALLER_GONE.
    Delivered,
}

/// What an interrupted or timed out call does with a request the server has read (IPK5).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unread {
    /// An interrupt: a request that was read is **parked**, kept for `channel_call_resume`.
    Park,
    /// A deadline or a kill: the call is over. A request the server has not read is withdrawn as for an interrupt; one it has read answers
    /// [`Interrupt::Delivered`], and the caller's `call_end` follows.
    End,
}

/// Call `id` of the caller's end `end` was interrupted (CALL3), or timed out or is being killed (`unread`: [`Unread::End`], IPK5): **withdrawn** if the server has not begun to read its request, **parked** if it has.
///
/// The order, which is the one rule that keeps the two outcomes exclusive: under the pair's locks (the server's end and the caller's, ascending), the record says `Queued`
/// and the request is **in the server's queue and neither held nor out** (a read in progress has begun: a message held in place has `held` or `out`, and one a
/// one-section read took whole is not in the queue at all, and its read marked the record `Read` in the same take). Then `take(serial)` removes it (O(log n):
/// the queue's counts and the room follow), the receiving job's charge is given back, and the record goes. Anything else is a read that has begun, and
/// the record is parked: a one-section read that then fails puts the request back (`unmark_read` sets `Queued` again, but the parked flag stays), and the server reads
/// it again and replies to the parked call. So whichever of the two takes the lock first decides, and a call is withdrawn or read, never both.
///
/// A withdrawn request's entries go back into `table` (the caller's, its lock held by the caller), each into the slot held for it (`held`, in the order of the
/// request's handles: [`HandleTable::restore_held`]); with **no table** (`None`: a killed caller that has no memory for the call's section, whose table goes with its
/// process) the entries are released instead, and the held slots are left to the table's teardown; an entry that cannot go back (a slot freed meanwhile: not reached) is released with the full path's references.
/// No scan: the record is looked up by id, the request by its serial.
///
/// **`Unread::End`** (a deadline or a kill; the call is over, not parked): the same decision, with two differences. A request that was read answers
/// [`Interrupt::Delivered`] and the record is left for the caller's `call_end`. A request is withdrawn only if the call holds a slot for **each** of its handles
/// (`held`): a call that was parked and resumed holds none (they were freed when it was parked), and a request that a failed read put back unread, withdrawn into no
/// slots, would lose them all, so it is delivered instead. A parked call whose request a failed read put back unread, with no handles, is withdrawn like any other.
pub fn call_interrupt(
    v: &mut View<'_, KObj>,
    table: Option<&mut HandleTable>,
    (end, id): (ObjId, u64),
    held: &[Handle],
    unread: Unread,
    jobs: &mut dyn JobsAt,
) -> Interrupt {
    // (the thread's wait goes first: the record then names no waiter, whichever way the call is left)
    v.call_unwait(end, id);
    let peer = crate::object::with_obj_in(v.cells(), end, |o| match o {
        KObj::Channel(c) => Some(c.peer),
        _ => None,
    });
    let to = match peer {
        Some(Some(Some(p))) => p,
        // (the server's end is gone: its queue went with the request, and the wait ends with PEER_CLOSED)
        Some(Some(None)) => return Interrupt::Take,
        _ => return Interrupt::Ended,
    };
    let mut taken: Option<Message> = None;
    let fate = v.with_pair_settled(to, Some(end), |cx, ps, me| {
        interrupt_take(
            cx,
            (ps, me),
            (end, to, id),
            (held.len(), unread),
            jobs,
            &mut taken,
        )
    });
    let fate = fate.unwrap_or(Interrupt::Take);
    if let Some(m) = taken {
        withdrawn_back(v, table, held, m);
    }
    fate
}

/// A withdrawn request's handles back in their held slots (the message's bytes are freed here, with no lock held). A frame of its own (KT13).
#[inline(never)]
fn withdrawn_back(
    v: &mut View<'_, KObj>,
    mut table: Option<&mut HandleTable>,
    held: &[Handle],
    m: Message,
) {
    let mut entries = m.handles.iter();
    for &h in held {
        let Some(&e) = entries.next() else { break };
        if !table.as_mut().is_some_and(|t| t.restore_held(h, e)) {
            v.answer().push_release(e.obj);
        }
    }
    // (more entries than slots: not reached; their references are not leaked)
    for e in entries {
        v.answer().push_release(e.obj);
    }
}

/// `call_interrupt`'s take under the pair's locks (`ps`: the server's end, which holds the request; `me`: the caller's end, which holds the record). A frame of its
/// own (KT13).
#[inline(never)]
fn interrupt_take(
    cx: &crate::observe::SettleCx<'_, KObj>,
    (ps, me): (
        &mut crate::object::Slot<KObj>,
        Option<&mut crate::object::Slot<KObj>>,
    ),
    (end, to, id): (ObjId, ObjId, u64),
    (held, unread): (usize, Unread),
    jobs: &mut dyn JobsAt,
    taken: &mut Option<Message>,
) -> Settled<Interrupt> {
    let Some(KObj::Channel(mc)) = me.and_then(|s| s.obj.as_mut()) else {
        return refused(Interrupt::Ended);
    };
    let Some(rec) = mc.calls.get(&id) else {
        return refused(Interrupt::Ended);
    };
    let serial = match rec.state {
        CallState::Replied | CallState::Done => return refused(Interrupt::Take),
        CallState::Read { .. } => None,
        // (a call that was parked has been read, and an interrupt parks it again; a deadline or a kill ends it, and takes back a request the failed read put back
        // unread, if the call still holds a slot for each of its handles, IPK5)
        CallState::Queued { serial } if !rec.claimed || unread == Unread::End => Some(serial),
        CallState::Queued { .. } => None,
    };
    interrupt_queued(
        cx,
        (ps, mc),
        (end, to, id),
        (serial, held, unread),
        jobs,
        taken,
    )
}

/// `interrupt_take`'s decision for a call whose record is `Queued` or `Read`: withdraw the request if it is unread in the server's queue, else park the call. A
/// frame of its own (KT13).
#[inline(never)]
fn interrupt_queued(
    cx: &crate::observe::SettleCx<'_, KObj>,
    (ps, mc): (&mut crate::object::Slot<KObj>, &mut Channel),
    (end, to, id): (ObjId, ObjId, u64),
    (serial, held, unread): (Option<u64>, usize, Unread),
    jobs: &mut dyn JobsAt,
    taken: &mut Option<Message>,
) -> Settled<Interrupt> {
    // (a call that is not parked at the end of this, or is parked: the two answers for a request that is not withdrawn)
    let leave = |mc: &mut Channel| match unread {
        Unread::Park => {
            mc.calls.park_link(id);
            refused(Interrupt::Parked)
        }
        Unread::End => refused(Interrupt::Delivered),
    };
    let job = ps.job();
    let Some(KObj::Channel(p)) = ps.obj.as_mut() else {
        // (the server's end is destroyed: the wait ends with PEER_CLOSED)
        return refused(Interrupt::Take);
    };
    // (unread: the request is in the queue, and no read holds it or has it out; anything else is a read that has begun)
    let found = serial.filter(|s| {
        p.peer == Some(end)
            && p.queue.get(s).is_some_and(|m| {
                (cfg!(feature = "fault-withdraw-ignores-out") || !m.is_held())
                    && m.caller.is_some()
                    // (every handle of the request has the slot held for it: a call that was parked and resumed holds none, and a withdraw then would
                    // release them all, IPK5)
                    && m.handles.len() == held
            })
    });
    let Some(serial) = found else {
        return leave(mc);
    };
    if !withdraw_request(cx, p, (to, serial), job, jobs, taken) {
        return leave(mc);
    }
    mc.calls.discard(&id);
    Settled {
        out: Interrupt::Withdrawn,
        changed: true,
        asserted: 0,
        arrived: None,
    }
}

/// The unread request `serial` out of the server's queue `p` into `taken`: the room and the charge given back, its references out of flight. False (nothing
/// changed) when it is not there. A frame of its own (KT13).
#[inline(never)]
fn withdraw_request(
    cx: &crate::observe::SettleCx<'_, KObj>,
    p: &mut Channel,
    (to, serial): (ObjId, u64),
    job: Option<JobId>,
    jobs: &mut dyn JobsAt,
    taken: &mut Option<Message>,
) -> bool {
    let Some(m) = p.take(serial) else {
        return false;
    };
    p.lower_maps(lent_places(cx.shared, to));
    let cost = m.charged();
    if let Some(j) = job {
        jobs.at(|jl| jl.credit(j, Resource::IpcBytes, cost as u64));
    }
    // (the references leave flight for the caller's table: the count lowered before the shade, as a read's take-out, SW1)
    for e in &m.handles {
        cx.shared.infl_out(e.obj);
        cx.shared.shade(e.obj);
    }
    *taken = Some(m);
    true
}

/// A `channel_call` whose reply could not be copied out (a buffer that is not writable, a table with no room, no memory, a buffer too small) is **kept**, not ended
/// (CALL3): its reply stays staged in the record, the call is parked, and `channel_call_resume` takes the reply with buffers that work. False, and nothing
/// changed, for a call that has no staged reply (or no record): it ends as it did.
pub fn call_keep(v: &mut View<'_, KObj>, end: ObjId, id: u64) -> bool {
    v.with_obj(end, |o| {
        let Some(map) = o.call_map() else {
            return false;
        };
        if !map
            .get(&id)
            .is_some_and(|r| matches!(r.state, CallState::Replied) && !r.reply.is_held())
        {
            return false;
        }
        map.park_link(id);
        true
    })
    .unwrap_or(false)
}

/// What a resume of a parked call found (CALL3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Resumed {
    /// The call's number in the donation graph: the thread is in this call again.
    pub call_no: u64,
    /// The thread that read the request, if it has been read and the thread is known: the caller lends its priority to it again.
    pub reader: Option<crate::sched::Tid>,
}

/// Call `id` of `end`, parked by thread `tid`, is resumed (CALL3): it is taken off the end's list of parked calls, and the wait for its reply is the caller's
/// again. BAD_STATE for an id that names no call this thread parked (no record, not parked, or another thread's): nothing changes. O(log n) in the end's calls.
pub fn call_resume(
    v: &View<'_, KObj>,
    end: ObjId,
    id: u64,
    tid: crate::sched::Tid,
) -> Result<Resumed, Status> {
    call_resume_via(v, end, id, tid, None)
}

/// [`call_resume`], the call made through the handle `via` from now on (the handle the resume names: closing it abandons the call if it is parked again).
pub fn call_resume_via(
    v: &View<'_, KObj>,
    end: ObjId,
    id: u64,
    tid: crate::sched::Tid,
    via: Option<crate::observe::Via>,
) -> Result<Resumed, Status> {
    v.with_obj(end, |o| {
        let map = o.call_map().ok_or(Status::BadState)?;
        let r = map.get_mut(&id).ok_or(Status::BadState)?;
        if !r.parked || r.tid != tid {
            return Err(Status::BadState);
        }
        if let Some(via) = via {
            r.via = via;
        }
        let out = Resumed {
            call_no: r.call_no,
            reader: match r.state {
                CallState::Read { reader } if reader != 0 => Some(reader),
                _ => None,
            },
        };
        map.park_unlink(id);
        Ok(out)
    })
    .unwrap_or(Err(Status::BadState))
}

/// How many parked calls of one end `abandon_through` looks at in one take of the end's lock, and ends in one go.
const ABANDON_VISIT: usize = 64;
const ABANDON_BATCH: usize = 16;

/// Handles to `obj` were removed (`end_bindings_made_through`): the parked calls of the end that were made through one of them are **abandoned** (CALL3: closing the
/// handle a call was made through ends it): each record is removed as `call_end` does, its reply freed and its handles released, and a late reply to it is
/// CALLER_GONE. The end's own list of parked calls is walked, in takes of at most [`ABANDON_VISIT`] records, and nothing else of the end's calls: an end with none
/// parked costs one look.
fn abandon_through(
    reg: &mut Kobjs,
    jobs: &mut dyn JobsAt,
    obj: ObjId,
    gone: &alloc::collections::BTreeSet<(ObjId, u64, u64)>,
) {
    let mut cursor = 0u64;
    loop {
        let mut ids = [0u64; ABANDON_BATCH];
        let mut found = 0usize;
        let mut next = 0u64;
        let seen = reg.view().with_obj(obj, |o| {
            let map = o.call_map_ref()?;
            // (a cursor that names no parked record any more starts the walk again: what was ended is gone from the list, so the walk goes on)
            let mut cur = if cursor != 0 && map.get(&cursor).is_some_and(CallRec::is_parked) {
                cursor
            } else {
                map.first_parked()
            };
            let mut visited = 0usize;
            while cur != 0 && visited < ABANDON_VISIT && found < ABANDON_BATCH {
                let r = map.get(&cur)?;
                if gone.contains(&(obj, r.via.table, r.via.handle)) {
                    if let Some(slot) = ids.get_mut(found) {
                        *slot = cur;
                        found = found.saturating_add(1);
                    }
                }
                cur = r.pnext;
                visited = visited.saturating_add(1);
            }
            next = cur;
            Some(())
        });
        if seen.flatten().is_none() {
            return;
        }
        for &id in ids.iter().take(found) {
            let owed = call_end_take(&mut reg.view(), obj, id, jobs, true);
            release_each(reg, owed);
        }
        if next == 0 {
            return;
        }
        cursor = next;
    }
}

/// The commit of an enqueue: a call's request holds its handles' slots, any other message frees them. A frame of its own (KT13).
#[inline(never)]
fn commit_all(
    reg: &mut View<'_, KObj>,
    table: &mut HandleTable,
    handles: &[Handle],
    gone: &[ObjId],
    call: bool,
) {
    if call {
        hold_all(reg, table, handles, gone);
    } else {
        finish_all(reg, table, handles, gone);
    }
}

/// A call request's commit (CALL3): `handle_gone` for each handle's object, and each slot **kept held** for the withdraw ([`HandleTable::hold_transfer`]). A frame of
/// its own (KT13).
#[inline(never)]
fn hold_all(reg: &mut View<'_, KObj>, table: &mut HandleTable, handles: &[Handle], gone: &[ObjId]) {
    for (&h, &obj) in handles.iter().zip(gone.iter()) {
        table.hold_transfer(reg, h, obj);
    }
}

/// `channel_enqueue`'s commit: each held slot freed, and `handle_gone` for its object. A frame of its own (KT13).
#[inline(never)]
fn finish_all(
    reg: &mut View<'_, KObj>,
    table: &mut HandleTable,
    handles: &[Handle],
    gone: &[ObjId],
) {
    for (&h, &obj) in handles.iter().zip(gone.iter()) {
        table.finish_transfer(reg, h, obj);
    }
}

/// What `stage_message` makes: the message's bytes, room for its entries, room for their objects.
pub(crate) type StagedMsg = (Vec<u8>, Vec<Entry>, Vec<ObjId>);

/// Allocate before anything is charged or moved, so running out of memory changes nothing: the message's bytes, room for its `n` entries, and room for
/// their objects (for the commit's `handle_gone` once the entries have gone with the message). A frame of its own (KT13).
#[inline(never)]
pub(crate) fn stage_message(data: &[u8], n: usize) -> Result<StagedMsg, Status> {
    let mut bytes: Vec<u8> = Vec::new();
    bytes
        .try_reserve_exact(data.len())
        .map_err(|_| Status::NoMemory)?;
    bytes.extend_from_slice(data);
    let mut entries: Vec<Entry> = Vec::new();
    entries.try_reserve_exact(n).map_err(|_| Status::NoMemory)?;
    let mut gone: Vec<ObjId> = Vec::new();
    gone.try_reserve_exact(n).map_err(|_| Status::NoMemory)?;
    Ok((bytes, entries, gone))
}

/// `channel_enqueue`'s first step: each handle out of the sender's table, its entry into `entries` and its object into `gone` (room made for both). The
/// checks found each handle live and transferable, and the table has been held since, so none can fail. A frame of its own (KT13).
#[inline(never)]
#[allow(clippy::expect_used)] // INVARIANT: validated by `channel_write_checks` under the same `HT`
fn detach_all(
    reg: &mut View<'_, KObj>,
    table: &mut HandleTable,
    handles: &[Handle],
    entries: &mut Vec<Entry>,
    gone: &mut Vec<ObjId>,
) {
    for &h in handles {
        let e = table.detach_for_transfer(reg, h).expect("validated");
        reg.shared().debug_assert_not_white(e.obj);
        gone.push(e.obj);
        entries.push(e);
    }
}

/// `msg` queued (`enqueue_message`), or, refused, its entries back in the sender's table where they came from, the same values, with their references.
/// A frame of its own (KT13).
#[inline(never)]
fn queue_or_restore(
    reg: &mut View<'_, KObj>,
    (table, handles): (&mut HandleTable, &[Handle]),
    jobs: &mut dyn JobsAt,
    route: &PairTo,
    (data, entries): (Vec<u8>, Vec<Entry>),
) -> Result<(), HotError> {
    let mut msg = Some(Message {
        data,
        handles: entries,
        caller: None,
        serial: 0,
        out: 0,
        taken: 0,
        held: false,
        free: false,
    });
    let r = enqueue_message(reg, jobs, route, &mut msg);
    if r.is_err() {
        restore_all(table, handles, &mut msg);
    }
    r
}

/// A refused enqueue: the message's entries go back to the slots they came from, the same values, with their references. A frame of its own (KT13).
#[inline(never)]
fn restore_all(table: &mut HandleTable, handles: &[Handle], msg: &mut Option<Message>) {
    let back = msg.take().map(|m| m.handles).unwrap_or_default();
    for (&h, &e) in handles.iter().zip(back.iter()) {
        table.restore_transfer(h, e);
    }
}

/// `msg` on `route`'s peer's queue, in **one take** of the two ends' locks (ascending), with nothing one take found acted on in another (OSP4 review
/// findings 4 and 5): the queue's room (SHOULD_WAIT), the receiving end's job (QUOTA), the queue's place for it
/// (NO_MEMORY), then the message with its serial, the calls waiting for this reply woken, and the pair's words settled (WOB3: a message that
/// arrives asserts READABLE of the peer's end, whether or not it was up). Nothing changes on `Err`.
#[allow(clippy::arithmetic_side_effects)]
// INVARIANT: the sizes were bounded by MAX_MSG_BYTES and MAX_MSG_HANDLES; the counts by the queue's limits
#[inline(never)]
fn enqueue_message(
    reg: &mut View<'_, KObj>,
    jobs: &mut dyn JobsAt,
    route: &PairTo,
    msg: &mut Option<Message>,
) -> Result<(), HotError> {
    let cost = msg.as_ref().map_or(0, Message::cost);
    // (a `channel_call`'s record is made on the sender's end in this take, and its wait for the reply registered: room in its map first, before anything changes)
    let call = reg.answer().call.map(|c| (c.tid, c.call_no, c.via));
    let call = &call;
    let hint = route.from_hint().then_some(route.to());
    let to = route.to();
    let r = reg.with_pair_settled(to, Some(route.from()), |cx, ps, me| {
        enqueue_take(cx, (ps, me), msg, (jobs, call, cost), (to, hint.is_some()))
    });
    match r {
        Some(r) => r,
        // (the hinted object is gone: nothing changed, the full path says what is so)
        None if hint.is_some() => Err(HotError::Full(Full::Route)),
        None => Err(Status::PeerClosed.into()),
    }
}

/// The handle entries of the replies staged in `calls` popped into `out` from `n`; the new count. A frame of its own (KT13).
#[inline(never)]
fn pop_reply_handles(
    calls: &mut crate::observe::CallMap,
    out: &mut [ObjId],
    mut n: usize,
) -> usize {
    if calls.replied_count() == 0 {
        return n;
    }
    for rec in calls.values_mut() {
        if !matches!(rec.state, CallState::Replied) {
            continue;
        }
        n = pop_handles(&mut rec.reply, out, n);
        if n >= out.len() {
            break;
        }
    }
    n
}

/// Up to the room left in `out` of `m`'s handle entries popped into it from `n`; the new count. A frame of its own (KT13).
#[inline(never)]
fn pop_handles(m: &mut Message, out: &mut [ObjId], mut n: usize) -> usize {
    while n < out.len() {
        let Some(e) = m.handles.pop() else { break };
        if let Some(slot) = out.get_mut(n) {
            *slot = e.obj;
            n = n.saturating_add(1);
        }
    }
    n
}

/// `enqueue_message`'s take, both ends locked (a frame of its own: KT13).
#[inline(never)]
fn enqueue_take(
    cx: &crate::observe::SettleCx<'_, KObj>,
    (ps, mut me): (
        &mut crate::object::Slot<KObj>,
        Option<&mut crate::object::Slot<KObj>>,
    ),
    msg: &mut Option<Message>,
    (jobs, call, cost): (
        &mut dyn JobsAt,
        &Option<(u64, u64, crate::observe::Via)>,
        usize,
    ),
    (to, hinted): (ObjId, bool),
) -> Settled<Result<(), HotError>> {
    let made = match enqueue_pre(cx, (ps, me.as_deref_mut()), msg, call, (to, hinted)) {
        Ok(made) => made,
        Err(e) => return refused(Err(e)),
    };
    let job = ps.job();
    let Some(KObj::Channel(p)) = ps.obj.as_mut() else {
        return refused(Err(Status::PeerClosed.into()));
    };
    let lent = lent_places(cx.shared, to);
    // (IPF1: a read of this end takes its reader's `HT` from now on, `Shared::carries`; set even if the put is then refused)
    if msg.as_ref().is_some_and(|m| !m.handles.is_empty()) {
        cx.shared.set_carries(to);
    }
    let mut st = admit_put(cx, p, msg, (job, jobs), (cost, lent));
    if made.is_some() {
        call_made(&mut st, me, made);
    }
    st
}

/// `enqueue_take`'s checks, before anything is charged: the route's hint holds, the receiving end is live, there is a message, and a call's request gets its tag and
/// its record's room. A frame of its own (KT13).
#[inline(never)]
fn enqueue_pre(
    cx: &crate::observe::SettleCx<'_, KObj>,
    (ps, me): (
        &mut crate::object::Slot<KObj>,
        Option<&mut crate::object::Slot<KObj>>,
    ),
    msg: &mut Option<Message>,
    call: &Option<(u64, u64, crate::observe::Via)>,
    (to, hinted): (ObjId, bool),
) -> Result<Option<(CallTag, u64, crate::observe::Via)>, HotError> {
    // (a route by the peer hint holds only if the sender's end, live and locked, names that peer; OBJ_ID equality covers the generation)
    if hinted {
        let names = me.as_deref().and_then(|s| s.obj.as_ref());
        if !matches!(names, Some(KObj::Channel(c)) if c.peer == Some(to)) {
            return Err(HotError::Full(Full::Route));
        }
    }
    let Some(KObj::Channel(p)) = ps.obj.as_ref() else {
        return Err(Status::PeerClosed.into());
    };
    // (no message is not reached: looked at before anything is charged)
    if msg.is_none() {
        return Err(Status::BadState.into());
    }
    // (a call: the sender's end is there and has room for the call's record, and the reply id is its counter's)
    call_tagged(cx.may_grow, me, msg, call, p.next_serial)
}

/// A call's request gets its tag: the caller's end has room for the record (`call_room`), and the reply id is its counter's. A frame of its own (KT13).
#[inline(never)]
fn call_tagged(
    may_grow: bool,
    me: Option<&mut crate::object::Slot<KObj>>,
    msg: &mut Option<Message>,
    call: &Option<(u64, u64, crate::observe::Via)>,
    serial: u64,
) -> Result<Option<(CallTag, u64, crate::observe::Via)>, HotError> {
    let Some((tid, call_no, via)) = *call else {
        return Ok(None);
    };
    let mut me = me;
    call_room(may_grow, me.as_deref_mut())?;
    let Some(KObj::Channel(mc)) = me.and_then(|s| s.obj.as_mut()) else {
        return Err(Status::BadHandle.into());
    };
    let tag = CallTag {
        tid,
        call_no,
        id: mc.next_call,
    };
    if let Some(m) = msg.as_mut() {
        m.caller = Some(tag);
    }
    Ok(Some((tag, serial, via)))
}

/// The call's record made on its caller's end `mc` (the room was made by `call_room`) and the end's counter advanced. A frame of its own (KT13).
#[inline(never)]
fn call_made(
    st: &mut Settled<Result<(), HotError>>,
    me: Option<&mut crate::object::Slot<KObj>>,
    made: Option<(CallTag, u64, crate::observe::Via)>,
) {
    let (Ok(()), Some((tag, serial, via))) = (&st.out, made) else {
        return;
    };
    // (the request is queued: the record of its call, in the same hold, so the reply that follows finds it; `call_room` made the room)
    if let Some(KObj::Channel(mc)) = me.and_then(|s| s.obj.as_mut()) {
        mc.next_call = tag.id.saturating_add(1);
        mc.calls
            .insert_reserved(tag.id, CallRec::new(tag.tid, tag.call_no, serial, via))
            .reserved();
        st.arrived = Some(Arrival::Call(tag.id));
    }
}

/// `enqueue_take`'s admission and put (a frame of its own: KT13).
#[inline(never)]
fn admit_put(
    cx: &crate::observe::SettleCx<'_, KObj>,
    p: &mut Channel,
    msg: &mut Option<Message>,
    (job, jobs): (Option<JobId>, &mut dyn JobsAt),
    (cost, lent): (usize, usize),
) -> Settled<Result<(), HotError>> {
    // (AVR1: free only for a kernel request that fits what the end kept room for)
    let free = msg.as_ref().is_some_and(|m| {
        m.free && p.reserved != 0 && m.len() <= KERNEL_MSG_BYTES && m.handles.is_empty()
    });
    if let Err(e) = admit_message(cx, p, (job, jobs), lent, (cost, free)) {
        return refused(Err(e));
    }
    let Some(mut m) = msg.take() else {
        // (not reached: looked at above; what was charged goes back)
        if !free {
            unadmit_message((job, jobs), cost);
        }
        return refused(Err(Status::BadState.into()));
    };
    m.free = free;
    put_message(cx.shared, p, m)
}

/// Room in the sender's end's call map for a `channel_call`'s entry (made on the registry's own path, on the full path; looked at on a hot one: no room is
/// the full path's). The sender's end gone: its peer's write finds that itself.
fn call_room(may_grow: bool, me: Option<&mut crate::object::Slot<KObj>>) -> Result<(), HotError> {
    let Some(map) = me.and_then(|s| s.obj.as_mut()).and_then(|o| o.call_map()) else {
        return Ok(());
    };
    let room = if may_grow {
        map.reserve(1).is_ok()
    } else {
        map.has_room(1)
    };
    match (room, may_grow) {
        (true, _) => Ok(()),
        (false, true) => Err(Status::NoMemory.into()),
        (false, false) => Err(HotError::Full(Full::CallRoom)),
    }
}

/// `enqueue_message`'s put, under the pair's locks, the message admitted: shaded, numbered and queued, and the pair's settle (a frame of its own: KT13).
#[inline(never)]
fn put_message(
    shared: &crate::object::Shared<KObj>,
    p: &mut Channel,
    mut m: Message,
) -> Settled<Result<(), HotError>> {
    // (SW1: the objects the message carries are shaded as they go in, under the receiving end's lock: a pass that has traced this end already
    // still reaches them; the sender's table, which a pass may scan later, no longer holds them, OSP4 re-review. OSP6, IF1: each reference is in
    // flight from this step, counted before the shade)
    for e in &m.handles {
        shared.infl_in(e.obj);
        shared.shade(e.obj);
    }
    let serial = p.next_serial;
    p.next_serial = serial.wrapping_add(1);
    m.serial = serial;
    p.put(m); // (room made by `admit_message`)
    Settled {
        out: Ok(()),
        changed: true,
        asserted: signals::READABLE,
        arrived: None,
    }
}

/// `enqueue_message`'s admission, under the pair's locks: the message's cost against the end's capacity (SHOULD_WAIT when the
/// queue's contents are in the way; the capacity is never below a maximum message, so none is too big for it), the system's queued bytes reserved (NO_MEMORY),
/// the receiving end's job charged `cost` (QUOTA), the queue's place for it (NO_MEMORY). Nothing taken on `Err`. A frame of its own (KT13).
#[inline(never)]
fn admit_message(
    cx: &crate::observe::SettleCx<'_, KObj>,
    p: &mut Channel,
    (job, jobs): (Option<JobId>, &mut dyn JobsAt),
    lent: usize,
    (cost, free): (usize, bool),
) -> Result<(), HotError> {
    // (KLIM14: the capacity is never below the cost of a maximum message, so a message the ABI allows fits an empty queue and waits only for what is queued)
    if !p.has_room_for(cost) {
        return Err(Status::ShouldWait.into());
    }
    // (AVR1: the kernel's own request on an end that kept room for it is paid for by that room: it takes its place (the maps' room was kept: a queue
    // beyond it is full, the full path's) and is charged nothing, so the only refusals are for a full queue)
    if free {
        if !p.maps_fit(lent) {
            // (the registry's own path may grow the maps to the place, as the charged path's floor does; the hot path's is the full path's)
            if !cx.may_grow {
                return Err(HotError::Full(Full::QueueRoom));
            }
            p.fit_maps(lent).map_err(|_| Status::NoMemory)?;
        }
        p.lower_maps(lent);
        return Ok(());
    }
    // (the queue's place: the two maps' room is made under the lock only on the registry's own path; a hot write whose maps are full to what they keep goes to
    // the full path, before anything is taken. K6) (the places kept are not a write's to use: an exception's, and a lent message's, which goes back with no
    // allocation, IPF1: `entries_for` counts them)
    if !cx.may_grow && !p.maps_fit(lent) {
        return Err(HotError::Full(Full::QueueRoom));
    }
    // (the room the queue does not need any more is given back, so that the maps hold what the messages are charged for: allocates nothing)
    p.lower_maps(lent);
    // (the job of the endpoint that receives the message pays for it, until it is read or the endpoint goes)
    if let Some(j) = job {
        if let Err(e) = jobs.at(|jl| jl.charge(j, Resource::IpcBytes, cost as u64)) {
            return Err(quota_or_full(cx, e.status()));
        }
    }
    if cx.may_grow {
        // (the first message of an end makes its floor, charged to the end's job: a refusal undoes the message's charge too, KLIM15)
        if let Err(e) = p.make_floor(lent, (job, &mut *jobs)) {
            unadmit_message((job, jobs), cost);
            return Err(if e == Status::NoMemory {
                e.into()
            } else {
                quota_or_full(cx, e)
            });
        }
    }
    Ok(())
}

/// A job's refusal of a charge on a hot path: its own (LGS3: no credit is ever owed, so the full path would answer the same).
fn quota_or_full(_cx: &crate::observe::SettleCx<'_, KObj>, st: Status) -> HotError {
    HotError::Status(st)
}

/// The places of end `end`'s queue kept for messages out with a read (IPF1, `Shared::lent`; the end's lock held). The negative control
/// `fault-lent-no-room` keeps none: a write then takes the place, and the put back finds the queue full.
fn lent_places(shared: &crate::object::Shared<KObj>, end: ObjId) -> usize {
    if cfg!(feature = "fault-lent-no-room") {
        0
    } else {
        shared.lent(end) as usize
    }
}

/// What `admit_message` took, given back.
fn unadmit_message((job, jobs): (Option<JobId>, &mut dyn JobsAt), cost: usize) {
    if let Some(j) = job {
        jobs.at(|jl| jl.credit(j, Resource::IpcBytes, cost as u64));
    }
}

/// The serial of the message a read would take: the oldest one no read holds (KLIM6). A message a read in progress holds is that read's and is skipped (OSP4
/// re-review finding 1): there are at most as many as reads in progress, so the skip is bounded by them, not by the queue.
fn pick(c: &Channel) -> Option<u64> {
    pick_counted(c).0
}

/// `pick`, and how many entries of the queue it looked at (the test of the bound reads it: the first and the held messages it steps over, never the queue).
fn pick_counted(c: &Channel) -> (Option<u64>, usize) {
    let mut looked = 0usize;
    let found = c.queue.iter().map(|(s, m)| (*s, m)).find_map(|(s, m)| {
        looked = looked.saturating_add(1);
        (!m.is_held()).then_some(s)
    });
    (found, looked)
}

/// The full path's channel read, its take (`hot::read_begin` over the registry's own view, the room the caller's table has): the message held (`reply`: a
/// call's reply, held in the call's record, instead of the queue's oldest message), its bytes out for the caller's copy. The caller ends it with [`channel_abort`] or [`channel_finish_with`], with no lock held between if it copies a
/// big message (OD161, T215: the kernel's deferred read).
pub fn channel_take(
    reg: &mut Kobjs,
    table: &HandleTable,
    ch: Handle,
    reply: Option<u64>,
    max_bytes: usize,
    max_handles: usize,
) -> Result<hot::HeldRead, ReadError> {
    hot::read_begin(
        &mut reg.view(),
        table,
        ch,
        reply,
        (max_bytes, max_handles),
        table.room(),
    )
    .map_err(read_error)
}

/// A held read ended with nothing taken (`hot::HeldRead::abort` over the registry's own view).
pub fn channel_abort(reg: &mut Kobjs, held: hot::HeldRead) {
    held.abort(&mut reg.view());
}

/// A held read's end on the full path (`hot::HeldRead::move_handles`, then `commit`, over the registry's own view): the handles into `table` and `put`
/// over the caller's context `cx` (the write of their numbers), then the commit with the ledger reached through `cx` only after `put` (T305 B: a `put`
/// that copies to user memory reaches a VMO family, which comes before the ledger in the lock order). A failure ends the read with nothing taken.
pub fn channel_finish_with<C: ?Sized>(
    reg: &mut Kobjs,
    table: &mut HandleTable,
    held: hot::HeldRead,
    cx: &mut C,
    put: impl FnOnce(&[Handle], &mut C) -> Result<(), Status>,
    ledger: impl FnOnce(&mut C) -> &mut dyn JobsAt,
) -> Result<Received, Status> {
    let moved = held.move_handles(&mut reg.view(), table, |hs| put(hs, cx));
    // (a put-back whose end went meanwhile left references for the full path: this is it)
    reg.release_noted();
    match moved {
        Ok(held) => Ok(finish_commit(reg, held, ledger(cx))),
        Err(e) => Err(e.own()),
    }
}

/// A held read's commit on the full path (it lends nothing here: the caller lends from `Received::lent`). A frame of its own (KT13).
#[inline(never)]
fn finish_commit(reg: &mut Kobjs, held: hot::HeldRead, jobs: &mut dyn JobsAt) -> Received {
    held.commit(&mut reg.view(), jobs, &mut |_| {})
}

/// A hot read's error as the `&mut Kobjs` entry points say it.
fn read_error(e: HotError) -> ReadError {
    match e {
        HotError::Status(st) => ReadError::Status(st),
        HotError::TooSmall { bytes, handles } => ReadError::TooSmall { bytes, handles },
        // (not reached: the registry's view may grow, and a read allocates nothing under a lock)
        HotError::Full(_) => ReadError::Status(Status::BadState),
    }
}

/// Take and commit in one step, for a caller that holds every lock across both (the kernel's own reads, the tests).
fn read_now(
    reg: &mut Kobjs,
    table: &mut HandleTable,
    ch: Handle,
    reply: Option<u64>,
    max_bytes: usize,
    max_handles: usize,
    jobs: &mut dyn JobsAt,
) -> Result<Received, ReadError> {
    // (one implementation: the hot read over the registry's own view, with nothing to copy; the caller lends a request's priority from `lent`)
    let r = hot::channel_read(
        &mut reg.view(),
        table,
        ch,
        reply,
        (max_bytes, max_handles),
        jobs,
        (|_: &[u8]| Ok(()), |_: &[Handle]| Ok(())),
        &mut |_| {},
    );
    reg.release_noted();
    r.map_err(read_error)
}

/// What `channel_read` would do right now, without doing it: the sizes (bytes, handles) of the message it would deliver, or the error it would return
/// (including BUFFER_TOO_SMALL with the sizes, and QUOTA for a full table).
#[allow(clippy::expect_used)] // INVARIANT: `me` was resolved to a live channel just above
pub fn channel_peek(
    reg: &Registry<KObj>,
    table: &HandleTable,
    ch: Handle,
    reply: Option<u64>,
    max_bytes: usize,
    max_handles: usize,
) -> Result<(usize, usize), ReadError> {
    let me = channel_of(reg, table, ch, Rights::READ)?;
    with_channel(reg, me, |c| {
        let i = hot::read_pick(
            c,
            reply,
            (max_bytes, max_handles),
            (table.room(), &|| reg.shared().lent_wanted(me)),
        )
        .map_err(read_error)?;
        let m = match i {
            Src::Queue(s) => c.queue.get(&s),
            Src::Reply(id) => c.calls.get(&id).and_then(CallRec::reply),
        }
        .ok_or(ReadError::Status(Status::BadState))?;
        Ok((m.data.len(), m.handles.len()))
    })
    .expect("resolved")
}

/// Read the oldest message. Handles arrive in the caller's table.
pub fn channel_read_in(
    reg: &mut Kobjs,
    table: &mut HandleTable,
    ch: Handle,
    max_bytes: usize,
    max_handles: usize,
    jobs: &mut dyn JobsAt,
) -> Result<Received, ReadError> {
    read_now(reg, table, ch, None, max_bytes, max_handles, jobs)
}

/// A new event with all user signals clear.
#[allow(clippy::expect_used)] // INVARIANT: the table's room was checked at the top
pub fn event_create_in(
    reg: &mut Kobjs,
    table: &mut HandleTable,
    q: &mut Quota,
) -> Result<Handle, Status> {
    create_room(reg, table, 1)?;
    q.objects(reg, 1, abi::deny::EVENT)?;
    let id = q.make(reg, KObj::Event(Event { signals: 0 }));
    Ok(table
        .insert(reg, id, Rights::EVENT)
        .expect("room was checked"))
}

// ---- the clock object (D41, CLK1) ----

/// `clock_create`: a clock object charged to the payer, its setting 0 (`kcore::wallclock`). NO_MEMORY when no cell can be had.
#[allow(clippy::expect_used)] // INVARIANT: the table's room was checked at the top
pub fn clock_create_in(
    reg: &mut Kobjs,
    table: &mut HandleTable,
    q: &mut Quota,
) -> Result<Handle, Status> {
    create_room(reg, table, 1)?;
    let qs = reg.timers.queues().cloned().ok_or(Status::NoMemory)?;
    // (charged first: a refused create takes no cell and so makes no chunk, which would stay)
    q.objects_with(reg, 1, clock_record_bytes(), abi::deny::CLOCK)?;
    let cell = match qs.clock_new() {
        Ok(cell) => cell,
        Err(e) => {
            q.refund(reg, 1, clock_record_bytes());
            return Err(e);
        }
    };
    let obj = q.make(
        reg,
        KObj::Clock(ClockObj {
            cell,
            stepped: false,
            last: Default::default(),
        }),
    );
    Ok(table
        .insert(reg, obj, Rights::CLOCK)
        .expect("room was checked"))
}

/// The kernel bytes a clock holds beyond its object body: its cell.
fn clock_record_bytes() -> u64 {
    crate::job::charged_bytes(core::mem::size_of::<crate::wallclock::ClockCell>() as u64)
}

/// The handle checks of `clock_set` alone (BAD_HANDLE, WRONG_TYPE, ACCESS_DENIED), before the record is read.
pub fn clock_set_check(reg: &Registry<KObj>, table: &dyn Lookup, h: Handle) -> Result<(), Status> {
    clock_of(reg, table, h, abi::rights::ClockRights::SET.rights()).map(|_| ())
}

/// The clock behind a handle that carries `need`: its cell's name and what it last said.
fn clock_of(
    reg: &Registry<KObj>,
    table: &dyn Lookup,
    h: Handle,
    need: Rights,
) -> Result<(crate::wallclock::ClockRef, crate::wallclock::Setting), Status> {
    // (the kind first, then the right: as every handle argument)
    let (r, at) = resolve_with(reg, table, h, None, Rights::NONE, |o| match o {
        KObj::Clock(c) => Some((c.cell, c.last)),
        _ => None,
    })?;
    match at {
        None => Err(Status::WrongType),
        Some(_) if !r.rights.contains(need) => Err(Status::AccessDenied),
        Some(at) => Ok(at),
    }
}

/// `clock_set`'s first half: the new setting published under the clock's `OBJ`, and, for a step, `STEPPED` asserted in the same take. The second half is
/// the walk that turns the timers armed on the clock ([`ClockWalk`], [`clock_walk_step`]), which the caller runs to its end with no lock held between
/// the steps. INVALID_ARGS (nothing changed) for a correction beyond `MAX_PPB`.
pub fn clock_publish_in(
    reg: &mut Kobjs,
    table: &dyn Lookup,
    h: Handle,
    offset: i64,
    ppb: i64,
    step: bool,
) -> Result<ClockWalk, Status> {
    let max = crate::wallclock::MAX_PPB;
    if !(max.saturating_neg()..=max).contains(&ppb) {
        clock_set_check(reg, table, h)?;
        return Err(Status::InvalidArgs);
    }
    let (_, (at, published)) = resolve_settled_id(
        &mut reg.view(),
        table,
        h,
        Some(abi::info::kind::CLOCK),
        abi::rights::ClockRights::SET.rights(),
        |timers, o, _| match (o, timers.queues()) {
            (KObj::Clock(c), Some(qs)) => {
                c.last = qs
                    .clock_publish(c.cell, offset, ppb, step)
                    .ok_or(Status::BadHandle)?;
                c.stepped |= step;
                Ok(((c.cell, c.last), step.then_some(signals::STEPPED)))
            }
            _ => Err(Status::WrongType),
        },
    )?;
    Ok(ClockWalk::new(at, published))
}

/// Where `clock_set`'s walk of the timers armed on a clock is: a hart and a place in its queue.
#[derive(Clone, Copy, Debug)]
pub struct ClockWalk {
    at: crate::wallclock::ClockRef,
    published: crate::wallclock::Setting,
    hart: usize,
    cursor: u32,
    end: Option<u32>,
    /// A timer of `hart`'s queue has been turned.
    any: bool,
}

impl ClockWalk {
    pub fn new(at: crate::wallclock::ClockRef, published: crate::wallclock::Setting) -> ClockWalk {
        ClockWalk {
            at,
            published,
            any: false,
            hart: 0,
            cursor: 0,
            end: None,
        }
    }
}

/// The most timers one slice of the walk names (a short array: the walk runs deep in a kernel stack).
const WALL_NAMES: usize = 8;

/// What one [`clock_walk_step`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClockStep {
    /// The hart whose queue had timers turned and is done with: its hardware timer is armed for the old keys (named once, not once a slice).
    pub turned: Option<usize>,
    pub done: bool,
}

/// One step of `clock_set`'s walk (KW1): one hold of one hart's `TIMERQ` to name at most [`WALL_NAMES`] timers armed on the clock, let go; then
/// each timer under its own `OBJ` (its hart's `TIMERQ` under it) turned by the clock's setting as it is now ([`Timer::turn`]). Allocates nothing.
pub fn clock_walk_step(v: &mut View<'_, KObj>, walk: &mut ClockWalk, now: u64) -> ClockStep {
    let Some(harts) = v.timers().queues().map(|qs| qs.harts()) else {
        return ClockStep {
            turned: None,
            done: true,
        };
    };
    if walk.hart >= harts {
        return ClockStep {
            turned: None,
            done: true,
        };
    }
    let mut named = [None; WALL_NAMES];
    let (n, hart_done) = clock_slice(v, walk, &mut named);
    for &id in named.iter().take(n).flatten() {
        clock_turn(v, id, walk.at, walk.published, now);
    }
    walk.any |= n > 0;
    let turned = (hart_done && walk.any).then_some(walk.hart);
    if hart_done {
        walk.any = false;
        walk.hart = walk.hart.saturating_add(1);
        walk.cursor = 0;
        walk.end = None;
    }
    ClockStep {
        turned,
        done: walk.hart >= harts,
    }
}

/// The slice's hold of the hart's `TIMERQ`. A frame of its own (KT13).
#[inline(never)]
fn clock_slice(
    v: &mut View<'_, KObj>,
    walk: &mut ClockWalk,
    named: &mut [Option<ObjId>],
) -> (usize, bool) {
    v.timers().queues().map_or((0, true), |qs| {
        qs.wall_slice(walk.hart, walk.at, &mut walk.cursor, &mut walk.end, named)
    })
}

/// One timer a slice of the walk named, under its `OBJ`. A timer destroyed since is not found; one set again or moved since is turned by what it is now.
/// A frame of its own (KT13).
#[inline(never)]
fn clock_turn(
    v: &mut View<'_, KObj>,
    id: ObjId,
    at: crate::wallclock::ClockRef,
    published: crate::wallclock::Setting,
    now: u64,
) {
    v.with_pair_settled(id, None, |cx, s, _| {
        let (changed, up) = match (s.obj.as_mut(), cx.timers.queues()) {
            (Some(KObj::Timer(t)), Some(qs)) => (true, t.timer.turn(qs, id, at, published, now)),
            _ => (false, false),
        };
        Settled {
            out: (),
            changed: up && changed,
            asserted: signals::SIGNALED,
            arrived: None,
        }
    });
}

/// `clock_set` whole, for the host tests: publish, then the walk to its end.
#[doc(hidden)]
#[allow(clippy::too_many_arguments)] // INVARIANT: one call's arguments
pub fn clock_set_in(
    reg: &mut Kobjs,
    table: &dyn Lookup,
    h: Handle,
    offset: i64,
    ppb: i64,
    step: bool,
    now: u64,
) -> Result<(), Status> {
    let mut walk = clock_publish_in(reg, table, h, offset, ppb, step)?;
    let mut v = reg.view();
    while !clock_walk_step(&mut v, &mut walk, now).done {}
    Ok(())
}

/// Clear then set user signals on an event, or on the caller's **own** channel end or socket end (IPK1: `event_signal` until then). Needs SIGNAL.
pub fn object_signal(
    reg: &mut Kobjs,
    table: &dyn Lookup,
    h: Handle,
    clear: u32,
    set: u32,
) -> Result<(), Status> {
    object_signal_in(&mut reg.view(), table, h, clear, set)
}

/// What the first take of [`object_signal_in`] found: the bits changed (an event), or the end's peer, for the second take that settles the pair.
enum Own {
    Done,
    Peer(Option<ObjId>),
}

/// `object_signal` over a view (the registry's own, or a hot call's: `hot::object_signal`). The errors, in order: BAD_HANDLE, WRONG_TYPE (not an event,
/// channel end or socket end), ACCESS_DENIED (no SIGNAL), INVALID_ARGS (a bit outside the user bits).
pub(crate) fn object_signal_in(
    reg: &mut View<'_, KObj>,
    table: &dyn Lookup,
    h: Handle,
    clear: u32,
    set: u32,
) -> Result<(), Status> {
    let entry = table.get(h)?;
    let (need, id) = (Rights::SIGNAL, entry.obj);
    // (an event is one take of its lock: the resolve, the change and its settle, OSP4 review finding 4; WOB3: the bits it sets are asserted, whether or not
    // they were up; an event has no peer. A channel or socket end's word also derives from its peer's state, so its first take only finds the peer)
    let first = reg
        .with_pair_settled(id, None, |_, s, _| {
            let ev = match s.obj.as_mut() {
                None => return refused(Err(Status::BadHandle)),
                Some(KObj::Event(e)) => Some(e),
                Some(KObj::Channel(_) | KObj::Socket(_)) => None,
                Some(_) => return refused(Err(Status::WrongType)),
            };
            if !entry.rights.contains(need) {
                return refused(Err(Status::AccessDenied));
            }
            if (clear | set) & !signals::USER_MASK != 0 {
                return refused(Err(Status::InvalidArgs));
            }
            if let Some(e) = ev {
                e.signals = (e.signals & !clear) | set;
                return Settled {
                    out: Ok(Own::Done),
                    changed: true,
                    asserted: set,
                    arrived: None,
                };
            }
            let peer = match s.obj.as_ref() {
                Some(KObj::Channel(c)) => c.peer,
                Some(KObj::Socket(e)) => e.peer,
                _ => None,
            };
            refused(Ok(Own::Peer(peer)))
        })
        .ok_or(Status::BadHandle)??;
    let Own::Peer(peer) = first else {
        return Ok(());
    };
    // (the end's own bits and the pair's settle in one take of the two locks: its WRITABLE and the like are derived with the peer's state)
    reg.with_pair_settled(id, peer, |_, s, _| match s.obj.as_mut() {
        Some(KObj::Channel(Channel { user, .. }) | KObj::Socket(SocketEnd { user, .. })) => {
            *user = (*user & !clear) | set;
            Settled {
                out: Ok(()),
                changed: true,
                asserted: set,
                arrived: None,
            }
        }
        _ => refused(Err(Status::BadHandle)),
    })
    .ok_or(Status::BadHandle)?
}

/// `object_signal_peer(handle, clear, set)` (IPK1, OD397): clear then set user bits of the **other end** of a channel or socket. Needs SIGNAL_PEER. The errors,
/// in order: BAD_HANDLE, WRONG_TYPE (not a channel end or socket end), ACCESS_DENIED, INVALID_ARGS (a bit outside the user bits), PEER_CLOSED (no peer),
/// NOT_SUPPORTED (the peer is the kernel's own: the user end of a pager's or an exception channel, which keeps room for the kernel's messages). The set bits are
/// asserted on the peer, so an EDGE binding of the peer reports a set whether or not the bit was up. One take of the pair's locks (the peer's first
/// argument: `asserted` goes to the peer's bindings), which `close` and `socket_shutdown` take too, so a bit set before either is in the peer's word no later
/// than PEER_CLOSED or WRITE_CLOSED (INVARIANTS K1-ORDER). The peer keeps its bits when this end closes.
pub fn object_signal_peer(
    reg: &mut Kobjs,
    table: &dyn Lookup,
    h: Handle,
    clear: u32,
    set: u32,
) -> Result<(), Status> {
    object_signal_peer_in(&mut reg.view(), table, h, clear, set)
}

/// `object_signal_peer` over a view (the registry's own, or a hot call's: `hot::object_signal_peer`).
pub(crate) fn object_signal_peer_in(
    reg: &mut View<'_, KObj>,
    table: &dyn Lookup,
    h: Handle,
    clear: u32,
    set: u32,
) -> Result<(), Status> {
    let (r, found) = resolve_in(reg.cells(), table, h, None, Rights::NONE, |o, _| match o {
        KObj::Channel(c) => Ok((c.peer, c.kernel_peer)),
        KObj::Socket(e) => Ok((e.peer, false)),
        _ => Err(Status::WrongType),
    })?;
    let (peer, kernel_peer) = found?;
    if !r.rights.contains(Rights::SIGNAL_PEER) {
        return Err(Status::AccessDenied);
    }
    if (clear | set) & !signals::USER_MASK != 0 {
        return Err(Status::InvalidArgs);
    }
    let Some(peer) = peer else {
        return Err(Status::PeerClosed);
    };
    if kernel_peer {
        return Err(Status::NotSupported);
    }
    // (the peer is the first object of the take: what is asserted is its bits. A peer that closed since the look above is not live: PEER_CLOSED)
    reg.with_pair_settled(peer, Some(r.id), |_, ps, me| match ps.obj.as_mut() {
        // (this end's last handle closed since the look above: the call is on a handle that is gone, and nothing is set after the close it would race)
        _ if me.is_none_or(|m| m.obj.is_none()) => refused(Err(Status::BadHandle)),
        Some(KObj::Channel(Channel { user, .. }) | KObj::Socket(SocketEnd { user, .. })) => {
            *user = (*user & !clear) | set;
            // (the negative control `fault-signal-peer-unsettled`: the bits are written and nothing is settled, so neither the word nor a binding has them yet)
            Settled {
                out: Ok(()),
                changed: !cfg!(feature = "fault-signal-peer-unsettled"),
                asserted: set,
                arrived: None,
            }
        }
        _ => refused(Err(Status::PeerClosed)),
    })
    .ok_or(Status::PeerClosed)?
}

/// The signal word of the object a handle names.
pub fn signals_of(reg: &Registry<KObj>, table: &dyn Lookup, h: Handle) -> Result<u32, Status> {
    let r = resolve(reg, table, h, None, Rights::NONE)?;
    object_signals(reg, r.id).ok_or(Status::BadHandle)
}

/// The signal word of the object `obj` (None if it is gone): what a waiter on it evaluates. Public for the
/// wake path (slice W) and its tests.
pub fn signals_of_object(reg: &Registry<KObj>, obj: ObjId) -> Option<u32> {
    object_signals(reg, obj)
}

#[inline(never)]
fn audit_channels(reg: &Registry<KObj>) -> Result<(), alloc::string::String> {
    for id in reg.live_ids().iter().copied() {
        // (the true count: the fault that leaves the lend out of `lent_places` must show here)
        let lent = reg.shared().lent(id) as usize;
        if let Some(r) = with_channel(reg, id, |c| c.audit(lent)) {
            r?;
        }
    }
    Ok(())
}

/// Audit (KT9, T177, OF3): for every live port, its slab, its ready list and its dead chain are consistent and the list equals the scan (P1), the bound
/// objects' own lists of bindings (`Slot::binds`, OSP4) hold exactly the bindings of the live ports to live objects (a dead object's list goes with it;
/// the port prunes its binding later), and no add to one ever found no reserved room.
#[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under (an invariant check of the tests)
pub fn audit_bound_index(reg: &Registry<KObj>) -> Result<(), alloc::string::String> {
    if reg.bound_short_inserts() != 0 {
        return Err("the bound index took an insert with no room reserved".into());
    }
    // (KLIM6: the two maps of every channel end took no insert without room made, hold what the queue's counters say, and are kept for the messages out
    // with reads as well: what a put-back relies on)
    audit_channels(reg)?;
    let mut bindings = 0usize;
    for port in reg.live_ids().iter().copied() {
        let objs = port_bound_objects(reg, port);
        bindings = bindings.saturating_add(objs.iter().filter(|&&o| reg.is_alive(o)).count());
        port_audit(reg, port)?;
    }
    if reg.bound_pairs() != bindings {
        return Err(alloc::format!(
            "the bound index holds {} bindings, the ports {bindings}",
            reg.bound_pairs()
        ));
    }
    Ok(())
}

/// The audit of one port (a frame of its own: KT13). Nothing for anything that is not a live port.
#[inline(never)]
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: counts of slots, bounded by the job quotas
#[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under (an invariant check of the tests)
pub fn port_audit(reg: &Registry<KObj>, port: ObjId) -> Result<(), alloc::string::String> {
    let sigs = bound_signals(reg, port);
    // (each live object's own list names its bindings, OSP4: read first, a lock at a time; a dead object's list went with it)
    let named: alloc::collections::BTreeSet<(ObjId, u32)> = with_port(reg, port, |p| {
        p.slots
            .iter()
            .enumerate()
            .filter_map(|(i, s)| match &s.item {
                Item::Binding(b) => Some((b.obj, i as u32)),
                _ => None,
            })
            .collect::<Vec<_>>()
    })
    .unwrap_or_default()
    .into_iter()
    .filter(|&(obj, i)| reg.bound_has(obj, port, i) || !reg.is_alive(obj))
    .collect();
    with_port(reg, port, |p| {
        let (mut nb, mut np, mut nfree, mut ndead) = (0usize, 0usize, 0usize, 0usize);
        for (i, s) in p.slots.iter().enumerate() {
            let i = i as u32;
            match &s.item {
                Item::Free => {
                    nfree += 1;
                    if s.listed {
                        return Err(alloc::format!("{port:?}: free slot {i} is listed"));
                    }
                }
                Item::Packet(_) => {
                    np += 1;
                    if !s.listed {
                        return Err(alloc::format!("{port:?}: packet slot {i} is not listed"));
                    }
                }
                Item::Binding(b) => {
                    nb += 1;
                    if p.keys.as_ref().and_then(|m| m.get(&b.key)) != Some(&i) {
                        return Err(alloc::format!(
                            "{port:?}: binding {i} (key {}) is not in the key index",
                            b.key
                        ));
                    }
                    if !named.contains(&(b.obj, i)) {
                        return Err(alloc::format!(
                            "{port:?}: binding {i} of {:?} is not in the index",
                            b.obj
                        ));
                    }
                    if b.dead {
                        ndead += 1;
                        if s.listed {
                            return Err(alloc::format!("{port:?}: dead binding {i} is listed"));
                        }
                    }
                    // P1: listed exactly when ready
                    let ready = b.is_ready(signals_in(&sigs, b.obj));
                    if !b.edge && b.pending != 0 {
                        return Err(alloc::format!(
                            "{port:?}: level binding {i} (key {}) has pending bits",
                            b.key
                        ));
                    }
                    if ready != s.listed {
                        return Err(alloc::format!(
                            "{port:?}: binding {i} (key {}) ready {ready} but listed {}",
                            b.key,
                            s.listed
                        ));
                    }
                }
            }
        }
        if (nb, np) != (p.bindings, p.packets) || nfree + nb + np != p.slots.len() {
            return Err(alloc::format!(
                "{port:?}: counts say {} bindings and {} packets, the slots hold {nb} and {np} ({nfree} free of {})",
                p.bindings,
                p.packets,
                p.slots.len()
            ));
        }
        // the ready list: links both ways, the head and tail, the length
        let (mut cur, mut prev, mut n) = (p.head, NIL, 0usize);
        while cur != NIL {
            let Some(s) = p.slots.get(cur as usize) else {
                return Err(alloc::format!("{port:?}: the list names slot {cur}"));
            };
            if !s.listed || s.prev != prev {
                return Err(alloc::format!("{port:?}: slot {cur} is linked wrongly"));
            }
            n += 1;
            if n > p.slots.len() {
                return Err(alloc::format!("{port:?}: the list loops"));
            }
            prev = cur;
            cur = s.next;
        }
        if prev != p.tail || n != p.listed {
            return Err(alloc::format!(
                "{port:?}: the list has {n} slots, ends at {prev}; the port says {} and {}",
                p.listed,
                p.tail
            ));
        }
        if p.slots.iter().filter(|s| s.listed).count() != n {
            return Err(alloc::format!(
                "{port:?}: a slot is listed and not in the list"
            ));
        }
        // the dead chain and the free list
        let (mut cur, mut k, mut prev) = (p.dead, 0usize, NIL);
        while cur != NIL {
            match p.binding(cur) {
                Some(b) if b.dead => {}
                _ => return Err(alloc::format!("{port:?}: the dead chain names slot {cur}")),
            }
            k += 1;
            if k > ndead {
                return Err(alloc::format!("{port:?}: the dead chain is too long"));
            }
            // (the back links: each member is chained and names the one before it)
            let ok = p
                .slots
                .get(cur as usize)
                .is_some_and(|s| s.dchained && s.dprev == prev);
            if !ok {
                return Err(alloc::format!("{port:?}: the dead chain's back link at {cur}"));
            }
            prev = cur;
            cur = p.slots.get(cur as usize).map_or(NIL, |s| s.link);
        }
        if p.slots.iter().filter(|s| s.dchained).count() != k {
            return Err(alloc::format!("{port:?}: a slot is chained and not on the dead chain"));
        }
        if k != ndead {
            return Err(alloc::format!(
                "{port:?}: the dead chain has {k}, {ndead} are dead"
            ));
        }
        let (mut cur, mut k) = (p.free, 0usize);
        while cur != NIL {
            match p.slots.get(cur as usize) {
                Some(PortSlot {
                    item: Item::Free,
                    link,
                    ..
                }) => cur = *link,
                _ => return Err(alloc::format!("{port:?}: the free list names slot {cur}")),
            }
            k += 1;
            if k > nfree {
                return Err(alloc::format!("{port:?}: the free list is too long"));
            }
        }
        if k != nfree {
            return Err(alloc::format!(
                "{port:?}: the free list has {k}, {nfree} are free"
            ));
        }
        if p.keys.as_ref().map_or(0, |m| m.len()) != nb {
            return Err(alloc::format!(
                "{port:?}: the key index has {}, {nb} are bound",
                p.keys.as_ref().map_or(0, |m| m.len())
            ));
        }
        Ok(())
    })
    .unwrap_or(Ok(()))
}

/// The ready list of a port, oldest first: `(is a user packet, key)` (the test oracle's other half: `port_scan_ready`).
pub fn port_ready_list(reg: &Registry<KObj>, port: ObjId) -> Vec<(bool, u64)> {
    let mut out = Vec::new();
    with_port(reg, port, |p| {
        let mut cur = p.head;
        while let Some(s) = p.slots.get(cur as usize) {
            match &s.item {
                Item::Binding(b) => out.push((false, b.key)),
                Item::Packet(k) => out.push((true, k.key)),
                Item::Free => {}
            }
            cur = s.next;
            if out.len() > p.slots.len() {
                break;
            }
        }
    });
    out
}

/// The keys of the bindings of a port that are ready now, found by the scan of every binding (P1's definition; `port_ready_list` must name the same bindings).
pub fn port_scan_ready(reg: &Registry<KObj>, port: ObjId) -> Vec<u64> {
    let sigs = bound_signals(reg, port);
    with_port(reg, port, |p| scan_ready(&sigs, p).collect()).unwrap_or_default()
}

/// How many bindings and user packets a port holds (tests).
pub fn port_counts(reg: &Registry<KObj>, port: ObjId) -> (usize, usize) {
    with_port(reg, port, |p| (p.bindings, p.packets)).unwrap_or((0, 0))
}

/// The objects a port binds (empty for anything that is not a live port).
pub fn port_bound_objects(reg: &Registry<KObj>, port: ObjId) -> Vec<ObjId> {
    with_port(reg, port, |p| {
        p.slots
            .iter()
            .filter_map(|s| match &s.item {
                Item::Binding(b) => Some(b.obj),
                _ => None,
            })
            .collect()
    })
    .unwrap_or_default()
}

/// The signal words of the objects a port binds, read before the port is locked (no object is locked under another: OSP4), for the audit
/// and the scan.
fn bound_signals(
    reg: &Registry<KObj>,
    port: ObjId,
) -> alloc::collections::BTreeMap<ObjId, Option<Shown>> {
    port_bound_objects(reg, port)
        .into_iter()
        .map(|o| (o, reg.derived_shown(o)))
        .collect()
}

/// An object's signal word in a table `bound_signals` made.
fn signals_in(
    sigs: &alloc::collections::BTreeMap<ObjId, Option<Shown>>,
    obj: ObjId,
) -> Option<Shown> {
    sigs.get(&obj).copied().flatten()
}

/// The signal word of a live object (None if it is gone).
fn object_signals(reg: &Registry<KObj>, obj: ObjId) -> Option<u32> {
    // (a port's READABLE is its ready list's being non-empty, which every mutation keeps exact: `settle`'s cascade, P1)
    reg.derived_word(obj)
}

/// The fill `o` shows from its own state and its peer's (D32): a stream socket end's bytes a read can take now, `u32::MAX` when what is queued is all there will be or all the
/// peer can add ([`SockBuf::fill`]); 0 for everything else. Derived with [`signal_word`], so that a waiter's count is decided by the same state as the word.
fn fill_of(o: &KObj, peer: Option<&KObj>) -> u32 {
    match o {
        KObj::Socket(e) => {
            let ended = e.peer_closed || matches!(peer, Some(KObj::Socket(p)) if p.shut);
            u32::try_from(e.buf.fill(ended)).unwrap_or(u32::MAX)
        }
        _ => 0,
    }
}

/// The signal word `o` shows from its own state and its peer's (the derivation every signal is kept equal to: WOB1's stored word is this, and
/// `object_signals` evaluates it; a timer's is in its own body, OSP4). A port shows READABLE while its ready list is not empty.
fn signal_word(o: &KObj, peer: Option<&KObj>) -> u32 {
    match o {
        KObj::Event(e) => e.signals,
        KObj::Clock(c) => {
            if c.stepped {
                signals::STEPPED
            } else {
                0
            }
        }
        KObj::Job(j) => {
            if j.no_processes {
                signals::NO_PROCESSES
            } else {
                0
            }
        }
        KObj::Timer(t) => {
            if t.timer.signaled() {
                signals::SIGNALED
            } else {
                0
            }
        }
        KObj::Pressure(p) => match p.level {
            crate::pressure::Level::Normal => signals::PRESSURE_NORMAL,
            crate::pressure::Level::Low => signals::PRESSURE_LOW,
            crate::pressure::Level::Critical => signals::PRESSURE_CRITICAL,
        },
        KObj::ReadRequest(r) => {
            if r.done {
                signals::READABLE
            } else {
                0
            }
        }
        KObj::Vmo(_, f) => {
            if f & vmo_obj::NO_HOLDERS != 0 {
                signals::NO_HOLDERS
            } else {
                0
            }
        }
        KObj::Stream(_)
        | KObj::File(..)
        | KObj::Resource
        | KObj::Debug
        | KObj::Swap
        | KObj::Exception(_)
        | KObj::Pager(_) => 0,
        KObj::Interrupt(i) => {
            if i.fired {
                signals::INTERRUPT
            } else {
                0
            }
        }
        KObj::IoDomain(d) => {
            (if d.fault { signals::DEVICE_FAULT } else { 0 })
                | (if d.terminated { signals::TERMINATED } else { 0 })
        }
        KObj::Process(p) => {
            if p.terminated {
                signals::TERMINATED
            } else if p.stopped {
                signals::STOPPED
            } else if p.resumed {
                signals::RESUMED
            } else {
                0
            }
        }
        KObj::Thread(t) => {
            if t.terminated {
                signals::TERMINATED
            } else {
                (if t.suspended { signals::SUSPENDED } else { 0 })
                    | (if t.stopped_at_user {
                        signals::STOPPED_AT_USER
                    } else {
                        0
                    })
            }
        }
        KObj::Channel(c) => {
            let mut s = 0;
            // (NR8: READABLE and PEER_CLOSED count only what a read can take now, so a reader that waited on them is never answered SHOULD_WAIT. A message a
            // read holds (`held_msgs`) or has out (`lent_hold`) is not takeable; it comes back, or it is taken for good, and the settle of either says so)
            // (the user bits, whatever the peer: a set before a close is in the word the close's settle stores, K1-ORDER)
            s |= c.user;
            if c.takeable() > 0 {
                s |= signals::READABLE;
            }
            if c.peer_closed {
                // (while a message is takeable a woken reader takes it, so PEER_CLOSED stays up and does not flicker with every read of a draining end)
                if c.takeable() > 0 || (c.held_msgs == 0 && !c.lent_hold) {
                    s |= signals::PEER_CLOSED;
                }
            } else if let Some(KObj::Channel(p)) = peer {
                if p.writable() {
                    s |= signals::WRITABLE;
                }
            }
            s
        }
        KObj::Socket(e) => {
            let mut s = e.user;
            // (T410: the low-water mark. The stream has ended for this reader when the peer is gone or has shut its write side: what is queued is all there will be)
            let ended = e.peer_closed || matches!(peer, Some(KObj::Socket(p)) if p.shut);
            if e.buf.readable_with(ended) {
                s |= signals::READABLE;
            }
            // (NR8, IPK2: READABLE is what a read can take now: while a read holds the end's pages out another read is told SHOULD_WAIT, so the signal is down,
            // and PEER_CLOSED too when the pages out are all there is, until the commit or the abort settles the end again)
            if e.peer_closed {
                if !(e.buf.reading() && e.buf.queued() == 0) {
                    s |= signals::PEER_CLOSED;
                }
            } else if let Some(KObj::Socket(p)) = peer {
                // (IPK2: exactly "a write of `need` bytes would be taken whole": the peer's room, `SockBuf::writable`. OQ2: and not while a write that carried a handle
                // was refused for a full ring and no record has left it since: a plain write is not refused by the ring, but this end cannot tell which write comes next,
                // and the writer that was refused waits for exactly that, as it waits for room)
                if p.buf.writable() && !e.shut && !p.rights_held() {
                    s |= signals::WRITABLE;
                }
                if p.shut {
                    s |= signals::WRITE_CLOSED;
                }
            }
            // (SC3: this end's own write side is shut, by its WRITE or the peer's READ: a level every holder sees)
            if e.shut {
                s |= signals::WRITE_SHUT;
            }
            s
        }
        // (a port's word is its ready list's, under its second lock: `Object::q_word`)
        KObj::Port(_) | KObj::PortShell(_) => 0,
    }
}

/// The keys of the bindings of `p` that are ready now, found by looking at every binding: the definition of "ready" that the ready list is kept equal to (P1).
/// The test oracle, and the fallback for a port that has to look again.
fn scan_ready<'a>(
    sigs: &'a alloc::collections::BTreeMap<ObjId, Option<Shown>>,
    p: &'a PortObj,
) -> impl Iterator<Item = u64> + 'a {
    p.slots.iter().filter_map(move |s| match &s.item {
        Item::Binding(b) if b.is_ready(signals_in(sigs, b.obj)) => Some(b.key),
        _ => None,
    })
}

// --- sockets ---

fn socket_of(
    reg: &Registry<KObj>,
    table: &dyn Lookup,
    h: Handle,
    need: Rights,
) -> Result<ObjId, Status> {
    resolve(reg, table, h, Some(abi::info::kind::SOCKET), need).map(|r| r.id)
}

/// What a socket end holds of the kernel heap beside its pages (IPK2): the queue's map, made with the end and kept ([`SockBuf::floor_bytes`]).
pub const SOCKET_FLOOR_BYTES: u64 = SockBuf::floor_bytes();
/// What a socket end is charged with its object (IPK2): the reserve, one page ([`SOCKET_PAGE`]), and the queue's map. `Object::record_bytes` gives back the
/// map and every page the end owns by then.
pub const SOCKET_END_BYTES: u64 = PAGE_COST + SOCKET_FLOOR_BYTES;

/// One end of a new socket, with no peer yet, charged to `job` (the room was made: a frame of its own, KT13). Its data is made by the caller before any charge.
#[inline(never)]
fn new_socket_end(reg: &mut Kobjs, q: &mut Quota, data: &mut Pending) -> ObjId {
    let obj = socket_object(data);
    q.make(reg, obj)
}

/// The ring of rights records of one end (OQ2): the box that keeps it off the end's own size.
type Ring = crate::fbox::FBox<crate::sockbuf::RightsQ<Entry>>;

/// The object of a new end around the last data of `data` (a frame of its own: KT13).
#[inline(never)]
#[allow(clippy::expect_used)] // INVARIANT: `socket_create_in` filled `data` with `socket_data` (and returned on its failure) before the ends are made
fn socket_object(data: &mut Pending) -> KObj {
    let rights = data.rings.pop().expect("the end's data was made");
    KObj::Socket(SocketEnd {
        peer: None,
        buf: data.bufs.pop().expect("the end's data was made"),
        peer_closed: false,
        shut: false,
        user: 0,
        tail_hint: 0,
        rights,
    })
}

/// The data of the ends of a new pair, made before anything is charged (two lists, so that no end's data is moved as a whole: KT13).
struct Pending {
    bufs: Vec<SockBuf>,
    rings: Vec<Option<Ring>>,
}

/// The ring of rights records of a new end, for a pair made with RIGHTS, added to `out` (a frame of its own: KT13). NO_MEMORY when the heap has no room.
#[inline(never)]
fn socket_ring_into(out: &mut Pending, rights: bool) -> Result<(), Status> {
    let ring = if rights {
        let q = crate::sockbuf::RightsQ::new().map_err(|_| Status::NoMemory)?;
        Some(crate::fbox::FBox::try_new(q).map_err(|_| Status::NoMemory)?)
    } else {
        None
    };
    out.rings.push(ring);
    Ok(())
}

/// The data of one end made and added to `out` (a frame of its own: KT13): its queue's map and, for a pair made with RIGHTS, its ring of rights records. NO_MEMORY: the heap has
/// no room for the reserve, the queue's map or the ring.
#[inline(never)]
fn socket_data(out: &mut Pending, rights: bool) -> Result<(), Status> {
    // (the room was reserved by the caller: the pushes allocate nothing)
    out.bufs.push(SockBuf::new().map_err(|_| Status::NoMemory)?);
    socket_ring_into(out, rights)
}

/// A connected pair of socket endpoints with the default socket rights. Each end is made with its reserve page, charged to the maker with the object: the
/// pair is refused at its creation (QUOTA) when the job cannot pay for them.
pub fn socket_create_in(
    reg: &mut Kobjs,
    table: &mut HandleTable,
    q: &mut Quota,
) -> Result<(Handle, Handle), Status> {
    socket_create_flags_in(reg, table, q, false)
}

/// [`socket_create_in`] of a pair made **with `rights`** or without (`abi::socket_create_flags::RIGHTS`, OQ2, OD464): the two ends each hold a ring of
/// [`abi::limits::SOCKET_RIGHTS_MAX`] rights records, made with the end, and the maker is charged [`abi::limits::SOCKET_RIGHTS_BYTES`] more for each end **here**, at creation
/// (QUOTA, nothing made), and never later: a write that carries a handle allocates nothing and is never refused for the maker's quota.
#[allow(clippy::arithmetic_side_effects, clippy::expect_used)] // INVARIANT: live is below MAX_OBJECTS, so + 2 cannot overflow
pub fn socket_create_flags_in(
    reg: &mut Kobjs,
    table: &mut HandleTable,
    q: &mut Quota,
    rights: bool,
) -> Result<(Handle, Handle), Status> {
    create_room(reg, table, 2)?;
    // (the heap's first, nothing charged yet: a refusal here is NO_MEMORY and leaves nothing to give back)
    // (the two ends' data waits in a list of its own: the frame stays small, KT13)
    let mut data = Pending {
        bufs: Vec::new(),
        rings: Vec::new(),
    };
    data.bufs
        .try_reserve_exact(2)
        .map_err(|_| Status::NoMemory)?;
    data.rings
        .try_reserve_exact(2)
        .map_err(|_| Status::NoMemory)?;
    socket_data(&mut data, rights)?;
    socket_data(&mut data, rights)?;
    let each = SOCKET_END_BYTES
        + if rights {
            abi::limits::SOCKET_RIGHTS_BYTES
        } else {
            0
        };
    q.objects_with(reg, 2, each, abi::deny::SOCKET)?;
    let a = new_socket_end(reg, q, &mut data);
    let b = new_socket_end(reg, q, &mut data);
    socket_join(reg, table, (a, b))
}

/// The two new ends joined, their words settled in one take, and a handle of each in the table (the room was made: a frame of its own, KT13).
#[inline(never)]
#[allow(clippy::expect_used)] // INVARIANT: `create_room` made room for both handles before the ends were made
fn socket_join(
    reg: &mut Kobjs,
    table: &mut HandleTable,
    (a, b): (ObjId, ObjId),
) -> Result<(Handle, Handle), Status> {
    // (the two ends joined and their words settled in one take)
    reg.with_pair_settled(a, Some(b), |_, x, y| {
        if let (Some(KObj::Socket(x)), Some(KObj::Socket(y))) =
            (x.obj.as_mut(), y.and_then(|y| y.obj.as_mut()))
        {
            x.peer = Some(b);
            y.peer = Some(a);
        }
        Settled {
            out: (),
            changed: true,
            asserted: 0,
            arrived: None,
        }
    });
    let ha = table
        .insert(reg, a, Rights::SOCKET)
        .expect("room was checked");
    let hb = table
        .insert(reg, b, Rights::SOCKET)
        .expect("room was checked");
    Ok((ha, hb))
}

/// The socket end `h` names, with `need` (BAD_HANDLE, WRONG_TYPE, ACCESS_DENIED): the checks of the vectored calls before their record is read.
pub fn socket_check(
    reg: &Registry<KObj>,
    table: &dyn Lookup,
    h: Handle,
    need: Rights,
) -> Result<(), Status> {
    socket_of(reg, table, h, need).map(|_| ())
}

/// The checks of `socket_write` that come before the source memory is touched: handle, type, rights, flags, size.
pub fn socket_write_check(
    reg: &Registry<KObj>,
    table: &dyn Lookup,
    h: Handle,
    len: usize,
    flags: u64,
) -> Result<(), Status> {
    socket_of(reg, table, h, Rights::WRITE)?;
    socket_write_args(len, flags)
}

/// The argument checks of a socket write, after the handle's: unknown flag bits (INVALID_ARGS), the length (TOO_BIG above `SOCKET_IO_MAX`) and, with ATOMIC, more
/// than `PIPE_BUF` (INVALID_ARGS).
pub fn socket_write_args(len: usize, flags: u64) -> Result<(), Status> {
    if flags & !abi::socket_write_flags::ALL != 0 {
        return Err(Status::InvalidArgs);
    }
    if len > SOCKET_IO_MAX {
        return Err(Status::TooBig);
    }
    if flags & abi::socket_write_flags::ATOMIC != 0 && len > abi::limits::PIPE_BUF {
        return Err(Status::InvalidArgs);
    }
    Ok(())
}

/// Where the bytes of a socket write come from, copied piece by piece with no lock held (IPK2): the write's bytes `[at, at + n)` appended to `out` (which has
/// room), or false when the copy failed (a bad pointer, a page a pager owes: nothing was written, the full path reports it).
pub trait WriteFill {
    fn fill(&mut self, at: usize, n: usize, out: &mut Vec<u8>) -> bool;
}

/// A write's bytes that are in the kernel's memory already.
pub struct SliceFill<'a>(pub &'a [u8]);

impl WriteFill for SliceFill<'_> {
    fn fill(&mut self, at: usize, n: usize, out: &mut Vec<u8>) -> bool {
        match self.0.get(at..at.saturating_add(n)) {
            Some(part) => {
                out.extend_from_slice(part);
                true
            }
            None => false,
        }
    }
}

/// `socket_write(h, bytes, len, flags)` (IPK2): the write's bytes are staged before any lock (a few bytes in the kernel's slab, more in pages, each a block of the
/// heap), then queued in one take of the two ends' locks, then what was not used is freed. How many bytes went (a short write when the room, the maker's charge or
/// the heap ran out, never fewer than one: an empty end always takes a write, its reserve). The errors, in order: BAD_HANDLE, WRONG_TYPE, ACCESS_DENIED,
/// INVALID_ARGS, TOO_BIG, BAD_STATE (this end shut), PEER_CLOSED, SHOULD_WAIT (the end holds unread bytes and has no room; or its reserve is another writer's),
/// NO_MEMORY (the heap has no page and the end has no reserve free to take it). `Full` (a hot call, `View::own` false) when the queue's map has no room made
/// or the copy failed: the full path writes. A frame of its own (KT13).
#[inline(never)]
pub(crate) fn socket_write_flow(
    v: &mut View<'_, KObj>,
    table: &dyn Lookup,
    h: Handle,
    (len, flags): (usize, u64),
    fill: &mut dyn WriteFill,
    jobs: &mut dyn JobsAt,
) -> Result<usize, HotError> {
    let mut hint = 0;
    let route = match socket_route(v.cells(), table, h, len, flags, &mut hint) {
        // (BAD_STATE and PEER_CLOSED come after the source is looked at, SYSCALLS.md: the full path copies first and answers in that order)
        Err(Status::BadState | Status::PeerClosed) if !v.may_grow() => {
            return Err(HotError::Full(Full::Refused))
        }
        r => r?,
    };
    socket_write_routed(v, jobs, &SockRoute::plain(route), (hint, len, flags), fill)
}

/// A socket write's route (the two ends and the one the bytes go to) and, for a write that carries a handle (OQ2), the entry that is to be queued as a rights record in
/// the same take as the bytes: `carry` is `Some` from the detach of the handle until the take that queues it, and stays `Some` if the call is refused (the caller puts the
/// entry back in the table). A plain write's is `None` throughout.
pub(crate) struct SockRoute {
    pair: PairTo,
    carry: core::cell::Cell<Option<Entry>>,
}

impl SockRoute {
    /// A route that carries nothing.
    pub(crate) fn plain(pair: PairTo) -> SockRoute {
        SockRoute {
            pair,
            carry: core::cell::Cell::new(None),
        }
    }
}

impl core::ops::Deref for SockRoute {
    type Target = PairTo;
    fn deref(&self) -> &PairTo {
        &self.pair
    }
}

/// `socket_write_flow` after the route: the bytes staged and queued (a frame of its own: KT13).
#[inline(never)]
fn socket_write_routed(
    v: &mut View<'_, KObj>,
    jobs: &mut dyn JobsAt,
    route: &SockRoute,
    (hint, len, flags): (usize, usize, u64),
    fill: &mut dyn WriteFill,
) -> Result<usize, HotError> {
    if len == 0 {
        return Ok(0);
    }
    let atomic = flags & abi::socket_write_flags::ATOMIC != 0;
    if len <= SMALL {
        socket_write_small(v, jobs, (route, hint), (len, atomic), fill)
    } else {
        socket_write_pages(v, jobs, (route, hint), (len, atomic), fill)
    }
}

/// A write of up to `SMALL` bytes: staged in the kernel's slab (a `Vec`), the end's reserve takes it when it is free; when the end has none and the charge allows a
/// page, the call is made again with a page staged here, before any lock (a frame of its own: KT13).
#[inline(never)]
fn socket_write_small(
    v: &mut View<'_, KObj>,
    jobs: &mut dyn JobsAt,
    (route, hint): (&SockRoute, usize),
    (len, atomic): (usize, bool),
    fill: &mut dyn WriteFill,
) -> Result<usize, HotError> {
    let mut small: Vec<u8> = Vec::new();
    if small.try_reserve_exact(len).is_err() {
        // (the heap has not a slab for the bytes: the end's reserve takes them, claimed and filled with no allocation)
        return socket_write_reserve(v, jobs, route, (len, atomic), fill);
    }
    if !fill.fill(0, len, &mut small) {
        return Err(HotError::Full(Full::Refused));
    }
    match socket_append(v, jobs, route, Payload::Bytes(&small), (atomic, false)) {
        Err(HotError::Full(Full::SocketPage)) => {
            match socket_write_one_page(v, jobs, route, (&small, atomic, hint)) {
                // (no heap for the page: the reserve if it is free again, else the refusal a heap-less write has: a wait with bytes unread)
                Err(HotError::Status(Status::NoMemory)) => {
                    socket_write_reserve(v, jobs, route, (len, atomic), fill)
                }
                r => r,
            }
        }
        r => r,
    }
}

/// The small write again with a page of its own (the end had no reserve free and the charge allows a page): made here, before any lock (a frame of its own: KT13).
#[inline(never)]
fn socket_write_one_page(
    v: &mut View<'_, KObj>,
    jobs: &mut dyn JobsAt,
    route: &SockRoute,
    (bytes, atomic, hint): (&[u8], bool, usize),
) -> Result<usize, HotError> {
    // (the bytes the tail will take are the head, as the writer last saw the tail: the page then holds the rest and is linked whole. A tail that is not as seen is
    // `SocketTail`, and the write is made again with the page holding every byte, as it was before T409)
    let at = if hint > 0 && hint < bytes.len() {
        hint
    } else {
        0
    };
    match socket_write_page_of(v, jobs, route, bytes.split_at(at), atomic) {
        Err(HotError::Full(Full::SocketTail)) => {
            socket_write_page_of(v, jobs, route, bytes.split_at(0), atomic)
        }
        r => r,
    }
}

/// One page holding `rest`, appended with `head` (the write's first bytes, which the tail takes) before it (a frame of its own: KT13).
#[inline(never)]
fn socket_write_page_of(
    v: &mut View<'_, KObj>,
    jobs: &mut dyn JobsAt,
    route: &SockRoute,
    (head, rest): (&[u8], &[u8]),
    atomic: bool,
) -> Result<usize, HotError> {
    let mut pages = Stage::try_with_room(2).map_err(|_| Status::NoMemory)?;
    pages.push(Page::from_slice(rest).map_err(|_| Status::NoMemory)?);
    let r = socket_append(
        v,
        jobs,
        route,
        Payload::Pages {
            pages: &mut pages,
            len: head.len().saturating_add(rest.len()),
            reserve: false,
            head,
        },
        (atomic, false),
    );
    drop(pages);
    r
}

/// The pages of a write bigger than `SMALL`: staged, one page's copy at a time, with no lock held; the heap running out stops it (a short write, or none: the
/// reserve is claimed and the first `PAGE` bytes are copied into it). The write is staged for the tail page as its writer last saw it (`hint`: its free bytes are
/// the head, the pages after them are linked whole, T409); a tail that is not as seen is `SocketTail` and the write is staged again with no head.
#[inline(never)]
fn socket_write_pages(
    v: &mut View<'_, KObj>,
    jobs: &mut dyn JobsAt,
    (route, hint): (&SockRoute, usize),
    (len, atomic): (usize, bool),
    fill: &mut dyn WriteFill,
) -> Result<usize, HotError> {
    match socket_write_staged(v, jobs, route, (len, atomic), (fill, hint)) {
        // (the tail is not as seen: the same write with no head, which any tail takes)
        Err(HotError::Full(Full::SocketTail)) => {
            socket_write_staged(v, jobs, route, (len, atomic), (fill, 0))
        }
        r => r,
    }
}

/// One staging and append of [`socket_write_pages`]: `Full(SocketTail)` when the end's tail was not the `hint`'s (a frame of its own: KT13).
#[inline(never)]
fn socket_write_staged(
    v: &mut View<'_, KObj>,
    jobs: &mut dyn JobsAt,
    route: &SockRoute,
    (len, atomic): (usize, bool),
    (fill, hint): (&mut dyn WriteFill, usize),
) -> Result<usize, HotError> {
    let mut staged = Staged {
        pages: Stage::new(),
        head: Vec::new(),
        bytes: 0,
        short: false,
    };
    socket_stage_pages(len, fill, &mut staged, hint)?;
    if staged.bytes == 0 {
        // (the heap has no page: the end's reserve takes what it can, claimed here and filled with no lock held)
        return socket_write_reserve(v, jobs, route, (len, atomic), fill);
    }
    let r = socket_append(
        v,
        jobs,
        route,
        Payload::Pages {
            pages: &mut staged.pages,
            len: staged.bytes,
            reserve: false,
            head: &staged.head,
        },
        (atomic, staged.short),
    );
    drop(staged);
    r
}

/// The pages a write staged before any lock, the bytes they hold of the write (the head's too), and whether staging stopped short for the heap. With a `head`, the
/// write's first bytes are in it and the pages hold the rest, from byte `head.len()` (`Payload::Pages::head`).
struct Staged {
    pages: Stage,
    head: Vec<u8>,
    bytes: usize,
    short: bool,
}

/// Stage the pages of a write of `len` bytes into `out`, one page's copy at a time (a frame of its own: KT13). `hint` is the free bytes the writer last saw in the
/// tail page of the queue it writes: when it is below `len`, the bytes before it are staged apart (the head, which the tail takes) and every page holds the next
/// `PAGE` bytes, so that none is linked with a dead head. `Err`: the copy failed (the full path reports it).
#[inline(never)]
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: len <= SOCKET_IO_MAX (checked by `socket_route`), so the page counts and offsets are at most 17 pages
fn socket_stage_pages(
    len: usize,
    fill: &mut dyn WriteFill,
    out: &mut Staged,
    hint: usize,
) -> Result<(), HotError> {
    let mut h = 0;
    if hint > 0 && hint < len {
        // (the head: a block of its own of the heap's slab; the heap having none, the write is staged with no head)
        let mut head: Vec<u8> = Vec::new();
        if head.try_reserve_exact(hint).is_ok() {
            if !fill.fill(0, hint, &mut head) {
                return Err(HotError::Full(Full::Refused));
            }
            out.head = head;
            h = hint;
        }
    }
    let want = (len - h).div_ceil(PAGE);
    // (room for the pages and for one more: the block an unclaimed reserve is replaced by goes in the list too)
    match Stage::try_with_room(want + 1) {
        Ok(p) => out.pages = p,
        Err(_) => {
            out.short = true;
            out.head = Vec::new();
            return Ok(());
        }
    }
    let mut n_pages = 0usize;
    while n_pages < want {
        let at = h + n_pages * PAGE;
        let n = (len - at).min(PAGE);
        let Ok(mut pg) = Page::new() else {
            out.short = true;
            break;
        };
        if !fill.fill(at, n, pg.block_mut()) {
            return Err(HotError::Full(Full::Refused));
        }
        out.pages.push(pg);
        n_pages += 1;
        out.bytes = if n_pages == want {
            len
        } else {
            h + n_pages * PAGE
        };
    }
    if n_pages == 0 {
        // (no page staged: a head alone is no write, the reserve takes what it can)
        out.head = Vec::new();
    }
    Ok(())
}

/// A write with no page to stage: the end's reserve claimed, filled with up to `PAGE` bytes with no lock held, and linked (OD440: a write of up to `PIPE_BUF`
/// bytes to an empty socket takes the heap's last word). It never waits with the claim: a copy that fails gives the reserve back.
#[inline(never)]
fn socket_write_reserve(
    v: &mut View<'_, KObj>,
    jobs: &mut dyn JobsAt,
    route: &SockRoute,
    (len, atomic): (usize, bool),
    fill: &mut dyn WriteFill,
) -> Result<usize, HotError> {
    let Some(mut page) = socket_claim_reserve(v, route)? else {
        return Err(Status::ShouldWait.into());
    };
    let n = len.min(PAGE);
    page.reset_for_fill();
    if !fill.fill(0, n, page.block_mut()) {
        socket_return_reserve(v, route, page);
        return Err(HotError::Full(Full::Refused));
    }
    // (one page in the stage itself: no allocation for the list of the claimed reserve)
    let mut pages = Stage::one(page);
    let r = socket_append(
        v,
        jobs,
        route,
        Payload::Pages {
            pages: &mut pages,
            len: n,
            reserve: true,
            head: &[],
        },
        (atomic, true),
    );
    drop(pages);
    r
}

/// `socket_write`'s checks before its append (the end and its state in one take): the end with WRITE (BAD_HANDLE, WRONG_TYPE, ACCESS_DENIED), the flags and
/// size (INVALID_ARGS, TOO_BIG), this end not shut (BAD_STATE) and its peer there (PEER_CLOSED). The route from this end to its peer; `hint` is set to the free bytes this end last saw in
/// the tail page of its peer's queue (`SocketEnd::tail_hint`).
#[inline(never)]
pub(crate) fn socket_route(
    cells: &dyn SlotCells<KObj>,
    table: &dyn Lookup,
    h: Handle,
    len: usize,
    flags: u64,
    hint: &mut usize,
) -> Result<PairTo, Status> {
    let (me, st) = resolve_in(
        cells,
        table,
        h,
        Some(abi::info::kind::SOCKET),
        Rights::WRITE,
        |o, _| match o {
            KObj::Socket(s) => (s.shut, s.peer_closed, s.peer, s.tail_hint),
            _ => (false, true, None, 0),
        },
    )?;
    let me = me.id;
    socket_write_args(len, flags)?;
    let peer = match st {
        (true, _, _, _) => return Err(Status::BadState),
        (false, false, Some(peer), tail) => {
            *hint = tail as usize;
            peer
        }
        _ => return Err(Status::PeerClosed),
    };
    Ok(PairTo::new(me, peer))
}

/// Tell the writer end `writer` (the peer of `reader`) where the tail of `reader`'s queue is (`SocketEnd::tail_hint`, T409), in the take of the pair's locks that
/// changed the queue: a write, or the claim, the commit or the abort of a read. The writer's next write of many bytes is staged for it.
fn tell_tail(reader: &SocketEnd, writer: Option<&mut crate::object::Slot<KObj>>) {
    if let Some(KObj::Socket(w)) = writer.and_then(|w| w.obj.as_mut()) {
        w.tail_hint = u32::try_from(reader.buf.tail_free()).unwrap_or(0);
    }
}

/// What a socket write's page-making asks of the end under its lock: charge a page to the end's maker, give pages back.
struct PageCharge<'a> {
    job: Option<JobId>,
    jobs: &'a mut dyn JobsAt,
}

impl crate::sockbuf::Charger for PageCharge<'_> {
    fn charge(&mut self) -> bool {
        match self.job {
            None => true,
            Some(j) => self
                .jobs
                .at(|jl| jl.charge(j, Resource::KernelBytes, PAGE_COST))
                .is_ok(),
        }
    }
    fn credit(&mut self, pages: usize) {
        if let Some(j) = self.job {
            self.jobs.at(|jl| {
                jl.credit(
                    j,
                    Resource::KernelBytes,
                    (pages as u64).saturating_mul(PAGE_COST),
                )
            });
        }
    }
}

/// `socket_write`'s append of `payload` (staged by the caller, before any lock) to the receiving end's queue, charged to the end's maker's job, and the pair
/// settled, in **one take** of the two ends' locks. How much went, and why not more is the end's own flags' business (`SockBuf::write`). The pages the
/// write did not use stay in the payload's list, for the caller to drop after the locks. `Full(SocketRoom)`: the queue's map has no room made and a hot call
/// does not make it; `Full(SocketPage)`: a small write needs a page of its own (the caller stages one).
#[inline(never)]
pub(crate) fn socket_append(
    v: &mut View<'_, KObj>,
    jobs: &mut dyn JobsAt,
    route: &SockRoute,
    payload: Payload<'_>,
    (atomic, short): (bool, bool),
) -> Result<usize, HotError> {
    let peer = route.to();
    let mut payload = Some(payload);
    // (the entry of a write that carries a handle: queued in the take that queues the bytes, or still the caller's after it)
    let mut carry = route.carry.take();
    let r = v
        .with_pair_settled(peer, Some(route.from()), |cx, ps, y| {
            socket_append_take(cx, ps, y, &mut payload, jobs, ((atomic, short), &mut carry))
        })
        .unwrap_or(Err(Status::PeerClosed.into()));
    route.carry.set(carry);
    r
}

/// `socket_append`'s take, both ends locked (a frame of its own: KT13). The writer's own end is `y`: a write that was refused or took nothing changes the
/// peer's WRITABLE only through the flags. A write that **carries a handle** (`carry`, OQ2, OD464) queues at least one byte and a rights record of the entry at the
/// position of the first byte, in this one take, or nothing: the ring is looked at first (a pair made without RIGHTS is NOT_SUPPORTED, a full ring is SHOULD_WAIT with
/// nothing queued and the refusal remembered, so the writer's WRITABLE is low until a record leaves), the bytes are written, and the record pushed with the entry's
/// reference counted in flight **before** it is shaded (IF1, SW1: the order `put_message` has). A refused write leaves `carry` as it was.
#[inline(never)]
fn socket_append_take(
    cx: &crate::observe::SettleCx<'_, KObj>,
    ps: &mut crate::object::Slot<KObj>,
    y: Option<&mut crate::object::Slot<KObj>>,
    payload: &mut Option<Payload<'_>>,
    jobs: &mut dyn JobsAt,
    ((atomic, short), carry): ((bool, bool), &mut Option<Entry>),
) -> Settled<Result<usize, HotError>> {
    let job = ps.job();
    let Some(KObj::Socket(p)) = ps.obj.as_mut() else {
        return refused(Err(Status::PeerClosed.into()));
    };
    let Some(mut payload) = payload.take() else {
        return refused(Err(Status::BadState.into()));
    };
    // (a refusal before the queue's write gives back the reserve the write claimed, as the queue's write does: `SockBuf::give_back`)
    // (the writer shut its write side after the call's own check: a byte queued now would come after the end of the stream its reader was told)
    // (the negative control `fault-socket-write-shut-unchecked`: no look in this take, so a write that passed the call's own check before the shutdown queues its byte after it)
    if !cfg!(feature = "fault-socket-write-shut-unchecked")
        && matches!(y.as_ref().and_then(|y| y.obj.as_ref()), Some(KObj::Socket(w)) if w.shut)
    {
        return refused_back(p, &mut payload, Status::BadState, false);
    }
    if carry.is_some() {
        if let Some((st, changed)) = ring_gate(p) {
            return refused_back(p, &mut payload, st, changed);
        }
    }
    // (the position of the write's first byte in the reader's stream)
    let pos = p.buf.written();
    let (r, changed) = append_write(cx, p, payload, (job, jobs), (atomic, short));
    // (the writer is told where the tail is now, so that its next write is staged for it, T409)
    tell_tail(p, y);
    match r {
        Ok(n) => appended(cx, p, carry, (pos, n)),
        Err(e) => append_refused(e, changed),
    }
}

/// The queue's write of `payload` (a frame of its own: KT13): the answer, and whether the end's room changed anyway (a write that holds the claimed reserve changes it by giving it
/// back, whatever the answer; a refusal that set a flag).
#[inline(never)]
fn append_write(
    cx: &crate::observe::SettleCx<'_, KObj>,
    p: &mut SocketEnd,
    payload: Payload<'_>,
    (job, jobs): (Option<JobId>, &mut dyn JobsAt),
    (atomic, short): (bool, bool),
) -> (Result<usize, WriteErr>, bool) {
    let before = p.buf.flags();
    let own = matches!(&payload, Payload::Pages { reserve: true, .. });
    let mut pay = PageCharge { job, jobs };
    let mut wcx = WriteCx {
        atomic,
        short,
        may_grow: cx.may_grow,
        pay: &mut pay,
    };
    let r = p.buf.write(payload, &mut wcx);
    (r, own || before != p.buf.flags())
}

/// The answer of a write the queue refused (a frame of its own: KT13).
#[inline(never)]
fn append_refused(e: WriteErr, changed: bool) -> Settled<Result<usize, HotError>> {
    let err = match e {
        WriteErr::ShouldWait => HotError::Status(Status::ShouldWait),
        WriteErr::NeedPage => HotError::Full(Full::SocketPage),
        WriteErr::Restage => HotError::Full(Full::SocketTail),
        WriteErr::Full => HotError::Full(Full::SocketRoom),
        WriteErr::NoMemory => HotError::Status(Status::NoMemory),
    };
    Settled {
        out: Err(err),
        changed,
        asserted: 0,
        arrived: None,
    }
}

/// The answer of a write that queued `n` bytes from `pos`: its rights record queued with them if it carries a handle (a frame of its own: KT13).
#[inline(never)]
fn appended(
    cx: &crate::observe::SettleCx<'_, KObj>,
    p: &mut SocketEnd,
    carry: &mut Option<Entry>,
    (pos, n): (u64, usize),
) -> Settled<Result<usize, HotError>> {
    if n > 0 {
        queue_rights(cx, p, carry, (pos, n));
    }
    Settled {
        out: Ok(n),
        changed: true,
        // (WOB3: a write that arrives asserts READABLE of the peer's end, whether or not it was up)
        asserted: signals::READABLE,
        arrived: None,
    }
}

/// Whether a write that carries a handle is refused by the end `p`'s ring before it writes (the end's lock held): NOT_SUPPORTED for an end made without RIGHTS, SHOULD_WAIT for a
/// full ring, which is remembered (so the writer's WRITABLE falls: it changed). `None` when there is room. A frame of its own (KT13).
#[inline(never)]
fn ring_gate(p: &mut SocketEnd) -> Option<(Status, bool)> {
    match p.rights.as_mut() {
        None => Some((Status::NotSupported, false)),
        Some(q) if q.is_full() => {
            q.note_refused();
            Some((Status::ShouldWait, true))
        }
        Some(_) => None,
    }
}

/// A write refused before the queue's write: the answer, with the claimed reserve given back (`changed` when it was, or when the refusal set a flag). A frame of its own (KT13).
#[inline(never)]
fn refused_back(
    p: &mut SocketEnd,
    payload: &mut Payload<'_>,
    st: Status,
    changed: bool,
) -> Settled<Result<usize, HotError>> {
    let gave = p.buf.give_back(payload);
    Settled {
        out: Err(st.into()),
        changed: changed || gave,
        asserted: 0,
        arrived: None,
    }
}

/// A write's rights record, queued after its `n` bytes from stream position `pos` (the end's lock held; the ring had room when the take began, and nothing else queues
/// in it): the entry's reference is counted in flight, then shaded (SW1: a pass that has traced this end already still reaches the object; the sender's table no longer
/// holds it). A frame of its own (KT13).
#[inline(never)]
fn queue_rights(
    cx: &crate::observe::SettleCx<'_, KObj>,
    p: &mut SocketEnd,
    carry: &mut Option<Entry>,
    (pos, n): (u64, usize),
) {
    let (Some(e), Some(q)) = (carry.take(), p.rights.as_mut()) else {
        return;
    };
    let span = u32::try_from(n).unwrap_or(u32::MAX);
    match q.push(pos, span, e) {
        Ok(()) => {
            cx.shared.infl_in(e.obj);
            cx.shared.shade(e.obj);
        }
        // (not reached: the ring had room under this lock; the entry stays the caller's)
        Err(e) => {
            debug_assert!(false, "the ring had room");
            *carry = Some(e);
        }
    }
}

/// Claim the receiving end's reserve for a write that has no page to stage (`SockBuf::claim_reserve`): `Some(page)` claimed, `None` when it is not free.
fn socket_claim_reserve(v: &mut View<'_, KObj>, route: &PairTo) -> Result<Option<Page>, HotError> {
    v.with_pair_settled(route.to(), Some(route.from()), |cx, ps, _| {
        let Some(KObj::Socket(p)) = ps.obj.as_mut() else {
            return refused(Err(Status::PeerClosed.into()));
        };
        let before = p.buf.flags();
        match p.buf.claim_reserve(cx.may_grow) {
            Ok(Some(page)) => Settled {
                out: Ok(Some(page)),
                // (the reserve is the writer's: the end's room changes)
                changed: true,
                asserted: 0,
                arrived: None,
            },
            // (it is not free: the end holds bytes or another writer has it, so a read or that writer's end will make room. Decided here, in this take, and
            // remembered as a refused charge is, so the writer's WRITABLE is low until then)
            Ok(None) => {
                p.buf.note_short();
                Settled {
                    out: Err(Status::ShouldWait.into()),
                    changed: before != p.buf.flags(),
                    asserted: 0,
                    arrived: None,
                }
            }
            Err(WriteErr::Full) => refused(Err(HotError::Full(Full::SocketRoom))),
            Err(e) => Settled {
                out: Err(if e == WriteErr::ShouldWait {
                    Status::ShouldWait.into()
                } else {
                    Status::NoMemory.into()
                }),
                changed: before != p.buf.flags(),
                asserted: 0,
                arrived: None,
            },
        }
    })
    .unwrap_or(Err(Status::PeerClosed.into()))
}

/// A claimed reserve given back unused (a copy that failed).
fn socket_return_reserve(v: &mut View<'_, KObj>, route: &PairTo, page: Page) {
    let mut page = Some(page);
    v.with_pair_settled(route.to(), Some(route.from()), |_, ps, _| {
        if let (Some(KObj::Socket(p)), Some(pg)) = (ps.obj.as_mut(), page.take()) {
            p.buf.return_reserve(pg);
        }
        Settled {
            out: (),
            changed: true,
            asserted: 0,
            arrived: None,
        }
    });
}

/// Append `data` to the peer's queue (the registry's own view: it may make the map's room under the lock): how many bytes went. See [`socket_write_flow`].
pub fn socket_write_in(
    reg: &mut Kobjs,
    table: &dyn Lookup,
    h: Handle,
    data: &[u8],
    flags: u64,
    jobs: &mut dyn JobsAt,
) -> Result<usize, Status> {
    socket_write_flow(
        &mut reg.view(),
        table,
        h,
        (data.len(), flags),
        &mut SliceFill(data),
        jobs,
    )
    .map_err(HotError::own)
}

/// The checks of a `socket_writev` that carries a handle, after the socket's own and the joined length's (OQ2, SYSCALLS.md `socket_writev`): the carried handle names something
/// (BAD_HANDLE) and has TRANSFER (ACCESS_DENIED), then the pair was made with RIGHTS (NOT_SUPPORTED). Nothing changes.
pub fn socket_rights_check(
    reg: &Registry<KObj>,
    table: &dyn Lookup,
    h: Handle,
    carried: Handle,
) -> Result<(), Status> {
    let me = socket_of(reg, table, h, Rights::WRITE)?;
    table.check_transferable(carried)?;
    match socket_in(&**reg.cells(), me, |s| s.rights.is_some()) {
        Some(true) => Ok(()),
        Some(false) => Err(Status::NotSupported),
        None => Err(Status::BadHandle),
    }
}

/// `socket_writev` of `data` that carries the handle `carried` of `table` (OQ2, OD464): [`socket_write_in`]'s write, with a rights record of the handle queued at the position
/// of its first byte in the same take of the pair's locks, or nothing. The handle leaves `table` only when the write succeeded (`detach_for_transfer`, as `channel_write`'s
/// handles do, undone by `restore_transfer` on any refusal); a socket may be sent through itself. The errors are the write's after [`socket_rights_check`]'s: BAD_STATE (this end
/// shut), PEER_CLOSED, SHOULD_WAIT (the ring is full, or the write's own room), NO_MEMORY. `data` must not be empty (INVALID_ARGS, checked by the caller).
pub fn socket_write_rights_in(
    reg: &mut Kobjs,
    table: &mut HandleTable,
    (h, carried): (Handle, Handle),
    (data, flags): (&[u8], u64),
    jobs: &mut dyn JobsAt,
) -> Result<usize, Status> {
    socket_rights_check(reg, &*table, h, carried)?;
    let mut v = reg.view();
    let mut hint = 0;
    let pair = socket_route(v.cells(), &*table, h, data.len(), flags, &mut hint)?;
    socket_write_carrying(&mut v, table, (pair, hint), carried, (data, flags), jobs)
        .map_err(HotError::own)
}

/// [`socket_write_rights_in`] after the route: the handle detached, the write, the handle freed or put back (a frame of its own: KT13).
#[inline(never)]
#[allow(clippy::expect_used)] // INVARIANT: the handle was found live and transferable by `socket_rights_check` under the same `HT`, which the caller holds
fn socket_write_carrying(
    v: &mut View<'_, KObj>,
    table: &mut HandleTable,
    (pair, hint): (PairTo, usize),
    carried: Handle,
    (data, flags): (&[u8], u64),
    jobs: &mut dyn JobsAt,
) -> Result<usize, HotError> {
    let entry = table.detach_for_transfer(v, carried).expect("validated");
    v.shared().debug_assert_not_white(entry.obj);
    let route = SockRoute {
        pair,
        carry: core::cell::Cell::new(Some(entry)),
    };
    let r = socket_write_routed(
        v,
        jobs,
        &route,
        (hint, data.len(), flags),
        &mut SliceFill(data),
    );
    carried_settle(v, table, (carried, entry), (route.carry.take(), r.is_ok()));
    r
}

/// The carried handle of a write, once the write is over: gone from the table when its record was queued (`back` is `None` and the write went), put back as it was when the
/// write was refused (a write that took no record is not reached: `queue_rights` found room under the lock). A frame of its own (KT13).
#[inline(never)]
fn carried_settle(
    v: &mut View<'_, KObj>,
    table: &mut HandleTable,
    (carried, entry): (Handle, Entry),
    (back, went): (Option<Entry>, bool),
) {
    match back {
        None if went => table.finish_transfer(v, carried, entry.obj),
        back => table.restore_transfer(carried, back.unwrap_or(entry)),
    }
}

/// A write's bytes' place when the heap has no slab for them (IPK2 follow-up, OD440): the receiving end's reserve page, claimed, for the caller to copy the bytes
/// into straight from user memory (no allocation), then [`socket_reserve_commit`] or [`socket_reserve_return`]: the reserve is the writer's until one of them.
pub struct ReserveWrite {
    route: SockRoute,
    pages: Stage,
    len: usize,
    atomic: bool,
}

impl ReserveWrite {
    /// The page's block, to append the write's `len` bytes to (it is empty).
    pub fn block_mut(&mut self) -> Option<&mut Vec<u8>> {
        self.pages.head_block_mut()
    }
}

/// The first step of a write of up to `PIPE_BUF` bytes that the heap cannot stage: the same checks as `socket_write_check` and the route (BAD_HANDLE ... PEER_CLOSED),
/// and the peer's reserve claimed (SHOULD_WAIT when it is not free: the end holds unread bytes or another writer has it).
/// The caller's `slot` is where the claim is made, and where it stays until committed or returned (a page is 256 bytes: the frames of the calls stay small, KT13).
#[inline(never)]
pub fn socket_reserve_claim(
    reg: &mut Kobjs,
    table: &dyn Lookup,
    h: Handle,
    (len, flags): (usize, u64),
    slot: &mut Option<ReserveWrite>,
) -> Result<(), Status> {
    if len == 0 || len > abi::limits::PIPE_BUF {
        return Err(Status::NoMemory);
    }
    let mut v = reg.view();
    let route = socket_route(v.cells(), table, h, len, flags, &mut 0)?;
    let w = slot.insert(ReserveWrite {
        route: SockRoute::plain(route),
        pages: Stage::new(),
        len,
        atomic: flags & abi::socket_write_flags::ATOMIC != 0,
    });
    reserve_into_stage(&mut v, &w.route, &mut w.pages)
}

/// The peer's reserve claimed into `pages` (a frame of its own: KT13), emptied for the copy.
#[inline(never)]
fn reserve_into_stage(
    v: &mut View<'_, KObj>,
    route: &PairTo,
    pages: &mut Stage,
) -> Result<(), Status> {
    let Some(page) = socket_claim_reserve(v, route).map_err(HotError::own)? else {
        return Err(Status::ShouldWait);
    };
    pages.push(page);
    pages.reset_head();
    Ok(())
}

/// The reserve gave back unused (the copy failed).
#[inline(never)]
pub fn socket_reserve_return(reg: &mut Kobjs, slot: &mut Option<ReserveWrite>) {
    let Some(mut w) = slot.take() else {
        return;
    };
    if let Some(page) = w.pages.take_head() {
        let mut v = reg.view();
        socket_return_reserve(&mut v, &w.route, page);
    }
}

/// The second step: the filled reserve linked as the write (its `len` bytes), charged as any write is. How many bytes went.
#[inline(never)]
pub fn socket_reserve_commit(
    reg: &mut Kobjs,
    slot: &mut Option<ReserveWrite>,
    jobs: &mut dyn JobsAt,
) -> Result<usize, Status> {
    let w = slot.as_mut().ok_or(Status::BadState)?;
    let mut v = reg.view();
    let r = socket_append(
        &mut v,
        jobs,
        &w.route,
        Payload::Pages {
            pages: &mut w.pages,
            len: w.len,
            reserve: true,
            head: &[],
        },
        (w.atomic, true),
    );
    // (what the write did not use is dropped here, after the locks)
    *slot = None;
    r.map_err(HotError::own)
}

/// What a socket read has taken from its end and not yet delivered (IPK2): the pages (whole, in order, still the end's, still charged to its maker), and how
/// many of their bytes the read delivers. Another read of the end is told SHOULD_WAIT until this one is committed or aborted. Dropping it frees the pages that
/// are left: [`socket_commit_in`] leaves in it only those a read gave back to the heap.
#[derive(Debug)]
pub struct ReadClaim {
    obj: ObjId,
    claim: Claim,
    /// (a `u32`: at most `SOCKET_IO_MAX`; the frames of the read calls stay small, KT13)
    n: u32,
    held: bool,
    /// The read takes the first byte of the end's front rights record (OQ2): its commit takes the record out and gives its entry back ([`socket_commit_take`]).
    hit: bool,
    /// The read asked for RIGHTS (OQ2): its commit's entry is the caller's to insert ([`socket_commit_take`]).
    want: bool,
}

impl Drop for ReadClaim {
    fn drop(&mut self) {
        // (a read that took pages and was dropped with no commit or abort leaves its end `reading` for good: READABLE never rises again)
        debug_assert!(
            !self.held,
            "a socket read's claim dropped while it holds the end's pages"
        );
    }
}

impl ReadClaim {
    /// Whether the read takes the first byte of a rights record: its commit takes the record out (OQ2).
    pub fn takes_record(&self) -> bool {
        self.hit
    }

    /// Whether the read asked for RIGHTS: the handle of the record it takes is the call's third result (OQ2).
    pub fn wants_rights(&self) -> bool {
        self.want
    }

    /// The bytes the read delivers.
    pub fn n(&self) -> usize {
        self.n as usize
    }

    /// The first `n()` bytes, as the pages' slices in order.
    pub fn slices(&self) -> impl Iterator<Item = &[u8]> + '_ {
        self.claim.slices(self.n())
    }

    /// The read's bytes from `at` to the end of the page `at` is in, at most `max` of them (empty past the read's `n()`).
    pub fn slice_from(&self, at: usize, max: usize) -> &[u8] {
        self.claim
            .slice_from(at, max.min(self.n().saturating_sub(at)))
    }

    /// The bytes `[at, at + dst.len())` of the read's, copied to `dst` (false if it holds fewer).
    pub fn copy_to(&self, at: usize, dst: &mut [u8]) -> bool {
        at.saturating_add(dst.len()) <= self.n() && self.claim.copy_to(at, dst)
    }
}

/// How many bytes `socket_read` would return for `max` (so the caller can check the destination before anything is removed), or the error a read would give.
pub fn socket_peek(
    reg: &Registry<KObj>,
    table: &dyn Lookup,
    h: Handle,
    max: usize,
) -> Result<usize, Status> {
    let me = socket_of(reg, table, h, Rights::READ)?;
    if max > SOCKET_IO_MAX {
        return Err(Status::TooBig);
    }
    let looked = socket_in(&**reg.cells(), me, |s| {
        if max == 0 {
            return Ok(0);
        }
        match (s.buf.reading(), s.buf.peek(max)) {
            (false, n) if n > 0 => Ok(n),
            _ => Err((s.peer_closed && s.buf.unread() == 0, s.peer)),
        }
    })
    .ok_or(Status::BadHandle)?;
    looked.map_err(|(closed, peer)| {
        let shut = peer
            .and_then(|p| socket_in(&**reg.cells(), p, |p| p.shut))
            .unwrap_or(false);
        if closed || shut {
            Status::PeerClosed
        } else {
            Status::ShouldWait
        }
    })
}

/// The read's claim (peek, copy, commit, OD161): the end's pages that cover up to `max` bytes (at most 17 of them) taken out of its queue, with the bytes the read
/// delivers (`ReadClaim::n`). BAD_HANDLE, WRONG_TYPE, ACCESS_DENIED (no READ), TOO_BIG, PEER_CLOSED (nothing to read and the peer is gone or shut), SHOULD_WAIT
/// (nothing, or another read holds the pages). `max == 0` takes nothing. The read's end is settled in the take (READABLE is down while a read holds pages out).
pub fn socket_claim_in(
    v: &mut View<'_, KObj>,
    table: &dyn Lookup,
    h: Handle,
    max: usize,
) -> Result<ReadClaim, HotError> {
    // (the hot path's: a view that may not allocate leaves an end with a rights record queued to the full path)
    let records = v.may_grow();
    let (me, peer) = socket_claim_end(v, table, h, max)?;
    socket_claim_make(v, (me, peer), max, None, records)
}

/// The end a claim of `max` bytes names: the read's errors, and TOO_BIG.
fn socket_claim_end(
    v: &mut View<'_, KObj>,
    table: &dyn Lookup,
    h: Handle,
    max: usize,
) -> Result<(ObjId, Option<ObjId>), HotError> {
    let ends = socket_read_end(v, table, h)?;
    if max > SOCKET_IO_MAX {
        return Err(Status::TooBig.into());
    }
    Ok(ends)
}

/// [`socket_claim_in`] of a read that asked for RIGHTS when `room` is `Some` (OQ2, OD464): `room` is whether the caller's table has room for one handle (made before the call).
/// A read of an end that holds rights records is **bounded** whether it asks or not: it ends at the end of the span of the first record whose first byte it takes, so it takes at
/// most one (`RightsQ::bound`). A read that would take a record when `room` is `Some(false)` is QUOTA with nothing taken. This is the full path's claim: it takes a
/// record whatever section it runs on (a thread's own, WN5, has room for the one reference a read can owe), where [`socket_claim_in`], the hot path's, does not.
pub fn socket_claim_rights_in(
    v: &mut View<'_, KObj>,
    table: &dyn Lookup,
    h: Handle,
    max: usize,
    room: Option<bool>,
) -> Result<ReadClaim, HotError> {
    let (me, peer) = socket_claim_end(v, table, h, max)?;
    socket_claim_make(v, (me, peer), max, room, true)
}

/// The claim of a read of `max` bytes at the end `me` (a frame of its own: KT13).
#[inline(never)]
fn socket_claim_make(
    v: &mut View<'_, KObj>,
    (me, peer): (ObjId, Option<ObjId>),
    max: usize,
    room: Option<bool>,
    records: bool,
) -> Result<ReadClaim, HotError> {
    if max == 0 {
        return Ok(ReadClaim {
            obj: me,
            claim: Claim::default(),
            n: 0,
            held: false,
            hit: false,
            want: room.is_some(),
        });
    }
    // (the claim's room is made before any lock)
    let mut claim = Claim::new();
    let (n, hit) = socket_claim_take(v, (me, peer), max, (room, records), &mut claim)?;
    Ok(ReadClaim {
        obj: me,
        claim,
        n: u32::try_from(n).unwrap_or(u32::MAX),
        held: true,
        hit,
        want: room.is_some(),
    })
}

/// The end a read names and its peer: BAD_HANDLE, WRONG_TYPE, ACCESS_DENIED (a frame of its own: KT13).
#[inline(never)]
fn socket_read_end(
    v: &mut View<'_, KObj>,
    table: &dyn Lookup,
    h: Handle,
) -> Result<(ObjId, Option<ObjId>), HotError> {
    let (r, peer) = resolve_in(
        v.cells(),
        table,
        h,
        Some(abi::info::kind::SOCKET),
        Rights::READ,
        |o, _| match o {
            KObj::Socket(s) => s.peer,
            _ => None,
        },
    )?;
    Ok((r.id, peer))
}

/// `socket_claim_in`'s take of the pair's locks (a frame of its own: KT13): the bytes the read delivers and whether it takes the first byte of the front rights record.
#[inline(never)]
fn socket_claim_take(
    v: &mut View<'_, KObj>,
    (me, peer): (ObjId, Option<ObjId>),
    max: usize,
    (room, records): (Option<bool>, bool),
    claim: &mut Claim,
) -> Result<(usize, bool), HotError> {
    v.with_pair_settled(me, peer, |_, ms, y| {
        let Some(KObj::Socket(s)) = ms.obj.as_mut() else {
            return refused(Err(Status::BadHandle.into()));
        };
        let (max, hit) = match rights_bound(s, max, records) {
            Ok(b) => b,
            Err(e) => return refused(Err(e)),
        };
        // (the bytes the claim will deliver decide whether the record's first byte is among them, and so QUOTA: a read that takes no record, or that waits for the claim another
        // read holds, never answers QUOTA for one it does not take)
        let hit = hit && record_reached(s, s.buf.peek_start(max));
        if hit && room == Some(false) {
            return refused(Err(Status::Quota.into()));
        }
        match s.buf.claim(max, claim) {
            Some(n) => {
                // (the pages out are not the queue: the writer's next write finds the tail the queue has now)
                tell_tail(s, y);
                Settled {
                    out: Ok((n, hit)),
                    changed: true,
                    asserted: 0,
                    arrived: None,
                }
            }
            None => {
                // (nothing to read now: the end's peer closed or shut it, or the read must wait)
                let peer_shut = matches!(
                    y.and_then(|y| y.obj.as_ref()),
                    Some(KObj::Socket(p)) if p.shut
                );
                let closed = (s.peer_closed || peer_shut) && s.buf.unread() == 0;
                refused(Err(if closed {
                    Status::PeerClosed.into()
                } else {
                    Status::ShouldWait.into()
                }))
            }
        }
    })
    .unwrap_or(Err(Status::BadHandle.into()))
}

/// What a read of up to `max` bytes (above 0) of the end `s` may deliver for its rights records (OQ2, the end's lock held): `(bytes, hit)`, `hit` when the ask reaches the first byte of
/// the front record, the bytes ending at the end of that record's span (**a candidate**: the bytes the queue delivers may stop short of it, `record_reached`). An end with no
/// record is `(max, false)` and costs one test. A caller that takes no record (`records` false: a hot call) gets `Full(Refused)` for an end with one queued, before anything is taken.
fn rights_bound(s: &SocketEnd, max: usize, records: bool) -> Result<(usize, bool), HotError> {
    let Some(q) = s.rights.as_ref().filter(|q| !q.is_empty()) else {
        return Ok((max, false));
    };
    if !records {
        return Err(HotError::Full(Full::Refused));
    }
    let front = s.buf.front_pos();
    let (n, hit) = if cfg!(feature = "fault-socket-rights-unbounded") {
        // (the negative control `fault-socket-rights-unbounded`: the bound is ignored, so a read goes on past a record's span and may take two)
        let hit = q
            .front()
            .is_some_and(|r| r.pos < front.saturating_add(max as u64));
        (max, hit)
    } else {
        q.bound(front, max)
    };
    Ok((n, hit))
}

/// Whether the bytes a read or a peek **delivers** (`start`: the position of the front and the count, `SockBuf::peek_start`; a page holds fewer than a page of live bytes, and a read
/// delivers at most [`MAX_PAGES`](crate::sockbuf::MAX_PAGES) of them, so the count may be less than the bound `rights_bound` made from the ask) include the first byte of the front
/// record: only then does the read take the record, or the peek name it (the end's lock held).
fn record_reached(s: &SocketEnd, start: Option<(u64, usize)>) -> bool {
    let Some((pos, n)) = start else { return false };
    s.rights
        .as_ref()
        .and_then(|q| q.front())
        .is_some_and(|r| r.pos < pos.saturating_add(n as u64))
}

/// Take the bytes `claim` names (the commit of peek, copy, commit): the pages wholly read are given back and their charge credited, the rest put back at the
/// front, and the pair settled, in one take. What is left in the claim is dropped by its owner, after the locks. BAD_HANDLE: the end was destroyed while the
/// read copied (its pages and their charge went with it). A rights record the read took (OQ2) is closed on the call's dying list ([`socket_commit_take`] gives it to a caller
/// that wants it).
pub fn socket_commit_in(
    v: &mut View<'_, KObj>,
    claim: &mut ReadClaim,
    jobs: &mut dyn JobsAt,
) -> Result<(), Status> {
    if let Some(e) = socket_commit_take(v, claim, jobs)? {
        // (a read that did not ask for the handle: it is closed, as Linux's `read()` drops descriptors; the release runs on the call's dying list, never under a lock)
        v.answer().push_release(e.obj);
    }
    Ok(())
}

/// [`socket_commit_in`] that gives back the entry of the rights record the read took, if it took one (OQ2, OD464, H7: **in the commit, after the copy**): the record leaves the
/// ring in the take of the end's lock that takes the bytes, its reference leaves flight (the count lowered **before** the shade, SW1) and the entry is the caller's to put in
/// the table it made room in, or to release; **the caller holds its table from the call to the insert** (`HT`), so the room it made cannot go meanwhile.
pub fn socket_commit_take(
    v: &mut View<'_, KObj>,
    claim: &mut ReadClaim,
    jobs: &mut dyn JobsAt,
) -> Result<Option<Entry>, Status> {
    if !claim.held {
        return Ok(None);
    }
    claim.held = false;
    let hit = core::mem::take(&mut claim.hit);
    let peer = socket_in(v.cells(), claim.obj, |s| s.peer).ok_or(Status::BadHandle)?;
    let n = claim.n as usize;
    v.with_pair_settled(claim.obj, peer, |cx, ms, y| {
        let job = ms.job();
        let Some(KObj::Socket(s)) = ms.obj.as_mut() else {
            return refused(Err(Status::BadHandle));
        };
        let done = s.buf.commit(&mut claim.claim, n);
        tell_tail(s, y);
        if let (Some(j), true) = (job, done.freed > 0) {
            jobs.at(|jl| {
                jl.credit(
                    j,
                    Resource::KernelBytes,
                    (done.freed as u64).saturating_mul(PAGE_COST),
                )
            });
        }
        let taken = if hit { take_record(cx, s) } else { None };
        Settled {
            out: Ok(taken),
            changed: true,
            asserted: 0,
            arrived: None,
        }
    })
    .unwrap_or(Err(Status::BadHandle))
}

/// The front rights record of `s`, if the bytes a commit just took passed its first byte, taken out under the end's lock: its reference leaves flight, the count lowered
/// **before** the shade (IF1, SW1: a pass either sees the lower count or its candidate is made live here). A frame of its own (KT13).
#[inline(never)]
fn take_record(cx: &crate::observe::SettleCx<'_, KObj>, s: &mut SocketEnd) -> Option<Entry> {
    let taken = s.buf.taken();
    let e = s.rights.as_mut()?.take_front_if_before(taken)?;
    cx.shared.infl_out(e.obj);
    if !cfg!(feature = "fault-socket-rights-no-shade") {
        cx.shared.shade(e.obj);
    }
    Some(e)
}

/// A read that took nothing (its copy failed, its caller was killed meanwhile): the pages go back to the front of the end's queue as they were, and **no record is
/// touched** (OQ2: a failed copy leaves the record queued).
pub fn socket_abort_in(v: &mut View<'_, KObj>, claim: &mut ReadClaim) {
    if !claim.held {
        return;
    }
    claim.held = false;
    let hit = core::mem::take(&mut claim.hit);
    let Some(peer) = socket_in(v.cells(), claim.obj, |s| s.peer) else {
        return;
    };
    let mut lost = None;
    v.with_pair_settled(claim.obj, peer, |cx, ms, y| {
        if let Some(KObj::Socket(s)) = ms.obj.as_mut() {
            s.buf.abort(&mut claim.claim);
            tell_tail(s, y);
            if cfg!(feature = "fault-socket-rights-on-abort") && hit {
                // (the negative control `fault-socket-rights-on-abort`: an abort pops the record, which is then lost to the reader)
                if let Some(e) = s.rights.as_mut().and_then(|q| q.pop()) {
                    cx.shared.infl_out(e.obj);
                    lost = Some(e);
                }
            }
        }
        Settled {
            out: (),
            changed: true,
            asserted: 0,
            arrived: None,
        }
    });
    if let Some(e) = lost {
        v.answer().push_release(e.obj);
    }
}

/// `f` on live socket end `id` under its lock, over the slot cells alone (`None`: not a live socket).
fn socket_in<R>(
    cells: &dyn SlotCells<KObj>,
    id: ObjId,
    f: impl FnOnce(&mut SocketEnd) -> R,
) -> Option<R> {
    crate::object::with_obj_in(cells, id, |o| match o {
        KObj::Socket(s) => Some(f(s)),
        _ => None,
    })
    .flatten()
}

/// `socket_commit_in` on the registry's own view.
pub fn socket_commit(
    reg: &mut Kobjs,
    claim: &mut ReadClaim,
    jobs: &mut dyn JobsAt,
) -> Result<(), Status> {
    let r = socket_commit_in(&mut reg.view(), claim, jobs);
    // (OQ2: a rights record the read took and did not ask for is closed here, on the call's dying list, with no lock held)
    reg.release_noted();
    r
}

/// `socket_abort_in` on the registry's own view.
pub fn socket_abort(reg: &mut Kobjs, claim: &mut ReadClaim) {
    socket_abort_in(&mut reg.view(), claim);
}

/// `socket_claim_in` on the registry's own view.
pub fn socket_claim(
    reg: &mut Kobjs,
    table: &dyn Lookup,
    h: Handle,
    max: usize,
) -> Result<ReadClaim, Status> {
    socket_claim_rights(reg, table, h, max, None)
}

/// `socket_claim_rights_in` on the registry's own view (OQ2): the claim of a read that asked for RIGHTS when `room` is `Some`.
pub fn socket_claim_rights(
    reg: &mut Kobjs,
    table: &dyn Lookup,
    h: Handle,
    max: usize,
    room: Option<bool>,
) -> Result<ReadClaim, Status> {
    socket_claim_rights_in(&mut reg.view(), table, h, max, room).map_err(HotError::own)
}

/// `socket_commit_take` on the registry's own view (OQ2): the commit, and the entry of the rights record the read took.
pub fn socket_commit_rights(
    reg: &mut Kobjs,
    claim: &mut ReadClaim,
    jobs: &mut dyn JobsAt,
) -> Result<Option<Entry>, Status> {
    let r = socket_commit_take(&mut reg.view(), claim, jobs);
    reg.release_noted();
    r
}

/// `socket_peek_rights_in` on the registry's own view (OQ2).
pub fn socket_peek_rights(
    reg: &mut Kobjs,
    table: &dyn Lookup,
    h: Handle,
    max: usize,
    buf: &mut [u8],
    copy: &mut dyn FnMut(&[u8]) -> Result<(), Status>,
) -> Result<(usize, Option<Entry>), Status> {
    socket_peek_rights_in(&mut reg.view(), table, h, max, buf, copy).map_err(HotError::own)
}

/// Remove and return up to `max` bytes (see [`socket_peek`]).
pub fn socket_read_in(
    reg: &mut Kobjs,
    table: &dyn Lookup,
    h: Handle,
    max: usize,
    jobs: &mut dyn JobsAt,
) -> Result<Vec<u8>, Status> {
    let mut claim = socket_claim(reg, table, h, max)?;
    // (the result is allocated before anything is taken, so a failed allocation loses no data)
    let mut out: Vec<u8> = Vec::new();
    if let Err(e) = out.try_reserve_exact(claim.n()) {
        let _ = e;
        socket_abort(reg, &mut claim);
        return Err(Status::NoMemory);
    }
    for s in claim.slices() {
        out.extend_from_slice(s);
    }
    socket_commit(reg, &mut claim, jobs)?;
    Ok(out)
}

/// `socket_shutdown(socket, how)` (SC3, OD467): shut a half of the stream. WRITE (right WRITE): this end writes no more, its peer drains what is queued and then reads
/// end-of-stream, and this end's own writes fail with BAD_STATE. READ (right READ): the **other** end writes no more (its writes fail with BAD_STATE, as after its own WRITE
/// shutdown), and this end reads what is queued and then end-of-stream. Both: both. Each is irreversible and idempotent, and the change and the pair's settle are one take
/// of the pair's locks (K1-ORDER), so a write of the other end is wholly before the shutdown (its bytes are queued, and this end reads them) or refused, never taken after
/// it. An end whose write side is shut, by either call, shows [`abi::signals::WRITE_SHUT`]; the other end of a WRITE shows WRITE_CLOSED. The errors, in order: BAD_HANDLE,
/// WRONG_TYPE, ACCESS_DENIED (a right the named halves need), INVALID_ARGS (`how` is 0 or has an unknown bit). READ with no peer (closed) changes nothing: the end of the
/// stream is the close's already.
pub fn socket_shutdown(
    reg: &mut Kobjs,
    table: &dyn Lookup,
    h: Handle,
    how: u64,
) -> Result<(), Status> {
    socket_shutdown_in(&mut reg.view(), table, h, how)
}

/// `socket_shutdown` over a view (the registry's own, or a hot call's: `hot::socket_shutdown`).
pub(crate) fn socket_shutdown_in(
    reg: &mut View<'_, KObj>,
    table: &dyn Lookup,
    h: Handle,
    how: u64,
) -> Result<(), Status> {
    use abi::socket_shutdown_how as how_bits;
    let mut need = Rights::NONE;
    if how & how_bits::WRITE != 0 {
        need = Rights(need.0 | Rights::WRITE.0);
    }
    if how & how_bits::READ != 0 {
        need = Rights(need.0 | Rights::READ.0);
    }
    let (r, peer) = resolve_in(
        reg.cells(),
        table,
        h,
        Some(abi::info::kind::SOCKET),
        need,
        |o, _| match o {
            KObj::Socket(s) => s.peer,
            _ => None,
        },
    )?;
    if how == 0 || how & !how_bits::BOTH != 0 {
        return Err(Status::InvalidArgs);
    }
    // (the change and the pair's settle in one take: OSP4 review finding 4. READ is the peer's `shut`: the same state its own WRITE sets, so what a reader sees and
    // what the writer is refused with are one fact of the pair, in one take)
    reg.with_pair_settled(r.id, peer, |_, s, p| {
        if how & how_bits::WRITE != 0 {
            if let Some(KObj::Socket(s)) = s.obj.as_mut() {
                s.shut = true;
            }
        }
        // (the negative control `fault-socket-shutdown-read-lazy`: READ answers Ok and shuts nothing, so the other end's write after the call is accepted)
        if how & how_bits::READ != 0
            && !cfg!(feature = "fault-socket-shutdown-read-lazy")
            && !cfg!(feature = "fault-socket-shutdown-read-second-take")
        {
            if let Some(KObj::Socket(p)) = p.and_then(|p| p.obj.as_mut()) {
                p.shut = true;
            }
        }
        Settled {
            out: (),
            changed: true,
            asserted: 0,
            arrived: None,
        }
    });
    // (the negative control `fault-socket-shutdown-read-second-take`: the peer's flag is set in a second take that settles nothing, so the call returns with the peer's word and
    // its bindings as they were, and a waiter on WRITE_SHUT is not told)
    if cfg!(feature = "fault-socket-shutdown-read-second-take") && how & how_bits::READ != 0 {
        reg.with_pair_settled(r.id, peer, |_, _, p| {
            if let Some(KObj::Socket(p)) = p.and_then(|p| p.obj.as_mut()) {
                p.shut = true;
            }
            Settled {
                out: (),
                changed: false,
                asserted: 0,
                arrived: None,
            }
        });
    }
    Ok(())
}

/// `socket_set_capacity(socket, bytes, flags)` (IPK2; `flags` T406): the capacity of an inbound queue, rounded up to a whole page. Without flags it is this end's own, and
/// needs READ (the reader owns the queue it is paid for with; SO_RCVBUF's meaning). With [`abi::socket_capacity_flags::PEER`] it is the **peer's** (the queue this end's
/// writes fill), and needs WRITE: the right to put bytes there is the right to say how many may wait, as Linux lets either end of a pipe size it. A writer spends the
/// maker's kernel bytes, not its own, so what it may set is at most `SOCKET_PEER_CAPACITY_MAX` (INVALID_ARGS above), and it needs a peer (PEER_CLOSED). The errors, in
/// order: BAD_HANDLE, WRONG_TYPE, ACCESS_DENIED, INVALID_ARGS (an unknown flag, below one page, a PEER capacity above the maximum), PEER_CLOSED (PEER with no peer).
/// There is no maximum for an end's own: what bounds a queue is the maker's kernel bytes (a write that cannot charge a page is told SHOULD_WAIT), and setting a
/// capacity charges nothing. Lowering it below what is queued is allowed: nothing is lost and the peer's WRITABLE stays low until the end drains, derived again in the
/// same take.
pub fn socket_set_capacity(
    reg: &mut Kobjs,
    table: &dyn Lookup,
    h: Handle,
    bytes: u64,
    flags: u64,
) -> Result<(), Status> {
    socket_set_capacity_in(&mut reg.view(), table, h, bytes, flags)
}

/// `socket_set_capacity` over a view.
pub(crate) fn socket_set_capacity_in(
    v: &mut View<'_, KObj>,
    table: &dyn Lookup,
    h: Handle,
    bytes: u64,
    flags: u64,
) -> Result<(), Status> {
    let theirs = flags & abi::socket_capacity_flags::PEER != 0;
    let (r, peer) = resolve_in(
        v.cells(),
        table,
        h,
        Some(abi::info::kind::SOCKET),
        if theirs { Rights::WRITE } else { Rights::READ },
        |o, _| match o {
            KObj::Socket(s) => (s.peer, s.peer_closed),
            _ => (None, true),
        },
    )?;
    if flags & !abi::socket_capacity_flags::ALL != 0
        || bytes < PAGE as u64
        || (theirs && bytes > abi::limits::SOCKET_PEER_CAPACITY_MAX)
    {
        return Err(Status::InvalidArgs);
    }
    let (peer, closed) = peer;
    if !theirs {
        v.with_pair_settled(r.id, peer, |_, s, _| match s.obj.as_mut() {
            Some(KObj::Socket(s)) => {
                s.buf.set_capacity(bytes);
                Settled {
                    out: (),
                    changed: true,
                    asserted: 0,
                    arrived: None,
                }
            }
            _ => refused(()),
        });
        return Ok(());
    }
    let Some(peer) = peer.filter(|_| !closed) else {
        return Err(Status::PeerClosed);
    };
    // (the peer's queue, in one take of the pair's locks, as a write to it is: its signals and this end's are derived again together)
    v.with_pair_settled(peer, Some(r.id), |_, ps, _| match ps.obj.as_mut() {
        Some(KObj::Socket(p)) if p.peer == Some(r.id) => {
            p.buf.set_capacity(bytes);
            Settled {
                out: true,
                changed: true,
                asserted: 0,
                arrived: None,
            }
        }
        _ => refused(false),
    })
    .filter(|&done| done)
    .map(|_| ())
    .ok_or(Status::PeerClosed)
}

/// `socket_set_watermark(socket, bytes)` (T410): this end's low-water mark, `SO_RCVLOWAT`: its READABLE rises only once `bytes` are queued, or the stream has ended,
/// or the peer's writes can go no further (`SockBuf::readable_with`); `socket_read`'s own rule is unchanged (it takes what is there). Rights: READ (the reader owns
/// its queue). The errors, in order: BAD_HANDLE, WRONG_TYPE, ACCESS_DENIED, INVALID_ARGS (`bytes` is 0). The end's word is derived again in the same take (a mark
/// that is already reached raises READABLE, one that is not lowers it). No maximum: a mark above what the queue can hold is the same as one that fills it.
pub fn socket_set_watermark(
    reg: &mut Kobjs,
    table: &dyn Lookup,
    h: Handle,
    bytes: u64,
) -> Result<(), Status> {
    socket_set_watermark_in(&mut reg.view(), table, h, bytes)
}

/// `socket_set_watermark` over a view.
pub(crate) fn socket_set_watermark_in(
    v: &mut View<'_, KObj>,
    table: &dyn Lookup,
    h: Handle,
    bytes: u64,
) -> Result<(), Status> {
    let (r, peer) = resolve_in(
        v.cells(),
        table,
        h,
        Some(abi::info::kind::SOCKET),
        Rights::READ,
        |o, _| match o {
            KObj::Socket(s) => s.peer,
            _ => None,
        },
    )?;
    if bytes == 0 {
        return Err(Status::InvalidArgs);
    }
    let bytes = usize::try_from(bytes).unwrap_or(usize::MAX);
    v.with_pair_settled(r.id, peer, |_, s, _| match s.obj.as_mut() {
        Some(KObj::Socket(s)) => {
            s.buf.set_watermark(bytes);
            Settled {
                out: (),
                changed: true,
                asserted: 0,
                arrived: None,
            }
        }
        _ => refused(()),
    });
    Ok(())
}

/// `socket_readv` with PEEK (IPK3): the bytes a read of up to `max` would deliver, copied without taking them. The end's lock is held for one slice of at most
/// `buf.len()` bytes at a time (a page: `SockBuf::peek_copy`), and each slice is given to `copy` with no lock held; nothing is claimed, taken, counted or
/// signalled, so a read that runs beside the peek is not told SHOULD_WAIT and does not start again. The bytes are a run of the stream: from the position of its
/// front at the first slice (taken in the same take that decides the count), as many as a read of `max` would have delivered then, **fewer** if a read took
/// the rest meanwhile (a prefix, never a gap and never a byte twice). The errors are a read's: BAD_HANDLE, WRONG_TYPE, ACCESS_DENIED (no READ), TOO_BIG,
/// then PEER_CLOSED (nothing queued and the peer gone or shut) or SHOULD_WAIT (nothing queued, or a read holds pages out: the answer a read gives) for `max`
/// above 0. `copy`'s own error ends the peek with it. A frame of its own (KT13).
#[inline(never)]
pub fn socket_peek_copy_in(
    v: &mut View<'_, KObj>,
    table: &dyn Lookup,
    h: Handle,
    max: usize,
    buf: &mut [u8],
    copy: &mut dyn FnMut(&[u8]) -> Result<(), Status>,
) -> Result<usize, HotError> {
    socket_peek_rights_in(v, table, h, max, buf, copy).map(|(n, _)| n)
}

/// [`socket_peek_copy_in`] that also gives back the entry of the rights record whose first byte the peeked bytes include, copied out of the ring under the end's lock in
/// the first take (OQ2, OD466 (2)): `None` when the bytes include none. **A peek is bounded as a read is**: it ends at the end of that record's span. Nothing moves; the
/// caller makes a duplicate of the entry's object with [`socket_dup_entry`] (the record may be taken by a read meanwhile: the duplicate is then of an object that read has
/// the handle of, or none is made).
#[inline(never)]
pub fn socket_peek_rights_in(
    v: &mut View<'_, KObj>,
    table: &dyn Lookup,
    h: Handle,
    max: usize,
    buf: &mut [u8],
    copy: &mut dyn FnMut(&[u8]) -> Result<(), Status>,
) -> Result<(usize, Option<Entry>), HotError> {
    let (me, peer) = socket_read_end(v, table, h)?;
    if max > SOCKET_IO_MAX {
        return Err(Status::TooBig.into());
    }
    if max == 0 || buf.is_empty() {
        return Ok((0, None));
    }
    socket_peek_run(v.cells(), (me, peer), max, buf, copy).map_err(HotError::Status)
}

/// A peek's slices (a frame of its own: KT13): see `socket_peek_copy_in`.
#[inline(never)]
fn socket_peek_run(
    cells: &dyn SlotCells<KObj>,
    (me, peer): (ObjId, Option<ObjId>),
    max: usize,
    buf: &mut [u8],
    copy: &mut dyn FnMut(&[u8]) -> Result<(), Status>,
) -> Result<(usize, Option<Entry>), Status> {
    let (pos, n, got, rec) = socket_peek_first(cells, (me, peer), max, buf)?;
    if let Some(b) = buf.get(..got) {
        copy(b)?;
    }
    socket_peek_rest(cells, me, (pos, n, got), buf, copy).map(|done| (done, rec))
}

/// A peek's later slices from stream position `pos`, `done` of `n` bytes copied (a frame of its own: KT13): the end destroyed meanwhile, or the bytes taken by a read, end the peek with what it has.
#[inline(never)]
fn socket_peek_rest(
    cells: &dyn SlotCells<KObj>,
    me: ObjId,
    (pos, n, mut done): (u64, usize, usize),
    buf: &mut [u8],
    copy: &mut dyn FnMut(&[u8]) -> Result<(), Status>,
) -> Result<usize, Status> {
    while done < n {
        let k = n.saturating_sub(done).min(buf.len());
        let at = pos.saturating_add(done as u64);
        let got = socket_peek_again(cells, me, at, buf.get_mut(..k));
        if got == 0 {
            break;
        }
        if let Some(b) = buf.get(..got) {
            copy(b)?;
        }
        done = done.saturating_add(got);
    }
    Ok(done)
}

/// A peek's first slice, or what a read would answer instead (a frame of its own: KT13): the refusal of `socket_peek_refusal`.
#[inline(never)]
fn socket_peek_first(
    cells: &dyn SlotCells<KObj>,
    (me, peer): (ObjId, Option<ObjId>),
    max: usize,
    buf: &mut [u8],
) -> Result<(u64, usize, usize, Option<Entry>), Status> {
    match socket_peek_slice(cells, me, max, buf) {
        Some(first) => Ok(first),
        None => Err(socket_peek_refusal(cells, me, peer)),
    }
}

/// A peek's first take of the end's lock (a frame of its own: KT13): the position of the front, the bytes a read of `max` would deliver (**bounded by the end's rights
/// records as a read is**, OQ2), the first slice copied into `buf`, and the entry of the record whose first byte the bytes include. `None`: nothing to peek (see `socket_peek_refusal`).
#[inline(never)]
fn socket_peek_slice(
    cells: &dyn SlotCells<KObj>,
    me: ObjId,
    max: usize,
    buf: &mut [u8],
) -> Option<(u64, usize, usize, Option<Entry>)> {
    socket_in(cells, me, |s| {
        // (the registry's own view may allocate, and a peek allocates nothing under the lock: the bound and the copy of one entry)
        let (max, hit) = rights_bound(s, max, true).ok()?;
        let start = s.buf.peek_start(max);
        let (pos, n) = start?;
        let hit = hit && record_reached(s, start);
        let k = n.min(buf.len());
        let got = buf.get_mut(..k).map_or(0, |b| s.buf.peek_copy(pos, b));
        let rec = if hit {
            s.rights.as_ref().and_then(|q| q.front()).map(|r| r.e)
        } else {
            None
        };
        Some((pos, n, got, rec))
    })
    .flatten()
}

/// A later slice of a peek, from stream position `at` (a frame of its own: KT13): the bytes copied into `dst`; 0 when the end is gone or a read took them.
#[inline(never)]
fn socket_peek_again(
    cells: &dyn SlotCells<KObj>,
    me: ObjId,
    at: u64,
    dst: Option<&mut [u8]>,
) -> usize {
    let Some(dst) = dst else { return 0 };
    socket_in(cells, me, |s| s.buf.peek_copy(at, dst)).unwrap_or(0)
}

/// What a read would answer when a peek finds nothing: PEER_CLOSED (nothing queued and the peer gone or shut: the end of the stream), else SHOULD_WAIT (a frame of its own: KT13).
#[inline(never)]
fn socket_peek_refusal(cells: &dyn SlotCells<KObj>, me: ObjId, peer: Option<ObjId>) -> Status {
    // (the peer's shut-down first: once it is seen nothing more can arrive, so the emptiness read after it is final; the other order could say "end of stream" with bytes queued)
    let shut = peer
        .and_then(|p| socket_in(cells, p, |p| p.shut))
        .unwrap_or(false);
    let (gone, none) =
        socket_in(cells, me, |s| (s.peer_closed, s.buf.unread() == 0)).unwrap_or((true, true));
    if (gone || shut) && none {
        Status::PeerClosed
    } else {
        Status::ShouldWait
    }
}

/// A duplicate of the object of `e`, an entry copied out of a queue under its end's lock (OQ2, OD466 (2): the answer of a peek with RIGHTS, and `channel_read`'s DUP), inserted in
/// `table` with the entry's rights, **with the references the queue's entry holds untouched**: `Ok(Some(handle))`; `Ok(None)` when the object is gone (a read took the entry
/// and its handle was closed since the peek looked: the duplicate is of nothing, and the peek reports none). The caller checked that `e.rights` has DUPLICATE. QUOTA when the table
/// has no room, NO_MEMORY when it cannot make it: nothing changes. The caller holds `table` (`HT`), as for any insert.
pub fn socket_dup_entry(
    reg: &mut Kobjs,
    table: &mut HandleTable,
    e: Entry,
) -> Result<Option<Handle>, Status> {
    if table.room() == 0 {
        return Err(Status::Quota);
    }
    // (the room in memory before the reference is taken, so a failure leaves nothing to undo: KT9)
    table.reserve(1)?;
    if !socket_dup_take(reg, e.obj) {
        return Ok(None);
    }
    table.insert(reg, e.obj, e.rights).map(Some)
}

/// The reference a duplicate made from a copied-out entry takes (the first step of [`socket_dup_entry`]): taken and shaded in one hold of the object's slot lock, with no end's
/// lock held (the entry was copied out of the queue and the lock let go; an object freed since has a generation that moved on, or was doomed first: `false`). SW1: the shade is
/// the barrier a pass needs, since the queue's count no longer covers the object and a pass may have gathered it. Negative control `fault-socket-dup-plain-retain`: a plain
/// retain, with the shade left to the table's insert, after the pass may have doomed the object.
pub fn socket_dup_take(reg: &mut Kobjs, obj: ObjId) -> bool {
    if cfg!(feature = "fault-socket-dup-plain-retain") {
        reg.retain(obj)
    } else {
        reg.retain_shaded(obj)
    }
}

/// `socket_peek_copy_in` on the registry's own view.
pub fn socket_peek_copy(
    reg: &mut Kobjs,
    table: &dyn Lookup,
    h: Handle,
    max: usize,
    buf: &mut [u8],
    copy: &mut dyn FnMut(&[u8]) -> Result<(), Status>,
) -> Result<usize, Status> {
    socket_peek_copy_in(&mut reg.view(), table, h, max, buf, copy).map_err(HotError::own)
}

/// `channel_read` with PEEK (IPK3): the front message a read would take (the oldest no read holds), its bytes copied without holding it: the sizes are the
/// message's (`(bytes, handles)`: its whole length and its handle count), and at most `max_bytes` of its bytes go to `copy`, a slice of at most `buf.len()` at a
/// time with **no lock held** (the end's lock is taken for one slice's copy into `buf`, so no hold is as long as the message). Nothing is held, taken or
/// counted, no handle moves, and the table's room is not asked: a message too big for the caller's buffer is not BUFFER_TOO_SMALL (the caller has the size).
/// The errors are a read's before it has a message: BAD_HANDLE, WRONG_TYPE, ACCESS_DENIED (no READ), PEER_CLOSED, SHOULD_WAIT (nothing a read could take,
/// **including when the only message is held by another reader**, which answers as that reader's hold does). If a read takes or holds the message between two
/// slices the peek begins again with the new front message (the one it would have answered had it been made then); it holds nothing, so no reader waits for it.
#[inline(never)]
pub fn channel_peek_copy_in(
    v: &mut View<'_, KObj>,
    table: &dyn Lookup,
    ch: Handle,
    max_bytes: usize,
    buf: &mut [u8],
    copy: &mut PeekSink<'_>,
) -> Result<(usize, usize, u64), HotError> {
    channel_peek_dup_in(v, table, ch, max_bytes, buf, copy, None)
}

/// [`channel_peek_dup_in`] that looks at **the first message no read holds whose serial is at least `from`** (OQ4, `channel_read` PEEK with FROM; `None`: the front, as a plain peek).
/// The serial of the message it looked at is returned (every peek returns it, as the third of its results), so a caller that walks a queue goes on from the serial above it: a cursor that rises, which can never
/// give a message twice, whatever reads hold, take or put back meanwhile. A bundle's whole queue belongs to the bundle, so a walk sees all of it. An empty queue answers as a plain peek;
/// a queue with no message at or above `from` is SHOULD_WAIT, **whether or not the peer is gone** (nothing more is to be waited for: the caller has the end of the walk).
#[inline(never)]
pub fn channel_peek_dup_from_in(
    v: &mut View<'_, KObj>,
    table: &dyn Lookup,
    ch: Handle,
    (max_bytes, from): (usize, Option<u64>),
    buf: &mut [u8],
    copy: &mut PeekSink<'_>,
    mut dup: Option<&mut Vec<Entry>>,
) -> Result<(usize, usize, u64), HotError> {
    let me = channel_read_end(v, table, ch)?;
    channel_peek_run(v, me, (max_bytes, from), buf, copy, &mut dup)
}

/// [`channel_peek_copy_in`] that also copies the front message's **entries** (its handles' objects and rights) into `dup`, which has room for `MAX_MSG_HANDLES` made before the
/// call (OQ2, OD466 (2): `channel_read` with PEEK and DUP; nothing is allocated under the end's lock), in the take of the end's lock that finds the message. A peek that begins
/// again on another message clears and fills it again. The caller makes the duplicates ([`socket_dup_entry`]), after every lock.
#[inline(never)]
pub fn channel_peek_dup_in(
    v: &mut View<'_, KObj>,
    table: &dyn Lookup,
    ch: Handle,
    max_bytes: usize,
    buf: &mut [u8],
    copy: &mut PeekSink<'_>,
    mut dup: Option<&mut Vec<Entry>>,
) -> Result<(usize, usize, u64), HotError> {
    let me = channel_read_end(v, table, ch)?;
    channel_peek_run(v, me, (max_bytes, None), buf, copy, &mut dup)
}

/// The channel end a read names: BAD_HANDLE, WRONG_TYPE, ACCESS_DENIED (a frame of its own: KT13).
#[inline(never)]
fn channel_read_end(
    v: &mut View<'_, KObj>,
    table: &dyn Lookup,
    ch: Handle,
) -> Result<ObjId, HotError> {
    Ok(resolve_in(
        v.cells(),
        table,
        ch,
        Some(abi::info::kind::CHANNEL),
        Rights::READ,
        |_, _| (),
    )?
    .0
    .id)
}

/// Where a channel peek's bytes go: `(offset in the message, bytes)`, called with no lock held.
pub type PeekSink<'a> = dyn FnMut(usize, &[u8]) -> Result<(), Status> + 'a;

/// How many times a channel peek begins again on a new front message before it gives up (SHOULD_WAIT).
const PEEK_RESTARTS: usize = 8;

/// A channel peek's slices (a frame of its own: KT13): see `channel_peek_copy_in`. A restart is another reader's progress, never a wait; a peek overtaken `PEEK_RESTARTS`
/// times answers SHOULD_WAIT, as a read that finds nothing it can take.
#[inline(never)]
fn channel_peek_run(
    v: &mut View<'_, KObj>,
    me: ObjId,
    ask: (usize, Option<u64>),
    buf: &mut [u8],
    copy: &mut PeekSink<'_>,
    dup: &mut Option<&mut Vec<Entry>>,
) -> Result<(usize, usize, u64), HotError> {
    for _ in 0..PEEK_RESTARTS {
        if let Some(done) = channel_peek_once(v, me, ask, buf, copy, dup)? {
            return Ok(done);
        }
    }
    Err(Status::ShouldWait.into())
}

/// One attempt of a channel peek: `Some((len, handles, serial))`, or `None` when the message was taken or held between two slices (a frame of its own: KT13).
#[inline(never)]
fn channel_peek_once(
    v: &mut View<'_, KObj>,
    me: ObjId,
    (max_bytes, from): (usize, Option<u64>),
    buf: &mut [u8],
    copy: &mut PeekSink<'_>,
    dup: &mut Option<&mut Vec<Entry>>,
) -> Result<Option<(usize, usize, u64)>, HotError> {
    let (key, len, nh, k) = channel_peek_first(v, me, (max_bytes, from), buf, dup)?;
    let want = len.min(max_bytes);
    if let Some(b) = buf.get(..k) {
        copy(0, b)?;
    }
    if !channel_peek_rest(v, me, (key, len, k), want, buf, copy)? {
        return Ok(None);
    }
    // (the message's serial: a walk with FROM goes on from the serial above it)
    Ok(Some((len, nh, key)))
}

/// The rest of a channel peek's message after its first `k` bytes (a frame of its own: KT13): `false` when the message was taken or held meanwhile.
#[inline(never)]
fn channel_peek_rest(
    v: &mut View<'_, KObj>,
    me: ObjId,
    (key, len, k): (u64, usize, usize),
    want: usize,
    buf: &mut [u8],
    copy: &mut PeekSink<'_>,
) -> Result<bool, Status> {
    let mut done = k;
    while done < want {
        let n = want.saturating_sub(done).min(buf.len());
        let Some(n) = channel_peek_again(v.cells(), me, (key, len, done), buf.get_mut(..n)) else {
            return Ok(false);
        };
        if let Some(b) = buf.get(..n) {
            copy(done, b)?;
        }
        done = done.saturating_add(n);
    }
    Ok(true)
}

/// The queued message `key` of `c` for a peek (a frame of its own: KT13): `(whole length, handle count, bytes copied)`, with up to `max` bytes from byte `from` copied into `dst`
/// (as many as fit `dst` and the message). `None`: no such message, or one a read holds now (a held message is not peeked after the first look: a read took it).
#[inline(never)]
fn peek_message(
    c: &Channel,
    key: u64,
    from: usize,
    dst: Option<&mut [u8]>,
    max: usize,
) -> Option<(usize, usize, usize)> {
    let m = c.queue.get(&key)?;
    if from > 0 && m.is_held() {
        return None;
    }
    let len = m.data.len();
    let k = len.saturating_sub(from).min(max);
    let mut copied = 0;
    if let Some(dst) = dst {
        let k = k.min(dst.len());
        if let (Some(b), Some(d)) = (dst.get_mut(..k), m.data.get(from..from.saturating_add(k))) {
            b.copy_from_slice(d);
            copied = k;
        }
    }
    Some((len, m.handles.len(), copied))
}

/// The message a peek looks at, `from` naming the first serial it may have (`None`: the front one, `front`): the first message no read holds whose serial is at least `from`, so a
/// message a read holds is passed over and one put back below `from` is not seen again (SHOULD_WAIT when there is none). Looked at: its key, length, handle count, first bytes copied
/// into `buf` (their count), and its entries copied into `dup` (OQ2: into the room the caller made, at most `MAX_MSG_HANDLES`, so the pushes allocate nothing under the
/// lock). A frame of its own (KT13).
#[inline(never)]
fn peek_place(
    c: &Channel,
    front: u64,
    from: Option<u64>,
    max_bytes: usize,
    (buf, dup): (&mut [u8], &mut Option<&mut Vec<Entry>>),
) -> Result<(u64, usize, usize, usize), HotError> {
    let key = match from {
        None => front,
        Some(f) => c
            .queue
            .range(f..)
            .find(|(_, m)| !m.is_held())
            .map(|(k, _)| *k)
            .ok_or(Status::ShouldWait)?,
    };
    let (len, nh, k) = peek_message(c, key, 0, Some(buf), max_bytes).ok_or(Status::BadState)?;
    if !copy_entries(c, key, dup) {
        return Err(Status::BadState.into());
    }
    Ok((key, len, nh, k))
}

/// A channel peek's take of the end's lock for the front message (a frame of its own: KT13): its key, the length it has, its handle count and its first bytes
/// copied into `buf` (the count is the last).
#[inline(never)]
fn channel_peek_first(
    v: &mut View<'_, KObj>,
    me: ObjId,
    (max_bytes, from): (usize, Option<u64>),
    buf: &mut [u8],
    dup: &mut Option<&mut Vec<Entry>>,
) -> Result<(u64, usize, usize, usize), HotError> {
    let shared = v.shared();
    crate::object::with_obj_in(v.cells(), me, |o| {
        let KObj::Channel(c) = o else {
            return Err(HotError::Status(Status::WrongType));
        };
        let src = hot::read_pick(
            c,
            None,
            (usize::MAX, usize::MAX),
            (usize::MAX, &|| shared.lent_wanted(me)),
        )?;
        let Src::Queue(front) = src else {
            return Err(Status::BadState.into());
        };
        peek_place(c, front, from, max_bytes, (buf, dup))
    })
    .ok_or(Status::BadHandle)?
}

/// A later slice of a channel peek (a frame of its own: KT13): `dst` filled from byte `done` of the message `key` of length `len`; `None` when the message was taken or is held now.
#[inline(never)]
fn channel_peek_again(
    cells: &dyn SlotCells<KObj>,
    me: ObjId,
    (key, len, done): (u64, usize, usize),
    dst: Option<&mut [u8]>,
) -> Option<usize> {
    let dst = dst?;
    crate::object::with_obj_in(cells, me, |o| {
        let KObj::Channel(c) = o else { return None };
        let n = dst.len();
        let (l, _, k) = peek_message(c, key, done, Some(dst), usize::MAX)?;
        (l == len && k == n).then_some(n)
    })
    .flatten()
}

/// `channel_peek_copy_in` on the registry's own view.
pub fn channel_peek_copy(
    reg: &mut Kobjs,
    table: &dyn Lookup,
    ch: Handle,
    max_bytes: usize,
    buf: &mut [u8],
    copy: &mut PeekSink<'_>,
) -> Result<(usize, usize, u64), Status> {
    channel_peek_copy_in(&mut reg.view(), table, ch, max_bytes, buf, copy).map_err(HotError::own)
}

/// The entries of the message `key` of `c` copied into `dup`, which was given room for them before the lock (a frame of its own: KT13). `false`: the message is a call's request
/// that carries handles, whose slots the caller holds for its withdraw (`HandleTable::hold_transfer`, CALL3): a duplicate would outlive a withdraw that gives the caller its
/// handles back, so it is **refused** (BAD_STATE), and the message stays as it was (a peek without DUP still reads it).
#[inline(never)]
fn copy_entries(c: &Channel, key: u64, dup: &mut Option<&mut Vec<Entry>>) -> bool {
    if let (Some(d), Some(m)) = (dup.as_deref_mut(), c.queue.get(&key)) {
        if m.caller.is_some() && !m.handles.is_empty() {
            return false;
        }
        d.clear();
        for e in m.handles.iter().take(d.capacity()) {
            d.push(*e);
        }
    }
    true
}

/// [`channel_peek_dup_from_in`] on the registry's own view.
pub fn channel_peek_dup_from(
    reg: &mut Kobjs,
    table: &dyn Lookup,
    ch: Handle,
    ask: (usize, Option<u64>),
    buf: &mut [u8],
    copy: &mut PeekSink<'_>,
    dup: &mut Vec<Entry>,
) -> Result<(usize, usize, u64), Status> {
    channel_peek_dup_from_in(&mut reg.view(), table, ch, ask, buf, copy, Some(dup))
        .map_err(HotError::own)
}

/// `channel_peek_dup_in` on the registry's own view.
pub fn channel_peek_dup(
    reg: &mut Kobjs,
    table: &dyn Lookup,
    ch: Handle,
    max_bytes: usize,
    buf: &mut [u8],
    copy: &mut PeekSink<'_>,
    dup: &mut Vec<Entry>,
) -> Result<(usize, usize, u64), Status> {
    channel_peek_dup_in(&mut reg.view(), table, ch, max_bytes, buf, copy, Some(dup))
        .map_err(HotError::own)
}

/// The SOCKET topic of `object_get_info` (IPK3): the end `id` and its peer, read in **one take of the pair's locks**, so the figures are of one moment (`written -
/// read` is `queued`, and the peer's room is what a write would find). A peer that is gone (or went between the first look and the take) reads as 0s. `None`: `id`
/// is not a live socket end.
pub fn socket_info(reg: &Registry<KObj>, id: ObjId) -> Option<abi::info::SocketInfo> {
    let peer = reg.with_obj(id, |o| match o {
        KObj::Socket(s) => Some(s.peer),
        _ => None,
    })??;
    let read = |me: &SocketEnd, other: Option<&SocketEnd>| {
        let mut rec = abi::info::SocketInfo {
            queued: me.buf.unread() as u64,
            capacity: me.buf.capacity() as u64,
            watermark: me.buf.watermark() as u64,
            shutdown: if me.shut {
                abi::info::socket_shutdown::WRITE
            } else {
                0
            } | if me.rights.is_some() {
                abi::info::socket_shutdown::RIGHTS
            } else {
                0
            },
            written: me.buf.written(),
            read: me.buf.taken(),
            rights: me.rights.as_ref().map_or(0, |q| q.len() as u64),
            ..abi::info::SocketInfo::default()
        };
        if me.peer_closed {
            // (a peer that is gone writes no more either)
            rec.shutdown |= abi::info::socket_shutdown::READ;
        }
        if let Some(p) = other {
            rec.peer_room = p.buf.room() as u64;
            if p.shut {
                rec.shutdown |= abi::info::socket_shutdown::READ;
            }
            rec.peer_written = p.buf.written();
            rec.peer_read = p.buf.taken();
        }
        rec
    };
    let Some(peer) = peer else {
        return reg.with_obj(id, |o| match o {
            KObj::Socket(s) => Some(read(s, None)),
            _ => None,
        })?;
    };
    reg.with_pair(id, peer, |a, b| match (a, b) {
        (Some(KObj::Socket(me)), other) => {
            // (a peer that is another end by now, or none: its figures are not this pair's)
            let other = match other {
                Some(KObj::Socket(p)) if me.peer == Some(peer) => Some(&*p),
                _ => None,
            };
            Some(read(me, other))
        }
        _ => None,
    })
}

/// `channel_set_capacity(channel, bytes)` (KLIM6, OD407 (6)): the capacity of this end's inbound queue, in the cost bytes a queued message is charged
/// ([`Message::cost`]). Rights: READ (the reader owns the queue it pays for; SO_RCVBUF's meaning). The errors, in order: BAD_HANDLE, WRONG_TYPE, ACCESS_DENIED,
/// INVALID_ARGS (below [`CHANNEL_CAPACITY_MIN`]: one maximum message, its handles included, must fit an empty queue). There is no maximum of its own: what bounds a queue is the receiving job's
/// IPC bytes (QUOTA at the write that passes them) and the system's meter (NO_MEMORY), and setting a capacity charges nothing, so it never answers QUOTA.
/// Lowering it below what is queued is allowed: writes see SHOULD_WAIT until the queue drains, and the peer's WRITABLE is derived again in the same take.
pub fn channel_set_capacity(
    reg: &mut Kobjs,
    table: &dyn Lookup,
    h: Handle,
    bytes: u64,
) -> Result<(), Status> {
    channel_set_capacity_in(&mut reg.view(), table, h, bytes)
}

/// `channel_set_capacity` over a view.
pub(crate) fn channel_set_capacity_in(
    reg: &mut View<'_, KObj>,
    table: &dyn Lookup,
    h: Handle,
    bytes: u64,
) -> Result<(), Status> {
    let (r, peer) = resolve_in(
        reg.cells(),
        table,
        h,
        Some(abi::info::kind::CHANNEL),
        Rights::READ,
        |o, _| match o {
            KObj::Channel(c) => c.peer,
            _ => None,
        },
    )?;
    if bytes < CHANNEL_CAPACITY_MIN as u64 {
        return Err(Status::InvalidArgs);
    }
    let capacity = usize::try_from(bytes).unwrap_or(usize::MAX);
    // (the change and the pair's settle in one take, so the peer's WRITABLE is derived again with the capacity it is evaluated against: OSP4 review finding 4)
    reg.with_pair_settled(r.id, peer, |_, s, _| match s.obj.as_mut() {
        Some(KObj::Channel(c)) => {
            c.capacity = capacity;
            Settled {
                out: (),
                changed: true,
                asserted: 0,
                arrived: None,
            }
        }
        _ => refused(()),
    });
    Ok(())
}

impl Channel {
    /// The CHANNEL topic's words (`abi::info::ChannelInfo`): the cost queued, the messages queued, the capacity.
    pub fn info(&self) -> (usize, usize, usize) {
        (self.queued_cost, self.queue.len(), self.capacity)
    }
}

/// `debug_stat` 390 to 392 (KLIM15): the channel ends alive (390), those whose maps hold their floor (391) and those with room kept for the kernel's messages
/// (392, `channel_reserve_queue`: the user end of an exception channel). A walk of every live object: for the suite's report of what the floors cost, not a hot path.
pub fn channel_floor_stat(reg: &Registry<KObj>, which: u64) -> u64 {
    let mut n = 0u64;
    for id in reg.live_ids().iter().copied() {
        let hit = with_channel(reg, id, |c| match which {
            390 => true,
            391 => c.floored,
            _ => c.reserved != 0,
        });
        n = n.saturating_add(u64::from(hit.unwrap_or(false)));
    }
    n
}

// --- ports ---

fn port_of(
    reg: &Registry<KObj>,
    table: &dyn Lookup,
    h: Handle,
    need: Rights,
) -> Result<ObjId, Status> {
    resolve(reg, table, h, Some(abi::info::kind::PORT), need).map(|r| r.id)
}

/// The port object of a charged creation, with its state in place (its own function: `port_create_in`'s frame stays under the stack bound).
#[inline(never)]
fn make_port(reg: &mut Kobjs, q: &mut Quota, mut port: crate::fbox::FBox<PortObj>) -> ObjId {
    port.job = q.job();
    let obj = q.make(reg, KObj::Port(crate::name::DisplayName::EMPTY));
    reg.port_gate_reset(obj, port.limit);
    // (the port's state under its second lock, stamped as this port's: whatever the slot's last port left there is dropped, OSP4 review finding 3)
    reg.q_open(
        obj,
        PortQ {
            port: Some(port),
            ..PortQ::default()
        },
    );
    obj
}

pub fn port_create_in(
    reg: &mut Kobjs,
    table: &mut HandleTable,
    q: &mut Quota,
) -> Result<Handle, Status> {
    port_create_limit_in(reg, table, q, 0)
}

/// The concurrency limit `port_create(job, flags, limit)` asks for (0: none; IPF2). `INVALID_ARGS`: an unknown flag, a limit with no
/// `port_create_flags::LIMIT`, or the flag with a limit of 0 or above `PORT_LIMIT_MAX`.
pub fn port_limit_of(flags: u64, limit: u64) -> Result<u32, Status> {
    let limit = u32::try_from(limit).map_err(|_| Status::InvalidArgs)?;
    match (flags, limit) {
        (0, 0) => Ok(0),
        (abi::port_create_flags::LIMIT, 1..=abi::limits::PORT_LIMIT_MAX) => Ok(limit),
        _ => Err(Status::InvalidArgs),
    }
}

/// [`port_create_in`] with a concurrency limit (0: none), fixed for the port's life (IPF2).
#[allow(clippy::expect_used)] // INVARIANT: the table's room was checked at the top
pub fn port_create_limit_in(
    reg: &mut Kobjs,
    table: &mut HandleTable,
    q: &mut Quota,
    limit: u32,
) -> Result<Handle, Status> {
    // (the port's slab starts with room for `PORT_FIRST` slots, so a hot `port_queue` does not need the full path to grow it until it holds more:
    // OSP4 part 3, K6. Made first: a refusal changes nothing)
    let mut port = PortObj::try_new(limit)?;
    port.slots
        .try_reserve(PORT_FIRST)
        .map_err(|_| Status::NoMemory)?;
    create_room(reg, table, 1)?;
    q.objects_with(reg, 1, port_record_bytes(), abi::deny::PORT)?;
    let obj = make_port(reg, q, port);
    Ok(table
        .insert(reg, obj, Rights::PORT)
        .expect("room was checked"))
}

/// Drop the bindings whose object has been destroyed: at most `RELEASE_UNITS` of them (IPK4: the work of one call is bounded, as a channel's queue is freed in slices;
/// the dead chain of a port is as long as the port's bindings, up to `MAX_BINDINGS_PER_OBJECT`). A dead binding is **invisible** from the moment its object is
/// destroyed (it is never ready, never reported, and its key is looked past: `prune_key`), so the spec's "they disappear at once" holds with the rest on the chain; what a
/// pruning gives back is its slot and its charge. Every call that looks at the binding set prunes a slice first, so the chain is paid by the calls that use the port;
/// a call refused for room it is owed prunes one more slice and asks again (once): a slice's credit is far more than one packet's or binding's cost. Each dead binding is on the port's dead chain already (`settle`'s cascade put it there
/// when its object was destroyed); this takes the chain: one unit of work per dead binding, and none when nothing died. Allocation-free, so a pruning cannot fail for lack of
/// memory (KT9).
///
/// ORG2, P2e: two calls may prune one port at once, so each takes **the head off the chain** in its own take of `PORTQ` (the binding is then this pruner's
/// alone: it is on no chain another can find), and ends it in a take of its object's lock with `PORTQ` under it (`Registry::with_bound_pair`) that looks
/// again at the slot (its generation, that it is still the dead binding of that object): an `unbind` that freed it meanwhile, or a bind that took the slot
/// after that, leaves nothing for this pruner to do, and it is not counted.
pub fn prune_port(v: &mut View<'_, KObj>, jobs: &mut dyn JobsAt, port_obj: ObjId) {
    prune_port_steps(v, jobs, port_obj, crate::object::RELEASE_UNITS);
}

/// The binding of `key`, if it is dead and not yet pruned: ended now (the bind of a key whose binding died; the chain's order is not the key's).
fn prune_key(v: &mut View<'_, KObj>, jobs: &mut dyn JobsAt, port_obj: ObjId, key: u64) {
    let found = with_port_v(v, port_obj, |p| {
        let slot = p.find_key(key)?;
        let b = p.binding(slot).filter(|b| b.dead)?;
        let (gen, obj) = (p.slot_gen(slot)?, b.obj);
        p.dead_unlink(slot);
        Some((slot, gen, obj))
    })
    .flatten();
    let Some((slot, gen, obj)) = found else {
        return;
    };
    let ended = remove_binding(v, jobs, (port_obj, slot, obj), |p| {
        p.slot_gen(slot) == Some(gen) && p.binding(slot).is_some_and(|b| b.dead && b.obj == obj)
    });
    if ended {
        v.shared().port_units_add(1);
    }
}

/// `prune_port`'s loop, `max` dead bindings at most: whether the chain still holds any.
fn prune_port_steps(
    v: &mut View<'_, KObj>,
    jobs: &mut dyn JobsAt,
    port_obj: ObjId,
    max: usize,
) -> bool {
    let mut removed = 0usize;
    let mut looked = 0usize;
    while looked < max {
        looked = looked.saturating_add(1);
        let step = with_port_v(v, port_obj, |p| {
            let slot = p.dead;
            if slot == NIL {
                return None;
            }
            // (a dead chain names a binding; a slot that holds none, or whose generation moved, is not a binding of the chain: the head is dropped, it
            // is a defect the audit names)
            let found = p
                .binding(slot)
                .zip(p.slot_gen(slot))
                .map(|(b, gen)| (slot, gen, b.obj));
            if found.is_none() || !p.slots.get(slot as usize).is_some_and(|s| s.dchained) {
                // (a head that is no binding, or not chained: it is dropped, so the chain behind it is paid and the audit names the defect)
                p.dead = p.slots.get(slot as usize).map_or(NIL, |s| s.link);
            } else {
                p.dead_unlink(slot);
            }
            Some(found)
        })
        .flatten();
        let (slot, gen, obj) = match step {
            None => break,
            Some(None) => {
                debug_assert!(
                    false,
                    "prune_port: a dead chain named a slot with no binding"
                );
                continue;
            }
            Some(Some(found)) => found,
        };
        let ended = remove_binding(v, jobs, (port_obj, slot, obj), |p| {
            p.slot_gen(slot) == Some(gen) && p.binding(slot).is_some_and(|b| b.dead && b.obj == obj)
        });
        if ended {
            removed = removed.saturating_add(1);
        }
    }
    v.shared().port_units_add(removed as u64);
    with_port_v(v, port_obj, |p| p.dead != NIL).unwrap_or(false)
}

/// `f` on the port `id` under its second lock, over a view (`None`: not a live port).
fn with_port_v<R>(v: &View<'_, KObj>, id: ObjId, f: impl FnOnce(&mut PortObj) -> R) -> Option<R> {
    v.with_q(id, |q| q.port.as_mut().map(|p| f(p))).flatten()
}

pub fn port_bind_in(
    reg: &mut Kobjs,
    table: &dyn Lookup,
    port: Handle,
    object: Handle,
    mask: u64,
    key: u64,
    jobs: &mut dyn JobsAt,
) -> Result<(), Status> {
    port_bind_flags_in(reg, table, port, object, mask, key, 0, jobs)
}

/// `port_bind` with flags (`abi::port_flags`; any other bit is INVALID_ARGS). The number of bindings
/// is limited by the port's job quota (each costs `BINDING_COST`), not by a fixed count.
#[allow(clippy::too_many_arguments)]
pub fn port_bind_flags_in(
    reg: &mut Kobjs,
    table: &dyn Lookup,
    port: Handle,
    object: Handle,
    mask: u64,
    key: u64,
    flags: u64,
    jobs: &mut dyn JobsAt,
) -> Result<(), Status> {
    port_bind_counted_in(reg, table, port, object, mask, key, (flags, 0), jobs)
}

/// `port_bind` with a byte count (D32, ABI 41.0): with [`abi::port_flags::BYTES`] in `flags`, `bytes` (the call's sixth word, 1 to `u32::MAX`) is the binding's own count: its
/// READABLE means "at least `bytes` are queued, or the stream has ended, or the peer can add no more", whatever the end's low-water mark. Without the flag `bytes` is not read.
/// The errors beyond `port_bind`'s, in order after its checks: INVALID_ARGS (`bytes` 0 or above `u32::MAX`, or a mask without READABLE), WRONG_TYPE (the object is not a stream
/// socket end).
#[allow(clippy::too_many_arguments)]
pub fn port_bind_counted_in(
    reg: &mut Kobjs,
    table: &dyn Lookup,
    port: Handle,
    object: Handle,
    mask: u64,
    key: u64,
    (flags, bytes): (u64, u64),
    jobs: &mut dyn JobsAt,
) -> Result<(), Status> {
    let route = bind_checks(reg, table, port, object, mask, flags)?;
    let min = bind_count(reg, route.from(), mask, (flags, bytes))?;
    port_bind_core_min(
        &mut reg.view(),
        jobs,
        &route,
        (table.id(), object.0),
        (mask, min),
        key,
        flags,
    )
}

/// The byte count a bind asks for, checked (D32): 0 without the flag.
pub fn bind_count(
    reg: &Registry<KObj>,
    obj: ObjId,
    mask: u64,
    (flags, bytes): (u64, u64),
) -> Result<u64, Status> {
    if flags & abi::port_flags::BYTES == 0 {
        // (the cap is a property of a count)
        return if flags & abi::port_flags::CAPPED != 0 {
            Err(Status::InvalidArgs)
        } else {
            Ok(0)
        };
    }
    let min = u32::try_from(bytes).map_err(|_| Status::InvalidArgs)?;
    if min == 0 || mask & u64::from(signals::READABLE) == 0 {
        return Err(Status::InvalidArgs);
    }
    wait_count_check(reg.with_obj(obj, |o| matches!(o, KObj::Socket(_))))?;
    Ok(u64::from(min)
        | if flags & abi::port_flags::CAPPED != 0 {
            crate::object::CAPPED
        } else {
            0
        })
}

/// A wait or a binding with a byte count names a stream socket end (D32): `is_socket` is what a look at the object found (`None`: it is gone). WRONG_TYPE for any other
/// object, BAD_HANDLE for one that is gone.
pub fn wait_count_check(is_socket: Option<bool>) -> Result<(), Status> {
    match is_socket {
        Some(true) => Ok(()),
        Some(false) => Err(Status::WrongType),
        None => Err(Status::BadHandle),
    }
}

/// Is `obj` a socket end (`None`: gone)? What a wait with a byte count checks, over a view (the hot path).
pub fn is_socket_in(v: &View<'_, KObj>, obj: ObjId) -> Option<bool> {
    v.with_obj(obj, |o| matches!(o, KObj::Socket(_)))
}

/// The signal word of the object `h` names as a waiter that asks for `min` bytes sees it (D32; 0: as it is).
pub fn signals_of_min(
    reg: &Registry<KObj>,
    table: &dyn Lookup,
    h: Handle,
    min: u64,
) -> Result<u32, Status> {
    let r = resolve(reg, table, h, None, Rights::NONE)?;
    reg.derived_shown(r.id)
        .map(|s| s.for_min(min))
        .ok_or(Status::BadHandle)
}

/// `port_bind_flags_in`'s checks: the port with MANAGE, the object with WAIT (not a port), the mask and the flags. The object and the port as a pair in
/// `ObjId` order, the port the one that changes (each half of the call a frame of its own: KT13).
fn bind_checks(
    reg: &Registry<KObj>,
    table: &dyn Lookup,
    port: Handle,
    object: Handle,
    mask: u64,
    flags: u64,
) -> Result<PairTo, Status> {
    let pe = table.get(port)?;
    let oe = table.get(object)?;
    let port_obj = port_of(reg, table, port, Rights::MANAGE)?;
    let Some(is_port) = reg.with_obj(oe.obj, |o| matches!(o, KObj::Port(_))) else {
        return Err(Status::BadHandle);
    };
    if !oe.rights.contains(Rights::WAIT) {
        return Err(Status::AccessDenied);
    }
    let _ = pe;
    if mask == 0 || mask > u64::from(u32::MAX) || (mask as u32) & !signals::WAITABLE != 0 || is_port
    {
        return Err(Status::InvalidArgs);
    }
    if flags & !abi::port_flags::ALL != 0 {
        return Err(Status::InvalidArgs);
    }
    // (D32: a count answers "at least this many are queued", which is the SOCKET topic's `queued`: READ as well, as `socket_set_watermark` needs it)
    if flags & abi::port_flags::BYTES != 0 && !oe.rights.contains(Rights::READ) {
        return Err(Status::AccessDenied);
    }
    Ok(PairTo::new(oe.obj, port_obj))
}

/// `port_bind_flags_in`'s binding of `obj` (named through `via`) to `port_obj`, once checked: the room, the charge and the binding. Over a view, so that
/// two binders can run at once with no lock of the registry's (ORG2: the pairs P2a, P2b, P2e).
#[allow(clippy::too_many_arguments)] // (the binding's fields, as the call gave them)
pub fn port_bind_core(
    v: &mut View<'_, KObj>,
    jobs: &mut dyn JobsAt,
    route: &PairTo,
    via: (u64, u64),
    mask: u64,
    key: u64,
    flags: u64,
) -> Result<(), Status> {
    port_bind_core_min(v, jobs, route, via, (mask, 0), key, flags)
}

/// [`port_bind_core`] with the binding's byte count (D32; 0: none, already checked by [`bind_count`]).
#[allow(clippy::too_many_arguments)] // (the binding's fields, as the call gave them)
pub fn port_bind_core_min(
    v: &mut View<'_, KObj>,
    jobs: &mut dyn JobsAt,
    route: &PairTo,
    via: (u64, u64),
    (mask, min): (u64, u64),
    key: u64,
    flags: u64,
) -> Result<(), Status> {
    let mask = mask as u32;
    let port_obj = route.to();
    let obj = route.from();
    prune_port(v, jobs, port_obj);
    // (a binding of this key that is dead and not yet pruned (the pruning is sliced) is ended first: it is not seen, so its key is free)
    prune_key(v, jobs, port_obj, key);
    let r = port_bind_made(v, jobs, (port_obj, obj, via), (mask, min), key, flags);
    if r == Err(Status::Quota) {
        // (refused for the job's limit, or the port's bindings: a slice of what the dead bindings left on the chain is paid, and the bind is made again, once)
        prune_port(v, jobs, port_obj);
        prune_key(v, jobs, port_obj, key);
        return port_bind_made(v, jobs, (port_obj, obj, via), (mask, min), key, flags);
    }
    r
}

/// `bind_add` once the port is pruned: the binding made, or the refusal (a frame of its own: KT13).
#[allow(clippy::too_many_arguments)] // (the binding's fields, as the call gave them)
fn port_bind_made(
    reg: &mut View<'_, KObj>,
    jobs: &mut dyn JobsAt,
    (port_obj, obj, via): (ObjId, ObjId, (u64, u64)),
    (mask, min): (u32, u64),
    key: u64,
    flags: u64,
) -> Result<(), Status> {
    // (ORG2, P2b: room in the object's list of bindings for this binder alone, a unit it uses at the join or gives back on a refusal; IPK4: QUOTA at
    // `MAX_BINDINGS_PER_OBJECT`, counting the binders in flight)
    reg.shared().bound_reserve(obj)?;
    // (P2a: the key and the room are looked at in the take that charges and makes the binding, below: a bind of the same key, or one
    // that takes the room, cannot come between the look and the make. The negative control `fault-bind-check-apart` looks in a take of its own first)
    if cfg!(feature = "fault-bind-check-apart") {
        let r = with_port_v(reg, port_obj, |p| {
            if p.find_key(key).is_some() {
                return Err(Status::InvalidArgs);
            }
            p.room(true).map_err(|_| Status::NoMemory)
        })
        .ok_or(Status::BadHandle)
        .and_then(|r| r);
        if let Err(e) = r {
            reg.shared().bound_unreserve(obj);
            return Err(e);
        }
    }
    // (OF3) ready already? then it joins the list when it joins the object's (`bound_add`), behind what is waiting: it became ready when it was bound.
    // The word is looked at in that take, not here: a hot mutation of the object on another hart between a look here and the join would be lost
    // (red epic gate 47913109180). The negative control `fault-bind-told-apart` looks here.
    let early = if cfg!(feature = "fault-bind-told-apart") {
        Some(reg.derived_shown(obj))
    } else {
        None
    };
    // (the binding is charged, made and the port's waiters told in one take of its second lock: a port that died since charges nothing, OSP4 re-review.
    // A QUOTA refusal inside the take runs the port's settle with its word unchanged: harmless, and a second take to look first would cost every bind)
    let slot = reg
        .with_port_settled(port_obj, |q| {
            let p = q.port.as_mut()?;
            if let Err(e) = p.bind_admit(key, jobs) {
                return Some(Err(e));
            }
            p.keys_paid = true;
            let slot = p.take_slot(Item::Binding(Binding {
                via,
                obj,
                mask,
                key,
                oneshot: flags & abi::port_flags::ONESHOT != 0,
                edge: flags & abi::port_flags::EDGE != 0,
                // (an EDGE binding reports, once, the bits of its mask that are set when it is made: Linux's first report of EPOLLET)
                // (`bound_add` asserts them)
                pending: match early {
                    Some(signals) if flags & abi::port_flags::EDGE != 0 => {
                        signals.map_or(0, |s| s.for_min(min)) & mask
                    }
                    _ => 0,
                },
                armed: true,
                dead: false,
                min,
                seen: 0,
            }));
            p.bindings = p.bindings.saturating_add(1);
            if let Some(signals) = early {
                p.note(slot, signals);
            }
            Some(Ok((slot, p.slot_gen(slot).unwrap_or(0))))
        })
        .flatten()
        .ok_or(Status::BadHandle)
        .and_then(|r| r);
    let (slot, gen) = match slot {
        Ok(made) => made,
        Err(e) => {
            // (refused after the reserve: the unit goes back)
            reg.shared().bound_unreserve(obj);
            return Err(e);
        }
    };
    // (joined to the object's list in a take of its own: the binding is looked at again there, by its slot's generation and its object, because an unbind of its
    // key may have ended it since it was made, and a join of an ended binding would leave an entry on the object's list that names a free slot)
    reg.bound_add(obj, port_obj, slot, |q| {
        q.port.as_ref().is_some_and(|p| {
            p.slot_gen(slot) == Some(gen) && p.binding(slot).is_some_and(|b| b.obj == obj)
        })
    });
    Ok(())
}

/// Handles to bound objects were removed (`Registry::take_gone`): every binding of every port made through one of them ends (L21c, T61: closing,
/// replacing or sending the handle a binding was made through ends it). The ports are touched, so that their waiters look again.
pub fn end_bindings_made_through(
    reg: &mut Kobjs,
    jobs: &mut dyn JobsAt,
    gone: &crate::chunkvec::ChunkVec<(ObjId, u64, u64)>,
) {
    if gone.is_empty() {
        return;
    }
    // (a set, so that a process that dies with thousands of bound handles costs one lookup per binding, not one comparison per pair)
    // (inserted one at a time: `collect` into a set sorts first, and the standard stable sort keeps a 4 KiB buffer on the stack, KT13)
    let mut set: alloc::collections::BTreeSet<(ObjId, u64, u64)> =
        alloc::collections::BTreeSet::new();
    for &g in gone.iter() {
        set.insert(g);
    }
    let gone = set;
    let mut last = None;
    for &(obj, _, _) in &gone {
        if last == Some(obj) {
            continue; // (its bindings were all looked at, against every gone handle of it)
        }
        last = Some(obj);
        end_object_bindings(&mut reg.view(), jobs, obj, &gone);
        // (the parked calls made through a removed handle of this end, CALL3)
        abandon_through(reg, jobs, obj, &gone);
    }
}

/// `end_bindings_made_through` for the bindings of one object: those made through a handle in `gone` end, with their watches, their places in the ready
/// list and their charges, and each port that lost one is touched. The index names the bindings of the object, so the work is one unit per binding of it,
/// whatever the number of ports or of bindings in them. A frame of its own (KT13).
#[inline(never)]
fn end_object_bindings(
    reg: &mut View<'_, KObj>,
    jobs: &mut dyn JobsAt,
    obj: ObjId,
    gone: &alloc::collections::BTreeSet<(ObjId, u64, u64)>,
) {
    // (the index's keys of `obj` one at a time, after the last looked at: a removal does not disturb the walk, and nothing is collected)
    let mut after = None;
    while let Some((port, slot)) = reg.shared().bound_next(obj, after) {
        after = Some((port, slot));
        reg.shared().port_units_add(1);
        let seen = with_port_v(reg, port, |p| {
            p.binding(slot)
                .zip(p.slot_gen(slot))
                .map(|(b, g)| (b.via, g))
        })
        .flatten();
        let Some((via, gen)) = seen else { continue };
        if !gone.contains(&(obj, via.0, via.1)) {
            continue;
        }
        // (looked at again where it is ended: another call may have ended it, and a bind may have taken its slot, since the read)
        let ended = remove_binding(reg, jobs, (port, slot, obj), |p| {
            p.slot_gen(slot) == Some(gen)
                && p.binding(slot)
                    .is_some_and(|b| b.obj == obj && b.via == via)
        });
        if ended {
            reg.settle_port(port);
        }
    }
}

/// Binding `slot` of `port`, which names `obj`, is ended **if `still` says it is the binding the caller read** (checked under the port's lock: its slot's
/// generation, its key or its object): out of the ready list and the dead chain, its slot freed and its index entry gone, and its entry out of `obj`'s list
/// and its count of watchers, all in one take of `obj`'s lock with the port's second lock under it ([`Registry::with_bound_pair`], ORG2 P2c). Whether it
/// was ended. Its charge is given back **in the same take** (`PortObj::job`): the port's last handle may be closed by another thread at any moment, and a
/// destruction credits what the port's state still holds when it takes it, so a credit made after the take was lost. A call that read the binding in an earlier take and finds it ended or its slot taken
/// by another binding meanwhile ends nothing.
///
/// One take, because a hot cascade of `obj` tells exactly the slots its list names and runs under `obj`'s lock: with the list and the slot let go of
/// together, no cascade tells a slot a packet took after it was freed. The negative control `fault-unbind-frees-first` is the take of the port first and the
/// object's list in another, as before (with `note`'s guard off).
fn remove_binding(
    v: &View<'_, KObj>,
    jobs: &mut dyn JobsAt,
    (port, slot, obj): (ObjId, u32, ObjId),
    still: impl FnOnce(&PortObj) -> bool,
) -> bool {
    if cfg!(feature = "fault-unbind-frees-first") {
        let freed = with_port_v(v, port, |p| {
            if !still(p) {
                return false;
            }
            if p.binding(slot).is_some_and(|b| b.dead) {
                p.dead_unlink(slot);
            }
            p.list_remove(slot);
            p.free_slot(slot);
            p.bindings = p.bindings.saturating_sub(1);
            p.credit_ipc(BINDING_COST as u64, jobs);
            true
        })
        .unwrap_or(false);
        if freed {
            crate::object::bound_remove_in(v.cells(), obj, port, slot);
        }
        return freed;
    }
    v.shared()
        .with_bound_pair(obj, port, slot, |q| {
            let p = q.port.as_mut()?;
            if !still(p) {
                return None;
            }
            if p.binding(slot).is_some_and(|b| b.dead) {
                p.dead_unlink(slot);
            }
            p.list_remove(slot);
            p.free_slot(slot);
            p.bindings = p.bindings.saturating_sub(1);
            p.credit_ipc(BINDING_COST as u64, jobs);
            Some(())
        })
        .is_some()
}

pub fn port_unbind_in(
    reg: &mut Kobjs,
    table: &dyn Lookup,
    port: Handle,
    key: u64,
    jobs: &mut dyn JobsAt,
) -> Result<(), Status> {
    let port_obj = port_of(reg, table, port, Rights::MANAGE)?;
    port_unbind_core(&mut reg.view(), jobs, port_obj, key)
}

/// `port_unbind_in` once the port is resolved, over a view (ORG2: two callers can run it at once with no lock of the registry's).
pub fn port_unbind_core(
    v: &mut View<'_, KObj>,
    jobs: &mut dyn JobsAt,
    port_obj: ObjId,
    key: u64,
) -> Result<(), Status> {
    prune_port(v, jobs, port_obj);
    // (the slice may have left this key's binding dead: it is no key, `prune_key`)
    prune_key(v, jobs, port_obj, key);
    loop {
        // (take 1: the binding's slot, its generation and its object, by its key; let go. Take 2, in `remove_binding`: its object's lock and the port's under
        // it, which look again at the slot's generation and the key and end it. A mismatch means another call bound or unbound that key between the takes
        // (progress by that call, KW1): read again. P2c)
        let (at, gen, gone_obj) = with_port_v(v, port_obj, |p| {
            let at = p.find_key(key)?;
            let b = p.binding(at)?;
            Some((at, p.slot_gen(at)?, b.obj))
        })
        .ok_or(Status::BadHandle)?
        .ok_or(Status::InvalidArgs)?;
        let ended = remove_binding(v, jobs, (port_obj, at, gone_obj), |p| {
            p.slot_gen(at) == Some(gen)
                && p.binding(at)
                    .is_some_and(|b| b.key == key && b.obj == gone_obj)
        });
        if ended {
            v.settle_port(port_obj);
            return Ok(());
        }
    }
}

/// One item of the port's ready list, the oldest (a poll of one record): `None` if nothing is ready. Needs WAIT on the port. `user_ok` says whether the
/// caller's record has room for a user packet's payload (see [`port_poll_with`]).
pub fn port_poll_one_in(
    reg: &mut Kobjs,
    table: &dyn Lookup,
    port: Handle,
    jobs: &mut dyn JobsAt,
    user_ok: bool,
) -> Result<Option<PortItem>, Status> {
    Ok(port_poll_many_in(reg, table, port, jobs, 1, user_ok)?
        .into_iter()
        .next())
}

/// One signal packet as `(key, observed)` with the ledger (the poll of a port that has bindings only: a user packet at the head is BUFFER_TOO_SMALL, as it is for a
/// record of 16 bytes); `None` if nothing is ready. The tests of bindings use it.
pub fn port_poll_in(
    reg: &mut Kobjs,
    table: &dyn Lookup,
    port: Handle,
    jobs: &mut dyn JobsAt,
) -> Result<Option<(u64, u32)>, Status> {
    Ok(match port_poll_one_in(reg, table, port, jobs, false)? {
        Some(PortItem::Signal { key, observed }) => Some((key, observed)),
        _ => None,
    })
}

/// Up to `max` items at once (`port_wait_many`, AB4): the oldest first, each at most once, as `max` successive polls of one would give them (a binding
/// that stays ready goes behind the others; a one-shot one disarms). Stops before a user packet the record has no room for (`user_ok`), and if that is
/// the first item the call is BUFFER_TOO_SMALL. Empty if nothing is ready. Needs WAIT on the port. ([`port_poll_with`] with nothing to copy.)
pub fn port_poll_many_in(
    reg: &mut Kobjs,
    table: &dyn Lookup,
    port: Handle,
    jobs: &mut dyn JobsAt,
    max: usize,
    user_ok: bool,
) -> Result<Vec<PortItem>, Status> {
    let mut out: Vec<PortItem> = Vec::new();
    port_poll_with(
        reg,
        table,
        port,
        (max, user_ok),
        jobs,
        |items, _, _| {
            out.try_reserve(items.len()).map_err(|_| Status::NoMemory)?;
            out.extend_from_slice(items);
            Ok(())
        },
        as_ledger,
    )?;
    Ok(out)
}

/// The ledger itself, as a context's ledger.
pub fn as_ledger<'r>(j: &'r mut (dyn JobsAt + '_)) -> &'r mut dyn JobsAt {
    j
}

/// The full path's poll of a port (one implementation: `hot::port_poll` over the registry's own view, after the bindings of dead objects are pruned):
/// up to `max` items in rounds (`hot::poll_rounds`), each taken out under `PORTQ`, then `copy` (its records, and how many went before them, over the
/// caller's context `cx`), then its commit with the ledger reached through `cx`, or, when `copy` fails, its put-back. A failure in the first round is the
/// call's (nothing taken); a later one ends the call with the count delivered. How many items.
pub fn port_poll_with<C: ?Sized>(
    reg: &mut Kobjs,
    table: &dyn Lookup,
    port: Handle,
    (max, user_ok): (usize, bool),
    cx: &mut C,
    mut copy: impl FnMut(&[PortItem], usize, &mut C) -> Result<(), Status>,
    ledger: impl Fn(&mut C) -> &mut dyn JobsAt,
) -> Result<usize, Status> {
    let port_obj = port_of(reg, table, port, Rights::WAIT)?;
    prune_port(&mut reg.view(), ledger(cx), port_obj);
    hot::poll_rounds(max, |got, want, round| {
        full_round(
            reg,
            table,
            port,
            (want, user_ok),
            round,
            cx,
            |items, cx| copy(items, got, cx),
            &ledger,
        )
    })
    .map_err(HotError::own)
}

/// One round of [`port_poll_with`]. A frame of its own (KT13).
#[inline(never)]
#[allow(clippy::too_many_arguments)] // (a poll's arguments)
fn full_round<C: ?Sized>(
    reg: &mut Kobjs,
    table: &dyn Lookup,
    port: Handle,
    want: (usize, bool),
    round: &mut hot::PollRound,
    cx: &mut C,
    copy: impl FnOnce(&[PortItem], &mut C) -> Result<(), Status>,
    ledger: impl FnOnce(&mut C) -> &mut dyn JobsAt,
) -> Result<usize, HotError> {
    // (the caller pruned what one call prunes: more dead bindings than that, or one that died since, do not refuse the poll)
    round.pruned = true;
    hot::port_poll(&mut reg.view(), table, port, want, round, cx, copy, ledger)
}

/// `port_queue(port, key, payload)` (OF3): post a user packet at the tail of the port's ready list. Rights: WRITE on the port. The packet is made, and charged
/// (`PACKET_COST`) to the port's job, here and not when a thread waits, so waiting never allocates; it is freed, and
/// credited, when a poll takes it or the port is destroyed. Errors, in order: BAD_HANDLE; WRONG_TYPE; ACCESS_DENIED; NO_MEMORY (the slot); QUOTA (the port's job is at its queued-data limit). Nothing changes on an error. The port is touched, so its waiters look again.
pub fn port_queue_in(
    reg: &mut Kobjs,
    table: &dyn Lookup,
    port: Handle,
    key: u64,
    payload: [u8; abi::port_packet::PAYLOAD_BYTES],
    jobs: &mut dyn JobsAt,
) -> Result<(), Status> {
    let port_obj = port_of(reg, table, port, Rights::WRITE)?;
    // (the bindings of dead objects are credited first, as every call that charges the port does: a post is not refused for room that is owed back)
    prune_port(&mut reg.view(), jobs, port_obj);
    let r = port_queue_made(reg, jobs, port_obj, key, payload);
    if r == Err(Status::Quota) {
        // (refused for the job's limit: a slice of what the dead bindings left on the chain is paid, and the post is made again, once)
        prune_port(&mut reg.view(), jobs, port_obj);
        return port_queue_made(reg, jobs, port_obj, key, payload);
    }
    r
}

/// `port_queue_made` over a view, once the slot's room was looked at (the registry's own may grow the slab in the take; a hot call's goes to the full
/// path when the slab is full to its capacity, K6). The packet is charged, listed and the port's waiters told in one take of its second lock.
pub(crate) fn port_queue_in_view(
    v: &mut View<'_, KObj>,
    jobs: &mut dyn JobsAt,
    port_obj: ObjId,
    key: u64,
    payload: [u8; abi::port_packet::PAYLOAD_BYTES],
) -> Result<(), HotError> {
    let may_grow = v.may_grow();
    v.with_port_settled(port_obj, |q| {
        q.port.as_mut().map(|p| {
            if p.free == NIL && p.slots.len() >= p.slots.capacity() {
                if !may_grow {
                    return Err(HotError::Full(Full::PortRoom));
                }
                p.room(false).map_err(|_| Status::NoMemory)?;
            }
            p.charge_ipc(PACKET_COST as u64, jobs)
                .map_err(HotError::Status)?;
            let slot = p.take_slot(Item::Packet(Packet { key, payload }));
            p.packets = p.packets.saturating_add(1);
            p.list_push(slot);
            Ok(())
        })
    })
    .flatten()
    .ok_or(Status::BadHandle)?
}

/// `port_queue`'s packet once the port is pruned (a frame of its own: KT13).
fn port_queue_made(
    reg: &mut Kobjs,
    jobs: &mut dyn JobsAt,
    port_obj: ObjId,
    key: u64,
    payload: [u8; abi::port_packet::PAYLOAD_BYTES],
) -> Result<(), Status> {
    with_port(reg, port_obj, |p| {
        p.room(false).map_err(|_| Status::NoMemory)
    })
    .ok_or(Status::BadHandle)??;
    // (the packet is charged, listed and the port's waiters told in one take of its second lock: a port that died since charges nothing, OSP4 re-review.
    // A QUOTA refusal inside the take runs the port's settle with its word unchanged: harmless, and a second take to look first would cost every post)
    port_queue_in_view(&mut reg.view(), jobs, port_obj, key, payload).map_err(HotError::own)
}

/// The negative control of `port_rearm_in` (`fault-rearm-told-apart`): armed in one take, the word looked at with no lock held, the binding told in a third
/// take, as before; a hot write that listed it between them is unlisted by a tell of the older word.
#[inline(never)]
fn rearm_told_apart(v: &mut View<'_, KObj>, port_obj: ObjId, obj: ObjId, at: u32) {
    with_port_v(v, port_obj, |p| {
        if let Some(b) = p.binding_mut(at) {
            b.armed = true;
        }
    });
    let signals = v.derived_shown(obj);
    v.with_port_settled(port_obj, |q| q.port.as_mut().map(|p| p.note(at, signals)));
}

/// Arm binding `key` again (a one-shot binding that was delivered; harmless on one that is armed): it
/// is ready at once if its object's signals match now. Rights: MANAGE on the port.
pub fn port_rearm_in(
    reg: &mut Kobjs,
    table: &dyn Lookup,
    port: Handle,
    key: u64,
    jobs: &mut dyn JobsAt,
) -> Result<(), Status> {
    let port_obj = port_of(reg, table, port, Rights::MANAGE)?;
    port_rearm_core(&mut reg.view(), jobs, port_obj, key)
}

/// `port_rearm_in` once the port is resolved, over a view.
pub fn port_rearm_core(
    v: &mut View<'_, KObj>,
    jobs: &mut dyn JobsAt,
    port_obj: ObjId,
    key: u64,
) -> Result<(), Status> {
    prune_port(v, jobs, port_obj);
    prune_key(v, jobs, port_obj, key);
    let (at, obj) = with_port_v(v, port_obj, |p| {
        let at = p.find_key(key).ok_or(Status::InvalidArgs)?;
        Ok((at, p.binding(at).ok_or(Status::InvalidArgs)?.obj))
    })
    .ok_or(Status::BadHandle)??;
    if cfg!(feature = "fault-rearm-told-apart") {
        rearm_told_apart(v, port_obj, obj, at);
        return Ok(());
    }
    // (armed, and ready at once if its object's signals match now, behind what is waiting: in one take of the object's lock, the port's under it, so a
    // hot mutation of the object is before the look, or after the arming and finds the binding armed)
    let told = v.tell_bound(
        (obj, port_obj, at),
        false,
        false,
        (
            |q| match q.port.as_mut().and_then(|p| p.binding_mut(at)) {
                Some(b) if b.key == key && b.obj == obj => {
                    b.armed = true;
                    true
                }
                _ => false,
            },
            |_| {},
        ),
    );
    // (P2d: the binding found above may be gone by now: another call unbound that key between the two takes, or the port's last handle closed on the hot
    // path. The closure of `tell_bound` looked again at the key and the object, so nothing was armed then, and the rearm answers as one that came just before
    // the unbind would have: OK, with nothing left to see it.)
    let _ = told;
    Ok(())
}

/// The identity of the object a handle names, and of its peer (0 if it has none or the peer is
/// gone): `(koid, peer_koid)`. A process can use it to see that two handles it holds are the two
/// ends of one channel.
pub fn object_info(
    reg: &Registry<KObj>,
    table: &dyn Lookup,
    h: Handle,
) -> Result<(u64, u64), Status> {
    let (r, peer) = resolve_with(reg, table, h, None, Rights::NONE, |o| o.peer())?;
    let peer = peer
        .filter(|&p| reg.is_alive(p))
        .and_then(|p| reg.koid(p))
        .unwrap_or(0);
    Ok((reg.koid(r.id).ok_or(Status::BadHandle)?, peer))
}

/// A VMO object for VMO store id `id`, with a handle in `table` (default VMO rights).
/// The root resource object, with a handle carrying `Rights::RESOURCE`.
#[allow(clippy::expect_used)] // INVARIANT: the table's room was checked at the top
pub fn resource_object_create_in(
    reg: &mut Kobjs,
    table: &mut HandleTable,
    q: &mut Quota,
) -> Result<Handle, Status> {
    create_room(reg, table, 1)?;
    q.objects(reg, 1, NO_KIND)?;
    let obj = q.make(reg, KObj::Resource);
    Ok(table
        .insert(reg, obj, Rights::RESOURCE)
        .expect("room was checked"))
}

/// The swap resource object, with a handle carrying `Rights::RESOURCE` (T323): derived from the root resource by `resource_swap` (the caller has checked the
/// root resource with `resource_of`).
#[allow(clippy::expect_used)] // INVARIANT: the table's room was checked at the top
pub fn swap_object_create_in(
    reg: &mut Kobjs,
    table: &mut HandleTable,
    q: &mut Quota,
) -> Result<Handle, Status> {
    create_room(reg, table, 1)?;
    q.objects(reg, 1, NO_KIND)?;
    let obj = q.make(reg, KObj::Swap);
    Ok(table
        .insert(reg, obj, Rights::RESOURCE)
        .expect("room was checked"))
}

/// Check that `h` is a swap resource handle with MANAGE (the right to set a job's NONPAGED flag). A root resource is not one: BAD_HANDLE for a handle that
/// is not there, WRONG_TYPE for any other object (the root resource included: the swap resource is its own, narrower, grant), ACCESS_DENIED without MANAGE.
pub fn swap_of(reg: &Registry<KObj>, table: &dyn Lookup, h: Handle) -> Result<(), Status> {
    resolve(reg, table, h, Some(abi::info::kind::SWAP), Rights::MANAGE).map(|_| ())
}

/// The debug resource object, with a handle carrying `Rights::DEBUG` (HD4).
#[allow(clippy::expect_used)] // INVARIANT: the table's room was checked at the top
pub fn debug_object_create_in(
    reg: &mut Kobjs,
    table: &mut HandleTable,
    q: &mut Quota,
) -> Result<Handle, Status> {
    create_room(reg, table, 1)?;
    q.objects(reg, 1, NO_KIND)?;
    let obj = q.make(reg, KObj::Debug);
    Ok(table
        .insert(reg, obj, Rights::DEBUG)
        .expect("room was checked"))
}

/// Check that `h` is a debug resource handle with the right `need` (WRITE to write, INSPECT to read a counter).
pub fn debug_of(
    reg: &Registry<KObj>,
    table: &dyn Lookup,
    h: Handle,
    need: Rights,
) -> Result<(), Status> {
    resolve(reg, table, h, Some(abi::info::kind::DEBUG), need).map(|_| ())
}

/// How many threads wait on the object that `h` names (any right: the debug resource's holder looks): `None` if `h` names nothing. The suite's proof that a thread is asleep on
/// one object (`debug_stat` 441), where the kernel's whole count of sleeps (`debug_stat` 0) could be another thread's.
pub fn debug_waiters_on(reg: &Registry<KObj>, table: &dyn Lookup, h: Handle) -> Option<u64> {
    let r = resolve(reg, table, h, None, Rights::NONE).ok()?;
    Some(reg.obs_waiting_on(r.id) as u64)
}

/// A new interrupt object for PLIC source `irq` (the caller has checked the resource, the range
/// and that no live object already owns the source).
#[allow(clippy::expect_used)] // INVARIANT: the table's room was checked at the top
pub fn interrupt_object_create_in(
    reg: &mut Kobjs,
    table: &mut HandleTable,
    irq: u32,
    q: &mut Quota,
) -> Result<(Handle, ObjId), Status> {
    create_room(reg, table, 1)?;
    q.objects(reg, 1, abi::deny::INTERRUPT)?;
    let obj = q.make(
        reg,
        KObj::Interrupt(IrqObj {
            irq,
            fired: false,
            claims: 0,
            vector: None,
        }),
    );
    let h = table
        .insert(reg, obj, Rights::INTERRUPT)
        .expect("room was checked");
    Ok((h, obj))
}

/// A new interrupt object of the kind vector (IOMMU-SPEC 8.3), for the vector route `v`, with a handle carrying `Rights::INTERRUPT`
/// (wait and acknowledge: it names nothing else). The object and the handle are charged to `q`'s job (the caller's).
#[allow(clippy::expect_used)] // INVARIANT: the table's room was checked at the top
pub fn vector_object_create_in(
    reg: &mut Kobjs,
    table: &mut HandleTable,
    v: VectorRef,
    q: &mut Quota,
) -> Result<(Handle, ObjId), Status> {
    create_room(reg, table, 1)?;
    q.objects(reg, 1, abi::deny::INTERRUPT)?;
    let obj = q.make(
        reg,
        KObj::Interrupt(IrqObj {
            irq: 0,
            fired: false,
            claims: 0,
            vector: Some(v),
        }),
    );
    let h = table
        .insert(reg, obj, Rights::INTERRUPT)
        .expect("room was checked");
    Ok((h, obj))
}

/// An interrupt object handle that carries `need`: the object and its vector route (`None` for a wired source).
pub fn interrupt_kind_of(
    reg: &Registry<KObj>,
    table: &dyn Lookup,
    h: Handle,
    need: Rights,
) -> Result<(ObjId, Option<VectorRef>), Status> {
    crate::ipc_dev::interrupt_kind_of_cells(&**reg.cells(), table, h, need)
}

/// The source of an interrupt object handle that carries `need`.
pub fn interrupt_of(
    reg: &Registry<KObj>,
    table: &dyn Lookup,
    h: Handle,
    need: Rights,
) -> Result<(ObjId, u32), Status> {
    crate::ipc_dev::interrupt_of_cells(&**reg.cells(), table, h, need)
}

/// The source fired: returns true if `obj` is a live interrupt object for `irq` that was not
/// already waiting for its ack (the caller has already masked the source).
pub fn interrupt_fire(reg: &mut Kobjs, obj: ObjId, irq: u32) -> bool {
    interrupt_fire_in(&mut reg.view(), obj, irq)
}

/// `interrupt_fire` over a view (the registry's own, or the external-interrupt path's, which holds no `OBJ0`: [`interrupt_fire_owner`]). The claim, the
/// flag and the settle (the signal word, its observers into the view's answer, its bindings' ports under their `PORTQ`) are one take of the object's
/// lock (OSP4 review finding 4). Allocates nothing: a wake the answer has no room for flags its observer's record owed (`Answer::owed`).
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: a u64 claim counter
pub fn interrupt_fire_in(v: &mut View<'_, KObj>, obj: ObjId, irq: u32) -> bool {
    v.with_pair_settled(obj, None, |_, s, _| match s.obj.as_mut() {
        Some(KObj::Interrupt(i)) if i.irq == irq && i.vector.is_none() => {
            i.claims += 1;
            let first = !i.fired;
            i.fired = true;
            Settled {
                out: first,
                changed: true,
                asserted: signals::INTERRUPT,
                arrived: None,
            }
        }
        _ => refused(false),
    })
    .unwrap_or(false)
}

/// Wired source `irq` fired (the external-interrupt path, OSP5 item 4, OD316): the object `owners` names for it, if it is a live interrupt object of
/// that source, counts the claim and asserts INTERRUPT under its own lock, through the view. No `OBJ0`, no handle table, nothing allocated: the owner
/// is read from the source's word with no lock (`irqown`), and the object's own state, checked in the take, is the authority. True when it was not
/// already waiting for its ack; false for a source no live object owns.
pub fn interrupt_fire_owner(
    v: &mut View<'_, KObj>,
    owners: &crate::irqown::IrqOwners,
    irq: u32,
) -> bool {
    match owners.owner(v.cells(), irq) {
        Some(obj) => interrupt_fire_in(v, obj, irq),
        None => false,
    }
}

/// Acknowledge: BAD_STATE unless the source fired. Returns the source to unmask and the number
/// of claims so far.
pub fn interrupt_ack(reg: &mut Kobjs, obj: ObjId) -> Result<(u32, u64), Status> {
    crate::ipc_dev::interrupt_ack(&mut reg.view(), obj)
}

/// A message arrived for the vector object `obj` (a vector-routed interrupt, IOMMU-SPEC 8): count the claim and assert INTERRUPT (WOB3: each firing asserts).
/// True if it was not already waiting for its ack; false for an object that is not a live vector interrupt (`kcore::iovec`).
pub fn interrupt_vector_fire(reg: &mut Kobjs, obj: ObjId) -> bool {
    interrupt_vector_fire_in(&mut reg.view(), obj)
}

/// [`interrupt_vector_fire`] over a view.
pub fn interrupt_vector_fire_in(v: &mut View<'_, KObj>, obj: ObjId) -> bool {
    v.with_pair_settled(obj, None, |_, s, _| match s.obj.as_mut() {
        Some(KObj::Interrupt(i)) if i.vector.is_some() => {
            i.claims = i.claims.saturating_add(1);
            let first = !i.fired;
            i.fired = true;
            Settled {
                out: first,
                changed: true,
                asserted: signals::INTERRUPT,
                arrived: None,
            }
        }
        _ => refused(false),
    })
    .unwrap_or(false)
}

/// The end of a vector's grant (ODV2, D5): the file is armed and a message that came before fires the object, in **one take** of the object's lock, so that a notice
/// cannot come between the arm and the fire and leave the enable bit set while the object is fired. False if the object is not the interrupt object of `v`.
pub fn interrupt_vector_arm(
    reg: &mut Kobjs,
    obj: ObjId,
    v: VectorRef,
    file_op: impl FnOnce() -> bool,
) -> bool {
    interrupt_vector_arm_in(&mut reg.view(), obj, v, file_op)
}

/// [`interrupt_vector_arm`] over a view.
pub fn interrupt_vector_arm_in(
    view: &mut View<'_, KObj>,
    obj: ObjId,
    v: VectorRef,
    file_op: impl FnOnce() -> bool,
) -> bool {
    view.with_pair_settled(obj, None, |_, s, _| match s.obj.as_mut() {
        Some(KObj::Interrupt(i)) if i.vector == Some(v) => {
            if i.fired {
                // (not reached at a grant: the object is new. The file is armed all the same)
                let _ = file_op();
                return refused(false);
            }
            if file_op() {
                i.claims = i.claims.saturating_add(1);
                i.fired = true;
                Settled {
                    out: true,
                    changed: true,
                    asserted: signals::INTERRUPT,
                    arrived: None,
                }
            } else {
                // (armed, not fired: false, as before the view version)
                Settled {
                    out: false,
                    changed: true,
                    asserted: 0,
                    arrived: None,
                }
            }
        }
        _ => refused(false),
    })
    .unwrap_or(false)
}

/// Has the interrupt object `obj` fired and not been acknowledged yet (false for anything else)?
pub fn interrupt_fired(reg: &Registry<KObj>, obj: ObjId) -> bool {
    with_interrupt(reg, obj, |i| i.fired).unwrap_or(false)
}

/// The claims counted so far on the interrupt object `obj` (0 for anything else).
pub fn interrupt_claims(reg: &Registry<KObj>, obj: ObjId) -> u64 {
    with_interrupt(reg, obj, |i| i.claims).unwrap_or(0)
}

/// The vector route of the interrupt object `obj` (`None` for a wired source or anything else).
pub fn interrupt_vector(reg: &Registry<KObj>, obj: ObjId) -> Option<VectorRef> {
    with_interrupt(reg, obj, |i| i.vector).flatten()
}

/// Acknowledge the vector interrupt object `obj`: clear `fired` and the INTERRUPT signal. BAD_STATE if it had not fired, BAD_HANDLE if it is not an
/// interrupt object (`kcore::iovec`'s `ack`).
pub fn interrupt_vector_clear(reg: &mut Kobjs, obj: ObjId) -> Result<(), Status> {
    let mut r = Err(Status::BadHandle);
    obj_settled(reg, obj, |o| {
        let KObj::Interrupt(i) = o else {
            return None;
        };
        if i.fired {
            i.fired = false;
            r = Ok(());
            Some(((), 0))
        } else {
            r = Err(Status::BadState);
            None
        }
    });
    r
}

/// A message arrived on vector `vr`'s identity (the interrupt path, ODV2; no `OBJ0`, no handle table, nothing allocated): the object `obj` the route's word names,
/// if it is a live interrupt object of that vector that has not fired, runs `file_op` (the file protocol of IOMMU-SPEC 8.5) and, when it took the pending bit,
/// counts the claim, fires and asserts INTERRUPT: **one take of the object's own lock** ([`IrqObj::vector_notice`]). True when it fired now.
pub fn interrupt_vector_notice(
    v: &mut View<'_, KObj>,
    obj: ObjId,
    vr: VectorRef,
    file_op: impl FnOnce() -> bool,
) -> bool {
    v.with_pair_settled(obj, None, |_, s, _| match s.obj.as_mut() {
        Some(KObj::Interrupt(i)) => {
            if i.vector_notice(vr, file_op) {
                Settled {
                    out: true,
                    changed: true,
                    asserted: signals::INTERRUPT,
                    arrived: None,
                }
            } else {
                refused(false)
            }
        }
        _ => refused(false),
    })
    .unwrap_or(false)
}

/// The acknowledgement of the vector object `obj` (route `vr`): one take of its lock over the check that it fired, the clear, `file_op` (the stray bits taken
/// and counted, the file armed) and the fire again when that took a bit ([`IrqObj::vector_ack`]). The claims so far. `BadState` for an object that is not the
/// vector's or that has not fired, `BadHandle` for one that is gone.
pub fn interrupt_vector_ack(
    v: &mut View<'_, KObj>,
    obj: ObjId,
    vr: VectorRef,
    file_op: impl FnOnce() -> bool,
) -> Result<u64, Status> {
    v.with_pair_settled(obj, None, |_, s, _| match s.obj.as_mut() {
        Some(KObj::Interrupt(i)) => match i.vector_ack(vr, file_op) {
            Ok((claims, again)) => Settled {
                out: Ok(claims),
                changed: true,
                asserted: if again { signals::INTERRUPT } else { 0 },
                arrived: None,
            },
            Err(e) => refused(Err(e)),
        },
        _ => refused(Err(Status::BadState)),
    })
    .unwrap_or(Err(Status::BadHandle))
}

/// The vector route of the interrupt object `obj` over a view (one take of its lock): `None` for a wired source, anything else or an object that is gone.
pub fn interrupt_vector_in(v: &View<'_, KObj>, obj: ObjId) -> Option<VectorRef> {
    v.with_obj(obj, |o| match o {
        KObj::Interrupt(i) => i.vector,
        _ => None,
    })
    .flatten()
}

/// A new device-domain object for store domain `domain`, paid for by `job` (whose use it takes: released by the object's cleanup), with a
/// handle carrying `Rights::IODOMAIN` (IOMMU-SPEC 4.1). The object and the handle are charged to `q`'s job (the caller's).
#[allow(clippy::expect_used)] // INVARIANT: the table's room was checked at the top
pub fn iodomain_object_create_in(
    reg: &mut Kobjs,
    table: &mut HandleTable,
    domain: u64,
    job: JobId,
    q: &mut Quota,
) -> Result<(Handle, ObjId), Status> {
    create_room(reg, table, 1)?;
    q.objects(reg, 1, abi::deny::DEVICE_DOMAIN)?;
    q.jobs.at(|j| j.retain(job));
    let obj = q.make(
        reg,
        KObj::IoDomain(IoDomainObj {
            domain,
            job,
            fault: false,
            fault_seq: 0,
            destroyed: false,
            terminated: false,
        }),
    );
    let h = table
        .insert(reg, obj, Rights::IODOMAIN)
        .expect("room was checked");
    Ok((h, obj))
}

/// The domain of a device-domain handle that carries `need`: (object, store domain, job). (`ipc_dev::iodomain_of`'s cells.)
pub fn iodomain_of(
    reg: &Registry<KObj>,
    table: &dyn Lookup,
    h: Handle,
    need: impl Into<Need<kind::Domain>>,
) -> Result<IoDomainRef, Status> {
    crate::ipc_dev::iodomain_of_cells(&**reg.cells(), table, h, need)
}

impl IoDomainObj {
    /// The fault record numbered `seq` was added to the domain's ring (P11): DEVICE_FAULT is raised, whether or not it was up, and `fault_seq` is at least `seq`
    /// from now on. One take of the object's lock; the ring is not touched here.
    pub fn fault_added(&mut self, seq: u64) {
        self.fault_seq = self.fault_seq.max(seq);
        self.fault = true;
    }

    /// A read of the ring that saw `seen` records ever added is done (P11): `more` records are left in it. Whether the flag changed. With `more`, DEVICE_FAULT
    /// is up (not asserted: nothing new came). Without, it is cleared **unless a raise with a larger number came meanwhile**: that record was added after the
    /// read's look at the ring, and its raise (before this call or after it) keeps or sets the flag. The other order, the clear then the raise, leaves the flag up
    /// with the ring empty for a moment: the next read answers SHOULD_WAIT and clears it.
    pub fn fault_read_done(&mut self, more: bool, seen: u64) -> bool {
        let want = if more {
            true
        } else if cfg!(feature = "fault-fault-clear-plain") || self.fault_seq <= seen {
            false
        } else {
            self.fault
        };
        core::mem::replace(&mut self.fault, want) != want
    }
}

/// A fault record numbered `seq` was added to the domain's ring (the fault-queue interrupt, and a create's tag section): DEVICE_FAULT is raised and **asserted**
/// (WOB3), whether or not it was up, in one take of the object's lock through the view (no `OBJ0`). False if `obj` is not a device-domain object.
pub fn iodomain_fault_added_in(v: &mut View<'_, KObj>, obj: ObjId, seq: u64) -> bool {
    crate::ipc_dev::iodomain_fault_added(v, obj, seq)
}

/// [`iodomain_fault_added_in`] on the registry itself (a section's, and the host tests').
pub fn iodomain_fault_added(reg: &mut Kobjs, obj: ObjId, seq: u64) -> bool {
    iodomain_fault_added_in(&mut reg.view(), obj, seq)
}

/// The read of a domain's ring that saw `seen` records ever added is done and `more` are left (`iodomain_fault_read`): DEVICE_FAULT follows, one take of the
/// object's lock ([`IoDomainObj::fault_read_done`]). False if `obj` is not a device-domain object.
pub fn iodomain_fault_read_done(reg: &mut Kobjs, obj: ObjId, more: bool, seen: u64) -> bool {
    crate::ipc_dev::iodomain_fault_read_done(&mut reg.view(), obj, more, seen)
}

/// The domain's destruction is over (its records released, its tables freed, its vectors' identities retired and their charges credited): TERMINATED is raised
/// and asserted on the object, in one take of its lock through the view (no `OBJ0`: the device worker's, ODV1). True when it was the first; false for an
/// object that is gone (its handle was closed first: nobody waits) or already terminated.
pub fn iodomain_terminated_in(v: &mut View<'_, KObj>, obj: ObjId) -> bool {
    v.with_pair_settled(obj, None, |_, s, _| match s.obj.as_mut() {
        Some(KObj::IoDomain(d)) if !d.terminated => {
            d.terminated = true;
            Settled {
                out: true,
                changed: true,
                asserted: signals::TERMINATED,
                arrived: None,
            }
        }
        _ => refused(false),
    })
    .unwrap_or(false)
}

/// [`iodomain_terminated_in`] on the registry itself (the host tests', which have no view).
pub fn iodomain_terminated(reg: &mut Kobjs, obj: ObjId) -> bool {
    obj_settled(reg, obj, |o| match o {
        KObj::IoDomain(d) if !d.terminated => {
            d.terminated = true;
            Some(((), signals::TERMINATED))
        }
        _ => None,
    })
    .is_some()
}

/// Mark a device-domain object destroyed (`iodomain_destroy`); true if it was not already.
pub fn iodomain_mark_destroyed(reg: &mut Kobjs, obj: ObjId) -> bool {
    crate::ipc_dev::iodomain_mark_destroyed(&mut reg.view(), obj)
}

/// Check that `h` is a root resource handle with MANAGE (the right to mint).
pub fn resource_of(reg: &Registry<KObj>, table: &dyn Lookup, h: Handle) -> Result<(), Status> {
    crate::ipc_dev::resource_of_cells(&**reg.cells(), table, h)
}

pub fn vmo_object_create_in(
    reg: &mut Kobjs,
    table: &mut HandleTable,
    id: crate::aspace::VmoRef,
    q: &mut Quota,
) -> Result<Handle, Status> {
    vmo_object_create_with(reg, table, id, Rights::VMO, q)
}

/// A VMO object with a handle carrying exactly `rights`.
/// `vmo_object_create_with` in two steps (OSP4 part 2): the object made and charged, with room kept in `table` for its handle (`vmo_object_make`),
/// and the handle inserted later (`object_publish`), so that a caller can finish the VMO in its family's section between the two with no handle to
/// it yet (nothing can reach the object before it is published). The object, or nothing on `Err`.
pub fn vmo_object_make(
    reg: &mut Kobjs,
    table: &mut HandleTable,
    id: crate::aspace::VmoRef,
    q: &mut Quota,
) -> Result<ObjId, Status> {
    create_room(reg, table, 1)?;
    q.objects_with(reg, 1, crate::job::VMO_RECORD_BYTES, abi::deny::VMO)?;
    Ok(q.make(reg, KObj::Vmo(id, 0)))
}

/// The handle to an object `vmo_object_make` made (the room was kept then).
#[allow(clippy::expect_used)] // INVARIANT: `vmo_object_make` kept the room
pub fn object_publish(
    reg: &mut Kobjs,
    table: &mut HandleTable,
    obj: ObjId,
    rights: Rights,
) -> Handle {
    table.insert(reg, obj, rights).expect("room was kept")
}

#[allow(clippy::expect_used)] // INVARIANT: the table's room was checked at the top
pub fn vmo_object_create_with(
    reg: &mut Kobjs,
    table: &mut HandleTable,
    id: crate::aspace::VmoRef,
    rights: Rights,
    q: &mut Quota,
) -> Result<Handle, Status> {
    create_room(reg, table, 1)?;
    q.objects_with(reg, 1, crate::job::VMO_RECORD_BYTES, abi::deny::VMO)?;
    let obj = q.make(reg, KObj::Vmo(id, 0));
    Ok(table.insert(reg, obj, rights).expect("room was checked"))
}

/// A VMO object with exactly `flags` (`vmo_obj`) and a handle carrying `rights`: how a test makes every flag combination (a call makes an object with none: the maker's SERVER is set by the claim).
#[allow(clippy::expect_used)] // INVARIANT: the table's room was checked at the top
pub fn vmo_object_create_flags(
    reg: &mut Kobjs,
    table: &mut HandleTable,
    (id, flags): (crate::aspace::VmoRef, u8),
    rights: Rights,
    q: &mut Quota,
) -> Result<Handle, Status> {
    create_room(reg, table, 1)?;
    q.objects_with(reg, 1, crate::job::VMO_RECORD_BYTES, abi::deny::VMO)?;
    let obj = q.make(reg, KObj::Vmo(id, flags));
    Ok(table.insert(reg, obj, rights).expect("room was checked"))
}

/// A File object over VMO `id` with `flags` (`file_obj`) and a handle carrying exactly `rights` (`file_create`, STR20): charged as one object and no page. The reference on the VMO is the caller's to have taken.
#[allow(clippy::expect_used)] // INVARIANT: the table's room was checked at the top
pub fn file_object_create(
    reg: &mut Kobjs,
    table: &mut HandleTable,
    (id, flags): (crate::aspace::VmoRef, u8),
    rights: Rights,
    q: &mut Quota,
) -> Result<Handle, Status> {
    let obj = file_object_make(reg, table, (id, flags), q)?;
    Ok(table.insert(reg, obj, rights).expect("room was kept"))
}

/// [`file_object_create`] in two steps, as [`vmo_object_make`] is for a VMO (`file_copy` finishes the copy in its family's section between the two): the object made and charged, with room kept in `table` for its
/// handle ([`object_publish`]). Nothing is made on an error.
pub fn file_object_make(
    reg: &mut Kobjs,
    table: &mut HandleTable,
    (id, flags): (crate::aspace::VmoRef, u8),
    q: &mut Quota,
) -> Result<ObjId, Status> {
    create_room(reg, table, 1)?;
    q.objects_with(reg, 1, crate::job::VMO_RECORD_BYTES, abi::deny::VMO)?;
    Ok(q.make(reg, KObj::File(id, flags)))
}

/// Job `id`'s one object (JBO1, OD336 (1)), made for a job that has none (`job_create`'s new job; the root job's is made once at boot with no handle,
/// [`job_object_make`]), with a handle in `table` carrying `rights`; the object takes over the caller's use of the record. A job that has an object
/// already is refused (BAD_STATE, a kernel bug, debug-asserted): another handle to a job is a duplicate, a transfer, or [`job_handle_to`].
#[allow(clippy::expect_used)] // INVARIANT: the table's room was checked at the top
pub fn job_object_create(
    reg: &mut Kobjs,
    table: &mut HandleTable,
    id: JobId,
    rights: Rights,
    q: &mut Quota,
) -> Result<Handle, Status> {
    create_room(reg, table, 1)?;
    let obj = job_object_body(reg, id, q, crate::name::DisplayName::EMPTY)?;
    Ok(table.insert(reg, obj, rights).expect("room was checked"))
}

/// Job `id`'s one object with no handle: its creating reference is the caller's (the root job's object, made once at boot, whose reference the kernel
/// keeps for good: `ksys::roots::make_root_job`). As [`job_object_create`] otherwise.
pub fn job_object_make(
    reg: &mut Kobjs,
    id: JobId,
    q: &mut Quota,
    name: crate::name::DisplayName,
) -> Result<ObjId, Status> {
    reg.admit(1)?;
    job_object_body(reg, id, q, name)
}

/// The kernel bytes a job object is charged (KLIM1): [`crate::job::JOB_RECORD_BYTES`], the job's slot and its place in its parent's list; the root job's slot is the
/// table's first, made at boot with the table, so its object pays none (and is credited none).
fn job_record_bytes(id: JobId) -> u64 {
    if id == JobId::ROOT {
        0
    } else {
        crate::job::JOB_RECORD_BYTES
    }
}

/// The object of [`job_object_create`] and [`job_object_make`]: charged, made, and named by its job's head (`Jobs::object_made`, a take of the ledger
/// of its own after the object is made and before its first handle exists).
///
/// The object starts with `name` (T347: the root job's is `abinitio`), set as the object is made, under the registry's hold on it (`OBJ`, as `object_set_name` takes it, NM1), before
/// any handle to it exists.
fn job_object_body(
    reg: &mut Kobjs,
    id: JobId,
    q: &mut Quota,
    name: crate::name::DisplayName,
) -> Result<ObjId, Status> {
    if q.jobs.heads().obj(id).is_some() {
        // (a job has one object, JBO1: a second is refused before anything is taken)
        return Err(Status::BadState);
    }
    q.objects_with(reg, 1, job_record_bytes(id), abi::deny::JOB)?;
    let no_processes = q.jobs.at(|j| j.usage(id).is_none_or(|u| u.processes == 0));
    let obj = q.make(
        reg,
        KObj::Job(JobObj {
            id,
            no_processes,
            exc: None,
            name,
        }),
    );
    // (LGS3: the head shows what the object shows before the object is named by it, so a process create or end that runs `sync_np` from now on
    // compares against the object's flag; the sync after it catches a change of the count between the read above and the naming)
    q.jobs.heads().set_np_shown(id, no_processes);
    if q.jobs.at(|j| j.object_made(id, obj)) {
        // (a host world's job that counted processes before its object: its structure reference at once, `Jobs::object_made`; after the ledger's take)
        reg.retain(obj);
    }
    sync_job_signals(reg, &mut *q.jobs, id);
    Ok(obj)
}

/// Another handle in `table`, carrying `rights`, to job `id`'s one object (`ksys::roots::give_root_job`; the host tests' second name for a job): a
/// counted reference taken from the head's name, which the caller keeps alive (the reader rule, `crate::jobhead`: for the root's, the kernel's permanent
/// reference). QUOTA when the table is full, NO_MEMORY when its room cannot be made, BAD_STATE when the job has no object; nothing changes on an error.
pub fn job_handle_to(
    reg: &mut Kobjs,
    table: &mut HandleTable,
    heads: &crate::jobhead::JobHeads,
    id: JobId,
    rights: Rights,
) -> Result<Handle, Status> {
    let obj = heads.obj(id).ok_or(Status::BadState)?;
    if table.room() < 1 {
        return Err(Status::Quota);
    }
    table.reserve(1).map_err(|_| Status::NoMemory)?;
    if !reg.retain(obj) {
        return Err(Status::BadState);
    }
    match table.insert(reg, obj, rights) {
        Ok(h) => Ok(h),
        Err(e) => {
            reg.release(obj);
            Err(e)
        }
    }
}

/// One more process or child job object in `job` (JBO1, OD336 (2): `JobHeads::up`), at the creation's admission, in the section that resolved the name
/// the creation came through and while that name holds (the caller's `HT` with the handle in it, the caller's own process in the job, or the kernel's
/// permanent reference to the root's object): when this is the first, the structure reference is a counted reference taken through the head's name,
/// which that holder keeps alive (the reader rule, `crate::jobhead`). BAD_HANDLE when the object is gone (not reached: the holder keeps it). Given back
/// with [`job_direct_down`] on every refusal after it, and when what it counted ends.
pub fn job_direct_up(
    reg: &mut Kobjs,
    heads: &crate::jobhead::JobHeads,
    job: JobId,
) -> Result<(), Status> {
    let reg = core::cell::RefCell::new(reg);
    // (the name is read when the slow step asks for it, not before the fast step: an object made in between is the one retained)
    let taken = core::cell::Cell::new(None);
    let up = heads.up(
        job,
        &mut || match heads.obj(job) {
            None => crate::jobhead::Held::NoObject,
            Some(o) if reg.borrow_mut().retain(o) => {
                taken.set(Some(o));
                crate::jobhead::Held::Retained
            }
            Some(_) => crate::jobhead::Held::Gone,
        },
        &mut || {
            if let Some(o) = taken.get() {
                reg.borrow_mut().release(o);
            }
        },
    );
    if up {
        Ok(())
    } else {
        Err(Status::BadHandle)
    }
}

/// One process or child job object less in `job` (JBO1): at 0 the structure reference goes, through the registry's bounded release work (T206: the
/// object's destruction, if that was its last reference, is a burial the owner's cleanup finishes, never a nested chain here).
pub fn job_direct_down(reg: &mut Kobjs, heads: &crate::jobhead::JobHeads, job: JobId) {
    if heads.down(job) {
        // (the reference being released keeps the object, and so its head's name, alive until here)
        if let Some(o) = heads.obj(job) {
            reg.release_bounded(o, crate::object::RELEASE_UNITS);
        }
    }
}

/// A job object's destruction (JBO1, OD336; the owner's cleanup of a buried `KObj::Job`: the kernel's `bury` and the host harnesses'), in order, each
/// step its own take and nothing held between: its head names no object and its use of the record goes (`Jobs::object_gone`, one take of the ledger);
/// then its parent's `direct` goes down, which may release the parent's structure reference (and bury the parent's object in turn, for the same
/// cleanup's next round). Allocates nothing (KT9).
///
/// JBO2: first of all, the body's exception channel end is taken out with it and the head's mirror bit cleared (the destroyer owns the dead body: no
/// `OBJ` guards it any more, and no other writer reaches it), before the head names no object; the end is returned, and the destroyer closes it after
/// the arm's other steps (`ksys::job_object_destroyed`: `close_bounded` on the kernel's table). The channel holds its own use of the record (its charge).
#[must_use = "the job's exception channel end, for the destroyer to close"]
pub fn job_object_gone(reg: &mut Kobjs, jobs: &mut dyn JobsAt, j: &JobObj) -> Option<Handle> {
    if j.exc.is_some() {
        jobs.heads().set_channel(j.id, false);
    }
    // (the parent read first: the release may free the record and reset its head)
    let parent = jobs.heads().parent(j.id);
    jobs.at(|l| l.object_gone(j.id));
    if let Some(p) = parent {
        job_direct_down(reg, jobs.heads(), p);
    }
    j.exc
}

/// The kernel's end of job object `obj`'s exception channel (JBO2), read under its `OBJ` (`None`: it has none, or `obj` is no live job object). The
/// caller holds `obj` alive (a fault: a process of the job or below it; JBO1's reader rule) or found it under the ledger's lock (a reap, a scan), in
/// which case a dead or reused slot answers `None` (the generation).
#[inline(never)]
pub fn job_exc(reg: &Registry<KObj>, obj: ObjId) -> Option<Handle> {
    reg.with_obj(obj, |o| match o {
        KObj::Job(j) => j.exc,
        _ => None,
    })
    .flatten()
}

/// The job a handle names with `need` (`job_of`'s errors and their order), its object and its exception channel end, in one take of the object's `OBJ`
/// (the channel calls' target, JBO2).
#[inline(never)]
pub fn job_exc_of(
    reg: &Registry<KObj>,
    table: &dyn Lookup,
    h: Handle,
    need: Rights,
) -> Result<(JobId, ObjId, Option<Handle>), Status> {
    let (_, r) = resolve_with_id(
        reg,
        table,
        h,
        Some(abi::info::kind::JOB),
        need,
        |o, id| match o {
            KObj::Job(j) => Ok((j.id, id, j.exc)),
            _ => Err(Status::WrongType),
        },
    )?;
    r
}

/// Store `new` as job object `obj`'s exception channel end in place of `expected` (the end the caller tested: its user end closed, or none) and return
/// it, in one take of its `OBJ`, with the head's mirror bit and count (JBO2; the channel call's install, administrative): a compare-and-set, so an end
/// another call installed since the test is never replaced unseen. An end the reaper took out since the test (its user end closed) is as `expected`:
/// the job has none, and there is nothing to close. The caller closes the old end after this take, never under it (the channel's `OBJ`
/// is another object's lock). BAD_STATE when `obj` is no live job object or it holds another end than `expected` (nothing changed).
#[inline(never)]
pub fn job_set_exc(
    reg: &Registry<KObj>,
    heads: &crate::jobhead::JobHeads,
    obj: ObjId,
    (expected, new): (Option<Handle>, Option<Handle>),
) -> Result<Option<Handle>, Status> {
    reg.with_obj(obj, |o| match o {
        KObj::Job(j) if j.exc == expected || j.exc.is_none() => {
            let old = core::mem::replace(&mut j.exc, new);
            heads.set_channel(j.id, new.is_some());
            Ok(old)
        }
        _ => Err(Status::BadState),
    })
    .unwrap_or(Err(Status::BadState))
}

/// Mark an exception channel install under way on job object `obj`, number `serial` (not 0), in one take of its `OBJ` (OLF4, P25). BAD_STATE when
/// one is already, or `obj` is no live job object.
pub fn job_begin_install(
    reg: &Registry<KObj>,
    heads: &crate::jobhead::JobHeads,
    obj: ObjId,
    serial: u64,
) -> Result<(), Status> {
    reg.with_obj(obj, |o| match o {
        KObj::Job(j) if heads.begin_install(j.id, serial) => Ok(()),
        _ => Err(Status::BadState),
    })
    .unwrap_or(Err(Status::BadState))
}

/// Install number `serial` on job `job` (object `obj`) is being undone: spawns stop counting it, and no second one starts until [`job_end_install`].
/// Nothing when the job's head no longer carries that number (the job went, and its slot may be another's).
pub fn job_refuse_install(
    reg: &Registry<KObj>,
    heads: &crate::jobhead::JobHeads,
    obj: ObjId,
    (job, serial): (JobId, u64),
) {
    if reg
        .with_obj(obj, |_| heads.refuse_install(job, serial))
        .is_none()
    {
        heads.refuse_install(job, serial); // (the object went)
    }
}

/// Install number `serial` on job `job` is over (nothing when the head no longer carries that number).
pub fn job_end_install(
    reg: &Registry<KObj>,
    heads: &crate::jobhead::JobHeads,
    obj: ObjId,
    (job, serial): (JobId, u64),
) {
    if reg
        .with_obj(obj, |_| heads.end_install(job, serial))
        .is_none()
    {
        heads.end_install(job, serial);
    }
}

/// Take job object `obj`'s exception channel end out if it is still `end` (the reap of an end whose peer closed, JBO2): the comparison and the take are
/// one take of its `OBJ`, so an end replaced since the reaper looked at it is left alone (the check-then-act of "peer closed" then "take out"). True:
/// taken (the head's bit and count cleared in the same take), and the caller closes `end` after it lets go.
#[inline(never)]
pub fn job_take_exc(
    reg: &Registry<KObj>,
    heads: &crate::jobhead::JobHeads,
    obj: ObjId,
    end: Handle,
) -> bool {
    reg.with_obj(obj, |o| match o {
        KObj::Job(j) if j.exc == Some(end) => {
            j.exc = None;
            heads.set_channel(j.id, false);
            true
        }
        _ => false,
    })
    .unwrap_or(false)
}

/// Bring the NO_PROCESSES of the object of `job` and of each of its ancestors up to date with the ledger (T308; LGS3): called by the owner after a
/// process is made in `job` (`process_create`, the kernel's loader) and after the teardown of a process of `job` has credited its count and let its use
/// of the job go (`ksys::process_left_job`), while the process is still counted in its job's `direct` (JBO1): that count keeps the job's object alive and
/// each object on the line keeps its parent's, so each level's object and parent are read from the heads with no lock (the reader rule,
/// `crate::jobhead`). The job and everything below it have no process exactly when its process count, which counts the job and its descendants (J1),
/// is 0, and a process's count moves only those jobs; the teardown's credits come first, so the signal never rises before what the process was
/// charged is back. Each level is `JobHeads::sync_np`: the count read with no lock (the ledger's counter, `SeqCst`, never stocked) and compared with
/// what the head says the object shows; only a change takes the object's `OBJ` (the flag set in one take, its observers told by the commit), and the
/// count is read again after it. One lock at a time, none for a level whose signal does not change; proportional to the depth of the job (SCHED-SMP X4).
pub fn sync_job_signals(reg: &mut Kobjs, jobs: &mut dyn JobsAt, job: JobId) {
    // (no gate and no clone of the ledger's handle: the count is one load (`JobsAt::processes`), and the job objects' `OBJ` is never taken inside the
    // kernel's gate)
    let jobs: &dyn JobsAt = jobs;
    let heads = jobs.heads();
    let mut cur = Some(job);
    let mut steps = 0usize;
    while let Some(id) = cur {
        let count = || jobs.processes(id);
        heads.sync_np(id, &count, &mut |set| {
            let Some(o) = heads.obj(id) else { return false };
            obj_settled(reg, o, |obj| match obj {
                KObj::Job(j) => {
                    let want = set();
                    if j.no_processes != want {
                        j.no_processes = want;
                        Some(((), 0))
                    } else {
                        None
                    }
                }
                _ => None,
            });
            true
        });
        steps = steps.saturating_add(1);
        cur = if steps >= crate::job::JOB_DEPTH_MAX as usize {
            None
        } else {
            heads.parent(id)
        };
    }
}

/// A memory-pressure object at `level` (the level the ledger last showed), with a handle carrying `Rights::PRESSURE` (T320, OD236 (4)): charged to the caller's
/// job as an object, and listed under that job (ORG2, K18: the job tree holds the list, [`crate::job::Jobs::pressure_add`]; an object charged to no one is
/// listed under the root). The caller has checked the root resource (`resource_of`).
///
/// P16 (b): the object is listed, then stamped with the level the ledger is at **after** the insert, so a walk ([`sync_pressure_signals`]) that passed the
/// job before the insert leaves it at the level it was made at, which is the new one.
#[allow(clippy::expect_used)] // INVARIANT: the table's room was checked at the top
pub fn pressure_object_create_in(
    reg: &mut Kobjs,
    table: &mut HandleTable,
    level: crate::pressure::Level,
    q: &mut Quota,
) -> Result<Handle, Status> {
    create_room(reg, table, 1)?;
    q.objects(reg, 1, abi::deny::PRESSURE)?;
    // (the list is the ledger's, and a destruction unlists through the ledger the registry has bound: an uncharged object's quota binds it here)
    if reg.ledger().is_none() {
        q.jobs.at(|j| reg.bind_ledger_late(j));
    }
    let list_job = q.job().unwrap_or(JobId::ROOT);
    let obj = q.make(reg, KObj::Pressure(PressureObj { level }));
    if let Err(e) = q.jobs.at(|j| j.pressure_add(list_job, obj)) {
        // (no room for the list: the object goes again, its charge credited as any object's)
        reg.release(obj);
        return Err(match e {
            crate::job::JobError::NoCommit => Status::NoMemory,
            _ => Status::BadState,
        });
    }
    // (the level is read under the object's own `OBJ`, after the insert: a walk that moves the object to a newer level cannot then be overwritten by an older one)
    let jobs = &mut *q.jobs;
    obj_settled(reg, obj, |o| match o {
        KObj::Pressure(p) => {
            let now = jobs.at(|j| j.pressure_level());
            (p.level != now).then(|| {
                p.level = now;
                ((), 0)
            })
        }
        _ => None,
    });
    Ok(table
        .insert(reg, obj, Rights::PRESSURE)
        .expect("room was checked"))
}

/// Bring every pressure object up to date with `level` (T320): the walk of the collector's thread (ORG2, K18, P16), run when the level the ledger and the
/// frame allocator noted differs from the one the objects show; the caller sets the shown level when it returns. For each job in turn it copies up to 16 listed
/// objects under the job's lock ([`crate::job::Jobs::pressure_next`]) and lets the lock go, then settles each under its own `OBJ` (settled, so its observers
/// are told once per change): an object destroyed meanwhile names no live object (its generation moved on) and is skipped. Reads no lock of the ledger
/// or the frames: `level` is the cell's word. One walker at a time.
pub fn sync_pressure_signals(
    reg: &mut Kobjs,
    jobs: &mut dyn JobsAt,
    level: crate::pressure::Level,
) {
    sync_pressure_view(&mut reg.view(), jobs, level, &mut |_| {});
}

/// [`sync_pressure_signals`] over a view of the registry's shared part and an answer of the caller's (ORG3: the collector thread's walk, which holds no
/// No registry owner: its own answer collects the wakes, made after its lock).
pub fn sync_pressure_view(
    v: &mut crate::observe::View<'_, KObj>,
    jobs: &mut dyn JobsAt,
    level: crate::pressure::Level,
    before_step: &mut dyn FnMut(&mut crate::observe::Answer),
) {
    let mut cursor = crate::job::PressureCursor::start();
    loop {
        let mut batch = [ObjId::from_parts(0, 0); PRESSURE_BATCH];
        let n = jobs.at(|j| j.pressure_next(&mut cursor, &mut batch));
        if n == 0 && cursor.ended() {
            return;
        }
        for &o in batch.iter().take(n) {
            v.with_pair_settled(o, None, |_, s, _| match s.obj.as_mut() {
                Some(KObj::Pressure(p)) if p.level != level => {
                    p.level = level;
                    Settled {
                        out: Some(()),
                        changed: true,
                        asserted: 0,
                        arrived: None,
                    }
                }
                _ => refused(None),
            });
        }
        // (KLIM1, KW1: a preemption point between two steps of 256 looks and takes; the caller makes the wakes so far before it, since a chain of
        // wakes must not cross one, `Answer::drain_wakes`)
        before_step(v.answer());
        jobs.step_point();
    }
}

/// How many pressure objects a walk copies out of a job's list at a time (under that job's lock).
const PRESSURE_BATCH: usize = 16;

/// A new timer, homed on the calling hart, with a handle carrying `Rights::TIMER` (OF1): charged to `q`'s job as an object (and for its entry's room in every
/// hart's queue, `timer::record_bytes`), under the creation policy's TIMER bit. The room in every hart's queue is made here (`Queues::reserve_one`), the one
/// place a timer can say NO_MEMORY; everything after allocates nothing. The slack starts at the creating thread's (`env.slack`, SCHED-SMP-SPEC 4.11, amendment
/// 2026-12-03). The timer's state is its object's body; its entry is made on its home hart under the object's `OBJ`, then that hart's `TIMERQ`.
#[allow(clippy::expect_used)] // INVARIANT: the table's room was checked at the top
pub fn timer_create_in(
    reg: &mut Kobjs,
    table: &mut HandleTable,
    env: &crate::timer::Env,
    q: &mut Quota,
) -> Result<Handle, Status> {
    create_room(reg, table, 1)?;
    reg.timers.reserve()?;
    if let Err(e) = q.objects_with(reg, 1, crate::timer::record_bytes(), abi::deny::TIMER) {
        reg.timers.unreserve();
        return Err(e);
    }
    let obj = q.make(
        reg,
        KObj::Timer(TimerObj {
            timer: crate::timer::Timer::new(env.hart, env.slack),
            name: crate::name::DisplayName::EMPTY,
        }),
    );
    if let Some(qs) = reg.timers.queues() {
        with_timer(reg, obj, |t| t.timer.enter(qs, obj));
    }
    Ok(table
        .insert(reg, obj, Rights::TIMER)
        .expect("room was checked"))
}

/// Run `f` on the timer behind a handle that carries `need` (BAD_HANDLE, WRONG_TYPE, ACCESS_DENIED), under the timer's `OBJ`, with the queues (`f` takes a
/// hart's `TIMERQ` under it, one at a time): its object and what `f` returned. One take of the object's lock (OSP4: one take per logical operation).
fn timer_with<R>(
    reg: &Registry<KObj>,
    table: &dyn Lookup,
    h: Handle,
    need: impl Into<Need<kind::Timer>>,
    f: impl FnOnce(&mut crate::timer::Timer, &crate::timer::Queues, ObjId) -> R,
) -> Result<(ObjId, R), Status> {
    let qs = reg.timers.queues();
    // (the table is looked at once: the id comes with the object, under its lock)
    let (r, out) = resolve_with_id(
        reg,
        table,
        h,
        Some(abi::info::kind::TIMER),
        need.into().rights(),
        |o, id| match (o, qs) {
            (KObj::Timer(t), Some(qs)) => Ok(f(&mut t.timer, qs, id)),
            _ => Err(Status::WrongType),
        },
    )?;
    Ok((r.id, out?))
}

/// [`timer_with`] for a change: `f` answers what it returns and `Some(asserted)` when the timer's signal changed (or was asserted), and the timer's word is
/// stored and its observers told **in the same take** (OSP4 review finding 4). `f` is given the registry's timers too (a CPU clock's time).
fn timer_with_settled<R>(
    reg: &mut Kobjs,
    table: &dyn Lookup,
    h: Handle,
    need: impl Into<Need<kind::Timer>>,
    f: impl FnOnce(
        &mut crate::timer::Timer,
        &crate::timer::Queues,
        ObjId,
        &crate::timer::TimerSet,
    ) -> (R, Option<u32>),
) -> Result<(ObjId, R), Status> {
    resolve_settled_id(
        &mut reg.view(),
        table,
        h,
        Some(abi::info::kind::TIMER),
        need.into().rights(),
        |timers, o, id| match (o, timers.queues()) {
            (KObj::Timer(t), Some(qs)) => Ok(f(&mut t.timer, qs, id, timers)),
            _ => Err(Status::WrongType),
        },
    )
}

/// The timer behind a handle that carries `need` (BAD_HANDLE, WRONG_TYPE, ACCESS_DENIED): its object.
fn timer_of(
    reg: &Registry<KObj>,
    table: &dyn Lookup,
    h: Handle,
    need: impl Into<Need<kind::Timer>>,
) -> Result<ObjId, Status> {
    timer_with(reg, table, h, need, |_, _, _| ()).map(|(o, ())| o)
}

/// The handle checks of `timer_set` alone (BAD_HANDLE, WRONG_TYPE, ACCESS_DENIED), before the record is read: the record's errors come after them.
pub fn timer_set_check(reg: &Registry<KObj>, table: &dyn Lookup, h: Handle) -> Result<(), Status> {
    timer_of(reg, table, h, abi::rights::TimerRights::SET).map(|_| ())
}

/// The subject of a timer on a CPU clock, from the handle `h` the record names (OF2): a thread handle for `CLOCK_THREAD_CPU`, a process handle for
/// `CLOCK_PROCESS_CPU`, either with INSPECT. BAD_HANDLE, WRONG_TYPE (the other kind of object), ACCESS_DENIED (no INSPECT), NO_MEMORY (the process has no CPU clock:
/// the table of clocks was full when it was made). A subject that has ended is [`crate::timer::CpuSubject::Gone`].
fn cpu_subject_of(
    reg: &Registry<KObj>,
    table: &dyn Lookup,
    clock: u64,
    h: Handle,
) -> Result<crate::timer::CpuSubject, Status> {
    use crate::timer::CpuSubject;
    // (the subject is read under the object's lock; the right is checked after, in the same order: a kind that does not match is WRONG_TYPE first)
    let (r, subject) = resolve_with(reg, table, h, None, Rights::NONE, |o| match (clock, o) {
        (abi::timer::CLOCK_THREAD_CPU, KObj::Thread(t)) => Some(Ok(match t.tid {
            Some(tid) if !t.terminated && !t.gone => CpuSubject::Thread(tid),
            _ => CpuSubject::Gone,
        })),
        (abi::timer::CLOCK_PROCESS_CPU, KObj::Process(p)) => {
            Some(if p.terminated || p.clock == crate::cpuclock::RELEASED {
                Ok(CpuSubject::Gone)
            } else if p.clock == 0 {
                Err(Status::NoMemory)
            } else {
                Ok(CpuSubject::Process(p.clock))
            })
        }
        _ => None,
    })?;
    match subject {
        None => Err(Status::WrongType),
        Some(_) if !r.rights.contains(Rights::INSPECT) => Err(Status::AccessDenied),
        Some(found) => found,
    }
}

/// `timer_set` on a clock object (`CLOCK_WALL`, CLK1): the timer (SET), then the clock (INSPECT); `spec`'s deadline and period are wall times.
/// INVALID_ARGS for any other clock number. Answers **cancelled** (`true`) when the timer, set with `CANCEL_ON_SET`, had a step nobody had taken and
/// this set has the flag too. The change and its settle in one take of the timer's `OBJ`.
pub fn timer_set_wall_in(
    reg: &mut Kobjs,
    table: &dyn Lookup,
    h: Handle,
    env: &crate::timer::Env,
    (spec, clock, cancel_on_set): (crate::timer::Spec, u64, bool),
) -> Result<bool, Status> {
    timer_of(reg, table, h, abi::rights::TimerRights::SET)?;
    if spec.clock != abi::timer::CLOCK_WALL {
        return Err(Status::InvalidArgs);
    }
    let (at, last) = clock_of(reg, table, Handle(clock), Rights::INSPECT)?;
    let (_, cancelled) = timer_with_settled(
        reg,
        table,
        h,
        abi::rights::TimerRights::SET,
        |t, qs, id, timers| {
            let was = t.cpu_wait().map(|w| w.subject);
            let told = t.cancel_due();
            let (changed, cancelled) =
                t.set_wall(qs, id, env.hart, env.now, spec, at, last, cancel_on_set);
            // (a wall timer is in no CPU list: it leaves the bucket it was in, under the timer's `OBJ` still)
            if was.is_some() {
                timers.cpu_sync(id, was, t, None);
            }
            let up = t.signaled() && (!told || changed);
            (
                cancelled,
                changed.then_some(if up { signals::SIGNALED } else { 0 }),
            )
        },
    )?;
    Ok(cancelled)
}

/// `timer_set` on a CPU clock: the timer and its subject resolved, then the change (its own function: `timer_set_in`'s frame stays under the stack bound).
#[inline(never)]
fn timer_set_cpu_arm(
    reg: &mut Kobjs,
    table: &dyn Lookup,
    h: Handle,
    spec: crate::timer::Spec,
    subject: u64,
) -> Result<(ObjId, bool), Status> {
    let obj = timer_of(reg, table, h, abi::rights::TimerRights::SET)?;
    let sub = cpu_subject_of(reg, table, spec.clock, Handle(subject))?;
    let changed = timer_set_cpu(reg, obj, spec, sub)?;
    // (HR2: the thread was read before the timer was listed, and the sweep that ends it may have run between: read again. It is marked gone before that
    // sweep, so either the sweep found the record or this finds the mark. Threads only: a thread id is not used again, a process's clock is.)
    if let crate::timer::CpuSubject::Thread(tid) = sub {
        if matches!(
            cpu_subject_of(reg, table, spec.clock, Handle(subject)),
            Ok(crate::timer::CpuSubject::Gone)
        ) {
            cpu_subject_gone(reg, crate::timer::Subject::Thread(tid));
        }
    }
    Ok((obj, changed))
}

/// `timer_set` (OF1, OF2): the record's fields were read by the caller (`timer_set_check` first). INVALID_ARGS for a clock the kernel does not have, or a `subject`
/// on the monotonic clock; on a CPU clock the subject handle is resolved (`cpu_subject_of`) and the deadline is absolute CPU time of the subject; NO_MEMORY if the room for the
/// timer's places in the CPU list cannot be made (there is no count to be QUOTA at: the timer paid for them when it was made, KLIM2). Nothing changes on an error. The signal changing is touched, so waiters and ports see it in the same commit. On the
/// monotonic clock: one take of the timer's `OBJ`, and under it its old hart's `TIMERQ`, then (if it moves) the calling hart's.
pub fn timer_set_in(
    reg: &mut Kobjs,
    table: &dyn Lookup,
    h: Handle,
    env: &crate::timer::Env,
    (spec, subject): (crate::timer::Spec, u64),
) -> Result<(), Status> {
    let (obj, changed) = match spec.clock {
        abi::timer::CLOCK_MONOTONIC if subject == 0 => timer_set_mono(reg, table, h, env, spec)?,
        abi::timer::CLOCK_THREAD_CPU | abi::timer::CLOCK_PROCESS_CPU => {
            timer_set_cpu_arm(reg, table, h, spec, subject)?
        }
        _ => {
            timer_of(reg, table, h, abi::rights::TimerRights::SET)?;
            return Err(Status::InvalidArgs);
        }
    };
    // (the change was settled in its own take: `timer_set_mono`, `timer_set_cpu`)
    let _ = (obj, changed);
    Ok(())
}

/// `timer_set` on the monotonic clock over a view (the hot call's, OSP7: no `OBJ0`): one take of the timer's `OBJ` and under it its hart queues'
/// `TIMERQ`s, as `timer_set_mono`. `Ok(None)` and nothing changed when the timer is on a CPU clock now (its leaving the CPU list is the registry's: the
/// full path's); else whether the signal changed.
pub(crate) fn timer_set_mono_view(
    v: &mut View<'_, KObj>,
    table: &dyn Lookup,
    h: Handle,
    env: &crate::timer::Env,
    spec: crate::timer::Spec,
) -> Result<Option<bool>, Status> {
    resolve_settled_id(
        v,
        table,
        h,
        Some(abi::info::kind::TIMER),
        Need::<kind::Timer>::from(abi::rights::TimerRights::SET).rights(),
        |timers, o, id| match (o, timers.queues()) {
            (KObj::Timer(t), _) if t.timer.on_cpu_clock() => Ok((None, None)),
            (KObj::Timer(t), Some(qs)) => {
                let c = t.timer.set(qs, id, env.hart, env.now, spec);
                Ok((Some(c), c.then_some(signals::SIGNALED)))
            }
            _ => Err(Status::WrongType),
        },
    )
    .map(|(_, r)| r)
}

/// `timer_set` on the monotonic clock: one take of the timer's `OBJ` (a frame of its own: KT13). Its object and whether the signal changed.
#[inline(never)]
fn timer_set_mono(
    reg: &mut Kobjs,
    table: &dyn Lookup,
    h: Handle,
    env: &crate::timer::Env,
    spec: crate::timer::Spec,
) -> Result<(ObjId, bool), Status> {
    // (the set and its settle in one take of the timer's lock, OSP4 review finding 4; WOB3: a deadline already reached fires in this call, SIGNALED
    // asserted, up or not)
    let (obj, changed) = timer_with_settled(
        reg,
        table,
        h,
        abi::rights::TimerRights::SET,
        |t, qs, id, timers| {
            let was = t.cpu_wait().map(|w| w.subject);
            let c = t.set(qs, id, env.hart, env.now, spec);
            // (a monotonic timer is in no CPU list: it leaves the bucket it was in, under the timer's `OBJ` still: body and list are one step)
            if was.is_some() {
                timers.cpu_sync(id, was, t, None);
            }
            (c, c.then_some(signals::SIGNALED))
        },
    )?;
    Ok((obj, changed))
}

/// `timer_set_cpu`'s change under the timer's `OBJ` (a frame of its own: KT13), the CPU list following it in the same hold: whether the signal changed.
#[inline(never)]
fn timer_set_cpu_body(
    reg: &mut Kobjs,
    obj: ObjId,
    spec: crate::timer::Spec,
    plan: crate::timer::CpuPlan,
) -> Result<bool, Status> {
    // (the set and its settle in one take of the timer's lock: OSP4 review finding 4)
    reg.with_pair_settled(obj, None, |cx, s, _| {
        let (Some(KObj::Timer(t)), Some(qs)) = (s.obj.as_mut(), cx.timers.queues()) else {
            return refused(None);
        };
        let was = t.timer.cpu_wait().map(|w| w.subject);
        let mut c = t.timer.set_cpu(qs, obj, spec, plan);
        let w = t.timer.cpu_wait();
        // (the list follows the body under the same `OBJ`; a subject that ended since the plan takes no record: the timer fires as the end of a subject fires it)
        if !cx.timers.cpu_sync(obj, was, &t.timer, Some(&plan)) {
            if let Some(w) = w {
                c |= t.timer.raise_gone(w.gen);
            }
        }
        Settled {
            out: Some(c),
            changed: c,
            asserted: signals::SIGNALED,
            arrived: None,
        }
    })
    .flatten()
    .ok_or(Status::BadHandle)
}

/// `timer_set` of timer `obj` on a CPU clock whose subject is resolved: the plan (the room made, the subject's clock read) before the timer changes, the change
/// under its `OBJ`, and the CPU list after it. Whether the signal changed.
fn timer_set_cpu(
    reg: &mut Kobjs,
    obj: ObjId,
    spec: crate::timer::Spec,
    sub: crate::timer::CpuSubject,
) -> Result<bool, Status> {
    let plan = reg.timers.cpu_plan(obj, spec, sub)?;
    let changed = timer_set_cpu_body(reg, obj, spec, plan).inspect_err(|_| {
        // (no timer to change: the place the plan took goes back)
        reg.timers.cpu_release(&plan);
    })?;
    Ok(changed)
}

/// `timer_set` on a CPU clock whose subject the caller already has (the kernel's own self-tests, which hold no handle to a thread): the same call after the
/// handle is resolved.
pub fn timer_set_cpu_in(
    reg: &mut Kobjs,
    table: &dyn Lookup,
    h: Handle,
    spec: crate::timer::Spec,
    subject: crate::timer::CpuSubject,
) -> Result<(), Status> {
    let obj = timer_of(reg, table, h, abi::rights::TimerRights::SET)?;
    // (settled in the set's own take, SIGNALED asserted: WOB3)
    timer_set_cpu(reg, obj, spec, subject)?;
    Ok(())
}

/// `timer_cancel` (OF1): disarm, clear the signal and the count. The timer's `OBJ`, then its hart's `TIMERQ` (a new generation: a pop of the old arming
/// raises nothing, TM1).
pub fn timer_cancel_in(reg: &mut Kobjs, table: &dyn Lookup, h: Handle) -> Result<(), Status> {
    timer_with_settled(
        reg,
        table,
        h,
        abi::rights::TimerRights::SET,
        |t, qs, id, timers| {
            let was = t.cpu_wait().map(|w| w.subject);
            let changed = t.cancel(qs, id);
            timers.cpu_sync(id, was, t, None); // (the list follows the body under the same `OBJ`)
            ((), changed.then_some(0))
        },
    )?;
    Ok(())
}

/// `timer_take` (OF1): the expirations since the last set or take, and clear them (the signal goes down). The timer's `OBJ`, then its hart's `TIMERQ` (and,
/// for a periodic timer re-homed on the calling hart, that hart's after it). For a `CANCEL_ON_SET` timer see [`timer_take_answer_in`].
pub fn timer_take_in(
    reg: &mut Kobjs,
    table: &dyn Lookup,
    h: Handle,
    env: &crate::timer::Env,
) -> Result<u64, Status> {
    timer_take_answer_in(reg, table, h, env).map(|(n, _)| n)
}

/// `timer_take`'s whole answer: `(expirations, cancelled)`. A `CANCEL_ON_SET` timer whose clock has stepped since it last answered answers
/// `(0, true)`, once for all the steps so far, and keeps its expiry for the take after.
pub fn timer_take_answer_in(
    reg: &mut Kobjs,
    table: &dyn Lookup,
    h: Handle,
    env: &crate::timer::Env,
) -> Result<(u64, bool), Status> {
    let (_, r) = timer_with_settled(
        reg,
        table,
        h,
        abi::rights::TimerRights::SET,
        |t, qs, id, timers| {
            if t.take_cancelled(qs, id) {
                return ((0, true), Some(0));
            }
            let now = timers.clock_time(t, env.now);
            let was = t.cpu_wait().map(|w| w.subject);
            let told = t.cancel_due();
            let (n, changed) = t.take_on(qs, id, env.hart, now);
            timers.cpu_sync(id, was, t, None); // (the list follows the body under the same `OBJ`)
                                               // (a step that arrived while a periodic timer was re-homed raises the signal)
            let up = !told && t.cancel_due();
            (
                (n, false),
                (changed || up).then_some(if up { signals::SIGNALED } else { 0 }),
            )
        },
    )?;
    Ok(r)
}

/// What `object_get_info`'s TIMER topic shows of the timer behind `h` (needs INSPECT).
pub fn timer_reading(
    reg: &Registry<KObj>,
    table: &dyn Lookup,
    h: Handle,
    now: u64,
) -> Result<crate::timer::Reading, Status> {
    let timers = &reg.timers;
    timer_with(reg, table, h, Rights::INSPECT, |t, _, _| {
        t.reading(timers.clock_time(t, now))
    })
    .map(|(_, r)| r)
}

/// The hart timer `id` is homed on (where it fires; `None`: not a live timer).
pub fn timer_hart(reg: &Registry<KObj>, id: ObjId) -> Option<usize> {
    with_timer(reg, id, |t| t.timer.hart())
}

/// An expiry's second step for each timer `popped` names (the first was `Queues::pop`, under its hart's `TIMERQ`, which is let go): under the timer's `OBJ`,
/// its signal goes up if the arming popped is still its arming (`Timer::raise`: a timer set again, cancelled or taken since raises nothing, and a destroyed
/// one is not found; TM1). The ones raised are named in `fired`; how many. Takes no `TIMERQ` and allocates nothing.
pub fn timers_raise(
    reg: &Registry<KObj>,
    popped: &[Option<crate::timer::Popped>],
    now: u64,
    fired: &mut [Option<ObjId>],
) -> usize {
    let Some(qs) = reg.timers.queues() else {
        return 0;
    };
    let mut n = 0;
    for p in popped.iter().flatten() {
        if with_timer(reg, p.obj, |t| t.timer.raise(qs, p.obj, p.gen, now)) == Some(true) {
            if let Some(f) = fired.get_mut(n) {
                *f = Some(p.obj);
                n = n.saturating_add(1);
            }
        }
    }
    n
}

/// Both steps of an expiry on hart `hart` at `now`, with no `&mut` registry (the concurrency tests run it beside the calls): the hart's `TIMERQ` to pop what is
/// due, let go, then each timer's `OBJ` to raise it (`timers_raise`). The ones raised are named in `fired` (at most a batch); how many. Under the negative
/// control `fault-timer-raise-under-timerq` the raise runs with the `TIMERQ` still held, the order a set's `OBJ` then `TIMERQ` deadlocks against.
pub fn timers_expire_locked(
    reg: &Registry<KObj>,
    hart: usize,
    now: u64,
    fired: &mut [Option<ObjId>; crate::timer::BATCH],
) -> usize {
    let Some(qs) = reg.timers.queues() else {
        return 0;
    };
    let mut popped = [None; crate::timer::BATCH];
    #[cfg(feature = "fault-timer-raise-under-timerq")]
    {
        let mut n = 0;
        qs.pop_raising(hart, now, &mut popped, &mut |p| {
            if with_timer(reg, p.obj, |t| t.timer.raise(qs, p.obj, p.gen, now)) == Some(true) {
                if let Some(f) = fired.get_mut(n) {
                    *f = Some(p.obj);
                    n = n.saturating_add(1);
                }
            }
        });
        n
    }
    #[cfg(not(feature = "fault-timer-raise-under-timerq"))]
    {
        let k = qs.pop(hart, now, &mut popped);
        timers_raise(reg, popped.get(..k).unwrap_or(&[]), now, fired)
    }
}

/// The timer interrupt of hart `hart` at `now` (OF1): the timers at the top of its queue whose deadline has passed fire (their signal goes up), at most one
/// batch, in two steps (`timers_expire_locked`). Every one raised is touched, so the wake commit that follows (the caller's) ends the waits on it and makes the
/// ports' bindings ready in the same critical section (W1'). Returns how many fired; a full batch means more may be due (the hart's hint still says so, and
/// the next interrupt takes them). Allocates nothing.
pub fn timers_expire(reg: &mut Kobjs, hart: usize, now: u64) -> usize {
    let Some(qs) = reg.timers.queues().cloned() else {
        return 0;
    };
    let mut popped = [None; crate::timer::BATCH];
    let k = qs.pop(hart, now, &mut popped);
    timers_raise_settled(reg, popped.get(..k).unwrap_or(&[]), now)
}

/// The expiry's second step as the kernel runs it (its tick holds the registry): each popped timer, under its `OBJ`, raised if its arming is the one
/// popped (TM1) and, **in the same take**, its word stored and its observers told (WOB3: each expiry asserts SIGNALED; OSP4 review finding 4). How many
/// were raised. `timers_raise` is the raise alone, for a caller with no `&mut` registry (the concurrency tests, which do not look at the answer).
pub fn timers_raise_settled(
    reg: &mut Kobjs,
    popped: &[Option<crate::timer::Popped>],
    now: u64,
) -> usize {
    timers_raise_in(&mut reg.view(), popped, now)
}

/// `timers_raise_settled` over a view (the registry's own, or the tick's, which holds no `OBJ0` and collects into its hart's interrupt answer: OSP7).
/// Allocates nothing: a wake the answer has no room for flags its observer's record owed (`Answer::owed`).
pub fn timers_raise_in(
    v: &mut View<'_, KObj>,
    popped: &[Option<crate::timer::Popped>],
    now: u64,
) -> usize {
    let mut n = 0usize;
    for p in popped.iter().flatten() {
        let up = v
            .with_pair_settled(p.obj, None, |cx, s, _| {
                let raised = match (s.obj.as_mut(), cx.timers.queues()) {
                    (Some(KObj::Timer(t)), Some(qs)) => t.timer.raise(qs, p.obj, p.gen, now),
                    _ => false,
                };
                Settled {
                    out: raised,
                    changed: raised,
                    asserted: signals::SIGNALED,
                    arrived: None,
                }
            })
            .unwrap_or(false);
        if up {
            n = n.saturating_add(1);
        }
    }
    n
}

/// A hart's charge found a CPU clock at its alarm (OF2): the timers on CPU clocks whose deadline has been reached fire (their signal goes up), at most one batch;
/// every one is touched, as `timers_expire`'s are. Two steps: the CPU list's buckets (one at a time, no registry lock) name what is due, then each timer's `OBJ` raises
/// it and the list follows it. Returns how many were due: a full batch, or a walk of the subjects not finished, means more may be (the caller raises the hart's hit
/// again: [`cpu_timers_expire_again`]). This one is the whole walk, for the callers that want every due timer: it goes on until the walk is finished.
#[doc(hidden)] // (the host tests': the whole walk in one call, which no kernel path may make)
pub fn cpu_timers_expire(reg: &mut Kobjs) -> usize {
    let mut total = 0usize;
    let mut hits = crate::cpuclock::CpuHits::all();
    let mut v = reg.view();
    while hits.any() {
        let (n, again) = cpu_timers_expire_again(&mut v, hits);
        total = total.saturating_add(n);
        hits = again;
    }
    total
}

/// `cpu_timers_expire` over a view, for the subjects `hits` names (a walk of every subject if it names none), with no `&mut` registry: the timer interrupt's (K19: it
/// holds no `OBJ0`, takes the subjects' buckets one at a time, and collects its wakes into the hart's interrupt answer). Allocates nothing. A hit that names no
/// subject walks the subjects, a budget at a time (`timer::SCAN_SUBJECTS`).
pub fn cpu_timers_expire_in(v: &mut View<'_, KObj>, hits: crate::cpuclock::CpuHits) -> usize {
    cpu_timers_expire_again(v, hits).0
}

/// `cpu_timers_expire_in`, and the hit to raise again (the subjects with timers still due, and `walk` while the walk of every subject is unfinished): what the
/// timer interrupt puts back on its hart so that its next event is now. The work of one call is bounded as `CpuTimers::expire`'s.
pub fn cpu_timers_expire_again(
    v: &mut View<'_, KObj>,
    hits: crate::cpuclock::CpuHits,
) -> (usize, crate::cpuclock::CpuHits) {
    let mut out = [None; crate::timer::BATCH];
    let mut again = crate::cpuclock::CpuHits::NONE;
    let n = v.timers().expire_cpu_into(hits, &mut out, &mut again);
    cpu_timers_raise_each(v, out.get(..n).unwrap_or(&[]));
    (n, again)
}

/// The second step for each timer an expiry popped (a frame of its own: KT13).
#[inline(never)]
fn cpu_timers_raise_each(v: &mut View<'_, KObj>, popped: &[Option<crate::timer::Popped>]) {
    for p in popped.iter().flatten() {
        cpu_timer_raise_in(v, *p);
    }
}

/// A CPU expiry's second step for one timer (a frame of its own: KT13): under its `OBJ`, raised if its arming is the one popped, and the CPU list follows it in
/// the same hold (the bucket's lock is taken under the timer's: body and list are one step, so the syncs of one timer are in the order of its changes).
#[inline(never)]
fn cpu_timer_raise_in(v: &mut View<'_, KObj>, p: crate::timer::Popped) {
    // (the raise and its settle in one take of the timer's lock, OSP4 review finding 4; the CPU list follows it in the same hold)
    let r = v
        .with_pair_settled(p.obj, None, |cx, s, _| {
            let Some(KObj::Timer(t)) = s.obj.as_mut() else {
                return refused(None);
            };
            let was = t.timer.cpu_wait().map(|w| w.subject);
            let up = t.timer.raise_cpu(p.gen, p.gone);
            cx.timers.cpu_sync(p.obj, was, &t.timer, None);
            Settled {
                out: Some(()),
                changed: up,
                asserted: signals::SIGNALED,
                arrived: None,
            }
        })
        .flatten();
    // (a timer that is gone leaves the list with its record: the destruction's own sync may have run before)
    if r.is_none() {
        // (the object is gone, or is not a timer: the record, if it is still in the list, is found by its place in the buckets)
        v.timers().cpu_forget(p.obj, p.bucket);
    }
}

/// A thread or a process has ended (OF2): every timer set on its CPU clock fires once now and is disarmed, and is touched (`timer::TimerSet::subject_gone`).
pub fn cpu_subject_gone(reg: &mut Kobjs, subject: crate::timer::Subject) {
    cpu_subject_gone_with(reg, subject, &mut |_| true);
}

/// [`cpu_subject_gone`] with `between` run after each full batch, where no timer's lock is held: a subject can have as many timers as its job's memory pays
/// for, so the caller puts its preemption point there (KW1: the work of one step is one batch of 16). `between` says whether to go on: a caller that cannot
/// reach a preemption point where it is stops after one batch and finishes later, where it can (the call is idempotent).
pub fn cpu_subject_gone_with(
    reg: &mut Kobjs,
    subject: crate::timer::Subject,
    between: &mut dyn FnMut(&mut Kobjs) -> bool,
) {
    while subject_gone_batch(reg, subject) == crate::timer::BATCH {
        if !between(reg) {
            break;
        }
    }
}

/// One batch of [`cpu_subject_gone_with`]: how many timers fired (a frame of its own, for the batch they are collected in: KT13).
#[inline(never)]
fn subject_gone_batch(reg: &mut Kobjs, subject: crate::timer::Subject) -> usize {
    let mut out = [None; crate::timer::BATCH];
    let n = reg.timers.subject_gone(subject, &mut out);
    for p in out.iter().take(n).flatten() {
        // (the raise and its settle in one take: OSP4 review finding 4)
        obj_settled(reg, p.obj, |o| match o {
            KObj::Timer(t) => t.timer.raise_gone(p.gen).then_some(((), signals::SIGNALED)),
            _ => None,
        });
    }
    n
}

/// Move up to `budget` timers from hart `from`'s queue to `to`'s (a hart going offline, PM1; the kernel's idle step, which holds no `OBJ0`: F3): each
/// under its own `OBJ`, out of `from`'s `TIMERQ`, then into `to`'s, one at a time. Returns how many are left on `from`. Allocates nothing.
pub fn timers_migrate_in(v: &mut View<'_, KObj>, from: usize, to: usize, budget: usize) -> usize {
    let Some((harts, to)) = v.timers().queues().map(|qs| (qs.harts(), qs.ix(to))) else {
        return 0;
    };
    let homed = |v: &View<'_, KObj>| v.timers().queues().map_or(0, |qs| qs.homed(from));
    if from >= harts || to == from {
        return homed(v);
    }
    for _ in 0..budget {
        let Some(obj) = v.timers().queues().and_then(|qs| qs.last_on(from)) else {
            break;
        };
        // (a timer whose object is being destroyed leaves with it: the next call goes on)
        let moved = v.with_pair_settled(obj, None, |cx, s, _| {
            let (moved, up) = match (s.obj.as_mut(), cx.timers.queues()) {
                (Some(KObj::Timer(t)), Some(qs)) => {
                    let told = t.timer.cancel_due();
                    let moved = t.timer.carry(qs, obj, from, to);
                    (moved, !told && t.timer.cancel_due())
                }
                _ => (false, false),
            };
            Settled {
                out: moved,
                changed: up,
                asserted: signals::SIGNALED,
                arrived: None,
            }
        });
        if moved != Some(true) {
            break;
        }
    }
    homed(v)
}

/// The timers' invariants across their objects (the tests' audit; walks the live objects, so it allocates): the table's own (`TimerSet::audit`), every timer's
/// entry agrees with its body (the generation, the keys, the hart), its CPU-list record does, and the queues hold exactly the timers that exist.
#[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under (the tests' oracle)
pub fn timers_audit(reg: &Registry<KObj>) -> Result<(), alloc::string::String> {
    reg.timers.audit()?;
    let Some(qs) = reg.timers.queues() else {
        return Ok(());
    };
    let mut n = 0usize;
    for &id in reg.live_ids().iter() {
        let r = with_timer(reg, id, |t| {
            t.timer.check(qs, id, false)?;
            let (got, want) = (reg.timers.cpu_entry(id), t.timer.cpu_wait());
            if got != want {
                return Err(alloc::format!(
                    "timer {id:?}: CPU list {got:?}, the body wants {want:?}"
                ));
            }
            Ok(())
        });
        if let Some(r) = r {
            r?;
            n = n.saturating_add(1);
        }
    }
    let homed: usize = (0..qs.harts()).map(|h| qs.homed(h)).sum();
    if n != qs.live() || homed != n {
        return Err(alloc::format!(
            "{n} timers, {} counted, {homed} in the queues",
            qs.live()
        ));
    }
    Ok(())
}

/// The job behind a job handle that carries `need`.
pub fn job_of(
    reg: &Registry<KObj>,
    table: &dyn Lookup,
    h: Handle,
    need: impl Into<Need<kind::Job>>,
) -> Result<JobId, Status> {
    crate::ipc_dev::job_of_cells(&**reg.cells(), table, h, need)
}

/// The job a creating call charges (AC4, SYSCALLS.md P5): 0 is the caller's own job `own`; any other value must be a job handle with MANAGE (BAD_HANDLE, WRONG_TYPE,
/// ACCESS_DENIED, in that order, as `job_of` gives them). A job handle is how a program names a job (J3): 0 names only the caller's own.
pub fn payer_of(
    reg: &Registry<KObj>,
    table: &dyn Lookup,
    own: JobId,
    value: u64,
) -> Result<JobId, Status> {
    crate::ipc_dev::payer_of_cells(&**reg.cells(), table, own, value)
}

/// A pager object (MM9) for pager `id`, whose request channel's kernel end is `end` (a handle in the kernel's table, which the object keeps: OSP5 item
/// 4; its object `end_obj`), paid for by `job`, with a handle in `table`, charged to `q`.
#[allow(clippy::expect_used)] // INVARIANT: the table's room was checked at the top
pub fn pager_object_create_in(
    reg: &mut Kobjs,
    table: &mut HandleTable,
    (id, end, end_obj, job): (u64, Handle, ObjId, JobId),
    rights: Rights,
    q: &mut Quota,
) -> Result<(Handle, ObjId), Status> {
    create_room(reg, table, 1)?;
    q.objects(reg, 1, abi::deny::PAGER)?;
    let obj = q.make(reg, KObj::Pager(PagerObj::new(id, end, end_obj, job)));
    let _ = with_pager(reg, obj, |p| p.own = Some(obj));
    Ok((
        table.insert(reg, obj, rights).expect("room was checked"),
        obj,
    ))
}

/// The pager behind a pager handle that carries `need`: its number and its object.
pub fn pager_ref_of(
    reg: &Registry<KObj>,
    table: &dyn Lookup,
    h: Handle,
    need: Rights,
) -> Result<(u64, ObjId), Status> {
    let (r, id) = resolve_with(
        reg,
        table,
        h,
        Some(abi::info::kind::PAGER),
        need,
        |o| match o {
            KObj::Pager(p) => Ok(p.id),
            _ => Err(Status::WrongType),
        },
    )?;
    Ok((id?, r.id))
}

/// Run `f` on the body of pager object `obj` under its `OBJ` (`None`: not a live pager object).
pub fn with_pager<R>(
    reg: &Registry<KObj>,
    obj: ObjId,
    f: impl FnOnce(&mut PagerObj) -> R,
) -> Option<R> {
    reg.with_obj(obj, |o| match o {
        KObj::Pager(p) => Some(f(p)),
        _ => None,
    })
    .flatten()
}

/// The pager id behind a pager handle that carries `need`.
pub fn pager_of(
    reg: &Registry<KObj>,
    table: &dyn Lookup,
    h: Handle,
    need: Rights,
) -> Result<u64, Status> {
    resolve_map(
        reg,
        table,
        h,
        Some(abi::info::kind::PAGER),
        need,
        |o| match o {
            KObj::Pager(p) => Ok(p.id),
            _ => Err(Status::WrongType),
        },
    )
}

/// The kernel's end of the request channel of pager object `obj` (`None`: not a live pager object), read under the object's lock (OSP5 item 4).
pub fn pager_end(reg: &Registry<KObj>, obj: ObjId) -> Option<Handle> {
    reg.with_obj(obj, |o| match o {
        KObj::Pager(p) => Some(p.end),
        _ => None,
    })
    .flatten()
}

/// The VMO store id behind a VMO handle that carries `need`.
pub fn vmo_of(
    reg: &Registry<KObj>,
    table: &dyn Lookup,
    h: Handle,
    need: impl Into<Need<kind::Vmo>>,
) -> Result<crate::aspace::VmoRef, Status> {
    resolve_map(
        reg,
        table,
        h,
        Some(abi::info::kind::VMO),
        need.into().rights(),
        |o| match o {
            KObj::Vmo(id, _) => Ok(*id),
            _ => Err(Status::WrongType),
        },
    )
}

/// [`vmo_of`], and the object's flags (`vmo_obj`).
pub fn vmo_flags_of(
    reg: &Registry<KObj>,
    table: &dyn Lookup,
    h: Handle,
    need: impl Into<Need<kind::Vmo>>,
) -> Result<(crate::aspace::VmoRef, u8), Status> {
    resolve_map(
        reg,
        table,
        h,
        Some(abi::info::kind::VMO),
        need.into().rights(),
        |o| match o {
            KObj::Vmo(id, f) => Ok((*id, *f)),
            _ => Err(Status::WrongType),
        },
    )
}

/// What a handle that names a VMO **or a File** holds (STR20): the VMO, the object's id and flags, the handle's rights, and which of the two it is.
#[derive(Debug, Clone, Copy)]
pub struct Held {
    pub vmo: crate::aspace::VmoRef,
    pub obj: ObjId,
    /// The object's flags: `vmo_obj`'s for a VMO, `file_obj`'s for a File.
    pub flags: u8,
    pub rights: Rights,
    pub file: bool,
}

impl Held {
    /// A File that `file_create` made (counted in its file's `outside`), as opposed to a private copy or a VMO.
    pub fn counted(&self) -> bool {
        self.file && self.flags & file_obj::COUNTED != 0
    }

    /// A private copy of a File (`file_copy`).
    pub fn copy(&self) -> bool {
        self.file && self.flags & file_obj::COPY != 0
    }
}

/// The VMO behind a handle that names a **VMO or a File**, with `need`: BAD_HANDLE, WRONG_TYPE (any other kind), then ACCESS_DENIED. The one resolver of the calls that take either (`process_map`, `stream_create`,
/// `vmo_read_async`, STR20); every other call that takes a memory handle uses [`vmo_of`] and its kin, and answers WRONG_TYPE for a File.
#[inline(never)]
pub fn vmo_or_file_of(
    reg: &Registry<KObj>,
    table: &dyn Lookup,
    h: Handle,
    need: Rights,
) -> Result<Held, Status> {
    let (r, held) = resolve_with_id(reg, table, h, None, Rights::NONE, |o, id| match o {
        KObj::Vmo(v, f) => Ok((*v, id, *f, false)),
        KObj::File(v, f) => Ok((*v, id, *f, true)),
        _ => Err(Status::WrongType),
    })?;
    let (vmo, obj, flags, file) = held?;
    if !r.rights.contains(need) {
        return Err(Status::AccessDenied);
    }
    Ok(Held {
        vmo,
        obj,
        flags,
        rights: r.rights,
        file,
    })
}

/// The VMO behind a handle that names a **File** and nothing else, with `need`: BAD_HANDLE, WRONG_TYPE (a VMO included), ACCESS_DENIED. The object's id and flags and the handle's rights with it (`file_create`'s
/// answer to a source that is a File is WRONG_TYPE, `file_copy`'s source).
#[inline(never)]
pub fn file_object_of(
    reg: &Registry<KObj>,
    table: &dyn Lookup,
    h: Handle,
    need: Rights,
) -> Result<Held, Status> {
    let (r, held) =
        resolve_with_id(
            reg,
            table,
            h,
            Some(abi::info::kind::FILE),
            need,
            |o, id| match o {
                KObj::File(v, f) => Ok((*v, id, *f)),
                _ => Err(Status::WrongType),
            },
        )?;
    let (vmo, obj, flags) = held?;
    Ok(Held {
        vmo,
        obj,
        flags,
        rights: r.rights,
        file: true,
    })
}

/// [`vmo_of`], the object's id and its flags, and the handle's rights (STR7: the claim of a file's maker, `file_create`'s source: a VMO and nothing else).
pub fn vmo_object_of(
    reg: &Registry<KObj>,
    table: &dyn Lookup,
    h: Handle,
    need: impl Into<Need<kind::Vmo>>,
) -> Result<(crate::aspace::VmoRef, ObjId, u8, Rights), Status> {
    let need = need.into().rights();
    let (r, v) = resolve_with_id(
        reg,
        table,
        h,
        Some(abi::info::kind::VMO),
        need,
        |o, id| match o {
            KObj::Vmo(v, f) => Ok((*v, id, *f)),
            _ => Err(Status::WrongType),
        },
    )?;
    let (v, id, f) = v?;
    Ok((v, id, f, r.rights))
}

/// `f` on the flags of the VMO object `obj`, under the object's `OBJ`, and then its word stored and its observers told in the same take (STR7: NO_HOLDERS is a level kept
/// equal to the file's count, so it is read **under this lock** by `f`, which may open a section of the VMO's family: `OBJ` before `VMO`). `f` answers whether it changed the flags.
/// `false` when the object is gone, is not a VMO's, or `f` changed nothing. No allocation.
pub fn vmo_flags_settled(
    v: &mut crate::observe::View<'_, KObj>,
    obj: ObjId,
    f: impl FnOnce(&mut u8) -> bool,
) -> bool {
    v.with_pair_settled(obj, None, |_, s, _| match s.obj.as_mut() {
        Some(KObj::Vmo(_, fl)) => {
            let before = *fl & vmo_obj::NO_HOLDERS != 0;
            if !f(fl) {
                return refused(false);
            }
            let after = *fl & vmo_obj::NO_HOLDERS != 0;
            Settled {
                out: true,
                changed: true,
                asserted: if after && !before {
                    signals::NO_HOLDERS
                } else {
                    0
                },
                arrived: None,
            }
        }
        _ => refused(false),
    })
    .unwrap_or(false)
}

/// The VMO and the key of the stream behind a handle that carries `need` (BAD_HANDLE, WRONG_TYPE, ACCESS_DENIED).
pub fn stream_of(
    reg: &Registry<KObj>,
    table: &dyn Lookup,
    h: Handle,
    need: Rights,
) -> Result<StreamObj, Status> {
    resolve_map(
        reg,
        table,
        h,
        Some(abi::info::kind::STREAM),
        need,
        |o| match o {
            KObj::Stream(s) => Ok(*s),
            _ => Err(Status::WrongType),
        },
    )
}

/// The stream's object, and its handle in `table` carrying `rights`, charged to `q` (`stream_create`). The object holds the VMO reference the caller took; nothing is made
/// on an error, and the caller gives the reference back (and the key's record).
#[allow(clippy::expect_used)] // INVARIANT: the table's room was checked at the top
pub fn stream_object_create_with(
    reg: &mut Kobjs,
    table: &mut HandleTable,
    body: StreamObj,
    rights: Rights,
    q: &mut Quota,
) -> Result<Handle, Status> {
    create_room(reg, table, 1)?;
    q.objects_with(reg, 1, crate::job::STREAM_RECORD_BYTES, abi::deny::STREAM)?;
    let obj = q.make(reg, KObj::Stream(body));
    Ok(table.insert(reg, obj, rights).expect("room was checked"))
}

/// A process object for `pid`, with a handle in `table` (default process rights).
#[allow(clippy::expect_used)] // INVARIANT: the table's room was checked at the top
pub fn process_object_create_in(
    reg: &mut Kobjs,
    table: &mut HandleTable,
    pid: u64,
    kill_on_close: bool,
    q: &mut Quota,
) -> Result<(Handle, ObjId), Status> {
    create_room(reg, table, 1)?;
    q.objects(reg, 1, abi::deny::PROCESS)?;
    let obj = q.make(
        reg,
        KObj::Process(ProcessObj {
            pid,
            terminated: false,
            stopped: false,
            resumed: false,
            exit_code: 0,
            cpu_ns: 0,
            clock: 0,
            kill_on_close,
            kernel_hold: None,
            never_ran: false,
            name: crate::name::DisplayName::EMPTY,
        }),
    );
    Ok((
        table
            .insert(reg, obj, Rights::PROCESS)
            .expect("room was checked"),
        obj,
    ))
}

/// A process object **whose process id is its own koid** (KERNEL-V1-SPEC 3.3: the id of a process is the koid of its process object), with a
/// handle in `table` (default process rights). Returns the handle, the object and the id (the koid), which the caller keys the process by.
/// The admission is `process_object_create_in`'s: at the end of the koids (CNT1) it is NO_MEMORY and nothing was made, so a process id is never
/// issued twice and `u64::MAX` is never one.
#[allow(clippy::expect_used)] // INVARIANT: the table's room was checked at the top; the object just made is live
pub fn process_object_create_own_in(
    reg: &mut Kobjs,
    table: &mut HandleTable,
    kill_on_close: bool,
    q: &mut Quota,
) -> Result<(Handle, ObjId, u64), Status> {
    create_room(reg, table, 1)?;
    q.objects(reg, 1, abi::deny::PROCESS)?;
    // (the object is built from the koid it is given: a read of the counter before the creation would race the lock-free creations, which take koids
    // beside this one, OD343)
    let mut pid = 0;
    let obj = q.make_with(reg, |koid| {
        pid = koid;
        KObj::Process(ProcessObj {
            pid: koid,
            terminated: false,
            stopped: false,
            resumed: false,
            exit_code: 0,
            cpu_ns: 0,
            clock: 0,
            kill_on_close,
            kernel_hold: None,
            never_ran: false,
            name: crate::name::DisplayName::EMPTY,
        })
    });
    Ok((
        table
            .insert(reg, obj, Rights::PROCESS)
            .expect("room was checked"),
        obj,
        pid,
    ))
}

/// Give the process object `obj` its CPU clock (OF2): the tag of the record the kernel took from the scheduler's `ClockTable` for the process. Every object that
/// stands for the process (a creator's, a `process_self` view) carries the same tag.
pub fn process_set_clock(reg: &mut Kobjs, obj: ObjId, clock: crate::cpuclock::ClockTag) {
    with_process(reg, obj, |p| {
        p.clock = clock;
    });
}

/// Record that `hold` (a handle in the kernel's table) keeps the process object `obj` alive for the loader's process (see `ProcessObj::kernel_hold`).
pub fn process_set_kernel_hold(reg: &mut Kobjs, obj: ObjId, hold: Handle) {
    with_process(reg, obj, |p| {
        p.kernel_hold = Some(hold);
    });
}

/// The teardown of a process that never ran is about to take its record out of the process table (see `ProcessObj::never_ran`).
pub fn process_set_never_ran(reg: &mut Kobjs, obj: ObjId) {
    with_process(reg, obj, |p| {
        p.never_ran = true;
    });
}

/// Take the kernel's hold on the process object `obj` (once): the handle the teardown closes.
pub fn process_take_kernel_hold(reg: &mut Kobjs, obj: ObjId) -> Option<Handle> {
    with_process(reg, obj, |p| p.kernel_hold.take()).flatten()
}

/// The process object behind a process handle that carries `need`: its id and state.
pub fn process_of(
    reg: &Registry<KObj>,
    table: &dyn Lookup,
    h: Handle,
    need: impl Into<Need<kind::Process>>,
) -> Result<(ObjId, u64, bool, i32), Status> {
    let (r, p) = resolve_with(
        reg,
        table,
        h,
        Some(abi::info::kind::PROCESS),
        need.into().rights(),
        |o| match o {
            KObj::Process(p) => Ok((p.pid, p.terminated, p.exit_code)),
            _ => Err(Status::WrongType),
        },
    )?;
    let (pid, terminated, code) = p?;
    Ok((r.id, pid, terminated, code))
}

/// Record that the process behind `obj` has ended (raises TERMINATED).
pub fn process_mark_terminated(reg: &mut Kobjs, obj: ObjId, code: i32) {
    // (the change and its settle in one take of the process's lock: OSP4 review finding 4)
    obj_settled(reg, obj, |o| match o {
        KObj::Process(p) => {
            p.terminated = true;
            p.exit_code = code;
            Some(((), 0))
        }
        _ => None,
    });
}

/// Record that the process behind `obj` was stopped or continued (raises or clears STOPPED). A process that was stopped and is continued raises RESUMED
/// (NR13; it stays up until the next stop); stopping lowers it. Continuing a process that was not stopped changes nothing.
/// `mark` (the process's own stopped word) runs in the same hold of the object's lock, so that the word and the object agree whichever of a racing
/// `process_suspend` and `process_resume` comes last (OLF1: no lock spans the two calls).
pub fn process_set_stopped(reg: &mut Kobjs, obj: ObjId, stopped: bool, mark: &dyn Fn()) {
    obj_settled(reg, obj, |o| match o {
        KObj::Process(p) => {
            mark();
            let was = p.stopped;
            p.stopped = stopped;
            p.resumed = !stopped && (was || p.resumed);
            Some(((), 0))
        }
        _ => None,
    });
}

/// Record the kernel thread a thread object stands for.
/// The thread behind `obj` ended with its process (OF2): a timer set on its CPU clock now finds its subject gone.
pub fn thread_set_gone(reg: &mut Kobjs, obj: ObjId) {
    with_thread(reg, obj, |t| {
        t.gone = true;
    });
}

/// The process behind `obj` has run at least `ns` (OF2: its CPU clock's total when it ends, which counts what its object's own sum may have missed).
pub fn process_cpu_floor(reg: &mut Kobjs, obj: ObjId, ns: u64) {
    with_process(reg, obj, |p| {
        p.cpu_ns = p.cpu_ns.max(ns);
    });
}

pub fn thread_set_tid(reg: &mut Kobjs, obj: ObjId, tid: u64) {
    with_thread(reg, obj, |t| {
        t.tid = Some(tid);
    });
}

/// Record how the thread behind `obj` stands for `thread_suspend`: stopped or not (SUSPENDED), and parked at its return to user code or not
/// (STOPPED_AT_USER).
pub fn thread_set_stop(reg: &mut Kobjs, obj: ObjId, words: Words) {
    thread_set_stop_in(&mut reg.view(), obj, words);
}

/// [`thread_set_stop`] over a view (the registry's own, or a lock-free call's: `hot::thread_set_stop`, TTB3): the thread object's words stored and
/// its observers told in one take of its lock.
pub(crate) fn thread_set_stop_in(reg: &mut View<'_, KObj>, obj: ObjId, words: Words) {
    reg.with_pair_settled(obj, None, |_, s, _| match s.obj.as_mut() {
        Some(KObj::Thread(t)) => {
            t.suspended = words.suspended && !t.terminated;
            t.stopped_at_user = words.at_user && !t.terminated;
            Settled {
                out: (),
                changed: true,
                asserted: 0,
                arrived: None,
            }
        }
        _ => refused(()),
    });
}

/// The process and kernel thread a thread handle that carries `need` names, over the slot cells alone (a lock-free call's, `hot::thread_of`): the
/// handle's entry, and the object's `pid` and `tid` (`None`: the thread has not started or has ended).
pub(crate) fn thread_of_in(
    cells: &dyn SlotCells<KObj>,
    table: &dyn Lookup,
    h: Handle,
    need: Rights,
) -> Result<(u64, Option<crate::sched::Tid>), Status> {
    let (_, found) = resolve_in(
        cells,
        table,
        h,
        Some(abi::info::kind::THREAD),
        need,
        |o, _| match o {
            KObj::Thread(t) => Some((t.pid, t.tid)),
            _ => None,
        },
    )?;
    found.ok_or(Status::WrongType)
}

/// An exception object, with a handle in `table` (the kernel's own table, from which the handle travels in the message), charged to `q`.
#[allow(clippy::expect_used)] // INVARIANT: the table's room was checked at the top
pub fn exception_object_create_in(
    reg: &mut Kobjs,
    table: &mut HandleTable,
    e: ExceptionObj,
    q: &mut Quota,
) -> Result<(Handle, ObjId), Status> {
    create_room(reg, table, 1)?;
    q.objects(reg, 1, NO_KIND)?;
    let obj = q.make(reg, KObj::Exception(e));
    Ok((
        table
            .insert(reg, obj, Rights::EXCEPTION)
            .expect("room was checked"),
        obj,
    ))
}

/// The exception behind a handle that carries `need`: a copy of what it says and whether it is resolved.
pub fn exception_of(
    reg: &Registry<KObj>,
    table: &dyn Lookup,
    h: Handle,
    need: Rights,
) -> Result<(ObjId, ExceptionObj), Status> {
    let (r, e) = resolve_with(
        reg,
        table,
        h,
        Some(abi::info::kind::EXCEPTION),
        need,
        |o| match o {
            KObj::Exception(e) => Ok(ExceptionObj {
                pid: e.pid,
                tid: e.tid,
                kind: e.kind,
                pc: e.pc,
                address: e.address,
                cause: e.cause,
                level: e.level,
                serial: e.serial,
                resolved: e.resolved,
            }),
            _ => Err(Status::WrongType),
        },
    )?;
    Ok((r.id, e?))
}

/// Mark the exception object resolved (it is acted on once).
/// Has the peer of channel end `h` (a handle in `table`) closed its end?
pub fn channel_peer_closed(reg: &Registry<KObj>, table: &dyn Lookup, h: Handle) -> bool {
    match resolve_with(
        reg,
        table,
        h,
        Some(abi::info::kind::CHANNEL),
        Rights::NONE,
        |o| match o {
            KObj::Channel(c) => c.peer_closed,
            _ => true,
        },
    ) {
        Ok((_, closed)) => closed,
        Err(_) => true,
    }
}

/// The object of channel end `h` (in `table`): what the kernel keeps beside its handle to write by, with no table (OMM1: a pager's request channel).
pub fn channel_end_obj(
    reg: &Registry<KObj>,
    table: &dyn Lookup,
    h: Handle,
) -> Result<ObjId, Status> {
    channel_of(reg, table, h, Rights::NONE)
}

/// Has the peer of channel end `end` (by its object: the kernel's own ends, OMM1) closed? One take of the end's lock; an end that is gone counts as closed.
pub fn channel_end_closed(reg: &Registry<KObj>, end: ObjId) -> bool {
    reg.with_obj(end, |o| match o {
        KObj::Channel(c) => c.peer_closed,
        _ => true,
    })
    .unwrap_or(true)
}

/// Mark exception object `obj` resolved, in one take of its own lock. False: it was already, or the object has gone.
pub fn exception_set_resolved(reg: &mut Kobjs, obj: ObjId) -> bool {
    with_exception(reg, obj, |e| !core::mem::replace(&mut e.resolved, true)) == Some(true)
}

/// A thread object for a user thread of `pid`, with a handle in `table` (default thread rights).
#[allow(clippy::expect_used)] // INVARIANT: the table's room was checked at the top
pub fn thread_object_create_in(
    reg: &mut Kobjs,
    table: &mut HandleTable,
    pid: u64,
    q: &mut Quota,
) -> Result<(Handle, ObjId), Status> {
    create_room(reg, table, 1)?;
    q.objects(reg, 1, abi::deny::THREAD)?;
    let obj = q.make(
        reg,
        KObj::Thread(ThreadObj {
            pid,
            tid: None,
            terminated: false,
            suspended: false,
            stopped_at_user: false,
            exit_code: 0,
            cpu_ns: 0,
            gone: false,
        }),
    );
    Ok((
        table
            .insert(reg, obj, Rights::THREAD)
            .expect("room was checked"),
        obj,
    ))
}

/// A thread object for thread `tid` of `pid`, made in a room promised and charged to `job` in advance (`Registry::promise`, T257), with a handle in
/// `table` (THREAD rights; room for it reserved by the caller): allocates nothing. `None` (the object gone again, its charge credited as any object's)
/// only if the table had no room after all.
pub fn thread_object_promised(
    reg: &mut Kobjs,
    table: &mut HandleTable,
    (pid, tid): (u64, u64),
    (job, ticket): (Option<JobId>, SlotTicket),
) -> Option<(Handle, ObjId)> {
    let obj = reg.create_promised(
        ticket,
        KObj::Thread(ThreadObj {
            pid,
            tid: Some(tid),
            terminated: false,
            suspended: false,
            stopped_at_user: false,
            exit_code: 0,
            cpu_ns: 0,
            gone: false,
        }),
        job,
    );
    match table.insert(reg, obj, Rights::THREAD) {
        Ok(h) => Some((h, obj)),
        Err(_) => {
            reg.release(obj);
            None
        }
    }
}

/// The thread object behind a thread handle that carries `need`: (terminated, exit code).
pub fn thread_of(
    reg: &Registry<KObj>,
    table: &dyn Lookup,
    h: Handle,
    need: Rights,
) -> Result<(bool, i32), Status> {
    resolve_map(
        reg,
        table,
        h,
        Some(abi::info::kind::THREAD),
        need,
        |o| match o {
            KObj::Thread(t) => Ok((t.terminated, t.exit_code)),
            _ => Err(Status::WrongType),
        },
    )
}

/// What the THREAD topic's CPU time needs (AB6): the thread object, its process, whether it has ended, and its final CPU nanoseconds (meaningful once ended).
pub fn thread_cpu_info(
    reg: &Registry<KObj>,
    table: &dyn Lookup,
    h: Handle,
    need: Rights,
) -> Result<(ObjId, u64, bool, u64), Status> {
    let (r, t) = resolve_with(
        reg,
        table,
        h,
        Some(abi::info::kind::THREAD),
        need,
        |o| match o {
            KObj::Thread(t) => Ok((t.pid, t.terminated, t.cpu_ns)),
            _ => Err(Status::WrongType),
        },
    )?;
    let (pid, terminated, ns) = t?;
    Ok((r.id, pid, terminated, ns))
}

/// What the PROCESS topic's CPU time needs (AB6): its pid, whether it has ended, and the CPU nanoseconds of its ended threads (all of them once it has ended).
pub fn process_cpu_info(
    reg: &Registry<KObj>,
    table: &dyn Lookup,
    h: Handle,
    need: Rights,
) -> Result<(u64, bool, u64), Status> {
    resolve_map(
        reg,
        table,
        h,
        Some(abi::info::kind::PROCESS),
        need,
        |o| match o {
            KObj::Process(p) => Ok((p.pid, p.terminated, p.cpu_ns)),
            _ => Err(Status::WrongType),
        },
    )
}

/// A thread ended having run `ns` nanoseconds: the thread object keeps it, and the process object's total grows by it.
pub fn thread_cpu_final(
    reg: &mut Kobjs,
    thread_obj: Option<ObjId>,
    process_obj: Option<ObjId>,
    ns: u64,
) {
    if let Some(o) = thread_obj {
        with_thread(reg, o, |t| t.cpu_ns = ns);
    }
    if let Some(o) = process_obj {
        with_process(reg, o, |p| p.cpu_ns = p.cpu_ns.saturating_add(ns));
    }
}

/// Record that the thread behind `obj` has ended (raises TERMINATED). A thread object that
/// has already been destroyed (every handle closed) is ignored.
pub fn thread_mark_terminated(reg: &mut Kobjs, obj: ObjId, code: i32) {
    obj_settled(reg, obj, |o| match o {
        KObj::Thread(t) => {
            t.terminated = true;
            t.exit_code = code;
            Some(((), 0))
        }
        _ => None,
    });
}

// --- convenience calls for registries with no charged objects (the pure tests, feature `std-cells`). They charge nothing and reach a scratch
// ledger, so they must not be used on a registry that holds charged objects. ---

#[cfg(feature = "std-cells")]
pub fn channel_create(
    reg: &mut Kobjs,
    table: &mut HandleTable,
) -> Result<(Handle, Handle), Status> {
    channel_create_in(reg, table, &mut Quota::uncharged(&mut Jobs::new()))
}
#[cfg(feature = "std-cells")]
pub fn event_create(reg: &mut Kobjs, table: &mut HandleTable) -> Result<Handle, Status> {
    event_create_in(reg, table, &mut Quota::uncharged(&mut Jobs::new()))
}
#[cfg(feature = "std-cells")]
pub fn socket_create(reg: &mut Kobjs, table: &mut HandleTable) -> Result<(Handle, Handle), Status> {
    socket_create_in(reg, table, &mut Quota::uncharged(&mut Jobs::new()))
}
#[cfg(feature = "std-cells")]
pub fn port_create(reg: &mut Kobjs, table: &mut HandleTable) -> Result<Handle, Status> {
    port_create_in(reg, table, &mut Quota::uncharged(&mut Jobs::new()))
}
#[cfg(feature = "std-cells")]
pub fn vmo_object_create(
    reg: &mut Kobjs,
    table: &mut HandleTable,
    id: crate::aspace::VmoRef,
) -> Result<Handle, Status> {
    vmo_object_create_in(reg, table, id, &mut Quota::uncharged(&mut Jobs::new()))
}
#[cfg(feature = "std-cells")]
pub fn process_object_create(
    reg: &mut Kobjs,
    table: &mut HandleTable,
    pid: u64,
    kill_on_close: bool,
) -> Result<(Handle, ObjId), Status> {
    process_object_create_in(
        reg,
        table,
        pid,
        kill_on_close,
        &mut Quota::uncharged(&mut Jobs::new()),
    )
}
#[cfg(feature = "std-cells")]
pub fn thread_object_create(
    reg: &mut Kobjs,
    table: &mut HandleTable,
    pid: u64,
) -> Result<(Handle, ObjId), Status> {
    thread_object_create_in(reg, table, pid, &mut Quota::uncharged(&mut Jobs::new()))
}
#[cfg(feature = "std-cells")]
pub fn channel_write(
    reg: &mut Kobjs,
    table: &mut HandleTable,
    ch: Handle,
    data: &[u8],
    handles: &[Handle],
) -> Result<(), Status> {
    channel_write_in(reg, table, ch, data, handles, &mut Jobs::new())
}
#[cfg(feature = "std-cells")]
pub fn channel_read(
    reg: &mut Kobjs,
    table: &mut HandleTable,
    ch: Handle,
    max_bytes: usize,
    max_handles: usize,
) -> Result<Received, ReadError> {
    channel_read_in(reg, table, ch, max_bytes, max_handles, &mut Jobs::new())
}
/// A pair made with RIGHTS for the tests (`abi::socket_create_flags::RIGHTS`).
#[cfg(feature = "std-cells")]
pub fn socket_create_rights(
    reg: &mut Kobjs,
    table: &mut HandleTable,
) -> Result<(Handle, Handle), Status> {
    socket_create_flags_in(reg, table, &mut Quota::uncharged(&mut Jobs::new()), true)
}
/// `socket_writev` of `data` carrying the handle `carried` of `table`, for the tests.
#[cfg(feature = "std-cells")]
pub fn socket_write_rights(
    reg: &mut Kobjs,
    table: &mut HandleTable,
    h: Handle,
    carried: Handle,
    data: &[u8],
) -> Result<usize, Status> {
    socket_write_rights_in(reg, table, (h, carried), (data, 0), &mut Jobs::new())
}
/// `socket_readv` with RIGHTS of up to `max` bytes, for the tests: the bytes and the handle the read took (a read that takes no record has none). A table with no room is QUOTA,
/// nothing taken.
#[cfg(feature = "std-cells")]
pub fn socket_read_rights(
    reg: &mut Kobjs,
    table: &mut HandleTable,
    h: Handle,
    max: usize,
) -> Result<(Vec<u8>, Option<Handle>), Status> {
    let room = table.room() > 0 && table.reserve(1).is_ok();
    let (out, taken) = socket_read_rights_take(reg, &*table, h, (max, room))?;
    let h = match taken {
        Some(e) => Some(table.insert(reg, e.obj, e.rights)?),
        None => None,
    };
    Ok((out, h))
}

/// The claim, the bytes and the commit of [`socket_read_rights`] (a frame of its own: KT13).
#[cfg(feature = "std-cells")]
#[inline(never)]
fn socket_read_rights_take(
    reg: &mut Kobjs,
    table: &HandleTable,
    h: Handle,
    (max, room): (usize, bool),
) -> Result<(Vec<u8>, Option<Entry>), Status> {
    let mut claim = socket_claim_rights(reg, table, h, max, Some(room))?;
    let mut out: Vec<u8> = Vec::new();
    for sl in claim.slices() {
        out.extend_from_slice(sl);
    }
    out.truncate(claim.n());
    let taken = socket_commit_rights(reg, &mut claim, &mut Jobs::new())?;
    Ok((out, taken))
}
#[cfg(feature = "std-cells")]
pub fn socket_write(
    reg: &mut Kobjs,
    table: &dyn Lookup,
    h: Handle,
    data: &[u8],
) -> Result<usize, Status> {
    socket_write_in(reg, table, h, data, 0, &mut Jobs::new())
}
#[cfg(feature = "std-cells")]
pub fn socket_read(
    reg: &mut Kobjs,
    table: &dyn Lookup,
    h: Handle,
    max: usize,
) -> Result<Vec<u8>, Status> {
    socket_read_in(reg, table, h, max, &mut Jobs::new())
}
#[cfg(feature = "std-cells")]
pub fn port_bind(
    reg: &mut Kobjs,
    table: &dyn Lookup,
    port: Handle,
    object: Handle,
    mask: u64,
    key: u64,
) -> Result<(), Status> {
    port_bind_in(reg, table, port, object, mask, key, &mut Jobs::new())
}
#[cfg(feature = "std-cells")]
pub fn port_unbind(
    reg: &mut Kobjs,
    table: &dyn Lookup,
    port: Handle,
    key: u64,
) -> Result<(), Status> {
    port_unbind_in(reg, table, port, key, &mut Jobs::new())
}
#[cfg(feature = "std-cells")]
/// A batch poll for the signal packets of a port (the tests of bindings: `(key, observed)` pairs; a user packet is BUFFER_TOO_SMALL, as it is for a record of
/// 16 bytes).
pub fn port_poll_many(
    reg: &mut Kobjs,
    table: &dyn Lookup,
    port: Handle,
    max: usize,
) -> Result<Vec<(u64, u32)>, Status> {
    Ok(
        port_poll_many_in(reg, table, port, &mut Jobs::new(), max, false)?
            .into_iter()
            .filter_map(|i| match i {
                PortItem::Signal { key, observed } => Some((key, observed)),
                PortItem::User { .. } => None,
            })
            .collect(),
    )
}
#[cfg(feature = "std-cells")]
/// A poll for one signal packet (see `port_poll_many`).
pub fn port_poll(
    reg: &mut Kobjs,
    table: &dyn Lookup,
    port: Handle,
) -> Result<Option<(u64, u32)>, Status> {
    Ok(
        match port_poll_one_in(reg, table, port, &mut Jobs::new(), false)? {
            Some(PortItem::Signal { key, observed }) => Some((key, observed)),
            _ => None,
        },
    )
}
#[cfg(feature = "std-cells")]
/// `port_queue` with no ledger (the tests).
pub fn port_queue(
    reg: &mut Kobjs,
    table: &dyn Lookup,
    port: Handle,
    key: u64,
    payload: [u8; abi::port_packet::PAYLOAD_BYTES],
) -> Result<(), Status> {
    port_queue_in(reg, table, port, key, payload, &mut Jobs::new())
}

/// KSC4: ask the registry to count the destruction of the peer of channel end `h` (a handle in `table`) under `(kind, tag)` (`object::CLOSE_PAGER`, ...), so that
/// the owner's reaper looks at the ends it keeps once for the deaths of peers since its last look (ORG1: a counter, `Shared::dead_peers_take`; no log, no
/// room to make). Nothing is changed on an error. `BadHandle` for a handle that is not a live channel end, `BadState` for an end whose peer has gone already.
pub fn channel_watch_peer_close(
    reg: &mut Kobjs,
    table: &dyn Lookup,
    h: Handle,
    kind: usize,
    tag: u64,
) -> Result<(), Status> {
    let obj = table.get(h).map_err(|_| Status::BadHandle)?.obj;
    if !is_kind(reg, obj, abi::info::kind::CHANNEL) {
        return Err(Status::BadHandle);
    }
    if kind > crate::object::CLOSE_PAGER {
        return Err(Status::InvalidArgs);
    }
    // (the look and the watch in one take of the end's lock: no answer of one take is acted on in another, OSP4 review finding 5; the peer's destruction
    // tells this end in a take of the pair's locks, so a death either finds the watch armed and counts, or came first and is seen as `peer_closed` here)
    match with_channel(reg, obj, |c| {
        if c.peer_closed || c.close_tag.is_some() {
            return false;
        }
        c.close_tag = Some((kind, tag));
        true
    }) {
        Some(true) => Ok(()),
        Some(false) => Err(Status::BadState),
        None => Err(Status::BadHandle),
    }
}

/// The two figures of the cost queued at channel end `obj`: the one kept with the queue, and the queue summed (KSC4: they are always equal; the tests compare
/// them after random operations). `None` for an object that is not a live channel end.
pub fn channel_queued_check(reg: &Registry<KObj>, obj: ObjId) -> Option<(usize, usize)> {
    with_channel(reg, obj, |c| (c.queued_cost(), c.queue_scan()))
}

/// A channel end's queue as the CHANNEL topic and the tests read it (KLIM6): `(queued cost, queued messages, capacity)`. `None` for an object that is not a
/// live channel end.
pub fn channel_state(reg: &Registry<KObj>, obj: ObjId) -> Option<(usize, usize, usize)> {
    with_channel(reg, obj, |c| (c.queued_cost(), c.queue.len(), c.capacity))
}

/// How many entries of the end's queue a read looks at to find its message, and the serial it finds (the test of the bound: KLIM6 holds it to the first and the
/// messages held, never the queue). `None` for an object that is not a live channel end.
pub fn channel_pick_probe(reg: &Registry<KObj>, obj: ObjId) -> Option<(Option<u64>, usize)> {
    with_channel(reg, obj, |c| pick_counted(c))
}

/// The room the maps of a channel end keep: the entries they are fitted for, and the entries the end's messages and places need (the audits read both:
/// the first is never below the second).
pub fn channel_room_check(reg: &Registry<KObj>, obj: ObjId, lent: usize) -> Option<(bool, usize)> {
    with_channel(reg, obj, |c| (c.maps_fit(lent), c.entries_for(lent)))
}

/// The read request `obj` is complete (AVR2: the step stored its outcome and went COMPLETE): READABLE is raised once, settled under the object's own `OBJ`, so a port bound to it
/// or a thread waiting on it is told. A request whose handle was closed names no object (its id's generation moved on) and nothing is raised. No allocation.
pub fn read_request_done(v: &mut crate::observe::View<'_, KObj>, obj: ObjId) {
    v.with_pair_settled(obj, None, |_, s, _| match s.obj.as_mut() {
        Some(KObj::ReadRequest(r)) if !r.done => {
            r.done = true;
            Settled {
                out: (),
                changed: true,
                asserted: signals::READABLE,
                arrived: None,
            }
        }
        _ => refused(()),
    });
}

/// The record of the read request `obj` names, for a call that holds its handle (AVR2): its address, taken under the object's own `OBJ` with `f` run in the same hold, so
/// the object (and with it the record, which is freed only after the object's destruction) outlives `f`. `None`: not a read request, or gone.
pub fn with_read_request<R>(
    reg: &Registry<KObj>,
    obj: ObjId,
    f: impl FnOnce(usize) -> R,
) -> Option<R> {
    reg.with_obj(obj, |o| match o {
        KObj::ReadRequest(r) => Some(f(r.addr)),
        _ => None,
    })
    .flatten()
}

/// A read request (AVR2): the record made from `seed` (the caller has the buffer's room) in a cell of its own, the object, and its one handle with `Rights::READ_REQUEST`.
/// Charged to `q`'s job: the object as an object, and **the request itself** its record (`KernelBytes`, `seed.kbytes`), its buffer (`IpcBytes`, `seed.ibytes`) and one use of the
/// job, all or nothing, before anything is linked; the one free (`ksys::aread::free`) gives them back, whenever the last step has ended, which may be after the object (AR1). QUOTA
/// from a refused charge, NO_MEMORY from the cell, ACCESS_DENIED from the policy; **nothing is made on an error** (the record is dropped). The handle, the object and the record's address.
pub fn read_request_create_in(
    reg: &mut Kobjs,
    table: &mut HandleTable,
    q: &mut Quota,
    seed: crate::aread::Seed,
) -> Result<(Handle, ObjId, usize), Status> {
    // (QUOTA first, NO_MEMORY after, as the call's errors are ordered: the handle table's own limit, the charge of the record and the buffer, the job's objects; then every
    // allocation: the object's room, the table's, the record's cell and the buffer. A refusal after a charge gives it back)
    if table.room() < 1 {
        return Err(Status::Quota);
    }
    let (job, kbytes, ibytes) = (seed.job, seed.kbytes, seed.ibytes);
    let charged = read_request_charge(q, (job, kbytes, ibytes))?;
    if let Err(e) = q.objects_with(reg, 1, 0, abi::deny::READ_REQUEST) {
        read_request_uncharge(q, charged, (job, kbytes, ibytes));
        return Err(e);
    }
    read_request_built(reg, table, q, seed, charged)
}

/// Every allocation of a read request's creation, after its charges: the room (a refusal gives the charges back), then the record, the object and the handle. A frame of its own (KT13).
#[inline(never)]
fn read_request_built(
    reg: &mut Kobjs,
    table: &mut HandleTable,
    q: &mut Quota,
    seed: crate::aread::Seed,
    charged: bool,
) -> Result<(Handle, ObjId, usize), Status> {
    let (job, kbytes, ibytes) = (seed.job, seed.kbytes, seed.ibytes);
    let (room, buf) = match read_request_room(reg, table, seed.length) {
        Ok(r) => r,
        Err(e) => {
            q.give_back(reg);
            if let Some(j) = q.job() {
                q.jobs().at(|jobs| uncharge_objects(jobs, j, 1, 0));
            }
            read_request_uncharge(q, charged, (job, kbytes, ibytes));
            return Err(e);
        }
    };
    Ok(read_request_made(reg, table, q, (room, seed, buf)))
}

/// The record made in its cell, the object and the handle placed (nothing here can fail: the room was made). A frame of its own (KT13).
#[inline(never)]
fn read_request_made(
    reg: &mut Kobjs,
    table: &mut HandleTable,
    q: &mut Quota,
    (room, seed, buf): (
        crate::fbox::Room<crate::aread::ReadReq>,
        crate::aread::Seed,
        crate::aread::Buffer,
    ),
) -> (Handle, ObjId, usize) {
    let cell = room.fill_with(move || crate::aread::ReadReq::from_seed(seed, buf));
    cell.bind();
    let addr = crate::aread::leak(cell);
    let (handle, obj) = read_request_place(reg, table, q, addr);
    (handle, obj, addr)
}

/// What a read request's creation allocates, after every quota check: the object's room (`Registry::admit`), the handle table's, the record's cell and the buffer. NO_MEMORY, nothing
/// changed. A frame of its own (KT13).
#[inline(never)]
fn read_request_room(
    reg: &mut Kobjs,
    table: &mut HandleTable,
    length: usize,
) -> Result<
    (
        crate::fbox::Room<crate::aread::ReadReq>,
        crate::aread::Buffer,
    ),
    Status,
> {
    if let Err(e) = reg.admit(1) {
        reg.note_short();
        return Err(e);
    }
    table.reserve(1).map_err(|_| Status::NoMemory)?;
    let room = crate::fbox::FBox::<crate::aread::ReadReq>::room().ok_or(Status::NoMemory)?;
    let buf = crate::aread::buffer(length).ok_or(Status::NoMemory)?;
    Ok((room, buf))
}

/// The charge of a read request to the job `q` names, all or nothing: the record (`KernelBytes`), the buffer (`IpcBytes`) and one use of the job; whether anything was charged
/// (no job, no charge). A frame of its own (KT13).
#[inline(never)]
fn read_request_charge(
    q: &mut Quota,
    (job, kbytes, ibytes): (JobId, u64, u64),
) -> Result<bool, Status> {
    if q.job().is_none() {
        return Ok(false);
    }
    q.jobs().at(|j| {
        j.charge(job, Resource::KernelBytes, kbytes)
            .map_err(|e| e.status())?;
        if let Err(e) = j.charge(job, Resource::IpcBytes, ibytes) {
            j.credit(job, Resource::KernelBytes, kbytes);
            return Err(e.status());
        }
        j.retain(job);
        Ok(true)
    })
}

/// [`read_request_charge`] given back (a creation that failed after it).
#[inline(never)]
fn read_request_uncharge(q: &mut Quota, charged: bool, (job, kbytes, ibytes): (JobId, u64, u64)) {
    if charged {
        q.jobs().at(|j| {
            j.credit(job, Resource::KernelBytes, kbytes);
            j.credit(job, Resource::IpcBytes, ibytes);
            j.release(job);
        });
    }
}

/// The object of the request whose record is at `addr`, and its one handle (the table's room was checked). A frame of its own (KT13: the object's body is large).
#[inline(never)]
#[allow(clippy::expect_used)] // INVARIANT: the table's room was checked at the top
fn read_request_place(
    reg: &mut Kobjs,
    table: &mut HandleTable,
    q: &mut Quota,
    addr: usize,
) -> (Handle, ObjId) {
    let obj = q.make(reg, KObj::ReadRequest(ReadReqObj { addr, done: false }));
    (
        table
            .insert(reg, obj, Rights::READ_REQUEST)
            .expect("room was checked"),
        obj,
    )
}

/// The object of the read request behind a handle that carries READ (BAD_HANDLE, WRONG_TYPE, ACCESS_DENIED).
pub fn read_request_of(
    reg: &Registry<KObj>,
    table: &dyn Lookup,
    h: Handle,
) -> Result<ObjId, Status> {
    let (r, out) = resolve_with_id(
        reg,
        table,
        h,
        Some(abi::info::kind::READ_REQUEST),
        Rights::READ,
        |o, id| match o {
            KObj::ReadRequest(_) => Ok(id),
            _ => Err(Status::WrongType),
        },
    )?;
    let _ = r;
    out
}
