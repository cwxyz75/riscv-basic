//! The userland allocator's pure part (LSC1, OD280, OD372): what `rt::heap` does, with the machine behind [`Env`], so that the host
//! can run the whole of it against a reference model (`tests/model.rs`).
//!
//! **The shape.** One reserved range of [`RANGE`] bytes, in pages. Three sorts of request, chosen by size and alignment alone
//! ([`kind`]), so that a free needs nothing but the address and the layout:
//! - **small** (up to [`SMALL_MAX`], 32 size classes): served from the calling thread's [`ThreadCache`] with no lock and no atomic;
//!   the cache refills and drains in batches from the central part, where a *span* (a run of pages of one class) holds the blocks;
//! - **medium** (up to [`MEDIUM_MAX`]): a run of pages from a chunk, under the lock;
//! - **large**: a run of the range of its own, mapped and unmapped by itself. One freed run of at most [`SPARE_MAX_PAGES`] is kept,
//!   so a loop of allocate and free of a big buffer does not map and unmap each time.
//!
//! **Chunks** ([`CHUNK`] bytes) are what spans and medium runs are cut from. A chunk's first page holds its own bookkeeping (the
//! free-page mask and a record per page), so the static part is only [`Central`]. A chunk with nothing in it goes back, except one.
//!
//! **The lock** ([`Env::locked`]) guards [`Central`] and the chunks' bookkeeping. It is never held across [`Env::map`] or
//! [`Env::unmap`]: pages of the range are *reserved* under the lock, mapped outside it, and published under it; a run to give back
//! is taken out under the lock, unmapped outside it, and its pages of the range are released under it.
//!
//! **A free by another thread** puts the block in *that* thread's cache (there is no owning cache): the cache is bounded, so it
//! reaches the central part in a batch (OD372).
#![no_std]
#![forbid(unsafe_code)]

/// Bytes of a page.
pub const PAGE: usize = 4096;
/// Pages of a chunk; page 0 is its bookkeeping.
pub const CHUNK_PAGES: usize = 64;
/// Bytes of a chunk.
pub const CHUNK: usize = PAGE * CHUNK_PAGES;
/// The largest heap: 128 MiB of address space.
pub const RANGE: usize = 128 * 1024 * 1024;
/// Pages of the range.
pub const RANGE_PAGES: usize = RANGE / PAGE;
/// Chunk-sized slots of the range.
pub const SLOTS: usize = RANGE / CHUNK;
/// The largest request served from size classes.
pub const SMALL_MAX: usize = 8192;
/// The largest request served as a page run of a chunk.
pub const MEDIUM_MAX: usize = 128 * 1024;
/// The largest freed large run that is kept for the next request of its size (8 MiB).
pub const SPARE_MAX_PAGES: usize = 2048;
/// The number of size classes.
pub const CLASSES: usize = 32;
/// The block size of each class.
pub const SIZES: [usize; CLASSES] = [
    16, 32, 48, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384, 448, 512, 640, 768, 896, 1024,
    1280, 1536, 1792, 2048, 2560, 3072, 3584, 4096, 5120, 6144, 7168, 8192,
];
/// What a thread's cache holds of one class at most, in bytes (and at least 2 and at most 64 blocks).
const CACHE_BYTES: usize = 16 * 1024;

/// The class of each request of up to [`SMALL_MAX`] bytes, by `(size + 15) / 16`.
const BY_SIZE: [u8; SMALL_MAX / 16 + 1] = {
    let mut t = [0u8; SMALL_MAX / 16 + 1];
    let (mut i, mut c) = (0, 0);
    while i < t.len() {
        while SIZES[c] < i * 16 {
            c += 1;
        }
        t[i] = c as u8;
        i += 1;
    }
    t
};

/// The most blocks of class `c` a thread's cache holds.
pub const fn cache_max(c: usize) -> usize {
    let n = CACHE_BYTES / SIZES[c];
    if n < 2 {
        2
    } else if n > 64 {
        64
    } else {
        n
    }
}

/// The blocks one refill or drain of class `c` moves.
pub const fn batch(c: usize) -> usize {
    cache_max(c).div_ceil(2)
}

