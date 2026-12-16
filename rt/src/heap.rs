//! The user heap (S4-SPEC section 9; LSC1, OD280, OD372): the `#[global_allocator]` of every program with the `heap` feature, Rust
//! and C alike (libc's `malloc` calls it). The logic is `heapcore` (pure, host-tested): size classes served from the calling
//! thread's cache with no lock and no atomic, a central part under a futex mutex that is never held across a system call, and
//! large sizes as mapped runs of their own, in one reserved range of [`HEAP_LIMIT`] bytes. This file is the machine under it:
//! the lock, the words of memory, `vmo_create` with `process_map`, and where a thread's cache is.
//!
//! **A thread's cache** is in its [`ThreadBlock`] (T244), which `tp` points to: the block `rt_start` makes for the first thread,
//! or the C library's thread control block. A thread with no block (one started with `thread_spawn` and no `tp`, or a `tp` of its
//! creator's own) allocates from the central part, under the lock.
//!
//! **Memory is charged when it is mapped** (`vmo_create` charges the whole size, OD192), so exhaustion (the job's page limit, the
//! machine's commit limit, the range) is a null return from the allocator and never a fault on first touch. A chunk or a large
//! run with nothing live in it goes back (`process_unmap`), except one of each, kept for the next request.

use crate::{sys, ThreadBlock, THREAD_BLOCK_MAGIC};
use alloc::alloc::{GlobalAlloc, Layout};
use core::sync::atomic::{AtomicU64, Ordering};
use heapcore::{Central, Env};
pub use heapcore::{ThreadCache, CHUNK_PAGES};

extern crate alloc;

/// Start of the reserved range (below `STACK_TOP`, away from the program image).
pub const HEAP_BASE: u64 = 0x08_0000_0000;
/// Largest heap: 128 MiB of address space (memory is charged to the job when mapped). Lua's stack-overflow test alone needs about
/// 70 MiB here (S7e).
pub const HEAP_LIMIT: usize = heapcore::RANGE;

const PROT_RW: u64 = 1 | 2;

pub struct UserHeap {
    /// Held for the bookkeeping only, never across a system call (`heapcore`); the last in any order, as nothing is taken under it.
    central: crate::sync::Mutex<Central>,
    /// Our `process_self` handle, once fetched (0: not yet).
    me: AtomicU64,
    /// How often the central lock has been taken (for tests: a steady path takes it at most once per cache batch).
    takes: AtomicU64,
}

impl UserHeap {
    pub const fn new() -> UserHeap {
        UserHeap {
            central: crate::sync::Mutex::new(Central::new()),
            me: AtomicU64::new(0),
            takes: AtomicU64::new(0),
        }
    }

    /// In a `fork` child (S11-FORK): the process handle the heap cached names the parent, and is closed in this table; the next
    /// mapping fetches the child's own. (The lock is free: `fork` is made by the only thread there is, outside the allocator.)
    pub fn after_fork(&self) {
        let h = self.me.swap(0, Ordering::Relaxed);
        if h != 0 {
            sys::handle_close(h);
        }
    }

    /// Bytes the heap has mapped (for tests).
    pub fn mapped(&self) -> usize {
        self.central.lock().mapped()
    }

    /// How often [`heapcore`] has taken the central lock (for tests).
    pub fn central_takes(&self) -> u64 {
        self.takes.load(Ordering::Relaxed)
    }

    /// The handle to our own process (0: the kernel refused it).
    fn me(&self) -> u64 {
        let h = self.me.load(Ordering::Relaxed);
        if h != 0 {
            return h;
        }
        let r = sys::process_self();
        if r.status != 0 {
            return 0;
        }
        match self
            .me
            .compare_exchange(0, r.a1 as u64, Ordering::Relaxed, Ordering::Relaxed)
        {
            Ok(_) => r.a1 as u64,
            // (another thread fetched it at the same time: one is enough)
            Err(first) => {
                sys::handle_close(r.a1 as u64);
                first
            }
        }
    }
}

impl Default for UserHeap {
    fn default() -> Self {
        Self::new()
    }
}

/// The heap's start (HD2). A fixed-address program (its stack is the kernel's default one, just below `STACK_TOP`) keeps `HEAP_BASE`. A position-independent one has
/// a stack and an image the kernel placed at random, so the heap starts at a page of the 4 GiB window above `HEAP_BASE` chosen by a hash of those two addresses:
/// the window lies below the mapping arena, so nothing the kernel places ANYWHERE can fall into the range the heap grows through.
fn pick_base() -> u64 {
    let probe = 0u8;
    let sp = core::ptr::addr_of!(probe) as u64;
    let top = abi::user::STACK_TOP;
    if sp <= top && sp >= top - (abi::user::STACK_RESERVE_PAGES + 1) * 4096 {
        return HEAP_BASE;
    }
    let image = core::ptr::addr_of!(HEAP) as u64;
    let mut x = (sp >> 12) ^ (image >> 12).rotate_left(23);
    x = (x ^ (x >> 29)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 32)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^= x >> 31;
    let slots = (0x1_0000_0000u64 - HEAP_LIMIT as u64) / 4096;
    HEAP_BASE + (x % slots) * 4096
}

impl Env for UserHeap {
    fn locked<R>(&self, f: impl FnOnce(&mut Central) -> R) -> R {
        let mut central = self.central.lock();
        // (under the lock: no atomic read-modify-write is needed to count)
        self.takes
            .store(self.takes.load(Ordering::Relaxed) + 1, Ordering::Relaxed);
        f(&mut central)
    }

