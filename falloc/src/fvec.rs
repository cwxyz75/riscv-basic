//! `FVec<T>`: a growable array whose every allocation is in a `try_*` call (FA1). Nothing infallible: no `push`, `insert`, `with_capacity`,
//! `extend`, `clone` or `collect`. `Deref` to `[T]` gives the reading half (`len`, `iter`, `get`, `first`, `binary_search`, ...), and
//! `pop`, `truncate`, `clear`, `remove`, `swap_remove` and `retain` give room back and never allocate.
//!
//! A `Vec` has no `push` here by construction, so an `FVec` cannot be filled by a call that aborts:
//!
//! ```compile_fail
//! let mut v: falloc::FVec<u8> = falloc::FVec::new();
//! v.push(1);
//! ```
//!
//! ```compile_fail
//! let v: falloc::FVec<u8> = falloc::FVec::new();
//! let _w = v.clone();
//! ```
//!
//! ```compile_fail
//! let _v: falloc::FVec<u8> = (0..3u8).collect();
//! ```
//!
//! ```compile_fail
//! let mut v: falloc::FVec<u8> = falloc::FVec::new();
//! v.extend([1u8, 2]);
//! ```
//!
//! (The same lines with the `try_` forms compile, so the failures above are the absent methods:)
//!
//! ```
//! let mut v: falloc::FVec<u8> = falloc::FVec::new();
//! v.try_push(1).unwrap();
//! let w = v.try_clone().unwrap();
//! let x = falloc::FVec::try_collect(0..3u8).unwrap();
//! v.try_extend_from_slice(&[1, 2]).unwrap();
//! assert_eq!((&w[..], &x[..], &v[..]), (&[1u8][..], &[0u8, 1, 2][..], &[1u8, 1, 2][..]));
//! ```

use crate::NoMemory;
use alloc::vec::Vec;
use core::borrow::Borrow;
use core::ops::{Deref, DerefMut};

/// A growable array that can say no. See the module comment.
#[derive(Debug)]
pub struct FVec<T>(Vec<T>);

impl<T> Default for FVec<T> {
    fn default() -> FVec<T> {
        FVec::new()
    }
}

impl<T> FVec<T> {
    pub const fn new() -> FVec<T> {
        FVec(Vec::new())
    }

    /// An empty vector with room for exactly `n` elements, or no memory.
    pub fn try_with_capacity(n: usize) -> Result<FVec<T>, NoMemory> {
        let mut v = FVec::new();
        v.try_reserve_exact(n)?;
        Ok(v)
    }

    /// A vector of the elements of `it`, or no memory (nothing is kept on a refusal). Room is made for the iterator's lower size bound first, and
    /// then one element at a time.
    pub fn try_collect<I: IntoIterator<Item = T>>(it: I) -> Result<FVec<T>, NoMemory> {
        let mut v = FVec::new();
        v.try_extend(it)?;
        Ok(v)
    }

    pub fn capacity(&self) -> usize {
        self.0.capacity()
    }

    /// Room for at least `n` more elements (growing by doubling, as a `Vec`), or no memory: the vector is as it was.
    pub fn try_reserve(&mut self, n: usize) -> Result<(), NoMemory> {
        self.0.try_reserve(n).map_err(|_| NoMemory)
    }

    /// Room for exactly `n` more elements, or no memory.
    pub fn try_reserve_exact(&mut self, n: usize) -> Result<(), NoMemory> {
        self.0.try_reserve_exact(n).map_err(|_| NoMemory)
    }

    /// Add `x` at the end, or no memory (`x` is dropped, the vector as it was).
    pub fn try_push(&mut self, x: T) -> Result<(), NoMemory> {
        if self.0.len() == self.0.capacity() {
            self.try_reserve(1)?;
        }
        self.0.push(x); // (room: no allocation)
        Ok(())
    }

