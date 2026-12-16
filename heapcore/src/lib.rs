//! The userland allocator's pure part (LSC1, OD280, OD372, OD408): what `rt::heap` does, with the machine behind [`Env`], so that the
//! host can run the whole of it against a reference model (`tests/model.rs`).
//!
//! **The shape.** Three sorts of request, chosen by size and alignment alone ([`kind`]), so that a free needs nothing but the address
//! and the layout:
//! - **small** (up to [`SMALL_MAX`], 32 size classes): served from the calling thread's [`ThreadCache`] with no lock and no atomic;
//!   the cache refills and drains in batches from the central part, where a *span* (a run of pages of one class) holds the blocks;
//! - **medium** (up to [`MEDIUM_MAX`]): a run of pages from a chunk, under the lock;
//! - **large** (over [`MEDIUM_MAX`], or aligned past a page): a mapping of its own that the machine places ([`Env::map_anywhere`], as
//!   the `mmap` threshold of glibc and musl does), with no bookkeeping here: a free is an unmap, or the one kept spare run. Only
//!   memory bounds it (the job's page limit, the machine's commit), and a refusal is a null return.
//!
//! **The chunk range** is [`RANGE`] bytes (16 GiB) at a fixed base ([`Env::base`]), in the window below the mapping arena that nothing
//! the machine places can reach (`abi::user::HEAP_WINDOW_BASE`): the half of the window the base is drawn in (HD2) is the slack. It is
//! cut in [`CHUNK`]-sized slots and only chunks lie in it (`chunk_of` needs a fixed base), so the bookkeeping is a bit per slot, not per
//! page. A slot may hold a mapping some program made at a fixed address: the chunk's map is refused, and the slots as far as that mapping reaches are given up for good at once. When the range has no free slot left, a chunk is placed by the machine in one of [`EXTRA`] more slots (a [`CHUNK`]-aligned address, with its slot in its first page): the range is a preference, and a request is refused only when memory is.
//!
//! **Chunks** ([`CHUNK`] bytes) are what spans and medium runs are cut from. A chunk's first page holds its own bookkeeping (the
//! free-page mask and a record per page), so the static part is only [`Central`]. A chunk with nothing in it goes back, except one.
//! **Which chunk has room** is a bitmap per run length (`fits`, with a summary of its non-zero words, a bit per chunk): a request of
//! `n` pages reads the first chunk whose longest free run is at least the next power of two above `n`, and so one chunk, never a chunk
//! that has pages free but no run of `n`.
//!
//! **The lock** ([`Env::locked`]) guards [`Central`] and the chunks' bookkeeping. It is never held across [`Env::map`],
//! [`Env::map_anywhere`] or [`Env::unmap`]: a slot is *reserved* under the lock, mapped outside it, and published under it; a chunk or
//! run to give back is taken out under the lock and unmapped outside it, and a chunk's slot is released under it afterwards.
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
/// The window below the mapping arena that the range's base is drawn in (32 GiB: `abi::user::HEAP_WINDOW_BASE` to `MAP_ARENA_BASE`).
pub const WINDOW: usize = (abi::user::MAP_ARENA_BASE - abi::user::HEAP_WINDOW_BASE) as usize;
/// The chunk range: half the window, 16 GiB of address space (the other half is the slack its base is drawn in). Only chunks, which
/// hold the blocks of up to [`MEDIUM_MAX`] bytes, lie in it.
pub const RANGE: usize = WINDOW / 2;
/// Chunk-sized slots of the range.
pub const SLOTS: usize = RANGE / CHUNK;
/// Slots past the range for chunks the machine places (see [`Env::map_anywhere`]): used only while the range has no free slot (a
/// program's own mappings cover it), so that a request is refused only when memory is.
pub const EXTRA: usize = 4096;
/// Every slot: the range's, then the extra ones.
const TOTAL: usize = SLOTS + EXTRA;
/// Words of a bitmap with a bit per slot.
const WORDS: usize = TOTAL / 64;
/// Words of a summary of such a bitmap, a bit per word.
const SUMS: usize = WORDS / 64;
const _: () = assert!(TOTAL == WORDS * 64 && WORDS == SUMS * 64 && SLOTS.is_multiple_of(64));
/// The classes of free run a chunk is published under: at least 1, 2, 4, 8, 16 and 32 pages (the longest run asked of a chunk is
/// [`MEDIUM_MAX`] / [`PAGE`] = 32 pages; a span is at most 8).
pub const RUN_CLASSES: usize = 6;
const _: () = assert!(MEDIUM_MAX / PAGE <= 1 << (RUN_CLASSES - 1));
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
    // (the bound of Rust's `Layout`; and an alignment no address of the user half has)
    if size > isize::MAX as usize || align as u64 > abi::user::TOP {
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
    /// Make `len` bytes of zeroed memory at `addr`, inside the chunk range. Refused with [`MapError::Overlap`] (carrying where that mapping ends) when something of the
    /// program's own is mapped there, and with [`MapError::Refused`] when the machine will not (the job's limit, no memory). Never
    /// called under the lock.
    fn map(&self, addr: usize, len: usize) -> Result<(), MapError>;
    /// Make `len` bytes of zeroed memory at an address the machine chooses, outside the chunk range and aligned to `align` (a power of
    /// two, at least a page), charging nothing beyond `len`; `None` if the machine will not. Never called under the lock.
    fn map_anywhere(&self, len: usize, align: usize) -> Option<usize>;
    /// Give the memory at `addr` back. Never called under the lock.
    fn unmap(&self, addr: usize, len: usize) -> bool;
    /// Where the chunk range starts (a page address, not 0, with `base() + RANGE` at most `abi::user::MAP_ARENA_BASE`). Read once;
    /// may be called under the lock, so it must do nothing but compute.
    fn base(&self) -> usize;
}

