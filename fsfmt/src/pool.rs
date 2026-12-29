//! The block pool: a device, a block allocator and the bookkeeping that keeps a block out of reuse while a retained
//! snapshot can still reach it (FS-SPEC section 3: "blocks freed in commit N are reused only when no retained superblock slot
//! can reach them"; invariant FI2).
//!
//! Generations: the tree's *open* generation is the one its next writes are born in; a commit closes it. A block born in
//! generation `b` and retired while generation `r` was open (the tree stopped using it) is reachable from exactly the
//! snapshots `s` with `b <= s < r`; it may be reused once none of those is retained.

use crate::blockset::BlockSet;
use crate::device::{DevError, Device, BLOCK};
use crate::node::{Node, NodeError, Ptr};
use falloc::{FMap, FVec, NoMemory, Reserved};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PoolError {
    Dev(DevError),
    Node(NodeError),
    /// No free block.
    NoSpace,
    /// More blocks were given back, or drawn from, than are promised: a bug of the caller (a promise given back twice).
    Promise,
    /// An allocation was refused (FA7): nothing the caller can see has changed, or the transaction under way is to be rolled back.
    NoMemory,
}

impl From<NoMemory> for PoolError {
    fn from(_: NoMemory) -> PoolError {
        PoolError::NoMemory
    }
}

impl From<DevError> for PoolError {
    fn from(e: DevError) -> PoolError {
        PoolError::Dev(e)
    }
}