/// The pages of a span of class `c`: the fewest (up to 8) that waste at most an eighth.
pub const fn span_pages(c: usize) -> usize {
    let s = SIZES[c];
    let mut p = 1;
    while p < 8 {
        if p * PAGE >= s && (p * PAGE % s) * 8 <= p * PAGE {
            return p;
        }
        p += 1;
    }
    8
}

/// The blocks of one span of class `c`.
const fn span_blocks(c: usize) -> usize {
    span_pages(c) * PAGE / SIZES[c]
}

/// How a request is served. Two requests with the same `Kind` can use the same block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// A block of this class.
    Small(usize),
    /// A run of this many pages of a chunk.
    Medium(usize),
    /// A run of this many pages of its own.
    Large(usize),
}

/// The kind of a request of `size` bytes aligned to `align` (a power of two); `None` if no heap could hold it.
pub fn kind(size: usize, align: usize) -> Option<Kind> {
    let size = size.max(1);
    if size > RANGE || align > RANGE {
        return None;
    }
    if align <= PAGE {
        if size <= SMALL_MAX {
            let mut c = BY_SIZE[size.max(align).div_ceil(16)] as usize;
            // (a span starts on a page, so block `i` of a class is aligned as its size is)
            while SIZES[c] & (align - 1) != 0 {
                c += 1;
            }
            return Some(Kind::Small(c));
        }
        if size <= MEDIUM_MAX {
            return Some(Kind::Medium(size.div_ceil(PAGE)));
        }
    }
    Some(Kind::Large(size.div_ceil(PAGE)))
}

/// Whether a block allocated for `old` bytes serves `new` bytes at the same alignment (a `realloc` in place).
pub fn same_block(old: usize, align: usize, new: usize) -> bool {
    kind(old, align).is_some() && kind(old, align) == kind(new, align)
}

/// The machine the allocator runs on. Addresses given to `read` and `write` are 8-aligned words inside memory the allocator has
/// had `map` make (and not yet `unmap`), and never inside a block that is handed out.
pub trait Env {
    /// Run `f` on the central part under the lock.
    fn locked<R>(&self, f: impl FnOnce(&mut Central) -> R) -> R;
    /// The word at `addr`.
    fn read(&self, addr: usize) -> usize;
    /// Store `v` in the word at `addr`.
    fn write(&self, addr: usize, v: usize);
    /// Make `len` bytes of zeroed memory at `addr`; false if the machine will not. Never called under the lock.
    fn map(&self, addr: usize, len: usize) -> bool;
    /// Give the memory at `addr` back. Never called under the lock.
    fn unmap(&self, addr: usize, len: usize) -> bool;
    /// Where the range starts (a page address, not 0). Read once; may be called under the lock, so it must do nothing but compute.
    fn base(&self) -> usize;
}

/// A thread's blocks: a list per class, linked through the blocks' first words. Only its thread touches it.
pub struct ThreadCache {
    head: [usize; CLASSES],
    len: [u8; CLASSES],
    /// Set once the thread is ending: every request goes to the central part.
    closed: bool,
}

impl ThreadCache {
    pub const fn new() -> ThreadCache {
        ThreadCache {
            head: [0; CLASSES],
            len: [0; CLASSES],
            closed: false,
        }
    }

    /// The blocks held now.
    pub fn blocks(&self) -> usize {
        self.len.iter().map(|&n| n as usize).sum()
    }
}

impl Default for ThreadCache {
    fn default() -> Self {
        ThreadCache::new()
    }
}

// A chunk's first page: the free-page mask at word 0, then a record per page.
const RECORDS: usize = 64;
const RECORD_BYTES: usize = 7 * 8;
const _: () = assert!(RECORDS + CHUNK_PAGES * RECORD_BYTES <= PAGE);
/// The first page of the span this page is in (every page of a span).
const START: usize = 0;
// The rest only in the record of a span's first page.
const CLASS: usize = 8;
/// The first free block (0: none).
const FREE: usize = 16;
/// Blocks handed out (to programs and to threads' caches).
const USED: usize = 24;
/// Blocks ever handed out: the ones from here on were never written.
const BUMP: usize = 32;
const NEXT: usize = 40;
const PREV: usize = 48;

/// A chunk with nothing in it: every page but the bookkeeping is free.
const EMPTY: usize = !1;

