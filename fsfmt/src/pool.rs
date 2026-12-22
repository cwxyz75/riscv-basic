//! The block pool: a device, a block allocator and the bookkeeping that keeps a block out of reuse while a retained
//! snapshot can still reach it (FS-SPEC section 3: "blocks freed in commit N are reused only when no retained superblock slot
//! can reach them"; invariant FI2).
//!
//! Generations: the tree's *open* generation is the one its next writes are born in; a commit closes it. A block born in
//! generation `b` and retired while generation `r` was open (the tree stopped using it) is reachable from exactly the
//! snapshots `s` with `b <= s < r`; it may be reused once none of those is retained.

use crate::device::{DevError, Device, BLOCK};
use crate::node::{Node, NodeError, Ptr};
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec::Vec;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PoolError {
    Dev(DevError),
    Node(NodeError),
    /// No free block.
    NoSpace,
    /// More blocks were given back, or drawn from, than are promised: a bug of the caller (a promise given back twice).
    Promise,
}

impl From<DevError> for PoolError {
    fn from(e: DevError) -> PoolError {
        PoolError::Dev(e)
    }
}

impl From<NodeError> for PoolError {
    fn from(e: NodeError) -> PoolError {
        PoolError::Node(e)
    }
}

/// What a transaction remembers.
#[derive(Debug, Default)]
struct Txn {
    /// The blocks taken since `begin`.
    log: BTreeSet<u64>,
    /// How many retirements there were at `begin`.
    retired: usize,
    /// The blocks of `log` that were drawn from the reservation: they go back to it when they are given back, retired at once or rolled back.
    drawn: BTreeSet<u64>,
}

#[derive(Debug, Clone, Copy)]
struct Retired {
    addr: u64,
    birth: u64,
    retired_in: u64,
}

pub struct Pool<D: Device> {
    pub dev: D,
    /// The tree these blocks belong to (in every header).
    pub owner: u64,
    /// The generation the next writes are born in.
    pub open_gen: u64,
    next: u64,
    /// One past the last block the pool may hand out.
    limit: u64,
    free: Vec<u64>,
    retired: Vec<Retired>,
    /// Inside a transaction: the blocks taken since `begin`, how many retirements there were, and which of the blocks were drawn from the reservation.
    txn: Option<Txn>,
    /// Blocks promised to writeback (STR10): an ordinary `take` sees `available - reserve - reserved`; a writeback transaction draws from its own part (`begin_draw`).
    reserved: u64,
    /// What the transaction under way may still draw from `reserved` (`begin_draw`).
    draw_left: u64,
    /// A draw is open (`begin_draw` ... `end_draw`); and how many takes it made after its share was spent.
    drawing: bool,
    overruns: u64,
    /// Blocks kept back from ordinary writes so that deleting still works on a full volume.
    reserve: u64,
    /// Inside the deleting paths: the reserve may be used.
    use_reserve: bool,
    /// Retained snapshots: generation to how many hold it.
    live: BTreeMap<u64, u32>,
}

impl<D: Device> Pool<D> {
    /// A pool over `dev`; blocks `first..` are available (the blocks before are for the superblock rings, step 2).
    pub fn new(dev: D, owner: u64, first: u64) -> Pool<D> {
        let limit = dev.blocks();
        Pool {
            dev,
            owner,
            open_gen: 1,
            next: first,
            limit,
            free: Vec::new(),
            retired: Vec::new(),
            txn: None,
            reserved: 0,
            draw_left: 0,
            drawing: false,
            overruns: 0,
            reserve: 0,
            use_reserve: false,
            live: BTreeMap::new(),
        }
    }

    /// A pool for a mounted volume: blocks `first..limit` belong to it, `free` are the ones nothing reaches, and the next
    /// writes are born in generation `open_gen`.
    pub fn mounted(dev: D, owner: u64, open_gen: u64, limit: u64, mut free: Vec<u64>) -> Pool<D> {
        // the lowest address is handed out first
        free.sort_unstable_by(|a, b| b.cmp(a));
        Pool {
            dev,
            owner,
            open_gen,
            next: limit,
            limit,
            free,
            retired: Vec::new(),
            txn: None,
            reserved: 0,
            draw_left: 0,
            drawing: false,
            overruns: 0,
            reserve: 0,
            use_reserve: false,
            live: BTreeMap::new(),
        }
    }

    /// Replace the free list (mount: everything the newest root does not reach).
    pub fn set_free(&mut self, mut free: Vec<u64>) {
        free.sort_unstable_by(|a, b| b.cmp(a));
        self.free = free;
    }

