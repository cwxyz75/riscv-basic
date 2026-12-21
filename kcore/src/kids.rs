//! A node's children, in order of **place** (VID3, OD418 (1)): what a pre-order walk of a family's subtree needs, "the first child" and "the next sibling after
//! this one", as one search each, with no scan of the slots and no climb per node.
//!
//! **The key is a place, not the child's id.** A child holds a number, its `place` (`Vmo::place`), and the set is ordered by it. A place is made from the child's uid
//! when the child is attached (a uid is never reused, so no two members of a set share one), and it **moves with the position, not with the node**: a SNAPSHOT's new
//! hidden node takes the place of the source it stands over (the source keeps its own number in the hidden node's set), and a merge hands the hidden node's place to the
//! child that takes its seat. So a node a walk has not reached yet stays after the cursor whichever way the family is rearranged under a paused walk; with the child's
//! id as the key a new hidden node, whose id has nothing to do with the position, could sit before the cursor and hide the source's whole subtree from it.
//!
//! **Two forms.** Up to two children are kept inline (a hidden node has two, the common case: nothing is allocated), and a third moves the set into an `FMap`
//! behind a box. `reserve` is where room is made (a child's attach cannot fail, KT9); a set that has left the inline form stays in the map, so a promise made
//! before another child's removal still holds. The inline form is left alone **only while a free seat would stay after the promised insert**: a promise
//! is for the next insert, and two preparers that both counted on one free seat must not make the second insert allocate, so `reserve` leaves the inline form
//! whenever it could not take a second child as well. **The limit**: a promise is not counted, so three preparers of a childless node that all reserve before any
//! attaches make the third attach allocate (the set moves to the map, which can say no), as `FMap`'s one spare chunk is shared by the preparers that reserve before an insert;
//! the same weakness the `ChunkVec` before it had.
//!
//! Every operation is a few words of work or one `FMap` search; none walks the children.

use crate::fbox::FBox;
use crate::fmap::{FMap, NoMem};
use falloc::Reserved;

/// The most children the inline form holds.
const INLINE: usize = 2;

/// A node's children by place. See the module comment.
#[derive(Debug, Default)]
pub struct Kids {
    /// `(place, child id)`, the first `n` in place order.
    small: [(u64, u64); INLINE],
    n: u8,
    big: Option<FBox<FMap<u64, u64>>>,
}

impl Kids {
    pub const fn new() -> Kids {
        Kids {
            small: [(0, 0); INLINE],
            n: 0,
            big: None,
        }
    }

    /// The two children of a new hidden node, inline: nothing to allocate. `a` and `b` are `(place, id)` with different places.
    pub fn of_two(a: (u64, u64), b: (u64, u64)) -> Kids {
        let (lo, hi) = if a.0 <= b.0 { (a, b) } else { (b, a) };
        Kids {
            small: [lo, hi],
            n: 2,
            big: None,
        }
    }