/// The central part: everything the lock guards besides the chunks' own pages.
pub struct Central {
    /// Where the range starts (0 until first asked).
    base: usize,
    /// The pages of the range that are in use or reserved, a bit each; word `s` is chunk slot `s`.
    used: [u64; SLOTS],
    /// The slots that hold a published chunk.
    chunks: [u64; SLOTS / 64],
    /// The spans of each class that have a block to give (the address of the span's first page; 0: none).
    partial: [usize; CLASSES],
    /// The one empty chunk kept (slot + 1; 0: none).
    spare_chunk: usize,
    /// The one freed large run kept, and its pages (0 pages: none).
    spare_run: usize,
    spare_pages: usize,
    /// The slot that served the last page run.
    hint: usize,
    /// Bytes mapped now.
    mapped: usize,
}

impl Central {
    pub const fn new() -> Central {
        Central {
            base: 0,
            used: [0; SLOTS],
            chunks: [0; SLOTS / 64],
            partial: [0; CLASSES],
            spare_chunk: 0,
            spare_run: 0,
            spare_pages: 0,
            hint: 0,
            mapped: 0,
        }
    }

    /// Bytes mapped now.
    pub fn mapped(&self) -> usize {
        self.mapped
    }

    fn base<E: Env>(&mut self, env: &E) -> usize {
        if self.base == 0 {
            self.base = env.base();
        }
        self.base
    }

    /// The chunk an address is in, and its page there.
    fn chunk_of(&self, addr: usize) -> (usize, usize) {
        let off = addr - self.base;
        (self.base + off / CHUNK * CHUNK, off % CHUNK / PAGE)
    }

    fn record(chunk: usize, page: usize) -> usize {
        chunk + RECORDS + page * RECORD_BYTES
    }

    /// The record of the span that starts at `span`.
    fn span_record(&self, span: usize) -> usize {
        let (chunk, page) = self.chunk_of(span);
        Self::record(chunk, page)
    }

    fn link<E: Env>(&mut self, env: &E, c: usize, span: usize) {
        let head = self.partial[c];
        let r = self.span_record(span);
        env.write(r + NEXT, head);
        env.write(r + PREV, 0);
        if head != 0 {
            env.write(self.span_record(head) + PREV, span);
        }
        self.partial[c] = span;
    }

    fn unlink<E: Env>(&mut self, env: &E, c: usize, span: usize) {
        let r = self.span_record(span);
        let (next, prev) = (env.read(r + NEXT), env.read(r + PREV));
        if prev == 0 {
            self.partial[c] = next;
        } else {
            env.write(self.span_record(prev) + NEXT, next);
        }
        if next != 0 {
            env.write(self.span_record(next) + PREV, prev);
        }
    }

    /// A run of `n` pages (`n` < [`CHUNK_PAGES`]) from a published chunk.
    fn take_pages<E: Env>(&mut self, env: &E, n: usize) -> Option<usize> {
        for k in 0..SLOTS / 64 + 1 {
            // (the hint's word from the hint on first, then every word, the hint's again at the end)
            let w = (self.hint / 64 + k) % (SLOTS / 64);
            let mut bits = self.chunks[w];
            if k == 0 {
                bits &= !0u64 << (self.hint % 64);
            }
            while bits != 0 {
                let slot = w * 64 + bits.trailing_zeros() as usize;
                bits &= bits - 1;
                let chunk = self.base + slot * CHUNK;
                let mask = env.read(chunk) as u64;
                // (bit `i` of `run`: pages `i` to `i + n - 1` are free)
                let mut run = mask;
                for _ in 1..n {
                    run &= run >> 1;
                }
                if run == 0 {
                    continue;
                }
                let page = run.trailing_zeros() as usize;
                env.write(chunk, (mask & !(((1u64 << n) - 1) << page)) as usize);
                if self.spare_chunk == slot + 1 {
                    self.spare_chunk = 0;
                }
                self.hint = slot;
                return Some(chunk + page * PAGE);
            }
        }
        None
    }

