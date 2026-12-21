//! `fsd`'s block cache and the continuation of a request that misses in it (SIO3; OD280 D7). The pure half: what is cached, what is
//! being read, and which request may run again, over the [`Disk`] trait (the block ring in `fsd`, a scripted disk in
//! `doofs/tests/bcache.rs`).
//!
//! **A miss does not block.** `Fs` is synchronous, so a request that needs a block nobody has read cannot wait for it in the
//! middle: during an **attempt** ([`CachedDevice::begin`]) a read that misses starts the read and fails, the operation unwinds
//! (a transaction rolls back), [`CachedDevice::end`] says which block is awaited, and the caller keeps the request in
//! [`Suspended`] and runs it **again from the start** when the block is here. Running it again is safe because nothing it did
//! before is left: after a miss every read and write fails, and once the attempt has done something that would be done twice
//! ([`fsfmt::Device::commit_point`]: a transaction kept, a reply about to go) a later miss waits instead. So the caller has one
//! rule: after a miss, say nothing and change nothing ([`fsfmt::Device::missed`]).
//!
//! **A completion runs the one request that waited for it.** [`Suspended`] keeps a parked request under an id, and the device keeps, for each
//! block being read, the ids that wait for it: when that block's read ends (whatever its outcome) the waiters are put on a ready list, and
//! [`Suspended::take_ready`] takes the front of it. A request whose block was not being read (no room for the read) waits for the next read to
//! end, one request per read that ends, or for the disk to be idle. Nothing walks the parked requests.
//!
//! A request that has been run [`MAX_RESTARTS`] times (a scan of many uncached blocks, or a cache too small for it) waits on its
//! misses, so it always ends.
//!
//! **What waits, waits with a call** ([`Disk::read`]): the disk is then the one thing waited for and is lent the waiter's
//! priority. Only the reads of a request that is set aside, and the reads ahead, are left outstanding.
//!
//! **A read ahead that fails says nothing**: its blocks are then read one at a time, when asked for, and only such a read
//! reports the failure.
//!
//! **The cache** is write-through over whole blocks, the least recently used dropped first; every block of it is what the disk
//! holds, so any can go. A read that a write overtook (the write is later in the disk's order) is thrown away when it arrives.
//! Outside an attempt (the mount, a commit, a writeback) a miss waits, as a device without a cache does.

use alloc::boxed::Box;
use alloc::collections::{BTreeMap, BTreeSet, VecDeque};
use alloc::vec::Vec;
use fsfmt::{DevError, Device, BLOCK};

/// The most blocks one read of the disk asks for (128 KiB).
pub const MAX_RUN: usize = 32;
/// An attempt after this many runs waits on a miss instead of being run again.
pub const MAX_RESTARTS: u32 = 32;

/// Where the blocks of a read that has ended go: each block's number, and its bytes or the failure.
pub type Sink<'a> = dyn FnMut(u64, Result<&[u8; BLOCK], DevError>) + 'a;

/// The device under the cache: reads that are started and end later, in any order.
pub trait Disk {
    fn blocks(&self) -> u64;
    /// Read one block and wait for it.
    fn read(&mut self, addr: u64, buf: &mut [u8; BLOCK]) -> Result<(), DevError>;
    /// Start reading `count` blocks (1 to [`MAX_RUN`], inside the device) from `addr`. `Ok(false)`: no room for it until a read
    /// ends. `Err`: the device is gone.
    fn start_read(&mut self, addr: u64, count: usize) -> Result<bool, DevError>;
    /// One read that has ended, if any, without waiting: `block` is called for each of its blocks in order, with the bytes or
    /// the failure, and the result is `true`. `false` also says that the disk will signal when one ends.
    fn completion(&mut self, block: &mut Sink<'_>) -> bool;
    /// Write one block and wait for it. It is not ordered against the reads outstanding.
    fn write(&mut self, addr: u64, data: &[u8; BLOCK]) -> Result<(), DevError>;
    /// Every write so far is durable.
    fn flush(&mut self) -> Result<(), DevError>;
}

/// A block being read.
#[derive(Clone, Copy)]
struct Pending {
    /// Written since: what arrives is thrown away.
    stale: bool,
    /// Read ahead: nobody was told it would come, and its failure is nobody's.
    hint: bool,
}

struct Cached {
    data: Box<[u8; BLOCK]>,
    stamp: u64,
}

/// What an attempt that missed waits for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Wait {
    addr: u64,
    /// The reads that had ended when it was parked: a read that could not be started is tried again after another has ended.
    ended: u64,
    /// How often the request has been run.
    pub runs: u32,
}

