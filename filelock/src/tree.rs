//! An interval index: a treap ordered by `(start, id)` whose nodes also keep the largest `end` below them, so that the nodes that overlap a range are found in
//! time that follows their number (and `log n`), not the size of the tree. Nodes live in one `FVec` arena: an insert takes a slot (a free one first) and a
//! removal gives it back, so once [`Tree::fit`] has made room for the entries a caller has promised, nothing here allocates.
//!
//! The priorities come from a private generator whose seed the server sets from something a client cannot know (`Locks::seed`) and that every tree of a table
//! advances, so the keys a user picks cannot shape the tree; the recursion below is as deep as the tree is high (`log n` for random priorities). Each node also
//! keeps the smallest id below it, so that a walk can be asked for the entries *made before* some id without visiting the rest.

use falloc::{FVec, NoMemory};

const NIL: u32 = u32::MAX;

#[derive(Clone, Copy)]
struct Node {
    start: u64,
    id: u64,
    end: u64,
    max_end: u64,
    min_id: u64,
    prio: u32,
    l: u32,
    r: u32,
}

/// The interval index. `start..end` are the ranges (`end` is exclusive), `id` tells equal starts apart.
pub struct Tree {
    nodes: FVec<Node>,
    /// The head of the free list (linked through `l`).
    free: u32,
    root: u32,
    seed: u32,
}

impl Default for Tree {
    fn default() -> Tree {
        Tree::new()
    }
}

impl Tree {
    pub const fn new() -> Tree {
        Tree::with_seed(0x9e37_79b9)
    }

    /// A tree whose priorities start from `seed` (any value: zero is made nonzero).
    pub const fn with_seed(seed: u32) -> Tree {
        Tree {
            nodes: FVec::new(),
            free: NIL,
            root: NIL,
            seed: if seed == 0 { 0x9e37_79b9 } else { seed },
        }
    }

    /// Make room for `entries` live entries at once: after this, inserts and removals that keep the count within `entries` allocate nothing.
    pub fn fit(&mut self, entries: usize) -> Result<(), NoMemory> {
        if self.nodes.capacity() < entries {
            self.nodes
                .try_reserve(entries.saturating_sub(self.nodes.len()))?;
        }
        Ok(())
    }

    fn rand(&mut self) -> u32 {
        let mut x = self.seed;
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        self.seed = x;
        x
    }

    fn key(&self, t: u32) -> (u64, u64) {
        let n = &self.nodes[t as usize];
        (n.start, n.id)
    }

    fn pull(&mut self, t: u32) {
        let (l, r) = (self.nodes[t as usize].l, self.nodes[t as usize].r);
        let mut m = self.nodes[t as usize].end;
        let mut lo = self.nodes[t as usize].id;
        if l != NIL {
            m = m.max(self.nodes[l as usize].max_end);
            lo = lo.min(self.nodes[l as usize].min_id);
        }
        if r != NIL {
            m = m.max(self.nodes[r as usize].max_end);
            lo = lo.min(self.nodes[r as usize].min_id);
        }
        self.nodes[t as usize].max_end = m;
        self.nodes[t as usize].min_id = lo;
    }

    /// The nodes with keys below `key` and the rest.
    fn split(&mut self, t: u32, key: (u64, u64)) -> (u32, u32) {
        if t == NIL {
            return (NIL, NIL);
        }
        if self.key(t) < key {
            let r = self.nodes[t as usize].r;
            let (a, b) = self.split(r, key);
            self.nodes[t as usize].r = a;
            self.pull(t);
            (t, b)
        } else {
            let l = self.nodes[t as usize].l;
            let (a, b) = self.split(l, key);
            self.nodes[t as usize].l = b;
            self.pull(t);
            (a, t)
        }
    }

    fn merge(&mut self, a: u32, b: u32) -> u32 {
        if a == NIL {
            return b;
        }
        if b == NIL {
            return a;
        }
        if self.nodes[a as usize].prio > self.nodes[b as usize].prio {
            let r = self.nodes[a as usize].r;
            let m = self.merge(r, b);
            self.nodes[a as usize].r = m;
            self.pull(a);
            a
        } else {
            let l = self.nodes[b as usize].l;
            let m = self.merge(a, l);
            self.nodes[b as usize].l = m;
            self.pull(b);
            b
        }
    }

    /// Add `start..end` under `id`. The key must not be in the tree. `Err` only when no room was made first ([`Tree::fit`]).
    pub fn insert(&mut self, start: u64, id: u64, end: u64) -> Result<(), NoMemory> {
        debug_assert!(start < end);
        let prio = self.rand();
        let node = Node {
            start,
            id,
            end,
            max_end: end,
            min_id: id,
            prio,
            l: NIL,
            r: NIL,
        };
        let slot = if self.free != NIL {
            let s = self.free;
            self.free = self.nodes[s as usize].l;
            self.nodes[s as usize] = node;
            s
        } else {
            let s = u32::try_from(self.nodes.len()).map_err(|_| NoMemory)?;
            if s == NIL {
                return Err(NoMemory);
            }
            self.nodes.try_push(node)?;
            s
        };
        let (a, b) = self.split(self.root, (start, id));
        let m = self.merge(a, slot);
        self.root = self.merge(m, b);
        Ok(())
    }

    fn erase(&mut self, t: u32, key: (u64, u64), found: &mut bool) -> u32 {
        if t == NIL {
            return NIL;
        }
        let k = self.key(t);
        if key < k {
            let l = self.nodes[t as usize].l;
            let n = self.erase(l, key, found);
            self.nodes[t as usize].l = n;
        } else if key > k {
            let r = self.nodes[t as usize].r;
            let n = self.erase(r, key, found);
            self.nodes[t as usize].r = n;
        } else {
            *found = true;
            let (l, r) = (self.nodes[t as usize].l, self.nodes[t as usize].r);
            let m = self.merge(l, r);
            self.nodes[t as usize].l = self.free;
            self.free = t;
            return m;
        }
        self.pull(t);
        t
    }

    /// Take `(start, id)` out; whether it was there.
    pub fn remove(&mut self, start: u64, id: u64) -> bool {
        let mut found = false;
        self.root = self.erase(self.root, (start, id), &mut found);
        found
    }

    fn walk(
        &self,
        t: u32,
        s: u64,
        e: u64,
        before: u64,
        f: &mut dyn FnMut(u64, u64, u64) -> bool,
    ) -> bool {
        if t == NIL {
            return true;
        }
        let n = &self.nodes[t as usize];
        if n.max_end <= s || n.min_id >= before {
            return true;
        }
        if !self.walk(n.l, s, e, before, f) {
            return false;
        }
        if n.start >= e {
            // (every node to the right starts at or after this one)
            return true;
        }
        if n.end > s && n.id < before && !f(n.start, n.id, n.end) {
            return false;
        }
        self.walk(n.r, s, e, before, f)
    }

    /// Call `f(start, id, end)` for the entries that overlap `s..e`, in key order, until it says `false`. Returns whether the walk ran to its end.
    pub fn overlapping(&self, s: u64, e: u64, f: &mut dyn FnMut(u64, u64, u64) -> bool) -> bool {
        self.walk(self.root, s, e, u64::MAX, f)
    }

    /// `overlapping`, for the entries whose id is below `before` only (subtrees with none are not visited).
    pub fn overlapping_before(
        &self,
        s: u64,
        e: u64,
        before: u64,
        f: &mut dyn FnMut(u64, u64, u64) -> bool,
    ) -> bool {
        self.walk(self.root, s, e, before, f)
    }
}