    /// Give `n` pages at `at` back to their chunk. A chunk left empty, when one is already kept, is taken out and returned: the
    /// caller unmaps it and then releases its pages of the range.
    fn free_pages<E: Env>(&mut self, env: &E, at: usize, n: usize) -> Option<usize> {
        let (chunk, page) = self.chunk_of(at);
        let mask = env.read(chunk) | ((((1u64 << n) - 1) << page) as usize);
        env.write(chunk, mask);
        if mask != EMPTY {
            return None;
        }
        let slot = (chunk - self.base) / CHUNK;
        if self.spare_chunk == 0 || self.spare_chunk == slot + 1 {
            self.spare_chunk = slot + 1;
            return None;
        }
        self.chunks[slot / 64] &= !(1 << (slot % 64));
        Some(chunk)
    }

    /// Up to `want` blocks of class `c`, pushed on the list at `head`; how many.
    fn take_blocks<E: Env>(&mut self, env: &E, c: usize, want: usize, head: &mut usize) -> usize {
        let mut got = 0;
        while got < want {
            let mut span = self.partial[c];
            if span == 0 {
                let Some(new) = self.take_pages(env, span_pages(c)) else {
                    break;
                };
                span = new;
                let (chunk, first) = self.chunk_of(span);
                for page in first..first + span_pages(c) {
                    env.write(Self::record(chunk, page) + START, first);
                }
                let r = Self::record(chunk, first);
                env.write(r + CLASS, c);
                env.write(r + FREE, 0);
                env.write(r + USED, 0);
                env.write(r + BUMP, 0);
                self.link(env, c, span);
            }
            let r = self.span_record(span);
            let free = env.read(r + FREE);
            let block = if free != 0 {
                env.write(r + FREE, env.read(free));
                free
            } else {
                let next = env.read(r + BUMP);
                env.write(r + BUMP, next + 1);
                span + next * SIZES[c]
            };
            let used = env.read(r + USED) + 1;
            env.write(r + USED, used);
            if used == span_blocks(c) {
                self.unlink(env, c, span);
            }
            env.write(block, *head);
            *head = block;
            got += 1;
        }
        got
    }

    /// Give one block back to its span; a chunk to unmap, if that emptied one (as [`Central::free_pages`]).
    fn free_block<E: Env>(&mut self, env: &E, block: usize) -> Option<usize> {
        let (chunk, page) = self.chunk_of(block);
        let first = env.read(Self::record(chunk, page) + START);
        let span = chunk + first * PAGE;
        let r = Self::record(chunk, first);
        let c = env.read(r + CLASS);
        let used = env.read(r + USED);
        env.write(block, env.read(r + FREE));
        env.write(r + FREE, block);
        env.write(r + USED, used - 1);
        if used == span_blocks(c) {
            self.link(env, c, span);
        }
        if used > 1 {
            return None;
        }
        self.unlink(env, c, span);
        self.free_pages(env, span, span_pages(c))
    }

    /// A free chunk slot, reserved: its address.
    fn reserve_chunk<E: Env>(&mut self, env: &E) -> Option<usize> {
        let base = self.base(env);
        let slot = self.used.iter().position(|&w| w == 0)?;
        self.used[slot] = !0;
        Some(base + slot * CHUNK)
    }

    /// A reserved chunk that has been mapped (its memory zeroed): it has 63 free pages now.
    fn publish_chunk<E: Env>(&mut self, env: &E, chunk: usize) {
        let slot = (chunk - self.base) / CHUNK;
        env.write(chunk, EMPTY);
        self.chunks[slot / 64] |= 1 << (slot % 64);
        self.mapped += CHUNK;
    }

    /// `pages` free pages of the range whose address is aligned to `align`, reserved: the highest such run (chunks are taken from
    /// the bottom, so large runs leave the low slots whole).
    fn reserve_run<E: Env>(&mut self, env: &E, pages: usize, align: usize) -> Option<usize> {
        let base = self.base(env);
        let mut run = 0;
        let mut p = RANGE_PAGES;
        while p > 0 {
            if p.is_multiple_of(64) && self.used[p / 64 - 1] == !0 {
                p -= 64;
                run = 0;
                continue;
            }
            p -= 1;
            if self.used[p / 64] & (1 << (p % 64)) != 0 {
                run = 0;
                continue;
            }
            run += 1;
            let at = base + p * PAGE;
            if run >= pages && at.is_multiple_of(align) {
                for q in p..p + pages {
                    self.used[q / 64] |= 1 << (q % 64);
                }
                return Some(at);
            }
        }
        None
    }