/// A [`Disk`] with a cache, as the [`Device`] a filesystem runs on.
pub struct CachedDevice<D: Disk> {
    disk: D,
    cap: usize,
    blocks: BTreeMap<u64, Cached>,
    /// Stamp to block: the least recently used first.
    lru: BTreeMap<u64, u64>,
    tick: u64,
    pending: BTreeMap<u64, Pending>,
    /// The blocks a read ahead failed on: not read ahead again.
    alone: BTreeSet<u64>,
    /// The blocks whose read failed and whose reader has not been told.
    failed: BTreeSet<u64>,
    ended: u64,
    may_miss: bool,
    missed: Option<u64>,
    /// The parked requests (ids of a [`Suspended`]) that wait for a block being read, by block.
    watchers: BTreeMap<u64, VecDeque<u64>>,
    /// Those whose block was not being read, so a read could not be started for them: one is woken for each read that ends.
    no_room: VecDeque<u64>,
    /// Those that may run again, in the order they became ready.
    woken: VecDeque<u64>,
}

impl<D: Disk> CachedDevice<D> {
    /// A cache of at most `cap` blocks (at least 1) over `disk`.
    pub fn new(disk: D, cap: usize) -> CachedDevice<D> {
        CachedDevice {
            disk,
            cap: cap.max(1),
            blocks: BTreeMap::new(),
            lru: BTreeMap::new(),
            tick: 0,
            pending: BTreeMap::new(),
            alone: BTreeSet::new(),
            failed: BTreeSet::new(),
            ended: 0,
            may_miss: false,
            missed: None,
            watchers: BTreeMap::new(),
            no_room: VecDeque::new(),
            woken: VecDeque::new(),
        }
    }

    pub fn disk(&self) -> &D {
        &self.disk
    }

    pub fn disk_mut(&mut self) -> &mut D {
        &mut self.disk
    }

    /// Blocks cached.
    pub fn resident(&self) -> usize {
        self.blocks.len()
    }

    /// Blocks being read.
    pub fn reading(&self) -> usize {
        self.pending.len()
    }

    /// Drop the least recently used blocks until at most `target` are cached, and say how many went (memory is short, IOL3: every cached block is
    /// a copy of the disk, so any can go; a block being read is not cached yet, and is not touched).
    pub fn trim_to(&mut self, target: usize) -> usize {
        let mut dropped = 0;
        while self.blocks.len() > target {
            let Some((_, victim)) = self.lru.pop_first() else {
                break;
            };
            if self.blocks.remove(&victim).is_some() {
                dropped += 1;
            }
        }
        dropped
    }

    /// Drop every cached block (memory is short: they are all copies of the disk).
    pub fn drop_cache(&mut self) {
        self.blocks.clear();
        self.lru.clear();
        self.alone.clear();
    }

    /// Start an attempt at a request that has been run `runs` times before.
    pub fn begin(&mut self, runs: u32) {
        self.may_miss = runs < MAX_RESTARTS;
        self.missed = None;
    }

    /// End the attempt. `Some`: it missed, so what it did counts for nothing; run it again when [`Self::ready`].
    pub fn end(&mut self, runs: u32) -> Option<Wait> {
        self.may_miss = false;
        let missed = self.missed.take();
        self.drain();
        missed.map(|addr| Wait {
            addr,
            ended: self.ended,
            runs: runs + 1,
        })
    }

    /// Has what `w` waits for happened?
    pub fn ready(&self, w: &Wait) -> bool {
        !self.pending.contains_key(&w.addr)
            && (self.blocks.contains_key(&w.addr)
                || self.failed.contains(&w.addr)
                || self.ended != w.ended
                || self.pending.is_empty())
    }

    /// Take every read that has ended.
    pub fn drain(&mut self) {
        // (each turn ends one outstanding read: at most as many turns as blocks pending, and one that finds none)
        while self.complete() {}
    }