/// Why a chunk was not mapped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MapError {
    /// The slot overlaps a mapping of the program's own (a fixed address in the window): the address where that mapping ends (at least
    /// the end of the slot; the machine's answer, so the whole run of the program's mappings is given up at once, not a slot at a time).
    Overlap(usize),
    /// The machine refused (a quota, no memory).
    Refused,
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

// A chunk's first page: the free-page mask at word 0, the slot of a chunk outside the range at word 1, then a record per page.
const RECORDS: usize = 64;
const SLOT: usize = 8;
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

/// The length of the longest run of set bits in `mask` (a chunk's free-page mask): by clearing the last bit of every run in turn, at
/// most 63 steps.
pub fn longest_run(mask: u64) -> u32 {
    let (mut m, mut n) = (mask, 0);
    while m != 0 {
        m &= m >> 1;
        n += 1;
    }
    n
}

/// The class of free run that serves `n` pages: the `b` with `2^b >= n` least.
const fn run_class(n: usize) -> usize {
    (usize::BITS - (n - 1).leading_zeros()) as usize
}

/// A bit per slot with a summary (a bit per word, set while the word is not 0), so that the first set bit at or after a slot is found
/// in at most [`SUMS`] + 64 word reads. All zeros at first, so that the static part is `.bss`.
struct Level {
    words: [u64; WORDS],
    sum: [u64; SUMS],
}

impl Level {
    const NEW: Level = Level {
        words: [0; WORDS],
        sum: [0; SUMS],
    };

    fn get(&self, slot: usize) -> bool {
        self.words[slot / 64] & (1 << (slot % 64)) != 0
    }

    fn set(&mut self, slot: usize) {
        let w = slot / 64;
        self.words[w] |= 1 << (slot % 64);
        self.sum[w / 64] |= 1 << (w % 64);
    }

    fn clear(&mut self, slot: usize) {
        let w = slot / 64;
        self.words[w] &= !(1 << (slot % 64));
        if self.words[w] == 0 {
            self.sum[w / 64] &= !(1 << (w % 64));
        }
    }

