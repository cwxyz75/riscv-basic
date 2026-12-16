//! A client's table of the accepts it has posted on a listener (NLIM3): each is found by its cookie, however many are posted (posted
//! accepts have no count of their own), and a new cookie is never one of a live accept's, however far the counter has gone (it wraps
//! past 2^32). Pure: the handles it holds are the caller's `T`.

use alloc::collections::BTreeMap;

pub struct PostedSet<T> {
    by_cookie: BTreeMap<u32, T>,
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
            by_cookie: BTreeMap::new(),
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

    pub fn insert(&mut self, cookie: u32, v: T) {
        self.ops += 1;
        self.by_cookie.insert(cookie, v);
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

    /// Every accept, in cookie order, given up (the listener closes).
    pub fn drain(&mut self) -> alloc::collections::btree_map::IntoValues<u32, T> {
        core::mem::take(&mut self.by_cookie).into_values()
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
