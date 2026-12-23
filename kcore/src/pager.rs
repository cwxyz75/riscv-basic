//! The rules of pager-backed memory (MM9, KERNEL-V1-SPEC 4.4; OMM1; AVR1): which page of a pager's VMOs is asked for, which threads wait for it, and what
//! ends a wait. Pure: the kernel blocks and wakes the threads, keeps the index (`klock::waitlist::WaitIndex`, an intrusive tree of nodes on the waiters' own
//! stacks, under the pager object's `OBJ`) and writes the request messages; this decides what is requested (once per page, not once per waiter), who a
//! supply, a failure or the pager's death ends, and that every waiter is ended exactly once.
//!
//! **The index** (AVR1, OD416). A pager's waiters are not a list that every rule walks. They are an **ordered map of page entries** keyed by
//! `(VMO uid, page)`: a red-black tree with parent links (no recursion, no allocation), whose nodes are the waiters' own records. The first waiter of a
//! page is the tree's node for it (the *entry*); the later waiters of the same page hang with it on a circular doubly linked **ring** in arrival order.
//! When the entry leaves and the ring is not empty, the next waiter takes its place in the tree in O(1) (the same key: a node replacement, no
//! rebalancing). The request state ([`REQ_NONE`], [`REQ_UNSENT`], [`REQ_SENDING`]) belongs to the entry, and a hand-over carries it. The entries whose request
//! is unsent are also on a first-come doubly linked list, and the one being written is remembered by the head (`sending`).
//!
//! Costs (n pages waited for at the pager): [`link`] and [`cancel`] O(log n); [`claim`], [`claim_done`], [`has_unsent`], [`count`] and [`pending_pages`] O(1);
//! [`end_range`] O(log n + waiters ended), in batches of [`BATCH`] a hold. No rule walks every waiter: each ender names a key range.
//!
//! The rules are functions over [`Waiters`], an abstract arena of waiter records (a node is a nonzero word, 0 is none), so the host tests run them over an
//! arena of their own ([`ArenaWaiters`]) and over the real intrusive records alike.
//!
//! * **Once per page.** The first waiter of `(vmo, page)` links with its request **unsent**; a later one joins the ring with **none**.
//! * **First come.** A flusher [`claim`]s the first unsent request (it becomes **sending**), writes it with no lock held, and says how it went
//!   ([`claim_done`]): written (none) or not (unsent again, at the front: the channel is full). One claim at a time per pager: a second flusher stops, so the
//!   requests go out in the order they were made.
//! * **Cancel** (killed, interrupted): the node leaves; a request it carried (unsent or sending) passes to the next waiter of the page, if one.
//! * **End** (a supply, a failure, the pager's death, a shrink, a swap answer, a write that frees room): the waiters of the named pages leave, each with its
//!   result stored **last** (`Release`); their threads are copied out in batches of [`BATCH`] for the ender to wake once it let go of the lock. The ender never
//!   touches a node after its result: the waiter may free it as soon as it sees one.

use crate::aspace::VmoRef;
use crate::sched::Tid;
use crate::sync::{AtomicU32, AtomicU64, Ordering};
use abi::status::Status;
use core::sync::atomic::{AtomicBool, AtomicUsize};

/// A request for the pager: the pages of `vmo` from `page`, one page (the pager may supply more).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Request {
    pub pager: u64,
    pub vmo: VmoRef,
    pub page: u64,
}

/// How a wait ended.
pub type Outcome = Result<(), Status>;

/// The key space of a wait for a **grant** (STR2): the wait of a stream write that needs the file's pager to allow growth past its limit is kept in the pager's one index under the key
/// `(VMO uid, GRANT_KEY + page)`, where `page` is the first page past the limit. A wait for a page's contents has a page below the VMO's size, which is below 2^26, so the two kinds of
/// wait never share a key: a grant's request is its own entry (sent once per key, in the order made), and a supply or a failure of pages never ends it, nor a grant a wait for a page.
/// (The pager object is sized to its largest body: a second head for the grants would not fit its cell, and one index with disjoint keys has the same rules.)
pub const GRANT_KEY: u64 = 1 << 62;

/// A node's request: none (a later waiter of a page already asked for, or a request written).
pub const REQ_NONE: u8 = 0;
/// A node's request: not written yet (the oldest waiter of its page, or one a cancel passed it to).
pub const REQ_UNSENT: u8 = 1;
/// A node's request: claimed by a flusher that writes it with no lock held.
pub const REQ_SENDING: u8 = 2;

/// The threads an ender copies out per hold of the pager's lock (it wakes them with the lock let go, then takes it again for the next).
pub const BATCH: usize = 16;

/// A wait's result word: 0 waiting, 1 supplied, `2 + |status code|` failed.
pub fn encode(o: Outcome) -> u32 {
    match o {
        Ok(()) => 1,
        Err(s) => (i64::from(s.code()).unsigned_abs() as u32).saturating_add(2),
    }
}

/// The outcome a result word says (`None`: still waiting).
pub fn decode(r: u32) -> Option<Outcome> {
    match r {
        0 => None,
        1 => Some(Ok(())),
        n => {
            let code = i32::try_from(n.saturating_sub(2))
                .map(|c| c.saturating_neg())
                .unwrap_or(i32::MIN);
            Some(Err(Status::from_code(code).unwrap_or(Status::BadState)))
        }
    }
}

/// A field of a waiter's record that the index keeps (`Waiters::get`, `Waiters::set`): plain words, written only under the pager's lock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(usize)]
pub enum Field {
    /// The tree: parent, left and right child (an **entry** only; 0: none).
    Parent = 0,
    Left,
    Right,
    /// The ring of the waiters of one page, in arrival order, the entry in it: the next and the previous waiter (a lone waiter names itself).
    RingNext,
    RingPrev,
    /// The list of the entries whose request is unsent, first come first: the next and the previous entry (an entry whose request is unsent only).
    UNext,
    UPrev,
    /// An entry's flags (a tree node's): bit 0 is 1 for a red node; [`CALL_WAITS`] and [`SENT_AS_FAULT`] say what the fifth word of its GRANT request is (STR10). They share the word so that a record stays
    /// as small as it was (KT13: a pager wait's frame), and a hand-over of the entry (`tree_replace`) carries them with the colour.
    Red,
    /// 1: this waiter is its page's entry, the node in the tree.
    InTree,
    /// The entry's request ([`REQ_NONE`], [`REQ_UNSENT`], [`REQ_SENDING`]).
    Req,
}

/// The number of [`Field`]s.
pub const FIELDS: usize = 10;

/// [`Field::Red`] bit: a call (a stream write, not a fault) waits on this key, now or since the entry was made. Sticky for as long as the entry lives: a request that says "a call waits" for a key a call has left is
/// the safe side (the server answers a call's request at once).
pub const CALL_WAITS: usize = 2;
/// [`Field::Red`] bit: the request last written (or being written) for this key said fault (its fifth word was 1). A call that joins a key with this bit set makes the entry's request unsent again, so that the server
/// sees a second request with 0: a server that leaves a fault's request while it makes room must not leave the one a kernel call waits on (OD451).
pub const SENT_AS_FAULT: usize = 4;
/// [`Field::Red`] bit: the key's request is being written (it is [`REQ_SENDING`]) and a refusal that ended its call waiters (`end_calls_pages`) left faults waiting: when its writer is done the request is written
/// again, as a fault's (STR10, B3). Set only while a request is being written; [`claim`] clears it (also from an entry left unsent by a [`claim_done`] that did not write it).
pub const ASK_AGAIN: usize = 8;