impl From<NodeError> for PoolError {
    fn from(e: NodeError) -> PoolError {
        match e {
            NodeError::NoMemory => PoolError::NoMemory,
            e => PoolError::Node(e),
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct Retired {
    addr: u64,
    birth: u64,
    retired_in: u64,
}

/// The retained snapshots a pool keeps room for (the last commit and the one being made).
const LIVE_KEPT: usize = 4;

pub struct Pool<D: Device> {
    pub dev: D,
    /// The tree these blocks belong to (in every header).
    pub owner: u64,
    /// The generation the next writes are born in.
    pub open_gen: u64,
    next: u64,
    /// One past the last block the pool may hand out.
    limit: u64,
    /// The blocks that can be handed out again, the lowest last. **Its room is the volume's block count, had when the pool is made** (a block is in it once at most), so that
    /// giving a block back, ending and rolling back a transaction allocate nothing (FA7).
    free: FVec<u64>,
    retired: FVec<Retired>,
    /// Inside a transaction.
    in_txn: bool,
    /// The blocks taken since `begin` and not given back.
    log: BlockSet,
    /// The blocks of `log` that were drawn from the reservation: they go back to it when they are given back, retired at once or rolled back.
    drawn: BlockSet,
    /// How many retirements there were at `begin`.
    txn_retired: usize,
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
    /// Retained snapshots: generation to how many hold it. Room for the few a volume retains is kept, so that a commit allocates nothing.
    live: FMap<u64, u32>,
}

impl<D: Device> Pool<D> {
    /// A pool over `dev`; blocks `first..` are available (the blocks before are for the superblock rings, step 2).
    pub fn new(dev: D, owner: u64, first: u64) -> Result<Pool<D>, NoMemory> {
        let limit = dev.blocks();
        Pool::build(dev, owner, 1, first, limit)
    }

    /// A pool for a mounted volume: blocks up to `limit` belong to it, and the next writes are born in generation `open_gen`. No block is free until
    /// [`Pool::set_free`] says which are. All the room a transaction needs to be undone is had here (FA7).
    pub fn mounted(dev: D, owner: u64, open_gen: u64, limit: u64) -> Result<Pool<D>, NoMemory> {
        Pool::build(dev, owner, open_gen, limit, limit)
    }

    fn build(
        dev: D,
        owner: u64,
        open_gen: u64,
        next: u64,
        limit: u64,
    ) -> Result<Pool<D>, NoMemory> {
        let cap = usize::try_from(limit).map_err(|_| NoMemory)?;
        let mut live = FMap::new();
        live.fit_for(LIVE_KEPT)?;
        Ok(Pool {
            dev,
            owner,
            open_gen,
            next,
            limit,
            free: FVec::try_with_capacity(cap)?,
            retired: FVec::new(),
            in_txn: false,
            log: BlockSet::try_new(limit)?,
            drawn: BlockSet::try_new(limit)?,
            txn_retired: 0,
            reserved: 0,
            draw_left: 0,
            drawing: false,
            overruns: 0,
            reserve: 0,
            use_reserve: false,
            live,
        })
    }

    /// Replace the free list (mount: everything the newest root does not reach), given in ascending order.
    pub fn set_free(&mut self, free: impl Iterator<Item = u64>) {
        self.free.clear();
        for a in free {
            self.free.try_push(a).reserved();
        }
        // the lowest address is handed out first
        self.free.reverse();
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
    pub fn pin(&mut self, gen: u64) -> Result<(), NoMemory> {
        match self.live.get_mut(&gen) {
            Some(n) => *n += 1,
            None => {
                self.live.try_insert(gen, 1)?;
            }
        }
        Ok(())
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
        let drawn = self.draw_left > 0 && self.reserved > 0 && self.in_txn;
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
        if self.in_txn {
            self.log.insert(a);
            if drawn {
                self.drawn.insert(a);
            }
        }
        Ok(a)
    }

    /// A block the transaction took goes back to the free list: a drawn one goes back to the promise.
    fn give_up(&mut self, addr: u64) {
        if self.in_txn {
            self.log.remove(addr);
            if self.drawn.remove(addr) {
                self.draw_left += 1;
                self.reserved += 1;
            }
        }
    }

    /// Return a block `take` gave out that was never used.
    fn give_back(&mut self, addr: u64) {
        self.give_up(addr);
        self.free.try_push(addr).reserved();
    }

    /// Start a transaction: until `end` or `rollback`, the blocks taken and the blocks retired are remembered.
    pub fn begin(&mut self) {
        self.in_txn = true;
        self.txn_retired = self.retired.len();
    }

    /// Keep what the transaction did. Allocates nothing.
    pub fn end(&mut self) {
        if core::mem::take(&mut self.in_txn) {
            self.log.drain(|_| {});
            self.drawn.drain(|_| {});
            // what was born in the open generation and retired in it is reachable from no snapshot: free it now
            let open = self.open_gen;
            let mut i = self.txn_retired;
            while i < self.retired.len() {
                if self.retired[i].birth == open {
                    if let Some(r) = self.retired.swap_remove(i) {
                        self.free.try_push(r.addr).reserved();
                    }
                } else {
                    i += 1;
                }
            }
        }
    }

    /// Undo the transaction's effect on the pool: the blocks it took are free again and what it retired is live again. **Allocates nothing** (FA7):
    /// it is what a refused allocation is answered with.
    /// (The caller puts the tree root back; nothing on the device needs undoing, since nothing points at those blocks.)
    pub fn rollback(&mut self) {
        if core::mem::take(&mut self.in_txn) {
            self.retired.truncate(self.txn_retired);
            // (a drawn block that was never kept is promised again: the run may be tried again)
            self.reserved += self.drawn.len();
            self.draw_left += self.drawn.len();
            self.drawn.drain(|_| {});
            let free = &mut self.free;
            self.log.drain(|a| free.try_push(a).reserved());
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

    /// The tree has stopped using `ptr`'s block as of the open generation. A refusal (`NoMemory`, a transaction rolls back) changes nothing.
    pub fn retire(&mut self, ptr: &Ptr) -> Result<(), PoolError> {
        // a block this transaction wrote is reachable from nothing else, not even the root a rollback would restore
        if self.in_txn && self.log.contains(ptr.addr) {
            self.give_back(ptr.addr);
            return Ok(());
        }
        self.retired.try_push(Retired {
            addr: ptr.addr,
            birth: ptr.gen,
            retired_in: self.open_gen,
        })?;
        Ok(())
    }

    /// Move to the free list every retired block no retained snapshot can reach. Returns how many. Allocates nothing.
    pub fn reclaim(&mut self) -> usize {
        let live = &self.live;
        let free = &mut self.free;
        let mut freed = 0;
        self.retired.retain(|r| {
            if live.range(r.birth..r.retired_in).next().is_some() {
                true
            } else {
                free.try_push(r.addr).reserved();
                freed += 1;
                false
            }
        });
        freed
    }
}
