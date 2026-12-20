//! The futex wait table (S7b, S7-SPEC section 4; OF4; NR10): who sleeps on which futex, a private one `(process, address)` or a shared one
//! `(VMO, byte offset)`.
//!
//! Pure bookkeeping. The kernel checks the user word and enqueues in one step under the key's bucket lock (so a wake between a user store and the wait is
//! never lost); wakes dequeue in FIFO order under the same lock; a sleeper leaves the table when it is woken, times out, is killed or is interrupted. A
//! thread waits on at most one address at a time.
//!
//! **A sleeper needs no memory (NR10).** Every thread has one [`FutexNode`] (in the kernel, in its thread record: `ThreadRec::futex`), and a wait links that node
//! into the table: nothing is allocated, so `futex_wait`, `futex_requeue`, `futex_lock_pi` and `futex_unlock_pi` are never refused for memory.
//!
//! * **A bucket** ([`Futexes`]) holds an intrusive list of **key heads**. A key head is the node of the oldest waiter on a key (for a PI futex, the best:
//!   `pifutex`), and it heads the key's waiters, which form a ring through `key_next` and `key_prev` (the head's `key_prev` is the newest, so a wait at the
//!   end of the queue is O(1)). When the head leaves, the next waiter's node takes its place in the bucket's list in O(1).
//! * **Finding a key** is a walk of the bucket's heads: the number of distinct keys that have sleepers in that bucket, which with 16 buckets for each hart is
//!   a handful, not the number of waiters (INVARIANTS F3). The longest walk is counted (`debug_stat`, [`Futexes::take_walk`]).
//! * **A node knows its bucket.** A requeue moves a node to another bucket and writes the bucket in the node under both locks; a sleeper that leaves (a
//!   timeout, a kill, an interrupt) takes the bucket it reads in its own node, and again if a requeue moved it before it had the lock ([`FutexTable::leave_at`]).
//! * **The contract of a node.** Its links are written only under the lock of the bucket it is linked in (or by its owner before it links it). A node is
//!   linked from `enqueue` until a waker unlinks it (and writes its state last: `Release`, the waker's last touch) or its owner leaves; it is never freed while
//!   linked (`Drop`). The nodes are named by their addresses ([`NodeId`]): the table reaches them through [`Nodes`], which the kernel implements over the thread
//!   records and the host tests over a leaked arena.
//!
//! L14: the table is a power of two of buckets by hash of the key (`FutexTable`; at least 64 and 16 for each hart, `buckets_for`), each its own lock in
//! the kernel (class `FUTEX`, SCHED-SMP-SPEC 3.3, one at a time except for a requeue, which takes two, the lower first), so `futex_wake` needs no big
//! kernel lock and wakes on different words do not meet. `Futexes` is one bucket and is the unit the model tests check.

use crate::aspace::VmoRef;
use crate::sync::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use alloc::vec::Vec;

/// The fewest buckets a table has.
pub const MIN_BUCKETS: usize = 64;
/// The most harts the bucket count follows (OD279).
pub const MAX_BUCKET_HARTS: usize = 4096;

/// The number of buckets for a machine of `harts` harts (OD298): a power of two, `max(64, next_pow2(16 * harts))`, so that the buckets a hart's wakes
/// and waits meet stay few as the machine grows (16 for each hart), and the hash's mask is one `and`.
pub const fn buckets_for(harts: usize) -> usize {
    let h = if harts > MAX_BUCKET_HARTS {
        MAX_BUCKET_HARTS
    } else {
        harts
    };
    let want = h.saturating_mul(16).next_power_of_two();
    if want < MIN_BUCKETS {
        MIN_BUCKETS
    } else {
        want
    }
}

/// A futex (OF4): a **private** one is a process and an address in its address space; a **shared** one is a VMO and a byte offset in it, so that two
/// processes that map one VMO at different addresses name the same futex, and a private and a shared futex never meet whatever their numbers (a tuple of
/// two numbers for both would let process 7 at address X meet VMO 7 at offset X).
///
/// A shared key **is** the VMO's uid and the offset (OD415, F3 (b)): the uid is never used for another VMO (CNT1), so a key never comes to name another VMO,
/// and a sleeper that outlives its mapping stays queued under a key no later VMO can have. The `VmoRef` goes along for the paths that must find the word
/// *in* the VMO (the priority-inheritance owner-died path: `ksys::futex_pi_word_of_owner` resolves it through `MemAccess::fam`, which checks the uid), and
/// is **not** part of the key's identity: equality, order and hash are on `(vmo.uid, offset)` alone, by hand, so two keys are equal exactly when their uid
/// and offset are.
#[derive(Clone, Copy, Debug)]
pub enum Key {
    Private { pid: u64, addr: u64 },
    Shared { vmo: VmoRef, offset: u64 },
}

impl Key {
    /// The key's identity: its kind, and the two numbers that name the futex (a private key's process and address; a shared key's uid and offset).
    const fn ident(&self) -> (u8, u64, u64) {
        match *self {
            Key::Private { pid, addr } => (0, pid, addr),
            Key::Shared { vmo, offset } => (1, vmo.uid, offset),
        }
    }
}

impl PartialEq for Key {
    fn eq(&self, other: &Key) -> bool {
        self.ident() == other.ident()
    }
}

impl Eq for Key {}

impl PartialOrd for Key {
    fn partial_cmp(&self, other: &Key) -> Option<core::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Key {
    fn cmp(&self, other: &Key) -> core::cmp::Ordering {
        self.ident().cmp(&other.ident())
    }
}

impl core::hash::Hash for Key {
    fn hash<H: core::hash::Hasher>(&self, state: &mut H) {
        self.ident().hash(state);
    }
}

impl Key {
    pub const fn private(pid: u64, addr: u64) -> Key {
        Key::Private { pid, addr }
    }

    pub const fn shared(vmo: VmoRef, offset: u64) -> Key {
        Key::Shared { vmo, offset }
    }

    pub const fn is_shared(self) -> bool {
        matches!(self, Key::Shared { .. })
    }

    /// The process of a private key.
    pub const fn pid(self) -> Option<u64> {
        match self {
            Key::Private { pid, .. } => Some(pid),
            Key::Shared { .. } => None,
        }
    }
}

/// A private futex, written as the pair it was before the shared kind (a convenience of the tests and the PI futexes).
impl From<(u64, u64)> for Key {
    fn from((pid, addr): (u64, u64)) -> Key {
        Key::Private { pid, addr }
    }
}

/// The bitset of a plain wait or wake: every bit.
pub const ALL_BITS: u32 = u32::MAX;

/// The part of a mapping the key of a futex word needs (OF4): the VMO, the first page of it the region maps, and the region's start address.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mapped {
    pub vmo: VmoRef,
    pub vmo_page: u64,
    pub start: u64,
}

/// The key of the futex word at `va`, in process `pid`, which lies in the region `m`: a private futex is the process and the address; a **shared**
/// one is the VMO and the byte offset of the word in it, and nothing of the process or the address, so that every process that maps the word
/// names it alike.
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: `va` lies in the region, so `va - start` is below the region's size and the page offset sum is below the VMO's size
pub fn key_of(shared: bool, pid: u64, va: u64, m: &Mapped) -> Key {
    if !shared {
        return Key::private(pid, va);
    }
    let offset = m.vmo_page * crate::frame::PAGE_SIZE + (va - m.start);
    if cfg!(feature = "fault-futex-key-pid") {
        // (the negative control: the key includes the process, so two processes never meet)
        return Key::shared(m.vmo, offset | (pid << 48));
    }
    Key::shared(m.vmo, offset)
}
/// A sleeper (a kernel thread id).
pub type Waiter = u64;

/// A node's name: its address (0: none). The words that link nodes hold these.
pub type NodeId = usize;

