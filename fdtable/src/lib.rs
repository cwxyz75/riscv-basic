//! The pure part of the C library's descriptor table (LSC2, OD280, OD373). The library keeps a [`Table`] of
//! reference-counted open file objects behind one mutex, held only to look an entry up, clone it, insert or remove it; what an
//! entry *is* and what happens when its last reference goes are the library's.
//!
//! **Numbers.** A new descriptor takes the lowest free number from a minimum (POSIX), below the soft limit the caller passes. A
//! table grows as numbers are used; lowering the limit leaves the descriptors above it open (POSIX `setrlimit`).
//!
//! **Reservation.** `open` reserves its number before it asks the server, so that a full table refuses it with nothing done. A
//! reserved number is not open: a lookup finds nothing, no other allocation takes it, and `dup2` onto it is refused.
#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

use alloc::vec::Vec;
use core::sync::atomic::{AtomicUsize, Ordering};

#[derive(Clone, Debug)]
enum Slot<T> {
    Free,
    Reserved,
    Open(T),
}

/// Why no descriptor was made.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// No free number below the limit (`EMFILE`).
    Full,
    /// The number asked for is not below the limit (`EBADF` for `dup2`).
    OutOfRange,
    /// The number asked for is reserved by an `open` in progress (`EBUSY`, as Linux's `dup2`).
    Busy,
    /// The table could not grow (`ENOMEM`).
    NoMemory,
}

pub struct Table<T> {
    slots: Vec<Slot<T>>,
    /// Bit `fd` is set while number `fd` is open or reserved (Linux's `open_fds`). Always `slots.len().div_ceil(64)` words; the bits
    /// at and above `slots.len()` are clear.
    used: Vec<u64>,
    /// Bit `w` is set while `used[w]` is all ones (Linux's `full_fds_bits`). Always `used.len().div_ceil(64)` words.
    full: Vec<u64>,
    /// Words of `used` and `full` the searches for a free number have read (a step-count test's meter).
    steps: u64,
}

impl<T> Table<T> {
    pub const fn new() -> Table<T> {
        Table {
            slots: Vec::new(),
            used: Vec::new(),
            full: Vec::new(),
            steps: 0,
        }
    }

    /// One past the highest number that has been in use.
    pub fn len(&self) -> usize {
        self.slots.len()
    }

    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    /// The words of the bitmaps read by every search for a free number so far (a step-count test's meter).
    pub fn steps(&self) -> u64 {
        self.steps
    }

    /// The entry open as `fd`.
    pub fn get(&self, fd: usize) -> Option<&T> {
        match self.slots.get(fd) {
            Some(Slot::Open(t)) => Some(t),
            _ => None,
        }
    }

    /// Every open entry with its number, lowest first.
    pub fn iter(&self) -> impl Iterator<Item = (usize, &T)> {
        self.slots.iter().enumerate().filter_map(|(i, s)| match s {
            Slot::Open(t) => Some((i, t)),
            _ => None,
        })
    }

    /// Whether both bitmaps say what the slots say (a test's check; the bitmaps are recomputed from the slots).
    pub fn bits_agree(&self) -> bool {
        let n = self.slots.len();
        if self.used.len() != n.div_ceil(64) || self.full.len() != self.used.len().div_ceil(64) {
            return false;
        }
        let mut used = alloc::vec![0u64; self.used.len()];
        for (i, s) in self.slots.iter().enumerate() {
            if !matches!(s, Slot::Free) {
                used[i / 64] |= 1 << (i % 64);
            }
        }
        let mut full = alloc::vec![0u64; self.full.len()];
        for (w, &u) in used.iter().enumerate() {
            if u == !0 {
                full[w / 64] |= 1 << (w % 64);
            }
        }
        used == self.used && full == self.full
    }

    /// The table grown to `len` numbers: the three vectors reserved first (a refusal changes nothing), then extended.
    fn grow(&mut self, len: usize) -> Result<(), Error> {
        if len > self.slots.len() {
            let words = len.div_ceil(64);
            let fulls = words.div_ceil(64);
            self.slots
                .try_reserve(len - self.slots.len())
                .map_err(|_| Error::NoMemory)?;
            self.used
                .try_reserve(words.saturating_sub(self.used.len()))
                .map_err(|_| Error::NoMemory)?;
            self.full
                .try_reserve(fulls.saturating_sub(self.full.len()))
                .map_err(|_| Error::NoMemory)?;
            self.slots.resize_with(len, || Slot::Free);
            self.used.resize(words, 0);
            self.full.resize(fulls, 0);
        }
        Ok(())
    }

