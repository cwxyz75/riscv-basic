//! The I/O address allocator of a domain (IOMMU-SPEC 4.6): runs of pages in a fixed window, lowest fit, never page 0, and a
//! **pending** state for a range that was unmapped but whose fence has not completed, which is never handed out again. A range
//! whose fence was abandoned stays pending for the life of the domain (6.4).
//!
//! **Storage follows use (IOL6, OD410).** The window (up to 2^28 pages, 1 TiB: every address Sv39x4 can name above `IO_BASE`) is cut
//! into *chunks* of [`CHUNK_PAGES`] pages (128 MiB). A chunk is two bitmaps (live and pending, 4 KiB each) and four summaries, and is
//! made only when a run has to go above the highest chunk made so far (chunks are dense from the window's start). The chunks are
//! reached through *groups* of 64 (a small table each), and the groups through one table sized by the window: so an allocator that
//! has mapped 128 MiB holds a table, one group and one chunk, and the cost of a chunk is paid by the call that needs it.
//!
//! **Nothing after a chunk exists allocates** (the T177 rule: `release` and `complete` cannot fail for want of memory). The
//! calls that may need chunks are told so (`AllocError::NeedChunks`, nothing changed): the caller makes a [`Spare`] outside its lock,
//! sized by [`Iova::spare_need`], and calls [`Iova::alloc_with`], which takes what the run needs from the spare and allocates nothing.
//! The allocator does not bound the number of mappings: a mapping's own record lives in `kcore` (IOMMU3).
//!
//! **No scan from page 0.** Each chunk keeps `free` (pages neither live nor pending), `lead` and `tail` (the free runs at its start
//! and end, exact) and `longest` (its longest free run: exact, made so by the one alloc that cuts a run out of the chunk, which looks at the words on either side of the cut). The
//! allocator keeps `room`, a bit per chunk that has a free page, and `lowest`, below which no chunk has one. A lowest-fit search
//! walks the set bits of `room` from `lowest`, skips a chunk whose summaries say no run of `n` can start in it, and looks at the
//! bitmap words of only the chunk the run is in (and of the chunks it crosses, which are told apart by their summaries alone).
//! `release` touches only the words of its range; `complete` those of its range and of the free runs next to it (none, when a neighbour is
//! live or is the chunk's first or last run, which `lead` and `tail` give at once). One call looks at the words of at most one chunk besides
//! the range's own (at most 2 x 512 for the neighbours of a `complete` and for an alloc's recompute when its run crosses chunks). Everything works a word at a time.
//! `steps` counts the words and summaries looked at, for the tests.
//!
//! Lowest fit and determinism (IOMMU-SPEC 4.6) are those of a page-by-page scan: the tests compare every answer with one.

// The allow below holds for the whole module: a word index is below `CHUNK_WORDS` (a bit offset is below `CHUNK_PAGES`) or the chunk's range is
// checked against its capacity first; a chunk number is below `total` (checked against the window) and its group below `top.len()`;
// every sum is at most the window (2^28) plus one chunk, far from overflow in `u64` and, for chunk-local offsets, in `u32`.
#![allow(clippy::indexing_slicing, clippy::arithmetic_side_effects)] // INVARIANT: the paragraph above

use alloc::boxed::Box;
use alloc::vec::Vec;

/// Pages of a chunk: 2^15 (128 MiB).
pub const CHUNK_PAGES: u64 = 1 << 15;
/// Pages of the largest window: 2^28 (1 TiB).
pub const MAX_WINDOW_PAGES: u64 = 1 << 28;
/// Words of one bitmap of a chunk.
const CHUNK_WORDS: usize = (CHUNK_PAGES / 64) as usize;
/// Chunks of a group.
pub const GROUP_CHUNKS: usize = 64;
/// Chunks of the largest window, and the words of the `room` bitmap over them.
const MAX_CHUNKS: usize = (MAX_WINDOW_PAGES / CHUNK_PAGES) as usize;
const ROOM_WORDS: usize = MAX_CHUNKS / 64;
/// The bytes of a chunk's bitmaps (live then pending), and of a group's table: what `kcore` charges for each.
pub const CHUNK_BYTES: usize = 2 * CHUNK_WORDS * 8;
pub const GROUP_BYTES: usize = core::mem::size_of::<Group>();

type Bits = [u64; 2 * CHUNK_WORDS];

/// One chunk: its bitmaps (none until it is made) and its summaries.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Chunk {
    bits: Option<Box<Bits>>,
    /// Pages neither live nor pending.
    free: u32,
    /// The longest run of free pages (exact).
    longest: u32,
    /// The free run at the chunk's start, and at its end (exact).
    lead: u32,
    tail: u32,
}

impl Chunk {
    const NONE: Chunk = Chunk {
        bits: None,
        free: 0,
        longest: 0,
        lead: 0,
        tail: 0,
    };
}

/// What a chunk not made looks like.
static NO_CHUNK: Chunk = Chunk::NONE;