/// The node's state: not in the table.
pub(crate) const FREE: u8 = 0;
/// Linked in a bucket: the thread sleeps (or is about to) on its futex.
pub(crate) const QUEUED: u8 = 1;
/// A wake took it out of its queue (the waker's last touch of the node).
pub(crate) const WOKEN: u8 = 2;
/// A PI unlock handed the lock to it (the unlocker's last touch).
pub(crate) const GRANTED: u8 = 3;
/// A PI owner's death, or a record that no longer matched the word, ended its wait (the ender's last touch).
pub(crate) const DIED: u8 = 4;

/// The four words of a key (`Key::words`): the kind, the process or the VMO's uid, the address or the offset, and a shared key's VMO id (not part of its identity).
type Words = [u64; 4];

/// One thread's place in the futex table (NR10): in the kernel the node is a field of the thread's record, so that queueing a sleeper allocates nothing.
///
/// A thread is in at most one futex wait, so one node is enough. The links (`prev`, `next` among a bucket's key heads; `key_prev`, `key_next` round a key's
/// waiters; `lvl_prev`, `lvl_next` among a PI key's priority levels) and everything about the wait are written only under the lock of the bucket the node is
/// linked in, or by the node's owner while it is not linked; they are atomics read `Relaxed` so that the record is `Sync`. `state` is the one word the owner
/// reads without the lock (`SeqCst`, after the ender's `SeqCst` store): **the ender writes it last, and the owner may free the node as soon as it reads it**.
pub struct FutexNode {
    tid: AtomicU64,
    state: AtomicU8,
    /// A PI waiter (its key is on the bucket's PI list) and not a plain one.
    pi: AtomicBool,
    /// The head of its key: first in the ring, in its bucket's list of heads, and (PI) carrying the record `owner`.
    head: AtomicBool,
    /// PI: the first of its priority level.
    lvl: AtomicBool,
    /// PI: the thread's effective priority moved after the node was filed (`FutexNode::mark_stale`): its thread files it again.
    stale: AtomicBool,
    bucket: AtomicU32,
    mask: AtomicU32,
    /// PI: the priority the node is filed at.
    prio: AtomicU8,
    key: [AtomicU64; 4],
    /// PI, in the head: the owner of the lock the key's waiters wait for.
    owner: AtomicU64,
    prev: AtomicUsize,
    next: AtomicUsize,
    key_prev: AtomicUsize,
    key_next: AtomicUsize,
    lvl_prev: AtomicUsize,
    lvl_next: AtomicUsize,
}

/// The fields of a free node, as one expression (a `const` where the atomics are `core`'s).
macro_rules! node_init {
    ($t:ident) => {
        $t {
            tid: AtomicU64::new(0),
            state: AtomicU8::new(FREE),
            pi: AtomicBool::new(false),
            head: AtomicBool::new(false),
            lvl: AtomicBool::new(false),
            stale: AtomicBool::new(false),
            bucket: AtomicU32::new(0),
            mask: AtomicU32::new(0),
            prio: AtomicU8::new(0),
            key: [
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
            ],
            owner: AtomicU64::new(0),
            prev: AtomicUsize::new(0),
            next: AtomicUsize::new(0),
            key_prev: AtomicUsize::new(0),
            key_next: AtomicUsize::new(0),
            lvl_prev: AtomicUsize::new(0),
            lvl_next: AtomicUsize::new(0),
        }
    };
}