    fn set_bit(&mut self, fd: usize) {
        let w = fd / 64;
        self.used[w] |= 1 << (fd % 64);
        if self.used[w] == !0 {
            self.full[w / 64] |= 1 << (w % 64);
        }
    }

    fn clear_bit(&mut self, fd: usize) {
        let w = fd / 64;
        self.used[w] &= !(1 << (fd % 64));
        self.full[w / 64] &= !(1 << (w % 64));
    }

    /// The lowest free number from `from` on, below `limit` (the table grown to hold it): the first clear bit of `from`'s word at or
    /// after it; failing that, the first clear bit of `full` after that word, and the first clear bit of the `used` word it names; failing
    /// that, the end of the table.
    fn lowest(&mut self, from: usize, limit: usize) -> Result<usize, Error> {
        let n = self.slots.len();
        let fd = if from >= n {
            from
        } else {
            let w = from / 64;
            self.steps += 1;
            let word = self.used[w] | ((1u64 << (from % 64)) - 1);
            if word != !0 {
                w * 64 + (!word).trailing_zeros() as usize
            } else {
                self.first_not_full(w + 1)
            }
        };
        if fd >= limit {
            return Err(Error::Full);
        }
        self.grow(fd + 1)?;
        Ok(fd)
    }

    /// The lowest free number in a `used` word from `w` on (the end of the table if there is none).
    fn first_not_full(&mut self, w: usize) -> usize {
        let mut f = w / 64;
        let mut mask = !((1u64 << (w % 64)) - 1);
        while f < self.full.len() {
            self.steps += 1;
            let clear = !self.full[f] & mask;
            if clear != 0 {
                let w = f * 64 + clear.trailing_zeros() as usize;
                if w >= self.used.len() {
                    // (the unused bits of the last word of `full`: every word of `used` is full)
                    break;
                }
                self.steps += 1;
                return w * 64 + (!self.used[w]).trailing_zeros() as usize;
            }
            mask = !0;
            f += 1;
        }
        self.used.len() * 64
    }

    fn occupy(&mut self, fd: usize, s: Slot<T>) {
        self.slots[fd] = s;
        self.set_bit(fd);
    }

    /// Put `t` in the lowest free number from `from` on, below `limit`. A refusal gives `t` back, so that the caller drops it
    /// where it may (never under the table's lock).
    pub fn insert(&mut self, from: usize, limit: usize, t: T) -> Result<usize, (Error, T)> {
        match self.lowest(from, limit) {
            Ok(fd) => {
                self.occupy(fd, Slot::Open(t));
                Ok(fd)
            }
            Err(e) => Err((e, t)),
        }
    }

    /// Reserve the lowest free number below `limit`: [`Table::fill`] or [`Table::cancel`] it.
    pub fn reserve(&mut self, limit: usize) -> Result<usize, Error> {
        let fd = self.lowest(0, limit)?;
        self.occupy(fd, Slot::Reserved);
        Ok(fd)
    }

    /// Open a reserved number.
    pub fn fill(&mut self, fd: usize, t: T) {
        debug_assert!(matches!(self.slots.get(fd), Some(Slot::Reserved)));
        self.slots[fd] = Slot::Open(t);
    }

    /// Give a reserved number back.
    pub fn cancel(&mut self, fd: usize) {
        if matches!(self.slots.get(fd), Some(Slot::Reserved)) {
            self.slots[fd] = Slot::Free;
            self.clear_bit(fd);
        }
    }

    /// Put `t` at `fd` (`dup2`), returning what was open there, for the caller to drop outside the lock.
    pub fn replace(&mut self, fd: usize, limit: usize, t: T) -> Result<Option<T>, (Error, T)> {
        if fd >= limit {
            return Err((Error::OutOfRange, t));
        }
        if matches!(self.slots.get(fd), Some(Slot::Reserved)) {
            return Err((Error::Busy, t));
        }
        if let Err(e) = self.grow(fd + 1) {
            return Err((e, t));
        }
        let old = core::mem::replace(&mut self.slots[fd], Slot::Free);
        self.occupy(fd, Slot::Open(t));
        Ok(match old {
            Slot::Open(o) => Some(o),
            _ => None,
        })
    }