    /// The first set bit at or after `from`.
    fn next(&self, from: usize) -> Option<usize> {
        if from >= TOTAL {
            return None;
        }
        let w = from / 64;
        let bits = self.words[w] & (!0u64 << (from % 64));
        if bits != 0 {
            return Some(w * 64 + bits.trailing_zeros() as usize);
        }
        let mut s = w / 64;
        // (the words after `w` in its summary word, then each summary word)
        let mut m = self.sum[s] & ((!0u64 << (w % 64)) << 1);
        loop {
            if m != 0 {
                let w = s * 64 + m.trailing_zeros() as usize;
                return Some(w * 64 + self.words[w].trailing_zeros() as usize);
            }
            s += 1;
            if s == SUMS {
                return None;
            }
            m = self.sum[s];
        }
    }

    /// Whether the summary says what the words do.
    fn consistent(&self) -> bool {
        (0..WORDS).all(|w| (self.sum[w / 64] >> (w % 64)) & 1 == u64::from(self.words[w] != 0))
    }
}

/// The slots that hold a chunk or are being mapped (or were given up, see [`MapError::Overlap`]): a bit each, with a summary of the
/// words that are all ones (so that it too is all zeros at first).
struct Taken {
    words: [u64; WORDS],
    full: [u64; SUMS],
}

impl Taken {
    fn set(&mut self, slot: usize) {
        let w = slot / 64;
        self.words[w] |= 1 << (slot % 64);
        if self.words[w] == !0 {
            self.full[w / 64] |= 1 << (w % 64);
        }
    }

    fn clear(&mut self, slot: usize) {
        let w = slot / 64;
        self.words[w] &= !(1 << (slot % 64));
        self.full[w / 64] &= !(1 << (w % 64));
    }

    /// The lowest slot that is not taken: at most [`SUMS`] + 1 word reads.
    fn first_free(&self) -> Option<usize> {
        let s = self.full.iter().position(|&f| f != !0)?;
        let w = s * 64 + (!self.full[s]).trailing_zeros() as usize;
        Some(w * 64 + (!self.words[w]).trailing_zeros() as usize)
    }

    /// The lowest slot of the extra ones that is not taken: at most `EXTRA / 64` word reads.
    fn first_free_extra(&self) -> Option<usize> {
        let w = (SLOTS / 64..WORDS).find(|&w| self.words[w] != !0)?;
        Some(w * 64 + (!self.words[w]).trailing_zeros() as usize)
    }

    /// Take the slots `from..to` (`to` at most [`SLOTS`]): a word at a time, so at most `SLOTS / 64` steps whatever the length.
    fn set_range(&mut self, from: usize, to: usize) {
        let mut slot = from;
        while slot < to {
            let w = slot / 64;
            let upto = to.min((w + 1) * 64);
            let bits = (!0u64 >> (64 - (upto - w * 64))) & (!0u64 << (slot % 64));
            self.words[w] |= bits;
            if self.words[w] == !0 {
                self.full[w / 64] |= 1 << (w % 64);
            }
            slot = upto;
        }
    }
}

/// The central part: everything the lock guards besides the chunks' own pages. About 95 KiB of `.bss`.
pub struct Central {
    /// Where the range starts (0 until first asked).
    base: usize,
    /// The slots that hold a chunk, are being mapped, or hold what a program mapped itself.
    taken: Taken,
    /// `fits[b]`: the published chunks whose longest free run is at least `2^b` pages.
    fits: [Level; RUN_CLASSES],
    /// The spans of each class that have a block to give (the address of the span's first page; 0: none).
    partial: [usize; CLASSES],
    /// Where the chunk of each extra slot is (set when it is published).
    extra: [usize; EXTRA],
    /// The one empty chunk kept (slot + 1; 0: none).
    spare_chunk: usize,
    /// The one freed large run kept, and its pages (0 pages: none).
    spare_run: usize,
    spare_pages: usize,
    /// The slot that served the last page run.
    hint: usize,
    /// The chunk just published and not yet touched (slot + 1; 0: none), so that a chunk found idle at the end of the section it was
    /// published in is known to be empty without reading its mask.
    fresh: usize,
    /// Bytes mapped now.
    mapped: usize,
}