impl core::fmt::Debug for FutexNode {
    // (by hand: the derived one's frame holds every field at once, over KT13's frame bound)
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("FutexNode")
            .field("tid", &self.tid())
            .field("state", &self.state.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl Default for FutexNode {
    fn default() -> Self {
        Self::new()
    }
}

impl FutexNode {
    /// A node linked nowhere (`arm` before every wait).
    pub fn new() -> FutexNode {
        node_init!(FutexNode)
    }

    /// The node's name: its address. The provenance is exposed for the kernel's [`Nodes`], which turns the words of the links back into references.
    pub fn id_of(node: &FutexNode) -> NodeId {
        core::ptr::from_ref(node).expose_provenance()
    }

    /// Get the node ready for a wait of thread `tid`: its name, its thread, no leftover of the last wait. Its owner, and only while it is not linked.
    pub fn arm(&self, tid: u64) {
        debug_assert!(!self.is_queued(), "a thread waits on one futex at a time");
        self.tid.store(tid, Ordering::Relaxed);
        self.stale.store(false, Ordering::Relaxed);
        self.state.store(FREE, Ordering::Release);
    }

    /// The node's name (its address).
    pub fn id(&self) -> NodeId {
        Self::id_of(self)
    }

    /// The sleeping thread.
    pub fn tid(&self) -> u64 {
        self.tid.load(Ordering::Relaxed)
    }

    /// Is the node linked (a sleeper, not woken or handed the lock)? `Acquire`: when this is false because an ender unlinked it, the node is its owner's again.
    pub fn is_queued(&self) -> bool {
        // (SeqCst, as the ender's store: the sleeper's prepare to block and this look, and the waker's end and its notify, are two store-then-load pairs, which only a
        // total order keeps from both missing the other on RISC-V)
        self.state.load(Ordering::SeqCst) == QUEUED
    }

    /// The futex the node was queued on (a requeue changes it).
    pub fn key(&self) -> Key {
        let w = self.key_words();
        if w[0] == 0 {
            Key::Private {
                pid: w[1],
                addr: w[2],
            }
        } else {
            Key::Shared {
                vmo: VmoRef {
                    id: w[3],
                    uid: w[1],
                },
                offset: w[2],
            }
        }
    }

    /// The bucket the node is linked in (a requeue changes it). Read without the lock, it names the bucket to lock and to look again at.
    pub fn bucket(&self) -> usize {
        self.bucket.load(Ordering::Relaxed) as usize
    }

    /// The priority a PI node is filed at.
    pub fn filed_prio(&self) -> u8 {
        self.prio.load(Ordering::Relaxed)
    }

    /// A PI waiter's effective priority moved after the node was filed: its thread is to file it again. True if the mark was new and the node is a queued PI
    /// waiter (the caller wakes the thread, which looks at [`FutexNode::take_stale`]). Callable with no lock, on a node of a record the caller has pinned.
    pub fn mark_stale(&self) -> bool {
        // (the state first: a node that is not queued yet is filed by its own thread's look at the priority after the store, `PiFutexes::enqueue_waiter`)
        if !self.is_queued() || !self.pi.load(Ordering::SeqCst) {
            return false;
        }
        !self.stale.swap(true, Ordering::AcqRel)
    }

    /// Does the thread owe a filing again (a mark that [`FutexNode::mark_stale`] left)?
    pub fn is_stale(&self) -> bool {
        self.stale.load(Ordering::Acquire)
    }

    /// Take the mark: true if there was one.
    pub fn take_stale(&self) -> bool {
        self.stale.swap(false, Ordering::AcqRel)
    }

    fn key_words(&self) -> Words {
        [
            self.key[0].load(Ordering::Relaxed),
            self.key[1].load(Ordering::Relaxed),
            self.key[2].load(Ordering::Relaxed),
            self.key[3].load(Ordering::Relaxed),
        ]
    }

    fn set_key(&self, w: &Words) {
        for (a, v) in self.key.iter().zip(w) {
            a.store(*v, Ordering::Relaxed);
        }
    }

    fn has_key(&self, w: &Words) -> bool {
        self.key[0].load(Ordering::Relaxed) == w[0]
            && self.key[1].load(Ordering::Relaxed) == w[1]
            && self.key[2].load(Ordering::Relaxed) == w[2]
    }

    pub(crate) fn state(&self) -> u8 {
        self.state.load(Ordering::Acquire)
    }

    /// The ender's last touch: the node is its owner's again once this is stored.
    pub(crate) fn end_with(&self, state: u8) {
        self.state.store(state, Ordering::SeqCst);
    }

    pub(crate) fn begin(&self, key: &Words, mask: u32, bucket: u32, pi: bool) {
        self.set_key(key);
        self.mask.store(mask, Ordering::Relaxed);
        self.bucket.store(bucket, Ordering::Relaxed);
        self.pi.store(pi, Ordering::Release);
        self.head.store(false, Ordering::Relaxed);
        self.lvl.store(false, Ordering::Relaxed);
        self.owner.store(0, Ordering::Relaxed);
    }

    pub(crate) fn is_head(&self) -> bool {
        self.head.load(Ordering::Relaxed)
    }
    pub(crate) fn set_head(&self, on: bool) {
        self.head.store(on, Ordering::Relaxed);
    }
    pub(crate) fn is_lvl(&self) -> bool {
        self.lvl.load(Ordering::Relaxed)
    }
    pub(crate) fn set_lvl(&self, on: bool) {
        self.lvl.store(on, Ordering::Relaxed);
    }
    pub(crate) fn mask(&self) -> u32 {
        self.mask.load(Ordering::Relaxed)
    }
    pub(crate) fn set_prio(&self, p: u8) {
        self.prio.store(p, Ordering::Relaxed);
    }
    pub(crate) fn owner(&self) -> u64 {
        self.owner.load(Ordering::Relaxed)
    }
    pub(crate) fn set_owner(&self, o: u64) {
        self.owner.store(o, Ordering::Relaxed);
    }
    pub(crate) fn set_bucket(&self, b: u32) {
        self.bucket.store(b, Ordering::Relaxed);
    }
    pub(crate) fn rekey(&self, w: &Words) {
        self.set_key(w);
    }
    pub(crate) fn next(&self) -> NodeId {
        self.next.load(Ordering::Relaxed)
    }
    pub(crate) fn prev(&self) -> NodeId {
        self.prev.load(Ordering::Relaxed)
    }
    pub(crate) fn set_next(&self, a: NodeId) {
        self.next.store(a, Ordering::Relaxed);
    }
    pub(crate) fn set_prev(&self, a: NodeId) {
        self.prev.store(a, Ordering::Relaxed);
    }
    pub(crate) fn key_next(&self) -> NodeId {
        self.key_next.load(Ordering::Relaxed)
    }
    pub(crate) fn key_prev(&self) -> NodeId {
        self.key_prev.load(Ordering::Relaxed)
    }
    pub(crate) fn set_key_next(&self, a: NodeId) {
        self.key_next.store(a, Ordering::Relaxed);
    }
    pub(crate) fn set_key_prev(&self, a: NodeId) {
        self.key_prev.store(a, Ordering::Relaxed);
    }
    pub(crate) fn lvl_next(&self) -> NodeId {
        self.lvl_next.load(Ordering::Relaxed)
    }
    pub(crate) fn lvl_prev(&self) -> NodeId {
        self.lvl_prev.load(Ordering::Relaxed)
    }
    pub(crate) fn set_lvl_next(&self, a: NodeId) {
        self.lvl_next.store(a, Ordering::Relaxed);
    }
    pub(crate) fn set_lvl_prev(&self, a: NodeId) {
        self.lvl_prev.store(a, Ordering::Relaxed);
    }

    /// Forget the links (a node taken out of its ring).
    pub(crate) fn clear_links(&self) {
        self.prev.store(0, Ordering::Relaxed);
        self.next.store(0, Ordering::Relaxed);
        self.key_prev.store(0, Ordering::Relaxed);
        self.key_next.store(0, Ordering::Relaxed);
        self.lvl_prev.store(0, Ordering::Relaxed);
        self.lvl_next.store(0, Ordering::Relaxed);
        self.head.store(false, Ordering::Relaxed);
        self.lvl.store(false, Ordering::Relaxed);
    }
}

impl Drop for FutexNode {
    /// A node is never freed while it is linked (a bucket's list would reach freed memory): a thread that left its wait without leaving the table is a kernel
    /// bug, stopped here (as the fence's sleeper is).
    fn drop(&mut self) {
        assert!(
            self.state.load(Ordering::Acquire) != QUEUED,
            "a futex node was freed while linked"
        );
    }
}

/// How the table reaches a node by its name. The kernel's is the thread record's (an address turned back into the reference: the node is alive while it is
/// linked, `FutexNode`'s contract), the host tests' an arena of leaked nodes (`Arena`, in the tests).
pub trait Nodes {
    /// The node named `id`, which is linked (or is the one being linked or just unlinked in this hold of its bucket's lock).
    fn node(&self, id: NodeId) -> &FutexNode;
}

/// A set of host nodes, by their names and by the thread each is for. The nodes are leaked (the host tests' own; the kernel never makes one).
#[cfg(not(target_os = "none"))] // (host tests only: the kernel makes no node but its threads')
#[derive(Default)]
pub struct Arena {
    by_id: alloc::collections::BTreeMap<NodeId, &'static FutexNode>,
    by_tid: alloc::collections::BTreeMap<Waiter, &'static FutexNode>,
}

#[cfg(not(target_os = "none"))] // (host tests only: the kernel makes no node but its threads')
impl Arena {
    pub fn new() -> Arena {
        Arena::default()
    }

    /// An arena with a node for each of `tids`.
    pub fn of(tids: impl IntoIterator<Item = Waiter>) -> Arena {
        let mut a = Arena::new();
        for t in tids {
            a.node_for(t);
        }
        a
    }

    /// The node of thread `tid` (made the first time), armed for a wait if it is not linked.
    pub fn node_for(&mut self, tid: Waiter) -> &'static FutexNode {
        if let Some(n) = self.by_tid.get(&tid) {
            return n;
        }
        let n: &'static FutexNode =
            alloc::boxed::Box::leak(alloc::boxed::Box::new(FutexNode::new()));
        n.arm(tid);
        self.by_tid.insert(tid, n);
        self.by_id.insert(FutexNode::id_of(n), n);
        n
    }

    /// The node named `id`, as a reference that outlives the arena's borrow.
    pub fn named(&self, id: NodeId) -> &'static FutexNode {
        self.by_id
            .get(&id)
            .copied()
            .unwrap_or_else(unreachable_node)
    }

    /// The node of `tid` if there is one.
    pub fn get(&self, tid: Waiter) -> Option<&'static FutexNode> {
        self.by_tid.get(&tid).copied()
    }
}

#[cfg(not(target_os = "none"))] // (host tests only: the kernel makes no node but its threads')
impl Nodes for Arena {
    fn node(&self, id: NodeId) -> &FutexNode {
        self.named(id)
    }
}

#[cfg(not(target_os = "none"))]
#[cold]
#[allow(clippy::panic)] // INVARIANT: host tests only (the arena); a name that no node of the arena has is a bug of the test
fn unreachable_node() -> &'static FutexNode {
    panic!("no such futex node")
}

// ---- a bucket's lists ----

/// A bucket's list of key heads (a plain futex's; a PI futex's has another in `PiFutexes`), and the length of the last walk of it.
#[derive(Debug, Default)]
pub(crate) struct KeyList {
    first: NodeId,
    walk: u32,
}

impl KeyList {
    pub(crate) const fn new() -> KeyList {
        KeyList { first: 0, walk: 0 }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.first == 0
    }

    pub(crate) fn first(&self) -> NodeId {
        self.first
    }

    /// The head of the key with words `w`, or 0: a walk of the heads (the keys with sleepers in this bucket), counted for `take_walk`.
    pub(crate) fn find<N: Nodes>(&mut self, n: &N, w: &Words) -> NodeId {
        let mut steps = 0u32;
        let mut cur = self.first;
        while cur != 0 {
            steps = steps.saturating_add(1);
            let c = n.node(cur);
            if c.has_key(w) {
                break;
            }
            cur = c.next();
        }
        self.walk = self.walk.max(steps);
        cur
    }

    /// `find` that counts nothing (the checks of the tests).
    pub(crate) fn find_ro<N: Nodes>(&self, n: &N, w: &Words) -> NodeId {
        let mut cur = self.first;
        while cur != 0 {
            let c = n.node(cur);
            if c.has_key(w) {
                break;
            }
            cur = c.next();
        }
        cur
    }