type Group = [Chunk; GROUP_CHUNKS];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IovaError {
    /// The window is empty, starts at page 0, ends past the last page number, or is larger than 2^28 pages.
    BadWindow,
    /// The range is not inside the window.
    OutOfRange,
    /// The range is not entirely live (for `release`) or not entirely pending (for `complete`).
    WrongState,
    /// The tables could not be allocated.
    NoMemory,
}

/// Why `alloc` and `alloc_with` found no run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AllocError {
    /// No run of that length is free in the window (or it is longer than the window). Nothing changed.
    NoSpace,
    /// The lowest run needs chunks that are not made, and the spare has too few. Nothing changed: make a [`Spare`] of at least
    /// [`Iova::spare_need`] and call `alloc_with`.
    NeedChunks,
    /// `alloc_growing` could not allocate the chunks. Nothing changed.
    NoMemory,
}

/// The state of one page of the window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PageState {
    Free,
    Live,
    Pending,
}

/// Chunks and groups made ahead of a call (outside the caller's lock) for `alloc_with` to take from: it allocates nothing itself.
#[derive(Debug, Default)]
pub struct Spare {
    bits: Vec<Box<Bits>>,
    // (boxed: a group is moved into its slot of the table as a pointer, not copied)
    #[allow(clippy::vec_box)]
    groups: Vec<Box<Group>>,
    used_chunks: u32,
    used_groups: u32,
}

impl Spare {
    /// A spare with nothing in it (allocates nothing).
    pub const fn empty() -> Spare {
        Spare {
            bits: Vec::new(),
            groups: Vec::new(),
            used_chunks: 0,
            used_groups: 0,
        }
    }

    /// Make `chunks` chunks and `groups` groups (those `Iova::spare_need` says), allocating them now. On `NoMemory` what was made
    /// stays in the spare (it is freed with it). Only the shortfall is allocated.
    pub fn fill(&mut self, chunks: usize, groups: usize) -> Result<(), IovaError> {
        self.bits
            .try_reserve_exact(chunks.saturating_sub(self.bits.len()))
            .map_err(|_| IovaError::NoMemory)?;
        self.groups
            .try_reserve_exact(groups.saturating_sub(self.groups.len()))
            .map_err(|_| IovaError::NoMemory)?;
        while self.bits.len() < chunks {
            self.bits.push(new_bits()?);
        }
        while self.groups.len() < groups {
            self.groups.push(new_group()?);
        }
        Ok(())
    }

    /// The chunks and the groups `alloc_with` took from this spare (the rest are freed when it is dropped).
    pub const fn used(&self) -> (u32, u32) {
        (self.used_chunks, self.used_groups)
    }
    /// The chunks and groups still in the spare.
    pub fn left(&self) -> (usize, usize) {
        (self.bits.len(), self.groups.len())
    }
}

fn new_bits() -> Result<Box<Bits>, IovaError> {
    let mut v: Vec<u64> = Vec::new();
    v.try_reserve_exact(2 * CHUNK_WORDS)
        .map_err(|_| IovaError::NoMemory)?;
    v.resize(2 * CHUNK_WORDS, 0);
    v.into_boxed_slice()
        .try_into()
        .map_err(|_| IovaError::NoMemory)
}

fn new_group() -> Result<Box<Group>, IovaError> {
    let mut v: Vec<Chunk> = Vec::new();
    v.try_reserve_exact(GROUP_CHUNKS)
        .map_err(|_| IovaError::NoMemory)?;
    v.resize_with(GROUP_CHUNKS, || Chunk::NONE);
    v.into_boxed_slice()
        .try_into()
        .map_err(|_| IovaError::NoMemory)
}

/// The allocator of one domain's I/O addresses, in page numbers. The state is one block on the heap: an allocator is moved by value into its domain, and
/// the stack of a kernel thread is small.
#[derive(Debug, Clone)]
pub struct Iova {
    first: u64,
    pages: u64,
    /// (an array of one: the only way to make a `Box` of it without an allocation that cannot fail politely)
    t: Box<[State; 1]>,
}

#[derive(Debug, Clone)]
struct State {
    /// Chunks of the window (the last may be partial), and the chunks made (dense from 0).
    total: u32,
    made: u32,
    /// The groups, one per `GROUP_CHUNKS` chunks of the window; a group is made with its first chunk.
    top: Box<[Option<Box<Group>>]>,
    groups_made: u32,
    /// A bit per chunk made that has a free page.
    room: [u64; ROOM_WORDS],
    /// No chunk below this has a free page.
    lowest: u32,
    /// Free pages of the whole window (made or not).
    free: u64,
    /// Words and summaries looked at by the calls so far (for the tests).
    steps: u64,
    /// The chunks below this have had their bitmaps freed by `free_chunks`.
    freed_to: u32,
}

/// Everything but the step count, which is a measurement and not a state.
impl PartialEq for Iova {
    fn eq(&self, o: &Iova) -> bool {
        self.first == o.first
            && self.pages == o.pages
            && self.t[0].made == o.t[0].made
            && self.t[0].top == o.t[0].top
            && self.t[0].room == o.t[0].room
            && self.t[0].lowest == o.t[0].lowest
            && self.t[0].free == o.t[0].free
    }
}
impl Eq for Iova {}