    /// Put `x` at `i` (at the end if `i` is past it), moving the elements from `i` on up by one, or no memory.
    pub fn try_insert(&mut self, i: usize, x: T) -> Result<(), NoMemory> {
        if self.0.len() == self.0.capacity() {
            self.try_reserve(1)?;
        }
        let i = i.min(self.0.len());
        self.0.insert(i, x); // (room: no allocation)
        Ok(())
    }

    /// Add every element of `it`, or none: on a refusal the vector is as it was.
    pub fn try_extend<I: IntoIterator<Item = T>>(&mut self, it: I) -> Result<(), NoMemory> {
        let it = it.into_iter();
        let before = self.0.len();
        self.try_reserve(it.size_hint().0)?;
        for x in it {
            if let Err(e) = self.try_push(x) {
                self.0.truncate(before);
                return Err(e);
            }
        }
        Ok(())
    }

    /// Remove the elements from `n` on (nothing if the vector is not longer). Never allocates.
    pub fn truncate(&mut self, n: usize) {
        self.0.truncate(n)
    }

    pub fn pop(&mut self) -> Option<T> {
        self.0.pop()
    }

    pub fn clear(&mut self) {
        self.0.clear()
    }

    /// Remove and return the element at `i`, moving the ones after it down. `None` past the end. Never allocates.
    pub fn remove(&mut self, i: usize) -> Option<T> {
        if i < self.0.len() {
            Some(self.0.remove(i))
        } else {
            None
        }
    }

    /// Remove and return the element at `i`, putting the last in its place. `None` past the end. Never allocates.
    pub fn swap_remove(&mut self, i: usize) -> Option<T> {
        if i < self.0.len() {
            Some(self.0.swap_remove(i))
        } else {
            None
        }
    }

    /// Keep the elements `f` says yes to. Never allocates.
    pub fn retain(&mut self, f: impl FnMut(&T) -> bool) {
        self.0.retain(f)
    }

    /// The elements for the rest of the process's life, where they are (nothing is allocated or moved).
    pub fn leak(self) -> &'static mut [T]
    where
        T: 'static,
    {
        self.0.leak()
    }
    pub fn as_slice(&self) -> &[T] {
        &self.0
    }

    pub fn as_mut_slice(&mut self) -> &mut [T] {
        &mut self.0
    }
}

impl<T: Clone> FVec<T> {
    /// Make the vector `n` elements long: cut it to `n`, or add copies of `x` up to `n` (room for all of them first, so that no element is added if
    /// there is none: no memory leaves the vector as it was).
    pub fn try_resize(&mut self, n: usize, x: T) -> Result<(), NoMemory> {
        if n > self.0.len() {
            self.try_reserve(n.saturating_sub(self.0.len()))?;
        }
        self.0.resize(n, x); // (room: no allocation)
        Ok(())
    }

    /// Add a copy of every element of `xs`, or none (no memory: the vector is as it was).
    pub fn try_extend_from_slice(&mut self, xs: &[T]) -> Result<(), NoMemory> {
        self.try_reserve(xs.len())?;
        self.0.extend_from_slice(xs); // (room: no allocation)
        Ok(())
    }

    /// A copy, or no memory.
    pub fn try_clone(&self) -> Result<FVec<T>, NoMemory> {
        let mut v = FVec::try_with_capacity(self.0.len())?;
        v.0.extend_from_slice(&self.0); // (room: no allocation)
        Ok(v)
    }

    /// A vector of a copy of `xs`, or no memory.
    pub fn try_from_slice(xs: &[T]) -> Result<FVec<T>, NoMemory> {
        let mut v = FVec::try_with_capacity(xs.len())?;
        v.0.extend_from_slice(xs); // (room: no allocation)
        Ok(v)
    }
}

impl<T> Deref for FVec<T> {
    type Target = [T];
    fn deref(&self) -> &[T] {
        &self.0
    }
}

impl<T> DerefMut for FVec<T> {
    fn deref_mut(&mut self) -> &mut [T] {
        &mut self.0
    }
}