/// One waiting thread's record: on its own stack for the length of its wait (`pager_wait`), linked into its pager's index and unlinked only under the
/// pager's `OBJ`, and never freed while linked (the waiter's exit always unlinks it, or finds it unlinked by an ender: its result is set). The index's words
/// are written only under that lock (atomics read `Relaxed`, so the record is `Sync`); the result is the one word the waiter reads without it (`Acquire`,
/// after the ender's `Release`).
pub struct WaitNode {
    tid: Tid,
    /// The page waited for: the VMO's place and uid and the page. Fixed for a thread's wait; a read request's changes between its waits (written by its stepper
    /// while the node is linked nowhere).
    vmo_id: AtomicU64,
    vmo_uid: AtomicU64,
    page: AtomicU64,
    result: AtomicU32,
    /// The run of pages from `page` the waiter's call needs (NR1; 1 for a fault): the length of the request the entry carries, in pages.
    run: u32,
    /// A fault made the wait (a mapped store, or a kernel copy into a mapped page), not a call's own transfer (STR26, item 5): the fifth word of the GRANT request this node carries. A fault has nobody to
    /// answer, so the server may leave its request while it makes room; a call's it answers at once.
    fault: bool,
    words: [AtomicUsize; FIELDS],
    linked: AtomicBool,
    /// The waiter's effective priority when it began its wait (AVR6, F3): what the starved mark of its area carries when its read finds no frame, so that the
    /// memory worker's unit is lifted to it (CONCURRENCY rule 3). 0 for a record made without one.
    prio: u8,
    /// A read request's record (AVR2): its address, 0 for a thread's wait. The enders of the index do not wake a request's `tid`: they hand its record to
    /// the step.
    req: AtomicUsize,
    /// A read request's state word (AVR2, INVARIANTS AR1); a thread's node never moves it.
    word: crate::aread::Word,
}

impl core::fmt::Debug for WaitNode {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("WaitNode")
    }
}

impl WaitNode {
    /// The record of thread `tid`'s wait for `page` of `vmo` (linked by nobody yet).
    pub fn new(tid: Tid, vmo: VmoRef, page: u64) -> WaitNode {
        WaitNode::with_prio(tid, vmo, page, 0)
    }

    /// The record with the waiter's effective priority (AVR6, F3: taken before the link, with no lock held). Built in place: no second copy of the record on a stack.
    pub fn with_prio(tid: Tid, vmo: VmoRef, page: u64, prio: u8) -> WaitNode {
        WaitNode {
            tid,
            vmo_id: AtomicU64::new(vmo.id),
            vmo_uid: AtomicU64::new(vmo.uid),
            page: AtomicU64::new(page),
            result: AtomicU32::new(0),
            run: 1,
            fault: false,
            words: [const { AtomicUsize::new(0) }; FIELDS],
            linked: AtomicBool::new(false),
            prio,
            req: AtomicUsize::new(0),
            word: crate::aread::Word::new(),
        }
    }

    /// The run of pages from the waited-for page that the request this node carries asks for (NR1): at least 1 (set before the node is linked).
    pub fn set_run(&mut self, pages: u32) {
        self.run = pages.max(1);
    }

    /// The run of pages the node's call needs from its page on (1 unless [`WaitNode::set_run`]).
    pub fn run(&self) -> u32 {
        self.run
    }

    /// The wait is a fault's (STR26, item 5): set before the node is linked.
    pub fn set_fault(&mut self, fault: bool) {
        self.fault = fault;
    }

    /// Did a fault make the wait (false unless [`WaitNode::set_fault`])?
    pub fn fault(&self) -> bool {
        self.fault
    }

    /// The node of a read request made by thread `tid` at priority `prio` (AVR2): the key is set by [`WaitNode::set_key`] before each registration, and the
    /// record's address by [`WaitNode::set_req`] once the record is in its cell.
    pub fn request(tid: Tid, prio: u8) -> WaitNode {
        let mut n = WaitNode::with_prio(tid, VmoRef::NONE, 0, prio);
        n.word = crate::aread::Word::stepping();
        n
    }

    /// The request's record address (0: a thread's node).
    pub fn req(&self) -> usize {
        self.req.load(core::sync::atomic::Ordering::Relaxed)
    }

    /// Name the request's record (before the node is shared).
    pub fn set_req(&self, addr: usize) {
        self.req.store(addr, core::sync::atomic::Ordering::Relaxed);
    }

    /// The state word (a request's).
    pub fn state_word(&self) -> &crate::aread::Word {
        &self.word
    }

    /// Set the page the node waits for (a request's stepper, with the node linked nowhere: under the pager's `OBJ`, before the link).
    pub fn set_key(&self, vmo: VmoRef, page: u64) {
        self.vmo_id
            .store(vmo.id, core::sync::atomic::Ordering::Relaxed);
        self.vmo_uid
            .store(vmo.uid, core::sync::atomic::Ordering::Relaxed);
        self.page.store(page, core::sync::atomic::Ordering::Relaxed);
    }

    /// The waiter's effective priority when it began its wait.
    pub fn prio(&self) -> u8 {
        self.prio
    }

    /// The waiting thread.
    pub fn tid(&self) -> Tid {
        self.tid
    }

    /// The page waited for: `(vmo, page)`.
    pub fn key(&self) -> (VmoRef, u64) {
        let o = core::sync::atomic::Ordering::Relaxed;
        (
            VmoRef {
                id: self.vmo_id.load(o),
                uid: self.vmo_uid.load(o),
            },
            self.page.load(o),
        )
    }

    /// How the wait ended, if it has (`Acquire`: what the ender wrote before its store is seen; the node is unlinked and the waiter's own once this is
    /// `Some`).
    pub fn result(&self) -> Option<Outcome> {
        decode(self.result.load(Ordering::Acquire))
    }

    /// A request's stepper, which owns the request (STEPPING) and has read the result: clear it for the next wait.
    pub fn clear_result(&self) {
        self.result.store(0, Ordering::Relaxed);
    }

    /// The raw result word (`Acquire`).
    pub fn result_word(&self) -> u32 {
        self.result.load(Ordering::Acquire)
    }

    /// The ender's store: the last touch of a **thread's** node by anyone but its owner (`Release`).
    pub fn set_result(&self, r: u32) {
        self.result.store(r, Ordering::Release);
    }

    /// The ender's end of the wait, under the pager's lock, the node already unlinked: a thread's node gets its result (the last touch); a request's
    /// gets it too, and its word goes `REGISTERED -> STEPPING` (AR1): the ender owns the request now, and its step reads the result.
    pub fn end(&self, r: u32) {
        self.set_result(r);
        if self.req() != 0 {
            self.word.take();
        }
    }

    /// An index word (under the pager's lock).
    pub fn word(&self, f: Field) -> usize {
        self.words
            .get(f as usize)
            .map_or(0, |w| w.load(core::sync::atomic::Ordering::Relaxed))
    }

    /// Set an index word (under the pager's lock).
    pub fn set_word(&self, f: Field, v: usize) {
        if let Some(w) = self.words.get(f as usize) {
            w.store(v, core::sync::atomic::Ordering::Relaxed);
        }
    }

    /// Is the node on an index (under the pager's lock; and by its owner's drop, as a check)?
    pub fn is_linked(&self) -> bool {
        self.linked.load(core::sync::atomic::Ordering::Acquire)
    }

    /// Mark the node on an index or off it. For the index's code, under the pager's lock.
    pub fn set_linked(&self, on: bool) {
        self.linked.store(on, core::sync::atomic::Ordering::Release);
    }
}

impl Drop for WaitNode {
    /// A node is never freed while it is linked (the index would reach freed memory): a waiter that left without unlinking is a kernel bug, stopped here.
    fn drop(&mut self) {
        assert!(
            !self.linked.load(core::sync::atomic::Ordering::Acquire),
            "a pager waiter's node was freed while linked"
        );
    }
}

/// The head of a list of nodes that live on their owners' stacks (`klock::waitlist::WaitList`: a walk's fence sleepers, `crate::fence::FenceSleeper`): the
/// first and the last node's addresses (0: empty). Plain words: the list's code turns them back into nodes.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct WaitHead {
    pub first: usize,
    pub last: usize,
}