impl Iova {
    /// An allocator for the pages `first_page .. first_page + pages` (at most 2^28); `first_page` is never 0. It holds a table of
    /// one pointer per 64 chunks of the window and the `room` bitmap (1 KiB) and nothing else: no chunk is made until a run is put in it.
    pub fn new(first_page: u64, pages: u64) -> Result<Iova, IovaError> {
        if first_page == 0
            || pages == 0
            || pages > MAX_WINDOW_PAGES
            || first_page
                .checked_add(pages)
                .is_none_or(|end| end > 1 << 52)
        {
            return Err(IovaError::BadWindow);
        }
        let total = pages.div_ceil(CHUNK_PAGES) as u32;
        let tops = (total as usize).div_ceil(GROUP_CHUNKS);
        let mut top: Vec<Option<Box<Group>>> = Vec::new();
        top.try_reserve_exact(tops)
            .map_err(|_| IovaError::NoMemory)?;
        top.resize_with(tops, || None);
        let state = State {
            total,
            made: 0,
            top: top.into_boxed_slice(),
            groups_made: 0,
            room: [0; ROOM_WORDS],
            lowest: 0,
            free: pages,
            steps: 0,
            freed_to: 0,
        };
        let mut t: Vec<State> = Vec::new();
        t.try_reserve_exact(1).map_err(|_| IovaError::NoMemory)?;
        t.push(state);
        let t: Box<[State; 1]> = t
            .into_boxed_slice()
            .try_into()
            .map_err(|_| IovaError::NoMemory)?;
        Ok(Iova {
            first: first_page,
            pages,
            t,
        })
    }

    pub const fn first_page(&self) -> u64 {
        self.first
    }
    pub const fn pages(&self) -> u64 {
        self.pages
    }
    /// The words and summaries the calls have looked at so far.
    pub const fn steps(&self) -> u64 {
        self.t[0].steps
    }
    /// The chunks and groups made so far (what the allocator holds, besides its table).
    pub const fn made(&self) -> (u32, u32) {
        (self.t[0].made, self.t[0].groups_made)
    }
    /// Free the bitmaps of up to `max` more chunks (the teardown of a domain, a slice at a time: the caller holds no lock, and a hold of a few dozen frees
    /// is what a slice is). The allocator is not to be used after the first call. `true` when none is left (the groups go with their last chunk, so only the table and the state go with the value).
    pub fn free_chunks(&mut self, max: u32) -> bool {
        let mut left = max;
        while self.t[0].freed_to < self.t[0].made && left > 0 {
            let c = self.t[0].freed_to;
            if let Some(ch) = self.chunk_mut(c) {
                ch.bits = None;
            }
            self.t[0].freed_to = c + 1;
            // (a group goes with its last chunk: its records hold no bitmap any more)
            if (c as usize + 1).is_multiple_of(GROUP_CHUNKS) || c + 1 == self.t[0].made {
                self.t[0].top[c as usize / GROUP_CHUNKS] = None;
            }
            left -= 1;
        }
        self.t[0].freed_to >= self.t[0].made
    }

    /// The bytes of the two tables `new` allocates for a window of `pages` pages: the groups' pointers and the state block with the `room` bitmap (each charged at its own size).
    pub const fn table_bytes(pages: u64) -> (usize, usize) {
        (
            (pages.div_ceil(CHUNK_PAGES) as usize).div_ceil(GROUP_CHUNKS)
                * core::mem::size_of::<Option<Box<Group>>>(),
            core::mem::size_of::<State>(),
        )
    }

    /// The chunks and groups a spare must hold so that `alloc_with(n, ..)` cannot answer `NeedChunks`, whatever other calls did
    /// since `alloc` answered it: a run above the highest chunk made starts in that chunk's tail or beyond it, so it needs at most
    /// `ceil(n / CHUNK_PAGES)` more chunks, in at most `chunks / GROUP_CHUNKS + 2` groups.
    pub fn spare_need(&self, n: u64) -> (usize, usize) {
        Iova::spare_need_in(self.pages, n)
    }

    /// `spare_need` for a window of `window_pages` pages, before there is an allocator (the caller charges first).
    pub const fn spare_need_in(window_pages: u64, n: u64) -> (usize, usize) {
        let total = window_pages.div_ceil(CHUNK_PAGES);
        let chunks = if n.div_ceil(CHUNK_PAGES) < total {
            n.div_ceil(CHUNK_PAGES)
        } else {
            total
        } as usize;
        let tops = (total as usize).div_ceil(GROUP_CHUNKS);
        let more = chunks / GROUP_CHUNKS + 2;
        (chunks, if more < tops { more } else { tops })
    }

    /// The window-relative index of `page`, if the range `page .. page + n` is inside the window and not empty.
    fn rel(&self, page: u64, n: u64) -> Result<u64, IovaError> {
        let i = page.checked_sub(self.first).ok_or(IovaError::OutOfRange)?;
        match i.checked_add(n) {
            Some(end) if n > 0 && end <= self.pages => Ok(i),
            _ => Err(IovaError::OutOfRange),
        }
    }

