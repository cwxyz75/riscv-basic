//! An ordered map in an arena: an AVL tree whose nodes live in one `Vec`, linked by `u32` indices (LLIM5).
//!
//! The C library cannot allocate where a failure would come too late (after the kernel call that changed the address space), so the
//! tree's growth is a separate, fallible step: [`Tree::reserve`] makes room for `n` more nodes, and [`Tree::insert`] then only takes a free
//! node or fills that room. Nodes that go are kept on a free list threaded through `left`, so a remove followed by an insert never allocates.
//!
//! Every operation is O(log n); the iteration steps ([`Tree::next`], [`Tree::prev`]) follow the parent links and are O(1) amortised. Nothing
//! recurses (the C library runs on small stacks), and the crate stays `forbid(unsafe_code)`.
//!
//! The values must be `Copy` (a freed node keeps its old value; no drop is ever needed) and keys are `Copy + Ord`.
//!
//! Indices (`u32`) returned by the lookups name a node until the next [`Tree::insert`] of a new key or [`Tree::remove`] (a remove may move
//! the content of one node into another).

use alloc::vec::Vec;
use core::cell::Cell;

/// No node.
pub const NIL: u32 = u32::MAX;

#[derive(Clone, Copy)]
struct Node<K, V> {
    key: K,
    val: V,
    left: u32,
    right: u32,
    parent: u32,
    /// 1 for a leaf; 0 marks a free node.
    height: u8,
}

/// The map. See the module documentation.
pub struct Tree<K, V> {
    nodes: Vec<Node<K, V>>,
    /// Head of the free list (through `left`), `NIL` when empty.
    free: u32,
    nfree: usize,
    root: u32,
    len: usize,
    /// Nodes visited by the searches and the steps (the step-count tests read it; one add a node is nothing next to the node's cache miss).
    visits: Cell<u64>,
}

impl<K: Ord + Copy, V: Copy> Default for Tree<K, V> {
    fn default() -> Self {
        Self::new()
    }
}