impl<T> AsRef<[T]> for FVec<T> {
    fn as_ref(&self) -> &[T] {
        &self.0
    }
}

impl<T> Borrow<[T]> for FVec<T> {
    fn borrow(&self) -> &[T] {
        &self.0
    }
}

impl<T: PartialEq> PartialEq for FVec<T> {
    fn eq(&self, o: &Self) -> bool {
        self.0 == o.0
    }
}

impl<T: Eq> Eq for FVec<T> {}

impl<T: PartialEq> PartialEq<[T]> for FVec<T> {
    fn eq(&self, o: &[T]) -> bool {
        self.0.as_slice() == o
    }
}

/// Comparison with the plain forms a test or a decoder holds (`==` against an array, a slice or a `Vec` is a read, not an allocation).
impl<T: PartialEq, const N: usize> PartialEq<[T; N]> for FVec<T> {
    fn eq(&self, o: &[T; N]) -> bool {
        self.0.as_slice() == o.as_slice()
    }
}

impl<T: PartialEq, const N: usize> PartialEq<&[T; N]> for FVec<T> {
    fn eq(&self, o: &&[T; N]) -> bool {
        self.0.as_slice() == o.as_slice()
    }
}

impl<T: PartialEq> PartialEq<&[T]> for FVec<T> {
    fn eq(&self, o: &&[T]) -> bool {
        self.0.as_slice() == *o
    }
}

impl<T: PartialEq> PartialEq<Vec<T>> for FVec<T> {
    fn eq(&self, o: &Vec<T>) -> bool {
        self.0 == *o
    }
}

impl<T: PartialEq> PartialEq<FVec<T>> for Vec<T> {
    fn eq(&self, o: &FVec<T>) -> bool {
        *self == o.0
    }
}

impl<T: PartialOrd> PartialOrd for FVec<T> {
    fn partial_cmp(&self, o: &Self) -> Option<core::cmp::Ordering> {
        self.0.as_slice().partial_cmp(o.0.as_slice())
    }
}

/// The order of the slice (so that `Borrow<[T]>` agrees with `Ord`, as a map keyed by `FVec<u8>` and looked up by `&[u8]` needs).
impl<T: Ord> Ord for FVec<T> {
    fn cmp(&self, o: &Self) -> core::cmp::Ordering {
        self.0.as_slice().cmp(o.0.as_slice())
    }
}

impl<T: core::hash::Hash> core::hash::Hash for FVec<T> {
    fn hash<H: core::hash::Hasher>(&self, h: &mut H) {
        self.0.as_slice().hash(h)
    }
}

impl<'a, T> IntoIterator for &'a FVec<T> {
    type Item = &'a T;
    type IntoIter = core::slice::Iter<'a, T>;
    fn into_iter(self) -> Self::IntoIter {
        self.0.iter()
    }
}

impl<'a, T> IntoIterator for &'a mut FVec<T> {
    type Item = &'a mut T;
    type IntoIter = core::slice::IterMut<'a, T>;
    fn into_iter(self) -> Self::IntoIter {
        self.0.iter_mut()
    }
}

/// Taking the elements out one by one gives room back and allocates nothing (FA5: a page of results moved into the whole).
impl<T> IntoIterator for FVec<T> {
    type Item = T;
    type IntoIter = alloc::vec::IntoIter<T>;
    fn into_iter(self) -> Self::IntoIter {
        self.0.into_iter()
    }
}

/// Adopt a `Vec` that already exists: no allocation (the room is the `Vec`'s own), so it cannot refuse. For code that has not yet moved to `falloc` and
/// hands its buffers to a service that takes an [`FVec`] (the runtime's `Core::reply`); a crate that can name `Vec` is one the dependency check lists.
impl<T> From<Vec<T>> for FVec<T> {
    fn from(v: Vec<T>) -> FVec<T> {
        FVec(v)
    }
}