    /// Pages of chunk `c` that are in the window.
    fn cap(&self, c: u32) -> u32 {
        (self.pages - u64::from(c) * CHUNK_PAGES).min(CHUNK_PAGES) as u32
    }

    fn chunk(&self, c: u32) -> &Chunk {
        match &self.t[0].top[c as usize / GROUP_CHUNKS] {
            Some(g) => &g[c as usize % GROUP_CHUNKS],
            None => &NO_CHUNK,
        }
    }

    fn chunk_mut(&mut self, c: u32) -> Option<&mut Chunk> {
        let g = self.t[0].top[c as usize / GROUP_CHUNKS].as_mut()?;
        Some(&mut g[c as usize % GROUP_CHUNKS])
    }

    /// The state of `page`, or `None` outside the window.
    pub fn state(&self, page: u64) -> Option<PageState> {
        let i = self.rel(page, 1).ok()?;
        let c = (i / CHUNK_PAGES) as u32;
        if c >= self.t[0].made {
            return Some(PageState::Free);
        }
        let bits = self.chunk(c).bits.as_ref()?;
        let b = (i % CHUNK_PAGES) as usize;
        Some(if bit(&bits[..CHUNK_WORDS], b) {
            PageState::Live
        } else if bit(&bits[CHUNK_WORDS..], b) {
            PageState::Pending
        } else {
            PageState::Free
        })
    }

    /// Pages that are neither live nor pending.
    pub const fn free_pages(&self) -> u64 {
        self.t[0].free
    }

    // ---- the `room` bitmap --------------------------------------------------------------------------------------------------

    fn room_bit(&self, c: u32) -> bool {
        (self.t[0].room[c as usize / 64] >> (c % 64)) & 1 != 0
    }
    fn set_room(&mut self, c: u32, on: bool) {
        let w = &mut self.t[0].room[c as usize / 64];
        if on {
            *w |= 1 << (c % 64);
        } else {
            *w &= !(1 << (c % 64));
        }
    }
    /// The first chunk at or after `from` that has a free page.
    fn next_room(&mut self, from: u32) -> Option<u32> {
        if from >= self.t[0].made {
            return None;
        }
        let mut w = from as usize / 64;
        let mut word = self.t[0].room[w] & (!0u64 << (from % 64));
        loop {
            self.t[0].steps += 1;
            if word != 0 {
                return Some(w as u32 * 64 + word.trailing_zeros());
            }
            w += 1;
            if w * 64 >= self.t[0].made as usize {
                return None;
            }
            word = self.t[0].room[w];
        }
    }
    /// Move `lowest` up past the chunks with no free page.
    fn raise_lowest(&mut self) {
        self.t[0].lowest = self.next_room(self.t[0].lowest).unwrap_or(self.t[0].made);
    }

    // ---- allocation ---------------------------------------------------------------------------------------------------------

    /// The lowest run of `n` free pages (neither live nor pending), made live; its first page number. `NeedChunks` (nothing
    /// changed) when the run goes into chunks that are not made: see [`Iova::alloc_with`].
    pub fn alloc(&mut self, n: u64) -> Result<u64, AllocError> {
        self.alloc_with(n, &mut Spare::empty())
    }

    /// `alloc`, making the chunks it needs itself: for a caller with no lock to drop (the host tests, a domain's creation).
    pub fn alloc_growing(&mut self, n: u64) -> Result<u64, AllocError> {
        match self.alloc(n) {
            Err(AllocError::NeedChunks) => {
                let (chunks, groups) = self.spare_need(n);
                let mut spare = Spare::empty();
                spare
                    .fill(chunks, groups)
                    .map_err(|_| AllocError::NoMemory)?;
                self.alloc_with(n, &mut spare)
            }
            r => r,
        }
    }

    /// `alloc`, taking the chunks and groups the run needs from `spare` (allocating nothing). `NeedChunks` only if `spare` has
    /// fewer than `spare_need(n)` made.
    pub fn alloc_with(&mut self, n: u64, spare: &mut Spare) -> Result<u64, AllocError> {
        if n == 0 || n > self.pages {
            return Err(AllocError::NoSpace);
        }
        let (start, before) = self.plan(n)?;
        let end = start + n;
        // the chunks above the highest made that the run reaches, and the groups they start
        let want = end.div_ceil(CHUNK_PAGES) as u32;
        if want > self.t[0].made {
            let first_group = self.t[0].made as usize / GROUP_CHUNKS;
            let last_group = (want as usize - 1) / GROUP_CHUNKS;
            let groups = (first_group..=last_group)
                .filter(|&g| self.t[0].top[g].is_none())
                .count();
            if spare.bits.len() < (want - self.t[0].made) as usize || spare.groups.len() < groups {
                return Err(AllocError::NeedChunks);
            }
            for c in self.t[0].made..want {
                self.make_chunk(c, spare);
            }
        }
        self.take(start, n, before);
        self.t[0].free -= n;
        self.raise_lowest();
        Ok(self.first + start)
    }