    /// The longest walk since the last call (the bucket's contribution to `debug_stat`).
    pub(crate) fn take_walk(&mut self) -> u32 {
        core::mem::take(&mut self.walk)
    }

    fn link_head<N: Nodes>(&mut self, n: &N, id: NodeId) {
        let node = n.node(id);
        node.set_prev(0);
        node.set_next(self.first);
        if self.first != 0 {
            n.node(self.first).set_prev(id);
        }
        self.first = id;
    }

    fn unlink_head<N: Nodes>(&mut self, n: &N, id: NodeId) {
        let node = n.node(id);
        let (p, x) = (node.prev(), node.next());
        if p == 0 {
            self.first = x;
        } else {
            n.node(p).set_next(x);
        }
        if x != 0 {
            n.node(x).set_prev(p);
        }
    }

    /// `new` takes `old`'s place in the list of heads (a head leaves and the next waiter of its key follows it).
    pub(crate) fn replace_head<N: Nodes>(&mut self, n: &N, old: NodeId, new: NodeId) {
        let o = n.node(old);
        let (p, x) = (o.prev(), o.next());
        let nw = n.node(new);
        nw.set_prev(p);
        nw.set_next(x);
        if p == 0 {
            self.first = new;
        } else {
            n.node(p).set_next(new);
        }
        if x != 0 {
            n.node(x).set_prev(new);
        }
    }

    /// Link `id` (whose key is set, on no list) as the newest waiter of its key; `hint` is the key's head if the caller has it (0: look). Returns the head.
    pub(crate) fn push_back<N: Nodes>(&mut self, n: &N, id: NodeId, hint: NodeId) -> NodeId {
        let node = n.node(id);
        let h = if hint != 0 {
            hint
        } else {
            self.find(n, &node.key_words())
        };
        if h == 0 {
            node.set_key_next(id);
            node.set_key_prev(id);
            node.set_head(true);
            self.link_head(n, id);
            return id;
        }
        ring_before(n, h, id);
        node.set_head(false);
        h
    }

    /// Unlink `id` (linked here) from its key's ring. When it was the head and others wait, the next one becomes the head, in O(1): it takes the head's place in
    /// the list of heads and the record (`owner`). Returns that new head, or 0.
    pub(crate) fn remove<N: Nodes>(&mut self, n: &N, id: NodeId) -> NodeId {
        let node = n.node(id);
        let (next, prev) = (node.key_next(), node.key_prev());
        let mut new_head = 0;
        if next == id {
            self.unlink_head(n, id);
        } else {
            n.node(prev).set_key_next(next);
            n.node(next).set_key_prev(prev);
            if node.is_head() {
                let nh = n.node(next);
                nh.set_head(true);
                // (the negative control `fault-pi-handover-loses-owner`: the record's owner stays with the node that left)
                if !cfg!(feature = "fault-pi-handover-loses-owner") {
                    nh.set_owner(node.owner());
                }
                self.replace_head(n, id, next);
                new_head = next;
            }
        }
        node.clear_links();
        new_head
    }

    /// Every node of the list, head by head and ring by ring (the audits).
    pub(crate) fn for_each<N: Nodes>(&self, n: &N, mut f: impl FnMut(NodeId, NodeId)) {
        let mut h = self.first;
        while h != 0 {
            let hn = n.node(h);
            let mut cur = h;
            loop {
                f(h, cur);
                cur = n.node(cur).key_next();
                if cur == h || cur == 0 {
                    break;
                }
            }
            h = hn.next();
        }
    }
}

/// Link `x` into the ring of `at`'s key just before `at`: at the end of the queue when `at` is the head.
pub(crate) fn ring_before<N: Nodes>(n: &N, at: NodeId, x: NodeId) {
    let a = n.node(at);
    let tail = a.key_prev();
    n.node(tail).set_key_next(x);
    let xn = n.node(x);
    xn.set_key_prev(tail);
    xn.set_key_next(at);
    a.set_key_prev(x);
}

/// Wakes handed to the caller a few at a time, from the stack: a wake allocates nothing (OF4).
struct Batch<'a> {
    buf: [Waiter; 16],
    n: usize,
    total: usize,
    then: &'a mut dyn FnMut(&[Waiter]),
}

impl<'a> Batch<'a> {
    fn new(then: &'a mut dyn FnMut(&[Waiter])) -> Self {
        Batch {
            buf: [0; 16],
            n: 0,
            total: 0,
            then,
        }
    }

    #[allow(clippy::indexing_slicing, clippy::arithmetic_side_effects)] // INVARIANT: n < 16 before the store, and the buffer is flushed at 16
    fn push(&mut self, w: Waiter) {
        self.buf[self.n] = w;
        self.n += 1;
        self.total += 1;
        if self.n == self.buf.len() {
            self.flush();
        }
    }

    fn flush(&mut self) {
        if let Some(part) = self.buf.get(..self.n).filter(|p| !p.is_empty()) {
            (self.then)(part);
        }
        self.n = 0;
    }
}

impl Key {
    /// The words a node keeps for the key (`FutexNode::key`): its kind and identity, and a shared key's VMO id (not part of its identity).
    pub(crate) fn words(&self) -> Words {
        match *self {
            Key::Private { pid, addr } => [0, pid, addr, 0],
            Key::Shared { vmo, offset } => [1, vmo.uid, offset, vmo.id],
        }
    }
}

/// One bucket of the table: its plain futexes' sleepers and its PI futexes' (L23). Under the bucket's lock.
pub struct Futexes {
    plain: KeyList,
    /// This bucket's number (its lock's instance).
    bucket: u32,
    /// The priority-inheritance futexes of this bucket (L23): a different protocol on the same keys, under the same lock.
    pub pi: crate::pifutex::PiFutexes,
}

impl Default for Futexes {
    fn default() -> Self {
        Futexes::new()
    }
}

impl Futexes {
    pub const fn new() -> Futexes {
        Futexes::at(0)
    }

    /// Bucket number `bucket` of a table.
    pub const fn at(bucket: u32) -> Futexes {
        Futexes {
            plain: KeyList::new(),
            bucket,
            pi: crate::pifutex::PiFutexes::new(bucket),
        }
    }

    /// This bucket's number.
    pub const fn bucket(&self) -> u32 {
        self.bucket
    }

    /// The longest walk of the bucket's heads since the last call, plain and PI (`debug_stat`).
    pub fn take_walk(&mut self) -> u32 {
        self.plain.take_walk().max(self.pi.take_walk())
    }

    /// Queue `node` (armed for its thread, linked nowhere) on `key` for the bits `mask`, at the end of the key's queue. Allocates nothing and cannot fail: the
    /// node is the thread's own.
    pub fn enqueue<N: Nodes>(&mut self, n: &N, key: Key, mask: u32, node: &FutexNode) {
        debug_assert!(!node.is_queued(), "a thread sleeps on one futex at a time");
        node.begin(&key.words(), mask, self.bucket, false);
        self.plain.push_back(n, node.id(), 0);
        node.end_with(QUEUED);
    }

    /// Wake up to `count` sleepers on `key` whose bits share one with `mask`, oldest first; they leave the table, and `then` is run on them (a few at a
    /// time, in order, **with the table still held**: the caller issues each wake before it lets the lock go). Allocates nothing (OF4: a wake is not refused
    /// for want of memory, and does not stand on the heap's room); returns how many. The work is the key's walk of the bucket's heads and the sleepers it
    /// looks at (the ones taken and the ones a bitset skips).
    #[inline(never)] // (its batch of wakes is a frame of its own: a caller that also moves sleepers stays within the frame budget)
    pub fn wake_into<N: Nodes>(
        &mut self,
        n: &N,
        key: Key,
        count: u64,
        mask: u32,
        then: &mut dyn FnMut(&[Waiter]),
    ) -> usize {
        // (the negative control `fault-futex-bitset-ignored`: the mask is not looked at)
        let mask = if cfg!(feature = "fault-futex-bitset-ignored") {
            ALL_BITS
        } else {
            mask
        };
        if count == 0 {
            return 0;
        }
        let head = self.plain.find(n, &key.words());
        if head == 0 {
            return 0; // (no sleeper, the common wake: a walk of the bucket's few heads, KT5)
        }
        let mut batch = Batch::new(then);
        let last = n.node(head).key_prev();
        let (mut cur, mut taken) = (head, 0u64);
        loop {
            let c = n.node(cur);
            let (next, at_end) = (c.key_next(), cur == last);
            if c.mask() & mask != 0 {
                let tid = c.tid();
                self.plain.remove(n, cur);
                // (the node's last touch, before the wake is issued: the woken thread must find itself out of the table)
                c.end_with(WOKEN);
                batch.push(tid);
                taken = taken.saturating_add(1);
                if taken >= count {
                    break;
                }
            }
            if at_end {
                break;
            }
            cur = next;
        }
        batch.flush();
        batch.total
    }