impl<K: Ord + Copy, V: Copy> Tree<K, V> {
    pub const fn new() -> Self {
        Tree {
            nodes: Vec::new(),
            free: NIL,
            nfree: 0,
            root: NIL,
            len: 0,
            visits: Cell::new(0),
        }
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Room for `n` more inserts without allocating (the free nodes count). `false`: no memory, and nothing changed.
    pub fn reserve(&mut self, n: usize) -> bool {
        self.nodes.try_reserve(n.saturating_sub(self.nfree)).is_ok()
    }

    /// The capacity of the arena (nodes, free ones included): it does not change across inserts that `reserve` made room for.
    pub fn capacity(&self) -> usize {
        self.nodes.capacity()
    }

    /// Nodes visited since the last [`Tree::reset_visits`].
    pub fn visits(&self) -> u64 {
        self.visits.get()
    }

    pub fn reset_visits(&self) {
        self.visits.set(0);
    }

    fn visit(&self) {
        self.visits.set(self.visits.get() + 1);
    }

    fn l(&self, i: u32) -> u32 {
        self.nodes[i as usize].left
    }
    fn r(&self, i: u32) -> u32 {
        self.nodes[i as usize].right
    }
    fn p(&self, i: u32) -> u32 {
        self.nodes[i as usize].parent
    }
    fn h(&self, i: u32) -> u8 {
        if i == NIL {
            0
        } else {
            self.nodes[i as usize].height
        }
    }

    fn update(&mut self, i: u32) {
        let h = 1 + self.h(self.l(i)).max(self.h(self.r(i)));
        self.nodes[i as usize].height = h;
    }

    fn replace_child(&mut self, parent: u32, old: u32, new: u32) {
        if parent == NIL {
            self.root = new;
        } else if self.l(parent) == old {
            self.nodes[parent as usize].left = new;
        } else {
            self.nodes[parent as usize].right = new;
        }
    }

    /// `x`'s right child takes its place; returns it.
    fn rotate_left(&mut self, x: u32) -> u32 {
        let y = self.r(x);
        let yl = self.l(y);
        self.nodes[x as usize].right = yl;
        if yl != NIL {
            self.nodes[yl as usize].parent = x;
        }
        let px = self.p(x);
        self.nodes[y as usize].parent = px;
        self.replace_child(px, x, y);
        self.nodes[y as usize].left = x;
        self.nodes[x as usize].parent = y;
        self.update(x);
        self.update(y);
        y
    }

    /// `x`'s left child takes its place; returns it.
    fn rotate_right(&mut self, x: u32) -> u32 {
        let y = self.l(x);
        let yr = self.r(y);
        self.nodes[x as usize].left = yr;
        if yr != NIL {
            self.nodes[yr as usize].parent = x;
        }
        let px = self.p(x);
        self.nodes[y as usize].parent = px;
        self.replace_child(px, x, y);
        self.nodes[y as usize].right = x;
        self.nodes[x as usize].parent = y;
        self.update(x);
        self.update(y);
        y
    }

    /// Restore the heights and the balance from `i` up to the root, stopping where a node's height is as it was (nothing above can change).
    fn rebalance(&mut self, start: u32) {
        let mut i = start;
        while i != NIL {
            self.visit();
            let old = self.h(i);
            self.update(i);
            let bf = i16::from(self.h(self.l(i))) - i16::from(self.h(self.r(i)));
            let mut top = i;
            if bf > 1 {
                let lc = self.l(i);
                if self.h(self.l(lc)) < self.h(self.r(lc)) {
                    self.rotate_left(lc);
                }
                top = self.rotate_right(i);
            } else if bf < -1 {
                let rc = self.r(i);
                if self.h(self.r(rc)) < self.h(self.l(rc)) {
                    self.rotate_right(rc);
                }
                top = self.rotate_left(i);
            }
            if self.h(top) == old {
                break;
            }
            i = self.p(top);
        }
    }

    fn alloc(&mut self, key: K, val: V) -> u32 {
        let node = Node {
            key,
            val,
            left: NIL,
            right: NIL,
            parent: NIL,
            height: 1,
        };
        if self.free != NIL {
            let i = self.free;
            self.free = self.nodes[i as usize].left;
            self.nfree -= 1;
            self.nodes[i as usize] = node;
            i
        } else {
            // (an insert that `reserve` did not make room for would allocate here: the libc paths all reserve first; this checks that the arena
            // had room left, which a missing reserve usually, but not always, shows)
            debug_assert!(
                self.nodes.len() < self.nodes.capacity(),
                "insert past what `reserve` made room for"
            );
            self.nodes.push(node);
            (self.nodes.len() - 1) as u32
        }
    }

    /// Put `val` at `key`; the value it replaced, if the key was there. Needs a node of the room `reserve` made (a new key).
    pub fn insert(&mut self, key: K, val: V) -> Option<V> {
        self.insert_with(key, val, |_, new| new)
    }

    /// Like [`Tree::insert`], but a key that is there gets `merge(old, val)` (one search either way); the value it replaced is returned.
    pub fn insert_with(&mut self, key: K, val: V, merge: impl FnOnce(V, V) -> V) -> Option<V> {
        let mut parent = NIL;
        let mut cur = self.root;
        let mut go_left = false;
        while cur != NIL {
            self.visit();
            let n = &mut self.nodes[cur as usize];
            match key.cmp(&n.key) {
                core::cmp::Ordering::Equal => {
                    let old = n.val;
                    n.val = merge(old, val);
                    return Some(old);
                }
                core::cmp::Ordering::Less => {
                    parent = cur;
                    go_left = true;
                    cur = n.left;
                }
                core::cmp::Ordering::Greater => {
                    parent = cur;
                    go_left = false;
                    cur = n.right;
                }
            }
        }
        let i = self.alloc(key, val);
        self.nodes[i as usize].parent = parent;
        if parent == NIL {
            self.root = i;
        } else if go_left {
            self.nodes[parent as usize].left = i;
        } else {
            self.nodes[parent as usize].right = i;
        }
        self.len += 1;
        self.rebalance(parent);
        None
    }

    /// The node holding `key`.
    pub fn find(&self, key: &K) -> Option<u32> {
        let mut cur = self.root;
        while cur != NIL {
            self.visit();
            let n = &self.nodes[cur as usize];
            match key.cmp(&n.key) {
                core::cmp::Ordering::Equal => return Some(cur),
                core::cmp::Ordering::Less => cur = n.left,
                core::cmp::Ordering::Greater => cur = n.right,
            }
        }
        None
    }

    /// The node with the greatest key at or below `key`.
    pub fn floor_idx(&self, key: &K) -> Option<u32> {
        let mut cur = self.root;
        let mut best = NIL;
        while cur != NIL {
            self.visit();
            let n = &self.nodes[cur as usize];
            if n.key <= *key {
                best = cur;
                cur = n.right;
            } else {
                cur = n.left;
            }
        }
        (best != NIL).then_some(best)
    }

    /// The node with the least key at or above `key`.
    pub fn ceil_idx(&self, key: &K) -> Option<u32> {
        let mut cur = self.root;
        let mut best = NIL;
        while cur != NIL {
            self.visit();
            let n = &self.nodes[cur as usize];
            if n.key >= *key {
                best = cur;
                cur = n.left;
            } else {
                cur = n.right;
            }
        }
        (best != NIL).then_some(best)
    }

    pub fn get(&self, key: &K) -> Option<&V> {
        self.find(key).map(|i| &self.nodes[i as usize].val)
    }

    pub fn get_mut(&mut self, key: &K) -> Option<&mut V> {
        self.find(key).map(|i| &mut self.nodes[i as usize].val)
    }

    /// The greatest key at or below `key` and its value.
    pub fn floor(&self, key: &K) -> Option<(K, &V)> {
        self.floor_idx(key).map(|i| self.entry(i))
    }

    pub fn key_at(&self, i: u32) -> K {
        self.nodes[i as usize].key
    }

    pub fn val_at(&self, i: u32) -> &V {
        &self.nodes[i as usize].val
    }

    pub fn val_at_mut(&mut self, i: u32) -> &mut V {
        &mut self.nodes[i as usize].val
    }

    fn entry(&self, i: u32) -> (K, &V) {
        let n = &self.nodes[i as usize];
        (n.key, &n.val)
    }

    /// The node with the least key.
    pub fn first(&self) -> Option<u32> {
        if self.root == NIL {
            return None;
        }
        Some(self.leftmost(self.root))
    }

    /// The node with the greatest key.
    pub fn last(&self) -> Option<u32> {
        let mut cur = self.root;
        if cur == NIL {
            return None;
        }
        loop {
            self.visit();
            let r = self.r(cur);
            if r == NIL {
                return Some(cur);
            }
            cur = r;
        }
    }

    fn leftmost(&self, mut cur: u32) -> u32 {
        loop {
            self.visit();
            let l = self.l(cur);
            if l == NIL {
                return cur;
            }
            cur = l;
        }
    }

    /// The node after `i` in key order.
    pub fn next(&self, i: u32) -> Option<u32> {
        let r = self.r(i);
        if r != NIL {
            return Some(self.leftmost(r));
        }
        let mut cur = i;
        loop {
            self.visit();
            let p = self.p(cur);
            if p == NIL {
                return None;
            }
            if self.l(p) == cur {
                return Some(p);
            }
            cur = p;
        }
    }

    /// The node before `i` in key order.
    pub fn prev(&self, i: u32) -> Option<u32> {
        let l = self.l(i);
        if l != NIL {
            let mut cur = l;
            loop {
                self.visit();
                let r = self.r(cur);
                if r == NIL {
                    return Some(cur);
                }
                cur = r;
            }
        }
        let mut cur = i;
        loop {
            self.visit();
            let p = self.p(cur);
            if p == NIL {
                return None;
            }
            if self.r(p) == cur {
                return Some(p);
            }
            cur = p;
        }
    }

    /// Take the node `i` out; its value. (The content of another node may move into `i`: indices held across this are stale.)
    pub fn remove_at(&mut self, i: u32) -> V {
        let val = self.nodes[i as usize].val;
        let mut gone = i;
        if self.l(i) != NIL && self.r(i) != NIL {
            // two children: the next key's content takes this node's place, and that node (which has no left child) goes
            let s = self.leftmost(self.r(i));
            let (k, v) = (self.nodes[s as usize].key, self.nodes[s as usize].val);
            self.nodes[i as usize].key = k;
            self.nodes[i as usize].val = v;
            gone = s;
        }
        let child = if self.l(gone) != NIL {
            self.l(gone)
        } else {
            self.r(gone)
        };
        let parent = self.p(gone);
        if child != NIL {
            self.nodes[child as usize].parent = parent;
        }
        self.replace_child(parent, gone, child);
        let n = &mut self.nodes[gone as usize];
        n.height = 0;
        n.left = self.free;
        n.right = NIL;
        n.parent = NIL;
        self.free = gone;
        self.nfree += 1;
        self.len -= 1;
        self.rebalance(parent);
        val
    }

    /// Take `key` out; its value.
    pub fn remove(&mut self, key: &K) -> Option<V> {
        let i = self.find(key)?;
        Some(self.remove_at(i))
    }

    /// The entries in key order.
    pub fn iter(&self) -> Iter<'_, K, V> {
        Iter {
            tree: self,
            cur: self.first().unwrap_or(NIL),
        }
    }