    /// Make chunk `c` (the next above the highest made) from the spare, and its group if it is the group's first.
    fn make_chunk(&mut self, c: u32, spare: &mut Spare) {
        let g = c as usize / GROUP_CHUNKS;
        if self.t[0].top[g].is_none() {
            if let Some(grp) = spare.groups.pop() {
                self.t[0].top[g] = Some(grp);
                self.t[0].groups_made += 1;
                spare.used_groups += 1;
            }
        }
        let cap = self.cap(c);
        let mut bits = spare.bits.pop();
        spare.used_chunks += 1;
        self.t[0].made = c + 1;
        self.set_room(c, true);
        if let Some(b) = bits.as_mut() {
            if cap < CHUNK_PAGES as u32 {
                // the pages past the window's end are never free
                set_bits(&mut b[..CHUNK_WORDS], cap, CHUNK_PAGES as u32 - cap, true);
            }
        }
        if let Some(ch) = self.chunk_mut(c) {
            *ch = Chunk {
                bits,
                free: cap,
                longest: cap,
                lead: cap,
                tail: cap,
            };
        }
    }

    /// The window-relative start of the lowest run of `n` free pages, changing nothing but the step count. `NoSpace` if there is none; the run may reach chunks not made (the caller checks).
    fn plan(&mut self, n: u64) -> Result<(u64, Option<u32>), AllocError> {
        let mut c = self.t[0].lowest;
        'chunks: while let Some(cc) = self.next_room(c) {
            c = cc;
            self.t[0].steps += 1;
            let ch = self.chunk(c);
            let (free, longest, tail, cap) = (ch.free, ch.longest, ch.tail, self.cap(c));
            if u64::from(longest.min(free)) >= n {
                if let Some((off, before)) = self.find_in_chunk(c, n) {
                    return Ok((u64::from(c) * CHUNK_PAGES + u64::from(off), Some(before)));
                }
            }
            if tail > 0 {
                // a run starting in this chunk's tail and going on into the chunks after it, told apart by their summaries
                let start = u64::from(c) * CHUNK_PAGES + u64::from(cap - tail);
                let mut have = u64::from(tail);
                let mut d = c + 1;
                loop {
                    if have >= n {
                        return Ok((start, None));
                    }
                    let rem = n - have;
                    if d >= self.t[0].made {
                        // the rest goes into chunks not made: it must fit the window
                        return if u64::from(d) * CHUNK_PAGES + rem <= self.pages {
                            Ok((start, None))
                        } else {
                            Err(AllocError::NoSpace)
                        };
                    }
                    self.t[0].steps += 1;
                    let dc = self.chunk(d);
                    let dcap = self.cap(d);
                    if dc.free == dcap {
                        have += u64::from(dcap);
                        d += 1;
                    } else if u64::from(dc.lead) >= rem {
                        return Ok((start, None));
                    } else {
                        // no start in the chunks c+1..d can do better (each has less of the run before d): go on from d
                        c = d;
                        continue 'chunks;
                    }
                }
            }
            c += 1;
        }
        // no made chunk has a run: it starts at the first page of the first chunk not made
        let start = u64::from(self.t[0].made) * CHUNK_PAGES;
        if start + n <= self.pages {
            Ok((start, None))
        } else {
            Err(AllocError::NoSpace)
        }
    }

    /// The offset of the first run of `n` free pages inside chunk `c`, a word at a time. A chunk whose `longest` allows the run and has none
    /// is searched whole (this cannot happen: `longest` is exact; the search is the check).
    /// With the offset, the longest free run that lies wholly before it (exact: the page before the found run is live).
    fn find_in_chunk(&mut self, c: u32, n: u64) -> Option<(u32, u32)> {
        let mut steps = 0u64;
        let mut best = 0u64;
        let mut before = 0u64;
        let found = {
            let bits = self.chunk(c).bits.as_ref()?;
            let (live, pend) = bits.split_at(CHUNK_WORDS);
            let (mut run_start, mut run_len) = (0u64, 0u64);
            let mut found = None;
            'words: for w in 0..CHUNK_WORDS {
                steps += 1;
                let x = !(live[w] | pend[w]);
                let base = w as u64 * 64;
                if x == 0 {
                    best = best.max(run_len);
                    run_len = 0;
                    continue;
                }
                if x == u64::MAX {
                    if run_len == 0 {
                        run_start = base;
                    }
                    run_len += 64;
                    if run_len >= n {
                        found = Some(run_start);
                        break 'words;
                    }
                    continue;
                }
                // a word of both: first the free bits at its start (they go on from the run before it)
                let lead = u64::from(x.trailing_ones());
                if lead > 0 {
                    if run_len == 0 {
                        run_start = base;
                    }
                    run_len += lead;
                    if run_len >= n {
                        found = Some(run_start);
                        break 'words;
                    }
                }
                best = best.max(run_len);
                run_len = 0;
                let mut i = lead;
                while i < 64 {
                    let rest = x >> i;
                    if rest == 0 {
                        break;
                    }
                    i += u64::from(rest.trailing_zeros());
                    let ones = u64::from((x >> i).trailing_ones());
                    if i + ones == 64 {
                        // the run goes on into the next word
                        run_start = base + i;
                        run_len = ones;
                        if run_len >= n {
                            found = Some(run_start);
                            break 'words;
                        }
                        break;
                    }
                    if ones >= n {
                        found = Some(base + i);
                        break 'words;
                    }
                    best = best.max(ones);
                    i += ones;
                }
            }
            if found.is_some() {
                before = best;
            }
            best = best.max(run_len);
            found
        };
        self.t[0].steps += steps;
        if found.is_none() {
            if let Some(ch) = self.chunk_mut(c) {
                ch.longest = best as u32;
            }
        }
        found.map(|s| (s as u32, before as u32))
    }

    /// Make `n` pages from window-relative page `start` live, and update the summaries of the chunks it touches (the run is the
    /// prefix of a maximal free run in each chunk it begins in or crosses, so each summary changes without a rescan).
    fn take(&mut self, start: u64, n: u64, before: Option<u32>) {
        let mut at = start;
        let end = start + n;
        let mut before = before;
        while at < end {
            let c = (at / CHUNK_PAGES) as u32;
            let a = (at % CHUNK_PAGES) as u32;
            let cap = self.cap(c);
            let b = (end - u64::from(c) * CHUNK_PAGES).min(u64::from(cap)) as u32;
            let mut steps = 0;
            let mut emptied = false;
            if let Some(ch) = self.chunk_mut(c) {
                // (the page before `a` is live or `a` is 0: the runs on either side of the cut are maximal, so the chunk's longest is exact again)
                #[cfg(debug_assertions)]
                if let Some(bits) = ch.bits.as_ref() {
                    debug_assert!(
                        all_bits_zero(&bits[..CHUNK_WORDS], a, b - a)
                            && all_bits_zero(&bits[CHUNK_WORDS..], a, b - a),
                        "a run is taken only from free pages (IO3)"
                    );
                }
                if let Some(bits) = ch.bits.as_mut() {
                    steps += set_bits(&mut bits[..CHUNK_WORDS], a, b - a, true);
                }
                if a == 0 {
                    // (the run's prefix is taken: what is left of the run starts after it)
                    ch.lead = 0;
                }
                if ch.tail > 0 && a == cap - ch.tail {
                    ch.tail = cap - b;
                }
                ch.free -= b - a;
                if ch.free == 0 {
                    ch.longest = 0;
                } else if let Some(bits) = ch.bits.as_ref() {
                    let (pre, s1) = match before.take() {
                        Some(x) if at == start => (x, 0),
                        _ if a == 0 => (0, 0),
                        _ => best_run(bits, 0, a),
                    };
                    let (post, s2) = best_run(bits, b, cap);
                    steps += s1 + s2;
                    ch.longest = pre.max(post);
                }
                emptied = ch.free == 0;
            }
            self.t[0].steps += steps;
            if emptied {
                self.set_room(c, false);
            }
            at = u64::from(c + 1) * CHUNK_PAGES;
        }
    }

    // ---- release and complete -----------------------------------------------------------------------------------------------

    /// Whether every page of `i .. i + n` is set in the bitmap `which` (0 live, 1 pending) of its chunk.
    fn all_in(&mut self, i: u64, n: u64, which: usize) -> bool {
        let mut at = i;
        let end = i + n;
        while at < end {
            let c = (at / CHUNK_PAGES) as u32;
            if c >= self.t[0].made {
                return false;
            }
            let a = (at % CHUNK_PAGES) as u32;
            let b = (end - u64::from(c) * CHUNK_PAGES).min(CHUNK_PAGES) as u32;
            let Some(bits) = self.chunk(c).bits.as_ref() else {
                return false;
            };
            let words = &bits[which * CHUNK_WORDS..(which + 1) * CHUNK_WORDS];
            let (ok, steps) = all_bits(words, a, b - a);
            self.t[0].steps += steps;
            if !ok {
                return false;
            }
            at = u64::from(c + 1) * CHUNK_PAGES;
        }
        true
    }

    /// The range was unmapped: live to pending. Every page must be live. Changes no summary (a pending page is not free).
    pub fn release(&mut self, page: u64, n: u64) -> Result<(), IovaError> {
        let i = self.rel(page, n)?;
        if !self.all_in(i, n, 0) {
            return Err(IovaError::WrongState);
        }
        let end = i + n;
        let mut at = i;
        while at < end {
            let c = (at / CHUNK_PAGES) as u32;
            let a = (at % CHUNK_PAGES) as u32;
            let b = (end - u64::from(c) * CHUNK_PAGES).min(CHUNK_PAGES) as u32;
            let mut steps = 0;
            if let Some(bits) = self.chunk_mut(c).and_then(|ch| ch.bits.as_mut()) {
                let (live, pend) = bits.split_at_mut(CHUNK_WORDS);
                steps += set_bits(live, a, b - a, false);
                steps += set_bits(pend, a, b - a, true);
            }
            self.t[0].steps += steps;
            at = u64::from(c + 1) * CHUNK_PAGES;
        }
        Ok(())
    }

    /// The fence after the range's invalidation completed: pending to free. Every page must be pending. Allocates nothing.
    pub fn complete(&mut self, page: u64, n: u64) -> Result<(), IovaError> {
        let i = self.rel(page, n)?;
        if !self.all_in(i, n, 1) {
            return Err(IovaError::WrongState);
        }
        let end = i + n;
        let mut at = i;
        while at < end {
            let c = (at / CHUNK_PAGES) as u32;
            let a = (at % CHUNK_PAGES) as u32;
            let cap = self.cap(c);
            let b = (end - u64::from(c) * CHUNK_PAGES).min(u64::from(cap)) as u32;
            let mut steps = 0;
            if let Some(ch) = self.chunk_mut(c) {
                if let Some(bits) = ch.bits.as_mut() {
                    steps += set_bits(&mut bits[CHUNK_WORDS..], a, b - a, false);
                    // the freed pages join the free runs on either side of them
                    // (the chunk's exact `lead` and `tail` say at once when a neighbour is the chunk's first or last run)
                    let (l, s1) = if a == 0 {
                        (0, 0)
                    } else if ch.lead == a {
                        (a, 0)
                    } else {
                        run_before(bits, a)
                    };
                    let (r, s2) = if b == cap {
                        (0, 0)
                    } else if ch.tail > 0 && ch.tail == cap - b {
                        (ch.tail, 0)
                    } else {
                        run_after(bits, b, cap)
                    };
                    steps += s1 + s2;
                    let whole = l + (b - a) + r;
                    ch.longest = ch.longest.max(whole);
                    if a == l {
                        ch.lead = whole;
                    }
                    if b + r == cap {
                        ch.tail = whole;
                    }
                }
                ch.free += b - a;
            }
            self.t[0].steps += steps;
            self.set_room(c, true);
            self.t[0].lowest = self.t[0].lowest.min(c);
            at = u64::from(c + 1) * CHUNK_PAGES;
        }
        self.t[0].free += n;
        Ok(())
    }

    /// Every summary recomputed from the bitmaps and compared with the stored one, and the dense, `room` and `lowest` rules
    /// checked: the tests' oracle for the bookkeeping (all exact).
    #[doc(hidden)]
    pub fn audit(&self) -> Result<(), &'static str> {
        let mut free_total = self.pages;
        for c in 0..self.t[0].total {
            let ch = if c < self.t[0].made {
                self.chunk(c)
            } else {
                &NO_CHUNK
            };
            if (c < self.t[0].made) != ch.bits.is_some() {
                return Err("chunk made iff its bits exist");
            }
            if c >= self.t[0].made {
                if self.room_bit(c) {
                    return Err("room bit of a chunk not made");
                }
                continue;
            }
            let cap = self.cap(c);
            let bits = ch.bits.as_ref().ok_or("bits")?;
            let free_at = |p: u32| {
                p < cap
                    && !bit(&bits[..CHUNK_WORDS], p as usize)
                    && !bit(&bits[CHUNK_WORDS..], p as usize)
            };
            for p in cap..CHUNK_PAGES as u32 {
                if !bit(&bits[..CHUNK_WORDS], p as usize) {
                    return Err("a page past the window is not occupied");
                }
            }
            let (mut free, mut run, mut longest) = (0u32, 0u32, 0u32);
            for p in 0..cap {
                if free_at(p) {
                    free += 1;
                    run += 1;
                    longest = longest.max(run);
                } else {
                    run = 0;
                }
                if bit(&bits[..CHUNK_WORDS], p as usize) && bit(&bits[CHUNK_WORDS..], p as usize) {
                    return Err("a page both live and pending");
                }
            }
            let lead = (0..cap).take_while(|&p| free_at(p)).count() as u32;
            let tail = (0..cap).rev().take_while(|&p| free_at(p)).count() as u32;
            if ch.free != free || ch.lead != lead || ch.tail != tail {
                return Err("free, lead or tail differs from the bitmaps");
            }
            if ch.longest != longest {
                return Err("longest is not the longest run");
            }
            if self.room_bit(c) != (free > 0) {
                return Err("room bit differs from free > 0");
            }
            if c < self.t[0].lowest && free > 0 {
                return Err("a chunk below lowest has a free page");
            }
            free_total -= u64::from(cap - free);
        }
        if free_total != self.t[0].free {
            return Err("the free count differs from the chunks'");
        }
        let groups = self.t[0].top.iter().filter(|g| g.is_some()).count();
        if groups != self.t[0].groups_made as usize
            || (self.t[0].made as usize).div_ceil(GROUP_CHUNKS) != groups
        {
            return Err("groups are not dense or not counted");
        }
        Ok(())
    }
}

