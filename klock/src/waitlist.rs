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
use kcore::dirty::{DQueue, DirtyWaiter};
use kcore::fence::{FenceSleeper, Sleepers};
use kcore::hold::{HoldWaiter, Queue};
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

    /// Link `id` (on no list) as the first, in a list that keeps its last node too (`link_back` and this are both used: the dirty waiters of STR6).
    pub fn link_first(&mut self, id: NodeRef<N>) {
        let a = id.as_ptr().expose_provenance();
        let first = self.head.first;
        {
            let n = self.at(id);
            debug_assert!(!n.is_linked(), "a node linked twice");
            n.set_prev(0);
            n.set_next(first);
            n.set_linked(true);
        }
        match Self::from_addr(first) {
            Some(f) => self.at(f).set_prev(a),
            None => self.head.last = a,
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

/// The waiters of a hold (STR1, `kcore::hold`): an ordered list, linked at the back, the first taken off at a hand-over. The head's two words are the hold's own (`HoldRec::head`), under the
/// lock the hold names (the family's `VMO` for a file's append hold and a stream's seek hold).
impl Queue for WaitList<'_, HoldWaiter> {
    type Id = NodeRef<HoldWaiter>;

    fn first(&self) -> Option<Self::Id> {
        self.head_node()
    }

    fn who(&self, id: Self::Id) -> (Tid, u8) {
        let n = self.at(id);
        (n.tid(), n.prio())
    }

    fn link_back(&mut self, id: Self::Id) {
        WaitList::link_back(self, id);
    }

    fn unlink(&mut self, id: Self::Id) {
        self.unlink_node(id);
    }

    fn grant(&mut self, id: Self::Id) {
        // (the last touch: the waiter may free the node as soon as it reads this)
        self.at(id).set_granted();
    }

    fn abolish(&mut self, id: Self::Id) {
        self.at(id).set_gone();
    }
}

/// The writers waiting at a job's level (STR6, `kcore::dirty`): first come first served, a writer woken that finds the room taken relinked at the front. The head is the job's own
/// (`JobBody::dirty_waiters`), under the job's lock.
impl DQueue for WaitList<'_, DirtyWaiter> {
    type Id = NodeRef<DirtyWaiter>;

    fn first(&self) -> Option<Self::Id> {
        self.head_node()
    }

    fn who(&self, id: Self::Id) -> Tid {
        self.at(id).tid()
    }

    fn link_back(&mut self, id: Self::Id) {
        WaitList::link_back(self, id);
    }

    fn link_front(&mut self, id: Self::Id) {
        self.link_first(id);
    }

    fn unlink(&mut self, id: Self::Id) {
        self.unlink_node(id);
    }

    fn linked(&self, id: Self::Id) -> bool {
        self.at(id).is_linked()
    }

    fn mark_woken(&mut self, id: Self::Id) {
        // (the last touch: the waiter may free the node as soon as it reads this)
        self.at(id).set_woken();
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
        #[cfg(feature = "count-visits")]
        INDEX_VISITS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        self.at(id).word(f)
    }

    fn set(&mut self, id: usize, f: Field, v: usize) {
        #[cfg(feature = "count-visits")]
        INDEX_VISITS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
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

    fn req(&self, id: usize) -> usize {
        self.at(id).req()
    }

    fn run(&self, id: usize) -> u32 {
        self.at(id).run()
    }

    fn mark_linked(&mut self, id: usize, on: bool) {
        self.at(id).set_linked(on);
    }

    fn end(&mut self, id: usize, result: u32) {
        // (the last touch of a thread's node: the owner may free it as soon as it reads this; a request's word moves to STEPPING: its record is the ender's)
        self.at(id).end(result);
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

/// The index's field reads and writes since the process began (feature `count-visits`, the host tests): a step count is the difference of two readings.
#[cfg(feature = "count-visits")]
pub static INDEX_VISITS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// The read request at `addr` (AVR2): the address a node's `req` word and an ender's `Woken` carry (`ReadReq::addr`, exposed provenance), the same names the index
/// keeps for its nodes. The records are heap cells that never move; each is freed once ([`free_req`]), by whoever its state word (INVARIANTS AR1) named the owner,
/// and a holder of an address uses it only while the word makes it the owner or while the request's object holds the record, as the callers in `ksys::aread` do.
pub fn req_at<'a>(addr: usize) -> &'a kcore::aread::ReadReq {
    // SAFETY: `addr` is the address of a live `ReadReq` cell (`ReadReq::addr` of a record `ksys::aread::create` boxed and `free_req` has not yet freed); AR1 says
    // that nobody frees a request while another thread may use it (the closer frees only what the word says is its own), and the cell never moves.
    unsafe { &*core::ptr::with_exposed_provenance::<kcore::aread::ReadReq>(addr) }
}

/// Free the read request at `addr` (the one free: AR1). Its cell was leaked by `kcore::aread::leak`.
pub fn free_req(addr: usize) {
    // SAFETY: the address came from `kcore::aread::leak` (a leaked box of a `ReadReq`, the same layout as the one-element array) and the word named the caller the one who frees it (AR1), so no other
    // reference to it is live and it is freed once.
    drop(unsafe {
        alloc::boxed::Box::from_raw(core::ptr::with_exposed_provenance_mut::<
            [kcore::aread::ReadReq; 1],
        >(addr))
    });
}