    /// Close `fd`, returning its entry for the caller to drop outside the lock.
    pub fn take(&mut self, fd: usize) -> Option<T> {
        match self.slots.get_mut(fd) {
            Some(s @ Slot::Open(_)) => {
                let Slot::Open(t) = core::mem::replace(s, Slot::Free) else {
                    return None;
                };
                self.clear_bit(fd);
                Some(t)
            }
            _ => None,
        }
    }

    /// A copy of the open descriptors at the same numbers (a `vfork` child's table: each entry cloned, a reservation left out).
    pub fn duplicate(&self) -> Result<Table<T>, Error>
    where
        T: Clone,
    {
        let mut slots = Vec::new();
        let mut used = Vec::new();
        let mut full = Vec::new();
        slots
            .try_reserve_exact(self.slots.len())
            .map_err(|_| Error::NoMemory)?;
        used.try_reserve_exact(self.used.len())
            .map_err(|_| Error::NoMemory)?;
        full.try_reserve_exact(self.full.len())
            .map_err(|_| Error::NoMemory)?;
        used.resize(self.used.len(), 0u64);
        full.resize(self.full.len(), 0u64);
        for (i, s) in self.slots.iter().enumerate() {
            match s {
                Slot::Open(t) => {
                    slots.push(Slot::Open(t.clone()));
                    used[i / 64] |= 1 << (i % 64);
                }
                _ => slots.push(Slot::Free),
            }
        }
        for (w, &u) in used.iter().enumerate() {
            if u == !0 {
                full[w / 64] |= 1 << (w % 64);
            }
        }
        Ok(Table {
            slots,
            used,
            full,
            steps: 0,
        })
    }
}

impl<T> Default for Table<T> {
    fn default() -> Self {
        Table::new()
    }
}

/// A pool of slots in chunks of [`Chunks::per_chunk`], shared with other processes, that [`claim`] takes a slot from (LLIM4, OD408).
/// The chunks made are a prefix of the pool (a process makes them in order).
pub trait Chunks {
    /// Slots in a chunk.
    fn per_chunk(&self) -> usize;
    /// Chunks the pool can have.
    fn chunks(&self) -> usize;
    /// Is chunk `c` made?
    fn made(&self, c: usize) -> bool;
    /// Slots taken in made chunk `c`: one load (a hint: a slot freed or taken at this moment is counted a little late).
    fn used(&self, c: usize) -> usize;
    /// Take a free slot of made chunk `c` (atomically: other processes take from it too): its index in the chunk.
    fn try_in(&self, c: usize) -> Option<usize>;
    /// Take slot `i` of the pool if it is free (atomically).
    fn try_slot(&self, i: usize) -> bool;
    /// Make chunk `c`; `false` if it cannot be made.
    fn make(&self, c: usize) -> bool;
}

/// Take a free slot of the pool: its index, or `None` when every slot is taken (the pool is full, whatever memory is free for a chunk).
/// `freed` gives the slots this process has given back, newest first (`None` when there are none): each is tried by itself, as another
/// process of the family may have taken it since. After them the search starts at `hint`, the chunk of the last claim (stored back):
/// the chunk is tried by its bitmap; a later made chunk costs one load of its count and is tried only if it has room; the first chunk
/// not made is made, in preference to a wrap, and claimed from; and only when every made chunk from the hint on is full (or a chunk
/// cannot be made) does the search wrap to chunk 0 and read one count a chunk, for the slots other processes freed. So a stream of
/// claims costs one try each, and a claim never probes a slot of a full chunk.
pub fn claim<P: Chunks>(
    pool: &P,
    hint: &AtomicUsize,
    mut freed: impl FnMut() -> Option<usize>,
) -> Option<usize> {
    while let Some(i) = freed() {
        if pool.try_slot(i) {
            return Some(i);
        }
    }
    let (per, chunks) = (pool.per_chunk(), pool.chunks());
    let start = hint.load(Ordering::Relaxed).min(chunks.saturating_sub(1));
    let got = |c: usize, k: usize| {
        hint.store(c, Ordering::Relaxed);
        Some(c * per + k)
    };
    let mut c = start;
    // (the hint's chunk first, with no count read: it is the one with room in the common case)
    if pool.made(c) {
        if let Some(k) = pool.try_in(c) {
            return got(c, k);
        }
        c += 1;
    }
    while c < chunks {
        if !pool.made(c) {
            if !pool.make(c) {
                break;
            }
        } else if pool.used(c) >= per {
            c += 1;
            continue;
        }
        if let Some(k) = pool.try_in(c) {
            return got(c, k);
        }
        c += 1;
    }
    for c in 0..start.min(chunks) {
        if pool.made(c) && pool.used(c) < per {
            if let Some(k) = pool.try_in(c) {
                return got(c, k);
            }
        }
    }
    None
}

