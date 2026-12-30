//! The user heap (S4-SPEC section 9; LSC1, OD280, OD372, OD408): the `#[global_allocator]` of every program with the `heap` feature,
//! Rust and C alike (libc's `malloc` calls it). The logic is `heapcore` (pure, host-tested): size classes served from the calling
//! thread's cache with no lock and no atomic, a central part under a futex mutex that is never held across a system call, blocks of up
//! to 128 KiB cut from chunks in a fixed range of [`heapcore::RANGE`] bytes (16 GiB, in the window `abi::user::HEAP_WINDOW_BASE` to
//! `MAP_ARENA_BASE`), and larger blocks as mappings of their own that the kernel places (ANYWHERE), as the `mmap` threshold of glibc and
//! musl does: the heap has no ceiling of its own, memory is the limit. This file is the machine under it: the lock, the words of
//! memory, `vmo_create` with `process_map`, and where a thread's cache is.
//!
//! **A thread's cache** is in its control block ([`Tcb`], T244), below where `tp` points (DL5). A thread with no block (one started with `thread_spawn` and no `tp`, or a `tp` of its
//! creator's own) allocates from the central part, under the lock.
//!
//! **Memory is charged when it is mapped** (`vmo_create` charges the whole size, OD192), so exhaustion (the job's page limit, the
//! machine's commit limit) is a null return from the allocator and never a fault on first touch. A chunk or a large run with nothing
//! live in it goes back (`process_unmap`), except one of each, kept for the next request.

use crate::sys;
use crate::tls::Tcb;
use core::alloc::{GlobalAlloc, Layout};
use core::sync::atomic::{AtomicU64, Ordering};
use heapcore::{Central, Env, MapError};
pub use heapcore::{ThreadCache, CHUNK_PAGES};

const PROT_RW: u64 = 1 | 2;
const PAGE: usize = 4096;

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

/// Where the run of the program's own mappings that overlaps `addr..addr + len` ends (`process_map_info`: the mapping at or after
/// `addr`, and while the next one starts where this one ends, that one too, at most 8 in all); the end of the slot if the query finds
/// none there (it went away meanwhile), so that the caller always steps past at least the slot.
fn foreign_end(me: u64, addr: usize, len: usize) -> usize {
    let mut at = addr;
    let mut end = addr + len;
    for step in 0..8 {
        let mut rec = [0u64; 8];
        // (the layout words only: the cheap form)
        let r = sys::process_map_info_raw(me, at as u64, rec.as_mut_ptr() as usize, 16);
        let (base, length) = (rec[0] as usize, rec[1] as usize);
        if r.status != 0 || length == 0 || base > end || (step > 0 && base != at) {
            break;
        }
        end = end.max(base.saturating_add(length));
        at = end;
    }
    end
}

/// The start of the chunk range (HD2). A fixed-address program (its stack is the kernel's default one, just below `STACK_TOP`) takes
/// `HEAP_WINDOW_BASE`. A position-independent one has a stack and an image the kernel placed at random, so the range starts at a
/// page of the window chosen by a hash of those two addresses: the range is half the window, so it fits wherever the base falls, and
/// the window lies below the mapping arena, so nothing the kernel places ANYWHERE can fall into it.
fn pick_base() -> u64 {
    let probe = 0u8;
    let sp = core::ptr::addr_of!(probe) as u64;
    let top = abi::user::STACK_TOP;
    if sp <= top && sp >= top - (abi::user::STACK_RESERVE_PAGES + 1) * 4096 {
        return abi::user::HEAP_WINDOW_BASE;
    }
    let image = core::ptr::addr_of!(HEAP) as u64;
    let mut x = (sp >> 12) ^ (image >> 12).rotate_left(23);
    x = (x ^ (x >> 29)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 32)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^= x >> 31;
    let slots =
        (abi::user::MAP_ARENA_BASE - abi::user::HEAP_WINDOW_BASE - heapcore::RANGE as u64) / 4096;
    abi::user::HEAP_WINDOW_BASE + (x % slots) * 4096
}