    /// Wake up to `count` sleepers on `key` for `mask`, oldest first, as a list (the host tests and the models; the kernel uses `wake_into`).
    pub fn wake_masked<N: Nodes>(&mut self, n: &N, key: Key, count: u64, mask: u32) -> Vec<Waiter> {
        let mut woken = Vec::new();
        self.wake_into(n, key, count, mask, &mut |part| {
            woken.extend_from_slice(part)
        });
        woken
    }

    /// Wake up to `count` sleepers on `key`, oldest first, for every bit.
    pub fn wake<N: Nodes>(&mut self, n: &N, key: Key, count: u64) -> Vec<Waiter> {
        self.wake_masked(n, key, count, ALL_BITS)
    }

    /// `futex_requeue`'s step within one pair of buckets (OF4, Linux's `FUTEX_CMP_REQUEUE` without the compare, which the table makes under the locks): wake up
    /// to `wake` sleepers of `k1` (every bit), then move up to `requeue` of the rest to the end of `k2`'s queue, in order, each keeping its bits. `dst` is the
    /// bucket of `k2`, or `None` when it is this bucket. Returns `(woken, moved)`. **Nothing is allocated, so nothing is refused** (NR10): each node moves in
    /// O(1) (and one look for `k2`'s head), and records its new bucket in the same hold of the two locks.
    #[inline(never)]
    pub fn requeue<N: Nodes>(
        src: &mut Futexes,
        mut dst: Option<&mut Futexes>,
        n: &N,
        (k1, k2): (Key, Key),
        (wake, requeue): (u64, u64),
        then: &mut dyn FnMut(&[Waiter]),
    ) -> (usize, usize) {
        let woken = src.wake_into(n, k1, wake, ALL_BITS, then);
        if k1 == k2 {
            return (woken, 0); // (one futex: nothing to move; the syscall layer refuses it, and this does not rest on that)
        }
        let (w1, w2) = (k1.words(), k2.words());
        let mut head = src.plain.find(n, &w1);
        let (mut moved, mut hint) = (0u64, 0);
        while head != 0 && moved < requeue {
            let node = n.node(head);
            let next = if node.key_next() == head {
                0
            } else {
                node.key_next()
            };
            src.plain.remove(n, head);
            // (the negative control `fault-futex-requeue-loses`: the second sleeper moved is taken out of the source and put nowhere, so it sleeps for good)
            if cfg!(feature = "fault-futex-requeue-loses") && moved == 1 {
                moved = moved.saturating_add(1);
                head = next;
                continue;
            }
            node.rekey(&w2);
            // (the negative control `fault-futex-requeue-no-bucket`: the node keeps the bucket it left, so a sleeper that leaves looks in the wrong one)
            let dest = dst.as_deref_mut().unwrap_or(&mut *src);
            if !cfg!(feature = "fault-futex-requeue-no-bucket") {
                node.set_bucket(dest.bucket);
            }
            hint = dest.plain.push_back(n, head, hint);
            moved = moved.saturating_add(1);
            head = next;
        }
        (woken, moved as usize)
    }

    /// The sleeper `node` stops sleeping (timed out, killed, interrupted): true if it was in this bucket's queue, taken out, and false if it was not queued
    /// (a wake or a requeue had taken it: the caller read the bucket from the node and holds that bucket's lock).
    pub fn leave_node<N: Nodes>(&mut self, n: &N, node: &FutexNode) -> bool {
        if !node.is_queued() {
            return false;
        }
        self.plain.remove(n, node.id());
        node.end_with(FREE);
        true
    }

    /// The sleepers on `key` (a test and the model's view).
    pub fn queued_on<N: Nodes>(&self, n: &N, key: Key) -> usize {
        let h = self.plain.find_ro(n, &key.words());
        if h == 0 {
            return 0;
        }
        let mut count = 1usize;
        let mut cur = n.node(h).key_next();
        while cur != h && cur != 0 {
            count = count.saturating_add(1);
            cur = n.node(cur).key_next();
        }
        count
    }

    /// The sleepers on `key`, oldest first (a test and the model's view).
    pub fn order_on<N: Nodes>(&self, n: &N, key: Key) -> Vec<Waiter> {
        let mut out = Vec::new();
        let h = self.plain.find_ro(n, &key.words());
        if h == 0 {
            return out;
        }
        let mut cur = h;
        loop {
            out.push(n.node(cur).tid());
            cur = n.node(cur).key_next();
            if cur == h || cur == 0 {
                return out;
            }
        }
    }

    /// How many plain sleepers there are (a leak counter for tests).
    pub fn len<N: Nodes>(&self, n: &N) -> usize {
        let mut count = 0usize;
        self.plain
            .for_each(n, |_, _| count = count.saturating_add(1));
        count
    }

    /// The structure's own consistency (a check for the model tests): every ring is whole and in both directions, has one head, which is in the list of heads
    /// once, and every node is queued on its key, in this bucket.
    #[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under (an invariant check of the tests)
    pub fn audit<N: Nodes>(&self, n: &N) -> Result<(), alloc::string::String> {
        audit_list(&self.plain, n, self.bucket, false)
    }
}

/// The checks of one list of heads: rings whole, one head each, nodes queued in this bucket, plain or PI as the list is.
#[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under (an invariant check of the tests)
pub(crate) fn audit_list<N: Nodes>(
    list: &KeyList,
    n: &N,
    bucket: u32,
    pi: bool,
) -> Result<(), alloc::string::String> {
    use alloc::format;
    let mut heads = 0usize;
    let mut cur = list.first();
    let mut prev = 0;
    while cur != 0 {
        heads = heads.saturating_add(1);
        let h = n.node(cur);
        if !h.is_head() || h.prev() != prev {
            return Err(format!("head {} of the list is not linked as one", h.tid()));
        }
        let key = h.key_words();
        let mut count = 1usize;
        let mut at = cur;
        loop {
            let c = n.node(at);
            if !c.is_queued() || c.bucket() != bucket as usize || c.pi.load(Ordering::Relaxed) != pi
            {
                return Err(format!("node of {} is not queued here", c.tid()));
            }
            if c.key_words()[..3] != key[..3] {
                return Err(format!(
                    "node of {} is on another key than its ring's",
                    c.tid()
                ));
            }
            if at != cur && c.is_head() {
                return Err(format!("node of {} is a second head", c.tid()));
            }
            if n.node(c.key_next()).key_prev() != at {
                return Err(format!("ring broken at {}", c.tid()));
            }
            let ring = c.key_next();
            if ring == cur {
                break;
            }
            at = ring;
            count = count.saturating_add(1);
            if count > 1 << 20 {
                return Err("a ring that does not close".into());
            }
        }
        prev = cur;
        cur = h.next();
    }
    let _ = heads;
    Ok(())
}