impl WaitHead {
    /// An empty list.
    pub const fn new() -> WaitHead {
        WaitHead { first: 0, last: 0 }
    }

    /// No node linked.
    pub fn is_empty(&self) -> bool {
        self.first == 0
    }
}

/// A record of an intrusive list whose nodes live on their owners' stacks (`klock::waitlist::WaitList`): a walk's sleeper (`crate::fence::FenceSleeper`). The
/// links are the neighbours' addresses (0: none), written only under the lock that guards the list's head ([`WaitHead`]).
pub trait ListNode {
    /// The address of the previous node (0: none).
    fn prev(&self) -> usize;
    /// The address of the next node (0: none).
    fn next(&self) -> usize;
    /// Set the previous link.
    fn set_prev(&self, a: usize);
    /// Set the next link.
    fn set_next(&self, a: usize);
    /// Is the node on a list?
    fn is_linked(&self) -> bool;
    /// Mark the node on a list or off it.
    fn set_linked(&self, on: bool);
}

/// A pager's index of waiters: the words of its head, in the pager object's body under its `OBJ`. Nodes are named by their addresses (0: none).
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct PagerIndex {
    /// The tree's root entry.
    pub root: usize,
    /// The first and the last entry whose request is unsent.
    pub ufirst: usize,
    pub ulast: usize,
    /// The entry whose request a flusher is writing (0: none, or its page's waiters all left meanwhile).
    pub sending: usize,
    /// How many waiters are linked, and how many pages they ask for.
    pub waiters: usize,
    pub pages: usize,
    /// A flusher holds the pager's claim of a request it is writing.
    pub claimed: bool,
    /// A flusher was turned away while the claim was held (AVR1): the holder, when it gives the claim back, looks again (`claim_done`
    /// says so): a reader's flush that finds the room just as the holder's last try was refused must not be lost.
    pub again: bool,
    /// The stall report's diagnostic (T370): the status code of the last request write on the pager's channel (0: written; `i32::MIN`: none yet). Never read by a decision.
    pub last_write: i32,
    /// How many linked waiters have each effective priority (`Waiters::prio`, 63 for anything above), and which priorities have any (AVR6b, F3): a swap area
    /// first marked starved carries the best of its waiters, whichever waiter's request the flusher claimed, and it falls when the waiter that had it leaves
    /// (CONCURRENCY rule 3: inheritance, not a lift that outlives its cause). O(1) to link, unlink and read.
    pub prios: PrioCounts,
}

/// The counts of [`PagerIndex::prios`]: a byte a priority (the object is as large as its largest body: every kernel object is charged for it). A level that
/// 255 waiters reached is **sticky**: it stays set until the index is empty (a lift too high for a while, never too low).
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct PrioCounts {
    n: [u8; 64],
    bits: u64,
    sticky: u64,
}

impl PrioCounts {
    const fn new() -> PrioCounts {
        PrioCounts {
            n: [0; 64],
            bits: 0,
            sticky: 0,
        }
    }

    fn up(&mut self, prio: u8) {
        let i = usize::from(prio.min(63));
        if let Some(c) = self.n.get_mut(i) {
            if *c == u8::MAX {
                self.sticky |= 1u64 << i;
            } else {
                *c = c.saturating_add(1);
            }
            self.bits |= 1u64 << i;
        }
    }

    fn down(&mut self, prio: u8) {
        let i = usize::from(prio.min(63));
        if self.sticky & (1u64 << i) != 0 {
            return;
        }
        if let Some(c) = self.n.get_mut(i) {
            *c = c.saturating_sub(1);
            if *c == 0 {
                self.bits &= !(1u64 << i);
            }
        }
    }

    /// The best priority with a waiter, 0 with none.
    pub fn best(&self) -> u8 {
        if self.bits == 0 {
            0
        } else {
            // (63 - leading zeros: the highest set bit)
            u8::try_from(63u32.saturating_sub(self.bits.leading_zeros())).unwrap_or(0)
        }
    }
}

/// (By hand: the derived `Debug` of a struct of eleven fields is a frame over the limit, KT13; the fields that only the reports read are left out.)
impl core::fmt::Debug for PagerIndex {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("PagerIndex")
            .field("root", &self.root)
            .field("ufirst", &self.ufirst)
            .field("ulast", &self.ulast)
            .field("sending", &self.sending)
            .field("waiters", &self.waiters)
            .field("pages", &self.pages)
            .field("claimed", &self.claimed)
            .finish_non_exhaustive()
    }
}

impl Default for PagerIndex {
    fn default() -> PagerIndex {
        PagerIndex::new()
    }
}

impl PagerIndex {
    /// An empty index.
    pub const fn new() -> PagerIndex {
        PagerIndex {
            root: 0,
            ufirst: 0,
            ulast: 0,
            sending: 0,
            waiters: 0,
            pages: 0,
            claimed: false,
            again: false,
            last_write: i32::MIN,
            prios: PrioCounts::new(),
        }
    }

    /// No waiter linked.
    pub fn is_empty(&self) -> bool {
        self.root == 0
    }
}

/// An arena of waiter records and the head of the pager's index over them: the rules below run over it (the kernel's is `klock::waitlist::WaitIndex`, a
/// host test's [`ArenaWaiters`]). A record is named by a **nonzero word** (0 is none). Every id given to a method is one the arena handed out; the index
/// owns the words of [`Field`] of the records linked in it.
pub trait Waiters {
    /// The head of the index.
    fn head(&self) -> &PagerIndex;
    /// The head of the index, to change.
    fn head_mut(&mut self) -> &mut PagerIndex;
    /// A word of record `id`.
    fn get(&self, id: usize, f: Field) -> usize;
    /// Set a word of record `id`.
    fn set(&mut self, id: usize, f: Field, v: usize);
    /// The record's thread and page: `(tid, vmo, page)`.
    fn info(&self, id: usize) -> (Tid, VmoRef, u64);
    /// The record of the read request the node belongs to (AVR2: its address), 0 for a thread's wait. An ender does not wake a request's thread: it hands the
    /// record to the step ([`Woken`]).
    fn req(&self, _id: usize) -> usize {
        0
    }
    /// The record's waiter's effective priority when it began its wait (0 where records carry none).
    fn prio(&self, _id: usize) -> u8 {
        0
    }
    /// The run of pages from its page that the record's waiter needs, which its request asks for (NR1; 1 where records carry none).
    fn run(&self, _id: usize) -> u32 {
        1
    }
    /// Did a fault make the record's wait (STR26, item 5: the fifth word of a GRANT request; false where records carry none)?
    fn fault(&self, _id: usize) -> bool {
        false
    }
    /// Mark the record linked (true) or not (false).
    fn mark_linked(&mut self, id: usize, on: bool);
    /// Store the result of `id`, which was unlinked: the last touch of a thread's record (a request's word also goes `REGISTERED -> STEPPING`, `WaitNode::end`).
    fn end(&mut self, id: usize, result: u32);
}

/// What an ender copies out of a waiter it ended: the thread to wake, or (`req` nonzero) the read request's record, which the ender's thread now owns
/// (`aread::Word::take`) and steps once the lock is let go (AVR2).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Woken {
    pub tid: Tid,
    pub req: usize,
}

/// The order of the index: `(VMO uid, page)`.
type Key = (u64, u64);

fn key_of<W: Waiters + ?Sized>(w: &W, id: usize) -> Key {
    let (_, v, p) = w.info(id);
    (v.uid, p)
}

fn red<W: Waiters + ?Sized>(w: &W, id: usize) -> bool {
    id != 0 && w.get(id, Field::Red) & 1 != 0
}