/// Map `vmo` (`len` bytes) at an address the kernel chooses that is a multiple of `align` (a power of two over a page), charging
/// nothing more than the VMO: a RESERVE VMO of `len + align - PAGE` bytes is mapped ANYWHERE to find a place with room (it commits
/// no page, OD192 (3)), the real one is mapped over the aligned part of it (REPLACE, T306), and the rest of the placeholder is
/// unmapped. A refusal at any step unmaps what was made.
fn map_aligned(me: u64, vmo: u64, len: usize, align: usize) -> Option<usize> {
    let span = len.checked_add(align - PAGE)?;
    let ph = sys::vmo_create_bytes(span as u64, 0, abi::vmo_flags::RESERVE);
    if ph.status != 0 {
        return None;
    }
    let holder = ph.a1 as u64;
    let m = sys::process_map_anywhere(me, holder, 0, span as u64, PROT_RW);
    sys::handle_close(holder);
    if m.status != 0 {
        return None;
    }
    let start = m.a1;
    let at = start.next_multiple_of(align);
    let r = sys::process_map(
        me,
        vmo,
        at as u64,
        0,
        len as u64,
        PROT_RW | abi::map_flags::REPLACE,
    );
    if r.status != 0 {
        sys::process_unmap_range(me, start as u64, span as u64);
        return None;
    }
    // (the head and the tail of the placeholder: untouched, uncharged address space)
    if at > start {
        sys::process_unmap_range(me, start as u64, (at - start) as u64);
    }
    let (end, placeholder_end) = (at + len, start + span);
    if placeholder_end > end {
        sys::process_unmap_range(me, end as u64, (placeholder_end - end) as u64);
    }
    Some(at)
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

    fn map(&self, addr: usize, len: usize) -> Result<(), MapError> {
        let me = self.me();
        if me == 0 {
            return Err(MapError::Refused);
        }
        let v = sys::vmo_create((len / PAGE) as u64);
        if v.status != 0 {
            return Err(MapError::Refused);
        }
        let vmo = v.a1 as u64;
        // (charged whole by `vmo_create` (OD192): exhaustion is a refusal there, so a failed allocation here, and a touch of the
        // pages never fails for want of a frame)
        let m = sys::process_map(me, vmo, addr as u64, 0, len as u64, PROT_RW);
        // The mapping holds the memory; our handle is not needed any more.
        sys::handle_close(vmo);
        match m.status {
            0 => Ok(()),
            // (a mapping of the program's own is in the way: a fixed address it chose in the window)
            s if s == abi::status::Status::InvalidArgs as i32 => {
                Err(MapError::Overlap(foreign_end(me, addr, len)))
            }
            _ => Err(MapError::Refused),
        }
    }

    fn map_anywhere(&self, len: usize, align: usize) -> Option<usize> {
        let me = self.me();
        if me == 0 {
            return None;
        }
        // (charged whole, and charged exactly `len` whatever the alignment: the placeholder below is a RESERVE VMO)
        let v = sys::vmo_create((len / PAGE) as u64);
        if v.status != 0 {
            return None;
        }
        let vmo = v.a1 as u64;
        let at = if align <= PAGE {
            let m = sys::process_map_anywhere(me, vmo, 0, len as u64, PROT_RW);
            (m.status == 0).then_some(m.a1)
        } else {
            map_aligned(me, vmo, len, align)
        };
        // The mapping holds the memory; our handle is not needed any more.
        sys::handle_close(vmo);
        at
    }

    fn unmap(&self, addr: usize, len: usize) -> bool {
        sys::process_unmap_range(self.me(), addr as u64, len as u64).status == 0
    }

    fn base(&self) -> usize {
        pick_base() as usize
    }
}

/// The calling thread's block, if it has one.
fn block<'a>() -> Option<&'a Tcb> {
    // SAFETY: the calling thread's own block. The cache in it is touched only by its thread, which is in one allocator call at a time: the allocator does
    // not call itself and no signal handler runs inside it (handlers run where a program waits or calls the library, OD119).
    crate::tls::current().map(|t| unsafe { &*t.as_ptr() })
}

/// The calling thread's cache, if it has a block.
fn cache<'a>() -> Option<&'a mut ThreadCache> {
    // SAFETY: as in `block`: the cache of a block is touched only by its thread, which is in one allocator call at a time.
    block().map(|b| unsafe { &mut *b.cache.get() })
}