/// The bucket of a key in a table of `buckets` buckets (a power of two: `buckets_for`): a hash of the process (or VMO) and the address (or offset), and of
/// which kind it is, so that the words of one process spread (a word is 4-aligned: its low two bits carry nothing) and a private and a shared key with
/// the same numbers do not pile into one bucket.
#[allow(clippy::arithmetic_side_effects)] // INVARIANT: wrapping multiplication and a shift of a u64; `buckets` is a power of two, at least 1
pub fn bucket_of(key: impl Into<Key>, buckets: usize) -> usize {
    debug_assert!(buckets.is_power_of_two());
    let (tag, id, at) = match key.into() {
        Key::Private { pid, addr } => (0u64, pid, addr),
        Key::Shared { vmo, offset } => (1u64, vmo.uid, offset),
    };
    let h = (at >> 2)
        .wrapping_add(id.wrapping_mul(0x9e37_79b9_7f4a_7c15))
        .wrapping_add(tag.wrapping_mul(0xc2b2_ae3d_27d4_eb4f))
        .wrapping_mul(0xff51_afd7_ed55_8ccd);
    ((h >> 32) as usize) & (buckets - 1)
}

/// What the table needs from its locks and its nodes: run `f` on bucket `b` (`b < count()`) with that bucket's lock held. The kernel implements it with one
/// spinlock per bucket; the host tests with plain cells.
pub trait Buckets {
    /// How the table reaches the nodes of the sleepers.
    type N: Nodes;

    /// The nodes (the kernel's are the thread records').
    fn nodes(&self) -> &Self::N;

    /// How many buckets there are: a power of two, the same for as long as the table lives.
    fn count(&self) -> usize;

    /// Run `f` with bucket `b` locked. A requeue takes two buckets, the lower first, by nesting two calls: the implementation allows that
    /// (the kernel's checker takes the bucket's index as the lock's instance, and two of the class only in ascending order).
    fn with<R>(&self, b: usize, f: impl FnOnce(&mut Futexes) -> R) -> R;

    /// A walk of `steps` heads of a bucket's list was made (`debug_stat`: the kernel keeps the longest, for each hart). Called with the bucket's lock held.
    fn walked(&self, _steps: u32) {}
}

/// The futex table: a power of two of buckets behind `Buckets`. Every operation takes the one bucket its key hashes to, except `requeue`, which takes two in
/// ascending order, and the ones that look at everything (`len`), which take them one after another.
pub struct FutexTable<B: Buckets> {
    buckets: B,
}

impl<B: Buckets> FutexTable<B> {
    pub const fn new(buckets: B) -> Self {
        FutexTable { buckets }
    }

    /// The locks behind the table (the host tests read what their own `Buckets` counted).
    pub fn buckets_ref(&self) -> &B {
        &self.buckets
    }

    /// How many buckets the table has.
    pub fn bucket_count(&self) -> usize {
        self.buckets.count()
    }

    /// The bucket of `key`.
    pub fn bucket_of(&self, key: impl Into<Key>) -> usize {
        bucket_of(key, self.buckets.count())
    }

    /// Run `f` on bucket `b` with its lock held, and report the walk it made.
    fn in_bucket<R>(&self, b: usize, f: impl FnOnce(&mut Futexes, &B::N) -> R) -> R {
        self.buckets.with(b, |fx| {
            let r = f(fx, self.buckets.nodes());
            let steps = fx.take_walk();
            if steps != 0 {
                self.buckets.walked(steps);
            }
            r
        })
    }

    /// The futex wait's one step: under the key's lock, `check` (the kernel reads the user word and compares it) and, if it says yes, `node` (armed for its
    /// thread) is queued for `mask`. Returns whether it was queued. A wake that follows a user store takes the same lock, so it finds the sleeper or the
    /// sleeper finds the store. Allocates nothing, so there is nothing to refuse.
    pub fn enqueue_if(
        &self,
        key: Key,
        mask: u32,
        node: &FutexNode,
        check: impl FnOnce() -> bool,
    ) -> bool {
        self.in_bucket(self.bucket_of(key), |f, n| {
            if !check() {
                return false;
            }
            f.enqueue(n, key, mask, node);
            true
        })
    }

    /// Run `f` on the bucket of `key` with its lock held, and the nodes (the PI futexes and anything else that works on a bucket as a whole).
    pub fn with_key<R>(&self, key: impl Into<Key>, f: impl FnOnce(&mut Futexes, &B::N) -> R) -> R {
        self.in_bucket(self.bucket_of(key), f)
    }

    /// Run `f` on every bucket, one after another (never two at once).
    pub fn for_each_bucket(&self, mut f: impl FnMut(&mut Futexes, &B::N)) {
        for b in 0..self.buckets.count() {
            self.buckets.with(b, |fx| f(fx, self.buckets.nodes()));
        }
    }

    /// Wake up to `count` sleepers on `key` whose bits share one with `mask`, oldest first, and run `then` on them (a few at a time, in order) **with
    /// the lock still held**, so that the wake of a sleeper that has left the queue is issued before the lock is let go (SCHED-SMP-SPEC 3.8:
    /// `FUTEX` is before the run-queue locks). Allocates nothing; returns how many.
    pub fn wake_with(
        &self,
        key: impl Into<Key>,
        count: u64,
        mask: u32,
        mut then: impl FnMut(&[Waiter]),
    ) -> usize {
        let key = key.into();
        self.in_bucket(self.bucket_of(key), |f, n| {
            f.wake_into(n, key, count, mask, &mut then)
        })
    }

    /// `futex_requeue` (OF4): with both buckets locked (the lower first), `check` reads the first word and compares it; if it says no, nothing is done
    /// (`None`). Otherwise up to `wake` sleepers of `k1` are woken (`then`, with the locks held) and up to `requeue` of the rest move to `k2`: the
    /// result is `(woken, moved)`. Nothing is allocated, so every sleeper asked for moves (NR10).
    pub fn requeue(
        &self,
        keys: (Key, Key),
        counts: (u64, u64),
        check: impl FnOnce() -> bool,
        mut then: impl FnMut(&[Waiter]),
    ) -> Option<(usize, usize)> {
        let (k1, k2) = keys;
        let (b1, b2) = (self.bucket_of(k1), self.bucket_of(k2));
        let n = self.buckets.nodes();
        if b1 == b2 {
            return self.in_bucket(b1, |f, _| {
                if !check() {
                    return None;
                }
                Some(Futexes::requeue(f, None, n, keys, counts, &mut then))
            });
        }
        let (lo, hi) = (b1.min(b2), b1.max(b2));
        self.buckets.with(lo, |flo| {
            self.buckets.with(hi, |fhi| {
                if !check() {
                    return None;
                }
                let (src, dst) = if b1 < b2 { (flo, fhi) } else { (fhi, flo) };
                let r = Futexes::requeue(src, Some(&mut *dst), n, keys, counts, &mut then);
                let steps = src.take_walk().max(dst.take_walk());
                if steps != 0 {
                    self.buckets.walked(steps);
                }
                Some(r)
            })
        })
    }

    /// Is the sleeper `node` still asleep? No lock: its state, which an ender writes last (`Acquire`).
    pub fn still_queued(&self, node: &FutexNode) -> bool {
        node.is_queued()
    }

    /// `node`, which queued on `key`, stops sleeping (timed out, killed, interrupted): true if it was in the table (it was not if a wake had taken it out).
    pub fn leave(&self, key: Key, node: &FutexNode) -> bool {
        self.leave_at(key, node) != Left::Gone
    }

    /// `leave`, saying where the sleeper was: on the futex it queued on, on another (a requeue moved it: its wait was never about the word it now
    /// sleeps on, and a caller that would start the wait again must not), or nowhere (a wake had taken it out). The bucket is the one the node says; a requeue
    /// that moved the node before the lock was had is met by looking at the node again (each look follows a move of this sleeper).
    pub fn leave_at(&self, key: Key, node: &FutexNode) -> Left {
        // (the negative control `fault-futex-leave-walks-all`, of the counts row `futex_sleepers_elsewhere`: a sleeper that leaves looks at every
        // sleeper of every bucket, a walk that grows with the other processes' sleepers)
        if cfg!(feature = "fault-futex-leave-walks-all") {
            let mut seen = 0u64;
            for b in 0..self.buckets.count() {
                self.buckets.with(b, |f| {
                    f.plain.for_each(self.buckets.nodes(), |_, c| {
                        seen = seen.wrapping_add(c as u64)
                    });
                });
            }
            core::hint::black_box(seen);
        }
        loop {
            let b = node.bucket();
            let r = self.in_bucket(b, |f, n| {
                if node.bucket() != b {
                    return None;
                }
                let at = node.key();
                Some(if !f.leave_node(n, node) {
                    Left::Gone
                } else if at == key {
                    Left::Home
                } else {
                    Left::Moved
                })
            });
            if let Some(r) = r {
                return r;
            }
        }
    }