fn set_red<W: Waiters + ?Sized>(w: &mut W, id: usize, on: bool) {
    if id != 0 {
        let flags = w.get(id, Field::Red) & !1;
        w.set(id, Field::Red, flags | usize::from(on));
    }
}

fn set_parent<W: Waiters + ?Sized>(w: &mut W, id: usize, p: usize) {
    if id != 0 {
        w.set(id, Field::Parent, p);
    }
}

/// Make `child` take the place of `old` under `old`'s parent (or as the root). `child`'s own parent word is set; `old`'s links are not touched.
fn replace_child<W: Waiters + ?Sized>(w: &mut W, parent: usize, old: usize, child: usize) {
    if parent == 0 {
        w.head_mut().root = child;
    } else if w.get(parent, Field::Left) == old {
        w.set(parent, Field::Left, child);
    } else {
        w.set(parent, Field::Right, child);
    }
    set_parent(w, child, parent);
}

fn rotate_left<W: Waiters + ?Sized>(w: &mut W, x: usize) {
    let y = w.get(x, Field::Right);
    let yl = w.get(y, Field::Left);
    w.set(x, Field::Right, yl);
    set_parent(w, yl, x);
    let p = w.get(x, Field::Parent);
    replace_child(w, p, x, y);
    w.set(y, Field::Left, x);
    w.set(x, Field::Parent, y);
}

fn rotate_right<W: Waiters + ?Sized>(w: &mut W, x: usize) {
    let y = w.get(x, Field::Left);
    let yr = w.get(y, Field::Right);
    w.set(x, Field::Left, yr);
    set_parent(w, yr, x);
    let p = w.get(x, Field::Parent);
    replace_child(w, p, x, y);
    w.set(y, Field::Right, x);
    w.set(x, Field::Parent, y);
}

/// Restore the red-black rules after the red node `z` was inserted.
fn insert_fixup<W: Waiters + ?Sized>(w: &mut W, mut z: usize) {
    loop {
        let p = w.get(z, Field::Parent);
        if p == 0 || !red(w, p) {
            break;
        }
        let g = w.get(p, Field::Parent);
        if g == 0 {
            break;
        }
        let p_left = w.get(g, Field::Left) == p;
        let u = w.get(g, if p_left { Field::Right } else { Field::Left });
        if red(w, u) {
            set_red(w, p, false);
            set_red(w, u, false);
            set_red(w, g, true);
            z = g;
            continue;
        }
        let mut p = p;
        if p_left {
            if w.get(p, Field::Right) == z {
                z = p;
                rotate_left(w, z);
                p = w.get(z, Field::Parent);
            }
            set_red(w, p, false);
            set_red(w, g, true);
            rotate_right(w, g);
        } else {
            if w.get(p, Field::Left) == z {
                z = p;
                rotate_right(w, z);
                p = w.get(z, Field::Parent);
            }
            set_red(w, p, false);
            set_red(w, g, true);
            rotate_left(w, g);
        }
        break;
    }
    let r = w.head().root;
    set_red(w, r, false);
}

fn minimum<W: Waiters + ?Sized>(w: &W, mut x: usize) -> usize {
    loop {
        let l = w.get(x, Field::Left);
        if l == 0 {
            return x;
        }
        x = l;
    }
}

/// The entry after `x` in key order (0: none).
fn successor<W: Waiters + ?Sized>(w: &W, x: usize) -> usize {
    let r = w.get(x, Field::Right);
    if r != 0 {
        return minimum(w, r);
    }
    let mut c = x;
    let mut p = w.get(c, Field::Parent);
    while p != 0 && w.get(p, Field::Right) == c {
        c = p;
        p = w.get(p, Field::Parent);
    }
    p
}

/// Take entry `z` out of the tree, keeping the others' places (nodes are relinked, never copied: a name stays valid).
fn tree_remove<W: Waiters + ?Sized>(w: &mut W, z: usize) {
    let (zl, zr) = (w.get(z, Field::Left), w.get(z, Field::Right));
    let mut y_red = red(w, z);
    let x;
    let xp;
    if zl == 0 {
        x = zr;
        xp = w.get(z, Field::Parent);
        replace_child(w, xp, z, zr);
    } else if zr == 0 {
        x = zl;
        xp = w.get(z, Field::Parent);
        replace_child(w, xp, z, zl);
    } else {
        let y = minimum(w, zr);
        y_red = red(w, y);
        x = w.get(y, Field::Right);
        if w.get(y, Field::Parent) == z {
            xp = y;
        } else {
            xp = w.get(y, Field::Parent);
            replace_child(w, xp, y, x);
            w.set(y, Field::Right, zr);
            set_parent(w, zr, y);
        }
        let zp = w.get(z, Field::Parent);
        replace_child(w, zp, z, y);
        w.set(y, Field::Left, zl);
        set_parent(w, zl, y);
        let zred = red(w, z);
        set_red(w, y, zred);
    }
    if !y_red {
        delete_fixup(w, x, xp);
    }
}

/// Restore the red-black rules after a black node left: `x` (maybe 0) carries an extra black, `xp` is its parent.
fn delete_fixup<W: Waiters + ?Sized>(w: &mut W, mut x: usize, mut xp: usize) {
    while x != w.head().root && !red(w, x) {
        if xp == 0 {
            break;
        }
        let x_left = w.get(xp, Field::Left) == x;
        let (near, far) = if x_left {
            (Field::Left, Field::Right)
        } else {
            (Field::Right, Field::Left)
        };
        let mut s = w.get(xp, far);
        if red(w, s) {
            set_red(w, s, false);
            set_red(w, xp, true);
            if x_left {
                rotate_left(w, xp);
            } else {
                rotate_right(w, xp);
            }
            s = w.get(xp, far);
        }
        if s == 0 {
            // (not a valid tree: stop rather than loop)
            break;
        }
        let (sn, sf) = (w.get(s, near), w.get(s, far));
        if !red(w, sn) && !red(w, sf) {
            set_red(w, s, true);
            x = xp;
            xp = w.get(x, Field::Parent);
            continue;
        }
        if !red(w, sf) {
            set_red(w, sn, false);
            set_red(w, s, true);
            if x_left {
                rotate_right(w, s);
            } else {
                rotate_left(w, s);
            }
            s = w.get(xp, far);
        }
        let xr = red(w, xp);
        set_red(w, s, xr);
        set_red(w, xp, false);
        let sf = w.get(s, far);
        set_red(w, sf, false);
        if x_left {
            rotate_left(w, xp);
        } else {
            rotate_right(w, xp);
        }
        x = w.head().root;
        break;
    }
    set_red(w, x, false);
}

/// Make `new` (not in the tree) take the tree place of the entry `old`, with `old`'s colour: a replacement of the same key, nothing rebalanced.
fn tree_replace<W: Waiters + ?Sized>(w: &mut W, old: usize, new: usize) {
    let (p, l, r) = (
        w.get(old, Field::Parent),
        w.get(old, Field::Left),
        w.get(old, Field::Right),
    );
    let c = w.get(old, Field::Red);
    w.set(new, Field::Left, l);
    w.set(new, Field::Right, r);
    w.set(new, Field::Red, c);
    set_parent(w, l, new);
    set_parent(w, r, new);
    replace_child(w, p, old, new);
    w.set(new, Field::InTree, 1);
}

/// The unsent list, at the back (a new request) or at the front (a request that was not written: it is still the first).
fn unsent_push<W: Waiters + ?Sized>(w: &mut W, e: usize, front: bool) {
    let (f, l) = (w.head().ufirst, w.head().ulast);
    w.set(e, Field::Req, usize::from(REQ_UNSENT));
    if front {
        w.set(e, Field::UPrev, 0);
        w.set(e, Field::UNext, f);
        if f == 0 {
            w.head_mut().ulast = e;
        } else {
            w.set(f, Field::UPrev, e);
        }
        w.head_mut().ufirst = e;
    } else {
        w.set(e, Field::UNext, 0);
        w.set(e, Field::UPrev, l);
        if l == 0 {
            w.head_mut().ufirst = e;
        } else {
            w.set(l, Field::UNext, e);
        }
        w.head_mut().ulast = e;
    }
}

