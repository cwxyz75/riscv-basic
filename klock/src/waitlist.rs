//! The waiters whose nodes live on their own stacks, in two shapes. A pager's waiters (OMM1, AVR1: [`kcore::pager::WaitNode`]) are an **intrusive index**
//! ([`WaitIndex`]: a balanced tree of page entries with a ring of waiters each and a list of unsent requests, headed by a [`kcore::pager::PagerIndex`] in the
//! pager object's body under its `OBJ`; the rules are `kcore::pager`'s, which run over it through [`kcore::pager::Waiters`]). A walk's fence sleepers (OMM2:
//! [`kcore::fence::FenceSleeper`], headed in the fenced VMO's family under its `VMO`; the rules are `kcore::fence`'s, through
//! [`kcore::fence::Sleepers`]) are an **intrusive, doubly linked list** ([`WaitList`]) headed by a [`kcore::pager::WaitHead`]. Linking, unlinking and ending
//! allocate nothing and cost what they touch. The pointers (and so the `unsafe`) are here.
//!
//! **The contract** ([`WaitList::new`]): the caller holds the lock that guards the head (it has `&mut` to it), and every node linked through the head is
//! alive and stays in place until it is unlinked: a waiter unlinks its node, or sees it unlinked by an ender (its result or its woken mark set, the
//! ender's last touch), before its frame goes. Each node's drop checks the first half (a node dropped while linked stops the kernel). One head holds
//! nodes of one kind only (the list's type says which).
//!
//! The model checks are `tests/waitlist.rs` (loom; and Miri on the host: a node freed as soon as its owner sees its result).
use core::marker::PhantomData;
use core::ptr::NonNull;
use kcore::fence::{FenceSleeper, Sleepers};
use kcore::pager::{Field, ListNode, PagerIndex, WaitHead, WaitNode, Waiters};
use kcore::sched::Tid;

/// A list of nodes of kind `N` over its head, for one hold of the lock that guards the head.
pub struct WaitList<'h, N: ListNode> {
    head: &'h mut WaitHead,
    kind: PhantomData<fn(&N)>,
}

/// A node's name in the list: its address.
pub type NodeRef<N> = NonNull<N>;