/// The calling thread's file message buffers (`fs`), out of its block; `None` if it keeps none yet, or has no block, or they are
/// in use by a call further up its stack.
pub(crate) fn take_buffers() -> Option<falloc::FBox<crate::fs::Buffers>> {
    // SAFETY: only the block's own thread reaches its `buffers`, and holds no reference to them across this.
    block().and_then(|b| unsafe { (*b.buffers.get()).take() })
}

/// Keep `buffers` for the calling thread's next call (dropped if it has no block to keep them in).
pub(crate) fn put_buffers(buffers: falloc::FBox<crate::fs::Buffers>) {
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

/// FA13's negative control: while set, the heap refuses every allocation.
#[cfg(feature = "fault-alloc-refuse-every")]
static FAULT_REFUSE: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// Refuse every allocation from now (`true`), or serve them again (`false`).
#[cfg(feature = "fault-alloc-refuse-every")]
pub fn fault_refuse(on: bool) {
    FAULT_REFUSE.store(on, core::sync::atomic::Ordering::Relaxed);
}

fn refusing() -> bool {
    #[cfg(feature = "fault-alloc-refuse-every")]
    return FAULT_REFUSE.load(core::sync::atomic::Ordering::Relaxed);
    #[cfg(not(feature = "fault-alloc-refuse-every"))]
    false
}

// SAFETY: blocks come from `heapcore`, which hands out each byte of the mapped range at most once until it is freed, aligned as
// asked; memory is mapped before it is handed out. The host model checks both.
unsafe impl GlobalAlloc for UserHeap {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let _inside = inside();
        if refusing() {
            return core::ptr::null_mut();
        }
        heapcore::alloc(self, cache(), layout.size(), layout.align()) as *mut u8
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        let _inside = inside();
        if !ptr.is_null() {
            heapcore::free(self, cache(), ptr as usize, layout.size(), layout.align());
        }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let _inside = inside();
        if heapcore::same_block(layout.size(), layout.align(), new_size) {
            return ptr;
        }
        if refusing() {
            return core::ptr::null_mut();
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

/// What runs as a thread that was poked while it was in the heap comes out of it ([`set_poked`]).
static POKED: core::sync::atomic::AtomicPtr<()> =
    core::sync::atomic::AtomicPtr::new(core::ptr::null_mut());

/// Install what a thread calls as it leaves the heap with its poke word set (the C library, at start-up: a signal that was sent while the thread
/// was inside is delivered now).
pub fn set_poked(f: fn()) {
    POKED.store(f as *mut (), Ordering::Release);
}

/// The calling thread is in the heap: its count of things it holds is raised (`SignalState::held`), so that no signal handler, which might
/// allocate, is set up over a cache half changed. Plain loads and stores: the word is the thread's own, and whoever stops the thread reads it
/// with the thread stopped.
struct Inside(Option<core::ptr::NonNull<crate::tls::Tcb>>);

fn inside() -> Inside {
    let t = crate::tls::current();
    if let Some(t) = t {
        // SAFETY: the calling thread's block.
        let held = unsafe { &(*t.as_ptr()).signal.held };
        held.store(held.load(Ordering::Relaxed) + 1, Ordering::Relaxed);
        core::sync::atomic::compiler_fence(Ordering::SeqCst);
    }
    Inside(t)
}

impl Drop for Inside {
    fn drop(&mut self) {
        let Some(t) = self.0 else {
            return;
        };
        core::sync::atomic::compiler_fence(Ordering::SeqCst);
        // SAFETY: as in `inside`.
        let signal = unsafe { &(*t.as_ptr()).signal };
        let held = signal.held.load(Ordering::Relaxed) - 1;
        signal.held.store(held, Ordering::Relaxed);
        core::sync::atomic::compiler_fence(Ordering::SeqCst);
        if held == 0 && signal.poke.load(Ordering::Relaxed) != 0 {
            let f = POKED.load(Ordering::Acquire);
            if !f.is_null() {
                // SAFETY: the only value stored is a `fn()` (`set_poked`).
                unsafe { core::mem::transmute::<*mut (), fn()>(f)() };
            }
        }
    }
}

#[global_allocator]
pub static HEAP: UserHeap = UserHeap::new();
