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
    /// Every number below this one is in use (open or reserved).
    first_free: usize,
}

impl<T> Table<T> {
    pub const fn new() -> Table<T> {
        Table {
            slots: Vec::new(),
            first_free: 0,
        }
    }

    /// One past the highest number that has been in use.
    pub fn len(&self) -> usize {
        self.slots.len()
    }

    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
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

    fn grow(&mut self, len: usize) -> Result<(), Error> {
        if len > self.slots.len() {
            self.slots
                .try_reserve(len - self.slots.len())
                .map_err(|_| Error::NoMemory)?;
            self.slots.resize_with(len, || Slot::Free);
        }
        Ok(())
    }

    /// The lowest free number from `from` on, below `limit` (the table grown to hold it).
    fn lowest(&mut self, from: usize, limit: usize) -> Result<usize, Error> {
        let start = from.max(self.first_free);
        let mut fd = start;
        while matches!(self.slots.get(fd), Some(Slot::Open(_) | Slot::Reserved)) {
            fd += 1;
        }
        // (a scan from the hint found everything below `fd` in use: the next one starts there, so that a low number reused does not
        // make every later insert walk the table again)
        if start == self.first_free {
            self.first_free = fd;
        }
        if fd >= limit {
            return Err(Error::Full);
        }
        self.grow(fd + 1)?;
        Ok(fd)
    }

    fn occupy(&mut self, fd: usize, s: Slot<T>) {
        self.slots[fd] = s;
        if fd == self.first_free {
            self.first_free += 1;
        }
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
            self.first_free = self.first_free.min(fd);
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
                self.first_free = self.first_free.min(fd);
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
        slots
            .try_reserve_exact(self.slots.len())
            .map_err(|_| Error::NoMemory)?;
        slots.extend(self.slots.iter().map(|s| match s {
            Slot::Open(t) => Slot::Open(t.clone()),
            _ => Slot::Free,
        }));
        Ok(Table {
            slots,
            first_free: 0,
        })
    }
}

impl<T> Default for Table<T> {
    fn default() -> Self {
        Table::new()
    }
}

/// Claim a free slot in a pool of up to `chunks` chunks of `per_chunk` slots, lowest index first: `chunk(c)` gives chunk `c`
/// (made if it is not there yet; `None` ends the search), `claim` takes a slot if it is free (atomically: other processes claim
/// from the same chunks). The slot's index, or `None` if every one is taken or a chunk could not be made.
pub fn claim<S: 'static>(
    chunks: usize,
    per_chunk: usize,
    mut chunk: impl FnMut(usize) -> Option<&'static [S]>,
    mut claim: impl FnMut(&S) -> bool,
) -> Option<usize> {
    for c in 0..chunks {
        let slots = chunk(c)?;
        if let Some(i) = slots.iter().take(per_chunk).position(&mut claim) {
            return Some(c * per_chunk + i);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::Table;

    #[test]
    fn the_scan_is_not_made_twice() {
        let mut t: Table<u32> = Table::new();
        for i in 0..100 {
            assert!(t.insert(0, 1000, i).is_ok());
        }
        t.take(5);
        assert_eq!(t.first_free, 5);
        assert_eq!(t.insert(0, 1000, 0).ok(), Some(5));
        // one insert more walks up to the end, once
        assert_eq!(t.insert(0, 1000, 0).ok(), Some(100));
        assert_eq!(t.first_free, 101);
    }
}