/// Take `e` off the unsent list (its request is no longer unsent: the caller sets it).
fn unsent_remove<W: Waiters + ?Sized>(w: &mut W, e: usize) {
    let (p, n) = (w.get(e, Field::UPrev), w.get(e, Field::UNext));
    if p == 0 {
        w.head_mut().ufirst = n;
    } else {
        w.set(p, Field::UNext, n);
    }
    if n == 0 {
        w.head_mut().ulast = p;
    } else {
        w.set(n, Field::UPrev, p);
    }
    w.set(e, Field::UPrev, 0);
    w.set(e, Field::UNext, 0);
}

/// `new` takes `old`'s place on the unsent list.
fn unsent_replace<W: Waiters + ?Sized>(w: &mut W, old: usize, new: usize) {
    let (p, n) = (w.get(old, Field::UPrev), w.get(old, Field::UNext));
    w.set(new, Field::UPrev, p);
    w.set(new, Field::UNext, n);
    if p == 0 {
        w.head_mut().ufirst = new;
    } else {
        w.set(p, Field::UNext, new);
    }
    if n == 0 {
        w.head_mut().ulast = new;
    } else {
        w.set(n, Field::UPrev, new);
    }
}

/// The words a record has when it is on no index (and when it links).
fn reset<W: Waiters + ?Sized>(w: &mut W, id: usize) {
    for f in [
        Field::Parent,
        Field::Left,
        Field::Right,
        Field::UNext,
        Field::UPrev,
        Field::Red,
        Field::InTree,
        Field::Req,
    ] {
        w.set(id, f, 0);
    }
    w.set(id, Field::RingNext, id);
    w.set(id, Field::RingPrev, id);
}

/// Link `id` (on no index) as the newest waiter of its page: with its request **unsent** when no linked waiter names its page (the first: its request is
/// to be written), with **none** otherwise. Whether it carries the request. O(log n).
pub fn link<W: Waiters + ?Sized>(w: &mut W, id: usize) -> bool {
    let key = key_of(w, id);
    reset(w, id);
    w.mark_linked(id, true);
    w.head_mut().waiters = w.head().waiters.saturating_add(1);
    let pr = w.prio(id);
    // (negative control `fault-prio-max-ever`: the best is the greatest priority seen since the index was last empty, as the first form was)
    if cfg!(feature = "fault-prio-max-ever") {
        if pr > w.head().prios.best() {
            w.head_mut().prios.up(pr);
        }
    } else {
        w.head_mut().prios.up(pr);
    }
    let mut cur = w.head().root;
    let (mut parent, mut left) = (0usize, false);
    while cur != 0 {
        let k = key_of(w, cur);
        if key == k {
            // (the page is asked for already: join the ring at its end)
            let tail = w.get(cur, Field::RingPrev);
            w.set(tail, Field::RingNext, id);
            w.set(id, Field::RingPrev, tail);
            w.set(id, Field::RingNext, cur);
            w.set(cur, Field::RingPrev, id);
            // (a call joins a key: the word of its request says so; one already written as a fault's is written again, so the server sees a call waiting)
            if !w.fault(id) {
                let c = w.get(cur, Field::Red);
                if c & CALL_WAITS == 0 {
                    w.set(cur, Field::Red, c | CALL_WAITS);
                }
                // (written as a fault's: written again, now with 0. One on its way is written again when its writer is done: `claim_done`)
                if c & SENT_AS_FAULT != 0
                    && w.get(cur, Field::Req) == usize::from(REQ_NONE)
                    && !cfg!(feature = "fault-pager-no-resend")
                {
                    w.set(cur, Field::Red, c & 1 | CALL_WAITS);
                    unsent_push(w, cur, false);
                }
            }
            return false;
        }
        parent = cur;
        left = key < k;
        cur = w.get(cur, if left { Field::Left } else { Field::Right });
    }
    w.set(id, Field::Parent, parent);
    if parent == 0 {
        w.head_mut().root = id;
    } else {
        w.set(parent, if left { Field::Left } else { Field::Right }, id);
    }
    w.set(id, Field::Red, 1);
    w.set(id, Field::InTree, 1);
    insert_fixup(w, id);
    unsent_push(w, id, false);
    w.head_mut().pages = w.head().pages.saturating_add(1);
    true
}

/// Take the linked waiter `id` off the index (no result stored). A request its entry carried (unsent, or sending: a flusher is writing it) passes to the
/// next waiter of its page, if one; with none, an unsent request is forgotten (nobody needs the page), and a sending one is the flusher's to finish.
fn unlink<W: Waiters + ?Sized>(w: &mut W, id: usize) -> bool {
    w.head_mut().waiters = w.head().waiters.saturating_sub(1);
    let pr = w.prio(id);
    if !cfg!(feature = "fault-prio-max-ever") {
        w.head_mut().prios.down(pr);
    }
    if w.head().waiters == 0 {
        // (empty: the sticky levels go too)
        w.head_mut().prios = PrioCounts::new();
    }
    let (p, n) = (w.get(id, Field::RingPrev), w.get(id, Field::RingNext));
    if w.get(id, Field::InTree) == 0 {
        w.set(p, Field::RingNext, n);
        w.set(n, Field::RingPrev, p);
        reset(w, id);
        w.mark_linked(id, false);
        return false;
    }
    let req = w.get(id, Field::Req);
    if n != id {
        // (the next waiter takes the entry's place, in the tree and on the unsent list, with its request)
        w.set(p, Field::RingNext, n);
        w.set(n, Field::RingPrev, p);
        tree_replace(w, id, n);
        // (negative control `fault-pager-no-handover`: the next waiter does not take the request)
        if !cfg!(feature = "fault-pager-no-handover") {
            w.set(n, Field::Req, req);
        }
        if req == usize::from(REQ_UNSENT) {
            unsent_replace(w, id, n);
        } else if req == usize::from(REQ_SENDING) {
            w.head_mut().sending = n;
        }
    } else {
        tree_remove(w, id);
        if req == usize::from(REQ_UNSENT) {
            unsent_remove(w, id);
        } else if req == usize::from(REQ_SENDING) {
            w.head_mut().sending = 0;
        }
        w.head_mut().pages = w.head().pages.saturating_sub(1);
    }
    reset(w, id);
    w.mark_linked(id, false);
    // (the entry's own leave: `n != id` is a ring with others in it, `n == id` was the last waiter of the key)
    n == id
}

/// The waiter `id` gives up (killed or interrupted): it leaves, and a request it carried passes to the next waiter of its page, if one. O(log n). `true` when it was the **last waiter of its key** (no
/// other waiter of `(vmo, page)` is linked: T394, the notice that a fault's wait ended is posted only then).
pub fn cancel<W: Waiters + ?Sized>(w: &mut W, id: usize) -> bool {
    unlink(w, id)
}

/// The flusher's claim: the first request not written ([`REQ_UNSENT`]) becomes [`REQ_SENDING`], and the pager's claim is taken; the request's `(vmo, page)`
/// to write with no lock held. `None` when a claim is held already (the order of the requests is kept: the holder writes the first first) or no request is
/// unsent. O(1).
pub fn claim<W: Waiters + ?Sized>(w: &mut W) -> Option<(VmoRef, u64)> {
    if w.head().claimed {
        // (AVR1: turned away while the holder writes (its request is the one waiting, and more may be): the holder is told when it gives the claim back, so that a flush that came for room it was just given is
        // not lost; one flag, so the holder looks again once however many were turned away)
        w.head_mut().again = true;
        return None;
    }
    let e = w.head().ufirst;
    if e == 0 {
        return None;
    }
    let (_, v, p) = w.info(e);
    // (the negative control `fault-pager-no-claim`: the request is copied and left unsent, so a second flusher writes it again)
    if !cfg!(feature = "fault-pager-no-claim") {
        unsent_remove(w, e);
        w.set(e, Field::Req, usize::from(REQ_SENDING));
        w.head_mut().sending = e;
        w.head_mut().claimed = true;
        // (the request's fifth word: fault only while no call waits on the key, from the first waiter's own fault)
        let c = w.get(e, Field::Red);
        let fault = w.fault(e) && c & CALL_WAITS == 0;
        w.set(
            e,
            Field::Red,
            c & (1 | CALL_WAITS) | if fault { SENT_AS_FAULT } else { 0 },
        );
    }
    Some((v, p))
}