/// Small integer ids with no count (OD406, OD408): the C library's thread keys. `take` gives the lowest freed id, or the next one
/// above every id ever given; `give` takes one back. Both are O(log freed): the freed ids are a binary min-heap, and `live` says
/// which ids are in use (a second `give` of an id is refused). Everything that can fail to allocate is reserved before anything
/// changes, so `take` refuses with nothing done and `give` cannot fail.
pub struct Ids {
    next: u32,
    /// A binary min-heap of the ids given back.
    freed: Vec<u32>,
    live: Vec<bool>,
    steps: u64,
}

impl Ids {
    pub const fn new() -> Ids {
        Ids {
            next: 0,
            freed: Vec::new(),
            live: Vec::new(),
            steps: 0,
        }
    }

    /// The heap levels visited by all the `take`s and `give`s so far (a step-count test's meter).
    pub fn steps(&self) -> u64 {
        self.steps
    }

    /// One past the highest id ever given.
    pub fn issued(&self) -> u32 {
        self.next
    }

    /// Whether `id` is in use.
    pub fn is_live(&self, id: u32) -> bool {
        self.live.get(id as usize).copied().unwrap_or(false)
    }

    /// An id: the lowest one given back, else a new one. `None`: memory (nothing changed) or the ids ran out.
    pub fn take(&mut self) -> Option<u32> {
        // room for `give` to push every id there will be, so it never fails
        let total = (self.next as usize).checked_add(1)?;
        if total > u32::MAX as usize {
            return None;
        }
        if self.freed.capacity() < total
            && self.freed.try_reserve(total - self.freed.len()).is_err()
        {
            return None;
        }
        if self.live.len() < total && self.live.try_reserve(total - self.live.len()).is_err() {
            return None;
        }
        let id = if self.freed.is_empty() {
            let id = self.next;
            self.next += 1;
            self.live.push(true);
            return Some(id);
        } else {
            self.pop_min()
        };
        self.live[id as usize] = true;
        Some(id)
    }

    /// Take `id` back. `false` when it is not in use (nothing changed).
    pub fn give(&mut self, id: u32) -> bool {
        match self.live.get_mut(id as usize) {
            Some(l) if *l => *l = false,
            _ => return false,
        }
        // capacity was reserved by `take`: this does not allocate
        self.freed.push(id);
        let mut i = self.freed.len() - 1;
        while i > 0 {
            let parent = (i - 1) / 2;
            if self.freed[parent] <= self.freed[i] {
                break;
            }
            self.freed.swap(parent, i);
            i = parent;
            self.steps += 1;
        }
        true
    }

    fn pop_min(&mut self) -> u32 {
        let top = self.freed[0];
        let last = self.freed.pop().unwrap();
        let n = self.freed.len();
        if n > 0 {
            self.freed[0] = last;
            let mut i = 0;
            loop {
                let (l, r) = (2 * i + 1, 2 * i + 2);
                let mut m = i;
                if l < n && self.freed[l] < self.freed[m] {
                    m = l;
                }
                if r < n && self.freed[r] < self.freed[m] {
                    m = r;
                }
                if m == i {
                    break;
                }
                self.freed.swap(i, m);
                i = m;
                self.steps += 1;
            }
        }
        top
    }
}

impl Default for Ids {
    fn default() -> Ids {
        Ids::new()
    }
}