fn bit(words: &[u64], b: usize) -> bool {
    (words[b / 64] >> (b % 64)) & 1 != 0
}

/// Set (or clear) the `n` bits from `i`: the words it touches, the two ends under masks. How many words.
fn set_bits(words: &mut [u64], i: u32, n: u32, value: bool) -> u64 {
    let (mut at, end) = (i, i + n);
    let mut steps = 0;
    while at < end {
        let w = (at / 64) as usize;
        let lo = at % 64;
        let hi = (end - w as u32 * 64).min(64);
        let mask = (!0u64 << lo) & (!0u64 >> (64 - hi));
        if value {
            words[w] |= mask;
        } else {
            words[w] &= !mask;
        }
        steps += 1;
        at = (w as u32 + 1) * 64;
    }
    steps
}

/// Whether the `n` bits from `i` are all set; and how many words were looked at.
fn all_bits(words: &[u64], i: u32, n: u32) -> (bool, u64) {
    let (mut at, end) = (i, i + n);
    let mut steps = 0;
    while at < end {
        let w = (at / 64) as usize;
        let lo = at % 64;
        let hi = (end - w as u32 * 64).min(64);
        let mask = (!0u64 << lo) & (!0u64 >> (64 - hi));
        steps += 1;
        if words[w] & mask != mask {
            return (false, steps);
        }
        at = (w as u32 + 1) * 64;
    }
    (true, steps)
}