    pub fn len(&self) -> usize {
        match &self.big {
            Some(m) => m.len(),
            None => usize::from(self.n),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Make room so that the next `n` (at most `fmap::MAX_RESERVE - INLINE`) inserts allocate nothing. Allocates, and can say no; nothing about the
    /// children changes then (a set that moved to the map keeps what it moved).
    #[inline(never)]
    pub fn reserve(&mut self, n: usize) -> Result<(), NoMem> {
        if let Some(m) = self.big.as_mut() {
            return m.reserve(n);
        }
        // (a free seat must stay after this insert: see the module comment)
        if self.len().saturating_add(n) < INLINE {
            return Ok(());
        }
        let mut m = FBox::try_new(FMap::new())?;
        m.reserve(self.len().saturating_add(n))?;
        for &(p, id) in self.small.iter().take(usize::from(self.n)) {
            m.insert_reserved(p, id).reserved();
        }
        self.n = 0;
        self.big = Some(m);
        Ok(())
    }

    /// Insert child `id` at `place` (after `reserve`). Allocates nothing with the room `reserve` made. A caller that skipped `reserve`, or three that counted
    /// on one free seat (a promise two preparers shared), finds the set full inline: it moves to the map now, which allocates and can say no (`Err`, the
    /// set as it was); a map without room for the entry is `Err` too (`FMap::insert_reserved`, which never allocates).
    #[inline(never)]
    pub fn insert(&mut self, place: u64, id: u64) -> Result<(), NoMem> {
        if let Some(m) = self.big.as_mut() {
            // (preparers share the map's spare chunks, a promise is not counted: an insert that finds the room taken makes its own, which can say no)
            if !m.has_room(1) {
                m.reserve(1)?;
            }
            return m.insert_reserved(place, id).map(|_| ());
        }
        let n = usize::from(self.n);
        if let Some(e) = self.small.iter_mut().take(n).find(|e| e.0 == place) {
            e.1 = id;
            return Ok(());
        }
        if n >= INLINE {
            return self.spill(place, id);
        }
        let at = self
            .small
            .iter()
            .take(n)
            .position(|e| e.0 > place)
            .unwrap_or(n);
        let mut i = n;
        while i > at {
            if let Some(prev) = self.small.get(i.saturating_sub(1)).copied() {
                if let Some(slot) = self.small.get_mut(i) {
                    *slot = prev;
                }
            }
            i = i.saturating_sub(1);
        }
        if let Some(slot) = self.small.get_mut(at) {
            *slot = (place, id);
        }
        self.n = self.n.saturating_add(1);
        Ok(())
    }

    /// `insert` of a set that is full inline and has no room: it moves to the map, making the map and its room first (a frame of its own: KT13). On `Err` the set
    /// is as it was.
    #[inline(never)]
    fn spill(&mut self, place: u64, id: u64) -> Result<(), NoMem> {
        let mut m = FBox::try_new(FMap::new())?;
        m.reserve(self.len().saturating_add(1))?;
        for &(p, c) in self.small.iter().take(usize::from(self.n)) {
            m.insert_reserved(p, c)?;
        }
        m.insert_reserved(place, id)?;
        self.n = 0;
        self.big = Some(m);
        Ok(())
    }

    /// Take the child at `place` out (allocates nothing). The map, once made, stays: a promise made earlier keeps its room.
    #[inline(never)]
    pub fn remove(&mut self, place: u64) -> Option<u64> {
        if let Some(m) = self.big.as_mut() {
            return m.remove(&place);
        }
        let n = usize::from(self.n);
        let at = self.small.iter().take(n).position(|e| e.0 == place)?;
        let id = self.small.get(at).map(|e| e.1);
        for i in at..n.saturating_sub(1) {
            if let Some(next) = self.small.get(i.saturating_add(1)).copied() {
                if let Some(slot) = self.small.get_mut(i) {
                    *slot = next;
                }
            }
        }
        self.n = self.n.saturating_sub(1);
        id
    }

    /// Put `id` in the seat at `place` (the child that stands where another stood: a hidden node over its source, a merged child in its hidden node's place).
    /// `false`: no child is at `place`.
    #[inline(never)]
    pub fn replace(&mut self, place: u64, id: u64) -> bool {
        if let Some(m) = self.big.as_mut() {
            return m.get_mut(&place).map(|v| *v = id).is_some();
        }
        let n = usize::from(self.n);
        self.small
            .iter_mut()
            .take(n)
            .find(|e| e.0 == place)
            .map(|e| e.1 = id)
            .is_some()
    }

    /// The child at `place`.
    #[inline(never)]
    pub fn get(&self, place: u64) -> Option<u64> {
        if let Some(m) = &self.big {
            return m.get(&place).copied();
        }
        self.small
            .iter()
            .take(usize::from(self.n))
            .find(|e| e.0 == place)
            .map(|e| e.1)
    }

    /// The first child, `(place, id)`.
    #[inline(never)]
    pub fn first(&self) -> Option<(u64, u64)> {
        if let Some(m) = &self.big {
            return m.first_key_value().map(|(&p, &i)| (p, i));
        }
        (self.n > 0).then(|| self.small.first().copied()).flatten()
    }

    /// The first child whose place is at least `place` (`strict`: greater than it): one search.
    #[inline(never)]
    pub fn from(&self, place: u64, strict: bool) -> Option<(u64, u64)> {
        use core::ops::Bound::{Excluded, Included, Unbounded};
        if let Some(m) = &self.big {
            let lo = if strict {
                Excluded(place)
            } else {
                Included(place)
            };
            return m.range((lo, Unbounded)).next().map(|(&p, &i)| (p, i));
        }
        self.small
            .iter()
            .take(usize::from(self.n))
            .find(|e| if strict { e.0 > place } else { e.0 >= place })
            .copied()
    }

    /// The children in place order, `(place, id)`, until `f` breaks: `Some` of what it broke with. **Walks every child it is given**: for the places that
    /// look at them all (an audit, a takeover's look at its siblings); a walk of a subtree uses `first` and `from`. (A frame of its own: KT13.)
    #[inline(never)]
    pub fn try_each<B>(
        &self,
        mut f: impl FnMut(u64, u64) -> core::ops::ControlFlow<B>,
    ) -> Option<B> {
        if let Some(m) = &self.big {
            for (&p, &i) in m.iter() {
                if let core::ops::ControlFlow::Break(b) = f(p, i) {
                    return Some(b);
                }
            }
            return None;
        }
        for &(p, i) in self.small.iter().take(usize::from(self.n)) {
            if let core::ops::ControlFlow::Break(b) = f(p, i) {
                return Some(b);
            }
        }
        None
    }

    /// The children in place order, `(place, id)`, in a `Vec` (tests: it allocates).
    #[doc(hidden)]
    pub fn to_vec(&self) -> alloc::vec::Vec<(u64, u64)> {
        let mut v = alloc::vec::Vec::new();
        let _ = self.try_each(|p, i| {
            v.push((p, i));
            core::ops::ControlFlow::<()>::Continue(())
        });
        v
    }
}