    /// How many sleepers there are (a leak counter for tests and `debug_stat`). Not one instant: the buckets are counted one after another.
    pub fn len(&self) -> usize {
        (0..self.buckets.count())
            .map(|b| self.buckets.with(b, |f| f.len(self.buckets.nodes())))
            .sum()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Where `FutexTable::leave_at` found a sleeper.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Left {
    /// In the bucket of the futex it queued on.
    Home,
    /// In another bucket: a requeue moved it.
    Moved,
    /// Nowhere: a wake had taken it out.
    Gone,
}

/// Buckets for a single thread of control (the host tests): plain cells, no locks, and nodes made on demand for the threads the test names.
#[cfg(not(target_os = "none"))] // (host tests only: the kernel makes no node but its threads')
pub struct LocalBuckets(
    Vec<core::cell::RefCell<Futexes>>,
    core::cell::RefCell<Arena>,
);

#[cfg(not(target_os = "none"))] // (host tests only: the kernel makes no node but its threads')
impl LocalBuckets {
    /// The least a table has: `MIN_BUCKETS`.
    pub fn new() -> Self {
        Self::with_buckets(MIN_BUCKETS)
    }

    /// `n` buckets (a power of two).
    pub fn with_buckets(n: usize) -> Self {
        assert!(n.is_power_of_two(), "the bucket count is a power of two");
        LocalBuckets(
            (0..n)
                .map(|b| core::cell::RefCell::new(Futexes::at(b as u32)))
                .collect(),
            core::cell::RefCell::new(Arena::new()),
        )
    }

    /// The node of thread `tid` (made the first time).
    pub fn node_of(&self, tid: Waiter) -> &'static FutexNode {
        self.1.borrow_mut().node_for(tid)
    }
}

#[cfg(not(target_os = "none"))] // (host tests only: the kernel makes no node but its threads')
impl Default for LocalBuckets {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(not(target_os = "none"))] // (host tests only: the kernel makes no node but its threads')
impl Nodes for LocalBuckets {
    fn node(&self, id: NodeId) -> &FutexNode {
        self.1.borrow().named(id)
    }
}

#[cfg(not(target_os = "none"))] // (host tests only: the kernel makes no node but its threads')
impl Buckets for LocalBuckets {
    type N = LocalBuckets;

    fn nodes(&self) -> &LocalBuckets {
        self
    }

    fn count(&self) -> usize {
        self.0.len()
    }

    #[allow(clippy::indexing_slicing)] // INVARIANT: b < count(), the length of the vector
    fn with<R>(&self, b: usize, f: impl FnOnce(&mut Futexes) -> R) -> R {
        f(&mut self.0[b].borrow_mut())
    }
}

/// The plain table of the host tests, by thread id (the nodes are made as threads are named).
#[cfg(not(target_os = "none"))] // (host tests only: the kernel makes no node but its threads')
impl FutexTable<LocalBuckets> {
    /// Queue thread `who` on `key` for every bit if `check` says yes.
    pub fn wait_if(&self, key: impl Into<Key>, who: Waiter, check: impl FnOnce() -> bool) -> bool {
        let node = self.buckets.node_of(who);
        self.enqueue_if(key.into(), ALL_BITS, node, check)
    }

    /// Queue thread `who` on `key` for the bits `mask`.
    pub fn wait_masked(&self, key: impl Into<Key>, mask: u32, who: Waiter) {
        let node = self.buckets.node_of(who);
        assert!(self.enqueue_if(key.into(), mask, node, || true));
    }

    /// Queue thread `who` on `key` unconditionally, every bit.
    pub fn wait(&self, key: impl Into<Key>, who: Waiter) {
        self.wait_masked(key, ALL_BITS, who);
    }

    /// Wake up to `count` sleepers on `key`, oldest first; they leave the table.
    pub fn wake(&self, key: impl Into<Key>, count: u64) -> Vec<Waiter> {
        let mut out = Vec::new();
        self.wake_with(key, count, ALL_BITS, |p| out.extend_from_slice(p));
        out
    }

    /// `who`, which sleeps on `key`, stops sleeping (a test hook): true if it was in the table.
    pub fn forget(&self, key: impl Into<Key>, who: Waiter) -> bool {
        self.leave(key.into(), self.buckets.node_of(who))
    }

    /// The node of thread `who` (made the first time).
    pub fn node_of(&self, who: Waiter) -> &'static FutexNode {
        self.buckets.node_of(who)
    }

    /// Is `who` still asleep?
    pub fn contains(&self, who: Waiter) -> bool {
        self.buckets.node_of(who).is_queued()
    }
}

#[cfg(all(test, not(any(loom, shuttle))))]
mod tests {
    use super::*;
    use alloc::vec;

    /// A bucket with its nodes: the threads named are given nodes.
    struct Rig {
        f: Futexes,
        a: Arena,
    }

    impl Rig {
        fn new() -> Rig {
            Rig {
                f: Futexes::new(),
                a: Arena::new(),
            }
        }
        fn wait(&mut self, key: impl Into<Key>, who: Waiter) {
            let node = self.a.node_for(who);
            self.f.enqueue(&self.a, key.into(), ALL_BITS, node);
        }
        fn wake(&mut self, key: impl Into<Key>, n: u64) -> Vec<Waiter> {
            let r = self.f.wake(&self.a, key.into(), n);
            self.f.audit(&self.a).unwrap();
            r
        }
        fn leave(&mut self, who: Waiter) -> bool {
            let node = self.a.node_for(who);
            let r = self.f.leave_node(&self.a, node);
            self.f.audit(&self.a).unwrap();
            r
        }
    }

    #[test]
    fn wake_is_fifo_counted_and_keyed() {
        let mut r = Rig::new();
        for w in 1..=3 {
            r.wait((7, 0x1000), w);
        }
        r.wait((8, 0x1000), 9);
        assert_eq!(r.wake((7, 0x2000), 5), Vec::<u64>::new(), "another address");
        assert_eq!(r.wake((9, 0x1000), 5), Vec::<u64>::new(), "another process");
        assert_eq!(
            r.wake((7, 0x1000), 2),
            [1, 2],
            "oldest first, only as many as asked"
        );
        assert!(r.a.get(3).unwrap().is_queued() && !r.a.get(1).unwrap().is_queued());
        assert_eq!(r.wake((7, 0x1000), 0), Vec::<u64>::new());
        assert_eq!(r.wake((7, 0x1000), 9), [3]);
        assert_eq!(r.f.len(&r.a), 1);
        assert_eq!(r.wake((8, 0x1000), 1), [9]);
        assert_eq!(r.f.len(&r.a), 0);
    }

    #[test]
    fn a_sleeper_leaves_from_the_middle_and_the_queue_stays_whole() {
        let mut r = Rig::new();
        for w in [10, 11, 12] {
            r.wait((1, 4), w);
        }
        assert!(r.leave(11));
        assert!(!r.leave(11), "already gone");
        assert_eq!(r.wake((1, 4), 9), [10, 12]);
    }