/// Whether bits `a .. a + n` of the bitmap are all clear (the debug check of `take`).
#[cfg(debug_assertions)]
fn all_bits_zero(words: &[u64], a: u32, n: u32) -> bool {
    (a..a + n).all(|i| words[i as usize / 64] >> (i % 64) & 1 == 0)
}

/// The longest run of free pages (neither live nor pending) that lies inside bits `lo .. hi` of a chunk, and the words looked at. The runs are clipped at
/// both ends: exact where the page outside is not free.
fn best_run(bits: &Bits, lo: u32, hi: u32) -> (u32, u64) {
    let (mut best, mut run, mut steps) = (0u32, 0u32, 0u64);
    let mut pos = lo;
    while pos < hi {
        let w = (pos / 64) as usize;
        let off = pos % 64;
        let take = (64 - off).min(hi - pos);
        let mask = if take == 64 {
            u64::MAX
        } else {
            (1u64 << take) - 1
        };
        let x = (!(bits[w] | bits[CHUNK_WORDS + w]) >> off) & mask;
        steps += 1;
        if x == mask {
            run += take;
        } else {
            let lead = x.trailing_ones();
            run += lead;
            best = best.max(run);
            run = 0;
            let mut i = lead;
            while i < take {
                let rest = x >> i;
                if rest == 0 {
                    break;
                }
                i += rest.trailing_zeros();
                let ones = (x >> i).trailing_ones();
                if i + ones == take {
                    run = ones;
                    break;
                }
                best = best.max(ones);
                i += ones;
            }
        }
        pos += take;
    }
    (best.max(run), steps)
}