/// The priority of the waiter whose request [`claim`] took (AVR6, F3): the starved mark of its area carries it. 0 with no claim held.
pub fn sending_prio<W: Waiters + ?Sized>(w: &W) -> u8 {
    let id = w.head().sending;
    if id == 0 {
        0
    } else {
        w.prio(id)
    }
}

/// The run of pages (from the page of [`claim`]'s request) that the waiter whose request [`claim`] took needs: the request asks the pager for all of them (NR1). 1 with no
/// claim held.
pub fn sending_run<W: Waiters + ?Sized>(w: &W) -> u32 {
    let id = w.head().sending;
    if id == 0 {
        1
    } else {
        w.run(id).max(1)
    }
}

/// Did a fault make the wait whose request [`claim`] took (STR26, item 5)? False with no claim held.
pub fn sending_fault<W: Waiters + ?Sized>(w: &W) -> bool {
    let id = w.head().sending;
    id != 0 && w.get(id, Field::Red) & SENT_AS_FAULT != 0
}

/// The best priority among the waiters linked now (AVR6, F3; [`PagerIndex::prios`]).
pub fn best_prio<W: Waiters + ?Sized>(w: &W) -> u8 {
    w.head().prios.best()
}

/// The entry of `key`, if a waiter names it (a descent).
fn find<W: Waiters + ?Sized>(w: &W, key: Key) -> usize {
    let mut cur = w.head().root;
    while cur != 0 {
        let k = key_of(w, cur);
        if key == k {
            return cur;
        }
        cur = w.get(cur, if key < k { Field::Left } else { Field::Right });
    }
    0
}

/// The flusher's write of its claimed request is over: `written` it went on the channel (the waiter that holds the request now has none), or it did not
/// (full: it is unsent again, **first** again, and waits for the next flush). A waiter that left meanwhile passed it on (`cancel`); with none left, nothing
/// is to do. The claim is given back. Whether a flusher was turned away meanwhile (`PagerIndex::again`): the holder tries again. O(1).
pub fn claim_done<W: Waiters + ?Sized>(w: &mut W, key: (VmoRef, u64), written: bool) -> bool {
    if cfg!(feature = "fault-pager-no-claim") {
        // (the control's claim took nothing: the request is the first unsent of its page, marked written here)
        if written {
            let e = find(w, (key.0.uid, key.1));
            if e != 0 && w.get(e, Field::Req) == usize::from(REQ_UNSENT) {
                unsent_remove(w, e);
                w.set(e, Field::Req, usize::from(REQ_NONE));
            }
        }
        return false;
    }
    w.head_mut().claimed = false;
    let again = core::mem::take(&mut w.head_mut().again);
    let s = core::mem::take(&mut w.head_mut().sending);
    if s == 0 {
        return again;
    }
    if written {
        w.set(s, Field::Req, usize::from(REQ_NONE));
        // (a call joined the key while its request, written as a fault's, was on its way: it is written again, with 0)
        let c = w.get(s, Field::Red);
        if c & ASK_AGAIN != 0 {
            // (a refusal ended the key's call waiters and left faults: the key is asked again, as a fault's)
            // (a call that joined meanwhile keeps its bit: the key is written again with 0 for it)
            w.set(s, Field::Red, c & (1 | CALL_WAITS));
            unsent_push(w, s, false);
            return true;
        }
        if c & CALL_WAITS != 0 && c & SENT_AS_FAULT != 0 && !cfg!(feature = "fault-pager-no-resend")
        {
            w.set(s, Field::Red, c & 1 | CALL_WAITS);
            unsent_push(w, s, false);
            return true;
        }
    } else {
        unsent_push(w, s, true);
    }
    again
}

/// The first entry whose key is at least `key` (0: none). A descent.
fn lower_bound<W: Waiters + ?Sized>(w: &W, key: Key) -> usize {
    let (mut cur, mut best) = (w.head().root, 0usize);
    while cur != 0 {
        let k = key_of(w, cur);
        if k >= key {
            best = cur;
            cur = w.get(cur, Field::Left);
        } else {
            cur = w.get(cur, Field::Right);
        }
    }
    best
}

/// End up to [`BATCH`] waits for the pages `lo .. hi` (`(vmo uid, page)`; `hi` `None`: no end) with `result` (see [`encode`]), lowest page first: each leaves
/// the index, then its result is stored (the last touch), and its thread is copied into `out`. How many were ended: the caller lets go of the lock, wakes
/// them, and calls again while this returned a full batch. O(log n + waiters ended).
pub fn end_range<W: Waiters + ?Sized>(
    w: &mut W,
    (lo, hi): ((u64, u64), Option<(u64, u64)>),
    result: u32,
    out: &mut [Woken; BATCH],
) -> usize {
    let mut n = 0usize;
    // (negative control `fault-pager-range-from-first`: the range is found by walking from the tree's first entry, not by a descent)
    #[cfg(feature = "fault-pager-range-from-first")]
    let mut e = {
        let mut e = minimum(w, w.head().root);
        while e != 0 && key_of(w, e) < lo {
            e = successor(w, e);
        }
        e
    };
    #[cfg(not(feature = "fault-pager-range-from-first"))]
    let mut e = lower_bound(w, lo);
    while e != 0 {
        if hi.is_some_and(|h| key_of(w, e) >= h) {
            break;
        }
        // (the next entry is named before this one's waiters leave: a name stays valid while its entry is in the tree)
        let next = successor(w, e);
        loop {
            if n >= BATCH {
                return n;
            }
            let (tid, _, _) = w.info(e);
            let req = w.req(e);
            let more = w.get(e, Field::RingNext);
            unlink(w, e);
            w.end(e, result);
            if let Some(slot) = out.get_mut(n) {
                *slot = Woken { tid, req };
            }
            n = n.saturating_add(1);
            // (the waiter after it took the entry's place; none: the page is done)
            if more == e {
                break;
            }
            e = more;
        }
        e = next;
    }
    n
}

/// End up to [`BATCH`] waits for pages `first .. end` of the VMO whose uid is `uid` (see [`end_range`]).
pub fn end_pages<W: Waiters + ?Sized>(
    w: &mut W,
    (uid, first, end): (u64, u64, u64),
    result: u32,
    out: &mut [Woken; BATCH],
) -> usize {
    end_range(w, ((uid, first), Some((uid, end))), result, out)
}