    /// NR10: the oldest waiter of a key is its head; when it leaves the next one takes its place in the bucket's list and the queue keeps its order.
    #[test]
    fn the_head_leaves_and_the_next_waiter_becomes_the_head_in_order() {
        let mut r = Rig::new();
        let (k1, k2) = (Key::private(1, 4), Key::private(1, 8));
        for w in [1, 2, 3] {
            r.wait(k1, w);
        }
        r.wait(k2, 4);
        for w in [5, 6] {
            r.wait(k1, w);
        }
        assert!(r.leave(1), "the head");
        assert_eq!(r.f.order_on(&r.a, k1), [2, 3, 5, 6]);
        assert!(r.a.get(2).unwrap().is_head() && !r.a.get(3).unwrap().is_head());
        assert!(r.leave(2), "and again");
        assert!(r.leave(6), "the tail");
        r.wait(k1, 7);
        assert_eq!(r.f.order_on(&r.a, k1), [3, 5, 7]);
        assert_eq!(r.f.order_on(&r.a, k2), [4]);
        assert_eq!(r.wake(k1, 1), [3]);
        assert_eq!(r.wake(k1, 9), [5, 7]);
        assert_eq!(r.wake(k2, 9), [4]);
    }

    #[test]
    fn a_thread_waits_on_one_address_at_a_time_and_a_node_is_reused_after_a_wake() {
        let mut r = Rig::new();
        r.wait((1, 4), 5);
        assert_eq!(r.wake((1, 4), 9), [5]);
        r.wait((1, 8), 5);
        assert_eq!(r.wake((1, 4), 9), Vec::<u64>::new(), "it moved on");
        assert_eq!(r.wake((1, 8), 9), [5]);
    }

    #[test]
    fn the_table_keys_every_operation_to_its_bucket() {
        let t = FutexTable::new(LocalBuckets::new());
        // words that hash apart and words that collide behave the same: a key is a (process, address), never a bucket
        let keys: Vec<Key> = (0..300u64)
            .map(|i| Key::private(1 + i % 3, 0x1000 + 4 * i))
            .collect();
        for (i, &k) in keys.iter().enumerate() {
            assert!(t.wait_if(k, i as u64, || true));
        }
        assert_eq!(t.len(), keys.len());
        let used: alloc::collections::BTreeSet<usize> =
            keys.iter().map(|&k| t.bucket_of(k)).collect();
        assert!(
            used.len() > MIN_BUCKETS / 2,
            "the hash spreads: {}",
            used.len()
        );
        assert!(
            !t.wait_if((1, 8), 999, || false),
            "a refused check queues nothing"
        );
        for (i, &k) in keys.iter().enumerate() {
            assert!(t.contains(i as u64));
            assert_eq!(t.wake(k, 5), [i as u64], "only its own word's sleeper");
        }
        assert!(t.is_empty());
    }

    #[test]
    fn a_wake_runs_its_action_with_the_sleepers_it_took() {
        let t = FutexTable::new(LocalBuckets::new());
        t.wait((1, 4), 7);
        t.wait((1, 4), 8);
        let mut seen: Vec<u64> = Vec::new();
        assert_eq!(
            t.wake_with((1, 4), 1, ALL_BITS, |w| seen.extend_from_slice(w)),
            1
        );
        assert_eq!(seen, [7]);
        assert_eq!(
            t.wake_with((1, 4), 5, ALL_BITS, |w| seen.extend_from_slice(w)),
            1
        );
        assert_eq!(seen, [7, 8]);
        assert_eq!(
            t.wake_with((1, 4), 5, ALL_BITS, |_| panic!("nobody left")),
            0
        );
    }

    /// A queue of many sleepers keeps its order through wakes of one, removals and new sleepers, and a wake of all of them hands them out a batch at a time.
    #[test]
    fn a_long_queue_stays_in_order() {
        let mut r = Rig::new();
        let key = Key::private(1, 0x40);
        let n = 100u64;
        let mut model: alloc::collections::VecDeque<u64> = alloc::collections::VecDeque::new();
        for w in 0..n {
            r.wait(key, w);
            model.push_back(w);
        }
        for round in 0..n / 2 {
            assert_eq!(r.wake(key, 1), [model.pop_front().unwrap()]);
            if round % 7 == 0 {
                let gone = model[model.len() / 2];
                assert!(r.leave(gone));
                model.retain(|&w| w != gone);
            }
            if round % 3 == 0 {
                let w = n + round;
                r.wait(key, w);
                model.push_back(w);
            }
        }
        let mut batches = 0;
        let mut seen = Vec::new();
        let woken = r.f.wake_into(&r.a, key, u64::MAX, ALL_BITS, &mut |p| {
            batches += 1;
            seen.extend_from_slice(p);
        });
        assert_eq!(woken, model.len());
        assert!(batches > 1, "handed out a batch at a time");
        assert_eq!(seen, model.into_iter().collect::<Vec<_>>());
        assert_eq!(r.f.len(&r.a), 0);
    }

    /// A requeue moves nodes with no allocation, in order, to the end of the other key's queue, and the node says its new bucket.
    #[test]
    fn a_requeue_onto_the_same_futex_moves_nothing() {
        let t = FutexTable::new(LocalBuckets::with_buckets(64));
        let a = Key::private(1, 0x1000);
        for w in 1..=3 {
            t.wait(a, w);
        }
        assert_eq!(
            t.requeue((a, a), (1, u64::MAX), || true, |_| {}),
            Some((1, 0))
        );
        assert_eq!(t.len(), 2);
    }

    #[test]
    fn a_requeue_moves_the_oldest_in_order_and_the_node_knows_its_bucket() {
        let t = FutexTable::new(LocalBuckets::with_buckets(256));
        let (a, b) = (Key::private(1, 0x1000), Key::private(1, 0x2040));
        assert_ne!(t.bucket_of(a), t.bucket_of(b), "two buckets");
        for w in 1..=5 {
            t.wait(a, w);
        }
        t.wait(b, 9);
        let mut woken = vec![];
        assert_eq!(
            t.requeue((a, b), (1, 3), || true, |p| woken.extend_from_slice(p)),
            Some((1, 3))
        );
        assert_eq!(woken, [1]);
        for w in [2, 3, 4] {
            assert_eq!(t.buckets_ref().node_of(w).bucket(), t.bucket_of(b), "{w}");
            assert_eq!(t.buckets_ref().node_of(w).key(), b);
        }
        assert_eq!(t.buckets_ref().node_of(5).bucket(), t.bucket_of(a));
        assert_eq!(
            t.wake(b, 9),
            [9, 2, 3, 4],
            "after the sleeper that was there"
        );
        assert_eq!(t.wake(a, 9), [5]);
        assert_eq!(
            t.requeue((a, b), (0, 1), || false, |_| {}),
            None,
            "a refused check does nothing"
        );
    }

    #[test]
    fn a_moved_sleeper_leaves_from_its_new_bucket() {
        let t = FutexTable::new(LocalBuckets::with_buckets(256));
        let (a, b) = (Key::private(1, 0x1000), Key::private(1, 0x2040));
        t.wait(a, 1);
        assert_eq!(t.requeue((a, b), (0, 1), || true, |_| {}), Some((0, 1)));
        let node = t.buckets_ref().node_of(1);
        assert!(t.still_queued(node));
        assert_eq!(t.leave_at(a, node), Left::Moved);
        assert!(!t.still_queued(node));
        assert_eq!(t.leave_at(a, node), Left::Gone);
        assert!(t.is_empty());
    }

    #[test]
    fn the_bucket_count_follows_the_harts_in_powers_of_two() {
        assert_eq!(buckets_for(0), 64);
        assert_eq!(buckets_for(1), 64);
        assert_eq!(buckets_for(4), 64);
        assert_eq!(buckets_for(5), 128);
        assert_eq!(buckets_for(16), 256);
        assert_eq!(buckets_for(64), 1024);
        assert_eq!(buckets_for(4096), 65536);
        assert_eq!(buckets_for(1 << 40), 65536, "capped at OD279's 4096 harts");
        for h in 0..=300 {
            let n = buckets_for(h);
            assert!(n.is_power_of_two() && n >= 64 && n >= 16 * h);
        }
    }
}