    /// The values, mutably, in **arena order** (not key order). The keys cannot be changed.
    pub fn iter_mut(&mut self) -> impl Iterator<Item = &mut V> {
        self.nodes
            .iter_mut()
            .filter(|n| n.height != 0)
            .map(|n| &mut n.val)
    }

    /// Check every structural invariant (the tests call it after each step): order, parent links, heights, balance, the counts and the free
    /// list. Panics on a violation.
    pub fn check(&self) {
        let mut count = 0usize;
        if self.root != NIL {
            assert_eq!(self.p(self.root), NIL, "root has a parent");
        }
        // an in-order walk checks the order and each node
        let mut prev: Option<K> = None;
        let mut cur = self.first();
        while let Some(i) = cur {
            let n = &self.nodes[i as usize];
            if let Some(pk) = prev {
                assert!(pk < n.key, "keys out of order");
            }
            prev = Some(n.key);
            count += 1;
            assert!(n.height != 0, "a free node is linked");
            assert_eq!(n.height, 1 + self.h(n.left).max(self.h(n.right)), "height");
            let bf = i16::from(self.h(n.left)) - i16::from(self.h(n.right));
            assert!((-1..=1).contains(&bf), "unbalanced");
            for c in [n.left, n.right] {
                if c != NIL {
                    assert_eq!(self.p(c), i, "parent link");
                }
            }
            cur = self.next(i);
        }
        assert_eq!(count, self.len, "len");
        // prev walks the same nodes backwards
        let mut back = 0usize;
        let mut cur = self.last();
        while let Some(i) = cur {
            back += 1;
            cur = self.prev(i);
        }
        assert_eq!(back, self.len, "prev walk");
        // the free list
        let mut f = 0usize;
        let mut cur = self.free;
        while cur != NIL {
            assert_eq!(self.nodes[cur as usize].height, 0, "a live node is free");
            f += 1;
            cur = self.nodes[cur as usize].left;
        }
        assert_eq!(f, self.nfree, "free count");
        assert_eq!(self.len + self.nfree, self.nodes.len(), "arena accounting");
    }
}

/// See [`Tree::iter`].
pub struct Iter<'a, K, V> {
    tree: &'a Tree<K, V>,
    cur: u32,
}

impl<'a, K: Ord + Copy, V: Copy> Iterator for Iter<'a, K, V> {
    type Item = (K, &'a V);
    fn next(&mut self) -> Option<Self::Item> {
        if self.cur == NIL {
            return None;
        }
        let i = self.cur;
        self.cur = self.tree.next(i).unwrap_or(NIL);
        Some(self.tree.entry(i))
    }
}