    pub fn free_blocks(&self) -> usize {
        self.free.len()
    }

    pub fn retired_blocks(&self) -> usize {
        self.retired.len()
    }

    /// The addresses on the free list (test hook: none may be reachable from a retained snapshot).
    pub fn free_list(&self) -> &[u64] {
        &self.free
    }

    /// Blocks handed out so far (high-water mark of the bump allocator).
    pub fn high_water(&self) -> u64 {
        self.next
    }

    /// A snapshot committed at generation `gen` is retained (its blocks stay out of reuse) until `unpin`.
    pub fn pin(&mut self, gen: u64) {
        *self.live.entry(gen).or_insert(0) += 1;
    }

    pub fn unpin(&mut self, gen: u64) {
        if let Some(n) = self.live.get_mut(&gen) {
            *n -= 1;
            if *n == 0 {
                self.live.remove(&gen);
            }
        }
    }

    /// Keep `blocks` back from ordinary writes (see `allow_reserve`).
    pub fn set_reserve(&mut self, blocks: u64) {
        self.reserve = blocks;
    }

    /// Let the writes of the deleting paths (unlink, shrink, reap) use the reserve.
    pub fn allow_reserve(&mut self, on: bool) {
        self.use_reserve = on;
    }

    /// Blocks that can be handed out: the free list and what the bump allocator has not reached.
    pub fn available(&self) -> u64 {
        self.free.len() as u64 + (self.limit - self.next.min(self.limit))
    }

    /// Blocks promised to writeback and not yet drawn.
    pub fn reserved(&self) -> u64 {
        self.reserved
    }

    /// Promise `n` blocks to a writeback (STR10: a page is allowed to go dirty only when the blocks to write it are promised, so that a store through a mapping never meets a full disk at
    /// writeback). Refused with `NoSpace` unless `n` blocks are free beyond the reserve for deleting and everything promised already. Ordinary writes cannot take a promised block.
    pub fn reserve_blocks(&mut self, n: u64) -> Result<(), PoolError> {
        let floor = self.reserve.saturating_add(self.reserved);
        if self.available().saturating_sub(floor) < n {
            return Err(PoolError::NoSpace);
        }
        self.reserved += n;
        Ok(())
    }

    /// Give back `n` promised blocks that were not used (the pages were cut, the file went, the grant was taken back). More than is promised is a promise given back twice: **an error**, and nothing changes.
    pub fn unreserve_blocks(&mut self, n: u64) -> Result<(), PoolError> {
        if n > self.reserved {
            return Err(PoolError::Promise);
        }
        self.reserved -= n;
        Ok(())
    }

    /// The transaction that follows (`begin` ... `end`) may take up to `n` blocks from the promised ones: **`n` is the caller's own share** of the pool's total (the pool does not know who holds what;
    /// a caller that names more than is promised in all is refused with `Promise`). The blocks it takes come off `reserved`. A take beyond `n` in the transaction is an ordinary one and counts in
    /// `overruns`: a writer that prices its transaction right never makes one.
    pub fn begin_draw(&mut self, n: u64) -> Result<(), PoolError> {
        if n > self.reserved {
            return Err(PoolError::Promise);
        }
        self.draw_left = n;
        self.drawing = true;
        Ok(())
    }

    /// The transaction is over: the promised blocks it did not draw (its caller gives them back with `unreserve_blocks`, or keeps them).
    pub fn end_draw(&mut self) -> u64 {
        self.drawing = false;
        core::mem::take(&mut self.draw_left)
    }

    /// Takes made by a transaction that was drawing, after its share was spent (the test hook of "no ordinary block was taken").
    pub fn overruns(&self) -> u64 {
        self.overruns
    }

    fn take(&mut self) -> Result<u64, PoolError> {
        let available = self.available();
        let drawn = self.draw_left > 0 && self.reserved > 0 && self.txn.is_some();
        if !drawn {
            if self.drawing {
                self.overruns += 1;
            }
            // (the deleting paths use the blocks kept for them, never the promised ones)
            let floor = self.reserved + if self.use_reserve { 0 } else { self.reserve };
            if available <= floor {
                return Err(PoolError::NoSpace);
            }
        }
        let a = if let Some(a) = self.free.pop() {
            a
        } else if self.next >= self.limit {
            return Err(PoolError::NoSpace);
        } else {
            self.next += 1;
            self.next - 1
        };
        if drawn {
            self.draw_left -= 1;
            self.reserved -= 1;
        }
        if let Some(t) = &mut self.txn {
            t.log.insert(a);
            if drawn {
                t.drawn.insert(a);
            }
        }
        Ok(a)
    }