impl<'h, N: ListNode> WaitList<'h, N> {
    /// The list headed by `head`.
    ///
    /// # Safety
    /// The caller holds the lock that guards `head` for as long as the list lives, and every node linked through `head` (now, or by this list) is alive
    /// and in place until it is unlinked under that lock (the module's contract).
    pub unsafe fn new(head: &'h mut WaitHead) -> WaitList<'h, N> {
        WaitList {
            head,
            kind: PhantomData,
        }
    }

    /// The name of `node` (to link it, or to find it).
    pub fn id_of(node: &N) -> NodeRef<N> {
        NonNull::from(node)
    }

    fn at(&self, id: NodeRef<N>) -> &N {
        // SAFETY: every id given to the list is a linked node (or the one being linked or just unlinked under this same hold), alive by `new`'s contract.
        unsafe { id.as_ref() }
    }

    fn from_addr(a: usize) -> Option<NodeRef<N>> {
        // (the address was exposed by `push_back`, which turned the node's pointer into the head's or a neighbour's word)
        NonNull::new(core::ptr::with_exposed_provenance_mut::<N>(a))
    }

    /// The oldest node.
    pub fn head_node(&self) -> Option<NodeRef<N>> {
        Self::from_addr(self.head.first)
    }

    /// The node after `id`.
    pub fn after(&self, id: NodeRef<N>) -> Option<NodeRef<N>> {
        Self::from_addr(self.at(id).next())
    }

    /// The node `id`.
    pub fn node_at(&self, id: NodeRef<N>) -> &N {
        self.at(id)
    }

    /// Is `node` on this list (a walk: the owner's check before it unlinks itself)?
    pub fn contains(&self, node: &N) -> bool {
        let want = Self::id_of(node);
        let mut cur = self.head_node();
        while let Some(id) = cur {
            if id == want {
                return true;
            }
            cur = self.after(id);
        }
        false
    }

    /// Link `id` (on no list) as the newest.
    pub fn link_back(&mut self, id: NodeRef<N>) {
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

    /// Link `id` (on no list) as the first, touching only the head's first word (a list whose head keeps no last node: OMM2's fence sleepers, whose
    /// order does not matter and whose head is one word of the family's cell). Such a list is linked only by this, never by `link_back`.
    pub fn link_front(&mut self, id: NodeRef<N>) {
        let a = id.as_ptr().expose_provenance();
        let first = self.head.first;
        {
            let n = self.at(id);
            debug_assert!(!n.is_linked(), "a node linked twice");
            n.set_prev(0);
            n.set_next(first);
            n.set_linked(true);
        }
        if let Some(f) = Self::from_addr(first) {
            self.at(f).set_prev(a);
        }
        self.head.first = a;
    }

    /// Unlink `id` (linked on this list).
    pub fn unlink_node(&mut self, id: NodeRef<N>) {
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
}

/// A pager's index of waiters over its head, for one hold of the pager's `OBJ`. A node is named by its address (`usize`, exposed provenance: the head's and
/// the neighbours' words hold addresses).
pub struct WaitIndex<'h> {
    head: &'h mut PagerIndex,
}

impl<'h> WaitIndex<'h> {
    /// The index headed by `head`.
    ///
    /// # Safety
    /// The caller holds the lock that guards `head` for as long as the index lives, and every node linked through `head` (now, or by this index) is alive
    /// and in place until it is unlinked under that lock (the module's contract).
    pub unsafe fn new(head: &'h mut PagerIndex) -> WaitIndex<'h> {
        WaitIndex { head }
    }

    /// The name of `node` (to link it, or to find it): its address, with its provenance exposed for the words that will hold it.
    pub fn id_of(node: &WaitNode) -> usize {
        core::ptr::from_ref(node).expose_provenance()
    }

    fn at(&self, id: usize) -> &WaitNode {
        // SAFETY: every id given to the index is a linked node (or the one being linked or just unlinked under this same hold), alive by `new`'s contract;
        // its address was exposed by `id_of`.
        unsafe { &*core::ptr::with_exposed_provenance::<WaitNode>(id) }
    }

    /// Unlink `node` if it is linked (the owner's leave: false when an ender took it off already).
    pub fn remove_own(&mut self, node: &WaitNode) -> bool {
        if !node.is_linked() {
            return false;
        }
        kcore::pager::cancel(self, Self::id_of(node));
        true
    }
}

impl Waiters for WaitIndex<'_> {
    fn head(&self) -> &PagerIndex {
        self.head
    }

    fn head_mut(&mut self) -> &mut PagerIndex {
        self.head
    }

    fn get(&self, id: usize, f: Field) -> usize {
        self.at(id).word(f)
    }

    fn set(&mut self, id: usize, f: Field, v: usize) {
        self.at(id).set_word(f, v);
    }

    fn info(&self, id: usize) -> (Tid, kcore::aspace::VmoRef, u64) {
        let n = self.at(id);
        let (v, p) = n.key();
        (n.tid(), v, p)
    }

    fn prio(&self, id: usize) -> u8 {
        self.at(id).prio()
    }

    fn mark_linked(&mut self, id: usize, on: bool) {
        self.at(id).set_linked(on);
    }

    fn end(&mut self, id: usize, result: u32) {
        // (the last touch: the owner may free the node as soon as it reads this)
        self.at(id).set_result(result);
    }
}

impl Sleepers for WaitList<'_, FenceSleeper> {
    type Id = NodeRef<FenceSleeper>;

    fn first(&self) -> Option<Self::Id> {
        self.head_node()
    }

    fn next(&self, id: Self::Id) -> Option<Self::Id> {
        self.after(id)
    }

    fn sleeper(&self, id: Self::Id) -> (Tid, kcore::aspace::VmoRef) {
        let n = self.at(id);
        (n.tid(), n.vmo())
    }

    fn link(&mut self, id: Self::Id) {
        // (at the front: the family's cell keeps only the first node's address)
        self.link_front(id);
    }

    fn unlink(&mut self, id: Self::Id) {
        self.unlink_node(id);
    }

    fn wake(&mut self, id: Self::Id) {
        // (the last touch: the sleeper may free the node as soon as it reads this)
        self.at(id).set_woken();
    }

    fn lent(&self, id: Self::Id) -> bool {
        self.at(id).lent()
    }

    fn set_lent(&mut self, id: Self::Id, on: bool) {
        self.at(id).set_lent(on);
    }
}

/// Run `f` over the index headed by `head`, for the host tests' worlds only (`host-cell`, which the kernel never turns on): the tests hold their nodes in
/// boxes they keep until each is unlinked, and run one thread of control over the head they own (`&mut`), which is `new`'s contract.
#[cfg(feature = "host-cell")]
pub fn with_index_host<R>(head: &mut PagerIndex, f: impl FnOnce(&mut WaitIndex<'_>) -> R) -> R {
    // SAFETY: host tests only (see above): the caller owns the head and keeps every node it links alive until it is unlinked.
    let mut l = unsafe { WaitIndex::new(head) };
    f(&mut l)
}
