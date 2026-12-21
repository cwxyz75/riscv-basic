//! A client's table of the accepts it has posted on a listener (NLIM3): each is found by its cookie, however many are posted (posted
//! accepts have no count of their own), and a new cookie is never one of a live accept's, however far the counter has gone (it wraps
//! past 2^32). Pure: the handles it holds are the caller's `T`.

use falloc::{FMap, NoMemory};

pub struct PostedSet<T> {
    by_cookie: FMap<u32, T>,
    next: u32,
    ops: u64,
}

impl<T> Default for PostedSet<T> {
    fn default() -> Self {
        PostedSet::new()
    }
}

impl<T> PostedSet<T> {
    pub const fn new() -> PostedSet<T> {
        PostedSet {
            by_cookie: FMap::new(),
            next: 1,
            ops: 0,
        }
    }

    /// A cookie that no live accept has (never 0): one lookup, and one more for each live cookie the counter runs into.
    pub fn fresh_cookie(&mut self) -> u32 {
        let mut c = self.next;
        loop {
            self.ops += 1;
            if c != 0 && !self.by_cookie.contains_key(&c) {
                break;
            }
            c = c.wrapping_add(1);
        }
        self.next = c.wrapping_add(1);
        c
    }

    /// Make the room for one more accept, or `NoMemory` (nothing changes): a caller that must not fail after it has acted (an accept already written to
    /// the stack) makes the room first, and its `insert` then finds it.
    pub fn reserve(&mut self) -> Result<(), NoMemory> {
        self.by_cookie.reserve(1)
    }

    /// Post an accept under `cookie`, or `NoMemory` (nothing is kept; the value is dropped).
    pub fn insert(&mut self, cookie: u32, v: T) -> Result<(), NoMemory> {
        self.ops += 1;
        self.by_cookie.try_insert(cookie, v)?;
        Ok(())
    }

    pub fn take(&mut self, cookie: u32) -> Option<T> {
        self.ops += 1;
        self.by_cookie.remove(&cookie)
    }

    pub fn is_empty(&self) -> bool {
        self.by_cookie.is_empty()
    }

    pub fn len(&self) -> usize {
        self.by_cookie.len()
    }

    /// The accept with the least cookie, taken out, if there is one: a listener that closes gives them up one by one, in cookie order, and allocates
    /// nothing.
    pub fn pop_first(&mut self) -> Option<T> {
        let first = self.by_cookie.first_key_value().map(|(k, _)| *k)?;
        self.by_cookie.remove(&first)
    }

    /// Map operations made so far (a test's step count).
    #[doc(hidden)]
    pub fn ops(&self) -> u64 {
        self.ops
    }

    #[doc(hidden)]
    pub fn set_next(&mut self, n: u32) {
        self.next = n;
    }
}