    /// A block the transaction took goes back to the free list: a drawn one goes back to the promise.
    fn give_up(&mut self, addr: u64) {
        if let Some(t) = &mut self.txn {
            t.log.remove(&addr);
            if t.drawn.remove(&addr) {
                self.draw_left += 1;
                self.reserved += 1;
            }
        }
    }

    /// Return a block `take` gave out that was never used.
    fn give_back(&mut self, addr: u64) {
        self.give_up(addr);
        self.free.push(addr);
    }

    /// Start a transaction: until `end` or `rollback`, the blocks taken and the blocks retired are remembered.
    pub fn begin(&mut self) {
        self.txn = Some(Txn {
            retired: self.retired.len(),
            ..Txn::default()
        });
    }

    /// Keep what the transaction did.
    pub fn end(&mut self) {
        if let Some(Txn { retired: from, .. }) = self.txn.take() {
            // what was born in the open generation and retired in it is reachable from no snapshot: free it now
            let open = self.open_gen;
            let mut i = from;
            while i < self.retired.len() {
                if self.retired[i].birth == open {
                    self.free.push(self.retired.swap_remove(i).addr);
                } else {
                    i += 1;
                }
            }
        }
    }

    /// Undo the transaction's effect on the pool: the blocks it took are free again and what it retired is live again.
    /// (The caller puts the tree root back; nothing on the device needs undoing, since nothing points at those blocks.)
    pub fn rollback(&mut self) {
        if let Some(t) = self.txn.take() {
            self.retired.truncate(t.retired);
            // (a drawn block that was never kept is promised again: the run may be tried again)
            self.reserved += t.drawn.len() as u64;
            self.draw_left += t.drawn.len() as u64;
            self.free.extend(t.log);
        }
        self.use_reserve = false;
    }

    /// Write one block of file data to a fresh block born in the open generation. Its check field is the block's CRC.
    pub fn write_data(&mut self, data: &[u8; BLOCK]) -> Result<Ptr, PoolError> {
        let addr = self.take()?;
        if let Err(e) = self.dev.write(addr, data) {
            self.give_back(addr);
            return Err(e.into());
        }
        Ok(Ptr {
            addr,
            gen: self.open_gen,
            check: Ptr::check_of(data),
        })
    }

    /// Read a block of file data and verify it against the pointer's check field.
    pub fn read_data(&mut self, ptr: &Ptr) -> Result<[u8; BLOCK], PoolError> {
        let mut b = [0u8; BLOCK];
        self.dev.read(ptr.addr, &mut b)?;
        if Ptr::check_of(&b) != ptr.check {
            return Err(NodeError::Check.into());
        }
        Ok(b)
    }

    /// Write `node` to a fresh block born in the open generation; returns its pointer.
    pub fn write_node(&mut self, node: &Node) -> Result<Ptr, PoolError> {
        let addr = self.take()?;
        let block = node.encode(addr, self.open_gen, self.owner);
        if let Err(e) = self.dev.write(addr, &block) {
            self.give_back(addr);
            return Err(e.into());
        }
        Ok(Ptr {
            addr,
            gen: self.open_gen,
            check: Ptr::check_of(&block),
        })
    }

    /// Read and verify the node `ptr` names.
    pub fn read_node(&mut self, ptr: &Ptr) -> Result<Node, PoolError> {
        let mut block = [0u8; BLOCK];
        self.dev.read(ptr.addr, &mut block)?;
        Ok(Node::decode(&block, ptr, self.owner)?)
    }

    /// The tree has stopped using `ptr`'s block as of the open generation.
    pub fn retire(&mut self, ptr: &Ptr) {
        // a block this transaction wrote is reachable from nothing else, not even the root a rollback would restore
        if self.txn.as_ref().is_some_and(|t| t.log.contains(&ptr.addr)) {
            self.give_up(ptr.addr);
            self.free.push(ptr.addr);
            return;
        }
        self.retired.push(Retired {
            addr: ptr.addr,
            birth: ptr.gen,
            retired_in: self.open_gen,
        });
    }

    /// Move to the free list every retired block no retained snapshot can reach. Returns how many.
    pub fn reclaim(&mut self) -> usize {
        let live = &self.live;
        let mut freed = 0;
        let mut keep = Vec::new();
        for r in self.retired.drain(..) {
            if live.range(r.birth..r.retired_in).next().is_some() {
                keep.push(r);
            } else {
                self.free.push(r.addr);
                freed += 1;
            }
        }
        self.retired = keep;
        freed
    }
}