    fn complete(&mut self) -> bool {
        let (pending, failed) = (&mut self.pending, &mut self.failed);
        let alone = &mut self.alone;
        let (watchers, woken) = (&mut self.watchers, &mut self.woken);
        let (blocks, lru, tick, cap) = (&mut self.blocks, &mut self.lru, &mut self.tick, self.cap);
        let got = self.disk.completion(&mut |addr, data| {
            let Some(p) = pending.remove(&addr) else {
                return;
            };
            // (whatever the outcome, those that waited for this block can run again)
            if let Some(ids) = watchers.remove(&addr) {
                woken.extend(ids);
            }
            match data {
                _ if p.stale => {}
                Ok(data) => {
                    alone.remove(&addr);
                    insert(blocks, lru, tick, cap, addr, data);
                }
                // (read by a call meanwhile: its bytes are here, and the failure is nobody's)
                Err(_) if blocks.contains_key(&addr) => {}
                Err(_) if p.hint => {
                    alone.insert(addr);
                }
                Err(_) => {
                    failed.insert(addr);
                }
            }
        });
        self.ended += u64::from(got);
        if got {
            // (a read has ended: room for one request that could not start its read)
            if let Some(id) = self.no_room.pop_front() {
                self.woken.push_back(id);
            }
        }
        got
    }

    /// Park the request `id` that waits as `w` says: with the block's read, or for the next read to end, or as ready at once.
    fn register(&mut self, id: u64, w: &Wait) {
        if self.pending.contains_key(&w.addr) {
            self.watchers.entry(w.addr).or_default().push_back(id);
        } else if self.ready(w) {
            self.woken.push_back(id);
        } else {
            self.no_room.push_back(id);
        }
    }

    /// With nothing being read no read will end to wake a request that waits for room: one of them runs.
    fn wake_stranded(&mut self) {
        if self.woken.is_empty() && self.pending.is_empty() {
            if let Some(id) = self.no_room.pop_front() {
                self.woken.push_back(id);
            }
        }
    }

    fn start(&mut self, addr: u64, count: usize, hint: bool) -> Result<bool, DevError> {
        let started = self.disk.start_read(addr, count)?;
        if started {
            for a in addr..addr + count as u64 {
                self.pending.insert(a, Pending { stale: false, hint });
            }
        }
        Ok(started)
    }

    fn hit(&mut self, addr: u64, buf: &mut [u8; BLOCK]) -> bool {
        let Some(c) = self.blocks.get_mut(&addr) else {
            return false;
        };
        buf.copy_from_slice(&c.data[..]);
        self.lru.remove(&c.stamp);
        self.tick += 1;
        c.stamp = self.tick;
        self.lru.insert(self.tick, addr);
        true
    }

    /// Read `addr`, waiting for it (with a read of it left outstanding or not: that one brings the same bytes, or is stale).
    fn wait_for(&mut self, addr: u64, buf: &mut [u8; BLOCK]) -> Result<(), DevError> {
        self.disk.read(addr, buf)?;
        self.alone.remove(&addr);
        insert(
            &mut self.blocks,
            &mut self.lru,
            &mut self.tick,
            self.cap,
            addr,
            buf,
        );
        Ok(())
    }
}

fn insert(
    blocks: &mut BTreeMap<u64, Cached>,
    lru: &mut BTreeMap<u64, u64>,
    tick: &mut u64,
    cap: usize,
    addr: u64,
    data: &[u8; BLOCK],
) {
    *tick += 1;
    // (the block dropped gives its box to the new one)
    let mut spare = None;
    if let Some(old) = blocks.remove(&addr) {
        lru.remove(&old.stamp);
        spare = Some(old.data);
    }
    while blocks.len() >= cap {
        let Some((_, victim)) = lru.pop_first() else {
            break;
        };
        spare = blocks.remove(&victim).map(|c| c.data);
    }
    let mut boxed = spare.unwrap_or_else(|| Box::new([0; BLOCK]));
    boxed.copy_from_slice(data);
    blocks.insert(
        addr,
        Cached {
            data: boxed,
            stamp: *tick,
        },
    );
    lru.insert(*tick, addr);
}

impl<D: Disk> Device for CachedDevice<D> {
    fn blocks(&self) -> u64 {
        self.disk.blocks()
    }