    fn read(&self, addr: usize) -> usize {
        // SAFETY: `heapcore` reads only 8-aligned words of memory it had `map` make and has not unmapped, outside every block
        // that is handed out (`Env`'s contract, checked on every access by the host model).
        unsafe { core::ptr::read(addr as *const usize) }
    }

    fn write(&self, addr: usize, v: usize) {
        // SAFETY: as in `read`; the memory is mapped read-write.
        unsafe { core::ptr::write(addr as *mut usize, v) }
    }

    fn map(&self, addr: usize, len: usize) -> bool {
        let me = self.me();
        if me == 0 {
            return false;
        }
        let v = sys::vmo_create((len / 4096) as u64);
        if v.status != 0 {
            return false;
        }
        let vmo = v.a1 as u64;
        // (charged whole by `vmo_create` (OD192): exhaustion is a refusal there, so a failed allocation here, and a touch of the
        // pages never fails for want of a frame)
        let m = sys::process_map(me, vmo, addr as u64, 0, len as u64, PROT_RW);
        // The mapping holds the memory; our handle is not needed any more.
        sys::handle_close(vmo);
        m.status == 0
    }

    fn unmap(&self, addr: usize, len: usize) -> bool {
        sys::process_unmap_range(self.me(), addr as u64, len as u64).status == 0
    }

    fn base(&self) -> usize {
        pick_base() as usize
    }
}

/// The calling thread's block, if `tp` points to one.
fn block<'a>() -> Option<&'a ThreadBlock> {
    let tp = crate::thread_pointer();
    if tp == 0 {
        return None;
    }
    // SAFETY: a `tp` that is not 0 is a thread block of this thread's (`rt_start`'s, on its stack, or a C library's control block,
    // which begins with one) or memory of the thread's own that its creator chose (the contract of `ThreadBlock`); the magic word
    // says which. The cache in a block is touched only by its thread, which is in one allocator call at a time: the allocator does
    // not call itself and no signal handler runs inside it (handlers run where a program waits or calls the library, OD119).
    unsafe {
        let block = tp as *const ThreadBlock;
        if core::ptr::read(core::ptr::addr_of!((*block).magic)) != THREAD_BLOCK_MAGIC {
            return None;
        }
        Some(&*block)
    }
}

/// The calling thread's cache, if it has a block.
fn cache<'a>() -> Option<&'a mut ThreadCache> {
    // SAFETY: as in `block`: the cache of a block is touched only by its thread, which is in one allocator call at a time.
    block().map(|b| unsafe { &mut *b.cache.get() })
}

/// The calling thread's file message buffers (`fs`), out of its block; `None` if it keeps none yet, or has no block, or they are
/// in use by a call further up its stack.
pub(crate) fn take_buffers() -> Option<alloc::boxed::Box<crate::fs::Buffers>> {
    // SAFETY: only the block's own thread reaches its `buffers`, and holds no reference to them across this.
    block().and_then(|b| unsafe { (*b.buffers.get()).take() })
}

/// Keep `buffers` for the calling thread's next call (dropped if it has no block to keep them in).
pub(crate) fn put_buffers(buffers: alloc::boxed::Box<crate::fs::Buffers>) {
    if let Some(b) = block() {
        // SAFETY: as in `take_buffers`.
        unsafe { *b.buffers.get() = Some(buffers) };
    }
}

/// The calling thread is ending, or is about to leave its thread block for another: its message buffers are freed and its cache
/// goes back to the central part.
pub fn retire_thread() {
    drop(take_buffers());
    if let Some(cache) = cache() {
        heapcore::retire(&HEAP, cache);
    }
}

/// `sys::thread_exit` of a thread whose block is the one `rt_start` made, on its own stack above the caller. Any other `tp` is not
/// looked into: a creator's value that is no address is left alone, and a C library's block is in the heap, below every stack (the
/// library retires it itself).
pub(crate) fn retire_entry_thread() {
    let probe = 0u8;
    let sp = core::ptr::addr_of!(probe) as usize;
    let tp = crate::thread_pointer();
    // (KLIM4: a thread has no stack maximum of its own but the arena's, so the block `rt_start` made is above the stack pointer and inside the stack arena, as
    // the stack is: a value outside the arena is a creator's or a C library's)
    let arena = abi::user::STACK_ARENA_BASE as usize..abi::user::STACK_ARENA_END as usize;
    if tp > sp && arena.contains(&sp) && arena.contains(&tp) {
        retire_thread();
    }
}

// SAFETY: blocks come from `heapcore`, which hands out each byte of the mapped range at most once until it is freed, aligned as
// asked; memory is mapped before it is handed out. The host model checks both.
unsafe impl GlobalAlloc for UserHeap {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        heapcore::alloc(self, cache(), layout.size(), layout.align()) as *mut u8
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        if !ptr.is_null() {
            heapcore::free(self, cache(), ptr as usize, layout.size(), layout.align());
        }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if heapcore::same_block(layout.size(), layout.align(), new_size) {
            return ptr;
        }
        let new = heapcore::alloc(self, cache(), new_size, layout.align()) as *mut u8;
        if !new.is_null() {
            // SAFETY: both blocks are live, distinct and at least this long (the `GlobalAlloc` contract for `ptr`).
            unsafe { core::ptr::copy_nonoverlapping(ptr, new, layout.size().min(new_size)) };
            // SAFETY: `ptr` came from this allocator with `layout`.
            unsafe { self.dealloc(ptr, layout) };
        }
        new
    }
}

#[global_allocator]
pub static HEAP: UserHeap = UserHeap::new();