/// End up to [`BATCH`] **call** waits for pages `first .. end` of the VMO whose uid is `uid`, with `result`, and **no fault's, ever** (STR10, B3: what a refusal for the server's budget does, `Budget`:
/// a stream write is told to try again later, but a fault cannot be, so it stays). Returns how many were ended and whether calls are left in the range (the batch was full): the caller comes again,
/// and a key the pass before left is looked at again with the same result, so **a pass is idempotent on a key it has finished**.
///
/// A key whose calls are all gone and which a fault waits on is looked at for the server's last request (`SENT_AS_FAULT`, the request's state):
/// * the last request written said fault (word 1), or a request is unsent (it will be written as the key stands, with the word the waiters give): **nothing is asked**; the server has or will read a
///   request with 1. A server that refuses a fault's request for its budget leaves the fault waiting, like one that never answers (no loop, no kill);
/// * the last request written said call (word 0) and nothing is unsent: the key is asked again, as a fault's, **once** (the request is unsent now; written with 1, the next refusal finds it said fault);
/// * a request is being written with 0: [`ASK_AGAIN`] is set, and the writer's [`claim_done`] writes it again.
///
/// **Bounded**: a request is written again only for a key whose last written word was 0, and a key's word becomes 0 only when a call is written for it (a call that joins a key a fault made, a call that makes the key, or the request handed over to a call at the head: each is a call that waited, `c` below); so a key sees at most two writes for each call that waited
/// on it plus its first. O(log n + waiters visited): the waiters of the keys in range.
pub fn end_calls_pages<W: Waiters + ?Sized>(
    w: &mut W,
    (uid, first, end): (u64, u64, u64),
    result: u32,
    out: &mut [Woken; BATCH],
) -> (usize, bool) {
    let mut n = 0usize;
    let mut e = lower_bound(w, (uid, first));
    while e != 0 && key_of(w, e) < (uid, end) {
        let next = successor(w, e);
        let key = key_of(w, e);
        let tail = w.get(e, Field::RingPrev);
        let mut cur = e;
        let mut faults = 0usize;
        loop {
            let more = w.get(cur, Field::RingNext);
            if w.fault(cur) {
                faults = faults.saturating_add(1);
            } else {
                if n >= BATCH {
                    // (calls of this key are left: the caller comes again; the faults are looked at when the last call has ended)
                    return (n, true);
                }
                let (tid, _, _) = w.info(cur);
                let req = w.req(cur);
                unlink(w, cur);
                w.end(cur, result);
                if let Some(slot) = out.get_mut(n) {
                    *slot = Woken { tid, req };
                }
                n = n.saturating_add(1);
            }
            if cur == tail {
                break;
            }
            cur = more;
        }
        if faults > 0 {
            let ent = find(w, key);
            if ent != 0 {
                let c = w.get(ent, Field::Red);
                let sent_fault = c & SENT_AS_FAULT != 0;
                let c = c & !CALL_WAITS;
                match u8::try_from(w.get(ent, Field::Req)).unwrap_or(REQ_NONE) {
                    REQ_SENDING => {
                        w.set(ent, Field::Red, if sent_fault { c } else { c | ASK_AGAIN })
                    }
                    REQ_UNSENT => w.set(ent, Field::Red, c),
                    _ if sent_fault => w.set(ent, Field::Red, c),
                    _ => {
                        w.set(ent, Field::Red, c & 1);
                        unsent_push(w, ent, false);
                    }
                }
            }
        }
        e = next;
    }
    (n, false)
}

/// End up to [`BATCH`] waits of any page (the pager's death or destruction: the first entry each time).
pub fn end_all<W: Waiters + ?Sized>(w: &mut W, result: u32, out: &mut [Woken; BATCH]) -> usize {
    end_range(w, ((0, 0), None), result, out)
}

/// How many waiters are linked (a leak check, a report). O(1).
pub fn count<W: Waiters + ?Sized>(w: &W) -> usize {
    w.head().waiters
}

/// Is a request waiting to be written (a read of the request channel that makes room flushes then)? O(1).
pub fn has_unsent<W: Waiters + ?Sized>(w: &W) -> bool {
    w.head().ufirst != 0
}

/// How many distinct pages the linked waiters ask for (a leak check: the requests pending). O(1).
pub fn pending_pages<W: Waiters + ?Sized>(w: &W) -> usize {
    w.head().pages
}

/// One line of a stall report: a waiter's thread, its VMO's uid, its page, and its page's request.
pub type Seen = (Tid, u64, u64, u8);

/// The first `out.len()` waiters in page order (a stall report), and how many were written. O(log n + out.len()).
pub fn first_waiters<W: Waiters + ?Sized>(w: &W, out: &mut [Seen]) -> usize {
    let mut k = 0usize;
    let mut e = lower_bound(w, (0, 0));
    while e != 0 && k < out.len() {
        let req = u8::try_from(w.get(e, Field::Req)).unwrap_or(REQ_NONE);
        let mut cur = e;
        loop {
            let Some(slot) = out.get_mut(k) else {
                return k;
            };
            let (t, v, p) = w.info(cur);
            *slot = (t, v.uid, p, if cur == e { req } else { REQ_NONE });
            k = k.saturating_add(1);
            cur = w.get(cur, Field::RingNext);
            if cur == e {
                break;
            }
        }
        e = successor(w, e);
    }
    k
}

/// Whether the flush that was refused for room (the channel is full) tries once more: **a first refusal always** (the mark was just stored: a read that took its message
/// before the mark is seen by this second try), a later one only when a flusher was turned away while this one held the claim (`again`: a reader's, which made room).
/// Negative control `fault-pager-no-again`: the holder never looks again for that reader.
pub const fn retry_after_refusal(refused_before: bool, again: bool) -> bool {
    !refused_before || (again && !cfg!(feature = "fault-pager-no-again"))
}

/// A flush's memory of its refusals (`ksys::pager::flush_inner`, and the models' copies of it): the retry rule of [`retry_after_refusal`] **for the request in hand**.
/// A write that went through is progress, and the next request's refusal is a first refusal again, with its own mark stored and its own second try: a flush that wrote
/// one request, was refused on the next (mark, retry: a reader's read had made room, the retry wrote it) and was refused on a third, did not store a mark for the third, and no
/// read came that would flush it: its waiter was never woken (the 130th request of `a_full_pager_channel_is_written_when_the_pager_reads` under load, T382).
/// Negative control `fault-pager-refused-sticky`: the memory is never cleared.
#[derive(Debug, Default)]
pub struct Refusals {
    refused: bool,
}

impl Refusals {
    /// No refusal yet.
    pub const fn new() -> Self {
        Self { refused: false }
    }

    /// A step made progress (a request was written, a read begun, a page ended): the next refusal is a first one.
    pub fn progress(&mut self) {
        if !cfg!(feature = "fault-pager-refused-sticky") {
            self.refused = false;
        }
    }

    /// The channel refused the write for room (`again`: a flusher was turned away while this one held the claim): whether to store the mark and try once more.
    pub fn refused(&mut self, again: bool) -> bool {
        let retry = retry_after_refusal(self.refused, again);
        if retry {
            self.refused = true;
        }
        retry
    }
}

/// Host-test support (feature `std-cells`, which the kernel never turns on): the index's whole-structure check and the arena [`Waiters`] the model, step and
/// model-checker tests drive. Never built into the kernel.
#[cfg(feature = "std-cells")]
pub use host::*;

#[cfg(feature = "std-cells")]
mod host {
    #![allow(clippy::indexing_slicing, clippy::arithmetic_side_effects)] // INVARIANT: host-test support behind `std-cells`, never built into the kernel
    use super::*;

    /// A failure message, built out of line so that the check's own frame stays small.
    #[inline(never)]
    fn fail(args: core::fmt::Arguments<'_>) -> alloc::string::String {
        alloc::fmt::format(args)
    }