    /// The pages of the range at `at` are free again (their memory is unmapped, or was never made).
    fn release(&mut self, at: usize, pages: usize) {
        let first = (at - self.base) / PAGE;
        for q in first..first + pages {
            self.used[q / 64] &= !(1 << (q % 64));
        }
    }

    fn take_spare_run(&mut self, pages: usize, align: usize) -> Option<usize> {
        if self.spare_pages != pages || !self.spare_run.is_multiple_of(align) {
            return None;
        }
        self.spare_pages = 0;
        Some(self.spare_run)
    }

    /// A freed large run: kept if it is not too big, in place of the one kept before. What is to be unmapped, if anything.
    fn keep_run(&mut self, at: usize, pages: usize) -> Option<(usize, usize)> {
        if pages > SPARE_MAX_PAGES {
            return Some((at, pages));
        }
        let old = (self.spare_run, self.spare_pages);
        (self.spare_run, self.spare_pages) = (at, pages);
        (old.1 != 0).then_some(old)
    }

    /// The kept run and the kept chunk, taken out to be unmapped.
    fn take_spares(&mut self) -> [Option<(usize, usize)>; 2] {
        let run = (self.spare_pages != 0).then_some((self.spare_run, self.spare_pages));
        self.spare_pages = 0;
        let chunk = (self.spare_chunk != 0).then(|| {
            let slot = self.spare_chunk - 1;
            self.chunks[slot / 64] &= !(1 << (slot % 64));
            (self.base + slot * CHUNK, CHUNK_PAGES)
        });
        self.spare_chunk = 0;
        [run, chunk]
    }
}

impl Default for Central {
    fn default() -> Self {
        Central::new()
    }
}

/// Unmap a run that has been taken out, then release its pages of the range. (A refused unmap, which cannot happen for a run of
/// ours, leaves the pages reserved: memory that is still mapped is never handed out as new.)
fn give_back<E: Env>(env: &E, at: usize, pages: usize) {
    if env.unmap(at, pages * PAGE) {
        env.locked(|c| {
            c.release(at, pages);
            c.mapped -= pages * PAGE;
        });
    }
}

/// Give the `head` list of blocks back to the central part.
fn give_blocks<E: Env>(env: &E, mut head: usize) {
    while head != 0 {
        let emptied = env.locked(|c| {
            while head != 0 {
                let block = head;
                head = env.read(block);
                if let Some(chunk) = c.free_block(env, block) {
                    return Some(chunk);
                }
            }
            None
        });
        if let Some(chunk) = emptied {
            give_back(env, chunk, CHUNK_PAGES);
        }
    }
}

/// Give back everything the cache holds.
fn empty<E: Env>(env: &E, cache: &mut ThreadCache) {
    for c in 0..CLASSES {
        let head = core::mem::take(&mut cache.head[c]);
        cache.len[c] = 0;
        give_blocks(env, head);
    }
}

/// The thread is ending: its blocks go back to the central part, and it caches nothing more.
pub fn retire<E: Env>(env: &E, cache: &mut ThreadCache) {
    empty(env, cache);
    cache.closed = true;
}

/// A shortage: give back what is only kept (this thread's blocks, the spare run, the spare chunk).
fn reclaim<E: Env>(env: &E, cache: Option<&mut ThreadCache>) {
    if let Some(cache) = cache {
        empty(env, cache);
    }
    let spares = env.locked(|c| c.take_spares());
    for (at, pages) in spares.into_iter().flatten() {
        give_back(env, at, pages);
    }
}