/// The free pages (neither live nor pending) directly before bit `a` of a chunk, and the words looked at.
fn run_before(bits: &Bits, a: u32) -> (u32, u64) {
    let (mut count, mut steps) = (0u32, 0u64);
    let mut pos = a;
    while pos > 0 {
        let w = ((pos - 1) / 64) as usize;
        let hi = (pos - 1) % 64;
        steps += 1;
        let free = !(bits[w] | bits[CHUNK_WORDS + w]);
        let ones = (free << (63 - hi)).leading_ones();
        count += ones;
        if ones < hi + 1 {
            break;
        }
        pos = w as u32 * 64;
    }
    (count, steps)
}

/// The free pages directly from bit `b` to the chunk's end `cap`, and the words looked at.
fn run_after(bits: &Bits, b: u32, cap: u32) -> (u32, u64) {
    let (mut count, mut steps) = (0u32, 0u64);
    let mut pos = b;
    while pos < cap {
        let w = (pos / 64) as usize;
        let lo = pos % 64;
        steps += 1;
        let free = !(bits[w] | bits[CHUNK_WORDS + w]);
        let ones = (free >> lo).trailing_ones().min(cap - pos);
        count += ones;
        if ones < 64 - lo {
            break;
        }
        pos = (w as u32 + 1) * 64;
    }
    (count, steps)
}

#[cfg(all(test, debug_assertions))]
mod tests {
    use super::*;

    /// `take` is only given what `plan` found free: a debug build refuses any other range (IO3: no address is handed out twice), so a bug in a summary
    /// is a failed test and not a silent double map.
    #[test]
    #[should_panic(expected = "IO3")]
    fn take_refuses_a_range_that_is_not_free() {
        let mut a = Iova::new(1, CHUNK_PAGES).unwrap();
        a.alloc_growing(100).unwrap();
        a.take(10, 5, None);
    }

    #[test]
    fn take_of_a_free_range_is_fine() {
        let mut a = Iova::new(1, CHUNK_PAGES).unwrap();
        a.alloc_growing(100).unwrap();
        a.take(100, 5, None);
    }
}