impl Central {
    pub const fn new() -> Central {
        Central {
            base: 0,
            taken: Taken {
                words: [0; WORDS],
                full: [0; SUMS],
            },
            fits: [Level::NEW; RUN_CLASSES],
            extra: [0; EXTRA],
            partial: [0; CLASSES],
            spare_chunk: 0,
            spare_run: 0,
            spare_pages: 0,
            hint: 0,
            fresh: 0,
            mapped: 0,
        }
    }

    /// Bytes mapped now.
    pub fn mapped(&self) -> usize {
        self.mapped
    }

    /// Whether the chunk of `slot` is published with a free run of at least `2^class` pages (for the model's checks).
    pub fn fits(&self, class: usize, slot: usize) -> bool {
        self.fits[class].get(slot)
    }

    /// How many chunks are filed under `class` (for the model's checks).
    pub fn fits_len(&self, class: usize) -> usize {
        self.fits[class]
            .words
            .iter()
            .map(|w| w.count_ones() as usize)
            .sum()
    }

    /// Whether every summary says what its words do (for the model's checks).
    pub fn summaries_hold(&self) -> bool {
        self.fits.iter().all(Level::consistent)
            && (0..WORDS).all(|w| {
                (self.taken.full[w / 64] >> (w % 64)) & 1 == u64::from(self.taken.words[w] == !0)
            })
    }

    /// Whether the slot holds a chunk, is being mapped, or was given up (for the model's checks).
    pub fn taken(&self, slot: usize) -> bool {
        self.taken.words[slot / 64] & (1 << (slot % 64)) != 0
    }

    fn base<E: Env>(&mut self, env: &E) -> usize {
        if self.base == 0 {
            self.base = env.base();
        }
        self.base
    }

    /// Record the free runs of the published chunk of `slot`, whose free-page mask is `mask`.
    fn set_fits(&mut self, slot: usize, mask: u64) {
        let longest = longest_run(mask);
        for (b, level) in self.fits.iter_mut().enumerate() {
            if longest >= 1 << b {
                level.set(slot);
            } else {
                level.clear(slot);
            }
        }
    }

    /// Whether `addr` is in the chunk range (rather than in a chunk the machine placed, which is [`CHUNK`]-aligned).
    fn in_range(&self, addr: usize) -> bool {
        addr.wrapping_sub(self.base) < RANGE
    }

    /// The chunk an address is in, and its page there.
    fn chunk_of(&self, addr: usize) -> (usize, usize) {
        if self.in_range(addr) {
            let off = addr - self.base;
            (self.base + off / CHUNK * CHUNK, off % CHUNK / PAGE)
        } else {
            let chunk = addr & !(CHUNK - 1);
            (chunk, (addr - chunk) / PAGE)
        }
    }

    /// The address of the chunk of `slot`.
    fn addr_of(&self, slot: usize) -> usize {
        if slot < SLOTS {
            self.base + slot * CHUNK
        } else {
            self.extra[slot - SLOTS]
        }
    }