    fn read(&mut self, addr: u64, buf: &mut [u8; BLOCK]) -> Result<(), DevError> {
        if self.missed.is_some() {
            return Err(DevError::Io);
        }
        if addr >= self.disk.blocks() {
            return Err(DevError::Range);
        }
        if self.hit(addr, buf) {
            return Ok(());
        }
        if self.failed.remove(&addr) {
            return Err(DevError::Io);
        }
        if self.may_miss {
            if !self.pending.contains_key(&addr) {
                // (no room: the request waits for another read to end and asks again)
                self.start(addr, 1, false)?;
            }
            self.missed = Some(addr);
            return Err(DevError::Io);
        }
        let r = self.wait_for(addr, buf);
        self.drain();
        r
    }

    fn write(&mut self, addr: u64, data: &[u8; BLOCK]) -> Result<(), DevError> {
        if self.missed.is_some() {
            return Err(DevError::Io);
        }
        let r = self.disk.write(addr, data);
        if let Some(p) = self.pending.get_mut(&addr) {
            p.stale = true;
        }
        self.failed.remove(&addr);
        self.alone.remove(&addr);
        match r {
            Ok(()) => insert(
                &mut self.blocks,
                &mut self.lru,
                &mut self.tick,
                self.cap,
                addr,
                data,
            ),
            // (what the disk holds now is not known)
            Err(_) => {
                if let Some(c) = self.blocks.remove(&addr) {
                    self.lru.remove(&c.stamp);
                }
            }
        }
        self.drain();
        r
    }

    fn flush(&mut self) -> Result<(), DevError> {
        if self.missed.is_some() {
            return Err(DevError::Io);
        }
        let r = self.disk.flush();
        self.drain();
        r
    }

    /// Start reading what is neither cached nor being read, neighbours together. At most half the cache, so that the first is
    /// still there when the last arrives. A hint: nothing waits and nothing fails.
    fn prefetch(&mut self, addrs: &[u64]) {
        if self.missed.is_some() {
            return;
        }
        let most = (self.cap / 2).max(1);
        let want: Vec<u64> = addrs
            .iter()
            .copied()
            .filter(|a| {
                *a < self.disk.blocks()
                    && !self.blocks.contains_key(a)
                    && !self.pending.contains_key(a)
                    && !self.alone.contains(a)
            })
            .take(most)
            .collect();
        let mut at = 0;
        while at < want.len() {
            let mut end = at + 1;
            while end < want.len() && end - at < MAX_RUN && want[end] == want[end - 1] + 1 {
                end += 1;
            }
            for a in &want[at..end] {
                self.failed.remove(a);
            }
            if !matches!(self.start(want[at], end - at, true), Ok(true)) {
                break;
            }
            at = end;
        }
        self.drain();
    }

    fn commit_point(&mut self) -> bool {
        if self.missed.is_some() {
            return false;
        }
        self.may_miss = false;
        true
    }

    fn missed(&self) -> bool {
        self.missed.is_some()
    }
}

/// The requests that wait for a block, each under an id; the device says which may run ([`CachedDevice`]'s ready list).
pub struct Suspended<T> {
    items: BTreeMap<u64, (Wait, T)>,
    next: u64,
    examined: u64,
}

impl<T> Default for Suspended<T> {
    fn default() -> Suspended<T> {
        Suspended {
            items: BTreeMap::new(),
            next: 0,
            examined: 0,
        }
    }
}

impl<T> Suspended<T> {
    /// Park `work`, which waits as `wait` (the result of [`CachedDevice::end`] on `dev`) says.
    pub fn push<D: Disk>(&mut self, dev: &mut CachedDevice<D>, wait: Wait, work: T) {
        let id = self.next;
        self.next += 1;
        dev.register(id, &wait);
        self.items.insert(id, (wait, work));
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// How many parked requests `take_ready` has looked at in all: one for each it returned.
    pub fn examined(&self) -> u64 {
        self.examined
    }

    /// Is there one that may run?
    pub fn any_ready<D: Disk>(&self, dev: &mut CachedDevice<D>) -> bool {
        dev.wake_stranded();
        !dev.woken.is_empty()
    }

    /// Take the request that became ready first (its block is here, or has failed).
    pub fn take_ready<D: Disk>(&mut self, dev: &mut CachedDevice<D>) -> Option<(Wait, T)> {
        dev.wake_stranded();
        while let Some(id) = dev.woken.pop_front() {
            self.examined += 1;
            if let Some(x) = self.items.remove(&id) {
                return Some(x);
            }
        }
        None
    }
}