/// `f` under the lock, with a new chunk mapped (outside it) if `f` finds no room, and one more try after giving back what is
/// kept if the machine or the range will not give a chunk.
fn with_room<E: Env, R>(
    env: &E,
    mut cache: Option<&mut ThreadCache>,
    mut f: impl FnMut(&mut Central) -> Option<R>,
) -> Option<R> {
    if let Some(r) = env.locked(&mut f) {
        return Some(r);
    }
    let mut reclaimed = false;
    loop {
        if let Some(chunk) = env.locked(|c| c.reserve_chunk(env)) {
            if env.map(chunk, CHUNK) {
                // Published and used in one section, so another thread cannot take all of it first. If `f` was served elsewhere (room
                // was freed while the chunk was being mapped), the new chunk is empty: it is the one kept, or it goes back.
                let (r, idle) = env.locked(|c| {
                    c.publish_chunk(env, chunk);
                    let r = f(c);
                    (r, c.free_pages(env, chunk, 0))
                });
                if let Some(idle) = idle {
                    give_back(env, idle, CHUNK_PAGES);
                }
                return r;
            }
            env.locked(|c| c.release(chunk, CHUNK_PAGES));
        }
        if reclaimed {
            return None;
        }
        reclaimed = true;
        reclaim(env, cache.as_deref_mut());
        if let Some(r) = env.locked(&mut f) {
            return Some(r);
        }
    }
}

fn large<E: Env>(
    env: &E,
    mut cache: Option<&mut ThreadCache>,
    pages: usize,
    align: usize,
) -> usize {
    let align = align.max(PAGE);
    if let Some(at) = env.locked(|c| c.take_spare_run(pages, align)) {
        return at;
    }
    for last in [false, true] {
        if let Some(at) = env.locked(|c| c.reserve_run(env, pages, align)) {
            if env.map(at, pages * PAGE) {
                env.locked(|c| c.mapped += pages * PAGE);
                return at;
            }
            env.locked(|c| c.release(at, pages));
        }
        if !last {
            reclaim(env, cache.as_deref_mut());
        }
    }
    0
}

/// A block of at least `size` bytes aligned to `align` (a power of two), or 0. `cache` is the calling thread's, if it has one.
pub fn alloc<E: Env>(env: &E, cache: Option<&mut ThreadCache>, size: usize, align: usize) -> usize {
    match kind(size, align) {
        None => 0,
        Some(Kind::Small(c)) => {
            let Some(cache) = cache.filter(|t| !t.closed) else {
                let mut head = 0;
                with_room(env, None, |m| {
                    (m.take_blocks(env, c, 1, &mut head) == 1).then_some(())
                });
                return head;
            };
            if cache.head[c] == 0 {
                let mut head = 0;
                let got = with_room(env, Some(&mut *cache), |m| {
                    let got = m.take_blocks(env, c, batch(c), &mut head);
                    (got != 0).then_some(got)
                });
                let Some(got) = got else {
                    return 0;
                };
                cache.head[c] = head;
                cache.len[c] = got as u8;
            }
            let block = cache.head[c];
            cache.head[c] = env.read(block);
            cache.len[c] -= 1;
            block
        }
        Some(Kind::Medium(n)) => with_room(env, cache, |m| m.take_pages(env, n)).unwrap_or(0),
        Some(Kind::Large(n)) => large(env, cache, n, align),
    }
}

/// Give back the block at `addr`, which `alloc` returned for this `size` and `align` (or for a request of the same [`kind`]), on
/// this thread or any other.
pub fn free<E: Env>(
    env: &E,
    cache: Option<&mut ThreadCache>,
    addr: usize,
    size: usize,
    align: usize,
) {
    match kind(size, align) {
        None => {}
        Some(Kind::Small(c)) => {
            let Some(cache) = cache.filter(|t| !t.closed) else {
                env.write(addr, 0);
                give_blocks(env, addr);
                return;
            };
            env.write(addr, cache.head[c]);
            cache.head[c] = addr;
            cache.len[c] += 1;
            if cache.len[c] as usize > cache_max(c) {
                // the newest `batch` go back
                let mut last = addr;
                for _ in 1..batch(c) {
                    last = env.read(last);
                }
                cache.head[c] = env.read(last);
                cache.len[c] -= batch(c) as u8;
                env.write(last, 0);
                give_blocks(env, addr);
            }
        }
        Some(Kind::Medium(n)) => {
            if let Some(chunk) = env.locked(|m| m.free_pages(env, addr, n)) {
                give_back(env, chunk, CHUNK_PAGES);
            }
        }
        Some(Kind::Large(n)) => {
            if let Some((at, pages)) = env.locked(|m| m.keep_run(addr, n)) {
                give_back(env, at, pages);
            }
        }
    }
}