    /// The index's own rules, looked at whole (the host tests' check after every step): the tree is a red-black tree in key order with correct parent links,
    /// every entry's ring is circular with one entry in it, the unsent list is exactly the entries whose request is unsent, `sending` names the sending entry, and
    /// the counts are right. `Err` says which rule broke.
    #[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under (the host tests' invariant check)
    pub fn check<W: Waiters + ?Sized>(w: &W) -> Result<(), alloc::string::String> {
        let h = *w.head();
        let (mut waiters, mut pages, mut unsent, mut sending) = (0usize, 0usize, 0usize, 0usize);
        if h.root != 0 && w.get(h.root, Field::Parent) != 0 {
            return Err(fail(format_args!("root {} has a parent", h.root)));
        }
        if red(w, h.root) {
            return Err("the root is red".into());
        }
        // (an in-order walk by successors: key order and the counts)
        let mut prev: Option<Key> = None;
        let mut e = if h.root == 0 { 0 } else { minimum(w, h.root) };
        while e != 0 {
            let k = key_of(w, e);
            if prev.is_some_and(|p| p >= k) {
                return Err(fail(format_args!("keys out of order at {e}")));
            }
            prev = Some(k);
            if w.get(e, Field::InTree) != 1 {
                return Err(fail(format_args!("entry {e} is not marked in the tree")));
            }
            pages += 1;
            // (the ring: circular, one entry, all of this page, links agree)
            let mut cur = e;
            loop {
                waiters += 1;
                if waiters > h.waiters.saturating_add(1) {
                    return Err("a ring does not end".into());
                }
                let n = w.get(cur, Field::RingNext);
                if w.get(n, Field::RingPrev) != cur {
                    return Err(fail(format_args!("ring links of {cur} and {n} disagree")));
                }
                if cur != e && (w.get(cur, Field::InTree) != 0 || key_of(w, cur) != k) {
                    return Err(fail(format_args!(
                        "ring member {cur} of {e} is in the tree or has another key"
                    )));
                }
                cur = n;
                if cur == e {
                    break;
                }
            }
            for c in [Field::Left, Field::Right] {
                let ch = w.get(e, c);
                if ch != 0 && w.get(ch, Field::Parent) != e {
                    return Err(fail(format_args!("child {ch} of {e} names another parent")));
                }
                if red(w, e) && red(w, ch) {
                    return Err(fail(format_args!("red {e} has a red child {ch}")));
                }
            }
            match u8::try_from(w.get(e, Field::Req)).unwrap_or(9) {
                REQ_UNSENT => unsent += 1,
                REQ_SENDING => {
                    sending += 1;
                    if h.sending != e {
                        return Err(fail(format_args!(
                            "entry {e} is sending, the head names {}",
                            h.sending
                        )));
                    }
                }
                REQ_NONE => {}
                r => return Err(fail(format_args!("entry {e} has request {r}"))),
            }
            e = successor(w, e);
        }
        if sending > 1 || (sending == 0 && h.sending != 0) {
            return Err(fail(format_args!(
                "{sending} entries sending, the head names {}",
                h.sending
            )));
        }
        // (equal black height on every path; recursion only in this check, which runs on the host)
        fn black_height<W: Waiters + ?Sized>(
            w: &W,
            n: usize,
        ) -> Result<usize, alloc::string::String> {
            if n == 0 {
                return Ok(1);
            }
            let l = black_height(w, w.get(n, Field::Left))?;
            let r = black_height(w, w.get(n, Field::Right))?;
            if l != r {
                return Err(fail(format_args!(
                    "black heights differ under {n}: {l} and {r}"
                )));
            }
            Ok(l + usize::from(!red(w, n)))
        }
        black_height(w, h.root)?;
        if waiters != h.waiters || pages != h.pages {
            return Err(fail(format_args!(
                "counted {waiters} waiters in {pages} pages, the head says {} in {}",
                h.waiters, h.pages
            )));
        }
        // (the unsent list: doubly linked, exactly the unsent entries)
        let (mut n, mut prev_u, mut cur) = (0usize, 0usize, h.ufirst);
        while cur != 0 {
            n += 1;
            if n > pages + 1 {
                return Err("the unsent list does not end".into());
            }
            if w.get(cur, Field::UPrev) != prev_u {
                return Err(fail(format_args!("unsent links of {cur} disagree")));
            }
            if w.get(cur, Field::Req) != usize::from(REQ_UNSENT) || w.get(cur, Field::InTree) != 1 {
                return Err(fail(format_args!(
                    "{cur} is on the unsent list but not an unsent entry"
                )));
            }
            prev_u = cur;
            cur = w.get(cur, Field::UNext);
        }
        if prev_u != h.ulast || n != unsent {
            return Err(fail(format_args!(
                "unsent list has {n} entries ending at {prev_u}; {unsent} are unsent, the head ends at {}",
                h.ulast
            )));
        }
        Ok(())
    }

    /// A record of [`ArenaWaiters`].
    #[derive(Debug, Clone)]
    pub struct Rec {
        pub tid: Tid,
        pub vmo: VmoRef,
        pub page: u64,
        pub words: [usize; FIELDS],
        pub result: u32,
        pub linked: bool,
        /// A fault's wait (see [`Waiters::fault`]).
        pub fault: bool,
    }

    /// An arena of records and an index head, the host tests' [`Waiters`] (an oracle's world, and the model checks'): record `i` is named `i + 1`. It counts the
    /// **distinct records touched** since [`ArenaWaiters::begin_op`] (a step test's measure of nodes visited).
    #[derive(Debug, Default)]
    pub struct ArenaWaiters {
        pub recs: alloc::vec::Vec<Rec>,
        pub index: PagerIndex,
        touched: core::cell::RefCell<alloc::vec::Vec<usize>>,
        counting: bool,
        /// The records ended, in order: `(id, result)`.
        pub ended: alloc::vec::Vec<(usize, u32)>,
    }

    impl ArenaWaiters {
        /// A record for `tid`'s wait for `(vmo, page)`, not linked: its id.
        pub fn make(&mut self, tid: Tid, vmo: VmoRef, page: u64) -> usize {
            self.recs.push(Rec {
                tid,
                vmo,
                page,
                words: [0; FIELDS],
                result: 0,
                linked: false,
                fault: false,
            });
            self.recs.len()
        }

        /// A record as [`ArenaWaiters::make`] makes it, for a fault's wait.
        pub fn make_fault(&mut self, tid: Tid, vmo: VmoRef, page: u64) -> usize {
            let id = self.make(tid, vmo, page);
            self.recs[id - 1].fault = true;
            id
        }

        /// The result word of record `id`.
        pub fn result(&self, id: usize) -> u32 {
            id.checked_sub(1)
                .and_then(|i| self.recs.get(i))
                .map_or(0, |r| r.result)
        }

        /// Is record `id` linked?
        pub fn linked(&self, id: usize) -> bool {
            id.checked_sub(1)
                .and_then(|i| self.recs.get(i))
                .is_some_and(|r| r.linked)
        }

        /// Start counting the records touched.
        pub fn begin_op(&mut self) {
            self.touched.borrow_mut().clear();
            self.counting = true;
        }

        /// The distinct records touched since `begin_op`.
        pub fn visits(&self) -> usize {
            self.touched.borrow().len()
        }

        fn touch(&self, id: usize) {
            if self.counting {
                let mut t = self.touched.borrow_mut();
                if !t.contains(&id) {
                    t.push(id);
                }
            }
        }
    }

    impl Waiters for ArenaWaiters {
        fn head(&self) -> &PagerIndex {
            &self.index
        }
        fn head_mut(&mut self) -> &mut PagerIndex {
            &mut self.index
        }
        fn get(&self, id: usize, f: Field) -> usize {
            self.touch(id);
            self.recs[id - 1].words[f as usize]
        }
        fn set(&mut self, id: usize, f: Field, v: usize) {
            self.touch(id);
            self.recs[id - 1].words[f as usize] = v;
        }
        fn info(&self, id: usize) -> (Tid, VmoRef, u64) {
            self.touch(id);
            let r = &self.recs[id - 1];
            (r.tid, r.vmo, r.page)
        }
        fn fault(&self, id: usize) -> bool {
            self.touch(id);
            self.recs[id - 1].fault
        }
        fn mark_linked(&mut self, id: usize, on: bool) {
            self.touch(id);
            self.recs[id - 1].linked = on;
        }
        fn end(&mut self, id: usize, result: u32) {
            self.touch(id);
            self.recs[id - 1].result = result;
            self.ended.push((id, result));
        }
    }
}