    /// The slot of the published chunk at `chunk` (an extra one keeps its slot in its first page).
    fn slot_of<E: Env>(&self, env: &E, chunk: usize) -> usize {
        if self.in_range(chunk) {
            (chunk - self.base) / CHUNK
        } else {
            env.read(chunk + SLOT)
        }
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

    /// A run of `n` pages (`n` at most [`MEDIUM_MAX`] / [`PAGE`]) from a published chunk: the first chunk, from the hint on, whose
    /// longest free run is at least `n` (so it has one: it is read once, and no chunk without such a run is read at all).
    fn take_pages<E: Env>(&mut self, env: &E, n: usize) -> Option<usize> {
        let fits = &self.fits[run_class(n)];
        let slot = fits.next(self.hint).or_else(|| fits.next(0))?;
        let chunk = self.addr_of(slot);
        let mask = env.read(chunk) as u64;
        // (bit `i` of `run`: pages `i` to `i + n - 1` are free)
        let mut run = mask;
        for _ in 1..n {
            run &= run >> 1;
        }
        debug_assert!(run != 0, "a chunk filed under a run it does not have");
        if run == 0 {
            return None;
        }
        let page = run.trailing_zeros() as usize;
        let mask = mask & !(((1u64 << n) - 1) << page);
        env.write(chunk, mask as usize);
        self.set_fits(slot, mask);
        if self.spare_chunk == slot + 1 {
            self.spare_chunk = 0;
        }
        if self.fresh == slot + 1 {
            self.fresh = 0;
        }
        self.hint = slot;
        Some(chunk + page * PAGE)
    }

    /// Give `n` pages at `at` back to their chunk. A chunk left empty, when one is already kept, is taken out and returned: the
    /// caller unmaps it and then releases its slot.
    fn free_pages<E: Env>(&mut self, env: &E, at: usize, n: usize) -> Option<Out> {
        let (chunk, page) = self.chunk_of(at);
        let mask = env.read(chunk) | ((((1u64 << n) - 1) << page) as usize);
        env.write(chunk, mask);
        let slot = self.slot_of(env, chunk);
        if mask != EMPTY {
            self.set_fits(slot, mask as u64);
            return None;
        }
        self.emptied(slot)
    }

    /// The chunk of `slot` has nothing in it: it is the one kept, or, when one is kept already, it is taken out and returned.
    fn emptied(&mut self, slot: usize) -> Option<Out> {
        if self.spare_chunk == 0 || self.spare_chunk == slot + 1 {
            self.set_fits(slot, EMPTY as u64);
            self.spare_chunk = slot + 1;
            return None;
        }
        self.set_fits(slot, 0);
        Some((self.addr_of(slot), slot))
    }

    /// The chunk published in this section, if nothing was taken from it: as [`Central::free_pages`] for a chunk left empty, with no
    /// read.
    fn idle_fresh(&mut self, slot: usize) -> Option<Out> {
        if self.fresh != slot + 1 {
            return None;
        }
        self.fresh = 0;
        self.emptied(slot)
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
    fn free_block<E: Env>(&mut self, env: &E, block: usize) -> Option<Out> {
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

    /// A free chunk slot, reserved: the slot, and its address (0 for an extra slot: the machine places that chunk). The slots of the
    /// range come first; `extra_first` asks for an extra one (when there is one) instead.
    fn reserve_chunk<E: Env>(&mut self, env: &E, extra_first: bool) -> Option<(usize, usize)> {
        let base = self.base(env);
        let slot = extra_first
            .then(|| self.taken.first_free_extra())
            .flatten()
            .or_else(|| self.taken.first_free())?;
        self.taken.set(slot);
        Some((slot, if slot < SLOTS { base + slot * CHUNK } else { 0 }))
    }

    /// The slots from `slot` to the address `end` are a program's own mapping: given up for good (never asked again).
    fn give_up(&mut self, slot: usize, end: usize) {
        let to = (end.saturating_sub(self.base).div_ceil(CHUNK)).clamp(slot + 1, SLOTS);
        self.taken.set_range(slot, to);
    }

    /// A reserved chunk that has been mapped (its memory zeroed), at `chunk`: it has 63 free pages now.
    fn publish_chunk<E: Env>(&mut self, env: &E, slot: usize, chunk: usize) {
        env.write(chunk, EMPTY);
        if slot >= SLOTS {
            env.write(chunk + SLOT, slot);
            self.extra[slot - SLOTS] = chunk;
        }
        self.set_fits(slot, EMPTY as u64);
        self.fresh = slot + 1;
        self.mapped += CHUNK;
    }

    /// The slot is free again (its memory is unmapped, or was never made).
    fn release_chunk(&mut self, slot: usize) {
        self.taken.clear(slot);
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

    /// The kept run and the kept chunk, taken out to be unmapped (the run: its address and pages; the chunk: its address).
    fn take_spares(&mut self) -> (Option<(usize, usize)>, Option<Out>) {
        let run = (self.spare_pages != 0).then_some((self.spare_run, self.spare_pages));
        self.spare_pages = 0;
        let chunk = (self.spare_chunk != 0).then(|| {
            let slot = self.spare_chunk - 1;
            self.set_fits(slot, 0);
            (self.addr_of(slot), slot)
        });
        self.spare_chunk = 0;
        (run, chunk)
    }
}

impl Default for Central {
    fn default() -> Self {
        Central::new()
    }
}

/// Unmap a large run that has been taken out. (A refused unmap, which cannot happen for a run of ours, leaves it counted as mapped:
/// memory that is still mapped is never forgotten.)
fn give_back_run<E: Env>(env: &E, at: usize, pages: usize) {
    if env.unmap(at, pages * PAGE) {
        env.locked(|c| c.mapped -= pages * PAGE);
    }
}

/// A chunk taken out to be given back: its address and its slot.
type Out = (usize, usize);

/// Unmap a chunk that has been taken out, then release its slot. (A refused unmap leaves the slot taken: memory that is still mapped
/// is never handed out as new.)
fn give_back_chunk<E: Env>(env: &E, (chunk, slot): Out) {
    if env.unmap(chunk, CHUNK) {
        env.locked(|c| {
            c.release_chunk(slot);
            c.mapped -= CHUNK;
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
            give_back_chunk(env, chunk);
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
    let (run, chunk) = env.locked(|c| c.take_spares());
    if let Some((at, pages)) = run {
        give_back_run(env, at, pages);
    }
    if let Some(chunk) = chunk {
        give_back_chunk(env, chunk);
    }
}

/// How many of a program's own mappings one call skips in the range before it takes a chunk from the extra slots instead (so that a
/// call's work is bounded however many such mappings there are: each is skipped once, over the calls, and none is a refusal).
const MAX_SKIPS: usize = 4;

/// `f` under the lock, with a new chunk mapped (outside it) if `f` finds no room, and one more try after giving back what is
/// kept if the machine will not give a chunk. A slot that overlaps a mapping of the program's own (a fixed address it chose in the
/// range) is given up for good together with the rest of that mapping, as far as the machine says it reaches, and the next free slot
/// is tried; a chunk is placed by the machine (an extra slot) when the range has no free slot, or after [`MAX_SKIPS`] such mappings
/// in one call. So a request is refused only when memory is, wherever the program's mappings are.
fn with_room<E: Env, R>(
    env: &E,
    mut cache: Option<&mut ThreadCache>,
    mut f: impl FnMut(&mut Central) -> Option<R>,
) -> Option<R> {
    if let Some(r) = env.locked(&mut f) {
        return Some(r);
    }
    let (mut reclaimed, mut skips) = (false, 0);
    loop {
        if let Some((slot, addr)) = env.locked(|c| c.reserve_chunk(env, skips >= MAX_SKIPS)) {
            let placed = if addr != 0 {
                env.map(addr, CHUNK).map(|()| addr)
            } else {
                env.map_anywhere(CHUNK, CHUNK).ok_or(MapError::Refused)
            };
            match placed {
                Ok(chunk) => {
                    // Published and used in one section, so another thread cannot take all of it first. If `f` was served elsewhere
                    // (room was freed while the chunk was being mapped), the new chunk is empty: it is the one kept, or it goes back.
                    let (r, idle) = env.locked(|c| {
                        c.publish_chunk(env, slot, chunk);
                        let r = f(c);
                        (r, c.idle_fresh(slot))
                    });
                    if let Some(idle) = idle {
                        give_back_chunk(env, idle);
                    }
                    return r;
                }
                // (the slots stay taken: never asked again)
                Err(MapError::Overlap(end)) => {
                    env.locked(|c| c.give_up(slot, end));
                    skips += 1;
                    continue;
                }
                Err(MapError::Refused) => env.locked(|c| c.release_chunk(slot)),
            }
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
        if let Some(at) = env.map_anywhere(pages * PAGE, align) {
            env.locked(|c| c.mapped += pages * PAGE);
            return at;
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
                give_back_chunk(env, chunk);
            }
        }
        Some(Kind::Large(n)) => {
            if let Some((at, pages)) = env.locked(|m| m.keep_run(addr, n)) {
                give_back_run(env, at, pages);
            }
        }
    }
}
