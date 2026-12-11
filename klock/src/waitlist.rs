//! The list of a pager's waiters (OMM1): an **intrusive, doubly linked FIFO of nodes that live on the waiters' own stacks**
//! ([`kcore::pager::WaitNode`]), headed in the pager object's body ([`kcore::pager::WaitHead`]) and touched only under that object's `OBJ`. Linking,
//! unlinking and ending allocate nothing and cost what they touch. The pointers (and so the `unsafe`) are here; the rules they follow are
//! `kcore::pager`'s, which run over this list through [`kcore::pager::Waiters`].
//!
//! **The contract** ([`WaitList::new`]): the caller holds the lock that guards the head (it has `&mut` to it), and every node linked through the head is
//! alive and stays in place until it is unlinked: a waiter unlinks its node, or sees it unlinked by an ender (its result set, the ender's last touch),
//! before its frame goes. `WaitNode`'s drop checks the first half (a node dropped while linked stops the kernel).
//!
//! The model checks are `tests/waitlist.rs` (loom; and Miri on the host: a node freed as soon as its owner sees its result).
use core::ptr::NonNull;
use kcore::pager::{WaitHead, WaitNode, Waiters};
use kcore::sched::Tid;

/// A pager's list, over its head, for one hold of the pager's lock.
pub struct WaitList<'h> {
    head: &'h mut WaitHead,
}

/// A node's name in the list: its address.
pub type NodeRef = NonNull<WaitNode>;

impl<'h> WaitList<'h> {
    /// The list headed by `head`.
    ///
    /// # Safety
    /// The caller holds the lock that guards `head` for as long as the list lives, and every node linked through `head` (now, or by this list) is alive
    /// and in place until it is unlinked under that lock (the module's contract).
    pub unsafe fn new(head: &'h mut WaitHead) -> WaitList<'h> {
        WaitList { head }
    }

    /// The name of `node` (to link it, or to find it).
    pub fn id_of(node: &WaitNode) -> NodeRef {
        NonNull::from(node)
    }

    fn at(&self, id: NodeRef) -> &WaitNode {
        // SAFETY: every id given to the list is a linked node (or the one being linked or just unlinked under this same hold), alive by `new`'s contract.
        unsafe { id.as_ref() }
    }

    fn from_addr(a: usize) -> Option<NodeRef> {
        // (the address was exposed by `push_back`, which turned the node's pointer into the head's or a neighbour's word)
        NonNull::new(core::ptr::with_exposed_provenance_mut::<WaitNode>(a))
    }

    /// Is `node` on this list (a walk: the owner's check before it unlinks itself)?
    pub fn contains(&self, node: &WaitNode) -> bool {
        let want = Self::id_of(node);
        let mut cur = self.first();
        while let Some(id) = cur {
            if id == want {
                return true;
            }
            cur = self.next(id);
        }
        false
    }

    /// Unlink `node` if it is on this list (the owner's leave: false when an ender took it off already).
    pub fn remove_own(&mut self, node: &WaitNode) -> bool {
        if !node.is_linked() || !self.contains(node) {
            return false;
        }
        kcore::pager::cancel(self, Self::id_of(node));
        true
    }
}

impl Waiters for WaitList<'_> {
    type Id = NodeRef;

    fn first(&self) -> Option<NodeRef> {
        Self::from_addr(self.head.first)
    }

    fn next(&self, id: NodeRef) -> Option<NodeRef> {
        Self::from_addr(self.at(id).next())
    }

    fn node(&self, id: NodeRef) -> (Tid, u64, u64) {
        let n = self.at(id);
        let (v, p) = n.key();
        (n.tid(), v, p)
    }

    fn req(&self, id: NodeRef) -> u8 {
        self.at(id).req()
    }

    fn set_req(&mut self, id: NodeRef, r: u8) {
        self.at(id).set_req(r);
    }

    fn push_back(&mut self, id: NodeRef) {
        let a = id.as_ptr().expose_provenance();
        let last = self.head.last;
        {
            let n = self.at(id);
            debug_assert!(!n.is_linked(), "a node linked twice");
            n.set_prev(last);
            n.set_next(0);
            n.set_linked(true);
        }
        match Self::from_addr(last) {
            Some(l) => self.at(l).set_next(a),
            None => self.head.first = a,
        }
        self.head.last = a;
    }

    fn unlink(&mut self, id: NodeRef) {
        let (prev, next) = {
            let n = self.at(id);
            (n.prev(), n.next())
        };
        match Self::from_addr(prev) {
            Some(p) => self.at(p).set_next(next),
            None => self.head.first = next,
        }
        match Self::from_addr(next) {
            Some(x) => self.at(x).set_prev(prev),
            None => self.head.last = prev,
        }
        let n = self.at(id);
        n.set_prev(0);
        n.set_next(0);
        n.set_linked(false);
    }

    fn end(&mut self, id: NodeRef, result: u32) {
        // (the last touch: the owner may free the node as soon as it reads this)
        self.at(id).set_result(result);
    }

    fn claimed(&self) -> bool {
        self.head.claimed
    }

    fn set_claimed(&mut self, on: bool) {
        self.head.claimed = on;
    }
}

/// Run `f` over the list headed by `head`, for the host tests' worlds only (`host-cell`, which the kernel never turns on): the tests hold their nodes in
/// boxes they keep until each is unlinked, and run one thread of control over the head they own (`&mut`), which is `new`'s contract.
#[cfg(feature = "host-cell")]
pub fn with_list_host<R>(head: &mut WaitHead, f: impl FnOnce(&mut WaitList<'_>) -> R) -> R {
    // SAFETY: host tests only (see above): the caller owns the head and keeps every node it links alive until it is unlinked.
    let mut l = unsafe { WaitList::new(head) };
    f(&mut l)
}
