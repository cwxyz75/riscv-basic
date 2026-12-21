//! `FDeque<T>`: a double-ended queue whose every allocation is in a `try_*` call (FA4). Nothing infallible: no `push_back`, `push_front`, `extend`,
//! `clone` or `collect`. `pop_front`, `pop_back`, `clear`, `truncate` and `retain` give room back and never allocate.
//!
//! ```compile_fail
//! let mut q: falloc::FDeque<u8> = falloc::FDeque::new();
//! q.push_back(1);
//! ```

use crate::NoMemory;
use alloc::collections::VecDeque;

/// A queue that can say no. See the module comment.
#[derive(Debug)]
pub struct FDeque<T>(VecDeque<T>);

impl<T> Default for FDeque<T> {
    fn default() -> Self {
        FDeque::new()
    }
}

impl<T> FDeque<T> {
    pub const fn new() -> FDeque<T> {
        FDeque(VecDeque::new())
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn capacity(&self) -> usize {
        self.0.capacity()
    }

    /// Room for at least `n` more elements, or no memory: the queue is as it was.
    pub fn try_reserve(&mut self, n: usize) -> Result<(), NoMemory> {
        self.0.try_reserve(n).map_err(|_| NoMemory)
    }

    /// Add `x` at the back, or no memory (`x` is dropped, the queue as it was).
    pub fn try_push_back(&mut self, x: T) -> Result<(), NoMemory> {
        if self.0.len() == self.0.capacity() {
            self.try_reserve(1)?;
        }
        self.0.push_back(x); // (room: no allocation)
        Ok(())
    }

    /// Add `x` at the front, or no memory.
    pub fn try_push_front(&mut self, x: T) -> Result<(), NoMemory> {
        if self.0.len() == self.0.capacity() {
            self.try_reserve(1)?;
        }
        self.0.push_front(x); // (room: no allocation)
        Ok(())
    }

    /// Add `x` at the back into room that was made first: if there is none the caller has a bug (a debug build says so) and `x` comes back.
    pub fn push_back_reserved(&mut self, x: T) -> Result<(), T> {
        if self.0.len() == self.0.capacity() {
            debug_assert!(false, "a push into reserved room found none");
            return Err(x);
        }
        self.0.push_back(x);
        Ok(())
    }

    pub fn pop_front(&mut self) -> Option<T> {
        self.0.pop_front()
    }

    pub fn pop_back(&mut self) -> Option<T> {
        self.0.pop_back()
    }

    pub fn front(&self) -> Option<&T> {
        self.0.front()
    }

    pub fn back(&self) -> Option<&T> {
        self.0.back()
    }

    pub fn get(&self, i: usize) -> Option<&T> {
        self.0.get(i)
    }

    pub fn get_mut(&mut self, i: usize) -> Option<&mut T> {
        self.0.get_mut(i)
    }

    pub fn iter(&self) -> alloc::collections::vec_deque::Iter<'_, T> {
        self.0.iter()
    }

    pub fn clear(&mut self) {
        self.0.clear()
    }

    pub fn truncate(&mut self, n: usize) {
        self.0.truncate(n)
    }

    /// Keep the elements `f` says yes to. Never allocates.
    pub fn retain(&mut self, f: impl FnMut(&T) -> bool) {
        self.0.retain(f)
    }

    /// Give back the room above what the queue holds: the storage is replaced by none when the queue is empty (a free, no allocation).
    pub fn release_if_empty(&mut self) {
        if self.0.is_empty() {
            self.0 = VecDeque::new();
        }
    }
}

impl<'a, T> IntoIterator for &'a FDeque<T> {
    type Item = &'a T;
    type IntoIter = alloc::collections::vec_deque::Iter<'a, T>;
    fn into_iter(self) -> Self::IntoIter {
        self.0.iter()
    }
}
